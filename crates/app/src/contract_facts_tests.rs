#![cfg(test)]
//! Tests of [`super`]. A child module of `contract_facts`, so it reads the
//! table's private fields.

use super::*;
use proptest::prelude::*;
use tickvault_trading::brutex_host::engine::Side;

pub(crate) fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("valid date")
}

/// The calendar of the tracked `config/base.toml`.
pub(crate) fn calendar() -> TradingCalendar {
    use figment::Figment;
    use figment::providers::{Format, Toml};
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
    let config: tickvault_common::config::ApplicationConfig = Figment::new()
        .merge(Toml::file(path))
        .extract()
        .expect("config/base.toml must parse");
    TradingCalendar::from_config(&config.trading).expect("calendar builds")
}

/// One NSE option row.
pub(crate) fn option(
    id: u64,
    class: &str,
    underlying: &str,
    expiry: u32,
    strike: i64,
    leg: &str,
) -> ContractRow {
    ContractRow {
        i: id,
        x: "NSE".into(),
        c: class.into(),
        e: expiry,
        s: strike,
        l: leg.into(),
        u: underlying.into(),
        z: 65,
    }
}

const TODAY: (i32, u32, u32) = (2026, 12, 24);

fn today() -> NaiveDate {
    day(TODAY.0, TODAY.1, TODAY.2)
}

fn table(rows: &[ContractRow]) -> ContractFactsDay {
    build_contract_facts(rows, today(), &calendar(), &[])
}

fn known(t: &ContractFactsDay, id: u64) -> &ContractFacts {
    match t.lookup(id, 2) {
        ContractLookup::Known(f) => f,
        other => panic!("{id}: {other:?}"),
    }
}

/// 25 December 2026 is a holiday; Sunday 8 November 2026 is the Muhurat
/// session, which counts, as brutex counts its special sessions.
#[test]
fn test_sessions_left_skips_holidays_and_counts_muhurat() {
    let c = calendar();
    let t = today();
    assert_eq!(sessions_left(&c, t, t), Some(0));
    assert_eq!(sessions_left(&c, t, day(2026, 12, 23)), Some(0));
    assert_eq!(sessions_left(&c, t, day(2026, 12, 25)), Some(0));
    assert_eq!(sessions_left(&c, t, day(2026, 12, 28)), Some(1));
    assert_eq!(sessions_left(&c, t, day(2026, 12, 29)), Some(2));
    let friday = day(2026, 11, 6);
    let monday = day(2026, 11, 9);
    assert_eq!(sessions_left(&c, friday, monday), Some(2));
    assert_eq!(c.count_trading_days(friday, monday), 1);
}

/// Past the last year the calendar lists, a weekday is not known to be a
/// session: the count is unknown, never short.
#[test]
fn test_sessions_left_is_unknown_past_the_calendar() {
    let c = calendar();
    let end = c.coverage_end_date().expect("listed years");
    assert!(sessions_left(&c, today(), end).is_some());
    let next = end.succ_opt().expect("next day");
    assert_eq!(sessions_left(&c, today(), next), None);
}

