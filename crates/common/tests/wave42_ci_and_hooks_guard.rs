//! Wave 42 Lane 6 (`W42-6`) guard tests — pins CI workflow hardening,
//! per-file / production coverage floors, closed benchmark budget gaps, and
//! `.claude/hooks/` scanner + gate hardening.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("wave42_ci_and_hooks_guard: cannot canonicalize repo root")
}

fn read(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
}

fn make_temp_dir(label: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("tv-wave42-{label}-{}-{nonce}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn test_wave42_dedup_scanner_braceless_cfg_test_and_workflow_guards() {
    // 1. dep-freshness-nightly.yml (Issue #2404): filter by .created_at, never .updated_at.
    let dep_wf = read(".github/workflows/dep-freshness-nightly.yml");
    let (_, report_job) = dep_wf
        .split_once("\n  report_red_lanes:\n")
        .expect("report_red_lanes job present");
    assert!(
        report_job.contains(r#"(ge .created_at "'"$SINCE"'")"#),
        "report_red_lanes must filter completed runs by .created_at so 90-day retention sweeps never resurrect archived runs"
    );
    assert!(
        !report_job.contains(".updated_at"),
        "report_red_lanes must not filter on .updated_at (Issue #2404)"
    );

    // 2. mutation.yml: changed_lines_only / push sharded across 16 shards (Wave 43,
    //    raised from 8 after run 51837892681) with 90m cap and partial-shard
    //    mutants.out/missed.txt surfacing.
    let mut_wf = read(".github/workflows/mutation.yml");
    assert!(
        mut_wf.contains(
            "timeout-minutes: ${{ (github.event_name == 'push' || inputs.changed_lines_only) && 90 || 350 }}"
        ),
        "mutation.yml changed_lines_only/push timeout must be 90 minutes"
    );
    assert!(
        mut_wf.contains(
            "shard: ${{ (github.event_name == 'push' || inputs.changed_lines_only) && fromJSON('[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]') ||"
        ),
        "mutation.yml changed_lines_only/push matrix must fan out across 16 shards [0..15]"
    );
    assert!(
        mut_wf.contains(
            "MUTATION_SHARDS: ${{ (github.event_name == 'push' || inputs.changed_lines_only) && 16 || 96 }}"
        ),
        "mutation.yml MUTATION_SHARDS must be 16 for changed_lines_only/push"
    );
    assert!(
        mut_wf.contains("mutants.out/missed.txt"),
        "mutation.yml summary must surface MISSED mutants from mutants.out/missed.txt even on cancelled shards"
    );

    // 3. full-test-nightly.yml: aarch64-musl comments on an existing open issue with commit & run URL.
    let nightly_wf = read(".github/workflows/full-test-nightly.yml");
    let (_, arm_job) = nightly_wf
        .split_once("\n  test-aarch64-musl:\n")
        .expect("test-aarch64-musl job present");
    assert!(
        arm_job.contains(r#"gh issue comment "$num" --body "$body""#),
        "test-aarch64-musl must comment with commit + run URL when an open regression issue already exists"
    );
    assert!(
        arm_job.contains("${COMMIT_SHA:0:7}") && arm_job.contains("${RUN_URL}"),
        "test-aarch64-musl comment body must carry both commit SHA and run URL"
    );

    // 4. quality/crate-coverage-thresholds.toml: [files] populated & [production] ratcheted.
    let cov = read("quality/crate-coverage-thresholds.toml");
    let (_, after_files) = cov.split_once("\n[files]\n").expect("[files] section");
    let (files_sec, prod_sec) = after_files
        .split_once("\n[production]\n")
        .expect("[production] section after [files]");
    for rel in [
        "crates/app/src/main.rs",
        "crates/app/src/dhan_feed_stack.rs",
        "crates/app/src/dhan_live_crossverify_boot.rs",
        "crates/core/src/websocket/pool_supervisor.rs",
        "crates/storage/src/ws_frame_spill.rs",
        "crates/trading/src/oms/engine.rs",
        "crates/storage/src/tick_persistence.rs",
        "crates/storage/src/depth_persistence.rs",
        "crates/storage/src/partition_archive.rs",
        "crates/storage/src/seal_writer_task.rs",
        "crates/app/src/order_runtime.rs",
        "crates/aws-lambdas/src/operator_control.rs",
        "crates/tickvault-logs-mcp/src/tools.rs",
    ] {
        assert!(
            files_sec.contains(&format!("\"{rel}\" =")),
            "[files] missing floor for {rel}"
        );
        assert!(
            repo_root().join(rel).is_file(),
            "[files] entry {rel} does not exist on disk"
        );
    }
    let prod_floors: std::collections::HashMap<String, f64> = prod_sec
        .lines()
        .take_while(|l| !l.trim_start().starts_with('['))
        .filter_map(|raw| {
            let line = raw.split('#').next()?.trim();
            let (k, v) = line.split_once('=')?;
            let val: f64 = v.trim().parse().ok()?;
            Some((k.trim().trim_matches('"').to_owned(), val))
        })
        .collect();
    for (crate_name, min_floor) in [
        ("api", 97.0_f64),
        ("app", 76.0_f64),
        ("aws-lambdas", 82.0_f64),
        ("core", 89.0_f64),
        ("storage", 88.5_f64),
        ("tickvault-logs-mcp", 89.5_f64),
        ("trading", 95.2_f64),
    ] {
        let actual = prod_floors
            .get(crate_name)
            .copied()
            .unwrap_or_else(|| panic!("[production] missing floor for `{crate_name}`"));
        assert!(
            actual >= min_floor,
            "[production] `{crate_name}` = {actual} regressed below Wave 42 minimum {min_floor}"
        );
    }

    // 5. quality/benchmark-budgets.toml: all 8 previously unbudgeted Criterion benches closed.
    let benches = read("quality/benchmark-budgets.toml");
    for key in [
        "oms_invalid_transition",
        "calendar_is_holiday",
        "registry_contains_hit",
        "ws_reader_classify_frame",
        "ws_reader_next_frame_seq",
        "ws_reader_receipt_stamp",
        "ws_reader_ring_push",
        "ws_reader_wal_append",
    ] {
        assert!(
            benches
                .lines()
                .any(|l| l.trim_start().starts_with(key) && l.contains('=')),
            "benchmark-budgets.toml missing budget key {key}"
        );
    }
    assert!(
        benches.contains("51750800124")
            && benches.contains("Criterion median 12ns, per-call p99 41ns"),
        "token_real_handle comment must cite measured run 51750800124 median + per-call p99"
    );

    // 6. dedup-latency-scanner.sh: seen_item fix + sort_* patterns + selftest wiring + live bite test.
    let dedup = read(".claude/hooks/dedup-latency-scanner.sh");
    assert!(
        dedup.contains("extract_prod_code()") && dedup.contains("seen_item"),
        "dedup-latency-scanner.sh must expose extract_prod_code() with seen_item brace-less #[cfg(test)] handling"
    );
    for pat in [
        r"\.sort_unstable_by(",
        r"\.sort_by_key(",
        r"\.sort_unstable_by_key(",
    ] {
        assert!(
            dedup.contains(pat),
            "dedup-latency-scanner.sh missing O(n log n) scan for {pat}"
        );
    }
    let selftest = read(".claude/hooks/hot-path-scanner-selftest.sh");
    assert!(
        selftest.contains(
            r#"for scanner in "$BANNED_SCANNER" ".claude/hooks/data-integrity-guard.sh" "$DEDUP_SCANNER"; do"#
        ),
        "hot-path-scanner-selftest.sh must test dedup-latency-scanner.sh extract_prod_code alongside banned/data-integrity"
    );

    // Behavioral bite test for dedup-latency-scanner.sh on a brace-less #[cfg(test)] followed by hot-path sort_by_key.
    let tmp = make_temp_dir("dedup-braceless");
    let probe_rel = "crates/core/src/parser/wave42_probe.rs";
    let probe_abs = tmp.join(probe_rel);
    fs::create_dir_all(probe_abs.parent().expect("parent")).expect("mkdir");
    fs::write(
        &probe_abs,
        concat!(
            "#[cfg(test)]\n",
            "const PROBE_FIXTURE: u8 = 1; // trailing comment\n",
            "\n",
            "pub fn hot_path_after_braceless(v: &mut [u32]) {\n",
            "    v.sort_by_key(|x| *x);\n",
            "}\n",
        ),
    )
    .expect("write probe");

    let hook = repo_root().join(".claude/hooks/dedup-latency-scanner.sh");
    let out = Command::new("bash")
        .arg(&hook)
        .arg(&tmp)
        .arg(probe_rel)
        .output()
        .expect("run dedup-latency-scanner.sh");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "dedup-latency-scanner.sh must catch .sort_by_key( after a brace-less #[cfg(test)] item; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("sort_by_key"),
        "expected sort_by_key violation in stderr:\n{stderr}"
    );

    // Negative check: test-only sort_unstable_by_key after doc comment ending in `;` must NOT trip.
    fs::write(
        &probe_abs,
        concat!(
            "#[cfg(test)]\n",
            "/// doc comment ending in semicolon;\n",
            "fn test_only_sort(v: &mut [u32]) {\n",
            "    v.sort_unstable_by_key(|x| *x);\n",
            "}\n",
            "pub fn clean_hot_path(x: u32) -> u32 { x + 1 }\n",
        ),
    )
    .expect("write clean probe");
    let clean = Command::new("bash")
        .arg(&hook)
        .arg(&tmp)
        .arg(probe_rel)
        .output()
        .expect("run dedup-latency-scanner.sh on clean probe");
    let _ = fs::remove_dir_all(&tmp);
    assert!(
        clean.status.success(),
        "test-only sort after doc comment must not false-positive; stderr:\n{}",
        String::from_utf8_lossy(&clean.stderr)
    );
}

#[test]
fn test_wave42_per_item_guarantee_check_anchors_status_header() {
    let tmp = make_temp_dir("guarantee-status");
    fs::create_dir_all(tmp.join(".claude/plans")).expect("mkdir plans");
    fs::create_dir_all(tmp.join(".claude/rules/project")).expect("mkdir rules");
    fs::write(
        tmp.join(".claude/rules/project/per-wave-guarantee-matrix.md"),
        "# matrix\n",
    )
    .expect("write rule");
    fs::write(
        tmp.join(".claude/plans/active-plan-probe.md"),
        concat!(
            "# Probe Plan\n",
            "**Status:** IN_PROGRESS\n",
            "See per-wave-guarantee-matrix.md\n",
            "Note in prose: old Status: SUPERSEDED item should not skip this check.\n",
            "Unqualified 100% guarantee claim.\n",
        ),
    )
    .expect("write plan");

    let hook = repo_root().join(".claude/hooks/per-item-guarantee-check.sh");
    let out = Command::new("bash")
        .arg(&hook)
        .env("CLAUDE_PROJECT_DIR", &tmp)
        .output()
        .expect("run per-item-guarantee-check.sh");
    let _ = fs::remove_dir_all(&tmp);
    assert_eq!(
        out.status.code(),
        Some(2),
        "prose mentioning `Status: SUPERSEDED` must not skip the honest-100%-claim check; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn test_wave42_pre_pr_gate_blocks_env_path_and_eol_bypasses() {
    let hook = repo_root().join(".claude/hooks/pre-pr-gate.sh");
    let run = |cmd: &str| -> (Option<i32>, String) {
        let payload = format!(
            r#"{{"tool_input":{{"command":{}}},"cwd":"/nonexistent-wave42-stop"}}"#,
            serde_json::to_string(cmd).expect("json escape")
        );
        let mut child = Command::new("bash")
            .arg(&hook)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn pre-pr-gate.sh");
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(payload.as_bytes())
            .expect("write stdin");
        let out = child.wait_with_output().expect("wait pre-pr-gate.sh");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    for pr_cmd in [
        "env gh pr create --fill",
        "GH_TOKEN=x /usr/bin/gh pr create",
        "cd /repo && /opt/antigravity/bin/gh pr create",
    ] {
        let (code, err) = run(pr_cmd);
        assert_eq!(code, Some(2), "must intercept {pr_cmd:?}; stderr={err}");
        assert!(
            err.contains("Cannot cd"),
            "expected gate entry for {pr_cmd:?}; stderr={err}"
        );
    }

    for api_cmd in [
        "gh api -X POST repos/SJParthi/tickvault/pulls",
        "env /usr/bin/gh api -X POST 'repos/SJParthi/tickvault/pulls'",
    ] {
        let (code, err) = run(api_cmd);
        assert_eq!(
            code,
            Some(2),
            "must block API bypass {api_cmd:?}; stderr={err}"
        );
        assert!(
            err.contains("gh api PR bypass"),
            "expected API bypass message for {api_cmd:?}; stderr={err}"
        );
    }

    for normal_cmd in [
        "gh pr list",
        "gh api repos/SJParthi/tickvault/pulls/123",
        r#"git commit -m "fix gh pr create regex""#,
    ] {
        let (code, err) = run(normal_cmd);
        assert_eq!(
            code,
            Some(0),
            "normal command {normal_cmd:?} must pass; stderr={err}"
        );
    }
}

#[test]
fn test_wave42_plan_verify_handles_dirs_globs_indented_and_braces() {
    let tmp = make_temp_dir("plan-verify");
    fs::create_dir_all(tmp.join("crates/core/src/sub")).expect("mkdir sub");
    fs::create_dir_all(tmp.join(".claude/plans")).expect("mkdir plans");
    fs::write(tmp.join("crates/core/src/sub/a.rs"), "fn test_alpha() {}\n").expect("write a.rs");
    fs::write(tmp.join("crates/core/src/sub/b.rs"), "fn test_beta() {}\n").expect("write b.rs");

    let hook = repo_root().join(".claude/hooks/plan-verify.sh");

    let ok_plan = tmp.join(".claude/plans/active-plan-ok.md");
    fs::write(
        &ok_plan,
        concat!(
            "# Plan\n**Status:** APPROVED\n",
            "- [x] parent\n",
            "  - [x] child\n",
            "    - Files: crates/core/src/sub, crates/core/src/sub/*.rs, crates/core/src/sub/{a,b}.rs, *.rs\n",
            "    - Tests: test_alpha, test_beta\n",
        ),
    )
    .expect("write ok plan");
    let ok = Command::new("bash")
        .arg(&hook)
        .arg(&tmp)
        .arg("verify")
        .arg(&ok_plan)
        .output()
        .expect("run plan-verify ok");
    assert!(
        ok.status.success(),
        "valid bare dir + glob + brace-list + indented item must pass; stderr:\n{}",
        String::from_utf8_lossy(&ok.stderr)
    );

    let bad_indent = tmp.join(".claude/plans/active-plan-bad-indent.md");
    fs::write(
        &bad_indent,
        "# Plan\n**Status:** VERIFIED\n- [x] parent\n  - [ ] open sub-item\n",
    )
    .expect("write bad indent plan");
    let bad = Command::new("bash")
        .arg(&hook)
        .arg(&tmp)
        .arg("verify")
        .arg(&bad_indent)
        .output()
        .expect("run plan-verify bad indent");
    let _ = fs::remove_dir_all(&tmp);
    assert_eq!(
        bad.status.code(),
        Some(2),
        "VERIFIED plan with indented unticked sub-item must fail"
    );
}
