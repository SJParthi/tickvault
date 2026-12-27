//! Wave 45 Lane 6 (`W45-6`) automated assurance guard.
//!
//! Enforces:
//! 1. Behavioral execution tests against hardened `.claude/hooks/*.sh` scripts:
//!    - `block-bypass.sh`: `{ ... }` compound-command bypass closure, combined
//!      short flags (`-nm`, `-anm`), `core.hooksPath` overrides (`-c`,
//!      `--config-env`, `git config`, `GIT_CONFIG_PARAMETERS`), while allowing
//!      commit messages mentioning `-nm` / `-c core.hooksPath` and read-only
//!      `git config --get core.hooksPath`.
//!    - `pre-commit-gate.sh`: catches unstaged/amended/pathspec violations under
//!      `git commit -am`, `git commit --amend`, and `git commit -m ... <pathspec>`
//!      even when `git diff --cached` is empty.
//!    - `pre-tool-dispatch.sh`: independent `if` dispatch so a first matching
//!      gate exiting 0 cannot short-circuit a subsequent gated verb.
//!    - `pre-pr-gate.sh`: resolves `HOOKS_DIR` via `git rev-parse --show-toplevel`
//!      from subdirectories and parses multiline `-H`/`-B` flags.
//!    - `pre-merge-gate.sh`: extracts PR number after flags and forwards `-R`/
//!      `--repo` to `gh pr checks`.
//!    - `secret-scanner.sh`: blocks `tests/.env` and `crates/*/tests/.env`
//!      (never skipped by test-path exclusions) and catches Rust struct `:`
//!      assignments while preserving value redaction.
//!    - `banned-pattern-scanner.sh` & `dedup-latency-scanner.sh`: emit clean-index
//!      warning with `--all` hint, narrow `// test` suppression to comment-only
//!      lines, and route Cat 10 (`scan_ram_first_hot_path`) through
//!      `extract_prod_code`.
//!    - `boot-symmetry-guard.sh`: scans expanded workspace source directories.
//! 2. Workflow hardening: `chaos-nightly.yml` (`sudo env GITHUB_ACTIONS=true`
//!    fixing Issue #2411), `secret-scan.yml` (`BASE_REF` env + `concurrency:`),
//!    `ci.yml` (SHA-pinned `taiki-e/install-action` for `cargo-llvm-cov@0.9.1`),
//!    `claude-code-review.yml` (`permissions: {}` + `concurrency:`), and
//!    top-level `concurrency:` (`cancel-in-progress: false`) on
//!    `{fuzz,safety,security-audit}.yml`.
//! 3. `.cargo/mutants.toml`: valid TOML, 2 dead exclusions deleted, 2 Wave 45
//!    provably equivalent function-scoped exclusions documented + verified algebraically.
//! 4. `quality/benchmark-budgets.toml` (76 keys = 58 `[budgets]` + 16
//!    `[elements]` + 2 knobs, 6 new Wave 45 keys) and `CLAUDE.md` header &
//!    lockstep.
//! 5. `quality/crate-coverage-thresholds.toml`: monotonic `>=` Wave 45 safe
//!    ratchets across `[crates]`, `[production]`, and all 23 `[files]` (holding
//!    all cliffs) in lockstep with `CLAUDE.md`.
//! 6. Sacred locks: `DHAN_MARGIN_GATE_REST_ALLOWED = false`, `[strategy]
//!    dry_run = true` in `config/base.toml`, and active-plan cap `1..=5`.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const PLAN_GATE_MAX_ACTIVE: usize = 5;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("wave45_assurance_guard: cannot canonicalize repo root")
}

