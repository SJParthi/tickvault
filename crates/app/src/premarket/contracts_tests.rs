#![cfg(test)]
//! Tests of [`super`].

use super::*;
use crate::contract_facts::build_contract_facts;
use crate::contract_facts::tests::{calendar, day, option};
use crate::dhan_contract_universe::ContractRow;
use tickvault_common::overnight_changes::{ChangeKind, OVERNIGHT_RECORD_SCHEMA, SideState};
use tickvault_storage::ltt_correction::date_ist_day;

fn today() -> NaiveDate {
    day(2026, 12, 24)
}

fn facts(rows: &[ContractRow]) -> ContractFactsDay {
    build_contract_facts(rows, today(), &calendar(), &[])
}

fn nifty(expiry: u32) -> ContractRow {
    option(
        u64::from(expiry),
        "OPTIDX",
        "NIFTY",
        expiry,
        2_600_000,
        "CE",
    )
}

fn notes(not_todays: Option<&str>) -> Notes {
    let mut n = Notes::default();
    n.today.not_todays = not_todays.map(str::to_owned);
    n
}

fn at(day: NaiveDate, hour: i64) -> FileOnDisk {
    FileOnDisk {
        written_ist_secs: Some(date_ist_day(day) * SECS_PER_DAY + hour * 3_600 + 33 * 60),
        newest_earlier: None,
    }
}

#[test]
fn test_file_line_is_good_only_for_todays_file_read_today() {
    let f = facts(&[nifty(20_261_229)]);
    let good = file_line(today(), Some(&f), &at(today(), 8), Some(&notes(None)));
    assert_eq!(good.state, LineState::Good);
    assert_eq!(good.text, "Today's, written at 08:33 AM. 1 contracts.");
    // Dhan's list may be yesterday's, or nobody noted which day it is of.
    for unsure in [Some(notes(Some("published 2026-12-23"))), None] {
        let l = file_line(today(), Some(&f), &at(today(), 8), unsure.as_ref());
        assert_eq!(l.state, LineState::NotKnown, "{}", l.text);
        assert!(l.text.ends_with("written at 08:33 AM. 1 contracts."));
    }
    let unread = file_line(today(), None, &at(today(), 8), Some(&notes(None)));
    assert_eq!(unread.state, LineState::NotKnown);
    let old = file_line(
        today(),
        Some(&f),
        &at(day(2026, 12, 23), 8),
        Some(&notes(None)),
    );
    assert_eq!(old.state, LineState::NeedsLook);
    let empty = file_line(
        today(),
        Some(&facts(&[])),
        &at(today(), 8),
        Some(&notes(None)),
    );
    assert_eq!(empty.state, LineState::NeedsLook);
    let gone = FileOnDisk {
        written_ist_secs: None,
        newest_earlier: Some(day(2026, 12, 22)),
    };
    // Yesterday's table in memory does not make a missing file good.
    let missing = file_line(today(), Some(&f), &gone, Some(&notes(None)));
    assert_eq!(missing.state, LineState::NeedsLook);
    assert!(missing.text.ends_with("from 22 Dec 2026, 2 days old."));
}

#[test]
fn test_file_line_names_doubtful_and_unusable_rows() {
    let mut other = nifty(20_261_229);
    other.s = 2_605_000;
    let mut blank = nifty(20_261_230);
    blank.u = String::new();
    let f = facts(&[nifty(20_261_229), other, blank]);
    let l = file_line(today(), Some(&f), &at(today(), 8), Some(&notes(None)));
    assert_eq!(l.details.len(), 2, "{:?}", l.details);
    assert!(l.details[0].starts_with("1 ids name two"));
}

fn record(state: OvernightState, names: Vec<NameChange>) -> OvernightRecord {
    OvernightRecord {
        schema: OVERNIGHT_RECORD_SCHEMA,
        trade_date: "2026-12-24".to_owned(),
        state,
        detail: "the file is short".to_owned(),
        compared_with: Some("2026-12-23".to_owned()),
        contracts_before: 10,
        contracts_today: 10,
        names_compared: 220,
        strikes_added: 0,
        strikes_dropped: 0,
        unusable_rows: 0,
        market_wide: false,
        names,
        ex_date_list: SideState::Missing,
        coming_ex_dates: Vec::new(),
        price_check: SideState::Pending,
        prices_unknown: 0,
        not_comparable: Vec::new(),
        blocks_entries: false,
        updated_ist: String::new(),
    }
}

