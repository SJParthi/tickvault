//! The session bells in the paper chain. The engine is a TEST DOUBLE that logs
//! what it is told and trades on a fixed script; tickvault has no strategy.

use std::collections::HashMap;

use proptest::prelude::*;
use tickvault_trading::brutex_host::Refusal;
use tickvault_trading::brutex_host::engine::{BarInput, IntentSink, TickInput};
use tickvault_trading::brutex_host::recipe::{ParamSnapshot, Recipe};

use super::super::{ContractSpec, PaperCmd, PaperExecution, PositionReport};
use super::*;
use crate::dhan_feed_stack::live_fill_tap::TapTick;

/// IST midnight of a trading day.
const DAY: i64 = 1_779_321_600;
const NS: i64 = NANOS_PER_SEC;
const OPEN: i64 = DAY + 33_300;

fn at(h: i64, m: i64, s: i64) -> i64 {
    DAY + h * 3_600 + m * 60 + s
}

fn key(id: u64) -> InstrumentKey {
    InstrumentKey {
        security_id: id,
        exchange_segment: 2,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Heard {
    /// `(timeframe, start, instrument)`.
    Bar(u8, i64, u64),
    End(CandleEnd),
    Clock(i64),
}

/// Logs everything; buys `buy.1` at the first-timeframe candle end `buy.0`,
/// and sells it from the clock at `sell_at`. TEST DOUBLE.
#[derive(Debug, Default)]
struct Log {
    heard: Vec<Heard>,
    buy: Option<(i64, u64)>,
    sell_at: Option<(i64, u64)>,
    /// Ask the clock for an ENTRY (always refused).
    clock_entry_at: Option<(i64, u64)>,
    cols: Vec<String>,
}

fn intent(id: u64, kind: IntentKind, side: Side) -> OrderIntent {
    OrderIntent {
        key: key(id),
        timeframe: 0,
        kind,
        side,
        qty_lots: 10,
        entry_price: 0.0,
        stop_loss: 0.0,
        target: 0.0,
        intent_id: 1,
        at_ist_secs: 0,
    }
}

impl StrategyEngine for Log {
    fn configure(
        &mut self,
        _r: &Recipe,
        _p: Option<&ParamSnapshot>,
        _u: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        Ok(())
    }
    fn on_tick(&mut self, _t: &TickInput, _out: &mut IntentSink) {}
    fn on_bar(&mut self, b: &BarInput, _out: &mut IntentSink) {
        self.heard
            .push(Heard::Bar(b.timeframe, b.open_ist_secs, b.key.security_id));
    }
    fn on_candle_end(&mut self, e: &CandleEnd, out: &mut IntentSink) {
        self.heard.push(Heard::End(*e));
        if let Some((end, id)) = self.buy
            && e.timeframe == 0
            && e.end_ist_secs == end
        {
            out.push(intent(id, IntentKind::Entry, Side::Buy));
        }
    }
    fn on_clock(&mut self, t: i64, out: &mut IntentSink) {
        self.heard.push(Heard::Clock(t));
        if let Some((s, id)) = self.sell_at
            && s == t
        {
            out.push(intent(id, IntentKind::Exit, Side::Sell));
        }
        if let Some((s, id)) = self.clock_entry_at
            && s == t
        {
            out.push(intent(id, IntentKind::Entry, Side::Buy));
        }
    }
    fn value_columns(&self) -> &[String] {
        &self.cols
    }
    fn bar_values(&self, _k: InstrumentKey, _tf: u8, _out: &mut [f64]) -> bool {
        false
    }
}

fn setup(labels: &[&str], sizes: &[u32], keys: u64, session: &str) -> ChainSetup {
    let timeframes = serde_json::to_string(labels).expect("labels");
    let recipe = serde_json::from_str(&format!(
        r#"{{"schema":"tickvault-strategy-recipe/1","name":"toy","version":1,
            "status":"approved","approved_by":"test","approved_at_ist":"2026-05-21T08:00:00+05:30",
            "brutex_commit":"0000000000000000000000000000000000000000",
            "timeframes":{timeframes},"settings":{{}},"backtest":{{}}{session}}}"#
    ))
    .expect("recipe");
    ChainSetup {
        recipe,
        snapshot: None,
        engine_frames_secs: sizes.to_vec(),
        universe: (1..=keys).map(key).collect(),
        contracts: (1..=keys)
            .map(|id| {
                (
                    key(id),
                    ContractSpec {
                        tick_paise: 5,
                        lot_size: 1,
                        symbol: format!("C{id}"),
                    },
                )
            })
            .collect::<HashMap<_, _>>(),
        trading_day: DAY / SECS_PER_DAY,
    }
}

