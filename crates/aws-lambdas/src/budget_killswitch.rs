//! Budget kill-switch — Z+ L7 COOLDOWN layer (Rust port of
//! `deploy/aws/lambda/budget-killswitch/handler.py`, phase 2b-1).
//!
//! Subscribed to the dedicated `tv-${env}-budget-kill` SNS topic. AWS
//! Budgets publishes here when monthly spend crosses 100% of the
//! operator-locked limit (aws-budget.md). On invocation:
//!   1. Works out which UTC billing month the notice is about (2026-12-24).
//!      A notice about a month that has already ended stops nothing: it is
//!      reported to the operator and the hourly guard keeps watching the new
//!      month. AWS does not name the month in the notice, so its publish time
//!      decides (`killswitch_billing_month`); with no readable publish time
//!      the current time does, so a mid-month notice always stops.
//!      The native AWS budget action in budget.tf is separate and unchanged.
//!   2. Stops the tv-app EC2 instance (caps further EC2-hour spend)
//!   3. Publishes a Critical message to the operator's `tv_alerts` topic so
//!      the existing Telegram webhook pages the operator immediately
//!
//! Environment variables (set by Terraform — unchanged from the legacy runtime):
//!   EC2_INSTANCE_ID  — instance to stop on budget breach
//!   ALERTS_TOPIC_ARN — operator's tv_alerts SNS topic for Telegram
//!   BUDGET_STOP_PARAM — the budget-stop latch (audit PR30); written after
//!                       the stop so nothing restarts the box this month
//!   LOG_LEVEL        — INFO (default) / DEBUG / WARNING
//!
//! Parity notes: every pure helper mirrors its `_snake_case` legacy
//! original (`_extract_budget_message`, `_format_alert_payload`, the env
//! guards, the SNS 99-char subject truncation, the re-raise-on-error
//! semantics so the Lambda Errors metric + SNS retry policy still fire).

use chrono::{DateTime, Duration, Utc};
use lambda_runtime::Error;
use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::budget_stop_latch::{billing_month_utc, killswitch_billing_month};
use crate::clients::aws_error_text;

/// SNS hard subject limit is 100 chars; the legacy runtime truncated at 99.
pub const SNS_SUBJECT_MAX: usize = 99;

/// Message-body truncation cap — legacy: `message[:1000] + " …(truncated)"`.
pub const MESSAGE_TRUNCATE_CHARS: usize = 1000;

/// One instance state transition from an `ec2:StopInstances` response,
/// decoupled from the SDK types so formatting stays pure/testable.
#[derive(Debug, Clone, Default)]
pub struct StateTransition {
    pub instance_id: Option<String>,
    pub previous_state: Option<String>,
    pub current_state: Option<String>,
}

/// The SNS publish payload for the operator alert.
#[derive(Debug, Clone)]
pub struct AlertPayload {
    pub subject: String,
    pub message: String,
}

