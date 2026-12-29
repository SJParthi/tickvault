//! The daily Brutex export's scheduler (owner Quote 60, 2026-11-14).
//!
//! Polls once a minute on its own tokio task, spawned from the daily archive
//! loop's arm (same QuestDB and retention config, same `archive_enabled`
//! gate). It never exports between 08:30 and 15:50 IST on a trading day, nor
//! on a Muhurat date before its session end plus 6 minutes, and it re-checks
//! that window before every day, table and partition, so a run that starts
//! before 08:30 stops there (nothing sealed, nothing failed) instead of
//! reading on into the session.
//!
//! The SESSION day (before 07:30 the clock still belongs to the previous
//! day) is visited first, then past days of the last [`CATCH_UP_DAYS`]
//! without a DONE, oldest first. The session day runs only once its data is
//! final. The HARD gates ([`HARD_REASONS`]) never run anyway, because each
//! would make the export's object differ from what the archive later copies
//! (a full second copy) and leave Brutex a sealed day missing rows: the seal
//! writer drained and `candles_1m` applied
//! ([`crate::dhan_live_crossverify_boot::live_side_readiness`]), the catch-up
//! sweep sealed past the last candle bucket of the day
//! ([`candle_final_target_secs`]: 16:15 on a normal day, the hourly bar), the
//! arrival-time tables' hour holding the close ended (16:02 on a normal day,
//! `arrival_close_secs`; later hours of `tick_quotes` and `feed_aux_packets`
//! are left out of the manifest and named, because the feed stays connected
//! after the close), this process's after-close contract-name repair ended
//! and no repair run is rewriting the day, the after-close depth
//! pass still able to write skipped depth rows (marks, and the pass not
//! stopped at its disk floor for an hour), and tonight's evening WAL drain
//! still due to replay the frames shed during the session (2026-11-14
//! review: that replay now runs BEFORE the export, never after it). The
//! SOFT gates (an export table's or the archive audit's WAL not applied, a
//! spill file pending, and for a catch-up day a name repair still to reach
//! it) are waited for until [`EXPORT_SOFT_WAIT_SECS`] after
//! the window opens (18:05 on a normal day); then it runs and the manifest
//! names what was pending. NOTE reasons ([`NOTE_REASON_PREFIXES`]: frames
//! still waiting that no replay will reach tonight, skipped depth the pass
//! cannot write, a name repair that ended with failures) never delay, but go
//! into the manifest, so `complete` is false whenever rows of the day may
//! still be missing. A failed attempt waits [`RETRY_BACKOFF_SECS`] (doubling)
//! before the next; a stop for disk waits [`DISK_STOP_RETRY_SECS`]. From
//! [`EXPORT_GIVE_UP_AFTER_SECS`] after the window opened (20:50 on a normal
//! day) the session day is handled like a catch-up day (no drain hold), with
//! its hard gates still read. A past day runs once nothing delays it, and
//! anyway (its pending reasons in the manifest) once it is
//! [`PAST_DAY_FORCE_AFTER_DAYS`] days old or at its last chance
//! ([`last_window_chance`]: no later session day keeps it in the window), so
//! a day is never left waiting on a gate that never clears (a weekend no
//! longer hides a day's last chance); only a name repair rewriting the day,
//! or due to reach it before the session day's midnight
//! ([`BLOCKS_EVEN_FORCED`]), holds even a forced day back (2026-11-14 third
//! review), and a WAL replay still to run holds a forced day back too,
//! except a day at its last chance ([`WAL_REPLAY_HOLDS_FORCED`], 2026-11-14
//! evening audit). A replay counts as pending while one runs in this
//! process, while tonight's evening drain will make one, and on the planned
//! evening restart until the drain hold first publishes
//! ([`crate::drain_hold::evening_replay_pending`]). A day gives up after
//! [`MAX_ATTEMPTS_PER_DAY`] attempts in one process, with one coded
//! `error!` (STORAGE-GAP-04, `source = "brutex_daily_export"`); a loop
//! that panics books its run as a failed attempt ([`book_panicked_run`]).
//! A session day that leaves the window with no DONE logs the same code
//! with `source =
//! "brutex_daily_export_left_window"` ONCE PER PROCESS (each boot of the
//! following [`LEFT_WINDOW_LOOKBACK_DAYS`] days reports it again), and a day
//! sealed INCOMPLETE `source = "brutex_daily_export_incomplete"`. All are
//! log-only: no CloudWatch filter matches STORAGE-GAP-04 (the data-at-risk
//! alarm sums upload counters, not log lines) and no daily report runs after
//! the export, so until a noise-lock row adds a page the owner learns of a
//! missed export only from the app logs (or Brutex finding no DONE).
//!
//! The box stays up (drain hold) while today's export is due and not done,
//! and while ANY export (a catch-up day included) is running; the one-hour
//! stall rule does not release it then. The evening WAL restart waits only
//! while an export RUNS.
//!
//! The export itself is `tickvault_storage::partition_archive::daily_export`.
//! Cold path: one poll a minute; never the frame drain.
//!
//! ⚠ CHANGED 2026-11-15 (audit): while the session day is pending in a poll
//! (it waits on its gates or a backoff), no past day STARTS in that poll
//! unless it is at its last chance ([`yield_to_session_day`], exportflow-1);
//! a pending evening replay reads false once the drain hold's stall rule
//! gives up (fix2252-1); and after midnight the session day reads the end of
//! its contract name repair that a predecessor persisted (exportflow-2).
//!
//! ⚠ CHANGED 2026-12-24 (owner Quote 68 step 5): a day a table left rows out
//! of the database is sealed only once every raw segment and copy-decisions
//! file that holds them has a verified copy ([`RAW_COPIES_HOLD`]), a forced
//! day and one at its last chance included.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::NaiveDate;
use tracing::{error, info, warn};

use tickvault_common::config::{PartitionRetentionConfig, QuestDbConfig};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::market_hours::SessionDayInfo;
use tickvault_storage::partition_archive::daily_export::{
    DailyExporter, ExportOptions, ExportOutcome, StopReason, arrival_open_from,
    export_time_left_now, export_window_open_at, export_window_open_now, ist_now, session_info,
};
pub use tickvault_storage::partition_archive::daily_export::{
    EXPORT_FORBIDDEN_FROM_SECS_IST, EXPORT_OPEN_SECS_IST, MUHURAT_END_GRACE_SECS, export_open_secs,
    export_open_secs_on, export_window_open, export_window_open_on,
};
use tickvault_trading::candles::TfIndex;

/// How long after the window opens the SOFT gates are waited for (18:05).
pub const EXPORT_SOFT_WAIT_SECS: u32 = 2 * 3600 + 15 * 60;
/// How long after the window opens the session day stops being treated as
/// the session day (20:50): it becomes a catch-up day, without a hold.
pub const EXPORT_GIVE_UP_AFTER_SECS: u32 = 5 * 3600;
/// Attempts per day per process.
pub const MAX_ATTEMPTS_PER_DAY: u32 = 3;
/// Wait after the first failed attempt; doubled after each later one.
pub const RETRY_BACKOFF_SECS: i64 = 15 * 60;
/// Calendar days the catch-up looks back (the session day included).
pub const CATCH_UP_DAYS: i64 = 7;
/// The local done cache's task name (S3 DONE stays the authority).
pub const EXPORT_MARKER_TASK: &str = "brutex_export";
/// Poll interval, seconds.
const POLL_SECS: u64 = 60;
/// Poll interval.
const POLL: Duration = Duration::from_secs(POLL_SECS);
/// How long one live-side readiness check may sample, seconds.
const LIVE_READINESS_SAMPLE_SECS: u64 = 5;
/// Seconds in a day.
const SECS_PER_DAY: u32 = 86_400;

/// Readiness reasons the session day never runs past: each means rows of
/// the day will still be written after the export.
pub const HARD_REASONS: [&str; 8] = [
    "seal_not_drained",
    "candles_not_final",
    "contract_names_unrepaired",
    "contract_names_repair_running",
    "deferred_depth_pass_running",
    "wal_backlog_replaying",
    "arrival_hours_open",
    RAW_COPIES_HOLD,
];

/// The reason that holds every day back, forced or at its last chance: rows
/// of it are only in the raw recording (owner Quote 68 step 5), and part of
/// that recording is still only on this box's disk. A manifest that names the
/// recording must not be sealed before the recording is there to read.
pub const RAW_COPIES_HOLD: &str = "raw_segments_not_uploaded";

/// Reasons that hold back even a FORCED catch-up day (2026-11-14 third
/// review): a name-repair run is rewriting the day right now (always), or a
/// run still to come will reach it tonight (until the session day's
/// midnight; after it the next run is a day away, so a forced day runs and
/// names it). Exact labels.
pub const BLOCKS_EVEN_FORCED: [&str; 2] = [
    "contract_names_repair_running",
    "contract_names_repair_pending",
];

/// Reasons that never delay an export but always go into its manifest
/// (`complete` false): rows of the day may be missing, and waiting tonight
/// will not bring them. Matched as prefixes.
pub const NOTE_REASON_PREFIXES: [&str; 4] = [
    "wal_backlog:",
    "wal_backlog_unreadable",
    "deferred_depth_marks_floor_blocked",
    "contract_names_repair_failed",
];

/// A past day not ready runs anyway, its reasons in the manifest, once it
/// is this many calendar days before the session day (2026-11-14 review):
/// one more evening of waiting, then sealed honestly incomplete.
pub const PAST_DAY_FORCE_AFTER_DAYS: i64 = 2;

/// How far past the window the "left the window without DONE" check looks,
/// calendar days (a box off for a week still reports each day once).
pub const LEFT_WINDOW_LOOKBACK_DAYS: i64 = 7;

/// Wait after an attempt stopped for disk before the next (not counted).
pub const DISK_STOP_RETRY_SECS: i64 = 15 * 60;
/// Wait after a run stopped because a table's WAL could not be shown applied
/// (2026-12-24 audit).
pub const WAL_STOP_RETRY_SECS: i64 = 5 * 60;

/// The first day the export exists (owner Quote 60): no earlier day is ever
/// reported as having left the window.
#[must_use]
pub fn first_export_day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 14).unwrap_or_default()
}

/// Today's export is due and not sealed or given up, or an export is
/// running: the drain hold keeps the box up for it. A store a minute.
static EXPORT_PENDING: AtomicBool = AtomicBool::new(false);

/// An export is running right now: the evening WAL restart waits for it.
static EXPORT_RUNNING: AtomicBool = AtomicBool::new(false);

/// Whether an export is running right now (owner Quote 60). O(1).
#[must_use]
// TEST-EXEMPT: a load of the flag the loop stores around each run; pinned by test_the_loop_marks_a_run_and_reads_every_gate
pub fn export_running() -> bool {
    EXPORT_RUNNING.load(Ordering::Relaxed)
}

/// Whether the drain hold must keep the box up for the Brutex export (owner
/// Quote 60). O(1).
#[must_use]
pub fn export_pending() -> bool {
    EXPORT_PENDING.load(Ordering::Relaxed)
}

/// Test hook for the drain hold's wiring test.
#[cfg(test)]
// TEST-EXEMPT: covered by test_measure_day_work_reads_the_export_pending_flag
pub(crate) fn set_export_pending_for_test(pending: bool) {
    EXPORT_PENDING.store(pending, Ordering::Relaxed);
}

/// The session day `now` belongs to, and its seconds (past 86,400 after
/// midnight): before 07:30 the clock belongs to the previous day, the
/// daily archive's rule. Pure, O(1).
#[must_use]
// TEST-EXEMPT: covered by test_session_day_before_0730_is_previous_day
pub fn session_day_of(date: NaiveDate, secs: u32) -> (NaiveDate, u32) {
    crate::daily_archive_boot::archive_session_day(date, secs)
}

/// The latest natural candle bucket end of a day with `info`: over every
/// timeframe, the end of the bucket holding the session's last second (the
/// 15:45 ingest end on a trading day, the Muhurat session end on a Muhurat
/// date). 16:15:00 on a normal day (the hourly 15:15 bar). `None` on a day
/// with no session. Pure, O(timeframes).
#[must_use]
// TEST-EXEMPT: covered by test_candle_final_target_is_the_hourly_bar_end
pub fn candle_final_target_secs(info: SessionDayInfo) -> Option<u32> {
    let trading_end = info
        .trading
        .then_some(tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST);
    let end = trading_end.max(info.muhurat_end_secs)?;
    let last = end.saturating_sub(1);
    TfIndex::ALL
        .iter()
        .map(|tf| tf.bucket_end(tf.bucket_start(last)))
        .max()
}

/// Whether the live catch-up sweep sealed every candle bucket of the day:
/// `progress` is `CATCHUP_PROGRESS` (fold seconds of the swept floor, and
/// the sweep's finish), `day_start_fold_secs` the IST midnight in fold
/// seconds. No progress means no live lane folded in this process (a
/// predecessor's exit seal or a mid-session boot's hand-over sealed the
/// day). Pure, O(1).
#[must_use]
// TEST-EXEMPT: covered by test_candle_final_target_is_the_hourly_bar_end
pub fn candles_final(progress: Option<(u32, u32)>, day_start_fold_secs: i64, target: u32) -> bool {
    progress.is_none_or(|(floor, _)| {
        i64::from(floor).saturating_sub(day_start_fold_secs) >= i64::from(target)
    })
}

