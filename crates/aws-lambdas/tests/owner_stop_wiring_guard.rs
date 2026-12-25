//! Build-failing ratchet (operator Quote 69 row 10, 2026-12-25: "If you stop
//! the server yourself, it stays off until you start it"). Runs the shell legs
//! of the stopped-by-owner note as written, with fake AWS: the autopilot's
//! stopped-server branch and `aws-control.yml`'s stop and start. The Rust legs
//! are tested beside their code (`owner_stop`, `start_watchdog`,
//! `operator_control`).

#![cfg(test)]
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::{Command, Output};

use tickvault_aws_lambdas::owner_stop::{
    DAILY_START_RULE_ENV, DEFAULT_OWNER_STOP_PARAM, OWNER_STARTED, OWNER_STOP_PARAM_ENV,
};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    let path = root().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {} failed: {e}", path.display()))
}

fn between<'a>(text: &'a str, from: &str, to: &str) -> &'a str {
    let start = text.find(from).unwrap_or_else(|| panic!("lost `{from}`"));
    let end = text[start..]
        .find(to)
        .unwrap_or_else(|| panic!("lost `{to}`"));
    &text[start..start + end + to.len()]
}

/// Runs shell from the repository root, where the scripts run.
fn bash(script: &str, env: &[(&str, &str)]) -> Output {
    let mut command = Command::new("bash");
    command
        .args(["--noprofile", "--norc", "-c", script])
        .current_dir(root());
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("bash runs")
}

/// Monday 2026-12-28, 10:00 IST, a trading day.
const CLOCK: &str = r#"
date() {
  case "$*" in
    +%F | '-u -d -3 hours +%F') echo 2026-12-28;;
    +%H%M) echo 1000;;
    '-u +%Y-%m') echo 2026-12;;
    *) command date "$@";;
  esac
}
"#;

#[test]
fn autopilot_leaves_a_server_its_owner_stopped() {
    let sh = read("scripts/aws-autopilot.sh");
    let owner = between(&sh, "owner_keeps_it_off() {", "\n}\n");
    let stopped = between(
        &sh,
        "elif [ \"$STATE\" = \"stopped\" ]; then",
        "\n  STATE=\"stopped\"\n",
    );
    let script = format!(
        "set -uo pipefail\nREGION=r; INSTANCE_ID=i; ENVIRONMENT=prod; STATE=stopped\n{CLOCK}\n{}\n\
         {owner}\nif false; then :\n{stopped}fi\n",
        r#"
aws() {
  case "$*" in
    *owner-stop-day*) [ -n "$NOTE" ] || return 254; echo "$NOTE";;
    *'describe-rule '*'--name tv-prod-daily-start '*) [ -n "$RULE" ] || return 254; echo "$RULE";;
    *holiday-stop-date*) return 254;;
    *budget-stop-month*) echo ParameterNotFound >&2; return 254;;
    *describe-instances*) [ -n "$LAUNCHED" ] || return 254; echo "$LAUNCHED";;
    *start-instances*) echo STARTED >&2;;
    *) echo "unexpected: $*" >&2; exit 97;;
  esac
}
is_box_up_window() { return 0; }
diagnose_eventbridge_start() { echo BLAMED; }
note_ok() { echo "OK $1"; }
note_heal() { echo "HEAL $1"; }
note_issue() { echo "ISSUE $1"; }
"#
    );
    let friday = "2026-12-25T03:00:21+00:00";
    for (note, launched, rule, held) in [
        ("2026-12-28", friday, "ENABLED", true),
        ("2026-12-28", "", "", true),
        // The next 08:30 start ended yesterday's stop, unless it is off.
        ("2026-12-27", friday, "ENABLED", false),
        ("2026-12-27", friday, "DISABLED", true),
        ("2026-12-27", friday, "", false),
        // Launched since: the note ended, and a schedule switched off later (a
        // budget stop does it too) does not bring it back.
        ("2026-12-24", friday, "DISABLED", false),
        ("2026-12-25", friday, "DISABLED", true),
        ("2026-12-27", "", "DISABLED", false),
        // Started again, no note, or an unreadable one.
        (OWNER_STARTED, friday, "DISABLED", false),
        ("", friday, "DISABLED", false),
    ] {
        let env = [("NOTE", note), ("LAUNCHED", launched), ("RULE", rule)];
        let output = bash(&script, &env);
        let said = String::from_utf8_lossy(&output.stdout).into_owned();
        let row = (note, launched, rule);
        assert!(output.status.success(), "{row:?}: {output:?}");
        assert_eq!(
            said.contains("the owner stopped it"),
            held,
            "{row:?}: {said}"
        );
        assert_eq!(said.contains("HEAL started"), !held, "{row:?}: {said}");
        // No false "the 08:30 start failed", which paged and failed the run.
        assert_eq!(said.contains("BLAMED"), !held, "{row:?}: {said}");
        assert!(!said.contains("ISSUE"), "{row:?}: {said}");
    }
    assert!(
        sh.contains("if ! is_box_up_window || owner_keeps_it_off || "),
        "a server still stopping on the owner's order is not an issue either"
    );
}

