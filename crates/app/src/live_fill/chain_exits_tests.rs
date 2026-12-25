//! The exit watch driven through the whole paper chain: ticks in, order rows
//! and paper commands out. The engine is a TEST DOUBLE with a fixed script.

use super::*;
use crate::live_fill::exit_watch::{REASON_AFTER_SQUARE_OFF, REASON_NO_STOP, REASON_NOT_CLOSED};
use tickvault_common::config::LiveFillExitWatchConfig;

/// Asks for `script[n]` on its n-th bar, and for `on_tick` once when a tick
/// of that second arrives. TEST DOUBLE.
#[derive(Debug, Default)]
struct PlannedEngine {
    bars: usize,
    script: Vec<Option<OrderIntent>>,
    on_tick: Option<(u32, OrderIntent)>,
    cols: Vec<String>,
}

impl StrategyEngine for PlannedEngine {
    fn configure(
        &mut self,
        _recipe: &Recipe,
        _params: Option<&ParamSnapshot>,
        _universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        Ok(())
    }
    fn on_tick(&mut self, tick: &TickInput, out: &mut IntentSink) {
        if let Some((sec, i)) = self.on_tick
            && tick.exchange_time_ist_secs == sec
        {
            out.push(i);
            self.on_tick = None;
        }
    }
    fn on_bar(&mut self, _bar: &BarInput, out: &mut IntentSink) {
        if let Some(Some(i)) = self.script.get(self.bars) {
            out.push(*i);
        }
        self.bars += 1;
    }
    fn value_columns(&self) -> &[String] {
        &self.cols
    }
    fn bar_values(&self, _key: InstrumentKey, _tf: u8, _out: &mut [f64]) -> bool {
        false
    }
}

fn entry(lots: u32, stop: f64) -> OrderIntent {
    OrderIntent {
        qty_lots: lots,
        stop_loss: stop,
        ..intent(key(), Side::Buy)
    }
}

fn exit(lots: u32) -> OrderIntent {
    OrderIntent {
        qty_lots: lots,
        kind: IntentKind::Exit,
        intent_id: 2,
        ..intent(key(), Side::Sell)
    }
}

fn on() -> LiveFillExitWatchConfig {
    LiveFillExitWatchConfig {
        enabled: true,
        ..LiveFillExitWatchConfig::default()
    }
}

fn watched(
    engine: PlannedEngine,
    config: Option<LiveFillExitWatchConfig>,
) -> LiveFillChain<PlannedEngine> {
    let mut c =
        LiveFillChain::new(engine, setup(true), params(), (OPEN - 600) * NS).expect("chain");
    if let Some(config) = config {
        c.enable_exit_watch(config).expect("rules");
    }
    c
}

/// 100 until `OPEN + 80`, then 94 (past a stop at 95).
fn drops(s: i64) -> f32 {
    if s < OPEN + 80 { 100.0 } else { 94.0 }
}

fn exits(f: &Feed) -> Vec<PaperExecution> {
    executions(&f.out).into_iter().filter(|x| x.exit).collect()
}

fn kinds(f: &Feed) -> Vec<LiveOrderEventKind> {
    events(&f.out)
        .into_iter()
        .map(|e| e.0)
        .filter(|k| {
            !matches!(
                k,
                LiveOrderEventKind::Decision
                    | LiveOrderEventKind::Built
                    | LiveOrderEventKind::Reject
            )
        })
        .collect()
}

/// The stop price on the entry closes the position; without the watch (the
/// default) nothing does, and no row changes.
#[test]
fn test_enable_exit_watch_sells_when_the_entry_stop_is_touched_and_off_changes_nothing() {
    for enabled in [true, false] {
        let e = PlannedEngine {
            script: vec![Some(entry(10, 95.0))],
            ..PlannedEngine::default()
        };
        let mut c = watched(e, enabled.then(on));
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 100, 3), drops, 1_000);
        let x = exits(&f);
        if !enabled {
            assert!(x.is_empty() && c.exit_counters().is_none());
            assert!(events(&f.out).iter().all(|e| e.2.is_none()));
            continue;
        }
        assert_eq!(x.len(), 1);
        assert_eq!((x[0].qty, x[0].filled_qty), (10, 10));
        assert_eq!(x[0].side, Side::Sell);
        assert_eq!(kinds(&f), vec![LiveOrderEventKind::Stop]);
        let why = events(&f.out)
            .into_iter()
            .find(|e| e.0 == LiveOrderEventKind::Stop)
            .and_then(|e| e.2)
            .expect("reason");
        assert!(
            why.starts_with("stop;try=1;left=10;level=9500;ref="),
            "{why}"
        );
        // Priced on the seconds after the touch, never on the touch itself.
        assert_eq!(x[0].base.candle_start_ist_nanos, Some((OPEN + 80) * NS));
        let n = c.exit_counters().expect("on");
        assert_eq!((n.fired, n.sends, n.resends, n.owed_now), (1, 1, 0, 0));
    }
}

