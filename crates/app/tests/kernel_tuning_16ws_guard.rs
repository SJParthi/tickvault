//! Guard: the kernel tuning must keep fitting the LOCKED instance and the
//! SIXTEEN WebSockets it is sized for.
//!
//! ## The rot this exists to stop
//!
//! `QDB_MEM_LIMIT` sat at `1g` for weeks after the host grew — sized for a
//! 4-SID universe, silently starving a machine with four times the RAM. Nothing
//! failed; the number just stopped meaning anything. Kernel tuning rots the same
//! way and worse, because its failure mode is *dropped market data* rather than
//! a slow query: when the receive queue fills, TCP shrinks the advertised window
//! and the SERVER discards updates. No write-ahead log, ring buffer or spill
//! file can recover data that never arrived.
//!
//! The specific rot already caught once: `99-tickvault-net.conf` carried a
//! warning block ending "do not bring up all 16 connections on a 4 GiB box",
//! written when the box was t4g.medium. The instance lock moved to r8g.xlarge
//! (4 vCPU / 32 GiB) on 2026-08-08 and the warning stayed — so the file told
//! anyone reading it that the 16-socket revival was unsafe, when the arithmetic
//! that made it unsafe no longer applied.
//!
//! ## How this guard avoids being rot itself
//!
//! It does not hardcode the budget. It RECOMPUTES it every run from the three
//! files that actually decide it:
//!
//! - `deploy/aws/sysctl/99-tickvault-net.conf`  — the per-socket ceiling
//! - `deploy/docker/docker-compose.yml`         — QuestDB's memory cap
//! - `deploy/aws/terraform/variables.tf`        — the locked instance type
//!
//! Change any one of them in a direction that breaks the fit and this fails.
//! The only hardcoded input is the instance-type → RAM table, which is a
//! property of AWS, not of this repo.

use std::path::PathBuf;
use std::process::Command;

// ---------------------------------------------------------------------------
// The 16 sockets, from websocket-connection-scope-lock.md (operator, 2026-08-09)
// ---------------------------------------------------------------------------

/// 5 main-feed + 5 depth-20 + 5 depth-200 + 1 order-update, on the PRIMARY account.
const AUTHORIZED_WEBSOCKETS: u64 = 16;

/// The second, depth-only Dhan account (websocket-connection-scope-lock.md
/// § "2026-09-26 — A SECOND DHAN ACCOUNT"): 5 depth-20 + 5 depth-200 more.
/// It ships OFF. Its sockets count toward the budget below only when the
/// terraform switch `dhan_depth_account_enabled` defaults to `true`, which is
/// exactly the moment they can exist.
const DEPTH_ACCOUNT_WEBSOCKETS: u64 = 10;

/// Dhan pings every 10 s and CLOSES if the client has not answered within 40 s.
/// Documented for BOTH the live feed (`docs/dhan-ref/03`) and full market depth
/// (`docs/dhan-ref/04`), so it binds all fifteen market-data sockets.
const DHAN_PING_DEADLINE_SECS: u64 = 40;

/// The app's own idle-reconnect trigger (`websocket/idle_watchdog`).
const APP_IDLE_WATCHDOG_SECS: u64 = 27;

/// RAM per instance type, in GiB. A property of AWS, not of this repo — the only
/// hardcoded input here, and the reason a type not in this table is a hard fail
/// rather than a guess.
const INSTANCE_RAM_GIB: &[(&str, u64)] = &[
    ("t4g.medium", 4),
    ("t4g.large", 8),
    ("m8g.large", 8),
    ("r8g.large", 16),
    ("r8g.xlarge", 32),
    ("r8g.2xlarge", 64),
];

