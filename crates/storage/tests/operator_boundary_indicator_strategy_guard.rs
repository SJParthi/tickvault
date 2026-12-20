//! §28 operator-boundary guard — `crates/trading/src/indicator/` +
//! `crates/trading/src/strategy/` are FROZEN.
//!
//! Source-scan ratchet promised by
//! `.claude/rules/project/daily-universe-scope-expansion-2026-05-27.md` §28
//! (operator verbatim 2026-05-27: "as of now don't even touch indicators and
//! strategies area dude okay?").
//!
//! Every `.rs` file under the two frozen directories is content-pinned by an
//! FNV-1a 64-bit hash + byte length + line count, captured 2026-06-06. ANY edit
//! to ANY of those files — even a comment or a whitespace change — flips the pin
//! and FAILS THE BUILD. That is the §28 mechanism: the boundary holds "until the
//! boundary is lifted".
//!
//! ## Lifting the boundary (the conscious ritual)
//! When the operator EXPLICITLY lifts §28 with a dated quote:
//!   1. Edit `.claude/rules/project/daily-universe-scope-expansion-2026-05-27.md`
//!      §28 to record the lift (dated operator quote).
//!   2. Re-bless the manifest below: run
//!      `BLESS_BOUNDARY=1 cargo test -p tickvault-storage \
//!        --test operator_boundary_indicator_strategy_guard -- --nocapture`
//!      and paste the printed manifest over `BOUNDARY_FILES`.
//!
//! Never re-bless without step 1 — the whole point is that touching this area is
//! a deliberate, recorded operator decision.
//!
//! Why FNV-1a and not SHA-256: a new workspace dependency needs operator approval
//! (CLAUDE.md), and this is regression-evidence, not adversarial crypto. FNV-1a is
//! deterministic + version-stable across Rust releases (unlike
//! `std::hash::DefaultHasher`), so it is the correct tool for a persisted pin.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The two frozen directories, relative to repo root.
const FROZEN_DIRS: &[&str] = &[
    "crates/trading/src/indicator",
    "crates/trading/src/strategy",
];

/// `engine.rs` field §28 names specifically ("the states field unchanged").
const ENGINE_REL: &str = "crates/trading/src/indicator/engine.rs";
const ENGINE_STATES_FIELD: &str = "states: Vec<IndicatorState>,";

/// Content pin captured 2026-06-06; re-blessed 2026-06-29 (§28.1), 2026-08-07
/// (§28.2/§28.3), 2026-08-09 (§28.4), and 2026-12-15 (§28.8 narrow BUG-1 lift:
/// `indicator/engine.rs` + `indicator/types.rs` ONLY; all 10 other pins unchanged).
/// Tuple = (path-relative-to-repo-root, fnv1a64, byte_len, line_count).
const BOUNDARY_FILES: &[(&str, u64, usize, usize)] = &[
    (
        "crates/trading/src/indicator/engine.rs",
        0x9e311d0038aa22ee,
        95612,
        2424,
    ),
    (
        "crates/trading/src/indicator/mod.rs",
        0xcd18e8edd8661e9b,
        351,
        13,
    ),
    (
        "crates/trading/src/indicator/obi.rs",
        0x2917677e0aec6fff,
        19913,
        576,
    ),
    (
        "crates/trading/src/indicator/tests.rs",
        0x999a9e601788245c,
        14705,
        466,
    ),
    (
        "crates/trading/src/indicator/types.rs",
        0x14583b5585d4515d,
        38422,
        1113,
    ),
    (
        "crates/trading/src/strategy/config.rs",
        0x1391a4e2d0fbefb4,
        41924,
        1425,
    ),
    (
        "crates/trading/src/strategy/config_tests.rs",
        0x03c7b91bff066111,
        11495,
        459,
    ),
    (
        "crates/trading/src/strategy/evaluator.rs",
        0x78dd71e827b39a05,
        82936,
        2234,
    ),
    (
        "crates/trading/src/strategy/hot_reload.rs",
        0x5de2a85fe5a3ddca,
        36909,
        1081,
    ),
    (
        "crates/trading/src/strategy/mod.rs",
        0x6280e89d9fbbe221,
        609,
        20,
    ),
    (
        "crates/trading/src/strategy/tests.rs",
        0xa0a6ac25421d9e90,
        16137,
        520,
    ),
    (
        "crates/trading/src/strategy/types.rs",
        0x355d2198678f1676,
        24398,
        786,
    ),
];

/// FNV-1a 64-bit. Deterministic + stable across Rust versions.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR = .../crates/storage  →  parent().parent() = repo root.
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root is two levels above crates/storage")
        .to_path_buf()
}

