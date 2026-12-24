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
    clock=${INITIAL_CLOCK:-"1 1745"}
    if grep -q '^ssm get-parameter$' "$FIXTURE/calls"; then clock=${AFTER_FENCES_CLOCK:-"$clock"}; fi
    echo "$clock";;
  '+%u') echo 1;;
  '+%H%M') echo 1745;;
  '-u +%Y-%m') echo 2026-11;;
  '+%F') echo 2026-11-02;;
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
        (retry, "stopped", "4 1815", "4 1815", false, true),
        (retry, "running", "4 1815", "4 1815", false, false),
        (retry, "stopped", "4 0829", "4 0829", false, true),
        (retry, "stopped", "4 0830", "4 0830", true, false),
        (retry, "stopped", "4 1546", "4 1546", true, false),
        (retry, "stopped", "4 1629", "4 1630", false, true),
        (retry, "stopped", "4 1630", "4 1630", false, true),
        (retry, "stopped", "6 1546", "6 1546", false, true),
        (manual, "stopped", "4 1815", "4 1815", true, false),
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
    assert_eq!(commands[0], format!("set -euo pipefail; DEPLOY_SHA={SHA}"));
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
/// the last real deploy; `DEPLOY_BUSY` marks a deploy in flight.
const GH: &str = r#"
minute=$(cat "$FIXTURE/minute")
case "$*" in
  'workflow run terraform-apply.yml --ref main') echo terraform >> "$FIXTURE/dispatched";;
  *'/workflows/deploy-aws.yml/runs?branch=main&status=success'*) echo "11 $DEPLOYED";;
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

/// The server stops at 16:30 IST whatever a deploy is doing. Until 2026-12-24
/// an automatic install could start a minute before that and be cut in half.
#[test]
fn test_regression_an_automatic_install_is_refused_close_to_the_daily_stop() {
    let script = step_run(&workflow(), SWAP_STEP);
    for (origin, start, installs) in [
        ("automatic_retry", ist(16, 19), true),
        ("automatic_retry", ist(16, 20), false),
        ("automatic_retry", ist(16, 44), false),
        ("automatic_retry", ist(16, 45), true),
        ("push", ist(16, 20), false),
        ("push", ist(16, 19), true),
        // A person decides for themselves.
        ("workflow_dispatch", ist(16, 20), true),
    ] {
        let fixture = clock_fixture(start);
        let output = fixture
            .command(&script)
            .env("CONFIRM_MARKET_HOURS", "no")
            .env("DEPLOY_ORIGIN", origin)
            .env("IST_DAY", "2026-12-24")
            .env("IST_DOW", "4")
            .output()
            .unwrap();
        let row = (origin, start);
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
    let restore_polls = number_between(
        deploy.split_once("RB_CMD=").expect("restore dispatch").1,
        "for _ in $(seq 1 ",
        ");",
    );
    let log_secs = 12 * 28;
    assert!(deploy.contains("for i in $(seq 1 12); do\n            sleep 25\n"));
    let waits = (start_polls + box_polls + restore_polls) * POLL_SECS
        + ready_secs / ready_poll * (ready_poll + PROBE_SECS)
        + log_secs;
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
