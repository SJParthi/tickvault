//! Fills today's contract file from the last good day when Dhan's instrument
//! file is badly cut, has lost an index option chain, or never arrived.
//!
//! Until 2026-12-24 a cut file was written as it came, so every contract it
//! lacked was simply not recorded that day, and with no file at all the whole
//! day ran without options.
//!
//! | Seen | Done |
//! |---|---|
//! | fewer than half of the last good day's live contracts | every live contract of that day which today's file lacks is added |
//! | NIFTY's or BANKNIFTY's chain gone, or under half its size | only that chain is filled the same way |
//! | no file of today at all, from [`STAND_IN_FROM_SECS_OF_DAY_IST`] on | the last good day's live contracts stand in until a build succeeds |
//! | anything else | nothing: the file is written as it came |
//!
//! Today's own rows always win: a contract is added only when neither its id
//! nor its terms are in today's file, so an id Dhan gave to another contract
//! overnight is never subscribed under its old meaning. Expired contracts are
//! never added. "Last good" is the newest earlier day on disk (at most a week)
//! that still holds both index chains.
//!
//! What was done is logged as an error and written to
//! `dhan-completed-contracts-<date>.json` beside the contract file. The
//! overnight compare reads that note: a filled file holds yesterday's rows, so
//! comparing it with yesterday would say "no change" without having looked.
//!
//! Honest limits: contracts first listed on a cut morning are missing until a
//! later build gets the whole file, and the file is not downloaded again that
//! day unless the app restarts. A cut that leaves more than half is not seen
//! here. An added contract that was adjusted overnight keeps its old strike.
//!
//! Cost: one more parse of a contract file per build, about 136,000 rows, off
//! the shared worker. Nothing here is on the price path.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tickvault_common::error_code::ErrorCode;
use tracing::{error, info};

use super::{ARTIFACT_RETENTION_DAYS, MAPPING_DIR};
use crate::dhan_contract_universe::{
    ContractRow, FULL_CHAIN_INDEX_UNDERLYINGS, contract_artifact_path, day_key,
    write_contract_artifact, write_contract_artifact_in,
};
use crate::dhan_live_universe::earlier_ist_dates;

/// The note's file name, up to the date. Swept and copied to the cold bucket
/// like the other dated files.
pub(super) const COMPLETED_NOTE_PREFIX: &str = "dhan-completed-contracts-";

/// 08:55 IST: a day with no contract file by now gets the last good contracts.
/// Late enough for several tries, early enough for the first contract
/// subscriptions. A start after this hour gives its first build the chance to
/// finish or fail before it falls back.
pub(super) const STAND_IN_FROM_SECS_OF_DAY_IST: u32 = 8 * 3_600 + 55 * 60;

/// How long until [`STAND_IN_FROM_SECS_OF_DAY_IST`]; `None` from then on.
pub(super) fn until_stand_in(now_secs_of_day_ist: u32) -> Option<Duration> {
    STAND_IN_FROM_SECS_OF_DAY_IST
        .checked_sub(now_secs_of_day_ist)
        .filter(|left| *left > 0)
        .map(|left| Duration::from_secs(u64::from(left)))
}

/// Waits for `step` (a build, or the wait before the next one) and runs
/// `stand_in` once if it is still going after `due`, so a download that hangs
/// for minutes does not hold back the last good contracts. `step` stands still
/// while `stand_in` runs, so a build can never write its contract file between
/// the look at the folder and the stand-in.
pub(super) async fn with_stand_in_at<T>(
    step: impl Future<Output = T>,
    due: Option<Duration>,
    stand_in: impl FnOnce(),
) -> T {
    let mut step = std::pin::pin!(step);
    if let Some(due) = due {
        tokio::select! {
            biased;
            done = &mut step => return done,
            () = tokio::time::sleep(due) => stand_in(),
        }
    }
    step.await
}

/// What was filled in, and from where.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CompletedNote {
    /// Length of the contract file this note is about, 0 until it is written.
    /// A later whole file has another length and is not covered by the note.
    pub bytes: u64,
    /// The day the added contracts come from.
    pub from_day: String,
    /// Why today's own file was not enough.
    pub why: String,
    /// Live contracts Dhan sent today.
    pub received: usize,
    /// Contracts added.
    pub added: usize,
}

fn contracts_path(dir: &Path, date: &str) -> PathBuf {
    dir.join(contract_artifact_path(date).file_name().unwrap_or_default())
}

/// The note about the contract file of `date`.
pub(crate) fn note_path(dir: &Path, date: &str) -> PathBuf {
    dir.join(format!("{COMPLETED_NOTE_PREFIX}{date}.json"))
}

/// Fewer than half of what there was.
const fn is_cut(now: usize, before: usize) -> bool {
    now.saturating_mul(2) < before
}

fn is_chain_row(row: &ContractRow, index: &str) -> bool {
    row.c == "OPTIDX" && row.x == "NSE" && row.u == index
}

