//! `tickvault-host host-tuning fs-recover [force]`: bring back a box whose root
//! disk is 100% full. `emergency-fs-recover.yml` starts it over SSH, because
//! the SSM agent cannot run on such a box. It was a 57-line `recover.sh` the
//! workflow piped into a root shell until 2026-12-24.
//!
//! In order: refuse unless the disk is full (or `force`), remember whether the
//! app is enabled, stop and disable it, release the emergency ballast, trim the
//! system journal and the package cache, grow the partition and filesystem to
//! the volume's size, bring containerd, docker and QuestDB back, restart the
//! SSM agent, and put the app's enablement back as it was.
//!
//! It deletes no captured data: the frame log, the spill and the dead-letter
//! files are only measured. It never starts or unmasks the app. The only file
//! it removes is the ballast. It writes nothing to the disk (its lock file is in
//! `/run`, which is memory), so it needs no free space to start.
//!
//! Exit codes, which the workflow reads: 0 done; 1 a step failed (the workflow
//! may run it again); 3 refused, nothing was touched; 4 the app's enablement
//! was not confirmed as restored. 3 and 4 are never retried: a second run
//! would take the disabled state for the original one. For the same reason only
//! one recovery runs at a time: a run whose SSH connection dropped goes on to
//! its end, and the workflow's next attempt gets code 1 until it has.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// The CLI word after `host-tuning`.
pub(super) const FS_RECOVER_ACTION: &str = "fs-recover";
/// The optional word that skips the disk-is-full check.
const FORCE_WORD: &str = "force";

const EXIT_DONE: i32 = 0;
const EXIT_STEP_FAILED: i32 = 1;
/// Same code as every other `host-tuning` usage error.
const EXIT_USAGE: i32 = 2;
const EXIT_REFUSED: i32 = 3;
const EXIT_NOT_RESTORED: i32 = 4;

/// Held for the length of one recovery. In memory, never on the full disk.
const LOCK_PATH: &str = "/run/tickvault-fs-recover.lock";
/// The unit whose enablement is saved and restored.
const APP_UNIT: &str = "tickvault";
/// Below this the disk is not the problem, and stopping the app would only
/// cost the session.
const FULL_USED_PCT: u64 = 95;
/// Sizes shown so the operator sees what fills the disk. Measured, never deleted.
const MEASURED_DIRS: [&str; 4] = [
    "/opt/tickvault/data/spill",
    "/opt/tickvault/data/dlq",
    "/opt/tickvault/data/ws_wal",
    "/opt/tickvault/data/spill-hold",
];
/// How long a restarted service gets before it is asked anything.
const SERVICE_SETTLE: Duration = Duration::from_secs(5); // APPROVED: this IS the named constant the rule asks for
const QUESTDB_ATTEMPTS: u32 = 90;
/// A line this often while waiting, so an idle network path does not drop the
/// SSH connection the workflow reads.
const QUESTDB_REPORT_EVERY: u32 = 10;
const QUESTDB_RETRY: Duration = Duration::from_secs(2); // APPROVED: this IS the named constant the rule asks for
const QUESTDB_CALL_TIMEOUT: Duration = Duration::from_secs(5); // APPROVED: this IS the named constant the rule asks for
const QUESTDB_HTTP_PORT: u16 = 9000;
const QUESTDB_REQUEST: &[u8] =
    b"GET /exec?query=SELECT%201 HTTP/1.1\r\nHost: questdb\r\nConnection: close\r\n\r\n";

/// What one command gave back. `code` is `None` when it could not be started
/// or was killed by a signal.
#[derive(Debug, Clone, Default)]
struct Ran {
    code: Option<i32>,
    out: String,
    err: String,
}

impl Ran {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// The first line of the output, trimmed.
    fn first_line(&self) -> &str {
        self.out.lines().next().unwrap_or_default().trim()
    }
}

/// Everything the recovery does to the host, so a test can stand in for it.
trait Host {
    fn run(&mut self, program: &str, args: &[&str]) -> Ran;
    fn release_ballast(&mut self);
    fn questdb_answers(&mut self) -> bool;
    fn pause(&mut self, how_long: Duration);
    fn say(&mut self, line: &str);
}

/// The app unit's enablement, for the three states that can be put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Enablement {
    Enabled,
    EnabledRuntime,
    Disabled,
}

