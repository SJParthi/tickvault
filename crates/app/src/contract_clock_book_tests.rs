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
    assert_eq!(kind_of_class("FUTCOM"), Some(DerivativeKind::Stock));
    assert_eq!(kind_of_class("OPTFUT"), Some(DerivativeKind::Stock));
    assert_eq!(kind_of_class("OPTCUR"), None);
    assert_eq!(kind_of_class("EQUITY"), None);
    assert_eq!(
        clock_of_row(&row(1, "NSE", "OPTFUT", TODAY), TODAY, SessionKind::Regular),
        Err(CloseRefusal::VenueNotCovered)
    );
    assert_eq!(
        clock_of_row(&row(1, "NSE", "FUTCOM", TODAY), TODAY, SessionKind::Regular),
        Err(CloseRefusal::VenueNotCovered)
    );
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

    // Wave 52: BSE SENSEX OPTIDX resolves to the same SEBI-harmonized Index clock
    // (15:30 expiry day, 15:45 non-expiry day).
    let bse_opt = |id: u64, class: &str, underlying: &str, expiry: u32| ContractRow {
        i: id,
        x: "BSE".to_owned(),
        c: class.to_owned(),
        e: expiry,
        s: 8_000_000,
        l: "CE".to_owned(),
        u: underlying.to_owned(),
        z: 10,
    };
    let sensex_opt_exp = clock_of_row(
        &bse_opt(70_001, "OPTIDX", "SENSEX", TODAY),
        TODAY,
        SessionKind::Regular,
    )
    .expect("SENSEX OPTIDX expiring");
    assert_eq!(sensex_opt_exp.kind, DerivativeKind::Index);
    assert!(sensex_opt_exp.expires_today);
    assert_eq!(sensex_opt_exp.close_today_ist_secs - midnight(), H15_30);
    assert_eq!(sensex_opt_exp.expiry_close_ist_secs - midnight(), H15_30);

    let sensex_opt_later = clock_of_row(
        &bse_opt(70_011, "OPTIDX", " SENSEX ", LATER),
        TODAY,
        SessionKind::Regular,
    )
    .expect("SENSEX OPTIDX later");
    assert_eq!(sensex_opt_later.kind, DerivativeKind::Index);
    assert!(!sensex_opt_later.expires_today);
    assert_eq!(sensex_opt_later.close_today_ist_secs - midnight(), H15_45);
    assert_eq!(
        sensex_opt_later.expiry_close_ist_secs - ist_midnight_secs(LATER).expect("later"),
        H15_30
    );

    // All other BSE rows (BANKEX, SENSEX50, BSE OPTSTK, BSE FUTSTK, control chars)
    // MUST stay VenueNotCovered.
    for refused in [
        fut_row(70_002, "BSE", "FUTIDX", "BANKEX", TODAY),
        fut_row(70_003, "BSE", "FUTIDX", "SENSEX50", TODAY),
        fut_row(70_004, "BSE", "FUTSTK", "SENSEX", TODAY),
        fut_row(70_005, "BSE", "FUTSTK", "SBIN", TODAY),
        bse_opt(70_006, "OPTIDX", "BANKEX", TODAY),
        bse_opt(70_007, "OPTIDX", "SENSEX50", TODAY),
        bse_opt(70_008, "OPTSTK", "SENSEX", TODAY),
        bse_opt(70_009, "OPTSTK", "SBIN", TODAY),
        bse_opt(70_010, "OPTIDX", "SENSEX\n", TODAY),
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

const H23_30: i64 = 84_600;
const H23_55: i64 = 86_100;

fn mcx_opt_row(id: u64, underlying: &str, expiry: u32) -> ContractRow {
    ContractRow {
        i: id,
        x: "MCX".to_owned(),
        c: "OPTFUT".to_owned(),
        e: expiry,
        s: 7_500_000,
        l: "CE".to_owned(),
        u: underlying.to_owned(),
        z: 100,
    }
}

#[test]
fn test_wave47_mcx_summer_winter_choice_b_clocks_cross_dst_and_refusals() {
    // Summer day (2026-07-15, inside US DST): MCX closes at 23:30 IST.
    let summer = 20260715_u32;
    let summer_later = 20260728_u32;
    let summer_mid = ist_midnight_secs(summer).expect("summer date");
    let summer_later_mid = ist_midnight_secs(summer_later).expect("summer later date");

    for (r, expected_exp_today) in [
        (fut_row(90_001, "MCX", "FUTCOM", "GOLD", summer), true),
        (
            fut_row(90_002, "MCX", "FUTCOM", "ALUMINIUM", summer_later),
            false,
        ),
        (fut_row(90_003, "MCX", "FUTCOM", "GOLDTEN", summer), true),
        (mcx_opt_row(90_004, "GOLD", summer), true),
        (mcx_opt_row(90_005, "CRUDEOIL", summer_later), false),
        (mcx_opt_row(90_006, "NATURALGAS", summer), true),
        (mcx_opt_row(90_007, " COPPER ", summer), true),
    ] {
        let clock = clock_of_row(&r, summer, SessionKind::Regular).expect("authorized summer MCX");
        assert_eq!(clock.kind, DerivativeKind::Stock);
        assert_eq!(clock.expires_today, expected_exp_today);
        assert_eq!(clock.close_today_ist_secs - summer_mid, H23_30);
        let exp_mid = if expected_exp_today {
            summer_mid
        } else {
            summer_later_mid
        };
        assert_eq!(clock.expiry_close_ist_secs - exp_mid, H23_30);
    }

    // Winter day (2026-12-29, outside US DST): MCX closes at 23:55 IST.
    let winter_mid = midnight();
    let winter_later_mid = ist_midnight_secs(LATER).expect("later date");
    for (r, expected_exp_today) in [
        (fut_row(90_010, "MCX", "FUTCOM", "GOLD", TODAY), true),
        (fut_row(90_011, "MCX", "FUTCOM", "LEAD", LATER), false),
        (mcx_opt_row(90_012, "GOLD", TODAY), true),
        (mcx_opt_row(90_013, "SILVER", LATER), false),
    ] {
        let clock = clock_of_row(&r, TODAY, SessionKind::Regular).expect("authorized winter MCX");
        assert_eq!(clock.kind, DerivativeKind::Stock);
        assert_eq!(clock.expires_today, expected_exp_today);
        assert_eq!(clock.close_today_ist_secs - winter_mid, H23_55);
        let exp_mid = if expected_exp_today {
            winter_mid
        } else {
            winter_later_mid
        };
        assert_eq!(clock.expiry_close_ist_secs - exp_mid, H23_55);
    }

    // Cross-DST spring boundary (2026-03-07 winter -> 2026-03-08 2nd Sunday of March summer).
    let mar_winter = 20260307_u32;
    let mar_summer_start = 20260308_u32;
    let mar_exp = 20260325_u32;
    let c_spring = clock_of_row(
        &fut_row(90_020, "MCX", "FUTCOM", "CRUDEOIL", mar_exp),
        mar_winter,
        SessionKind::Regular,
    )
    .expect("cross-DST spring");
    assert!(!c_spring.expires_today);
    assert_eq!(
        c_spring.close_today_ist_secs - ist_midnight_secs(mar_winter).expect("d"),
        H23_55
    );
    assert_eq!(
        c_spring.expiry_close_ist_secs - ist_midnight_secs(mar_exp).expect("d"),
        H23_30
    );
    let c_spring_start = clock_of_row(
        &fut_row(90_020, "MCX", "FUTCOM", "CRUDEOIL", mar_exp),
        mar_summer_start,
        SessionKind::Regular,
    )
    .expect("spring DST start");
    assert_eq!(
        c_spring_start.close_today_ist_secs - ist_midnight_secs(mar_summer_start).expect("d"),
        H23_30
    );

    // Cross-DST fall boundary (2026-10-31 summer -> 2026-11-01 1st Sunday of Nov winter).
    let oct_summer = 20261031_u32;
    let nov_winter_start = 20261101_u32;
    let nov_exp = 20261125_u32;
    let c_fall = clock_of_row(
        &mcx_opt_row(90_021, "GOLD", nov_exp),
        oct_summer,
        SessionKind::Regular,
    )
    .expect("cross-DST fall");
    assert!(!c_fall.expires_today);
    assert_eq!(
        c_fall.close_today_ist_secs - ist_midnight_secs(oct_summer).expect("d"),
        H23_30
    );
    assert_eq!(
        c_fall.expiry_close_ist_secs - ist_midnight_secs(nov_exp).expect("d"),
        H23_55
    );
    let c_fall_start = clock_of_row(
        &mcx_opt_row(90_021, "GOLD", nov_exp),
        nov_winter_start,
        SessionKind::Regular,
    )
    .expect("fall DST end");
    assert_eq!(
        c_fall_start.close_today_ist_secs - ist_midnight_secs(nov_winter_start).expect("d"),
        H23_55
    );

    // Session & date refusals on authorized MCX rows.
    let gold_today = fut_row(90_030, "MCX", "FUTCOM", "GOLD", TODAY);
    assert_eq!(
        clock_of_row(&gold_today, TODAY, SessionKind::Special),
        Err(CloseRefusal::SpecialSession)
    );
    assert_eq!(
        clock_of_row(&gold_today, TODAY, SessionKind::Unknown),
        Err(CloseRefusal::CalendarUnknown)
    );
    assert_eq!(
        clock_of_row(
            &fut_row(90_031, "MCX", "FUTCOM", "GOLD", 20261124),
            TODAY,
            SessionKind::Regular
        ),
        Err(CloseRefusal::Expired)
    );
    assert_eq!(
        clock_of_row(
            &fut_row(90_032, "MCX", "FUTCOM", "GOLD", 0),
            TODAY,
            SessionKind::Regular
        ),
        Err(CloseRefusal::BadDate)
    );

    // Unauthorized MCX rows and futures-only MCX appearing as OPTFUT MUST fail closed.
    for refused in [
        fut_row(90_040, "MCX", "FUTCOM", "CARDAMOM", TODAY),
        fut_row(90_041, "MCX", "FUTCOM", "MENTHAOIL", TODAY),
        fut_row(90_042, "MCX", "FUTCOM", "GOLDMINI", TODAY),
        fut_row(90_043, "MCX", "FUTCOM", "RUBBER", TODAY),
        fut_row(90_044, "MCX", "FUTCOM", "COTTONCANDY", TODAY),
        fut_row(90_045, "MCX", "FUTCOM", "GOLD\n", TODAY),
        mcx_opt_row(90_046, "ALUMINIUM", TODAY),
        mcx_opt_row(90_047, "LEAD", TODAY),
        mcx_opt_row(90_048, "GOLDTEN", TODAY),
        mcx_opt_row(90_049, "CARDAMOM", TODAY),
        row(90_050, "MCX", "OPTIDX", TODAY),
    ] {
        assert_eq!(
            clock_of_row(&refused, TODAY, SessionKind::Regular),
            Err(CloseRefusal::VenueNotCovered),
            "{refused:?}"
        );
    }
}

#[test]
fn test_wave47_mcx_order_independent_ambiguity_expired_precedence_and_entry_refusal() {
    let expired = 20261124_u32;
    let mcx = |id: u64| (id, ExchangeSegment::McxComm);

    // 1. Live-vs-live MCX collisions collapse to Ambiguous in BOTH row orders:
    //    - same id, same expiry, same close, FUTCOM vs OPTFUT
    //    - same id, same expiry, same close, GOLD vs SILVER
    //    - live authorized GOLD vs live unauthorized CARDAMOM
    //    - live authorized GOLD vs control-char "GOLD\n"
    let gold_fut = fut_row(91_001, "MCX", "FUTCOM", "GOLD", TODAY);
    let gold_opt = mcx_opt_row(91_001, "GOLD", TODAY);
    let silver_fut = fut_row(91_002, "MCX", "FUTCOM", "SILVER", TODAY);
    let gold_fut_2 = fut_row(91_002, "MCX", "FUTCOM", "GOLD", TODAY);
    let gold_fut_3 = fut_row(91_003, "MCX", "FUTCOM", "GOLD", TODAY);
    let cardamom_live = fut_row(91_003, "MCX", "FUTCOM", "CARDAMOM", TODAY);
    let gold_fut_4 = fut_row(91_004, "MCX", "FUTCOM", "GOLD", TODAY);
    let gold_ctrl = fut_row(91_004, "MCX", "FUTCOM", "GOLD\n", TODAY);

    // 2. Expired or zero-expiry unauthorized MCX yields to live authorized MCX in BOTH orders.
    let cardamom_expired = fut_row(91_010, "MCX", "FUTCOM", "CARDAMOM", expired);
    let gold_live_10 = fut_row(91_010, "MCX", "FUTCOM", "GOLD", TODAY);
    let cardamom_zero = fut_row(91_011, "MCX", "FUTCOM", "CARDAMOM", 0);
    let gold_live_11 = mcx_opt_row(91_011, "GOLD", TODAY);

    // 3. Exact duplicate live MCX row stays idempotent.
    let gold_dup = fut_row(91_012, "MCX", "FUTCOM", "GOLD", TODAY);

    // 4. Composite-key isolation: id 1 simultaneously on NSE (15:30), BSE SENSEX (15:30), MCX (23:55).
    let nse_id1 = row(1, "NSE", "OPTIDX", TODAY);
    let bse_id1 = fut_row(1, "BSE", "FUTIDX", "SENSEX", TODAY);
    let mcx_id1 = fut_row(1, "MCX", "FUTCOM", "GOLD", TODAY);

    let forward = vec![
        gold_fut,
        gold_opt,
        silver_fut,
        gold_fut_2,
        gold_fut_3,
        cardamom_live,
        gold_fut_4,
        gold_ctrl,
        cardamom_expired,
        gold_live_10,
        cardamom_zero,
        gold_live_11,
        gold_dup.clone(),
        gold_dup,
        nse_id1,
        bse_id1,
        mcx_id1,
    ];
    let mut reverse = forward.clone();
    reverse.reverse();

    for rows in [forward, reverse] {
        let b = ContractClockBook::new();
        assert!(b.publish(&rows, TODAY, SessionKind::Regular));
        assert_eq!(
            b.clock(mcx(91_001), day_number()),
            Err(ClockUnknown::Ambiguous)
        );
        assert_eq!(
            b.clock(mcx(91_002), day_number()),
            Err(ClockUnknown::Ambiguous)
        );
        assert_eq!(
            b.clock(mcx(91_003), day_number()),
            Err(ClockUnknown::Ambiguous)
        );
        assert_eq!(
            b.clock(mcx(91_004), day_number()),
            Err(ClockUnknown::Ambiguous)
        );
        assert_eq!(
            b.clock(mcx(91_010), day_number())
                .map(|c| c.close_today_ist_secs - midnight()),
            Ok(H23_55),
            "expired unauthorized MCX must yield to live GOLD FUTCOM"
        );
        assert_eq!(
            b.clock(mcx(91_011), day_number())
                .map(|c| c.close_today_ist_secs - midnight()),
            Ok(H23_55),
            "zero-expiry unauthorized MCX must yield to live GOLD OPTFUT"
        );
        assert_eq!(
            b.clock(mcx(91_012), day_number())
                .map(|c| c.close_today_ist_secs - midnight()),
            Ok(H23_55)
        );
        // Composite-key isolation across NSE, BSE, MCX for security_id=1.
        assert_eq!(
            b.clock(fno(1), day_number())
                .map(|c| c.close_today_ist_secs - midnight()),
            Ok(H15_30)
        );
        assert_eq!(
            b.clock((1, ExchangeSegment::BseFno), day_number())
                .map(|c| c.close_today_ist_secs - midnight()),
            Ok(H15_30)
        );
        assert_eq!(
            b.clock(mcx(1), day_number())
                .map(|c| c.close_today_ist_secs - midnight()),
            Ok(H23_55)
        );

        // Winter entry_refusal: NSE expiring stops at 15:30; MCX runs to 23:55.
        assert_eq!(
            b.entry_refusal(
                fno(1),
                day_number(),
                midnight() + H15_30,
                midnight() + H15_30 + 60
            ),
            Some(EntryRefusal::Closing(TimeLeft::Ended))
        );
        assert_eq!(
            b.entry_refusal(
                mcx(1),
                day_number(),
                midnight() + 22 * 3_600,
                midnight() + 22 * 3_600 + 60
            ),
            None
        );
        assert_eq!(
            b.entry_refusal(
                mcx(1),
                day_number(),
                midnight() + H23_55 - 60,
                midnight() + H23_55
            ),
            None
        );
        assert_eq!(
            b.entry_refusal(
                mcx(1),
                day_number(),
                midnight() + H23_55 - 59,
                midnight() + H23_55 + 1
            ),
            Some(EntryRefusal::Closing(TimeLeft::Left { secs: 59 }))
        );
    }

    // Summer entry_refusal: MCX closes at 23:30 IST (not 23:55).
    let summer = 20260715_u32;
    let summer_mid = ist_midnight_secs(summer).expect("summer");
    let summer_day_num = summer_mid / SECS_PER_DAY;
    let b_summer = ContractClockBook::new();
    assert!(b_summer.publish(
        &[
            row(1, "NSE", "OPTIDX", summer),
            mcx_opt_row(1, "GOLD", summer),
        ],
        summer,
        SessionKind::Regular,
    ));
    assert_eq!(
        b_summer.entry_refusal(
            mcx(1),
            summer_day_num,
            summer_mid + H23_30 - 60,
            summer_mid + H23_30
        ),
        None
    );
    assert_eq!(
        b_summer.entry_refusal(
            mcx(1),
            summer_day_num,
            summer_mid + H23_30 - 59,
            summer_mid + H23_30 + 1
        ),
        Some(EntryRefusal::Closing(TimeLeft::Left { secs: 59 }))
    );
    // NSE untouched on summer day: stops at 15:30.
    assert_eq!(
        b_summer.entry_refusal(
            fno(1),
            summer_day_num,
            summer_mid + H15_30,
            summer_mid + H15_30 + 60
        ),
        Some(EntryRefusal::Closing(TimeLeft::Ended))
    );
}