fn sail(cleared: bool) -> NameChange {
    let mut lot = Change::new(ChangeKind::LotRevision);
    lot.old_lot = Some(4_700);
    lot.new_lot = Some(4_800);
    NameChange {
        symbol: "SAIL".to_owned(),
        changes: vec![lot.clone(), lot, Change::new(ChangeKind::ExpiryGone)],
        cleared,
    }
}

#[test]
fn test_changed_line_follows_the_overnight_record() {
    assert_eq!(changed_line(None).state, LineState::NotKnown);
    for (state, want) in [
        (OvernightState::Waiting, LineState::NotKnown),
        (OvernightState::NotCompared, LineState::NotKnown),
        (OvernightState::Clean, LineState::Good),
    ] {
        assert_eq!(changed_line(Some(&record(state, vec![]))).state, want);
    }
    let open = changed_line(Some(&record(OvernightState::Changed, vec![sail(false)])));
    assert_eq!(open.state, LineState::NeedsLook);
    assert_eq!(open.details, ["SAIL: expiry gone, lot 4700 to 4800"]);
    assert!(open.text.contains("not as on 23 Dec 2026; 1 not looked"));
    let looked = changed_line(Some(&record(OvernightState::Changed, vec![sail(true)])));
    assert_eq!(looked.state, LineState::Good);
    assert!(looked.details[0].ends_with("(looked at)"));
    let many = changed_line(Some(&record(
        OvernightState::Changed,
        vec![sail(false); NAMES_SHOWN + 3],
    )));
    assert_eq!(many.details.len(), NAMES_SHOWN + 1);
    assert_eq!(many.details[NAMES_SHOWN], "and 3 more");
}

#[test]
fn test_only_if_todays_is_not_good_over_an_older_list() {
    let clean = || changed_line(Some(&record(OvernightState::Clean, vec![])));
    let good = only_if_todays(clean(), Some(&notes(None)));
    assert_eq!((good.state, good.details.len()), (LineState::Good, 0));
    for unsure in [Some(notes(Some("published 2026-12-23"))), None] {
        let l = only_if_todays(clean(), unsure.as_ref());
        assert_eq!(l.state, LineState::NotKnown);
        assert!(l.details[0].contains("not known to be today's"));
    }
    let found = changed_line(Some(&record(OvernightState::Changed, vec![sail(false)])));
    assert_eq!(only_if_todays(found, None).state, LineState::NeedsLook);
}

