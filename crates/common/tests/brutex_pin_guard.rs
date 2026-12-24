//! brutex's shared tools stay READ only, locked to ONE commit, behind one
//! module (owner 2026-12-24, "Yes to all three";
//! `.claude/rules/project/brutex-strategy-host-2026-10-29.md` §3.1).
//!
//! What fails here:
//! * a git dependency on any other repository, or one that names a branch, a
//!   tag, a version, a path or a short commit, in any manifest of this
//!   repository, or one declared anywhere but the root `Cargo.toml` or under a
//!   name that does not start with `brutex_`;
//! * two brutex crates locked to different commits;
//! * a `Cargo.lock` git source that is not that exact commit, or a brutex
//!   crate nobody listed in [`BRUTEX_PACKAGES`];
//! * `deny.toml` allowing any other git source;
//! * a file other than `brutex_tools.rs` naming the dependency, or a new
//!   caller of that module, renamed imports included;
//! * Dependabot allowed to propose a pin move (its pull requests merge
//!   themselves once the checks are green; a pin move must not).
//!
//! Limit: this reads the files. Whether the commit can still be fetched is
//! only known when cargo fetches it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const BRUTEX_URL: &str = "https://github.com/SJParthi/brutex";

/// The brutex crates this build may lock. Adding one is a reviewed change.
const BRUTEX_PACKAGES: &[&str] = &["greeks"];

/// The one file that may name the brutex dependency.
const BOUNDARY: &str = "crates/app/src/brutex_tools.rs";

