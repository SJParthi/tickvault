//! The late-start re-arm of the market-hours alarms is wired end to end
//! (2026-12-24): a box that comes up after the 09:20 IST open must not run the
//! session with its app-death alarms disarmed. The decision itself is tested
//! in `market_hours_gate/rearm.rs`; this pins the schedule, the event and the
//! read permission, without which that code never runs.

#![cfg(test)]

use std::path::PathBuf;

/// The gate's terraform with comments dropped and whitespace squeezed.
fn terraform() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../deploy/aws/terraform/market-hours-liveness-alarm.tf");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {} failed: {e}", path.display()))
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One top-level resource block, bounded by its closing brace.
fn block<'a>(tf: &'a str, kind: &str) -> &'a str {
    let header = format!("resource \"{kind}\" \"tv_market_hours_liveness_rearm\" {{");
    let start = tf
        .find(&header)
        .unwrap_or_else(|| panic!("terraform is missing `{header}`"));
    let end = tf[start..].find("\n}").map_or(tf.len(), |i| start + i);
    &tf[start..end]
}

#[test]
fn test_regression_the_gate_re_arms_during_the_session() {
    let tf = terraform();
    let rule = block(&tf, "aws_cloudwatch_event_rule");
    // 09:30 to 15:20 IST, weekdays: after the 09:20 open, before the 15:45 close.
    assert!(
        rule.contains("schedule_expression = \"cron(0/10 4-9 ? * MON-FRI *)\""),
        "{rule}"
    );
    assert!(rule.contains("state = \"ENABLED\""), "{rule}");

    let target = block(&tf, "aws_cloudwatch_event_target");
    for needle in [
        "rule = aws_cloudwatch_event_rule.tv_market_hours_liveness_rearm.name",
        "arn = aws_lambda_function.tv_market_hours_liveness_gate.arn",
        "input = jsonencode({ mode = \"open\", rearm = true })",
    ] {
        assert!(target.contains(needle), "missing `{needle}` in {target}");
    }

    let permission = block(&tf, "aws_lambda_permission");
    assert!(
        permission
            .contains("source_arn = aws_cloudwatch_event_rule.tv_market_hours_liveness_rearm.arn"),
        "{permission}"
    );
}

#[test]
fn test_the_gate_may_read_which_alarms_are_disarmed() {
    assert!(
        terraform().contains("Action = [\"cloudwatch:DescribeAlarms\"]"),
        "without cloudwatch:DescribeAlarms every re-arm check reads nothing and arms nothing"
    );
}
