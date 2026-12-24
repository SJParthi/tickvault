#![cfg(test)]
//! Tests of [`super`].

use proptest::prelude::*;

use tickvault_common::contract_clock::SessionKind;

use super::super::fixture::{NIFTY_IDS, NS, chain, facts, packet, ten, watched};
use super::super::keeper::{ChainKeeper, Moment};
use super::super::layout::build_layout;
use super::*;

/// Contract with a bid of 10.00 and an ask of 10.10 that came at `at`, and
/// 1,000 shares traded so far.
fn before(at: i64) -> Reading {
    Reading {
        updated_ist_ns: Some(at * NS),
        last_paise: Some(1_005),
        last_trade_ist_secs: Some(at - 1),
        day_volume: Some(1_000),
        bid_paise: Some(1_000),
        ask_paise: Some(1_010),
        book_ist_ns: Some(at * NS),
        ..Reading::default()
    }
}

/// A state that has counted up to 1,000 shares and has a whole minute open.
fn counting() -> FlowState {
    FlowState {
        counted_to: Some(1_000),
        ..FlowState::default()
    }
}

fn counts(buyer: u32, seller: u32, not_known: u32) -> Known<FlowMinute> {
    Ok(FlowMinute {
        buyer,
        seller,
        not_known,
    })
}

/// One packet with 65 shares in its newest trade and `traded` since the last.
fn judged(b: &Reading, last: f32, traded: u32) -> Known<FlowMinute> {
    let mut flow = counting();
    flow.note(b, &packet(1, ten(), last, 1_000 + traded));
    flow.close_minute(ten())
}

#[test]
fn test_note_judges_the_newest_trade_at_the_two_prices_to_the_paisa() {
    let b = before(ten());
    for (last, want) in [
        (10.10, counts(65, 0, 0)),
        (10.15, counts(65, 0, 0)),
        (10.00, counts(0, 65, 0)),
        (9.95, counts(0, 65, 0)),
        // Between the prices: no side, not the nearer one.
        (10.09, counts(0, 0, 65)),
        (10.01, counts(0, 0, 65)),
    ] {
        assert_eq!(judged(&b, last, 65), want, "{last}");
    }
}

#[test]
fn test_note_gives_the_other_shares_no_side() {
    let b = before(ten());
    assert_eq!(judged(&b, 10.10, 6_500), counts(65, 0, 6_435));
    assert_eq!(judged(&b, 10.00, 66), counts(0, 65, 1));
    // No new trade: nothing is counted.
    assert_eq!(judged(&b, 10.10, 0), counts(0, 0, 0));
    // A newest trade bigger than all that traded cannot be right.
    assert_eq!(judged(&b, 10.10, 64), counts(0, 0, 64));
}

#[test]
fn test_note_with_no_fair_bid_and_ask_says_not_known() {
    let fair = before(ten());
    let late = |secs: i64| before(ten() - secs);
    assert_eq!(judged(&late(2), 10.10, 65), counts(65, 0, 0));
    for (what, b) in [
        ("prices too old", late(3)),
        ("prices from after the trade", late(-3)),
        (
            "no prices",
            Reading {
                book_ist_ns: None,
                ..fair
            },
        ),
        (
            "no bid",
            Reading {
                bid_paise: None,
                ..fair
            },
        ),
        (
            "no ask",
            Reading {
                ask_paise: None,
                ..fair
            },
        ),
        (
            "the same price",
            Reading {
                bid_paise: Some(1_010),
                ..fair
            },
        ),
        (
            "crossed",
            Reading {
                bid_paise: Some(1_020),
                ..fair
            },
        ),
        (
            "a packet was lost",
            Reading {
                loss_seq: 1,
                ..fair
            },
        ),
    ] {
        assert_eq!(judged(&b, 10.10, 65), counts(0, 0, 65), "{what}");
    }
    for no_price in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        assert_eq!(judged(&fair, no_price, 65), counts(0, 0, 65), "{no_price}");
    }
}

/// The picture of 09:59 is made at 10:00:02, after shares of 10:00 arrived.
#[test]
fn test_close_minute_leaves_the_next_minutes_shares_for_it() {
    let mut flow = counting();
    flow.note(&before(ten() - 1), &packet(1, ten() - 1, 10.10, 1_065));
    flow.note(&before(ten()), &packet(1, ten(), 10.10, 1_195));
    assert_eq!(flow.close_minute(ten() - 60), counts(65, 0, 0));
    assert_eq!(flow.close_minute(ten()), counts(65, 0, 65));
    // Heard only from 10:01 on: 10:00 has no count, and keeps none back.
    flow.note(&before(ten() + 60), &packet(1, ten() + 60, 10.10, 1_260));
    assert_eq!(flow.close_minute(ten()), Err(Unknown::NotWorkedOut));
    // No picture was made of 10:01: it goes with the next one.
    flow.note(&before(ten() + 120), &packet(1, ten() + 120, 10.10, 1_325));
    assert_eq!(flow.close_minute(ten() + 120), counts(130, 0, 0));
}

