//! Guard ensuring `deploy/grafana-cloud/tickvault-operator-dashboard.json`
//! stays valid JSON, never references a retired or unshipped CloudWatch
//! metric (every `metricName` must appear in `deploy/aws/cloudwatch-agent.json`,
//! which `emf_selector_producer_guard.rs` verifies against Rust emit sites),
//! and keeps every QuestDB SQL target strictly read-only (`SELECT`).

use std::collections::{HashMap, HashSet};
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
    assert_eq!(
        metrics.len(),
        3,
        "Quote 73 PR 2: cloudwatch-agent.json must declare exact 3 shipped EMF gauges, found {}",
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
    if let Err(msg) = check_full_table_sql_columns(sql, table_name, const_name, schema_cols) {
        panic!("{msg}");
    }
}

fn collect_all_panels(panels: &[serde_json::Value]) -> Vec<&serde_json::Value> {
    let mut out = Vec::new();
    for panel in panels {
        out.push(panel);
        if let Some(children) = panel.get("panels").and_then(serde_json::Value::as_array) {
            out.extend(collect_all_panels(children));
        }
    }
    out
}

fn assert_unique_ids_and_non_overlapping_containers(
    panels: &[serde_json::Value],
    seen_ids: &mut HashSet<i64>,
    container: &str,
) {
    let mut boxes: Vec<(i64, [i64; 4])> = Vec::new();
    for panel in panels {
        let id = panel["id"].as_i64().expect("panel id");
        assert!(seen_ids.insert(id), "two panels share id {id}");
        let [x, y, w, h] =
            ["x", "y", "w", "h"].map(|k| panel["gridPos"][k].as_i64().expect("panel position"));
        for (other, [ox, oy, ow, oh]) in &boxes {
            assert!(
                x >= ox + ow || *ox >= x + w || y >= oy + oh || *oy >= y + h,
                "panel {id} covers panel {other} inside {container}"
            );
        }
        boxes.push((id, [x, y, w, h]));
        if let Some(children) = panel.get("panels").and_then(serde_json::Value::as_array)
            && !children.is_empty()
        {
            assert_eq!(
                panel.get("collapsed").and_then(serde_json::Value::as_bool),
                Some(true),
                "row panel {id} with nested child panels must have collapsed=true"
            );
            assert_unique_ids_and_non_overlapping_containers(
                children,
                seen_ids,
                &format!("row {id}"),
            );
        }
    }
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
    let mut cas_cols = parse_schema_columns(
        &root,
        "crates/storage/src/cas_persistence.rs",
        "const CAS_SNAPSHOTS_COLUMNS",
        40,
    );
    cas_cols.insert("ts".to_owned());
    let mut cas_audit_cols = parse_schema_columns(
        &root,
        "crates/storage/src/cas_session_audit_persistence.rs",
        "const CAS_SESSION_AUDIT_COLUMNS",
        20,
    );
    cas_audit_cols.insert("ts".to_owned());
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
        let mut cols = parse_schema_columns(&root, path, &format!("const {name}"), min);
        cols.insert("ts".to_owned());
        (table, name, cols)
    });
    let panels = dash["panels"]
        .as_array()
        .expect("dashboard must contain panels array");
    assert!(
        !panels.is_empty(),
        "dashboard must contain at least one panel"
    );
    let all_panels = collect_all_panels(panels);

    let mut cw_metrics_checked = 0usize;
    let mut sql_panels_checked = 0usize;
    let mut cas_audit_panels_checked = 0usize;
    let mut practice_panels_checked = 0usize;
    let mut price_row_tables = HashSet::new();
    let mut wal_panel_checked = false;
    let mut drop_stat_panel_checked = false;

    for panel in &all_panels {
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
                assert_strictly_read_only_sql(sql);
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
    // on the same squares over each other. Check uniqueness globally across
    // top-level AND nested collapsed rows, and non-overlap within each container.
    let mut ids = HashSet::new();
    assert_unique_ids_and_non_overlapping_containers(panels, &mut ids, "root");
    assert_eq!(
        price_row_tables,
        HashSet::from([(Some(16), "ticks"), (Some(16), "tick_quotes")]),
        "the stored-today tile must count both price tables"
    );
}

fn parse_str_slice_columns(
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
        if let Some(rest) = trimmed.strip_prefix('"')
            && let Some((name, _)) = rest.split_once('"')
            && !name.is_empty()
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

fn parse_create_ddl_columns(
    root: &Path,
    rel_path: &str,
    fn_marker: &str,
    min_cols: usize,
) -> HashSet<String> {
    let src = std::fs::read_to_string(root.join(rel_path))
        .unwrap_or_else(|e| panic!("{rel_path} must exist: {e}")); // APPROVED: test
    let start = src
        .find(fn_marker)
        .unwrap_or_else(|| panic!("{fn_marker} must exist in {rel_path}"));
    let slice = &src[start..];
    let create_at = slice
        .find("CREATE TABLE IF NOT EXISTS")
        .unwrap_or_else(|| panic!("CREATE TABLE not found inside {fn_marker} in {rel_path}"));
    let after_create = &slice[create_at..];
    let open = after_create
        .find('(')
        .unwrap_or_else(|| panic!("opening ( not found in {fn_marker} in {rel_path}"));
    let after_open = &after_create[open + 1..];
    let close = after_open
        .find(')')
        .unwrap_or_else(|| panic!("closing ) not found in {fn_marker} in {rel_path}"));
    let body = &after_open[..close];
    let mut cols = HashSet::new();
    for raw_entry in body.split(',') {
        let cleaned = raw_entry.replace('\\', " ");
        if let Some(name) = cleaned.split_whitespace().next()
            && !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            cols.insert(name.to_owned());
        }
    }
    assert!(
        cols.len() >= min_cols,
        "expected >= {min_cols} columns in {fn_marker}, parsed {} ({cols:?})",
        cols.len()
    );
    cols
}

fn extract_from_table_name(sql: &str) -> Option<&str> {
    let lower = sql.to_ascii_lowercase();
    let idx = lower.rfind(" from ")?;
    let rest = sql[idx + " from ".len()..].trim_start();
    let table = rest
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()?;
    (!table.is_empty()).then_some(table)
}

/// Mirror of `crates/tickvault-logs-mcp/src/sql_gate.rs::SQL_BANNED` (31
/// mutating/filesystem keywords), verified byte-for-byte by
/// `test_grafana_sql_guard_synced_with_sql_gate_and_rejects_banned_and_files`.
const SQL_BANNED: [&str; 31] = [
    "insert",
    "update",
    "delete",
    "drop",
    "alter",
    "truncate",
    "create",
    "copy",
    "rename",
    "reindex",
    "vacuum",
    "grant",
    "revoke",
    "backup",
    "checkpoint",
    "snapshot",
    "cancel",
    "cancel_query",
    "set",
    "refresh",
    "detach",
    "attach",
    "dedup",
    "squash",
    "resume",
    "suspend",
    "flush_query_cache",
    "touch",
    "long_sequence",
    "read_parquet",
    "parquet_metadata",
];

