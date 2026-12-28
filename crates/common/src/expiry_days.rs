//! Which expiry is which, and how many trading days are left: one answer.
//!
//! The dates always come from the exchange's own daily contract file. A
//! weekday rule never replaces a listed date; it is only used to say WHY a
//! listed date is not on the usual weekday ([`expiry_shift`]) and to notice a
//! month-end date that looks wrong ([`monthly_by_calendar`]).
//!
//! | Question | Answer |
//! |---|---|
//! | the current expiry | [`ListedExpiries::current`] |
//! | the one after it | [`ListedExpiries::next_after`] |
//! | the month's last one | [`ListedExpiries::is_monthly`], [`ListedExpiries::monthly_from`] |
//! | trading days left | [`sessions_left`] |
//! | moved by a holiday? | [`expiry_shift`] |
//!
//! Nothing here is fixed per name: the usual weekday is read from the listed
//! dates themselves ([`ListedExpiries::usual_weekday`]).
//!
//! # Compared with brutex (commit 4bbd37d, `crates/costs/src/expiry.rs`)
//!
//! Its weekday sums are the same here ([`next_weekday_on_or_after`],
//! [`last_weekday_of_month`]; its dated examples are in the tests). It knows
//! two indices by a typed table and says itself that it does not know
//! holidays; here the exchange's list covers every name and the trading
//! calendar supplies the holidays. `costs` cannot be a dependency (it needs
//! Rust 1.97), so its examples are copied by value.
//!
//! # Cost
//!
//! Cold: once a day or once a minute off the price path, never per tick.
//! Building a list is O(rows log dates); every question is O(dates), a few
//! dozen, and a day count is O(days) up to the expiry.

use std::collections::BTreeMap;
use std::ops::Bound;

use chrono::{Datelike, Days, NaiveDate, Weekday};

use crate::contract_clock::DerivativeKind;
use crate::trading_calendar::TradingCalendar;

/// Option legs an expiry must list before it counts as a real chain: two
/// strikes, both legs. A date with fewer is a stray row, and taking it as the
/// current expiry would lose the real one.
pub const MIN_LEGS_FOR_A_REAL_EXPIRY: usize = 4;

/// `YYYYMMDD` as a date; `None` for anything that is not one. O(1).
#[must_use]
pub fn date_of_ymd(ymd: u32) -> Option<NaiveDate> {
    let year = i32::try_from(ymd / 10_000).ok().filter(|y| *y >= 2000)?;
    NaiveDate::from_ymd_opt(year, ymd / 100 % 100, ymd % 100)
}

/// The expiry dates the exchange lists for one underlying, `YYYYMMDD`, each
/// with how many contracts it lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListedExpiries {
    legs: BTreeMap<u32, usize>,
}

impl FromIterator<u32> for ListedExpiries {
    /// One entry per listed contract.
    fn from_iter<I: IntoIterator<Item = u32>>(contracts: I) -> Self {
        let mut out = Self::default();
        contracts.into_iter().for_each(|e| out.add(e));
        out
    }
}

impl ListedExpiries {
    /// Counts one listed contract.
    pub fn add(&mut self, expiry_ymd: u32) {
        *self.legs.entry(expiry_ymd).or_insert(0) += 1;
    }

    /// The first date from `start` on with a real chain, and how many thinner
    /// dates were passed over.
    fn first_real(&self, start: Bound<u32>) -> (Option<u32>, usize) {
        let mut skipped = 0;
        for (&expiry, &legs) in self.legs.range((start, Bound::Unbounded)) {
            if legs >= MIN_LEGS_FOR_A_REAL_EXPIRY {
                return (Some(expiry), skipped);
            }
            skipped += 1;
        }
        (None, skipped)
    }

    /// The expiry to follow on `today_ymd`, and how many thin dates before it
    /// were passed over.
    ///
    /// An index keeps its nearest expiry, today included. A SHARE moves to the
    /// next one on its own expiry day (owner, 2026-12-24, scope lock "STOCK
    /// OPTIONS ROLL TO THE NEXT EXPIRY ON THEIR EXPIRY DAY"), and stays on
    /// today's only when no later one has a real chain.
    #[must_use]
    pub fn current(&self, today_ymd: u32, kind: DerivativeKind) -> (Option<u32>, usize) {
        let nearest = || self.first_real(Bound::Included(today_ymd));
        match kind {
            DerivativeKind::Index => nearest(),
            DerivativeKind::Stock => match self.first_real(Bound::Excluded(today_ymd)) {
                (Some(expiry), skipped) => (Some(expiry), skipped),
                (None, _) => nearest(),
            },
        }
    }

