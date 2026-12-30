//! `tickvault host-tuning <bbr|verify|apply>`: the per-boot host tuning that
//! used to be two shell scripts and an inline `/bin/sh -c` (audit-plan D6b).
//!
//! `deploy/systemd/tickvault-host-tuning.service` runs these as root, ordered
//! before `tickvault.service`, on every boot and on every deploy:
//!
//! 1. `bbr` (was the unit's `/bin/sh -c 'modprobe tcp_bbr && …'`): load the
//!    BBR module and, only if that worked, write the sysctl and modules-load
//!    drop-ins. Writing the sysctl value without the module would make
//!    `sysctl --system` fail wholesale and strip the receive buffers with it.
//! 2. `verify` (was `deploy/aws/sysctl/verify-net-tuning.sh`): check every
//!    load-bearing value of `99-tickvault-net.conf` actually landed, write the
//!    verdict to `/opt/tickvault/net-tuning.status`, exit 1 when anything is
//!    missing or below target. Reports, never halts the box.
//! 3. `apply` (was `deploy/aws/host-tuning/apply-host-tuning.sh`): transparent
//!    hugepages to `madvise`, the clock-discipline check, NIC IRQ steering, the
//!    one-day NIC receive-coalescing trial (`host_tuning/nic_rx.rs`, 2026-11-13), and
//!    the two systemd drop-ins that keep the app's CPU and memory limits
//!    satisfiable on a smaller host. Always exits 0.
//! 4. `fs-recover [force]` is not a boot step: `emergency-fs-recover.yml` runs it
//!    by hand on a box whose disk is full (`host_tuning/fs_recover.rs`).
//!
//! The behaviour is the scripts', check for check and message for message.
//! Three deliberate differences, each in the safe direction:
//!
//! - `verify` reads `/proc/sys` directly instead of running `sysctl -n` (the
//!   same file the `sysctl` binary reads), and a value that is present but not
//!   an integer now counts as UNREADABLE. The script's `[ "$got" -lt … ]`
//!   errored on such a value and fell through to "ok".
//! - The verdict line carries the journald priority prefix `<3>` (error) when
//!   tuning is NOT applied, instead of a separate `logger -p daemon.err` call.
//!   The unit's `StandardOutput=journal` turns the prefix into the priority.
//! - The default-route interface is read from `/proc/net/route` instead of
//!   `ip -o route show default`; the core count comes from
//!   `std::thread::available_parallelism` instead of `nproc` (equal under this
//!   unit, which sets no CPU quota or affinity).
//!
//! Cold path: runs once per boot as its own process, before the trading app
//! starts, and returns before any tokio runtime is built.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

mod disk_ballast;
mod fs_recover;
mod nic_rx;

/// The CLI word that selects this module: `tickvault host-tuning <action>`.
pub const HOST_TUNING_SUBCOMMAND: &str = "host-tuning";

/// Where `verify` leaves its verdict for the operator and the deploy log.
const NET_TUNING_STATUS_PATH: &str = "/opt/tickvault/net-tuning.status";
/// Journald tag the verifier's verdict line carries.
const NET_TUNING_TAG: &str = "tickvault-net-tuning";

/// `key`, minimum. Every value is load-bearing for the 16-WebSocket feed; see
/// `deploy/aws/sysctl/99-tickvault-net.conf` for the arithmetic behind each.
/// Kept in lockstep with that file by `crates/app/tests/kernel_tuning_16ws_guard.rs`.
const SCALAR_MINIMUMS: [(&str, u64); 8] = [
    ("net.core.rmem_max", 67_108_864),
    ("net.core.rmem_default", 16_777_216),
    ("net.core.wmem_max", 16_777_216),
    ("net.core.netdev_max_backlog", 65_536),
    ("net.core.netdev_budget", 1_200),
    ("net.core.somaxconn", 4_096),
    ("vm.max_map_count", 1_048_576),
    ("vm.min_free_kbytes", 262_144),
];
/// `net.ipv4.tcp_rmem` is "min default max"; this is the floor for its MAX.
const TCP_RMEM_MAX_MINIMUM: u64 = 67_108_864;
/// Keepalive must fire within this many seconds of idleness …
const KEEPALIVE_TIME_MAX_SECS: u64 = 60;
/// … but the whole ladder must outlast Dhan's 40 s ping deadline.
const KEEPALIVE_LADDER_MIN_EXCLUSIVE_SECS: u64 = 40;
/// `vm.dirty_ratio` ceiling; the stock 20 arms a multi-GiB writeback stall.
const DIRTY_RATIO_MAX: u64 = 10;
/// `vm.dirty_expire_centisecs` ceiling (30 s; conf pins 15 s = 1500 cs) so
/// dirty pages start flushing well inside QuestDB's 60 s `applied.tvaw` lag.
const DIRTY_EXPIRE_CENTISECS_MAX: u64 = 3_000;
/// `vm.dirty_writeback_centisecs` ceiling (5 s = 500 cs).
const DIRTY_WRITEBACK_CENTISECS_MAX: u64 = 500;

const BBR_SYSCTL_PATH: &str = "/etc/sysctl.d/99-tickvault-bbr.conf";
const BBR_SYSCTL_LINE: &str = "net.ipv4.tcp_congestion_control = bbr\n";
const BBR_MODULES_PATH: &str = "/etc/modules-load.d/tickvault-bbr.conf";
const BBR_MODULES_LINE: &str = "tcp_bbr\n";

const THP_ENABLED_PATH: &str = "/sys/kernel/mm/transparent_hugepage/enabled";
const THP_DEFRAG_PATH: &str = "/sys/kernel/mm/transparent_hugepage/defrag";
/// THP only for code that asks: QuestDB benefits, the feed path allocates
/// almost nothing steady-state. `never` would trade one tenant for the other.
const THP_MODE: &str = "madvise";
/// A fresh boot may not have reached a time source yet.
const CHRONY_SETTLE_SECS: u64 = 2;

/// `tickvault.service` carries `AllowedCPUs=1-2`; that set needs this many cores.
const TV_APP_CPUS_MIN_CORES: usize = 3;
const CPU_DROPIN_PATH: &str = "/etc/systemd/system/tickvault.service.d/90-cpu-guard.conf";
const MEMORY_DROPIN_PATH: &str = "/etc/systemd/system/tickvault.service.d/91-memory-guard.conf";
/// The installed unit, read for its `MemoryHigh=` value (never restated here).
const INSTALLED_APP_UNIT_PATH: &str = "/etc/systemd/system/tickvault.service";
/// QuestDB's share of RAM: the formula deploy-aws.yml writes into
/// `QDB_MEM_LIMIT` (4/10 of MemTotal, floor 1 GiB, cap 12 GiB).
const QDB_SHARE_NUMERATOR: u64 = 4;
const QDB_SHARE_DENOMINATOR: u64 = 10;
const QDB_SHARE_MAX_G: u64 = 12;
/// OS and page-cache floor kept out of the app's lowered ceiling.
const OS_FLOOR_G: u64 = 1;
/// On small hosts (`<= 8 GiB`, e.g. `t4g.large` with ~7.6 GiB usable RAM and
/// no swap), reserve 2 GiB for AL2023 kernel + Docker + CloudWatch Agent +
/// QuestDB's 512 MiB `/dev/shm` so `QDB_MEM_LIMIT + shm + MemoryHigh <= 6.5 GiB`.
const SMALL_HOST_MEM_MAX_G: u64 = 8;
const SMALL_HOST_OS_FLOOR_G: u64 = 2;
const KIB_PER_GIB: u64 = 1_048_576;

/// Dispatch `tickvault host-tuning <action>`. `None` when `args` is not this
/// subcommand, so the caller continues to the normal app boot; otherwise the
/// process exit code.
pub fn run_cli(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some(HOST_TUNING_SUBCOMMAND) {
        return None;
    }
    Some(match args.get(2).map(String::as_str) {
        Some("bbr") => run_bbr(),
        Some("verify") => run_verify(),
        Some("apply") => run_apply(),
        Some("release-ballast") => disk_ballast::release_disk_ballast(&emit),
        Some(fs_recover::FS_RECOVER_ACTION) => fs_recover::run(args.get(3..).unwrap_or_default()),
        other => {
            emit(&format!(
                "host-tuning: unknown action {other:?}; expected bbr, verify, apply, release-ballast or fs-recover"
            ));
            2
        }
    })
}

/// One line to stdout, which the unit sends to journald. A failed write is
/// ignored: there is nowhere else to report it.
fn emit(line: &str) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}").unwrap_or_default();
}

// ============================ bbr ============================

fn run_bbr() -> i32 {
    if !command_succeeds(Command::new("modprobe").args(["tcp_bbr"])) {
        emit(
            "host-tuning: tcp_bbr module unavailable — congestion control left at the kernel default",
        );
        return 1;
    }
    let sysctl_ok = std::fs::write(BBR_SYSCTL_PATH, BBR_SYSCTL_LINE).is_ok();
    let modules_ok = std::fs::write(BBR_MODULES_PATH, BBR_MODULES_LINE).is_ok();
    if sysctl_ok && modules_ok {
        emit("host-tuning: BBR enabled (module loaded, drop-ins written)");
        0
    } else {
        emit(&format!(
            "host-tuning: WARNING BBR module loaded but a drop-in write failed \
             ({BBR_SYSCTL_PATH} ok={sysctl_ok}, {BBR_MODULES_PATH} ok={modules_ok})"
        ));
        1
    }
}

// ============================ verify ============================

/// Result of checking every load-bearing kernel value.
#[derive(Debug, PartialEq, Eq)]
struct Verification {
    failures: usize,
    rows: Vec<String>,
}

fn row(label: &str, text: &str) -> String {
    format!("{label:<10} {text}")
}

/// Parse a non-negative integer sysctl value; anything else is `None`.
fn parse_u64(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok()
}

