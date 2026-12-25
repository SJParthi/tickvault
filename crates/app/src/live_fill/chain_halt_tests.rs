//! Tests for the halt inside the paper chain. The engines are TEST DOUBLES.

use super::halt::{REASON_CLOSED_WITH_POSITION, is_halt_refusal};
use super::*;
use tickvault_common::market_halt::{
    HaltDay, HaltState, HaltWindow, REASON_HALT_CANDLE, REASON_HALT_UNKNOWN, REASON_HALTED,
};

/// Asks for one exit of ten shares on its first strategy candle.
#[derive(Debug, Default)]
struct OneExit {
    asked: bool,
    cols: Vec<String>,
    /// The intent id of every answer it was given.
    heard: Vec<u64>,
}

impl StrategyEngine for OneExit {
    fn configure(
        &mut self,
        _recipe: &Recipe,
        _params: Option<&ParamSnapshot>,
        _universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        Ok(())
    }
    fn on_tick(&mut self, _tick: &TickInput, _out: &mut IntentSink) {}
    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink) {
        if !self.asked {
            self.asked = true;
            out.push(exit_intent(bar.key));
        }
    }
    fn on_order_update(&mut self, n: &tickvault_trading::brutex_host::engine::OrderNotice) {
        self.heard.push(n.intent_id);
    }
    fn value_columns(&self) -> &[String] {
        &self.cols
    }
    fn bar_values(&self, _key: InstrumentKey, _tf: u8, _out: &mut [f64]) -> bool {
        false
    }
}

fn exit_intent(key: InstrumentKey) -> OrderIntent {
    OrderIntent {
        key,
        timeframe: 0,
        kind: IntentKind::Exit,
        side: Side::Sell,
        qty_lots: 10,
        entry_price: 0.0,
        stop_loss: 0.0,
        target: 0.0,
        intent_id: 7,
        at_ist_secs: 0,
    }
}

fn halt_day(state: HaltState, windows: &[(i64, Option<i64>)]) -> HaltDay {
    HaltDay {
        state,
        windows: windows
            .iter()
            .map(|&(from, to)| HaltWindow { from, to })
            .collect(),
        ..HaltDay::new(DAY / 86_400)
    }
}

/// Drives `f` over `(from, to, tail)` while beating `day` at every simulated
/// pass so `HaltSwitch::is_fresh` stays within its two-sided 30 s freshness
/// window, mirroring the production 1 Hz watcher heartbeat.
fn drive_beating<E: StrategyEngine>(
    f: &mut Feed,
    c: &mut LiveFillChain<E>,
    day: Option<&HaltDay>,
    (from, to, tail): (i64, i64, i64),
    price: impl Fn(i64) -> f32,
    vol: u32,
) {
    let mut s = from;
    let mut now = from * NS;
    let end = (to + tail) * NS;
    while now <= end {
        if let Some(d) = day {
            c.halt_switch().publish(d, now / NS);
        }
        while s < to && s * NS + 300_000_000 <= now {
            f.cum += vol;
            let mut t = tap(s, s * NS + 300_000_000, price(s), f.cum, f.drop_seq);
            t.volume_delta = vol;
            t.first_bucket_volume_delta = vol;
            c.on_tap(&t);
            s += 1;
        }
        pass(c, now);
        c.drain_outputs(|o| f.out.push(o));
        now += 100_000_000;
    }
}

/// A chain holding ten shares, whose only exit was caught by a halt that
/// began at 09:16:00.
fn caught(guard: bool) -> (LiveFillChain<OneExit>, Feed) {
    let mut c = LiveFillChain::new(OneExit::default(), setup(true), params(), (OPEN - 600) * NS)
        .expect("chain");
    c.halt_switch().set_effects(guard, false);
    let open = halt_day(HaltState::Open, &[]);
    c.halt_switch().publish(&open, OPEN);
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 2885,
        segment: 1,
        expected_shares: 0,
        runtime_net_shares: 10,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    let mut f = Feed::new();
    drive_beating(
        &mut f,
        &mut c,
        Some(&open),
        (OPEN, OPEN + 60, 0),
        |_| 100.0,
        1_000,
    );
    let halted = halt_day(HaltState::Halted, &[(OPEN + 60, None)]);
    drive_beating(
        &mut f,
        &mut c,
        Some(&halted),
        (OPEN + 60, OPEN + 60, 300),
        |_| 100.0,
        1_000,
    );
    assert!(executions(&f.out).is_empty(), "nothing trades in the halt");
    (c, f)
}

