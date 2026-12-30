//! The deploy's put-back, against a real systemd (2026-12-24).
//!
//! Every other test of it fakes systemd, so the start limit, `reset-failed`,
//! `Type=notify`, `OnFailure=` and the order of a restart had never run
//! together. This one installs the live unit's restart rules on a throwaway
//! machine and lets a bad build crash-loop into the start limit, twice:
//!
//! 1. inside the hour after a deploy: the crash-loop helper waits, and
//!    `restore --restore-deploy` puts the good build back;
//! 2. later: nobody runs anything, and the helper puts it back by itself.
//!
//! It uses the real paths and unit names, so it refuses to run anywhere but
//! on a fresh GitHub runner, as root. The weekly chaos workflow runs it.
//! Honest limits: the good build is a stand-in that only answers systemd, the
//! runner is amd64 with Ubuntu's systemd, and the server is arm64 with Amazon
//! Linux's.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const APP: &str = "/opt/tickvault/bin/tickvault";
const HOST: &str = "/opt/tickvault/bin/tickvault-host";
const LOGS: &str = "/opt/tickvault/data/logs/machine";
const UNIT: &str = "/etc/systemd/system/tickvault.service";
const HELPER: &str = "/etc/systemd/system/tickvault-restore.service";
const BACKUPS: &str = "/var/lib/tickvault-deploy-backups";
/// The good build's name; the app carries its own the same way.
const GOOD: &str = "c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00";
const STAND_IN: &str = "TV_STAND_IN_FOR_THE_APP";

fn repo_file(path: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::read_to_string(root.join(path)).expect(path)
}

/// The live unit, cut down to what decides restarts. The user, the cores and
/// the sandbox belong to the server and are left out.
fn restart_rules(live: &str) -> String {
    const KEPT: &[&str] = &[
        "StartLimitIntervalSec",
        "StartLimitBurst",
        "OnFailure",
        "Type",
        "ExecStart",
        "Restart",
        "RestartSec",
        "TimeoutStartSec",
        "TimeoutStopSec",
        "WatchdogSec",
    ];
    let mut unit = String::new();
    for line in live.lines() {
        let key = line.split('=').next().unwrap_or_default();
        if line == "[Unit]" || KEPT.contains(&key) {
            unit.push_str(line);
            unit.push('\n');
        } else if line == "[Service]" {
            unit.push_str(&format!("[Service]\nEnvironment={STAND_IN}=1\n"));
        }
    }
    for key in KEPT {
        assert_eq!(
            unit.matches(&format!("\n{key}=")).count(),
            1,
            "the live unit must set {key} exactly once"
        );
    }
    unit
}

/// Runs in every pull request: the live unit still has every setting the
/// weekly run needs.
#[test]
fn the_live_unit_has_the_restart_rules_the_weekly_run_uses() {
    let unit = restart_rules(&repo_file("deploy/systemd/tickvault.service"));
    for line in [
        "Type=notify",
        "Restart=always",
        "OnFailure=tickvault-restore.service",
        "ExecStart=/opt/tickvault/bin/tickvault",
    ] {
        assert!(unit.lines().any(|found| found == line), "{line}\n{unit}");
    }
    assert!(!unit.contains("User="));
}

/// The good build. The weekly run installs a copy of this test program as the
/// app, and systemd starts it with no arguments, so this test is the app: it
/// says ready and keeps the watchdog fed until it is stopped. Anywhere else it
/// has nothing to do.
#[test]
fn stand_in_for_the_app_when_systemd_starts_this_program() {
    if std::env::var_os(STAND_IN).is_none() {
        return;
    }
    let socket = std::env::var("NOTIFY_SOCKET").expect("started by systemd");
    let notify = UnixDatagram::unbound().expect("a socket");
    let say = |text: &[u8]| {
        use std::os::linux::net::SocketAddrExt;
        match socket.strip_prefix('@') {
            Some(name) => {
                let address = std::os::unix::net::SocketAddr::from_abstract_name(name)
                    .expect("an abstract name");
                notify.send_to_addr(text, &address)
            }
            None => notify.send_to(text, &socket),
        }
        .expect("systemd listens");
    };
    say(b"READY=1");
    loop {
        std::thread::sleep(Duration::from_secs(10));
        say(b"WATCHDOG=1");
    }
}

/// Evaluates all four throwaway-machine preconditions from observed values and
/// returns every failing check together with what was actually seen.
fn check_throwaway_preconditions(
    github_actions: Option<&str>,
    uid: Result<u32, &str>,
    systemd_is_dir: bool,
    existing_paths: &[&str],
) -> Result<(), String> {
    let mut reasons = Vec::new();
    match github_actions {
        Some("true") => {}
        Some(value) => reasons.push(format!("GITHUB_ACTIONS={value:?} (expected \"true\")")),
        None => reasons.push("GITHUB_ACTIONS=<unset> (expected \"true\")".to_owned()),
    }
    match uid {
        Ok(0) => {}
        Ok(actual) => reasons.push(format!("uid={actual} (expected 0)")),
        Err(err) => reasons.push(format!("/proc/self metadata error: {err} (expected uid=0)")),
    }
    if !systemd_is_dir {
        reasons.push("/run/systemd/system is not a directory".to_owned());
    }
    for path in existing_paths {
        reasons.push(format!("path already exists: {path}"));
    }
    if reasons.is_empty() {
        Ok(())
    } else {
        Err(reasons.join("; "))
    }
}

