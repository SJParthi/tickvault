//! The morning warm-up: stored one-minute candles through the strategy
//! before 09:00, with every order it asks for thrown away.
//!
//! # Order of things
//!
//! 1. The recipe says how many candles and sessions each timeframe needs
//!    (`history_needed`). No block: unknown, nothing is fed, no light turns
//!    green.
//! 2. [`plan_history_days`] walks back from yesterday over the trading
//!    calendar. A held day or a day the calendar does not cover refuses the
//!    whole load: one wrong day spoils every average after it.
//! 3. Each day's one-minute candles go through [`MinuteFold`], which is the
//!    chain's own candle book, so history and live candles share one grid and
//!    one session filter, and reach the engine in the live order (end,
//!    timeframe, instrument).
//! 4. Each instrument is judged on its own: a missing session, too many
//!    missing minutes, a damaged candle, too few candles or, for an option,
//!    a candle stored under another contract's name (the broker reuses ids)
//!    leaves only that instrument red.
//!
//! The load runs after the chain's last `configure` (which clears the
//! engine). When it is refused half way the engine is configured again, so no
//! half-fed memory is left behind.
//!
//! History stops at yesterday's last session, so no candle is counted twice.
//! A start at or after 09:00 is refused (`started_too_late`): today's missed
//! minutes are not rebuilt here, so a mid-day restart takes no new entry that
//! day while the light is required.
//!
//! # Not checked, only reported
//!
//! A minute with no trade and a lost minute look the same in the store; the
//! recipe's own limit decides. The largest jump between one session's close
//! and the next open is written per instrument (a split or bonus shows there);
//! tickvault has no ex-date list here and adjusts nothing.
//!
//! # Cost
//!
//! Cold, on the `tv-live-fill` thread before it reads a tick. O(candles ×
//! timeframes) plus one sort per day; one day of candles in memory at a time.
//! 864 stocks × 20 sessions is about 6.5 million candles. Not measured.

use std::collections::HashMap;
use std::time::Duration;

use serde::Serialize;
use tickvault_common::sanitize::sanitize_ilp_symbol;
use tickvault_storage::candle_history_fetch::{HistoryRow, contract_tag};
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::engine::{IntentSink, Readiness, StrategyEngine};
use tickvault_trading::brutex_host::history_need::{HistoryNeeded, SpecialSessions};
use tickvault_trading::brutex_host::live_candles::{
    ClosedBar, ClosedBars, LiveCandleBook, TickVerdict, TradeVolume,
};
use tickvault_trading::brutex_host::session_grid::{LastCandle, SessionPlan};

use super::chain::{INTENT_SINK_CAPACITY, LiveFillChain};
use super::strategy_books::is_derivative;
use super::timing::{SESSION_CLOSE_SOD, SESSION_OPEN_SOD, bar_in_session};

const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_MINUTE: i64 = 60;
/// One-minute candles of a regular strategy session (09:15 to 15:30).
const MINUTES_PER_SESSION: u32 = 375;
const _: () =
    assert!((SESSION_CLOSE_SOD - SESSION_OPEN_SOD) / SECS_PER_MINUTE == MINUTES_PER_SESSION as i64);
/// The load stops at 09:00 IST: brutex versions switch only before it, and
/// ticks flow after it.
pub const WARM_DEADLINE_SECS_OF_DAY: i64 = 9 * 3_600;
/// Farthest a window may reach back, calendar days (520 sessions fit).
const MAX_LOOKBACK_DAYS: i64 = 1_100;

/// What the calendar and the hold list say about one IST day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DayStatus {
    /// The calendar does not cover it.
    Unknown,
    /// No session.
    Closed,
    Regular,
    /// A special session (Muhurat), or a day the exchange cut short.
    Special,
    /// A session whose stored data is held as wrong.
    Held,
}

/// One session of the history window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryDay {
    /// Days since 1970-01-01, IST.
    pub ist_day: i64,
    pub regular: bool,
}

/// One day's stored candles.
#[derive(Debug, Clone, PartialEq)]
pub struct DayRows {
    pub rows: Vec<HistoryRow>,
    /// Where they came from, for the report.
    pub source: &'static str,
}

/// Where the stored candles come from.
pub trait HistorySource {
    /// The one-minute candles of `keys` on `ist_day`, in any order, within
    /// `budget`.
    ///
    /// # Errors
    /// The day could not be read whole.
    fn read_day(
        &mut self,
        ist_day: i64,
        keys: &[InstrumentKey],
        budget: Duration,
    ) -> Result<DayRows, String>;
}

