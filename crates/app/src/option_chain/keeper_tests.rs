#![cfg(test)]
//! Tests of [`super`].

use std::cell::Cell;

use proptest::prelude::*;

use super::super::fixture::{NIFTY_IDS, NS, chain, facts, packet, ten, today, watched};
use super::super::layout::build_layout;
use super::*;

const EXPIRY: u32 = 20_261_229;
const NIFTY: ContractKey = (13, 0);
const CALL: ContractKey = (NIFTY_IDS, 2);

fn day() -> i64 {
    ten() / SECS_PER_DAY
}

/// A NIFTY chain of 11 strikes, 24,000 to 24,500, every contract watched.
fn keeper() -> ChainKeeper {
    let strikes: Vec<i64> = (0..11).map(|i| 2_400_000 + i * 5_000).collect();
    keeper_of("OPTIDX", "NIFTY", &strikes)
}

fn keeper_of(class: &str, underlying: &str, strikes: &[i64]) -> ChainKeeper {
    let ids: Vec<u64> = (NIFTY_IDS..).take(strikes.len() * 2).collect();
    let table = facts(&chain(class, underlying, EXPIRY, strikes, NIFTY_IDS));
    let mut k = ChainKeeper::new(0.10, 5);
    k.roll_to(day());
    k.set_layout(build_layout(&table, &watched(&ids), |_| Some(NIFTY)));
    k
}

fn moment(now: i64) -> Moment {
    Moment {
        now_ist_ns: now * NS,
        minute_ist_secs: now - 60,
        session: SessionKind::Regular,
        packets_missed: 0,
    }
}

fn picture(k: &mut ChainKeeper, spot: Option<i64>) -> ChainSnapshot {
    let spot = spot.map(|paise| Spot {
        paise,
        trade_ist_secs: ten(),
    });
    k.picture(&moment(ten() + 60), |_| spot, None, || {})
        .expect("a chain to show")
}

#[test]
fn test_on_packet_then_reading_holds_what_arrived() {
    let mut k = keeper();
    k.on_packet(&packet(CALL.0, ten(), 101.55, 6_500), Some(2_410_000));
    let r = k.reading(CALL).expect("held");
    assert_eq!((r.last_paise, r.day_volume), (Some(10_155), Some(6_500)));
    assert_eq!((r.bid_paise, r.ask_paise), (Some(10_105), Some(10_205)));
    assert_eq!(r.open_interest, OpenInterest::Held(1_300));
    assert_eq!(r.last_trade_ist_secs, Some(ten()));
    assert_eq!(r.spot_paise, Some(2_410_000));
    assert_eq!(k.reading((CALL.0, 8)), None, "the id alone is not the key");
}

/// A packet that waited in the socket ring while a later one was shed carries
/// the moved count already; the next one must still see a gap.
#[test]
fn test_note_loss_marks_what_waited_before_the_gap() {
    let mut k = keeper();
    k.note_loss(1, (ten() + 1) * NS);
    let mut p = packet(CALL.0, ten(), 100.0, 650);
    p.loss_seq = 1;
    k.on_packet(&p, None);
    assert_ne!(k.reading(CALL).map(|r| r.loss_seq), Some(1));
    // The same count again does not move that moment on.
    let mut later = packet(CALL.0, ten() + 2, 100.0, 715);
    later.loss_seq = 1;
    k.note_loss(1, (ten() + 3) * NS);
    k.on_packet(&later, None);
    assert_eq!(k.reading(CALL).map(|r| r.loss_seq), Some(1));
}

#[test]
fn test_on_packet_a_late_copy_changes_nothing() {
    let mut k = keeper();
    k.on_packet(&packet(CALL.0, ten(), 100.0, 6_500), None);
    let held = k.reading(CALL);
    for (at, volume) in [(ten() - 1, 9_000), (ten(), 6_499), (ten() - 86_400, 1)] {
        let mut late = packet(CALL.0, at, 90.0, volume);
        late.received_ist_ns = (ten() + 1) * NS;
        k.on_packet(&late, None);
        assert_eq!(k.reading(CALL), held, "{at} {volume}");
    }
    // The same trade again with a new book is not late.
    let mut again = packet(CALL.0, ten(), 100.0, 6_500);
    again.bid = 99.0;
    k.on_packet(&again, None);
    assert_eq!(k.reading(CALL).and_then(|r| r.bid_paise), Some(9_900));
}

