//! Runs the index diary (`index_diary`) once after each successful daily
//! build, on its own task: reads the dated mapping files not yet in the diary,
//! writes the changes to `index_membership_changes`, then saves its place.
//!
//! * The files stay on disk for a week, so a day the database refused is
//!   written on the next run under its own date.
//! * The place is saved only after the database accepted the rows and had a
//!   minute to put them on its disk. A crash in between writes the same rows
//!   again, which the table's key folds together.
//! * With no saved place (the first run ever) the past days are fetched once
//!   from the cold bucket. If that fails the diary does not start that day: a
//!   diary started late would say a stock was a member only from today.
//! * A saved place that cannot be read stops the diary and is reported. It is
//!   not rebuilt on its own.
//!
//! Nothing here is on the price path; no page is sent. An index that changed,
//! and a list that is missing or held, are one log line each day.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::{INDEX_CONSTITUENCY_SLUGS, IST_UTC_OFFSET_NANOS};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::operator_movers_universe::MAX_DAILY_MAPPING_BYTES;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::JoinOutcome;
use tickvault_storage::index_constituency_persistence::{
    INDEX_CONSTITUENCY_FEED_DHAN, IndexExpiryScope,
};
use tickvault_storage::index_membership_changes_persistence::{
    IndexMembershipChangeRow, MembershipChange, append_index_membership_changes,
    ensure_index_membership_changes_table,
};
use tickvault_storage::instrument_snapshot_fetch::{fetch_mapping_snapshots, mapping_file_date};
use tickvault_storage::off_worker::off_worker;
use tracing::{error, info, warn};

use super::index_diary::{
    DayOutcome, DiaryEntry, DiaryState, Lists, expiry_scope, lists_from_outcome, lists_to_hold,
    parse_mapping_file, process_day,
};

/// Folder of the diary's own files.
const DIARY_DIR: &str = "data/state/index-diary";
/// The saved place.
const STATE_FILE: &str = "last-lists.json";
/// Where the past days are unzipped on the first run; removed afterwards.
const PAST_DAYS_SUBDIR: &str = "past-days";
/// Largest saved place read (it is under 1 MB).
const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;
/// Tries per build, for a database or bucket that is briefly away.
const DIARY_ATTEMPTS: u32 = 3;
/// Wait between tries.
const DIARY_RETRY_SECS: u64 = 60;
/// Longest one try may take.
const DIARY_ATTEMPT_TIMEOUT_SECS: u64 = 900;

/// One diary run at a time.
static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Reads the saved place. `Ok(None)` when there is none yet.
fn load_state(dir: &Path) -> anyhow::Result<Option<DiaryState>> {
    let path = dir.join(STATE_FILE);
    match read_capped(&path, MAX_STATE_BYTES) {
        Ok(bytes) => DiaryState::parse(&bytes)
            .map(Some)
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(anyhow::anyhow!("{}: {err}", path.display())),
    }
}

/// Reads a whole file, refusing one over `cap` bytes.
fn read_capped(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > cap {
        return Err(std::io::Error::other("file is larger than expected"));
    }
    Ok(bytes)
}