fn session(last: &str, floor: u32) -> String {
    format!(
        r#","session":{{"open":"09:15:00","close":"15:30:00","last_own_order":"15:08:00",
           "square_off":"15:10:00","last_candle":"{last}","min_coverage_bps":{floor}}}"#
    )
}

fn params() -> ChainParams {
    ChainParams {
        wait_ms: 1_000,
        open_wait_ms: 1_000,
        band_bps: 1_000,
        participation_bps: 2_500,
        max_fill_seconds: 60,
        option_updates: None,
    }
}

fn chain(engine: Log, s: ChainSetup, start: i64) -> LiveFillChain<Log> {
    LiveFillChain::new(engine, s, params(), start * NS).expect("chain")
}

fn pass(c: &mut LiveFillChain<Log>, now_ns: i64) {
    c.on_pass(now_ns, now_ns - DAY * NS).expect("pass");
}

/// One print of `id` in second `s`, received 300 ms after it began.
fn print(c: &mut LiveFillChain<Log>, id: u64, s: i64, cum: &mut u32) {
    *cum += 1_000;
    c.on_tap(&TapTick {
        security_id: id,
        receipt_ist_ns: s * NS + 300_000_000,
        ltp: 100.0,
        exchange_secs: u32::try_from(s).expect("fits"),
        cum_volume: *cum,
        best_bid: 99.95,
        best_ask: 100.05,
        best_bid_qty: 100,
        best_ask_qty: 100,
        drop_seq: 0,
        segment: 2,
        new_trade: true,
        older_trade: false,
        volume_delta: 1_000,
        first_bucket_volume_delta: 1_000,
        cumulative_restarted: false,
        stale_packet: false,
        fold_seed: false,
        fold_gap_reseed: false,
        fold_untrusted_delta: false,
    });
}

/// Seconds `[from, to)`: the instruments `who(s)` names print, then four
/// passes a second. Returns every output.
fn drive(
    c: &mut LiveFillChain<Log>,
    from: i64,
    to: i64,
    who: impl Fn(i64) -> Vec<u64>,
) -> Vec<ChainOutput> {
    let mut out = Vec::new();
    // Past every volume an earlier call could have reached.
    let base = u32::try_from((from - OPEN) * 1_000).expect("fits");
    let mut cum: HashMap<u64, u32> = HashMap::new();
    for s in from..to {
        for id in who(s) {
            print(c, id, s, cum.entry(id).or_insert(base));
        }
        for q in [400_000_000, 600_000_000, 800_000_000, 999_000_000] {
            pass(c, s * NS + q);
            c.drain_outputs(|o| out.push(o));
        }
    }
    out
}

fn ends(c: &LiveFillChain<Log>) -> Vec<CandleEnd> {
    c.engine()
        .heard
        .iter()
        .filter_map(|h| match h {
            Heard::End(e) => Some(*e),
            _ => None,
        })
        .collect()
}

fn rows(out: &[ChainOutput]) -> Vec<LiveOrderEvent> {
    out.iter()
        .filter_map(|o| match o {
            ChainOutput::Event(e) => Some((**e).clone()),
            ChainOutput::Cmd(_) => None,
        })
        .collect()
}

fn executions(out: &[ChainOutput]) -> Vec<PaperExecution> {
    out.iter()
        .filter_map(|o| match o {
            ChainOutput::Cmd(PaperCmd::Execute(x)) => Some((**x).clone()),
            _ => None,
        })
        .collect()
}

