//! Tests for `coverage_names`.

use proptest::prelude::*;

use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::{OptionLeg, build_isin_index, join_constituents};

use super::*;

const RELIANCE: &str = "INE002A01018";
const INFOSYS: &str = "INE009A01021";
const HDFC_BANK: &str = "INE040A01034";

fn row(id: u64, isin: &str, ticker: &str, series: &str) -> MasterRow {
    MasterRow {
        security_id: id,
        isin: isin.to_owned(),
        symbol_name: format!("{ticker} LTD"),
        exch_id: "NSE".to_owned(),
        segment: "E".to_owned(),
        series: series.to_owned(),
        class: InstrumentClass::Equity,
        expiry_ymd: 0,
        strike_paise: 0,
        option_leg: OptionLeg::None,
        underlying_symbol: ticker.to_owned(),
        lot_size: 1,
    }
}

fn option_on(id: u64, underlying: &str) -> MasterRow {
    MasterRow {
        segment: "D".to_owned(),
        class: InstrumentClass::StockOption,
        ..row(id, "", underlying, "")
    }
}

fn member(list: &str, symbol: &str, isin: &str) -> Constituent {
    Constituent {
        index_name: list.to_owned(),
        symbol: symbol.to_owned(),
        isin: isin.to_owned(),
    }
}

fn issues(master: &[MasterRow], rows: &[Constituent]) -> Vec<(String, String, String, bool)> {
    let outcome = join_constituents(rows, &build_isin_index(master));
    name_issues(master, &outcome, NTM_INDEX_NAME, None)
        .into_iter()
        .map(|i| (i.symbol, i.reason, i.detail, i.fno))
        .collect()
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "tv-coverage-names-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn test_lost_more_than_a_quarter_at_its_edges() {
    // Exactly a quarter is allowed; one more name is not.
    assert!(!lost_more_than_a_quarter(100, 75));
    assert!(lost_more_than_a_quarter(100, 74));
    assert!(!lost_more_than_a_quarter(0, 0));
    assert!(!lost_more_than_a_quarter(0, 500));
    assert!(!lost_more_than_a_quarter(500, 750));
    assert!(lost_more_than_a_quarter(1, 0));
    assert!(lost_more_than_a_quarter(usize::MAX, 0));
}

#[test]
fn test_judge_lists_names_every_expected_list() {
    let counts: BTreeMap<String, usize> = [("A", 50), ("B", 30), ("D", 9)]
        .map(|(n, c)| (n.to_owned(), c))
        .into();
    let last: BTreeMap<String, usize> = [("A", 50), ("B", 50), ("C", 10)]
        .map(|(n, c)| (n.to_owned(), c))
        .into();
    let got: Vec<(String, ListState)> =
        judge_lists(["A", "B", "C", "D"].into_iter(), &counts, &last)
            .into_iter()
            .map(|l| (l.name, l.state))
            .collect();
    assert_eq!(
        got,
        vec![
            ("A".to_owned(), ListState::Ok),
            ("B".to_owned(), ListState::Short),
            ("C".to_owned(), ListState::Missing),
            ("D".to_owned(), ListState::NoHistory),
        ]
    );
    assert_eq!(ListState::Short.as_str(), "short");
}

#[test]
fn test_isin_check_digit_ok_on_real_and_broken_isins() {
    for good in [RELIANCE, INFOSYS, HDFC_BANK, "US0378331005"] {
        assert!(isin_check_digit_ok(good), "{good}");
    }
    for bad in [
        "INE002A01081", // two digits swapped
        "INE002A01019",
        "ine002a01018",
        "INE002A0101",
        "INE002A010188",
        "1NE002A01018",
        "INE002A0101X",
        "INE002A-1018",
        "",
    ] {
        assert!(!isin_check_digit_ok(bad), "{bad}");
    }
}

