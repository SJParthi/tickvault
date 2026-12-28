//! `make triage-dry-run`: what the triage rules say about the errors active
//! right now.
//!
//! Ported 2026-12-24 from the shell hook it replaces. It reads the error
//! summary the app rewrites every minute, takes each active error code from
//! its table, looks up the first rule for that code in
//! `.claude/triage/error-rules.yaml` and writes one line per code to
//! `data/logs/auto-fix.log` and one to `.claude/state/triage-seen.jsonl`.
//!
//! It never runs a fix and never sends anything. The hook could not either:
//! its `--execute-autofix` flag only changed the wording of the line. A code
//! with no rule is an escalation, as before. One difference: the hook knew
//! ten families of codes by name and said nothing about any other; this
//! reads the code column, so every active code is reported.

use std::io::Write;
use std::path::Path;

use serde_json::json;

use crate::config::{self, Ctx};
use crate::tools::AUTO_FIX_LOG;

const RULES_FILE: &str = ".claude/triage/error-rules.yaml";
const SEEN_FILE: &str = "triage-seen.jsonl";

/// The codes in the summary's signature table, each once, in table order.
/// A signature with no code (`-`) is left out. O(lines) via `HashSet<&str>`.
pub fn active_codes(summary: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for line in summary.lines() {
        // `| 1 | signature | CODE | ...` splits into "", "1", signature, CODE.
        let mut cells = line.split('|').map(str::trim);
        let (Some(first), Some(n), Some(_sig), Some(code)) =
            (cells.next(), cells.next(), cells.next(), cells.next())
        else {
            continue;
        };
        let is_row = first.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
        let is_code = code.contains('-')
            && code.bytes().any(|b| b.is_ascii_alphanumeric())
            && code
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-');
        if is_row && is_code && seen.insert(code) {
            out.push(code.to_string());
        }
    }
    out
}

/// The value of `key:` on a rule line, without a comment or quotes.
fn value_of<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let line = line.trim_start();
    if line.starts_with('#') {
        return None;
    }
    let value = line.strip_prefix(key)?.strip_prefix(':')?;
    let value = value.split('#').next().unwrap_or_default();
    Some(value.trim().trim_matches('"'))
}

/// Parses `error-rules.yaml` once into a map of `code -> first rule action`
/// so callers look up each active code in O(1) instead of rescanning the YAML.
fn parse_rule_actions(rules: &str) -> std::collections::HashMap<&str, &str> {
    let mut actions = std::collections::HashMap::new();
    let mut current_code: Option<&str> = None;
    for line in rules.lines() {
        if line.trim_start().starts_with("- name:") {
            current_code = None;
        } else if let Some(v) = value_of(line, "code") {
            current_code = Some(v);
        } else if let Some(code) = current_code
            && let Some(action) = value_of(line, "action")
        {
            actions.entry(code).or_insert(action);
            current_code = None;
        }
    }
    actions
}

/// The action of the first rule whose `code:` is `code`.
pub fn action_for<'a>(rules: &'a str, code: &str) -> Option<&'a str> {
    let mut in_rule = false;
    for line in rules.lines() {
        if line.trim_start().starts_with("- name:") {
            in_rule = false;
        } else if let Some(v) = value_of(line, "code") {
            in_rule = v == code;
        } else if in_rule && let Some(action) = value_of(line, "action") {
            return Some(action);
        }
    }
    None
}

