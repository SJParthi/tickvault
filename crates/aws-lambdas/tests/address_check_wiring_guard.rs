//! Wiring of the morning address check (owner Quote 68 step 3, 2026-12-24):
//! the schedule that calls it, exactly what its role may do, and the one
//! value the app and the Lambda share.

#![cfg(test)]

use std::path::PathBuf;

const WATCHDOG_TF: &str = "deploy/aws/terraform/start-watchdog-lambda.tf";
const STATUS_ARN_TAIL: &str = "parameter/tickvault/${var.environment}/feed-address-status";

fn read(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {} failed: {e}", path.display()))
}

/// Comment lines removed, every run of spaces collapsed to one.
fn code_only(body: &str) -> String {
    body.lines()
        .filter(|l| {
            let t = l.trim_start();
            !(t.starts_with('#') || t.starts_with("//"))
        })
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One terraform resource, from its header to the next top-level one.
fn resource<'a>(tf: &'a str, header: &str) -> &'a str {
    let start = tf
        .find(header)
        .unwrap_or_else(|| panic!("`{header}` not found"));
    let rest = &tf[start..];
    let end = ["\nresource ", "\noutput ", "\nlocals "]
        .iter()
        .filter_map(|next| rest[1..].find(next))
        .min()
        .map_or(rest.len(), |at| at + 1);
    &rest[..end]
}

/// The policy statement that carries `action`: the text between the statement
/// openings around it.
fn statement<'a>(policy: &'a str, action: &str) -> &'a str {
    let at = policy
        .find(action)
        .unwrap_or_else(|| panic!("`{action}` is not granted"));
    let start = policy[..at].rfind("\n{\n").unwrap_or(0);
    let end = policy[at..]
        .find("\n{\n")
        .map_or(policy.len(), |next| at + next);
    &policy[start..end]
}

/// The UTC minutes of day a `cron(m/step h1-h2 ? * MON-FRI *)` rule fires at.
fn fire_minutes(expression: &str) -> Vec<u32> {
    let inner = expression
        .trim_start_matches("cron(")
        .trim_end_matches(')')
        .split_whitespace()
        .collect::<Vec<_>>();
    assert_eq!(&inner[2..], ["?", "*", "MON-FRI", "*"], "{expression}");
    let (first, step) = inner[0].split_once('/').expect("a stepped minute");
    let (from, to) = inner[1].split_once('-').expect("an hour range");
    let number = |s: &str| s.parse::<u32>().expect("a number");
    let mut out = Vec::new();
    for hour in number(from)..=number(to) {
        let mut minute = number(first);
        while minute < 60 {
            out.push(hour * 60 + minute);
            minute += number(step);
        }
    }
    out
}

