//! The morning check: is everything a trading day needs there, and what does
//! it say? One plain line a subject, shown at `/premarket` (owner, 2026-12-24:
//! "even ban lost calendar brokerages that to oevrydya pre amrket check").
//!
//! It asks checks that already exist and repeats their answer; it builds none
//! twice. It only reports: no line blocks, sizes or changes an order, and none
//! becomes a phone message.
//!
//! From 08:50 IST it looks once a minute until 09:20, then once more an hour.
//! After a start in the middle of the day it looks each minute for the first
//! quarter of an hour, while the day's files are read again, and on a Muhurat
//! day also for 25 minutes after the session opens. What can only be
//! known after the first prices (which contracts, are prices arriving) says so
//! until 09:10. Each look runs on a blocking thread, off the price path. On a
//! day with no session only the calendar is asked.
//!
//! # Who fills what
//!
//! | File | Part |
//! |---|---|
//! | this file, `save` and the page | the frame: when, which subjects, one saved row each |
//! | `calendar` | today's session, the next holidays, how far the list reaches, expiry days |
//! | `charges_lots` | brokerage and charges, the cost of one lot, lot sizes |
//! | `ban` | the day's ban list |
//! | `contracts` | the contract file, what changed, freeze limits |
//! | `master_notes` | price steps, and whether Dhan's list is the day's own |
//! | `known_answers` | the option maths |
//! | `last_prices` | a saved price from the end of the last session |
//! | `live` | contracts we listen to, prices arriving |
//!
//! # Never green by silence
//!
//! Each subject answers
//! [`LineState::NotKnown`](tickvault_common::premarket::LineState::NotKnown)
//! when its source is missing, never "OK". A subject of [`SUBJECTS`] that gave
//! no line at all is put in as "not known" ([`in_order`]), and the page shows
//! nothing green from another day or from a check that stopped looking.

pub mod ban;
pub mod calendar;
pub mod charges_lots;
pub mod contracts;
pub mod known_answers;
mod last_prices;
pub mod live;
pub mod master_notes;
mod save;

use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::config::ApplicationConfig;
use tickvault_common::premarket::{
    LineState, MorningCheck, MorningLine, latest_morning_check, publish_morning_check,
};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::ltt_correction::ist_day_date;
use tracing::warn;

const POLL_EVERY: Duration = Duration::from_secs(POLL_EVERY_SECS);
const POLL_EVERY_SECS: u64 = 60;
const SECS_PER_DAY: i64 = 86_400;
/// 08:50 IST: the first look of the day.
const FIRST_LOOK_SECS_OF_DAY: i64 = 8 * 3_600 + 50 * 60;
/// 09:20 IST: after this one look an hour is enough.
const BUSY_UNTIL_SECS_OF_DAY: i64 = 9 * 3_600 + 20 * 60;
const QUIET_LOOK_EVERY_SECS: i64 = 3_600;
/// How long after the first look of the day every minute is still looked at:
/// a program just started has not read the day's files yet.
const SETTLING_SECS: i64 = 900;
/// How long after a special session opens every minute is looked at: ten
/// minutes until "are prices arriving" is known, and some to spare.
const SPECIAL_BUSY_SECS: i64 = 1_500;
/// Names written out in one detail line.
const NAMES_IN_A_LINE: usize = 30;

const NO_ANSWER: &str = "This check gave no answer.";

/// Every subject a session morning must answer, in the order of the page.
pub const SUBJECTS: [&str; 14] = [
    "Trading day",
    "Contract file",
    "Changed since the last session",
    "Lot sizes",
    "Price steps",
    "Expiry days",
    "Ban list",
    "Freeze limits",
    "Brokerage and charges",
    "Full cost of one lot",
    "Option maths",
    "Last session's prices",
    "Contracts we listen to",
    "Prices arriving",
];

/// What every subject may read.
#[derive(Debug, Clone)]
pub struct Morning {
    pub day: NaiveDate,
    pub now_ist_secs: i64,
    pub config: Arc<ApplicationConfig>,
    pub calendar: Arc<TradingCalendar>,
}

fn line(title: &'static str, state: LineState, text: impl Into<String>) -> MorningLine {
    MorningLine {
        title,
        state,
        text: text.into(),
        details: Vec::new(),
    }
}