/// Live contracts in the full option chain of `index`.
fn chain_len(rows: &[ContractRow], index: &str, today_ymd: u32) -> usize {
    rows.iter()
        .filter(|r| r.e >= today_ymd && is_chain_row(r, index))
        .count()
}

/// One earlier day's contracts that are still live; `None` when the file does
/// not read or holds none.
fn read_live(dir: &Path, day: &str, today_ymd: u32) -> Option<Vec<ContractRow>> {
    let bytes = std::fs::read(contracts_path(dir, day)).ok()?;
    let mut rows: Vec<ContractRow> = serde_json::from_slice(&bytes).ok()?;
    rows.retain(|r| r.e >= today_ymd);
    (!rows.is_empty()).then_some(rows)
}

/// The newest earlier day holding both index chains, else the newest that
/// reads. Normally one file read; at most [`ARTIFACT_RETENTION_DAYS`].
fn last_good(dir: &Path, date: &str, today_ymd: u32) -> Option<(String, Vec<ContractRow>)> {
    let mut newest = None;
    for day in earlier_ist_dates(date, ARTIFACT_RETENTION_DAYS) {
        let Some(rows) = read_live(dir, &day, today_ymd) else {
            continue;
        };
        if FULL_CHAIN_INDEX_UNDERLYINGS
            .iter()
            .all(|index| chain_len(&rows, index, today_ymd) > 0)
        {
            return Some((day, rows));
        }
        newest.get_or_insert((day, rows));
    }
    newest
}

/// What a contract is, without its id and lot.
fn terms(r: &ContractRow) -> (&str, &str, &str, u32, i64, &str) {
    (&r.x, &r.c, &r.u, r.e, r.s, &r.l)
}

/// The rows of `earlier` to add to `fresh`: all of them when the file is
/// `cut`, else those of the `lost` chains, and never one whose id (with its
/// exchange) or terms today's file already holds. O(rows of both).
fn rows_to_add(
    fresh: &[ContractRow],
    earlier: Vec<ContractRow>,
    cut: bool,
    lost: &[&str],
) -> Vec<ContractRow> {
    let ids: HashSet<(u64, &str)> = fresh.iter().map(|r| (r.i, r.x.as_str())).collect();
    let held: HashSet<_> = fresh.iter().map(terms).collect();
    earlier
        .into_iter()
        .filter(|r| cut || lost.iter().any(|index| is_chain_row(r, index)))
        .filter(|r| !ids.contains(&(r.i, r.x.as_str())) && !held.contains(&terms(r)))
        .collect()
}

/// Today's contracts, completed from the last good day in `dir` when `fresh`
/// is badly cut or lacks an index chain; the note says what was done.
fn complete_from_last_good(
    dir: &Path,
    date: &str,
    mut fresh: Vec<ContractRow>,
) -> (Vec<ContractRow>, Option<CompletedNote>) {
    let today = day_key(date);
    let Some((from_day, earlier)) = last_good(dir, date, today) else {
        return (fresh, None);
    };
    let received = fresh.iter().filter(|r| r.e >= today).count();
    let before = earlier.len();
    let cut = is_cut(received, before);
    let lost: Vec<&str> = FULL_CHAIN_INDEX_UNDERLYINGS
        .into_iter()
        .filter(|index| {
            is_cut(
                chain_len(&fresh, index, today),
                chain_len(&earlier, index, today),
            )
        })
        .collect();
    if !cut && lost.is_empty() {
        return (fresh, None);
    }
    // What an earlier build wrote today goes in first: only that file holds
    // the contracts listed today. The last good day fills what is left.
    let came = fresh.len();
    let own = read_live(dir, date, today).unwrap_or_default();
    let from_today = rows_to_add(&fresh, own, cut, &lost);
    fresh.extend(from_today);
    let from_earlier = rows_to_add(&fresh, earlier, cut, &lost);
    fresh.extend(from_earlier);
    let added = fresh.len() - came;
    if added == 0 {
        return (fresh, None);
    }
    let why = if received == 0 {
        "Dhan's file of today has no live contract, or did not arrive".to_owned()
    } else if cut {
        format!("today's file holds {received} live contracts, the last good one {before}")
    } else {
        format!("the option chain of {} is missing or cut", lost.join(", "))
    };
    let note = CompletedNote {
        bytes: 0,
        from_day,
        why,
        received,
        added,
    };
    (fresh, Some(note))
}

/// The rows to write as today's contracts. When they were completed this logs
/// it and writes the note, before the contract file, so nobody can meet a
/// filled file without its note.
fn prepare(dir: &Path, date: &str, fresh: Vec<ContractRow>) -> Vec<ContractRow> {
    let (rows, note) = complete_from_last_good(dir, date, fresh);
    if let Some(note) = note {
        error!(
            code = ErrorCode::WsGapConnectionState.code_str(),
            source = "contract_file_completed_from_last_good",
            date,
            from_day = %note.from_day,
            why = %note.why,
            received = note.received,
            added = note.added,
            "today's contract file is not whole: the missing live contracts were taken from the \
             last good day. Contracts first listed today may still be missing"
        );
        if let Err(err) = save_note(dir, date, note, &rows) {
            error!(
                code = ErrorCode::WsGapConnectionState.code_str(),
                source = "contract_file_completed_note_failed",
                date,
                %err,
                "the note that today's contract file was filled could not be written, so the \
                 overnight compare may call an unchecked name unchanged"
            );
        }
    }
    rows
}