/// A fresh GitHub runner with nothing of ours on it, as root.
fn throwaway_machine() -> Result<(), String> {
    let github_actions = std::env::var("GITHUB_ACTIONS").ok();
    let uid_err;
    let uid = match fs::metadata("/proc/self") {
        Ok(me) => Ok(me.uid()),
        Err(err) => {
            uid_err = err.to_string();
            Err(uid_err.as_str())
        }
    };
    let systemd_is_dir = Path::new("/run/systemd/system").is_dir();
    let existing_paths: Vec<&str> = [APP, UNIT, HELPER, BACKUPS]
        .into_iter()
        .filter(|path| Path::new(path).exists())
        .collect();
    check_throwaway_preconditions(
        github_actions.as_deref(),
        uid,
        systemd_is_dir,
        &existing_paths,
    )
}

#[test]
fn throwaway_machine_reports_every_failing_precondition() {
    assert_eq!(
        check_throwaway_preconditions(Some("true"), Ok(0), true, &[]),
        Ok(())
    );
    let err = check_throwaway_preconditions(Some("false"), Ok(1000), false, &[APP, BACKUPS])
        .expect_err("must fail when preconditions fail");
    assert!(err.contains("GITHUB_ACTIONS=\"false\""), "{err}");
    assert!(err.contains("uid=1000"), "{err}");
    assert!(
        err.contains("/run/systemd/system is not a directory"),
        "{err}"
    );
    assert!(
        err.contains(&format!("path already exists: {APP}")),
        "{err}"
    );
    assert!(
        err.contains(&format!("path already exists: {BACKUPS}")),
        "{err}"
    );
    assert_eq!(err.matches("; ").count(), 4, "all 5 failures joined: {err}");

    let unset = check_throwaway_preconditions(None, Err("permission denied"), true, &[])
        .expect_err("unset env and metadata error must fail");
    assert!(unset.contains("GITHUB_ACTIONS=<unset>"), "{unset}");
    assert!(
        unset.contains("/proc/self metadata error: permission denied"),
        "{unset}"
    );
}

/// Put in place the way the deploy does it, by rename.
fn install(path: &str, body: &[u8], mode: u32) {
    let next = format!("{path}.new");
    fs::write(&next, body).expect("write");
    fs::set_permissions(&next, fs::Permissions::from_mode(mode)).expect("mode");
    // Older than the session that proves the build.
    fs::File::options()
        .write(true)
        .open(&next)
        .and_then(|file| file.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000)))
        .expect("time");
    fs::rename(&next, path).expect("rename");
}

fn systemctl(args: &[&str]) -> bool {
    Command::new("systemctl")
        .args(args)
        .status()
        .expect("systemctl")
        .success()
}