/// Check every value through `read` (a `sysctl` key to its raw text, `None`
/// when unreadable). Pure: the real reader is `read_proc_sys`.
fn verify_values(read: &dyn Fn(&str) -> Option<String>) -> Verification {
    let mut v = Verification {
        failures: 0,
        rows: Vec::with_capacity(SCALAR_MINIMUMS.len() + 3),
    };
    for (key, want) in SCALAR_MINIMUMS {
        match read(key).as_deref().and_then(parse_u64) {
            None => {
                v.rows
                    .push(row("UNREADABLE", &format!("{key} (wanted >= {want})")));
                v.failures += 1;
            }
            Some(got) if got < want => {
                v.rows
                    .push(row("BELOW", &format!("{key} = {got} (wanted >= {want})")));
                v.failures += 1;
            }
            Some(got) => v.rows.push(row("ok", &format!("{key} = {got}"))),
        }
    }

    // tcp_rmem is "min default max": the THIRD field caps a busy socket.
    let rmem_max =
        read("net.ipv4.tcp_rmem").and_then(|s| s.split_whitespace().nth(2).and_then(parse_u64));
    match rmem_max {
        Some(m) if m >= TCP_RMEM_MAX_MINIMUM => {
            v.rows
                .push(row("ok", &format!("net.ipv4.tcp_rmem max = {m}")));
        }
        other => {
            let shown = other.map_or_else(|| "unreadable".to_string(), |m| m.to_string());
            v.rows.push(row(
                "BELOW",
                &format!("net.ipv4.tcp_rmem max = {shown} (wanted >= {TCP_RMEM_MAX_MINIMUM})"),
            ));
            v.failures += 1;
        }
    }

    // Keepalive needs a WINDOW: the stock 7200 s would pass any ">= minimum".
    let num = |key: &str| read(key).as_deref().and_then(parse_u64).unwrap_or(0);
    let ka_time = num("net.ipv4.tcp_keepalive_time");
    let ka_intvl = num("net.ipv4.tcp_keepalive_intvl");
    let ka_probes = num("net.ipv4.tcp_keepalive_probes");
    let ka_total = ka_time.saturating_add(ka_intvl.saturating_mul(ka_probes));
    if ka_time > KEEPALIVE_TIME_MAX_SECS || ka_time == 0 {
        v.rows.push(row(
            "BELOW",
            &format!(
                "net.ipv4.tcp_keepalive_time = {ka_time} (wanted <= {KEEPALIVE_TIME_MAX_SECS}; stock 7200 disables the backstop)"
            ),
        ));
        v.failures += 1;
    } else if ka_total <= KEEPALIVE_LADDER_MIN_EXCLUSIVE_SECS {
        v.rows.push(row(
            "BELOW",
            &format!("keepalive ladder = {ka_total}s (must exceed Dhan's 40 s ping deadline)"),
        ));
        v.failures += 1;
    } else {
        v.rows.push(row(
            "ok",
            &format!(
                "keepalive ladder = {ka_total}s (fires after Dhan's 40 s, after the app's 27 s)"
            ),
        ));
    }

    // Writeback ratios are CEILINGS for the same reason.
    let dirty = num("vm.dirty_ratio");
    let dirty_bg = num("vm.dirty_background_ratio");
    if dirty == 0 || dirty > DIRTY_RATIO_MAX {
        v.rows.push(row(
            "BELOW",
            &format!(
                "vm.dirty_ratio = {dirty} (wanted 1..{DIRTY_RATIO_MAX}; stock 20 arms a multi-GiB writeback stall)"
            ),
        ));
        v.failures += 1;
    } else if dirty_bg == 0 || dirty_bg >= dirty {
        v.rows.push(row(
            "BELOW",
            &format!(
                "vm.dirty_background_ratio = {dirty_bg} (must be >0 and below vm.dirty_ratio = {dirty})"
            ),
        ));
        v.failures += 1;
    } else {
        v.rows.push(row(
            "ok",
            &format!("writeback ratios = {dirty_bg}% background / {dirty}% synchronous"),
        ));
    }

    // Dirty-page writeback timers are CEILINGS so QuestDB's `nosync` dirty
    // pages always start flushing well inside `WATERMARK_DURABILITY_LAG_SECS` (60 s).
    let dirty_expire = num("vm.dirty_expire_centisecs");
    let dirty_wb = num("vm.dirty_writeback_centisecs");
    let max_lag_cs =
        tickvault_storage::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS.saturating_mul(100);
    if dirty_expire == 0 || dirty_expire > DIRTY_EXPIRE_CENTISECS_MAX {
        v.rows.push(row(
            "BELOW",
            &format!(
                "vm.dirty_expire_centisecs = {dirty_expire} (wanted 1..={DIRTY_EXPIRE_CENTISECS_MAX} cs inside QuestDB 60 s nosync lag)"
            ),
        ));
        v.failures += 1;
    } else if dirty_wb == 0 || dirty_wb > DIRTY_WRITEBACK_CENTISECS_MAX {
        v.rows.push(row(
            "BELOW",
            &format!(
                "vm.dirty_writeback_centisecs = {dirty_wb} (wanted 1..={DIRTY_WRITEBACK_CENTISECS_MAX} cs)"
            ),
        ));
        v.failures += 1;
    } else if dirty_expire.saturating_add(dirty_wb) >= max_lag_cs {
        v.rows.push(row(
            "BELOW",
            &format!(
                "vm.dirty_expire_centisecs ({dirty_expire}) + vm.dirty_writeback_centisecs ({dirty_wb}) >= {max_lag_cs} cs watermark lag"
            ),
        ));
        v.failures += 1;
    } else {
        v.rows.push(row(
            "ok",
            &format!(
                "writeback timers = {dirty_expire} cs expire / {dirty_wb} cs wake (< {max_lag_cs} cs lag)"
            ),
        ));
    }
    v
}

fn verdict(failures: usize) -> String {
    if failures == 0 {
        "APPLIED — all kernel tuning verified for the 16-WebSocket feed".to_string()
    } else {
        format!(
            "NOT APPLIED — {failures} setting(s) missing or below target. The kernel \
             may discard market data under load and no downstream buffer can recover it. \
             Re-run: cp /opt/tickvault/repo/deploy/aws/sysctl/99-tickvault-net.conf \
             /etc/sysctl.d/ && sysctl --system"
        )
    }
}

/// The status file: a timestamped verdict, a blank line, then one row per check.
fn status_file_text(utc_stamp: &str, v: &Verification) -> String {
    let mut s = format!("{utc_stamp}: {}\n", verdict(v.failures));
    for r in &v.rows {
        s.push('\n');
        s.push_str(r);
    }
    s.push('\n');
    s
}

/// `net.core.rmem_max` -> `/proc/sys/net/core/rmem_max`, read and trimmed.
fn read_proc_sys(key: &str) -> Option<String> {
    let path = format!("/proc/sys/{}", key.replace('.', "/"));
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

/// Run the verifier against this host's kernel and return what it found,
/// without writing the status file. Public so the kernel-tuning guard can
/// run the real check on a stock CI host.
pub fn verify_this_host() -> (usize, String) {
    let v = verify_values(&read_proc_sys);
    let text = status_file_text("now", &v);
    (v.failures, text)
}

/// Reject any symlink in `path` OR its ancestor components under `/opt/tickvault`
/// (defense against an `ec2-user`-planted intermediate directory symlink when
/// `host-tuning` runs as root).
fn reject_symlink_ancestors(path: &Path) -> std::io::Result<()> {
    let mut cur = std::path::PathBuf::new();
    for comp in path.components() {
        cur.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to traverse symlink",
            ));
        }
    }
    Ok(())
}

/// Read a small host-tuning text file without following symlinks or blocking on
/// FIFOs (`O_NOFOLLOW | O_NONBLOCK` + `fstat` regular-file check).
pub(crate) fn read_file_nofollow(path: &Path) -> std::io::Result<String> {
    use std::io::Read as _;
    reject_symlink_ancestors(path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
        opts.custom_flags(flags);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to read non-regular file",
        ));
    }
    let mut buf = String::new();
    file.take(1_048_576).read_to_string(&mut buf)?;
    Ok(buf)
}

/// Write `content` to `path` without following symlinks or blocking on FIFOs
/// (defense against symlinks/FIFOs planted in an `ec2-user`-writable directory
/// when `host-tuning` runs as root). Refuses symlink ancestors, opens with
/// `O_NOFOLLOW | O_NONBLOCK`, and verifies `fstat` regular file before write.
pub(crate) fn write_file_nofollow(path: &Path, content: &[u8]) -> std::io::Result<()> {
    reject_symlink_ancestors(path)?;
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && !meta.file_type().is_file()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to write non-regular file",
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
        opts.custom_flags(flags);
    }
    let mut file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to write non-regular file",
        ));
    }
    file.write_all(content)?;
    Ok(())
}

fn run_verify() -> i32 {
    let v = verify_values(&read_proc_sys);
    let stamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let written = Path::new(NET_TUNING_STATUS_PATH)
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            write_file_nofollow(
                Path::new(NET_TUNING_STATUS_PATH),
                status_file_text(&stamp, &v).as_bytes(),
            )
        });
    if let Err(err) = written {
        emit(&format!(
            "<3>{NET_TUNING_TAG}: could not write {NET_TUNING_STATUS_PATH}: {err}"
        ));
    }
    // `<3>` = journald priority "err" for a verdict the operator must see.
    let priority = if v.failures == 0 { "" } else { "<3>" };
    emit(&format!(
        "{priority}{NET_TUNING_TAG}: {}",
        verdict(v.failures)
    ));
    for r in &v.rows {
        emit(r);
    }
    i32::from(v.failures != 0)
}

// ============================ apply ============================

fn run_apply() -> i32 {
    apply_thp();
    check_clock();
    steer_nic_irqs();
    nic_rx::apply_nic_rx_coalesce(default_route_nic().as_deref(), &emit);
    guard_app_cpus();
    guard_app_memory();
    disk_ballast::apply_disk_ballast(&emit);
    emit(&apply_questdb_host_env(false));
    // Never non-zero: a host with default tuning is slower, a host whose boot
    // aborted has no app at all.
    0
}

/// The on-box compose `.env` (gitignored), read by every `docker compose`
/// call against `deploy/docker/docker-compose.yml`.
pub const COMPOSE_ENV_PATH: &str = "/opt/tickvault/repo/deploy/docker/.env";

/// The compose file pins QuestDB to `${TV_QDB_CPUSET:-2,3}`: that default
/// needs at least this many cores. Docker REFUSES to create a container whose
/// cpuset names an offline CPU, so on a smaller host QuestDB never starts.
const QDB_DEFAULT_CPUSET_MIN_CORES: usize = 4;

