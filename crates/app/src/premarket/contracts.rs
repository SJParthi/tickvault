//! The day's contract file, for the morning check: is it today's, what changed
//! since the last session, and the freeze limits.
//!
//! Everything is read from what other jobs already made: the table of
//! `contract_facts`, the overnight job's record, the notes on Dhan's list, the
//! freeze loader's files. O(contracts) a look.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;

use chrono::NaiveDate;
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::overnight_changes::{
    Change, MAX_OVERNIGHT_RECORD_BYTES, NameChange, OvernightRecord, OvernightState,
    overnight_record_file_name, parse_overnight_record,
};
use tickvault_common::premarket::{LineState, MorningLine};

use super::master_notes::{Notes, notes_of, steps_line};
use super::{Morning, SECS_PER_DAY, clock, line, shown};
use crate::contract_facts::{ContractFactsDay, contract_facts_on};
use crate::dhan_contract_universe::contract_artifact_path;
use crate::freeze_limits::{FreezeMorning, freeze_morning};

/// How far back an older contract file is looked for.
const LOOK_BACK_DAYS: usize = 10;
/// Changed names shown.
const NAMES_SHOWN: usize = 40;
/// Reading the freeze limits goes over the whole contract file again, so an
/// answer is kept this long.
const FREEZE_KEPT_SECS: i64 = 600;

const FILE: &str = "Contract file";
const CHANGED: &str = "Changed since the last session";
const FREEZE: &str = "Freeze limits";

/// The four lines.
#[must_use]
pub fn lines(morning: &Morning) -> Vec<MorningLine> {
    let day = morning.day;
    let facts = contract_facts_on(day);
    let folder = Path::new(crate::dhan_universe::MAPPING_DIR);
    let notes = notes_of(folder, day);
    let changed = changed_line(read_record(folder, day).as_ref());
    vec![
        file_line(day, facts.as_deref(), &file_on_disk(day), notes.as_ref()),
        only_if_todays(changed, notes.as_ref()),
        steps_line(notes.as_ref()),
        freeze_line(freeze_now(morning), morning.config.freeze_limits.enabled),
    ]
}

/// "Nothing changed" means nothing when Dhan's list may be an older one: two
/// copies of one list never differ. A change that was found stays.
fn only_if_todays(mut changed: MorningLine, notes: Option<&Notes>) -> MorningLine {
    if changed.state == LineState::Good && notes.is_none_or(|n| n.today.not_todays.is_some()) {
        changed.state = LineState::NotKnown;
        changed.details.push(
            "Dhan's list is not known to be today's, so a change of today may be missing."
                .to_owned(),
        );
    }
    changed
}

/// [`freeze_morning`], or its answer of the last [`FREEZE_KEPT_SECS`]. A
/// failure is never kept.
fn freeze_now(morning: &Morning) -> Result<FreezeMorning, String> {
    static KEPT: Mutex<Option<(NaiveDate, i64, FreezeMorning)>> = Mutex::new(None);
    let cfg = &morning.config.freeze_limits;
    if !Path::new(&cfg.freeze_files_dir).is_dir() {
        return Err("No such list has been put on the server.".to_owned());
    }
    kept_or_read(&KEPT, morning.day, morning.now_ist_secs, || {
        freeze_morning(cfg, morning.day)
    })
}

fn kept_or_read(
    kept: &Mutex<Option<(NaiveDate, i64, FreezeMorning)>>,
    day: NaiveDate,
    now: i64,
    read: impl FnOnce() -> Result<FreezeMorning, String>,
) -> Result<FreezeMorning, String> {
    {
        let guard = kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((of, at, answer)) = &*guard
            && *of == day
            && (0..FREEZE_KEPT_SECS).contains(&(now - at))
        {
            return Ok(answer.clone());
        }
    }
    let answer = read()?;
    let displaced = {
        let mut guard = kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard
            .as_ref()
            .is_none_or(|(of, at, _)| (*of, *at) <= (day, now))
        {
            guard.replace((day, now, answer.clone()))
        } else {
            None
        }
    };
    drop(displaced);
    Ok(answer)
}

/// What the disk holds.
struct FileOnDisk {
    /// When today's file was written, IST epoch seconds.
    written_ist_secs: Option<i64>,
    /// The day of the newest earlier file, looked for only without today's.
    newest_earlier: Option<NaiveDate>,
}

fn written_ist_secs(day: NaiveDate) -> Option<i64> {
    let at = std::fs::metadata(contract_artifact_path(&day.to_string()))
        .and_then(|m| m.modified())
        .ok()?;
    let utc = at.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    Some(i64::try_from(utc).ok()? + IST_UTC_OFFSET_SECONDS_I64)
}

fn file_on_disk(day: NaiveDate) -> FileOnDisk {
    let written = written_ist_secs(day);
    FileOnDisk {
        newest_earlier: match written {
            Some(_) => None,
            None => std::iter::successors(day.pred_opt(), |d| d.pred_opt())
                .take(LOOK_BACK_DAYS)
                .find(|d| written_ist_secs(*d).is_some()),
        },
        written_ist_secs: written,
    }
}

