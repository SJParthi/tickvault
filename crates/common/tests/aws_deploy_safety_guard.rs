//! Execute the actual deployment and Terraform stop-fence steps with fake AWS.
//! No cloud calls, activation, inherited-environment clearing, or real host edits.
#![cfg(test)]
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
static NEXT: AtomicU64 = AtomicU64::new(0);

fn workflow_file(name: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    fs::read_to_string(root.join("../../.github/workflows").join(name)).unwrap()
}

fn workflow() -> String {
    workflow_file("deploy-aws.yml")
}

fn step_run(source: &str, marker: &str) -> String {
    let script = step_script(source, marker);
    assert!(!script.contains("${{"), "fixture must execute actual shell");
    script
}

/// The step's shell as written, `${{ }}` expressions included.
fn step_script(source: &str, marker: &str) -> String {
    let (_, tail) = source.split_once(marker).expect("known deployment step");
    let step = tail.split("\n      - name:").next().unwrap();
    let (_, body) = step.split_once("\n        run: |\n").expect("step script");
    let script = body
        .lines()
        // The block ends at the first line indented less than its body: a
        // step that closes its job is followed by the next job, not a step.
        .take_while(|line| line.trim().is_empty() || line.starts_with("          "))
        .map(|line| line.strip_prefix("          ").unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!script.trim().is_empty());
    script
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "tickvault-deploy-guard-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::create_dir(path.join("bin")).unwrap();
        let fixture = Self(path);
        fixture.script("aws", AWS);
        fixture.script("date", DATE);
        fixture.script("sleep", "exit 0\n");
        fixture
    }
    fn script(&self, name: &str, body: &str) {
        let path = self.0.join("bin").join(name);
        fs::write(&path, format!("#!/bin/bash -p\nset -euo pipefail\n{body}")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fn command(&self, script: &str) -> Command {
        let mut command = Command::new("bash");
        command
            .args(["--noprofile", "--norc", "-p", "-c", script])
            .current_dir(&self.0)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("bin").display()),
            )
            .env("FIXTURE", &self.0)
            .env("GITHUB_ENV", self.0.join("environment"))
            .env("GITHUB_OUTPUT", self.0.join("outputs"))
            .env("REGION", "ap-south-1")
            .env("AWS_REGION_EFF", "ap-south-1")
            .env("IID", "i-owned-fixture")
            .env("DEPLOY_ORIGIN", "workflow_dispatch")
            .env("DEPLOY_SHA", SHA)
            .env("BUDGET_MODE", "absent")
            .env("HOLIDAY_MODE", "absent")
            .env("TICKVAULT_TEST_REAL_SSM", "0")
            .env("AWS_EC2_METADATA_DISABLED", "true");
        // Preserve runtime, identity, proxy and CA guards. Only these four
        // approved provider secrets are removed from the owned child fixture.
        for key in [
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "TICKVAULT_OPERATOR_KEY",
        ] {
            command.env_remove(key);
        }
        command
    }
    fn ensure(&self, budget: &str, holiday: &str) -> Output {
        self.command(&step_run(
            &workflow(),
            "- name: Ensure instance running (self-start + wait for SSM online)",
        ))
        .env("BUDGET_MODE", budget)
        .env("HOLIDAY_MODE", holiday)
        .output()
        .unwrap()
    }
    fn text(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }
    fn ssm_commands(&self) -> Vec<String> {
        let output = self
            .command(&step_run(&workflow(), "        id: ssm\n"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let payload = self.text("parameters");
        serde_json::from_str(payload.strip_prefix("commands=").unwrap()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const DATE: &str = r#"
case "$*" in
  '+%u %H%M')
    # A delayed SSM lookup can cross the scheduled EC2 stop.
    # Default 02:00 IST Mon is outside the 08:30-00:35 IST up-window (Quote 71).
    clock=${INITIAL_CLOCK:-"1 0200"}
    if grep -q '^ssm get-parameter$' "$FIXTURE/calls"; then clock=${AFTER_FENCES_CLOCK:-"$clock"}; fi
    echo "$clock";;
  '+%u') echo "${IST_DOW:-1}";;
  '+%H%M') echo "${IST_HHMM:-0200}";;
  '-u +%Y-%m') echo "${UTC_MONTH:-2026-11}";;
  '+%F') echo "${IST_DATE:-2026-11-02}";;
  '-u -d -3 hours +%F'|'-u -d +4 hours 55 minutes +%F') echo "${SESSION_DAY:-2026-11-02}";;
  *) exec /usr/bin/date "$@";;
esac
"#;

const AWS: &str = r#"
printf '%s\n' "$1 $2" >> "$FIXTURE/calls"
case "$1 $2" in
  'ec2 describe-instances') if [ -f "$FIXTURE/started" ] || [ "${INITIAL_STATE:-stopped}" = running ]; then echo running; else echo stopped; fi;;
  'ec2 start-instances') printf started > "$FIXTURE/started";;
  'ssm describe-instance-information') echo Online;;
  'ssm send-command')
    while [ "$#" -gt 0 ]; do
      if [ "$1" = --parameters ]; then printf '%s' "$2" > "$FIXTURE/parameters"; break; fi
      shift
    done
    echo owned-command;;
  'ssm get-parameter')
    mode="$BUDGET_MODE"; past=2026-10; current=2026-11; invalid=2026-13; five=10000-01
    case "$*" in *holiday-stop-date*) mode="$HOLIDAY_MODE"; past=2026-11-01; current=2026-11-02; invalid=2026-02-30; five=10000-01-01;; esac
    missing='An error occurred (ParameterNotFound) when calling the GetParameter operation: PRIVATE_MARKER'
    case "$mode" in
      absent) echo "$missing" >&2; exit 254;;
      absent_v1) echo "$missing" >&2; exit 255;;
      absent_cli_v2) printf '\naws: [ERROR]: %s\n' "$missing" >&2; exit 254;;
      old) echo "$past";;
      released) case "$*" in *holiday-stop-date*) exit 99;; *) echo released-2026-10;; esac;;
      released_invalid) case "$*" in *holiday-stop-date*) exit 99;; *) echo released-2026-13;; esac;;
      released_holiday) case "$*" in *holiday-stop-date*) echo released-2026-11;; *) exit 99;; esac;;
      released_holiday_date) case "$*" in *holiday-stop-date*) echo released-2026-11-03;; *) exit 99;; esac;;
      future) echo 2026-12;;
      current) echo "$current";;
      empty) :;;
      none) echo None;;
      whitespace) echo " $past";;
      trailing_newline) printf '%s\n\n' "$past";;
      oversized_newlines) printf '%s' "$past"; printf '%5000s' '' | tr ' ' '\n';;
      oversized_multibyte_error) printf '%s' "$missing" >&2; printf '\303\251%.0s' {1..2100} >&2; exit 254;;
      oversized_missing_newlines) printf '%s' "$missing" >&2; printf '%5000s' '' | tr ' ' '\n' >&2; exit 254;;
      multiple) printf '%s\n%s\n' "$past" "$current";;
      invalid) echo "$invalid";;
      five_digit_year) echo "$five";;
      nul) printf '%s\000' "$past";;
      denied) echo 'An error occurred (AccessDeniedException) when calling the GetParameter operation: PRIVATE_MARKER ParameterNotFound' >&2; exit 254;;
      denied_cli_v2) echo 'aws: [ERROR]: An error occurred (AccessDeniedException) when calling the GetParameter operation: PRIVATE_MARKER ParameterNotFound' >&2; exit 254;;
      throttled) echo 'An error occurred (ThrottlingException) when calling the GetParameter operation: PRIVATE_MARKER' >&2; exit 254;;
      timeout) echo "$missing" >&2; exit 124;;
      terminated) echo "$missing" >&2; exit 143;;
      misleading) echo "$missing" >&2; exit 1;;
      prefix) echo "PRIVATE_MARKER $missing" >&2; exit 254;;
      oversized) printf '%05000d' 0;;
      oversized_error) printf '%s%05000d' "$missing" 0 >&2; exit 254;;
      *) exit 99;;
    esac;;
  *) exit 98;;
esac
"#;

#[test]
fn test_regression_deploy_confirmed_absence_and_valid_past_markers_allow_one_start() {
    for mode in ["absent", "absent_v1", "absent_cli_v2", "old"] {
        let fixture = Fixture::new();
        let output = fixture.ensure(mode, mode);
        assert!(output.status.success(), "{mode}: {output:?}");
        assert_eq!(
            fixture.text("calls").matches("ec2 start-instances").count(),
            1
        );
        assert!(
            fixture
                .text("environment")
                .contains("DEPLOY_STARTED_STOPPED_BOX=yes")
        );
        assert!(!fixture.text("environment").contains("DEPLOY_SKIP_REASON"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("PRIVATE_MARKER"));
    }
}

/// The hard-stop guard releases a budget stop at the new month by writing
/// `released-<old month>` (hard_stop_guard.rs). That value is a release, not
/// a latch, so it must start the box like an absent marker. Found by the
/// 2026-11-03 adversarial review: the strict reader refused it, which would
/// have blocked every stopped-box deploy after any released budget stop.
#[test]
fn test_regression_deploy_released_budget_marker_is_not_a_latch() {
    let fixture = Fixture::new();
    let output = fixture.ensure("released", "absent");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fixture.text("calls").matches("ec2 start-instances").count(),
        1
    );
    assert!(!fixture.text("environment").contains("DEPLOY_SKIP_REASON"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("DEPLOY_FENCE budget=released"));
}

/// Only the BUDGET marker has a released form. A released-shaped value in the
/// holiday marker is malformed and must refuse the start. Pins the
/// `[ "$kind" = budget ]` gate: without it this case starts the box (shown
/// by mutation in the same review).
#[test]
fn test_regression_deploy_released_shape_in_holiday_marker_refuses() {
    for holiday in ["released_holiday", "released_holiday_date"] {
        let fixture = Fixture::new();
        let output = fixture.ensure("absent", holiday);
        assert!(!output.status.success(), "{holiday}: {output:?}");
        assert!(!fixture.0.join("started").exists(), "{holiday}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("DEPLOY_FENCE holiday invalid"),
            "{holiday}: {stderr}"
        );
        assert!(!stderr.contains("holiday=released"), "{holiday}: {stderr}");
    }
}

#[test]
fn test_regression_deploy_matching_stop_markers_preserve_stopped_state() {
    for (budget, holiday, reason) in [
        ("current", "absent", "budget_stop"),
        ("old", "current", "holiday_stop"),
    ] {
        let fixture = Fixture::new();
        let output = fixture.ensure(budget, holiday);
        assert!(output.status.success(), "{output:?}");
        assert!(!fixture.0.join("started").exists());
        assert!(
            fixture
                .text("environment")
                .contains(&format!("DEPLOY_SKIP_REASON={reason}"))
        );
        assert!(
            !fixture
                .text("environment")
                .contains("DEPLOY_STARTED_STOPPED_BOX")
        );
    }
}

#[test]
fn test_regression_deploy_unknown_or_malformed_marker_never_starts_or_logs_body() {
    for mode in [
        "empty",
        "none",
        "trailing_newline",
        "oversized_newlines",
        "oversized_missing_newlines",
        "oversized_multibyte_error",
        "invalid",
        "five_digit_year",
        "nul",
        "denied",
        "denied_cli_v2",
        "released_invalid",
        "throttled",
        "timeout",
        "terminated",
        "misleading",
        "prefix",
        "oversized",
        "oversized_error",
    ] {
        assert!(
            AWS.contains(&format!("{mode})")),
            "fixture must generate {mode}"
        );
        for holiday in [false, true] {
            let fixture = Fixture::new();
            let output = if holiday {
                fixture.ensure("old", mode)
            } else {
                fixture.ensure(mode, "old")
            };
            assert!(
                !output.status.success(),
                "{mode}, holiday={holiday}: {output:?}"
            );
            assert!(
                !fixture.0.join("started").exists(),
                "{mode}, holiday={holiday}"
            );
            assert!(
                !fixture
                    .text("environment")
                    .contains("DEPLOY_STARTED_STOPPED_BOX")
            );
            let logs = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(logs.contains("DEPLOY_FENCE"));
            assert!(
                !logs.contains("PRIVATE_MARKER"),
                "raw provider error reached logs"
            );
        }
    }
}

#[test]
fn test_regression_running_or_automatic_off_hours_does_not_claim_a_start() {
    let script = step_run(
        &workflow(),
        "- name: Ensure instance running (self-start + wait for SSM online)",
    );
    for running in [false, true] {
        let fixture = Fixture::new();
        let output = fixture
            .command(&script)
            .env("INITIAL_STATE", if running { "running" } else { "stopped" })
            .env("DEPLOY_ORIGIN", "push")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(!fixture.0.join("started").exists());
        assert!(
            !fixture
                .text("environment")
                .contains("DEPLOY_STARTED_STOPPED_BOX")
        );
        assert!(!fixture.text("calls").contains("get-parameter"));
        assert_eq!(
            fixture
                .text("environment")
                .contains("DEPLOY_SKIP_REASON=intentional_stopped"),
            !running
        );
    }
}

/// Execute the workflow's actual Ensure step, including both stop-fence reads.
#[test]
fn automatic_deploys_obey_the_window_at_the_moment_of_start() {
    let script = step_run(
        &workflow(),
        "- name: Ensure instance running (self-start + wait for SSM online)",
    );
    let retry = "automatic_retry";
    let manual = "workflow_dispatch";
    for (origin, state, initial_clock, final_clock, should_start, should_defer) in [
        ("push", "stopped", "4 1630", "4 1630", false, true),
        ("push", "stopped", "4 1629", "4 1630", false, true),
        ("push", "stopped", "4 0830", "4 0830", true, false),
        ("push", "stopped", "4 1615", "4 1615", true, false),
        ("push", "stopped", "4 1815", "4 1815", false, true),
        ("push", "stopped", "6 0020", "6 0020", false, true),
        ("push", "stopped", "6 0035", "6 0035", false, true),
        ("push", "stopped", "1 0020", "1 0020", false, true),
        (retry, "stopped", "4 0200", "4 0200", false, true),
        (retry, "running", "4 0200", "4 0200", false, false),
        (retry, "stopped", "4 0829", "4 0829", false, true),
        (retry, "stopped", "4 0830", "4 0830", true, false),
        (retry, "stopped", "4 1546", "4 1546", true, false),
        (retry, "stopped", "4 1629", "4 1629", true, false),
        (retry, "stopped", "4 1629", "4 1630", false, true),
        (retry, "stopped", "4 1630", "4 1630", false, true),
        (retry, "stopped", "4 2359", "4 2359", false, true),
        (retry, "stopped", "6 1546", "6 1546", false, true),
        (manual, "stopped", "4 0200", "4 0200", true, false),
        (manual, "stopped", "6 1546", "6 1546", true, false),
    ] {
        let fixture = Fixture::new();
        let output = fixture
            .command(&script)
            .env("DEPLOY_ORIGIN", origin)
            .env("INITIAL_STATE", state)
            .env("INITIAL_CLOCK", initial_clock)
            .env("AFTER_FENCES_CLOCK", final_clock)
            .output()
            .unwrap();
        let scenario = (origin, state, initial_clock, final_clock);
        // 2026-12-24: an automatic retry that finds the server stopped has
        // installed nothing, so its run is red (Telegram stays silent through
        // DEPLOY_SKIP_REASON). A push that arrives off hours stays green.
        assert_eq!(
            output.status.success(),
            !(should_defer && origin == retry),
            "{scenario:?} {output:?}"
        );
        let calls = fixture.text("calls");
        let environment = fixture.text("environment");
        assert_eq!(
            calls.matches("ec2 start-instances").count(),
            usize::from(should_start),
            "{scenario:?}"
        );
        assert_eq!(
            environment.contains("DEPLOY_STARTED_STOPPED_BOX=yes"),
            should_start,
            "{scenario:?}"
        );
        assert_eq!(
            environment.contains("DEPLOY_SKIP_REASON=intentional_stopped"),
            should_defer,
            "{scenario:?}"
        );
        if initial_clock != final_clock {
            assert_eq!(
                calls.matches("ssm get-parameter").count(),
                2,
                "{scenario:?}"
            );
        }
    }
}

#[test]
fn test_regression_deploy_invalid_sha_fails_before_ssm_and_no_shell_expansion() {
    let script = step_run(&workflow(), "        id: ssm\n");
    for sha in [
        "",
        "short",
        "0123456789ABCDEF0123456789ABCDEF01234567",
        "$(touch injected)",
        "a; touch injected",
    ] {
        let fixture = Fixture::new();
        let output = fixture
            .command(&script)
            .env("DEPLOY_SHA", sha)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{sha:?}: {output:?}");
        assert!(fixture.text("calls").is_empty());
        assert!(!fixture.0.join("injected").exists());
    }
}

#[test]
fn test_regression_deploy_snapshots_before_overwrite_and_pins_source_and_binaries() {
    let fixture = Fixture::new();
    let commands = fixture.ssm_commands();
    assert_eq!(
        commands[0],
        format!("set -euo pipefail; DEPLOY_SHA={SHA} FORCE=no")
    );
    let position = |needle: &str| {
        commands
            .iter()
            .position(|line| line.contains(needle))
            .expect(needle)
    };
    let backup = position("bin/.next/smoke_test --preserve-deploy");
    let config = position("cp -f repo/config/*.toml config/");
    assert!(position("TVS3=s3://tv-prod-cold/deploys/$DEPLOY_SHA") < backup);
    for needle in ["$TVS3/tickvault", "$TVS3/smoke_test", "$TVS3/tv-movers"] {
        assert!(position(needle) < backup);
    }
    for needle in [
        "chown root:root /opt/tickvault{,/bin,/bin/.next}",
        "chown -R ec2-user:ec2-user /opt/tickvault/{config,data,logs,repo}",
        "git -C repo reset --hard",
        "cp -f repo/config/",
        "/etc/systemd/system/tickvault-host-tuning.service",
        "mv tickvault smoke_test tv-movers",
        "TV_QDB_HTTP_BIND=",
    ] {
        assert!(
            backup < position(needle),
            "overwrite before private snapshot: {needle}"
        );
    }
    assert!(commands[backup].contains("timeout -k 5 120"));
    assert!(config < position("bin/.next/smoke_test --duration 30"));
    assert!(
        position("bin/.next/smoke_test --duration 30")
            < position("mv tickvault smoke_test tv-movers")
    );
    let checkout = &commands[position("git -C repo fetch")];
    assert!(checkout.contains("fetch --depth 1 origin $DEPLOY_SHA"));
    assert!(checkout.contains("reset --hard $DEPLOY_SHA"));
    assert!(checkout.contains("test \"$TV_REV\" = $DEPLOY_SHA || exit 1"));
    assert!(!checkout.contains("origin/main"));
}

/// Owner Quote 68 step 4 (2026-12-24): a packed raw recording needs
/// `tv-raw-unpack` outside tickvault, so each release builds and stores it.
/// The server does not install it.
#[test]
fn test_release_builds_and_stores_the_raw_unpack_tool() {
    let wf = workflow();
    let line = |needle: &str| {
        wf.lines()
            .find(|l| !l.trim_start().starts_with('#') && l.contains(needle))
            .expect(needle)
    };
    assert!(line("--bin tickvault ").contains("--bin tv-raw-unpack "));
    assert!(line("cp \"$BIN_DIR/tickvault\"").contains("\"$BIN_DIR/tv-raw-unpack\" "));
    assert!(line("--include tickvault ").contains("--include tv-raw-unpack "));
    let commands = Fixture::new().ssm_commands();
    assert!(!commands.iter().any(|c| c.contains("tv-raw-unpack")));
    let doc = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/architecture/raw-frame-pack-format.md");
    let doc = fs::read_to_string(doc).unwrap();
    assert!(doc.contains("cargo build --release --locked -p tickvault-app --bin tv-raw-unpack"));
}

#[test]
fn test_regression_deploy_fetch_reset_or_identity_failure_prevents_config_copy() {
    for mode in ["success", "fetch", "reset", "identity", "rev_parse"] {
        let fixture = Fixture::new();
        let commands = fixture.ssm_commands();
        let checkout = commands
            .iter()
            .find(|line| line.contains("git -C repo fetch"))
            .unwrap();
        fixture.script("sudo", "[ \"$1\" = -u ]; shift 2; exec \"$@\"\n");
        fixture.script("git", r#"
case "$3" in
  fetch) [ "$MODE" != fetch ];;
  reset) [ "$MODE" != reset ];;
  rev-parse) [ "$MODE" != rev_parse ]; if [ "$MODE" = identity ]; then echo 9999999999999999999999999999999999999999; else echo "$DEPLOY_SHA"; fi;;
  *) exit 90;;