#[test]
fn test_name_issues_gives_every_reason_once_and_keeps_the_match() {
    let master = [
        row(1, RELIANCE, "RELIANCE", "EQ"),
        row(2, INFOSYS, "INFY", "EQ"),
        row(3, HDFC_BANK, "HDFCBANK", "BE"),
        row(4, "INE000000001", "TWICE", "EQ"),
        row(5, "INE000000001", "TWICE2", "EQ"),
        row(6, "INE000000009", "OUTSIDE", "EQ"),
        option_on(100, "RELIANCE"),
        option_on(101, "OUTSIDE"),
        option_on(102, "GHOST"),
        option_on(103, "011NSETEST"),
    ];
    let ntm = NTM_INDEX_NAME;
    let rows = [
        member(ntm, "RELIANCE", RELIANCE),
        member(ntm, "INFOSYSOLD", INFOSYS),
        member("Nifty 50", "INFOSYSOLD", INFOSYS),
        member(ntm, "HDFCBANK", HDFC_BANK),
        member(ntm, "TWICE", "INE000000001"),
        member(ntm, "BLANK", ""),
        member(ntm, "TYPO", "INE002A01081"),
        member(ntm, "ABSENT", "US0378331005"),
    ];
    let text = |s: &str| s.to_owned();
    assert_eq!(
        issues(&master, &rows),
        vec![
            (text("ABSENT"), text("not_in_dhan_file"), text(""), false),
            (text("BLANK"), text("no_isin"), text(""), false),
            (text("GHOST"), text("fno_has_no_equity_row"), text(""), true),
            (text("HDFCBANK"), text("other_series"), text("BE"), false),
            (
                text("INFOSYSOLD"),
                text("symbol_differs"),
                text("INFY"),
                false
            ),
            (
                text("OUTSIDE"),
                text("fno_not_in_spot_list"),
                text(ntm),
                true
            ),
            (text("TWICE"), text("isin_on_two_rows"), text(""), false),
            (text("TYPO"), text("isin_typo"), text(""), false),
        ]
    );
    // The renamed stock still resolves.
    let outcome = join_constituents(&rows, &build_isin_index(&master));
    assert!(
        outcome
            .resolved
            .iter()
            .any(|r| r.security_id == 2 && r.exchange_segment == ExchangeSegment::NseEquity)
    );
}

#[test]
fn test_name_issues_says_nothing_about_the_spot_list_when_it_never_came() {
    let master = [
        row(1, RELIANCE, "RELIANCE", "EQ"),
        option_on(100, "RELIANCE"),
    ];
    assert!(issues(&master, &[]).is_empty());
}

#[test]
fn test_needs_attention_and_new_today_come_from_the_day_before() {
    let master = [row(1, RELIANCE, "RELIANCE", "EQ")];
    let rows = [
        member("Nifty 50", "OLD", "US0378331005"),
        member("Nifty 50", "NEW", INFOSYS),
    ];
    let outcome = join_constituents(&rows, &build_isin_index(&master));
    let first = name_issues(&master, &outcome, NTM_INDEX_NAME, None);
    assert!(
        first
            .iter()
            .all(|i| i.new_today.is_none() && !i.needs_attention())
    );
    let yesterday = NamesRecord {
        issues: first.into_iter().filter(|i| i.symbol == "OLD").collect(),
        names_checked: true,
        ..NamesRecord::default()
    };
    let second = name_issues(&master, &outcome, NTM_INDEX_NAME, Some(&yesterday));
    let flagged: Vec<(&str, bool)> = second
        .iter()
        .map(|i| (i.symbol.as_str(), i.needs_attention()))
        .collect();
    assert_eq!(flagged, vec![("NEW", true), ("OLD", false)]);
}

