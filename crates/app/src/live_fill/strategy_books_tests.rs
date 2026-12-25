//! Tests for the strategies' books: hand cases per rule, and two random ones
//! against plain models (cash in and out; who holds what).

use super::super::strategy_books_state::{LoadedBooks, load_books};
use super::*;
use std::time::{Duration, Instant};

const LOT: u32 = 75;
const LABELS: [&str; 5] = [
    "NIFTY-Jun2026-28500-CE",
    "NIFTY-Jun2026-28600-CE",
    "NIFTY-Jun2026-28500-PE",
    "RELIANCE",
    "strange",
];

/// Three options, one share, one derivative nobody can read.
fn keys() -> Vec<InstrumentKey> {
    [(1, 2), (2, 2), (3, 2), (1, 1), (5, 2)]
        .map(|(security_id, exchange_segment)| InstrumentKey {
            security_id,
            exchange_segment,
        })
        .to_vec()
}

fn member(name: &str, limit: u32) -> BookMember {
    BookMember {
        name: name.to_owned(),
        version: 2,
        daily_loss_limit_rupees: limit,
        entries_off: false,
    }
}

fn books_of(members: &[BookMember]) -> StrategyBooks {
    let all = keys();
    StrategyBooks::new(
        members,
        &all,
        |k| all.iter().position(|x| x == k).map(|i| LABELS[i]),
        7,
    )
}

fn two() -> StrategyBooks {
    books_of(&[member("a", 10_000), member("b", 10_000)])
}

fn order(owner: u8, ki: u32, exit: bool, side: Side, lots: u32) -> OpenOrder {
    OpenOrder {
        owner,
        ki,
        key: keys()[ki as usize],
        intent_id: 9,
        exit,
        side,
        asked_lots: lots,
        lot_size: LOT,
    }
}

fn signed(side: Side, lots: u32) -> i64 {
    let s = i64::from(lots) * i64::from(LOT);
    if side == Side::Buy { s } else { -s }
}

/// Holds, sends and books a whole order.
fn trade(b: &mut StrategyBooks, id: i64, o: OpenOrder, price: i64) -> OrderNotice {
    let q = signed(o.side, o.asked_lots);
    let before = b.held[o.ki as usize].shares;
    b.on_held(id, o);
    b.on_sent(id, q, Some(price));
    b.on_report(Some(id), o.ki, before + q, 5).expect("answer")
}

#[test]
fn test_recipe_of_score_total_paise_and_group_reading() {
    let b = two();
    assert_eq!(b.recipe_of(1), Some(("b", 2)));
    assert_eq!(b.recipe_of(2), None);
    assert_eq!(b.score(0).total_paise(), 0);
    assert_eq!(b.score(9), Score::default());
    assert_eq!(b.held[0].group, b.held[1].group, "two strikes, one side");
    assert_ne!(b.held[0].group, b.held[2].group, "call and put differ");
    assert_eq!(b.held[3].group, NO_GROUP);
    assert_eq!(b.held[4].group, UNKNOWN_GROUP);
    assert_eq!(
        option_parts("BAJAJ-AUTO-24Nov2026-9000.5-PE"),
        Some(("BAJAJ-AUTO", "24Nov2026", "PE"))
    );
    for bad in [
        "",
        "-",
        "NIFTY-Jun2026-FUT",
        "NIFTY-Jun2026-x-CE",
        "NIFTY-Jun2026-0-CE",
        "NIFTY-Jun2026-inf-CE",
        "-Jun2026-1-CE",
        "NIFTY-2026-1-CE",
        "NIFTY-28500-CE",
    ] {
        assert_eq!(option_parts(bad), None, "{bad}");
    }
}