/// The files that may call the boundary module. An order path is added here
/// only with the switch that turns it on.
const BOUNDARY_CALLERS: &[&str] = &[
    "crates/app/src/main.rs",
    // The option chain's volatility and Greeks. It only shows and saves them
    // (`crates/app/tests/option_chain_isolation_guard.rs`).
    "crates/app/src/option_chain/greeks.rs",
    // The morning check's known answers (2026-12-24). It only shows.
    "crates/app/src/premarket/known_answers.rs",
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn read_toml(path: &Path) -> toml::Table {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .parse::<toml::Table>()
        .unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

/// Every table with a `git` key, anywhere in a manifest: dependencies of every
/// kind, target tables, `[patch]`.
fn git_tables(name: &str, value: &toml::Value, out: &mut Vec<(String, toml::Table)>) {
    match value {
        toml::Value::Table(table) => {
            if table.contains_key("git") {
                out.push((name.to_string(), table.clone()));
            }
            for (key, inner) in table {
                git_tables(key, inner, out);
            }
        }
        toml::Value::Array(items) => {
            for inner in items {
                git_tables(name, inner, out);
            }
        }
        _ => {}
    }
}

fn is_full_commit(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The commit a git dependency is locked to, or why it is refused.
fn pinned_commit(dependency: &toml::Table) -> Result<String, String> {
    let text = |key: &str| dependency.get(key).and_then(toml::Value::as_str);
    if text("git") != Some(BRUTEX_URL) {
        return Err(format!("git source is not {BRUTEX_URL}"));
    }
    if let Some(extra) = dependency
        .keys()
        .find(|k| !matches!(k.as_str(), "git" | "rev" | "package"))
    {
        return Err(format!("key `{extra}` is not allowed on a brutex pin"));
    }
    match text("rev") {
        Some(rev) if is_full_commit(rev) => Ok(rev.to_string()),
        other => Err(format!("rev must be a full 40-digit commit, got {other:?}")),
    }
}

/// What is wrong with the git packages of a lock file.
fn lock_problems(lock: &toml::Table, commit: &str) -> Vec<String> {
    let expected = format!("git+{BRUTEX_URL}?rev={commit}#{commit}");
    let packages = lock.get("package").and_then(toml::Value::as_array);
    packages
        .into_iter()
        .flatten()
        .filter_map(|package| {
            let text = |key: &str| package.get(key).and_then(toml::Value::as_str);
            let name = text("name").unwrap_or("?");
            let source = text("source")?;
            if !source.starts_with("git+") {
                return None;
            }
            if source != expected {
                return Some(format!("{name}: locked to {source}, expected {expected}"));
            }
            (!BRUTEX_PACKAGES.contains(&name)).then(|| format!("{name}: not in BRUTEX_PACKAGES"))
        })
        .collect()
}

fn manifests() -> Vec<PathBuf> {
    let root = root();
    let mut out = vec![
        root.join("Cargo.toml"),
        root.join("fuzz/Cargo.toml"),
        root.join("scripts/dep-freshness/Cargo.toml"),
    ];
    for entry in std::fs::read_dir(root.join("crates"))
        .expect("crates dir")
        .flatten()
    {
        let manifest = entry.path().join("Cargo.toml");
        if manifest.is_file() {
            out.push(manifest);
        }
    }
    assert!(out.len() > 8, "only {} manifests found", out.len());
    out
}

/// The one commit every brutex dependency is locked to, and the names the
/// source uses for those crates.
fn the_pin() -> (String, BTreeSet<String>) {
    let root_manifest = root().join("Cargo.toml");
    let mut commits = BTreeSet::new();
    let mut names = BTreeSet::new();
    for path in manifests() {
        let mut found = Vec::new();
        git_tables("", &toml::Value::Table(read_toml(&path)), &mut found);
        for (name, dependency) in found {
            // One place to move the pin, and a name the source scan can see.
            assert_eq!(
                path, root_manifest,
                "`{name}`: declare a git dependency in the root Cargo.toml only"
            );
            assert!(
                name.starts_with("brutex_"),
                "`{name}`: name a brutex crate `brutex_...`"
            );
            names.insert(name.clone());
            match pinned_commit(&dependency) {
                Ok(commit) => {
                    commits.insert(commit);
                }
                Err(why) => panic!("{}: `{name}`: {why}", path.display()),
            }
        }
    }
    assert_eq!(
        commits.len(),
        1,
        "every brutex crate must be locked to the same single commit: {commits:?}"
    );
    (commits.pop_first().expect("one commit"), names)
}

#[test]
fn brutex_dependencies_are_locked_to_one_exact_commit() {
    let (commit, _) = the_pin();
    let lock = read_toml(&root().join("Cargo.lock"));
    assert_eq!(lock_problems(&lock, &commit), Vec::<String>::new());
    for package in BRUTEX_PACKAGES {
        assert!(
            lock["package"]
                .as_array()
                .expect("package list")
                .iter()
                .any(|p| {
                    p["name"].as_str() == Some(*package)
                        && p.get("source")
                            .and_then(toml::Value::as_str)
                            .is_some_and(|s| s.starts_with("git+"))
                }),
            "{package} is listed here and not in Cargo.lock: remove it from BRUTEX_PACKAGES"
        );
    }
    for other in ["fuzz/Cargo.lock", "scripts/dep-freshness/Cargo.lock"] {
        let lock = read_toml(&root().join(other));
        assert_eq!(
            lock_problems(&lock, &commit),
            Vec::<String>::new(),
            "{other}"
        );
    }
}

#[test]
fn deny_toml_allows_brutex_and_no_other_git_source() {
    let deny = read_toml(&root().join("deny.toml"));
    let sources = deny["sources"].as_table().expect("[sources]");
    assert_eq!(sources["unknown-git"].as_str(), Some("deny"));
    assert_eq!(sources["unknown-registry"].as_str(), Some("deny"));
    assert_eq!(sources["required-git-spec"].as_str(), Some("rev"));
    let allowed: Vec<&str> = sources["allow-git"]
        .as_array()
        .expect("allow-git")
        .iter()
        .filter_map(toml::Value::as_str)
        .collect();
    assert_eq!(allowed, vec![BRUTEX_URL]);
    // `allow-org` and `private` would each admit more.
    assert!(!sources.contains_key("allow-org"));
    assert!(!sources.contains_key("private"));
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Whether `body` uses the boundary module, under its own name or a new one.
fn calls_the_boundary(body: &str) -> bool {
    body.contains("brutex_tools::") || body.contains("brutex_tools as ")
}

/// Dependabot's pull requests arm auto-merge, and a pin move may never merge
/// by itself (section 3.1).
#[test]
fn dependabot_never_moves_the_pin() {
    let path = root().join(".github/dependabot.yml");
    let body = std::fs::read_to_string(&path).expect("dependabot.yml");
    let cargo = body
        .split("- package-ecosystem:")
        .find(|block| block.trim_start().starts_with("\"cargo\""))
        .expect("cargo block");
    let ignored = cargo
        .split_once("\n    ignore:\n")
        .map_or("", |(_, rest)| rest);
    for package in BRUTEX_PACKAGES {
        assert!(
            ignored.contains(&format!("- dependency-name: \"{package}\"\n")),
            "{package} must stay on the cargo `ignore` list of dependabot.yml"
        );
    }
}

#[test]
fn brutex_types_stay_behind_one_module() {
    let root = root();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root.join("crates"))
        .expect("crates dir")
        .flatten()
    {
        for part in ["src", "benches"] {
            rust_files(&entry.path().join(part), &mut files);
        }
    }
    assert!(files.len() > 200, "only {} files walked", files.len());
    let (_, crates) = the_pin();
    let mut named = BTreeSet::new();
    let mut callers = BTreeSet::new();
    for file in &files {
        let body = std::fs::read_to_string(file).unwrap_or_default();
        let shown = file
            .strip_prefix(&root)
            .unwrap_or(file)
            .display()
            .to_string();
        if crates.iter().any(|name| body.contains(name.as_str())) {
            named.insert(shown.clone());
        }
        if calls_the_boundary(&body) {
            callers.insert(shown);
        }
    }
    assert_eq!(named, BTreeSet::from([BOUNDARY.to_string()]));
    assert_eq!(
        callers,
        BOUNDARY_CALLERS
            .iter()
            .map(ToString::to_string)
            .collect::<BTreeSet<String>>()
    );
}

#[test]
fn the_pin_checks_bite() {
    let a = "4bbd37df547b38f47a14d8e1b970df85540a395f";
    let check = |line: &str| {
        let table: toml::Table = format!("[workspace.dependencies]\nx = {{ {line} }}")
            .parse::<toml::Table>()
            .expect("fixture");
        let mut found = Vec::new();
        git_tables("", &toml::Value::Table(table), &mut found);
        assert_eq!(found.len(), 1, "{line}");
        pinned_commit(&found[0].1)
    };
    let git = format!("git = \"{BRUTEX_URL}\"");
    assert_eq!(
        check(&format!("package = \"greeks\", {git}, rev = \"{a}\"")),
        Ok(a.to_string())
    );
    for bad in [
        git.clone(),
        format!("{git}, branch = \"main\""),
        format!("{git}, tag = \"v1\", rev = \"{a}\""),
        format!("{git}, rev = \"4bbd37d\""),
        format!("{git}, rev = \"{}\"", a.to_uppercase()),
        format!("{git}, rev = \"{a}\", version = \"0.1\""),
        format!("git = \"https://github.com/someone/brutex\", rev = \"{a}\""),
    ] {
        assert!(check(&bad).is_err(), "{bad}");
    }

    assert!(calls_the_boundary("use crate::brutex_tools as tools;"));
    assert!(calls_the_boundary(
        "use crate::brutex_tools::option_greeks;"
    ));
    assert!(!calls_the_boundary("pub mod brutex_tools;"));

    let lock = |name: &str, source: &str| -> toml::Table {
        format!("[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\nsource = \"{source}\"\n")
            .parse::<toml::Table>()
            .expect("fixture")
    };
    let good = format!("git+{BRUTEX_URL}?rev={a}#{a}");
    assert!(lock_problems(&lock("greeks", &good), a).is_empty());
    assert_eq!(lock_problems(&lock("costs", &good), a).len(), 1);
    let moved = good.replace('4', "5");
    assert_eq!(lock_problems(&lock("greeks", &moved), a).len(), 1);
    let registry = "registry+https://github.com/rust-lang/crates.io-index";
    assert!(lock_problems(&lock("serde", registry), a).is_empty());
}
