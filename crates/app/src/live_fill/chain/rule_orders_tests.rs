//! Tests for paper orders named by a rule. The engine is a TEST DOUBLE that
//! asks for what the test tells it to on the bars of one instrument.

use std::collections::HashMap;

use super::*;
use crate::dhan_feed_stack::live_fill_tap::TapTick;
use crate::live_fill::chain::{ChainParams, ChainSetup, ContractSpec, PaperCmd, PaperExecution};
use tickvault_common::moneyness::OptionLeg;
use tickvault_storage::live_order_events_persistence::LiveOrderEvent;
use tickvault_trading::brutex_host::Refusal;
use tickvault_trading::brutex_host::engine::{BarInput, IntentSink, Readiness, TickInput};
use tickvault_trading::brutex_host::recipe::{ParamSnapshot, Recipe};
use tickvault_trading::brutex_host::strike_rule::{ListedLeg, RuleLimits, StrikeLadder};

/// IST midnight of a trading day (a multiple of 86,400).
const DAY: i64 = 1_779_321_600;
const NS: i64 = 1_000_000_000;
const OPEN: i64 = DAY + 33_300;

const SPOT: InstrumentKey = InstrumentKey {
    security_id: 2885,
    exchange_segment: 1,
};

const fn option(security_id: u64) -> InstrumentKey {
    InstrumentKey {
        security_id,
        exchange_segment: 2,
    }
}

/// Calls at 98, 100, 102 rupees: ids 1, 3, 5 (puts 2, 4, 6).
fn book(limits: RuleLimits) -> StrikeBook {
    let legs = [(9_800, 1), (10_000, 3), (10_200, 5)]
        .into_iter()
        .flat_map(|(strike_paise, id)| {
            [(OptionLeg::Ce, id), (OptionLeg::Pe, id + 1)].map(|(leg, id)| ListedLeg {
                strike_paise,
                leg,
                security_id: Some(id),
            })
        });
    let mut b = StrikeBook::new(limits);
    b.insert(
        SPOT,
        StrikeLadder::new("RELIANCE", 2, 20_261_229, legs).expect("a list"),
    );
    b
}

const LIMITS: RuleLimits = RuleLimits {
    max_price_age_secs: 60,
    max_spread_bps: 1_000,
};

/// What to ask on the nth bar of [`SPOT`]: kind, side and rule text.
#[derive(Debug, Default)]
struct PlanEngine {
    asks: Vec<(usize, IntentKind, Side, &'static str)>,
    bars: usize,
    cols: Vec<String>,
}

impl StrategyEngine for PlanEngine {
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
        if bar.key != SPOT {
            return;
        }
        self.bars += 1;
        for &(_, kind, side, rule) in self.asks.iter().filter(|a| a.0 == self.bars) {
            let intent = OrderIntent {
                key: bar.key,
                timeframe: 0,
                kind,
                side,
                qty_lots: 1,
                entry_price: 0.0,
                stop_loss: 0.0,
                target: 0.0,
                intent_id: 1,
                at_ist_secs: bar.open_ist_secs,
            };
            assert!(out.push_by_rule(intent, ContractRule::parse(rule).expect("rule")));
        }
    }
    fn value_columns(&self) -> &[String] {
        &self.cols
    }
    fn bar_values(&self, _key: InstrumentKey, _tf: u8, _out: &mut [f64]) -> bool {
        false
    }
    /// It keeps averages of the share only, never of an option.
    fn ready(&self, key: InstrumentKey, _tf: u8) -> Readiness {
        if key == SPOT {
            Readiness::Ready
        } else {
            Readiness::NotReady
        }
    }
}