fn reasons(out: &[ChainOutput], kind: LiveOrderEventKind) -> Vec<String> {
    rows(out)
        .into_iter()
        .filter(|r| r.event == kind)
        .filter_map(|r| r.reason)
        .collect()
}

/// Every candle end is heard once, in order, after exactly the candles of its
/// own time and size, and no candle of it comes later.
fn check_order(heard: &[Heard], sizes: &[u32]) {
    let mut handed: HashMap<(u8, i64), u32> = HashMap::new();
    let mut last = (i64::MIN, 0u8);
    for h in heard {
        match *h {
            Heard::Bar(tf, start, _) => {
                let (_, end) = span()
                    .candle_at(start, sizes[usize::from(tf)])
                    .expect("in session");
                assert!((end, tf) > last, "a candle after its own end: {h:?}");
                *handed.entry((tf, start)).or_insert(0) += 1;
            }
            Heard::End(e) => {
                assert!((e.end_ist_secs, e.timeframe) > last, "ends in order");
                last = (e.end_ist_secs, e.timeframe);
                let n = handed.remove(&(e.timeframe, e.start_ist_secs));
                assert_eq!(e.coverage.candles, n.unwrap_or(0), "{e:?}");
            }
            Heard::Clock(_) => {}
        }
    }
    assert!(handed.is_empty(), "candles never finished: {handed:?}");
}

fn span() -> tickvault_trading::brutex_host::session_grid::SessionSpan {
    tickvault_trading::brutex_host::session_grid::SessionSpan::new(33_300, 55_800).expect("span")
}

/// Three contracts: one trades every second, one only in the first minute, one
/// is never heard. Every minute still ends, the 5 minute end comes with the
/// fifth 1 minute end, and the quiet and the unheard contract are counted.
#[test]
fn test_ring_candle_ends_after_everyone_is_in_and_when_nobody_traded() {
    let s = setup(&["1m", "5m"], &[60, 300], 3, &session("keep_short", 6_000));
    let mut c = chain(Log::default(), s, OPEN - 600);
    drive(&mut c, OPEN, OPEN + 303, |s| {
        if s < OPEN + 60 { vec![1, 2] } else { vec![1] }
    });
    check_order(&c.engine().heard, &[60, 300]);
    let got = ends(&c);
    let times: Vec<(u8, i64, u32)> = got
        .iter()
        .map(|e| (e.timeframe, e.end_ist_secs - OPEN, e.coverage.candles))
        .collect();
    assert_eq!(
        times,
        vec![
            (0, 60, 2),
            (0, 120, 1),
            (0, 180, 1),
            (0, 240, 1),
            (0, 300, 1),
            (1, 300, 2)
        ]
    );
    for e in &got {
        assert_eq!((e.coverage.expected, e.coverage.unheard), (3, 1));
        assert_eq!(e.coverage.trusted_bps(), 6_666);
        assert!(!e.coverage.gap && e.usable, "{e:?}");
    }
}

/// 60 minute candles are 09:15-10:15 and so on; the 15:15 one is short and is
/// handed over or dropped as the recipe says. The seconds stay whole-day.
#[test]
fn test_sixty_minute_candles_start_at_0915() {
    for (rule, count) in [("keep_short", 7), ("drop", 6)] {
        let s = setup(&["60m"], &[3_600], 1, &session(rule, 1));
        let mut c = chain(Log::default(), s, OPEN - 600);
        let mut cum = 0;
        for t in OPEN..OPEN + 22_503 {
            print(&mut c, 1, t, &mut cum);
            pass(&mut c, t * NS + 500_000_000);
            c.drain_outputs(drop);
        }
        let starts: Vec<i64> = c
            .engine()
            .heard
            .iter()
            .filter_map(|h| match h {
                Heard::Bar(0, start, 1) => Some(start - OPEN),
                _ => None,
            })
            .collect();
        let want: Vec<i64> = (0..count).map(|k| k * 3_600).collect();
        assert_eq!(starts, want, "{rule}");
        assert_eq!(ends(&c).len(), want.len(), "{rule}");
        check_order(&c.engine().heard, &[3_600]);
    }
}

