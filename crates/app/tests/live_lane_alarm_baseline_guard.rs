//! Ratchet: the two live-lane counter alarms must not be dead on arrival.
//!
//! ## The defect this exists to prevent (2026-08-14)
//!
//! The CloudWatch agent computes a counter's alarm value as the DELTA between
//! consecutive samples. For a series it has never seen there is no previous
//! sample, so it DROPS the first one as the baseline.
//!
//! Both live-lane counter alarms watch counters that increment ONLY on the bad
//! event:
//!
//! | Counter | Increments when |
//! |---|---|
//! | `tv_dhan_ws_park_total` | a socket parks permanently — at most once per connection per session |
//! | `tv_ticks_dropped_total` | buffered rows are discarded on a flush failure |
//!
//! So without a zero published up front, the FIRST park and the FIRST drop
//! episode ARE the dropped baseline samples: they publish no datapoint at all,
//! and `tv-<env>-dhan-socket-parked` / `tv-<env>-ticks-dropped` (both threshold
//! 1 over a single 300s period) never fire for them. The alarms would be dead
//! precisely for the single-episode case, which is the normal shape of both
//! incidents.
//!
//! Those two alarms shipped that way. The repo had already learned this lesson
//! twice — `seal-drop-alarm.tf` documents it at length and `main.rs` carries
//! the seal-writer and order-side registrations — and the live-lane PR did not
//! apply it.
//!
//! ## Why the label enumeration is load-bearing
//!
//! The agent baselines per Prometheus SERIES (one per label combination), and
//! the EMF processor folds the labels to `{host}` afterwards by SUMMING the
//! per-series deltas. A series left unregistered therefore contributes nothing
//! to that sum on the sample where it is born — so registering one endpoint,
//! or one feed, and not the rest leaves exactly those combinations invisible.
//! That is why the park registration iterates BOTH `DhanEndpointType::ALL` and
//! `ParkReason::ALL` rather than picking a representative pair.
//!
//! ## What this file learned about guarding, the hard way
//!
//! The first version of this guard was itself audited and **one of its five
//! tests was proven vacuous**: it sliced from `PoolSupervisor::new` to
//! `PoolSupervisor::admit` and looked for `PARK_METRIC` anywhere in between,
//! so extracting the loop into a helper placed between those two functions —
//! and deleting the call from `new` — left both alarms dead and every test
//! green. Three more tests were proven BRITTLE: they pinned rustfmt's trailing
//! comma, the loop's variable NAMES (`endpoint`/`reason`), and terraform fmt's
//! column alignment, so cosmetic edits with zero behavioural change turned
//! them red.
//!
//! Both failure modes are corrected below, and the rules that came out of it
//! are worth stating because they generalise:
//!
//! - Scope an assertion to the **brace-matched body** of the function that
//!   must contain the code. A slice between two landmarks proves nothing about
//!   what sits inside either one.
//! - Assert on **semantic tokens** (`ParkReason::ALL`, `.increment(0)`), never
//!   on formatting or identifier choices a refactor may legitimately change.
//! - When the guard cannot follow a refactor, fail with a message that says
//!   what to do about it. A false positive that reads "you moved this, update
//!   the guard" is recoverable; a false negative is not.

use std::fs;
use std::path::{Path, PathBuf};

/// Everything above the `#[cfg(test)] mod tests` boundary.
///
/// Deliberately NOT "everything above the first `#[cfg(test)]`". That was the
/// original implementation and it was wrong in a way that mattered:
/// `tick_persistence.rs` carries a `#[cfg(test)]` helper *inside a production
/// impl* at line ~631, so truncating there left the guard reading 12 KB of a
/// 68 KB file — under a fifth of it. Moving the registration below that line,
/// an edit with no behavioural meaning, would have passed while the baseline
/// was gone.
fn production_text(path: &Path) -> String {
    let raw = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let body = match raw.find("mod tests") {
        Some(idx) => &raw[..idx],
        None => &raw[..],
    };
    strip_line_comments(body)
}