fn trade_again(c: &mut LiveFillChain<OneExit>, f: &mut Feed) {
    let open = halt_day(HaltState::Open, &[(OPEN + 60, Some(OPEN + 400))]);
    drive_beating(
        f,
        c,
        Some(&open),
        (OPEN + 400, OPEN + 500, 66),
        |_| 90.0,
        1_000,
    );
}

#[test]
fn test_send_owed_exits_sends_a_caught_exit_once_at_the_new_price() {
    let (mut c, mut f) = caught(true);
    assert_eq!(c.owed_exits(), 1);
    trade_again(&mut c, &mut f);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1, "{:?}", events(&f.out));
    assert!(x[0].exit);
    assert_eq!(x[0].filled_qty, 10);
    assert!(x[0].avg_price > 80.0 && x[0].avg_price <= 90.0, "{x:?}");
    assert_eq!((c.owed_exits(), c.net_shares[0]), (0, 0));
}

#[test]
fn test_send_owed_exits_does_not_wait_for_the_rule_table() {
    let (mut c, mut f) = caught(true);
    // Halted and cleared by the owner with no rules filled in.
    let unknown = halt_day(HaltState::Unknown, &[(OPEN + 60, Some(OPEN + 400))]);
    drive_beating(
        &mut f,
        &mut c,
        Some(&unknown),
        (OPEN + 400, OPEN + 500, 66),
        |_| 90.0,
        1_000,
    );
    assert_eq!(executions(&f.out).len(), 1, "{:?}", events(&f.out));
    assert_eq!(c.owed_exits(), 0);
}

#[test]
fn test_owe_refused_exit_is_inert_with_the_guard_off() {
    let (mut c, mut f) = caught(false);
    assert_eq!(c.owed_exits(), 0);
    trade_again(&mut c, &mut f);
    assert!(executions(&f.out).is_empty(), "as before this module");
    assert_eq!(c.net_shares[0], 10);
}

#[test]
fn test_send_owed_exits_checks_the_position_again() {
    let (mut c, mut f) = caught(true);
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 2885,
        segment: 1,
        expected_shares: 0,
        runtime_net_shares: 0,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    trade_again(&mut c, &mut f);
    assert!(executions(&f.out).is_empty(), "nothing left to close");
    assert_eq!(c.owed_exits(), 0);
}

#[test]
fn test_send_owed_exits_drops_an_exit_no_halt_touched() {
    let (mut c, mut f) = caught(true);
    // It was our own feed: the day has no halt.
    let open = halt_day(HaltState::Open, &[]);
    drive_beating(
        &mut f,
        &mut c,
        Some(&open),
        (OPEN + 400, OPEN + 500, 66),
        |_| 90.0,
        1_000,
    );
    assert!(executions(&f.out).is_empty());
    assert_eq!(c.owed_exits(), 0);
}

#[test]
fn test_settle_owed_exits_at_close_records_the_open_position_once() {
    let (mut c, mut f) = caught(true);
    let closed = halt_day(HaltState::Closed, &[(OPEN + 60, None)]);
    drive_beating(
        &mut f,
        &mut c,
        Some(&closed),
        (OPEN + 400, OPEN + 400, 60),
        |_| 90.0,
        1_000,
    );
    let rows = events(&f.out)
        .into_iter()
        .filter(|e| e.2.as_deref() == Some(REASON_CLOSED_WITH_POSITION))
        .count();
    assert_eq!(rows, 1);
    assert_eq!((c.owed_exits(), c.net_shares[0]), (0, 10));
}

