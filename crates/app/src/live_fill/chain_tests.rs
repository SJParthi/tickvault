//! Tests for the paper fill chain. The engines here are TEST DOUBLES with
//! fixed toy rules; tickvault has no strategy of its own.

use super::*;
use tickvault_trading::brutex_host::Refusal;
use tickvault_trading::brutex_host::engine::{BarInput, IntentKind, ReferenceDouble};

/// The market-wide halt inside the chain (`chain_halt.rs`).
#[path = "chain_halt_tests.rs"]
mod halt_tests;

/// `[price_bands]` through the whole chain.
#[path = "chain_price_tests.rs"]
mod price_bands;

/// IST midnight of a trading day (a multiple of 86,400).
const DAY: i64 = 1_779_321_600;
const NS: i64 = 1_000_000_000;
const OPEN: i64 = DAY + 33_300;

fn key() -> InstrumentKey {
    InstrumentKey {
        security_id: 2885,
        exchange_segment: 1,
    }
}

fn recipe() -> Recipe {
    serde_json::from_str(
        r#"{"schema":"tickvault-strategy-recipe/1","name":"toy","version":3,"status":"approved","approved_by":"test","approved_at_ist":"2026-11-12T08:00:00+05:30","brutex_commit":"0000000000000000000000000000000000000000","instruments":[{"security_id":2885,"exchange_segment":1}],"timeframes":["1m"],"settings":{},"backtest":{}}"#,
    )
    .expect("recipe json")
}

fn setup(with_spec: bool) -> ChainSetup {
    let mut contracts = HashMap::new();
    if with_spec {
        contracts.insert(
            key(),
            ContractSpec {
                tick_paise: 5,
                lot_size: 1,
                symbol: "RELIANCE".to_owned(),
            },
        );
    }
    ChainSetup {
        recipe: recipe(),
        snapshot: None,
        engine_frames_secs: vec![60],
        universe: vec![key()],
        contracts,
        trading_day: DAY / 86_400,
    }
}

fn params() -> ChainParams {
    ChainParams {
        wait_ms: 1_000,
        open_wait_ms: 2_500,
        band_bps: 1_000,
        participation_bps: 2_500,
        max_fill_seconds: 60,
        option_updates: None,
    }
}

fn tap(secs: i64, receipt_ns: i64, ltp: f32, cum: u32, drop_seq: u32) -> TapTick {
    TapTick {
        security_id: 2885,
        receipt_ist_ns: receipt_ns,
        ltp,
        exchange_secs: u32::try_from(secs).expect("fits"),
        cum_volume: cum,
        best_bid: ltp - 0.05,
        best_ask: ltp + 0.05,
        best_bid_qty: 100,
        best_ask_qty: 100,
        drop_seq,
        segment: 1,
        new_trade: true,
        older_trade: false,
        volume_delta: 0,
        first_bucket_volume_delta: 0,
        cumulative_restarted: false,
        stale_packet: false,
        fold_seed: false,
        fold_gap_reseed: false,
        fold_untrusted_delta: false,
    }
}

/// Records every bar handed to it and, when `emit`, asks for one share on
/// every bar after the first. TEST DOUBLE.
#[derive(Debug, Default)]
struct Recorder {
    bars: Vec<BarInput>,
    emit: bool,
    /// Ask on every bar, the first included.
    emit_all: bool,
    side: Option<Side>,
    tick_intent: bool,
    /// Ask for exits instead of entries.
    exits: bool,
    /// An entry (`side`) on the first bar, the exit of it on the second.
    entry_then_exit: bool,
    /// Extra copies of each bar's order, in the same call.
    extra_copies: usize,
    /// The newest tick handed over.
    last_tick: Option<TickInput>,
    cols: Vec<String>,
}

impl StrategyEngine for Recorder {
    fn configure(
        &mut self,
        _recipe: &Recipe,
        _params: Option<&ParamSnapshot>,
        _universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        self.bars.clear();
        Ok(())
    }
    fn on_tick(&mut self, tick: &TickInput, out: &mut IntentSink) {
        self.last_tick = Some(*tick);
        if self.tick_intent {
            out.push(intent(tick.key, Side::Buy));
        }
    }
    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink) {
        self.bars.push(*bar);
        if self.entry_then_exit && self.bars.len() <= 2 {
            let side = self.side.unwrap_or(Side::Buy);
            let mut i = intent(bar.key, side);
            if self.bars.len() == 2 {
                i.kind = IntentKind::Exit;
                i.side = match side {
                    Side::Buy => Side::Sell,
                    Side::Sell => Side::Buy,
                };
            }
            out.push(i);
            return;
        }
        if (self.emit && self.bars.len() > 1) || self.emit_all {
            let mut i = intent(bar.key, self.side.unwrap_or(Side::Buy));
            if self.exits {
                i.kind = IntentKind::Exit;
            }
            for _ in 0..=self.extra_copies {
                out.push(i);
            }
        }
    }
    fn value_columns(&self) -> &[String] {
        &self.cols
    }
    fn bar_values(&self, _key: InstrumentKey, _tf: u8, _out: &mut [f64]) -> bool {
        false
    }
}

fn intent(key: InstrumentKey, side: Side) -> OrderIntent {
    OrderIntent {
        key,
        timeframe: 0,
        kind: IntentKind::Entry,
        side,
        qty_lots: 10,
        entry_price: 0.0,
        stop_loss: 0.0,
        target: 0.0,
        intent_id: 1,
        at_ist_secs: 0,
    }
}

fn chain(engine: Recorder, with_spec: bool) -> LiveFillChain<Recorder> {
    LiveFillChain::new(engine, setup(with_spec), params(), (OPEN - 600) * NS).expect("chain")
}

/// The engine sees the packet's best bid and ask; an empty side and the open
/// interest the tap does not carry are unknown, never 0.
#[test]
fn test_on_tap_hands_the_engine_the_best_quote() {
    let mut c = chain(Recorder::default(), true);
    let mut t = tap(OPEN + 1, (OPEN + 1) * NS + 300_000_000, 100.0, 10, 0);
    c.on_tap(&t);
    let seen = c.engine().last_tick.expect("a tick");
    let (bid, ask) = (seen.best_bid.expect("bid"), seen.best_ask.expect("ask"));
    assert_eq!((bid.price, bid.qty), (99.95, 100));
    assert_eq!((ask.price, ask.qty), (100.05, 100));
    assert_eq!(seen.open_interest, None);
    t.exchange_secs += 1;
    t.receipt_ist_ns += NS;
    t.cum_volume += 10;
    t.best_ask = 0.0;
    t.best_bid_qty = 0;
    c.on_tap(&t);
    let seen = c.engine().last_tick.expect("a tick");
    assert_eq!((seen.best_bid, seen.best_ask), (None, None));
}

/// One pass with a monotonic clock that agrees with the wall (no step).
fn pass<E: StrategyEngine>(c: &mut LiveFillChain<E>, now: i64) {
    c.on_pass(now, now - DAY * NS).expect("pass");
}

/// A synthetic feed: one tick per second, received 300 ms after it, the
/// cumulative volume rising by `vol` each tick.
struct Feed {
    cum: u32,
    drop_seq: u32,
    out: Vec<ChainOutput>,
}

impl Feed {
    fn new() -> Self {
        Self {
            cum: 0,
            drop_seq: 0,
            out: Vec::new(),
        }
    }

    /// Ticks for every second of `[from, to)` at `price(s)`, and a pass every
    /// 100 ms from `from` to `to + tail` seconds.
    fn drive<E: StrategyEngine>(
        &mut self,
        c: &mut LiveFillChain<E>,
        (from, to, tail): (i64, i64, i64),
        price: impl Fn(i64) -> f32,
        vol: u32,
    ) {
        let mut s = from;
        let mut now = from * NS;
        let end = (to + tail) * NS;
        while now <= end {
            while s < to && s * NS + 300_000_000 <= now {
                self.cum += vol;
                let mut t = tap(s, s * NS + 300_000_000, price(s), self.cum, self.drop_seq);
                t.volume_delta = vol;
                t.first_bucket_volume_delta = vol;
                c.on_tap(&t);
                s += 1;
            }
            pass(c, now);
            c.drain_outputs(|o| self.out.push(o));
            now += 100_000_000;
        }
    }

    fn passes<E: StrategyEngine>(&mut self, c: &mut LiveFillChain<E>, from_ns: i64, to_ns: i64) {
        let mut now = from_ns;
        while now < to_ns {
            pass(c, now);
            c.drain_outputs(|o| self.out.push(o));
            now += 100_000_000;
        }
    }
}

/// The 09:15 minute at 100, the 09:16 minute at 101.
fn rising(s: i64) -> f32 {
    if s < OPEN + 60 { 100.0 } else { 101.0 }
}

fn events(out: &[ChainOutput]) -> Vec<(LiveOrderEventKind, i32, Option<String>)> {
    out.iter()
        .filter_map(|o| match o {
            ChainOutput::Event(e) => Some((e.event, e.seq, e.reason.clone())),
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

fn emitting() -> Recorder {
    Recorder {
        emit: true,
        ..Recorder::default()
    }
}

#[test]
fn test_bars_waiting_per_key_covers_the_longest_wait() {
    // 1 s frame: 3 bars close inside 2.5 s, plus 2; 60 s frame: 1 plus 2.
    assert_eq!(bars_waiting_per_key(&[1, 60], 2_500), 8);
    assert_eq!(bars_waiting_per_key(&[1], 1_000), 3);
    assert_eq!(bars_waiting_per_key(&[], 1_000), 0);
    assert_eq!(
        bars_waiting_per_key(&[0], 1),
        3,
        "a zero size counts as 1 s"
    );
}

/// Regression (2026-12-24): a strategy that returns more orders for one
/// candle than the sink holds lost the extra ones with no row, count or log.
#[test]
fn test_regression_counters_report_orders_past_the_intent_sink() {
    let engine = Recorder {
        emit_all: true,
        extra_copies: INTENT_SINK_CAPACITY + 6,
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    assert_eq!(c.counters().intents_overflowed, 0);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 61, 2), |_| 100.0, 10);
    assert_eq!(c.engine().bars.len(), 1, "one minute bar released");
    assert_eq!(c.counters().intents, INTENT_SINK_CAPACITY as u64);
    assert_eq!(c.counters().intents_overflowed, 7);
}

#[test]
fn test_bucket_open_and_paise_to_rupees() {
    assert_eq!(bucket_open(OPEN + 59, 60), OPEN);
    assert_eq!(bucket_open(OPEN + 60, 60), OPEN + 60);
    assert_eq!(bucket_open(OPEN + 4, 7), DAY + 33_299);
    assert!((paise_to_rupees(10_025) - 100.25).abs() < 1e-12);
}

#[test]
fn test_live_fill_chain_new_maps_engine_frames_and_outputs_waiting() {
    let mut s = setup(true);
    s.engine_frames_secs = vec![1, 60];
    let c = LiveFillChain::new(Recorder::default(), s, params(), OPEN * NS).expect("chain");
    assert_eq!(c.frames_secs, vec![1, 60]);
    assert_eq!(c.engine_tf, vec![Some(0), Some(1)]);
    let c = chain(Recorder::default(), true);
    assert_eq!(c.frames_secs, vec![1, 60]);
    assert_eq!(c.engine_tf, vec![None, Some(0)]);
    assert_eq!(c.day(), DAY / 86_400);
    assert_eq!(c.held_orders(), 0);
    assert_eq!(c.outputs_waiting(), 0);
    let mut bad = setup(true);
    bad.universe.clear();
    assert!(matches!(
        LiveFillChain::new(ReferenceDouble::new(), bad, params(), OPEN * NS),
        Err(ChainError::Engine(_))
    ));
}

#[test]
fn test_opening_minute_waits_open_wait_and_later_minutes_wait_one_second() {
    let mut c = chain(Recorder::default(), true);
    let mut f = Feed::new();
    // Ticks through 09:16:00, passes until 09:16:02.4: the opening minute
    // (end 09:16:00) must NOT have reached the engine.
    f.drive(&mut c, (OPEN, OPEN + 61, 1), |_| 100.0, 10);
    f.passes(&mut c, (OPEN + 62) * NS, (OPEN + 62) * NS + 500_000_000);
    assert!(
        c.engine().bars.is_empty(),
        "opening minute held until 09:16:02.5"
    );
    pass(&mut c, (OPEN + 62) * NS + 500_000_000);
    assert_eq!(c.engine().bars.len(), 1);
    assert_eq!(c.engine().bars[0].open_ist_secs, OPEN);
    // The second minute (end 09:17:00) is released at 09:17:01.0, not 09:17:02.5.
    f.drive(&mut c, (OPEN + 63, OPEN + 120, 0), |_| 100.0, 10);
    pass(&mut c, (OPEN + 121) * NS - 1);
    assert_eq!(c.engine().bars.len(), 1);
    pass(&mut c, (OPEN + 121) * NS);
    assert_eq!(c.engine().bars.len(), 2);
    assert_eq!(c.counters().late_ticks, 0);
}

#[test]
fn test_on_tap_on_pass_drain_outputs_full_chain_to_one_paper_execution() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    // Two minutes of ticks, 1,000 shares a second (cap 250 a second).
    f.drive(&mut c, (OPEN, OPEN + 120, 0), rising, 1_000);
    assert!(
        events(&f.out).is_empty(),
        "the 09:16 bar is released at 09:17:01"
    );
    // Keep trading. The intent fires at the 09:16 bar's release (09:17:01).
    // 10 shares wanted; the first fill second (09:17:00) covers them, so the
    // fill is final once 09:17:01 is final (09:17:03).
    f.drive(&mut c, (OPEN + 120, OPEN + 125, 2), |_| 102.0, 1_000);
    let ev = events(&f.out);
    assert_eq!(
        ev.iter().map(|e| (e.0, e.1)).collect::<Vec<_>>(),
        vec![
            (LiveOrderEventKind::Decision, 0),
            (LiveOrderEventKind::Built, 1)
        ]
    );
    let x = executions(&f.out);
    assert_eq!(x.len(), 1, "exactly one paper execution");
    let x = &x[0];
    assert_eq!(x.next_seq, 2);
    assert_eq!(x.qty, 10);
    assert_eq!(x.filled_qty, 10);
    assert!(x.avg_price > 0.0);
    assert_eq!(x.avg_price_paise, x.base.model_price_paise);
    assert_eq!(x.base.recipe, "toy");
    assert_eq!(x.base.recipe_version, 3);
    assert_eq!(x.base.symbol, "RELIANCE");
    assert_eq!(x.base.mode, LiveOrderMode::Paper);
    assert!(x.base.limit_paise.is_some());
    assert_eq!(c.held_orders(), 0);
    // Marks follow for the new position, every second.
    let before = c.counters().marks;
    f.drive(&mut c, (OPEN + 125, OPEN + 130, 2), |_| 102.0, 10);
    assert!(c.counters().marks > before);
}

#[test]
fn test_partial_fill_inside_the_window_sends_the_rounded_fill() {
    let mut s = setup(true);
    s.contracts.get_mut(&key()).expect("spec").lot_size = 50;
    let mut c = LiveFillChain::new(emitting(), s, params(), (OPEN - 600) * NS).expect("chain");
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 0), rising, 8);
    // 10 lots x 50 = 500 shares wanted; 8 shares a second traded, 2 of them
    // ours: 120 over the 60-second window, rounded down to 2 lots = 100. The
    // window ends at 09:18:00 (first fill second 09:17:00 + 60), final at
    // 09:18:02.
    f.drive(&mut c, (OPEN + 120, OPEN + 200, 4), |_| 101.0, 8);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1);
    assert_eq!(x[0].qty, 500);
    assert_eq!(x[0].filled_qty, 100);
    assert!(x[0].avg_price > 0.0);
    assert_eq!(x[0].lot_size, 50);
    // No volume at all after the decision: nothing filled, all cancelled.
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 0), rising, 8);
    f.drive(&mut c, (OPEN + 120, OPEN + 200, 4), |_| 101.0, 0);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1);
    assert_eq!(x[0].filled_qty, 0);
    assert_eq!(x[0].avg_price, 0.0);
}

#[test]
fn test_late_price_before_release_skips_the_order() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 0), rising, 100);
    // 09:17:00.3: the instrument's 09:17:00 tick closes the 09:16 bar; a
    // straggler stamped 09:16:59 arrives at 09:17:00.5, before the release.
    f.cum += 100;
    c.on_tap(&tap(
        OPEN + 120,
        (OPEN + 120) * NS + 300_000_000,
        101.0,
        f.cum,
        0,
    ));
    f.cum += 1;
    c.on_tap(&tap(
        OPEN + 119,
        (OPEN + 120) * NS + 500_000_000,
        101.0,
        f.cum,
        0,
    ));
    f.passes(&mut c, (OPEN + 120) * NS + 600_000_000, (OPEN + 122) * NS);
    assert_eq!(c.counters().late_ticks, 1);
    let ev = events(&f.out);
    assert!(
        ev.contains(&(
            LiveOrderEventKind::Reject,
            1,
            Some(REASON_LATE_PRICE.to_owned())
        )),
        "{ev:?}"
    );
    assert_eq!(c.held_orders(), 0);
    assert!(executions(&f.out).is_empty());
}

#[test]
fn test_late_price_after_the_decision_cancels_the_held_order() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 1), rising, 1);
    assert_eq!(c.held_orders(), 1);
    // A price for 09:16:30 arrives at 09:17:01.5: after the decision.
    f.cum += 1;
    c.on_tap(&tap(
        OPEN + 90,
        (OPEN + 121) * NS + 500_000_000,
        101.0,
        f.cum,
        0,
    ));
    f.passes(
        &mut c,
        (OPEN + 121) * NS + 600_000_000,
        (OPEN + 121) * NS + 700_000_000,
    );
    assert_eq!(c.held_orders(), 0);
    let ev = events(&f.out);
    assert!(ev.contains(&(
        LiveOrderEventKind::Reject,
        2,
        Some(REASON_LATE_PRICE.to_owned())
    )));
    assert!(
        executions(&f.out).is_empty(),
        "no paper order is ever created"
    );
    assert!(c.counters().late_price_skipped >= 1);
}

#[test]
fn test_dropped_ticks_refuse_orders_on_the_candles_they_touched() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 90, 0), |_| 100.0, 10);
    // The tap dropped 3 ticks just before 09:16:30.
    f.drop_seq = 3;
    f.drive(&mut c, (OPEN + 90, OPEN + 120, 2), |_| 101.0, 10);
    let ev = events(&f.out);
    assert!(
        ev.contains(&(
            LiveOrderEventKind::Reject,
            1,
            Some("tick_dropped".to_owned())
        )),
        "{ev:?}"
    );
    assert_eq!(c.taints_added()[0], 1);
}

