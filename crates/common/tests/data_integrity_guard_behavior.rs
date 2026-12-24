//! Runs the real price-corruption hook on small synthetic trees.
//!
//! Regression 2026-12-24: checks 2, 3 and 4 of
//! `.claude/hooks/data-integrity-guard.sh` wrote `\|` inside `grep -E`, where
//! it is a literal pipe, so they never matched and the guard always said CLEAN.
//! Each check must block its own bad line here.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Where the scanned file sits in the synthetic tree: a path the hook covers.
const SCANNED: &str = "crates/storage/src/prices.rs";

fn hook() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/hooks/data-integrity-guard.sh")
}

struct Tree(PathBuf);

impl Tree {
    fn new(name: &str, source: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("tv-data-integrity-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let file = root.join(SCANNED);
        fs::create_dir_all(file.parent().expect("parent")).expect("fixture folder");
        fs::write(&file, source).expect("fixture source");
        Self(root)
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The hook's exit code and report for one source file.
fn run_hook(name: &str, source: &str) -> (Option<i32>, String) {
    let tree = Tree::new(name, source);
    let output = Command::new("bash")
        .args(["--noprofile", "--norc", "-p"])
        .arg(hook())
        .arg(&tree.0)
        .arg(SCANNED)
        .stdin(Stdio::null())
        .output()
        .expect("run the data-integrity hook");
    let report = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), report)
}

#[test]
fn every_price_corruption_check_blocks_its_own_bad_line() {
    for (name, line) in [
        ("from", "let p = f64::from(last_price);"),
        ("cast", "let p = last_price as f64;"),
        ("round", "let p = (tick.ltp * 20.0).round() / 20.0;"),
        ("floor", "let p = close.floor();"),
        ("ceil", "let p = strike.ceil();"),
        ("parse", "let p = format!(\"{ltp}\").parse::<f64>();"),
    ] {
        let (code, report) = run_hook(name, &format!("fn f() {{\n    {line}\n}}\n"));
        assert_eq!(code, Some(2), "{name}: {line} must be blocked\n{report}");
        assert!(report.contains(line), "{name}: line not named\n{report}");
    }
}

#[test]
fn clean_exempted_and_test_only_lines_pass() {
    let source = "fn f(count: usize, close: f64) -> f64 {\n    \
                  let n = count as f64;\n    \
                  let q = (close * 100.0).round(); // APPROVED: RAM only\n    n + q\n}\n\
                  #[cfg(test)]\nmod tests {\n    fn g(price: f32) -> f64 {\n        \
                  price as f64\n    }\n}\n";
    let (code, report) = run_hook("clean", source);
    assert_eq!(code, Some(0), "{report}");
    assert!(report.contains("CLEAN"), "{report}");
}
