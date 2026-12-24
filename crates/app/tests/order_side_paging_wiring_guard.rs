//! Source-scan ratchet — cluster-C order-side PAGING wired end-to-end
//! (2026-07-14). Pins the counter-side paging chain in lockstep so a
//! rename / deletion on ANY side (main.rs pre-registration, either
//! terraform shape) fails the build:
//!
//! 1. main.rs pre-registers `tv_orders_rejected_total` + both
//!    `tv_orders_placed_total{mode}` series at 0 AFTER the metrics
//!    recorder installs (the feed-stall round-5 first-sample-baseline
//!    lesson — the CW agent's delta pipeline drops each counter series'
//!    first sample, so a lazily-born rejected-counter loses the session's
//!    FIRST rejection and alarm #10 stays dead for single-rejection
//!    sessions).
//! 2. `deploy/aws/terraform/order-side-alarms.tf` extracts the placed
//!    counter into the DERIVED `tv_orders_placed_delta_total` name on the
//!    `/tickvault/<env>/metrics` log group (the seal-drop-alarm.tf house
//!    pattern) and the storm alarm reads that same derived name.
//! 3. The daily-loss alarm ships ARMED (arm-on-arrival — tv_daily_pnl is
//!    cluster A's emit) with `ok_actions = []` + `notBreaching` and
//!    WITHOUT `actions_enabled = false`.
//! 4. The fill-lag alarm is DELETED (2026-10-22, Quote 37 alarm review) until
//!    its metric gains an emitter (`tv_order_fill_lag_seconds` has none).
//!
//! House precedents: `seal_drop_paging_wiring_guard.rs` (this file's
//! template — post-install registration ordering, string-aware HCL
//! stripper + self-test, needles built from the real literals),
//! `auth_failed_alarm_wiring_guard.rs`.
//! Runbook: `.claude/rules/project/wave-2-error-codes.md` (AUDIT-06) +
//! `.claude/rules/project/gap-enforcement.md` (OMS-GAP-02 / RISK-GAP-01).

use std::fs;
use std::path::PathBuf;

fn read_repo_file(rel_from_app: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel_from_app);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display())) // APPROVED: test
}