#[test]
fn test_judge_entry_and_judge_exit_every_refusal() {
    let mut b = two();
    assert_eq!(b.judge_entry(0, 0), Ok(()));
    assert_eq!(b.judge_entry(9, 0), Err(REASON_NOT_IN_BOOK));
    assert_eq!(b.judge_entry(0, 99), Err(REASON_NOT_IN_BOOK));
    assert_eq!(b.judge_entry(0, 4), Err(REASON_FACTS_UNKNOWN));
    // Alone, a strategy needs no such reading.
    assert_eq!(books_of(&[member("a", 1)]).judge_entry(0, 4), Ok(()));
    // On the way already counts as held.
    b.on_held(1, order(0, 0, false, Side::Buy, 1));
    assert_eq!(b.judge_entry(1, 0), Err(REASON_HELD_BY_OTHER));
    assert_eq!(b.judge_entry(1, 1), Err(REASON_SAME_SIDE_HELD));
    assert_eq!(b.judge_entry(1, 2), Ok(()), "the put is another side");
    assert_eq!(b.judge_entry(1, 3), Ok(()));
    assert_eq!(b.judge_entry(0, 0), Ok(()), "its own is its own business");
    assert_eq!(b.judge_exit(1, 0), Err(REASON_EXIT_OF_OTHER));
    assert_eq!(b.judge_exit(0, 0), Ok(()));
    assert_eq!(b.judge_exit(1, 3), Ok(()));
    assert_eq!(b.judge_exit(1, 99), Ok(()));
    // Same number, other segment: another contract (I-P1-11).
    assert_eq!(keys()[0].security_id, keys()[3].security_id);
    // The quota: twelve waiting entries, exits not counted.
    for i in 2..=i64::from(MAX_HELD_ENTRIES) {
        b.on_held(i, order(0, 0, false, Side::Buy, 1));
    }
    assert_eq!(b.judge_entry(0, 3), Err(REASON_ENTRY_QUOTA));
    assert_eq!(b.judge_entry(1, 3), Ok(()), "the other has its own room");
    assert!(b.on_ended(1, 0).is_some());
    assert_eq!(b.judge_entry(0, 3), Ok(()));
}

#[test]
fn test_entry_stop_for_no_limit_owner_off_and_stop_cause_as_str() {
    let mut off = member("a", 5);
    off.entries_off = true;
    let b = books_of(&[off, member("b", 0), member("c", 5)]);
    assert_eq!(b.entry_stop(0), Some("strategy_entries_off"));
    assert_eq!(b.entry_stop(1), Some("strategy_limit_not_set"));
    assert_eq!(b.entry_stop(2), None);
    assert_eq!(b.entry_stop(3), Some(REASON_NOT_IN_BOOK));
    for c in StopCause::ALL {
        assert_eq!(StopCause::of_saved(c.as_str()), c);
    }
    assert_eq!(StopCause::of_saved("?"), StopCause::StateUnreadable);
}

#[test]
fn test_on_held_on_sent_on_report_answer_what_was_really_booked() {
    let mut b = two();
    // Asked 4, the model filled 3, the runtime booked all 3.
    b.on_held(1, order(0, 0, false, Side::Buy, 4));
    b.on_sent(1, signed(Side::Buy, 3), Some(10_000));
    let n = b.on_report(Some(1), 0, 225, 5).expect("answer");
    assert_eq!(
        (n.outcome, n.asked_lots, n.filled_lots, n.net_lots),
        (OrderOutcome::PartFilled, 4, 3, 3)
    );
    assert_eq!(n.avg_price_paise, Some(10_000));
    assert_eq!((n.intent_id, n.strategy, n.at_ist_ns), (9, 0, 5));
    // The runtime refused the next one: nothing changed.
    b.on_held(2, order(0, 0, false, Side::Buy, 1));
    b.on_sent(2, 75, Some(10_000));
    let n = b.on_report(Some(2), 0, 225, 5).expect("answer");
    assert_eq!((n.outcome, n.net_lots), (OrderOutcome::Refused, 3));
    assert_eq!(n.avg_price_paise, None);
    // Nothing traded in the window.
    b.on_held(3, order(0, 0, false, Side::Buy, 1));
    b.on_sent(3, 0, None);
    let n = b.on_report(Some(3), 0, 225, 5).expect("answer");
    assert_eq!(n.outcome, OrderOutcome::NotFilled);
    // The runtime cut an exit of 4 to the 3 held.
    b.on_held(4, order(0, 0, true, Side::Sell, 4));
    b.on_sent(4, signed(Side::Sell, 4), Some(10_100));
    let n = b.on_report(Some(4), 0, 0, 5).expect("answer");
    assert_eq!(
        (n.outcome, n.filled_lots, n.net_lots),
        (OrderOutcome::PartFilled, 3, 0)
    );
    assert_eq!(b.score(0).realised_paise, 225 * 100);
    assert_eq!(b.score(0).fills, 2);
    assert_eq!(b.entry_stop(0), None);
    assert!(b.orders.is_empty() && b.active.is_empty());
    assert_eq!(b.judge_entry(1, 0), Ok(()), "flat, so free again");
    // An answer comes once.
    assert!(b.on_report(Some(4), 0, 0, 5).is_none());
    assert!(b.on_report(Some(4), 99, 0, 5).is_none());
}

