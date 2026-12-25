//! Runs the emergency recovery's SSH step with owned, nonprivileged stubs: how
//! it starts the program on the box and which answers it tries again.
//!
//! The recovery itself left this file on 2026-12-24 with the shell script it
//! tested. It is Rust now (`crates/app/src/host_tuning/fs_recover.rs`) and its
//! tests there keep every case this file had: the refusals, the enablement
//! restored on every path, and exit codes 3 and 4.
#![cfg(test)]
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// What the box is asked to run, and nothing else.
const RECOVER: &str = "sudo /opt/tickvault/bin/tickvault-host host-tuning fs-recover";

fn repo_file(path: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::read_to_string(root.join(path)).unwrap()
}

fn ssh_step_script() -> String {
    let workflow = repo_file(".github/workflows/emergency-fs-recover.yml");
    let (_, tail) = workflow
        .split_once(
            "      - name: Push a 60-second key via EC2 Instance Connect and run the recovery",
        )
        .unwrap();
    let step = tail.split("\n      - name:").next().unwrap();
    let (_, body) = step.split_once("\n        run: |\n").unwrap();
    let script = body
        .lines()
        .map(|line| line.strip_prefix("          ").unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!script.contains("${{"));
    script
}

struct Fixture(PathBuf);

struct Outcome {
    code: Option<i32>,
    /// The command each SSH attempt asked the box to run.
    remote: Vec<String>,
    output: String,
}