/// A recipe with no `session` block hears no bell and keeps the old grid.
#[test]
fn test_no_session_block_changes_nothing() {
    let mut c = chain(Log::default(), setup(&["1m"], &[60], 1, ""), OPEN - 600);
    drive(&mut c, OPEN, OPEN + 130, |_| vec![1]);
    assert_eq!(
        c.engine().heard,
        vec![Heard::Bar(0, OPEN, 1), Heard::Bar(0, OPEN + 60, 1)]
    );
    assert_eq!(c.counters().candle_ends, 0);
}

/// Two candle times released by one late pass still ring one at a time.
#[test]
fn test_ring_candle_ends_one_time_at_a_time_after_a_stalled_pass() {
    let s = setup(&["2s"], &[2], 2, &session("keep_short", 1));
    let mut c = chain(Log::default(), s, OPEN - 600);
    let mut cum = [0u32; 2];
    for t in OPEN..OPEN + 5 {
        print(&mut c, 1, t, &mut cum[0]);
        print(&mut c, 2, t, &mut cum[1]);
    }
    pass(&mut c, (OPEN + 5) * NS);
    check_order(&c.engine().heard, &[2]);
    assert_eq!(ends(&c).len(), 2);
}

/// An entry ranked at a candle end: placed with the coverage on its row when
/// the list can be trusted, refused when too much of it is missing. Three bad
/// candle ends in a row are counted once.
#[test]
fn test_entry_at_a_candle_end_needs_the_recipes_coverage() {
    let run = |floor: u32| {
        let engine = Log {
            buy: Some((OPEN + 120, 1)),
            ..Log::default()
        };
        let s = setup(&["1m"], &[60], 3, &session("keep_short", floor));
        let mut c = chain(engine, s, OPEN - 600);
        let out = drive(&mut c, OPEN, OPEN + 260, |_| vec![1, 2]);
        (c.counters(), out)
    };
    let (n, out) = run(6_000);
    assert_eq!(executions(&out).len(), 1);
    assert_eq!(n.candle_ends_unusable, 0);
    let d = reasons(&out, LiveOrderEventKind::Decision);
    assert_eq!(
        d,
        vec![
            "trigger=candle_end;expected=3;candles=2;unheard=1;heard_late=0;volume_unknown=0;\
             late_ticks=0;gap=false"
                .to_owned()
        ]
    );
    let (n, out) = run(9_000);
    assert!(executions(&out).is_empty());
    assert_eq!(
        reasons(&out, LiveOrderEventKind::Reject),
        vec![REASON_CANDLE_END_INCOMPLETE.to_owned()]
    );
    assert_eq!((n.candle_ends_unusable, n.candle_end_unusable_runs), (4, 1));
}

/// An entry on a contract with no candle at that end has nothing to stand on.
#[test]
fn test_entry_at_a_candle_end_without_a_candle_is_refused() {
    let engine = Log {
        buy: Some((OPEN + 120, 2)),
        ..Log::default()
    };
    let s = setup(&["1m"], &[60], 2, &session("keep_short", 1));
    let mut c = chain(engine, s, OPEN - 600);
    let out = drive(&mut c, OPEN, OPEN + 130, |s| {
        if s < OPEN + 60 { vec![1, 2] } else { vec![1] }
    });
    assert_eq!(
        reasons(&out, LiveOrderEventKind::Reject),
        vec![REASON_NO_CANDLE.to_owned()]
    );
}

/// The last own order time: a 15:07 candle end may still open, 15:08 may not.
#[test]
fn test_no_entry_from_the_last_own_order_time() {
    for (end, placed) in [(at(15, 7, 0), true), (at(15, 8, 0), false)] {
        let engine = Log {
            buy: Some((end, 1)),
            ..Log::default()
        };
        let s = setup(&["1m"], &[60], 1, &session("keep_short", 1));
        let mut c = chain(engine, s, OPEN - 600);
        let out = drive(&mut c, at(15, 5, 0), at(15, 8, 10), |_| vec![1]);
        assert_eq!(!executions(&out).is_empty(), placed);
        let late = reasons(&out, LiveOrderEventKind::Reject)
            .contains(&REASON_AFTER_LAST_OWN_ORDER.to_owned());
        assert_eq!(late, !placed);
    }
}

