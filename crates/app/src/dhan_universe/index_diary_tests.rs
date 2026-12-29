//! Tests for the index diary's decisions.

use super::*;
use proptest::prelude::*;
use tickvault_core::instrument::master_csv::{ResolvedConstituent, Unresolved, UnresolvedReason};

const BANK: &str = "Nifty Bank";
const FIFTY: &str = "Nifty 50";
const FIN_25_50: &str = "Nifty Financial Services 25/50";

fn member(isin: &str, symbol: &str) -> Member {
    Member {
        isin: isin.to_owned(),
        symbol: symbol.to_owned(),
        security_id: Some(7),
    }
}

fn members(rows: &[(&str, &str)]) -> Members {
    rows.iter()
        .map(|(isin, symbol)| (member_key(isin, symbol), member(isin, symbol)))
        .collect()
}

/// `n` members `I0/S0 .. `, less the first `gone`.
fn numbered(n: usize, gone: usize) -> Members {
    (gone..n)
        .map(|i| {
            (
                format!("I{i:03}"),
                member(&format!("I{i:03}"), &format!("S{i}")),
            )
        })
        .collect()
}

fn day(lists: &[(&str, Members)]) -> Lists {
    lists
        .iter()
        .map(|(n, m)| ((*n).to_owned(), m.clone()))
        .collect()
}

fn started(name: &str, date: &str, m: Members) -> DiaryState {
    process_day(&DiaryState::empty(), date, day(&[(name, m)]), &[name]).state
}

fn kinds(out: &DayOutcome) -> Vec<(MembershipChange, &str)> {
    out.entries
        .iter()
        .map(|e| (e.change, e.member_key.as_str()))
        .collect()
}

#[test]
fn test_process_day_first_list_is_the_starting_membership() {
    let out = process_day(
        &DiaryState::empty(),
        "2026-11-05",
        day(&[(BANK, members(&[("I1", "A"), ("", "NOISIN")]))]),
        &[BANK],
    );
    assert_eq!(
        kinds(&out),
        [
            (MembershipChange::Start, "I1"),
            (MembershipChange::Start, "SYMBOL:NOISIN")
        ]
    );
    assert!(out.entries.iter().all(|e| e.compared_with.is_empty()));
    assert_eq!(out.state.last_date, "2026-11-05");
}

#[test]
fn test_process_day_records_a_swap_as_one_joined_and_one_left() {
    let s = started(BANK, "2026-11-05", members(&[("I1", "A"), ("I2", "B")]));
    let out = process_day(
        &s,
        "2026-11-06",
        day(&[(BANK, members(&[("I2", "B"), ("I3", "C")]))]),
        &[BANK],
    );
    assert_eq!(
        kinds(&out),
        [
            (MembershipChange::Joined, "I3"),
            (MembershipChange::Left, "I1")
        ]
    );
    assert!(out.entries.iter().all(|e| e.compared_with == "2026-11-05"));
}

#[test]
fn test_regression_a_missing_list_is_not_everybody_leaving() {
    let s = started(BANK, "2026-11-05", numbered(12, 0));
    let out = process_day(&s, "2026-11-06", Lists::new(), &[BANK]);
    assert_eq!(kinds(&out), [(MembershipChange::ListMissing, "-")]);
    assert_eq!(out.missing, [BANK]);
    assert_eq!(out.state.indices, s.indices, "nobody left");
    // It is back the day after, with one real change.
    let mut back = numbered(12, 1);
    back.insert("J1".into(), member("J1", "NEW"));
    let out = process_day(&out.state, "2026-11-07", day(&[(BANK, back)]), &[BANK]);
    assert_eq!(
        kinds(&out),
        [
            (MembershipChange::Joined, "J1"),
            (MembershipChange::Left, "I000")
        ]
    );
    assert_eq!(out.entries[0].compared_with, "2026-11-05");
}