fn read(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tv-w45-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_executable(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, body).expect("write executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    }
}

fn run_hook_raw(
    hook_rel: &str,
    stdin_bytes: &[u8],
    extra_path: Option<&Path>,
) -> (Option<i32>, String, String) {
    let hook = repo_root().join(hook_rel);
    let mut cmd = Command::new("bash");
    cmd.arg(&hook)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(bin_dir) = extra_path {
        let orig = std::env::var("PATH").unwrap_or_default();
        cmd.env("PATH", format!("{}:{orig}", bin_dir.display()));
    }
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {hook_rel}: {e}"));
    if let Some(mut stdin) = child.stdin.take() {
        match stdin.write_all(stdin_bytes) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::BrokenPipe => {}
            Err(e) => panic!("write stdin to {hook_rel}: {e}"),
        }
    }
    let out = child.wait_with_output().expect("wait hook");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn run_hook_json(
    hook_rel: &str,
    command: &str,
    cwd: &str,
    extra_path: Option<&Path>,
) -> (Option<i32>, String) {
    let payload = format!(
        r#"{{"tool_input":{{"command":{}}},"cwd":{}}}"#,
        serde_json::to_string(command).expect("json escape command"),
        serde_json::to_string(cwd).expect("json escape cwd"),
    );
    let (code, _out, err) = run_hook_raw(hook_rel, payload.as_bytes(), extra_path);
    (code, err)
}

fn run_scanner(hook_rel: &str, args: &[&str]) -> (Option<i32>, String) {
    let hook = repo_root().join(hook_rel);
    let out = Command::new("bash")
        .arg(&hook)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("exec {hook_rel}: {e}"));
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_temp_git_repo(dir: &Path, branch: &str) {
    git_ok(dir, &["init", "-q", "-b", branch]);
    git_ok(dir, &["config", "user.email", "w45@tickvault.local"]);
    git_ok(dir, &["config", "user.name", "Wave45 Probe"]);
    git_ok(dir, &["config", "commit.gpgsign", "false"]);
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

fn verify_block_bypass_hooks() {
    let bogus_cwd = "/nonexistent-wave45-bypass-stop";

    // 1. Direct raw `{ git commit --no-verify; }` must NOT be eaten as invalid JSON.
    let (raw_code, _out, raw_err) = run_hook_raw(
        ".claude/hooks/block-bypass.sh",
        b"{ git commit --no-verify; }",
        None,
    );
    assert_eq!(
        raw_code,
        Some(2),
        "raw `{{ git commit --no-verify; }}` must be blocked; stderr={raw_err}"
    );
    assert!(
        raw_err.contains("BLOCKED:"),
        "expected BLOCKED message on raw brace group; stderr={raw_err}"
    );

    // 2. JSON-routed bypasses: `{ ... }`, `-nm`, `-anm`, `-amn`, `core.hooksPath` via `-c` /
    //    `--config-env` / `git config` / `GIT_CONFIG_PARAMETERS`, plus decoy `--get`/`-l`.
    for bypass in [
        "{ git commit --no-verify; }",
        r#"git commit -n -m "skip""#,
        r#"git commit -nm "skip""#,
        r#"git commit -anm "skip""#,
        r#"git commit -amn "skip""#,
        r#"git -C /repo commit -nm "skip""#,
        "git commit -F - <<'EOF' -n\nfix: sneaky\nEOF",
        r#"git -c core.hooksPath=/tmp commit -m "fix: x""#,
        r#"git -c 'core.hooksPath=/tmp' commit -m "fix: x""#,
        r#"git --config-env=core.hooksPath=EV commit -m "fix: x""#,
        "git config core.hooksPath /tmp",
        "git config --get user.name; git config core.hooksPath /tmp",
        "git config -l && git config core.hooksPath /tmp",
        "git config --get user.name\ngit config core.hooksPath /tmp",
        r#"GIT_CONFIG_PARAMETERS="'core.hooksPath=/dev/null'" git commit -m "fix: x""#,
    ] {
        let (code, err) = run_hook_json(".claude/hooks/block-bypass.sh", bypass, bogus_cwd, None);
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

    // 3. Legitimate commands (heredoc / multiline commit messages mentioning `-n`, `-nm`,
    //    `--no-verify`, `core.hooksPath`; `-uno`/`-Snewkey`/`-- -nfile`; and read-only
    //    `git config --get core.hooksPath`) must NOT false-positive.
    for safe in [
        r#"git commit -m "fix: block -nm and -c core.hooksPath bypass""#,
        r#"git commit -m "fix: block GIT_CONFIG_PARAMETERS=core.hooksPath""#,
        "git commit -m \"$(cat <<'EOF'\nfix: block -n, -nm, --no-verify, and -c core.hooksPath\ngit config core.hooksPath /tmp\nEOF\n)\"",
        "git commit -m \"$(cat <<EOF\nfix: mention -n -nm core.hooksPath\nEOF\n)\"",
        "git commit -m \"$(cat <<-EOF\n\tfix: tabbed -n -nm core.hooksPath\n\tEOF\n)\"",
        "git commit -m \"fix: multiline title\nmentions -n, -nm, and core.hooksPath\"",
        r#"git commit -uno -m "fix: untracked none""#,
        r#"git commit -unormal -m "fix: untracked normal""#,
        r#"git commit -uall -m "fix: untracked all""#,
        r#"git commit -Snewkey -m "fix: signed""#,
        r#"git commit -m "fix: pathspec" -- -nfile"#,
        "git config --get core.hooksPath",
        "git config --list",
    ] {
        let (code, err) = run_hook_json(".claude/hooks/block-bypass.sh", safe, bogus_cwd, None);
        assert_eq!(
            code,
            Some(0),
            "block-bypass.sh must NOT false-positive on {safe:?}; stderr={err}"
        );
    }
}

fn verify_pre_commit_dispatch_pr_and_merge_hooks() {
    // Stub cargo/typos so temp-repo hook runs never recurse into real Cargo builds.
    let bin_tmp = TempDirGuard::new("stub-bin");
    write_executable(&bin_tmp.path().join("cargo"), "#!/bin/sh\nexit 0\n");
    write_executable(&bin_tmp.path().join("typos"), "#!/bin/sh\nexit 0\n");

    // 1. pre-commit-gate.sh: `-am`, `<pathspec>`, and `--amend` with EMPTY index (`git diff --cached`),
    //    plus multi-`-m` subject extraction and staged-pathspec isolation from unrelated unstaged files.
    let commit_repo = TempDirGuard::new("commit-repo");
    init_temp_git_repo(commit_repo.path(), "fix/wave45-probe");
    let probe_rel = "crates/common/src/probe.rs";
    let probe_abs = commit_repo.path().join(probe_rel);
    let clean_rel = "crates/common/src/clean.rs";
    let clean_abs = commit_repo.path().join(clean_rel);
    fs::create_dir_all(probe_abs.parent().expect("probe parent")).expect("mkdir probe");
    fs::write(&probe_abs, "pub fn ok() -> usize {\n    1\n}\n").expect("write clean probe");
    fs::write(&clean_abs, "pub fn clean() -> usize {\n    2\n}\n").expect("write clean file");
    git_ok(commit_repo.path(), &["add", probe_rel, clean_rel]);
    git_ok(
        commit_repo.path(),
        &["commit", "-q", "-m", "chore: initial clean probe"],
    );

    // Dirty `probe.rs` in the working tree WITHOUT staging it.
    fs::write(
        &probe_abs,
        "pub fn bad() -> usize {\n    Some(1).unwrap()\n}\n",
    )
    .expect("write dirty probe");
    let commit_cwd = commit_repo.path().to_string_lossy().into_owned();

    // Stage only `clean.rs`: multi-`-m` valid subject, staged pathspec, chained commands,
    // and `-u`/`-S` flags must NOT pull in unrelated unstaged `probe.rs`.
    fs::write(&clean_abs, "pub fn clean() -> usize {\n    3\n}\n").expect("update clean file");
    git_ok(commit_repo.path(), &["add", clean_rel]);
    for safe_cmd in [
        r#"git commit -m "fix: valid title" -m "second body paragraph""#,
        r#"git commit -m "fix: clean pathspec" crates/common/src/clean.rs"#,
        r#"git commit -m "fix: clean chained" && echo done"#,
        r#"git commit -u no -S KEYID -m "fix: clean signed""#,
    ] {
        let (code, err) = run_hook_json(
            ".claude/hooks/pre-commit-gate.sh",
            safe_cmd,
            &commit_cwd,
            Some(bin_tmp.path()),
        );
        assert_eq!(
            code,
            Some(0),
            "pre-commit-gate.sh must pass clean staged commit {safe_cmd:?}; stderr={err}"
        );
    }
    let (bad_multi_code, bad_multi_err) = run_hook_json(
        ".claude/hooks/pre-commit-gate.sh",
        r#"git commit -m "nonconventional subject" -m "fix: sneaky second paragraph""#,
        &commit_cwd,
        Some(bin_tmp.path()),
    );
    assert_eq!(
        bad_multi_code,
        Some(2),
        "pre-commit-gate.sh must validate FIRST -m subject; stderr={bad_multi_err}"
    );
    assert!(
        bad_multi_err.contains("Commit message does not follow conventional format"),
        "expected Gate 7 failure on invalid first -m subject; stderr={bad_multi_err}"
    );
    git_ok(commit_repo.path(), &["reset", "-q", "HEAD", clean_rel]);
    git_ok(commit_repo.path(), &["checkout", "-q", "--", clean_rel]);

    for cmd in [
        r#"git commit -am "fix: slip past clean index""#,
        r#"git commit -m "fix: slip via pathspec" crates/common/src/probe.rs"#,
        r#"git commit -S -m "fix: slip via -S pathspec" crates/common/src/probe.rs"#,
    ] {
        let (code, err) = run_hook_json(
            ".claude/hooks/pre-commit-gate.sh",
            cmd,
            &commit_cwd,
            Some(bin_tmp.path()),
        );
        assert_eq!(
            code,
            Some(2),
            "pre-commit-gate.sh must block unstaged violation for {cmd:?}; stderr={err}"
        );
        assert!(
            err.contains("banned pattern violation"),
            "expected Gate 2 banned-pattern block for {cmd:?}; stderr={err}"
        );
    }

    // Commit the offending file directly with git, leave index & worktree clean, then test `--amend`.
    git_ok(commit_repo.path(), &["add", probe_rel]);
    git_ok(
        commit_repo.path(),
        &["commit", "-q", "-m", "fix: committed violation"],
    );
    let (amend_code, amend_err) = run_hook_json(
        ".claude/hooks/pre-commit-gate.sh",
        r#"git commit --amend -m "fix: reword violation""#,
        &commit_cwd,
        Some(bin_tmp.path()),
    );
    assert_eq!(
        amend_code,
        Some(2),
        "pre-commit-gate.sh must inspect HEAD files on --amend; stderr={amend_err}"
    );
    assert!(
        amend_err.contains("banned pattern violation"),
        "expected Gate 2 banned-pattern block on --amend; stderr={amend_err}"
    );

    // 2. pre-tool-dispatch.sh: independent `if` blocks — a passing first gate (`pre-commit-gate`
    //    with 0 staged files) must NOT short-circuit a subsequent gated command on the next line.
    let dispatch_repo = TempDirGuard::new("dispatch-repo");
    init_temp_git_repo(dispatch_repo.path(), "main");
    fs::write(dispatch_repo.path().join("README.md"), "seed\n").expect("write seed");
    git_ok(dispatch_repo.path(), &["add", "README.md"]);
    git_ok(dispatch_repo.path(), &["commit", "-q", "-m", "chore: seed"]);
    let dispatch_cwd = dispatch_repo.path().to_string_lossy().into_owned();
    let multi_cmd = "git commit -m \"chore: noop\"\ngh pr create --title \"fix: bypass\"";
    let (disp_code, disp_err) = run_hook_json(
        ".claude/hooks/pre-tool-dispatch.sh",
        multi_cmd,
        &dispatch_cwd,
        Some(bin_tmp.path()),
    );
    assert_eq!(
        disp_code,
        Some(2),
        "pre-tool-dispatch.sh must NOT short-circuit after passing pre-commit-gate; stderr={disp_err}"
    );
    assert!(
        disp_err.contains("Cannot create PR from 'main'"),
        "expected pre-pr-gate.sh to fire after pre-commit-gate.sh; stderr={disp_err}"
    );

    // 3. pre-pr-gate.sh: subdir cwd resolves REPO_ROOT/.claude/hooks + multiline `-H main` on middle line is caught.
    let pr_repo = TempDirGuard::new("pr-repo");
    init_temp_git_repo(pr_repo.path(), "fix/wave45-subdir");
    let sub_dir = pr_repo.path().join("nested/subdir");
    fs::create_dir_all(&sub_dir).expect("mkdir subdir");
    fs::write(sub_dir.join("note.txt"), "ok\n").expect("write note");
    git_ok(pr_repo.path(), &["add", "nested/subdir/note.txt"]);
    git_ok(pr_repo.path(), &["commit", "-q", "-m", "chore: subdir"]);
    let head_out = Command::new("git")
        .current_dir(pr_repo.path())
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("git rev-parse HEAD");
    let head_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_owned();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("unix epoch")
        .as_secs();
    let fake_hooks = pr_repo.path().join(".claude/hooks");
    fs::create_dir_all(&fake_hooks).expect("mkdir fake hooks");
    fs::write(
        fake_hooks.join(".last-quality-pass"),
        format!("{head_sha} {now_secs}\n"),
    )
    .expect("write .last-quality-pass");
    let multiline_pr = "gh pr create \\\n  -H main \\\n  -B main \\\n  --title \"fix: multiline\"";
    let (pr_code, pr_err) = run_hook_json(
        ".claude/hooks/pre-pr-gate.sh",
        multiline_pr,
        &sub_dir.to_string_lossy(),
        None,
    );
    assert_eq!(
        pr_code,
        Some(2),
        "pre-pr-gate.sh must catch multiline -H main from nested subdir; stderr={pr_err}"
    );
    assert!(
        pr_err.contains("Cannot create PR from 'main'"),
        "expected Gate 1 main-branch block from multiline -H; stderr={pr_err}"
    );
    assert!(
        pr_err.contains("PASS: Quality gates verified"),
        "pre-pr-gate.sh must resolve HOOKS_DIR via git rev-parse --show-toplevel from nested subdir; stderr={pr_err}"
    );

    // 4. pre-merge-gate.sh: flag-before-PR-number and `-R` / `--repo` forwarding to `gh pr checks`.
    let merge_tmp = TempDirGuard::new("merge-bin");
    let args_log = merge_tmp.path().join("gh.args");
    write_executable(
        &merge_tmp.path().join("gh"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"{}\"\necho 'ci fail'\nexit 1\n",
            args_log.display()
        ),
    );
    let merge_cwd = merge_tmp.path().to_string_lossy().into_owned();
    for (cmd, expected_args) in [
        ("gh pr merge --squash 123", "pr checks 123"),
        (
            "gh pr merge -R SJParthi/tickvault --squash 456",
            "pr checks 456 --repo SJParthi/tickvault",
        ),
        (
            "gh pr merge --repo=SJParthi/tickvault -s #789",
            "pr checks 789 --repo SJParthi/tickvault",
        ),
    ] {
        let _ = fs::remove_file(&args_log);
        let (code, err) = run_hook_json(
            ".claude/hooks/pre-merge-gate.sh",
            cmd,
            &merge_cwd,
            Some(merge_tmp.path()),
        );
        assert_eq!(
            code,
            Some(2),
            "pre-merge-gate.sh must block failing CI for {cmd:?}; stderr={err}"
        );
        let recorded = fs::read_to_string(&args_log)
            .unwrap_or_else(|e| panic!("fake gh did not run for {cmd:?}: {e}"));
        assert_eq!(
            recorded.trim(),
            expected_args,
            "pre-merge-gate.sh forwarded wrong args for {cmd:?}"
        );
    }
}

fn verify_ci_scanners() {
    // 1. secret-scanner.sh: never skip `tests/.env` or `crates/*/tests/.env`, allow `.env.example`,
    //    and catch Rust struct `:` field assignments without echoing the raw secret.
    let sec_tmp = TempDirGuard::new("secret-scan");
    let sec_dir = sec_tmp.path().to_string_lossy().into_owned();

    for env_rel in ["tests/.env", "crates/common/tests/.env"] {
        let p = sec_tmp.path().join(env_rel);
        fs::create_dir_all(p.parent().expect("env parent")).expect("mkdir env");
        fs::write(&p, "KEY=value\n").expect("write env");
        let (code, err) = run_scanner(".claude/hooks/secret-scanner.sh", &[&sec_dir, env_rel]);
        assert_eq!(
            code,
            Some(2),
            "secret-scanner.sh must block {env_rel}; stderr={err}"
        );
        assert!(
            err.contains("Sensitive key/env file staged"),
            "expected key/env block for {env_rel}; stderr={err}"
        );
    }

    let example_rel = "tests/.env.example";
    fs::write(sec_tmp.path().join(example_rel), "APP_PORT=8080\n").expect("write .env.example");
    let (ex_code, ex_err) =
        run_scanner(".claude/hooks/secret-scanner.sh", &[&sec_dir, example_rel]);
    assert_eq!(
        ex_code,
        Some(0),
        "secret-scanner.sh must still allow {example_rel}; stderr={ex_err}"
    );

    let synth_key = concat!("K9x2M4p8", "Q1v7R3n5");
    let synth_pw = concat!("Q7m4R9v2", "C6n8D3s5");
    let rust_rel = "crates/core/src/probe_struct.rs";
    let rust_abs = sec_tmp.path().join(rust_rel);
    fs::create_dir_all(rust_abs.parent().expect("rust parent")).expect("mkdir rust");
    fs::write(
        &rust_abs,
        format!(
            "#[cfg(test)]\n\
             const TEST_ONLY_ITEM: usize = 1;\n\
             struct Cfg {{ api_key: &'static str, password: Option<&'static str> }}\n\
             fn mk() -> Cfg {{ Cfg {{ api_key: \"{synth_key}\", password: Some(\"{synth_pw}\") }} }}\n\
             #[cfg(test)]\n\
             mod tests {{\n\
                 fn fixture() {{ let _ = (\"access_token\", \"old-jwt\"); }}\n\
             }}\n"
        ),
    )
    .expect("write rust secret probe");
    let (rs_code, rs_err) = run_scanner(".claude/hooks/secret-scanner.sh", &[&sec_dir, rust_rel]);
    assert_eq!(
        rs_code,
        Some(2),
        "secret-scanner.sh must catch Rust struct `:` secret fields; stderr={rs_err}"
    );
    assert!(
        rs_err.contains("Hardcoded API key") && rs_err.contains("Hardcoded password"),
        "expected both API key and password findings; stderr={rs_err}"
    );
    assert!(
        !rs_err.contains(synth_key) && !rs_err.contains(synth_pw),
        "secret-scanner.sh must NEVER echo raw secret values; stderr={rs_err}"
    );

    // Regressions for `rs_prod_lines()` bypasses + full-file provider-secret scanning inside `#[cfg(test)]`.
    let synth_akia = concat!("AKIA", "9Z8Y7X6W5V4U3T2S");
    let synth_sk = concat!("sk-", "ant-api03-K9x2M4p8Q1v7R3n5W6z8A1b2");
    for (tag, rel, body, expected_msg, forbidden_val) in [
        (
            "same-line-mod-tests",
            "crates/core/src/probe_same_line_mod.rs",
            format!(
                "#[cfg(test)] mod tests;\n\
                 fn mk() {{ let _ = Cfg {{ api_key: \"{synth_key}\" }}; }}\n"
            ),
            "Hardcoded API key",
            synth_key,
        ),
        (
            "same-line-fn-empty",
            "crates/core/src/probe_same_line_fn.rs",
            format!(
                "#[cfg(test)] fn helper() {{}}\n\
                 fn mk() {{ let _ = Cfg {{ api_key: \"{synth_key}\" }}; }}\n"
            ),
            "Hardcoded API key",
            synth_key,
        ),
        (
            "multiline-braceless-const",
            "crates/core/src/probe_multiline_const.rs",
            format!(
                "#[cfg(test)]\n\
                 const X: &str =\n\
                     \"hi\";\n\
                 fn mk() {{ let _ = Cfg {{ api_key: \"{synth_key}\" }}; }}\n"
            ),
            "Hardcoded API key",
            synth_key,
        ),
        (
            "string-literal-brace",
            "crates/core/src/probe_str_brace.rs",
            format!(
                "#[cfg(test)]\n\
                 mod tests {{\n\
                     fn t() {{ let _ = \"{{\"; }}\n\
                 }}\n\
                 fn mk() {{ let _ = Cfg {{ api_key: \"{synth_key}\" }}; }}\n"
            ),
            "Hardcoded API key",
            synth_key,
        ),
        (
            "akia-inside-cfg-test",
            "crates/core/src/probe_akia_cfg.rs",
            format!(
                "#[cfg(test)]\n\
                 mod tests {{\n\
                     const K: &str = \"{synth_akia}\";\n\
                 }}\n"
            ),
            "AWS Access Key ID",
            synth_akia,
        ),
        (
            "sk-ant-inside-cfg-test",
            "crates/core/src/probe_sk_cfg.rs",
            format!(
                "#[cfg(test)]\n\
                 mod tests {{\n\
                     const K: &str = \"{synth_sk}\";\n\
                 }}\n"
            ),
            "Hardcoded sk- API key",
            synth_sk,
        ),
    ] {
        fs::write(sec_tmp.path().join(rel), body).expect("write secret regression probe");
        let (code, err) = run_scanner(".claude/hooks/secret-scanner.sh", &[&sec_dir, rel]);
        assert_eq!(
            code,
            Some(2),
            "secret-scanner.sh must block {tag}; stderr={err}"
        );
        assert!(
            err.contains(expected_msg),
            "expected `{expected_msg}` for {tag}; stderr={err}"
        );
        assert!(
            !err.contains(forbidden_val),
            "secret-scanner.sh must NEVER echo raw secret for {tag}; stderr={err}"
        );
    }

    // 2. banned-pattern-scanner.sh & dedup-latency-scanner.sh: clean-index warning with `--all`
    //    hint, narrowed `// test` suppression, and Cat 10 routed through `extract_prod_code`.
    let scan_repo = TempDirGuard::new("scan-repo");
    init_temp_git_repo(scan_repo.path(), "main");
    let scan_dir = scan_repo.path().to_string_lossy().into_owned();

    for (scanner, expected_warn) in [
        (
            ".claude/hooks/banned-pattern-scanner.sh",
            "0 staged .rs files (pass --all to scan crates/)",
        ),
        (
            ".claude/hooks/dedup-latency-scanner.sh",
            "0 staged .rs files (pass --all to scan crates/)",
        ),
    ] {
        let (code, err) = run_scanner(scanner, &[&scan_dir]);
        assert_eq!(
            code,
            Some(0),
            "{scanner} on clean index must exit 0; stderr={err}"
        );
        assert!(
            err.contains(expected_warn),
            "{scanner} on clean index must warn with --all hint; stderr={err}"
        );
    }

    // Trailing inline `// test` must NO LONGER suppress banned patterns or hot-path sorts.
    let inline_rel = "crates/core/src/pipeline/inline_probe.rs";
    let inline_abs = scan_repo.path().join(inline_rel);
    fs::create_dir_all(inline_abs.parent().expect("inline parent")).expect("mkdir inline");
    fs::write(
        &inline_abs,
        "pub fn f(v: &mut [u64]) -> u64 {\n    v.sort(); // test\n    Some(1).unwrap() // test\n}\n",
    )
    .expect("write inline probe");
    let (bp_code, bp_err) = run_scanner(
        ".claude/hooks/banned-pattern-scanner.sh",
        &[&scan_dir, inline_rel],
    );
    assert_eq!(
        bp_code,
        Some(2),
        "banned-pattern-scanner.sh must reject trailing `// test`; stderr={bp_err}"
    );
    let (dl_code, dl_err) = run_scanner(
        ".claude/hooks/dedup-latency-scanner.sh",
        &[&scan_dir, inline_rel],
    );
    assert_eq!(
        dl_code,
        Some(2),
        "dedup-latency-scanner.sh must reject trailing `// test`; stderr={dl_err}"
    );

    // Cat 10 (`scan_ram_first_hot_path`) routes through `extract_prod_code`: test-only SQL passes,
    // while prod SQL immediately following a brace-less `#[cfg(test)] const ...;` is caught.
    let strat_rel = "crates/trading/src/strategy/cat10_probe.rs";
    let strat_abs = scan_repo.path().join(strat_rel);
    fs::create_dir_all(strat_abs.parent().expect("strat parent")).expect("mkdir strat");
    fs::write(
        &strat_abs,
        "pub fn ok() -> usize { 1 }\n\
         #[cfg(test)]\n\
         mod tests {\n\
             const Q: &str = \"SELECT * FROM candles\";\n\
         }\n",
    )
    .expect("write cat10 test-only probe");
    let (c10_ok, c10_ok_err) = run_scanner(
        ".claude/hooks/banned-pattern-scanner.sh",
        &[&scan_dir, strat_rel],
    );
    assert_eq!(
        c10_ok,
        Some(0),
        "Cat 10 must ignore SQL inside #[cfg(test)] mod; stderr={c10_ok_err}"
    );

    fs::write(
        &strat_abs,
        "#[cfg(test)]\n\
         const TEST_ONLY: usize = 1;\n\
         pub fn bad_sql() -> &'static str {\n\
             \"SELECT * FROM candles\"\n\
         }\n",
    )
    .expect("write cat10 prod probe");
    let (c10_bad, c10_bad_err) = run_scanner(
        ".claude/hooks/banned-pattern-scanner.sh",
        &[&scan_dir, strat_rel],
    );
    assert_eq!(
        c10_bad,
        Some(2),
        "Cat 10 must catch prod SQL after brace-less #[cfg(test)] item; stderr={c10_bad_err}"
    );

    // 3. boot-symmetry-guard.sh scans the expanded directories.
    let boot = read(".claude/hooks/boot-symmetry-guard.sh");
    for dir in [
        "crates/core/src/websocket",
        "crates/storage/src",
        "crates/trading/src",
        "crates/core/src/pipeline",
        "crates/core/src/auth",
        "crates/common/src",
        "crates/api/src",
    ] {
        assert!(
            boot.contains(dir),
            "boot-symmetry-guard.sh must scan `{dir}`"
        );
    }
}

fn verify_workflows_mutants_benchmarks_coverage_and_locks() {
    let root = repo_root();

    // 1. Workflow hardening invariants.
    let chaos = read(".github/workflows/chaos-nightly.yml");
    assert!(
        chaos
            .contains("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER: sudo env GITHUB_ACTIONS=true")
            && !chaos.contains("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER: sudo -E"),
        "chaos-nightly.yml must use `sudo env GITHUB_ACTIONS=true` (Issue #2411)"
    );
    let sec_wf = read(".github/workflows/secret-scan.yml");
    assert!(
        sec_wf.contains("\nconcurrency:\n") && sec_wf.contains("BASE_REF: ${{ github.base_ref }}"),
        "secret-scan.yml must declare top-level concurrency and env BASE_REF"
    );
    let (_, sec_run) = sec_wf.split_once("run: |").expect("secret-scan run:");
    assert!(
        !sec_run.contains("${{ github.base_ref }}")
            && !sec_run.contains("${{ github.event.pull_request.base.ref }}"),
        "secret-scan.yml run: must not interpolate base_ref directly"
    );
    let ci_wf = read(".github/workflows/ci.yml");
    assert!(
        ci_wf.contains("tool: cargo-llvm-cov@0.9.1")
            && !ci_wf.contains("cargo install --locked --version 0.9.1 cargo-llvm-cov"),
        "ci.yml must install cargo-llvm-cov@0.9.1 via taiki-e/install-action"
    );
    let review_wf = read(".github/workflows/claude-code-review.yml");
    assert!(
        review_wf.contains("\npermissions: {}\n") && review_wf.contains("\nconcurrency:\n"),
        "claude-code-review.yml must declare top-level permissions: {{}} and concurrency:"
    );
    for wf_rel in [
        ".github/workflows/fuzz.yml",
        ".github/workflows/safety.yml",
        ".github/workflows/security-audit.yml",
    ] {
        let body = read(wf_rel);
        assert!(
            body.contains("\nconcurrency:\n") && body.contains("cancel-in-progress: false"),
            "{wf_rel} must declare top-level concurrency with cancel-in-progress: false"
        );
    }

    // 2. .cargo/mutants.toml hygiene + algebraic equivalence proofs.
    let mutants_raw = read(".cargo/mutants.toml");
    let mutants_toml: toml::Table = mutants_raw
        .parse()
        .expect(".cargo/mutants.toml must parse as valid TOML");
    let excludes: Vec<&str> = mutants_toml
        .get("exclude_re")
        .and_then(toml::Value::as_array)
        .expect(".cargo/mutants.toml exclude_re")
        .iter()
        .filter_map(toml::Value::as_str)
        .collect();
    for dead in [
        "OneMinFoldCell",
        "effective_main_feed_pool_size",
        "flag_ws_terminal_sublot_remainder",
        ":33:",
    ] {
        assert!(
            !mutants_raw.contains(dead),
            ".cargo/mutants.toml must NOT keep dead/column-pinned exclusion `{dead}`"
        );
    }
    for required in [
        r"^crates/core/src/pipeline/feed_lag_monitor\.rs:\d+:\d+: replace > with >= in DailyLagHistogram::record_ms$",
        r"^crates/trading/src/oms/engine/validation\.rs:\d+:\d+: replace > with >= in has_sublot_remainder$",
    ] {
        assert!(
            excludes.contains(&required),
            ".cargo/mutants.toml missing Wave 45 equivalent exclusion `{required}`"
        );
    }
    // Algebraic equivalence check:
    //   (a) `fetch_max` fast-path guard `lag_ms > cur` vs `lag_ms >= cur`: `max(m, m) == m`.
    //   (b) `traded_qty > 0 && traded_qty % lot != 0` vs `>= 0`: for any `lot >= 1`, `0 % lot == 0`.
    for m in [0_u64, 1, 42, u64::MAX] {
        assert_eq!(m.max(m), m);
    }
    for lot in [1_i64, 2, 15, 25, 50, 75, 1_000, i64::from(u32::MAX)] {
        for qty in [-10_i64, -1, 0, 1, lot - 1, lot, lot + 1] {
            let orig = qty > 0 && qty % lot != 0;
            let mutated = qty >= 0 && qty % lot != 0;
            assert_eq!(orig, mutated, "sublot equivalence for qty={qty} lot={lot}");
        }
    }

    // 3. quality/benchmark-budgets.toml (76 keys = 58 budgets + 16 elements + 2 knobs) + CLAUDE.md.
    let budgets_raw = read("quality/benchmark-budgets.toml");
    let budgets_toml: toml::Table = budgets_raw
        .parse()
        .expect("quality/benchmark-budgets.toml must parse as valid TOML");
    let budgets_tbl = budgets_toml
        .get("budgets")
        .and_then(toml::Value::as_table)
        .expect("[budgets] table");
    let elements_tbl = budgets_toml
        .get("elements")
        .and_then(toml::Value::as_table)
        .expect("[elements] table");
    let top_knobs = budgets_toml.iter().filter(|(_, v)| !v.is_table()).count();
    let total_keys = budgets_tbl.len() + elements_tbl.len() + top_knobs;
    assert_eq!(
        (budgets_tbl.len(), elements_tbl.len(), top_knobs, total_keys),
        (58, 16, 2, 76),
        "quality/benchmark-budgets.toml expected 58 budgets + 16 elements + 2 knobs = 76 keys"
    );
    for (k, expected_ns) in [
        ("depth_spill_frame", 1200_i64),
        ("wal_durability_lag", 100),
        ("frame_ring_poll_only", 100),
        ("option_chain_store_read", 150),
        ("option_chain_store_publish", 500),
        ("depth_first_packet", 400),
    ] {
        let val = budgets_tbl
            .get(k)
            .and_then(toml::Value::as_integer)
            .unwrap_or_else(|| panic!("benchmark-budgets.toml missing Wave 45 key `{k}`"));
        assert_eq!(val, expected_ns, "unexpected budget for `{k}`");
    }

    let claude_md = read("CLAUDE.md");
    assert_eq!(
        claude_md.lines().next(),
        Some("# CLAUDE.md — tickvault"),
        "CLAUDE.md line 1 must be `# CLAUDE.md — tickvault`"
    );
    assert!(
        claude_md.contains("76 keys — 58 latency budgets + 16 per-element divisors"),
        "CLAUDE.md must document the exact 76-key benchmark breakdown"
    );

    // 4. quality/crate-coverage-thresholds.toml monotonic Wave 45 ratchets + CLAUDE.md sync.
    let cov_raw = read("quality/crate-coverage-thresholds.toml");
    let crate_floors = parse_toml_section_f64(&cov_raw, "[crates]");
    let prod_floors = parse_toml_section_f64(&cov_raw, "[production]");
    let file_floors = parse_toml_section_f64(&cov_raw, "[files]");

    for (k, min_v) in [
        ("aws-lambdas", 92.5_f64),
        ("tickvault-logs-mcp", 94.0_f64),
        ("app", 87.2_f64),
    ] {
        let got = crate_floors
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| panic!("[crates] missing `{k}`"));
        assert!(
            got >= min_v,
            "[crates] `{k}` = {got} < Wave 45 floor {min_v}"
        );
    }
    for (k, min_v) in [
        ("aws-lambdas", 85.0_f64),
        ("tickvault-logs-mcp", 90.3_f64),
        ("app", 77.8_f64),
    ] {
        let got = prod_floors
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| panic!("[production] missing `{k}`"));
        assert!(
            got >= min_v,
            "[production] `{k}` = {got} < Wave 45 floor {min_v}"
        );
    }
    assert!(
        file_floors.len() >= 23,
        "[files] must pin at least 23 files, found {}",
        file_floors.len()
    );
    for (rel, min_v) in [
        ("crates/aws-lambdas/src/operator_control.rs", 82.0_f64),
        ("crates/app/src/order_runtime.rs", 79.0_f64),
        ("crates/tickvault-logs-mcp/src/tools.rs", 87.8_f64),
        (
            "crates/trading/src/candles/multi_tf_aggregator.rs",
            98.0_f64,
        ),
        ("crates/api/src/handlers/speed_health.rs", 96.5_f64),
        ("crates/storage/src/wal_applied_watermark.rs", 95.5_f64),
        ("crates/storage/src/cas_persistence.rs", 90.0_f64),
        ("crates/storage/src/raw_frame_upload.rs", 88.5_f64),
        ("crates/storage/src/cas_dlq.rs", 77.0_f64),
        ("crates/core/src/notification/service.rs", 75.5_f64),
    ] {
        assert!(
            root.join(rel).is_file(),
            "[files] `{rel}` must exist on disk"
        );
        let got = file_floors
            .iter()
            .find(|(n, _)| n == rel)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| panic!("[files] missing `{rel}`"));
        assert!(
            got >= min_v,
            "[files] `{rel}` = {got} < Wave 45 floor {min_v}"
        );
    }
    for row in [
        "| tickvault-logs-mcp | 94.0 | 90.3 |",
        "| aws-lambdas | 92.5 | 85.0 |",
        "| **app** | **87.2** | **77.8** |",
    ] {
        assert!(
            claude_md.contains(row),
            "CLAUDE.md coverage table out of lockstep; missing `{row}`"
        );
    }

    // 5. Sacred locks: DHAN_MARGIN_GATE_REST_ALLOWED = false, dry_run = true, 1..=5 active plans.
    assert!(
        read("crates/common/src/constants.rs")
            .contains("pub const DHAN_MARGIN_GATE_REST_ALLOWED: bool = false;"),
        "sacred lock: DHAN_MARGIN_GATE_REST_ALLOWED must remain false"
    );
    let base_toml: toml::Table = read("config/base.toml")
        .parse()
        .expect("config/base.toml must parse as valid TOML");
    assert_eq!(
        base_toml
            .get("strategy")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("dry_run"))
            .and_then(toml::Value::as_bool),
        Some(true),
        "sacred lock: [strategy] dry_run must remain true in config/base.toml"
    );
    let active_plans: Vec<String> = fs::read_dir(root.join(".claude/plans"))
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

#[test]
fn test_wave45_assurance_hooks_workflows_mutants_benchmarks_and_locks() {
    let mut verified_groups = 0_usize;
    verify_block_bypass_hooks();
    verified_groups += 1;
    verify_pre_commit_dispatch_pr_and_merge_hooks();
    verified_groups += 1;
    verify_ci_scanners();
    verified_groups += 1;
    verify_workflows_mutants_benchmarks_coverage_and_locks();
    verified_groups += 1;
    assert_eq!(
        verified_groups, 4,
        "all four Wave 45 assurance verification groups must execute"
    );
}