fn read_rel(rel: &str) -> Vec<u8> {
    let path = repo_root().join(rel);
    fs::read(&path).unwrap_or_else(|err| panic!("§28 guard: cannot read frozen file {rel}: {err}"))
}

/// Recursively collects every `.rs` file under `dir` as a `/`-separated path
/// relative to `root`. Fails closed (panics) on any I/O error so an unreadable
/// subdirectory inside the §28 frozen area can never silently pass as empty.
fn collect_rs_recursive(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
    let entries = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("§28 guard: cannot read frozen dir {}: {err}", dir.display()));
    for entry in entries {
        let entry = entry.unwrap_or_else(|err| {
            panic!(
                "§28 guard: cannot read entry in frozen dir {}: {err}",
                dir.display()
            )
        });
        let path = entry.path();
        if path.is_dir() {
            collect_rs_recursive(root, &path, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
        {
            let rel = path
                .strip_prefix(root)
                .expect("collected path is under root")
                .to_str()
                .expect("file path is valid UTF-8")
                .replace('\\', "/");
            out.insert(rel);
        }
    }
}

/// Every `.rs` file currently on disk under the frozen dirs (repo-relative),
/// walking subdirectories recursively so nested modules cannot bypass §28.
fn frozen_files_on_disk() -> BTreeSet<String> {
    let root = repo_root();
    let mut out = BTreeSet::new();
    for dir in FROZEN_DIRS {
        collect_rs_recursive(&root, &root.join(dir), &mut out);
    }
    out
}

const LIFT_HINT: &str = "\n\n§28 OPERATOR BOUNDARY VIOLATED — `crates/trading/src/indicator/` and \
`crates/trading/src/strategy/` are FROZEN by operator lock 2026-05-27 \
(\"don't even touch indicators and strategies area\").\n\
If the operator has NOT lifted §28: revert your change to the frozen area.\n\
If the operator HAS lifted §28 (dated quote): (1) update §28 in \
.claude/rules/project/daily-universe-scope-expansion-2026-05-27.md, then \
(2) re-bless with `BLESS_BOUNDARY=1 cargo test -p tickvault-storage \
--test operator_boundary_indicator_strategy_guard -- --nocapture`.";

/// §28-named test: the `IndicatorEngine::states` field (and the whole engine.rs)
/// is unchanged since 2026-05-27.
#[test]
fn test_indicator_engine_states_field_unchanged_since_2026_05_27() {
    let bytes = read_rel(ENGINE_REL);
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains(ENGINE_STATES_FIELD),
        "§28 guard: `engine.rs` no longer contains the exact `{ENGINE_STATES_FIELD}` \
         field — the indicator engine's state layout changed.{LIFT_HINT}"
    );

    let (_, want_fnv, want_len, _) = BOUNDARY_FILES
        .iter()
        .find(|(p, ..)| *p == ENGINE_REL)
        .expect("engine.rs is pinned in BOUNDARY_FILES");
    assert_eq!(
        bytes.len(),
        *want_len,
        "§28 guard: engine.rs byte length changed.{LIFT_HINT}"
    );
    assert_eq!(
        fnv1a64(&bytes),
        *want_fnv,
        "§28 guard: engine.rs content hash changed.{LIFT_HINT}"
    );
}

/// Prints the current manifest for re-blessing. Does NOT enforce anything.
///
/// SPLIT OUT of the enforcing test 2026-08-11. This body used to live at the
/// top of `test_indicator_strategy_boundary_files_unchanged` behind
/// `if std::env::var("BLESS_BOUNDARY").is_ok() { … return; }` — an environment
/// variable that made the ENFORCING test return before a single assertion ran.
/// Bite-proven during the guard-vacuity audit: `BLESS_BOUNDARY=1 cargo test`
/// reported 3 passed while checking nothing.
///
/// That is a skip path on the operator's §28 frozen-area lock — the one guard
/// standing over `types.rs`, `obi.rs` and `evaluator.rs`, which no other test
/// covers (`engine.rs` alone has an independent pin). A lock with an
/// environment-variable bypass is a lock with a key taped to the door, and it
/// would report green in exactly the run where someone had set the variable to
/// get past it.
///
/// `#[ignore]` rather than an env var, deliberately: an ignored test cannot be
/// activated by ambient environment, only by typing
/// `cargo test -p tickvault-storage --test operator_boundary_indicator_strategy_guard
/// -- --ignored bless`, and it now runs ALONGSIDE the enforcing test rather
/// than instead of it.
#[test]
#[ignore = "re-bless helper: prints the manifest, enforces nothing"]
fn bless_indicator_strategy_boundary_manifest() {
    assert!(
        !FROZEN_DIRS.is_empty(),
        "FROZEN_DIRS must cover at least one frozen directory"
    );
    eprintln!("// re-blessed manifest — paste over BOUNDARY_FILES:");
    for dir in FROZEN_DIRS {
        for rel in frozen_files_on_disk().iter().filter(|r| r.starts_with(dir)) {
            let bytes = read_rel(rel);
            let lines = bytes.iter().filter(|&&b| b == b'\n').count();
            eprintln!(
                "    (\"{rel}\", 0x{:016x}, {}, {}),",
                fnv1a64(&bytes),
                bytes.len(),
                lines
            );
        }
    }
}