/// Everything on the host that is NOT QuestDB and NOT socket buffers, at the TOP
/// of its range, in GiB. Sourced from the sizing table in
/// `deploy/aws/terraform/variables.tf` and `daily-universe-scope-expansion`
/// §7 Rule 2: a day of ticks resident (7.2) + app remainder (4.0) + OS and page
/// cache (4.0) + candle slots and seal ring (0.1) = 15.3, ROUNDED UP to 16.
///
/// Deliberately the WORST case, and deliberately rounded against ourselves. A
/// budget that only balances on optimistic assumptions is not a budget. This is
/// why the total here (30 GiB) is slightly above the 29.3 GiB the conf file
/// states: the conf shows the real arithmetic, the guard leaves no rounding
/// slack to hide in.
///
/// **2026-10-22 (operator Quote 38, "Re-size from measured use"): 16 → 6.**
/// The 16 above was a sum of ASSUMED rows sized for the 32 GiB box and does not
/// fit the 16 GiB r8g.large at all. The owner chose to re-derive it from
/// measurement: 2 × the highest whole-box use measured (about 3 GB, 2026-10-21,
/// app running). Assumed until a full trading day is measured on r8g.large.
///
/// **2026-12-30 (operator Quote 73, t4g.large 8 GiB / paused tier): 6 → 3.**
/// With equities, stock F&O, SENSEX F&O, and MCX paused (3 MainFeed sockets),
/// `host_tuning.rs` pins `QDB_MEM_LIMIT=3g` and systemd `MemoryHigh=3G`. That
/// bounds App + OS worst-case at 3 GiB so 16 × 64 MiB (1 GiB) + 3 GiB QDB +
/// 3 GiB App+OS = 7 GiB of 8 GiB (1 GiB spare), while 26 sockets = 7.625 GiB
/// (< 1 GiB spare) continues to gate the depth account OFF.
const NON_QUESTDB_NON_SOCKET_GIB_HIGH: u64 = 3;

const SYSCTL_CONF: &str = "deploy/aws/sysctl/99-tickvault-net.conf";
const VERIFIER: &str = "crates/app/src/host_tuning.rs";
/// How the boot unit invokes the verifier (audit D6b, 2026-10-01).
const VERIFIER_CALL: &str = "tickvault-host host-tuning verify";
const USER_DATA: &str = "deploy/aws/terraform/user-data.sh.tftpl";
const COMPOSE: &str = "deploy/docker/docker-compose.yml";
const TF_VARS: &str = "deploy/aws/terraform/variables.tf";

fn repo_root() -> PathBuf {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .expect("kernel_tuning_16ws_guard: `git rev-parse` failed (needs a git checkout)");
    assert!(out.status.success(), "not a git checkout");
    PathBuf::from(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel))
        .unwrap_or_else(|e| panic!("kernel_tuning_16ws_guard: cannot read {rel}: {e}"))
}

/// Pull `key = value` out of a sysctl conf, ignoring `#` comments.
///
/// A commented-out setting must read as ABSENT, not as set — otherwise the
/// rationale prose in that file (which quotes every value it explains) would
/// satisfy checks the live settings no longer do.
fn sysctl_value(conf: &str, key: &str) -> Option<u64> {
    conf.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .find_map(|line| {
            let (k, v) = line.split_once('=')?;
            (k.trim() == key).then(|| v.trim().parse::<u64>().ok())?
        })
}

/// Parse a docker `mem_limit: ${VAR:-12g}` default into bytes.
fn compose_mem_limit_bytes(compose: &str, service_hint: &str) -> Option<u64> {
    let idx = compose.find(service_hint)?;
    let rest = &compose[idx..];
    let line = rest
        .lines()
        .find(|l| l.trim_start().starts_with("mem_limit:"))?;
    // Take the text after the last `-` (the shell default) or after the colon.
    let raw = line
        .rsplit_once(":-")
        .map(|(_, r)| r.trim_end_matches(['}', ' ']))
        .unwrap_or_else(|| line.split_once("mem_limit:").map_or("", |(_, r)| r).trim());
    let raw = raw.trim();
    let (digits, unit) = raw.split_at(raw.find(|c: char| !c.is_ascii_digit())?);
    let n: u64 = digits.parse().ok()?;
    match unit.trim().to_ascii_lowercase().as_str() {
        "g" | "gb" | "gi" | "gib" => Some(n * 1024 * 1024 * 1024),
        "m" | "mb" | "mi" | "mib" => Some(n * 1024 * 1024),
        _ => None,
    }
}

