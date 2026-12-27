//! Tests for `contract_clock_book`.

use super::*;
use crate::expiry_scope_check::preferred_derivative_rows;
use proptest::prelude::*;

/// Serialises tests that publish into the process-wide `GLOBAL` book.
static GLOBAL_BOOK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const TODAY: u32 = 20261229;
const LATER: u32 = 20270105;
const H15_30: i64 = 55_800;
const H15_45: i64 = 56_700;

fn row(id: u64, exch: &str, class: &str, expiry: u32) -> ContractRow {
    ContractRow {
        i: id,
        x: exch.to_owned(),
        c: class.to_owned(),
        e: expiry,
        s: 2_400_000,
        l: "CE".to_owned(),
        u: "NIFTY".to_owned(),
        z: 65,
    }
}

fn rows() -> Vec<ContractRow> {
    vec![
        row(1, "NSE", "OPTIDX", TODAY),
        row(2, "NSE", "OPTIDX", LATER),
        row(3, "NSE", "OPTSTK", TODAY),
        row(4, "BSE", "OPTIDX", TODAY),
        row(5, "NSE", "OPTSTK", 20261124),
        // The same number as an NSE contract, on the other exchange.
        row(1, "BSE", "OPTSTK", LATER),
    ]
}

fn midnight() -> i64 {
    ist_midnight_secs(TODAY).expect("date")
}

fn day_number() -> i64 {
    midnight() / SECS_PER_DAY
}

fn book() -> ContractClockBook {
    let b = ContractClockBook::new();
    assert!(b.publish(&rows(), TODAY, SessionKind::Regular));
    b
}

const fn fno(id: u64) -> ContractKey {
    (id, ExchangeSegment::NseFno)
}

#[test]
fn test_clock_answers_per_contract_and_keeps_both_segments_of_one_id() {
    let b = book();
    let close = |key| {
        b.clock(key, day_number())
            .map(|c| c.close_today_ist_secs - midnight())
    };
    assert_eq!(close(fno(1)), Ok(H15_30), "expiring index option");
    assert_eq!(close(fno(2)), Ok(H15_45), "later index option");
    assert_eq!(close(fno(3)), Ok(H15_45), "expiring stock option");
    assert_eq!(
        close(fno(5)),
        Err(ClockUnknown::Refused(CloseRefusal::Expired))
    );
    assert_eq!(close(fno(9)), Err(ClockUnknown::NotListed));
    assert_eq!(
        close((1, ExchangeSegment::BseFno)),
        Err(ClockUnknown::Refused(CloseRefusal::VenueNotCovered))
    );
}

#[test]
fn test_clock_is_unknown_before_publish_and_on_another_day() {
    let empty = ContractClockBook::new();
    assert_eq!(
        empty.clock(fno(1), day_number()),
        Err(ClockUnknown::NotPublished)
    );
    let b = book();
    for day in [day_number() - 1, day_number() + 1, i64::MIN, i64::MAX] {
        assert_eq!(b.clock(fno(1), day), Err(ClockUnknown::OtherDay));
    }
}

#[test]
fn test_publish_skips_an_unchanged_day_and_replaces_a_changed_one() {
    let b = book();
    assert!(!b.publish(&rows(), TODAY, SessionKind::Regular));
    assert!(
        !b.publish(&rows(), 20261399, SessionKind::Regular),
        "no date"
    );
    assert!(
        b.clock(fno(1), day_number()).is_ok(),
        "a bad date changed nothing"
    );
    // The same rows in another order are the same file; the same NUMBER of
    // rows with one moved expiry is not.
    let mut other = rows();
    other.reverse();
    assert!(!b.publish(&other, TODAY, SessionKind::Regular));
    let mut moved = rows();
    moved[0].e = LATER;
    assert!(b.publish(&moved, TODAY, SessionKind::Regular));
    assert_eq!(
        b.clock(fno(1), day_number())
            .map(|c| c.close_today_ist_secs - midnight()),
        Ok(H15_45),
        "no longer its expiry day"
    );
    assert!(b.publish(&rows()[..2], TODAY, SessionKind::Regular));
    assert_eq!(b.clock(fno(3), day_number()), Err(ClockUnknown::NotListed));
    // A session that turns out special refuses every contract.
    assert!(b.publish(&rows()[..2], TODAY, SessionKind::Special));
    assert_eq!(
        b.clock(fno(1), day_number()),
        Err(ClockUnknown::Refused(CloseRefusal::SpecialSession))
    );
}