/// Saves the place: temp file, flushed to disk, renamed, folder flushed.
fn save_state(dir: &Path, state: &DiaryState) -> anyhow::Result<()> {
    use std::io::Write as _;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(STATE_FILE);
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(state)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// What today's build may mark as left in the current-state table. Reads the
/// saved place to leave out a list that came back too short, and every list
/// the diary has no earlier copy of: with nothing to compare it with, a short
/// list cannot be told from a real one. Nothing is lost by waiting, the next
/// build marks whoever is still absent.
///
/// # Errors
/// The saved place cannot be read, so a short list could not be told from a
/// real one: the caller then marks nobody.
pub(super) fn todays_expiry_scope(
    date: &str,
    outcome: &JoinOutcome,
) -> anyhow::Result<IndexExpiryScope> {
    let mut scope = expiry_scope_in(Path::new(DIARY_DIR), date, outcome)?;
    if spot_list_is_mixed(Path::new(super::MAPPING_DIR), date) {
        scope.lists.retain(|list| list != super::NTM_INDEX_NAME);
    }
    Ok(scope)
}

/// Whether the spot list of `date` was topped up with an earlier day's names
/// (or nobody can say). Its members then prove nothing about that day: a
/// company that had left would be written down as still in.
fn spot_list_is_mixed(folder: &Path, date: &str) -> bool {
    crate::coverage_names::spot_list_was_topped_up(folder, date).unwrap_or(true)
}

fn expiry_scope_in(
    dir: &Path,
    date: &str,
    outcome: &JoinOutcome,
) -> anyhow::Result<IndexExpiryScope> {
    let state = load_state(dir)?.unwrap_or_else(DiaryState::empty);
    let lists = lists_from_outcome(outcome);
    let short = lists_to_hold(&state, &lists, date);
    if !short.is_empty() {
        warn!(date, lists = ?short, "index lists came back too short to believe; nobody on them is marked as left");
    }
    let mut not_judged = short;
    not_judged.extend(shorter_than_todays_own(&state, &lists, date));
    let new: Vec<String> = lists
        .into_keys()
        .filter(|name| !state.indices.contains_key(name))
        .collect();
    if !new.is_empty() {
        info!(date, lists = ?new, "index lists the diary has no earlier copy of; nobody on them is marked as left today");
    }
    not_judged.extend(new);
    Ok(expiry_scope(outcome, &not_judged))
}

/// Lists the diary already holds for `date` that this later build of the same
/// day got shorter. When the first build's table write failed, those stocks
/// still look absent to the table, so the shorter copy must mark nobody; the
/// next day judges the list again.
fn shorter_than_todays_own(state: &DiaryState, lists: &Lists, date: &str) -> Vec<String> {
    lists
        .iter()
        .filter(|(name, members)| {
            state
                .indices
                .get(*name)
                .is_some_and(|b| b.date.as_str() >= date && members.len() < b.members.len())
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Diary runs that failed every try. Not a lost-rows counter: the daily files
/// stay on disk and the next build writes the missing days. On the box only.
const DIARY_FAILED_COUNTER: &str = "tv_index_diary_runs_failed_total";

/// Starts one diary run after a successful build. A run still going keeps the
/// place; the files it does not reach wait for the next build.
// TEST-EXEMPT: spawns the task over live QuestDB and S3; the pass it drives is
// tested through `run_days`, `days_to_read` and `load_state`.
pub(super) fn spawn_index_diary(questdb: QuestDbConfig, bucket: String, today: String) {
    metrics::counter!(DIARY_FAILED_COUNTER).increment(0);
    drop(tokio::spawn(async move {
        let Ok(_running) = RUNNING.try_lock() else {
            info!("the index diary is still running; this build's lists wait for the next one");
            return;
        };
        let limit = Duration::from_secs(DIARY_ATTEMPT_TIMEOUT_SECS);
        let mut attempt = 1;
        loop {
            let failure = match tokio::time::timeout(
                limit,
                run_once(&questdb, &bucket, &today, Path::new(DIARY_DIR)),
            )
            .await
            {
                Ok(Ok(())) => return,
                Ok(Err(err)) => format!("{err:#}"),
                Err(_) => format!("took longer than {DIARY_ATTEMPT_TIMEOUT_SECS} s"),
            };
            if attempt >= DIARY_ATTEMPTS {
                metrics::counter!(DIARY_FAILED_COUNTER).increment(1);
                error!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    source = "index_diary",
                    date = %today,
                    attempt,
                    reason = %failure,
                    "the index joined/left diary was NOT updated today. The daily files are \
                     kept, so the next build writes the missing days under their own dates"
                );
                return;
            }
            warn!(date = %today, attempt, reason = %failure, "index diary try failed; trying again");
            attempt += 1;
            tokio::time::sleep(Duration::from_secs(DIARY_RETRY_SECS)).await;
        }
    }));
}

/// One try: find the days to read, then read them in order.
async fn run_once(
    questdb: &QuestDbConfig,
    bucket: &str,
    today: &str,
    dir: &Path,
) -> anyhow::Result<()> {
    let saved = off_worker(|| load_state(dir))?;
    let past = dir.join(PAST_DAYS_SUBDIR);
    if saved.is_none() {
        fetch_past_days(bucket, today, &past).await?;
    }
    let state = saved.unwrap_or_else(DiaryState::empty);
    let folders = [past.as_path(), Path::new(super::MAPPING_DIR)];
    let days = off_worker(|| days_to_read(&folders, &state.last_date, today))?;
    if days.is_empty() {
        return Ok(());
    }
    anyhow::ensure!(
        ensure_index_membership_changes_table(questdb).await,
        "the index_membership_changes table is not ready"
    );
    let settle = crate::daily_task_marker::ROWS_ON_DISK_LAG;
    run_days(questdb, dir, state, &days, settle).await?;
    off_worker(|| remove_folder(&past))?;
    Ok(())
}

/// Downloads the past days' files into an empty `past` folder.
async fn fetch_past_days(bucket: &str, today: &str, past: &Path) -> anyhow::Result<()> {
    off_worker(|| remove_folder(past))?;
    let Some(s3) = tickvault_storage::s3_cold::S3Cold::load(bucket).await else {
        info!("no cold bucket here: the index diary starts from the local files");
        return Ok(());
    };
    let files = fetch_mapping_snapshots(&s3, today, past).await?;
    info!(days = files.len(), "index diary: past days fetched");
    Ok(())
}

/// Removes a folder of our own scratch files; a missing one is fine.
fn remove_folder(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// The mapping files from `last_date` (read again: a list can arrive on a
/// second build) to `today`, oldest first, one per day. A later folder wins.
fn days_to_read(
    folders: &[&Path],
    last_date: &str,
    today: &str,
) -> std::io::Result<Vec<(String, PathBuf)>> {
    let mut days = std::collections::BTreeMap::new();
    for folder in folders {
        let entries = match std::fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(date) = name.to_str().and_then(mapping_file_date) else {
                continue;
            };
            if date >= last_date && date <= today {
                days.insert(date.to_owned(), entry.path());
            }
        }
    }
    Ok(days.into_iter().collect())
}

/// Reads each day into the diary: the rows of every day first, then, `settle`
/// after the last yes, the saved place. A day the database refuses ends the
/// run; the days before it keep their place.
async fn run_days(
    questdb: &QuestDbConfig,
    dir: &Path,
    mut state: DiaryState,
    days: &[(String, PathBuf)],
    settle: Duration,
) -> anyhow::Result<()> {
    let mut accepted = false;
    let mut refused = None;
    let expected: Vec<&str> = INDEX_CONSTITUENCY_SLUGS.iter().map(|(n, _)| *n).collect();
    for (date, path) in days {
        let read = off_worker(|| read_day(&state, date, path, &expected));
        let (outcome, sha256) = match read {
            Ok(read) => read,
            Err(err) => {
                // The next readable day is compared with the last good one.
                warn!(
                    date = %date,
                    path = %path.display(),
                    reason = %format!("{err:#}"),
                    "index diary: this day's file cannot be read, so the day is left out"
                );
                continue;
            }
        };
        let written = match rows_of(&outcome.entries, &sha256) {
            Ok(rows) => append_index_membership_changes(questdb, &rows).await,
            Err(err) => Err(err),
        };
        if let Err(err) = written {
            refused = Some(err);
            break;
        }
        report_day(date, &outcome);
        state = outcome.state;
        accepted = true;
    }
    if accepted {
        crate::daily_task_marker::settle_before_mark(settle, None).await;
        off_worker(|| save_state(dir, &state))?;
    }
    refused.map_or(Ok(()), Err)
}

/// Reads and compares one day's file. Returns its SHA-256 with the result.
fn read_day(
    state: &DiaryState,
    date: &str,
    path: &Path,
    expected: &[&str],
) -> anyhow::Result<(DayOutcome, String)> {
    let cap = u64::try_from(MAX_DAILY_MAPPING_BYTES)?;
    let bytes = read_capped(path, cap)?;
    let mut lists = parse_mapping_file(&bytes, date, expected).map_err(|e| anyhow::anyhow!(e))?;
    // The names file sits beside the mapping file; written down as missing.
    if spot_list_is_mixed(path.parent().unwrap_or_else(|| Path::new(".")), date) {
        lists.remove(super::NTM_INDEX_NAME);
    }
    let sha256 = tickvault_storage::raw_frame_fetch::file_sha256_hex(path)?;
    Ok((process_day(state, date, lists, expected), sha256))
}

/// The database rows of the diary's lines.
fn rows_of(entries: &[DiaryEntry], sha256: &str) -> anyhow::Result<Vec<IndexMembershipChangeRow>> {
    let recorded_at_nanos = chrono::Utc::now()
        .timestamp_nanos_opt()
        .ok_or_else(|| anyhow::anyhow!("the clock is out of range"))?
        .saturating_add(IST_UTC_OFFSET_NANOS);
    entries
        .iter()
        .map(|e| {
            let ts_nanos = super::ist_midnight_nanos(&e.date);
            anyhow::ensure!(ts_nanos > 0, "bad date {}", e.date);
            Ok(IndexMembershipChangeRow {
                ts_nanos,
                index_name: e.index_name.clone(),
                member_key: e.member_key.clone(),
                change: e.change,
                exchange_segment: ExchangeSegment::NseEquity.as_str(),
                feed: INDEX_CONSTITUENCY_FEED_DHAN,
                isin: e.member.isin.clone(),
                symbol: e.member.symbol.clone(),
                other_isin: e.other_isin.clone(),
                other_symbol: e.other_symbol.clone(),
                security_id: e.member.security_id,
                compared_with: e.compared_with.clone(),
                file_sha256: sha256.to_owned(),
                recorded_at_nanos,
            })
        })
        .collect()
}

/// One line per index that changed, and one naming the lists not judged.
fn report_day(date: &str, outcome: &DayOutcome) {
    if !outcome.missing.is_empty() || !outcome.held.is_empty() {
        warn!(
            date,
            missing = ?outcome.missing,
            held = ?outcome.held,
            "index lists NOT judged today: `missing` did not arrive, `held` came back too short"
        );
    }
    let mut changed: std::collections::BTreeMap<&str, (Vec<&str>, Vec<&str>, usize)> =
        std::collections::BTreeMap::new();
    for e in &outcome.entries {
        let symbol = e.member.symbol.as_str();
        match e.change {
            MembershipChange::Joined => changed.entry(&e.index_name).or_default().0.push(symbol),
            MembershipChange::Left => changed.entry(&e.index_name).or_default().1.push(symbol),
            MembershipChange::Renamed | MembershipChange::IsinChanged => {
                changed.entry(&e.index_name).or_default().2 += 1;
            }
            MembershipChange::Start
            | MembershipChange::IsinReplaced
            | MembershipChange::ListMissing
            | MembershipChange::ListHeld => {}
        }
    }
    for (index, (joined, left, renamed)) in changed {
        info!(date, index, joined = ?joined, left = ?left, renamed, "index changed");
    }
    info!(
        date,
        rows = outcome.entries.len(),
        "index diary: day recorded"
    );
}

#[cfg(test)]
#[path = "index_diary_run_tests.rs"]
mod tests;
