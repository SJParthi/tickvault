//! Late-start re-arm for the market-hours gate (2026-12-24).
//!
//! The gate arms the gated alarms once, at 09:20 IST, and leaves them disarmed
//! when the box is not up at that instant. Nothing armed them afterwards, so a
//! box that came up at 09:25 ran the whole session with its app-death pages
//! off. A weekday EventBridge rule now invokes the gate every 10 minutes inside
//! the session with `{"mode":"open","rearm":true}`. That invocation passes the
//! same budget-stop, NSE-calendar, holiday-marker and instance checks as the
//! 09:20 open, then the ones here:
//!
//! 1. inside 09:20 to 15:40 IST, so a late or retried delivery cannot arm the
//!    alarms after the 15:45 close;
//! 2. the box is `running` and was started at least [`MIN_UPTIME_MINUTES`] ago,
//!    so the boot itself is not read as a dead app;
//! 3. only alarms whose actions are OFF are touched. An armed alarm is never
//!    reset: moving a live ALARM to OK would send a false "recovered" message
//!    and page again when the alarm re-evaluates.
//!
//! On a normal day every alarm is already armed, so the invocation is one read
//! and no write. A failed read skips this tick; the next one tries again.

use std::future::Future;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

/// Event key marking an `open` as a re-arm check.
pub(super) const REARM_EVENT_KEY: &str = "rearm";

/// The SetAlarmState reason a re-arm writes.
pub(super) const REARM_STATE_REASON: &str = "market-hours window re-armed (late box start)";

/// The box must have been up this long before a re-arm. Same 20 minutes the
/// Muhurat open waits; it covers the longest non-daily evaluation in the gated
/// set (3 periods of 300 s) plus the app's start.
pub(super) const MIN_UPTIME_MINUTES: i64 = 20;

/// 09:20 IST, the regular open.
const REARM_FROM_SECS_OF_DAY_IST: i64 = 9 * 3600 + 20 * 60;
/// 15:40 IST, five minutes before the regular close (exclusive).
const REARM_UNTIL_SECS_OF_DAY_IST: i64 = 15 * 3600 + 40 * 60;

/// `true` only for a literal `"rearm": true`; anything else is a plain open.
pub(super) fn is_rearm(event: &Value) -> bool {
    event.get(REARM_EVENT_KEY).and_then(Value::as_bool) == Some(true)
}

/// Why this re-arm must do nothing yet, or `None` when the box is ready.
fn not_ready_reason(
    now_utc: DateTime<Utc>,
    state: &str,
    launched_utc: Option<DateTime<Utc>>,
) -> Option<&'static str> {
    let secs_of_day_ist =
        (now_utc.timestamp() + i64::from(crate::time::IST_OFFSET_SECS)).rem_euclid(86_400);
    if !(REARM_FROM_SECS_OF_DAY_IST..REARM_UNTIL_SECS_OF_DAY_IST).contains(&secs_of_day_ist) {
        return Some("outside_rearm_window");
    }
    if state != "running" {
        return Some("box_not_running");
    }
    match launched_utc {
        None => Some("launch_time_unknown"),
        Some(launched) if (now_utc - launched).num_minutes() < MIN_UPTIME_MINUTES => {
            Some("box_still_starting")
        }
        Some(_) => None,
    }
}

/// The alarms this re-arm must arm: the members of `wanted` that `read`
/// reports with actions OFF. `Err(reason)` means "arm nothing now". `read` is
/// awaited only once the box is ready.
pub(super) async fn alarms_to_rearm(
    wanted: &[String],
    now_utc: DateTime<Utc>,
    state: &str,
    launched_utc: Option<DateTime<Utc>>,
    read: impl Future<Output = Option<Vec<String>>>,
) -> Result<Vec<String>, &'static str> {
    if let Some(reason) = not_ready_reason(now_utc, state, launched_utc) {
        return Err(reason);
    }
    let Some(disarmed) = read.await else {
        return Err("alarm_read_failed");
    };
    let targets: Vec<String> = wanted
        .iter()
        .filter(|name| disarmed.contains(name))
        .cloned()
        .collect();
    if targets.is_empty() {
        return Err("already_armed");
    }
    Ok(targets)
}

