//! A chain started mid-session with a paper trade still open.

use super::*;
use std::sync::Arc;

use crate::restart_holding::{
    ContractTerms, EntryGate, Handback, HeldPosition, OwedWhy, REASON_BOOK_DIFFERS,
    REASON_HELD_ONLY, REASON_OTHER_VERSION, REASON_TRADE_OPEN, REASON_UNLISTED, REASON_WAITING,
    TradeLevels, Verdict,
};

/// 09:25:00.
const START: i64 = OPEN + 600;

fn held(net: i64) -> HeldPosition {
    HeldPosition {
        key: key(),
        net_shares: net,
        avg_paise: Some(10_000),
    }
}

fn levels(stop: Option<i64>, target: Option<i64>) -> TradeLevels {
    TradeLevels {
        key: key(),
        stop_paise: stop,
        target_paise: target,
        owed: None,
        opened_by: Some(("toy".to_owned(), 3)),
        contract: None,
        by_rule: None,
    }
}

/// A chain started at `START` with the switch on, told it holds `positions`
/// and, with a verdict, what the check found.
fn restarted(
    engine: Recorder,
    positions: Vec<HeldPosition>,
    verdict: Option<Verdict>,
) -> LiveFillChain<Recorder> {
    let mut c = LiveFillChain::new(engine, setup(true), params(), START * NS + 1).expect("chain");
    let h = Arc::new(Handback::default());
    c.enable_restart(Arc::clone(&h));
    let run = h.begin_run(positions);
    if let Some(v) = verdict {
        assert!(h.publish(run, v));
    }
    c.apply_handback();
    c
}

fn open_with(trades: Vec<TradeLevels>) -> Option<Verdict> {
    Some(Verdict {
        gate: EntryGate::Open,
        trades,
    })
}

fn decision_notes(out: &[ChainOutput]) -> Vec<Option<String>> {
    events(out)
        .into_iter()
        .filter(|e| e.0 == LiveOrderEventKind::Decision)
        .map(|e| e.2)
        .collect()
}

fn rejects(out: &[ChainOutput]) -> Vec<String> {
    events(out)
        .into_iter()
        .filter(|e| e.0 == LiveOrderEventKind::Reject)
        .filter_map(|e| e.2)
        .collect()
}

fn exiting() -> Recorder {
    Recorder {
        emit_all: true,
        exits: true,
        side: Some(Side::Sell),
        ..Recorder::default()
    }
}

/// The strategy's exit on the candle the restart cut short closes a trade the
/// book still holds, priced after the restart; without the hand-over the same
/// exit is refused.
#[test]
fn test_enable_restart_apply_handback_lets_a_strategy_exit_through_the_cut_candle() {
    let mut c = restarted(exiting(), vec![held(100)], None);
    let mut f = Feed::new();
    f.drive(&mut c, (START + 30, START + 70, 0), |_| 100.0, 1_000);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1, "{:?}", events(&f.out));
    assert!(x[0].exit && x[0].side == Side::Sell);
    assert_eq!((x[0].qty, x[0].filled_qty), (10, 10));
    assert_eq!(
        decision_notes(&f.out),
        vec![Some("strategy;intent=1".to_owned())]
    );
    assert!(
        f.out
            .iter()
            .any(|o| matches!(o, ChainOutput::Cmd(PaperCmd::Mark { .. }))),
        "a held trade is marked again from the first second"
    );

    let mut off = LiveFillChain::new(exiting(), setup(true), params(), START * NS + 1).expect("c");
    off.apply_handback();
    let mut f = Feed::new();
    f.drive(&mut off, (START + 30, START + 70, 0), |_| 100.0, 1_000);
    assert!(executions(&f.out).is_empty());
    assert_eq!(rejects(&f.out), vec!["chain_start".to_owned()]);
}

