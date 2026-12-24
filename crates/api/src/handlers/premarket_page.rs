//! `GET /premarket`: the morning check, one plain line a subject, green, amber
//! or red.
//!
//! It shows what the app last collected (`tickvault_common::premarket`) and
//! says which day that was. Nothing is green when the look is of another day
//! or the check has stopped looking. It reads memory only and has no script.

use axum::http::StatusCode;
use axum::response::Response;

use tickvault_common::premarket::{LineState, MorningCheck, MorningLine, latest_morning_check};

use super::plain_page::{escape_html, ist_clock, ist_date, now_ist_ns, plain_page};

const REFRESH_SECS: u32 = 60;
const SECS_PER_DAY: i64 = 86_400;
/// The app looks once a minute until 09:20 IST, later once an hour. A look
/// before 09:18 is followed by one within the minute; an older one than this
/// means it has stopped.
const BUSY_UNTIL_SECS_OF_DAY: i64 = 9 * 3_600 + 18 * 60;
const BUSY_MAX_AGE_SECS: i64 = 300;
const QUIET_MAX_AGE_SECS: i64 = 2 * 3_600;
/// 08:55 IST: the first look is at 08:50, and at once after a later start.
const LOOKED_BY_SECS_OF_DAY: i64 = 8 * 3_600 + 55 * 60;

const GREEN: &str = "background:#1a7f37;color:#fff";
const AMBER: &str = "background:#ffd166;color:#111";
const RED: &str = "background:#b00020;color:#fff";

/// Whether the look can still be believed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Freshness {
    Fresh,
    /// The app has not looked for too long.
    Stopped,
    AnotherDay,
}

fn freshness(at: i64, now: i64) -> Freshness {
    if at.div_euclid(SECS_PER_DAY) != now.div_euclid(SECS_PER_DAY) {
        return Freshness::AnotherDay;
    }
    // Judged by when the next look was due, not by the hour it is now.
    let limit = if at.rem_euclid(SECS_PER_DAY) < BUSY_UNTIL_SECS_OF_DAY {
        BUSY_MAX_AGE_SECS
    } else {
        QUIET_MAX_AGE_SECS
    };
    if now - at > limit {
        Freshness::Stopped
    } else {
        Freshness::Fresh
    }
}

fn colour(state: LineState, fresh: bool) -> &'static str {
    match state {
        LineState::NeedsLook => RED,
        LineState::Good if fresh => GREEN,
        LineState::Good | LineState::NotKnown => AMBER,
    }
}

/// Today has no look: colour and words. Before 08:55 none is due.
fn no_look_today(now: i64) -> (&'static str, &'static str) {
    if now.rem_euclid(SECS_PER_DAY) < LOOKED_BY_SECS_OF_DAY {
        (
            AMBER,
            "Not looked at yet today. The first look is at 08:50 in the morning.",
        )
    } else {
        (
            RED,
            "Not looked at today, and it should have been by now. The check is off or has stopped.",
        )
    }
}

fn banner(lines: &[MorningLine], fresh: Freshness, at: i64, now: i64) -> String {
    let count = |state| lines.iter().filter(|l| l.state == state).count();
    let (look, unknown) = (count(LineState::NeedsLook), count(LineState::NotKnown));
    let (style, text) = match fresh {
        Freshness::AnotherDay => {
            let (style, text) = no_look_today(now);
            (style, format!("{text} Below is {}.", ist_date(at)))
        }
        Freshness::Stopped => (
            RED,
            format!(
                "The check has stopped. Below is what it saw at {}.",
                ist_clock(at)
            ),
        ),
        Freshness::Fresh if look > 0 => (
            RED,
            format!("Please look at {look}. {unknown} could not be checked."),
        ),
        Freshness::Fresh if unknown > 0 => (
            AMBER,
            format!("Nothing is wrong so far. {unknown} could not be checked."),
        ),
        Freshness::Fresh if lines.is_empty() => (AMBER, "Nothing was checked.".to_owned()),
        Freshness::Fresh => (GREEN, "Everything is OK.".to_owned()),
    };
    format!("<p style=\"{style};padding:12px;font-size:20px\">{text}</p>")
}

fn check_html(check: &MorningCheck, now_ist_secs: i64) -> String {
    let fresh = freshness(check.at_ist_secs, now_ist_secs);
    let mut out = banner(&check.lines, fresh, check.at_ist_secs, now_ist_secs);
    out.push_str(&format!(
        "<p>For {}, looked at {}. This page only reports. Nothing on it stops an order.</p>\
         <p>Green: checked and fine. Amber: could not be checked. Red: please look.</p><table>",
        check.day.format("%d %b %Y"),
        ist_clock(check.at_ist_secs)
    ));
    for l in &check.lines {
        out.push_str(&format!(
            "<tr><td>{}</td><td style=\"{}\">{}</td>\
             <td style=\"text-align:left;white-space:normal\">{}",
            escape_html(l.title),
            colour(l.state, fresh == Freshness::Fresh),
            l.state.plain(),
            escape_html(&l.text)
        ));
        for more in &l.details {
            out.push_str(&format!("<br><small>{}</small>", escape_html(more)));
        }
        out.push_str("</td></tr>");
    }
    out.push_str("</table>");
    out
}

