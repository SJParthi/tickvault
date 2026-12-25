//! Guard: the Telegram phrase table and the live CloudWatch alarm set must
//! agree, in BOTH directions.
//!
//! # What went wrong without it
//!
//! `ALARM_PHRASES` is the only thing standing between a CloudWatch alarm and a
//! message on the operator's phone that reads like English. When an alarm name
//! is missing from it, `alarm_phrase` falls back to humanizing the slug — so
//! `tv-prod-errcode-ws-gap-03-xverify-vacuous` arrives as
//! *"Errcode ws gap 03 xverify vacuous"*, which is the alarm name with its
//! hyphens removed, not an explanation. Measured before this guard existed: 29
//! entries, of which **8 named alarms that no longer exist** and 21 matched a
//! live one, against **102 live alarms** — so 83 alarms, including the entire
//! coded-error family that is the whole `error!` → phone route, had no phrase.
//!
//! Nothing caught that, because a missing entry has no symptom in any test: the
//! fallback never panics and never returns an empty string. It just quietly
//! degrades every future alarm, and the table rots by default because alarms are
//! added in terraform by people who have no reason to open this crate.
//!
//! # Why both directions are checked
//!
//! **Missing** entries make new alarms unreadable. **Stale** entries are worse
//! than useless in a subtler way: they are the record of a decision about an
//! alarm that no longer exists, they make the table look better-covered than it
//! is, and this crate's other tests can assert against them forever without any
//! of it being true of the running system — a false-OK in the shape of a
//! passing test.
//!
//! # Honest limit
//!
//! This proves the KEYS line up. It cannot judge whether a phrase is a *good*
//! explanation of its alarm — that stays a human review, which is exactly why
//! the phrases are hand-written literals in one reviewable file rather than
//! pulled from each alarm's terraform description at run time.

use std::collections::BTreeSet;
use std::path::PathBuf;

use tickvault_aws_lambdas::telegram_webhook::ALARM_PHRASES;

/// The terraform directory, resolved from this crate's manifest path so the
/// test does not depend on the working directory cargo happens to use.
///
/// Read at RUNTIME rather than via `include_str!`. That is deliberate: a fixed
/// list of files is exactly how this kind of guard goes quietly blind — someone
/// adds `new-alarms.tf`, nobody adds it to the list, and the guard keeps
/// passing while the alarms in it have no phrase. Enumerating the directory has
/// no such hole.
fn terraform_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../deploy/aws/terraform")
}