#[test]
fn test_kind_of_class_and_clock_of_row_refuse_what_they_do_not_know() {
    assert_eq!(kind_of_class("OPTIDX"), Some(DerivativeKind::Index));
    assert_eq!(kind_of_class("FUTIDX"), Some(DerivativeKind::Index));
    assert_eq!(kind_of_class("OPTSTK"), Some(DerivativeKind::Stock));
    assert_eq!(kind_of_class("FUTSTK"), Some(DerivativeKind::Stock));
    assert_eq!(kind_of_class("OPTFUT"), None);
    assert_eq!(
        clock_of_row(&row(1, "NSE", "OPTCUR", TODAY), TODAY, SessionKind::Regular),
        Err(CloseRefusal::KindUnknown)
    );
    assert_eq!(
        clock_of_row(&row(1, "NSE", "OPTIDX", 0), TODAY, SessionKind::Regular),
        Err(CloseRefusal::BadDate)
    );
}

#[test]
fn test_entry_refusal_needs_the_whole_window_before_the_close() {
    let b = book();
    let ask = |key, decision: i64, window: i64| {
        b.entry_refusal(
            key,
            day_number(),
            midnight() + decision,
            midnight() + decision + window,
        )
    };
    // The expiring index option: 15:29:00 plus 60 s fits exactly, one second
    // more does not.
    assert_eq!(ask(fno(1), H15_30 - 60, 60), None);
    assert_eq!(
        ask(fno(1), H15_30 - 59, 60),
        Some(EntryRefusal::Closing(TimeLeft::Left { secs: 59 }))
    );
    assert_eq!(
        ask(fno(1), H15_30, 60),
        Some(EntryRefusal::Closing(TimeLeft::Ended))
    );
    // The same second is fine for the contracts that run to 15:45.
    assert_eq!(ask(fno(2), H15_30, 60), None);
    assert_eq!(ask(fno(3), H15_30, 60), None);
    assert_eq!(
        ask(fno(9), H15_30 - 3_600, 60),
        Some(EntryRefusal::Unknown(ClockUnknown::NotListed))
    );
    // A stock has no contract close: the question does not apply.
    assert_eq!(ask((1, ExchangeSegment::NseEquity), H15_45, 60), None);
}

#[test]
fn test_is_contract_segment_covers_every_derivative_segment() {
    for segment in [
        ExchangeSegment::NseFno,
        ExchangeSegment::BseFno,
        ExchangeSegment::NseCurrency,
        ExchangeSegment::BseCurrency,
        ExchangeSegment::McxComm,
    ] {
        assert!(is_contract_segment(segment));
    }
    for segment in [
        ExchangeSegment::IdxI,
        ExchangeSegment::NseEquity,
        ExchangeSegment::BseEquity,
    ] {
        assert!(!is_contract_segment(segment));
    }
}

#[test]
fn test_reason_and_as_str_texts_group_before_the_minutes() {
    let closing = EntryRefusal::Closing(TimeLeft::Left { secs: 125 }).reason();
    assert_eq!(closing, "contract_closing;minutes_left=2");
    assert_eq!(
        EntryRefusal::Closing(TimeLeft::Ended).reason(),
        "contract_closing;minutes_left=0"
    );
    assert_eq!(
        EntryRefusal::Unknown(ClockUnknown::Refused(CloseRefusal::Expired)).reason(),
        "contract_close_unknown:expired"
    );
    assert_eq!(ClockUnknown::OtherDay.as_str(), "other_day");
}

