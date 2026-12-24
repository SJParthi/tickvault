//! The leftover positions of one day on disk: one small JSON file a day in
//! `data/state/expiry-settlement/`, written before the daily reset wipes the
//! paper book, so a crash, a restart or a missing price cannot lose one.
//!
//! A write is a temp file, `sync_all`, a rename and a folder `sync_all`. A
//! file that cannot be read is moved aside, never overwritten or deleted.
//! Finished files stay (a few hundred bytes each).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use tickvault_common::types::ExchangeSegment;

use super::contract::LeftoverContract;
use super::worth::Worth;

/// Largest file read back: thousands of positions, far above a real day.
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// The daily reset and the settling task both read, change and write a day's
/// file. Cold: held for one small file write, never on the price path.
static FILES: Mutex<()> = Mutex::new(());

fn lock_files() -> MutexGuard<'static, ()> {
    FILES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where one leftover position stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum LeftoverState {
    /// Saved; its contract has not been looked up yet.
    Saved,
    /// Something needed is missing (named). Tried again every pass.
    Awaiting { why: String },
    /// Settled.
    Settled { worth: Worth },
    /// It can never be settled here (named). Not zero: unknown.
    Refused { why: String },
    /// Its contract runs past this day, so nothing expired.
    RunsOn,
}

/// One position that was open at the daily reset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Leftover {
    pub(crate) security_id: u64,
    pub(crate) segment: ExchangeSegment,
    /// Shares: above zero bought, below zero sold.
    pub(crate) net_shares: i64,
    pub(crate) lot_size: i64,
    /// Paid (or taken) for the shares still held, paise; 0 = unusable.
    pub(crate) entry_value_paise: i64,
    pub(crate) contract: Option<LeftoverContract>,
    /// Lowest and highest price it traded at, paise, as far as it was read.
    #[serde(default)]
    pub(crate) traded: Option<(i64, i64)>,
    #[serde(flatten)]
    pub(crate) state: LeftoverState,
    /// The "awaiting" row has been handed to the database writer.
    #[serde(default)]
    pub(crate) waiting_row_sent: bool,
    /// The final row has been handed to the database writer.
    #[serde(default)]
    pub(crate) final_row_sent: bool,
}

impl Leftover {
    /// Not settled or refused yet.
    pub(crate) const fn waits(&self) -> bool {
        matches!(
            self.state,
            LeftoverState::Saved | LeftoverState::Awaiting { .. }
        )
    }

    /// Nothing left to do for this position.
    pub(crate) const fn finished(&self) -> bool {
        match self.state {
            LeftoverState::RunsOn => true,
            LeftoverState::Settled { .. } | LeftoverState::Refused { .. } => self.final_row_sent,
            LeftoverState::Saved | LeftoverState::Awaiting { .. } => false,
        }
    }
}

/// Every position left open on one day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LeftoverDay {
    /// The trading day the positions were held on (IST), `YYYY-MM-DD`.
    pub(crate) day: NaiveDate,
    /// When they were first saved, IST epoch nanoseconds. Every stored row is
    /// stamped from it, so a row sent twice replaces itself.
    pub(crate) saved_ist_nanos: i64,
    pub(crate) positions: Vec<Leftover>,
}

/// The file of `day`.
pub(crate) fn day_path(dir: &Path, day: NaiveDate) -> PathBuf {
    dir.join(format!("{day}.json"))
}

/// The days that have a file, oldest first. A missing folder is none.
///
/// # Errors
/// The folder exists and cannot be listed.
pub(crate) fn saved_days(dir: &Path) -> std::io::Result<Vec<NaiveDate>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut days = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        if let Some(day) = name
            .to_str()
            .and_then(|n| n.strip_suffix(".json"))
            .and_then(|n| NaiveDate::parse_from_str(n, "%Y-%m-%d").ok())
        {
            days.push(day);
        }
    }
    days.sort_unstable();
    Ok(days)
}

/// The [`saved_days`] whose file was written at most `within` before `now`: a
/// pass rewrites the file when it hands over a row, so this says which days got
/// a new row lately, also after a restart. A write time ahead of `now` counts.
///
/// # Errors
/// The folder or one of its files cannot be read.
pub(crate) fn recently_changed_days(
    dir: &Path,
    now: SystemTime,
    within: Duration,
) -> std::io::Result<Vec<NaiveDate>> {
    let mut recent = Vec::new();
    for day in saved_days(dir)? {
        let changed = std::fs::metadata(day_path(dir, day))?.modified()?;
        if now.duration_since(changed).is_ok_and(|age| age > within) {
            continue;
        }
        recent.push(day);
    }
    Ok(recent)
}

