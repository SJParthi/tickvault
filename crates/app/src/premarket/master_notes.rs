//! Two things the daily contract file leaves out, noted while Dhan's whole
//! list is still in memory: the smallest price step of every option name we
//! may listen to, and whether that list was known to be the day's own.
//!
//! One small file, today beside the day before it, written whole or not at
//! all. Nothing new is downloaded. O(rows) once a day; a read is one small
//! file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Context as _;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use tickvault_common::market_hours::{installed_calendar_session_day, now_ist_secs_of_day};
use tickvault_common::premarket::{LineState, MorningLine};
use tickvault_core::instrument::master_csv::split_csv_line;
use tracing::{info, warn};

use super::{line, shown, some_names};
use crate::dhan_universe::MAPPING_DIR;

const TITLE: &str = "Price steps";
const NOTES_FILE: &str = "master-notes.json";
/// 15:30 IST: after it the notes of the morning are kept.
const KEPT_FROM_SECS_OF_DAY: u32 = 15 * 3_600 + 30 * 60;
/// Decimals kept of a price step.
const STEP_DECIMALS: usize = 4;

/// `NSE OPTSTK SAIL` to every step its contracts have, each as Dhan writes it
/// times 10,000.
type Steps = BTreeMap<String, BTreeSet<u64>>;

/// What was noted from one day's list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DayNotes {
    /// IST date, `YYYY-MM-DD`.
    date: String,
    /// Why the list is not known to be this day's own.
    pub(super) not_todays: Option<String>,
    steps: Steps,
    /// Contracts whose step could not be read.
    unreadable: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Notes {
    pub(super) today: DayNotes,
    before: Option<DayNotes>,
}