#[test]
fn test_build_contract_facts_reads_options_futures_and_monthly() {
    let mut future = option(5, "FUTSTK", "SBIN", 20_261_229, 0, "");
    future.z = 750;
    let mut bse = option(6, "OPTIDX", "SENSEX", 20_261_231, 8_500_000, "PE");
    bse.x = "BSE".into();
    let rows = [
        option(1, "OPTIDX", "NIFTY", 20_261_229, 2_600_000, "CE"),
        option(2, "OPTIDX", "NIFTY", 20_270_105, 2_600_000, "PE"),
        option(3, "OPTIDX", "NIFTY", 20_270_128, 2_600_000, "PE"),
        option(4, "OPTIDX", "NIFTY", 20_261_222, 2_600_000, "CE"),
        future,
        bse,
    ];
    let t = table(&rows);
    assert_eq!((t.contracts(), t.unusable, t.ambiguous_ids()), (6, 0, 0));
    let f = known(&t, 1);
    assert_eq!(&*f.underlying, "NIFTY");
    assert_eq!(f.option, Some(OptionType::Call));
    assert_eq!((f.strike_paise, f.lot_size), (2_600_000, 65));
    assert_eq!(f.expiry, day(2026, 12, 29));
    assert_eq!(f.sessions_to_expiry, Some(2));
    // The last expiry of its month is the monthly one; the week before it in
    // January is not, and an expired one never is.
    assert!(f.monthly && !known(&t, 2).monthly && known(&t, 3).monthly);
    assert!(!known(&t, 4).monthly);
    assert_eq!(known(&t, 4).sessions_to_expiry, Some(0));
    let fut = known(&t, 5);
    assert_eq!((fut.kind, fut.option), (ContractKind::StockFuture, None));
    assert_eq!((fut.strike_paise, fut.lot_size), (0, 750));
    // The segment is part of the key.
    assert_eq!(t.lookup(6, 2), ContractLookup::Unknown);
    assert!(matches!(t.lookup(6, 8), ContractLookup::Known(_)));
    assert_eq!(t.lookup(1, 8), ContractLookup::Unknown);
}

#[test]
fn test_build_contract_facts_counts_unusable_rows_and_contracts_without_lot() {
    let good = || option(9, "OPTIDX", "NIFTY", 20_261_229, 2_600_000, "CE");
    let bad = [
        ContractRow { i: 0, ..good() },
        ContractRow {
            x: "MCX".into(),
            ..good()
        },
        ContractRow {
            c: "EQUITY".into(),
            ..good()
        },
        ContractRow { e: 0, ..good() },
        ContractRow {
            e: 20_261_332,
            ..good()
        },
        ContractRow { s: 0, ..good() },
        ContractRow {
            l: String::new(),
            ..good()
        },
        ContractRow {
            u: " ".into(),
            ..good()
        },
    ];
    let t = table(&bad);
    assert_eq!((t.contracts(), t.unusable), (0, bad.len()));
    // No lot is kept as "no lot", so an order on it is refused, not guessed.
    let t = table(&[ContractRow { z: 0, ..good() }]);
    assert_eq!((t.contracts(), t.without_lot()), (1, 1));
}

/// Dhan can list one id on an expired contract and on a current one: the
/// current one answers in either order. Two different live ones answer
/// nothing.
#[test]
fn test_lookup_prefers_the_live_twin_and_ambiguous_ids_answer_nothing() {
    let old = option(7, "OPTIDX", "NIFTY", 20_261_222, 2_500_000, "CE");
    let live = option(7, "OPTSTK", "SBIN", 20_261_229, 80_000, "PE");
    for rows in [[old.clone(), live.clone()], [live.clone(), old.clone()]] {
        assert_eq!(&*known(&table(&rows), 7).underlying, "SBIN");
    }
    let mut other_lot = live.clone();
    other_lot.z = 1;
    let t = table(&[live.clone(), other_lot, old.clone()]);
    assert_eq!(t.lookup(7, 2), ContractLookup::Ambiguous);
    assert_eq!(t.ambiguous_ids(), 1);
    // The same row twice is one contract.
    let t = table(&[live.clone(), live]);
    assert_eq!(t.ambiguous_ids(), 0);
    // Of two expired ones the later answers "expired".
    let older = option(7, "OPTIDX", "NIFTY", 20_261_215, 2_500_000, "CE");
    let t = table(&[old, older]);
    assert_eq!(known(&t, 7).expiry, day(2026, 12, 22));
}

#[test]
fn test_known_contracts_leaves_out_an_ambiguous_id() {
    let a = option(7, "OPTIDX", "NIFTY", 20_261_229, 2_500_000, "CE");
    let twin = option(7, "OPTSTK", "SBIN", 20_261_229, 80_000, "PE");
    let b = option(8, "OPTIDX", "NIFTY", 20_261_229, 2_505_000, "CE");
    let t = table(&[a, twin, b]);
    let ids: Vec<u64> = t.known_contracts().map(|f| f.key.security_id).collect();
    assert_eq!(ids, [8]);
}