    /// The next expiry with a real chain after `expiry_ymd`.
    #[must_use]
    pub fn next_after(&self, expiry_ymd: u32) -> Option<u32> {
        self.first_real(Bound::Excluded(expiry_ymd)).0
    }

    /// Whether `expiry_ymd` is the last expiry of its calendar month: the
    /// last one with a real chain, or the last one listed when none has
    /// (a future lists one contract a month). A date that is not on the list
    /// is not monthly.
    #[must_use]
    pub fn is_monthly(&self, expiry_ymd: u32) -> bool {
        let month = expiry_ymd / 100 * 100;
        let mut days = self.legs.range(month..=month.saturating_add(99)).rev();
        let last = days
            .clone()
            .find(|(_, legs)| **legs >= MIN_LEGS_FOR_A_REAL_EXPIRY)
            .or_else(|| days.next());
        last.is_some_and(|(day, _)| *day == expiry_ymd)
    }

    /// The first monthly expiry with a real chain on or after `from_ymd`.
    #[must_use]
    pub fn monthly_from(&self, from_ymd: u32) -> Option<u32> {
        self.legs
            .range(from_ymd..)
            .filter(|(_, legs)| **legs >= MIN_LEGS_FOR_A_REAL_EXPIRY)
            .map(|(day, _)| *day)
            .find(|day| self.is_monthly(*day))
    }

    /// The weekday more than half of the real expiries fall on; `None` with
    /// no such weekday. Zero-alloc O(n) stack histogram.
    #[must_use]
    pub fn usual_weekday(&self) -> Option<Weekday> {
        const WEEKDAYS: [Weekday; 7] = [
            Weekday::Mon,
            Weekday::Tue,
            Weekday::Wed,
            Weekday::Thu,
            Weekday::Fri,
            Weekday::Sat,
            Weekday::Sun,
        ];
        let mut counts = [0usize; 7];
        let mut total = 0usize;
        for (&ymd, &legs) in &self.legs {
            if legs < MIN_LEGS_FOR_A_REAL_EXPIRY {
                continue;
            }
            let Some(date) = date_of_ymd(ymd) else {
                continue;
            };
            let idx = usize::try_from(date.weekday().num_days_from_monday()).unwrap_or(0);
            if let Some(slot) = counts.get_mut(idx) {
                *slot = slot.saturating_add(1);
                total = total.saturating_add(1);
            }
        }
        counts
            .iter()
            .enumerate()
            .find(|&(_, &c)| c.saturating_mul(2) > total)
            .and_then(|(i, _)| WEEKDAYS.get(i).copied())
    }
}

/// Maximum calendar-day span `sessions_left` will walk (bounded so even an
/// extreme multi-century calendar cannot loop unboundedly; any span above
/// `2 * u16::MAX` days cannot fit a `u16` session count).
const MAX_SESSIONS_LEFT_SPAN_DAYS: i64 = 131_070;

/// Trading sessions from `today` (exclusive) to `expiry` (inclusive), 0 on or
/// after the expiry day. Muhurat dates count, as brutex counts its special
/// sessions. `None` when the holiday calendar does not cover `(today, expiry]`:
/// a weekday outside listed years is not known to be a session. O(days),
/// bounded to covered calendar years.
#[must_use]
pub fn sessions_left(
    calendar: &TradingCalendar,
    today: NaiveDate,
    expiry: NaiveDate,
) -> Option<u16> {
    if expiry <= today {
        return Some(0);
    }
    if calendar.coverage_end_date()? < expiry {
        return None;
    }
    let start = today.succ_opt()?;
    if !calendar.covers_year_range(start, expiry) {
        return None;
    }
    let span = expiry.signed_duration_since(today).num_days();
    if span > MAX_SESSIONS_LEFT_SPAN_DAYS {
        return None;
    }
    let count = start
        .iter_days()
        .take(usize::try_from(span).ok()?)
        .filter(|d| calendar.is_session_day(*d))
        .count();
    u16::try_from(count).ok()
}

/// `day` itself when it is a `weekday`, else the next one. One remainder.
#[must_use]
pub fn next_weekday_on_or_after(day: NaiveDate, weekday: Weekday) -> Option<NaiveDate> {
    let ahead = weekday.days_since(day.weekday());
    day.checked_add_days(Days::new(u64::from(ahead)))
}

