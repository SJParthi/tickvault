//! Pins that host tuning is applied on EVERY BOOT and EVERY DEPLOY — not once
//! per instance.
//!
//! # The defect this guard exists to prevent recurring
//!
//! The tuning scripts were correct, and their headers said exactly the right
//! thing: *"applied at every boot"* and *"must be re-applied on every boot"*.
//! But the only caller was `user-data.sh.tftpl`, and EC2 user-data runs **once
//! per instance**, not once per boot.
//!
//! So the intent was per-boot and the wiring was per-instance. Nobody noticed,
//! because that mismatch produces no error anywhere: the box boots, the app
//! starts, the logs are clean. The only symptoms are worse tail latency and a
//! higher chance of the socket receive buffer overflowing into vendor-side
//! drops — neither of which points at its cause.
//!
//! It was not theoretical. This box stops and starts **every weekday**, and
//! transparent huge pages are a `/sys` write that does not survive a reboot.
//! Every trading day after an instance was created ran on distro defaults, and
//! any tuning merged after the last instance replacement had never been applied
//! at all.
//!
//! # What is pinned
//!
//! 1. The boot unit exists and is ordered before the app.
//! 2. It re-installs and re-applies the sysctl file (a deploy that changes
//!    tuning must take effect without an instance replacement).
//! 3. It runs the non-sysctl half — THP and the clock check.
//! 4. `user-data` ENABLES it, so it arms on a fresh instance.
//! 5. The deploy workflow installs AND restarts it, so tuning lands without
//!    waiting for the next stop/start.
//! 6. Tuning failure never gates the app — a slower host beats no host.
//! 7. (2026-10-20) The deploy ENABLES the holiday gate as well, after
//!    `systemctl daemon-reload`. It copied that unit on every deploy and
//!    enabled only `tickvault` and `tickvault-host-tuning`; only first-boot
//!    user-data enabled the gate, and terraform ignores `user_data` changes, so
//!    the live box never had it enabled and ran on the 2026-10-02 and
//!    2026-10-20 NSE holidays. The same per-instance-vs-per-deploy gap as
//!    point 4, one unit over.

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("host_tuning_guard: cannot canonicalize repo root")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel))
        .unwrap_or_else(|e| panic!("host_tuning_guard: {rel} must be readable: {e}"))
}

const UNIT: &str = "deploy/systemd/tickvault-host-tuning.service";
const USER_DATA: &str = "deploy/aws/terraform/user-data.sh.tftpl";
const DEPLOY: &str = ".github/workflows/deploy-aws.yml";

#[test]
fn boot_unit_exists_and_is_ordered_before_the_app() {
    let unit = read(UNIT);

    assert!(
        unit.contains("Before=tickvault.service"),
        "the tuning unit must be ordered BEFORE tickvault.service — the app must \
         never start on an untuned host"
    );
    assert!(
        unit.contains("WantedBy=multi-user.target"),
        "the unit must be WantedBy=multi-user.target, or `systemctl enable` \
         arms nothing and it never runs at boot — which is the exact \
         per-instance-vs-per-boot gap this guard exists to close"
    );
    assert!(
        unit.contains("Type=oneshot"),
        "tuning is a run-once-per-boot action, not a daemon"
    );
}

#[test]
fn boot_unit_applies_both_halves_of_the_tuning() {
    let unit = read(UNIT);

    // The sysctl half must be RE-INSTALLED from the repo, not merely re-applied
    // from whatever is already on disk. Otherwise a deploy that changes the
    // tuning file has no effect until the instance is replaced — the same class
    // of bug one level down.
    assert!(
        unit.contains("99-tickvault-net.conf"),
        "the unit must re-install the sysctl file from the repo, so a tuning \
         change takes effect without an instance replacement"
    );
    assert!(
        unit.contains("sysctl --system"),
        "the unit must apply the sysctl file after installing it"
    );

    // The non-sysctl half is the whole reason a BOOT unit is required: THP is a
    // /sys write and is lost on every reboot.
    assert!(
        unit.contains("tickvault-host host-tuning apply"),
        "the unit must run the non-sysctl half (THP + clock) — THP is a /sys \
         write that does NOT survive a reboot, which is the single strongest \
         reason this unit exists"
    );
    assert!(
        unit.contains("tickvault-host host-tuning verify"),
        "the unit must verify what it applied — applying without verifying is \
         how a silently-ineffective setting survives"
    );
}

#[test]
fn tuning_failure_never_blocks_the_trading_app() {
    let unit = read(UNIT);

    // A host with default buffers is slower. A host with no app is blind.
    // The unit must encode that ordering of harms.
    assert!(
        unit.contains("ExecStart=-"),
        "at least one ExecStart must be `-` prefixed so a tuning failure does \
         not fail the unit and cascade into the app"
    );
    assert!(
        !unit.contains("Requires=tickvault.service"),
        "the tuning unit must not make the app REQUIRE it — ordering only"
    );
}

#[test]
fn user_data_enables_the_boot_unit() {
    let ud = read(USER_DATA);

    assert!(
        ud.contains("tickvault-host-tuning.service"),
        "user-data must install the tuning unit on a fresh instance"
    );
    assert!(
        ud.contains("systemctl enable tickvault-host-tuning"),
        "user-data must ENABLE the unit. Copying it without enabling leaves it \
         inert — present on disk, running never, and invisible in every log"
    );
}