#[test]
fn test_a_new_ticker_is_a_rename_and_a_new_isin_is_not_a_departure() {
    let s = started(
        FIFTY,
        "2026-11-05",
        members(&[("I1", "OLD"), ("I2", "SPLIT")]),
    );
    let out = process_day(
        &s,
        "2026-11-06",
        day(&[(FIFTY, members(&[("I1", "NEW"), ("I9", "SPLIT")]))]),
        &[FIFTY],
    );
    assert_eq!(
        kinds(&out),
        [
            (MembershipChange::Renamed, "I1"),
            (MembershipChange::IsinChanged, "I9"),
            (MembershipChange::IsinReplaced, "I2")
        ]
    );
    assert_eq!(out.entries[0].other_symbol, "OLD");
    assert_eq!(out.entries[1].other_isin, "I2");
    assert_eq!(out.entries[2].other_isin, "I9");
}

#[test]
fn test_a_blank_isin_cell_keeps_the_known_isin() {
    let s = started(FIFTY, "2026-11-05", members(&[("I1", "A"), ("I2", "B")]));
    let out = process_day(
        &s,
        "2026-11-06",
        day(&[(FIFTY, members(&[("", "A"), ("I2", "B")]))]),
        &[FIFTY],
    );
    assert!(out.entries.is_empty(), "{:?}", out.entries);
    assert!(out.state.indices[FIFTY].members.contains_key("I1"));
}

#[test]
fn test_a_short_list_is_held_until_a_second_day_confirms_it() {
    let s = started(FIFTY, "2026-11-05", numbered(50, 0));
    let short = numbered(50, 20);
    let first = process_day(&s, "2026-11-06", day(&[(FIFTY, short.clone())]), &[FIFTY]);
    assert_eq!(kinds(&first), [(MembershipChange::ListHeld, "-")]);
    assert_eq!(first.held, [FIFTY]);

    // The same day again (a restart) does not confirm it.
    let again = process_day(
        &first.state,
        "2026-11-06",
        day(&[(FIFTY, short.clone())]),
        &[FIFTY],
    );
    assert_eq!(again.held, [FIFTY]);

    // Back to full size: it was a bad file and nobody left.
    let good = process_day(
        &first.state,
        "2026-11-07",
        day(&[(FIFTY, numbered(50, 0))]),
        &[FIFTY],
    );
    assert!(good.entries.is_empty());
    assert_eq!(good.state.indices[FIFTY].held, None);

    // Still short on a later day: believed, under the day it first showed.
    let confirmed = process_day(&first.state, "2026-11-09", day(&[(FIFTY, short)]), &[FIFTY]);
    assert_eq!(confirmed.entries.len(), 20);
    assert!(
        confirmed
            .entries
            .iter()
            .all(|e| e.change == MembershipChange::Left && e.date == "2026-11-06")
    );
}

#[test]
fn test_a_different_short_list_starts_the_wait_again() {
    let s = started(FIFTY, "2026-11-05", numbered(50, 0));
    let a = process_day(
        &s,
        "2026-11-06",
        day(&[(FIFTY, numbered(50, 20))]),
        &[FIFTY],
    );
    let b = process_day(
        &a.state,
        "2026-11-07",
        day(&[(FIFTY, numbered(50, 30))]),
        &[FIFTY],
    );
    assert_eq!(b.held, [FIFTY]);
    let held = b.state.indices[FIFTY].held.as_ref();
    assert_eq!(held.map(|h| h.first_seen.as_str()), Some("2026-11-07"));
}

#[test]
fn test_a_small_index_may_lose_one_member() {
    let s = started(BANK, "2026-11-05", numbered(5, 0));
    let one = process_day(&s, "2026-11-06", day(&[(BANK, numbered(5, 1))]), &[BANK]);
    assert_eq!(kinds(&one), [(MembershipChange::Left, "I000")]);
    let two = process_day(&s, "2026-11-06", day(&[(BANK, numbered(5, 2))]), &[BANK]);
    assert_eq!(two.held, [BANK]);
}

#[test]
fn test_reading_the_same_day_twice_adds_nothing_but_takes_a_late_list() {
    let s = started(BANK, "2026-11-05", numbered(12, 0));
    let out = process_day(
        &s,
        "2026-11-05",
        day(&[(BANK, numbered(12, 12)), (FIFTY, numbered(3, 0))]),
        &[BANK, FIFTY],
    );
    assert!(out.entries.iter().all(|e| e.index_name == FIFTY));
    assert_eq!(out.entries.len(), 3);
    let missing_later = process_day(&s, "2026-11-05", Lists::new(), &[BANK]);
    assert!(
        missing_later.missing.is_empty(),
        "the morning's list is already in the diary"
    );
}

