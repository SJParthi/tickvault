//! The "stopped by owner" note (operator Quote 69 row 10, 2026-12-25: "If you
//! stop the server yourself, it stays off until you start it").
//!
//! One SSM parameter. Writers: the portal's Stop (`operator_control`) and
//! `aws-control.yml`'s stop store the operating day of the stop, their Start
//! buttons store [`OWNER_STARTED`]. Readers: the start watchdog,
//! `scripts/aws-autopilot.sh` and an automatic run of `deploy-aws.yml`.
//!
//! **The value is a day, so it ends by itself.** An operating day starts with
//! the 08:30 IST start (03:00 UTC). A note of today's operating day holds. The
//! next day's 08:30 start ends it without anything having to delete it, so a
//! failed clean-up can never cost a later trading day its start. A stop
//! pressed before 08:30 belongs to the day before for the same reason. The one
//! exception is a switched-off schedule (the `daily-start` rule is DISABLED):
//! then that start never comes, and the note holds until the box is started.
//! A box launched after that 08:30 shows the note has ended, so an old note
//! left behind cannot hold when the schedule is switched off weeks later.
//!
//! **Readers fail OPEN**: a note that cannot be read is no note.
//!
//! Outside `/tickvault/<env>/` like the budget-stop latch, because the box's
//! own role may write anything under that prefix.

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};

use crate::start_watchdog::START_TRIGGER_UTC_HOUR;

/// Default parameter name (prod); terraform injects [`OWNER_STOP_PARAM_ENV`].
pub const DEFAULT_OWNER_STOP_PARAM: &str = "/tickvault-guard/prod/owner-stop-day";
pub const OWNER_STOP_PARAM_ENV: &str = "OWNER_STOP_PARAM";
/// Name of the EventBridge rule behind the 08:30 start.
pub const DAILY_START_RULE_ENV: &str = "DAILY_START_RULE";
/// What a Start button stores: not a day, so nothing holds.
pub const OWNER_STARTED: &str = "started";
/// A rule read slower than this counts as "schedule on", so it can never hold
/// up a start.
const RULE_READ_TIMEOUT_SECS: u64 = 5;

/// What the stored note says at `now`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerStop {
    /// No note, a cleared or unreadable one, or a day still to come.
    None,
    /// Stopped by the owner since today's 08:30 start.
    Today,
    /// Stopped before the latest 08:30. `next_start` is the 08:30 that ended
    /// it, unless that start is off and nothing has launched the box since.
    Earlier { next_start: DateTime<Utc> },
}

/// The operating day `now_utc` falls in, as the note stores it (`YYYY-MM-DD`).
#[must_use]
pub fn stop_day(now_utc: DateTime<Utc>) -> String {
    operating_day(now_utc).format("%Y-%m-%d").to_string()
}

fn operating_day(now_utc: DateTime<Utc>) -> NaiveDate {
    (now_utc - Duration::hours(i64::from(START_TRIGGER_UTC_HOUR))).date_naive()
}

/// Reads a stored note. `None` is the missing or unreadable parameter.
#[must_use]
pub fn owner_stop(raw_param: Option<&str>, now_utc: DateTime<Utc>) -> OwnerStop {
    let Some(raw) = raw_param.map(str::trim) else {
        return OwnerStop::None;
    };
    // The length keeps out chrono's one-digit months and days.
    let Some(day) = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .filter(|_| raw.len() == 10)
    else {
        return OwnerStop::None;
    };
    match day.cmp(&operating_day(now_utc)) {
        std::cmp::Ordering::Equal => OwnerStop::Today,
        std::cmp::Ordering::Less => OwnerStop::Earlier {
            next_start: day.and_time(NaiveTime::MIN).and_utc()
                + Duration::hours(24 + i64::from(START_TRIGGER_UTC_HOUR)),
        },
        std::cmp::Ordering::Greater => OwnerStop::None,
    }
}

/// `true` only when AWS says the 08:30 start rule is DISABLED, reusing the
/// caller's shared [`aws_config::SdkConfig`] to avoid duplicate config loads.
/// No rule name, an error, or a slow answer is `false`: the schedule counts as on.
pub async fn daily_start_is_off_with_config(config: &aws_config::SdkConfig) -> bool {
    let Ok(rule) = std::env::var(DAILY_START_RULE_ENV) else {
        return false;
    };
    let client = crate::clients::eventbridge(config);
    let read = client.describe_rule().name(rule).send();
    match tokio::time::timeout(std::time::Duration::from_secs(RULE_READ_TIMEOUT_SECS), read).await {
        Ok(Ok(rule)) => rule.state() == Some(&aws_sdk_eventbridge::types::RuleState::Disabled),
        Ok(Err(e)) => {
            tracing::warn!(error = %crate::clients::aws_error_text(&e), "could not read the daily-start rule; counting it as on");
            false
        }
        Err(_) => {
            tracing::warn!("reading the daily-start rule timed out; counting it as on");
            false
        }
    }
}

