//! Put the last good build back when a deploy fails. Cold path, once per
//! failed deploy, O(total file bytes) of one bounded snapshot.
//!
//! Two pointers beside the snapshots of `deploy_backup`:
//! - `PREVIOUS`: what was installed just before the current deploy.
//! - `LAST_GOOD`: the newest snapshot whose build was PROVEN. It moves only
//!   at the start of a later deploy, when the app is active on exactly the
//!   installed files and has been for [`PROVEN_SECS`], or its build ran the
//!   newest market session from the open to past the close
//!   ([`session_proof`]; a deploy often starts a stopped server, so the app
//!   itself is young then). So a build that reaches ready and dies ten
//!   minutes later never becomes the last good one, and a failed deploy can
//!   never replace it.
//!
//! The database is checked too: an earlier build that is up over a dead
//! database is not called running ([`with_database`]).
//!
//! After the workflow has ended, `tickvault-restore.service` runs
//! `--auto-restore` (`auto_restore.rs`) once the app crash-loops into its start
//! limit; an app it cannot replace is started again after five minutes.
//!
//! Honest limits: the source clone, the compose `.env` and unit drop-ins are
//! left as they are; a file the new build added is not removed; a power cut between
//! two renames leaves a mix.
use super::deploy_backup::{BACKUPS, checked_metadata, output, sha256_command};
use super::restore_log::say;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const UNIT: &str = "tickvault";
const APP: &str = "opt/tickvault/bin/tickvault";
/// Still here means the deploy failed before it swapped the binaries.
const STAGED_APP: &str = "opt/tickvault/bin/.next/tickvault";
const BINARIES: &str = "opt/tickvault/bin/";
const CONFIG: &str = "opt/tickvault/config/";
const UNITS: &str = "etc/systemd/system/";
pub(super) const PREVIOUS: &str = "PREVIOUS";
pub(super) const LAST_GOOD: &str = "LAST_GOOD";
/// Copy of this binary that the EXIT trap runs; the staged one moves mid-deploy.
const TOOL: &str = "restore";
/// Held while files are put back, so two restores never mix.
const LOCK: &str = ".restore-lock";
/// Longer than a build that dies about ten minutes after it is ready.
const PROVEN_SECS: u64 = 900;
const POLL_SECS: u64 = 5;
/// 10 minutes: up to 165 s to stop a hung build, then a boot with WAL replay.
const POLLS: u32 = 120;
/// Polls in a row a state must hold, so a flap is not read as an answer.
const STEADY_POLLS: u32 = 3;
/// QuestDB's HTTP port on this box, where the deploy itself checks it.
const DATABASE: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 9000);
const DATABASE_ANSWER_SECS: u64 = 5;
const DATABASE_START_SECS: u64 = 180;
/// Bounded deadline for `systemctl` invocations (Rust-native, no external `timeout` binary).
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(30);
const SYSTEMCTL_OUTPUT_MAX_BYTES: u64 = 64 * 1024;
/// Hard per-file byte ceiling for streaming copy/comparison of restored files (matches `deploy_backup::MAX_BYTES`).
const COPY_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Hard cap on small snapshot metadata files (`manifest.json`, `SHA256SUMS`, pointers).
const METADATA_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// About a minute for the database to answer after it is started.
const DATABASE_POLLS: u32 = 12;
type Result<T> = std::result::Result<T, String>;

#[path = "auto_restore.rs"]
mod auto_restore;
#[path = "session_proof.rs"]
mod session_proof;
#[cfg(test)]
use auto_restore::auto_restore;
pub(super) use auto_restore::restore_or_start_again;

fn failure(reason: &str) -> String {
    format!("DEPLOY_RESTORE: {reason}")
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Running,
    Starting,
}
impl Outcome {
    /// The workflow reads the exit code, because SSM keeps only the first
    /// 24,000 characters of output and the journal dumps come first.
    pub(super) fn exit_code(&self) -> i32 {
        match self {
            Self::Running => 87,
            Self::Starting => 88,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct UnitState {
    active: String,
    sub: String,
    main_pid: u32,
    restarts: u32,
    active_since_secs: u64,
    /// Why the unit last ended, for example `exit-code`.
    result: String,
    /// When the unit last became inactive or failed, and when its process last
    /// ended (microseconds since the machine started).
    inactive_since_us: u64,
    main_exited_us: u64,
    /// `enabled`, or `disabled` when a person switched the app off.
    unit_file: String,
}
impl UnitState {
    fn parse(text: &str) -> Self {
        let mut state = Self::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            match key {
                "ActiveState" => state.active = value.to_string(),
                "SubState" => state.sub = value.to_string(),
                "Result" => state.result = value.to_string(),
                "UnitFileState" => state.unit_file = value.to_string(),
                "InactiveEnterTimestampMonotonic" => {
                    state.inactive_since_us = value.parse().unwrap_or(0);
                }
                "ExecMainExitTimestampMonotonic" => {
                    state.main_exited_us = value.parse().unwrap_or(0);
                }
                "MainPID" => state.main_pid = value.parse().unwrap_or(0),
                "NRestarts" => state.restarts = value.parse().unwrap_or(0),
                "ActiveEnterTimestampMonotonic" => {
                    state.active_since_secs = value.parse::<u64>().unwrap_or(0) / 1_000_000;
                }
                _ => (),
            }
        }
        state
    }
    /// Booting (`Type=notify`, not ready yet), as opposed to waiting between
    /// two crashes.
    fn booting(&self) -> bool {
        self.active == "activating" && !self.sub.starts_with("auto-restart")
    }
}

pub(super) trait Host {
    fn show(&self) -> Result<UnitState>;
    fn systemctl(&self, args: &[&str]) -> Result<()>;
    /// Device and inode of the file a process runs.
    fn exe(&self, pid: u32) -> Option<(u64, u64)>;
    fn uptime_secs(&self) -> Option<u64>;
    fn pause(&self);
    /// The database answers a query.
    fn database_up(&self) -> bool;
    /// Start the database container if it is not running.
    fn start_database(&self);
}

pub(super) struct Systemd;
impl Host for Systemd {
    fn show(&self) -> Result<UnitState> {
        let mut command = Command::new("systemctl");
        command
            .args([
                "show",
                UNIT,
                "--property=ActiveState,SubState,MainPID,NRestarts,ActiveEnterTimestampMonotonic,\
                 Result,UnitFileState,InactiveEnterTimestampMonotonic,ExecMainExitTimestampMonotonic",
            ])
            .stdin(Stdio::null());
        let bytes = run_output_bounded(command, SYSTEMCTL_TIMEOUT, SYSTEMCTL_OUTPUT_MAX_BYTES)
            .map_err(|_| failure("unit state unavailable"))?;
        Ok(UnitState::parse(&String::from_utf8_lossy(&bytes)))
    }
    fn systemctl(&self, args: &[&str]) -> Result<()> {
        let mut command = Command::new("systemctl");
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if finished_well_within(command, SYSTEMCTL_TIMEOUT) {
            Ok(())
        } else {
            Err(failure("systemctl refused a request"))
        }
    }
    fn exe(&self, pid: u32) -> Option<(u64, u64)> {
        if pid == 0 {
            return None;
        }
        // Follows the link to the running inode, even one already replaced.
        identity(Path::new(&format!("/proc/{pid}/exe")))
    }
    fn uptime_secs(&self) -> Option<u64> {
        let text = fs::read_to_string("/proc/uptime").ok()?;
        text.split('.').next()?.parse().ok()
    }
    fn pause(&self) {
        std::thread::sleep(Duration::from_secs(POLL_SECS));
    }
    fn database_up(&self) -> bool {
        answers(DATABASE).unwrap_or(false)
    }
    fn start_database(&self) {
        // Every step inside is time-bounded; the wait here is the backstop.
        let mut command = Command::new("/opt/tickvault/bin/tickvault-host");
        command.arg("ensure-questdb");
        if !finished_well_within(command, Duration::from_secs(DATABASE_START_SECS)) {
            eprintln!("DEPLOY_RESTORE: the database start command failed");
        }
    }
}

/// Kills a child's entire process group (`SIGKILL`) and reaps the child.
fn kill_process_group_and_reap(child: &mut std::process::Child) {
    let _ignored = rustix::process::kill_process_group(
        rustix::process::Pid::from_child(child),
        rustix::process::Signal::KILL,
    );
    let _ignored = child.kill();
    let _ignored = child.wait();
}

/// Runs a child command inside its own process group (`process_group(0)`) up
/// to `limit`; kills the entire process group and returns `false` on timeout
/// or failure. Rust-native replacement for spawning `timeout`.
fn finished_well_within(mut command: Command, limit: Duration) -> bool {
    command.process_group(0);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                kill_process_group_and_reap(&mut child);
                return false;
            }
        }
    }
}

/// Runs a child command inside its own process group (`process_group(0)`),
/// draining bounded stdout concurrently so the child never deadlocks on a full
/// pipe buffer, and killing the entire process group on timeout.
fn run_output_bounded(mut command: Command, limit: Duration, max_bytes: u64) -> Result<Vec<u8>> {
    command
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|_| failure("required local tool unavailable"))?;
    let Some(stdout) = child.stdout.take() else {
        kill_process_group_and_reap(&mut child);
        return Err(failure("local tool output unavailable"));
    };
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                kill_process_group_and_reap(&mut child);
                let _ignored = reader.join();
                return Err(failure("local tool timed out"));
            }
        }
    };
    let bytes = reader
        .join()
        .map_err(|_| failure("local tool output unavailable"))?
        .map_err(|_| failure("local tool output unavailable"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(failure("local tool output refused"));
    }
    if !status.success() {
        return Err(failure("local tool failed"));
    }
    Ok(bytes)
}