#[cfg(unix)]
fn open_parent_dir_nofollow(path: &Path) -> std::io::Result<(std::fs::File, std::ffi::OsString)> {
    use std::path::Component;

    let Some(leaf) = path.file_name().filter(|n| !n.is_empty()) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "append path has no leaf filename",
        ));
    };
    let flags = rustix::fs::OFlags::RDONLY
        | rustix::fs::OFlags::DIRECTORY
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::CLOEXEC;
    let dir_mode = rustix::fs::Mode::RWXU
        | rustix::fs::Mode::RGRP
        | rustix::fs::Mode::XGRP
        | rustix::fs::Mode::ROTH
        | rustix::fs::Mode::XOTH;
    let mut cur: Option<std::fs::File> = None;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        for comp in parent.components() {
            match comp {
                Component::RootDir => {
                    let fd =
                        rustix::fs::openat(rustix::fs::CWD, "/", flags, rustix::fs::Mode::empty())
                            .map_err(std::io::Error::from)?;
                    cur = Some(std::fs::File::from(fd));
                }
                Component::CurDir => {
                    if cur.is_none() {
                        let fd = rustix::fs::openat(
                            rustix::fs::CWD,
                            ".",
                            flags,
                            rustix::fs::Mode::empty(),
                        )
                        .map_err(std::io::Error::from)?;
                        cur = Some(std::fs::File::from(fd));
                    }
                }
                Component::ParentDir => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "append parent path must not contain '..'",
                    ));
                }
                Component::Normal(seg) => {
                    let open_next = |parent_fd: Option<&std::fs::File>| match parent_fd {
                        Some(dirfd) => {
                            rustix::fs::openat(dirfd, seg, flags, rustix::fs::Mode::empty())
                        }
                        None => rustix::fs::openat(
                            rustix::fs::CWD,
                            seg,
                            flags,
                            rustix::fs::Mode::empty(),
                        ),
                    };
                    let fd = match open_next(cur.as_ref()) {
                        Ok(fd) => fd,
                        Err(rustix::io::Errno::NOENT) => {
                            let mk = match cur.as_ref() {
                                Some(dirfd) => rustix::fs::mkdirat(dirfd, seg, dir_mode),
                                None => rustix::fs::mkdirat(rustix::fs::CWD, seg, dir_mode),
                            };
                            match mk {
                                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                                Err(errno) => return Err(std::io::Error::from(errno)),
                            }
                            open_next(cur.as_ref()).map_err(std::io::Error::from)?
                        }
                        Err(errno) => return Err(std::io::Error::from(errno)),
                    };
                    cur = Some(std::fs::File::from(fd));
                }
                Component::Prefix(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "unsupported path prefix in append parent",
                    ));
                }
            }
        }
    }
    let dirfd = match cur {
        Some(fd) => fd,
        None => {
            let fd = rustix::fs::openat(rustix::fs::CWD, ".", flags, rustix::fs::Mode::empty())
                .map_err(std::io::Error::from)?;
            std::fs::File::from(fd)
        }
    };
    Ok((dirfd, leaf.to_os_string()))
}

fn append(path: &Path, text: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    let mut file = {
        let (parent_dir, leaf) = open_parent_dir_nofollow(path)?;
        let file_mode = rustix::fs::Mode::RUSR
            | rustix::fs::Mode::WUSR
            | rustix::fs::Mode::RGRP
            | rustix::fs::Mode::ROTH;
        let fd = rustix::fs::openat(
            &parent_dir,
            &leaf,
            rustix::fs::OFlags::CREATE
                | rustix::fs::OFlags::WRONLY
                | rustix::fs::OFlags::APPEND
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::NONBLOCK
                | rustix::fs::OFlags::CLOEXEC,
            file_mode,
        )
        .map_err(std::io::Error::from)?;
        std::fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let mut file = {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::File::options()
            .create(true)
            .append(true)
            .open(path)?
    };
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to append to non-regular file",
        ));
    }
    file.write_all(text.as_bytes())
}

/// Maximum bytes read from triage rules or `errors.summary.md` (4 MiB).
const TRIAGE_FILE_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Reads at most `max_bytes` from a regular file without following symlinks or
/// blocking on FIFOs (`O_NOFOLLOW | O_NONBLOCK` + FD `fstat`). Returns
/// `Err(ErrorKind::InvalidData, "file exceeds cap")` if the file exceeds
/// `max_bytes` so callers never silently triage truncated input.
fn read_regular_capped(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    use std::io::Read;
    let file = crate::tools::open_regular_nofollow(path)?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds cap",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
}

