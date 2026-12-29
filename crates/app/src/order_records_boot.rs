//! When the order records are copied off the box, and when the copies are
//! read back (24 Dec 2026). The work itself is in
//! `tickvault_storage::partition_archive::{order_records, order_records_drill}`.
//!
//! Two tasks, both off the trading path and both only with
//! `[partition_retention] order_records_enabled` (and `archive_enabled`):
//!
//! 1. **Every evening from 16:02 IST** (after the 16:00 paper reset wrote its
//!    last rows; a Muhurat day from its end plus 32 minutes, two after that
//!    day's reset) the day's order tables are copied to S3 and sealed. The same
//!    look re-checks the [`CHECK_DAYS`] newest days, so a missed evening is made
//!    up at the next one, and any older day an expiry settlement lately added a
//!    row to. Four tries, five minutes apart, all before the 16:30 stop; then a
//!    coded `error!`. A try that only found QuestDB's export slots taken does
//!    not use one up; four of them for the newest day are reported once.
//! 2. **Once a minute** the paper book's safety file is read, and a changed
//!    one is copied to S3. The order runtime is not touched: it already
//!    writes the file, this task only reads it.
//!
//! After a clean evening the restore drill runs when the last one that passed
//! is [`DRILL_EVERY_DAYS`] days old. `order_restore_load_enabled` (off) adds
//! the step that loads a sample into scratch tables in QuestDB.
//!
//! ## What a new box does
//!
//! With no local safety file and a copy in S3 this module says so and names
//! the newest copy from before the box started without one. That instant is
//! kept in [`MISSING_SINCE_PATH`] until S3 has answered, so an early restart or
//! a failed look loses nothing. It never puts it back by itself: an old file
//! could bring closed positions back. A day whose order rows are gone from QuestDB is reported,
//! and restored from its seal only when the operator lists it in
//! `restore_order_days`. The steps are in
//! `docs/runbooks/aws-disaster-recovery.md` §5b.
//!
//! ## Reporting
//!
//! Every fault here is a coded `error!` (STORAGE-GAP-04 with a `source` of
//! its own). STORAGE-GAP-04 has no CloudWatch filter, so none of them pages;
//! a page needs a dated owner row in the noise lock first.
//!
//! ## Honest limits
//!
//! * The drain hold does not wait for this copy: a box that stops before
//!   16:02, or during four failed tries, leaves the day for the next evening.
//! * A safety-file change younger than about a minute exists on one disk only.
//!
//! Cost: one poll a minute; one local file read a minute (off the runtime
//! workers) and an upload only when it changed. Nothing per tick or order.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use chrono::{Datelike as _, Days, NaiveDate};
use tracing::{error, info, warn};

use tickvault_common::config::{PartitionRetentionConfig, QuestDbConfig};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::market_hours::SessionDayInfo;
use tickvault_storage::off_worker::off_worker;
use tickvault_storage::partition_archive::daily_export::{
    EXPORT_FORBIDDEN_FROM_SECS_IST, export_window_open_at, export_window_open_on, ist_now,
    session_info,
};
use tickvault_storage::partition_archive::order_records::{
    BUSY_HOLD_SECS, ORDER_RECORDS_TEMP_DIR, OrderRecords, SealOutcome, exports_were_full,
};
use tickvault_trading::safety_state::{
    DEFAULT_SAFETY_STATE_PATH, SafetyLoadOutcome, load_safety_state,
};

use crate::contract_coverage::{read_bounded, write_atomic};

/// When a session day's order rows are final (NSE/Muhurat baseline: two minutes
/// after 16:00). Regular trading days defer past MCX reset via [`records_open_secs`].
pub const RECORDS_OPEN_SECS_IST: u32 = 16 * 3_600 + 2 * 60;
/// The same on a Muhurat day, after the session's end: that day's paper reset
/// (30 minutes after it, `order_runtime::daily_reset_secs_for_date`) plus two
/// minutes. A test holds the two together.
const RECORDS_AFTER_MUHURAT_SECS: u32 = 32 * 60;
/// Days looked at every evening, the newest included.
pub const CHECK_DAYS: u64 = 7;
/// Tries per day in one look ([`look_of`]).
pub const MAX_ATTEMPTS_PER_DAY: u32 = 4;
/// Wait between two tries of one day.
pub const RETRY_SECS: i64 = 300;
// A try waits for an export slot again, never fails on the last try's verdict.
const _: () = assert!(BUSY_HOLD_SECS < RETRY_SECS.unsigned_abs());
/// An older day is sealed again for a late settle row only up to this age: the
/// 90-day archive takes its rows out of QuestDB, which would read as lost.
const RESEAL_MAX_AGE_DAYS: i64 = 85;
/// A drill that passed is good for this long.
pub const DRILL_EVERY_DAYS: i64 = 28;
/// With no pass for this long the drill is overdue.
pub const DRILL_OVERDUE_DAYS: i64 = 35;
/// A drill never picks a day younger than this.
const DRILL_MIN_AGE_DAYS: u64 = 2;
/// A changed safety file with no copy for this long is reported.
pub const STATE_STALE_SECS: i64 = 300;

/// Poll interval of both tasks, seconds.
const POLL_SECS: u64 = 60;
const POLL: Duration = Duration::from_secs(POLL_SECS);
/// Bound on one safety-file upload, seconds.
const STATE_PUT_TIMEOUT_SECS: u64 = 45;
const STATE_PUT_TIMEOUT: Duration = Duration::from_secs(STATE_PUT_TIMEOUT_SECS);
/// Since when this box has had no safety file, while S3 has not yet said
/// whether it holds a copy. The order runtime writes its own empty book within
/// a second of a boot, so the file itself cannot tell a later look.
const MISSING_SINCE_PATH: &str = "data/state/trading-safety.missing-since";
/// Largest such note read.
const MISSING_SINCE_CAP_BYTES: u64 = 64;
/// Days searched for an older copy when the local file is missing.
const STATE_LOOK_BACK_DAYS: u32 = 7;

/// Whether the day has any session.
fn has_session(info: SessionDayInfo) -> bool {
    info.trading || info.muhurat_end_secs.is_some()
}