/// Regression (2026-12-24): a list sent once with every row twice raised the
/// last good count, so the next normal days read short; a cut list sent twice
/// read whole.
#[test]
fn test_check_lists_counts_a_repeated_row_once() {
    let dir = TempDir::new("repeats");
    let base = &dir.0;
    let full = [
        member(NTM_INDEX_NAME, "S0", RELIANCE),
        member(NTM_INDEX_NAME, "S1", INFOSYS),
        member(NTM_INDEX_NAME, "S2", HDFC_BANK),
        // No ISIN: told apart by symbol.
        member(NTM_INDEX_NAME, "S3", ""),
        member(NTM_INDEX_NAME, "S4", ""),
    ];
    let verdict = |day: u32, rows: &[Constituent]| {
        check_lists_in(base, &format!("2026-12-{day}"), &mut rows.to_vec(), false);
        read_in(base, NaiveDate::from_ymd_opt(2026, 12, day).expect("date"))
            .expect("read")
            .expect("written")
            .lists
            .into_iter()
            .find(|l| l.name == NTM_INDEX_NAME)
            .expect("the spot list is always judged")
    };
    let doubled = verdict(21, &[full.clone(), full.clone()].concat());
    assert_eq!(doubled.count, 5);
    let clean = verdict(22, &full);
    assert_eq!((clean.count, clean.last_good), (5, 5));
    assert_eq!(
        clean.state,
        ListState::Ok,
        "a normal day after a doubled one"
    );
    let cut = &full[..3];
    let cut_and_doubled = verdict(23, &[cut, cut].concat());
    assert_eq!(cut_and_doubled.count, 3);
    assert_eq!(cut_and_doubled.state, ListState::Short);
    // The same stock on two lists counts on both.
    let two = [full[0].clone(), member("NIFTY 50", "S0", RELIANCE)];
    assert!(names_per_list(&two).values().all(|n| *n == 1));
    assert_eq!(names_per_list(&two).len(), 2);
}

/// Day one is only recorded; day two arrives cut to half: named, and topped up
/// only when the switch is on. The cut count does not become the new normal.
#[test]
fn test_check_lists_and_check_names_across_days() {
    let dir = TempDir::new("days");
    let base = &dir.0;
    let isins = [RELIANCE, INFOSYS, HDFC_BANK, "US0378331005"];
    let full: Vec<Constituent> = isins
        .iter()
        .enumerate()
        .map(|(n, isin)| member(NTM_INDEX_NAME, &format!("S{n}"), isin))
        .collect();
    let mut rows = full.clone();
    check_lists_in(base, "2026-12-22", &mut rows, true);
    assert_eq!(rows, full, "nothing to compare with, nothing added");
    let verdict = |day: u32| {
        read_in(base, NaiveDate::from_ymd_opt(2026, 12, day).expect("date"))
            .expect("read")
            .expect("written")
            .lists
            .into_iter()
            .find(|l| l.name == NTM_INDEX_NAME)
            .expect("the spot list is always judged")
    };
    assert_eq!(verdict(22).state, ListState::NoHistory);

    // The last good day's spot file, as the build writes it.
    let mappings: Vec<serde_json::Value> = full
        .iter()
        .map(|c| {
            serde_json::json!({
                "index_name": c.index_name, "symbol": c.symbol, "isin": c.isin,
                "security_id": 1, "exchange_segment": 1,
            })
        })
        .collect();
    std::fs::write(
        base.join("dhan-ntm-spot-2026-12-22.json"),
        serde_json::json!({ "mappings": mappings }).to_string(),
    )
    .expect("write spot file");

    let mut rows = full[..2].to_vec();
    check_lists_in(base, "2026-12-23", &mut rows, false);
    assert_eq!(rows.len(), 2, "off: the cut list is used as it came");
    assert_eq!(verdict(23).state, ListState::Short);
    let topped_up = |date: &str| spot_list_was_topped_up(base, date).expect("read");
    assert!(!topped_up("2026-12-22") && !topped_up("2026-12-23"));

    // Still judged against the full list the day after, not the cut one.
    let mut rows = full[..2].to_vec();
    check_lists_in(base, "2026-12-24", &mut rows, true);
    assert_eq!(verdict(24).last_good, 4);
    assert_eq!(verdict(24).count, 2, "the file keeps what really arrived");
    assert_eq!(rows.len(), 4, "on: the two missing names are back");
    assert!(topped_up("2026-12-24"));
    let mut rows = Vec::new();
    check_lists_in(base, "2026-12-24", &mut rows, true);
    assert_eq!(verdict(24).state, ListState::Missing);
    assert_eq!(
        rows.len(),
        4,
        "a list that never came is filled the same way"
    );

    // The names land in the same file and keep the lists.
    let master = [row(1, RELIANCE, "S0", "EQ")];
    let outcome = join_constituents(&full, &build_isin_index(&master));
    check_names_in(base, "2026-12-24", &master, &outcome);
    let day = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
    let record = read_in(base, day).expect("read").expect("written");
    assert!(record.names_checked && !record.lists.is_empty());
    assert!(record.spot_topped_up && record.spot_list_as_used().is_none());
    assert_eq!(record.issues.len(), 3);

    // A date that is not one writes nothing.
    check_names_in(base, "today", &master, &outcome);
    assert_eq!(dated_files(base, FILE_PREFIX, FILE_SUFFIX).len(), 3);
}

