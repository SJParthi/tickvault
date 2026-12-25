//! Tests for the strategy warm-up. The engine here is a TEST DOUBLE;
//! tickvault has no strategy of its own.

use super::*;
use crate::dhan_feed_stack::live_fill_tap::TapTick;
use crate::live_fill::chain::{ChainOutput, ChainParams, ChainSetup, ContractSpec};
use crate::live_fill::warm_gate::{REASON_NOT_WARM, REASON_STATE_DIRTY};
use proptest::prelude::*;
use std::collections::{BTreeMap, HashSet};
use tickvault_storage::live_order_events_persistence::LiveOrderEventKind;
use tickvault_trading::brutex_host::Refusal;
use tickvault_trading::brutex_host::engine::{BarInput, IntentKind, OrderIntent, Side, TickInput};
use tickvault_trading::brutex_host::recipe::{ParamSnapshot, Recipe};

/// The IST day the chain trades (a multiple of 86,400 s).
const TODAY: i64 = 20_594;
const NS: i64 = NANOS_PER_SEC;
const OPEN: i64 = TODAY * SECS_PER_DAY + SESSION_OPEN_SOD;

fn stock() -> InstrumentKey {
    InstrumentKey {
        security_id: 2885,
        exchange_segment: 1,
    }
}

/// The twin's contract name today.
const TWIN_NAME: &str = "RELIANCE-28May2026-1400-CE";

/// The same id in another segment: a different instrument.
fn twin() -> InstrumentKey {
    InstrumentKey {
        security_id: 2885,
        exchange_segment: 2,
    }
}

/// Keeps every candle, asks for an order on each, and is ready on a
/// timeframe after `ready_after` candles. `configure` wipes it.
#[derive(Debug, Default)]
struct Probe {
    bars: Vec<BarInput>,
    days: Vec<(i64, bool)>,
    seen: BTreeMap<(InstrumentKey, u8), u32>,
    ready_after: u32,
    ended: bool,
    configured: u32,
    ask: Option<IntentKind>,
    cols: Vec<String>,
}

impl StrategyEngine for Probe {
    fn configure(
        &mut self,
        _recipe: &Recipe,
        _params: Option<&ParamSnapshot>,
        _universe: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        self.bars.clear();
        self.days.clear();
        self.seen.clear();
        self.ended = false;
        self.configured += 1;
        Ok(())
    }
    fn on_tick(&mut self, _tick: &TickInput, _out: &mut IntentSink) {}
    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink) {
        self.bars.push(*bar);
        *self.seen.entry((bar.key, bar.timeframe)).or_default() += 1;
        if let Some(kind) = self.ask {
            out.push(OrderIntent {
                key: bar.key,
                timeframe: bar.timeframe,
                kind,
                side: Side::Buy,
                qty_lots: 1,
                entry_price: 0.0,
                stop_loss: 0.0,
                target: 0.0,
                intent_id: 1,
                at_ist_secs: bar.open_ist_secs,
            });
        }
    }
    fn value_columns(&self) -> &[String] {
        &self.cols
    }
    fn bar_values(&self, _key: InstrumentKey, _tf: u8, _out: &mut [f64]) -> bool {
        false
    }
    fn ready(&self, key: InstrumentKey, timeframe: u8) -> Readiness {
        if self.seen.get(&(key, timeframe)).copied().unwrap_or(0) >= self.ready_after {
            Readiness::Ready
        } else {
            Readiness::NotReady
        }
    }
    fn on_history_day(&mut self, ist_day: i64, regular: bool) {
        self.days.push((ist_day, regular));
    }
    fn on_history_end(&mut self) {
        self.ended = true;
    }
}

fn setup(history: Option<&str>, frames: &[(&str, u32)], universe: &[InstrumentKey]) -> ChainSetup {
    let names: Vec<String> = frames.iter().map(|(n, _)| format!("\"{n}\"")).collect();
    let history = history.map_or_else(String::new, |h| format!(",\"history_needed\":{h}"));
    let recipe = serde_json::from_str(&format!(
        r#"{{"schema":"tickvault-strategy-recipe/1","name":"toy","version":3,"status":"approved","approved_by":"test","approved_at_ist":"2026-05-01T08:00:00+05:30","brutex_commit":"0000000000000000000000000000000000000000","timeframes":[{}],"settings":{{}},"backtest":{{}}{history}}}"#,
        names.join(",")
    ))
    .expect("recipe json");
    ChainSetup {
        recipe,
        snapshot: None,
        engine_frames_secs: frames.iter().map(|(_, s)| *s).collect(),
        universe: universe.to_vec(),
        // An option needs today's name; a stock's row says nothing here.
        contracts: universe
            .iter()
            .filter(|k| is_derivative(k.exchange_segment))
            .map(|k| {
                let spec = ContractSpec {
                    tick_paise: 5,
                    lot_size: 1,
                    symbol: TWIN_NAME.to_owned(),
                };
                (*k, spec)
            })
            .collect(),
        trading_day: TODAY,
    }
}