/// Reads one day's file.
///
/// # Errors
/// It is missing, too large, not readable, or names another day.
pub(crate) fn load_day(dir: &Path, day: NaiveDate) -> Result<LeftoverDay, String> {
    let path = day_path(dir, day);
    let len = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
    if len > MAX_FILE_BYTES {
        return Err(format!("{len} bytes is too large"));
    }
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let held: LeftoverDay = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if held.day != day {
        return Err(format!("the file names {}", held.day));
    }
    Ok(held)
}

/// Writes one day's file so that it is either the old one or the whole new one.
/// The caller holds [`FILES`].
///
/// # Errors
/// Any step of the write.
fn save_day(dir: &Path, held: &LeftoverDay) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = day_path(dir, held.day);
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(held)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &path)?;
    std::fs::File::open(dir)?.sync_all()
}

/// Saves what a pass worked out. A position another writer added to the file
/// since the pass read it is taken over into `held`, never dropped.
///
/// # Errors
/// The file could not be written.
pub(crate) fn save_progress(dir: &Path, held: &mut LeftoverDay) -> std::io::Result<()> {
    let _files = lock_files();
    if let Ok(on_disk) = load_day(dir, held.day) {
        add_new(held, on_disk.positions);
    }
    save_day(dir, held)
}

/// Appends the positions `held` does not have; returns how many.
fn add_new(held: &mut LeftoverDay, open: Vec<Leftover>) -> usize {
    let before = held.positions.len();
    for p in open {
        if !held
            .positions
            .iter()
            .any(|h| (h.security_id, h.segment) == (p.security_id, p.segment))
        {
            held.positions.push(p);
        }
    }
    held.positions.len().saturating_sub(before)
}

/// Adds `open` to `day`'s file and returns how many were new. A position the
/// file already holds is left as it is, so saving a day twice changes nothing.
/// A file that cannot be read is moved aside first; the second value names it.
///
/// # Errors
/// The new file could not be written.
pub(crate) fn add_to_day(
    dir: &Path,
    day: NaiveDate,
    saved_ist_nanos: i64,
    open: Vec<Leftover>,
) -> std::io::Result<(usize, Option<String>)> {
    let _files = lock_files();
    let path = day_path(dir, day);
    let mut moved_aside = None;
    let mut held = LeftoverDay {
        day,
        saved_ist_nanos,
        positions: Vec::new(),
    };
    if path.try_exists()? {
        match load_day(dir, day) {
            Ok(found) => held = found,
            Err(why) => {
                let aside = path.with_extension(format!("json.unreadable-{saved_ist_nanos}"));
                std::fs::rename(&path, &aside)?;
                moved_aside = Some(why);
            }
        }
    }
    let added = add_new(&mut held, open);
    if added > 0 {
        save_day(dir, &held)?;
    }
    Ok((added, moved_aside))
}

