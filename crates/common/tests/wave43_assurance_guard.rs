//! Wave 43 Lane 6 (`W43-6`) automated assurance guard.
//!
//! Enforces:
//! 1. Active-plan count stays `<= 5` (`PLAN_GATE_MAX_ACTIVE`) and Wave 43 is
//!    recorded in `.claude/plans/active-plan-audit-2026-10-20.md` or an
//!    archived plan under `.claude/plans/archive/`.
//! 2. `quality/crate-coverage-thresholds.toml` `[files]` pins all 16 critical
//!    production files (monotonically >= Wave 43 floors, all existing on disk)
//!    and `[production]` floors are monotonically >= Wave 43 pins and synced
//!    with `CLAUDE.md`'s production-only column.
//! 3. `.github/workflows/mutation.yml` runs 16 push/changed-lines shards
//!    (`[0..15]`, `MUTATION_SHARDS == 16`) while keeping `run:` shell lines
//!    `<= 79` (`WORKFLOW_RUN_LINE_BUDGET`).
//! 4. `quality/benchmark-budgets.toml` key count (`budgets + elements + 2`)
//!    matches `CLAUDE.md`, rejects duplicate keys and prefix shadowing in
//!    `[budgets]` / `[elements]`, includes Wave 43's O(1) OMS Criterion median
//!    and per-call p99 tail-gate keys, and wires all 3 in
//!    `crates/trading/benches/oms.rs`.
//! 5. Sacred locks (`DHAN_MARGIN_GATE_REST_ALLOWED = false`, `dry_run = true`
//!    on comment-stripped lines under `[strategy]` in `config/base.toml`) and
//!    `$0` Grafana Cloud dashboard read-only SQL safety (token-level + `;` +
//!    `FILES(` across both top-level `panels` and collapsed-row nested
//!    `row["panels"]`) + QuestDB live table registry integrity.

use std::fs;
use std::path::{Path, PathBuf};

const PLAN_GATE_MAX_ACTIVE: usize = 5;
const MUTATION_WORKFLOW_RUN_LINE_BUDGET: usize = 79;

const FORBIDDEN_SQL_TOKENS: &[&str] = &[
    "INSERT",
    "UPDATE",
    "DELETE",
    "DROP",
    "ALTER",
    "TRUNCATE",
    "CREATE",
    "RENAME",
    "COPY",
    "GRANT",
    "REVOKE",
    "ATTACH",
    "DETACH",
    "VACUUM",
    "BACKUP",
    "CHECKPOINT",
    "MERGE",
    "UPSERT",
    "REPLACE",
    "EXEC",
    "EXECUTE",
    "CALL",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("wave43_assurance_guard: cannot canonicalize repo root")
}

fn read(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
}