/// An exit the runtime sent late is booked at another price than the one it
/// was sent with: the strategy's own profit follows the booked one.
#[test]
fn test_on_booked_price_moves_the_profit_to_the_price_really_booked() {
    let mut b = two();
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 1), 10_000);
    b.on_held(2, order(0, 0, true, Side::Sell, 1));
    b.on_sent(2, -75, Some(10_000));
    b.on_booked_price(2, 6_000);
    b.on_booked_price(99, 1);
    let n = b.on_report(Some(2), 0, 0, 5).expect("answer");
    assert_eq!(n.avg_price_paise, Some(6_000));
    assert_eq!(b.score(0).realised_paise, -75 * 4_000);
}

#[test]
fn test_on_refused_and_on_ended_leave_the_book_as_it_was() {
    let mut b = two();
    trade(&mut b, 1, order(0, 3, false, Side::Buy, 2), 100);
    let before = b.saved();
    let intent = OrderIntent {
        key: keys()[3],
        timeframe: 0,
        kind: IntentKind::Entry,
        side: Side::Buy,
        qty_lots: 5,
        entry_price: 0.0,
        stop_loss: 0.0,
        target: 0.0,
        intent_id: 44,
        at_ist_secs: 0,
    };
    let n = b.on_refused(0, &intent, Some(3), 8);
    assert_eq!(
        (n.outcome, n.intent_id, n.asked_lots, n.net_lots),
        (OrderOutcome::Refused, 44, 5, 2)
    );
    assert_eq!(b.on_refused(1, &intent, Some(3), 8).net_lots, 0);
    assert_eq!(b.on_refused(1, &intent, None, 8).net_lots, 0);
    // Ended while held, and ended after it was sent (the queue was full).
    b.on_held(2, order(0, 3, false, Side::Buy, 1));
    assert_eq!(
        b.on_ended(2, 8).map(|n| n.outcome),
        Some(OrderOutcome::Refused)
    );
    b.on_held(3, order(0, 3, true, Side::Sell, 1));
    b.on_sent(3, -75, Some(100));
    assert_eq!(b.on_ended(3, 8).map(|n| n.net_lots), Some(2));
    assert!(b.on_ended(3, 8).is_none());
    assert_eq!(b.saved().holdings, before.holdings);
    assert_eq!(b.strategies[0].held_entries, 0);
    assert_eq!(b.score(0).entries_refused, 2);
}

