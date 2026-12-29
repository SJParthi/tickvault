//! NSE Trading Calendar — holiday awareness and trading day classification.
//!
//! Built at startup from config. Provides O(1) `is_trading_day()` checks
//! via `HashSet<NaiveDate>`. No allocation on the hot path — the set is
//! constructed once during boot and queried read-only thereafter.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use chrono::{Datelike, FixedOffset, NaiveDate, Utc, Weekday};

use crate::config::TradingConfig;
use crate::constants::IST_UTC_OFFSET_SECONDS;
use crate::special_days::SpecialDays;

/// A holiday entry with parsed date and display name.
#[derive(Debug, Clone)]
pub struct HolidayInfo {
    /// The holiday date.
    pub date: NaiveDate,
    /// Human-readable name (e.g., "Republic Day").
    pub name: String,
    /// Whether this is a Muhurat Trading session (not a regular holiday).
    pub is_muhurat: bool,
    /// Whether this is an NSE mock trading session (Saturday, ~monthly).
    pub is_mock: bool,
}

/// Pre-built trading calendar with O(1) holiday lookups.
///
/// Constructed once at startup from `TradingConfig` holiday lists.
/// Immutable after creation — safe to share across threads via `Arc`.
#[derive(Debug, Clone)]
pub struct TradingCalendar {
    /// All NSE holidays loaded from config.
    holidays: HashSet<NaiveDate>,
    /// Years represented by the configured annual NSE holiday lists.
    holiday_years: HashSet<i32>,
    /// Earliest covered calendar year among configured `nse_holidays`.
    coverage_start_year: Option<i32>,
    /// Cached December 31 of the newest covered year among configured `nse_holidays`.
    coverage_end_date: Option<NaiveDate>,
    /// Holiday name lookup for display/persistence.
    holiday_names: HashMap<NaiveDate, String>,
    /// Muhurat Trading dates (special evening sessions on otherwise closed days).
    muhurat_dates: HashSet<NaiveDate>,
    /// Muhurat name lookup for display/persistence.
    muhurat_names: HashMap<NaiveDate, String>,
    /// Muhurat session times as IST seconds of day `(start, end)`, end
    /// exclusive, for each date whose times are published. A listed date
    /// with empty times is absent here (NSE has not announced them yet).
    muhurat_sessions: HashMap<NaiveDate, (u32, u32)>,
    /// NSE mock trading session dates (Saturdays, ~monthly).
    /// NOT real trading days — for system testing awareness only.
    mock_trading_dates: HashSet<NaiveDate>,
    /// Mock trading session name lookup for display/logging.
    mock_trading_names: HashMap<NaiveDate, String>,
    /// Full market days on a weekend, drill sessions with a break, and days
    /// cut short (`[special_sessions]`). Empty from [`Self::from_config`];
    /// filled by [`Self::from_app_config`]. See [`crate::special_days`].
    special_days: SpecialDays,
}

impl TradingCalendar {
    /// Builds a `TradingCalendar` from validated config entries.
    ///
    /// # Errors
    /// Returns error if any date string fails to parse as `YYYY-MM-DD`.
    pub fn from_config(trading: &TradingConfig) -> Result<Self> {
        let mut holidays = HashSet::new();
        let mut holiday_names = HashMap::new();

        for entry in &trading.nse_holidays {
            let date = NaiveDate::parse_from_str(&entry.date, "%Y-%m-%d")
                .map_err(|e| anyhow::anyhow!("invalid NSE holiday date '{}': {}", entry.date, e))?;

            // Sanity: holidays should be weekdays (Sat/Sun are already non-trading).
            if matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
                bail!(
                    "NSE holiday '{}' ({}) falls on a weekend — only list weekday holidays",
                    entry.date,
                    date.weekday()
                );
            }

            holidays.insert(date);
            holiday_names.insert(date, entry.name.clone());
        }

        let mut muhurat_dates = HashSet::new();
        let mut muhurat_names = HashMap::new();
        let mut muhurat_sessions = HashMap::new();
        for entry in &trading.muhurat_trading_dates {
            let date = NaiveDate::parse_from_str(&entry.date, "%Y-%m-%d").map_err(|e| {
                anyhow::anyhow!("invalid Muhurat trading date '{}': {}", entry.date, e)
            })?;
            if let Some(window) = parse_muhurat_session_times(
                &entry.date,
                &entry.session_start_ist,
                &entry.session_end_ist,
            )? {
                muhurat_sessions.insert(date, window);
            }
            // A second row for one date used to replace the first silently.
            if !muhurat_dates.insert(date) {
                bail!(
                    "Muhurat trading date '{}' is listed twice — keep one row per date",
                    entry.date
                );
            }
            muhurat_names.insert(date, entry.name.clone());
        }

        let mut mock_trading_dates = HashSet::new();
        let mut mock_trading_names = HashMap::new();
        for entry in &trading.nse_mock_trading_dates {
            let date = NaiveDate::parse_from_str(&entry.date, "%Y-%m-%d").map_err(|e| {
                anyhow::anyhow!("invalid NSE mock trading date '{}': {}", entry.date, e)
            })?;

            // Sanity: mock trading sessions are always on Saturdays.
            if date.weekday() != Weekday::Sat {
                bail!(
                    "NSE mock trading date '{}' ({}) is not a Saturday — mock sessions are Saturday-only",
                    entry.date,
                    date.weekday()
                );
            }

            mock_trading_dates.insert(date);
            mock_trading_names.insert(date, entry.name.clone());
        }

        // NSE publishes ~14-15 annual holidays per calendar year (matching
        // `nse_holiday_calendar_guard::MIN_CURRENT_YEAR_HOLIDAYS = 10`). When
        // at least one configured year carries a full annual circular (>= 10
        // entries), require a year to reach that floor before counting it as
        // covered — so a single stray/preview holiday in a future year cannot
        // falsely extend `coverage_end_date` past a fully-populated year and
        // silence the staleness watchdog. Small synthetic test calendars where
        // no year has >= 10 entries keep every listed year.
        const MIN_FULL_YEAR_HOLIDAYS: usize = 10;
        let mut year_counts: HashMap<i32, usize> = HashMap::new();
        for d in &holidays {
            *year_counts.entry(d.year()).or_insert(0) += 1;
        }
        let has_full_year = year_counts
            .values()
            .any(|&count| count >= MIN_FULL_YEAR_HOLIDAYS);
        let holiday_years: HashSet<i32> = year_counts
            .into_iter()
            .filter_map(|(year, count)| {
                (!has_full_year || count >= MIN_FULL_YEAR_HOLIDAYS).then_some(year)
            })
            .collect();
        let coverage_start_year = holiday_years.iter().copied().min();
        let coverage_end_date = holiday_years
            .iter()
            .copied()
            .max()
            .and_then(|year| NaiveDate::from_ymd_opt(year, 12, 31));