#[test]
fn test_owe_unfilled_exit_keeps_whole_lots_of_what_is_left() {
    let (mut c, _) = caught(true);
    assert_eq!(c.take_owed_lots(), Some(10));
    let intent = exit_intent(key());
    let finish = |c: &mut LiveFillChain<OneExit>, lot: u32, filled: u64, exit: bool| {
        let base = c.base_event(&intent, None, 10).expect("row");
        let sb = SecondBar {
            sec: OPEN,
            high_paise: 10_000,
            low_paise: 10_000,
            volume: 1,
        };
        c.owe_unfilled_exit(&Finished::Filled {
            order: HeldOrder {
                key_index: 0,
                key: key(),
                frame_index: 1,
                candle_open_secs: OPEN,
                candle_end_secs: OPEN + 60,
                side: Side::Sell,
                qty: 10,
                tick_paise: 5,
                participation_bps: 2_500,
                decision_bar: sb,
                book: None,
                limit_paise: 9_000,
                reduce_only: exit,
                meta: OrderMeta {
                    base,
                    lot_size: lot,
                    limit_paise: 9_000,
                    exit,
                    levels: EntryLevels::default(),
                    watched: false,
                    intent,
                },
            },
            summary: tickvault_trading::brutex_host::worst_fill::FillSummary {
                filled_qty: filled,
                vwap_paise: None,
                unfilled_qty: 10 - filled,
                seconds_used: 1,
                depth_exhausted: false,
            },
            late_fill_ticks: 0,
            beyond_limit_qty: 0,
            beyond_limit_seconds: false,
        });
        c.take_owed_lots()
    };
    assert_eq!(finish(&mut c, 1, 3, true), Some(7));
    assert_eq!(
        finish(&mut c, 5, 7, true),
        Some(1),
        "7 shares are 1 lot of 5"
    );
    assert_eq!(finish(&mut c, 1, 10, true), None, "all of it went out");
    assert_eq!(finish(&mut c, 1, 0, false), None, "an entry is never owed");
}

#[test]
fn test_halt_refuses_entry_while_halted_or_unknown() {
    for (state, reason) in [
        (Some(HaltState::Halted), REASON_HALTED),
        (None, REASON_HALT_UNKNOWN),
    ] {
        let mut c = chain(emitting(), true);
        c.halt_switch().set_effects(true, false);
        let day = state.map(|s| halt_day(s, &[(OPEN + 30, None)]));
        let mut f = Feed::new();
        drive_beating(
            &mut f,
            &mut c,
            day.as_ref(),
            (OPEN, OPEN + 130, 66),
            rising,
            1_000,
        );
        assert!(executions(&f.out).is_empty());
        assert!(
            events(&f.out)
                .iter()
                .any(|e| e.0 == LiveOrderEventKind::Reject
                    && e.1 == 1
                    && e.2.as_deref() == Some(reason)),
            "{:?}",
            events(&f.out)
        );
        assert_eq!(c.counters().sent, 0);
    }
}