/// Pull the terraform `instance_type` default.
fn locked_instance_type(tf: &str) -> Option<String> {
    let idx = tf.find("variable \"instance_type\"")?;
    let rest = &tf[idx..];
    let line = rest
        .lines()
        .find(|l| l.trim_start().starts_with("default"))?;
    let (_, v) = line.split_once('=')?;
    Some(v.trim().trim_matches('"').to_string())
}

/// The terraform `dhan_depth_account_enabled` default. Absent or unparseable
/// reads as `true` — fail-closed: a switch this guard cannot read must not be
/// allowed to hide ten sockets from the budget.
fn depth_account_enabled_default(tf: &str) -> bool {
    let Some(idx) = tf.find("variable \"dhan_depth_account_enabled\"") else {
        return true;
    };
    let rest = &tf[idx..];
    let block_end = rest[1..].find("variable \"").map_or(rest.len(), |n| n + 1);
    let Some(line) = rest[..block_end]
        .lines()
        .find(|l| l.trim_start().starts_with("default"))
    else {
        return true;
    };
    line.split_once('=')
        .is_none_or(|(_, v)| v.trim() != "false")
}

/// Sockets that can exist at once: the primary account's 16, plus the depth
/// account's 10 when its switch is on.
fn authorized_websockets(tf: &str) -> u64 {
    if depth_account_enabled_default(tf) {
        AUTHORIZED_WEBSOCKETS + DEPTH_ACCOUNT_WEBSOCKETS
    } else {
        AUTHORIZED_WEBSOCKETS
    }
}

const GIB: u64 = 1024 * 1024 * 1024;

// ---------------------------------------------------------------------------
// The arithmetic — the whole point of this file
// ---------------------------------------------------------------------------

#[test]
fn sixteen_sockets_of_receive_buffer_fit_the_locked_instance() {
    let conf = read(SYSCTL_CONF);
    let rmem_max = sysctl_value(&conf, "net.core.rmem_max")
        .expect("99-tickvault-net.conf no longer sets net.core.rmem_max");

    let instance = locked_instance_type(&read(TF_VARS))
        .expect("variables.tf no longer declares an instance_type default");
    let host_gib = INSTANCE_RAM_GIB
        .iter()
        .find(|(name, _)| *name == instance)
        .map(|(_, gib)| *gib)
        .unwrap_or_else(|| {
            panic!(
                "instance type `{instance}` is not in this guard's RAM table. \
                 Add it WITH its real GiB — the socket-buffer budget below is \
                 meaningless without knowing how much RAM the box has, and \
                 guessing is how the QDB_MEM_LIMIT=1g rot happened."
            )
        });

    // Worst case: every authorized socket pinned at the per-socket ceiling.
    let sockets = authorized_websockets(&read(TF_VARS));
    let socket_worst_case = rmem_max * sockets;

    let questdb = compose_mem_limit_bytes(&read(COMPOSE), "tv-questdb")
        .expect("docker-compose.yml no longer declares a QuestDB mem_limit default");

    let total = socket_worst_case + questdb + NON_QUESTDB_NON_SOCKET_GIB_HIGH * GIB;
    let host = host_gib * GIB;

    assert!(
        total <= host,
        "MEMORY BUDGET BLOWN on {instance} ({host_gib} GiB).\n\
         \n\
           {sockets} sockets x {per} MiB per-socket ceiling = {sock} MiB\n\
           QuestDB container cap                           = {qdb} MiB\n\
           App + OS + page cache, worst case               = {other} MiB\n\
           ------------------------------------------------------------\n\
           TOTAL                                           = {tot} MiB\n\
           HOST                                            = {hst} MiB\n\
         \n\
         One of four things changed: the instance shrank, QuestDB's cap grew, \
         the per-socket ceiling grew, or the authorized socket count grew. \
         Whichever it was, the kernel can now be asked for more receive buffer \
         than the box has — and the way that failure presents is DROPPED MARKET \
         DATA at the 09:15 open, not an OOM you can read in a log.\n\
         \n\
         The fix is NOT to lower rmem_max blindly: that caps the single-socket \
         burst absorption the file exists to provide. Set SO_RCVBUF per \
         connection app-side to (budget / actual connection count) so the total \
         is bounded by design (PR #1738), or move to a bigger instance under a \
         dated operator quote.",
        per = rmem_max / (1024 * 1024),
        sock = socket_worst_case / (1024 * 1024),
        qdb = questdb / (1024 * 1024),
        other = NON_QUESTDB_NON_SOCKET_GIB_HIGH * 1024,
        tot = total / (1024 * 1024),
        hst = host / (1024 * 1024),
    );

    // The budget must not merely fit — it must fit with room the operator can
    // see. A budget that balances to the last byte is one rounding error from
    // an OOM kill of QuestDB mid-session.
    let headroom = host - total;
    assert!(
        headroom >= GIB,
        "budget fits {instance} with only {} MiB of headroom — under 1 GiB is \
         not a margin, it is a coincidence",
        headroom / (1024 * 1024)
    );
}