#[test]
fn test_entries_wait_for_the_check_and_for_the_held_trade_to_close() {
    let c = restarted(Recorder::default(), Vec::new(), None);
    assert_eq!(c.restart_entry_refusal(&key()), Some(REASON_WAITING));
    let c = restarted(Recorder::default(), Vec::new(), open_with(Vec::new()));
    assert_eq!(c.restart_entry_refusal(&key()), None);
    let c = restarted(
        Recorder::default(),
        vec![held(100)],
        open_with(vec![levels(None, None)]),
    );
    assert_eq!(c.restart_entry_refusal(&key()), Some(REASON_TRADE_OPEN));
    let c = restarted(
        Recorder::default(),
        vec![held(100)],
        Some(Verdict {
            gate: EntryGate::Refuse(REASON_BOOK_DIFFERS),
            trades: Vec::new(),
        }),
    );
    assert_eq!(c.restart_entry_refusal(&key()), Some(REASON_BOOK_DIFFERS));
    // Another version's trade, and a contract nothing prices, keep entries
    // blocked even when the book matches.
    let mut other = levels(None, None);
    other.opened_by = Some(("toy".to_owned(), 2));
    let c = restarted(Recorder::default(), vec![held(100)], open_with(vec![other]));
    assert_eq!(c.restart_entry_refusal(&key()), Some(REASON_OTHER_VERSION));
    let mut gone = held(100);
    gone.key.security_id = 9;
    let c = restarted(Recorder::default(), vec![gone], open_with(Vec::new()));
    assert_eq!(c.restart_entry_refusal(&key()), Some(REASON_UNLISTED));
    // Switched off, nothing is refused.
    assert_eq!(
        chain(Recorder::default(), true).restart_entry_refusal(&key()),
        None
    );
}

/// Two strategies share the chain: a trade the second one opened is not
/// "another version's", so entries are not refused for the whole day; a
/// version nobody runs still blocks them.
#[test]
fn test_regression_a_trade_of_the_second_strategy_is_not_another_version() {
    use crate::live_fill::strategy_books::BookMember;
    let member = |name: &str, version: u32| BookMember {
        name: name.to_owned(),
        version,
        daily_loss_limit_rupees: 1_000,
        entries_off: false,
    };
    for (version, want) in [(7, REASON_TRADE_OPEN), (6, REASON_OTHER_VERSION)] {
        let mut c = LiveFillChain::new(Recorder::default(), setup(true), params(), START * NS + 1)
            .expect("chain");
        c.attach_strategy_books(StrategyBooks::new(
            &[member("toy", 3), member("second", 7)],
            &[key()],
            |_| None,
            DAY / 86_400,
        ));
        let h = Arc::new(Handback::default());
        c.enable_restart(Arc::clone(&h));
        let run = h.begin_run(vec![held(100)]);
        let mut trade = levels(None, None);
        trade.opened_by = Some(("second".to_owned(), version));
        assert!(h.publish(run, open_with(vec![trade]).expect("a verdict")));
        c.apply_handback();
        assert_eq!(c.restart_entry_refusal(&key()), Some(want), "{version}");
    }
}

/// A blocked entry leaves a row with its reason and no order.
#[test]
fn test_a_blocked_entry_is_written_down_and_not_held() {
    let mut c = chain(emitting(), true);
    c.enable_restart(Arc::new(Handback::default()));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 125, 0), rising, 1_000);
    assert!(executions(&f.out).is_empty());
    assert_eq!(rejects(&f.out), vec![REASON_WAITING.to_owned()]);
}

/// The stop is passed after the restart while the strategy says nothing: the
/// trade is closed once, whole, and then takes entries again.
#[test]
fn test_a_passed_stop_closes_the_handed_over_trade_with_a_silent_strategy() {
    let mut c = restarted(
        Recorder::default(),
        vec![held(100)],
        open_with(vec![levels(Some(9_500), Some(12_000))]),
    );
    let mut f = Feed::new();
    f.drive(&mut c, (START, START + 20, 0), |_| 100.0, 1_000);
    assert!(executions(&f.out).is_empty(), "between its levels");
    f.drive(&mut c, (START + 20, START + 40, 0), |_| 94.0, 1_000);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1, "{:?}", events(&f.out));
    assert_eq!((x[0].side, x[0].filled_qty), (Side::Sell, 100));
    assert!(x[0].avg_price < 95.0, "the price now, never the old stop");
    assert_eq!(
        decision_notes(&f.out),
        vec![Some("restart:stop".to_owned())]
    );
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 2885,
        segment: 1,
        expected_shares: -100,
        runtime_net_shares: 0,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    f.drive(&mut c, (START + 40, START + 140, 0), |_| 94.0, 1_000);
    assert_eq!(executions(&f.out).len(), 1, "closed once");
    assert_eq!(c.restart_entry_refusal(&key()), None);
}