#[test]
fn deploy_installs_and_applies_tuning_without_waiting_for_a_reboot() {
    let deploy = read(DEPLOY);

    assert!(
        deploy.contains("tickvault-host-tuning.service"),
        "the deploy workflow must ship the unit file, or a tuning change never \
         reaches the box between instance replacements"
    );
    // 2026-10-20: the deploy enables all its units in ONE element
    // (`systemctl enable tickvault tickvault-host-tuning tickvault-holiday-gate`),
    // so this reads the units the payload enables rather than one literal.
    let enabled =
        units_enabled_after_daemon_reload(&deploy).unwrap_or_else(|e| panic!("{DEPLOY}: {e}"));
    assert!(
        enabled.iter().any(|u| u == "tickvault-host-tuning"),
        "deploy must enable the unit so it arms for future boots; enabled after \
         daemon-reload: {enabled:?}"
    );
    assert!(
        deploy.contains("systemctl restart tickvault-host-tuning"),
        "deploy must RESTART the unit so THIS deploy's tuning applies now. \
         Enable-only would mean tuning changes silently wait for the next \
         stop/start — per-deploy intent with per-boot delivery, the same \
         mismatch one level up"
    );
}

#[test]
fn guard_is_not_vacuous() {
    // Every assertion above is a `contains`, which passes trivially against a
    // file that failed to load. `read` panics on failure, but prove the files
    // are substantial rather than empty stubs.
    for rel in [UNIT, USER_DATA, DEPLOY] {
        let body = read(rel);
        assert!(
            body.len() > 500,
            "{rel} is implausibly short ({} bytes) — the scanner would pass \
             vacuously",
            body.len()
        );
    }

    // And prove the sysctl file the unit installs actually carries the
    // load-bearing settings, rather than being an empty file the unit
    // faithfully installs and applies to no effect.
    let sysctl = read("deploy/aws/sysctl/99-tickvault-net.conf");
    for key in [
        "net.core.rmem_max",
        "net.ipv4.tcp_rmem",
        "net.core.netdev_max_backlog",
        "vm.dirty_ratio",
        "vm.swappiness",
    ] {
        assert!(
            sysctl.contains(key),
            "the sysctl file is missing `{key}` — the unit would apply nothing \
             of consequence while reporting success"
        );
    }
}

// ---------------------------------------------------------------------------
// QuestDB memory ceiling — the silent-3% foot-gun
// ---------------------------------------------------------------------------

/// The database memory cap must match the host it runs on.
///
/// # The defect this pins
///
/// `docker-compose.yml` reads `${QDB_MEM_LIMIT:-12g}`. That default applies
/// ONLY when the variable is unset — and the 2026-07-15 downsize wrote
/// `QDB_MEM_LIMIT=1g` into the on-box `.env` for a 4 GiB t4g.medium. The host
/// is now a 32 GiB r8g.xlarge, so a surviving `1g` caps the database at **3%
/// of the machine** while every config file in the repo reads 12g.
///
/// Nothing anywhere would report it. The container starts, the app connects,
/// and the only symptom is a database quietly thrashing inside a ceiling
/// nobody set on purpose.
///
/// `downsize-instance.yml` is the specific hazard: it is manually
/// dispatchable, it writes that `.env` over SSM, and after the Quote-15 sweep
/// it targets **r8g.xlarge** while still writing the 4 GiB-era value — a
/// workflow that would throttle a 32 GiB box to 1 GiB in one click.
#[test]
fn questdb_memory_cap_matches_the_locked_host_size() {
    let compose = read("deploy/docker/docker-compose.yml");
    let downsize = read(".github/workflows/downsize-instance.yml");

    assert!(
        compose.contains("QDB_MEM_LIMIT:-3g"),
        "the compose default is no longer 3g — on the 8 GiB t4g.large (Quote 73 PR 2, \
         2026-12-30) that is the \
         value a box with no .env override must land on"
    );

    // The hazard is a WRITER of the on-box override disagreeing with the
    // compose default. Any `QDB_MEM_LIMIT=<value>` written by automation must
    // match, or the override silently wins over every file in the repo.
    for (idx, line) in downsize.lines().enumerate() {
        if let Some(pos) = line.find("QDB_MEM_LIMIT=") {
            let tail = &line[pos + "QDB_MEM_LIMIT=".len()..];
            let value: String = tail
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            if value.is_empty() {
                continue; // a grep/sed pattern, not an assignment
            }
            assert_eq!(
                value,
                "3g",
                "downsize-instance.yml:{} writes QDB_MEM_LIMIT={} to the on-box \
                 .env, but the host is 8 GiB and compose defaults to 3g.\n\n\
                 That override WINS over the compose default, so this one line \
                 caps the database at the wrong fraction of the machine — silently, \
                 with no error anywhere. This workflow targets t4g.large (Quote 73); the \
                 value must match the host it now flips to.",
                idx + 1,
                value
            );
        }
    }
}

#[test]
fn questdb_cap_guard_is_not_vacuous() {
    // The loop above passes trivially if no assignment is ever found.
    let downsize = read(".github/workflows/downsize-instance.yml");
    let assignments = downsize
        .lines()
        .filter(|l| {
            // Assignments are now DERIVED (`QDB_MEM_LIMIT=${QDB_G}g`), so the
            // old "next char is alphanumeric" test — written when the value was
            // the literal `12g` — matched nothing and this non-vacuity check
            // failed the very change that improved the thing it guards. Accept
            // either shape: what matters is that an assignment exists to scan.
            // ANY occurrence on the line, not just the first. A real
            // assignment line reads
            //   grep -q "^QDB_MEM_LIMIT=" … && sed -i "s/…/QDB_MEM_LIMIT=${QDB_G}g/"
            // so the FIRST match is the grep pattern, whose next character is a
            // quote. Testing only the first occurrence found nothing and made
            // this non-vacuity check fail on a file that plainly has three.
            l.match_indices("QDB_MEM_LIMIT=").any(|(p, m)| {
                l[p + m.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '$')
            })
        })
        .count();
    assert!(
        assignments >= 2,
        "found {assignments} QDB_MEM_LIMIT assignments in downsize-instance.yml \
         — expected at least 2 (repo .env + on-box .env). The scanner is not \
         matching, so the check above would pass vacuously"
    );
}

