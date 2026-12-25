//! Tests for the desk, alone and driving the real chain against a small
//! stand-in for the order runtime. The engine is a TEST DOUBLE that follows a
//! written plan; tickvault has no strategy of its own.

use super::super::chain::{ChainOutput, ContractSpec, PaperCmd};
use super::super::paper_rows::{clamp_exit, position_report};
use super::super::strategy_books::{REASON_EXIT_OF_OTHER, REASON_HELD_BY_OTHER};
use super::*;
use crate::dhan_feed_stack::live_fill_tap::TapTick;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tickvault_common::strategy_books_config::StrategyBookEntry;
use tickvault_storage::live_order_events_persistence::LiveOrderEventKind;
use tickvault_trading::brutex_host::engine::{OrderIntent, OrderOutcome, Side};

const DAY: i64 = 1_779_321_600;
const NS: i64 = 1_000_000_000;
const OPEN: i64 = DAY + 33_300;
const KEY: InstrumentKey = InstrumentKey {
    security_id: 2885,
    exchange_segment: 1,
};
const OTHER: InstrumentKey = InstrumentKey {
    security_id: 7,
    exchange_segment: 1,
};

type Heard = Arc<Mutex<Vec<OrderNotice>>>;

/// Asks for what its plan says on its n-th bar (from 1). TEST DOUBLE.
#[derive(Debug, Default)]
struct Planned {
    bars: Vec<BarInput>,
    ticks: usize,
    plan: Vec<(usize, IntentKind, Side)>,
    /// The stop price its entries carry.
    stop: f64,
    /// Asks for an exit on its n-th tick (from 1).
    tick_exit: Option<usize>,
    refuse: bool,
    heard: Heard,
}

impl StrategyEngine for Planned {
    fn configure(
        &mut self,
        recipe: &Recipe,
        _params: Option<&ParamSnapshot>,
        _universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        if self.refuse {
            return Err(Refusal::Engine(format!("{} says no", recipe.name)));
        }
        Ok(())
    }
    fn on_tick(&mut self, tick: &TickInput, out: &mut IntentSink) {
        self.ticks += 1;
        if self.tick_exit == Some(self.ticks) {
            out.push(OrderIntent {
                key: tick.key,
                timeframe: 0,
                kind: IntentKind::Exit,
                side: Side::Sell,
                qty_lots: 10,
                entry_price: 0.0,
                stop_loss: 0.0,
                target: 0.0,
                intent_id: 99,
                at_ist_secs: i64::from(tick.exchange_time_ist_secs),
            });
        }
    }
    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink) {
        self.bars.push(*bar);
        let n = self.bars.len();
        for &(_, kind, side) in self.plan.iter().filter(|p| p.0 == n) {
            out.push(OrderIntent {
                key: bar.key,
                timeframe: bar.timeframe,
                kind,
                side,
                qty_lots: 10,
                entry_price: 0.0,
                stop_loss: if kind == IntentKind::Entry {
                    self.stop
                } else {
                    0.0
                },
                target: 0.0,
                intent_id: u64::try_from(n).expect("fits"),
                at_ist_secs: bar.open_ist_secs,
            });
        }
    }
    fn on_order_update(&mut self, notice: &OrderNotice) {
        self.heard.lock().expect("lock").push(*notice);
    }
    fn value_columns(&self) -> &[String] {
        &[]
    }
    fn bar_values(&self, _key: InstrumentKey, _tf: u8, _out: &mut [f64]) -> bool {
        false
    }
}

fn planned(plan: &[(usize, IntentKind, Side)]) -> (Planned, Heard) {
    let heard = Heard::default();
    let engine = Planned {
        plan: plan.to_vec(),
        heard: Arc::clone(&heard),
        ..Planned::default()
    };
    (engine, heard)
}

fn setup(name: &str, frames: &[u32], universe: &[InstrumentKey]) -> ChainSetup {
    let recipe = serde_json::from_str(&format!(
        r#"{{"schema":"tickvault-strategy-recipe/1","name":"{name}","version":3,"status":"approved","approved_by":"test","approved_at_ist":"2026-11-12T08:00:00+05:30","brutex_commit":"0000000000000000000000000000000000000000","timeframes":["1m"],"settings":{{}},"backtest":{{}}}}"#
    ))
    .expect("recipe json");
    ChainSetup {
        recipe,
        snapshot: None,
        engine_frames_secs: frames.to_vec(),
        universe: universe.to_vec(),
        contracts: universe
            .iter()
            .map(|k| {
                (
                    *k,
                    ContractSpec {
                        tick_paise: 5,
                        lot_size: 1,
                        symbol: "X".to_owned(),
                    },
                )
            })
            .collect(),
        trading_day: DAY / 86_400,
    }
}

