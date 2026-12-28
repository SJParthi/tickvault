//! Special market days: a full market day on a weekend, a Muhurat session, a
//! drill day traded in two parts, a mock session, and a normal day the
//! exchange cut short. Plus the rule for what a paper strategy may do on them.
//!
//! # Where the dates come from
//!
//! | Kind | Row(s) in the config | Built from |
//! |---|---|---|
//! | Muhurat | `[[trading.muhurat_trading_dates]]` | as before |
//! | mock | `[[trading.nse_mock_trading_dates]]` | as before |
//! | full market day on a weekend | a `muhurat_trading_dates` row with the times, plus a `[[special_sessions.days]]` row, `kind = "full_day"` | NSE circular |
//! | drill in two parts | the same two rows, `kind = "drill"`, with the break | NSE circular |
//! | a trading day cut short | one `[[special_sessions.days]]` row, `kind = "cut_short"` | added by hand afterwards |
//!
//! The times stay in `muhurat_trading_dates` on purpose: terraform's box
//! start, every workflow's deploy freeze and the liveness alarm arming already
//! read that list, so a weekend market day typed there starts the box and
//! freezes deploys with no second list to keep equal. The `special_sessions`
//! row says what kind of day it is, so a full market day is an ordinary
//! trading day inside the app and never a festival day.
//!
//! No date here is invented: every `special_sessions` row must name its NSE
//! circular, and a row that is incomplete, repeated, or contradicts the other
//! lists stops the config from loading.
//!
//! # Compared with brutex (read 2026-12-24, behaviour only)
//!
//! brutex keeps a full weekend market day as a valid previous day and leaves
//! out Muhurat and drill days; [`TradingCalendar::previous_regular_day`] does
//! the same. brutex holds at most two windows per date; so does
//! [`SessionWindows`]. Two brutex engines use opposite Muhurat rules, so the
//! rule here is per strategy, and a strategy with no row stays out.
//!
//! # Complexity
//!
//! Every lookup is one or two hash probes, O(1), no allocation.
//! [`TradingCalendar::previous_regular_day`] and
//! [`TradingCalendar::next_special_day`] walk at most a fixed number of days;
//! they run at boot and after the close, never per tick.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail};
use chrono::{Datelike, NaiveDate, Weekday};
use serde::Deserialize;

use crate::constants::{SECONDS_PER_DAY, TICK_PERSIST_END_SECS_OF_DAY_IST};
use crate::trading_calendar::{TradingCalendar, parse_session_hhmm};

/// A full market day must cover continuous trading, 09:15 to 15:30 IST.
const FULL_DAY_START_AT_LATEST_SECS: u32 = 9 * 3_600 + 15 * 60;
const FULL_DAY_END_AT_EARLIEST_SECS: u32 = 15 * 3_600 + 30 * 60;

/// Calendar days searched back for the previous regular day.
const PREVIOUS_REGULAR_DAY_LOOKBACK_DAYS: u32 = 14;

/// Refusal: the day is an exchange mock session; its prices are not real.
pub const REASON_MOCK_SESSION: &str = "special_day:mock_session";
/// Refusal: the strategy's rule for this kind of day is to stay out.
pub const REASON_NO_ENTRY_RULE: &str = "special_day:session_no_entry";
/// Refusal: the special session's times are not in the config.
pub const REASON_TIMES_UNKNOWN: &str = "special_day:times_unknown";
/// Refusal: the candle and its fill time do not fit inside one trading window.
pub const REASON_OUTSIDE_WINDOW: &str = "special_day:outside_window";
/// Refusal: the exchange holds no session on this date.
pub const REASON_NO_SESSION: &str = "special_day:no_session";
/// Refusal: the day's kind is not known (no calendar is installed, or its
/// year's holiday list is not loaded).
pub const REASON_CALENDAR_UNKNOWN: &str = "special_day:calendar_unknown";

/// `[special_sessions]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpecialSessionsConfig {
    /// Refuse new paper entries a special day does not allow (see
    /// [`EntryGate`]). Exits are never refused. Default OFF.
    pub order_rules_enabled: bool,
    /// The dated days that are not in the Muhurat or mock lists alone.
    pub days: Vec<SpecialDayEntry>,
    /// What each strategy may do on a Muhurat or drill day. A strategy with
    /// no row takes no entry on either.
    pub strategy_rules: Vec<StrategyDayRule>,
}