/// The deploy path must SELF-HEAL a stale on-box memory cap.
///
/// # Why asserting the value in the repo is not enough
///
/// The previous test stops a bad value being WRITTEN. It cannot repair one
/// already sitting in the on-box `.env` — and one plausibly is, left by the
/// July downsize when the host was 4 GiB. compose only supplies its `12g`
/// default when the variable is UNSET, so a stale line wins forever and no
/// deploy, restart or reboot would ever notice.
///
/// That is a config value silently outliving the machine it was sized for:
/// the same shape as the per-instance-vs-per-boot bug this whole file exists
/// to close, one layer up. The fix is the same in kind — make the repo the
/// source of truth on every deploy, so a stale value cannot survive one.
#[test]
fn deploy_self_heals_a_stale_questdb_memory_cap() {
    let deploy = read(DEPLOY);

    // ANCHORED ON THE DERIVATION, not on a literal size.
    //
    // This assertion originally read `deploy.contains("QDB_MEM_LIMIT=12g")`,
    // and on 2026-08-15 it did exactly what a literal-anchored guard does: it
    // FAILED the fix that removed the hardcoded 12g in favour of a value
    // derived from the host's MemTotal — the strictly better version of the
    // property it was written to protect. Left as it was, it would have held
    // a 32 GiB-sized constant in place across every future instance change,
    // which is the very failure the surrounding file exists to prevent.
    //
    // The property that actually matters is "the deploy asserts a cap sized
    // for THIS host, on every deploy". That is what is asserted now.
    assert!(
        deploy.contains("QDB_MEM_LIMIT=$QDB_WANT"),
        "the deploy path no longer asserts a QuestDB memory cap on the box. A \
         stale 1g from the 4 GiB era would then cap the database at 3% of a \
         32 GiB host, silently and permanently"
    );
    assert!(
        deploy.contains("MemTotal"),
        "the deploy's QuestDB cap is not derived from the host. A hardcoded \
         value is right for exactly one instance size and wrong for every \
         other — and a rollback to a 4 GiB box would cap the database ABOVE \
         the host's own RAM"
    );

    // Writing the value without recreating the container would fix the FILE and
    // leave the RUNNING database throttled until something else happened to
    // restart it — a fix that reports success while changing nothing.
    //
    // 2026-09-09 — THE NAME. This assertion read `--force-recreate questdb`
    // for the whole life of the step, and it PASSED the entire time, on a
    // command that could never do anything: the compose service is
    // `tv-questdb` (deploy/docker/docker-compose.yml), so `questdb` matched no
    // service, and the step's own `|| echo WARNING` swallowed the miss. The
    // guard was not merely wrong about a spelling — it CERTIFIED A NO-OP, and
    // a reader auditing "does the corrected cap reach the running container?"
    // would have found this green and stopped. That is the false-OK class this
    // repository's audit rules forbid, arriving inside the guard written to
    // prevent it, and it is the same lesson the comment above records about
    // literal anchoring: a literal that is WRONG is worse than a literal that
    // is merely brittle, because a brittle one fails loudly.
    //
    // Anchored on the real service name now, and the dead spelling is asserted
    // GONE so a revert cannot pass by putting the correct name beside it.
    assert!(
        deploy.contains("--force-recreate tv-questdb"),
        "the deploy path corrects the .env but never recreates tv-questdb, so \
         the corrected cap would not take effect on the running container"
    );
    assert!(
        !deploy.contains("--force-recreate questdb"),
        "the deploy path recreates a compose service called `questdb`, which \
         does not exist — the service is `tv-questdb`. That command is a \
         silent no-op behind `|| echo WARNING`, so the corrected memory cap \
         would never reach the running container while every signal read green"
    );

    // And it must only recreate when the value actually CHANGED — recreating the
    // database on every deploy would be a self-inflicted outage in the name of a
    // no-op correction.
    assert!(
        deploy.contains("QDB_BEFORE") && deploy.contains("QDB_AFTER"),
        "the self-heal must compare before/after and recreate ONLY on a real \
         change — an unconditional recreate restarts the database on every \
         deploy for no reason"
    );
}