/// The log lines (without their time), the codes seen with the action
/// recorded for each, and the exit code.
fn judge(ctx: &Ctx) -> (Vec<String>, Vec<(String, String)>, i32) {
    let rules = match read_regular_capped(&ctx.repo_root.join(RULES_FILE), TRIAGE_FILE_MAX_BYTES) {
        Ok(rules) => rules,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (
                vec![format!("error=rules_file_missing path={RULES_FILE}")],
                Vec::new(),
                1,
            );
        }
        Err(e) => {
            return (
                vec![format!(
                    "error=rules_file_unreadable path={RULES_FILE} cause={e}"
                )],
                Vec::new(),
                1,
            );
        }
    };
    let path = ctx.machine_logs_dir().join("errors.summary.md");
    let summary = match read_regular_capped(&path, TRIAGE_FILE_MAX_BYTES) {
        Ok(summary) => summary,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (
                vec![format!("noop=no_summary path={}", path.display())],
                Vec::new(),
                0,
            );
        }
        Err(e) => {
            return (
                vec![format!(
                    "error=summary_unreadable path={} cause={e}",
                    path.display()
                )],
                Vec::new(),
                1,
            );
        }
    };
    if summary.contains("Zero ERROR-level events") {
        return (vec!["status=all_green".to_string()], Vec::new(), 0);
    }
    let codes = active_codes(&summary);
    if codes.is_empty() {
        return (vec!["status=no_codes_extracted".to_string()], Vec::new(), 0);
    }
    let mut lines = vec![format!("status=processing codes_seen={}", codes.join(","))];
    let mut seen = Vec::new();
    let rule_actions = parse_rule_actions(&rules);
    for code in codes {
        let (line, recorded) = match rule_actions.get(code.as_str()).copied() {
            None => (
                "action=escalate reason=no_matching_rule".to_string(),
                "escalate_unmatched".to_string(),
            ),
            Some(a @ ("silence" | "escalate")) => (format!("action={a}"), a.to_string()),
            Some(a) => (
                format!("action={a} execute=no reason=this_command_never_runs_a_fix"),
                format!("{a}_deferred"),
            ),
        };
        lines.push(format!("code={code} {line}"));
        seen.push((code, recorded));
    }
    lines.push("status=done".to_string());
    (lines, seen, 0)
}

