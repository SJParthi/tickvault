//! Market-wide halt: the state, the rules and the one word every reader loads.
//!
//! The exchange stops the whole market when NIFTY 50 or SENSEX moves 10, 15
//! or 20 percent from its previous close, or by its own order (an outage).
//! This module decides, once a second and from plain numbers, which of these
//! the market is in:
//!
//! | State | Meaning | New paper entries (when guarded) |
//! |---|---|---|
//! | `unknown` | no usable index price or no rule table: cannot tell | refused |
//! | `open` | trading normally | allowed |
//! | `near_halt` | an index is past the warning move | allowed |
//! | `suspected` | an index crossed a halt level; trades not yet stopped | refused |
//! | `halted` | crossed AND stocks and options stopped, or the owner said so | refused |
//! | `reopening` | the halt time passed; waiting for real trades | refused |
//! | `closed` | no more trading today | refused |
//!
//! # What it never does
//!
//! * It never enters `halted` on silence alone: an index level crossing or
//!   the owner's command is required. Stocks and options going quiet with no
//!   crossing is only reported (`quiet_started`), because it may be our wire.
//! * It never refuses an exit. [`HaltSwitch::entry_refusal`] is for entries.
//! * It invents no rule. The levels and halt lengths come from
//!   `[market_halt] rules`, which stay unused until `rules_source` and
//!   `rules_checked_on` say where and when a person read them.
//!
//! # Complexity
//!
//! [`HaltMachine::step`] runs once a second on its own task: O(rules), at most
//! a few dozen rows. Readers: [`HaltSwitch::state_at`] is two atomic loads,
//! [`HaltSwitch::entry_refusal`] at most [`MAX_HALT_WINDOWS`] more, once per
//! order. Nothing runs per tick here.
//!
//! # Honest limits
//!
//! * The exchange rounds its trigger levels to its tick size; this compares
//!   the exact percentage, so the two can differ by less than one tick.
//! * The halt clock starts at the second this process saw the crossing. A
//!   restart in a halt with no saved state starts it late, so `reopening`
//!   begins late; steady trading for [`EARLY_RESUME_TRADING_SECS`] ends a
//!   rule-based halt whatever the clock says.
//! * Only NSE stocks and options are read, so a stop on BSE alone is not seen.

use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

const SECS_PER_DAY: i64 = 86_400;
/// 09:15:00 IST, the first second a halt is looked for.
pub const HALT_WATCH_OPEN_SOD: i64 = 33_300;
/// 15:30:00 IST, where cash trading ends and the look-out stops.
pub const HALT_WATCH_CLOSE_SOD: i64 = 55_800;
/// Both stocks and options silent this long after a crossing is a halt.
pub const HALT_CONFIRM_QUIET_SECS: i64 = 10;
/// A trade this recent counts as "trading now".
pub const TRADING_LIVE_SECS: i64 = 5;
/// An index back inside the level this long, with trades, was a bad print.
pub const SUSPECT_CLEAR_SECS: i64 = 10;
/// Steady trading needed to call the market open after the halt time.
pub const REOPEN_TRADING_SECS: i64 = 10;
/// Steady trading that ends a rule-based halt before its time.
pub const EARLY_RESUME_TRADING_SECS: i64 = 60;
/// Stocks and options both silent this long with no crossing is reported.
pub const QUIET_REPORT_SECS: i64 = 60;
/// Feed checks stay paused at most this long past the expected restart.
pub const CHECK_PAUSE_GRACE_SECS: i64 = 120;
/// The watcher's last beat older than this reads as `unknown`.
pub const WATCHER_STALE_SECS: i64 = 30;
/// Halt windows kept per day. A ninth stretch widens the last one.
pub const MAX_HALT_WINDOWS: usize = 8;
/// A larger move than this is a broken price, not a market.
const MAX_BELIEVABLE_MOVE_BPS: i64 = 3_000;
/// The indices whose move halts the market, `(Dhan security id, name)`.
pub const HALT_INDICES: [(u64, &str); 2] = [(13, "NIFTY"), (51, "SENSEX")];

/// Refusal reasons written on a refused paper entry.
pub const REASON_HALT_UNKNOWN: &str = "market_halt_unknown";
pub const REASON_HALT_SUSPECTED: &str = "market_halt_suspected";
pub const REASON_HALTED: &str = "market_halt";
pub const REASON_HALT_REOPENING: &str = "market_halt_reopening";
pub const REASON_HALT_CLOSED: &str = "market_halt_closed";
/// The decision candle overlaps a halt of today.
pub const REASON_HALT_CANDLE: &str = "market_halt_candle";

// ---------------------------------------------------------------------------
// Configuration and the rule table
// ---------------------------------------------------------------------------

/// One row of the exchange's halt table. Exactly one of `halt_minutes`,
/// `rest_of_day` and `trading_goes_on` is set. Every field has a default, so
/// a misspelt one refuses the table and never stops the app from starting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct HaltRuleConfig {
    /// The index move, whole percent, up or down.
    #[serde(default)]
    pub move_percent: u32,
    /// The crossing is at or after this time (`HH:MM`, IST) ...
    #[serde(default)]
    pub from_ist: String,
    /// ... and before this one.
    #[serde(default)]
    pub until_ist: String,
    /// Halt length.
    #[serde(default)]
    pub halt_minutes: u32,
    /// The call auction after the halt, before normal trading.
    #[serde(default)]
    pub auction_minutes: u32,
    /// Trading ends for the day.
    #[serde(default)]
    pub rest_of_day: bool,
    /// This move at this time stops nothing.
    #[serde(default)]
    pub trading_goes_on: bool,
}

/// `[market_halt]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MarketHaltConfig {
    /// Run the once-a-second look-out: record, show and take the owner's
    /// command. Changes nothing by itself. Default OFF.
    #[serde(default)]
    pub enabled: bool,
    /// Refuse new PAPER entries while the market is not open, and send a
    /// paper exit the halt swallowed once when trading is back. Default OFF.
    #[serde(default)]
    pub guard_paper_orders: bool,
    /// While halted, stop the silence-only checks: the time-only socket
    /// redial, the no-candle page and the quiet-instrument page. Ping and
    /// disconnect checks never stop. Default OFF.
    #[serde(default)]
    pub pause_silence_checks: bool,
    /// Warn once when an index has moved this much, whole percent.
    #[serde(default = "default_warn_percent")]
    pub warn_percent: u32,
    /// The exchange page or circular the rules were read from.
    #[serde(default)]
    pub rules_source: String,
    /// The day a person read it, `YYYY-MM-DD`.
    #[serde(default)]
    pub rules_checked_on: String,
    #[serde(default)]
    pub rules: Vec<HaltRuleConfig>,
}

const fn default_warn_percent() -> u32 {
    8
}

impl Default for MarketHaltConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            guard_paper_orders: false,
            pause_silence_checks: false,
            warn_percent: default_warn_percent(),
            rules_source: String::new(),
            rules_checked_on: String::new(),
            rules: Vec::new(),
        }
    }
}

/// `HH:MM` as seconds of the day. `None` for anything else.
#[must_use]
pub fn parse_hhmm(s: &str) -> Option<i64> {
    let (h, m) = s.split_once(':')?;
    let two = |p: &str| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit());
    if !two(h) || !two(m) {
        return None;
    }
    let (h, m) = (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?);
    (h < 24 && m < 60).then_some(h * 3_600 + m * 60)
}

/// What a crossing at one level and time of day does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaltOutcome {
    /// Trading goes on.
    NoHalt,
    /// Trading stops, then a call auction, then normal trading.
    Timed { halt_secs: i64, auction_secs: i64 },
    /// Trading ends for the day.
    RestOfDay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HaltRule {
    percent: u32,
    from_sod: i64,
    until_sod: i64,
    outcome: HaltOutcome,
}

/// The checked rule table, sorted by level then time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HaltRules {
    rows: Vec<HaltRule>,
}

