//! What a strategy saw on each finished candle.
//!
//! The chain's thread copies the strategy's own values for the candle into a
//! fixed-size record and pushes it to a ring that is allocated once: no
//! allocation, no lock, no wait, O(values) with at most [`MAX_VALUE_COLUMNS`].
//! It runs once per finished strategy candle, never per tick. A separate task
//! writes the records to `strategy_bar_values`. A full ring drops the record,
//! counts it and says so; the chain never waits.
//!
//! Honest limits: the values are what the strategy reports through
//! `bar_values`, so words like "trend up" are saved only if the strategy
//! reports them as numbers; a candle the strategy was not shown has no row; a
//! strategy with more than [`MAX_VALUE_COLUMNS`] values, or two values whose
//! names become the same column, is not saved at all (one coded line).

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{error, info, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_core::websocket::frame_ring::{
    FrameRingReceiver, FrameRingSender, frame_ring_poll_only,
};
use tickvault_storage::ilp_overflow::count_given_up_rows;
use tickvault_storage::off_worker::off_worker;
use tickvault_storage::strategy_diary_persistence::{
    STRATEGY_BAR_VALUES_TABLE, StrategyBarRow, StrategyDiaryWriter,
    ensure_strategy_bar_values_table, value_column_names,
};
use tickvault_trading::brutex_host::engine::{BarInput, IntentKind, IntentSink, StrategyEngine};
use tickvault_trading::brutex_host::recipe::Recipe;

use super::store::{ROWS_PER_SEND, send_rows};
use super::{ENSURE_ATTEMPT_TIMEOUT_SECS, ist_day_of_nanos};
use crate::live_order_events_boot::ensure_retry_secs;

/// Most value columns saved for one strategy.
pub const MAX_VALUE_COLUMNS: usize = 64;
/// Smallest and largest ring, in candles.
const RING_MIN: usize = 16_384;
const RING_MAX: usize = 65_536;
/// How often the writer looks for finished candles.
const POLL_MILLIS: u64 = 500;

const NANOS_PER_SEC: i64 = 1_000_000_000;

/// One finished candle as the strategy saw it. Fixed size, `Copy`.
#[derive(Clone, Copy, Debug)]
pub struct BarRecord {
    pub end_ist_secs: i64,
    pub open_ist_secs: i64,
    pub security_id: u64,
    pub segment_code: u8,
    pub timeframe: u8,
    pub ready: bool,
    pub entries: u16,
    pub exits: u16,
    pub values: [f64; MAX_VALUE_COLUMNS],
}

impl BarRecord {
    fn decision(&self) -> &'static str {
        match (self.entries > 0, self.exits > 0) {
            (false, false) => "none",
            (true, false) => "entry",
            (false, true) => "exit",
            (true, true) => "both",
        }
    }
}

/// The names that go on every row, from the recipe.
#[derive(Clone, Debug)]
pub struct BarLabels {
    pub recipe: String,
    pub recipe_version: i32,
    pub engine_commit: String,
    pub timeframes: Vec<String>,
}

impl BarLabels {
    /// The labels of `recipe`.
    #[must_use]
    pub fn from_recipe(recipe: &Recipe) -> Self {
        Self {
            recipe: recipe.name.clone(),
            recipe_version: super::recipe_version(recipe),
            engine_commit: recipe.brutex_commit.clone(),
            timeframes: recipe.timeframes.clone(),
        }
    }
}

/// The chain's half.
#[derive(Debug)]
pub struct BarTap {
    tx: FrameRingSender<BarRecord>,
    /// The table's value columns, set once from the first candle.
    columns: OnceLock<Result<Vec<String>, String>>,
    dropped: AtomicU64,
}