#[test]
fn test_joined_is_whole_only_when_no_stretch_was_partly_heard() {
    let m = |buyer| FlowMinute {
        buyer,
        ..FlowMinute::default()
    };
    for (a, b, want) in [
        (Covers::Nothing, Covers::Nothing, Covers::Nothing),
        (Covers::Nothing, Covers::All, Covers::All),
        (Covers::All, Covers::Nothing, Covers::All),
        (Covers::Part, Covers::All, Covers::Part),
        (Covers::All, Covers::Part, Covers::Part),
    ] {
        assert_eq!(joined((m(1), a), (m(2), b)), (m(3), want), "{a:?} {b:?}");
    }
}

#[test]
fn test_close_minute_with_no_packet_is_not_a_count_of_zero() {
    let mut flow = counting();
    assert_eq!(flow.close_minute(ten()), Err(Unknown::NotWorkedOut));
    flow.note(&before(ten()), &packet(1, ten(), 10.10, 1_065));
    assert_eq!(flow.close_minute(ten()), counts(65, 0, 0));
    assert_eq!(flow.close_minute(ten()), Err(Unknown::NotWorkedOut));
}

/// A restart at 10:00: the morning's volume is not put on 10:00, and the
/// partial minute is left out.
#[test]
fn test_the_first_packet_after_a_restart_only_marks_where_to_start() {
    let mut flow = FlowState::default();
    flow.note(&Reading::default(), &packet(1, ten(), 10.10, 1_000));
    flow.note(&before(ten()), &packet(1, ten(), 10.10, 1_065));
    assert_eq!(flow.close_minute(ten()), Err(Unknown::NotWorkedOut));
    flow.note(&before(ten()), &packet(1, ten(), 10.10, 1_130));
    assert_eq!(flow.close_minute(ten()), counts(65, 0, 0));
}

/// Heard before its first trade of the day (yesterday's trade is still the
/// newest one): the whole first volume is of today and is counted.
#[test]
fn test_the_first_trade_of_the_day_is_counted_whole() {
    let mut flow = FlowState::default();
    let mut quiet = packet(1, ten() - 86_400, 10.10, 777);
    quiet.received_ist_ns = ten() * NS;
    flow.note(&Reading::default(), &quiet);
    assert_eq!(flow.close_minute(ten()), counts(0, 0, 0), "heard, no trade");
    let untraded = Reading {
        last_trade_ist_secs: None,
        day_volume: None,
        ..before(ten())
    };
    flow.note(&untraded, &packet(1, ten(), 10.10, 195));
    assert_eq!(flow.close_minute(ten()), counts(65, 0, 130));
}

#[test]
fn test_a_ticker_has_no_volume_and_a_volume_that_went_back_starts_again() {
    let mut flow = counting();
    let mut ticker = packet(1, ten(), 10.10, 0);
    ticker.kind = PacketKind::Ticker;
    flow.note(&before(ten()), &ticker);
    assert_eq!(flow.close_minute(ten()), Err(Unknown::NotWorkedOut));
    flow.note(&before(ten()), &packet(1, ten(), 10.10, 100));
    assert_eq!(flow.close_minute(ten()), Err(Unknown::NotWorkedOut));
    flow.note(&before(ten()), &packet(1, ten(), 10.10, 165));
    assert_eq!(flow.close_minute(ten()), counts(65, 0, 0));
}

/// Through the keeper: a late copy is not counted, and each contract's minute
/// is on its own row of the picture.
#[test]
fn test_the_picture_carries_each_contracts_minute() {
    let ids = [NIFTY_IDS, NIFTY_IDS + 1];
    let table = facts(&chain(
        "OPTIDX",
        "NIFTY",
        20_261_229,
        &[2_400_000],
        NIFTY_IDS,
    ));
    let mut keeper = ChainKeeper::new(0.10, 5);
    keeper.roll_to(ten() / 86_400);
    keeper.set_layout(build_layout(&table, &watched(&ids), |_| None));
    let mut minute_ist_secs = ten();
    let mut flows = |keeper: &mut ChainKeeper| {
        minute_ist_secs += 60;
        let moment = Moment {
            now_ist_ns: (minute_ist_secs + 62) * NS,
            minute_ist_secs,
            session: SessionKind::Regular,
            packets_missed: 0,
        };
        let picture = keeper.picture(&moment, |_| None, None, || {});
        let rows = picture.expect("a chain to show").rows;
        [rows[0].flow, rows[1].flow]
    };
    let nothing = Err(Unknown::NotWorkedOut);
    keeper.on_packet(&packet(ids[0], ten(), 100.0, 650), None);
    assert_eq!(flows(&mut keeper), [nothing, Err(Unknown::NoPacketYet)]);
    // Quoted 99.50 to 100.50; then one trade at 100.50 and 65 shares unseen.
    let newer = packet(ids[0], ten() + 1, 100.5, 780);
    keeper.on_packet(&newer, None);
    keeper.on_packet(&newer, None);
    keeper.on_packet(&packet(ids[0], ten(), 90.0, 700), None);
    assert_eq!(
        flows(&mut keeper),
        [counts(65, 0, 65), Err(Unknown::NoPacketYet)]
    );
}

