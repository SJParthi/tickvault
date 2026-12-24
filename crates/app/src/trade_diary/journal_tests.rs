//! Tests of the trade journal: worked examples with every number checked by
//! hand, then random fill streams against the money that actually moved.

use super::*;
use proptest::prelude::*;

const DAY: i64 = 20_800;
const T0: i64 = DAY * NANOS_PER_DAY + 34_000 * 1_000_000_000;

fn id(name: &str) -> StrategyId {
    StrategyId {
        name: name.to_owned(),
        version: 1,
    }
}

fn fill(signal_id: i64, buy: bool, exit: bool, qty: i64, price: i64) -> PaperFill {
    PaperFill {
        strategy: id("orb"),
        ts_ist_nanos: T0 + signal_id,
        signal_id,
        buy,
        exit,
        qty,
        price_paise: price,
        charges_paise: Some(100),
        ltp_paise: Some(price - 5),
        security_id: 13,
        segment_code: 2,
        symbol: "X".to_owned(),
        order_id: format!("PAPER-{signal_id}"),
        reason: String::new(),
        book_shares_after: None,
    }
}

fn rows(j: &mut Journal) -> Vec<StrategyTradeRow> {
    j.unsaved_mut().drain(..).collect()
}

fn end(session_day: bool, late: bool) -> EndOfDay {
    EndOfDay {
        session_day,
        late,
        now_ist_nanos: T0 + 1_000,
        next_day: DAY + 1,
    }
}

#[test]
fn test_on_fill_opens_then_closes_one_trade_with_every_number() {
    let mut j = Journal::new(DAY);
    j.on_decision(id("orb"), 1, 42);
    j.on_fill(&fill(1, true, false, 75, 10_000));
    assert_eq!(j.open_trades(), 1);
    assert!(j.on_mark(13, 2, 10_400));
    assert!(j.on_mark(13, 2, 9_900));
    assert!(!j.on_mark(13, 0, 1), "the same id in another segment");
    assert!(!j.on_mark(13, 2, 0), "no price is not a price");
    j.on_fill(&fill(2, false, true, 75, 10_200));
    assert_eq!(j.open_trades(), 0);

    let r = rows(&mut j);
    assert_eq!(r.len(), 2);
    assert_eq!((r[0].state, r[0].gross_paise), (TradeState::Open, None));
    let c = &r[1];
    assert_eq!((c.state, c.trade_id), (TradeState::Closed, 1));
    assert_eq!(c.entry_intent_id, Some(42));
    assert_eq!((c.qty_in, c.qty_out), (Some(75), Some(75)));
    assert_eq!(
        (c.avg_entry_paise, c.avg_exit_paise),
        (Some(10_000), Some(10_200))
    );
    assert_eq!(c.gross_paise, Some(15_000));
    assert_eq!((c.charges_paise, c.net_paise), (Some(200), Some(14_800)));
    assert_eq!((c.best_paise, c.worst_paise), (Some(10_400), Some(9_900)));
    assert_eq!(
        (c.run_up_paise, c.run_down_paise),
        (Some(30_000), Some(7_500))
    );
    assert_eq!(
        (c.entry_ltp_paise, c.exit_ltp_paise),
        (Some(9_995), Some(10_195))
    );
    assert_eq!(
        (c.entry_order_id.as_str(), c.exit_order_ids.as_str()),
        ("PAPER-1", "PAPER-2")
    );
    assert_eq!((c.reason.as_str(), c.note.as_str()), ("strategy_exit", ""));
}

#[test]
fn test_on_fill_short_trade_gains_when_the_price_falls() {
    let mut j = Journal::new(DAY);
    j.on_fill(&fill(1, false, false, 10, 500));
    let _seen = j.on_mark(13, 2, 450);
    j.on_fill(&fill(2, true, true, 10, 480));
    let r = rows(&mut j);
    let c = &r[1];
    assert_eq!(c.gross_paise, Some(200));
    assert_eq!((c.best_paise, c.worst_paise), (Some(450), Some(500)));
    assert_eq!((c.run_up_paise, c.run_down_paise), (Some(500), Some(0)));
    assert_eq!(c.buy, Some(false));
}