impl HaltRules {
    // O(1) EXEMPT: begin — cold: once at boot, over at most a few dozen config rows.
    /// Checks the table: a named source and date, sane rows, and for every
    /// level rows that cover 09:15-15:30 with no hole and no overlap.
    ///
    /// # Errors
    /// The first thing wrong, in words. The caller then has no table, and the
    /// state stays `unknown`.
    pub fn from_config(cfg: &MarketHaltConfig) -> Result<Self, String> {
        if cfg.rules.is_empty() {
            return Err("no rules are filled in".to_owned());
        }
        if cfg.rules_source.trim().is_empty() {
            return Err("rules_source is empty: name the exchange page or circular".to_owned());
        }
        if chrono::NaiveDate::parse_from_str(&cfg.rules_checked_on, "%Y-%m-%d").is_err() {
            return Err("rules_checked_on is not a YYYY-MM-DD date".to_owned());
        }
        let mut rows = Vec::with_capacity(cfg.rules.len());
        for r in &cfg.rules {
            let (Some(from_sod), Some(until_sod)) =
                (parse_hhmm(&r.from_ist), parse_hhmm(&r.until_ist))
            else {
                return Err(format!("{}%: a time is not HH:MM", r.move_percent));
            };
            if !(1..=50).contains(&r.move_percent) || r.halt_minutes > 375 || r.auction_minutes > 60
            {
                return Err(format!("{}%: a number is out of range", r.move_percent));
            }
            let ends = (r.rest_of_day, r.trading_goes_on);
            let outcome = match (ends, r.halt_minutes, r.auction_minutes) {
                ((true, false), 0, 0) => HaltOutcome::RestOfDay,
                ((false, true), 0, 0) => HaltOutcome::NoHalt,
                ((false, false), h, a) if h > 0 => HaltOutcome::Timed {
                    halt_secs: i64::from(h) * 60,
                    auction_secs: i64::from(a) * 60,
                },
                _ => {
                    return Err(format!(
                        "{}% from {}: the row contradicts itself",
                        r.move_percent, r.from_ist
                    ));
                }
            };
            rows.push(HaltRule {
                percent: r.move_percent,
                from_sod,
                until_sod,
                outcome,
            });
        }
        rows.sort_by_key(|r| (r.percent, r.from_sod));
        for level in rows.chunk_by(|a, b| a.percent == b.percent) {
            let mut at = HALT_WATCH_OPEN_SOD;
            for r in level {
                if r.from_sod != at || r.until_sod <= r.from_sod {
                    return Err(format!(
                        "{}%: the rows leave a hole or overlap at second {at} of the day",
                        r.percent
                    ));
                }
                at = r.until_sod;
            }
            if at != HALT_WATCH_CLOSE_SOD {
                return Err(format!(
                    "{}%: the rows do not run from 09:15 to 15:30",
                    level[0].percent
                ));
            }
        }
        if cfg.warn_percent == 0 || rows.first().is_some_and(|r| cfg.warn_percent >= r.percent) {
            return Err("warn_percent must be below the lowest halt level".to_owned());
        }
        Ok(Self { rows })
    }
    // O(1) EXEMPT: end

    /// What a crossing of `percent` at second-of-day `sod` does. A level or
    /// time the table does not hold answers `NoHalt`; [`Self::from_config`]
    /// leaves none inside the session.
    #[must_use]
    pub fn outcome(&self, percent: u32, sod: i64) -> HaltOutcome {
        self.rows
            .iter()
            .find(|r| r.percent == percent && (r.from_sod..r.until_sod).contains(&sod))
            .map_or(HaltOutcome::NoHalt, |r| r.outcome)
    }

    /// The highest level `price` has reached against `close`, 0 for none.
    #[must_use]
    pub fn highest_crossed(&self, price_paise: i64, close_paise: i64) -> u32 {
        self.rows
            .iter()
            .filter(|r| crosses(price_paise, close_paise, r.percent))
            .map(|r| r.percent)
            .max()
            .unwrap_or(0)
    }
}

/// Whether `price` is at least `percent` away from `close`, up or down.
/// Exact integer arithmetic: 9.99% is not 10%.
#[must_use]
pub fn crosses(price_paise: i64, close_paise: i64, percent: u32) -> bool {
    if close_paise <= 0 || price_paise <= 0 {
        return false;
    }
    let moved = (i128::from(price_paise) - i128::from(close_paise)).abs();
    moved * 100 >= i128::from(close_paise) * i128::from(percent)
}

/// The signed move in basis points, cut toward zero. 0 with no close.
#[must_use]
pub fn move_bps(price_paise: i64, close_paise: i64) -> i64 {
    if close_paise <= 0 {
        return 0;
    }
    let bps =
        (i128::from(price_paise) - i128::from(close_paise)) * 10_000 / i128::from(close_paise);
    i64::try_from(bps).unwrap_or(if bps < 0 { i64::MIN } else { i64::MAX })
}

// ---------------------------------------------------------------------------
// The state machine
// ---------------------------------------------------------------------------

/// See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaltState {
    Unknown,
    Open,
    NearHalt,
    Suspected,
    Halted,
    Reopening,
    Closed,
}

impl HaltState {
    /// Every state.
    pub const ALL: [Self; 7] = [
        Self::Unknown,
        Self::Open,
        Self::NearHalt,
        Self::Suspected,
        Self::Halted,
        Self::Reopening,
        Self::Closed,
    ];

    const fn code(self) -> u8 {
        match self {
            Self::Unknown => 1,
            Self::Open => 2,
            Self::NearHalt => 3,
            Self::Suspected => 4,
            Self::Halted => 5,
            Self::Reopening => 6,
            Self::Closed => 7,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code {
            2 => Self::Open,
            3 => Self::NearHalt,
            4 => Self::Suspected,
            5 => Self::Halted,
            6 => Self::Reopening,
            7 => Self::Closed,
            _ => Self::Unknown,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Open => "open",
            Self::NearHalt => "near_halt",
            Self::Suspected => "suspected",
            Self::Halted => "halted",
            Self::Reopening => "reopening",
            Self::Closed => "closed",
        }
    }

    /// Why a new entry is refused in this state, `None` when it is not.
    #[must_use]
    pub const fn entry_refusal(self) -> Option<&'static str> {
        match self {
            Self::Open | Self::NearHalt => None,
            Self::Unknown => Some(REASON_HALT_UNKNOWN),
            Self::Suspected => Some(REASON_HALT_SUSPECTED),
            Self::Halted => Some(REASON_HALTED),
            Self::Reopening => Some(REASON_HALT_REOPENING),
            Self::Closed => Some(REASON_HALT_CLOSED),
        }
    }
}

/// Who put the market in its present state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaltSource {
    /// The index level rule.
    Rule,
    /// The owner's command.
    Operator,
}

impl HaltSource {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Operator => "operator",
        }
    }
}

/// The owner's command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaltCommand {
    /// Trading is stopped. `resume_at` is the IST epoch second normal trading
    /// restarts, when it is known; sending it again only updates that time.
    Halt { resume_at: Option<i64> },
    /// Trading is over for today.
    CloseForDay,
    /// Trading is on again, or the alarm was false.
    Clear,
}

/// A stretch with no trading, IST epoch seconds, end not included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltWindow {
    pub from: i64,
    /// `None` while the halt lasts.
    pub to: Option<i64>,
}

impl HaltWindow {
    /// Whether `[open, end)` shares a second with this window.
    #[must_use]
    pub fn overlaps(&self, open: i64, end: i64) -> bool {
        self.from < end && self.to.is_none_or(|t| t > open)
    }
}

/// An index past a halt level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crossing {
    /// Position in [`HALT_INDICES`].
    pub index: u8,
    pub percent: u32,
    pub at: i64,
    pub move_bps: i64,
}

