//! SHELL BUDGET GUARD — audit-plan item D6 (rust-only lock §0.10, 2026-10-01).
//!
//! The rust-only lock (`docs/claude-rules-full/project/rust-only-forever-lock-2026-07-19.md`)
//! says every executable in the product path is Rust. `rust_only_guard.rs`
//! enforces that for interpreted languages, but it allows `bash` and `sh`
//! everywhere with no limit: on 2026-10-01 the tree held 105 tracked shell
//! files (about 18,000 lines), five of them run by systemd on the production
//! server at every boot, and nothing stopped a sixth.
//!
//! This guard freezes that set and makes it shrink only:
//!
//! 1. `no_new_shell_files` — a tracked or untracked shell file that is not
//!    listed below fails the build. A shell file is any file named `*.sh`,
//!    any `*.sh.tftpl` template, or any file whose first line is a shebang
//!    naming a shell (`bash`, `sh`, `dash`, `zsh`, `ksh`).
//! 2. `shell_lists_shrink_only` — a listed file that is deleted, or no longer
//!    a shell file, fails the build until its entry is removed in the same PR.
//!    That is the designed friction that ratchets the list toward zero.
//! 3. `ops_shell_files_never_grow` — every file outside developer tooling
//!    (deploy scripts, operator scripts, CI gates) carries a line ceiling. It
//!    may stay level or shrink; growing it means porting the new logic to Rust
//!    instead. A ceiling may be lowered freely.
//! 4. `systemd_units_never_add_shell` — each unit file's count of `Exec*=`
//!    lines that run a shell (`/bin/sh`, `/bin/bash`, `sh -c`, or a `.sh`
//!    path) is pinned exactly. It may only go down, and when it does the pin
//!    goes down in the same PR. Since 2026-10-20 (audit plan D1) every
//!    `*.service` file in the repo is scanned, not only `deploy/systemd/`
//!    (`every_systemd_unit_is_scanned`), and docker-compose shell
//!    healthchecks carry ceilings too (`compose_healthchecks_are_budgeted`).
//!
//! Developer tooling (`.claude/**`, `scripts/git-hooks/*`) is frozen by file
//! set only: those files run on a developer machine or in a Claude session,
//! never in the product path, and the lock's scope is the product path.
//! Their lines may change, EXCEPT the hooks a GitHub workflow runs:
//! ~~Their lines may change.~~ CORRECTED 2026-11-07 (deep audit): `ci.yml`
//! and `secret-scan.yml` run 13 of these hooks inside All Green (and one more
//! through a self-test), so they gate merges and are CI gate scripts. Each
//! has its line count pinned exactly in `WORKFLOW_RUN_HOOK_LINES`
//! (`workflow_run_hooks_have_ceilings`, `workflow_run_hooks_pinned_exactly`).
//!
//! HONEST LIMITS, stated rather than hidden:
//! - A shell program with no `.sh` name and no shebang that is run as
//!   `bash <file>` is not detected by name or content. Every such file in
//!   the tree today has a shebang; a new one would also need a caller, and
//!   callers in systemd units are checked by (4).
//! - ~~Shell inside other files is NOT budgeted here yet: workflow `run:`
//!   steps, the Makefile, SSM command strings inside Rust (`operator_control`
//!   and friends), and `Command::new("sh")` spawns. Those are later D6 steps,
//!   recorded in `.claude/plans/active-plan-audit-fixes-2026-09-26.md`.~~
//!   CORRECTED 2026-10-12 (deep audit RUST-6 / RUST-7): every one of those is
//!   budgeted now. The console's SSM shell and the workflow SSM payloads
//!   (`console_embedded_shell_never_grows`, `ssm_workflow_shell_never_grows`,
//!   2026-10-04), workflow `run:` steps (`workflow_run_lines_never_grow`) and
//!   Makefile recipes (`makefile_recipe_lines_never_grow`) below, and Rust
//!   that starts a shell (`rust_shell_spawns_are_allowlisted` in
//!   `rust_only_guard.rs`, one row: a test of the MCP server).
//! - Line ceilings count lines, not logic. A script can be rewritten at the
//!   same length; the ceiling only stops it from growing.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Developer-tooling shell files: frozen set, lines free (except the hooks a
/// workflow runs, pinned in `WORKFLOW_RUN_HOOK_LINES`). Sorted.
/// ADDITIONS ARE FORBIDDEN. A deletion removes the entry in the same PR.
const SHELL_DEV_TOOLING_FILES: &[&str] = &[
    ".claude/hooks/auto-save-remote.sh",
    ".claude/hooks/auto-save-watchdog.sh",
    ".claude/hooks/banned-pattern-scanner.sh",
    ".claude/hooks/block-bypass.sh",
    ".claude/hooks/block-env-files.sh",
    ".claude/hooks/boot-symmetry-guard.sh",
    ".claude/hooks/data-integrity-guard.sh",
    ".claude/hooks/dedup-latency-scanner.sh",
    ".claude/hooks/dep-freshness-scanner.sh",
    ".claude/hooks/financial-test-guard.sh",
    ".claude/hooks/hot-path-scanner-selftest.sh",
    ".claude/hooks/notification-log.sh",
    ".claude/hooks/per-item-guarantee-check.sh",
    ".claude/hooks/permission-audit-log.sh",
    ".claude/hooks/plan-gate.selftest.sh",
    ".claude/hooks/plan-gate.sh",
    ".claude/hooks/plan-verify.selftest.sh",
    ".claude/hooks/plan-verify.sh",
    ".claude/hooks/post-compact-recovery.sh",
    ".claude/hooks/post-edit-rustfmt.sh",
    ".claude/hooks/post-push-sync.sh",
    ".claude/hooks/pre-commit-gate.sh",
    ".claude/hooks/pre-merge-gate.sh",
    ".claude/hooks/pre-pr-gate.sh",
    ".claude/hooks/pre-push-gate.sh",
    ".claude/hooks/pre-tool-dispatch.sh",
    ".claude/hooks/pub-fn-test-guard.sh",
    ".claude/hooks/pub-fn-wiring-guard.sh",
    ".claude/hooks/recover-wip.sh",
    ".claude/hooks/scoped-test-runner.sh",
    ".claude/hooks/secret-scanner.sh",
    ".claude/hooks/session-auto-health.sh",
    ".claude/hooks/session-context-brief.sh",
    ".claude/hooks/session-end-save.sh",
    ".claude/hooks/session-sanity.sh",
    ".claude/hooks/stop-auto-verify.sh",
    ".claude/hooks/stop-failure-alert.sh",
    ".claude/hooks/stop-grill-reminder.sh",
    ".claude/hooks/test-count-guard.sh",
    ".claude/hooks/user-prompt-validate.sh",
    ".claude/plans/friday-may-15-mega/scripts/recover.sh",
    ".claude/statusline.sh",
    "scripts/git-hooks/commit-msg",
    "scripts/git-hooks/pre-commit",
    "scripts/git-hooks/pre-push",
];

/// Every other shell file, with its line ceiling as of 2026-10-01. Sorted.
/// ADDITIONS ARE FORBIDDEN and a ceiling may never rise. A deletion removes
/// the entry in the same PR; a ceiling may be lowered at any time.
const SHELL_OPS_FILES: &[(&str, usize)] = &[
    ("deploy/aws/terraform/user-data.sh.tftpl", 249),
    ("scripts/100pct-audit.sh", 363),
    ("scripts/all-green-equivalence-matrix.sh", 272),
    ("scripts/auto-fix-clear-spill-rollback.sh", 41),
    ("scripts/auto-fix-clear-spill.sh", 56),
    ("scripts/auto-fix-drain-spill-rollback.sh", 40),
    ("scripts/auto-fix-drain-spill.sh", 97),
    ("scripts/auto-fix-refresh-instruments-rollback.sh", 49),
    ("scripts/auto-fix-refresh-instruments.sh", 64),
    ("scripts/aws-autopilot.sh", 453),
    ("scripts/aws-bootstrap-state-backend.sh", 94),
    ("scripts/aws-one-shot-bootstrap.sh", 306),
    ("scripts/aws-upgrade-instance.sh", 542),
    ("scripts/bench-gate.selftest.sh", 208),
    ("scripts/bench-gate.sh", 437),
    ("scripts/bootstrap.sh", 297),
    ("scripts/claude-session-bootstrap.sh", 199),
    ("scripts/clippy-local.sh", 86),
    ("scripts/count-current-expiry-universe.sh", 128),
    ("scripts/coverage-gate.sh", 368),
    ("scripts/diagnose-write-amplification.sh", 99),
    ("scripts/ensure-aws-cli.sh", 71),
    ("scripts/ensure-ready.sh", 312),
    ("scripts/flaky-detect.sh", 93),
    ("scripts/mcp-doctor.sh", 97),
    ("scripts/mcp-servers/tickvault-logs-launch.sh", 33),
    ("scripts/measure-ram-residency-cost.sh", 113),
    ("scripts/notify-telegram.sh", 83),
    ("scripts/quality-full.sh", 137),
    ("scripts/questdb-console-gate-matrix.sh", 265),
    ("scripts/questdb-init.sh", 190),
    ("scripts/questdb-tunnel.sh", 304),
    ("scripts/register-dhan-ip.sh", 316),
    ("scripts/setup-observability.sh", 375),
    ("scripts/sync-to-integration.sh", 255),
    ("scripts/test-coverage-guard.sh", 310),
    ("scripts/test-register-dhan-ip.sh", 114),
    ("scripts/triage/rollback.sh", 60),
    ("scripts/triage/verify.sh", 128),
    ("scripts/tv-tunnel/doctor.sh", 160),
    ("scripts/tv-tunnel/install-aws.sh", 138),
    ("scripts/tv-tunnel/install-mac.sh", 168),
    ("scripts/validate-automation.sh", 176),
    ("scripts/validate-deploy-ssm-quoting.sh", 74),
    ("scripts/verify-stack.sh", 122),
];

/// Developer-tooling hooks that a GitHub workflow or local composite action
/// runs, directly or through another hook or shell script it runs (by path,
/// `./name.sh` after `cd` or `working-directory:`, or a variable folder), with
/// their line count PINNED EXACTLY.
/// Sorted. Added 2026-11-07 (deep audit, rust-only finding): the developer
/// list above froze these files by name only, yet `ci.yml` (Design-First
/// Wall, Repo Guards) and `secret-scan.yml` run them inside All Green, so
/// about 3,500 lines of merge-gate shell could grow with no limit.
///
/// Each row must also be in `SHELL_DEV_TOOLING_FILES` (the file set stays
/// frozen there). `workflow_run_hooks_have_ceilings` fails when a workflow
/// runs a hook with no row, or a row names a hook no workflow runs any more.
/// `workflow_run_hooks_pinned_exactly` fails when a file is longer OR shorter
/// than its pin: growth means porting the new logic to Rust; a shrink lowers
/// the pin in the same PR. Raising a pin needs a dated operator quote in the
/// rust-only lock first, as for `SHELL_OPS_FILES`.
const WORKFLOW_RUN_HOOK_LINES: &[(&str, usize)] = &[
    (".claude/hooks/banned-pattern-scanner.sh", 901),
    (".claude/hooks/boot-symmetry-guard.sh", 64),
    (".claude/hooks/data-integrity-guard.sh", 263),
    (".claude/hooks/dedup-latency-scanner.sh", 230),
    (".claude/hooks/dep-freshness-scanner.sh", 7),
    (".claude/hooks/financial-test-guard.sh", 138),
    (".claude/hooks/hot-path-scanner-selftest.sh", 272),
    (".claude/hooks/plan-gate.sh", 211),
    (".claude/hooks/plan-verify.selftest.sh", 105),
    // Not named by a workflow: `plan-verify.selftest.sh` runs it (line 11).
    (".claude/hooks/plan-verify.sh", 244),
    (".claude/hooks/pub-fn-test-guard.sh", 269),
    (".claude/hooks/pub-fn-wiring-guard.sh", 177),
    (".claude/hooks/secret-scanner.sh", 150),
    (".claude/hooks/test-count-guard.sh", 101),
];

/// Directory whose `*.sh` files are the hooks `WORKFLOW_RUN_HOOK_LINES` covers.
const HOOKS_DIR: &str = ".claude/hooks/";

/// Per systemd unit: how many `Exec*=` lines run a shell. Pinned EXACTLY:
/// it may only go down, and the pin moves down in the same PR.
/// Empty since 2026-10-01 (audit D6d): the last one, the QuestDB self-heal,
/// is now `tickvault-host ensure-questdb`.
const SYSTEMD_SHELL_EXEC_BUDGET: &[(&str, usize)] = &[];

/// Shells a shebang may name for the file to count as a shell script.
const SHELL_RUNTIMES: &[&str] = &["bash", "sh", "dash", "zsh", "ksh"];

// ============================ PURE CORE ============================

/// True iff the basename of `path` ends with `suffix` (ASCII case-insensitive),
/// preventing `.SH` / `.AWK` / `.JQ` one-keystroke evasion while ensuring
/// directory names like `dir.sh/file.rs` never match.
fn has_suffix_ci(path: &str, suffix: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.len() >= suffix.len()
        && base.as_bytes()[base.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// The runtime a shebang names: `#!/bin/bash` -> `bash`,
/// `#!/usr/bin/env -S FOO=1 bash -e` -> `bash`. `None` when line 1 is not a shebang.
fn shebang_runtime(content: &str) -> Option<String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let rest = content.lines().next()?.strip_prefix("#!")?;
    let mut parts = rest.split_whitespace();
    let mut current = parts.next()?;
    let mut saw_env = false;
    loop {
        let base = current.rsplit('/').next().unwrap_or(current);
        if base == "env" {
            saw_env = true;
            current = parts.next()?;
            continue;
        }
        if saw_env && matches!(current, "-u" | "--unset" | "-C" | "--chdir") {
            let _arg = parts.next()?;
            current = parts.next()?;
            continue;
        }
        if base.starts_with('-') || (saw_env && current.contains('=')) {
            current = parts.next()?;
            continue;
        }
        return Some(base.to_string());
    }
}

/// True when `path` / `content` is a shell script by name or by shebang.
fn is_shell_file(path: &str, content: &str) -> bool {
    if has_suffix_ci(path, ".sh") || has_suffix_ci(path, ".sh.tftpl") {
        return true;
    }
    shebang_runtime(content).is_some_and(|r| SHELL_RUNTIMES.contains(&r.as_str()))
}

/// Shell files found that neither list names.
fn unlisted_shell_files(found: &[String], dev: &[&str], ops: &[(&str, usize)]) -> Vec<String> {
    found
        .iter()
        .filter(|p| !dev.contains(&p.as_str()) && !ops.iter().any(|(o, _)| *o == p.as_str()))
        .cloned()
        .collect()
}

/// Listed entries that are no longer shell files in the tree.
fn stale_entries(found: &[String], dev: &[&str], ops: &[(&str, usize)]) -> Vec<String> {
    dev.iter()
        .copied()
        .chain(ops.iter().map(|(p, _)| *p))
        .filter(|p| !found.iter().any(|f| f == p))
        .map(str::to_string)
        .collect()
}

/// `(path, lines, ceiling)` for every ops file over its ceiling.
fn over_ceiling(lines: &[(String, usize)], ops: &[(&str, usize)]) -> Vec<(String, usize, usize)> {
    lines
        .iter()
        .filter_map(|(p, n)| {
            let (_, cap) = ops.iter().find(|(o, _)| *o == p.as_str())?;
            (n > cap).then(|| (p.clone(), *n, *cap))
        })
        .collect()
}

/// True when one unit-file line is an `Exec*=` directive that runs a shell.
fn exec_line_runs_shell(line: &str) -> bool {
    let line = line.trim_start();
    if line.starts_with('#') || !line.starts_with("Exec") {
        return false;
    }
    let Some((_, cmd)) = line.split_once('=') else {
        return false;
    };
    // Strip systemd's executable prefixes (`-`, `@`, `+`, `!`, `:`).
    let cmd = cmd.trim_start_matches(['-', '@', '+', '!', ':']);
    let mut words = cmd.split_whitespace();
    let Some(program) = words.next() else {
        return false;
    };
    let base = program.rsplit('/').next().unwrap_or(program);
    if SHELL_RUNTIMES.contains(&base) || has_suffix_ci(program, ".sh") {
        return true;
    }
    // `/usr/bin/env [-S] [KEY=VAL ...] bash …`
    if base == "env" {
        while let Some(w) = words.next() {
            if matches!(w, "-u" | "--unset" | "-C" | "--chdir") {
                let _ = words.next();
                continue;
            }
            if w.starts_with('-') || w.contains('=') {
                continue;
            }
            return SHELL_RUNTIMES.contains(&w.rsplit('/').next().unwrap_or(w))
                || has_suffix_ci(w, ".sh");
        }
        return false;
    }
    false
}

/// Shell `Exec*=` lines in one unit file. Continuation lines (`\`) are joined.
fn count_shell_exec_lines(unit: &str) -> usize {
    let mut joined: Vec<String> = Vec::new();
    let mut pending = String::new();
    for raw in unit.lines() {
        if let Some(head) = raw.strip_suffix('\\') {
            pending.push_str(head);
            pending.push(' ');
            continue;
        }
        pending.push_str(raw);
        joined.push(std::mem::take(&mut pending));
    }
    if !pending.is_empty() {
        joined.push(pending);
    }
    joined.iter().filter(|l| exec_line_runs_shell(l)).count()
}

fn assert_sorted_unique(names: &[&str], what: &str) {
    for pair in names.windows(2) {
        assert!(
            pair[0] < pair[1],
            "{what} must be sorted and unique: `{}` then `{}`",
            pair[0],
            pair[1]
        );
    }
}

// ============================ REAL-TREE PLUMBING ============================

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("shell_budget_guard: cannot canonicalize repo root")
}