#[test]
fn test_missing_contract_spec_and_tick_intents_are_refused() {
    let mut c = chain(emitting(), false);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 2), rising, 10);
    assert!(events(&f.out).contains(&(
        LiveOrderEventKind::Reject,
        1,
        Some("no_contract_spec".to_owned())
    )));
    let engine = Recorder {
        tick_intent: true,
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    c.on_tap(&tap(OPEN, OPEN * NS + 1, 100.0, 1, 0));
    let mut out = Vec::new();
    c.drain_outputs(|o| out.push(o));
    assert!(events(&out).contains(&(
        LiveOrderEventKind::Reject,
        1,
        Some("tick_intent_unsupported".to_owned())
    )));
}

/// LF-9 finding 12: a day roll drops held orders and resets the book, but
/// the setup is yesterday's, so the chain decides nothing on the new day
/// (the engine is not configured on it and sees no candle). The end of the
/// test covers `reload_for_day`, which has NO production caller today (LF-9
/// review): in production the chain stays inert until the process restarts.
#[test]
fn test_day_roll_awaiting_day_setup_until_reload_for_day_never_decides_on_yesterdays_setup() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 1), rising, 1);
    assert_eq!(c.held_orders(), 1);
    assert!(!c.awaiting_day_setup());
    let bars_before = c.engine().bars.len();
    let next_day = (DAY + 86_400 + 30_000) * NS;
    pass(&mut c, next_day);
    assert_eq!(c.held_orders(), 0);
    assert_eq!(c.day(), DAY / 86_400 + 1);
    assert!(c.awaiting_day_setup(), "yesterday's setup is stale");
    assert_eq!(c.counters().day_rolls_without_setup, 1);
    assert_eq!(
        c.engine().bars.len(),
        bars_before,
        "the engine was not configured on yesterday's setup"
    );
    assert_eq!(c.new_day(next_day).expect("again"), 0);
    assert_eq!(c.counters().day_rolls_without_setup, 1, "counted once");
    // The new day's session: candles close, none reaches the engine, no
    // order is held and no Execute or Decision row comes out.
    let open2 = OPEN + 86_400;
    let mut f = Feed::new();
    f.drive(&mut c, (open2, open2 + 180, 2), |_| 101.0, 10);
    assert_eq!(
        c.engine().bars.len(),
        bars_before,
        "no candle reaches the engine"
    );
    assert!(c.counters().bars_unfed_stale_setup > 0);
    assert_eq!(c.held_orders(), 0);
    assert!(executions(&f.out).is_empty());
    assert!(events(&f.out).is_empty(), "{:?}", events(&f.out));
    // A setup loaded for the new day: the chain decides again.
    let mut today = setup(true);
    today.trading_day += 1;
    let mut c = c.reload_for_day(today, (open2 - 600) * NS).expect("reload");
    assert!(!c.awaiting_day_setup());
    assert!(c.engine().bars.is_empty(), "configured for the new day");
    let mut f = Feed::new();
    f.drive(
        &mut c,
        (open2, open2 + 120, 1),
        |s| if s < open2 + 60 { 100.0 } else { 101.0 },
        1,
    );
    assert_eq!(c.held_orders(), 1, "decides again on today's setup");
}

#[test]
fn test_clock_step_is_counted_in_taints_added() {
    let mut c = chain(Recorder::default(), true);
    c.on_pass(OPEN * NS, 0).expect("pass");
    c.on_pass((OPEN + 5) * NS, NS).expect("pass");
    assert_eq!(c.counters().clock_steps, 1);
    assert_eq!(c.taints_added()[2], 1);
}

/// Finding 2 (LF-6b review): a repeat quote after the bar's release carries
/// the old trade time; it is not a late price and does not skip the order.
#[test]
fn test_repeat_quote_after_release_is_not_a_late_price() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 1), rising, 1);
    assert_eq!(c.held_orders(), 1);
    // 09:17:01.2: the book moved, no trade; the packet still carries the
    // 09:16:59 trade time, price and cumulative.
    let mut repeat = tap(OPEN + 119, (OPEN + 121) * NS + 200_000_000, 101.0, f.cum, 0);
    repeat.new_trade = false;
    c.on_tap(&repeat);
    assert_eq!(c.counters().late_ticks, 0, "a repeat quote is never late");
    f.drive(&mut c, (OPEN + 120, OPEN + 125, 2), |_| 101.0, 1_000);
    let ev = events(&f.out);
    assert!(
        !ev.iter().any(|e| e.2.as_deref() == Some(REASON_LATE_PRICE)),
        "{ev:?}"
    );
    assert_eq!(
        executions(&f.out).len(),
        1,
        "the order went to the paper OMS"
    );
}

/// Finding 2: a first-sight packet (`new_trade` false: an old trade time,
/// price and cumulative) opens no bar and adds no volume, so the first
/// trade's bar carries that trade's own credited volume and nothing else.
///
/// LF-9 review, third pass: this test was named for the chain's volume
/// BASELINE, which LF-9 removed (volume is the fold's own delta); setting
/// the trade's delta by hand and reading it back proved only a field copy,
/// and passed with the old differencing too. It now gives the first-sight
/// packet a non-zero delta (no fold would) and checks none of it reaches a
/// bar. That the first trade's volume through the REAL fold matches the
/// stored candle is `test_regression_chain_bar_volume_equals_the_fold_bar_volume`.
#[test]
fn test_first_sight_packet_opens_no_bar_and_adds_no_volume() {
    let mut c = chain(Recorder::default(), true);
    let mut first = tap(OPEN - 3_600, OPEN * NS - 1, 99.0, 5_000, 0);
    first.new_trade = false;
    first.volume_delta = 700;
    first.first_bucket_volume_delta = 700;
    c.on_tap(&first);
    let mut trade = tap(OPEN, OPEN * NS + 300_000_000, 100.0, 5_400, 0);
    trade.volume_delta = 400;
    trade.first_bucket_volume_delta = 400;
    c.on_tap(&trade);
    let mut f = Feed::new();
    f.passes(&mut c, OPEN * NS + 400_000_000, (OPEN + 63) * NS);
    assert_eq!(c.engine().bars.len(), 1);
    assert_eq!(
        c.engine().bars[0].open_ist_secs,
        OPEN,
        "no bar at the old trade time"
    );
    assert_eq!(
        c.engine().bars[0].volume,
        400,
        "the first trade's own volume, none of the first-sight packet's"
    );
}

/// Finding 3 (LF-6b review): an order on an opening candle is decided on the
/// candle's real last second (not a close-only stand-in) and sees its first
/// fill second, so a fill the first second covers is final at 09:16:03.
#[test]
fn test_opening_candle_decides_on_its_last_second_and_keeps_its_first_fill_second() {
    let engine = Recorder {
        emit_all: true,
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 63, 0), |_| 100.0, 1_000);
    let decision = f
        .out
        .iter()
        .find_map(|o| match o {
            ChainOutput::Event(e) if e.event == LiveOrderEventKind::Decision => Some(e.clone()),
            _ => None,
        })
        .expect("a decision on the opening candle");
    assert_eq!(decision.candle_start_ist_nanos, Some(OPEN * NS));
    assert_eq!(
        decision.second_volume,
        Some(1_000),
        "the 09:15:59 second's own volume, not a close-only stand-in"
    );
    assert_eq!(
        executions(&f.out).len(),
        1,
        "triggered on the first fill second 09:16:00, final at 09:16:03"
    );
}

/// Finding 4 (LF-6b review): a drop learned AFTER the decision, while the
/// order is held, refuses it before any paper order exists.
#[test]
fn test_drop_learned_after_the_decision_refuses_the_held_order() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 1), rising, 1);
    assert_eq!(c.held_orders(), 1);
    f.drop_seq = 1;
    f.drive(&mut c, (OPEN + 120, OPEN + 123, 0), |_| 101.0, 1);
    assert_eq!(c.held_orders(), 0);
    let ev = events(&f.out);
    assert!(
        ev.contains(&(
            LiveOrderEventKind::Reject,
            2,
            Some("tick_dropped".to_owned())
        )),
        "{ev:?}"
    );
    assert!(
        executions(&f.out).is_empty(),
        "no paper order is ever created"
    );
}

/// A clean stop writes down every order still held; nothing is sent for it.
#[test]
fn test_regression_refuse_held_at_shutdown_writes_a_row_per_held_order() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 1), rising, 1);
    assert_eq!(c.held_orders(), 1);
    f.out.clear();
    c.refuse_held_at_shutdown();
    c.drain_outputs(|o| f.out.push(o));
    assert_eq!(c.held_orders(), 0);
    assert_eq!(
        events(&f.out),
        vec![(
            LiveOrderEventKind::Reject,
            2,
            Some(REASON_PROCESS_SHUTDOWN.to_owned())
        )]
    );
    assert!(executions(&f.out).is_empty());
    c.refuse_held_at_shutdown();
    assert_eq!(c.outputs_waiting(), 0, "written once");
}

/// After a restart the chain has traded nothing, but the runtime still holds
/// a position: its report makes the chain send prices for it and sell it.
#[test]
fn test_regression_on_position_report_of_a_restored_position_marks_and_sells_it() {
    let seller = || Recorder {
        emit: true,
        exits: true,
        side: Some(Side::Sell),
        ..Recorder::default()
    };
    // Without the report nothing is held: no price, no sale.
    let mut c = chain(seller(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 125, 66), rising, 1_000);
    assert!(executions(&f.out).is_empty());
    assert_eq!(marks(&f.out), 0);

    let mut c = chain(seller(), true);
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
    f.drive(&mut c, (OPEN, OPEN + 125, 66), rising, 1_000);
    assert!(marks(&f.out) >= 5, "{}", marks(&f.out));
    let x = executions(&f.out);
    assert!(!x.is_empty(), "{:?}", events(&f.out));
    assert_eq!((x[0].exit, x[0].side, x[0].qty), (true, Side::Sell, 10));
}

/// Finding 4: a feed gap during the fill window refuses the held order while
/// the gap lasts (the wall clock is checked every pass).
#[test]
fn test_feed_gap_during_the_fill_window_refuses_the_held_order() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 1), rising, 1);
    assert_eq!(c.held_orders(), 1);
    // No tick at all for 3 s.
    f.passes(&mut c, (OPEN + 121) * NS, (OPEN + 123) * NS);
    assert_eq!(c.held_orders(), 0);
    assert!(events(&f.out).contains(&(LiveOrderEventKind::Reject, 2, Some("feed_gap".to_owned()))));
    assert!(executions(&f.out).is_empty());
}

/// Finding 9 (LF-6b review): a chain started mid-session refuses orders on
/// the partial first bars; the next full bar is clean.
#[test]
fn test_mid_session_start_taints_the_first_bars_chain_start() {
    let start = OPEN + 600;
    // Asks on every bar, the cut first one included.
    let engine = Recorder {
        emit_all: true,
        ..Recorder::default()
    };
    let mut c = LiveFillChain::new(engine, setup(true), params(), start * NS + 1).expect("chain");
    assert_eq!(c.taints_added()[3], 1);
    let mut f = Feed::new();
    f.drive(&mut c, (start, start + 182, 1), |_| 100.0, 1_000);
    let ev = events(&f.out);
    assert!(
        ev.contains(&(
            LiveOrderEventKind::Reject,
            1,
            Some("chain_start".to_owned())
        )),
        "{ev:?}"
    );
    let refused = ev
        .iter()
        .filter(|e| e.2.as_deref() == Some("chain_start"))
        .count();
    assert_eq!(refused, 1, "only the bar open at the start: {ev:?}");
    assert!(
        ev.iter().any(|e| e.0 == LiveOrderEventKind::Built),
        "the first full bar after the start decides normally: {ev:?}"
    );
    // Before the session: no taint.
    let pre = chain(Recorder::default(), true);
    assert_eq!(pre.taints_added()[3], 0);
}

proptest::proptest! {
    /// With the lagged clock, a tick stamped inside a second but received up
    /// to 900 ms after it ends (and no later tick of that instrument before
    /// it) still folds into its bar: never counted late.
    #[test]
    fn proptest_in_wait_ticks_fold_not_late(
        lags in proptest::collection::vec(0i64..900_000_000, 1..120),
    ) {
        let mut c = chain(Recorder::default(), true);
        let mut cum = 0u32;
        let mut now = OPEN * NS;
        for (i, lag) in lags.iter().enumerate() {
            let s = OPEN + 5 + i as i64 * 2;
            let receipt = (s + 1) * NS + lag;
            // Passes up to the receipt, every 50 ms.
            while now < receipt {
                pass(&mut c, now);
                now += 50_000_000;
            }
            cum += 1;
            c.on_tap(&tap(s, receipt, 100.0, cum, 0));
        }
        proptest::prop_assert_eq!(c.counters().late_ticks, 0);
    }
}

/// An engine that buys on its second bar and closes on its fourth, with a
/// fixed exit size. TEST DOUBLE (toy rule, no strategy of tickvault's own).
#[derive(Debug, Default)]
struct EntryThenExit {
    bars: usize,
    entry_lots: u32,
    exit_lots: u32,
    cols: Vec<String>,
}

impl StrategyEngine for EntryThenExit {
    fn configure(
        &mut self,
        _recipe: &Recipe,
        _params: Option<&ParamSnapshot>,
        _universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        self.bars = 0;
        Ok(())
    }
    fn on_tick(&mut self, _tick: &TickInput, _out: &mut IntentSink) {}
    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink) {
        self.bars += 1;
        let mut i = intent(bar.key, Side::Buy);
        if self.bars == 2 && self.entry_lots > 0 {
            i.qty_lots = self.entry_lots;
            out.push(i);
        }
        if self.bars == 4 {
            i.kind = IntentKind::Exit;
            i.side = Side::Sell;
            i.qty_lots = self.exit_lots;
            out.push(i);
        }
    }
    fn value_columns(&self) -> &[String] {
        &self.cols
    }
    fn bar_values(&self, _key: InstrumentKey, _tf: u8, _out: &mut [f64]) -> bool {
        false
    }
}

fn marks(out: &[ChainOutput]) -> usize {
    out.iter()
        .filter(|o| matches!(o, ChainOutput::Cmd(PaperCmd::Mark { .. })))
        .count()
}

/// LF-6b review finding 6: the entry filled only 2 of its 10 lots; the
/// strategy's full-size exit is cut to the 2 lots held, never a reversal. An
/// exit with nothing held is refused.
#[test]
fn test_exit_after_a_partial_entry_is_cut_to_the_position_held() {
    let mut s = setup(true);
    s.contracts.get_mut(&key()).expect("spec").lot_size = 50;
    let engine = EntryThenExit {
        entry_lots: 10,
        exit_lots: 10,
        ..EntryThenExit::default()
    };
    let mut c = LiveFillChain::new(engine, s, params(), (OPEN - 600) * NS).expect("chain");
    let mut f = Feed::new();
    // 8 shares a second, 2 of them ours: the entry fills 100 of 500 shares.
    f.drive(&mut c, (OPEN, OPEN + 300, 4), rising, 8);
    let x = executions(&f.out);
    assert_eq!(x.len(), 2, "{x:?}");
    assert!(!x[0].exit);
    assert_eq!(x[0].filled_qty, 100);
    assert!(x[1].exit);
    assert_eq!(x[1].side, Side::Sell);
    assert_eq!(x[1].qty, 100, "the exit is cut to the 2 lots held");
    assert!(x[1].filled_qty <= 100);
    // No entry at all: the exit is refused before any order exists.
    let engine = EntryThenExit {
        entry_lots: 0,
        exit_lots: 10,
        ..EntryThenExit::default()
    };
    let mut c =
        LiveFillChain::new(engine, setup(true), params(), (OPEN - 600) * NS).expect("chain");
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 250, 4), rising, 1_000);
    assert!(executions(&f.out).is_empty());
    assert!(
        events(&f.out)
            .iter()
            .any(|e| e.2.as_deref() == Some("exit_without_position")),
        "{:?}",
        events(&f.out)
    );
}

/// LF-6b review finding 7: once a paper order filled, the instrument's 1 s
/// closes keep going to the runtime even after the chain's own count reads
/// flat, because the runtime may have refused the closing order and still
/// hold the position (it ignores a mark for a flat one).
#[test]
fn test_marks_continue_after_the_chain_count_reads_flat() {
    let engine = EntryThenExit {
        entry_lots: 10,
        exit_lots: 10,
        ..EntryThenExit::default()
    };
    let mut c =
        LiveFillChain::new(engine, setup(true), params(), (OPEN - 600) * NS).expect("chain");
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 250, 4), rising, 1_000);
    let x = executions(&f.out);
    assert_eq!(x.len(), 2, "entry and exit both executed: {x:?}");
    assert_eq!(c.net_shares[0], 0, "the chain's own count reads flat");
    f.out.clear();
    f.drive(&mut c, (OPEN + 250, OPEN + 260, 2), |_| 101.0, 1_000);
    assert!(
        marks(&f.out) >= 5,
        "the 1 s closes are still marked: {}",
        marks(&f.out)
    );
}

/// LF-6b review finding 3: a pass whose drain stopped at the per-pass cap
/// runs the book clock on the newest receipt read, not the wall, so a bar
/// whose ticks may still be queued is neither closed nor decided.
#[test]
fn test_backlogged_pass_never_runs_the_clock_past_the_stream_on_pass_bounded() {
    let mut c = chain(Recorder::default(), true);
    let mut f = Feed::new();
    // Ticks through 09:16:59 (received at 09:16:59.3), passes to 09:17:00.
    f.drive(&mut c, (OPEN, OPEN + 120, 0), |_| 100.0, 10);
    let before = c.engine().bars.len();
    // The wall is at 09:17:05, but the thread is 6 s behind its ring.
    let wall = (OPEN + 125) * NS;
    c.on_pass_bounded(wall, wall - DAY * NS, true)
        .expect("pass");
    assert_eq!(
        c.engine().bars.len(),
        before,
        "the 09:16 bar is not released on seconds still queued"
    );
    // Caught up: the same wall releases it.
    c.on_pass_bounded(wall, wall - DAY * NS, false)
        .expect("pass");
    assert_eq!(c.engine().bars.len(), before + 1);
}