esac
"#);
        let output = fixture
            .command(&format!(
                "set -euo pipefail\n{checkout}\nprintf copied > copied\n"
            ))
            .env("MODE", mode)
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            mode == "success",
            "{mode}: {output:?}"
        );
        assert_eq!(fixture.0.join("copied").exists(), mode == "success");
    }
}

#[test]
fn test_regression_backup_branch_precedes_all_normal_smoke_actions() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let source = fs::read_to_string(root.join("../app/src/bin/smoke_test.rs")).unwrap();
    let main = source.split_once("fn main()").expect("smoke entry point").1;
    let branch = main.find("Some(\"--preserve-deploy\")").unwrap();
    let preserve = main
        .find("return deploy_backup::preserve_deployment")
        .unwrap();
    let normal = main.find("let start = Instant::now()").unwrap();
    assert!(branch < preserve && preserve < normal);
    // Old snapshots go only once the new one is taken and its pointers are
    // recorded, and never while a build is being put back.
    let arm = main.find("deploy_restore::arm(").unwrap();
    let prune = main.find("deploy_prune::prune_old_snapshots(").unwrap();
    let restore = main.find("Some(\"--restore-deploy\")").unwrap();
    assert!(preserve < arm && arm < prune && prune < restore);
    assert!(main[..normal].contains("std::env::args().count() != 2"));
    let ensure = step_run(
        &workflow(),
        "- name: Ensure instance running (self-start + wait for SSM online)",
    );
    assert!(ensure.contains("timeout -k 5 20 \"$@\""));
    assert!(ensure.contains("head -c 4097"));
    assert!(ensure.contains("rc=$?; printf '.'; exit \"$rc\""));
    assert!(ensure.contains("LC_ALL=C expected=10"));
}

/// Until 2026-12-24 the clock was read only on GitHub, before the command was
/// sent. The server now asks before the swap, before a database re-create and
/// right before the restart, and a refusal there changes nothing more.
#[test]
fn test_regression_the_server_reads_the_clock_before_the_swap_and_the_restart() {
    const CHECK: &str = "smoke_test --check-window $FORCE";
    let fixture = Fixture::new();
    let commands = fixture.ssm_commands();
    let position = |needle: &str| {
        commands
            .iter()
            .position(|line| line.contains(needle))
            .expect(needle)
    };
    let swap = position("mv tickvault smoke_test tv-movers");
    assert_eq!(commands[swap - 1], format!("bin/.next/{CHECK}"));
    assert!(position("; trap ") < swap - 1, "a refusal must be restored");
    assert!(swap < position("docker compose up -d"));
    let recreate = &commands[position("--force-recreate")];
    assert!(recreate.find(CHECK).unwrap() < recreate.find("--force-recreate").unwrap());
    let restart = commands
        .iter()
        .position(|line| line.starts_with("systemctl restart tickvault --no-block"))
        .unwrap();
    assert!(commands[restart - 1].starts_with(&format!("bin/{CHECK}; ")));

    // Run the two elements with a server that allows or refuses.
    let trap = armed_trap(&fixture, &commands);
    fs::create_dir_all(fixture.0.join("bin/.next")).unwrap();
    for name in ["systemctl", "chown"] {
        fixture.script(
            name,
            "echo \"$(basename \"$0\") $*\" >> \"$FIXTURE/calls\"\n",
        );
    }
    for path in ["smoke_test", ".next/smoke_test"] {
        fixture.script(
            path,
            "echo \"$*\" >> \"$FIXTURE/calls\"; [ \"$OPEN\" = no ] || [ \"$2\" = yes ]\n",
        );
    }
    for (open, elements, confirm, passes) in [
        ("no", swap - 1..swap, "no", true),
        ("yes", swap - 1..swap, "no", false),
        ("yes", swap - 1..swap, "yes", true),
        ("yes", restart - 1..restart + 1, "no", false),
    ] {
        fs::write(fixture.0.join("calls"), "").unwrap();
        let head = commands[0].replace("FORCE=no", &format!("FORCE={confirm}"));
        let output = fixture
            .command(&format!(
                "set -o posix\n{head}\n{trap}\n{}\ntrap - EXIT\n",
                commands[elements].join("\n")
            ))
            .env("OPEN", open)
            .output()
            .unwrap();
        let calls = fixture.text("calls");
        assert_eq!(output.status.success(), passes, "{output:?}");
        assert!(calls.contains(&format!("--check-window {confirm}")));
        assert_eq!(calls.contains("restore --restore-deploy"), !passes);
        assert!(!calls.contains("systemctl"), "{calls}");
    }
}

/// The owner's override reaches the server as yes or no and nothing else.
#[test]
fn test_market_hours_override_is_passed_as_yes_or_no_only() {
    for (confirm, forced) in [
        ("yes", "yes"),
        ("no", "no"),
        ("", "no"),
        ("YES", "no"),
        ("yes; touch injected", "no"),
    ] {
        let fixture = Fixture::new();
        let output = fixture
            .command(&step_run(&workflow(), "        id: ssm\n"))
            .env("CONFIRM_MARKET_HOURS", confirm)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let sent = fixture.text("parameters");
        let first = format!("DEPLOY_SHA={SHA} FORCE={forced}\"");
        assert!(sent.contains(&first), "{confirm:?}");
        assert!(!sent.contains("injected"));
    }
}

/// A step without a limit can hold an install into the session. The first
/// clone, `docker rm`, the database re-create and the database poll had none.
#[test]
fn test_regression_every_slow_install_step_has_a_time_limit() {
    let commands = Fixture::new().ssm_commands();
    let mut seen = 0;
    for line in &commands {
        for step in [
            "git clone ",
            "docker rm -f",
            "docker compose up -d",
            "docker compose ps -aq",
            "dnf install ",
            "yum install ",
            "git -C repo fetch ",
            "aws s3 cp ",
            "systemctl enable --now docker",
        ] {
            for (at, _) in line.match_indices(step) {
                let words: Vec<&str> = line[..at].split_whitespace().rev().take(2).collect();
                assert!(
                    words.len() == 2 && words[1] == "timeout" && words[0].parse::<u32>().is_ok(),
                    "no time limit on `{step}` in: {line}"
                );
                seen += 1;
            }
        }
        for call in line.split("curl ").skip(1) {
            let options = call.split("http").next().unwrap();
            assert!(options.contains("--max-time"), "no limit on curl: {line}");
            seen += 1;
        }
    }
    assert!(seen >= 20, "only {seen} steps found; the scan is broken");
}

/// A build that crash-loops after the workflow has ended is replaced by the
/// tool the deploy left behind. The names must agree across the three files.
#[test]
fn test_the_crash_loop_restore_unit_is_wired_and_installed() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
    let app = read("deploy/systemd/tickvault.service");
    let (unit, service) = app.split_once("\n[Service]\n").unwrap();
    let handler = "OnFailure=tickvault-restore.service";
    assert!(unit.lines().any(|line| line == handler));
    assert!(!service.lines().any(|line| line.starts_with("OnFailure=")));

    let restore = read("deploy/systemd/tickvault-restore.service");
    let exec: Vec<&str> = restore
        .lines()
        .filter(|line| line.starts_with("Exec"))
        .collect();
    assert_eq!(exec, [format!("ExecStart={RESTORE} --auto-restore")]);
    assert!(restore.lines().any(|line| line == "Type=oneshot"));
    assert!(
        !restore.contains("[Install]") && !restore.contains("\nRestart="),
        "only a failure of the app may start it, once"
    );
    let entry = read("crates/app/src/bin/smoke_test.rs");
    assert!(entry.contains("Some(\"--auto-restore\")"));

    let commands = Fixture::new().ssm_commands();
    let copy = commands
        .iter()
        .position(|line| line.contains("repo/deploy/systemd/tickvault-restore.service"))
        .expect("the deploy installs the unit");
    let reload = commands
        .iter()
        .position(|line| line == "systemctl daemon-reload")
        .unwrap();
    assert!(commands[copy].ends_with(" /etc/systemd/system/") && copy < reload);
}

const RESTORE: &str = "/var/lib/tickvault-deploy-backups/restore";

/// The EXIT trap of the on-box script, pointed at the fixture's restore tool.
fn armed_trap(fixture: &Fixture, commands: &[String]) -> String {
    let armed: Vec<&String> = commands.iter().filter(|c| c.contains("trap ")).collect();
    assert_eq!(armed.len(), 2, "one trap set, one trap cleared: {armed:?}");
    let (snapshot, trap) = armed[0].split_once("; trap ").expect("trap follows");
    assert!(snapshot.ends_with("smoke_test --preserve-deploy)"));
    let tool = fixture.0.join("bin/restore");
    fixture.script(
        "restore",
        "echo \"restore $*\" >> \"$FIXTURE/calls\"; exit \"${RESTORE_CODE:-87}\"\n",
    );
    assert!(trap.contains(RESTORE));
    format!("trap {}", trap.replace(RESTORE, tool.to_str().unwrap()))
}

#[test]
fn test_regression_on_box_failure_after_the_snapshot_restores_and_reports_by_exit_code() {
    let fixture = Fixture::new();
    let commands = fixture.ssm_commands();
    let trap = armed_trap(&fixture, &commands);
    // Every way an element fails under `set -e`: a plain failure, the
    // `(…; exit 1)` form (a subshell must not run the restore itself), and an
    // unset variable. A restore that fails keeps its own failing code.
    for (failing, code) in [
        ("false", 87),
        ("true || true; (echo x; exit 1)", 88),
        ("echo $NEVER_SET_HERE", 87),
        ("exit 1", 1),
    ] {
        fs::write(fixture.0.join("calls"), "").unwrap();
        // The SSM agent runs the script with `sh`, bash in POSIX mode there.
        let output = fixture
            .command(&format!(
                "set -o posix\n{}\n{trap}\n{failing}\necho DEPLOY OK\n",
                commands[0]
            ))
            .env("RESTORE_CODE", code.to_string())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{failing}: {output:?}");
        assert_eq!(fixture.text("calls"), "restore --restore-deploy\n");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("DEPLOY OK"));
    }
}