#[cfg(test)]
mod tests {
    use super::super::worth::Basis;
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tv-expiry-store-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 29).expect("date")
    }

    fn leftover(security_id: u64, segment: ExchangeSegment) -> Leftover {
        Leftover {
            security_id,
            segment,
            net_shares: 225,
            lot_size: 75,
            entry_value_paise: 2_250_000,
            contract: None,
            traded: Some((5, 700)),
            state: LeftoverState::Saved,
            waiting_row_sent: false,
            final_row_sent: false,
        }
    }

    #[test]
    fn test_save_day_and_load_day_round_trip_every_state() {
        let d = dir("round-trip");
        let worth = Worth {
            basis: Basis::WorstTraded,
            unit_paise: 5,
            final_price_paise: 2_600_000,
            intrinsic_paise: 0,
            worst_traded_paise: 5,
            gross_paise: -1,
            fees_paise: None,
            net_paise: None,
            fees_note: "fee_card_missing".to_owned(),
        };
        let states = [
            LeftoverState::Saved,
            LeftoverState::Awaiting {
                why: "final_price_missing".to_owned(),
            },
            LeftoverState::Settled { worth },
            LeftoverState::Refused {
                why: "share_delivery".to_owned(),
            },
            LeftoverState::RunsOn,
        ];
        let held = LeftoverDay {
            day: day(),
            saved_ist_nanos: 7,
            positions: (1u64..)
                .zip(states)
                .map(|(id, state)| Leftover {
                    state,
                    ..leftover(id, ExchangeSegment::NseFno)
                })
                .collect(),
        };
        save_day(&d, &held).expect("saved");
        assert_eq!(load_day(&d, day()).expect("loaded"), held);
        let done: Vec<bool> = held.positions.iter().map(Leftover::finished).collect();
        assert_eq!(done, [false, false, false, false, true]);
        assert_eq!(saved_days(&d).expect("listed"), vec![day()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn test_saved_days_of_a_missing_folder_is_none() {
        assert!(saved_days(&dir("missing")).expect("none").is_empty());
    }

    #[test]
    fn test_recently_changed_days_goes_by_the_last_write_not_the_day() {
        const WEEK: Duration = Duration::from_secs(7 * 86_400);
        let d = dir("recent");
        let now = SystemTime::now();
        assert!(
            recently_changed_days(&d, now, WEEK)
                .expect("no folder")
                .is_empty()
        );
        let older = day() - chrono::Days::new(40);
        for one in [older, day()] {
            let p = vec![leftover(1, ExchangeSegment::NseFno)];
            add_to_day(&d, one, 1, p).expect("saved");
        }
        assert_eq!(
            recently_changed_days(&d, now, WEEK).expect("listed"),
            vec![older, day()]
        );
        let later = now + WEEK + Duration::from_secs(3_600);
        assert!(
            recently_changed_days(&d, later, WEEK)
                .expect("listed")
                .is_empty()
        );
        let before = now - Duration::from_secs(3_600);
        assert_eq!(
            recently_changed_days(&d, before, WEEK)
                .expect("a clock behind")
                .len(),
            2
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Saving the same day again adds only what is new, and the same id in
    /// another segment is another position.
    #[test]
    fn test_add_to_day_is_repeatable_and_keeps_segments_apart() {
        let d = dir("add");
        let a = leftover(7, ExchangeSegment::NseFno);
        let b = leftover(7, ExchangeSegment::BseFno);
        assert_eq!(
            add_to_day(&d, day(), 1, vec![a.clone()]).expect("a"),
            (1, None)
        );
        let both = || vec![a.clone(), b.clone()];
        assert_eq!(add_to_day(&d, day(), 2, both()).expect("b"), (1, None));
        assert_eq!(add_to_day(&d, day(), 3, both()).expect("again"), (0, None));
        let held = load_day(&d, day()).expect("loaded");
        assert_eq!(held.saved_ist_nanos, 1);
        assert_eq!(held.positions, both());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The reset adds a position while a pass is at work: both survive.
    #[test]
    fn test_save_progress_keeps_what_was_added_meanwhile() {
        let d = dir("progress");
        let a = leftover(7, ExchangeSegment::NseFno);
        let b = leftover(8, ExchangeSegment::NseFno);
        add_to_day(&d, day(), 1, vec![a.clone()]).expect("a");
        let mut pass = load_day(&d, day()).expect("loaded");
        add_to_day(&d, day(), 2, vec![b.clone()]).expect("b");
        pass.positions[0].state = LeftoverState::RunsOn;
        save_progress(&d, &mut pass).expect("saved");
        let held = load_day(&d, day()).expect("loaded");
        assert_eq!(held, pass);
        assert_eq!(held.positions.len(), 2);
        assert_eq!(held.positions[0].state, LeftoverState::RunsOn);
        assert_eq!(held.positions[1], b);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A torn file is kept beside the new one, never written over.
    #[test]
    fn test_add_to_day_moves_an_unreadable_file_aside() {
        let d = dir("torn");
        std::fs::create_dir_all(&d).expect("dir");
        std::fs::write(day_path(&d, day()), b"{\"day\":").expect("torn");
        let one = vec![leftover(1, ExchangeSegment::NseFno)];
        let (added, aside) = add_to_day(&d, day(), 9, one).expect("saved");
        assert_eq!(added, 1);
        assert!(aside.is_some());
        let kept = d.join("2026-12-29.json.unreadable-9");
        assert_eq!(std::fs::read(kept).expect("kept"), b"{\"day\":");
        assert_eq!(saved_days(&d).expect("listed"), vec![day()]);
        assert_eq!(load_day(&d, day()).expect("loaded").positions.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn test_load_day_refuses_a_file_naming_another_day() {
        let d = dir("other-day");
        let held = LeftoverDay {
            day: day(),
            saved_ist_nanos: 1,
            positions: Vec::new(),
        };
        save_day(&d, &held).expect("saved");
        let next = day().succ_opt().expect("next");
        std::fs::rename(day_path(&d, day()), day_path(&d, next)).expect("moved");
        assert!(load_day(&d, next).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