/// The CPU numbers a cpuset list names (`"2,3"`, `"0-1"`, `"0,2-3"`).
/// `None` for anything malformed.
fn cpuset_cpus(list: &str) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    for part in list.trim().split(',') {
        let part = part.trim();
        if let Some((a, b)) = part.split_once('-') {
            let (a, b): (usize, usize) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
            if a > b {
                return None;
            }
            out.extend(a..=b);
        } else {
            out.push(part.parse().ok()?);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The value of `key` in a dotenv text (last assignment wins, like compose).
fn dotenv_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='))
        .next_back()
        .map(str::trim)
}

/// `text` with `key=value` set: every existing line for `key` replaced by
/// one, or the line appended.
fn dotenv_upsert(text: &str, key: &str, value: &str) -> String {
    let mut out = String::with_capacity(text.len() + key.len() + value.len() + 2);
    let mut done = false;
    for line in text.lines() {
        let is_key = line
            .trim()
            .strip_prefix(key)
            .is_some_and(|r| r.starts_with('='));
        if is_key {
            if !done {
                out.push_str(&format!("{key}={value}\n"));
                done = true;
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !done {
        out.push_str(&format!("{key}={value}\n"));
    }
    out
}

/// Compose `.env` switch (plan ITEM DT, 2026-10-30, off by default): `1` or
/// `on` puts QuestDB on core 0 alone on a 2- or 3-core host, so the readers
/// and the frame drain have core 1 to themselves. Set by the operator.
pub const QDB_CORE_ISOLATION_KEY: &str = "TV_QDB_CORE_ISOLATION";

/// Marker host-tuning writes beside the values below, so turning the switch
/// off removes them and the host's shared set is planned again.
const QDB_CORE_ISOLATION_APPLIED_KEY: &str = "TV_QDB_CORE_ISOLATION_APPLIED";

/// What the switch sets: one core, a one-core quota, one WAL-apply and one
/// shared worker (more workers than cores buy throttling, the compose file
/// records the measurement), and the marker last.
///
/// It deliberately leaves the HTTP pool (`TV_QDB_HTTP_WORKERS`) and the
/// shared network pool (`TV_QDB_NETWORK_WORKERS`) alone (PR DP-1,
/// 2026-11-06): with `TV_QDB_SHARED_WORKERS=1` the network pool used to
/// follow the shared count down to one thread, and one `/exp` export then
/// held the thread every ILP `/write` needs for minutes. Those two pools
/// wait on sockets and the disk, not the CPU, so the one-core quota does not
/// argue for shrinking them.
const QDB_CORE_ISOLATION_VALUES: [(&str, &str); 5] = [
    ("TV_QDB_CPUSET", "0"),
    ("TV_QDB_CPUS", "1.0"),
    ("TV_QDB_WAL_WORKERS", "1"),
    ("TV_QDB_SHARED_WORKERS", "1"),
    (QDB_CORE_ISOLATION_APPLIED_KEY, "1"),
];

/// Where the operator's own value of `key` is kept while isolation is on.
fn saved_key(key: &str) -> String {
    format!("{QDB_CORE_ISOLATION_SAVED_PREFIX}{key}")
}

/// Prefix of the keys that hold the operator's values while isolation is on.
const QDB_CORE_ISOLATION_SAVED_PREFIX: &str = "TV_QDB_CORE_ISOLATION_WAS_";

/// `text` with every line for `key` removed.
fn dotenv_remove(text: &str, key: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let is_key = line
            .trim()
            .strip_prefix(key)
            .is_some_and(|r| r.starts_with('='));
        if !is_key {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Parses a Docker compose memory limit (`"6g"`, `"6GB"`, `"6GiB"`, `"6144m"`,
/// `"6144MiB"`, `"6.5g"`, `"6291456k"`, or bare bytes, optionally quoted) into
/// whole GiB rounded up. Returns `None` on empty, negative, non-finite, or
/// unparseable input so callers fail CLOSED (clamping back to `questdb_share_g`).
fn parse_mem_limit_g(raw: &str) -> Option<u64> {
    let trimmed = raw.trim().trim_matches(['"', '\'']).trim();
    if trimmed.is_empty() {
        return None;
    }
    let split_at = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    let (num_str, unit_str) = trimmed.split_at(split_at);
    let unit = unit_str.trim().to_ascii_lowercase();
    let unit_bytes: u64 = match unit.as_str() {
        "" | "b" => 1,
        "k" | "kb" | "ki" | "kib" => 1024,
        "m" | "mb" | "mi" | "mib" => 1024 * 1024,
        "g" | "gb" | "gi" | "gib" => 1024 * 1024 * 1024,
        _ => return None,
    };
    const GIB_BYTES: u64 = 1024 * 1024 * 1024;
    if let Ok(whole) = num_str.parse::<u64>() {
        return Some(whole.saturating_mul(unit_bytes).div_ceil(GIB_BYTES));
    }
    let val = num_str.parse::<f64>().ok()?;
    if !val.is_finite() {
        return None;
    }
    let bytes = (val * unit_bytes as f64).ceil();
    if !bytes.is_finite() || bytes > u64::MAX as f64 {
        return None;
    }
    Some((bytes as u64).div_ceil(GIB_BYTES))
}

/// Plan the QuestDB lines of the compose `.env` for a host with `cores` CPUs
/// and `mem_g` GiB (plan item 66, the r8g.large rebuild; Quote 73, 8 GiB
/// `t4g.large` downsize).
///
/// - On a host with fewer than [`QDB_DEFAULT_CPUSET_MIN_CORES`] cores, a
///   missing or unsatisfiable `TV_QDB_CPUSET` becomes every online core
///   (`0-<cores-1>`), and a missing or too-wide `TV_QDB_CPUS` becomes the
///   core count. A satisfiable operator value is kept. QuestDB then shares
///   the cores with the app, which `plan_cpu_guard` already runs unconfined
///   below 3 cores; on a 4-core host nothing changes.
/// - With `set_mem_if_absent`, a missing `QDB_MEM_LIMIT` becomes the deploy
///   formula's share ([`questdb_share_g`]). Regardless of `set_mem_if_absent`,
///   an existing `QDB_MEM_LIMIT` that is unparseable, `0` (Docker unlimited),
///   or strictly exceeds `share_g` (e.g., stale `6g` carried over from
///   `r8g.large` onto an 8 GiB `t4g.large`) is clamped fail-closed to `share_g`
///   to prevent host OOM; a valid `1..=share_g` value is left untouched.
///
/// `None` when nothing needs to change, or when `cores` is unknown (0).
#[must_use]
pub fn plan_questdb_host_env(
    cores: usize,
    mem_g: u64,
    env_text: &str,
    set_mem_if_absent: bool,
) -> Option<String> {
    plan_questdb_host_env_with_share(
        cores,
        mem_g,
        (mem_g > 0).then(|| questdb_share_g(mem_g)),
        env_text,
        set_mem_if_absent,
    )
}

fn plan_questdb_host_env_with_share(
    cores: usize,
    _mem_g: u64,
    share_g: Option<u64>,
    env_text: &str,
    set_mem_if_absent: bool,
) -> Option<String> {
    let mut text = env_text.to_string();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let mut changed = false;
    // Plan ITEM DT (2026-10-30): QuestDB alone on core 0, off unless the
    // operator sets the switch. Removing the switch undoes exactly what it set.
    // Compose strips surrounding quotes from a value, so this reads the switch
    // the same way (`TV_QDB_CORE_ISOLATION="1"` is on).
    let isolation_on = dotenv_value(&text, QDB_CORE_ISOLATION_KEY)
        .map(|v| v.trim_matches(['"', '\'']))
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("on"));
    let isolation_fits = (2..QDB_DEFAULT_CPUSET_MIN_CORES).contains(&cores);
    let applied = dotenv_value(&text, QDB_CORE_ISOLATION_APPLIED_KEY).is_some();
    if isolation_on && isolation_fits {
        if !applied {
            // First apply: keep the operator's own values, so turning the
            // switch off restores them instead of the compose defaults.
            for (key, _) in &QDB_CORE_ISOLATION_VALUES[..QDB_CORE_ISOLATION_VALUES.len() - 1] {
                if let Some(old) = dotenv_value(&text, key).map(str::to_owned) {
                    text = dotenv_upsert(&text, &saved_key(key), &old);
                }
            }
        }
        for (key, want) in QDB_CORE_ISOLATION_VALUES {
            if dotenv_value(&text, key) != Some(want) {
                text = dotenv_upsert(&text, key, want);
                changed = true;
            }
        }
    } else if applied && cores > 0 {
        // Switched off (or the host no longer fits): undo exactly what was
        // set and put back what was there. Never on an unknown core count,
        // which skips the plan below and would leave no cpuset at all.
        for (key, _) in QDB_CORE_ISOLATION_VALUES {
            let saved = saved_key(key);
            let old = dotenv_value(&text, &saved).map(str::to_owned);
            text = dotenv_remove(&text, key);
            text = dotenv_remove(&text, &saved);
            if let Some(old) = old {
                text = dotenv_upsert(&text, key, &old);
            }
        }
        changed = true;
    }
    if cores > 0 && cores < QDB_DEFAULT_CPUSET_MIN_CORES && !(isolation_on && isolation_fits) {
        let satisfiable = dotenv_value(&text, "TV_QDB_CPUSET")
            .and_then(cpuset_cpus)
            .is_some_and(|cpus| cpus.iter().all(|c| *c < cores));
        if !satisfiable {
            let want = if cores == 1 {
                String::from("0")
            } else {
                format!("0-{}", cores - 1)
            };
            text = dotenv_upsert(&text, "TV_QDB_CPUSET", &want);
            changed = true;
        }
        let quota_ok = dotenv_value(&text, "TV_QDB_CPUS")
            .and_then(|v| v.parse::<f64>().ok())
            .is_some_and(|q| q > 0.0 && q <= cores as f64);
        if !quota_ok {
            text = dotenv_upsert(&text, "TV_QDB_CPUS", &format!("{cores}.0"));
            changed = true;
        }
    }
    if let Some(share_g) = share_g {
        match dotenv_value(&text, "QDB_MEM_LIMIT") {
            None if set_mem_if_absent => {
                text = dotenv_upsert(&text, "QDB_MEM_LIMIT", &format!("{share_g}g"));
                changed = true;
            }
            Some(existing)
                if match parse_mem_limit_g(existing) {
                    Some(n) => n == 0 || n > share_g,
                    None => true,
                } =>
            {
                text = dotenv_upsert(&text, "QDB_MEM_LIMIT", &format!("{share_g}g"));
                changed = true;
            }
            _ => {}
        }
    }
    changed.then_some(text)
}

/// [`plan_questdb_host_env`] with [`QDB_CORE_ISOLATION_KEY`] also taken from
/// the host-tuning unit's own environment (`unit_switch`), so the switch can
/// live in the tracked unit file instead of the box-local `.env` (plan ITEM
/// DT-S1, the Monday 2 Nov measured day).
///
/// The unit's value is used only when the `.env` does not name the switch
/// itself (an operator line in the file wins), and it is NEVER written into
/// the file: removing the unit line therefore switches isolation off at the
/// next host-tuning run, which undoes exactly what it set.
#[must_use]
pub fn plan_questdb_host_env_with_unit_switch(
    cores: usize,
    mem_g: u64,
    env_text: &str,
    set_mem_if_absent: bool,
    unit_switch: Option<&str>,
) -> Option<String> {
    plan_questdb_host_env_with_unit_switch_and_share(
        cores,
        mem_g,
        (mem_g > 0).then(|| questdb_share_g(mem_g)),
        env_text,
        set_mem_if_absent,
        unit_switch,
    )
}

fn plan_questdb_host_env_with_unit_switch_and_share(
    cores: usize,
    mem_g: u64,
    share_g: Option<u64>,
    env_text: &str,
    set_mem_if_absent: bool,
    unit_switch: Option<&str>,
) -> Option<String> {
    let from_unit = unit_switch
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .filter(|_| dotenv_value(env_text, QDB_CORE_ISOLATION_KEY).is_none());
    let Some(value) = from_unit else {
        return plan_questdb_host_env_with_share(
            cores,
            mem_g,
            share_g,
            env_text,
            set_mem_if_absent,
        );
    };
    let mut input = env_text.to_string();
    if !input.is_empty() && !input.ends_with('\n') {
        input.push('\n');
    }
    input = dotenv_upsert(&input, QDB_CORE_ISOLATION_KEY, value);
    let next = plan_questdb_host_env_with_share(cores, mem_g, share_g, &input, set_mem_if_absent)?;
    let next = dotenv_remove(&next, QDB_CORE_ISOLATION_KEY);
    // Only the switch line differed: nothing to write.
    let unchanged = {
        let mut original = env_text.to_string();
        if !original.is_empty() && !original.ends_with('\n') {
            original.push('\n');
        }
        original == next
    };
    (!unchanged).then_some(next)
}

/// Reads this host's cores and RAM, plans the compose `.env` QuestDB lines
/// ([`plan_questdb_host_env`]) and writes the file (temp, rename) when they
/// change. Returns the line to log. Never fails the caller: a host it cannot
/// read is left as it is and says so.
// TEST-EXEMPT: host reads and one file write; the decision is plan_questdb_host_env, tested below
pub fn apply_questdb_host_env(set_mem_if_absent: bool) -> String {
    let cores = std::thread::available_parallelism().map_or(0, std::num::NonZeroUsize::get);
    let mem_kib = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| meminfo_total_kib(&m))
        .unwrap_or(0);
    let mem_g = mem_kib / KIB_PER_GIB;
    let share_g = (mem_kib > 0).then(|| questdb_share_g_from_kib(mem_kib));
    let current = match read_file_nofollow(Path::new(COMPOSE_ENV_PATH)) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return format!(
                "host-tuning: WARNING refusing to read {COMPOSE_ENV_PATH}: {err} — QuestDB compose env left untouched"
            );
        }
    };
    let unit_switch = std::env::var(QDB_CORE_ISOLATION_KEY).ok();
    let Some(next) = plan_questdb_host_env_with_unit_switch_and_share(
        cores,
        mem_g,
        share_g,
        &current,
        set_mem_if_absent,
        unit_switch.as_deref(),
    ) else {
        return format!("host-tuning: {cores} cores, {mem_g}G — QuestDB compose env unchanged");
    };
    let tmp = format!("{COMPOSE_ENV_PATH}.tmp");
    let written = reject_symlink_ancestors(Path::new(COMPOSE_ENV_PATH))
        .and_then(|()| {
            Path::new(COMPOSE_ENV_PATH)
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
        })
        .and_then(|()| write_file_nofollow(Path::new(&tmp), next.as_bytes()))
        .and_then(|()| std::fs::rename(&tmp, COMPOSE_ENV_PATH));
    match written {
        Ok(()) => format!(
            "host-tuning: WARNING {cores} cores, {mem_g}G — QuestDB compose env set for this host \
             (TV_QDB_CPUSET / TV_QDB_CPUS / QDB_MEM_LIMIT, see {COMPOSE_ENV_PATH})"
        ),
        Err(err) => format!(
            "host-tuning: WARNING could not write {COMPOSE_ENV_PATH}: {err} — QuestDB may not start \
             on this {cores}-core host"
        ),
    }
}

fn apply_thp() {
    if std::fs::OpenOptions::new()
        .write(true)
        .open(THP_ENABLED_PATH)
        .is_err()
    {
        emit("host-tuning: WARNING transparent_hugepage not writable — left at distro default");
        return;
    }
    for path in [THP_ENABLED_PATH, THP_DEFRAG_PATH] {
        if let Err(err) = std::fs::write(path, THP_MODE) {
            emit(&format!(
                "host-tuning: WARNING could not write {path}: {err}"
            ));
        }
    }
    let now = std::fs::read_to_string(THP_ENABLED_PATH)
        .map_or_else(|_| "unreadable".to_string(), |s| s.trim().to_string());
    emit(&format!("host-tuning: THP = {now}"));
}

/// `chronyc tracking` output -> "Reference ID value; System time value; ".
fn summarise_chrony_tracking(out: &str) -> String {
    let mut s = String::new();
    for line in out.lines() {
        if (line.contains("Reference ID") || line.contains("System time"))
            && let Some((_, value)) = line.split_once(": ")
        {
            s.push_str(value);
            s.push_str("; ");
        }
    }
    s
}

fn check_clock() {
    // Every latency number is (receive instant − exchange timestamp); on an
    // undisciplined clock that measures skew and reports it as feed latency.
    if !command_exists(Command::new("chronyc").args(["-v"])) {
        emit(
            "host-tuning: WARNING chrony absent — host clock is UNDISCIPLINED and every latency metric is untrustworthy",
        );
        return;
    }
    let _ = command_succeeds(Command::new("systemctl").args(["enable", "--now", "chronyd"]));
    std::thread::sleep(Duration::from_secs(CHRONY_SETTLE_SECS));
    match command_stdout(Command::new("chronyc").args(["tracking"])) {
        Some(out) => emit(&format!(
            "host-tuning: clock OK — {}",
            summarise_chrony_tracking(&out)
        )),
        None => emit(
            "host-tuning: WARNING chronyd present but not yet tracking a source — latency numbers may be skewed",
        ),
    }
}

/// The interface of the first up IPv4 default route in `/proc/net/route`.
fn default_route_iface(route_table: &str) -> Option<String> {
    const RTF_UP: u32 = 0x1;
    route_table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        let (iface, dest, flags, mask) = (f.first()?, f.get(1)?, f.get(3)?, f.get(7)?);
        let up = u32::from_str_radix(flags, 16).is_ok_and(|v| v & RTF_UP != 0);
        (*dest == "00000000" && *mask == "00000000" && up).then(|| (*iface).to_string())
    })
}

/// The default-route interface of this host, `None` when unreadable.
fn default_route_nic() -> Option<String> {
    std::fs::read_to_string("/proc/net/route")
        .ok()
        .and_then(|t| default_route_iface(&t))
}

/// IRQ numbers whose `/proc/interrupts` line names `nic` (ENA names its
/// vectors after the interface, so every queue vector is caught).
fn nic_irqs(interrupts: &str, nic: &str) -> Vec<u32> {
    interrupts
        .lines()
        .filter(|l| l.contains(nic))
        .filter_map(|l| l.split_whitespace().next()?.strip_suffix(':')?.parse().ok())
        .collect()
}

fn steer_nic_irqs() {
    let steer = env_or("TV_IRQ_STEER", "on");
    let irq_cpu = env_or("TV_IRQ_CPU", "0");
    if steer == "off" {
        emit(
            "host-tuning: IRQ steering DISABLED by TV_IRQ_STEER=off — NIC interrupts left to the kernel/irqbalance",
        );
        return;
    }
    // irqbalance re-spreads interrupts on a timer; static masks beside it
    // would LOOK applied and silently revert.
    if command_succeeds(Command::new("systemctl").args(["is-active", "--quiet", "irqbalance"])) {
        if command_succeeds(Command::new("systemctl").args(["disable", "--now", "irqbalance"])) {
            emit(
                "host-tuning: irqbalance STOPPED — static IRQ affinity would otherwise be re-spread on its timer",
            );
        } else {
            emit(
                "host-tuning: WARNING could not stop irqbalance — static IRQ affinity may be undone within minutes",
            );
        }
    } else {
        emit("host-tuning: irqbalance not running — static IRQ affinity will stick");
    }

    let Some(nic) = default_route_nic() else {
        emit(
            "host-tuning: WARNING could not resolve the default-route interface — NIC IRQs NOT steered",
        );
        return;
    };
    let interrupts = std::fs::read_to_string("/proc/interrupts").unwrap_or_default();
    let (mut moved, mut refused) = (0_usize, 0_usize);
    for irq in nic_irqs(&interrupts, &nic) {
        // Driver-managed vectors refuse writes; expected, not an error.
        if std::fs::write(format!("/proc/irq/{irq}/smp_affinity_list"), &irq_cpu).is_ok() {
            moved += 1;
        } else {
            refused += 1;
        }
    }
    emit(&format!(
        "host-tuning: NIC {nic} IRQs -> cpu {irq_cpu} (moved={moved} refused={refused})"
    ));
    if moved == 0 {
        emit(
            "host-tuning: WARNING no NIC IRQ was steered — softirq may still land on the app's core",
        );
    }
    // RPS stays disabled: softirq then runs on the core that took the IRQ.
}

/// What to do with one systemd drop-in.
#[derive(Debug, PartialEq, Eq)]
enum DropIn {
    /// Ensure the file holds exactly this text.
    Write(String),
    /// Delete it (the host grew back).
    Remove,
    /// Leave things as they are.
    Keep,
}

fn cpu_dropin_text(cores: usize) -> String {
    format!(
        "[Service]\n\
         # Written by `tickvault host-tuning apply`: this host has {cores} core(s), fewer than\n\
         # the {TV_APP_CPUS_MIN_CORES} the AllowedCPUs=1-2 partition needs. Empty assignment resets it.\n\
         AllowedCPUs=\n"
    )
}

/// Decide the CPU drop-in. Fewer cores than the partition names: run the app
/// UNCONFINED rather than pin it into a set the kernel cannot honour.
fn plan_cpu_guard(cores: usize, irq_cpu: &str, dropin_exists: bool) -> (DropIn, String) {
    if cores < TV_APP_CPUS_MIN_CORES {
        (
            DropIn::Write(cpu_dropin_text(cores)),
            format!(
                "host-tuning: WARNING only {cores} core(s) — app CPU confinement REMOVED (needs >= {TV_APP_CPUS_MIN_CORES})"
            ),
        )
    } else if dropin_exists {
        (
            DropIn::Remove,
            format!(
                "host-tuning: {cores} cores — removed the CPU-confinement escape hatch; AllowedCPUs=1-2 now applies"
            ),
        )
    } else {
        (
            DropIn::Keep,
            format!(
                "host-tuning: {cores} cores — app confined to CPUs 1-2, QuestDB to 2-3, IRQs on cpu {irq_cpu}"
            ),
        )
    }
}

/// The last `MemoryHigh=<n>G` value in a unit file.
fn unit_memory_high_g(unit: &str) -> Option<u64> {
    unit.lines()
        .filter_map(|l| {
            l.strip_prefix("MemoryHigh=")?
                .strip_suffix('G')?
                .parse()
                .ok()
        })
        .next_back()
}

/// `MemTotal` in KiB from `/proc/meminfo`.
fn meminfo_total_kib(meminfo: &str) -> Option<u64> {
    meminfo.lines().find_map(|l| {
        l.strip_prefix("MemTotal:")?
            .trim()
            .strip_suffix(" kB")?
            .trim()
            .parse()
            .ok()
    })
}

/// QuestDB's share in GiB: deploy-aws.yml's 4/10 of RAM, floor 1, cap 12.
fn questdb_share_g(mem_g: u64) -> u64 {
    (mem_g * QDB_SHARE_NUMERATOR / QDB_SHARE_DENOMINATOR).clamp(1, QDB_SHARE_MAX_G)
}

/// QuestDB's share in GiB directly from `/proc/meminfo` `MemTotal` KiB,
/// reproducing `deploy-aws.yml`'s `MEMKB * 4 / 10 / 1048576` formula so boot
/// tuning and deploy never flap `2g <-> 3g` on a real 7.55–7.75 GiB `t4g.large`.
fn questdb_share_g_from_kib(mem_kib: u64) -> u64 {
    (mem_kib.saturating_mul(QDB_SHARE_NUMERATOR) / QDB_SHARE_DENOMINATOR / KIB_PER_GIB)
        .clamp(1, QDB_SHARE_MAX_G)
}

/// Decide the memory drop-in. It exists ONLY for a host where the unit's
/// `MemoryHigh` is at or above physical RAM: there the throttle, the WAL
/// catch-up stand-down (60 % of it) and the RESOURCE-02 page line (80 %) are
/// all inert. On a host where the unit value is reachable nothing is written,
/// so the locked host behaves exactly as the unit says.
fn plan_memory_guard_with_qdb(
    unit_high_g: Option<u64>,
    mem_g: u64,
    qdb_g: u64,
    dropin_exists: bool,
) -> (DropIn, String) {
    let Some(unit_g) = unit_high_g.filter(|_| mem_g > 0) else {
        // An unreadable input changes NOTHING.
        let shown = unit_high_g.map_or_else(|| "unreadable".to_string(), |g| g.to_string());
        return (
            DropIn::Keep,
            format!(
                "host-tuning: memory guard SKIPPED (unit MemoryHigh='{shown}', MemTotal={mem_g}G)"
            ),
        );
    };
    if unit_g < mem_g {
        return if dropin_exists {
            (
                DropIn::Remove,
                format!(
                    "host-tuning: {mem_g}G host — removed the memory escape hatch; MemoryHigh={unit_g}G now applies"
                ),
            )
        } else {
            (
                DropIn::Keep,
                format!(
                    "host-tuning: {mem_g}G host — MemoryHigh={unit_g}G is reachable, no drop-in needed"
                ),
            )
        };
    }
    let os_floor_g = if mem_g <= SMALL_HOST_MEM_MAX_G {
        SMALL_HOST_OS_FLOOR_G
    } else {
        OS_FLOOR_G
    };
    let want_g = mem_g
        .saturating_sub(qdb_g)
        .saturating_sub(os_floor_g)
        .max(1);
    let text = format!(
        "[Service]\n\
         # Written by `tickvault host-tuning apply`: this host has {mem_g}G, so the unit's\n\
         # MemoryHigh={unit_g}G can never be reached -- the throttle, the WAL\n\
         # catch-up stand-down and the RESOURCE-02 page line would all be inert.\n\
         # {mem_g}G total - {qdb_g}G QuestDB (the deploy formula) - {os_floor_g}G OS floor.\n\
         MemoryHigh={want_g}G\n"
    );
    (
        DropIn::Write(text),
        format!(
            "host-tuning: WARNING {mem_g}G host — MemoryHigh lowered {unit_g}G -> {want_g}G so the throttle and its derived alarms can fire"
        ),
    )
}

/// Carry out a drop-in decision, reloading systemd only when a file changed.
fn apply_dropin(path: &str, action: &DropIn) {
    let changed = match action {
        DropIn::Keep => false,
        DropIn::Remove => std::fs::remove_file(path).is_ok(),
        DropIn::Write(text) => {
            if std::fs::read_to_string(path).is_ok_and(|cur| cur == *text) {
                false
            } else {
                Path::new(path)
                    .parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| std::fs::write(path, text))
                    .is_ok()
            }
        }
    };
    if changed {
        let _ = command_succeeds(Command::new("systemctl").args(["daemon-reload"]));
    }
}