#[test]
fn test_regression_build_that_never_becomes_ready_is_restored_and_a_ready_one_is_not() {
    for (state, code, restored) in [
        ("active", 0, false),
        ("failed", 87, true),
        ("activating", 87, true),
    ] {
        let fixture = Fixture::new();
        let commands = fixture.ssm_commands();
        let trap = armed_trap(&fixture, &commands);
        let first = commands
            .iter()
            .position(|c| c.starts_with("systemctl restart tickvault --no-block"))
            .unwrap();
        let ready = commands
            .iter()
            .position(|c| c.ends_with("echo TICKVAULT-UP"))
            .unwrap();
        fixture.script("journalctl", "echo journal\n");
        fixture.script(
            "systemctl",
            r#"case "$1" in is-active) [ "$UNIT" = active ];; is-failed) [ "$UNIT" = failed ];; *) exit 0;; esac
"#,
        );
        let output = fixture
            .command(&format!(
                "set -o posix\n{}\n{trap}\n{}\n",
                commands[0],
                commands[first..=ready].join("\n")
            ))
            .env("UNIT", state)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{state}: {output:?}");
        assert_eq!(
            fixture.text("calls").contains("restore --restore-deploy"),
            restored,
            "{state}"
        );
    }
}

#[test]
fn test_regression_restore_is_armed_before_any_overwrite_and_its_result_is_read() {
    let fixture = Fixture::new();
    let commands = fixture.ssm_commands();
    let position = |needle: &str| {
        commands
            .iter()
            .position(|line| line.contains(needle))
            .expect(needle)
    };
    // One stray `(` in an echo stops the whole script on the box, and the
    // checks above run only parts of it: parse all of it as `sh` there does.
    let parsed = Command::new("bash")
        .args(["--posix", "-n", "-c", &commands.join("\n")])
        .output()
        .unwrap();
    assert!(parsed.status.success(), "{parsed:?}");
    let armed = position("; trap ");
    for overwrite in [
        "git -C repo reset --hard",
        "cp -f repo/config/",
        "mv tickvault smoke_test tv-movers",
        "/etc/systemd/system/tickvault.service",
        "systemctl restart tickvault --no-block",
    ] {
        assert!(armed < position(overwrite), "unprotected: {overwrite}");
    }
    assert!(position("if [ \"$READY_OK\" != yes ]") < position("trap - EXIT"));
    let workflow: String = workflow()
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !workflow.contains("tickvault.backup"),
        "an unconditional copy of the installed binary is not a good build"
    );
    // The post-deploy crash path runs the same tool, and both paths read its
    // exit code, in lockstep with the Rust side.
    assert!(workflow.contains(&format!("commands=[\"exec {RESTORE} --restore-deploy\"]")));
    assert!(workflow.contains("--query '[Status,ResponseCode]'"));
    assert!(workflow.contains("--query '[ResponseCode,StandardErrorContent]'"));
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let tool =
        fs::read_to_string(root.join("../app/src/bin/smoke_test/deploy_restore.rs")).unwrap();
    for (outcome, code, text) in [
        ("Running", 87, "running"),
        ("Starting", 88, "still starting"),
    ] {
        assert!(tool.contains(&format!("Self::{outcome} => {code},")));
        let set = format!("{code}) echo \"ROLLBACK_RESULT={text}\" >> \"$GITHUB_ENV\"");
        assert_eq!(workflow.matches(&set).count(), 2, "{set}");
    }
    // A good build that is back, or was never touched, is not stopped.
    let stop = workflow
        .split("- name: Auto-stop tickvault service on deploy failure")
        .nth(1)
        .unwrap();
    assert!(
        stop.lines()
            .nth(1)
            .unwrap()
            .contains("env.ROLLBACK_RESULT == ''")
    );
    // On the box: only a restart loop is stopped. An active app, or one still
    // starting that never crashed, would stay down until the next boot.
    let parameters = stop.split("--parameters 'commands=").nth(1).unwrap();
    let array = parameters.split("]'").next().unwrap();
    let commands: Vec<String> = serde_json::from_str(&format!("{array}]")).unwrap();
    for (active, restarts, stopped) in [
        (true, "0", false),
        (true, "3", false),
        (false, "0", false),
        (false, "3", true),
        (false, "", true),
    ] {
        fs::write(fixture.0.join("calls"), "").unwrap();
        fixture.script(
            "systemctl",
            r#"case "$1" in is-active) [ "$ACTIVE" = true ];; show) echo "$RESTARTS";; *) echo "$*" >> "$FIXTURE/calls";; esac
"#,
        );
        let output = fixture
            .command(&format!("set -o posix\n{}", commands.join("\n")))
            .env("ACTIVE", active.to_string())
            .env("RESTARTS", restarts)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            fixture.text("calls") == "stop tickvault\n",
            stopped,
            "active={active} restarts={restarts:?}"
        );
    }
}

fn terraform_budget_steps() -> Vec<String> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let source =
        fs::read_to_string(root.join("../../.github/workflows/terraform-apply.yml")).unwrap();
    let marker = "- name: Read the budget-stop latch";
    let steps: Vec<_> = source
        .split(marker)
        .skip(1)
        .map(|tail| step_run(&format!("{marker}{tail}"), marker))
        .collect();
    assert_eq!(
        steps.len(),
        2,
        "both planning and applying must retain the fence"
    );
    steps
}

#[test]
fn test_regression_terraform_budget_confirmed_absence_and_valid_nonmatching_keep_default() {
    for step in terraform_budget_steps() {
        for mode in [
            "absent",
            "absent_v1",
            "absent_cli_v2",
            "released",
            "old",
            "future",
        ] {
            let fixture = Fixture::new();
            let output = fixture
                .command(&step)
                .env("BUDGET_MODE", mode)
                .output()
                .unwrap();
            assert!(output.status.success(), "{mode}: {:?}", output.status);
            assert!(
                fixture.text("environment").is_empty(),
                "no unrequested enable/disable override"
            );
            assert_eq!(fixture.text("calls"), "ssm get-parameter\n");
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(text.contains("TF_BUDGET_FENCE confirmed absent or nonmatching"));
            assert!(!text.contains("PRIVATE_MARKER"));
        }
    }
}

#[test]
fn test_regression_terraform_budget_current_month_disables_daily_start_in_both_jobs() {
    for step in terraform_budget_steps() {
        let fixture = Fixture::new();
        let output = fixture
            .command(&step)
            .env("BUDGET_MODE", "current")
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.status);
        assert_eq!(
            fixture.text("environment"),
            "TF_VAR_daily_start_enabled=false\n"
        );
        assert_eq!(fixture.text("calls"), "ssm get-parameter\n");
    }
}

#[test]
fn test_regression_terraform_budget_unknown_or_malformed_never_reaches_plan_or_apply() {
    for step in terraform_budget_steps() {
        for mode in [
            "empty",
            "none",
            "whitespace",
            "trailing_newline",
            "oversized_newlines",
            "oversized_missing_newlines",
            "oversized_multibyte_error",
            "multiple",
            "invalid",
            "five_digit_year",
            "nul",
            "denied",
            "denied_cli_v2",
            "released_invalid",
            "throttled",
            "timeout",
            "terminated",
            "misleading",
            "prefix",
            "oversized",
            "oversized_error",
        ] {
            let fixture = Fixture::new();
            let script = format!("{step}\nprintf reached > next-step\n");
            let output = fixture
                .command(&script)
                .env("BUDGET_MODE", mode)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{mode}: {:?}", output.status);
            assert!(fixture.text("environment").is_empty());
            assert!(
                !fixture.0.join("next-step").exists(),
                "{mode} crossed the fence"
            );
            assert_eq!(fixture.text("calls"), "ssm get-parameter\n");
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(text.contains("::error::TF_BUDGET_FENCE"), "{mode}");
            assert!(
                !text.contains("PRIVATE_MARKER"),
                "{mode} leaked provider body"
            );
        }
    }
}

#[test]
fn test_regression_terraform_budget_read_retains_bounded_single_parameter_surface() {
    for step in terraform_budget_steps() {
        assert!(step.contains("set -euo pipefail; export LC_ALL=C"));
        assert!(step.contains("timeout -k 5 20 aws ssm get-parameter"));
        assert!(step.contains("head -c 4097"));
        assert!(step.contains("RC=$?; printf '.'; exit \"$RC\""));
        assert_eq!(
            step.matches("/tickvault-guard/prod/budget-stop-month")
                .count(),
            1
        );
        assert!(!step.contains("--with-decryption"));
        assert!(!step.contains("TF_VAR_daily_start_enabled=true"));
    }
}

/// Fake `gh` for the All Green gate: `OWN` / `HEAD` are the "succeeded failed"
/// counts of the deployed commit and of its pull request's head.
const ALL_GREEN_GH: &str = r#"
case "$2" in
  repos/owned/repo/commits/*/pulls) echo "7 pull-request-head";;
  repos/owned/repo/commits/pull-request-head/check-runs*) echo "$HEAD";;
  repos/owned/repo/commits/*/check-runs*) echo "$OWN";;
  *) exit 98;;
esac
"#;

/// Two pull requests, each green on its own, can break main together. The gate
/// counted only successes, so that commit's failed All Green read as "never
/// ran" and the second pull request's older green head let it deploy.
#[test]
fn test_regression_a_commit_whose_own_all_green_failed_is_not_deployed() {
    let script = step_run(
        &workflow(),
        "- name: Refuse a manual or tag deploy of a commit that did not pass All Green",
    );
    for (own, head, deployed, why) in [
        ("1 0", "0 0", true, "passed itself"),
        ("1 1", "0 0", true, "a later run passed"),
        ("0 0", "1 0", true, "no finished run yet"),
        ("0 1", "1 0", false, "its own run failed"),
        ("0 0", "0 1", false, "the pull request never passed"),
        ("", "1 0", false, "unreadable checks"),
        ("0 0", "", false, "unreadable pull request checks"),
    ] {
        let fixture = Fixture::new();
        fixture.script("gh", ALL_GREEN_GH);
        // GitHub runs a `run:` step with `bash -e`.
        let output = fixture
            .command(&format!("set -e\n{script}"))
            .env("REPO", "owned/repo")
            .env("RUN_REF", "refs/heads/main")
            .env("RUN_SHA", SHA)
            .env("OWN", own)
            .env("HEAD", head)
            .env("GITHUB_STEP_SUMMARY", fixture.0.join("summary"))
            .output()
            .unwrap();
        assert_eq!(output.status.success(), deployed, "{why}: {output:?}");
        assert_eq!(
            fixture.text("summary").contains("deploy refused"),
            !deployed,
            "{why}"
        );
    }
    assert!(script.contains(r#"select(. == "failure" or . == "timed_out")"#));
}

// ---------------------------------------------------------------------------
// 2026-12-24: merged code waited days for production. An after-close deploy
// could only be dispatched if GitHub STARTED a scheduled run between 15:52 and
// about 16:17 IST, while GitHub was starting them 5 to 9 hours late. The
// scheduled run now waits for its window, the deploy and Terraform guards wait
// out the last minutes of the band, and the app deploy follows Terraform.
// These tests run the real workflow steps on a fake clock.
// ---------------------------------------------------------------------------

const AFTER_CLOSE: &str = "deploy-aws-after-close.yml";
const GATE_STEP: &str = "- name: Trading-day post-close window gate";
const COMPARE_STEP: &str = "- name: Compare main HEAD vs last successful deploy";
const BAND_STEP: &str = "- name: Check current IST time against market window";
const SWAP_STEP: &str = "- name: Re-gate market hours at SWAP time";

/// IST minutes of the day.
const fn ist(hour: u32, minute: u32) -> u32 {
    hour * 60 + minute
}

/// A clock held in `$FIXTURE/minute` (IST minutes of 2026-12-24, or the day
/// in `IST_DAY` / `IST_DOW`); only `sleep` moves it.
const CLOCK_DATE: &str = r#"
minute=$(cat "$FIXTURE/minute")
utc=$((minute - 330))
case "${TZ:-} $*" in
  'Asia/Kolkata +%F %u %H%M') printf '%s %s %02d%02d\n' "$IST_DAY" "$IST_DOW" $((minute / 60)) $((minute % 60));;
  'Asia/Kolkata +%H%M') printf '%02d%02d\n' $((minute / 60)) $((minute % 60));;
  'Asia/Kolkata +%u') echo "$IST_DOW";;
  'Asia/Kolkata +%F') echo "$IST_DAY";;
  *' -u +%u%H%M') printf '%s%02d%02d\n' "$IST_DOW" $((utc / 60)) $((utc % 60));;
  *' -u +%H %M %u') printf '%02d %02d %s\n' $((utc / 60)) $((utc % 60)) "$IST_DOW";;
  *) echo "unexpected date call: ${TZ:-} $*" >&2; exit 97;;
esac
"#;

/// Advances the clock; a sleep under a minute still moves it by one, so a
/// waiting loop always ends.
const CLOCK_SLEEP: &str = r#"
minute=$(cat "$FIXTURE/minute")
echo $((minute + ($1 + 59) / 60)) > "$FIXTURE/minute"
"#;

fn clock_fixture(minute: u32) -> Fixture {
    let fixture = Fixture::new();
    fixture.script("date", CLOCK_DATE);
    fixture.script("sleep", CLOCK_SLEEP);
    fs::write(fixture.0.join("minute"), format!("{minute}\n")).unwrap();
    fs::create_dir(fixture.0.join("config")).unwrap();
    fs::write(
        fixture.0.join("config/base.toml"),
        "[[trading.nse_holidays]]\ndate = \"2026-12-25\"\nname = \"Christmas\"\n\n\
         [[trading.muhurat_trading_dates]]\ndate = \"2026-11-09\"\nname = \"Muhurat\"\n",
    )
    .unwrap();
    fixture
}

impl Fixture {
    fn minute(&self) -> u32 {
        self.text("minute").trim().parse().unwrap()
    }
}

#[test]
fn test_regression_after_close_run_that_starts_early_waits_for_its_window() {
    let script = step_run(&workflow_file(AFTER_CLOSE), GATE_STEP);
    let thursday = ("2026-12-24", "4");
    for (event, (day, dow), start, dispatches, ends) in [
        // Started hours early or late: waits, never thrown away.
        ("schedule", thursday, ist(10, 30), true, ist(15, 35)),
        ("schedule", thursday, ist(14, 53), true, ist(15, 35)),
        ("schedule", thursday, ist(15, 35), true, ist(15, 35)),
        ("schedule", thursday, ist(16, 16), true, ist(16, 16)),
        ("schedule", thursday, ist(17, 29), true, ist(17, 29)),
        // The morning (server boot, market open) never dispatches.
        ("schedule", thursday, ist(8, 30), false, ist(8, 30)),
        ("schedule", thursday, ist(10, 29), false, ist(10, 29)),
        ("schedule", thursday, ist(17, 30), false, ist(17, 30)),
        // No wait and no dispatch on a weekend, a holiday or a Muhurat date.
        (
            "schedule",
            ("2026-12-26", "6"),
            ist(12, 0),
            false,
            ist(12, 0),
        ),
        (
            "schedule",
            ("2026-12-25", "5"),
            ist(12, 0),
            false,
            ist(12, 0),
        ),
        (
            "schedule",
            ("2026-11-09", "1"),
            ist(12, 0),
            false,
            ist(12, 0),
        ),
        // A person or the watchdog is never held.
        ("workflow_dispatch", thursday, ist(8, 31), true, ist(8, 31)),
    ] {
        let fixture = clock_fixture(start);
        let output = fixture
            .command(&script)
            .env("GITHUB_EVENT_NAME", event)
            .env("IST_DAY", day)
            .env("IST_DOW", dow)
            .output()
            .unwrap();
        let row = (event, day, start);
        assert!(output.status.success(), "{row:?}: {output:?}");
        assert_eq!(
            fixture.text("outputs"),
            format!("suppressed={}\n", !dispatches),
            "{row:?}"
        );
        assert_eq!(fixture.minute(), ends, "{row:?}");
    }
}