fn strip_single_quoted_literals(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                out.push(' ');
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    if inner == '\'' {
                        if matches!(chars.peek(), Some('\'')) {
                            chars.next();
                        } else {
                            closed = true;
                            break;
                        }
                    }
                }
                if !closed {
                    return None;
                }
                out.push(' ');
            }
            '"' => {
                out.push(' ');
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    if inner == '"' {
                        if matches!(chars.peek(), Some('"')) {
                            chars.next();
                            out.push(' ');
                        } else {
                            closed = true;
                            break;
                        }
                    } else {
                        out.push(inner);
                    }
                }
                if !closed {
                    return None;
                }
                out.push(' ');
            }
            '`' | '$' => return None,
            _ => out.push(ch),
        }
    }
    Some(out)
}

fn calls_files_table_fn(unquoted: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = unquoted[start..].find("files") {
        let at = start + rel;
        let end = at + "files".len();
        let before_ok = unquoted[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if before_ok
            && unquoted[end..]
                .chars()
                .find(|c| !(c.is_whitespace() || c.is_control()))
                .is_some_and(|c| c == '(')
        {
            return true;
        }
        start = end;
    }
    false
}

fn check_strictly_read_only_sql(sql: &str) -> Result<(), String> {
    if sql
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return Err(format!("Grafana QuestDB SQL contains control chars: {sql}"));
    }
    let trimmed = sql.trim();
    let lower = trimmed.to_lowercase();
    if !lower.starts_with("select ") {
        return Err(format!("Grafana QuestDB SQL must start with SELECT: {sql}"));
    }
    if lower.contains("--") || lower.contains("/*") {
        return Err(format!(
            "Grafana QuestDB SQL must not contain SQL comments: {sql}"
        ));
    }
    let without_trailing_semi = lower.strip_suffix(';').unwrap_or(&lower).trim_end();
    if without_trailing_semi.contains(';') {
        return Err(format!(
            "Grafana QuestDB SQL must be a single statement (no internal semicolons): {sql}"
        ));
    }
    let Some(unquoted) = strip_single_quoted_literals(without_trailing_semi) else {
        return Err(format!(
            "Grafana QuestDB SQL contains unterminated quotes, backticks, or dollar quotes: {sql}"
        ));
    };
    if calls_files_table_fn(&unquoted) {
        return Err(format!(
            "Grafana QuestDB SQL must not invoke QuestDB files(...) table function: {sql}"
        ));
    }
    // Core SQL DML/DDL mutators (`SQL_BANNED[..16]`) are fail-closed even inside
    // single-quoted literals; operational QuestDB keywords (`SQL_BANNED[16..]`)
    // are scanned outside single-quoted literals (exact parity with `sql_gate.rs`).
    for word in without_trailing_semi
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
    {
        if SQL_BANNED[..16].contains(&word) {
            return Err(format!(
                "Grafana QuestDB SQL contains forbidden core mutator keyword `{word}`: {sql}"
            ));
        }
    }
    for word in unquoted
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
    {
        if SQL_BANNED.contains(&word) {
            return Err(format!(
                "Grafana QuestDB SQL contains forbidden non-read-only keyword `{word}`: {sql}"
            ));
        }
    }
    Ok(())
}

fn assert_strictly_read_only_sql(sql: &str) {
    if let Err(msg) = check_strictly_read_only_sql(sql) {
        panic!("{msg}");
    }
}