/// Maximum `DescribeAlarms` pages followed during one re-arm read.
const MAX_REARM_ALARM_PAGES: usize = 10;

/// The names among `names` whose actions are disabled (both metric and
/// composite alarms, following `NextToken` up to [`MAX_REARM_ALARM_PAGES`]
/// pages); `None` when any page fails (logged here).
pub(super) async fn read_disarmed(
    cw: &aws_sdk_cloudwatch::Client,
    names: &[String],
) -> Option<Vec<String>> {
    let mut disarmed: Vec<String> = Vec::new();
    let mut next_token: Option<String> = None;
    for _ in 0..MAX_REARM_ALARM_PAGES {
        let mut req = cw
            .describe_alarms()
            .set_alarm_names(Some(names.to_vec()))
            .alarm_types(aws_sdk_cloudwatch::types::AlarmType::MetricAlarm)
            .alarm_types(aws_sdk_cloudwatch::types::AlarmType::CompositeAlarm)
            .max_records(100);
        if let Some(tok) = next_token {
            req = req.next_token(tok);
        }
        match req.send().await {
            Ok(out) => {
                disarmed.extend(
                    out.metric_alarms()
                        .iter()
                        .filter(|a| a.actions_enabled() == Some(false))
                        .filter_map(|a| a.alarm_name().map(str::to_string)),
                );
                disarmed.extend(
                    out.composite_alarms()
                        .iter()
                        .filter(|a| a.actions_enabled() == Some(false))
                        .filter_map(|a| a.alarm_name().map(str::to_string)),
                );
                next_token = out
                    .next_token()
                    .filter(|t| !t.is_empty())
                    .map(str::to_string);
                if next_token.is_none() {
                    break;
                }
            }
            Err(err) => {
                tracing::error!(
                    code = "LAMBDA-AWS-01",
                    error = %crate::clients::aws_error_text(&err),
                    "could not read which gated alarms are disarmed; the next re-arm check retries"
                );
                return None;
            }
        }
    }
    if next_token.is_some() {
        tracing::warn!(
            count = disarmed.len(),
            max_pages = MAX_REARM_ALARM_PAGES,
            "re-arm describe_alarms truncated at page cap"
        );
    }
    Some(disarmed)
}

/// The instance's launch time, when EC2 reports one.
pub(super) fn launch_time(instance: &aws_sdk_ec2::types::Instance) -> Option<DateTime<Utc>> {
    instance
        .launch_time()
        .and_then(|t| DateTime::<Utc>::from_timestamp(t.secs(), t.subsec_nanos()))
}