/// Pull a human-readable summary out of the SNS budget envelope.
///
/// Legacy parity (`_extract_budget_message`): tolerant `dict.get` chain —
/// no Records → `<no SNS Records>`; missing Subject/Message →
/// `<no subject>` / `<no message>`; bodies over 1000 chars truncate with
/// ` …(truncated)`. Operates on `Value` to mirror the dict semantics
/// exactly (a Records entry of the wrong type behaves like a missing key).
pub fn extract_budget_message(event: &Value) -> String {
    let Some(first) = event
        .get("Records")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
    else {
        return "<no SNS Records>".to_string();
    };
    let sns = first.get("Sns");
    let subject = sns
        .and_then(|s| s.get("Subject"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("<no subject>");
    let raw_message = sns
        .and_then(|s| s.get("Message"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("<no message>");
    let message = if raw_message.chars().count() > MESSAGE_TRUNCATE_CHARS {
        let head: String = raw_message.chars().take(MESSAGE_TRUNCATE_CHARS).collect();
        format!("{head} …(truncated)")
    } else {
        raw_message.to_string()
    };
    format!("Subject: {subject}\n{message}")
}

/// Build the operator-alert SNS payload.
///
/// Legacy parity (`_format_alert_payload`): transitions render
/// `"<id>: <prev> -> <curr>"` joined by `", "`, with `?` for any missing
/// key and `<no state change reported>` when the list is empty; the body
/// carries the Trigger context, the numbered Next steps, and the
/// aws-budget.md §6 cost note verbatim.
pub fn format_alert_payload(
    instance_id: &str,
    state_changes: &[StateTransition],
    budget_context: &str,
) -> AlertPayload {
    let transitions = if state_changes.is_empty() {
        "<no state change reported>".to_string()
    } else {
        state_changes
            .iter()
            .map(|sc| {
                format!(
                    "{}: {} -> {}",
                    sc.instance_id.as_deref().unwrap_or("?"),
                    sc.previous_state.as_deref().unwrap_or("?"),
                    sc.current_state.as_deref().unwrap_or("?"),
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let message = format!(
        "BUDGET KILL-SWITCH ACTIVATED\n\
         Instance {instance_id} stop requested.\n\
         Transition: {transitions}\n\
         \n\
         Trigger:\n{budget_context}\n\
         \n\
         Next steps:\n\
         \x20 1. Inspect AWS Cost Explorer for the runaway cost source.\n\
         \x20 2. Fix the underlying issue (rogue stress test, unintended\n\
         \x20    resource, exchange-rate spike, etc).\n\
         \x20 3. Delete the budget-stop latch:\n\
         \x20    `aws ssm delete-parameter --name /tickvault-guard/<env>/budget-stop-month`,\n\
         \x20    then turn the 8:30 AM start back on (the hourly guard keeps it off\n\
         \x20    while the stop holds): `aws events enable-rule --name tv-<env>-daily-start`,\n\
         \x20    then restart via AWS Console or `aws ec2 start-instances`.\n\
         \x20 4. Charter aws-budget.md §6: EIP + EBS continue to accrue at\n\
         \x20    ~Rs 2.6/hour while stopped (vs ~Rs 9.0/hour running)."
    );
    AlertPayload {
        subject: "BUDGET KILL-SWITCH ACTIVATED".to_string(),
        message,
    }
}

/// Oldest publish time believed. SNS stops retrying a delivery to a Lambda
/// after about 23 days (AWS docs), so an older stamp is a fault.
const MAX_NOTICE_AGE_DAYS: i64 = 31;

/// When the notice was published: `Records[0].Sns.Timestamp`. A missing,
/// unreadable, future or impossibly old time reads as `now_utc`, so a bad
/// timestamp can never make a current notice look like an old one.
pub fn notice_published_at(event: &Value, now_utc: DateTime<Utc>) -> DateTime<Utc> {
    event
        .get("Records")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
        .and_then(|r| r.get("Sns"))
        .and_then(|s| s.get("Timestamp"))
        .and_then(Value::as_str)
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|t| t.with_timezone(&Utc))
        .filter(|t| *t <= now_utc && now_utc - *t <= Duration::days(MAX_NOTICE_AGE_DAYS))
        .unwrap_or(now_utc)
}

/// `Some(month)` when a notice published at `published_at` is about a UTC
/// billing month that has already ended at `now_utc`: nothing may be stopped
/// for it. `None` when it is about the current month.
pub fn notice_for_an_ended_month(
    published_at: DateTime<Utc>,
    now_utc: DateTime<Utc>,
) -> Option<String> {
    let month = killswitch_billing_month(published_at);
    // Fixed-width `YYYY-MM` compares correctly as a string.
    (month < billing_month_utc(now_utc)).then_some(month)
}

/// The operator message for a notice about an ended month: nothing was
/// stopped, and what still protects the new month.
pub fn ended_month_payload(
    instance_id: &str,
    notice_month: &str,
    current_month: &str,
    budget_context: &str,
) -> AlertPayload {
    AlertPayload {
        subject: "BUDGET NOTICE FOR LAST MONTH - server not stopped".to_string(),
        message: format!(
            "BUDGET NOTICE FOR AN ENDED MONTH\n\
             The notice is about {notice_month}; it is now {current_month} (UTC billing months).\n\
             Instance {instance_id} was NOT stopped by this notice.\n\
             The hourly budget check still watches {current_month} and, from the 4th on,\n\
             stops the server if this month's spend reaches the stop line.\n\
             \n\
             Notice:\n{budget_context}"
        ),
    }
}

/// Char-boundary-safe SNS subject truncation (legacy `[:99]`).
pub fn truncate_subject(subject: &str) -> String {
    subject.chars().take(SNS_SUBJECT_MAX).collect()
}

/// Pre-stop guard: stopping the instance only requires `EC2_INSTANCE_ID`.
/// A missing `ALERTS_TOPIC_ARN` must NEVER block the emergency EC2 stop or the
/// monthly budget-stop latch — alert config is checked after the stop lands.
pub fn guard_instance_id(instance_id: &str) -> Result<(), Value> {
    if instance_id.is_empty() {
        error!(
            code = "LAMBDA-CONFIG-01",
            "EC2_INSTANCE_ID env var is empty — cannot stop instance"
        );
        return Err(json!({"ok": false, "reason": "missing EC2_INSTANCE_ID"}));
    }
    Ok(())
}

/// Env-var guards — legacy parity: empty `EC2_INSTANCE_ID` /
/// `ALERTS_TOPIC_ARN` short-circuit with `{"ok": false, "reason": ...}`
/// (checked in this order) BEFORE any AWS client is built.
pub fn guard_config(instance_id: &str, topic_arn: &str) -> Result<(), Value> {
    guard_instance_id(instance_id)?;
    if topic_arn.is_empty() {
        error!(
            code = "LAMBDA-CONFIG-01",
            "ALERTS_TOPIC_ARN env var is empty — cannot send operator alert"
        );
        return Err(json!({"ok": false, "reason": "missing ALERTS_TOPIC_ARN"}));
    }
    Ok(())
}

/// Result shape when the EC2 stop + budget-stop latch succeeded but
/// `ALERTS_TOPIC_ARN` was empty so the operator page could not be published.
pub fn missing_topic_after_stop(instance_id: &str, state_changes: &[StateTransition]) -> Value {
    let mut out = success_result(instance_id, state_changes);
    if let Some(obj) = out.as_object_mut() {
        obj.insert("ok".to_string(), json!(false));
        obj.insert("stopped".to_string(), json!(true));
        obj.insert("reason".to_string(), json!("missing ALERTS_TOPIC_ARN"));
    }
    out
}

/// Bound on the kill-switch's latch write (audit PR30). The stop and the
/// page matter more than the latch; a slow SSM call must not hold them.
const LATCH_WRITE_TIMEOUT_SECS: u64 = 5;

/// The page line reporting the budget-stop latch write (audit PR30):
/// `Ok(month)` when the latch was written, `Err(reason)` when it was not.
/// The stop has already happened either way; a failed write only means the
/// 8:45 AM rescue may restart the box, which the hourly guard stops again.
pub fn latch_note(result: Result<&str, &str>) -> String {
    match result {
        Ok(month) => format!(
            "\n\nBudget-stop latch set for {month} (UTC billing month): the 8:45 AM \
rescue, the autopilot and the terraform apply will not restart the box until \
the next billing month starts."
        ),
        Err(reason) => format!(
            "\n\n⚠ could NOT write the budget-stop latch ({reason}) — the 8:45 AM \
rescue may restart the box tomorrow; the hourly guard stops it again."
        ),
    }
}

/// Render the success return value — legacy parity:
/// `{"ok": True, "instance_id": ..., "stop_state_changes": [...]}`.
pub fn success_result(instance_id: &str, state_changes: &[StateTransition]) -> Value {
    let changes: Vec<Value> = state_changes
        .iter()
        .map(|sc| {
            json!({
                "InstanceId": sc.instance_id,
                "PreviousState": {"Name": sc.previous_state},
                "CurrentState": {"Name": sc.current_state},
            })
        })
        .collect();
    json!({
        "ok": true,
        "instance_id": instance_id,
        "stop_state_changes": changes,
    })
}

/// Publish one operator alert. A failure is logged and returned, so the
/// Lambda self-error alarm in terraform pages through the same tv_alerts pipe.
async fn publish_alert(
    sns: &aws_sdk_sns::Client,
    topic_arn: &str,
    payload: &AlertPayload,
) -> Result<(), Error> {
    let publish = sns
        .publish()
        .topic_arn(topic_arn)
        .subject(truncate_subject(&payload.subject))
        .message(&payload.message)
        .send()
        .await
        .inspect_err(|e| {
            error!(code = "LAMBDA-NOTIFY-01", error = %aws_error_text(e), "sns:Publish to operator alerts topic failed");
        })?;
    info!(message_id = ?publish.message_id(), "operator alert published");
    Ok(())
}

/// Entry point — invoked by SNS publish from AWS Budgets.
///
/// UNPROVEN until deploy: the live `ec2:StopInstances` + `sns:Publish`
/// legs run only in a real Lambda. Errors are propagated (`?`) so the
/// Lambda Errors metric increments and SNS retries — the legacy re-raise
/// semantics.
pub async fn handle(event: Value) -> Result<Value, Error> {
    let instance_id = std::env::var("EC2_INSTANCE_ID").unwrap_or_default();
    let topic_arn = std::env::var("ALERTS_TOPIC_ARN").unwrap_or_default();
    if let Err(not_ok) = guard_instance_id(&instance_id) {
        return Ok(not_ok);
    }
    let latch_param = std::env::var("BUDGET_STOP_PARAM")
        .unwrap_or_else(|_| crate::budget_stop_latch::DEFAULT_BUDGET_STOP_PARAM.to_string());
    let config = crate::clients::sdk_config().await;
    run_killswitch(
        &config,
        &instance_id,
        &topic_arn,
        &latch_param,
        &event,
        Utc::now(),
    )
    .await
}

/// The kill-switch at an explicit instant: month check, then stop, latch and
/// page.
async fn run_killswitch(
    config: &aws_config::SdkConfig,
    instance_id: &str,
    topic_arn: &str,
    latch_param: &str,
    event: &Value,
    now_utc: DateTime<Utc>,
) -> Result<Value, Error> {
    let ec2 = crate::clients::ec2(config);
    let sns = crate::clients::sns(config);

    let budget_context = extract_budget_message(event);
    info!(
        context = %budget_context.chars().take(200).collect::<String>(),
        "budget kill triggered"
    );

    // 2026-12-24: the month first, the stop second. Before, a notice AWS sent
    // on the 1st or 2nd about the month that had just ended stopped the box in
    // a month it had not overspent.
    let published_at = notice_published_at(event, now_utc);
    if let Some(notice_month) = notice_for_an_ended_month(published_at, now_utc) {
        let current_month = billing_month_utc(now_utc);
        warn!(
            notice_month = %notice_month,
            current_month = %current_month,
            "budget notice is about an ended billing month; instance not stopped"
        );
        if topic_arn.is_empty() {
            // Nothing stopped and nobody told: fail, so the self-error alarm fires.
            error!(
                code = "LAMBDA-CONFIG-01",
                "ALERTS_TOPIC_ARN env var is empty — an ended-month budget notice cannot be reported"
            );
            return Err(Error::from("missing ALERTS_TOPIC_ARN"));
        }
        let payload =
            ended_month_payload(instance_id, &notice_month, &current_month, &budget_context);
        publish_alert(&sns, topic_arn, &payload).await?;
        return Ok(json!({
            "ok": true,
            "stopped": false,
            "instance_id": instance_id,
            "reason": "notice is about an ended billing month",
            "notice_month": notice_month,
        }));
    }

    // ec2:StopInstances is idempotent — stopping an already-stopped
    // instance returns the current state, not an error.
    let stop_result = ec2
        .stop_instances()
        .instance_ids(instance_id)
        .send()
        .await
        .inspect_err(|e| {
            error!(code = "LAMBDA-AWS-02", error = %aws_error_text(e), "ec2:StopInstances failed — instance may still be running");
        })?;
    let state_changes: Vec<StateTransition> = stop_result
        .stopping_instances()
        .iter()
        .map(|sc| StateTransition {
            instance_id: sc.instance_id().map(str::to_string),
            previous_state: sc
                .previous_state()
                .and_then(|s| s.name())
                .map(|n| n.as_str().to_string()),
            current_state: sc
                .current_state()
                .and_then(|s| s.name())
                .map(|n| n.as_str().to_string()),
        })
        .collect();
    info!(transitions = state_changes.len(), "ec2 stop requested");

    // Audit PR30: latch the stop for its UTC billing month. Written AFTER
    // the stop, bounded by a timeout so a slow SSM call can never hold the
    // page back, and a failure is reported in the page, never fatal. The
    // month is the notice's own, which the check above proved is this one.
    let month = killswitch_billing_month(published_at);
    let latch = tokio::time::timeout(
        std::time::Duration::from_secs(LATCH_WRITE_TIMEOUT_SECS),
        crate::clients::ssm(config)
            .put_parameter()
            .name(latch_param)
            .value(&month)
            .r#type(aws_sdk_ssm::types::ParameterType::String)
            .overwrite(true)
            .send(),
    )
    .await;
    let note = match latch {
        Ok(Ok(_)) => latch_note(Ok(&month)),
        Ok(Err(e)) => {
            // The full SDK error goes to the log only; the page names the
            // outcome, never AWS internals.
            error!(code = "LAMBDA-AWS-02", error = %aws_error_text(&e), param = %latch_param, "ssm:PutParameter for the budget-stop latch failed");
            latch_note(Err("SSM refused the write; see the Lambda log"))
        }
        Err(_) => {
            error!(code = "LAMBDA-AWS-02", param = %latch_param, timeout_secs = LATCH_WRITE_TIMEOUT_SECS, "ssm:PutParameter for the budget-stop latch timed out");
            latch_note(Err("the SSM write timed out"))
        }
    };

    if topic_arn.is_empty() {
        error!(
            code = "LAMBDA-CONFIG-01",
            instance_id = %instance_id,
            "ALERTS_TOPIC_ARN env var is empty — EC2 already stopped & latched, cannot send operator alert"
        );
        return Ok(missing_topic_after_stop(instance_id, &state_changes));
    }

    let mut payload = format_alert_payload(instance_id, &state_changes, &budget_context);
    payload.message.push_str(&note);
    // EC2 is already stopped if this fails, but the operator may not know:
    // the error reaches the Lambda self-error alarm.
    publish_alert(&sns, topic_arn, &payload).await?;

    Ok(success_result(instance_id, &state_changes))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- ExtractBudgetMessage (legacy: 3 tests) ----

    #[test]
    fn test_latch_note_reports_both_outcomes() {
        let ok = latch_note(Ok("2026-09"));
        assert!(ok.contains("Budget-stop latch set for 2026-09"));
        let failed = latch_note(Err("AccessDenied"));
        assert!(failed.contains("could NOT write the budget-stop latch (AccessDenied)"));
    }

    #[test]
    fn test_empty_event_returns_placeholder() {
        let out = extract_budget_message(&json!({}));
        assert!(out.contains("<no SNS Records>"));
    }

    #[test]
    fn test_typical_sns_envelope_extracts_subject_and_body() {
        let event = json!({
            "Records": [{
                "Sns": {
                    "Subject": "AWS Budgets: budget threshold ALARM",
                    "Message": "Budget Name: tv-prod-monthly-budget\nActual: $12.50",
                }
            }]
        });
        let out = extract_budget_message(&event);
        assert!(out.contains("AWS Budgets"));
        assert!(out.contains("tv-prod-monthly-budget"));
        assert!(out.contains("$12.50"));
    }

    #[test]
    fn test_long_message_truncates_under_telegram_cap() {
        let event = json!({
            "Records": [{"Sns": {"Subject": "x", "Message": "y".repeat(5000)}}]
        });
        let out = extract_budget_message(&event);
        assert!(out.contains("…(truncated)"));
        assert!(out.chars().count() < 1500);
    }

    // ---- FormatAlertPayload (legacy: 6 tests) ----

    fn one_transition(id: &str) -> Vec<StateTransition> {
        vec![StateTransition {
            instance_id: Some(id.to_string()),
            previous_state: Some("running".to_string()),
            current_state: Some("stopping".to_string()),
        }]
    }

    #[test]
    fn test_payload_subject_is_under_sns_99_char_limit() {
        let out = format_alert_payload("i-deadbeef", &one_transition("i-deadbeef"), "some context");
        assert!(truncate_subject(&out.subject).chars().count() <= 99);
        assert!(out.subject.chars().count() <= 99);
    }

    #[test]
    fn test_payload_includes_kill_switch_marker() {
        let out = format_alert_payload("i-x", &[], "ctx");
        assert!(out.subject.contains("BUDGET KILL-SWITCH ACTIVATED"));
        assert!(out.message.contains("BUDGET KILL-SWITCH ACTIVATED"));
    }

    #[test]
    fn test_payload_renders_state_transition() {
        let out = format_alert_payload("i-cafe", &one_transition("i-cafe"), "ctx");
        assert!(out.message.contains("i-cafe: running -> stopping"));
    }

    /// Audit B2 review (2026-11-13): the hourly guard now keeps the 8:30 AM
    /// start rule disabled while this month's stop holds, so deleting the
    /// latch alone no longer brings the box back next morning. The page must
    /// name both steps, latch first.
    #[test]
    fn test_regression_recovery_steps_name_the_latch_and_the_start_rule() {
        let out = format_alert_payload("i-abc", &one_transition("i-abc"), "ctx");
        let delete = out
            .message
            .find("aws ssm delete-parameter --name /tickvault-guard/<env>/budget-stop-month")
            .expect("latch delete step");
        let enable = out
            .message
            .find("aws events enable-rule --name tv-<env>-daily-start")
            .expect("start rule step");
        let restart = out
            .message
            .find("aws ec2 start-instances")
            .expect("restart step");
        assert!(delete < enable && enable < restart, "{}", out.message);
    }

    #[test]
    fn test_payload_handles_empty_state_changes() {
        let out = format_alert_payload("i-y", &[], "ctx");
        assert!(out.message.contains("<no state change reported>"));
        assert!(out.message.contains("Next steps:"));
    }

    #[test]
    fn test_payload_includes_cost_note_for_stopped_state() {
        let out = format_alert_payload("i-z", &[], "ctx");
        assert!(out.message.contains("aws-budget.md"));
    }

    #[test]
    fn test_payload_handles_missing_state_keys_gracefully() {
        // AWS APIs sometimes return partial responses on degraded paths.
        let partial = vec![StateTransition {
            instance_id: Some("i-no-state".to_string()),
            previous_state: None,
            current_state: None,
        }];
        let out = format_alert_payload("i-no-state", &partial, "ctx");
        assert!(out.message.contains("i-no-state"));
        assert!(out.message.contains("i-no-state: ? -> ?"));
        assert!(!out.message.contains("Traceback"));
    }

    // ---- LambdaHandlerGuards (legacy: 2 tests) ----
    // The legacy tests mutated module globals then called lambda_handler;
    // here the guard is a pure fn over the same two values — no process-env
    // mutation (test-parallelism-safe), same observable outcomes.

    #[test]
    fn test_missing_instance_id_returns_not_ok() {
        let out = guard_config("", "arn:aws:sns:ap-south-1:111:tv_alerts").unwrap_err();
        assert_eq!(out["ok"], json!(false));
        assert!(out["reason"].as_str().unwrap().contains("EC2_INSTANCE_ID"));
    }

    #[test]
    fn test_missing_topic_arn_returns_not_ok() {
        let out = guard_config("i-x", "").unwrap_err();
        assert_eq!(out["ok"], json!(false));
        assert!(out["reason"].as_str().unwrap().contains("ALERTS_TOPIC_ARN"));
    }

    // ---- Rust-side additions beyond the legacy suite ----

    #[test]
    fn test_guard_passes_with_both_set() {
        assert!(guard_config("i-x", "arn:aws:sns:ap-south-1:111:t").is_ok());
    }

    #[test]
    fn test_missing_subject_and_message_render_placeholders() {
        let event = json!({"Records": [{"Sns": {}}]});
        let out = extract_budget_message(&event);
        assert!(out.contains("<no subject>"));
        assert!(out.contains("<no message>"));
    }

    #[test]
    fn test_truncate_subject_is_char_boundary_safe() {
        let s = "₹".repeat(150); // multibyte chars
        let t = truncate_subject(&s);
        assert_eq!(t.chars().count(), 99);
    }

    #[test]
    fn test_success_result_shape() {
        let out = success_result("i-x", &one_transition("i-x"));
        assert_eq!(out["ok"], json!(true));
        assert_eq!(out["instance_id"], json!("i-x"));
        assert_eq!(
            out["stop_state_changes"][0]["PreviousState"]["Name"],
            json!("running")
        );
    }

    #[test]
    fn test_multiple_transitions_join_with_comma() {
        let mut v = one_transition("i-a");
        v.extend(one_transition("i-b"));
        let out = format_alert_payload("i-a", &v, "ctx");
        assert!(
            out.message
                .contains("i-a: running -> stopping, i-b: running -> stopping")
        );
    }

    #[test]
    fn test_guard_instance_id_and_missing_topic_after_stop() {
        assert!(guard_instance_id("").is_err());
        assert!(guard_instance_id("i-abc").is_ok());
        let out = missing_topic_after_stop("i-abc", &one_transition("i-abc"));
        assert_eq!(out["ok"], json!(false));
        assert_eq!(out["stopped"], json!(true));
        assert_eq!(out["instance_id"], json!("i-abc"));
        assert!(out["reason"].as_str().unwrap().contains("ALERTS_TOPIC_ARN"));
        assert_eq!(
            out["stop_state_changes"][0]["CurrentState"]["Name"],
            json!("stopping")
        );
    }

    #[test]
    fn test_extract_budget_message_handles_missing_and_truncation() {
        assert_eq!(extract_budget_message(&json!({})), "<no SNS Records>");
        let ev = json!({"Records": [{"Sns": {"Subject": "Subj", "Message": "Body"}}]});
        assert_eq!(extract_budget_message(&ev), "Subject: Subj\nBody");
        let long = json!({"Records": [{"Sns": {"Subject": "S", "Message": "x".repeat(1200)}}]});
        let out = extract_budget_message(&long);
        assert!(out.ends_with(" …(truncated)"));
    }

    #[test]
    fn test_format_alert_payload_includes_instance_transitions_and_context() {
        let p = format_alert_payload("i-1234", &one_transition("i-1234"), "threshold hit");
        assert_eq!(p.subject, "BUDGET KILL-SWITCH ACTIVATED");
        assert!(p.message.contains("i-1234: running -> stopping"));
        assert!(p.message.contains("threshold hit"));
    }

    #[test]
    fn test_guard_config_validates_instance_and_topic_in_order() {
        assert!(guard_config("i-1", "arn:aws:sns:ap-south-1:1:t").is_ok());
        assert_eq!(
            guard_config("", "").unwrap_err()["reason"],
            json!("missing EC2_INSTANCE_ID")
        );
        assert_eq!(
            guard_config("i-1", "").unwrap_err()["reason"],
            json!("missing ALERTS_TOPIC_ARN")
        );
    }

    #[test]
    fn test_w32_a5_08_payload_reports_r8g_large_mumbai_rates_not_stale_t4g_medium() {
        let out = format_alert_payload("i-r8g", &one_transition("i-r8g"), "ctx");
        assert!(
            out.message
                .contains("~Rs 2.6/hour while stopped (vs ~Rs 9.0/hour running)"),
            "expected updated r8g.large Mumbai rates in message:\n{}",
            out.message
        );
        assert!(
            !out.message.contains("0.51") && !out.message.contains("1.90"),
            "stale t4g.medium rates must not appear:\n{}",
            out.message
        );
    }

    // ---- 2026-12-24: the billing month is checked before the stop ----

    fn utc(y: i32, mo: u32, d: u32, h: u32) -> DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(y, mo, d, h, 0, 0).single().unwrap()
    }

    fn notice(timestamp: &str) -> Value {
        json!({"Records": [{"Sns": {
            "Subject": "AWS Budgets: tv has exceeded your alert threshold",
            "Message": "ACTUAL Amount: $62.12",
            "Timestamp": timestamp,
        }}]})
    }

    /// Runs the kill-switch against a loopback AWS account and returns its
    /// result with the operations and the published messages it sent.
    async fn run_at(
        topic_arn: &str,
        event: &Value,
        now_utc: DateTime<Utc>,
        fail: Vec<&'static str>,
    ) -> (Result<Value, Error>, Vec<String>, Vec<String>) {
        use crate::test_support::{Fleet, loopback_sdk_config, operations, recorded, start_fleet};
        let (endpoint, requests) = start_fleet(Fleet {
            fail,
            ..Fleet::default()
        })
        .await;
        let config = loopback_sdk_config(&endpoint).await;
        let out = run_killswitch(
            &config,
            "i-0loopback",
            topic_arn,
            "/tickvault-guard/prod/budget-stop-month",
            event,
            now_utc,
        )
        .await;
        let messages = recorded(&requests)
            .iter()
            .filter_map(|r| r.form_value("Message"))
            .collect();
        (out, operations(&requests), messages)
    }

    const TOPIC: &str = "arn:aws:sns:ap-south-1:111:tv_alerts";

    #[tokio::test]
    async fn test_regression_a_late_notice_for_last_month_never_stops_the_box() {
        // Published at 04:00 UTC on 1 January about December.
        let event = notice("2027-01-01T04:00:00.000Z");
        let (out, ops, messages) = run_at(TOPIC, &event, utc(2027, 1, 1, 4), Vec::new()).await;
        let out = out.expect("handled");
        assert_eq!(out["stopped"], json!(false));
        assert_eq!(out["notice_month"], json!("2026-12"));
        assert_eq!(ops, vec!["Publish"], "no stop and no latch write");
        assert!(messages[0].contains("was NOT stopped"), "{messages:?}");
        assert!(messages[0].contains("$62.12"), "{messages:?}");

        // Published on 31 December, delivered on 5 January.
        let event = notice("2026-12-31T23:50:00.000Z");
        let (out, ops, _) = run_at(TOPIC, &event, utc(2027, 1, 5, 9), Vec::new()).await;
        assert_eq!(out.expect("handled")["stopped"], json!(false));
        assert_eq!(ops, vec!["Publish"]);
    }

    #[tokio::test]
    async fn test_a_notice_for_the_current_month_still_stops_latches_and_pages() {
        let now = utc(2026, 12, 27, 9);
        // A readable time, and the fail-safe arm: no records, a bad time, a
        // time in the future or decades old.
        for event in [
            notice("2026-12-27T08:59:00.000Z"),
            json!({}),
            notice("not a time"),
            notice("2099-01-01T00:00:00.000Z"),
            notice("1970-01-01T00:00:00.000Z"),
        ] {
            let (out, ops, messages) = run_at(TOPIC, &event, now, Vec::new()).await;
            assert_eq!(out.expect("handled")["ok"], json!(true));
            assert_eq!(
                ops,
                vec!["StopInstances", "AmazonSSM.PutParameter", "Publish"],
                "{event}"
            );
            assert!(
                messages[0].contains("latch set for 2026-12"),
                "{messages:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_an_ended_month_notice_that_cannot_be_reported_is_an_error() {
        let event = notice("2027-01-01T04:00:00.000Z");
        let now = utc(2027, 1, 1, 4);
        let (out, ops, _) = run_at("", &event, now, Vec::new()).await;
        assert!(out.is_err());
        assert!(ops.is_empty(), "{ops:?}");
        let (out, ops, _) = run_at(TOPIC, &event, now, vec!["Publish"]).await;
        assert!(out.is_err());
        assert_eq!(ops, vec!["Publish"]);
    }

    /// 2026-12-24: a refused emergency stop logged only "service error".
    #[tokio::test]
    async fn test_regression_a_refused_stop_logs_the_aws_reason() {
        let captured = crate::test_support::Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        let _scope = tracing::subscriber::set_default(subscriber);
        let event = notice("2026-12-27T08:59:00.000Z");
        let (out, ops, _) =
            run_at(TOPIC, &event, utc(2026, 12, 27, 9), vec!["StopInstances"]).await;
        assert!(out.is_err());
        assert_eq!(ops, vec!["StopInstances"]);
        let log = captured.text();
        let line = log
            .lines()
            .find(|l| l.contains("ec2:StopInstances failed"))
            .expect("the failure is logged");
        assert!(line.contains("UnauthorizedOperation"), "{line}");
        assert!(line.contains("loopback refusal"), "{line}");
    }

    #[test]
    fn test_notice_published_at_and_notice_for_an_ended_month() {
        let now = utc(2026, 12, 4, 0);
        assert_eq!(
            notice_published_at(&notice("2026-12-03T23:00:00.000Z"), now),
            utc(2026, 12, 3, 23)
        );
        assert_eq!(notice_published_at(&json!({}), now), now);
        assert_eq!(notice_published_at(&notice("garbage"), now), now);
        assert_eq!(
            notice_published_at(&notice("2026-12-04T01:00:00.000Z"), now),
            now
        );
        // The first 72 hours (UTC days 1–3) belong to the month that just ended.
        let last_hour = utc(2026, 12, 3, 23);
        assert_eq!(
            notice_for_an_ended_month(last_hour, last_hour).as_deref(),
            Some("2026-11")
        );
        assert_eq!(notice_for_an_ended_month(now, now), None);
        assert_eq!(notice_for_an_ended_month(now, utc(2026, 12, 31, 23)), None);
    }

    #[test]
    fn test_ended_month_payload_names_both_months_and_fits_the_subject_limit() {
        let p = ended_month_payload("i-1", "2026-12", "2027-01", "ctx");
        assert!(p.subject.len() <= SNS_SUBJECT_MAX);
        assert!(p.message.contains("about 2026-12; it is now 2027-01"));
        assert!(p.message.contains("Instance i-1 was NOT stopped"));
        assert!(p.message.contains("from the 4th on"));
        assert!(p.message.ends_with("ctx"));
    }
}