/// One `[[special_sessions.days]]` row.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecialDayEntry {
    /// `YYYY-MM-DD` (IST).
    pub date: String,
    pub kind: SpecialDayKind,
    /// The NSE circular the row was typed from. Must not be empty.
    pub circular: String,
    /// Start and end of the break of a drill day, `HH:MM` IST; both or none.
    #[serde(default)]
    pub break_start_ist: String,
    #[serde(default)]
    pub break_end_ist: String,
}

/// The kinds a `[[special_sessions.days]]` row can carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpecialDayKind {
    /// A Saturday or Sunday with a normal full session (Budget day).
    FullDay,
    /// A real but short session, usually in two parts (drill Saturday).
    Drill,
    /// A trading day the exchange cut short. It was traded normally until it
    /// stopped, but it is not a valid previous day.
    CutShort,
}

/// One `[[special_sessions.strategy_rules]]` row.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategyDayRule {
    /// The recipe's name, exactly.
    pub strategy: String,
    #[serde(default)]
    pub muhurat: DayRule,
    #[serde(default)]
    pub drill: DayRule,
}

/// What a strategy may do on a special day.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DayRule {
    /// Take no new entry. Exits still go out.
    #[default]
    NoEntry,
    /// Trade under the strategy's normal rules, inside the trading windows.
    Trade,
}

/// What kind of day a date is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DayKind {
    /// No session: an ordinary weekend or holiday.
    Closed,
    /// An ordinary trading day.
    Regular,
    /// A weekend day with a normal full session.
    FullDay,
    /// A Muhurat session.
    Muhurat,
    /// A drill session, usually in two parts.
    Drill,
    /// An exchange mock session: test prices, nothing settles.
    Mock,
    /// A trading day the exchange cut short.
    CutShort,
}

impl DayKind {
    /// Whether this day can stand as "yesterday" (previous close, pivots).
    #[must_use]
    pub const fn is_regular_reference(self) -> bool {
        matches!(self, Self::Regular | Self::FullDay)
    }

    /// Whether a real session other than an ordinary trading day is held.
    #[must_use]
    pub const fn is_special_session(self) -> bool {
        matches!(self, Self::FullDay | Self::Muhurat | Self::Drill)
    }
}

/// The trading windows of a Muhurat or drill day: one, or two with a break
/// between them. IST seconds of day, ends exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionWindows {
    first: (u32, u32),
    second: Option<(u32, u32)>,
}

impl SessionWindows {
    /// The windows of a session `[start, end)` with an optional `[start, end)`
    /// break strictly inside it. A break that does not fit is ignored here;
    /// the config loader refuses it.
    #[must_use]
    pub const fn new(session: (u32, u32), pause: Option<(u32, u32)>) -> Self {
        match pause {
            Some((from, to)) if session.0 < from && from < to && to < session.1 => Self {
                first: (session.0, from),
                second: Some((to, session.1)),
            },
            _ => Self {
                first: session,
                second: None,
            },
        }
    }

    /// The window `secs` belongs to: the first until it ends, then the second
    /// (also during the break, when it is the one still to come).
    #[must_use]
    pub const fn in_force(&self, secs: u32) -> (u32, u32) {
        match self.second {
            Some(second) if secs >= self.first.1 => second,
            _ => self.first,
        }
    }

    /// Whether `secs` is between the two windows.
    #[must_use]
    pub const fn in_break(&self, secs: u32) -> bool {
        match self.second {
            Some(second) => secs >= self.first.1 && secs < second.0,
            None => false,
        }
    }

    /// The break between the two windows, start and end; `None` with one.
    #[must_use]
    pub const fn pause(&self) -> Option<(u32, u32)> {
        match self.second {
            Some(second) => Some((self.first.1, second.0)),
            None => None,
        }
    }