/// From when `date`'s order rows are final, IST session-extended seconds: two
/// minutes after its paper reset (`23:37` summer / `00:02 D+1` winter on a
/// regular trading day; `max(16:02, muhurat_end + 32m)` on a Muhurat-only day).
/// Pure, O(1).
fn records_open_secs(date: NaiveDate, info: SessionDayInfo) -> u32 {
    let base = if tickvault_common::market_hours::has_mcx_evening_session_on(
        date,
        info.trading,
        false,
        false,
    ) {
        tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(date)
            .saturating_add(60)
            .min(tickvault_common::constants::SECONDS_PER_DAY)
            .saturating_add(120)
            .max(RECORDS_OPEN_SECS_IST)
    } else {
        RECORDS_OPEN_SECS_IST
    };
    info.muhurat_end_secs.map_or(base, |end| {
        end.saturating_add(RECORDS_AFTER_MUHURAT_SECS).max(base)
    })
}

/// Whether order records may be copied at IST `secs` on `date` with `info`:
/// the MCX-aware daily export window (`export_window_open_on`, Audit M3), and
/// on a session day not between 08:30 and [`records_open_secs`]. Pure, O(1).
fn records_window_open(date: NaiveDate, info: SessionDayInfo, secs: u32) -> bool {
    export_window_open_on(date, info, secs)
        && (!has_session(info)
            || secs < EXPORT_FORBIDDEN_FROM_SECS_IST
            || secs >= records_open_secs(date, info))
}

/// Whether order records may be copied at IST `(date, secs)`: combines the
/// cross-midnight-aware [`export_window_open_at`] (closing winter
/// `00:00:00..00:00:59 D+1`) with [`records_window_open`].
fn records_window_open_at(date: NaiveDate, secs: u32) -> bool {
    export_window_open_at(date, secs) && records_window_open(date, session_info(date), secs)
}

/// [`records_window_open_at`] now.
fn window_open_now() -> bool {
    let (date, secs) = ist_now();
    records_window_open_at(date, secs)
}

/// Whether `prev_day` (`date - 1`) still has an active post-midnight settle
/// window at `secs` on `date` (e.g. `00:00..00:01:59 D+1` after a winter
/// trading day `D`'s `00:00 D+1` paper reset). Pure, O(1).
fn prev_day_still_settling(prev_day: NaiveDate, prev_info: SessionDayInfo, secs: u32) -> bool {
    let open_next_day = records_open_secs(prev_day, prev_info)
        .saturating_sub(tickvault_common::constants::SECONDS_PER_DAY);
    has_session(prev_info) && secs < open_next_day
}

/// The days to look at now, newest first: today once its rows are final,
/// otherwise from yesterday (skipping yesterday while `secs` is still inside
/// yesterday's post-midnight settle window, e.g. `00:00..00:01:59 D+1` after
/// winter `D`'s `00:00 D+1` paper reset; Wave 48 RT2 #5). Pure, O([`CHECK_DAYS`]).
#[must_use]
pub fn days_to_check(
    date: NaiveDate,
    info: SessionDayInfo,
    prev_info: Option<SessionDayInfo>,
    secs: u32,
) -> Vec<NaiveDate> {
    let today_final = has_session(info) && secs >= records_open_secs(date, info);
    let prev_settling = !today_final
        && date
            .pred_opt()
            .zip(prev_info)
            .is_some_and(|(prev_day, prev)| prev_day_still_settling(prev_day, prev, secs));
    let first = if today_final {
        0
    } else if prev_settling {
        2
    } else {
        1
    };
    (first..first + CHECK_DAYS)
        .filter_map(|back| date.checked_sub_days(Days::new(back)))
        .collect()
}

/// The days in `restore_order_days`. An entry that is no date is reported and
/// left out: nothing is restored for it.
fn restore_days(cfg: &PartitionRetentionConfig) -> Vec<NaiveDate> {
    cfg.restore_order_days
        .iter()
        .filter_map(|text| {
            let day = NaiveDate::parse_from_str(text, "%Y-%m-%d").ok();
            if day.is_none() {
                error!(
                    code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                    source = "order_records_restore_day_unreadable",
                    entry = %text,
                    "order records: a restore_order_days entry is not a date; it is ignored"
                );
            }
            day
        })
        .collect()
}

/// `days` plus the older days to look at too, once each: the listed restore
/// days, and the days a late expiry settlement added a row to
/// (at most [`RESEAL_MAX_AGE_DAYS`] old). Pure.
fn with_older_days(
    mut days: Vec<NaiveDate>,
    restore: &[NaiveDate],
    settled_late: &[NaiveDate],
    today: NaiveDate,
) -> Vec<NaiveDate> {
    let Some(oldest) = days.last().copied() else {
        return days;
    };
    let late = settled_late
        .iter()
        .filter(|d| (today - **d).num_days() <= RESEAL_MAX_AGE_DAYS);
    for day in restore.iter().chain(late) {
        if *day < oldest && !days.contains(day) {
            days.push(*day);
        }
    }
    days
}

/// One day's state in this process.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DayState {
    attempts: u32,
    /// Tries that only met full export slots.
    busy: u32,
    retry_at_unix: i64,
    done: bool,
}

/// How one try ended, for the retry rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptEnd {
    /// Sealed, unchanged, or nothing to seal.
    Finished,
    /// QuestDB holds fewer rows than S3: no retry can help.
    Shrunk,
    /// The window closed; not counted.
    Stopped,
    /// Sealed, but rows may still wait on disk.
    Incomplete,
    /// QuestDB's export slots stayed taken; tried again, not counted.
    Busy,
    /// Not sealed.
    Failed,
}

/// The state after a try, and whether to report the day now: it is given up
/// until the next look, or its [`MAX_ATTEMPTS_PER_DAY`]th try met full export
/// slots (then it is still tried again). Pure, O(1).
fn next_state(mut state: DayState, end: AttemptEnd, now_unix: i64) -> (DayState, bool) {
    match end {
        AttemptEnd::Finished | AttemptEnd::Shrunk => state.done = true,
        AttemptEnd::Stopped => {}
        AttemptEnd::Busy => {
            state.busy = state.busy.saturating_add(1);
            state.retry_at_unix = now_unix.saturating_add(RETRY_SECS);
            return (state, state.busy == MAX_ATTEMPTS_PER_DAY);
        }
        AttemptEnd::Incomplete | AttemptEnd::Failed => {
            state.attempts = state.attempts.saturating_add(1);
            state.retry_at_unix = now_unix.saturating_add(RETRY_SECS);
            state.done = state.attempts >= MAX_ATTEMPTS_PER_DAY;
            return (state, state.done);
        }
    }
    (state, false)
}

/// Which look of the evening task this is: one before a day's 16:02, one from
/// it on. Each starts with a fresh set of tries, so a process that stays up
/// for days checks the newest days again every evening and tries a day it gave
/// up on again. Pure.
fn look_of(date: NaiveDate, secs: u32) -> (NaiveDate, bool) {
    (date, secs >= RECORDS_OPEN_SECS_IST)
}