fn file_line(
    day: NaiveDate,
    facts: Option<&ContractFactsDay>,
    disk: &FileOnDisk,
    notes: Option<&Notes>,
) -> MorningLine {
    let Some(written) = disk.written_ist_secs else {
        let text = match disk.newest_earlier {
            Some(old) => format!(
                "Today's file is not here. The newest one is from {}, {} days old.",
                shown(old),
                (day - old).num_days()
            ),
            None => "Today's file is not here, and there is no recent one.".to_owned(),
        };
        return line(FILE, LineState::NeedsLook, text);
    };
    let Some(facts) = facts else {
        return line(
            FILE,
            LineState::NotKnown,
            "Today's file is here but has not been read yet.",
        );
    };
    let written_on =
        tickvault_storage::ltt_correction::ist_day_date(written.div_euclid(SECS_PER_DAY));
    let mut out = if facts.contracts() == 0 {
        line(
            FILE,
            LineState::NeedsLook,
            "Today's file names no contract.",
        )
    } else if written_on != Some(day) {
        line(
            FILE,
            LineState::NeedsLook,
            "The file carries today's name but was written on another day.",
        )
    } else {
        let what = format!(
            "written at {}. {} contracts.",
            clock(written),
            facts.contracts()
        );
        // Dhan's address always serves its newest list, so on a late morning
        // yesterday's comes under today's name.
        match notes.map(|n| n.today.not_todays.as_deref()) {
            Some(None) => line(FILE, LineState::Good, format!("Today's, {what}")),
            Some(Some(why)) => line(
                FILE,
                LineState::NotKnown,
                format!("Dhan's list may be an older one ({why}); {what}"),
            ),
            None => line(
                FILE,
                LineState::NotKnown,
                format!("Which day Dhan's list is of was not noted; {what}"),
            ),
        }
    };
    for (n, what) in [
        (
            facts.ambiguous_ids(),
            "ids name two different contracts; nothing is answered for them",
        ),
        (facts.unusable, "rows name no usable contract"),
    ] {
        if n > 0 {
            out.details.push(format!("{n} {what}."));
        }
    }
    out
}

fn read_record(folder: &Path, day: NaiveDate) -> Option<OvernightRecord> {
    use std::io::Read;
    let date = day.to_string();
    let file = std::fs::File::open(folder.join(overnight_record_file_name(&date))).ok()?;
    let mut bytes = Vec::new();
    // A longer file is cut here and then does not parse.
    file.take(MAX_OVERNIGHT_RECORD_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    parse_overnight_record(&bytes, &date)
}

/// `lot 1250 to 700`, or the kind's own name in words.
fn change_words(c: &Change) -> String {
    match (c.old_lot, c.new_lot) {
        (Some(old), Some(new)) if old != new => format!("lot {old} to {new}"),
        _ => serde_json::to_value(c.kind)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.replace('_', " ")))
            .unwrap_or_default(),
    }
}

fn name_words(n: &NameChange) -> String {
    let what: BTreeSet<String> = n.changes.iter().map(change_words).collect();
    format!(
        "{}: {}{}",
        n.symbol,
        what.into_iter().collect::<Vec<_>>().join(", "),
        if n.cleared { " (looked at)" } else { "" }
    )
}

fn changed_line(record: Option<&OvernightRecord>) -> MorningLine {
    let Some(r) = record else {
        return line(
            CHANGED,
            LineState::NotKnown,
            "Today has not been compared with the last session.",
        );
    };
    let with = r
        .compared_with
        .as_deref()
        .and_then(|d| d.parse().ok())
        .map_or_else(|| "an earlier day".to_owned(), shown);
    match r.state {
        OvernightState::Waiting => line(
            CHANGED,
            LineState::NotKnown,
            "Waiting for today's contract file.",
        ),
        OvernightState::NotCompared => line(
            CHANGED,
            LineState::NotKnown,
            format!("The two days could not be compared: {}", r.detail),
        ),
        OvernightState::Clean => line(
            CHANGED,
            LineState::Good,
            format!(
                "Lots, strikes and expiries of {} names are as on {with}.",
                r.names_compared
            ),
        ),
        OvernightState::Changed => {
            let open = r.names.iter().filter(|n| !n.cleared).count();
            let state = if open == 0 {
                LineState::Good
            } else {
                LineState::NeedsLook
            };
            let mut out = line(
                CHANGED,
                state,
                format!(
                    "{} names are not as on {with}; {open} not looked at yet.{}",
                    r.names.len(),
                    if r.market_wide {
                        " That is so many that the file itself may be wrong."
                    } else {
                        ""
                    }
                ),
            );
            out.details = r.names.iter().take(NAMES_SHOWN).map(name_words).collect();
            if r.names.len() > NAMES_SHOWN {
                out.details
                    .push(format!("and {} more", r.names.len() - NAMES_SHOWN));
            }
            out
        }
    }
}

fn freeze_line(answer: Result<FreezeMorning, String>, used: bool) -> MorningLine {
    let mut out = match answer {
        Err(why) => {
            let mut out = line(
                FREEZE,
                LineState::NotKnown,
                "We have no usable list of the largest order the exchange takes.",
            );
            out.details.push(why);
            out
        }
        Ok(f) => {
            let whole = !f.stale
                && f.names_without == 0
                && f.problems.is_empty()
                && f.with_limit == f.contracts;
            let mut out = line(
                FREEZE,
                if whole {
                    LineState::Good
                } else {
                    LineState::NeedsLook
                },
                format!(
                    "{} of {} contracts have a limit. The newest is from {}{}.",
                    f.with_limit,
                    f.contracts,
                    shown(f.newest_limit),
                    if f.stale { ", too old" } else { "" }
                ),
            );
            if f.names_without > 0 {
                out.details
                    .push(format!("{} names have no limit.", f.names_without));
            }
            out.details.extend(f.problems);
            out
        }
    };
    if !used {
        out.details
            .push("Practice orders do not use these limits; that switch is off.".to_owned());
    }
    out
}

#[cfg(test)]
#[path = "contracts_tests.rs"]
mod tests;
