//! The approval replay for a recipe with a `session` block: the check candles
//! go through the engine in the order the live chain hands them over, and
//! after the last candle of each candle time the engine hears
//! `on_candle_end`, as it does live. Without this, a strategy that ranks its
//! whole list at a candle end could never pass the replay, and one that
//! misread the bell would pass it.
//!
//! What it asks of the published `check_candles.csv` (contract §3.3): rows
//! ordered by candle END, then by the recipe's timeframe order, then by
//! instrument, and every candle cut from the session open. A signal decided at
//! a candle end sits on the row of its own instrument's candle of that
//! timeframe and end.
//!
//! Honest limits: the coverage is always whole here (the files cannot say
//! which instrument was silent), and `on_clock` is not rung, since the files
//! have no row for a clock time.
//!
//! O(rows × (value columns + candle sizes)) once per load, cold.

// O(1) EXEMPT: begin — cold path: runs once before the market opens (or in the dry-run CLI), never per tick.
use super::check_files::{CheckBar, CheckValues, SignalRow};
use super::engine::{CandleEnd, Coverage, IntentSink, OrderIntent, StrategyEngine};
use super::recipe::{CHECK_CANDLES, CHECK_SIGNALS};
use super::replay::{
    ReplayReport, bar_input, bar_start_secs, bar_timeframe, check_row_counts, check_signal_row,
    check_value_header, check_value_row, mm,
};
use super::session_grid::{CandleEndSchedule, LastCandle, SessionPlan, timeframe_secs};
use super::strike_rule::ContractRule;
use super::{InstrumentKey, Refusal};

const SECS_PER_DAY: i64 = 86_400;

/// One check candle with its times worked out.
struct Row<'a> {
    bar: &'a CheckBar,
    timeframe: u8,
    start: i64,
    end: i64,
}

fn bad_row(bar: &CheckBar, detail: String) -> Refusal {
    Refusal::BadCheckFile {
        name: CHECK_CANDLES.to_owned(),
        row: bar.row,
        detail,
    }
}

/// The recipe's timeframes as seconds.
///
/// # Errors
/// A label that is not `<n>s`, `<n>m` or `<n>h`.
fn sizes_of(timeframes: &[String]) -> Result<Vec<u32>, Refusal> {
    timeframes
        .iter()
        .map(|t| {
            timeframe_secs(t)
                .ok_or_else(|| Refusal::BadRecipe(format!("timeframe {t:?} is not a whole size")))
        })
        .collect()
}

/// Every row's timeframe, start and end, refusing one that is off the session
/// grid or out of hand-over order.
fn place_rows<'a>(
    timeframes: &[String],
    sizes: &[u32],
    plan: SessionPlan,
    candles: &'a [CheckBar],
) -> Result<Vec<Row<'a>>, Refusal> {
    let mut rows: Vec<Row<'a>> = Vec::with_capacity(candles.len());
    for bar in candles {
        let timeframe = bar_timeframe(timeframes, bar)?;
        let size = sizes[usize::from(timeframe)];
        let start = bar_start_secs(bar)?;
        let end = match plan.span.candle_at(start, size) {
            Some((s, e)) if s == start => e,
            _ => {
                return Err(bad_row(
                    bar,
                    format!(
                        "no {} candle starts at {}: candles are cut from the session open",
                        bar.timeframe, bar.ts_ist
                    ),
                ));
            }
        };
        if plan.last_candle == LastCandle::Drop && end - start < i64::from(size) {
            return Err(bad_row(
                bar,
                "a short last candle, which the recipe drops".to_owned(),
            ));
        }
        if let Some(p) = rows.last()
            && (p.end, p.timeframe, p.bar.key) >= (end, timeframe, bar.key)
        {
            return Err(bad_row(
                bar,
                "rows must be ordered by candle end, timeframe, instrument".to_owned(),
            ));
        }
        rows.push(Row {
            bar,
            timeframe,
            start,
            end,
        });
    }
    Ok(rows)
}

/// What the engine asked for on one row, and the contract rule its first
/// intent names (a second intent refuses the row anyway).
#[derive(Debug, Clone, Default)]
struct Asked {
    intents: Vec<OrderIntent>,
    rule: Option<ContractRule>,
}

impl Asked {
    fn take(&mut self, more: &[OrderIntent], rule: Option<ContractRule>) {
        if self.intents.is_empty() {
            self.rule = rule;
        }
        self.intents.extend_from_slice(more);
    }
}

