//! Wording and severity of the daily "Dhan data plan ends soon" message
//! (noise lock §2.25, owner 2026-12-24).
//!
//! The body names the end date and the days left and says to renew; the broker
//! name comes from the Dhan badge every body of this event leads with. Cold
//! path: rendered at most once a day.

use chrono::NaiveDate;

use super::events::Severity;

/// High from this many days left or fewer (ended included), Medium above.
const HIGH_FROM_DAYS_LEFT: i64 = 3;

/// §2.25: High at 3 days left or fewer, else Medium.
pub(super) const fn data_plan_severity(days_left: i64) -> Severity {
    if days_left <= HIGH_FROM_DAYS_LEFT {
        Severity::High
    } else {
        Severity::Medium
    }
}

/// The message body, without the Dhan badge.
pub(super) fn data_plan_body(ends_on: NaiveDate, days_left: i64) -> String {
    let days = days_left.unsigned_abs();
    let (title, action) = match days_left {
        ..=-2 => (
            format!("ended {days} days ago"),
            "Renew it on the Dhan website now. Live prices stop without it.",
        ),
        -1 => (
            "ended yesterday".to_string(),
            "Renew it on the Dhan website now. Live prices stop without it.",
        ),
        0 => (
            "ends today".to_string(),
            "Renew it on the Dhan website today, or live prices stop.",
        ),
        1 => (
            "ends tomorrow".to_string(),
            "Renew it on the Dhan website before then, or live prices stop.",
        ),
        _ => (
            format!("ends in {days} days"),
            "Renew it on the Dhan website before then, or live prices stop.",
        ),
    };
    format!(
        "<b>Dhan data plan {title}</b>\nEnd date: {}\nDays left: {}\n{action}",
        ends_on.format("%-d %b %Y"),
        days_left.max(0)
    )
}

#[cfg(test)]
mod tests {
    use super::super::events::{DispatchPolicy, NotificationEvent};
    use super::*;

    fn message(days_left: i64) -> NotificationEvent {
        NotificationEvent::DataPlanEnding {
            ends_on: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
            days_left,
        }
    }

    #[test]
    fn test_data_plan_severity_is_high_from_three_days_left() {
        for (days_left, expected) in [
            (14, Severity::Medium),
            (4, Severity::Medium),
            (3, Severity::High),
            (1, Severity::High),
            (0, Severity::High),
            (-5, Severity::High),
        ] {
            assert_eq!(data_plan_severity(days_left), expected, "{days_left}");
            assert_eq!(message(days_left).severity(), expected, "{days_left}");
        }
    }

    #[test]
    fn test_data_plan_body_says_when_it_ends_and_how_many_days_are_left() {
        for (days_left, title, left) in [
            (14, "ends in 14 days", "Days left: 14"),
            (4, "ends in 4 days", "Days left: 4"),
            (3, "ends in 3 days", "Days left: 3"),
            (1, "ends tomorrow", "Days left: 1"),
            (0, "ends today", "Days left: 0"),
            (-1, "ended yesterday", "Days left: 0"),
            (-5, "ended 5 days ago", "Days left: 0"),
        ] {
            let body = message(days_left).to_message();
            let first = body.lines().next().unwrap_or_default();
            assert_eq!(
                first,
                format!("\u{1f537} DHAN — <b>Dhan data plan {title}</b>")
            );
            assert!(body.lines().any(|line| line == left), "{body}");
            assert!(body.contains("End date: 31 Dec 2026"), "{body}");
            assert!(body.contains("Renew it on the Dhan website"), "{body}");
        }
    }

    /// The Telegram rules: short, plain words, no codes, paths or 24-hour
    /// clock times.
    #[test]
    fn test_data_plan_body_is_short_and_plain() {
        for days_left in [14, 4, 3, 1, 0, -1, -5] {
            let body = message(days_left).to_message();
            assert_eq!(body.lines().count(), 4, "{body}");
            assert!(body.chars().count() < 200, "{body}");
            for banned in ["DATA-806", "API", "profile", ".rs", "::", "data/", "token"] {
                assert!(!body.contains(banned), "{banned}: {body}");
            }
        }
    }

    #[test]
    fn test_data_plan_message_is_sent_on_its_own_and_never_batched() {
        for days_left in [14, 0] {
            let event = message(days_left);
            assert_eq!(event.dispatch_policy(), DispatchPolicy::Immediate);
            assert_eq!(event.topic(), "DataPlanEnding");
            assert!(event.episode_key().is_none());
        }
    }
}
