//! Guard: every metric the two LOSS-BEARING writers emit must reach CloudWatch.
//!
//! # The gap this closes (adversarial review, 2026-09-01)
//!
//! Three guards already police the metric pipeline, and all three run the
//! same direction — from the EMF selector outward:
//!
//! | guard | asserts | catches an unshipped counter? |
//! |---|---|---|
//! | `dashboard_live_lane_visibility_guard` | selected -> charted or alarmed | no |
//! | `emf_selector_producer_guard` | selected -> has a producer | no |
//! | `loss_counter_visibility_guard` | loss-SHAPED name -> shipped | only if the name ends in a loss suffix |
//!
//! So **produced -> selected was unguarded**, and a new counter could be
//! added, emitted, and reach nobody with an entirely green build. That is
//! not hypothetical: `tv_tick_spill_over_soft_ceiling_total` and
//! `tv_depth_spill_over_soft_cap_total` were added earlier the same day and
//! shipped to nothing. Neither ends in a loss suffix, so the third guard
//! could not see them either.
//!
//! # Why scoped to these two files rather than the workspace
//!
//! A workspace-wide produced -> selected rule would need a large allowlist
//! (plenty of counters are legitimately local-only), and a guard whose first
//! act is a hundred-entry allowlist teaches the reader to add a hundred and
//! first. These two modules are different: they are the ONLY writers that can
//! permanently destroy market data, so a metric of theirs that reaches no
//! operator is a specific, serious defect rather than a stylistic one.
//!
//! Every exemption must carry a written reason. An unexplained gap here is
//! the state that let a spill rail miscalibrate for weeks with nothing to see.
#![allow(clippy::expect_used, clippy::panic)]

