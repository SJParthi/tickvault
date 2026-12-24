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
        metrics.len() >= 9,
        "cloudwatch-agent.json must declare >= 9 shipped EMF gauges, found {}",
        metrics.len()
    );

    // Quote 66 (2026-12-14): event counters moved from EMF onto sparse `> 0`
    // `/tickvault/<env>/metrics` log metric filters. Collect every concrete
    // `metric_transformation { name = "tv_..." }` output metric published into
    // `Tickvault/Prod` (expanding `${each.value.<key>}` from comment-stripped HCL).
    let tf_dir = root.join("deploy/aws/terraform");
    for entry in std::fs::read_dir(&tf_dir)
        .expect("deploy/aws/terraform must exist") // APPROVED: test
        .flatten()
    {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("tf") {
            continue;
        }
        let body = std::fs::read_to_string(&path).expect("read .tf"); // APPROVED: test
        let stripped: String = body
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        for (at, _) in stripped.match_indices("metric_transformation") {
            let end = (at + 400).min(stripped.len());
            for line in stripped[at..end].lines() {
                let trimmed = line.trim();
                let Some(rest) = trimmed.strip_prefix("name") else {
                    continue;
                };
                let rest = rest.trim_start();
                let Some(after_eq) = rest.strip_prefix('=') else {
                    continue;
                };
                let Some(quoted) = after_eq.trim_start().strip_prefix('"') else {
                    continue;
                };
                let Some(name) = quoted.split('"').next() else {
                    continue;
                };
                if !name.starts_with("tv_") {
                    continue;
                }
                if let Some(open) = name.find("${each.value.")
                    && let Some(close) = name[open + "${each.value.".len()..].find('}')
                {
                    let key =
                        &name[open + "${each.value.".len()..open + "${each.value.".len() + close];
                    let head = &name[..open];
                    let tail = &name[open + "${each.value.".len() + close + 1..];
                    for fline in stripped.lines() {
                        for (idx, _) in fline.match_indices(key) {
                            let before_ok = idx == 0
                                || !fline[..idx]
                                    .chars()
                                    .next_back()
                                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
                            if !before_ok {
                                continue;
                            }
                            let rhs = fline[idx + key.len()..].trim_start();
                            if let Some(aeq) = rhs.strip_prefix('=')
                                && let Some(q) = aeq.trim_start().strip_prefix('"')
                                && let Some(val) = q.split('"').next()
                                && !val.is_empty()
                            {
                                let expanded = format!("{head}{val}{tail}");
                                if !expanded.contains("${") {
                                    metrics.insert(expanded);
                                }
                            }
                        }
                    }
                } else if !name.contains("${") {
                    metrics.insert(name.to_owned());
                }
            }
        }
    }

    assert!(
        metrics.contains("tv_market_data_persistence_loss_total")
            && metrics.contains("tv_ticks_dropped_total"),
        "shipped_cw_metrics() must include concrete sparse log-filter output metrics"
    );
    metrics
}

fn parse_schema_columns(
    root: &Path,
    rel_path: &str,
    const_name: &str,
    min_cols: usize,
) -> HashSet<String> {
    let src = std::fs::read_to_string(root.join(rel_path))
        .unwrap_or_else(|e| panic!("{rel_path} must exist: {e}")); // APPROVED: test
    let start = src
        .find(const_name)
        .unwrap_or_else(|| panic!("{const_name} must exist in {rel_path}"));
    let slice = &src[start..];
    let end = slice
        .find("];")
        .unwrap_or_else(|| panic!("{const_name} closing ]; in {rel_path}"));
    let body = &slice[..end];
    let mut cols = HashSet::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("(\"")
            && let Some((name, _)) = rest.split_once('"')
        {
            cols.insert(name.to_owned());
        }
    }
    assert!(
        cols.len() >= min_cols,
        "expected >= {min_cols} columns in {const_name}, parsed {}",
        cols.len()
    );
    cols
}

