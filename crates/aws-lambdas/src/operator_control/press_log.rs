//! One log record per box-control press on the console.
//!
//! Every authorised press of a [`RECORDED_PRESSES`] action leaves exactly one
//! line: accepted, refused by the market-hours guard, forced, or failed. The
//! console's log group is copied to the cold bucket (`log-export.tf`), so the
//! line outlives the group's own retention.
//!
//! Limits: a press refused because the key is wrong is not a press and is
//! counted by the wrong-key guard instead; an accepted press means AWS took
//! the request, not that the box finished it; a press whose AWS call is still
//! running when the Lambda is cut off at its own timeout leaves no line here;
//! the line reaches S3 through the log export and is not a database row.

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;

/// The actions that leave one record per press.
pub(super) const RECORDED_PRESSES: [&str; 6] = [
    "start",
    "stop",
    "reboot",
    "restart-app",
    "stop-app",
    "restart-questdb",
];

/// Who pressed what, noted before the guard decides.
#[derive(Debug)]
pub(super) struct BoxPress {
    action: &'static str,
    force: bool,
    source: String,
    at_epoch: i64,
}

/// One finished press, as logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PressRecord {
    /// The button's action name.
    pub action: &'static str,
    /// Whether the press carried the market-hours override.
    pub force: bool,
    /// The caller's address, as the gateway reported it.
    pub source: String,
    /// When it was pressed, IST.
    pub at_ist: String,
    /// `accepted`, `refused` (the market-hours guard) or `failed` (AWS said no).
    pub outcome: &'static str,
    /// The command id of an accepted on-box action; empty otherwise.
    pub command_id: String,
}

impl BoxPress {
    /// The press to record, or `None` for an action that leaves no record.
    pub(super) fn of(action: &str, force: bool, source: &str, at_epoch: i64) -> Option<Self> {
        let action = RECORDED_PRESSES.into_iter().find(|a| *a == action)?;
        Some(Self {
            action,
            force,
            source: source.to_owned(),
            at_epoch,
        })
    }

    /// The record, once the console's answer is known.
    pub(super) fn finished(self, answer: &Value) -> PressRecord {
        let body = answer
            .get("body")
            .and_then(Value::as_str)
            .and_then(|body| serde_json::from_str::<Value>(body).ok())
            .unwrap_or_default();
        let outcome = match answer.get("statusCode").and_then(Value::as_u64) {
            Some(200) => "accepted",
            Some(409) => "refused",
            // AWS took the stop; only the stopped-by-owner note failed.
            _ if body.get("stays_off").is_some() => "accepted",
            _ => "failed",
        };
        let command_id = body
            .get("command_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_default();
        PressRecord {
            action: self.action,
            force: self.force,
            source: self.source,
            at_ist: ist_text(self.at_epoch),
            outcome,
            command_id,
        }
    }
}

impl PressRecord {
    /// Writes the record as one line in the console's log group.
    pub(super) fn log(&self) {
        tracing::info!(
            action = self.action,
            force = self.force,
            source = %self.source,
            at_ist = %self.at_ist,
            outcome = self.outcome,
            command_id = %self.command_id,
            "operator-portal AUDIT: box control press"
        );
    }
}

/// `YYYY-MM-DD HH:MM:SS` in IST; the raw second when it is not a date.
fn ist_text(epoch: i64) -> String {
    DateTime::<Utc>::from_timestamp(epoch, 0)
        .and_then(|t| t.checked_add_signed(TimeDelta::seconds(super::IST_OFFSET_SECS)))
        .map_or_else(
            || epoch.to_string(),
            |t| t.format("%Y-%m-%d %H:%M:%S").to_string(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_six_box_control_presses_leave_a_record() {
        for action in RECORDED_PRESSES {
            assert!(BoxPress::of(action, false, "a", 0).is_some(), "{action}");
        }
        for action in ["", "view", "sql", "wipe-questdb", "STOP", "stop "] {
            assert!(BoxPress::of(action, true, "a", 0).is_none(), "{action:?}");
        }
    }

    #[test]
    fn a_record_names_the_outcome_the_time_in_ist_and_the_command() {
        let answer =
            |status: u16, body: Value| json!({"statusCode": status, "body": body.to_string()});
        for (reply, outcome, command) in [
            (
                answer(200, json!({"ok": true, "command_id": "c-7"})),
                "accepted",
                "c-7",
            ),
            (answer(200, json!({"ok": true})), "accepted", ""),
            (answer(409, json!({"error": "blocked"})), "refused", ""),
            (answer(500, json!({"error": "action failed"})), "failed", ""),
            (
                answer(500, json!({"error": "e", "stays_off": false})),
                "accepted",
                "",
            ),
            (json!({}), "failed", ""),
        ] {
            // 2026-12-24 03:20:05 UTC.
            let press =
                BoxPress::of("restart-app", true, "203.0.113.7", 1_798_082_405).expect("recorded");
            assert_eq!(
                press.finished(&reply),
                PressRecord {
                    action: "restart-app",
                    force: true,
                    source: "203.0.113.7".to_string(),
                    at_ist: "2026-12-24 08:50:05".to_string(),
                    outcome,
                    command_id: command.to_string(),
                }
            );
        }
        assert_eq!(ist_text(i64::MAX), i64::MAX.to_string());
    }
}
