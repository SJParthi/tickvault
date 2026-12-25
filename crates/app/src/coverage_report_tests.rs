//! Tests for `coverage_report`.

use proptest::prelude::*;

use tickvault_common::types::ExchangeSegment;

use super::*;
use crate::coverage_names::{ListVerdict, NameIssue};

const OPEN: u32 = 33_300;
const EXPIRY: u32 = 20_261_229;

fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 24).expect("date")
}

fn fno(id: u64) -> CoverageKey {
    (id, ExchangeSegment::NseFno.binary_code())
}

fn eq(id: u64) -> CoverageKey {
    (id, EQUITY_SEGMENT)
}

fn contract(id: u64, class: &str, underlying: &str, strike: i64, leg: &str) -> ContractRow {
    ContractRow {
        i: id,
        x: "NSE".to_owned(),
        c: class.to_owned(),
        e: EXPIRY,
        s: strike,
        l: leg.to_owned(),
        u: underlying.to_owned(),
        z: 1,
    }
}

/// A whole two-sided chain, so the file's own expiry rule accepts it.
fn chain(first_id: u64, class: &str, underlying: &str) -> Vec<ContractRow> {
    (0..20_i64)
        .flat_map(|n| {
            let id = first_id + 2 * n.unsigned_abs();
            [
                contract(id, class, underlying, 100_000 + n * 1_000, "CE"),
                contract(id + 1, class, underlying, 100_000 + n * 1_000, "PE"),
            ]
        })
        .collect()
}

fn spot(id: u64, symbol: &str) -> SpotName {
    SpotName {
        key: eq(id),
        symbol: symbol.to_owned(),
    }
}

/// Owned inputs of a clean day; each test breaks one thing.
struct Day {
    contracts: Vec<ContractRow>,
    record: ContractDayRecord,
    spots: Vec<SpotName>,
    fno_spots: Vec<SpotName>,
    subscribed: HashMap<CoverageKey, u32>,
    candles: HashSet<CoverageKey>,
    packets: HashSet<CoverageKey>,
    names: NamesRecord,
}

impl Day {
    fn clean() -> Self {
        let mut contracts = chain(1_000, "OPTSTK", "RELIANCE");
        contracts.extend(chain(2_000, "OPTIDX", "NIFTY"));
        let mut record = ContractDayRecord::new(day());
        record.finished = true;
        for id in [1_000, 1_001, 2_000] {
            record.insert(
                fno(id),
                ContractEntry {
                    state: SentState::Sent,
                    first_secs: Some(33_000),
                },
            );
        }
        let spots = vec![spot(1, "RELIANCE"), spot(2, "INFY")];
        Self {
            contracts,
            record,
            fno_spots: vec![spot(1, "RELIANCE")],
            subscribed: spots.iter().map(|s| (s.key, 32_400)).collect(),
            candles: [fno(1_000), fno(2_000), eq(1), eq(2)].into(),
            packets: [fno(1_001)].into(),
            spots,
            names: NamesRecord {
                date_ist: "2026-12-24".to_owned(),
                names_checked: true,
                ..NamesRecord::default()
            },
        }
    }

    fn inputs(&self) -> CoverageInputs<'_> {
        CoverageInputs {
            day: day(),
            today_ymd: 20_261_224,
            open_secs: OPEN,
            contracts: Some(&self.contracts),
            record: Some(&self.record),
            spot_wanted: Some(&self.spots),
            fno_spots: Some(&self.fno_spots),
            spot_subscribed: Some(&self.subscribed),
            candles: Some(&self.candles),
            packets: Some(&self.packets),
            names: Some(&self.names),
        }
    }

    fn report(&self) -> CoverageReport {
        build_coverage(&self.inputs())
    }

    fn set(&mut self, id: u64, state: SentState, first_secs: Option<u32>) {
        self.record
            .insert(fno(id), ContractEntry { state, first_secs });
    }
}

fn states(report: &CoverageReport) -> Vec<(&str, &str)> {
    report
        .option_names
        .iter()
        .map(|n| (n.name.as_str(), n.state.as_str()))
        .collect()
}

#[test]
fn test_build_coverage_reads_clean_only_when_all_of_it_was_recorded() {
    let report = Day::clean().report();
    assert_eq!(report.gaps, Vec::<&str>::new());
    assert_eq!(report.verdict, CoverageVerdict::Clean);
    assert_eq!(report.options.chosen, 3);
    assert_eq!(report.options.subscribed, 3);
    assert_eq!(report.options.no_trade, 1);
    assert_eq!(report.options.missed(), 0);
    assert_eq!(report.spots.chosen, 2);
    assert!(report.option_names.is_empty() && report.spot_names.is_empty());
    assert!(report.without_options.is_empty() && report.fno_without_spot.is_empty());
}