        Ok(Self {
            holiday_years,
            coverage_start_year,
            coverage_end_date,
            holidays,
            holiday_names,
            muhurat_dates,
            muhurat_names,
            muhurat_sessions,
            mock_trading_dates,
            mock_trading_names,
            special_days: SpecialDays::default(),
        })
    }

    /// [`Self::from_config`] plus the `[special_sessions]` days. The app, its
    /// start gates and the offline replay build their calendar here, so a full
    /// market day on a weekend is a trading day in all of them.
    ///
    /// # Errors
    /// [`Self::from_config`] refused, or a `[special_sessions]` row is
    /// incomplete, repeated or contradicts the other date lists.
    pub fn from_app_config(config: &crate::config::ApplicationConfig) -> Result<Self> {
        Self::from_config(&config.trading)?.with_special_days(&config.special_sessions)
    }

    /// Adds the `[special_sessions]` days. A full market day leaves the
    /// Muhurat list (its row stays in the config, where it drives the box
    /// start, the deploy freeze and the alarm arming) and is an ordinary
    /// trading day from here on.
    ///
    /// # Errors
    /// A row is incomplete, repeated or contradicts the other date lists.
    pub fn with_special_days(
        mut self,
        config: &crate::special_days::SpecialSessionsConfig,
    ) -> Result<Self> {
        let special = SpecialDays::build(&self, config)?;
        for date in special.full_market_days() {
            self.muhurat_dates.remove(&date);
            self.muhurat_names.remove(&date);
            self.muhurat_sessions.remove(&date);
        }
        self.special_days = special;
        Ok(self)
    }

    /// The `[special_sessions]` days of this calendar.
    pub(crate) fn special_days(&self) -> &SpecialDays {
        &self.special_days
    }

    /// Returns `true` if the given date is a regular NSE trading day.
    ///
    /// A date is a trading day if:
    /// 1. It is NOT Saturday or Sunday (unless `[special_sessions]` lists it
    ///    as a full market day, for example a Budget Sunday)
    /// 2. It is NOT in the NSE holiday list
    ///
    /// Note: Muhurat Trading sessions on holidays are special — they have
    /// limited hours and are handled separately. This function returns `false`
    /// for Muhurat dates that are also holidays (e.g., Diwali).
    pub fn is_trading_day(&self, date: NaiveDate) -> bool {
        if matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
            return self.special_days.is_full_market_day(date);
        }
        !self.holidays.contains(&date)
    }

    /// Whether this year's NSE holiday list is configured. The absence of a
    /// particular holiday only implies an open weekday within a covered year.
    pub(crate) fn covers_year(&self, date: NaiveDate) -> bool {
        self.holiday_years.contains(&date.year())
    }

    /// Returns `true` if today (IST) is a regular NSE trading day.
    pub fn is_trading_day_today(&self) -> bool {
        self.is_trading_day(today_ist())
    }

    /// Returns `true` if the given date has a Muhurat Trading session.
    pub fn is_muhurat_trading_day(&self, date: NaiveDate) -> bool {
        self.muhurat_dates.contains(&date)
    }

    /// Returns `true` if today (IST) has a Muhurat Trading session.
    pub fn is_muhurat_trading_today(&self) -> bool {
        self.is_muhurat_trading_day(today_ist())
    }

    /// The Muhurat session on `date` as IST seconds of day `(start, end)`,
    /// end exclusive. `None` when `date` is not a Muhurat date or its times
    /// are not published yet. O(1).
    pub fn muhurat_session_secs(&self, date: NaiveDate) -> Option<(u32, u32)> {
        self.muhurat_sessions.get(&date).copied()
    }

    /// Returns `true` if NSE holds ANY session on `date`: a regular trading
    /// day, or a calendar-listed Muhurat session (which can fall on a weekend
    /// or a weekday holiday). An ordinary weekend or holiday is `false`, and
    /// so is a mock session (no settlement). O(1).
    pub fn is_session_day(&self, date: NaiveDate) -> bool {
        self.is_trading_day(date) || self.is_muhurat_trading_day(date)
    }

    /// Returns `true` if the given date is an NSE holiday.
    pub fn is_holiday(&self, date: NaiveDate) -> bool {
        self.holidays.contains(&date)
    }

    /// Returns `true` if the given date is an NSE mock trading session.
    ///
    /// Mock trading sessions are Saturdays (~monthly) for system testing.
    /// NOT real trading days — no settlement, no pay-in/pay-out.
    pub fn is_mock_trading_day(&self, date: NaiveDate) -> bool {
        self.mock_trading_dates.contains(&date)
    }

    /// Returns `true` if today (IST) is an NSE mock trading session.
    pub fn is_mock_trading_today(&self) -> bool {
        self.is_mock_trading_day(today_ist())
    }

    /// Returns the name of the mock trading session for display/logging, if any.
    pub fn mock_trading_name(&self, date: NaiveDate) -> Option<&str> {
        self.mock_trading_names.get(&date).map(|s| s.as_str())
    }

    /// Counts regular trading days in the half-open interval `(from, to]`.
    ///
    /// No production caller: the subscription planner that used it for the
    /// stock expiry rollover was deleted on 2026-07-14. The live rollover is in
    /// `dhan_contract_universe` and does not call this, so a change here does
    /// not move any subscription.
    ///
    /// The interval is **half-open**: `from` itself is NOT counted, but
    /// `to` IS if it is a trading day. So for a Thursday `to`:
    /// - Monday (from)   -> Tue + Wed + Thu = 3 trading days
    /// - Tuesday (from)  -> Wed + Thu       = 2 trading days
    /// - Wednesday (from)-> Thu             = 1 trading day
    /// - Thursday (from) -> (empty)         = 0 trading days
    /// - Friday (from)   -> 0 (`to` is in the past)
    ///
    /// Looks at no more than 30 calendar days, so a longer interval is
    /// under-counted. Returns 0 if `to <= from`.
    ///
    /// # Panics
    ///
    /// Never panics. Date-arithmetic failures (which require year-9999
    /// class overflow) saturate at 0.
    pub fn count_trading_days(&self, from: NaiveDate, to: NaiveDate) -> u32 {
        if to <= from {
            return 0;
        }
        const MAX_ITERATIONS: u32 = 30;
        let mut count: u32 = 0;
        let mut candidate = from;
        for _ in 0..MAX_ITERATIONS {
            let Some(next) = candidate.succ_opt() else {
                break;
            };
            candidate = next;
            if candidate > to {
                break;
            }
            if self.is_trading_day(candidate) {
                count = count.saturating_add(1);
            }
        }
        count
    }

    /// Returns the next regular trading day on or after the given date.
    ///
    /// No production caller; scheduling uses
    /// [`Self::secs_until_next_market_open`].
    ///
    /// Bounded to 14 iterations (covers worst case: long weekend + consecutive
    /// holidays). If all 14 days are closed it returns the day after them,
    /// UNCHECKED; the caller must confirm it with [`Self::is_trading_day`]. A
    /// date overflow returns `from`.
    pub fn next_trading_day(&self, from: NaiveDate) -> NaiveDate {
        const MAX_LOOKAHEAD_DAYS: u32 = 14;
        let mut candidate = from;
        for _ in 0..MAX_LOOKAHEAD_DAYS {
            if self.is_trading_day(candidate) {
                return candidate;
            }
            candidate = match candidate.succ_opt() {
                Some(next) => next,
                None => return from, // date overflow — return original
            };
        }
        // Exhausted lookahead — should never happen with valid calendar.
        // Return the last candidate rather than looping forever.
        candidate
    }

    /// Total number of holidays loaded.
    pub fn holiday_count(&self) -> usize {
        self.holidays.len()
    }

    /// Total number of Muhurat trading dates loaded.
    pub fn muhurat_count(&self) -> usize {
        self.muhurat_dates.len()
    }

    /// Total number of NSE mock trading session dates loaded.
    pub fn mock_trading_count(&self) -> usize {
        self.mock_trading_dates.len()
    }

    /// Last calendar date this holiday calendar vouches for: December 31 of
    /// the NEWEST covered year among the configured `nse_holidays` entries.
    ///
    /// NSE publishes its trading-holiday circular per CALENDAR YEAR (~14–15
    /// holidays), so once at least one configured year has a full annual list
    /// (`>= 10` holidays, matching `MIN_FULL_YEAR_HOLIDAYS`), a year only
    /// counts as covered once it reaches that `>= 10`-holiday floor — a stray
    /// or preview holiday in a newer year cannot falsely extend
    /// `coverage_end_date` past a fully-populated year and silence the
    /// staleness watchdog (small synthetic calendars with `< 10` holidays in
    /// every year keep every listed year). After `Y-12-31`, `is_holiday()` (a
    /// bare set lookup with no year bound) would silently treat every
    /// un-listed weekday holiday as a trading day. Muhurat + mock dates are
    /// deliberately EXCLUDED: only `nse_holidays` drives the safety-critical
    /// `is_trading_day()` gate.
    ///
    /// Returns `None` when the holiday list is empty (pathological — the
    /// config guards in `crates/common/tests/` prevent it in prod; callers
    /// treat `None` as maximally stale).
    #[must_use]
    pub fn coverage_end_date(&self) -> Option<NaiveDate> {
        self.coverage_end_date
    }

    /// First calendar date this holiday calendar vouches for: January 1 of
    /// the EARLIEST year among the configured `nse_holidays` entries. O(1).
    #[must_use]
    pub(crate) fn coverage_start_date(&self) -> Option<NaiveDate> {
        self.coverage_start_year
            .and_then(|year| NaiveDate::from_ymd_opt(year, 1, 1))
    }

    /// Whether every calendar year in `start.year()..=end.year()` (inclusive)
    /// has a configured annual NSE holiday list and `start <= end` within the
    /// covered date bounds. O(years), avoiding scans over uncovered history.
    #[must_use]
    pub(crate) fn covers_year_range(&self, start: NaiveDate, end: NaiveDate) -> bool {
        let (Some(min_year), Some(max_end)) = (self.coverage_start_year, self.coverage_end_date)
        else {
            return false;
        };
        let (start_year, end_year) = (start.year(), end.year());
        if start > end || start_year < min_year || end > max_end {
            return false;
        }
        (start_year..=end_year).all(|y| self.holiday_years.contains(&y))
    }

    /// Signed days of holiday-calendar coverage remaining from `today`
    /// (IST wall-clock date by convention — pass `today_ist()` in prod).
    ///
    /// `Some(0)` means `today` is the final covered date; negative means
    /// the calendar already ran off its cliff (e.g. a 2026-only calendar
    /// queried on 2027-01-02 returns `Some(-2)`). `None` = empty calendar.
    ///
    /// Pure date math on `NaiveDate` — timezone-free, so the year-boundary
    /// arithmetic cannot drift as long as the caller supplies an IST date.
    #[must_use]
    pub fn coverage_days_remaining(&self, today: NaiveDate) -> Option<i64> {
        self.coverage_end_date()
            .map(|end| end.signed_duration_since(today).num_days())
    }

    /// Computes seconds from `now_utc_secs` until the next NSE market open
    /// (09:00 IST on the next trading day, skipping weekends + holidays).
    ///
    /// Used by `WS-GAP-04` post-close sleep path — the WebSocket dormant
    /// task awakens at the returned offset and reconnects.
    ///
    /// Pure function — `from_unix_secs` is a `i64`, callers pass in
    /// `chrono::Utc::now().timestamp()` (or any deterministic value for
    /// tests). Returns 0 if `from_unix_secs` is already past 09:00 IST on
    /// a trading day (caller should immediately attempt reconnect).
    ///
    /// # Errors
    /// Returns `None` if the lookahead exhausts without finding a trading
    /// day within 14 calendar days — should never happen with a valid
    /// NSE calendar.
    #[must_use]
    pub fn secs_until_next_market_open(&self, from_unix_secs: i64) -> Option<u64> {
        const MARKET_OPEN_SEC_OF_DAY_IST: i64 = 9 * 3600;
        const MARKET_CLOSE_SEC_OF_DAY_IST: i64 = 16 * 3600;
        const SECONDS_PER_DAY: i64 = 86_400;

        fn earlier_open(a: Option<i64>, b: Option<i64>) -> Option<i64> {
            match (a, b) {
                (Some(x), Some(y)) => Some(x.min(y)),
                (Some(x), None) | (None, Some(x)) => Some(x),
                (None, None) => None,
            }
        }

        let ist_secs = from_unix_secs.checked_add(i64::from(IST_UTC_OFFSET_SECONDS))?;
        let ist_day_index = ist_secs.div_euclid(SECONDS_PER_DAY);
        let ist_secs_of_day = ist_secs.rem_euclid(SECONDS_PER_DAY);

        // Convert IST day index back to NaiveDate (epoch 1970-01-01).
        let today_ist = NaiveDate::from_num_days_from_ce_opt(
            ist_day_index
                .checked_add(719_163)? // days from CE epoch to UNIX epoch = 719_162; +1 for inclusive
                .try_into()
                .ok()?,
        )?;

        // Wave-12 + Wave-33 + Wave-45: evaluate regular [09:00, 16:00) and configured
        // Muhurat [m_start, m_end) symmetrically on today_ist so a regular
        // weekday with a pre-09:00 or post-close Muhurat wakes at whichever
        // session opens earliest (or returns 0 if already inside either). A
        // trading day with `own_session_secs` (e.g. shortened weekday ending
        // before 15:30) replaces ordinary hours instead of keeping 09:00-16:00.
        let is_regular_today =
            self.is_trading_day(today_ist) && self.own_session_secs(today_ist).is_none();
        // On a drill day with a break this is the part still to come, so a
        // wait that starts in the break ends when trading resumes.
        let muhurat_today = u32::try_from(ist_secs_of_day)
            .ok()
            .and_then(|secs| self.special_window_in_force(today_ist, secs));
        let in_regular_today = is_regular_today
            && (MARKET_OPEN_SEC_OF_DAY_IST..MARKET_CLOSE_SEC_OF_DAY_IST).contains(&ist_secs_of_day);
        let in_muhurat_today = muhurat_today
            .is_some_and(|(s, e)| (i64::from(s)..i64::from(e)).contains(&ist_secs_of_day));
        if in_regular_today || in_muhurat_today {
            return Some(0);
        }

        let next_regular_today = (is_regular_today && ist_secs_of_day < MARKET_OPEN_SEC_OF_DAY_IST)
            .then_some(MARKET_OPEN_SEC_OF_DAY_IST);
        let next_muhurat_today = muhurat_today
            .map(|(s, _)| i64::from(s))
            .filter(|&m_start| ist_secs_of_day < m_start);
        if let Some(next_open_today) = earlier_open(next_regular_today, next_muhurat_today) {
            return u64::try_from(next_open_today - ist_secs_of_day).ok();
        }

        // Otherwise, find the earliest regular trading day OR configured Muhurat
        // session strictly after today (bounded to 14 calendar days). If a future
        // weekday also has a pre-09:00 Muhurat session, wake for the earlier open.
        const MAX_LOOKAHEAD_DAYS: u32 = 14;
        let mut candidate = today_ist.succ_opt()?;
        let mut chosen: Option<(NaiveDate, i64)> = None;
        for _ in 0..MAX_LOOKAHEAD_DAYS {
            let regular_open = (self.is_trading_day(candidate)
                && self.own_session_secs(candidate).is_none())
            .then_some(MARKET_OPEN_SEC_OF_DAY_IST);
            let muhurat_open = self
                .muhurat_session_secs(candidate)
                .map(|(m_start, _)| i64::from(m_start));
            if let Some(open_sec) = earlier_open(regular_open, muhurat_open) {
                chosen = Some((candidate, open_sec));
                break;
            }
            candidate = candidate.succ_opt()?;
        }
        let (next_day, open_sec_of_day) = chosen?;

        // Compute UNIX seconds at 00:00 IST on next_day, then add open_sec_of_day.
        let days_from_epoch = i64::from(next_day.num_days_from_ce()).checked_sub(719_163)?;
        let next_open_ist_unix = days_from_epoch
            .checked_mul(SECONDS_PER_DAY)?
            .checked_add(open_sec_of_day)?;
        // Subtract IST offset to get UNIX UTC seconds.
        let next_open_utc = next_open_ist_unix.checked_sub(i64::from(IST_UTC_OFFSET_SECONDS))?;
        let secs = next_open_utc.checked_sub(from_unix_secs)?;
        u64::try_from(secs).ok()
    }

    /// Computes seconds from `from_unix_secs` until the next NSE or MCX Choice B
    /// session open (`09:00 IST` on regular trading days, `own_session_secs` on
    /// shortened/special days, or configured Muhurat open), returning `Some(0)`
    /// when already inside an active session.
    ///
    /// Regular weekday trading days remain open through the US-DST-aware MCX
    /// close (`23:30 IST` summer / `23:55 IST` winter), whereas weekend
    /// `FullDay` sessions (e.g. Union Budget Saturday/Sunday, when US
    /// COMEX/NYMEX is closed) close at `TICK_PERSIST_END_SECS_OF_DAY_IST`
    /// (`15:45 IST`). Returns `None` on out-of-range timestamps or if no
    /// session opens within 14 calendar days. Pure, O(1) bounded lookahead,
    /// zero allocation.
    #[must_use]
    pub fn secs_until_next_mcx_aware_open(&self, from_unix_secs: i64) -> Option<u64> {
        const MAX_LOOKAHEAD_DAYS: u32 = 14;
        let regular_open = crate::constants::TICK_PERSIST_START_SECS_OF_DAY_IST;
        let seconds_per_day = i64::from(crate::constants::SECONDS_PER_DAY);

        fn earlier_open(a: Option<u32>, b: Option<u32>) -> Option<u32> {
            match (a, b) {
                (Some(x), Some(y)) => Some(x.min(y)),
                (Some(x), None) | (None, Some(x)) => Some(x),
                (None, None) => None,
            }
        }

        fn wait_for_window(secs_today: u32, start: u32, end: u32) -> Option<u32> {
            if secs_today >= end {
                None
            } else {
                Some(start.saturating_sub(secs_today))
            }
        }

        let ist_secs = from_unix_secs.checked_add(i64::from(IST_UTC_OFFSET_SECONDS))?;
        let ist_day_index = ist_secs.div_euclid(seconds_per_day);
        let secs_today = u32::try_from(ist_secs.rem_euclid(seconds_per_day)).ok()?;

        let today_ist = NaiveDate::from_num_days_from_ce_opt(
            ist_day_index.checked_add(719_163)?.try_into().ok()?,
        )?;

        let is_regular_today =
            self.is_trading_day(today_ist) && self.own_session_secs(today_ist).is_none();
        let regular_close =
            if crate::market_hours::has_mcx_evening_session_on(today_ist, true, false, false) {
                crate::session_window::mcx_close_secs_of_day_ist(today_ist)
            } else {
                crate::constants::TICK_PERSIST_END_SECS_OF_DAY_IST
            };
        let regular_wait = is_regular_today
            .then(|| wait_for_window(secs_today, regular_open, regular_close))
            .flatten();
        let special_wait = self
            .special_window_in_force(today_ist, secs_today)
            .and_then(|(s, e)| wait_for_window(secs_today, s, e));
        if let Some(wait) = earlier_open(regular_wait, special_wait) {
            return Some(u64::from(wait));
        }

        let mut candidate = today_ist;
        for day_offset in 1..=MAX_LOOKAHEAD_DAYS {
            candidate = candidate.succ_opt()?;
            let regular_open_candidate = (self.is_trading_day(candidate)
                && self.own_session_secs(candidate).is_none())
            .then_some(regular_open);
            let special_open_candidate = self
                .muhurat_session_secs(candidate)
                .map(|(m_start, _)| m_start);
            if let Some(open_sec) = earlier_open(regular_open_candidate, special_open_candidate) {
                let day_span = u64::from(day_offset) * u64::from(crate::constants::SECONDS_PER_DAY);
                return Some(day_span + u64::from(open_sec) - u64::from(secs_today));
            }
        }
        None
    }

    /// Returns all holiday, Muhurat, and mock trading entries for persistence/display.
    /// Sorted by date ascending.
    pub fn all_entries(&self) -> Vec<HolidayInfo> {
        let total_capacity = self
            .holidays
            .len()
            .saturating_add(self.muhurat_dates.len())
            .saturating_add(self.mock_trading_dates.len());
        let mut entries: Vec<HolidayInfo> = Vec::with_capacity(total_capacity);

        for (&date, name) in &self.holiday_names {
            entries.push(HolidayInfo {
                date,
                name: name.clone(),
                is_muhurat: false,
                is_mock: false,
            });
        }

        for (&date, name) in &self.muhurat_names {
            entries.push(HolidayInfo {
                date,
                name: name.clone(),
                is_muhurat: true,
                is_mock: false,
            });
        }

        for (&date, name) in &self.mock_trading_names {
            entries.push(HolidayInfo {
                date,
                name: name.clone(),
                is_muhurat: false,
                is_mock: true,
            });
        }

        entries.sort_by_key(|e| e.date);
        entries
    }
}