/// Result JSON of a re-arm that armed nothing.
pub(super) fn skipped_result(reason: &str) -> Value {
    json!({"mode": "open", "rearm": true, "enabled": false, "skipped": reason})
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    /// Tuesday 2026-12-22 at the given IST time.
    fn ist(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 22, hour, minute, 0).unwrap()
            - chrono::Duration::seconds(i64::from(crate::time::IST_OFFSET_SECS))
    }

    #[test]
    fn test_is_rearm_only_on_a_literal_true() {
        assert!(is_rearm(&json!({"mode": "open", "rearm": true})));
        assert!(!is_rearm(&json!({"mode": "open"})));
        assert!(!is_rearm(&json!({"mode": "open", "rearm": "true"})));
        assert!(!is_rearm(&json!({"mode": "open", "rearm": false})));
    }

    /// The fault: a box up at 09:25 IST, after the 09:20 open skipped it.
    #[tokio::test]
    async fn test_regression_a_box_up_after_0920_is_armed_later_in_the_session() {
        let all = names(&["liveness", "no-ticks"]);
        let launched = Some(ist(9, 25));
        let early = alarms_to_rearm(&all, ist(9, 40), "running", launched, async {
            Some(all.clone())
        })
        .await;
        assert_eq!(early, Err("box_still_starting"));
        let later = alarms_to_rearm(&all, ist(9, 50), "running", launched, async {
            Some(all.clone())
        })
        .await;
        assert_eq!(later, Ok(all.clone()));
    }

    #[tokio::test]
    async fn test_armed_alarms_are_never_touched() {
        let all = names(&["liveness", "no-ticks"]);
        let launched = Some(ist(8, 30));
        let normal_day = alarms_to_rearm(&all, ist(10, 0), "running", launched, async {
            Some(Vec::new())
        })
        .await;
        assert_eq!(normal_day, Err("already_armed"));
        // One disarmed member, plus a disarmed alarm the gate does not own.
        let one = alarms_to_rearm(&all, ist(10, 0), "running", launched, async {
            Some(names(&["no-ticks", "someone-elses-alarm"]))
        })
        .await;
        assert_eq!(one, Ok(names(&["no-ticks"])));
    }

    #[tokio::test]
    async fn test_a_failed_alarm_read_arms_nothing() {
        let all = names(&["liveness"]);
        let out = alarms_to_rearm(&all, ist(10, 0), "running", Some(ist(9, 25)), async {
            None
        })
        .await;
        assert_eq!(out, Err("alarm_read_failed"));
    }

    #[test]
    fn test_not_ready_reason_window_edges() {
        let launched = Some(ist(8, 30));
        for (now, want) in [
            (ist(9, 19), Some("outside_rearm_window")),
            (ist(9, 20), None),
            (ist(15, 39), None),
            (ist(15, 40), Some("outside_rearm_window")),
            (ist(15, 46), Some("outside_rearm_window")),
        ] {
            assert_eq!(not_ready_reason(now, "running", launched), want, "{now}");
        }
    }

    #[test]
    fn test_not_ready_reason_needs_a_running_box_with_a_known_start() {
        let now = ist(10, 0);
        let launched = Some(ist(9, 25));
        for state in ["pending", "stopping", "stopped", "unknown"] {
            assert_eq!(
                not_ready_reason(now, state, launched),
                Some("box_not_running"),
                "{state}"
            );
        }
        assert_eq!(
            not_ready_reason(now, "running", None),
            Some("launch_time_unknown")
        );
        assert_eq!(
            not_ready_reason(ist(9, 44), "running", launched),
            Some("box_still_starting")
        );
        assert_eq!(not_ready_reason(ist(9, 45), "running", launched), None);
    }

    #[test]
    fn test_launch_time_reads_the_instance() {
        let none = aws_sdk_ec2::types::Instance::builder().build();
        assert_eq!(launch_time(&none), None);
        let at = ist(9, 25);
        let some = aws_sdk_ec2::types::Instance::builder()
            .launch_time(aws_sdk_ec2::primitives::DateTime::from_secs(at.timestamp()))
            .build();
        assert_eq!(launch_time(&some), Some(at));
    }

    /// One CBOR text string (shorter than 24 bytes).
    fn cbor_text(text: &str) -> Vec<u8> {
        let mut out = vec![0x60 | u8::try_from(text.len()).unwrap()];
        out.extend_from_slice(text.as_bytes());
        out
    }

    /// Through the real SDK request path: only the alarms CloudWatch reports
    /// with `ActionsEnabled = false` are returned, and a refused read is `None`.
    #[tokio::test]
    async fn sdk_loopback_read_disarmed_returns_only_disabled_alarms() {
        use crate::test_support::{LoopbackResponse, loopback_sdk_config, start_loopback_aws};
        // {"MetricAlarms": [{"AlarmName", "ActionsEnabled"}; 2]}
        let mut body = vec![0xA1];
        body.extend(cbor_text("MetricAlarms"));
        body.push(0x82);
        for (name, enabled) in [("liveness", 0xF5), ("no-ticks", 0xF4)] {
            body.push(0xA2);
            body.extend(cbor_text("AlarmName"));
            body.extend(cbor_text(name));
            body.extend(cbor_text("ActionsEnabled"));
            body.push(enabled);
        }
        for (status, want) in [(200, Some(names(&["no-ticks"]))), (400, None)] {
            let reply = body.clone();
            let (endpoint, _requests) = start_loopback_aws(move |_| LoopbackResponse {
                status,
                content_type: "application/cbor",
                body: reply.clone(),
            })
            .await;
            let cw = crate::clients::cloudwatch(&loopback_sdk_config(&endpoint).await);
            assert_eq!(
                read_disarmed(&cw, &names(&["liveness", "no-ticks"])).await,
                want,
                "status {status}"
            );
        }
    }

    #[test]
    fn test_skipped_result_shape() {
        assert_eq!(
            skipped_result("already_armed"),
            json!({"mode": "open", "rearm": true, "enabled": false, "skipped": "already_armed"})
        );
    }

    #[tokio::test]
    async fn sdk_loopback_read_disarmed_paginates_composite_alarms_and_caps_pages() {
        use crate::test_support::{LoopbackResponse, loopback_sdk_config, start_loopback_aws};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Page 1: MetricAlarms [{"liveness": true}, {"no-ticks": false}] + NextToken "p2"
        let mut page1 = vec![0xA2];
        page1.extend(cbor_text("MetricAlarms"));
        page1.push(0x82);
        for (name, enabled) in [("liveness", 0xF5), ("no-ticks", 0xF4)] {
            page1.push(0xA2);
            page1.extend(cbor_text("AlarmName"));
            page1.extend(cbor_text(name));
            page1.extend(cbor_text("ActionsEnabled"));
            page1.push(enabled);
        }
        page1.extend(cbor_text("NextToken"));
        page1.extend(cbor_text("p2"));

        // Page 2: CompositeAlarms [{"comp-off": false}, {"comp-on": true}]
        let mut page2 = vec![0xA1];
        page2.extend(cbor_text("CompositeAlarms"));
        page2.push(0x82);
        for (name, enabled) in [("comp-off", 0xF4), ("comp-on", 0xF5)] {
            page2.push(0xA2);
            page2.extend(cbor_text("AlarmName"));
            page2.extend(cbor_text(name));
            page2.extend(cbor_text("ActionsEnabled"));
            page2.push(enabled);
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let (endpoint, requests) = start_loopback_aws(move |_| {
            let n = calls_cb.fetch_add(1, Ordering::SeqCst);
            LoopbackResponse {
                status: 200,
                content_type: "application/cbor",
                body: if n == 0 { page1.clone() } else { page2.clone() },
            }
        })
        .await;
        let cw = crate::clients::cloudwatch(&loopback_sdk_config(&endpoint).await);
        let got = read_disarmed(
            &cw,
            &names(&["liveness", "no-ticks", "comp-off", "comp-on"]),
        )
        .await;
        assert_eq!(got, Some(names(&["no-ticks", "comp-off"])));
        assert_eq!(crate::test_support::recorded(&requests).len(), 2);

        // Endless NextToken stops cleanly at MAX_REARM_ALARM_PAGES (10).
        let mut loop_page = vec![0xA2];
        loop_page.extend(cbor_text("CompositeAlarms"));
        loop_page.push(0x81);
        loop_page.push(0xA2);
        loop_page.extend(cbor_text("AlarmName"));
        loop_page.extend(cbor_text("comp-off"));
        loop_page.extend(cbor_text("ActionsEnabled"));
        loop_page.push(0xF4);
        loop_page.extend(cbor_text("NextToken"));
        loop_page.extend(cbor_text("more"));
        let (ep_cap, req_cap) = start_loopback_aws(move |_| LoopbackResponse {
            status: 200,
            content_type: "application/cbor",
            body: loop_page.clone(),
        })
        .await;
        let cw_cap = crate::clients::cloudwatch(&loopback_sdk_config(&ep_cap).await);
        let capped = read_disarmed(&cw_cap, &names(&["comp-off"]))
            .await
            .expect("capped read returns partial list");
        assert_eq!(capped.len(), MAX_REARM_ALARM_PAGES);
        assert_eq!(
            crate::test_support::recorded(&req_cap).len(),
            MAX_REARM_ALARM_PAGES
        );
    }
}