/// `YYYY-MM-DD` of a day number. O(1).
#[must_use]
pub fn day_text(ist_day: i64) -> String {
    chrono::DateTime::from_timestamp(ist_day.saturating_mul(SECS_PER_DAY), 0)
        .map_or_else(|| format!("day {ist_day}"), |d| d.date_naive().to_string())
}

/// The sessions to feed, oldest first: the newest `sessions` regular ones
/// strictly before `today`, plus, with [`SpecialSessions::Feed`], the special
/// ones between them. O(calendar days walked).
///
/// # Errors
/// A day the calendar does not cover, a held day, or too few sessions within
/// [`MAX_LOOKBACK_DAYS`].
pub fn plan_history_days(
    sessions: u32,
    special: SpecialSessions,
    today: i64,
    status: &dyn Fn(i64) -> DayStatus,
) -> Result<Vec<HistoryDay>, String> {
    let mut days = Vec::new();
    let mut regular = 0u32;
    let mut day = today;
    while regular < sessions {
        day = day.saturating_sub(1);
        if today.saturating_sub(day) > MAX_LOOKBACK_DAYS {
            return Err(format!(
                "only {regular} of {sessions} sessions within {MAX_LOOKBACK_DAYS} days"
            ));
        }
        match status(day) {
            DayStatus::Closed => {}
            DayStatus::Regular => {
                regular += 1;
                days.push(HistoryDay {
                    ist_day: day,
                    regular: true,
                });
            }
            DayStatus::Special => {
                if special == SpecialSessions::Feed {
                    days.push(HistoryDay {
                        ist_day: day,
                        regular: false,
                    });
                }
            }
            DayStatus::Held => return Err(format!("{} is held", day_text(day))),
            DayStatus::Unknown => {
                return Err(format!(
                    "the trading calendar does not cover {}",
                    day_text(day)
                ));
            }
        }
    }
    days.reverse();
    Ok(days)
}

/// One-minute candles into the strategy's candle sizes, through the chain's
/// own candle book.
struct MinuteFold {
    /// The recipe's session block (`[live_fill] session_bells`), when it has
    /// one: its grid and its rule for a short last candle.
    session: Option<SessionPlan>,
    book: LiveCandleBook,
    closed: ClosedBars,
    due: Vec<ClosedBar>,
}

impl MinuteFold {
    fn new(
        keys: &[InstrumentKey],
        frames_secs: &[u32],
        session: Option<SessionPlan>,
    ) -> Result<Self, String> {
        // At most one open candle per instrument and size closes at a time.
        let cap = keys.len().saturating_mul(frames_secs.len()).max(1);
        // The live chain's grid (`chain_bells::configure_book`): from 09:15
        // with a session block, from midnight without.
        let book = match session {
            Some(s) => LiveCandleBook::configure_in_session(keys, frames_secs, s.span),
            None => LiveCandleBook::configure(keys, frames_secs),
        };
        Ok(Self {
            session,
            book: book.map_err(|e| e.to_string())?,
            closed: ClosedBars::with_capacity(cap),
            due: Vec::with_capacity(cap),
        })
    }

    /// Closes every candle ended by IST second `secs` and returns the ones
    /// inside the session, in the order the live chain releases them.
    fn advance(&mut self, secs: i64) -> &[ClosedBar] {
        self.closed.clear();
        self.book
            .on_clock(secs.saturating_mul(NANOS_PER_SEC), &mut self.closed);
        self.due.clear();
        let drops_short = self
            .session
            .is_some_and(|s| s.last_candle == LastCandle::Drop);
        self.due.extend(self.closed.bars().iter().filter(|b| {
            let len = b.bucket_end_secs.saturating_sub(b.bucket_open_secs);
            bar_in_session(b.bucket_open_secs, b.bucket_end_secs)
                && !(drops_short && len < i64::from(b.frame_secs))
        }));
        self.due
            .sort_unstable_by_key(|b| (b.bucket_end_secs, b.frame_index, b.key));
        &self.due
    }