/// Metrics these writers emit that deliberately do NOT ship, with the reason.
///
/// Shrink-only in spirit: adding a row is a decision that must be justified
/// in writing, not a way to make the build green.
const DELIBERATELY_LOCAL_ONLY: &[(&str, &str)] = &[
    // 2026-12-03, Quote-53 Tier-2 consolidation (operator authorization):
    // moved off EMF onto the free `/tickvault/prod/metrics` log filter in
    // `loss-group-alarms.tf` (`market_data_refused` pager, identical 1/1 x 300s
    // alarm with zero paging coverage lost; local /metrics keeps the counter).
    (
        "tv_tick_rescue_abandoned_total",
        "ADDED 2026-12-03 (Quote-53 Tier-2 consolidation, operator authorization): paged by `tv-<env>-market-data-refused` through a whole-counter log metric filter on `/tickvault/<env>/metrics` in deploy/aws/terraform/loss-group-alarms.tf. That route adds no EMF custom-metric charge and preserves identical 1/1 x 300s alerting.",
    ),
    (
        "tv_tick_persist_errors_total",
        "ADDED 2026-12-25 (noise lock §2.26 row 4). It counts a failed client build or table setup at start, never a row, so it left the rows-lost page `market-data-persistence-loss`. The same arm writes a coded HOT-PATH-02 `error!`, which pages through `errcode-data-loss`; a tick row the writer refuses pages on its own counter.",
    ),
    (
        "tv_depth_persist_errors_total",
        "ADDED 2026-12-25 (noise lock §2.26 row 4). It counts a failed client build or table setup at start, never a row, so it left the rows-lost page `market-data-persistence-loss`. The same arm writes a coded HOT-PATH-02 `error!`, which pages through `errcode-data-loss`; a depth row dropped without a rescue pages on its own counter.",
    ),
    // 2026-11-11, operator Quote 53: four writer metrics left CloudWatch.
    (
        "tv_tick_optional_price_dropped_total",
        "ADDED 2026-11-11 (operator Quote 53, card \"Trim CloudWatch metrics\": CloudWatch receives only the metrics an alarm reads). It was EMF-shipped and read by no alarm (docs/audits/2026-11-alarm-review.md), so it left the selector; it stays on the box's local /metrics. The tick row itself is written; only an optional price column is dropped.",
    ),
    (
        "tv_tick_spill_over_soft_ceiling_total",
        "ADDED 2026-11-11 (operator Quote 53, card \"Trim CloudWatch metrics\": CloudWatch receives only the metrics an alarm reads). It was EMF-shipped and read by no alarm (docs/audits/2026-11-alarm-review.md), so it left the selector; it stays on the box's local /metrics. A soft rail: nothing is lost at the soft ceiling; a real tick loss is paged by ticks-dropped and ticks-lost-spill.",
    ),
    (
        "tv_depth_spill_over_soft_cap_total",
        "ADDED 2026-11-11 (operator Quote 53, card \"Trim CloudWatch metrics\": CloudWatch receives only the metrics an alarm reads). It was EMF-shipped and read by no alarm (docs/audits/2026-11-alarm-review.md), so it left the selector; it stays on the box's local /metrics. A soft rail: nothing is lost at the soft cap; lost depth rows are paged by market-data-persistence-loss.",
    ),
    (
        "tv_depth_spill_write_errors_total",
        "ADDED 2026-11-11 (operator Quote 53, card \"Trim CloudWatch metrics\": CloudWatch receives only the metrics an alarm reads). It was EMF-shipped and read by no alarm (docs/audits/2026-11-alarm-review.md), so it left the selector; it stays on the box's local /metrics. The same arm counts the rows on tv_depth_rows_dropped_total, which the kept market-data-persistence-loss page reads, and logs a coded error!.",
    ),
    (
        "tv_tick_rescue_deferred_to_wal_total",
        "ADDED 2026-09-26 (audit fix PR3). A CAUSE counter, not the loss \
     counter: every row it counts is ALSO counted on the shipped and alarmed \
     `tv_ticks_dropped_total` in the same arm, so the pager already fires, and \
     the arm writes a coded ERROR with `source = rescue_deferred_to_wal` naming \
     the cause and the sequence range. What is not available in CloudWatch is \
     the split between `deferred to the WAL` and `lost`. Held local for the \
     same budget lever as `tv_spill_free_probe_blind_total` below: ship it in \
     the change that takes that lever.",
    ),
    (
        "tv_depth_rescue_deferred_to_wal_total",
        "ADDED 2026-09-26 (audit fix PR3). The depth twin of the row above: \
     every row it counts is also counted on the shipped `tv_depth_rows_dropped_total` \
     in the same arm, with a coded ERROR carrying \
     `source = depth_rescue_deferred_to_wal`. Held local for the same budget lever.",
    ),
    (
        "tv_tick_volume_saturated_total",
        "UNREACHABLE today, by construction. `saturate_volume_to_i64` narrows a \
     u64 cumulative volume onto the LONG column, and every live source is \
     narrower or equal (`ParsedTick::volume` is u32; Groww and TrueData day \
     volume are i64), so the saturating arm cannot be reached from \
     `TickRow::from_parsed_tick`. It is a boundary guard held for a future \
     u64-wide feed. Shipping it would pay ~$0.30/mo for a series that is \
     structurally incapable of moving — the inverse of the defect this guard \
     exists to catch, and just as wasteful. Ship it in the same change that \
     introduces a u64-wide volume source, not before.",
    ),
    (
        "tv_spill_free_probe_blind_total",
        "CORRECTED 2026-09-01 (adversarial review). The previous text rested \
     this whole exemption on the claim that the floor `deliberately fails OPEN \
     there ... so the write proceeds`. That is FALSE for half the surface. \
     Ticks fail OPEN (the write proceeds and this counter marks it), but DEPTH \
     fails CLOSED — the rows are refused and permanently dropped — and as of \
     this change BOTH tiers also increment it at the soft-ceiling arm, where \
     both refuse. So the counter now means `wrote blind` for one tier and \
     `dropped rows` for the other, and an exemption argued from the wrong half \
     is exactly the stale-claim class this repository has twice recorded \
     manufacturing false findings. \
     STILL HELD LOCAL, on a narrower and honest argument: the LOSS is already \
     shipped and alarmed (`tv_ticks_dropped_total`, \
     `tv_depth_rows_dropped_total`, `tv_ticks_lost_total`), and every blind \
     refusal already writes a coded ERROR naming the cause verbatim — `the \
     free-space probe failed — refusing rather than growing blind` — so the \
     cause IS discoverable today, in logs. What is not available is the \
     ability to ALARM on the cause. \
     THE BLOCKER IS A BUDGET LEVER, NOT A JUDGEMENT CALL. \
     `cloudwatch_app_alarms_wiring::test_emf_metric_selectors_name_count_is_pinned` \
     records the maximal month at ~$123.88 against the automatic \
     STOP_EC2_INSTANCES line at $117.00 and the operator's $125 hard cap — \
     under $1.20 of room — and states in terms that the next addition of ANY \
     size must come with a LEVER rather than a cost note. The lever exists and \
     is already operator-approved in principle: the Quote 10 Elastic IP \
     release (-$3.60/mo), bundled with an instance recreate. Ship this name in \
     the change that takes that lever, or in any change that otherwise returns \
     the maximal month below $117 — not before, because a name that stops the \
     trading box mid-month costs more than the blindness it cures. \
     AMENDED 2026-10-05 (noise lock §2.10): the DEPTH slice, where rows are \
     refused, is now paged by `tv-<env>-market-data-refused` through a log \
     metric filter on the metrics log (deploy/aws/terraform/loss-group-alarms.tf). \
     That route adds no EMF name, so it does not touch the selector this guard \
     reads, and the name stays out of the selector. The tick slice (wrote \
     blind, nothing refused) is still not alarmed.",
    ),
    // Wave-27 (2026-12-13): unblinding `loss_writer_metrics_are_shipped_guard`
    // via `production_code_only` + file-local `const` resolution surfaced these
    // 30 pre-existing operational metrics in `tick_persistence.rs` and
    // `depth_persistence.rs` that were previously hidden below mid-file
    // `#[cfg(test)]` helpers or behind `const` aliases. All 30 stay local
    // `/metrics` only per operator Quote 53 (CloudWatch EMF ships only metrics
    // read by an alarm; zero new EMF spend):
    (
        "tv_depth_rescue_abandoned_total",
        "ADDED Wave-27 (unblinded const): emits coded error!(code=HOT-PATH-02) beside the increment (paged by error-code-alarms.tf) and its paired loss is covered by EMF-shipped tv_depth_rows_dropped_total; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_book_layout_refused_total",
        "ADDED Wave-27 (unblinded const): NOT a loss counter — depth_persistence.rs:714 confirms zero rows are lost (rows fall back to market_depth); local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_book_self_heal_total",
        "ADDED Wave-27 (unblinded const): NOT a loss counter — counts successful schema self-heal of market_depth_book; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_nonfinite_columns_total",
        "ADDED Wave-27 (unblinded const): NOT a tick-loss counter — counts NaN/Inf optional columns nulled while keeping the tick row intact; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_spill_quarantine_pruned_total",
        "ADDED Wave-27 (unblinded const): housekeeping counter for expired corrupt quarantine files pruned after retention; no live data dropped; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_encoded_over_ceiling_total",
        "ADDED Wave-27 (unblinded post-helper): staging buffer size-ceiling telemetry — rows still flush normally with zero loss; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_stage_grow_total",
        "ADDED Wave-27 (unblinded post-helper): staging arena growth diagnostic — never drops a row; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_stage_pin_cut_total",
        "ADDED Wave-27 (unblinded post-helper): staging arena pin-cut diagnostic — never drops a row; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_stage_presize_fresh_total",
        "ADDED Wave-27 (unblinded post-helper): staging arena presize diagnostic — never drops a row; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_stage_grow_total",
        "ADDED Wave-27 (unblinded post-helper): depth staging arena growth diagnostic — never drops a row; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_stage_pin_cut_total",
        "ADDED Wave-27 (unblinded post-helper): depth staging arena pin-cut diagnostic — never drops a row; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_stage_presize_fresh_total",
        "ADDED Wave-27 (unblinded post-helper): depth staging arena presize diagnostic — never drops a row; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_flush_offloaded_total",
        "ADDED Wave-27 (unblinded post-helper): healthy async flush offload throughput counter; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_flush_queue_full_total",
        "ADDED Wave-27 (unblinded post-helper): flush offload queue backpressure diagnostic — rows spill/rescue safely and real loss is paged by tv_ticks_dropped_total/tv_ticks_lost_total; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_flush_retries_total",
        "ADDED Wave-27 (unblinded post-helper): transient ILP flush retry diagnostic — exhausted retries spill/page via shipped loss counters; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_flush_retries_skipped_total",
        "ADDED Wave-27 (unblinded post-helper): fast-fail retry skip diagnostic during outage — rows route straight to spill/rescue; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_flush_width_capped_total",
        "ADDED Wave-27 (unblinded post-helper): flush batch width cap diagnostic — remaining rows flush in next batch with zero loss; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_flush_offloaded_total",
        "ADDED Wave-27 (unblinded post-helper): healthy depth async flush offload counter; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_flush_queue_full_total",
        "ADDED Wave-27 (unblinded post-helper): depth flush offload backpressure diagnostic — rows spill/rescue and real loss pages via tv_depth_rows_dropped_total; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_flush_retries_total",
        "ADDED Wave-27 (unblinded post-helper): transient depth ILP flush retry diagnostic — exhausted retries spill/page via tv_depth_rows_dropped_total; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_flush_retries_skipped_total",
        "ADDED Wave-27 (unblinded post-helper): depth fast-fail retry skip diagnostic — rows route straight to spill/rescue; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_flush_width_capped_total",
        "ADDED Wave-27 (unblinded post-helper): depth flush batch width cap diagnostic — remaining rows flush in next batch with zero loss; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_rescue_queued_total",
        "ADDED Wave-27 (unblinded const): rescue-thread handoff diagnostic — rows are safely queued for spill; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_rescue_inline_fallback_total",
        "ADDED Wave-27 (unblinded const): synchronous inline spill fallback diagnostic — rows still land in spill; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_rescue_parked_total",
        "ADDED Wave-27 (unblinded const): parked tick rescue batch counter — rows remain held in memory awaiting rescue handoff; local /metrics only per Quote 53.",
    ),
    (
        "tv_tick_rescue_parked_bytes",
        "ADDED Wave-27 (unblinded const): gauge of bytes held in parked tick rescue queue; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_rescue_queued_total",
        "ADDED Wave-27 (unblinded const): depth rescue-thread handoff diagnostic — rows are safely queued for spill; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_rescue_inline_fallback_total",
        "ADDED Wave-27 (unblinded const): depth inline spill fallback diagnostic — rows still land in spill; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_rescue_parked_total",
        "ADDED Wave-27 (unblinded const): parked depth rescue batch counter — rows remain held awaiting rescue handoff; local /metrics only per Quote 53.",
    ),
    (
        "tv_depth_rescue_parked_bytes",
        "ADDED Wave-27 (unblinded const): gauge of bytes held in parked depth rescue queue; local /metrics only per Quote 53.",
    ),
    // Quote 73 (2026-12-30, sub-₹2,500/mo 10-alarm Free Tier): per-counter
    // `/metrics` log filters in live-lane-alarms.tf / loss-and-retention-alarms.tf
    // / loss-group-alarms.tf were retired to fit the 10-alarm Free Tier. Each
    // counter below stays emitted and zero-seeded on local `/metrics`, while
    // permanent market-data loss events continue paging via coded `HOT-PATH-02`
    // in `error-code-alarms.tf` (`errcode-data-loss`, Slot #8).
    (
        "tv_depth_rows_dropped_total",
        "Quote 73 (2026-12-30): local /metrics + coded HOT-PATH-02 -> errcode-data-loss (10-alarm Free Tier).",
    ),
    (
        "tv_depth_rows_out_of_window_refused_total",
        "Quote 73 (2026-12-30): local /metrics only (10-alarm Free Tier; out-of-window refusal is a boundary guard, not a silent drop).",
    ),
    (
        "tv_depth_rows_spilled_total",
        "Quote 73 (2026-12-30): local /metrics only (10-alarm Free Tier; spilled depth rows are rescued, not lost).",
    ),
    (
        "tv_quarantine_prune_refused_not_uploaded_total",
        "Quote 73 (2026-12-30): local /metrics only (10-alarm Free Tier; refusal preserves un-uploaded quarantine data).",
    ),
    (
        "tv_tick_rows_refused_total",
        "Quote 73 (2026-12-30): local /metrics + coded HOT-PATH-02 -> errcode-data-loss (10-alarm Free Tier).",
    ),
    (
        "tv_ticks_dropped_total",
        "Quote 73 (2026-12-30): local /metrics + coded HOT-PATH-02 -> errcode-data-loss (10-alarm Free Tier).",
    ),
    (
        "tv_ticks_lost_total",
        "Quote 73 (2026-12-30): local /metrics + coded HOT-PATH-02 -> errcode-data-loss (10-alarm Free Tier).",
    ),
    (
        "tv_ticks_out_of_window_refused_total",
        "Quote 73 (2026-12-30): local /metrics only (10-alarm Free Tier; out-of-window refusal is a boundary guard, not a silent drop).",
    ),
    (
        "tv_ticks_spilled_total",
        "Quote 73 (2026-12-30): local /metrics only (10-alarm Free Tier; spilled tick rows are rescued, not lost).",
    ),
];