/// One strategy at its limit stops alone; its exit still goes, and the other
/// strategy is untouched.
#[test]
fn test_on_mark_loss_limit_stops_one_strategy_and_held_entry_stop_never_an_exit() {
    let mut b = books_of(&[member("a", 100), member("b", 100)]);
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 1), 10_000);
    trade(&mut b, 2, order(1, 2, false, Side::Buy, 1), 10_000);
    b.on_held(3, order(0, 3, false, Side::Buy, 1));
    b.on_held(4, order(0, 0, true, Side::Sell, 1));
    b.on_mark(0, 0);
    b.on_mark(99, 5);
    assert_eq!(b.score(0).running_paise, 0, "no price, no change");
    // 75 shares, 133 paise down: 99.75 rupees. One more paise is the limit.
    b.on_mark(0, 9_867);
    assert_eq!(b.entry_stop(0), None);
    b.on_mark(0, 9_866);
    assert_eq!(b.score(0).running_paise, -134 * 75);
    assert_eq!(b.entry_stop(0), Some("strategy_loss_limit"));
    assert_eq!(b.held_entry_stop(3), Some("strategy_loss_limit"));
    assert_eq!(b.held_entry_stop(4), None, "an exit is never stopped");
    assert_eq!(b.held_entry_stop(77), None);
    assert_eq!(b.judge_exit(0, 0), Ok(()));
    assert_eq!(b.entry_stop(1), None);
    // The price coming back does not lift the stop.
    b.on_mark(0, 20_000);
    assert_eq!(b.entry_stop(0), Some("strategy_loss_limit"));
    b.start_day(8);
    assert_eq!(b.entry_stop(0), None, "a new day");
    assert_eq!(b.score(0), Score::default());
    assert_eq!(b.positions().count(), 0);
}

/// A new day forgets positions, waiting orders, scores and the stops that
/// fired; a stop that comes from the config stays.
#[test]
fn test_start_day_leaves_only_the_config_stops() {
    let mut b = books_of(&[member("a", 10_000), member("b", 0)]);
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 1), 10_000);
    b.on_mark(0, 9_000);
    b.on_held(2, order(0, 3, false, Side::Buy, 1));
    b.stop_all(StopCause::BookUnsure);
    assert_eq!(b.held_entry_stop(2), Some("strategy_book_unsure"));
    b.start_day(8);
    assert_eq!(b.entry_stop(0), None);
    assert_eq!(b.entry_stop(1), Some("strategy_limit_not_set"));
    assert_eq!(b.score(0), Score::default());
    assert_eq!(b.positions().count(), 0);
    assert_eq!(b.strategies[0].held_entries, 0);
    assert_eq!(b.held_entry_stop(2), None, "yesterday's order is unknown");
    assert!(b.on_ended(2, 5).is_none());
    let saved = b.saved();
    assert_eq!((saved.day, saved.holdings.len()), (8, 0));
    // The contracts and their call and put sides are the same ones.
    assert_eq!(b.judge_entry(0, 0), Ok(()));
    assert_eq!(b.judge_entry(0, 4), Err(REASON_FACTS_UNKNOWN));
}

/// The runtime's count wins, its owner opens nothing more, and nobody else is
/// touched.
#[test]
fn test_on_report_a_change_no_order_explains_stops_only_the_owner() {
    let mut b = two();
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 2), 10_000);
    b.on_mark(0, 11_000);
    assert!(b.on_report(None, 0, 0, 5).is_none());
    assert_eq!(b.positions().count(), 0);
    assert_eq!(
        b.score(0).realised_paise,
        150 * 1_000,
        "closed at the last price seen"
    );
    assert_eq!(b.entry_stop(0), Some("strategy_book_unsure"));
    assert_eq!(b.entry_stop(1), None);
    // The same count again is no news.
    let mut b = two();
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 2), 10_000);
    assert!(b.on_report(None, 0, 150, 5).is_none());
    assert_eq!(b.entry_stop(0), None);
}

