//! Today on the market calendar, and which expiry is which, for the morning
//! check.
//!
//! The day and the holidays come from `TradingCalendar`; the expiry dates
//! from today's own contract file (`crate::contract_facts`), through the one
//! shared answer in `tickvault_common::expiry_days`. No name is typed here:
//! every index and share the file lists gets the same questions.
//!
//! O(contracts) for each look, on the morning check's blocking thread.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use tickvault_common::constants::CALENDAR_COVERAGE_WARN_THRESHOLD_DAYS;
use tickvault_common::contract_clock::{DerivativeKind, close_row_on};
use tickvault_common::expiry_days::{
    ExpiryShift, ListedExpiries, date_of_ymd, expiry_shift, monthly_by_calendar, sessions_left,
};
use tickvault_common::premarket::{LineState, MorningLine};
use tickvault_common::special_days::{DayKind, SessionWindows};
use tickvault_common::trading_calendar::{TradingCalendar, is_calendar_coverage_stale};
use tickvault_common::types::ExchangeSegment;
use tickvault_core::notification::position_check::clock_12h;
use tickvault_trading::brutex_host::contract_sheet::ContractKind;

use super::Morning;
use crate::contract_facts::{ContractFactsDay, contract_facts_on};
use crate::expiry_scope_check::ymd_of;
use crate::overnight_changes::compare::is_test_name;

const DAY_TITLE: &str = "Trading day";
const EXPIRY_TITLE: &str = "Expiry days";
/// Holidays shown ahead.
const HOLIDAYS_SHOWN: usize = 4;
/// Share names written out when their dates are not the usual ones.
const NAMES_SHOWN: usize = 8;
const NO_CHAIN: &str = "no full chain listed";

/// The trading day with the holidays ahead, and the expiry days.
#[must_use]
pub fn lines(morning: &Morning) -> Vec<MorningLine> {
    vec![
        trading_day_line(&morning.calendar, morning.day),
        expiry_line(
            &morning.calendar,
            morning.day,
            contract_facts_on(morning.day).as_deref(),
        ),
    ]
}

/// `Tue 29 Dec 2026`.
pub(super) fn day_text(day: NaiveDate) -> String {
    day.format("%a %d %b %Y").to_string()
}

fn ymd_text(ymd: u32) -> String {
    date_of_ymd(ymd).map_or_else(|| format!("{ymd}"), day_text)
}

fn windows_text(windows: SessionWindows) -> String {
    let (start, first_end) = windows.in_force(0);
    let mut text = format!("{} to {}", clock_12h(start), clock_12h(first_end));
    if let Some((_, again)) = windows.pause() {
        let (from, to) = windows.in_force(again);
        text.push_str(&format!(" and {} to {}", clock_12h(from), clock_12h(to)));
    }
    text
}