fn read(rel: &str) -> String {
    std::fs::read_to_string(rel).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// Every `metrics::counter!("tv_...")` / `gauge!` / `histogram!` literal OR
/// file-local `const NAME: &str = "tv_..."` passed to those macros in a
/// source file.
fn emitted_metric_names(src: &str) -> Vec<String> {
    let mut consts = std::collections::BTreeMap::<String, String>::new();
    for line in src.lines() {
        let trimmed = line.trim();
        if let Some(after_const) = trimmed.split("const ").nth(1)
            && let Some((ident, rhs)) = after_const.split_once(':')
            && let Some((_, val_part)) = rhs.split_once('=')
            && let Some(body) = val_part.trim().strip_prefix('"')
            && let Some(end) = body.find('"')
        {
            let name = &body[..end];
            let ident = ident.trim();
            if name.starts_with("tv_") && !ident.is_empty() {
                consts.insert(ident.to_string(), name.to_string());
            }
        }
    }
    let mut out = Vec::new();
    for macro_name in ["counter!(", "gauge!(", "histogram!("] {
        let mut rest = src;
        while let Some(at) = rest.find(macro_name) {
            rest = &rest[at + macro_name.len()..];
            let trimmed = rest.trim_start();
            if let Some(body) = trimmed.strip_prefix('"') {
                if let Some(end) = body.find('"') {
                    let name = &body[..end];
                    if name.starts_with("tv_") {
                        out.push(name.to_string());
                    }
                }
            } else {
                let ident: String = trimmed
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
                    .collect();
                let short = ident.rsplit("::").next().unwrap_or_default();
                if let Some(resolved) = consts.get(short) {
                    out.push(resolved.clone());
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn strip_hcl_comments(raw: &str) -> String {
    raw.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

fn hcl_map_body_opt<'a>(src: &'a str, header: &str) -> Option<&'a str> {
    let (_, rest) = src.split_once(header)?;
    let mut depth = 1usize;
    let mut end = rest.len();
    let mut in_str = false;
    let mut esc = false;
    for (idx, ch) in rest.char_indices() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    end = idx;
                    break;
                }
            }
            _ => {}
        }
    }
    Some(&rest[..end])
}

fn reaches_cloudwatch(
    name: &str,
    selector: &str,
    live_lane_tf: &str,
    loss_ret_tf: &str,
    loss_group_tf: &str,
) -> bool {
    if selector.contains(name) {
        return true;
    }
    if let Some(suffix) = name.strip_prefix("tv_")
        && hcl_map_body_opt(live_lane_tf, "live_lane_counter_filters = {")
            .is_some_and(|m| m.contains(&format!("suffix = \"{suffix}\"")))
    {
        return true;
    }
    if hcl_map_body_opt(loss_ret_tf, "market_data_persistence_loss_filters = {")
        .is_some_and(|m| m.contains(&format!("counter = \"{name}\"")))
    {
        return true;
    }
    if loss_ret_tf.contains(&format!("$.{name} > 0")) {
        return true;
    }
    hcl_map_body_opt(loss_group_tf, "loss_group_packed_filters = {")
        .is_some_and(|m| m.contains(&format!("$.{name} > 0")))
}

#[test]
fn every_metric_the_loss_writers_emit_reaches_cloudwatch() {
    let selector = read("../../deploy/aws/cloudwatch-agent.json");
    let live_lane_tf = strip_hcl_comments(&read("../../deploy/aws/terraform/live-lane-alarms.tf"));
    let loss_ret_tf = strip_hcl_comments(&read(
        "../../deploy/aws/terraform/loss-and-retention-alarms.tf",
    ));
    let loss_group_tf =
        strip_hcl_comments(&read("../../deploy/aws/terraform/loss-group-alarms.tf"));
    let errcode_tf = strip_hcl_comments(&read("../../deploy/aws/terraform/error-code-alarms.tf"));
    assert!(
        selector.contains("metric_selectors"),
        "the EMF selector moved — this guard is reading the wrong file and \
         would pass vacuously"
    );
    // Non-vacuity: a kept EMF gauge must match reaches_cloudwatch, a bogus name
    // must not, and coded HOT-PATH-02 must stay covered by errcode-data-loss.
    assert!(
        reaches_cloudwatch(
            "tv_dhan_feed_last_tick_age_secs",
            &selector,
            &live_lane_tf,
            &loss_ret_tf,
            &loss_group_tf,
        ),
        "known kept EMF gauge missing from reaches_cloudwatch — the scan is broken"
    );
    assert!(
        !reaches_cloudwatch(
            "tv_definitely_not_a_real_metric_total",
            &selector,
            &live_lane_tf,
            &loss_ret_tf,
            &loss_group_tf,
        ),
        "reaches_cloudwatch matched a nonexistent metric — the predicate is vacuous"
    );
    assert!(
        errcode_tf.contains("HOT-PATH-02"),
        "HOT-PATH-02 must remain covered by error-code-alarms.tf under Quote 73"
    );

    let mut unshipped: Vec<(String, &str)> = Vec::new();
    let mut all_emitted: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for file in ["src/tick_persistence.rs", "src/depth_persistence.rs"] {
        let whole = read(file);
        // Production code only (blanks inline `#[cfg(test)]` mod blocks without
        // truncating at mid-file `#[cfg(test)]` helper methods), with comments stripped.
        let prod = tickvault_common::source_scan::strip_rust_comments(
            &tickvault_common::source_scan::production_code_only(&whole),
        );
        assert!(
            prod.len() > 1_000,
            "{file}: the production half scanned as {} bytes — the split \
             marker moved and this guard is checking nothing",
            prod.len()
        );
        let names = emitted_metric_names(&prod);
        assert!(
            names.len() >= 5,
            "{file}: found only {} emitted metric name(s). These writers emit \
             many — the extractor is broken",
            names.len()
        );
        for name in names {
            all_emitted.insert(name.clone());
            let exempt = DELIBERATELY_LOCAL_ONLY.iter().any(|(n, _)| *n == name);
            if !exempt
                && !reaches_cloudwatch(
                    &name,
                    &selector,
                    &live_lane_tf,
                    &loss_ret_tf,
                    &loss_group_tf,
                )
            {
                unshipped.push((name, file));
            }
        }
    }

    // Core loss counters MUST still be emitted in Rust (local /metrics stays alive).
    for core_loss in [
        "tv_ticks_dropped_total",
        "tv_ticks_lost_total",
        "tv_depth_rows_dropped_total",
    ] {
        assert!(
            all_emitted.contains(core_loss),
            "core loss counter `{core_loss}` disappeared from production loss writers"
        );
    }

    assert!(
        unshipped.is_empty(),
        "these metrics are emitted by a writer that can PERMANENTLY DESTROY \
         market data, and are unaccounted for:\n{}\n\nRoute each or add it to \
         DELIBERATELY_LOCAL_ONLY with a written reason.",
        unshipped
            .iter()
            .map(|(n, f)| format!("  {n}  ({f})"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// Bite-proof for the extractor.
///
/// The two ways this guard could be vacuous are an extractor that finds
/// nothing (every check trivially passes) and one that finds names the file
/// does not emit. Both are exercised against fixtures, so the proof does not
/// move when the real files do.
#[test]
fn guard_self_test() {
    let src = r#"
        const LOCAL_METRIC: &str = "tv_local_const_total";
        metrics::counter!("tv_real_one_total").increment(1);
        metrics::gauge!("tv_real_gauge").set(1.0);
        metrics::histogram!("tv_real_hist").record(1.0);
        metrics::counter!(LOCAL_METRIC).increment(1);
        metrics::counter!(SOME_EXTERNAL_CONST).increment(1);
        let s = "tv_not_a_metric_just_a_string";
        counter!("not_prefixed_total").increment(1);
    "#;
    let found = emitted_metric_names(src);
    assert_eq!(
        found,
        vec![
            "tv_local_const_total".to_string(),
            "tv_real_gauge".to_string(),
            "tv_real_hist".to_string(),
            "tv_real_one_total".to_string()
        ],
        "the extractor must find the three tv_-prefixed literals plus the \
         file-local const alias, and ignore external/unresolved consts, bare \
         strings, and unprefixed names"
    );
    assert!(
        emitted_metric_names("no metrics here at all").is_empty(),
        "a file with no metrics must yield none, not a phantom"
    );
}