impl Enablement {
    /// The word and the exit code of `systemctl is-enabled` must agree;
    /// anything else (masked, static, not found, a mismatch) is `None`.
    fn from_is_enabled(ran: &Ran) -> Option<Self> {
        match (ran.out.trim_end_matches('\n'), ran.code) {
            ("enabled", Some(0)) => Some(Self::Enabled),
            ("enabled-runtime", Some(0)) => Some(Self::EnabledRuntime),
            ("disabled", Some(1)) => Some(Self::Disabled),
            _ => None,
        }
    }

    /// `systemctl <verb> [--runtime] tickvault`.
    fn unit_args(self, verb: &'static str) -> Vec<&'static str> {
        match self {
            Self::EnabledRuntime => vec![verb, "--runtime", APP_UNIT],
            Self::Enabled | Self::Disabled => vec![verb, APP_UNIT],
        }
    }
}

fn read_enablement(host: &mut impl Host) -> Option<Enablement> {
    Enablement::from_is_enabled(&host.run("systemctl", &["is-enabled", APP_UNIT]))
}

/// The number in the last line of `df --output=pcent /`.
fn used_percent(df: &str) -> Option<u64> {
    let last = df.lines().rfind(|l| !l.trim().is_empty())?;
    last.trim().strip_suffix('%')?.parse().ok()
}

/// The partition number of a kernel device name: its TRAILING digits only, so
/// `nvme0n1p1` is `1`. The first live run took `0n1p1`; growpart refused it and
/// the run still reported success.
fn partition_number(kernel_name: &str) -> Option<&str> {
    let start = kernel_name
        .rfind(|c: char| !c.is_ascii_digit())
        .map_or(0, |i| i + 1);
    let digits = kernel_name.get(start..)?;
    (!digits.is_empty()).then_some(digits)
}

/// Whether an HTTP response starts with a 2xx status line.
fn is_http_success(head: &[u8]) -> bool {
    head.starts_with(b"HTTP/1.") && head.get(8..10) == Some(b" 2")
}

/// One `SELECT 1` against QuestDB's HTTP port. Any failure is "not yet".
fn questdb_answers_at(addr: SocketAddr) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, QUESTDB_CALL_TIMEOUT) else {
        return false;
    };
    let ready = stream.set_read_timeout(Some(QUESTDB_CALL_TIMEOUT)).is_ok()
        && stream.set_write_timeout(Some(QUESTDB_CALL_TIMEOUT)).is_ok()
        && stream.write_all(QUESTDB_REQUEST).is_ok();
    let mut head = [0u8; 12];
    ready && stream.read_exact(&mut head).is_ok() && is_http_success(&head)
}

fn show_disk(host: &mut impl Host, label: &str) {
    host.say(label);
    let df = host.run("df", &["-B1G", "/"]);
    let line = df.out.lines().last().unwrap_or_default().to_string();
    host.say(&line);
}

/// Prints what a command said, one line at a time.
fn show(host: &mut impl Host, ran: &Ran) {
    for line in ran.out.lines().chain(ran.err.lines()) {
        host.say(line);
    }
}

/// Frees what is safe to free and makes the filesystem as big as the volume.
fn free_and_grow(host: &mut impl Host) -> Result<(), String> {
    let mut du = vec!["-sBG"];
    du.extend(MEASURED_DIRS);
    // `du` reports a missing folder on stderr; only the sizes are shown.
    let sizes = host.run("du", &du);
    for line in sizes.out.lines() {
        host.say(line);
    }
    host.release_ballast();
    let journal = host.run("journalctl", &["--vacuum-size=200M"]);
    show(host, &journal);
    host.run("sync", &[]);
    show_disk(host, "AFTER-VACUUM");

    let root = host.run("findmnt", &["-no", "SOURCE", "/"]);
    let root = root.first_line();
    if root.is_empty() {
        return Err("could not find the root device".to_string());
    }
    let disk = host.run("lsblk", &["-no", "PKNAME", root]);
    let disk = disk.first_line();
    let kernel_name = host.run("lsblk", &["-no", "KNAME", root]);
    let part = partition_number(kernel_name.first_line())
        .filter(|_| !disk.is_empty())
        .ok_or_else(|| format!("could not derive a disk and partition number from {root}"))?;

    // 1 is growpart's "no change": the partition already fills the volume. Any
    // other failure is shown and the filesystem grow below still runs.
    let grown = host.run("growpart", &[&format!("/dev/{disk}"), part]);
    show(host, &grown);
    if !matches!(grown.code, Some(0 | 1)) {
        host.say("WARNING: growpart failed; the partition keeps its size");
    }
    let xfs = host.run("findmnt", &["-no", "FSTYPE", "/"]).first_line() == "xfs";
    let grow = if xfs {
        host.run("xfs_growfs", &["-d", "/"])
    } else {
        host.run("resize2fs", &[root])
    };
    show(host, &grow);
    if !grow.ok() {
        return Err("the filesystem did not grow".to_string());
    }
    show_disk(host, "AFTER-GROW");
    Ok(())
}