/// The latest candle bucket end covering MCX Choice B's final trading second
/// on `date` (`23:33:59` summer / `23:58:59` winter), capped at `SECS_PER_DAY`
/// (`86_400`, matching [`crate::dhan_feed_stack::close_seal::mcx_close_seal_cutoff`]).
/// Pure, O(timeframes).
#[must_use]
pub fn mcx_candle_final_target_secs(date: NaiveDate) -> u32 {
    let end = tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(date);
    let last = end.saturating_sub(1);
    TfIndex::ALL
        .iter()
        .map(|tf| tf.bucket_end(tf.bucket_start(last)))
        .max()
        .unwrap_or(SECS_PER_DAY)
        .min(SECS_PER_DAY)
}

/// Date-aware Choice B counterpart of [`candle_final_target_secs`] (Wave 47,
/// RT3-C3; Wave 51 weekend `FullDay` parity): on a regular weekday trading day
/// targets [`mcx_candle_final_target_secs`] (`86_400` = `24:00` covering the
/// last MCX candle bucket), on a weekend `FullDay` trading day (e.g. Union
/// Budget Saturday) targets the regular NSE bucket end (`16:15`), or on a
/// Muhurat-only weekend the end of the bucket holding `muhurat_end_secs`.
/// `None` on a closed day. Pure, O(timeframes).
#[must_use]
pub fn candle_final_target_secs_on(date: NaiveDate, info: SessionDayInfo) -> Option<u32> {
    let trading = info.trading.then(|| {
        if tickvault_common::market_hours::has_mcx_evening_session_on(date, true, false, false) {
            mcx_candle_final_target_secs(date)
        } else {
            candle_final_target_secs(SessionDayInfo {
                trading: true,
                muhurat_end_secs: None,
            })
            .unwrap_or(16 * 3_600)
        }
    });
    let muhurat = info.muhurat_end_secs.and_then(|end| {
        let last = end.saturating_sub(1);
        TfIndex::ALL
            .iter()
            .map(|tf| tf.bucket_end(tf.bucket_start(last)))
            .max()
    });
    trading.max(muhurat)
}

/// Resolves `(session_day, session_secs, due)` for a post-MCX Choice B Brutex
/// export check at `(date_ist, secs_of_day_ist)` (Wave 47, Quote 71; Wave 51
/// weekend `FullDay` parity).
///
/// Uses [`session_day_of`] (`07:30 IST` rollover) and [`export_open_secs_on`]
/// so checks firing at `00:05 D+1` (`86_700`) through `00:35 D+1` (`88_500 =
/// SCHEDULED_DAILY_STOP_SESSION_SECS_IST`) target trading day `D` (never empty
/// `D+1`) and report `due == true`, weekend `FullDay` sessions (e.g. Budget
/// Saturday) open at `15:50 IST` instead of waiting for `23:55`, closed days
/// report `due == false`, and checks during live MCX capture (e.g. `16:30` or
/// winter `23:40`) report `due == false`. Pure over installed calendar, O(1).
#[must_use]
pub fn post_mcx_export_due(date_ist: NaiveDate, secs_of_day_ist: u32) -> (NaiveDate, u32, bool) {
    let (session_day, ssecs) = session_day_of(date_ist, secs_of_day_ist);
    let due = export_open_secs_on(session_day, session_info(session_day))
        .is_some_and(|open| ssecs >= open);
    (session_day, ssecs, due)
}

/// What to do about one day now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DayStep {
    /// The day's window has not opened.
    NotDue,
    /// Due, but the data is not final yet, or a failed attempt's backoff runs.
    Wait,
    /// Export now.
    Run,
    /// Out of attempts or time.
    GiveUp,
}

/// Per-day state in this process.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DayState {
    /// Attempts that ran to an outcome (a stopped attempt is not counted).
    pub attempts: u32,
    /// Unix seconds before which no new attempt starts (backoff).
    pub retry_at_unix: i64,
    /// Sealed (DONE written or found).
    pub sealed: bool,
    /// Given up in this process.
    pub gave_up: bool,
}

/// The backoff after the `attempts`-th failed attempt: 15, 30, 60 minutes...
/// Pure, O(1).
#[must_use]
// TEST-EXEMPT: covered by test_failed_attempt_backs_off_before_the_next
pub fn retry_backoff_secs(attempts: u32) -> i64 {
    RETRY_BACKOFF_SECS.saturating_mul(1_i64 << attempts.saturating_sub(1).min(8))
}

/// Whether `reasons` holds a gate the session day never runs past. Pure.
#[must_use]
// TEST-EXEMPT: covered by test_hard_reasons_are_exact_labels
pub fn has_hard_reason(reasons: &[String]) -> bool {
    reasons.iter().any(|r| HARD_REASONS.contains(&r.as_str()))
}

/// Whether `reason` delays an export (every reason but a NOTE). Pure.
#[must_use]
pub fn delays(reason: &str) -> bool {
    !NOTE_REASON_PREFIXES.iter().any(|p| reason.starts_with(p))
}

/// Whether nothing in `reasons` delays an export. Pure, O(reasons).
#[must_use]
// TEST-EXEMPT: covered by test_note_reasons_never_delays_but_stay_in_the_manifest
pub fn ready(reasons: &[String]) -> bool {
    !reasons.iter().any(|r| delays(r))
}

/// Whether `reasons` hold a FORCED catch-up day back (2026-11-14 third
/// review): a repair run rewriting it now, always; a repair still to come
/// tonight, until `after_midnight` (the clock past the session day's
/// midnight); and a WAL replay still to run ([`WAL_REPLAY_HOLDS_FORCED`]),
/// unless `last_chance` ([`last_window_chance`]: no later session day keeps
/// the day in the window, so it never leaves the window with no DONE). The
/// evening replay is bounded (at most 3 restarts, none after 05:00 IST,
/// stops when the backlog does not shrink), and a boot replay by the catch-up
/// drain's deadline, so this hold ends the same night (2026-11-14 evening
/// audit: shed frames of a forced day replayed after its export landed in an
/// already-exported partition, a second copy, rows missing from Brutex's
/// manifest). Corrected 2026-11-15 (audit fix2252-1): the evening drain also
/// waits while OTHER work is stuck (a spill that never drains, apply lag that
/// never idles), and then no replay comes. The drain hold publishes "no
/// replay" once its one-hour stall rule gives up
/// ([`crate::drain_hold::evening_replay_value`]), so a forced day waits at
/// most that hour, not until the box stops. A raw recording still to be
/// copied ([`RAW_COPIES_HOLD`]) holds always. Pure, O(reasons).
#[must_use]
pub fn blocks_even_forced(reasons: &[String], after_midnight: bool, last_chance: bool) -> bool {
    reasons.iter().any(|r| {
        r == BLOCKS_EVEN_FORCED[0]
            || r == RAW_COPIES_HOLD
            || (!after_midnight && r == BLOCKS_EVEN_FORCED[1])
            || (!last_chance && r == WAL_REPLAY_HOLDS_FORCED)
    })
}

/// The reason that holds a forced past day back, except one at its last
/// chance: a WAL replay will still write rows of it.
pub const WAL_REPLAY_HOLDS_FORCED: &str = "wal_backlog_replaying";

/// What the scheduler read about the gates outside the export tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gates {
    /// The live side's seals drained and applied; `None` = not read (a past
    /// day: this process's live side says nothing about it).
    pub seal_applied: Option<bool>,
    /// The catch-up sweep passed the day's last candle bucket; `None` = not
    /// read (a past day).
    pub candles_final: Option<bool>,
    /// The name repair's state for the day, and whether the clock is still
    /// on the session day's own date (a past day: `false`, and the state
    /// counts a later run whose lookback reaches it); `None` = not read.
    pub repair: Option<(crate::contract_name_repair_boot::RepairDayState, bool)>,
    /// A repair run in progress can rewrite the day right now (2026-11-14
    /// third review): it takes the same shared quiesce side as the export.
    pub repair_running: bool,
    /// The session day's arrival-time hours that hold session rows have
    /// not all ended yet (`arrival_close_secs`); `None` = not read (a past
    /// day, or the session day after midnight).
    pub arrival_hours_open: Option<bool>,
    /// Frames waiting in the WAL backlog; `None` = unreadable.
    pub wal_backlog: Option<u64>,
    /// A replay will still write them: one is running in this process, or
    /// tonight's evening WAL drain will still make one (2026-11-14 evening
    /// audit).
    pub evening_replay_pending: bool,
    /// Every after-close depth pass has stopped at its disk floor for an
    /// hour (the drain hold's cap): skipped depth will not be written now.
    pub depth_pass_floor_blocked: bool,
}

/// The day's reasons: the exporter's `base` (WAL applied, spill folders,
/// skipped-depth marks) plus `gates`, each labelled HARD, soft or NOTE.
/// Pure, O(reasons).
#[must_use]
pub fn compose_reasons(base: Vec<String>, gates: Gates) -> Vec<String> {
    use crate::contract_name_repair_boot::RepairDayState;
    let mut out: Vec<String> = Vec::with_capacity(base.len() + 4);
    for reason in base {
        if reason == "deferred_depth_marks" {
            out.push(if gates.depth_pass_floor_blocked {
                "deferred_depth_marks_floor_blocked".to_string()
            } else {
                "deferred_depth_pass_running".to_string()
            });
        } else {
            out.push(reason);
        }
    }
    if gates.seal_applied == Some(false) {
        out.push("seal_not_drained".to_string());
    }
    if gates.candles_final == Some(false) {
        out.push("candles_not_final".to_string());
    }
    if gates.repair_running {
        out.push("contract_names_repair_running".to_string());
    }
    if gates.arrival_hours_open == Some(true) {
        out.push("arrival_hours_open".to_string());
    }
    match gates.repair {
        Some((RepairDayState::Pending, true)) => out.push("contract_names_unrepaired".to_string()),
        // Not the session date (a catch-up day, or the session day after
        // midnight): a run still to come may rewrite it, so it waits
        // (2026-11-14 third review: it was a NOTE and the day was sealed
        // with blank names that the next run then rewrote).
        Some((RepairDayState::Pending, false)) => {
            out.push("contract_names_repair_pending".to_string());
        }
        Some((RepairDayState::GaveUpWithFailures, _)) => {
            out.push("contract_names_repair_failed".to_string());
        }
        Some((RepairDayState::Clean, _)) | None => {}
    }
    match gates.wal_backlog {
        Some(0) => {}
        Some(_) if gates.evening_replay_pending => out.push("wal_backlog_replaying".to_string()),
        Some(n) => out.push(format!("wal_backlog:{n}")),
        None => out.push("wal_backlog_unreadable".to_string()),
    }
    out.sort();
    out.dedup();
    out
}

/// `reasons` with [`RAW_COPIES_HOLD`] added while `waiting` files of the day's
/// raw recording have no verified copy. Pure.
#[must_use]
pub fn with_raw_copies(mut reasons: Vec<String>, waiting: u64) -> Vec<String> {
    if waiting > 0 {
        reasons.push(RAW_COPIES_HOLD.to_string());
        reasons.sort();
    }
    reasons
}

/// Whether a past `day` runs whatever is pending: at its last chance
/// ([`last_window_chance`]; the oldest day of the window always is), or
/// [`PAST_DAY_FORCE_AFTER_DAYS`] days or more before the session day. O(1)
/// plus at most [`CATCH_UP_DAYS`] calendar reads.
#[must_use]
pub fn past_day_forced(day: NaiveDate, session_day: NaiveDate) -> bool {
    last_window_chance(day, session_day)
        || session_day.signed_duration_since(day).num_days() >= PAST_DAY_FORCE_AFTER_DAYS
}

/// Whether `session_day`'s evening is `day`'s last chance to export: no
/// later session day keeps `day` inside its window (2026-11-14 evening
/// audit). The oldest day of the window always is; so is a day whose later
/// window days are all a weekend or a holiday, when the box does not run the
/// export. Reads the installed trading calendar ([`session_info`]); O(1)
/// plus at most [`CATCH_UP_DAYS`] calendar reads.
#[must_use]
pub fn last_window_chance(day: NaiveDate, session_day: NaiveDate) -> bool {
    last_window_chance_with(day, session_day, |d| {
        export_open_secs(session_info(d)).is_some()
    })
}

/// [`last_window_chance`] against `is_session` (a day the export can run
/// on). Pure, O(1) plus at most [`CATCH_UP_DAYS`] calls of `is_session`.
#[must_use]
pub fn last_window_chance_with(
    day: NaiveDate,
    session_day: NaiveDate,
    is_session: impl Fn(NaiveDate) -> bool,
) -> bool {
    !(1..CATCH_UP_DAYS)
        .filter_map(|ahead| session_day.checked_add_signed(chrono::TimeDelta::days(ahead)))
        .take_while(|later| oldest_window_day(*later).is_some_and(|oldest| oldest <= day))
        .any(is_session)
}

/// The session days that have just left (or long left) the catch-up window
/// of `session_day`, from [`first_export_day`] on: each is checked once per
/// process for a DONE, and one without is reported. Pure, O(days).
#[must_use]
pub fn days_leaving_window(session_day: NaiveDate) -> Vec<NaiveDate> {
    let first = first_export_day();
    (CATCH_UP_DAYS..CATCH_UP_DAYS + LEFT_WINDOW_LOOKBACK_DAYS)
        .filter_map(|back| session_day.checked_sub_signed(chrono::TimeDelta::days(back)))
        .filter(|d| *d >= first && export_open_secs(session_info(*d)).is_some())
        .collect()
}