/// One step of `aws-control.yml` as GitHub runs it (`bash -e`).
fn control_step(name: &str) -> String {
    let workflow = read(".github/workflows/aws-control.yml");
    let (_, tail) = workflow
        .split_once(&format!("\n      - name: {name}\n"))
        .unwrap_or_else(|| panic!("aws-control.yml lost the step `{name}`"));
    let step = tail.split("\n      - name:").next().unwrap_or_default();
    let (_, run) = step.split_once("\n        run: |\n").expect("step script");
    let body: String = run
        .lines()
        .take_while(|line| line.is_empty() || line.starts_with("          "))
        .map(|line| format!("{}\n", line.trim_start()))
        .collect();
    format!(
        "set -e\n{}",
        body.replace("${{ steps.iid.outputs.id }}", "i-1")
    )
}

#[test]
fn the_control_workflow_stores_and_clears_the_note() {
    let fakes =
        "aws() {\n  echo \"AWS $*\"\n  case \"$1 $2\" in \"$FAILS\") return 254;; esac\n}\n";
    let put = |value: &str| {
        format!(
            "AWS ssm put-parameter --region r --name {DEFAULT_OWNER_STOP_PARAM} --type String \
             --overwrite --value {value}\n"
        )
    };
    let run = |step: &str, fails: &str| {
        // The steps drop or capture the output of these calls, stderr too, so
        // record on a copy of stderr of its own.
        let fakes = fakes.replace("echo \"AWS $*\"", "echo \"AWS $*\" >&9");
        let script = format!(
            "exec 9>&2\n{fakes}{CLOCK}sleep() {{ :; }}\n{}",
            control_step(step)
        );
        let output = bash(&script, &[("FAILS", fails), ("AWS_REGION", "r")]);
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let (ok, calls) = run("stop", "none");
    assert!(ok && calls.contains(&put("2026-12-28")), "{calls}");
    // AWS refused the stop: the server is up, so no note.
    let (ok, calls) = run("stop", "ec2 stop-instances");
    assert!(!ok && !calls.contains("put-parameter"), "{calls}");
    // Stopped without a note: the run says so in red, after the stop.
    let (ok, calls) = run("stop", "ssm put-parameter");
    assert!(
        !ok && calls.contains("ec2 wait instance-stopped"),
        "{calls}"
    );

    let (ok, calls) = run("start", "none");
    assert!(ok, "{calls}");
    let cleared = calls
        .find(&put(OWNER_STARTED))
        .expect("start clears the note");
    assert!(cleared < calls.find("ec2 start-instances").expect("start"));
    // A note that cannot be cleared never keeps the server off.
    let (ok, calls) = run("start", "ssm put-parameter");
    assert!(ok && calls.contains("ec2 wait instance-running"), "{calls}");
}

#[test]
fn every_leg_uses_the_same_parameter_and_may_reach_it() {
    let tail = DEFAULT_OWNER_STOP_PARAM.strip_prefix("/tickvault-guard/prod/");
    let tail = tail.expect("outside the prefix the box itself may write");
    let path = format!("/tickvault-guard/${{var.environment}}/{tail}");
    let tf = |name: &str| read(&format!("deploy/aws/terraform/{name}"));

    let watchdog = tf("start-watchdog-lambda.tf");
    let portal = tf("operator-control-lambda.tf");
    let oidc = tf("oidc.tf");
    for (name, body) in [("start watchdog", &watchdog), ("portal", &portal)] {
        assert!(body.contains(&format!("= \"{path}\"")), "{name} env");
        assert!(body.contains(OWNER_STOP_PARAM_ENV), "{name} env");
        assert!(body.contains(&format!("parameter{path}\"")), "{name} IAM");
    }
    // The GitHub role reads it (autopilot, deploy) and writes it (control).
    assert_eq!(oidc.matches(&format!("parameter{path}\"")).count(), 2);
    let note = between(&portal, "sid       = \"WriteOwnerStopNote\"", "\n  }\n");
    assert!(note.contains("[\"ssm:PutParameter\"]"), "{note}");

    // The rule whose DISABLED state keeps an older stop.
    assert!(watchdog.contains(&format!(
        "{DAILY_START_RULE_ENV} = aws_cloudwatch_event_rule.daily_start.name"
    )));
    let rule = between(&watchdog, "[\"events:DescribeRule\"]", "\n      },");
    assert!(rule.contains("Resource = aws_cloudwatch_event_rule.daily_start.arn"));
}