fn guard_app_cpus() {
    let cores = std::thread::available_parallelism().map_or(0, std::num::NonZeroUsize::get);
    let irq_cpu = env_or("TV_IRQ_CPU", "0");
    let (action, message) = plan_cpu_guard(cores, &irq_cpu, Path::new(CPU_DROPIN_PATH).exists());
    apply_dropin(CPU_DROPIN_PATH, &action);
    emit(&message);
}

fn guard_app_memory() {
    let unit_g = std::fs::read_to_string(INSTALLED_APP_UNIT_PATH)
        .ok()
        .and_then(|u| unit_memory_high_g(&u));
    let mem_kib = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| meminfo_total_kib(&m))
        .unwrap_or(0);
    let mem_g = mem_kib / KIB_PER_GIB;
    let qdb_g = questdb_share_g_from_kib(mem_kib);
    let (action, message) =
        plan_memory_guard_with_qdb(unit_g, mem_g, qdb_g, Path::new(MEMORY_DROPIN_PATH).exists());
    apply_dropin(MEMORY_DROPIN_PATH, &action);
    emit(&message);
}

// ============================ process helpers ============================

/// An operator override from the environment, the shell's `${NAME:-default}`:
/// unset AND set-but-empty both read as the default. Treating an empty
/// `TV_IRQ_CPU=` as a value would write an empty affinity mask, which the
/// kernel accepts as a no-op while this code counts the IRQ as moved.
fn non_empty_or(value: Option<String>, default: &str) -> String {
    value
        .filter(|v| !v.trim().is_empty())
        .map_or_else(|| default.to_string(), |v| v.trim().to_string())
}