/// Strip `//`-line-comments (treating `://` URL scheme separators as code)
/// so a comment mentioning a needle can never satisfy the scan.
fn strip_line_comments(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    for line in body.lines() {
        let bytes = line.as_bytes();
        let mut cut = line.len();
        let mut i = 0;
        while i + 1 < bytes.len() {
            if bytes[i] == b'/' && bytes[i + 1] == b'/' && (i == 0 || bytes[i - 1] != b':') {
                cut = i;
                break;
            }
            i += 1;
        }
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}

/// Everything strictly before the first top-level `#[cfg(test)]` — the
/// production region (robust to code after `mod tests`).
fn production_region(body: &str) -> &str {
    body.split("#[cfg(test)]").next().unwrap_or(body)
}

/// Strip `#`-comments from an HCL (terraform) body, STRING-AWARE: a `#`
/// inside a double-quoted string (e.g. an alarm_description's "criterion
/// #5") is kept as code. The seal-drop guard's 2026-07-09 hostile-review
/// lesson: comments can never be terraform configuration, so they are
/// removed before matching — otherwise the tf file's own header comment
/// satisfies the `ok_actions=[]` needle (the vacuous-guard false-OK class).
fn strip_hcl_comments(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    for line in body.lines() {
        let bytes = line.as_bytes();
        let mut in_str = false;
        let mut esc = false;
        let mut cut = line.len();
        for (i, &b) in bytes.iter().enumerate() {
            if esc {
                esc = false;
                continue;
            }
            match b {
                b'\\' if in_str => esc = true,
                b'"' => in_str = !in_str,
                b'#' if !in_str => {
                    cut = i;
                    break;
                }
                _ => {}
            }
        }
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}

#[test]
fn test_hcl_comment_stripper_selftest() {
    // Anti-vacuity self-test (house-mandatory): the stripper must drop
    // comment text (incl. a comment mentioning ok_actions = []) while
    // keeping a `#` inside a quoted string intact.
    let src = "# header ok_actions = [] comment\n\
               alarm_description = \"criterion #5 - kept\"\n\
               real_attr = 1 # trailing comment ok_actions = []\n";
    let stripped = strip_hcl_comments(src);
    assert!(
        !compact(&stripped).contains("ok_actions=[]"),
        "comment text survived HCL stripping: {stripped}"
    );
    assert!(
        stripped.contains("criterion #5 - kept") && stripped.contains("real_attr = 1"),
        "string or code text was wrongly removed: {stripped}"
    );
}

/// Whitespace-compacted form so rustfmt / terraform-fmt re-wrapping and
/// alignment can never hide a real site from a contiguous needle.
fn compact(body: &str) -> String {
    body.chars().filter(|c| !c.is_whitespace()).collect()
}

const REJECTED_COUNTER: &str = "tv_orders_rejected_total";
const PLACED_COUNTER: &str = "tv_orders_placed_total";
const PLACED_DERIVED: &str = "tv_orders_placed_delta_total";
const ORDER_SIDE_TF: &str = "../../deploy/aws/terraform/order-side-alarms.tf";

#[test]
fn test_order_counters_preregistered_after_recorder_install() {
    // Production region only: a future #[cfg(test)] block in main.rs
    // mentioning the counters must never satisfy this scan.
    let full = read_repo_file("src/main.rs");
    let main_src = strip_line_comments(production_region(&full));
    let install = main_src
        .find("observability::init_metrics(")
        .expect("the metrics recorder install site must exist in main.rs"); // APPROVED: test
    let compact_main = compact(&main_src);
    for needle in [
        format!("counter!(\"{REJECTED_COUNTER}\").increment(0)"),
        format!("counter!(\"{PLACED_COUNTER}\",\"mode\"=>\"paper\").increment(0)"),
        format!("counter!(\"{PLACED_COUNTER}\",\"mode\"=>\"live\").increment(0)"),
    ] {
        assert!(
            compact_main.contains(&needle),
            "main.rs must pre-register the order-side counter series at 0 \
             (missing compacted needle: {needle}) — without it the CW agent's \
             dropped-first-sample delta baseline eats the session's FIRST \
             rejection/placement and alarm #10 / the storm alarm are dead \
             for single-event sessions"
        );
    }
    // Source-order: the registrations must sit AFTER the recorder install
    // (a pre-install registration resolves to the no-op recorder — the VOID
    // round-4 class from the feed-stall lesson).
    let reg = main_src.find(&format!("\"{REJECTED_COUNTER}\"")).expect(
        "main.rs must pre-register tv_orders_rejected_total post-install", // APPROVED: test
    );
    assert!(
        install < reg,
        "the order-side counter registrations in main.rs must come AFTER \
         observability::init_metrics — a pre-install registration registers \
         nothing"
    );
}

/// The person who answers the storm page is sent to the table that holds the
/// paper orders. `order_audit` gets no paper placement (2026-12-24).
#[test]
fn test_regression_orders_storm_text_names_the_table_with_the_paper_orders() {
    let tf = strip_hcl_comments(&read_repo_file(ORDER_SIDE_TF));
    let text = tf
        .split("resource \"aws_cloudwatch_metric_alarm\" \"orders_placed_storm\"")
        .nth(1)
        .and_then(|block| block.lines().find(|l| l.contains("alarm_description")))
        .expect("the storm alarm has a description"); // APPROVED: test
    assert!(text.contains("paper orders are in the live_order_events table"));
    assert!(!text.contains("order_audit table has"));
}

#[test]
fn test_orders_placed_filter_shape_matches_emitted_series() {
    let tf = compact(&strip_hcl_comments(&read_repo_file(ORDER_SIDE_TF)));
    // The filter extracts the REAL emitted counter name from the metrics
    // log group into the DERIVED name (never the raw identity — a future
    // EMF allowlisting of the raw name must not double-count).
    assert!(
        tf.contains(&format!("pattern=\"{{$.{PLACED_COUNTER}>0}}\"")),
        "order-side-alarms.tf filter pattern must match the real emitted \
         series field $.{PLACED_COUNTER} > 0 (sparse, mode-agnostic)"
    );
    assert!(
        tf.contains(&format!("name=\"{PLACED_DERIVED}\"")),
        "the filter transformation must publish the DERIVED name {PLACED_DERIVED}"
    );
    assert!(
        tf.contains(&format!("value=\"$.{PLACED_COUNTER}\"")),
        "the filter transformation value must read $.{PLACED_COUNTER}"
    );
    assert!(
        tf.contains("log_group_name=\"/tickvault/${var.environment}/metrics\""),
        "the filter must ride the /tickvault/<env>/metrics log group \
         (the per-scrape delta shipping leg)"
    );
    // The storm alarm reads the derived name with the storm shape.
    assert!(
        tf.contains(&format!("metric_name=\"{PLACED_DERIVED}\""))
            && tf.contains("comparison_operator=\"GreaterThanOrEqualToThreshold\"")
            && tf.contains("threshold=50")
            && tf.contains("statistic=\"Sum\""),
        "the orders-placed-storm alarm must read {PLACED_DERIVED} with \
         Sum >= 50 per window"
    );
}

#[test]
fn test_daily_loss_alarm_is_armed_with_no_ok_actions_and_not_breaching() {
    let raw = read_repo_file(ORDER_SIDE_TF);
    let stripped = strip_hcl_comments(&raw);
    // Isolate the daily-loss alarm resource block.
    let start = stripped
        .find("resource \"aws_cloudwatch_metric_alarm\" \"daily_loss_breach\"")
        .expect("order-side-alarms.tf must define the daily_loss_breach alarm"); // APPROVED: test
    let rest = &stripped[start..];
    let end = rest[1..].find("\nresource ").map_or(rest.len(), |i| i + 1);
    let block = compact(&rest[..end]);
    assert!(
        block.contains("alarm_name=\"tv-${var.environment}-daily-loss-breach\""),
        "daily-loss alarm name shape drifted"
    );
    assert!(
        block.contains("metric_name=\"tv_daily_pnl\"")
            && block.contains("comparison_operator=\"LessThanThreshold\"")
            && block.contains("statistic=\"Minimum\"")
            && block.contains("treat_missing_data=\"notBreaching\""),
        "daily-loss alarm must read tv_daily_pnl Minimum < threshold with \
         notBreaching (dormant-silent in dry-run — arm-on-arrival)"
    );
    assert!(
        block.contains("ok_actions=[]"),
        "daily-loss alarm must carry NO ok_actions — the risk-engine halt \
         latch outlives an intraday MTM bounce (Rule-11 false-recovery)"
    );
    assert!(
        !block.contains("actions_enabled=false"),
        "daily-loss alarm must ship ARMED (missing-data physics keep it \
         silent in dry-run) — actions_enabled=false would need a tf change \
         at cluster-A arrival, defeating arm-on-arrival"
    );
}

#[test]
fn test_fill_lag_alarm_is_deleted_while_its_metric_has_no_emitter() {
    // 2026-10-22 (plan item 65, the alarm review under operator Quote 37,
    // dhan-rest-only-noise-lock-2026-07-14.md §2.14): the disarmed fill-lag
    // alarm was DELETED. tv_order_fill_lag_seconds has no emit site and the
    // alarm shipped with actions_enabled = false, so it paged nobody and read
    // green over nothing. It may return only with its Phase-1 emitter, which
    // storage's cloudwatch_dormant_alarms_guard checks against crates/*/src.
    let raw = read_repo_file(ORDER_SIDE_TF);
    let stripped = strip_hcl_comments(&raw);
    assert!(
        !stripped.contains("resource \"aws_cloudwatch_metric_alarm\" \"order_fill_lag_high\""),
        "order-side-alarms.tf defines order_fill_lag_high again; ship its \
         emitter in the same change (noise-lock §2.14)"
    );
    assert!(
        stripped.contains("resource \"aws_cloudwatch_metric_alarm\" \"daily_loss_breach\""),
        "non-vacuity: the stripped file must still carry the daily-loss alarm"
    );
}

// ---------------------------------------------------------------------------
// Audit PR42a (2026-10-01): one shipped counter for three SEBI-row losses
// ---------------------------------------------------------------------------

const CHAIN_LOST_COUNTER: &str = "tv_order_audit_chain_lost_total";

/// Everything before the first TOP-LEVEL `#[cfg(test)]` (column 0). The
/// writers carry indented `#[cfg(test)]` helpers above their emit sites, so
/// `production_region` would cut them off.
fn before_test_module(body: &str) -> &str {
    body.split("\n#[cfg(test)]").next().unwrap_or(body)
}

/// Each source the chain counter carries, with the file that emits it. The
/// emit (`.increment(n)`) and the seed (`.increment(0)`) must both be there,
/// in production code, under that source label.
const CHAIN_LOST_SOURCES: &[(&str, &str)] = &[
    (
        "../storage/src/pnl_audit_persistence.rs",
        "pnl_audit_discarded",
    ),
    (
        "../storage/src/order_leg_pnl_persistence.rs",
        "order_leg_pnl_discarded",
    ),
    ("src/dhan_order_push_observability.rs", "order_push_lagged"),
];

#[test]
fn test_chain_lost_counter_is_emitted_and_seeded_at_every_source() {
    for (file, source) in CHAIN_LOST_SOURCES {
        let body = read_repo_file(file);
        let prod = compact(&strip_line_comments(before_test_module(&body)));
        let series = format!("\"{CHAIN_LOST_COUNTER}\",\"source\"=>\"{source}\")");
        let emits: Vec<&str> = prod
            .match_indices(&series)
            .map(|(i, _)| &prod[i..])
            .collect();
        assert!(
            emits
                .iter()
                .any(|tail| tail[series.len()..].starts_with(".increment(0)")),
            "{file}: {CHAIN_LOST_COUNTER}{{source={source}}} is not seeded at 0, so its \
             first loss would be the sample the CloudWatch agent drops"
        );
        assert!(
            emits.iter().any(|tail| {
                let rest = &tail[series.len()..];
                rest.starts_with(".increment(") && !rest.starts_with(".increment(0)")
            }),
            "{file}: {CHAIN_LOST_COUNTER}{{source={source}}} is never incremented by the loss"
        );
    }
}

#[test]
fn test_order_push_lag_is_a_coded_error() {
    let body = read_repo_file("src/dhan_order_push_observability.rs");
    let prod = compact(&strip_line_comments(production_region(&body)));
    let arm = prod
        .split("RecvError::Lagged(skipped))=>{")
        .nth(1)
        .expect("the Lagged arm is gone"); // APPROVED: test
    let arm = arm.split("RecvError::Closed").next().unwrap_or(arm);
    assert!(
        arm.contains("error!(code=ErrorCode::Audit06OrderWriteFailed.code_str(),"),
        "the order-push Lagged arm must log a coded AUDIT-06 error; skipped updates \
         are lost SEBI rows"
    );
    assert!(
        !arm.contains("warn!("),
        "the order-push Lagged arm is back to a warn!"
    );
}

#[test]
fn test_chain_loss_alarm_sums_the_chain_lost_counter() {
    let tf = compact(&strip_hcl_comments(&read_repo_file(ORDER_SIDE_TF)));
    assert!(
        tf.contains(&format!("counter=\"{CHAIN_LOST_COUNTER}\"")),
        "order-side-alarms.tf log metric filters no longer route {CHAIN_LOST_COUNTER}"
    );
    assert!(
        tf.contains("name=\"tv_order_audit_chain_loss_total\""),
        "order-side-alarms.tf log metric filters no longer emit tv_order_audit_chain_loss_total"
    );
    let block = tf
        .split("resource\"aws_cloudwatch_metric_alarm\"\"order_audit_chain_loss\"{")
        .nth(1)
        .expect("order_audit_chain_loss alarm is gone"); // APPROVED: test
    let block = block.split("resource\"").next().unwrap_or(block);
    assert!(
        block.contains("metric_name=\"tv_order_audit_chain_loss_total\""),
        "order_audit_chain_loss no longer reads tv_order_audit_chain_loss_total"
    );
    assert!(
        block.contains("ok_actions=[]"),
        "the chain-loss alarm gained ok_actions"
    );
}