/// Every `*.tf` file that DECLARES at least one alarm, with its contents.
fn alarm_bearing_files() -> Vec<(String, String)> {
    let dir = terraform_dir();
    let entries =
        std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
    let mut out = Vec::new();
    for entry in entries {
        let path = entry.expect("readable directory entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("tf") {
            continue;
        }
        let body = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        if !body.contains("resource \"aws_cloudwatch_metric_alarm\"") {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("<unnamed>")
            .to_string();
        out.push((name, body));
    }
    out.sort();
    out
}

fn error_code_alarms_tf() -> String {
    let path = terraform_dir().join("error-code-alarms.tf");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}
fn code_only(src: &str) -> String {
    src.lines()
        .map(|line| match line.find('#') {
            Some(idx) => &line[..idx],
            None => line,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every `alarm_name = "tv-${var.environment}-<slug>"` in the terraform,
/// reduced to `<slug>` — the same key space `strip_env_prefix` produces at run
/// time.
///
/// The one templated name, `tv-${var.environment}-errcode-${each.key}`, is
/// expanded from the `local.error_code_alarm_groups` map keys it iterates.
fn live_alarm_slugs() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let files = alarm_bearing_files();
    let keys = error_code_keys();
    for (_, src) in &files {
        for line in code_only(src).lines() {
            let Some(at) = line.find("alarm_name") else {
                continue;
            };
            let rest = &line[at..];
            let Some(eq) = rest.find('=') else { continue };
            let after = &rest[eq + 1..];
            let Some(open) = after.find('"') else {
                continue;
            };
            let tail = &after[open + 1..];
            let Some(close) = tail.find('"') else {
                continue;
            };
            let raw = &tail[..close];

            let Some(stripped) = raw.strip_prefix("tv-${var.environment}-") else {
                continue;
            };
            if stripped.contains("${each.key}") {
                for key in &keys {
                    out.insert(stripped.replace("${each.key}", key));
                }
                continue;
            }
            // Any OTHER interpolation is something this parser does not
            // understand; fail loudly rather than silently skipping an alarm.
            assert!(
                !stripped.contains("${"),
                "unrecognised interpolation in alarm_name {raw:?}. This guard expands \
                 only the errcode for_each; a new templated alarm name needs the parser \
                 taught about it, because silently skipping it is how the table rotted \
                 in the first place."
            );
            out.insert(stripped.to_string());
        }
    }
    out
}

/// The keys of `local.error_code_alarm_groups` — the for_each the errcode
/// alarm resource iterates (Quote 66 consolidated the 21 individual alarms
/// into 6 operator-triage family alarms while keeping all 21 filters; three
/// once-only codes have their own alarm again since 2026-12-25).
fn error_code_keys() -> Vec<String> {
    let mut out = Vec::new();
    let src = error_code_alarms_tf();
    let Some((_, after_groups)) = src.split_once("error_code_alarm_groups = {") else {
        panic!("error-code-alarms.tf missing `error_code_alarm_groups = {{` block");
    };
    let group_block = after_groups.split("\n  }").next().unwrap_or(after_groups);
    for line in group_block.lines() {
        // Map entries are indented exactly four spaces: `    "recoverable" = {`.
        if !line.starts_with("    \"") || !line.trim_end().ends_with("= {") {
            continue;
        }
        let body = &line[5..];
        let Some(close) = body.find('"') else {
            continue;
        };
        let key = &body[..close];
        if !key.is_empty()
            && key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            out.push(key.to_string());
        }
    }
    out
}

fn phrase_keys() -> BTreeSet<String> {
    ALARM_PHRASES
        .iter()
        .map(|(k, _)| (*k).to_string())
        .collect()
}

#[test]
fn every_live_alarm_has_a_plain_english_phrase() {
    let live = live_alarm_slugs();
    let phrases = phrase_keys();
    let missing: Vec<_> = live.difference(&phrases).cloned().collect();
    assert!(
        missing.is_empty(),
        "{} live CloudWatch alarm(s) have no ALARM_PHRASES entry. Without one, \
         `alarm_phrase` falls back to humanizing the slug, so the operator receives the \
         alarm NAME with its hyphens removed instead of an explanation. Add a plain \
         English line (no jargon, no file paths) to ALARM_PHRASES in \
         telegram_webhook.rs for each of:\n  {}",
        missing.len(),
        missing.join("\n  ")
    );
}

#[test]
fn every_phrase_names_an_alarm_that_still_exists() {
    let live = live_alarm_slugs();
    let phrases = phrase_keys();
    let stale: Vec<_> = phrases.difference(&live).cloned().collect();
    assert!(
        stale.is_empty(),
        "{} ALARM_PHRASES entr(y/ies) name an alarm that no longer exists in terraform. \
         A stale entry is not harmless: it makes the table look better covered than it \
         is, and other tests can keep asserting against it forever while none of it is \
         true of the running system. Delete:\n  {}",
        stale.len(),
        stale.join("\n  ")
    );
}

/// Messages that name neither the broker nor the host, each on purpose: the
/// cloud account, the order book, or our own storage and helpers. Sorted.
const NAMES_NO_BROKER_OR_HOST: &[&str] = &[
    "api-auth-failed",
    "audit-rows-lost",
    "aws-waste-check-not-invoked",
    "binary-sha-stale",
    "boot-heartbeat-gate-errors",
    "boot-heartbeat-gate-not-invoked",
    "boot-heartbeat-missing",
    "budget-killswitch-errors",
    "cold-backup-failing",
    "daily-budget-digest-errors",
    "daily-budget-digest-not-invoked",
    "daily-loss-breach",
    "deploy-provenance-blind",
    "disk-used-high",
    "durability-sync-failing",
    "durable-floor-breach",
    "errcode-data-loss",
    "errcode-spill-deferral",
    "errcode-stream-silent",
    "hard-stop-guard-errors",
    "hard-stop-guard-not-invoked",
    "instance-status-failed",
    "log-lines-dropped",
    "market-data-persistence-loss",
    "market-hours-gate-errors",
    "market-hours-gate-not-invoked",
    "order-audit-chain-loss",
    "orders-placed-storm",
    "questdb-disconnected",
    "questdb-wal-suspended",
    "safety-bound-or-monitor-blind",
    "seal-writer-dropped",
    "spill-dir-free-low",
    "start-watchdog-errors",
    "start-watchdog-not-invoked",
    "system-status-failed",
    "telegram-drops",
    "telegram-webhook-errors",
    "tick-spill-quarantined",
    "ticks-dropped",
    "ticks-lost-spill",
    "wal-suspension-probe-blind",
];

/// Every message is one of three kinds, so a new one cannot arrive undecided:
/// it opens with the broker, it opens with the host, or it is listed above.
/// Until 2026-12-24 only five hand-picked messages were checked, and a new
/// broker page without its broker's name passed.
#[test]
fn every_phrase_names_the_broker_or_the_host_or_is_listed_as_general() {
    let mut sorted = NAMES_NO_BROKER_OR_HOST.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted, NAMES_NO_BROKER_OR_HOST, "sorted and unique");

    let (mut broker, mut host) = (0, 0);
    for (key, phrase) in &ALARM_PHRASES {
        let both = phrase.starts_with("🔷 DHAN / HOST: ");
        let names_broker = both || phrase.starts_with("🔷 DHAN: ");
        let names_host = both || phrase.starts_with("🖥️ HOST: ");
        broker += usize::from(names_broker);
        host += usize::from(names_host);
        assert_ne!(
            names_broker || names_host,
            NAMES_NO_BROKER_OR_HOST.contains(key),
            "{key}: open the message with the broker or the host it is about, or list \
             it in NAMES_NO_BROKER_OR_HOST: {phrase:?}"
        );
        if !names_broker {
            assert!(
                !key.contains("dhan") && !phrase.to_lowercase().contains("dhan"),
                "{key} is about the broker, so it must open with the broker's name: {phrase:?}"
            );
        }
    }
    assert!(broker >= 17 && host >= 5, "{broker} broker, {host} host");
    for key in NAMES_NO_BROKER_OR_HOST {
        assert!(
            ALARM_PHRASES.iter().any(|(k, _)| k == key),
            "{key} is listed but has no message any more"
        );
    }
}

#[test]
fn the_alarm_file_discovery_actually_finds_files() {
    // The scan enumerates deploy/aws/terraform at runtime, so a NEW *.tf full
    // of alarms is picked up with nobody having to remember this crate exists.
    // What that cannot catch is the discovery itself breaking — a moved
    // directory, a changed extension convention, a read failure swallowed
    // somewhere — which would make both directions of this guard pass while
    // comparing an empty set against an empty set. So the discovery is pinned
    // to a floor and to two files that must always be in it.
    let files = alarm_bearing_files();
    assert!(
        files.len() >= 15,
        "only {} terraform file(s) were found to declare an alarm — the discovery is \
         probably broken, and a broken discovery makes this whole guard pass vacuously",
        files.len()
    );
    let names: BTreeSet<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    for required in ["error-code-alarms.tf", "live-lane-alarms.tf"] {
        assert!(
            names.contains(required),
            "{required} declares alarms but was not discovered: {names:?}"
        );
    }
    for (name, body) in &files {
        assert!(
            body.contains("resource \"aws_cloudwatch_metric_alarm\""),
            "{name} was discovered without declaring an alarm — the filter is wrong"
        );
    }
}

#[test]
fn the_scan_is_not_vacuous() {
    let live = live_alarm_slugs();
    // ⚠ FLOOR LOWERED 90 -> 60 on 2026-11-11 (Quote 53) and held at 60 on
    // 2026-12-14 (Quote 66 consolidated 21 errcode alarms -> 6 family alarms
    // with all 21 filters kept). 65 slugs since 2026-12-25: 63 prod + 2
    // count-gated depth.
    assert!(
        live.len() >= 60,
        "expected 65 live alarm slugs, parsed {}. A parser that silently returns few \
         or none makes both directions of this guard pass while proving nothing — which \
         is the exact false-OK shape it exists to stop.",
        live.len()
    );
    for family in [
        "errcode-recoverable",
        "errcode-data-loss",
        "errcode-spill-deferral",
        "errcode-live-feed",
        "errcode-boot-auth-oms",
        "errcode-universe-xverify",
        "errcode-proc-01",
        "errcode-clock-skew-01",
        "errcode-dhan-feed-time-01",
    ] {
        assert!(
            live.contains(family),
            "the errcode family for_each expansion is broken — missing `{family}`"
        );
    }
    assert!(
        live.contains("questdb-disconnected"),
        "a plainly-named alarm went missing from the parse"
    );
}

#[test]
fn guard_self_test_parser_bites() {
    // A parser that accepts anything proves nothing, so exercise its edges.
    let keys = error_code_keys();
    // 2026-12-14 (Quote 66): 6 operator-triage family alarms in
    // `error_code_alarm_groups`, backed by all 20 `error_code_alerts` filters +
    // `hot_path_02` filter (zero error-code filters dropped). 2026-12-25 (noise
    // lock §2.26 row 3): plus one alarm each for three once-only codes.
    assert_eq!(
        keys.len(),
        9,
        "error_code_alarm_groups key extraction expected 9 alarms, found {}: {keys:?}",
        keys.len()
    );
    assert!(keys.iter().all(|k| !k.contains(' ')), "keys must be slugs");

    // Non-vacuity: verify all 20 underlying `error_code_alerts` filters remain.
    let src = error_code_alarms_tf();
    let alerts_block = src
        .split_once("error_code_alerts = {")
        .and_then(|(_, rest)| rest.split_once("\n  }"))
        .map(|(b, _)| b)
        .expect("error_code_alerts map must still exist");
    let filter_key_count = alerts_block
        .lines()
        .filter(|l| l.starts_with("    \"") && l.trim_end().ends_with("= {"))
        .count();
    assert!(
        filter_key_count >= 20,
        "error_code_alerts filter count dropped to {filter_key_count} (expected >= 20)"
    );

    let stripped = code_only("# alarm_name = \"tv-${var.environment}-ghost\"\nreal = 1");
    assert!(
        !stripped.contains("alarm_name"),
        "comment stripping must drop commented alarms, or a slug named only in prose \
         would register as live and demand a phrase for an alarm that does not exist"
    );
}

fn repo_file(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// The safe log's folder on the server, read from the code that opens it
/// (`ws_wal_dir`) and the service's working directory.
fn safe_log_dir_on_the_server() -> String {
    let boot = repo_file("crates/app/src/boot_helpers.rs");
    let body = boot
        .split_once("pub fn ws_wal_dir()")
        .expect("boot_helpers.rs must define ws_wal_dir")
        .1;
    let folder = body
        .split_once("\"./")
        .and_then(|(_, rest)| rest.split_once('"'))
        .expect("ws_wal_dir must have a relative default folder")
        .0;
    let unit = repo_file("deploy/systemd/tickvault.service");
    let working_dir = unit
        .lines()
        .find_map(|l| l.strip_prefix("WorkingDirectory="))
        .expect("the service must set its working directory");
    format!("{}/{folder}", working_dir.trim())
}

/// Until 2026-12-24 the help text of these alarms sent the reader to
/// `data/spill`, a different folder, while the disk may be full.
#[test]
fn test_regression_safe_log_alarms_name_the_folder_the_code_writes() {
    let dir = safe_log_dir_on_the_server();
    assert_eq!(dir, "/opt/tickvault/data/ws_wal");
    let tf = |name: &str| repo_file(&format!("deploy/aws/terraform/{name}"));
    let line_with = |body: &str, needle: &str| -> String {
        body.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no alarm text contains {needle:?}"))
            .to_string()
    };
    let retention = tf("loss-and-retention-alarms.tf");
    let codes = tf("error-code-alarms.tf");
    let groups = tf("loss-group-alarms.tf");
    for text in [
        line_with(&retention, "\"THE WRITE-AHEAD LOG"),
        line_with(&codes, "\"WS-SPILL-01: "),
        line_with(&codes, "\"WS-SPILL-02: "),
        // The one spill text CloudWatch shows: the two above are per-code notes.
        line_with(&codes, "\"Coded WAL spill or replay deferral"),
        line_with(&groups, "unknown WAL magic: STOP"),
    ] {
        assert!(text.contains(&dir), "must name {dir}: {text}");
    }
}

/// A frame the safe log refuses usually still reaches the database through the
/// live queue, so neither message may say prices were lost.
#[test]
fn test_regression_safe_log_messages_say_backup_copy_not_lost_prices() {
    for key in ["durable-floor-breach", "dhan-wal-dropped"] {
        let phrase = ALARM_PHRASES
            .iter()
            .find(|(k, _)| *k == key)
            .unwrap_or_else(|| panic!("{key} has no phrase"))
            .1;
        assert!(phrase.contains("backup copy"), "{key}: {phrase}");
        assert!(
            phrase.contains("check the free disk space"),
            "{key}: {phrase}"
        );
        assert!(!phrase.contains("lost"), "{key}: {phrase}");
        assert!(!phrase.contains("gone"), "{key}: {phrase}");
    }
}