/// The enforcing test has NO skip path — see
/// [`bless_indicator_strategy_boundary_manifest`] for why that sentence is
/// load-bearing.
#[test]
fn test_indicator_strategy_boundary_files_unchanged() {
    assert!(
        BOUNDARY_FILES.len() >= 4,
        "§28 guard has gone vacuous: the manifest holds {} entries. It must pin every \
         frozen file, and an empty or near-empty manifest passes while enforcing nothing.",
        BOUNDARY_FILES.len()
    );

    for (rel, want_fnv, want_len, want_lines) in BOUNDARY_FILES {
        let bytes = read_rel(rel);
        let got_lines = bytes.iter().filter(|&&b| b == b'\n').count();
        assert_eq!(
            bytes.len(),
            *want_len,
            "§28 guard: {rel} byte length changed ({} → {}).{LIFT_HINT}",
            want_len,
            bytes.len()
        );
        assert_eq!(
            got_lines, *want_lines,
            "§28 guard: {rel} line count changed ({want_lines} → {got_lines}).{LIFT_HINT}"
        );
        assert_eq!(
            fnv1a64(&bytes),
            *want_fnv,
            "§28 guard: {rel} content hash changed.{LIFT_HINT}"
        );
    }
}

/// The manifest neither misses a file that exists on disk (a NEW file added to
/// the frozen area) nor references a file that was deleted.
#[test]
fn test_boundary_manifest_covers_every_src_file() {
    let on_disk = frozen_files_on_disk();
    let pinned: BTreeSet<String> = BOUNDARY_FILES.iter().map(|(p, ..)| p.to_string()).collect();

    let added: Vec<&String> = on_disk.difference(&pinned).collect();
    let removed: Vec<&String> = pinned.difference(&on_disk).collect();

    assert!(
        added.is_empty(),
        "§28 guard: NEW file(s) appeared in the frozen area but are not pinned: {added:?}.{LIFT_HINT}"
    );
    assert!(
        removed.is_empty(),
        "§28 guard: pinned file(s) no longer exist on disk (deleted from frozen area): {removed:?}.{LIFT_HINT}"
    );
}

#[test]
fn test_collect_rs_recursive_detects_nested_subdirs_and_hashes_content() {
    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "tv-s28-recursive-guard-{}-{nonce}",
        std::process::id()
    ));
    let _guard = TempDir(root.clone());

    let top = root.join("indicator/mod.rs");
    let nested = root.join("indicator/sub/bypass.rs");
    let deep = root.join("indicator/sub/deep/sneaky.rs");
    let non_rs = root.join("indicator/sub/notes.txt");
    fs::create_dir_all(deep.parent().expect("deep parent")).expect("create nested dirs");
    fs::write(&top, b"pub mod sub;\n").expect("write top");
    fs::write(&nested, b"pub fn bypass() -> u64 { 1 }\n").expect("write nested");
    fs::write(&deep, b"pub fn sneaky() -> u64 { 2 }\n").expect("write deep");
    fs::write(&non_rs, b"not rust\n").expect("write non-rs");

    let mut found = BTreeSet::new();
    collect_rs_recursive(&root, &root.join("indicator"), &mut found);

    let expected: BTreeSet<String> = [
        "indicator/mod.rs".to_string(),
        "indicator/sub/bypass.rs".to_string(),
        "indicator/sub/deep/sneaky.rs".to_string(),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        found, expected,
        "recursive walk must discover nested and deeply nested .rs files while skipping non-.rs"
    );

    // A shallow manifest pinning only the top-level file must flag both nested files as added.
    let flat_pinned: BTreeSet<String> = ["indicator/mod.rs".to_string()].into_iter().collect();
    let added: Vec<&String> = found.difference(&flat_pinned).collect();
    assert_eq!(
        added.len(),
        2,
        "nested files must register as unpinned additions against a flat manifest"
    );

    // Content hashing of a nested file must detect any mutation.
    let before = fnv1a64(&fs::read(&nested).expect("read nested before"));
    fs::write(&nested, b"pub fn bypass() -> u64 { 3 }\n").expect("mutate nested");
    let after = fnv1a64(&fs::read(&nested).expect("read nested after"));
    assert_ne!(
        before, after,
        "FNV-1a hash must change when a nested frozen file is edited"
    );
}