#[test]
fn test_without_a_close_counts_only_contracts() {
    let b = book();
    let sub = |id, segment| SubscribeInstrument {
        security_id: id,
        segment,
    };
    let list = [
        sub(1, ExchangeSegment::NseFno),
        sub(77, ExchangeSegment::NseEquity),
        sub(9, ExchangeSegment::NseFno),
        sub(5, ExchangeSegment::NseFno),
    ];
    assert_eq!(
        b.without_a_close(&list, day_number()),
        (2, Some((fno(9), ClockUnknown::NotListed)))
    );
    assert_eq!(b.without_a_close(&list[..2], day_number()), (0, None));
}

#[test]
fn test_soonest_end_picks_the_contract_that_ends_first() {
    let b = book();
    let sub = |id, segment| SubscribeInstrument {
        security_id: id,
        segment,
    };
    let at = midnight() + H15_30 - 90;
    let list = [
        sub(77, ExchangeSegment::NseEquity),
        sub(9, ExchangeSegment::NseFno),
        sub(2, ExchangeSegment::NseFno),
        sub(3, ExchangeSegment::NseFno),
        sub(1, ExchangeSegment::NseFno),
    ];
    assert_eq!(
        b.soonest_end(&list, day_number(), at),
        Some((fno(1), TimeLeft::Left { secs: 90 }))
    );
    // Without it, the stock option of the same day ends first, at 15:45.
    assert_eq!(
        b.soonest_end(&list[..4], day_number(), at),
        Some((fno(3), TimeLeft::Left { secs: 990 }))
    );
    // Nothing with a known close, or another day's book: no answer.
    assert_eq!(b.soonest_end(&list[..2], day_number(), at), None);
    assert_eq!(b.soonest_end(&list, day_number() + 1, at), None);
}

fn fut_row(id: u64, exch: &str, class: &str, underlying: &str, expiry: u32) -> ContractRow {
    ContractRow {
        i: id,
        x: exch.to_owned(),
        c: class.to_owned(),
        e: expiry,
        s: 0,
        l: String::new(),
        u: underlying.to_owned(),
        z: 20,
    }
}

/// The one test that writes the process-wide book. Another test of this
/// binary may have installed a calendar, so each session answer is accepted
/// with the clock that belongs to it.
#[test]
fn test_publish_for_attach_fills_the_global_book_with_session_kind_of_the_day() {
    let _guard = GLOBAL_BOOK_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // A day no other test uses.
    let day = 20291231;
    let expired = 20291220;
    let list = [
        row(1, "NSE", "OPTIDX", day),
        fut_row(10, "NSE", "FUTIDX", "NIFTY", day),
        fut_row(11, "NSE", "FUTSTK", "SBIN", day),
        // Expired BSE option sharing id 20 with a live BSE SENSEX future:
        // `build_clock_map` checks expired/zero-expiry before venue coverage,
        // so the live SENSEX future strictly supersedes the expired BSE option.
        row(20, "BSE", "OPTIDX", expired),
        fut_row(20, "BSE", "FUTIDX", "SENSEX", day),
        fut_row(21, "BSE", "FUTIDX", "BANKEX", day),
    ];
    publish_for_attach(
        &list,
        &[
            SubscribeInstrument {
                security_id: 1,
                segment: ExchangeSegment::NseFno,
            },
            SubscribeInstrument {
                security_id: 10,
                segment: ExchangeSegment::NseFno,
            },
            SubscribeInstrument {
                security_id: 11,
                segment: ExchangeSegment::NseFno,
            },
            SubscribeInstrument {
                security_id: 20,
                segment: ExchangeSegment::BseFno,
            },
        ],
        day,
    );
    let number = ist_midnight_secs(day).expect("date") / SECS_PER_DAY;
    for key in [fno(1), fno(10), fno(11), (20, ExchangeSegment::BseFno)] {
        let answer = global().clock(key, number);
        match session_kind_of(date_of(day)) {
            SessionKind::Regular => assert!(answer.is_ok(), "{key:?}: {answer:?}"),
            SessionKind::Special => assert_eq!(
                answer,
                Err(ClockUnknown::Refused(CloseRefusal::SpecialSession)),
                "{key:?}"
            ),
            SessionKind::Unknown => assert_eq!(
                answer,
                Err(ClockUnknown::Refused(CloseRefusal::CalendarUnknown)),
                "{key:?}"
            ),
        }
    }
    assert_eq!(
        global().clock((21, ExchangeSegment::BseFno), number),
        Err(ClockUnknown::Refused(CloseRefusal::VenueNotCovered))
    );
    assert_eq!(date_of(20261399), None);
    assert_eq!(session_kind_of(None), SessionKind::Unknown);
}