#[test]
fn test_lists_to_hold_names_only_the_short_ones() {
    let mut s = started(FIFTY, "2026-11-05", numbered(50, 0));
    s.indices
        .extend(started(BANK, "2026-11-05", numbered(12, 0)).indices);
    let lists = day(&[
        (FIFTY, numbered(50, 20)),
        (BANK, numbered(12, 1)),
        ("Nifty IT", numbered(3, 0)),
    ]);
    assert_eq!(
        lists_to_hold(&s, &lists, "2026-11-06"),
        BTreeSet::from([FIFTY.to_owned()])
    );
    assert!(
        lists_to_hold(&s, &lists, "2026-11-05").is_empty(),
        "a second build of a recorded day marks nobody anyway"
    );
}

fn unresolved(index: &str, symbol: &str, isin: &str, reason: UnresolvedReason) -> Unresolved {
    Unresolved {
        index_name: index.to_owned(),
        symbol: symbol.to_owned(),
        isin: isin.to_owned(),
        reason,
    }
}

fn sample_outcome() -> JoinOutcome {
    let resolved = |index: &str, symbol: &str, isin: &str, security_id| ResolvedConstituent {
        index_name: index.to_owned(),
        symbol: symbol.to_owned(),
        isin: isin.to_owned(),
        security_id,
        exchange_segment: ExchangeSegment::NseEquity,
        via_isin: true,
    };
    JoinOutcome {
        resolved: vec![
            resolved(FIFTY, "RELIANCE", "INE002A01018", 2885),
            resolved(BANK, "HDFCBANK", "INE040A01034", 1333),
        ],
        unresolved: vec![
            unresolved(
                FIFTY,
                "M&M",
                "INE101A01026",
                UnresolvedReason::IsinNotInMaster,
            ),
            unresolved(FIN_25_50, "NOISIN", "", UnresolvedReason::NoIsin),
            unresolved(
                FIN_25_50,
                "BAJAJ-AUTO",
                "INE917I01010",
                UnresolvedReason::SymbolMismatch {
                    master: "X (Y) Z".to_owned(),
                    listed: "BAJAJ-AUTO".to_owned(),
                },
            ),
        ],
        symbol_fallbacks: Vec::new(),
    }
}

#[test]
fn test_expiry_scope_keeps_unmatched_stocks_and_leaves_out_held_lists() {
    let scope = expiry_scope(&sample_outcome(), &BTreeSet::from([BANK.to_owned()]));
    assert_eq!(scope.lists, [FIFTY, FIN_25_50]);
    let kept: Vec<(&str, ListedBy, &str)> = scope
        .listed_unmatched
        .iter()
        .map(|u| (u.index_name.as_str(), u.by, u.value.as_str()))
        .collect();
    assert_eq!(
        kept,
        [
            (FIFTY, ListedBy::Isin, "INE101A01026"),
            (FIFTY, ListedBy::Symbol, "M&M"),
            (FIN_25_50, ListedBy::Symbol, "NOISIN"),
            (FIN_25_50, ListedBy::Isin, "INE917I01010"),
            (FIN_25_50, ListedBy::Symbol, "BAJAJ-AUTO"),
        ]
    );
}

#[test]
fn test_expiry_scope_leaves_out_a_list_with_a_nameless_row() {
    let mut outcome = sample_outcome();
    outcome
        .unresolved
        .push(unresolved(FIFTY, "", "", UnresolvedReason::NoIsin));
    let scope = expiry_scope(&outcome, &BTreeSet::new());
    assert_eq!(scope.lists, [BANK, FIN_25_50]);
    assert!(scope.listed_unmatched.iter().all(|u| u.index_name != FIFTY));
}