/// A size that is not whole lots wrapped on the wire: no side is shown for it.
#[test]
fn test_the_picture_gives_no_side_to_a_size_that_cannot_be_right() {
    let table = facts(&chain(
        "OPTIDX",
        "NIFTY",
        20_261_229,
        &[2_400_000],
        NIFTY_IDS,
    ));
    let mut keeper = ChainKeeper::new(0.10, 5);
    keeper.roll_to(ten() / 86_400);
    keeper.set_layout(build_layout(&table, &watched(&[NIFTY_IDS]), |_| None));
    let moment = |minute_ist_secs| Moment {
        now_ist_ns: (minute_ist_secs + 62) * NS,
        minute_ist_secs,
        session: SessionKind::Regular,
        packets_missed: 0,
    };
    keeper.on_packet(&packet(NIFTY_IDS, ten(), 100.0, 650), None);
    let first = keeper
        .picture(&moment(ten()), |_| None, None, || {})
        .expect("a chain to show");
    let lot = first.rows[0].lot.expect("the fixture has a lot");
    // 65,536 + 6 shares in one trade: the wire says 6.
    let mut big = packet(NIFTY_IDS, ten() + 60, 100.5, 650 + 65_542);
    big.received_ist_ns = (ten() + 60) * NS;
    big.last_qty = 6;
    assert!(!6u32.is_multiple_of(lot));
    let mut near = packet(NIFTY_IDS, ten() + 59, 100.0, 650);
    near.received_ist_ns = (ten() + 59) * NS;
    keeper.on_packet(&near, None);
    keeper.on_packet(&big, None);
    let next = keeper
        .picture(&moment(ten() + 60), |_| None, None, || {})
        .expect("a chain to show");
    assert_eq!(next.rows[0].flow, counts(0, 0, 65_542));
}

proptest! {
    /// Each packet's shares are in the picture of the minute it arrived in,
    /// though every picture is made two seconds into the next one.
    #[test]
    fn proptest_shares_are_in_their_own_arrival_minute(
        steps in proptest::collection::vec((0i64..45, 0u32..5_000), 1..80),
    ) {
        let mut flow = counting();
        let mut volume = 1_000u32;
        let mut at = ten();
        let mut open = ten();
        let mut by_minute = std::collections::BTreeMap::<i64, u64>::new();
        let mut got = std::collections::BTreeMap::<i64, u64>::new();
        let mut close = |flow: &mut FlowState, minute: i64| {
            if let Ok(m) = flow.close_minute(minute) {
                got.insert(minute, m.total());
            }
        };
        for (wait, more) in steps {
            at += wait;
            while at >= open + 62 {
                close(&mut flow, open);
                open += 60;
            }
            volume += more;
            flow.note(&before(at), &packet(1, at, 10.10, volume));
            *by_minute.entry(at - at.rem_euclid(60)).or_default() += u64::from(more);
        }
        close(&mut flow, open);
        close(&mut flow, open + 60);
        prop_assert_eq!(got, by_minute);
    }

    /// Every share is counted once: the three numbers add up to what the day's
    /// volume moved, whatever the prices, sizes, times and losses.
    #[test]
    fn proptest_every_share_is_counted_once(
        steps in proptest::collection::vec(
            (0u32..200_000, any::<u16>(), 990i32..1_020, 0i64..6, 0u32..2, any::<bool>()),
            1..60,
        ),
    ) {
        let mut flow = counting();
        let mut volume = 1_000u32;
        let mut total = 0u64;
        for (more, newest, last, old, loss_seq, close) in steps {
            volume += more;
            #[allow(clippy::cast_precision_loss)]
            let mut p = packet(1, ten(), last as f32 / 100.0, volume);
            p.last_qty = newest;
            p.loss_seq = loss_seq;
            flow.note(&before(ten() - old), &p);
            if close {
                total += flow.close_minute(ten()).expect("whole").total();
            }
        }
        total += flow.close_minute(ten()).map_or(0, FlowMinute::total);
        prop_assert_eq!(total, u64::from(volume - 1_000));
    }
}