impl Fixture {
    /// `answers`: the exit code of each SSH attempt in turn; the last repeats.
    fn new(answers: &str, key_push_fails_first: bool) -> Self {
        let path = std::env::temp_dir().join(format!(
            "tv-recovery-state-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::create_dir(path.join("bin")).unwrap();
        let fixture = Self(path);
        fs::write(fixture.0.join("answers"), format!("{answers}\n")).unwrap();
        let key_push = if key_push_fails_first {
            "refuse"
        } else {
            "accept"
        };
        fs::write(fixture.0.join("key-push"), key_push).unwrap();
        fixture.script(
            "aws",
            r#"
[ "$1 $2" = 'ec2-instance-connect send-ssh-public-key' ] || { : > "$FIXTURE/forbidden-command"; exit 99; }
if [ "$(cat "$FIXTURE/key-push")" = refuse ]; then printf accept > "$FIXTURE/key-push"; echo ThrottlingException; exit 254; fi
printf '{"Success": true}\n'
"#,
        );
        fixture.script("ssh-keygen", ": > eic_key; : > eic_key.pub\n");
        // Records the last argument (the remote command) and refuses anything
        // sent on standard input: no script may reach the box that way again.
        fixture.script(
            "ssh",
            r#"
printf '%s\n' "${!#}" >> "$FIXTURE/remote"
[ -z "$(cat)" ] || { : > "$FIXTURE/forbidden-command"; exit 99; }
read -r now rest < "$FIXTURE/answers"
[ -z "$rest" ] || printf '%s\n' "$rest" > "$FIXTURE/answers"
exit "$now"
"#,
        );
        fixture.script("sleep", "exit 0\n");
        for name in ["sudo", "systemctl", "docker"] {
            fixture.script(name, ": > \"$FIXTURE/forbidden-command\"; exit 99\n");
        }
        fixture
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.0.join("bin").join(name);
        fs::write(&path, format!("#!/bin/bash -p\nset -euo pipefail\n{body}")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn run(&self, force_disk: &str) -> Outcome {
        let stdout = self.0.join("stdout");
        let stderr = self.0.join("stderr");
        // A cleared environment: no provider key and no startup file reaches
        // the child.
        let mut child = Command::new("bash")
            // GitHub runs a `run:` step with `bash -e`.
            .args(["--noprofile", "--norc", "-p", "-e", "-c"])
            .arg(ssh_step_script())
            .current_dir(&self.0)
            .env_clear()
            .env("FIXTURE", &self.0)
            .env("IID", "i-owned-fixture")
            .env("IP", "127.0.0.1")
            .env("AZ", "owned-zone")
            .env("FORCE_DISK", force_disk)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("bin").display()),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::from(fs::File::create(&stdout).unwrap()))
            .stderr(Stdio::from(fs::File::create(&stderr).unwrap()))
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the SSH step ran past twenty seconds");
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(
            !self.0.join("forbidden-command").exists(),
            "the step ran a command it must not, or sent the box a script"
        );
        let read = |path: PathBuf| fs::read_to_string(path).unwrap_or_default();
        Outcome {
            code: status.code(),
            remote: read(self.0.join("remote"))
                .lines()
                .map(str::to_string)
                .collect(),
            output: read(stdout) + &read(stderr),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 3 is a refusal and 4 an unconfirmed restore: a second run could take the
/// disabled state for the original one. 2 is a program too old to know the
/// recovery. None is ever tried again.
#[test]
fn emergency_recovery_outer_retry_cannot_rebase_a_failed_restore_onto_disabled() {
    for answer in ["2", "3", "4"] {
        let out = Fixture::new(&format!("{answer} 0"), false).run("no");
        assert_eq!(out.code, Some(1), "{answer}: {}", out.output);
        assert_eq!(out.remote, [RECOVER], "{answer}");
        assert!(out.output.contains("No further SSH attempts will run"));
        assert!(out.output.contains(&format!("stopped with code {answer}")));
    }
}

#[test]
fn emergency_recovery_outer_success_is_one_attempt_running_only_the_program() {
    for (force_disk, command) in [
        ("no", RECOVER.to_string()),
        ("", RECOVER.to_string()),
        ("yes please", RECOVER.to_string()),
        ("yes", format!("{RECOVER} force")),
    ] {
        let out = Fixture::new("0", false).run(force_disk);
        assert_eq!(out.code, Some(0), "{force_disk:?}: {}", out.output);
        assert_eq!(out.remote, [command], "{force_disk:?}");
    }
}

/// 255 is SSH's own failure (sshd not up yet) and 1 a failed step on the box:
/// both are tried again, and so is one failed key push.
#[test]
fn test_regression_emergency_recovery_retries_a_refused_connection_and_a_failed_key_push() {
    for (answers, key_push_fails_first, attempts, retry_line) in [
        ("255 0", false, 2, "retrying in 15s"),
        ("1 255 0", false, 3, "retrying in 15s"),
        ("0", true, 1, "send-ssh-public-key failed"),
    ] {
        let out = Fixture::new(answers, key_push_fails_first).run("no");
        assert_eq!(out.code, Some(0), "{answers}: {}", out.output);
        assert_eq!(out.remote.len(), attempts, "{answers}");
        assert!(out.output.contains(retry_line), "{answers}: {}", out.output);
    }
}

#[test]
fn emergency_recovery_that_never_completes_fails_the_step() {
    let out = Fixture::new("255", false).run("no");
    assert_eq!(out.code, Some(1));
    assert_eq!(out.remote.len(), 30);
    assert!(out.output.contains("the recovery never ran to completion"));
}

/// The exit codes and the words this step relies on are the program's.
#[test]
fn emergency_recovery_codes_match_the_program_on_the_box() {
    let program = repo_file("crates/app/src/host_tuning/fs_recover.rs");
    for line in [
        "FS_RECOVER_ACTION: &str = \"fs-recover\";",
        "const FORCE_WORD: &str = \"force\";",
        "const EXIT_DONE: i32 = 0;",
        "const EXIT_STEP_FAILED: i32 = 1;",
        "const EXIT_USAGE: i32 = 2;",
        "const EXIT_REFUSED: i32 = 3;",
        "const EXIT_NOT_RESTORED: i32 = 4;",
    ] {
        assert!(program.contains(line), "changed on the box side: {line}");
    }
}