/// Brings back what a full disk took down, except the app.
fn restart_services(host: &mut impl Host) -> Result<(), String> {
    // After a disk-full boot dockerd could not reach containerd (first live
    // run): containerd is restarted and docker's failed state cleared.
    host.run("systemctl", &["restart", "containerd"]);
    host.run("systemctl", &["reset-failed", "docker", "docker.socket"]);
    host.run("systemctl", &["start", "docker"]);
    host.pause(SERVICE_SETTLE);
    host.run("docker", &["start", "tv-questdb"]);
    let mut up = false;
    for attempt in 1..=QUESTDB_ATTEMPTS {
        if host.questdb_answers() {
            up = true;
            break;
        }
        if attempt.is_multiple_of(QUESTDB_REPORT_EVERY) {
            host.say(&format!(
                "waiting for QuestDB ({attempt} of {QUESTDB_ATTEMPTS})"
            ));
        }
        host.pause(QUESTDB_RETRY);
    }
    if !up {
        let containers = host.run("docker", &["ps", "-a"]);
        show(host, &containers);
        return Err(format!("QuestDB never answered on :{QUESTDB_HTTP_PORT}"));
    }
    host.run("systemctl", &["restart", "amazon-ssm-agent"]);
    host.pause(SERVICE_SETTLE);
    let agent = host.run("systemctl", &["is-active", "amazon-ssm-agent"]);
    host.say(&format!("amazon-ssm-agent: {}", agent.first_line()));
    show_disk(host, "FINAL");
    Ok(())
}

/// Puts the app's enablement back and reads it again. `code` stands only when
/// the read agrees.
fn restore(host: &mut impl Host, before: Enablement, code: i32) -> i32 {
    let mut code = code;
    if before != Enablement::Disabled && !host.run("systemctl", &before.unit_args("enable")).ok() {
        host.say("FAILED: could not restore tickvault enablement");
        code = EXIT_NOT_RESTORED;
    }
    if read_enablement(host) != Some(before) {
        host.say("FAILED: tickvault enablement restoration was not confirmed");
        code = EXIT_NOT_RESTORED;
    }
    code
}

/// The whole recovery. Everything after the app is stopped reports through a
/// `Result`, so [`restore`] runs on every path.
fn recover(host: &mut impl Host, force: bool) -> i32 {
    show_disk(host, "=== 0. before ===");
    let used = used_percent(&host.run("df", &["--output=pcent", "/"]).out);
    if !force && used.is_none_or(|pct| pct < FULL_USED_PCT) {
        let used = used.map_or_else(|| "?".to_string(), |pct| pct.to_string());
        host.say(&format!(
            "REFUSED: root is {used}% used, not full — this recovery stops and disables the \
             app. Re-run with force_disk_check=yes if you really mean it."
        ));
        return EXIT_REFUSED;
    }
    let Some(before) = read_enablement(host) else {
        host.say("REFUSED: tickvault enablement could not be classified safely");
        return EXIT_REFUSED;
    };
    host.run("systemctl", &["stop", APP_UNIT]);
    host.run("systemctl", &before.unit_args("disable"));

    let outcome = free_and_grow(host).and_then(|()| restart_services(host));
    let code = match outcome {
        Ok(()) => EXIT_DONE,
        Err(why) => {
            host.say(&format!("FAILED: {why}"));
            EXIT_STEP_FAILED
        }
    };
    restore(host, before, code)
}

/// The command for `program`, or `None` for any name outside this list: the
/// only programs this recovery may start, each a literal. System tools, no
/// shell and no language runtime.
fn command_for(program: &str) -> Option<Command> {
    Some(match program {
        "df" => Command::new("df"),
        "docker" => Command::new("docker"),
        "du" => Command::new("du"),
        "findmnt" => Command::new("findmnt"),
        "growpart" => Command::new("growpart"),
        "journalctl" => Command::new("journalctl"),
        "lsblk" => Command::new("lsblk"),
        "resize2fs" => Command::new("resize2fs"),
        "sync" => Command::new("sync"),
        "systemctl" => Command::new("systemctl"),
        "xfs_growfs" => Command::new("xfs_growfs"),
        _ => return None,
    })
}

