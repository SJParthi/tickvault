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

use tickvault_common::constants::{
    CSV_EXCHANGE_MCX, CSV_INSTRUMENT_FUTCOM, CSV_INSTRUMENT_OPTFUT, is_mcx_major_future_underlying,
    is_mcx_major_option_underlying,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::InstrumentClass;
use tracing::{error, info};

use super::{ARTIFACT_RETENTION_DAYS, MAPPING_DIR};
use crate::dhan_contract_universe::{
    ContractRow, FULL_CHAIN_INDEX_UNDERLYINGS, authorized_equity_index_option_segment,
    contract_artifact_path, day_key, write_contract_artifact, write_contract_artifact_in,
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

/// Returns `true` when `s` contains `"NSETEST"` (ASCII case-insensitive).
fn contains_nsetest(s: &str) -> bool {
    const NEEDLE: &[u8] = b"NSETEST";
    s.as_bytes()
        .windows(NEEDLE.len())
        .any(|w| w.eq_ignore_ascii_case(NEEDLE))
}

/// Whether `r` is an authorized BSE `SENSEX` index future row.
fn is_sensex_future_row(r: &ContractRow) -> bool {
    r.i != 0 && r.x == "BSE" && r.c == "FUTIDX" && r.u.trim() == "SENSEX"
}

/// Whether `r` is an authorized BSE `SENSEX` index option (`OPTIDX`) row
/// (non-zero id, positive strike, `CE`/`PE` leg, no control characters;
/// excludes `BANKEX`, `SENSEX50`, and all BSE `OPTSTK`).
fn is_sensex_option_row(r: &ContractRow) -> bool {
    r.i != 0
        && r.x == "BSE"
        && r.s > 0
        && matches!(r.l.as_str(), "CE" | "PE")
        && authorized_equity_index_option_segment(
            InstrumentClass::from_master_field(&r.c),
            &r.x,
            &r.u,
        ) == Some(ExchangeSegment::BseFno)
}

/// Whether `r` is an authorized NSE index future (`FUTIDX`) row
/// (non-zero id, non-blank underlying, excluding vendor `NSETEST` rows).
fn is_nse_index_future_row(r: &ContractRow) -> bool {
    let u = r.u.trim();
    r.i != 0 && r.x == "NSE" && r.c == "FUTIDX" && !u.is_empty() && !contains_nsetest(u)
}

/// Whether `r` is an authorized MCX commodity future (`FUTCOM`) row among the
/// 20 major commodity underlyings (non-zero id, no control characters).
fn is_mcx_future_row(r: &ContractRow) -> bool {
    let u = r.u.trim();
    r.i != 0
        && r.x == CSV_EXCHANGE_MCX
        && r.c == CSV_INSTRUMENT_FUTCOM
        && !r.u.chars().any(char::is_control)
        && is_mcx_major_future_underlying(u)
}

/// Whether `r` is an authorized MCX commodity option (`OPTFUT`) row among the
/// 10 major commodity option chains (non-zero id, positive strike, CE/PE leg,
/// no control characters).
fn is_mcx_option_row(r: &ContractRow) -> bool {
    let u = r.u.trim();
    r.i != 0
        && r.x == CSV_EXCHANGE_MCX
        && r.c == CSV_INSTRUMENT_OPTFUT
        && r.s > 0
        && matches!(r.l.as_str(), "CE" | "PE")
        && !r.u.chars().any(char::is_control)
        && is_mcx_major_option_underlying(u)
}

/// Whether `r` is an operator-authorized futures contract row: NSE index/stock
/// futures (non-zero id, non-blank underlying, excluding vendor `NSETEST` rows),
/// BSE `SENSEX` index futures, or authorized MCX commodity futures.
fn is_authorized_future_row(r: &ContractRow) -> bool {
    let u = r.u.trim();
    (r.i != 0
        && r.x == "NSE"
        && (r.c == "FUTIDX" || r.c == "FUTSTK")
        && !u.is_empty()
        && !contains_nsetest(u))
        || is_sensex_future_row(r)
        || is_mcx_future_row(r)
}

/// Live contracts in the full option chain of `index`.
fn chain_len(rows: &[ContractRow], index: &str, today_ymd: u32) -> usize {
    rows.iter()
        .filter(|r| r.e >= today_ymd && is_chain_row(r, index))
        .count()
}

/// Live authorized futures contracts in `rows`.
fn live_future_count(rows: &[ContractRow], today_ymd: u32) -> usize {
    rows.iter()
        .filter(|r| r.e >= today_ymd && is_authorized_future_row(r))
        .count()
}

/// Live authorized NSE index futures (`FUTIDX`) contracts in `rows`.
fn live_nse_index_future_count(rows: &[ContractRow], today_ymd: u32) -> usize {
    rows.iter()
        .filter(|r| r.e >= today_ymd && is_nse_index_future_row(r))
        .count()
}

/// Live BSE `SENSEX` index futures contracts in `rows`.
fn live_sensex_future_count(rows: &[ContractRow], today_ymd: u32) -> usize {
    rows.iter()
        .filter(|r| r.e >= today_ymd && is_sensex_future_row(r))
        .count()
}

/// Live authorized BSE `SENSEX` index option (`OPTIDX`) contracts in `rows`.
fn live_sensex_option_count(rows: &[ContractRow], today_ymd: u32) -> usize {
    rows.iter()
        .filter(|r| r.e >= today_ymd && is_sensex_option_row(r))
        .count()
}

/// Live authorized MCX commodity futures (`FUTCOM`) contracts in `rows`.
fn live_mcx_future_count(rows: &[ContractRow], today_ymd: u32) -> usize {
    rows.iter()
        .filter(|r| r.e >= today_ymd && is_mcx_future_row(r))
        .count()
}

/// Live authorized MCX commodity option (`OPTFUT`) contracts in `rows`.
fn live_mcx_option_count(rows: &[ContractRow], today_ymd: u32) -> usize {
    rows.iter()
        .filter(|r| r.e >= today_ymd && is_mcx_option_row(r))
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

/// The newest earlier day selected by completeness preference (normally one
/// file read on a healthy day; at most [`ARTIFACT_RETENTION_DAYS`]):
/// 1. Both index option chains (`NIFTY` & `BANKNIFTY`) + live NSE index futures
///    + live BSE `SENSEX` futures + live BSE `SENSEX` options + live MCX
///    `FUTCOM` + live MCX `OPTFUT` (returned immediately).
/// 2. Same as (1) without BSE `SENSEX` options (Wave 47 full files).
/// 3. Both index chains + NSE/SENSEX futures + MCX `FUTCOM` (preferring days
///    that also carry BSE `SENSEX` options).
/// 4. Both index chains + NSE index futures + BSE `SENSEX` futures (preferring
///    days that also carry BSE `SENSEX` options).
/// 5. Both index chains + live futures + BSE `SENSEX` futures.
/// 6. Both index chains + live futures.
/// 7. Both index chains (pre-Wave-46 options-only compatibility).
/// 8. Newest readable live file.
fn last_good(dir: &Path, date: &str, today_ymd: u32) -> Option<(String, Vec<ContractRow>)> {
    const MAX_TIER: u8 = 9;
    let mut best: Option<(u8, String, Vec<ContractRow>)> = None;
    for day in earlier_ist_dates(date, ARTIFACT_RETENTION_DAYS) {
        let Some(rows) = read_live(dir, &day, today_ymd) else {
            continue;
        };
        let has_chains = FULL_CHAIN_INDEX_UNDERLYINGS
            .iter()
            .all(|index| chain_len(&rows, index, today_ymd) > 0);
        let tier = if has_chains {
            let has_futures = live_future_count(&rows, today_ymd) > 0;
            let has_nse_idx_futures = live_nse_index_future_count(&rows, today_ymd) > 0;
            let has_sensex_futures = live_sensex_future_count(&rows, today_ymd) > 0;
            let has_sensex_options = live_sensex_option_count(&rows, today_ymd) > 0;
            let has_mcx_futures = live_mcx_future_count(&rows, today_ymd) > 0;
            let has_mcx_options = live_mcx_option_count(&rows, today_ymd) > 0;
            if has_futures
                && has_nse_idx_futures
                && has_sensex_futures
                && has_sensex_options
                && has_mcx_futures
                && has_mcx_options
            {
                MAX_TIER
            } else if has_futures
                && has_nse_idx_futures
                && has_sensex_futures
                && has_mcx_futures
                && has_mcx_options
            {
                8
            } else if has_futures
                && has_nse_idx_futures
                && has_sensex_futures
                && has_sensex_options
                && has_mcx_futures
            {
                7
            } else if has_futures && has_nse_idx_futures && has_sensex_futures && has_mcx_futures {
                6
            } else if has_futures && has_nse_idx_futures && has_sensex_futures && has_sensex_options
            {
                5
            } else if has_futures && has_nse_idx_futures && has_sensex_futures {
                4
            } else if has_futures && has_sensex_futures {
                3
            } else if has_futures {
                2
            } else {
                1
            }
        } else {
            0
        };
        if tier == MAX_TIER {
            return Some((day, rows));
        }
        if best
            .as_ref()
            .is_none_or(|(best_tier, _, _)| tier > *best_tier)
        {
            best = Some((tier, day, rows));
        }
    }
    best.map(|(_, day, rows)| (day, rows))
}

/// What a contract is, without its id and lot.
fn terms(r: &ContractRow) -> (&str, &str, &str, u32, i64, &str) {
    (&r.x, &r.c, r.u.trim(), r.e, r.s, &r.l)
}

/// Which missing subsets of an earlier day's live rows should be backfilled
/// into today's contract file.
#[derive(Clone, Copy)]
struct CompletionScope<'a> {
    cut: bool,
    lost_chains: &'a [&'a str],
    futures_cut: bool,
    nse_index_futures_cut: bool,
    sensex_futures_cut: bool,
    sensex_options_cut: bool,
    mcx_futures_cut: bool,
    mcx_options_cut: bool,
}

impl CompletionScope<'_> {
    fn matches(self, row: &ContractRow) -> bool {
        self.cut
            || self
                .lost_chains
                .iter()
                .any(|index| is_chain_row(row, index))
            || (self.futures_cut && is_authorized_future_row(row))
            || (self.nse_index_futures_cut && is_nse_index_future_row(row))
            || (self.sensex_futures_cut && is_sensex_future_row(row))
            || (self.sensex_options_cut && is_sensex_option_row(row))
            || (self.mcx_futures_cut && is_mcx_future_row(row))
            || (self.mcx_options_cut && is_mcx_option_row(row))
    }
}