/// Everything about one IST day that a restart must get back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltDay {
    /// Days since 1970-01-01 IST.
    pub day: i64,
    pub state: HaltState,
    pub source: HaltSource,
    /// The highest level already used up today: it cannot halt twice.
    pub spent_percent: u32,
    pub crossing: Option<Crossing>,
    pub windows: Vec<HaltWindow>,
    /// When the halt itself ends.
    pub resume_at: Option<i64>,
    /// When normal trading is expected (after the auction).
    pub trading_from: Option<i64>,
    /// Stopped by the owner's word, yet stocks and options have traded
    /// steadily for [`EARLY_RESUME_TRADING_SECS`] since: the feed checks come
    /// back on, the stop itself waits for the owner.
    #[serde(default)]
    pub trades_back: bool,
}

impl HaltDay {
    #[must_use]
    pub const fn new(day: i64) -> Self {
        Self {
            day,
            state: HaltState::Unknown,
            source: HaltSource::Rule,
            spent_percent: 0,
            crossing: None,
            windows: Vec::new(),
            resume_at: None,
            trading_from: None,
            trades_back: false,
        }
    }
}

/// One index, as last seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexReading {
    pub price_paise: i64,
    /// Yesterday's close, 0 when not known.
    pub close_paise: i64,
}

/// What one step reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HaltInputs {
    /// IST epoch seconds.
    pub now: i64,
    /// In [`HALT_INDICES`] order; `None` when not seen recently.
    pub indices: [Option<IndexReading>; 2],
    /// The newest exchange trade second of any NSE stock, 0 for none.
    pub last_stock_trade: i64,
    /// The same of any NSE option.
    pub last_option_trade: i64,
}

/// One change of state, for the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltEvent {
    pub at: i64,
    pub state: HaltState,
    pub source: HaltSource,
    /// The index that crossed, or the one that moved most.
    pub index: Option<u8>,
    pub move_bps: i64,
    /// The level crossed, 0 for none.
    pub percent: u32,
    pub halted_from: Option<i64>,
    pub resume_at: Option<i64>,
    pub trading_from: Option<i64>,
}

/// What one step found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HaltStep {
    pub event: Option<HaltEvent>,
    /// Stocks and options just went silent together with no level crossed:
    /// our wire, or an outage only the owner can confirm. Once per episode.
    pub quiet_started: bool,
    /// [`HaltDay::trades_back`] just became true.
    pub trades_back_started: bool,
}

#[derive(Debug, Clone, Copy)]
struct Reading {
    index: u8,
    move_bps: i64,
    percent: u32,
}

/// The once-a-second machine. No clock and no I/O inside.
#[derive(Debug, Clone)]
pub struct HaltMachine {
    rules: Option<HaltRules>,
    warn_bps: i64,
    day: HaltDay,
    trading_since: Option<i64>,
    back_since: Option<i64>,
    quiet_reported: bool,
    /// The highest level an index was beyond while trading was stopped.
    stopped_percent: u32,
    /// The first second this process stepped.
    started: Option<i64>,
    /// Start second of the stop currently in force, tracked directly so a 9th
    /// halt window (`MAX_HALT_WINDOWS`) never reuses a stale `last.from`.
    current_stop_from: Option<i64>,
}

impl HaltMachine {
    /// `saved` is today's [`HaltDay`] from before a restart; another day's is
    /// dropped at the first step.
    #[must_use]
    pub fn new(rules: Option<HaltRules>, warn_percent: u32, saved: Option<HaltDay>) -> Self {
        let current_stop_from = saved
            .as_ref()
            .and_then(|d| d.windows.last())
            .filter(|w| w.to.is_none())
            .map(|w| w.from);
        Self {
            rules,
            warn_bps: i64::from(warn_percent) * 100,
            day: saved.unwrap_or_else(|| HaltDay::new(i64::MIN)),
            trading_since: None,
            back_since: None,
            quiet_reported: false,
            stopped_percent: 0,
            started: None,
            current_stop_from,
        }
    }

    /// The day as it stands (saved to disk on every change).
    #[must_use]
    pub const fn day(&self) -> &HaltDay {
        &self.day
    }

    /// The silence just reported (`quiet_started`) is one the calendar plans,
    /// so nobody was told: report it again while it lasts. O(1).
    pub const fn forget_quiet(&mut self) {
        self.quiet_reported = false;
    }

    /// One second. See the module docs for the rules.
    pub fn step(&mut self, inp: &HaltInputs, command: Option<HaltCommand>) -> HaltStep {
        self.step_with(inp, command, None)
    }

    #[cfg(test)]
    fn step_with_calendar(
        &mut self,
        inp: &HaltInputs,
        command: Option<HaltCommand>,
        calendar: &crate::trading_calendar::TradingCalendar,
    ) -> HaltStep {
        self.step_with(inp, command, Some(calendar))
    }

    fn step_with(
        &mut self,
        inp: &HaltInputs,
        command: Option<HaltCommand>,
        calendar: Option<&crate::trading_calendar::TradingCalendar>,
    ) -> HaltStep {
        let day = inp.now.div_euclid(SECS_PER_DAY);
        // Only roll forward on a strictly newer IST day so a backward clock
        // step across midnight never wipes an active halt or `spent_percent`.
        if day > self.day.day {
            self.day = HaltDay::new(day);
            self.trading_since = None;
            self.back_since = None;
            self.quiet_reported = false;
            self.stopped_percent = 0;
            self.current_stop_from = None;
        }
        self.started = self.started.or(Some(inp.now));
        let marks = |d: &HaltDay| (d.state, d.source, d.resume_at, d.trading_from);
        let before = marks(&self.day);
        let was_back = self.day.trades_back;
        if trading_now(inp) {
            if self.trading_since.is_none() {
                self.trading_since = Some(inp.now);
            }
        } else {
            self.trading_since = None;
        }
        let reading = self.worst_reading(inp);
        if self.trading_since.is_none()
            && matches!(
                self.day.state,
                HaltState::Halted | HaltState::Reopening | HaltState::Closed
            )
        {
            let seen = reading.map_or(0, |r| r.percent);
            self.stopped_percent = self.stopped_percent.max(seen);
        }
        let crossed = self.day.crossing;
        match command {
            Some(c) => self.command(c, inp, reading),
            None => self.advance(inp, reading, calendar),
        }
        let quiet_started = self.note_quiet(inp, calendar);
        self.day.trades_back = matches!(
            self.day.state,
            HaltState::Halted | HaltState::Reopening | HaltState::Closed
        ) && (self.day.trades_back
            || self.traded_since_stop(inp.now) >= EARLY_RESUME_TRADING_SECS);
        // Every change the owner asked for is recorded as the owner's, a
        // `clear` included (it hands the day back to the rule).
        let source = if command.is_some() {
            HaltSource::Operator
        } else {
            self.day.source
        };
        let event = (before != marks(&self.day)).then(|| {
            let c = self.day.crossing.or(crossed);
            HaltEvent {
                at: inp.now,
                state: self.day.state,
                source,
                index: c.map(|c| c.index).or(reading.map(|r| r.index)),
                move_bps: c.map_or(reading.map_or(0, |r| r.move_bps), |c| c.move_bps),
                percent: c.map_or(0, |c| c.percent),
                halted_from: self
                    .current_stop_from
                    .or_else(|| self.day.windows.last().map(|w| w.from)),
                resume_at: self.day.resume_at,
                trading_from: self.day.trading_from,
            }
        });
        HaltStep {
            event,
            quiet_started,
            trades_back_started: self.day.trades_back && !was_back,
        }
    }

    /// The index that moved most, among those with a believable price.
    fn worst_reading(&self, inp: &HaltInputs) -> Option<Reading> {
        let mut worst: Option<Reading> = None;
        for (i, r) in inp.indices.iter().enumerate() {
            let Some(r) = r else { continue };
            if r.close_paise <= 0 || r.price_paise <= 0 {
                continue;
            }
            let bps = move_bps(r.price_paise, r.close_paise);
            if !(-MAX_BELIEVABLE_MOVE_BPS..=MAX_BELIEVABLE_MOVE_BPS).contains(&bps) {
                continue;
            }
            if worst.is_some_and(|w| w.move_bps.abs() >= bps.abs()) {
                continue;
            }
            worst = Some(Reading {
                index: u8::try_from(i).unwrap_or(0),
                move_bps: bps,
                percent: self
                    .rules
                    .as_ref()
                    .map_or(0, |t| t.highest_crossed(r.price_paise, r.close_paise)),
            });
        }
        worst
    }