/// Runs `command` to its end and keeps what it said.
fn finish(program: &str, mut command: Command, args: &[&str]) -> Ran {
    match command.args(args).output() {
        Ok(out) => Ran {
            code: out.status.code(),
            out: String::from_utf8_lossy(&out.stdout).into_owned(),
            err: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(err) => Ran {
            code: None,
            out: String::new(),
            err: format!("{program}: {err}"),
        },
    }
}

/// The real host. Commands are started directly, never through a shell.
struct ThisHost;

impl Host for ThisHost {
    fn run(&mut self, program: &str, args: &[&str]) -> Ran {
        match command_for(program) {
            Some(command) => finish(program, command, args),
            None => Ran {
                code: None,
                out: String::new(),
                err: format!("{program}: not one of this recovery's programs"),
            },
        }
    }

    fn release_ballast(&mut self) {
        // Its own line says what happened; a failure does not stop the recovery.
        let _reported = super::disk_ballast::release_disk_ballast(&super::emit);
    }

    fn questdb_answers(&mut self) -> bool {
        questdb_answers_at(SocketAddr::from((Ipv4Addr::LOCALHOST, QUESTDB_HTTP_PORT)))
    }

    fn pause(&mut self, how_long: Duration) {
        std::thread::sleep(how_long);
    }

    fn say(&mut self, line: &str) {
        super::emit(line);
    }
}

/// The words after `fs-recover`: none, or exactly `force`. Anything else is
/// `None`, so a misspelt override never runs as a plain recovery.
fn parse_force(rest: &[String]) -> Option<bool> {
    match rest {
        [] => Some(false),
        [word] if word == FORCE_WORD => Some(true),
        _ => None,
    }
}

/// Another recovery holds the lock.
#[derive(Debug, PartialEq, Eq)]
struct Busy;

/// Takes the one-at-a-time lock, which the kernel drops when this process ends.
/// Only a lock held by another run stops this one: a lock file that cannot be
/// opened must not block the recovery of a dead box.
fn take_lock(path: &Path) -> Result<Option<File>, Busy> {
    let Ok(file) = OpenOptions::new().append(true).create(true).open(path) else {
        return Ok(None);
    };
    match file.try_lock() {
        Err(TryLockError::WouldBlock) => Err(Busy),
        Ok(()) | Err(TryLockError::Error(_)) => Ok(Some(file)),
    }
}

/// Runs the recovery on this host and returns the process exit code.
pub(super) fn run(rest: &[String]) -> i32 {
    let Some(force) = parse_force(rest) else {
        super::emit("host-tuning: usage: fs-recover [force]");
        return EXIT_USAGE;
    };
    let Ok(_lock) = take_lock(Path::new(LOCK_PATH)) else {
        super::emit("host-tuning: another fs-recover is still running; try again when it ends");
        return EXIT_STEP_FAILED;
    };
    recover(&mut ThisHost, force)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead as _;
    use std::net::TcpListener;

    /// A pretend host: it keeps the app unit's state, records every call, and
    /// fails where it is told to.
    struct Fake {
        state: String,
        first_read_code: i32,
        reads: u32,
        used: &'static str,
        fail: &'static str,
        fstype: &'static str,
        calls: Vec<String>,
        said: Vec<String>,
        ballast_released: u32,
        questdb_asked: u32,
    }

    impl Fake {
        fn new(state: &str, first_read_code: i32) -> Self {
            Self {
                state: state.to_string(),
                first_read_code,
                reads: 0,
                used: "Use%\n 100%\n",
                fail: "",
                fstype: "xfs",
                calls: Vec::new(),
                said: Vec::new(),
                ballast_released: 0,
                questdb_asked: 0,
            }
        }

        fn enabled() -> Self {
            Self::new("enabled", 0)
        }

        fn failing(mut self, what: &'static str) -> Self {
            self.fail = what;
            self
        }

        fn called(&self, call: &str) -> bool {
            self.calls.iter().any(|c| c == call)
        }

        fn is_enabled(&mut self) -> Ran {
            self.reads += 1;
            let code = if self.reads == 1 {
                self.first_read_code
            } else if self.fail == "restored-read" {
                2
            } else {
                i32::from(self.state == "disabled")
            };
            answer(code, &format!("{}\n", self.state))
        }
    }

    fn answer(code: i32, out: &str) -> Ran {
        Ran {
            code: Some(code),
            out: out.to_string(),
            err: String::new(),
        }
    }

    impl Host for Fake {
        fn run(&mut self, program: &str, args: &[&str]) -> Ran {
            let call = format!("{program} {}", args.join(" "));
            self.calls.push(call.clone());
            match call.as_str() {
                "df --output=pcent /" => answer(0, self.used),
                "systemctl is-enabled tickvault" => self.is_enabled(),
                "systemctl disable tickvault" | "systemctl disable --runtime tickvault" => {
                    self.state = "disabled".to_string();
                    answer(0, "")
                }
                "systemctl enable tickvault" if self.fail == "enable" => answer(1, ""),
                "systemctl enable tickvault" if self.fail == "enable-does-nothing" => answer(0, ""),
                "systemctl enable tickvault" => {
                    self.state = "enabled".to_string();
                    answer(0, "")
                }
                "systemctl enable --runtime tickvault" => {
                    self.state = "enabled-runtime".to_string();
                    answer(0, "")
                }
                "findmnt -no SOURCE /" if self.fail == "root" => answer(1, ""),
                "findmnt -no SOURCE /" => answer(0, "/dev/nvme0n1p1\n"),
                "findmnt -no FSTYPE /" => answer(0, &format!("{}\n", self.fstype)),
                "lsblk -no PKNAME /dev/nvme0n1p1" => answer(0, "nvme0n1\n"),
                "lsblk -no KNAME /dev/nvme0n1p1" if self.fail == "partition" => {
                    answer(0, "dm-root\n")
                }
                "lsblk -no KNAME /dev/nvme0n1p1" => answer(0, "nvme0n1p1\n"),
                "growpart /dev/nvme0n1 1" if self.fail == "growpart" => answer(2, "FAILED\n"),
                "growpart /dev/nvme0n1 1" => answer(1, "NOCHANGE\n"),
                "xfs_growfs -d /" | "resize2fs /dev/nvme0n1p1" if self.fail == "grow" => {
                    answer(1, "")
                }
                _ => answer(0, ""),
            }
        }

        fn release_ballast(&mut self) {
            self.ballast_released += 1;
        }

        fn questdb_answers(&mut self) -> bool {
            self.questdb_asked += 1;
            self.fail != "questdb" && self.questdb_asked >= 3
        }

        fn pause(&mut self, _how_long: Duration) {}

        fn say(&mut self, line: &str) {
            self.said.push(line.to_string());
        }
    }

    #[test]
    fn test_recover_restores_the_original_enablement_on_every_path() {
        for (state, code) in [("enabled", 0), ("enabled-runtime", 0), ("disabled", 1)] {
            for fail in ["", "root", "partition", "growpart", "grow", "questdb"] {
                let mut host = Fake::new(state, code).failing(fail);
                let done = recover(&mut host, false);
                // A partition that did not grow is reported and not fatal.
                let want = i32::from(!matches!(fail, "" | "growpart"));
                assert_eq!(done, want, "state={state} fail={fail}");
                assert_eq!(host.state, state, "state={state} fail={fail}");
                assert!(host.called("systemctl stop tickvault"));
                let disable = if state == "enabled-runtime" {
                    "systemctl disable --runtime tickvault"
                } else {
                    "systemctl disable tickvault"
                };
                assert!(host.called(disable), "state={state}");
                let enables = host
                    .calls
                    .iter()
                    .filter(|c| c.starts_with("systemctl enable"))
                    .count();
                assert_eq!(enables, usize::from(state != "disabled"));
                if want == 1 {
                    assert!(host.said.iter().any(|l| l.starts_with("FAILED:")));
                }
                if fail == "questdb" {
                    assert_eq!(host.questdb_asked, QUESTDB_ATTEMPTS);
                    let waits = host.said.iter().filter(|l| l.starts_with("waiting for"));
                    assert_eq!(waits.count(), 9);
                    assert!(!host.called("systemctl restart amazon-ssm-agent"));
                }
            }
        }
    }

    #[test]
    fn test_run_starts_only_the_listed_programs_and_recover_needs_no_other() {
        for refused in ["", "sh", "bash", "/bin/df", "rm", "df "] {
            let ran = ThisHost.run(refused, &[]);
            assert_eq!(ran.code, None, "{refused}");
            assert!(ran.err.contains("not one of"), "{}", ran.err);
        }
        for fstype in ["xfs", "ext4"] {
            let mut host = Fake::enabled();
            host.fstype = fstype;
            assert_eq!(recover(&mut host, true), EXIT_DONE);
            for call in &host.calls {
                let program = call.split(' ').next().unwrap_or_default();
                assert!(command_for(program).is_some(), "{call}");
            }
        }
    }

    #[test]
    fn test_recover_steps_run_in_order_and_never_start_the_app() {
        let mut host = Fake::enabled();
        assert_eq!(recover(&mut host, false), EXIT_DONE);
        let order = [
            "systemctl is-enabled tickvault",
            "systemctl stop tickvault",
            "systemctl disable tickvault",
            "journalctl --vacuum-size=200M",
            "growpart /dev/nvme0n1 1",
            "xfs_growfs -d /",
            "systemctl restart containerd",
            "systemctl reset-failed docker docker.socket",
            "systemctl start docker",
            "docker start tv-questdb",
            "systemctl restart amazon-ssm-agent",
            "systemctl enable tickvault",
        ];
        let mut from = 0;
        for step in order {
            let at = host.calls[from..].iter().position(|c| c == step);
            assert!(at.is_some(), "`{step}` missing or early: {:#?}", host.calls);
            from += at.unwrap() + 1;
        }
        assert_eq!(host.ballast_released, 1);
        for banned in ["start tickvault", "restart tickvault", "unmask"] {
            let call = format!("systemctl {banned}");
            assert!(!host.calls.iter().any(|c| c.starts_with(&call)), "{call}");
        }
        // The captured data is measured and nothing is told to remove it.
        for dir in MEASURED_DIRS {
            let named: Vec<&String> = host.calls.iter().filter(|c| c.contains(dir)).collect();
            assert_eq!(named.len(), 1, "{dir}: {named:?}");
            assert!(named[0].starts_with("du -sBG "), "{named:?}");
        }
    }

    #[test]
    fn test_recover_grows_a_non_xfs_root_with_resize2fs() {
        let mut host = Fake::enabled();
        host.fstype = "ext4";
        assert_eq!(recover(&mut host, false), EXIT_DONE);
        assert!(host.called("resize2fs /dev/nvme0n1p1"));
        assert!(!host.called("xfs_growfs -d /"));
    }

    #[test]
    fn test_recover_refuses_a_disk_that_is_not_full_and_touches_nothing() {
        for used in ["Use%\n 94%\n", "Use%\n 0%\n", "", "Use%\n -\n"] {
            let mut host = Fake::enabled();
            host.used = used;
            assert_eq!(recover(&mut host, false), EXIT_REFUSED, "{used:?}");
            assert!(host.calls.iter().all(|c| c.starts_with("df ")), "{used:?}");
            assert_eq!(host.ballast_released, 0);
            assert!(host.said.last().unwrap().starts_with("REFUSED:"));
        }
        // 95 is full, and `force` runs whatever the disk says.
        let mut host = Fake::enabled();
        host.used = "Use%\n 95%\n";
        assert_eq!(recover(&mut host, false), EXIT_DONE);
        let mut host = Fake::enabled();
        host.used = "Use%\n 12%\n";
        assert_eq!(recover(&mut host, true), EXIT_DONE);
    }

    #[test]
    fn test_recover_refuses_an_unclear_enablement_before_touching_anything() {
        for (state, code) in [
            ("masked", 1),
            ("masked-runtime", 1),
            ("static", 0),
            ("not-found", 4),
            ("", 1),
            ("enabled", 1),
            ("disabled", 0),
            ("enabled\nextra", 0),
            ("enabled", 124),
        ] {
            let mut host = Fake::new(state, code);
            assert_eq!(recover(&mut host, true), EXIT_REFUSED, "{state:?} {code}");
            assert_eq!(host.state, state);
            assert_eq!(host.ballast_released, 0);
            let service_calls: Vec<&String> = host
                .calls
                .iter()
                .filter(|c| !c.starts_with("df "))
                .collect();
            assert_eq!(service_calls, ["systemctl is-enabled tickvault"]);
        }
    }

    #[test]
    fn test_restore_that_fails_or_is_not_confirmed_exits_four() {
        for fail in ["enable", "enable-does-nothing", "restored-read"] {
            let mut host = Fake::enabled().failing(fail);
            assert_eq!(recover(&mut host, false), EXIT_NOT_RESTORED, "{fail}");
            assert!(host.said.last().unwrap().starts_with("FAILED:"), "{fail}");
        }
        let mut host = Fake::new("disabled", 1).failing("restored-read");
        assert_eq!(recover(&mut host, false), EXIT_NOT_RESTORED);
        assert_eq!(host.state, "disabled");
        // An unconfirmed restore outranks a failed step.
        let mut host = Fake::new("disabled", 1).failing("enable-does-nothing");
        assert_eq!(
            restore(&mut host, Enablement::Enabled, 1),
            EXIT_NOT_RESTORED
        );
    }

    #[test]
    fn test_partition_number_is_the_trailing_digits_only() {
        for (name, want) in [
            ("nvme0n1p1", Some("1")),
            ("nvme0n1p128", Some("128")),
            ("xvda1", Some("1")),
            ("sda", None),
            ("dm-root", None),
            ("", None),
        ] {
            assert_eq!(partition_number(name), want, "{name}");
        }
    }

    #[test]
    fn test_used_percent_reads_the_last_line() {
        assert_eq!(used_percent("Use%\n100%\n"), Some(100));
        assert_eq!(used_percent("Use%\n  7%\n\n"), Some(7));
        assert_eq!(used_percent("Use%\n"), None);
        assert_eq!(used_percent(""), None);
    }

    #[test]
    fn test_parse_force_accepts_only_the_exact_word() {
        let words = |w: &[&str]| w.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(parse_force(&[]), Some(false));
        assert_eq!(parse_force(&words(&["force"])), Some(true));
        for bad in [&["yes"][..], &["Force"], &["force", "force"], &[""]] {
            assert_eq!(parse_force(&words(bad)), None, "{bad:?}");
            assert_eq!(run(&words(bad)), EXIT_USAGE, "{bad:?}");
        }
    }

    #[test]
    fn test_take_lock_lets_one_recovery_run_at_a_time() {
        let path = std::env::temp_dir().join(format!("tv-fs-recover-{}.lock", std::process::id()));
        let first = take_lock(&path).unwrap();
        assert!(first.is_some());
        assert_eq!(take_lock(&path).unwrap_err(), Busy);
        drop(first);
        assert!(take_lock(&path).unwrap().is_some());
        std::fs::remove_file(&path).unwrap();
        // A lock that cannot be opened never blocks the recovery.
        assert!(take_lock(Path::new("/no/such/dir/x")).unwrap().is_none());
    }

    /// Answers one connection with `status` and returns the request line.
    fn serve_once(status: &'static str) -> (SocketAddr, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut lines = std::io::BufReader::new(stream.try_clone().unwrap()).lines();
            let request = lines.next().unwrap().unwrap();
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            // In one write: the caller hangs up after the status line.
            let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
            stream.write_all(answer.as_bytes()).unwrap();
            request
        });
        (addr, served)
    }

    #[test]
    fn test_questdb_answers_only_on_a_success_status() {
        for (status, want) in [("200 OK", true), ("400 Bad", false), ("503 Busy", false)] {
            let (addr, served) = serve_once(status);
            assert_eq!(questdb_answers_at(addr), want, "{status}");
            assert_eq!(
                served.join().unwrap(),
                "GET /exec?query=SELECT%201 HTTP/1.1"
            );
        }
        // Nobody listens: the port of a listener that is gone.
        let gone = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = gone.local_addr().unwrap();
        drop(gone);
        assert!(!questdb_answers_at(addr));
        assert!(!is_http_success(b"SSH-2.0-Open"));
        assert!(!is_http_success(b""));
    }

    /// The real runner: exit codes, output, and a program that does not exist.
    #[test]
    fn test_this_host_reports_codes_output_and_a_missing_program() {
        // A command that cannot be started reads like a missing program.
        let mut nowhere = Command::new("git");
        nowhere.current_dir("/tv-no-such-folder");
        let ran = finish("git", nowhere, &["--version"]);
        assert_eq!(ran.code, None);
        assert!(!ran.ok() && !ran.err.is_empty());
        let ran = finish("git", Command::new("git"), &["--version"]);
        assert!(ran.ok());
        assert!(!ran.first_line().is_empty());
    }
}