/// The rows of `earlier` to add to `fresh`: all of them when the file is
/// `cut`, else those matching lost index option chains and/or cut futures/BSE
/// SENSEX options/MCX sets, and never one whose id (with its exchange) or terms
/// today's file already holds. Cold path, O(rows of both).
fn rows_to_add_for(
    fresh: &[ContractRow],
    earlier: Vec<ContractRow>,
    scope: CompletionScope<'_>,
) -> Vec<ContractRow> {
    let ids: HashSet<(u64, &str)> = fresh.iter().map(|r| (r.i, r.x.as_str())).collect();
    let held: HashSet<_> = fresh.iter().map(terms).collect();
    earlier
        .into_iter()
        .filter(|r| scope.matches(r))
        .filter(|r| !ids.contains(&(r.i, r.x.as_str())) && !held.contains(&terms(r)))
        .collect()
}

/// Test-facing 4-arg wrapper preserved for `contracts_last_good_tests.rs`.
#[cfg(test)]
fn rows_to_add(
    fresh: &[ContractRow],
    earlier: Vec<ContractRow>,
    cut: bool,
    lost: &[&str],
) -> Vec<ContractRow> {
    rows_to_add_for(
        fresh,
        earlier,
        CompletionScope {
            cut,
            lost_chains: lost,
            futures_cut: false,
            nse_index_futures_cut: false,
            sensex_futures_cut: false,
            sensex_options_cut: false,
            mcx_futures_cut: false,
            mcx_options_cut: false,
        },
    )
}