#[test]
fn test_wave43_grafana_covers_all_52_active_live_questdb_tables_read_only() {
    let root = workspace_root();
    let dash_path = root.join("deploy/grafana-cloud/tickvault-operator-dashboard.json");
    let raw = std::fs::read_to_string(&dash_path)
        .unwrap_or_else(|e| panic!("missing {}: {e}", dash_path.display()));
    let dash: serde_json::Value =
        serde_json::from_str(&raw).expect("tickvault-operator-dashboard.json must be valid JSON");
    let panels = dash["panels"]
        .as_array()
        .expect("dashboard must contain panels array");

    // All 52 active LIVE QuestDB tables (15 pre-Wave-43 + 37 Wave-43 expansion).
    const ACTIVE_LIVE_TABLES_52: [&str; 52] = [
        // 15 previously monitored tables
        "ticks",
        "tick_quotes",
        "cas_snapshots",
        "cas_session_audit",
        "live_order_events",
        "live_fill_report_daily",
        "order_leg_pnl",
        "hot_path_latency_minute",
        "host_capacity_minute",
        "premarket_checks",
        "option_pcr_1m",
        "contract_quality_daily",
        "market_halt_events",
        "strategy_trades",
        "token_event_audit",
        // Group A (11)
        "market_depth_book",
        "option_greeks_1m",
        "feed_aux_packets",
        "candles_1s",
        "candles_1m",
        "candles_3m",
        "candles_5m",
        "candles_10m",
        "candles_15m",
        "candles_30m",
        "candles_60m",
        // Group B (7)
        "tick_conservation_audit",
        "dhan_live_crossverify_daily",
        "dhan_live_crossverify_cell_audit",
        "dhan_rest_1m_tape",
        "tf_consistency_audit",
        "expiry_scope_audit",
        "instrument_coverage_daily",
        // Group C (8)
        "feed_scoreboard_daily",
        "feed_coverage_daily",
        "feed_episode_audit",
        "ws_connection_daily",
        "ws_event_audit",
        "feed_gap_audit",
        "feed_unreadable_frames",
        "contract_holes",
        // Group D (5)
        "order_audit",
        "pnl_audit",
        "order_update_events",
        "position_update_events",
        "strategy_bar_values",
        // Group E (6)
        "capacity_verdict_daily",
        "network_rtt_session",
        "table_storage_daily",
        "partition_archive_audit",
        "index_constituency",
        "index_membership_changes",
    ];

    let unique_expected: HashSet<&str> = ACTIVE_LIVE_TABLES_52.iter().copied().collect();
    assert_eq!(
        unique_expected.len(),
        52,
        "ACTIVE_LIVE_TABLES_52 must list 52 distinct active live tables"
    );

    // Real storage schemas for all 37 newly added tables (parsed directly from crates/storage/src).
    let mut wave43_schemas: Vec<(&str, &str, HashSet<String>)> = Vec::new();
    for (table, path, const_name, min_cols) in [
        (
            "market_depth_book",
            "crates/storage/src/depth_persistence.rs",
            "const MARKET_DEPTH_BOOK_COLUMNS",
            10,
        ),
        (
            "option_greeks_1m",
            "crates/storage/src/option_greeks_persistence.rs",
            "const OPTION_GREEKS_COLUMNS",
            18,
        ),
        (
            "feed_aux_packets",
            "crates/storage/src/feed_aux_persistence.rs",
            "const FEED_AUX_COLUMNS",
            18,
        ),
        (
            "candles_1s",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_1m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_3m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_5m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_10m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_15m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_30m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_60m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "tick_conservation_audit",
            "crates/storage/src/tick_conservation_audit_persistence.rs",
            "const TICK_CONSERVATION_AUDIT_COLUMNS",
            18,
        ),
        (
            "dhan_live_crossverify_daily",
            "crates/storage/src/dhan_live_crossverify_persistence.rs",
            "const DAILY_COLUMNS",
            30,
        ),
        (
            "dhan_live_crossverify_cell_audit",
            "crates/storage/src/dhan_live_crossverify_persistence.rs",
            "const CELL_AUDIT_COLUMNS",
            12,
        ),
        (
            "dhan_rest_1m_tape",
            "crates/storage/src/dhan_live_crossverify_persistence.rs",
            "const REST_1M_TAPE_COLUMNS",
            11,
        ),
        (
            "expiry_scope_audit",
            "crates/storage/src/expiry_scope_audit_persistence.rs",
            "const EXPIRY_SCOPE_AUDIT_COLUMNS",
            15,
        ),
        (
            "instrument_coverage_daily",
            "crates/storage/src/instrument_coverage_persistence.rs",
            "const INSTRUMENT_COVERAGE_COLUMNS",
            16,
        ),
        (
            "ws_connection_daily",
            "crates/storage/src/ws_connection_daily_persistence.rs",
            "const WS_CONNECTION_DAILY_COLUMNS",
            20,
        ),
        (
            "feed_gap_audit",
            "crates/storage/src/feed_gap_audit_persistence.rs",
            "const FEED_GAP_AUDIT_COLUMNS",
            12,
        ),
        (
            "feed_unreadable_frames",
            "crates/storage/src/feed_unreadable_frames_persistence.rs",
            "const FEED_UNREADABLE_FRAMES_COLUMNS",
            9,
        ),
        (
            "contract_holes",
            "crates/storage/src/contract_quality_persistence.rs",
            "const CONTRACT_HOLES_COLUMNS",
            12,
        ),
        (
            "order_update_events",
            "crates/storage/src/order_update_events_persistence.rs",
            "const ORDER_UPDATE_EVENTS_COLUMNS",
            40,
        ),
        (
            "position_update_events",
            "crates/storage/src/position_update_events_persistence.rs",
            "const POSITION_UPDATE_EVENTS_COLUMNS",
            25,
        ),
        (
            "strategy_bar_values",
            "crates/storage/src/strategy_diary_persistence.rs",
            "const STRATEGY_BAR_VALUES_COLUMNS",
            10,
        ),
        (
            "capacity_verdict_daily",
            "crates/storage/src/host_capacity_minute.rs",
            "const CAPACITY_VERDICT_DAILY_COLUMNS",
            18,
        ),
        (
            "network_rtt_session",
            "crates/storage/src/network_rtt_session_persistence.rs",
            "const NETWORK_RTT_SESSION_COLUMNS",
            9,
        ),
        (
            "table_storage_daily",
            "crates/storage/src/table_storage_probe.rs",
            "const TABLE_STORAGE_DAILY_COLUMNS",
            6,
        ),
        (
            "index_membership_changes",
            "crates/storage/src/index_membership_changes_persistence.rs",
            "const INDEX_MEMBERSHIP_CHANGES_COLUMNS",
            12,
        ),
    ] {
        let mut cols = parse_schema_columns(&root, path, const_name, min_cols);
        cols.insert("ts".to_owned());
        wave43_schemas.push((table, const_name, cols));
    }

    wave43_schemas.push((
        "index_constituency",
        "INDEX_CONSTITUENCY_COLUMNS",
        parse_str_slice_columns(
            &root,
            "crates/storage/src/index_constituency_persistence.rs",
            "const INDEX_CONSTITUENCY_COLUMNS",
            12,
        ),
    ));

    for (table, path, fn_marker, min_cols) in [
        (
            "tf_consistency_audit",
            "crates/storage/src/tf_consistency_audit_persistence.rs",
            "fn tf_consistency_audit_create_ddl",
            16,
        ),
        (
            "feed_scoreboard_daily",
            "crates/storage/src/feed_scoreboard_persistence.rs",
            "fn feed_scoreboard_daily_create_ddl",
            25,
        ),
        (
            "feed_coverage_daily",
            "crates/storage/src/feed_scoreboard_persistence.rs",
            "fn feed_coverage_daily_create_ddl",
            12,
        ),
        (
            "feed_episode_audit",
            "crates/storage/src/feed_episode_audit_persistence.rs",
            "fn feed_episode_audit_create_ddl",
            14,
        ),
        (
            "ws_event_audit",
            "crates/storage/src/ws_event_audit_persistence.rs",
            "fn ws_event_audit_create_ddl",
            18,
        ),
        (
            "order_audit",
            "crates/storage/src/order_audit_persistence.rs",
            "fn order_audit_create_ddl",
            15,
        ),
        (
            "pnl_audit",
            "crates/storage/src/pnl_audit_persistence.rs",
            "fn pnl_audit_create_ddl",
            12,
        ),
        (
            "partition_archive_audit",
            "crates/storage/src/partition_archive.rs",
            "fn partition_archive_audit_create_ddl",
            10,
        ),
    ] {
        let cols = parse_create_ddl_columns(&root, path, fn_marker, min_cols);
        wave43_schemas.push((table, fn_marker, cols));
    }
    assert_eq!(
        wave43_schemas.len(),
        37,
        "must verify schemas for all 37 newly added tables"
    );

    // Wave-43 rows must stay collapsed with child panels nested inside `row.panels`
    // so Grafana defers executing all 37 Wave-43 queries until expanded (protecting
    // 2-vCPU QuestDB from 57 concurrent queries every 30s).
    let expected_collapsed_rows: HashSet<i64> = HashSet::from([40, 46, 54, 63, 69]);
    let mut observed_collapsed_rows: HashSet<i64> = HashSet::new();
    for top in panels {
        let id = top["id"].as_i64().expect("panel id");
        if id >= 40 {
            assert!(
                expected_collapsed_rows.contains(&id),
                "Wave-43 panel {id} must be nested inside a collapsed Wave-43 row, not top-level"
            );
            assert_eq!(
                top.get("type").and_then(serde_json::Value::as_str),
                Some("row"),
                "top-level Wave-43 panel {id} must be a row"
            );
            assert_eq!(
                top.get("collapsed").and_then(serde_json::Value::as_bool),
                Some(true),
                "Wave-43 row {id} must have collapsed=true"
            );
            let nested = top
                .get("panels")
                .and_then(serde_json::Value::as_array)
                .expect("collapsed Wave-43 row must contain nested panels array");
            assert!(
                !nested.is_empty(),
                "collapsed Wave-43 row {id} must nest its child panels inside `panels`"
            );
            observed_collapsed_rows.insert(id);
        }
    }
    assert_eq!(
        observed_collapsed_rows, expected_collapsed_rows,
        "all 5 Wave-43 rows (40, 46, 54, 63, 69) must exist at top level with collapsed=true"
    );

    let all_panels = collect_all_panels(panels);
    let hot_bounded_panels: HashSet<i64> = HashSet::from([41, 42, 43, 44, 45]);
    let sparse_30d_bounded_panels: HashSet<i64> = HashSet::from([
        26, 34, 36, 38, 39, 49, 50, 51, 52, 53, 55, 56, 57, 58, 59, 60, 61, 62, 64, 65, 66, 67, 68,
        71, 72, 73,
    ]);
    let sparse_90d_bounded_panels: HashSet<i64> = HashSet::from([21, 37, 47, 48, 70, 75]);
    let mut covered_tables: HashSet<String> = HashSet::new();
    let mut wave43_tables_verified: HashSet<String> = HashSet::new();
    let mut merge_candle_panels_checked: HashSet<i64> = HashSet::new();
    let mut panel16_checked = false;
    let mut panel29_checked = false;

    for panel in &all_panels {
        let id = panel["id"].as_i64().expect("panel id");
        let panel_type = panel["type"].as_str().unwrap_or("");
        if id == 16 {
            assert_eq!(
                panel
                    .pointer("/fieldConfig/defaults/noValue")
                    .and_then(serde_json::Value::as_str),
                Some("0"),
                "Panel 16 must set fieldConfig.defaults.noValue = \"0\""
            );
            assert_eq!(
                panel
                    .pointer("/options/reduceOptions/calcs")
                    .and_then(serde_json::Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(serde_json::Value::as_str)
                            .collect::<Vec<_>>()
                    }),
                Some(vec!["lastNotNull"]),
                "Panel 16 must set options.reduceOptions.calcs = [\"lastNotNull\"]"
            );
            assert_eq!(
                panel
                    .pointer("/options/reduceOptions/fields")
                    .and_then(serde_json::Value::as_str),
                Some(""),
                "Panel 16 must set options.reduceOptions.fields = \"\""
            );
            assert_eq!(
                panel
                    .pointer("/options/reduceOptions/values")
                    .and_then(serde_json::Value::as_bool),
                Some(false),
                "Panel 16 must set options.reduceOptions.values = false"
            );
            panel16_checked = true;
        }
        if id >= 40 && panel_type != "row" {
            assert_eq!(
                panel
                    .pointer("/datasource/type")
                    .and_then(serde_json::Value::as_str),
                Some("grafana-postgresql-datasource"),
                "Wave-43 panel {id} must use $0 QuestDB PDC datasource"
            );
            assert_eq!(
                panel
                    .pointer("/datasource/uid")
                    .and_then(serde_json::Value::as_str),
                Some("${DS_QUESTDB}"),
                "Wave-43 panel {id} must use ${{DS_QUESTDB}}"
            );
        }
        if matches!(id, 44 | 45) {
            let has_merge = panel
                .get("transformations")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|txs| {
                    txs.iter().any(|t| {
                        t.get("id").and_then(serde_json::Value::as_str) == Some("merge")
                            && t.get("options").is_some_and(serde_json::Value::is_object)
                    })
                });
            assert!(
                has_merge,
                "multi-target candle Table panel {id} must carry merge transformation so all 4 timeframes stack into one 14-column table"
            );
            merge_candle_panels_checked.insert(id);
        }
        let Some(targets) = panel.get("targets").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for target in targets {
            if id >= 40 {
                assert!(
                    target.get("metricName").is_none(),
                    "Wave-43 panel {id} must NOT add any CloudWatch metric target ($0 PDC only)"
                );
            }
            let Some(sql) = target.get("rawSql").and_then(serde_json::Value::as_str) else {
                continue;
            };
            assert_strictly_read_only_sql(sql);
            assert_eq!(
                panel
                    .pointer("/datasource/type")
                    .and_then(serde_json::Value::as_str),
                Some("grafana-postgresql-datasource"),
                "SQL panel {id} must use grafana-postgresql-datasource"
            );
            if id == 29 {
                assert!(
                    sql.starts_with("SELECT * FROM (SELECT ")
                        && sql.contains("LATEST ON ts PARTITION BY security_id, segment) ORDER BY net_pnl LIMIT 500"),
                    "Panel 29 must wrap LATEST ON in a subquery before ORDER BY net_pnl LIMIT 500: {sql}"
                );
                panel29_checked = true;
            }
            if id >= 40 {
                assert!(
                    sql.to_ascii_uppercase().contains(" LIMIT "),
                    "Wave-43 panel {id} SQL must carry an explicit LIMIT cap: {sql}"
                );
            }
            if hot_bounded_panels.contains(&id) {
                assert!(
                    sql.contains("WHERE ts >= date_trunc('day', dateadd('m', 330, now()))")
                        || sql.contains("WHERE ts >= date_trunc('day', dateadd('m', -120, now()))")
                        || sql.contains("WHERE ts >= dateadd('d', -2, dateadd('m', 330, now()))"),
                    "hot Wave-43 panel {id} must bound designated `ts` scan: {sql}"
                );
            }
            if sparse_30d_bounded_panels.contains(&id) {
                assert!(
                    sql.contains("WHERE ts >= dateadd('d', -30, dateadd('m', 330, now()))"),
                    "panel {id} must bound designated `ts` to 30 days to avoid full-table sort/scan: {sql}"
                );
            }
            if sparse_90d_bounded_panels.contains(&id) {
                assert!(
                    sql.contains("WHERE ts >= dateadd('d', -90, dateadd('m', 330, now()))"),
                    "sparse audit panel {id} must bound designated `ts` to 90 days to avoid full-table sort/scan: {sql}"
                );
            }
            let table = extract_from_table_name(sql).unwrap_or_else(|| {
                panic!("QuestDB SQL panel {id} must reference a table via FROM: {sql}")
            });
            covered_tables.insert(table.to_owned());
            if table == "index_constituency" {
                assert!(
                    !sql.to_ascii_lowercase().contains("where ts"),
                    "index_constituency has pinned epoch-0 ts and must NOT filter `WHERE ts`: {sql}"
                );
            } else {
                let has_ts_bound = sql
                    .contains("WHERE ts >= date_trunc('day', dateadd('m', 330, now()))")
                    || sql.contains("WHERE ts >= date_trunc('day', dateadd('m', -120, now()))")
                    || (sql.contains(" WHERE ")
                        && (sql
                            .contains(" AND ts >= date_trunc('day', dateadd('m', 330, now()))")
                            || sql.contains(
                                " AND ts >= date_trunc('day', dateadd('m', -120, now()))",
                            )))
                    || sql.contains("WHERE ts >= dateadd('d', -2, dateadd('m', 330, now()))")
                    || sql.contains("WHERE ts >= dateadd('d', -30, dateadd('m', 330, now()))")
                    || sql.contains("WHERE ts >= dateadd('d', -90, dateadd('m', 330, now()))");
                assert!(
                    has_ts_bound,
                    "QuestDB panel {id} (`{table}`) must carry a `WHERE ts >=` partition bound to prevent full-table scans: {sql}"
                );
            }
            if let Some((_, schema_name, schema_cols)) =
                wave43_schemas.iter().find(|(t, _, _)| *t == table)
            {
                verify_table_sql_columns(sql, table, schema_name, schema_cols);
                wave43_tables_verified.insert(table.to_owned());
            }
        }
    }

    assert!(panel16_checked, "Panel 16 stat polish check must run");
    assert!(
        panel29_checked,
        "Panel 29 LATEST ON subquery check must run"
    );
    assert_eq!(
        merge_candle_panels_checked,
        HashSet::from([44, 45]),
        "both multi-target candle panels (44 and 45) must be verified for merge transformation"
    );

    let missing: Vec<&str> = ACTIVE_LIVE_TABLES_52
        .iter()
        .copied()
        .filter(|t| !covered_tables.contains(*t))
        .collect();
    assert!(
        missing.is_empty(),
        "Grafana operator dashboard is missing active LIVE QuestDB tables ({}/52 covered): {missing:?}",
        52 - missing.len()
    );
    assert_eq!(
        wave43_tables_verified.len(),
        37,
        "all 37 newly added Wave-43 tables must pass storage-schema column verification (verified {})",
        wave43_tables_verified.len()
    );
}