/// The attach publishes the book, so the readers are never left unfed.
#[test]
fn test_the_contract_attach_publishes_the_book() {
    let attach = include_str!("dhan_contract_universe.rs");
    let call = attach
        .find("crate::contract_clock_book::publish_for_attach(")
        .expect("the attach publishes the book");
    let args = attach.get(call..call + 200).unwrap_or("");
    assert!(
        args.contains("&selection.instruments,") && args.contains("today_ymd"),
        "{args}"
    );
}

#[test]
fn test_wave46_bse_sensex_futidx_resolves_valid_clock_and_other_bse_refused() {
    // Expiry day (2026-12-29): BSE SENSEX FUTIDX stops at 15:30 IST.
    let sensex_expiring = fut_row(60_001, "BSE", "FUTIDX", "SENSEX", TODAY);
    let clock_exp =
        clock_of_row(&sensex_expiring, TODAY, SessionKind::Regular).expect("SENSEX expiring");
    assert_eq!(clock_exp.kind, DerivativeKind::Index);
    assert!(clock_exp.expires_today);
    assert_eq!(clock_exp.close_today_ist_secs - midnight(), H15_30);
    assert_eq!(clock_exp.expiry_close_ist_secs - midnight(), H15_30);

    // Non-expiry day (2026-12-29, expiring 2027-01-05): SEBI-harmonized
    // 15:45 regular close and 15:30 close on its own expiry day.
    let sensex_later = fut_row(60_002, "BSE", "FUTIDX", " SENSEX ", LATER);
    let clock_later =
        clock_of_row(&sensex_later, TODAY, SessionKind::Regular).expect("SENSEX later");
    assert_eq!(clock_later.kind, DerivativeKind::Index);
    assert!(!clock_later.expires_today);
    assert_eq!(clock_later.close_today_ist_secs - midnight(), H15_45);
    assert_eq!(
        clock_later.expiry_close_ist_secs - ist_midnight_secs(LATER).expect("later"),
        H15_30
    );

    // Pre-CAS regular session (2026-07-15): both normal and expiry day close at 15:30 IST.
    let pre_cas = 20260715_u32;
    let pre_cas_midnight = ist_midnight_secs(pre_cas).expect("date");
    for expiry in [pre_cas, 20260730_u32] {
        let c = clock_of_row(
            &fut_row(60_003, "BSE", "FUTIDX", "SENSEX", expiry),
            pre_cas,
            SessionKind::Regular,
        )
        .expect("pre-CAS SENSEX");
        assert_eq!(c.close_today_ist_secs - pre_cas_midnight, H15_30);
    }

    // All other BSE rows MUST stay VenueNotCovered.
    let sensex_opt = ContractRow {
        i: 70_001,
        x: "BSE".to_owned(),
        c: "OPTIDX".to_owned(),
        e: TODAY,
        s: 8_000_000,
        l: "CE".to_owned(),
        u: "SENSEX".to_owned(),
        z: 10,
    };
    for refused in [
        fut_row(70_002, "BSE", "FUTIDX", "BANKEX", TODAY),
        fut_row(70_003, "BSE", "FUTIDX", "SENSEX50", TODAY),
        sensex_opt,
        fut_row(70_004, "BSE", "FUTSTK", "SENSEX", TODAY),
        fut_row(70_005, "BSE", "FUTSTK", "SBIN", TODAY),
    ] {
        assert_eq!(
            clock_of_row(&refused, TODAY, SessionKind::Regular),
            Err(CloseRefusal::VenueNotCovered),
            "{refused:?}"
        );
    }
}