/// Today's contracts, completed from the last good day in `dir` when `fresh`
/// is badly cut, lacks an index chain, or loses live futures / NSE index
/// futures / BSE SENSEX futures or options / MCX commodity futures or options;
/// the note says what was done.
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
    let fresh_futures = live_future_count(&fresh, today);
    let earlier_futures = live_future_count(&earlier, today);
    let futures_cut = is_cut(fresh_futures, earlier_futures);
    let fresh_nse_idx_futures = live_nse_index_future_count(&fresh, today);
    let earlier_nse_idx_futures = live_nse_index_future_count(&earlier, today);
    let nse_index_futures_cut = is_cut(fresh_nse_idx_futures, earlier_nse_idx_futures);
    let fresh_sensex_futures = live_sensex_future_count(&fresh, today);
    let earlier_sensex_futures = live_sensex_future_count(&earlier, today);
    let sensex_futures_cut = is_cut(fresh_sensex_futures, earlier_sensex_futures);
    let fresh_sensex_options = live_sensex_option_count(&fresh, today);
    let earlier_sensex_options = live_sensex_option_count(&earlier, today);
    let sensex_options_cut = is_cut(fresh_sensex_options, earlier_sensex_options);
    let fresh_mcx_futures = live_mcx_future_count(&fresh, today);
    let earlier_mcx_futures = live_mcx_future_count(&earlier, today);
    let mcx_futures_cut = is_cut(fresh_mcx_futures, earlier_mcx_futures);
    let fresh_mcx_options = live_mcx_option_count(&fresh, today);
    let earlier_mcx_options = live_mcx_option_count(&earlier, today);
    let mcx_options_cut = is_cut(fresh_mcx_options, earlier_mcx_options);
    if !cut
        && lost.is_empty()
        && !futures_cut
        && !nse_index_futures_cut
        && !sensex_futures_cut
        && !sensex_options_cut
        && !mcx_futures_cut
        && !mcx_options_cut
    {
        return (fresh, None);
    }
    let scope = CompletionScope {
        cut,
        lost_chains: &lost,
        futures_cut,
        nse_index_futures_cut,
        sensex_futures_cut,
        sensex_options_cut,
        mcx_futures_cut,
        mcx_options_cut,
    };
    // What an earlier build wrote today goes in first: only that file holds
    // the contracts listed today. The last good day fills what is left.
    let came = fresh.len();
    let own = read_live(dir, date, today).unwrap_or_default();
    let from_today = rows_to_add_for(&fresh, own, scope);
    fresh.extend(from_today);
    let from_earlier = rows_to_add_for(&fresh, earlier, scope);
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
        let mut parts: Vec<String> = Vec::new();
        if !lost.is_empty() {
            parts.push(format!(
                "the option chain of {} is missing or cut",
                lost.join(", ")
            ));
        }
        if futures_cut {
            parts.push(format!(
                "live futures cut ({fresh_futures} vs {earlier_futures} last good)"
            ));
        }
        if nse_index_futures_cut {
            parts.push(format!(
                "NSE index futures cut ({fresh_nse_idx_futures} vs {earlier_nse_idx_futures} last good)"
            ));
        }
        if sensex_futures_cut {
            parts.push(format!(
                "BSE SENSEX futures missing or cut ({fresh_sensex_futures} vs {earlier_sensex_futures} last good)"
            ));
        }
        if sensex_options_cut {
            parts.push(format!(
                "BSE SENSEX options missing or cut ({fresh_sensex_options} vs {earlier_sensex_options} last good)"
            ));
        }
        if mcx_futures_cut {
            parts.push(format!(
                "MCX commodity futures missing or cut ({fresh_mcx_futures} vs {earlier_mcx_futures} last good)"
            ));
        }
        if mcx_options_cut {
            parts.push(format!(
                "MCX commodity options missing or cut ({fresh_mcx_options} vs {earlier_mcx_options} last good)"
            ));
        }
        parts.join("; ")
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

#[cfg(test)]
mod wave46_tests {
    use super::*;