/// `listening` is the chain's universe beside the share itself.
fn chain(
    asks: &[(usize, IntentKind, Side, &'static str)],
    listening: &[u64],
    strikes: Option<StrikeBook>,
) -> LiveFillChain<PlanEngine> {
    let recipe: Recipe = serde_json::from_str(
        r#"{"schema":"tickvault-strategy-recipe/1","name":"toy","version":3,"status":"approved","approved_by":"test","approved_at_ist":"2026-11-12T08:00:00+05:30","brutex_commit":"0000000000000000000000000000000000000000","timeframes":["1m"],"settings":{},"backtest":{}}"#,
    )
    .expect("recipe json");
    let universe: Vec<InstrumentKey> = std::iter::once(SPOT)
        .chain(listening.iter().map(|id| option(*id)))
        .collect();
    let contracts: HashMap<InstrumentKey, ContractSpec> = universe
        .iter()
        .map(|k| {
            (
                *k,
                ContractSpec {
                    tick_paise: 5,
                    lot_size: 50,
                    symbol: format!("X{}", k.security_id),
                },
            )
        })
        .collect();
    let setup = ChainSetup {
        recipe,
        snapshot: None,
        engine_frames_secs: vec![60],
        universe,
        contracts,
        trading_day: DAY / 86_400,
    };
    let params = ChainParams {
        wait_ms: 1_000,
        open_wait_ms: 2_500,
        band_bps: 1_000,
        participation_bps: 2_500,
        max_fill_seconds: 60,
        option_updates: None,
    };
    let engine = PlanEngine {
        asks: asks.to_vec(),
        ..PlanEngine::default()
    };
    let mut c = LiveFillChain::new(engine, setup, params, (OPEN - 600) * NS).expect("chain");
    c.set_strike_book(strikes);
    c
}

/// Each instrument trades once a second at `price(id, second)` rupees, or not
/// when that is 0; the clock runs on to `to + 4` seconds.
struct Feed {
    cum: HashMap<u64, u32>,
    out: Vec<ChainOutput>,
}

impl Feed {
    fn new() -> Self {
        Self {
            cum: HashMap::new(),
            out: Vec::new(),
        }
    }

    fn drive(
        &mut self,
        c: &mut LiveFillChain<PlanEngine>,
        (from, to, tail): (i64, i64, i64),
        price: impl Fn(u64, i64) -> f32,
    ) {
        let mut s = from;
        let mut now = from * NS;
        while now <= (to + tail) * NS {
            while s < to && s * NS + 300_000_000 <= now {
                for id in [2885, 1, 3, 5] {
                    let ltp = price(id, s);
                    if ltp <= 0.0 {
                        continue;
                    }
                    let cum = self.cum.entry(id).or_insert(0);
                    *cum += 1_000;
                    c.on_tap(&TapTick {
                        security_id: id,
                        receipt_ist_ns: s * NS + 300_000_000,
                        ltp,
                        exchange_secs: u32::try_from(s).expect("fits"),
                        cum_volume: *cum,
                        best_bid: ltp - 0.05,
                        best_ask: ltp + 0.05,
                        best_bid_qty: 5_000,
                        best_ask_qty: 5_000,
                        drop_seq: 0,
                        segment: if id == 2885 { 1 } else { 2 },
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
                s += 1;
            }
            c.on_pass(now, now - DAY * NS).expect("pass");
            c.drain_outputs(|o| self.out.push(o));
            now += 100_000_000;
        }
    }

    fn rows(&self, kind: LiveOrderEventKind) -> Vec<&LiveOrderEvent> {
        self.out
            .iter()
            .filter_map(|o| match o {
                ChainOutput::Event(e) if e.event == kind => Some(&**e),
                _ => None,
            })
            .collect()
    }

    fn executions(&self) -> Vec<&PaperExecution> {
        self.out
            .iter()
            .filter_map(|o| match o {
                ChainOutput::Cmd(PaperCmd::Execute(x)) => Some(&**x),
                _ => None,
            })
            .collect()
    }

    fn only_refusal(&self) -> &str {
        assert!(self.executions().is_empty());
        let rows = self.rows(LiveOrderEventKind::Reject);
        assert_eq!(rows.len(), 1, "one refusal");
        rows[0].reason.as_deref().expect("a reason")
    }
}

/// The share at 100 rupees, then 102 from the third minute; calls 5, 3, 1.
fn prices(id: u64, s: i64) -> f32 {
    match id {
        2885 if s < OPEN + 120 => 100.0,
        2885 => 102.0,
        1 => 5.0,
        3 => 3.0,
        _ => 1.0,
    }
}

const BUY_ATM: (usize, IntentKind, Side, &str) = (1, IntentKind::Entry, Side::Buy, "CE ATM");

#[test]
fn test_decide_by_rule_buys_the_named_contract_at_its_own_price() {
    let mut c = chain(&[BUY_ATM], &[1, 3, 5], Some(book(LIMITS)));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 70, 4), prices);
    let x = f.executions();
    assert_eq!(x.len(), 1);
    assert_eq!((x[0].security_id, x[0].segment.binary_code()), (3, 2));
    assert_eq!((x[0].qty, x[0].filled_qty), (50, 50));
    assert!(
        (2.9..=3.31).contains(&x[0].avg_price),
        "the option's price, not the share's: {}",
        x[0].avg_price
    );
    let decision = f.rows(LiveOrderEventKind::Decision);
    assert_eq!(decision.len(), 1);
    assert_eq!(
        decision[0].reason.as_deref(),
        Some("rule=CE ATM;spot=10000;spot_age_secs=0;atm=10000;strike=10000;expiry=20261229")
    );
    assert_eq!(
        (decision[0].symbol.as_str(), decision[0].ltp_paise),
        ("X3", Some(300))
    );
}

/// The spot moves to another strike before the exit: the exit closes the
/// contract that was bought, not the one the rule would name now, and needs
/// no strike list to do it.
#[test]
fn test_decide_by_rule_exit_closes_the_contract_it_opened() {
    let exit = (3, IntentKind::Exit, Side::Sell, "CE ATM");
    let mut c = chain(&[BUY_ATM, exit], &[1, 3, 5], Some(book(LIMITS)));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 100, 0), prices);
    assert_eq!(f.executions().len(), 1);
    c.set_strike_book(None);
    f.drive(&mut c, (OPEN + 100, OPEN + 190, 4), prices);
    let x = f.executions();
    assert_eq!(x.len(), 2);
    assert_eq!((x[1].security_id, x[1].exit), (3, true));
    assert_eq!(x[1].filled_qty, 50);
    let reasons: Vec<&str> = f
        .rows(LiveOrderEventKind::Decision)
        .iter()
        .filter_map(|e| e.reason.as_deref())
        .collect();
    assert_eq!(reasons[1], "exit_of_rule=CE ATM");
}

/// The option the rule picks is the one judged, not the share the signal came
/// from: a slow option is refused seconds after its last burst, the same order
/// goes out when the option streams, and a slow option can still be sold.
#[test]
fn test_decide_by_rule_refuses_an_option_that_is_not_updating() {
    use crate::live_fill::chain::{OptionUpdates, REASON_OPTION_NOT_UPDATING, UpdateLimits};
    let limits = Some(UpdateLimits {
        max_quiet_secs: 5,
        steady_secs: 10,
    });
    let judged = |asks: &[(usize, IntentKind, Side, &'static str)]| {
        let mut c = chain(asks, &[1, 3, 5], Some(book(LIMITS)));
        c.option_updates = OptionUpdates::new(limits, 4);
        c
    };
    // Decided at 09:16:02.5; the last burst was 09:15:56 to 09:15:58.
    let slow = |id: u64, s: i64| match s - OPEN {
        _ if id == 2885 => prices(id, s),
        0..=2 | 56..=58 => prices(id, s),
        _ => 0.0,
    };
    let mut c = judged(&[BUY_ATM]);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 70, 4), slow);
    let why = f.only_refusal();
    assert!(why.starts_with(REASON_OPTION_NOT_UPDATING), "{why}");

    let exit = (3, IntentKind::Exit, Side::Sell, "CE ATM");
    let mut c = judged(&[BUY_ATM, exit]);
    let mut f = Feed::new();
    // Streaming until it is bought, then one print about every 45 seconds.
    f.drive(&mut c, (OPEN, OPEN + 250, 4), |id, s| {
        if id == 2885 || s < OPEN + 90 || (s - OPEN) % 45 == 0 {
            prices(id, s)
        } else {
            0.0
        }
    });
    let x = f.executions();
    assert_eq!(x.len(), 2, "bought while streaming, sold while slow");
    assert_eq!((x[1].security_id, x[1].exit), (3, true));
}