/// What today is, and the holidays ahead.
fn trading_day_line(calendar: &TradingCalendar, day: NaiveDate) -> MorningLine {
    let left = calendar.coverage_days_remaining(day);
    let Some(end) = calendar
        .coverage_end_date()
        .filter(|_| left.is_some_and(|d| d >= 0))
    else {
        return MorningLine::not_known(
            DAY_TITLE,
            "The holiday list does not reach today, so nobody can say whether the market is open.",
        );
    };
    let named = |date: NaiveDate| {
        calendar
            .all_entries()
            .into_iter()
            .find(|e| e.date == date)
            .map(|e| e.name)
    };
    let mut state = LineState::Good;
    let windows = calendar.special_windows(day);
    let mut special = |what: &str| {
        windows.map_or_else(
            || {
                state = LineState::NeedsLook;
                format!("{what} today. Its times are not in our list yet.")
            },
            |w| format!("{what} today, {}.", windows_text(w)),
        )
    };
    let text = match calendar.day_kind(day) {
        DayKind::Regular | DayKind::FullDay => close_row_on(ymd_of(day)).map_or_else(
            |_| "Normal trading day.".to_owned(),
            |row| {
                format!(
                    "Normal trading day. Futures and options trade until {}; an index contract \
                     on its own last day stops at {}.",
                    clock_12h(row.regular_secs_of_day),
                    clock_12h(row.expiring_index_secs_of_day)
                )
            },
        ),
        DayKind::Muhurat => special("Muhurat session only"),
        DayKind::Drill => special("Exchange drill with real, short trading"),
        DayKind::Mock => "Exchange practice session only. Prices are not real.".to_owned(),
        DayKind::CutShort => {
            state = LineState::NeedsLook;
            "Trading day the exchange cut short.".to_owned()
        }
        DayKind::Closed => match named(day).filter(|_| calendar.is_holiday(day)) {
            Some(name) => format!("Market closed today: {name}."),
            None => "Market closed today: weekend.".to_owned(),
        },
    };
    let ahead: Vec<String> = calendar
        .all_entries()
        .into_iter()
        .filter(|e| e.date > day && !e.is_mock && !e.is_muhurat)
        .take(HOLIDAYS_SHOWN)
        .map(|e| format!("Holiday: {}, {}", day_text(e.date), e.name))
        .collect();
    let mut details = Vec::with_capacity(ahead.len() + 2);
    let next = day
        .iter_days()
        .skip(1)
        .take_while(|d| *d <= end)
        .find(|d| calendar.is_session_day(*d));
    details.push(next.map_or_else(
        || "Next trading day: past the end of our holiday list.".to_owned(),
        |d| format!("Next trading day: {}", day_text(d)),
    ));
    details.extend(ahead);
    if is_calendar_coverage_stale(left, CALENDAR_COVERAGE_WARN_THRESHOLD_DAYS) {
        state = LineState::NeedsLook;
        details.push(format!(
            "Our holiday list ends on {}. Next year's list must be typed in.",
            day_text(end)
        ));
    }
    MorningLine {
        title: DAY_TITLE,
        state,
        text,
        details,
    }
}

/// `(a share?, name, segment)`: indices sort first.
pub(super) type NameKey<'a> = (bool, &'a str, u8);

pub(super) const fn is_share(kind: ContractKind) -> bool {
    match kind {
        ContractKind::IndexOption | ContractKind::IndexFuture => false,
        ContractKind::StockOption
        | ContractKind::StockFuture
        | ContractKind::CommodityOption
        | ContractKind::CommodityFuture => true,
    }
}

/// The live option expiries of every name in the day's file. Pure.
pub(super) fn option_expiries(facts: &ContractFactsDay) -> BTreeMap<NameKey<'_>, ListedExpiries> {
    let mut out: BTreeMap<NameKey<'_>, ListedExpiries> = BTreeMap::new();
    for f in facts.known_contracts() {
        if f.option.is_some() && f.expiry >= facts.day && !is_test_name(&f.underlying) {
            out.entry((is_share(f.kind), &*f.underlying, f.key.exchange_segment))
                .or_default()
                .add(ymd_of(f.expiry));
        }
    }
    out
}

pub(super) const fn derivative_kind(share: bool) -> DerivativeKind {
    if share {
        DerivativeKind::Stock
    } else {
        DerivativeKind::Index
    }
}