/// LF-6b review finding 3: a loss the tap counted behind ticks still queued
/// is read out of band and refuses the candle before it is decided.
#[test]
fn test_tap_loss_read_out_of_band_refuses_the_next_decision_note_tap_loss() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    // Up to 09:17:00.9: the 09:16 bar (the one the engine orders on) is
    // released at 09:17:01.
    f.drive(&mut c, (OPEN, OPEN + 120, 0), rising, 1_000);
    f.passes(
        &mut c,
        (OPEN + 120) * NS + 100_000_000,
        (OPEN + 121) * NS - 1,
    );
    assert!(events(&f.out).is_empty());
    c.note_tap_loss(1);
    f.passes(&mut c, (OPEN + 121) * NS, (OPEN + 121) * NS + 200_000_000);
    let ev = events(&f.out);
    assert!(
        ev.contains(&(
            LiveOrderEventKind::Reject,
            1,
            Some("tick_dropped".to_owned())
        )),
        "{ev:?}"
    );
    assert_eq!(c.held_orders(), 0);
    // The queued tick that carries the same count taints nothing more.
    let added = c.taints_added();
    c.on_tap(&tap(
        OPEN + 121,
        (OPEN + 121) * NS + 100_000_000,
        101.0,
        f.cum + 1,
        1,
    ));
    assert_eq!(c.taints_added(), added);
}

/// LF-6b review finding 4: a real but OLDER trade (a backup copy accepted
/// late, a stale cumulative regression) whose price belongs to the decision
/// candle, arriving after that candle closed, skips the order as a late
/// price; one inside a still-open bar widens it without moving its close.
#[test]
fn test_older_real_trade_on_a_closed_candle_is_a_late_price() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 0), rising, 100);
    // 09:17:00.3: the 09:17:00 tick closes the 09:16 bar; a backup copy of a
    // 09:16:59 trade the primary skipped arrives at 09:17:00.5 with a lower
    // cumulative: the fold marks it an older trade.
    f.cum += 100;
    c.on_tap(&tap(
        OPEN + 120,
        (OPEN + 120) * NS + 300_000_000,
        101.0,
        f.cum,
        0,
    ));
    let mut older = tap(
        OPEN + 119,
        (OPEN + 120) * NS + 500_000_000,
        101.5,
        f.cum - 50,
        0,
    );
    older.new_trade = false;
    older.older_trade = true;
    c.on_tap(&older);
    f.passes(&mut c, (OPEN + 120) * NS + 600_000_000, (OPEN + 122) * NS);
    assert_eq!(c.counters().late_ticks, 1);
    assert!(
        events(&f.out).contains(&(
            LiveOrderEventKind::Reject,
            1,
            Some(REASON_LATE_PRICE.to_owned())
        )),
        "{:?}",
        events(&f.out)
    );
    assert!(executions(&f.out).is_empty());
    // Inside the open 09:17 bar: the high widens, the close stays.
    let mut c = chain(Recorder::default(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 70, 0), |_| 100.0, 10);
    let mut inside = tap(OPEN + 65, (OPEN + 70) * NS, 104.0, f.cum - 5, 0);
    inside.new_trade = false;
    inside.older_trade = true;
    c.on_tap(&inside);
    f.drive(&mut c, (OPEN + 70, OPEN + 121, 1), |_| 100.0, 10);
    let bar = c
        .engine()
        .bars
        .iter()
        .find(|b| b.open_ist_secs == OPEN + 60)
        .copied()
        .expect("09:16 bar");
    assert!(
        (bar.high - 104.0).abs() < 1e-9,
        "the older price widens the bar"
    );
    assert!(
        (bar.close - 100.0).abs() < 1e-9,
        "the close is the newest price"
    );
}

/// LF-6b review round 2, finding 2: an instrument whose first packet of the
/// day arrives at 09:44:30 (a late subscribe, a widen or a resubscribe) has
/// a 09:30-09:45 bar built from 30 s of trades. Orders on it are refused
/// `first_bar_partial`; the next full bar decides normally.
#[test]
fn test_regression_first_bar_after_a_late_first_packet_is_refused_first_bar_partial() {
    let mut s = setup(true);
    s.engine_frames_secs = vec![900];
    let engine = Recorder {
        emit_all: true,
        ..Recorder::default()
    };
    let mut c = LiveFillChain::new(engine, s, params(), (OPEN - 600) * NS).expect("chain");
    let mut f = Feed::new();
    // First packet 09:44:30.3; the 09:30 bar closes at 09:45:00.
    f.drive(&mut c, (OPEN + 1_770, OPEN + 1_802, 0), |_| 100.0, 1_000);
    let ev = events(&f.out);
    assert!(
        ev.contains(&(
            LiveOrderEventKind::Reject,
            1,
            Some(REASON_FIRST_BAR_PARTIAL.to_owned())
        )),
        "{ev:?}"
    );
    assert!(
        ev.iter().all(|e| e.0 != LiveOrderEventKind::Built),
        "{ev:?}"
    );
    // The 09:45-10:00 bar starts after the first packet: decided normally.
    f.drive(&mut c, (OPEN + 1_802, OPEN + 2_702, 0), |_| 100.0, 1_000);
    assert!(
        events(&f.out)
            .iter()
            .any(|e| e.0 == LiveOrderEventKind::Built),
        "the first full bar decides"
    );
}

/// 2026-12-25: a restart at 10:16:20, a repeat quote every second from
/// 10:16:50, the first real trade at 10:17:05. That trade ends the fold's
/// replay gap and is credited nothing, so the 10:17 candle is short of it and
/// the fold never stores it. The chain asked on it, because the repeat had
/// already marked the instrument as heard before the candle opened.
#[test]
fn test_regression_the_candle_of_a_restarts_first_trade_is_refused_first_bar_partial() {
    let minute = DAY + 37_020; // 10:17:00
    let run = |ends_gap: bool| {
        let engine = Recorder {
            emit_all: true,
            ..Recorder::default()
        };
        let mut c =
            LiveFillChain::new(engine, setup(true), params(), (minute - 40) * NS).expect("chain");
        let mut f = Feed::new();
        f.cum = 75_000;
        for s in minute - 10..minute + 5 {
            let mut repeat = tap(minute - 90, s * NS + 300_000_000, 100.0, f.cum, 0);
            repeat.new_trade = false;
            c.on_tap(&repeat);
            f.passes(&mut c, s * NS + 300_000_000, (s + 1) * NS + 300_000_000);
        }
        f.cum += 75;
        let mut first = tap(minute + 5, (minute + 5) * NS + 300_000_000, 100.0, f.cum, 0);
        first.fold_gap_reseed = ends_gap;
        c.on_tap(&first);
        f.passes(&mut c, (minute + 5) * NS + 300_000_000, (minute + 6) * NS);
        f.drive(&mut c, (minute + 6, minute + 62, 0), |_| 100.0, 1_000);
        let first_candle = events(&f.out);
        f.out.clear();
        f.drive(&mut c, (minute + 62, minute + 122, 0), |_| 100.0, 1_000);
        (first_candle, events(&f.out))
    };
    let (first_candle, second_candle) = run(true);
    let partial = (
        LiveOrderEventKind::Reject,
        1,
        Some(REASON_FIRST_BAR_PARTIAL.to_owned()),
    );
    assert!(first_candle.contains(&partial), "{first_candle:?}");
    let built = |ev: &[(LiveOrderEventKind, i32, Option<String>)]| {
        ev.iter().any(|e| e.0 == LiveOrderEventKind::Built)
    };
    assert!(!built(&first_candle), "{first_candle:?}");
    // The next candle is whole.
    assert!(!second_candle.contains(&partial), "{second_candle:?}");
    assert!(built(&second_candle), "{second_candle:?}");
    // The same feed with no gap ended: the first candle decides.
    let (first_candle, _) = run(false);
    assert!(!first_candle.contains(&partial), "{first_candle:?}");
    assert!(built(&first_candle), "{first_candle:?}");
}

/// 2026-12-25: a restart at 10:15:00 whose first live packet is an old copy of
/// a downtime trade. The fold cannot tell how much of the next trade's volume
/// was traded in the downtime, so it stores no candle of that trade. The chain
/// was not told: it built the 10:18 candle with 310 shares too many and could
/// trade on it.
#[test]
fn test_regression_the_first_trade_after_an_old_copy_adds_no_volume_and_no_order() {
    let mid = OPEN + 3_600;
    let r = 300_000_000;
    let replayed = [
        (mid - 90, r, 99.5_f32, 49_000_u32),
        (mid - 40, r, 99.8, 49_600),
    ];
    let live = [
        // Traded in the downtime, received 10:16:40. Lost: 49,700 to 50,000.
        (mid - 20, 120 * NS, 99.9_f32, 49_700_u32),
        (mid + 190, r, 100.0, 50_010),
        (mid + 200, r, 100.5, 50_020),
        (mid + 250, r, 101.0, 50_060),
        (mid + 310, r, 101.5, 50_100),
    ];
    let (stored, chain, c) = fold_and_chain_after_replay(key(), &replayed, &live, &[], mid, 0);
    assert!(!stored.contains_key(&(mid + 180)), "{stored:?}");
    let volume = |open: i64| chain.get(&open).map(|(v, _)| *v);
    assert_eq!(volume(mid + 180), Some(10), "{chain:?}");
    assert!(c.first_seen_secs[0] > mid + 180, "that candle is refused");
    // The next candle is whole, stored, and the same on both sides.
    assert!(c.first_seen_secs[0] <= mid + 240, "{:?}", c.first_seen_secs);
    assert_eq!(chain.get(&(mid + 240)), stored.get(&(mid + 240)));
    assert_eq!(volume(mid + 240), Some(40));
    assert_eq!(c.counters().volume_unknown_marked, 0);
}

/// The same restart with the trade after the old copy dropped by the tap: the
/// volume found missing at the next tick holds the downtime's 300 shares too,
/// so it is not added to any candle. And a trade stamped a second ahead of the
/// box clock still refuses the candle it opens.
#[test]
fn test_volume_missed_behind_an_old_copy_is_never_added() {
    let mid = OPEN + 3_600;
    let r = 300_000_000;
    let replayed = [(mid - 40, r, 99.8_f32, 49_600_u32)];
    let live = [
        (mid - 20, 120 * NS, 99.9_f32, 49_700_u32),
        (mid + 190, r, 100.0, 50_010),
        (mid + 200, r, 100.5, 50_020),
        (mid + 250, r, 101.0, 50_060),
        (mid + 310, r, 101.5, 50_100),
    ];
    let (_, chain, c) = fold_and_chain_after_replay(key(), &replayed, &live, &[1], mid, 0);
    let total: u64 = chain.values().map(|(v, _)| *v).sum();
    assert!(total <= 50, "the downtime's volume got in: {chain:?}");
    assert_eq!(c.counters().missed_volume_discarded, 310);

    let mut ahead = live;
    ahead[1] = (mid + 180, -NS / 20, 100.0, 50_010);
    let (stored, _, c) = fold_and_chain_after_replay(key(), &replayed, &ahead, &[], mid, 0);
    assert!(!stored.contains_key(&(mid + 180)), "{stored:?}");
    assert!(c.first_seen_secs[0] > mid + 180, "{:?}", c.first_seen_secs);
}

/// The same tick on an instrument heard from the open, and through the order
/// path: the candle it is in is refused, the next one decides.
#[test]
fn test_an_untrusted_volume_refuses_its_own_candle_only() {
    let engine = Recorder {
        emit_all: true,
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 70, 0), |_| 100.0, 1_000);
    f.out.clear();
    f.cum += 1_000;
    let mut t = tap(OPEN + 70, (OPEN + 70) * NS + 300_000_000, 100.0, f.cum, 0);
    t.volume_delta = 900_000;
    t.fold_untrusted_delta = true;
    c.on_tap(&t);
    f.passes(&mut c, (OPEN + 70) * NS + 300_000_000, (OPEN + 71) * NS);
    f.drive(&mut c, (OPEN + 71, OPEN + 185, 0), |_| 100.0, 1_000);
    let of = |open: i64, kind: LiveOrderEventKind| {
        f.out.iter().any(|o| {
            matches!(o, ChainOutput::Event(e)
                if e.candle_start_ist_nanos == Some(open * NS) && e.event == kind)
        })
    };
    assert!(of(OPEN + 60, LiveOrderEventKind::Reject));
    assert!(!of(OPEN + 60, LiveOrderEventKind::Built));
    assert!(of(OPEN + 120, LiveOrderEventKind::Built));
    let bar = c
        .engine()
        .bars
        .iter()
        .find(|b| b.open_ist_secs == OPEN + 60);
    assert!(bar.is_some_and(|b| b.volume < 900_000), "{bar:?}");
}

/// LF-6b review round 2, finding 3: the stream is silent from 09:16:00.05 to
/// 09:16:02.2. The feed gap `[09:16:00, 09:16:02]` is recorded and handed out
/// before the opening candle is decided (09:16:02.5) and does not touch the
/// candle itself, only its fill seconds. The decision must still refuse it.
#[test]
fn test_regression_taint_over_the_fill_window_before_the_decision_refuses_the_order() {
    let engine = Recorder {
        emit_all: true,
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 60, 0), |_| 100.0, 1_000);
    // The 09:16:00 trade received at 09:16:00.05 closes the opening bar.
    f.cum += 1_000;
    c.on_tap(&tap(
        OPEN + 60,
        (OPEN + 60) * NS + 50_000_000,
        100.0,
        f.cum,
        0,
    ));
    // Silence; the pass at 09:16:02.1 records the gap.
    f.passes(
        &mut c,
        (OPEN + 60) * NS + 100_000_000,
        (OPEN + 62) * NS + 200_000_000,
    );
    assert!(c.taints_added()[1] >= 1, "a feed gap was recorded");
    assert_eq!(c.held_orders(), 0, "nothing decided yet");
    f.cum += 1_000;
    c.on_tap(&tap(
        OPEN + 62,
        (OPEN + 62) * NS + 200_000_000,
        100.0,
        f.cum,
        0,
    ));
    f.drive(&mut c, (OPEN + 63, OPEN + 125, 2), |_| 100.0, 1_000);
    let opening: Vec<_> = f
        .out
        .iter()
        .filter_map(|o| match o {
            ChainOutput::Event(e) if e.candle_start_ist_nanos == Some(OPEN * NS) => {
                Some((e.event, e.reason.clone()))
            }
            _ => None,
        })
        .collect();
    assert!(
        opening.contains(&(LiveOrderEventKind::Reject, Some("feed_gap".to_owned()))),
        "{opening:?}"
    );
    assert!(
        executions(&f.out)
            .iter()
            .all(|x| x.base.candle_start_ist_nanos != Some(OPEN * NS)),
        "no paper order fills on the silent seconds"
    );
}

/// LF-6b review round 2, finding 4: an order decided on the 15:29 bar fills
/// on seconds up to 15:31:00, while F&O still trades. A stall from 15:30:10
/// must refuse it: the feed-gap watch stays armed past the 15:30 strategy
/// close, to the end of F&O trading.
#[test]
fn test_regression_feed_gap_after_the_strategy_close_refuses_the_held_order() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    let t0 = DAY + 55_620; // 15:27:00
    let t1 = DAY + 55_810; // 15:30:10
    f.drive(&mut c, (t0, t1, 0), |_| 100.0, 1);
    assert_eq!(c.held_orders(), 1, "the 15:29 bar's order is held");
    f.passes(&mut c, (t1 + 1) * NS, (DAY + 55_830) * NS);
    assert_eq!(c.held_orders(), 0);
    let ev = events(&f.out);
    assert!(
        ev.contains(&(LiveOrderEventKind::Reject, 2, Some("feed_gap".to_owned()))),
        "{ev:?}"
    );
    assert!(
        executions(&f.out)
            .iter()
            .all(|x| x.base.candle_start_ist_nanos != Some((DAY + 55_740) * NS)),
        "the 15:29 order never fills over the stall"
    );
}

/// LF-6b review round 2, finding 5: the FRAME DRAIN runs 1.5 s behind (the
/// tap ring itself is empty, so no pass is backlogged). Each second's last
/// ticks reach the chain after the wall-clock reading would have closed the
/// second. With the drain's lag seen on the ticks, the clock follows the
/// newest receipt, so no tick of a closed second arrives late.
#[test]
fn test_regression_frame_drain_lag_holds_the_clock_to_the_stream() {
    let mut c = chain(Recorder::default(), true);
    let start = OPEN + 100;
    let end = OPEN + 130;
    let lag = 1_500_000_000;
    let ticks = (end - start) * 10;
    let mut k = 0i64;
    let mut cum = 0u32;
    let mut now = start * NS;
    while now <= (end + 5) * NS {
        while k < ticks && start * NS + k * 100_000_000 + 50_000_000 + lag <= now {
            cum += 1;
            c.on_tap(&tap(
                start + k / 10,
                start * NS + k * 100_000_000 + 50_000_000,
                100.0,
                cum,
                0,
            ));
            k += 1;
        }
        pass(&mut c, now);
        now += 100_000_000;
    }
    assert!(c.counters().bars_released > 0);
    assert_eq!(
        c.counters().late_ticks,
        0,
        "a second is never closed while its ticks are still in the drain"
    );
}

/// Asks for 10 shares of `key()` on its second 1 m bar and of nothing else.
/// TEST DOUBLE.
#[derive(Debug, Default)]
struct OneKeyOnce {
    key_bars: usize,
}

impl StrategyEngine for OneKeyOnce {
    fn configure(
        &mut self,
        _recipe: &Recipe,
        _params: Option<&ParamSnapshot>,
        _universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        self.key_bars = 0;
        Ok(())
    }
    fn on_tick(&mut self, _tick: &TickInput, _out: &mut IntentSink) {}
    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink) {
        if bar.key != key() {
            return;
        }
        self.key_bars += 1;
        if self.key_bars == 2 {
            out.push(intent(bar.key, Side::Buy));
        }
    }
    fn value_columns(&self) -> &[String] {
        &[]
    }
    fn bar_values(&self, _key: InstrumentKey, _tf: u8, _out: &mut [f64]) -> bool {
        false
    }
}