/// [`days_leaving_window`] plus every day a repair released whose window,
/// counted from its `.done` date ([`eligibility_day`]), has just left (or
/// long left) the window of `session_day` (Quote 63, hostile review
/// 2026-11-20): a `.done` written a week or more after its day would
/// otherwise leave the window past the lookback and never be reported.
/// Pure, O(days + released).
#[must_use]
pub fn days_leaving_window_with_released(
    session_day: NaiveDate,
    released: &[(NaiveDate, NaiveDate)],
) -> Vec<NaiveDate> {
    let mut days = days_leaving_window(session_day);
    let newest = session_day.checked_sub_signed(chrono::TimeDelta::days(CATCH_UP_DAYS));
    let oldest = session_day.checked_sub_signed(chrono::TimeDelta::days(
        CATCH_UP_DAYS + LEFT_WINDOW_LOOKBACK_DAYS - 1,
    ));
    let (Some(newest), Some(oldest)) = (newest, oldest) else {
        return days;
    };
    let first = first_export_day();
    for (day, _) in released {
        let eligible = eligibility_day(*day, released);
        // O(1) EXEMPT: at most LEFT_WINDOW_LOOKBACK_DAYS + a handful released.
        if eligible >= oldest
            && eligible <= newest
            && *day >= first
            && !days.contains(day)
            && export_open_secs(session_info(*day)).is_some()
        {
            days.push(*day);
        }
    }
    days
}

/// How one run ended, for the per-day bookkeeping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    /// DONE written or found.
    Sealed,
    /// Stopped by the closing window: not an attempt.
    StoppedWindow,
    /// Stopped for disk: not an attempt; wait [`DISK_STOP_RETRY_SECS`].
    StoppedDisk,
    /// Stopped for a table's WAL while the soft wait still runs: not an
    /// attempt; wait [`WAL_STOP_RETRY_SECS`].
    StoppedWal,
    /// Failed: an attempt; wait the backoff.
    Failed,
}

/// Applies one run's end to `state` (whose `attempts` the run already
/// counted) at `now_unix`. Pure, O(1).
pub fn apply_run_end(state: &mut DayState, end: RunEnd, now_unix: i64) {
    match end {
        RunEnd::Sealed => state.sealed = true,
        RunEnd::StoppedWindow => state.attempts = state.attempts.saturating_sub(1),
        RunEnd::StoppedDisk => {
            state.attempts = state.attempts.saturating_sub(1);
            state.retry_at_unix = now_unix.saturating_add(DISK_STOP_RETRY_SECS);
        }
        RunEnd::StoppedWal => {
            state.attempts = state.attempts.saturating_sub(1);
            state.retry_at_unix = now_unix.saturating_add(WAL_STOP_RETRY_SECS);
        }
        RunEnd::Failed => {
            state.retry_at_unix = now_unix.saturating_add(retry_backoff_secs(state.attempts));
        }
    }
}

/// The step for the SESSION day at `secs` (seconds since its midnight, past
/// 86,400 after midnight) with its window at `open`. Pure, O(reasons).
#[must_use]
pub fn session_day_step(
    secs: u32,
    open: u32,
    state: DayState,
    now_unix: i64,
    reasons: &[String],
) -> DayStep {
    if secs < open {
        return DayStep::NotDue;
    }
    if state.attempts >= MAX_ATTEMPTS_PER_DAY {
        return DayStep::GiveUp;
    }
    if now_unix < state.retry_at_unix || has_hard_reason(reasons) {
        return DayStep::Wait;
    }
    if ready(reasons) || secs >= open.saturating_add(EXPORT_SOFT_WAIT_SECS) {
        DayStep::Run
    } else {
        DayStep::Wait
    }
}

/// Whether a run starting now would still wait for a table's WAL instead of
/// naming it in the manifest (owner Quote 60: the session day waits
/// [`EXPORT_SOFT_WAIT_SECS`] after its window opened, then runs and names it).
/// The session day past its horizon and a past day run on readiness alone
/// unless `forced`, so they wait too. The session day's wait runs out and a
/// past day is forced after [`PAST_DAY_FORCE_AFTER_DAYS`], so a table that
/// never catches up cannot hold a day back for good (2026-12-24 audit: one
/// failed or slow WAL check inside a run sealed the day INCOMPLETE for good,
/// hours before the wait ended). Pure, O(1).
#[must_use]
pub fn wal_wait_open(is_session_day: bool, secs: u32, open: u32, forced: bool) -> bool {
    if is_session_day {
        secs < open.saturating_add(EXPORT_SOFT_WAIT_SECS)
    } else {
        !forced
    }
}

/// Whether the session day is still handled AS the session day at `secs`:
/// until [`EXPORT_GIVE_UP_AFTER_SECS`] after its window opened (20:50 on a
/// normal day). Past that it is handled like a catch-up day: no drain hold
/// and no give-up for time (a process that boots after midnight never gives
/// up a day it never tried). Pure, O(1).
#[must_use]
// TEST-EXEMPT: covered by test_session_day_step_hard_gates_never_run_anyway
pub fn within_session_horizon(secs: u32, open: u32) -> bool {
    secs < open.saturating_add(EXPORT_GIVE_UP_AFTER_SECS)
}

/// The step for a PAST day (catch-up, or the session day past its
/// horizon): it runs once nothing delays it, or once `forced`
/// ([`past_day_forced`]) whatever is pending, unless `blocked`
/// ([`blocks_even_forced`]: a name repair rewriting it, or due to, or
/// a WAL replay still to run on a day not at its last chance). Pure, O(1).
#[must_use]
// TEST-EXEMPT: covered by test_past_day_waits_for_ready_until_its_last_chance
pub fn past_day_step(
    state: DayState,
    now_unix: i64,
    ready: bool,
    forced: bool,
    blocked: bool,
) -> DayStep {
    if state.attempts >= MAX_ATTEMPTS_PER_DAY {
        return DayStep::GiveUp;
    }
    if now_unix < state.retry_at_unix || blocked {
        return DayStep::Wait;
    }
    if ready || forced {
        DayStep::Run
    } else {
        DayStep::Wait
    }
}

/// A past day's `step` while the session day (inside its horizon) is still
/// pending this poll (`session_day_pending`: it waits for its gates or a
/// backoff, its DONE check failed, or its run did not seal): a past day
/// does not START then, so a catch-up backlog never runs ahead of today's
/// export, except a day at its `last_chance` ([`last_window_chance`]),
/// which would otherwise leave the window with no DONE (2026-11-15 audit,
/// exportflow-1: every forced past day ran inside the poll in which the
/// session day waited, and the session day could pass its 20:50 horizon
/// behind them). Pure, O(1).
#[must_use]
pub fn yield_to_session_day(
    step: DayStep,
    session_day_pending: bool,
    last_chance: bool,
) -> DayStep {
    if step == DayStep::Run && session_day_pending && !last_chance {
        DayStep::Wait
    } else {
        step
    }
}

/// The days visited for `session_day`: the session day FIRST (so a catch-up
/// backlog never runs ahead of today's export, [`yield_to_session_day`], or
/// leaves the drain hold unaware of it), then the earlier days of the
/// window, oldest first. A
/// forced past day waits while a WAL replay is pending, except a day at its
/// last chance ([`last_window_chance`]), so a late replayed
/// row of a forced day lands before its export, not after it (2026-11-14
/// evening audit). Pure.
#[must_use]
pub fn visit_order(session_day: NaiveDate) -> Vec<NaiveDate> {
    let mut days = vec![session_day];
    days.extend(
        (1..CATCH_UP_DAYS)
            .rev()
            .filter_map(|back| session_day.checked_sub_signed(chrono::TimeDelta::days(back))),
    );
    days
}

/// The oldest day of the window for `session_day`: its last chance. Pure.
#[must_use]
// TEST-EXEMPT: covered by test_visit_order_is_session_day_first_then_oldest_first
pub fn oldest_window_day(session_day: NaiveDate) -> Option<NaiveDate> {
    session_day.checked_sub_signed(chrono::TimeDelta::days(CATCH_UP_DAYS - 1))
}

/// The date a past `day`'s catch-up window and force age are counted from
/// (daily-universe Quote 63): the day itself, or, for a day a verified repair
/// released ([`tickvault_storage::held_days::HeldDays::released_days`]), the
/// later of the day and its `.done` date, so a repair finished more than six
/// days after the day still exports. Pure, O(released).
#[must_use]
pub fn eligibility_day(day: NaiveDate, released: &[(NaiveDate, NaiveDate)]) -> NaiveDate {
    released
        .iter()
        .find(|(d, _)| *d == day)
        .map_or(day, |(_, done_on)| day.max(*done_on))
}

/// The days visited for `session_day` ([`visit_order`]) plus every day a
/// repair released whose own date has left the window but whose
/// [`eligibility_day`] is still inside it (Quote 63), placed right after the
/// session day (they are the oldest). A `.done` dated after the session day
/// (a clock step) adds nothing. Pure, O(released).
#[must_use]
pub fn visit_order_with_released(
    session_day: NaiveDate,
    released: &[(NaiveDate, NaiveDate)],
) -> Vec<NaiveDate> {
    let mut days = visit_order(session_day);
    let Some(oldest) = oldest_window_day(session_day) else {
        return days;
    };
    let extra: Vec<NaiveDate> = released
        .iter()
        .filter(|(day, done_on)| *day < oldest && *done_on >= oldest && *done_on <= session_day)
        .map(|(day, _)| *day)
        .collect();
    days.splice(1..1, extra);
    days
}

/// Whether the "left the window with no DONE" report is wanted for `day`
/// (Quote 63): never for a `held` day (the hold keeps it back on purpose),
/// nor for a released day still inside its window counted from its `.done`
/// date. Pure, O(released).
#[must_use]
pub fn left_window_report_wanted(
    day: NaiveDate,
    session_day: NaiveDate,
    held: bool,
    released: &[(NaiveDate, NaiveDate)],
) -> bool {
    !held
        && oldest_window_day(session_day)
            .is_none_or(|oldest| eligibility_day(day, released) < oldest)
}

/// What survives a panic of the export loop (2026-11-14 third review): the
/// per-day state, and the day an export is running for with its state (its
/// attempt already counted). Shared between the supervising task and each
/// spawned loop; a `std::sync::Mutex` locked for a copy only, never across
/// an await.
#[derive(Debug, Default)]
pub struct LoopCarry {
    /// Per-day state, re-seeded into the next loop after a panic.
    pub days: HashMap<NaiveDate, DayState>,
    /// The day of the run in flight, with its state.
    pub running: Option<(NaiveDate, DayState)>,
}

/// After a panic of the export loop: books the run in flight as a FAILED
/// attempt (its backoff, and it counts toward [`MAX_ATTEMPTS_PER_DAY`], so a
/// panic that repeats gives the day up instead of re-running the same
/// export every minute). Before, the respawn started with a fresh state and
/// the running flag stuck. O(1). (Release builds abort on panic, so this
/// covers debug and test builds; the flags are also cleared by the drop
/// guard.)
pub fn book_panicked_run(carry: &mut LoopCarry, now_unix: i64) {
    if let Some((day, mut state)) = carry.running.take() {
        apply_run_end(&mut state, RunEnd::Failed, now_unix);
        carry.days.insert(day, state);
    }
}

/// Locks the carry, whatever an earlier panic left in it.
fn lock_carry(carry: &std::sync::Mutex<LoopCarry>) -> std::sync::MutexGuard<'_, LoopCarry> {
    carry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Sets [`EXPORT_RUNNING`] for one run and clears it when dropped, a panic
/// unwinding through `export_day` included (2026-11-14 third review: a
/// stuck flag held the evening WAL restart back for the night).
struct RunningFlag;

impl RunningFlag {
    fn set() -> Self {
        EXPORT_RUNNING.store(true, Ordering::Relaxed);
        Self
    }
}

impl Drop for RunningFlag {
    fn drop(&mut self) {
        EXPORT_RUNNING.store(false, Ordering::Relaxed);
    }
}

/// The free bytes the export keeps on a volume of `total` bytes: the
/// after-close depth pass's floor, and the disk-pressure line (2026-11-14
/// third review: between the two the export held the quiesce lock the
/// pressure archiver needed to free the disk). O(1).
#[must_use]
pub fn export_floor_bytes(total: u64, pressure_high_water_pct: u8) -> u64 {
    crate::dhan_feed_stack::deferred_depth_pass::after_close_floor_bytes(total).max(
        tickvault_storage::partition_archive::daily_export::pressure_free_floor_bytes(
            total,
            pressure_high_water_pct,
        ),
    )
}