/// 25% of 4 shares a second is one share: 15 seconds fill 15 of 40, so the
/// stop is sent three times, each for exactly what is left.
#[test]
fn test_a_stop_that_fills_short_is_sent_again_until_closed_and_exit_counters_count_it() {
    let e = PlannedEngine {
        script: vec![Some(entry(40, 95.0))],
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(on()));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 80, 0), drops, 1_000);
    f.drive(&mut c, (OPEN + 80, OPEN + 150, 3), drops, 4);
    let x = exits(&f);
    assert_eq!(
        x.iter().map(|x| (x.qty, x.filled_qty)).collect::<Vec<_>>(),
        vec![(40, 15), (25, 15), (10, 10)]
    );
    assert_eq!(
        kinds(&f),
        vec![
            LiveOrderEventKind::Stop,
            LiveOrderEventKind::Modify,
            LiveOrderEventKind::Modify
        ]
    );
    assert_eq!(c.exit_counters().map(|n| n.resends), Some(2));
}

/// Regression: a first exit whose every second traded beyond its limit was
/// read as "too little volume", so the next one ran the full 60 s window
/// instead of 15 s. One share a second is ours, so the window length shows in
/// what each exit fills.
#[test]
fn test_regression_an_exit_the_price_ran_away_from_keeps_the_short_window() {
    let e = PlannedEngine {
        script: vec![Some(entry(40, 95.0))],
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(on()));
    let mut f = Feed::new();
    // The stop is touched at 94 (limit 84.60), then it all trades at 80.
    let price = |s: i64| match s - OPEN {
        ..80 => 100.0,
        80 => 94.0,
        _ => 80.0,
    };
    f.drive(&mut c, (OPEN, OPEN + 81, 0), price, 1_000);
    f.drive(&mut c, (OPEN + 81, OPEN + 170, 3), price, 4);
    let x = exits(&f);
    assert_eq!(
        x.iter().map(|x| (x.qty, x.filled_qty)).collect::<Vec<_>>(),
        vec![(40, 0), (40, 15), (25, 15), (10, 10)]
    );
}

/// The runtime booked none of the exit: the chain hears it and sends again.
#[test]
fn test_an_exit_the_runtime_gave_up_is_sent_again() {
    let e = PlannedEngine {
        script: vec![Some(entry(10, 95.0))],
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(on()));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 100, 0), drops, 1_000);
    assert_eq!(exits(&f).len(), 1);
    for x in executions(&f.out) {
        // The entry was booked; the exit was not.
        c.on_position_report(&PositionReport {
            signal_id: None,
            security_id: x.security_id,
            segment: x.segment.binary_code(),
            expected_shares: if x.exit { -10 } else { 10 },
            runtime_net_shares: 10,
            runtime_before_shares: None,
            booked_avg_paise: None,
        });
    }
    f.drive(&mut c, (OPEN + 100, OPEN + 110, 3), drops, 1_000);
    let x = exits(&f);
    assert_eq!(x.len(), 2);
    assert_eq!(x[1].qty, 10);
}