/// Tracked AND untracked-not-ignored files, NUL-delimited so no path is quoted.
fn all_files() -> Vec<String> {
    let root = repo_root();
    let mut out = Vec::new();
    for extra in [&[][..], &["--others", "--exclude-standard"][..]] {
        let o = Command::new("git")
            .arg("ls-files")
            .arg("-z")
            .args(extra)
            .current_dir(&root)
            .output()
            .expect("shell_budget_guard: `git ls-files` failed to run");
        assert!(
            o.status.success(),
            "shell_budget_guard: `git ls-files` failed"
        );
        out.extend(
            o.stdout
                .split(|b| *b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned()),
        );
    }
    out.sort();
    out.dedup();
    out
}

/// Read a file lossily. A listed path that cannot be read is a failure, never a skip.
fn read_text(path: &str) -> Option<String> {
    let full = repo_root().join(path);
    if !full.is_file() {
        return None;
    }
    let bytes = std::fs::read(&full)
        .unwrap_or_else(|e| panic!("shell_budget_guard: cannot read `{path}`: {e}"));
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Read a file the listing found and a budget measures. 2026-10-20 (review
/// of audit plan D1): the budget tests read these with `unwrap_or_default()`,
/// so a listed unit, compose file or workflow that was not a readable file
/// (a dangling symlink, a directory named `*.service`) measured as empty, i.e.
/// zero shell, and passed. It now fails.
fn read_listed(path: &str) -> String {
    read_text(path).unwrap_or_else(|| {
        panic!("shell_budget_guard: listed path `{path}` is not a readable file")
    })
}

/// Every shell file in the tree with its line count.
fn shell_files_with_lines() -> Vec<(String, usize)> {
    all_files()
        .into_iter()
        .filter_map(|p| {
            // Markdown can quote a shebang on line 1 of a code sample; docs
            // are never executed.
            if p.ends_with(".md") {
                return None;
            }
            let text = read_text(&p)?;
            is_shell_file(&p, &text).then(|| (p, text.lines().count()))
        })
        .collect()
}

// ============================ REAL-TREE TESTS ============================

#[test]
fn no_new_shell_files() {
    assert_sorted_unique(SHELL_DEV_TOOLING_FILES, "SHELL_DEV_TOOLING_FILES");
    let ops: Vec<&str> = SHELL_OPS_FILES.iter().map(|(p, _)| *p).collect();
    assert_sorted_unique(&ops, "SHELL_OPS_FILES");
    for p in &ops {
        assert!(
            !SHELL_DEV_TOOLING_FILES.contains(p),
            "`{p}` is in both shell lists"
        );
    }
    let found: Vec<String> = shell_files_with_lines()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    // Anti-vacuity: the scan must see the files it is guarding.
    assert!(
        found.len() > 10,
        "shell_budget_guard found only {} shell files; the scan is broken",
        found.len()
    );
    let new = unlisted_shell_files(&found, SHELL_DEV_TOOLING_FILES, SHELL_OPS_FILES);
    assert!(
        new.is_empty(),
        "NEW shell file(s) {new:?}. The rust-only lock (§0.10) forbids adding shell: \
         write it in Rust (a subcommand of the app binary, or a test/CI step in Rust)."
    );
}

#[test]
fn shell_lists_shrink_only() {
    let found: Vec<String> = shell_files_with_lines()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    let stale = stale_entries(&found, SHELL_DEV_TOOLING_FILES, SHELL_OPS_FILES);
    assert!(
        stale.is_empty(),
        "shell list entries {stale:?} name files that are gone or no longer shell. \
         Remove them from crates/common/tests/shell_budget_guard.rs in this PR."
    );
}

#[test]
fn ops_shell_files_never_grow() {
    let over = over_ceiling(&shell_files_with_lines(), SHELL_OPS_FILES);
    assert!(
        over.is_empty(),
        "shell file(s) grew past their ceiling (path, lines, ceiling): {over:?}. \
         Put the new logic in Rust instead, or make the edit line-neutral. Raising \
         a ceiling needs a dated operator quote in the rust-only lock first."
    );
}

// ===================== HOOKS A WORKFLOW RUNS (2026-11-07) =====================

/// A character that can be part of a file or directory name.
fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

/// True when the occurrence of the base name of `path` (repo-relative, e.g.
/// `.claude/hooks/x.sh`) at byte `at` of `line` (a non-comment line) can refer
/// to that file. The name must stand alone (`plan-verify.sh` inside
/// `plan-verify.selftest.sh` does not count). A path in front of it must be
/// the file's own folder, the current or parent folder (`./x.sh`, `../x.sh`,
/// as after `cd .claude/hooks` or with `working-directory: .claude/hooks`), a
/// variable or a substitution (`$HOOKS_DIR/`, `$(pwd)/`), never another
/// literal folder (`scripts/doctor.sh` is not `.claude/hooks/doctor.sh`).
/// Errs toward counting a reference.
fn is_file_reference(line: &str, at: usize, path: &str) -> bool {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let before = &line[..at];
    let after = &line[at + name.len()..];
    let mut tail = after.chars();
    let next = tail.next();
    // A dot ends the name only when no name follows it (`x.sh.` vs `x.sh.bak`).
    let longer_name = match next {
        Some('.') => tail.next().is_some_and(|n| n.is_ascii_alphanumeric()),
        Some(c) => is_name_char(c),
        None => false,
    };
    if longer_name {
        return false;
    }
    let Some(prev) = before.chars().next_back() else {
        return true;
    };
    if is_name_char(prev) {
        return false;
    }
    if prev != '/' {
        return true;
    }
    // Walk back over the folders in front of the name, innermost first,
    // matching them against the file's own folders. The path counts when it
    // reaches the start of a relative path (`hooks/x.sh`, `lib/inner.sh`),
    // the current or parent folder, a variable or substitution
    // (`$D/`, `${D}/`, `$(pwd)/`), or covers the file's whole folder path
    // (whatever root is in front of it). A literal folder that is not the
    // file's own is another file.
    let mut rest = &before[..before.len() - 1];
    let mut own = dir.rsplit('/').filter(|c| !c.is_empty());
    let mut matched_any = false;
    loop {
        let segment_start = rest
            .char_indices()
            .rev()
            .find(|(_, c)| !is_name_char(*c))
            .map_or(0, |(i, c)| i + c.len_utf8());
        let segment = &rest[segment_start..];
        let head = &rest[..segment_start];
        if segment.is_empty() || segment == "." || segment == ".." {
            return true;
        }
        if head.ends_with(['$', '{']) {
            return true;
        }
        match own.next() {
            Some(folder) if folder == segment => {
                matched_any = true;
                let Some(outer) = head.strip_suffix('/') else {
                    return true;
                };
                rest = outer;
            }
            Some(_) => return false,
            None => return matched_any,
        }
    }
}

/// The files (repo-relative `paths`) a text refers to on its non-comment
/// lines. Sorted, unique.
fn files_referenced_in(text: &str, paths: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        for path in paths {
            let name = path.rsplit_once('/').map_or(*path, |(_, n)| n);
            if out.iter().any(|h| h == path) {
                continue;
            }
            if line
                .match_indices(name)
                .any(|(at, _)| is_file_reference(line, at, path))
            {
                out.push((*path).to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Every hook a workflow runs: the hooks the workflow texts name, plus every
/// hook named, on a non-comment line, by a hook or by another shell file
/// (`scripts`) that a workflow, a hook or such a script names, to a fixed
/// point. So a hook a workflow reaches through `scripts/x.sh` counts too.
/// `workflows`, `hook_texts` and `script_texts` are `(path, content)`.
/// Returns hooks only. Sorted, unique.
fn hooks_run_by_workflows(
    workflows: &[(String, String)],
    hook_texts: &[(String, String)],
    script_texts: &[(String, String)],
) -> Vec<String> {
    let mut targets: Vec<&str> = hook_texts.iter().map(|(p, _)| p.as_str()).collect();
    targets.extend(script_texts.iter().map(|(p, _)| p.as_str()));
    let mut reached: Vec<String> = Vec::new();
    for (_, text) in workflows {
        for f in files_referenced_in(text, &targets) {
            if !reached.contains(&f) {
                reached.push(f);
            }
        }
    }
    let mut i = 0;
    while i < reached.len() {
        let current = reached[i].clone();
        let text = hook_texts
            .iter()
            .chain(script_texts)
            .find(|(p, _)| *p == current)
            .map(|(_, t)| t.as_str());
        if let Some(text) = text {
            for f in files_referenced_in(text, &targets) {
                if !reached.contains(&f) {
                    reached.push(f);
                }
            }
        }
        i += 1;
    }
    let mut run: Vec<String> = reached
        .into_iter()
        .filter(|f| hook_texts.iter().any(|(p, _)| p == f))
        .collect();
    run.sort();
    run
}

/// `(path, lines, pin)` for every pinned hook whose length differs from its pin.
fn off_pin(lines: &[(String, usize)], pins: &[(&str, usize)]) -> Vec<(String, usize, usize)> {
    pins.iter()
        .filter_map(|(p, pin)| {
            let n = lines.iter().find(|(f, _)| f == p).map_or(0, |(_, n)| *n);
            (n != *pin).then(|| ((*p).to_string(), n, *pin))
        })
        .collect()
}

/// True for a top-level hook, `.claude/hooks/<name>.sh` (case-insensitive).
fn is_top_level_hook(path: &str) -> bool {
    path.strip_prefix(HOOKS_DIR)
        .is_some_and(|rest| has_suffix_ci(rest, ".sh") && !rest.contains('/'))
}

/// True for a file GitHub Actions reads as CI steps: a workflow
/// (`.github/workflows/*.yml|yaml`) or a local composite action
/// (`.github/actions/**/action.yml|yaml`).
fn is_ci_definition(path: &str) -> bool {
    let yaml = has_suffix_ci(path, ".yml") || has_suffix_ci(path, ".yaml");
    let workflow = path.starts_with(".github/workflows/");
    let action = path.starts_with(".github/actions/")
        && path.rsplit('/').next().is_some_and(|b| {
            b.eq_ignore_ascii_case("action.yml") || b.eq_ignore_ascii_case("action.yaml")
        });
    yaml && (workflow || action)
}

/// `(path, content)` lists: workflows, hooks, other shell files.
type CiTexts = (
    Vec<(String, String)>,
    Vec<(String, String)>,
    Vec<(String, String)>,
);

/// `(workflows, hooks, scripts)`, each `(path, content)`: the CI definitions
/// (`is_ci_definition`), the top-level hooks (`.claude/hooks/*.sh`), and every
/// other shell file in the tree (docs excluded), which a workflow can run and
/// which can in turn run a hook.
fn workflows_and_hooks() -> CiTexts {
    let files = all_files();
    let workflows: Vec<(String, String)> = files
        .iter()
        .filter(|p| is_ci_definition(p))
        .map(|p| (p.clone(), read_listed(p)))
        .collect();
    let hooks: Vec<(String, String)> = files
        .iter()
        .filter(|p| is_top_level_hook(p))
        .map(|p| (p.clone(), read_listed(p)))
        .collect();
    let scripts: Vec<(String, String)> = files
        .iter()
        .filter(|p| !p.ends_with(".md") && !is_top_level_hook(p))
        .filter_map(|p| {
            let text = read_text(p)?;
            is_shell_file(p, &text).then(|| (p.clone(), text))
        })
        .collect();
    (workflows, hooks, scripts)
}
#[test]
fn workflow_run_hooks_have_ceilings() {
    let names: Vec<&str> = WORKFLOW_RUN_HOOK_LINES.iter().map(|(p, _)| *p).collect();
    assert_sorted_unique(&names, "WORKFLOW_RUN_HOOK_LINES");
    for p in &names {
        assert!(
            SHELL_DEV_TOOLING_FILES.contains(p),
            "`{p}` is pinned in WORKFLOW_RUN_HOOK_LINES but not in SHELL_DEV_TOOLING_FILES"
        );
    }
    let (workflows, hooks, scripts) = workflows_and_hooks();
    // Anti-vacuity: the scan must see the workflows, hooks and scripts it guards.
    assert!(
        workflows.len() > 10 && hooks.len() > 20 && scripts.len() > 5,
        "only {} workflows / {} hooks / {} other shell files found; the scan is broken",
        workflows.len(),
        hooks.len(),
        scripts.len()
    );
    let run = hooks_run_by_workflows(&workflows, &hooks, &scripts);
    assert!(
        run.len() >= 10,
        "only {} hooks found run by workflows ({run:?}); the reference scan is broken",
        run.len()
    );
    let missing: Vec<&String> = run
        .iter()
        .filter(|h| !names.contains(&h.as_str()))
        .collect();
    let stale: Vec<&&str> = names
        .iter()
        .filter(|p| !run.iter().any(|h| h == *p))
        .collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "hooks run by a workflow without a line pin: {missing:?}. Pinned hooks no \
         workflow runs any more: {stale:?}. A workflow may not start running a hook \
         that has no pin; write the check in Rust instead (a `crates/*/tests/*_guard.rs` \
         test). A row whose hook left CI is removed in the same PR. Run by workflows \
         now: {run:?}"
    );
}

#[test]
fn workflow_run_hooks_pinned_exactly() {
    let lines = shell_files_with_lines();
    let off = off_pin(&lines, WORKFLOW_RUN_HOOK_LINES);
    let report: Vec<String> = WORKFLOW_RUN_HOOK_LINES
        .iter()
        .map(|(p, _)| {
            let n = lines.iter().find(|(f, _)| f == p).map_or(0, |(_, n)| *n);
            format!("    (\"{p}\", {n}),")
        })
        .collect();
    assert!(
        off.is_empty(),
        "a hook that a workflow runs changed length (path, lines, pin): {off:?}. Growth \
         is forbidden (port the new logic to Rust, or make the edit line-neutral; \
         raising a pin needs a dated operator quote in the rust-only lock first). A \
         shrink lowers the pin in this PR. Measured now:\n{}",
        report.join("\n")
    );
}

#[test]
fn workflow_run_hook_scan_bites() {
    let hooks: Vec<(String, String)> = vec![
        (
            ".claude/hooks/a.sh".into(),
            "# runs b.sh in a comment only\necho a\n".into(),
        ),
        (".claude/hooks/b.sh".into(), "echo b\n".into()),
        (
            ".claude/hooks/c.selftest.sh".into(),
            "X=\"$(cd \"$(dirname \"$0\")\" && pwd)/c.sh\"\n".into(),
        ),
        (
            ".claude/hooks/c.sh".into(),
            "bash \"$HOOKS_DIR/d.sh\"\n".into(),
        ),
        (".claude/hooks/d.sh".into(), "echo d\n".into()),
        (".claude/hooks/doctor.sh".into(), "echo doctor\n".into()),
        (".claude/hooks/e.sh".into(), "echo e\n".into()),
    ];
    let names: Vec<&str> = hooks.iter().map(|(p, _)| p.as_str()).collect();
    // Direct, prefixed, bare after `cd`, variable dir, substitution dir.
    assert_eq!(
        files_referenced_in("run: bash .claude/hooks/a.sh \"$X\"\n", &names),
        vec![".claude/hooks/a.sh"]
    );
    assert_eq!(
        files_referenced_in("run: ./.claude/hooks/e.sh\n", &names),
        vec![".claude/hooks/e.sh"]
    );
    assert_eq!(
        files_referenced_in("run: cd .claude/hooks && bash e.sh\n", &names),
        vec![".claude/hooks/e.sh"]
    );
    // Current or parent folder, as with `working-directory: .claude/hooks`
    // or after `cd .claude/hooks` (review 2026-11-07: `./e.sh` was missed).
    assert_eq!(
        files_referenced_in(
            "        working-directory: .claude/hooks\n        run: ./e.sh\n",
            &names
        ),
        vec![".claude/hooks/e.sh"]
    );
    assert_eq!(
        files_referenced_in("run: cd .claude/hooks && ./e.sh --all\n", &names),
        vec![".claude/hooks/e.sh"]
    );
    assert_eq!(
        files_referenced_in("run: cd .claude/hooks/x && ../e.sh\n", &names),
        vec![".claude/hooks/e.sh"]
    );
    // An absolute or workspace-rooted path to the hooks folder counts too.
    assert_eq!(
        files_referenced_in("run: /home/runner/work/t/t/.claude/hooks/e.sh\n", &names),
        vec![".claude/hooks/e.sh"]
    );
    assert_eq!(
        files_referenced_in("run: bash $GITHUB_WORKSPACE/.claude/hooks/e.sh\n", &names),
        vec![".claude/hooks/e.sh"]
    );
    // A different literal folder of the same last name is not the hook.
    assert!(files_referenced_in("run: bash other/hooks/e.sh\n", &names).is_empty());
    assert_eq!(
        files_referenced_in("bash \"$HOOKS_DIR/e.sh\"\n", &names),
        vec![".claude/hooks/e.sh"]
    );
    assert_eq!(
        files_referenced_in("bash \"${D}/e.sh\" ; bash $(pwd)/d.sh\n", &names),
        vec![".claude/hooks/d.sh", ".claude/hooks/e.sh"]
    );
    // Not a reference: comment line, another folder, longer name, extension.
    assert!(files_referenced_in("  # bash .claude/hooks/a.sh\n", &names).is_empty());
    assert!(files_referenced_in("run: bash scripts/doctor.sh\n", &names).is_empty());
    assert!(files_referenced_in("run: bash scripts/tv-tunnel/doctor.sh\n", &names).is_empty());
    assert!(
        files_referenced_in("bash .claude/hooks/c.selftest.sh\n", &names)
            .iter()
            .all(|h| h != ".claude/hooks/c.sh")
    );
    assert!(files_referenced_in("cat e.sh.bak; bash ee.sh; bash xe.sh\n", &names).is_empty());
    // A sentence-ending dot still counts as the name.
    assert_eq!(
        files_referenced_in("echo \"see e.sh.\"\n", &names),
        vec![".claude/hooks/e.sh"]
    );
    // Closure: a workflow runs a.sh and c.selftest.sh; c.selftest.sh runs c.sh,
    // which runs d.sh. b.sh is named only in a comment of a.sh.
    let workflows = vec![(
        ".github/workflows/x.yml".to_string(),
        "      - run: bash .claude/hooks/a.sh\n      - run: bash .claude/hooks/c.selftest.sh\n"
            .to_string(),
    )];
    assert_eq!(
        hooks_run_by_workflows(&workflows, &hooks, &[]),
        vec![
            ".claude/hooks/a.sh",
            ".claude/hooks/c.selftest.sh",
            ".claude/hooks/c.sh",
            ".claude/hooks/d.sh",
        ]
    );
    // Through a non-hook shell file: a workflow runs `scripts/gate.sh`, which
    // runs `scripts/lib/inner.sh`, which runs hook e.sh. A script no workflow
    // reaches (`scripts/idle.sh`) adds nothing, and a script is never returned.
    let scripts: Vec<(String, String)> = vec![
        (
            "scripts/gate.sh".into(),
            "# bash .claude/hooks/b.sh\nbash \"$(dirname \"$0\")/lib/inner.sh\"\n".into(),
        ),
        (
            "scripts/lib/inner.sh".into(),
            "bash \"$ROOT/.claude/hooks/e.sh\"\n".into(),
        ),
        ("scripts/idle.sh".into(), "bash .claude/hooks/b.sh\n".into()),
    ];
    let via_script = vec![(
        ".github/workflows/y.yml".to_string(),
        "      - run: bash scripts/gate.sh\n".to_string(),
    )];
    assert_eq!(
        hooks_run_by_workflows(&via_script, &hooks, &scripts),
        vec![".claude/hooks/e.sh"]
    );
    // Without the script texts the hook is not reachable: the closure is what
    // finds it.
    assert!(hooks_run_by_workflows(&via_script, &hooks, &[]).is_empty());
    // CI definitions: workflows and local composite actions, nothing else.
    assert!(is_ci_definition(".github/workflows/ci.yml"));
    assert!(is_ci_definition(".github/workflows/ci.yaml"));
    assert!(is_ci_definition(".github/actions/setup/action.yml"));
    assert!(is_ci_definition(".github/actions/a/b/action.yaml"));
    assert!(!is_ci_definition(".github/actions/setup/notes.yml"));
    assert!(!is_ci_definition(".github/dependabot.yml"));
    assert!(!is_ci_definition(".github/workflows/README.md"));
    // A hook named by a composite action counts like one named by a workflow.
    let action = vec![(
        ".github/actions/gate/action.yml".to_string(),
        "    - shell: bash\n      run: ${{ github.action_path }}/../../../.claude/hooks/e.sh\n"
            .to_string(),
    )];
    assert_eq!(
        hooks_run_by_workflows(&action, &hooks, &[]),
        vec![".claude/hooks/e.sh"]
    );
    // Pins: exact match passes; one line more or one line less both fail.
    let lines = vec![(".claude/hooks/a.sh".to_string(), 10_usize)];
    assert!(off_pin(&lines, &[(".claude/hooks/a.sh", 10)]).is_empty());
    assert_eq!(off_pin(&lines, &[(".claude/hooks/a.sh", 9)]).len(), 1);
    assert_eq!(off_pin(&lines, &[(".claude/hooks/a.sh", 11)]).len(), 1);
    // A pin for a file that is gone reads as 0 lines and fails.
    assert_eq!(
        off_pin(&lines, &[(".claude/hooks/gone.sh", 5)]),
        vec![(".claude/hooks/gone.sh".to_string(), 0, 5)]
    );
}

/// Every systemd unit in the repo, wherever it lives. Until 2026-10-20 the scan
/// read `deploy/systemd/` only, so `scripts/tv-tunnel/tickvault-tunnel.service`
/// (run as root on the server) could gain a shell `Exec*=` line unseen (audit
/// plan D1). The listing is `all_files()`: tracked plus untracked-not-ignored,
/// so `target/`, `.git/` and other sessions' ignored worktrees are skipped.
fn systemd_units() -> Vec<String> {
    all_files()
        .into_iter()
        .filter(|p| p.ends_with(".service"))
        .collect()
}

#[test]
fn every_systemd_unit_is_scanned() {
    let units = systemd_units();
    for want in [
        "deploy/systemd/tickvault.service",
        "scripts/tv-tunnel/tickvault-tunnel.service",
    ] {
        assert!(
            units.iter().any(|u| u == want),
            "systemd scan did not find `{want}` (found {units:?}); the scan is broken"
        );
    }
}

#[test]
fn systemd_units_never_add_shell() {
    let units = systemd_units();
    assert!(
        !units.is_empty(),
        "no systemd units found; the scan is broken"
    );
    let budget_names: Vec<&str> = SYSTEMD_SHELL_EXEC_BUDGET.iter().map(|(p, _)| *p).collect();
    assert_sorted_unique(&budget_names, "SYSTEMD_SHELL_EXEC_BUDGET");
    let mut drift = Vec::new();
    for unit in &units {
        let text = read_listed(unit);
        let got = count_shell_exec_lines(&text);
        let want = SYSTEMD_SHELL_EXEC_BUDGET
            .iter()
            .find(|(p, _)| p == unit)
            .map_or(0, |(_, n)| *n);
        if got != want {
            drift.push((unit.clone(), got, want));
        }
    }
    for (p, _) in SYSTEMD_SHELL_EXEC_BUDGET {
        if !units.iter().any(|u| u == p) {
            drift.push(((*p).to_string(), 0, usize::MAX));
        }
    }
    assert!(
        drift.is_empty(),
        "systemd shell Exec lines drifted (unit, found, pinned): {drift:?}. A rise is \
         forbidden (call a Rust subcommand instead); a fall lowers the pin in this PR; \
         a pin for a missing unit is removed."
    );
}

// ============================ SELF-TESTS ============================

#[test]
fn shell_budget_guard_self_test() {
    // is_shell_file: by name and by shebang.
    assert!(is_shell_file("a/b.sh", ""));
    assert!(is_shell_file("deploy/x.sh.tftpl", ""));
    assert!(is_shell_file(
        "scripts/git-hooks/pre-push",
        "#!/bin/bash\necho\n"
    ));
    assert!(is_shell_file("x", "#!/usr/bin/env -S bash -e\n"));
    assert!(is_shell_file("x", "#!/bin/dash\n"));
    assert!(is_shell_file("x", "#!/usr/bin/env zsh\n"));
    assert!(!is_shell_file("x.rs", "fn main() {}\n"));
    assert!(
        !is_shell_file("x", "echo\n#!/bin/bash\n"),
        "shebang must be line 1"
    );
    assert!(!is_shell_file("x.tftpl", "#cloud-config\n"));

    // unlisted / stale / ceiling.
    let found = vec!["a.sh".to_string(), "b.sh".to_string()];
    assert_eq!(
        unlisted_shell_files(&found, &["a.sh"], &[]),
        vec!["b.sh".to_string()]
    );
    assert!(unlisted_shell_files(&found, &["a.sh"], &[("b.sh", 1)]).is_empty());
    assert_eq!(
        stale_entries(&found, &["a.sh", "gone.sh"], &[]),
        vec!["gone.sh".to_string()]
    );
    assert_eq!(
        stale_entries(&found, &[], &[("b.sh", 1), ("old.sh", 1)]),
        vec!["old.sh".to_string()]
    );
    let lines = vec![("a.sh".to_string(), 10), ("b.sh".to_string(), 5)];
    assert_eq!(
        over_ceiling(&lines, &[("a.sh", 9), ("b.sh", 5)]),
        vec![("a.sh".to_string(), 10, 9)]
    );
    assert!(over_ceiling(&lines, &[("a.sh", 10)]).is_empty());

    // systemd Exec lines.
    for yes in [
        "ExecStart=/opt/x/run.sh",
        "ExecStart=-/opt/x/run.sh --flag",
        "ExecStartPre=-/bin/bash /opt/x/ensure",
        "ExecStart=-/bin/sh -c 'modprobe x'",
        "ExecStop=+/usr/bin/env bash -c true",
        "ExecStart=@/bin/sh sh -c true",
        "  ExecStartPost=/usr/bin/dash /x",
    ] {
        assert!(exec_line_runs_shell(yes), "should count: {yes}");
    }
    for no in [
        "ExecStart=/opt/tickvault/bin/tickvault",
        "ExecStart=-/sbin/ethtool -G ens34 rx 8192",
        "ExecStart=/usr/bin/install -m 0644 a.sh /etc/a.sh",
        "# ExecStart=/bin/bash x",
        "Environment=SHELL=/bin/bash",
        "ExecStart=",
    ] {
        assert!(!exec_line_runs_shell(no), "should not count: {no}");
    }
    let unit =
        "[Service]\nExecStart=/bin/sh \\\n  -c 'x'\nExecStart=/opt/bin/app\n# ExecStart=/x.sh\n";
    assert_eq!(count_shell_exec_lines(unit), 1);
}

// ======================= EMBEDDED SHELL + AWK/JQ (2026-10-04) =======================
//
// Audit findings M5 and L8 (2026-10-04). The four tests above budget shell
// FILES. Two places run root shell on the production server without being a
// shell file, and two text languages ran with no count at all:
//
// - M5a: the operator console Lambda sends shell over SSM, written as Rust
//   string constants. `console_embedded_shell_never_grows` pins the physical
//   lines and bytes of every string literal in those source files.
// - M5b: workflow steps send shell over SSM as `--parameters 'commands=[…]'`.
//   `ssm_workflow_shell_never_grows` pins, per workflow file, the number of
//   command elements and their bytes, and fails when an `ssm send-command`
//   carries no parseable `commands=[…]` payload (shell hidden in a variable
//   or a file would otherwise escape the count).
// - L8: `awk` and `jq` are deliberately not banned (`rust_only_guard.rs`
//   NODE_FAMILY docblock: jq runs the All Green verdict, merge-gate-lock
//   §5.1), but nothing counted them. `awk_jq_usage_never_grows` pins, per
//   file, the word occurrences of `awk`/`gawk`/`mawk`/`jq` (and `--jq`) on
//   non-comment lines of every non-Rust, non-doc file, and inside string
//   literals of production Rust (`crates/*/src`, `crates/*/build.rs`).
//   `all_green_jq_program_never_grows` pins the All Green jq program's lines.
//   A `*.awk` / `*.jq` program file is forbidden outright.
//
// Every number is a CEILING: it may stay level or fall, and may be lowered
// in any PR. Since 2026-12-24 a fall in the two SSM tables must also lower the
// row in the same PR (`root_shell_ceilings_have_no_slack`). Raising one needs
// a dated operator quote in the rust-only lock (§0.10) first. A file that leaves the tree must leave its row.
//
// HONEST LIMITS, stated rather than hidden:
// - The console shell is NOT moved to Rust here; it is frozen. Porting it is
//   the remaining work (rust-only lock §0.10).
// - `operator_control.rs` also builds a few short shell lines with
//   `.to_string()` / `format!` next to its HTML and messages; its string
//   literals are not counted here because most of them are not shell.
// - Rust literals are read up to the first `#[cfg(test)]` line; a string
//   after that line in production code would not be counted.
// - awk/jq counting is by word: `${AWK}` through a variable, or a name split
//   across quotes, is not seen. Comment lines (`#`, `//`) are skipped,
//   except a `#!` shebang on line 1.

/// Console Lambda sources whose string literals are SSM shell:
/// `(path, physical lines, bytes)` ceilings measured 2026-10-04.
/// 2026-12-24: 537 / 34,447 → 302 / 21,861 and 1,819 → 1,807 bytes. The SEBI
/// save step had become one shared constant and the ceiling stayed behind, so
/// 235 lines of new root shell would have passed. `root_shell_ceilings_have_no_slack`
/// now holds each ceiling at the measured value.
/// 2026-12-24: 21,861 → 22,005 bytes, still under the 34,447 of the last
/// merged ceiling: two new audit tables joined the names a wipe keeps.
/// 2026-12-24: 302 / 22,005 → 301 / 21,967: `feed_unreadable_frames` joined
/// those names and one comment line left the shell text.
/// 2026-12-24: 21,967 → 21,985: `token_event_audit` joined those names too.
/// 2026-12-24: 21,985 → 22,002 bytes: `premarket_checks` joined them too.
const CONSOLE_SHELL_SOURCES: &[(&str, usize, usize)] = &[
    (
        "crates/aws-lambdas/src/operator_control_action_commands.rs",
        301,
        22002,
    ),
    (
        "crates/aws-lambdas/src/operator_control_commands.rs",
        27,
        1807,
    ),
];

// 2026-10-29: the one-off wipe's SSM shell row (rust-only lock §0.14) and its
// test were DELETED with the tool after the 2026-10-28 run;
// `retired_one_off_tools_stay_deleted` keeps the files out.

/// Per workflow file: `(path, SSM command elements, bytes)` ceilings,
/// measured 2026-10-04. A workflow absent here may send no SSM shell.
/// 2026-10-20: `deploy-aws.yml` 95 / 11,980 → 94 / 11,907 (measured exactly):
/// its two `systemctl enable` elements became one that also names
/// `tickvault-holiday-gate`, which the deploy copied but never enabled
/// (−1 element, −1 byte from the measured 11,979; the old row carried one
/// byte of slack), and that unit's copy lost its `if [ -f … ]`
/// wrapper so a missing file fails the deploy instead of silently failing
/// the combined enable (−71 bytes).
/// 2026-12-24: `deploy-aws.yml` 94 / 11,907 → 85 / 11,574 (measured exactly):
/// the rollback's eight shell elements became one call of the Rust restore
/// tool, and the unconditional `bin/tickvault.backup` copy went.
/// 2026-12-24: the other three rows lowered to what they measure.
/// 2026-12-24: `aws-control.yml` 1,463 → 1,455 bytes: restart-app enables the
/// service again, paid for by dropping stream redirects the status step never
/// read.
/// 2026-12-25: `deploy-aws.yml` 85 / 11,574 → 82 / 11,525 (lowered with the
/// owner's yes): the clean-up lines of the retired sidecar went, and the time
/// limits and the server's own clock check came in.
/// 2026-12-30 (Wave 55): `downsize-instance.yml` 3,417 → 3,416 bytes:
/// scoped `tv-questdb` Compose retry with bounded timeouts, `planned-restart.marker`,
/// and 750 s restart poll fit inside 29 elements with 1 byte less shell.
const SSM_WORKFLOW_SHELL_BUDGET: &[(&str, usize, usize)] = &[
    (".github/workflows/aws-control.yml", 18, 1455),
    (".github/workflows/deploy-aws.yml", 82, 11525),
    (".github/workflows/downsize-instance.yml", 29, 3416),
    (".github/workflows/grow-ebs-volume.yml", 9, 352),
];

/// Per file: awk/jq word-occurrence ceilings, measured 2026-10-04. A file
/// absent here may use neither.
/// 2026-10-09: the `emergency-fs-recover.yml` row (1) is removed; its one
/// `awk` built the market-data drop list, which went with stress-audit RO-1.
const AWK_JQ_BUDGET: &[(&str, usize)] = &[
    (".claude/hooks/auto-save-remote.sh", 1),
    (".claude/hooks/banned-pattern-scanner.sh", 1),
    (".claude/hooks/block-bypass.sh", 1),
    (".claude/hooks/block-env-files.sh", 2),
    (".claude/hooks/boot-symmetry-guard.sh", 1),
    (".claude/hooks/data-integrity-guard.sh", 1),
    (".claude/hooks/dedup-latency-scanner.sh", 1),
    (".claude/hooks/financial-test-guard.sh", 1),
    (".claude/hooks/hot-path-scanner-selftest.sh", 1),
    (".claude/hooks/notification-log.sh", 2),
    (".claude/hooks/permission-audit-log.sh", 2),
    (".claude/hooks/plan-gate.sh", 1),
    (".claude/hooks/plan-verify.sh", 1),
    (".claude/hooks/post-edit-rustfmt.sh", 1),
    (".claude/hooks/post-push-sync.sh", 5),
    (".claude/hooks/pre-commit-gate.sh", 4),
    (".claude/hooks/pre-merge-gate.sh", 4),
    (".claude/hooks/pre-pr-gate.sh", 7),
    (".claude/hooks/pre-push-gate.sh", 2),
    (".claude/hooks/pre-tool-dispatch.sh", 1),
    (".claude/hooks/scoped-test-runner.sh", 2),
    (".claude/hooks/session-auto-health.sh", 1),
    (".claude/hooks/session-context-brief.sh", 2),
    (".claude/hooks/session-sanity.sh", 3),
    (".claude/hooks/stop-failure-alert.sh", 2),
    (".claude/hooks/stop-grill-reminder.sh", 1),
    (".claude/hooks/user-prompt-validate.sh", 1),
    (".claude/plans/friday-may-15-mega/scripts/recover.sh", 3),
    (".claude/settings.json", 1),
    (".claude/statusline.sh", 7),
    (".github/workflows/auto-merge.yml", 4),
    (".github/workflows/aws-control.yml", 6),
    (".github/workflows/ci.yml", 4),
    (".github/workflows/deploy-aws-after-close.yml", 2),
    (".github/workflows/deploy-aws.yml", 4),
    (".github/workflows/downsize-instance.yml", 4),
    (".github/workflows/fuzz.yml", 4),
    (".github/workflows/local-branch-sync.yml", 1),
    (".github/workflows/mutation.yml", 1),
    (".github/workflows/postmerge-catchup.yml", 4),
    ("Makefile", 16),
    (
        "crates/aws-lambdas/src/operator_control_action_commands.rs",
        4,
    ),
    ("crates/aws-lambdas/src/operator_control_commands.rs", 2),
    ("deploy/aws/terraform/user-data.sh.tftpl", 1),
    ("scripts/all-green-equivalence-matrix.sh", 4),
    ("scripts/aws-one-shot-bootstrap.sh", 4),
    ("scripts/aws-upgrade-instance.sh", 4),
    ("scripts/bench-gate.sh", 3),
    ("scripts/claude-session-bootstrap.sh", 3),
    ("scripts/count-current-expiry-universe.sh", 1),
    ("scripts/coverage-gate.sh", 2),
    ("scripts/diagnose-write-amplification.sh", 1),
    ("scripts/notify-telegram.sh", 2),
    ("scripts/questdb-console-gate-matrix.sh", 2),
    ("scripts/register-dhan-ip.sh", 9),
    ("scripts/setup-observability.sh", 6),
    ("scripts/test-register-dhan-ip.sh", 1),
    ("scripts/triage/verify.sh", 2),
    ("scripts/tv-tunnel/doctor.sh", 1),
    ("scripts/tv-tunnel/install-aws.sh", 1),
    ("scripts/tv-tunnel/install-mac.sh", 1),
    ("scripts/validate-deploy-ssm-quoting.sh", 2),
];

/// Lines of the All Green jq program in `ci.yml` (between `jq -rn '` and the
/// closing `')`), measured 2026-10-04. Owner-approved (merge-gate-lock §5.1);
/// frozen here, never edited by this guard.
const ALL_GREEN_JQ_PROGRAM_LINES: usize = 21;

/// The awk/jq words counted.
const AWK_JQ_WORDS: &[&str] = &["awk", "gawk", "mawk", "jq"];

/// Classifies every byte of Rust source `src` as code (0), comment (1), or
/// string/char literal (2), handling line comments, nested block comments,
/// raw/byte strings, and char literals without mistaking lifetimes for chars.
fn classify_rust_bytes(src: &str) -> Vec<u8> {
    let b = src.as_bytes();
    let n = b.len();
    let mut cls = vec![0u8; n];
    let mut i = 0usize;
    while i < n {
        let ch = b[i];
        if ch == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < n && b[i] != b'\n' {
                cls[i] = 1;
                i += 1;
            }
            continue;
        }
        if ch == b'/' && b.get(i + 1) == Some(&b'*') {
            let mut depth = 0usize;
            while i < n {
                if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    cls[i] = 1;
                    cls[i + 1] = 1;
                    i += 2;
                    continue;
                }
                if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    depth = depth.saturating_sub(1);
                    cls[i] = 1;
                    cls[i + 1] = 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                cls[i] = 1;
                i += 1;
            }
            continue;
        }
        let prev_ident = i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        if !prev_ident && (ch == b'r' || (ch == b'b' && b.get(i + 1) == Some(&b'r'))) {
            let r_at = if ch == b'b' { i + 1 } else { i };
            let mut j = r_at + 1;
            while j < n && b[j] == b'#' {
                j += 1;
            }
            if b.get(j) == Some(&b'"') {
                let hashes = j - r_at - 1;
                j += 1;
                let mut end = n;
                while j < n {
                    if b[j] == b'"' && (1..=hashes).all(|h| b.get(j + h) == Some(&b'#')) {
                        end = j + 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                for slot in cls.iter_mut().take(end).skip(i) {
                    *slot = 2;
                }
                i = end;
                continue;
            }
        }
        if ch == b'"' || (!prev_ident && ch == b'b' && b.get(i + 1) == Some(&b'"')) {
            let start = i;
            i += if ch == b'b' { 2 } else { 1 };
            while i < n {
                if b[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if b[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let end = i.min(n);
            for slot in cls.iter_mut().take(end).skip(start) {
                *slot = 2;
            }
            continue;
        }
        if ch == b'\'' {
            let is_char = if b.get(i + 1) == Some(&b'\\') {
                true
            } else if let Some(c) = src[i + 1..].chars().next() {
                let close = i + 1 + c.len_utf8();
                b.get(close) == Some(&b'\'')
            } else {
                false
            };
            if is_char {
                let start = i;
                i += 1;
                while i < n {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == b'\'' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let end = i.min(n);
                for slot in cls.iter_mut().take(end).skip(start) {
                    *slot = 2;
                }
                continue;
            }
        }
        i += 1;
    }
    cls
}

/// Strips whole-file `#![cfg(test)]` and every `#[cfg(test)]`-gated Rust item
/// or block using brace/paren/bracket-balanced lexing over code tokens only, so
/// production code appearing AFTER an inline `#[cfg(test)]` block or helper is
/// STILL budgeted.
fn strip_cfg_test_blocks(src: &str) -> String {
    let b = src.as_bytes();
    let n = b.len();
    let cls = classify_rust_bytes(src);
    let skip_trivia = |mut idx: usize| -> usize {
        while idx < n && (cls[idx] == 1 || (cls[idx] == 0 && b[idx].is_ascii_whitespace())) {
            idx += 1;
        }
        idx
    };
    let read_bracket_attr = |start: usize, bang: bool| -> Option<(usize, Vec<u8>)> {
        let mut p = start + 1;
        if bang {
            if b.get(p) != Some(&b'!') || cls[p] != 0 {
                return None;
            }
            p += 1;
        }
        p = skip_trivia(p);
        if p >= n || cls[p] != 0 || b[p] != b'[' {
            return None;
        }
        let mut depth = 1usize;
        let mut q = p + 1;
        while q < n && depth > 0 {
            if cls[q] == 0 {
                if b[q] == b'[' {
                    depth += 1;
                } else if b[q] == b']' {
                    depth -= 1;
                }
            }
            q += 1;
        }
        let compact: Vec<u8> = (start..q)
            .filter(|&k| cls[k] == 0 && !b[k].is_ascii_whitespace())
            .map(|k| b[k])
            .collect();
        Some((q, compact))
    };

    // File-level inner `#![cfg(test)]` marks the whole file as test-only, even
    // when preceded by other inner attributes such as `#![allow(...)]`.
    let mut inner = skip_trivia(0);
    while inner < n && cls[inner] == 0 && b[inner] == b'#' {
        let Some((next_inner, compact)) = read_bracket_attr(inner, true) else {
            break;
        };
        if compact == b"#![cfg(test)]" {
            return String::new();
        }
        inner = skip_trivia(next_inner);
    }

    let mut out = Vec::with_capacity(n);
    let mut i = 0usize;
    while i < n {
        if cls[i] == 0
            && b[i] == b'#'
            && let Some((q, compact)) = read_bracket_attr(i, false)
            && compact == b"#[cfg(test)]"
        {
            // Skip chained outer attributes on the same gated item.
            let mut cur = skip_trivia(q);
            while cur < n && cls[cur] == 0 && b[cur] == b'#' {
                if let Some((next_q, _)) = read_bracket_attr(cur, false) {
                    cur = skip_trivia(next_q);
                } else {
                    break;
                }
            }
            // Consume the gated item (brace-balanced block or `;`-terminated item).
            let mut brace_d = 0usize;
            let mut paren_d = 0usize;
            let mut brack_d = 0usize;
            let mut saw_brace = false;
            while cur < n {
                if cls[cur] == 0 {
                    match b[cur] {
                        b'{' => {
                            brace_d += 1;
                            saw_brace = true;
                        }
                        b'}' => {
                            brace_d = brace_d.saturating_sub(1);
                            if saw_brace && brace_d == 0 && paren_d == 0 && brack_d == 0 {
                                cur += 1;
                                let nxt = skip_trivia(cur);
                                if nxt < n && cls[nxt] == 0 && b[nxt] == b';' {
                                    cur = nxt + 1;
                                }
                                break;
                            }
                        }
                        b'(' => paren_d += 1,
                        b')' => paren_d = paren_d.saturating_sub(1),
                        b'[' => brack_d += 1,
                        b']' => brack_d = brack_d.saturating_sub(1),
                        b';' if brace_d == 0 && paren_d == 0 && brack_d == 0 => {
                            cur += 1;
                            break;
                        }
                        _ => {}
                    }
                }
                cur += 1;
            }
            i = cur;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).expect("stripped Rust source remains valid UTF-8")
}

/// Production code of a Rust source file: all `#[cfg(test)]` items/blocks
/// stripped via brace-balanced lexing, preserving production code after them.
fn production_region(src: &str) -> String {
    strip_cfg_test_blocks(src)
}

/// The contents of every string literal in Rust source (plain, raw, byte),
/// as written. Comments and char literals are skipped. Returns `None` when a
/// literal or block comment is unterminated (fail closed).
fn rust_string_literals(src: &str) -> Option<Vec<String>> {
    let c: Vec<char> = src.chars().collect();
    let ident = |ch: char| ch.is_alphanumeric() || ch == '_';
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < c.len() {
        let ch = c[i];
        // Comments.
        if ch == '/' && c.get(i + 1) == Some(&'/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && c.get(i + 1) == Some(&'*') {
            let mut depth = 1usize;
            i += 2;
            while depth > 0 {
                match (c.get(i), c.get(i + 1)) {
                    (Some('/'), Some('*')) => {
                        depth += 1;
                        i += 2;
                    }
                    (Some('*'), Some('/')) => {
                        depth -= 1;
                        i += 2;
                    }
                    (Some(_), _) => i += 1,
                    (None, _) => return None,
                }
            }
            continue;
        }
        // Char literal or lifetime.
        if ch == '\'' {
            if c.get(i + 1) == Some(&'\\') {
                i += 2;
                while i < c.len() && c[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if c.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
            }
            continue;
        }
        // Raw string: `r#*"` (optionally `br`), not inside an identifier.
        let raw_start = ch == 'r' && {
            let prev = i.checked_sub(1).map(|p| c[p]);
            let prev_ok = match prev {
                None => true,
                Some('b') => i.checked_sub(2).map(|p| c[p]).is_none_or(|pp| !ident(pp)),
                Some(p) => !ident(p),
            };
            let mut j = i + 1;
            while c.get(j) == Some(&'#') {
                j += 1;
            }
            prev_ok && c.get(j) == Some(&'"')
        };
        if raw_start {
            let mut j = i + 1;
            let mut hashes = 0usize;
            while c[j] == '#' {
                hashes += 1;
                j += 1;
            }
            let start = j + 1;
            let mut k = start;
            loop {
                if k >= c.len() {
                    return None;
                }
                if c[k] == '"' && (1..=hashes).all(|h| c.get(k + h) == Some(&'#')) {
                    break;
                }
                k += 1;
            }
            out.push(c[start..k].iter().collect());
            i = k + 1 + hashes;
            continue;
        }
        if ch == '"' {
            let start = i + 1;
            let mut k = start;
            loop {
                match c.get(k) {
                    None => return None,
                    Some('\\') => k += 2,
                    Some('"') => break,
                    Some(_) => k += 1,
                }
            }
            out.push(c[start..k].iter().collect());
            i = k + 1;
            continue;
        }
        i += 1;
    }
    Some(out)
}

/// `(physical lines, bytes)` of the string literals in a Rust source region.
fn literal_lines_and_bytes(literals: &[String]) -> (usize, usize) {
    literals
        .iter()
        .filter(|s| !s.is_empty())
        .fold((0, 0), |(l, b), s| (l + s.split('\n').count(), b + s.len()))
}

/// True for a comment line in shell / YAML / TOML / Makefile / Rust.
fn is_comment_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('#') || t.starts_with("//")
}

/// The JSON-string elements of every `commands=[…]` SSM payload, skipping
/// comment lines. `None` when a payload is unterminated (fail closed).
fn ssm_payloads(text: &str) -> Option<Vec<Vec<String>>> {
    let cleaned: String = text
        .split_inclusive('\n')
        .map(|l| if is_comment_line(l) { "\n" } else { l })
        .collect();
    let c: Vec<char> = cleaned.chars().collect();
    let mut payloads = Vec::new();
    let mut i = 0usize;
    while i < c.len() {
        // SCOPE FIX (2026-10-26, audit plan item J5): the JSON form
        // `--parameters '{"commands":["…"]}'` is a payload too, not only the
        // shorthand `commands=[…]`. `payload_open` accepts both, with
        // whitespace around the `:` or `=`.
        let Some(open) = payload_open(&c, i) else {
            i += 1;
            continue;
        };
        let mut k = open;
        let mut elems = Vec::new();
        loop {
            match c.get(k) {
                None => return None,
                Some(']') => break,
                Some('"') => {
                    let start = k + 1;
                    let mut e = start;
                    loop {
                        match c.get(e) {
                            None => return None,
                            Some('\\') => e += 2,
                            Some('"') => break,
                            Some(_) => e += 1,
                        }
                    }
                    elems.push(c[start..e].iter().collect());
                    k = e + 1;
                }
                Some(_) => k += 1,
            }
        }
        payloads.push(elems);
        i = k + 1;
    }
    Some(payloads)
}

/// When `commands` starts at `c[i]` and is followed by an optional closing
/// `"`, optional whitespace, `=` or `:`, optional whitespace and `[`, the
/// index just past that `[`. The word must start a token (`subcommands=[` is
/// not a payload).
///
/// HONEST LIMIT: the JSON form escaped inside a double-quoted shell string
/// (`"{\"commands\":[…]}"`) does not parse; it then counts as a send with no
/// payload, which fails the budget test (closed, not open).
fn payload_open(c: &[char], i: usize) -> Option<usize> {
    let word: Vec<char> = "commands".chars().collect();
    if *c.get(i..i + word.len())? != word[..] {
        return None;
    }
    if i > 0 && (c[i - 1].is_alphanumeric() || c[i - 1] == '_') {
        return None;
    }
    let mut k = i + word.len();
    if c.get(k) == Some(&'"') {
        k += 1;
    }
    while c.get(k).is_some_and(|ch| *ch == ' ' || *ch == '\t') {
        k += 1;
    }
    if !matches!(c.get(k), Some('=') | Some(':')) {
        return None;
    }
    k += 1;
    while c.get(k).is_some_and(|ch| ch.is_whitespace()) {
        k += 1;
    }
    (c.get(k) == Some(&'[')).then_some(k + 1)
}

/// Text with every backslash-continued line joined to the next, comment
/// lines dropped first.
///
/// SCOPE FIX (2026-10-26, audit plan item J5): `aws ssm \` on one line and
/// `send-command …` on the next is one command, and the per-line scan
/// counted zero sends for it.
fn join_continuations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        if is_comment_line(line) {
            out.push('\n');
            continue;
        }
        match line.trim_end().strip_suffix('\\') {
            Some(head) => {
                out.push_str(head);
                out.push(' ');
            }
            None => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// `ssm send-command` invocations on non-comment lines, after joining
/// continued lines and collapsing whitespace, so `aws ssm \` + `send-command`
/// and `aws  ssm   send-command` each count once.
fn count_ssm_send_commands(text: &str) -> usize {
    join_continuations(text)
        .lines()
        .map(|l| {
            l.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .matches("ssm send-command")
                .count()
        })
        .sum()
}

/// Whole-word awk/jq occurrences in one line (`--jq` counts; `x.jq`, `jq_x`,
/// `gawk`'s inner `awk` do not double count).
fn count_awk_jq_in_line(line: &str) -> usize {
    let bytes = line.as_bytes();
    let mut hits = 0usize;
    for word in AWK_JQ_WORDS {
        let mut from = 0usize;
        while let Some(rel) = line[from..].find(word) {
            let at = from + rel;
            let end = at + word.len();
            let after_ok = bytes
                .get(end)
                .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-'));
            let before_ok = match at.checked_sub(1).map(|p| bytes[p]) {
                None => true,
                Some(b'-') => at >= 2 && &line[at - 2..at] == "--",
                Some(b) => !(b.is_ascii_alphanumeric() || b == b'_' || b == b'.'),
            };
            if after_ok && before_ok {
                hits += 1;
            }
            from = end;
        }
    }
    hits
}

/// awk/jq occurrences in a non-Rust file: non-comment lines, plus a line-1
/// shebang.
fn count_awk_jq_text(text: &str) -> usize {
    text.lines()
        .enumerate()
        .filter(|(n, l)| !is_comment_line(l) || (*n == 0 && l.starts_with("#!")))
        .map(|(_, l)| count_awk_jq_in_line(l))
        .sum()
}

/// awk/jq occurrences inside string literals of a production Rust region.
fn count_awk_jq_rust(src: &str) -> Option<usize> {
    let prod = production_region(src);
    let lits = rust_string_literals(&prod)?;
    Some(
        lits.iter()
            .flat_map(|s| s.lines())
            .map(count_awk_jq_in_line)
            .sum(),
    )
}

/// Lines of the All Green jq program: the lines strictly between the one
/// holding `verdict="$(jq -rn '` and the next whose trim starts with `')`.
fn all_green_jq_program_lines(ci: &str) -> Option<usize> {
    let lines: Vec<&str> = ci.lines().collect();
    let open = lines
        .iter()
        .position(|l| l.contains("verdict=\"$(jq -rn '"))?;
    let close = lines[open + 1..]
        .iter()
        .position(|l| l.trim_start().starts_with("')"))?;
    Some(close)
}

/// `(path, value, ceiling)` rows over their ceiling, plus rows for measured
/// files that have no ceiling (`ceiling = 0`).
fn over_budget(
    measured: &[(String, usize)],
    budget: &[(&str, usize)],
) -> Vec<(String, usize, usize)> {
    measured
        .iter()
        .filter_map(|(p, n)| {
            let cap = budget
                .iter()
                .find(|(b, _)| *b == p.as_str())
                .map_or(0, |(_, c)| *c);
            (*n > cap).then(|| (p.clone(), *n, cap))
        })
        .collect()
}

/// Budget rows whose file has gone, or now measures zero.
fn stale_budget_rows(measured: &[(String, usize)], budget: &[(&str, usize)]) -> Vec<String> {
    budget
        .iter()
        .filter(|(b, _)| !measured.iter().any(|(p, n)| p == b && *n > 0))
        .map(|(b, _)| (*b).to_string())
        .collect()
}

fn is_production_rust(p: &str) -> bool {
    if !has_suffix_ci(p, ".rs") {
        return false;
    }
    if p == "build.rs" || p.ends_with("/build.rs") {
        return !p.contains("/tests/");
    }
    (p.starts_with("crates/") || p.starts_with("scripts/dep-freshness/")) && p.contains("/src/")
}

#[test]
fn console_embedded_shell_never_grows() {
    let names: Vec<&str> = CONSOLE_SHELL_SOURCES.iter().map(|r| r.0).collect();
    assert_sorted_unique(&names, "CONSOLE_SHELL_SOURCES");
    assert_eq!(
        names.len(),
        2,
        "both console shell sources must stay listed"
    );
    let mut report = Vec::new();
    let mut over = Vec::new();
    for (path, max_lines, max_bytes) in CONSOLE_SHELL_SOURCES {
        let src = read_text(path)
            .unwrap_or_else(|| panic!("console shell source `{path}` is gone: remove its row"));
        let prod = production_region(&src);
        let lits = rust_string_literals(&prod)
            .unwrap_or_else(|| panic!("`{path}`: unterminated literal or comment"));
        let (lines, bytes) = literal_lines_and_bytes(&lits);
        // Anti-vacuity: every listed file carries shell today.
        assert!(
            lines > 10,
            "`{path}`: only {lines} literal lines; the lexer is broken"
        );
        report.push(format!("    (\"{path}\", {lines}, {bytes}),"));
        if lines > *max_lines || bytes > *max_bytes {
            over.push((path.to_string(), lines, *max_lines, bytes, *max_bytes));
        }
    }
    assert!(
        over.is_empty(),
        "console SSM shell grew (path, lines, ceiling, bytes, ceiling): {over:?}. \
         Write the new step in Rust (a `tickvault-host` subcommand) instead. \
         Measured now:\n{}",
        report.join("\n")
    );
}

/// One-off tools that ran and were deleted, per rust-only lock §0.13 and
/// §0.14 ("removed after the run"): the 2026-10-22 rebuild and the market-data
/// wipe both ran on 2026-10-28, and each tool, box subcommand, SSM shell,
/// workflow (and the wipe's IAM role file) was deleted in the next PR. With
/// them went the storage crate's rebuild copy module, which only they used.
/// Each path here must stay absent, and `crates/app/Cargo.toml` must declare
/// no bin by either tool's name, so a deleted SSM sender cannot come back
/// unbudgeted. Re-adding one needs a fresh dated quote in the rust-only lock.
const RETIRED_ONE_OFF_PATHS: &[&str] = &[
    ".github/workflows/day-repair-2026-11-20.yml",
    ".github/workflows/rebuild-2026-10-22.yml",
    ".github/workflows/wipe-2026-10-31.yml",
    "crates/app/src/bin/rebuild_2026_10_22.rs",
    "crates/app/src/bin/tv_day_repair_2026_11_20.rs",
    "crates/app/src/bin/wipe_2026_10_31.rs",
    "crates/app/src/day_repair_ssm.rs",
    "crates/app/src/rebuild_2026_10_22.rs",
    "crates/app/src/rebuild_box.rs",
    "crates/app/src/rebuild_ssm.rs",
    "crates/app/src/wipe_2026_10_31.rs",
    "crates/app/src/wipe_box.rs",
    "crates/app/src/wipe_ssm.rs",
    "crates/storage/src/rebuild_copy.rs",
    "deploy/aws/terraform/wipe-2026-10-31.tf",
];

#[test]
fn retired_one_off_tools_stay_deleted() {
    assert_sorted_unique(RETIRED_ONE_OFF_PATHS, "RETIRED_ONE_OFF_PATHS");
    let present: Vec<&str> = RETIRED_ONE_OFF_PATHS
        .iter()
        .copied()
        .filter(|p| repo_root().join(p).exists())
        .collect();
    assert!(
        present.is_empty(),
        "deleted one-off rebuild/wipe files are back: {present:?}. Rust-only \
         lock §0.13/§0.14/§0.21 removed them after their runs; re-adding \
         needs a fresh dated quote there first."
    );
    let cargo = read_text("crates/app/Cargo.toml").expect("crates/app/Cargo.toml must exist");
    for bin in [
        "tv-day-repair-2026-11-20",
        "tv-rebuild-2026-10-22",
        "tv-wipe-2026-10-31",
    ] {
        assert!(
            !cargo.contains(bin),
            "crates/app/Cargo.toml declares the deleted `{bin}` bin again"
        );
    }
    let lib = read_text("crates/app/src/lib.rs").expect("crates/app/src/lib.rs must exist");
    for module in [
        "day_repair_ssm",
        "rebuild_2026_10_22",
        "rebuild_box",
        "rebuild_ssm",
        "wipe_2026_10_31",
        "wipe_box",
        "wipe_ssm",
    ] {
        assert!(
            !lib.contains(&format!("pub mod {module};")),
            "crates/app/src/lib.rs declares the deleted module `{module}` again"
        );
    }
    let storage_lib =
        read_text("crates/storage/src/lib.rs").expect("crates/storage/src/lib.rs must exist");
    assert!(
        !storage_lib.contains("pub mod rebuild_copy;"),
        "crates/storage/src/lib.rs declares the deleted module `rebuild_copy` again"
    );
}

/// Production Rust files that may SEND SSM shell, or build it for a sender.
///
/// SCOPE FIX (2026-10-26, audit plan item J5). The three ceilings above
/// bound the shell inside files someone already listed; a NEW production
/// file calling `send_command` with `AWS-RunShellScript` tripped none of
/// them. Every production file carrying an [`SSM_SENDER_MARKERS`] marker,
/// in code or in a comment, must be here. SHRINK-ONLY: a listed file that no
/// longer carries a marker must leave in the same PR, and adding a file needs
/// a dated operator quote in the rust-only lock first. Measured 2026-10-26.
const SSM_SENDER_FILES: &[&str] = &["crates/aws-lambdas/src/operator_control.rs"];

/// What marks a file as an SSM shell sender: the two shell document names,
/// the SDK call, the CLI verb, and the API action name.
///
/// HONEST LIMIT: a document name assembled from pieces, or a call through a
/// trait with another name, is not seen; `send_command` and `document_name(`
/// are the SDK spellings every sender in this tree uses.
const SSM_SENDER_MARKERS: &[&str] = &[
    "AWS-RunShellScript",
    "AWS-RunPowerShellScript",
    "send_command",
    "send-command",
    "SendCommand",
    "document_name(",
];

fn is_ssm_sender(src: &str) -> bool {
    SSM_SENDER_MARKERS.iter().any(|m| src.contains(m))
}

#[test]
fn ssm_shell_senders_are_enumerated_and_only_shrink() {
    assert_sorted_unique(SSM_SENDER_FILES, "SSM_SENDER_FILES");
    let found: Vec<String> = all_files()
        .into_iter()
        .filter(|p| is_production_rust(p))
        .filter(|p| read_text(p).is_some_and(|s| is_ssm_sender(&s)))
        .collect();
    assert!(
        found
            .iter()
            .any(|p| p == "crates/aws-lambdas/src/operator_control.rs"),
        "the SSM sender scan did not find the console Lambda; the scan is broken"
    );
    let new: Vec<&String> = found
        .iter()
        .filter(|p| !SSM_SENDER_FILES.contains(&p.as_str()))
        .collect();
    let stale: Vec<&&str> = SSM_SENDER_FILES
        .iter()
        .filter(|p| !found.iter().any(|f| f == **p))
        .collect();
    assert!(
        new.is_empty(),
        "NEW SSM SHELL SENDER(S): {new:?}. A production Rust file that sends \
         `AWS-RunShellScript` puts shell on the box outside every budget in this \
         file. Do the step in a Rust subcommand on the box instead; adding a \
         sender needs a dated quote in the rust-only lock first."
    );
    assert!(
        stale.is_empty(),
        "SHRINK THE LIST: {stale:?} no longer send SSM shell; remove them from \
         SSM_SENDER_FILES in the same PR."
    );
}

#[test]
fn ssm_sender_discovery_self_test() {
    assert!(is_ssm_sender(".document_name(\"AWS-RunShellScript\")"));
    assert!(is_ssm_sender("client.send_command().instance_ids(id)"));
    assert!(is_ssm_sender(
        "Command::new(\"aws\").args([\"ssm\", \"send-command\"])"
    ));
    assert!(is_ssm_sender("\"Action\": \"ssm:SendCommand\""));
    assert!(is_ssm_sender("doc = \"AWS-RunPowerShellScript\""));
    assert!(!is_ssm_sender("client.get_parameter().name(path)"));
    assert!(!is_ssm_sender("let commands = vec![];"));
    assert!(is_production_rust("crates/app/src/new_sender.rs"));
    assert!(is_production_rust("crates/app/build.rs"));
    assert!(!is_production_rust("crates/app/tests/x.rs"));
}

/// True for any workflow or composite action YAML under `.github/workflows/` or
/// `.github/actions/` (ASCII case-insensitive `.yml` / `.yaml`).
fn is_workflow_or_action_yaml(p: &str) -> bool {
    (p.starts_with(".github/workflows/") || p.starts_with(".github/actions/"))
        && (has_suffix_ci(p, ".yml") || has_suffix_ci(p, ".yaml"))
}

/// True for a standalone `.awk` or `.jq` program file (ASCII case-insensitive).
fn is_awk_or_jq_program_file(p: &str) -> bool {
    has_suffix_ci(p, ".awk") || has_suffix_ci(p, ".jq")
}

#[test]
fn ssm_workflow_shell_never_grows() {
    let names: Vec<&str> = SSM_WORKFLOW_SHELL_BUDGET.iter().map(|r| r.0).collect();
    assert_sorted_unique(&names, "SSM_WORKFLOW_SHELL_BUDGET");
    let workflows: Vec<String> = all_files()
        .into_iter()
        .filter(|p| is_workflow_or_action_yaml(p))
        .collect();
    assert!(
        workflows.len() > 5,
        "found only {} workflows; the scan is broken",
        workflows.len()
    );
    let mut report = Vec::new();
    let mut problems = Vec::new();
    for wf in &workflows {
        let text = read_listed(wf);
        let payloads = ssm_payloads(&text)
            .unwrap_or_else(|| panic!("`{wf}`: unterminated `commands=[` payload"));
        let sends = count_ssm_send_commands(&text);
        if payloads.len() < sends {
            problems.push(format!(
                "`{wf}`: {sends} `ssm send-command` line(s) but {} parseable `commands=[…]` \
                 payload(s); shell sent another way escapes this budget",
                payloads.len()
            ));
        }
        let elems: usize = payloads.iter().map(Vec::len).sum();
        let bytes: usize = payloads.iter().flatten().map(String::len).sum();
        if elems > 0 {
            report.push(format!("    (\"{wf}\", {elems}, {bytes}),"));
        }
        let (cap_e, cap_b) = SSM_WORKFLOW_SHELL_BUDGET
            .iter()
            .find(|r| r.0 == wf.as_str())
            .map_or((0, 0), |r| (r.1, r.2));
        if elems > cap_e || bytes > cap_b {
            problems.push(format!(
                "`{wf}`: {elems} SSM command element(s) / {bytes} bytes over ceiling {cap_e} / {cap_b}"
            ));
        }
    }
    for name in &names {
        if !workflows.iter().any(|w| w == name) {
            problems.push(format!("`{name}` is gone: remove its row"));
        }
    }
    assert!(
        !report.is_empty(),
        "no SSM shell found in any workflow; the parser is broken"
    );
    assert!(
        problems.is_empty(),
        "SSM shell budget broken:\n{}\nPut the new step in Rust (a `tickvault-host` \
         subcommand) and call that. Measured now:\n{}",
        problems.join("\n"),
        report.join("\n")
    );
}

/// Rows whose ceiling differs from what is measured, either way.
fn off_exact(
    measured: &[(String, usize, usize)],
    budget: &[(&str, usize, usize)],
) -> Vec<(String, usize, usize)> {
    measured
        .iter()
        .filter(|(p, n, b)| budget.iter().any(|r| r.0 == p && (r.1, r.2) != (*n, *b)))
        .cloned()
        .collect()
}

/// The root shell these two tables count sits exactly at its ceiling: a
/// shrink lowers the row in the same PR, as for
/// `workflow_run_hooks_pinned_exactly`, so removed shell cannot come back
/// unseen. Honest limit: SSM shell outside the tables is not covered, i.e.
/// the lines `operator_control.rs` builds inline, `aws-autopilot.sh`,
/// `aws-upgrade-instance.sh` and the Makefile's `aws-ssm-command`.
#[test]
fn root_shell_ceilings_have_no_slack() {
    let console: Vec<(String, usize, usize)> = CONSOLE_SHELL_SOURCES
        .iter()
        .map(|(path, _, _)| {
            let lits = rust_string_literals(&production_region(&read_listed(path)))
                .unwrap_or_else(|| panic!("`{path}`: unterminated literal or comment"));
            let (lines, bytes) = literal_lines_and_bytes(&lits);
            ((*path).to_string(), lines, bytes)
        })
        .collect();
    let workflows: Vec<(String, usize, usize)> = SSM_WORKFLOW_SHELL_BUDGET
        .iter()
        .map(|(path, _, _)| {
            let payloads = ssm_payloads(&read_listed(path))
                .unwrap_or_else(|| panic!("`{path}`: unterminated `commands=[` payload"));
            let elems: usize = payloads.iter().map(Vec::len).sum();
            let bytes: usize = payloads.iter().flatten().map(String::len).sum();
            ((*path).to_string(), elems, bytes)
        })
        .collect();
    let mut off = off_exact(&console, CONSOLE_SHELL_SOURCES);
    off.extend(off_exact(&workflows, SSM_WORKFLOW_SHELL_BUDGET));
    assert!(
        off.is_empty(),
        "root shell rows not at their measured value (path, lines or elements, bytes): \
         {off:?}. If the shell shrank, lower the row to these numbers in this PR."
    );
    // Bite: one line of slack, and one line of growth, are both reported.
    let row = [("x".to_string(), 10_usize, 100_usize)];
    assert!(off_exact(&row, &[("x", 10, 100)]).is_empty());
    assert_eq!(off_exact(&row, &[("x", 11, 100)]).len(), 1);
    assert_eq!(off_exact(&row, &[("x", 9, 100)]).len(), 1);
}

#[test]
fn awk_jq_usage_never_grows() {
    let names: Vec<&str> = AWK_JQ_BUDGET.iter().map(|r| r.0).collect();
    assert_sorted_unique(&names, "AWK_JQ_BUDGET");
    let mut measured: Vec<(String, usize)> = Vec::new();
    let mut program_files = Vec::new();
    for p in all_files() {
        if is_awk_or_jq_program_file(&p) {
            program_files.push(p.clone());
        }
        if has_suffix_ci(&p, ".md") || p.starts_with("docs/") {
            continue;
        }
        let full = repo_root().join(&p);
        if !full.is_file() {
            continue;
        }
        let bytes = std::fs::read(&full)
            .unwrap_or_else(|e| panic!("awk/jq budget: cannot read `{p}`: {e}"));
        if bytes.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let n = if has_suffix_ci(&p, ".rs") {
            if !is_production_rust(&p) {
                continue;
            }
            count_awk_jq_rust(&text)
                .unwrap_or_else(|| panic!("`{p}`: unterminated literal or comment"))
        } else {
            count_awk_jq_text(&text)
        };
        if n > 0 {
            measured.push((p, n));
        }
    }
    assert!(
        program_files.is_empty(),
        "awk/jq program file(s) {program_files:?}: write the logic in Rust"
    );
    // Anti-vacuity: the All Green verdict is a jq program today.
    assert!(
        measured
            .iter()
            .any(|(p, _)| p == ".github/workflows/ci.yml"),
        "awk/jq scan did not see ci.yml's jq; the scan is broken"
    );
    let report: Vec<String> = measured
        .iter()
        .map(|(p, n)| format!("    (\"{p}\", {n}),"))
        .collect();
    let over = over_budget(&measured, AWK_JQ_BUDGET);
    let stale = stale_budget_rows(&measured, AWK_JQ_BUDGET);
    assert!(
        over.is_empty() && stale.is_empty(),
        "awk/jq budget broken. Over (path, found, ceiling): {over:?}. Stale rows \
         (file gone or now zero, remove them): {stale:?}. Do the text work in Rust \
         instead. Measured now:\n{}",
        report.join("\n")
    );
}

#[test]
fn all_green_jq_program_never_grows() {
    let ci = read_text(".github/workflows/ci.yml").expect("ci.yml must exist");
    let n = all_green_jq_program_lines(&ci)
        .expect("the All Green `verdict=\"$(jq -rn '` program was not found");
    assert!(
        n > 5,
        "All Green jq program measured {n} lines; the scan is broken"
    );
    assert!(
        n <= ALL_GREEN_JQ_PROGRAM_LINES,
        "the All Green jq program grew to {n} lines (ceiling {ALL_GREEN_JQ_PROGRAM_LINES}). \
         Its semantics are pinned by merge-gate-lock §5.1; growth needs a dated quote."
    );
}

#[test]
fn embedded_shell_and_awk_jq_self_test() {
    // Rust lexer: plain, raw, hashed raw, escapes, comments, chars, lifetimes.
    let src = concat!(
        "// \"not a literal\"\n",
        "/* \"nor this\" /* nested */ */\n",
        "const A: &str = \"a\\\"b\";\n",
        "const B: &str = r#\"x \"q\" y\n line2\"#;\n",
        "const C: &str = r\"raw\";\n",
        "fn f<'a>(x: &'a str) -> char { let _ = b'\"'; '\"' }\n",
        "const D: &[u8] = br##\"z\"##;\n",
        "let for_r = 1; // r\"not raw\"\n",
    );
    let lits = rust_string_literals(src).expect("terminated");
    assert_eq!(
        lits,
        vec![
            "a\\\"b".to_string(),
            "x \"q\" y\n line2".to_string(),
            "raw".to_string(),
            "z".to_string()
        ]
    );
    assert_eq!(literal_lines_and_bytes(&lits), (5, 22));
    assert!(rust_string_literals("const X: &str = \"open").is_none());
    assert!(rust_string_literals("/* open").is_none());
    assert_eq!(production_region("a\n#[cfg(test)]\nb\n"), "a\n");
    assert_eq!(production_region("a\n"), "a\n");

    // SSM payloads.
    let wf = concat!(
        "# --parameters 'commands=[\"commented\"]'\n",
        "  aws ssm send-command \\\n",
        "    --parameters 'commands=[\"echo a]\",\n",
        "      \"x=\\\"1\\\"\"\n",
        "    ]' \\\n",
        "  aws ssm send-command --parameters 'commands=[\"one\"]'\n",
    );
    let p = ssm_payloads(wf).expect("terminated");
    assert_eq!(
        p,
        vec![
            vec!["echo a]".to_string(), "x=\\\"1\\\"".to_string()],
            vec!["one".to_string()]
        ]
    );
    assert_eq!(count_ssm_send_commands(wf), 2);
    assert!(ssm_payloads("commands=[\"open").is_none());
    assert_eq!(
        count_ssm_send_commands("echo cannot send-command\n# aws ssm send-command\n"),
        0
    );
    // SCOPE FIX (2026-10-26, J5): `aws ssm \` + `send-command` on the next
    // line is one send; extra spaces do not hide it; a commented continuation
    // does not count.
    assert_eq!(
        count_ssm_send_commands("  aws ssm \\\n    send-command --instance-ids i \\\n"),
        1
    );
    assert_eq!(count_ssm_send_commands("aws   ssm\tsend-command x\n"), 1);
    assert_eq!(
        count_ssm_send_commands("# aws ssm \\\n# send-command x\n"),
        0
    );
    assert_eq!(
        count_ssm_send_commands("aws ssm send-command a; aws ssm send-command b\n"),
        2
    );
    // The JSON parameter form parses as a payload, with or without spaces.
    assert_eq!(
        ssm_payloads("--parameters '{\"commands\":[\"echo a\",\"echo b\"]}'").expect("json"),
        vec![vec!["echo a".to_string(), "echo b".to_string()]]
    );
    assert_eq!(
        ssm_payloads("--parameters '{\"commands\" : [ \"x\" ]}'").expect("json spaced"),
        vec![vec!["x".to_string()]]
    );
    assert_eq!(
        ssm_payloads("--parameters 'commands = [\"y\"]'").expect("spaced shorthand"),
        vec![vec!["y".to_string()]]
    );
    // Not a payload: a longer word ending in `commands`.
    assert_eq!(
        ssm_payloads("subcommands=[\"z\"]").expect("terminated"),
        Vec::<Vec<String>>::new()
    );
    // A split send with only a JSON payload: one send, one payload, so the
    // budget test sees both instead of neither.
    let split =
        "  aws ssm \\\n    send-command \\\n    --parameters '{\"commands\":[\"rm -rf /x\"]}'\n";
    assert_eq!(count_ssm_send_commands(split), 1);
    assert_eq!(ssm_payloads(split).expect("terminated").len(), 1);

    // awk/jq words.
    assert_eq!(count_awk_jq_in_line("x | awk '{print $1}' | jq -r ."), 2);
    assert_eq!(count_awk_jq_in_line("gh run list --jq '.[0]'"), 1);
    assert_eq!(count_awk_jq_in_line("/usr/bin/gawk -f x"), 1);
    assert_eq!(count_awk_jq_in_line("$(jq -rn '"), 1);
    for no in [
        "jq_program",
        "filter.jq",
        "awkward",
        "hawk",
        "jq-1.7",
        "-jq",
        "dejq",
    ] {
        assert_eq!(count_awk_jq_in_line(no), 0, "should not count: {no}");
    }
    assert_eq!(
        count_awk_jq_text("#!/usr/bin/awk -f\n# awk in a comment\nawk 1\n"),
        2
    );
    assert_eq!(
        count_awk_jq_rust(
            "// awk\nconst A: &str = \"x | awk 1\";\n#[cfg(test)]\nconst B: &str = \"jq\";\n"
        ),
        Some(1)
    );

    // All Green program lines.
    assert_eq!(
        all_green_jq_program_lines("a\n  verdict=\"$(jq -rn '\n  .x\n  .y\n  ')\"\n"),
        Some(2)
    );
    assert_eq!(all_green_jq_program_lines("no program\n"), None);

    // Budget helpers.
    let m = vec![("a".to_string(), 3), ("b".to_string(), 1)];
    assert_eq!(
        over_budget(&m, &[("a", 2)]),
        vec![("a".to_string(), 3, 2), ("b".to_string(), 1, 0)]
    );
    assert!(over_budget(&m, &[("a", 3), ("b", 1)]).is_empty());
    assert_eq!(
        stale_budget_rows(&m, &[("a", 3), ("gone", 1)]),
        vec!["gone".to_string()]
    );
    assert!(is_production_rust("crates/app/src/main.rs"));
    assert!(is_production_rust("crates/app/build.rs"));
    assert!(!is_production_rust("crates/app/tests/x.rs"));
}

// ============================ WORKFLOW `run:` SHELL (RUST-7) ============================
//
// 2026-10-12, deep audit RUST-7. Inline `run:` shell in `.github/workflows/`
// was the largest body of shell in the repo (about 4,200 lines on the audit
// date) and had no ceiling at all, while several of those workflows act on
// production (deploy, terraform apply, downsize, EBS growth). The Makefile
// recipes (about 300 lines) had none either.
//
// `workflow_run_lines_never_grow`: per workflow file, the count of non-blank,
// non-comment lines inside `run:` steps (a one-line `run: cmd` counts 1, a
// `run: |` / `run: >` block counts its body) is held at or below its ceiling.
// A workflow absent from the table may carry NO `run:` shell; a row whose
// file is gone or now measures zero must be removed. A ceiling may be lowered
// freely and must never be raised: new logic goes into a Rust bin the step
// calls.
//
// `makefile_recipe_lines_never_grow`: the same for Makefile recipe lines
// (tab-led, non-blank, not a `#` comment).
//
// HONEST LIMIT: lines, not logic, as with the ops-script ceilings above. A
// flow-style `run: "a; b; c"` counts as one line.

/// Per workflow: ceiling on non-blank, non-comment `run:` shell lines,
/// measured 2026-10-12 after the RUST-8 port and the SEC-7 / PROOF-5 edits.
const WORKFLOW_RUN_LINE_BUDGET: &[(&str, usize)] = &[
    (".github/workflows/auto-merge.yml", 25),
    (".github/workflows/aws-autopilot.yml", 7),
    (".github/workflows/aws-control.yml", 256),
    // 2026-10-30 (PR #2143): 19 → 15. The p99 tail-miss step after the
    // baseline save (+1) is paid by printing the gate summary in one line (−5).
    // 2026-11-07 (same-runner A/B): 15 → 14. The A/B call, the saved-binary
    // copy and the early gate_rc write (+3) are paid by the first gate line
    // absorbing `rc=0`, the CPU default folding into its two uses, and step
    // `shell: bash` (pipefail) replacing two `set -o pipefail` lines (−4).
    (".github/workflows/bench.yml", 14),
    (".github/workflows/chaos-nightly.yml", 64),
    (".github/workflows/ci.yml", 284),
    (".github/workflows/claude-integration.yml", 17),
    // 2026-12-24: claude-mobile-command.yml (2) left the table; its two
    // `git config` lines became GIT_AUTHOR_* / GIT_COMMITTER_* variables.
    (".github/workflows/claude-triage-loop.yml", 6),
    (".github/workflows/dep-freshness-nightly.yml", 47),
    // 2026-12-24: 58 → 49. The wait for 15:35 IST and the Terraform poll are
    // paid by the poll reusing one function and one-line branches.
    (".github/workflows/deploy-aws-after-close.yml", 49),
    // 2026-10-20: 643 → 642, the two deploy `systemctl enable` lines became one;
    // then 642 → 640: the holiday-stop skip before the self-start added 4 lines,
    // paid by merging the two 4-line instance-state branches into one line each.
    // 2026-12-24: 640 → 637 (measured): the on-box restore, the guard's wait
    // for 15:52 IST and the red automatic skip are paid by the 30 MB cap check
    // in one line.
    (".github/workflows/deploy-aws.yml", 637),
    (".github/workflows/downsize-instance.yml", 417),
    // 2026-12-24: 126 → 77. The on-box recovery script is the Rust subcommand
    // `tickvault-host host-tuning fs-recover`.
    (".github/workflows/emergency-fs-recover.yml", 77),
    // 2026-11-06 (PR CI, CI-1/CI-2): 83 → 60. The duplicate `cargo check`
    // step went, the issue body is written to a file in one step (one open
    // issue, failure lines first), and both jobs print `df -h /` around the
    // build.
    (".github/workflows/full-test-nightly.yml", 60),
    (".github/workflows/fuzz.yml", 106),
    (".github/workflows/grow-ebs-volume.yml", 157),
    (".github/workflows/local-branch-sync.yml", 34),
    (".github/workflows/mutation.yml", 79),
    // 2026-11-07: 75 → 74. The trading-day check (+3) and the deploy-aws skip
    // in the dispatch loop (+1) are paid by writing the step summary with one
    // printf (−5): no box start on an IST weekend or NSE holiday.
    (".github/workflows/postmerge-catchup.yml", 62),
    (".github/workflows/safety.yml", 410),
    (".github/workflows/secret-scan.yml", 29),
    (".github/workflows/security-audit.yml", 2),
    // 2026-10-26 (audit PR L4): 287 → 286. The apply step re-checks IST
    // right before `terraform apply` (+2), paid by joining the guard job's
    // four clock reads into one line (−3).
    // 2026-12-24: 286 → 254, measured. The guard's wait for 15:52 IST (+1) is
    // paid by its last branch in one line (−2).
    (".github/workflows/terraform-apply.yml", 254),
    (".github/workflows/wipe-log-streams.yml", 115),
];

/// Makefile recipe-line ceiling, measured 2026-10-12.
/// 2026-10-30: 301 → 295. The `cross-verify-show`, `cross-verify-now` and
/// `prev-day-show` targets went with their two shell scripts: both features
/// were retired 2026-07-14, nothing writes the files they showed, and
/// nothing reads `TICKVAULT_CROSS_VERIFY_NOW` (the kept cross-verify files
/// are served by `GET /api/debug/cross-verify/latest`, in Rust).
const MAKEFILE_RECIPE_LINE_CEILING: usize = 295;

/// Indentation (in columns) of a line.
fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Non-blank, non-comment shell lines inside `run:` steps of one workflow.
fn count_workflow_run_lines(text: &str) -> usize {
    let lines: Vec<&str> = text.lines().collect();
    let mut total = 0_usize;
    let mut i = 0_usize;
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
        // Column of the `run` key: the block body must be indented past it.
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

/// Non-blank, non-comment Makefile recipe lines (tab-led).
fn count_makefile_recipe_lines(text: &str) -> usize {
    text.lines()
        .filter_map(|l| l.strip_prefix('\t'))
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('#')
        })
        .count()
}

#[test]
fn workflow_run_lines_never_grow() {
    let names: Vec<&str> = WORKFLOW_RUN_LINE_BUDGET.iter().map(|r| r.0).collect();
    assert_sorted_unique(&names, "WORKFLOW_RUN_LINE_BUDGET");
    let mut measured: Vec<(String, usize)> = Vec::new();
    for wf in all_files()
        .into_iter()
        .filter(|p| is_workflow_or_action_yaml(p))
    {
        let n = count_workflow_run_lines(&read_listed(&wf));
        if n > 0 {
            measured.push((wf, n));
        }
    }
    let total: usize = measured.iter().map(|r| r.1).sum();
    assert!(
        measured.len() > 10 && total > 1_000,
        "only {} workflows / {total} run lines measured; the counter is broken",
        measured.len()
    );
    let report: Vec<String> = measured
        .iter()
        .map(|(p, n)| format!("    (\"{p}\", {n}),"))
        .collect();
    let over = over_budget(&measured, WORKFLOW_RUN_LINE_BUDGET);
    let stale = stale_budget_rows(&measured, WORKFLOW_RUN_LINE_BUDGET);
    assert!(
        over.is_empty() && stale.is_empty(),
        "workflow `run:` shell budget broken. Over ceiling (path, lines, ceiling): \
         {over:?}. Stale rows (file gone or no run shell left): {stale:?}. Put new \
         logic in a Rust bin and call it from the step; lower a ceiling freely, \
         never raise one. Measured now:\n{}",
        report.join("\n")
    );
}

#[test]
fn makefile_recipe_lines_never_grow() {
    let text = read_text("Makefile").expect("Makefile present");
    let n = count_makefile_recipe_lines(&text);
    assert!(
        n > 50,
        "only {n} Makefile recipe lines; the counter is broken"
    );
    assert!(
        n <= MAKEFILE_RECIPE_LINE_CEILING,
        "Makefile recipe lines grew: {n} > ceiling {MAKEFILE_RECIPE_LINE_CEILING}. \
         Put the logic in Rust (a `tv_*` bin) and call it; lower the ceiling freely."
    );
}

#[test]
fn workflow_run_line_counter_bites() {
    let wf = concat!(
        "jobs:\n",
        "  a:\n",
        "    steps:\n",
        "      - run: echo one\n",
        "      - name: block\n",
        "        run: |\n",
        "          set -euo pipefail\n",
        "\n",
        "          # a comment\n",
        "          echo two\n",
        "            echo nested\n",
        "      - name: folded\n",
        "        run: >-\n",
        "          echo three\n",
        "        env:\n",
        "          X: y\n",
        "      - name: not a run\n",
        "        with:\n",
        "          script: |\n",
        "            run: not counted\n",
        "      # - run: commented out\n",
    );
    // echo one (1) + block body 3 non-comment lines + folded 1 = 5, plus the
    // `run: not counted` line, a one-line `run:` key inside a `script:` block
    // that does count 1 (the counter errs toward counting more) = 6.
    assert_eq!(count_workflow_run_lines(wf), 6);
    assert_eq!(count_workflow_run_lines("on: push\n"), 0);
    let mk = "all:\n\techo a\n\t# c\n\n\techo b\nvar = 1\n";
    assert_eq!(count_makefile_recipe_lines(mk), 2);
}

// ===================== COMPOSE HEALTHCHECK SHELL (2026-10-20) =====================
//
// 2026-10-20, audit plan item D1. A docker-compose healthcheck is shell the
// container runtime runs every few seconds, on the production server too, and
// it is neither a shell file nor a `run:` step, so nothing above counted it:
// `["CMD-SHELL", "…"]` hands the string to `/bin/sh -c`, and a plain-string
// `test:` means the same in the compose format. On 2026-10-20 the one compose
// file held three: QuestDB's `bash -c` TCP probe, and a `wget` probe each for
// Loki and Alloy.
//
// `compose_healthchecks_are_budgeted`: per compose file and service, the count
// of shell healthchecks and the bytes of their commands are ceilings. A
// service absent from the table may carry NO shell healthcheck; a row whose
// service is gone or no longer runs one must be removed; a `test:` the scan
// cannot read fails rather than being skipped. A ceiling may be lowered
// freely and never raised (rust-only lock §0.10).
//
// HONEST LIMITS: a compose file is found by name (`docker-compose*` or
// `compose*`, `.yml`/`.yaml`); `["CMD", "<binary>", …]` naming a non-shell
// binary is not counted (no shell runs); bytes are counted after unquoting,
// and a YAML escape is decoded only as `\x` -> `x`.
//
// 2026-10-20 (hostile review of D1): the first parser read YAML shapes it
// does not understand as something harmless. `test: >-` measured as the
// 2-byte command `>-` (the folded command on the next lines unseen); an
// alias (`healthcheck: *hc`, `test: *cmd`), a flow mapping
// (`healthcheck: {test: …}`) or a `<<:` merge was skipped or undercounted.
// Each of those now fails the scan with its line number instead: a block
// scalar, alias, anchor, tag or flow mapping as a `test:` value or item, a
// `healthcheck:` or service line carrying an inline value, and any `<<:`
// line anywhere in a compose file. Write the healthcheck out in full as a
// flow sequence (`test: ["CMD", …]`) or a block sequence of plain scalars.

/// Per compose file and service: (file, service, shell healthchecks, bytes of
/// their commands). Ceilings, sorted by file then service. Measured 2026-10-20.
const COMPOSE_SHELL_HEALTHCHECK_BUDGET: &[(&str, &str, usize, usize)] = &[
    ("deploy/docker/docker-compose.yml", "tv-alloy", 1, 57),
    ("deploy/docker/docker-compose.yml", "tv-loki", 1, 54),
    ("deploy/docker/docker-compose.yml", "tv-questdb", 1, 106),
];

/// True when `path` names a compose file by its basename.
fn is_compose_file(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    (base.starts_with("docker-compose") || base.starts_with("compose"))
        && (base.ends_with(".yml") || base.ends_with(".yaml"))
}

/// First characters of an unquoted YAML value this scan does not interpret: a
/// block scalar (`|`, `>`), alias (`*`), anchor (`&`), tag (`!`) or nested
/// flow collection (`{`, `[`). Reading any of them as a plain string would
/// measure the wrong command.
const UNREADABLE_YAML_STARTS: [char; 7] = ['|', '>', '*', '&', '!', '{', '['];

/// True when an unquoted YAML value starts with one of `UNREADABLE_YAML_STARTS`.
fn starts_unreadable_yaml(value: &str) -> bool {
    value.trim_start().starts_with(UNREADABLE_YAML_STARTS)
}

/// Elements of a YAML flow sequence (`[a, "b c", 'd']`), unquoted. `None`
/// when the brackets or a quote do not close, or an unquoted element is not a
/// plain scalar (`starts_unreadable_yaml`).
fn flow_sequence_items(value: &str) -> Option<Vec<String>> {
    let inner = value.trim().strip_prefix('[')?.strip_suffix(']')?;
    let mut items = Vec::new();
    let mut chars = inner.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&quote) = chars.peek() else {
            break;
        };
        if quote != '"' && quote != '\'' {
            if UNREADABLE_YAML_STARTS.contains(&quote) {
                return None;
            }
            let mut item = String::new();
            for c in chars.by_ref() {
                if c == ',' {
                    break;
                }
                item.push(c);
            }
            items.push(item.trim().to_string());
            continue;
        }
        chars.next();
        let mut item = String::new();
        let mut closed = false;
        while let Some(c) = chars.next() {
            if c == '\\' && quote == '"' {
                item.push(chars.next()?);
            } else if c == '\'' && quote == '\'' && chars.peek() == Some(&'\'') {
                chars.next();
                item.push('\'');
            } else if c == quote {
                closed = true;
                break;
            } else {
                item.push(c);
            }
        }
        if !closed {
            return None;
        }
        items.push(item);
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        match chars.next() {
            None => break,
            Some(',') => {}
            Some(_) => return None,
        }
    }
    Some(items)
}

/// One YAML scalar, unquoted. `None` when a quote does not close, or an
/// unquoted value is not a plain scalar (`starts_unreadable_yaml`).
fn unquote_scalar(s: &str) -> Option<String> {
    let s = s.trim();
    if !(s.starts_with('"') || s.starts_with('\'')) {
        return (!starts_unreadable_yaml(s)).then(|| s.to_string());
    }
    let mut items = flow_sequence_items(&format!("[{s}]"))?;
    (items.len() == 1).then(|| items.remove(0))
}

/// The shell command a healthcheck `test` runs, or `None` when it runs none.
/// A list is `CMD-SHELL` + command, `CMD` + argv, or `NONE`.
fn healthcheck_shell_command(items: &[String]) -> Option<String> {
    let (head, rest) = items.split_first()?;
    let runs_shell = match head.as_str() {
        "CMD-SHELL" => true,
        "CMD" => rest.first().is_some_and(|p| {
            let base = p.rsplit('/').next().unwrap_or(p.as_str());
            SHELL_RUNTIMES.contains(&base)
        }),
        _ => false,
    };
    runs_shell.then(|| rest.join(" "))
}

/// The inline value of a `key:` mapping line (`trimmed` has no indent), `""`
/// when nothing or only a comment follows the colon. `None` when the line is
/// not that key.
fn inline_value<'a>(trimmed: &'a str, key: &str) -> Option<&'a str> {
    let rest = trimmed.strip_prefix(key)?.strip_prefix(':')?;
    if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    let rest = rest.trim();
    Some(if rest.starts_with('#') { "" } else { rest })
}

/// True for a YAML merge-key line: `<<: *x`, `- <<: *x`, `<< : *x`.
fn is_merge_key(trimmed: &str) -> bool {
    let key = trimmed.strip_prefix('-').map_or(trimmed, str::trim_start);
    key.strip_prefix("<<")
        .is_some_and(|rest| rest.trim_start().starts_with(':'))
}

/// Every healthcheck `test:` under `services:` in one compose file, as
/// `(service, shell command or None)`. A plain-string `test:` is the compose
/// shorthand for `CMD-SHELL`. `Err` names a `test:` the scan cannot read.
fn compose_healthcheck_tests(text: &str) -> Result<Vec<(String, Option<String>)>, String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut in_services = false;
    let mut service_indent: Option<usize> = None;
    let mut service = String::new();
    let mut healthcheck_indent: Option<usize> = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        i += 1;
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // A merge key copies keys in from an anchor elsewhere in the file, so
        // a healthcheck could arrive unseen; anywhere in a compose file it fails.
        if is_merge_key(trimmed) {
            return Err(format!(
                "line {i}: `<<:` merge key; write the keys out in full"
            ));
        }
        // An inline healthcheck (`healthcheck: *hc`, `healthcheck: {test: …}`,
        // `healthcheck: &hc`) hides or shares its `test:`; anywhere it fails.
        if let Some(v) = inline_value(trimmed, "healthcheck")
            && !v.is_empty()
        {
            return Err(format!(
                "line {i}: `healthcheck:` with an inline value `{v}`; write it as \
                 a block mapping with its own `test:`"
            ));
        }
        let indent = indent_of(line);
        if indent == 0 {
            let services = inline_value(trimmed, "services");
            if services.is_some_and(|v| !v.is_empty()) {
                return Err(format!("line {i}: `services:` with an inline value"));
            }
            in_services = services.is_some();
            service_indent = None;
            healthcheck_indent = None;
            continue;
        }
        if !in_services {
            continue;
        }
        if healthcheck_indent.is_some_and(|h| indent <= h) {
            healthcheck_indent = None;
        }
        if indent == *service_indent.get_or_insert(indent) {
            // A service given inline (`db: *base`, `db: {…}`) could carry a
            // healthcheck this scan never reads.
            let (name, rest) = trimmed.split_once(':').unwrap_or((trimmed, ""));
            let rest = rest.trim();
            if !(rest.is_empty() || rest.starts_with('#')) {
                return Err(format!(
                    "line {i}: service `{name}` with an inline value `{rest}`"
                ));
            }
            service = name.to_string();
            continue;
        }
        if inline_value(trimmed, "healthcheck").is_some() {
            healthcheck_indent = Some(indent);
            continue;
        }
        let Some(value) = inline_value(trimmed, "test") else {
            continue;
        };
        if healthcheck_indent.is_none() {
            continue;
        }
        let at = i;
        // A block scalar (`test: >-`, `test: |`) puts the command on the
        // lines below; an alias, anchor, tag or flow mapping is not a command
        // this scan can measure. Only a flow sequence (`[`) is read inline.
        if !value.starts_with('[') && starts_unreadable_yaml(value) {
            return Err(format!(
                "line {at}: healthcheck `test: {value}` is a block scalar, alias, \
                 anchor, tag or flow mapping; write it as a sequence of plain or \
                 quoted strings"
            ));
        }
        let mut value = value.to_string();
        let items = if value.starts_with('[') {
            // A flow sequence may run over several lines.
            while !value.ends_with(']') && i < lines.len() {
                value.push(' ');
                value.push_str(lines[i].trim());
                i += 1;
            }
            flow_sequence_items(&value)
        } else if value.is_empty() {
            // A block sequence: `- item` lines indented under `test:`.
            let mut items = Vec::new();
            let mut readable = true;
            while i < lines.len() && indent_of(lines[i]) > indent {
                let item = lines[i].trim();
                i += 1;
                if item.is_empty() || item.starts_with('#') {
                    continue;
                }
                match item.strip_prefix('-').and_then(unquote_scalar) {
                    Some(s) => items.push(s),
                    None => readable = false,
                }
            }
            (readable && !items.is_empty()).then_some(items)
        } else {
            unquote_scalar(&value).map(|s| vec!["CMD-SHELL".to_string(), s])
        };
        let items = items.ok_or_else(|| format!("line {at}: unreadable healthcheck `test:`"))?;
        out.push((service.clone(), healthcheck_shell_command(&items)));
    }
    Ok(out)
}

#[test]
fn compose_healthchecks_are_budgeted() {
    let keys: Vec<String> = COMPOSE_SHELL_HEALTHCHECK_BUDGET
        .iter()
        .map(|r| format!("{} {}", r.0, r.1))
        .collect();
    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    assert_sorted_unique(&key_refs, "COMPOSE_SHELL_HEALTHCHECK_BUDGET");
    let files: Vec<String> = all_files()
        .into_iter()
        .filter(|p| is_compose_file(p))
        .collect();
    assert!(
        files
            .iter()
            .any(|f| f == "deploy/docker/docker-compose.yml"),
        "compose scan found {files:?} without the main compose file; the scan is broken"
    );
    // (file, service, shell healthchecks, bytes of their commands).
    let mut measured: Vec<(String, String, usize, usize)> = Vec::new();
    for file in &files {
        let text = read_listed(file);
        let tests = compose_healthcheck_tests(&text).unwrap_or_else(|e| panic!("`{file}`: {e}"));
        for (svc, cmd) in tests {
            let Some(cmd) = cmd else {
                continue;
            };
            match measured.iter_mut().find(|r| r.0 == *file && r.1 == svc) {
                Some(row) => {
                    row.2 += 1;
                    row.3 += cmd.len();
                }
                None => measured.push((file.clone(), svc, 1, cmd.len())),
            }
        }
    }
    // Anti-vacuity: the scan must see the healthchecks it is guarding.
    assert!(
        measured.len() >= 3,
        "only {} services with a shell healthcheck measured; the parser is broken",
        measured.len()
    );
    let report: Vec<String> = measured
        .iter()
        .map(|(f, s, n, b)| format!("    (\"{f}\", \"{s}\", {n}, {b}),"))
        .collect();
    let mut over = Vec::new();
    for (f, s, n, b) in &measured {
        let (cap_n, cap_b) = COMPOSE_SHELL_HEALTHCHECK_BUDGET
            .iter()
            .find(|r| r.0 == f.as_str() && r.1 == s.as_str())
            .map_or((0, 0), |r| (r.2, r.3));
        if *n > cap_n || *b > cap_b {
            over.push((format!("{f} {s}"), *n, cap_n, *b, cap_b));
        }
    }
    let stale: Vec<String> = COMPOSE_SHELL_HEALTHCHECK_BUDGET
        .iter()
        .filter(|r| !measured.iter().any(|m| m.0 == r.0 && m.1 == r.1))
        .map(|r| format!("{} {}", r.0, r.1))
        .collect();
    assert!(
        over.is_empty() && stale.is_empty(),
        "compose shell healthcheck budget broken. Over ceiling (service, checks, \
         ceiling, bytes, ceiling): {over:?}. Stale rows (service gone or no shell \
         healthcheck left): {stale:?}. Use `[\"CMD\", \"<binary>\", …]` with no shell \
         or a Rust probe; lower a ceiling freely, never raise one. Measured now:\n{}",
        report.join("\n")
    );
}

#[test]
fn compose_healthcheck_scan_bites() {
    assert!(is_compose_file("deploy/docker/docker-compose.yml"));
    assert!(is_compose_file("x/docker-compose.override.yaml"));
    assert!(is_compose_file("compose.yml"));
    assert!(!is_compose_file("deploy/docker/loki/loki-config.yml"));
    assert!(!is_compose_file("docker-compose.md"));

    let compose = concat!(
        "networks:\n",
        "  n:\n",
        "services:\n",
        "  # a comment\n",
        "  db:\n",
        "    image: x\n",
        "    healthcheck:\n",
        "      test: [\"CMD-SHELL\", \"bash -c 'true' || exit 1\"]\n",
        "      interval: 5s\n",
        "    environment:\n",
        "      test: not a healthcheck\n",
        "  web:\n",
        "    healthcheck:\n",
        "      test: curl -f http://web/ || exit 1\n",
        "  bin:\n",
        "    healthcheck:\n",
        "      test: [CMD, /usr/bin/probe, --ready]\n",
        "  wrapped:\n",
        "    healthcheck:\n",
        "      test: [\"CMD\", \"/bin/sh\", \"-c\", \"true\"]\n",
        "  block:\n",
        "    healthcheck:\n",
        "      test:\n",
        "        - CMD-SHELL\n",
        "        - 'wget -q x'\n",
        "  off:\n",
        "    healthcheck:\n",
        "      test: [\"NONE\"]\n",
        "  split:\n",
        "    healthcheck:\n",
        "      test: [\"CMD-SHELL\",\n",
        "             \"echo a, b\"]\n",
        "volumes:\n",
        "  v:\n",
        "    healthcheck:\n",
        "      test: [\"CMD-SHELL\", \"outside services\"]\n",
    );
    let shell = |s: &str| Some(s.to_string());
    assert_eq!(
        compose_healthcheck_tests(compose).expect("readable"),
        vec![
            ("db".to_string(), shell("bash -c 'true' || exit 1")),
            ("web".to_string(), shell("curl -f http://web/ || exit 1")),
            ("bin".to_string(), None),
            ("wrapped".to_string(), shell("/bin/sh -c true")),
            ("block".to_string(), shell("wget -q x")),
            ("off".to_string(), None),
            ("split".to_string(), shell("echo a, b")),
        ]
    );
    // An unreadable `test:` fails, never skips.
    let open = "services:\n  a:\n    healthcheck:\n      test: [\"CMD-SHELL\", \"open\n";
    assert!(compose_healthcheck_tests(open).is_err());
    let empty = "services:\n  a:\n    healthcheck:\n      test:\n    image: x\n";
    assert!(compose_healthcheck_tests(empty).is_err());
    // 2026-10-20 (hostile review of D1): every YAML shape the scan cannot
    // measure fails with its line; before, a block scalar read as the 2-byte
    // command `>-` and an alias, flow mapping or merge read as nothing.
    let svc = |body: &str| format!("services:\n  a:\n    image: x\n{body}");
    let hc = |test: &str| svc(&format!("    healthcheck:\n{test}      interval: 5s\n"));
    let unreadable: &[(&str, String)] = &[
        (
            "folded test",
            hc("      test: >-\n        bash -c 'curl x'\n"),
        ),
        (
            "literal test",
            hc("      test: |\n        bash -c 'curl x'\n"),
        ),
        ("alias test", hc("      test: *probe\n")),
        (
            "anchor test",
            hc("      test: &probe [\"CMD-SHELL\", \"x\"]\n"),
        ),
        (
            "tagged test",
            hc("      test: !!seq [\"CMD-SHELL\", \"x\"]\n"),
        ),
        ("flow-mapping test", hc("      test: {cmd: x}\n")),
        (
            "alias flow item",
            hc("      test: [\"CMD-SHELL\", *probe]\n"),
        ),
        (
            "alias block item",
            hc("      test:\n        - CMD-SHELL\n        - *probe\n"),
        ),
        (
            "folded block item",
            hc("      test:\n        - CMD-SHELL\n        - >-\n          curl x\n"),
        ),
        ("alias healthcheck", svc("    healthcheck: *hc\n")),
        (
            "flow-mapping healthcheck",
            svc("    healthcheck: {test: [\"CMD-SHELL\", \"curl x\"]}\n"),
        ),
        (
            "anchored healthcheck",
            svc("    healthcheck: &hc\n      test: [\"CMD-SHELL\", \"x\"]\n"),
        ),
        ("merge in a service", svc("    <<: *base\n")),
        (
            "merge outside services",
            format!("x-base: &base\n  <<: *other\n{}", svc("")),
        ),
        ("merge as a list item", svc("    - <<: *base\n")),
        (
            "inline service",
            "services:\n  a: *base\n  b:\n    image: x\n".to_string(),
        ),
        ("inline services", "services: {a: {image: x}}\n".to_string()),
    ];
    for (shape, doc) in unreadable {
        assert!(
            compose_healthcheck_tests(doc).is_err(),
            "{shape} must fail, not pass:\n{doc}"
        );
    }
    // A trailing comment is not an inline value: these still read in full.
    let commented = concat!(
        "services: # the stack\n",
        "  a: # one service\n",
        "    healthcheck: # probe\n",
        "      test: # block below\n",
        "        - CMD-SHELL\n",
        "        - wget -q x\n",
    );
    assert_eq!(
        compose_healthcheck_tests(commented).expect("readable"),
        vec![("a".to_string(), shell("wget -q x"))]
    );
    // Bite: the real QuestDB probe measures exactly its pinned 106 bytes, so
    // one byte more breaks the ceiling.
    let questdb = concat!(
        "services:\n  tv-questdb:\n    healthcheck:\n",
        "      test: [\"CMD-SHELL\", \"bash -c 'cat < /dev/null > /dev/tcp/localhost/9000 ",
        "&& cat < /dev/null > /dev/tcp/localhost/9009' || exit 1\"]\n",
    );
    let got = compose_healthcheck_tests(questdb).expect("readable");
    let cmd = got[0].1.as_deref().expect("shell");
    let cap = COMPOSE_SHELL_HEALTHCHECK_BUDGET
        .iter()
        .find(|r| r.1 == "tv-questdb")
        .map(|r| r.3);
    assert_eq!(Some(cmd.len()), cap);
}

// ======================= NEXTEST FLAKY RESULT (2026-10-04) =======================
//
// Audit finding L2: `.config/nextest.toml` retried each failing test once
// in the `ci` profile, and a test that passed on the retry counted as a
// pass, so a flaky test went green silently. nextest 0.9.131 added
// `flaky-result = "fail"`; the config sets it and requires that version
// (an older nextest would ignore the key, so it must refuse to run).
// Kept here, beside the other CI-config budgets of this file, because it is
// one small pin and needs no plumbing of its own.

/// Lowest nextest version that honours `flaky-result`.
const NEXTEST_FLAKY_RESULT_MIN: (u64, u64, u64) = (0, 9, 131);

fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.trim().split('.').map(|p| p.parse::<u64>().ok());
    let v = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(v)
}

/// The only keys a per-test nextest override may set: which test, and a
/// longer timeout for it.
const NEXTEST_OVERRIDE_ALLOWED_KEYS: &[&str] = &["filter", "slow-timeout"];

/// Problems with a nextest config's flaky handling (empty = OK).
fn nextest_flaky_problems(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let table: toml::Table = match text.parse() {
        Ok(t) => t,
        Err(e) => return vec![format!("nextest.toml does not parse: {e}")],
    };
    let required = match table.get("nextest-version") {
        Some(toml::Value::String(s)) => Some(s.clone()),
        Some(toml::Value::Table(t)) => t
            .get("required")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        _ => None,
    };
    match required.as_deref().and_then(parse_version) {
        Some(v) if v >= NEXTEST_FLAKY_RESULT_MIN => {}
        _ => out.push(format!(
            "`nextest-version` must require at least {}.{}.{} (found {required:?})",
            NEXTEST_FLAKY_RESULT_MIN.0, NEXTEST_FLAKY_RESULT_MIN.1, NEXTEST_FLAKY_RESULT_MIN.2
        )),
    }
    let profiles = table.get("profile").and_then(|p| p.as_table());
    for name in ["default", "ci"] {
        let Some(profile) = profiles
            .and_then(|p| p.get(name))
            .and_then(|p| p.as_table())
        else {
            if name == "ci" {
                out.push("profile `ci` is missing".to_string());
            }
            continue;
        };
        let retries = match profile.get("retries") {
            None => 0,
            Some(toml::Value::Integer(n)) => *n,
            Some(toml::Value::Table(t)) => t.get("count").and_then(|c| c.as_integer()).unwrap_or(0),
            Some(_) => 1,
        };
        if retries > 0 && profile.get("flaky-result").and_then(|v| v.as_str()) != Some("fail") {
            out.push(format!(
                "profile `{name}` retries failing tests but lacks `flaky-result = \"fail\"`, \
                 so a test that passes on retry would go green"
            ));
        }
        // An override may only lengthen a named test's timeout (2026-10-31,
        // the WAL lifetime property test). Any other key, `flaky-result` and
        // `retries` included, could let a flaky test pass, so it is refused.
        if let Some(overrides) = profile.get("overrides") {
            let entries = overrides.as_array().map(Vec::as_slice).unwrap_or(&[]);
            let malformed = overrides.as_array().is_none();
            let bad_key = entries.iter().any(|entry| {
                entry.as_table().is_none_or(|t| {
                    !t.contains_key("filter")
                        || t.keys()
                            .any(|k| !NEXTEST_OVERRIDE_ALLOWED_KEYS.contains(&k.as_str()))
                })
            });
            if malformed || bad_key {
                out.push(format!(
                    "profile `{name}` has a per-test override that sets more than \
                     `filter` and `slow-timeout`; one could set `flaky-result = \"pass\"`"
                ));
            }
        }
    }
    out
}

#[test]
fn nextest_ci_profile_fails_flaky_tests() {
    let text = read_text(".config/nextest.toml").expect(".config/nextest.toml must exist");
    let problems = nextest_flaky_problems(&text);
    assert!(
        problems.is_empty(),
        "nextest flaky handling regressed: {problems:?}"
    );
}

#[test]
fn nextest_flaky_self_test() {
    let good = "nextest-version = { required = \"0.9.131\" }\n[profile.ci]\n\
                retries = { backoff = \"fixed\", count = 1, delay = \"1s\" }\nflaky-result = \"fail\"\n";
    assert!(nextest_flaky_problems(good).is_empty());
    let no_flag = "nextest-version = \"0.9.140\"\n[profile.ci]\nretries = 1\n";
    assert_eq!(nextest_flaky_problems(no_flag).len(), 1);
    let old = "nextest-version = \"0.9.130\"\n[profile.ci]\nretries = 0\n";
    assert_eq!(nextest_flaky_problems(old).len(), 1);
    let unpinned = "[profile.ci]\nretries = 0\n";
    assert_eq!(nextest_flaky_problems(unpinned).len(), 1);
    let default_retry =
        "nextest-version = \"0.9.131\"\n[profile.default]\nretries = 2\n[profile.ci]\n";
    assert_eq!(nextest_flaky_problems(default_retry).len(), 1);
    let overrides = "nextest-version = \"0.9.131\"\n[profile.ci]\n\
                     [[profile.ci.overrides]]\nfilter = 'all()'\nflaky-result = \"pass\"\n";
    assert_eq!(nextest_flaky_problems(overrides).len(), 1);
    // A timeout-only override for a named test is allowed; anything more,
    // or an override with no filter, is refused.
    let timeout_only = "nextest-version = \"0.9.131\"\n[profile.ci]\n\
                        [[profile.ci.overrides]]\nfilter = 'test(=slow)'\n\
                        slow-timeout = { period = \"300s\", terminate-after = 2 }\n";
    assert!(nextest_flaky_problems(timeout_only).is_empty());
    let timeout_and_retry = "nextest-version = \"0.9.131\"\n[profile.ci]\n\
                             [[profile.ci.overrides]]\nfilter = 'test(=slow)'\n\
                             slow-timeout = \"300s\"\nretries = 3\n";
    assert_eq!(nextest_flaky_problems(timeout_and_retry).len(), 1);
    let no_filter = "nextest-version = \"0.9.131\"\n[profile.ci]\n\
                     [[profile.ci.overrides]]\nslow-timeout = \"300s\"\n";
    assert_eq!(nextest_flaky_problems(no_filter).len(), 1);
    let not_array = "nextest-version = \"0.9.131\"\n[profile.ci]\noverrides = 1\n";
    assert_eq!(nextest_flaky_problems(not_array).len(), 1);
    assert_eq!(parse_version("0.9.131"), Some((0, 9, 131)));
    assert_eq!(parse_version("0.9"), None);
    assert_eq!(parse_version("0.9.1.2"), None);
}

#[test]
fn shell_budget_evasion_detector_bites() {
    // 1. `env -S KEY=VAL ...` shebangs & systemd `ExecStart=` lines.
    assert_eq!(
        shebang_runtime("#!/usr/bin/env -S FOO=1 BAR=baz bash -e\n"),
        Some("bash".to_string())
    );
    assert_eq!(
        shebang_runtime("\u{feff}#!/usr/bin/env -S -u PATH FOO=1 sh\n"),
        Some("sh".to_string())
    );
    assert_eq!(
        shebang_runtime("#!/usr/bin/env -S KEY=VAL /usr/local/bin/dash\n"),
        Some("dash".to_string())
    );
    assert_eq!(shebang_runtime("# not a shebang\n"), None);
    assert!(is_shell_file("tools/run", "#!/usr/bin/env -S FOO=1 sh\n"));
    assert!(!is_shell_file(
        "tools/run",
        "#!/usr/bin/env -S FOO=1 env_app\n"
    ));
    assert!(exec_line_runs_shell(
        "ExecStart=/usr/bin/env -S FOO=1 bash -c true"
    ));
    assert!(exec_line_runs_shell(
        "ExecStart=/usr/bin/env -u X FOO=1 /opt/task.SH"
    ));
    assert!(!exec_line_runs_shell(
        "ExecStart=/usr/bin/env FOO=1 /usr/local/bin/tickvault"
    ));

    // 2. Case-insensitive `.sh`, `.sh.tftpl`, `.awk`, `.jq`, and CI YAML paths.
    assert!(is_shell_file("scripts/run.SH", ""));
    assert!(is_shell_file("deploy/user-data.SH.TFTPL", ""));
    assert!(!is_shell_file("dir.sh/readme.txt", ""));
    assert!(is_awk_or_jq_program_file("tools/filter.AWK"));
    assert!(is_awk_or_jq_program_file("tools/filter.JQ"));
    assert!(!is_awk_or_jq_program_file("dir.jq/main.rs"));
    assert!(is_workflow_or_action_yaml(
        ".github/actions/setup/action.yml"
    ));
    assert!(is_workflow_or_action_yaml(
        ".github/actions/setup/action.YAML"
    ));
    assert!(!is_workflow_or_action_yaml(".github/dependabot.yml"));

    // 3. Production Rust scope includes root `build.rs` and `scripts/dep-freshness/`.
    assert!(is_production_rust("build.rs"));
    assert!(is_production_rust("crates/common/build.rs"));
    assert!(is_production_rust("scripts/dep-freshness/src/main.rs"));
    assert!(is_production_rust("scripts/dep-freshness/build.rs"));
    assert!(!is_production_rust("scripts/dep-freshness/tests/t.rs"));
    assert!(!is_production_rust("crates/app/tests/foo/build.rs"));

    // 4. Brace-balanced `strip_cfg_test_blocks` preserves production code AFTER
    //    inline `#[cfg(test)]` blocks, functions, and items, while stripping
    //    whole-file `#![cfg(test)]` (even after `#![allow(...)]`).
    let trailing_after_mod = concat!(
        "const BEFORE: &str = \"ok\";\n",
        "#[cfg(test)]\n",
        "mod tests {\n",
        "    const FAKE: &str = \"jq } // unbalanced brace inside string\";\n",
        "    fn t() { let _ = \"awk\"; }\n",
        "}\n",
        "const AFTER_MOD: &str = \"x | jq -r .\";\n",
    );
    assert_eq!(
        count_awk_jq_rust(trailing_after_mod),
        Some(1),
        "production code AFTER inline `#[cfg(test)] mod tests` must still be budgeted"
    );

    let trailing_after_fn_and_const = concat!(
        "#[cfg(test)]\n",
        "const TEST_CMD: &str = \"awk 1\";\n",
        "#[ cfg ( test ) ]\n",
        "fn test_helper() { let _ = \"jq .\"; }\n",
        "const REAL_PROD: &str = \"awk '{print $1}' | jq .\";\n",
    );
    assert_eq!(
        count_awk_jq_rust(trailing_after_fn_and_const),
        Some(2),
        "production code AFTER inline `#[cfg(test)]` const/fn must still be budgeted"
    );

    let inner_test_only = concat!(
        "#![allow(dead_code)]\n",
        "#![cfg(test)]\n",
        "const ONLY_TEST: &str = \"awk 1 | jq .\";\n",
    );
    assert_eq!(
        count_awk_jq_rust(inner_test_only),
        Some(0),
        "whole-file `#![cfg(test)]` after `#![allow(...)]` must yield zero production code"
    );
}