fn env_or(name: &str, default: &str) -> String {
    non_empty_or(std::env::var(name).ok(), default)
}

fn command_succeeds(command: &mut Command) -> bool {
    command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// True when `program` can be started at all (its exit code is ignored).
fn command_exists(command: &mut Command) -> bool {
    command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

fn command_stdout(command: &mut Command) -> Option<String> {
    let out = command.stderr(Stdio::null()).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn plan_memory_guard(
        unit_high_g: Option<u64>,
        mem_g: u64,
        dropin_exists: bool,
    ) -> (DropIn, String) {
        plan_memory_guard_with_qdb(unit_high_g, mem_g, questdb_share_g(mem_g), dropin_exists)
    }

    fn tuned() -> BTreeMap<&'static str, &'static str> {
        BTreeMap::from([
            ("net.core.rmem_max", "134217728"),
            ("net.core.rmem_default", "16777216"),
            ("net.core.wmem_max", "16777216"),
            ("net.core.netdev_max_backlog", "65536"),
            ("net.core.netdev_budget", "1200"),
            ("net.core.somaxconn", "4096"),
            ("vm.max_map_count", "1048576"),
            ("vm.min_free_kbytes", "262144"),
            ("net.ipv4.tcp_rmem", "4096\t131072\t134217728"),
            ("net.ipv4.tcp_keepalive_time", "30"),
            ("net.ipv4.tcp_keepalive_intvl", "10"),
            ("net.ipv4.tcp_keepalive_probes", "3"),
            ("vm.dirty_ratio", "10"),
            ("vm.dirty_background_ratio", "5"),
            ("vm.dirty_expire_centisecs", "1500"),
            ("vm.dirty_writeback_centisecs", "500"),
        ])
    }

    fn run(map: &BTreeMap<&'static str, &'static str>) -> Verification {
        verify_values(&|k: &str| map.get(k).map(|v| (*v).to_string()))
    }

    #[test]
    fn test_run_cli_ignores_other_invocations() {
        assert_eq!(run_cli(&["tickvault".to_string()]), None);
        assert_eq!(
            run_cli(&["tickvault".to_string(), "--check-trading-day".to_string()]),
            None
        );
        assert_eq!(
            run_cli(&[
                "tickvault".to_string(),
                HOST_TUNING_SUBCOMMAND.to_string(),
                "bogus".to_string()
            ]),
            Some(2)
        );
        assert_eq!(
            run_cli(&["tickvault".to_string(), HOST_TUNING_SUBCOMMAND.to_string()]),
            Some(2)
        );
        // Reaches the recovery's own word check, which refuses before it
        // touches the host.
        let misspelt = ["tickvault", HOST_TUNING_SUBCOMMAND, "fs-recover", "yes"];
        assert_eq!(run_cli(&misspelt.map(str::to_string)), Some(2));
    }

    #[test]
    fn test_verify_passes_a_fully_tuned_kernel() {
        let v = run(&tuned());
        assert_eq!(v.failures, 0, "{:?}", v.rows);
        assert_eq!(v.rows.len(), SCALAR_MINIMUMS.len() + 4);
        assert!(v.rows.iter().all(|r| r.starts_with("ok ")));
        assert!(verdict(0).starts_with("APPLIED"));
    }

    #[test]
    fn test_verify_flags_each_scalar_below_or_unreadable() {
        for (key, _) in SCALAR_MINIMUMS {
            let mut m = tuned();
            m.insert(key, "1");
            let v = run(&m);
            assert_eq!(v.failures, 1, "{key}");
            assert!(
                v.rows
                    .iter()
                    .any(|r| r.starts_with("BELOW") && r.contains(key))
            );

            let mut m = tuned();
            m.remove(key);
            let v = run(&m);
            assert_eq!(v.failures, 1);
            assert!(
                v.rows
                    .iter()
                    .any(|r| r.starts_with("UNREADABLE") && r.contains(key))
            );

            // The script fell through to "ok" here; now it is a failure.
            let mut m = tuned();
            m.insert(key, "garbage");
            assert_eq!(run(&m).failures, 1, "non-integer {key} must fail");
        }
    }

    #[test]
    fn test_verify_reads_the_third_tcp_rmem_field() {
        let mut m = tuned();
        m.insert("net.ipv4.tcp_rmem", "134217728 134217728 4096");
        assert_eq!(run(&m).failures, 1, "the first field is not the ceiling");
        m.insert("net.ipv4.tcp_rmem", "4096 87380");
        let v = run(&m);
        assert_eq!(v.failures, 1);
        assert!(
            v.rows
                .iter()
                .any(|r| r.contains("tcp_rmem max = unreadable"))
        );
    }

    #[test]
    fn test_verify_keepalive_window_both_ends() {
        let mut m = tuned();
        m.insert("net.ipv4.tcp_keepalive_time", "7200");
        assert_eq!(run(&m).failures, 1, "stock 7200 disables the backstop");
        m.insert("net.ipv4.tcp_keepalive_time", "0");
        assert_eq!(run(&m).failures, 1);
        m.remove("net.ipv4.tcp_keepalive_time");
        assert_eq!(run(&m).failures, 1, "unreadable keepalive time");
        // 20 + 5 * 4 = 40: does not exceed Dhan's 40 s deadline.
        let mut m = tuned();
        m.insert("net.ipv4.tcp_keepalive_time", "20");
        m.insert("net.ipv4.tcp_keepalive_intvl", "5");
        m.insert("net.ipv4.tcp_keepalive_probes", "4");
        let v = run(&m);
        assert_eq!(v.failures, 1);
        assert!(v.rows.iter().any(|r| r.contains("keepalive ladder = 40s")));
        // 60 exactly is allowed.
        m.insert("net.ipv4.tcp_keepalive_time", "60");
        assert_eq!(run(&m).failures, 0);
    }

    #[test]
    fn test_verify_writeback_ratios_are_ceilings() {
        for (dirty, bg, fails) in [
            ("20", "10", 1),
            ("0", "0", 1),
            ("10", "10", 1),
            ("10", "0", 1),
            ("10", "9", 0),
            ("1", "0", 1),
        ] {
            let mut m = tuned();
            m.insert("vm.dirty_ratio", dirty);
            m.insert("vm.dirty_background_ratio", bg);
            assert_eq!(run(&m).failures, fails, "dirty={dirty} bg={bg}");
        }
    }

    #[test]
    fn test_verify_dirty_writeback_timers_bound_nosync_window() {
        for (expire, wb, fails) in [
            ("1500", "500", 0),
            ("3000", "500", 0),
            ("3001", "500", 1),
            ("0", "500", 1),
            ("1500", "501", 1),
            ("1500", "0", 1),
        ] {
            let mut m = tuned();
            m.insert("vm.dirty_expire_centisecs", expire);
            m.insert("vm.dirty_writeback_centisecs", wb);
            assert_eq!(run(&m).failures, fails, "expire={expire} wb={wb}");
        }
    }

    #[test]
    fn test_verify_counts_every_failure_and_the_empty_kernel_fails_all() {
        let v = run(&BTreeMap::new());
        assert_eq!(v.failures, SCALAR_MINIMUMS.len() + 4);
        assert!(verdict(v.failures).starts_with("NOT APPLIED — 12 setting(s)"));
    }

    #[test]
    fn test_status_file_shape() {
        let v = run(&tuned());
        let text = status_file_text("2026-10-01T00:00:00Z", &v);
        let mut lines = text.lines();
        assert_eq!(
            lines.next(),
            Some(
                "2026-10-01T00:00:00Z: APPLIED — all kernel tuning verified for the 16-WebSocket feed"
            )
        );
        assert_eq!(lines.next(), Some(""));
        assert_eq!(
            lines.next(),
            Some("ok         net.core.rmem_max = 134217728")
        );
        assert!(text.ends_with('\n'));
        assert_eq!(row("BELOW", "x"), "BELOW      x");
        assert_eq!(row("UNREADABLE", "x"), "UNREADABLE x");
    }

    #[test]
    fn test_verify_this_host_reports_consistently() {
        let (failures, text) = verify_this_host();
        assert_eq!(
            failures == 0,
            text.contains("APPLIED —") && !text.contains("NOT APPLIED")
        );
    }

    #[test]
    fn test_chrony_summary() {
        let out = "Reference ID    : A9FEA97B (169.254.169.123)\nStratum         : 4\nSystem time     : 0.000001 seconds fast of NTP time\n";
        assert_eq!(
            summarise_chrony_tracking(out),
            "A9FEA97B (169.254.169.123); 0.000001 seconds fast of NTP time; "
        );
        assert_eq!(summarise_chrony_tracking(""), "");
    }

    #[test]
    fn test_default_route_iface() {
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                     ens34\t0010A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n\
                     ens34\t00000000\t0110A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0\n";
        assert_eq!(default_route_iface(table), Some("ens34".to_string()));
        let down = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
                    eth0\t00000000\t0110A8C0\t0002\t0\t0\t0\t00000000\n";
        assert_eq!(default_route_iface(down), None, "a route that is not up");
        assert_eq!(default_route_iface(""), None);
        assert_eq!(default_route_iface("Iface\nshort line\n"), None);
    }

    #[test]
    fn test_nic_irqs() {
        let interrupts = "           CPU0       CPU1\n\
                          \x20 24:       100        0   PCI-MSIX-0000:00:05.0   0-edge      ens34-mgmnt-intr-pci:0000:00:05.0\n\
                          \x20 25:       200        0   PCI-MSIX-0000:00:05.0   1-edge      ens34-Tx-Rx-0\n\
                          \x20 26:         1        0   PCI-MSIX   2-edge   nvme0q0\n\
                          NMI:          0          0   Non-maskable interrupts\n";
        assert_eq!(nic_irqs(interrupts, "ens34"), vec![24, 25]);
        assert!(nic_irqs(interrupts, "eth9").is_empty());
    }

    #[test]
    fn test_cpu_guard_plans() {
        let (a, m) = plan_cpu_guard(2, "0", false);
        assert_eq!(a, DropIn::Write(cpu_dropin_text(2)));
        assert!(m.contains("WARNING only 2 core(s)"));
        assert!(
            cpu_dropin_text(2).ends_with("AllowedCPUs=\n"),
            "empty assignment resets the list"
        );
        assert_eq!(
            plan_cpu_guard(0, "0", true).0,
            DropIn::Write(cpu_dropin_text(0))
        );
        let (a, m) = plan_cpu_guard(4, "0", true);
        assert_eq!(a, DropIn::Remove);
        assert!(m.contains("removed the CPU-confinement escape hatch"));
        let (a, m) = plan_cpu_guard(TV_APP_CPUS_MIN_CORES, "1", false);
        assert_eq!(a, DropIn::Keep);
        assert!(m.contains("IRQs on cpu 1"));
    }

    #[test]
    fn test_memory_inputs_parse_like_the_script() {
        let unit =
            "[Service]\nMemoryHigh=15G\n# MemoryHigh=99G\nMemoryHigh=20G\nMemoryHigh=2048M\n";
        assert_eq!(
            unit_memory_high_g(unit),
            Some(20),
            "last G-valued line wins"
        );
        assert_eq!(unit_memory_high_g("MemoryHigh=infinity\n"), None);
        assert_eq!(
            meminfo_total_kib("MemTotal:       32212254 kB\nMemFree: 1 kB\n"),
            Some(32_212_254)
        );
        assert_eq!(meminfo_total_kib("MemFree: 1 kB\n"), None);
    }

    #[test]
    fn test_questdb_share_matches_the_deploy_formula() {
        assert_eq!(questdb_share_g(1), 1, "floor 1");
        assert_eq!(questdb_share_g(8), 3);
        assert_eq!(questdb_share_g(30), 12);
        assert_eq!(questdb_share_g(64), 12, "cap 12");
    }

    #[test]
    fn test_memory_guard_never_touches_a_host_that_can_reach_the_unit_value() {
        // r8g.xlarge: 32 GiB nominal reads as 30 GiB; the unit's 20G is reachable.
        let (a, m) = plan_memory_guard(Some(20), 30, false);
        assert_eq!(a, DropIn::Keep);
        assert!(m.contains("is reachable, no drop-in needed"));
        let (a, m) = plan_memory_guard(Some(20), 30, true);
        assert_eq!(a, DropIn::Remove);
        assert!(m.contains("removed the memory escape hatch"));
    }

    #[test]
    fn test_memory_guard_lowers_an_unreachable_ceiling() {
        // 15 GiB host: 15 - 6 (QuestDB) - 1 = 8.
        let (a, m) = plan_memory_guard(Some(20), 15, false);
        let DropIn::Write(text) = a else {
            panic!("expected a write, got {a:?}");
        };
        assert!(text.ends_with("MemoryHigh=8G\n"), "{text}");
        assert!(m.contains("MemoryHigh lowered 20G -> 8G"));
        // Equal is unreachable too (`-lt` in the script).
        assert!(matches!(
            plan_memory_guard(Some(20), 20, false).0,
            DropIn::Write(_)
        ));
        // A tiny host never goes below 1 G.
        let DropIn::Write(text) = plan_memory_guard(Some(20), 1, false).0 else {
            panic!("expected a write");
        };
        assert!(text.ends_with("MemoryHigh=1G\n"));
    }

    #[test]
    fn test_plan_questdb_host_env_two_core_host_gets_a_satisfiable_cpuset() {
        // r8g.large: 2 vCPU / ~15 GiB usable. The compose default `2,3` does
        // not exist there; Docker would refuse to create tv-questdb.
        let next = plan_questdb_host_env(2, 15, "", true).expect("change");
        assert!(next.contains("TV_QDB_CPUSET=0-1\n"), "{next}");
        assert!(next.contains("TV_QDB_CPUS=2.0\n"), "{next}");
        assert!(next.contains("QDB_MEM_LIMIT=6g\n"), "{next}");
        // Idempotent: a second pass changes nothing.
        assert_eq!(plan_questdb_host_env(2, 15, &next, true), None);
    }

    #[test]
    fn test_plan_questdb_host_env_replaces_an_offline_cpuset_and_keeps_good_values() {
        let env = "TV_QDB_HTTP_BIND=0.0.0.0\nTV_QDB_CPUSET=2,3\nQDB_MEM_LIMIT=12g\n";
        let next = plan_questdb_host_env(2, 15, env, true).expect("change");
        assert!(next.contains("TV_QDB_HTTP_BIND=0.0.0.0\n"));
        assert!(next.contains("TV_QDB_CPUSET=0-1\n"));
        assert!(!next.contains("TV_QDB_CPUSET=2,3"));
        // Stale QDB_MEM_LIMIT exceeding questdb_share_g(15)=6g is clamped down to 6g.
        assert!(next.contains("QDB_MEM_LIMIT=6g\n"), "{next}");
        assert!(!next.contains("QDB_MEM_LIMIT=12g"));
        // An operator QDB_MEM_LIMIT <= questdb_share_g(15)=6g is preserved untouched.
        let valid_mem = "TV_QDB_CPUSET=0-1\nTV_QDB_CPUS=2.0\nQDB_MEM_LIMIT=4g\n";
        assert_eq!(plan_questdb_host_env(2, 15, valid_mem, true), None);
        // An operator value the host can satisfy is kept.
        let kept = plan_questdb_host_env(2, 15, "TV_QDB_CPUSET=1\nTV_QDB_CPUS=1.0\n", false);
        assert_eq!(kept, None);
        // A quota wider than the host is corrected.
        let wide = plan_questdb_host_env(2, 15, "TV_QDB_CPUSET=0-1\nTV_QDB_CPUS=3.0\n", false)
            .expect("change");
        assert!(wide.contains("TV_QDB_CPUS=2.0\n"));
    }

    #[test]
    fn test_wave54_t4g_large_8gib_clamps_stale_qdb_mem_and_keeps_ram_budget_safe() {
        // Real t4g.large reports MemTotal ~= 7.55-7.75 GiB (mem_kib ~ 7_969_177, mem_g = 7).
        // KiB formula MUST match deploy-aws.yml (`MEMKB * 4 / 10 / 1048576`) -> 3g so boot
        // host-tuning and deploy never flap 2g <-> 3g on live t4g.large.
        let t4g_real_kib: u64 = 7_969_177; // ~7.60 GiB
        assert_eq!(questdb_share_g_from_kib(t4g_real_kib), 3);
        assert_eq!(questdb_share_g_from_kib(8 * KIB_PER_GIB), 3);
        assert_eq!(questdb_share_g_from_kib(16 * KIB_PER_GIB), 6);
        assert_eq!(questdb_share_g_from_kib(32 * KIB_PER_GIB), 12);
        assert_eq!(questdb_share_g_from_kib(0), 1);

        // With 7.60 GiB (mem_g=7) and QDB=3g, MemoryHigh drops to 2G -> 3 + 0.5 + 2 = 5.5 GiB
        // leaving ~2.1 GiB free for AL2023 + Docker + CWAgent (zero swap, zero overcommit).
        let (real_action, real_msg) = plan_memory_guard_with_qdb(Some(20), 7, 3, false);
        let DropIn::Write(real_text) = real_action else {
            panic!("expected DropIn::Write on live 7.6 GiB t4g.large");
        };
        assert!(real_text.ends_with("MemoryHigh=2G\n"), "{real_text}");
        assert!(real_msg.contains("20G -> 2G"), "{real_msg}");

        // Direct KiB-share planner keeps 3g untouched on 7.6 GiB t4g.large (zero flap)
        // and clamps stale 6g down to 3g.
        assert_eq!(
            plan_questdb_host_env_with_share(
                2,
                7,
                Some(3),
                "TV_QDB_CPUSET=0-1\nTV_QDB_CPUS=2.0\nQDB_MEM_LIMIT=3g\n",
                false
            ),
            None
        );
        let clamped_real = plan_questdb_host_env_with_share(
            2,
            7,
            Some(3),
            "TV_QDB_CPUSET=0-1\nTV_QDB_CPUS=2.0\nQDB_MEM_LIMIT=6g\n",
            false,
        )
        .expect("stale 6g on live 7.6 GiB t4g.large must clamp to 3g");
        assert_eq!(dotenv_value(&clamped_real, "QDB_MEM_LIMIT"), Some("3g"));

        // Parser covers all Docker units, decimals, bare bytes, and rejects garbage.
        assert_eq!(parse_mem_limit_g("6g"), Some(6));
        assert_eq!(parse_mem_limit_g("6GB"), Some(6));
        assert_eq!(parse_mem_limit_g("6GiB"), Some(6));
        assert_eq!(parse_mem_limit_g("6144m"), Some(6));
        assert_eq!(parse_mem_limit_g("6144MiB"), Some(6));
        assert_eq!(parse_mem_limit_g("6.5g"), Some(7));
        assert_eq!(parse_mem_limit_g("6291456k"), Some(6));
        assert_eq!(parse_mem_limit_g("6442450944"), Some(6));
        assert_eq!(parse_mem_limit_g("0g"), Some(0));
        assert_eq!(parse_mem_limit_g("0m"), Some(0));
        assert_eq!(parse_mem_limit_g(""), None);
        assert_eq!(parse_mem_limit_g("garbage"), None);
        assert_eq!(parse_mem_limit_g("-1g"), None);
        assert_eq!(parse_mem_limit_g("NaNg"), None);
        assert_eq!(parse_mem_limit_g("1.2.3g"), None);
        assert_eq!(parse_mem_limit_g(&format!("{}g", "9".repeat(310))), None);
        assert_eq!(parse_mem_limit_g("99999999999999999999.5g"), None);
        assert_eq!(parse_mem_limit_g("3073m"), Some(4));
        assert_eq!(parse_mem_limit_g("1b"), Some(1));

        // Whole-GiB fallback path (mem_g = 7 and nominal mem_g = 8).
        for (mem_g, expected_qdb_g, expected_high_g) in [(7_u64, 2_u64, 3_u64), (8, 3, 3)] {
            assert_eq!(questdb_share_g(mem_g), expected_qdb_g);

            // Stale 6g, Docker unit variants, 0g/0m (Docker unlimited!), and garbage MUST clamp
            // fail-closed on both boot (set_mem_if_absent = false) and rebuild (= true).
            for stale in [
                "6g",
                "6G",
                "\"6g\"",
                "6gb",
                "6GiB",
                "6144m",
                "6144mb",
                "6.5g",
                "6291456k",
                "6442450944",
                "0g",
                "0m",
                "garbage",
            ] {
                let env = format!("TV_QDB_CPUSET=0-1\nTV_QDB_CPUS=2.0\nQDB_MEM_LIMIT={stale}\n");
                for set_if_absent in [false, true] {
                    let planned = plan_questdb_host_env(2, mem_g, &env, set_if_absent)
                        .unwrap_or_else(|| {
                            panic!(
                                "bad/stale QDB_MEM_LIMIT={stale} on {mem_g}G host must clamp (set_if_absent={set_if_absent})"
                            )
                        });
                    let want = format!("{expected_qdb_g}g");
                    assert_eq!(
                        dotenv_value(&planned, "QDB_MEM_LIMIT"),
                        Some(want.as_str()),
                        "mem_g={mem_g} stale={stale}: {planned}"
                    );
                    // Idempotent after clamping.
                    assert_eq!(
                        plan_questdb_host_env(2, mem_g, &planned, set_if_absent),
                        None
                    );
                }
            }

            // Valid operator values 1..=questdb_share_g(mem_g) stay untouched.
            for ok_g in 1..=expected_qdb_g {
                let ok_env = format!("TV_QDB_CPUSET=0-1\nTV_QDB_CPUS=2.0\nQDB_MEM_LIMIT={ok_g}g\n");
                assert_eq!(plan_questdb_host_env(2, mem_g, &ok_env, false), None);
                assert_eq!(plan_questdb_host_env(2, mem_g, &ok_env, true), None);
            }

            // App MemoryHigh drop-in leaves >= 1.1 GiB for AL2023 kernel + Docker + CWAgent
            // (QDB + 0.5g shm + MemoryHigh <= 6.5 GiB < 7.5 GiB; zero swap).
            let (action, msg) = plan_memory_guard(Some(20), mem_g, false);
            let DropIn::Write(text) = action else {
                panic!("expected DropIn::Write on {mem_g}G host, got {action:?}");
            };
            assert!(
                text.ends_with(&format!("MemoryHigh={expected_high_g}G\n")),
                "{text}"
            );
            assert!(msg.contains(&format!("20G -> {expected_high_g}G")), "{msg}");
            let committed_gib = expected_qdb_g as f64 + 0.5 + expected_high_g as f64;
            assert!(
                committed_gib <= 6.5,
                "mem_g={mem_g}: QDB({expected_qdb_g}) + shm(0.5) + MemoryHigh({expected_high_g}) = {committed_gib} GiB overcommits 8 GiB t4g.large"
            );
        }

        // `SMALL_HOST_MEM_MAX_G` (8 GiB) upper-boundary mutant killer: at mem_g = 9,
        // `OS_FLOOR_G = 1` applies (`9 - 3 - 1 = 5G`) instead of `SMALL_HOST_OS_FLOOR_G = 2`.
        let (action_9g, _) = plan_memory_guard(Some(20), 9, false);
        let DropIn::Write(text_9g) = action_9g else {
            panic!("expected DropIn::Write on 9G host, got {action_9g:?}");
        };
        assert!(text_9g.ends_with("MemoryHigh=5G\n"), "{text_9g}");

        // Larger 16 GiB host still keeps valid 3g untouched (cov_infra_host_misc contract).
        assert_eq!(
            plan_questdb_host_env(8, 16, "QDB_MEM_LIMIT=3g\n", true),
            None
        );
    }

    #[test]
    fn test_plan_questdb_host_env_core_isolation_puts_questdb_on_core_zero() {
        // Plan ITEM DT: the operator sets the switch; QuestDB gets core 0
        // alone and one worker of each kind.
        let env = "TV_QDB_CORE_ISOLATION=1\nTV_QDB_CPUSET=0-1\nTV_QDB_CPUS=2.0\n";
        let next = plan_questdb_host_env(2, 15, env, false).expect("change");
        for want in [
            "TV_QDB_CPUSET=0\n",
            "TV_QDB_CPUS=1.0\n",
            "TV_QDB_WAL_WORKERS=1\n",
            "TV_QDB_SHARED_WORKERS=1\n",
            "TV_QDB_CORE_ISOLATION_APPLIED=1\n",
        ] {
            assert!(next.contains(want), "{want} missing from {next}");
        }
        assert_eq!(dotenv_value(&next, "TV_QDB_CPUSET"), Some("0"));
        // The operator's own value is kept for the undo.
        assert_eq!(
            dotenv_value(&next, "TV_QDB_CORE_ISOLATION_WAS_TV_QDB_CPUSET"),
            Some("0-1")
        );
        // Idempotent.
        assert_eq!(plan_questdb_host_env(2, 15, &next, false), None);
        // `on` works the same.
        let on = plan_questdb_host_env(2, 15, "TV_QDB_CORE_ISOLATION=on\n", false).expect("change");
        assert!(on.contains("TV_QDB_CPUSET=0\n"));
    }

    // Regression: 2026-11-06 (PR DP-1) — core isolation set the shared pool
    // to 1, which pulled QuestDB's network pool down with it; one /exp export
    // then held the thread every ILP /write needed for 4-5 minutes.
    #[test]
    fn test_regression_dp1_core_isolation_never_shrinks_the_http_or_network_pool() {
        for (key, _) in QDB_CORE_ISOLATION_VALUES {
            assert_ne!(key, "TV_QDB_HTTP_WORKERS");
            assert_ne!(key, "TV_QDB_NETWORK_WORKERS");
        }
        let env = "TV_QDB_CORE_ISOLATION=1\nTV_QDB_HTTP_WORKERS=2\nTV_QDB_NETWORK_WORKERS=2\n";
        let next = plan_questdb_host_env(2, 15, env, false).expect("change");
        assert_eq!(dotenv_value(&next, "TV_QDB_HTTP_WORKERS"), Some("2"));
        assert_eq!(dotenv_value(&next, "TV_QDB_NETWORK_WORKERS"), Some("2"));
        let bare = plan_questdb_host_env(2, 15, "TV_QDB_CORE_ISOLATION=1\n", false).expect("on");
        assert!(!bare.contains("TV_QDB_HTTP_WORKERS"), "{bare}");
        assert!(!bare.contains("TV_QDB_NETWORK_WORKERS"), "{bare}");
    }

    #[test]
    fn test_plan_questdb_host_env_core_isolation_off_undoes_what_it_set() {
        let on = plan_questdb_host_env(2, 15, "TV_QDB_CORE_ISOLATION=1\n", false).expect("on");
        // The operator removes the switch: the applied values go and the
        // shared two-core set is planned again.
        let switched_off = on.replace("TV_QDB_CORE_ISOLATION=1\n", "");
        let back = plan_questdb_host_env(2, 15, &switched_off, false).expect("undo");
        assert!(back.contains("TV_QDB_CPUSET=0-1\n"), "{back}");
        assert!(back.contains("TV_QDB_CPUS=2.0\n"), "{back}");
        for gone in [
            "TV_QDB_WAL_WORKERS",
            "TV_QDB_SHARED_WORKERS",
            "TV_QDB_CORE_ISOLATION_APPLIED",
            "TV_QDB_CPUSET=0\n",
        ] {
            assert!(!back.contains(gone), "{gone} left in {back}");
        }
        assert_eq!(plan_questdb_host_env(2, 15, &back, false), None);
        // `0` means off too.
        let zero = switched_off.clone() + "TV_QDB_CORE_ISOLATION=0\n";
        assert!(plan_questdb_host_env(2, 15, &zero, false).is_some());
    }

    #[test]
    fn test_plan_questdb_host_env_core_isolation_off_restores_the_operators_own_values() {
        // The compose file documents rollbacks such as WAL_WORKERS=3 and
        // SHARED_WORKERS=0; switching isolation on and off must give them back.
        let before = "TV_QDB_HTTP_BIND=0.0.0.0\nTV_QDB_CPUSET=1\nTV_QDB_CPUS=1.0\n\
                      TV_QDB_WAL_WORKERS=3\nTV_QDB_SHARED_WORKERS=0\n";
        let on = plan_questdb_host_env(2, 15, &format!("{before}TV_QDB_CORE_ISOLATION=1\n"), false)
            .expect("on");
        assert!(on.contains("TV_QDB_WAL_WORKERS=1\n"), "{on}");
        assert!(
            on.contains("TV_QDB_CORE_ISOLATION_WAS_TV_QDB_WAL_WORKERS=3\n"),
            "{on}"
        );
        // A second pass while on keeps the saved values (not the applied ones).
        let again = plan_questdb_host_env(2, 15, &on, false);
        assert_eq!(again, None, "idempotent while on");
        let off = on.replace("TV_QDB_CORE_ISOLATION=1\n", "");
        let back = plan_questdb_host_env(2, 15, &off, false).expect("undo");
        for want in [
            "TV_QDB_HTTP_BIND=0.0.0.0\n",
            "TV_QDB_CPUSET=1\n",
            "TV_QDB_CPUS=1.0\n",
            "TV_QDB_WAL_WORKERS=3\n",
            "TV_QDB_SHARED_WORKERS=0\n",
        ] {
            assert!(back.contains(want), "{want} missing from {back}");
        }
        assert!(!back.contains("TV_QDB_CORE_ISOLATION_"), "{back}");
        assert_eq!(plan_questdb_host_env(2, 15, &back, false), None);
    }

    #[test]
    fn test_plan_questdb_host_env_core_isolation_never_undone_on_an_unknown_core_count() {
        let on = plan_questdb_host_env(2, 15, "TV_QDB_CORE_ISOLATION=1\n", false).expect("on");
        let off = on.replace("TV_QDB_CORE_ISOLATION=1\n", "");
        // cores == 0: the host could not be read; removing the cpuset here
        // would leave compose's `2,3` default on a 2-core host.
        assert_eq!(plan_questdb_host_env(0, 15, &off, false), None);
    }

    #[test]
    fn test_plan_questdb_host_env_core_isolation_reads_a_quoted_switch() {
        for quoted in ["\"1\"", "'on'"] {
            let env = format!("TV_QDB_CORE_ISOLATION={quoted}\n");
            let next = plan_questdb_host_env(2, 15, &env, false).expect("on");
            assert!(next.contains("TV_QDB_CPUSET=0\n"), "{quoted}: {next}");
        }
    }

    #[test]
    fn test_plan_questdb_host_env_core_isolation_ignored_off_two_or_three_cores() {
        // A 4-core host is already partitioned by the compose default.
        assert_eq!(
            plan_questdb_host_env(4, 30, "TV_QDB_CORE_ISOLATION=1\n", false),
            None
        );
        // One core: there is no second core to isolate on; the normal plan.
        let one = plan_questdb_host_env(1, 4, "TV_QDB_CORE_ISOLATION=1\n", false).expect("plan");
        assert!(one.contains("TV_QDB_CPUSET=0\n"));
        assert!(!one.contains("TV_QDB_CORE_ISOLATION_APPLIED"));
    }

    #[test]
    fn test_plan_questdb_host_env_with_unit_switch_applies_without_writing_the_switch() {
        let base = "TV_QDB_HTTP_BIND=0.0.0.0\nTV_QDB_CPUSET=0-1\nTV_QDB_CPUS=2.0\n";
        let on = plan_questdb_host_env_with_unit_switch(2, 15, base, false, Some("1")).expect("on");
        assert_eq!(dotenv_value(&on, "TV_QDB_CPUSET"), Some("0"));
        assert_eq!(dotenv_value(&on, QDB_CORE_ISOLATION_KEY), None, "{on}");
        assert!(on.contains("TV_QDB_HTTP_BIND=0.0.0.0\n"));
        // Idempotent while the unit keeps the switch.
        assert_eq!(
            plan_questdb_host_env_with_unit_switch(2, 15, &on, false, Some("1")),
            None
        );
        // The unit line removed: the next run undoes exactly what it set.
        let off = plan_questdb_host_env_with_unit_switch(2, 15, &on, false, None).expect("undo");
        assert_eq!(off, base);
        // A `0` in the unit is off too.
        assert_eq!(
            plan_questdb_host_env_with_unit_switch(2, 15, &on, false, Some("0")).as_deref(),
            Some(base)
        );
    }

    #[test]
    fn test_plan_questdb_host_env_with_unit_switch_an_env_file_line_wins() {
        let base = "TV_QDB_CPUSET=0-1\nTV_QDB_CPUS=2.0\nTV_QDB_CORE_ISOLATION=0\n";
        assert_eq!(
            plan_questdb_host_env_with_unit_switch(2, 15, base, false, Some("1")),
            None,
            "an operator's own line in the .env overrides the unit"
        );
        // No unit value: exactly the plain planner.
        assert_eq!(
            plan_questdb_host_env_with_unit_switch(2, 15, "", true, None),
            plan_questdb_host_env(2, 15, "", true)
        );
        // A 4-core host ignores it.
        assert_eq!(
            plan_questdb_host_env_with_unit_switch(4, 30, "", false, Some("1")),
            None
        );
    }

    #[test]
    fn test_dotenv_remove_removes_only_that_key() {
        let text = "A=1\nAB=2\nA=3\nB=4\n";
        assert_eq!(dotenv_remove(text, "A"), "AB=2\nB=4\n");
    }

    #[test]
    fn test_plan_questdb_host_env_leaves_a_four_core_host_and_unknown_hosts_alone() {
        assert_eq!(plan_questdb_host_env(4, 30, "", false), None);
        assert_eq!(plan_questdb_host_env(0, 0, "", true), None);
        // The every-boot call (set_mem_if_absent = false) never adds the mem line.
        assert_eq!(plan_questdb_host_env(4, 30, "", false), None);
        assert_eq!(
            plan_questdb_host_env(1, 3, "", false).as_deref(),
            Some("TV_QDB_CPUSET=0\nTV_QDB_CPUS=1.0\n")
        );
    }

    #[test]
    fn test_cpuset_cpus_parses_both_syntaxes() {
        assert_eq!(cpuset_cpus("2,3"), Some(vec![2, 3]));
        assert_eq!(cpuset_cpus("0-1"), Some(vec![0, 1]));
        assert_eq!(cpuset_cpus("0,2-3"), Some(vec![0, 2, 3]));
        assert_eq!(cpuset_cpus(""), None);
        assert_eq!(cpuset_cpus("3-1"), None);
        assert_eq!(cpuset_cpus("x"), None);
    }

    #[test]
    fn test_memory_guard_skips_on_unreadable_input() {
        let (a, m) = plan_memory_guard(None, 30, true);
        assert_eq!(a, DropIn::Keep);
        assert!(m.contains("SKIPPED (unit MemoryHigh='unreadable', MemTotal=30G)"));
        let (a, m) = plan_memory_guard(Some(20), 0, true);
        assert_eq!(a, DropIn::Keep);
        assert!(m.contains("MemoryHigh='20', MemTotal=0G"));
    }

    #[test]
    fn test_apply_dropin_writes_once_and_removes() {
        let dir = std::env::temp_dir().join(format!("tv-host-tuning-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("guard.conf");
        let p = path.to_string_lossy().into_owned();
        apply_dropin(&p, &DropIn::Write("a\n".to_string()));
        assert_eq!(std::fs::read_to_string(&path).ok().as_deref(), Some("a\n"));
        apply_dropin(&p, &DropIn::Write("a\n".to_string()));
        apply_dropin(&p, &DropIn::Keep);
        assert!(path.exists());
        apply_dropin(&p, &DropIn::Remove);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_env_override_treats_empty_as_unset() {
        assert_eq!(non_empty_or(None, "0"), "0");
        assert_eq!(non_empty_or(Some(String::new()), "0"), "0");
        assert_eq!(non_empty_or(Some("  ".to_string()), "on"), "on");
        assert_eq!(non_empty_or(Some(" 1 ".to_string()), "0"), "1");
        assert_eq!(non_empty_or(Some("off".to_string()), "on"), "off");
    }

    #[test]
    fn test_process_helpers() {
        // Only allowlisted programs may be spawned anywhere in the workspace
        // (browser_surface_and_toolchain_guard), so the failure cases use a
        // spawn that cannot start (a working directory that does not exist)
        // and a git invocation that exits non-zero.
        let unstartable = || {
            let mut command = Command::new("/usr/bin/true");
            command.current_dir("/nonexistent-tv-d6b");
            command
        };
        assert!(!command_succeeds(&mut unstartable()));
        assert!(!command_exists(&mut unstartable()));
        assert_eq!(command_stdout(&mut unstartable()), None);
        assert!(command_exists(&mut Command::new("/usr/bin/true")));
        assert!(command_succeeds(&mut Command::new("/usr/bin/true")));
        assert!(!command_succeeds(
            Command::new("git").args(["--tv-no-such-flag-d6b"])
        ));
        assert_eq!(
            command_stdout(Command::new("git").args(["--tv-no-such-flag-d6b"])),
            None
        );
        assert!(command_stdout(Command::new("git").args(["--version"])).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn test_write_file_nofollow_refuses_symlinks() {
        let dir =
            std::env::temp_dir().join(format!("tv-host-tuning-nofollow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let target = dir.join("target.txt");
        let link = dir.join("link.txt");
        std::fs::write(&target, b"keep-me").expect("seed target");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");

        let err = write_file_nofollow(&link, b"clobbered").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            std::fs::read_to_string(&target).expect("read target"),
            "keep-me",
            "symlink target must remain untouched"
        );

        let err = read_file_nofollow(&link).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        // Intermediate directory symlink must also be refused for both read and write.
        let real_sub = dir.join("real_sub");
        std::fs::create_dir_all(&real_sub).expect("create real_sub");
        let link_sub = dir.join("link_sub");
        std::os::unix::fs::symlink(&real_sub, &link_sub).expect("create dir symlink");
        let via_link_dir = link_sub.join("secret.txt");
        assert_eq!(
            write_file_nofollow(&via_link_dir, b"x").unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            read_file_nofollow(&via_link_dir).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );

        // Non-regular files (directories) must be refused on both read and write.
        assert_eq!(
            write_file_nofollow(&real_sub, b"x").unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            read_file_nofollow(&real_sub).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );

        let regular = dir.join("regular.txt");
        write_file_nofollow(&regular, b"ok").expect("regular file write");
        assert_eq!(
            read_file_nofollow(&regular).expect("read regular via nofollow"),
            "ok"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_read_file_nofollow_reads_regular_file_and_refuses_missing_and_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "tv-read-nofollow-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).expect("create tempdir");
        let regular = dir.join("value.txt");
        std::fs::write(&regular, "12345\n").expect("write regular file");
        assert_eq!(
            read_file_nofollow(&regular).expect("regular file must read"),
            "12345\n"
        );
        assert!(
            read_file_nofollow(&dir.join("missing.txt")).is_err(),
            "missing file must return Err"
        );
        #[cfg(unix)]
        {
            let link = dir.join("link.txt");
            std::os::unix::fs::symlink(&regular, &link).expect("create symlink");
            assert!(
                read_file_nofollow(&link).is_err(),
                "symlink must be refused by O_NOFOLLOW"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