/// The last `weekday` of the month `day` is in.
#[must_use]
pub fn last_weekday_of_month(day: NaiveDate, weekday: Weekday) -> Option<NaiveDate> {
    let (year, month) = match day.month() {
        12 => (day.year().checked_add(1)?, 1),
        m => (day.year(), m + 1),
    };
    let last = NaiveDate::from_ymd_opt(year, month, 1)?.pred_opt()?;
    let back = last.weekday().days_since(weekday);
    last.checked_sub_days(Days::new(u64::from(back)))
}

/// Longest run of closed days looked back over.
const MAX_CLOSED_RUN_DAYS: usize = 14;

/// `day` when the exchange trades that day, else the trading day before it:
/// where an expiry goes when a holiday takes its day. `None` outside the
/// calendar's covered years, or with no trading day in two weeks.
#[must_use]
pub fn trading_day_on_or_before(calendar: &TradingCalendar, day: NaiveDate) -> Option<NaiveDate> {
    if calendar.coverage_end_date()? < day {
        return None;
    }
    if calendar.coverage_start_date()? > day {
        return None;
    }
    std::iter::successors(Some(day), NaiveDate::pred_opt)
        .take(MAX_CLOSED_RUN_DAYS)
        .take_while(|d| calendar.covers_year(*d))
        .find(|d| calendar.is_trading_day(*d))
}

/// Where the month's last expiry falls by the weekday rule and the holiday
/// calendar, to check a listed date against. Never used in place of it.
#[must_use]
pub fn monthly_by_calendar(
    calendar: &TradingCalendar,
    in_month: NaiveDate,
    usual: Weekday,
) -> Option<NaiveDate> {
    trading_day_on_or_before(calendar, last_weekday_of_month(in_month, usual)?)
}

/// Why a listed expiry is on the day it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiryShift {
    /// The usual weekday, and a trading day.
    Usual,
    /// Moved earlier because this day is closed.
    HolidayOn(NaiveDate),
    /// Not the usual weekday and no holiday explains it, or a day our
    /// calendar has as closed. The listed date still stands.
    Unexplained,
    /// The holiday calendar does not reach that far.
    NotKnown,
}