#[test]
fn the_check_runs_every_five_minutes_and_three_times_in_the_last_window() {
    use tickvault_aws_lambdas::address_check::{
        FIRST_RUN_OPEN_IST_MINUTES, PERMISSION_TEST_MINUTES, PROOF_WINDOW_CLOSE_IST_MINUTES,
        PROOF_WINDOW_OPEN_IST_MINUTES,
    };
    let tf = code_only(&read(WATCHDOG_TF));
    let rule = resource(
        &tf,
        "resource \"aws_cloudwatch_event_rule\" \"start_watchdog_address_check\" {",
    );
    // Quote 73 (2026-12-30): fixed Elastic IP released (`enable_eip = false`),
    // so the address-check rule is DISABLED while its schedule/target/permission
    // remain wired for quick re-enablement if the EIP is restored.
    assert!(
        rule.contains("state = \"DISABLED\""),
        "Quote 73 disables start_watchdog_address_check while enable_eip = false:\n{rule}"
    );
    let vars_tf = code_only(&read("deploy/aws/terraform/variables.tf"));
    let enable_eip_block = vars_tf
        .split_once("variable \"enable_eip\" {")
        .and_then(|(_, rest)| rest.split_once("\nvariable "))
        .map_or_else(
            || {
                vars_tf
                    .split_once("variable \"enable_eip\" {")
                    .expect("variables.tf must declare enable_eip")
                    .1
            },
            |(b, _)| b,
        );
    assert!(
        enable_eip_block.contains("default = false"),
        "Quote 73 requires enable_eip default = false:\n{enable_eip_block}"
    );
    let expression = rule
        .lines()
        .find_map(|l| l.strip_prefix("schedule_expression = \""))
        .and_then(|l| l.strip_suffix('"'))
        .expect("a schedule");
    let ist: Vec<u32> = fire_minutes(expression)
        .into_iter()
        .map(|utc| utc + 330)
        .collect();
    assert_eq!(ist.first(), Some(&(8 * 60 + 31)), "first run 08:31 IST");
    assert_eq!(
        ist.last(),
        Some(&(24 * 60 + 26)),
        "last run 00:26 IST D+1 (preserved schedule for EIP re-enablement)"
    );
    assert!(ist.windows(2).all(|w| w[1] - w[0] == 5), "{ist:?}");
    // The runs that may attach on a missing proof.
    let deciding: Vec<u32> = ist
        .iter()
        .copied()
        .filter(|m| (PROOF_WINDOW_OPEN_IST_MINUTES..=PROOF_WINDOW_CLOSE_IST_MINUTES).contains(m))
        .collect();
    assert_eq!(deciding, [8 * 60 + 46, 8 * 60 + 51, 8 * 60 + 56]);
    // Exactly one permission test in each UTC hour (hours 3..=18 = 16 hours).
    let tests = fire_minutes(expression)
        .iter()
        .filter(|m| *m % 60 < PERMISSION_TEST_MINUTES)
        .count();
    assert_eq!(tests, 16);
    // Exactly one run may return an error for a standing problem, or the
    // errors alarm stays red and hides a server that did not start.
    let first_runs: Vec<u32> = ist
        .iter()
        .copied()
        .filter(|m| {
            (FIRST_RUN_OPEN_IST_MINUTES..FIRST_RUN_OPEN_IST_MINUTES + PERMISSION_TEST_MINUTES)
                .contains(m)
        })
        .collect();
    assert_eq!(first_runs, [8 * 60 + 31]);
    // On a Muhurat date `muhurat_check` runs the same check at 08:30 IST
    // (03:00 UTC) too: a weekend date has a first run as well.
    let muhurat = resource(
        &tf,
        "resource \"aws_cloudwatch_event_rule\" \"start_watchdog_muhurat_check\" {",
    );
    assert!(muhurat.contains("\"cron(0/15 0-18 %d %d ? %s)\""));
    assert_eq!(FIRST_RUN_OPEN_IST_MINUTES, 3 * 60 + 330);

    let target = resource(
        &tf,
        "resource \"aws_cloudwatch_event_target\" \"start_watchdog_address_check\" {",
    );
    assert!(target.contains("input = jsonencode({ mode = \"address_check\" })"));
    assert!(target.contains("arn = aws_lambda_function.start_watchdog.arn"));
    let permission = resource(
        &tf,
        "resource \"aws_lambda_permission\" \"start_watchdog_address_check\" {",
    );
    assert!(
        permission
            .contains("source_arn = aws_cloudwatch_event_rule.start_watchdog_address_check.arn")
    );
}