/// Whether a drill should run: none passed yet, or the last is old. Pure.
fn drill_due(last_pass: Option<NaiveDate>, today: NaiveDate) -> bool {
    last_pass.is_none_or(|d| (today - d).num_days() >= DRILL_EVERY_DAYS)
}

/// Whether the drill is overdue: no pass for [`DRILL_OVERDUE_DAYS`], counted
/// from the last pass, or from the first sealed day when none ever passed.
/// Pure.
fn drill_overdue(
    last_pass: Option<NaiveDate>,
    first_sealed: Option<NaiveDate>,
    today: NaiveDate,
) -> bool {
    last_pass
        .or(first_sealed)
        .is_some_and(|d| (today - d).num_days() > DRILL_OVERDUE_DAYS)
}

/// The day a drill opens: at least [`DRILL_MIN_AGE_DAYS`] old, moving through
/// the whole history from drill to drill so old copies are opened too, not
/// only fresh ones. `days` is oldest first. Pure, O(days).
fn pick_drill_day(days: &[NaiveDate], today: NaiveDate) -> Option<NaiveDate> {
    /// Step through the history between two drills; odd and not a multiple
    /// of a week, so the picks do not settle on one weekday.
    const STRIDE: u64 = 37;
    let newest = today.checked_sub_days(Days::new(DRILL_MIN_AGE_DAYS))?;
    let old: Vec<NaiveDate> = days.iter().copied().filter(|d| *d <= newest).collect();
    let len = u64::try_from(old.len()).ok().filter(|n| *n > 0)?;
    let drills = u64::try_from(i64::from(today.num_days_from_ce()) / DRILL_EVERY_DAYS).ok()?;
    let at = usize::try_from(drills.wrapping_mul(STRIDE) % len).ok()?;
    old.get(at).copied()
}

/// Decides when the safety file is copied, and reports a copy that stays
/// behind once per episode.
#[derive(Debug, Default)]
struct StateTracker {
    /// The content of the newest copy made by this process.
    copied: Option<String>,
    /// Since when the file differs from that copy.
    behind_since: Option<i64>,
    reported: bool,
}

impl StateTracker {
    /// Whether this content needs a copy.
    fn needs_copy(&mut self, content: &str, now_unix: i64) -> bool {
        if self.copied.as_deref() == Some(content) {
            self.behind_since = None;
            self.reported = false;
            return false;
        }
        self.behind_since.get_or_insert(now_unix);
        true
    }

    /// The content is off the box.
    fn note_copied(&mut self, content: String) {
        self.copied = Some(content);
        self.behind_since = None;
        self.reported = false;
    }

    /// A copy failed: whether to report it now (once per episode, after
    /// [`STATE_STALE_SECS`]).
    fn report_now(&mut self, now_unix: i64) -> bool {
        let stale = self
            .behind_since
            .is_some_and(|since| now_unix.saturating_sub(since) >= STATE_STALE_SECS);
        if stale && !self.reported {
            self.reported = true;
            return true;
        }
        false
    }
}

/// One look at the safety file.
#[derive(Debug, PartialEq)]
enum StateRead {
    Absent,
    /// Readable: its content without the save time, and its exact bytes.
    Ready {
        content: String,
        bytes: Vec<u8>,
    },
    /// Present and not usable. The order runtime reports a corrupt file.
    Unusable(String),
}

/// Reads the safety file through a private copy, so the bytes checked are the
/// bytes uploaded even while the runtime replaces the file. The save time is
/// left out of `content`: a file re-saved unchanged is not copied again.
/// Blocking, O(file).
fn read_state(path: &Path, scratch_dir: &Path) -> StateRead {
    let copy = scratch_dir.join(format!("safety-state-{}", std::process::id()));
    if let Err(err) = std::fs::create_dir_all(scratch_dir) {
        return StateRead::Unusable(format!("scratch folder: {err}"));
    }
    match std::fs::copy(path, &copy) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return StateRead::Absent,
        Err(err) => return StateRead::Unusable(format!("copy: {err}")),
    }
    let loaded = load_safety_state(&copy);
    let bytes = std::fs::read(&copy);
    if let Err(err) = std::fs::remove_file(&copy) {
        warn!(
            ?err,
            "order records: the scratch copy of the safety file stayed"
        );
    }
    match (loaded, bytes) {
        (SafetyLoadOutcome::Loaded(mut state), Ok(bytes)) => {
            state.saved_at_epoch_secs = 0;
            match serde_json::to_string(&state) {
                Ok(content) => StateRead::Ready { content, bytes },
                Err(err) => StateRead::Unusable(format!("render: {err}")),
            }
        }
        (SafetyLoadOutcome::Corrupt { reason }, _) => StateRead::Unusable(reason),
        (SafetyLoadOutcome::Absent, _) => StateRead::Absent,
        (_, Err(err)) => StateRead::Unusable(format!("read: {err}")),
    }
}

/// Starts both tasks, or neither when the switch is off. Called from the
/// daily archive loop's arm, which already checked `archive_enabled`.
pub fn spawn_order_records(questdb: QuestDbConfig, cfg: PartitionRetentionConfig) -> bool {
    if !cfg.order_records_enabled {
        info!("order records: the daily copy off the box is disabled by config");
        return false;
    }
    info!(
        load = cfg.order_restore_load_enabled,
        "order records ARMED: copied off the box from 16:02 IST, read back once a month"
    );
    // Asked here, before any task runs and before `main` starts the order
    // runtime: a new box writes its own EMPTY book within a second of boot,
    // and a later look would take it for the real one.
    let since = off_worker(|| {
        clean_scratch(Path::new(ORDER_RECORDS_TEMP_DIR));
        let absent = matches!(
            std::fs::symlink_metadata(DEFAULT_SAFETY_STATE_PATH),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound
        );
        missing_since(Path::new(MISSING_SINCE_PATH), absent, ist_now())
    });
    let (q, c) = (questdb.clone(), cfg.clone());
    tokio::spawn(async move {
        supervise("daily", || run_daily(q.clone(), c.clone())).await;
    });
    tokio::spawn(async move {
        supervise("state", || run_state(questdb.clone(), cfg.clone(), since)).await;
    });
    true
}