/// The stop's exit waits in the runtime (its order budget was full) when the
/// owner presses close: the runtime tells the chain what it holds, which
/// answers no order. The position stays watched, and when the runtime gives
/// the exit up it is sent again.
#[test]
fn test_regression_a_report_about_no_order_does_not_answer_the_waiting_exit() {
    let e = PlannedEngine {
        script: vec![Some(entry(10, 95.0))],
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(on()));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 100, 0), drops, 1_000);
    assert_eq!(exits(&f).len(), 1);
    let report = |signal_id: Option<i64>, expected_shares: i64| PositionReport {
        signal_id,
        security_id: key().security_id,
        segment: key().exchange_segment,
        expected_shares,
        runtime_net_shares: 10,
        runtime_before_shares: None,
        booked_avg_paise: None,
    };
    // The entry was booked; its exit waits; then the owner's close speaks.
    c.on_position_report(&report(Some(1), 10));
    c.on_position_report(&report(None, 0));
    f.drive(&mut c, (OPEN + 100, OPEN + 110, 0), drops, 1_000);
    assert_eq!(c.exit_counters().map(|n| n.watched_now), Some(1));
    assert_eq!(exits(&f).len(), 1, "nothing is sent twice while it waits");
    // The runtime gives the exit up: nothing booked, ten still held.
    c.on_position_report(&report(Some(2), -10));
    f.drive(&mut c, (OPEN + 110, OPEN + 125, 3), drops, 1_000);
    let x = exits(&f);
    assert_eq!(x.len(), 2, "{:?}", events(&f.out));
    assert_eq!(x[1].qty, 10);
}

/// A strategy's part exit is finished, never turned into a full one.
#[test]
fn test_a_strategy_part_exit_that_fills_short_is_finished_and_no_more() {
    let e = PlannedEngine {
        script: vec![Some(entry(40, 95.0)), Some(exit(20))],
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(on()));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 115, 0), |_| 100.0, 1_000);
    f.drive(&mut c, (OPEN + 115, OPEN + 200, 3), |_| 100.0, 4);
    let x = exits(&f);
    assert_eq!(
        x.iter().map(|x| (x.qty, x.filled_qty)).collect::<Vec<_>>(),
        vec![(20, 15), (5, 5)]
    );
}

/// A strategy exit raised on a tick is sent on the next final second; an
/// entry raised on a tick is refused as before.
#[test]
fn test_a_strategy_exit_raised_on_a_tick_is_sent() {
    let at = OPEN + 75;
    let e = PlannedEngine {
        script: vec![Some(entry(10, 95.0))],
        on_tick: Some((u32::try_from(at).expect("fits"), exit(10))),
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(on()));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 90, 3), |_| 100.0, 1_000);
    let x = exits(&f);
    assert_eq!(x.len(), 1);
    assert!(x[0].base.candle_start_ist_nanos >= Some(at * NS));
    let e = PlannedEngine {
        on_tick: Some((u32::try_from(at).expect("fits"), entry(1, 95.0))),
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(on()));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 90, 0), |_| 100.0, 1_000);
    assert!(
        events(&f.out)
            .iter()
            .any(|e| e.2.as_deref() == Some("tick_intent_unsupported"))
    );
}

/// An owed exit waits for data the chain trusts, silently, then goes.
#[test]
fn test_an_owed_exit_waits_out_an_untrusted_stretch_without_rows() {
    let e = PlannedEngine {
        script: vec![Some(entry(10, 95.0))],
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(on()));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 78, 0), drops, 1_000);
    c.taints
        .add(OPEN + 79, OPEN + 120, TaintReason::TickDropped);
    let before = events(&f.out).len();
    f.drive(&mut c, (OPEN + 78, OPEN + 120, 0), drops, 1_000);
    assert!(exits(&f).is_empty());
    assert_eq!(events(&f.out).len(), before, "no row per second waited");
    assert!(
        c.exit_counters()
            .is_some_and(|n| n.waited_untrusted_secs > 20 && n.stuck == 1)
    );
    f.drive(&mut c, (OPEN + 120, OPEN + 130, 3), drops, 1_000);
    assert_eq!(exits(&f).len(), 1);
}

/// Square-off, then what never closed is written down once, and no entry is
/// taken after it.
#[test]
fn test_square_off_and_a_position_that_never_closes_is_written_down() {
    let sod = |s: i64| u32::try_from(s - DAY).expect("fits");
    let config = LiveFillExitWatchConfig {
        square_off_secs_of_day_ist: sod(OPEN + 100),
        last_exit_secs_of_day_ist: sod(OPEN + 160),
        ..on()
    };
    let e = PlannedEngine {
        script: vec![Some(entry(10, 95.0)), Some(entry(1, 95.0))],
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(config));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 90, 0), |_| 100.0, 1_000);
    f.drive(&mut c, (OPEN + 90, OPEN + 200, 3), |_| 99.0, 0);
    assert!(exits(&f).iter().all(|x| x.filled_qty == 0));
    assert_eq!(kinds(&f)[0], LiveOrderEventKind::SquareOff);
    let left: Vec<_> = f
        .out
        .iter()
        .filter_map(|o| match o {
            ChainOutput::Event(e) if e.reason.as_deref() == Some(REASON_NOT_CLOSED) => Some(e),
            _ => None,
        })
        .collect();
    assert_eq!(left.len(), 2, "one Reject and one SquareOff row");
    assert_eq!(left[1].event, LiveOrderEventKind::SquareOff);
    assert_eq!(left[1].remainder_qty, Some(10));
    assert_eq!(left[1].model_price_paise, Some(9_900));
    assert_eq!(executions(&f.out).iter().filter(|x| !x.exit).count(), 1);
}