/// The engine's own list is counted without the contracts that are only held,
/// and a held contract it lists anyway is not added twice.
#[test]
fn test_engine_key_count_leaves_out_contracts_that_are_only_held() {
    let other = InstrumentKey {
        security_id: 9,
        exchange_segment: 1,
    };
    assert_eq!(chain(Recorder::default(), true).engine_key_count(), 1);
    let build = |held: &[InstrumentKey]| {
        LiveFillChain::new_holding(
            Recorder::default(),
            setup(true),
            held,
            params(),
            START * NS + 1,
        )
        .expect("chain")
    };
    let c = build(&[key(), other]);
    assert_eq!((c.engine_key_count(), c.net_shares.len()), (1, 2));
    assert!(!c.held_only(0) && c.held_only(1));
    let c = build(&[key()]);
    assert_eq!((c.engine_key_count(), c.net_shares.len()), (1, 1));
}

/// A held contract that is not in today's list: the engine never hears of it,
/// no entry goes out on it, and it is closed with the tick and lot size its
/// entry was priced with. Without those nothing is sent and no row repeats.
#[test]
fn test_new_holding_closes_a_contract_outside_the_list_the_engine_never_sees() {
    for known in [true, false] {
        let mut s = setup(false);
        s.universe = vec![InstrumentKey {
            security_id: 9,
            exchange_segment: 1,
        }];
        let mut c = LiveFillChain::new_holding(exiting(), s, &[key()], params(), START * NS + 1)
            .expect("chain");
        let h = Arc::new(Handback::default());
        c.enable_restart(Arc::clone(&h));
        let run = h.begin_run(vec![held(100)]);
        let mut l = levels(Some(9_500), None);
        l.contract = known.then(|| ContractTerms {
            tick_paise: 5,
            lot_size: 1,
            symbol: "RELIANCE".to_owned(),
        });
        assert!(h.publish(run, open_with(vec![l]).expect("verdict")));
        c.apply_handback();
        assert_eq!(c.restart_entry_refusal(&key()), Some(REASON_HELD_ONLY));
        let mut f = Feed::new();
        f.drive(&mut c, (START, START + 80, 0), |_| 94.0, 1_000);
        assert!(c.engine().bars.is_empty(), "not in the engine's list");
        let x = executions(&f.out);
        if known {
            assert_eq!(x.len(), 1, "{:?}", events(&f.out));
            assert_eq!((x[0].side, x[0].filled_qty), (Side::Sell, 100));
        } else {
            assert!(x.is_empty());
            assert!(events(&f.out).is_empty());
        }
    }
}

/// A part exit owed never takes the place of a stop that was passed, even
/// when the price is back above it before the exit can go out.
#[test]
fn test_a_passed_stop_is_not_replaced_by_a_part_exit() {
    let mut c = LiveFillChain::new(Recorder::default(), setup(true), params(), START * NS + 1)
        .expect("chain");
    let h = Arc::new(Handback::default());
    c.enable_restart(Arc::clone(&h));
    let run = h.begin_run(vec![held(100)]);
    let first = open_with(vec![levels(Some(9_500), None)]).expect("verdict");
    assert!(h.publish(run, first));
    c.apply_handback();
    let mut f = Feed::new();
    // The stop is passed while a dropped tick keeps every order back.
    f.drop_seq = 1;
    f.drive(&mut c, (START, START + 5, 0), |_| 94.0, 1_000);
    assert!(executions(&f.out).is_empty());
    let mut part = levels(Some(9_500), None);
    part.owed = Some((OwedWhy::LostExit, 60));
    assert!(h.publish(run, open_with(vec![part]).expect("verdict")));
    c.apply_handback();
    f.drive(&mut c, (START + 5, START + 200, 0), |_| 100.0, 1_000);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1, "{:?}", events(&f.out));
    assert_eq!(x[0].filled_qty, 100);
}