/// The clock rings once a second with nobody trading in it, an exit from it is
/// filled on the seconds after it, and an entry from it is refused.
#[test]
fn test_ring_clock_every_second_and_exits_without_a_candle() {
    let engine = Log {
        buy: Some((OPEN + 120, 1)),
        sell_at: Some((OPEN + 150, 1)),
        clock_entry_at: Some((OPEN + 100, 1)),
        ..Log::default()
    };
    let s = setup(&["1m"], &[60], 2, &session("keep_short", 1));
    let mut c = chain(engine, s, OPEN - 600);
    // Contract 1 goes quiet over the exit second and trades again later.
    let out = drive(&mut c, OPEN, OPEN + 200, |s| {
        if (OPEN + 145..OPEN + 170).contains(&s) {
            vec![2]
        } else {
            vec![1, 2]
        }
    });
    let clocks: Vec<i64> = c
        .engine()
        .heard
        .iter()
        .filter_map(|h| match h {
            Heard::Clock(t) => Some(t - OPEN),
            _ => None,
        })
        .collect();
    assert_eq!(clocks, (1..=198).collect::<Vec<i64>>());
    let x = executions(&out);
    assert_eq!(x.len(), 2, "{x:?}");
    assert!(x[1].exit && x[1].side == Side::Sell && x[1].filled_qty == 10);
    assert!(reasons(&out, LiveOrderEventKind::Reject).contains(&REASON_CLOCK_ENTRY.to_owned()));
    assert!(reasons(&out, LiveOrderEventKind::Decision).contains(&"trigger=clock".to_owned()));
}

/// 15:10:00 closes what is open, once, with a `square_off` row naming the
/// planned second, and nothing before it.
#[test]
fn test_square_off_closes_the_position_at_1510() {
    let engine = Log {
        buy: Some((at(15, 7, 0), 1)),
        ..Log::default()
    };
    let s = setup(&["1m"], &[60], 2, &session("keep_short", 1));
    let mut c = chain(engine, s, OPEN - 600);
    let before = drive(&mut c, at(15, 5, 0), at(15, 10, 0), |_| vec![1, 2]);
    assert_eq!(executions(&before).len(), 1, "the entry only");
    assert_eq!(c.counters().square_off_orders, 0);
    let after = drive(&mut c, at(15, 10, 0), at(15, 11, 30), |_| vec![1, 2]);
    let x = executions(&after);
    assert_eq!(x.len(), 1, "{x:?}");
    assert!(x[0].exit && x[0].side == Side::Sell && x[0].filled_qty == 10);
    let sq: Vec<LiveOrderEvent> = rows(&after)
        .into_iter()
        .filter(|r| r.event == LiveOrderEventKind::SquareOff)
        .collect();
    assert_eq!(sq.len(), 1);
    assert_eq!(sq[0].candle_end_ist_nanos, Some(at(15, 10, 0) * NS));
    assert!(sq[0].ts_ist_nanos >= at(15, 10, 1) * NS);
    assert_eq!(sq[0].signal_id, x[0].base.signal_id, "one signal");
    assert_eq!(
        sq[0].reason.as_deref(),
        Some("planned=15:10:00;at=15:10:00")
    );
}

/// The option stops trading at 15:09:30: no made-up fill, the position stays
/// counted and is tried again; the order runtime's backstop finishes it.
#[test]
fn test_square_off_of_a_contract_that_stopped_trading_is_tried_again() {
    let engine = Log {
        buy: Some((at(15, 7, 0), 1)),
        ..Log::default()
    };
    let s = setup(&["1m"], &[60], 2, &session("keep_short", 1));
    let mut c = chain(engine, s, OPEN - 600);
    let out = drive(&mut c, at(15, 5, 0), at(15, 12, 0), |s| {
        if s < at(15, 9, 30) {
            vec![1, 2]
        } else {
            vec![2]
        }
    });
    assert!(c.counters().square_off_orders >= 2);
    assert!(
        executions(&out)
            .iter()
            .filter(|x| x.exit)
            .all(|x| x.filled_qty == 0),
        "nothing traded, so nothing filled"
    );
    assert_eq!(c.net_shares[0], 10);
}