/// Drop whole-line `//` comments so a commented-out registration cannot
/// satisfy a `contains` check.
///
/// Only lines whose FIRST non-whitespace is `//` are dropped — not everything
/// after any `//` on a line. The looser form truncated at the `//` inside a
/// `"http://…"` string literal, silently deleting real code from the text the
/// assertions run against.
fn strip_line_comments(text: &str) -> String {
    text.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The brace-matched body of the first item whose signature contains `needle`.
///
/// This is the whole correction to the vacuity described in the module docs:
/// an assertion scoped to a real function body cannot be satisfied by code
/// that merely sits nearby.
fn fn_body<'a>(text: &'a str, needle: &str, path_hint: &str) -> &'a str {
    let start = text.find(needle).unwrap_or_else(|| {
        panic!("{path_hint}: `{needle}` not found — this guard needs updating to match the rename")
    });
    let open = text[start..]
        .find('{')
        .unwrap_or_else(|| panic!("{path_hint}: no opening brace after `{needle}`"))
        + start;

    let bytes = text.as_bytes();
    let mut depth = 0usize;
    for (offset, byte) in bytes[open..].iter().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &text[open..=open + offset];
                }
            }
            _ => {}
        }
    }
    panic!("{path_hint}: unbalanced braces after `{needle}`")
}

/// Whitespace-compact, so assertions survive rustfmt line breaks, trailing
/// commas and column alignment.
fn compact(text: &str) -> String {
    text.split_whitespace().collect::<String>()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/app -> repo root")
        .to_path_buf()
}

#[test]
fn park_counter_baseline_is_inside_the_constructor_and_covers_every_label() {
    let src = repo_root().join("crates/core/src/websocket/pool_supervisor.rs");
    let text = production_text(&src);
    // Scoped to the constructor's own braces: a helper defined elsewhere in
    // the file, or code sitting between `new` and `admit`, cannot satisfy this.
    // Searched from `impl PoolSupervisor {` on, because the file holds other
    // `new()` constructors (the ghost-unsubscribe register's, 2026-10-05) and
    // the first match in the file is not this one.
    let impl_start = text
        .find("impl PoolSupervisor {")
        .unwrap_or_else(|| panic!("pool_supervisor.rs: `impl PoolSupervisor {{` not found"));
    let ctor = compact(fn_body(
        &text[impl_start..],
        "pub fn new() -> Self {",
        "pool_supervisor.rs",
    ));

    for (token, why) in [
        (
            "DhanEndpointType::ALL",
            "an endpoint that is not pre-registered publishes NOTHING on its \
             first park — tv-<env>-dhan-socket-parked is dead for that endpoint",
        ),
        (
            "ParkReason::ALL",
            "same failure sliced by reason: an unregistered reason's first park \
             is eaten as the CloudWatch delta baseline",
        ),
        (
            "PARK_METRIC",
            "the baseline no longer names the park counter at all",
        ),
        (
            "\"endpoint\"=>",
            "registering the metric without its endpoint label baselines a \
             different series than the one that actually increments",
        ),
        (
            "\"reason\"=>",
            "registering the metric without its reason label baselines a \
             different series than the one that actually increments",
        ),
        (
            ".increment(0)",
            "the loop is present but publishes nothing — no sample, no baseline",
        ),
    ] {
        assert!(
            ctor.contains(token),
            "PoolSupervisor::new no longer contains `{token}`.\n{why}.\n\
             If this moved into a helper, CALL it from new() and re-point this \
             guard at the helper's body — do not delete the assertion."
        );
    }
}