/// Parse one `HH:MM` IST time into seconds of day. Exactly five characters,
/// so `9:05` or `09:05:00` are refused rather than guessed.
pub(crate) fn parse_session_hhmm(raw: &str) -> Option<u32> {
    let bytes = raw.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return None;
    }
    let time = chrono::NaiveTime::parse_from_str(raw, "%H:%M").ok()?;
    Some(chrono::Timelike::num_seconds_from_midnight(&time))
}

/// Parse a Muhurat entry's session times into IST seconds of day
/// `(start, end)`.
///
/// Both empty = the times are not published yet → `Ok(None)`. Otherwise both
/// must be `HH:MM` and start must be earlier than end (the same rules the
/// terraform `muhurat_sessions` validation applies), or the calendar refuses
/// to build: a half-written or reversed session would start the box at the
/// wrong hour, which is worse than a boot that says why it stopped.
///
/// # Errors
/// One time set without the other, a time that is not `HH:MM`, or
/// `start >= end`.
pub fn parse_muhurat_session_times(
    date: &str,
    start_ist: &str,
    end_ist: &str,
) -> Result<Option<(u32, u32)>> {
    let (start_raw, end_raw) = (start_ist.trim(), end_ist.trim());
    match (start_raw.is_empty(), end_raw.is_empty()) {
        (true, true) => return Ok(None),
        (false, false) => {}
        _ => bail!(
            "Muhurat date '{date}': session_start_ist and session_end_ist must both be set or \
             both be empty (got start '{start_raw}', end '{end_raw}')"
        ),
    }
    let Some(start) = parse_session_hhmm(start_raw) else {
        bail!("Muhurat date '{date}': session_start_ist '{start_raw}' is not HH:MM (IST)");
    };
    let Some(end) = parse_session_hhmm(end_raw) else {
        bail!("Muhurat date '{date}': session_end_ist '{end_raw}' is not HH:MM (IST)");
    };
    if start >= end {
        bail!(
            "Muhurat date '{date}': session_start_ist '{start_raw}' must be earlier than \
             session_end_ist '{end_raw}'"
        );
    }
    Ok(Some((start, end)))
}

/// Returns the IST timezone offset (+05:30 / UTC+19800s).
///
/// Use this instead of `FixedOffset::east_opt(IST_UTC_OFFSET_SECONDS).expect(...)` everywhere.
/// The offset value 19800 is within `FixedOffset`'s valid range (compile-time provable constant).
#[allow(clippy::expect_used)] // APPROVED: compile-time provable — IST_UTC_OFFSET_SECONDS (19800) is always valid
pub fn ist_offset() -> FixedOffset {
    FixedOffset::east_opt(IST_UTC_OFFSET_SECONDS).expect("IST offset 19800s is always valid") // APPROVED: compile-time provable constant
}

/// Returns today's date in IST.
fn today_ist() -> NaiveDate {
    Utc::now().with_timezone(&ist_offset()).date_naive()
}