#[test]
fn test_build_contract_facts_marks_only_the_suspect_group() {
    let rows = [
        option(1, "OPTIDX", "NIFTY", 20_261_229, 2_600_000, "CE"),
        option(2, "OPTIDX", "NIFTY", 20_270_105, 2_600_000, "CE"),
    ];
    let suspect = SuspectLot {
        found_on: day(2026, 12, 23),
        segment: 2,
        underlying: "NIFTY".into(),
        expiry_ymd: 20_261_229,
        lot_size: 65,
        trades_in: 130,
    };
    let t = build_contract_facts(&rows, today(), &calendar(), std::slice::from_ref(&suspect));
    assert!(known(&t, 1).lot_suspect && !known(&t, 2).lot_suspect);
    // The file corrected the lot: the mark no longer matches.
    let mut fixed = rows[0].clone();
    fixed.z = 130;
    let t = build_contract_facts(&[fixed], today(), &calendar(), &[suspect]);
    assert!(!known(&t, 1).lot_suspect);
}

fn chain(first_id: u64, underlying: &str, expiry: u32) -> Vec<ContractRow> {
    (0..4)
        .map(|n| {
            option(
                first_id + n,
                "OPTIDX",
                underlying,
                expiry,
                2_600_000 + i64::try_from(n).expect("small") * 5_000,
                "CE",
            )
        })
        .collect()
}

/// The exchange moved an expiry by a day (as it did for BANKNIFTY in January
/// 2025); an expiry that simply passed, or a thin stub, is not a move.
#[test]
fn test_moved_expiries_names_the_move_and_nothing_else() {
    let last: Vec<ContractRow> = [
        chain(10, "BANKNIFTY", 20_261_229),
        chain(20, "NIFTY", 20_261_222),
        chain(30, "NIFTY", 20_270_105),
        chain(40, "GONE", 20_261_229),
        vec![option(50, "OPTIDX", "NIFTY", 20_270_106, 2_600_000, "CE")],
    ]
    .concat();
    let now: Vec<ContractRow> = [
        chain(110, "BANKNIFTY", 20_261_230),
        chain(30, "NIFTY", 20_270_105),
        chain(130, "NIFTY", 20_270_112),
    ]
    .concat();
    assert_eq!(
        moved_expiries(&last, &now, today()),
        vec![MovedExpiry {
            underlying: "BANKNIFTY".into(),
            was: day(2026, 12, 29),
            now: Some(day(2026, 12, 30)),
        }]
    );
    assert!(moved_expiries(&now, &now, today()).is_empty());
    // Nothing near took its place: reported without a guess.
    let far = chain(110, "BANKNIFTY", 20_270_126);
    let got = moved_expiries(&last, &far, today());
    assert_eq!((got.len(), got[0].now), (1, None));
}

fn event(id: i64, segment: ExchangeSegment) -> LiveOrderEvent {
    let mut e = crate::live_fill::test_support::event();
    e.security_id = id;
    e.segment = segment;
    e
}

#[test]
fn test_event_contract_answers_known_contracts_only() {
    let t = table(&[
        option(1, "OPTIDX", "NIFTY", 20_261_229, 2_600_000, "CE"),
        option(5, "FUTSTK", "SBIN", 20_261_229, 0, ""),
        option(6, "OPTIDX", "NIFTY", 20_261_222, 2_600_000, "CE"),
    ]);
    let c = event_contract_in(&t, &event(1, ExchangeSegment::NseFno)).expect("known");
    assert_eq!((c.expiry, c.monthly), (day(2026, 12, 29), Some(true)));
    assert_eq!(c.sessions_to_expiry, Some(2));
    assert_eq!(c.strike_paise, Some(2_600_000));
    assert_eq!(c.option_type, Some(OptionType::Call));
    let f = event_contract_in(&t, &event(5, ExchangeSegment::NseFno)).expect("known");
    assert_eq!((f.strike_paise, f.option_type), (None, None));
    // An expired contract keeps its date; it is not on its "expiry day" and
    // its month is no longer whole in the file.
    let gone = event_contract_in(&t, &event(6, ExchangeSegment::NseFno)).expect("known");
    assert_eq!(gone.expiry, day(2026, 12, 22));
    assert_eq!((gone.monthly, gone.sessions_to_expiry), (None, None));
    for (id, segment) in [
        (1, ExchangeSegment::NseEquity),
        (99, ExchangeSegment::NseFno),
        (-1, ExchangeSegment::NseFno),
    ] {
        assert_eq!(event_contract_in(&t, &event(id, segment)), None);
    }
    // No table for the row's own day: nothing is written.
    let mut e = event(1, ExchangeSegment::NseFno);
    e.ts_ist_nanos = 1;
    assert_eq!(event_contract(&e), None);
}