/// `09:05 AM` of an IST epoch second.
fn clock(ist_secs: i64) -> String {
    chrono::DateTime::from_timestamp(ist_secs, 0)
        .map_or_else(String::new, |t| t.format("%I:%M %p").to_string())
}

fn shown(day: NaiveDate) -> String {
    day.format("%d %b %Y").to_string()
}

/// The first [`NAMES_IN_A_LINE`] names, and how many more there are.
fn some_names(names: &[&str]) -> String {
    let mut out = names
        .iter()
        .take(NAMES_IN_A_LINE)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > NAMES_IN_A_LINE {
        out.push_str(&format!(" and {} more", names.len() - NAMES_IN_A_LINE));
    }
    out
}

/// Every subject's lines but the one that asks the database.
#[must_use]
pub fn collect(morning: &Morning) -> Vec<MorningLine> {
    if !morning.calendar.is_session_day(morning.day) {
        return calendar::lines(morning);
    }
    [
        calendar::lines(morning),
        contracts::lines(morning),
        charges_lots::lines(morning),
        ban::lines(morning),
        known_answers::lines(),
        live::lines(morning),
    ]
    .concat()
}

/// The lines in the order of [`SUBJECTS`], with one "not known" line for every
/// subject that gave none. A line of no known subject comes last.
fn in_order(mut lines: Vec<MorningLine>) -> Vec<MorningLine> {
    for subject in SUBJECTS {
        if !lines.iter().any(|l| l.title == subject) {
            lines.push(MorningLine::not_known(subject, NO_ANSWER));
        }
    }
    lines.sort_by_key(|l| {
        SUBJECTS
            .iter()
            .position(|s| *s == l.title)
            .unwrap_or(SUBJECTS.len())
    });
    lines
}

/// One look at everything.
async fn look(morning: Morning) -> MorningCheck {
    let (day, at_ist_secs) = (morning.day, morning.now_ist_secs);
    let session = morning.calendar.is_session_day(day);
    let from_database = if !session {
        None
    } else if let Some(kept) = last_prices::answered(latest_morning_check().as_deref(), day) {
        Some(kept)
    } else {
        Some(last_prices::last_prices_line(&morning).await)
    };
    let mut lines = tokio::task::spawn_blocking(move || collect(&morning))
        .await
        .unwrap_or_else(|e| {
            warn!(error = %e, "morning check: this look did not finish");
            Vec::new()
        });
    lines.extend(from_database);
    MorningCheck {
        day,
        at_ist_secs,
        lines: if session { in_order(lines) } else { lines },
    }
}

/// The first and the last look of a day, IST epoch seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Looks {
    first: i64,
    last: i64,
}

/// Whether every minute counts: until 09:20, and for a while after a start.
const fn busy(now: i64, first: i64) -> bool {
    now.rem_euclid(SECS_PER_DAY) < BUSY_UNTIL_SECS_OF_DAY || now - first < SETTLING_SECS
}

/// The first 25 minutes of a Muhurat session: every minute counts then, as it
/// does up to 09:20 on a trading day.
fn special_open(calendar: &TradingCalendar, now: i64) -> bool {
    ist_day_date(now.div_euclid(SECS_PER_DAY))
        .and_then(|day| calendar.muhurat_session_secs(day))
        .is_some_and(|(start, _)| {
            (0..SPECIAL_BUSY_SECS).contains(&(now.rem_euclid(SECS_PER_DAY) - i64::from(start)))
        })
}

/// Whether today's session open (or a Muhurat evening open) has not yet
/// finished its busy-look window, so saving stays open across restarts. Pure.
pub(super) fn still_expecting_open(calendar: &TradingCalendar, day: NaiveDate, now: i64) -> bool {
    let sod = now.rem_euclid(SECS_PER_DAY);
    let until = calendar
        .muhurat_session_secs(day)
        .map_or(BUSY_UNTIL_SECS_OF_DAY, |(start, _)| {
            BUSY_UNTIL_SECS_OF_DAY.max(i64::from(start).saturating_add(SPECIAL_BUSY_SECS))
        });
    sod < until
}

