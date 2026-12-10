//! Guard ensuring `deploy/grafana-cloud/tickvault-operator-dashboard.json`
//! stays valid JSON, never references a retired or unshipped CloudWatch
//! metric (every `metricName` must appear in `deploy/aws/cloudwatch-agent.json`,
//! which `emf_selector_producer_guard.rs` verifies against Rust emit sites),
//! and keeps every QuestDB SQL target strictly read-only (`SELECT`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(PathBuf::from)
        .expect("workspace root must exist above crates/common") // APPROVED: test
}

fn shipped_cw_metrics(root: &Path) -> HashSet<String> {
    let raw = std::fs::read_to_string(root.join("deploy/aws/cloudwatch-agent.json"))
        .expect("deploy/aws/cloudwatch-agent.json must exist"); // APPROVED: test
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).expect("cloudwatch-agent.json must parse"); // APPROVED: test
    let mut metrics = HashSet::new();
    let decls =
        parsed["logs"]["metrics_collected"]["prometheus"]["emf_processor"]["metric_declaration"]
            .as_array()
            .expect("metric_declaration array"); // APPROVED: test
    for decl in decls {
        for sel in decl["metric_selectors"]
            .as_array()
            .expect("metric_selectors array")
        {
            let pattern = sel.as_str().expect("selector string");
            let inner = pattern
                .strip_prefix("^(")
                .and_then(|s| s.strip_suffix(")$"))
                .unwrap_or(pattern);
            for name in inner.split('|') {
                if !name.is_empty() {
                    metrics.insert(name.to_owned());
                }
            }
        }
    }
    assert!(
        !metrics.is_empty(),
        "cloudwatch-agent.json must declare shipped metrics"
    );
    metrics
}

#[test]
fn grafana_operator_dashboard_json_is_valid_and_uses_only_shipped_metrics() {
    let root = workspace_root();
    let dash_path = root.join("deploy/grafana-cloud/tickvault-operator-dashboard.json");
    let raw = std::fs::read_to_string(&dash_path)
        .unwrap_or_else(|e| panic!("missing {}: {e}", dash_path.display()));
    let dash: serde_json::Value =
        serde_json::from_str(&raw).expect("tickvault-operator-dashboard.json must be valid JSON");

    let shipped = shipped_cw_metrics(&root);
    let panels = dash["panels"]
        .as_array()
        .expect("dashboard must contain panels array");
    assert!(
        !panels.is_empty(),
        "dashboard must contain at least one panel"
    );

    let mut cw_metrics_checked = 0usize;
    let mut sql_panels_checked = 0usize;

    for panel in panels {
        let Some(targets) = panel.get("targets").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for target in targets {
            if let Some(metric) = target.get("metricName").and_then(serde_json::Value::as_str) {
                assert!(
                    shipped.contains(metric),
                    "Grafana dashboard references CloudWatch metric `{metric}` which is NOT \
                     shipped by deploy/aws/cloudwatch-agent.json"
                );
                cw_metrics_checked += 1;
            }
            if let Some(sql) = target.get("rawSql").and_then(serde_json::Value::as_str) {
                let upper = sql.trim_start().to_ascii_uppercase();
                assert!(
                    upper.starts_with("SELECT "),
                    "Grafana QuestDB SQL target must be strictly read-only SELECT, got: {sql}"
                );
                assert!(
                    !sql.to_ascii_lowercase().contains("exchange_timestamp"),
                    "Grafana QuestDB SQL target references removed column `exchange_timestamp` \
                     (use real designated timestamp column `ts` from ticks_create_ddl): {sql}"
                );
                if sql.to_ascii_lowercase().contains("from ticks") {
                    assert!(
                        sql.contains(" ts ") || sql.contains(" ts,"),
                        "Grafana ticks query must reference real designated timestamp `ts`: {sql}"
                    );
                }
                if sql.to_ascii_lowercase().contains("from cas_snapshots") {
                    assert!(
                        sql.contains(" ts ") || sql.contains(" ts)") || sql.contains(" ts,"),
                        "Grafana cas_snapshots query must reference real designated timestamp `ts`: {sql}"
                    );
                }
                sql_panels_checked += 1;
            }
        }
    }

    assert!(
        cw_metrics_checked >= 10,
        "expected >= 10 verified CloudWatch metric targets, got {cw_metrics_checked}"
    );
    assert!(
        sql_panels_checked >= 3,
        "expected >= 3 read-only QuestDB SQL targets (ticks + cas_snapshots), got {sql_panels_checked}"
    );
}