#[test]
fn test_wave46_nse_and_bse_sensex_futures_publish_in_book_with_cross_class_dedup() {
    let expired = 20261124_u32;
    let rows = vec![
        fut_row(50_001, "NSE", "FUTIDX", "NIFTY", TODAY),
        fut_row(50_002, "NSE", "FUTIDX", "NIFTY", LATER),
        fut_row(50_003, "NSE", "FUTSTK", "SBIN", TODAY),
        fut_row(50_004, "NSE", "FUTSTK", "SBIN", LATER),
        // Expired NSE option reusing id 50_001 (live NSE FUTIDX must win).
        row(50_001, "NSE", "OPTIDX", expired),
        // Expired BSE option reusing id 60_001 (live BSE SENSEX FUTIDX must win).
        row(60_001, "BSE", "OPTIDX", expired),
        fut_row(60_001, "BSE", "FUTIDX", "SENSEX", TODAY),
        fut_row(60_002, "BSE", "FUTIDX", "BANKEX", TODAY),
    ];
    let preferred = preferred_derivative_rows(&rows, TODAY);
    let b = ContractClockBook::new();
    assert!(b.publish_refs(&preferred, TODAY, SessionKind::Regular));
    let close = |key| {
        b.clock(key, day_number())
            .map(|c| c.close_today_ist_secs - midnight())
    };
    assert_eq!(close(fno(50_001)), Ok(H15_30));
    assert_eq!(close(fno(50_002)), Ok(H15_45));
    assert_eq!(close(fno(50_003)), Ok(H15_45));
    assert_eq!(close(fno(50_004)), Ok(H15_45));
    assert_eq!(close((60_001, ExchangeSegment::BseFno)), Ok(H15_30));
    assert_eq!(
        close((60_002, ExchangeSegment::BseFno)),
        Err(ClockUnknown::Refused(CloseRefusal::VenueNotCovered))
    );

    // Changing only the BSE FUTIDX underlying from BANKEX to SENSEX must
    // change the rows_print fingerprint and trigger a republish.
    let mut flipped = rows;
    flipped[7].u = "SENSEX".to_owned();
    let preferred_flipped = preferred_derivative_rows(&flipped, TODAY);
    assert!(b.publish_refs(&preferred_flipped, TODAY, SessionKind::Regular));
    assert_eq!(
        b.clock((60_002, ExchangeSegment::BseFno), day_number())
            .map(|c| c.close_today_ist_secs - midnight()),
        Ok(H15_30)
    );
}