    /// Adds one minute as four trades (open, high, low, close) in its first
    /// second, the whole volume on the first. `false` when the book refused
    /// it. Call [`Self::advance`] to the minute's open first.
    fn push(&mut self, key: InstrumentKey, row: &HistoryRow) -> bool {
        let Ok(secs) = u32::try_from(row.open_ist_secs) else {
            return false;
        };
        let receipt = row.open_ist_secs.saturating_mul(NANOS_PER_SEC);
        let mut volume = TradeVolume {
            delta: row.volume,
            first_session_delta: row.volume,
            stale: false,
            restart: false,
        };
        for price in [row.open, row.high, row.low, row.close] {
            let verdict = self
                .book
                .on_trade(key, secs, receipt, price, volume, &mut self.closed);
            if verdict != (TickVerdict::Accepted { late_frames: 0 }) {
                return false;
            }
            volume = TradeVolume::default();
        }
        true
    }
}

/// How many candles of each size one full regular session gives the strategy
/// on the chain's grid. Runs one made-up session through the fold, so it
/// follows the grid whatever it is. O(minutes × sizes).
fn candles_per_session(
    frames_secs: &[u32],
    session: Option<SessionPlan>,
) -> Result<Vec<u32>, String> {
    let key = InstrumentKey {
        security_id: 1,
        exchange_segment: 1,
    };
    let mut fold = MinuteFold::new(&[key], frames_secs, session)?;
    let mut counts = vec![0u32; frames_secs.len()];
    let mut count = |bars: &[ClosedBar]| {
        for b in bars {
            if let Some(c) = counts.get_mut(usize::from(b.frame_index)) {
                *c = c.saturating_add(1);
            }
        }
    };
    for m in 0..i64::from(MINUTES_PER_SESSION) {
        let open_ist_secs = SESSION_OPEN_SOD + m * SECS_PER_MINUTE;
        count(fold.advance(open_ist_secs));
        fold.push(
            key,
            &HistoryRow {
                open_ist_secs,
                security_id: key.security_id,
                segment: key.exchange_segment,
                open: 1.0,
                high: 1.0,
                low: 1.0,
                close: 1.0,
                volume: 0,
                contract: 0,
            },
        );
    }
    count(fold.advance(SECS_PER_DAY));
    Ok(counts)
}

/// One timeframe that gets history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FedFrame {
    /// Index in the recipe's `timeframes`.
    tf: u8,
    secs: u32,
    bars: u32,
}

/// The timeframes to feed and the sessions they need together. O(timeframes).
fn plan_frames(
    needed: &HistoryNeeded,
    timeframes: &[String],
    frames_secs: &[u32],
    session: Option<SessionPlan>,
) -> Result<(Vec<FedFrame>, u32), String> {
    if timeframes.len() != frames_secs.len() {
        return Err("the setup's candle sizes do not match the recipe's timeframes".to_owned());
    }
    let mut fed: Vec<FedFrame> = Vec::new();
    let mut sessions = 0u32;
    for (i, (name, &secs)) in timeframes.iter().zip(frames_secs).enumerate() {
        let need = needed
            .need_of(name)
            .ok_or_else(|| format!("history_needed has no row for timeframe {name:?}"))?;
        if need.bars == 0 && need.sessions == 0 {
            continue;
        }
        if secs == 0 || i64::from(secs) % SECS_PER_MINUTE != 0 {
            return Err(format!(
                "{name} candles cannot be made from stored one-minute candles"
            ));
        }
        if fed.iter().any(|f| f.secs == secs) {
            return Err(format!("two timeframes of {secs} s need history"));
        }
        fed.push(FedFrame {
            tf: u8::try_from(i).map_err(|_| "more than 256 timeframes".to_owned())?,
            secs,
            bars: need.bars,
        });
        sessions = sessions.max(need.sessions);
    }
    if fed.is_empty() {
        return Ok((fed, 0));
    }
    let sizes: Vec<u32> = fed.iter().map(|f| f.secs).collect();
    for (f, per_session) in fed.iter().zip(candles_per_session(&sizes, session)?) {
        if f.bars > 0 {
            if per_session == 0 {
                return Err(format!(
                    "a session gives the strategy no {} s candle on this grid",
                    f.secs
                ));
            }
            sessions = sessions.max(f.bars.div_ceil(per_session));
        }
    }
    Ok((fed, sessions))
}

/// What one instrument got, for the report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeyReport {
    pub security_id: u64,
    pub exchange_segment: u8,
    /// Candles handed to the strategy, per fed timeframe.
    pub candles_fed: Vec<u32>,
    pub first_minute_ist: Option<i64>,
    pub last_minute_ist: Option<i64>,
    pub missing_minutes: u32,
    pub worst_session_missing: u32,
    /// Largest |next open − close| between sessions, basis points of the
    /// close.
    pub largest_jump_bps: u32,
    pub largest_jump_day: Option<String>,
    /// Why its history is not accepted; `None` when it is.
    pub problem: Option<String>,
    /// The green light when the load ended.
    pub ready: bool,
    #[serde(skip)]
    last_close: Option<f64>,
    #[serde(skip)]
    minutes_today: u32,
}