fn parse_toml_section_ordered_f64(content: &str, section_header: &str) -> Vec<(String, f64)> {
    let mut in_section = false;
    let mut out = Vec::new();
    for raw in content.lines() {
        let stripped = raw.split('#').next().unwrap_or("").trim();
        if stripped.is_empty() {
            continue;
        }
        if stripped.starts_with('[') {
            in_section = stripped == section_header;
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((k, v)) = stripped.split_once('=')
            && let Ok(val) = v.trim().parse::<f64>()
        {
            out.push((k.trim().trim_matches('"').to_owned(), val));
        }
    }
    out
}

fn check_section_no_dups(section: &str, entries: &[(String, f64)]) -> Result<(), String> {
    for (idx, (earlier, _)) in entries.iter().enumerate() {
        if entries[idx + 1..].iter().any(|(later, _)| later == earlier) {
            return Err(format!("{section} contains duplicate key `{earlier}`"));
        }
    }
    Ok(())
}

fn check_section_no_dups_or_shadowing(
    section: &str,
    entries: &[(String, f64)],
) -> Result<(), String> {
    for (idx, (earlier, _)) in entries.iter().enumerate() {
        for (later, _) in &entries[idx + 1..] {
            if earlier == later {
                return Err(format!("{section} contains duplicate key `{earlier}`"));
            }
            if later.contains(earlier.as_str()) {
                return Err(format!(
                    "{section} prefix-shadowing bug: earlier key `{earlier}` is contained in later key `{later}` (place `{later}` above `{earlier}`)"
                ));
            }
        }
    }
    Ok(())
}

fn check_strategy_dry_run_true(toml_text: &str) -> Result<(), String> {
    let mut in_strategy = false;
    let mut seen_count = 0usize;
    for raw in toml_text.lines() {
        let stripped = raw.split('#').next().unwrap_or("").trim();
        if stripped.is_empty() {
            continue;
        }
        if stripped.starts_with('[') {
            in_strategy = stripped == "[strategy]";
            continue;
        }
        if !in_strategy {
            continue;
        }
        if let Some((k, v)) = stripped.split_once('=')
            && k.trim() == "dry_run"
        {
            seen_count += 1;
            let val = v.trim();
            if val != "true" {
                return Err(format!("[strategy] dry_run must be `true`, found `{val}`"));
            }
        }
    }
    match seen_count {
        0 => Err("config/base.toml missing active `dry_run = true` under `[strategy]`".to_owned()),
        1 => Ok(()),
        n => Err(format!(
            "config/base.toml defines `dry_run` {n} times under `[strategy]` (expected exactly 1)"
        )),
    }
}

fn count_workflow_run_lines(text: &str) -> usize {
    let lines: Vec<&str> = text.lines().collect();
    let indent_of = |s: &str| s.len() - s.trim_start().len();
    let mut total = 0usize;
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        let after_dash = trimmed.strip_prefix("- ").unwrap_or(trimmed);
        let Some(value) = after_dash.strip_prefix("run:") else {
            i += 1;
            continue;
        };
        if trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        let key_col = indent_of(line) + (trimmed.len() - after_dash.len());
        let value = value.trim();
        let is_block = value.starts_with('|') || value.starts_with('>');
        if !is_block {
            if !value.is_empty() && !value.starts_with('#') {
                total += 1;
            }
            i += 1;
            continue;
        }
        i += 1;
        while i < lines.len() {
            let body = lines[i];
            if body.trim().is_empty() {
                i += 1;
                continue;
            }
            if indent_of(body) <= key_col {
                break;
            }
            if !body.trim_start().starts_with('#') {
                total += 1;
            }
            i += 1;
        }
    }
    total
}

fn collect_panel_raw_sqls(panels: &[serde_json::Value], out: &mut Vec<String>) {
    for panel in panels {
        if let Some(targets) = panel.get("targets").and_then(serde_json::Value::as_array) {
            for target in targets {
                if let Some(sql) = target.get("rawSql").and_then(serde_json::Value::as_str) {
                    out.push(sql.to_owned());
                }
            }
        }
        if let Some(nested) = panel.get("panels").and_then(serde_json::Value::as_array) {
            collect_panel_raw_sqls(nested, out);
        }
    }
}

fn check_grafana_sql_read_only(sql: &str) -> Result<(), String> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err("Grafana SQL panel has empty rawSql".to_owned());
    }
    if trimmed.contains("--") || trimmed.contains("/*") {
        return Err(format!(
            "Grafana SQL panel must not contain SQL comments: `{sql}`"
        ));
    }
    let body = trimmed.strip_suffix(';').unwrap_or(trimmed);
    if body.contains(';') {
        return Err(format!(
            "Grafana SQL panel must be a single statement (forbidden `;` in `{sql}`)"
        ));
    }
    let compact_upper: String = body
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if compact_upper.contains("FILES(") {
        return Err(format!(
            "Grafana SQL panel must not invoke `FILES(`: `{sql}`"
        ));
    }
    let mut tokens = body
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty());
    let first = tokens.next().map(str::to_ascii_uppercase);
    if first.as_deref() != Some("SELECT") {
        return Err(format!(
            "Grafana SQL panel must start with `SELECT`, got `{first:?}` in `{sql}`"
        ));
    }
    for tok in tokens {
        let upper = tok.to_ascii_uppercase();
        if FORBIDDEN_SQL_TOKENS.contains(&upper.as_str()) {
            return Err(format!(
                "Grafana SQL panel must stay strictly read-only (found `{upper}` in `{sql}`)"
            ));
        }
    }
    Ok(())
}