#[test]
fn ticks_dropped_baseline_is_reachable_from_both_constructors() {
    let src = repo_root().join("crates/storage/src/tick_persistence.rs");
    let text = production_text(&src);

    // The registration is deliberately factored out, because `for_test` is
    // `pub` and cannot be cfg-gated (crates/app's tests call it across the
    // crate boundary). Both constructors must reach it, or a writer exists
    // that can drop ticks having never baselined its series.
    let helper = compact(fn_body(
        &text,
        "fn register_drop_baseline(",
        "tick_persistence.rs",
    ));
    assert!(
        helper
            .contains("counter!(\"tv_ticks_dropped_total\",\"feed\"=>feed.as_str()).increment(0)"),
        "register_drop_baseline no longer publishes a zero on the labelled \
         series.\n tv_ticks_dropped_total increments ONLY on real data loss, so \
         without a zero first the session's FIRST drop episode is consumed as \
         the CloudWatch delta baseline and tv-<env>-ticks-dropped never fires \
         for it. The `feed` label is required — the agent baselines per \
         labelled series."
    );

    // Plan ITEM DT (2026-10-30): `new` and `for_test` delegate to the
    // encoder-choosing constructors, which register. Pin the delegation AND
    // the registration, so neither half can be dropped.
    for (ctor, delegate) in [
        (
            "pub fn new(config: &QuestDbConfig, feed: Feed) -> Self {",
            "Self::new_with_encoder(config,feed,",
        ),
        (
            "pub fn for_test(feed: Feed) -> Self {",
            "Self::for_test_with_encoder(feed,",
        ),
    ] {
        let body = compact(fn_body(&text, ctor, "tick_persistence.rs"));
        assert!(
            body.contains(delegate),
            "`{ctor}` no longer delegates to `{delegate}`; re-point this guard \
             at the constructor that now registers the drop baseline."
        );
    }

    for ctor in [
        "pub fn new_with_encoder(config: &QuestDbConfig, feed: Feed, encoder: TickIlpEncoder) -> Self {",
        "pub fn for_test_with_encoder(feed: Feed, encoder: TickIlpEncoder) -> Self {",
    ] {
        let body = compact(fn_body(&text, ctor, "tick_persistence.rs"));
        assert!(
            body.contains("register_drop_baseline(feed)"),
            "`{ctor}` no longer registers the drop baseline.\n\
             Every constructor must, not just the production one: for_test is \
             pub and is called from crates/app's tests, where cfg(test) does \
             not reach, so a writer built that way would drop ticks with no \
             baselined series behind it."
        );
    }
}

#[test]
fn the_two_alarms_watch_the_emf_metrics_directly_not_a_derived_copy() {
    // Both counters are watched by their raw names (`tv_dhan_ws_park_total`,
    // `tv_ticks_dropped_total`) under `{host}` — NEVER a derived `*_host_total`
    // copy. Under Quote 66 (2026-12-14), both moved from always-on EMF to the
    // single-writer sparse `> 0` `/metrics` log metric filter
    // `aws_cloudwatch_log_metric_filter.live_lane_counter_sparse` so idle
    // zero-drop sessions incur $0 CloudWatch custom-metric charges while any
    // non-zero delta publishes immediately under the exact same `{host}` tuple.
    //
    // Comments stripped + compacted, so commented-out blocks cannot pass and
    // `terraform fmt` re-alignment cannot turn this red.
    let tf = repo_root().join("deploy/aws/terraform/live-lane-alarms.tf");
    let raw = fs::read_to_string(&tf).expect("read live-lane-alarms.tf");
    let text: String = raw
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    let compacted = compact(&text);

    // Quote 73 (2026-12-30, 10-alarm Free Tier): paid counter alarms
    // (`dhan_socket_parked`, `ticks_dropped`) were retired while the free
    // single-writer sparse `> 0` `/metrics` log filters stay intact and
    // Slot #6 (`dhan_no_ticks_flowing`) remains live.
    assert!(
        compacted.contains("resource\"aws_cloudwatch_metric_alarm\"\"dhan_no_ticks_flowing\"")
            && compacted.contains("metric_name=\"tv_dhan_feed_last_tick_age_secs\""),
        "Slot #6 dhan_no_ticks_flowing must stay live on tv_dhan_feed_last_tick_age_secs"
    );
    assert!(
        !text.contains("_host_total"),
        "a derived `*_host_total` series is back in live-lane-alarms.tf.\n\
         The sparse /metrics filter publishes directly under {{host}}, so a \
         derived copy would waste a second series."
    );
    assert!(
        compacted
            .contains("resource\"aws_cloudwatch_log_metric_filter\"\"live_lane_counter_sparse\"")
            && compacted.contains("for_each=local.live_lane_counter_filters")
            && compacted.contains("log_group_name=\"/tickvault/${var.environment}/metrics\"")
            && compacted.contains("pattern=\"{$.tv_${each.value.suffix}>0}\"")
            && compacted.contains("name=\"tv_${each.value.suffix}\"")
            && compacted.contains("namespace=local.app_namespace")
            && compacted.contains("value=\"$.tv_${each.value.suffix}\"")
            && compacted.contains("host=\"$.host\""),
        "live-lane-alarms.tf must route live-lane counters through the single-writer \
         sparse `> 0` /metrics log metric filter `live_lane_counter_sparse`"
    );
}