/// A restart at 15:09: the runtime's report of the position it kept is enough
/// for the chain to close it at 15:10, although every candle is partial.
#[test]
fn test_square_off_after_a_restart_with_a_position_kept_by_the_runtime() {
    let s = setup(&["1m", "60m"], &[60, 3_600], 2, &session("keep_short", 1));
    let mut c = chain(Log::default(), s, at(15, 9, 0));
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 1,
        segment: 2,
        expected_shares: 0,
        runtime_net_shares: -30,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    let out = drive(&mut c, at(15, 9, 0), at(15, 11, 0), |_| vec![1, 2]);
    let x = executions(&out);
    assert_eq!(x.len(), 1, "{x:?}");
    assert!(x[0].exit && x[0].side == Side::Buy && x[0].filled_qty == 30);
    assert!(
        out.iter()
            .any(|o| matches!(o, ChainOutput::Cmd(PaperCmd::Mark { security_id: 1, .. }))),
        "a kept position is marked again"
    );
}

/// The mid-session start does not hold back a closing order, but a gap in the
/// feed over its fill seconds still does: the start's mark must not hide it.
#[test]
fn test_square_off_after_a_restart_still_sees_a_feed_gap() {
    let s = setup(&["60m"], &[3_600], 1, &session("keep_short", 1));
    let mut c = chain(Log::default(), s, at(15, 9, 0));
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 1,
        segment: 2,
        expected_shares: 0,
        runtime_net_shares: 10,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    // Nothing at all is heard from 15:09:55 on.
    let out = drive(&mut c, at(15, 9, 0), at(15, 10, 5), |s| {
        if s < at(15, 9, 55) { vec![1] } else { vec![] }
    });
    assert!(c.counters().square_off_orders >= 1);
    assert!(executions(&out).is_empty());
    assert!(reasons(&out, LiveOrderEventKind::Reject).contains(&"feed_gap".to_owned()));
    assert_eq!(c.net_shares[0], 10, "still counted, tried again");
}

/// Without bells a report of a kept position starts its 1 s marks and nothing
/// else: no order and no order row.
#[test]
fn test_no_bells_marks_a_kept_position_and_orders_nothing() {
    let mut c = chain(Log::default(), setup(&["1m"], &[60], 1, ""), OPEN - 600);
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 1,
        segment: 2,
        expected_shares: 0,
        runtime_net_shares: 10,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    let out = drive(&mut c, OPEN, OPEN + 10, |_| vec![1]);
    assert!(!out.is_empty(), "the held contract is priced");
    assert!(
        out.iter()
            .all(|o| matches!(o, ChainOutput::Cmd(PaperCmd::Mark { security_id: 1, .. }))),
        "{out:?}"
    );
}

/// The second's clock never repeats, survives a small step back and starts
/// again after a large one.
#[test]
fn test_take_clock_repeats_nothing_and_recovers_from_a_step_back() {
    let s = setup(&["1m"], &[60], 1, &session("keep_short", 1));
    let mut b = SessionBells::from_setup(&s, 1_000, (OPEN - 600) * NS)
        .expect("ok")
        .expect("bells");
    let t = at(15, 9, 0);
    assert_eq!(b.take_clock((t + 1) * NS), Some(t));
    assert_eq!(b.take_clock((t + 1) * NS + 1), None);
    assert_eq!(b.take_clock((t - 1) * NS), None, "two seconds back");
    assert_eq!(b.take_clock((t - 60) * NS), Some(t - 61), "stepped back");
    assert_eq!(b.take_clock((at(15, 30, 0) + 1) * NS), Some(at(15, 30, 0)));
    assert_eq!(b.take_clock((at(15, 30, 1) + 1) * NS), None, "closed");
    assert!(b.square_off_reached(at(15, 10, 0) * NS));
    assert!(!b.square_off_reached(at(15, 9, 59) * NS));
    assert!(b.past_last_own_order(at(15, 8, 0)));
}

