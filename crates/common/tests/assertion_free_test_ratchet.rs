//! Shrink-only ratchet on tests that CANNOT FAIL.
//!
//! ADDED 2026-09-05.
//!
//! # What this catches
//!
//! A `#[test]` whose body contains no assertion of any kind proves exactly one
//! thing: the code under it did not panic. That is sometimes the real property
//! — and where it is, the test's NAME says so (`*_no_panic`,
//! `*_degrades_without_panic`, `*_never_panics`), which is how this ratchet
//! tells the two apart.
//!
//! Where the name promises a check the body never performs, the test is worse
//! than absent: it occupies the slot where a real check would go, and it
//! reports green while doing so. Measured examples found the day this landed
//! and fixed in the same PR:
//!
//! * five CORS tests that ended `let _cors = build_cors_layer(&origins);` —
//!   `CorsLayer` exposes no getter, so they could observe nothing at all, on a
//!   port that is publicly funnelled;
//! * four tests named `..._rejects_zero/negative/nan/infinity` in
//!   `mutation_killer.rs` — the file whose entire purpose is killing mutants —
//!   that pushed a bad mark price and ended in a COMMENT where the assertion
//!   belonged. Deleting the guard they exist to protect left **all four
//!   passing**.
//!
//! # Why a budget rather than fixing all of them
//!
//! There were 152 suspect cases workspace-wide when this landed. Fixing each
//! needs a judgement about what the test MEANT to assert, and a 152-file PR
//! would get one reviewer's attention divided 152 ways. The budget stops the
//! number growing while the backlog is worked down, and it can only shrink —
//! the `assert_eq!` below is exact, so leaving it above the truth fails just
//! as loudly as exceeding it.
//!
//! # Honest limits, stated so nobody mistakes this for more than it is
//!
//! 1. It counts SYNTAX, not meaning. A test with `assert!(true)` passes here.
//! 2. Body extraction is indentation-based, which is safe only because
//!    `cargo fmt --check` gates every PR. It cannot see tests emitted by a
//!    `macro_rules!`.
//! 3. `.unwrap()` and `.expect()` COUNT as assertions — they fail the test on
//!    `Err`/`None`, which is a real check even if a blunt one.
//! 4. An assertion can be SYNTACTICALLY present and SEMANTICALLY vacuous, and
//!    this scanner cannot tell. Found by bite-proof on 2026-09-05:
//!    `assert!(snapshot.vwap.is_finite())` on an `IndicatorSnapshot` can NEVER
//!    fail, because `IndicatorSnapshot::sanitize_nan_inf` clamps every
//!    non-finite field to `0.0` before the caller sees it. Two tests were
//!    written that way, counted as asserting, and passed with the guard they
//!    existed to protect deleted. The rule that follows: on any value that
//!    passes through a sanitizer, assert the VALUE (`> 0.0`, `== 104.0`), not
//!    its finiteness — `0.0` is what a sanitized NaN looks like, so zero is
//!    the failure signal.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use tickvault_common::source_scan::strip_rust_comments_and_strings;