#[test]
fn the_emf_declaration_still_folds_labels_to_host() {
    // The whole `{host}` reasoning above depends on the agent declaring ONE
    // dimension set. If a future change adds a second declaration (as the
    // retired 2026-07-06 per-feed one did), a `{host}` alarm may stop matching
    // and this guard should force that to be thought about rather than
    // discovered from a quiet alarm.
    let root = repo_root();
    // 2026-08-25: ONE file, not two. `user-data.sh.tftpl` used to embed a
    // byte-identical copy of the agent config, and that ~1.6 KB duplicate
    // pinned the template at exactly its 15,872-byte EC2 budget with zero
    // bytes free. It now writes a minimal host-only fallback and copies this
    // file into place after the Step 5 clone, so this IS the config the box
    // loads. That the copy still happens is pinned by
    // `cw_agent_selector_lockstep_guard.rs`.
    {
        let rel = "deploy/aws/cloudwatch-agent.json";
        let text = fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        // 2026-11-06 (plan PR AL-4, noise-lock §2.6 dated row) allowed ONE
        // second declaration, `tv_dhan_ws_lag_max_ms_by_class` dimensioned
        // `[host, class]`, for `dhan-feed-delay-high`. 2026-11-11: operator
        // Quote 53 removed that alarm (docs/audits/2026-11-alarm-review.md) and
        // the declaration with it, so the config is back to exactly ONE
        // declaration, `[host]`, and every labelled metric folds to {host}.
        let declarations = text.matches("\"dimensions\":").count();
        assert_eq!(
            declarations, 1,
            "{rel} no longer declares exactly one EMF dimension set ([host]).\n\
             live-lane-alarms.tf reasons that labelled metrics FOLD to {{host}} \
             because there is exactly one `\"dimensions\": [[\"host\"]]` \
             declaration. Adding another changes which dimension sets are \
             published, and the alarms that watch {{host}} must be re-checked \
             against it."
        );
        let compacted = compact(&text);
        assert_eq!(
            compacted.matches("\"dimensions\":[[\"host\"]]").count(),
            1,
            "{rel}: exactly one [host] declaration expected"
        );
        assert!(
            compact(&text).contains("\"dimensions\":[[\"host\"]]"),
            "{rel} no longer declares the host-only EMF dimension set that the \
             live-lane alarms depend on"
        );
    }
}