/// However late GitHub starts the slots, two of the day (up to 9 hours late;
/// one up to 10) start late enough to be able to wait (10:30 IST) and early
/// enough to build (~10 min) and reach the server before 16:20 IST, when an
/// automatic install is refused (16:08 IST; 16:12 until 2026-12-24). Before
/// 2026-12-24 only a start from 15:52 counted, and most delays had no such slot.
#[test]
fn after_close_slots_cover_every_scheduler_delay_up_to_ten_hours() {
    let text = workflow_file(AFTER_CLOSE);
    let slots: Vec<u32> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- cron: '"))
        .map(|expr| {
            let fields: Vec<&str> = expr.trim_end_matches('\'').split_whitespace().collect();
            assert_eq!(fields.len(), 5, "{expr}");
            assert_eq!(fields[4], "1-5", "{expr}");
            let minute: u32 = fields[0].parse().unwrap();
            let hour: u32 = fields[1].parse().unwrap();
            hour * 60 + minute + 330
        })
        .collect();
    assert!(slots.len() >= 6, "{slots:?}");
    // Slots that start inside the useful range when GitHub is `delay` minutes late.
    let useful = |delay: u32, first: u32| {
        slots
            .iter()
            .filter(|slot| (first..=ist(16, 8)).contains(&(**slot + delay)))
            .count()
    };
    for delay in 0..=600 {
        let wanted = if delay <= 540 { 2 } else { 1 };
        assert!(
            useful(delay, ist(10, 30)) >= wanted,
            "a start {delay} minutes late leaves too few slots: {slots:?}"
        );
    }
    assert!(
        (0..=600).filter(|d| useful(*d, ist(15, 52)) == 0).count() > 300,
        "without the wait most delays miss the window; the check must bite"
    );
    // The longest wait plus the Terraform poll fits the job's own limit,
    // which fits GitHub's 360 minutes.
    let limit: u32 = text
        .split_once("    timeout-minutes: ")
        .and_then(|(_, tail)| tail.lines().next())
        .unwrap()
        .parse()
        .unwrap();
    assert!(limit > (ist(15, 35) - ist(10, 30)) + 18 * 2 && limit < 360);
    // A waiting scheduled run must not block a manual or watchdog run.
    assert!(text.contains("group: deploy-aws-after-close-${{ github.event_name }}"));
}

const MAIN_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OLD_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// GitHub as the Compare step sees it. `APPLIED_AT` is the IST minute from
/// which Terraform run 77 (for main) is a success; `DEPLOYED` is the commit of
/// the last real deploy and `DEPLOYED_REF` the branch or tag it came from;
/// `DEPLOY_BUSY` marks a deploy in flight.
const GH: &str = r#"
minute=$(cat "$FIXTURE/minute")
case "$*" in
  'workflow run terraform-apply.yml --ref main') echo terraform >> "$FIXTURE/dispatched";;
  *'/workflows/deploy-aws.yml/runs?status=success&'*) echo "11 $DEPLOYED ${DEPLOYED_REF:-main}";;
  *'/actions/runs/11/jobs'*) echo 1;;
  *'/commits?sha=main&path=deploy/aws/terraform&'*) echo "$MAIN 2026-12-24T09:00:00Z";;
  *'/commits?sha=main&path='*) echo "$DEPLOYED 2026-12-01T09:00:00Z";;
  *'/workflows/terraform-apply.yml/runs?branch=main&status=success'*)
    if [ "$minute" -ge "$APPLIED_AT" ]; then echo "77 $MAIN"; fi; echo "70 $DEPLOYED";;
  *'/actions/runs/77/jobs'* | *'/actions/runs/70/jobs'*) echo 1;;
  *'/compare/'*) echo ahead;;
  *'/workflows/deploy-aws.yml/runs?branch=main&head_sha='*'&status=failure&'*) echo "${FAILED_RUNS:-}";;
  *'/actions/runs/91/jobs'* | *'/actions/runs/92/jobs'*) echo 1;;
  *'/actions/runs/81/jobs'* | *'/actions/runs/82/jobs'*) echo;;
  *'/workflows/terraform-apply.yml/runs?branch=main&per_page=5'*)
    if [ -f "$FIXTURE/dispatched" ] && [ "$minute" -lt "$APPLIED_AT" ]; then echo 1; fi;;
  *'/workflows/deploy-aws.yml/runs?branch=main&head_sha='*) echo "${DEPLOY_BUSY:-}";;
  *) echo "unexpected gh call: $*" >&2; exit 96;;
esac
"#;

#[test]
fn test_regression_app_deploy_follows_terraform_instead_of_stopping_there() {
    let script = step_run(&workflow_file(AFTER_CLOSE), COMPARE_STEP);
    let never = ist(23, 0);
    for (deployed, applied_at, busy, succeeds, output_line, terraform_runs) in [
        // Terraform already applied: straight to the app deploy.
        (OLD_SHA, 0, "", true, "dispatch=true\n", 0),
        // Not applied: start it once, wait, then deploy the app. Before
        // 2026-12-24 this ended with dispatch=false and nothing followed.
        (OLD_SHA, ist(15, 58), "", true, "dispatch=true\n", 1),
        // Never applied: red, no app deploy, and still only one apply.
        (OLD_SHA, never, "", false, "", 1),
        // Nothing to do, or another lane is already deploying this commit.
        (MAIN_SHA, 0, "", true, "dispatch=false\n", 0),
        (OLD_SHA, 0, "1", true, "dispatch=false\n", 0),
    ] {
        let fixture = clock_fixture(ist(15, 35));
        fixture.script("gh", GH);
        fixture.script(
            "git",
            "case \"$1\" in fetch) :;; rev-parse) [ \"$2\" = FETCH_HEAD ]; echo \"$MAIN\";; *) exit 95;; esac\n",
        );
        let output = fixture
            .command(&script)
            .env("GITHUB_REPOSITORY", "owner/repository")
            .env("MAIN", MAIN_SHA)
            .env("DEPLOYED", deployed)
            .env("APPLIED_AT", applied_at.to_string())
            .env("DEPLOY_BUSY", busy)
            .output()
            .unwrap();
        let row = (deployed, applied_at, busy);
        assert_eq!(output.status.success(), succeeds, "{row:?}: {output:?}");
        assert_eq!(fixture.text("outputs"), output_line, "{row:?}");
        assert_eq!(
            fixture.text("dispatched").lines().count(),
            terraform_runs,
            "{row:?}"
        );
        if !succeeds {
            assert!(String::from_utf8_lossy(&output.stdout).contains("NOT INSTALLED"));
            assert_eq!(fixture.minute(), ist(15, 35) + 36, "{row:?}");
        }
    }
}

/// Until 2026-12-24 nothing remembered a failed install, so every slot sent
/// the same broken commit again and stopped the good app each time.
#[test]
fn test_regression_a_commit_that_failed_twice_on_the_server_is_not_sent_again() {
    let text = workflow_file(AFTER_CLOSE);
    let script = step_run(&text, COMPARE_STEP);
    // Runs 91 and 92 reached the server; 81 and 82 failed before it.
    for (failed_runs, automatic, dispatches) in [
        ("", "true", true),
        ("91", "true", true),
        ("81 82", "true", true),
        ("81 91", "true", true),
        ("91 92", "true", false),
        // A person can still send it.
        ("91 92", "false", true),
    ] {
        let fixture = clock_fixture(ist(15, 35));
        fixture.script("gh", GH);
        fixture.script(
            "git",
            "case \"$1\" in fetch) :;; rev-parse) echo \"$MAIN\";; *) exit 95;; esac\n",
        );
        let output = fixture
            .command(&script)
            .env("GITHUB_REPOSITORY", "owner/repository")
            .env("GITHUB_STEP_SUMMARY", fixture.0.join("summary"))
            .env("MAIN", MAIN_SHA)
            .env("DEPLOYED", OLD_SHA)
            .env("APPLIED_AT", "0")
            .env("FAILED_RUNS", failed_runs)
            .env("AUTOMATIC_RETRY", automatic)
            .output()
            .unwrap();
        let row = (failed_runs, automatic);
        assert_eq!(output.status.success(), dispatches, "{row:?}: {output:?}");
        assert_eq!(
            fixture.text("outputs"),
            if dispatches { "dispatch=true\n" } else { "" },
            "{row:?}"
        );
        assert_eq!(
            fixture
                .text("summary")
                .contains("already failed on the server 2 times"),
            !dispatches,
            "{row:?}"
        );
    }
    // "Reached the server" is read from this step's name in the other file.
    let step = "Run SSM command — download binaries + smoke test + atomic swap";
    assert!(text.contains(&format!("(eq .name \"{step}\")")));
    assert!(workflow().contains(&format!("      - name: {step}\n")));
}

/// Owner Quote 69 row 11: a version installed from a release tag stays. The
/// job read only main's runs, so it called main "already deployed" and the
/// watchdog kept reporting a redeploy that never came.
#[test]
fn test_regression_after_close_leaves_a_version_installed_from_a_tag() {
    let script = step_run(&workflow_file(AFTER_CLOSE), COMPARE_STEP);
    for (deployed, from, automatic, dispatches) in [
        (OLD_SHA, "v1.2.3", "true", false),
        // Whatever its commit, a tag install is the owner's choice.
        (MAIN_SHA, "v1.2.3", "true", false),
        // By hand: main is sent, also when the tag was main's own commit.
        (OLD_SHA, "v1.2.3", "false", true),
        (MAIN_SHA, "v1.2.3", "false", true),
        (OLD_SHA, "main", "true", true),
        (MAIN_SHA, "main", "false", false),
    ] {
        let fixture = clock_fixture(ist(15, 35));
        fixture.script("gh", GH);
        fixture.script(
            "git",
            "case \"$1\" in fetch) :;; rev-parse) echo \"$MAIN\";; *) exit 95;; esac\n",
        );
        let output = fixture
            .command(&script)
            .env("GITHUB_REPOSITORY", "owner/repository")
            .env("GITHUB_STEP_SUMMARY", fixture.0.join("summary"))
            .env("MAIN", MAIN_SHA)
            .env("DEPLOYED", deployed)
            .env("DEPLOYED_REF", from)
            .env("APPLIED_AT", "0")
            .env("AUTOMATIC_RETRY", automatic)
            .output()
            .unwrap();
        let row = (deployed, from, automatic);
        assert!(output.status.success(), "{row:?}: {output:?}");
        assert_eq!(
            fixture.text("outputs"),
            format!("dispatch={dispatches}\n"),
            "{row:?}"
        );
        assert_eq!(
            fixture.text("summary").contains("version v1.2.3 is pinned"),
            from != "main" && automatic == "true",
            "{row:?}"
        );
    }
}

/// Owner Quote 69 rows 10 and 11, in the install itself: an automatic run
/// neither replaces a pinned version nor starts a server its owner stopped.
#[test]
fn test_regression_an_automatic_install_leaves_a_pin_and_an_owner_stop() {
    const STEP: &str = "- name: Leave a pinned version, and a server its owner stopped, alone";
    const NOTES_AWS: &str = r#"
case "$1 $2 $*" in
  'ssm get-parameter '*'--name /tickvault/prod/deploy/pinned-git-sha '*) note=$PINNED;;
  'ssm get-parameter '*'--name /tickvault-guard/prod/owner-stop-day '*) note=$STOPPED;;
  'events describe-rule '*'--name tv-prod-daily-start '*) echo "$RULE"; exit 0;;
  'ec2 describe-instances '*'.LaunchTime '*) echo 2026-12-24T03:00:21+00:00; exit 0;;
  'ec2 describe-instances '*) echo "$INITIAL_STATE"; exit 0;;
  *) exit 98;;
esac
case "$note" in
  absent) echo 'An error occurred (ParameterNotFound) when calling the GetParameter operation: x' >&2; exit 254;;
  denied) echo 'An error occurred (AccessDeniedException) when calling the GetParameter operation: x' >&2; exit 254;;
  *) echo "$note";;
esac
"#;
    let text = workflow();
    let script = step_run(&text, STEP);
    let noisy = format!("a warning from the command line\n{SHA}");
    for (pinned, stopped, rule, state, succeeds, skip) in [
        ("absent", "absent", "DISABLED", "stopped", true, ""),
        ("none", "started", "DISABLED", "stopped", true, ""),
        (SHA, "absent", "ENABLED", "running", true, "pinned"),
        // A guess here would replace the version the owner chose.
        ("denied", "absent", "ENABLED", "running", false, "pinned"),
        (
            noisy.as_str(),
            "absent",
            "ENABLED",
            "running",
            false,
            "pinned",
        ),
        (
            "none",
            "2026-12-28",
            "ENABLED",
            "stopped",
            true,
            "owner_stop",
        ),
        (
            "none",
            "2026-12-28",
            "ENABLED",
            "stopping",
            true,
            "owner_stop",
        ),
        // He started it again some other way.
        ("none", "2026-12-28", "ENABLED", "running", true, ""),
        // An earlier day: only with the 08:30 start switched off, and only
        // while the last launch (24 December, 08:30 IST) is before its end.
        ("none", "2026-12-25", "ENABLED", "stopped", true, ""),
        (
            "none",
            "2026-12-25",
            "DISABLED",
            "stopped",
            true,
            "owner_stop",
        ),
        ("none", "2026-12-23", "DISABLED", "stopped", true, ""),
        ("none", "denied", "DISABLED", "stopped", true, ""),
    ] {
        let fixture = Fixture::new();
        // The step runs in the checkout and reads the autopilot's function.
        fs::create_dir(fixture.0.join("scripts")).unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let autopilot = "scripts/aws-autopilot.sh";
        fs::copy(root.join(autopilot), fixture.0.join(autopilot)).unwrap();
        fixture.script("aws", NOTES_AWS);
        fixture.script(
            "date",
            "if [ \"$*\" = '-u -d -3 hours +%F' ]; then echo 2026-12-28; \
             else PATH=/usr/bin:/bin; date \"$@\"; fi\n",
        );
        // GitHub runs a step without its own shell line under `bash -e`.
        let output = fixture
            .command(&format!("set -e\n{script}"))
            .env("GITHUB_STEP_SUMMARY", fixture.0.join("summary"))
            .env("PINNED", pinned)
            .env("STOPPED", stopped)
            .env("RULE", rule)
            .env("ENVIRONMENT", "prod")
            .env("INSTANCE_ID", "i-owned-fixture")
            .env("INITIAL_STATE", state)
            .output()
            .unwrap();
        let row = (pinned, stopped, rule, state);
        assert_eq!(output.status.success(), succeeds, "{row:?}: {output:?}");
        let expected = if skip.is_empty() {
            String::new()
        } else {
            format!("DEPLOY_SKIP_REASON={skip}\n")
        };
        assert_eq!(fixture.text("environment"), expected, "{row:?}");
        assert_eq!(
            fixture.text("summary").contains("NOT INSTALLED"),
            !skip.is_empty(),
            "{row:?}"
        );
    }
    // Automatic runs only, and before anything that starts the server.
    let step = |marker: &str| {
        let (_, tail) = text.split_once(marker).expect(marker);
        let step = tail.split("\n      - name:").next().unwrap();
        let condition = step.lines().find(|l| l.starts_with("        if: "));
        condition.unwrap_or_default().trim().to_string()
    };
    assert_eq!(
        step(STEP),
        "if: github.ref_type != 'tag' && (github.event_name == 'push' || inputs.automatic_retry)"
    );
    const ENSURE: &str = "- name: Ensure instance running (self-start";
    assert_eq!(step(ENSURE), "if: env.DEPLOY_SKIP_REASON == ''");
    assert!(text.find(STEP).unwrap() < text.find(ENSURE).unwrap());
}