/// Regression: a fill booked as the chain stopped comes back with no owner
/// after the start, and no strategy was stopped or charged for it. It is on
/// nobody's score, so neither opens anything more, while either may close it.
#[test]
fn test_regression_on_report_shares_nobody_owns_stop_every_strategy() {
    let unsure = Some("strategy_book_unsure");
    let mut b = two();
    assert!(b.on_report(None, 2, -75, 5).is_none());
    assert_eq!((b.entry_stop(0), b.entry_stop(1)), (unsure, unsure));
    assert_eq!(b.judge_entry(0, 2), Err("strategy_book_unsure"));
    assert!(b.held[2].busy && b.held[2].owner == NO_OWNER);
    assert_eq!(b.judge_exit(1, 2), Ok(()));
    b.on_held(3, order(1, 2, true, Side::Buy, 1));
    assert!(!b.awaits_report());
    b.on_sent(3, 75, Some(500));
    assert!(b.awaits_report());
    let n = b.on_report(Some(3), 2, 0, 5).expect("answer");
    assert!(!b.awaits_report());
    assert_eq!((n.outcome, n.net_lots), (OrderOutcome::Filled, 0));
    assert_eq!(b.score(1).realised_paise, 0, "its cost was never known");
    assert!(!b.held[2].busy, "the contract is free again");
    assert_eq!(b.entry_stop(1), unsure, "all day");
    // Known to be nobody's (its strategy is not loaded now): closing a part
    // of it is no news, more of it is.
    let mut a = two();
    trade(&mut a, 1, order(0, 0, false, Side::Buy, 2), 10_000);
    let mut b = books_of(&[member("b", 10_000)]);
    b.restore(&a.saved());
    assert!(b.on_report(None, 0, 75, 5).is_none());
    assert_eq!(b.entry_stop(0), None);
    assert!(b.on_report(None, 0, 150, 5).is_none());
    assert_eq!(b.entry_stop(0), unsure);
}

#[test]
fn test_saved_restore_and_stop_all_carry_owners_scores_and_stops() {
    let mut b = books_of(&[member("a", 100), member("b", 10_000)]);
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 1), 10_000);
    trade(&mut b, 2, order(1, 2, false, Side::Sell, 2), 5_000);
    trade(&mut b, 3, order(1, 2, true, Side::Buy, 1), 4_000);
    b.on_mark(0, 9_000);
    b.on_mark(2, 4_500);
    let saved = b.saved();
    let mut again = books_of(&[member("b", 10_000), member("a", 100)]);
    again.restore(&saved);
    assert_eq!(again.score(1), b.score(0), "found by name, not by place");
    assert_eq!(again.score(0), b.score(1));
    assert_eq!(again.entry_stop(1), Some("strategy_loss_limit"));
    assert_eq!(again.judge_entry(1, 2), Err("strategy_loss_limit"));
    assert_eq!(again.judge_exit(1, 2), Err(REASON_EXIT_OF_OTHER));
    let mut held: Vec<_> = again.positions().collect();
    held.sort_unstable();
    assert_eq!(held, vec![(0, 75), (2, -75)]);
    // Strategy a is not loaded today: its position has no owner.
    let mut without = books_of(&[member("b", 10_000)]);
    without.restore(&saved);
    assert_eq!(without.judge_entry(0, 0), Err(REASON_HELD_UNKNOWN));
    assert_eq!(without.judge_exit(0, 0), Ok(()));
    // A position outside today's list: its owner opens nothing more.
    let mut foreign = saved.clone();
    foreign.holdings[1].security_id = 1_234;
    let mut b = books_of(&[member("b", 10_000)]);
    b.restore(&foreign);
    assert_eq!(b.entry_stop(0), Some("strategy_book_unsure"));
    let mut b = two();
    b.stop_all(StopCause::StateUnreadable);
    assert_eq!(b.entry_stop(0), Some("strategy_book_unreadable"));
    assert_eq!(b.entry_stop(1), Some("strategy_book_unreadable"));
}

/// The limit is judged on the whole restored score, never on the first
/// position read; and on the limit configured NOW, so an owner who lowers it
/// at noon is obeyed even with nothing held.
#[test]
fn test_restore_judges_the_whole_score_once_and_the_limit_of_today() {
    let mut b = books_of(&[member("a", 100)]);
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 1), 10_000);
    trade(&mut b, 2, order(0, 2, false, Side::Buy, 1), 10_000);
    b.on_mark(2, 10_500);
    b.on_mark(0, 9_700);
    // Down 225 rupees on one, up 375 on the other.
    assert_eq!(b.score(0).running_paise, 15_000);
    assert_eq!(b.entry_stop(0), None);
    let mut again = books_of(&[member("a", 100)]);
    again.restore(&b.saved());
    assert_eq!(again.score(0), b.score(0));
    assert_eq!(again.entry_stop(0), None, "half a book is not a loss");

    let mut b = books_of(&[member("a", 1_000)]);
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 1), 10_000);
    trade(&mut b, 2, order(0, 0, true, Side::Sell, 1), 9_000);
    assert_eq!(b.score(0).realised_paise, -75_000);
    assert_eq!(b.entry_stop(0), None);
    let mut lower = books_of(&[member("a", 500)]);
    lower.restore(&b.saved());
    assert_eq!(lower.entry_stop(0), Some("strategy_loss_limit"));
}