/// `SELECT 1` over HTTP is answered with 200.
fn answers(database: SocketAddr) -> std::io::Result<bool> {
    let limit = Duration::from_secs(DATABASE_ANSWER_SECS);
    let mut stream = TcpStream::connect_timeout(&database, limit)?;
    stream.set_read_timeout(Some(limit))?;
    stream.set_write_timeout(Some(limit))?;
    stream.write_all(
        b"GET /exec?query=SELECT%201 HTTP/1.1\r\nHost: questdb\r\nConnection: close\r\n\r\n",
    )?;
    let mut status = [0_u8; 12];
    stream.read_exact(&mut status)?;
    Ok(status == *b"HTTP/1.1 200")
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Write beside `path`, sync, then rename over it.
fn replace(path: &Path, body: &[u8], mode: u32) -> Result<()> {
    let temp = path.with_extension("tmp");
    let _ = fs::remove_file(&temp);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(body)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temp, path))
        .and_then(|()| match path.parent() {
            Some(parent) => File::open(parent)?.sync_all(),
            None => Ok(()),
        })
        .map_err(|_| {
            let _ = fs::remove_file(&temp);
            failure("cannot record the restore point")
        })
}

/// Files the deploy overwrites that belong to the build. Not the compose
/// `.env` (it describes the host) and not unit drop-ins (it never writes them).
fn belongs_to_build(name: &str) -> bool {
    name.starts_with(BINARIES)
        || name.starts_with(CONFIG)
        || (name.starts_with(UNITS) && name.ends_with(".service"))
}

/// Why the installed build cannot be called good yet; `Ok` when it can.
fn proven(root: &Path, snapshot: &Snapshot, host: &impl Host) -> Result<()> {
    let unit = host.show()?;
    if unit.active != "active" {
        return Err(failure("the app is not active"));
    }
    let up = host
        .uptime_secs()
        .and_then(|now| now.checked_sub(unit.active_since_secs))
        .ok_or_else(|| failure("the app's running time is unknown"))?;
    let running = host.exe(unit.main_pid);
    if running.is_none() || running != identity(&root.join(APP)) {
        return Err(failure("the running binary is not the installed one"));
    }
    let started = if up >= PROVEN_SECS {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|now| i64::try_from(now.as_secs().saturating_sub(up)).ok())
            .ok_or_else(|| failure("the clock is unavailable"))?
    } else {
        session_proof::newest_full_session(root)
            .filter(|(build, _)| session_proof::is_build(&root.join(APP), build))
            .map(|(_, started)| started)
            .ok_or_else(|| {
                failure(
                    "the app has been active under 15 minutes and no whole session of this \
                     build is in its log",
                )
            })?
    };
    if snapshot
        .rows
        .iter()
        .any(|row| !row.name.starts_with(BINARIES) && row.modified.0 > started)
    {
        return Err(failure(
            "config or unit changed since the proven run started",
        ));
    }
    Ok(())
}

fn open_regular_nofollow(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

fn read_regular_nofollow_capped(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let file = open_regular_nofollow(path)?;
    if file.metadata()?.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds size cap",
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds size cap",
        ));
    }
    Ok(bytes)
}

/// Streaming byte-for-byte comparison of two regular files opened with
/// `O_NOFOLLOW | O_NONBLOCK`, never buffering whole files in memory.
fn files_equal_nofollow(a_path: &Path, b_path: &Path) -> std::io::Result<bool> {
    let mut a = open_regular_nofollow(a_path)?;
    let mut b = open_regular_nofollow(b_path)?;
    let (a_len, b_len) = (a.metadata()?.len(), b.metadata()?.len());
    if a_len != b_len || a_len > COPY_MAX_BYTES {
        return Ok(false);
    }
    let mut buf_a = vec![0_u8; 64 * 1024];
    let mut buf_b = vec![0_u8; 64 * 1024];
    let mut compared: u64 = 0;
    loop {
        let n = a.read(&mut buf_a)?;
        if n == 0 {
            let mut extra = [0_u8; 1];
            return Ok(b.read(&mut extra)? == 0);
        }
        compared = compared.saturating_add(n as u64);
        if compared > COPY_MAX_BYTES {
            return Ok(false);
        }
        if b.read_exact(&mut buf_b[..n]).is_err() {
            return Ok(false);
        }
        if buf_a[..n] != buf_b[..n] {
            return Ok(false);
        }
    }
}

/// Rejects empty paths, absolute paths, NUL bytes, `.` and `..` traversal.
fn is_safe_manifest_path(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('/')
        || name.as_bytes().contains(&0)
        || name.contains('\\')
        || name
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return false;
    }
    let mut count = 0_usize;
    for component in Path::new(name).components() {
        match component {
            Component::Normal(_) => count += 1,
            _ => return false,
        }
    }
    count > 0
}

/// Called right after the snapshot and before the first overwrite: install the
/// restore tool, record the snapshot, and promote it if the app proves it.
pub(super) fn arm(root: &Path, snapshot: &Path, tool: &Path, host: &impl Host) -> Result<()> {
    let backups = root.join(BACKUPS);
    let name = snapshot
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| failure("snapshot name invalid"))?;
    let program = read_regular_nofollow_capped(tool, COPY_MAX_BYTES)
        .map_err(|err| failure(&format!("restore tool unreadable: {err}")))?;
    replace(&backups.join(TOOL), &program, 0o700)?;
    replace(&backups.join(PREVIOUS), name.as_bytes(), 0o600)?;
    match load(root, PREVIOUS).and_then(|saved| proven(root, &saved, host)) {
        Ok(()) => {
            replace(&backups.join(LAST_GOOD), name.as_bytes(), 0o600)?;
            eprintln!("DEPLOY_LAST_GOOD {name}");
        }
        Err(reason) => eprintln!("DEPLOY_LAST_GOOD unchanged: {reason}"),
    }
    Ok(())
}

#[derive(Debug)]
struct Row {
    name: String,
    mode: u32,
    uid: u32,
    gid: u32,
    modified: (i64, u32),
}
#[derive(Debug)]
struct Snapshot {
    directory: PathBuf,
    rows: Vec<Row>,
}

/// The snapshot a pointer names, refused unless complete and undamaged.
fn load(root: &Path, pointer: &str) -> Result<Snapshot> {
    let backups = root.join(BACKUPS);
    let name = read_regular_nofollow_capped(&backups.join(pointer), 256)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| failure("no such restore point recorded"))?;
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(failure("restore point name invalid"));
    }
    let directory = backups.join(name);
    if !matches!(checked_metadata(&directory.join("COMPLETE")), Ok(Some(m)) if m.is_file()) {
        return Err(failure("the snapshot is incomplete"));
    }
    let manifest: serde_json::Value =
        read_regular_nofollow_capped(&directory.join("manifest.json"), METADATA_MAX_BYTES)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| failure("the snapshot manifest is unreadable"))?;
    let files = manifest["files"]
        .as_array()
        .ok_or_else(|| failure("the snapshot manifest is invalid"))?;
    let mut hashes = sha256_command(&directory);
    let mut rows = Vec::new();
    for file in files.iter().filter(|file| file["present"] == true) {
        let row = row(file).ok_or_else(|| failure("the snapshot manifest is invalid"))?;
        let snapshot_file = directory.join("files").join(&row.name);
        if !matches!(checked_metadata(&snapshot_file), Ok(Some(m)) if m.is_file()) {
            return Err(failure("the snapshot manifest is invalid"));
        }
        hashes.arg(format!("files/{}", row.name));
        if belongs_to_build(&row.name) {
            rows.push(row);
        }
    }
    hashes.arg("manifest.json");
    let expected = read_regular_nofollow_capped(&directory.join("SHA256SUMS"), METADATA_MAX_BYTES)
        .map_err(|_| failure("the snapshot checksums are unreadable"))?;
    if output(hashes).ok().as_ref() != Some(&expected) {
        return Err(failure("the snapshot is damaged"));
    }
    if !rows.iter().any(|row| row.name == APP) {
        return Err(failure("the snapshot holds no app binary"));
    }
    Ok(Snapshot { directory, rows })
}

fn row(file: &serde_json::Value) -> Option<Row> {
    let name = file["path"].as_str()?;
    if !is_safe_manifest_path(name) {
        return None;
    }
    let number = |key: &str| u32::try_from(file[key].as_u64()?).ok();
    Some(Row {
        name: name.to_string(),
        mode: number("mode")? & 0o7777,
        uid: number("uid")?,
        gid: number("gid")?,
        modified: (file["mtime_secs"].as_i64()?, number("mtime_nanos")?),
    })
}

/// Already installed with the same bytes, mode and owner.
fn unchanged(source: &Path, target: &Path, row: &Row) -> Result<bool> {
    let Some(now) = checked_metadata(target).map_err(|_| failure("unsafe install path"))? else {
        return Ok(false);
    };
    Ok(now.is_file()
        && now.mode() & 0o7777 == row.mode
        && now.uid() == row.uid
        && now.gid() == row.gid
        && files_equal_nofollow(source, target).unwrap_or(false))
}

/// Copies `source` into a brand-new private file at `temp`
/// (`O_CREAT|O_EXCL|O_NOFOLLOW|O_NONBLOCK`, mode `0o600`) via bounded streaming
/// I/O (no unbounded read-to-vec) and returns the open handle so the caller
/// can `fchown`/`fchmod`/sync without a close-then-reopen TOCTOU window.
fn copy_private(source: &Path, temp: &Path) -> std::io::Result<File> {
    let mut src = open_regular_nofollow(source)?;
    if src.metadata()?.len() > COPY_MAX_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "snapshot file exceeds size cap",
        ));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(temp)?;
    let copied = match std::io::copy(
        &mut Read::by_ref(&mut src).take(COPY_MAX_BYTES.saturating_add(1)),
        &mut file,
    ) {
        Ok(n) => n,
        Err(err) => {
            drop(file);
            let _ignored = fs::remove_file(temp);
            return Err(err);
        }
    };
    if copied > COPY_MAX_BYTES {
        drop(file);
        let _ignored = fs::remove_file(temp);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "snapshot file exceeds size cap",
        ));
    }
    Ok(file)
}