impl KeyReport {
    fn new(key: InstrumentKey, frames: usize) -> Self {
        Self {
            security_id: key.security_id,
            exchange_segment: key.exchange_segment,
            candles_fed: vec![0; frames],
            first_minute_ist: None,
            last_minute_ist: None,
            missing_minutes: 0,
            worst_session_missing: 0,
            largest_jump_bps: 0,
            largest_jump_day: None,
            problem: None,
            ready: false,
            last_close: None,
            minutes_today: 0,
        }
    }

    /// Keeps the first problem found.
    fn fail(&mut self, why: impl FnOnce() -> String) {
        if self.problem.is_none() {
            self.problem = Some(why());
        }
    }

    fn note_minute(&mut self, day: i64, row: &HistoryRow) {
        if self.minutes_today == 0
            && let Some(close) = self.last_close
        {
            let bps = ((row.open - close).abs() / close * 10_000.0).round();
            // APPROVED: clamped into u32's range first.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let bps = bps.clamp(0.0, f64::from(u32::MAX)) as u32;
            if bps > self.largest_jump_bps {
                self.largest_jump_bps = bps;
                self.largest_jump_day = Some(day_text(day));
            }
        }
        self.minutes_today = self.minutes_today.saturating_add(1);
        self.last_close = Some(row.close);
        if self.first_minute_ist.is_none() {
            self.first_minute_ist = Some(row.open_ist_secs);
        }
        self.last_minute_ist = Some(row.open_ist_secs);
    }

    fn end_day(&mut self, day: HistoryDay, max_missing: u32) {
        let got = std::mem::take(&mut self.minutes_today);
        if !day.regular {
            return;
        }
        let missing = MINUTES_PER_SESSION.saturating_sub(got);
        self.missing_minutes = self.missing_minutes.saturating_add(missing);
        self.worst_session_missing = self.worst_session_missing.max(missing);
        if got == 0 {
            self.fail(|| format!("no candle on {}", day_text(day.ist_day)));
        } else if missing > max_missing {
            self.fail(|| {
                format!(
                    "{missing} minutes missing on {}, at most {max_missing} allowed",
                    day_text(day.ist_day)
                )
            });
        }
    }
}

/// One session of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DayReport {
    pub day: String,
    pub regular: bool,
    pub source: &'static str,
    /// Stored candles fed that day.
    pub minutes_fed: u64,
}

/// What the warm-up did. Written to `data/strategy-warmup/`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WarmReport {
    pub trading_day: String,
    pub strategy: String,
    pub version: u32,
    /// Why the whole load was refused; `None` when it ran to the end.
    pub refused: Option<String>,
    pub sessions_needed: u32,
    pub took_ms: i64,
    /// Orders the strategy asked for on history, all thrown away.
    pub orders_discarded: u64,
    pub instruments_total: usize,
    pub instruments_ready: usize,
    pub days: Vec<DayReport>,
    pub instruments: Vec<KeyReport>,
}

/// Whether a stored minute can be a real candle. O(1).
fn sane(r: &HistoryRow) -> bool {
    [r.open, r.high, r.low, r.close]
        .iter()
        .all(|p| p.is_finite() && *p > 0.0)
        && r.low <= r.open.min(r.close)
        && r.high >= r.open.max(r.close)
}

/// Everything one load carries from day to day.
struct Feeder<'a, E: StrategyEngine> {
    engine: &'a mut E,
    fold: MinuteFold,
    /// Recipe timeframe index per fold size.
    tfs: Vec<u8>,
    index: HashMap<InstrumentKey, usize>,
    /// Per instrument, the [`contract_tag`] its candles must carry (0: today's
    /// name is not known, so none fits); `None` when it is not a derivative.
    names: Vec<Option<u64>>,
    keys: Vec<KeyReport>,
    sink: IntentSink,
    orders_discarded: u64,
    max_missing: u32,
}