    const TODAY: &str = "2026-12-24";
    const YESTERDAY: &str = "2026-12-23";
    const LIVE: u32 = 20_261_231;
    const EXPIRED: u32 = 20_261_223;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tv-contracts-last-good-w46-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }

        fn put(&self, day: &str, rows: &[ContractRow]) {
            write_contract_artifact_in(&self.0, day, rows).expect("written");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn option_chain(name: &str, first: u64, n: u64, expiry: u32) -> Vec<ContractRow> {
        (0..n)
            .map(|k| ContractRow {
                i: first + k,
                x: "NSE".to_owned(),
                c: "OPTIDX".to_owned(),
                e: expiry,
                s: 2_000_000 + i64::try_from(k).expect("small") * 5_000,
                l: "CE".to_owned(),
                u: name.to_owned(),
                z: 75,
            })
            .collect()
    }

    fn future_row(id: u64, exch: &str, class: &str, underlying: &str, expiry: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: exch.to_owned(),
            c: class.to_owned(),
            e: expiry,
            s: 0,
            l: String::new(),
            u: underlying.to_owned(),
            z: 20,
        }
    }

    fn base_chains() -> Vec<ContractRow> {
        [
            option_chain("NIFTY", 1_000, 40, LIVE),
            option_chain("BANKNIFTY", 2_000, 40, LIVE),
        ]
        .concat()
    }

    fn nse_live_futures() -> Vec<ContractRow> {
        let specs = [
            ("FUTIDX", "NIFTY", 20_261_231),
            ("FUTIDX", "BANKNIFTY", 20_261_231),
            ("FUTSTK", "RELIANCE", 20_261_231),
            ("FUTSTK", "TCS", 20_261_231),
            ("FUTSTK", "INFY", 20_261_231),
            ("FUTSTK", "HDFCBANK", 20_261_231),
            ("FUTSTK", "ICICIBANK", 20_261_231),
            ("FUTSTK", "SBIN", 20_261_231),
            ("FUTSTK", "LT", 20_261_231),
            ("FUTSTK", "ITC", 20_261_231),
        ];
        specs
            .into_iter()
            .enumerate()
            .map(|(k, (class, underlying, expiry))| {
                future_row(
                    30_000 + u64::try_from(k).expect("small"),
                    "NSE",
                    class,
                    underlying,
                    expiry,
                )
            })
            .collect()
    }

    fn sensex_live_futures() -> Vec<ContractRow> {
        [20_261_231_u32, 20_270_128, 20_270_225]
            .into_iter()
            .enumerate()
            .map(|(k, expiry)| {
                future_row(
                    40_000 + u64::try_from(k).expect("small"),
                    "BSE",
                    "FUTIDX",
                    "SENSEX",
                    expiry,
                )
            })
            .collect()
    }

    #[test]
    fn test_wave46_future_row_predicates_enforce_authorized_scope() {
        assert!(is_authorized_future_row(&future_row(
            1, "NSE", "FUTIDX", "NIFTY", LIVE
        )));
        assert!(is_nse_index_future_row(&future_row(
            1, "NSE", "FUTIDX", "NIFTY", LIVE
        )));
        assert!(is_authorized_future_row(&future_row(
            2, "NSE", "FUTSTK", "RELIANCE", LIVE
        )));
        assert!(!is_nse_index_future_row(&future_row(
            2, "NSE", "FUTSTK", "RELIANCE", LIVE
        )));
        assert!(!is_authorized_future_row(&future_row(
            3,
            "NSE",
            "FUTSTK",
            "011NSETEST",
            LIVE
        )));
        assert!(!is_authorized_future_row(&future_row(
            3,
            "NSE",
            "FUTSTK",
            "011nsetest",
            LIVE
        )));
        assert!(!is_nse_index_future_row(&future_row(
            3, "NSE", "FUTIDX", "NseTest", LIVE
        )));
        assert!(is_sensex_future_row(&future_row(
            4, "BSE", "FUTIDX", " SENSEX ", LIVE
        )));
        assert!(!is_nse_index_future_row(&future_row(
            4, "BSE", "FUTIDX", "SENSEX", LIVE
        )));
        assert!(is_authorized_future_row(&future_row(
            4, "BSE", "FUTIDX", "SENSEX", LIVE
        )));
        assert!(!is_sensex_future_row(&future_row(
            5, "BSE", "FUTIDX", "BANKEX", LIVE
        )));
        assert!(!is_authorized_future_row(&future_row(
            5, "BSE", "FUTIDX", "BANKEX", LIVE
        )));
        assert!(!is_authorized_future_row(&future_row(
            6, "BSE", "FUTSTK", "RELIANCE", LIVE
        )));
        assert!(!is_authorized_future_row(&future_row(
            7, "NSE", "OPTIDX", "NIFTY", LIVE
        )));
        // Zero security_id and blank underlyings must be rejected.
        assert!(!is_authorized_future_row(&future_row(
            0, "NSE", "FUTIDX", "NIFTY", LIVE
        )));
        assert!(!is_nse_index_future_row(&future_row(
            0, "NSE", "FUTIDX", "NIFTY", LIVE
        )));
        assert!(!is_sensex_future_row(&future_row(
            0, "BSE", "FUTIDX", "SENSEX", LIVE
        )));
        assert!(!is_authorized_future_row(&future_row(
            0, "BSE", "FUTIDX", "SENSEX", LIVE
        )));
        assert!(!is_authorized_future_row(&future_row(
            8, "NSE", "FUTIDX", "   ", LIVE
        )));
        assert!(!is_nse_index_future_row(&future_row(
            8, "NSE", "FUTIDX", "", LIVE
        )));
        assert!(!is_authorized_future_row(&future_row(
            9, "NSE", "FUTSTK", " \t ", LIVE
        )));
    }

    #[test]
    fn test_wave46_dropped_nse_futures_restored_without_reviving_expired() {
        let dir = TempDir::new("nse-fut");
        let mut yesterday = base_chains();
        yesterday.extend(nse_live_futures());
        yesterday.push(future_row(39_001, "NSE", "FUTIDX", "NIFTY", EXPIRED));
        yesterday.push(future_row(39_002, "NSE", "FUTSTK", "RELIANCE", EXPIRED));
        yesterday.push(future_row(39_003, "NSE", "FUTSTK", "011NSETEST", LIVE));
        dir.put(YESTERDAY, &yesterday);

        // Today keeps both full option chains intact (not a whole-file cut),
        // but drops 8 of 10 live NSE futures -> futures_cut triggers.
        let mut fresh = base_chains();
        fresh.extend(nse_live_futures().into_iter().take(2));

        let (rows, note) = complete_from_last_good(&dir.0, TODAY, fresh);
        let note = note.expect("dropped NSE futures must trigger last-good completion");
        assert_eq!(note.from_day, YESTERDAY);
        assert_eq!(note.added, 8);
        assert!(note.why.contains("live futures cut"), "{}", note.why);
        assert_eq!(live_future_count(&rows, day_key(TODAY)), 10);
        assert!(
            !rows.iter().any(|r| r.e < day_key(TODAY)),
            "expired futures must never be resurrected"
        );
        assert!(
            !rows.iter().any(|r| r.u.contains("NSETEST")),
            "unauthorized NSETEST futures must never be backfilled"
        );
    }

    #[test]
    fn test_wave46_dropped_bse_sensex_futures_restored_when_nse_chains_intact() {
        let dir = TempDir::new("sensex-fut");
        let mut yesterday = base_chains();
        yesterday.extend(nse_live_futures());
        yesterday.extend(sensex_live_futures());
        yesterday.push(future_row(49_001, "BSE", "FUTIDX", "SENSEX", EXPIRED));
        yesterday.push(future_row(49_002, "BSE", "FUTIDX", "BANKEX", LIVE));
        dir.put(YESTERDAY, &yesterday);

        // Today keeps ALL NSE option chains AND ALL 10 NSE futures intact
        // (10 * 2 >= 13 so overall `futures_cut` is false), but loses all 3
        // BSE SENSEX futures -> `sensex_futures_cut` must still trigger.
        let mut fresh = base_chains();
        fresh.extend(nse_live_futures());

        let (rows, note) = complete_from_last_good(&dir.0, TODAY, fresh);
        let note = note.expect("dropped BSE SENSEX futures must trigger completion");
        assert_eq!(note.from_day, YESTERDAY);
        assert_eq!(note.added, 3);
        assert!(
            note.why.contains("BSE SENSEX futures missing"),
            "{}",
            note.why
        );
        assert_eq!(live_sensex_future_count(&rows, day_key(TODAY)), 3);
        assert!(
            !rows.iter().any(|r| r.e < day_key(TODAY)),
            "expired SENSEX futures must never be resurrected"
        );
        assert!(
            !rows.iter().any(|r| r.u == "BANKEX"),
            "non-SENSEX BSE futures must never be backfilled"
        );
    }

    #[test]
    fn test_wave46_healthy_futures_produce_no_note() {
        let dir = TempDir::new("healthy-fut");
        let mut yesterday = base_chains();
        yesterday.extend(nse_live_futures());
        yesterday.extend(sensex_live_futures());
        dir.put(YESTERDAY, &yesterday);

        let (rows, note) = complete_from_last_good(&dir.0, TODAY, yesterday.clone());
        assert_eq!(note, None, "healthy futures must produce None note");
        assert_eq!(rows, yesterday);
    }

    #[test]
    fn test_wave46_last_good_skips_futures_less_d1_and_falls_back_to_d2() {
        const D_MINUS_2: &str = "2026-12-22";

        // Case A: D-1 lost ALL futures (options-only), D-2 has chains + NSE + SENSEX futures.
        let dir = TempDir::new("d1-no-futs");
        let mut full_d2 = base_chains();
        full_d2.extend(nse_live_futures());
        full_d2.extend(sensex_live_futures());
        dir.put(D_MINUS_2, &full_d2);
        dir.put(YESTERDAY, &base_chains());

        let (rows, note) = complete_from_last_good(&dir.0, TODAY, base_chains());
        let note = note.expect("consecutive-day futures outage must fall back to D-2");
        assert_eq!(note.from_day, D_MINUS_2);
        assert_eq!(note.added, 13);
        assert_eq!(live_future_count(&rows, day_key(TODAY)), 13);
        assert_eq!(live_sensex_future_count(&rows, day_key(TODAY)), 3);

        // Case B: D-1 has chains + NSE futures only (missing SENSEX); D-2 has SENSEX too.
        let dir_sensex = TempDir::new("d1-no-sensex");
        dir_sensex.put(D_MINUS_2, &full_d2);
        let mut d1_no_sensex = base_chains();
        d1_no_sensex.extend(nse_live_futures());
        dir_sensex.put(YESTERDAY, &d1_no_sensex);

        let (rows_b, note_b) = complete_from_last_good(&dir_sensex.0, TODAY, d1_no_sensex);
        let note_b = note_b.expect("D-1 missing SENSEX must fall back to D-2");
        assert_eq!(note_b.from_day, D_MINUS_2);
        assert_eq!(note_b.added, 3);
        assert_eq!(live_sensex_future_count(&rows_b, day_key(TODAY)), 3);

        // Case C: Pre-Wave-46 options-only files remain backward compatible (newest wins).
        let dir_compat = TempDir::new("d1-options-only-compat");
        dir_compat.put(D_MINUS_2, &base_chains());
        dir_compat.put(YESTERDAY, &base_chains());
        let (picked_day, _) =
            last_good(&dir_compat.0, TODAY, day_key(TODAY)).expect("last good options-only day");
        assert_eq!(picked_day, YESTERDAY);
    }

    #[test]
    fn test_wave46_partial_bse_sensex_drop_one_of_three_triggers_completion() {
        let dir = TempDir::new("sensex-partial-1-of-3");
        let mut yesterday = base_chains();
        yesterday.extend(nse_live_futures());
        yesterday.extend(sensex_live_futures());
        dir.put(YESTERDAY, &yesterday);

        // Today keeps both option chains, all 10 NSE futures, and only 1 of 3
        // BSE SENSEX futures -> is_cut(1, 3) must trigger completion.
        let mut fresh = base_chains();
        fresh.extend(nse_live_futures());
        fresh.extend(sensex_live_futures().into_iter().take(1));

        let (rows, note) = complete_from_last_good(&dir.0, TODAY, fresh);
        let note = note.expect("1/3 partial BSE SENSEX futures drop must trigger completion");
        assert_eq!(note.from_day, YESTERDAY);
        assert_eq!(note.added, 2);
        assert_eq!(live_sensex_future_count(&rows, day_key(TODAY)), 3);
        assert!(
            note.why.contains("1 vs 3 last good"),
            "reason must report actual fresh count (1), not hardcoded 0: {}",
            note.why
        );
    }

    #[test]
    fn test_wave46_dropped_nse_index_futures_not_masked_by_stock_futures() {
        let dir = TempDir::new("nse-futidx-masked");
        let expiries = [20_261_231_u32, 20_270_128, 20_270_225];
        let mut nse_idx_futs = Vec::new();
        let mut id = 30_000_u64;
        for underlying in ["NIFTY", "BANKNIFTY", "FINNIFTY", "MIDCPNIFTY", "NIFTYNXT50"] {
            for expiry in expiries {
                nse_idx_futs.push(future_row(id, "NSE", "FUTIDX", underlying, expiry));
                id += 1;
            }
        }
        let mut nse_stk_futs = Vec::new();
        id = 50_000;
        for stk in 0..200_u32 {
            let sym = format!("STK{stk:03}");
            for expiry in expiries {
                nse_stk_futs.push(future_row(id, "NSE", "FUTSTK", &sym, expiry));
                id += 1;
            }
        }
        assert_eq!(nse_idx_futs.len(), 15);
        assert_eq!(nse_stk_futs.len(), 600);

        let mut yesterday = base_chains();
        yesterday.extend(nse_idx_futs);
        yesterday.extend(nse_stk_futs.clone());
        yesterday.extend(sensex_live_futures());
        dir.put(YESTERDAY, &yesterday);

        // Today keeps all 600 FUTSTK and all 3 BSE SENSEX futures, but loses
        // all 15 NSE FUTIDX (603 * 2 >= 618 so overall `futures_cut` is false).
        let mut fresh = base_chains();
        fresh.extend(nse_stk_futs);
        fresh.extend(sensex_live_futures());

        let (rows, note) = complete_from_last_good(&dir.0, TODAY, fresh);
        let note = note.expect("100% NSE FUTIDX drop must not be masked by FUTSTK");
        assert_eq!(note.from_day, YESTERDAY);
        assert_eq!(note.added, 15);
        assert_eq!(live_nse_index_future_count(&rows, day_key(TODAY)), 15);
        assert_eq!(live_future_count(&rows, day_key(TODAY)), 618);
        assert!(
            note.why
                .contains("NSE index futures cut (0 vs 15 last good)"),
            "{}",
            note.why
        );
        assert!(
            !note.why.contains("live futures cut"),
            "overall futures_cut should remain false when 600 FUTSTK mask 15 FUTIDX: {}",
            note.why
        );
    }

    #[test]
    fn test_wave46_corrupt_zero_id_blank_underlying_and_nsetest_do_not_inflate_or_backfill() {
        let dir = TempDir::new("corrupt-fut-rows");
        let mut yesterday = base_chains();
        yesterday.extend(nse_live_futures());
        yesterday.extend(sensex_live_futures());
        // Corrupt live futures in yesterday's file must not inflate counts or get backfilled.
        yesterday.push(future_row(0, "NSE", "FUTIDX", "NIFTY", LIVE));
        yesterday.push(future_row(0, "BSE", "FUTIDX", "SENSEX", LIVE));
        yesterday.push(future_row(39_101, "NSE", "FUTIDX", "   ", LIVE));
        yesterday.push(future_row(39_102, "NSE", "FUTSTK", "", LIVE));
        yesterday.push(future_row(39_103, "NSE", "FUTSTK", "011nsetest", LIVE));
        yesterday.push(future_row(39_104, "NSE", "FUTIDX", "NseTest", LIVE));
        dir.put(YESTERDAY, &yesterday);

        // Today keeps 1 valid NSE FUTIDX + 1 valid SENSEX FUTIDX (padded with
        // whitespace under a new id to verify `terms` trims `r.u`) plus 12
        // corrupt future rows that must NOT inflate live counts.
        let mut fresh = base_chains();
        fresh.extend(nse_live_futures().into_iter().take(1));
        fresh.push(future_row(49_999, "BSE", "FUTIDX", " SENSEX ", 20_261_231));
        for k in 0..6_u64 {
            fresh.push(future_row(0, "NSE", "FUTSTK", &format!("ZERO{k}"), LIVE));
        }
        for k in 0..4_u64 {
            fresh.push(future_row(60_000 + k, "NSE", "FUTSTK", "   ", LIVE));
        }
        fresh.push(future_row(60_100, "NSE", "FUTSTK", "011nsetest", LIVE));
        fresh.push(future_row(60_101, "NSE", "FUTIDX", "NseTest", LIVE));

        let today = day_key(TODAY);
        assert_eq!(live_future_count(&fresh, today), 2);
        assert_eq!(live_nse_index_future_count(&fresh, today), 1);
        assert_eq!(live_sensex_future_count(&fresh, today), 1);

        let (rows, note) = complete_from_last_good(&dir.0, TODAY, fresh);
        let note = note.expect("corrupt rows must not mask missing valid futures");
        assert_eq!(note.from_day, YESTERDAY);
        assert_eq!(
            note.added, 11,
            "1 NSE FUTIDX + 8 NSE FUTSTK + 2 missing SENSEX expiries (trimmed SENSEX deduped)"
        );
        assert_eq!(live_future_count(&rows, today), 13);
        assert_eq!(live_nse_index_future_count(&rows, today), 2);
        assert_eq!(live_sensex_future_count(&rows, today), 3);
        assert_eq!(
            rows.iter().filter(|r| r.i == 0).count(),
            6,
            "zero-id rows from yesterday must never be backfilled"
        );
        assert!(
            !rows.iter().any(|r| matches!(r.i, 39_101..=39_104)),
            "blank-underlying and lowercase NSETEST rows from yesterday must never be backfilled"
        );
    }

    #[test]
    fn test_wave46_normal_t1_expiry_rollover_does_not_trigger_false_completion() {
        const EXP_DAY: &str = "2026-12-31";
        const T_PLUS_1: &str = "2027-01-01";
        const EXP_OLD: u32 = 20_261_231;
        const EXP_MID: u32 = 20_270_128;
        const EXP_FAR: u32 = 20_270_225;
        const EXP_NEW_FAR: u32 = 20_270_325;

        let build_day = |expiries: &[u32]| -> Vec<ContractRow> {
            let mut rows = [
                option_chain("NIFTY", 1_000, 40, EXP_MID),
                option_chain("BANKNIFTY", 2_000, 40, EXP_MID),
            ]
            .concat();
            let mut id = 30_000_u64;
            for underlying in ["NIFTY", "BANKNIFTY", "FINNIFTY", "MIDCPNIFTY", "NIFTYNXT50"] {
                for &expiry in expiries {
                    rows.push(future_row(id, "NSE", "FUTIDX", underlying, expiry));
                    id += 1;
                }
            }
            for stk in 0..10_u32 {
                let sym = format!("STK{stk:02}");
                for &expiry in expiries {
                    rows.push(future_row(id, "NSE", "FUTSTK", &sym, expiry));
                    id += 1;
                }
            }
            for &expiry in expiries {
                rows.push(future_row(id, "BSE", "FUTIDX", "SENSEX", expiry));
                id += 1;
            }
            rows
        };

        let dir = TempDir::new("t1-rollover");
        dir.put(EXP_DAY, &build_day(&[EXP_OLD, EXP_MID, EXP_FAR]));

        // Case 1: T+1 morning after expired contracts roll off, before the new
        // far month is listed (2 surviving expiries vs 2 live expiries in EXP_DAY).
        let surviving_only = build_day(&[EXP_MID, EXP_FAR]);
        let (rows_1, note_1) = complete_from_last_good(&dir.0, T_PLUS_1, surviving_only.clone());
        assert_eq!(
            note_1, None,
            "normal T+1 expiry rollover (2 surviving expiries) must not trigger false completion"
        );
        assert_eq!(rows_1, surviving_only);

        // Case 2: T+1 morning with newly listed far-month expiry (3 live vs 2 live in EXP_DAY).
        let rolled = build_day(&[EXP_MID, EXP_FAR, EXP_NEW_FAR]);
        let (rows_2, note_2) = complete_from_last_good(&dir.0, T_PLUS_1, rolled.clone());
        assert_eq!(
            note_2, None,
            "normal T+1 rollover with newly listed far expiry must not trigger false completion"
        );
        assert_eq!(rows_2, rolled);
    }

    fn mcx_optfut_row(
        id: u64,
        underlying: &str,
        expiry: u32,
        strike: i64,
        leg: &str,
    ) -> ContractRow {
        ContractRow {
            i: id,
            x: CSV_EXCHANGE_MCX.to_owned(),
            c: CSV_INSTRUMENT_OPTFUT.to_owned(),
            e: expiry,
            s: strike,
            l: leg.to_owned(),
            u: underlying.to_owned(),
            z: 100,
        }
    }

    #[test]
    fn test_mcx_futcom_and_optfut_drop_triggers_backfill_with_composite_isolation() {
        const YESTERDAY: &str = "2026-05-14";
        const TODAY: &str = "2026-05-15";
        const EXP_FUT: u32 = 20_260_605;
        const EXP_OPT: u32 = 20_260_527;

        let base_nse_bse = || -> Vec<ContractRow> {
            let mut rows = [
                option_chain("NIFTY", 1_000, 40, 20_260_528),
                option_chain("BANKNIFTY", 2_000, 40, 20_260_528),
            ]
            .concat();
            // Deliberately reuse id 50_000 on NSE to test composite (id, exchange) isolation with MCX id 50_000.
            rows.push(future_row(50_000, "NSE", "FUTIDX", "NIFTY", 20_260_528));
            rows.push(future_row(50_001, "NSE", "FUTSTK", "RELIANCE", 20_260_528));
            rows.push(future_row(50_002, "BSE", "FUTIDX", "SENSEX", 20_260_528));
            rows
        };

        let mcx_futs: Vec<ContractRow> = [
            "GOLD",
            "GOLDM",
            "SILVER",
            "SILVERM",
            "CRUDEOIL",
            "CRUDEOILM",
            "NATURALGAS",
            "NATGASMINI",
            "COPPER",
            "ZINC",
        ]
        .into_iter()
        .enumerate()
        .map(|(idx, u)| {
            future_row(
                50_000 + u64::try_from(idx).unwrap_or(0),
                CSV_EXCHANGE_MCX,
                CSV_INSTRUMENT_FUTCOM,
                u,
                EXP_FUT,
            )
        })
        .collect();
        let mcx_opts: Vec<ContractRow> = (0..10_u64)
            .flat_map(|step| {
                let strike = 7_500_000 + i64::try_from(step).unwrap_or(0) * 10_000;
                [
                    mcx_optfut_row(60_000 + step * 2, "GOLD", EXP_OPT, strike, "CE"),
                    mcx_optfut_row(60_000 + step * 2 + 1, "GOLD", EXP_OPT, strike, "PE"),
                ]
            })
            .collect();

        let mut full_yesterday = base_nse_bse();
        full_yesterday.extend(mcx_futs.clone());
        full_yesterday.extend(mcx_opts.clone());
        // Unauthorized MCX commodity and expired MCX rows must never trigger backfill.
        full_yesterday.push(future_row(
            70_000,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            "CARDAMOM",
            EXP_FUT,
        ));
        full_yesterday.push(future_row(
            70_001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            "GOLD",
            20_260_501,
        ));

        let dir = TempDir::new("mcx-drop");
        dir.put(YESTERDAY, &full_yesterday);

        // Case A: MCX futures cut (only 2 of 10 present today), NSE/BSE & MCX options intact.
        let mut fut_cut_today = base_nse_bse();
        fut_cut_today.extend(mcx_futs[8..10].iter().cloned());
        fut_cut_today.extend(mcx_opts.clone());
        let (completed_fut, note_fut) = complete_from_last_good(&dir.0, TODAY, fut_cut_today);
        let note_fut = note_fut.expect("MCX futures drop must trigger backfill");
        assert!(
            note_fut
                .why
                .contains("MCX commodity futures missing or cut"),
            "unexpected why: {}",
            note_fut.why
        );
        assert_eq!(note_fut.added, 8);
        assert_eq!(live_mcx_future_count(&completed_fut, 20_260_515), 10);
        // MCX GOLD (id 50_000) was backfilled despite NSE NIFTY (id 50_000) existing today.
        assert!(
            completed_fut
                .iter()
                .any(|r| r.i == 50_000 && r.x == CSV_EXCHANGE_MCX && r.c == CSV_INSTRUMENT_FUTCOM)
        );
        // Unauthorized CARDAMOM was NOT backfilled.
        assert!(!completed_fut.iter().any(|r| r.u == "CARDAMOM"));

        // Case B: MCX options cut (only 4 of 20 present today), NSE/BSE & MCX futures intact.
        let mut opt_cut_today = base_nse_bse();
        opt_cut_today.extend(mcx_futs.clone());
        opt_cut_today.extend(mcx_opts[0..4].iter().cloned());
        let (completed_opt, note_opt) = complete_from_last_good(&dir.0, TODAY, opt_cut_today);
        let note_opt = note_opt.expect("MCX options drop must trigger backfill");
        assert!(
            note_opt
                .why
                .contains("MCX commodity options missing or cut"),
            "unexpected why: {}",
            note_opt.why
        );
        assert_eq!(note_opt.added, 16);
        assert_eq!(live_mcx_option_count(&completed_opt, 20_260_515), 20);
    }

    #[test]
    fn test_last_good_prefers_earlier_day_with_mcx_over_mcx_less_newer_day() {
        const TWO_DAYS_AGO: &str = "2026-05-13";
        const YESTERDAY: &str = "2026-05-14";
        const TODAY: &str = "2026-05-15";

        let mut base = [
            option_chain("NIFTY", 1_000, 10, 20_260_528),
            option_chain("BANKNIFTY", 2_000, 10, 20_260_528),
        ]
        .concat();
        base.push(future_row(3_000, "NSE", "FUTIDX", "NIFTY", 20_260_528));
        base.push(future_row(3_001, "BSE", "FUTIDX", "SENSEX", 20_260_528));

        let mut with_mcx = base.clone();
        with_mcx.push(future_row(
            4_000,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            "GOLD",
            20_260_605,
        ));
        with_mcx.push(mcx_optfut_row(4_001, "GOLD", 20_260_527, 7_500_000, "CE"));

        let dir = TempDir::new("mcx-preference");
        dir.put(TWO_DAYS_AGO, &with_mcx);
        dir.put(YESTERDAY, &base);

        let (chosen_day, _) = last_good(&dir.0, TODAY, 20_260_515).expect("last_good found");
        assert_eq!(
            chosen_day, TWO_DAYS_AGO,
            "day with MCX FUTCOM+OPTFUT must be preferred over newer MCX-less day"
        );
    }

    #[test]
    fn test_wave52_bse_sensex_options_drop_triggers_backfill_without_unauthorized_bse() {
        const TWO_DAYS_AGO: &str = "2026-12-22";
        let bse_opt =
            |id: u64, class: &str, underlying: &str, expiry: u32, strike: i64, leg: &str| {
                ContractRow {
                    i: id,
                    x: "BSE".to_owned(),
                    c: class.to_owned(),
                    e: expiry,
                    s: strike,
                    l: leg.to_owned(),
                    u: underlying.to_owned(),
                    z: 20,
                }
            };

        // 1. Predicate positive & negative matrix.
        assert!(is_sensex_option_row(&bse_opt(
            80_001, "OPTIDX", "SENSEX", LIVE, 8_000_000, "CE"
        )));
        assert!(is_sensex_option_row(&bse_opt(
            80_002, "OPTIDX", " SENSEX ", LIVE, 8_000_000, "PE"
        )));
        for refused in [
            bse_opt(80_003, "OPTIDX", "BANKEX", LIVE, 5_500_000, "CE"),
            bse_opt(80_004, "OPTIDX", "SENSEX50", LIVE, 2_500_000, "CE"),
            bse_opt(80_005, "OPTSTK", "SENSEX", LIVE, 8_000_000, "CE"),
            bse_opt(80_006, "OPTSTK", "RELIANCE", LIVE, 130_000, "CE"),
            bse_opt(0, "OPTIDX", "SENSEX", LIVE, 8_000_000, "CE"),
            bse_opt(80_007, "OPTIDX", "SENSEX", LIVE, 0, "CE"),
            bse_opt(80_008, "OPTIDX", "SENSEX", LIVE, 8_000_000, ""),
            bse_opt(80_009, "OPTIDX", "SENSEX\n", LIVE, 8_000_000, "CE"),
            ContractRow {
                i: 80_010,
                x: "NSE".to_owned(),
                c: "OPTIDX".to_owned(),
                e: LIVE,
                s: 8_000_000,
                l: "CE".to_owned(),
                u: "SENSEX".to_owned(),
                z: 20,
            },
        ] {
            assert!(
                !is_sensex_option_row(&refused),
                "row must be refused by is_sensex_option_row: {refused:?}"
            );
        }

        // 2. Truncated or missing BSE SENSEX OPTIDX chain triggers backfill even
        //    when NSE chains + NSE/BSE futures are intact; composite (id, exch)
        //    isolation ensures NSE id 1_000 never blocks BSE SENSEX id 1_000.
        let sensex_opts: Vec<ContractRow> = (0..5_u64)
            .flat_map(|step| {
                let strike = 8_000_000 + i64::try_from(step).unwrap_or(0) * 10_000;
                [
                    bse_opt(1_000 + step * 2, "OPTIDX", "SENSEX", LIVE, strike, "CE"),
                    bse_opt(1_000 + step * 2 + 1, "OPTIDX", "SENSEX", LIVE, strike, "PE"),
                ]
            })
            .collect();

        let mut yesterday = base_chains();
        yesterday.extend(nse_live_futures());
        yesterday.extend(sensex_live_futures());
        yesterday.extend(sensex_opts.clone());
        // Expired SENSEX option + unauthorized BSE BANKEX/SENSEX50/OPTSTK must never backfill.
        yesterday.push(bse_opt(
            89_001, "OPTIDX", "SENSEX", EXPIRED, 8_000_000, "CE",
        ));
        yesterday.push(bse_opt(89_002, "OPTIDX", "BANKEX", LIVE, 5_500_000, "CE"));
        yesterday.push(bse_opt(89_003, "OPTIDX", "SENSEX50", LIVE, 2_500_000, "CE"));
        yesterday.push(bse_opt(89_004, "OPTSTK", "RELIANCE", LIVE, 130_000, "CE"));

        let dir = TempDir::new("sensex-opt-drop");
        dir.put(YESTERDAY, &yesterday);

        // Today keeps only 2 of 10 live BSE SENSEX options -> sensex_options_cut triggers.
        let mut fresh = base_chains();
        fresh.extend(nse_live_futures());
        fresh.extend(sensex_live_futures());
        fresh.extend(sensex_opts[8..10].iter().cloned());

        let (rows, note) = complete_from_last_good(&dir.0, TODAY, fresh);
        let note = note.expect("cut BSE SENSEX options must trigger backfill");
        assert_eq!(note.from_day, YESTERDAY);
        assert_eq!(note.added, 8);
        assert!(
            note.why
                .contains("BSE SENSEX options missing or cut (2 vs 10 last good)"),
            "{}",
            note.why
        );
        assert_eq!(live_sensex_option_count(&rows, day_key(TODAY)), 10);
        assert!(
            rows.iter()
                .any(|r| r.i == 1_000 && r.x == "BSE" && r.c == "OPTIDX" && r.u == "SENSEX"),
            "BSE SENSEX id 1_000 must backfill despite NSE NIFTY id 1_000"
        );
        assert!(!rows.iter().any(|r| r.e < day_key(TODAY)));
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r.u.as_str(), "BANKEX" | "SENSEX50"))
        );
        assert!(!rows.iter().any(|r| r.x == "BSE" && r.c == "OPTSTK"));

        // 3. `last_good` prefers earlier day with SENSEX options over newer day missing them.
        let dir_pref = TempDir::new("sensex-opt-pref");
        dir_pref.put(TWO_DAYS_AGO, &yesterday);
        let mut d1_no_sensex_opt = base_chains();
        d1_no_sensex_opt.extend(nse_live_futures());
        d1_no_sensex_opt.extend(sensex_live_futures());
        dir_pref.put(YESTERDAY, &d1_no_sensex_opt);
        let (picked, _) = last_good(&dir_pref.0, TODAY, day_key(TODAY)).expect("last_good");
        assert_eq!(picked, TWO_DAYS_AGO);

        // 4. Tier 9 (`MAX_TIER`, full Wave 52 day with MCX FUTCOM+OPTFUT + SENSEX opts)
        //    beats newer Tier 8 (Wave 47 day without SENSEX opts), and returns early
        //    when present on YESTERDAY.
        let mcx_fut = future_row(
            91_001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            "GOLD",
            LIVE,
        );
        let mcx_opt = mcx_optfut_row(91_002, "GOLD", LIVE, 7_500_000, "CE");
        let mut tier9_day = yesterday.clone();
        tier9_day.push(mcx_fut.clone());
        tier9_day.push(mcx_opt.clone());
        let mut tier8_day = d1_no_sensex_opt.clone();
        tier8_day.push(mcx_fut.clone());
        tier8_day.push(mcx_opt);

        let dir_t9_d2 = TempDir::new("sensex-opt-tier9-d2");
        dir_t9_d2.put(TWO_DAYS_AGO, &tier9_day);
        dir_t9_d2.put(YESTERDAY, &tier8_day);
        let (picked_t9_d2, _) = last_good(&dir_t9_d2.0, TODAY, day_key(TODAY)).expect("tier 9");
        assert_eq!(picked_t9_d2, TWO_DAYS_AGO);

        let dir_t9_d1 = TempDir::new("sensex-opt-tier9-d1");
        dir_t9_d1.put(TWO_DAYS_AGO, &tier8_day);
        dir_t9_d1.put(YESTERDAY, &tier9_day);
        let (picked_t9_d1, _) = last_good(&dir_t9_d1.0, TODAY, day_key(TODAY)).expect("tier 9");
        assert_eq!(picked_t9_d1, YESTERDAY);

        // 5. Tier 7 (chains + NSE/SENSEX futs + SENSEX opts + MCX futs, no MCX opts)
        //    beats newer Tier 6 (same minus SENSEX opts).
        let mut tier7_day = yesterday;
        tier7_day.push(mcx_fut.clone());
        let mut tier6_day = d1_no_sensex_opt;
        tier6_day.push(mcx_fut);
        let dir_t7 = TempDir::new("sensex-opt-tier7");
        dir_t7.put(TWO_DAYS_AGO, &tier7_day);
        dir_t7.put(YESTERDAY, &tier6_day);
        let (picked_t7, _) = last_good(&dir_t7.0, TODAY, day_key(TODAY)).expect("tier 7");
        assert_eq!(picked_t7, TWO_DAYS_AGO);
    }
}