#[test]
fn test_member_key_is_the_isin_or_the_ticker() {
    assert_eq!(member_key("INE1", "A"), "INE1");
    assert_eq!(member_key("", "A"), "SYMBOL:A");
}

#[test]
fn test_lists_from_outcome_keeps_unmatched_stocks_as_members() {
    let lists = lists_from_outcome(&sample_outcome());
    assert_eq!(lists.len(), 3);
    assert_eq!(lists[FIFTY]["INE002A01018"].security_id, Some(2885));
    assert_eq!(lists[FIFTY]["INE101A01026"].security_id, None);
    assert!(lists[FIN_25_50].contains_key("SYMBOL:NOISIN"));
}

/// The diary reads text another function writes, so this goes through the real
/// writer: a change to the file's shape must fail here, not in the morning.
#[test]
fn test_parse_mapping_file_reads_what_the_real_writer_wrote() {
    let dir = std::env::temp_dir().join(format!("tv-index-diary-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let outcome = sample_outcome();
    let index = tickvault_core::instrument::master_csv::build_isin_index(&[]);
    drop(
        crate::dhan_universe::write_broad_mapping(
            &dir,
            "2026-11-06",
            &[],
            &index,
            &outcome,
            chrono::Utc::now(),
            None,
        )
        .expect("mapping written"),
    );
    let bytes = std::fs::read(dir.join("dhan-nse-mapping-2026-11-06.json")).expect("read");
    let _ = std::fs::remove_dir_all(&dir);
    let known = [FIFTY, BANK, FIN_25_50, "Nifty Financial Services 25"];
    assert_eq!(
        parse_mapping_file(&bytes, "2026-11-06", &known).expect("parses"),
        lists_from_outcome(&outcome)
    );
    assert!(
        parse_mapping_file(&bytes, "2026-11-07", &known).is_err(),
        "a file of another day is refused"
    );
}

#[test]
fn test_parse_mapping_file_refuses_what_it_cannot_read() {
    let file = |unresolved: usize, detail: &str, segment: u8| {
        format!(
            r#"{{"trading_date_ist":"2026-11-06","unresolved":{unresolved},
                "unresolved_detail":[{detail}],"mappings":[{{"index_name":"Nifty 50",
                "symbol":"A","isin":"I1","security_id":1,"exchange_segment":{segment}}},
                {{"index_name":"NSE_INDEX","symbol":"NIFTY","isin":"","security_id":13,
                "exchange_segment":0}}]}}"#
        )
    };
    let read = |body: &str| parse_mapping_file(body.as_bytes(), "2026-11-06", &[FIFTY]);
    let ok = read(&file(1, r#""Nifty 50/B (I2) IsinNotInMaster""#, 1)).expect("reads");
    assert_eq!(ok.len(), 1, "the index rows are not a list");
    assert_eq!(ok[FIFTY].len(), 2);
    assert!(read(&file(2, r#""Nifty 50/B (I2) NoIsin""#, 1)).is_err());
    assert!(read(&file(1, r#""Nifty Unknown/B (I2) NoIsin""#, 1)).is_err());
    assert!(read(&file(1, r#""Nifty 50/B""#, 1)).is_err());
    assert!(read(&file(0, "", 2)).is_err());
    assert!(read("{").is_err());
}

#[test]
fn test_parse_mapping_file_skips_bse_index_sensex_and_rejects_bse_equity() {
    let valid_with_sensex = r#"{
        "trading_date_ist": "2026-11-06",
        "unresolved": 0,
        "unresolved_detail": [],
        "mappings": [
            {"index_name": "Nifty 50", "symbol": "RELIANCE", "isin": "INE002A01018", "security_id": 2885, "exchange_segment": 1},
            {"index_name": "NSE_INDEX", "symbol": "NIFTY", "isin": "", "security_id": 13, "exchange_segment": 0},
            {"index_name": "BSE_INDEX", "symbol": "SENSEX", "isin": "", "security_id": 51, "exchange_segment": 0}
        ]
    }"#;
    let parsed = parse_mapping_file(valid_with_sensex.as_bytes(), "2026-11-06", &[FIFTY])
        .expect("BSE_INDEX SENSEX row must be skipped cleanly");
    assert_eq!(
        parsed.len(),
        1,
        "neither NSE_INDEX nor BSE_INDEX may pollute constituent lists"
    );
    assert!(!parsed.contains_key("BSE_INDEX"));
    assert!(!parsed.contains_key("NSE_INDEX"));
    assert_eq!(parsed[FIFTY].len(), 1);
    assert!(parsed[FIFTY].contains_key("INE002A01018"));

    // Non-index BSE equity row (exchange_segment = 4) must still fail closed.
    let invalid_bse_equity = r#"{
        "trading_date_ist": "2026-11-06",
        "unresolved": 0,
        "unresolved_detail": [],
        "mappings": [
            {"index_name": "Nifty 50", "symbol": "RELIANCE", "isin": "INE002A01018", "security_id": 2885, "exchange_segment": 1},
            {"index_name": "BSE Sensex", "symbol": "RELIANCE", "isin": "INE002A01018", "security_id": 500325, "exchange_segment": 4}
        ]
    }"#;
    assert!(
        parse_mapping_file(invalid_bse_equity.as_bytes(), "2026-11-06", &[FIFTY]).is_err(),
        "a non-index BSE equity row must fail segment validation"
    );
}

#[test]
fn test_parse_mapping_file_rejects_index_rows_with_non_idx_i_segment() {
    let make_body = |index_name: &str, symbol: &str, segment: u8| {
        format!(
            r#"{{
                "trading_date_ist": "2026-11-06",
                "unresolved": 0,
                "unresolved_detail": [],
                "mappings": [
                    {{"index_name": "Nifty 50", "symbol": "RELIANCE", "isin": "INE002A01018", "security_id": 2885, "exchange_segment": 1}},
                    {{"index_name": "{index_name}", "symbol": "{symbol}", "isin": "", "security_id": 51, "exchange_segment": {segment}}}
                ]
            }}"#
        )
    };

    // Valid IDX_I (0) BSE_INDEX row is cleanly skipped.
    let ok = parse_mapping_file(
        make_body("BSE_INDEX", "SENSEX", ExchangeSegment::IdxI.binary_code()).as_bytes(),
        "2026-11-06",
        &[FIFTY],
    )
    .expect("BSE_INDEX with exchange_segment == 0 (IDX_I) must be skipped cleanly");
    assert_eq!(ok.len(), 1);
    assert!(!ok.contains_key("BSE_INDEX"));

    // Corrupted BSE_INDEX rows tagged with BSE equity (4), BSE F&O (8),
    // NSE equity (1), or NSE F&O (2) must fail closed.
    for bad_seg in [
        ExchangeSegment::NseEquity.binary_code(),
        ExchangeSegment::NseFno.binary_code(),
        ExchangeSegment::BseEquity.binary_code(),
        ExchangeSegment::BseFno.binary_code(),
    ] {
        assert!(
            parse_mapping_file(
                make_body("BSE_INDEX", "SENSEX", bad_seg).as_bytes(),
                "2026-11-06",
                &[FIFTY],
            )
            .is_err(),
            "BSE_INDEX with exchange_segment == {bad_seg} must fail closed"
        );
    }

    // Corrupted NSE_INDEX rows with non-IDX_I segments must also fail closed.
    for bad_seg in [
        ExchangeSegment::NseEquity.binary_code(),
        ExchangeSegment::NseFno.binary_code(),
        ExchangeSegment::BseEquity.binary_code(),
    ] {
        assert!(
            parse_mapping_file(
                make_body("NSE_INDEX", "NIFTY", bad_seg).as_bytes(),
                "2026-11-06",
                &[FIFTY],
            )
            .is_err(),
            "NSE_INDEX with exchange_segment == {bad_seg} must fail closed"
        );
    }
}

#[test]
fn test_diary_state_parse_round_trips_and_refuses_another_version() {
    let s = started(BANK, "2026-11-05", numbered(3, 0));
    let bytes = serde_json::to_vec(&s).expect("json");
    assert_eq!(DiaryState::parse(&bytes), Ok(s));
    let other = String::from_utf8(bytes)
        .expect("utf8")
        .replace("\"version\":1", "\"version\":2");
    assert!(DiaryState::parse(other.as_bytes()).is_err());
    assert!(DiaryState::parse(b"").is_err());
}

/// Reads the diary back the way the documented SQL does: the latest line of
/// each member decides.
fn members_from_diary(entries: &[DiaryEntry], index: &str) -> BTreeMap<String, String> {
    let mut lines: Vec<&DiaryEntry> = entries
        .iter()
        .filter(|e| e.index_name == index && e.member_key != LIST_ROW_MEMBER_KEY)
        .collect();
    lines.sort_by(|a, b| a.date.cmp(&b.date));
    let mut now = BTreeMap::new();
    for e in lines {
        match e.change {
            MembershipChange::Left | MembershipChange::IsinReplaced => {
                now.remove(&e.member_key);
            }
            _ => {
                now.insert(e.member_key.clone(), e.member.symbol.clone());
            }
        }
    }
    now
}

fn any_list() -> impl Strategy<Value = Option<Members>> {
    proptest::option::weighted(
        0.85,
        proptest::collection::vec((0_u8..14, 0_u8..14, any::<bool>()), 1..14).prop_map(|rows| {
            let mut lists = Lists::new();
            for (isin, symbol, blank) in rows {
                let isin = if blank {
                    String::new()
                } else {
                    format!("I{isin}")
                };
                add_member(&mut lists, BANK, member(&isin, &format!("S{symbol}")));
            }
            lists.remove(BANK).unwrap_or_default()
        }),
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Whatever the lists do (missing days, blank ISINs, swaps, renames, short
    /// lists), the diary read back always equals the last believed list, each
    /// member has at most one line per day, and reading a day twice changes
    /// nothing.
    #[test]
    fn proptest_diary_read_back_equals_the_last_believed_list(
        days in proptest::collection::vec(any_list(), 1..12),
    ) {
        let mut state = DiaryState::empty();
        let mut diary: Vec<DiaryEntry> = Vec::new();
        for (i, list) in days.into_iter().enumerate() {
            let date = format!("2026-11-{:02}", i + 1);
            let lists: Lists = list.map(|m| (BANK.to_owned(), m)).into_iter().collect();
            let arrived = !lists.is_empty();
            let short = !lists_to_hold(&state, &lists, &date).is_empty();
            let out = process_day(&state, &date, lists.clone(), &[BANK]);
            prop_assert_eq!(!out.held.is_empty(), short);
            prop_assert_eq!(out.missing.is_empty(), arrived);
            if !arrived || short {
                prop_assert!(out.entries.iter().all(|e| e.member_key == LIST_ROW_MEMBER_KEY));
            }
            let again = process_day(&out.state, &date, lists, &[BANK]);
            prop_assert!(again.entries.iter().all(|e| e.member_key == LIST_ROW_MEMBER_KEY));
            state = out.state;
            diary.extend(out.entries);
            if let Some(base) = state.indices.get(BANK) {
                let believed: BTreeMap<String, String> = base
                    .members
                    .iter()
                    .map(|(k, m)| (k.clone(), m.symbol.clone()))
                    .collect();
                prop_assert_eq!(members_from_diary(&diary, BANK), believed);
            }
        }
        // Without `change`: two lines of one member on one day would leave the
        // documented read-back to pick either.
        let mut keys: Vec<_> = diary
            .iter()
            .map(|e| (&e.date, &e.index_name, &e.member_key))
            .collect();
        let total = keys.len();
        keys.sort();
        keys.dedup();
        prop_assert_eq!(keys.len(), total, "two lines for one member on one day");
    }

    /// No text makes the reader panic or accept a file with an unread stock.
    #[test]
    fn proptest_parse_unmatched_never_panics(text in ".{0,60}") {
        let names = BTreeSet::from([FIFTY, FIN_25_50]);
        if let Some((name, m)) = parse_unmatched(&text, &names) {
            prop_assert!(text.starts_with(name));
            prop_assert!(!m.isin.is_empty() || !m.symbol.is_empty());
        }
        let _ = parse_mapping_file(text.as_bytes(), "2026-11-06", &[FIFTY]);
    }
}