#[test]
fn test_from_setup_refuses_sizes_that_are_not_the_recipes() {
    let make = |labels: &[&str], sizes: &[u32], block: &str| {
        SessionBells::from_setup(&setup(labels, sizes, 1, block), 1_000, OPEN * NS)
            .map(|b| b.is_some())
    };
    let block = session("keep_short", 9_000);
    assert_eq!(make(&["1m", "5m"], &[60, 300], &block), Ok(true));
    assert_eq!(make(&["1m"], &[60], ""), Ok(false));
    assert!(make(&["5m"], &[60], &block).is_err(), "not the label");
    assert!(make(&["1m", "60s"], &[60, 60], &block).is_err(), "repeats");
    assert!(make(&["7h"], &[25_200], &block).is_err(), "too long");
    // The 1 s candles always leave first, so the recipe must list them first.
    assert_eq!(make(&["1s", "1m"], &[1, 60], &block), Ok(true));
    assert!(make(&["1m", "1s"], &[60, 1], &block).is_err());
    assert!(make(&["1m"], &[60], &session("keep_short", 0)).is_err());
}

/// Late prints are kept per candle time, newest times first.
#[test]
fn test_note_late_take_late_and_hand_over() {
    let s = setup(&["60m"], &[3_600], 1, &session("drop", 1));
    let mut b = SessionBells::from_setup(&s, 1_000, OPEN * NS)
        .expect("ok")
        .expect("bells");
    for start in [10, 20, 10, 30, 40, 50, 5] {
        b.note_late(0, start);
    }
    assert_eq!(b.take_late(0, 50), 1);
    assert_eq!(b.take_late(0, 50), 0, "taken once");
    assert_eq!(b.take_late(0, 5), 0, "older than every one kept");
    assert_eq!(b.take_late(9, 5), 0, "no such size");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    /// Any mix of quiet contracts, quiet seconds and uneven passes: every
    /// candle end rings once, in order, with exactly its own candles before it.
    #[test]
    fn proptest_ring_candle_ends_never_before_a_candle_of_its_time(
        secs in proptest::collection::vec((0u8..16, 0u8..4), 130..260),
    ) {
        let sizes = [120u32, 60, 5];
        let s = setup(&["2m", "1m", "5s"], &sizes, 4, &session("keep_short", 1));
        let mut c = chain(Log::default(), s, OPEN - 600);
        let mut cum = [0u32; 4];
        let mut t = OPEN;
        for (who, passes) in &secs {
            for id in 0..4u64 {
                if who & (1 << id) != 0 {
                    print(&mut c, id + 1, t, &mut cum[id as usize]);
                }
            }
            // 0 to 3 passes in the second: a skipped one stalls the thread.
            for q in 0..*passes {
                pass(&mut c, t * NS + 400_000_000 + i64::from(q) * 200_000_000);
                c.drain_outputs(drop);
            }
            t += 1;
        }
        pass(&mut c, (t + 121) * NS);
        check_order(&c.engine().heard, &sizes);
        let last = t + 120 - OPEN;
        let want: i64 = sizes.iter().map(|s| last / i64::from(*s)).sum();
        prop_assert_eq!(ends(&c).len() as i64, want);
    }
}

/// A contract that is here only because it is held is not in the strategy's
/// list: whether it trades or not, the candle end counts the list alone.
#[test]
fn test_regression_a_held_only_contract_is_not_in_the_candle_end_count() {
    for trades in [vec![1, 2], vec![1, 2, 9]] {
        let mut s = setup(&["1m"], &[60], 2, &session("keep_short", 9_000));
        if let Some(spec) = s.contracts.get(&key(1)).cloned() {
            s.contracts.insert(key(9), spec);
        }
        let engine = Log {
            buy: Some((OPEN + 120, 1)),
            ..Log::default()
        };
        let mut c = LiveFillChain::new_holding(engine, s, &[key(9)], params(), (OPEN - 600) * NS)
            .expect("chain");
        let out = drive(&mut c, OPEN, OPEN + 260, |_| trades.clone());
        let ends = ends(&c);
        assert!(!ends.is_empty());
        for e in &ends {
            assert_eq!((e.coverage.expected, e.coverage.candles), (2, 2), "{e:?}");
            assert_eq!(e.coverage.unheard, 0, "{e:?}");
        }
        assert_eq!(executions(&out).len(), 1, "the entry is not held back");
    }
}

