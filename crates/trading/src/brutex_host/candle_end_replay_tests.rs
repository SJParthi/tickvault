//! The approval replay with candle-end bells. The engine is a TEST DOUBLE: at
//! each candle end it buys the instrument with the most volume in that candle.

// O(1) EXEMPT: begin — test module (compiled only under #[cfg(test)]).
use proptest::prelude::*;

use super::*;
use crate::brutex_host::check_files::{SignalKind, ValueRowExpected};
use crate::brutex_host::engine::{BarInput, IntentKind, Side, TickInput};
use crate::brutex_host::recipe::{ParamSnapshot, Recipe};
use crate::brutex_host::session_grid::SessionRules;

fn plan() -> SessionPlan {
    SessionRules {
        open: "09:15:00".to_owned(),
        close: "15:30:00".to_owned(),
        last_own_order: "15:08:00".to_owned(),
        square_off: "15:10:00".to_owned(),
        last_candle: LastCandle::KeepShort,
        min_coverage_bps: 9_000,
    }
    .plan()
    .unwrap()
}

#[derive(Default)]
struct TopVolume {
    cols: Vec<String>,
    /// `(instrument, start, volume, close)` handed over since the last ring.
    pending: Vec<(InstrumentKey, i64, u64, f64)>,
    last: f64,
    rings: Vec<CandleEnd>,
    /// Decide on the first candle instead of waiting for the bell.
    hasty: bool,
}

impl TopVolume {
    fn new() -> Self {
        Self {
            cols: vec!["close".to_owned()],
            ..Self::default()
        }
    }
    fn buy(key: InstrumentKey, start: i64) -> OrderIntent {
        OrderIntent {
            key,
            timeframe: 0,
            kind: IntentKind::Entry,
            side: Side::Buy,
            qty_lots: 1,
            entry_price: 0.0,
            stop_loss: 0.0,
            target: 0.0,
            intent_id: 0,
            at_ist_secs: start,
        }
    }
}

impl StrategyEngine for TopVolume {
    fn configure(
        &mut self,
        _r: &Recipe,
        _p: Option<&ParamSnapshot>,
        _u: &[InstrumentKey],
    ) -> Result<(), Refusal> {
        Ok(())
    }
    fn on_tick(&mut self, _t: &TickInput, _out: &mut IntentSink) {}
    fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink) {
        self.last = bar.close;
        if bar.timeframe != 0 {
            return;
        }
        if self.hasty && self.pending.is_empty() {
            out.push(Self::buy(bar.key, bar.open_ist_secs));
        }
        self.pending
            .push((bar.key, bar.open_ist_secs, bar.volume, bar.close));
    }
    fn on_candle_end(&mut self, end: &CandleEnd, out: &mut IntentSink) {
        self.rings.push(*end);
        if end.timeframe != 0 {
            return;
        }
        let top = self.pending.iter().max_by_key(|p| p.2).copied();
        self.pending.clear();
        if let Some((key, start, ..)) = top
            && !self.hasty
        {
            assert_eq!(start, end.start_ist_secs, "only this candle time's bars");
            out.push(Self::buy(key, start));
        }
    }
    fn value_columns(&self) -> &[String] {
        &self.cols
    }
    fn bar_values(&self, _k: InstrumentKey, _tf: u8, out: &mut [f64]) -> bool {
        out[0] = self.last;
        true
    }
}

fn key(id: u64) -> InstrumentKey {
    InstrumentKey {
        security_id: id,
        exchange_segment: 2,
    }
}

type Files = (Vec<CheckBar>, CheckValues, Vec<SignalRow>);

/// `(time, id, timeframe, volume, bought)` rows as the three check files.
fn files(rows: &[(&str, u64, &str, u64, bool)]) -> Files {
    let mut c = Vec::new();
    let mut v = Vec::new();
    let mut s = Vec::new();
    for (i, &(t, id, tf, volume, bought)) in rows.iter().enumerate() {
        let ts_ist = format!("2026-05-21T{t}");
        let row = i + 2;
        c.push(CheckBar {
            row,
            ts_ist: ts_ist.clone(),
            key: key(id),
            timeframe: tf.to_owned(),
            open: 10.0,
            high: 10.0,
            low: 10.0,
            close: 10.0,
            volume,
        });
        v.push(ValueRowExpected {
            row,
            ts_ist: ts_ist.clone(),
            key: key(id),
            timeframe: tf.to_owned(),
            values: vec![10.0],
        });
        s.push(SignalRow {
            row,
            ts_ist,
            key: key(id),
            timeframe: tf.to_owned(),
            signal: if bought {
                SignalKind::Entry
            } else {
                SignalKind::None
            },
            side: if bought { "buy" } else { "" }.to_owned(),
            qty_lots: u32::from(bought),
            entry_price: 0.0,
            stop_loss: 0.0,
            target: 0.0,
            contract_rule: None,
        });
    }
    let v = CheckValues {
        columns: vec!["close".to_owned()],
        rows: v,
    };
    (c, v, s)
}

fn run(engine: &mut TopVolume, f: &Files) -> Result<ReplayReport, Refusal> {
    let tfs = ["2m".to_owned(), "10m".to_owned()];
    replay_with_candle_ends(engine, &tfs, plan(), (&f.0, &f.1, &f.2))
}