    fn trading_for(&self, now: i64) -> i64 {
        self.trading_since.map_or(-1, |s| now.saturating_sub(s))
    }

    /// Steady trading since the present stop began, -1 for none.
    fn traded_since_stop(&self, now: i64) -> i64 {
        let stopped = self
            .current_stop_from
            .or_else(|| self.day.windows.last().map(|w| w.from))
            .unwrap_or(i64::MIN);
        self.trading_since
            .map_or(-1, |s| now.saturating_sub(s.max(stopped)))
    }

    fn resumed_early(&self, now: i64) -> bool {
        self.day.source == HaltSource::Rule && self.trading_for(now) >= EARLY_RESUME_TRADING_SECS
    }

    fn advance(
        &mut self,
        inp: &HaltInputs,
        reading: Option<Reading>,
        calendar: Option<&crate::trading_calendar::TradingCalendar>,
    ) {
        let now = inp.now;
        match self.day.state {
            HaltState::Unknown | HaltState::Open | HaltState::NearHalt | HaltState::Suspected => {
                self.watch(inp, reading, calendar);
            }
            HaltState::Halted => {
                if self.resumed_early(now) {
                    self.resume(inp, reading, calendar);
                } else if self.day.resume_at.is_some_and(|r| now >= r) {
                    self.day.state = HaltState::Reopening;
                }
            }
            HaltState::Reopening => {
                let due = self.day.trading_from.is_none_or(|t| now >= t);
                if (due && self.trading_for(now) >= REOPEN_TRADING_SECS) || self.resumed_early(now)
                {
                    self.resume(inp, reading, calendar);
                }
            }
            HaltState::Closed => {
                if self.resumed_early(now) {
                    self.resume(inp, reading, calendar);
                }
            }
        }
    }

    /// Looks for a crossing and, once there is one, for the trades to stop.
    fn watch(
        &mut self,
        inp: &HaltInputs,
        reading: Option<Reading>,
        calendar: Option<&crate::trading_calendar::TradingCalendar>,
    ) {
        let now = inp.now;
        if !in_watch_with(now, calendar) {
            if self.day.state == HaltState::Suspected
                && self.day.crossing.is_some()
                && in_suspect_clear_window(now, calendar)
            {
                self.try_clear_suspected(now, reading);
            }
            return;
        }
        let Some(rules) = self.rules.as_ref() else {
            self.day.state = HaltState::Unknown;
            return;
        };
        if let Some(r) = reading {
            if r.percent > self.day.spent_percent {
                let c = match self.day.crossing {
                    Some(c) if c.percent >= r.percent => c,
                    _ => Crossing {
                        index: r.index,
                        percent: r.percent,
                        at: now,
                        move_bps: r.move_bps,
                    },
                };
                if rules.outcome(c.percent, c.at.rem_euclid(SECS_PER_DAY)) == HaltOutcome::NoHalt {
                    // Too late in the day for this level to stop trading.
                    self.day.spent_percent = c.percent;
                    self.day.crossing = None;
                } else {
                    self.day.crossing = Some(c);
                    self.day.state = HaltState::Suspected;
                }
                self.back_since = None;
            } else if self.day.crossing.is_some() && self.back_since.is_none() {
                self.back_since = Some(now);
            }
        }
        if let Some(c) = self.day.crossing {
            // Counted from the crossing at the earliest: at 09:15:00 the last
            // stock trade is the pre-open's, minutes old, and proves nothing.
            let since_crossing = now.saturating_sub(c.at);
            // A crossing kept from before a restart: until this process has
            // seen a trade time it cannot say that trading stopped.
            if quiet_for(inp).is_none() && self.started.is_some_and(|s| s > c.at) {
                return;
            }
            let quiet = quiet_for(inp).map_or(since_crossing, |q| q.min(since_crossing));
            if quiet >= HALT_CONFIRM_QUIET_SECS {
                let outcome = rules.outcome(c.percent, c.at.rem_euclid(SECS_PER_DAY));
                self.halt_by_rule(c, outcome, inp);
                return;
            }
            let back = self
                .back_since
                .is_some_and(|b| now.saturating_sub(b) >= SUSPECT_CLEAR_SECS);
            if !back || self.trading_for(now) < SUSPECT_CLEAR_SECS {
                return;
            }
            self.day.crossing = None;
            self.back_since = None;
        }
        self.day.state = self.classify(reading);
    }

    /// Continues clearing a pre-close `Suspected` crossing during the
    /// 15:30–15:45 (`TICK_PERSIST_END_SECS_OF_DAY_IST`) post-close tail
    /// without opening new crossings or fabricating halts from post-close quiet.
    fn try_clear_suspected(&mut self, now: i64, reading: Option<Reading>) {
        if let Some(r) = reading {
            if r.percent > self.day.spent_percent {
                self.back_since = None;
                return;
            }
            if self.back_since.is_none() {
                self.back_since = Some(now);
            }
        }
        let back = self
            .back_since
            .is_some_and(|b| now.saturating_sub(b) >= SUSPECT_CLEAR_SECS);
        if back && self.trading_for(now) >= SUSPECT_CLEAR_SECS {
            self.day.crossing = None;
            self.back_since = None;
            self.day.state = self.classify(reading);
        }
    }

    /// The state with no halt in sight.
    fn classify(&self, reading: Option<Reading>) -> HaltState {
        let (Some(_), Some(r)) = (self.rules.as_ref(), reading) else {
            return HaltState::Unknown;
        };
        // One percent of slack on the way back, so the line is not crossed
        // back and forth every second.
        let line = if self.day.state == HaltState::NearHalt {
            self.warn_bps.saturating_sub(100)
        } else {
            self.warn_bps
        };
        if r.move_bps.abs() >= line {
            HaltState::NearHalt
        } else {
            HaltState::Open
        }
    }

    fn halt_by_rule(&mut self, c: Crossing, outcome: HaltOutcome, inp: &HaltInputs) {
        match outcome {
            HaltOutcome::NoHalt => return,
            HaltOutcome::Timed {
                halt_secs,
                auction_secs,
            } => {
                let resume = c.at.saturating_add(halt_secs);
                self.day.state = HaltState::Halted;
                self.day.resume_at = Some(resume);
                self.day.trading_from = Some(resume.saturating_add(auction_secs));
            }
            HaltOutcome::RestOfDay => {
                self.day.state = HaltState::Closed;
                self.day.resume_at = None;
                self.day.trading_from = None;
            }
        }
        self.day.source = HaltSource::Rule;
        self.day.spent_percent = self.day.spent_percent.max(c.percent);
        self.back_since = None;
        self.open_window(first_quiet_second(inp).unwrap_or(c.at));
    }

    fn command(&mut self, command: HaltCommand, inp: &HaltInputs, reading: Option<Reading>) {
        let now = inp.now;
        let (state, resume_at) = match command {
            HaltCommand::Clear => {
                // The owner's word: whatever level it sits beyond is used up.
                let seen = reading.map_or(0, |r| r.percent);
                self.reopen(now, reading, seen.max(self.stopped_percent));
                return;
            }
            HaltCommand::Halt { resume_at } => (HaltState::Halted, resume_at),
            HaltCommand::CloseForDay => (HaltState::Closed, None),
        };
        let from = if trading_now(inp) {
            now
        } else {
            first_quiet_second(inp).unwrap_or(now)
        };
        self.open_window(from);
        self.day.state = state;
        self.day.source = HaltSource::Operator;
        self.day.resume_at = resume_at;
        self.day.trading_from = resume_at;
        self.day.trades_back = false;
    }

    /// Trading came back by itself. Only a level reached before that is used
    /// up: one crossed in the first seconds after it is a new crossing, looked
    /// at in the same second, or a second halt would be missed.
    fn resume(
        &mut self,
        inp: &HaltInputs,
        reading: Option<Reading>,
        calendar: Option<&crate::trading_calendar::TradingCalendar>,
    ) {
        self.reopen(inp.now, reading, self.stopped_percent);
        self.watch(inp, reading, calendar);
    }