/// 2026-09-26: the scope lock REJECTS "defaulting the depth account on before
/// the 26-socket sizing is recorded". This is where it is recorded, and this
/// test keeps the record honest: the conf file must state the 26-socket
/// arithmetic, and while that arithmetic does not leave the same 1 GiB
/// headroom the 16-socket budget must, the switch must stay off.
#[test]
fn the_twenty_six_socket_budget_is_recorded_and_gates_the_depth_account() {
    let conf = read(SYSCTL_CONF);
    assert!(
        conf.contains("26 sockets x 64 MiB ceiling = 1.625 GiB"),
        "99-tickvault-net.conf must record the 26-socket arithmetic for the \
         second, depth-only Dhan account (websocket-connection-scope-lock.md \
         § 2026-09-26)"
    );

    let rmem_max = sysctl_value(&conf, "net.core.rmem_max").expect("no rmem_max");
    let instance = locked_instance_type(&read(TF_VARS)).expect("no instance_type default");
    let host_gib = INSTANCE_RAM_GIB
        .iter()
        .find(|(name, _)| *name == instance)
        .map(|(_, gib)| *gib)
        .expect("instance type is in the RAM table (the budget test above pins this)");
    let questdb = compose_mem_limit_bytes(&read(COMPOSE), "tv-questdb").expect("no QuestDB cap");
    let total = rmem_max * (AUTHORIZED_WEBSOCKETS + DEPTH_ACCOUNT_WEBSOCKETS)
        + questdb
        + NON_QUESTDB_NON_SOCKET_GIB_HIGH * GIB;
    let host = host_gib * GIB;
    let fits_with_headroom = total + GIB <= host;

    if !fits_with_headroom {
        assert!(
            !depth_account_enabled_default(&read(TF_VARS)),
            "the depth account is switched on, but 26 sockets x {} MiB + QuestDB \
             {} MiB + {} MiB worst case = {} MiB leaves under 1 GiB of the {} MiB \
             host. Bound the total first (per-connection SO_RCVBUF, or a smaller \
             QuestDB cap), then switch the account on.",
            rmem_max / (1024 * 1024),
            questdb / (1024 * 1024),
            NON_QUESTDB_NON_SOCKET_GIB_HIGH * 1024,
            total / (1024 * 1024),
            host / (1024 * 1024),
        );
    }
}

#[test]
fn sysctl_file_names_the_locked_instance_it_was_sized_for() {
    // Without this, an instance change leaves the file's arithmetic silently
    // describing a machine that no longer exists — exactly the state the
    // 4 GiB warning block was found in.
    let conf = read(SYSCTL_CONF);
    let instance = locked_instance_type(&read(TF_VARS)).expect("no instance_type default");
    assert!(
        conf.contains(&instance),
        "99-tickvault-net.conf does not mention the locked instance type \
         `{instance}`. Its memory budget is stated per-host, so it must name \
         the host it was computed for; otherwise the next instance change \
         leaves the arithmetic quietly wrong."
    );
}

#[test]
fn the_retired_four_gib_warning_is_not_resurrected() {
    // The literal rot this guard was written after. Kept as its own assertion
    // because a future merge could re-introduce the block wholesale.
    let conf = read(SYSCTL_CONF);
    assert!(
        !conf.contains("do not bring up all 16 connections"),
        "99-tickvault-net.conf still carries the retired t4g.medium (4 GiB) \
         warning against bringing up all 16 connections. That arithmetic was \
         superseded by the r8g.xlarge lock (2026-08-08). A stale prohibition is \
         as damaging as a stale permission: it makes the operator distrust the \
         file, or blocks authorized work for a reason that no longer holds."
    );
}