/// How many assertion-free tests outside the §28 frozen boundary whose name
/// does NOT advertise "did not panic" may still exist.
///
/// MEASURED 2026-09-05 by this scanner on the tree it shipped with. It moves
/// DOWN as the backlog is worked and never up: raising it is how a ratchet
/// stops ratcheting. If a legitimate new test genuinely proves only absence of
/// a panic, NAME it so (`..._no_panic`, `..._never_panics`,
/// `..._degrades_without_panic`) and this scanner will not count it — which is
/// the point: the name is what tells the next reader what was proven.
///
/// 183 → 180 on 2026-09-05: four `test_disabled_service_*` tests in
/// `notification/service.rs` now assert that a disabled notifier COUNTS every
/// alert it drops. The budget moved by THREE, not four, and the reason is
/// worth knowing before the next drop: one of them was named
/// `..._notify_does_not_panic`, so `NO_PANIC_NAME_MARKERS` had already exempted
/// it from the count. Converting a name-exempt test improves the test and
/// moves this number not at all — so measure, never subtract.
///
/// 180 -> 165 on 2026-09-05: the whole `crates/app/src/infra.rs` cluster.
/// Four were DELETED as genuinely vacuous -- one whose body was 100% comments
/// and called nothing, one that asserted `cfg!(target_os)` (i.e. tested rustc,
/// not us), an exact duplicate of its neighbour, and a "test" whose entire body
/// was a fn-pointer coercion kept only to silence dead_code (now an
/// `#[allow(dead_code)]`, which is the honest way to say that). Ten were RENAMED:
/// they DO exercise the function, so the code path is real and the coverage is
/// unchanged -- only the name was over-promising. One gained a REAL assertion.
///
/// The renames are the interesting half. `..._returns_bool` cannot fail: the
/// signature already guarantees it. `..._with_reachable_mock` was worse than
/// vacuous -- its own comment said it used a port that is NOT reachable, so the
/// name contradicted the body. A name is the only thing most readers check.
///
/// 165 -> 164 on 2026-09-08: measured by CI on the depth-20 ranking PR, not
/// derived — the change touched tests in `volume_leaderboard`, `hard_stop_guard`
/// and the pool supervisor and one fewer assertion-free test remained. Lowered
/// in the same change, as this ratchet's own failure message demands.
/// 164 -> 160 on 2026-09-16: measured, not derived. The operator's
/// sockets-only directive deleted the per-minute market-data REST legs and
/// the 15:41 accuracy check, and eleven of their wiring guards went with
/// them; four of those carried an assertion-free test. Nothing was rewritten
/// to reach this number — the budget follows the corpus down, as this
/// ratchet's own failure message demands.
/// 160 -> 159 on 2026-09-27: measured by CI on the PR31a keyed-latch PR,
/// which gave an existing candle-writer flush test real assertions.
/// 159 -> 154 on 2026-10-02: measured on the zero-loss fixes PR, which
/// deleted the per-minute depth steering report and its tests, and the
/// per-request quote client and its tests. Nothing was rewritten to reach it.
/// 154 -> 152 on 2026-10-09: measured on the stress-audit workflow fixes.
/// `github_workflow_guard.rs` r4 and r5 checked their action pins through a
/// helper the classifier does not read as an assertion; they now call
/// `assert_pinned_to_sha_with_tag`, so both left the count.
/// 152 -> 148 on 2026-10-26: measured on the PR J/K assurance-audit fixes
/// branch (already 148 on its base before J/K landed, found by the K4
/// session). Nothing was rewritten to reach it.
/// 148 -> 146 on 2026-10-28: owner Quote 44 deleted the daily
/// `instrument_lifecycle` writer, and two assertion-free tests of it (the
/// `ensure_*` / `append_*` reachability probes) went with it. Nothing was
/// rewritten to reach it.
/// 146 -> 145 on 2026-10-30: the order-path work gave `oms::engine`'s
/// `test_order_latency_metric` a real check (the fixed placement buckets
/// publish every recorded sample), so it left the count.
/// 143 -> 106 on 2026-12-15 (Wave-30): measured after strengthening 37
/// assertion-free tests across common, core, api, trading, storage, and app
/// with genuine behavioral assertions.
/// 106 -> 3 on 2026-12-16 (Wave-31): measured after strengthening every
/// touchable assertion-free test workspace-wide (and masking string literals in
/// `strip_rust_comments_and_strings`). The 3 remaining tests live inside the
/// frozen §28 `crates/trading/src/{indicator,strategy}/` directory.
/// 3 -> 0 (outside §28) on 2026-12-20 (Wave-33): widened attribute detection to
/// all parameterized/multiline `#[tokio::test(...)]` tests (~410 async tests
/// previously unseen), pinned ONLY the 3 §28-frozen items explicitly by
/// `(path, fn_name)` below, and ratcheted the outside-§28 budget strictly to 0.
const ASSERTION_FREE_BUDGET: usize = 0;