/// Only an install from a tag pins, only main deployed by hand unpins, and a
/// note that cannot be stored never fails a healthy install.
#[test]
fn test_a_tag_install_records_the_pin_and_a_hand_deploy_of_main_clears_it() {
    const STEP: &str = "- name: Record deployed binary git SHA to SSM (B9 deploy provenance)";
    let script = plain_step(STEP);
    for (pin, fails) in [(SHA, false), ("none", false), ("", false), (SHA, true)] {
        let fixture = Fixture::new();
        fixture.script(
            "aws",
            "echo \"$*\" >> \"$FIXTURE/calls\"; [ \"$FAILS\" = false ]\n",
        );
        let output = fixture
            .command(&format!("set -e\n{script}"))
            .env("GITHUB_SHA", SHA)
            .env("PIN", pin)
            .env("FAILS", fails.to_string())
            .output()
            .unwrap();
        assert!(output.status.success(), "{pin} {fails}: {output:?}");
        let calls = fixture.text("calls");
        assert!(calls.contains(&format!(
            "--name /tickvault/prod/deploy/binary-git-sha --type String --overwrite --value {SHA}\n"
        )));
        let stored = format!(
            "--name /tickvault/prod/deploy/pinned-git-sha --type String --overwrite --value {pin}\n"
        );
        assert_eq!(calls.contains(&stored), !pin.is_empty(), "{calls}");
        assert_eq!(calls.lines().count(), 1 + usize::from(!pin.is_empty()));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).contains("::error::the pinned version"),
            fails
        );
    }
    let text = workflow();
    let (_, step) = text.split_once(STEP).unwrap();
    let step = step.split("\n      - name:").next().unwrap();
    assert!(step.contains(
        "PIN: ${{ github.ref_type == 'tag' && github.sha || (github.event_name == \
         'workflow_dispatch' && !inputs.automatic_retry && github.ref == 'refs/heads/main') \
         && 'none' || '' }}"
    ));
    // The role may store and read it.
    let oidc = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../deploy/aws/terraform/oidc.tf");
    let oidc = fs::read_to_string(oidc).unwrap();
    let arn = "parameter/tickvault/${var.environment}/deploy/pinned-git-sha\"";
    assert_eq!(oidc.matches(arn).count(), 2, "one write and one read grant");
}

/// Runs the start-of-deploy band check of `name` at `start` for `event`.
fn band_check(name: &str, event: &str, start: u32, day: (&str, &str), confirm: &str) -> Fixture {
    let script = step_script(&workflow_file(name), BAND_STEP)
        .replace("${{ github.event_name }}", event)
        .replace("${{ github.sha }}", SHA);
    assert!(!script.contains("${{"), "{name}: unexpected expression");
    let fixture = clock_fixture(start);
    let output = fixture
        .command(&script)
        .env("GITHUB_REF", "refs/heads/main")
        .env("CONFIRM_MARKET_HOURS", confirm)
        .env("IST_DAY", day.0)
        .env("IST_DOW", day.1)
        .output()
        .unwrap();
    let code = output.status.code().unwrap();
    fs::write(fixture.0.join("status"), code.to_string()).unwrap();
    fixture
}

#[test]
fn test_regression_deploy_and_terraform_wait_out_the_end_of_the_band() {
    let thursday = ("2026-12-24", "4");
    let sunday = ("2026-12-27", "7");
    for name in ["deploy-aws.yml", "terraform-apply.yml"] {
        for (start, day, confirm, status, ends) in [
            // A run that is ready early waits for 15:52 and then proceeds.
            (ist(15, 30), thursday, "no", "0", ist(15, 52)),
            (ist(15, 51), thursday, "no", "0", ist(15, 52)),
            (ist(15, 52), thursday, "no", "0", ist(15, 52)),
            // Earlier in the session it is refused at once, as before.
            (ist(15, 29), thursday, "no", "1", ist(15, 29)),
            (ist(9, 0), thursday, "no", "1", ist(9, 0)),
            // The emergency override and a weekend never wait.
            (ist(15, 40), thursday, "yes", "0", ist(15, 40)),
            (ist(15, 40), sunday, "no", "0", ist(15, 40)),
            // A Muhurat date is refused whole, whatever the wait did.
            (ist(15, 40), ("2026-11-09", "1"), "no", "1", ist(15, 52)),
        ] {
            let fixture = band_check(name, "workflow_dispatch", start, day, confirm);
            let row = (name, start, day, confirm);
            assert_eq!(fixture.text("status"), status, "{row:?}");
            assert_eq!(fixture.minute(), ends, "{row:?}");
        }
    }
}

/// Nothing is installed from 08:40 IST on, so a restart that takes minutes
/// ends before 09:00. Until 2026-12-24 both checks still passed at 08:59.
#[test]
fn test_regression_no_install_starts_in_the_minutes_before_the_market() {
    let thursday = ("2026-12-24", "4");
    for (start, allowed) in [
        (ist(8, 39), "deploy_allowed=true\n"),
        (ist(8, 40), "deploy_allowed=false\n"),
        (ist(8, 59), "deploy_allowed=false\n"),
        (ist(15, 45), "deploy_allowed=true\n"),
    ] {
        let fixture = band_check("deploy-aws.yml", "push", start, thursday, "");
        assert_eq!(fixture.text("status"), "0", "{start}");
        assert_eq!(fixture.text("outputs"), allowed, "{start}");
    }
    let script = step_run(&workflow(), SWAP_STEP);
    for (start, installs) in [
        (ist(8, 39), true),
        (ist(8, 40), false),
        (ist(8, 59), false),
        (ist(15, 51), false),
        (ist(15, 52), true),
    ] {
        let fixture = clock_fixture(start);
        let output = fixture
            .command(&script)
            .env("CONFIRM_MARKET_HOURS", "no")
            .env("IST_DAY", thursday.0)
            .env("IST_DOW", thursday.1)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), installs, "{start}: {output:?}");
        assert_eq!(
            fixture
                .text("environment")
                .contains("DEPLOY_SKIP_REASON=market_hours_swap_abort"),
            !installs,
            "{start}"
        );
    }
}

/// The server stops at 16:30 IST Mon-Fri (Quote 73; was 00:35 IST Tue-Sat under
/// Quote 71) whatever a deploy is doing. Automatic installs are refused from
/// 16:20 IST onward Mon-Fri (and Muhurat) and < 08:30 IST Tue-Sat (covering the
/// 16:30 stop, post-close sweeps, and overnight drain hold).
#[test]
fn test_regression_an_automatic_install_is_refused_close_to_the_daily_stop() {
    let script = step_run(&workflow(), SWAP_STEP);
    for (origin, ref_type, dow, start, installs) in [
        ("automatic_retry", "branch", "4", ist(16, 19), true),
        ("automatic_retry", "branch", "4", ist(16, 20), false),
        ("automatic_retry", "branch", "4", ist(16, 30), false),
        ("automatic_retry", "branch", "4", ist(16, 45), false),
        ("automatic_retry", "branch", "4", ist(23, 59), false),
        ("automatic_retry", "branch", "4", ist(0, 25), false),
        ("automatic_retry", "branch", "4", ist(7, 29), false),
        ("automatic_retry", "branch", "4", ist(8, 29), false),
        ("automatic_retry", "branch", "4", ist(8, 30), true),
        ("push", "branch", "4", ist(16, 19), true),
        ("push", "branch", "4", ist(16, 20), false),
        ("push", "branch", "4", ist(0, 25), false),
        // Saturday 00:25 IST is Friday's overnight off-window -> refused.
        ("push", "branch", "6", ist(0, 25), false),
        // Saturday 16:20 IST is weekend daytime (no 16:30 stop) -> allowed.
        ("push", "branch", "6", ist(16, 20), true),
        // Monday 00:25 IST is Sunday night (no overnight drain hold) -> allowed.
        ("push", "branch", "1", ist(0, 25), true),
        // A person decides for themselves.
        ("workflow_dispatch", "branch", "4", ist(16, 20), true),
        ("workflow_dispatch", "branch", "4", ist(1, 10), true),
        // So does the one who pushes a release tag: no automatic run ever
        // installs a tag, so a refusal here would be for good.
        ("push", "tag", "4", ist(16, 20), true),
    ] {
        let fixture = clock_fixture(start);
        let output = fixture
            .command(&script)
            .env("CONFIRM_MARKET_HOURS", "no")
            .env("DEPLOY_ORIGIN", origin)
            .env("GITHUB_REF_TYPE", ref_type)
            .env("IST_DAY", "2026-12-24")
            .env("IST_DOW", dow)
            .output()
            .unwrap();
        let row = (origin, ref_type, dow, start);
        assert_eq!(output.status.success(), installs, "{row:?}: {output:?}");
        assert_eq!(
            fixture
                .text("environment")
                .contains("DEPLOY_SKIP_REASON=too_close_to_stop"),
            !installs,
            "{row:?}"
        );
    }
}

/// The number between `before` and `after` in `text`.
fn number_between(text: &str, before: &str, after: &str) -> u32 {
    text.split_once(before)
        .and_then(|(_, tail)| tail.split_once(after))
        .unwrap_or_else(|| panic!("`{before}…{after}` not found"))
        .0
        .trim()
        .parse()
        .unwrap()
}

/// A job that runs past its limit ends as "cancelled", not "failed". Until
/// 2026-12-24 the deploy job's limit (60 min) was below the sum of its own
/// waits, and the failure messages were only sent on `failure()`.
#[test]
fn test_regression_deploy_job_outlasts_its_own_waits_and_reports_a_timeout() {
    // Seconds one poll takes: its 5 s sleep plus the API calls (measured
    // about 6.3 s, runs 29269805430 / 29273283894).
    const POLL_SECS: u32 = 7;
    // One readiness probe: two API calls around a 4 s sleep.
    const PROBE_SECS: u32 = 7;
    let text = workflow();
    let (_, deploy) = text.split_once("\n  deploy:\n").expect("deploy job");
    let start = deploy
        .split_once("- name: Ensure instance running")
        .and_then(|(_, tail)| tail.split_once("\n      - name:"))
        .expect("start step")
        .0;
    let start_polls: u32 = start
        .match_indices("for _ in $(seq 1 ")
        .map(|(at, _)| number_between(&start[at..], "$(seq 1 ", ")"))
        .sum();
    assert_eq!(start_polls, 24 + 36 + 36);
    let box_polls = number_between(deploy, "echo \"poll $i/", ": status=$STATUS\"");
    assert!(deploy.contains(&format!("for i in $(seq 1 {box_polls}); do\n")));
    let ready_secs = number_between(deploy, "READINESS_TIMEOUT_SECS: \"", "\"");
    let ready_poll = number_between(deploy, "READINESS_POLL_SECS: \"", "\"");
    let hold_secs = number_between(deploy, "READINESS_HOLD_SECS: \"", "\"");
    let restore_polls = number_between(
        deploy.split_once("RB_CMD=").expect("restore dispatch").1,
        "for _ in $(seq 1 ",
        ");",
    );
    let log_secs = 12 * 28;
    assert!(deploy.contains("for i in $(seq 1 12); do\n            sleep 25\n"));
    // The wait for Terraform: a 30 s sleep and about 10 short API calls.
    let terraform_secs = 20 * 40;
    assert!(deploy.contains("for _ in $(seq 1 20); do if tf_current; then exit 0; fi; sleep 30;"));
    let waits = (start_polls + box_polls + restore_polls) * POLL_SECS
        + (ready_secs + hold_secs) / ready_poll * (ready_poll + PROBE_SECS)
        + log_secs
        + terraform_secs;
    let limit = number_between(deploy, "    timeout-minutes: ", "\n");
    assert!(
        limit * 60 >= waits + 300,
        "the deploy job may be cut off: limit {limit} min, its waits add up to {} min",
        waits / 60
    );
    // Longer than the 60-minute role session, so it is renewed on the way.
    let wait = deploy
        .find("- name: Wait for SSM command completion")
        .unwrap();
    let refresh = deploy
        .find("- name: Refresh AWS credentials for the rest of the job")
        .unwrap();
    let ready = deploy.find("- name: Verify app readiness").unwrap();
    assert!(wait < refresh && refresh < ready);
    // Both jobs tell the owner when they were cut off.
    for step in [
        "Configure AWS credentials for failure notify",
        "Resolve AWS account id for failure notify",
        "Notify Telegram on build failure",
        "Notify Telegram on failure",
    ] {
        let (_, tail) = text
            .split_once(&format!("- name: {step}"))
            .unwrap_or_else(|| panic!("step `{step}`"));
        let condition = tail
            .lines()
            .find(|line| line.starts_with("        if: "))
            .unwrap();
        assert!(
            condition.contains("failure() || cancelled()"),
            "`{step}` stays silent when the job is cut off: {condition}"
        );
    }
}

/// GitHub ends a job that ran out of time as "cancelled". Until 2026-12-24 a
/// Terraform run cut off that way matched neither message step.
#[test]
fn test_regression_terraform_reports_every_way_an_apply_can_end() {
    let text = workflow_file("terraform-apply.yml");
    let condition = |step: &str| {
        let (_, tail) = text
            .split_once(&format!("- name: {step}\n"))
            .unwrap_or_else(|| panic!("step `{step}`"));
        tail.lines()
            .find(|line| line.starts_with("        if: "))
            .unwrap()
            .to_string()
    };
    assert!(condition("Notify on success").contains("needs.terraform-apply.result == 'success'"));
    let failure = condition("Notify on failure");
    for job in ["terraform-plan", "terraform-apply"] {
        for result in ["failure", "cancelled"] {
            assert!(
                failure.contains(&format!("needs.{job}.result == '{result}'")),
                "nobody is told when {job} ends as {result}: {failure}"
            );
        }
    }
    assert!(!failure.contains("&&"), "{failure}");
}

/// `step`'s shell with every `${{ … }}` replaced by `x`.
fn plain_step(marker: &str) -> String {
    let script = step_script(&workflow(), marker);
    let mut parts = script.split("${{");
    let mut plain = parts.next().unwrap().to_string();
    for part in parts {
        let (_, rest) = part.split_once("}}").expect("closed expression");
        plain.push('x');
        plain.push_str(rest);
    }
    plain
}