/// Judges the active errors, prints and records the result, and returns the
/// exit code: 0, or 1 when the rules file is missing/unreadable, the summary is
/// oversized/corrupt/unreadable, or a record could not be written.
pub fn run_cli(ctx: &Ctx) -> i32 {
    let now = chrono::Utc::now();
    let (lines, seen, mut code) = judge(ctx);
    let stamp = now.format("%Y-%m-%dT%H:%M:%SZ");
    let log: String = lines
        .iter()
        .map(|l| format!("{stamp} error-triage {l}\n"))
        .collect();
    let seen: String = seen
        .iter()
        .map(|(c, action)| {
            let row = json!({"signature": "-", "code": c, "action": action, "ts": now.timestamp()});
            format!("{row}\n")
        })
        .collect();
    let mut out = std::io::stdout().lock();
    let _ignored = out.write_all(log.as_bytes());
    let state = config::state_dir(&ctx.repo_root).join(SEEN_FILE);
    let mut writes = vec![append(&ctx.logs_dir().join(AUTO_FIX_LOG), &log)];
    if !seen.is_empty() {
        writes.push(append(&state, &seen));
    }
    for e in writes.into_iter().filter_map(Result::err) {
        let _ignored = writeln!(
            out,
            "{stamp} error-triage error=record_not_written cause={e}"
        );
        code = 1;
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EndpointsConfig;

    const SUMMARY: &str = "## Top 10 active error signatures\n\n\
        | # | signature | code | severity | count |\n\
        |---|-----------|------|----------|-------|\n\
        | 1 | `aa` | DH-901 | critical | 3 |\n\
        | 2 | `bb` | - | - | 1 |\n\
        | 3 | `cc` | HOT-PATH-STALL-01 | high | 1 |\n\
        | 4 | `dd` | DH-901 | critical | 1 |\n";

    const RULES: &str = "rules:\n\
        \x20 # code: DH-901 in a comment is not a rule\n\
        \x20 - name: a\n    match:\n      code: DH-901   # note\n    action: escalate\n\
        \x20 - name: b\n    match:\n      code: DATA-805\n    action: auto_fix\n\
        \x20 - name: c\n    match:\n      code: DH-901\n    action: silence\n";

    #[test]
    fn test_active_codes_reads_the_code_column_once_each() {
        assert_eq!(active_codes(SUMMARY), ["DH-901", "HOT-PATH-STALL-01"]);
        assert!(active_codes("| Gap | Status | DH-901 |\n").is_empty());
        assert!(active_codes("").is_empty());
    }

    #[test]
    fn test_action_for_takes_the_first_rule_of_the_code() {
        assert_eq!(action_for(RULES, "DH-901"), Some("escalate"));
        assert_eq!(action_for(RULES, "DATA-805"), Some("auto_fix"));
        assert_eq!(action_for(RULES, "DH-90"), None);
        // An action before any matching code belongs to another rule.
        assert_eq!(
            action_for("- name: x\n  action: silence\n  code: A-1\n", "A-1"),
            None
        );
    }

    /// Every code the real rules file names resolves to a valid action.
    #[test]
    fn the_real_rules_file_answers_for_every_code_it_names() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(RULES_FILE);
        let rules = std::fs::read_to_string(path).unwrap();
        let codes: Vec<&str> = rules
            .lines()
            .filter_map(|l| value_of(l, "code"))
            .filter(|c| !c.is_empty())
            .collect();
        assert!(codes.len() > 100, "only {} rules read", codes.len());
        let rule_map = parse_rule_actions(&rules);
        for code in codes {
            let action = action_for(&rules, code);
            assert_eq!(rule_map.get(code).copied(), action, "parity for {code}");
            assert!(
                matches!(
                    action,
                    Some("silence" | "escalate" | "auto_fix" | "auto_restart")
                ),
                "{code}: {action:?}"
            );
        }
    }

    #[test]
    fn test_wave48_parse_rule_actions_and_active_codes_o1_dedup() {
        let map = parse_rule_actions(RULES);
        // First rule wins even when a later rule shares the same code.
        assert_eq!(map.get("DH-901").copied(), Some("escalate"));
        assert_eq!(map.get("DATA-805").copied(), Some("auto_fix"));
        assert_eq!(map.get("DH-90").copied(), None);
        // Action before any code does not bind to a following code.
        let orphan = parse_rule_actions("- name: x\n  action: silence\n  code: A-1\n");
        assert!(orphan.is_empty());

        // Order-preserving dedup across repeated codes and non-table rows.
        let dup_summary = "| 1 | `a` | C-2 | high | 5 |\n\
            | 2 | `b` | C-1 | high | 4 |\n\
            | 3 | `c` | C-2 | high | 3 |\n\
            | 4 | `d` | C-3 | high | 2 |\n\
            | 5 | `e` | C-1 | high | 1 |\n";
        assert_eq!(active_codes(dup_summary), ["C-2", "C-1", "C-3"]);
    }

    #[test]
    fn test_run_cli_records_every_code_and_runs_nothing() {
        let root = std::env::temp_dir().join(format!("tv-triage-{}", std::process::id()));
        let _ignored = std::fs::remove_dir_all(&root);
        let ctx = Ctx {
            repo_root: root.clone(),
            cfg: EndpointsConfig::default(),
        };
        std::fs::create_dir_all(root.join("data/logs/machine")).unwrap();
        // No rules file: a configuration fault, not a quiet success.
        assert_eq!(run_cli(&ctx), 1);

        append(&root.join(RULES_FILE), RULES).unwrap();
        assert_eq!(run_cli(&ctx), 0);
        let summary = root.join("data/logs/machine/errors.summary.md");
        let table = SUMMARY.replace("| - | - | 1 |", "| DATA-805 | high | 1 |");
        std::fs::write(&summary, table).unwrap();
        assert_eq!(run_cli(&ctx), 0);
        std::fs::write(&summary, "**Zero ERROR-level events**\n").unwrap();
        assert_eq!(run_cli(&ctx), 0);

        let log = std::fs::read_to_string(root.join("data/logs").join(AUTO_FIX_LOG)).unwrap();
        for want in [
            "error=rules_file_missing",
            "noop=no_summary",
            "codes_seen=DH-901,DATA-805,HOT-PATH-STALL-01",
            "code=DH-901 action=escalate\n",
            "code=DATA-805 action=auto_fix execute=no",
            "code=HOT-PATH-STALL-01 action=escalate reason=no_matching_rule",
            "status=done",
            "status=all_green",
        ] {
            assert!(log.contains(want), "missing {want:?} in {log}");
        }
        let seen = std::fs::read_to_string(root.join(".claude/state").join(SEEN_FILE)).unwrap();
        let actions: Vec<String> = seen
            .lines()
            .map(|l| {
                let v: serde_json::Value = serde_json::from_str(l).unwrap();
                format!(
                    "{} {}",
                    v["code"].as_str().unwrap(),
                    v["action"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(
            actions,
            [
                "DH-901 escalate",
                "DATA-805 auto_fix_deferred",
                "HOT-PATH-STALL-01 escalate_unmatched"
            ]
        );
        let _ignored = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn test_wave43_triage_judge_rejects_symlinks_and_fifos_without_blocking() {
        let root = std::env::temp_dir().join(format!("tv-triage-w43-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".claude/triage")).unwrap();
        std::fs::create_dir_all(root.join("data/logs/machine")).unwrap();
        let ctx = Ctx {
            repo_root: root.clone(),
            cfg: EndpointsConfig::default(),
        };

        // 1) Symlink at rules file -> refused (exit 1, rules_file_unreadable).
        let real_rules = root.join("real-rules.yaml");
        std::fs::write(&real_rules, RULES).unwrap();
        let rules_path = root.join(RULES_FILE);
        std::os::unix::fs::symlink(&real_rules, &rules_path).unwrap();
        let (lines, _, code) = judge(&ctx);
        assert_eq!(code, 1);
        assert!(
            lines[0].contains("error=rules_file_unreadable"),
            "{lines:?}"
        );

        // 2) FIFO at rules file -> fails immediately without hanging (exit 1).
        std::fs::remove_file(&rules_path).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &rules_path,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RWXU,
            0,
        )
        .unwrap();
        let (lines, _, code) = judge(&ctx);
        assert_eq!(code, 1);
        assert!(
            lines[0].contains("error=rules_file_unreadable"),
            "{lines:?}"
        );

        // 3) Regular rules file + symlink / FIFO at errors.summary.md -> fails non-zero without hanging.
        std::fs::remove_file(&rules_path).unwrap();
        std::fs::write(&rules_path, RULES).unwrap();
        let real_summary = root.join("real-summary.md");
        std::fs::write(&real_summary, SUMMARY).unwrap();
        let summary_path = root.join("data/logs/machine/errors.summary.md");
        std::os::unix::fs::symlink(&real_summary, &summary_path).unwrap();
        let (lines, _, code) = judge(&ctx);
        assert_eq!(code, 1);
        assert!(lines[0].contains("error=summary_unreadable"), "{lines:?}");

        std::fs::remove_file(&summary_path).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &summary_path,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RWXU,
            0,
        )
        .unwrap();
        let (lines, _, code) = judge(&ctx);
        assert_eq!(code, 1);
        assert!(lines[0].contains("error=summary_unreadable"), "{lines:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_read_regular_capped_rejects_oversize_and_judge_fails_nonzero_on_corrupt_or_oversize_summary()
     {
        let root = std::env::temp_dir().join(format!("tv-triage-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".claude/triage")).unwrap();
        std::fs::create_dir_all(root.join("data/logs/machine")).unwrap();

        // Exact cap succeeds; cap + 1 fails with InvalidData ("file exceeds cap").
        let probe = root.join("probe.txt");
        std::fs::write(&probe, "12345678").unwrap();
        assert_eq!(read_regular_capped(&probe, 8).unwrap(), "12345678");
        let err = read_regular_capped(&probe, 7).expect_err("cap + 1 must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("file exceeds cap"),
            "unexpected error: {err}"
        );

        let ctx = Ctx {
            repo_root: root.clone(),
            cfg: EndpointsConfig::default(),
        };
        let rules_path = root.join(RULES_FILE);
        std::fs::write(&rules_path, RULES).unwrap();
        let summary_path = root.join("data/logs/machine/errors.summary.md");

        // Missing summary (NotFound) -> noop exit 0.
        let (lines, _, code) = judge(&ctx);
        assert_eq!(code, 0);
        assert!(lines[0].contains("noop=no_summary"), "{lines:?}");

        // Invalid UTF-8 corrupt summary -> non-zero exit 1.
        std::fs::write(&summary_path, [0xff_u8, 0xfe, 0xfd]).unwrap();
        let (lines, _, code) = judge(&ctx);
        assert_eq!(code, 1);
        assert!(lines[0].contains("error=summary_unreadable"), "{lines:?}");

        // Oversized summary (> TRIAGE_FILE_MAX_BYTES) -> non-zero exit 1 ("file exceeds cap").
        let oversized = vec![b'a'; (TRIAGE_FILE_MAX_BYTES as usize) + 1];
        std::fs::write(&summary_path, &oversized).unwrap();
        let (lines, _, code) = judge(&ctx);
        assert_eq!(code, 1);
        assert!(lines[0].contains("error=summary_unreadable"), "{lines:?}");
        assert!(lines[0].contains("file exceeds cap"), "{lines:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn test_wave44_triage_append_refuses_symlinks_and_fifos() {
        let root =
            std::env::temp_dir().join(format!("tv-triage-w44-append-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // 1) Regular file append succeeds.
        let target = root.join("regular.log");
        append(&target, "first\n").expect("append regular file");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "first\n");

        // 2) Symlink append is refused by O_NOFOLLOW and target stays untouched.
        let link = root.join("auto-fix.log");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(
            append(&link, "poison\n").is_err(),
            "O_NOFOLLOW must refuse appending through a symlink"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "first\n",
            "symlink target must not be modified"
        );

        // 3) FIFO append fails immediately via O_NONBLOCK without blocking.
        let fifo = root.join("auto-fix.fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RWXU,
            0,
        )
        .unwrap();
        assert!(
            append(&fifo, "line\n").is_err(),
            "FIFO append must fail immediately via O_NONBLOCK"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn test_wave44_triage_append_rejects_reader_present_fifo_and_symlinked_parent() {
        use std::io::Read as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let root =
            std::env::temp_dir().join(format!("tv-triage-w44-fifo-reader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // 1) Reader-present FIFO: openat(WRONLY|NONBLOCK) succeeds, fstat rejects
        //    with InvalidInput BEFORE writing any byte.
        let fifo = root.join("reader-present.fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RWXU,
            0,
        )
        .unwrap();
        let mut reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(&fifo)
            .expect("open non-blocking FIFO reader");

        let err = append(&fifo, "must-never-be-written\n")
            .expect_err("reader-present FIFO must be rejected before write");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        let mut buf = [0u8; 64];
        match reader.read(&mut buf) {
            Ok(0) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("expected zero bytes written to FIFO, got {other:?}"),
        }

        // 2) Symlinked parent directory is refused by component-by-component
        //    openat(DIRECTORY | NOFOLLOW | CLOEXEC) without creating target.
        let real_dir = root.join("real_dir");
        std::fs::create_dir_all(&real_dir).unwrap();
        let sym_parent = root.join("sym_parent");
        std::os::unix::fs::symlink(&real_dir, &sym_parent).unwrap();
        assert!(
            append(&sym_parent.join("nested/auto-fix.log"), "poison\n").is_err(),
            "symlinked parent directory must be refused"
        );
        assert!(
            !real_dir.join("nested").exists(),
            "symlinked parent traversal must not create directories or files in target"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