#[test]
fn keepalive_ladder_outlasts_both_application_deadlines() {
    let conf = read(SYSCTL_CONF);
    let time = sysctl_value(&conf, "net.ipv4.tcp_keepalive_time").expect("no keepalive_time");
    let intvl = sysctl_value(&conf, "net.ipv4.tcp_keepalive_intvl").expect("no keepalive_intvl");
    let probes = sysctl_value(&conf, "net.ipv4.tcp_keepalive_probes").expect("no keepalive_probes");
    let ladder = time + intvl * probes;

    assert!(
        ladder > DHAN_PING_DEADLINE_SECS,
        "TCP keepalive declares a dead peer after {ladder}s, which is at or \
         inside Dhan's {DHAN_PING_DEADLINE_SECS}s ping deadline. The kernel \
         would tear down sockets the application layer was still managing, \
         turning one recoverable stall into a simultaneous reconnect storm \
         across all {AUTHORIZED_WEBSOCKETS} connections."
    );
    assert!(
        ladder > APP_IDLE_WATCHDOG_SECS,
        "keepalive ladder ({ladder}s) races the app's {APP_IDLE_WATCHDOG_SECS}s \
         idle watchdog — the app must always detect and re-dial on its own terms"
    );
    assert!(
        time <= 7200 / 2,
        "keepalive_time = {time}s is at or near the stock 7200s default, which \
         leaves the half-open-path backstop effectively disabled. Bigger is NOT \
         better for this one setting."
    );
}

// ---------------------------------------------------------------------------
// The verifier — a check nobody runs is not a check
// ---------------------------------------------------------------------------

#[test]
fn user_data_runs_the_verifier_after_applying_the_sysctl_file() {
    // 2026-08-15 — this chain MOVED from user-data into
    // tickvault-host-tuning.service. user-data runs once per instance; the box
    // restarts every weekday, so the tuning it applied was silently stale on
    // every boot after the first. The unit re-applies it every boot.
    //
    // 2026-10-01 (audit D6b) — the verifier is now `tickvault host-tuning
    // verify`, a subcommand of the app binary, not a shell script.
    //
    // The invariant is unchanged and still fully enforced — install, then
    // apply, then verify, in that order. Verifying BEFORE applying would
    // describe the pre-tuning kernel, which is exactly the false-OK this chain
    // exists to prevent, so the ORDER check is kept verbatim.
    let unit = read("deploy/systemd/tickvault-host-tuning.service");

    assert!(
        unit.contains("99-tickvault-net.conf"),
        "the boot unit no longer installs the sysctl file"
    );
    assert!(
        unit.contains(VERIFIER_CALL),
        "the boot unit no longer runs `{VERIFIER_CALL}`. Applying tuning \
         without verifying it lands is the false-OK this whole chain exists to \
         prevent."
    );

    let apply = unit
        .find("sysctl --system")
        .expect("the boot unit no longer applies sysctls");
    let verify = unit
        .find(VERIFIER_CALL)
        .expect("no verifier call in the boot unit");
    assert!(
        apply < verify,
        "the boot unit verifies the tuning BEFORE applying it — the verdict \
         would describe the pre-tuning kernel"
    );

    // And the unit must actually be reachable on a fresh instance, or the
    // whole chain above is inert code on disk.
    let ud = read(USER_DATA);
    assert!(
        ud.contains("systemctl enable tickvault-host-tuning"),
        "user-data no longer enables the host-tuning unit, so none of the \
         install/apply/verify chain above ever runs on a fresh instance"
    );
}

