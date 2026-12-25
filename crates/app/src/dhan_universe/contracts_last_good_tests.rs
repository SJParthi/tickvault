#![cfg(test)]
//! Tests for filling today's contract file from the last good day.

use super::*;
use proptest::prelude::*;

const TODAY: &str = "2026-12-24";
const YESTERDAY: &str = "2026-12-23";
const LIVE: u32 = 20_261_229;
const EXPIRED: u32 = 20_261_223;

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tv-contracts-last-good-{tag}-{}",
            std::process::id()
        ));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }

    fn put(&self, day: &str, rows: &[ContractRow]) {
        write_contract_artifact_in(&self.0, day, rows).expect("written");
    }

    fn read(&self, day: &str) -> Vec<ContractRow> {
        serde_json::from_slice(&std::fs::read(contracts_path(&self.0, day)).expect("file"))
            .expect("json")
    }

    fn note(&self, day: &str) -> Option<CompletedNote> {
        let len = std::fs::metadata(contracts_path(&self.0, day)).ok()?.len();
        completed_contracts_note(&self.0, day, len)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

/// `n` calls of `name` from id `first`, one strike apart.
fn chain(class: &str, name: &str, first: u64, n: u64, expiry: u32) -> Vec<ContractRow> {
    (0..n)
        .map(|k| ContractRow {
            i: first + k,
            x: "NSE".to_owned(),
            c: class.to_owned(),
            e: expiry,
            s: 100_000 + i64::try_from(k).expect("small") * 5_000,
            l: "CE".to_owned(),
            u: name.to_owned(),
            z: 75,
        })
        .collect()
}

/// A whole day: both index chains (40 each) and one stock (120).
fn whole() -> Vec<ContractRow> {
    [
        chain("OPTIDX", "NIFTY", 1_000, 40, LIVE),
        chain("OPTIDX", "BANKNIFTY", 2_000, 40, LIVE),
        chain("OPTSTK", "RELIANCE", 3_000, 120, LIVE),
    ]
    .concat()
}

fn ids(rows: &[ContractRow]) -> Vec<u64> {
    let mut ids: Vec<u64> = rows.iter().map(|r| r.i).collect();
    ids.sort_unstable();
    ids
}

fn count(rows: &[ContractRow], name: &str) -> usize {
    rows.iter().filter(|r| r.u == name).count()
}

/// Until 2026-12-24 a failed write of the contract file was only logged: the
/// build ended well, the day was ticked off, and no option was recorded.
#[test]
fn test_regression_written_or_again_never_calls_a_missing_contract_file_done() {
    let dir = Dir::new("written-or-again");
    let path = contracts_path(&dir.0, TODAY);
    let write = || write_in(&dir.0, TODAY, whole());
    // A folder in the file's place: the write goes through, the rename cannot.
    std::fs::create_dir_all(path.join("in the way")).expect("block");
    let failed = write();
    assert!(failed.is_err());
    assert!(
        !path.with_extension("json.tmp").exists(),
        "half a file must not keep the disk space"
    );
    // Still blocked: an error, which is what makes the rider try the day again.
    assert!(written_or_again(TODAY, failed, write).is_err());

    // The cause went away before the second write.
    let failed = write();
    std::fs::remove_dir_all(&path).expect("unblock");
    assert_eq!(
        written_or_again(TODAY, failed, write).expect("written"),
        200
    );
    assert_eq!(dir.read(TODAY).len(), 200);

    // A write that worked is not done twice.
    let again = || -> anyhow::Result<usize> { panic!("written already") };
    assert_eq!(written_or_again(TODAY, Ok(7), again).expect("kept"), 7);
}

/// Dhan's file is real but holds under half of yesterday's: yesterday's live
/// contracts fill it, the expired one does not, and the note says so.
#[test]
fn test_regression_a_contract_file_under_half_uses_the_last_good_contracts_and_is_reported() {
    let d = Dir::new("half");
    let mut yesterday = whole();
    yesterday.extend(chain("OPTSTK", "TCS", 9_000, 5, EXPIRED));
    d.put(YESTERDAY, &yesterday);
    // 99 of 200 live contracts, and one listed for the first time today.
    let mut cut: Vec<ContractRow> = whole().into_iter().take(98).collect();
    cut.extend(chain("OPTSTK", "NEWCO", 7_000, 1, LIVE));
    let held = write_in(&d.0, TODAY, cut).expect("written");
    let rows = d.read(TODAY);
    assert_eq!(held, 201);
    assert_eq!(rows.len(), 201);
    assert_eq!(count(&rows, "RELIANCE"), 120);
    assert_eq!(count(&rows, "NEWCO"), 1, "today's own rows stay");
    assert_eq!(count(&rows, "TCS"), 0, "an expired contract is not added");
    let note = d.note(TODAY).expect("the filled file has its note");
    assert_eq!(note.from_day, YESTERDAY);
    assert_eq!((note.received, note.added), (99, 102));
    assert!(note.why.contains("99 live contracts"), "{}", note.why);
}

/// Exactly half is not a cut.
#[test]
fn test_write_in_leaves_a_whole_or_half_file_as_it_came() {
    let d = Dir::new("asis");
    d.put(YESTERDAY, &whole());
    for keep in [2, 1] {
        // Every `keep`-th row, so each chain is halved alike.
        let came: Vec<ContractRow> = whole().into_iter().step_by(3 - keep).collect();
        write_in(&d.0, TODAY, came.clone()).expect("written");
        assert_eq!(d.read(TODAY), came);
        assert_eq!(d.note(TODAY), None);
    }
}

/// Only the lost index chain is filled; a stock's dropped strikes are not.
#[test]
fn test_write_in_fills_only_the_lost_index_chain() {
    let d = Dir::new("chain");
    d.put(YESTERDAY, &whole());
    let mut came: Vec<ContractRow> = whole().into_iter().filter(|r| r.u != "NIFTY").collect();
    came.retain(|r| r.i != 3_119);
    write_in(&d.0, TODAY, came).expect("written");
    let rows = d.read(TODAY);
    assert_eq!(count(&rows, "NIFTY"), 40);
    assert_eq!(count(&rows, "RELIANCE"), 119);
    let note = d.note(TODAY).expect("note");
    assert!(note.why.contains("NIFTY"), "{}", note.why);
    assert!(!note.why.contains("BANKNIFTY"), "{}", note.why);
}

/// No file of today: the last good contracts stand in, once, and are
/// reported; the next good build replaces them and leaves the note behind.
#[test]
fn test_regression_a_missing_contract_file_uses_the_last_good_contracts_and_is_reported() {
    let d = Dir::new("missing");
    assert_eq!(
        stand_in_when_missing_in(&d.0, TODAY),
        None,
        "nothing to use"
    );
    assert!(!contracts_path(&d.0, TODAY).exists());
    // Yesterday's file lost NIFTY, so the day before is the last good one.
    d.put("2026-12-22", &whole());
    d.put(YESTERDAY, &chain("OPTIDX", "BANKNIFTY", 2_000, 40, LIVE));
    assert_eq!(stand_in_when_missing_in(&d.0, TODAY), Some(200));
    assert_eq!(ids(&d.read(TODAY)), ids(&whole()));
    let note = d.note(TODAY).expect("note");
    assert_eq!((note.received, note.added), (0, 200));
    assert_eq!(note.from_day, "2026-12-22");
    assert_eq!(
        stand_in_when_missing_in(&d.0, TODAY),
        None,
        "a file that is there is never replaced"
    );
    let mut later = whole();
    later.extend(chain("OPTSTK", "NEWCO", 7_000, 1, LIVE));
    write_in(&d.0, TODAY, later.clone()).expect("written");
    assert_eq!(d.read(TODAY), later);
    assert_eq!(d.note(TODAY), None, "the note is about the older file");
}

/// A power cut can leave a file with nothing usable in it. It was taken for
/// today's file, and the day ran with no options.
#[test]
fn test_regression_a_damaged_contract_file_does_not_hold_back_the_stand_in() {
    for damaged in [&b"[{"[..], b"", b"[]"] {
        let d = Dir::new("damaged");
        d.put(YESTERDAY, &whole());
        std::fs::write(contracts_path(&d.0, TODAY), damaged).expect("write");
        assert_eq!(stand_in_when_missing_in(&d.0, TODAY), Some(200));
        assert_eq!(ids(&d.read(TODAY)), ids(&whole()));
    }
}

/// A restart that downloads a cut file used to write over today's own whole
/// file with yesterday's contracts, losing those listed today. Yesterday stays
/// the measure of a cut.
#[test]
fn test_regression_a_cut_download_keeps_the_contracts_listed_today() {
    let d = Dir::new("restart");
    d.put(YESTERDAY, &whole());
    let mut morning = whole();
    morning.extend(chain("OPTSTK", "NEWCO", 7_000, 1, LIVE));
    d.put(TODAY, &morning);
    let cut: Vec<ContractRow> = whole().into_iter().take(90).collect();
    assert_eq!(write_in(&d.0, TODAY, cut).expect("written"), 201);
    assert_eq!(ids(&d.read(TODAY)), ids(&morning));
    let note = d.note(TODAY).expect("note");
    assert_eq!((note.received, note.added), (90, 111));
    // The morning's own file was itself short: 120 of 200 came.
    let short: Vec<ContractRow> = whole().into_iter().take(120).collect();
    d.put(TODAY, &short);
    let cut: Vec<ContractRow> = whole().into_iter().take(90).collect();
    assert_eq!(write_in(&d.0, TODAY, cut).expect("written"), 200);
    assert_eq!(ids(&d.read(TODAY)), ids(&whole()));
}

#[test]
fn test_until_stand_in_counts_down_to_the_hour_and_then_stops() {
    assert_eq!(until_stand_in(31_800), Some(Duration::from_secs(300)));
    assert_eq!(until_stand_in(32_099), Some(Duration::from_secs(1)));
    assert_eq!(until_stand_in(32_100), None);
    assert_eq!(until_stand_in(40_000), None);
}

/// A build that hangs past the hour does not hold the stand-in back; one that
/// ends in time, or starts after the hour, never triggers it.
#[tokio::test]
async fn test_with_stand_in_at_runs_it_once_while_a_build_hangs() {
    let ran = std::cell::Cell::new(0);
    let slow = async {
        tokio::time::sleep(Duration::from_millis(60)).await;
        ran.get()
    };
    let due = Some(Duration::from_millis(1));
    assert_eq!(
        with_stand_in_at(slow, due, || ran.set(ran.get() + 1)).await,
        1,
        "it ran before the build ended"
    );
    let quick = with_stand_in_at(async { 7 }, due, || ran.set(9)).await;
    let late = with_stand_in_at(async { 8 }, None, || ran.set(9)).await;
    assert_eq!((quick, late, ran.get()), (7, 8, 1));
}

/// The two entry points the build uses reach the real folder.
#[test]
fn test_write_days_contracts_and_stand_in_when_missing_use_the_artifact_folder() {
    // A date with no neighbours on disk.
    let date = "1993-02-10";
    let path = contract_artifact_path(date);
    drop(std::fs::remove_file(&path));
    assert_eq!(stand_in_when_missing(date), None);
    assert_eq!(write_days_contracts(date, whole()).expect("written"), 200);
    let body = std::fs::read(&path).expect("in the shared folder");
    drop(std::fs::remove_file(&path));
    let rows: Vec<ContractRow> = serde_json::from_slice(&body).expect("json");
    assert_eq!(rows, whole());
}

proptest! {
    /// Whatever Dhan sent: its rows are all kept in order, no id and no
    /// contract appears twice, and nothing expired is added.
    #[test]
    fn proptest_rows_to_add_never_contradicts_todays_file(
        keep in prop::collection::vec(any::<bool>(), 200),
        moved in prop::collection::vec(0_usize..200, 0..20),
        cut in any::<bool>(),
    ) {
        let earlier = whole();
        let mut fresh: Vec<ContractRow> = earlier
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(r, _)| r.clone())
            .collect();
        // Some ids name another contract today.
        for at in moved {
            if let Some(r) = fresh.get_mut(at) {
                r.s += 1_000_000 + i64::try_from(at).expect("small");
            }
        }
        let added = rows_to_add(&fresh, earlier, cut, &["NIFTY"]);
        if !cut {
            prop_assert!(added.iter().all(|r| r.u == "NIFTY"));
        }
        let mut all = fresh.clone();
        all.extend(added);
        prop_assert_eq!(&all[..fresh.len()], &fresh[..]);
        let mut seen = HashSet::new();
        let mut held = HashSet::new();
        for r in &all {
            prop_assert!(seen.insert((r.i, r.x.as_str())), "id {} twice", r.i);
            prop_assert!(held.insert(terms(r)), "contract {:?} twice", terms(r));
        }
    }
}