/// Dhan sends yesterday's price and volume for a contract not traded today;
/// its bid, ask and open interest are of now.
#[test]
fn test_on_packet_yesterdays_trade_gives_no_price_and_no_volume() {
    let mut k = keeper();
    for at in [ten() - 86_400, ten() + 6] {
        let mut p = packet(CALL.0, at, 100.0, 6_500);
        p.received_ist_ns = ten() * NS;
        k.on_packet(&p, None);
        let r = k.reading(CALL).expect("held");
        assert_eq!((r.last_paise, r.day_volume), (None, None), "{at}");
        assert_eq!(r.bid_paise, Some(9_950));
        assert_eq!(r.open_interest, OpenInterest::Held(1_300));
    }
    // Five seconds ahead is only a clock's difference.
    let mut p = packet(CALL.0, ten() + 5, 100.0, 6_500);
    p.received_ist_ns = ten() * NS;
    k.on_packet(&p, None);
    assert_eq!(k.reading(CALL).and_then(|r| r.last_paise), Some(10_000));
}

#[test]
fn test_on_packet_missing_fields_are_unknown_never_zero() {
    let mut k = keeper();
    let mut p = packet(CALL.0, ten(), f32::NAN, 0);
    (p.bid, p.ask, p.open_interest) = (0.0, f32::INFINITY, 0);
    k.on_packet(&p, None);
    let r = k.reading(CALL).expect("held");
    assert_eq!((r.last_paise, r.day_volume), (None, None));
    assert_eq!((r.bid_paise, r.ask_paise), (None, None));
    assert_eq!(r.open_interest, OpenInterest::NoneReported);
    // A Ticker carries no volume, book or open interest: what is held stays.
    k.on_packet(&packet(CALL.0, ten() + 1, 100.0, 650), None);
    let mut ticker = packet(CALL.0, ten() + 2, 101.0, 0);
    ticker.kind = PacketKind::Ticker;
    k.on_packet(&ticker, None);
    let r = k.reading(CALL).expect("held");
    assert_eq!((r.last_paise, r.day_volume), (Some(10_100), Some(650)));
    assert_eq!(r.bid_paise, Some(9_950));
    // A side of the book that is gone is gone.
    let mut one_sided = packet(CALL.0, ten() + 3, 101.0, 650);
    one_sided.bid = 0.0;
    k.on_packet(&one_sided, None);
    let r = k.reading(CALL).expect("held");
    assert_eq!((r.bid_paise, r.ask_paise), (None, Some(10_150)));
}

#[test]
fn test_roll_to_a_new_day_forgets_and_another_days_packet_is_not_taken() {
    let mut k = keeper();
    k.on_packet(&packet(CALL.0, ten(), 100.0, 650), None);
    k.roll_to(day());
    assert!(k.reading(CALL).is_some(), "the same day keeps everything");
    k.roll_to(day() + 1);
    assert!(k.reading(CALL).is_none());
    k.on_packet(&packet(CALL.0, ten(), 100.0, 650), None);
    assert!(k.reading(CALL).is_none(), "yesterday's packet");
    assert!(
        k.picture(&moment(ten() + 86_400), |_| None, None, || {})
            .is_none(),
        "no contract list for the new day yet"
    );
}

/// brutex `crates/costs/src/{strike,moneyness}.rs` at commit
/// 4bbd37df547b38f47a14d8e1b970df85540a395f, tests
/// `the_source_offset_pins_land_on_the_source_answers`,
/// `a_half_step_tie_goes_down_to_the_rung_at_the_money_names` and
/// `the_direction_flips_the_sign_for_a_put_and_never_for_a_call`, copied by
/// value (that crate needs a newer Rust than this build). Their strikes that
/// are not on the 50 grid have no listed contract and are left out. Copy them
/// again whenever the pinned commit moves.
#[test]
fn test_picture_counts_steps_as_brutex_does_on_the_nifty_grid() {
    let strikes: Vec<i64> = (0..=600).map(|i| 2_250_000 + i * 5_000).collect();
    let mut k = keeper_of("OPTIDX", "NIFTY", &strikes);
    // (strike, spot, brutex's grid-relative offset)
    for (strike, spot, offset) in [
        (2_405_000, 2_400_000, 1),
        (5_000_000, 2_400_000, 520),
        (2_400_000, 2_400_000, 0),
        (2_375_000, 2_400_000, -5),
        (2_425_000, 2_400_000, 5),
        // A spot exactly halfway goes up, so only one strike is "at".
        (2_405_000, 2_402_500, 0),
        (2_400_000, 2_402_500, -1),
        (2_400_000, 2_402_499, 0),
    ] {
        let s = picture(&mut k, Some(spot));
        for row in s.rows.iter().filter(|r| r.strike_paise == strike) {
            let steps = match row.leg {
                OptionLeg::Ce => offset,
                OptionLeg::Pe => -offset,
            };
            let at = (strike, spot, row.leg);
            assert_eq!(row.steps_above_money, Some(offset), "{at:?}");
            assert_eq!(row.steps_from_money, Some(steps), "{at:?}");
            let class = match steps {
                0 => Moneyness::Atm,
                n if n < 0 => Moneyness::Itm,
                _ => Moneyness::Otm,
            };
            assert_eq!(row.class, class, "{at:?}");
            assert!(!row.differs_from_grid, "{at:?}");
        }
        let atm: Vec<&ChainRow> = s
            .rows
            .iter()
            .filter(|r| r.class == Moneyness::Atm)
            .collect();
        assert_eq!(atm.len(), 2, "one strike, its call and its put");
    }
}