/// Writes the day's contract file into `dir`, completed when it must be.
fn write_in(dir: &Path, date: &str, fresh: Vec<ContractRow>) -> anyhow::Result<usize> {
    let rows = prepare(dir, date, fresh);
    write_contract_artifact_in(dir, date, &rows)?;
    Ok(rows.len())
}

/// Zero-allocation `io::Write` sink that counts serialized bytes without
/// materializing a redundant ~12 MB JSON buffer in memory.
struct ByteCounter(u64);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .saturating_add(u64::try_from(buf.len()).unwrap_or(u64::MAX));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn save_note(
    dir: &Path,
    date: &str,
    mut note: CompletedNote,
    rows: &[ContractRow],
) -> anyhow::Result<()> {
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, rows)?;
    note.bytes = counter.0;
    std::fs::create_dir_all(dir)?;
    let path = note_path(dir, date);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&note)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Writes the day's contract file, completed when it must be. Returns how many
/// contracts it holds.
///
/// # Errors
/// The contract file cannot be written.
pub(super) fn write_days_contracts(date: &str, fresh: Vec<ContractRow>) -> anyhow::Result<usize> {
    let rows = prepare(Path::new(MAPPING_DIR), date, fresh);
    write_contract_artifact(date, &rows)?;
    Ok(rows.len())
}

/// What the build ends with: the contract file as `first` wrote it, or one more
/// write through `again` when that failed. By then the index lists have taken
/// their minutes, which is often long enough for a full disk to clear. An error
/// here fails the build, so the day is tried again instead of being ticked off
/// without its options.
///
/// # Errors
/// Both writes failed.
pub(super) fn written_or_again(
    date: &str,
    first: anyhow::Result<usize>,
    again: impl FnOnce() -> anyhow::Result<usize>,
) -> anyhow::Result<usize> {
    let first_err = match first {
        Ok(contracts) => return Ok(contracts),
        Err(err) => err,
    };
    again()
        .inspect(|contracts| {
            info!(
                date,
                contracts, "contract artifact written on the second try"
            )
        })
        .map_err(|err| {
            anyhow::anyhow!("the contract file could not be written: {first_err}; again: {err}")
        })
}

/// When today has no readable contract file, writes one from the last good day.
/// Returns how many contracts it holds, `None` when nothing was written. The build goes on retrying and replaces it.
pub(super) fn stand_in_when_missing(date: &str) -> Option<usize> {
    stand_in_when_missing_in(Path::new(MAPPING_DIR), date)
}

fn stand_in_when_missing_in(dir: &Path, date: &str) -> Option<usize> {
    // Readable, not just there: a power cut can leave an empty or cut file.
    if read_live(dir, date, day_key(date)).is_some() {
        return None;
    }
    last_good(dir, date, day_key(date))?;
    match write_in(dir, date, Vec::new()) {
        Ok(contracts) => Some(contracts),
        Err(err) => {
            error!(
                code = ErrorCode::WsGapConnectionState.code_str(),
                source = "contract_file_stand_in_failed",
                date,
                %err,
                "today has no contract file and the last good day's contracts could not be \
                 written in its place"
            );
            None
        }
    }
}

/// The note about the contract file of `date` that is `file_len` bytes long;
/// `None` when that file is what Dhan sent.
pub(crate) fn completed_contracts_note(
    dir: &Path,
    date: &str,
    file_len: u64,
) -> Option<CompletedNote> {
    let bytes = std::fs::read(note_path(dir, date)).ok()?;
    let note: CompletedNote = serde_json::from_slice(&bytes).ok()?;
    (note.bytes == file_len).then_some(note)
}

#[cfg(test)]
#[path = "contracts_last_good_tests.rs"]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::*;

    #[test]
    fn test_wave42_contracts_last_good_zero_alloc_byte_counter() {
        let rows = vec![
            ContractRow {
                i: 50_001,
                x: "NSE".to_owned(),
                c: "OPTIDX".to_owned(),
                e: 20261231,
                s: 2_500_000,
                l: "CE".to_owned(),
                u: "NIFTY".to_owned(),
                z: 75,
            },
            ContractRow {
                i: 50_002,
                x: "BSE".to_owned(),
                c: "OPTIDX".to_owned(),
                e: 20261231,
                s: 8_000_000,
                l: "PE".to_owned(),
                u: "SENSEX".to_owned(),
                z: 20,
            },
        ];
        let mut counter = ByteCounter(0);
        serde_json::to_writer(&mut counter, &rows).expect("serialize");
        let expected = u64::try_from(serde_json::to_vec(&rows).expect("vec").len()).expect("len");
        assert_eq!(counter.0, expected);
    }
}