#[test]
fn test_on_fill_unknown_charges_leave_charges_and_net_empty() {
    let mut j = Journal::new(DAY);
    j.on_fill(&fill(1, true, false, 5, 100));
    let mut f = fill(2, false, true, 5, 110);
    f.charges_paise = None;
    j.on_fill(&f);
    let r = rows(&mut j);
    assert_eq!(r[1].gross_paise, Some(50));
    assert_eq!((r[1].charges_paise, r[1].net_paise), (None, None));
    j.end_day(&end(true, false));
    let d = rows(&mut j);
    assert_eq!(d[0].gross_paise, Some(50));
    assert_eq!((d[0].charges_paise, d[0].net_paise), (None, None));
}

#[test]
fn test_on_fill_one_exit_closes_two_entries_oldest_first() {
    let mut j = Journal::new(DAY);
    j.on_fill(&fill(1, true, false, 10, 100));
    j.on_fill(&fill(2, true, false, 20, 110));
    j.on_fill(&fill(3, false, true, 30, 120));
    let r = rows(&mut j);
    let closed: Vec<_> = r.iter().filter(|r| r.state == TradeState::Closed).collect();
    assert_eq!(closed.len(), 2);
    assert_eq!((closed[0].trade_id, closed[0].gross_paise), (1, Some(200)));
    assert_eq!((closed[1].trade_id, closed[1].gross_paise), (2, Some(200)));
    // The exit's 100 paise: 33 to the first (10 of 30 shares), 67 to the last.
    assert_eq!(closed[0].charges_paise, Some(133));
    assert_eq!(closed[1].charges_paise, Some(167));
}

#[test]
fn test_on_fill_two_exits_close_one_entry_once() {
    let mut j = Journal::new(DAY);
    j.on_fill(&fill(1, true, false, 30, 100));
    j.on_fill(&fill(2, false, true, 10, 90));
    assert_eq!(
        (j.open_trades(), rows(&mut j).len()),
        (1, 1),
        "only the open row so far"
    );
    j.on_fill(&fill(3, false, true, 20, 130));
    let r = rows(&mut j);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].exit_order_ids, "PAPER-2,PAPER-3");
    assert_eq!(r[0].gross_paise, Some(500));
    // (900 + 2600) / 30 = 116.67.
    assert_eq!(r[0].avg_exit_paise, Some(117));
}

#[test]
fn test_on_fill_an_entry_the_other_way_closes_and_opens() {
    let mut j = Journal::new(DAY);
    j.on_fill(&fill(1, true, false, 10, 100));
    j.on_fill(&fill(2, false, false, 25, 110));
    let r = rows(&mut j);
    let states: Vec<_> = r.iter().map(|r| r.state).collect();
    assert_eq!(
        states,
        [TradeState::Open, TradeState::Closed, TradeState::Open]
    );
    assert_eq!(r[1].reason, "reversed_by_entry");
    assert_eq!((r[2].qty_in, r[2].buy), (Some(15), Some(false)));
    assert_eq!(r[1].charges_paise, Some(140));
    assert_eq!(r[2].charges_paise, Some(60));
}

#[test]
fn test_on_fill_an_exit_without_a_trade_is_never_a_new_trade() {
    let mut j = Journal::new(DAY);
    j.on_fill(&fill(1, true, false, 10, 100));
    j.on_fill(&fill(2, false, true, 12, 110));
    let r = rows(&mut j);
    assert_eq!(r[2].state, TradeState::UnmatchedExit);
    assert_eq!((r[2].qty_out, r[2].gross_paise), (Some(2), None));
    assert_eq!(j.open_trades(), 0);
    j.end_day(&end(true, false));
    assert_eq!(rows(&mut j)[0].note, "unmatched_exits");
}