impl BarTap {
    /// The tap and the writer's half. Allocates the ring once.
    #[must_use]
    pub fn new(instruments: usize, frames: usize) -> (Self, FrameRingReceiver<BarRecord>) {
        // Every instrument's candles finish together; room for two rounds.
        let capacity = instruments
            .saturating_mul(frames)
            .saturating_mul(2)
            .clamp(RING_MIN, RING_MAX);
        // The writer polls via `try_recv`, so a poll-only ring skips the
        // `SeqCst` fence and wake path on every push.
        let (tx, rx) = frame_ring_poll_only::<BarRecord>(capacity);
        (
            Self {
                tx,
                columns: OnceLock::new(),
                dropped: AtomicU64::new(0),
            },
            rx,
        )
    }

    /// The value columns, once the first candle came.
    fn columns(&self) -> Option<&Result<Vec<String>, String>> {
        self.columns.get()
    }

    /// Records the candle the engine was just shown. See the module docs.
    pub fn push<E: StrategyEngine + ?Sized>(
        &self,
        engine: &E,
        input: &BarInput,
        end_ist_secs: i64,
        sink: &IntentSink,
    ) {
        // The names never change after the engine is set up, so they are
        // cleaned once, on the first candle.
        let columns = self.columns.get_or_init(|| {
            let names = engine.value_columns();
            if names.len() > MAX_VALUE_COLUMNS {
                return Err(format!(
                    "{} value columns, at most {MAX_VALUE_COLUMNS} can be saved",
                    names.len()
                ));
            }
            value_column_names(names)
        });
        let Ok(columns) = columns else {
            return;
        };
        let mut record = BarRecord {
            end_ist_secs,
            open_ist_secs: input.open_ist_secs,
            security_id: input.key.security_id,
            segment_code: input.key.exchange_segment,
            timeframe: input.timeframe,
            ready: false,
            entries: 0,
            exits: 0,
            values: [f64::NAN; MAX_VALUE_COLUMNS],
        };
        let Some(values) = record.values.get_mut(..columns.len()) else {
            return;
        };
        record.ready = engine.bar_values(input.key, input.timeframe, values);
        for intent in sink.intents() {
            match intent.kind {
                IntentKind::Entry => record.entries = record.entries.saturating_add(1),
                IntentKind::Exit => record.exits = record.exits.saturating_add(1),
            }
        }
        if self.tx.try_send(record).is_err() {
            let n = self
                .dropped
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            count_given_up_rows(STRATEGY_BAR_VALUES_TABLE, 1);
            if n.is_power_of_two() {
                error!(
                    code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                    source = "trade_diary_candle_dropped",
                    dropped_so_far = n,
                    "AUDIT-06: the diary's candle queue is full; a candle's strategy values \
                     were not saved (no order is affected)"
                );
            }
        }
    }
}

/// How many candles one IST day may still save. Pure.
#[derive(Clone, Copy, Debug)]
pub struct DayAllowance {
    day: i64,
    used: u32,
    max: u32,
    told: bool,
}

/// What [`DayAllowance::take`] says about one candle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allow {
    Save,
    Skip,
    /// The first candle skipped that day.
    SkipAndSay,
}

impl DayAllowance {
    /// `max` rows a day.
    #[must_use]
    pub const fn new(max: u32) -> Self {
        Self {
            day: i64::MIN,
            used: 0,
            max,
            told: false,
        }
    }

    /// Counts one candle of IST day number `day`. O(1).
    pub fn take(&mut self, day: i64) -> Allow {
        if day != self.day {
            *self = Self {
                day,
                ..Self::new(self.max)
            };
        }
        if self.used < self.max {
            self.used += 1;
            return Allow::Save;
        }
        if self.told {
            return Allow::Skip;
        }
        self.told = true;
        Allow::SkipAndSay
    }
}