#[test]
fn test_grafana_sql_guard_synced_with_sql_gate_and_rejects_banned_and_files() {
    let root = workspace_root();
    let gate_banned = parse_str_slice_columns(
        &root,
        "crates/tickvault-logs-mcp/src/sql_gate.rs",
        "pub const SQL_BANNED",
        31,
    );
    let local_banned: HashSet<String> = SQL_BANNED.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(
        local_banned, gate_banned,
        "grafana_dashboard_wiring::SQL_BANNED drifted from crates/tickvault-logs-mcp/src/sql_gate.rs::SQL_BANNED"
    );

    for kw in SQL_BANNED {
        let probe = format!("SELECT {kw} FROM ticks LIMIT 1;");
        assert!(
            check_strictly_read_only_sql(&probe).is_err(),
            "check_strictly_read_only_sql must reject SQL_BANNED keyword `{kw}`"
        );
    }
    for files_probe in [
        "SELECT * FROM files('/') LIMIT 1;",
        "SELECT * FROM FILES ('/etc') LIMIT 1;",
        "SELECT * FROM \"files\"('/') LIMIT 1;",
        "SELECT 1; DROP TABLE ticks;",
        "SELECT 1 -- comment",
        "SELECT 1 /* comment */",
        "SELECT 1 FROM ticks WHERE x = `y`",
        "SELECT $$drop$$ FROM ticks",
        "SHOW TABLES",
    ] {
        assert!(
            check_strictly_read_only_sql(files_probe).is_err(),
            "check_strictly_read_only_sql must reject `{files_probe}`"
        );
    }
    assert!(
        check_strictly_read_only_sql(
            "SELECT ts, state FROM market_halt_events WHERE state = 'resume' LIMIT 10;"
        )
        .is_ok(),
        "valid read-only SELECT with quoted operational literal must be accepted"
    );
}