#[test]
fn test_on_fill_other_strategies_and_segments_never_mix() {
    let mut j = Journal::new(DAY);
    j.on_fill(&fill(1, true, false, 10, 100));
    let mut other = fill(2, false, true, 10, 110);
    other.strategy = id("vwap");
    j.on_fill(&other);
    let mut elsewhere = fill(3, false, true, 10, 110);
    elsewhere.segment_code = 1;
    j.on_fill(&elsewhere);
    assert_eq!(j.open_trades(), 1);
    let r = rows(&mut j);
    assert_eq!(
        r.iter()
            .filter(|r| r.state == TradeState::UnmatchedExit)
            .count(),
        2
    );
}

#[test]
fn test_on_fill_without_shares_or_a_price_marks_the_day_and_books_nothing() {
    let mut j = Journal::new(DAY);
    j.on_fill(&fill(1, true, false, 0, 100));
    j.on_fill(&fill(2, true, false, 5, 0));
    assert_eq!(j.open_trades(), 0);
    j.strategy_loaded(id("orb"));
    j.end_day(&end(true, false));
    let r = rows(&mut j);
    assert_eq!((r.len(), r[0].note.as_str()), (1, "records_lost"));
}

#[test]
fn test_on_records_lost_marks_what_is_open_and_the_day_only() {
    let mut j = Journal::new(DAY);
    j.on_fill(&fill(1, true, false, 1, 100));
    j.on_records_lost();
    j.on_fill(&fill(2, false, true, 1, 100));
    j.on_fill(&fill(3, true, false, 1, 100));
    j.on_fill(&fill(4, false, true, 1, 100));
    let r = rows(&mut j);
    let notes: Vec<_> = r
        .iter()
        .filter(|r| r.state == TradeState::Closed)
        .map(|r| r.note.as_str())
        .collect();
    assert_eq!(notes, ["records_lost", ""]);
}

#[test]
fn test_end_day_with_no_trades_no_strategy_and_no_session() {
    // A strategy ran and never asked for anything.
    let mut j = Journal::new(DAY);
    j.on_day_begun(32_400);
    j.strategy_loaded(id("orb"));
    j.end_day(&end(true, false));
    let r = rows(&mut j);
    assert_eq!((r.len(), r[0].state), (1, TradeState::DayEnd));
    assert_eq!(
        (r[0].trades, r[0].gross_paise, r[0].net_paise),
        (Some(0), Some(0), Some(0))
    );
    assert_eq!(
        (r[0].reason.as_str(), r[0].ts_ist_nanos),
        ("no_decisions", DAY * NANOS_PER_DAY)
    );
    assert_eq!(j.day(), DAY + 1);

    // Nothing ran on a session day.
    let mut j = Journal::new(DAY);
    j.on_day_begun(32_400);
    assert!(j.set_idle_reason(Some("paper_chain_off")));
    assert!(!j.set_idle_reason(Some("paper_chain_off")), "unchanged");
    j.end_day(&end(true, false));
    let r = rows(&mut j);
    assert_eq!(
        (r[0].state, r[0].reason.as_str()),
        (TradeState::NotRunning, "paper_chain_off")
    );
    assert_eq!(r[0].trades, None);

    // The app never started that day.
    let mut j = Journal::new(DAY);
    j.end_day(&end(true, true));
    let r = rows(&mut j);
    assert_eq!(r[0].reason, "app_not_started");
    assert_eq!(r[0].note, "written_at_next_start");

    // A weekend.
    let mut j = Journal::new(DAY);
    j.end_day(&end(false, true));
    assert!(rows(&mut j).is_empty());
}

#[test]
fn test_end_day_a_trade_still_open_has_no_result() {
    let mut j = Journal::new(DAY);
    j.on_day_begun(32_400);
    j.on_fill(&fill(1, true, false, 10, 100));
    let _seen = j.on_mark(13, 2, 90);
    j.end_day(&end(true, false));
    let r = rows(&mut j);
    let lost = &r[1];
    assert_eq!(
        (lost.state, lost.reason.as_str()),
        (TradeState::Lost, "open_at_daily_reset")
    );
    assert_eq!(
        (lost.gross_paise, lost.net_paise, lost.last_mark_paise),
        (None, None, Some(90))
    );
    assert_eq!(lost.closed_at_ist_nanos, None);
    assert_eq!((r[2].trades, r[2].still_open), (Some(0), Some(1)));
    assert_eq!(j.open_trades(), 0);
}

