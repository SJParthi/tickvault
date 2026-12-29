//! The once-a-day after-close run of the contract name repair
//! ([`tickvault_storage::contract_name_repair`]).
//!
//! After the close (from [`REPAIR_START_SECS_OF_DAY_IST`], 15:50 IST) the
//! task repairs every day from today back [`REPAIR_LOOKBACK_DAYS`] days whose
//! contract files are still on disk: rows of feed `dhan` that carry no
//! `contract` get the name that day's files give them. It runs once per IST
//! day per process, and up to [`REPAIR_MAX_ATTEMPTS_PER_DAY`] times when a
//! run hits a failure; a boot after the close (the after-close deploy) runs it
//! after [`REPAIR_BOOT_GRACE_SECS`]. On a Muhurat date it starts no earlier than
//! five minutes after that session ends. A look at which QuestDB does not answer
//! is not a run: the next one tries again, until the Brutex export stops waiting.
//!
//! Why after the close: nothing writes the live tables then, so the repair
//! cannot race a live write, and the INSERT … SELECT it runs (one per table
//! per day) does not compete with the frame drain for QuestDB.
//!
//! Tables: every candle table the fold emits, `ticks`, `tick_quotes` (since
//! 2026-12-24) and `feed_aux_packets`. `market_depth` is left out on purpose
//! (about 1.5 billion rows a day).
//!
//! A day's names come from two files. When one of today's does not read, the
//! other still names its rows, and any row left blank keeps today's run from
//! ending clean (2026-12-24 audit: a lost contract file read as a clean day,
//! so the Brutex manifest did not name the blank option names).
//!
//! Honest limits:
//! - A day whose files are gone (kept 7 days) cannot be repaired.
//! - A day already copied to the cold bucket keeps blank names in that copy.
//! - A table is repaired only once QuestDB has applied every write to it and
//!   no new write has arrived for a poll interval; a table still being written
//!   is left for the next attempt.
//! - A writer that starts while a repair statement runs can still have its
//!   newer copy of a row replaced by the stored copy the statement read (see
//!   the storage module's limits). The boot grace keeps the after-deploy run
//!   clear of the boot's own frame-log replay.
//! - ⚠ ADDED 2026-11-15 (audit exportflow-2): the end of each day's repair
//!   (clean, or out of attempts) is written to a daily marker, so a process
//!   started after that day's midnight reads it. A process that restarts
//!   after midnight before its predecessor ended that day's repair still
//!   waits for the next evening's run (it never seals early).

use std::time::Duration;

use tracing::{info, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::market_hours::installed_muhurat_session_secs;
use tickvault_storage::contract_name_repair::{
    CONTRACT_NAME_REPAIR_REQUEST_TIMEOUT_SECS, NameRow, RepairDayTally, begin_repair_run,
    blank_rows_left, repair_contract_names_for_day,
};

/// How long after a session's last write the repair starts, so its final
/// writes have landed.
const REPAIR_AFTER_SESSION_SECS: u32 = 300;

/// Earliest IST second-of-day the repair runs: five minutes after the last
/// tick is persisted (15:45).
pub const REPAIR_START_SECS_OF_DAY_IST: u32 =
    tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST + REPAIR_AFTER_SESSION_SECS;

/// Days before today the repair also covers. Contract files are kept seven
/// days (`ARTIFACT_RETENTION_DAYS`), so a day older than this has no names to
/// give and is never tried. The partition archiver locks only partitions of
/// these days for the repair, so it reads the same storage constant.
pub const REPAIR_LOOKBACK_DAYS: u32 =
    tickvault_storage::contract_name_repair::CONTRACT_NAME_REPAIR_LOOKBACK_DAYS;

/// Wait after boot before the first check, so a boot's own frame-log replay
/// and seal drain have finished before the repair reads the tables (the 9 Oct
/// evening boots took about 16 minutes to replay). The repair also waits per
/// table until QuestDB reports it quiet.
pub const REPAIR_BOOT_GRACE_SECS: u64 = 1800;

/// Runs per IST day per process. A run with no failure ends the day; a run
/// with one is tried again at the next check, up to this many times.
pub const REPAIR_MAX_ATTEMPTS_PER_DAY: u32 = 3;

/// How often the task checks whether today's run is due outside the start window.
const REPAIR_CHECK_INTERVAL_SECS: u64 = 600;

/// Tightened poll interval when approaching or past `repair_start_secs` while
/// today's repair is still `Pending`, so winter repair fires at `00:04..00:05 D+1`
/// instead of waiting up to `00:14 D+1` (Wave 48 C2).
const REPAIR_NEAR_START_INTERVAL_SECS: u64 = 60;

/// Bound on the one question asked before a run: does QuestDB answer.
const DATABASE_PROBE_TIMEOUT_SECS: u64 = 10;

/// What this process has done today.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RepairRunState {
    /// The IST day the counts below belong to.
    pub day: Option<String>,
    /// Runs started on `day`.
    pub attempts: u32,
    /// A run on `day` ended with no failure.
    pub finished: bool,
}

impl RepairRunState {
    /// Record a run on `today` that ended with `failures`.
    pub fn record(&mut self, today: &str, failures: u32) {
        if self.day.as_deref() != Some(today) {
            *self = Self {
                day: Some(today.to_string()),
                ..Self::default()
            };
        }
        self.attempts = self.attempts.saturating_add(1);
        self.finished = self.finished || failures == 0;
    }
}

/// The IST days (days since 1970-01-01) whose after-close repair this
/// process ended: `finished` for a run with no failure, `unclean` for a day
/// whose attempts ran out with a failure left. Read by the daily Brutex
/// export (owner Quote 60), which never runs the session day before the
/// repair ended, and names an unclean one in its manifest (2026-11-14
/// review: an exhausted day had read as cleanly finished, so a day could be
/// sealed complete with blank contract names).
pub(crate) struct RepairDayCells {
    finished: std::sync::atomic::AtomicI64,
    unclean: std::sync::atomic::AtomicI64,
}

impl RepairDayCells {
    /// Nothing ended yet.
    pub(crate) const fn new() -> Self {
        Self {
            finished: std::sync::atomic::AtomicI64::new(i64::MIN),
            unclean: std::sync::atomic::AtomicI64::new(i64::MIN),
        }
    }
}

/// This process's repair days.
static REPAIR_DAYS: RepairDayCells = RepairDayCells::new();

/// How a day's after-close name repair stands in this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairDayState {
    /// Still running, or not run yet.
    Pending,
    /// A run ended with no failure.
    Clean,
    /// Every attempt ran and a failure is left: names may still be blank.
    GaveUpWithFailures,
}

/// Days since 1970-01-01 of an IST `YYYY-MM-DD`; `None` for a bad date.
fn repair_day_key(day: &str) -> Option<i64> {
    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .ok()
        .map(|d| {
            d.signed_duration_since(chrono::NaiveDate::default())
                .num_days()
        })
}