/// One name's dates in words, and whether anything about them looks wrong.
fn describe(
    calendar: &TradingCalendar,
    today: NaiveDate,
    share: bool,
    listed: &ListedExpiries,
) -> Option<(String, bool)> {
    let current = listed.current(ymd_of(today), derivative_kind(share)).0?;
    let date = date_of_ymd(current)?;
    let left = match sessions_left(calendar, today, date) {
        Some(0) => "ends today".to_owned(),
        Some(1) => "1 trading day left".to_owned(),
        Some(n) => format!("{n} trading days left"),
        None => "days left not known".to_owned(),
    };
    let mut text = format!("{}, {left}", day_text(date));
    // A share has already moved on while its last contract still trades.
    if date > today && listed.current(ymd_of(today), DerivativeKind::Index).0 == Some(ymd_of(today))
    {
        text.push_str(" (the one before it ends today)");
    }
    let monthly = listed.monthly_from(current);
    if monthly == Some(current) {
        text.push_str(", the last of its month");
    } else if let Some(month_end) = monthly {
        text.push_str(&format!("; the month's last is {}", ymd_text(month_end)));
    }
    if let Some(next) = listed.next_after(current) {
        text.push_str(&format!("; then {}", ymd_text(next)));
    }
    let mut odd = false;
    if let Some(usual) = listed.usual_weekday() {
        for day in [Some(current), listed.next_after(current), monthly]
            .into_iter()
            .flatten()
            .filter_map(date_of_ymd)
            .collect::<std::collections::BTreeSet<_>>()
        {
            match expiry_shift(calendar, day, usual) {
                ExpiryShift::HolidayOn(closed) => text.push_str(&format!(
                    "; {} is early because {} is a holiday",
                    day_text(day),
                    day_text(closed)
                )),
                ExpiryShift::Unexplained => {
                    odd = true;
                    text.push_str(&format!(
                        "; {} is not its usual day and no holiday explains it",
                        day_text(day)
                    ));
                }
                ExpiryShift::Usual | ExpiryShift::NotKnown => {}
            }
        }
        // The list may simply not reach the month's end: say so, never move
        // the listed date.
        if let Some(listed_end) = monthly.and_then(date_of_ymd)
            && let Some(expected) = monthly_by_calendar(calendar, listed_end, usual)
            && expected != listed_end
        {
            odd = true;
            text.push_str(&format!(
                "; by the weekday rule {}'s last would be {}",
                listed_end.format("%B"),
                day_text(expected)
            ));
        }
    }
    Some((text, odd))
}