/// Bought by a rule before a restart: the new process is told the contract
/// and the rule, and the rule's exit still closes it.
#[test]
fn test_decide_by_rule_exit_closes_a_trade_from_before_a_restart() {
    use crate::restart_holding::{EntryGate, Handback, HeldPosition, TradeLevels, Verdict};
    let rule = ContractRule::parse("CE ATM").expect("rule");
    let exit = (3, IntentKind::Exit, Side::Sell, "CE ATM");
    for (by_rule, exits) in [(Some((SPOT, rule)), 1), (None, 0)] {
        let mut c = chain(&[exit], &[1, 3, 5], Some(book(LIMITS)));
        let h = std::sync::Arc::new(Handback::default());
        c.enable_restart(std::sync::Arc::clone(&h));
        let run = h.begin_run(vec![HeldPosition {
            key: option(3),
            net_shares: 50,
            avg_paise: Some(300),
        }]);
        assert!(h.publish(
            run,
            Verdict {
                gate: EntryGate::Open,
                trades: vec![TradeLevels {
                    key: option(3),
                    stop_paise: None,
                    target_paise: None,
                    owed: None,
                    opened_by: Some(("toy".to_owned(), 3)),
                    contract: None,
                    by_rule,
                }],
            }
        ));
        c.apply_handback();
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 190, 4), prices);
        let x = f.executions();
        assert_eq!(x.len(), exits, "with the rule known: {by_rule:?}");
        if let Some(x) = x.first() {
            assert_eq!((x.security_id, x.exit, x.filled_qty), (3, true, 50));
        }
    }
}