/// LF-6b review round 3, finding 1: 800 instruments with a paper position
/// release their 1 s bars in the same pass as an order finishes. Their marks
/// (more than the 768 slots the outbox used to have) must not crowd out the
/// Execute, and each instrument gets at most one mark per pass.
#[test]
fn test_regression_marks_of_many_traded_instruments_never_crowd_out_the_execute() {
    const OTHERS: u64 = 800;
    let mut s = setup(true);
    for i in 0..OTHERS {
        s.universe.push(InstrumentKey {
            security_id: 50_000 + i,
            exchange_segment: 1,
        });
    }
    let mut c =
        LiveFillChain::new(OneKeyOnce::default(), s, params(), (OPEN - 600) * NS).expect("chain");
    for t in c.traded_today.iter_mut().skip(1) {
        *t = true;
    }
    let mut cum = vec![0u32; usize::try_from(OTHERS).expect("fits") + 1];
    let mut out: Vec<ChainOutput> = Vec::new();
    let mut most_marks_in_a_pass = 0usize;
    let (from, to) = (OPEN, OPEN + 125);
    let mut sec = from;
    let mut now = from * NS;
    while now <= (to + 3) * NS {
        while sec < to && sec * NS + 300_000_000 <= now {
            for (i, cv) in cum.iter_mut().enumerate() {
                *cv += 1_000;
                let mut t = tap(sec, sec * NS + 300_000_000, rising(sec), *cv, 0);
                t.volume_delta = 1_000;
                t.first_bucket_volume_delta = 1_000;
                t.security_id = if i == 0 { 2885 } else { 50_000 + i as u64 - 1 };
                c.on_tap(&t);
            }
            sec += 1;
        }
        pass(&mut c, now);
        let mut pass_out = Vec::new();
        c.drain_outputs(|o| pass_out.push(o));
        most_marks_in_a_pass = most_marks_in_a_pass.max(marks(&pass_out));
        out.extend(pass_out);
        now += 100_000_000;
    }
    let x = executions(&out);
    assert_eq!(x.len(), 1, "the Execute must come out: {:?}", c.counters());
    assert_eq!(x[0].filled_qty, 10);
    assert_eq!(c.counters().executions_lost, 0);
    assert_eq!(c.counters().outbox_overflow, 0, "{:?}", c.counters());
    assert!(
        most_marks_in_a_pass > 768,
        "the pass carried more marks than the old outbox: {most_marks_in_a_pass}"
    );
    assert!(most_marks_in_a_pass <= usize::try_from(OTHERS).expect("fits") + 1);
}

/// LF-6b review round 3, finding 1: two seconds of the same instrument
/// released in one pass give ONE mark carrying the newer close.
#[test]
fn test_push_mark_folds_an_instruments_marks_within_a_pass() {
    let mut s = setup(true);
    s.universe.push(InstrumentKey {
        security_id: 9,
        exchange_segment: 1,
    });
    let mut c =
        LiveFillChain::new(Recorder::default(), s, params(), (OPEN - 600) * NS).expect("chain");
    c.pass_floor = 0;
    c.push_mark(0, 2885, ExchangeSegment::NseEquity, 100.0);
    c.push_mark(0, 2885, ExchangeSegment::NseEquity, 101.5);
    assert_eq!(c.outputs_waiting(), 1);
    assert_eq!(c.counters().marks_coalesced, 1);
    // A new pass never folds into an earlier pass's mark still queued.
    c.pass_floor = c.outbox.len();
    c.push_mark(0, 2885, ExchangeSegment::NseEquity, 102.0);
    let mut prices = Vec::new();
    c.drain_outputs(|o| {
        if let ChainOutput::Cmd(PaperCmd::Mark { price, .. }) = o {
            prices.push(price);
        }
    });
    assert_eq!(prices, vec![101.5, 102.0]);
}

/// LF-7: the Decision row carries the four pricing inputs the daily report
/// re-prices with (tick, lot, participation, window); the Built row and the
/// execution's later rows keep them NULL.
#[test]
fn test_decision_row_carries_pricing_inputs() {
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 120, 0), rising, 1_000);
    f.drive(&mut c, (OPEN + 120, OPEN + 125, 2), |_| 102.0, 1_000);
    let rows: Vec<&LiveOrderEvent> = f
        .out
        .iter()
        .filter_map(|o| match o {
            ChainOutput::Event(e) => Some(e.as_ref()),
            _ => None,
        })
        .collect();
    let decision = rows
        .iter()
        .find(|e| e.event == LiveOrderEventKind::Decision)
        .expect("a decision row");
    assert_eq!(decision.tick_paise, Some(5));
    assert_eq!(decision.lot_size, Some(1));
    assert_eq!(decision.participation_bps, Some(2_500));
    assert_eq!(decision.max_fill_seconds, Some(60));
    let built = rows
        .iter()
        .find(|e| e.event == LiveOrderEventKind::Built)
        .expect("a built row");
    assert_eq!(built.tick_paise, None);
    assert_eq!(built.max_fill_seconds, None);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1);
    assert_eq!(x[0].base.tick_paise, None);
    assert_eq!(x[0].base.participation_bps, None);
}

/// Runs `ticks` (IST second, raw `u32` cumulative) of one stock option
/// through the live candle fold, as the drain does, and taps every folded
/// tick into a chain whose engine records its 1 m bars. Returns the fold's
/// sealed 1 m volumes and the chain's 1 m bar volumes, by bucket open.
fn fold_and_chain_minutes(
    ticks: &[(i64, u32)],
) -> (
    std::collections::BTreeMap<i64, u64>,
    std::collections::BTreeMap<i64, u64>,
) {
    let option = InstrumentKey {
        security_id: 52_175,
        exchange_segment: 2,
    };
    let full: Vec<(i64, i64, f32, u32)> = ticks
        .iter()
        .map(|&(secs, cum)| (secs, 300_000_000, 100.0, cum))
        .collect();
    let (fold, chain) = fold_and_chain_bars(option, &full, &[]);
    let volumes = |m: std::collections::BTreeMap<i64, (u64, f64)>| {
        m.into_iter().map(|(k, (v, _))| (k, v)).collect()
    };
    (volumes(fold), volumes(chain))
}

/// 1 m bars by bucket open: (volume, close).
type MinuteBars = std::collections::BTreeMap<i64, (u64, f64)>;

/// [`fold_and_chain_minutes`] for any instrument `key` and full ticks (IST
/// second, receipt nanoseconds after that second, price, raw `u32`
/// cumulative). Returns the fold's sealed 1 m (volume, close) and the
/// chain's 1 m bar (volume, close), by bucket open. The ticks at the indices
/// in `dropped` are folded but never reach the chain (a tap ring drop): the
/// next tapped tick carries a moved `drop_seq`, as the tap does.
fn fold_and_chain_bars(
    key: InstrumentKey,
    ticks: &[(i64, i64, f32, u32)],
    dropped: &[usize],
) -> (MinuteBars, MinuteBars) {
    let (fold, chain, _) = fold_and_chain_with(key, ticks, dropped, OPEN - 600, 0);
    (fold, chain)
}

/// [`fold_and_chain_bars`] with the process (fold capture and chain) started
/// at IST second `start` (after 09:10 is a mid-session boot) and the tap's
/// loss count already at `drop_seq0` when the first tick arrives (a loss of
/// another instrument, a socket blip). Also returns the chain.
fn fold_and_chain_with(
    key: InstrumentKey,
    ticks: &[(i64, i64, f32, u32)],
    dropped: &[usize],
    start: i64,
    drop_seq0: u32,
) -> (MinuteBars, MinuteBars, LiveFillChain<Recorder>) {
    fold_and_chain_after_replay(key, &[], ticks, dropped, start, drop_seq0)
}

/// [`fold_and_chain_with`] after a boot WAL replay: the fold first re-folds
/// `replayed` (same shape as `ticks`) in replay mode, never tapped (the tap
/// sees live frames only), then hands over (`finish_replay`) as the lane
/// start does, then folds and taps `ticks` live.
fn fold_and_chain_after_replay(
    key: InstrumentKey,
    replayed: &[(i64, i64, f32, u32)],
    ticks: &[(i64, i64, f32, u32)],
    dropped: &[usize],
    start: i64,
    drop_seq0: u32,
) -> (MinuteBars, MinuteBars, LiveFillChain<Recorder>) {
    use crate::dhan_feed_stack::fold_verdict::{FoldVerdict, fold_verdict};
    use crate::dhan_feed_stack::live_fill_tap::TapVolume;
    use tickvault_common::feed::Feed as TickFeed;
    use tickvault_common::tick_types::ParsedTick;
    use tickvault_trading::candles::TfIndex;
    let mut s = setup(true);
    s.universe = vec![key];
    s.contracts.insert(
        key,
        ContractSpec {
            tick_paise: 5,
            lot_size: 1,
            symbol: "OPT".to_owned(),
        },
    );
    let mut c = LiveFillChain::new(Recorder::default(), s, params(), start * NS).expect("chain");
    let mut fold = crate::dhan_feed_stack::live_fold(64);
    fold.set_live_capture_start(u32::try_from(start).expect("fits"));
    let mut sealed = std::collections::BTreeMap::new();
    let mut f = Feed::new();
    let ist_utc = IST_OFFSET_NS_FOR_TESTS;
    let mut drop_seq = drop_seq0;
    if !replayed.is_empty() {
        fold.set_replay_mode(true);
        for &(secs, receipt_off, price, cum) in replayed {
            let tick = ParsedTick {
                security_id: key.security_id,
                exchange_segment_code: key.exchange_segment,
                last_traded_price: price,
                exchange_timestamp: u32::try_from(secs).expect("fits"),
                received_at_nanos: secs * NS + receipt_off - ist_utc,
                volume: cum,
                ..ParsedTick::default()
            };
            let _stats = fold.consume_tick(TickFeed::Dhan, &tick, None, |_, _, _, _, _| {});
        }
        let _handed = fold.finish_replay(false, |_, _, _, _, _| {});
    }
    for (n, &(secs, receipt_off, price, cum)) in ticks.iter().enumerate() {
        let receipt_ist = secs * NS + receipt_off;
        f.passes(&mut c, (secs * NS).max(OPEN * NS - NS), receipt_ist);
        let tick = ParsedTick {
            security_id: key.security_id,
            exchange_segment_code: key.exchange_segment,
            last_traded_price: price,
            exchange_timestamp: u32::try_from(secs).expect("fits"),
            received_at_nanos: receipt_ist - ist_utc,
            volume: cum,
            ..ParsedTick::default()
        };
        let stats = fold.consume_tick(TickFeed::Dhan, &tick, None, |_, _, _, tf, state| {
            if tf == TfIndex::M1 {
                sealed.insert(
                    i64::from(state.bucket_start_ist_secs),
                    (state.volume, state.close),
                );
            }
        });
        if dropped.contains(&n) {
            drop_seq = drop_seq.wrapping_add(1);
            continue;
        }
        if let FoldVerdict::Folded {
            new_trade,
            older_trade,
        } = fold_verdict(&stats, tick.received_at_nanos)
        {
            c.on_tap(&TapTick::from_parsed(
                &tick,
                None,
                drop_seq,
                new_trade,
                older_trade,
                TapVolume::from_stats(&stats),
            ));
        }
    }
    let last = ticks.last().map_or(OPEN, |t| t.0);
    f.passes(&mut c, last * NS + 400_000_000, (last + 5) * NS);
    let chain_bars = c
        .engine()
        .bars
        .iter()
        .map(|b| (b.open_ist_secs, (b.volume, b.close)))
        .collect();
    (sealed, chain_bars, c)
}

/// LF-9 review (high): an index prints two values in one exchange second.
/// The fold reads the second as an `older_trade` (same second, no new
/// cumulative, another price) but NOT a stale packet, so its stored 1 m
/// close is the later price. The chain must close on the same price; a
/// stale packet (a cumulative below the high mark) still never moves it.
#[test]
fn test_regression_same_second_index_ticks_close_where_the_fold_closes() {
    let nifty = InstrumentKey {
        security_id: 13,
        exchange_segment: 0,
    };
    let t = OPEN + 2_700;
    let ticks = [
        (t, 100_000_000, 100.0_f32, 0_u32),
        (t, 600_000_000, 101.0, 0),
        (t + 70, 300_000_000, 102.0, 0),
        (t + 130, 300_000_000, 103.0, 0),
    ];
    let (fold, chain) = fold_and_chain_bars(nifty, &ticks, &[]);
    let minute = t - t.rem_euclid(60);
    let want = fold
        .get(&minute)
        .copied()
        .expect("the fold sealed the minute");
    assert_eq!(
        want.1, 101.0,
        "the fold closes on the later price: {fold:?}"
    );
    assert_eq!(
        chain.get(&minute).copied(),
        Some(want),
        "chain {chain:?} fold {fold:?}"
    );
    // A stock whose second tick is a stale packet (cumulative below the
    // high mark): neither side moves the close.
    let stock = InstrumentKey {
        security_id: 52_175,
        exchange_segment: 2,
    };
    let ticks = [
        (t, 100_000_000, 100.0_f32, 1_000_u32),
        (t + 1, 100_000_000, 101.0, 1_200),
        (t + 2, 100_000_000, 120.0, 1_100),
        (t + 70, 300_000_000, 102.0, 1_300),
        (t + 130, 300_000_000, 103.0, 1_400),
    ];
    let (fold, chain) = fold_and_chain_bars(stock, &ticks, &[]);
    let want = fold
        .get(&minute)
        .copied()
        .expect("the fold sealed the minute");
    assert_eq!(
        want.1, 101.0,
        "a stale packet never moves the close: {fold:?}"
    );
    assert_eq!(chain.get(&minute).copied(), Some(want), "{chain:?}");
}

const IST_OFFSET_NS_FOR_TESTS: i64 = tickvault_trading::brutex_host::live_candles::IST_OFFSET_NS;

/// LF-9 findings 8, 9 and 10: every chain 1 m bar carries the volume of the
/// stored candle of the same minute, for the opening bar (the day's first
/// trade, which the chain used to swallow as its baseline), across a `u32`
/// cumulative wrap (which the chain used to read as a fall, adding 0 for the
/// rest of the day) and across a vendor counter restart.
#[test]
fn test_regression_chain_bar_volume_equals_the_fold_bar_volume() {
    // An instrument first seen ten minutes after the open: its first trade
    // only seeds (the fold's own rule), on both sides.
    let b = OPEN + 600;
    let cases: [(&str, i64, Vec<(i64, u32)>); 3] = [
        (
            "opening bar",
            OPEN,
            vec![
                (OPEN, 1_000),
                (OPEN + 30, 1_400),
                (OPEN + 70, 1_500),
                (OPEN + 125, 1_600),
            ],
        ),
        (
            "u32 wrap",
            b,
            vec![
                (b, 4_294_967_000),
                (b + 20, 4_294_967_200),
                (b + 40, 100),
                (b + 65, 300),
                (b + 121, 400),
            ],
        ),
        (
            "counter restart",
            b,
            vec![
                (b, 3_000_000_000),
                (b + 20, 3_000_000_100),
                (b + 40, 1_000),
                (b + 50, 1_200),
                (b + 70, 1_300),
                (b + 125, 1_400),
            ],
        ),
    ];
    for (name, start, ticks) in cases {
        let (fold, chain) = fold_and_chain_minutes(&ticks);
        for minute in [start, start + 60] {
            let want = fold.get(&minute).copied();
            assert!(want.is_some(), "{name}: the fold sealed {minute}: {fold:?}");
            assert_eq!(
                chain.get(&minute).copied(),
                want,
                "{name}: minute {}: fold {fold:?} chain {chain:?}",
                minute - OPEN
            );
        }
        if name == "opening bar" {
            assert_eq!(
                fold.get(&OPEN),
                Some(&1_400),
                "the first trade's own volume"
            );
        }
        if name == "u32 wrap" {
            assert_eq!(fold.get(&b), Some(&396), "the wrap counts forward");
        }
    }
}

/// LF-9 review: tapped ticks the tap ring dropped after the fold counted
/// them no longer leave the chain's bars short for the rest of the day: the
/// next tick of the instrument carries their volume, so the chain's day total
/// equals the fold's (the minute a dropped tick's volume lands in may differ).
#[test]
fn test_regression_dropped_tap_ticks_keep_the_chain_day_volume_whole() {
    let option = InstrumentKey {
        security_id: 52_175,
        exchange_segment: 2,
    };
    let b = OPEN + 600;
    let ticks = [
        (b, 300_000_000, 100.0_f32, 10_000_u32),
        (b + 10, 300_000_000, 100.0, 10_500),
        (b + 20, 300_000_000, 100.0, 12_000),
        (b + 30, 300_000_000, 100.0, 15_000),
        (b + 40, 300_000_000, 100.0, 15_100),
        (b + 70, 300_000_000, 100.0, 15_400),
        (b + 80, 300_000_000, 100.0, 16_000),
        (b + 130, 300_000_000, 100.0, 16_100),
        (b + 190, 300_000_000, 100.0, 16_200),
    ];
    // Ticks 2 and 3 (4,500 shares) and tick 6 (600 shares) never reach the
    // chain.
    let (fold, chain) = fold_and_chain_bars(option, &ticks, &[2, 3, 6]);
    let total = |m: &std::collections::BTreeMap<i64, (u64, f64)>| {
        m.iter()
            .filter(|(k, _)| **k < b + 180)
            .map(|(_, v)| v.0)
            .sum::<u64>()
    };
    assert_eq!(total(&fold), 6_100, "{fold:?}");
    assert_eq!(total(&chain), total(&fold), "chain {chain:?} fold {fold:?}");
}

/// LF-9 review: the thread's own steps (not the chain methods alone) apply
/// a position report from the runtime and take back an Execute the command
/// channel refused, so a later edit dropping either loop breaks this test.
#[test]
fn test_regression_thread_steps_apply_reports_and_forget_unsent() {
    use crate::live_fill::{SendDrops, apply_position_reports, forward_outputs};
    use tickvault_core::websocket::frame_ring::frame_ring;
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 125, 66), rising, 1_000);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1);
    assert_eq!(c.net_shares[0], 10, "counted while in flight");
    // The runtime refused it: its report, through the thread's step.
    let (pos_tx, mut pos_rx) = frame_ring::<PositionReport>(4);
    pos_rx.set_busy_polling(true);
    assert!(
        pos_tx
            .try_send(crate::live_fill::paper_rows::position_report(&x[0], 0))
            .is_ok()
    );
    apply_position_reports(&mut c, &mut pos_rx);
    assert_eq!(c.counters().position_reports, 1);
    assert_eq!(c.net_shares[0], 0);
    // The same Execute again, now refused by a full command channel: the
    // thread's step takes its shares back.
    c.net_shares[0] = 10;
    c.inflight[0] = 10;
    c.push_out(ChainOutput::Cmd(PaperCmd::Execute(Box::new(x[0].clone()))));
    let (cmd_tx, _cmd_rx) = frame_ring::<PaperCmd>(1);
    assert!(
        cmd_tx
            .try_send(PaperCmd::Mark {
                security_id: 1,
                segment: tickvault_common::types::ExchangeSegment::NseEquity,
                price: 1.0,
            })
            .is_ok()
    );
    let (ev_tx, _ev_rx) = tokio::sync::mpsc::channel(8);
    let mut drops = SendDrops::default();
    let mut unsent = Vec::with_capacity(4);
    forward_outputs(&mut c, &cmd_tx, &ev_tx, &mut drops, &mut unsent);
    assert_eq!(drops.cmds, 1);
    assert_eq!(c.counters().executes_unsent, 1);
    assert_eq!((c.net_shares[0], c.inflight[0]), (0, 0));
    assert!(unsent.is_empty());
}