/// Regression, 2026-12-24: strikes cut for lack of room were in no record, so
/// a day that left them out read CLEAN.
#[test]
fn test_regression_strikes_cut_for_room_are_never_clean() {
    let mut d = Day::clean();
    d.record.room = Some(RoomUse {
        strikes_each_side: Some(25),
        dropped: 0,
    });
    let whole = d.report();
    assert_eq!(whole.verdict, CoverageVerdict::Clean);
    assert!(!render_page(&whole, None).contains("lack of room"));
    for (kept, dropped, said) in [
        (Some(22), 0, "strikes cut to 22 each side for lack of room"),
        (None, 40, "contracts left out for lack of room"),
    ] {
        d.record.room = Some(RoomUse {
            strikes_each_side: kept,
            dropped,
        });
        let report = d.report();
        assert_eq!(report.verdict, CoverageVerdict::Short, "{said}");
        let page = render_page(&report, None);
        assert!(page.contains(said), "{page}");
        let rows = table_rows(&report, None, 1);
        let total = |kind: &str| {
            rows.iter()
                .find(|r| r.scope == "total" && r.kind == kind)
                .map(|r| r.detail.contains(said))
        };
        assert_eq!((total("option"), total("spot")), (Some(true), Some(false)));
    }
}

#[test]
fn test_build_coverage_names_each_kind_of_miss() {
    let mut d = Day::clean();
    d.set(1_002, SentState::NotSent, None);
    d.set(1_003, SentState::Unanswered, Some(33_000));
    d.set(1_004, SentState::Dropped, Some(33_000));
    d.set(1_005, SentState::Sent, Some(33_000)); // nothing arrived
    d.set(1_006, SentState::Sent, Some(OPEN + 60));
    d.candles.insert(fno(1_006));
    // Exactly at the open is not late.
    d.set(1_007, SentState::Sent, Some(OPEN));
    d.candles.insert(fno(1_007));
    let report = d.report();
    assert_eq!(report.verdict, CoverageVerdict::Short);
    assert_eq!(
        states(&report),
        vec![
            ("RELIANCE-29Dec2026-1010-CE", "not_subscribed"),
            ("RELIANCE-29Dec2026-1010-PE", "unanswered"),
            ("RELIANCE-29Dec2026-1020-CE", "dropped_mid_day"),
            ("RELIANCE-29Dec2026-1020-PE", "nothing_received"),
            ("RELIANCE-29Dec2026-1030-CE", "late"),
        ]
    );
    let reliance = report.underlyings["RELIANCE"];
    assert_eq!(reliance.chosen, 8);
    assert_eq!(reliance.missed(), 4);
    assert_eq!(reliance.late, 1);
    assert_eq!(report.underlyings["NIFTY"].missed(), 0);
}

#[test]
fn test_evidence_outranks_the_subscribe_record() {
    let mut d = Day::clean();
    // The socket never answered, yet data came: it was on the wire.
    d.set(1_000, SentState::Unanswered, Some(33_000));
    assert_eq!(d.report().verdict, CoverageVerdict::Clean);
    // Recorded as never sent, yet data came: only part of the day is certain.
    d.set(1_000, SentState::NotSent, None);
    assert_eq!(
        states(&d.report()),
        vec![("RELIANCE-29Dec2026-1000-CE", "dropped_mid_day")]
    );
}

#[test]
fn test_silence_is_never_judged_when_an_answer_is_missing() {
    let mut d = Day::clean();
    d.set(1_002, SentState::Sent, Some(33_000));
    for (candles, packets, gap) in [
        (false, true, "candles_not_final"),
        (true, false, "packets_not_whole"),
    ] {
        let mut inputs = d.inputs();
        if !candles {
            inputs.candles = None;
        }
        if !packets {
            inputs.packets = None;
        }
        let report = build_coverage(&inputs);
        assert_eq!(report.gaps, vec![gap]);
        assert_eq!(report.verdict, CoverageVerdict::Partial);
        assert_eq!(report.options.nothing_received, 0);
        assert!(report.options.unknown > 0);
    }
    // With both answers the same contract is a miss.
    assert_eq!(d.report().verdict, CoverageVerdict::Short);
}