/// The server as the readiness step sees it: probe N answers line N of
/// `states` (the last line repeats, `none` is no answer).
const VERIFY_AWS: &str = r#"
case "$1 $2" in
  'ssm send-command')
    case "$*" in
      *NRESTARTS=*) echo probe;;
      *JOURNAL-LAST-20*) echo external;;
      *--restore-deploy*) echo restore; echo yes > "$FIXTURE/restored";;
      *) echo diagnostics;;
    esac;;
  'ssm get-command-invocation')
    case "$*" in
      *'--command-id probe '*)
        n=$(cat "$FIXTURE/n" 2>/dev/null || echo 0); n=$((n + 1)); echo "$n" > "$FIXTURE/n"
        line=$(sed -n "${n}p" "$FIXTURE/states"); [ -n "$line" ] || line=$(tail -n 1 "$FIXTURE/states")
        [ "$line" = none ] || echo "$line";;
      *'--command-id external '*) cat "$FIXTURE/external";;
      *'--command-id restore '*ResponseCode*) echo '87 back';;
      *'--command-id restore '*) echo Success;;
      *) echo journal;;
    esac;;
  *) echo "unexpected aws call: $*" >&2; exit 98;;
esac
"#;

/// Until 2026-12-24 the first "active" reading ended the check and the first
/// restart count read was taken as normal, so a build that crashed right after
/// it was ready passed; and a stopped or unreadable app passed as "slow".
#[test]
fn test_regression_a_deploy_is_verified_only_by_an_app_that_stays_up() {
    let script = plain_step("- name: Verify app readiness (gate on readiness");
    let stopped = "ActiveState=inactive\nSubState=dead\nResult=success\n";
    let crashed = "ActiveState=activating\nSubState=auto-restart\nResult=exit-code\n";
    // What `systemctl` answers in turn; then: verified, restored, stopped by
    // somebody else.
    for (states, external, verified, restored, outside) in [
        ("STATE=active NRESTARTS=0", crashed, true, false, false),
        // One crash before the first reading: 1 is not the normal value.
        ("STATE=active NRESTARTS=1", crashed, false, true, false),
        // It crashes 30 s after it was ready.
        (
            "STATE=active NRESTARTS=0\nSTATE=active NRESTARTS=0\n\
             STATE=activating NRESTARTS=0\nSTATE=active NRESTARTS=1",
            crashed,
            false,
            true,
            false,
        ),
        ("STATE=failed NRESTARTS=5", crashed, false, true, false),
        // A slow start, a slow start that ends, and one probe with no answer.
        ("STATE=activating NRESTARTS=0", crashed, true, false, false),
        (
            "STATE=activating NRESTARTS=0\nSTATE=active NRESTARTS=0",
            crashed,
            true,
            false,
            false,
        ),
        (
            "STATE=active NRESTARTS=0\nnone\nSTATE=active NRESTARTS=0",
            crashed,
            true,
            false,
            false,
        ),
        // Somebody stopped it: not a pass, and not a crash to roll back.
        ("STATE=inactive NRESTARTS=0", stopped, false, false, true),
        // Stopped and started again by somebody.
        (
            "STATE=inactive NRESTARTS=0\nSTATE=active NRESTARTS=0",
            stopped,
            true,
            false,
            false,
        ),
        // No answer at all.
        ("none", crashed, false, false, false),
    ] {
        let fixture = Fixture::new();
        fixture.script("aws", VERIFY_AWS);
        fs::write(fixture.0.join("states"), format!("{states}\n")).unwrap();
        fs::write(fixture.0.join("external"), external).unwrap();
        let text = workflow();
        let number =
            |key: &str| number_between(&text, &format!("          {key}: \""), "\"").to_string();
        let mut command = fixture.command(&script);
        for key in [
            "READINESS_HOLD_SECS",
            "READINESS_TIMEOUT_SECS",
            "READINESS_POLL_SECS",
        ] {
            command.env(key, number(key));
        }
        let output = command.output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout).into_owned();
        assert_eq!(output.status.success(), verified, "{states}: {output:?}");
        assert_eq!(said.contains("DEPLOY VERIFIED"), verified, "{states}");
        assert_eq!(!fixture.text("restored").is_empty(), restored, "{states}");
        assert_eq!(
            fixture
                .text("environment")
                .contains("EXTERNAL_STOP_DETECTED=yes"),
            outside,
            "{states}"
        );
        if states == "none" {
            assert!(said.contains("could not be read"), "{said}");
        }
        if states == "STATE=active NRESTARTS=0" {
            let probes: u32 = fixture.text("n").trim().parse().unwrap();
            assert!(
                probes >= 7,
                "60 s at one probe in 10 s, not {probes} probes"
            );
        }
    }
}

/// Until 2026-12-24 the deploy stopped a server it had started without asking
/// whether the app was still writing the day's data (operator Quote 31).
#[test]
fn test_regression_the_final_stop_leaves_a_held_server_running() {
    const HELD_AWS: &str = r#"
case "$1 $2" in
  'ssm get-parameter')
    case "$*" in
      *'/tickvault/prod/drain-hold '*) f=hold;;
      *'/tickvault/prod/keep-alive-until '*) f=keep;;
      *'/tickvault/prod/holiday-stop-date '*) f=hstop;;
      *) exit 97;;
    esac
    [ -s "$FIXTURE/$f" ] || { echo ParameterNotFound >&2; exit 254; }
    cat "$FIXTURE/$f";;
  'ssm send-command') echo marker;;
  'ssm wait') :;;
  'ec2 stop-instances') echo yes > "$FIXTURE/stopped";;
  *) exit 98;;
esac
"#;
    let script = step_run(
        &workflow(),
        "- name: Stop the box this run self-started (if now outside the up-window)",
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let hold = |state: &str, until: u64| {
        format!(
            r#"{{"left":"seals","state":"{state}","until_unix":{until},"v":1,"written_unix":1}}"#
        )
    };
    for (hold, keep, stops) in [
        (hold("holding", now + 1_200), "", false),
        (hold("holding", now - 1), "", true),
        // More than an hour ahead is not a real hold, as in the stop Lambdas.
        (hold("holding", now + 7_200), "", true),
        (hold("released", 0), "", true),
        (hold("released", now + 1_200), "", true),
        ("not a record".to_string(), "", true),
        (String::new(), "", true),
        (String::new(), "2099-01-01T00:00:00", false),
        (String::new(), "2099-01-01T00:00:00+05:30", false),
        (String::new(), "2020-01-01T00:00:00", true),
        (String::new(), "soon", true),
    ] {
        let fixture = Fixture::new();
        fixture.script("aws", HELD_AWS);
        fs::write(fixture.0.join("hold"), &hold).unwrap();
        fs::write(fixture.0.join("keep"), keep).unwrap();
        let output = fixture.command(&script).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            !fixture.text("stopped").is_empty(),
            stops,
            "hold `{hold}`, keep `{keep}`: {output:?}"
        );
    }
    // The role that runs this may read both; without it every read is empty.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let oidc = fs::read_to_string(root.join("../../deploy/aws/terraform/oidc.tf")).unwrap();
    for name in ["drain-hold", "keep-alive-until"] {
        assert!(
            oidc.contains(&format!(
                "parameter/tickvault/${{var.environment}}/{name}\""
            )),
            "{name}"
        );
    }
}

/// A merge by hand that changes the cloud setup and the app starts both
/// workflows at once. Until 2026-12-24 only the two other deploy routes
/// waited for Terraform.
#[test]
fn test_regression_a_pushed_merge_waits_for_its_terraform_commit() {
    const STEP: &str = "- name: Leave the commit to the after-close run while its Terraform";
    let text = workflow();
    let script = step_run(&text, STEP);
    for (applied_at, github_answers, installs) in [
        (0, true, true),
        // The apply that started with this run ends a few minutes later.
        (ist(15, 58), true, true),
        (ist(23, 0), true, false),
        // GitHub gives no answer: not known to be applied.
        (0, false, false),
    ] {
        let fixture = clock_fixture(ist(15, 53));
        fixture.script("gh", if github_answers { GH } else { "exit 1\n" });
        let folder = fixture.0.join(".github/workflows");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(AFTER_CLOSE), workflow_file(AFTER_CLOSE)).unwrap();
        let output = fixture
            .command(&script)
            .env("GITHUB_REPOSITORY", "owner/repository")
            .env("MAIN", MAIN_SHA)
            .env("DEPLOYED", OLD_SHA)
            .env("APPLIED_AT", applied_at.to_string())
            .output()
            .unwrap();
        let row = (applied_at, github_answers);
        assert!(output.status.success(), "{row:?}: {output:?}");
        assert_eq!(
            fixture.text("environment"),
            if installs {
                ""
            } else {
                "DEPLOY_SKIP_REASON=terraform_not_applied\n"
            },
            "{row:?}: {output:?}"
        );
        // Twenty short waits (the fixture's clock moves a minute in each).
        let waited = if installs {
            applied_at.max(ist(15, 53))
        } else {
            ist(16, 13)
        };
        assert_eq!(fixture.minute(), waited, "{row:?}");
    }
    // Before the last clock check, so its wait cannot carry an install past
    // it. For merges only: a tag is delivered by nobody else, and a person
    // decides for themselves.
    let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("`{needle}`"));
    assert!(at(STEP) < at(SWAP_STEP) && at(SWAP_STEP) < at("- name: Run SSM command — download"));
    let (_, step) = text.split_once(STEP).unwrap();
    let condition = step
        .lines()
        .find(|line| line.starts_with("        if: "))
        .unwrap();
    assert_eq!(
        condition.trim(),
        "if: env.DEPLOY_SKIP_REASON == '' && github.event_name == 'push' && \
         github.ref == 'refs/heads/main'"
    );
}

/// One commit is compiled once: a run that deferred, or that found the server
/// stopped, leaves its binaries for the next run of the same commit.
#[test]
fn deploy_reuses_the_binaries_of_the_same_commit() {
    let text = workflow();
    let build = text
        .split_once("\n  build:\n")
        .and_then(|(_, tail)| tail.split_once("\n  guard_market_hours:\n"))
        .unwrap()
        .0;
    let (_, reuse) = build
        .split_once("- name: Reuse this commit's binaries if an earlier run built them")
        .expect("reuse step");
    let reuse = reuse.split("\n      - name:").next().unwrap();
    for needle in [
        "id: built",
        "uses: actions/cache@",
        "path: dist\n",
        "key: deploy-binaries-arm64-musl-${{ github.sha }}",
    ] {
        assert!(reuse.contains(needle), "reuse step lacks `{needle}`");
    }
    assert!(
        !reuse.contains("restore-keys"),
        "a partial key could install another commit's binaries"
    );
    for step in [
        "Install Rust toolchain",
        "Install ARM64 musl build deps",
        "Cache cargo registry + target",
        "Build tickvault release binary",
        "Build smoke_test binary",
        "Verify binaries exist",
        "Stage app, smoke test",
    ] {
        let (_, tail) = build
            .split_once(&format!("      - name: {step}"))
            .unwrap_or_else(|| panic!("build step `{step}`"));
        assert!(
            tail.split("\n      - name:")
                .next()
                .unwrap()
                .contains("\n        if: steps.built.outputs.cache-hit != 'true'\n"),
            "`{step}` must be skipped when the binaries exist"
        );
    }
    // The upload is unconditional: the deploy job downloads it either way.
    let (_, upload) = build
        .split_once("      - name: Upload artifact")
        .expect("upload step");
    let upload = upload.split("\n      - name:").next().unwrap();
    assert!(!upload.contains("\n        if:"));
}

/// RT4-#2 (2026-12-27): between `00:05` and `00:30` IST on `D+1` after a weekday
/// NSE holiday `D`, `is_box_up_window()` is still true (`UTC < 19:05` on day `D`).
/// `scripts/aws-autopilot.sh` must evaluate the holiday-stop marker, the
/// `config/base.toml` holiday list, the unreadable-calendar guard, `LAUNCHED`,
/// and `STATE="stopping"` against the operating day (`date -u -d '-3 hours' +%F`),
/// so it NEVER wakes a holiday-stopped box past midnight IST and NEVER misblames
/// the 08:30 start on a normal trading night.
#[test]
fn test_regression_wave47_autopilot_never_wakes_holiday_box_past_midnight_ist() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let sh = fs::read_to_string(root.join("scripts/aws-autopilot.sh")).unwrap();
    let between = |from: &str, to: &str| -> String {
        let start = sh.find(from).unwrap_or_else(|| panic!("lost `{from}`"));
        let end = sh[start..]
            .find(to)
            .unwrap_or_else(|| panic!("lost `{to}`"));
        sh[start..start + end + to.len()].to_string()
    };
    let up_win = between("is_box_up_window() {", "\n}\n");
    let owner = between("owner_keeps_it_off() {", "\n}\n");
    let stopped = between(
        "elif [ \"$STATE\" = \"stopped\" ]; then",
        "\n  STATE=\"stopped\"\n",
    );
    let stopping = between("elif [ \"$STATE\" = \"stopping\" ]; then", "\n  fi\n");

    const AP_DATE: &str = r#"
case "$*" in
  '-u +%H') echo "$UTC_H";;
  '-u +%M') echo "$UTC_M";;
  '-u +%u') echo "$UTC_DOW";;
  '-u +%Y-%m') echo "$UTC_MONTH";;
  '-u -d -3 hours +%F') echo "$SESSION_DAY";;
  '+%F') echo "$IST_DATE";;
  '+%H%M') echo "$IST_HHMM";;
  *) exec /usr/bin/date "$@";;
esac
"#;
    const AP_AWS: &str = r#"
case "$*" in
  *holiday-stop-date*) [ -n "${HMARKER:-}" ] || exit 254; echo "$HMARKER";;
  *owner-stop-day*) exit 254;;
  *budget-stop-month*) echo ParameterNotFound >&2; exit 254;;
  *describe-instances*) [ -n "${LAUNCHED:-}" ] || exit 254; echo "$LAUNCHED";;
  *start-instances*) echo STARTED >> "$FIXTURE/started";;
  *) echo "unexpected aws: $*" >&2; exit 97;;