/// Rings one candle end and files what the engine asked for under the row of
/// the instrument's own candle.
fn ring<E: StrategyEngine + ?Sized>(
    engine: &mut E,
    end: &CandleEnd,
    group: &[Row<'_>],
    asked: &mut [Asked],
    sink: &mut IntentSink,
) -> Result<(), Refusal> {
    sink.clear();
    engine.on_candle_end(end, sink);
    for (j, g) in sink.intents().iter().enumerate() {
        let Some(i) = group
            .iter()
            .position(|r| r.bar.key == g.key && r.timeframe == end.timeframe)
        else {
            return Err(mm(
                CHECK_SIGNALS,
                0,
                "-",
                Some(g.key),
                "signal at a candle end",
                "an instrument with a candle there",
                format!("candle end {}", end.end_ist_secs),
            ));
        };
        asked[i].take(&[*g], sink.rule_of(j));
    }
    Ok(())
}

/// Rings every candle end up to `upto`; `expected` is the instrument count.
fn ring_until<E: StrategyEngine + ?Sized>(
    engine: &mut E,
    (schedule, upto, expected): (&mut CandleEndSchedule, i64, u32),
    group: &[Row<'_>],
    asked: &mut [Asked],
    sink: &mut IntentSink,
) -> Result<(), Refusal> {
    while schedule.next_end() <= upto {
        let Some(due) = schedule.pop() else { break };
        let candles = group
            .iter()
            .filter(|r| r.timeframe == due.timeframe && r.end == due.end_ist_secs)
            .count();
        let end = CandleEnd {
            timeframe: due.timeframe,
            start_ist_secs: due.start_ist_secs,
            end_ist_secs: due.end_ist_secs,
            coverage: Coverage {
                expected,
                candles: u32::try_from(candles).unwrap_or(u32::MAX),
                ..Coverage::default()
            },
            usable: true,
        };
        ring(engine, &end, group, asked, sink)?;
    }
    Ok(())
}

/// Replays the check files with the candle-end bells. Each day is rung from
/// its first row's candle end to its last row's, every size, traded or not.
///
/// # Errors
/// The first difference from the check files, a row off the session grid or
/// out of order, or a timeframe label that is not a whole size.
pub fn replay_with_candle_ends<E: StrategyEngine + ?Sized>(
    engine: &mut E,
    timeframes: &[String],
    plan: SessionPlan,
    (candles, values, signals): (&[CheckBar], &CheckValues, &[SignalRow]),
) -> Result<ReplayReport, Refusal> {
    if candles.is_empty() {
        return Err(Refusal::EmptyCandles);
    }
    check_value_header(engine, values)?;
    let sizes = sizes_of(timeframes)?;
    let rows = place_rows(timeframes, &sizes, plan, candles)?;
    let mut keys: Vec<InstrumentKey> = candles.iter().map(|b| b.key).collect();
    keys.sort_unstable();
    keys.dedup();
    let expected = u32::try_from(keys.len()).unwrap_or(u32::MAX);

    let n = rows.len();
    let mut sink = IntentSink::with_capacity(keys.len().max(8));
    let mut got_values = vec![0.0_f64; values.columns.len()];
    let mut report = ReplayReport::default();
    let mut day = i64::MIN;
    let mut schedule: Option<CandleEndSchedule> = None;
    let mut first = 0usize;
    while first < n {
        let group_end = rows[first].end;
        let last = first + rows[first..].partition_point(|r| r.end == group_end);
        let group = &rows[first..last];
        // `end - 1` is inside the candle whatever the size, midnight included.
        let group_day = group_end.saturating_sub(1).div_euclid(SECS_PER_DAY);
        if group_day != day {
            day = group_day;
            schedule = Some(CandleEndSchedule::new(plan, &sizes, day, group_end - 1)?);
        }
        let mut asked: Vec<Asked> = vec![Asked::default(); group.len()];
        // Candle times nobody traded in, before this one.
        if let Some(s) = schedule.as_mut() {
            ring_until(
                engine,
                (s, group_end - 1, expected),
                &[],
                &mut [],
                &mut sink,
            )?;
        }
        for (k, r) in group.iter().enumerate() {
            sink.clear();
            engine.on_bar(&bar_input(r.bar, r.timeframe, r.start), &mut sink);
            asked[k].take(sink.intents(), sink.rule_of(0));
            report.bars += 1;
            report.values_checked += check_value_row(
                engine,
                values,
                (first + k, n),
                r.bar,
                r.timeframe,
                &mut got_values,
            )?;
        }
        if let Some(s) = schedule.as_mut() {
            ring_until(
                engine,
                (s, group_end, expected),
                group,
                &mut asked,
                &mut sink,
            )?;
        }
        for (k, r) in group.iter().enumerate() {
            check_signal_row(
                signals,
                (first + k, n),
                r.bar,
                (r.timeframe, r.start),
                (&asked[k].intents, asked[k].rule),
            )?;
            report.signals_checked += 1;
        }
        first = last;
    }
    check_row_counts(values, signals, n)?;
    Ok(report)
}

// O(1) EXEMPT: end
#[cfg(test)]
#[path = "candle_end_replay_tests.rs"]
mod tests;