#[test]
fn test_on_app_start_the_same_day_picks_the_open_trade_up() {
    let mut j = Journal::new(DAY);
    j.on_day_begun(32_400);
    j.on_decision(id("orb"), 1, 9);
    j.on_fill(&fill(1, true, false, 10, 100));
    let json = serde_json::to_vec(&j.to_file()).expect("write");
    drop(j);
    let mut j = Journal::from_file(serde_json::from_slice(&json).expect("read"));
    assert_eq!(
        j.unsaved_mut().len(),
        1,
        "a row not sent before the crash is sent after it"
    );
    j.on_app_start();
    j.on_day_begun(40_000);
    j.on_fill(&fill(2, false, true, 10, 105));
    j.end_day(&end(true, false));
    let r = rows(&mut j);
    assert_eq!(
        (r[1].gross_paise, r[1].entry_intent_id),
        (Some(50), Some(9))
    );
    assert_eq!(r[1].note, "app_restarted_while_open");
    assert_eq!((r[2].trades, r[2].winners_gross), (Some(1), Some(1)));
    assert_eq!(r[2].note, "app_starts=2");
}

/// What a run of the app leaves behind is what the next one starts from,
/// with nothing lost and nothing reordered.
#[test]
fn test_to_file_and_from_file_carry_everything_across_a_restart() {
    let mut j = Journal::new(DAY);
    j.on_day_begun(33_000);
    j.strategy_loaded(id("quiet"));
    j.on_decision(id("orb"), 1, 41);
    j.on_decision(id("orb"), 9, 49);
    for signal in [3, 1, 2] {
        j.on_fill(&fill(signal, true, false, 10, 100));
    }
    j.on_fill(&fill(4, false, true, 10, 120));
    j.on_records_lost();
    assert!(j.set_idle_reason(Some("paper_chain_off")));
    let file = j.to_file();
    assert_eq!((file.version, file.day), (DIARY_FILE_VERSION, DAY));
    assert_eq!((file.starts, file.first_up_secs), (1, Some(33_000)));
    assert_eq!(file.idle_reason, "paper_chain_off");
    assert!(file.records_lost);
    assert_eq!(file.decisions, [(9, 49)], "a filled one is forgotten");
    let names: Vec<_> = file.strategies.iter().map(|s| s.0.name.as_str()).collect();
    assert_eq!(names, ["orb", "quiet"]);
    let open: Vec<_> = file.open.iter().map(|t| t.trade_id).collect();
    assert_eq!(open, [1, 2], "the first fill was closed");
    assert_eq!(file.unsaved.len(), 4, "three opened and one closed");

    let mut back = Journal::from_file(file.clone());
    assert_eq!(back.to_file(), file);
    assert_eq!((back.day(), back.open_trades()), (DAY, 2));
    assert!(back.on_mark(13, 2, 130), "the open trades are priced again");
}

#[test]
fn test_set_idle_reason_says_only_when_it_changed() {
    let mut j = Journal::new(DAY);
    assert!(!j.set_idle_reason(None), "running from the start");
    assert!(j.set_idle_reason(Some("paper_chain_off")));
    assert!(!j.set_idle_reason(Some("paper_chain_off")));
    assert!(j.set_idle_reason(Some("no_strategy")));
    assert_eq!(j.to_file().idle_reason, "no_strategy");
    assert!(j.set_idle_reason(None));
    assert_eq!(j.to_file().idle_reason, "");
}