/// The IST instant this box was first seen without a safety file: an earlier
/// start's note when S3 has not answered for it yet, else `now` when the file
/// is `absent` (and the note is written). `None` when nothing is missing.
/// Blocking, one small read and at most one synced write.
fn missing_since(note: &Path, absent: bool, now: (NaiveDate, u32)) -> Option<(NaiveDate, u32)> {
    let kept = read_bounded(note, MISSING_SINCE_CAP_BYTES).ok().flatten();
    if let Some(since) = kept.as_deref().and_then(parse_missing_since) {
        return Some(since);
    }
    if !absent {
        return None;
    }
    if let Err(err) = write_atomic(note, format!("{} {}\n", now.0, now.1).as_bytes()) {
        warn!(
            ?err,
            "order records: the note that this box started without its safety file was not \
             written; a restart before S3 answers would lose it"
        );
    }
    Some(now)
}

/// `<YYYY-MM-DD> <second of day>`. Pure.
fn parse_missing_since(bytes: &[u8]) -> Option<(NaiveDate, u32)> {
    let (day, secs) = std::str::from_utf8(bytes).ok()?.trim().split_once(' ')?;
    let secs = secs.parse::<u32>().ok().filter(|s| *s < 86_400)?;
    Some((day.parse().ok()?, secs))
}

/// Removes what an interrupted run left in the scratch folder (at most one
/// download and one copy of the book). Blocking, O(files).
fn clean_scratch(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return; // Not there yet: made at the first use.
    };
    for path in entries.flatten().map(|e| e.path()).filter(|p| p.is_file()) {
        if let Err(err) = std::fs::remove_file(&path) {
            warn!(?err, path = %path.display(), "order records: an old scratch file stayed");
        }
    }
}

/// Runs `task` until it returns; a panic is reported and it starts again.
async fn supervise<F, Fut>(name: &'static str, task: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    while let Err(err) = tokio::spawn(task()).await {
        error!(
            ?err,
            code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
            source = "order_records_task",
            task = name,
            "order records: a task PANICKED; starting it again"
        );
        tokio::time::sleep(POLL).await;
    }
}

/// The copier, or `None` (reported) when there is no bucket or no client.
async fn connect(questdb: &QuestDbConfig, cfg: &PartitionRetentionConfig) -> Option<OrderRecords> {
    match OrderRecords::new(questdb, cfg).await {
        Ok(Some(records)) => Some(records),
        Ok(None) => {
            info!("order records: no cold bucket here (a dev box); nothing is copied");
            None
        }
        Err(err) => {
            error!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                source = "order_records_client",
                error = %format!("{err:#}"),
                "order records: no client; order records stay on this disk only"
            );
            None
        }
    }
}

/// The evening task.
async fn run_daily(questdb: QuestDbConfig, cfg: PartitionRetentionConfig) {
    let Some(mut records) = connect(&questdb, &cfg).await else {
        return;
    };
    let mut states: HashMap<NaiveDate, DayState> = HashMap::new();
    let mut look = None;
    let mut drill_looked_on: Option<NaiveDate> = None;
    let restore = restore_days(&cfg);
    let mut settled_late = Vec::new();
    loop {
        tokio::time::sleep(POLL).await;
        let (date, secs) = ist_now();
        let info = session_info(date);
        if !records_window_open_at(date, secs) {
            continue;
        }
        if look != Some(look_of(date, secs)) {
            look = Some(look_of(date, secs));
            states.clear();
            settled_late = off_worker(|| {
                crate::expiry_settlement::days_changed_within(
                    Path::new(DEFAULT_SAFETY_STATE_PATH),
                    CHECK_DAYS,
                )
            });
        }
        let prev_info = date.pred_opt().map(session_info);
        let checked = days_to_check(date, info, prev_info, secs);
        let days = with_older_days(checked, &restore, &settled_late, date);
        for day in &days {
            let state = states.get(day).copied().unwrap_or_default();
            let now = chrono::Utc::now().timestamp();
            if state.done || now < state.retry_at_unix {
                continue;
            }
            let mut end = seal_one(&mut records, *day).await;
            if end == AttemptEnd::Shrunk && restore.contains(day) {
                end = restore_one(&records, &cfg, *day).await;
            }
            let now = chrono::Utc::now().timestamp();
            let (state, report) = next_state(state, end, now);
            states.insert(*day, state);
            // Full export slots stop every day of the look at once; an older
            // day had its own evening, so only the newest is reported for it.
            if report && (state.done || days.first() == Some(day)) {
                error!(
                    code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                    source = "order_records_day_not_sealed",
                    %day,
                    sealed_incomplete = end == AttemptEnd::Incomplete,
                    attempts = state.attempts,
                    busy_tries = state.busy,
                    "order records: the day has no complete copy off this box yet; tried \
                     again, at the latest at the next evening or start"
                );
            }
        }
        let settled = days.iter().all(|d| states.get(d).is_some_and(|s| s.done));
        if settled && drill_looked_on != Some(date) {
            drill_looked_on = Some(date);
            drill_if_due(&mut records, &cfg, date).await;
        }
    }
}

/// One try at one day, its outcome logged.
async fn seal_one(records: &mut OrderRecords, day: NaiveDate) -> AttemptEnd {
    let must_seal = has_session(session_info(day));
    match records.seal_day(day, must_seal, &window_open_now).await {
        Ok(SealOutcome::Sealed { complete: true, .. })
        | Ok(SealOutcome::Unchanged { complete: true })
        | Ok(SealOutcome::NothingToSeal) => AttemptEnd::Finished,
        Ok(SealOutcome::Sealed { .. }) | Ok(SealOutcome::Unchanged { .. }) => {
            AttemptEnd::Incomplete
        }
        Ok(SealOutcome::Stopped) => AttemptEnd::Stopped,
        Ok(SealOutcome::Shrunk {
            table,
            sealed_rows,
            rows_now,
        }) => {
            error!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                source = "order_records_database_lost_rows",
                %day, table = %table, sealed_rows, rows_now,
                "order records: the database holds FEWER order rows than the saved copy. \
                 The saved copy is kept as it is; restore from it (aws-disaster-recovery 5b)"
            );
            AttemptEnd::Shrunk
        }
        Err(err) => {
            let busy = exports_were_full(&err);
            warn!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                source = "order_records_attempt",
                %day, busy, error = %format!("{err:#}"),
                "order records: this try did not seal the day"
            );
            if busy {
                AttemptEnd::Busy
            } else {
                AttemptEnd::Failed
            }
        }
    }
}