#[test]
fn test_halt_refuses_entry_changes_nothing_with_the_guard_off() {
    let run = |halted: bool| {
        let mut c = chain(emitting(), true);
        let day = halted.then(|| halt_day(HaltState::Halted, &[(OPEN, None)]));
        let mut f = Feed::new();
        drive_beating(
            &mut f,
            &mut c,
            day.as_ref(),
            (OPEN, OPEN + 130, 66),
            rising,
            1_000,
        );
        format!("{:?}", executions(&f.out))
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn test_halt_refuses_entry_only_on_the_candle_the_halt_touched() {
    let engine = Recorder {
        emit_all: true,
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    c.halt_switch().set_effects(true, false);
    let open = halt_day(HaltState::Open, &[(OPEN + 10, Some(OPEN + 20))]);
    let mut f = Feed::new();
    drive_beating(
        &mut f,
        &mut c,
        Some(&open),
        (OPEN, OPEN + 130, 66),
        rising,
        1_000,
    );
    let ev = events(&f.out);
    assert_eq!(
        ev.iter()
            .filter(|e| e.2.as_deref() == Some(REASON_HALT_CANDLE))
            .count(),
        1,
        "{ev:?}"
    );
    assert!(!executions(&f.out).is_empty(), "{ev:?}");
}

#[test]
fn test_refuse_held_entry_in_halt_stops_a_held_entry_and_never_the_exit() {
    let engine = Recorder {
        entry_then_exit: true,
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    c.halt_switch().set_effects(true, false);
    let open = halt_day(HaltState::Open, &[]);
    let mut f = Feed::new();
    drive_beating(
        &mut f,
        &mut c,
        Some(&open),
        (OPEN, OPEN + 60, 0),
        |_| 100.0,
        1_000,
    );
    drive_beating(
        &mut f,
        &mut c,
        Some(&open),
        (OPEN + 60, OPEN + 119, 0),
        |_| 100.0,
        0,
    );
    assert!(executions(&f.out).is_empty(), "the entry is still held");
    let halted = halt_day(HaltState::Halted, &[(OPEN + 119, None)]);
    drive_beating(
        &mut f,
        &mut c,
        Some(&halted),
        (OPEN + 119, OPEN + 200, 5),
        |_| 100.0,
        1_000,
    );
    let rows: Vec<_> = f
        .out
        .iter()
        .filter_map(|o| match o {
            ChainOutput::Event(e) if e.reason.as_deref() == Some(REASON_HALTED) => Some((
                e.event,
                e.seq,
                e.remainder_qty,
                e.model_price_paise.is_some(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(rows, vec![(LiveOrderEventKind::Reject, 2, Some(10), true)]);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1, "{:?}", events(&f.out));
    assert!(x[0].exit);
}

#[test]
fn test_is_halt_refusal_knows_its_own_reasons_only() {
    for s in HaltState::ALL {
        if let Some(why) = s.entry_refusal() {
            assert!(is_halt_refusal(why));
        }
    }
    assert!(is_halt_refusal(REASON_HALT_CANDLE));
    assert!(!is_halt_refusal(REASON_CLOSED_WITH_POSITION));
    assert!(!is_halt_refusal(REASON_FEED_TIME_ALARM));
}

/// An entry held in its fill window and then refused by a halt, by the
/// owner's stop or at the square-off time: its strategy's book lets it go
/// (and the strategy hears "refused"), so the contract is free again.
#[test]
fn test_regression_a_held_entry_refused_late_leaves_the_strategys_book() {
    use crate::live_fill::strategy_books::BookMember;
    for way in ["halt", "owner", "square_off"] {
        let engine = Recorder {
            entry_then_exit: true,
            ..Recorder::default()
        };
        let mut c = chain(engine, true);
        let member = BookMember {
            name: "toy".to_owned(),
            version: 3,
            daily_loss_limit_rupees: 1_000,
            entries_off: false,
        };
        c.attach_strategy_books(StrategyBooks::new(
            &[member],
            &[key()],
            |_| None,
            DAY / 86_400,
        ));
        c.halt_switch().set_effects(true, false);
        let open = halt_day(HaltState::Open, &[]);
        let dir = owner_on(&c, &format!("books-{way}"));
        let mut f = Feed::new();
        drive_beating(
            &mut f,
            &mut c,
            Some(&open),
            (OPEN, OPEN + 60, 0),
            |_| 100.0,
            1_000,
        );
        drive_beating(
            &mut f,
            &mut c,
            Some(&open),
            (OPEN + 60, OPEN + 119, 0),
            |_| 100.0,
            0,
        );
        assert_eq!(c.held_orders(), 1, "{way}: the entry is still held");
        let refused = |c: &LiveFillChain<Recorder>| {
            c.strategy_books()
                .map_or(u64::MAX, |b| b.score(0).entries_refused)
        };
        assert_eq!(refused(&c), 0, "{way}");
        let mut after_day = open.clone();
        match way {
            "halt" => after_day = halt_day(HaltState::Halted, &[(OPEN + 119, None)]),
            "owner" => assert!(
                c.owner_control()
                    .apply(&Action::Stop, "r1", (OPEN + 119) * NS)
                    .is_ok()
            ),
            _ => {
                let base = f.out.iter().find_map(|o| match o {
                    ChainOutput::Event(e) if e.event == LiveOrderEventKind::Decision => {
                        Some((**e).clone())
                    }
                    _ => None,
                });
                c.refuse_held_at_square_off(base.expect("the entry's row"), 10, None, 0);
            }
        }
        if way != "square_off" {
            drive_beating(
                &mut f,
                &mut c,
                Some(&after_day),
                (OPEN + 119, OPEN + 200, 5),
                |_| 100.0,
                1_000,
            );
        }
        assert_eq!(refused(&c), 1, "{way}: {:?}", events(&f.out));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// An exit of another strategy's trade is refused and not kept for after the
/// halt: sent then, it would close that trade as if its owner had asked.
#[test]
fn test_regression_an_exit_of_anothers_trade_is_not_owed_after_a_halt() {
    use crate::live_fill::strategy_books::BookMember;
    use crate::live_fill::strategy_books_state::{SavedBooks, SavedHolding};
    let member = |name: &str| BookMember {
        name: name.to_owned(),
        version: 3,
        daily_loss_limit_rupees: 1_000,
        entries_off: false,
    };
    let mut c = LiveFillChain::new(OneExit::default(), setup(true), params(), (OPEN - 600) * NS)
        .expect("chain");
    let mut books = StrategyBooks::new(
        &[member("toy"), member("holder")],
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
            owner: Some("holder".to_owned()),
            shares: 10,
            cost_paise: 100_000,
            lot_size: 1,
            mark_paise: 10_000,
        }],
    });
    c.attach_strategy_books(books);
    c.halt_switch().set_effects(true, false);
    let open = halt_day(HaltState::Open, &[]);
    c.halt_switch().publish(&open, OPEN);
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 2885,
        segment: 1,
        expected_shares: 0,
        runtime_net_shares: 10,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    let mut f = Feed::new();
    drive_beating(
        &mut f,
        &mut c,
        Some(&open),
        (OPEN, OPEN + 60, 0),
        |_| 100.0,
        1_000,
    );
    let halted = halt_day(HaltState::Halted, &[(OPEN + 60, None)]);
    drive_beating(
        &mut f,
        &mut c,
        Some(&halted),
        (OPEN + 60, OPEN + 60, 300),
        |_| 100.0,
        1_000,
    );
    assert!(
        events(&f.out)
            .iter()
            .any(|e| e.0 == LiveOrderEventKind::Reject),
        "{:?}",
        events(&f.out)
    );
    assert_eq!(c.owed_exits(), 0);
    trade_again(&mut c, &mut f);
    assert!(executions(&f.out).is_empty(), "{:?}", events(&f.out));
    assert_eq!(c.net_shares[0], 10);
}

/// The strategy's exit is caught by a halt and the market then closes for the
/// day: the chain's own closing row is not a second answer to that one ask,
/// and an exit the chain asks for itself is no answer at all.
#[test]
fn test_regression_the_chains_own_refused_exit_is_not_told_to_the_strategy() {
    use crate::live_fill::strategy_books::BookMember;
    use crate::live_fill::strategy_books_state::{SavedBooks, SavedHolding};
    let mut c = LiveFillChain::new(OneExit::default(), setup(true), params(), (OPEN - 600) * NS)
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
    c.halt_switch().set_effects(true, false);
    let open = halt_day(HaltState::Open, &[]);
    c.halt_switch().publish(&open, OPEN);
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 2885,
        segment: 1,
        expected_shares: 0,
        runtime_net_shares: 10,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    let mut f = Feed::new();
    drive_beating(
        &mut f,
        &mut c,
        Some(&open),
        (OPEN, OPEN + 60, 0),
        |_| 100.0,
        1_000,
    );
    let halted = halt_day(HaltState::Halted, &[(OPEN + 60, None)]);
    drive_beating(
        &mut f,
        &mut c,
        Some(&halted),
        (OPEN + 60, OPEN + 60, 300),
        |_| 100.0,
        1_000,
    );
    assert_eq!(c.owed_exits(), 1, "{:?}", events(&f.out));
    assert_eq!(c.engine().heard, vec![7], "its one answer");
    let closed = halt_day(HaltState::Closed, &[(OPEN + 60, None)]);
    drive_beating(
        &mut f,
        &mut c,
        Some(&closed),
        (OPEN + 400, OPEN + 400, 60),
        |_| 90.0,
        1_000,
    );
    let closed = |e: &(LiveOrderEventKind, i32, Option<String>)| {
        e.2.as_deref() == Some(REASON_CLOSED_WITH_POSITION)
    };
    assert!(
        events(&f.out).iter().any(closed),
        "the row is still written"
    );
    assert_eq!(c.engine().heard, vec![7], "never a second one");
}

/// One exit refused again and again is owed once, for what is asked last.
#[test]
fn test_regression_the_same_exit_is_owed_once() {
    let (mut c, _) = caught(true);
    assert_eq!(c.owed_exits(), 1);
    let bar = ClosedBar {
        key: key(),
        frame_secs: 60,
        frame_index: 1,
        bucket_open_secs: OPEN + 60,
        bucket_end_secs: OPEN + 120,
        open: 100.0,
        high: 100.0,
        low: 100.0,
        close: 100.0,
        volume: 1,
        tick_count: 1,
        last_tick_exchange_secs: OPEN + 119,
        last_tick_receipt_ns: 0,
        close_by: tickvault_trading::brutex_host::live_candles::CloseBy::Clock,
        trigger_ns: 0,
        close_delay_ns: 0,
    };
    for lots in (1..=9).rev() {
        c.counters.refused += 1;
        let before = c.counters.refused - 1;
        let again = OrderIntent {
            qty_lots: lots,
            ..exit_intent(key())
        };
        c.owe_refused_exit(&again, &bar, before);
        assert_eq!(c.owed_exits(), 1);
    }
    // Another exit of the same position is its own.
    c.counters.refused += 1;
    let before = c.counters.refused - 1;
    let other = OrderIntent {
        intent_id: 8,
        ..exit_intent(key())
    };
    c.owe_refused_exit(&other, &bar, before);
    assert_eq!(c.owed_exits(), 2);
}
