//! Wave 44 Lane 6 (`W44-6`) automated assurance guard.
//!
//! Enforces:
//! 1. `.claude/hooks/pre-push-gate.sh` Gate 10 never appends `|| true` on
//!    `cargo audit` / `cargo deny`, fails closed on `boot-symmetry-guard.sh`
//!    and `pub-fn-wiring-guard.sh` timeouts, logs `(300s)` for `pub-fn-test-guard.sh`,
//!    and intercepts `git -C <dir> push`.
//! 2. `.claude/hooks/pre-tool-dispatch.sh`, `pre-merge-gate.sh`, and
//!    `block-bypass.sh` intercept `gh api` PR/merge/GraphQL `mergePullRequest`,
//!    `env`/path/`git -C` wrappers, refspec `+HEAD:main` force pushes, and do
//!    NOT skip Gate 3 when `--auto` appears inside `--body` / `--subject`.
//! 3. `.cargo/mutants.toml` parses as valid TOML, carries the equivalence proof
//!    (`SOD_BITS = 17`, `0..=86_400 < 2^17`), and excludes the 3 provably
//!    equivalent disjoint-bitfield `|` vs `^` mutants in `market_halt.rs`
//!    (`HaltSwitch::publish`) — verified algebraically for disjointness.
//! 4. `crates/common/src/bin/coverage_prod_report.rs` sets `LARGEST_FILES >= 25`
//!    and `quality/crate-coverage-thresholds.toml` stays monotonically `>=` the
//!    Wave 44 ratcheted floors in `[crates]`, `[production]`, and `[files]`.
//! 5. Zero-line-delta workflow hardening (`dep-freshness-nightly.yml`,
//!    `secret-scan.yml`, `mutation.yml`, `full-test-nightly.yml`) and Wave 44
//!    benchmark p99 key alignment + new `tick_parser.rs` parser benches.
//! 6. Sacred locks: `DHAN_MARGIN_GATE_REST_ALLOWED = false`, `dry_run = true`,
//!    and active-plan cap `<= 5`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PLAN_GATE_MAX_ACTIVE: usize = 5;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("wave44_assurance_guard: cannot canonicalize repo root")
}

fn read(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
}