esac
"#;

    let harness = format!(
        "set -uo pipefail\nREGION=ap-south-1; INSTANCE_ID=i-holiday; ENVIRONMENT=prod\n\
         diagnose_eventbridge_start() {{ echo BLAMED; }}\n\
         note_ok() {{ echo \"OK $1\"; }}\n\
         note_heal() {{ echo \"HEAL $1\"; }}\n\
         note_issue() {{ echo \"ISSUE $1\"; }}\n\
         {up_win}\n{owner}\n\
         if false; then :\n{stopped}\n{stopping}\nfi\n"
    );

    // 0. Quote 73 (08:30-16:30 IST, up-window 03:00-10:50 UTC): post-midnight
    //    18:35..18:54 UTC (00:05..00:24 IST) is outside the up-window and NEVER wakes the box.
    for (utc_h, utc_m, ist_hhmm) in [("18", "35", "0005"), ("18", "54", "0024")] {
        let fx_off = Fixture::new();
        fx_off.script("date", AP_DATE);
        fx_off.script("aws", AP_AWS);
        let out_off = fx_off
            .command(&harness)
            .env("STATE", "stopped")
            .env("UTC_H", utc_h)
            .env("UTC_M", utc_m)
            .env("UTC_DOW", "5")
            .env("UTC_MONTH", "2026-10")
            .env("IST_DATE", "2026-10-03")
            .env("IST_HHMM", ist_hhmm)
            .env("SESSION_DAY", "2026-10-02")
            .output()
            .unwrap();
        let stdout_off = String::from_utf8_lossy(&out_off.stdout);
        assert!(out_off.status.success(), "{ist_hhmm}: {out_off:?}");
        assert!(
            stdout_off.contains("outside the 08:30-16:30 IST up-window"),
            "{ist_hhmm}: {stdout_off}"
        );
        assert!(
            fx_off.text("started").is_empty(),
            "post-midnight {ist_hhmm} IST must never wake the box under Quote 73"
        );
    }

    // Friday 2026-10-02 is a weekday NSE holiday; during the 08:30-16:20 IST
    // up-window (04:30, 07:00, 10:45 UTC = 10:00, 12:30, 16:15 IST), autopilot
    // must still honour the SSM marker, config/base.toml holidays, and unreadable-calendar fail-closed.
    for (utc_h, utc_m, ist_hhmm) in [
        ("04", "30", "1000"),
        ("07", "00", "1230"),
        ("10", "45", "1615"),
    ] {
        // 1. Holiday-stop SSM marker alone keeps the box stopped during the up-window.
        let fx = Fixture::new();
        fx.script("date", AP_DATE);
        fx.script("aws", AP_AWS);
        fs::create_dir_all(fx.0.join("config")).unwrap();
        fs::write(
            fx.0.join("config/base.toml"),
            "[[trading.nse_holidays]]\ndate = \"2026-01-26\"\n",
        )
        .unwrap();
        let out = fx
            .command(&harness)
            .env("STATE", "stopped")
            .env("UTC_H", utc_h)
            .env("UTC_M", utc_m)
            .env("UTC_DOW", "5")
            .env("UTC_MONTH", "2026-10")
            .env("IST_DATE", "2026-10-02")
            .env("IST_HHMM", ist_hhmm)
            .env("SESSION_DAY", "2026-10-02")
            .env("HMARKER", "2026-10-02")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{ist_hhmm}: {out:?}");
        assert!(
            stdout.contains("NSE-holiday self-stop marker"),
            "{ist_hhmm}: {stdout}"
        );
        assert!(
            fx.text("started").is_empty(),
            "holiday marker must prevent wake at {ist_hhmm} IST"
        );

        // 2. Missing SSM marker: config/base.toml [[trading.nse_holidays]] still blocks wake.
        let fx_cal = Fixture::new();
        fx_cal.script("date", AP_DATE);
        fx_cal.script("aws", AP_AWS);
        fs::create_dir_all(fx_cal.0.join("config")).unwrap();
        fs::write(
            fx_cal.0.join("config/base.toml"),
            "[[trading.nse_holidays]]\ndate = \"2026-10-02\"\n",
        )
        .unwrap();
        let out_cal = fx_cal
            .command(&harness)
            .env("STATE", "stopped")
            .env("UTC_H", utc_h)
            .env("UTC_M", utc_m)
            .env("UTC_DOW", "5")
            .env("UTC_MONTH", "2026-10")
            .env("IST_DATE", "2026-10-02")
            .env("IST_HHMM", ist_hhmm)
            .env("SESSION_DAY", "2026-10-02")
            .output()
            .unwrap();
        let stdout_cal = String::from_utf8_lossy(&out_cal.stdout);
        assert!(out_cal.status.success(), "{ist_hhmm}: {out_cal:?}");
        assert!(
            stdout_cal.contains("2026-10-02 is an NSE holiday"),
            "{ist_hhmm}: {stdout_cal}"
        );
        assert!(
            fx_cal.text("started").is_empty(),
            "calendar holiday must prevent wake at {ist_hhmm} IST"
        );

        // 3. Missing SSM marker AND unreadable config/base.toml: fails closed during the up-window.
        let fx_unreadable = Fixture::new();
        fx_unreadable.script("date", AP_DATE);
        fx_unreadable.script("aws", AP_AWS);
        let out_unreadable = fx_unreadable
            .command(&harness)
            .env("STATE", "stopped")
            .env("UTC_H", utc_h)
            .env("UTC_M", utc_m)
            .env("UTC_DOW", "5")
            .env("UTC_MONTH", "2026-10")
            .env("IST_DATE", "2026-10-02")
            .env("IST_HHMM", ist_hhmm)
            .env("SESSION_DAY", "2026-10-02")
            .output()
            .unwrap();
        let stdout_unreadable = String::from_utf8_lossy(&out_unreadable.stdout);
        assert!(
            out_unreadable.status.success(),
            "{ist_hhmm}: {out_unreadable:?}"
        );
        assert!(
            stdout_unreadable.contains("unreadable — not starting"),
            "{ist_hhmm}: {stdout_unreadable}"
        );
        assert!(
            fx_unreadable.text("started").is_empty(),
            "unreadable calendar must fail closed at {ist_hhmm} IST"
        );
    }

    // 4. STATE="stopping" on a holiday during the up-window is expected (OK, no ISSUE).
    let fx_stopping = Fixture::new();
    fx_stopping.script("date", AP_DATE);
    fx_stopping.script("aws", AP_AWS);
    fs::create_dir_all(fx_stopping.0.join("config")).unwrap();
    fs::write(
        fx_stopping.0.join("config/base.toml"),
        "[[trading.nse_holidays]]\ndate = \"2026-10-02\"\n",
    )
    .unwrap();
    let out_stopping = fx_stopping
        .command(&harness)
        .env("STATE", "stopping")
        .env("UTC_H", "07")
        .env("UTC_M", "00")
        .env("UTC_DOW", "5")
        .env("UTC_MONTH", "2026-10")
        .env("IST_DATE", "2026-10-02")
        .env("IST_HHMM", "1230")
        .env("SESSION_DAY", "2026-10-02")
        .output()
        .unwrap();
    let stdout_stopping = String::from_utf8_lossy(&out_stopping.stdout);
    assert!(out_stopping.status.success(), "{out_stopping:?}");
    assert!(
        stdout_stopping.contains("OK EC2 instance stopping (expected"),
        "{stdout_stopping}"
    );
    assert!(!stdout_stopping.contains("ISSUE"), "{stdout_stopping}");

    // 5. Normal trading Friday 2026-10-09 at 16:15 IST (10:45 UTC):
    //    box started at 08:30 IST (03:00:05 UTC) on 2026-10-09 and died -> autopilot
    //    restarts it AND recognises it started today (never misblames EventBridge).
    let fx_normal = Fixture::new();
    fx_normal.script("date", AP_DATE);
    fx_normal.script("aws", AP_AWS);
    fs::create_dir_all(fx_normal.0.join("config")).unwrap();
    fs::write(
        fx_normal.0.join("config/base.toml"),
        "[[trading.nse_holidays]]\ndate = \"2026-10-02\"\n",
    )
    .unwrap();
    let out_normal = fx_normal
        .command(&harness)
        .env("STATE", "stopped")
        .env("UTC_H", "10")
        .env("UTC_M", "45")
        .env("UTC_DOW", "5")
        .env("UTC_MONTH", "2026-10")
        .env("IST_DATE", "2026-10-09")
        .env("IST_HHMM", "1615")
        .env("SESSION_DAY", "2026-10-09")
        .env("LAUNCHED", "2026-10-09T03:00:05+00:00")
        .output()
        .unwrap();
    let stdout_normal = String::from_utf8_lossy(&out_normal.stdout);
    assert!(out_normal.status.success(), "{out_normal:?}");
    assert!(
        stdout_normal.contains("EC2 instance started today at 08:30 IST"),
        "{stdout_normal}"
    );
    assert!(!stdout_normal.contains("BLAMED"), "{stdout_normal}");
    assert!(
        !fx_normal.text("started").is_empty(),
        "normal trading day at 16:15 IST must still heal a stopped box"
    );
}

/// RT4-#5 (2026-12-27) + Quote 73 (2026-12-30): `.github/workflows/deploy-aws.yml`
/// honours holiday rollover across midnight IST AND the 08:30-16:30 IST up-window:
///   1. `Ensure instance running` refuses to start a holiday-stopped box when
///      `HSTOP = D` and `SESSION_DAY = D` (`workflow_dispatch` at 00:05..00:30 D+1
///      AND all origins during 08:30..16:30 daytime on holiday D).
///   2. `Stop the box this run self-started` stops the box on holiday D, outside
///      08:30-16:30 IST (including post-midnight D+1), while leaving a normal
///      daytime session and a Muhurat session running.
#[test]
fn test_regression_wave47_deploy_workflow_respects_holiday_rollover_past_midnight_ist() {
    let wf = workflow();
    let ensure_script = step_run(
        &wf,
        "- name: Ensure instance running (self-start + wait for SSM online)",
    );

    // Part A1: workflow_dispatch at 00:05, 00:15, 00:30 IST on Tue D+1 (2026-11-03)
    // after Mon holiday D (2026-11-02) with HSTOP=2026-11-02 skips green with holiday_stop.
    for hhmm in ["0005", "0015", "0030"] {
        let fx = Fixture::new();
        let out = fx
            .command(&ensure_script)
            .env("DEPLOY_ORIGIN", "workflow_dispatch")
            .env("BUDGET_MODE", "absent")
            .env("HOLIDAY_MODE", "current") // 2026-11-02
            .env("INITIAL_CLOCK", format!("2 {hhmm}"))
            .env("IST_DATE", "2026-11-03")
            .env("SESSION_DAY", "2026-11-02")
            .output()
            .unwrap();
        assert!(out.status.success(), "workflow_dispatch {hhmm}: {out:?}");
        assert_eq!(
            fx.text("environment"),
            "DEPLOY_SKIP_REASON=holiday_stop\n",
            "workflow_dispatch {hhmm}: {out:?}"
        );
        assert_eq!(
            fx.text("calls").matches("ec2 start-instances").count(),
            0,
            "workflow_dispatch {hhmm}: must never start a holiday-stopped box past midnight IST"
        );
    }

    // Part A2: during the 08:30-16:30 IST up-window on Mon holiday D (2026-11-02),
    // ALL origins skip green with holiday_stop and 0 starts.
    for origin in ["push", "automatic_retry", "workflow_dispatch"] {
        let fx = Fixture::new();
        let out = fx
            .command(&ensure_script)
            .env("DEPLOY_ORIGIN", origin)
            .env("BUDGET_MODE", "absent")
            .env("HOLIDAY_MODE", "current") // 2026-11-02
            .env("INITIAL_CLOCK", "1 1010")
            .env("IST_DATE", "2026-11-02")
            .env("SESSION_DAY", "2026-11-02")
            .output()
            .unwrap();
        assert!(out.status.success(), "{origin}: {out:?}");
        assert_eq!(
            fx.text("environment"),
            "DEPLOY_SKIP_REASON=holiday_stop\n",
            "{origin}: {out:?}"
        );
        assert_eq!(
            fx.text("calls").matches("ec2 start-instances").count(),
            0,
            "{origin}: must never start a holiday-stopped box"
        );
    }

    // Part B: Stop the box this run self-started respects 08:30-16:30 IST, holiday rollover & Muhurat.
    const SELF_STOP_AWS: &str = r#"
case "$1 $2" in
  'ssm get-parameter')
    case "$*" in
      *'/tickvault/prod/drain-hold '*) f=hold;;
      *'/tickvault/prod/keep-alive-until '*) f=keep;;
      *'/tickvault/prod/holiday-stop-date '*) f=hstop;;
      *) exit 97;;
    esac
    [ -s "$FIXTURE/$f" ] || { echo ParameterNotFound >&2; exit 254; }
    cat "$FIXTURE/$f";;
  'ssm send-command') echo marker;;
  'ssm wait') :;;
  'ec2 stop-instances') echo yes > "$FIXTURE/stopped";;
  *) exit 98;;
esac
"#;
    let stop_script = step_run(
        &wf,
        "- name: Stop the box this run self-started (if now outside the up-window)",
    );

    for (label, dow, hhmm, ist_date, session_day, hstop, calendar, expect_stop) in [
        (
            "holiday daytime via HSTOP",
            "5",
            "1200",
            "2026-10-02",
            "2026-10-02",
            "2026-10-02",
            None,
            true,
        ),
        (
            "holiday post-midnight D+1 via HSTOP",
            "6",
            "0015",
            "2026-10-03",
            "2026-10-02",
            "2026-10-02",
            None,
            true,
        ),
        (
            "holiday post-midnight D+1 via config/base.toml",
            "6",
            "0015",
            "2026-10-03",
            "2026-10-02",
            "",
            Some("[[trading.nse_holidays]]\ndate = \"2026-10-02\"\n"),
            true,
        ),
        (
            "normal Friday post-midnight D+1 now stops under Quote 73 (outside 08:30-16:30 IST)",
            "6",
            "0015",
            "2026-10-10",
            "2026-10-09",
            "",
            Some("[[trading.nse_holidays]]\ndate = \"2026-10-02\"\n"),
            true,
        ),
        (
            "normal Friday daytime inside 08:30-16:30 IST leaves box running",
            "5",
            "1555",
            "2026-10-09",
            "2026-10-09",
            "",
            Some("[[trading.nse_holidays]]\ndate = \"2026-10-02\"\n"),
            false,
        ),
        (
            "Muhurat Sunday always leaves box running even if holiday marker present",
            "7",
            "1430",
            "2026-11-08",
            "2026-11-08",
            "2026-11-08",
            Some(
                "[[trading.nse_holidays]]\ndate = \"2026-11-08\"\n\
                 [[trading.muhurat_trading_dates]]\ndate = \"2026-11-08\"\n",
            ),
            false,
        ),
    ] {
        let fx = Fixture::new();
        fx.script("aws", SELF_STOP_AWS);
        if !hstop.is_empty() {
            fs::write(fx.0.join("hstop"), hstop).unwrap();
        }
        if let Some(cal) = calendar {
            fs::create_dir_all(fx.0.join("config")).unwrap();
            fs::write(fx.0.join("config/base.toml"), cal).unwrap();
        }
        let out = fx
            .command(&stop_script)
            .env("IST_DOW", dow)
            .env("IST_HHMM", hhmm)
            .env("IST_DATE", ist_date)
            .env("SESSION_DAY", session_day)
            .output()
            .unwrap();
        assert!(out.status.success(), "{label}: {out:?}");
        assert_eq!(
            !fx.text("stopped").is_empty(),
            expect_stop,
            "{label}: {out:?}"
        );
    }
}