/// A strategy left out of one start keeps its loss and its stop for the next,
/// and an unreadable book stays a stop for everybody that day.
#[test]
fn test_restore_keeps_what_an_absent_strategy_lost_and_an_unreadable_day() {
    let mut b = books_of(&[member("a", 100), member("b", 100)]);
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 1), 10_000);
    trade(&mut b, 2, order(0, 0, true, Side::Sell, 1), 9_000);
    assert_eq!(b.entry_stop(0), Some("strategy_loss_limit"));
    let mut without = books_of(&[member("b", 100)]);
    without.restore(&b.saved());
    assert_eq!(without.entry_stop(0), None);
    let mut back = two();
    back.restore(&without.saved());
    assert_eq!(back.score(0).realised_paise, -75_000);
    assert_eq!(back.entry_stop(0), Some("strategy_loss_limit"));

    // It held something when it was left out: nobody can tell it about that
    // position any more, so it opens nothing when it returns.
    let mut b = two();
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 1), 10_000);
    let mut without = books_of(&[member("b", 10_000)]);
    without.restore(&b.saved());
    let mut back = two();
    back.restore(&without.saved());
    assert_eq!(back.entry_stop(0), Some("strategy_book_unsure"));
    assert_eq!(back.judge_exit(0, 0), Ok(()), "it may still close it");
    assert_eq!(back.entry_stop(1), None);
    without.start_day(8);
    assert_eq!(without.saved().strategies.len(), 1, "a new day forgets");

    let mut b = books_of(&[member("a", 100)]);
    b.stop_all(StopCause::StateUnreadable);
    let mut more = two();
    more.restore(&b.saved());
    assert_eq!(more.entry_stop(1), Some("strategy_book_unreadable"));
}

/// The order runtime lost the position in a restart: the exit booked nothing,
/// and the strategy is told exactly that, not a fill at the exit's price.
#[test]
fn test_on_count_a_position_the_runtime_lost_is_never_told_as_a_fill() {
    let mut b = two();
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 2), 10_000);
    b.on_held(2, order(0, 0, true, Side::Sell, 2));
    b.on_sent(2, -150, Some(12_000));
    b.on_count(0, 0, 5);
    let n = b.on_report(Some(2), 0, 0, 5).expect("answer");
    assert_eq!(
        (n.outcome, n.filled_lots, n.avg_price_paise, n.net_lots),
        (OrderOutcome::Refused, 0, None, 0)
    );
    assert_eq!(b.score(0).realised_paise, 0, "no profit nobody made");
    assert_eq!(b.entry_stop(0), Some("strategy_book_unsure"));
    // The same count changes nothing.
    let mut b = two();
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 2), 10_000);
    let before = b.saved();
    b.on_count(0, 150, 5);
    assert_eq!(b.saved(), before);
}

/// Shares that turn up with no price are worth nothing until a price is seen;
/// their first price is their cost, never a profit measured from zero.
#[test]
fn test_on_mark_shares_found_without_a_price_show_no_invented_profit() {
    let mut b = two();
    b.on_held(1, order(0, 0, false, Side::Buy, 1));
    b.on_sent(1, 75, Some(10_000));
    // The runtime already held one lot nobody here knew of.
    b.on_count(0, 75, 5);
    assert_eq!(b.score(0).total_paise(), 0);
    let n = b.on_report(Some(1), 0, 150, 5).expect("answer");
    assert_eq!((n.outcome, n.net_lots), (OrderOutcome::Filled, 2));
    assert_eq!(b.score(0).total_paise(), 0);
    b.on_mark(0, 10_100);
    assert_eq!(b.score(0).total_paise(), 150 * 100);

    let mut b = two();
    b.on_held(1, order(0, 0, true, Side::Sell, 1));
    b.on_count(0, 75, 5);
    b.on_mark(0, 9_000);
    assert_eq!(b.score(0).total_paise(), 0);
    b.on_mark(0, 9_010);
    assert_eq!(b.score(0).total_paise(), 750);
}