    /// Trading is on again: the window ends and every level up to `seen` is
    /// used up, so the same move cannot halt a second time.
    fn reopen(&mut self, now: i64, reading: Option<Reading>, seen: u32) {
        let to = self.trading_since.unwrap_or(now);
        if let Some(w) = self.day.windows.last_mut()
            && w.to.is_none()
        {
            w.to = Some(to.max(w.from));
        }
        let crossed = self.day.crossing.map_or(0, |c| c.percent);
        self.day.spent_percent = self.day.spent_percent.max(seen).max(crossed);
        self.stopped_percent = 0;
        self.current_stop_from = None;
        self.day.crossing = None;
        self.day.resume_at = None;
        self.day.trading_from = None;
        self.day.source = HaltSource::Rule;
        self.back_since = None;
        self.day.state = self.classify(reading);
    }

    /// Starts a window unless one is already open. Past the last slot the
    /// newest window is opened again, which only refuses more candles.
    fn open_window(&mut self, from: i64) {
        let room = self.day.windows.len() < MAX_HALT_WINDOWS;
        let after = match self.day.windows.last_mut() {
            None => from,
            Some(HaltWindow { to: None, .. }) => return,
            Some(last) if !room => {
                last.to = None;
                self.current_stop_from = Some(from);
                return;
            }
            Some(last) => last.to.unwrap_or(from).max(from),
        };
        self.current_stop_from = Some(after);
        self.day.windows.push(HaltWindow {
            from: after,
            to: None,
        });
    }

    fn note_quiet(
        &mut self,
        inp: &HaltInputs,
        calendar: Option<&crate::trading_calendar::TradingCalendar>,
    ) -> bool {
        let looking = matches!(
            self.day.state,
            HaltState::Unknown | HaltState::Open | HaltState::NearHalt
        );
        let quiet = quiet_for(inp).is_some_and(|q| q >= QUIET_REPORT_SECS);
        if !quiet {
            self.quiet_reported = false;
            return false;
        }
        // Trading went quiet only if it was on today: the first minute still
        // remembers the pre-open, and a holiday shows yesterday's trades.
        let last = inp.last_stock_trade.max(inp.last_option_trade);
        let traded_today = in_watch_with(last, calendar)
            && last.div_euclid(SECS_PER_DAY) == inp.now.div_euclid(SECS_PER_DAY);
        let started =
            looking && !self.quiet_reported && in_watch_with(inp.now, calendar) && traded_today;
        if started {
            self.quiet_reported = true;
        }
        started
    }
}

fn ist_date_from_ist_secs(ist_secs: i64) -> Option<chrono::NaiveDate> {
    let day = ist_secs.div_euclid(SECS_PER_DAY);
    let midnight = day.checked_mul(SECS_PER_DAY)?;
    chrono::DateTime::from_timestamp(midnight, 0).map(|dt| dt.date_naive())
}

fn own_session_for(
    now: i64,
    calendar: Option<&crate::trading_calendar::TradingCalendar>,
) -> Option<(u32, u32)> {
    match calendar {
        None => {
            let ist_day = u32::try_from(now.div_euclid(SECS_PER_DAY)).ok()?;
            crate::market_hours::own_session_on_ist_day(ist_day)
        }
        Some(cal) => cal.own_session_secs(ist_date_from_ist_secs(now)?),
    }
}

fn resolve_calendar(
    calendar: Option<&crate::trading_calendar::TradingCalendar>,
) -> Option<&crate::trading_calendar::TradingCalendar> {
    match calendar {
        Some(cal) => Some(cal),
        None => crate::market_hours::installed_session_calendar(),
    }
}

fn in_watch_with(now: i64, calendar: Option<&crate::trading_calendar::TradingCalendar>) -> bool {
    let sod = now.rem_euclid(SECS_PER_DAY);
    let sod_u32 = u32::try_from(sod).unwrap_or(0);
    if let Some((start, end)) = own_session_for(now, calendar) {
        if !(i64::from(start)..i64::from(end)).contains(&sod) {
            return false;
        }
        let in_break = resolve_calendar(calendar).is_some_and(|cal| {
            ist_date_from_ist_secs(now)
                .and_then(|date| cal.special_windows(date))
                .is_some_and(|w| w.in_break(sod_u32))
        });
        return !in_break;
    }
    if let Some(cal) = resolve_calendar(calendar)
        && let Some(date) = ist_date_from_ist_secs(now)
        && cal
            .special_window_in_force(date, sod_u32)
            .is_some_and(|(s, e)| (s..e).contains(&sod_u32))
    {
        return true;
    }
    (HALT_WATCH_OPEN_SOD..HALT_WATCH_CLOSE_SOD).contains(&sod)
}

fn in_suspect_clear_window(
    now: i64,
    calendar: Option<&crate::trading_calendar::TradingCalendar>,
) -> bool {
    let sod = now.rem_euclid(SECS_PER_DAY);
    let tail = i64::from(crate::constants::TICK_PERSIST_END_SECS_OF_DAY_IST)
        .saturating_sub(HALT_WATCH_CLOSE_SOD);
    if let Some((_, end)) = own_session_for(now, calendar) {
        let close = i64::from(end);
        return (close..close.saturating_add(tail).min(SECS_PER_DAY)).contains(&sod);
    }
    if let Some(cal) = resolve_calendar(calendar)
        && let Some(date) = ist_date_from_ist_secs(now)
        && let Some((_, end)) = cal.muhurat_session_secs(date)
    {
        let close = i64::from(end);
        if (close..close.saturating_add(tail).min(SECS_PER_DAY)).contains(&sod) {
            return true;
        }
    }
    (HALT_WATCH_CLOSE_SOD..i64::from(crate::constants::TICK_PERSIST_END_SECS_OF_DAY_IST))
        .contains(&sod)
}

#[cfg(test)]
fn in_watch(now: i64) -> bool {
    in_watch_with(now, None)
}

/// Both a stock and an option traded in the last few seconds when NSE cash
/// equities are subscribed, or an option alone when NSE equities are paused
/// (`[dhan_universe].subscribe_nse_equities = false`, Quote 73) so market-halt
/// auto-recovery still fires (guarding backward clock steps so a trade far in
/// the future never looks live).
fn trading_now(inp: &HaltInputs) -> bool {
    let is_live = |t: i64| -> bool {
        if t <= 0 {
            return false;
        }
        let delta = inp.now.saturating_sub(t);
        (-5..=TRADING_LIVE_SECS).contains(&delta)
    };
    if crate::market_hours::nse_equities_subscription_enabled() {
        is_live(inp.last_stock_trade) && is_live(inp.last_option_trade)
    } else {
        is_live(inp.last_option_trade)
    }
}

/// Seconds since the last trade of either kind. `None` when none was seen.
fn quiet_for(inp: &HaltInputs) -> Option<i64> {
    let last = inp.last_stock_trade.max(inp.last_option_trade);
    (last > 0).then(|| inp.now.saturating_sub(last))
}

fn first_quiet_second(inp: &HaltInputs) -> Option<i64> {
    let last = inp.last_stock_trade.max(inp.last_option_trade);
    (last > 0 && last.div_euclid(SECS_PER_DAY) == inp.now.div_euclid(SECS_PER_DAY))
        .then(|| last.saturating_add(1).min(inp.now))
}

// ---------------------------------------------------------------------------
// The shared switch
// ---------------------------------------------------------------------------

const FLAG_GUARD_ORDERS: u8 = 1;
const FLAG_PAUSE_CHECKS: u8 = 2;
const SOD_BITS: u32 = 17;
const SOD_MASK: u64 = (1 << SOD_BITS) - 1;
/// The bit of `word` above the trading second: trades are back.
const TRADES_BACK_BIT: u64 = 1 << (8 + SOD_BITS);