/// Scope lock 2026-12-25, row 15: on a session that ends at 09:36:40 the
/// configured 15:10 and 15:30 become 09:16:40 and 09:36:40. A trade opened
/// before then is squared off, and an entry after it is refused. On an
/// ordinary day (the control) it stays open and the entry goes out.
#[test]
fn test_regression_set_times_squares_off_before_a_special_days_own_end() {
    use crate::live_fill::special_day_gate::exit_times_with;
    let end = u32::try_from(OPEN + 1_300 - DAY).expect("fits");
    let second = OrderIntent {
        intent_id: 3,
        ..entry(1, 95.0)
    };
    for own in [Some((33_300, end)), None] {
        let e = PlannedEngine {
            script: vec![Some(entry(10, 95.0)), None, Some(second)],
            ..PlannedEngine::default()
        };
        let mut c = watched(e, Some(on()));
        c.exits.set_times(|config| exit_times_with(config, own));
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 260, 3), |_| 100.0, 1_000);
        let entries = executions(&f.out).iter().filter(|x| !x.exit).count();
        let late = events(&f.out)
            .iter()
            .any(|e| e.2.as_deref() == Some(REASON_AFTER_SQUARE_OFF));
        if own.is_some() {
            assert_eq!(kinds(&f), vec![LiveOrderEventKind::SquareOff]);
            assert_eq!(exits(&f).iter().map(|x| x.filled_qty).sum::<i64>(), 10);
            assert_eq!((entries, late), (1, true));
        } else {
            assert!(exits(&f).is_empty());
            assert_eq!((entries, late), (2, false));
        }
    }
}

#[test]
fn test_an_entry_with_no_stop_is_refused_and_a_recipe_rule_it_cannot_read_stops_the_chain() {
    let e = PlannedEngine {
        script: vec![Some(entry(10, 0.0))],
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(on()));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 70, 0), |_| 100.0, 1_000);
    assert!(executions(&f.out).is_empty());
    assert!(
        events(&f.out)
            .iter()
            .any(|e| e.2.as_deref() == Some(REASON_NO_STOP))
    );
    let mut s = setup(true);
    s.recipe.settings = serde_json::json!({"live_exits": [{"rule": "trailing"}]});
    let mut c = LiveFillChain::new(PlannedEngine::default(), s, params(), (OPEN - 600) * NS)
        .expect("chain");
    let err = c.enable_exit_watch(on()).expect_err("unknown rule");
    assert!(matches!(&err, ChainError::ExitRules(_)));
    assert!(err.to_string().contains("exit rules"));
}

/// The recipe's own time rule closes the position with no price touched.
#[test]
fn test_a_recipe_time_exit_closes_the_position() {
    let mut s = setup(true);
    s.recipe.settings =
        serde_json::json!({"live_exits": [{"rule": "time_exit", "after_secs": 30}]});
    let e = PlannedEngine {
        script: vec![Some(entry(10, 95.0))],
        ..PlannedEngine::default()
    };
    let mut c = LiveFillChain::new(e, s, params(), (OPEN - 600) * NS).expect("chain");
    c.enable_exit_watch(on()).expect("rules");
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 100, 3), |_| 100.0, 1_000);
    let x = exits(&f);
    assert_eq!(x.len(), 1);
    assert_eq!(kinds(&f), vec![LiveOrderEventKind::Exit]);
    // Entry seconds start at OPEN + 60: due at OPEN + 90, so it is decided on
    // second OPEN + 89.
    assert_eq!(x[0].base.candle_start_ist_nanos, Some((OPEN + 89) * NS));
}