/// The file lands whole under the day's own name, a second write replaces it,
/// and no half-written file is left beside it.
#[test]
fn test_write_contract_artifact_in_replaces_the_day_and_leaves_no_temp_file() {
    let dir = Dir::new("write-in");
    dir.put(TODAY, &whole());
    dir.put(TODAY, &chain("OPTIDX", "NIFTY", 7_000, 2, LIVE));
    assert_eq!(ids(&dir.read(TODAY)), vec![7_000, 7_001]);
    let left: Vec<_> = std::fs::read_dir(&dir.0)
        .expect("folder")
        .map(|e| e.expect("entry").path())
        .collect();
    assert_eq!(left, vec![contracts_path(&dir.0, TODAY)]);
}

/// No note, an unreadable note and a note about another file all read as "the
/// file is what Dhan sent"; only the exact length matches.
#[test]
fn test_completed_contracts_note_matches_only_its_own_file() {
    let dir = Dir::new("note");
    dir.put(TODAY, &whole());
    assert!(dir.note(TODAY).is_none(), "no note");
    std::fs::write(note_path(&dir.0, TODAY), b"{").expect("write");
    assert!(dir.note(TODAY).is_none(), "an unreadable note");
    let len = std::fs::metadata(contracts_path(&dir.0, TODAY))
        .expect("file")
        .len();
    let note = CompletedNote {
        bytes: len,
        from_day: YESTERDAY.to_owned(),
        why: "cut".to_owned(),
        received: 1,
        added: 199,
    };
    std::fs::write(
        note_path(&dir.0, TODAY),
        serde_json::to_vec(&note).expect("json"),
    )
    .expect("write");
    assert_eq!(dir.note(TODAY), Some(note));
    assert!(completed_contracts_note(&dir.0, TODAY, len + 1).is_none());
}