/// Explains one listed expiry. O(1), at most a week and [`MAX_CLOSED_RUN_DAYS`].
#[must_use]
pub fn expiry_shift(calendar: &TradingCalendar, listed: NaiveDate, usual: Weekday) -> ExpiryShift {
    let Some(planned) = next_weekday_on_or_after(listed, usual) else {
        return ExpiryShift::NotKnown;
    };
    if calendar.coverage_end_date().is_none_or(|end| end < planned) {
        return ExpiryShift::NotKnown;
    }
    if !calendar.covers_year_range(listed, planned) {
        return ExpiryShift::NotKnown;
    }
    match trading_day_on_or_before(calendar, planned) {
        Some(day) if day != listed => ExpiryShift::Unexplained,
        Some(_) if planned == listed => ExpiryShift::Usual,
        Some(_) => ExpiryShift::HolidayOn(planned),
        None => ExpiryShift::Unexplained,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DerivativeKind::{Index, Stock};
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).expect("a date")
    }

    /// The calendar of the tracked `config/base.toml`.
    fn calendar() -> TradingCalendar {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        let config: crate::config::ApplicationConfig = Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("config/base.toml must parse");
        TradingCalendar::from_config(&config.trading).expect("calendar")
    }

    /// `(date, contracts)` pairs as one list.
    fn listed(dates: &[(u32, usize)]) -> ListedExpiries {
        dates
            .iter()
            .flat_map(|&(e, n)| std::iter::repeat_n(e, n))
            .collect()
    }

    #[test]
    fn test_date_of_ymd_refuses_what_is_not_a_date() {
        assert_eq!(date_of_ymd(20_261_229), Some(d(2026, 12, 29)));
        for bad in [0, 20_261_301, 20_260_230, 260_101, u32::MAX] {
            assert_eq!(date_of_ymd(bad), None, "{bad}");
        }
    }

    #[test]
    fn test_current_and_next_after_index_keeps_today_and_share_rolls() {
        let l = listed(&[(20_261_229, 8), (20_270_125, 8)]);
        for (day, kind, want) in [
            (20_261_224, Index, 20_261_229),
            (20_261_224, Stock, 20_261_229),
            (20_261_229, Index, 20_261_229),
            (20_261_229, Stock, 20_270_125),
            (20_261_230, Index, 20_270_125),
            // Nothing later is listed: today's is better than nothing.
            (20_270_125, Stock, 20_270_125),
        ] {
            assert_eq!(l.current(day, kind), (Some(want), 0), "{day} {kind:?}");
        }
        assert_eq!(l.current(20_270_126, Index), (None, 0));
        assert_eq!(l.next_after(20_261_229), Some(20_270_125));
        assert_eq!(l.next_after(20_270_125), None);
    }

    #[test]
    fn test_current_passes_over_a_stray_thin_date_and_counts_it() {
        let l = listed(&[(20_261_225, 3), (20_261_229, 4)]);
        assert_eq!(l.current(20_261_224, Index), (Some(20_261_229), 1));
        assert_eq!(
            listed(&[(20_261_225, 3)]).current(20_261_224, Stock),
            (None, 1)
        );
        assert_eq!(
            ListedExpiries::default().current(20_261_224, Index),
            (None, 0)
        );
    }

    #[test]
    fn test_is_monthly_and_monthly_from() {
        let l = listed(&[
            (20_261_229, 8),
            (20_270_105, 8),
            (20_270_112, 8),
            (20_270_125, 8),
            (20_270_128, 1),
        ]);
        assert!(l.is_monthly(20_261_229));
        assert!(!l.is_monthly(20_270_105));
        assert!(
            l.is_monthly(20_270_125),
            "a stray later row does not take it"
        );
        assert!(!l.is_monthly(20_270_128));
        assert!(!l.is_monthly(20_270_129), "not listed");
        assert_eq!(l.monthly_from(20_261_224), Some(20_261_229));
        assert_eq!(l.monthly_from(20_261_230), Some(20_270_125));
        assert_eq!(l.monthly_from(20_270_126), None);
        // Futures list one contract a month.
        let futures = listed(&[(20_261_229, 1), (20_270_125, 1)]);
        assert!(futures.is_monthly(20_261_229) && futures.is_monthly(20_270_125));
    }

    #[test]
    fn test_sessions_left_skips_holidays_and_is_unknown_past_the_calendar() {
        let c = calendar();
        let today = d(2026, 12, 24);
        for (expiry, want) in [
            (d(2026, 12, 23), Some(0)),
            (today, Some(0)),
            (d(2026, 12, 25), Some(0)), // Christmas
            (d(2026, 12, 28), Some(1)),
            (d(2026, 12, 29), Some(2)),
        ] {
            assert_eq!(sessions_left(&c, today, expiry), want, "{expiry}");
        }
        let end = c.coverage_end_date().expect("listed years");
        assert!(sessions_left(&c, today, end).is_some());
        let next = end.succ_opt().expect("next day");
        assert_eq!(sessions_left(&c, today, next), None);
    }

    /// brutex's own dated examples (`crates/costs/src/expiry.rs`, commit
    /// 4bbd37d): `next_weekly_expiry` and `next_monthly_expiry`.
    #[test]
    fn test_next_weekday_on_or_after_and_last_weekday_of_month_match_brutex() {
        use Weekday::{Thu, Tue, Wed};
        for (on, weekday, want) in [
            (d(2025, 9, 1), Thu, d(2025, 9, 4)),
            (d(2025, 9, 2), Tue, d(2025, 9, 2)),
            (d(2024, 6, 3), Thu, d(2024, 6, 6)),
            (d(2024, 6, 3), Wed, d(2024, 6, 5)),
        ] {
            assert_eq!(next_weekday_on_or_after(on, weekday), Some(want), "{on}");
        }
        for (on, weekday, want) in [
            (d(2024, 12, 25), Wed, d(2024, 12, 25)),
            (d(2025, 1, 15), Thu, d(2025, 1, 30)),
            (d(2024, 3, 1), Thu, d(2024, 3, 28)),
            (d(2024, 3, 1), Wed, d(2024, 3, 27)),
            (d(2025, 9, 15), Tue, d(2025, 9, 30)),
        ] {
            assert_eq!(last_weekday_of_month(on, weekday), Some(want), "{on}");
        }
    }

    /// The last day a date can hold: no answer, never a wrong one or a panic.
    #[test]
    fn test_the_end_of_time_is_not_known() {
        let (c, end) = (calendar(), NaiveDate::MAX);
        let other = end.weekday().pred();
        assert_eq!(expiry_shift(&c, end, other), ExpiryShift::NotKnown);
        assert_eq!(last_weekday_of_month(end, other), None);
        assert_eq!(monthly_by_calendar(&c, end, other), None);
    }

    /// The last Tuesday of January 2027 is Republic Day, so the listed expiry
    /// is Monday the 25th. brutex's table would still say the 26th: it says
    /// itself that it knows no holidays.
    #[test]
    fn test_expiry_shift_names_the_holiday_that_moved_it() {
        let c = calendar();
        let tue = Weekday::Tue;
        let shift = |day| expiry_shift(&c, day, tue);
        assert_eq!(shift(d(2026, 12, 29)), ExpiryShift::Usual);
        assert_eq!(
            shift(d(2027, 1, 25)),
            ExpiryShift::HolidayOn(d(2027, 1, 26))
        );
        assert_eq!(
            shift(d(2027, 1, 26)),
            ExpiryShift::Unexplained,
            "a closed day"
        );
        assert_eq!(
            shift(d(2026, 12, 30)),
            ExpiryShift::Unexplained,
            "a Wednesday"
        );
        let end = c.coverage_end_date().expect("listed years");
        assert_eq!(shift(end), ExpiryShift::NotKnown);
    }

    #[test]
    fn test_monthly_by_calendar_and_trading_day_on_or_before_step_over_closed_days() {
        let c = calendar();
        let end = c.coverage_end_date().expect("listed years");
        assert_eq!(
            monthly_by_calendar(&c, d(2027, 1, 5), Weekday::Tue),
            Some(d(2027, 1, 25))
        );
        assert_eq!(
            trading_day_on_or_before(&c, d(2026, 12, 27)),
            Some(d(2026, 12, 24)),
            "Sunday, Saturday and Christmas are closed"
        );
        assert_eq!(
            trading_day_on_or_before(&c, end.succ_opt().expect("day")),
            None
        );
    }

    #[test]
    fn test_usual_weekday_needs_a_majority_of_real_dates() {
        let l = listed(&[(20_261_229, 8), (20_270_125, 8), (20_270_223, 8)]);
        assert_eq!(l.usual_weekday(), Some(Weekday::Tue));
        assert_eq!(
            listed(&[(20_261_229, 8), (20_270_125, 8)]).usual_weekday(),
            None
        );
        assert_eq!(listed(&[(20_261_229, 1)]).usual_weekday(), None);
    }

    /// The two functions `dhan_contract_universe` used before this module,
    /// word for word but for the row type: which contracts we listen to must
    /// not move.
    fn old_nearest(expiries: &[u32]) -> (Option<u32>, usize) {
        let mut legs: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
        for e in expiries {
            *legs.entry(*e).or_insert(0) += 1;
        }
        let mut dates: Vec<u32> = legs.keys().copied().collect();
        dates.sort_unstable();
        let mut skipped = 0usize;
        for e in dates {
            if legs.get(&e).copied().unwrap_or(0) >= MIN_LEGS_FOR_A_REAL_EXPIRY {
                return (Some(e), skipped);
            }
            skipped += 1;
        }
        (None, skipped)
    }

    fn old_current_stock(expiries: &[u32], today: u32) -> (Option<u32>, usize) {
        let later: Vec<u32> = expiries.iter().copied().filter(|e| *e > today).collect();
        match old_nearest(&later) {
            (Some(expiry), skipped) => (Some(expiry), skipped),
            (None, _) => old_nearest(expiries),
        }
    }

    proptest! {
        /// The selector only ever passes rows on or after today.
        #[test]
        fn proptest_current_is_what_the_selector_answered_before(
            expiries in proptest::collection::vec(20_261_224u32..20_261_232, 0..60),
        ) {
            let today = 20_261_224;
            let l: ListedExpiries = expiries.iter().copied().collect();
            prop_assert_eq!(l.current(today, Index), old_nearest(&expiries));
            prop_assert_eq!(l.current(today, Stock), old_current_stock(&expiries, today));
        }

        /// Any numbers at all: no panic, and every answer is on the list.
        #[test]
        fn proptest_listed_answers_come_from_the_list(
            expiries in proptest::collection::vec(any::<u32>(), 0..40), at in any::<u32>(),
        ) {
            let l: ListedExpiries = expiries.iter().copied().collect();
            for answer in [l.current(at, Index).0, l.current(at, Stock).0,
                           l.next_after(at), l.monthly_from(at)] {
                prop_assert!(answer.is_none_or(|e| expiries.contains(&e)));
            }
            prop_assert!(!l.is_monthly(at) || expiries.contains(&at));
        }
    }

    #[test]
    fn test_wave42_expiry_days_lower_bound_and_o1_usual_weekday() {
        let c = calendar();
        let start = c.coverage_start_date().expect("covered start");
        let end = c.coverage_end_date().expect("covered end");
        let before_start = start.pred_opt().expect("day before start");
        let after_end = end.succ_opt().expect("day after end");

        // H7 lower-bound O(1) rejection: dates predating calendar coverage
        // (including NaiveDate::MIN) return None / NotKnown cleanly in O(1)
        // instead of iterating millions of days.
        assert_eq!(sessions_left(&c, NaiveDate::MIN, end), None);
        assert_eq!(sessions_left(&c, d(1970, 1, 1), end), None);
        assert_eq!(
            sessions_left(&c, before_start.pred_opt().expect("two days before"), start),
            None
        );
        // `today == before_start` is exclusive, so `(before_start, start]` starts at `start`.
        assert!(sessions_left(&c, before_start, start).is_some());
        assert_eq!(trading_day_on_or_before(&c, before_start), None);
        assert_eq!(trading_day_on_or_before(&c, NaiveDate::MIN), None);
        assert_eq!(
            expiry_shift(&c, before_start, Weekday::Tue),
            ExpiryShift::NotKnown
        );
        assert_eq!(
            expiry_shift(&c, NaiveDate::MIN, Weekday::Tue),
            ExpiryShift::NotKnown
        );

        // Kill live mutation run 51698602121 mutant #1 (expiry_days.rs:209 `<` vs `<=`
        // in `trading_day_on_or_before`): at exact `day == coverage_end_date()`,
        // `<` is false so a valid trading day is returned, whereas `<=` returns None.
        let on_end = trading_day_on_or_before(&c, end);
        assert!(
            on_end.is_some(),
            "exact coverage_end_date ({end}) must be covered, not rejected as past end"
        );
        if c.is_trading_day(end) {
            assert_eq!(on_end, Some(end));
        }
        assert_eq!(trading_day_on_or_before(&c, after_end), None);

        // Kill live mutation run 51698602121 mutant #2 (expiry_days.rs:248 `<` vs `<=`
        // in `expiry_shift`): when `planned == coverage_end_date()`, `end < planned`
        // is false so `expiry_shift` resolves (Usual on a trading end date, or
        // Unexplained if closed), NEVER `NotKnown`!
        let end_shift = expiry_shift(&c, end, end.weekday());
        assert_ne!(
            end_shift,
            ExpiryShift::NotKnown,
            "exact planned == coverage_end_date ({end}) must NOT return NotKnown"
        );
        if c.is_trading_day(end) {
            assert_eq!(end_shift, ExpiryShift::Usual);
        }
        assert_eq!(
            expiry_shift(&c, after_end, after_end.weekday()),
            ExpiryShift::NotKnown
        );

        // Zero-alloc O(n) stack-histogram `usual_weekday` across every weekday,
        // strict-majority boundary (50% tie -> None, >50% -> Some), and thin dates ignored.
        let tie = listed(&[(20_261_229, 8), (20_261_230, 8)]); // Tue + Wed = 1/2 each
        assert_eq!(tie.usual_weekday(), None);
        let majority = listed(&[
            (20_261_228, 3), // thin Mon, ignored
            (20_261_229, 8), // Tue
            (20_270_105, 8), // Tue
            (20_261_230, 8), // Wed
            (99_999_999, 8), // invalid ymd, ignored
        ]);
        assert_eq!(majority.usual_weekday(), Some(Weekday::Tue));
        assert_eq!(ListedExpiries::default().usual_weekday(), None);
    }

    #[test]
    fn test_wave49_expiry_shift_unexplained_when_no_prior_trading_day() {
        use crate::config::{NseHolidayEntry, TradingConfig};

        // 2026-only calendar where 2026-01-01 (Thursday) is a holiday:
        // listed = planned = 2026-01-01 is within covered year 2026, yet
        // trading_day_on_or_before stops at 2025-12-31 (uncovered) -> None -> Unexplained.
        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "15:30:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: "2026-01-01".to_owned(),
                name: "New Year Holiday".to_owned(),
            }],
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&cfg).expect("calendar");
        let jan1 = d(2026, 1, 1);
        assert_eq!(trading_day_on_or_before(&cal, jan1), None);
        assert_eq!(
            expiry_shift(&cal, jan1, Weekday::Thu),
            ExpiryShift::Unexplained
        );
    }
}