/// Appends `r` as a row.
fn append_record(
    writer: &mut StrategyDiaryWriter,
    r: &BarRecord,
    labels: &BarLabels,
    columns: &[String],
) -> anyhow::Result<()> {
    let security_id = i64::try_from(r.security_id)?;
    let timeframe = labels
        .timeframes
        .get(usize::from(r.timeframe))
        .map_or("unknown", String::as_str);
    writer.append_bar(&StrategyBarRow {
        ts_ist_nanos: r.end_ist_secs.saturating_mul(NANOS_PER_SEC),
        bar_open_ist_nanos: r.open_ist_secs.saturating_mul(NANOS_PER_SEC),
        security_id,
        segment_code: r.segment_code,
        timeframe,
        recipe: &labels.recipe,
        recipe_version: labels.recipe_version,
        engine_commit: &labels.engine_commit,
        ready: r.ready,
        decision: r.decision(),
        intents: i32::from(r.entries).saturating_add(i32::from(r.exits)),
        columns,
        values: r.values.get(..columns.len()).unwrap_or_default(),
    })
}

/// Writes the recorded candles, for the life of the process. Cold: its own
/// task, at most [`ROWS_PER_SEND`] rows a request.
// TEST-EXEMPT: endless task loop; the allowance, the row, shutdown drain and sending are tested through DayAllowance, append_record, send_rows and run_bar_writer_with_shutdown.
pub async fn run_bar_writer(
    tap: &'static BarTap,
    rx: FrameRingReceiver<BarRecord>,
    labels: BarLabels,
    rows_per_day_max: u32,
    questdb: QuestDbConfig,
) {
    let (_stop_tx, stop_rx) = watch::channel(false);
    run_bar_writer_with_shutdown(tap, rx, labels, rows_per_day_max, questdb, stop_rx).await;
}

/// Drains `rx` and counts any queued candle records that could not be saved
/// during shutdown.
fn count_unflushed_on_shutdown(
    waiting_len: usize,
    rx: &mut FrameRingReceiver<BarRecord>,
    allowance: &mut DayAllowance,
) -> usize {
    let mut lost = waiting_len;
    while let Some(r) = rx.try_recv() {
        let day = ist_day_of_nanos(r.end_ist_secs.saturating_mul(NANOS_PER_SEC));
        if allowance.take(day) == Allow::Save {
            lost = lost.saturating_add(1);
        }
    }
    lost
}