/// Puts a listed day's order rows back from S3. The next try seals the day
/// again, which proves the rows (count and SHA-256).
async fn restore_one(
    records: &OrderRecords,
    cfg: &PartitionRetentionConfig,
    day: NaiveDate,
) -> AttemptEnd {
    let high_water = cfg.pressure_high_water_pct;
    let floor = move |total: u64| crate::brutex_export_boot::export_floor_bytes(total, high_water);
    match records.restore_order_day(day, &floor).await {
        Ok(rows) => {
            info!(
                %day, rows,
                "order records: the saved order rows were put back; checked at the next try"
            );
            AttemptEnd::Incomplete
        }
        Err(err) => {
            error!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                source = "order_records_restore_failed",
                %day, error = %format!("{err:#}"),
                "order records: the saved order rows were NOT put back"
            );
            AttemptEnd::Failed
        }
    }
}

/// Looks once an evening whether a drill is due, runs it, and says when none
/// has passed for too long.
async fn drill_if_due(
    records: &mut OrderRecords,
    cfg: &PartitionRetentionConfig,
    today: NaiveDate,
) {
    let load = cfg.order_restore_load_enabled;
    let looked = async {
        let days = records.sealed_days().await?;
        let last = records.last_drill_pass(load).await?;
        anyhow::Ok((days, last))
    }
    .await;
    let (days, last) = match looked {
        Ok(found) => found,
        Err(err) => {
            error!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                source = "order_records_drill_unknown",
                error = %format!("{err:#}"),
                "restore drill: could not tell whether one is due"
            );
            return;
        }
    };
    if !drill_due(last, today) {
        return;
    }
    let Some(day) = pick_drill_day(&days, today) else {
        info!("restore drill: no saved day old enough yet");
        return;
    };
    let high_water = cfg.pressure_high_water_pct;
    let floor = move |total: u64| crate::brutex_export_boot::export_floor_bytes(total, high_water);
    let passed = match records
        .run_restore_drill(day, load, &floor, &window_open_now)
        .await
    {
        Ok(report) if report.passed => {
            info!(
                %day, load, seconds = report.seconds, files = report.files.len(),
                "restore drill PASSED: the saved day reads back as recorded"
            );
            true
        }
        Ok(report) => {
            let problems: Vec<String> = report
                .files
                .iter()
                .filter_map(|f| f.problem.as_ref().map(|p| format!("{}: {p}", f.table)))
                .collect();
            error!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                source = "order_records_drill_failed",
                %day, load, seconds = report.seconds, problems = ?problems,
                "restore drill FAILED: a saved day does not read back as recorded"
            );
            false
        }
        Err(err) => {
            warn!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                source = "order_records_drill_not_run",
                %day, error = %format!("{err:#}"),
                "restore drill: did not run to its end"
            );
            false
        }
    };
    if !passed && drill_overdue(last, days.first().copied(), today) {
        error!(
            code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
            source = "order_records_drill_overdue",
            last_pass = ?last,
            "restore drill: none has passed for more than {DRILL_OVERDUE_DAYS} days"
        );
    }
}