fn stage(source: &Path, temp: &Path, row: &Row) -> std::io::Result<()> {
    stage_with(source, temp, row, copy_private)
}

fn stage_with(
    source: &Path,
    temp: &Path,
    row: &Row,
    copy: impl FnOnce(&Path, &Path) -> std::io::Result<File>,
) -> std::io::Result<()> {
    // Prefer a private copy first (new inode, `nlink == 1`) so restoring mode
    // and owner never mutates the root-only backup snapshot inode and never
    // suffers a close-then-reopen `fchown` TOCTOU. Fall back to a hard link
    // only when copying fails (e.g. ENOSPC on a full disk). The backup
    // snapshot lives inside the `0o700 root:root` backup directory, so on a
    // valid hard-link fallback `nlink == 2` (`source` + `temp`) with matching
    // `(dev, ino)` is expected; applying `fchown`, `set_permissions(row.mode)`,
    // and `set_modified` ensures full-disk rollback restores an executable
    // `ec2-user`-readable binary instead of leaving `0o600 root:root`, while
    // any unexpected extra link (`nlink != 1` on copy, `nlink != 2` on hard
    // link) or non-regular file is refused.
    let (file, expected_nlink, expected_id) = match copy(source, temp) {
        Ok(file) => (file, 1_u64, None),
        Err(_) => {
            let src_meta = fs::symlink_metadata(source)?;
            if !src_meta.is_file() || src_meta.nlink() != 1 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unexpected backup snapshot file type or link count",
                ));
            }
            let _ = fs::remove_file(temp);
            fs::hard_link(source, temp)?;
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(
                    (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
                )
                .open(temp)?;
            (file, 2_u64, Some((src_meta.dev(), src_meta.ino())))
        }
    };
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.nlink() != expected_nlink
        || expected_id.is_some_and(|id| (meta.dev(), meta.ino()) != id)
    {
        let _ = fs::remove_file(temp);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unexpected staged file type, identity, or link count",
        ));
    }
    fchown(&file, Some(row.uid), Some(row.gid))?;
    file.set_permissions(fs::Permissions::from_mode(row.mode))?;
    let secs = u64::try_from(row.modified.0).unwrap_or(0);
    file.set_modified(UNIX_EPOCH + Duration::new(secs, row.modified.1))?;
    file.sync_all()
}

/// Stage every file first, then rename, so a full disk changes nothing.
fn put_back(root: &Path, snapshot: &Snapshot) -> Result<usize> {
    let mut staged = Vec::new();
    let mut problem = None;
    for row in &snapshot.rows {
        let source = snapshot.directory.join("files").join(&row.name);
        let target = root.join(&row.name);
        match unchanged(&source, &target, row) {
            Ok(true) => continue,
            Ok(false) => (),
            Err(reason) => {
                problem = Some(reason);
                break;
            }
        }
        let Some(file_name) = target.file_name().and_then(|name| name.to_str()) else {
            problem = Some(failure("snapshot file name invalid"));
            break;
        };
        let temp = target.with_file_name(format!(".{file_name}.restore"));
        let _ = fs::remove_file(&temp);
        let result = stage(&source, &temp, row);
        staged.push((temp, target));
        if result.is_err() {
            problem = Some(failure("cannot stage the saved files (disk full?)"));
            break;
        }
    }
    if problem.is_none() {
        for (temp, target) in &staged {
            if fs::rename(temp, target).is_err() {
                problem = Some(failure("cannot put a saved file back"));
                break;
            }
            // Best effort: the new name is live either way.
            if let Some(parent) = target.parent() {
                let _ = File::open(parent).and_then(|directory| directory.sync_all());
            }
        }
    }
    if let Some(reason) = problem {
        for (temp, _) in &staged {
            let _ = fs::remove_file(temp);
        }
        return Err(reason);
    }
    Ok(staged.len())
}

/// The failed deploy is dealt with, so its downloaded binary must stop saying
/// "not swapped yet". Left there, a second run would take the build this one
/// started for the build from before the deploy, and put that one's files back
/// under it for the next boot.
fn forget_staged(root: &Path) {
    let _ = fs::remove_file(root.join(STAGED_APP));
}

/// RAII guard for `.restore-lock` (Issue #2395, `aarch64-musl` fork/exec
/// fd-inheritance race): explicitly calls `flock(LOCK_UN)` in `Drop` BEFORE
/// closing the file descriptor, so even if a concurrent thread's `fork`+`exec`
/// briefly inherited the open file description, the exclusive lock is released
/// immediately when this guard drops.
struct RestoreLock(File);

impl Drop for RestoreLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Waits for a restore that is already running (it ends by itself within
/// about 15 minutes). The lock goes with the process that holds it. `None`
/// when it cannot be taken: an unprotected restore beats none.
fn one_at_a_time(root: &Path) -> Option<RestoreLock> {
    let path = root.join(BACKUPS).join(LOCK);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    file.lock().ok().map(|()| RestoreLock(file))
}

/// Non-blocking exclusive `.restore-lock` acquisition for `--auto-restore`
/// so two auto-restores (or a deploy restore and an auto-restore) never race.
/// Returns `Err` when another live process holds the lock or the lock path is
/// unsafe; `Ok(None)` when the backups folder does not exist yet or the
/// filesystem does not support `flock`.
fn try_one_at_a_time(root: &Path) -> Result<Option<RestoreLock>> {
    let path = root.join(BACKUPS).join(LOCK);
    let file = match OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(failure("restore lock unavailable")),
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(failure("restore lock is not a regular file"));
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(RestoreLock(file))),
        Err(std::fs::TryLockError::WouldBlock) => {
            Err(failure("another restore is already running"))
        }
        Err(std::fs::TryLockError::Error(_)) => Ok(None),
    }
}

/// Leave a good build installed and running, over a database that answers.
pub(super) fn restore(root: &Path, host: &impl Host) -> Result<Outcome> {
    let _held = one_at_a_time(root);
    restore_locked(root, host)
}

/// Inner [`restore`] called when the caller already holds `.restore-lock`
/// (avoiding same-process re-entrant `flock` deadlock).
fn restore_locked(root: &Path, host: &impl Host) -> Result<Outcome> {
    with_database(host, restore_build(root, host)?)
}

/// The failed deploy may have broken the database, not only the app. Start it
/// once when it does not answer. A running app over a dead database is an
/// error, so the phone message does not say an earlier version is running.
/// An app still starting keeps its answer: it must not be read as down.
///
/// Honest limit: the compose file and `.env` of the failed deploy stay as
/// they are; a container that starts from them is used.
fn with_database(host: &impl Host, outcome: Outcome) -> Result<Outcome> {
    if host.database_up() {
        return Ok(outcome);
    }
    eprintln!("DEPLOY_RESTORE: the database does not answer; starting it");
    host.start_database();
    for _ in 0..DATABASE_POLLS {
        if host.database_up() {
            eprintln!("DEPLOY_RESTORE: the database answers again");
            return Ok(outcome);
        }
        host.pause();
    }
    let reason = failure("the earlier build is back but the DATABASE is DOWN");
    if outcome == Outcome::Starting {
        eprintln!("{reason}");
        return Ok(outcome);
    }
    Err(reason)
}

/// Leave a good build installed, and running unless it cannot start.
fn restore_build(root: &Path, host: &impl Host) -> Result<Outcome> {
    // An unreadable state reads as "not running": the files still go back.
    let unit = host.show().unwrap_or_default();
    let running = host.exe(unit.main_pid);
    let swapped = !root.join(STAGED_APP).exists();
    let untouched = !swapped || (running.is_some() && running != identity(&root.join(APP)));
    if (unit.active == "active" || unit.booting()) && untouched {
        // The deploy failed before it restarted anything. The process is the
        // build from before it: match the disk to it and do not interrupt it.
        let count = put_back(root, &load(root, PREVIOUS)?)?;
        forget_staged(root);
        if count > 0 {
            // The process keeps running either way.
            let _ = host.systemctl(&["daemon-reload"]);
        }
        say(
            root,
            &format!(
                "DEPLOY_RESTORE: the new build never started; {count} file(s) put back, the \
                 earlier build was not interrupted ({})",
                unit.active
            ),
        );
        return Ok(if unit.active == "active" {
            Outcome::Running
        } else {
            Outcome::Starting
        });
    }
    let snapshot = match load(root, LAST_GOOD) {
        Ok(snapshot) => {
            say(
                root,
                "DEPLOY_RESTORE: putting back the last build proven healthy",
            );
            snapshot
        }
        Err(reason) => {
            say(
                root,
                &format!(
                    "{reason} (last good build); putting back the build installed before this \
                     deploy, which was NOT proven healthy"
                ),
            );
            load(root, PREVIOUS)?
        }
    };
    let count = put_back(root, &snapshot)?;
    forget_staged(root);
    say(
        root,
        &format!(
            "DEPLOY_RESTORE: {count} file(s) put back from {}",
            snapshot.directory.display()
        ),
    );
    if count == 0 && unit.active == "active" && running.is_some() {
        say(
            root,
            "DEPLOY_RESTORE: the app already runs that build; it is not restarted",
        );
        return wait_until_steady(root, host);
    }
    // Best effort: the good binary under the old unit beats no app.
    let _ = host.systemctl(&["daemon-reload"]);
    // A crash-looped unit is refused by a plain restart until this clears it.
    let _ = host.systemctl(&["reset-failed", UNIT]);
    host.systemctl(&["restart", "--no-block", UNIT])?;
    wait_until_steady(root, host)
}