    /// Whether `[from, to]` lies inside ONE window (with `from < end` so a
    /// zero-duration span at an exclusive window end / break boundary is refused).
    #[must_use]
    pub fn holds(&self, from: i64, to: i64) -> bool {
        let inside = |(start, end): (u32, u32)| {
            from >= i64::from(start) && from < i64::from(end) && from <= to && to <= i64::from(end)
        };
        inside(self.first) || self.second.is_some_and(inside)
    }

    /// Whether `secs` lies inside any window or within `tail_secs` after its
    /// close (`[start, end + tail_secs)`). Keeps a post-close tail open after
    /// Part 1 of a two-part drill day as well as after Part 2. O(1).
    #[must_use]
    pub fn contains_with_tail(&self, secs: u32, tail_secs: u32) -> bool {
        let inside =
            |(start, end): (u32, u32)| secs >= start && secs < end.saturating_add(tail_secs);
        inside(self.first) || self.second.is_some_and(inside)
    }
}

/// A day as the order rule sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderDay {
    pub kind: DayKind,
    /// The trading windows of a Muhurat or drill day; `None` on any other
    /// day, or when the times are not in the config.
    pub windows: Option<SessionWindows>,
}

/// One checked `[[special_sessions.days]]` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SpecialDay {
    kind: SpecialDayKind,
    /// The session of a full market day, whose Muhurat row the calendar drops.
    full_session: Option<(u32, u32)>,
    pause: Option<(u32, u32)>,
}

/// The checked `[[special_sessions.days]]` rows, by date.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpecialDays {
    by_date: HashMap<NaiveDate, SpecialDay>,
}

impl SpecialDays {
    /// Checks every row of `config` against `calendar` (built from the other
    /// date lists).
    ///
    /// # Errors
    /// A row or a strategy rule is incomplete, repeated, or contradicts the
    /// calendar.
    pub fn build(calendar: &TradingCalendar, config: &SpecialSessionsConfig) -> Result<Self> {
        check_strategy_rules(&config.strategy_rules)?;
        let mut by_date = HashMap::with_capacity(config.days.len());
        for entry in &config.days {
            let date = NaiveDate::parse_from_str(entry.date.trim(), "%Y-%m-%d")
                .with_context(|| format!("special_sessions: '{}' is not a date", entry.date))?;
            let day = check_day(calendar, date, entry)
                .with_context(|| format!("special_sessions day {date}"))?;
            if by_date.insert(date, day).is_some() {
                bail!("special_sessions day {date} is listed twice");
            }
        }
        Ok(Self { by_date })
    }

    /// The full market days on a weekend, in no order.
    pub fn full_market_days(&self) -> impl Iterator<Item = NaiveDate> + '_ {
        self.by_date
            .iter()
            .filter(|(_, d)| d.kind == SpecialDayKind::FullDay)
            .map(|(date, _)| *date)
    }

    /// Whether `date` is a full market day on a weekend. O(1).
    #[must_use]
    pub fn is_full_market_day(&self, date: NaiveDate) -> bool {
        self.get(date)
            .is_some_and(|d| d.kind == SpecialDayKind::FullDay)
    }

    fn get(&self, date: NaiveDate) -> Option<&SpecialDay> {
        self.by_date.get(&date)
    }
}

/// Refuses an empty or repeated strategy name: two rows for one strategy
/// would leave which one counts to their order.
fn check_strategy_rules(rules: &[StrategyDayRule]) -> Result<()> {
    let mut seen = HashSet::with_capacity(rules.len());
    for rule in rules {
        if rule.strategy.trim().is_empty() {
            bail!("special_sessions.strategy_rules: a row has no strategy name");
        }
        if !seen.insert(rule.strategy.as_str()) {
            bail!(
                "special_sessions.strategy_rules: strategy '{}' is listed twice",
                rule.strategy
            );
        }
    }
    Ok(())
}