/// LF-9 review: an exit decided while its entry is still held (waiting for
/// volume) is sized against the position that entry opens, not refused
/// `exit_without_position` with the entry then filling and never closed.
#[test]
fn test_regression_an_exit_decided_while_its_entry_is_held_is_placed() {
    let engine = Recorder {
        entry_then_exit: true,
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    let mut f = Feed::new();
    // The 09:15 candle asks for Buy 10 (decided 09:16:02.5; fill seconds
    // 09:16:00 to 09:16:59). The 09:16 minute trades nothing until 09:16:59,
    // so the entry (covered there) is still held, waiting for 09:17:00 to be
    // final, when the 09:16 candle asks for the exit (09:17:01.0).
    f.drive(&mut c, (OPEN, OPEN + 60, 0), |_| 100.0, 1_000);
    f.drive(&mut c, (OPEN + 60, OPEN + 119, 0), |_| 100.0, 0);
    f.drive(&mut c, (OPEN + 119, OPEN + 200, 5), |_| 100.0, 1_000);
    let ev = events(&f.out);
    assert!(
        !ev.iter()
            .any(|e| e.2.as_deref() == Some("exit_without_position")),
        "the exit is not refused: {ev:?}"
    );
    let x = executions(&f.out);
    assert_eq!(x.len(), 2, "the entry and its exit: {ev:?}");
    assert_eq!(x[0].filled_qty, 10, "the entry filled: {x:?}");
    assert!(x[1].exit);
    assert_eq!(c.net_shares[0], 0, "flat after the exit: {x:?}");
}

/// LF-9 finding 2: (a) an exit decided while an earlier exit is held is
/// held too, not refused (LF-9 review finding 7: the reservation that
/// refused it left a short first exit's remainder open); the held book
/// finishes it after the first, and the runtime clamps it against what the
/// first left (see `test_regression_a_short_first_exit_is_completed_by_the_overlapping_one`);
/// (b) the runtime's position report replaces the chain's own count, so an
/// entry the runtime refused (or an exit it cut or gave up) no longer leaves
/// the chain sizing later exits against a position the runtime does not hold.
#[test]
fn test_regression_overlapping_exits_on_position_report_and_forget_unsent_resync_the_position() {
    // (a) Long 10 (as the runtime reports it); exits of 10 on two
    // consecutive candles: the second, decided while the first is held, is
    // held as well.
    let engine = Recorder {
        emit_all: true,
        exits: true,
        side: Some(Side::Sell),
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 2885,
        segment: 1,
        expected_shares: 0,
        runtime_net_shares: 10,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    assert_eq!(c.counters().position_resyncs, 1);
    let mut f = Feed::new();
    // The 09:15 and 09:16 candles each ask for an exit; the first is still
    // held (its window runs past 09:17:01) when the second is decided.
    f.drive(&mut c, (OPEN, OPEN + 120, 1), rising, 1);
    let ev = events(&f.out);
    // No Reject row at all, under any reason (LF-9 review, third pass: the
    // `exit_already_held` reason this asserted against no longer exists, so
    // that check could never fail).
    assert!(
        !ev.iter().any(|e| e.0 == LiveOrderEventKind::Reject),
        "the overlapping exit is not refused: {ev:?}"
    );
    assert_eq!(c.counters().held, 2, "both exits were held: {ev:?}");
    // (b) The runtime refused an entry the chain counted: its report puts
    // the chain back on the runtime's (flat) position.
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 125, 66), rising, 1_000);
    let x = executions(&f.out);
    assert_eq!(x.len(), 1, "one entry went to the runtime");
    assert_eq!(x[0].filled_qty, 10);
    assert_eq!(c.net_shares[0], 10, "counted while in flight");
    let refused = crate::live_fill::paper_rows::position_report(&x[0], 0);
    c.on_position_report(&refused);
    assert_eq!(c.net_shares[0], 0, "the runtime booked nothing");
    assert_eq!(c.inflight[0], 0);
    // An Execute the command channel refused is taken back too.
    let mut c = chain(emitting(), true);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 125, 66), rising, 1_000);
    let x = executions(&f.out);
    assert_eq!(c.net_shares[0], 10);
    c.forget_unsent(x[0].security_id, x[0].segment.binary_code(), 10);
    assert_eq!((c.net_shares[0], c.inflight[0]), (0, 0));
    assert_eq!(c.counters().executes_unsent, 1);
}

/// LF-9 review, finding 7: a held exit fills SHORT (5 of 10 on a thin
/// minute) while a second exit is decided over it. The second is no longer
/// refused (`exit_already_held` left the other 5 open until the daily
/// reset): it is held, finishes after the first, and the runtime clamps it
/// against what the first left, so the paper position ends flat.
#[test]
fn test_regression_a_short_first_exit_is_completed_by_the_overlapping_one() {
    use crate::live_fill::paper_rows::{clamp_exit, position_report};
    let engine = Recorder {
        emit_all: true,
        exits: true,
        side: Some(Side::Sell),
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    let mut runtime: i64 = 10;
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 2885,
        segment: 1,
        expected_shares: 0,
        runtime_net_shares: runtime,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    let mut f = Feed::new();
    // The 09:15 candle's exit fills 1 share a second for 5 seconds of its
    // 09:16 window, then nothing: 5 of 10. The 09:16 candle's exit (decided
    // at 09:17:01 while the first is still held) fills on 09:17.
    f.drive(&mut c, (OPEN, OPEN + 60, 0), |_| 100.0, 1_000);
    f.drive(&mut c, (OPEN + 60, OPEN + 65, 0), |_| 100.0, 4);
    f.drive(&mut c, (OPEN + 65, OPEN + 120, 0), |_| 100.0, 0);
    f.drive(&mut c, (OPEN + 120, OPEN + 260, 70), |_| 100.0, 1_000);
    let ev = events(&f.out);
    // Both exits were held, under no Reject of any reason (LF-9 review,
    // third pass: the `exit_already_held` reason this asserted against no
    // longer exists). Later candles' exits find no position left and are
    // refused `exit_without_position`, which is expected.
    let kinds: Vec<LiveOrderEventKind> = ev.iter().take(4).map(|e| e.0).collect();
    assert_eq!(
        kinds,
        vec![
            LiveOrderEventKind::Decision,
            LiveOrderEventKind::Built,
            LiveOrderEventKind::Decision,
            LiveOrderEventKind::Built,
        ],
        "{ev:?}"
    );
    // The runtime, in the order the Executes were sent.
    let x = executions(&f.out);
    assert_eq!(x.len(), 2, "both exits reached the runtime: {ev:?}");
    assert_eq!(x[0].filled_qty, 5, "the first exit filled short: {x:?}");
    for e in &x {
        assert!(e.exit);
        let held = i32::try_from(runtime).expect("fits");
        let booked = clamp_exit(held, e).map_or(0, |cut| cut.filled_qty);
        runtime -= booked;
        c.on_position_report(&position_report(e, i32::try_from(runtime).expect("fits")));
    }
    assert_eq!(runtime, 0, "the second exit closed what the first left");
    assert_eq!(c.net_shares[0], 0);
}

/// LF-9 review, finding 3: volume of a tapped tick the tap ring dropped is
/// never added to a later bar outside every tainted stretch. An illiquid
/// instrument's dropped tick (300 shares, the fold credited them to its own
/// minute) is followed by its next trade ten minutes later, on a bar no
/// taint covers: that bar carries only its own 20 shares (as the stored
/// candle does), the 300 are counted as discarded, and the instrument's day
/// volume is marked unknown, so its orders are refused for the day.
#[test]
fn test_regression_dropped_volume_never_lands_on_an_untainted_bar() {
    let mut c = chain(Recorder::default(), true);
    let carry = OPEN + 1_200;
    let mut drop_seq = 0u32;
    for s in OPEN + 590..=carry + 70 {
        if s == OPEN + 610 {
            // The instrument's tick at this second (cum 10,300) was dropped
            // by the tap ring after the fold counted it.
            drop_seq = 1;
            c.note_tap_loss(1);
        }
        // Another instrument keeps the stream alive (no feed gap).
        let mut other = tap(s, s * NS + 300_000_000, 50.0, 0, drop_seq);
        other.security_id = 999;
        c.on_tap(&other);
        let mut t = None;
        if s == OPEN + 600 {
            t = Some((10_000, 10_000));
        } else if s == carry {
            t = Some((10_320, 20));
        }
        if let Some((cum, delta)) = t {
            let mut k = tap(s, s * NS + 300_000_000, 100.0, cum, drop_seq);
            k.volume_delta = delta;
            k.first_bucket_volume_delta = delta;
            c.on_tap(&k);
        }
        pass(&mut c, s * NS + 400_000_000);
        c.drain_outputs(|_| {});
    }
    assert_eq!(c.counters().missed_volume_discarded, 300);
    assert!(c.volume_unknown[0], "the day volume is unknown");
    let bar = c
        .engine()
        .bars
        .iter()
        .find(|b| b.open_ist_secs == carry)
        .expect("the carry minute was released");
    assert_eq!(bar.volume, 20, "the stored candle's volume, not 320");
}

/// LF-9 review, finding 9: an instrument whose FIRST tapped tick comes after
/// the tap lost ticks the same day, and whose fold delta is not its whole
/// cumulative, may have lost volume the chain cannot place (a dropped first
/// tick has nothing to difference against): its day volume is marked unknown
/// and its orders are refused `day_volume_unknown`. With no loss, or with
/// the fold crediting the whole cumulative (a pre-market boot's first
/// trade), nothing is marked.
#[test]
fn test_regression_first_tapped_tick_after_a_loss_marks_the_day_volume_unknown() {
    for (drop_seq, cum0, flagged) in [(1u32, 5_000u32, true), (0, 5_000, false), (1, 0, false)] {
        let mut c = chain(emitting(), true);
        let mut f = Feed::new();
        f.cum = cum0;
        f.drop_seq = drop_seq;
        f.drive(&mut c, (OPEN, OPEN + 240, 66), rising, 1_000);
        let case = format!("drop_seq={drop_seq} cum0={cum0}");
        assert_eq!(c.volume_unknown[0], flagged, "{case}");
        assert_eq!(
            c.counters().volume_unknown_marked,
            u64::from(flagged),
            "{case}"
        );
        let refused = events(&f.out)
            .iter()
            .any(|e| e.2.as_deref() == Some(REASON_DAY_VOLUME_UNKNOWN));
        assert_eq!(refused, flagged, "{case}: {:?}", events(&f.out));
    }
}

/// Quote 69 row 14 (2026-12-25): the same first tapped tick after a loss, but
/// the loss was seen before 09:15:00, when nothing had been tapped yet: the
/// day's volume is known. A loss first counted by the last pass before the
/// open is not proven early, so it still counts, and a clock that steps back
/// before 09:15 never forgives a session loss.
#[test]
fn test_regression_judge_losses_before_open_keeps_the_day_volume_known() {
    let step = 100_000_000;
    let run = |loss_at: i64, back: bool| {
        let mut c = chain(emitting(), true);
        let mut now = (OPEN - 60) * NS;
        while now < OPEN * NS {
            if now == loss_at {
                c.note_tap_loss(1);
            }
            pass(&mut c, now);
            now += step;
        }
        if back {
            pass(&mut c, OPEN * NS);
            c.note_tap_loss(1);
            for i in 1..4 {
                pass(&mut c, OPEN * NS - i * NS);
            }
        }
        let mut f = Feed::new();
        f.cum = 5_000;
        f.drop_seq = 1;
        f.drive(&mut c, (OPEN, OPEN + 240, 66), rising, 1_000);
        c.volume_unknown[0]
    };
    assert!(!run((OPEN - 50) * NS, false), "seen at 09:14:10");
    assert!(!run(OPEN * NS - 2 * step, false), "seen a pass earlier");
    assert!(run(OPEN * NS - step, false), "not proven early");
    assert!(run(i64::MAX, false), "seen after the open");
    assert!(run(i64::MAX, true), "a step back forgives nothing");
}

/// The same row: a session candle the release queue lost is a session loss,
/// also when no pass has reached 09:15:00 yet; a stretch that began before
/// the open, with no loss counted, is not.
#[test]
fn test_regression_a_lost_session_candle_counts_before_the_first_open_pass() {
    use crate::live_fill::warm_gate::REASON_STATE_DIRTY;
    for (lo, refused) in [(OPEN - 300, None), (OPEN, Some(REASON_STATE_DIRTY))] {
        let mut c = chain(emitting(), true).with_warm_gate(false, true);
        pass(&mut c, (OPEN - 60) * NS);
        c.taints.add(lo, OPEN + 59, TaintReason::TickDropped);
        pass(&mut c, OPEN * NS);
        assert_eq!(c.warm.entry_refusal(0), refused);
    }
}

/// LF-9 review (second pass), the high finding: a day-long
/// `day_volume_unknown` mark refuses only NEW risk. A paper long booked before
/// the instrument was marked is still closed by the strategy's exit (it was
/// refused for the rest of the day, so the position stayed open until the
/// daily reset); an entry on the same instrument is still refused.
#[test]
fn test_regression_a_day_volume_unknown_mark_still_lets_an_exit_out() {
    let engine = Recorder {
        emit_all: true,
        exits: true,
        side: Some(Side::Sell),
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 2885,
        segment: 1,
        expected_shares: 0,
        runtime_net_shares: 10,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    c.mark_volume_unknown(0);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 130, 66), rising, 1_000);
    let ev = events(&f.out);
    assert!(
        !ev.iter()
            .any(|e| e.2.as_deref() == Some(REASON_DAY_VOLUME_UNKNOWN)),
        "an exit is never refused for the mark: {ev:?}"
    );
    let x = executions(&f.out);
    assert!(!x.is_empty(), "the exit was sent: {ev:?}");
    assert!(x.iter().all(|e| e.exit), "{x:?}");
    assert_eq!(c.net_shares[0], 0, "the long is closed: {x:?}");
    // An entry on a marked instrument is still refused.
    let mut c = chain(emitting(), true);
    c.mark_volume_unknown(0);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 130, 66), rising, 1_000);
    assert!(executions(&f.out).is_empty());
    assert!(
        events(&f.out)
            .iter()
            .any(|e| e.2.as_deref() == Some(REASON_DAY_VOLUME_UNKNOWN)),
        "{:?}",
        events(&f.out)
    );
}

/// LF-9 review, third pass: a mid-session boot re-folds the WAL tail, which
/// seeds the fold's slot of every instrument that traded there, so the
/// instrument's first LIVE tick is not the seed but the tick that ends the
/// replay gap (delta 0, `fold_seed` false). After a tap loss of another
/// instrument (`drop_seq` moved) it was marked `day_volume_unknown` and every
/// entry on it refused for the day, although the fold credited no earlier
/// live tick of it. It now carries `fold_gap_reseed` and is not marked. A
/// later tick whose own volume the tap dropped is still found (the bars stay
/// at or below the stored candles).
#[test]
fn test_regression_a_replay_gap_tick_after_a_loss_is_never_marked_unknown() {
    use crate::dhan_feed_stack::live_fill_tap::TapVolume;
    use tickvault_common::feed::Feed as TickFeed;
    use tickvault_common::tick_types::ParsedTick;
    let option = InstrumentKey {
        security_id: 52_175,
        exchange_segment: 2,
    };
    let r = 300_000_000;
    let mid = OPEN + 3_600;
    // The previous process's tail, re-folded by the boot replay.
    let replayed = vec![
        (mid - 90, r, 99.5_f32, 49_000_u32),
        (mid - 40, r, 99.8, 49_600),
    ];
    let live = vec![
        (mid + 100, r, 100.0_f32, 50_000_u32),
        (mid + 110, r, 100.5, 50_500),
        (mid + 170, r, 101.0, 51_000),
        (mid + 240, r, 101.5, 51_500),
    ];
    // The fold's own reading of the first live tick: a gap end, not a seed.
    let mut fold = crate::dhan_feed_stack::live_fold(64);
    fold.set_live_capture_start(u32::try_from(mid).expect("fits"));
    fold.set_replay_mode(true);
    let parsed = |(secs, off, price, cum): (i64, i64, f32, u32)| ParsedTick {
        security_id: option.security_id,
        exchange_segment_code: option.exchange_segment,
        last_traded_price: price,
        exchange_timestamp: u32::try_from(secs).expect("fits"),
        received_at_nanos: secs * NS + off - IST_OFFSET_NS_FOR_TESTS,
        volume: cum,
        ..ParsedTick::default()
    };
    for t in &replayed {
        let _s = fold.consume_tick(TickFeed::Dhan, &parsed(*t), None, |_, _, _, _, _| {});
    }
    let _handed = fold.finish_replay(false, |_, _, _, _, _| {});
    let stats = fold.consume_tick(TickFeed::Dhan, &parsed(live[0]), None, |_, _, _, _, _| {});
    let v = TapVolume::from_stats(&stats);
    assert_eq!(v.delta, 0, "{stats:?}");
    assert!(
        !v.seed,
        "the replay seeded the slot, not this tick: {stats:?}"
    );
    assert!(
        v.gap_reseed,
        "the first live tick ends the replay gap: {stats:?}"
    );
    // Through the chain, with another instrument's loss already counted.
    let (fold_bars, chain_bars, c) =
        fold_and_chain_after_replay(option, &replayed, &live, &[], mid, 3);
    assert!(!c.volume_unknown[0], "a replay gap end is never marked");
    assert_eq!(c.counters().volume_unknown_marked, 0);
    for (open, (v, _)) in &chain_bars {
        if let Some((stored, _)) = fold_bars.get(open) {
            assert!(v <= stored, "chain {chain_bars:?} fold {fold_bars:?}");
        }
    }
    // The gap end itself dropped by the tap: the next tapped tick is neither
    // a seed nor a gap end, so the loss is still marked (refuse more, never
    // fewer).
    let (_, _, c) = fold_and_chain_after_replay(option, &replayed, &live, &[0], mid, 3);
    assert!(
        c.volume_unknown[0],
        "a tick after a dropped gap end is marked"
    );
}

