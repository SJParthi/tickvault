//! Tests for `contract_clock_book`.

use super::*;
use proptest::prelude::*;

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

/// The one test that writes the process-wide book. Another test of this
/// binary may have installed a calendar, so each session answer is accepted
/// with the clock that belongs to it.
#[test]
fn test_publish_for_attach_fills_the_global_book_with_session_kind_of_the_day() {
    // A day no other test uses.
    let day = 20291231;
    let list = [row(1, "NSE", "OPTIDX", day)];
    publish_for_attach(
        &list,
        &[SubscribeInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseFno,
        }],
        day,
    );
    let number = ist_midnight_secs(day).expect("date") / SECS_PER_DAY;
    let answer = global().clock(fno(1), number);
    match session_kind_of(date_of(day)) {
        SessionKind::Regular => assert!(answer.is_ok()),
        SessionKind::Special => assert_eq!(
            answer,
            Err(ClockUnknown::Refused(CloseRefusal::SpecialSession))
        ),
        SessionKind::Unknown => assert_eq!(
            answer,
            Err(ClockUnknown::Refused(CloseRefusal::CalendarUnknown))
        ),
    }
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
    let args = attach.get(call..call + 160).unwrap_or("");
    assert!(args.contains("&named_rows,"), "{args}");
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