fn check_day(
    calendar: &TradingCalendar,
    date: NaiveDate,
    entry: &SpecialDayEntry,
) -> Result<SpecialDay> {
    if entry.circular.trim().is_empty() {
        bail!("name the NSE circular it was typed from in `circular`");
    }
    if calendar.is_mock_trading_day(date) {
        bail!("the date is also in nse_mock_trading_dates; a mock session is not a real one");
    }
    let pause = parse_break(&entry.break_start_ist, &entry.break_end_ist)?;
    if entry.kind != SpecialDayKind::Drill && pause.is_some() {
        bail!("only a drill day can have a break");
    }
    if entry.kind == SpecialDayKind::CutShort {
        if !calendar.is_trading_day(date) || calendar.is_muhurat_trading_day(date) {
            bail!("only an ordinary trading day can be `cut_short`");
        }
        return Ok(SpecialDay {
            kind: entry.kind,
            full_session: None,
            pause: None,
        });
    }
    if calendar.is_trading_day(date) {
        bail!("the date is already a trading day");
    }
    let Some(session) = calendar.muhurat_session_secs(date) else {
        bail!(
            "add its [[trading.muhurat_trading_dates]] row with both times: that row starts \
             the box and freezes deploys"
        );
    };
    if !crate::muhurat::session_is_inside_capture_windows(session.0, session.1) {
        bail!("the session is outside the hours prices are saved");
    }
    let full_day = entry.kind == SpecialDayKind::FullDay;
    if full_day {
        if !matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
            bail!("a full market day on a weekday: remove its nse_holidays row instead");
        }
        if session.0 > FULL_DAY_START_AT_LATEST_SECS || session.1 < FULL_DAY_END_AT_EARLIEST_SECS {
            bail!("a full market day must cover 09:15 to 15:30 IST");
        }
    }
    if let Some((from, to)) = pause
        && (from <= session.0 || to >= session.1)
    {
        bail!("the break must lie inside the session");
    }
    Ok(SpecialDay {
        kind: entry.kind,
        full_session: full_day.then_some(session),
        pause,
    })
}

/// Both empty: no break. Otherwise both must be `HH:MM`, start before end.
fn parse_break(start: &str, end: &str) -> Result<Option<(u32, u32)>> {
    let (start, end) = (start.trim(), end.trim());
    if start.is_empty() && end.is_empty() {
        return Ok(None);
    }
    match (parse_session_hhmm(start), parse_session_hhmm(end)) {
        (Some(from), Some(to)) if from < to => Ok(Some((from, to))),
        _ => bail!("break '{start}' to '{end}' is not two HH:MM times in order"),
    }
}

impl TradingCalendar {
    /// What kind of day `date` is. A date in the Muhurat list is a Muhurat day
    /// (or a drill day), even if it were also an open weekday. O(1).
    #[must_use]
    pub fn day_kind(&self, date: NaiveDate) -> DayKind {
        match self.special_days().get(date).map(|d| d.kind) {
            Some(SpecialDayKind::FullDay) => DayKind::FullDay,
            Some(SpecialDayKind::Drill) => DayKind::Drill,
            Some(SpecialDayKind::CutShort) => DayKind::CutShort,
            None if self.is_muhurat_trading_day(date) => DayKind::Muhurat,
            None if self.is_trading_day(date) => DayKind::Regular,
            None if self.is_mock_trading_day(date) => DayKind::Mock,
            None => DayKind::Closed,
        }
    }

    /// The trading windows of a Muhurat or drill day with published times;
    /// `None` on any other day. O(1).
    #[must_use]
    pub fn special_windows(&self, date: NaiveDate) -> Option<SessionWindows> {
        let session = self.muhurat_session_secs(date)?;
        let pause = self.special_days().get(date).and_then(|d| d.pause);
        Some(SessionWindows::new(session, pause))
    }

    /// The session `[start, end)` that replaces the ordinary trading hours on
    /// `date` (owner, 2026-12-25, scope lock row 15): on a closed day, any
    /// remaining published special session (a `FullDay` weekend session is
    /// already promoted to a trading day and removed from `muhurat_sessions`,
    /// so every remaining entry is a non-`FullDay` special session — even when
    /// it starts at, ends at, or straddles 15:30 IST); on a trading day, one
    /// that ends between 09:15 and 15:30, because the exchange shortened the
    /// day. `None` on an ordinary trading day, one with an extra session before
    /// 09:15 or in the evening included (it keeps its ordinary hours), on a
    /// full market day, and when the times are not published. O(1).
    #[must_use]
    pub fn own_session_secs(&self, date: NaiveDate) -> Option<(u32, u32)> {
        let (start, end) = self.muhurat_session_secs(date)?;
        let close = FULL_DAY_END_AT_EARLIEST_SECS;
        let own = if self.is_trading_day(date) {
            end > FULL_DAY_START_AT_LATEST_SECS && end < close
        } else {
            true
        };
        own.then_some((start, end))
    }