/// The newest check.
// TEST-EXEMPT: covered by test_chain_pages_answer_before_the_first_picture (tests/route_coverage.rs).
pub async fn premarket() -> Response {
    let now = now_ist_ns().div_euclid(1_000_000_000);
    let body = latest_morning_check().map_or_else(
        || {
            let (style, text) = no_look_today(now);
            format!("<p style=\"{style};padding:12px;font-size:20px\">{text}</p>")
        },
        |c| check_html(&c, now),
    );
    plain_page(StatusCode::OK, "Morning check", REFRESH_SECS, &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 24 Dec 2026 09:05:07 IST.
    const AT: i64 = 1_798_103_107;

    fn check(states: &[LineState]) -> MorningCheck {
        MorningCheck {
            day: chrono::NaiveDate::from_ymd_opt(2026, 12, 24).expect("a date"),
            at_ist_secs: AT,
            lines: states
                .iter()
                .map(|state| MorningLine {
                    state: *state,
                    ..MorningLine::not_known("Ban list", "2 names <today>")
                })
                .collect(),
        }
    }

    #[test]
    fn test_check_html_shows_day_state_and_every_detail_escaped() {
        let mut c = check(&[LineState::NeedsLook, LineState::NotKnown]);
        c.lines[0].details = vec!["M&M".to_owned(), "SAIL".to_owned()];
        let html = check_html(&c, AT + 60);
        assert!(html.contains("For 24 Dec 2026, looked at 09:05:07 AM"));
        assert!(html.contains(&format!("<td>Ban list</td><td style=\"{RED}\">LOOK</td>")));
        assert!(html.contains("2 names &lt;today&gt;<br><small>M&amp;M</small><br><small>SAIL"));
        assert!(html.contains(&format!("<td style=\"{AMBER}\">NOT KNOWN</td>")));
        assert!(html.contains("Please look at 1. 1 could not be checked."));
    }

    #[test]
    fn test_green_needs_a_fresh_look_of_today_with_nothing_left_unchecked() {
        let good = check(&[LineState::Good, LineState::Good]);
        let html = check_html(&good, AT + 60);
        assert!(html.contains("Everything is OK.") && html.contains(GREEN));
        for now in [AT + BUSY_MAX_AGE_SECS + 1, AT + SECS_PER_DAY] {
            let html = check_html(&good, now);
            assert!(!html.contains(GREEN), "{now}");
            assert!(!html.contains("Everything is OK."));
        }
        let part = check_html(&check(&[LineState::Good, LineState::NotKnown]), AT);
        assert!(!part.contains("Everything is OK."));
        assert!(!check_html(&check(&[]), AT).contains("Everything is OK."));
    }

    #[test]
    fn test_no_look_today_is_red_once_one_was_due() {
        let midnight = AT - AT.rem_euclid(SECS_PER_DAY);
        assert_eq!(no_look_today(midnight + LOOKED_BY_SECS_OF_DAY - 1).0, AMBER);
        assert_eq!(no_look_today(midnight + LOOKED_BY_SECS_OF_DAY).0, RED);
        // Yesterday's good look at 08:00 and at 09:05 today.
        let good = check(&[LineState::Good]);
        let at = |now| check_html(&good, now);
        assert!(!at(AT + SECS_PER_DAY - 3_907).contains(RED));
        let late = at(AT + SECS_PER_DAY);
        assert!(late.contains(RED) && late.contains("Below is 24 Dec 2026."));
    }

    #[test]
    fn test_freshness_knows_the_minute_and_the_hourly_looks() {
        assert_eq!(freshness(AT, AT + 300), Freshness::Fresh);
        assert_eq!(freshness(AT, AT + 301), Freshness::Stopped);
        // 09:19:07, the last look of the busy time: the next is an hour later.
        let last_busy = AT + 840;
        assert_eq!(freshness(last_busy, last_busy + 3_600), Freshness::Fresh);
        let ten = AT + 3_600;
        assert_eq!(freshness(ten, ten + 7_200), Freshness::Fresh);
        assert_eq!(freshness(ten, ten + 7_201), Freshness::Stopped);
        assert_eq!(freshness(AT, AT - SECS_PER_DAY), Freshness::AnotherDay);
    }
}