/// `true` only when AWS says the 08:30 start rule is DISABLED. No rule name,
/// an error or a slow answer is `false`: the schedule counts as on.
pub async fn daily_start_is_off() -> bool {
    if std::env::var(DAILY_START_RULE_ENV).is_err() {
        return false;
    }
    let config = crate::clients::sdk_config().await;
    daily_start_is_off_with_config(&config).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        EnvVarGuard, LoopbackResponse, aws_env_guards, env_lock, operations, start_loopback_aws,
    };
    use chrono::TimeZone;

    fn utc(d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, d, h, mi, 0).unwrap()
    }

    #[test]
    fn test_stop_day_starts_at_the_0830_start() {
        // 28 December 2026 is a Monday. 02:59 UTC = 08:29 IST.
        assert_eq!(stop_day(utc(28, 2, 59)), "2026-12-27");
        assert_eq!(stop_day(utc(28, 3, 0)), "2026-12-28");
        // 00:30 IST on the 29th still belongs to the 28th.
        assert_eq!(stop_day(utc(28, 19, 0)), "2026-12-28");
    }

    #[test]
    fn test_owner_stop_holds_today_and_ends_with_the_next_start() {
        let pressed = utc(28, 5, 0);
        let note = stop_day(pressed);
        let ended = OwnerStop::Earlier {
            next_start: utc(29, 3, 0),
        };
        for (now, says) in [
            (pressed, OwnerStop::Today),
            (utc(28, 10, 59), OwnerStop::Today),
            // Overnight, and the minute before the next start.
            (utc(29, 2, 59), OwnerStop::Today),
            (utc(29, 3, 0), ended),
            (utc(29, 3, 15), ended),
            // Its own next 08:30, however late it is read.
            (utc(31, 5, 0), ended),
        ] {
            assert_eq!(owner_stop(Some(&note), now), says, "{now}");
        }
        // Pressed at 08:29 IST: the 08:30 start one minute later ends it.
        let early = stop_day(utc(28, 2, 59));
        assert_eq!(
            owner_stop(Some(&early), utc(28, 3, 15)),
            OwnerStop::Earlier {
                next_start: utc(28, 3, 0)
            }
        );
    }

    #[test]
    fn test_owner_stop_reads_anything_else_as_no_note() {
        let now = utc(28, 5, 0);
        assert_eq!(owner_stop(Some(" 2026-12-28\n"), now), OwnerStop::Today);
        for raw in [
            OWNER_STARTED,
            "",
            "2026-12-29",
            "2026-13-01",
            "2026-12-8",
            "28-12-2026",
            "2026-12-28T10:00",
        ] {
            assert_eq!(owner_stop(Some(raw), now), OwnerStop::None, "{raw}");
        }
        assert_eq!(owner_stop(None, now), OwnerStop::None);
    }

    /// Only a clear DISABLED from AWS counts as switched off.
    #[test]
    fn test_daily_start_is_off_only_when_aws_says_disabled() {
        let _lock = env_lock();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread fixture runtime")
            .block_on(async {
                for (rule, status, body, off, calls) in [
                    (
                        Some("r"),
                        200,
                        r#"{"Name":"r","State":"DISABLED"}"#,
                        true,
                        1,
                    ),
                    (
                        Some("r"),
                        200,
                        r#"{"Name":"r","State":"ENABLED"}"#,
                        false,
                        1,
                    ),
                    (Some("r"), 200, "{}", false, 1),
                    (
                        Some("r"),
                        400,
                        r#"{"__type":"ResourceNotFoundException"}"#,
                        false,
                        1,
                    ),
                    (None, 200, r#"{"State":"DISABLED"}"#, false, 0),
                ] {
                    let (endpoint, requests) =
                        start_loopback_aws(move |_| LoopbackResponse::json(status, body)).await;
                    let _aws = aws_env_guards(&endpoint);
                    let _rule = EnvVarGuard::set(DAILY_START_RULE_ENV, rule);
                    assert_eq!(daily_start_is_off().await, off, "{rule:?} {body}");
                    let seen = operations(&requests);
                    assert_eq!(seen.len(), calls, "{seen:?}");
                    assert!(seen.iter().all(|op| op == "AWSEvents.DescribeRule"));
                }
            });
    }

    #[test]
    fn test_daily_start_is_off_with_config_wave45() {
        let _lock = env_lock();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread fixture runtime")
            .block_on(async {
                for (rule, status, body, expected, calls) in [
                    (
                        Some("tv-daily-start"),
                        200,
                        r#"{"Name":"tv-daily-start","State":"DISABLED"}"#,
                        true,
                        1,
                    ),
                    (
                        Some("tv-daily-start"),
                        200,
                        r#"{"Name":"tv-daily-start","State":"ENABLED"}"#,
                        false,
                        1,
                    ),
                    (
                        Some("tv-daily-start"),
                        500,
                        r#"{"__type":"InternalException"}"#,
                        false,
                        1,
                    ),
                    (None, 200, r#"{"State":"DISABLED"}"#, false, 0),
                ] {
                    let (endpoint, requests) =
                        start_loopback_aws(move |_| LoopbackResponse::json(status, body)).await;
                    let config = crate::test_support::loopback_sdk_config(&endpoint).await;
                    let _rule = EnvVarGuard::set(DAILY_START_RULE_ENV, rule);
                    assert_eq!(
                        daily_start_is_off_with_config(&config).await,
                        expected,
                        "{rule:?} {body}"
                    );
                    let seen = operations(&requests);
                    assert_eq!(seen.len(), calls, "{seen:?}");
                }
            });
    }
}