/// `5.0000` is 50,000. `None` for anything but a plain number above zero with
/// at most [`STEP_DECIMALS`] decimals that count.
fn step_of(field: &str) -> Option<u64> {
    let (whole, part) = field.trim().split_once('.').unwrap_or((field.trim(), ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let part = part.trim_end_matches('0');
    if whole.is_empty() || whole.len() > 9 || !digits(whole) || !digits(part) {
        return None;
    }
    if part.len() > STEP_DECIMALS {
        return None;
    }
    format!("{whole}{part:0<STEP_DECIMALS$}")
        .parse()
        .ok()
        .filter(|step| *step > 0)
}

/// A step as Dhan writes it, without the empty decimals.
fn step_words(step: u64) -> String {
    let text = format!("{}.{:04}", step / 10_000, step % 10_000);
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Reads the steps out of the master's text: NSE options, and BSE index
/// options.
///
/// # Errors
/// A needed column is missing, or no option has a readable step.
fn notes_from_master(
    csv: &str,
    date: &str,
    not_todays: Option<String>,
) -> Result<DayNotes, String> {
    let csv = csv.strip_prefix('\u{feff}').unwrap_or(csv);
    let mut lines = csv.lines();
    let mut fields: Vec<String> = Vec::new();
    split_csv_line(lines.next().unwrap_or(""), &mut fields);
    let header: Vec<String> = fields.iter().map(|f| f.trim().to_uppercase()).collect();
    let col = |name: &str| {
        header
            .iter()
            .position(|h| h == name)
            .ok_or_else(|| format!("no column {name}"))
    };
    let (exchange, kind) = (col("EXCH_ID")?, col("INSTRUMENT")?);
    let (name, step) = (col("UNDERLYING_SYMBOL")?, col("TICK_SIZE")?);
    let mut out = DayNotes {
        date: date.to_owned(),
        not_todays,
        ..DayNotes::default()
    };
    for row in lines {
        // Only option lines are split: most of the file is something else.
        if !row.contains("OPT") {
            continue;
        }
        split_csv_line(row.trim_end_matches('\r'), &mut fields);
        let at = |i: usize| fields.get(i).map_or("", |f| f.trim());
        if !matches!(
            (at(exchange), at(kind)),
            ("NSE", "OPTIDX" | "OPTSTK") | ("BSE", "OPTIDX")
        ) || at(name).is_empty()
        {
            continue;
        }
        match step_of(at(step)) {
            Some(s) => {
                out.steps
                    .entry(format!("{} {} {}", at(exchange), at(kind), at(name)))
                    .or_default()
                    .insert(s);
            }
            None => out.unreadable += 1,
        }
    }
    if out.steps.is_empty() {
        return Err("no option has a readable price step".to_owned());
    }
    Ok(out)
}

fn read_file(dir: &Path) -> Option<Notes> {
    serde_json::from_slice(&std::fs::read(dir.join(NOTES_FILE)).ok()?).ok()
}

/// Puts `today` in the file. A second list of the same day keeps the day
/// before it.
fn write_notes(dir: &Path, today: DayNotes) -> anyhow::Result<()> {
    let before = read_file(dir).and_then(|old| {
        if old.today.date == today.date {
            old.before
        } else {
            Some(old.today)
        }
    });
    std::fs::create_dir_all(dir)?;
    let path = dir.join(NOTES_FILE);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&Notes { today, before })?)?;
    std::fs::rename(&tmp, &path).context("rename")
}

/// Called with the master's text right after its download. A failure costs two
/// answers of the morning check, never the download.
pub fn save_master_notes(date: &str, master_csv: &str, not_todays: Option<String>) {
    let dir = Path::new(MAPPING_DIR);
    let session = date
        .parse()
        .ok()
        .and_then(installed_calendar_session_day)
        .is_none_or(|d| d.trading || d.muhurat_end_secs.is_some());
    if belongs_to(dir, date, session, now_ist_secs_of_day()) {
        save_in(dir, date, master_csv, not_todays);
    }
}

/// Whether a list downloaded now is `date`'s own. From 15:30 IST, and on a day
/// with no session, Dhan's list may already be the next session's; noted, the
/// next morning would compare that list with itself. So the notes of the
/// morning stay, and a closed day (whose notes nobody reads) gives none.
fn belongs_to(dir: &Path, date: &str, session: bool, secs_of_day: u32) -> bool {
    session
        && (secs_of_day < KEPT_FROM_SECS_OF_DAY
            || read_file(dir).is_none_or(|n| n.today.date != date))
}

fn save_in(dir: &Path, date: &str, master_csv: &str, not_todays: Option<String>) {
    let saved = notes_from_master(master_csv, date, not_todays)
        .map_err(anyhow::Error::msg)
        .and_then(|notes| {
            let names = notes.steps.len();
            write_notes(dir, notes).map(|()| names)
        });
    match saved {
        Ok(names) => info!(date, names, "morning check: today's price steps noted"),
        Err(e) => {
            // APPROVED: a note for the morning page, not market data; the page then says "not known"
            warn!(date, error = %e, "morning check: today's price steps could not be noted");
        }
    }
}

/// The notes, when they are `day`'s.
pub(super) fn notes_of(dir: &Path, day: NaiveDate) -> Option<Notes> {
    read_file(dir).filter(|n| n.today.date == day.to_string())
}

fn steps_words(steps: &BTreeSet<u64>) -> String {
    let words: Vec<String> = steps.iter().map(|s| step_words(*s)).collect();
    words.join(" and ")
}

/// Whether a name's contracts have the price steps they had on the earlier
/// day. A name of only one of the days is the contract check's business.
pub(super) fn steps_line(notes: Option<&Notes>) -> MorningLine {
    let Some(n) = notes else {
        return MorningLine::not_known(TITLE, "Today's price steps were not noted.");
    };
    let Some(before) = &n.before else {
        return MorningLine::not_known(
            TITLE,
            "Today's are noted. There is no earlier day to compare them with yet.",
        );
    };
    let both: Vec<(&String, &BTreeSet<u64>, &BTreeSet<u64>)> = n
        .today
        .steps
        .iter()
        .filter_map(|(name, now)| Some((name, before.steps.get(name)?, now)))
        .collect();
    if both.is_empty() {
        return MorningLine::not_known(TITLE, "The two days have no name in common.");
    }
    let changed: Vec<String> = both
        .iter()
        .filter(|(_, was, now)| was != now)
        .map(|(name, was, now)| format!("{name}: {} to {}", steps_words(was), steps_words(now)))
        .collect();
    let than = before
        .date
        .parse()
        .map_or_else(|_| "an earlier day".to_owned(), shown);
    let (state, text) = if !changed.is_empty() {
        (
            LineState::NeedsLook,
            format!(
                "The smallest price step of {} of {} names is not as on {than}.",
                changed.len(),
                both.len()
            ),
        )
    } else if let Some(why) = &n.today.not_todays {
        (
            LineState::NotKnown,
            format!("No change since {than}, but Dhan's list may be an older one ({why})."),
        )
    } else if n.today.unreadable > 0 {
        (
            LineState::NotKnown,
            format!("No change since {than}, but not every step could be read."),
        )
    } else {
        (
            LineState::Good,
            format!(
                "The smallest price step of all {} names is as on {than}.",
                both.len()
            ),
        )
    };
    let mut out = line(TITLE, state, text);
    if !changed.is_empty() {
        let names: Vec<&str> = changed.iter().map(String::as_str).collect();
        out.details.push(some_names(&names));
        out.details
            .push("Numbers are as Dhan's list writes them.".to_owned());
    }
    if n.today.unreadable > 0 {
        out.details.push(format!(
            "{} contracts have no readable step today.",
            n.today.unreadable
        ));
    }
    out
}

#[cfg(test)]
#[path = "master_notes_tests.rs"]
mod tests;