/// Loading a strategy again, after a restart or a second list, never wipes
/// what it did today.
#[test]
fn test_strategy_loaded_adds_a_day_row_and_keeps_the_totals() {
    let mut j = Journal::new(DAY);
    j.strategy_loaded(id("orb"));
    assert_eq!(j.to_file().strategies, [(id("orb"), DayTotals::default())]);
    j.on_fill(&fill(1, true, false, 10, 100));
    j.on_fill(&fill(2, false, true, 10, 110));
    let before = j.to_file().strategies;
    assert_eq!((before[0].1.trades, before[0].1.gross_paise), (1, 100));
    j.strategy_loaded(id("orb"));
    assert_eq!(j.to_file().strategies, before);
    let next_version = StrategyId {
        version: 2,
        ..id("orb")
    };
    j.strategy_loaded(next_version);
    assert_eq!(j.to_file().strategies.len(), 2, "a version is its own row");
}

#[test]
fn test_on_decision_counts_every_one_and_forgets_the_oldest_when_full() {
    let mut j = Journal::new(DAY);
    let n = i64::try_from(MAX_WAITING_DECISIONS).expect("small");
    for signal in 0..=n {
        j.on_decision(id("orb"), signal, 500);
    }
    let file = j.to_file();
    assert_eq!(file.strategies[0].1.decisions, n + 1);
    assert_eq!(file.decisions.len(), MAX_WAITING_DECISIONS);
    assert_eq!(file.decisions[0].0, 1, "the oldest went");
    // The forgotten one still opens its trade, without a number.
    j.on_fill(&fill(0, true, false, 1, 100));
    j.on_fill(&fill(1, true, false, 1, 100));
    let r = rows(&mut j);
    assert_eq!(
        (r[0].entry_intent_id, r[1].entry_intent_id),
        (None, Some(500))
    );
}

#[test]
fn test_on_day_begun_says_when_the_app_was_first_up() {
    let note = |ups: &[i64]| {
        let mut j = Journal::new(DAY);
        j.strategy_loaded(id("orb"));
        for up in ups {
            j.on_day_begun(*up);
        }
        j.end_day(&end(true, false));
        let r = rows(&mut j);
        (r[0].state, r[0].note.clone())
    };
    assert_eq!(note(&[33_300]), (TradeState::DayEnd, String::new()));
    assert_eq!(
        note(&[39_661, 45_000]),
        (
            TradeState::DayEnd,
            "app_starts=2;app_up_from=11:01".to_owned()
        )
    );
}

#[test]
fn test_end_day_a_loaded_strategy_that_never_ran_is_not_a_quiet_day() {
    // Loaded, then the chain refused to start.
    let mut j = Journal::new(DAY);
    j.on_day_begun(32_400);
    j.strategy_loaded(id("orb"));
    let _changed = j.set_idle_reason(Some("paper_chain_off"));
    j.end_day(&end(true, false));
    let r = rows(&mut j);
    assert_eq!(r.len(), 1);
    assert_eq!(
        (r[0].state, r[0].recipe.as_str(), r[0].reason.as_str()),
        (TradeState::NotRunning, "orb", "paper_chain_off")
    );
    assert_eq!((r[0].trades, r[0].gross_paise), (None, None));

    // It traded in the morning and the chain was off after a restart.
    let mut j = Journal::new(DAY);
    j.on_day_begun(32_400);
    j.on_decision(id("orb"), 1, 1);
    let _changed = j.set_idle_reason(Some("paper_chain_off"));
    j.end_day(&end(true, false));
    assert_eq!(rows(&mut j)[0].state, TradeState::DayEnd);
}