#[test]
fn the_role_can_attach_that_one_address_to_that_one_server_and_nothing_else() {
    let tf = code_only(&read(WATCHDOG_TF));
    let policy = resource(&tf, "resource \"aws_iam_role_policy\" \"start_watchdog\" {");
    for banned in [
        "AllocateAddress",
        "ReleaseAddress",
        "DisassociateAddress",
        "ec2:*",
        "ssm:PutParameter",
    ] {
        assert!(!policy.contains(banned), "the role must not carry {banned}");
    }
    let attach = statement(policy, "\"ec2:AssociateAddress\"");
    assert!(attach.contains("Action = [\"ec2:AssociateAddress\"]"));
    for target in [
        "aws_eip.tv_app[*].arn,",
        ":instance/${aws_instance.tv_app.id}\"",
        ":network-interface/${aws_instance.tv_app.primary_network_interface_id}\"",
    ] {
        assert!(attach.contains(target), "missing {target} in {attach}");
    }
    assert!(!attach.contains("Resource = \"*\""), "{attach}");
    assert_eq!(attach.matches("arn:aws:ec2:").count(), 2, "{attach}");
    let look = statement(policy, "\"ec2:DescribeAddresses\"");
    assert!(look.contains("Action = [\"ec2:DescribeInstances\", \"ec2:DescribeAddresses\"]"));
    assert!(statement(policy, "\"ssm:GetParameter\"").contains(STATUS_ARN_TAIL));
}

#[test]
fn the_kept_address_and_the_proof_reach_every_reader() {
    use tickvault_aws_lambdas::address_check::{
        DEFAULT_FEED_ADDRESS_PARAM, FEED_ADDRESS_PARAM_ENV, KEPT_EIP_ALLOCATION_ID_ENV,
    };
    use tickvault_aws_lambdas::waste_check::KEPT_EIP_QUIET_UNTIL_ENV;
    let watchdog = code_only(&read(WATCHDOG_TF));
    let waste = code_only(&read("deploy/aws/terraform/waste-check-lambda.tf"));
    let kept =
        format!("{KEPT_EIP_ALLOCATION_ID_ENV} = var.enable_eip ? aws_eip.tv_app[0].id : \"\"");
    assert!(watchdog.contains(&kept) && waste.contains(&kept));
    assert!(waste.contains(&format!(
        "{KEPT_EIP_QUIET_UNTIL_ENV} = var.kept_eip_quiet_until"
    )));
    assert!(watchdog.contains(&format!(
        "{FEED_ADDRESS_PARAM_ENV} = \"/tickvault/${{var.environment}}/feed-address-status\""
    )));
    assert_eq!(
        DEFAULT_FEED_ADDRESS_PARAM,
        "/tickvault/prod/feed-address-status"
    );

    // The server's role may write it, by exact name.
    let main = code_only(&read("deploy/aws/terraform/main.tf"));
    assert!(statement(&main, "\"ssm:PutParameter\"").contains(STATUS_ARN_TAIL));
}