fn at(sod: i64) -> i64 {
    (TODAY * SECS_PER_DAY + sod) * NS
}

fn chain(engine: Probe, setup: ChainSetup, warm: bool, dirty: bool) -> LiveFillChain<Probe> {
    let params = ChainParams::from(&tickvault_common::config::LiveFillConfig::default());
    LiveFillChain::new(engine, setup, params, at(30_600))
        .expect("chain")
        .with_warm_gate(warm, dirty)
}

fn row(key: InstrumentKey, open_ist_secs: i64, price: f64, volume: u64) -> HistoryRow {
    HistoryRow {
        open_ist_secs,
        security_id: key.security_id,
        segment: key.exchange_segment,
        open: price,
        high: price + 1.0,
        low: price - 1.0,
        close: price + 0.5,
        volume,
        contract: contract_tag(TWIN_NAME),
    }
}

/// A full session of `key` on `day`, without the minutes in `skip`.
fn session(day: i64, key: InstrumentKey, skip: &[i64]) -> Vec<HistoryRow> {
    (0..i64::from(MINUTES_PER_SESSION))
        .filter(|m| !skip.contains(m))
        .map(|m| {
            let secs = day * SECS_PER_DAY + SESSION_OPEN_SOD + m * 60;
            row(key, secs, 100.0 + (m % 7) as f64, 10)
        })
        .collect()
}

#[derive(Default)]
struct Shelf(BTreeMap<i64, Vec<HistoryRow>>);

impl HistorySource for Shelf {
    fn read_day(
        &mut self,
        ist_day: i64,
        _keys: &[InstrumentKey],
        _budget: Duration,
    ) -> Result<DayRows, String> {
        self.0
            .get(&ist_day)
            .map(|rows| DayRows {
                rows: rows.clone(),
                source: "shelf",
            })
            .ok_or_else(|| "nothing stored".to_owned())
    }
}