/// The exchange's own list wins over the fixed gap, and the row says so.
#[test]
fn test_picture_counts_listed_strikes_and_marks_where_the_grid_differs() {
    // 24,100 is missing from this list.
    let mut k = keeper_of("OPTIDX", "NIFTY", &[2_400_000, 2_405_000, 2_415_000]);
    let s = picture(&mut k, Some(2_400_000));
    let calls: Vec<(Option<i32>, bool)> = s
        .rows
        .iter()
        .filter(|r| r.leg == OptionLeg::Ce)
        .map(|r| (r.steps_from_money, r.differs_from_grid))
        .collect();
    assert_eq!(calls, [(Some(0), false), (Some(1), false), (Some(2), true)]);
    // A share has no fixed gap to differ from.
    let mut k = keeper_of("OPTSTK", "RELIANCE", &[128_000, 130_000, 131_000]);
    let s = picture(&mut k, Some(130_400));
    assert_eq!(s.groups[0].at_the_money_paise, Ok(130_000));
    assert!(s.rows.iter().all(|r| !r.differs_from_grid));
}

#[test]
fn test_picture_without_a_spot_or_off_the_list_places_nothing() {
    let mut k = keeper();
    for (spot, why) in [
        (None, Unknown::NoSpot),
        (Some(1_000_000), Unknown::SpotOffTheList),
        (Some(0), Unknown::NoSpot),
    ] {
        let s = picture(&mut k, spot);
        assert_eq!(s.groups[0].at_the_money_paise, Err(why));
        assert!(
            s.rows
                .iter()
                .all(|r| r.class == Moneyness::Unknown && r.steps_from_money.is_none())
        );
    }
}

#[test]
fn test_picture_says_why_each_silent_contract_is_silent() {
    let table = facts(&chain(
        "OPTIDX",
        "NIFTY",
        EXPIRY,
        &[2_400_000, 2_405_000],
        101,
    ));
    let mut k = ChainKeeper::new(0.10, 5);
    k.roll_to(day());
    k.set_layout(build_layout(&table, &watched(&[101, 102, 103]), |_| {
        Some(NIFTY)
    }));
    k.on_packet(&packet(101, ten(), 100.0, 650), Some(2_401_000));
    let s = picture(&mut k, Some(2_402_000));
    let why: Vec<_> = s
        .rows
        .iter()
        .map(|r| (r.security_id, r.watched, r.open_interest_change, r.flow))
        .collect();
    let same = |id, on, u| (id, on, Err(u), Err(u));
    assert_eq!(why[1], same(102, true, Unknown::NoPacketYet));
    assert_eq!(why[3], same(104, false, Unknown::NotWatched));
    assert_eq!(s.rows[0].open_interest_change, Err(Unknown::NoYesterday));
    // The old price goes with the spot of its own moment.
    assert_eq!(s.rows[0].spot_then_paise, Some(2_401_000));
    assert_eq!(s.groups[0].spot_paise, Some(2_402_000));
    let g = &s.groups[0];
    assert_eq!(
        (g.strikes_listed, g.contracts_listed, g.contracts_watched),
        (2, 4, 3)
    );
    assert_eq!(s.since_ist_ns, Some(ten() * NS));
}

#[test]
fn test_picture_open_interest_change_needs_both_numbers() {
    let mut k = keeper();
    k.on_packet(&packet(101, ten(), 100.0, 650), None);
    let mut none = packet(102, ten(), 100.0, 650);
    none.open_interest = 0;
    k.on_packet(&none, None);
    k.on_packet(&packet(103, ten(), 100.0, 650), None);
    let before = YesterdayOpenInterest {
        day: today(),
        shares: HashMap::from([((101, 2), 1_500), ((102, 2), 10)]),
    };
    let s = k
        .picture(&moment(ten() + 60), |_| None, Some(&before), || {})
        .expect("a chain");
    let change: Vec<Known<i64>> = s.rows.iter().map(|r| r.open_interest_change).collect();
    assert_eq!(
        change[..3],
        [
            Ok(-200),
            Err(Unknown::NoOpenInterest),
            Err(Unknown::NoYesterday)
        ]
    );
}