#[test]
fn test_wave43_assurance_active_plan_cap_coverage_monotonicity_and_52_table_grafana() {
    let root = repo_root();

    // 1. Active-plan cap (<= 5) and Wave 43 entry in active-plan-audit-2026-10-20.md
    //    or a matching archived plan under .claude/plans/archive/.
    let plans_dir = root.join(".claude/plans");
    let active_plans: Vec<String> = fs::read_dir(&plans_dir)
        .expect("read .claude/plans")
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name.starts_with("active-plan-") && name.ends_with(".md")).then_some(name)
        })
        .collect();
    assert!(
        !active_plans.is_empty() && active_plans.len() <= PLAN_GATE_MAX_ACTIVE,
        "active-plan count {} must be in 1..={PLAN_GATE_MAX_ACTIVE}: {active_plans:?}",
        active_plans.len()
    );
    let active_audit_path = plans_dir.join("active-plan-audit-2026-10-20.md");
    let wave43_in_active = active_audit_path.is_file()
        && fs::read_to_string(&active_audit_path)
            .is_ok_and(|c| c.contains("Wave 43") && c.contains("W43-6"));
    let wave43_in_archive = !wave43_in_active
        && fs::read_dir(plans_dir.join("archive"))
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("md"))
            .any(|e| {
                fs::read_to_string(e.path())
                    .is_ok_and(|c| c.contains("Wave 43") && c.contains("W43-6"))
            });
    assert!(
        wave43_in_active || wave43_in_archive,
        "Wave 43 and lane W43-6 must be recorded in .claude/plans/active-plan-audit-2026-10-20.md or an archived plan under .claude/plans/archive/"
    );

    // 2. Coverage floor monotonicity & 4-file lockstep: [files] (16 files) + [production].
    let thresholds = read("quality/crate-coverage-thresholds.toml");
    let file_floors = parse_toml_section_ordered_f64(&thresholds, "[files]");
    check_section_no_dups("[files]", &file_floors).expect("no duplicate [files] keys");
    let pinned_files: &[(&str, f64)] = &[
        ("crates/app/src/main.rs", 9.0),
        ("crates/app/src/dhan_feed_stack.rs", 60.5),
        ("crates/app/src/dhan_live_crossverify_boot.rs", 63.0),
        ("crates/core/src/websocket/pool_supervisor.rs", 89.5),
        ("crates/storage/src/ws_frame_spill.rs", 91.5),
        ("crates/trading/src/oms/engine.rs", 92.5),
        ("crates/storage/src/tick_persistence.rs", 85.2),
        ("crates/storage/src/depth_persistence.rs", 87.0),
        ("crates/storage/src/partition_archive.rs", 86.8),
        ("crates/storage/src/seal_writer_task.rs", 90.0),
        ("crates/app/src/order_runtime.rs", 78.6),
        ("crates/aws-lambdas/src/operator_control.rs", 77.0),
        ("crates/tickvault-logs-mcp/src/tools.rs", 87.5),
        ("crates/storage/src/tick_spill_replay.rs", 76.5),
        ("crates/app/src/feed_scoreboard_boot.rs", 94.8),
        ("crates/app/src/live_fill/chain.rs", 94.2),
    ];
    assert!(
        file_floors.len() >= 16,
        "[files] must carry at least 16 pinned files, found {}",
        file_floors.len()
    );
    for &(rel, min_floor) in pinned_files {
        assert!(
            root.join(rel).is_file(),
            "[files] pinned path does not exist on disk: {rel}"
        );
        let actual = file_floors
            .iter()
            .find(|(k, _)| k == rel)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| panic!("[files] missing Wave 43 pinned file `{rel}`"));
        assert!(
            actual >= min_floor,
            "[files] `{rel}` = {actual} regressed below Wave 43 floor {min_floor}"
        );
    }

    let prod_floors = parse_toml_section_ordered_f64(&thresholds, "[production]");
    check_section_no_dups("[production]", &prod_floors).expect("no duplicate [production] keys");
    let pinned_prod: &[(&str, f64)] = &[
        ("api", 97.1),
        ("app", 77.5),
        ("aws-lambdas", 83.5),
        ("common", 99.2),
        ("core", 89.2),
        ("storage", 88.7),
        ("tickvault-logs-mcp", 90.0),
        ("trading", 95.2),
    ];
    let claude_md = read("CLAUDE.md");
    for &(krate, min_floor) in pinned_prod {
        let actual = prod_floors
            .iter()
            .find(|(k, _)| k == krate)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| panic!("[production] missing crate `{krate}`"));
        assert!(
            actual >= min_floor,
            "[production] `{krate}` = {actual} regressed below Wave 43 floor {min_floor}"
        );
        // Verify CLAUDE.md production-only column stays exact-synced with TOML.
        let found_in_claude = claude_md.lines().any(|raw| {
            let trimmed = raw.trim_start().trim_start_matches(['>', ' ']);
            if !trimmed.starts_with('|') {
                return false;
            }
            let cells: Vec<String> = trimmed
                .split('|')
                .map(|c| c.replace(['*', '`'], "").trim().to_owned())
                .collect();
            cells.get(1).map(String::as_str) == Some(krate)
                && cells
                    .get(3)
                    .and_then(|s| s.parse::<f64>().ok())
                    .is_some_and(|v| (v - actual).abs() <= f64::EPSILON)
        });
        assert!(
            found_in_claude,
            "CLAUDE.md production-only column out of sync for `{krate}` (TOML = {actual})"
        );
    }

    // 3. mutation.yml: 16 push shards and <= 79 run: shell lines (WORKFLOW_RUN_LINE_BUDGET).
    let mutation_yml = read(".github/workflows/mutation.yml");
    let expected_shards = format!(
        "fromJSON('[{}]')",
        (0..16)
            .map(|k| k.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert!(
        mutation_yml.contains(&expected_shards),
        "mutation.yml must declare 16 push/changed-lines shards [0..15]"
    );
    assert!(
        mutation_yml.contains(
            "MUTATION_SHARDS: ${{ (github.event_name == 'push' || inputs.changed_lines_only) && 16 || 96 }}"
        ),
        "mutation.yml MUTATION_SHARDS must equal 16 for push/changed_lines_only"
    );
    let run_lines = count_workflow_run_lines(&mutation_yml);
    assert!(
        run_lines > 0 && run_lines <= MUTATION_WORKFLOW_RUN_LINE_BUDGET,
        "mutation.yml run: shell line count {run_lines} must be in 1..={MUTATION_WORKFLOW_RUN_LINE_BUDGET}"
    );

    // 4. Benchmark budgets: ordered key parse (rejecting duplicates + prefix shadowing),
    //    key count matches CLAUDE.md, and Wave 43 OMS O(1) keys wired.
    let benches_toml = read("quality/benchmark-budgets.toml");
    let budgets = parse_toml_section_ordered_f64(&benches_toml, "[budgets]");
    let elements = parse_toml_section_ordered_f64(&benches_toml, "[elements]");
    check_section_no_dups_or_shadowing("[budgets]", &budgets)
        .expect("[budgets] duplicate/shadowing check");
    check_section_no_dups_or_shadowing("[elements]", &elements)
        .expect("[elements] duplicate/shadowing check");
    let total_keys = budgets.len() + elements.len() + 2;
    let bench_line = claude_md
        .lines()
        .find(|l| l.contains("benchmark-budgets.toml") && l.contains("keys"))
        .expect("CLAUDE.md benchmark key-count line present");
    assert!(
        bench_line.contains(&format!("{total_keys} keys")),
        "CLAUDE.md key count drifted; expected `{total_keys} keys` in: {bench_line}"
    );
    let oms_bench = read("crates/trading/benches/oms.rs");
    for (budget_key, bench_id) in [
        ("oms_freeze_gate_check", "oms/freeze_gate_check"),
        ("oms_order_book_lookup", "oms/order_book_lookup"),
        ("oms_halt_switch_check", "oms/halt_switch_check"),
    ] {
        assert!(
            budgets.iter().any(|(k, _)| k == budget_key),
            "quality/benchmark-budgets.toml missing Wave 43 key `{budget_key}`"
        );
        assert!(
            oms_bench.contains(bench_id) && oms_bench.contains(budget_key),
            "crates/trading/benches/oms.rs must wire both Criterion `{bench_id}` and per-call p99 tail gate `{budget_key}`"
        );
    }

    // 5. Sacred locks + Grafana read-only SQL (top-level + collapsed-row panels)
    //    & QuestDB table-registry integrity.
    let constants_rs = read("crates/common/src/constants.rs");
    assert!(
        constants_rs.contains("pub const DHAN_MARGIN_GATE_REST_ALLOWED: bool = false;"),
        "sacred lock: DHAN_MARGIN_GATE_REST_ALLOWED must remain false"
    );
    let base_toml = read("config/base.toml");
    check_strategy_dry_run_true(&base_toml)
        .expect("sacred lock: config/base.toml must set dry_run = true under [strategy]");

    let grafana_json = read("deploy/grafana-cloud/tickvault-operator-dashboard.json");
    let parsed: serde_json::Value =
        serde_json::from_str(&grafana_json).expect("Grafana dashboard JSON must parse cleanly");
    let top_panels = parsed
        .get("panels")
        .and_then(serde_json::Value::as_array)
        .expect("Grafana dashboard must contain top-level `panels` array");
    let mut raw_sqls = Vec::new();
    collect_panel_raw_sqls(top_panels, &mut raw_sqls);
    assert!(
        !raw_sqls.is_empty(),
        "Grafana dashboard must contain read-only SQL panels"
    );
    for sql in &raw_sqls {
        check_grafana_sql_read_only(sql).unwrap_or_else(|err| panic!("{err}"));
    }

    let partition_mgr = read("crates/storage/src/partition_manager.rs");
    for anchor in [
        "HOUR_PARTITIONED_TABLES",
        "DAY_PARTITIONED_TABLES",
        "RETENTION_EXEMPT_TABLES",
    ] {
        assert!(
            partition_mgr.contains(anchor),
            "partition_manager.rs missing table registry `{anchor}`"
        );
    }
}

#[test]
fn test_wave43_assurance_guard_helpers_bite() {
    // SQL checker accepts legitimate read-only queries (including identifiers containing
    // `update`/`drop` substrings) and rejects token-level writes, `;`, `FILES(`, comments.
    assert!(
        check_grafana_sql_read_only(
            "SELECT dateadd('m', -330, ts) AS updated_at, rows_dropped FROM order_update_events LIMIT 50;"
        )
        .is_ok()
    );
    for bad in [
        "UPDATE\nticks SET ltp = 0",
        "DELETE\tFROM ticks",
        "SELECT 1; DROP TABLE ticks;",
        "SELECT 1; SELECT 2;",
        "SELECT * FROM FILES('/etc/passwd')",
        "SELECT * FROM files ('/etc/passwd')",
        "SELECT 1 -- comment",
        "SELECT /* comment */ 1",
        "SELECT * FROM ticks WHERE drop = 1",
    ] {
        assert!(
            check_grafana_sql_read_only(bad).is_err(),
            "expected SQL guard to reject `{bad}`"
        );
    }

    // Panel traversal visits both top-level panels and collapsed-row nested `row["panels"]`.
    let synthetic = serde_json::json!({
        "panels": [
            { "id": 1, "targets": [{ "rawSql": "SELECT 1 LIMIT 1;" }] },
            {
                "id": 40,
                "type": "row",
                "collapsed": true,
                "panels": [
                    { "id": 41, "targets": [{ "rawSql": "SELECT 2 LIMIT 1;" }] }
                ]
            }
        ]
    });
    let mut collected = Vec::new();
    collect_panel_raw_sqls(
        synthetic["panels"].as_array().expect("panels"),
        &mut collected,
    );
    assert_eq!(collected, vec!["SELECT 1 LIMIT 1;", "SELECT 2 LIMIT 1;"]);

    // Ordered budget/element section checker rejects duplicates and prefix shadowing.
    assert!(
        check_section_no_dups_or_shadowing(
            "[budgets]",
            &[
                ("feed_drain_main_feed_full".to_owned(), 2500.0),
                ("feed_drain_main_feed".to_owned(), 1000.0),
            ],
        )
        .is_ok()
    );
    assert!(
        check_section_no_dups_or_shadowing(
            "[budgets]",
            &[
                ("feed_drain_main_feed".to_owned(), 1000.0),
                ("feed_drain_main_feed_full".to_owned(), 2500.0),
            ],
        )
        .is_err()
    );
    assert!(
        check_section_no_dups_or_shadowing(
            "[budgets]",
            &[
                ("oms_freeze_gate_check".to_owned(), 250.0),
                ("oms_freeze_gate_check".to_owned(), 250.0),
            ],
        )
        .is_err()
    );

    // `[strategy] dry_run = true` ignores comments and other sections.
    assert!(check_strategy_dry_run_true("[strategy]\ndry_run = true # safe\n").is_ok());
    assert!(
        check_strategy_dry_run_true(
            "[strategy]\ndry_run = false\n# hardcoded dry_run = true comment\n"
        )
        .is_err()
    );
    assert!(check_strategy_dry_run_true("[other]\ndry_run = true\n[strategy]\n").is_err());
    assert!(check_strategy_dry_run_true("[strategy]\ndry_run = true\ndry_run = false\n").is_err());
}