/// The expiry days of every name in today's file: each index on its own
/// line, shares with the same dates together.
fn expiry_line(
    calendar: &TradingCalendar,
    today: NaiveDate,
    facts: Option<&ContractFactsDay>,
) -> MorningLine {
    let Some(facts) = facts else {
        return MorningLine::not_known(
            EXPIRY_TITLE,
            "Today's contract file has not been read yet.",
        );
    };
    let mut details = Vec::new();
    let mut odd_names = 0;
    let mut no_chain = 0;
    // A share listed on both exchanges has two sets of dates: never mixed.
    let mut shares: BTreeMap<(String, u8), Vec<&str>> = BTreeMap::new();
    for ((share, name, code), listed) in &option_expiries(facts) {
        match describe(calendar, today, *share, listed) {
            Some((text, odd)) => {
                odd_names += usize::from(odd);
                if *share {
                    shares.entry((text, *code)).or_default().push(name);
                } else {
                    details.push(format!("{name}: {text}"));
                }
            }
            None => {
                no_chain += 1;
                if *share {
                    shares
                        .entry((NO_CHAIN.to_owned(), *code))
                        .or_default()
                        .push(name);
                } else {
                    details.push(format!("{name}: {NO_CHAIN}"));
                }
            }
        }
    }
    let mut groups: Vec<_> = shares.into_iter().collect();
    groups.sort_by_key(|(_, names)| std::cmp::Reverse(names.len()));
    for ((text, code), names) in groups {
        let exchange = if code == ExchangeSegment::BseFno.binary_code() {
            "BSE"
        } else if code == ExchangeSegment::McxComm.binary_code() {
            "MCX"
        } else {
            "NSE"
        };
        let who = if names.len() <= NAMES_SHOWN {
            format!("{} ({exchange})", names.join(", "))
        } else {
            format!("{} {exchange} shares", names.len())
        };
        details.push(format!("{who}: {text}"));
    }
    if details.is_empty() {
        return MorningLine::not_known(EXPIRY_TITLE, "Today's contract file lists no option.");
    }
    let (state, text) = if odd_names == 0 && no_chain == 0 {
        (
            LineState::Good,
            format!(
                "Read from today's contract file ({}).",
                today.format("%d %b")
            ),
        )
    } else {
        let mut why = Vec::new();
        if odd_names > 0 {
            why.push(format!(
                "{odd_names} name(s) end on a day the weekday rule and the holiday list do not \
                 explain. The exchange's date is the one used."
            ));
        }
        if no_chain > 0 {
            why.push(format!("{no_chain} name(s) have no full chain listed."));
        }
        (LineState::NeedsLook, why.join(" "))
    };
    MorningLine {
        title: EXPIRY_TITLE,
        state,
        text,
        details,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::morning;
    use super::*;
    use crate::contract_facts::build_contract_facts;
    use crate::contract_facts::tests::{calendar, day, option};

    #[test]
    fn test_trading_day_line_says_what_today_is() {
        let c = calendar();
        let normal = trading_day_line(&c, day(2026, 12, 24));
        assert_eq!(normal.state, LineState::Good);
        assert!(normal.text.contains("until 3:45 PM"), "{}", normal.text);
        assert!(normal.text.contains("stops at 3:30 PM"));
        assert_eq!(normal.details[0], "Next trading day: Mon 28 Dec 2026");
        assert_eq!(normal.details[1], "Holiday: Fri 25 Dec 2026, Christmas");
        let text = |d| trading_day_line(&c, d).text;
        assert_eq!(text(day(2026, 12, 25)), "Market closed today: Christmas.");
        assert_eq!(text(day(2026, 12, 26)), "Market closed today: weekend.");
        assert_eq!(
            text(day(2026, 11, 8)),
            "Muhurat session only today, 2:05 PM to 3:40 PM."
        );
        // The 2027 session's times are not published yet.
        let diwali = trading_day_line(&c, day(2027, 10, 29));
        assert_eq!(diwali.state, LineState::NeedsLook);
        assert!(text(day(2026, 12, 5)).contains("not real"));
    }

    #[test]
    fn test_trading_day_line_never_guesses_past_the_holiday_list() {
        let c = calendar();
        let end = c.coverage_end_date().expect("listed years");
        let last = trading_day_line(&c, end);
        assert_eq!(last.state, LineState::NeedsLook);
        assert!(
            last.details
                .iter()
                .any(|d| d.starts_with("Our holiday list ends"))
        );
        let after = trading_day_line(&c, end.succ_opt().expect("day"));
        assert_eq!(after.state, LineState::NotKnown);
    }

    #[test]
    fn test_windows_text_with_and_without_a_break() {
        let one = SessionWindows::new((50_700, 56_400), None);
        assert_eq!(windows_text(one), "2:05 PM to 3:40 PM");
        let w = SessionWindows::new((33_300, 45_000), Some((36_000, 41_400)));
        assert_eq!(
            windows_text(w),
            "9:15 AM to 10:00 AM and 11:30 AM to 12:30 PM"
        );
    }

    /// Both legs of two strikes for every date.
    fn chain(
        name: &str,
        class: &str,
        dates: &[u32],
        first_id: u64,
    ) -> Vec<crate::dhan_contract_universe::ContractRow> {
        let mut id = first_id;
        let mut rows = Vec::new();
        for &e in dates {
            for strike in [100_000, 105_000] {
                for leg in ["CE", "PE"] {
                    rows.push(option(id, class, name, e, strike, leg));
                    id += 1;
                }
            }
        }
        rows
    }

    #[test]
    fn test_expiry_line_answers_each_index_and_groups_shares() {
        let today = day(2026, 12, 24);
        let mut rows = chain(
            "NIFTY",
            "OPTIDX",
            &[20_261_229, 20_270_105, 20_270_112, 20_270_125, 20_270_223],
            100,
        );
        let monthly = [20_261_229, 20_270_125, 20_270_223];
        rows.extend(chain("TCS", "OPTSTK", &monthly, 1_000));
        rows.extend(chain("SBIN", "OPTSTK", &monthly, 2_000));
        rows.extend(chain("011NSETEST", "OPTSTK", &monthly, 3_000));
        let facts = build_contract_facts(&rows, today, &calendar(), &[]);
        let line = expiry_line(&calendar(), today, Some(&facts));
        assert_eq!(line.state, LineState::Good, "{line:?}");
        assert_eq!(
            line.details,
            [
                "NIFTY: Tue 29 Dec 2026, 2 trading days left, the last of its month; \
                 then Tue 05 Jan 2027",
                "SBIN, TCS (NSE): Tue 29 Dec 2026, 2 trading days left, the last of its month; \
                 then Mon 25 Jan 2027; Mon 25 Jan 2027 is early because Tue 26 Jan 2027 is a holiday",
            ]
        );
        // On the last day a share has moved on and the index has not.
        let last = day(2026, 12, 29);
        let facts = build_contract_facts(&rows, last, &calendar(), &[]);
        let line = expiry_line(&calendar(), last, Some(&facts));
        assert!(
            line.details[0].starts_with("NIFTY: Tue 29 Dec 2026, ends today"),
            "{line:?}"
        );
        assert!(
            line.details[1].starts_with(
                "SBIN, TCS (NSE): Mon 25 Jan 2027, 19 trading days left \
                 (the one before it ends today)"
            ),
            "{line:?}"
        );
    }

    #[test]
    fn test_expiry_line_flags_an_odd_day_and_an_unread_file() {
        let today = day(2026, 12, 24);
        let rows = chain(
            "TCS",
            "OPTSTK",
            &[20_261_229, 20_270_127, 20_270_223, 20_270_330],
            1_000,
        );
        let facts = build_contract_facts(&rows, today, &calendar(), &[]);
        let line = expiry_line(&calendar(), today, Some(&facts));
        assert_eq!(line.state, LineState::NeedsLook);
        assert!(line.details[0].contains("no holiday explains it"));
        // One strike is not a chain: said, and never called OK.
        let one = chain("SBIN", "OPTSTK", &[20_261_229], 5_000);
        let facts = build_contract_facts(&one[..2], today, &calendar(), &[]);
        let line = expiry_line(&calendar(), today, Some(&facts));
        assert_eq!(line.state, LineState::NeedsLook);
        assert_eq!(line.details, ["SBIN (NSE): no full chain listed"]);
        assert_eq!(line.text, "1 name(s) have no full chain listed.");
        assert_eq!(
            expiry_line(&calendar(), today, None).state,
            LineState::NotKnown
        );
        let none = build_contract_facts(&[], today, &calendar(), &[]);
        assert_eq!(
            expiry_line(&calendar(), today, Some(&none)).state,
            LineState::NotKnown
        );
    }

    /// The two exchanges end a share's contracts on different days.
    #[test]
    fn test_expiry_line_keeps_a_share_of_both_exchanges_apart() {
        let today = day(2026, 12, 24);
        let mut rows = chain("SBIN", "OPTSTK", &[20_261_229, 20_270_125], 100);
        let mut bse = chain("SBIN", "OPTSTK", &[20_261_231, 20_270_128], 200);
        for r in &mut bse {
            r.x = "BSE".to_owned();
        }
        rows.extend(bse);
        let facts = build_contract_facts(&rows, today, &calendar(), &[]);
        let line = expiry_line(&calendar(), today, Some(&facts));
        assert_eq!(line.details.len(), 2, "{line:?}");
        assert!(line.details[0].starts_with("SBIN (BSE): Thu 31 Dec 2026"));
        assert!(line.details[1].starts_with("SBIN (NSE): Tue 29 Dec 2026"));
    }

    #[test]
    fn test_lines_name_the_day_and_the_expiries() {
        let lines = lines(&morning(day(2026, 12, 24)));
        let titles: Vec<&str> = lines.iter().map(|l| l.title).collect();
        assert_eq!(titles, [DAY_TITLE, EXPIRY_TITLE]);
    }

    #[test]
    fn test_is_share_handles_commodity_kinds() {
        assert!(!is_share(ContractKind::IndexOption));
        assert!(!is_share(ContractKind::IndexFuture));
        assert!(is_share(ContractKind::StockOption));
        assert!(is_share(ContractKind::StockFuture));
        assert!(is_share(ContractKind::CommodityOption));
        assert!(is_share(ContractKind::CommodityFuture));
    }
}