#[test]
fn test_on_fill_trades_the_paper_book_does_not_hold_never_get_a_result() {
    let with_book = |mut f: PaperFill, after: i64| {
        f.book_shares_after = Some(after);
        f
    };
    // The book lost the first trade in a restart; the app then bought and
    // sold 10 more. The new exit's price must not close the old trade.
    let mut j = Journal::new(DAY);
    j.on_fill(&with_book(fill(1, true, false, 10, 100), 10));
    j.on_fill(&with_book(fill(2, true, false, 10, 200), 10));
    j.on_fill(&with_book(fill(3, false, true, 10, 210), 0));
    let r = rows(&mut j);
    let lost = r
        .iter()
        .find(|r| r.state == TradeState::Lost)
        .expect("lost");
    assert_eq!(
        (lost.trade_id, lost.reason.as_str(), lost.note.as_str()),
        (1, "not_in_the_paper_book", "records_lost")
    );
    let closed = r.iter().find(|r| r.state == TradeState::Closed);
    assert_eq!(
        closed.map(|c| (c.trade_id, c.gross_paise, c.note.as_str())),
        Some((2, Some(100), ""))
    );
    assert_eq!(j.open_trades(), 0);
    assert!(j.to_file().records_lost);

    // Agreement, long and short, changes nothing.
    let mut j = Journal::new(DAY);
    j.on_fill(&with_book(fill(1, false, false, 10, 100), -10));
    j.on_fill(&with_book(fill(2, true, true, 4, 90), -6));
    j.on_fill(&with_book(fill(3, true, true, 6, 90), 0));
    assert!(!j.to_file().records_lost);
    assert_eq!(rows(&mut j)[1].gross_paise, Some(100));

    // Same side, other amount: kept, but marked.
    let mut j = Journal::new(DAY);
    j.on_fill(&with_book(fill(1, true, false, 10, 100), 10));
    j.on_fill(&with_book(fill(2, false, true, 10, 110), 5));
    let r = rows(&mut j);
    assert_eq!(
        (r[1].state, r[1].note.as_str()),
        (TradeState::Closed, "records_lost")
    );
}

#[test]
fn test_move_back_to_goes_on_with_today_and_says_so() {
    let mut j = Journal::new(DAY + 300);
    j.on_day_begun(32_400);
    j.move_back_to(DAY);
    let f = j.to_file();
    assert_eq!((f.day, f.starts, f.records_lost), (DAY, 0, true));
}

#[test]
fn test_take_rows_lost_counts_only_what_no_longer_fits() {
    let mut j = Journal::new(DAY);
    for i in 0..=i64::try_from(MAX_UNSAVED_ROWS).expect("small") {
        j.on_fill(&fill(i, false, true, 1, 100));
    }
    assert_eq!(j.unsaved_mut().len(), MAX_UNSAVED_ROWS);
    assert_eq!(j.unsaved_mut()[0].trade_id, 1, "the oldest went first");
    assert_eq!((j.take_rows_lost(), j.take_rows_lost()), (1, 0));
}

#[test]
fn test_open_trades_and_decisions_are_bounded() {
    let mut j = Journal::new(DAY);
    let n = i64::try_from(MAX_OPEN_TRADES).expect("small");
    for i in 0..=n {
        j.on_decision(id("orb"), i, 1);
    }
    assert_eq!(j.to_file().decisions.len(), MAX_WAITING_DECISIONS);
    for i in 0..=n {
        j.on_fill(&fill(i, true, false, 1, 100));
    }
    assert_eq!(j.open_trades(), MAX_OPEN_TRADES);
    let last = rows(&mut j).pop().expect("row");
    assert_eq!(
        (last.state, last.reason.as_str()),
        (TradeState::Lost, "too_many_open_trades")
    );
}

#[test]
fn test_average_rounds_to_the_nearest_paisa_and_refuses_no_shares() {
    assert_eq!(average(7, 2), Some(4));
    assert_eq!(average(-7, 2), Some(-4));
    assert_eq!(average(10, 3), Some(3));
    assert_eq!(average(10, 0), None);
    assert_eq!(average(i64::MAX, 1), Some(i64::MAX));
}

