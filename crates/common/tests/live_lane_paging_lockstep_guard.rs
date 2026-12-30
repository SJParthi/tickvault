//! Pins that the live lane's UNRECOVERABLE losses page a human.
//!
//! # Why this file exists separately from the visibility guard
//!
//! `dashboard_live_lane_visibility_guard` proves every published metric is
//! *shown* (its scope widened from lane-only to ALL selected names on
//! 2026-08-26; the FILE keeps its lane name so this cross-reference and its
//! git history stay intact). Showing is not telling. A dashboard is a pull surface: it reports
//! only to someone who has already decided to look, which by definition is not
//! the person asleep at 02:00 when the durable floor stops holding.
//!
//! # The distinction this guard encodes
//!
//! The lane's loss counters are not equally serious, and treating them as a
//! flat list is how the 2026-08-14 family ended up alarming the *recoverable*
//! half of the loss chain while the unrecoverable half stayed silent:
//!
//! | Counter | Where the frame is | Can it be recovered? |
//! |---|---|---|
//! | `tv_ticks_dropped_total` | in the write-ahead log | yes, in principle |
//! | `tv_dhan_ws_wal_dropped_total` | **nowhere** | **no** |
//!
//! A loss that can never be recovered, and that produces no second signal
//! anywhere else in the system, has to reach a human by itself. That is the
//! rule this guard makes mechanical.
//!
//! # Deliberately narrow
//!
//! It does NOT demand an alarm for every lane counter. Eleven pagers for one
//! subsystem trains an operator to ignore all of them, and most of the
//! remaining counters are downstream symptoms these alarms would already have
//! fired for. It demands alarms for the specific signals that are both
//! permanent and evidence-free.

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("live-lane paging guard: cannot canonicalize repo root")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel))
        .unwrap_or_else(|e| panic!("live-lane paging guard: {rel} must be readable: {e}"))
}

const LANE_ALARMS: &str = "deploy/aws/terraform/live-lane-alarms.tf";
const ERRCODE_ALARMS: &str = "deploy/aws/terraform/error-code-alarms.tf";
const NOISE_LOCK: &str = "docs/claude-rules-full/project/dhan-rest-only-noise-lock-2026-07-14.md";

/// Live-lane signals verified under Quote 73 (2026-12-30, 10-alarm Free Tier):
/// - `dhan_no_ticks_flowing` (`tv_dhan_feed_last_tick_age_secs`, Slot #6) is
///   breaching-on-missing, covering both dead process and silent feed.
/// - Permanent unrecoverable data-loss paths (`WS-SPILL-01`, `WS-SPILL-02`,
///   `HOT-PATH-02`, `AGGREGATOR-DROP-01`, `HOT-PATH-STALL-01`, `RISK-GAP-03`)
///   page through `error-code-alarms.tf` (`errcode-data-loss`, Slot #8) with
///   `ok_recovery = false` (no false recovery page).
/// - The free sparse `/metrics` log filters for the core loss counters remain
///   wired in `live-lane-alarms.tf`.
const SPARSE_LIVE_LANE_FILTERS: &[&str] = &[
    "dhan_ws_wal_dropped_total",
    "ticks_dropped_total",
    "dhan_ws_park_total",
    "ticks_lost_total",
];

#[test]
fn every_unrecoverable_live_lane_loss_has_an_alarm() {
    let tf = read(LANE_ALARMS);
    let live_lane_code: String = tf
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");

    // Slot #6: live-lane liveness & silence pager stays active.
    assert!(
        live_lane_code
            .contains("resource \"aws_cloudwatch_metric_alarm\" \"dhan_no_ticks_flowing\"")
            && live_lane_code.contains("tv_dhan_feed_last_tick_age_secs"),
        "{LANE_ALARMS} must keep Slot #6 `dhan_no_ticks_flowing` on `tv_dhan_feed_last_tick_age_secs`"
    );

    // Free sparse `/metrics` filters for the permanent loss counters stay wired.
    let mut missing_filters: Vec<&str> = Vec::new();
    for suffix in SPARSE_LIVE_LANE_FILTERS {
        if !live_lane_code.contains(&format!("suffix = \"{suffix}\"")) {
            missing_filters.push(suffix);
        }
    }
    assert!(
        missing_filters.is_empty(),
        "live-lane sparse `/metrics` filters disappeared from {LANE_ALARMS}: {missing_filters:?}"
    );

    // Slot #8: permanent data-loss error codes page via `errcode-data-loss`.
    let errcode = read(ERRCODE_ALARMS);
    let errcode_code: String = errcode
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    for code in [
        "WS-SPILL-01",
        "WS-SPILL-02",
        "HOT-PATH-02",
        "AGGREGATOR-DROP-01",
    ] {
        assert!(
            errcode_code.contains(code),
            "permanent loss code `{code}` missing from {ERRCODE_ALARMS} (`errcode-data-loss`)"
        );
    }
}