fn verify_table_sql_columns(
    sql: &str,
    table_name: &str,
    const_name: &str,
    schema_cols: &HashSet<String>,
) {
    let lower = sql.to_ascii_lowercase();
    let Some(sel_pos) = lower.find("select ") else {
        return;
    };
    let needle = format!(" from {table_name}");
    let Some(from_pos) = lower.find(&needle) else {
        return;
    };
    let projection = &sql[sel_pos + 7..from_pos];
    let mut items = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in projection.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                items.push(&projection[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    items.push(&projection[start..]);

    let mut verified_cols = 0usize;
    for item in items {
        // Strip optional `AS alias` suffix, then skip function invocations like `count()` or `dateadd(...)`.
        let expr = item
            .split_once(" AS ")
            .or_else(|| item.split_once(" as "))
            .map_or(item, |(lhs, _)| lhs)
            .trim();
        if expr.contains('(') || expr.contains(')') || expr.contains('\'') || expr == "*" {
            continue;
        }
        assert!(
            schema_cols.contains(expr),
            "Grafana {table_name} panel selects unknown column `{expr}` (not in {const_name}): {sql}"
        );
        verified_cols += 1;
    }
    assert!(
        verified_cols >= 1,
        "Grafana {table_name} projection should validate at least one bare column: {sql}"
    );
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
    let cas_cols = parse_schema_columns(
        &root,
        "crates/storage/src/cas_persistence.rs",
        "const CAS_SNAPSHOTS_COLUMNS",
        40,
    );
    let cas_audit_cols = parse_schema_columns(
        &root,
        "crates/storage/src/cas_session_audit_persistence.rs",
        "const CAS_SESSION_AUDIT_COLUMNS",
        20,
    );
    // (table, its column list, the parsed columns) for the practice-trades row.
    let practice_tables = [
        (
            "live_order_events",
            "crates/storage/src/live_order_events_persistence.rs",
            "LIVE_ORDER_EVENTS_COLUMNS",
            40,
        ),
        (
            "live_fill_report_daily",
            "crates/storage/src/live_fill_report_persistence.rs",
            "LIVE_FILL_REPORT_DAILY_COLUMNS",
            15,
        ),
    ]
    .map(|(table, path, name, min)| {
        let cols = parse_schema_columns(&root, path, &format!("const {name}"), min);
        (table, name, cols)
    });
    let panels = dash["panels"]
        .as_array()
        .expect("dashboard must contain panels array");
    assert!(
        !panels.is_empty(),
        "dashboard must contain at least one panel"
    );

    let mut cw_metrics_checked = 0usize;
    let mut sql_panels_checked = 0usize;
    let mut cas_audit_panels_checked = 0usize;
    let mut practice_panels_checked = 0usize;
    let mut price_row_tables = HashSet::new();
    let mut wal_panel_checked = false;
    let mut drop_stat_panel_checked = false;

    for panel in panels {
        if panel.get("id").and_then(serde_json::Value::as_i64) == Some(6) {
            let steps = panel
                .pointer("/fieldConfig/defaults/thresholds/steps")
                .and_then(serde_json::Value::as_array)
                .expect("Panel 6 must declare threshold steps");
            assert!(
                steps.len() >= 3
                    && steps[0].get("color").and_then(serde_json::Value::as_str) != Some("green")
                    && steps[1].get("value").and_then(serde_json::Value::as_i64) == Some(0)
                    && steps[1].get("color").and_then(serde_json::Value::as_str) == Some("green"),
                "Panel 6 must NOT render -1 (blind WAL probe) as green: {steps:?}"
            );
            assert_eq!(
                panel
                    .pointer("/targets/0/statistic")
                    .and_then(serde_json::Value::as_str),
                Some("Minimum"),
                "Panel 6 target 0 must query Minimum so -1 blind probes are never masked by 0"
            );
            assert_eq!(
                panel
                    .pointer("/targets/1/statistic")
                    .and_then(serde_json::Value::as_str),
                Some("Maximum"),
                "Panel 6 target 1 must query Maximum so >=1 suspended tables are never masked by 0"
            );
            assert_eq!(
                panel
                    .pointer("/targets/2/expression")
                    .and_then(serde_json::Value::as_str),
                Some("IF(m_min < 0, -1, m_max)"),
                "Panel 6 must combine m_min and m_max via IF(m_min < 0, -1, m_max)"
            );
            assert!(
                panel
                    .pointer("/options/reduceOptions/calcs")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|c| c.iter().any(|v| v.as_str() == Some("lastNotNull"))),
                "Panel 6 must reduce with lastNotNull"
            );
            wal_panel_checked = true;
        }
        if panel.get("id").and_then(serde_json::Value::as_i64) == Some(11) {
            let calcs = panel
                .pointer("/options/reduceOptions/calcs")
                .and_then(serde_json::Value::as_array)
                .expect("Panel 11 must explicitly configure options.reduceOptions.calcs");
            assert!(
                calcs.iter().any(|c| c.as_str() == Some("sum")),
                "Panel 11 (Critical Drops) must reduce with `sum` so permanent loss stays RED across the full dashboard window instead of resetting to 0/green 60s later: {calcs:?}"
            );
            drop_stat_panel_checked = true;
        }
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
                assert_eq!(
                    target.get("namespace").and_then(serde_json::Value::as_str),
                    Some("Tickvault/Prod"),
                    "CloudWatch target `{metric}` must query namespace Tickvault/Prod"
                );
                assert_eq!(
                    target.get("region").and_then(serde_json::Value::as_str),
                    Some("ap-south-1"),
                    "CloudWatch target `{metric}` must query region ap-south-1"
                );
                assert_eq!(
                    target
                        .pointer("/dimensions/host")
                        .and_then(serde_json::Value::as_str),
                    Some("tickvault-prod"),
                    "CloudWatch target `{metric}` must pin dimension host=tickvault-prod"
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
                    verify_table_sql_columns(
                        sql,
                        "cas_snapshots",
                        "CAS_SNAPSHOTS_COLUMNS",
                        &cas_cols,
                    );
                }
                if sql.to_ascii_lowercase().contains("from cas_session_audit") {
                    assert!(
                        sql.contains(" ts ") || sql.contains(" ts)") || sql.contains(" ts,"),
                        "Grafana cas_session_audit query must reference real designated timestamp `ts`: {sql}"
                    );
                    assert!(
                        sql.contains("to_str(trading_date_ist, 'yyyy-MM-dd')"),
                        "Grafana cas_session_audit Panel 21 must format IST-epoch `trading_date_ist` \
                         via to_str(..., 'yyyy-MM-dd') so dashboard IST timezone never adds +05:30: {sql}"
                    );
                    verify_table_sql_columns(
                        sql,
                        "cas_session_audit",
                        "CAS_SESSION_AUDIT_COLUMNS",
                        &cas_audit_cols,
                    );
                    cas_audit_panels_checked += 1;
                }
                for (table, name, cols) in &practice_tables {
                    if sql.contains(&format!(" FROM {table} ")) {
                        verify_table_sql_columns(sql, table, name, cols);
                        practice_panels_checked += 1;
                    }
                }
                // Every price row is in one of two tables, so a tile that
                // counts one of them reads like lost prices (2026-12-24).
                for table in ["ticks", "tick_quotes"] {
                    if sql.starts_with("SELECT count()") && sql.contains(&format!(" FROM {table} "))
                    {
                        price_row_tables.insert((panel["id"].as_i64(), table));
                    }
                }
                sql_panels_checked += 1;
            }
        }
    }

    assert!(
        wal_panel_checked,
        "Panel 6 WAL suspension check did not run"
    );
    assert!(
        drop_stat_panel_checked,
        "Panel 11 permanent-loss sum-reduction check did not run"
    );
    assert!(
        cw_metrics_checked >= 10,
        "expected >= 10 verified CloudWatch metric targets, got {cw_metrics_checked}"
    );
    assert!(
        sql_panels_checked >= 4,
        "expected >= 4 read-only QuestDB SQL targets (ticks + cas_snapshots + cas_session_audit), got {sql_panels_checked}"
    );
    assert!(
        cas_audit_panels_checked >= 1,
        "expected >= 1 Grafana panel querying cas_session_audit"
    );
    assert_eq!(
        practice_panels_checked, 4,
        "the practice-trades row shows orders, fills, refusals and the daily report"
    );
    // Grafana drops one of two panels with the same id, and draws two panels
    // on the same squares over each other.
    let mut ids = HashSet::new();
    let mut boxes: Vec<(i64, [i64; 4])> = Vec::new();
    for panel in panels {
        let id = panel["id"].as_i64().expect("panel id");
        assert!(ids.insert(id), "two panels share id {id}");
        let [x, y, w, h] =
            ["x", "y", "w", "h"].map(|k| panel["gridPos"][k].as_i64().expect("panel position"));
        for (other, [ox, oy, ow, oh]) in &boxes {
            assert!(
                x >= ox + ow || *ox >= x + w || y >= oy + oh || *oy >= y + h,
                "panel {id} covers panel {other}"
            );
        }
        boxes.push((id, [x, y, w, h]));
    }
    assert_eq!(
        price_row_tables,
        HashSet::from([(Some(16), "ticks"), (Some(16), "tick_quotes")]),
        "the stored-today tile must count both price tables"
    );
}