/// Records that `today`'s repair is over for this process when `state` says
/// so: finished cleanly, or out of attempts with a failure left. O(1).
fn note_repair_over(cells: &RepairDayCells, today: &str, state: &RepairRunState) {
    let Some(key) = repair_day_key(today) else {
        return;
    };
    if state.finished {
        cells
            .finished
            .fetch_max(key, std::sync::atomic::Ordering::Relaxed);
    } else if state.attempts >= REPAIR_MAX_ATTEMPTS_PER_DAY {
        cells
            .unclean
            .fetch_max(key, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Records one finished run of `today` and, when the day is over for this
/// process, publishes it to the Brutex export's readiness gate (owner
/// Quote 60). The repair loop's only bookkeeping call (pinned by
/// `test_the_repair_loop_publishes_through_record_run`). O(1).
fn record_run(cells: &RepairDayCells, state: &mut RepairRunState, today: &str, failures: u32) {
    state.record(today, failures);
    note_repair_over(cells, today, state);
}

/// `day`'s state in `cells`. A clean run wins over an earlier exhaustion of
/// the same day. O(1).
fn state_in(cells: &RepairDayCells, day: chrono::NaiveDate) -> RepairDayState {
    let key = day
        .signed_duration_since(chrono::NaiveDate::default())
        .num_days();
    if cells.finished.load(std::sync::atomic::Ordering::Relaxed) == key {
        RepairDayState::Clean
    } else if cells.unclean.load(std::sync::atomic::Ordering::Relaxed) == key {
        RepairDayState::GaveUpWithFailures
    } else {
        RepairDayState::Pending
    }
}

/// How `day`'s names stand against this process's repair runs, counting a
/// run of a LATER day whose lookback reaches it (2026-11-14 third review):
/// the newest cleanly finished run of a day from `day` to
/// [`REPAIR_LOOKBACK_DAYS`] after it makes `day` `Clean` (it named every
/// blank its files can name, so no later run rewrites it); else the newest
/// exhausted run in that reach makes it `GaveUpWithFailures`; else
/// `Pending` (a run still to come may rewrite it). The cells keep only the
/// newest day of each kind, so an older clean run beside a newer one out of
/// reach reads `Pending` (the direction that waits). O(1).
fn covered_state_in(cells: &RepairDayCells, day: chrono::NaiveDate) -> RepairDayState {
    let key = day
        .signed_duration_since(chrono::NaiveDate::default())
        .num_days();
    let in_reach = |run: i64| run >= key && run - key <= i64::from(REPAIR_LOOKBACK_DAYS);
    if in_reach(cells.finished.load(std::sync::atomic::Ordering::Relaxed)) {
        RepairDayState::Clean
    } else if in_reach(cells.unclean.load(std::sync::atomic::Ordering::Relaxed)) {
        RepairDayState::GaveUpWithFailures
    } else {
        RepairDayState::Pending
    }
}

/// The daily marker task a CLEAN end of a day's repair is persisted under
/// (2026-11-15 audit, exportflow-2), so a process that starts after that
/// day's IST midnight (an evening-drain restart) still knows it. The cells
/// above live only in the process that ran the repair.
pub const REPAIR_CLEAN_MARKER_TASK: &str = "contract_name_repair_clean";

/// The daily marker task an exhausted day's repair (attempts used up with a
/// failure left) is persisted under (2026-11-15 audit, exportflow-2).
pub const REPAIR_UNCLEAN_MARKER_TASK: &str = "contract_name_repair_unclean";

/// The marker task to write for `state` once its day's repair is over in this
/// process: clean, or out of attempts with a failure left; `None` while it is
/// not over. Pure, O(1).
fn repair_over_marker_task(state: &RepairRunState) -> Option<&'static str> {
    if state.finished {
        Some(REPAIR_CLEAN_MARKER_TASK)
    } else if state.attempts >= REPAIR_MAX_ATTEMPTS_PER_DAY {
        Some(REPAIR_UNCLEAN_MARKER_TASK)
    } else {
        None
    }
}

/// `cells_state` (this process's view of `day`) with the persisted markers
/// read only when this process has not ended that day's repair itself
/// (`Pending` in the cells). This process's own end is the freshest, so it
/// wins (2026-11-15 review: an older clean marker of an earlier process beat
/// this process's later exhausted run and sealed the day complete). With the
/// cells `Pending`: a clean marker alone makes it `Clean`, an unclean one
/// (alone or beside a clean one) `GaveUpWithFailures`, none leaves it
/// `Pending` (the direction that waits). Both markers exist only when a
/// removal in [`persist_repair_over_with`] or [`clear_day_markers_with`]
/// failed, so the failure is kept. O(1) plus at most two marker reads.
fn state_with_markers(
    cells_state: RepairDayState,
    day: chrono::NaiveDate,
    marker_exists: impl Fn(&str, chrono::NaiveDate) -> bool,
) -> RepairDayState {
    if cells_state != RepairDayState::Pending {
        return cells_state;
    }
    if marker_exists(REPAIR_UNCLEAN_MARKER_TASK, day) {
        RepairDayState::GaveUpWithFailures
    } else if marker_exists(REPAIR_CLEAN_MARKER_TASK, day) {
        RepairDayState::Clean
    } else {
        RepairDayState::Pending
    }
}

/// [`covered_state_in`] on this process's repair days (owner Quote 60):
/// what the Brutex export reads for a catch-up day. O(1).
#[must_use]
// TEST-EXEMPT: a load of the process cells; the rule is test_covered_state_counts_a_later_run_that_reaches_the_day
pub fn repair_covered_state(day: chrono::NaiveDate) -> RepairDayState {
    covered_state_in(&REPAIR_DAYS, day)
}

/// How the after-close name repair of `day` stands (owner Quote 60): this
/// process's cells, and once `after_midnight` (the clock is past `day`'s
/// date, so this process can no longer run that day's repair) also the
/// markers a process that ended it persisted (2026-11-15 audit,
/// exportflow-2: an evening-drain restart after midnight read `Pending`
/// until the next evening's repair, about 15 hours later). On `day`'s own
/// date this process runs its own repair and waits for it, as before. O(1)
/// plus at most two marker reads.
#[must_use]
// TEST-EXEMPT: a load of the process cells and the markers; the rules are test_repair_state_is_set_only_when_the_day_is_over and test_state_with_markers_reads_a_persisted_end_after_midnight
pub fn repair_state_for(day: chrono::NaiveDate, after_midnight: bool) -> RepairDayState {
    let cells = state_in(&REPAIR_DAYS, day);
    if after_midnight {
        state_with_markers(cells, day, crate::daily_task_marker::daily_marker_exists)
    } else {
        cells
    }
}

/// When `session_date`'s repair may start (Wave 47, RT3-H1): on a regular
/// trading day, five minutes after MCX Choice B's persist end
/// (`23:39` summer / `00:04 D+1` winter session-secs) so repair never races
/// live MCX capture at `15:50 IST` or misses evening blank MCX names; on a
/// non-trading / Muhurat-only day, [`REPAIR_START_SECS_OF_DAY_IST`]; always at
/// least five minutes after any Muhurat session's end. Pure, O(1).
fn repair_start_secs(
    session_date: chrono::NaiveDate,
    is_trading_day: bool,
    muhurat_end_secs: Option<u32>,
) -> u32 {
    let base = if tickvault_common::market_hours::has_mcx_evening_session_on(
        session_date,
        is_trading_day,
        false,
        false,
    ) {
        tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(session_date)
            .saturating_add(REPAIR_AFTER_SESSION_SECS)
    } else {
        REPAIR_START_SECS_OF_DAY_IST
    };
    muhurat_end_secs.map_or(base, |end| {
        end.saturating_add(REPAIR_AFTER_SESSION_SECS).max(base)
    })
}

/// Crate-visible wrapper around [`repair_start_secs`] so `brutex_export_boot`,
/// `daily_archive_boot`, and `drain_hold` share the single authoritative
/// repair start time. Pure, O(1).
#[must_use]
pub(crate) fn repair_start_secs_for(
    session_date: chrono::NaiveDate,
    is_trading_day: bool,
    muhurat_end_secs: Option<u32>,
) -> u32 {
    repair_start_secs(session_date, is_trading_day, muhurat_end_secs)
}

/// Seconds to sleep before the next repair check (Wave 48 C2): uses
/// [`REPAIR_NEAR_START_INTERVAL_SECS`] (`60s`) when approaching within one
/// normal poll interval of `start_secs` or already at/past `start_secs` while
/// today's repair is still pending, so winter repair fires at `00:04..00:05 D+1`
/// instead of waiting up to `00:14 D+1`. Outside that window (or once settled)
/// keeps [`REPAIR_CHECK_INTERVAL_SECS`] (`600s`). Pure, O(1).
#[must_use]
pub fn next_repair_poll_secs(now_session_secs: u32, start_secs: u32, still_pending: bool) -> u64 {
    if !still_pending {
        return REPAIR_CHECK_INTERVAL_SECS;
    }
    if now_session_secs >= start_secs {
        return REPAIR_NEAR_START_INTERVAL_SECS;
    }
    let remaining = u64::from(start_secs.saturating_sub(now_session_secs));
    if remaining <= REPAIR_CHECK_INTERVAL_SECS {
        remaining.clamp(1, REPAIR_NEAR_START_INTERVAL_SECS)
    } else {
        REPAIR_CHECK_INTERVAL_SECS
    }
}

/// Until when a run waits for a QuestDB that does not answer: the export's
/// soft wait, counted from the repair's start (the export's window opens
/// within minutes of it). After that a run is made and counted whatever the
/// answer, so a database that never comes back still ends the day. Pure, O(1).
fn database_wait_ends_secs(
    session_date: chrono::NaiveDate,
    is_trading_day: bool,
    muhurat_end_secs: Option<u32>,
) -> u32 {
    repair_start_secs(session_date, is_trading_day, muhurat_end_secs)
        .saturating_add(crate::brutex_export_boot::EXPORT_SOFT_WAIT_SECS)
}

/// Whether QuestDB answers one trivial statement within
/// [`DATABASE_PROBE_TIMEOUT_SECS`]. Cold, at most once per check.
async fn database_answers(client: &reqwest::Client, url: &str) -> bool {
    client
        .get(url)
        .query(&[("query", "select 1")])
        .timeout(Duration::from_secs(DATABASE_PROBE_TIMEOUT_SECS))
        .send()
        .await
        .is_ok_and(|response| response.status().is_success())
}

/// `true` when the repair should run now: today's session (including live MCX
/// Choice B on regular trading days, plus `muhurat_end_secs` on a Muhurat date)
/// is over, and today has neither finished nor used up
/// [`REPAIR_MAX_ATTEMPTS_PER_DAY`].
#[must_use]
pub fn repair_is_due(
    secs_of_day_ist: u32,
    today: &str,
    state: &RepairRunState,
    muhurat_end_secs: Option<u32>,
) -> bool {
    let Ok(session_date) = chrono::NaiveDate::parse_from_str(today, "%Y-%m-%d") else {
        return false;
    };
    let is_trading_day =
        tickvault_storage::partition_archive::daily_export::session_info(session_date).trading;
    if secs_of_day_ist < repair_start_secs(session_date, is_trading_day, muhurat_end_secs) {
        return false;
    }
    if state.day.as_deref() != Some(today) {
        return true;
    }
    !state.finished && state.attempts < REPAIR_MAX_ATTEMPTS_PER_DAY
}

/// `today` and the [`REPAIR_LOOKBACK_DAYS`] days before it, newest first, as
/// `YYYY-MM-DD`. Empty when `today` does not parse.
#[must_use]
pub fn repair_days(today: &str) -> Vec<String> {
    let Ok(mut day) = chrono::NaiveDate::parse_from_str(today, "%Y-%m-%d") else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(REPAIR_LOOKBACK_DAYS as usize + 1);
    for _ in 0..=REPAIR_LOOKBACK_DAYS {
        out.push(day.format("%Y-%m-%d").to_string());
        let Some(prev) = day.pred_opt() else {
            break;
        };
        day = prev;
    }
    out
}

/// The tables the repair visits: every emitted candle table, `ticks`,
/// `tick_quotes` and `feed_aux_packets`.
#[must_use]
pub fn repair_tables() -> Vec<&'static str> {
    let mut tables = tickvault_storage::shadow_persistence::emitted_candle_table_names();
    tables.push(tickvault_storage::tick_persistence::TICKS_TABLE);
    tables.push(tickvault_storage::tick_quotes_persistence::TICK_QUOTES_TABLE);
    tables.push(tickvault_storage::feed_aux_persistence::FEED_AUX_PACKETS_TABLE);
    tables
}

/// The `/exec` URL of the configured QuestDB.
#[must_use]
pub fn exec_url(config: &QuestDbConfig) -> String {
    format!("http://{}:{}/exec", config.host, config.http_port)
}

/// Whether a name file of `day` that does not read fails the run: only for
/// the run's own day, and only when rows are left without a name (or QuestDB
/// did not say). An older day's lost file can never come back, so it must not
/// keep every later day from ending clean. Pure, O(1).
fn missing_names_fail_the_run(is_today: bool, blank_rows_left: Option<u64>) -> bool {
    is_today && blank_rows_left != Some(0)
}

/// Repair every day of [`repair_days`] whose files still read. Returns the
/// summed tally. The run's days are published to the partition archiver for
/// as long as it lasts ([`begin_repair_run`]), so a run that crosses IST
/// midnight keeps its oldest day locked.
async fn run_once(client: &reqwest::Client, url: &str, today: &str) -> RepairDayTally {
    let _run_days = begin_repair_run(today);
    let tables = repair_tables();
    let mut total = RepairDayTally::default();
    for day in repair_days(today) {
        let found = crate::dhan_contract_universe::contract_names_for_day(&day);
        let is_today = day == today;
        if found.labels.is_empty() && !is_today {
            // No file of that day: a weekend, or older than the files kept.
            continue;
        }
        let names: Vec<NameRow<'_>> = found
            .labels
            .iter()
            .map(|((security_id, segment), contract)| NameRow {
                security_id: *security_id,
                segment,
                contract,
            })
            .collect();
        let mut tally = repair_contract_names_for_day(client, url, &day, &names, &tables).await;
        if found.incomplete() {
            let left = if is_today {
                blank_rows_left(client, url, &day, &tables).await
            } else {
                None
            };
            let failed = missing_names_fail_the_run(is_today, left);
            if failed {
                tally.failures = tally.failures.saturating_add(1);
            }
            warn!(
                day = %day,
                symbol_map_error = found.symbol_map_error.as_deref().unwrap_or("none"),
                contract_file_error = found.contract_file_error.as_deref().unwrap_or("none"),
                blank_rows_left = ?left,
                counted_as_failure = failed,
                "contract name repair: a file with this day's names does not read, so rows \
                 it would have named stay blank"
            );
        }
        info!(
            day = %day,
            names = names.len(),
            rows_restored = tally.rows_restored,
            tables_repaired = tally.tables_repaired,
            tables_clean = tally.tables_clean,
            tables_skipped = tally.tables_skipped,
            failures = tally.failures,
            names_refused = tally.names_refused,
            "contract name repair: day checked"
        );
        total.rows_restored = total.rows_restored.saturating_add(tally.rows_restored);
        total.tables_repaired += tally.tables_repaired;
        total.tables_clean += tally.tables_clean;
        total.tables_skipped += tally.tables_skipped;
        total.failures += tally.failures;
        total.names_refused = total.names_refused.saturating_add(tally.names_refused);
    }
    total
}

/// Removes `task`'s marker for `day`; an absent marker is not an error.
/// One file removal, cold.
fn remove_repair_marker(task: &str, day: chrono::NaiveDate) -> std::io::Result<()> {
    match std::fs::remove_file(crate::daily_task_marker::daily_marker_path(task, day)) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Writes `task`'s marker for `day` (the production write behind the two
/// helpers below). One small file write, cold.
fn write_repair_marker(task: &str, day: chrono::NaiveDate) -> std::io::Result<()> {
    crate::daily_task_marker::try_write_daily_marker(task, day).map(|_durability| ())
}

/// Clears `today`'s two markers before this process's first run of today
/// (2026-11-15 review: a same-date restart runs the repair again, and an
/// earlier process's clean marker read `Clean` while that rerun was still
/// going or after it failed). With no marker the day reads `Pending` (it
/// waits) until this run ends. A removal that fails can leave a marker an
/// earlier process wrote, so the unclean marker is written then: the day
/// reads `GaveUpWithFailures` (the failure note is kept) until this run
/// ends, never `Clean`. Honest limit: if that write fails too, an old clean
/// marker can stand while the rerun goes. At most three file operations,
/// once per process per day, cold.
fn clear_day_markers_with(
    today: &str,
    remove: impl Fn(&str, chrono::NaiveDate) -> std::io::Result<()>,
    write: impl Fn(&str, chrono::NaiveDate) -> std::io::Result<()>,
) {
    let Ok(day) = chrono::NaiveDate::parse_from_str(today, "%Y-%m-%d") else {
        return;
    };
    let unclean = remove(REPAIR_UNCLEAN_MARKER_TASK, day);
    let clean = remove(REPAIR_CLEAN_MARKER_TASK, day);
    if let Some(err) = unclean.err().or(clean.err()) {
        let written = write(REPAIR_UNCLEAN_MARKER_TASK, day);
        warn!(
            %day,
            error = %err,
            unclean_marker_written = written.is_ok(),
            "contract name repair: an earlier end of the day's repair could not be cleared \
             before this rerun; the day reads as failed until this run ends"
        );
    }
}

/// [`clear_day_markers_with`] on the real marker folder.
fn clear_day_markers(today: &str) {
    clear_day_markers_with(today, remove_repair_marker, write_repair_marker);
}

/// Persists the end of `today`'s repair for a later process (2026-11-15
/// audit, exportflow-2): one daily marker ([`repair_over_marker_task`]) once
/// the day is over in this process; nothing while it is not. The OTHER marker
/// is removed first (2026-11-15 review), so the latest end wins: markers carry
/// no order across processes. A failed removal leaves both, which reads
/// `GaveUpWithFailures` ([`state_with_markers`]); a failed write leaves this
/// marker absent, so a later process reads `Pending` and waits (the safe
/// direction). At most two small file operations, once per run, cold.
fn persist_repair_over_with(
    state: &RepairRunState,
    today: &str,
    remove: impl Fn(&str, chrono::NaiveDate) -> std::io::Result<()>,
    write: impl Fn(&str, chrono::NaiveDate) -> std::io::Result<()>,
) {
    let Some(task) = repair_over_marker_task(state) else {
        return;
    };
    let Ok(day) = chrono::NaiveDate::parse_from_str(today, "%Y-%m-%d") else {
        return;
    };
    let other = if task == REPAIR_CLEAN_MARKER_TASK {
        REPAIR_UNCLEAN_MARKER_TASK
    } else {
        REPAIR_CLEAN_MARKER_TASK
    };
    if let Err(err) = remove(other, day) {
        warn!(
            %day,
            task = other,
            error = %err,
            "contract name repair: an earlier end of the day's repair was not removed; \
             a process started after midnight reads the day as failed"
        );
    }
    if let Err(err) = write(task, day) {
        warn!(
            %day,
            task,
            error = %err,
            "contract name repair: the end of the day's repair was not persisted; a \
             process started after midnight waits for the next run that reaches the day"
        );
    }
}

/// [`persist_repair_over_with`] on the real marker folder.
fn persist_repair_over(state: &RepairRunState, today: &str) {
    persist_repair_over_with(state, today, remove_repair_marker, write_repair_marker);
}

/// The outcome label of a finished run.
#[must_use]
pub fn run_outcome(failures: u32) -> &'static str {
    if failures == 0 { "ok" } else { "partial" }
}

/// Resolves the logical trading session day and session-extended seconds since
/// that trading day's midnight for `(date_ist, secs_of_day_ist)` (Wave 47,
/// Quote 71).
///
/// Post-MCX checks firing between `00:00` and `07:30 D+1` (including `00:05` =
/// `86_700` through `00:35` = `88_500` session secs) target trading day `D`
/// rather than empty `D+1`. Pure, O(1).
#[must_use]
pub fn repair_session_day_and_secs(
    date_ist: chrono::NaiveDate,
    secs_of_day_ist: u32,
) -> (chrono::NaiveDate, u32) {
    if secs_of_day_ist >= crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST {
        return (date_ist, secs_of_day_ist);
    }
    let session_day =
        tickvault_common::session_window::archive_session_day(date_ist, secs_of_day_ist);
    if session_day == date_ist {
        return (date_ist, secs_of_day_ist);
    }
    (
        session_day,
        tickvault_common::session_window::session_secs_since_trading_day_midnight(secs_of_day_ist),
    )
}

/// Runs forever: after the boot grace, checks every
/// `REPAIR_CHECK_INTERVAL_SECS` and repairs once per IST day after the
/// close (retrying a run that hit a failure). Spawned once per process.
// TEST-EXEMPT: an endless timer loop over a live QuestDB; its decisions are the pure `repair_is_due` / `RepairRunState::record` / `run_outcome` / `repair_days` / `repair_tables` / `repair_session_day_and_secs`, each tested below.
pub async fn run_contract_name_repair_loop(config: QuestDbConfig) {
    // Registered at zero so a first failure is a rise from 0, not a new series.
    for outcome in ["ok", "partial"] {
        metrics::counter!("tv_contract_name_repair_runs_total", "outcome" => outcome).increment(0);
    }
    metrics::counter!("tv_contract_name_repair_rows_total").increment(0);
    let url = exec_url(&config);
    tokio::time::sleep(Duration::from_secs(REPAIR_BOOT_GRACE_SECS)).await;
    let mut client: Option<reqwest::Client> = None;
    let mut state = RepairRunState::default();
    loop {
        if client.is_none() {
            match tickvault_storage::http_client::build_probe_client(
                CONTRACT_NAME_REPAIR_REQUEST_TIMEOUT_SECS,
            ) {
                Ok(built) => client = Some(built),
                Err(err) => warn!(
                    ?err,
                    "contract name repair: no HTTP client yet, trying again at the next check"
                ),
            }
        }
        let ist_now_dt =
            chrono::Utc::now().with_timezone(&tickvault_common::trading_calendar::ist_offset());
        let (session_date, now) = repair_session_day_and_secs(
            ist_now_dt.date_naive(),
            chrono::Timelike::num_seconds_from_midnight(&ist_now_dt.time()),
        );
        let today = session_date.format("%Y-%m-%d").to_string();
        let is_trading_day =
            tickvault_storage::partition_archive::daily_export::session_info(session_date).trading;
        let muhurat_end = installed_muhurat_session_secs(session_date).map(|(_, end)| end);
        let start_secs = repair_start_secs(session_date, is_trading_day, muhurat_end);
        let still_pending = state.day.as_deref() != Some(today.as_str())
            || (!state.finished && state.attempts < REPAIR_MAX_ATTEMPTS_PER_DAY);
        if let Some(client) = client.as_ref()
            && repair_is_due(now, &today, &state, muhurat_end)
        {
            // A run no database answered is not one of the day's three: they
            // were used up in 20 minutes, and the day was then sealed with
            // blank names although the database came back.
            if now < database_wait_ends_secs(session_date, is_trading_day, muhurat_end)
                && !database_answers(client, &url).await
            {
                warn!(
                    "contract name repair: QuestDB does not answer; trying again at the next \
                     check, not counted as a run"
                );
                let poll = next_repair_poll_secs(now, start_secs, still_pending);
                tokio::time::sleep(Duration::from_secs(poll)).await;
                continue;
            }
            // 2026-11-15 review: an earlier process's end of today must not
            // stand while this process reruns today's repair.
            if state.day.as_deref() != Some(today.as_str()) {
                clear_day_markers(&today);
            }
            let total = run_once(client, &url, &today).await;
            let outcome = run_outcome(total.failures);
            metrics::counter!("tv_contract_name_repair_runs_total", "outcome" => outcome)
                .increment(1);
            record_run(&REPAIR_DAYS, &mut state, &today, total.failures);
            persist_repair_over(&state, &today);
            info!(
                rows_restored = total.rows_restored,
                failures = total.failures,
                attempt = state.attempts,
                outcome,
                "contract name repair: after-close run finished"
            );
        }
        let still_pending = state.day.as_deref() != Some(today.as_str())
            || (!state.finished && state.attempts < REPAIR_MAX_ATTEMPTS_PER_DAY);
        let poll = next_repair_poll_secs(now, start_secs, still_pending);
        tokio::time::sleep(Duration::from_secs(poll)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_repair_is_due_only_after_the_close_and_once_a_day() {
        // 2026-10-12 is a Monday in US DST summer -> MCX persist end = 23:34,
        // repair starts at 23:39 IST (never racing live MCX at 15:50 IST!).
        let summer_start = 23 * 3_600 + 39 * 60;
        let fresh = RepairRunState::default();
        assert!(!repair_is_due(
            REPAIR_START_SECS_OF_DAY_IST,
            "2026-10-12",
            &fresh,
            None
        ));
        assert!(!repair_is_due(summer_start - 1, "2026-10-12", &fresh, None));
        assert!(repair_is_due(summer_start, "2026-10-12", &fresh, None));
        let mut done = RepairRunState::default();
        done.record("2026-10-09", 0);
        assert!(repair_is_due(summer_start + 60, "2026-10-12", &done, None));
        done.record("2026-10-12", 0);
        assert!(!repair_is_due(summer_start + 60, "2026-10-12", &done, None));
        // Winter trading day (2026-12-16): MCX persist end = 23:59 -> repair at 00:04 D+1 (86_640).
        let winter_start = 86_400 + 4 * 60;
        assert!(!repair_is_due(
            REPAIR_START_SECS_OF_DAY_IST,
            "2026-12-16",
            &fresh,
            None
        ));
        assert!(!repair_is_due(winter_start - 1, "2026-12-16", &fresh, None));
        assert!(repair_is_due(winter_start, "2026-12-16", &fresh, None));
    }

    /// Regression (2026-12-24 + Wave 47 RT3-H1): for a weekend evening Muhurat
    /// session repair waits until 5m after Muhurat ends; on regular trading
    /// days it waits until 5m after MCX Choice B persist ends (`23:39` summer
    /// / `00:04 D+1` winter).
    #[test]
    fn test_repair_waits_for_an_evening_muhurat_session_to_end() {
        let fresh = RepairRunState::default();
        let end = Some(19 * 3_600 + 15 * 60);
        // 2026-11-08 is a Sunday (Muhurat-only non-trading day).
        let sunday_muhurat = chrono::NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        let due = |h: u32, m: u32| repair_is_due(h * 3_600 + m * 60, "2026-11-08", &fresh, end);
        assert!(!due(15, 50) && !due(17, 45) && !due(19, 19));
        assert!(due(19, 20));
        // On a non-trading day, an afternoon session before 15:50 keeps 15:50.
        assert_eq!(
            repair_start_secs(sunday_muhurat, false, Some(15 * 3_600 + 40 * 60)),
            REPAIR_START_SECS_OF_DAY_IST
        );
        assert_eq!(
            repair_start_secs(sunday_muhurat, false, None),
            REPAIR_START_SECS_OF_DAY_IST
        );
        // On trading days, Choice B MCX persist end + 5m governs (summer 23:39 / winter 00:04 D+1).
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        assert_eq!(repair_start_secs(summer, true, None), 23 * 3_600 + 39 * 60);
        assert_eq!(repair_start_secs(winter, true, None), 86_400 + 4 * 60);
        assert_eq!(
            repair_start_secs(summer, true, end),
            23 * 3_600 + 39 * 60,
            "regular trading day with earlier Muhurat still waits for MCX close"
        );
    }

    /// Regression (2026-12-24): three runs against a database that was down
    /// used up the day in 20 minutes.
    #[tokio::test]
    async fn test_a_database_that_does_not_answer_is_waited_for() {
        // Nothing listens on the discard port.
        let client = tickvault_storage::http_client::build_probe_client(5).expect("client");
        assert!(!database_answers(&client, "http://127.0.0.1:9/exec").await);
        // One that answers is not waited for; one that refuses is.
        for (status, answers) in [("200 OK", true), ("503 Service Unavailable", false)] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let url = format!("http://{}/exec", listener.local_addr().expect("address"));
            let server = std::thread::spawn(move || {
                use std::io::{Read as _, Write as _};
                let (mut stream, _) = listener.accept().expect("accept");
                let mut request = [0_u8; 1_024];
                let read = stream.read(&mut request).expect("read");
                let reply =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                stream.write_all(reply.as_bytes()).expect("reply");
                String::from_utf8_lossy(&request[..read]).into_owned()
            });
            assert_eq!(database_answers(&client, &url).await, answers, "{status}");
            let request = server.join().expect("server");
            assert!(request.starts_with("GET /exec?query=select"), "{request}");
        }
        // The wait covers the hour of the finding and still ends the same
        // evening, before the export stops treating the day as today.
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        for (day, trading, end) in [
            (summer, true, None),
            (winter, true, None),
            (winter, false, Some(19 * 3_600 + 15 * 60)),
        ] {
            let waits =
                database_wait_ends_secs(day, trading, end) - repair_start_secs(day, trading, end);
            assert_eq!(waits, crate::brutex_export_boot::EXPORT_SOFT_WAIT_SECS);
            assert!(u64::from(waits) > 3 * REPAIR_CHECK_INTERVAL_SECS + 3_600);
            assert!(
                u64::from(waits)
                    + u64::from(REPAIR_MAX_ATTEMPTS_PER_DAY) * REPAIR_CHECK_INTERVAL_SECS
                    < u64::from(crate::brutex_export_boot::EXPORT_GIVE_UP_AFTER_SECS)
            );
        }
    }

    #[test]
    fn test_a_failed_run_is_retried_up_to_the_cap() {
        // Regression (review 2026-10-10): a failed run used to end the day.
        let close = 23 * 3_600 + 39 * 60; // summer trading days 2026-10-12 / 2026-10-13
        let mut state = RepairRunState::default();
        for attempt in 1..=REPAIR_MAX_ATTEMPTS_PER_DAY {
            assert!(
                repair_is_due(close, "2026-10-12", &state, None),
                "{attempt}"
            );
            state.record("2026-10-12", 1);
        }
        assert!(!repair_is_due(close, "2026-10-12", &state, None));
        // A new day starts over.
        assert!(repair_is_due(close, "2026-10-13", &state, None));
        state.record("2026-10-13", 1);
        assert_eq!(state.attempts, 1);
        state.record("2026-10-13", 0);
        assert!(state.finished);
        assert!(!repair_is_due(close, "2026-10-13", &state, None));
    }

    /// Owner Quote 60 (and the 2026-11-14 review): the export reads the
    /// repair as over only once a run finished or the attempts ran out, and
    /// tells the two apart.
    #[test]
    fn test_repair_state_is_set_only_when_the_day_is_over() {
        let cells = RepairDayCells::new();
        let day = chrono::NaiveDate::from_ymd_opt(2031, 1, 7).expect("date");
        let mut state = RepairRunState::default();
        record_run(&cells, &mut state, "2031-01-07", 2);
        assert_eq!(
            state_in(&cells, day),
            RepairDayState::Pending,
            "one failure is not the end"
        );
        record_run(&cells, &mut state, "2031-01-07", 0);
        assert_eq!(state_in(&cells, day), RepairDayState::Clean);
        assert_eq!(
            state_in(&cells, day.pred_opt().expect("d")),
            RepairDayState::Pending
        );
        assert_eq!(repair_day_key("bad"), None);
    }

    /// Regression (2026-11-14 third review, MEDIUM): a catch-up day reads
    /// clean once a later run whose lookback reaches it finished cleanly;
    /// before any such run it is pending (a run to come may rewrite it).
    #[test]
    fn test_covered_state_counts_a_later_run_that_reaches_the_day() {
        let cells = RepairDayCells::new();
        let past = chrono::NaiveDate::from_ymd_opt(2031, 1, 10).expect("date");
        assert_eq!(covered_state_in(&cells, past), RepairDayState::Pending);
        let mut state = RepairRunState::default();
        record_run(&cells, &mut state, "2031-01-13", 0);
        assert_eq!(covered_state_in(&cells, past), RepairDayState::Clean);
        assert_eq!(
            covered_state_in(&cells, past.succ_opt().expect("d")),
            RepairDayState::Clean
        );
        let later = chrono::NaiveDate::from_ymd_opt(2031, 1, 14).expect("d");
        assert_eq!(
            covered_state_in(&cells, later),
            RepairDayState::Pending,
            "a later day than the run"
        );
        let early = chrono::NaiveDate::from_ymd_opt(2031, 1, 5).expect("d");
        assert_eq!(
            covered_state_in(&cells, early),
            RepairDayState::Pending,
            "out of the run's reach"
        );
        let cells = RepairDayCells::new();
        let mut state = RepairRunState::default();
        for _ in 0..REPAIR_MAX_ATTEMPTS_PER_DAY {
            record_run(&cells, &mut state, "2031-01-12", 1);
        }
        assert_eq!(
            covered_state_in(&cells, past),
            RepairDayState::GaveUpWithFailures
        );
        assert_eq!(
            repair_covered_state(chrono::NaiveDate::from_ymd_opt(1999, 1, 1).expect("d")),
            RepairDayState::Pending
        );
    }

    /// Regression (2026-11-14 review, MEDIUM): a day whose attempts all ran
    /// with a failure left is NOT cleanly finished: the export names it.
    #[test]
    fn test_exhausted_repair_with_failures_is_not_clean() {
        let cells = RepairDayCells::new();
        let day = chrono::NaiveDate::from_ymd_opt(2031, 1, 8).expect("date");
        let mut state = RepairRunState::default();
        for _ in 0..REPAIR_MAX_ATTEMPTS_PER_DAY {
            record_run(&cells, &mut state, "2031-01-08", 1);
        }
        assert_eq!(state_in(&cells, day), RepairDayState::GaveUpWithFailures);
    }

    /// The loop publishes through `record_run` on the process cells (a
    /// revert to a bare `state.record` would leave the export gate forever
    /// pending).
    #[test]
    fn test_the_repair_loop_publishes_through_record_run() {
        let src = include_str!("contract_name_repair_boot.rs");
        let body = src
            .split("pub async fn run_contract_name_repair_loop")
            .nth(1)
            .and_then(|rest| rest.split("#[cfg(test)]").next())
            .expect("loop body");
        assert!(
            body.contains("record_run(&REPAIR_DAYS, &mut state, &today, total.failures)"),
            "the loop must publish each run through record_run"
        );
        assert!(
            !body.contains("state.record("),
            "no bare state.record in the loop"
        );
        // 2026-11-15 audit, exportflow-2: the end of a day is persisted
        // right after it is recorded, for a process started after midnight.
        let record = body
            .find("record_run(&REPAIR_DAYS, &mut state, &today, total.failures)")
            .expect("record");
        let persist = body
            .find("persist_repair_over(&state, &today);")
            .expect("the loop must persist the end of the day's repair");
        assert!(record < persist, "persisted after it is recorded");
        // 2026-11-15 review: a rerun of today clears an earlier process's
        // markers before it runs.
        let clear = body
            .find("clear_day_markers(&today);")
            .expect("the loop must clear today's markers before its first run");
        let run = body.find("run_once(client, &url, &today)").expect("run");
        assert!(clear < run, "cleared before the run");
        // 2026-12-24: a database that does not answer never costs a run.
        let probe = body
            .find("&& !database_answers(client, &url).await")
            .expect("the loop must ask the database before a run");
        assert!(probe < clear, "asked before anything of the day changes");
        assert!(body[probe..clear].contains("continue;"));
        assert_eq!(
            repair_state_for(
                chrono::NaiveDate::from_ymd_opt(1999, 1, 1).expect("d"),
                false
            ),
            RepairDayState::Pending
        );
        assert_eq!(
            repair_state_for(
                chrono::NaiveDate::from_ymd_opt(1999, 1, 1).expect("d"),
                true
            ),
            RepairDayState::Pending,
            "no marker for that day"
        );
    }

    /// Regression (2026-11-15 audit, exportflow-2, MEDIUM): a process that
    /// starts after the session day's midnight (the evening-drain restart)
    /// has empty cells. The end a previous process persisted reads as that
    /// day's state; with no marker the day stays `Pending` (it waits, it is
    /// never sealed early); both markers together (a failed removal) read as
    /// failed, never clean.
    #[test]
    fn test_state_with_markers_reads_a_persisted_end_after_midnight() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 16).expect("date");
        let fresh = RepairDayCells::new();
        assert_eq!(state_in(&fresh, day), RepairDayState::Pending);
        let none = |_: &str, _: chrono::NaiveDate| false;
        let clean = |task: &str, d: chrono::NaiveDate| task == REPAIR_CLEAN_MARKER_TASK && d == day;
        let unclean =
            |task: &str, d: chrono::NaiveDate| task == REPAIR_UNCLEAN_MARKER_TASK && d == day;
        let both = |_: &str, d: chrono::NaiveDate| d == day;
        let pending = RepairDayState::Pending;
        assert_eq!(state_with_markers(pending, day, none), pending);
        assert_eq!(
            state_with_markers(pending, day, clean),
            RepairDayState::Clean
        );
        assert_eq!(
            state_with_markers(pending, day, unclean),
            RepairDayState::GaveUpWithFailures
        );
        assert_eq!(
            state_with_markers(pending, day, both),
            RepairDayState::GaveUpWithFailures,
            "both markers mean a removal failed: the failure is kept"
        );
        let other_day = day.succ_opt().expect("d");
        assert_eq!(state_with_markers(pending, other_day, clean), pending);
        assert_eq!(
            state_with_markers(RepairDayState::Clean, day, none),
            RepairDayState::Clean
        );
        // What the loop persists: clean once finished, unclean once out of
        // attempts with a failure left, nothing before.
        let mut state = RepairRunState::default();
        state.record("2026-11-16", 1);
        assert_eq!(repair_over_marker_task(&state), None);
        state.record("2026-11-16", 0);
        assert_eq!(
            repair_over_marker_task(&state),
            Some(REPAIR_CLEAN_MARKER_TASK)
        );
        let mut state = RepairRunState::default();
        for _ in 0..REPAIR_MAX_ATTEMPTS_PER_DAY {
            state.record("2026-11-16", 1);
        }
        assert_eq!(
            repair_over_marker_task(&state),
            Some(REPAIR_UNCLEAN_MARKER_TASK)
        );
    }

    /// Regression (2026-11-15 review of exportflow-2, MEDIUM): markers carry
    /// no order across processes. Process A ended Mon clean; a same-date
    /// restart B reran Mon's repair and ran out of attempts. After midnight
    /// Mon must read `GaveUpWithFailures` (the failure note is kept), in B
    /// itself and in a fresh process C, never `Clean`.
    #[test]
    fn test_state_with_markers_a_later_unclean_end_beats_an_earlier_clean_one() {
        use std::cell::RefCell;
        use std::collections::HashSet;
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 16).expect("date");
        let today = "2026-11-16";
        let markers: RefCell<HashSet<(String, chrono::NaiveDate)>> = RefCell::new(HashSet::new());
        let remove = |task: &str, d: chrono::NaiveDate| {
            markers.borrow_mut().remove(&(task.to_string(), d));
            Ok(())
        };
        let write = |task: &str, d: chrono::NaiveDate| {
            markers.borrow_mut().insert((task.to_string(), d));
            Ok(())
        };
        let exists =
            |task: &str, d: chrono::NaiveDate| markers.borrow().contains(&(task.to_string(), d));
        // Process A: clean end.
        let mut a = RepairRunState::default();
        a.record(today, 0);
        persist_repair_over_with(&a, today, remove, write);
        assert_eq!(
            state_with_markers(RepairDayState::Pending, day, exists),
            RepairDayState::Clean
        );
        // Process B, same date: its first run clears A's end, so the rerun
        // in progress reads Pending (it waits).
        clear_day_markers_with(today, remove, write);
        assert_eq!(
            state_with_markers(RepairDayState::Pending, day, exists),
            RepairDayState::Pending,
            "a rerun in progress waits"
        );
        let mut b = RepairRunState::default();
        for _ in 0..REPAIR_MAX_ATTEMPTS_PER_DAY {
            b.record(today, 1);
            persist_repair_over_with(&b, today, remove, write);
        }
        assert!(
            !exists(REPAIR_CLEAN_MARKER_TASK, day),
            "only the latest end is kept"
        );
        assert!(exists(REPAIR_UNCLEAN_MARKER_TASK, day));
        // B itself after midnight: its own end is the freshest.
        assert_eq!(
            state_with_markers(RepairDayState::GaveUpWithFailures, day, |_, _| true),
            RepairDayState::GaveUpWithFailures,
            "this process's own end beats any marker"
        );
        // A fresh process C after midnight reads the markers.
        assert_eq!(
            state_with_markers(RepairDayState::Pending, day, exists),
            RepairDayState::GaveUpWithFailures
        );
        // A later clean end replaces the unclean one.
        let mut c = RepairRunState::default();
        c.record(today, 0);
        persist_repair_over_with(&c, today, remove, write);
        assert!(!exists(REPAIR_UNCLEAN_MARKER_TASK, day));
        assert_eq!(
            state_with_markers(RepairDayState::Pending, day, exists),
            RepairDayState::Clean
        );
        // A removal that fails keeps the failure, never reads Clean.
        let failing = |_: &str, _: chrono::NaiveDate| -> std::io::Result<()> {
            Err(std::io::Error::other("read-only folder"))
        };
        clear_day_markers_with(today, failing, write);
        assert_eq!(
            state_with_markers(RepairDayState::Pending, day, exists),
            RepairDayState::GaveUpWithFailures,
            "a clean marker that could not be cleared reads as failed"
        );
    }

    #[test]
    fn test_run_outcome_labels() {
        assert_eq!(run_outcome(0), "ok");
        assert_eq!(run_outcome(2), "partial");
    }

    #[test]
    fn test_boot_grace_outlasts_the_measured_replay() {
        // The 9 Oct 22:29 boot replayed 2,079,899 frames in about 16 minutes.
        assert!(REPAIR_BOOT_GRACE_SECS >= 16 * 60 * 3 / 2);
    }

    #[test]
    fn test_repair_start_is_after_the_last_persisted_tick() {
        assert_eq!(REPAIR_START_SECS_OF_DAY_IST, 15 * 3600 + 50 * 60);
    }

    #[test]
    fn test_repair_days_covers_the_incident_day_from_the_next_deploy() {
        // Regression (2026-10-09): blank names written that evening must still
        // be repairable by the run after the Monday 12 Oct deploy.
        let days = repair_days("2026-10-12");
        assert_eq!(days.len(), REPAIR_LOOKBACK_DAYS as usize + 1);
        assert_eq!(days.first().map(String::as_str), Some("2026-10-12"));
        assert!(days.iter().any(|d| d == "2026-10-09"));
        assert_eq!(days.last().map(String::as_str), Some("2026-10-05"));
    }

    #[test]
    fn test_repair_days_refuses_a_bad_date() {
        assert!(repair_days("12-10-2026").is_empty());
    }

    #[test]
    fn test_repair_tables_include_candles_ticks_quotes_and_aux_but_not_depth() {
        let tables = repair_tables();
        assert!(tables.contains(&"candles_1m"));
        assert!(tables.contains(&"ticks"));
        assert!(tables.contains(&"tick_quotes"), "2026-12-24 audit");
        assert!(tables.contains(&"feed_aux_packets"));
        assert!(!tables.iter().any(|t| t.contains("depth")));
    }

    /// Regression (2026-12-24 audit): with today's name files gone, the run
    /// read as clean although rows had no name. It is now a failure while any
    /// blank row is left or QuestDB does not say, and for today only.
    #[tokio::test]
    async fn test_regression_a_day_without_its_name_files_does_not_end_clean() {
        assert!(missing_names_fail_the_run(true, Some(5)));
        assert!(missing_names_fail_the_run(true, None));
        assert!(!missing_names_fail_the_run(true, Some(0)));
        assert!(!missing_names_fail_the_run(false, Some(5)));
        assert!(!missing_names_fail_the_run(false, None));

        // No name file exists for this day or the days before it, and nothing
        // listens on the discard port, so the blank rows cannot be counted.
        let client = tickvault_storage::http_client::build_probe_client(5).expect("client");
        let total = run_once(&client, "http://127.0.0.1:9/exec", "2999-01-10").await;
        assert_eq!(total.failures, 1, "{total:?}");
    }

    /// Recheck of PR AA finding 1: the archiver holds the quiesce lock across
    /// the day path of exactly the tables the repair can rewrite. A table
    /// added here and not there would be rewritten between an export and a
    /// drop again.
    #[test]
    fn test_every_repaired_table_is_locked_by_the_archiver() {
        for table in repair_tables() {
            assert!(
                tickvault_storage::contract_name_repair::repair_may_rewrite(table),
                "{table} is repaired but the archiver would not hold the repair out"
            );
        }
    }

    /// Recheck of PR AA finding 1 (narrowed): the archiver locks a partition
    /// for the repair only when its day is one the repair visits. Every day
    /// `repair_days` returns must be locked; a day well before them is not.
    #[test]
    fn test_every_repaired_day_is_locked_by_the_archiver() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        for day in repair_days("2026-11-08") {
            for table in repair_tables() {
                let hour = format!("{day}T10");
                assert!(
                    tickvault_storage::contract_name_repair::repair_may_rewrite_partition(
                        table, &day, today
                    ) && tickvault_storage::contract_name_repair::repair_may_rewrite_partition(
                        table, &hour, today
                    ),
                    "{table} {day} is repaired but the archiver would not hold the repair out"
                );
            }
        }
        assert!(
            !tickvault_storage::contract_name_repair::repair_may_rewrite_partition(
                "ticks",
                "2026-10-20T10",
                today
            )
        );
    }

    #[test]
    fn test_run_contract_name_repair_loop_is_spawned_once_from_main() {
        let main = include_str!("main.rs");
        let spawns = main
            .matches("contract_name_repair_boot::run_contract_name_repair_loop(")
            .count();
        assert_eq!(
            spawns, 1,
            "the after-close repair must be spawned exactly once per process"
        );
    }

    #[test]
    fn test_exec_url_uses_the_configured_host_and_port() {
        let config = QuestDbConfig {
            host: "tv-questdb".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        assert_eq!(exec_url(&config), "http://tv-questdb:9000/exec");
    }

    #[test]
    fn test_repair_session_day_and_secs_cross_midnight_targets_day_d() {
        use tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST;
        let mon = chrono::NaiveDate::from_ymd_opt(2026, 12, 28).expect("mon");
        let tue = chrono::NaiveDate::from_ymd_opt(2026, 12, 29).expect("tue");
        // 00:05 D+1 (300s) -> (D, 86_700), 00:35 D+1 (2_100s) -> (D, 88_500).
        let (day_0005, secs_0005) = repair_session_day_and_secs(tue, 5 * 60);
        assert_eq!((day_0005, secs_0005), (mon, 86_700));
        let (day_0035, secs_0035) = repair_session_day_and_secs(tue, 35 * 60);
        assert_eq!(
            (day_0035, secs_0035),
            (mon, SCHEDULED_DAILY_STOP_SESSION_SECS_IST)
        );
        // 07:30 D+1 starts new calendar day D+1.
        assert_eq!(
            repair_session_day_and_secs(tue, 7 * 3_600 + 30 * 60),
            (tue, 27_000)
        );
        // Fresh state at 00:03 D+1 (86_580) waits for winter repair start (00:04 = 86_640);
        // at 00:04 and 00:05 D+1 triggers repair for day D (never empty D+1).
        let fresh = RepairRunState::default();
        let day_d_str = day_0005.format("%Y-%m-%d").to_string();
        assert!(!repair_is_due(86_400 + 3 * 60, &day_d_str, &fresh, None));
        assert!(repair_is_due(86_400 + 4 * 60, &day_d_str, &fresh, None));
        assert!(repair_is_due(secs_0005, &day_d_str, &fresh, None));
    }

    #[test]
    fn test_repair_start_secs_for_winter_and_summer() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 11, 10).expect("winter");
        // Summer MCX persist end 23:34 + 300s = 23:39 (85_140).
        assert_eq!(
            repair_start_secs_for(summer, true, None),
            23 * 3_600 + 39 * 60
        );
        // Winter MCX persist end 23:59 + 300s = 00:04 D+1 (86_640).
        assert_eq!(
            repair_start_secs_for(winter, true, None),
            24 * 3_600 + 4 * 60
        );
        // Budget Saturday FullDay (2026-01-31): no evening MCX -> 15:50 IST (REPAIR_START_SECS_OF_DAY_IST).
        let budget_sat = chrono::NaiveDate::from_ymd_opt(2026, 1, 31).expect("budget sat");
        let closed_sun = chrono::NaiveDate::from_ymd_opt(2026, 2, 1).expect("closed sun");
        assert_eq!(
            repair_start_secs_for(budget_sat, true, None),
            REPAIR_START_SECS_OF_DAY_IST
        );
        assert_eq!(
            repair_start_secs_for(closed_sun, false, None),
            REPAIR_START_SECS_OF_DAY_IST
        );
    }
}