/// A stop touched after the start but before the day's rows could be read is
/// still acted on when it comes: those prices may be in a spill file, where
/// the look-back cannot see them. One never touched closes nothing.
#[test]
fn test_regression_a_stop_touched_before_its_level_arrived_closes_the_trade() {
    for touched in [true, false] {
        let mut c = LiveFillChain::new(Recorder::default(), setup(true), params(), START * NS + 1)
            .expect("chain");
        let h = Arc::new(Handback::default());
        c.enable_restart(Arc::clone(&h));
        let run = h.begin_run(vec![held(100)]);
        c.apply_handback();
        let mut f = Feed::new();
        let dip = if touched { 94.0 } else { 96.0 };
        let price = |s: i64| if s == START + 10 { dip } else { 100.0 };
        f.drive(&mut c, (START, START + 30, 0), price, 1_000);
        assert!(executions(&f.out).is_empty(), "no level is known yet");
        assert!(h.publish(
            run,
            open_with(vec![levels(Some(9_500), None)]).expect("verdict")
        ));
        c.apply_handback();
        f.drive(&mut c, (START + 30, START + 110, 0), |_| 100.0, 1_000);
        let x = executions(&f.out);
        assert_eq!(x.len(), usize::from(touched), "{:?}", events(&f.out));
        if touched {
            assert_eq!((x[0].side, x[0].filled_qty), (Side::Sell, 100));
            assert_eq!(
                decision_notes(&f.out),
                vec![Some("restart:missed_during_restart_stop".to_owned())]
            );
        }
    }
}

/// A strategy exit that was held and then refused (a dropped tick in its fill
/// window) sent nothing, so it is owed like one refused at once.
#[test]
fn test_a_strategy_exit_refused_while_held_is_owed() {
    let engine = Recorder {
        entry_then_exit: true,
        ..Recorder::default()
    };
    let mut c = restarted(engine, vec![held(100)], open_with(vec![levels(None, None)]));
    let mut f = Feed::new();
    // The second candle's exit is decided at START + 121; no volume, so it is
    // still held when the drop is seen.
    f.drive(&mut c, (START, START + 124, 0), |_| 100.0, 0);
    assert_eq!(c.held_orders(), 1, "{:?}", events(&f.out));
    f.drop_seq = 1;
    f.drive(&mut c, (START + 124, START + 320, 0), |_| 100.0, 1_000);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1, "{:?}", events(&f.out));
    assert_eq!((x[0].side, x[0].qty), (Side::Sell, 10));
}

/// The runtime could not book the exit: the trade is still held, so it is
/// asked again after a fill window.
#[test]
fn test_an_unbooked_exit_is_asked_again() {
    let mut lost = levels(None, None);
    lost.owed = Some((OwedWhy::LostExit, 0));
    let mut c = restarted(Recorder::default(), vec![held(-100)], open_with(vec![lost]));
    let mut f = Feed::new();
    f.drive(&mut c, (START, START + 10, 0), |_| 100.0, 1_000);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1);
    assert_eq!((x[0].side, x[0].filled_qty), (Side::Buy, 100));
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 2885,
        segment: 1,
        expected_shares: 100,
        runtime_net_shares: -100,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    f.drive(&mut c, (START + 10, START + 80, 0), |_| 100.0, 1_000);
    assert_eq!(executions(&f.out).len(), 2);
}

/// A strategy exit refused for a dropped tick is not forgotten: the same
/// shares go out once the stretch is behind.
#[test]
fn test_a_refused_strategy_exit_of_a_held_trade_is_owed() {
    let engine = Recorder {
        entry_then_exit: true,
        ..Recorder::default()
    };
    let mut c = restarted(engine, vec![held(100)], open_with(vec![levels(None, None)]));
    let mut f = Feed::new();
    f.drive(&mut c, (START, START + 115, 0), |_| 100.0, 1_000);
    assert_eq!(rejects(&f.out), vec![REASON_TRADE_OPEN.to_owned()]);
    f.drop_seq = 1;
    f.drive(&mut c, (START + 115, START + 300, 0), |_| 100.0, 1_000);
    assert!(rejects(&f.out).contains(&"tick_dropped".to_owned()));
    let x = executions(&f.out);
    assert_eq!(x.len(), 1, "{:?}", events(&f.out));
    assert_eq!((x[0].side, x[0].qty), (Side::Sell, 10));
    assert!(decision_notes(&f.out).contains(&Some("restart:strategy_exit".to_owned())));
}