#[test]
fn both_counters_are_in_the_emf_allowlist_or_the_alarms_watch_nothing() {
    // Baselining a series nothing ships is pointless: the alarms would be
    // dead for a completely different reason. Under Quote 66 (2026-12-14),
    // both counters are routed by the single-writer sparse `> 0` /metrics
    // filter in `live-lane-alarms.tf` AND must NOT also appear in
    // `cloudwatch-agent.json` (two writers to the same metric/host tuple would
    // double-count `Sum` and reintroduce always-on EMF charges).
    let root = repo_root();
    let live_lane_raw = fs::read_to_string(root.join("deploy/aws/terraform/live-lane-alarms.tf"))
        .expect("read live-lane-alarms.tf");
    let live_lane_tf: String = live_lane_raw
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    let compacted_tf = compact(&live_lane_tf);
    let agent_json = fs::read_to_string(root.join("deploy/aws/cloudwatch-agent.json"))
        .expect("read cloudwatch-agent.json");

    for (metric, suffix) in [
        ("tv_dhan_ws_park_total", "dhan_ws_park_total"),
        ("tv_ticks_dropped_total", "ticks_dropped_total"),
    ] {
        assert!(
            compacted_tf.contains(&format!("suffix=\"{suffix}\"")),
            "deploy/aws/terraform/live-lane-alarms.tf does not route {metric} \
             via local.live_lane_counter_filters (missing suffix = \"{suffix}\").\n\
             An un-shipped metric cannot alarm no matter how carefully its \
             baseline is registered."
        );
        assert!(
            !agent_json.contains(metric),
            "deploy/aws/cloudwatch-agent.json must NOT also EMF-ship {metric} \
             now that live_lane_counter_sparse writes it (two writers double-count Sum \
             and break Quote 66's <= 5,000 INR budget)."
        );
    }
}

/// No PROSE in the market-hours gate file may state how many alarms the gate
/// arms — the `ALARM_NAMES` list is the only authority.
///
/// ## The defect this exists to prevent (2026-09-08)
///
/// The gate file carried a running commentary of counts, each correct on the
/// day it was written and none updated when the next alarm joined:
///
/// ```text
/// "The gate now arms 3 alarms"   "...4 alarms"   "...6 alarms"
/// "...8 alarms"   "...11 alarms"   "the 2 gated alarms"
/// ```
///
/// The real number was **12**. Worst of all, the `alarm_description` — the
/// text an operator reads at 3am while the gate is broken — said "the 3
/// gated alarms" and then named three by hand. Wrong by 4x, on the one
/// surface where being wrong costs the most.
///
/// The fix is not a re-count. A re-count goes stale the same way, on the same
/// schedule, and this file proves it did so six times. Every count is REMOVED
/// and replaced with a pointer to `ALARM_NAMES`, and this test stops the next
/// one being written.
///
/// Deliberately narrow: it bans a count of GATED ALARMS, not every digit in
/// the file. Thresholds, cron fields, evaluation periods and dated history
/// ("trimmed to 2 on 2026-07-17") are all legitimate numbers, and a guard that
/// flagged them would be turned off within a week.
#[test]
fn no_prose_in_the_gate_file_states_how_many_alarms_it_arms() {
    let root = repo_root();
    let path = root.join("deploy/aws/terraform/market-hours-liveness-alarm.tf");
    let text = fs::read_to_string(&path).expect("read market-hours-liveness-alarm.tf");

    // The two present-tense shapes that ACTUALLY drifted, and only those.
    //
    // NARROWED after the first version produced THREE false positives on
    // legitimate dated history: "the 3 new silent-feed alarms" (a join event),
    // "the 4 Dhan-lane alarms left" (a departure), "Alarm count 23 -> 24" (a
    // cost delta). None of those claims how big the gated set is NOW. A guard
    // whose first act is a false positive teaches the reader that the cheapest
    // fix is to delete it, so it must not fire on any of them.
    fn states_a_current_count(lower: &str) -> bool {
        // "arms 8 alarms" / "arms the 12 gated alarms"
        let arms_n = lower.split(" arms ").skip(1).any(|rest| {
            rest.split_whitespace()
                .take(3)
                .any(|w| w.chars().all(|c| c.is_ascii_digit()) && !w.is_empty())
                && rest.contains("alarm")
        });
        // "the 2 gated alarms"
        let n_gated = lower.split(" gated alarm").next().is_some_and(|before| {
            before
                .split_whitespace()
                .next_back()
                .is_some_and(|w| w.chars().all(|c| c.is_ascii_digit()) && !w.is_empty())
        }) && lower.contains("gated alarm");
        arms_n || n_gated
    }

    let mut offenders: Vec<String> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let lower = line.to_lowercase();
        if !states_a_current_count(&lower) {
            continue;
        }
        // Dated history is legitimate — it describes a past state, not the
        // current one, and rewriting it would destroy the audit trail this
        // repository keeps on purpose.
        if lower.contains("retired")
            || lower.contains("trimmed to")
            || lower.contains("corrected")
            || lower.contains("history")
        {
            continue;
        }
        offenders.push(format!("  line {}: {}", index + 1, line.trim()));
    }

    assert!(
        offenders.is_empty(),
        "market-hours-liveness-alarm.tf states a COUNT of gated alarms in prose:\n{}\n\n\
         Six such counts drifted before 2026-09-08 and the operator-facing \
         alarm_description was wrong by 4x. Point at ALARM_NAMES instead — it \
         is the list the Lambda actually reads, so it cannot be wrong.",
        offenders.join("\n")
    );
}