    /// The window `secs` belongs to on a Muhurat or drill day
    /// ([`SessionWindows::in_force`]). With no break this is
    /// [`Self::muhurat_session_secs`]. O(1).
    #[must_use]
    pub fn special_window_in_force(&self, date: NaiveDate, secs: u32) -> Option<(u32, u32)> {
        self.special_windows(date).map(|w| w.in_force(secs))
    }

    /// Whether the IST clock of `unix_secs` is in the break between the two
    /// parts of a drill day. An instant with no calendar date is not. O(1).
    #[must_use]
    pub fn in_session_break_at(&self, unix_secs: i64) -> bool {
        let Some(ist) = unix_secs
            .checked_add(crate::constants::IST_UTC_OFFSET_SECONDS_I64)
            .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        else {
            return false;
        };
        let secs = chrono::Timelike::num_seconds_from_midnight(&ist);
        self.special_windows(ist.date_naive())
            .is_some_and(|w| w.in_break(secs))
    }

    /// The session the start watchdog's dated rule runs the box for on
    /// `date`: a Muhurat or drill session, or a full market day on a weekend.
    /// O(1).
    #[must_use]
    pub fn dated_box_session_secs(&self, date: NaiveDate) -> Option<(u32, u32)> {
        self.muhurat_session_secs(date)
            .or_else(|| self.special_days().get(date).and_then(|d| d.full_session))
    }

    /// Whether the 15:45 IST after-close checks of our own candles and paper
    /// orders apply to `date`: a trading day, or a special session that is
    /// over by then. An evening session, or one with no published times, is
    /// not. O(1).
    #[must_use]
    pub fn after_close_checks_apply(&self, date: NaiveDate) -> bool {
        self.is_trading_day(date)
            || self
                .muhurat_session_secs(date)
                .is_some_and(|(_, end)| end <= TICK_PERSIST_END_SECS_OF_DAY_IST)
    }

    /// The day that counts as "yesterday" for `date`: the newest earlier
    /// ordinary trading day or full market day. Muhurat, drill, mock and cut
    /// short days are skipped. `None` when it is not known: no such day in 14
    /// days, or the search reaches a year whose holiday list is not loaded.
    /// O(14), cold.
    #[must_use]
    pub fn previous_regular_day(&self, date: NaiveDate) -> Option<NaiveDate> {
        let mut day = date;
        for _ in 0..PREVIOUS_REGULAR_DAY_LOOKBACK_DAYS {
            day = day.pred_opt()?;
            if !self.covers_year(day) {
                return None;
            }
            if self.day_kind(day).is_regular_reference() {
                return Some(day);
            }
        }
        None
    }

    /// The first day after `from`, at most `days` ahead, with a special or
    /// mock session. O(days), cold.
    #[must_use]
    pub fn next_special_day(&self, from: NaiveDate, days: u32) -> Option<(NaiveDate, DayKind)> {
        let mut day = from;
        for _ in 0..days {
            day = day.succ_opt()?;
            let kind = self.day_kind(day);
            if kind.is_special_session() || kind == DayKind::Mock {
                return Some((day, kind));
            }
        }
        None
    }

    /// `date` as the order rule sees it. `None` when its kind is not known: a
    /// weekday of a year whose holiday list is not loaded may be a holiday.
    /// O(1).
    #[must_use]
    pub fn order_day(&self, date: NaiveDate) -> Option<OrderDay> {
        let kind = self.day_kind(date);
        if kind == DayKind::Regular && !self.covers_year(date) {
            return None;
        }
        Some(OrderDay {
            kind,
            windows: self.special_windows(date),
        })
    }
}

/// Whether a new paper entry is allowed, for one strategy on one day. Built
/// once a day, read once per entry (one match, at most four compares, no
/// allocation). Exits never ask it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryGate(GateState);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateState {
    /// Every entry passes: the rule is off, or the day is an ordinary one.
    Open,
    Refuse(&'static str),
    Windows(SessionWindows),
}