/// Consistent single-read snapshot of [`HaltSwitch`] (`beat` Acquire first,
/// then `word` Acquire once).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SwitchSnapshot {
    state: HaltState,
    trading_from: Option<i64>,
    trades_back: bool,
}

/// What the watcher publishes and everyone else reads. One writer.
#[derive(Debug)]
pub struct HaltSwitch {
    /// `day << 32 | trades back << 25 | expected trading second of day << 8 |
    /// state`, 0 = never.
    word: AtomicU64,
    /// The watcher's last second, IST epoch; 0 = never ran.
    beat: AtomicI64,
    flags: AtomicU8,
    /// `day << 34 | from << 17 | to`, seconds of day; `to` 0 = still open.
    windows: [AtomicU64; MAX_HALT_WINDOWS],
    command: Mutex<Option<HaltCommand>>,
}

/// The process-wide switch.
pub static SWITCH: HaltSwitch = HaltSwitch::new();

impl Default for HaltSwitch {
    fn default() -> Self {
        Self::new()
    }
}

/// `day` as the unsigned number the words carry; 0 for a day before 1970.
fn day_bits(day: i64) -> u64 {
    u64::try_from(day).unwrap_or(0)
}

/// Seconds relative to `day * SECS_PER_DAY`, clamped to `0..=86_400` so
/// midnight or cross-day timestamps never wrap 24h into the past.
fn rel_sod_bits(day: i64, secs: i64) -> u64 {
    let day_start = day.saturating_mul(SECS_PER_DAY);
    let rel = secs.saturating_sub(day_start).clamp(0, SECS_PER_DAY);
    u64::try_from(rel).unwrap_or(0)
}

