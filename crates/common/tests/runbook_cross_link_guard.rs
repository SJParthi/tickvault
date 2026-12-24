//! Runbook cross-link guard — every `docs/runbooks/*.md` file the
//! index claims exists MUST actually exist, and every path it
//! references (`.claude/rules/...`, `scripts/...`, `deploy/...`,
//! `crates/...`) must resolve on disk.
//!
//! Prevents runbook rot — the #1 failure mode for ops docs is stale
//! links that look authoritative but point at renamed/deleted paths.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

const RUNBOOK_DIR: &str = "docs/runbooks";

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn runbook_paths() -> Vec<PathBuf> {
    let dir = workspace_root().join(RUNBOOK_DIR);
    let entries = fs::read_dir(&dir).unwrap_or_else(|e| {
        // 2026-08-10: was a silent `else { return; }` — an unreadable or
        // MISSING directory became "nothing to check, pass", so the guard
        // could report green while scanning zero files.
        panic!("guard corpus unreadable {:?}: {}", &dir, e)
    });
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("md"))
        .collect()
}

#[test]
fn runbook_dir_has_at_least_readme_and_two_deep_dives() {
    let files: HashSet<String> = runbook_paths()
        .iter()
        .filter_map(|p| p.file_name().and_then(|s| s.to_str()).map(String::from))
        .collect();

    // 2026-05-25 Phase A deletion: dashboards.md removed under CloudWatch-
    // only migration (operator decision 2026-05-20: "except QuestDB, app,
    // and CloudWatch we planned to remove everything"). Grafana retired.
    for required in ["README.md", "auth.md", "zero-tick-loss.md"] {
        assert!(
            files.contains(required),
            "docs/runbooks/ missing {required}"
        );
    }
}

/// Pre-existing broken runbook links we don't own in this session.
/// Every entry must have a justification comment + TODO marker so the
/// allowlist stays shrinking.
const KNOWN_BROKEN_ALLOWLIST: &[&str] = &[
    // RESOLVED 2026-06-06: docs/runbooks/github-oidc-setup.md authored
    // (aws-deploy.md step 1 now resolves) — allowlist entry removed.
    // RESOLVED 2026-06-06: daily-operations.md typo fixed
    // (`override_log.md` -> the existing `override-log.md`) — entry removed.
    // 2026-05-18 PR #1 (AWS-lifecycle 14-PR sequence) entries —
    // pre-existing stale references from main that surfaced when PR #1
    // landed the option_chain_cross_verify rule file. None caused by
    // PR #1 itself. Each will be cleaned up by the matching deletion
    // PR in the 14-PR sequence per `.claude/plans/aws-lifecycle/THE-FINAL-PLAN.md`.
    //
    // phase2-empty-plan.md references a deleted source file.
    // TODO: PR #5 (delete Phase 2 dispatcher) will also update this
    // runbook to point at the indices-only architecture instead.
    "crates/core/src/instrument/phase2_scheduler.rs",
    // movers.md + phase-4b-movers-cleanup.md reference a deleted source
    // file. TODO: PR #2 (delete movers pipeline) will mark both runbooks
    // as superseded.
    "crates/storage/src/movers_persistence.rs",
    // phase-1-monitoring-rubric.md references a plan doc that was
    // archived. TODO: PR #11 docs cleanup updates this runbook.
    ".claude/plans/friday-may-15-mega/topic-PHASE-1-RUBRIC-VERDICT.md",
    // operator-end-to-end-automation.md references a bootstrap script
    // designed in the runbook §4 but not yet implemented. TODO: PR #13
    // commits `scripts/aws-bootstrap.sh` per the design in the runbook.
    "scripts/aws-bootstrap.sh",
    // CloudWatch-only migration retired the Grafana, Prometheus and
    // Alertmanager infra trees. Runbooks still reference the old dashboard
    // + alert + config files; they'll be regenerated once CloudWatch
    // dashboards + alarms land. Tracking:
    // `.claude/plans/active-plan-observability-cloudwatch-only.md`.
    "deploy/docker/grafana/dashboards/auth-health.json", // #O1
    "deploy/docker/grafana/dashboards/trading-flow.json", // #O1
    "deploy/docker/grafana/dashboards/operator-health.json", // #O1
    "deploy/docker/grafana/dashboards/data-lifecycle.json", // #O1
    "deploy/docker/grafana/provisioning/alerting/alerts.yml", // #O1
    "crates/storage/tests/operator_health_dashboard_guard.rs", // #O1
    "deploy/docker/alertmanager/alertmanager.yml",       // #O2
    "deploy/docker/prometheus/prometheus.yml",           // #O3
    "deploy/docker/prometheus/rules/tickvault-alerts.yml", // #O3
];

#[test]
fn every_repo_path_referenced_in_runbooks_resolves() {
    // Scan every runbook file for inline paths starting with
    // `.claude/`, `scripts/`, `deploy/`, `crates/`, `docs/`.
    // Every such path must resolve on disk. Misses catch stale
    // references before they end up in a Telegram alert body.
    let root = workspace_root();
    let allow: std::collections::HashSet<&'static str> =
        KNOWN_BROKEN_ALLOWLIST.iter().copied().collect();
    let mut missing: Vec<String> = Vec::new();

    for runbook in runbook_paths() {
        let text = fs::read_to_string(&runbook).unwrap_or_default();
        let name = runbook.file_name().and_then(|s| s.to_str()).unwrap_or("?");

        for path in extract_repo_paths(&text) {
            if allow.contains(path.as_str()) {
                continue;
            }
            let full = root.join(&path);
            if !full.exists() {
                missing.push(format!(
                    "  {} references `{}` — does not exist on disk ({})",
                    name,
                    path,
                    full.display()
                ));
            }
        }
    }

    assert!(
        missing.is_empty(),
        "runbooks reference paths that don't exist:\n{}\n\n\
         Either create the referenced file or update the runbook.",
        missing.join("\n")
    );
}