/// With the restart switch on, the entry's row names the underlying, so the
/// next process can read it back.
#[test]
fn test_decide_by_rule_notes_the_underlying_when_a_restart_may_read_it() {
    use crate::restart_holding::{EntryGate, Handback, Verdict, parse_rule_note};
    let mut c = chain(&[BUY_ATM], &[1, 3, 5], Some(book(LIMITS)));
    let h = std::sync::Arc::new(Handback::default());
    c.enable_restart(std::sync::Arc::clone(&h));
    let run = h.begin_run(Vec::new());
    assert!(h.publish(
        run,
        Verdict {
            gate: EntryGate::Open,
            trades: Vec::new(),
        }
    ));
    c.apply_handback();
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 70, 4), prices);
    let decision = f.rows(LiveOrderEventKind::Decision);
    assert_eq!(decision.len(), 1);
    assert_eq!(
        parse_rule_note(decision[0].reason.as_deref()),
        Some((SPOT, ContractRule::parse("CE ATM").expect("rule")))
    );
}

#[test]
fn test_decide_by_rule_exit_with_nothing_open_is_a_named_refusal() {
    // Nothing opened; and an entry by ANOTHER rule is not this exit's.
    for asks in [
        vec![(1, IntentKind::Exit, Side::Sell, "CE ATM")],
        vec![BUY_ATM, (3, IntentKind::Exit, Side::Sell, "CE ITM-1")],
    ] {
        let mut c = chain(&asks, &[1, 3, 5], Some(book(LIMITS)));
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 190, 4), prices);
        let rows = f.rows(LiveOrderEventKind::Reject);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].reason.as_deref(), Some("exit_without_position"));
    }
}

#[test]
fn test_decide_by_rule_refuses_each_unknown_by_name() {
    let no_age = RuleLimits {
        max_price_age_secs: 0,
        ..LIMITS
    };
    let all: &[u64] = &[1, 3, 5];
    for (rule, listening, strikes, want) in [
        ("CE ATM", all, None, "strike_rules_off"),
        ("CE ATM", all, Some(book(no_age)), "strike_limits_not_set"),
        (
            "CE ATM",
            all,
            Some(StrikeBook::new(LIMITS)),
            "no_strike_list",
        ),
        // Listed, but the chain does not listen to it.
        (
            "CE ATM",
            &[1, 5][..],
            Some(book(LIMITS)),
            "contract_not_streaming",
        ),
        ("CE OTM+2", all, Some(book(LIMITS)), "past_the_last_strike"),
        (
            "CE PREMIUM 200 MISS 0",
            all,
            Some(book(LIMITS)),
            "no_premium_near_target",
        ),
    ] {
        let mut c = chain(
            &[(1, IntentKind::Entry, Side::Buy, rule)],
            listening,
            strikes,
        );
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 70, 4), prices);
        assert_eq!(f.only_refusal(), format!("strike_rule:{want}"), "{rule}");
        let decision = f.rows(LiveOrderEventKind::Decision);
        assert_eq!(decision[0].reason, Some(format!("rule={rule}")));
    }
}