#[test]
fn test_wave42_special_session_bells_uses_plan_open_sod_for_book_clock_and_start_taint() {
    use super::super::TaintReason;
    use tickvault_trading::brutex_host::session_grid::SessionSpan;

    let s = setup(&["60m"], &[3_600], 1, &session("keep_short", 1));
    let mut p = params();
    p.wait_ms = 1_000;
    p.open_wait_ms = 2_500;

    // Part A: A `SessionBells` plan on a non-09:15 special session (14:05:00..15:40:00,
    // `open_sod = 50_700`, `close_sod = 56_400`, 60m candles cut from 14:05 -> [14:05..15:05),
    // [15:05..15:40)).
    let mut c = LiveFillChain::new(Log::default(), s, p, at(14, 20, 0) * NS).expect("chain");
    {
        let b = c.bells.as_mut().expect("bells");
        b.plan.span = SessionSpan::new(50_700, 56_400).expect("valid special span");
        b.plan.last_own_order_sod = 55_500;
        b.plan.square_off_sod = 55_800;
    }
    let clock = book_clock(c.bells.as_ref(), &c.frames_secs, &p);

    // 1. BookClock opening wait must key off `b.plan.span.open_sod()` (14:05:00), NOT 09:15:00.
    assert_eq!(
        clock.release_wait_ns(at(14, 5, 0)),
        2_500_000_000,
        "special-session opening bar at 14:05:00 must get open_wait_ms"
    );
    assert_eq!(
        clock.release_wait_ns(at(9, 15, 0)),
        1_000_000_000,
        "09:15:00 is not the opening bar of a 14:05 special session"
    );
    assert_eq!(
        clock.release_wait_ns(at(15, 5, 0)),
        1_000_000_000,
        "second candle at 15:05:00 must get regular wait_ms"
    );
    assert_eq!(
        clock.release_ns(at(14, 5, 0), at(15, 5, 0)),
        at(15, 5, 0) * NS + 2_500_000_000
    );

    // 2. `taint_chain_start` must align the partial-candle end to `b.plan.span.open_sod()`
    //    (14:05:00 -> partial 60m ends at 15:05:00), NOT `session_open_sod` (09:15:00 -> 15:15:00).
    c.taints.clear();
    c.taint_chain_start(at(14, 20, 0) * NS);
    assert_eq!(
        c.taints.taint_of(at(14, 5, 0), at(15, 5, 0)),
        Some(TaintReason::ChainStart)
    );
    assert_eq!(
        c.taints.taint_of(at(15, 5, 0), at(15, 40, 0)),
        None,
        "candle starting at 15:05:00 must not be tainted past 15:05:00"
    );

    // Also verify when `session_open_sod` matches the special day window.
    c.set_session_window_for_test(50_700, 56_400);
    assert_eq!(
        c.taints.taint_of(at(14, 5, 0), at(15, 5, 0)),
        Some(TaintReason::ChainStart)
    );
    assert_eq!(c.taints.taint_of(at(15, 5, 0), at(15, 40, 0)), None);

    // Part B (converse): a 09:15..15:30 `SessionBells` recipe running under a 14:05..15:40
    // calendar window still cuts candles on 09:15 ([14:15..15:15)), so a 14:20 start
    // must taint through 15:14:59 and leave [15:15..15:30) clean.
    let s_reg = setup(&["60m"], &[3_600], 1, &session("keep_short", 1));
    let mut c_reg =
        LiveFillChain::new(Log::default(), s_reg, p, at(14, 20, 0) * NS).expect("chain");
    c_reg.set_session_window_for_test(50_700, 56_400);
    assert_eq!(
        c_reg.taints.taint_of(at(15, 5, 0), at(15, 15, 0)),
        Some(TaintReason::ChainStart)
    );
    assert_eq!(c_reg.taints.taint_of(at(15, 15, 0), at(15, 30, 0)), None);
}