/// Extract `.claude/...`, `scripts/...`, `deploy/...`, `crates/...`,
/// `docs/...` paths from runbook text. Strips common markdown
/// decoration (backticks, brackets, parens) and trailing punctuation.
fn extract_repo_paths(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let prefixes = [".claude/", "scripts/", "deploy/", "crates/", "docs/"];

    for line in text.lines() {
        // Skip URLs — we only care about repo-relative paths.
        for prefix in &prefixes {
            let mut cursor = 0;
            while let Some(idx) = line[cursor..].find(prefix) {
                let absolute = cursor + idx;
                // Must be at a word boundary.
                if absolute > 0 {
                    let prev = line.as_bytes()[absolute - 1];
                    if prev.is_ascii_alphanumeric() || prev == b'/' || prev == b'-' || prev == b'_'
                    {
                        cursor = absolute + prefix.len();
                        continue;
                    }
                }
                let tail = &line[absolute..];
                let end = tail.find(|c: char| {
                    !(c.is_ascii_alphanumeric() || c == '/' || c == '.' || c == '_' || c == '-')
                });
                let path_str = match end {
                    Some(e) => &tail[..e],
                    None => tail,
                };
                // Skip wildcards and patterns — they're intentionally
                // not filesystem paths.
                if path_str.contains('*') || path_str.ends_with('/') || path_str.is_empty() {
                    cursor = absolute + prefix.len();
                    continue;
                }
                // Skip placeholder patterns like `YYYY-MM-DD-` or
                // `<slug>` that appear in templates, not real paths.
                // Heuristic: path ends with `-` (unfilled placeholder)
                // OR contains obvious placeholder tokens.
                if path_str.ends_with('-') || path_str.contains("YYYY") || path_str.contains("<") {
                    cursor = absolute + prefix.len();
                    continue;
                }
                // Skip trailing dot (sentence terminator) or comma.
                let cleaned = path_str.trim_end_matches(['.', ',', ':', ';']);
                if !cleaned.is_empty() {
                    out.push(cleaned.to_string());
                }
                cursor = absolute + prefix.len();
            }
        }
    }

    // De-duplicate.
    let set: HashSet<String> = out.into_iter().collect();
    set.into_iter().collect()
}

#[test]
fn extract_repo_paths_handles_markdown_decoration() {
    let text = r#"
        Read `crates/common/src/error_code.rs` first.
        Runbook: `.claude/rules/project/gap-enforcement.md`
        Dashboard: `deploy/docker/grafana/dashboards/operator-health.json`
    "#;
    let paths = extract_repo_paths(text);
    assert!(paths.iter().any(|p| p == "crates/common/src/error_code.rs"));
    assert!(
        paths
            .iter()
            .any(|p| p == ".claude/rules/project/gap-enforcement.md")
    );
    assert!(
        paths
            .iter()
            .any(|p| p == "deploy/docker/grafana/dashboards/operator-health.json")
    );
}

#[test]
fn extract_repo_paths_skips_wildcards() {
    let text = "see .claude/rules/*.md for all rules";
    let paths = extract_repo_paths(text);
    assert!(paths.is_empty(), "wildcards should be skipped: {paths:?}");
}

/// Runbooks a person opens in a hurry. Every number they name must exist.
const COUNTER_CHECKED_RUNBOOKS: &[&str] = &["auth.md", "feed-messages-unreadable.md"];

/// Every `tv_*` metric name in `text`. A name ending in `_` is a search
/// pattern (`tv_token_`), not a metric.
fn metric_names(text: &str) -> HashSet<&str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| word.starts_with("tv_") && !word.ends_with('_'))
        .collect()
}

/// Concatenated `crates/*/src` source.
fn crate_sources() -> String {
    let root = workspace_root().join("crates");
    let mut pending: Vec<PathBuf> = fs::read_dir(&root)
        .unwrap_or_else(|e| panic!("guard corpus unreadable {root:?}: {e}"))
        .flatten()
        .map(|e| e.path().join("src"))
        .filter(|p| p.is_dir())
        .collect();
    let mut out = String::new();
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("guard corpus unreadable {dir:?}: {e}"))
            .flatten()
        {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
                out.push_str(&fs::read_to_string(&path).unwrap_or_default());
            }
        }
    }
    out
}

/// `auth.md` sent people to two counters and a web address that did not exist
/// (2026-12-24).
#[test]
fn test_regression_every_counter_named_in_a_runbook_exists_in_the_code() {
    let source = crate_sources();
    assert!(source.len() > 1_000_000, "only {} bytes read", source.len());
    for name in COUNTER_CHECKED_RUNBOOKS {
        let path = workspace_root().join(RUNBOOK_DIR).join(name);
        let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        let names = metric_names(&text);
        assert!(names.len() >= 4, "{name}: only {names:?} found");
        let missing: Vec<&str> = names
            .into_iter()
            .filter(|metric| !source.contains(&format!("\"{metric}\"")))
            .collect();
        assert!(
            missing.is_empty(),
            "{name} names numbers the code never publishes: {missing:?}"
        );
        assert!(
            !text.contains("/api/auth/"),
            "{name} names a web address that does not exist"
        );
    }
}

#[test]
fn metric_names_reads_labels_and_patterns() {
    let names =
        metric_names("`tv_token_valid`, tv_a_b_total{result=\"x\"}; grep \"tv_token_\" tvx_no");
    assert_eq!(names, HashSet::from(["tv_token_valid", "tv_a_b_total"]));
}