/// Wave 48 + RT3 #1/#5 + Quote 73:
/// 1. `deploy-aws.yml` retains `SESSION_DAY` rollover (`+4 hours 55 minutes`), so
///    Tue `00:10 IST` maps to Monday while Tue `08:00 IST` maps to Tuesday.
/// 2. `config/base.toml` `[[trading.nse_holidays]]` fallback skips automated
///    `push` and `automatic_retry` runs during the up-window when SSM
///    `holiday-stop-date` is absent (while honouring `[[trading.muhurat_trading_dates]]`),
///    AND lets manual `workflow_dispatch` override once SSM `holiday-stop-date` is deleted.
/// 3. `scripts/aws-autopilot.sh` cuts `is_box_up_window` at `10:50 UTC`
///    (`16:20 IST`, Quote 73), uses `|| true` + `${APP:-inactive}`/`${ENABLED:-disabled}`
///    so non-zero `systemctl` output is never doubled, and only treats
///    `inactive` as scheduled shutdown inside `1050..=1120 UTC` Mon–Fri.
#[test]
fn test_wave48_monday_holiday_tuesday_0010_rollover_and_autopilot_1855_cutoff() {
    let wf = workflow();
    let ensure_script = step_run(
        &wf,
        "- name: Ensure instance running (self-start + wait for SSM online)",
    );
    assert!(
        ensure_script.contains("date -u -d '+4 hours 55 minutes' +%F"),
        "deploy-aws.yml must retain SESSION_DAY rollover (+4 hours 55 minutes)"
    );

    // 1. Verify real GNU date arithmetic for +4 hours 55 minutes (IST - 35m):
    //    Tue 2026-11-03 00:10 IST (Mon 18:40 UTC) -> 2026-11-02 (Monday)
    //    Tue 2026-11-03 00:34 IST (Mon 19:04 UTC) -> 2026-11-02 (Monday)
    //    Tue 2026-11-03 00:35 IST (Mon 19:05 UTC) -> 2026-11-03 (Tuesday)
    //    Tue 2026-11-03 08:00 IST (Tue 02:30 UTC) -> 2026-11-03 (Tuesday)
    for (utc_instant, expected_day) in [
        ("2026-11-02 18:40 UTC", "2026-11-02"),
        ("2026-11-02 19:04 UTC", "2026-11-02"),
        ("2026-11-02 19:05 UTC", "2026-11-03"),
        ("2026-11-03 02:30 UTC", "2026-11-03"),
    ] {
        let out = Command::new("bash")
            .args([
                "--noprofile",
                "--norc",
                "-p",
                "-c",
                r#"/usr/bin/date -u -d "$1" +%F"#,
                "_",
                &format!("{utc_instant} + 4 hours 55 minutes"),
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{utc_instant}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            expected_day,
            "{utc_instant}"
        );
    }

    // 2. Monday 2026-11-02 is an NSE holiday in config/base.toml; during the
    //    08:30-16:30 IST up-window when SSM holiday-stop-date is absent, automated
    //    origins (`push`, `automatic_retry`) skip green with holiday_stop & 0 starts,
    //    while manual `workflow_dispatch` (after deleting SSM marker) is unblocked.
    for origin in ["push", "automatic_retry"] {
        let fx_cal = Fixture::new();
        fs::create_dir_all(fx_cal.0.join("config")).unwrap();
        fs::write(
            fx_cal.0.join("config/base.toml"),
            "[[trading.nse_holidays]]\ndate = \"2026-11-02\"\n",
        )
        .unwrap();
        let out_cal = fx_cal
            .command(&ensure_script)
            .env("DEPLOY_ORIGIN", origin)
            .env("BUDGET_MODE", "absent")
            .env("HOLIDAY_MODE", "absent")
            .env("INITIAL_CLOCK", "1 1010")
            .env("IST_DATE", "2026-11-02")
            .env("SESSION_DAY", "2026-11-02")
            .output()
            .unwrap();
        assert!(out_cal.status.success(), "{origin}: {out_cal:?}");
        assert_eq!(
            fx_cal.text("environment"),
            "DEPLOY_SKIP_REASON=holiday_stop\n",
            "{origin}"
        );
        assert_eq!(
            fx_cal.text("calls").matches("ec2 start-instances").count(),
            0,
            "{origin}"
        );
    }

    // Manual operator workflow_dispatch with SSM holiday-stop-date deleted overrides base.toml.
    let fx_manual = Fixture::new();
    fs::create_dir_all(fx_manual.0.join("config")).unwrap();
    fs::write(
        fx_manual.0.join("config/base.toml"),
        "[[trading.nse_holidays]]\ndate = \"2026-11-02\"\n",
    )
    .unwrap();
    let out_manual = fx_manual
        .command(&ensure_script)
        .env("DEPLOY_ORIGIN", "workflow_dispatch")
        .env("BUDGET_MODE", "absent")
        .env("HOLIDAY_MODE", "absent")
        .env("INITIAL_CLOCK", "2 0010")
        .env("IST_DATE", "2026-11-03")
        .env("SESSION_DAY", "2026-11-02")
        .output()
        .unwrap();
    assert!(out_manual.status.success(), "{out_manual:?}");
    assert!(
        !fx_manual.text("environment").contains("holiday_stop"),
        "manual workflow_dispatch after deleting SSM marker must proceed: {}",
        fx_manual.text("environment")
    );
    assert_eq!(
        fx_manual
            .text("calls")
            .matches("ec2 start-instances")
            .count(),
        1
    );

    // 3. Tuesday 2026-11-03 08:00 IST (post-rollover -> SESSION_DAY=2026-11-03):
    //    even with Monday 2026-11-02 in BOTH SSM holiday-stop-date and config/base.toml,
    //    Tuesday morning is unblocked and starts cleanly.
    for (origin, clock) in [("workflow_dispatch", "2 0800"), ("push", "2 0830")] {
        let fx_tue = Fixture::new();
        fs::create_dir_all(fx_tue.0.join("config")).unwrap();
        fs::write(
            fx_tue.0.join("config/base.toml"),
            "[[trading.nse_holidays]]\ndate = \"2026-11-02\"\n",
        )
        .unwrap();
        let out_tue = fx_tue
            .command(&ensure_script)
            .env("DEPLOY_ORIGIN", origin)
            .env("BUDGET_MODE", "absent")
            .env("HOLIDAY_MODE", "current") // Monday 2026-11-02 still in SSM
            .env("INITIAL_CLOCK", clock)
            .env("IST_DATE", "2026-11-03")
            .env("SESSION_DAY", "2026-11-03")
            .output()
            .unwrap();
        assert!(out_tue.status.success(), "{origin} {clock}: {out_tue:?}");
        assert!(
            !fx_tue.text("environment").contains("holiday_stop"),
            "{origin} {clock}: Tuesday morning must not be blocked by Monday's holiday: {}",
            fx_tue.text("environment")
        );
        assert_eq!(
            fx_tue.text("calls").matches("ec2 start-instances").count(),
            1,
            "{origin} {clock}"
        );
    }

    // 4. If Monday 2026-11-02 is ALSO listed under [[trading.muhurat_trading_dates]]
    //    (and SSM holiday-stop-date is absent), automated runs during up-window are NOT skipped as a holiday.
    let fx_muh = Fixture::new();
    fs::create_dir_all(fx_muh.0.join("config")).unwrap();
    fs::write(
        fx_muh.0.join("config/base.toml"),
        "[[trading.nse_holidays]]\ndate = \"2026-11-02\"\n\
         [[trading.muhurat_trading_dates]]\ndate = \"2026-11-02\"\n",
    )
    .unwrap();
    let out_muh = fx_muh
        .command(&ensure_script)
        .env("DEPLOY_ORIGIN", "push")
        .env("BUDGET_MODE", "absent")
        .env("HOLIDAY_MODE", "absent")
        .env("INITIAL_CLOCK", "1 1010")
        .env("IST_DATE", "2026-11-02")
        .env("SESSION_DAY", "2026-11-02")
        .output()
        .unwrap();
    assert!(out_muh.status.success(), "{out_muh:?}");
    assert!(
        !fx_muh.text("environment").contains("holiday_stop"),
        "Muhurat date must not trigger holiday_stop: {}",
        fx_muh.text("environment")
    );

    // 5. scripts/aws-autopilot.sh: 10:50 UTC cutoff (Quote 73) + || true systemd fix + stop-tail scoping.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let sh = fs::read_to_string(root.join("scripts/aws-autopilot.sh")).unwrap();
    assert!(
        sh.contains("systemctl is-active tickvault 2>/dev/null || true")
            && sh.contains("systemctl is-enabled tickvault 2>/dev/null || true"),
        "aws-autopilot.sh must use `|| true` so non-zero systemctl stdout is never doubled"
    );
    assert!(
        !sh.contains("|| echo inactive") && !sh.contains("|| echo disabled"),
        "aws-autopilot.sh must not double non-zero systemctl stdout with `|| echo ...`"
    );

    let between = |from: &str, to: &str| -> String {
        let start = sh.find(from).unwrap_or_else(|| panic!("lost `{from}`"));
        let end = sh[start..]
            .find(to)
            .unwrap_or_else(|| panic!("lost `{to}`"));
        sh[start..start + end + to.len()].to_string()
    };
    let up_win = between("is_box_up_window() {", "\n}\n");
    let stop_tail = sh
        .lines()
        .find(|l| l.starts_with("is_stop_tail() {"))
        .expect("lost is_stop_tail");
    let app_check = between(
        "    # 4. App systemd unit active?",
        "\n    # 5. QuestDB container up?",
    );
    let app_check = app_check
        .strip_suffix("\n    # 5. QuestDB container up?")
        .unwrap();

    // 5a. At 10:55 UTC (16:25 IST) Fri, is_box_up_window is FALSE and is_stop_tail is TRUE;
    //     at 19:00 UTC (00:30 IST) Fri, both are FALSE under Quote 73.
    let fx_ap = Fixture::new();
    fx_ap.script(
        "date",
        "case \"$*\" in *+%H) echo \"$UTC_H\";; *+%M) echo \"$UTC_M\";; *+%u) echo \"$UTC_DOW\";; esac\n",
    );
    let out_ap = fx_ap
        .command(&format!(
            "set -uo pipefail\n{up_win}\n{stop_tail}\n\
             if is_box_up_window; then echo UP; else echo DOWN; fi\n\
             if is_stop_tail; then echo TAIL; else echo NOTAIL; fi\n"
        ))
        .env("UTC_H", "10")
        .env("UTC_M", "55")
        .env("UTC_DOW", "5")
        .output()
        .unwrap();
    assert!(out_ap.status.success(), "{out_ap:?}");
    assert_eq!(String::from_utf8_lossy(&out_ap.stdout).trim(), "DOWN\nTAIL");
    let out_ap_old = fx_ap
        .command(&format!(
            "set -uo pipefail\n{up_win}\n{stop_tail}\n\
             if is_box_up_window; then echo UP; else echo DOWN; fi\n\
             if is_stop_tail; then echo TAIL; else echo NOTAIL; fi\n"
        ))
        .env("UTC_H", "19")
        .env("UTC_M", "00")
        .env("UTC_DOW", "5")
        .output()
        .unwrap();
    assert!(out_ap_old.status.success(), "{out_ap_old:?}");
    assert_eq!(
        String::from_utf8_lossy(&out_ap_old.stdout).trim(),
        "DOWN\nNOTAIL"
    );

    // 5b. Execute section 4 with real non-zero systemctl exit codes (3 for inactive/deactivating,
    //     1 for disabled) to prove zero stdout doubling and accurate stop-tail scoping.
    let section4_harness = format!(
        "set -uo pipefail\n\
         note_ok() {{ echo \"OK $1\"; }}\n\
         note_heal() {{ echo \"HEAL $1\"; }}\n\
         note_issue() {{ echo \"ISSUE $1\"; }}\n\
         ssm_run() {{\n\
           if [ \"${{SSM_FAIL:-0}}\" = 1 ]; then return 1; fi\n\
           bash -c \"$1\"\n\
         }}\n\
         {up_win}\n{stop_tail}\n{app_check}\n"
    );
    let systemctl_mock = r#"
case "$1" in
  is-active)
    if [ -f "$FIXTURE/restarted" ]; then echo active; exit 0; fi
    [ -n "${UNIT_ACTIVE:-}" ] && echo "$UNIT_ACTIVE"
    [ "${UNIT_ACTIVE:-}" = active ] && exit 0 || exit 3;;
  is-enabled)
    [ -n "${UNIT_ENABLED:-}" ] && echo "$UNIT_ENABLED"
    [ "${UNIT_ENABLED:-}" = enabled ] && exit 0 || exit 1;;
  reset-failed) :;;
  start) touch "$FIXTURE/restarted";;
  *) exit 99;;
esac
"#;
    for (label, utc_dow, utc_h, utc_m, active, enabled, ssm_fail, expect_substr, expect_restart) in [
        (
            "stop-tail inactive (exit 3) -> OK scheduled shutdown, not inactiveinactive",
            "5",
            "10",
            "55",
            "inactive",
            "enabled",
            "0",
            "OK app (tickvault) stopped/stopping (state=inactive outside up-window",
            false,
        ),
        (
            "Sunday Muhurat inactive (exit 3) -> NOT masked, auto-heals",
            "7",
            "13",
            "00",
            "inactive",
            "enabled",
            "0",
            "HEAL restarted app (tickvault) — unit was inactive (now active",
            true,
        ),
        (
            "Overnight drain-hold 21:00 UTC inactive (exit 3) -> NOT masked, auto-heals",
            "1",
            "21",
            "00",
            "inactive",
            "enabled",
            "0",
            "HEAL restarted app (tickvault) — unit was inactive (now active",
            true,
        ),
        (
            "Overnight 21:00 UTC deactivating (exit 3) -> OK scheduled shutdown",
            "1",
            "21",
            "00",
            "deactivating",
            "enabled",
            "0",
            "OK app (tickvault) stopped/stopping (state=deactivating outside up-window",
            false,
        ),
        (
            "Up-window disabled kill-switch (exit 3 + exit 1) -> OK kill-switch, not disableddisabled",
            "1",
            "05",
            "00",
            "inactive",
            "disabled",
            "0",
            "OK app (tickvault) intentionally stopped (kill-switch — unit disabled)",
            false,
        ),
        (
            "Empty systemctl output defaults to inactive/disabled cleanly",
            "1",
            "05",
            "00",
            "",
            "",
            "0",
            "OK app (tickvault) intentionally stopped (kill-switch — unit disabled)",
            false,
        ),
        (
            "SSM command failure fails closed as indeterminate ISSUE",
            "1",
            "05",
            "00",
            "inactive",
            "enabled",
            "1",
            "ISSUE app (tickvault) state indeterminate via SSM",
            false,
        ),
    ] {
        let fx = Fixture::new();
        fx.script(
            "date",
            "case \"$*\" in *+%H) echo \"$UTC_H\";; *+%M) echo \"$UTC_M\";; *+%u) echo \"$UTC_DOW\";; esac\n",
        );
        fx.script("systemctl", systemctl_mock);
        let out = fx
            .command(&section4_harness)
            .env("UTC_DOW", utc_dow)
            .env("UTC_H", utc_h)
            .env("UTC_M", utc_m)
            .env("UNIT_ACTIVE", active)
            .env("UNIT_ENABLED", enabled)
            .env("SSM_FAIL", ssm_fail)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{label}: {out:?}");
        assert!(
            stdout.contains(expect_substr),
            "{label}: expected `{expect_substr}` in:\n{stdout}"
        );
        assert!(
            !stdout.contains("inactiveinactive") && !stdout.contains("disableddisabled"),
            "{label}: doubled systemd stdout in:\n{stdout}"
        );
        assert_eq!(
            fx.0.join("restarted").exists(),
            expect_restart,
            "{label}: restart mismatch:\n{stdout}"
        );
    }
}