/// The QuestDB memory cap must be DERIVED from the host, and every check of it
/// must test the same derived value.
///
/// # The two defects this pins shut (adversarial review, 2026-08-15)
///
/// 1. **A write that fails its own verification.** `downsize-instance.yml`
///    step 8 wrote `QDB_MEM_LIMIT=12g` and then asserted the resulting
///    container limit equalled `1073741824` bytes — which is 1g, not 12g. Both
///    cannot be true, so the step FATALed on every run. A second, workflow-level
///    check demanded the same 1g literal. That step is the ROLLBACK path of an
///    instance flip: the thing reached for when the box is already in trouble.
///
/// 2. **A cap sized for the wrong machine.** Both that workflow and the deploy
///    self-heal hardcoded a 32 GiB-appropriate `12g`. The downsize workflow's
///    own header describes rolling back to a 4 GiB `t4g.medium`, where a 12g
///    cgroup ceiling is a 3x overcommit that invites the OOM killer — the same
///    class as the frame ring that was still sized for a 4 GiB host four
///    instance upgrades later.
///
/// Deriving from `MemTotal` makes both impossible: a 32 GiB box still lands on
/// exactly 12g (no behaviour change), a 4 GiB box lands on 1g, and an
/// unreadable `/proc/meminfo` lands on the 1g floor.
#[test]
fn test_the_questdb_memory_cap_is_derived_and_self_consistent() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");

    for wf in ["deploy-aws.yml", "downsize-instance.yml"] {
        let path = root.join(".github/workflows").join(wf);
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));

        if !src.contains("QDB_MEM_LIMIT") {
            continue;
        }

        assert!(
            src.contains("MemTotal"),
            "{wf} sets QDB_MEM_LIMIT without reading the host's MemTotal. A \
             hardcoded cap is correct for exactly one instance size and wrong \
             for every other one — and this repo has changed instance size four \
             times"
        );

        // No assignment may carry a bare literal size.
        for (n, line) in src.lines().enumerate() {
            // These commands live inside a JSON array, so a comment line
            // starts with `"#`, not `#`. A first draft checked only `#` and
            // duly reported a COMMENT as a hardcoded assignment — the exact
            // false-positive class this file's other guards warn about.
            let code = line.trim_start().trim_start_matches('"').trim_start();
            if line.contains("QDB_MEM_LIMIT=") && !code.starts_with('#') {
                assert!(
                    !line.contains("QDB_MEM_LIMIT=12g") && !line.contains("QDB_MEM_LIMIT=1g"),
                    "{wf}:{} assigns a hardcoded QDB_MEM_LIMIT. Derive it from \
                     MemTotal so a rollback to a smaller instance cannot leave \
                     the database capped above the host's own RAM.\n  {line}",
                    n + 1
                );
            }
        }

        // And no verification may compare against a bare byte literal — that is
        // exactly how the write and its check came to disagree.
        for (n, line) in src.lines().enumerate() {
            if line.contains("QDB_LIMIT_BYTES") && line.contains("!=") {
                assert!(
                    !line.contains("1073741824\\\"") && !line.contains("\\\"1073741824"),
                    "{wf}:{} verifies the container memory limit against a \
                     hardcoded byte literal. The write is derived, so a literal \
                     check can only ever agree with it by luck — and it did not: \
                     it demanded 1g while the write said 12g.\n  {line}",
                    n + 1
                );
            }
        }
    }
}

/// The boot units run the subcommands from `bin/tickvault-host`, never from
/// `bin/tickvault` (audit D6b, 2026-10-01).
///
/// A binary from before the port does not know `host-tuning`: it ignores the
/// arguments and boots the whole trading app — here as root, inside a oneshot
/// that `tickvault.service` is ordered behind, so the real app waits forever.
/// A deploy that dies between two installs can leave such a binary there. So
/// the units must call their own copy, installed only after the smoke test
/// passed, and the oneshot must carry a start timeout as a backstop.
///
/// The deploy restore (`smoke_test/deploy_restore.rs`, 2026-12-24) puts back
/// that copy and the units TOGETHER, from one snapshot of what was installed,
/// so a unit can never meet a copy older than itself. No shell may restore a
/// lone binary again.
#[test]
fn boot_units_never_run_the_rollback_restored_binary() {
    let unit = read(UNIT);
    for line in unit.lines().filter(|l| l.starts_with("Exec")) {
        assert!(
            !line.contains("/opt/tickvault/bin/tickvault "),
            "{UNIT} runs `bin/tickvault` directly: {line}\nA rollback can put a \
             pre-port binary there, which would boot the trading app as root in \
             this oneshot. Run `/opt/tickvault/bin/tickvault-host` instead."
        );
    }
    assert!(
        unit.contains("/opt/tickvault/bin/tickvault-host host-tuning"),
        "{UNIT} no longer calls the subcommand binary"
    );
    assert!(
        unit.lines().any(|l| l.starts_with("TimeoutStartSec=")),
        "{UNIT} has no start timeout. A oneshot defaults to none, and \
         tickvault.service is ordered after it, so a hung step keeps the app down."
    );

    let deploy = read(DEPLOY);
    // All three binaries are downloaded into bin/.next. The smoke binary
    // reads config and spill paths relative to /opt/tickvault. The outer
    // shell returns there before config/smoke; promotion runs in a subshell
    // so host installation keeps that same working directory.
    let staging = deploy
        .find("cd /opt/tickvault/bin/.next; TVS3=")
        .expect("the deploy no longer enters the staged binary directory");
    let app_directory = deploy[staging..]
        .find("\"cd /opt/tickvault\",")
        .map(|offset| staging + offset)
        .expect("the deploy no longer returns to the app directory before smoke");
    let smoke = deploy
        .find("\"timeout 40 bin/.next/smoke_test --duration 30\"")
        .expect("the deploy no longer runs the staged smoke test from the app directory");
    let promote = deploy
        .find("(cd bin/.next; chown root:root tickvault smoke_test tv-movers; mv tickvault smoke_test tv-movers ..)")
        .expect("the deploy no longer promotes all three staged binaries with root:root ownership");
    let install = deploy
        .find("install -m 0755 -o root -g root bin/tickvault bin/tickvault-host")
        .expect(
            "the deploy no longer installs bin/tickvault-host, so the boot units \
             have nothing to run",
        );
    let host_tuning_restart = deploy
        .find("\"systemctl restart tickvault-host-tuning || true\"")
        .expect("the deploy no longer restarts tickvault-host-tuning");
    let compose_up = deploy
        .find("timeout 600 docker compose up -d")
        .expect("the deploy no longer starts QuestDB via docker compose up -d");
    assert!(
        staging < app_directory && app_directory < smoke && smoke < promote && promote < install,
        "bin/tickvault-host must be installed AFTER staged smoke and promotion, \
         with the shell returned to the app directory before installation"
    );
    assert!(
        install < host_tuning_restart && host_tuning_restart < compose_up,
        "tickvault-host-tuning must restart AFTER bin/tickvault-host install and \
         BEFORE docker compose up -d so TV_QDB_CPUSET is written on fresh 2-vCPU boxes"
    );
    assert!(
        !deploy
            .lines()
            .any(|l| !l.trim_start().starts_with('#') && l.contains("tickvault.backup")),
        "the deploy handles a lone backup binary again; the restore tool puts \
         back the binaries, the units and the config of one snapshot together"
    );
}