#[test]
fn the_permanent_losses_never_send_a_false_recovery() {
    // `ok_actions = []` / `ok_recovery = false` on permanent-loss alarms is not
    // a style choice: a counter/log-filter returning to zero means no
    // ADDITIONAL frames were lost, never that lost data came back.
    let errcode = read(ERRCODE_ALARMS);
    let code: String = errcode
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    let group_start = code
        .find("\"data-loss\" = {")
        .expect("error-code-alarms.tf must define the `data-loss` alarm group");
    let group_end = code[group_start..]
        .find("\n    }")
        .map_or(code.len(), |o| group_start + o);
    let group_block = &code[group_start..group_end];
    assert!(
        group_block.contains("ok_recovery = false"),
        "the `data-loss` alarm group must set `ok_recovery = false` so permanent \
         losses never send a false green recovery page:\n{group_block}"
    );
    assert!(
        code.contains("ok_actions = each.value.ok_recovery ? local.app_alarm_ok : []"),
        "aws_cloudwatch_metric_alarm.error_code must honour `each.value.ok_recovery`"
    );
}

#[test]
fn the_connected_but_silent_page_exists() {
    // The failure with NO other evidence: a subscribe that quietly did not take
    // leaves no payload to count, no parse to fail and no error of its own. The
    // socket is open, the lane gauge reads 1, and every loss counter sits at a
    // healthy flat zero. If the one detector for it is log-sink-only, the
    // detector is as invisible as the failure.
    let tf = read(ERRCODE_ALARMS);
    assert!(
        tf.contains("\"risk-gap-03\""),
        "RISK-GAP-03 has no error_code_alerts entry. The 30s silence scan is \
         then a detector nobody reads, watching a failure with no other trace"
    );
    assert!(
        tf.contains("RISK-GAP-03") && tf.contains("$.level = \\\"ERROR\\\""),
        "the risk-gap-03 filter must match the coded ERROR line"
    );
}

#[test]
fn the_hot_path_stall_page_exists_without_a_false_recovery() {
    // 2026-10-02, noise-lock §2.8: a stalled runtime or frame drain pauses
    // the socket reads with no loss counter moving, so the stall line is the
    // only evidence. Its page must exist, must not send an OK (a stall that
    // ended is not a repair), and must have its dated authority on record.
    let tf = read(ERRCODE_ALARMS);
    let Some(start) = tf.find("\"hot-path-stall-01\" = {") else {
        panic!("HOT-PATH-STALL-01 has no error_code_alerts entry in {ERRCODE_ALARMS}");
    };
    let block = &tf[start..start + tf[start..].find("\n    }").unwrap_or(0)];
    assert!(
        block.contains("$.code = \\\"HOT-PATH-STALL-01\\\" && $.level = \\\"ERROR\\\""),
        "the hot-path-stall-01 filter must match the coded ERROR line"
    );
    assert!(
        block.contains("ok_recovery = false"),
        "the hot-path-stall-01 alarm must not send a recovery page"
    );
    let lock = read(NOISE_LOCK);
    assert!(
        lock.contains("§2.8") && lock.contains("HOT-PATH-STALL-01"),
        "{NOISE_LOCK} must carry the dated §2.8 row naming HOT-PATH-STALL-01"
    );
}

#[test]
fn the_withdrawn_dead_monitor_is_not_resurrected() {
    // `tv_dhan_feed_drain_respawn_total` was named in the 2026-08-14 family and
    // has ZERO emit sites, because the drain is not respawned at all — if it
    // dies the lane ends and the up-gauge falls. An alarm on it would be a
    // filter that can never match: permanently green, watching nothing. This
    // repo has already retired that exact shape twice (ws-reinject-01,
    // tick-conserve-01), which is why it is worth a test rather than a comment.
    let lane = read(LANE_ALARMS);
    let errcode = read(ERRCODE_ALARMS);
    for (file, body) in [(LANE_ALARMS, &lane), (ERRCODE_ALARMS, &errcode)] {
        assert!(
            !body.contains("metric_name         = \"tv_dhan_feed_drain_respawn_total\""),
            "{file} alarms tv_dhan_feed_drain_respawn_total, which has no emit \
             site anywhere in crates/*/src. The alarm would sit green forever \
             while watching nothing — see the §2.3a withdrawal in {NOISE_LOCK}"
        );
    }
}

#[test]
fn the_rule_file_records_the_authority() {
    // Rule-file-first: a new Dhan-scoped page is a REJECT under the noise
    // lock's §3 unless the dated authorization landed first. This asserts the
    // record exists rather than trusting that it was written.
    let lock = read(NOISE_LOCK);
    assert!(
        lock.contains("§2.3a"),
        "{NOISE_LOCK} carries no §2.3a section — the terraform in this PR adds \
         Dhan-scoped pages, which §3 REJECTs without a dated row first"
    );
    assert!(
        lock.contains("tv_dhan_ws_wal_dropped_total"),
        "§2.3a must name the metric it authorizes"
    );
    assert!(
        lock.contains("RISK-GAP-03"),
        "§2.3a must name the coded page it authorizes"
    );
}

#[test]
fn guard_is_not_vacuous() {
    assert!(
        SPARSE_LIVE_LANE_FILTERS.len() >= 4,
        "SPARSE_LIVE_LANE_FILTERS has shrunk to {} entries",
        SPARSE_LIVE_LANE_FILTERS.len()
    );
    for suffix in SPARSE_LIVE_LANE_FILTERS {
        assert!(
            suffix.ends_with("_total"),
            "{suffix} is not a counter suffix"
        );
    }
    assert!(
        read(LANE_ALARMS).len() > 2000 && read(ERRCODE_ALARMS).len() > 2000,
        "the alarm files are implausibly short — the scanner would pass vacuously"
    );
}
