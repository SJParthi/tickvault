#![cfg(test)]
//! Tests of [`super`].

use super::super::tests::morning;
use super::*;
use chrono::NaiveDate;
use std::sync::Arc;
use tickvault_common::contract_clock::DerivativeKind;
use tickvault_common::moneyness::OptionLeg;
use tickvault_common::option_chain::pcr::pcr_of;
use tickvault_common::option_chain::{ChainGroup, Unknown, blank_row};

const NINE: Option<(i64, i64)> = Some((DOORS_OPEN_SECS_OF_DAY, DOORS_CLOSE_SECS_OF_DAY));

fn at(hour: i64, minute: i64) -> Morning {
    let mut m = morning(NaiveDate::from_ymd_opt(2026, 12, 24).expect("a date"));
    m.now_ist_secs -= m.now_ist_secs.rem_euclid(SECS_PER_DAY);
    m.now_ist_secs += hour * 3_600 + minute * 60;
    m
}

fn group(name: &str, spot_paise: Option<i64>) -> ChainGroup {
    ChainGroup {
        underlying: Arc::from(name),
        underlying_key: None,
        option_segment: 2,
        kind: DerivativeKind::Stock,
        expiry_ymd: 20_261_229,
        ends_ist_secs: Err(Unknown::NoClosingTime),
        spot_paise,
        spot_trade_ist_secs: None,
        at_the_money_paise: Err(Unknown::NoSpot),
        strikes_listed: 1,
        contracts_listed: 1,
        contracts_watched: 1,
        pcr: pcr_of(&[]),
        history: Arc::from([]),
        rows: 0..0,
    }
}

/// Two names, one with no price; two contracts, one heard.
fn chain(m: &Morning) -> ChainSnapshot {
    let mut rows = vec![
        blank_row(1, 100_000, OptionLeg::Ce),
        blank_row(2, 100_000, OptionLeg::Pe),
        blank_row(3, 105_000, OptionLeg::Ce),
    ];
    for r in &mut rows[..2] {
        r.watched = true;
        r.lot = Some(65);
    }
    rows[2].watched = false;
    rows[0].updated_ist_ns = Some(1);
    rows[1].updated_ist_ns = None;
    ChainSnapshot {
        minute_ist_secs: m.now_ist_secs - 60,
        built_ist_ns: m.now_ist_secs * 1_000_000_000,
        since_ist_ns: None,
        packets_missed: 0,
        unplaced: 0,
        old_after_secs: 5,
        groups: vec![group("SAIL", None), group("SBIN", Some(100_000))],
        rows,
    }
}

fn states(lines: &[MorningLine]) -> [LineState; 2] {
    [lines[0].state, lines[1].state]
}

#[test]
fn test_from_chain_is_not_known_before_ten_past_nine_or_without_todays_picture() {
    let early = at(9, 9);
    let not = [LineState::NotKnown; 2];
    assert_eq!(states(&from_chain(Some(&chain(&early)), &early, NINE)), not);
    let m = at(9, 10);
    assert_eq!(states(&from_chain(None, &m, NINE)), not);
    let mut yesterdays = chain(&m);
    yesterdays.minute_ist_secs -= SECS_PER_DAY;
    assert_eq!(states(&from_chain(Some(&yesterdays), &m, NINE)), not);
    assert_eq!(states(&from_chain(Some(&chain(&m)), &m, None)), not);
}

#[test]
fn test_from_chain_a_missing_price_is_a_fault_only_after_the_open() {
    let m = at(9, 10);
    let lines = from_chain(Some(&chain(&m)), &m, NINE);
    assert_eq!(states(&lines), [LineState::Good, LineState::NotKnown]);
    assert_eq!(lines[0].text, "2 option contracts.");
    assert_eq!(
        lines[1].text,
        "1 of 2 shares and indices have a price today."
    );
    assert_eq!(lines[1].details[0], "No price: SAIL");
    assert_eq!(
        lines[1].details[1],
        "1 option contracts have sent an update."
    );
    let m = at(9, 16);
    let late = from_chain(Some(&chain(&m)), &m, NINE);
    assert_eq!(late[1].state, LineState::NeedsLook);
    let mut all = chain(&m);
    all.groups[0].spot_paise = Some(1);
    assert_eq!(from_chain(Some(&all), &m, NINE)[1].state, LineState::Good);
    let mut none = chain(&at(9, 10));
    none.groups[1].spot_paise = None;
    assert_eq!(prices_line(&none, false).state, LineState::NeedsLook);
}