/// The holiday gate (audit D6c) is the second boot unit on the subcommand
/// binary, with one extra hazard: it is copied into /etc/systemd/system by the
/// deploy, so the deploy must copy it only AFTER `bin/tickvault-host` holds a
/// binary that knows `holiday-gate`. A deploy that fails its smoke test stops
/// before the copy and leaves the previous unit in place.
#[test]
fn holiday_gate_unit_runs_the_subcommand_binary_and_is_copied_after_it() {
    const HOLIDAY_UNIT: &str = "deploy/systemd/tickvault-holiday-gate.service";
    let unit = read(HOLIDAY_UNIT);
    let exec: Vec<&str> = unit.lines().filter(|l| l.starts_with("Exec")).collect();
    assert_eq!(
        exec,
        ["ExecStart=-/opt/tickvault/bin/tickvault-host holiday-gate"],
        "{HOLIDAY_UNIT} must run exactly the subcommand, from the rollback-proof \
         copy, fail-open when the copy is missing"
    );
    assert!(
        unit.lines().any(|l| l.starts_with("TimeoutStartSec=")),
        "{HOLIDAY_UNIT} has no start timeout; tickvault.service waits behind it"
    );

    let deploy = read(DEPLOY);
    let install = deploy
        .find("install -m 0755 -o root -g root bin/tickvault bin/tickvault-host")
        .expect("the deploy no longer installs bin/tickvault-host");
    let copy = deploy
        .find("cp -f repo/deploy/systemd/tickvault-holiday-gate.service")
        .expect("the deploy no longer refreshes the holiday-gate unit");
    assert!(
        install < copy,
        "the deploy copies the holiday-gate unit before bin/tickvault-host is \
         refreshed, so a failed deploy can leave the new unit calling an older \
         copy that would boot the whole app instead of the gate"
    );
}

/// The units named by the `systemctl enable` elements of the deploy's SSM
/// payload, counting only elements AFTER the `"systemctl daemon-reload"`
/// element and inside the same `commands=[…]` payload (it ends at the line
/// that starts with `]`). An element is one whole quoted line; comment lines
/// are skipped; a leading `sudo ` is allowed; a unit is any non-flag word
/// before the first `|`, `&`, `;` or `>`, with `.service` dropped. An enable
/// buried inside an `if …; then …` element is not counted, so the check fails
/// closed rather than trusting a conditional. A later `systemctl disable` or
/// `systemctl mask` element naming a unit removes it again (a later enable
/// re-adds it). `Err` when the payload has no `daemon-reload` element at all.
fn units_enabled_after_daemon_reload(deploy: &str) -> Result<Vec<String>, String> {
    let mut reloaded = false;
    let mut units = Vec::new();
    for line in deploy.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if reloaded && trimmed.starts_with(']') {
            break;
        }
        let Some(element) = trimmed
            .trim_end_matches(',')
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
        else {
            continue;
        };
        if element == "systemctl daemon-reload" {
            reloaded = true;
            continue;
        }
        if !reloaded {
            continue;
        }
        let command = element.strip_prefix("sudo ").unwrap_or(element);
        let (enable, args) = if let Some(args) = command.strip_prefix("systemctl enable ") {
            (true, args)
        } else if let Some(args) = command
            .strip_prefix("systemctl disable ")
            .or_else(|| command.strip_prefix("systemctl mask "))
        {
            (false, args)
        } else {
            continue;
        };
        let args = args.split(['|', '&', ';', '>']).next().unwrap_or_default();
        let named = args
            .split_whitespace()
            .filter(|a| !a.starts_with('-'))
            .map(|a| a.trim_end_matches(".service").to_string());
        if enable {
            units.extend(named);
        } else {
            // 2026-10-20: a later `disable` or `mask` undoes an earlier enable.
            for unit in named {
                units.retain(|u| u != &unit);
            }
        }
    }
    if !reloaded {
        return Err("no `\"systemctl daemon-reload\"` element in the SSM payload".to_string());
    }
    Ok(units)
}

/// The holiday gate is armed by EVERY deploy, not only by first-boot
/// user-data (2026-10-20).
///
/// # The defect this pins
///
/// The deploy copied `tickvault-holiday-gate.service` into
/// `/etc/systemd/system` on every run, but its only `systemctl enable`
/// elements named `tickvault` and `tickvault-host-tuning`. The gate was
/// enabled only by `user-data.sh.tftpl`, which runs once per instance, and
/// terraform ignores `user_data` changes, so an instance created before the
/// gate existed never got it. A copied-but-not-enabled unit is inert and
/// silent: the live box ran through the 2026-10-02 and 2026-10-20 NSE
/// holidays with nothing in any log. The enable must come after
/// `systemctl daemon-reload`, so systemd has read the freshly copied unit.
#[test]
fn deploy_enables_the_holiday_gate_after_daemon_reload() {
    const HOLIDAY_UNIT: &str = "deploy/systemd/tickvault-holiday-gate.service";
    let unit = read(HOLIDAY_UNIT);
    assert!(
        unit.contains("WantedBy=multi-user.target"),
        "{HOLIDAY_UNIT} must be WantedBy=multi-user.target, or `systemctl enable` \
         arms nothing and the gate never runs at boot"
    );

    let deploy = read(DEPLOY);
    let enabled =
        units_enabled_after_daemon_reload(&deploy).unwrap_or_else(|e| panic!("{DEPLOY}: {e}"));
    for wanted in [
        "tickvault",
        "tickvault-host-tuning",
        "tickvault-holiday-gate",
    ] {
        assert!(
            enabled.iter().any(|u| u == wanted),
            "{DEPLOY}: no `systemctl enable` element names `{wanted}` after \
             `systemctl daemon-reload` (enabled there: {enabled:?}). A unit the \
             deploy copies but never enables is inert on every instance that \
             predates it; for the holiday gate that means the box runs on NSE \
             holidays"
        );
    }

    let reload = deploy
        .find("\"systemctl daemon-reload\"")
        .expect("checked above: the payload has a daemon-reload element");
    let copy = deploy
        .find("cp -f repo/deploy/systemd/tickvault-holiday-gate.service")
        .expect("the deploy no longer refreshes the holiday-gate unit");
    assert!(
        copy < reload,
        "{DEPLOY}: the holiday-gate unit is copied after `systemctl daemon-reload`, \
         so the enable that follows reads the previous unit file"
    );
}