/// Classifies holiday-calendar coverage as stale.
///
/// Pure total function — the single decision point for the runtime
/// coverage-horizon guard (`crates/app/src/calendar_staleness.rs`) and its
/// tests:
/// - `None` (empty calendar) → stale.
/// - `Some(d)` → stale iff `d < threshold_days` (STRICT: exactly
///   `threshold_days` of coverage left is NOT yet stale; one day fewer is).
///
/// With the default threshold
/// (`constants::CALENDAR_COVERAGE_WARN_THRESHOLD_DAYS` = 60) and a calendar
/// ending 2026-12-31, paging begins on 2026-11-02 (59 days remaining) and
/// continues daily until the operator pastes the next official NSE circular.
#[must_use]
pub fn is_calendar_coverage_stale(days_remaining: Option<i64>, threshold_days: i64) -> bool {
    match days_remaining {
        None => true,
        Some(d) => d < threshold_days,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MuhuratTradingEntry, NseHolidayEntry};

    fn make_test_config() -> TradingConfig {
        TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![
                NseHolidayEntry {
                    date: "2026-01-26".to_string(),
                    name: "Republic Day".to_string(),
                },
                NseHolidayEntry {
                    date: "2026-03-03".to_string(),
                    name: "Holi".to_string(),
                },
                NseHolidayEntry {
                    date: "2026-10-20".to_string(),
                    name: "Dussehra".to_string(),
                },
            ],
            muhurat_trading_dates: vec![MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Diwali 2026".to_string(),
                ..Default::default()
            }],
            nse_mock_trading_dates: vec![
                NseHolidayEntry {
                    date: "2026-01-03".to_string(),
                    name: "Mock Trading Session 1".to_string(),
                },
                NseHolidayEntry {
                    date: "2026-03-07".to_string(),
                    name: "Mock Trading Session 3".to_string(),
                },
            ],
        }
    }

    // ---------------------------------------------------------------
    // Wave 2 Item 5 — secs_until_next_market_open ratchets
    // ---------------------------------------------------------------

    /// Returns UNIX UTC timestamp for `YYYY-MM-DD HH:MM:SS IST`.
    fn ist_unix(date: NaiveDate, h: u32, m: u32, s: u32) -> i64 {
        let day_secs = i64::from(h) * 3600 + i64::from(m) * 60 + i64::from(s);
        let days_from_epoch = i64::from(date.num_days_from_ce()) - 719_163;
        days_from_epoch * 86_400 + day_secs - i64::from(IST_UTC_OFFSET_SECONDS)
    }

    #[test]
    fn test_sleep_post_close_friday_sleeps_to_monday_0900() {
        // 2026-01-23 is a Friday (NaiveDate weekday: Fri).
        // Nearest holidays in test config: 2026-01-26 (Republic Day, Mon).
        // So Friday post-close → sleep should land on Tuesday 2026-01-27 09:00 IST.
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let friday = NaiveDate::from_ymd_opt(2026, 1, 23).unwrap();
        assert_eq!(friday.weekday(), Weekday::Fri);
        let now = ist_unix(friday, 16, 0, 0); // 16:00 IST Friday (post-close)
        let secs = cal.secs_until_next_market_open(now).unwrap();
        let target = ist_unix(NaiveDate::from_ymd_opt(2026, 1, 27).unwrap(), 9, 0, 0);
        assert_eq!(i64::try_from(secs).unwrap(), target - now);
    }

    #[test]
    fn test_sleep_skips_weekend_to_monday_0900() {
        // 2026-04-04 is Saturday. Skip Sat + Sun → wake Mon 2026-04-06 09:00 IST.
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let saturday = NaiveDate::from_ymd_opt(2026, 4, 4).unwrap();
        assert_eq!(saturday.weekday(), Weekday::Sat);
        let now = ist_unix(saturday, 12, 0, 0);
        let secs = cal.secs_until_next_market_open(now).unwrap();
        let target = ist_unix(NaiveDate::from_ymd_opt(2026, 4, 6).unwrap(), 9, 0, 0);
        assert_eq!(i64::try_from(secs).unwrap(), target - now);
    }

    #[test]
    fn test_sleep_skips_holiday_via_trading_calendar() {
        // 2026-03-02 is Monday; 2026-03-03 is Holi (holiday in test config).
        // Sleep at Mon 16:00 IST → wake Wed 2026-03-04 09:00 IST.
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let monday = NaiveDate::from_ymd_opt(2026, 3, 2).unwrap();
        assert_eq!(monday.weekday(), Weekday::Mon);
        let now = ist_unix(monday, 16, 0, 0);
        let secs = cal.secs_until_next_market_open(now).unwrap();
        let target = ist_unix(NaiveDate::from_ymd_opt(2026, 3, 4).unwrap(), 9, 0, 0);
        assert_eq!(i64::try_from(secs).unwrap(), target - now);
    }

    #[test]
    fn test_sleep_pre_open_today_sleeps_to_today_0900() {
        // Trading day, before 09:00 IST → sleep until 09:00 IST today.
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // 2026-04-06 is Monday (trading day in test config).
        let now = ist_unix(NaiveDate::from_ymd_opt(2026, 4, 6).unwrap(), 7, 30, 0);
        let secs = cal.secs_until_next_market_open(now).unwrap();
        // From 07:30 to 09:00 = 1h30m = 5400s.
        assert_eq!(secs, 5400);
    }

    #[test]
    fn test_sleep_70h_friday_to_monday_then_connect_succeeds() {
        // Worst-case overnight: Fri 16:00 IST → Mon 09:00 IST = ~65h.
        // No holiday in test config in this window so it lands on Monday.
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let friday = NaiveDate::from_ymd_opt(2026, 4, 3).unwrap();
        assert_eq!(friday.weekday(), Weekday::Fri);
        let now = ist_unix(friday, 16, 0, 0);
        let secs = cal.secs_until_next_market_open(now).unwrap();
        // Fri 16:00 → Mon 09:00 = 65 hours = 234_000 seconds.
        assert_eq!(secs, 65 * 3600);
        assert!(secs < 100 * 3600, "sleep window must be bounded under 100h");
    }

    #[test]
    fn test_from_config_builds_calendar() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        assert_eq!(cal.holiday_count(), 3);
        assert_eq!(cal.muhurat_count(), 1);
    }

    #[test]
    fn test_weekday_non_holiday_is_trading_day() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // 2026-01-27 is Tuesday, not a holiday
        let date = NaiveDate::from_ymd_opt(2026, 1, 27).unwrap();
        assert!(cal.is_trading_day(date));
    }

    #[test]
    fn test_holiday_is_not_trading_day() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // 2026-01-26 is Republic Day
        let date = NaiveDate::from_ymd_opt(2026, 1, 26).unwrap();
        assert!(!cal.is_trading_day(date));
    }

    #[test]
    fn test_saturday_is_not_trading_day() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 3, 7).unwrap(); // Saturday
        assert!(!cal.is_trading_day(date));
    }

    // -----------------------------------------------------------------
    // Fix #6 (2026-04-24): count_trading_days for stock F&O expiry rollover.
    // -----------------------------------------------------------------

    #[test]
    fn test_count_trading_days_basic() {
        // Monday -> Thursday (both inclusive on `to`; `from` exclusive)
        // No holidays in the week: Tue, Wed, Thu = 3.
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let monday = NaiveDate::from_ymd_opt(2026, 4, 27).unwrap();
        let thursday = NaiveDate::from_ymd_opt(2026, 4, 30).unwrap();
        assert_eq!(cal.count_trading_days(monday, thursday), 3);
    }

    #[test]
    fn test_count_trading_days_same_day_is_zero() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 4, 27).unwrap();
        assert_eq!(cal.count_trading_days(d, d), 0);
    }

    #[test]
    fn test_count_trading_days_to_before_from_is_zero() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let later = NaiveDate::from_ymd_opt(2026, 4, 30).unwrap();
        let earlier = NaiveDate::from_ymd_opt(2026, 4, 27).unwrap();
        assert_eq!(cal.count_trading_days(later, earlier), 0);
    }

    #[test]
    fn test_count_trading_days_excludes_weekend() {
        // Friday -> Monday: Sat + Sun + Mon, with Sat+Sun not trading.
        // Result = 1 (Monday only).
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let friday = NaiveDate::from_ymd_opt(2026, 4, 24).unwrap();
        let monday = NaiveDate::from_ymd_opt(2026, 4, 27).unwrap();
        assert_eq!(cal.count_trading_days(friday, monday), 1);
    }

    #[test]
    fn test_count_trading_days_excludes_holiday() {
        // 2026-01-26 (Mon) is Republic Day. From Fri 2026-01-23 to Tue 2026-01-27:
        // Sat (no), Sun (no), Mon = holiday (no), Tue (yes) = 1 trading day.
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let fri = NaiveDate::from_ymd_opt(2026, 1, 23).unwrap();
        let tue = NaiveDate::from_ymd_opt(2026, 1, 27).unwrap();
        assert_eq!(cal.count_trading_days(fri, tue), 1);
    }

    #[test]
    fn test_count_trading_days_expiry_day_from_t_minus_1() {
        // Fix #6 strict rollover boundary: today = Wed, Thu = expiry.
        // count_trading_days(Wed, Thu) = 1 (Thu is a trading day, Wed exclusive).
        // Rule: roll when count <= 1 → Wed rolls. ✓
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let wed = NaiveDate::from_ymd_opt(2026, 4, 29).unwrap();
        let thu = NaiveDate::from_ymd_opt(2026, 4, 30).unwrap();
        assert_eq!(cal.count_trading_days(wed, thu), 1);
    }

    #[test]
    fn test_count_trading_days_saturates_at_date_range_ceiling() {
        // Doc contract: "Never panics. Date-arithmetic failures (year-9999
        // class overflow) saturate at 0." Scanning up to NaiveDate::MAX must
        // hit the succ_opt() -> None guard inside the loop and stop cleanly.
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let from = NaiveDate::MAX.pred_opt().unwrap();
        let count = cal.count_trading_days(from, NaiveDate::MAX);
        assert!(count <= 1, "at most NaiveDate::MAX itself is countable");
    }

    #[test]
    fn test_secs_until_next_market_open_none_beyond_date_range() {
        // A wall-clock so far in the future that the IST day index exceeds
        // NaiveDate's representable range must return None, never panic.
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let far_future = 100_000_000_i64 * 86_400; // ~year 275760 CE
        assert!(cal.secs_until_next_market_open(far_future).is_none());
    }

    #[test]
    fn test_count_trading_days_expiry_day_from_t_minus_2() {
        // Today = Tue, Thu = expiry.
        // count_trading_days(Tue, Thu) = 2 (Wed + Thu).
        // Rule: roll when count <= 1 → Tue does NOT roll. ✓
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let tue = NaiveDate::from_ymd_opt(2026, 4, 28).unwrap();
        let thu = NaiveDate::from_ymd_opt(2026, 4, 30).unwrap();
        assert_eq!(cal.count_trading_days(tue, thu), 2);
    }

    #[test]
    fn test_count_trading_days_on_expiry_day_itself_is_zero() {
        // Today = Thu (expiry), expiry = Thu.
        // count_trading_days(Thu, Thu) = 0 (to <= from).
        // Rule: roll when count <= 1 → Thu rolls. ✓
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let thu = NaiveDate::from_ymd_opt(2026, 4, 30).unwrap();
        assert_eq!(cal.count_trading_days(thu, thu), 0);
    }

    #[test]
    fn test_sunday_is_not_trading_day() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(); // Sunday
        assert!(!cal.is_trading_day(date));
    }

    #[test]
    fn test_muhurat_day_detected() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
        assert!(cal.is_muhurat_trading_day(date));
    }

    #[test]
    fn test_is_holiday() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        assert!(cal.is_holiday(NaiveDate::from_ymd_opt(2026, 1, 26).unwrap()));
        assert!(!cal.is_holiday(NaiveDate::from_ymd_opt(2026, 1, 27).unwrap()));
    }

    #[test]
    fn test_next_trading_day_skips_weekend() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // Friday 2026-03-06 is a trading day
        let friday = NaiveDate::from_ymd_opt(2026, 3, 6).unwrap();
        assert_eq!(cal.next_trading_day(friday), friday);
        // Saturday 2026-03-07 → next trading day is Monday 2026-03-09
        let saturday = NaiveDate::from_ymd_opt(2026, 3, 7).unwrap();
        assert_eq!(
            cal.next_trading_day(saturday),
            NaiveDate::from_ymd_opt(2026, 3, 9).unwrap()
        );
    }

    #[test]
    fn test_next_trading_day_skips_holiday() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // 2026-01-26 (Mon) is Republic Day, next trading day is 2026-01-27 (Tue)
        let holiday = NaiveDate::from_ymd_opt(2026, 1, 26).unwrap();
        assert_eq!(
            cal.next_trading_day(holiday),
            NaiveDate::from_ymd_opt(2026, 1, 27).unwrap()
        );
    }

    #[test]
    fn test_weekend_holiday_in_config_rejected() {
        let mut config = make_test_config();
        config.nse_holidays.push(NseHolidayEntry {
            date: "2026-03-07".to_string(), // Saturday
            name: "Test Weekend".to_string(),
        });
        let err = TradingCalendar::from_config(&config).unwrap_err();
        assert!(err.to_string().contains("weekend"));
    }

    #[test]
    fn test_invalid_date_string_rejected() {
        let mut config = make_test_config();
        config.nse_holidays.push(NseHolidayEntry {
            date: "not-a-date".to_string(),
            name: "Bad Date".to_string(),
        });
        let err = TradingCalendar::from_config(&config).unwrap_err();
        assert!(err.to_string().contains("invalid NSE holiday date"));
    }

    #[test]
    fn test_empty_holidays_all_weekdays_are_trading_days() {
        let mut config = make_test_config();
        config.nse_holidays.clear();
        config.muhurat_trading_dates.clear();
        let cal = TradingCalendar::from_config(&config).unwrap();
        assert_eq!(cal.holiday_count(), 0);
        // Any weekday should be a trading day
        let monday = NaiveDate::from_ymd_opt(2026, 3, 9).unwrap();
        assert!(cal.is_trading_day(monday));
    }

    #[test]
    fn test_holidays_loaded() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // Republic Day 2026
        assert!(cal.is_holiday(NaiveDate::from_ymd_opt(2026, 1, 26).unwrap()));
        // Holi 2026
        assert!(cal.is_holiday(NaiveDate::from_ymd_opt(2026, 3, 3).unwrap()));
    }

    #[test]
    fn test_all_entries_returns_sorted() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let entries = cal.all_entries();
        // 3 holidays + 1 muhurat + 2 mock = 6 entries
        assert_eq!(entries.len(), 6);
        // Should be sorted by date
        for window in entries.windows(2) {
            assert!(window[0].date <= window[1].date);
        }
        // First is Mock Trading Session 1 (Jan 3)
        assert_eq!(entries[0].name, "Mock Trading Session 1");
        assert!(entries[0].is_mock);
        // Last should be Diwali muhurat (Nov 8)
        assert_eq!(entries[5].name, "Diwali 2026");
        assert!(entries[5].is_muhurat);
    }

    // =====================================================================
    // Additional coverage: invalid muhurat date, is_trading_day_today,
    // is_muhurat_trading_today, next_trading_day across holiday+weekend,
    // ist_offset, today_ist
    // =====================================================================

    #[test]
    fn test_invalid_muhurat_date_string_rejected() {
        let mut config = make_test_config();
        config.muhurat_trading_dates.push(MuhuratTradingEntry {
            date: "garbage".to_string(),
            name: "Bad Muhurat".to_string(),
            ..Default::default()
        });
        let err = TradingCalendar::from_config(&config).unwrap_err();
        assert!(err.to_string().contains("invalid Muhurat trading date"));
    }

    #[test]
    fn test_next_trading_day_skips_holiday_then_weekend() {
        // Set up: Friday 2026-10-16 normal, Mon 2026-10-19 normal
        // 2026-10-20 Tue = Dussehra (holiday in make_test_config)
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // From Dussehra (Tue), next should be Wed 2026-10-21
        let dussehra = NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
        assert!(!cal.is_trading_day(dussehra));
        let next = cal.next_trading_day(dussehra);
        assert_eq!(next, NaiveDate::from_ymd_opt(2026, 10, 21).unwrap());
    }

    #[test]
    fn test_muhurat_day_not_a_regular_holiday_check() {
        // Muhurat day 2026-11-08 is a Sunday actually - check it
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let muhurat = NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
        // It's a Sunday, so is_trading_day is false (weekend)
        assert!(!cal.is_trading_day(muhurat));
        // But it IS a muhurat trading day
        assert!(cal.is_muhurat_trading_day(muhurat));
    }

    #[test]
    fn test_non_muhurat_day_returns_false() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let normal_day = NaiveDate::from_ymd_opt(2026, 3, 9).unwrap();
        assert!(!cal.is_muhurat_trading_day(normal_day));
    }

    #[test]
    fn test_ist_offset_returns_5h30m() {
        let offset = super::ist_offset();
        assert_eq!(offset.local_minus_utc(), 19_800);
    }

    #[test]
    fn test_today_ist_returns_a_date() {
        // Just verify it doesn't panic and returns a reasonable date
        let today = super::today_ist();
        assert!(today.year() >= 2026);
    }

    #[test]
    fn test_is_trading_day_today_returns_bool() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // Just verify it doesn't panic
        let _is_trading = cal.is_trading_day_today();
    }

    #[test]
    fn test_is_muhurat_trading_today_returns_bool() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // Just verify it doesn't panic
        let _is_muhurat = cal.is_muhurat_trading_today();
    }

    #[test]
    fn test_all_entries_empty_calendar() {
        let mut config = make_test_config();
        config.nse_holidays.clear();
        config.muhurat_trading_dates.clear();
        config.nse_mock_trading_dates.clear();
        let cal = TradingCalendar::from_config(&config).unwrap();
        assert!(cal.all_entries().is_empty());
    }

    // --- all_entries: mixed holidays and muhurat with interleaved dates ---

    #[test]
    fn test_all_entries_mixed_holidays_and_muhurat_sorted_by_date() {
        // Create a config with muhurat dates interleaved between holidays.
        // This tests that all_entries correctly merges and sorts both sets.
        let mut config = make_test_config();
        config.nse_mock_trading_dates.clear(); // isolate holiday/muhurat test
        config.nse_holidays = vec![
            NseHolidayEntry {
                date: "2026-08-19".to_string(), // Wed
                name: "Independence Day Obs".to_string(),
            },
            NseHolidayEntry {
                date: "2026-01-26".to_string(), // Mon
                name: "Republic Day".to_string(),
            },
            NseHolidayEntry {
                date: "2026-11-09".to_string(), // Mon
                name: "Diwali Holiday".to_string(),
            },
        ];
        config.muhurat_trading_dates = vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(), // Sun (Diwali evening)
                name: "Muhurat Trading Diwali".to_string(),
                ..Default::default()
            },
            MuhuratTradingEntry {
                date: "2026-03-14".to_string(), // Sat (some hypothetical muhurat)
                name: "Muhurat Holi".to_string(),
                ..Default::default()
            },
        ];

        let cal = TradingCalendar::from_config(&config).unwrap();
        let entries = cal.all_entries();

        // 3 holidays + 2 muhurat = 5 entries
        assert_eq!(entries.len(), 5);

        // Verify strict date ascending order
        for window in entries.windows(2) {
            assert!(window[0].date <= window[1].date);
        }

        // Verify exact order: Jan 26, Mar 14, Aug 19, Nov 8, Nov 9
        assert_eq!(
            entries[0].date,
            NaiveDate::from_ymd_opt(2026, 1, 26).unwrap()
        );
        assert!(!entries[0].is_muhurat);
        assert_eq!(entries[0].name, "Republic Day");

        assert_eq!(
            entries[1].date,
            NaiveDate::from_ymd_opt(2026, 3, 14).unwrap()
        );
        assert!(entries[1].is_muhurat);
        assert_eq!(entries[1].name, "Muhurat Holi");

        assert_eq!(
            entries[2].date,
            NaiveDate::from_ymd_opt(2026, 8, 19).unwrap()
        );
        assert!(!entries[2].is_muhurat);

        assert_eq!(
            entries[3].date,
            NaiveDate::from_ymd_opt(2026, 11, 8).unwrap()
        );
        assert!(entries[3].is_muhurat);
        assert_eq!(entries[3].name, "Muhurat Trading Diwali");

        assert_eq!(
            entries[4].date,
            NaiveDate::from_ymd_opt(2026, 11, 9).unwrap()
        );
        assert!(!entries[4].is_muhurat);
        assert_eq!(entries[4].name, "Diwali Holiday");
    }

    #[test]
    fn test_all_entries_only_muhurat_dates() {
        let mut config = make_test_config();
        config.nse_holidays.clear();
        config.nse_mock_trading_dates.clear();
        config.muhurat_trading_dates = vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Muhurat A".to_string(),
                ..Default::default()
            },
            MuhuratTradingEntry {
                date: "2026-03-14".to_string(),
                name: "Muhurat B".to_string(),
                ..Default::default()
            },
        ];
        let cal = TradingCalendar::from_config(&config).unwrap();
        let entries = cal.all_entries();

        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_muhurat);
        assert!(entries[1].is_muhurat);
        // Sorted: Mar 14 before Nov 8
        assert!(entries[0].date < entries[1].date);
        assert_eq!(entries[0].name, "Muhurat B");
        assert_eq!(entries[1].name, "Muhurat A");
    }

    #[test]
    fn test_all_entries_only_holidays() {
        let mut config = make_test_config();
        config.muhurat_trading_dates.clear();
        config.nse_mock_trading_dates.clear();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let entries = cal.all_entries();

        assert_eq!(entries.len(), 3);
        for entry in &entries {
            assert!(!entry.is_muhurat);
        }
        // All sorted ascending
        for window in entries.windows(2) {
            assert!(window[0].date <= window[1].date);
        }
    }

    #[test]
    fn test_all_entries_holiday_and_muhurat_on_same_date() {
        // Edge case: a date is both a holiday and has muhurat trading
        // (e.g., Diwali is a holiday but has evening muhurat session)
        let mut config = make_test_config();
        config.nse_mock_trading_dates.clear();
        config.nse_holidays = vec![NseHolidayEntry {
            date: "2026-11-09".to_string(), // Mon
            name: "Diwali".to_string(),
        }];
        config.muhurat_trading_dates = vec![MuhuratTradingEntry {
            date: "2026-11-09".to_string(), // Same date
            name: "Muhurat Trading".to_string(),
            ..Default::default()
        }];

        let cal = TradingCalendar::from_config(&config).unwrap();
        let entries = cal.all_entries();

        // Both entries should be present (2 entries on same date)
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].date, entries[1].date);
        // One is holiday, one is muhurat
        let has_holiday = entries.iter().any(|e| !e.is_muhurat);
        let has_muhurat = entries.iter().any(|e| e.is_muhurat);
        assert!(has_holiday);
        assert!(has_muhurat);
        // The date should be a holiday
        assert!(cal.is_holiday(NaiveDate::from_ymd_opt(2026, 11, 9).unwrap()));
        // And also a muhurat day
        assert!(cal.is_muhurat_trading_day(NaiveDate::from_ymd_opt(2026, 11, 9).unwrap()));
        // But NOT a regular trading day (it's a holiday)
        assert!(!cal.is_trading_day(NaiveDate::from_ymd_opt(2026, 11, 9).unwrap()));
    }

    #[test]
    fn test_all_entries_mixed_with_reverse_insertion_order() {
        // Holidays inserted in reverse chronological order to verify
        // all_entries still returns sorted output regardless of insertion order.
        let mut config = make_test_config();
        config.nse_mock_trading_dates.clear();
        config.nse_holidays = vec![
            NseHolidayEntry {
                date: "2026-12-25".to_string(), // Fri
                name: "Christmas".to_string(),
            },
            NseHolidayEntry {
                date: "2026-08-19".to_string(), // Wed
                name: "Independence Day Obs".to_string(),
            },
            NseHolidayEntry {
                date: "2026-01-26".to_string(), // Mon
                name: "Republic Day".to_string(),
            },
        ];
        config.muhurat_trading_dates = vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(), // Sun
                name: "Muhurat Diwali".to_string(),
                ..Default::default()
            },
            MuhuratTradingEntry {
                date: "2026-03-14".to_string(), // Sat
                name: "Muhurat Holi".to_string(),
                ..Default::default()
            },
        ];

        let cal = TradingCalendar::from_config(&config).unwrap();
        assert_eq!(cal.holiday_count(), 3);
        assert_eq!(cal.muhurat_count(), 2);

        let entries = cal.all_entries();
        assert_eq!(entries.len(), 5);

        // Verify strictly ascending date order
        for window in entries.windows(2) {
            assert!(window[0].date < window[1].date);
        }

        // Expected order: Jan 26, Mar 14, Aug 19, Nov 8, Dec 25
        assert_eq!(
            entries[0].date,
            NaiveDate::from_ymd_opt(2026, 1, 26).unwrap()
        );
        assert!(!entries[0].is_muhurat);
        assert_eq!(
            entries[1].date,
            NaiveDate::from_ymd_opt(2026, 3, 14).unwrap()
        );
        assert!(entries[1].is_muhurat);
        assert_eq!(
            entries[2].date,
            NaiveDate::from_ymd_opt(2026, 8, 19).unwrap()
        );
        assert!(!entries[2].is_muhurat);
        assert_eq!(
            entries[3].date,
            NaiveDate::from_ymd_opt(2026, 11, 8).unwrap()
        );
        assert!(entries[3].is_muhurat);
        assert_eq!(
            entries[4].date,
            NaiveDate::from_ymd_opt(2026, 12, 25).unwrap()
        );
        assert!(!entries[4].is_muhurat);
    }

    #[test]
    fn test_next_trading_day_skips_consecutive_holidays_and_weekend() {
        // Setup: Fri holiday, Sat weekend, Sun weekend, Mon holiday
        // next_trading_day from Fri should jump to Tue.
        let mut config = make_test_config();
        config.nse_holidays = vec![
            NseHolidayEntry {
                date: "2026-03-13".to_string(), // Fri
                name: "Holiday A".to_string(),
            },
            NseHolidayEntry {
                date: "2026-03-16".to_string(), // Mon
                name: "Holiday B".to_string(),
            },
        ];
        config.muhurat_trading_dates.clear();

        let cal = TradingCalendar::from_config(&config).unwrap();
        let friday = NaiveDate::from_ymd_opt(2026, 3, 13).unwrap();
        let expected_tuesday = NaiveDate::from_ymd_opt(2026, 3, 17).unwrap();
        assert_eq!(cal.next_trading_day(friday), expected_tuesday);
    }

    #[test]
    fn test_holiday_count_and_muhurat_count_independent() {
        // Verify counts are maintained independently
        let mut config = make_test_config();
        config.nse_holidays = vec![
            NseHolidayEntry {
                date: "2026-01-26".to_string(),
                name: "H1".to_string(),
            },
            NseHolidayEntry {
                date: "2026-03-03".to_string(),
                name: "H2".to_string(),
            },
            NseHolidayEntry {
                date: "2026-08-19".to_string(),
                name: "H3".to_string(),
            },
            NseHolidayEntry {
                date: "2026-10-20".to_string(),
                name: "H4".to_string(),
            },
            NseHolidayEntry {
                date: "2026-12-25".to_string(),
                name: "H5".to_string(),
            },
        ];
        config.muhurat_trading_dates = vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "M1".to_string(),
                ..Default::default()
            },
            MuhuratTradingEntry {
                date: "2026-03-14".to_string(),
                name: "M2".to_string(),
                ..Default::default()
            },
            MuhuratTradingEntry {
                date: "2026-06-06".to_string(),
                name: "M3".to_string(),
                ..Default::default()
            },
        ];

        let cal = TradingCalendar::from_config(&config).unwrap();
        assert_eq!(cal.holiday_count(), 5);
        assert_eq!(cal.muhurat_count(), 3);
        assert_eq!(cal.mock_trading_count(), 2);
        // all_entries has all three sets
        assert_eq!(cal.all_entries().len(), 10);
    }

    #[test]
    fn test_all_entries_names_preserved() {
        // Verify that entry names match what was configured
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let entries = cal.all_entries();

        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"Republic Day"));
        assert!(names.contains(&"Holi"));
        assert!(names.contains(&"Dussehra"));
        assert!(names.contains(&"Diwali 2026"));
    }

    #[test]
    fn test_all_entries_is_muhurat_flag_correct() {
        // Verify is_muhurat flag is set only for muhurat entries, not holidays/mock
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let entries = cal.all_entries();

        let muhurat_entries: Vec<&HolidayInfo> = entries.iter().filter(|e| e.is_muhurat).collect();
        let mock_entries: Vec<&HolidayInfo> = entries.iter().filter(|e| e.is_mock).collect();
        let holiday_entries: Vec<&HolidayInfo> = entries
            .iter()
            .filter(|e| !e.is_muhurat && !e.is_mock)
            .collect();

        assert_eq!(muhurat_entries.len(), 1);
        assert_eq!(mock_entries.len(), 2);
        assert_eq!(holiday_entries.len(), 3);
        assert_eq!(muhurat_entries[0].name, "Diwali 2026");
    }

    #[test]
    fn test_next_trading_day_on_trading_day_returns_same() {
        // When starting on a regular trading day, next_trading_day returns the same date
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let tuesday = NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        assert!(cal.is_trading_day(tuesday));
        assert_eq!(cal.next_trading_day(tuesday), tuesday);
    }

    // =====================================================================
    // Mock Trading Session Tests
    // =====================================================================

    #[test]
    fn test_mock_trading_day_detected() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // 2026-01-03 Saturday — in mock trading dates
        let mock_day = NaiveDate::from_ymd_opt(2026, 1, 3).unwrap();
        assert!(cal.is_mock_trading_day(mock_day));
    }

    #[test]
    fn test_non_mock_saturday_not_mock_day() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // 2026-01-10 Saturday — NOT in mock trading dates
        let normal_sat = NaiveDate::from_ymd_opt(2026, 1, 10).unwrap();
        assert!(!cal.is_mock_trading_day(normal_sat));
    }

    #[test]
    fn test_mock_trading_day_is_not_regular_trading_day() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // Mock trading Saturday is still NOT a regular trading day
        let mock_day = NaiveDate::from_ymd_opt(2026, 1, 3).unwrap();
        assert!(cal.is_mock_trading_day(mock_day));
        assert!(!cal.is_trading_day(mock_day)); // Saturday → false
    }

    #[test]
    fn test_mock_trading_count() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        assert_eq!(cal.mock_trading_count(), 2);
    }

    #[test]
    fn test_mock_trading_name_returns_name() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let mock_day = NaiveDate::from_ymd_opt(2026, 1, 3).unwrap();
        assert_eq!(
            cal.mock_trading_name(mock_day),
            Some("Mock Trading Session 1")
        );
    }

    #[test]
    fn test_mock_trading_name_returns_none_for_non_mock() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let normal_day = NaiveDate::from_ymd_opt(2026, 3, 9).unwrap();
        assert!(cal.mock_trading_name(normal_day).is_none());
    }

    #[test]
    fn test_mock_trading_non_saturday_rejected() {
        let mut config = make_test_config();
        config.nse_mock_trading_dates.push(NseHolidayEntry {
            date: "2026-03-09".to_string(), // Monday
            name: "Bad Mock".to_string(),
        });
        let err = TradingCalendar::from_config(&config).unwrap_err();
        assert!(err.to_string().contains("not a Saturday"));
    }

    #[test]
    fn test_mock_trading_invalid_date_rejected() {
        let mut config = make_test_config();
        config.nse_mock_trading_dates.push(NseHolidayEntry {
            date: "garbage".to_string(),
            name: "Bad Date".to_string(),
        });
        let err = TradingCalendar::from_config(&config).unwrap_err();
        assert!(err.to_string().contains("invalid NSE mock trading date"));
    }

    #[test]
    fn test_mock_trading_empty_config() {
        let mut config = make_test_config();
        config.nse_mock_trading_dates.clear();
        let cal = TradingCalendar::from_config(&config).unwrap();
        assert_eq!(cal.mock_trading_count(), 0);
        assert!(!cal.is_mock_trading_day(NaiveDate::from_ymd_opt(2026, 1, 3).unwrap()));
    }

    #[test]
    fn test_is_mock_trading_today_returns_bool() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // Just verify it doesn't panic
        let _is_mock = cal.is_mock_trading_today();
    }

    // =====================================================================
    // Coverage: next_trading_day edge cases (lines 185, 190)
    // =====================================================================

    #[test]
    fn test_next_trading_day_date_max_overflow() {
        // Line 185: NaiveDate::MAX.succ_opt() returns None → return from.
        // NaiveDate::MAX might be a weekday, so we need to add it as a holiday
        // to force the loop to try succ_opt() which returns None.
        use crate::config::{NseHolidayEntry, TradingConfig};
        let max_date = chrono::NaiveDate::MAX;
        let config = TradingConfig {
            market_open_time: "09:15:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: max_date.format("%Y-%m-%d").to_string(),
                name: "Max date holiday".to_string(),
            }],
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&config).unwrap();
        // MAX is now a holiday → loop tries succ_opt() → None → return from.
        let result = cal.next_trading_day(max_date);
        assert_eq!(result, max_date);
    }

    #[test]
    fn test_next_trading_day_exhausted_lookahead() {
        // Line 190: 14 consecutive non-trading days exhausts the lookahead.
        // Create a calendar where every weekday in a 14-day window is a holiday.
        // Loop checks days 0..13 (14 iterations). All must be non-trading.
        use crate::config::{NseHolidayEntry, TradingConfig};
        let start = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap(); // Monday
        let mut holidays = Vec::new();
        // Need to cover 14 days from start (days 0-13). Weekends are auto non-trading.
        // Add all weekdays in the range as holidays.
        for i in 0..15 {
            let d = start + chrono::Duration::days(i);
            if d.weekday() != chrono::Weekday::Sat && d.weekday() != chrono::Weekday::Sun {
                holidays.push(NseHolidayEntry {
                    date: d.format("%Y-%m-%d").to_string(),
                    name: format!("Holiday {i}"),
                });
            }
        }
        let config = TradingConfig {
            market_open_time: "09:15:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: holidays,
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&config).unwrap();
        // Verify all 14 days are non-trading
        for i in 0..14 {
            let d = start + chrono::Duration::days(i);
            assert!(
                !cal.is_trading_day(d),
                "Day {i} ({d}) should be non-trading"
            );
        }
        let result = cal.next_trading_day(start);
        // Exhausted lookahead → returns last candidate (start + 14, since
        // loop increments candidate after checking, ending at day 14).
        let expected_last = start + chrono::Duration::days(14);
        assert_eq!(result, expected_last);
    }

    // ---------------------------------------------------------------
    // W2 PR#5 (2026-07-10) — coverage-horizon staleness primitives
    // ---------------------------------------------------------------

    fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap() // APPROVED: test-only literal dates
    }

    #[test]
    fn test_coverage_end_date_is_dec31_of_newest_year() {
        // make_test_config lists 2026 holidays only → coverage vouches
        // through 2026-12-31 (NOT the newest holiday date 2026-10-20).
        let calendar = TradingCalendar::from_config(&make_test_config()).unwrap();
        assert_eq!(calendar.coverage_end_date(), Some(ymd(2026, 12, 31)));
    }

    #[test]
    fn test_covers_year_requires_a_configured_circular_for_that_year() {
        let mut config = make_test_config();
        config.nse_holidays.push(NseHolidayEntry {
            date: "2028-01-26".into(),
            name: "Republic Day".into(),
        });
        let cal = TradingCalendar::from_config(&config).unwrap();
        for (year, covered) in [
            (2025, false),
            (2026, true),
            (2027, false),
            (2028, true),
            (2029, false),
        ] {
            assert_eq!(cal.covers_year(ymd(year, 11, 1)), covered);
        }
    }

    #[test]
    fn test_coverage_end_date_multi_year_picks_max_year() {
        let mut config = make_test_config();
        config.nse_holidays.push(NseHolidayEntry {
            date: "2027-01-26".to_string(), // Tuesday — weekday, parses
            name: "Republic Day 2027 (synthetic test date)".to_string(),
        });
        let calendar = TradingCalendar::from_config(&config).unwrap();
        assert_eq!(calendar.coverage_end_date(), Some(ymd(2027, 12, 31)));
    }

    #[test]
    fn test_coverage_end_date_empty_calendar_is_none() {
        let mut config = make_test_config();
        config.nse_holidays.clear();
        let calendar = TradingCalendar::from_config(&config).unwrap();
        assert_eq!(calendar.coverage_end_date(), None);
        assert_eq!(calendar.coverage_days_remaining(ymd(2026, 6, 1)), None);
    }

    #[test]
    fn test_coverage_days_remaining_boundaries() {
        // 2026-only calendar → coverage end 2026-12-31.
        let calendar = TradingCalendar::from_config(&make_test_config()).unwrap();

        // The audit-task canonical case: today 2026-11-15 → 46 days left.
        assert_eq!(
            calendar.coverage_days_remaining(ymd(2026, 11, 15)),
            Some(46)
        );
        // Exactly N=60 days before the cliff: 2026-11-01.
        assert_eq!(calendar.coverage_days_remaining(ymd(2026, 11, 1)), Some(60));
        // One day later → 59 (first stale day at N=60).
        assert_eq!(calendar.coverage_days_remaining(ymd(2026, 11, 2)), Some(59));
        // One day earlier → 61 (not yet stale at N=60).
        assert_eq!(
            calendar.coverage_days_remaining(ymd(2026, 10, 31)),
            Some(61)
        );
        // today == coverage end → 0 (today still covered, tomorrow not).
        assert_eq!(calendar.coverage_days_remaining(ymd(2026, 12, 31)), Some(0));
        // Past the cliff (year boundary crossed) → negative, honest.
        assert_eq!(calendar.coverage_days_remaining(ymd(2027, 1, 2)), Some(-2));
    }

    #[test]
    fn test_is_calendar_coverage_stale_truth_table() {
        // Empty calendar = maximally stale.
        assert!(is_calendar_coverage_stale(None, 60));
        // Exactly threshold days left → NOT stale (strict `<`).
        assert!(!is_calendar_coverage_stale(Some(60), 60));
        // One fewer → stale.
        assert!(is_calendar_coverage_stale(Some(59), 60));
        // One more → not stale.
        assert!(!is_calendar_coverage_stale(Some(61), 60));
        // Zero and negative (post-cliff) → stale.
        assert!(is_calendar_coverage_stale(Some(0), 60));
        assert!(is_calendar_coverage_stale(Some(-30), 60));
        // Degenerate threshold 0: nothing non-negative is stale.
        assert!(!is_calendar_coverage_stale(Some(0), 0));
        assert!(is_calendar_coverage_stale(Some(-1), 0));
    }

    #[test]
    fn test_coverage_stale_canonical_audit_case() {
        // Calendar ending 2026-12-31 + today 2026-11-15 → stale at N=60
        // (46 days remaining) — the exact scenario from the 2026-07-09
        // audit follow-up row 15.
        let calendar = TradingCalendar::from_config(&make_test_config()).unwrap();
        let remaining = calendar.coverage_days_remaining(ymd(2026, 11, 15));
        assert!(is_calendar_coverage_stale(remaining, 60));
        // And a fresh mid-year date is quiet.
        let mid_year = calendar.coverage_days_remaining(ymd(2026, 6, 1));
        assert!(!is_calendar_coverage_stale(mid_year, 60));
    }

    #[test]
    fn test_secs_until_next_market_open_wakes_for_muhurat_session() {
        let mut config = make_test_config();
        config.muhurat_trading_dates = vec![MuhuratTradingEntry {
            date: "2026-11-08".to_string(), // Sunday
            name: "Diwali 2026".to_string(),
            session_start_ist: "18:00".to_string(),
            session_end_ist: "19:15".to_string(),
        }];
        let cal = TradingCalendar::from_config(&config).unwrap();
        let ist_unix = |y, m, d, h, min, s| {
            NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(h, min, s)
                .unwrap()
                .and_utc()
                .timestamp()
                - i64::from(IST_UTC_OFFSET_SECONDS)
        };

        // Friday 2026-11-06 16:00 IST -> skips Saturday (weekend) and wakes Sunday 18:00 Muhurat (50h).
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 11, 6, 16, 0, 0)),
            Some(50 * 3_600)
        );
        // Saturday 2026-11-07 18:00 IST -> wakes Sunday 2026-11-08 18:00 IST (24h).
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 11, 7, 18, 0, 0)),
            Some(86_400)
        );
        // Sunday 2026-11-08 17:00 IST -> wakes at 18:00 IST (1h).
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 11, 8, 17, 0, 0)),
            Some(3_600)
        );
        // Inside Sunday Muhurat 18:30 IST -> 0s (open right now).
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 11, 8, 18, 30, 0)),
            Some(0)
        );
        // After Sunday Muhurat 19:15 IST -> wakes Monday 2026-11-09 09:00 IST (13h 45m).
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 11, 8, 19, 15, 0)),
            Some(13 * 3_600 + 45 * 60)
        );
    }

    #[test]
    fn test_secs_until_next_market_open_in_session_returns_zero() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        // 2026-04-06 is Monday (regular trading day).
        let mon = NaiveDate::from_ymd_opt(2026, 4, 6).unwrap();
        assert!(cal.is_trading_day(mon));
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(mon, 9, 0, 0)),
            Some(0),
            "at exact 09:00 IST open must return 0"
        );
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(mon, 12, 30, 0)),
            Some(0),
            "mid-session must return 0 instead of skipping to tomorrow"
        );
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(mon, 15, 59, 59)),
            Some(0),
            "just before 16:00 IST must return 0"
        );
        // At 16:00:00 IST, market is closed -> sleep until Tue 09:00 IST (17h).
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(mon, 16, 0, 0)),
            Some(17 * 3_600)
        );
    }

    #[test]
    fn test_secs_until_next_market_open_exhausted_lookahead_returns_none() {
        let start = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap(); // Monday
        let mut holidays = Vec::new();
        for i in 0..=15 {
            let d = start + chrono::Duration::days(i);
            if d.weekday() != Weekday::Sat && d.weekday() != Weekday::Sun {
                holidays.push(NseHolidayEntry {
                    date: d.format("%Y-%m-%d").to_string(),
                    name: format!("Holiday {i}"),
                });
            }
        }
        let mut config = make_test_config();
        config.nse_holidays = holidays;
        config.muhurat_trading_dates.clear();
        let cal = TradingCalendar::from_config(&config).unwrap();
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(start, 16, 0, 0)),
            None,
            "exhausted 14-day lookahead must return None rather than a non-trading day"
        );
    }

    #[test]
    fn test_is_muhurat_trading_day_matches_configured_dates() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let diwali = NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
        let regular = NaiveDate::from_ymd_opt(2026, 4, 6).unwrap();
        assert!(cal.is_muhurat_trading_day(diwali));
        assert!(!cal.is_muhurat_trading_day(regular));
    }

    #[test]
    fn test_is_mock_trading_day_matches_configured_saturdays() {
        let config = make_test_config();
        let cal = TradingCalendar::from_config(&config).unwrap();
        let mock_sat = NaiveDate::from_ymd_opt(2026, 1, 3).unwrap();
        let other_sat = NaiveDate::from_ymd_opt(2026, 1, 10).unwrap();
        assert!(cal.is_mock_trading_day(mock_sat));
        assert!(!cal.is_mock_trading_day(other_sat));
    }

    #[test]
    fn test_secs_until_next_market_open_weekday_pre_0900_and_evening_muhurat() {
        let mut config = make_test_config();
        config.muhurat_trading_dates = vec![
            // Regular Wednesday 2026-11-18 with a pre-09:00 Muhurat window.
            MuhuratTradingEntry {
                date: "2026-11-18".to_string(),
                name: "Early Weekday Muhurat".to_string(),
                session_start_ist: "07:30".to_string(),
                session_end_ist: "08:30".to_string(),
            },
            // Regular Thursday 2026-11-19 with an evening Muhurat window.
            MuhuratTradingEntry {
                date: "2026-11-19".to_string(),
                name: "Evening Weekday Muhurat".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:15".to_string(),
            },
        ];
        let cal = TradingCalendar::from_config(&config).unwrap();
        let tue = NaiveDate::from_ymd_opt(2026, 11, 17).unwrap();
        let wed = NaiveDate::from_ymd_opt(2026, 11, 18).unwrap();
        let thu = NaiveDate::from_ymd_opt(2026, 11, 19).unwrap();

        // Lookahead from Tue 16:00 IST -> wakes Wed 07:30 Muhurat (15h30m), not 09:00!
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(tue, 16, 0, 0)),
            Some(15 * 3_600 + 30 * 60)
        );
        // Same-day pre-09:00 Muhurat on regular Wed:
        // 07:00 -> 1_800s (07:30), 07:30 -> 0s, 08:30 -> 1_800s (09:00 regular open).
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(wed, 7, 0, 0)),
            Some(30 * 60)
        );
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(wed, 7, 30, 0)),
            Some(0)
        );
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(wed, 8, 30, 0)),
            Some(30 * 60)
        );
        // Lookahead from Wed 16:00 IST -> wakes Thu 09:00 regular open (17h), not 18:00!
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(wed, 16, 0, 0)),
            Some(17 * 3_600)
        );
        // Same-day evening Muhurat on regular Thu:
        // 08:00 -> 3_600s (09:00), 16:00 -> 7_200s (18:00), 18:30 -> 0s, 19:15 -> Fri 09:00.
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(thu, 8, 0, 0)),
            Some(3_600)
        );
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(thu, 16, 0, 0)),
            Some(2 * 3_600)
        );
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(thu, 18, 30, 0)),
            Some(0)
        );
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(thu, 19, 15, 0)),
            Some(13 * 3_600 + 45 * 60)
        );
        // Extreme timestamps cleanly return None without overflow.
        assert_eq!(cal.secs_until_next_market_open(i64::MAX), None);
        assert_eq!(cal.secs_until_next_market_open(i64::MIN), None);
    }

    #[test]
    fn test_coverage_start_date_bounds() {
        // Empty holiday list -> None even if Muhurat/mock entries are present.
        let mut empty_cfg = make_test_config();
        empty_cfg.nse_holidays.clear();
        let empty_cal = TradingCalendar::from_config(&empty_cfg).unwrap();
        assert_eq!(empty_cal.coverage_start_date(), None);

        // Single-year 2026 config -> 2026-01-01.
        let cal_2026 = TradingCalendar::from_config(&make_test_config()).unwrap();
        assert_eq!(cal_2026.coverage_start_date(), Some(ymd(2026, 1, 1)));

        // Multi-year unsorted holidays -> Jan 1 of earliest year, Dec 31 of latest.
        let mut multi_cfg = make_test_config();
        multi_cfg.nse_holidays = vec![
            NseHolidayEntry {
                date: "2027-01-26".to_string(),
                name: "Republic Day 2027".to_string(),
            },
            NseHolidayEntry {
                date: "2025-10-21".to_string(),
                name: "Diwali 2025".to_string(),
            },
        ];
        let multi_cal = TradingCalendar::from_config(&multi_cfg).unwrap();
        assert_eq!(multi_cal.coverage_start_date(), Some(ymd(2025, 1, 1)));
        assert_eq!(multi_cal.coverage_end_date(), Some(ymd(2027, 12, 31)));
    }

    #[test]
    fn test_covers_year_range_bounds() {
        // Empty holiday calendar returns false (hits None guard on line 391).
        let mut empty_cfg = make_test_config();
        empty_cfg.nse_holidays.clear();
        let empty_cal = TradingCalendar::from_config(&empty_cfg).unwrap();
        assert!(!empty_cal.covers_year_range(ymd(2026, 1, 1), ymd(2026, 12, 31)));

        // Single-year 2026 calendar bounds and inverted range.
        let cal_2026 = TradingCalendar::from_config(&make_test_config()).unwrap();
        assert!(cal_2026.covers_year_range(ymd(2026, 1, 1), ymd(2026, 12, 31)));
        assert!(cal_2026.covers_year_range(ymd(2026, 6, 15), ymd(2026, 6, 15)));
        assert!(!cal_2026.covers_year_range(ymd(2026, 6, 16), ymd(2026, 6, 15)));
        assert!(!cal_2026.covers_year_range(ymd(2025, 12, 31), ymd(2026, 1, 1)));
        assert!(!cal_2026.covers_year_range(ymd(2026, 12, 31), ymd(2027, 1, 1)));

        // Discontiguous years (2025 and 2027, gap in 2026): spanning the gap fails.
        let mut gap_cfg = make_test_config();
        gap_cfg.nse_holidays = vec![
            NseHolidayEntry {
                date: "2025-10-21".to_string(),
                name: "Diwali 2025".to_string(),
            },
            NseHolidayEntry {
                date: "2027-01-26".to_string(),
                name: "Republic Day 2027".to_string(),
            },
        ];
        let gap_cal = TradingCalendar::from_config(&gap_cfg).unwrap();
        assert!(gap_cal.covers_year_range(ymd(2025, 1, 1), ymd(2025, 12, 31)));
        assert!(gap_cal.covers_year_range(ymd(2027, 1, 1), ymd(2027, 12, 31)));
        assert!(!gap_cal.covers_year_range(ymd(2025, 1, 1), ymd(2027, 12, 31)));
        assert!(!gap_cal.covers_year_range(ymd(2026, 1, 1), ymd(2026, 12, 31)));

        // Filling the 2026 gap makes the full 2025..=2027 range covered.
        gap_cfg.nse_holidays.push(NseHolidayEntry {
            date: "2026-01-26".to_string(),
            name: "Republic Day 2026".to_string(),
        });
        let full_cal = TradingCalendar::from_config(&gap_cfg).unwrap();
        assert!(full_cal.covers_year_range(ymd(2025, 1, 1), ymd(2027, 12, 31)));
    }

    #[test]
    fn test_wave44_stray_future_holiday_does_not_extend_coverage_end_date() {
        let mut cfg = make_test_config();
        // Populate a full 2026 annual circular (>= 10 weekday holidays).
        cfg.nse_holidays = [
            "2026-01-26",
            "2026-03-03",
            "2026-03-26",
            "2026-03-31",
            "2026-04-03",
            "2026-04-14",
            "2026-05-01",
            "2026-05-28",
            "2026-06-26",
            "2026-09-14",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, d)| NseHolidayEntry {
            date: d.to_string(),
            name: format!("2026 Holiday {i}"),
        })
        .collect();

        // Adding a single stray holiday in 2027 must NOT extend coverage_end_date
        // past 2026-12-31, while still marking 2027-01-26 itself as a holiday.
        cfg.nse_holidays.push(NseHolidayEntry {
            date: "2027-01-26".to_string(),
            name: "Stray Republic Day 2027".to_string(),
        });
        let cal_stray = TradingCalendar::from_config(&cfg).unwrap();
        assert_eq!(cal_stray.coverage_end_date(), Some(ymd(2026, 12, 31)));
        assert!(cal_stray.covers_year(ymd(2026, 6, 1)));
        assert!(!cal_stray.covers_year(ymd(2027, 6, 1)));
        assert!(cal_stray.is_holiday(ymd(2027, 1, 26)));

        // At 9 holidays in 2027 (one below the >= 10 full-year floor), coverage
        // MUST STILL remain at 2026-12-31.
        for (i, d) in [
            "2027-03-10",
            "2027-03-22",
            "2027-03-26",
            "2027-04-14",
            "2027-04-15",
            "2027-04-19",
            "2027-05-17",
            "2027-06-16",
        ]
        .into_iter()
        .enumerate()
        {
            cfg.nse_holidays.push(NseHolidayEntry {
                date: d.to_string(),
                name: format!("2027 Holiday {i}"),
            });
        }
        let cal_nine = TradingCalendar::from_config(&cfg).unwrap();
        assert_eq!(cal_nine.coverage_end_date(), Some(ymd(2026, 12, 31)));
        assert!(!cal_nine.covers_year(ymd(2027, 6, 1)));

        // Adding the 10th holiday reaches the >= 10 full-year floor and extends
        // coverage to 2027-12-31.
        cfg.nse_holidays.push(NseHolidayEntry {
            date: "2027-10-29".to_string(),
            name: "2027 Holiday 9".to_string(),
        });
        let cal_full = TradingCalendar::from_config(&cfg).unwrap();
        assert_eq!(cal_full.coverage_end_date(), Some(ymd(2027, 12, 31)));
        assert!(cal_full.covers_year(ymd(2027, 6, 1)));
        assert!(cal_full.covers_year_range(ymd(2026, 1, 1), ymd(2027, 12, 31)));
    }

    #[test]
    fn test_wave45_secs_until_next_market_open_shortened_weekday_parity() {
        let mut cfg = make_test_config();
        cfg.muhurat_trading_dates = vec![
            // Shortened Friday: 10:00-13:00 IST replaces ordinary 09:00-16:00.
            MuhuratTradingEntry {
                date: "2026-06-19".to_string(),
                name: "Shortened Friday".to_string(),
                session_start_ist: "10:00".to_string(),
                session_end_ist: "13:00".to_string(),
            },
            // Dual-session Wednesday: keeps ordinary 09:00-16:00 PLUS 18:00-19:00.
            MuhuratTradingEntry {
                date: "2026-06-17".to_string(),
                name: "Dual-Session Wednesday".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:00".to_string(),
            },
        ];
        let cal = TradingCalendar::from_config(&cfg).unwrap();
        let ist_unix = |y, m, d, h, min, s| {
            NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(h, min, s)
                .unwrap()
                .and_utc()
                .timestamp()
                - i64::from(IST_UTC_OFFSET_SECONDS)
        };

        // Thursday 17:00 IST lookahead wakes at Friday 10:00 IST (NOT 09:00 IST).
        let thu_1700 = ist_unix(2026, 6, 18, 17, 0, 0);
        let fri_1000 = ist_unix(2026, 6, 19, 10, 0, 0);
        assert_eq!(
            cal.secs_until_next_market_open(thu_1700),
            Some(u64::try_from(fri_1000 - thu_1700).unwrap())
        );

        // Friday 09:15 IST (before shortened 10:00 open): sleeps 45 min, NOT 0.
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 6, 19, 9, 15, 0)),
            Some(45 * 60)
        );
        // Friday 11:00 IST (inside shortened 10:00-13:00): open now (0).
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 6, 19, 11, 0, 0)),
            Some(0)
        );
        // Friday 14:00 IST (past 13:00 close, inside old 09:00-16:00): sleeps until Monday 09:00.
        let fri_1400 = ist_unix(2026, 6, 19, 14, 0, 0);
        let mon_0900 = ist_unix(2026, 6, 22, 9, 0, 0);
        assert_eq!(
            cal.secs_until_next_market_open(fri_1400),
            Some(u64::try_from(mon_0900 - fri_1400).unwrap())
        );

        // Dual-session Wednesday still treats 14:00 as open and 17:00 as waking at 18:00.
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 6, 17, 14, 0, 0)),
            Some(0)
        );
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 6, 17, 17, 0, 0)),
            Some(3600)
        );
    }

    #[test]
    fn test_wave49_naive_date_max_boundary_in_count_and_next_trading_day() {
        let mut cal = TradingCalendar::from_config(&make_test_config()).unwrap();
        let prev = NaiveDate::MAX.pred_opt().expect("pred of NaiveDate::MAX");

        // count_trading_days at NaiveDate::MAX: from == MAX returns 0; (MAX - 1, MAX]
        // reaches candidate.succ_opt() == None cleanly and breaks without panicking.
        assert_eq!(cal.count_trading_days(NaiveDate::MAX, NaiveDate::MAX), 0);
        let expected_max = u32::from(cal.is_trading_day(NaiveDate::MAX));
        assert_eq!(cal.count_trading_days(prev, NaiveDate::MAX), expected_max);

        // Mark NaiveDate::MAX closed so next_trading_day hits `candidate.succ_opt() => None`
        // and returns the original `from` date cleanly without panicking.
        cal.holidays.insert(NaiveDate::MAX);
        assert!(!cal.is_trading_day(NaiveDate::MAX));
        assert_eq!(cal.next_trading_day(NaiveDate::MAX), NaiveDate::MAX);
        assert_eq!(cal.next_trading_day(prev), prev);
    }

    #[test]
    fn test_wave50_covers_year_range_and_open_boundary_seconds() {
        let mut cfg = make_test_config();
        cfg.nse_holidays = vec![crate::config::NseHolidayEntry {
            date: "2026-05-01".to_owned(),
            name: "Maharashtra Day".to_owned(),
        }];
        cfg.muhurat_trading_dates = vec![crate::config::MuhuratTradingEntry {
            date: "2026-11-08".to_owned(),
            name: "Diwali Muhurat".to_owned(),
            session_start_ist: "18:00".to_owned(),
            session_end_ist: "19:00".to_owned(),
        }];
        let cal = TradingCalendar::from_config(&cfg).expect("calendar");

        let d = |y: i32, m: u32, day: u32| NaiveDate::from_ymd_opt(y, m, day).expect("date");
        assert!(cal.covers_year_range(d(2026, 1, 1), d(2026, 12, 31)));
        assert!(!cal.covers_year_range(d(2025, 12, 31), d(2026, 6, 1)));
        assert!(!cal.covers_year_range(d(2026, 6, 1), d(2027, 1, 1)));
        assert!(!cal.covers_year_range(d(2026, 6, 2), d(2026, 6, 1)));

        let ist_unix = |y: i32, m: u32, day: u32, hh: u32, mm: u32, ss: u32| -> i64 {
            d(y, m, day)
                .and_hms_opt(hh, mm, ss)
                .expect("hms")
                .and_utc()
                .timestamp()
                - i64::from(IST_UTC_OFFSET_SECONDS)
        };
        // Regular trading day 2026-05-13 exact 08:59:59 vs 09:00:00.
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 5, 13, 8, 59, 59)),
            Some(1)
        );
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 5, 13, 9, 0, 0)),
            Some(0)
        );
        // Muhurat day 2026-11-08 exact 17:59:59 vs 18:00:00.
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 11, 8, 17, 59, 59)),
            Some(1)
        );
        assert_eq!(
            cal.secs_until_next_market_open(ist_unix(2026, 11, 8, 18, 0, 0)),
            Some(0)
        );
    }
}