#[test]
fn test_stop_cause_is_stop_reason() {
    for c in StopCause::ALL {
        assert!(StopCause::is_stop_reason(c.as_str()));
    }
    assert!(StopCause::is_stop_reason(REASON_NOT_SAVED));
    for other in ["", REASON_HELD_BY_OTHER, "strategy", "feed_gap"] {
        assert!(!StopCause::is_stop_reason(other), "{other}");
    }
}

#[test]
fn test_with_writer_end_of_pass_saves_changes_and_a_failed_save_stops_entries() {
    let dir = std::env::temp_dir().join(format!("tv-sbooks-pass-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let blocked = dir.join("p");
    std::fs::write(&blocked, "x").expect("file");
    let path = blocked.join("b.state");
    let mut b = two().with_writer(BooksWriter::start(path.clone()).expect("writer"));
    let until = |what: &str, ok: &dyn Fn() -> bool| {
        let end = Instant::now() + Duration::from_secs(20);
        while !ok() {
            assert!(Instant::now() < end, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    b.end_of_pass(1);
    until("failure", &|| b.entry_stop(0) == Some(REASON_NOT_SAVED));
    assert_eq!(b.judge_exit(0, 0), Ok(()));
    std::fs::remove_file(&blocked).expect("rm");
    until("saved", &|| b.entry_stop(0).is_none());
    trade(&mut b, 1, order(0, 0, false, Side::Buy, 1), 10_000);
    b.end_of_pass(NANOS_PER_MINUTE);
    let want = b.saved();
    assert_eq!(want.holdings.len(), 1);
    until("position saved", &|| {
        load_books(&path, 7) == LoadedBooks::Today(want.clone())
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_apply_fill_extremes_never_panic() {
    for shares in [i64::MIN, -1, 0, 1, i64::MAX] {
        for cost in [i64::MIN, -1, 0, 1, i64::MAX] {
            for q in [i64::MIN, -7, -1, 0, 1, 7, i64::MAX] {
                for price in [0, 1, i64::MAX] {
                    let _ = apply_fill((shares, cost), q, price);
                }
            }
        }
    }
    let mut b = two();
    let _ = b.on_report(None, 0, i64::MIN, 0);
    let _ = b.on_report(None, 0, i64::MAX, 0);
    b.on_mark(0, i64::MAX);
}

proptest::proptest! {
    /// Any run of buys, sells, part fills, refusals and marks: closed plus
    /// open profit equals the money that went in and out plus the open shares
    /// at the last price, to the paisa, and the book holds exactly what the
    /// runtime holds.
    #[test]
    fn proptest_score_equals_cash_plus_open_shares(
        steps in proptest::collection::vec(
            (proptest::bool::ANY, 1u32..6, 0u32..6, 0u32..6, 1i64..200_000, 0i64..200_000),
            1..60,
        ),
    ) {
        let mut b = books_of(&[member("a", u32::MAX)]);
        let (mut net, mut cash, mut mark) = (0i64, 0i64, 0i64);
        for (i, (buy, asked, filled, booked, price, close)) in steps.into_iter().enumerate() {
            let side = if buy { Side::Buy } else { Side::Sell };
            let filled = filled.min(asked);
            let booked = booked.min(filled);
            let id = i64::try_from(i).expect("fits");
            b.on_held(id, order(0, 0, false, side, asked));
            b.on_sent(id, signed(side, filled), (filled > 0).then_some(price));
            net += signed(side, booked);
            cash -= signed(side, booked) * price;
            if booked > 0 && mark == 0 {
                mark = price;
            }
            let n = b.on_report(Some(id), 0, net, 0).expect("answer");
            proptest::prop_assert_eq!(n.filled_lots, booked);
            proptest::prop_assert_eq!(n.net_lots, net / i64::from(LOT));
            let want = if booked == 0 && filled > 0 {
                OrderOutcome::Refused
            } else if booked == 0 {
                OrderOutcome::NotFilled
            } else if booked < asked {
                OrderOutcome::PartFilled
            } else {
                OrderOutcome::Filled
            };
            proptest::prop_assert_eq!(n.outcome, want);
            if close > 0 {
                b.on_mark(0, close);
                mark = close;
            }
            proptest::prop_assert_eq!(b.score(0).total_paise(), cash + net * mark);
            proptest::prop_assert_eq!(b.positions().map(|p| p.1).sum::<i64>(), net);
            proptest::prop_assert!(b.entry_stop(0).is_none());
        }
        proptest::prop_assert!(b.orders.is_empty());
        proptest::prop_assert_eq!(b.strategies[0].held_entries, 0);
        proptest::prop_assert_eq!(b.active.len(), usize::from(net != 0));
    }

    /// Any run of entries and exits by two strategies over the same
    /// contracts, against a plain list of who holds what: neither ever opens
    /// what the other holds (nor its other strikes), closes the other's, or
    /// moves the other's score.
    #[test]
    fn proptest_two_strategies_never_touch_each_other(
        steps in proptest::collection::vec(
            (0u8..2, 0u32..4, proptest::bool::ANY, proptest::bool::ANY, 1i64..50_000),
            1..80,
        ),
    ) {
        let mut b = two();
        let mut holds: [Option<(u8, i64)>; 4] = [None; 4];
        // Contracts 0 and 1 are two strikes of one side.
        let rivals = |ki: u32| if ki < 2 { vec![0usize, 1] } else { vec![ki as usize] };
        for (i, (s, ki, exit, buy, price)) in steps.into_iter().enumerate() {
            let id = i64::try_from(i).expect("fits");
            let k = ki as usize;
            let other_before = b.score(1 - s);
            if exit {
                let mine = holds[k].is_none_or(|(o, _)| o == s);
                proptest::prop_assert_eq!(b.judge_exit(s, ki).is_ok(), mine);
                if let Some((o, shares)) = holds[k]
                    && o == s
                {
                    let side = if shares > 0 { Side::Sell } else { Side::Buy };
                    let lots = u32::try_from(shares.unsigned_abs() / u64::from(LOT)).expect("fits");
                    trade(&mut b, id, order(s, ki, true, side, lots), price);
                    holds[k] = None;
                }
            } else {
                let free = rivals(ki)
                    .iter()
                    .all(|&r| holds[r].is_none_or(|(o, _)| o == s));
                let stopped = b.entry_stop(s).is_some();
                proptest::prop_assert_eq!(b.judge_entry(s, ki).is_ok(), free && !stopped);
                if free && !stopped {
                    let side = if buy { Side::Buy } else { Side::Sell };
                    trade(&mut b, id, order(s, ki, false, side, 1), price);
                    let now = holds[k].map_or(0, |(_, q)| q) + signed(side, 1);
                    holds[k] = (now != 0).then_some((s, now));
                }
            }
            proptest::prop_assert_eq!(b.score(1 - s), other_before);
            let mut got: Vec<_> = b.positions().collect();
            got.sort_unstable();
            let want: Vec<_> = (0u32..)
                .zip(holds)
                .filter_map(|(ki, h)| Some((ki, h?.1)))
                .collect();
            proptest::prop_assert_eq!(got, want);
            // What is saved now is what a restart sees.
            let mut again = two();
            again.restore(&b.saved());
            for ki in 0..4 {
                for s in 0..2 {
                    proptest::prop_assert_eq!(again.judge_entry(s, ki), b.judge_entry(s, ki));
                    proptest::prop_assert_eq!(again.judge_exit(s, ki), b.judge_exit(s, ki));
                }
            }
            proptest::prop_assert_eq!(again.score(0), b.score(0));
            proptest::prop_assert_eq!(again.score(1), b.score(1));
        }
    }
}