impl<E: StrategyEngine> Feeder<'_, E> {
    /// Hands every candle ended by `secs` to the engine; its orders go
    /// nowhere.
    fn deliver(&mut self, secs: i64) {
        for bar in self.fold.advance(secs) {
            let fi = usize::from(bar.frame_index);
            let mut input = bar.to_bar_input();
            input.timeframe = self.tfs[fi];
            self.sink.clear();
            self.engine.on_bar(&input, &mut self.sink);
            self.orders_discarded = self
                .orders_discarded
                .saturating_add(self.sink.intents().len() as u64);
            if let Some(k) = self.index.get(&bar.key) {
                let fed = &mut self.keys[*k].candles_fed[fi];
                *fed = fed.saturating_add(1);
            }
        }
        self.sink.clear();
    }

    /// One session, its rows in any order. Returns the minutes fed.
    /// O(n log n) in the day's rows.
    fn feed_day(&mut self, day: HistoryDay, rows: &mut [HistoryRow]) -> u64 {
        self.engine.on_history_day(day.ist_day, day.regular);
        rows.sort_unstable_by_key(|r| (r.open_ist_secs, r.security_id, r.segment));
        let mut fed = 0u64;
        let mut previous: Option<(i64, usize)> = None;
        for row in rows.iter() {
            let key = InstrumentKey {
                security_id: row.security_id,
                exchange_segment: row.segment,
            };
            let Some(&k) = self.index.get(&key) else {
                continue;
            };
            if self.names[k].is_some_and(|name| name == 0 || name != row.contract) {
                self.keys[k].fail(|| {
                    format!(
                        "the candles of {} are not under today's contract name",
                        day_text(day.ist_day)
                    )
                });
                continue;
            }
            let sod = row.open_ist_secs.rem_euclid(SECS_PER_DAY);
            if row.open_ist_secs.div_euclid(SECS_PER_DAY) != day.ist_day
                || sod % SECS_PER_MINUTE != 0
            {
                self.keys[k].fail(|| format!("a candle at {} s", row.open_ist_secs));
                continue;
            }
            if !(SESSION_OPEN_SOD..SESSION_CLOSE_SOD).contains(&sod) {
                continue;
            }
            if previous == Some((row.open_ist_secs, k)) {
                self.keys[k].fail(|| format!("two candles at {} s", row.open_ist_secs));
                continue;
            }
            if !sane(row) {
                self.keys[k].fail(|| format!("a damaged candle at {} s", row.open_ist_secs));
                continue;
            }
            self.deliver(row.open_ist_secs);
            if !self.fold.push(key, row) {
                self.keys[k].fail(|| format!("the candle at {} s was refused", row.open_ist_secs));
                continue;
            }
            previous = Some((row.open_ist_secs, k));
            self.keys[k].note_minute(day.ist_day, row);
            fed = fed.saturating_add(1);
        }
        self.deliver(day.ist_day.saturating_add(1).saturating_mul(SECS_PER_DAY));
        for k in &mut self.keys {
            k.end_day(day, self.max_missing);
        }
        fed
    }
}