/// [`next_look`], and one every minute while a special session opens. Pure.
fn look_due(now: i64, looks: Option<Looks>, opening: bool) -> Option<Looks> {
    next_look(now, looks).or_else(|| {
        let l = looks.filter(|_| opening)?;
        Some(Looks { last: now, ..l })
    })
}

/// The day's looks with one made now, or `None` when none is due. Pure.
fn next_look(now: i64, looks: Option<Looks>) -> Option<Looks> {
    if now.rem_euclid(SECS_PER_DAY) < FIRST_LOOK_SECS_OF_DAY {
        return None;
    }
    let today = |l: &Looks| l.last.div_euclid(SECS_PER_DAY) == now.div_euclid(SECS_PER_DAY);
    let Some(l) = looks.filter(today) else {
        return Some(Looks {
            first: now,
            last: now,
        });
    };
    (busy(now, l.first) || now - l.last >= QUIET_LOOK_EVERY_SECS).then_some(Looks {
        first: l.first,
        last: now,
    })
}

async fn run(config: Arc<ApplicationConfig>, calendar: Arc<TradingCalendar>) {
    let mut looks = None;
    let mut saver = save::Saver::default();
    save::register_unsaved_rows();
    loop {
        let now = crate::live_fill::wall_ist_ns().div_euclid(1_000_000_000);
        let opening = special_open(&calendar, now);
        if let Some(due) = look_due(now, looks, opening)
            && let Some(day) = ist_day_date(now.div_euclid(SECS_PER_DAY))
        {
            looks = Some(due);
            let check = Arc::new(
                look(Morning {
                    day,
                    now_ist_secs: now,
                    config: Arc::clone(&config),
                    calendar: Arc::clone(&calendar),
                })
                .await,
            );
            publish_morning_check(Arc::clone(&check));
            if calendar.is_session_day(day) {
                let more_to_come = opening || busy(now, due.first);
                let expecting_open = still_expecting_open(&calendar, day, now);
                saver.hold(&check, more_to_come, expecting_open, save::saved_before);
            }
        }
        saver.save_due(&config.questdb).await;
        tokio::time::sleep(POLL_EVERY).await;
    }
}