#[test]
fn test_build_clock_map_order_independent_live_and_expired_precedence() {
    let expired = 20261124_u32;
    let live_opt_today = row(101, "NSE", "OPTIDX", TODAY);
    let live_fut_later = fut_row(101, "NSE", "FUTSTK", "SBIN", LATER);
    let exp_bse_opt = row(20, "BSE", "OPTIDX", expired);
    let zero_bse_opt = row(21, "BSE", "OPTIDX", 0);
    let live_sensex_20 = fut_row(20, "BSE", "FUTIDX", "SENSEX", TODAY);
    let live_sensex_21 = fut_row(21, "BSE", "FUTIDX", "SENSEX", TODAY);
    let live_bankex_22 = fut_row(22, "BSE", "FUTIDX", "BANKEX", TODAY);
    let live_sensex_22 = fut_row(22, "BSE", "FUTIDX", "SENSEX", TODAY);
    let live_bse_opt_23 = row(23, "BSE", "OPTIDX", TODAY);
    let live_sensex_23 = fut_row(23, "BSE", "FUTIDX", "SENSEX", TODAY);
    let live_nse_fut = fut_row(102, "NSE", "FUTSTK", "SBIN", LATER);
    let exp_nse_fut = fut_row(102, "NSE", "FUTSTK", "SBIN", expired);
    let zero_id_row = fut_row(0, "NSE", "FUTIDX", "NIFTY", TODAY);
    let non_deriv_row = fut_row(103, "NSE", "EQUITY", "SBIN", TODAY);

    let forward = vec![
        live_opt_today.clone(),
        live_fut_later.clone(),
        exp_bse_opt.clone(),
        live_sensex_20.clone(),
        zero_bse_opt.clone(),
        live_sensex_21.clone(),
        live_bankex_22.clone(),
        live_sensex_22.clone(),
        live_bse_opt_23.clone(),
        live_sensex_23.clone(),
        live_nse_fut.clone(),
        exp_nse_fut.clone(),
        zero_id_row.clone(),
        non_deriv_row.clone(),
    ];
    let mut reverse = forward.clone();
    reverse.reverse();

    for rows in [forward, reverse] {
        let map = build_clock_map(rows.iter(), TODAY, SessionKind::Regular);
        assert_eq!(map.get(&fno(101)), Some(&Err(ClockUnknown::Ambiguous)));
        assert_eq!(
            map.get(&(20, ExchangeSegment::BseFno))
                .copied()
                .expect("id 20")
                .map(|c| c.close_today_ist_secs - midnight()),
            Ok(H15_30),
            "expired BSE OPTIDX must yield to live BSE SENSEX FUTIDX"
        );
        assert_eq!(
            map.get(&(21, ExchangeSegment::BseFno))
                .copied()
                .expect("id 21")
                .map(|c| c.close_today_ist_secs - midnight()),
            Ok(H15_30),
            "zero-expiry BSE OPTIDX must yield to live BSE SENSEX FUTIDX"
        );
        assert_eq!(
            map.get(&(22, ExchangeSegment::BseFno)),
            Some(&Err(ClockUnknown::Ambiguous)),
            "live BSE BANKEX colliding with live BSE SENSEX must be Ambiguous"
        );
        assert_eq!(
            map.get(&(23, ExchangeSegment::BseFno)),
            Some(&Err(ClockUnknown::Ambiguous)),
            "live BSE OPTIDX colliding with live BSE SENSEX must be Ambiguous"
        );
        assert_eq!(
            map.get(&fno(102))
                .copied()
                .expect("id 102")
                .map(|c| c.close_today_ist_secs - midnight()),
            Ok(H15_45),
            "expired NSE FUTSTK must not overwrite live NSE FUTSTK"
        );
        assert!(!map.contains_key(&fno(0)), "id 0 ignored");
        assert!(!map.contains_key(&fno(103)), "non-derivative class ignored");
    }
}