fn config(limits: &[(&str, u32)]) -> StrategyBooksConfig {
    StrategyBooksConfig {
        enabled: true,
        strategy: limits
            .iter()
            .map(|(name, limit)| StrategyBookEntry {
                name: (*name).to_owned(),
                daily_loss_limit_rupees: *limit,
                entries_off: false,
            })
            .collect(),
    }
}

/// Feeds the chain and books its paper orders the way the runtime does.
struct Box1 {
    chain: LiveFillChain<StrategyDesk<Planned>>,
    cum: u32,
    net: i64,
    /// The runtime's queue takes nothing: every Execute comes back unsent.
    queue_full: bool,
    /// `(recipe, reason)` of every Reject row.
    rejects: Vec<(String, String)>,
    executed: Vec<(String, bool, i64)>,
}

impl Box1 {
    fn new(chain: LiveFillChain<StrategyDesk<Planned>>, net: i64) -> Self {
        Self {
            chain,
            cum: 0,
            net,
            queue_full: false,
            rejects: Vec::new(),
            executed: Vec::new(),
        }
    }

    /// One tick a second over `[from, to)`, a pass every 250 ms.
    fn drive(&mut self, from: i64, to: i64, price: impl Fn(i64) -> f32) {
        for s in from..to {
            for quarter in 0..4 {
                let now = s * NS + quarter * 250_000_000;
                if quarter == 2 {
                    self.cum += 1_000;
                    self.chain.on_tap(&tap(s, now, price(s), self.cum));
                }
                self.chain.on_pass(now, now - DAY * NS).expect("pass");
                self.settle();
            }
        }
    }

    fn settle(&mut self) {
        let mut out = Vec::new();
        self.chain.drain_outputs(|o| out.push(o));
        for o in out {
            match o {
                ChainOutput::Event(e) if e.event == LiveOrderEventKind::Reject => {
                    self.rejects.push((e.recipe, e.reason.unwrap_or_default()));
                }
                ChainOutput::Cmd(PaperCmd::Execute(x)) if self.queue_full => {
                    let r = position_report(&x, 0);
                    self.chain
                        .forget_unsent(r.security_id, r.segment, r.expected_shares);
                    self.chain
                        .order_ended_unbooked(r.signal_id.expect("an Execute names its signal"));
                }
                ChainOutput::Cmd(PaperCmd::Execute(x)) => {
                    let held = i32::try_from(self.net).expect("fits");
                    let booked = if x.exit {
                        clamp_exit(held, &x).map_or(0, |c| c.filled_qty)
                    } else {
                        x.filled_qty
                    };
                    self.net += if x.side == Side::Buy { booked } else { -booked };
                    self.executed.push((x.base.recipe.clone(), x.exit, booked));
                    let net = i32::try_from(self.net).expect("fits");
                    self.chain.on_position_report(&position_report(&x, net));
                }
                _ => {}
            }
        }
    }
}

fn tap(secs: i64, receipt_ist_ns: i64, ltp: f32, cum_volume: u32) -> TapTick {
    TapTick {
        security_id: KEY.security_id,
        receipt_ist_ns,
        ltp,
        exchange_secs: u32::try_from(secs).expect("fits"),
        cum_volume,
        best_bid: ltp - 0.05,
        best_ask: ltp + 0.05,
        best_bid_qty: 100,
        best_ask_qty: 100,
        drop_seq: 0,
        segment: KEY.exchange_segment,
        new_trade: true,
        older_trade: false,
        volume_delta: 1_000,
        first_bucket_volume_delta: 1_000,
        cumulative_restarted: false,
        stale_packet: false,
        fold_seed: false,
        fold_gap_reseed: false,
        fold_untrusted_delta: false,
    }
}

fn answers(heard: &Heard) -> Vec<(u64, OrderOutcome, i64)> {
    heard
        .lock()
        .expect("lock")
        .iter()
        .map(|n| (n.intent_id, n.outcome, n.net_lots))
        .collect()
}

fn chain_of(
    strategies: Vec<(Planned, ChainSetup)>,
    config: &StrategyBooksConfig,
    now: i64,
    state: Option<&Path>,
) -> LiveFillChain<StrategyDesk<Planned>> {
    build_desk_chain(strategies, &LiveFillConfig::default(), config, now, state).expect("chain")
}

use IntentKind::{Entry, Exit};
use OrderOutcome::{Filled, Refused};