/// The winner is known only once every row of the candle time is in: the
/// larger volume comes last. A quiet candle time still rings, and the two
/// sizes ending at 09:25 ring together, the first timeframe first.
#[test]
fn test_replay_with_candle_ends_rings_after_the_last_row_of_each_candle_time() {
    let f = files(&[
        ("09:15:00", 1, "2m", 5, false),
        ("09:15:00", 2, "2m", 9, true),
        // 09:17-09:19 nobody traded.
        ("09:19:00", 1, "2m", 7, true),
        ("09:23:00", 2, "2m", 3, true),
        ("09:15:00", 1, "10m", 12, false),
        ("09:15:00", 2, "10m", 12, false),
    ]);
    let mut e = TopVolume::new();
    let r = run(&mut e, &f).unwrap();
    assert_eq!((r.bars, r.values_checked, r.signals_checked), (6, 6, 6));
    let sods: Vec<(u8, i64, u32)> = e
        .rings
        .iter()
        .map(|c| {
            (
                c.timeframe,
                (c.end_ist_secs % 86_400 - 33_300) / 60,
                c.coverage.candles,
            )
        })
        .collect();
    assert_eq!(
        sods,
        vec![
            (0, 2, 2),
            (0, 4, 0),
            (0, 6, 1),
            (0, 8, 0),
            (0, 10, 1),
            (1, 10, 2)
        ]
    );
    assert!(e.rings.iter().all(|c| c.usable && c.coverage.expected == 2));
}

/// An engine that ranks before everyone is in picks the wrong winner, and the
/// replay says so.
#[test]
fn test_replay_with_candle_ends_refuses_an_engine_that_does_not_wait() {
    let f = files(&[
        ("09:15:00", 1, "2m", 5, false),
        ("09:15:00", 2, "2m", 9, true),
    ]);
    let mut e = TopVolume {
        hasty: true,
        ..TopVolume::new()
    };
    assert!(matches!(run(&mut e, &f), Err(Refusal::Replay(_))));
}

#[test]
fn test_replay_with_candle_ends_refuses_rows_off_the_grid_or_out_of_order() {
    let bad = |rows: &[(&str, u64, &str, u64, bool)]| {
        matches!(
            run(&mut TopVolume::new(), &files(rows)),
            Err(Refusal::BadCheckFile { .. })
        )
    };
    // Cut from midnight: 09:16, 09:20.
    assert!(bad(&[("09:16:00", 1, "2m", 5, true)]));
    assert!(bad(&[("09:20:00", 1, "10m", 5, false)]));
    assert!(bad(&[("09:13:00", 1, "2m", 5, true)]), "before the open");
    // Ordered by start instead of end.
    assert!(bad(&[
        ("09:15:00", 1, "10m", 12, false),
        ("09:15:00", 1, "2m", 5, true),
    ]));
    // Instruments out of order inside one candle time.
    assert!(bad(&[
        ("09:15:00", 2, "2m", 9, true),
        ("09:15:00", 1, "2m", 5, false),
    ]));
    assert!(bad(&[("09:15:00", 1, "4m", 5, false)]), "not in the recipe");
    let none: Files = files(&[]);
    assert_eq!(
        run(&mut TopVolume::new(), &none),
        Err(Refusal::EmptyCandles)
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Random volumes with quiet instruments and quiet candle times: the
    /// ranking engine passes when the files name each candle time's largest
    /// volume, and moving one purchase to another row is refused.
    #[test]
    fn proptest_replay_with_candle_ends_accepts_the_true_winner_only(
        volumes in proptest::collection::vec(
            proptest::collection::vec(0u64..50, 4),
            1..12,
        ),
        wrong in any::<proptest::sample::Index>(),
    ) {
        // 0 is no trade, so no row. Volume times ten plus the instrument, so
        // no two are equal.
        let mut table: Vec<(String, u64, u64, bool)> = Vec::new();
        for (k, candle) in volumes.iter().enumerate() {
            let minute = 15 + 2 * k;
            let t = format!("09:{minute:02}:00");
            let rows: Vec<(u64, u64)> = (1u64..)
                .zip(candle)
                .filter(|(_, v)| **v > 0)
                .map(|(id, v)| (id, v * 10 + id))
                .collect();
            let best = rows.iter().map(|r| r.1).max();
            table.extend(
                rows.iter()
                    .map(|&(id, v)| (t.clone(), id, v, Some(v) == best)),
            );
        }
        prop_assume!(!table.is_empty());
        let run_table = |table: &[(String, u64, u64, bool)]| {
            let rows: Vec<(&str, u64, &str, u64, bool)> = table
                .iter()
                .map(|(t, id, v, b)| (t.as_str(), *id, "2m", *v, *b))
                .collect();
            run(&mut TopVolume::new(), &files(&rows))
        };
        prop_assert_eq!(run_table(&table).map(|r| r.bars), Ok(table.len()));
        let i = wrong.index(table.len());
        table[i].3 = !table[i].3;
        prop_assert!(matches!(run_table(&table), Err(Refusal::Replay(_))));
    }
}
// O(1) EXEMPT: end