/// LF-9 review (second pass): a first tapped tick that is the fold's own
/// SEED is never marked `day_volume_unknown`, whatever loss came before it:
/// the fold credited nothing earlier, so nothing can be missing. Driven
/// through the real fold: (a) a cash equity's 09:15 first trade after a
/// pre-open auction (its first bucket opens on the auction volume, so its
/// delta is below the cumulative), (b) the same with no pre-open packet,
/// (c) a mid-session boot's first trade (delta 0). (d) A mid-session boot
/// whose real seed tick the tap dropped is still marked, and (e) so is an
/// equity whose seed tick was dropped. In every case the chain's bars never
/// carry more volume than the stored candles.
#[test]
fn test_regression_a_seed_tick_after_a_loss_is_never_marked_unknown() {
    let equity = InstrumentKey {
        security_id: 2885,
        exchange_segment: 1,
    };
    let option = InstrumentKey {
        security_id: 52_175,
        exchange_segment: 2,
    };
    let r = 300_000_000;
    let pre_open = vec![
        (OPEN - 420, r, 100.0_f32, 100_000_u32),
        (OPEN, r, 100.0, 120_000),
        (OPEN + 10, r, 100.5, 121_000),
        (OPEN + 70, r, 101.0, 122_000),
    ];
    let no_pre_open = pre_open[1..].to_vec();
    let mid = OPEN + 3_600;
    let mid_ticks = vec![
        (mid + 100, r, 100.0_f32, 50_000_u32),
        (mid + 110, r, 100.5, 50_500),
        (mid + 170, r, 101.0, 51_000),
        (mid + 240, r, 101.5, 51_500),
    ];
    type Case = (
        &'static str,
        InstrumentKey,
        Vec<(i64, i64, f32, u32)>,
        Vec<usize>,
        i64,
        bool,
    );
    let cases: [Case; 5] = [
        (
            "equity after auction",
            equity,
            pre_open.clone(),
            vec![],
            OPEN - 600,
            false,
        ),
        (
            "equity, no pre-open",
            equity,
            no_pre_open,
            vec![],
            OPEN - 600,
            false,
        ),
        (
            "mid-session seed",
            option,
            mid_ticks.clone(),
            vec![],
            mid,
            false,
        ),
        (
            "mid-session seed dropped",
            option,
            mid_ticks,
            vec![0],
            mid,
            true,
        ),
        (
            "equity seed dropped",
            equity,
            pre_open,
            vec![1],
            OPEN - 600,
            true,
        ),
    ];
    for (name, key, ticks, dropped, start, flagged) in cases {
        let (fold, chain, c) = fold_and_chain_with(key, &ticks, &dropped, start, 3);
        assert_eq!(c.volume_unknown[0], flagged, "{name}");
        // A mid-session boot's first bars are withheld by the fold (partial)
        // and refused by the chain's start taint; compare the stored ones.
        for (open, (v, _)) in &chain {
            if let Some((stored, _)) = fold.get(open) {
                assert!(v <= stored, "{name}: chain {chain:?} fold {fold:?}");
            }
        }
        assert!(!fold.is_empty(), "{name}: the fold stored bars: {fold:?}");
        if !flagged {
            assert_eq!(c.counters().volume_unknown_marked, 0, "{name}");
        }
    }
}

/// LF-9 review (second pass): the tap ring drops the very tick on which the
/// fold re-anchored a vendor counter restart. The chain never saw its
/// `cumulative_restarted`, so it added the opening tick of each frame's next
/// bar where the fold adds nothing, and its bar read MORE volume than the
/// stored candle while outside the drop taint. The next tapped tick (below
/// the last tapped cumulative, after a loss, not stale) now carries the
/// restart, and the instrument's day volume is marked unknown.
#[test]
fn test_regression_a_dropped_counter_restart_tick_never_lengthens_a_chain_bar() {
    let option = InstrumentKey {
        security_id: 52_175,
        exchange_segment: 2,
    };
    let b = OPEN + 600;
    let r = 300_000_000;
    let ticks = [
        (b, r, 100.0_f32, 3_000_000_000_u32),
        (b + 20, r, 100.0, 3_000_000_100),
        (b + 40, r, 100.0, 1_000), // the restart; the tap drops it
        (b + 50, r, 100.0, 1_200),
        (b + 70, r, 100.0, 1_300),
        (b + 125, r, 100.0, 1_400),
        (b + 185, r, 100.0, 1_500),
    ];
    let (fold, chain, c) = fold_and_chain_with(option, &ticks, &[2], OPEN - 600, 0);
    assert!(c.volume_unknown[0], "the day volume is unknown");
    assert_eq!(
        c.counters().dropped_tick_restarts,
        1,
        "the restart is carried"
    );
    let next = b + 60;
    assert_eq!(
        chain.get(&next).map(|v| v.0),
        fold.get(&next).map(|v| v.0),
        "chain {chain:?} fold {fold:?}"
    );
    for (open, (v, _)) in &chain {
        let stored = fold.get(open).map_or(0, |x| x.0);
        assert!(*v <= stored, "chain {chain:?} fold {fold:?}");
    }
}

/// LF-9 review, finding 5: a day roll onto yesterday's setup leaves the
/// chain deciding nothing, and the thread's own pass step now sets the
/// engine-configured gauge to 0 at that edge (it read 1 all day before).
/// Local `/metrics` only.
#[test]
fn test_regression_a_stale_setup_day_roll_sets_the_engine_gauge_to_zero_note_inert() {
    use crate::live_fill::{CounterPublisher, ENGINE_CONFIGURED_GAUGE, pass_step};
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        let mut c = chain(Recorder::default(), true);
        metrics::gauge!(ENGINE_CONFIGURED_GAUGE).set(1.0);
        let mut p = CounterPublisher::new(c.counters(), c.taints_added());
        let now = OPEN * NS;
        pass_step(&mut c, &mut p, now, now - DAY * NS, false).expect("pass");
        let r = handle.render();
        assert!(r.contains("tv_live_fill_engine_configured 1"), "{r}");
        let next = now + 86_400 * NS;
        pass_step(&mut c, &mut p, next, next - DAY * NS, false).expect("roll");
        assert!(c.awaiting_day_setup());
        let r = handle.render();
        assert!(r.contains("tv_live_fill_engine_configured 0"), "{r}");
    });
}

/// LF-9 hardening: a `u32` wrap of the vendor cumulative on a TAPPED tick,
/// right after the tap's global loss count moved (a loss of ANOTHER
/// instrument, a shed, a socket mask change), is a wrap the fold counts
/// forward exactly, not a counter restart on a dropped tick. The chain reads
/// it by the fold's own wrap rule: nothing is marked `day_volume_unknown`
/// and every 1 m bar carries the fold's volume (60 ticks of 100). Before,
/// the fall read as a dropped restart: the instrument's day volume was
/// marked unknown, and its every order refused for the day.
#[test]
fn test_regression_u32_wrap_after_a_global_loss_is_not_a_dropped_restart() {
    let mut c = chain(Recorder::default(), true);
    let cum0 = u32::MAX - 5_049;
    let mut wrap_seq_seen = false;
    for i in 0..180u32 {
        let s = OPEN + i64::from(i);
        let cum = cum0.wrapping_add(i * 100);
        // The loss count moves on the wrap tick itself (another
        // instrument's tick was dropped just before it).
        let drop_seq = u32::from(i >= 51);
        if i == 51 {
            assert!(cum < cum0, "this tick wraps");
            wrap_seq_seen = true;
        }
        let mut t = tap(s, s * NS + 300_000_000, 100.0, cum, drop_seq);
        t.volume_delta = 100;
        t.first_bucket_volume_delta = 100;
        c.on_tap(&t);
        pass(&mut c, s * NS + 400_000_000);
        c.drain_outputs(|_| {});
    }
    pass(&mut c, (OPEN + 185) * NS);
    c.drain_outputs(|_| {});
    assert!(wrap_seq_seen);
    assert!(!c.volume_unknown[0], "a wrap is not a dropped restart");
    assert_eq!(c.counters().volume_unknown_marked, 0);
    for open in [OPEN, OPEN + 60, OPEN + 120] {
        let bar = c
            .engine()
            .bars
            .iter()
            .find(|b| b.open_ist_secs == open)
            .expect("minute released");
        assert_eq!(bar.volume, 6_000, "minute at {open}");
    }
}

/// The chain's wrap rule is the fold's: a fall from the top `2^28` of the
/// `u32` range into the bottom `2^28` counts forward; any other fall is a
/// restart (`None`).
#[test]
fn test_forward_cumulative_reads_a_wrap_as_the_fold_does() {
    assert_eq!(forward_cumulative(10, 25), Some(15));
    assert_eq!(forward_cumulative(7, 7), Some(0));
    assert_eq!(forward_cumulative(u32::MAX - 49, 50), Some(100));
    // A restart from mid-range: not a wrap.
    assert_eq!(forward_cumulative(10_000_000, 50), None);
    // Just outside each window: not a wrap.
    let top = u32::try_from(CUMULATIVE_WRAP_SPAN - CUMULATIVE_WRAP_WINDOW).expect("fits");
    let bottom = u32::try_from(CUMULATIVE_WRAP_WINDOW).expect("fits");
    assert_eq!(forward_cumulative(top - 1, 0), None);
    assert_eq!(forward_cumulative(top, bottom), None);
    assert_eq!(
        forward_cumulative(top, bottom - 1),
        Some(u64::from(bottom - 1) + u64::from(u32::MAX - top) + 1)
    );
}

/// LF-9 hardening (finding 12, midnight edge): the chain's setup day is the
/// day the setup was CHECKED for (`ChainSetup::trading_day`), never the day
/// of the clock the chain is started on. A setup checked at 23:59:59.999 IST
/// for day D-1 and a chain started at 00:00:00.000 on D (an evening-drain
/// restart crossing midnight) stays inert on D: no candle reaches the
/// engine and no order is held. The same setup started at 23:59:59.999 and
/// rolled over by a pass at 00:00:00.000 is inert too. Before, a chain
/// started just past midnight stamped yesterday's setup as today's and
/// decided the whole day on yesterday's universe, lot and tick sizes.
#[test]
fn test_regression_a_setup_checked_before_midnight_is_never_todays_setup() {
    let next_midnight = DAY + 86_400;
    // Started at D 00:00:00.000 on a setup for D-1.
    let c =
        LiveFillChain::new(emitting(), setup(true), params(), next_midnight * NS).expect("chain");
    assert_eq!(c.day(), DAY / 86_400 + 1);
    assert!(c.awaiting_day_setup(), "yesterday's setup at once");
    let mut c = c;
    let open2 = OPEN + 86_400;
    let mut f = Feed::new();
    f.drive(&mut c, (open2, open2 + 180, 2), rising_at(open2), 10);
    assert!(c.engine().bars.is_empty(), "no candle reaches the engine");
    assert!(c.counters().bars_unfed_stale_setup > 0);
    assert_eq!(c.held_orders(), 0);
    assert!(executions(&f.out).is_empty());
    // Started at D-1 23:59:59.999, rolled over by a pass at D 00:00:00.000.
    let mut c = LiveFillChain::new(
        emitting(),
        setup(true),
        params(),
        next_midnight * NS - 1_000_000,
    )
    .expect("chain");
    assert!(!c.awaiting_day_setup(), "still D-1");
    pass(&mut c, next_midnight * NS);
    assert!(c.awaiting_day_setup(), "the roll leaves it inert");
    let mut f = Feed::new();
    f.drive(&mut c, (open2, open2 + 180, 2), rising_at(open2), 10);
    assert!(c.engine().bars.is_empty());
    assert_eq!(c.held_orders(), 0);
    assert!(executions(&f.out).is_empty());
    // A setup checked for D decides on D.
    let mut today = setup(true);
    today.trading_day = DAY / 86_400 + 1;
    let mut c = LiveFillChain::new(emitting(), today, params(), next_midnight * NS).expect("chain");
    assert!(!c.awaiting_day_setup());
    let mut f = Feed::new();
    f.drive(&mut c, (open2, open2 + 120, 1), rising_at(open2), 1);
    assert_eq!(c.held_orders(), 1, "decides on today's setup");
}

/// [`rising`] for a session opening at `open`.
fn rising_at(open: i64) -> impl Fn(i64) -> f32 {
    move |s| if s < open + 60 { 100.0 } else { 101.0 }
}

/// Audit 2026-11-14, finding 2: runs one instrument through a vendor counter
/// restart that the tap DID deliver (the fold flags it `stale_packet` and
/// `cumulative_restarted` together), then moves the tap's global loss count
/// at `loss_at` (another instrument's loss: this one loses no tick). Returns
/// each released 1 m bar's (open, volume) and the chain. TEST DOUBLE ticks.
fn run_tapped_restart(
    loss_at: Option<u32>,
    stale_at: Option<u32>,
) -> (Vec<(i64, u64)>, LiveFillChain<Recorder>) {
    let mut c = chain(Recorder::default(), true);
    let mut cum: u32 = 3_000_000_000;
    let mut high = cum;
    for i in 0..180u32 {
        let s = OPEN + i64::from(i);
        let drop_seq = u32::from(loss_at.is_some_and(|l| i >= l));
        let mut t = tap(s, s * NS + 300_000_000, 100.0, cum, drop_seq);
        t.volume_delta = 100;
        t.first_bucket_volume_delta = 100;
        if i == 30 {
            // The restart: below the high mark, so the fold also reads it
            // stale; its own delta is lost to the re-anchor.
            cum = 1_000;
            high = cum;
            t.cum_volume = cum;
            t.volume_delta = 0;
            t.first_bucket_volume_delta = 0;
            t.cumulative_restarted = true;
            t.stale_packet = true;
        } else if stale_at == Some(i) {
            // A true stale packet: a little below the high mark, no credit.
            t.cum_volume = high - 50;
            t.volume_delta = 0;
            t.first_bucket_volume_delta = 0;
            t.stale_packet = true;
            t.new_trade = false;
            t.older_trade = true;
        } else if i > 0 {
            cum += 100;
            high = cum;
            t.cum_volume = cum;
        }
        c.on_tap(&t);
        pass(&mut c, s * NS + 400_000_000);
        c.drain_outputs(|_| {});
    }
    pass(&mut c, (OPEN + 185) * NS);
    c.drain_outputs(|_| {});
    let bars = c
        .engine()
        .bars
        .iter()
        .map(|b| (b.open_ist_secs, b.volume))
        .collect();
    (bars, c)
}

/// Audit 2026-11-14, finding 2: a tapped counter-restart tick is recorded,
/// so a loss of another instrument right after it (the loss count moves on
/// the very next tick) is not read as a restart on a dropped tick. Before,
/// the restart tick was skipped as stale, that next tick fell below the
/// pre-restart cumulative, and the chain carried a false restart
/// (`restart_pending`) and marked the day volume unknown, refusing every
/// entry for the day.
#[test]
fn test_regression_tapped_restart_then_a_later_loss_is_not_a_dropped_restart() {
    let (clean, _) = run_tapped_restart(None, None);
    let (bars, c) = run_tapped_restart(Some(31), None);
    assert!(!c.volume_unknown[0], "entries stay allowed");
    assert_eq!(c.counters().volume_unknown_marked, 0);
    assert_eq!(c.counters().missed_volume_discarded, 0);
    assert_eq!(c.counters().dropped_tick_restarts, 0, "no false restart");
    assert_eq!(bars, clean, "the loss of another instrument moves no bar");
    assert_eq!(bars.len(), 3, "{bars:?}");
}

/// Audit 2026-11-14, finding 2: a loss between the last tapped tick and the
/// tapped restart tick (the loss count moves ON the restart tick) may
/// have dropped ticks whose volume the fold counted against the old
/// counter; no forward difference can find it, so the day volume is marked
/// unknown; no second restart is carried (the chain saw the fold's own), so
/// the bars stay the fold's.
///
/// The bars alone cannot tell (audit round 4, 2026-11-14): a carried
/// restart lands on the very next trade, while the fold's own restart still
/// has every frame's chain broken, so it changes no bar. The
/// `dropped_tick_restarts` counter, moved only where a restart is carried,
/// is what fails when the false restart comes back.
#[test]
fn test_tapped_restart_after_a_loss_marks_volume_unknown_without_a_false_restart() {
    let (clean, _) = run_tapped_restart(None, None);
    let (bars, c) = run_tapped_restart(Some(30), None);
    assert!(c.volume_unknown[0]);
    assert_eq!(c.counters().volume_unknown_marked, 1);
    assert_eq!(c.counters().dropped_tick_restarts, 0, "no false restart");
    assert_eq!(bars, clean);
}

/// Audit 2026-11-14, finding 2: a TRUE stale packet (below the high mark,
/// not a restart) is still skipped: the high mark stays, so the next tick
/// after a loss differences against it and finds nothing missed.
#[test]
fn test_true_stale_packet_is_still_skipped_by_note_cumulative() {
    let (clean, _) = run_tapped_restart(None, Some(60));
    let (bars, c) = run_tapped_restart(Some(61), Some(60));
    assert!(!c.volume_unknown[0]);
    assert!(!c.restart_pending[0]);
    assert_eq!(c.counters().missed_volume_discarded, 0);
    assert_eq!(c.cum_seen[0].map(|s| s.0), Some(1_000 + 100 * 148));
    assert_eq!(bars, clean);
}

/// Audit 2026-11-14, finding 2 / Wave 42: the fold flags a vendor counter
/// restart with `cumulative_restarted = true` and clears `stale_packet` so the
/// restarting tick updates `bar.close` and `last_ltp`; `note_cumulative` also
/// handles `(stale_packet = true, cumulative_restarted = true)` defensively.
#[test]
fn test_fold_flags_a_counter_restart_as_stale_and_restarted() {
    use tickvault_common::feed::Feed as TickFeed;
    use tickvault_common::tick_types::ParsedTick;
    let mut fold = crate::dhan_feed_stack::live_fold(64);
    fold.set_live_capture_start(u32::try_from(OPEN - 600).expect("fits"));
    let mut last = None;
    for (n, cum) in [3_000_000_000_u32, 3_000_000_100, 1_000]
        .into_iter()
        .enumerate()
    {
        let secs = OPEN + 600 + 20 * i64::try_from(n).expect("fits");
        let tick = ParsedTick {
            security_id: 52_175,
            exchange_segment_code: 2,
            last_traded_price: 100.0,
            exchange_timestamp: u32::try_from(secs).expect("fits"),
            received_at_nanos: secs * NS + 300_000_000 - IST_OFFSET_NS_FOR_TESTS,
            volume: cum,
            ..ParsedTick::default()
        };
        last = Some(fold.consume_tick(TickFeed::Dhan, &tick, None, |_, _, _, _, _| {}));
    }
    let stats = last.expect("three ticks");
    assert!(stats.cumulative_restarted);
    assert!(!stats.stale_packet);
}

// ---------------------------------------------------------------------------
// UTC-SAFETY (daily-universe §28.7): the trade-safety switch's chain gates.
// ---------------------------------------------------------------------------