impl<E: StrategyEngine> LiveFillChain<E> {
    /// Runs the warm-up and sets the lights. Call it once, after
    /// `with_warm_gate`, before the first tick. Never fails: a refusal is in
    /// the report and leaves every light red.
    pub fn warm_up(
        &mut self,
        source: &mut dyn HistorySource,
        status: &dyn Fn(i64) -> DayStatus,
        now_ist_ns: &mut dyn FnMut() -> i64,
    ) -> WarmReport {
        let started = now_ist_ns();
        let stale = self.awaiting_day_setup();
        // `universe` is the engine's own list: a contract that is only held
        // gets no history, and a fresh start never hears of it.
        let (engine, setup, engine_tf, gate, universe) = self.warm_parts();
        let mut report = WarmReport {
            trading_day: day_text(setup.trading_day),
            strategy: setup.recipe.name.clone(),
            version: setup.recipe.version,
            refused: None,
            sessions_needed: 0,
            took_ms: 0,
            orders_discarded: 0,
            instruments_total: universe.len(),
            instruments_ready: 0,
            days: Vec::new(),
            instruments: Vec::new(),
        };
        let deadline = setup
            .trading_day
            .saturating_mul(SECS_PER_DAY)
            .saturating_add(WARM_DEADLINE_SECS_OF_DAY)
            .saturating_mul(NANOS_PER_SEC);
        gate.reset();
        let mut touched = false;
        let result = (|| -> Result<(), String> {
            if stale {
                return Err("the setup is for another day".to_owned());
            }
            if started >= deadline {
                return Err("started_too_late: the warm-up runs before 09:00 only".to_owned());
            }
            let needed =
                setup.recipe.history_needed.as_ref().ok_or_else(|| {
                    "the recipe does not say how much history it needs".to_owned()
                })?;
            let session = match setup.recipe.session.as_ref() {
                Some(rules) => Some(rules.plan().map_err(|e| e.to_string())?),
                None => None,
            };
            let (frames, sessions) = plan_frames(
                needed,
                &setup.recipe.timeframes,
                &setup.engine_frames_secs,
                session,
            )?;
            report.sessions_needed = sessions;
            let days =
                plan_history_days(sessions, needed.special_sessions, setup.trading_day, status)?;
            let mut keys: Vec<KeyReport> = universe
                .iter()
                .map(|k| KeyReport::new(*k, frames.len()))
                .collect();
            touched = true;
            if !days.is_empty() {
                let sizes: Vec<u32> = frames.iter().map(|f| f.secs).collect();
                let mut feeder = Feeder {
                    fold: MinuteFold::new(universe, &sizes, session)?,
                    engine: &mut *engine,
                    tfs: frames.iter().map(|f| f.tf).collect(),
                    index: universe.iter().enumerate().map(|(i, k)| (*k, i)).collect(),
                    names: universe
                        .iter()
                        .map(|k| {
                            is_derivative(k.exchange_segment).then(|| {
                                // Cleaned as the stored names are.
                                let today = setup.contracts.get(k);
                                today.map_or(0, |c| contract_tag(&sanitize_ilp_symbol(&c.symbol)))
                            })
                        })
                        .collect(),
                    keys,
                    sink: IntentSink::with_capacity(INTENT_SINK_CAPACITY),
                    orders_discarded: 0,
                    max_missing: needed.max_missing_minutes_per_session,
                };
                for day in days {
                    let left = deadline.saturating_sub(now_ist_ns());
                    if left <= 0 {
                        return Err(format!(
                            "still loading at 09:00, at {}",
                            day_text(day.ist_day)
                        ));
                    }
                    let mut got = source
                        .read_day(
                            day.ist_day,
                            universe,
                            Duration::from_nanos(left.unsigned_abs()),
                        )
                        .map_err(|e| format!("{}: {e}", day_text(day.ist_day)))?;
                    let minutes_fed = feeder.feed_day(day, &mut got.rows);
                    report.days.push(DayReport {
                        day: day_text(day.ist_day),
                        regular: day.regular,
                        source: got.source,
                        minutes_fed,
                    });
                    if !day.regular && minutes_fed == 0 {
                        // The recipe wants this session's candles, and none
                        // lies inside the strategy's hours (an evening
                        // Muhurat) or none was stored: never skipped quietly.
                        return Err(format!(
                            "the special session of {} has no candle between 09:15 and 15:30",
                            day_text(day.ist_day)
                        ));
                    }
                }
                report.orders_discarded = feeder.orders_discarded;
                keys = feeder.keys;
            }
            for k in &mut keys {
                for (i, f) in frames.iter().enumerate() {
                    let fed = k.candles_fed[i];
                    if fed < f.bars {
                        k.fail(|| format!("{fed} of {} candles of {} s", f.bars, f.secs));
                    }
                }
            }
            if now_ist_ns() >= deadline {
                return Err("the load ended after 09:00".to_owned());
            }
            engine.on_history_end();
            for (ki, (k, key)) in keys.iter_mut().zip(universe).enumerate() {
                gate.set_history(ki, k.problem.is_none());
                let mut all = true;
                for tf in engine_tf.iter().flatten() {
                    let ready = engine.ready(*key, *tf) == Readiness::Ready;
                    gate.note_ready(ki, usize::from(*tf), ready);
                    all &= ready;
                }
                k.ready = k.problem.is_none() && all;
                if k.problem.is_none() && !all {
                    k.problem = Some("the strategy says its readings are not ready".to_owned());
                }
            }
            report.instruments_ready = keys.iter().filter(|k| k.ready).count();
            report.instruments = keys;
            Ok(())
        })();
        if let Err(mut why) = result {
            gate.reset();
            if touched
                && let Err(e) = engine.configure(&setup.recipe, setup.snapshot.as_ref(), universe)
            {
                why = format!("{why}; and the strategy refused a fresh start: {e}");
            }
            report.refused = Some(why);
        }
        report.took_ms = now_ist_ns().saturating_sub(started) / 1_000_000;
        report
    }
}

#[cfg(test)]
#[path = "warm_start_tests.rs"]
mod tests;