impl HaltSwitch {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            word: AtomicU64::new(0),
            beat: AtomicI64::new(0),
            flags: AtomicU8::new(0),
            windows: [const { AtomicU64::new(0) }; MAX_HALT_WINDOWS],
            command: Mutex::new(None),
        }
    }

    /// Turns the two effects on. Once at boot, before any reader starts.
    pub fn set_effects(&self, guard_paper_orders: bool, pause_silence_checks: bool) {
        let mut f = 0;
        if guard_paper_orders {
            f |= FLAG_GUARD_ORDERS;
        }
        if pause_silence_checks {
            f |= FLAG_PAUSE_CHECKS;
        }
        self.flags.store(f, Ordering::Release);
    }

    /// Whether paper entries are guarded at all. One load.
    #[must_use]
    pub fn guards_orders(&self) -> bool {
        self.flags.load(Ordering::Acquire) & FLAG_GUARD_ORDERS != 0
    }

    /// The watcher's once-a-second store. Windows first, so a reader that
    /// sees the new state also sees its window.
    pub fn publish(&self, day: &HaltDay, now: i64) {
        for (i, slot) in self.windows.iter().enumerate() {
            let packed = day.windows.get(i).map_or(0, |w| {
                let to = w.to.map_or(0, |t| rel_sod_bits(day.day, t).max(1));
                (day_bits(day.day) << (SOD_BITS * 2))
                    | (rel_sod_bits(day.day, w.from) << SOD_BITS)
                    | to
            });
            slot.store(packed, Ordering::Release);
        }
        let word = (day_bits(day.day) << 32)
            | (day.trading_from.map_or(0, |t| rel_sod_bits(day.day, t)) << 8)
            | (if day.trades_back { TRADES_BACK_BIT } else { 0 })
            | u64::from(day.state.code());
        self.word.store(word, Ordering::Release);
        self.beat.store(now, Ordering::Release);
    }

    /// Loads `beat` (`Acquire`) FIRST, then `word` (`Acquire`) ONCE, matching
    /// [`Self::publish`]'s release order (`windows` -> `word` -> `beat`) so
    /// ARM64 readers never observe a torn state or stale word.
    fn snapshot(&self, now: i64) -> SwitchSnapshot {
        let beat = self.beat.load(Ordering::Acquire);
        let fresh = beat > 0 && now.saturating_sub(beat).saturating_abs() <= WATCHER_STALE_SECS;
        if !fresh {
            return SwitchSnapshot {
                state: HaltState::Unknown,
                trading_from: None,
                trades_back: false,
            };
        }
        let word = self.word.load(Ordering::Acquire);
        let day = now.div_euclid(SECS_PER_DAY);
        if word >> 32 != day_bits(day) {
            return SwitchSnapshot {
                state: HaltState::Unknown,
                trading_from: None,
                trades_back: false,
            };
        }
        // APPROVED: masked to the low byte.
        #[allow(clippy::cast_possible_truncation)]
        let code = (word & 0xff) as u8;
        let sod = i64::try_from((word >> 8) & SOD_MASK).unwrap_or(0);
        SwitchSnapshot {
            state: HaltState::from_code(code),
            trading_from: (sod > 0).then(|| day.saturating_mul(SECS_PER_DAY).saturating_add(sod)),
            trades_back: word & TRADES_BACK_BIT != 0,
        }
    }

    /// Whether the watcher beat recently.
    #[must_use]
    pub fn is_fresh(&self, now: i64) -> bool {
        let beat = self.beat.load(Ordering::Acquire);
        beat > 0 && now.saturating_sub(beat).saturating_abs() <= WATCHER_STALE_SECS
    }

    /// The state at IST epoch second `now`. A stopped watcher or another
    /// day's word reads `Unknown`, which refuses. Two loads.
    #[must_use]
    pub fn state_at(&self, now: i64) -> HaltState {
        self.snapshot(now).state
    }

    /// The second normal trading is expected, when a halt is timed.
    #[must_use]
    pub fn trading_from(&self, now: i64) -> Option<i64> {
        self.snapshot(now).trading_from
    }

    /// Whether `[open, end)` shares a second with a halt of its day. O(8).
    #[must_use]
    pub fn touches_halt(&self, open: i64, end: i64) -> bool {
        self.halt_windows(open.div_euclid(SECS_PER_DAY))
            .any(|w| w.overlaps(open, end))
    }

    /// The halts of `day` (days since 1970-01-01 IST). O(8), no allocation.
    pub fn halt_windows(&self, day: i64) -> impl Iterator<Item = HaltWindow> + '_ {
        self.windows.iter().filter_map(move |slot| {
            let w = slot.load(Ordering::Acquire);
            if w == 0 || w >> (SOD_BITS * 2) != day_bits(day) {
                return None;
            }
            let secs = |bits: u64| {
                day.saturating_mul(SECS_PER_DAY)
                    .saturating_add(i64::try_from(bits).unwrap_or(0))
            };
            let to = w & SOD_MASK;
            Some(HaltWindow {
                from: secs((w >> SOD_BITS) & SOD_MASK),
                to: (to != 0).then(|| secs(to)),
            })
        })
    }

    /// Why a new paper entry decided on the candle `[open, end)` is refused at
    /// `now`, or `None`. Always `None` while the guard is off. Never ask it
    /// about an exit. O(8), no lock, no allocation.
    #[must_use]
    pub fn entry_refusal(&self, now: i64, open: i64, end: i64) -> Option<&'static str> {
        if !self.guards_orders() {
            return None;
        }
        self.snapshot(now)
            .state
            .entry_refusal()
            .or_else(|| self.touches_halt(open, end).then_some(REASON_HALT_CANDLE))
    }

    /// Whether the silence-only feed checks stand down at `now`: halted or
    /// closed, and for a timed halt at most [`CHECK_PAUSE_GRACE_SECS`] past
    /// the expected restart, so ticks that never come back are still caught.
    /// A stop with no known end pauses them only until trades have been back
    /// for [`EARLY_RESUME_TRADING_SECS`], so a stop the owner forgot to clear
    /// never hides a dead feed. `suspected` and `unknown` never pause
    /// anything. O(1).
    #[must_use]
    pub fn pauses_silence_checks(&self, now: i64) -> bool {
        if self.flags.load(Ordering::Acquire) & FLAG_PAUSE_CHECKS == 0 {
            return false;
        }
        let snap = self.snapshot(now);
        if snap.trades_back {
            return false;
        }
        match snap.state {
            HaltState::Halted | HaltState::Reopening => snap
                .trading_from
                .is_none_or(|t| now < t.saturating_add(CHECK_PAUSE_GRACE_SECS)),
            HaltState::Closed => true,
            HaltState::Unknown | HaltState::Open | HaltState::NearHalt | HaltState::Suspected => {
                false
            }
        }
    }

    /// Leaves the owner's command for the watcher, which takes it within a
    /// second. `false` when no watcher is running. Cold.
    pub fn leave_command(&self, command: HaltCommand, now: i64) -> bool {
        if !self.is_fresh(now) {
            return false;
        }
        *self.command.lock().unwrap_or_else(PoisonError::into_inner) = Some(command);
        true
    }

    /// The command left since the last call. Cold, the watcher only.
    pub fn take_command(&self) -> Option<HaltCommand> {
        self.command
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

#[cfg(test)]
#[path = "market_halt_tests.rs"]
mod tests;

#[cfg(test)]
mod wave49_tests {
    use super::*;

    fn valid_rules_config() -> MarketHaltConfig {
        MarketHaltConfig {
            enabled: true,
            guard_paper_orders: true,
            pause_silence_checks: true,
            warn_percent: 8,
            rules_source: "NSE circular".to_owned(),
            rules_checked_on: "2026-12-28".to_owned(),
            rules: vec![
                HaltRuleConfig {
                    move_percent: 10,
                    from_ist: "09:15".to_owned(),
                    until_ist: "13:00".to_owned(),
                    halt_minutes: 45,
                    auction_minutes: 15,
                    rest_of_day: false,
                    trading_goes_on: false,
                },
                HaltRuleConfig {
                    move_percent: 10,
                    from_ist: "13:00".to_owned(),
                    until_ist: "14:30".to_owned(),
                    halt_minutes: 15,
                    auction_minutes: 15,
                    rest_of_day: false,
                    trading_goes_on: false,
                },
                HaltRuleConfig {
                    move_percent: 10,
                    from_ist: "14:30".to_owned(),
                    until_ist: "15:30".to_owned(),
                    halt_minutes: 0,
                    auction_minutes: 0,
                    rest_of_day: false,
                    trading_goes_on: true,
                },
                HaltRuleConfig {
                    move_percent: 20,
                    from_ist: "09:15".to_owned(),
                    until_ist: "15:30".to_owned(),
                    halt_minutes: 0,
                    auction_minutes: 0,
                    rest_of_day: true,
                    trading_goes_on: false,
                },
            ],
        }
    }

    /// 2026-12-28 (Monday) IST seconds since epoch + `hh:mm:ss`.
    fn ist_sec(hh: i64, mm: i64, ss: i64) -> i64 {
        const DAY_2026_12_28: i64 = 20_815;
        DAY_2026_12_28 * SECS_PER_DAY + hh * 3_600 + mm * 60 + ss
    }

    #[test]
    fn test_wave49_from_config_rejects_out_of_range_rule_numbers() {
        for (move_percent, halt_minutes, auction_minutes) in
            [(0, 45, 15), (51, 45, 15), (10, 376, 15), (10, 45, 61)]
        {
            let mut cfg = valid_rules_config();
            cfg.rules[0].move_percent = move_percent;
            cfg.rules[0].halt_minutes = halt_minutes;
            cfg.rules[0].auction_minutes = auction_minutes;
            let err = HaltRules::from_config(&cfg).expect_err("out-of-range rule must fail");
            assert!(
                err.contains("out of range"),
                "expected 'out of range' for ({move_percent}, {halt_minutes}, {auction_minutes}), got: {err}"
            );
        }
    }

    #[test]
    fn test_wave49_worst_reading_keeps_larger_first_index_over_smaller_second() {
        let rules = HaltRules::from_config(&valid_rules_config()).expect("rules");
        let machine = HaltMachine::new(Some(rules), 8, None);
        let inp = HaltInputs {
            now: ist_sec(10, 0, 0),
            indices: [
                Some(IndexReading {
                    price_paise: 88_000,
                    close_paise: 100_000,
                }), // -12% (-1200 bps)
                Some(IndexReading {
                    price_paise: 105_000,
                    close_paise: 100_000,
                }), // +5% (+500 bps) — smaller |move_bps|
            ],
            last_stock_trade: ist_sec(10, 0, 0),
            last_option_trade: ist_sec(10, 0, 0),
        };
        let worst = machine.worst_reading(&inp).expect("worst reading");
        assert_eq!(worst.index, 0);
        assert_eq!(worst.move_bps, -1_200);
        assert_eq!(worst.percent, 10);
    }

    #[test]
    fn test_wave49_halted_and_closed_early_resume_and_no_halt_guard() {
        let rules = HaltRules::from_config(&valid_rules_config()).expect("rules");
        let day_num = ist_sec(10, 0, 0).div_euclid(SECS_PER_DAY);

        // 1. HaltState::Halted (rule-based) resumes early after EARLY_RESUME_TRADING_SECS.
        let mut halted_day = HaltDay::new(day_num);
        halted_day.state = HaltState::Halted;
        halted_day.source = HaltSource::Rule;
        halted_day.spent_percent = 10;
        halted_day.resume_at = Some(ist_sec(10, 45, 0));
        halted_day.trading_from = Some(ist_sec(11, 0, 0));
        halted_day.windows.push(HaltWindow {
            from: ist_sec(10, 0, 0),
            to: None,
        });
        let mut halted_machine = HaltMachine::new(Some(rules.clone()), 8, Some(halted_day));
        let calm = [
            Some(IndexReading {
                price_paise: 99_000,
                close_paise: 100_000,
            }),
            None,
        ];
        let t0 = ist_sec(10, 5, 0);
        halted_machine.step(
            &HaltInputs {
                now: t0,
                indices: calm,
                last_stock_trade: t0,
                last_option_trade: t0,
            },
            None,
        );
        assert_eq!(halted_machine.day().state, HaltState::Halted);
        let t1 = t0 + EARLY_RESUME_TRADING_SECS;
        halted_machine.step(
            &HaltInputs {
                now: t1,
                indices: calm,
                last_stock_trade: t1,
                last_option_trade: t1,
            },
            None,
        );
        assert_eq!(halted_machine.day().state, HaltState::Open);

        // 2. HaltState::Closed (rule-based) resumes early after EARLY_RESUME_TRADING_SECS.
        let mut closed_day = HaltDay::new(day_num);
        closed_day.state = HaltState::Closed;
        closed_day.source = HaltSource::Rule;
        closed_day.spent_percent = 20;
        closed_day.windows.push(HaltWindow {
            from: ist_sec(10, 0, 0),
            to: None,
        });
        let mut closed_machine = HaltMachine::new(Some(rules.clone()), 8, Some(closed_day));
        closed_machine.step(
            &HaltInputs {
                now: t0,
                indices: calm,
                last_stock_trade: t0,
                last_option_trade: t0,
            },
            None,
        );
        assert_eq!(closed_machine.day().state, HaltState::Closed);
        closed_machine.step(
            &HaltInputs {
                now: t1,
                indices: calm,
                last_stock_trade: t1,
                last_option_trade: t1,
            },
            None,
        );
        assert_eq!(closed_machine.day().state, HaltState::Open);

        // 3. Direct defensive guard: halt_by_rule with HaltOutcome::NoHalt is a no-op.
        let mut no_halt_machine = HaltMachine::new(Some(rules), 8, None);
        let crossing = Crossing {
            index: 0,
            percent: 10,
            at: ist_sec(14, 35, 0),
            move_bps: -1_050,
        };
        let inp = HaltInputs {
            now: ist_sec(14, 36, 0),
            indices: calm,
            last_stock_trade: ist_sec(14, 35, 0),
            last_option_trade: ist_sec(14, 35, 0),
        };
        no_halt_machine.halt_by_rule(crossing, HaltOutcome::NoHalt, &inp);
        assert_eq!(no_halt_machine.day().state, HaltState::Unknown);
        assert_eq!(no_halt_machine.day().spent_percent, 0);
        assert!(no_halt_machine.day().windows.is_empty());
    }

    #[test]
    fn test_wave49_switch_pauses_silence_checks_in_closed_state() {
        let now = ist_sec(11, 0, 0);
        let day_num = now.div_euclid(SECS_PER_DAY);
        let switch = HaltSwitch::new();
        switch.set_effects(true, true);

        let mut closed_day = HaltDay::new(day_num);
        closed_day.state = HaltState::Closed;
        closed_day.source = HaltSource::Rule;
        closed_day.trades_back = false;
        switch.publish(&closed_day, now);
        assert!(switch.pauses_silence_checks(now));

        // Once trades_back is set, silence checks resume even in Closed state.
        closed_day.trades_back = true;
        switch.publish(&closed_day, now);
        assert!(!switch.pauses_silence_checks(now));

        assert_eq!(HaltSource::Rule.label(), "rule");
        assert_eq!(HaltSource::Operator.label(), "operator");
    }

    #[test]
    fn test_wave50_trading_for_resumed_early_and_first_quiet_second() {
        let rules = HaltRules::from_config(&valid_rules_config()).expect("valid rules");
        let mut machine = HaltMachine::new(Some(rules), 8, None);
        let t_cross = ist_sec(10, 0, 0);

        // Kills `trading_for` & `traded_since_stop` `delete -` (-1 vs +1) when trading_since is None.
        assert_eq!(machine.trading_for(t_cross), -1);
        assert_eq!(machine.traded_since_stop(t_cross), -1);

        let calm = [
            Some(IndexReading {
                price_paise: 2_400_000,
                close_paise: 2_400_000,
            }),
            None,
        ];
        let drop10 = [
            Some(IndexReading {
                price_paise: 2_150_000,
                close_paise: 2_400_000,
            }),
            None,
        ];

        // Trigger a rule-based Halted state (45 min halt from 10:00:00).
        machine.step(
            &HaltInputs {
                now: t_cross,
                indices: drop10,
                last_stock_trade: t_cross,
                last_option_trade: t_cross,
            },
            None,
        );
        assert_eq!(machine.day().state, HaltState::Suspected);

        machine.step(
            &HaltInputs {
                now: t_cross + HALT_CONFIRM_QUIET_SECS,
                indices: drop10,
                last_stock_trade: t_cross,
                last_option_trade: t_cross,
            },
            None,
        );
        assert_eq!(machine.day().state, HaltState::Halted);
        assert_eq!(machine.day().source, HaltSource::Rule);
        // While halted and quiet, trading_since is cleared so both helpers return -1.
        assert_eq!(machine.trading_for(t_cross + HALT_CONFIRM_QUIET_SECS), -1);
        assert_eq!(
            machine.traded_since_stop(t_cross + HALT_CONFIRM_QUIET_SECS),
            -1
        );

        // Steady trading resumes well before the 45-minute `resume_at`: kills `resumed_early -> false`.
        let t_live = t_cross + 300;
        machine.step(
            &HaltInputs {
                now: t_live,
                indices: calm,
                last_stock_trade: t_live,
                last_option_trade: t_live,
            },
            None,
        );
        assert!(!machine.resumed_early(t_live + EARLY_RESUME_TRADING_SECS - 1));
        assert_eq!(machine.day().state, HaltState::Halted);

        let t_before = t_live + EARLY_RESUME_TRADING_SECS - 1;
        machine.step(
            &HaltInputs {
                now: t_before,
                indices: calm,
                last_stock_trade: t_before,
                last_option_trade: t_before,
            },
            None,
        );
        assert_eq!(machine.day().state, HaltState::Halted);

        let t_early = t_live + EARLY_RESUME_TRADING_SECS;
        assert!(machine.resumed_early(t_early));
        machine.step(
            &HaltInputs {
                now: t_early,
                indices: calm,
                last_stock_trade: t_early,
                last_option_trade: t_early,
            },
            None,
        );
        assert_eq!(machine.day().state, HaltState::Open);

        // `first_quiet_second`: `last == 0` on day 0 kills `last > 0` -> `>=` and `&&` -> `||`.
        let zero_same_day = HaltInputs {
            now: 100,
            indices: [None, None],
            last_stock_trade: 0,
            last_option_trade: 0,
        };
        assert_eq!(first_quiet_second(&zero_same_day), None);

        // Yesterday's trade (> 0) with today's `now` kills `&&` -> `||`.
        let prev_day = HaltInputs {
            now: SECS_PER_DAY + 100,
            indices: [None, None],
            last_stock_trade: SECS_PER_DAY - 10,
            last_option_trade: 0,
        };
        assert_eq!(first_quiet_second(&prev_day), None);

        // Same-day positive trade returns `Some(last + 1)`.
        let same_day = HaltInputs {
            now: SECS_PER_DAY + 100,
            indices: [None, None],
            last_stock_trade: SECS_PER_DAY + 50,
            last_option_trade: 0,
        };
        assert_eq!(first_quiet_second(&same_day), Some(SECS_PER_DAY + 51));
    }

    #[test]
    fn test_wave53_trading_now_nse_equities_subscription_toggle() {
        struct ResetEquitiesOverride;
        impl Drop for ResetEquitiesOverride {
            fn drop(&mut self) {
                crate::market_hours::set_test_nse_equities_subscription_override(None);
            }
        }
        let _guard = ResetEquitiesOverride;

        let now = 10_000_i64;
        let option_only = HaltInputs {
            now,
            indices: [None, None],
            last_stock_trade: 0,
            last_option_trade: now - 1,
        };
        let stock_only = HaltInputs {
            now,
            indices: [None, None],
            last_stock_trade: now - 1,
            last_option_trade: 0,
        };
        let both_live = HaltInputs {
            now,
            indices: [None, None],
            last_stock_trade: now - 1,
            last_option_trade: now - 1,
        };
        let stale_option = HaltInputs {
            now,
            indices: [None, None],
            last_stock_trade: 0,
            last_option_trade: now - TRADING_LIVE_SECS - 1,
        };
        let future_option = HaltInputs {
            now,
            indices: [None, None],
            last_stock_trade: 0,
            last_option_trade: now + 6,
        };

        // Branch 1: NSE equities enabled (true) -> requires BOTH stock and option trades.
        crate::market_hours::set_test_nse_equities_subscription_override(Some(true));
        assert!(trading_now(&both_live));
        assert!(!trading_now(&option_only));
        assert!(!trading_now(&stock_only));

        // Branch 2: NSE equities paused (false) -> requires ONLY option trade (ignores missing stock).
        crate::market_hours::set_test_nse_equities_subscription_override(Some(false));
        assert!(trading_now(&option_only));
        assert!(trading_now(&both_live));
        assert!(!trading_now(&stock_only));
        assert!(!trading_now(&stale_option));
        assert!(!trading_now(&future_option));

        // Exact `is_live` boundary pins under NSE-equities-paused branch:
        // 1) `now = 1, last_option_trade = 0` -> `false` (kills `t <= 0` -> `t < 0`).
        let zero_option_at_one = HaltInputs {
            now: 1,
            indices: [None, None],
            last_stock_trade: 0,
            last_option_trade: 0,
        };
        assert!(!trading_now(&zero_option_at_one));

        // 2) `last_option_trade = now + 5` (delta == -5) -> `true` (kills `-5` inclusive edge).
        let exact_future_edge = HaltInputs {
            now,
            indices: [None, None],
            last_stock_trade: 0,
            last_option_trade: now + 5,
        };
        assert!(trading_now(&exact_future_edge));

        // 3) `last_option_trade = now - TRADING_LIVE_SECS` -> `true` (kills `..=` -> `..`).
        let exact_stale_edge = HaltInputs {
            now,
            indices: [None, None],
            last_stock_trade: 0,
            last_option_trade: now - TRADING_LIVE_SECS,
        };
        assert!(trading_now(&exact_stale_edge));
    }
}