/// An 11:00 restart builds the day again and gets a cut Nifty Total Market
/// list, then none, and no Nifty 50 list either. The morning's names and
/// verdicts stay; until 2026-12-24 the cut list replaced the whole one.
#[test]
fn test_regression_a_worse_rebuild_keeps_this_mornings_lists() {
    let dir = TempDir::new("rebuild");
    let base = &dir.0;
    let date = "2026-12-24";
    let day = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
    let isins = [RELIANCE, INFOSYS, HDFC_BANK, "US0378331005"];
    let of = |list: &str| -> Vec<Constituent> {
        (0..)
            .zip(isins)
            .map(|(n, isin)| member(list, &format!("S{n}"), isin))
            .collect()
    };
    let spot_list = of(NTM_INDEX_NAME);
    let state = |record: &NamesRecord, name: &str| {
        let list = record.lists.iter().find(|l| l.name == name);
        list.map(|l| (l.state, l.count)).expect("judged")
    };
    let build = |mut rows: Vec<Constituent>| {
        check_lists_in(base, date, &mut rows, false);
        let record = read_in(base, day).expect("read").expect("written");
        rows.retain(|r| r.index_name == NTM_INDEX_NAME);
        (rows, record)
    };
    let (_, first) = build([spot_list.clone(), of("Nifty 50")].concat());
    let whole = (ListState::NoHistory, 4);
    assert_eq!(state(&first, NTM_INDEX_NAME), whole);
    assert!(!first.spot_topped_up);

    // Its spot file could not be written: nothing to keep the names from, so
    // the cut list is called cut.
    let (rows, cut) = build(spot_list[..2].to_vec());
    assert_eq!(rows.len(), 2);
    assert_eq!(state(&cut, NTM_INDEX_NAME).1, 2);
    assert_eq!(state(&cut, "Nifty 50"), whole, "another list needs no file");

    // The usual morning: verdict and spot file are there.
    build([spot_list.clone(), of("Nifty 50")].concat());
    let mappings: Vec<serde_json::Value> = spot_list
        .iter()
        .map(
            |c| serde_json::json!({"index_name": c.index_name, "symbol": c.symbol, "isin": c.isin}),
        )
        .collect();
    let file = serde_json::json!({ "mappings": mappings }).to_string();
    std::fs::write(base.join(format!("dhan-ntm-spot-{date}.json")), file).expect("spot file");
    for kept in [2, 0] {
        let (rows, record) = build(spot_list[..kept].to_vec());
        assert_eq!(rows, spot_list, "{kept} arrived");
        assert_eq!(state(&record, NTM_INDEX_NAME), whole);
        assert_eq!(state(&record, "Nifty 50"), whole);
        // The names are this morning's, not this download's.
        assert!(record.spot_topped_up);
    }
    // A whole list again is simply taken.
    let (_, again) = build(spot_list.clone());
    assert!(!again.spot_topped_up);
}