#[test]
fn test_from_chain_never_calls_a_stopped_feed_good() {
    let good = |m: &Morning| {
        let mut c = chain(m);
        c.groups[0].spot_paise = Some(1);
        c.groups[1].spot_trade_ist_secs = Some(m.now_ist_secs - 30);
        c
    };
    let noon = at(12, 0);
    let answer = |c: Option<&ChainSnapshot>, m: &Morning| from_chain(c, m, NINE);
    assert_eq!(
        states(&answer(Some(&good(&noon)), &noon)),
        [LineState::Good; 2]
    );
    // The last picture is of 11:51.
    let mut old = good(&noon);
    old.minute_ist_secs = noon.now_ist_secs - 540;
    let l = answer(Some(&old), &noon);
    assert_eq!(states(&l), [LineState::NotKnown, LineState::NeedsLook]);
    assert_eq!(l[1].text, "No option price has come in since 11:51 AM.");
    // Options arrive and shares and indices stopped.
    let mut no_spot = good(&noon);
    no_spot.groups[1].spot_trade_ist_secs = Some(noon.now_ist_secs - 540);
    let l = answer(Some(&no_spot), &noon);
    assert_eq!(states(&l), [LineState::Good, LineState::NeedsLook]);
    assert!(l[1].text.ends_with("than 11:51 AM."), "{}", l[1].text);
    // Nothing at all by now is a fault; at 09:12 it is not known.
    let none = [LineState::NotKnown, LineState::NeedsLook];
    assert_eq!(states(&answer(None, &noon)), none);
    assert_eq!(states(&answer(None, &at(9, 12))), [LineState::NotKnown; 2]);
    // After the close the day's last picture is as new as one can be.
    let evening = at(16, 20);
    let mut last = good(&at(15, 30));
    last.minute_ist_secs = at(15, 29).now_ist_secs;
    assert_eq!(states(&answer(Some(&last), &evening)), [LineState::Good; 2]);
    last.minute_ist_secs = at(15, 20).now_ist_secs;
    assert_eq!(states(&answer(Some(&last), &evening)), none);
}

#[test]
fn test_listening_line_finds_each_fault_and_ignores_unwatched_rows() {
    let m = at(9, 30);
    let ymd = ymd_of(m.day);
    let good = chain(&m);
    assert_eq!(listening_line(&good, ymd).state, LineState::Good);
    let faulty = |change: fn(&mut ChainSnapshot)| {
        let mut c = good.clone();
        change(&mut c);
        listening_line(&c, ymd)
    };
    for l in [
        faulty(|c| c.rows[0].expiry_ymd = 20_261_222),
        faulty(|c| c.rows[0].lot = None),
        faulty(|c| c.rows[0].lot_in_doubt = true),
        faulty(|c| c.unplaced = 1),
    ] {
        assert_eq!(l.state, LineState::NeedsLook);
        assert_eq!(l.details.len(), 1, "{:?}", l.details);
        assert!(l.details[0].starts_with("1 "));
    }
    assert_eq!(
        faulty(|c| c.rows.clear()).state,
        LineState::NeedsLook,
        "listening to nothing is not good"
    );
}

#[test]
fn test_doors_and_lines_follow_the_day_and_the_switch() {
    let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).expect("a date");
    let m = at(9, 30);
    assert_eq!(doors(&m.calendar, m.day), NINE);
    assert_eq!(doors(&m.calendar, day(2026, 12, 27)), None);
    let (start, end) = doors(&m.calendar, day(2026, 11, 8)).expect("a Muhurat day");
    assert!(start > DOORS_OPEN_SECS_OF_DAY && end > start);
    let mut off = (*m.config).clone();
    off.option_chain.enabled = false;
    let m = Morning {
        config: Arc::new(off),
        ..m
    };
    let lines = lines(&m);
    assert_eq!(states(&lines), [LineState::NotKnown; 2]);
    assert!(lines[0].text.contains("switched off"));
}