fn need(rows: &[(&str, u32, u32)], max_missing: u32) -> String {
    let rows: Vec<String> = rows
        .iter()
        .map(|(tf, b, s)| format!(r#"{{"timeframe":"{tf}","bars":{b},"sessions":{s}}}"#))
        .collect();
    format!(
        r#"{{"max_missing_minutes_per_session":{max_missing},"special_sessions":"skip","timeframes":[{}]}}"#,
        rows.join(",")
    )
}

fn every_day_regular(_day: i64) -> DayStatus {
    DayStatus::Regular
}

fn warm(c: &mut LiveFillChain<Probe>, shelf: &mut Shelf) -> WarmReport {
    c.warm_up(shelf, &every_day_regular, &mut || at(31_000))
}

#[test]
fn test_plan_history_days_counts_regular_sessions_only_and_day_text() {
    let status = |d: i64| match TODAY - d {
        1 | 4 | 5 => DayStatus::Regular,
        2 => DayStatus::Special,
        3 => DayStatus::Closed,
        6 => DayStatus::Held,
        _ => DayStatus::Unknown,
    };
    let days = |n, special| {
        plan_history_days(n, special, TODAY, &status).map(|v| {
            v.iter()
                .map(|d| (TODAY - d.ist_day, d.regular))
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(days(0, SpecialSessions::Feed), Ok(vec![]));
    assert_eq!(
        days(2, SpecialSessions::Skip),
        Ok(vec![(4, true), (1, true)])
    );
    assert_eq!(
        days(2, SpecialSessions::Feed),
        Ok(vec![(4, true), (2, false), (1, true)])
    );
    assert!(days(4, SpecialSessions::Skip).unwrap_err().contains("held"));
    let uncovered = plan_history_days(1, SpecialSessions::Skip, TODAY, &|_| DayStatus::Unknown);
    assert!(uncovered.unwrap_err().contains("calendar"));
    let closed = plan_history_days(1, SpecialSessions::Skip, TODAY, &|_| DayStatus::Closed);
    assert!(closed.unwrap_err().contains("only 0 of 1"));
    assert_eq!(day_text(TODAY), "2026-05-21");
}

#[test]
fn test_warm_up_feeds_history_discards_orders_and_lights_each_instrument() {
    let h = need(&[("1m", 700, 2), ("5m", 0, 0)], 1);
    let s = setup(Some(&h), &[("1m", 60), ("5m", 300)], &[stock(), twin()]);
    let engine = Probe {
        ask: Some(IntentKind::Entry),
        ..Probe::default()
    };
    let mut c = chain(engine, s, true, false);
    assert_eq!(c.warm_counts(), Some((0, 2)));
    let mut shelf = Shelf::default();
    for back in 1..=2 {
        let day = TODAY - back;
        let mut rows = session(day, stock(), &[3]);
        // The twin lacks two minutes on one day: past the recipe's limit.
        rows.extend(session(day, twin(), if back == 1 { &[8, 9] } else { &[] }));
        rows.reverse();
        shelf.0.insert(day, rows);
    }
    let r = warm(&mut c, &mut shelf);
    assert_eq!(r.refused, None);
    assert_eq!((r.sessions_needed, r.days.len()), (2, 2));
    assert_eq!((r.instruments_ready, r.instruments_total), (1, 2));
    assert_eq!(c.warm_counts(), Some((1, 2)));
    assert_eq!(r.instruments[0].problem, None);
    assert_eq!(r.instruments[0].candles_fed, vec![748]);
    assert_eq!(r.instruments[0].missing_minutes, 2);
    let why = r.instruments[1].problem.as_deref().unwrap_or_default();
    assert!(why.contains("2 minutes missing"), "{why}");
    let e = c.engine();
    assert!(e.ended);
    assert_eq!(e.configured, 1, "nothing clears the memory afterwards");
    assert_eq!(e.days, vec![(TODAY - 2, true), (TODAY - 1, true)]);
    assert_eq!(e.bars.len() as u64, r.orders_discarded);
    assert!(
        e.bars.iter().all(|b| b.timeframe == 0),
        "5m asked for nothing"
    );
    let mut nothing = 0;
    c.drain_outputs(|_| nothing += 1);
    assert_eq!(nothing, 0, "no order and no row leaves the warm-up");
    // The engine is configured again on a same-day roll: every light is red.
    c.new_day(at(31_100)).expect("same day");
    assert_eq!(c.warm_counts(), Some((0, 2)));
}

/// Enough sessions are read for the candle count, on the chain's own grid.
#[test]
fn test_candles_per_session_turns_a_candle_count_into_sessions() {
    let got = candles_per_session(&[60, 300, 900], None).expect("counts");
    assert_eq!(got, vec![375, 75, 25]);
    // No session block: hours from midnight, five whole ones in a session.
    assert_eq!(candles_per_session(&[3_600], None), Ok(vec![5]));
    let h = need(&[("15m", 30, 1)], 0);
    let s = setup(Some(&h), &[("15m", 900)], &[stock()]);
    let mut c = chain(Probe::default(), s, true, false);
    let mut shelf = Shelf::default();
    shelf.0.insert(TODAY - 1, session(TODAY - 1, stock(), &[]));
    shelf.0.insert(TODAY - 2, session(TODAY - 2, stock(), &[]));
    let r = warm(&mut c, &mut shelf);
    assert_eq!((r.refused, r.sessions_needed), (None, 2));
    assert_eq!(r.instruments[0].candles_fed, vec![50]);
    assert_eq!(c.warm_counts(), Some((1, 1)));
}

#[test]
fn test_warm_up_refusals_leave_a_clean_engine_and_red_lights() {
    let h = need(&[("1m", 1, 2)], 0);
    let one = [("1m", 60u32)];
    let full = |n: i64| {
        let mut s = Shelf::default();
        for d in 1..=n {
            s.0.insert(TODAY - d, session(TODAY - d, stock(), &[]));
        }
        s
    };
    // The recipe says nothing.
    let mut c = chain(Probe::default(), setup(None, &one, &[stock()]), true, false);
    let r = warm(&mut c, &mut full(2));
    assert!(r.refused.unwrap_or_default().contains("does not say"));
    assert_eq!(c.warm_counts(), Some((0, 1)));

    // The second day cannot be read: the first day's candles are wiped.
    let mut c = chain(
        Probe::default(),
        setup(Some(&h), &one, &[stock()]),
        true,
        false,
    );
    let mut shelf = Shelf::default();
    shelf.0.insert(TODAY - 2, session(TODAY - 2, stock(), &[]));
    let r = warm(&mut c, &mut shelf);
    assert!(r.refused.unwrap_or_default().contains("nothing stored"));
    assert!(c.engine().bars.is_empty() && !c.engine().ended);
    assert_eq!(c.engine().configured, 2);

    // At or after 09:00, before the load and during it.
    let mut c = chain(
        Probe::default(),
        setup(Some(&h), &one, &[stock()]),
        true,
        false,
    );
    let nine = WARM_DEADLINE_SECS_OF_DAY;
    let r = c.warm_up(&mut full(2), &every_day_regular, &mut || at(nine));
    assert!(r.refused.unwrap_or_default().contains("started_too_late"));
    let mut clock = nine - 3;
    let r = c.warm_up(&mut full(2), &every_day_regular, &mut || {
        clock += 1;
        at(clock)
    });
    assert!(r.refused.unwrap_or_default().contains("09:00"));
    assert!(c.engine().bars.is_empty());
    assert_eq!(c.warm_counts(), Some((0, 1)));

    // A held day inside the window.
    let r = c.warm_up(&mut full(2), &|_| DayStatus::Held, &mut || at(31_000));
    assert!(r.refused.unwrap_or_default().contains("held"));

    // Stored minutes cannot make 1 s candles.
    let h = need(&[("1s", 10, 0)], 0);
    let s = setup(Some(&h), &[("1s", 1)], &[stock()]);
    let mut c = chain(Probe::default(), s, true, false);
    let r = warm(&mut c, &mut full(1));
    assert!(r.refused.unwrap_or_default().contains("cannot be made"));
}

#[test]
fn test_warm_up_with_nothing_needed_asks_only_the_engine() {
    let h = need(&[("1m", 0, 0)], 0);
    let s = setup(Some(&h), &[("1m", 60)], &[stock()]);
    let mut c = chain(Probe::default(), s, true, false);
    let r = warm(&mut c, &mut Shelf::default());
    assert_eq!((r.refused, r.instruments_ready), (None, 1));
    assert!(c.engine().ended && c.engine().bars.is_empty());
    let s = setup(Some(&h), &[("1m", 60)], &[stock()]);
    let cold = Probe {
        ready_after: 5,
        ..Probe::default()
    };
    let mut c = chain(cold, s, true, false);
    let r = warm(&mut c, &mut Shelf::default());
    assert_eq!((r.refused, r.instruments_ready), (None, 0));
    assert!(r.instruments[0].problem.is_some());
}

/// A special session the recipe wants fed: its candles inside the strategy's
/// hours reach the engine and it never counts as a session; with none there
/// (an evening Muhurat) the load is refused, never skipped quietly.
#[test]
fn test_warm_up_feeds_a_special_session_or_refuses() {
    let h = need(&[("1m", 1, 1)], 0).replace("\"skip\"", "\"feed\"");
    let status = |d: i64| match TODAY - d {
        1 => DayStatus::Special,
        _ => DayStatus::Regular,
    };
    for (first_sod, fed) in [(50_700, true), (64_800, false)] {
        let s = setup(Some(&h), &[("1m", 60)], &[stock()]);
        let mut c = chain(Probe::default(), s, true, false);
        let mut shelf = Shelf::default();
        shelf.0.insert(TODAY - 2, session(TODAY - 2, stock(), &[]));
        let special = (0..60)
            .map(|m| {
                let secs = (TODAY - 1) * SECS_PER_DAY + first_sod + m * 60;
                row(stock(), secs, 100.0, 10)
            })
            .collect();
        shelf.0.insert(TODAY - 1, special);
        let r = c.warm_up(&mut shelf, &status, &mut || at(31_000));
        if fed {
            assert_eq!(r.refused, None);
            assert_eq!(r.instruments[0].candles_fed, vec![375 + 60]);
            assert_eq!(c.engine().days, vec![(TODAY - 2, true), (TODAY - 1, false)]);
            assert_eq!(c.warm_counts(), Some((1, 1)));
        } else {
            assert!(r.refused.unwrap_or_default().contains("special session"));
            assert!(c.engine().bars.is_empty());
            assert_eq!(c.warm_counts(), Some((0, 1)));
        }
    }
}

/// Regression: the broker gives a new option the id of an expired one. The
/// old contract's candles were fed as the new one's and its light went green.
#[test]
fn test_regression_candles_of_another_contract_under_a_reused_id_are_not_fed() {
    let h = need(&[("1m", 1, 2)], 0);
    // What the older day's rows of the option carry; a stock has no check.
    for (stored, fits) in [
        (TWIN_NAME, true),
        ("RELIANCE-30Apr2026-1380-CE", false),
        ("", false),
    ] {
        let s = setup(Some(&h), &[("1m", 60)], &[stock(), twin()]);
        let mut c = chain(Probe::default(), s, true, false);
        let mut shelf = Shelf::default();
        for back in 1..=2 {
            let day = TODAY - back;
            let mut rows = session(day, stock(), &[]);
            rows.extend(session(day, twin(), &[]));
            if back == 2 {
                rows.iter_mut()
                    .for_each(|r| r.contract = contract_tag(stored));
            }
            shelf.0.insert(day, rows);
        }
        let r = warm(&mut c, &mut shelf);
        assert_eq!(r.refused, None);
        assert_eq!(r.instruments[0].problem, None, "{stored}");
        assert_eq!(r.instruments[1].ready, fits, "{stored}");
        let fed = if fits { 750 } else { 375 };
        assert_eq!(r.instruments[1].candles_fed, vec![fed], "{stored}");
        let why = r.instruments[1].problem.as_deref().unwrap_or_default();
        assert_eq!(why.contains("contract name"), !fits, "{why}");
    }
    // Stored names are cleaned for the database; today's is compared as such.
    let mut s = setup(Some(&h), &[("1m", 60)], &[twin()]);
    for c in s.contracts.values_mut() {
        c.symbol = TWIN_NAME.replace("RELIANCE", "REL,IANCE");
    }
    let mut c = chain(Probe::default(), s, true, false);
    let mut shelf = Shelf::default();
    for back in 1..=2 {
        let day = TODAY - back;
        shelf.0.insert(day, session(day, twin(), &[]));
    }
    let r = warm(&mut c, &mut shelf);
    assert_eq!((r.refused, r.instruments_ready), (None, 1));
    // Today's own name is not known: nothing can be checked, so nothing fits.
    let mut s = setup(Some(&h), &[("1m", 60)], &[twin()]);
    s.contracts.clear();
    let mut c = chain(Probe::default(), s, true, false);
    let mut shelf = Shelf::default();
    for back in 1..=2 {
        let day = TODAY - back;
        shelf.0.insert(day, session(day, twin(), &[]));
    }
    let r = warm(&mut c, &mut shelf);
    assert_eq!((r.refused, r.instruments_ready), (None, 0));
    assert!(c.engine().bars.is_empty());
}

/// Damage stays with its own instrument.
#[test]
fn test_a_damaged_duplicate_or_misplaced_candle_reddens_only_its_instrument() {
    let h = need(&[("1m", 1, 1)], 5);
    let day = TODAY - 1;
    let break_it: [fn(&mut Vec<HistoryRow>); 5] = [
        |v| v[5].high = 1.0,
        |v| v[5].close = f64::NAN,
        |v| v[5].open_ist_secs += 7,
        |v| v[5].open_ist_secs -= SECS_PER_DAY,
        |v| {
            let again = v[5];
            v.push(again);
        },
    ];
    for f in break_it {
        let s = setup(Some(&h), &[("1m", 60)], &[stock(), twin()]);
        let mut c = chain(Probe::default(), s, true, false);
        let mut bad = session(day, twin(), &[]);
        f(&mut bad);
        bad.extend(session(day, stock(), &[]));
        let mut shelf = Shelf::default();
        shelf.0.insert(day, bad);
        let r = warm(&mut c, &mut shelf);
        assert_eq!(r.refused, None);
        assert_eq!(r.instruments[0].problem, None);
        assert!(r.instruments[1].problem.is_some());
        assert_eq!(c.warm_counts(), Some((1, 2)));
    }
}

#[test]
fn test_a_price_jump_between_sessions_is_reported() {
    let h = need(&[("1m", 1, 2)], 0);
    let s = setup(Some(&h), &[("1m", 60)], &[stock()]);
    let mut c = chain(Probe::default(), s, true, false);
    let mut shelf = Shelf::default();
    shelf.0.insert(TODAY - 2, session(TODAY - 2, stock(), &[]));
    let mut halved = session(TODAY - 1, stock(), &[]);
    for r in &mut halved {
        for p in [&mut r.open, &mut r.high, &mut r.low, &mut r.close] {
            *p /= 2.0;
        }
    }
    shelf.0.insert(TODAY - 1, halved);
    let r = warm(&mut c, &mut shelf);
    let k = &r.instruments[0];
    assert!((4_900..5_300).contains(&k.largest_jump_bps), "{k:?}");
    assert_eq!(k.largest_jump_day, Some(day_text(TODAY - 1)));
    assert!(k.ready, "reported, not judged");
}

// ---- the light on the live path ----

fn tap(secs: i64, cum: u32, drop_seq: u32) -> TapTick {
    TapTick {
        security_id: 2885,
        receipt_ist_ns: secs * NS + 300_000_000,
        ltp: 100.0,
        exchange_secs: u32::try_from(secs).expect("fits"),
        cum_volume: cum,
        best_bid: 99.95,
        best_ask: 100.05,
        best_bid_qty: 100,
        best_ask_qty: 100,
        drop_seq,
        segment: 1,
        new_trade: true,
        older_trade: false,
        volume_delta: 10,
        first_bucket_volume_delta: 10,
        cumulative_restarted: false,
        stale_packet: false,
        fold_seed: false,
        fold_gap_reseed: false,
        fold_untrusted_delta: false,
    }
}

/// One trade a second over `[from, to)` seconds after 09:15 and the passes
/// that release them; returns the refusal reasons written.
fn drive(c: &mut LiveFillChain<Probe>, from: i64, to: i64, drop_seq: u32) -> Vec<String> {
    let mut reasons = Vec::new();
    for s in from..to {
        let secs = OPEN + s;
        let cum = u32::try_from((s + 1) * 10).expect("fits");
        for step in 0..4 {
            let now = secs * NS + 250_000_000 * step;
            if step == 2 {
                c.on_tap(&tap(secs, cum, drop_seq));
            }
            c.on_pass(now, now - TODAY * SECS_PER_DAY * NS)
                .expect("pass");
        }
        c.drain_outputs(|o| {
            if let ChainOutput::Event(e) = o
                && e.event == LiveOrderEventKind::Reject
            {
                reasons.push(e.reason.clone().unwrap_or_default());
            }
        });
    }
    reasons
}

fn asking(kind: IntentKind, ready_after: u32) -> Probe {
    Probe {
        ask: Some(kind),
        ready_after,
        ..Probe::default()
    }
}

/// Cold: no new entry. An exit passes the light and meets the next rule (the
/// setup has no contract facts). Off: as before.
#[test]
fn test_with_warm_gate_refuses_cold_entries_and_never_an_exit() {
    let one = || setup(None, &[("1m", 60)], &[stock()]);
    let mut c = chain(asking(IntentKind::Entry, 0), one(), true, false);
    assert_eq!(drive(&mut c, 0, 65, 0), vec![REASON_NOT_WARM]);
    let mut c = chain(asking(IntentKind::Exit, 0), one(), true, true);
    assert_eq!(drive(&mut c, 0, 65, 0), vec!["no_contract_spec"]);
    let mut c = chain(asking(IntentKind::Entry, 0), one(), false, false);
    assert_eq!(c.warm_counts(), None);
    assert_eq!(
        drive(&mut c, 0, 65, 0),
        vec!["no_contract_spec"],
        "off changes nothing"
    );
}

/// History fed, but the engine wants one more live candle: the light turns
/// green on that candle and the next order passes it.
#[test]
fn test_warm_counts_follow_the_engine_on_live_candles() {
    let h = need(&[("1m", 375, 1)], 0);
    let s = setup(Some(&h), &[("1m", 60)], &[stock()]);
    let mut c = chain(asking(IntentKind::Entry, 377), s, true, false);
    let mut shelf = Shelf::default();
    shelf.0.insert(TODAY - 1, session(TODAY - 1, stock(), &[]));
    assert_eq!(warm(&mut c, &mut shelf).refused, None);
    assert_eq!(c.warm_counts(), Some((0, 1)));
    assert_eq!(
        drive(&mut c, 0, 125, 0),
        vec![REASON_NOT_WARM, "no_contract_spec"]
    );
    assert_eq!(c.warm_counts(), Some((1, 1)));
    // No candle is counted twice where history meets the live day.
    let opens: Vec<i64> = c.engine().bars.iter().map(|b| b.open_ist_secs).collect();
    assert_eq!(opens.len(), 377);
    assert_eq!(opens.iter().collect::<HashSet<_>>().len(), 377);
    assert!(opens.is_sorted());
}

/// A late price on a candle the strategy already had: every later entry of
/// that day is refused, though the later candles are clean.
#[test]
fn test_a_late_price_keeps_the_instrument_dirty_for_the_day() {
    let s = setup(None, &[("1m", 60)], &[stock()]);
    let mut c = chain(asking(IntentKind::Entry, 0), s, false, true);
    assert_eq!(drive(&mut c, 0, 70, 0), vec!["no_contract_spec"]);
    let mut late = tap(OPEN + 10, 700, 0);
    late.receipt_ist_ns = (OPEN + 69) * NS + 800_000_000;
    late.new_trade = false;
    late.older_trade = true;
    c.on_tap(&late);
    assert_eq!(
        drive(&mut c, 70, 185, 0),
        vec![REASON_STATE_DIRTY, REASON_STATE_DIRTY]
    );
}

/// Ticks the feed lost: once the lost stretch itself has passed, the reason
/// changes from the stretch to the strategy's memory.
#[test]
fn test_a_lost_stretch_keeps_every_instrument_dirty() {
    let s = setup(None, &[("1m", 60)], &[stock()]);
    let mut c = chain(asking(IntentKind::Entry, 0), s, false, true);
    let _clean = drive(&mut c, 0, 65, 0);
    let after = drive(&mut c, 65, 425, 1);
    assert_eq!(after.last().map(String::as_str), Some(REASON_STATE_DIRTY));
    assert!(after.iter().all(|r| r != "no_contract_spec"), "{after:?}");
}

/// Quote 69 row 14 (2026-12-25): a hiccup at 09:14:10 used to refuse every
/// entry until the close, because its 60 s margin reaches past 09:15:00. Only
/// a loss seen at or after 09:15:00 does now; the first candle stays refused.
#[test]
fn test_regression_a_loss_before_the_open_does_not_cost_the_day() {
    let run = |loss_at: i64| {
        let s = setup(None, &[("1m", 60)], &[stock()]);
        let mut c = chain(asking(IntentKind::Entry, 0), s, false, true);
        for step in -240..0i64 {
            if step == loss_at * 4 {
                c.note_tap_loss(1);
            }
            let now = OPEN * NS + 250_000_000 * step;
            c.on_pass(now, now - TODAY * SECS_PER_DAY * NS)
                .expect("pass");
        }
        let split = loss_at.max(0);
        let mut reasons = drive(&mut c, 0, split, 0);
        reasons.extend(drive(&mut c, split, 425, 1));
        reasons
    };
    let early = run(-50);
    assert_eq!(early.first().map(String::as_str), Some("tick_dropped"));
    assert_eq!(early.last().map(String::as_str), Some("no_contract_spec"));
    assert!(early.iter().all(|r| r != REASON_STATE_DIRTY), "{early:?}");
    let session = run(1);
    assert_eq!(session.last().map(String::as_str), Some(REASON_STATE_DIRTY));
    assert!(
        session.iter().all(|r| r != "no_contract_spec"),
        "{session:?}"
    );
}

/// A start after 09:15 misses the morning: dirty from the first candle on.
#[test]
fn test_a_start_after_the_open_is_dirty_and_reload_for_day_keeps_the_switches() {
    let params = ChainParams::from(&tickvault_common::config::LiveFillConfig::default());
    let s = || setup(None, &[("1m", 60)], &[stock()]);
    let mut c = LiveFillChain::new(asking(IntentKind::Entry, 0), s(), params, (OPEN + 600) * NS)
        .expect("chain")
        .with_warm_gate(false, true);
    let reasons = drive(&mut c, 600, 1_000, 0);
    assert_eq!(reasons.last().map(String::as_str), Some(REASON_STATE_DIRTY));
    let c = chain(Probe::default(), s(), true, true);
    let c = c.reload_for_day(s(), at(31_000)).expect("reload");
    assert_eq!(c.warm_counts(), Some((0, 1)));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Every candle the strategy gets equals the plain fold of the stored
    /// minutes it covers, in the live order, inside the session, once.
    #[test]
    fn proptest_history_candles_equal_a_plain_fold(
        picks in proptest::collection::btree_map(
            (0i64..2, 0i64..375, 0usize..2),
            (1.0f64..500.0, 0.0f64..5.0, 0.0f64..5.0, 0.0f64..1.0, 0u64..1_000_000),
            1..160,
        )
    ) {
        let frames = [("1m", 60u32), ("3m", 180), ("5m", 300), ("15m", 900)];
        let h = need(&[("1m", 1, 2), ("3m", 1, 1), ("5m", 1, 1), ("15m", 1, 1)], 375);
        let keys = [stock(), twin()];
        let mut shelf = Shelf::default();
        shelf.0.insert(TODAY - 1, Vec::new());
        shelf.0.insert(TODAY - 2, Vec::new());
        let mut all = Vec::new();
        for ((d, m, k), (open, up, down, part, volume)) in picks {
            let day = TODAY - 2 + d;
            let low = (open - down).max(0.05);
            let r = HistoryRow {
                open_ist_secs: day * SECS_PER_DAY + SESSION_OPEN_SOD + m * 60,
                security_id: keys[k].security_id,
                segment: keys[k].exchange_segment,
                open,
                high: open + up,
                low,
                close: low + (open + up - low) * part * 0.99,
                volume,
                contract: contract_tag(TWIN_NAME),
            };
            all.push(r);
            if let Some(v) = shelf.0.get_mut(&day) {
                v.push(r);
            }
        }
        let s = setup(Some(&h), &frames, &keys);
        let mut c = chain(Probe::default(), s, true, false);
        let r = warm(&mut c, &mut shelf);
        prop_assert_eq!(&r.refused, &None);
        let got = &c.engine().bars;
        let mut want: BTreeMap<(i64, u8, InstrumentKey), BarInput> = BTreeMap::new();
        all.sort_by_key(|r| r.open_ist_secs);
        for r in &all {
            let key = InstrumentKey { security_id: r.security_id, exchange_segment: r.segment };
            for (tf, (_, secs)) in frames.iter().enumerate() {
                let size = i64::from(*secs);
                let tf = u8::try_from(tf).unwrap();
                let open = r.open_ist_secs.div_euclid(size) * size;
                let b = want.entry((open + size, tf, key)).or_insert(BarInput {
                    key, timeframe: tf, open_ist_secs: open,
                    open: r.open, high: r.high, low: r.low, close: r.close, volume: 0,
                });
                b.high = b.high.max(r.high);
                b.low = b.low.min(r.low);
                b.close = r.close;
                b.volume += r.volume;
            }
        }
        prop_assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(want.values()) {
            prop_assert_eq!(g, w);
        }
        prop_assert_eq!(r.days.iter().map(|d| d.minutes_fed).sum::<u64>(), all.len() as u64);
    }

    /// Any stored rows at all: an answer, never a panic, and a green light
    /// only for an instrument with no problem.
    #[test]
    fn proptest_warm_up_never_panics_on_any_rows(
        raw in proptest::collection::vec(
            (any::<i64>(), 0u64..3, any::<u8>(), any::<f64>(), any::<f64>(), any::<u64>()),
            0..60,
        ),
        near in proptest::collection::vec(0i64..90_000, 0..60),
    ) {
        let h = need(&[("1m", 1, 1)], 375);
        let s = setup(Some(&h), &[("1m", 60)], &[stock(), twin()]);
        let mut c = chain(Probe::default(), s, true, true);
        let mut rows: Vec<HistoryRow> = raw
            .into_iter()
            .map(|(t, id, segment, a, b, volume)| HistoryRow {
                open_ist_secs: t, security_id: 2_884 + id, segment,
                open: a, high: b, low: a, close: b, volume,
                contract: contract_tag(TWIN_NAME),
            })
            .collect();
        rows.extend(near.into_iter().map(|sod| {
            row(stock(), (TODAY - 1) * SECS_PER_DAY + sod, 50.0, u64::MAX)
        }));
        let mut shelf = Shelf::default();
        shelf.0.insert(TODAY - 1, rows);
        let r = warm(&mut c, &mut shelf);
        for k in &r.instruments {
            prop_assert_eq!(k.ready, k.problem.is_none());
        }
        let green = u32::try_from(r.instruments_ready).unwrap();
        prop_assert_eq!(c.warm_counts(), Some((green, 2)));
    }
}

/// A recipe with a session block counts its candles from 09:15 live, so its
/// history is cut from 09:15 too, and the short last candle follows its rule.
#[test]
fn test_regression_history_follows_the_recipes_session_grid() {
    for (last, a_day) in [("keep_short", 7u32), ("drop", 6)] {
        let rules: tickvault_trading::brutex_host::session_grid::SessionRules =
            serde_json::from_str(&format!(
                r#"{{"open":"09:15:00","close":"15:30:00","last_own_order":"15:08:00","square_off":"15:10:00","last_candle":"{last}","min_coverage_bps":1}}"#
            ))
            .expect("session json");
        let plan = rules.plan().expect("plan");
        assert_eq!(candles_per_session(&[3_600], Some(plan)), Ok(vec![a_day]));
        let h = need(&[("60m", 1, 1)], 0);
        let mut s = setup(Some(&h), &[("60m", 3_600)], &[stock()]);
        s.recipe.session = Some(rules);
        let mut c = chain(Probe::default(), s, true, false);
        let mut shelf = Shelf::default();
        let day = TODAY - 1;
        shelf.0.insert(day, session(day, stock(), &[]));
        let r = warm(&mut c, &mut shelf);
        assert_eq!(r.refused, None);
        assert_eq!(r.instruments[0].candles_fed, vec![a_day], "{last}");
        let opens: Vec<i64> = c.engine().bars.iter().map(|b| b.open_ist_secs).collect();
        let first = day * SECS_PER_DAY + SESSION_OPEN_SOD;
        let want: Vec<i64> = (0..i64::from(a_day)).map(|n| first + n * 3_600).collect();
        assert_eq!(opens, want, "{last}");
    }
}

/// A contract that is only held gets no light and no history: the strategy
/// never hears of it, and the count shown is the strategy's own list.
#[test]
fn test_regression_a_held_only_contract_has_no_warm_light() {
    let h = need(&[("1m", 1, 1)], 0);
    let s = setup(Some(&h), &[("1m", 60)], &[stock()]);
    let params = ChainParams::from(&tickvault_common::config::LiveFillConfig::default());
    let mut c = LiveFillChain::new_holding(Probe::default(), s, &[twin()], params, at(30_600))
        .expect("chain")
        .with_warm_gate(true, false);
    assert_eq!(c.warm_counts(), Some((0, 1)));
    let mut shelf = Shelf::default();
    shelf.0.insert(TODAY - 1, session(TODAY - 1, stock(), &[]));
    let r = warm(&mut c, &mut shelf);
    assert_eq!(r.refused, None);
    assert_eq!((r.instruments_ready, r.instruments_total), (1, 1));
    assert_eq!(c.warm_counts(), Some((1, 1)));
}