/// The list the stocks are taken from is judged by itself: another index's
/// cut list, or a list filled again from an earlier day, gives no answer.
#[test]
fn test_spot_list_as_used_answers_for_the_spot_list_only() {
    let list = |name: &str, state| ListVerdict {
        name: name.to_owned(),
        count: 1,
        last_good: 1,
        state,
    };
    let mut record = NamesRecord::default();
    assert_eq!(record.spot_list_as_used(), None, "no list judged");
    record.lists = vec![list("Nifty 50", ListState::Short)];
    assert_eq!(record.spot_list_as_used(), None, "another index");
    for state in [ListState::Ok, ListState::Short, ListState::Missing] {
        record.lists = vec![
            list("Nifty 50", ListState::NoHistory),
            list(NTM_INDEX_NAME, state),
        ];
        record.spot_topped_up = false;
        assert_eq!(record.spot_list_as_used(), Some(state));
        record.spot_topped_up = true;
        assert_eq!(record.spot_list_as_used(), None, "filled again");
    }
}

#[test]
fn test_spot_list_was_topped_up_reads_that_days_file() {
    let dir = TempDir::new("topped");
    let asked = |date: &str| spot_list_was_topped_up(&dir.0, date);
    assert!(!asked("2026-12-24").expect("no file is no"));
    assert!(!asked("today").expect("not a date is no"));
    let day = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
    let mut record = NamesRecord {
        spot_topped_up: true,
        ..NamesRecord::default()
    };
    save_in(&dir.0, day, &record);
    assert!(asked("2026-12-24").expect("read"));
    assert!(!asked("2026-12-23").expect("another day"));
    record.spot_topped_up = false;
    save_in(&dir.0, day, &record);
    assert!(!asked("2026-12-24").expect("read"));
    // A file that cannot be read is an error, never "no".
    std::fs::write(dir.0.join("coverage-names-2026-12-24.json"), "{").expect("write");
    assert!(asked("2026-12-24").is_err());
}

#[test]
fn test_read_names_record_refuses_a_broken_file() {
    let dir = TempDir::new("broken");
    let day = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
    assert_eq!(read_in(&dir.0, day).expect("absent"), None);
    std::fs::write(dir.0.join("coverage-names-2026-12-24.json"), "{").expect("write");
    assert!(read_in(&dir.0, day).is_err());
    // The public reader: no such day beside the test binary.
    let never = NaiveDate::from_ymd_opt(1999, 1, 1).expect("date");
    assert_eq!(read_names_record(never).expect("absent"), None);
}

proptest! {
    /// The integer rule is exactly "more than 25% lost", for any counts.
    #[test]
    fn proptest_lost_more_than_a_quarter_matches_the_fraction(
        before in 0_usize..5_000,
        now in 0_usize..5_000,
    ) {
        let lost = before.saturating_sub(now);
        let expected = before > 0 && (lost as f64) / (before as f64) > 0.25;
        prop_assert_eq!(lost_more_than_a_quarter(before, now), expected);
    }

    /// For any ten-character body there is exactly one good check digit, and
    /// any text at all is judged without a panic.
    #[test]
    fn proptest_isin_check_digit_ok_accepts_exactly_one_digit(
        body in "[A-Z]{2}[A-Z0-9]{9}",
        noise in ".{0,16}",
    ) {
        let good = (0..10).filter(|d| isin_check_digit_ok(&format!("{body}{d}"))).count();
        prop_assert_eq!(good, 1);
        let _judged = isin_check_digit_ok(&noise);
    }

    /// Topping up only ever adds names, each once, and nothing already there.
    #[test]
    fn proptest_members_to_add_only_adds_what_is_missing(
        earlier in proptest::collection::btree_set(0_u32..30, 0..30),
        today in proptest::collection::btree_set(0_u32..30, 0..30),
    ) {
        let old: Vec<SpotMember> = earlier.iter().map(|n| SpotMember {
            index_name: NTM_INDEX_NAME.to_owned(),
            symbol: format!("S{n}"),
            isin: format!("ISIN{n}"),
        }).collect();
        let now: Vec<Constituent> =
            today.iter().map(|n| member(NTM_INDEX_NAME, "S", &format!("isin{n}"))).collect();
        let added: Vec<String> =
            members_to_add(&old, NTM_INDEX_NAME, &now).into_iter().map(|c| c.isin).collect();
        let expected: Vec<String> =
            earlier.difference(&today).map(|n| format!("ISIN{n}")).collect();
        prop_assert_eq!(added, expected);
    }
}