/// Gate A: while today's feed-time alarm is on, an entry is refused at
/// decide with the Decision and Reject rows, counted twice (refused and
/// entries_blocked_feed_time), and no Execute is sent.
#[test]
fn test_gate_a_entry_refused_decision_and_reject_rows() {
    let mut c = chain(emitting(), true);
    assert!(
        c.safety_switch()
            .engage(c.day(), crate::trade_safety::CAUSE_A)
    );
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 130, 66), rising, 1_000);
    assert!(executions(&f.out).is_empty(), "no entry is sent");
    let ev = events(&f.out);
    let blocked: Vec<_> = ev
        .iter()
        .filter(|e| e.2.as_deref() == Some(crate::trade_safety::REASON_FEED_TIME_ALARM))
        .collect();
    assert!(!blocked.is_empty(), "{ev:?}");
    assert!(
        blocked
            .iter()
            .all(|e| e.0 == LiveOrderEventKind::Reject && e.1 == 1)
    );
    assert!(ev.iter().any(|e| e.0 == LiveOrderEventKind::Decision));
    let counters = c.counters();
    assert_eq!(counters.entries_blocked_feed_time, blocked.len() as u64);
    assert!(counters.refused >= counters.entries_blocked_feed_time);
    assert_eq!(counters.sent, 0);
}

/// Gate A never touches an exit: a long the runtime reports is closed by the
/// strategy's exit exactly as with the switch off.
#[test]
fn test_gate_a_exit_identical_to_switch_off() {
    let run = |blocked: bool| {
        let engine = Recorder {
            emit_all: true,
            exits: true,
            side: Some(Side::Sell),
            ..Recorder::default()
        };
        let mut c = chain(engine, true);
        if blocked {
            c.safety_switch()
                .engage(c.day(), crate::trade_safety::CAUSE_B);
        }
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
        f.drive(&mut c, (OPEN, OPEN + 130, 66), rising, 1_000);
        (
            executions(&f.out),
            c.net_shares[0],
            c.counters().entries_blocked_feed_time,
        )
    };
    let (off, off_net, off_blocked) = run(false);
    let (on, on_net, on_blocked) = run(true);
    assert!(!on.is_empty() && on.iter().all(|x| x.exit), "{on:?}");
    assert_eq!(
        format!("{on:?}"),
        format!("{off:?}"),
        "an exit is never changed by the switch"
    );
    assert_eq!((on_net, off_net), (0, 0));
    assert_eq!((on_blocked, off_blocked), (0, 0));
}

/// Yesterday's alarm never blocks today, and tomorrow's never blocks today.
#[test]
fn test_gate_a_ignores_yesterdays_block() {
    for other in [-1, 1] {
        let mut c = chain(emitting(), true);
        c.safety_switch()
            .engage(c.day() + other, crate::trade_safety::CAUSE_A);
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 130, 66), rising, 1_000);
        assert!(
            !executions(&f.out).is_empty(),
            "day {other}: {:?}",
            events(&f.out)
        );
        assert_eq!(c.counters().entries_blocked_feed_time, 0);
    }
}

/// The data gate, turned on with nothing known about the instrument: every
/// entry is refused with its own reason and nothing is sent, while an exit is
/// what it is with the gate off.
#[test]
fn test_quality_gate_refuses_entries_and_never_changes_an_exit() {
    let run = |exits: bool, on: bool| {
        let engine = Recorder {
            emit_all: true,
            exits,
            side: exits.then_some(Side::Sell),
            ..Recorder::default()
        };
        let mut c = chain(engine, true);
        c.quality.configure(on, true);
        if exits {
            c.on_position_report(&PositionReport {
                signal_id: None,
                security_id: 2885,
                segment: 1,
                expected_shares: 0,
                runtime_net_shares: 10,
                runtime_before_shares: None,
                booked_avg_paise: None,
            });
        }
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 130, 66), rising, 1_000);
        (format!("{:?}", executions(&f.out)), events(&f.out))
    };
    let (sent, ev) = run(false, true);
    assert_eq!(sent, "[]");
    let refused = crate::contract_quality::gate::EntryBlock::NotLive.as_str();
    assert!(
        ev.iter()
            .any(|e| { e.0 == LiveOrderEventKind::Reject && e.2.as_deref() == Some(refused) })
    );
    let (exit_off, _) = run(true, false);
    let (exit_on, _) = run(true, true);
    assert_ne!(exit_off, "[]");
    assert_eq!(exit_on, exit_off);
}

/// Special market days: an entry on a mock session is refused at decide, and
/// an exit is never changed by the rule.
#[test]
fn test_special_day_gate_refuses_entries_and_never_an_exit() {
    use tickvault_common::special_days::{
        DayKind, EntryGate, OrderDay, REASON_MOCK_SESSION, SpecialSessionsConfig,
    };
    let rules = SpecialSessionsConfig {
        order_rules_enabled: true,
        ..SpecialSessionsConfig::default()
    };
    let mock = OrderDay {
        kind: DayKind::Mock,
        windows: None,
    };
    let shut = EntryGate::for_day(&rules, "any", Some(mock));
    let run = |gate: EntryGate, exits: bool| {
        let engine = if exits {
            Recorder {
                emit_all: true,
                exits: true,
                side: Some(Side::Sell),
                ..Recorder::default()
            }
        } else {
            emitting()
        };
        let mut c = chain(engine, true);
        c.special_day = gate;
        if exits {
            c.on_position_report(&PositionReport {
                signal_id: None,
                security_id: 2885,
                segment: 1,
                expected_shares: 0,
                runtime_net_shares: 10,
                runtime_before_shares: None,
                booked_avg_paise: None,
            });
        }
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 130, 66), rising, 1_000);
        let refused = events(&f.out)
            .iter()
            .filter(|e| e.2.as_deref() == Some(REASON_MOCK_SESSION))
            .count();
        (executions(&f.out), refused)
    };
    // Entries: sent with the rule off, all refused on a mock day.
    let (sent, refused) = run(EntryGate::OFF, false);
    assert!(!sent.is_empty() && refused == 0);
    let (sent, refused) = run(shut, false);
    assert!(sent.is_empty() && refused > 0);
    // Exits: identical either way.
    let (off, _) = run(EntryGate::OFF, true);
    let (on, refused) = run(shut, true);
    assert!(!on.is_empty() && on.iter().all(|x| x.exit));
    assert_eq!(format!("{on:?}"), format!("{off:?}"));
    assert_eq!(refused, 0);
}