/// Arms the export loop when the switch is on. Called from the daily
/// archive loop's arm, which already checked `archive_enabled`.
// TEST-EXEMPT: covered by test_spawn_brutex_export_loop_is_off_when_disabled and test_the_loop_marks_a_run_and_reads_every_gate (pins the flags' false start and the panic arm)
pub fn spawn_brutex_export_loop(
    questdb: QuestDbConfig,
    cfg: PartitionRetentionConfig,
) -> Option<tokio::task::JoinHandle<()>> {
    if !cfg.brutex_export_enabled {
        info!("brutex daily export disabled by config");
        return None;
    }
    tickvault_storage::partition_archive::daily_export::register_brutex_export_metrics();
    info!(
        "brutex daily export ARMED (Choice B post-MCX: after 23:36 summer / 00:01 D+1 winter on \
         session days)"
    );
    let carry = std::sync::Arc::new(std::sync::Mutex::new(LoopCarry::default()));
    Some(tokio::spawn(async move {
        loop {
            let q = questdb.clone();
            let c = cfg.clone();
            let shared = std::sync::Arc::clone(&carry);
            let handle = tokio::spawn(async move { run_export_loop(q, c, shared).await });
            match handle.await {
                Ok(()) => return,
                Err(err) => {
                    EXPORT_PENDING.store(false, Ordering::Relaxed);
                    EXPORT_RUNNING.store(false, Ordering::Relaxed);
                    book_panicked_run(&mut lock_carry(&carry), chrono::Utc::now().timestamp());
                    error!(
                        ?err,
                        code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                        source = "brutex_daily_export",
                        "brutex daily export loop PANICKED; the run in flight is booked as a \
                         failed attempt; respawning"
                    );
                    tokio::time::sleep(POLL).await;
                }
            }
        }
    }))
}

/// IST midnight of `day` in fold seconds (IST wall clock read as epoch).
fn day_start_fold_secs(day: NaiveDate) -> i64 {
    day.and_hms_opt(0, 0, 0)
        .map_or(0, |dt| dt.and_utc().timestamp())
}

/// The gates every day reads: the WAL backlog (off the worker: a folder
/// scan), the evening replay, the depth pass's floor block, and whether a
/// name-repair run in progress can rewrite `day`. O(waiting segments), once
/// per day visited.
fn common_gates(day: NaiveDate) -> Gates {
    let wal_backlog = tickvault_storage::off_worker::off_worker(|| {
        tickvault_storage::wal_unapplied_ranges::backlog_segments(&crate::boot_helpers::ws_wal_dir())
    });
    let floor_blocked = crate::drain_hold::floor_blocked_secs(
        crate::dhan_feed_stack::deferred_depth_pass::floor_blocked_since_unix(),
        chrono::Utc::now().timestamp(),
    )
    .is_some_and(|secs| secs >= crate::drain_hold::DRAIN_HOLD_FLOOR_BLOCKED_CAP_SECS);
    Gates {
        seal_applied: None,
        candles_final: None,
        repair: None,
        repair_running: tickvault_storage::contract_name_repair::repair_run_covers_day(day),
        arrival_hours_open: None,
        wal_backlog,
        evening_replay_pending: crate::drain_hold::evening_replay_pending(),
        depth_pass_floor_blocked: floor_blocked,
    }
}

/// Whether `day`'s own after-close contract-name repair window is still active
/// at session-extended `ssecs` (seconds since `day`'s IST midnight; Wave 48 C2).
///
/// Before IST midnight (`ssecs < SECS_PER_DAY`) this is always `true`. Past
/// midnight on a Choice B trading day (winter repair starts at `00:04 D+1` =
/// `86_640` and summer repair at `23:39` may finish past midnight), it stays
/// `true` through `max(repair_start, export_open) + EXPORT_SOFT_WAIT_SECS`
/// (covering `00:01..00:35 D+1` and post-midnight retries/boot grace), so
/// Day `D` keeps the HARD `contract_names_unrepaired` gate and forced catch-up
/// days do not bypass `contract_names_repair_pending` at `00:01..00:14 D+1`
/// before Day `D`'s repair runs. Pure, O(1).
#[must_use]
pub fn repair_session_window_active(day: NaiveDate, info: SessionDayInfo, ssecs: u32) -> bool {
    if ssecs < SECS_PER_DAY {
        return true;
    }
    let Some(open) = export_open_secs_on(day, info) else {
        return false;
    };
    let repair_start = crate::contract_name_repair_boot::repair_start_secs_for(
        day,
        info.trading,
        info.muhurat_end_secs,
    );
    let cutoff = repair_start.max(open).saturating_add(EXPORT_SOFT_WAIT_SECS);
    ssecs < cutoff
}

/// Readiness of the session day (also past its horizon): the export
/// tables, the live side, the candle close, the arrival-time hours, the
/// contract-name repair, the WAL backlog and the skipped depth. `ssecs`:
/// seconds since the session day's midnight (past 86,400 after it). While
/// `repair_session_window_active` holds (including winter `00:01..00:35 D+1`
/// before Day `D`'s repair settles), a pending repair stays a HARD gate; past
/// IST midnight persisted repair markers are also consulted (exportflow-2) so
/// a post-midnight restart after an already-finished repair never stalls.
async fn today_reasons(
    exporter: &DailyExporter,
    exec_url: &str,
    day: NaiveDate,
    ssecs: u32,
) -> Vec<String> {
    let info = session_info(day);
    let read_markers = ssecs >= SECS_PER_DAY;
    let repair_hard_gate = repair_session_window_active(day, info, ssecs);
    let base = exporter.pending_reasons().await;
    let day_start = day_start_fold_secs(day).saturating_mul(1_000_000_000);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(LIVE_READINESS_SAMPLE_SECS);
    let live =
        crate::dhan_live_crossverify_boot::live_side_readiness(exec_url, day, day_start, deadline)
            .await;
    let target = candle_final_target_secs_on(day, info).unwrap_or(0);
    let gates = Gates {
        seal_applied: Some(matches!(
            live.durability,
            crate::dhan_live_crossverify_boot::Durability::Applied
        )),
        candles_final: Some(candles_final(
            crate::dhan_feed_stack::CATCHUP_PROGRESS.load(),
            day_start_fold_secs(day),
            target,
        )),
        repair: Some((
            crate::contract_name_repair_boot::repair_state_for(day, read_markers),
            repair_hard_gate,
        )),
        arrival_hours_open: Some(
            tickvault_storage::partition_archive::daily_export::arrival_close_secs_on(day, info)
                .is_some_and(|close| ssecs < close),
        ),
        ..common_gates(day)
    };
    compose_reasons(base, gates)
}

/// Readiness of a past day: the export tables, the spill folders, the WAL
/// backlog, the skipped depth, and the name repair that reaches it (this
/// process's live side says nothing about an earlier day).
async fn past_reasons(exporter: &DailyExporter, day: NaiveDate) -> Vec<String> {
    let gates = Gates {
        repair: Some((
            crate::contract_name_repair_boot::repair_covered_state(day),
            false,
        )),
        ..common_gates(day)
    };
    compose_reasons(exporter.pending_reasons().await, gates)
}

/// Quote 63 (hostile review 2026-11-20): when `day` is a day a repair
/// released and the export has sealed it, writes its `.exported` marker so
/// the archiver may copy its partitions (they wait for it, so they reach S3
/// in DEDUP-key order). Not released: nothing. A failed write is logged and
/// retried on the next poll (the archiver waits at most
/// `RELEASE_EXPORT_WAIT_DAYS`). At most three small file reads and one write.
fn note_released_day_exported(
    held_days: &tickvault_storage::held_days::HeldDays,
    released: &[(NaiveDate, NaiveDate)],
    day: NaiveDate,
) {
    // O(1) EXEMPT: a handful of released days.
    if !released.iter().any(|(d, _)| *d == day) {
        return;
    }
    match tickvault_storage::off_worker::off_worker(|| held_days.note_exported(day)) {
        Ok(true) => info!(
            %day,
            "brutex export: repaired day sealed; its partitions may now be archived"
        ),
        Ok(false) => {}
        Err(err) => warn!(
            %day,
            error = %err,
            "brutex export: the repaired day's exported marker was not written; the \
             archiver keeps its partitions until it is (retried next poll)"
        ),
    }
}

/// Reports, once per process, every session day of the last
/// [`LEFT_WINDOW_LOOKBACK_DAYS`] past the window that has no DONE. `true`
/// when every day could be checked (a failed HEAD is retried next poll).
/// A day `wanted` refuses ([`left_window_report_wanted`]: held, or released
/// and still inside its window from its `.done`) is skipped, not reported.
/// Released days whose window from the `.done` date has left are included
/// ([`days_leaving_window_with_released`]).
async fn report_days_left_window(
    ex: &DailyExporter,
    session_day: NaiveDate,
    released: &[(NaiveDate, NaiveDate)],
    reported: &mut std::collections::HashSet<NaiveDate>,
    wanted: impl Fn(NaiveDate) -> bool,
) -> bool {
    let mut all_checked = true;
    for day in days_leaving_window_with_released(session_day, released) {
        if reported.contains(&day) {
            continue;
        }
        // Quote 63: a held day, or a released day still inside its window
        // counted from its `.done`, is not a missed export.
        if !wanted(day) {
            continue;
        }
        match ex.is_sealed(day).await {
            Ok(true) => {
                reported.insert(day);
            }
            Ok(false) => {
                reported.insert(day);
                metrics::counter!("tv_brutex_export_runs_total", "outcome" => "left_window")
                    .increment(1);
                error!(
                    code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                    source = "brutex_daily_export_left_window",
                    %day,
                    "brutex daily export: this session day left the 7-day catch-up window \
                     with NO DONE, so Brutex never gets it from the export. Nothing was \
                     deleted; its partitions reach S3 through the archive as usual"
                );
            }
            Err(err) => {
                all_checked = false;
                warn!(%day, error = %format!("{err:#}"), "brutex export: DONE check failed");
            }
        }
    }
    all_checked
}

/// Whether an unopened session day (`is_today && ssecs < open`) should set
/// `session_pending = true` so catch-up days do not preempt it before its
/// export window opens (Wave 50 defense-in-depth for winter `00:00..00:00:59
/// D+1`, where `ssecs` is `86_400..86_459 < 86_460`): `true` only once the
/// session day has entered `[EXPORT_FORBIDDEN_FROM_SECS_IST, open)` (so
/// `07:30..08:29` morning catch-up before today's session starts is never
/// blocked) and the day is not already held, sealed, or given up. Pure, O(1).
fn session_preopen_holds_catchup(
    is_today: bool,
    ssecs: u32,
    open: u32,
    held: bool,
    state: DayState,
    marker_exists: bool,
) -> bool {
    is_today
        && ssecs >= EXPORT_FORBIDDEN_FROM_SECS_IST
        && ssecs < open
        && !held
        && !state.sealed
        && !state.gave_up
        && !marker_exists
}