proptest! {
    /// Random entries, exits, reversals, part exits and restarts, two
    /// strategies and two contracts: no share and no paisa appears or
    /// disappears, and the open shares are the net of the fills.
    #[test]
    fn proptest_no_share_and_no_paisa_is_lost(
        steps in proptest::collection::vec(
            (any::<bool>(), any::<bool>(), 1_i64..500, 1_i64..50_000,
             proptest::option::of(0_i64..5_000), 0_u8..2, 0_u8..2, any::<bool>()),
            1..60,
        )
    ) {
        let mut j = Journal::new(DAY);
        let mut all: Vec<StrategyTradeRow> = Vec::new();
        // Net shares and cash of every fill part booked to a trade.
        let mut cash = 0_i64;
        let mut fees: Option<i64> = Some(0);
        for (i, (buy, exit, qty, price, charge, who, segment, restart)) in
            steps.iter().copied().enumerate()
        {
            let mut f = fill(i64::try_from(i).expect("small"), buy, exit, qty, price);
            f.charges_paise = charge;
            f.strategy = id(if who == 0 { "a" } else { "b" });
            f.segment_code = segment;
            j.on_fill(&f);
            cash += if buy { -qty * price } else { qty * price };
            fees = add(fees, charge);
            all.extend(rows(&mut j));
            if restart {
                let json = serde_json::to_vec(&j.to_file()).expect("write");
                j = Journal::from_file(serde_json::from_slice(&json).expect("read"));
                j.on_app_start();
            }
        }
        let file = j.to_file();
        let closed: Vec<_> = all.iter().filter(|r| r.state == TradeState::Closed).collect();
        let stray: Vec<_> = all.iter().filter(|r| r.state == TradeState::UnmatchedExit).collect();
        for c in &closed {
            prop_assert_eq!(c.qty_in, c.qty_out);
            prop_assert!(c.best_paise.is_some() && c.run_up_paise >= Some(0));
            prop_assert!(c.run_down_paise >= Some(0));
        }
        // Cash = results + what is still open + exits with no trade.
        let gross: i64 = closed.iter().filter_map(|r| r.gross_paise).sum();
        let open: i64 = file.open.iter().map(|t| {
            let v = t.exit_value_paise - t.entry_value_paise;
            if t.buy { v } else { -v }
        }).sum();
        let strays: i64 = stray.iter().map(|r| {
            let v = r.exit_value_paise.unwrap_or(0);
            // `buy` is the side of the trade it belonged to.
            if r.buy == Some(true) { v } else { -v }
        }).sum();
        prop_assert_eq!(cash, gross + open + strays);
        // Charges are conserved whenever all are known.
        if let Some(fees) = fees {
            let booked: i64 = closed.iter().chain(&stray).filter_map(|r| r.charges_paise).sum::<i64>()
                + file.open.iter().filter_map(|t| t.charges_paise).sum::<i64>();
            prop_assert_eq!(fees, booked);
        }
        // The day's totals agree with the rows.
        let day: i64 = file.strategies.iter().map(|(_, t)| t.gross_paise).sum();
        prop_assert_eq!(day, gross);
        let trades: i64 = file.strategies.iter().map(|(_, t)| t.trades).sum();
        prop_assert_eq!(usize::try_from(trades).expect("small"), closed.len());
        // No strategy holds both sides of one contract.
        for t in &file.open {
            prop_assert!(t.qty_in > t.qty_out);
            let one_side = file.open.iter().all(|o| {
                o.strategy != t.strategy || o.segment_code != t.segment_code || o.buy == t.buy
            });
            prop_assert!(one_side);
        }
        prop_assert_eq!(file.open.len(), j.open_trades());
    }

    /// The largest money values never panic or wrap to the wrong sign.
    #[test]
    fn proptest_extreme_amounts_saturate(
        qty in 1_i64..=i64::MAX, a in 1_i64..=i64::MAX, b in 1_i64..=i64::MAX, buy in any::<bool>()
    ) {
        let mut j = Journal::new(DAY);
        j.on_fill(&fill(1, buy, false, qty, a));
        let _seen = j.on_mark(13, 2, b);
        j.on_fill(&fill(2, !buy, true, qty, b));
        j.end_day(&end(true, false));
        let r = rows(&mut j);
        let gain = if buy { i128::from(b) - i128::from(a) } else { i128::from(a) - i128::from(b) };
        let gross = r[1].gross_paise.unwrap_or(0);
        prop_assert!(gross == 0 || (gross > 0) == (gain > 0));
    }
}