#[test]
fn test_wave46_publish_and_publish_for_attach_live_collisions_and_expired_bse_precedence() {
    let expired = 20261124_u32;

    // 1. `ContractClockBook::publish` in BOTH row orders (Regular session).
    let live_opt_today = row(42_001, "NSE", "OPTIDX", TODAY);
    let live_fut_later = fut_row(42_001, "NSE", "FUTSTK", "SBIN", LATER);
    for rows in [
        vec![live_opt_today.clone(), live_fut_later.clone()],
        vec![live_fut_later, live_opt_today],
    ] {
        let b = ContractClockBook::new();
        assert!(b.publish(&rows, TODAY, SessionKind::Regular));
        assert_eq!(
            b.clock(fno(42_001), day_number()),
            Err(ClockUnknown::Ambiguous)
        );
    }

    let exp_bse_opt = row(20, "BSE", "OPTIDX", expired);
    let live_sensex = fut_row(20, "BSE", "FUTIDX", "SENSEX", TODAY);
    for rows in [
        vec![exp_bse_opt.clone(), live_sensex.clone()],
        vec![live_sensex.clone(), exp_bse_opt],
    ] {
        let b = ContractClockBook::new();
        assert!(b.publish(&rows, TODAY, SessionKind::Regular));
        assert_eq!(
            b.clock((20, ExchangeSegment::BseFno), day_number())
                .map(|c| c.close_today_ist_secs - midnight()),
            Ok(H15_30)
        );
    }

    let live_bankex = fut_row(20, "BSE", "FUTIDX", "BANKEX", TODAY);
    for rows in [
        vec![live_bankex.clone(), live_sensex.clone()],
        vec![live_sensex, live_bankex],
    ] {
        let b = ContractClockBook::new();
        assert!(b.publish(&rows, TODAY, SessionKind::Regular));
        assert_eq!(
            b.clock((20, ExchangeSegment::BseFno), day_number()),
            Err(ClockUnknown::Ambiguous)
        );
    }

    // 2. `publish_for_attach` in BOTH row orders, using distinct days so the
    //    order-free `rows_print` cache never skips the reverse-order rebuild.
    let _guard = GLOBAL_BOOK_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (day, reversed) in [(20291226_u32, false), (20291227_u32, true)] {
        let day_expired = 20291220_u32;
        let day_later = 20300105_u32;
        let mut rows = vec![
            row(42_001, "NSE", "OPTIDX", day),
            fut_row(42_001, "NSE", "FUTSTK", "SBIN", day_later),
            row(20, "BSE", "OPTIDX", day_expired),
            fut_row(20, "BSE", "FUTIDX", "SENSEX", day),
            fut_row(21, "BSE", "FUTIDX", "BANKEX", day),
            fut_row(21, "BSE", "FUTIDX", "SENSEX", day),
        ];
        if reversed {
            rows.reverse();
        }
        let subs = [
            SubscribeInstrument {
                security_id: 42_001,
                segment: ExchangeSegment::NseFno,
            },
            SubscribeInstrument {
                security_id: 20,
                segment: ExchangeSegment::BseFno,
            },
            SubscribeInstrument {
                security_id: 21,
                segment: ExchangeSegment::BseFno,
            },
        ];
        publish_for_attach(&rows, &subs, day);
        let day_mid = ist_midnight_secs(day).expect("date");
        let day_num = day_mid / SECS_PER_DAY;
        assert_eq!(
            global().clock(fno(42_001), day_num),
            Err(ClockUnknown::Ambiguous),
            "reversed={reversed}"
        );
        assert_eq!(
            global().clock((21, ExchangeSegment::BseFno), day_num),
            Err(ClockUnknown::Ambiguous),
            "reversed={reversed}"
        );
        let sensex_ans = global().clock((20, ExchangeSegment::BseFno), day_num);
        match session_kind_of(date_of(day)) {
            SessionKind::Regular => assert_eq!(
                sensex_ans.map(|c| c.close_today_ist_secs - day_mid),
                Ok(H15_30),
                "reversed={reversed}"
            ),
            SessionKind::Special => assert_eq!(
                sensex_ans,
                Err(ClockUnknown::Refused(CloseRefusal::SpecialSession)),
                "reversed={reversed}"
            ),
            SessionKind::Unknown => assert_eq!(
                sensex_ans,
                Err(ClockUnknown::Refused(CloseRefusal::CalendarUnknown)),
                "reversed={reversed}"
            ),
        }
    }
}

proptest! {
    /// An entry is let through exactly when its window ends by the close of
    /// its own contract, whatever the second.
    #[test]
    fn proptest_entry_refusal_matches_the_contracts_own_close(
        decision in 33_300_i64..60_000,
        window in 0_i64..601,
        id in 1_u64..4,
    ) {
        let b = book();
        let close = if id == 1 { H15_30 } else { H15_45 };
        let got = b.entry_refusal(
            fno(id),
            day_number(),
            midnight() + decision,
            midnight() + decision + window,
        );
        prop_assert_eq!(got.is_none(), decision + window <= close);
        if let Some(EntryRefusal::Closing(left)) = got {
            prop_assert_eq!(left.whole_minutes().is_some(), decision < close);
        }
    }
}