/// The wal-dropped alarm's OPERATOR TEXT must name BOTH outcomes the counter
/// covers, and the phrases it tells the operator to grep for must actually
/// exist in the source that emits them.
///
/// ## The defect this exists to prevent (2026-09-08)
///
/// `tv_dhan_ws_wal_dropped_total` increments on `wal_refused`, and since
/// 2026-09-05 that single condition resolves to TWO outcomes with materially
/// different severity:
///
/// | outcome | ring | ticks reach the DB this session? |
/// |---|---|---|
/// | `CapturedLiveOnly` | took it | **YES** — only a crash before the next flush loses them |
/// | `WalDropped` | refused it too | **NO** — the bytes were never written anywhere |
///
/// The counter's comment says it "keeps its exact previous meaning — the
/// write-ahead queue refused this frame", which is right. The ALARM did not
/// follow: its description asserted the WORSE outcome unconditionally —
/// "the bytes were never written at all, so no replay, no backfill and no
/// cross-verification can recover them" — for a counter whose common case
/// under a stalled writer is the recoverable one. Its own source comment
/// calls `CapturedLiveOnly` "the common one".
///
/// That is the same class the operator complained about on 2026-09-08 with
/// three screenshots: a degrade arriving as an emergency. Here it arrives
/// inside the alarm TEXT rather than the emoji, which is worse, because the
/// text is what an operator reads at 3am to decide whether data is gone.
///
/// The counter is NOT re-scoped to total-loss-only, deliberately. Its meaning
/// is documented at the emit site and a WAL refusal is worth paging on either
/// way; re-scoping it would also break comparability with every prior
/// session's numbers, which this file's siblings explicitly protect. The fix
/// is that the page tells the truth about what it covers.
#[test]
fn the_wal_dropped_alarm_names_both_outcomes_it_actually_covers() {
    let root = repo_root();
    let tf = fs::read_to_string(root.join("deploy/aws/terraform/live-lane-alarms.tf"))
        .expect("read live-lane-alarms.tf");

    // Quote 73 (2026-12-30, 10-alarm Free Tier): `dhan_wal_dropped` alarm was
    // retired while the free sparse `/metrics` filter and WS-SPILL-01/02
    // `errcode-data-loss` coverage remain. If the alarm ever returns, enforce
    // its two-outcome description checks unchanged; always verify the
    // `pool_supervisor.rs` log fields below.
    let live: String = tf
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(start) = live.find("resource \"aws_cloudwatch_metric_alarm\" \"dhan_wal_dropped\"")
    {
        let body = &live[start..];
        let end = body.find("\nresource ").map_or(body.len(), |offset| offset);
        let alarm = &body[..end];

        assert!(
            alarm.contains("tv_dhan_ws_wal_dropped_total"),
            "the sliced alarm is not the one that watches the WAL-drop counter"
        );
        for phrase in ["degraded_on_this_socket", "lost_on_this_socket"] {
            assert!(
                alarm.contains(phrase),
                "tv-<env>-dhan-wal-dropped's description does not name `{phrase}`."
            );
        }
        assert!(
            !alarm.contains("There is no second signal for this condition"),
            "the description still claims there is no second signal."
        );
    } else {
        assert!(
            live.contains("suffix = \"dhan_ws_wal_dropped_total\""),
            "free sparse filter for tv_dhan_ws_wal_dropped_total disappeared from live-lane-alarms.tf"
        );
    }

    // The phrases are only useful if the emitter really writes them. A
    // description pointing at a log line nobody logs is worse than no
    // description, because the operator concludes the event did not happen.
    let supervisor = production_text(&root.join("crates/core/src/websocket/pool_supervisor.rs"));
    for (field, message) in [
        (
            "degraded_on_this_socket",
            "write-ahead log refused a Dhan frame but the ring accepted",
        ),
        (
            "lost_on_this_socket",
            "write-ahead log refused a Dhan frame AND the ring refused",
        ),
    ] {
        assert!(
            supervisor.contains(field),
            "pool_supervisor.rs no longer emits the `{field}` field that the \
             alarm description tells the operator to grep for"
        );
        assert!(
            compact(&supervisor).contains(&compact(message)),
            "pool_supervisor.rs no longer logs the message the alarm quotes \
             for `{field}`:\n  {message}\n\
             Reword the alarm description in the SAME change, or the page \
             sends the operator hunting for a line that does not exist."
        );
    }
}