/// Exact pin of the 3 legacy assertion-free tests inside the §28 frozen
/// `crates/trading/src/{indicator,strategy}/` directories.
///
/// Keyed by `(repo-relative path, fn name)` so no outside-§28 test can borrow a
/// slot, and lifting §28 to strengthen any of these forces its entry to be
/// removed in the same PR (shrink-only).
const SECTION_28_FROZEN_ASSERTION_FREE_TESTS: &[(&str, &str)] = &[
    (
        "crates/trading/src/indicator/types.rs",
        "test_sanitize_nan_inf_smoke_pin",
    ),
    (
        "crates/trading/src/strategy/evaluator.rs",
        "test_reset_state_out_of_bounds_noop",
    ),
    (
        "crates/trading/src/strategy/hot_reload.rs",
        "handle_file_change_dropped_receiver_with_subscriber",
    ),
];

fn is_section_28_frozen_path(rel: &str) -> bool {
    rel.starts_with("crates/trading/src/indicator/")
        || rel.starts_with("crates/trading/src/strategy/")
}

/// Substrings whose presence means the body asserts something.
const ASSERTION_MARKERS: [&str; 12] = [
    "assert!",
    "assert_eq!",
    "assert_ne!",
    "assert_matches!",
    "debug_assert",
    ".unwrap()",
    ".expect(",
    "panic!",
    "unreachable!",
    "todo!",
    "unimplemented!",
    "assert_",
];

/// A test whose NAME says its property is "it did not panic" is legitimately
/// assertion-free and is not counted.
const NO_PANIC_NAME_MARKERS: [&str; 8] = [
    "no_panic",
    "not_panic",
    "never_panic",
    "doesnt_panic",
    "does_not_panic",
    "without_panic",
    "panic_safety",
    "_is_noop",
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root resolvable")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// True when a trimmed, comment/string-stripped line opens a `#[test]` or
/// `#[tokio::test]` / `#[tokio::test(...)]` attribute (including whitespace-
/// padded and multiline parameterized forms).
fn is_test_attribute_start(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    compact == "#[test]" || compact == "#[tokio::test]" || compact.starts_with("#[tokio::test(")
}

/// Returns `(test_name, is_assertion_free)` for every `#[test]` /
/// `#[tokio::test]` / `#[tokio::test(...)]` in `src`. Strips comments and
/// string/char literals internally so code-shaped fixtures or column-0 `}`
/// lines inside raw / multiline string literals can never truncate a test body
/// or manufacture phantom offenders.
pub(crate) fn classify_tests(src: &str) -> Vec<(String, bool)> {
    let stripped = strip_rust_comments_and_strings(src);
    let lines: Vec<&str> = stripped.lines().collect();
    let mut out = Vec::new();

    for (i, line) in lines.iter().enumerate() {
        let t = line.trim();
        if !is_test_attribute_start(t) {
            continue;
        }
        // Walk forward past any remaining lines of this attribute (multiline
        // `#[tokio::test(...)]`) and any following attributes to the `fn` line.
        let mut attr_depth: i32 = t.matches('[').count() as i32 - t.matches(']').count() as i32;
        let mut j = i + 1;
        let mut fn_line = None;
        // A `#[should_panic]` sits BETWEEN `#[test]` and `fn`, so it never
        // reaches the body string. It is a real assertion — the strongest one
        // in the file when it carries `expected = ".."` — and a scanner that
        // counted such a test as assertion-free would open with a false
        // positive, which is how a guard gets allowlisted instead of obeyed.
        let mut should_panic = false;
        while j < lines.len() && j <= i + 20 {
            let ft = lines[j].trim();
            if attr_depth > 0 {
                attr_depth += ft.matches('[').count() as i32 - ft.matches(']').count() as i32;
                j += 1;
                continue;
            }
            if ft.starts_with("fn ") || ft.starts_with("async fn ") {
                fn_line = Some(j);
                break;
            }
            if ft.starts_with('#') {
                if ft.contains("should_panic") {
                    should_panic = true;
                }
                attr_depth = ft.matches('[').count() as i32 - ft.matches(']').count() as i32;
            } else if !ft.is_empty() {
                break;
            }
            j += 1;
        }
        let Some(start) = fn_line else { continue };

        let raw = lines[start];
        let indent = raw.len() - raw.trim_start().len();
        let after_fn = raw
            .trim_start()
            .trim_start_matches("async ")
            .trim_start_matches("fn ");
        let name: String = after_fn
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            continue;
        }

        // Body runs to the first line that is exactly `<indent>}`.
        let closer = format!("{}}}", " ".repeat(indent));
        let mut body = String::new();
        let mut k = start + 1;
        let mut terminated = false;
        while k < lines.len() {
            if lines[k] == closer {
                terminated = true;
                break;
            }
            body.push_str(lines[k]);
            body.push('\n');
            k += 1;
        }
        if !terminated {
            // Unterminated means the extraction is unreliable for this one;
            // treat it as asserting rather than manufacture a finding.
            continue;
        }

        let asserts = should_panic
            || ASSERTION_MARKERS.iter().any(|m| body.contains(m))
            || body.contains("?;");
        out.push((name, !asserts));
    }
    out
}