/// The check above must reject each way the enable can go missing.
#[test]
fn holiday_gate_enable_check_bites() {
    fn payload(body: &str) -> String {
        format!("            --parameters 'commands=[\n{body}\n            ]' \\\n")
    }
    let has_gate = |text: &str| {
        units_enabled_after_daemon_reload(text)
            .map(|units| units.iter().any(|u| u == "tickvault-holiday-gate"))
    };

    // The fixed shape passes, `.service` suffix and `sudo` included.
    let fixed = payload(
        "              \"systemctl daemon-reload\",\n              \
         \"systemctl enable tickvault tickvault-host-tuning tickvault-holiday-gate || true\",",
    );
    assert_eq!(has_gate(&fixed), Ok(true));
    let suffixed = payload(
        "              \"systemctl daemon-reload\",\n              \
         \"sudo systemctl enable tickvault-holiday-gate.service\",",
    );
    assert_eq!(has_gate(&suffixed), Ok(true));

    // The shape that shipped until 2026-10-20: the gate is never enabled.
    let shipped = payload(
        "              \"systemctl daemon-reload\",\n              \
         \"systemctl enable tickvault || true\",\n              \
         \"systemctl enable tickvault-host-tuning || true\",",
    );
    assert_eq!(has_gate(&shipped), Ok(false));

    // Enabled BEFORE daemon-reload.
    let early = payload(
        "              \"systemctl enable tickvault-holiday-gate || true\",\n              \
         \"systemctl daemon-reload\",",
    );
    assert_eq!(has_gate(&early), Ok(false));

    // Commented out.
    let commented = payload(
        "              \"systemctl daemon-reload\",\n              \
         # \"systemctl enable tickvault-holiday-gate || true\",",
    );
    assert_eq!(has_gate(&commented), Ok(false));

    // In a later payload, past the end of the one that reloads.
    let later = format!(
        "{}{}",
        payload("              \"systemctl daemon-reload\","),
        payload("              \"systemctl enable tickvault-holiday-gate || true\","),
    );
    assert_eq!(has_gate(&later), Ok(false));

    // A near-miss name, or the unit only after `||` (a fallback, not an enable).
    let near = payload(
        "              \"systemctl daemon-reload\",\n              \
         \"systemctl enable tickvault-holiday-gate-old || true\",\n              \
         \"systemctl enable tickvault || systemctl enable tickvault-holiday-gate\",",
    );
    assert_eq!(has_gate(&near), Ok(false));

    // Disabled, or started only, is not enabled.
    let disabled = payload(
        "              \"systemctl daemon-reload\",\n              \
         \"systemctl disable tickvault-holiday-gate || true\",\n              \
         \"systemctl start tickvault-holiday-gate || true\",",
    );
    assert_eq!(has_gate(&disabled), Ok(false));

    // Enabled, then disabled or masked by a later element: not enabled.
    let enable_then_disable = payload(
        "              \"systemctl daemon-reload\",\n              \
         \"systemctl enable tickvault tickvault-host-tuning tickvault-holiday-gate || true\",\n              \
         \"systemctl disable tickvault-holiday-gate || true\",",
    );
    assert_eq!(has_gate(&enable_then_disable), Ok(false));
    let enable_then_mask = payload(
        "              \"systemctl daemon-reload\",\n              \
         \"systemctl enable tickvault-holiday-gate || true\",\n              \
         \"sudo systemctl mask --now tickvault-holiday-gate.service\",",
    );
    assert_eq!(has_gate(&enable_then_mask), Ok(false));
    // The disable removes only the unit it names.
    let others_kept = units_enabled_after_daemon_reload(&enable_then_disable)
        .expect("the payload has a daemon-reload element");
    assert!(others_kept.iter().any(|u| u == "tickvault-host-tuning"));
    // A later enable re-arms it.
    let disable_then_enable = payload(
        "              \"systemctl daemon-reload\",\n              \
         \"systemctl disable tickvault-holiday-gate || true\",\n              \
         \"systemctl enable tickvault-holiday-gate || true\",",
    );
    assert_eq!(has_gate(&disable_then_enable), Ok(true));

    // No daemon-reload at all fails closed.
    let no_reload = payload("              \"systemctl enable tickvault-holiday-gate || true\",");
    assert!(units_enabled_after_daemon_reload(&no_reload).is_err());
}