/// Yesterday's table never answers for today.
#[test]
fn test_publish_contract_facts_and_contract_facts_on_are_keyed_by_day() {
    let far = day(1999, 1, 4);
    let mut t = table(&[]);
    t.day = far;
    publish_contract_facts(Arc::new(t));
    assert!(contract_facts_on(far).is_some());
    assert!(contract_facts_on(day(1999, 1, 5)).is_none());
}

fn paper(id: u64, segment: ExchangeSegment, qty: i64, exit: bool) -> PaperExecution {
    PaperExecution {
        base: crate::live_fill::test_support::event(),
        next_seq: 2,
        security_id: id,
        segment,
        side: Side::Buy,
        qty,
        lot_size: 65,
        limit_price: 101.0,
        filled_qty: qty,
        avg_price: 100.0,
        avg_price_paise: Some(10_000),
        exit,
    }
}

fn checks_on(days: &str) -> ContractFactsConfig {
    ContractFactsConfig {
        entry_checks: true,
        sessions_to_expiry: days.to_owned(),
        lot_trade_check: false,
    }
}

/// With the switch off nothing is looked up and every order goes out as it
/// did before: no date, no refusal.
#[test]
fn test_paper_order_expiry_off_changes_nothing() {
    let off = ContractFactsConfig::default();
    for exit in [false, true] {
        for segment in [ExchangeSegment::NseFno, ExchangeSegment::NseEquity] {
            assert_eq!(
                paper_order_expiry(&off, &paper(1, segment, 3, exit)),
                Ok(None)
            );
        }
    }
}

/// With the switch on and no table, a new contract entry is refused with a
/// reason; an exit and a share are not.
#[test]
fn test_paper_order_expiry_on_without_a_table() {
    let on = checks_on("all");
    let entry = paper(987_654_321, ExchangeSegment::NseFno, 65, false);
    let refused = paper_order_expiry(&on, &entry).expect_err("nothing vouches for it");
    assert!(
        ["contract_facts_missing", "contract_unknown"].contains(&refused),
        "{refused}"
    );
    let exit = paper(987_654_321, ExchangeSegment::NseFno, 65, true);
    assert_eq!(paper_order_expiry(&on, &exit), Ok(None));
    let share = paper(2_885, ExchangeSegment::NseEquity, 3, false);
    assert_eq!(paper_order_expiry(&on, &share), Ok(None));
    register_metrics();
}

#[test]
fn test_paper_order_expiry_on_a_table_dates_entries_and_refuses_bad_ones() {
    let t = table(&[
        option(1, "OPTIDX", "NIFTY", 20_261_229, 2_600_000, "CE"),
        option(2, "OPTIDX", "NIFTY", 20_261_222, 2_600_000, "CE"),
        option(3, "OPTSTK", "SBIN", 20_261_224, 80_000, "CE"),
    ]);
    let ask = |days: &str, id, qty, exit| {
        paper_order_expiry_on(
            &checks_on(days),
            &paper(id, ExchangeSegment::NseFno, qty, exit),
            Some(&t),
            today(),
        )
    };
    let tuesday = Some(day(2026, 12, 29));
    assert_eq!(ask("all", 1, 130, false), Ok(tuesday));
    assert_eq!(ask("2", 1, 130, false), Ok(tuesday));
    assert_eq!(ask("1", 1, 130, false), Err(EntryRefusal::DaysLeftOutside));
    assert_eq!(
        ask("tuesday", 1, 130, false),
        Err(EntryRefusal::FilterUnreadable)
    );
    assert_eq!(ask("all", 1, 100, false), Err(EntryRefusal::NotWholeLots));
    assert_eq!(ask("all", 2, 65, false), Err(EntryRefusal::Expired));
    assert_eq!(
        ask("all", 3, 65, false),
        Err(EntryRefusal::StockOptionExpiryDay)
    );
    assert_eq!(ask("all", 9, 65, false), Err(EntryRefusal::Unknown));
    // The same contracts as exits: always sent, dated only when still alive.
    assert_eq!(ask("1", 1, 100, true), Ok(tuesday));
    assert_eq!(ask("1", 2, 65, true), Ok(None));
    assert_eq!(ask("1", 3, 65, true), Ok(Some(today())));
    assert_eq!(ask("1", 9, 65, true), Ok(None));
}