fn name_advertises_no_panic(name: &str) -> bool {
    NO_PANIC_NAME_MARKERS.iter().any(|m| name.contains(m))
}

#[test]
fn assertion_free_tests_may_only_shrink() {
    for &(rel, name) in SECTION_28_FROZEN_ASSERTION_FREE_TESTS {
        assert!(
            is_section_28_frozen_path(rel),
            "SECTION_28_FROZEN_ASSERTION_FREE_TESTS may only pin tests inside \
             the §28 frozen indicator/strategy dirs; `{rel}::{name}` is outside §28"
        );
    }

    let root = repo_root();
    let crates_dir = root.join("crates");
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&crates_dir)
        .unwrap_or_else(|e| panic!("cannot read {crates_dir:?}: {e}"))
        .flatten()
    {
        let p = entry.path();
        for sub in ["src", "tests"] {
            let d = p.join(sub);
            if d.is_dir() {
                dirs.push(d);
            }
        }
    }
    assert!(
        dirs.len() >= 8,
        "discovery found only {} crate source/test dir(s) — the scan would \
         enforce almost nothing",
        dirs.len()
    );

    let mut files = Vec::new();
    for d in &dirs {
        rust_files(d, &mut files);
    }
    assert!(
        files.len() > 200,
        "scanned only {} .rs file(s) — the walk collapsed. This assert exists \
         because sibling guards in this repo have twice passed while reading \
         almost nothing.",
        files.len()
    );

    let mut total_tests = 0usize;
    let mut offenders: Vec<String> = Vec::new();
    let mut seen_frozen: BTreeSet<(String, String)> = BTreeSet::new();
    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let body =
            std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {path:?}: {e}"));
        for (name, assertion_free) in classify_tests(&body) {
            total_tests += 1;
            if assertion_free && !name_advertises_no_panic(&name) {
                if SECTION_28_FROZEN_ASSERTION_FREE_TESTS.contains(&(rel.as_str(), name.as_str())) {
                    seen_frozen.insert((rel.clone(), name));
                } else {
                    offenders.push(format!("  {rel}::{name}"));
                }
            }
        }
    }

    assert!(
        total_tests > 2000,
        "found only {total_tests} tests — the classifier stopped matching"
    );

    let stale_frozen: Vec<String> = SECTION_28_FROZEN_ASSERTION_FREE_TESTS
        .iter()
        .filter(|&&(rel, name)| !seen_frozen.contains(&(rel.to_string(), name.to_string())))
        .map(|&(rel, name)| format!("  {rel}::{name}"))
        .collect();
    assert!(
        stale_frozen.is_empty(),
        "stale §28 frozen assertion-free pin(s) no longer match — remove them from \
         SECTION_28_FROZEN_ASSERTION_FREE_TESTS in this same change:\n{}",
        stale_frozen.join("\n")
    );

    let count = offenders.len();
    offenders.sort();

    match count.cmp(&ASSERTION_FREE_BUDGET) {
        std::cmp::Ordering::Greater => panic!(
            "{count} outside-§28 test(s) assert NOTHING and their names do not say so, \
             over the budget of {ASSERTION_FREE_BUDGET}.\n\n\
             A test with no assertion proves only that the code did not panic. \
             Where that IS the property, say so in the name (`..._no_panic`, \
             `..._never_panics`, `..._degrades_without_panic`) and this ratchet \
             will not count it. Where it is not, the test occupies the slot a real \
             check would fill while reporting green — four tests named \
             `..._rejects_zero/negative/nan/infinity` passed with the guard they \
             protect DELETED.\n\n\
             Do NOT raise the budget.\n\nTests:\n{}",
            offenders.join("\n")
        ),
        std::cmp::Ordering::Less => panic!(
            "the outside-§28 budget is {ASSERTION_FREE_BUDGET} but only {count} \
             assertion-free test(s) remain. Lower it to {count} in this same change — \
             a ratchet allowed to sit above the truth is a ceiling somebody padded \
             once, and it stops ratcheting the moment it does."
        ),
        std::cmp::Ordering::Equal => {}
    }
}