/// [`run_bar_writer`] with graceful shutdown drain + flush via `shutdown_rx`.
pub(super) async fn run_bar_writer_with_shutdown(
    tap: &BarTap,
    mut rx: FrameRingReceiver<BarRecord>,
    labels: BarLabels,
    rows_per_day_max: u32,
    questdb: QuestDbConfig,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut poll = tokio::time::interval(Duration::from_millis(POLL_MILLIS));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut allowance = DayAllowance::new(rows_per_day_max);
    let columns = loop {
        if *shutdown_rx.borrow() {
            let lost = count_unflushed_on_shutdown(0, &mut rx, &mut allowance);
            if lost > 0 {
                count_given_up_rows(STRATEGY_BAR_VALUES_TABLE, lost);
            }
            return;
        }
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let lost = count_unflushed_on_shutdown(0, &mut rx, &mut allowance);
                    if lost > 0 {
                        count_given_up_rows(STRATEGY_BAR_VALUES_TABLE, lost);
                    }
                    return;
                }
            }
            _ = poll.tick() => {
                match tap.columns() {
                    None => {}
                    Some(Ok(c)) => break c,
                    Some(Err(why)) => {
                        error!(
                            code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                            source = "trade_diary_candle_columns",
                            reason = %why,
                            "AUDIT-06: this strategy's candle values cannot be saved, so none are; its \
                             orders and trades are saved as usual"
                        );
                        return;
                    }
                }
            }
        }
    };
    let mut attempt = 0_u32;
    loop {
        if *shutdown_rx.borrow() {
            let lost = count_unflushed_on_shutdown(0, &mut rx, &mut allowance);
            if lost > 0 {
                count_given_up_rows(STRATEGY_BAR_VALUES_TABLE, lost);
            }
            return;
        }
        let ensured = tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let lost = count_unflushed_on_shutdown(0, &mut rx, &mut allowance);
                    if lost > 0 {
                        count_given_up_rows(STRATEGY_BAR_VALUES_TABLE, lost);
                    }
                    return;
                }
                continue;
            }
            res = tokio::time::timeout(
                Duration::from_secs(ENSURE_ATTEMPT_TIMEOUT_SECS),
                ensure_strategy_bar_values_table(&questdb, columns),
            ) => res,
        };
        if ensured == Ok(true) {
            break;
        }
        let retry = tokio::time::sleep(Duration::from_secs(ensure_retry_secs(attempt)));
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let lost = count_unflushed_on_shutdown(0, &mut rx, &mut allowance);
                    if lost > 0 {
                        count_given_up_rows(STRATEGY_BAR_VALUES_TABLE, lost);
                    }
                    return;
                }
            }
            () = retry => {}
        }
        attempt = attempt.saturating_add(1);
    }
    info!(
        columns = columns.len(),
        "trade diary: saving the strategy's candle values"
    );
    let mut writer = StrategyDiaryWriter::new(&questdb);
    let mut waiting: VecDeque<BarRecord> = VecDeque::with_capacity(ROWS_PER_SEND);
    let mut failures = 0_u32;
    let mut not_before = Instant::now();
    loop {
        let shutting_down = if *shutdown_rx.borrow() {
            true
        } else {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => changed.is_err() || *shutdown_rx.borrow(),
                _ = poll.tick() => false,
            }
        };
        if !shutting_down && Instant::now() < not_before {
            continue;
        }
        loop {
            while waiting.len() < ROWS_PER_SEND {
                let Some(r) = rx.try_recv() else {
                    break;
                };
                let day = ist_day_of_nanos(r.end_ist_secs.saturating_mul(NANOS_PER_SEC));
                match allowance.take(day) {
                    Allow::Save => waiting.push_back(r),
                    Allow::Skip => {}
                    Allow::SkipAndSay => warn!(
                        rows_per_day_max,
                        "trade diary: the day's limit of candle rows is reached; the rest of \
                         today's candles are not saved"
                    ),
                }
            }
            if waiting.is_empty() {
                break;
            }
            let sent = off_worker(|| {
                send_rows(&mut writer, &mut waiting, |w, r| {
                    append_record(w, r, &labels, columns)
                })
            });
            if !sent.refused.is_empty() {
                count_given_up_rows(STRATEGY_BAR_VALUES_TABLE, sent.refused.len());
                error!(
                    code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                    source = "trade_diary_candle_refused",
                    rows = sent.refused.len(),
                    first = ?sent.refused.first(),
                    reason = sent.failure.as_deref().unwrap_or("none"),
                    "AUDIT-06: the database refused these candle rows; they are not saved"
                );
            }
            if waiting.is_empty() {
                failures = 0;
                continue;
            }
            if shutting_down {
                let lost = count_unflushed_on_shutdown(waiting.len(), &mut rx, &mut allowance);
                count_given_up_rows(STRATEGY_BAR_VALUES_TABLE, lost);
                error!(
                    code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                    source = "trade_diary_candle_shutdown_lost",
                    lost,
                    reason = sent.failure.as_deref().unwrap_or("none"),
                    "AUDIT-06: candle rows could not be flushed during shutdown"
                );
                return;
            }
            if failures == 0 {
                error!(
                    code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                    source = "trade_diary_candle_write",
                    waiting = waiting.len(),
                    reason = sent.failure.as_deref().unwrap_or("none"),
                    "AUDIT-06: candle rows could not be written; they wait and are tried again"
                );
            }
            not_before = Instant::now() + Duration::from_secs(ensure_retry_secs(failures));
            failures = failures.saturating_add(1);
            break;
        }
        if shutting_down {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_fill::test_support::setup;
    use tickvault_trading::brutex_host::InstrumentKey;
    use tickvault_trading::brutex_host::engine::ReferenceDouble;

    fn input(open: i64, close: f64) -> BarInput {
        BarInput {
            key: InstrumentKey {
                security_id: 2885,
                exchange_segment: 1,
            },
            timeframe: 0,
            open_ist_secs: open,
            open: close,
            high: close,
            low: close,
            close,
            volume: 1,
        }
    }

    fn engine() -> ReferenceDouble {
        let s = setup();
        let mut e = ReferenceDouble::new();
        e.configure(&s.recipe, None, &s.universe)
            .expect("configure");
        e
    }

    #[test]
    fn test_push_keeps_the_values_and_the_decision() {
        let (tap, mut rx) = BarTap::new(1, 1);
        let mut engine = engine();
        let mut sink = IntentSink::with_capacity(4);
        for (i, close) in [100.0, 101.0].into_iter().enumerate() {
            let open = i64::try_from(i).expect("small") * 60;
            sink.clear();
            engine.on_bar(&input(open, close), &mut sink);
            tap.push(&engine, &input(open, close), open + 60, &sink);
        }
        assert_eq!(
            tap.columns(),
            Some(&Ok(vec!["v_close".to_owned(), "v_prev_close".to_owned()]))
        );
        let _first = rx.try_recv().expect("first");
        let second = rx.try_recv().expect("second");
        assert_eq!((second.open_ist_secs, second.end_ist_secs), (60, 120));
        assert!(second.ready);
        assert_eq!(second.values[..2], [101.0, 100.0]);
        assert!(second.values[2].is_nan());
        assert_eq!(second.decision(), "entry");
        assert!(rx.try_recv().is_none());
    }

    #[test]
    fn test_push_says_not_ready_for_an_instrument_without_a_candle() {
        let (tap, mut rx) = BarTap::new(1, 1);
        tap.push(&engine(), &input(0, 1.0), 60, &IntentSink::with_capacity(1));
        let r = rx.try_recv().expect("record");
        assert!(!r.ready);
        assert_eq!(r.decision(), "none");
    }

    #[test]
    fn test_push_past_a_full_ring_is_counted_and_never_waits() {
        let (tap, _rx) = BarTap::new(1, 1);
        let engine = engine();
        let sink = IntentSink::with_capacity(1);
        for i in 0..=RING_MIN {
            tap.push(
                &engine,
                &input(0, 1.0),
                i64::try_from(i).expect("small"),
                &sink,
            );
        }
        assert_eq!(tap.dropped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_from_recipe_labels_reach_the_row() {
        let labels = BarLabels::from_recipe(&setup().recipe);
        assert_eq!(labels.timeframes, ["1m"]);
        let mut r = BarRecord {
            end_ist_secs: 1_798_000_060,
            open_ist_secs: 1_798_000_000,
            security_id: 13,
            segment_code: 0,
            timeframe: 0,
            ready: true,
            entries: 1,
            exits: 1,
            values: [f64::NAN; MAX_VALUE_COLUMNS],
        };
        r.values[0] = 2.5;
        let mut w = StrategyDiaryWriter::for_test();
        let columns = ["v_a".to_owned(), "v_b".to_owned()];
        append_record(&mut w, &r, &labels, &columns).expect("append");
        r.timeframe = 9;
        append_record(&mut w, &r, &labels, &columns).expect("an unknown frame is named so");
        assert_eq!(w.pending(), 2);
        r.security_id = u64::MAX;
        assert!(append_record(&mut w, &r, &labels, &columns).is_err());
        assert_eq!(r.decision(), "both");
    }

    #[test]
    fn test_take_stops_at_the_days_limit_and_starts_again_the_next_day() {
        let mut a = DayAllowance::new(2);
        let day: Vec<Allow> = (0..5).map(|_| a.take(7)).collect();
        assert_eq!(
            day,
            [
                Allow::Save,
                Allow::Save,
                Allow::SkipAndSay,
                Allow::Skip,
                Allow::Skip
            ]
        );
        assert_eq!(a.take(8), Allow::Save);
    }
}