#[test]
fn test_every_missing_input_is_named_and_never_clean() {
    let d = Day::clean();
    type Take = fn(&mut CoverageInputs<'_>);
    let cases: [(&str, Take); 8] = [
        ("no_contract_file", |i| i.contracts = None),
        ("no_subscribe_record", |i| i.record = None),
        ("no_spot_list", |i| i.spot_wanted = None),
        ("no_fno_stock_list", |i| i.fno_spots = None),
        ("no_spot_record", |i| i.spot_subscribed = None),
        ("candles_not_final", |i| i.candles = None),
        ("packets_not_whole", |i| i.packets = None),
        ("no_names_check", |i| i.names = None),
    ];
    for (gap, take) in cases {
        let mut inputs = d.inputs();
        take(&mut inputs);
        let report = build_coverage(&inputs);
        assert_eq!(report.gaps, vec![gap]);
        assert_eq!(report.verdict, CoverageVerdict::Partial, "{gap}");
    }
    let mut d = Day::clean();
    d.record.finished = false;
    d.record.selection_known = false;
    d.record.complete = false;
    assert_eq!(
        d.report().gaps,
        vec![
            "subscribe_not_finished",
            "last_selection_unreadable",
            "subscribe_record_incomplete"
        ]
    );
}

/// "Nothing arrived" needs both answers: with one unread, a socket that never
/// replied is unknown, not a miss.
#[test]
fn test_unanswered_is_a_miss_only_when_both_answers_are_in() {
    let mut d = Day::clean();
    d.set(1_002, SentState::Unanswered, Some(33_000));
    assert_eq!(
        states(&d.report()),
        vec![("RELIANCE-29Dec2026-1010-CE", "unanswered")]
    );
    let mut inputs = d.inputs();
    inputs.packets = None;
    let report = build_coverage(&inputs);
    assert!(report.option_names.is_empty());
    assert_eq!(report.verdict, CoverageVerdict::Partial);
}

/// A side nobody could count is said so, never shown as zeros.
#[test]
fn test_options_read_and_spots_read_keep_zeros_off_the_page() {
    let d = Day::clean();
    let whole = d.report();
    assert!(whole.options_read() && whole.spots_read());
    let mut inputs = d.inputs();
    inputs.record = None;
    inputs.spot_wanted = None;
    let report = build_coverage(&inputs);
    assert!(!report.options_read() && !report.spots_read());
    let page = render_page(&report, None);
    assert!(page.contains("Options: could not be counted"), "{page}");
    assert!(
        page.contains("Stocks and indices: could not be counted"),
        "{page}"
    );
    assert!(!page.contains("wanted 0"), "{page}");
}

/// The attach never dialed one contract, so it left no record: that is the
/// worst day, not an unclear one.
#[test]
fn test_no_record_and_no_option_candle_reads_every_chain_missing() {
    let mut d = Day::clean();
    d.candles.retain(|(_, segment)| *segment == EQUITY_SEGMENT);
    let mut inputs = d.inputs();
    inputs.record = None;
    let report = build_coverage(&inputs);
    assert_eq!(report.without_options, vec!["NIFTY", "RELIANCE"]);
    assert_eq!(report.verdict, CoverageVerdict::Short);
    // With the candles unread the same day is only unclear.
    inputs.candles = None;
    let report = build_coverage(&inputs);
    assert!(report.without_options.is_empty());
    assert_eq!(report.verdict, CoverageVerdict::Partial);
}

#[test]
fn test_an_underlying_with_no_contract_and_a_stock_with_no_price_are_named() {
    let mut d = Day::clean();
    d.contracts.extend(chain(3_000, "OPTSTK", "GAINER"));
    // Not carried in full, and the vendor's own test name: not our miss.
    d.contracts.extend(chain(4_000, "OPTIDX", "FINNIFTY"));
    d.contracts.extend(chain(5_000, "OPTSTK", "011NSETEST"));
    d.fno_spots.push(spot(9, "GAINER"));
    d.fno_spots.push(spot(10, "011NSETEST"));
    d.fno_spots.push(SpotName {
        key: (13, 0),
        symbol: "NIFTY 50".to_owned(),
    });
    let report = d.report();
    assert_eq!(report.without_options, vec!["GAINER"]);
    assert_eq!(report.fno_without_spot, vec!["GAINER"]);
    assert_eq!(report.verdict, CoverageVerdict::Short);
}

#[test]
fn test_a_wanted_stock_never_subscribed_and_a_cut_list_read_short() {
    let mut d = Day::clean();
    d.spots.push(spot(3, "TCS"));
    d.spots.push(spot(3, "TCS")); // on two lists, one stock
    let report = d.report();
    assert_eq!(report.spots.chosen, 3);
    assert_eq!(report.spot_names.len(), 1);
    assert_eq!(report.spot_names[0].state, CoverageState::NotSubscribed);

    let mut d = Day::clean();
    d.names.lists.push(ListVerdict {
        name: "Nifty Total Market".to_owned(),
        count: 300,
        last_good: 750,
        state: ListState::Short,
    });
    assert_eq!(d.report().verdict, CoverageVerdict::Short);
}

/// A contract first on a socket at 11:00 traded for the rest of the day, and
/// the day still read CLEAN with its morning missing.
#[test]
fn test_regression_a_late_instrument_is_never_a_clean_day() {
    let mut d = Day::clean();
    d.set(1_000, SentState::Sent, Some(11 * 3_600));
    let report = d.report();
    assert_eq!((report.options.late, report.options.missed()), (1, 0));
    assert_eq!(report.verdict, CoverageVerdict::Short);
    let rows = table_rows(&report, None, 1);
    let state = |name: &str| {
        rows.iter()
            .find(|r| r.scope == "underlying" && r.underlying == name)
            .map(|r| r.state)
    };
    assert_eq!(
        (state("RELIANCE"), state("NIFTY")),
        (Some("short"), Some("ok"))
    );
    let mut d = Day::clean();
    d.subscribed.insert(eq(2), OPEN + 1);
    assert_eq!(d.report().verdict, CoverageVerdict::Short);
}

/// A stock whose feed died right after the 08:35 subscribe leaves one packet
/// with yesterday's trade and no candle. The day read CLEAN with it silent.
#[test]
fn test_regression_a_stock_with_a_packet_and_no_candle_is_never_clean() {
    let mut d = Day::clean();
    d.candles.remove(&eq(2));
    d.packets.insert(eq(2));
    let report = d.report();
    assert_eq!(report.verdict, CoverageVerdict::Short);
    let named: Vec<(&str, &str)> = report
        .spot_names
        .iter()
        .map(|n| (n.name.as_str(), n.state.as_str()))
        .collect();
    assert_eq!(named, vec![("INFY", "no_candle")]);
    assert_eq!((report.spots.missed(), report.spots.no_trade), (1, 0));
    assert!(render_page(&report, None).contains("INFY (no_candle"));
    // The same silence of a strike stays normal.
    assert_eq!((report.options.no_trade, report.options.missed()), (1, 0));

    // Packets that could not be read do not hide it either.
    let mut inputs = d.inputs();
    inputs.packets = None;
    assert_eq!(build_coverage(&inputs).verdict, CoverageVerdict::Short);
    // Candles that could not be read leave it open.
    let mut inputs = d.inputs();
    inputs.candles = None;
    let report = build_coverage(&inputs);
    assert_eq!((report.spots.missed(), report.spots.unknown), (0, 2));
}

/// Stocks come from the Nifty Total Market list. When it never arrived a
/// smaller wanted list was all recorded and the day read CLEAN; a cut sector
/// list, or a cut list that was filled again, leaves no stock out.
#[test]
fn test_regression_only_a_spot_list_left_short_makes_the_day_short() {
    let day_with = |name: &str, state, topped_up| {
        let mut d = Day::clean();
        d.names.spot_topped_up = topped_up;
        d.names.lists.push(ListVerdict {
            name: name.to_owned(),
            count: 6,
            last_good: 10,
            state,
        });
        d.report().verdict
    };
    let ntm = "Nifty Total Market";
    for (name, state, topped_up, verdict) in [
        (ntm, ListState::Missing, false, CoverageVerdict::Partial),
        (ntm, ListState::Missing, true, CoverageVerdict::Clean),
        (ntm, ListState::Short, false, CoverageVerdict::Short),
        (ntm, ListState::Short, true, CoverageVerdict::Clean),
        (ntm, ListState::NoHistory, false, CoverageVerdict::Clean),
        ("Nifty IT", ListState::Short, false, CoverageVerdict::Clean),
        (
            "Nifty IT",
            ListState::Missing,
            false,
            CoverageVerdict::Clean,
        ),
    ] {
        assert_eq!(
            day_with(name, state, topped_up),
            verdict,
            "{name} {state:?}"
        );
    }
}

#[test]
fn test_a_contract_the_file_does_not_list_is_still_named_by_its_id() {
    let mut d = Day::clean();
    d.set(77, SentState::NotSent, None);
    let report = d.report();
    assert_eq!(states(&report), vec![("id 77", "not_subscribed")]);
    assert_eq!(report.option_names[0].underlying, UNLISTED);
}

#[test]
fn test_render_page_says_the_verdict_the_names_and_what_was_left_out() {
    let mut d = Day::clean();
    let clean = render_page(&d.report(), Some(&d.names));
    assert!(
        clean.starts_with("Coverage for 2026-12-24\nCLEAN:"),
        "{clean}"
    );

    d.set(1_002, SentState::NotSent, None);
    d.set(1_006, SentState::Sent, Some(OPEN + 60));
    d.candles.insert(fno(1_006));
    d.names.lists.push(ListVerdict {
        name: "Nifty 500".to_owned(),
        count: 100,
        last_good: 500,
        state: ListState::Short,
    });
    d.names.issues.push(NameIssue {
        symbol: "OLDNAME".to_owned(),
        isin: String::new(),
        reason: "symbol_differs".to_owned(),
        detail: "NEWNAME".to_owned(),
        lists: 2,
        fno: true,
        new_today: Some(false),
    });
    let page = render_page(&d.report(), Some(&d.names));
    for part in [
        "SHORT: some of what we wanted was not recorded",
        "RELIANCE-29Dec2026-1010-CE (not_subscribed)",
        "RELIANCE-29Dec2026-1030-CE (late, on a socket from 09:16)",
        "RELIANCE: missed 1 of 4, late 1",
        "Nifty 500: 100 names today, 500 on the last good day (short)",
        "OLDNAME - symbol_differs: NEWNAME (look at this one)",
    ] {
        assert!(page.contains(part), "missing `{part}` in:\n{page}");
    }

    // A bad day: the page stays readable and says how many are not printed.
    let names: Vec<String> = (0..PAGE_NAMES + 5).map(|n| format!("N{n}")).collect();
    let mut out = String::new();
    print_list(&mut out, "Many", &names);
    assert!(out.contains("Many (205)"));
    assert!(out.contains("... and 5 more, all in the table"));
    assert!(!out.contains(&format!("N{PAGE_NAMES}\n")));
}

#[test]
fn test_table_rows_never_write_a_zero_for_something_not_read() {
    let mut d = Day::clean();
    d.set(1_002, SentState::NotSent, None);
    d.names.lists.push(ListVerdict {
        name: "Nifty 500".to_owned(),
        count: 499,
        last_good: 500,
        state: ListState::Ok,
    });
    let rows = table_rows(&d.report(), Some(&d.names), 5);
    assert!(rows.iter().all(|r| r.checked_at_ist_nanos == 5));
    let total = &rows[0];
    assert_eq!(
        (total.scope, total.kind, total.state),
        ("total", "option", "short")
    );
    assert_eq!((total.chosen, total.not_subscribed), (4, 1));
    let miss = rows
        .iter()
        .find(|r| r.scope == "instrument")
        .expect("the missed contract has a row");
    assert_eq!(miss.detail, "RELIANCE-29Dec2026-1010-CE");
    assert_eq!((miss.security_id, miss.segment), (1_002, "NSE_FNO"));
    assert_eq!(miss.first_subscribed_secs, -1);
    let list = rows
        .iter()
        .find(|r| r.scope == "list")
        .expect("one row per list");
    assert_eq!((list.chosen, list.subscribed, list.state), (500, 499, "ok"));

    // No two rows of a run share the table's key.
    let keys: HashSet<_> = rows
        .iter()
        .map(|r| {
            (
                r.scope,
                r.kind,
                r.underlying.clone(),
                r.security_id,
                r.segment,
                r.state,
            )
        })
        .collect();
    assert_eq!(keys.len(), rows.len());

    let mut inputs = d.inputs();
    inputs.record = None;
    inputs.spot_subscribed = None;
    let rows = table_rows(&build_coverage(&inputs), None, 5);
    assert_eq!((rows[0].chosen, rows[1].chosen), (-1, -1));
    assert!(rows[0].detail.contains("no_subscribe_record"));
}

/// A run an evening restart began at 23:50 and that ended at 00:05: its rows
/// belong to the day it is about, not to the next one.
#[test]
fn test_regression_rows_written_after_midnight_keep_their_own_day() {
    const DAY_NANOS: i64 = 86_400 * 1_000_000_000;
    let midnight = day().signed_duration_since(NaiveDate::default()).num_days() * DAY_NANOS;
    let after = midnight + DAY_NANOS + 300 * 1_000_000_000;
    let rows = table_rows(&Day::clean().report(), None, after);
    assert!(!rows.is_empty());
    for row in &rows {
        assert_eq!(row.checked_at_ist_nanos, after);
        assert_eq!(row.trading_date_ist_nanos(), midnight);
    }
}

#[test]
fn test_name_state_keeps_every_known_reason_apart() {
    for reason in [
        "no_isin",
        "isin_typo",
        "isin_on_two_rows",
        "other_series",
        "not_in_dhan_file",
        "symbol_differs",
        "fno_not_in_spot_list",
        "fno_has_no_equity_row",
    ] {
        assert_eq!(name_state(reason), reason);
    }
    assert_eq!(name_state("something new"), "other");
}

#[test]
fn test_as_str_is_named_and_missed_agree() {
    for state in [
        CoverageState::NotSubscribed,
        CoverageState::Unanswered,
        CoverageState::DroppedMidDay,
        CoverageState::NothingReceived,
        CoverageState::NoCandle,
        CoverageState::Late,
        CoverageState::NoTrade,
        CoverageState::Ok,
        CoverageState::Unknown,
    ] {
        let mut counts = CoverageCounts::default();
        counts.add(state);
        assert!(!state.as_str().is_empty());
        // Late is named and is not a miss; every miss is named.
        assert_eq!(
            counts.missed() > 0,
            state.is_named() && state != CoverageState::Late
        );
    }
    assert_eq!(CoverageVerdict::Partial.as_str(), "partial");
}

fn any_entry() -> impl Strategy<Value = ContractEntry> {
    (0_u8..4, 30_000_u32..56_000).prop_map(|(state, secs)| match state {
        0 => ContractEntry {
            state: SentState::NotSent,
            first_secs: None,
        },
        1 => ContractEntry {
            state: SentState::Sent,
            first_secs: Some(secs),
        },
        2 => ContractEntry {
            state: SentState::Unanswered,
            first_secs: Some(secs),
        },
        _ => ContractEntry {
            state: SentState::Dropped,
            first_secs: Some(secs),
        },
    })
}

proptest! {
    /// Any mix of states and evidence: every chosen contract is counted once,
    /// the underlyings add up to the total, every miss is named, a contract
    /// with a candle is never called silent or never subscribed, and a day
    /// with a miss or an unread input is never clean.
    #[test]
    fn proptest_build_coverage_counts_and_names_agree(
        entries in proptest::collection::hash_map(1_000_u64..1_040, any_entry(), 0..40),
        traded in proptest::collection::hash_set(1_000_u64..1_040, 0..40),
        heard in proptest::collection::hash_set(1_000_u64..1_040, 0..40),
        candles_read in any::<bool>(),
        packets_read in any::<bool>(),
    ) {
        let mut d = Day::clean();
        d.record = ContractDayRecord::new(day());
        d.record.finished = true;
        for (id, e) in &entries {
            d.record.insert(fno(*id), *e);
        }
        d.candles.extend(traded.iter().map(|id| fno(*id)));
        d.packets = heard.iter().map(|id| fno(*id)).collect();
        let mut inputs = d.inputs();
        if !candles_read { inputs.candles = None; }
        if !packets_read { inputs.packets = None; }
        let report = build_coverage(&inputs);

        let all = report.options;
        prop_assert_eq!(all.chosen, entries.len());
        prop_assert_eq!(all.subscribed + all.not_subscribed + all.dropped, all.chosen);
        prop_assert_eq!(report.underlyings.values().map(|c| c.chosen).sum::<usize>(), all.chosen);
        prop_assert_eq!(report.underlyings.values().map(|c| c.missed()).sum::<usize>(), all.missed());
        prop_assert_eq!(report.option_names.len(), all.missed() + all.late);
        for named in &report.option_names {
            if candles_read && d.candles.contains(&named.key) {
                prop_assert!(matches!(
                    named.state,
                    CoverageState::DroppedMidDay | CoverageState::Late
                ));
            }
        }
        let nothing_wrong = all.missed() == 0 && report.gaps.is_empty();
        if report.verdict == CoverageVerdict::Clean {
            prop_assert!(nothing_wrong);
        }
        if all.missed() > 0 {
            prop_assert_eq!(report.verdict, CoverageVerdict::Short);
        }
        // The page and the rows are built from any report without a panic.
        prop_assert!(!render_page(&report, None).is_empty());
        prop_assert!(table_rows(&report, None, 1).len() >= 2);
    }
}