/// Gate B: an entry already held when the alarm fires is refused at its
/// finish with a seq-2 Reject that carries the model price, before any
/// position count moves; the exit decided against it still finishes (exits
/// pass), the chain goes short, and the runtime's position report (which
/// booked nothing for the entry and refused the exit) resyncs it to flat.
#[test]
fn test_gate_b_refuses_held_entry_before_any_mutation_and_held_exit_finishes() {
    let engine = Recorder {
        entry_then_exit: true,
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    let mut f = Feed::new();
    // As test_regression_an_exit_decided_while_its_entry_is_held_is_placed:
    // the entry is decided and held, waiting for volume in the 09:16 minute.
    f.drive(&mut c, (OPEN, OPEN + 60, 0), |_| 100.0, 1_000);
    f.drive(&mut c, (OPEN + 60, OPEN + 119, 0), |_| 100.0, 0);
    assert!(executions(&f.out).is_empty(), "the entry is still held");
    // The alarm fires now.
    c.safety_switch()
        .engage(c.day(), crate::trade_safety::CAUSE_B);
    f.drive(&mut c, (OPEN + 119, OPEN + 200, 5), |_| 100.0, 1_000);
    let ev = events(&f.out);
    let gate_b: Vec<_> = f
        .out
        .iter()
        .filter_map(|o| match o {
            ChainOutput::Event(e)
                if e.reason.as_deref() == Some(crate::trade_safety::REASON_FEED_TIME_ALARM) =>
            {
                Some((**e).clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(gate_b.len(), 1, "{ev:?}");
    assert_eq!(gate_b[0].event, LiveOrderEventKind::Reject);
    assert_eq!(gate_b[0].seq, 2);
    assert!(gate_b[0].model_price_paise.is_some(), "{:?}", gate_b[0]);
    assert_eq!(gate_b[0].remainder_qty, Some(10));
    let x = executions(&f.out);
    assert!(x.iter().all(|e| e.exit), "only the exit is sent: {x:?}");
    assert_eq!(x.len(), 1, "{ev:?}");
    assert_eq!(c.counters().entries_blocked_feed_time, 1);
    // The chain counted the exit against an entry the runtime never booked.
    assert!(c.net_shares[0] < 0, "{}", c.net_shares[0]);
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 2885,
        segment: 1,
        expected_shares: c.net_shares[0],
        runtime_net_shares: 0,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    assert_eq!(c.net_shares[0], 0, "resynced to what the runtime holds");
}

/// The chain's day key is the trade-safety day formula on the same clock.
#[test]
fn test_chain_day_equals_trade_safety_day() {
    let c = chain(emitting(), true);
    assert_eq!(
        c.day(),
        crate::trade_safety::ist_day_of_ist_nanos((OPEN - 600) * NS)
    );
}

/// Each chain reads its own switch (a private one under test, the process
/// switch in production): engaging one chain's switch never blocks another.
#[test]
fn test_safety_switch_is_the_chains_own() {
    let a = chain(emitting(), true);
    let b = chain(emitting(), true);
    a.safety_switch()
        .engage(a.day(), crate::trade_safety::CAUSE_A);
    assert!(a.safety_switch().blocked_on(a.day()).is_some());
    assert!(b.safety_switch().blocked_on(b.day()).is_none());
}

/// Wave-19A (SEBI CAS 2.0): post-15:30 `NSE_EQ` 1 s bars must never update
/// `last_second` or mark paper positions during the closing auction, while
/// `NSE_FNO` 1 s bars at 15:30:05 still pass so 15:29 held F&O orders fill.
#[test]
fn test_wave19a_cas_gate_blocks_post_1530_nse_eq_second_bars_but_keeps_nse_fno() {
    let eq_key = key();
    let fno_key = InstrumentKey {
        security_id: 52_175,
        exchange_segment: 2,
    };
    let mut s = setup(true);
    s.universe.push(fno_key);
    s.contracts.insert(
        fno_key,
        ContractSpec {
            tick_paise: 5,
            lot_size: 25,
            symbol: "NIFTY-FUT".to_owned(),
        },
    );
    let mut c =
        LiveFillChain::new(Recorder::default(), s, params(), (OPEN - 600) * NS).expect("chain");
    c.traded_today[0] = true;
    c.traded_today[1] = true;

    let sec_bar = |k: InstrumentKey, sec: i64| ClosedBar {
        key: k,
        frame_index: 0,
        frame_secs: 1,
        bucket_open_secs: sec,
        bucket_end_secs: sec + 1,
        open: 100.0,
        high: 101.0,
        low: 99.0,
        close: 100.5,
        volume: 500,
        tick_count: 5,
        last_tick_exchange_secs: sec,
        last_tick_receipt_ns: sec * NS + 500_000_000,
        close_by: tickvault_trading::brutex_host::live_candles::CloseBy::Clock,
        trigger_ns: (sec + 1) * NS + 100_000_000,
        close_delay_ns: 100_000_000,
    };
    // At 15:29:59 (continuous session): BOTH NSE_EQ and NSE_FNO pass.
    let pre_cas = DAY + 55_799;
    c.on_second_bar(&sec_bar(eq_key, pre_cas));
    c.on_second_bar(&sec_bar(fno_key, pre_cas));
    assert_eq!(c.last_second[0].map(|ls| ls.bar.sec), Some(pre_cas));
    assert_eq!(c.last_second[1].map(|ls| ls.bar.sec), Some(pre_cas));
    assert_eq!(c.counters().marks, 2);

    // At 15:30:05 (SEBI CAS 2.0): NSE_EQ is gated out; NSE_FNO still passes.
    let in_cas = DAY + 55_805;
    c.on_second_bar(&sec_bar(eq_key, in_cas));
    c.on_second_bar(&sec_bar(fno_key, in_cas));
    assert_eq!(
        c.last_second[0].map(|ls| ls.bar.sec),
        Some(pre_cas),
        "post-15:30 NSE_EQ 1s bar must be gated"
    );
    assert_eq!(
        c.last_second[1].map(|ls| ls.bar.sec),
        Some(in_cas),
        "post-15:30 NSE_FNO 1s bar must still pass for 15:29 held fills"
    );
    assert_eq!(c.counters().marks, 3, "only the NSE_FNO bar emitted a mark");
}

fn assert_concurrent_late_buckets_both_refused(b1_then_b2: bool) {
    let mut s = setup(true);
    s.engine_frames_secs = vec![1];
    let mut c = LiveFillChain::new(emitting(), s, params(), (OPEN - 600) * NS).expect("chain");
    let mut f = Feed::new();

    // Feed 1s bars at OPEN+0, OPEN+1 (B1), OPEN+2 (B2), OPEN+3 so B1 and B2 are
    // both closed and queued simultaneously under open_wait_ms = 2_500ms
    // (B1 releases at OPEN+4.5s, B2 releases at OPEN+5.5s).
    for offset in 0..=3_u16 {
        f.cum += 100;
        let sec = OPEN + i64::from(offset);
        let rx = sec * NS + 100_000_000;
        let mut t = tap(sec, rx, 100.0 + f32::from(offset), f.cum, 0);
        t.volume_delta = 100;
        t.first_bucket_volume_delta = 100;
        c.on_tap(&t);
        pass(&mut c, rx + 50_000_000);
        c.drain_outputs(|o| f.out.push(o));
    }

    // Both B1 (OPEN+1) and B2 (OPEN+2) are still queued (neither released yet).
    let b1 = OPEN + 1;
    let b2 = OPEN + 2;
    let late_order = if b1_then_b2 { [b1, b2] } else { [b2, b1] };
    for (idx, late_sec) in late_order.into_iter().enumerate() {
        f.cum += 1;
        let rx = (OPEN + 3) * NS + 300_000_000 + i64::try_from(idx).expect("idx") * 100_000_000;
        let mut t = tap(late_sec, rx, 101.5, f.cum, 0);
        t.volume_delta = 1;
        t.first_bucket_volume_delta = 1;
        c.on_tap(&t);
    }

    // Advance past both releases (OPEN+4.5s and OPEN+5.5s).
    f.passes(&mut c, (OPEN + 3) * NS + 500_000_000, (OPEN + 7) * NS);

    assert_eq!(
        c.counters().late_ticks,
        2,
        "both late ticks must be counted"
    );
    assert_eq!(
        c.counters().late_price_skipped,
        2,
        "BOTH B1 and B2 must be refused skip:late_price (b1_then_b2={b1_then_b2})"
    );
    let late_rejects: Vec<_> = events(&f.out)
        .into_iter()
        .filter(|(kind, _, reason)| {
            *kind == LiveOrderEventKind::Reject && reason.as_deref() == Some(REASON_LATE_PRICE)
        })
        .collect();
    assert_eq!(
        late_rejects.len(),
        2,
        "expected two skip:late_price rejects for B1 and B2 (b1_then_b2={b1_then_b2}), got {late_rejects:?}"
    );
    assert_eq!(
        c.held_orders(),
        0,
        "neither B1 nor B2 may leak a held order (b1_then_b2={b1_then_b2})"
    );
    assert!(
        executions(&f.out).is_empty(),
        "neither B1 nor B2 may produce an execution (b1_then_b2={b1_then_b2})"
    );
}

#[test]
fn test_concurrent_late_ticks_b1_then_b2_never_masks_b1() {
    assert_concurrent_late_buckets_both_refused(true);
}

#[test]
fn test_concurrent_late_ticks_b2_then_b1_never_masks_b1() {
    assert_concurrent_late_buckets_both_refused(false);
}

/// F&O ban list at decide: a new position in a listed stock is refused with a
/// Decision and a Reject row; index options, unlisted stocks and every exit
/// (selling a long, buying back a sold option) go on as before.
#[test]
fn test_fno_ban_refuses_only_new_positions_in_a_listed_stock() {
    use crate::fno_ban::tests::{DAY_START, gate_with, rows};
    let fno = |id: u64| InstrumentKey {
        security_id: id,
        exchange_segment: 2,
    };
    // 1 = NIFTY option, 2 = SAIL option, 4 = M&M option.
    let keys = [fno(1), fno(2), fno(4)];
    let mut s = setup(false);
    s.universe = keys.to_vec();
    for k in keys {
        s.contracts.insert(
            k,
            ContractSpec {
                tick_paise: 5,
                lot_size: 1,
                symbol: format!("C{}", k.security_id),
            },
        );
    }
    let open = DAY_START + 33_300;
    let mut c =
        LiveFillChain::new(Recorder::default(), s, params(), (open - 600) * NS).expect("chain");
    c.first_seen_secs.iter_mut().for_each(|v| *v = i64::MIN);
    let run = |c: &mut LiveFillChain<Recorder>, k: InstrumentKey, kind: IntentKind, side: Side| {
        let bar = ClosedBar {
            key: k,
            frame_index: 1,
            frame_secs: 60,
            bucket_open_secs: open,
            bucket_end_secs: open + 60,
            open: 100.0,
            high: 100.0,
            low: 100.0,
            close: 100.0,
            volume: 1_000,
            tick_count: 1,
            last_tick_exchange_secs: open + 59,
            last_tick_receipt_ns: (open + 59) * NS,
            close_by: CloseBy::Clock,
            trigger_ns: (open + 61) * NS,
            close_delay_ns: NS,
        };
        let mut i = intent(k, side);
        i.kind = kind;
        c.decide(&i, &bar);
        let mut out = Vec::new();
        c.drain_outputs(|o| out.push(o));
        events(&out)
            .into_iter()
            .map(|e| (e.0, e.2))
            .collect::<Vec<_>>()
    };
    let refused = |why: &str| {
        vec![
            (LiveOrderEventKind::Decision, None),
            (LiveOrderEventKind::Reject, Some(why.to_owned())),
        ]
    };
    let held = vec![
        (LiveOrderEventKind::Decision, None),
        (LiveOrderEventKind::Built, None),
    ];
    // Switch off: today's behaviour, whatever the list says.
    assert_eq!(run(&mut c, keys[1], IntentKind::Entry, Side::Buy), held);
    c.ban = gate_with(&rows(), Some(&["SAIL"]));
    for side in [Side::Buy, Side::Sell] {
        assert_eq!(run(&mut c, keys[0], IntentKind::Entry, side), held);
        assert_eq!(
            run(&mut c, keys[1], IntentKind::Entry, side),
            refused("fno_ban")
        );
        assert_eq!(run(&mut c, keys[2], IntentKind::Entry, side), held);
    }
    // Exits of the banned stock, both directions (far beyond what the held
    // entry above could make of the position).
    c.net_shares[1] = 1_000;
    assert_eq!(run(&mut c, keys[1], IntentKind::Exit, Side::Sell), held);
    c.net_shares[1] = -1_000;
    assert_eq!(run(&mut c, keys[1], IntentKind::Exit, Side::Buy), held);
    // No valid list: no stock is clear, an index still is.
    c.ban = gate_with(&rows(), None);
    assert_eq!(
        run(&mut c, keys[2], IntentKind::Entry, Side::Buy),
        refused("fno_ban_unknown")
    );
    assert_eq!(run(&mut c, keys[0], IntentKind::Entry, Side::Buy), held);
}

#[path = "contract_close_gate_tests.rs"]
mod contract_close_gate_tests;

/// No new trade in an option whose price is not updating.
#[path = "option_updates_tests.rs"]
mod option_updates_tests;

/// The exit watch (`[live_fill.exit_watch]`) driven through this chain.
#[path = "chain_exits_tests.rs"]
mod exit_watch;

/// Overnight changes at decide: a new position in a changed or unchecked name
/// is refused with a Decision and a Reject row; an unchanged name and every
/// exit go on as before.
#[test]
fn test_overnight_gate_refuses_only_new_positions_in_a_changed_name() {
    use crate::overnight_changes::tests::{DAY_START, gate_with};
    let fno = |id: u64| InstrumentKey {
        security_id: id,
        exchange_segment: 2,
    };
    // 2 = SAIL option (changed), 3 = NTPC option, 7 = in no file of today.
    let keys = [fno(2), fno(3), fno(7)];
    let mut s = setup(false);
    s.universe = keys.to_vec();
    for k in keys {
        s.contracts.insert(
            k,
            ContractSpec {
                tick_paise: 5,
                lot_size: 1,
                symbol: format!("C{}", k.security_id),
            },
        );
    }
    let open = DAY_START + 33_300;
    let mut c =
        LiveFillChain::new(Recorder::default(), s, params(), (open - 600) * NS).expect("chain");
    c.first_seen_secs.iter_mut().for_each(|v| *v = i64::MIN);
    let run = |c: &mut LiveFillChain<Recorder>, k: InstrumentKey, kind: IntentKind, side: Side| {
        let bar = ClosedBar {
            key: k,
            frame_index: 1,
            frame_secs: 60,
            bucket_open_secs: open,
            bucket_end_secs: open + 60,
            open: 100.0,
            high: 100.0,
            low: 100.0,
            close: 100.0,
            volume: 1_000,
            tick_count: 1,
            last_tick_exchange_secs: open + 59,
            last_tick_receipt_ns: (open + 59) * NS,
            close_by: CloseBy::Clock,
            trigger_ns: (open + 61) * NS,
            close_delay_ns: NS,
        };
        let mut i = intent(k, side);
        i.kind = kind;
        c.decide(&i, &bar);
        let mut reasons = Vec::new();
        c.drain_outputs(|o| {
            if let ChainOutput::Event(e) = o {
                reasons.push(e.reason);
            }
        });
        reasons
    };
    let held: Vec<Option<String>> = vec![None, None];
    let refused = |why: &str| vec![None, Some(why.to_owned())];
    // Switch off: today's behaviour, whatever the morning found.
    assert_eq!(run(&mut c, keys[0], IntentKind::Entry, Side::Buy), held);
    c.overnight = gate_with(&["SAIL"], &[], true);
    for side in [Side::Buy, Side::Sell] {
        assert_eq!(
            run(&mut c, keys[0], IntentKind::Entry, side),
            refused("overnight_change")
        );
        assert_eq!(
            run(&mut c, keys[2], IntentKind::Entry, side),
            refused("overnight_unchecked")
        );
        assert_eq!(run(&mut c, keys[1], IntentKind::Entry, side), held);
    }
    // Exits of the changed name, both directions (far beyond what the held
    // entry above could make of the position).
    c.net_shares[0] = 1_000;
    assert_eq!(run(&mut c, keys[0], IntentKind::Exit, Side::Sell), held);
    c.net_shares[0] = -1_000;
    assert_eq!(run(&mut c, keys[0], IntentKind::Exit, Side::Buy), held);
}

/// Trades handed over after a restart (`restart_safe`).
#[path = "chain_restart_tests.rs"]
mod restart_tests;

// ---------------------------------------------------------------------------
// The owner's trading buttons: stop all, pause one strategy, close everything.
// ---------------------------------------------------------------------------

use tickvault_common::owner_control::{Action, RuntimeHalt, RuntimeReport};

/// Switches the chain's own buttons on, with a state file of its own.
fn owner_on(c: &LiveFillChain<Recorder>, tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("tv-owner-chain-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    c.owner_control()
        .load(&dir.join("s.json"), (OPEN - 600) * NS);
    dir
}

fn owner_rejects(out: &[ChainOutput], reason: &str) -> Vec<LiveOrderEvent> {
    out.iter()
        .filter_map(|o| match o {
            ChainOutput::Event(e) if e.reason.as_deref() == Some(reason) => Some((**e).clone()),
            _ => None,
        })
        .filter(|e| e.event == LiveOrderEventKind::Reject)
        .collect()
}

/// A stop, or a pause of this strategy, refuses every new entry with its own
/// reason; pausing another strategy changes nothing.
#[test]
fn test_owner_stop_and_pause_refuse_entries_and_another_strategys_pause_does_not() {
    for (tag, action, reason) in [
        (
            "stop",
            Action::Stop,
            Some(crate::owner_trading::REASON_OWNER_STOP),
        ),
        (
            "pause",
            Action::Pause {
                recipe: "toy".into(),
            },
            Some(crate::owner_trading::REASON_OWNER_PAUSED),
        ),
        (
            "other",
            Action::Pause {
                recipe: "someone-else".into(),
            },
            None,
        ),
    ] {
        let mut c = chain(emitting(), true);
        let dir = owner_on(&c, tag);
        assert!(
            c.owner_control()
                .apply(&action, "r1", (OPEN - 60) * NS)
                .is_ok()
        );
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 130, 66), rising, 1_000);
        assert!(
            c.engine().bars.len() > 1,
            "a paused strategy keeps its candles"
        );
        match reason {
            Some(r) => {
                assert!(executions(&f.out).is_empty(), "{tag}");
                assert!(!owner_rejects(&f.out, r).is_empty(), "{tag}");
            }
            None => assert!(!executions(&f.out).is_empty(), "{tag}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A stop never touches an exit.
#[test]
fn test_owner_stop_lets_the_strategys_exit_through() {
    let engine = Recorder {
        emit_all: true,
        exits: true,
        side: Some(Side::Sell),
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    let dir = owner_on(&c, "exit");
    assert!(
        c.owner_control()
            .apply(&Action::Stop, "r1", (OPEN - 60) * NS)
            .is_ok()
    );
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
    f.drive(&mut c, (OPEN, OPEN + 130, 66), rising, 1_000);
    let x = executions(&f.out);
    assert!(!x.is_empty() && x.iter().all(|e| e.exit), "{x:?}");
    assert_eq!(c.net_shares[0], 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An entry held when the owner stops, and still held when he resumes, was
/// decided before the resume: it is refused, not filled.
#[test]
fn test_owner_resume_never_fires_an_entry_decided_before_it() {
    let engine = Recorder {
        entry_then_exit: true,
        ..Recorder::default()
    };
    let mut c = chain(engine, true);
    let dir = owner_on(&c, "held");
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 60, 0), |_| 100.0, 1_000);
    f.drive(&mut c, (OPEN + 60, OPEN + 110, 0), |_| 100.0, 0);
    assert_eq!(c.held_orders(), 1, "the entry waits for volume");
    let owner = c.owner_control();
    let now = (OPEN + 110) * NS;
    let seq = owner.apply(&Action::Stop, "r1", now).map(|a| a.seq);
    owner.note_runtime(RuntimeReport {
        at_ist_ns: now,
        seq: owner.seq(),
        halt: RuntimeHalt::Owner,
        loss_limit_broken: false,
        open_positions: 0,
    });
    assert!(
        owner
            .apply(
                &Action::Resume {
                    seq: seq.unwrap_or_default()
                },
                "r2",
                now
            )
            .is_ok()
    );
    f.drive(&mut c, (OPEN + 110, OPEN + 200, 5), |_| 100.0, 1_000);
    let refused = owner_rejects(&f.out, crate::owner_trading::REASON_OWNER_STOP);
    assert_eq!(refused.len(), 1, "{:?}", events(&f.out));
    assert_eq!(refused[0].seq, 2);
    assert!(executions(&f.out).iter().all(|x| x.exit));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Close everything: one exit for all that is held, long or short, through
/// the ordinary worst-case fill; nothing for a flat book or a missing price.
#[test]
fn test_owner_close_everything_exits_what_is_held_and_nothing_else() {
    for net in [10_i64, -7, 0] {
        let mut c = chain(Recorder::default(), true);
        let dir = owner_on(&c, &format!("close{net}"));
        c.on_position_report(&PositionReport {
            signal_id: None,
            security_id: 2885,
            segment: 1,
            expected_shares: 0,
            runtime_net_shares: net,
            runtime_before_shares: None,
            booked_avg_paise: None,
        });
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 100, 0), rising, 1_000);
        assert!(executions(&f.out).is_empty(), "nothing before the press");
        assert!(
            c.owner_control()
                .apply(&Action::CloseAll, "r1", (OPEN + 100) * NS)
                .is_ok()
        );
        // No price for a minute: nothing can be closed.
        f.drive(&mut c, (OPEN + 100, OPEN + 101, 0), rising, 0);
        f.drive(&mut c, (OPEN + 101, OPEN + 140, 70), rising, 1_000);
        let x = executions(&f.out);
        if net == 0 {
            assert!(x.is_empty(), "{x:?}");
        } else {
            assert!(!x.is_empty(), "{:?}", events(&f.out));
            assert!(x.iter().all(|e| e.exit), "{x:?}");
            assert_eq!(x[0].side, if net > 0 { Side::Sell } else { Side::Buy });
            assert_eq!(x[0].qty, net.abs());
            assert_eq!(c.net_shares[0], 0, "flat, never reversed");
            assert!(events(&f.out).iter().any(|e| {
                e.0 == LiveOrderEventKind::Decision
                    && e.2.as_deref() == Some(crate::owner_trading::REASON_OWNER_CLOSE)
            }));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Regression: after a mid-session restart (without `restart_safe`) the
/// owner's close was refused as `chain_start` until the longest candle open at
/// the start had ended. A stretch with lost ticks still refuses it.
#[test]
fn test_regression_owner_close_everything_works_right_after_a_restart() {
    let start = OPEN + 600;
    for lost in [false, true] {
        let mut s = setup(true);
        s.engine_frames_secs = vec![900];
        let mut c = LiveFillChain::new(Recorder::default(), s, params(), start * NS).expect("c");
        let dir = owner_on(&c, &format!("restart{lost}"));
        c.on_position_report(&PositionReport {
            signal_id: None,
            security_id: 2885,
            segment: 1,
            expected_shares: 0,
            runtime_net_shares: 10,
            runtime_before_shares: None,
            booked_avg_paise: None,
        });
        if lost {
            c.taints.add(start, start + 299, TaintReason::TickDropped);
        }
        let mut f = Feed::new();
        f.drive(&mut c, (start, start + 10, 0), |_| 100.0, 1_000);
        assert!(
            c.owner_control()
                .apply(&Action::CloseAll, "r1", (start + 10) * NS)
                .is_ok()
        );
        // The 15-minute candle open at the start ends 300 s after it.
        f.drive(&mut c, (start + 10, start + 60, 5), |_| 100.0, 1_000);
        let x = executions(&f.out);
        if lost {
            assert!(x.is_empty(), "{x:?}");
        } else {
            assert_eq!(x.len(), 1, "{:?}", events(&f.out));
            assert!(x[0].exit && x[0].filled_qty == 10);
            assert_eq!(c.net_shares[0], 0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Buyers for only part of it: each exit takes what the seconds traded and
/// the next one asks for the rest, never more than is held.
#[test]
fn test_owner_close_everything_repeats_until_flat_when_volume_is_thin() {
    let mut c = chain(Recorder::default(), true);
    let dir = owner_on(&c, "thin");
    c.on_position_report(&PositionReport {
        signal_id: None,
        security_id: 2885,
        segment: 1,
        expected_shares: 0,
        runtime_net_shares: 100,
        runtime_before_shares: None,
        booked_avg_paise: None,
    });
    assert!(
        c.owner_control()
            .apply(&Action::CloseAll, "r1", (OPEN - 60) * NS)
            .is_ok()
    );
    let mut f = Feed::new();
    // 4 shares a second, so one share a second is ours: over a minute per
    // exit, well short of 100.
    f.drive(&mut c, (OPEN, OPEN + 400, 70), |_| 100.0, 4);
    let x = executions(&f.out);
    assert!(x.len() > 1, "more than one exit: {x:?}");
    let sold: i64 = x.iter().map(|e| e.filled_qty).sum();
    assert_eq!(sold, 100, "{x:?}");
    assert_eq!(c.net_shares[0], 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Wave 42 Critical Financial #2:
/// Special post-15:30 sessions (e.g. `2026-11-08 14:05–15:40`) and evening
/// Muhurat sessions (`18:00–19:15`) must NOT silently drop strategy bars,
/// equity fills/marks, feed-gap watches, opening waits, or mid-session start
/// taints due to hardcoded `09:15..=15:30` constants.
#[test]
fn test_wave42_live_fill_special_and_muhurat_session_windows() {
    use crate::live_fill::taint::{
        StreamWatch, TaintRanges, TaintReason, chain_start_taint_in_window,
    };
    use crate::live_fill::timing::BookClock;

    // 1. Special post-15:30 session: 14:05–15:40 (50_700..=56_400).
    //    Bars and NSE_EQ fills after 15:30 (55_800) must flow and fill!
    let special_open_sod: i64 = 14 * 3600 + 5 * 60; // 50_700 (14:05)
    let special_close_sod: i64 = 15 * 3600 + 40 * 60; // 56_400 (15:40)
    let start_special = DAY + 15 * 3600 + 31 * 60; // 15:31 IST (past regular 15:30!)
    let mut c = LiveFillChain::new(
        emitting(),
        setup(true),
        params(),
        (DAY + special_open_sod - 600) * NS,
    )
    .expect("chain");
    c.set_session_window_for_test(
        u32::try_from(special_open_sod).expect("fits"),
        u32::try_from(special_close_sod).expect("fits"),
    );
    assert!(
        c.bar_in_day_session(start_special, start_special + 60),
        "15:31–15:32 bar must be inside 14:05–15:40 special session"
    );
    let mut f = Feed::new();
    f.drive(
        &mut c,
        (start_special, start_special + 180, 10),
        |_| 100.0,
        1_000,
    );
    assert!(
        c.engine().bars.len() >= 2,
        "strategy must receive bars during 15:31–15:34 on 14:05–15:40 special day, got {}",
        c.engine().bars.len()
    );
    let execs = executions(&f.out);
    assert!(
        !execs.is_empty(),
        "NSE_EQ orders emitted at 15:32+ must fill during 14:05–15:40 special day: {:?}",
        events(&f.out)
    );

    // 2. Evening Muhurat session: 18:00–19:15 (64_800..=69_300).
    let muh_open_sod: i64 = 18 * 3600; // 64_800 (18:00)
    let muh_close_sod: i64 = 19 * 3600 + 15 * 60; // 69_300 (19:15)
    let muh_open = DAY + muh_open_sod;
    let mut cm = LiveFillChain::new(emitting(), setup(true), params(), (muh_open - 600) * NS)
        .expect("muhurat chain");
    cm.set_session_window_for_test(
        u32::try_from(muh_open_sod).expect("fits"),
        u32::try_from(muh_close_sod).expect("fits"),
    );
    let mut fm = Feed::new();
    fm.drive(&mut cm, (muh_open, muh_open + 180, 10), |_| 100.0, 1_000);
    assert!(
        cm.engine().bars.len() >= 2,
        "strategy must receive bars during 18:00–19:15 Muhurat session, got {}",
        cm.engine().bars.len()
    );
    assert!(
        !executions(&fm.out).is_empty(),
        "orders must fill during 18:00–19:15 Muhurat session: {:?}",
        events(&fm.out)
    );
    assert!(
        !cm.bar_in_day_session(OPEN, OPEN + 60),
        "09:15–09:16 must NOT count as inside an evening 18:00–19:15 Muhurat session"
    );

    // 3. BookClock opening wait anchors to 18:00 (not 09:15) on Muhurat days.
    let clock = BookClock::new_at(&[60], muh_open_sod, 1_000, 2_500);
    assert_eq!(clock.release_wait_ns(muh_open), 2_500_000_000);
    assert_eq!(clock.release_wait_ns(OPEN), 1_000_000_000);

    // 4. Mid-session start taint uses active session window:
    //    - 17:50 (before 18:00 Muhurat open) -> None
    //    - 18:30 (mid-Muhurat restart) -> Some(taint)
    assert!(
        chain_start_taint_in_window(
            (muh_open - 600) * NS,
            &[60],
            muh_open_sod,
            muh_open_sod,
            muh_close_sod,
        )
        .is_none()
    );
    assert!(
        chain_start_taint_in_window(
            (muh_open + 1_800) * NS,
            &[60],
            muh_open_sod,
            muh_open_sod,
            muh_close_sod,
        )
        .is_some()
    );

    // 5. Feed-gap watch (`StreamWatch`) does NOT false-fire at 10:00 on a Muhurat
    //    day, and DOES detect feed silence during 18:00–19:15!
    let mut watch = StreamWatch::new();
    let mut taints = TaintRanges::new();
    watch.on_pass_in_window(
        (OPEN + 600) * NS,
        (OPEN + 600 - DAY) * NS,
        muh_open_sod,
        muh_close_sod,
        &mut taints,
    );
    assert_eq!(
        taints.added()[TaintReason::FeedGap as usize],
        0,
        "no false gap before Muhurat 18:00 open"
    );
    watch.on_tick_at(
        0,
        muh_open + 10,
        (muh_open + 10) * NS,
        true,
        muh_open_sod,
        &mut taints,
    );
    watch.on_pass_in_window(
        (muh_open + 40) * NS,
        (muh_open + 40 - DAY) * NS,
        muh_open_sod,
        muh_close_sod,
        &mut taints,
    );
    assert!(
        taints.added()[TaintReason::FeedGap as usize] >= 1,
        "feed silence inside 18:00–19:15 Muhurat session must record a gap taint"
    );
}