#[test]
fn verifier_checks_every_load_bearing_setting_the_sysctl_file_sets() {
    // The original user-data check read ONE value (rmem_max) and reported
    // "APPLIED". Eight of the nine settings could have silently defaulted
    // behind a green verdict. This pins that the verifier's coverage tracks
    // the file it verifies.
    let verifier = read(VERIFIER);
    for key in [
        "net.core.rmem_max",
        "net.core.rmem_default",
        "net.core.wmem_max",
        "net.core.netdev_max_backlog",
        "net.core.netdev_budget",
        "net.core.somaxconn",
        "net.ipv4.tcp_keepalive_time",
        "net.ipv4.tcp_rmem",
        "vm.max_map_count",
        "vm.min_free_kbytes",
    ] {
        assert!(
            verifier.contains(key),
            "{VERIFIER} does not check `{key}`, but 99-tickvault-net.conf sets \
             it. A verifier that covers a subset reports success it has not \
             established."
        );
    }
}

#[test]
fn verifier_exits_nonzero_when_the_kernel_is_untuned() {
    // Runs the real check against THIS host, which is a stock CI container and
    // therefore genuinely untuned. If it ever reported zero failures here it
    // would be reporting a tuning that provably is not present.
    let (failures, report) = tickvault_app::host_tuning::verify_this_host();

    // A tuned host would legitimately pass; only assert the failure shape when
    // this host is actually untuned, so the guard cannot false-fail on a box
    // that has the settings applied.
    if report.contains("BELOW") || report.contains("UNREADABLE") {
        assert!(
            failures > 0,
            "the verifier reported settings BELOW target yet counted no failure — \
             the non-zero exit is the only part of this a caller can act on:\n{report}"
        );
        assert!(
            report.contains("NOT APPLIED"),
            "a failing verification must say so in plain words, not just in an \
             exit code nobody reads:\n{report}"
        );
    } else {
        assert_eq!(failures, 0, "no failures reported yet counted some");
    }
}

// ---------------------------------------------------------------------------
// Parser self-tests — a silent parse failure makes every assertion above vacuous
// ---------------------------------------------------------------------------

#[test]
fn parsers_are_self_tested() {
    let conf = "# net.core.rmem_max = 1\nnet.core.rmem_max = 134217728\nx = 5\n";
    assert_eq!(sysctl_value(conf, "net.core.rmem_max"), Some(134_217_728));
    assert_eq!(sysctl_value(conf, "absent.key"), None);
    assert_eq!(
        sysctl_value("# net.core.rmem_max = 999\n", "net.core.rmem_max"),
        None,
        "a commented line must not read as a setting — the conf file quotes \
         every value it explains in prose"
    );

    let compose = "  tv-questdb:\n    image: x\n    mem_limit: ${QDB_MEM_LIMIT:-12g}\n";
    assert_eq!(
        compose_mem_limit_bytes(compose, "tv-questdb"),
        Some(12 * GIB)
    );
    assert_eq!(
        compose_mem_limit_bytes("  tv-questdb:\n    mem_limit: 512m\n", "tv-questdb"),
        Some(512 * 1024 * 1024)
    );
    assert_eq!(compose_mem_limit_bytes("nothing here", "tv-questdb"), None);

    let tf = "variable \"instance_type\" {\n  type = string\n  default = \"r8g.xlarge\"\n}\n";
    assert_eq!(locked_instance_type(tf), Some("r8g.xlarge".to_string()));
    assert_eq!(locked_instance_type("variable \"other\" {}"), None);

    let off = "variable \"dhan_depth_account_enabled\" {\n  type = bool\n  default = false\n}\n\
               variable \"next\" {\n  default = true\n}\n";
    assert!(!depth_account_enabled_default(off));
    assert_eq!(authorized_websockets(off), 16);
    let on = "variable \"dhan_depth_account_enabled\" {\n  type = bool\n  default = true\n}\n";
    assert!(depth_account_enabled_default(on));
    assert_eq!(authorized_websockets(on), 26);
    // Fail-closed: a switch the guard cannot find or read counts as ON, and
    // the NEXT variable's default must never be read as this one's.
    assert!(depth_account_enabled_default("variable \"other\" {}"));
    let no_default = "variable \"dhan_depth_account_enabled\" {\n  type = bool\n}\n\
                      variable \"next\" {\n  default = false\n}\n";
    assert!(depth_account_enabled_default(no_default));
    // The live file ships the account OFF.
    assert!(!depth_account_enabled_default(&read(TF_VARS)));
}