#[test]
fn test_tally_rows_groups_by_contract_and_counts_the_unknown() {
    use crate::lot_trade_check::{VolumeRow, tally_rows};
    let t = table(&[
        option(1, "OPTIDX", "NIFTY", 20_261_229, 2_600_000, "CE"),
        option(2, "OPTIDX", "NIFTY", 20_261_229, 2_600_000, "PE"),
        option(3, "OPTIDX", "NIFTY", 20_270_105, 2_600_000, "PE"),
    ]);
    let row = |security_id, volume| VolumeRow {
        security_id,
        segment: 2,
        volume,
    };
    let mut groups = BTreeMap::new();
    let unknown = tally_rows(
        &[row(1, 130), row(2, 65), row(3, 650), row(99, 1)],
        &t,
        &mut groups,
    );
    assert_eq!((unknown, groups.len()), (1, 2));
    let near = groups[&(2, "NIFTY".to_owned(), 20_261_229, 65)];
    assert_eq!((near.seen, near.uneven, near.common), (2, 0, 65));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Whatever rows arrive in whatever order, an id answers a contract only
    /// when every live row under it says the same thing, and an exit is
    /// never refused.
    #[test]
    fn proptest_lookup_never_picks_between_live_twins(
        rows in proptest::collection::vec(
            (1u64..6, prop::sample::select(vec![20_261_222u32, 20_261_224, 20_261_229, 0]),
             prop::sample::select(vec!["NIFTY", "SBIN"]), 0i64..3, any::<bool>()),
            0..25,
        ),
        qty in -200i64..200,
    ) {
        let rows: Vec<ContractRow> = rows
            .into_iter()
            .map(|(id, e, u, s, call)| {
                option(id, "OPTSTK", u, e, s * 100, if call { "CE" } else { "PE" })
            })
            .collect();
        let c = calendar();
        let forward = build_contract_facts(&rows, today(), &c, &[]);
        let reversed: Vec<ContractRow> = rows.iter().rev().cloned().collect();
        let backward = build_contract_facts(&reversed, today(), &c, &[]);
        for id in 1..6 {
            let live: BTreeSet<(u32, &str, i64, &str)> = rows
                .iter()
                .filter(|r| r.i == id && r.e >= 20_261_224 && r.s > 0)
                .map(|r| (r.e, r.u.as_str(), r.s, r.l.as_str()))
                .collect();
            match forward.lookup(id, 2) {
                ContractLookup::Ambiguous => prop_assert!(live.len() >= 2),
                ContractLookup::Known(f) => {
                    prop_assert!(live.len() <= 1);
                    prop_assert_eq!(live.len() == 1, f.expiry >= today());
                }
                _ => prop_assert!(live.is_empty()),
            }
            // Order never changes a live answer.
            if !live.is_empty() {
                prop_assert_eq!(forward.lookup(id, 2), backward.lookup(id, 2));
            }
            let exit = paper(id, ExchangeSegment::NseFno, qty, true);
            prop_assert!(
                paper_order_expiry_on(&checks_on("0"), &exit, Some(&forward), today()).is_ok()
            );
        }
    }
}