/// The requirement in one picture: A opens; B may neither join nor close A's
/// trade; A closes; then B may open. Each hears about its own orders only,
/// and every row carries the right strategy's name.
#[test]
fn test_build_desk_chain_one_strategy_cannot_open_or_close_anothers_trade() {
    let (a, heard_a) = planned(&[(1, Entry, Side::Buy), (4, Exit, Side::Sell)]);
    let (b, heard_b) = planned(&[
        (2, Entry, Side::Buy),
        (3, Exit, Side::Sell),
        (6, Entry, Side::Buy),
    ]);
    let limits = config(&[("a", 1_000), ("b", 1_000)]);
    let chain = chain_of(
        vec![
            (b, setup("b", &[60], &[KEY])),
            (a, setup("a", &[60], &[KEY])),
        ],
        &limits,
        (OPEN - 600) * NS,
        None,
    );
    let mut x = Box1::new(chain, 0);
    x.drive(OPEN, OPEN + 400, |_| 100.0);
    assert_eq!(answers(&heard_a), vec![(1, Filled, 10), (4, Filled, 0)]);
    assert_eq!(
        answers(&heard_b),
        vec![(2, Refused, 0), (3, Refused, 0), (6, Filled, 10)]
    );
    assert_eq!(
        x.rejects,
        vec![
            ("b".to_owned(), REASON_HELD_BY_OTHER.to_owned()),
            ("b".to_owned(), REASON_EXIT_OF_OTHER.to_owned()),
        ]
    );
    assert_eq!(
        x.executed,
        vec![
            ("a".to_owned(), false, 10),
            ("a".to_owned(), true, 10),
            ("b".to_owned(), false, 10),
        ]
    );
    let books = x.chain.strategy_books().expect("on");
    assert_eq!((books.score(0).fills, books.score(1).fills), (2, 1));
    assert_eq!(books.positions().collect::<Vec<_>>(), vec![(0, 10)]);
}

/// A loses past its limit: its next entry is refused, its exit still goes,
/// and B trades on.
#[test]
fn test_loss_limit_stops_one_strategy_while_its_exit_and_the_other_go_on() {
    let (a, heard_a) = planned(&[
        (1, Entry, Side::Buy),
        (3, Entry, Side::Buy),
        (4, Exit, Side::Sell),
    ]);
    let (b, heard_b) = planned(&[(6, Entry, Side::Buy)]);
    let chain = chain_of(
        vec![
            (a, setup("a", &[60], &[KEY])),
            (b, setup("b", &[60], &[KEY])),
        ],
        &config(&[("a", 50), ("b", 50)]),
        (OPEN - 600) * NS,
        None,
    );
    let mut x = Box1::new(chain, 0);
    // Ten shares bought near 100, then 90: about 100 rupees down.
    x.drive(
        OPEN,
        OPEN + 400,
        |s| {
            if s < OPEN + 140 { 100.0 } else { 90.0 }
        },
    );
    assert_eq!(
        answers(&heard_a),
        vec![(1, Filled, 10), (3, Refused, 10), (4, Filled, 0)]
    );
    assert_eq!(answers(&heard_b), vec![(6, Filled, 10)]);
    assert_eq!(
        x.rejects,
        vec![("a".to_owned(), "strategy_loss_limit".to_owned())]
    );
}

/// The order never reached the order runtime: the strategy hears "refused",
/// holds nothing, and its next entry works.
#[test]
fn test_order_ended_unbooked_tells_the_strategy_its_entry_never_went_out() {
    let (a, heard) = planned(&[(1, Entry, Side::Buy), (3, Entry, Side::Buy)]);
    let chain = chain_of(
        vec![(a, setup("a", &[60], &[KEY]))],
        &config(&[("a", 1_000)]),
        (OPEN - 600) * NS,
        None,
    );
    let mut x = Box1::new(chain, 0);
    x.queue_full = true;
    x.drive(OPEN, OPEN + 100, |_| 100.0);
    assert_eq!(answers(&heard), vec![(1, Refused, 0)]);
    let books = x.chain.strategy_books().expect("on");
    assert_eq!(books.positions().count(), 0);
    assert_eq!(books.judge_entry(0, 0), Ok(()));
    x.queue_full = false;
    x.drive(OPEN + 100, OPEN + 200, |_| 100.0);
    assert_eq!(answers(&heard), vec![(1, Refused, 0), (3, Filled, 10)]);
    assert_eq!(x.net, 10);
}

/// A strategy the owner has not listed, or listed with no limit, opens
/// nothing; and it is told so.
#[test]
fn test_no_limit_set_opens_nothing() {
    let (a, heard) = planned(&[(1, Entry, Side::Buy)]);
    let chain = chain_of(
        vec![(a, setup("a", &[60], &[KEY]))],
        &config(&[]),
        (OPEN - 600) * NS,
        None,
    );
    let mut x = Box1::new(chain, 0);
    x.drive(OPEN, OPEN + 70, |_| 100.0);
    assert_eq!(answers(&heard), vec![(1, Refused, 0)]);
    assert_eq!(
        x.rejects,
        vec![("a".to_owned(), "strategy_limit_not_set".to_owned())]
    );
}