/// The QuestDB self-heal (audit D6d) runs from the app unit itself, as an
/// `ExecStartPre`. The same two hazards as the holiday gate apply: it must
/// call the rollback-proof copy, and the deploy must copy `tickvault.service`
/// only after that copy knows `ensure-questdb`. The operator console also
/// calls it over SSM, and its Lambda can deploy before the box, so every
/// console call must first check the installed binary for the subcommand's
/// log prefix, which no older binary contains.
#[test]
fn ensure_questdb_runs_the_subcommand_binary_and_every_caller_checks_for_it() {
    const APP_UNIT: &str = "deploy/systemd/tickvault.service";
    let unit = read(APP_UNIT);
    let pre: Vec<&str> = unit
        .lines()
        .filter(|l| l.starts_with("ExecStartPre=") && l.contains("ensure-questdb"))
        .collect();
    assert_eq!(
        pre,
        ["ExecStartPre=-/opt/tickvault/bin/tickvault-host ensure-questdb"],
        "{APP_UNIT} must run exactly the subcommand, from the rollback-proof \
         copy, fail-open (the app's own compose ladder still runs)"
    );
    let live: Vec<&str> = unit
        .lines()
        .filter(|l| !l.starts_with('#') && l.contains("ensure-questdb.sh"))
        .collect();
    assert!(
        live.is_empty(),
        "{APP_UNIT} still calls the deleted script: {live:?}"
    );

    let deploy = read(DEPLOY);
    let install = deploy
        .find("install -m 0755 -o root -g root bin/tickvault bin/tickvault-host")
        .expect("the deploy no longer installs bin/tickvault-host");
    let copy = deploy
        .find("cp -f repo/deploy/systemd/tickvault.service")
        .expect("the deploy no longer refreshes the app unit");
    assert!(
        install < copy,
        "the deploy copies tickvault.service before bin/tickvault-host is \
         refreshed, so a failed deploy can leave the new ExecStartPre calling \
         an older copy that would boot the whole app as a pre-step"
    );

    let marker = tickvault_app::ensure_questdb::LOG_PREFIX;
    let guard = format!("grep -qaF '{marker}' /opt/tickvault/bin/tickvault-host");
    for lambda in [
        "crates/aws-lambdas/src/operator_control_action_commands.rs",
        "crates/aws-lambdas/src/operator_control.rs",
    ] {
        let src = read(lambda);
        for (n, line) in src.lines().enumerate() {
            if line.contains("tickvault-host ensure-questdb")
                && !line.trim_start().starts_with("//")
                && !line.contains("assert")
                && !line.contains("let call")
            {
                assert!(
                    line.contains(&guard),
                    "{lambda}:{} calls the subcommand without first checking \
                     the installed binary for `{marker}`",
                    n + 1
                );
            }
        }
    }
    assert!(
        read("crates/aws-lambdas/src/operator_control_action_commands.rs").contains(&guard),
        "the console's self-heal command no longer checks the binary version"
    );
}

/// (2026-10-20, moved here from `holiday_gate.rs` to keep app self-source
/// scans shrink-only.) The gate's worst case, a marker read plus two marker
/// puts and the retry delay (92 s), must fit the unit's `TimeoutStartSec`.
#[test]
fn holiday_gate_unit_timeout_covers_the_marker_retries() {
    let unit = read("deploy/systemd/tickvault-holiday-gate.service");
    assert!(
        unit.contains("TimeoutStartSec=300"),
        "the holiday gate unit must keep TimeoutStartSec=300 (worst case 92 s)"
    );
}

/// (2026-10-20, moved here from `holiday_gate.rs`.) The gate's window start is
/// the launch floor from which the `market_open_readiness` Lambda reads a
/// stopped box as the gate's holiday self-stop. If either side moves, a gate
/// stop pages as "box not running" or a non-gate stop goes silent.
#[test]
fn holiday_gate_window_start_matches_the_readiness_lambdas_floor() {
    let src = read("crates/aws-lambdas/src/market_open_readiness.rs");
    assert!(
        src.contains("pub const HOLIDAY_SELF_STOP_EARLIEST_IST_MINUTES: u32 = 8 * 60 + 25;"),
        "market_open_readiness must keep its 08:25 holiday self-stop floor"
    );
    assert_eq!(
        tickvault_app::holiday_gate::SCHEDULED_START_WINDOW_START_SECS_OF_DAY_IST,
        (8 * 60 + 25) * 60
    );
}

/// (2026-11-13, owner card "Yes, measure 1 day (Recommended)".) The NIC
/// receive-coalescing trial is switched by two lines of the unit and must stay
/// bounded: the unit names the switch AND an end date, the code's defaults
/// match them (so a box whose unit lost the lines runs the same bounded trial,
/// never an unbounded one), and `apply` actually runs the step. Paired
/// behaviour tests: `host_tuning::nic_rx::tests` (save-first, restore, skip
/// paths) and `network::nic_coalesce::tests` (struct layout, date bound).
#[test]
fn nic_rx_coalesce_trial_is_wired_and_bounded() {
    let unit = read(UNIT);
    let code = read("crates/app/src/host_tuning/nic_rx.rs");
    let line_value = |prefix: &str| -> String {
        unit.lines()
            .find_map(|l| l.trim().strip_prefix(prefix))
            .unwrap_or_else(|| panic!("{UNIT} must carry `{prefix}…`"))
            .trim()
            .to_string()
    };
    let switch = line_value("Environment=TV_NIC_RX_COALESCE=");
    let until = line_value("Environment=TV_NIC_RX_COALESCE_UNTIL=");
    assert!(
        switch == "off" || switch == "keep",
        "the switch is `off` (trial) or `keep` (undo), got {switch:?}"
    );
    assert!(
        chrono::NaiveDate::parse_from_str(&until, "%Y-%m-%d").is_ok(),
        "the trial end date must be a valid YYYY-MM-DD date, got {until:?}; \
         an unreadable date silently ends the trial"
    );
    assert!(
        code.contains(&format!(
            "pub const NIC_RX_COALESCE_UNTIL_DEFAULT: &str = \"{until}\";"
        )),
        "the code's default end date must equal the unit's ({until})"
    );
    assert!(
        code.contains("pub const NIC_RX_COALESCE_SWITCH_DEFAULT: &str = \"off\";"),
        "the code's default switch is the owner card's `off` (trial on)"
    );
    let apply = read("crates/app/src/host_tuning.rs");
    let body = apply
        .split("fn run_apply() -> i32 {")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .unwrap_or_else(|| panic!("host_tuning.rs must define run_apply"));
    assert!(
        body.contains("nic_rx::apply_nic_rx_coalesce("),
        "run_apply must run the NIC receive-coalescing step"
    );
}