/// The guard's own helpers, tested — because a guard whose text extraction is
/// broken reports on a file it never really read. That is precisely how the
/// first version of this file went vacuous.
#[cfg(test)]
mod self_tests {
    use super::{compact, fn_body, strip_line_comments};

    const SAMPLE: &str = r#"
fn decoy() { PARK_METRIC; }
pub fn new() -> Self {
    for e in All { counter!(PARK_METRIC).increment(0); }
    Self { x: 1 }
}
pub fn admit() { PARK_METRIC; }
"#;

    #[test]
    fn fn_body_stops_at_the_matching_brace_not_the_next_function() {
        let body = fn_body(SAMPLE, "pub fn new() -> Self {", "sample");
        assert!(body.contains("increment(0)"));
        // The nested `Self { x: 1 }` must not end the body early...
        assert!(body.contains("Self { x: 1 }"));
        // ...and neither the decoy above nor `admit` below may be included.
        assert!(!body.contains("fn decoy"));
        assert!(!body.contains("fn admit"));
    }

    #[test]
    fn fn_body_would_catch_the_extract_to_helper_regression() {
        // The exact mutation that defeated the original guard: the loop moves
        // into a helper sitting between `new` and `admit`, and `new` no longer
        // calls it. A landmark-to-landmark slice still sees PARK_METRIC; a
        // brace-matched body does not.
        const MUTATED: &str = r#"
pub fn new() -> Self { Self { x: 1 } }
fn pre_register() { counter!(PARK_METRIC).increment(0); }
pub fn admit() {}
"#;
        let body = fn_body(MUTATED, "pub fn new() -> Self {", "sample");
        assert!(
            !body.contains("PARK_METRIC"),
            "the brace-matched body must NOT see a helper defined after it — \
             this is the vacuity the rewrite exists to close"
        );
    }

    #[test]
    fn strip_line_comments_keeps_urls_inside_string_literals() {
        let src = "let u = \"http://host/exec\";\n// a real comment\ncode();";
        let stripped = strip_line_comments(src);
        assert!(
            stripped.contains("http://host/exec"),
            "truncating at any `//` deletes real code that contains a URL"
        );
        assert!(!stripped.contains("a real comment"));
        assert!(stripped.contains("code();"));
    }

    #[test]
    fn compact_is_insensitive_to_formatting_choices() {
        assert_eq!(
            compact("counter!(\n  M,\n  \"k\" => v,\n)"),
            compact("counter!(M, \"k\" => v,)")
        );
    }
}
