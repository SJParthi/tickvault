//! Tests for the paper chain's contract-close gate (`[live_fill]
//! contract_close_gate`).

use super::*;
use crate::contract_clock_book::{ContractClockBook, REASON_CLOSE_UNKNOWN};
use crate::dhan_contract_universe::ContractRow;
use proptest::prelude::*;
use tickvault_common::contract_clock::{SessionKind, ist_midnight_secs};

/// An index expiry day after the 2026-12-07 change.
const EXPIRY: u32 = 20261229;
const EXPIRING_INDEX: u64 = 52_175;
const LATER_INDEX: u64 = 52_176;
const UNLISTED: u64 = 52_177;
const H15_30: i64 = 55_800;
const H15_45: i64 = 56_700;

fn day() -> i64 {
    ist_midnight_secs(EXPIRY).expect("date")
}

fn option_key(security_id: u64) -> InstrumentKey {
    InstrumentKey {
        security_id,
        exchange_segment: 2,
    }
}

fn file_row(id: u64, expiry: u32) -> ContractRow {
    ContractRow {
        i: id,
        x: "NSE".to_owned(),
        c: "OPTIDX".to_owned(),
        e: expiry,
        s: 2_400_000,
        l: "CE".to_owned(),
        u: "NIFTY".to_owned(),
        z: 65,
    }
}

fn option_chain(gate: bool) -> LiveFillChain<Recorder> {
    let mut s = setup(true);
    s.trading_day = day() / 86_400;
    s.universe = vec![key()];
    for id in [EXPIRING_INDEX, LATER_INDEX, UNLISTED] {
        s.universe.push(option_key(id));
        s.contracts.insert(
            option_key(id),
            ContractSpec {
                tick_paise: 5,
                lot_size: 1,
                symbol: "OPT".to_owned(),
            },
        );
    }
    let mut c =
        LiveFillChain::new(Recorder::default(), s, params(), (day() + 32_400) * NS).expect("chain");
    // As if every instrument had been listened to from the open.
    c.first_seen_secs.iter_mut().for_each(|v| *v = i64::MIN);
    if gate {
        let book: &'static ContractClockBook = Box::leak(Box::new(ContractClockBook::new()));
        let rows = [
            file_row(EXPIRING_INDEX, EXPIRY),
            file_row(LATER_INDEX, 20270105),
        ];
        assert!(book.publish(&rows, EXPIRY, SessionKind::Regular));
        c.set_contract_clock(book);
    }
    c
}

/// A one-minute candle ending at `end` seconds of the day.
fn minute_bar(k: InstrumentKey, end: i64) -> ClosedBar {
    let end = day() + end;
    ClosedBar {
        key: k,
        frame_index: 1,
        frame_secs: 60,
        bucket_open_secs: end - 60,
        bucket_end_secs: end,
        open: 100.0,
        high: 101.0,
        low: 99.0,
        close: 100.0,
        volume: 1_000,
        tick_count: 60,
        last_tick_exchange_secs: end - 1,
        last_tick_receipt_ns: (end - 1) * NS + 300_000_000,
        close_by: CloseBy::Clock,
        trigger_ns: (end + 1) * NS,
        close_delay_ns: NS,
    }
}

/// Decides one intent and returns the chain and its Reject reasons.
fn decide(
    gate: bool,
    k: InstrumentKey,
    end: i64,
    kind: IntentKind,
) -> (LiveFillChain<Recorder>, Vec<String>) {
    let mut c = option_chain(gate);
    let mut i = intent(k, Side::Buy);
    i.kind = kind;
    c.decide(&i, &minute_bar(k, end));
    let mut out = Vec::new();
    c.drain_outputs(|o| out.push(o));
    let reasons = events(&out)
        .into_iter()
        .filter(|e| e.0 == LiveOrderEventKind::Reject)
        .filter_map(|e| e.2)
        .collect();
    (c, reasons)
}

#[test]
fn test_set_contract_clock_refuses_an_entry_whose_window_outlives_its_contract() {
    // The candle ending 15:30:00 needs trades up to 15:31:00.
    let (c, reasons) = decide(true, option_key(EXPIRING_INDEX), H15_30, IntentKind::Entry);
    assert_eq!(reasons, vec!["contract_closing;minutes_left=0".to_owned()]);
    assert_eq!(c.held_orders(), 0);
    assert_eq!(c.counters().entries_blocked_contract_close, 1);
    assert_eq!(c.counters().refused, 1);
    // The same second on an option that expires later is held as before.
    let (c, reasons) = decide(true, option_key(LATER_INDEX), H15_30, IntentKind::Entry);
    assert!(reasons.is_empty(), "{reasons:?}");
    assert_eq!(c.held_orders(), 1);
    assert_eq!(c.counters().entries_blocked_contract_close, 0);
}

#[test]
fn test_contract_close_gate_off_changes_nothing() {
    for id in [EXPIRING_INDEX, LATER_INDEX, UNLISTED] {
        let (c, reasons) = decide(false, option_key(id), H15_30, IntentKind::Entry);
        assert!(reasons.is_empty(), "{id}: {reasons:?}");
        assert_eq!(c.held_orders(), 1);
        assert_eq!(c.counters().entries_blocked_contract_close, 0);
    }
}

#[test]
fn test_contract_close_gate_refuses_an_unknown_close_and_ignores_a_stock() {
    let (c, reasons) = decide(true, option_key(UNLISTED), 40_020, IntentKind::Entry);
    assert_eq!(reasons, vec![format!("{REASON_CLOSE_UNKNOWN}:not_listed")]);
    assert_eq!(c.held_orders(), 0);
    let (c, reasons) = decide(true, key(), H15_30, IntentKind::Entry);
    assert!(reasons.is_empty(), "{reasons:?}");
    assert_eq!(c.held_orders(), 1);
}

#[test]
fn test_contract_close_gate_never_touches_an_exit() {
    for id in [EXPIRING_INDEX, UNLISTED] {
        for end in [H15_30 - 60, H15_30, H15_45] {
            let run = |gate: bool| {
                let mut c = option_chain(gate);
                c.on_position_report(&PositionReport {
                    signal_id: None,
                    security_id: id,
                    segment: 2,
                    expected_shares: 0,
                    runtime_net_shares: 10,
                    runtime_before_shares: None,
                    booked_avg_paise: None,
                });
                let mut i = intent(option_key(id), Side::Sell);
                i.kind = IntentKind::Exit;
                c.decide(&i, &minute_bar(option_key(id), end));
                let mut out = Vec::new();
                c.drain_outputs(|o| out.push(o));
                (c.held_orders(), format!("{:?}", events(&out)))
            };
            let on = run(true);
            assert_eq!(on, run(false), "{id} at {end}");
            assert_eq!(on.0, 1, "the exit is held for its fill: {on:?}");
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    /// The expiring option's entry is let through exactly while its 60 s
    /// window ends by 15:30:00, for every candle end of the last hour.
    #[test]
    fn proptest_contract_close_gate_opens_until_the_window_no_longer_fits(
        end in (H15_30 - 3_600)..(H15_45 + 60),
    ) {
        let (c, reasons) = decide(true, option_key(EXPIRING_INDEX), end, IntentKind::Entry);
        prop_assert_eq!(c.held_orders() == 1, end + 60 <= H15_30, "{:?}", reasons);
    }
}