/// A restart in the middle of the day: the new chain knows the trade is A's,
/// so A can close it and B cannot. Before the books, every exit after a
/// restart was refused as "nothing held".
#[test]
fn test_attach_strategy_books_after_a_restart_keeps_the_owner_and_lets_the_exit_through() {
    let dir = std::env::temp_dir().join(format!("tv-sdesk-restart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("books.state");
    let limits = config(&[("a", 1_000), ("b", 1_000)]);
    let (a, _) = planned(&[(1, Entry, Side::Buy)]);
    let chain = chain_of(
        vec![(a, setup("a", &[60], &[KEY]))],
        &limits,
        (OPEN - 600) * NS,
        Some(&path),
    );
    let mut x = Box1::new(chain, 0);
    x.drive(OPEN, OPEN + 80, |_| 100.0);
    assert_eq!(x.net, 10);
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let LoadedBooks::Today(s) = load_books(&path, DAY / 86_400)
            && s.holdings.len() == 1
        {
            break;
        }
        assert!(Instant::now() < end, "the position was never saved");
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(x);
    let exits: Vec<_> = (1..=4).map(|n| (n, Exit, Side::Sell)).collect();
    let (b, _) = planned(&exits);
    let (a, heard) = planned(&exits);
    let chain = chain_of(
        vec![
            (b, setup("b", &[60], &[KEY])),
            (a, setup("a", &[60], &[KEY])),
        ],
        &limits,
        (OPEN + 300) * NS,
        Some(&path),
    );
    let mut x = Box1::new(chain, 10);
    x.drive(OPEN + 300, OPEN + 560, |_| 100.0);
    assert_eq!(x.net, 0);
    assert_eq!(x.executed, vec![("a".to_owned(), true, 10)]);
    assert!(
        answers(&heard).contains(&(2, Filled, 0)) || answers(&heard).contains(&(3, Filled, 0)),
        "{:?}",
        answers(&heard)
    );
    assert!(
        x.rejects
            .contains(&("b".to_owned(), REASON_EXIT_OF_OTHER.to_owned())),
        "{:?}",
        x.rejects
    );
    // A file nobody can read: no entry today, and it is kept aside.
    let path = dir.join("junk.state");
    std::fs::write(&path, "junk").expect("write");
    let (a, _) = planned(&[]);
    let chain = chain_of(
        vec![(a, setup("a", &[60], &[KEY]))],
        &limits,
        (OPEN + 600) * NS,
        Some(&path),
    );
    let books = chain.strategy_books().expect("on");
    assert_eq!(books.entry_stop(0), Some("strategy_book_unreadable"));
    assert!(path.with_extension("unreadable").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_build_desk_and_book_members_order_by_priority_and_leave_out_by_name() {
    let e = Planned::default;
    let mut clash = setup("clash", &[60], &[KEY]);
    clash.contracts.get_mut(&KEY).expect("spec").lot_size = 2;
    let mut late = setup("late", &[60], &[KEY]);
    late.trading_day += 1;
    let built = build_desk(
        vec![
            (e(), setup("z", &[60], &[KEY])),
            (e(), setup("b", &[300, 60], &[OTHER, KEY])),
            (e(), setup("a", &[60], &[KEY])),
            (e(), setup("a", &[60], &[KEY])),
            (e(), clash),
            (e(), late),
        ],
        &config(&[("a", 7), ("b", 0)]),
    )
    .expect("desk");
    let members = built.desk.book_members(&config(&[("a", 7), ("b", 0)]));
    let seen: Vec<_> = members
        .iter()
        .map(|m| (m.name.as_str(), m.version, m.daily_loss_limit_rupees))
        .collect();
    assert_eq!(seen, vec![("a", 3, 7), ("b", 3, 0), ("z", 3, 0)]);
    assert_eq!(built.setup.engine_frames_secs, vec![60, 300]);
    assert_eq!(built.setup.universe, vec![KEY, OTHER]);
    assert_eq!(built.setup.contracts.len(), 2);
    assert_eq!(built.desk.wants(&KEY), 0b111);
    assert_eq!(built.desk.wants(&OTHER), 0b010);
    assert_eq!(built.desk.members[0].frames, vec![Some(0), None]);
    assert_eq!(built.desk.members[1].frames, vec![Some(1), Some(0)]);
    let out: Vec<_> = built.refused.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(out, vec!["a", "clash", "late"]);
    // Five of them: the fifth sits out.
    let five = ["1", "2", "3", "4", "5"].map(|n| (e(), setup(n, &[60], &[KEY])));
    let built = build_desk(five.into(), &config(&[])).expect("desk");
    assert_eq!(built.desk.members.len(), MAX_STRATEGIES);
    assert_eq!(built.refused[0].0, "5");
    assert!(build_desk(Vec::<(Planned, ChainSetup)>::new(), &config(&[])).is_err());
}

#[test]
fn test_desk_gives_each_strategy_its_own_bars_and_sends_exits_first() {
    let (a, heard_a) = planned(&[(1, Entry, Side::Buy)]);
    let (b, heard_b) = planned(&[(1, Exit, Side::Sell)]);
    let mut built = build_desk(
        vec![
            (a, setup("a", &[60], &[KEY])),
            (b, setup("b", &[300, 60], &[KEY, OTHER])),
        ],
        &config(&[("a", 1), ("b", 1)]),
    )
    .expect("desk");
    let (recipe, universe) = (built.setup.recipe.clone(), built.setup.universe.clone());
    built
        .desk
        .configure(&recipe, None, &universe)
        .expect("configure");
    let bar = |key, timeframe| BarInput {
        key,
        timeframe,
        open_ist_secs: OPEN,
        open: 1.0,
        high: 1.0,
        low: 1.0,
        close: 1.0,
        volume: 1,
    };
    let mut out = IntentSink::with_capacity(INTENT_SINK_CAPACITY);
    built.desk.on_bar(&bar(KEY, 0), &mut out);
    let got: Vec<_> = (0..out.intents().len())
        .map(|i| (out.owner(i), out.intents()[i].kind))
        .collect();
    assert_eq!(got, vec![(1, Exit), (0, Entry)], "the exit goes first");
    assert_eq!(
        built.desk.members[1].engine.bars[0].timeframe, 1,
        "60 s is b's second size"
    );
    out.clear();
    built.desk.on_bar(&bar(OTHER, 1), &mut out);
    built.desk.on_bar(&bar(KEY, 1), &mut out);
    built.desk.on_bar(&bar(KEY, 9), &mut out);
    assert!(out.intents().is_empty());
    assert_eq!(built.desk.members[0].engine.bars.len(), 1);
    assert_eq!(built.desk.members[1].engine.bars.len(), 3);
    let tick = |key| TickInput {
        key,
        exchange_time_ist_secs: 0,
        receipt_ns: 0,
        ltp: 1.0,
        cumulative_volume: 0,
        best_bid: None,
        best_ask: None,
        open_interest: None,
    };
    built.desk.on_tick(&tick(OTHER), &mut out);
    let stranger = InstrumentKey {
        security_id: KEY.security_id,
        exchange_segment: 2,
    };
    built.desk.on_tick(&tick(stranger), &mut out);
    assert_eq!(built.desk.members[0].engine.ticks, 0);
    assert_eq!(built.desk.members[1].engine.ticks, 1);
    // An answer reaches only the strategy it names.
    let mut n = OrderNotice {
        strategy: 1,
        intent_id: 1,
        key: KEY,
        exit: true,
        side: Side::Sell,
        outcome: Filled,
        asked_lots: 1,
        filled_lots: 1,
        avg_price_paise: Some(1),
        net_lots: 0,
        at_ist_ns: 0,
    };
    built.desk.on_order_update(&n);
    n.strategy = 200;
    built.desk.on_order_update(&n);
    assert!(answers(&heard_a).is_empty());
    assert_eq!(answers(&heard_b).len(), 1);
    built.desk.reset();
    built.desk.on_bar(&bar(KEY, 0), &mut out);
    assert_eq!(built.desk.members[0].engine.bars.len(), 1, "off");
}

/// A strategy on the desk that returns more orders in one call than its own
/// list holds: the extra ones are counted for the chain, once, so its warning
/// is logged as it is for a strategy that runs alone.
#[test]
fn test_regression_note_overflowed_reports_orders_past_a_strategys_own_list() {
    let plan: Vec<_> = (0..MEMBER_SINK + 4)
        .map(|_| (1, Entry, Side::Buy))
        .collect();
    let (busy, _) = planned(&plan);
    let mut built = build_desk(
        vec![(busy, setup("a", &[60], &[KEY]))],
        &config(&[("a", 1)]),
    )
    .expect("desk");
    let (recipe, universe) = (built.setup.recipe.clone(), built.setup.universe.clone());
    built
        .desk
        .configure(&recipe, None, &universe)
        .expect("configure");
    let bar = BarInput {
        key: KEY,
        timeframe: 0,
        open_ist_secs: OPEN,
        open: 1.0,
        high: 1.0,
        low: 1.0,
        close: 1.0,
        volume: 1,
    };
    let mut out = IntentSink::with_capacity(INTENT_SINK_CAPACITY);
    built.desk.on_bar(&bar, &mut out);
    assert_eq!(out.intents().len(), MEMBER_SINK);
    assert_eq!(out.overflowed(), 4);
    out.clear();
    built.desk.on_bar(&bar, &mut out);
    assert_eq!(out.overflowed(), 4, "told once");
}

#[test]
fn test_desk_configure_leaves_out_only_the_one_that_refuses() {
    let no = || Planned {
        refuse: true,
        ..Planned::default()
    };
    let c = config(&[("a", 1), ("b", 1)]);
    let mut built = build_desk(
        vec![
            (no(), setup("a", &[60], &[KEY])),
            (Planned::default(), setup("b", &[60], &[KEY])),
        ],
        &c,
    )
    .expect("desk");
    let recipe = built.setup.recipe.clone();
    assert!(built.desk.configure(&recipe, None, &[]).is_ok());
    assert!(!built.desk.members[0].on && built.desk.members[1].on);
    let r = build_desk_chain(
        vec![(no(), setup("a", &[60], &[KEY]))],
        &LiveFillConfig::default(),
        &c,
        OPEN * NS,
        None,
    );
    assert!(r.is_err(), "nobody left to run");
}

/// B asks, on a tick, to close what A opened. It is refused, B hears so and
/// the row carries B's name, and A's trade stays open, with the exit watch on
/// (it used to take B's word and sell A's trade) and off.
#[test]
fn test_regression_a_tick_exit_never_closes_anothers_trade() {
    for watch in [true, false] {
        let (mut a, heard_a) = planned(&[(1, Entry, Side::Buy)]);
        a.stop = 50.0;
        let (mut b, heard_b) = planned(&[]);
        b.tick_exit = Some(200);
        let mut chain = chain_of(
            vec![
                (a, setup("a", &[60], &[KEY])),
                (b, setup("b", &[60], &[KEY])),
            ],
            &config(&[("a", 1_000), ("b", 1_000)]),
            (OPEN - 600) * NS,
            None,
        );
        if watch {
            chain
                .enable_exit_watch(tickvault_common::config::LiveFillExitWatchConfig {
                    enabled: true,
                    ..tickvault_common::config::LiveFillExitWatchConfig::default()
                })
                .expect("rules");
        }
        let mut x = Box1::new(chain, 0);
        x.drive(OPEN, OPEN + 300, |_| 100.0);
        assert_eq!(answers(&heard_a), vec![(1, Filled, 10)], "watch={watch}");
        assert_eq!(answers(&heard_b), vec![(99, Refused, 0)], "watch={watch}");
        assert_eq!(
            x.rejects,
            vec![("b".to_owned(), "tick_intent_unsupported".to_owned())],
            "watch={watch}"
        );
        assert_eq!(x.executed, vec![("a".to_owned(), false, 10)]);
        assert_eq!(x.net, 10);
    }
}

/// A contract still held from the last run that left today's list is known to
/// the desk's chain, so it can be priced and closed.
#[test]
fn test_regression_the_desk_keeps_a_contract_that_left_the_list() {
    for held in [vec![OTHER], Vec::new()] {
        let known = u64::from(!held.is_empty());
        let mut chain = build_desk_chain_holding(
            vec![(Planned::default(), setup("a", &[60], &[KEY]))],
            &LiveFillConfig::default(),
            &config(&[("a", 1_000)]),
            (OPEN - 600) * NS,
            None,
            |list| {
                assert_eq!(list, &[KEY][..]);
                held
            },
        )
        .expect("chain");
        chain.on_position_report(&super::super::chain::PositionReport {
            signal_id: None,
            security_id: OTHER.security_id,
            segment: OTHER.exchange_segment,
            expected_shares: 0,
            runtime_net_shares: 5,
            runtime_before_shares: None,
            booked_avg_paise: None,
        });
        assert_eq!(chain.counters().position_reports, known);
    }
}

/// Regression: the process stops just after an entry was sent. The runtime
/// still books it, and nobody read its answer, so the next start found a
/// position with no owner. The stop now waits for the answer and saves.
#[test]
fn test_regression_settle_books_at_stop_keeps_the_owner_of_the_last_fill() {
    let dir = std::env::temp_dir().join(format!("tv-sdesk-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("books.state");
    let (a, _) = planned(&[(1, Entry, Side::Buy)]);
    let mut chain = chain_of(
        vec![(a, setup("a", &[60], &[KEY]))],
        &config(&[("a", 1_000)]),
        (OPEN - 600) * NS,
        Some(&path),
    );
    assert!(!chain.books_await_reports());
    let mut sent = None;
    let mut cum = 0;
    for s in OPEN..OPEN + 80 {
        cum += 1_000;
        chain.on_tap(&tap(s, s * NS + 300_000_000, 100.0, cum));
        let now = s * NS + 500_000_000;
        chain.on_pass(now, now - DAY * NS).expect("pass");
        chain.drain_outputs(|o| {
            if let ChainOutput::Cmd(PaperCmd::Execute(x)) = o {
                sent = Some(x);
            }
        });
        if sent.is_some() {
            break;
        }
    }
    let x = sent.expect("the entry was sent");
    assert!(chain.books_await_reports());
    let (tx, mut rx) = tickvault_core::websocket::frame_ring::frame_ring(4);
    let runtime = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        assert!(tx.try_send(position_report(&x, 10)).is_ok());
    });
    super::super::settle_books_at_stop(&mut chain, &mut rx);
    runtime.join().expect("runtime");
    assert!(!chain.books_await_reports());
    // The writer's thread writes what waits and ends.
    drop(chain);
    let end = Instant::now() + Duration::from_secs(20);
    let held = loop {
        if let LoadedBooks::Today(s) = load_books(&path, DAY / 86_400)
            && let Some(h) = s.holdings.first()
        {
            break h.clone();
        }
        assert!(Instant::now() < end, "the position was never saved");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!((held.owner.as_deref(), held.shares), (Some("a"), 10));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A trade opened earlier today in a contract that left the list keeps its
/// owner across the restart: its strategy is not stopped for the day and the
/// close is scored. Once nothing holds the contract any more, a saved position
/// in it still stops the strategy.
#[test]
fn test_regression_a_held_contract_off_the_list_keeps_its_strategys_book() {
    use super::super::strategy_books_state::{SavedBooks, SavedHolding, store_books};
    let dir = std::env::temp_dir().join(format!("tv-sdesk-outside-{}", std::process::id()));
    for held in [vec![OTHER], Vec::new()] {
        let known = !held.is_empty();
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("books.state");
        let saved = SavedBooks {
            day: DAY / 86_400,
            strategies: Vec::new(),
            holdings: vec![SavedHolding {
                security_id: OTHER.security_id,
                segment: OTHER.exchange_segment,
                owner: Some("a".to_owned()),
                shares: 10,
                cost_paise: 100_000,
                lot_size: 1,
                mark_paise: 10_000,
            }],
        };
        store_books(&path, &saved).expect("stored");
        let chain = build_desk_chain_holding(
            vec![(Planned::default(), setup("a", &[60], &[KEY]))],
            &LiveFillConfig::default(),
            &config(&[("a", 1_000)]),
            (OPEN - 600) * NS,
            Some(&path),
            |_| held,
        )
        .expect("chain");
        let books = chain.strategy_books().expect("on");
        let now: Vec<(u32, i64)> = books.positions().collect();
        assert_eq!(now, if known { vec![(1, 10)] } else { vec![] });
        assert_eq!(books.judge_entry(0, 0).is_ok(), known);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A asks on a tick to close its own trade. The watch does it with its own
/// order, so A's ask gets its one answer at once and A hears the close.
#[test]
fn test_regression_a_tick_exit_the_watch_takes_over_is_answered_once() {
    let (mut a, heard) = planned(&[(1, Entry, Side::Buy)]);
    a.stop = 50.0;
    a.tick_exit = Some(200);
    let mut chain = chain_of(
        vec![(a, setup("a", &[60], &[KEY]))],
        &config(&[("a", 1_000)]),
        (OPEN - 600) * NS,
        None,
    );
    chain
        .enable_exit_watch(tickvault_common::config::LiveFillExitWatchConfig {
            enabled: true,
            ..tickvault_common::config::LiveFillExitWatchConfig::default()
        })
        .expect("rules");
    let mut x = Box1::new(chain, 0);
    x.drive(OPEN, OPEN + 300, |_| 100.0);
    assert_eq!(x.net, 0, "closed");
    let mine: Vec<_> = answers(&heard)
        .into_iter()
        .filter(|a| a.0 == 99)
        .map(|a| a.1)
        .collect();
    assert_eq!(mine, vec![Refused]);
}

/// `[strategy_books]` with `[live_fill.exit_watch]`: the watch keeps one rule
/// list for the whole chain. A strategy with other exit rules than the first
/// one's sits out, by name, instead of being closed by rules it never listed;
/// with the watch off the lists are not read and both run.
#[test]
fn test_regression_other_exit_rules_never_join_under_one_exit_watch() {
    let with_rules = |name: &str, rules: &str| {
        let mut s = setup(name, &[60], &[KEY]);
        s.recipe.settings = serde_json::from_str(rules).expect("settings");
        s
    };
    let stop = r#"{"live_exits":[{"rule":"stop","distance_paise":500}]}"#;
    let time = r#"{"live_exits":[{"rule":"time_exit","after_secs":300}]}"#;
    // (exit watch on, b's rules, who runs in slot 1)
    for (watch, of_b, second) in [
        (true, time, None),
        (true, r"{}", None),
        (true, stop, Some("b")),
        (false, time, Some("b")),
    ] {
        let mut live_fill = LiveFillConfig::default();
        live_fill.exit_watch.enabled = watch;
        let chain = build_desk_chain(
            // Given last, listed first: a's rules are the ones kept.
            vec![
                (Planned::default(), with_rules("b", of_b)),
                (Planned::default(), with_rules("a", stop)),
            ],
            &live_fill,
            &config(&[("a", 1_000), ("b", 1_000)]),
            (OPEN - 600) * NS,
            None,
        )
        .expect("chain");
        let books = chain.strategy_books().expect("books");
        let name = |slot| books.recipe_of(slot).map(|(n, _)| n.to_owned());
        assert_eq!(name(0).as_deref(), Some("a"), "watch={watch} {of_b}");
        assert_eq!(name(1).as_deref(), second, "watch={watch} {of_b}");
    }
}

/// The first strategy's exit rules cannot be read: it alone sits out. It used
/// to be kept as the one to follow, so the good one was sent away and then the
/// whole start was refused.
#[test]
fn test_regression_unreadable_exit_rules_leave_out_only_their_own_strategy() {
    let with_rules = |name: &str, rules: &str| {
        let mut s = setup(name, &[60], &[KEY]);
        s.recipe.settings = serde_json::from_str(rules).expect("settings");
        s
    };
    let bad = r#"{"live_exits":[{"rule":"no_such_rule"}]}"#;
    let stop = r#"{"live_exits":[{"rule":"stop","distance_paise":500}]}"#;
    let mut live_fill = LiveFillConfig::default();
    live_fill.exit_watch.enabled = true;
    let limits = config(&[("a", 1_000), ("b", 1_000)]);
    let now = (OPEN - 600) * NS;
    let both = vec![
        (Planned::default(), with_rules("a", bad)),
        (Planned::default(), with_rules("b", stop)),
    ];
    let mut chain = build_desk_chain(both, &live_fill, &limits, now, None).expect("b runs");
    let books = chain.strategy_books().expect("books");
    assert_eq!(books.recipe_of(0).map(|(n, _)| n), Some("b"));
    assert!(books.recipe_of(1).is_none());
    chain
        .enable_exit_watch(live_fill.exit_watch)
        .expect("b's own rules");
    let alone = vec![(Planned::default(), with_rules("a", bad))];
    assert!(build_desk_chain(alone, &live_fill, &limits, now, None).is_err());
}

/// `[strategy_books]` with `[trade_diary] save_bar_values`: one strategy on
/// the desk has its candle values saved as without the desk; several give no
/// columns, because one row cannot hold two strategies' values.
#[test]
fn test_regression_one_strategy_on_the_desk_keeps_its_candle_values() {
    use tickvault_trading::brutex_host::engine::ReferenceDouble;
    let build = |names: &[&str]| {
        let mut built = build_desk(
            names
                .iter()
                .map(|n| (ReferenceDouble::new(), setup(n, &[300, 60], &[KEY])))
                .collect(),
            &config(&[]),
        )
        .expect("desk");
        let recipe = built.setup.recipe.clone();
        built
            .desk
            .configure(&recipe, None, &[KEY])
            .expect("configure");
        let mut out = IntentSink::with_capacity(INTENT_SINK_CAPACITY);
        for close in [100.0, 101.0] {
            let bar = BarInput {
                key: KEY,
                timeframe: 1,
                open_ist_secs: OPEN,
                open: close,
                high: close,
                low: close,
                close,
                volume: 1,
            };
            built.desk.on_bar(&bar, &mut out);
        }
        built.desk
    };
    let one = build(&["a"]);
    let mut got = [f64::NAN; 2];
    assert_eq!(one.value_columns().len(), 2);
    assert!(one.bar_values(KEY, 1, &mut got));
    assert_eq!(got, [101.0, 100.0]);
    assert!(!one.bar_values(KEY, 0, &mut got), "no 300 s candle yet");
    assert!(!one.bar_values(KEY, 9, &mut got), "no such candle size");
    let two = build(&["a", "b"]);
    assert!(two.value_columns().is_empty());
    assert!(!two.bar_values(KEY, 1, &mut got));
}