#[test]
fn test_read_record_takes_only_the_days_own_record() {
    let dir = std::env::temp_dir().join(format!("tv-premarket-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    assert!(read_record(&dir, today()).is_none());
    let r = record(OvernightState::Clean, vec![]);
    let body = serde_json::to_vec(&r).expect("json");
    std::fs::write(dir.join(overnight_record_file_name("2026-12-24")), &body).expect("write");
    // Yesterday's body under today's name is not today's record.
    std::fs::write(dir.join(overnight_record_file_name("2026-12-28")), &body).expect("write");
    assert_eq!(read_record(&dir, today()), Some(r));
    assert!(read_record(&dir, day(2026, 12, 28)).is_none());
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn test_freeze_line_is_good_only_when_every_contract_has_a_fresh_limit() {
    let whole = FreezeMorning {
        newest_limit: day(2026, 12, 21),
        stale: false,
        contracts: 10,
        with_limit: 10,
        names_without: 0,
        problems: Vec::new(),
    };
    let good = freeze_line(Ok(whole.clone()), true);
    assert_eq!(good.state, LineState::Good);
    assert!(good.details.is_empty());
    for bad in [
        FreezeMorning {
            stale: true,
            ..whole.clone()
        },
        FreezeMorning {
            with_limit: 9,
            ..whole.clone()
        },
        FreezeMorning {
            problems: vec!["x".to_owned()],
            ..whole
        },
    ] {
        assert_eq!(freeze_line(Ok(bad), true).state, LineState::NeedsLook);
    }
    let none = freeze_line(Err("no file".to_owned()), false);
    assert_eq!(none.state, LineState::NotKnown);
    assert_eq!(none.details.len(), 2);
}

#[test]
fn test_kept_or_read_reads_the_limits_again_after_ten_minutes_or_a_failure() {
    let kept = Mutex::new(None);
    let answer = |contracts| {
        Ok(FreezeMorning {
            newest_limit: today(),
            stale: false,
            contracts,
            with_limit: 0,
            names_without: 0,
            problems: Vec::new(),
        })
    };
    let ask = |day, now, read: Result<FreezeMorning, String>| {
        kept_or_read(&kept, day, now, || read).map(|f| f.contracts)
    };
    assert!(ask(today(), 0, Err("x".to_owned())).is_err());
    assert_eq!(ask(today(), 60, answer(1)), Ok(1));
    assert_eq!(ask(today(), 60 + FREEZE_KEPT_SECS - 1, answer(2)), Ok(1));
    assert_eq!(ask(today(), 60 + FREEZE_KEPT_SECS, answer(3)), Ok(3));
    assert_eq!(ask(day(2026, 12, 28), 700, answer(4)), Ok(4));
}

#[test]
fn test_lines_answer_all_four_and_nothing_is_good_without_files() {
    let lines = lines(&super::super::tests::morning(day(2099, 1, 5)));
    let titles: Vec<&str> = lines.iter().map(|l| l.title).collect();
    assert_eq!(titles, [FILE, CHANGED, "Price steps", FREEZE]);
    assert!(lines.iter().all(|l| l.state != LineState::Good));
}

#[test]
fn test_wave50_kept_or_read_runs_reader_outside_mutex() {
    let kept = Mutex::new(None);
    let sample = |contracts| FreezeMorning {
        newest_limit: today(),
        stale: false,
        contracts,
        with_limit: contracts,
        names_without: 0,
        problems: Vec::new(),
    };

    let mut lock_free_during_read = false;
    let first = kept_or_read(&kept, today(), 100, || {
        lock_free_during_read = kept.try_lock().is_ok();
        Ok(sample(12))
    })
    .expect("first read succeeds");
    assert!(
        lock_free_during_read,
        "kept mutex must be released before invoking read()"
    );
    assert_eq!(first.contracts, 12);

    // Within TTL: served from cache without invoking read().
    let mut called_on_hit = false;
    let hit = kept_or_read(&kept, today(), 100 + FREEZE_KEPT_SECS - 1, || {
        called_on_hit = true;
        Ok(sample(99))
    })
    .expect("cached hit succeeds");
    assert!(!called_on_hit, "cache hit must not invoke read()");
    assert_eq!(hit.contracts, 12);

    // Past TTL with reader error: lock released during read, error propagated,
    // and stale cache entry is not replaced with an error.
    let mut err_lock_free = false;
    let err = kept_or_read(&kept, today(), 100 + FREEZE_KEPT_SECS, || {
        err_lock_free = kept.try_lock().is_ok();
        Err("disk busy".to_owned())
    });
    assert!(err_lock_free);
    assert!(err.is_err());

    // Monotonic store: a slower earlier (day, t_slow) read finishing after a
    // fresher (day, t_slow + 5) entry was cached must NOT overwrite the fresher
    // entry.
    let t_slow = 100 + FREEZE_KEPT_SECS;
    let slow_answer = kept_or_read(&kept, today(), t_slow, || {
        let fresher = kept_or_read(&kept, today(), t_slow + 5, || Ok(sample(77)))
            .expect("fresher concurrent read succeeds");
        assert_eq!(fresher.contracts, 77);
        Ok(sample(55))
    })
    .expect("slower earlier read succeeds");
    assert_eq!(slow_answer.contracts, 55);

    let mut called_after_race = false;
    let cached = kept_or_read(&kept, today(), t_slow + 6, || {
        called_after_race = true;
        Ok(sample(999))
    })
    .expect("fresher cached entry survives");
    assert!(
        !called_after_race,
        "fresher cached entry must remain valid after slower read completes"
    );
    assert_eq!(
        cached.contracts, 77,
        "slower earlier (day, now) read must not overwrite fresher (day, now + 5) entry"
    );
}