/// The strategy asks to leave while the watched stop is still filling: both
/// go out, the runtime clamps the second, and the chain never turns round to
/// close a position nobody holds.
#[test]
fn test_a_strategy_exit_overlapping_the_stop_never_starts_an_exit_the_other_way() {
    let e = PlannedEngine {
        script: vec![Some(entry(40, 95.0)), Some(exit(40))],
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(on()));
    let mut f = Feed::new();
    // The stop is touched at OPEN + 112 with one share a second to fill, so
    // it is still held when the 09:16 candle's exit is decided.
    let price = |s: i64| if s < OPEN + 112 { 100.0 } else { 94.0 };
    f.drive(&mut c, (OPEN, OPEN + 112, 0), price, 1_000);
    f.drive(&mut c, (OPEN + 112, OPEN + 122, 0), price, 4);
    f.drive(&mut c, (OPEN + 122, OPEN + 170, 3), price, 1_000);
    let x = exits(&f);
    assert!(x.len() >= 2, "{}", x.len());
    assert!(x.iter().all(|x| x.side == Side::Sell));
    // The runtime's answers: the entry, then exits clamped to what is left.
    let mut held = 0i64;
    for x in executions(&f.out) {
        let signed = if x.side == Side::Buy {
            x.filled_qty
        } else {
            -x.filled_qty
        };
        held = (held + signed).max(0);
        c.on_position_report(&PositionReport {
            signal_id: None,
            security_id: x.security_id,
            segment: x.segment.binary_code(),
            expected_shares: signed,
            runtime_net_shares: held,
            runtime_before_shares: None,
            booked_avg_paise: None,
        });
    }
    let before = f.out.len();
    f.drive(&mut c, (OPEN + 170, OPEN + 175, 3), price, 1_000);
    assert_eq!(held, 0);
    assert_eq!(exits(&f).len(), x.len());
    assert!(events(&f.out[before..]).is_empty());
    assert_eq!(c.exit_counters().map(|n| n.watched_now), Some(0));
}

/// With the market halt guard on as well, a stop that fills short is asked
/// again by the watch alone: the halt keeps no second copy of it.
#[test]
fn test_regression_the_halt_keeps_no_copy_of_an_exit_the_watch_repeats() {
    use tickvault_common::market_halt::{HaltDay, HaltState, HaltWindow};
    let e = PlannedEngine {
        script: vec![Some(entry(40, 95.0))],
        ..PlannedEngine::default()
    };
    let mut c = watched(e, Some(on()));
    let make_day = |state, windows| HaltDay {
        state,
        windows,
        ..HaltDay::new(DAY / 86_400)
    };
    let drive_beating = |f: &mut Feed,
                         c: &mut LiveFillChain<PlannedEngine>,
                         day: &HaltDay,
                         (from, to, tail): (i64, i64, i64),
                         vol: u32| {
        let mut s = from;
        let mut now = from * NS;
        let end = (to + tail) * NS;
        while now <= end {
            c.halt_switch().publish(day, now / NS);
            while s < to && s * NS + 300_000_000 <= now {
                f.cum += vol;
                let mut t = tap(s, s * NS + 300_000_000, drops(s), f.cum, f.drop_seq);
                t.volume_delta = vol;
                t.first_bucket_volume_delta = vol;
                c.on_tap(&t);
                s += 1;
            }
            pass(c, now);
            c.drain_outputs(|o| f.out.push(o));
            now += 100_000_000;
        }
    };
    c.halt_switch().set_effects(true, false);
    let open_day = make_day(HaltState::Open, Vec::new());
    c.halt_switch().publish(&open_day, OPEN);
    let mut f = Feed::new();
    drive_beating(&mut f, &mut c, &open_day, (OPEN, OPEN + 80, 0), 1_000);
    // Open-ended, so whatever the halt keeps stays in its list.
    let halted_day = make_day(
        HaltState::Halted,
        vec![HaltWindow {
            from: OPEN + 80,
            to: None,
        }],
    );
    drive_beating(&mut f, &mut c, &halted_day, (OPEN + 80, OPEN + 104, 0), 4);
    let x = exits(&f);
    assert!(
        x.first().is_some_and(|x| x.filled_qty < x.qty),
        "the first exit filled short: {:?}",
        events(&f.out)
    );
    assert_eq!(c.owed_exits(), 0);
}