/// Listened to but silent all day, and traded once but too long ago.
#[test]
fn test_decide_by_rule_refuses_a_silent_or_stale_contract() {
    let ask = [(2, IntentKind::Entry, Side::Buy, "CE ATM")];
    for (last_trade, want) in [
        (OPEN - 1, "contract_not_streaming"),
        (OPEN + 58, "contract_price_too_old"),
    ] {
        let mut c = chain(&ask, &[1, 3, 5], Some(book(LIMITS)));
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 130, 4), |id, s| {
            if id == 3 && s > last_trade {
                0.0
            } else if id == 2885 {
                100.0
            } else {
                prices(id, s)
            }
        });
        assert_eq!(f.only_refusal(), format!("strike_rule:{want}"));
    }
}

#[test]
fn test_decide_by_rule_picks_by_premium_from_the_live_quotes() {
    // Asks are 5.05, 3.05 and 1.05.
    let ask = [(1, IntentKind::Entry, Side::Buy, "CE PREMIUM 300 MISS 10")];
    let mut c = chain(&ask, &[1, 3, 5], Some(book(LIMITS)));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 70, 4), prices);
    let x = f.executions();
    assert_eq!(x.len(), 1);
    assert_eq!(x[0].security_id, 3);
}

/// The share's candle took a price late, so its close is not trusted: the
/// option order is skipped as an order on the share itself would be.
#[test]
fn test_decide_by_rule_skips_a_signal_candle_that_took_a_late_price() {
    let mut c = chain(&[BUY_ATM], &[1, 3, 5], Some(book(LIMITS)));
    let mut f = Feed::new();
    // Up to 09:16:00.9: the opening candle is closed but not yet released.
    f.drive(&mut c, (OPEN, OPEN + 61, 0), prices);
    c.on_tap(&TapTick {
        security_id: 2885,
        receipt_ist_ns: (OPEN + 61) * NS,
        ltp: 101.0,
        exchange_secs: u32::try_from(OPEN + 59).expect("fits"),
        cum_volume: 62_000,
        best_bid: 100.9,
        best_ask: 101.1,
        best_bid_qty: 1,
        best_ask_qty: 1,
        drop_seq: 0,
        segment: 1,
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
    f.drive(&mut c, (OPEN + 61, OPEN + 70, 4), prices);
    assert_eq!(f.only_refusal(), REASON_LATE_PRICE);
    assert_eq!(c.counters().late_price_skipped, 1);
}

/// `[strike_rules]` with `[live_fill]` `require_warm_history` or
/// `refuse_dirty_indicator_state`: the signal, and so the strategy's memory
/// behind it, is the share's. A weekly option has no stored history and starts
/// late, so judged on the option itself every entry by rule was refused all
/// day, and one from a damaged share candle passed.
#[test]
fn test_regression_a_rule_entry_is_judged_on_the_memory_of_the_signals_instrument() {
    use crate::live_fill::warm_gate::{REASON_NOT_WARM, REASON_STATE_DIRTY};
    const SHARE: usize = 0;
    const CALL: usize = 2;
    let run = |mut c: LiveFillChain<PlanEngine>| {
        let mut f = Feed::new();
        f.drive(&mut c, (OPEN, OPEN + 70, 4), prices);
        assert_eq!(c.signal_ki, None, "only while the order is decided");
        f
    };
    let new = || chain(&[BUY_ATM], &[1, 3, 5], Some(book(LIMITS)));

    let mut c = new().with_warm_gate(true, false);
    c.warm.set_history(SHARE, true);
    assert_eq!(run(c).executions().len(), 1, "the share is warm");
    let mut c = new().with_warm_gate(true, false);
    c.warm.set_history(CALL, true);
    assert_eq!(run(c).only_refusal(), REASON_NOT_WARM);

    let mut c = new().with_warm_gate(false, true);
    c.warm.mark_dirty(CALL);
    assert_eq!(run(c).executions().len(), 1, "the share is clean");
    let mut c = new().with_warm_gate(false, true);
    c.warm.mark_dirty(SHARE);
    assert_eq!(run(c).only_refusal(), REASON_STATE_DIRTY);
}

/// Past the day's cap a NEW contract is refused and one already open is not,
/// so an exit can always find what it has to close.
#[test]
fn test_set_strike_book_and_the_cap_on_contracts_opened_by_rule() {
    let mut c = chain(&[BUY_ATM], &[1, 3, 5], Some(book(LIMITS)));
    let other = ContractRule::parse("PE ATM").expect("rule");
    for id in 0..MAX_RULE_LEGS as u64 {
        c.rule_legs.push(RuleLeg {
            underlying: SPOT,
            rule: other,
            key: option(1_000 + id),
        });
    }
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 70, 4), prices);
    assert_eq!(f.only_refusal(), "strike_rule:too_many_rule_contracts");
    assert_eq!(c.rule_legs.len(), MAX_RULE_LEGS);
}