fn wait_until_steady(root: &Path, host: &impl Host) -> Result<Outcome> {
    let (mut up, mut down) = (0, 0);
    let mut baseline = None;
    let mut crashed = false;
    let mut last = UnitState::default();
    for _ in 0..POLLS {
        host.pause();
        last = host.show().unwrap_or_default();
        crashed = last.restarts > *baseline.get_or_insert(last.restarts);
        (up, down) = match last.active.as_str() {
            "active" => (up + 1, 0),
            // `failed` also shows for a moment while a hung build is killed.
            "failed" => (0, down + 1),
            _ => (0, 0),
        };
        if up == STEADY_POLLS {
            say(root, "DEPLOY_RESTORE: the restored build is running");
            return Ok(Outcome::Running);
        }
        if down == STEADY_POLLS {
            break;
        }
    }
    if last.booting() && !crashed {
        say(
            root,
            "DEPLOY_RESTORE: the restored build is still starting after 10 minutes",
        );
        return Ok(Outcome::Starting);
    }
    Err(failure(
        "the restored build is installed but did not start; the app is DOWN",
    ))
}

#[cfg(test)]
mod tests {
    use super::super::deploy_backup::preserve_deployment;
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    const CONFIG_FILE: &str = "opt/tickvault/config/base.toml";
    const UNIT_FILE: &str = "etc/systemd/system/tickvault.service";
    const HOST_FILE: &str = "opt/tickvault/bin/tickvault-host";