/// The app writes the value and this crate parses it; the two crates share no
/// code, so both test files carry the same literal.
#[test]
fn the_app_and_the_lambda_agree_on_the_stored_value() {
    let app = read("crates/app/src/feed_address_proof.rs");
    assert!(app.contains("format!(\"/tickvault/{environment}/feed-address-status\")"));
    for state in ["ok", "refused", "refused_partial", "trying"] {
        let golden = format!(r#"{{"v":1,"state":"{state}","written_unix":1798104590}}"#);
        assert!(app.contains(&golden), "the app's golden test lost {golden}");
        assert!(
            tickvault_aws_lambdas::address_check::parse_status(&golden).is_some(),
            "{golden}"
        );
    }
}

/// The app feeds the proof from the lifecycle forwarder: an unwired proof
/// would read as "no proof" every morning.
#[test]
fn the_app_feeds_the_proof() {
    let forwarder = code_only(&read("crates/app/src/ws_audit_consumer.rs"));
    for needle in [
        "crate::feed_address_proof::FeedAddressReporter::from_process_env()",
        "address.on_event(&event, sockets_stopping());",
        "address.on_tick(false);",
    ] {
        assert!(forwarder.contains(needle), "missing `{needle}`");
    }
    // Both judgements look for a lost event first, or a lost disconnect reads
    // as a socket still up and becomes a false `ok`.
    let proof = code_only(&read("crates/app/src/feed_address_proof.rs"));
    assert_eq!(
        proof
            .matches("self.check_for_lost_events(lifecycle_audit_drops());")
            .count(),
        2
    );
}

/// The rule text, the runbook and the code name the same last minute, and the
/// known gap (contract sockets refused after the first one is in) is written
/// down wherever a reader would look for it.
#[test]
fn the_rules_and_the_runbook_say_what_the_code_does() {
    use tickvault_aws_lambdas::address_check::PROOF_WINDOW_CLOSE_IST_MINUTES;
    let close = format!(
        "{:02}:{:02}",
        PROOF_WINDOW_CLOSE_IST_MINUTES / 60,
        PROOF_WINDOW_CLOSE_IST_MINUTES % 60
    );
    let section = |rel: &str, from: &str| {
        let body = read(rel);
        let at = body
            .rfind(from)
            .unwrap_or_else(|| panic!("`{from}` not in {rel}"));
        // To the next section of the full file, or the next entry of the stub.
        let rest = &body[at..];
        let end = ["\n### ", "\n- \"20"]
            .iter()
            .filter_map(|next| rest.find(next))
            .min()
            .unwrap_or(rest.len());
        rest[..end].to_string()
    };
    const TITLE: &str = "2026-12-24 (SECOND) — THE FIXED PUBLIC ADDRESS";
    let full = section(
        "docs/claude-rules-full/project/websocket-connection-scope-lock.md",
        TITLE,
    );
    let stub = section(
        ".claude/rules/project/websocket-connection-scope-lock.md",
        TITLE,
    );
    let runbook = read("docs/runbooks/eip-release.md");
    for (name, text) in [
        ("scope lock", &full),
        ("its stub", &stub),
        ("runbook", &runbook),
    ] {
        assert!(
            text.contains(&format!("after {close}")) || text.contains(&format!("After {close}")),
            "{name} must say a missing proof never attaches after {close}"
        );
        assert!(!text.contains("08:58"), "{name} still names the old window");
        assert!(
            text.contains("refused_partial") && text.contains("09:09"),
            "{name} must state that refused contract sockets are not acted on"
        );
        assert!(
            text.contains("running app"),
            "{name}: the acceptance is remembered per app process, not per server start"
        );
    }
    // The person on the first detached morning, and the server's own stops.
    for needle in [
        "09:09 to 09:15",
        "keep-alive-until",
        "refused_partial",
        "renew_lapsed",
        "prevent_destroy",
        "do not start A2",
    ] {
        assert!(runbook.contains(needle), "runbook lost `{needle}`");
    }
    // Quote 73 (2026-12-30): `start_watchdog_errors` was removed under the
    // 10-alarm Free Tier cap; `start_watchdog_not_invoked` (Slot #10) remains.
    let watchdog = code_only(&read(WATCHDOG_TF));
    assert!(
        !watchdog.contains("resource \"aws_cloudwatch_metric_alarm\" \"start_watchdog_errors\""),
        "Quote 73 removed start_watchdog_errors under the 10-alarm free tier"
    );
    let not_invoked = resource(
        &watchdog,
        "resource \"aws_cloudwatch_metric_alarm\" \"start_watchdog_not_invoked\" {",
    );
    assert!(not_invoked.contains("metric_name = \"Invocations\""));
}

#[test]
fn guard_self_test_reads_a_schedule_and_a_statement() {
    assert_eq!(
        fire_minutes("cron(50/5 3-4 ? * MON-FRI *)"),
        [230, 235, 290, 295]
    );
    let policy = "x\n{\nAction = [\"a:One\"]\n},\n{\nAction = [\"a:Two\"]\nResource = \"r\"\n},";
    assert!(!statement(policy, "a:One").contains("a:Two"));
    assert!(statement(policy, "a:Two").contains("Resource = \"r\""));
    assert!(!statement(policy, "a:Two").contains("a:One"));
}