/// One contract, two rules: while the first holds it the second is refused;
/// once it is flat the second may buy it, and then the first rule's exit must
/// not close the second's shares.
#[test]
fn test_decide_by_rule_never_closes_another_rules_contract() {
    // From the third minute the spot is 102, so 100 is one step in the money.
    let itm = "CE ITM-1";
    let mut c = chain(
        &[BUY_ATM, (3, IntentKind::Entry, Side::Buy, itm)],
        &[1, 3, 5],
        Some(book(LIMITS)),
    );
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 190, 4), prices);
    assert_eq!(f.executions().len(), 1);
    let rows = f.rows(LiveOrderEventKind::Reject);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].reason.as_deref(),
        Some("strike_rule:contract_open_elsewhere")
    );

    let mut c = chain(
        &[
            BUY_ATM,
            (3, IntentKind::Exit, Side::Sell, "CE ATM"),
            (4, IntentKind::Entry, Side::Buy, itm),
            (5, IntentKind::Exit, Side::Sell, "CE ATM"),
            (6, IntentKind::Exit, Side::Sell, itm),
        ],
        &[1, 3, 5],
        Some(book(LIMITS)),
    );
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 370, 4), prices);
    let sent: Vec<(u64, bool)> = f
        .executions()
        .iter()
        .map(|x| (x.security_id, x.exit))
        .collect();
    assert_eq!(sent, vec![(3, false), (3, true), (3, false), (3, true)]);
    let rows = f.rows(LiveOrderEventKind::Reject);
    assert_eq!(rows.len(), 1, "only the first rule's second exit");
    assert_eq!(rows[0].reason.as_deref(), Some("exit_without_position"));
    assert_eq!(c.rule_legs.len(), 1);
}

/// While the day's feed-time alarm is on an entry by rule is refused with the
/// alarm's own reason, and an exit by rule still goes out.
#[test]
fn test_decide_by_rule_feed_time_alarm_stops_entries_not_exits() {
    let mut c = chain(&[BUY_ATM], &[1, 3, 5], Some(book(LIMITS)));
    c.safety_switch()
        .engage(c.day(), crate::trade_safety::CAUSE_A);
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 70, 4), prices);
    assert_eq!(f.only_refusal(), REASON_FEED_TIME_ALARM);
    assert_eq!(c.counters().entries_blocked_feed_time, 1);

    let exit = (3, IntentKind::Exit, Side::Sell, "CE ATM");
    let mut c = chain(&[BUY_ATM, exit], &[1, 3, 5], Some(book(LIMITS)));
    let mut f = Feed::new();
    f.drive(&mut c, (OPEN, OPEN + 100, 0), prices);
    assert_eq!(f.executions().len(), 1);
    c.safety_switch()
        .engage(c.day(), crate::trade_safety::CAUSE_A);
    f.drive(&mut c, (OPEN + 100, OPEN + 190, 4), prices);
    let x = f.executions();
    assert_eq!(x.len(), 2);
    assert!(x[1].exit);
}