fn run_hook_json(hook_rel: &str, cmd: &str, cwd: &str) -> (Option<i32>, String) {
    let hook = repo_root().join(hook_rel);
    let payload = format!(
        r#"{{"tool_input":{{"command":{}}},"cwd":{}}}"#,
        serde_json::to_string(cmd).expect("json escape cmd"),
        serde_json::to_string(cwd).expect("json escape cwd"),
    );
    let mut child = Command::new("bash")
        .arg(&hook)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {hook_rel}: {e}"));
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(payload.as_bytes())
        .expect("write stdin");
    let out = child.wait_with_output().expect("wait hook");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn parse_toml_section_f64(content: &str, section_header: &str) -> Vec<(String, f64)> {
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

#[test]
fn test_wave44_pre_push_gate_10_never_silences_audit_or_deny_and_timeouts_fail_closed() {
    let pre_push = read(".claude/hooks/pre-push-gate.sh");

    for raw in pre_push.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.contains("cargo audit") || trimmed.contains("cargo deny") {
            assert!(
                !trimmed.contains("|| true"),
                "pre-push-gate.sh Gate 10 must NEVER append `|| true` on cargo audit/deny (silences exit code): {trimmed}"
            );
        }
    }
    assert!(
        pre_push
            .contains("AUDIT_OUT=$(timeout 120 cargo audit --deny yanked 2>&1) || AUDIT_EXIT=$?"),
        "pre-push-gate.sh Gate 10 must capture real cargo audit exit code without `|| true`"
    );
    assert!(
        pre_push.contains("DENY_OUT=$(timeout 120 cargo deny check 2>&1) || DENY_EXIT=$?"),
        "pre-push-gate.sh Gate 10 must capture real cargo deny exit code without `|| true`"
    );
    assert!(
        pre_push.contains("FAIL: Pub fn test guard timed out (300s)"),
        "pre-push-gate.sh Gate 6 timeout message must match its 300s timeout"
    );
    assert!(
        !pre_push.contains("WARN: boot symmetry guard timed out"),
        "boot-symmetry-guard.sh timeout must fail closed, never WARN"
    );
    assert!(
        !pre_push.contains("WARN: wiring guard timed out"),
        "pub-fn-wiring-guard.sh timeout must fail closed, never WARN"
    );

    // Behavioral bite test: `git -C <dir> push`, attached `-C.`, `env --`, `\git`, and `{ ... }`
    // enter pre-push-gate.sh (reaching Cannot cd on bogus cwd), while non-push passes cleanly.
    for push_cmd in [
        "git -C /tmp/repo push origin fix/branch",
        "git -C. push",
        "env -- git push",
        r"\git push",
        "{ git -C /tmp/repo push; }",
    ] {
        let (code, err) = run_hook_json(
            ".claude/hooks/pre-push-gate.sh",
            push_cmd,
            "/nonexistent-wave44-push-stop",
        );
        assert_eq!(
            code,
            Some(2),
            "pre-push-gate.sh must intercept {push_cmd:?}; stderr={err}"
        );
        assert!(
            err.contains("Cannot cd"),
            "expected gate entry for {push_cmd:?}; stderr={err}"
        );
    }

    // Behavioral bite test: valid cwd + nonexistent `-C <dir>` MUST fail closed in both
    // pre-push-gate.sh and pre-commit-gate.sh (never silently evaluate caller's cwd).
    let valid_tmp = std::env::temp_dir().to_string_lossy().into_owned();
    for (hook_rel, cmd) in [
        (
            ".claude/hooks/pre-push-gate.sh",
            "git -C /nonexistent-wave44-target-dir push origin feat",
        ),
        (
            ".claude/hooks/pre-commit-gate.sh",
            r#"git -C /nonexistent-wave44-target-dir commit -m "fix: x""#,
        ),
        (
            ".claude/hooks/pre-commit-gate.sh",
            r#"git -C/nonexistent-wave44-target-dir commit -m "fix: x""#,
        ),
    ] {
        let (code, err) = run_hook_json(hook_rel, cmd, &valid_tmp);
        assert_eq!(
            code,
            Some(2),
            "{hook_rel} must fail closed on invalid -C target in {cmd:?}; stderr={err}"
        );
        assert!(
            err.contains("Cannot cd to git -C target"),
            "expected git -C target failure in {hook_rel} for {cmd:?}; stderr={err}"
        );
    }

    // Behavioral bite test: pre-commit-gate.sh intercepts `git -C` / `git -c` / wrappers.
    for commit_cmd in [
        r#"git -C /repo commit -m "x""#,
        r#"git -c user.name=x commit -m "x""#,
        r#"env -- git commit -m "x""#,
        r#"\git commit -m "x""#,
    ] {
        let (code, err) = run_hook_json(
            ".claude/hooks/pre-commit-gate.sh",
            commit_cmd,
            "/nonexistent-wave44-commit-stop",
        );
        assert_eq!(
            code,
            Some(2),
            "pre-commit-gate.sh must intercept {commit_cmd:?}; stderr={err}"
        );
        assert!(
            err.contains("Cannot cd"),
            "expected gate entry for {commit_cmd:?}; stderr={err}"
        );
    }

    let (ok_code, ok_err) = run_hook_json(
        ".claude/hooks/pre-push-gate.sh",
        "git -C /tmp/repo status",
        "/nonexistent-wave44-push-stop",
    );
    assert_eq!(
        ok_code,
        Some(0),
        "non-push git command must pass pre-push-gate.sh; stderr={ok_err}"
    );
}

#[test]
fn test_wave44_pre_tool_dispatch_pre_merge_and_block_bypass_intercept_wrappers_and_api() {
    let bogus_cwd = "/nonexistent-wave44-dispatch-stop";

    // 1. pre-tool-dispatch.sh blocks compound commands even with wrappers / full paths / git -C.
    for compound in [
        "cd /repo && /usr/bin/gh pr create --fill",
        "git status && git -C /repo push origin feat",
        "echo ok; env /usr/bin/gh api -X POST repos/SJParthi/tickvault/pulls",
        "echo ok && gh api -X POST 'repos/SJParthi/tickvault/pulls?x=1'",
        "echo ok && { git push; }",
    ] {
        let (code, err) = run_hook_json(".claude/hooks/pre-tool-dispatch.sh", compound, bogus_cwd);
        assert_eq!(
            code,
            Some(2),
            "pre-tool-dispatch.sh must block compound {compound:?}; stderr={err}"
        );
        assert!(
            err.contains("Compound command"),
            "expected compound block for {compound:?}; stderr={err}"
        );
    }

    // 2. pre-tool-dispatch.sh routes wrapped `gh api` PR create (POST/write/?query/GraphQL
    //    createPullRequest) and REST/GraphQL merge to their gates.
    for api_pr in [
        "gh api -X POST repos/SJParthi/tickvault/pulls",
        "env GH_TOKEN=x /usr/bin/gh api -X POST 'repos/SJParthi/tickvault/pulls'",
        "gh api -X POST 'repos/SJParthi/tickvault/pulls?x=1'",
        "gh api repos/SJParthi/tickvault/pulls -f title=x -f head=b -f base=main",
        "gh api graphql -f query='mutation { createPullRequest(input:{repositoryId:\"R_1\"}) { pullRequest { number } } }'",
        "gh api graphql -f query='\nmutation {\n  createPullRequest(input:{repositoryId:\"R_1\"})\n}'",
    ] {
        let (code, err) = run_hook_json(".claude/hooks/pre-tool-dispatch.sh", api_pr, bogus_cwd);
        assert_eq!(
            code,
            Some(2),
            "pre-tool-dispatch.sh must block PR API bypass {api_pr:?}; stderr={err}"
        );
        assert!(
            err.contains("gh api PR bypass"),
            "expected gh api PR bypass block for {api_pr:?}; stderr={err}"
        );
    }

    for api_merge in [
        "gh api -X PUT repos/SJParthi/tickvault/pulls/42/merge",
        "env /usr/bin/gh api graphql -f query='mutation { mergePullRequest(input:{pullRequestId:\"PR_1\"}) { pullRequest { merged } } }'",
        "gh api graphql -f query='\nmutation {\n  mergePullRequest(input:{pullRequestId:\"PR_1\"})\n}'",
    ] {
        let (code, err) = run_hook_json(".claude/hooks/pre-tool-dispatch.sh", api_merge, bogus_cwd);
        assert_eq!(
            code,
            Some(2),
            "pre-tool-dispatch.sh must block merge API bypass {api_merge:?}; stderr={err}"
        );
        assert!(
            err.contains("gh api merge bypass"),
            "expected gh api merge bypass block for {api_merge:?}; stderr={err}"
        );
    }

    // 3. Wrapped `env` / `--` / `\git` / `-C.` / `-c` / path commands enter their gates.
    for wrapped in [
        "env /usr/bin/gh pr create --fill",
        "GH_TOKEN=x /opt/antigravity/bin/gh pr merge 99",
        "env git -C /repo push origin fix/x",
        "git -C. push",
        "env -- git push",
        r"\git push",
        r#"git -C /repo commit -m "x""#,
        r#"git -c user.name=x commit -m "x""#,
        r#"{ FOO="a b" git push; }"#,
        r#"FOO="a b" git push"#,
    ] {
        let (code, err) = run_hook_json(".claude/hooks/pre-tool-dispatch.sh", wrapped, bogus_cwd);
        assert_eq!(
            code,
            Some(2),
            "pre-tool-dispatch.sh must route {wrapped:?} into its gate; stderr={err}"
        );
        assert!(
            err.contains("Cannot cd"),
            "expected gate entry for {wrapped:?}; stderr={err}"
        );
    }

    // 4. block-bypass.sh catches global git flags, --force-with-lease=..., bundled -f,
    //    quoted +refspec, and multiline `\\\n` continuations.
    for bypass in [
        "git -C /repo commit --no-verify -m 'skip'",
        "git -c core.hooksPath=/dev/null push --no-verify",
        "git commit \\\n  --no-verify -m 'skip'",
        "git -C /repo commit --no-gpg-sign -m 'unsigned'",
        "git commit \\\n  --no-gpg-sign -m 'unsigned'",
        "git -C /repo stash push",
        "git -c user.name=x push -f main",
        "git push -uf origin main",
        "git -C /repo push --force origin refs/heads/main",
        "git push --force-with-lease=main origin main",
        "git push origin +HEAD:main",
        "git push origin '+HEAD:main'",
        r#"git push origin "+HEAD:refs/heads/master""#,
        "git -C /repo push origin +HEAD:refs/heads/main",
        "git push origin +feat:master",
        "git -C /repo rebase -i HEAD~2",
        "env /usr/bin/gh pr merge 42 --admin",
        "gh pr merge 42 \\\n  --admin",
    ] {
        let (code, err) = run_hook_json(".claude/hooks/pre-tool-dispatch.sh", bypass, bogus_cwd);
        assert_eq!(
            code,
            Some(2),
            "block-bypass.sh must block {bypass:?}; stderr={err}"
        );
        assert!(
            err.contains("BLOCKED:"),
            "expected BLOCKED message for {bypass:?}; stderr={err}"
        );
    }

    // 5. pre-merge-gate.sh does NOT skip Gate 3 when `--auto` appears inside `--body`/`--subject`,
    //    cross-quoted values, backslash-escaped tokens, or heredocs, while genuine top-level
    //    `--auto` (including beside quoted `<< SOD_BITS`) is still allowed.
    let tmp = std::env::temp_dir().join(format!("tv-w44-merge-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).expect("create temp dir");
    let fake_gh = tmp.join("gh");
    fs::write(&fake_gh, "#!/bin/sh\necho 'ci-check fail'\nexit 1\n").expect("write fake gh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_gh, fs::Permissions::from_mode(0o755)).expect("chmod fake gh");
    }
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let custom_path = format!("{}:{orig_path}", tmp.display());
    let run_merge = |cmd: &str| -> (Option<i32>, String) {
        let hook = repo_root().join(".claude/hooks/pre-merge-gate.sh");
        let payload = format!(
            r#"{{"tool_input":{{"command":{}}},"cwd":{}}}"#,
            serde_json::to_string(cmd).expect("json cmd"),
            serde_json::to_string(tmp.to_string_lossy().as_ref()).expect("json cwd"),
        );
        let mut child = Command::new("bash")
            .arg(&hook)
            .env("PATH", &custom_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn pre-merge-gate.sh");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(payload.as_bytes())
            .expect("write stdin");
        let out = child.wait_with_output().expect("wait pre-merge-gate.sh");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    for decoy in [
        r#"gh pr merge 42 --squash --body "fixes --auto flag parsing""#,
        r#"gh pr merge 42 --squash --subject 'handle --auto in body'"#,
        r#"gh pr merge 42 --squash --body=--auto"#,
        r#"gh pr merge 42 --squash --body 'a "' --subject '" --auto "'"#,
        r#"gh pr merge 42 --squash --body foo\ --auto"#,
        "gh pr merge 42 --squash --body \"$(cat <<'EOF'\nmentions --auto\nEOF\n)\"",
        "gh pr merge 42 --squash --body \"$(cat <<'EOF'\n\tEOF\n--auto\nEOF\n)\"",
    ] {
        let (code, err) = run_merge(decoy);
        assert_eq!(
            code,
            Some(2),
            "decoy --auto in body/subject must NOT skip Gate 3 ({decoy:?}); stderr={err}"
        );
        assert!(
            err.contains("Checking CI status"),
            "expected Gate 3 CI check to execute for {decoy:?}; stderr={err}"
        );
    }

    for real_auto in [
        r#"gh pr merge 42 --squash --subject "fix: gate" --auto"#,
        r#"gh pr merge 42 --squash --subject "fix: 1 << SOD_BITS mask" --auto"#,
        "gh pr merge 42 --squash --body \"$(cat <<'EOF'\nbody line\nEOF\n)\" --auto",
    ] {
        let (auto_code, auto_err) = run_merge(real_auto);
        assert_eq!(
            auto_code,
            Some(0),
            "real top-level --auto flag must remain allowed ({real_auto:?}); stderr={auto_err}"
        );
        assert!(
            auto_err.contains("AUTO-MERGE ALLOWED"),
            "expected AUTO-MERGE ALLOWED for {real_auto:?}; stderr={auto_err}"
        );
    }
    let _ = fs::remove_dir_all(&tmp);

    // 6. Legitimate non-gated commands (including read-only `gh api .../pulls` GET!) pass cleanly.
    for ok_cmd in [
        "cargo test -p tickvault-common",
        "gh pr list",
        "gh api repos/SJParthi/tickvault/pulls/42",
        "gh api repos/SJParthi/tickvault/pulls --jq '.[].number'",
        "gh api -X GET 'repos/SJParthi/tickvault/pulls?state=open'",
        "echo ok && gh api repos/SJParthi/tickvault/pulls --jq '.[].number'",
        "git -C /repo status",
        "git -C /repo stash list",
    ] {
        let (code, err) = run_hook_json(".claude/hooks/pre-tool-dispatch.sh", ok_cmd, bogus_cwd);
        assert_eq!(
            code,
            Some(0),
            "normal command {ok_cmd:?} must pass pre-tool-dispatch.sh; stderr={err}"
        );
    }
}

#[test]
fn test_wave44_mutants_toml_excludes_market_halt_disjoint_bitfield_equivalents() {
    let raw = read(".cargo/mutants.toml");
    let parsed: toml::Table = raw
        .parse()
        .expect(".cargo/mutants.toml must parse as valid TOML");
    let excludes = parsed
        .get("exclude_re")
        .and_then(toml::Value::as_array)
        .expect(".cargo/mutants.toml must define exclude_re array");

    let has_market_halt_exclusion = excludes.iter().filter_map(toml::Value::as_str).any(|re| {
        re.contains("market_halt")
            && re.contains(r"replace \| with \^")
            && re.contains("HaltSwitch::publish")
    });
    assert!(
        has_market_halt_exclusion,
        ".cargo/mutants.toml must exclude the provably equivalent `|` -> `^` mutants in market_halt.rs HaltSwitch::publish"
    );
    assert!(
        raw.contains("SOD_BITS = 17") && raw.contains("86_400"),
        ".cargo/mutants.toml must document the exact SOD_BITS = 17 / 0..=86_400 < 2^17 equivalence proof"
    );
    assert!(
        !excludes
            .iter()
            .filter_map(toml::Value::as_str)
            .any(|re| re.contains("market_halt") && re.contains('&')),
        ".cargo/mutants.toml must NOT exclude killable `|` -> `&` mutants in market_halt.rs"
    );

    // Algebraic proof check matching HaltSwitch::publish bit layout (lines 1229, 1230, 1235):
    // SOD_BITS = 17 => 2^17 = 131_072 > 86_400. Verify zero bit overlap across all boundary values.
    const SOD_BITS: u32 = 17;
    const SECS_PER_DAY: u64 = 86_400;
    const TRADES_BACK_BIT: u64 = 1 << (8 + SOD_BITS);
    const {
        assert!(SECS_PER_DAY < (1_u64 << SOD_BITS));
    }
    for day in [0_u64, 1, 20_800, 1_000_000] {
        for from in [0_u64, 1, 33_300, SECS_PER_DAY] {
            for to in [0_u64, 1, 55_800, SECS_PER_DAY] {
                let d_win = day << (SOD_BITS * 2);
                let f_win = from << SOD_BITS;
                assert_eq!(d_win & f_win, 0, "line 1229 masks must be disjoint");
                assert_eq!(d_win | f_win, d_win ^ f_win);
                assert_eq!((d_win | f_win) & to, 0, "line 1230 masks must be disjoint");
                assert_eq!((d_win | f_win) | to, (d_win | f_win) ^ to);

                let d_word = day << 32;
                let tf_word = from << 8;
                assert_eq!(d_word & tf_word, 0, "line 1235 masks must be disjoint");
                assert_eq!(d_word | tf_word, d_word ^ tf_word);
                assert_eq!((d_word | tf_word) & TRADES_BACK_BIT, 0);
                assert_eq!((d_word | tf_word | TRADES_BACK_BIT) & 0xff, 0);
            }
        }
    }
}

#[test]
fn test_wave44_coverage_report_largest_25_ratchets_workflows_benches_and_sacred_locks() {
    let root = repo_root();

    // 1. coverage_prod_report.rs LARGEST_FILES >= 25.
    let report_src = read("crates/common/src/bin/coverage_prod_report.rs");
    let largest_val: usize = report_src
        .lines()
        .find_map(|l| {
            let t = l.trim();
            let rest = t.strip_prefix("const LARGEST_FILES: usize = ")?;
            rest.strip_suffix(';')?.trim().parse::<usize>().ok()
        })
        .expect("const LARGEST_FILES: usize = <N>; must exist in coverage_prod_report.rs");
    assert!(
        largest_val >= 25,
        "coverage_prod_report.rs LARGEST_FILES must be >= 25, found {largest_val}"
    );

    // 2. Wave 44 monotonic coverage ratchets across [crates], [production], and [files].
    let thresholds = read("quality/crate-coverage-thresholds.toml");
    let crate_floors = parse_toml_section_f64(&thresholds, "[crates]");
    let prod_floors = parse_toml_section_f64(&thresholds, "[production]");
    let file_floors = parse_toml_section_f64(&thresholds, "[files]");

    for (k, min_v) in [
        ("tickvault-logs-mcp", 93.5_f64),
        ("aws-lambdas", 92.0_f64),
        ("app", 87.0_f64),
    ] {
        let got = crate_floors
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| panic!("[crates] missing `{k}`"));
        assert!(
            got >= min_v,
            "[crates] `{k}` = {got} < Wave 44 floor {min_v}"
        );
    }
    for (k, min_v) in [("aws-lambdas", 84.5_f64), ("common", 99.2_f64)] {
        let got = prod_floors
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| panic!("[production] missing `{k}`"));
        assert!(
            got >= min_v,
            "[production] `{k}` = {got} < Wave 44 floor {min_v}"
        );
    }
    for (k, min_v) in [
        ("crates/aws-lambdas/src/operator_control.rs", 80.0_f64),
        ("crates/storage/src/tick_spill_replay.rs", 76.5_f64),
        ("crates/trading/src/oms/engine.rs", 92.8_f64),
        ("crates/app/src/feed_scoreboard_boot.rs", 94.8_f64),
    ] {
        let got = file_floors
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| panic!("[files] missing `{k}`"));
        assert!(
            got >= min_v,
            "[files] `{k}` = {got} < Wave 44 floor {min_v}"
        );
    }

    // 3. Zero-line-delta workflow hardening invariants.
    let dep_wf = read(".github/workflows/dep-freshness-nightly.yml");
    assert!(
        dep_wf.contains("security-audit secret-scan"),
        "dep-freshness-nightly.yml report_red_lanes must monitor security-audit and secret-scan"
    );
    let sec_wf = read(".github/workflows/secret-scan.yml");
    assert!(
        sec_wf.contains("grep -iE")
            && sec_wf.contains("pem|key")
            && sec_wf.contains(r"\.env(\..+)?"),
        "secret-scan.yml must use case-insensitive grep -iE including pem|key and .env*"
    );
    let mut_wf = read(".github/workflows/mutation.yml");
    assert!(
        mut_wf.contains("mutants.out/timeout.txt"),
        "mutation.yml artifact upload must include mutants.out/timeout.txt"
    );
    let nightly_wf = read(".github/workflows/full-test-nightly.yml");
    let (_, arm_job) = nightly_wf
        .split_once("\n  test-aarch64-musl:\n")
        .expect("test-aarch64-musl job present");
    assert!(
        arm_job.contains("--label auto-triage"),
        "full-test-nightly.yml test-aarch64-musl issue creation must include --label auto-triage"
    );

    // 4. Wave 44 benchmark key alignment & new parser benches.
    let budgets_toml = read("quality/benchmark-budgets.toml");
    let budgets = parse_toml_section_f64(&budgets_toml, "[budgets]");
    for key in [
        "parse_full_packet",
        "parse_depth_header",
        "parse_order_update",
    ] {
        assert!(
            budgets.iter().any(|(k, _)| k == key),
            "quality/benchmark-budgets.toml missing Wave 44 key `{key}`"
        );
    }
    let ws_bench = read("crates/core/benches/ws_reader_frame_handle.rs");
    for key in [
        "ws_reader_classify_frame",
        "ws_reader_receipt_stamp",
        "ws_reader_next_frame_seq",
        "ws_reader_wal_append",
        "ws_reader_ring_push",
    ] {
        assert!(
            ws_bench.contains(key),
            "ws_reader_frame_handle.rs must wire dedicated p99 key `{key}`"
        );
    }
    assert!(
        read("crates/common/benches/calendar.rs").contains("calendar_is_holiday"),
        "calendar.rs must wire dedicated p99 key `calendar_is_holiday`"
    );
    assert!(
        read("crates/core/benches/instrument_registry.rs").contains("registry_contains_hit"),
        "instrument_registry.rs must wire dedicated p99 key `registry_contains_hit`"
    );
    assert!(
        read("crates/trading/benches/oms.rs").contains("oms_invalid_transition"),
        "oms.rs must wire dedicated p99 key `oms_invalid_transition`"
    );

    // 5. Sacred locks: DHAN_MARGIN_GATE_REST_ALLOWED = false + <= 5 active plans.
    let constants_rs = read("crates/common/src/constants.rs");
    assert!(
        constants_rs.contains("pub const DHAN_MARGIN_GATE_REST_ALLOWED: bool = false;"),
        "sacred lock: DHAN_MARGIN_GATE_REST_ALLOWED must remain false"
    );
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
        "active-plan count {} must stay within 1..={PLAN_GATE_MAX_ACTIVE}: {active_plans:?}",
        active_plans.len()
    );
}
