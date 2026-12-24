//! The raw rebuild check (`tv-raw-rebuild-check`, owner Quote 68 step 5)
//! stays offline and read-only.
//!
//! It folds recorded frames through the live drain's own code, so two things
//! must hold, and the build fails when either stops holding:
//!
//! 1. The tool never writes to the bucket or the database, never places an
//!    order, never pages and never starts a process ([`BANNED_IN_TOOL`]).
//! 2. No live module uses the tool or its pieces ([`TOOL_ONLY`]): a writer
//!    that keeps its rows, or a queue that throws sealed candles away, must
//!    never reach the live lane.
//!
//! Code only: whole-line comments and everything from a file's test module on
//! are left out. Each rule has a bite test.

use std::path::{Path, PathBuf};

/// The tool's own files, relative to the repository.
const TOOL_FILES: [&str; 6] = [
    "crates/app/src/raw_rebuild/mod.rs",
    "crates/app/src/raw_rebuild/compare.rs",
    "crates/app/src/raw_rebuild/export.rs",
    "crates/app/src/raw_rebuild/input.rs",
    "crates/app/src/dhan_feed_stack/raw_rows.rs",
    "crates/app/src/bin/tv_raw_rebuild_check.rs",
];

/// What the tool's code may never contain.
const BANNED_IN_TOOL: [&str; 24] = [
    "put_object",
    "put_if_absent",
    "delete_object",
    "copy_object",
    "multipart",
    "copy_file_verified",
    "upload_file",
    "aws_sdk",
    "aws_config",
    "reqwest",
    "questdb::",
    "QuestDb",
    ".flush(",
    "split_for_offload",
    "oms::",
    "order_runtime",
    "place_order",
    "NotificationEvent",
    "notification::",
    "error!(",
    "Level::ERROR",
    "Command::new",
    "TcpStream",
    "tokio::spawn",
];

/// Names only the tool may use, each with the files that define it.
const TOOL_ONLY: [(&str, &[&str]); 7] = [
    ("raw_rebuild", &["crates/app/src/lib.rs"]),
    ("raw_rows::", &[]),
    ("RawRowSource", &[]),
    (
        "install_discarding_seal_sender",
        &["crates/storage/src/seal_writer_runner.rs"],
    ),
    ("TickWriter::capture(", &[]),
    ("DepthWriter::capture_book(", &[]),
    (
        "take_book_rows(",
        &["crates/storage/src/depth_persistence.rs"],
    ),
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// A file's code before its test module, without whole-line comments.
fn code_of(source: &str) -> String {
    let end = ["#[cfg(test)]\nmod ", "#[cfg(test)]\n#[path"]
        .iter()
        .filter_map(|m| source.find(m))
        .min()
        .unwrap_or(source.len());
    source[..end]
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn banned_in(code: &str) -> Vec<&'static str> {
    BANNED_IN_TOOL
        .into_iter()
        .filter(|t| code.contains(t))
        .collect()
}

fn tool_names_in(rel: &str, code: &str) -> Vec<&'static str> {
    TOOL_ONLY
        .iter()
        .filter(|(name, homes)| code.contains(name) && !homes.contains(&rel))
        .map(|(name, _)| *name)
        .collect()
}

/// Every production source file, relative to the repository, sorted.
fn sources() -> Vec<String> {
    let base = root();
    let mut out = Vec::new();
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(base.join("crates"))
        .expect("crates")
        .map(|e| e.expect("entry").path().join("src"))
        .filter(|p| p.is_dir())
        .collect();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("readable folder") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let rel = path
                .strip_prefix(&base)
                .expect("inside")
                .to_string_lossy()
                .replace('\\', "/");
            if rel.ends_with(".rs") && !rel.ends_with("tests.rs") {
                out.push(rel);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn the_tool_never_writes_orders_or_pages() {
    for file in TOOL_FILES {
        let code = code_of(&read(file));
        assert!(code.len() > 100, "{file} has no code to scan");
        assert_eq!(banned_in(&code), Vec::<&str>::new(), "{file}");
    }
}

#[test]
fn no_live_module_uses_the_tool() {
    let files = sources();
    assert!(
        files.len() > 200,
        "the scan found only {} files",
        files.len()
    );
    for file in files {
        if TOOL_FILES.contains(&file.as_str()) {
            continue;
        }
        let used = tool_names_in(&file, &code_of(&read(&file)));
        assert_eq!(used, Vec::<&str>::new(), "{file} uses the offline tool");
    }
    // The one file allowed to name the module only declares it.
    let lib = code_of(&read("crates/app/src/lib.rs"));
    assert_eq!(lib.matches("raw_rebuild").count(), 1);
    assert!(lib.contains("pub mod raw_rebuild;"));
    assert!(!code_of(&read("crates/app/src/main.rs")).contains("raw_rebuild"));
}

#[test]
fn the_scanners_see_a_planted_violation() {
    let planted = "fn a() {}\n    s3.delete_object();\n// error!( in a comment\n";
    assert_eq!(banned_in(&code_of(planted)), vec!["delete_object"]);
    let live = "let w = TickWriter::capture(Feed::Dhan);\n";
    assert_eq!(
        tool_names_in("crates/app/src/main.rs", &code_of(live)),
        vec!["TickWriter::capture("]
    );
    let after_tests = "fn a() {}\n#[cfg(test)]\nmod tests { use crate::raw_rebuild; }";
    assert!(tool_names_in("crates/app/src/main.rs", &code_of(after_tests)).is_empty());
}