impl EntryGate {
    /// The gate with the rule switched off.
    pub const OFF: Self = Self(GateState::Open);

    /// The gate for `strategy` on `day` (`None`: the day's kind is not known).
    /// An unknown day, unknown times and a strategy with no rule all refuse.
    #[must_use]
    pub fn for_day(config: &SpecialSessionsConfig, strategy: &str, day: Option<OrderDay>) -> Self {
        if !config.order_rules_enabled {
            return Self::OFF;
        }
        let Some(day) = day else {
            return Self(GateState::Refuse(REASON_CALENDAR_UNKNOWN));
        };
        let own = config
            .strategy_rules
            .iter()
            .find(|r| r.strategy == strategy);
        let rule = match day.kind {
            DayKind::Regular | DayKind::FullDay | DayKind::CutShort => return Self::OFF,
            DayKind::Closed => return Self(GateState::Refuse(REASON_NO_SESSION)),
            DayKind::Mock => return Self(GateState::Refuse(REASON_MOCK_SESSION)),
            DayKind::Muhurat => own.map_or(DayRule::NoEntry, |r| r.muhurat),
            DayKind::Drill => own.map_or(DayRule::NoEntry, |r| r.drill),
        };
        Self(match (rule, day.windows) {
            (DayRule::NoEntry, _) => GateState::Refuse(REASON_NO_ENTRY_RULE),
            (DayRule::Trade, None) => GateState::Refuse(REASON_TIMES_UNKNOWN),
            (DayRule::Trade, Some(windows)) => GateState::Windows(windows),
        })
    }

    /// Why an entry decided on a candle that opened at `candle_open` and
    /// whose fill may last until `fill_end` is refused; `None` when it is
    /// allowed. Both are IST wall seconds since 1970. On a special day the
    /// whole span must lie inside one trading window, so no entry is decided
    /// on a candle that straddles the break and none is left filling in it.
    #[must_use]
    pub fn refusal(&self, candle_open: i64, fill_end: i64) -> Option<&'static str> {
        match self.0 {
            GateState::Open => None,
            GateState::Refuse(reason) => Some(reason),
            GateState::Windows(windows) => {
                let from = candle_open.rem_euclid(i64::from(SECONDS_PER_DAY));
                let to = from.saturating_add(fill_end.saturating_sub(candle_open));
                (!windows.holds(from, to)).then_some(REASON_OUTSIDE_WINDOW)
            }
        }
    }
}

#[cfg(test)]
#[path = "special_days_tests.rs"]
mod tests;

#[cfg(test)]
mod contains_with_tail_tests {
    use super::SessionWindows;

    const fn hhmm(h: u32, m: u32) -> u32 {
        h * 3_600 + m * 60
    }

    #[test]
    fn test_session_windows_contains_with_tail_covers_drill_part_one_tail() {
        // Two-part Drill day: 09:15-12:30 with break 10:00-11:30.
        let drill = SessionWindows::new(
            (hhmm(9, 15), hhmm(12, 30)),
            Some((hhmm(10, 0), hhmm(11, 30))),
        );
        let tail = 300; // 5-minute reconcile tail
        assert!(!drill.contains_with_tail(hhmm(9, 14), tail));
        assert!(drill.contains_with_tail(hhmm(9, 15), tail));
        assert!(drill.contains_with_tail(hhmm(10, 0), tail));
        assert!(drill.contains_with_tail(hhmm(10, 2), tail));
        assert!(!drill.contains_with_tail(hhmm(10, 5), tail));
        assert!(!drill.contains_with_tail(hhmm(10, 30), tail));
        assert!(!drill.contains_with_tail(hhmm(11, 29), tail));
        assert!(drill.contains_with_tail(hhmm(11, 30), tail));
        assert!(drill.contains_with_tail(hhmm(12, 32), tail));
        assert!(!drill.contains_with_tail(hhmm(12, 35), tail));

        // Single-window Muhurat session: 18:15-19:15.
        let muhurat = SessionWindows::new((hhmm(18, 15), hhmm(19, 15)), None);
        assert!(!muhurat.contains_with_tail(hhmm(18, 14), tail));
        assert!(muhurat.contains_with_tail(hhmm(18, 15), tail));
        assert!(muhurat.contains_with_tail(hhmm(19, 17), tail));
        assert!(!muhurat.contains_with_tail(hhmm(19, 20), tail));
    }