fn property(unit: &str, name: &str) -> String {
    let output = Command::new("systemctl")
        .args(["show", unit, "--value", "-p", name])
        .output()
        .expect("systemctl show");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn wait_for(unit: &str, name: &str, wanted: &str, secs: u64) {
    let began = Instant::now();
    loop {
        let found = property(unit, name);
        if found == wanted {
            return;
        }
        if began.elapsed() > Duration::from_secs(secs) {
            // `status` prints the last journal lines of each unit.
            let journal = Command::new("systemctl")
                .args(["status", "-n", "80", "--no-pager", "-l", "-a", "tickvault*"])
                .output()
                .expect("systemctl status");
            panic!(
                "{unit}: {name} is `{found}`, not `{wanted}`, after {secs} s\n{}",
                String::from_utf8_lossy(&journal.stdout)
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The installed app is the good build, and that very file is running.
fn good_build_runs(good: &[u8]) {
    wait_for("tickvault", "ActiveState", "active", 180);
    assert!(fs::read(APP).expect("the app") == good, "wrong file");
    let running = fs::metadata(format!("/proc/{}/exe", property("tickvault", "MainPID")));
    let installed = fs::metadata(APP).expect("the app");
    assert_eq!(running.expect("a running app").ino(), installed.ino());
}

/// Swap in a build that dies at once; systemd gives up on it a few seconds on.
fn swap_in_a_build_that_crash_loops() {
    install(APP, &fs::read("/usr/bin/false").expect("false"), 0o755);
    // The two lines the deploy sends.
    assert!(systemctl(&["reset-failed", "tickvault"]));
    assert!(systemctl(&["restart", "tickvault", "--no-block"]));
}

/// The restore asks the database for an answer. The chaos stack already has
/// one on this port; without it, answer here.
fn a_database_that_answers() {
    let Ok(server) = TcpListener::bind("127.0.0.1:9000") else {
        return;
    };
    std::thread::spawn(move || {
        for mut stream in server.incoming().flatten() {
            let mut request = [0_u8; 512];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        }
    });
}

/// The app's own log says the good build ran a whole session, which is what
/// makes it the last good one.
fn log_a_whole_session() {
    let line = |at: &str, fields: &str| {
        format!(
            "{{\"timestamp\":\"2026-12-23T{at}.000001+05:30\",\"level\":\"INFO\",\
             \"fields\":{fields},\"target\":\"x\",\"threadId\":\"ThreadId(1)\"}}\n"
        )
    };
    let start = format!("{{\"message\":\"tickvault starting\",\"git_sha\":\"{GOOD}\"}}");
    let work = "{\"message\":\"working\"}";
    // The files are named by the UTC hour.
    for (hour, text) in [
        ("03", line("08:32:00", &start)),
        ("06", line("12:00:00", work)),
        ("10", line("15:46:00", work)),
    ] {
        fs::write(format!("{LOGS}/app.2026-12-23-{hour}"), text).expect("log");
    }
}

struct StopAtTheEnd;
impl Drop for StopAtTheEnd {
    fn drop(&mut self) {
        let _ = Command::new("systemctl")
            .args(["stop", "tickvault-restore", "tickvault"])
            .status();
    }
}

#[test]
#[ignore = "needs a throwaway machine with a real systemd, as root; chaos-nightly.yml runs it"]
fn crash_loop_is_ended_by_the_deploy_and_later_by_the_helper_on_a_real_systemd() {
    if let Err(why) = throwaway_machine() {
        panic!(
            "refused: this writes to /opt, /etc and /var/lib and starts services; it runs only on \
             a fresh GitHub runner, as root ({why})"
        );
    }
    for directory in ["/opt/tickvault/bin", "/opt/tickvault/config", LOGS] {
        fs::create_dir_all(directory).expect(directory);
    }
    let own = std::env::current_exe().expect("this program");
    let mut good = fs::read(own).expect("this program");
    good.extend_from_slice(GOOD.as_bytes());
    let live = repo_file("deploy/systemd/tickvault.service");
    install(APP, &good, 0o755);
    install(HOST, &fs::read("/usr/bin/true").expect("true"), 0o755);
    install(UNIT, restart_rules(&live).as_bytes(), 0o644);
    let helper = repo_file("deploy/systemd/tickvault-restore.service");
    install(HELPER, helper.as_bytes(), 0o644);
    a_database_that_answers();
    log_a_whole_session();
    let _stop = StopAtTheEnd;
    assert!(systemctl(&["daemon-reload"]));
    assert!(systemctl(&["start", "tickvault"]), "Type=notify: ready");
    good_build_runs(&good);

    // A deploy begins: the good build is saved and becomes the last good one.
    let saved = Command::new(env!("CARGO_BIN_EXE_smoke_test"))
        .arg("--preserve-deploy")
        .status()
        .expect("smoke_test");
    assert!(saved.success());
    let pointer = |name: &str| fs::read_to_string(format!("{BACKUPS}/{name}")).expect(name);
    assert_eq!(pointer("LAST_GOOD"), pointer("PREVIOUS"));

    // Its build crash-loops. systemd refuses a plain start, and the helper it
    // started waits, because the deploy is still young.
    swap_in_a_build_that_crash_loops();
    wait_for("tickvault", "ActiveState", "failed", 120);
    // Not `start-limit-hit`: the helper must not rely on that word.
    assert_eq!(property("tickvault", "Result"), "exit-code");
    assert!(!systemctl(&["start", "tickvault"]), "locked out");
    wait_for("tickvault-restore", "ActiveState", "activating", 30);
    let restored = Command::new(format!("{BACKUPS}/restore"))
        .arg("--restore-deploy")
        .status()
        .expect("the restore tool");
    assert_eq!(restored.code(), Some(87), "the good build is running");
    good_build_runs(&good);
    // The helper sees that there is nothing left to do.
    wait_for("tickvault-restore", "ActiveState", "inactive", 60);
    assert_eq!(property("tickvault-restore", "Result"), "success");

    // Two hours later the bad build is there again and nobody is looking.
    fs::File::options()
        .write(true)
        .open(format!("{BACKUPS}/PREVIOUS"))
        .and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(7_200)))
        .expect("time");
    swap_in_a_build_that_crash_loops();
    let began = Instant::now();
    while fs::read(APP).expect("the app") != good {
        assert!(
            began.elapsed() < Duration::from_secs(180),
            "the helper did not put the good build back"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    wait_for("tickvault-restore", "ActiveState", "inactive", 120);
    good_build_runs(&good);
    assert_eq!(property("tickvault-restore", "Result"), "success");
}