fn is_sql_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_sql_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_sql_expr_keyword(lower: &str) -> bool {
    matches!(
        lower,
        "select"
            | "from"
            | "where"
            | "and"
            | "or"
            | "not"
            | "in"
            | "is"
            | "null"
            | "true"
            | "false"
            | "as"
            | "by"
            | "group"
            | "order"
            | "asc"
            | "desc"
            | "limit"
            | "offset"
            | "latest"
            | "on"
            | "partition"
            | "case"
            | "when"
            | "then"
            | "else"
            | "end"
            | "distinct"
            | "between"
            | "like"
            | "ilike"
            | "having"
            | "cast"
            | "sample"
            | "fill"
            | "align"
            | "to"
            | "calendar"
            | "over"
            | "all"
    )
}

fn extract_ident_tokens(fragment: &str) -> Vec<(&str, bool)> {
    let b = fragment.as_bytes();
    let n = b.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < n {
        if is_sql_ident_start(b[i]) && (i == 0 || !is_sql_ident_cont(b[i - 1])) {
            let start = i;
            i += 1;
            while i < n && is_sql_ident_cont(b[i]) {
                i += 1;
            }
            let word = &fragment[start..i];
            let mut j = i;
            while j < n && b[j].is_ascii_whitespace() {
                j += 1;
            }
            let is_fn_call = b.get(j) == Some(&b'(');
            out.push((word, is_fn_call));
        } else {
            i += 1;
        }
    }
    out
}