    /// A box on disk plus a scripted systemd: `show` returns the scripted
    /// states in order and then repeats the last one.
    struct TestBox {
        root: PathBuf,
        states: RefCell<Vec<UnitState>>,
        running: Cell<Option<(u64, u64)>>,
        uptime: Cell<u64>,
        calls: RefCell<Vec<String>>,
        /// Database checks that still fail; each check uses one up.
        database_down: Cell<u32>,
    }
    impl Host for TestBox {
        fn show(&self) -> Result<UnitState> {
            let mut states = self.states.borrow_mut();
            if states.len() > 1 {
                return Ok(states.remove(0));
            }
            states.first().cloned().ok_or_else(|| failure("no systemd"))
        }
        fn systemctl(&self, args: &[&str]) -> Result<()> {
            self.calls.borrow_mut().push(args.join(" "));
            Ok(())
        }
        fn exe(&self, pid: u32) -> Option<(u64, u64)> {
            if pid == 0 { None } else { self.running.get() }
        }
        fn uptime_secs(&self) -> Option<u64> {
            Some(self.uptime.get())
        }
        fn pause(&self) {}
        fn database_up(&self) -> bool {
            let left = self.database_down.get();
            self.database_down.set(left.saturating_sub(1));
            left == 0
        }
        fn start_database(&self) {
            self.calls.borrow_mut().push("start database".to_string());
        }
    }
    impl Drop for TestBox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    fn state(active: &str, sub: &str, main_pid: u32) -> UnitState {
        UnitState {
            active: active.to_string(),
            sub: sub.to_string(),
            main_pid,
            ..UnitState::default()
        }
    }
    impl TestBox {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "tickvault-restore-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            for directory in [
                "var/lib",
                "opt/tickvault/config",
                "opt/tickvault/bin/.next",
                "etc/systemd/system",
            ] {
                fs::create_dir_all(root.join(directory)).unwrap();
            }
            let host = Self {
                root,
                states: RefCell::new(Vec::new()),
                running: Cell::new(None),
                uptime: Cell::new(100_000),
                calls: RefCell::new(Vec::new()),
                database_down: Cell::new(0),
            };
            host.write("tool", "restore tool");
            host
        }
        fn write(&self, name: &str, body: &str) {
            // Replace like the deploy's `mv`: the new inode exists before the
            // old one is freed, so the two numbers always differ.
            let temp = self.root.join(format!("{name}.new"));
            fs::write(&temp, body).unwrap();
            fs::rename(temp, self.root.join(name)).unwrap();
        }
        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.root.join(name)).unwrap()
        }
        fn install(&self, build: &str) {
            for name in [APP, HOST_FILE, CONFIG_FILE, UNIT_FILE] {
                self.write(name, build);
                // Written well before the app started.
                File::options()
                    .write(true)
                    .open(self.root.join(name))
                    .unwrap()
                    .set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000))
                    .unwrap();
            }
        }
        fn installed(&self) -> [String; 4] {
            [APP, HOST_FILE, CONFIG_FILE, UNIT_FILE].map(|name| self.read(name))
        }
        /// Start the installed build; it has been active for `secs`.
        fn run_installed(&self, secs: u64) {
            self.running.set(identity(&self.root.join(APP)));
            let mut unit = state("active", "running", 7);
            unit.active_since_secs = self.uptime.get() - secs;
            self.script(vec![unit]);
        }
        fn script(&self, states: Vec<UnitState>) {
            *self.states.borrow_mut() = states;
        }
        /// `--preserve-deploy`: snapshot, pointers, restore tool.
        fn preserve(&self) -> PathBuf {
            let owner = fs::metadata(&self.root).unwrap().uid();
            let snapshot = preserve_deployment(&self.root, owner, None).unwrap();
            arm(&self.root, &snapshot, &self.root.join("tool"), self).unwrap();
            snapshot
        }
        /// The rest of a deploy, up to the restart.
        fn swap_in(&self, build: &str) {
            self.install(build);
            let _ = fs::remove_file(self.root.join(STAGED_APP));
        }
        fn pointer(&self, name: &str) -> Option<String> {
            fs::read_to_string(self.root.join(BACKUPS).join(name)).ok()
        }
    }
    fn all(build: &str) -> [String; 4] {
        [(); 4].map(|()| build.to_string())
    }
    fn steady(active: &str, sub: &str) -> Vec<UnitState> {
        vec![state("failed", "failed", 0), state(active, sub, 9)]
    }

    #[test]
    fn test_finished_well_within_tells_success_failure_and_a_hang_apart() {
        let git = |args: &[&str]| {
            let mut c = Command::new("git");
            c.args(args).stdout(std::process::Stdio::null());
            c.stderr(std::process::Stdio::null());
            c
        };
        let long = Duration::from_secs(30);
        assert!(finished_well_within(git(&["--version"]), long));
        assert!(!finished_well_within(git(&["no-such-command"]), long));
        assert!(!finished_well_within(
            Command::new("/opt/tickvault/bin/tickvault-host"),
            Duration::ZERO
        ));
        // `git hash-object --stdin` waits for its input, which never ends here.
        let mut hang = git(&["hash-object", "--stdin"]);
        let (reader, writer) = std::io::pipe().expect("pipe");
        hang.stdin(reader);
        assert!(!finished_well_within(hang, Duration::from_millis(300)));
        drop(writer);
    }

    #[test]
    fn test_regression_failed_build_is_replaced_by_the_proven_binary_config_and_units() {
        let host = TestBox::new();
        host.install("A");
        host.run_installed(PROVEN_SECS);
        host.preserve();
        host.swap_in("B");
        host.write("opt/tickvault/bin/tv-movers", "kept: A had none");
        host.script(steady("active", "running"));
        let log = "opt/tickvault/data/logs/machine/app.2026-12-24-16";
        fs::create_dir_all(host.root.join(log).parent().unwrap()).unwrap();
        host.write(log, "");
        assert_eq!(restore(&host.root, &host), Ok(Outcome::Running));
        assert_eq!(host.installed(), all("A"));
        // What happened is kept in the app log, not only in SSM's cut output.
        let kept = host.read(log);
        assert!(kept.contains("putting back the last build proven healthy"));
        assert!(kept.contains("the restored build is running"), "{kept}");
        assert_eq!(
            *host.calls.borrow(),
            [
                "daemon-reload",
                "reset-failed tickvault",
                "restart --no-block tickvault"
            ]
        );
        // Repeatable: the snapshot survives, nothing is left to change.
        host.script(steady("active", "running"));
        assert_eq!(restore(&host.root, &host), Ok(Outcome::Running));
        assert_eq!(host.installed(), all("A"));
        assert_eq!(host.read("opt/tickvault/bin/tv-movers"), "kept: A had none");
    }

    #[test]
    fn test_regression_build_dead_after_ten_minutes_never_becomes_the_last_good() {
        let host = TestBox::new();
        host.install("A");
        host.run_installed(PROVEN_SECS);
        let good = host.preserve();
        // B was ready, died ten minutes later, and C is deployed over it.
        host.swap_in("B");
        host.run_installed(600);
        let bad = host.preserve();
        assert_ne!(good, bad);
        let name = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(host.pointer(LAST_GOOD), Some(name(&good)));
        assert_eq!(host.pointer(PREVIOUS), Some(name(&bad)));
        host.script(vec![state("failed", "failed", 0)]);
        host.preserve();
        assert_eq!(host.pointer(LAST_GOOD), Some(name(&good)));
        host.swap_in("C");
        host.script(steady("active", "running"));
        assert_eq!(restore(&host.root, &host), Ok(Outcome::Running));
        assert_eq!(host.installed(), all("A"), "neither B nor C");
    }

    /// Regression (2026-12-24): every deploy started a stopped server, so the
    /// app was never 15 minutes old when judged, and a build that had run a
    /// whole session never became the last good one.
    #[test]
    fn test_regression_a_whole_session_proves_a_build_on_a_just_started_server() {
        use session_proof::tests::{A, write_log};
        let session = [
            ("2026-12-28T08:32:00", A),
            ("2026-12-28T12:00:00", ""),
            ("2026-12-28T15:46:00", ""),
            ("2026-12-28T18:54:00", A),
        ];
        for (why, lines, installed, edited, proven) in [
            ("a whole session", &session[..], A, false, true),
            ("only the evening start", &session[3..], A, false, false),
            (
                "the session was another build's",
                &session[..],
                "B",
                false,
                false,
            ),
            (
                "config edited after the session",
                &session[..],
                A,
                true,
                false,
            ),
        ] {
            let host = TestBox::new();
            host.install(installed);
            write_log(&host.root, lines);
            if edited {
                host.write(CONFIG_FILE, "edited now");
                File::options()
                    .write(true)
                    .open(host.root.join(CONFIG_FILE))
                    .unwrap()
                    .set_modified(UNIX_EPOCH + Duration::from_secs(1_798_460_000))
                    .unwrap();
            }
            host.run_installed(70);
            host.preserve();
            assert_eq!(host.pointer(LAST_GOOD).is_some(), proven, "{why}");
        }
        // Not while the app is down, whatever it did in the session.
        let host = TestBox::new();
        host.install(A);
        write_log(&host.root, &session);
        host.script(vec![state("activating", "auto-restart", 0)]);
        host.preserve();
        assert_eq!(host.pointer(LAST_GOOD), None);
    }

    #[test]
    fn test_arm_does_not_prove_files_the_running_app_never_loaded() {
        let host = TestBox::new();
        host.install("A");
        host.run_installed(PROVEN_SECS);
        // Same bytes, but not the inode the process runs.
        host.write(APP, "A");
        host.preserve();
        assert_eq!(host.pointer(LAST_GOOD), None);
        host.install("A");
        host.run_installed(PROVEN_SECS);
        // Config edited after the app started.
        host.write(CONFIG_FILE, "edited");
        host.preserve();
        assert_eq!(host.pointer(LAST_GOOD), None);
        assert!(host.pointer(PREVIOUS).is_some());
        let tool = host.root.join(BACKUPS).join(TOOL);
        assert_eq!(fs::read(&tool).unwrap(), b"restore tool");
        assert_eq!(fs::metadata(tool).unwrap().mode() & 0o777, 0o700);
    }

    #[test]
    fn test_first_use_or_damaged_last_good_falls_back_to_the_previous_build() {
        // First use on a box whose app has just started: nothing is proven.
        let host = TestBox::new();
        host.install("A");
        host.run_installed(60);
        host.preserve();
        assert_eq!(host.pointer(LAST_GOOD), None);
        host.swap_in("B");
        host.script(steady("active", "running"));
        assert_eq!(restore(&host.root, &host), Ok(Outcome::Running));
        assert_eq!(host.installed(), all("A"));
        // A damaged last good snapshot is refused, not installed.
        host.run_installed(PROVEN_SECS);
        let good = host.preserve();
        fs::write(good.join("files").join(APP), "torn").unwrap();
        host.swap_in("P");
        host.run_installed(60);
        host.preserve();
        host.swap_in("Q");
        host.script(steady("active", "running"));
        assert_eq!(restore(&host.root, &host), Ok(Outcome::Running));
        assert_eq!(host.installed(), all("P"));
        // No snapshot at all: refused, and the box is left as it is.
        let empty = TestBox::new();
        empty.install("A");
        empty.script(vec![state("failed", "failed", 0)]);
        assert!(restore(&empty.root, &empty).is_err());
        assert_eq!(empty.installed(), all("A"));
        assert!(empty.calls.borrow().is_empty());
    }

    #[test]
    fn test_regression_deploy_failing_before_the_restart_leaves_the_running_app_alone() {
        // B runs but is too young to be proven; the last good one is A.
        for half_swapped in [false, true] {
            for (active, sub, outcome) in [
                ("active", "running", Outcome::Running),
                ("activating", "start", Outcome::Starting),
            ] {
                let host = TestBox::new();
                host.install("A");
                host.run_installed(PROVEN_SECS);
                host.preserve();
                host.install("B");
                host.run_installed(60);
                host.preserve();
                host.write(STAGED_APP, "C");
                host.write(CONFIG_FILE, "C");
                if half_swapped {
                    // `mv` done, then `install` of the host copy tore it.
                    fs::rename(host.root.join(STAGED_APP), host.root.join(APP)).unwrap();
                    host.write(HOST_FILE, "to");
                }
                host.script(vec![state(active, sub, 7)]);
                assert_eq!(restore(&host.root, &host), Ok(outcome));
                assert_eq!(host.installed(), all("B"), "half_swapped={half_swapped}");
                assert_eq!(*host.calls.borrow(), ["daemon-reload"], "no restart");
            }
        }
    }

    #[test]
    fn test_regression_second_run_never_puts_the_crash_looping_build_back() {
        // A is proven. P replaced it and crash-loops. C fails before its swap.
        let host = TestBox::new();
        host.install("A");
        host.run_installed(PROVEN_SECS);
        host.preserve();
        host.swap_in("P");
        host.script(vec![state("activating", "auto-restart", 0)]);
        host.preserve();
        host.write(STAGED_APP, "C");
        host.script(steady("active", "running"));
        assert_eq!(restore(&host.root, &host), Ok(Outcome::Running));
        assert_eq!(host.installed(), all("A"));
        // A runs now. A second run must not read it as "the build from before
        // the deploy" and put P's files under it for the next boot.
        host.run_installed(60);
        let calls = host.calls.borrow().len();
        assert_eq!(restore(&host.root, &host), Ok(Outcome::Running));
        assert_eq!(host.installed(), all("A"));
        assert_eq!(host.calls.borrow().len(), calls, "A is not interrupted");
    }

    #[test]
    fn test_restored_config_keeps_its_time_so_the_build_can_still_be_proven() {
        let host = TestBox::new();
        host.install("A");
        host.run_installed(PROVEN_SECS);
        host.preserve();
        host.write(STAGED_APP, "B");
        host.write(CONFIG_FILE, "B");
        assert_eq!(restore(&host.root, &host), Ok(Outcome::Running));
        fs::remove_file(host.root.join(BACKUPS).join(LAST_GOOD)).unwrap();
        host.preserve();
        assert!(host.pointer(LAST_GOOD).is_some());
    }

    #[test]
    fn test_restore_that_cannot_stage_changes_nothing() {
        let host = TestBox::new();
        host.install("A");
        host.run_installed(PROVEN_SECS);
        host.preserve();
        host.swap_in("B");
        // The last file in order cannot be written; the unit and the binaries
        // were staged before it and must not have been put in place.
        fs::remove_file(host.root.join(CONFIG_FILE)).unwrap();
        fs::remove_dir(host.root.join("opt/tickvault/config")).unwrap();
        host.script(vec![state("failed", "failed", 0)]);
        assert!(restore(&host.root, &host).is_err());
        for name in [APP, HOST_FILE, UNIT_FILE] {
            assert_eq!(host.read(name), "B", "{name}");
        }
        for directory in ["opt/tickvault/bin", "etc/systemd/system"] {
            assert!(
                fs::read_dir(host.root.join(directory))
                    .unwrap()
                    .all(|entry| !entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .ends_with(".restore"))
            );
        }
        assert!(host.calls.borrow().is_empty());
    }

    #[test]
    fn test_restored_build_that_fails_or_loops_is_reported_down() {
        let looping = |restarts| UnitState {
            restarts,
            ..state("activating", "start", 9)
        };
        let boot = |last: Vec<UnitState>| {
            let host = TestBox::new();
            host.install("A");
            host.run_installed(PROVEN_SECS);
            host.preserve();
            host.swap_in("B");
            host.script([vec![state("failed", "failed", 0)], last].concat());
            let result = restore(&host.root, &host);
            assert_eq!(host.installed(), all("A"), "the good build stays installed");
            result
        };
        assert!(
            boot(vec![state("failed", "failed", 0)])
                .unwrap_err()
                .contains("DOWN")
        );
        assert!(boot(vec![looping(0), looping(3)]).is_err());
        assert!(boot(vec![state("activating", "auto-restart", 0)]).is_err());
        assert_eq!(boot(vec![looping(0)]), Ok(Outcome::Starting));
        // Killing a hung build shows `failed` for a moment; not an answer.
        assert_eq!(
            boot(vec![
                state("deactivating", "stop-sigterm", 9),
                state("failed", "failed", 0),
                state("activating", "start", 9),
                state("active", "running", 9),
            ]),
            Ok(Outcome::Running)
        );
    }

    impl TestBox {
        /// The newest deploy began `secs` ago.
        fn deploy_began(&self, secs: u64) {
            File::options()
                .write(true)
                .open(self.root.join(BACKUPS).join(PREVIOUS))
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(secs))
                .unwrap();
        }
        /// A is proven, B replaced it and crash-looped into the start limit.
        fn crash_looped(began: u64) -> Self {
            let host = Self::new();
            host.install("A");
            host.run_installed(PROVEN_SECS);
            host.preserve();
            host.swap_in("B");
            host.deploy_began(began);
            host.script(vec![start_limit()]);
            host
        }
    }
    /// What systemd shows after five crashes: the result is the crash's, and
    /// the unit failed three seconds (`RestartSec`) after the process ended.
    fn start_limit() -> UnitState {
        UnitState {
            result: "exit-code".to_string(),
            restarts: 5,
            main_exited_us: 900_000_000,
            inactive_since_us: 903_000_000,
            unit_file: "enabled".to_string(),
            ..state("failed", "failed", 0)
        }
    }

    #[test]
    fn test_auto_restore_replaces_a_build_that_crash_loops_after_its_deploy_ended() {
        let host = TestBox::crash_looped(3_600);
        host.script(vec![
            start_limit(),
            start_limit(),
            state("activating", "start", 9),
            state("active", "running", 9),
        ]);
        assert_eq!(auto_restore(&host.root, &host), Ok(Some(Outcome::Running)));
        assert_eq!(host.installed(), all("A"));
        assert!(
            host.calls
                .borrow()
                .contains(&"restart --no-block tickvault".to_string())
        );
        // A crash-loops too: it is already the last good build, so nothing
        // more is tried and the answer says the app is down.
        host.script(vec![start_limit()]);
        let calls = host.calls.borrow().len();
        let answer = auto_restore(&host.root, &host).unwrap_err();
        assert!(answer.contains("already the last good build"), "{answer}");
        assert_eq!(host.calls.borrow().len(), calls);
    }

    #[test]
    fn test_auto_restore_leaves_a_running_deploy_and_an_ordinary_stop_alone() {
        // The deploy that began ten minutes ago restores by itself: this one
        // waits until the app is no longer held down, and touches nothing.
        let host = TestBox::crash_looped(600);
        host.script(vec![
            start_limit(),
            start_limit(),
            state("activating", "start", 9),
        ]);
        assert_eq!(auto_restore(&host.root, &host), Ok(None));
        assert_eq!(host.installed(), all("B"));
        // A stop that had to be killed also makes the unit `failed`, at the
        // moment the process ended, even after restarts earlier that day.
        let host = TestBox::crash_looped(3_600);
        for result in ["timeout", "signal", "exit-code", ""] {
            host.script(vec![UnitState {
                result: result.to_string(),
                inactive_since_us: 900_010_000,
                ..start_limit()
            }]);
            assert_eq!(auto_restore(&host.root, &host), Ok(None), "{result:?}");
        }
        // The kill switch: a person switched the app off, before or while
        // this waits for a deploy.
        let off = || UnitState {
            unit_file: "disabled".to_string(),
            ..start_limit()
        };
        host.script(vec![off()]);
        assert_eq!(auto_restore(&host.root, &host), Ok(None));
        let waiting = TestBox::crash_looped(600);
        waiting.script(vec![start_limit(), start_limit(), off()]);
        assert_eq!(auto_restore(&waiting.root, &waiting), Ok(None));
        assert_eq!(waiting.installed(), all("B"));
        assert!(waiting.calls.borrow().is_empty());
        // systemd gives no answer.
        host.script(vec![]);
        assert!(auto_restore(&host.root, &host).is_err());
        assert_eq!(host.installed(), all("B"));
        assert!(host.calls.borrow().is_empty());
    }

    #[test]
    fn test_auto_restore_needs_a_last_good_build_and_an_unproven_installed_one() {
        use session_proof::tests::{A, write_log};
        // The installed build ran a whole session: it is not what is wrong.
        let host = TestBox::crash_looped(3_600);
        host.write(APP, A);
        write_log(
            &host.root,
            &[
                ("2026-12-28T08:32:00", A),
                ("2026-12-28T12:00:00", ""),
                ("2026-12-28T15:46:00", ""),
            ],
        );
        let answer = auto_restore(&host.root, &host).unwrap_err();
        assert!(answer.contains("ran a whole session"), "{answer}");
        assert_eq!(host.read(APP), A);
        // The next day it crash-loops inside the session: still that build.
        write_log(
            &host.root,
            &[("2026-12-29T08:31:00", A), ("2026-12-29T10:00:00", "")],
        );
        host.script(vec![start_limit()]);
        let answer = auto_restore(&host.root, &host).unwrap_err();
        assert!(answer.contains("ran a whole session"), "{answer}");
        assert_eq!(host.read(APP), A);
        // Nothing was ever proven: the build before it is not put back.
        let host = TestBox::crash_looped(3_600);
        fs::remove_file(host.root.join(BACKUPS).join(LAST_GOOD)).unwrap();
        assert!(auto_restore(&host.root, &host).is_err());
        assert_eq!(host.installed(), all("B"));
        assert!(host.calls.borrow().is_empty());
    }

    /// Until 2026-12-24 an app held down by its start limit, on a build that
    /// was not replaced, waited for a GitHub schedule that ran hours late.
    #[test]
    fn test_regression_restore_or_start_again_starts_a_crash_looped_app_a_few_times_a_day() {
        let started = ["reset-failed tickvault", "start --no-block tickvault"];
        // Nothing to put back: the build is already the last good one.
        let looped = || {
            let host = TestBox::crash_looped(3_600);
            fs::remove_file(host.root.join(BACKUPS).join(LAST_GOOD)).unwrap();
            host
        };
        let host = looped();
        let mut starts = 0;
        while restore_or_start_again(&host.root, &host).is_ok() {
            starts += 1;
            assert!(starts <= 20, "no daily limit");
            assert_eq!(*host.calls.borrow(), started);
            host.calls.borrow_mut().clear();
        }
        assert_eq!(starts, 8, "started on the server itself, and not for ever");
        assert!(host.calls.borrow().is_empty());
        assert_eq!(host.installed(), all("B"), "no file changes");
        // The next day it may again: a record of another day does not count.
        host.write(&format!("{BACKUPS}/STARTS"), "1 8");
        assert_eq!(restore_or_start_again(&host.root, &host), Ok(()));
        assert_eq!(*host.calls.borrow(), started);

        // Switched off, stopped, or already started while this waited: exits cleanly (Ok).
        for later in [
            UnitState {
                unit_file: "disabled".to_string(),
                ..start_limit()
            },
            state("inactive", "dead", 0),
            state("active", "running", 9),
        ] {
            let host = looped();
            host.script(vec![start_limit(), later.clone()]);
            assert_eq!(restore_or_start_again(&host.root, &host), Ok(()));
            assert!(host.calls.borrow().is_empty(), "{later:?}");
        }
        // Nothing wrong, or a build that was put back: no extra start.
        let host = TestBox::crash_looped(3_600);
        host.script(vec![state("inactive", "dead", 0)]);
        assert_eq!(restore_or_start_again(&host.root, &host), Ok(()));
        assert!(host.calls.borrow().is_empty());
    }

    /// Two restores at once (the deploy's and the crash loop's) would mix the
    /// files of two builds.
    #[test]
    fn test_one_at_a_time_makes_a_second_restore_wait() {
        let host = TestBox::crash_looped(3_600);
        let held = one_at_a_time(&host.root).expect("the lock");
        // Issue #2395 (aarch64-musl): simulate a parallel child process that
        // briefly inherited the open file description across fork+exec. Drop
        // must explicitly call `flock(LOCK_UN)` before closing its fd so the
        // inherited duplicate cannot keep `.restore-lock` held past `drop(held)`.
        let inherited = held.0.try_clone().expect("duplicate lock fd");
        let path = host.root.join(BACKUPS).join(LOCK);
        let second = File::options().write(true).open(&path).unwrap();
        assert!(second.try_lock().is_err());
        drop(held);
        assert!(
            second.try_lock().is_ok(),
            "RestoreLock::drop must unlock explicitly even while an inherited fd is open"
        );
        drop(inherited);
        // No folder to put it in: the restore goes on without it.
        let empty = TestBox::new();
        assert!(one_at_a_time(&empty.root).is_none());
    }

    /// The new build broke the database: the earlier app is up, and that is
    /// not "running" until the database answers.
    #[test]
    fn test_restore_does_not_call_an_app_over_a_dead_database_running() {
        for (down, answer) in [
            (0, Some(Outcome::Running)),
            // Fails the check, then the start brings it up a few polls later.
            (4, Some(Outcome::Running)),
            // The start fails too.
            (u32::MAX, None),
        ] {
            let host = TestBox::new();
            host.install("A");
            host.run_installed(PROVEN_SECS);
            host.preserve();
            host.swap_in("B");
            host.script(steady("active", "running"));
            host.database_down.set(down);
            let result = restore(&host.root, &host);
            match answer {
                Some(outcome) => assert_eq!(result, Ok(outcome)),
                None => assert!(result.unwrap_err().contains("DATABASE is DOWN")),
            }
            assert_eq!(host.installed(), all("A"), "the app is put back either way");
            let starts = host
                .calls
                .borrow()
                .iter()
                .filter(|c| *c == "start database")
                .count();
            assert_eq!(starts, usize::from(down > 0), "started once at most");
        }
        // Still starting stays "still starting", so nothing stops it.
        let host = TestBox::new();
        host.database_down.set(u32::MAX);
        assert_eq!(
            with_database(&host, Outcome::Starting),
            Ok(Outcome::Starting)
        );
    }

    #[test]
    fn test_answers_needs_a_200_from_the_database() {
        for (reply, up) in [
            ("HTTP/1.1 200 OK\r\n\r\n", true),
            ("HTTP/1.1 500 Internal\r\n\r\n", false),
        ] {
            let server = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = server.local_addr().unwrap();
            let served = std::thread::spawn(move || {
                let (mut stream, _) = server.accept().unwrap();
                let mut request = [0_u8; 512];
                let _ = stream.read(&mut request).unwrap();
                stream.write_all(reply.as_bytes()).unwrap();
            });
            assert_eq!(answers(address).unwrap(), up);
            served.join().unwrap();
        }
        // Nobody listens any more.
        let closed = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        assert!(answers(address).is_err());
    }

    #[test]
    fn test_exit_code_and_unit_state_parse() {
        assert_eq!(Outcome::Running.exit_code(), 87);
        assert_eq!(Outcome::Starting.exit_code(), 88);
        let unit = UnitState::parse(
            "ActiveState=activating\nSubState=auto-restart\nMainPID=0\nNRestarts=4\n\
             ActiveEnterTimestampMonotonic=1234567890\nResult=exit-code\nUnitFileState=enabled\n\
             InactiveEnterTimestampMonotonic=1240000000\n\
             ExecMainExitTimestampMonotonic=1237000000\nOther=x\n",
        );
        assert_eq!((&*unit.result, &*unit.unit_file), ("exit-code", "enabled"));
        assert_eq!(unit.inactive_since_us - unit.main_exited_us, 3_000_000);
        assert_eq!(unit.restarts, 4);
        assert_eq!(unit.active_since_secs, 1_234);
        assert!(!unit.booting());
        assert!(state("activating", "start-pre", 0).booting());
        assert_eq!(UnitState::parse("garbage"), UnitState::default());
        for (name, wanted) in [
            (APP, true),
            (CONFIG_FILE, true),
            (UNIT_FILE, true),
            ("opt/tickvault/repo/deploy/docker/.env", false),
            ("etc/systemd/system/tickvault.service.d/x.conf", false),
        ] {
            assert_eq!(belongs_to_build(name), wanted, "{name}");
        }
    }

    #[test]
    fn test_wave42_stage_copies_privately_without_mutating_backup_inode_or_following_symlinks() {
        let host = TestBox::new();
        let src = host.root.join("backup-bin");
        fs::write(&src, b"binary-bytes").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o600)).unwrap();
        let src_meta_before = fs::metadata(&src).unwrap();

        let temp = host.root.join(".tickvault.restore");
        let row = Row {
            name: APP.to_string(),
            mode: 0o755,
            uid: src_meta_before.uid(),
            gid: src_meta_before.gid(),
            modified: (1_700_000_000, 0),
        };
        stage(&src, &temp, &row).expect("stage succeeds via private copy");
        let temp_meta = fs::metadata(&temp).unwrap();
        let src_meta_after = fs::metadata(&src).unwrap();
        assert_ne!(
            temp_meta.ino(),
            src_meta_after.ino(),
            "staged binary must be a separate private inode, not a hard-link to backup"
        );
        assert_eq!(src_meta_after.nlink(), 1);
        assert_eq!(
            src_meta_after.mode() & 0o777,
            0o600,
            "backup snapshot inode permissions must stay 0600 untouched"
        );
        assert_eq!(temp_meta.mode() & 0o777, 0o755);

        // `copy_private` refuses to follow an existing symlink at `temp`.
        let victim = host.root.join("victim");
        fs::write(&victim, b"keep").unwrap();
        let link = host.root.join(".symlink.restore");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(copy_private(&src, &link).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
    }

    #[test]
    fn test_wave42_stage_hard_link_fallback_restores_mode_and_refuses_extra_links() {
        let host = TestBox::new();
        let src = host.root.join("backup-bin-enospc");
        fs::write(&src, b"binary-bytes").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o600)).unwrap();
        let src_meta_before = fs::metadata(&src).unwrap();

        let temp = host.root.join(".tickvault.enospc.restore");
        let row = Row {
            name: APP.to_string(),
            mode: 0o755,
            uid: src_meta_before.uid(),
            gid: src_meta_before.gid(),
            modified: (1_700_000_000, 0),
        };
        let enospc = |_: &Path, _: &Path| {
            Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "no space left on device",
            ))
        };
        stage_with(&src, &temp, &row, enospc).expect("hard-link fallback must succeed on ENOSPC");
        let temp_meta = fs::metadata(&temp).unwrap();
        assert_eq!(
            temp_meta.ino(),
            src_meta_before.ino(),
            "ENOSPC fallback must hard-link the snapshot inode"
        );
        assert_eq!(temp_meta.nlink(), 2);
        assert_eq!(
            temp_meta.mode() & 0o777,
            0o755,
            "hard-link fallback must restore executable row.mode instead of leaving 0600"
        );
        assert_eq!(temp_meta.mtime(), 1_700_000_000);

        // An unexpected extra link on `source` (`nlink == 2` before hard-link) must be refused.
        let src2 = host.root.join("backup-bin-linked");
        fs::write(&src2, b"binary-bytes").unwrap();
        fs::set_permissions(&src2, fs::Permissions::from_mode(0o600)).unwrap();
        let attacker_src_link = host.root.join("attacker-src-link");
        fs::hard_link(&src2, &attacker_src_link).unwrap();
        let temp2 = host.root.join(".tickvault.linked.restore");
        assert!(stage_with(&src2, &temp2, &row, enospc).is_err());
        assert_eq!(fs::metadata(&src2).unwrap().mode() & 0o777, 0o600);
        assert!(!temp2.exists());

        // An unexpected extra link created on a private copy (`nlink > 1`) must also be refused.
        let src3 = host.root.join("backup-bin-copy-race");
        fs::write(&src3, b"binary-bytes").unwrap();
        fs::set_permissions(&src3, fs::Permissions::from_mode(0o600)).unwrap();
        let temp3 = host.root.join(".tickvault.race.restore");
        let attacker_copy_link = host.root.join("attacker-copy-link");
        let raced_copy = |s: &Path, t: &Path| {
            let f = copy_private(s, t)?;
            fs::hard_link(t, &attacker_copy_link)?;
            Ok(f)
        };
        assert!(stage_with(&src3, &temp3, &row, raced_copy).is_err());
        assert_eq!(
            fs::metadata(&attacker_copy_link).unwrap().mode() & 0o777,
            0o600
        );
        assert!(!temp3.exists());

        // A symlink as `source` must be refused on the hard-link fallback path too.
        let sym_src = host.root.join("backup-symlink");
        std::os::unix::fs::symlink(&src3, &sym_src).unwrap();
        let temp4 = host.root.join(".tickvault.sym.restore");
        assert!(stage_with(&sym_src, &temp4, &row, enospc).is_err());
        assert!(!temp4.exists());
    }

    #[test]
    fn test_wave45_crossverify_coverage_lift_and_smoke_test_bounded_restore() {
        // 1. Rust-native bounded child output runner (no external timeout binary).
        let mut ok_cmd = Command::new("git");
        ok_cmd.arg("--version");
        let ver = run_output_bounded(ok_cmd, Duration::from_secs(10), 1024).expect("git version");
        assert!(String::from_utf8_lossy(&ver).contains("git version"));

        // Oversize output refused.
        let mut small_cap = Command::new("git");
        small_cap.arg("--version");
        let cap_err = run_output_bounded(small_cap, Duration::from_secs(10), 4)
            .expect_err("oversize output must be refused");
        assert!(cap_err.contains("output refused"), "{cap_err}");

        // Hanging child killed via process group on deadline.
        let mut hang = Command::new("git");
        hang.args(["hash-object", "--stdin"]);
        let (reader, writer) = std::io::pipe().expect("pipe");
        hang.stdin(reader);
        let timeout_err = run_output_bounded(hang, Duration::from_millis(200), 1024)
            .expect_err("hanging child must time out");
        assert!(timeout_err.contains("timed out"), "{timeout_err}");
        drop(writer);

        // 2. Manifest path traversal and symlink rejection.
        assert!(is_safe_manifest_path(APP));
        for bad in [
            "",
            "/etc/passwd",
            "../etc/passwd",
            "opt/tickvault/bin/../../etc/shadow",
            "opt/./tickvault/bin/tickvault",
            "opt/tickvault\0/bin/tickvault",
        ] {
            assert!(!is_safe_manifest_path(bad), "{bad} must be rejected");
            let entry = serde_json::json!({
                "path": bad,
                "present": true,
                "mode": 0o755,
                "uid": 0,
                "gid": 0,
                "mtime_secs": 1_700_000_000,
                "mtime_nanos": 0
            });
            assert!(row(&entry).is_none(), "row() must reject {bad}");
        }

        // Snapshot file replaced with a symlink is refused by load().
        let host = TestBox::new();
        host.install("A");
        host.run_installed(PROVEN_SECS);
        let snap = host.preserve();
        let snap_app = snap.join("files").join(APP);
        let decoy = host.root.join("decoy");
        fs::write(&decoy, b"A").unwrap();
        fs::remove_file(&snap_app).unwrap();
        std::os::unix::fs::symlink(&decoy, &snap_app).unwrap();
        assert!(load(&host.root, PREVIOUS).is_err());

        // 3. Multi-chunk streaming copy_private + files_equal_nofollow.
        let big_src = host.root.join("big-src");
        let big_dst = host.root.join("big-dst");
        let payload: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
        fs::write(&big_src, &payload).unwrap();
        let _copied = copy_private(&big_src, &big_dst).expect("streaming copy");
        assert!(files_equal_nofollow(&big_src, &big_dst).unwrap());
        let sym_dst = host.root.join("big-sym");
        std::os::unix::fs::symlink(&big_dst, &sym_dst).unwrap();
        assert!(files_equal_nofollow(&big_src, &sym_dst).is_err());

        // 4. auto_restore enforces .restore-lock against concurrent restore.
        let locked_host = TestBox::crash_looped(3_600);
        let held = one_at_a_time(&locked_host.root).expect("acquire lock");
        let err_auto = auto_restore(&locked_host.root, &locked_host)
            .expect_err("concurrent auto_restore must fail closed");
        assert!(err_auto.contains("already running"), "{err_auto}");
        let err_or = restore_or_start_again(&locked_host.root, &locked_host)
            .expect_err("concurrent restore_or_start_again must fail closed");
        assert!(err_or.contains("already running"), "{err_or}");
        assert!(locked_host.calls.borrow().is_empty());
        drop(held);

        // 5. auto_restore recomputes fresh ist_day() after the 5-minute wait (midnight rollover).
        let roll_host = TestBox::crash_looped(3_600);
        fs::remove_file(roll_host.root.join(BACKUPS).join(LAST_GOOD)).unwrap();
        roll_host.write(&format!("{BACKUPS}/STARTS"), "20000 7");
        let calls = Cell::new(0_u32);
        let started = auto_restore::start_again_with_clock(&roll_host.root, &roll_host, || {
            let n = calls.get();
            calls.set(n + 1);
            if n == 0 { 20_000 } else { 20_001 }
        })
        .expect("start_again_with_clock");
        assert_eq!(started, auto_restore::StartAgainOutcome::Started);
        assert_eq!(
            roll_host.read(&format!("{BACKUPS}/STARTS")),
            "20001 1",
            "post-wait ist_day() rollover must reset counter on the new IST day"
        );

        // 6. Crossverify & coverage-report 32 MiB cap parity constants.
        assert_eq!(
            tickvault_app::dhan_live_crossverify::XVERIFY_LIVE_MAX_BODY_BYTES,
            32 * 1024 * 1024
        );
        assert_eq!(
            tickvault_app::coverage_report_boot::COVERAGE_QUERY_MAX_BODY_BYTES,
            32 * 1024 * 1024
        );
        assert_eq!(
            tickvault_app::coverage_report_boot::SPOT_LIST_MAX_BYTES,
            32 * 1024 * 1024
        );
    }

    #[test]
    fn test_wave56_arm_reports_restore_tool_io_cause_on_oversized_or_missing_tool() {
        let host = TestBox::crash_looped(3_600);
        let owner = fs::metadata(&host.root).unwrap().uid();
        let snapshot = preserve_deployment(&host.root, owner, None).unwrap();

        // 1. Missing tool path surfaces underlying IO error (not bare opaque text).
        let missing = host.root.join("no-such-tool");
        let err_missing =
            arm(&host.root, &snapshot, &missing, &host).expect_err("missing tool must fail arm");
        assert!(
            err_missing.starts_with("DEPLOY_RESTORE: restore tool unreadable: "),
            "{err_missing}"
        );

        // 2. Oversized tool (> COPY_MAX_BYTES sparse file) surfaces exact size-cap cause.
        let oversized = host.root.join("oversized-tool");
        fs::File::create(&oversized)
            .unwrap()
            .set_len(COPY_MAX_BYTES + 1)
            .unwrap();
        let err_big = arm(&host.root, &snapshot, &oversized, &host)
            .expect_err("oversized tool must fail arm");
        assert!(
            err_big.contains("DEPLOY_RESTORE: restore tool unreadable:")
                && err_big.contains("file exceeds size cap"),
            "{err_big}"
        );
    }

    #[test]
    fn test_wave57_auto_restore_young_deploy_wait_does_not_block_deploy_restore() {
        // Crash loop right after a deploy (age = 0s < INSTALL_SECS): while
        // `restore_or_start_again` is paused waiting for the deploy to act,
        // `.restore-lock` MUST remain unlocked so `--restore-deploy` can
        // acquire it immediately without a 60-minute AB-BA deadlock.
        struct DeployRestoresDuringPause {
            inner: TestBox,
            checked_lock: Cell<bool>,
        }
        impl Host for DeployRestoresDuringPause {
            fn show(&self) -> Result<UnitState> {
                self.inner.show()
            }
            fn exe(&self, pid: u32) -> Option<(u64, u64)> {
                self.inner.exe(pid)
            }
            fn uptime_secs(&self) -> Option<u64> {
                self.inner.uptime_secs()
            }
            fn systemctl(&self, args: &[&str]) -> Result<()> {
                self.inner.systemctl(args)
            }
            fn database_up(&self) -> bool {
                self.inner.database_up()
            }
            fn start_database(&self) {
                self.inner.start_database();
            }
            fn pause(&self) {
                // Prove `.restore-lock` is NOT held while waiting out a young deploy.
                let lock = try_one_at_a_time(&self.inner.root).expect(
                    "deploy restore must not be blocked by auto_restore's young-deploy wait",
                );
                assert!(lock.is_some(), "expected real flock on .restore-lock");
                drop(lock);
                self.checked_lock.set(true);
                // Simulate the deploy's own `--restore-deploy` bringing the app back.
                self.inner.script(vec![state("active", "running", 900)]);
            }
        }

        let host = DeployRestoresDuringPause {
            inner: TestBox::crash_looped(0),
            checked_lock: Cell::new(false),
        };
        restore_or_start_again(&host.inner.root, &host)
            .expect("auto_restore exits cleanly once deploy restores app");
        assert!(
            host.checked_lock.get(),
            "test must have exercised the young-deploy pause loop"
        );
        assert!(
            host.inner.calls.borrow().is_empty(),
            "auto_restore must not invoke systemctl when deploy restored the app"
        );
    }

    #[test]
    fn test_wave58_start_again_releases_lock_during_wait_and_reacquires_for_start() {
        // When `auto_restore_locked` cannot replace the build and falls through
        // to `start_again`, `.restore-lock` MUST be dropped before the 300s
        // `START_WAIT_POLLS` pause loop so manual/CI `--restore-deploy` is
        // never blocked for 5 minutes, and MUST be re-acquired around the
        // post-wait re-check and `systemctl start`.
        struct LockProbingHost {
            inner: TestBox,
            pauses_observed: Cell<u32>,
            lock_held_at_start: Cell<bool>,
        }
        impl Host for LockProbingHost {
            fn show(&self) -> Result<UnitState> {
                self.inner.show()
            }
            fn exe(&self, pid: u32) -> Option<(u64, u64)> {
                self.inner.exe(pid)
            }
            fn uptime_secs(&self) -> Option<u64> {
                self.inner.uptime_secs()
            }
            fn systemctl(&self, args: &[&str]) -> Result<()> {
                // During `systemctl`, `.restore-lock` MUST be held again.
                assert!(
                    try_one_at_a_time(&self.inner.root).is_err(),
                    "expected .restore-lock to be re-acquired before systemctl {args:?}"
                );
                self.lock_held_at_start.set(true);
                self.inner.systemctl(args)
            }
            fn database_up(&self) -> bool {
                self.inner.database_up()
            }
            fn start_database(&self) {
                self.inner.start_database();
            }
            fn pause(&self) {
                // During every poll of the 300s wait, `.restore-lock` MUST be free.
                let lock = try_one_at_a_time(&self.inner.root).expect(
                    "manual/CI --restore-deploy must not be blocked during START_WAIT_POLLS",
                );
                assert!(lock.is_some(), "expected real flock on .restore-lock");
                drop(lock);
                self.pauses_observed.set(self.pauses_observed.get() + 1);
            }
        }

        let inner = TestBox::crash_looped(3_600);
        // Remove LAST_GOOD so auto_restore_locked fails and falls through to start_again.
        fs::remove_file(inner.root.join(BACKUPS).join(LAST_GOOD)).unwrap();
        let host = LockProbingHost {
            inner,
            pauses_observed: Cell::new(0),
            lock_held_at_start: Cell::new(false),
        };
        restore_or_start_again(&host.inner.root, &host)
            .expect("restore_or_start_again should start the app after unlocked wait");
        assert_eq!(host.pauses_observed.get(), 60);
        assert!(host.lock_held_at_start.get());
        assert_eq!(
            *host.inner.calls.borrow(),
            ["reset-failed tickvault", "start --no-block tickvault"]
        );
        // Lock is released once `restore_or_start_again` returns.
        assert!(try_one_at_a_time(&host.inner.root).is_ok());
    }

    #[test]
    fn test_wave58_start_again_self_recovery_and_new_deploy_during_wait_return_ok() {
        // 1. Unit self-recovers (`active/running`) during the 300s wait -> Ok(()), no systemctl.
        let recovered = TestBox::crash_looped(3_600);
        fs::remove_file(recovered.root.join(BACKUPS).join(LAST_GOOD)).unwrap();
        recovered.script(vec![start_limit(), state("active", "running", 120)]);
        assert_eq!(restore_or_start_again(&recovered.root, &recovered), Ok(()));
        assert!(recovered.calls.borrow().is_empty());

        // 2. A fresh deploy starts (touches PREVIOUS so age < INSTALL_SECS) during the wait -> Ok(()), no systemctl.
        struct NewDeployDuringWait {
            inner: TestBox,
            touched: Cell<bool>,
        }
        impl Host for NewDeployDuringWait {
            fn show(&self) -> Result<UnitState> {
                self.inner.show()
            }
            fn exe(&self, pid: u32) -> Option<(u64, u64)> {
                self.inner.exe(pid)
            }
            fn uptime_secs(&self) -> Option<u64> {
                self.inner.uptime_secs()
            }
            fn systemctl(&self, args: &[&str]) -> Result<()> {
                self.inner.systemctl(args)
            }
            fn database_up(&self) -> bool {
                self.inner.database_up()
            }
            fn start_database(&self) {
                self.inner.start_database();
            }
            fn pause(&self) {
                if !self.touched.get() {
                    self.touched.set(true);
                    let prev = self.inner.root.join(BACKUPS).join(PREVIOUS);
                    fs::write(&prev, b"fresh-deploy").unwrap();
                }
            }
        }
        let inner = TestBox::crash_looped(3_600);
        fs::remove_file(inner.root.join(BACKUPS).join(LAST_GOOD)).unwrap();
        let host = NewDeployDuringWait {
            inner,
            touched: Cell::new(false),
        };
        assert_eq!(
            restore_or_start_again(&host.inner.root, &host),
            Ok(()),
            "new deploy started during wait must return Ok(())"
        );
        assert!(host.touched.get());
        assert!(host.inner.calls.borrow().is_empty());
    }
}