    #[test]
    fn test_wave49_special_days_rejects_outside_capture_weekday_full_day_and_empty_lookback() {
        use super::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};
        use crate::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
        use crate::trading_calendar::TradingCalendar;
        use chrono::NaiveDate;

        let base_cfg = || TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "15:30:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        };

        // 1. Session outside capture windows (16:00-17:00 IST falls in the gap between
        //    regular 09:00-15:45 and evening Muhurat 18:00-19:30).
        let mut outside_cfg = base_cfg();
        outside_cfg.muhurat_trading_dates.push(MuhuratTradingEntry {
            date: "2026-05-16".to_owned(),
            name: "Outside Capture".to_owned(),
            session_start_ist: "16:00".to_owned(),
            session_end_ist: "17:00".to_owned(),
        });
        let outside_special = SpecialSessionsConfig {
            order_rules_enabled: false,
            days: vec![SpecialDayEntry {
                date: "2026-05-16".to_owned(),
                kind: SpecialDayKind::Drill,
                circular: "NSE/W49/OUTSIDE".to_owned(),
                break_start_ist: String::new(),
                break_end_ist: String::new(),
            }],
            strategy_rules: vec![],
        };
        let err_outside = TradingCalendar::from_config(&outside_cfg)
            .expect("cal")
            .with_special_days(&outside_special)
            .expect_err("session outside capture windows must fail");
        let outside_chain = format!("{err_outside:#}");
        assert!(
            outside_chain.contains("outside the hours prices are saved"),
            "unexpected error: {outside_chain}"
        );

        // 2. SpecialDayKind::FullDay on a weekday (even when listed as an NSE holiday
        //    with full 09:15-15:30 Muhurat times) is refused.
        let mut weekday_cfg = base_cfg();
        weekday_cfg.nse_holidays.push(NseHolidayEntry {
            date: "2026-01-26".to_owned(),
            name: "Republic Day".to_owned(),
        });
        weekday_cfg.muhurat_trading_dates.push(MuhuratTradingEntry {
            date: "2026-01-26".to_owned(),
            name: "Weekday Full Day Attempt".to_owned(),
            session_start_ist: "09:15".to_owned(),
            session_end_ist: "15:30".to_owned(),
        });
        let weekday_special = SpecialSessionsConfig {
            order_rules_enabled: false,
            days: vec![SpecialDayEntry {
                date: "2026-01-26".to_owned(),
                kind: SpecialDayKind::FullDay,
                circular: "NSE/W49/WEEKDAY".to_owned(),
                break_start_ist: String::new(),
                break_end_ist: String::new(),
            }],
            strategy_rules: vec![],
        };
        let err_weekday = TradingCalendar::from_config(&weekday_cfg)
            .expect("cal")
            .with_special_days(&weekday_special)
            .expect_err("FullDay on weekday must fail");
        let weekday_chain = format!("{err_weekday:#}");
        assert!(
            weekday_chain.contains("full market day on a weekday"),
            "unexpected error: {weekday_chain}"
        );

        // 3. previous_regular_day returns None when the full 14-day lookback within a
        //    covered year contains zero regular trading days.
        let mut closed_run_cfg = base_cfg();
        for day in [
            "2026-06-08",
            "2026-06-09",
            "2026-06-10",
            "2026-06-11",
            "2026-06-12",
            "2026-06-15",
            "2026-06-16",
            "2026-06-17",
            "2026-06-18",
            "2026-06-19",
        ] {
            closed_run_cfg.nse_holidays.push(NseHolidayEntry {
                date: day.to_owned(),
                name: format!("Holiday {day}"),
            });
        }
        let closed_cal = TradingCalendar::from_config(&closed_run_cfg).expect("closed cal");
        let probe = NaiveDate::from_ymd_opt(2026, 6, 20).expect("date");
        assert_eq!(closed_cal.previous_regular_day(probe), None);
    }
}