/// Starts the check when `[option_chain] morning_lines` is on. Once at boot.
// TEST-EXEMPT: tokio::spawn wrapper over collect and next_look (tested); its call is pinned by tests/option_chain_isolation_guard.rs.
pub fn spawn(config: &Arc<ApplicationConfig>, calendar: &Arc<TradingCalendar>) {
    if config.option_chain.morning_lines {
        drop(tokio::spawn(run(Arc::clone(config), Arc::clone(calendar))));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A morning of the tracked configuration.
    pub(crate) fn morning(day: NaiveDate) -> Morning {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        let config: ApplicationConfig = Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("config/base.toml must parse");
        let calendar = TradingCalendar::from_config(&config.trading).expect("calendar");
        Morning {
            day,
            now_ist_secs: tickvault_storage::ltt_correction::date_ist_day(day) * SECS_PER_DAY
                + FIRST_LOOK_SECS_OF_DAY,
            config: Arc::new(config),
            calendar: Arc::new(calendar),
        }
    }

    #[test]
    fn test_collect_names_every_subject_and_calls_nothing_good_unread() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 24).expect("a date");
        let lines = collect(&morning(day));
        let titles: Vec<&str> = lines.iter().map(|l| l.title).collect();
        for title in [
            "Trading day",
            "Brokerage and charges",
            "Lot sizes",
            "Ban list",
        ] {
            assert!(titles.contains(&title), "{title}");
        }
        for l in lines.iter().filter(|l| l.state == LineState::NotKnown) {
            assert!(!l.text.is_empty(), "{}: says why", l.title);
        }
    }

    #[test]
    fn test_in_order_never_leaves_a_subject_out() {
        let lines = in_order(vec![
            line("Something new", LineState::Good, "x"),
            line("Ban list", LineState::Good, "No name."),
        ]);
        assert_eq!(lines.len(), SUBJECTS.len() + 1);
        let titles: Vec<&str> = lines.iter().map(|l| l.title).collect();
        assert_eq!(titles[..SUBJECTS.len()], SUBJECTS);
        assert_eq!(titles[SUBJECTS.len()], "Something new");
        let good = lines.iter().filter(|l| l.state == LineState::Good).count();
        assert_eq!(good, 2, "only the two that answered");
    }

    #[tokio::test]
    async fn test_look_answers_every_subject_and_calls_nothing_good_unread() {
        // A day no other test leaves a file for.
        let day = NaiveDate::from_ymd_opt(2097, 1, 7).expect("a date");
        let check = look(morning(day)).await;
        for subject in SUBJECTS {
            assert!(check.lines.iter().any(|l| l.title == subject), "{subject}");
        }
        // The frame's own subjects each give their own answer.
        for (title, good) in [
            ("Contract file", false),
            ("Changed since the last session", false),
            ("Price steps", false),
            ("Freeze limits", false),
            ("Option maths", true),
            ("Last session's prices", false),
            ("Contracts we listen to", false),
            ("Prices arriving", false),
        ] {
            let l = check.lines.iter().find(|l| l.title == title);
            assert!(
                l.is_some_and(|l| l.text != NO_ANSWER && (l.state == LineState::Good) == good),
                "{title}: {l:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_look_on_a_closed_day_asks_only_the_calendar() {
        let sunday = NaiveDate::from_ymd_opt(2026, 12, 27).expect("a date");
        let check = look(morning(sunday)).await;
        assert!(check.lines.iter().all(|l| l.title != "Contract file"));
        assert!(!check.lines.is_empty());
    }

    #[test]
    fn test_some_names_counts_what_it_leaves_out() {
        assert_eq!(some_names(&["A", "B"]), "A, B");
        let many = vec!["X"; NAMES_IN_A_LINE + 2];
        assert!(some_names(&many).ends_with("X and 2 more"));
    }

    /// The Muhurat session of 8 November 2026 opens at 14:05, with the box
    /// started an hour before it.
    #[test]
    fn test_look_due_is_each_minute_while_a_special_session_opens() {
        let day = NaiveDate::from_ymd_opt(2026, 11, 8).expect("a date");
        let m = morning(day);
        let (open, _) = m.calendar.muhurat_session_secs(day).expect("published");
        let midnight = tickvault_storage::ltt_correction::date_ist_day(day) * SECS_PER_DAY;
        let open = midnight + i64::from(open);
        let first = open - 3_600;
        let made = Some(Looks {
            first,
            last: open - 60,
        });
        for (now, is) in [
            (open - 1, false),
            (open, true),
            (open + SPECIAL_BUSY_SECS - 1, true),
            (open + SPECIAL_BUSY_SECS, false),
            (open + SECS_PER_DAY, false),
        ] {
            assert_eq!(special_open(&m.calendar, now), is, "{now}");
        }
        assert_eq!(look_due(open, made, false), None);
        let due = look_due(open, made, true);
        assert_eq!(due, Some(Looks { first, last: open }));
    }

    #[test]
    fn test_next_look_is_each_minute_of_the_morning_and_after_a_start_then_hourly() {
        let at = |h: i64, m: i64| 20_446 * SECS_PER_DAY + h * 3_600 + m * 60;
        let made = |first, last| Some(Looks { first, last });
        let morning = at(8, 50);
        assert_eq!(next_look(at(8, 49), None), None);
        assert_eq!(next_look(morning, None), made(morning, morning));
        let nine = next_look(at(9, 1), made(morning, at(9, 0)));
        assert_eq!(nine, made(morning, at(9, 1)));
        assert_eq!(next_look(at(9, 21), made(morning, at(9, 20))), None);
        assert!(next_look(at(10, 20), made(morning, at(9, 20))).is_some());
        // A start at 11:05: each minute for a quarter of an hour.
        let late = next_look(at(11, 5), None);
        assert_eq!(late, made(at(11, 5), at(11, 5)));
        assert!(next_look(at(11, 6), late).is_some());
        assert!(next_look(at(11, 19), made(at(11, 5), at(11, 18))).is_some());
        assert_eq!(next_look(at(11, 20), made(at(11, 5), at(11, 19))), None);
        // Yesterday's looks do not count for today.
        let yesterday = at(13, 59) - SECS_PER_DAY;
        let today = next_look(at(14, 0), made(yesterday, yesterday));
        assert_eq!(today, made(at(14, 0), at(14, 0)));
    }
}