#[test]
fn test_set_layout_replaces_the_shape_and_keeps_the_readings() {
    let mut k = keeper();
    k.on_packet(&packet(CALL.0, ten(), 100.0, 650), None);
    let table = facts(&chain("OPTIDX", "NIFTY", EXPIRY, &[2_400_000], NIFTY_IDS));
    k.set_layout(build_layout(&table, &watched(&[CALL.0]), |_| Some(NIFTY)));
    let s = picture(&mut k, None);
    assert_eq!(s.rows.len(), 2);
    assert_eq!(s.rows[0].last_paise, Some(10_000));
}

#[test]
fn test_picture_pauses_between_slices() {
    let strikes: Vec<i64> = (0..600).map(|i| 100_000 + i * 500).collect();
    let mut k = keeper_of("OPTSTK", "BIG", &strikes);
    let pauses = Cell::new(0);
    let s = k
        .picture(
            &moment(ten() + 60),
            |_| None,
            None,
            || pauses.set(pauses.get() + 1),
        )
        .expect("a chain");
    assert_eq!(s.rows.len(), 1_200);
    assert_eq!(pauses.get(), 1_200 / ROWS_PER_SLICE);
}

#[test]
fn test_ends_of_knows_the_expiring_index_and_refuses_the_rest() {
    use DerivativeKind::{Index, Stock};
    let at = |ymd: u32, secs: i64| ist_midnight_secs(ymd).expect("a date") + secs;
    let regular = SessionKind::Regular;
    // An index contract stops at 15:30 on its own last day, a share's at 15:45.
    for (kind, secs) in [(Index, 55_800), (Stock, 56_700)] {
        assert_eq!(
            ends_of(kind, 2, EXPIRY, 20_261_224, regular),
            Ok(at(EXPIRY, secs))
        );
    }
    assert_eq!(
        ends_of(Index, 2, EXPIRY, 20_261_230, regular),
        Err(Unknown::Expired)
    );
    assert_eq!(
        ends_of(Index, 8, EXPIRY, 20_261_224, regular),
        Ok(at(EXPIRY, 55_800))
    );
    for non_option in [4, 99] {
        assert_eq!(
            ends_of(Index, non_option, EXPIRY, 20_261_224, regular),
            Err(Unknown::NoClosingTime),
            "segment {non_option}"
        );
    }
    for special in [SessionKind::Special, SessionKind::Unknown] {
        // Only the expiry day's own session matters.
        assert!(ends_of(Index, 2, EXPIRY, 20_261_224, special).is_ok());
        assert!(ends_of(Index, 8, EXPIRY, 20_261_224, special).is_ok());
        assert_eq!(
            ends_of(Index, 2, EXPIRY, EXPIRY, special),
            Err(Unknown::NoClosingTime)
        );
        assert_eq!(
            ends_of(Index, 8, EXPIRY, EXPIRY, special),
            Err(Unknown::NoClosingTime)
        );
    }
}

proptest! {
    /// Whatever arrives, nothing panics, no price is zero or negative, and a
    /// picture keeps its order and its ranges.
    #[test]
    fn proptest_on_packet_and_picture_survive_anything(
        packets in proptest::collection::vec(
            (100u64..125, any::<i64>(), any::<u32>(), any::<u32>(), any::<u32>(), 0u8..3, any::<bool>()),
            0..60,
        ),
        spot in proptest::option::of(any::<i64>()),
    ) {
        let mut k = keeper();
        for (id, received, trade, price_bits, volume, kind, near) in packets {
            let mut p = packet(id, ten(), 1.0, volume);
            let price = f32::from_bits(price_bits);
            (p.last, p.bid, p.ask) = (price, price, -price);
            if !near {
                p.received_ist_ns = received;
                p.trade_ist_secs = trade;
            }
            p.kind = [PacketKind::Ticker, PacketKind::Quote, PacketKind::Full][usize::from(kind)];
            k.on_packet(&p, spot);
        }
        let s = picture(&mut k, spot);
        prop_assert_eq!(s.rows.len(), 22);
        prop_assert_eq!(s.rows_of(&s.groups[0]).len(), 22);
        prop_assert!(s.rows.is_sorted_by_key(|r| r.strike_paise));
        for r in &s.rows {
            for price in [r.last_paise, r.bid_paise, r.ask_paise].into_iter().flatten() {
                prop_assert!(price >= 1);
            }
        }
    }
}