/// One file's text as prose: comment markers (`#`, `//!`) dropped and line
/// breaks folded, so a phrase wrapped across comment lines still matches.
fn prose(rel: &str) -> String {
    read(rel)
        .lines()
        .map(|l| {
            let t = l.trim();
            t.strip_prefix("//!")
                .or_else(|| t.strip_prefix('#'))
                .unwrap_or(t)
                .trim()
        })
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// (PR C review.) Every NIC trial undo that edits the UNIT must reload systemd
/// before the restart: without `daemon-reload` systemd keeps the cached unit,
/// only warns that the file changed, and the restart applies the trial again.
/// (The env-file route needs no reload: `EnvironmentFile` is read at each
/// start.) The anchor is the unit-edit step in each of the three places that
/// tell an operator how to undo; the check is that `daemon-reload` comes
/// between it and the next restart of the tuning unit.
#[test]
fn nic_rx_coalesce_unit_edit_undo_reloads_systemd_before_the_restart() {
    for (rel, anchor) in [
        (UNIT, "change `off` to `keep` on the next line"),
        (
            "crates/app/src/host_tuning/nic_rx.rs",
            "`TV_NIC_RX_COALESCE=keep` in the unit",
        ),
        (
            "docs/runbooks/hot-path-capacity-proof.md",
            "to `keep` in the unit",
        ),
    ] {
        let text = prose(rel);
        let at = text
            .find(anchor)
            .unwrap_or_else(|| panic!("{rel}: the unit-edit undo step `{anchor}` is gone"));
        let rest = &text[at..];
        let restart = rest
            .find("restart tickvault-host-tuning")
            .unwrap_or_else(|| panic!("{rel}: the undo names no restart of the tuning unit"));
        assert!(
            rest[..restart].contains("daemon-reload"),
            "{rel}: the unit-edit undo must run `systemctl daemon-reload` before \
             `systemctl restart tickvault-host-tuning`, or the edit is not loaded"
        );
    }
}

/// (PR C review.) Every deploy copies the repo unit over the box copy, reloads
/// systemd and restarts `tickvault-host-tuning`, and the code's own defaults
/// are the trial (`off`, same date), so neither a unit edit nor deleting the
/// two lines outlasts the next deploy. Each of the three places that tell an
/// operator how to undo the trial must lead with the env-file route and say
/// that it is the only one that survives a deploy. Each file is read from the
/// start of its NIC undo text (`anchor`), so an earlier, unrelated mention of
/// the env file (the unit's `EnvironmentFile=` line) cannot satisfy it.
fn undo_order_holds(rel: &str, text: &str, anchor: &str) -> Result<(), String> {
    let at = text
        .find(anchor)
        .ok_or_else(|| format!("{rel}: the NIC undo text `{anchor}` is gone"))?;
    let text = &text[at..];
    let survives = text
        .find("Only the env-file route survives a deploy")
        .ok_or_else(|| {
            format!(
                "{rel}: the undo text must say that only the env-file route \
                 survives a deploy (a deploy copies the unit back with `off`)"
            )
        })?;
    let env_file = text
        .find("/etc/tickvault/host-tuning.env")
        .ok_or_else(|| format!("{rel}: the NIC undo text must name the env file"))?;
    let unit_edit = text
        .find("lasts only until the next deploy")
        .ok_or_else(|| {
            format!("{rel}: a unit-edit undo must be marked as lasting only until the next deploy")
        })?;
    if !(env_file < survives && survives < unit_edit) {
        return Err(format!(
            "{rel}: the env-file undo comes first, then the deploy warning, then the \
             unit-edit undo that lasts only until the next deploy"
        ));
    }
    if !text.contains("does not undo it either") {
        return Err(format!(
            "{rel}: say that deleting the unit lines is not an undo (the code defaults are `off`)"
        ));
    }
    Ok(())
}

/// The three undo texts and where each one's NIC undo starts.
const NIC_UNDO_ANCHORS: [(&str, &str); 3] = [
    (UNIT, "NIC RECEIVE COALESCING OFF FOR ONE MEASURED DAY"),
    ("crates/app/src/host_tuning/nic_rx.rs", "Undo is one line"),
    ("docs/runbooks/hot-path-capacity-proof.md", "Undo early"),
];

#[test]
fn nic_rx_coalesce_undo_text_names_the_env_file_as_the_one_that_survives_a_deploy() {
    for (rel, anchor) in NIC_UNDO_ANCHORS {
        if let Err(e) = undo_order_holds(rel, &prose(rel), anchor) {
            panic!("{e}");
        }
    }
}

/// Bite test: an env file named only BEFORE the NIC block (the unit's own
/// `EnvironmentFile=` line) does not satisfy the check; before the fix the
/// first mention in the whole file was used, so this passed.
#[test]
fn nic_undo_order_check_ignores_an_env_file_named_before_the_nic_block() {
    let early = "EnvironmentFile=-/etc/tickvault/host-tuning.env NIC RECEIVE COALESCING OFF \
                 FOR ONE MEASURED DAY UNDO: change `off` to `keep`. Only the env-file route \
                 survives a deploy, and deleting these lines does not undo it either. A \
                 quicker undo that lasts only until the next deploy: edit the unit.";
    assert!(undo_order_holds("unit", early, NIC_UNDO_ANCHORS[0].1).is_err());
    let good = "EnvironmentFile=-/etc/tickvault/host-tuning.env NIC RECEIVE COALESCING OFF \
                FOR ONE MEASURED DAY UNDO: set keep in /etc/tickvault/host-tuning.env. Only \
                the env-file route survives a deploy, and deleting these lines does not undo \
                it either. A quicker undo that lasts only until the next deploy: edit it.";
    assert!(undo_order_holds("unit", good, NIC_UNDO_ANCHORS[0].1).is_ok());
}
