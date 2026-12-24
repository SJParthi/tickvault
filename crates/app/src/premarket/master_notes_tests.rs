#![cfg(test)]
//! Tests of [`super`].

use super::*;

const HEAD: &str = "EXCH_ID,SEGMENT,SECURITY_ID,INSTRUMENT,UNDERLYING_SYMBOL,TICK_SIZE";

fn list(sail: &str) -> String {
    format!(
        "{HEAD}\r\nNSE,D,1,OPTIDX,NIFTY,5.0000\r\nNSE,D,2,OPTSTK,SAIL,{sail}\r\n\
         NSE,D,3,OPTSTK,SAIL,1.0000\r\nBSE,D,4,OPTIDX,SENSEX,5.0000\r\n\
         BSE,D,5,OPTSTK,SAIL,9.0000\r\nNSE,E,6,EQUITY,OPTIEMUS,7.0000\r\n"
    )
}

fn noted(date: &str, csv: &str) -> DayNotes {
    notes_from_master(csv, date, None).expect("reads")
}

fn day(d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, d).expect("a date")
}

#[test]
fn test_step_of_and_step_words_are_exact_and_refuse_a_guess() {
    for (field, step, words) in [
        ("5.0000", 50_000, "5"),
        (" 0.05 ", 500, "0.05"),
        ("10", 100_000, "10"),
        ("0.0025", 25, "0.0025"),
        ("999999999", 9_999_999_990_000, "999999999"),
    ] {
        assert_eq!(step_of(field), Some(step), "{field}");
        assert_eq!(step_words(step), words);
    }
    for bad in [
        "",
        "0",
        "0.0000",
        "-5",
        "NA",
        "5.00001",
        "1e3",
        ".5",
        "+5",
        "9999999999",
    ] {
        assert_eq!(step_of(bad), None, "{bad}");
    }
}

#[test]
fn test_notes_from_master_keeps_our_options_only() {
    let n = noted("2026-12-24", &list("5.0000"));
    let names: Vec<&str> = n.steps.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        ["BSE OPTIDX SENSEX", "NSE OPTIDX NIFTY", "NSE OPTSTK SAIL"]
    );
    assert_eq!(steps_words(&n.steps["NSE OPTSTK SAIL"]), "1 and 5");
    assert_eq!(noted("d", &list("")).unreadable, 1);
    for bad in ["", HEAD, "EXCH_ID,INSTRUMENT\nNSE,OPTIDX\n"] {
        assert!(notes_from_master(bad, "d", None).is_err());
    }
}

#[test]
fn test_save_master_notes_keeps_the_day_before_through_a_second_list() {
    let dir = std::env::temp_dir().join(format!("tv-master-notes-{}", std::process::id()));
    assert!(notes_of(&dir, day(23)).is_none());
    save_in(&dir, "2026-12-23", &list("5.0000"), None);
    let first = notes_of(&dir, day(23)).expect("noted");
    assert_eq!(steps_line(Some(&first)).state, LineState::NotKnown);
    let why = Some("published 2026-12-23 08:20:07 IST".to_owned());
    // The same day's list twice: a restart.
    for _ in 0..2 {
        save_in(&dir, "2026-12-24", &list("10.0000"), why.clone());
    }
    // A list that cannot be read changes nothing.
    save_in(&dir, "2026-12-24", "", None);
    assert!(notes_of(&dir, day(23)).is_none(), "today's only");
    let two = notes_of(&dir, day(24)).expect("noted");
    assert_eq!(two.today.not_todays, why);
    assert_eq!(two.before, Some(first.today));
    let l = steps_line(Some(&two));
    assert_eq!(l.state, LineState::NeedsLook);
    assert_eq!(
        l.text,
        "The smallest price step of 1 of 3 names is not as on 23 Dec 2026."
    );
    assert_eq!(l.details[0], "NSE OPTSTK SAIL: 1 and 5 to 1 and 10");
    std::fs::remove_dir_all(&dir).expect("clean up");
}

/// A restart in the evening, or an app started on a Saturday, reads a list
/// that may already be the next session's.
#[test]
fn test_belongs_to_keeps_the_mornings_notes_through_an_evening_restart() {
    let dir = std::env::temp_dir().join(format!("tv-master-kept-{}", std::process::id()));
    let evening = KEPT_FROM_SECS_OF_DAY;
    assert!(belongs_to(&dir, "2026-12-24", true, evening), "none yet");
    save_in(&dir, "2026-12-24", &list("5.0000"), None);
    assert!(belongs_to(&dir, "2026-12-24", true, evening - 1));
    assert!(!belongs_to(&dir, "2026-12-24", true, evening));
    assert!(belongs_to(&dir, "2026-12-28", true, evening), "another day");
    assert!(!belongs_to(&dir, "2026-12-26", false, 36_000), "a Saturday");
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn test_steps_line_is_good_only_when_every_step_was_read_and_is_the_same() {
    let of = |today: &str, before: &str| Notes {
        today: noted("2026-12-24", today),
        before: Some(noted("2026-12-23", before)),
    };
    let state = |n: &Notes| steps_line(Some(n)).state;
    assert_eq!(steps_line(None).state, LineState::NotKnown);
    let same = of(&list("5.0000"), &list("5.0000"));
    assert_eq!(state(&same), LineState::Good);
    let unread = of(&list("x"), &list("1.0000"));
    assert_eq!(state(&unread), LineState::NotKnown);
    let mut older = same.clone();
    older.today.not_todays = Some("published 2026-12-23".to_owned());
    assert_eq!(state(&older), LineState::NotKnown, "the same list twice");
    let mut apart = same;
    apart.today.steps = BTreeMap::from([("NSE OPTSTK NEW".to_owned(), BTreeSet::from([1]))]);
    assert_eq!(state(&apart), LineState::NotKnown, "nothing was compared");
}