/// A day roll forgets the trades: the book was reset with the day.
#[test]
fn test_new_day_forgets_handed_over_trades() {
    let mut c = restarted(
        Recorder::default(),
        vec![held(100)],
        open_with(vec![levels(Some(9_500), None)]),
    );
    c.new_day((OPEN + 86_400) * NS).expect("day");
    assert_eq!(c.restart_entry_refusal(&key()), None);
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

    /// Whatever the prices do, a handed-over trade is never sold past what is
    /// held, never bought, and is closed when the stop is passed with time
    /// left to fill.
    #[test]
    fn proptest_a_handed_over_trade_never_over_closes_and_obeys_its_stop(
        prices in proptest::collection::vec(98.0f32..102.0, 60),
        stop in 9_700i64..10_300,
        shares in 1i64..=100,
    ) {
        let mut c = restarted(
            Recorder::default(),
            vec![held(shares)],
            open_with(vec![levels(Some(stop), None)]),
        );
        let mut f = Feed::new();
        let at = |s: i64| {
            let i = usize::try_from(s - START).unwrap_or(0).min(prices.len() - 1);
            prices[i]
        };
        f.drive(&mut c, (START, START + 60, 0), at, 100_000);
        let x = executions(&f.out);
        let sold: i64 = x.iter().map(|e| e.filled_qty).sum();
        proptest::prop_assert!(x.iter().all(|e| e.exit && e.side == Side::Sell));
        proptest::prop_assert!(sold <= shares);
        let passed_in_time = prices[..50]
            .iter()
            .any(|p| (f64::from(*p) * 100.0).round() < stop as f64);
        if passed_in_time {
            proptest::prop_assert_eq!(sold, shares);
        }
    }
}

/// The exit watch never saw the entry of a handed-over trade. It is closed at
/// the watch's square-off time all the same, like every other position.
#[test]
fn test_regression_a_handed_over_trade_is_squared_off_with_the_exit_watch_on() {
    for watch in [true, false] {
        let mut c = restarted(
            Recorder::default(),
            vec![held(100)],
            open_with(vec![levels(None, None)]),
        );
        if watch {
            c.enable_exit_watch(tickvault_common::config::LiveFillExitWatchConfig {
                enabled: true,
                square_off_secs_of_day_ist: u32::try_from(START + 60 - DAY).expect("fits"),
                ..tickvault_common::config::LiveFillExitWatchConfig::default()
            })
            .expect("rules");
        }
        let mut f = Feed::new();
        f.drive(&mut c, (START, START + 50, 0), |_| 100.0, 1_000);
        assert!(executions(&f.out).is_empty(), "not before its time");
        f.drive(&mut c, (START + 50, START + 100, 0), |_| 100.0, 1_000);
        let x = executions(&f.out);
        if !watch {
            assert!(x.is_empty(), "as before");
            continue;
        }
        assert_eq!(x.len(), 1, "{:?}", events(&f.out));
        assert!(x[0].exit);
        assert_eq!((x[0].side, x[0].filled_qty), (Side::Sell, 100));
        assert!(decision_notes(&f.out).contains(&Some("restart:square_off".to_owned())));
    }
}

/// A strategy's saved book still names a trade the runtime no longer holds:
/// the hand-over frees the contract, and a trade it does name stays.
#[test]
fn test_regression_a_saved_position_the_runtime_lost_leaves_the_book() {
    use crate::live_fill::strategy_books::BookMember;
    use crate::live_fill::strategy_books_state::{SavedBooks, SavedHolding};
    for (positions, left) in [(Vec::new(), vec![]), (vec![held(10)], vec![(0, 10)])] {
        let mut c = LiveFillChain::new(Recorder::default(), setup(true), params(), START * NS + 1)
            .expect("chain");
        let mut books = StrategyBooks::new(
            &[BookMember {
                name: "toy".to_owned(),
                version: 3,
                daily_loss_limit_rupees: 1_000,
                entries_off: false,
            }],
            &[key()],
            |_| None,
            DAY / 86_400,
        );
        books.restore(&SavedBooks {
            day: DAY / 86_400,
            strategies: Vec::new(),
            holdings: vec![SavedHolding {
                security_id: 2885,
                segment: 1,
                owner: Some("toy".to_owned()),
                shares: 10,
                cost_paise: 100_000,
                lot_size: 1,
                mark_paise: 10_000,
            }],
        });
        c.attach_strategy_books(books);
        let h = Arc::new(Handback::default());
        c.enable_restart(Arc::clone(&h));
        let _run = h.begin_run(positions);
        c.apply_handback();
        let now: Vec<(u32, i64)> = c.strategy_books().expect("on").positions().collect();
        assert_eq!(now, left);
    }
}