/// The once-a-minute task. `missing`: since when this box has had no safety
/// file, while S3 has not said yet whether it holds a copy.
async fn run_state(
    questdb: QuestDbConfig,
    cfg: PartitionRetentionConfig,
    mut missing: Option<(NaiveDate, u32)>,
) {
    let Some(mut records) = connect(&questdb, &cfg).await else {
        return;
    };
    let mut tracker = StateTracker::default();
    let mut missing_seen = missing.is_some();
    let mut unknown_reported = false;
    let mut last_unusable: Option<String> = None;
    loop {
        // Every minute until S3 answers. Copies made meanwhile are of this
        // box's own book and are left out by their time.
        if let Some(since) = missing {
            match report_missing_state(&records, since).await {
                Ok(()) => {
                    missing = None;
                    off_worker(|| forget_missing_since(Path::new(MISSING_SINCE_PATH)));
                }
                Err(problem) if !unknown_reported => {
                    unknown_reported = true;
                    error!(
                        code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                        source = "order_state_missing_unknown",
                        error = %problem,
                        "order records: this box started with no safety file, and S3 could not \
                         be asked for a copy; asked again every minute"
                    );
                }
                Err(_) => {}
            }
        }
        let read = tokio::task::spawn_blocking(|| {
            read_state(
                Path::new(DEFAULT_SAFETY_STATE_PATH),
                Path::new(ORDER_RECORDS_TEMP_DIR),
            )
        })
        .await;
        match read {
            Ok(StateRead::Ready { content, bytes }) => {
                last_unusable = None;
                copy_state(&mut records, &mut tracker, content, bytes).await;
            }
            Ok(StateRead::Absent) if !missing_seen => {
                missing_seen = true;
                missing =
                    off_worker(|| missing_since(Path::new(MISSING_SINCE_PATH), true, ist_now()));
            }
            Ok(StateRead::Absent) => {}
            Ok(StateRead::Unusable(reason)) => {
                if last_unusable.as_deref() != Some(reason.as_str()) {
                    error!(
                        code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                        source = "order_state_unusable",
                        reason = %reason,
                        "order records: the paper book's safety file cannot be read, so it is \
                         not copied off the box (the last good copy stays)"
                    );
                    last_unusable = Some(reason);
                }
            }
            Err(err) => warn!(?err, "order records: the safety file was not read"),
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Copies a changed safety file.
async fn copy_state(
    records: &mut OrderRecords,
    tracker: &mut StateTracker,
    content: String,
    bytes: Vec<u8>,
) {
    if !tracker.needs_copy(&content, chrono::Utc::now().timestamp()) {
        return;
    }
    let (date, secs) = ist_now();
    let copied =
        tokio::time::timeout(STATE_PUT_TIMEOUT, records.backup_state(date, secs, bytes)).await;
    let problem = match copied {
        Ok(Ok(_)) => {
            tracker.note_copied(content);
            return;
        }
        Ok(Err(err)) => format!("{err:#}"),
        Err(_) => "the upload timed out".to_string(),
    };
    if tracker.report_now(chrono::Utc::now().timestamp()) {
        error!(
            code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
            source = "order_state_not_copied",
            error = %problem,
            "order records: the newest paper book has had no copy off this box for \
             {STATE_STALE_SECS} s; still trying every minute"
        );
    }
}

/// Removes the note once S3 has answered. A note that stays only repeats the
/// report at the next start.
fn forget_missing_since(note: &Path) {
    if let Err(err) = std::fs::remove_file(note)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        warn!(?err, "order records: the missing-safety-file note stayed");
    }
}

/// Says whether S3 has a copy of the safety file from before `since`, when
/// this box was first seen without one.
///
/// # Errors
/// S3 did not answer: nothing was said.
async fn report_missing_state(
    records: &OrderRecords,
    (day, secs): (NaiveDate, u32),
) -> Result<(), String> {
    let asked = records.latest_state_backup(day, secs, STATE_LOOK_BACK_DAYS);
    match tokio::time::timeout(STATE_PUT_TIMEOUT, asked)
        .await
        .map_err(|_| "the listing timed out".to_string())?
        .map_err(|err| format!("{err:#}"))?
    {
        None => info!("order records: no safety file here and no recent copy (a first start)"),
        Some(key) => error!(
            code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
            source = "order_state_missing_here",
            newest_copy = %key,
            missing_since = %format!("{day} {secs}"),
            "order records: this box had NO safety file while a copy exists in S3. The paper \
             book started EMPTY. Compare with the broker before trusting it \
             (aws-disaster-recovery 5b); nothing is restored by itself"
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const TRADING: SessionDayInfo = SessionDayInfo {
        trading: true,
        muhurat_end_secs: None,
    };
    const HOLIDAY: SessionDayInfo = SessionDayInfo {
        trading: false,
        muhurat_end_secs: None,
    };

    fn d(month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, month, day).expect("date")
    }

    #[test]
    fn the_copy_never_runs_in_the_session_and_always_after_the_reset() {
        let summer = d(7, 15);
        let winter = d(12, 24);
        let summer_open = 23 * 3_600 + 37 * 60;
        assert!(!records_window_open(summer, TRADING, 9 * 3_600));
        assert!(!records_window_open(summer, TRADING, 15 * 3_600 + 55 * 60));
        // Live MCX evening capture on summer trading day: still blocked until 23:37.
        assert!(!records_window_open(summer, TRADING, RECORDS_OPEN_SECS_IST));
        assert!(!records_window_open(summer, TRADING, summer_open - 1));
        assert!(records_window_open(summer, TRADING, summer_open));
        assert!(
            records_window_open(summer, TRADING, 7 * 3_600),
            "before 08:30"
        );
        // Winter trading day: blocked through 23:59, opens at 00:02 D+1.
        assert!(!records_window_open(winter, TRADING, 18 * 3_600));
        assert!(records_window_open(d(12, 25), HOLIDAY, 2 * 60));
        assert!(records_window_open(d(12, 25), HOLIDAY, 12 * 3_600));
        let muhurat = SessionDayInfo {
            trading: false,
            muhurat_end_secs: Some(19 * 3_600),
        };
        assert!(
            !records_window_open(d(11, 8), muhurat, 17 * 3_600),
            "session tonight"
        );
        assert!(records_window_open(d(11, 8), muhurat, 20 * 3_600));
        // Every try of a summer evening fits before the 00:35 D+1 stop.
        let last_try = i64::from(summer_open) + i64::from(MAX_ATTEMPTS_PER_DAY - 1) * RETRY_SECS;
        assert!(
            last_try
                < i64::from(tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST),
            "{last_try}"
        );
    }

    /// Regression (2026-12-24 + Wave 48 M3): on a Muhurat or regular MCX day
    /// the copy opens two minutes after that day's own paper reset.
    #[test]
    fn a_muhurat_day_is_copied_two_minutes_after_its_own_reset() {
        use tickvault_common::config::{MuhuratTradingEntry, TradingConfig};
        use tickvault_common::trading_calendar::TradingCalendar;
        for (trading, date, start, end, opens) in [
            // Weekend Muhurat: opens 32 min after 15:40 Muhurat close = 16:12.
            (false, "2026-11-08", "14:05", "15:40", 16 * 3_600 + 12 * 60),
            // Summer weekday + evening Muhurat: regular MCX reset 23:35 -> opens 23:37.
            (true, "2026-07-15", "18:00", "19:15", 23 * 3_600 + 37 * 60),
        ] {
            let calendar = TradingCalendar::from_config(&TradingConfig {
                market_open_time: "09:15:00".to_owned(),
                market_close_time: "15:30:00".to_owned(),
                order_cutoff_time: "15:29:00".to_owned(),
                data_collection_start: "09:00:00".to_owned(),
                data_collection_end: "16:00:00".to_owned(),
                timezone: "Asia/Kolkata".to_owned(),
                max_orders_per_second: 10,
                nse_holidays: Vec::new(),
                muhurat_trading_dates: vec![MuhuratTradingEntry {
                    date: date.to_owned(),
                    name: "Diwali Muhurat".to_owned(),
                    session_start_ist: start.to_owned(),
                    session_end_ist: end.to_owned(),
                }],
                nse_mock_trading_dates: Vec::new(),
            })
            .expect("calendar");
            let day: NaiveDate = date.parse().expect("date");
            let (_, end_secs) = calendar.muhurat_session_secs(day).expect("published");
            let info = SessionDayInfo {
                trading,
                muhurat_end_secs: Some(end_secs),
            };
            let reset = crate::order_runtime::daily_reset_secs_for_date(&calendar, day);
            assert_eq!(records_open_secs(day, info), reset + 120, "{date}");
            assert_eq!(records_open_secs(day, info), opens, "{date}");
            assert!(!records_window_open(day, info, opens - 1), "{date}");
            assert!(records_window_open(day, info, opens), "{date}");
            assert_eq!(
                days_to_check(day, info, None, opens - 1)[0],
                day.pred_opt().expect("d")
            );
            assert_eq!(days_to_check(day, info, None, opens)[0], day);
            // All tries fit before the box may stop (`00:35 D+1` MCX stop).
            let last = i64::from(opens) + i64::from(MAX_ATTEMPTS_PER_DAY - 1) * RETRY_SECS;
            let stop =
                i64::from(tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST);
            assert!(last < stop, "{date}: {last} {stop}");
            let ordinary_winter =
                crate::order_runtime::daily_reset_secs_for_date(&calendar, d(12, 24));
            assert_eq!(records_open_secs(d(12, 24), TRADING), ordinary_winter + 120);
            let ordinary_summer =
                crate::order_runtime::daily_reset_secs_for_date(&calendar, d(7, 15));
            assert_eq!(records_open_secs(d(7, 15), TRADING), ordinary_summer + 120);
        }
    }

    #[test]
    fn days_to_check_takes_today_only_when_its_rows_are_final() {
        // Summer trading day (2026-07-15): final at 23:37 IST.
        let summer_open = 23 * 3_600 + 37 * 60;
        let today = days_to_check(d(7, 15), TRADING, Some(TRADING), summer_open);
        assert_eq!(today.first(), Some(&d(7, 15)));
        assert_eq!(today.len(), 7);
        assert_eq!(today.last(), Some(&d(7, 9)));
        let morning = days_to_check(d(12, 24), TRADING, Some(TRADING), 3_600);
        assert_eq!(morning.first(), Some(&d(12, 23)));
        // Winter trading day (2026-12-24) at 16:02 is still live MCX -> yesterday first.
        let winter_afternoon =
            days_to_check(d(12, 24), TRADING, Some(TRADING), RECORDS_OPEN_SECS_IST);
        assert_eq!(winter_afternoon.first(), Some(&d(12, 23)));
        // On D+1 (2026-12-25) during 00:00..00:01:59 while winter D (2026-12-24) is
        // still inside its 00:00..00:02 post-reset settle window, D is NOT included yet.
        let winter_0000 = days_to_check(d(12, 25), HOLIDAY, Some(TRADING), 0);
        assert_eq!(winter_0000.first(), Some(&d(12, 23)));
        assert!(!winter_0000.contains(&d(12, 24)));
        let winter_0001_59 = days_to_check(d(12, 25), HOLIDAY, Some(TRADING), 119);
        assert_eq!(winter_0001_59.first(), Some(&d(12, 23)));
        assert!(!winter_0001_59.contains(&d(12, 24)));
        // At 00:02 D+1 (2026-12-25) -> 2026-12-24 is settled and included first.
        let winter_next_midnight = days_to_check(d(12, 25), HOLIDAY, Some(TRADING), 2 * 60);
        assert_eq!(winter_next_midnight.first(), Some(&d(12, 24)));
        let holiday = days_to_check(d(12, 25), HOLIDAY, Some(TRADING), RECORDS_OPEN_SECS_IST);
        assert_eq!(holiday.first(), Some(&d(12, 24)));
    }

    #[test]
    fn each_evening_is_a_new_look_with_new_tries() {
        let before = look_of(d(12, 24), RECORDS_OPEN_SECS_IST - 1);
        let evening = look_of(d(12, 24), RECORDS_OPEN_SECS_IST);
        assert_ne!(before, evening, "the night before 08:30 is its own look");
        assert_eq!(evening, look_of(d(12, 24), 20 * 3_600));
        assert_ne!(evening, look_of(d(12, 25), RECORDS_OPEN_SECS_IST));
    }

    #[test]
    fn clean_scratch_removes_files_and_accepts_a_missing_folder() {
        let dir = std::env::temp_dir().join(format!("tv-order-scratch-{}", std::process::id()));
        clean_scratch(&dir);
        std::fs::create_dir_all(dir.join("sub")).expect("dirs");
        std::fs::write(dir.join("drill-1-0"), b"x").expect("file");
        clean_scratch(&dir);
        assert!(!dir.join("drill-1-0").exists());
        assert!(dir.join("sub").exists(), "only files");
        std::fs::remove_dir_all(&dir).expect("clean");
    }

    #[test]
    fn restore_days_are_read_as_dates_and_added_after_the_newest_days() {
        let cfg = PartitionRetentionConfig {
            restore_order_days: vec!["2026-11-03".to_string(), "3 Nov".to_string()],
            ..PartitionRetentionConfig::default()
        };
        let restore = restore_days(&cfg);
        assert_eq!(restore, vec![d(11, 3)], "a bad entry restores nothing");
        assert!(restore_days(&PartitionRetentionConfig::default()).is_empty());
        let newest = vec![d(12, 24), d(12, 23)];
        assert_eq!(
            with_older_days(
                newest.clone(),
                &[d(12, 23), d(11, 3), d(12, 30)],
                &[],
                d(12, 24)
            ),
            vec![d(12, 24), d(12, 23), d(11, 3)],
            "never twice, never a day not reached yet"
        );
        assert_eq!(with_older_days(newest.clone(), &[], &[], d(12, 24)), newest);
    }

    /// Regression (2026-12-24): a settle row written for a day older than the
    /// newest [`CHECK_DAYS`] never reached the off-box record.
    #[test]
    fn a_day_with_a_late_settle_row_is_looked_at_again() {
        let newest = days_to_check(d(12, 24), TRADING, Some(TRADING), RECORDS_OPEN_SECS_IST);
        let settled = [d(9, 29), d(9, 30), d(11, 3), d(12, 1), d(12, 23)];
        let days = with_older_days(newest.clone(), &[d(11, 3)], &settled, d(12, 24));
        assert_eq!(days[..newest.len()], newest);
        assert_eq!(
            days[newest.len()..],
            [d(11, 3), d(9, 30), d(12, 1)],
            "once each, and none the 90-day archive may have taken"
        );
    }

    /// Regression (2026-12-24): four tries that only met QuestDB's full export
    /// slots gave the day up for the evening. They are still said, once.
    #[test]
    fn next_state_does_not_count_a_busy_export_slot() {
        let mut state = DayState {
            attempts: MAX_ATTEMPTS_PER_DAY - 1,
            ..DayState::default()
        };
        let mut reported = Vec::new();
        for now in [1_000, 2_000, 3_000, 4_000, 5_000] {
            let (next, report) = next_state(state, AttemptEnd::Busy, now);
            assert_eq!(next.attempts, MAX_ATTEMPTS_PER_DAY - 1);
            assert_eq!(next.retry_at_unix, now + RETRY_SECS);
            assert!(!next.done, "still tried again");
            if report {
                reported.push(now);
            }
            state = next;
        }
        assert_eq!(reported, [4_000], "the fourth one, once");
        assert!(next_state(state, AttemptEnd::Failed, 6_000).1);
    }

    #[test]
    fn next_state_retries_a_failure_and_gives_up_once() {
        let mut state = DayState::default();
        for attempt in 1..=MAX_ATTEMPTS_PER_DAY {
            let (next, gave_up) = next_state(state, AttemptEnd::Failed, 1_000);
            assert_eq!(next.attempts, attempt);
            assert_eq!(next.retry_at_unix, 1_000 + RETRY_SECS);
            assert_eq!(gave_up, attempt == MAX_ATTEMPTS_PER_DAY);
            assert_eq!(next.done, gave_up);
            state = next;
        }
        let fresh = DayState::default();
        assert_eq!(next_state(fresh, AttemptEnd::Stopped, 5), (fresh, false));
        for end in [AttemptEnd::Finished, AttemptEnd::Shrunk] {
            let (next, gave_up) = next_state(fresh, end, 5);
            assert!(next.done && !gave_up, "{end:?}");
        }
        assert_eq!(next_state(fresh, AttemptEnd::Incomplete, 5).0.attempts, 1);
    }

    #[test]
    fn a_drill_is_due_after_four_weeks_and_overdue_after_five() {
        assert!(drill_due(None, d(12, 24)));
        assert!(!drill_due(Some(d(12, 1)), d(12, 24)));
        assert!(drill_due(Some(d(11, 26)), d(12, 24)));
        assert!(!drill_overdue(None, None, d(12, 24)), "nothing saved yet");
        assert!(!drill_overdue(None, Some(d(12, 1)), d(12, 24)));
        assert!(drill_overdue(None, Some(d(11, 1)), d(12, 24)));
        assert!(!drill_overdue(Some(d(11, 19)), Some(d(1, 1)), d(12, 24)));
        assert!(drill_overdue(Some(d(11, 18)), Some(d(1, 1)), d(12, 24)));
    }

    #[test]
    fn the_safety_file_is_copied_on_change_and_reported_once_when_stuck() {
        let mut t = StateTracker::default();
        assert!(t.needs_copy("a", 0), "the first look always copies");
        assert!(!t.report_now(STATE_STALE_SECS - 1));
        assert!(t.needs_copy("b", 60), "another change while behind");
        assert!(t.report_now(STATE_STALE_SECS), "behind since the first");
        assert!(!t.report_now(STATE_STALE_SECS + 60), "once per episode");
        t.note_copied("b".to_string());
        assert!(!t.needs_copy("b", 400));
        assert!(t.needs_copy("c", 500), "a new episode");
        assert!(!t.report_now(500 + STATE_STALE_SECS - 1));
        assert!(t.report_now(500 + STATE_STALE_SECS));
    }

    #[test]
    fn read_state_tells_a_missing_file_from_an_unusable_one() {
        let dir = std::env::temp_dir().join(format!("tv-order-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("state.json");
        let scratch = dir.join("scratch");
        assert_eq!(read_state(&path, &scratch), StateRead::Absent);
        std::fs::write(&path, b"TVSAFETY1 not a state").expect("write");
        assert!(matches!(
            read_state(&path, &scratch),
            StateRead::Unusable(_)
        ));
        let left = std::fs::read_dir(&scratch).expect("scratch").count();
        assert_eq!(left, 0, "no copy of the book is left behind");
        assert!(path.exists(), "the file itself is only read");
        std::fs::remove_dir_all(&dir).expect("clean");
    }

    /// Regression (2026-12-24): a restart before S3 answered found the empty
    /// book the first start had written, and said nothing.
    #[test]
    fn missing_since_survives_a_restart_until_s3_has_answered() {
        let dir = std::env::temp_dir().join(format!("tv-missing-since-{}", std::process::id()));
        let note = dir.join("note");
        let (first, later) = ((d(12, 24), 30_600), (d(12, 25), 5));
        assert_eq!(missing_since(&note, false, first), None);
        assert!(!note.exists(), "a normal start writes nothing");
        assert_eq!(missing_since(&note, true, first), Some(first));
        // The restart sees this box's own empty book.
        assert_eq!(missing_since(&note, false, later), Some(first));
        assert_eq!(missing_since(&note, true, later), Some(first));
        forget_missing_since(&note);
        assert_eq!(missing_since(&note, false, later), None, "answered");
        forget_missing_since(&note);
        for bad in ["", "2026-12-24", "2026-12-24 86400", "24 Dec 5"] {
            assert_eq!(parse_missing_since(bad.as_bytes()), None, "{bad:?}");
        }
        std::fs::remove_dir_all(&dir).expect("clean");
    }

    #[test]
    fn spawn_order_records_starts_nothing_when_switched_off() {
        let cfg = PartitionRetentionConfig::default();
        assert!(!cfg.order_records_enabled, "off unless a config says so");
        assert!(!cfg.order_restore_load_enabled);
        // No runtime here: reaching a spawn would panic.
        let questdb = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        assert!(!spawn_order_records(questdb, cfg));
    }

    #[test]
    fn test_wave50_records_window_open_at_blocks_winter_post_midnight_leak() {
        let mk = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).expect("valid date");
        let winter_tue = mk(2026, 12, 15);
        let winter_sat = mk(2026, 12, 19);
        let jan1 = mk(2027, 1, 1);
        assert!(!records_window_open_at(winter_tue, 0));
        assert!(!records_window_open_at(winter_tue, 59));
        assert!(records_window_open_at(winter_tue, 60));
        assert!(!records_window_open_at(winter_sat, 30));
        assert!(records_window_open_at(winter_sat, 60));
        assert!(!records_window_open_at(jan1, 30));
        assert!(records_window_open_at(jan1, 60));
    }

    #[test]
    fn test_wave51_budget_saturday_records_open_secs_opens_at_1602() {
        let mk = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).expect("valid date");
        let budget_sat = mk(2026, 1, 31);
        let closed_sun = mk(2026, 2, 1);
        let winter_fri = mk(2026, 1, 30);
        let summer_tue = mk(2026, 7, 14);
        assert_eq!(
            records_open_secs(budget_sat, TRADING),
            RECORDS_OPEN_SECS_IST
        );
        assert!(!records_window_open(
            budget_sat,
            TRADING,
            RECORDS_OPEN_SECS_IST - 1
        ));
        assert!(records_window_open(
            budget_sat,
            TRADING,
            RECORDS_OPEN_SECS_IST
        ));
        assert!(!prev_day_still_settling(budget_sat, TRADING, 0));
        assert_eq!(
            records_open_secs(closed_sun, HOLIDAY),
            RECORDS_OPEN_SECS_IST
        );
        assert_eq!(
            records_open_secs(winter_fri, TRADING),
            tickvault_common::constants::SECONDS_PER_DAY + 120
        );
        assert_eq!(records_open_secs(summer_tue, TRADING), 23 * 3_600 + 37 * 60);
    }

    proptest! {
        /// Whatever history exists, the pick is one of its days, old enough;
        /// and there is a pick whenever one is old enough.
        #[test]
        fn proptest_pick_drill_day_is_always_an_old_sealed_day(
            backs in proptest::collection::btree_set(0u64..2_000, 0..60),
            shift in 0u64..4_000,
        ) {
            let today = d(12, 24).checked_add_days(Days::new(shift)).expect("date");
            let days: Vec<NaiveDate> = backs
                .iter()
                .rev()
                .filter_map(|b| today.checked_sub_days(Days::new(*b)))
                .collect();
            let any_old = backs.iter().any(|b| *b >= DRILL_MIN_AGE_DAYS);
            match pick_drill_day(&days, today) {
                Some(day) => {
                    prop_assert!(days.contains(&day));
                    prop_assert!((today - day).num_days() >= 2);
                }
                None => prop_assert!(!any_old),
            }
        }
    }
}