fn find_top_level_keyword(sql: &str, keyword_lower: &str) -> Option<usize> {
    let b = sql.as_bytes();
    let kw = keyword_lower.as_bytes();
    let n = b.len();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < n {
        match b[i] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && i + kw.len() <= n => {
                let before_ok = i == 0 || !is_sql_ident_cont(b[i - 1]);
                let after_ok = i + kw.len() == n || !is_sql_ident_cont(b[i + kw.len()]);
                if before_ok && after_ok && b[i..i + kw.len()].eq_ignore_ascii_case(kw) {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn split_top_level_as(item: &str) -> (&str, Option<&str>) {
    if let Some(at) = find_top_level_keyword(item, "as") {
        let lhs = item[..at].trim();
        let rhs = item[at + 2..].trim();
        if !rhs.is_empty() {
            return (lhs, Some(rhs));
        }
    }
    (item.trim(), None)
}

fn find_matching_close_paren(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn validate_query_recursive(
    unquoted: &str,
    expected_table: &str,
    schema_name: &str,
    base_cols: &HashSet<String>,
    full_sql: &str,
) -> Result<(HashSet<String>, usize), String> {
    let trimmed = unquoted.trim();
    let trimmed = trimmed.strip_suffix(';').unwrap_or(trimmed).trim();
    let sel_pos = find_top_level_keyword(trimmed, "select")
        .ok_or_else(|| format!("Grafana {expected_table} SQL missing SELECT: {full_sql}"))?;
    let from_pos = find_top_level_keyword(&trimmed[sel_pos + 6..], "from")
        .map(|rel| sel_pos + 6 + rel)
        .ok_or_else(|| format!("Grafana {expected_table} SQL missing FROM: {full_sql}"))?;
    let select_part = trimmed[sel_pos + 6..from_pos].trim();
    let after_from = trimmed[from_pos + 4..].trim_start();

    let (allowed_cols, tail, mut verified_refs) = if after_from.starts_with('(') {
        let close = find_matching_close_paren(after_from).ok_or_else(|| {
            format!("Grafana {expected_table} SQL has unclosed subquery `(`: {full_sql}")
        })?;
        let inner = &after_from[1..close];
        let (inner_out_cols, inner_verified) =
            validate_query_recursive(inner, expected_table, schema_name, base_cols, full_sql)?;
        (
            inner_out_cols,
            after_from[close + 1..].trim(),
            inner_verified,
        )
    } else {
        let parsed_table = after_from
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next()
            .unwrap_or("");
        if !parsed_table.eq_ignore_ascii_case(expected_table) {
            return Err(format!(
                "Grafana {expected_table} SQL FROM table `{parsed_table}` does not match expected `{expected_table}`: {full_sql}"
            ));
        }
        (
            base_cols.clone(),
            after_from[parsed_table.len()..].trim(),
            0usize,
        )
    };

    let mut output_cols = HashSet::new();
    let mut select_aliases = HashSet::new();

    for item in split_top_level_commas(select_part) {
        let (expr, alias) = split_top_level_as(item);
        if let Some(a) = alias {
            output_cols.insert(a.to_owned());
            select_aliases.insert(a.to_owned());
        } else if expr == "*" {
            output_cols.extend(allowed_cols.iter().cloned());
        } else if !expr.is_empty() && expr.bytes().all(is_sql_ident_cont) {
            output_cols.insert(expr.to_owned());
        }

        if expr == "*" {
            continue;
        }
        for (word, is_fn_call) in extract_ident_tokens(expr) {
            if is_fn_call {
                continue;
            }
            let lower = word.to_ascii_lowercase();
            if is_sql_expr_keyword(&lower) {
                continue;
            }
            if !allowed_cols.contains(word) {
                return Err(format!(
                    "Grafana {expected_table} SELECT/function references unknown column `{word}` (not in {schema_name}): {full_sql}"
                ));
            }
            verified_refs += 1;
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Clause {
        None,
        Where,
        GroupBy,
        OrderBy,
        LatestOn,
        PartitionBy,
        Having,
        Limit,
    }

    let mut clause = Clause::None;
    for (word, is_fn_call) in extract_ident_tokens(tail) {
        if is_fn_call {
            continue;
        }
        let lower = word.to_ascii_lowercase();
        match lower.as_str() {
            "where" => {
                clause = Clause::Where;
                continue;
            }
            "group" => {
                clause = Clause::GroupBy;
                continue;
            }
            "order" => {
                clause = Clause::OrderBy;
                continue;
            }
            "latest" => {
                clause = Clause::LatestOn;
                continue;
            }
            "partition" => {
                clause = Clause::PartitionBy;
                continue;
            }
            "having" => {
                clause = Clause::Having;
                continue;
            }
            "limit" | "offset" => {
                clause = Clause::Limit;
                continue;
            }
            _ => {}
        }
        if is_sql_expr_keyword(&lower) {
            continue;
        }

        let valid = match clause {
            Clause::OrderBy => allowed_cols.contains(word) || select_aliases.contains(word),
            Clause::Where
            | Clause::GroupBy
            | Clause::LatestOn
            | Clause::PartitionBy
            | Clause::Having
            | Clause::None
            | Clause::Limit => allowed_cols.contains(word),
        };
        if !valid {
            let clause_label = match clause {
                Clause::Where => "WHERE",
                Clause::GroupBy => "GROUP BY",
                Clause::OrderBy => "ORDER BY",
                Clause::LatestOn => "LATEST ON",
                Clause::PartitionBy => "PARTITION BY",
                Clause::Having => "HAVING",
                Clause::Limit => "LIMIT",
                Clause::None => "clause",
            };
            return Err(format!(
                "Grafana {expected_table} {clause_label} references unknown column `{word}` (not in {schema_name}): {full_sql}"
            ));
        }
        verified_refs += 1;
    }

    Ok((output_cols, verified_refs))
}

fn check_full_table_sql_columns(
    sql: &str,
    table_name: &str,
    schema_name: &str,
    schema_cols: &HashSet<String>,
) -> Result<usize, String> {
    let unquoted = strip_single_quoted_literals(sql)
        .ok_or_else(|| format!("Grafana {table_name} SQL has malformed quotes: {sql}"))?;
    let (_, verified_refs) =
        validate_query_recursive(&unquoted, table_name, schema_name, schema_cols, sql)?;
    if verified_refs == 0 {
        return Err(format!(
            "Grafana {table_name} SQL validated zero column references: {sql}"
        ));
    }
    Ok(verified_refs)
}

fn load_all_52_table_schemas(
    root: &Path,
) -> HashMap<&'static str, (&'static str, HashSet<String>)> {
    let mut schemas: HashMap<&'static str, (&'static str, HashSet<String>)> = HashMap::new();
    for (table, path, const_name, min_cols) in [
        // 14 pre-Wave-43 tuple-const tables (`tick_quotes` is parsed from its CREATE DDL below).
        (
            "ticks",
            "crates/storage/src/tick_persistence.rs",
            "const TICKS_COLUMNS",
            18,
        ),
        (
            "cas_snapshots",
            "crates/storage/src/cas_persistence.rs",
            "const CAS_SNAPSHOTS_COLUMNS",
            40,
        ),
        (
            "cas_session_audit",
            "crates/storage/src/cas_session_audit_persistence.rs",
            "const CAS_SESSION_AUDIT_COLUMNS",
            20,
        ),
        (
            "live_order_events",
            "crates/storage/src/live_order_events_persistence.rs",
            "const LIVE_ORDER_EVENTS_COLUMNS",
            40,
        ),
        (
            "live_fill_report_daily",
            "crates/storage/src/live_fill_report_persistence.rs",
            "const LIVE_FILL_REPORT_DAILY_COLUMNS",
            15,
        ),
        (
            "order_leg_pnl",
            "crates/storage/src/order_leg_pnl_persistence.rs",
            "const ORDER_LEG_PNL_COLUMNS",
            25,
        ),
        (
            "hot_path_latency_minute",
            "crates/storage/src/hot_path_latency_minute.rs",
            "const HOT_PATH_LATENCY_MINUTE_COLUMNS",
            12,
        ),
        (
            "host_capacity_minute",
            "crates/storage/src/host_capacity_minute.rs",
            "const HOST_CAPACITY_MINUTE_COLUMNS",
            25,
        ),
        (
            "premarket_checks",
            "crates/storage/src/premarket_checks_persistence.rs",
            "const PREMARKET_CHECKS_COLUMNS",
            6,
        ),
        (
            "option_pcr_1m",
            "crates/storage/src/option_pcr_persistence.rs",
            "const OPTION_PCR_1M_COLUMNS",
            25,
        ),
        (
            "contract_quality_daily",
            "crates/storage/src/contract_quality_persistence.rs",
            "const CONTRACT_QUALITY_DAILY_COLUMNS",
            15,
        ),
        (
            "market_halt_events",
            "crates/storage/src/market_halt_events_persistence.rs",
            "const MARKET_HALT_EVENTS_COLUMNS",
            10,
        ),
        (
            "strategy_trades",
            "crates/storage/src/strategy_diary_persistence.rs",
            "const STRATEGY_TRADES_COLUMNS",
            30,
        ),
        (
            "token_event_audit",
            "crates/storage/src/token_event_audit_persistence.rs",
            "const TOKEN_EVENT_AUDIT_COLUMNS",
            7,
        ),
        // 28 Wave-43 tuple-const tables.
        (
            "market_depth_book",
            "crates/storage/src/depth_persistence.rs",
            "const MARKET_DEPTH_BOOK_COLUMNS",
            10,
        ),
        (
            "option_greeks_1m",
            "crates/storage/src/option_greeks_persistence.rs",
            "const OPTION_GREEKS_COLUMNS",
            18,
        ),
        (
            "feed_aux_packets",
            "crates/storage/src/feed_aux_persistence.rs",
            "const FEED_AUX_COLUMNS",
            18,
        ),
        (
            "candles_1s",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_1m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_3m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_5m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_10m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_15m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_30m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "candles_60m",
            "crates/storage/src/shadow_persistence.rs",
            "const CANDLE_SELF_HEAL_COLUMNS",
            18,
        ),
        (
            "tick_conservation_audit",
            "crates/storage/src/tick_conservation_audit_persistence.rs",
            "const TICK_CONSERVATION_AUDIT_COLUMNS",
            18,
        ),
        (
            "dhan_live_crossverify_daily",
            "crates/storage/src/dhan_live_crossverify_persistence.rs",
            "const DAILY_COLUMNS",
            30,
        ),
        (
            "dhan_live_crossverify_cell_audit",
            "crates/storage/src/dhan_live_crossverify_persistence.rs",
            "const CELL_AUDIT_COLUMNS",
            12,
        ),
        (
            "dhan_rest_1m_tape",
            "crates/storage/src/dhan_live_crossverify_persistence.rs",
            "const REST_1M_TAPE_COLUMNS",
            11,
        ),
        (
            "expiry_scope_audit",
            "crates/storage/src/expiry_scope_audit_persistence.rs",
            "const EXPIRY_SCOPE_AUDIT_COLUMNS",
            15,
        ),
        (
            "instrument_coverage_daily",
            "crates/storage/src/instrument_coverage_persistence.rs",
            "const INSTRUMENT_COVERAGE_COLUMNS",
            16,
        ),
        (
            "ws_connection_daily",
            "crates/storage/src/ws_connection_daily_persistence.rs",
            "const WS_CONNECTION_DAILY_COLUMNS",
            20,
        ),
        (
            "feed_gap_audit",
            "crates/storage/src/feed_gap_audit_persistence.rs",
            "const FEED_GAP_AUDIT_COLUMNS",
            12,
        ),
        (
            "feed_unreadable_frames",
            "crates/storage/src/feed_unreadable_frames_persistence.rs",
            "const FEED_UNREADABLE_FRAMES_COLUMNS",
            9,
        ),
        (
            "contract_holes",
            "crates/storage/src/contract_quality_persistence.rs",
            "const CONTRACT_HOLES_COLUMNS",
            12,
        ),
        (
            "order_update_events",
            "crates/storage/src/order_update_events_persistence.rs",
            "const ORDER_UPDATE_EVENTS_COLUMNS",
            40,
        ),
        (
            "position_update_events",
            "crates/storage/src/position_update_events_persistence.rs",
            "const POSITION_UPDATE_EVENTS_COLUMNS",
            25,
        ),
        (
            "strategy_bar_values",
            "crates/storage/src/strategy_diary_persistence.rs",
            "const STRATEGY_BAR_VALUES_COLUMNS",
            10,
        ),
        (
            "capacity_verdict_daily",
            "crates/storage/src/host_capacity_minute.rs",
            "const CAPACITY_VERDICT_DAILY_COLUMNS",
            18,
        ),
        (
            "network_rtt_session",
            "crates/storage/src/network_rtt_session_persistence.rs",
            "const NETWORK_RTT_SESSION_COLUMNS",
            9,
        ),
        (
            "table_storage_daily",
            "crates/storage/src/table_storage_probe.rs",
            "const TABLE_STORAGE_DAILY_COLUMNS",
            6,
        ),
        (
            "index_membership_changes",
            "crates/storage/src/index_membership_changes_persistence.rs",
            "const INDEX_MEMBERSHIP_CHANGES_COLUMNS",
            12,
        ),
    ] {
        let mut cols = parse_schema_columns(root, path, const_name, min_cols);
        cols.insert("ts".to_owned());
        schemas.insert(table, (const_name, cols));
    }

    schemas.insert(
        "index_constituency",
        (
            "INDEX_CONSTITUENCY_COLUMNS",
            parse_str_slice_columns(
                root,
                "crates/storage/src/index_constituency_persistence.rs",
                "const INDEX_CONSTITUENCY_COLUMNS",
                12,
            ),
        ),
    );

    for (table, path, fn_marker, min_cols) in [
        (
            "tick_quotes",
            "crates/storage/src/tick_quotes_persistence.rs",
            "fn tick_quotes_create_ddl",
            20,
        ),
        (
            "tf_consistency_audit",
            "crates/storage/src/tf_consistency_audit_persistence.rs",
            "fn tf_consistency_audit_create_ddl",
            16,
        ),
        (
            "feed_scoreboard_daily",
            "crates/storage/src/feed_scoreboard_persistence.rs",
            "fn feed_scoreboard_daily_create_ddl",
            25,
        ),
        (
            "feed_coverage_daily",
            "crates/storage/src/feed_scoreboard_persistence.rs",
            "fn feed_coverage_daily_create_ddl",
            12,
        ),
        (
            "feed_episode_audit",
            "crates/storage/src/feed_episode_audit_persistence.rs",
            "fn feed_episode_audit_create_ddl",
            14,
        ),
        (
            "ws_event_audit",
            "crates/storage/src/ws_event_audit_persistence.rs",
            "fn ws_event_audit_create_ddl",
            18,
        ),
        (
            "order_audit",
            "crates/storage/src/order_audit_persistence.rs",
            "fn order_audit_create_ddl",
            15,
        ),
        (
            "pnl_audit",
            "crates/storage/src/pnl_audit_persistence.rs",
            "fn pnl_audit_create_ddl",
            12,
        ),
        (
            "partition_archive_audit",
            "crates/storage/src/partition_archive.rs",
            "fn partition_archive_audit_create_ddl",
            10,
        ),
    ] {
        let cols = parse_create_ddl_columns(root, path, fn_marker, min_cols);
        schemas.insert(table, (fn_marker, cols));
    }

    assert_eq!(
        schemas.len(),
        52,
        "universal schema registry must cover all 52 active live QuestDB tables"
    );
    schemas
}

#[test]
fn test_wave45_grafana_52_table_full_schema_guard_and_panel_limits() {
    let root = workspace_root();
    let dash_path = root.join("deploy/grafana-cloud/tickvault-operator-dashboard.json");
    let raw = std::fs::read_to_string(&dash_path)
        .unwrap_or_else(|e| panic!("missing {}: {e}", dash_path.display()));
    let dash: serde_json::Value =
        serde_json::from_str(&raw).expect("tickvault-operator-dashboard.json must be valid JSON");
    let panels = dash["panels"]
        .as_array()
        .expect("dashboard must contain panels array");
    let all_panels = collect_all_panels(panels);
    let schemas = load_all_52_table_schemas(&root);

    let mut verified_tables: HashSet<String> = HashSet::new();
    let mut total_sql_targets = 0usize;
    let mut panel9_checked = false;
    let mut panel19_checked = false;
    let mut panel74_checked = false;

    for panel in &all_panels {
        let id = panel["id"].as_i64().expect("panel id");
        if id == 9 {
            assert_eq!(
                panel
                    .pointer("/fieldConfig/defaults/unit")
                    .and_then(serde_json::Value::as_str),
                Some("currencyINR"),
                "Panel 9 (Daily P&L Before Fees) must set fieldConfig.defaults.unit = currencyINR"
            );
            panel9_checked = true;
        }
        let Some(targets) = panel.get("targets").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for target in targets {
            let Some(sql) = target.get("rawSql").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if id == 19 {
                assert!(
                    sql.contains("LIMIT 100"),
                    "Panel 19 query must enforce LIMIT 100: {sql}"
                );
                panel19_checked = true;
            }
            if id == 74 {
                assert!(
                    sql.contains("LIMIT 500"),
                    "Panel 74 query must enforce LIMIT 500: {sql}"
                );
                panel74_checked = true;
            }
            let table = extract_from_table_name(sql)
                .unwrap_or_else(|| panic!("SQL panel {id} missing FROM table: {sql}"));
            let (schema_name, schema_cols) = schemas.get(table).unwrap_or_else(|| {
                panic!("SQL panel {id} references table `{table}` not in the 52-table schema map")
            });
            let refs = check_full_table_sql_columns(sql, table, schema_name, schema_cols)
                .unwrap_or_else(|err| panic!("panel {id}: {err}"));
            assert!(
                refs >= 1,
                "panel {id} (`{table}`) must validate at least one column reference"
            );
            verified_tables.insert(table.to_owned());
            total_sql_targets += 1;
        }
    }

    assert!(panel9_checked, "Panel 9 currencyINR unit check must run");
    assert!(panel19_checked, "Panel 19 LIMIT 100 check must run");
    assert!(panel74_checked, "Panel 74 LIMIT 500 check must run");
    assert_eq!(
        verified_tables.len(),
        52,
        "universal full-SQL guard must validate all 52/52 active live QuestDB tables (validated {})",
        verified_tables.len()
    );
    assert!(
        total_sql_targets >= 57,
        "expected >= 57 QuestDB SQL targets validated across 52 tables, got {total_sql_targets}"
    );

    // Bite-proof self-tests: bogus columns inside SQL functions, WHERE, GROUP BY,
    // ORDER BY, LATEST ON, PARTITION BY, subqueries, and self-aliases MUST be rejected.
    let (_, ticks_cols) = schemas.get("ticks").expect("ticks schema");
    for bad_sql in [
        "SELECT sum(bogus_col) FROM ticks WHERE ts >= now();",
        "SELECT max(bogus_col) FROM ticks WHERE ts >= now();",
        "SELECT avg(bogus_col) FROM ticks WHERE ts >= now();",
        "SELECT first(bogus_col) FROM ticks WHERE ts >= now();",
        "SELECT last(bogus_col) FROM ticks WHERE ts >= now();",
        "SELECT sum(bogus_col) AS bogus_col FROM ticks WHERE ts >= now();",
        "SELECT ltp FROM ticks WHERE bogus_col > 0;",
        "SELECT ltp FROM ticks WHERE ts >= now() GROUP BY bogus_col;",
        "SELECT ltp FROM ticks WHERE ts >= now() ORDER BY bogus_col DESC LIMIT 10;",
        "SELECT ltp FROM ticks WHERE ts >= now() LATEST ON bogus_ts PARTITION BY security_id;",
        "SELECT ltp FROM ticks WHERE ts >= now() LATEST ON ts PARTITION BY bogus_part;",
        "SELECT * FROM (SELECT ltp FROM ticks WHERE ts >= now()) ORDER BY missing_outer LIMIT 10;",
    ] {
        assert!(
            check_full_table_sql_columns(bad_sql, "ticks", "TICKS_COLUMNS", ticks_cols).is_err(),
            "universal SQL column guard MUST reject bogus reference in: {bad_sql}"
        );
    }
    assert!(
        check_full_table_sql_columns(
            "SELECT security_id, sum(volume) AS vol_sum, max(ltp), avg(ltp), first(open), last(close) FROM ticks WHERE ts >= now() GROUP BY security_id ORDER BY vol_sum DESC LIMIT 10;",
            "ticks",
            "TICKS_COLUMNS",
            ticks_cols,
        )
        .is_ok(),
        "valid aggregate/clause query must pass universal SQL column guard"
    );
}