async fn run_export_loop(
    questdb: QuestDbConfig,
    cfg: PartitionRetentionConfig,
    carry: std::sync::Arc<std::sync::Mutex<LoopCarry>>,
) {
    let exec_url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let high_water = cfg.pressure_high_water_pct;
    let floor = move |total: u64| export_floor_bytes(total, high_water);
    let mut exporter: Option<DailyExporter> = None;
    // Quote 63: the held days this loop skips (config plus `.hold` / `.done`
    // files), and the held days already logged in this process.
    let held_days = tickvault_storage::held_days::HeldDays::from_config(&cfg);
    let mut held_logged: std::collections::HashSet<NaiveDate> = std::collections::HashSet::new();
    // A respawn after a panic starts from the booked state (the panicked
    // run counted as a failed attempt), never from scratch.
    let mut days: HashMap<NaiveDate, DayState> = std::mem::take(&mut lock_carry(&carry).days);
    let mut left_checked: Option<NaiveDate> = None;
    let mut left_reported: std::collections::HashSet<NaiveDate> = std::collections::HashSet::new();
    let mut ticker = tokio::time::interval(POLL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let (date, secs) = ist_now();
        if !export_window_open_at(date, secs) {
            EXPORT_PENDING.store(false, Ordering::Relaxed);
            continue;
        }
        if exporter.is_none() {
            match DailyExporter::new(&questdb, &cfg).await {
                Ok(Some(e)) => exporter = Some(e),
                Ok(None) => {
                    info!("brutex daily export: no cold bucket resolves; not exporting");
                    return;
                }
                Err(err) => {
                    warn!(error = %format!("{err:#}"), "brutex daily export: client not built yet");
                    continue;
                }
            }
        }
        let Some(ex) = exporter.as_mut() else {
            continue;
        };
        let (session_day, ssecs) = session_day_of(date, secs);
        // Quote 63: days a repair released are visited while their window,
        // counted from the `.done` date, still holds them. One folder listing.
        let released = tickvault_storage::off_worker::off_worker(|| held_days.released_days());
        let visit = visit_order_with_released(session_day, &released);
        days.retain(|d, _| {
            *d >= session_day - chrono::TimeDelta::days(CATCH_UP_DAYS) || visit.contains(d)
        });
        let left_wanted = |d: NaiveDate| {
            let held = tickvault_storage::off_worker::off_worker(|| held_days.is_held(d));
            left_window_report_wanted(d, session_day, held, &released)
        };
        if left_checked != Some(session_day)
            && report_days_left_window(ex, session_day, &released, &mut left_reported, left_wanted)
                .await
        {
            left_checked = Some(session_day);
        }
        let mut session_pending = false;
        for day in visit {
            // Re-checked before every day: a catch-up run never starts a
            // day once the trading-day window has closed on it.
            if !export_window_open_now() {
                break;
            }
            let Some(open) = export_open_secs_on(day, session_info(day)) else {
                continue;
            };
            let is_today = day == session_day;
            if is_today && ssecs < open {
                let held = tickvault_storage::off_worker::off_worker(|| held_days.is_held(day));
                let state = days.get(&day).copied().unwrap_or_default();
                let marker_exists =
                    crate::daily_task_marker::daily_marker_exists(EXPORT_MARKER_TASK, day);
                if session_preopen_holds_catchup(is_today, ssecs, open, held, state, marker_exists)
                {
                    session_pending = true;
                }
                continue;
            }
            // Quote 63: a held day is skipped before anything is counted: no
            // attempt, no DONE check, no objects, and it never holds the box
            // (it never sets `session_pending`). Forced and last-chance runs
            // included. At most two small file reads.
            if tickvault_storage::off_worker::off_worker(|| held_days.is_held(day)) {
                if held_logged.insert(day) {
                    metrics::counter!("tv_brutex_export_runs_total", "outcome" => "held_day")
                        .increment(1);
                    info!(
                        %day,
                        "brutex daily export: day HELD (Quote 63) — not exported until its \
                         repair is verified; the box is not kept up for it"
                    );
                }
                continue;
            }
            // Past the horizon the session day is a catch-up day (no hold).
            let is_session_day = is_today && within_session_horizon(ssecs, open);
            let state = days.entry(day).or_default();
            if state.sealed {
                // Quote 63: a released day the export sealed lets the
                // archiver copy it (retried each poll until written).
                note_released_day_exported(&held_days, &released, day);
                continue;
            }
            if state.gave_up {
                continue;
            }
            if crate::daily_task_marker::daily_marker_exists(EXPORT_MARKER_TASK, day) {
                state.sealed = true;
                note_released_day_exported(&held_days, &released, day);
                continue;
            }
            match ex.is_sealed(day).await {
                Ok(true) => {
                    state.sealed = true;
                    note_released_day_exported(&held_days, &released, day);
                    if let Err(err) =
                        crate::daily_task_marker::try_write_daily_marker(EXPORT_MARKER_TASK, day)
                    {
                        warn!(%day, error = %err, "brutex export: local done cache not written");
                    }
                    continue;
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(%day, error = %format!("{err:#}"), "brutex export: DONE check failed");
                    session_pending |= is_session_day;
                    continue;
                }
            }
            let now_unix = chrono::Utc::now().timestamp();
            // The session day past its horizon keeps its hard gates (it is
            // never forced: it becomes a past day tomorrow).
            // A released day counts its age from its `.done` date (Quote 63).
            let eligible = eligibility_day(day, &released);
            let forced = !is_today && past_day_forced(eligible, session_day);
            let reasons = if is_today {
                today_reasons(ex, &exec_url, day, ssecs).await
            } else {
                past_reasons(ex, day).await
            };
            // Quote 68 step 5. Read once, so the question and the manifest
            // cover the same hours.
            let (now_date, now_secs) = ist_now();
            let reasons = with_raw_copies(
                reasons,
                tickvault_storage::off_worker::off_worker(|| {
                    crate::raw_only_boot::copies_waiting(
                        day,
                        arrival_open_from(day, now_date, now_secs),
                    )
                }),
            );
            let step = if is_session_day {
                session_day_step(ssecs, open, *state, now_unix, &reasons)
            } else {
                let last_chance = last_window_chance(eligible, session_day);
                let repair_window_closed =
                    !repair_session_window_active(session_day, session_info(session_day), ssecs);
                let blocked = blocks_even_forced(&reasons, repair_window_closed, last_chance);
                // While the session day waits, a past day not at its last
                // chance does not start (2026-11-15 audit, exportflow-1).
                yield_to_session_day(
                    past_day_step(*state, now_unix, ready(&reasons), forced, blocked),
                    session_pending,
                    last_chance,
                )
            };
            match step {
                DayStep::NotDue => {}
                DayStep::Wait => session_pending |= is_session_day,
                DayStep::GiveUp => {
                    state.gave_up = true;
                    metrics::counter!("tv_brutex_export_runs_total", "outcome" => "gave_up")
                        .increment(1);
                    error!(
                        code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                        source = "brutex_daily_export",
                        %day,
                        attempts = state.attempts,
                        reasons = ?reasons,
                        "brutex daily export GAVE UP for this day: no DONE was written, so \
                         Brutex sees the day as not exported. Nothing was deleted; the next \
                         process's catch-up tries again within 7 days"
                    );
                }
                DayStep::Run => {
                    state.attempts = state.attempts.saturating_add(1);
                    // What a panic inside the run would leave: booked as a
                    // failed attempt by the supervisor (2026-11-14 third review).
                    {
                        let mut c = lock_carry(&carry);
                        c.days = days.clone();
                        c.running = days.get(&day).map(|s| (day, *s));
                    }
                    // Hold the box while ANY export runs, a catch-up day too,
                    // and hold the evening WAL restart back while it runs.
                    EXPORT_PENDING.store(true, Ordering::Relaxed);
                    let running = RunningFlag::set();
                    let keep_going = export_window_open_now;
                    let time_left = export_time_left_now;
                    let opts = ExportOptions {
                        keep_going: &keep_going,
                        time_left: &time_left,
                        floor_for_total: &floor,
                        open_from: arrival_open_from(day, now_date, now_secs),
                        last_chance: forced,
                        wal_wait_open: wal_wait_open(is_session_day, ssecs, open, forced),
                    };
                    let outcome = ex.export_day(day, reasons, opts).await;
                    drop(running);
                    lock_carry(&carry).running = None;
                    let state = days.entry(day).or_default();
                    let now_unix = chrono::Utc::now().timestamp();
                    match outcome {
                        Ok(ExportOutcome::Sealed(report)) => {
                            apply_run_end(state, RunEnd::Sealed, now_unix);
                            note_released_day_exported(&held_days, &released, day);
                            if let Err(err) = crate::daily_task_marker::try_write_daily_marker(
                                EXPORT_MARKER_TASK,
                                day,
                            ) {
                                warn!(%day, error = %err, "brutex export: local done cache not written");
                            }
                            if report.complete {
                                info!(%day, attempt = report.attempt, rows = report.rows,
                                    "brutex daily export sealed");
                            } else {
                                error!(
                                    code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                                    source = "brutex_daily_export_incomplete",
                                    %day,
                                    attempt = report.attempt,
                                    reasons = ?report.incomplete_reasons,
                                    "brutex daily export sealed INCOMPLETE: DONE is final, so \
                                     Brutex reads this day with the gaps the manifest names \
                                     (later copies appear only as amend records)"
                                );
                            }
                        }
                        Ok(ExportOutcome::Stopped(StopReason::Window)) => {
                            // The window closed mid-run: not an attempt.
                            apply_run_end(state, RunEnd::StoppedWindow, now_unix);
                        }
                        Ok(ExportOutcome::Stopped(StopReason::Disk)) => {
                            // Too little disk: not an attempt; wait.
                            apply_run_end(state, RunEnd::StoppedDisk, now_unix);
                        }
                        Ok(ExportOutcome::Stopped(StopReason::WalBehind)) => {
                            // A table's WAL is not shown applied and the soft
                            // wait still runs: not an attempt; wait.
                            apply_run_end(state, RunEnd::StoppedWal, now_unix);
                        }
                        Ok(ExportOutcome::Stopped(StopReason::Held)) => {
                            // Held between the check above and the run (Quote 63):
                            // not an attempt; the next poll skips the day.
                            apply_run_end(state, RunEnd::StoppedWindow, now_unix);
                        }
                        Err(err) => {
                            // Every failed run, whichever step failed, counted
                            // once here (2026-12-24 audit: a failed listing,
                            // audit query, manifest or DONE write was not).
                            metrics::counter!(
                                "tv_brutex_export_runs_total",
                                "outcome" => "failed"
                            )
                            .increment(1);
                            apply_run_end(state, RunEnd::Failed, now_unix);
                            warn!(
                                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                                %day,
                                attempt = state.attempts,
                                retry_in_secs = retry_backoff_secs(state.attempts),
                                error = %format!("{err:#}"),
                                "brutex daily export attempt failed (no DONE written; retried \
                                 after the backoff)"
                            );
                        }
                    }
                    if is_session_day && !(state.sealed || state.gave_up) {
                        session_pending = true;
                    }
                    EXPORT_PENDING.store(session_pending, Ordering::Relaxed);
                }
            }
            if is_session_day {
                EXPORT_PENDING.store(session_pending, Ordering::Relaxed);
            }
        }
        EXPORT_PENDING.store(session_pending, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRADING: SessionDayInfo = SessionDayInfo {
        trading: true,
        muhurat_end_secs: None,
    };
    const MUHURAT: SessionDayInfo = SessionDayInfo {
        trading: false,
        muhurat_end_secs: Some(19 * 3600 + 15 * 60),
    };

    fn reasons(r: &[&str]) -> Vec<String> {
        r.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn test_muhurat_export_waits_for_session_end() {
        let end = 19 * 3600 + 15 * 60;
        let open = end + MUHURAT_END_GRACE_SECS;
        assert_eq!(export_open_secs(MUHURAT), Some(open));
        let st = DayState::default();
        assert_eq!(
            session_day_step(open - 1, open, st, 0, &[]),
            DayStep::NotDue
        );
        assert_eq!(session_day_step(open, open, st, 0, &[]), DayStep::Run);
    }

    #[test]
    fn test_session_day_before_0730_is_previous_day() {
        let d = NaiveDate::from_ymd_opt(2026, 11, 14).expect("date");
        let (day, secs) = session_day_of(d, 3600);
        assert_eq!(day, d.pred_opt().expect("prev"));
        assert_eq!(secs, 86_400 + 3600);
        assert_eq!(session_day_of(d, 8 * 3600), (d, 8 * 3600));
    }

    /// Regression (2026-11-14 review, HIGH x2 + MEDIUM): the session day
    /// never runs past a hard gate (it would seal a day whose candles or
    /// names still change and make the archive write a second copy); soft
    /// gates are waited for until 18:05; give-up is 20:50.
    #[test]
    fn test_session_day_step_hard_gates_never_run_anyway() {
        let open = EXPORT_OPEN_SECS_IST;
        let st = DayState::default();
        assert_eq!(
            session_day_step(open - 1, open, st, 0, &[]),
            DayStep::NotDue
        );
        assert_eq!(session_day_step(open, open, st, 0, &[]), DayStep::Run);
        let soft = reasons(&["deferred_depth_marks", "spill_pending:ticks"]);
        assert_eq!(session_day_step(open, open, st, 0, &soft), DayStep::Wait);
        let soft_deadline = 18 * 3600 + 5 * 60;
        assert_eq!(open + EXPORT_SOFT_WAIT_SECS, soft_deadline);
        assert_eq!(
            session_day_step(soft_deadline - 1, open, st, 0, &soft),
            DayStep::Wait
        );
        assert_eq!(
            session_day_step(soft_deadline, open, st, 0, &soft),
            DayStep::Run
        );
        for hard in HARD_REASONS {
            let r = reasons(&[hard, "deferred_depth_marks"]);
            assert_eq!(
                session_day_step(soft_deadline + 60, open, st, 0, &r),
                DayStep::Wait,
                "{hard}"
            );
        }
        let give_up = 20 * 3600 + 50 * 60;
        assert_eq!(open + EXPORT_GIVE_UP_AFTER_SECS, give_up);
        assert!(within_session_horizon(give_up - 1, open));
        assert!(
            !within_session_horizon(give_up, open),
            "past 20:50 it is a catch-up day, never a time give-up"
        );
        assert!(!within_session_horizon(SECS_PER_DAY + 3_600, open));
        let spent = DayState {
            attempts: MAX_ATTEMPTS_PER_DAY,
            ..DayState::default()
        };
        assert_eq!(session_day_step(open, open, spent, 0, &[]), DayStep::GiveUp);
    }

    /// Regression (2026-11-14 review, HIGH + MEDIUM): three attempts are not
    /// spent in three minutes; a failed attempt waits 15, then 30 minutes.
    #[test]
    fn test_failed_attempt_backs_off_before_the_next() {
        assert_eq!(retry_backoff_secs(1), 900);
        assert_eq!(retry_backoff_secs(2), 1_800);
        assert_eq!(retry_backoff_secs(3), 3_600);
        let open = EXPORT_OPEN_SECS_IST;
        let st = DayState {
            attempts: 1,
            retry_at_unix: 10_000,
            ..DayState::default()
        };
        assert_eq!(
            session_day_step(open + 60, open, st, 9_999, &[]),
            DayStep::Wait
        );
        assert_eq!(
            session_day_step(open + 60, open, st, 10_000, &[]),
            DayStep::Run
        );
        assert_eq!(past_day_step(st, 9_999, true, true, false), DayStep::Wait);
        assert_eq!(past_day_step(st, 10_000, true, false, false), DayStep::Run);
    }

    #[test]
    fn test_past_day_waits_for_ready_until_its_last_chance() {
        let st = DayState::default();
        assert_eq!(past_day_step(st, 0, false, false, false), DayStep::Wait);
        assert_eq!(past_day_step(st, 0, true, false, false), DayStep::Run);
        assert_eq!(past_day_step(st, 0, false, true, false), DayStep::Run);
        let spent = DayState {
            attempts: MAX_ATTEMPTS_PER_DAY,
            ..st
        };
        assert_eq!(past_day_step(spent, 0, true, true, false), DayStep::GiveUp);
    }

    /// Regression (2026-11-14 third review, MEDIUM): a catch-up day never
    /// runs while a name repair rewrites it, nor (before the session day's
    /// midnight) while a run still to come tonight will reach it, even when
    /// forced; after midnight a forced day runs and names the pending repair.
    #[test]
    fn test_blocks_even_forced_holds_a_repair_even_on_a_forced_past_day() {
        let st = DayState::default();
        let running = reasons(&["contract_names_repair_running"]);
        let pending = reasons(&["contract_names_repair_pending"]);
        assert!(blocks_even_forced(&running, false, false));
        assert!(blocks_even_forced(&running, true, true));
        assert!(blocks_even_forced(&pending, false, false));
        assert!(!blocks_even_forced(&pending, true, false));
        assert!(!blocks_even_forced(
            &reasons(&["spill_pending:ticks"]),
            false,
            false
        ));
        assert_eq!(
            past_day_step(
                st,
                0,
                false,
                true,
                blocks_even_forced(&running, true, false)
            ),
            DayStep::Wait
        );
        assert_eq!(
            past_day_step(
                st,
                0,
                false,
                true,
                blocks_even_forced(&pending, true, false)
            ),
            DayStep::Run
        );
        let spent = DayState {
            attempts: MAX_ATTEMPTS_PER_DAY,
            ..st
        };
        assert_eq!(past_day_step(spent, 0, false, true, true), DayStep::GiveUp);
    }

    /// Regression (2026-11-14 third review, MEDIUM x2): a panic of the loop
    /// books the run in flight as a failed attempt (backoff, counted toward
    /// the give-up) and the running flag is cleared by its drop guard.
    #[test]
    fn test_book_panicked_run_counts_the_run_as_failed() {
        let day = NaiveDate::from_ymd_opt(2026, 11, 13).expect("d");
        let mut carry = LoopCarry::default();
        book_panicked_run(&mut carry, 100);
        assert!(carry.days.is_empty(), "nothing in flight, nothing booked");
        for n in 1..=MAX_ATTEMPTS_PER_DAY {
            carry.running = Some((
                day,
                DayState {
                    attempts: n,
                    ..carry.days.get(&day).copied().unwrap_or_default()
                },
            ));
            book_panicked_run(&mut carry, 100);
            assert!(carry.running.is_none());
            let st = carry.days.get(&day).copied().expect("booked");
            assert_eq!(st.attempts, n);
            assert_eq!(st.retry_at_unix, 100 + retry_backoff_secs(n));
        }
        let st = carry.days.get(&day).copied().expect("booked");
        assert_eq!(
            past_day_step(st, i64::MAX, true, true, false),
            DayStep::GiveUp,
            "a repeating panic gives the day up"
        );
        let flag = RunningFlag::set();
        assert!(export_running());
        drop(flag);
        assert!(!export_running());
    }

    /// Regression (2026-11-14 third review, MEDIUM): the export's floor is
    /// the larger of the after-close floor and the disk-pressure line.
    #[test]
    fn test_export_floor_bytes_includes_the_pressure_line() {
        let gb = 1_000_000_000_u64;
        let total = 150 * gb;
        let after_close =
            crate::dhan_feed_stack::deferred_depth_pass::after_close_floor_bytes(total);
        let floor = export_floor_bytes(total, 75);
        assert_eq!(floor, after_close.max(total / 4));
        assert!(floor >= total / 4, "30 GB free at 75% used is pressure");
        assert_eq!(export_floor_bytes(total, 100), after_close);
    }

    /// Regression (2026-11-15 audit, exportflow-1, HIGH): while the session
    /// day waits on a hard gate in this poll, a forced past day not at its
    /// last chance does not start; one at its last chance still runs, and
    /// once the session day no longer waits the past day runs.
    #[test]
    fn test_yield_to_session_day_keeps_past_days_behind_a_waiting_session_day() {
        let open = EXPORT_OPEN_SECS_IST;
        let session = session_day_step(
            open + 600,
            open,
            DayState::default(),
            0,
            &reasons(&["candles_not_final"]),
        );
        assert_eq!(session, DayStep::Wait);
        let session_pending = session == DayStep::Wait;
        let past = past_day_step(DayState::default(), 0, false, true, false);
        assert_eq!(past, DayStep::Run, "a forced past day is run-eligible");
        assert_eq!(
            yield_to_session_day(past, session_pending, false),
            DayStep::Wait,
            "not exported in the poll in which the session day waits"
        );
        assert_eq!(
            yield_to_session_day(past, session_pending, true),
            DayStep::Run,
            "a day at its last chance still runs"
        );
        assert_eq!(yield_to_session_day(past, false, false), DayStep::Run);
        for step in [DayStep::NotDue, DayStep::Wait, DayStep::GiveUp] {
            assert_eq!(yield_to_session_day(step, true, false), step);
        }
    }

    /// Regression (2026-11-14 review, HIGH x2): the session day is visited
    /// FIRST. Corrected 2026-11-15 (audit exportflow-1): visiting it first
    /// alone did not keep a catch-up backlog behind it; the loop also passes
    /// the session day's pending state to [`yield_to_session_day`].
    fn nd(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").expect("date")
    }

    /// Regression (daily-universe Quote 63, 2026-11-20): a held day released
    /// by a repair `.done` counts its catch-up window and force age from the
    /// `.done` date, so a repair finished days later still exports, and the
    /// release does not make it a last-chance forced run at once.
    #[test]
    fn test_regression_held_day_export_eligibility_from_done() {
        let released = [(nd("2026-11-20"), nd("2026-11-25"))];
        // Without the release, 20 Nov has left the window of 1 Dec.
        assert!(!visit_order(nd("2026-12-01")).contains(&nd("2026-11-20")));
        // With it, 20 Nov is visited (right after the session day) while the
        // window counted from 25 Nov holds it, and not after.
        let visit = visit_order_with_released(nd("2026-12-01"), &released);
        assert_eq!(visit.first(), Some(&nd("2026-12-01")));
        assert_eq!(visit.get(1), Some(&nd("2026-11-20")));
        assert_eq!(visit.len(), CATCH_UP_DAYS as usize + 1);
        assert!(
            !visit_order_with_released(nd("2026-12-02"), &released).contains(&nd("2026-11-20"))
        );
        // Still inside the ordinary window: not added twice.
        let inside = visit_order_with_released(nd("2026-11-24"), &released);
        assert_eq!(inside.iter().filter(|d| **d == nd("2026-11-20")).count(), 1);
        // A `.done` dated after the session day (a clock step) adds nothing.
        assert!(
            !visit_order_with_released(nd("2026-12-01"), &[(nd("2026-11-20"), nd("2026-12-05"))])
                .contains(&nd("2026-11-20"))
        );
        // On 26 Nov, 20 Nov counted from its own date is the oldest day of the
        // window (a last-chance forced run); counted from 25 Nov it is not.
        let all_sessions = |_: NaiveDate| true;
        assert!(last_window_chance_with(
            nd("2026-11-20"),
            nd("2026-11-26"),
            all_sessions
        ));
        let eligible = eligibility_day(nd("2026-11-20"), &released);
        assert_eq!(eligible, nd("2026-11-25"));
        assert!(!last_window_chance_with(
            eligible,
            nd("2026-11-26"),
            all_sessions
        ));
        assert!(
            nd("2026-11-26").signed_duration_since(eligible).num_days() < PAST_DAY_FORCE_AFTER_DAYS
        );
    }

    #[test]
    fn test_eligibility_day_and_visit_order_with_released_leave_other_days_alone() {
        let released = [(nd("2026-11-20"), nd("2026-11-25"))];
        assert_eq!(
            eligibility_day(nd("2026-11-19"), &released),
            nd("2026-11-19")
        );
        // A `.done` dated before its own day never moves the day earlier.
        assert_eq!(
            eligibility_day(nd("2026-11-20"), &[(nd("2026-11-20"), nd("2026-11-18"))]),
            nd("2026-11-20")
        );
        assert_eq!(
            visit_order_with_released(nd("2026-11-24"), &[]),
            visit_order(nd("2026-11-24"))
        );
    }

    #[test]
    fn test_left_window_report_wanted_skips_held_and_released_inside_window() {
        let released = [(nd("2026-11-20"), nd("2026-11-25"))];
        // Held: never reported as a missed export.
        assert!(!left_window_report_wanted(
            nd("2026-11-20"),
            nd("2026-11-27"),
            true,
            &[]
        ));
        // Released, still inside its window from the `.done` date.
        assert!(!left_window_report_wanted(
            nd("2026-11-20"),
            nd("2026-11-27"),
            false,
            &released
        ));
        // Released and past that window: reported like any other day.
        assert!(left_window_report_wanted(
            nd("2026-11-20"),
            nd("2026-12-02"),
            false,
            &released
        ));
        // An ordinary day past the window.
        assert!(left_window_report_wanted(
            nd("2026-11-18"),
            nd("2026-11-27"),
            false,
            &[]
        ));
    }

    /// Hostile review 2026-11-20: a day whose `.done` came a week or more
    /// after it leaves its window (counted from the `.done`) past the plain
    /// lookback, and is still checked for a DONE once.
    #[test]
    fn test_days_leaving_window_with_released_reports_a_late_done_day() {
        let released = [(nd("2026-11-20"), nd("2026-11-30"))];
        // 30 Nov left the window of 7 Dec; 20 Nov is past the plain lookback.
        assert!(!days_leaving_window(nd("2026-12-07")).contains(&nd("2026-11-20")));
        let days = days_leaving_window_with_released(nd("2026-12-07"), &released);
        assert!(days.contains(&nd("2026-11-20")), "{days:?}");
        assert!(left_window_report_wanted(
            nd("2026-11-20"),
            nd("2026-12-07"),
            false,
            &released
        ));
        // Still inside its window from the `.done` (3 Dec: oldest window day
        // 27 Nov): not reported, though its own date is in the plain list.
        assert!(
            days_leaving_window_with_released(nd("2026-12-03"), &released)
                .iter()
                .filter(|d| **d == nd("2026-11-20"))
                .count()
                <= 1,
            "listed at most once"
        );
        assert!(!left_window_report_wanted(
            nd("2026-11-20"),
            nd("2026-12-03"),
            false,
            &released
        ));
        // No released day: the plain list.
        assert_eq!(
            days_leaving_window_with_released(nd("2026-12-07"), &[]),
            days_leaving_window(nd("2026-12-07"))
        );
    }

    #[test]
    fn test_visit_order_is_session_day_first_then_oldest_first() {
        let d = NaiveDate::from_ymd_opt(2026, 11, 14).expect("date");
        let days = visit_order(d);
        assert_eq!(days.len(), 7);
        assert_eq!(days.first(), Some(&d));
        assert_eq!(
            days.get(1),
            Some(&NaiveDate::from_ymd_opt(2026, 11, 8).expect("d"))
        );
        assert_eq!(
            days.last(),
            Some(&NaiveDate::from_ymd_opt(2026, 11, 13).expect("d"))
        );
        assert_eq!(oldest_window_day(d), NaiveDate::from_ymd_opt(2026, 11, 8));
    }

    /// Regression (2026-11-14 review, HIGH): the candles are final only once
    /// the catch-up sweep passed the hourly 15:15 bar's end (16:15), the
    /// latest bucket of a normal day.
    #[test]
    fn test_candle_final_target_is_the_hourly_bar_end() {
        assert_eq!(candle_final_target_secs(TRADING), Some(16 * 3600 + 15 * 60));
        assert_eq!(
            candle_final_target_secs(SessionDayInfo {
                trading: false,
                muhurat_end_secs: None
            }),
            None
        );
        // A Muhurat session ending 19:15 ends an hourly bucket exactly.
        assert_eq!(candle_final_target_secs(MUHURAT), Some(19 * 3600 + 15 * 60));
        let day = 1_000 * 86_400_i64;
        let target = 16 * 3600 + 15 * 60;
        let floor = |sod: i64| Some((u32::try_from(day + sod).expect("u32"), 0));
        assert!(!candles_final(floor(15 * 3600 + 49 * 60), day, target));
        assert!(!candles_final(floor(i64::from(target) - 1), day, target));
        assert!(candles_final(floor(i64::from(target)), day, target));
        assert!(candles_final(None, day, target), "no live lane here");
        assert!(
            !candles_final(floor(-3_600), day, target),
            "yesterday's floor"
        );
    }

    #[test]
    fn test_hard_reasons_are_exact_labels() {
        assert!(has_hard_reason(&reasons(&["candles_not_final"])));
        assert!(!has_hard_reason(&reasons(&["wal_not_applied:ticks"])));
        assert!(!has_hard_reason(&[]));
    }

    #[test]
    fn test_spawn_brutex_export_loop_is_off_when_disabled() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        let off = rt.block_on(async {
            spawn_brutex_export_loop(
                QuestDbConfig {
                    host: "127.0.0.1".to_string(),
                    http_port: 9000,
                    pg_port: 8812,
                    ilp_port: 9009,
                },
                PartitionRetentionConfig::default(),
            )
        });
        assert!(off.is_none(), "default config has the export off");
        assert_eq!(
            day_start_fold_secs(NaiveDate::from_ymd_opt(1970, 1, 2).expect("d")),
            86_400
        );
    }

    fn gates() -> Gates {
        Gates {
            seal_applied: Some(true),
            candles_final: Some(true),
            repair: Some((RepairDayState::Clean, true)),
            repair_running: false,
            arrival_hours_open: Some(false),
            wal_backlog: Some(0),
            evening_replay_pending: false,
            depth_pass_floor_blocked: false,
        }
    }

    use crate::contract_name_repair_boot::RepairDayState;

    /// Regression (2026-11-14 evening audit, MEDIUM): a forced past day (two
    /// or more days old) waits while tonight's evening WAL replay is still to
    /// run, so shed frames of it replayed later never land in an
    /// already-exported partition. The oldest day of the window still runs
    /// (its last chance), and once the replay clears the forced day runs.
    #[test]
    fn test_blocks_even_forced_holds_a_forced_day_while_the_evening_replay_is_pending() {
        let st = DayState::default();
        let session = NaiveDate::from_ymd_opt(2026, 11, 13).expect("d");
        let forced_day = NaiveDate::from_ymd_opt(2026, 11, 11).expect("d");
        let oldest = oldest_window_day(session).expect("oldest");
        assert!(past_day_forced(forced_day, session) && forced_day != oldest);
        let replaying = compose_reasons(
            vec![],
            Gates {
                wal_backlog: Some(12),
                evening_replay_pending: true,
                ..gates()
            },
        );
        assert_eq!(replaying, reasons(&[WAL_REPLAY_HOLDS_FORCED]));
        let step = |day: NaiveDate, r: &[String], after_midnight: bool| {
            let blocked = blocks_even_forced(r, after_midnight, last_window_chance(day, session));
            past_day_step(st, 0, ready(r), past_day_forced(day, session), blocked)
        };
        for after_midnight in [false, true] {
            assert_eq!(
                step(forced_day, &replaying, after_midnight),
                DayStep::Wait,
                "a forced day waits for tonight's evening replay"
            );
            assert_eq!(
                step(oldest, &replaying, after_midnight),
                DayStep::Run,
                "the oldest window day still runs: its last chance"
            );
        }
        let cleared = compose_reasons(vec![], gates());
        assert_eq!(step(forced_day, &cleared, false), DayStep::Run);
        // A backlog no replay reaches tonight does not hold a forced day.
        let stuck = compose_reasons(
            vec![],
            Gates {
                wal_backlog: Some(12),
                ..gates()
            },
        );
        assert_eq!(step(forced_day, &stuck, false), DayStep::Run);
    }

    /// Regression (2026-11-14 evening audit second review, MEDIUM): a day's
    /// last chance is the last session evening that keeps it in the window,
    /// not only the calendar oldest day. Monday 16 Nov on Friday 20 Nov: the
    /// calendar oldest is Saturday 14, but the next session (Monday 23) has
    /// left the 16th out, so Friday is its last chance and it runs through a
    /// pending replay. On Thursday 19 it still has Friday, so it waits.
    #[test]
    fn test_last_window_chance_with_counts_only_later_session_days() {
        let weekdays = |d: NaiveDate| {
            use chrono::Datelike as _;
            d.weekday().number_from_monday() <= 5
        };
        let ymd = |d: u32| NaiveDate::from_ymd_opt(2026, 11, d).expect("d");
        let (mon, thu, fri) = (ymd(16), ymd(19), ymd(20));
        assert_ne!(oldest_window_day(fri), Some(mon));
        assert!(last_window_chance_with(mon, fri, weekdays));
        assert!(!last_window_chance_with(mon, thu, weekdays));
        // The calendar oldest day is always a last chance.
        for session in [thu, fri, ymd(23)] {
            let oldest = oldest_window_day(session).expect("d");
            assert!(last_window_chance_with(oldest, session, weekdays));
            assert!(last_window_chance_with(oldest, session, |_| true));
        }
        // A holiday that is the only later window day still in reach also
        // makes the evening a last chance.
        let holiday = |d: NaiveDate| weekdays(d) && d != ymd(23);
        assert!(last_window_chance_with(ymd(17), fri, holiday));
        assert!(!last_window_chance_with(ymd(17), fri, weekdays));
        // Every session day: the day before the last in-window one waits.
        assert!(!last_window_chance_with(ymd(17), ymd(18), |_| true));
        // Wired: a day at its last chance runs through a pending replay, one
        // that is not waits.
        let replaying = reasons(&[WAL_REPLAY_HOLDS_FORCED]);
        let st = DayState::default();
        let run = |day, session| {
            let last = last_window_chance_with(day, session, weekdays);
            past_day_step(
                st,
                0,
                ready(&replaying),
                true,
                blocks_even_forced(&replaying, false, last),
            )
        };
        assert_eq!(run(mon, fri), DayStep::Run);
        assert_eq!(run(mon, thu), DayStep::Wait);
        // The calendar version agrees on this week (no NSE holiday 16-23 Nov).
        assert_eq!(
            last_window_chance(mon, fri),
            last_window_chance_with(mon, fri, weekdays)
        );
        assert!(past_day_forced(mon, fri));
    }

    /// Regression (2026-11-14 review, HIGH x2 + MEDIUM x3): every gate is
    /// read into a reason, and each reason is HARD, soft or a NOTE as
    /// documented: shed frames a replay will still bring, and skipped depth
    /// the pass can still write, never let the session day seal; a backlog
    /// no replay reaches tonight, floor-blocked depth and an exhausted name
    /// repair are named in the manifest (complete false) without waiting.
    #[test]
    fn test_compose_reasons_labels_hard_soft_and_note() {
        assert!(compose_reasons(vec![], gates()).is_empty());
        let r = compose_reasons(
            vec![],
            Gates {
                wal_backlog: Some(12),
                evening_replay_pending: true,
                ..gates()
            },
        );
        assert_eq!(r, reasons(&["wal_backlog_replaying"]));
        assert!(has_hard_reason(&r));
        let r = compose_reasons(
            vec![],
            Gates {
                wal_backlog: Some(12),
                ..gates()
            },
        );
        assert_eq!(r, reasons(&["wal_backlog:12"]));
        assert!(!has_hard_reason(&r) && ready(&r) && !r.is_empty());
        let r = compose_reasons(
            vec![],
            Gates {
                wal_backlog: None,
                ..gates()
            },
        );
        assert_eq!(r, reasons(&["wal_backlog_unreadable"]));
        let marks = reasons(&["deferred_depth_marks"]);
        let r = compose_reasons(marks.clone(), gates());
        assert_eq!(r, reasons(&["deferred_depth_pass_running"]));
        assert!(has_hard_reason(&r));
        let r = compose_reasons(
            marks,
            Gates {
                depth_pass_floor_blocked: true,
                ..gates()
            },
        );
        assert_eq!(r, reasons(&["deferred_depth_marks_floor_blocked"]));
        assert!(ready(&r));
        let repair = |state, same| {
            compose_reasons(
                vec![],
                Gates {
                    repair: Some((state, same)),
                    ..gates()
                },
            )
        };
        assert_eq!(
            repair(RepairDayState::Pending, true),
            reasons(&["contract_names_unrepaired"])
        );
        assert_eq!(
            repair(RepairDayState::Pending, false),
            reasons(&["contract_names_repair_pending"])
        );
        assert!(!ready(&repair(RepairDayState::Pending, false)));
        let r = compose_reasons(
            vec![],
            Gates {
                repair_running: true,
                arrival_hours_open: Some(true),
                ..gates()
            },
        );
        assert_eq!(
            r,
            reasons(&["arrival_hours_open", "contract_names_repair_running"])
        );
        assert!(has_hard_reason(&r));
        assert_eq!(
            repair(RepairDayState::GaveUpWithFailures, true),
            reasons(&["contract_names_repair_failed"])
        );
        let r = compose_reasons(
            vec!["spill_pending:ticks".into()],
            Gates {
                seal_applied: Some(false),
                candles_final: Some(false),
                ..gates()
            },
        );
        assert_eq!(
            r,
            reasons(&[
                "candles_not_final",
                "seal_not_drained",
                "spill_pending:ticks"
            ])
        );
        // A past day reads no live-side gate.
        let past = Gates {
            seal_applied: None,
            candles_final: None,
            repair: None,
            ..gates()
        };
        assert!(compose_reasons(vec![], past).is_empty());
    }

    /// Quote 68 step 5: a day whose rows are partly only in the raw recording
    /// is never sealed while a segment of it is open or has no verified copy:
    /// not as the session day, not forced, not at its last chance. Every other
    /// day is untouched.
    #[test]
    fn test_with_raw_copies_holds_every_kind_of_day() {
        assert!(with_raw_copies(vec![], 0).is_empty());
        let held = with_raw_copies(reasons(&["wal_backlog:3"]), 2);
        assert_eq!(held, reasons(&[RAW_COPIES_HOLD, "wal_backlog:3"]));
        assert!(has_hard_reason(&held) && !ready(&held));
        let (st, open) = (DayState::default(), EXPORT_OPEN_SECS_IST);
        let late = open + EXPORT_SOFT_WAIT_SECS + 60;
        assert_eq!(
            session_day_step(late, open, st, 0, &held),
            DayStep::Wait,
            "the session day, past its soft wait"
        );
        for after_midnight in [false, true] {
            for last_chance in [false, true] {
                let blocked = blocks_even_forced(&held, after_midnight, last_chance);
                assert_eq!(
                    past_day_step(st, 0, ready(&held), true, blocked),
                    DayStep::Wait
                );
            }
        }
    }

    /// NOTE reasons never delay, but `ready` is about delay only: the
    /// manifest still names them, so the day is sealed `complete: false`.
    #[test]
    fn test_note_reasons_never_delays_but_stay_in_the_manifest() {
        let open = EXPORT_OPEN_SECS_IST;
        let notes = reasons(&[
            "wal_backlog:3",
            "deferred_depth_marks_floor_blocked",
            "contract_names_repair_failed",
            "wal_backlog_unreadable",
        ]);
        assert!(ready(&notes));
        assert_eq!(
            session_day_step(open, open, DayState::default(), 0, &notes),
            DayStep::Run
        );
        assert!(!ready(&reasons(&["spill_pending:ticks"])));
        for hard in HARD_REASONS {
            assert!(delays(hard), "{hard}");
        }
    }

    /// Regression (2026-11-14 review, HIGH): a past day not ready runs anyway
    /// two days on, so a weekend never hides its last chance (the oldest day
    /// of the window was the only forced one, and the box is off then).
    #[test]
    fn test_past_day_forced_two_days_on_and_across_a_weekend() {
        let mon = NaiveDate::from_ymd_opt(2026, 11, 16).expect("d");
        let tue = NaiveDate::from_ymd_opt(2026, 11, 17).expect("d");
        let wed = NaiveDate::from_ymd_opt(2026, 11, 18).expect("d");
        assert!(!past_day_forced(mon, tue), "one more evening of waiting");
        assert!(past_day_forced(mon, wed));
        let fri = NaiveDate::from_ymd_opt(2026, 11, 20).expect("d");
        let next_mon = NaiveDate::from_ymd_opt(2026, 11, 23).expect("d");
        assert!(past_day_forced(fri, next_mon));
        assert!(past_day_forced(
            oldest_window_day(next_mon).expect("d"),
            next_mon
        ));
        let st = DayState::default();
        assert_eq!(
            past_day_step(st, 0, false, past_day_forced(mon, wed), false),
            DayStep::Run
        );
    }

    /// Regression (2026-11-14 review, HIGH): a session day past the window
    /// is checked for a DONE (and reported without one) for a week, never a
    /// day before the export existed and never a closed day.
    #[test]
    fn test_days_leaving_window_start_at_first_export_day() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 9).expect("d");
        let days = days_leaving_window(d);
        let window = visit_order(d);
        for day in &days {
            assert!(!window.contains(day), "{day} is still in the window");
            assert!(*day >= first_export_day());
            assert!(export_open_secs(session_info(*day)).is_some());
            assert!(
                d.signed_duration_since(*day).num_days()
                    < CATCH_UP_DAYS + LEFT_WINDOW_LOOKBACK_DAYS
            );
        }
        assert!(
            days.contains(&NaiveDate::from_ymd_opt(2026, 12, 2).expect("d"))
                || export_open_secs(session_info(
                    NaiveDate::from_ymd_opt(2026, 12, 2).expect("d")
                ))
                .is_none(),
            "the day that just left is checked: {days:?}"
        );
        assert!(days_leaving_window(first_export_day()).is_empty());
    }

    /// Regression (2026-11-14 review, MEDIUM): one run's end is booked as
    /// documented: a stop is never an attempt, a disk stop waits, a failure
    /// backs off.
    #[test]
    fn test_apply_run_end_books_each_end() {
        let ran = DayState {
            attempts: 2,
            ..DayState::default()
        };
        let mut st = ran;
        apply_run_end(&mut st, RunEnd::Sealed, 100);
        assert!(st.sealed);
        let mut st = ran;
        apply_run_end(&mut st, RunEnd::StoppedWindow, 100);
        assert_eq!((st.attempts, st.retry_at_unix), (1, 0));
        let mut st = ran;
        apply_run_end(&mut st, RunEnd::StoppedDisk, 100);
        assert_eq!(
            (st.attempts, st.retry_at_unix),
            (1, 100 + DISK_STOP_RETRY_SECS)
        );
        let mut st = ran;
        apply_run_end(&mut st, RunEnd::StoppedWal, 100);
        assert_eq!(
            (st.attempts, st.retry_at_unix),
            (1, 100 + WAL_STOP_RETRY_SECS)
        );
        let mut st = ran;
        apply_run_end(&mut st, RunEnd::Failed, 100);
        assert_eq!(
            (st.attempts, st.retry_at_unix),
            (2, 100 + retry_backoff_secs(2))
        );
    }

    /// Regression (2026-12-24 audit, id 82): a run waits for a table's WAL
    /// exactly while the scheduler itself would still wait, never longer.
    #[test]
    fn test_wal_wait_open_ends_with_the_soft_wait_or_the_force() {
        let open = EXPORT_OPEN_SECS_IST;
        let end = open + EXPORT_SOFT_WAIT_SECS;
        assert!(wal_wait_open(true, open, open, false));
        assert!(wal_wait_open(true, end - 1, open, false));
        assert!(!wal_wait_open(true, end, open, false));
        // The scheduler runs an unready session day from the same second on.
        let behind = reasons(&["wal_not_applied:ticks"]);
        let st = DayState::default();
        assert_eq!(
            session_day_step(end - 1, open, st, 0, &behind),
            DayStep::Wait
        );
        assert_eq!(session_day_step(end, open, st, 0, &behind), DayStep::Run);
        // A past day (or the session day past its horizon) until forced.
        assert!(wal_wait_open(false, end, open, false));
        assert!(!wal_wait_open(false, end, open, true));
    }

    /// Regression (2026-11-14 review, MEDIUM): the archive leg opens after
    /// the archiver's no-sort window ends, so its first pass sorts against
    /// the export's objects (before, it opened at 15:40:02 inside a window
    /// that ran to 15:45 and copied each hour a second time).
    #[test]
    fn test_the_archive_leg_opens_after_the_archiver_sort_window() {
        let leg_open =
            crate::daily_archive_boot::window_open_secs_of_day("15:45:00").expect("open");
        let sort_end =
            tickvault_storage::partition_archive::daily_export::archiver_sort_end_secs(TRADING)
                .expect("end");
        assert!(leg_open >= sort_end, "leg {leg_open} < sort end {sort_end}");
    }

    /// Regression (2026-11-14 review, MEDIUM): the loop's wiring is pinned:
    /// it marks a run for the evening restart, reads every gate, routes a
    /// past day through the forced rule and books each end through
    /// `apply_run_end`.
    #[test]
    fn test_the_loop_marks_a_run_and_reads_every_gate() {
        let src = include_str!("brutex_export_boot.rs");
        // Up to the test module (the loop is the last item before it).
        let body = src
            .split("async fn run_export_loop")
            .nth(1)
            .and_then(|rest| rest.split("#[cfg(test)]").next())
            .expect("loop body");
        for want in [
            "export_window_open_at(",
            "export_open_secs_on(",
            "session_preopen_holds_catchup(",
            "today_reasons(ex, &exec_url, day, ssecs)",
            "past_reasons(ex, day)",
            "past_day_forced(eligible, session_day)",
            "let eligible = eligibility_day(day, &released);",
            "for day in visit {",
            "visit_order_with_released(session_day, &released)",
            "ready(&reasons)",
            "blocks_even_forced(&reasons, repair_window_closed, last_chance)",
            "let last_chance = last_window_chance(eligible, session_day);",
            "let running = RunningFlag::set();",
            "drop(running);",
            "c.running = days.get(&day)",
            "lock_carry(&carry).running = None;",
            "std::mem::take(&mut lock_carry(&carry).days)",
            "time_left: &time_left",
            "floor_for_total: &floor",
            "export_floor_bytes(total, high_water)",
            "open_from: arrival_open_from(day, now_date, now_secs)",
            "last_chance: forced",
            "wal_wait_open: wal_wait_open(is_session_day, ssecs, open, forced)",
            "StopReason::WalBehind",
            "\"outcome\" => \"failed\"",
            "crate::raw_only_boot::copies_waiting(",
            "RunEnd::StoppedDisk",
            "RunEnd::Failed",
            "report_days_left_window(",
        ] {
            assert!(body.contains(want), "run_export_loop lost `{want}`");
        }
        // 2026-11-15 audit, exportflow-1: a past day yields to a session
        // day still pending in this poll. Behaviour:
        // `test_yield_to_session_day_keeps_past_days_behind_a_waiting_session_day`.
        let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            compact.contains(
                "yield_to_session_day(past_day_step(*state,now_unix,ready(&reasons),forced,blocked),session_pending,last_chance,)"
            ),
            "a past day must yield to a pending session day"
        );
        // 2026-11-14 third review: the pending flag (which holds the box)
        // is set true only for a run, never before the Run arm.
        let run_arm = body.find("DayStep::Run =>").expect("run arm");
        let first_true = body
            .find("EXPORT_PENDING.store(true")
            .expect("pending set for a run");
        assert!(first_true > run_arm, "pending set before the Run arm");
        // Both flags start false, so a fresh process never holds the box.
        for want in [
            "static EXPORT_PENDING: AtomicBool = AtomicBool::new(false);",
            "static EXPORT_RUNNING: AtomicBool = AtomicBool::new(false);",
        ] {
            assert!(src.contains(want), "lost `{want}`");
        }
        // The panic arm clears both flags and books the run in flight.
        let spawn = src
            .split("pub fn spawn_brutex_export_loop(")
            .nth(1)
            .and_then(|rest| rest.split("/// IST midnight of `day`").next())
            .expect("spawn body");
        for want in [
            "EXPORT_PENDING.store(false",
            "EXPORT_RUNNING.store(false",
            "book_panicked_run(&mut lock_carry(&carry)",
            "run_export_loop(q, c, shared)",
        ] {
            assert!(spawn.contains(want), "the panic arm lost `{want}`");
        }
        let gates = src
            .split("fn common_gates(day: NaiveDate)")
            .nth(1)
            .and_then(|rest| rest.split("/// Readiness of the session day").next())
            .expect("common_gates body");
        for want in [
            "backlog_segments(",
            "evening_replay_pending()",
            "floor_blocked_since_unix()",
            "repair_run_covers_day(day)",
        ] {
            assert!(gates.contains(want), "common_gates lost `{want}`");
        }
        let today = src
            .split("async fn today_reasons(")
            .nth(1)
            .and_then(|rest| rest.split("/// Reports, once per process").next())
            .expect("today_reasons and past_reasons");
        // 2026-11-15 audit, exportflow-2 + Wave 47 RT3-C3 + Wave 48 C2: Choice B
        // arrival close, candle target, and session-aware repair window are wired live.
        for want in [
            "candle_final_target_secs_on(day, info)",
            "arrival_close_secs_on(day, info)",
            "repair_covered_state(day)",
            "repair_session_window_active(day, info, ssecs)",
            "repair_state_for(day, read_markers)",
        ] {
            assert!(today.contains(want), "readiness lost `{want}`");
        }
    }

    #[test]
    fn test_candle_final_target_secs_on_and_choice_b_live_horizon() {
        let mk = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).expect("valid date");
        let summer = mk(2026, 7, 15);
        let winter = mk(2026, 12, 16);
        let muhurat_only = SessionDayInfo {
            trading: false,
            muhurat_end_secs: Some(19 * 3_600 + 15 * 60),
        };
        let closed = SessionDayInfo {
            trading: false,
            muhurat_end_secs: None,
        };
        assert_eq!(
            candle_final_target_secs_on(summer, TRADING),
            Some(SECS_PER_DAY)
        );
        assert_eq!(
            candle_final_target_secs_on(winter, TRADING),
            Some(SECS_PER_DAY)
        );
        assert_eq!(
            candle_final_target_secs_on(winter, muhurat_only),
            candle_final_target_secs(muhurat_only)
        );
        assert_eq!(candle_final_target_secs_on(winter, closed), None);
        // Day D NEVER opens or seals at 16:15 IST on summer OR winter trading days.
        let at_1615 = 16 * 3_600 + 15 * 60;
        assert!(!export_window_open_on(summer, TRADING, at_1615));
        assert!(!export_window_open_on(winter, TRADING, at_1615));
        let summer_open = export_open_secs_on(summer, TRADING).expect("summer open");
        let winter_open = export_open_secs_on(winter, TRADING).expect("winter open");
        assert_eq!(summer_open, 84_960); // 23:36
        assert_eq!(winter_open, 86_460); // 00:01 D+1
        assert!(at_1615 < summer_open && at_1615 < winter_open);
        // 00:05..00:35 D+1 (86_700..88_500) retains `is_session_day` drain-hold
        // protection under BOTH summer and winter Choice B open times!
        for ssecs in [
            86_700_u32,
            tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST,
        ] {
            assert!(within_session_horizon(ssecs, summer_open));
            assert!(within_session_horizon(ssecs, winter_open));
        }
    }

    #[test]
    fn test_mcx_candle_final_target_secs_caps_at_midnight_summer_and_winter() {
        let mk = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).expect("valid date");
        let summer = mk(2026, 7, 15);
        let winter = mk(2026, 12, 16);
        // Hourly bucket holding 23:33:59 or 23:58:59 caps cleanly at 86_400 (24:00).
        assert_eq!(mcx_candle_final_target_secs(summer), SECS_PER_DAY);
        assert_eq!(mcx_candle_final_target_secs(winter), SECS_PER_DAY);
    }

    #[test]
    fn test_post_mcx_export_due_targets_day_d_across_0005_to_0035() {
        use tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST;
        let mk = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).expect("valid date");
        let mon_winter = mk(2026, 12, 28);
        let tue_winter = mk(2026, 12, 29);
        // 16:30 on trading day D: MCX still live -> not due.
        assert_eq!(
            post_mcx_export_due(mon_winter, 16 * 3_600 + 30 * 60),
            (mon_winter, 59_400, false)
        );
        // 23:40 winter: MCX still live until 23:55 -> not due.
        assert_eq!(
            post_mcx_export_due(mon_winter, 23 * 3_600 + 40 * 60),
            (mon_winter, 85_200, false)
        );
        // 23:40 summer (2026-07-15): past summer 23:34 + 2m = 23:36 -> due.
        let wed_summer = mk(2026, 7, 15);
        assert_eq!(
            post_mcx_export_due(wed_summer, 23 * 3_600 + 40 * 60),
            (wed_summer, 85_200, true)
        );
        // 00:05 D+1 (86_700) and 00:35 D+1 (88_500 = SCHEDULED_DAILY_STOP_SESSION_SECS_IST)
        // target trading day D (never empty D+1) and are due!
        assert_eq!(
            post_mcx_export_due(tue_winter, 5 * 60),
            (mon_winter, 86_700, true)
        );
        assert_eq!(
            post_mcx_export_due(tue_winter, 35 * 60),
            (mon_winter, SCHEDULED_DAILY_STOP_SESSION_SECS_IST, true)
        );
    }

    #[test]
    fn test_wave50_winter_preopen_holds_catchup_and_closes_0000_0059_leak() {
        let mk = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).expect("valid date");
        let winter_tue = mk(2026, 12, 15);
        let winter_sat = mk(2026, 12, 19);
        let winter_open = 86_460_u32; // 00:01 D+1 IST

        // Primary gate blocks winter 00:00:30 on Tue & Sat and opens at 00:01:00.
        assert!(!export_window_open_at(winter_tue, 30));
        assert!(export_window_open_at(winter_tue, 60));
        assert!(!export_window_open_at(winter_sat, 30));
        assert!(export_window_open_at(winter_sat, 60));

        // Defense-in-depth: during winter 00:00:30 (ssecs=86_430 < 86_460), an
        // unsealed/unheld/active session day marks session_pending = true so
        // non-last-chance catch-up days yield instead of preempting day D.
        let active = DayState::default();
        assert!(session_preopen_holds_catchup(
            true,
            86_430,
            winter_open,
            false,
            active,
            false
        ));
        let past_step = past_day_step(DayState::default(), 0, true, false, false);
        assert_eq!(past_step, DayStep::Run);
        assert_eq!(yield_to_session_day(past_step, true, false), DayStep::Wait);

        // Held, sealed, gave_up, or already-marked session day does NOT hold catch-up.
        assert!(!session_preopen_holds_catchup(
            true,
            86_430,
            winter_open,
            true,
            active,
            false
        ));
        assert!(!session_preopen_holds_catchup(
            true,
            86_430,
            winter_open,
            false,
            DayState {
                sealed: true,
                ..DayState::default()
            },
            false
        ));
        assert!(!session_preopen_holds_catchup(
            true,
            86_430,
            winter_open,
            false,
            DayState {
                gave_up: true,
                ..DayState::default()
            },
            false
        ));
        assert!(!session_preopen_holds_catchup(
            true,
            86_430,
            winter_open,
            false,
            active,
            true
        ));

        // Pre-market morning catch-up (07:45 IST < 08:30) and post-open (86_460)
        // never trigger pre-open hold.
        assert!(!session_preopen_holds_catchup(
            true,
            7 * 3_600 + 45 * 60,
            winter_open,
            false,
            active,
            false
        ));
        assert!(!session_preopen_holds_catchup(
            true,
            winter_open,
            winter_open,
            false,
            active,
            false
        ));
        assert!(!session_preopen_holds_catchup(
            false,
            86_430,
            winter_open,
            false,
            active,
            false
        ));
    }
}