/// Scanner self-test: the classifier must call an asserting test asserting and
/// an empty one assertion-free, cover parameterized and multiline
/// `#[tokio::test(...)]` attributes, must not be fooled by a `#[test]` inside a
/// comment or string literal, and must not truncate a test body on a column-0
/// `}` inside a raw string literal before a real `assert!`.
#[test]
fn classifier_self_test() {
    let src = "\
mod t {
    #[test]
    fn asserts_something() {
        assert_eq!(1, 1);
    }

    #[test]
    fn asserts_nothing() {
        let _x = f();
    }

    #[tokio::test]
    async fn unwrap_counts_as_an_assertion() {
        f().await.unwrap();
    }

    #[tokio::test(flavor = \"multi_thread\", worker_threads = 2)]
    async fn parameterized_tokio_asserts_nothing() {
        let _x = f().await;
    }

    #[tokio::test(start_paused = true)]
    async fn paused_tokio_asserts_something() {
        assert_eq!(f().await, 1);
    }

    #[tokio::test(
        flavor = \"multi_thread\",
        worker_threads = 2
    )]
    async fn multiline_tokio_asserts_nothing() {
        let _x = f().await;
    }

    #[ test ]
    fn spaced_test_asserts_nothing() {
        let _x = f();
    }

    #[test]
    #[should_panic(expected = \"must be > 0\")]
    fn should_panic_is_an_assertion() {
        let _ = f(0);
    }
}

#[test]
fn raw_string_with_col0_brace_does_not_truncate() {
    let _fixture = r#\"
fn inner() {
    #[test]
    fn phantom_inside_string() {
        let _x = 1;
    }
}
\"#;
    assert!(true);
}
";
    let got = classify_tests(src);
    assert_eq!(
        got,
        vec![
            ("asserts_something".to_string(), false),
            ("asserts_nothing".to_string(), true),
            ("unwrap_counts_as_an_assertion".to_string(), false),
            ("parameterized_tokio_asserts_nothing".to_string(), true),
            ("paused_tokio_asserts_something".to_string(), false),
            ("multiline_tokio_asserts_nothing".to_string(), true),
            ("spaced_test_asserts_nothing".to_string(), true),
            ("should_panic_is_an_assertion".to_string(), false),
            (
                "raw_string_with_col0_brace_does_not_truncate".to_string(),
                false
            ),
        ],
        "classifier must distinguish asserting from assertion-free across #[test], \
         #[tokio::test], parameterized/multiline #[tokio::test(...)], and spaced \
         attributes, treat .unwrap() and #[should_panic] as assertions, ignore \
         #[test] inside string literals, and not truncate on a column-0 `}}` \
         inside r#\"...\"#"
    );

    assert!(
        name_advertises_no_panic("open_all_dashboards_no_panic"),
        "a name that advertises the no-panic property must be exempt"
    );
    assert!(
        !name_advertises_no_panic("test_build_router_with_custom_origins"),
        "a name that promises a behaviour must NOT be exempt"
    );
}
