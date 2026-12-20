//! RUST-ONLY FOREVER-GUARD — Phase 3 tracked-the banned interpreter allowlist ratchet.
//!
//! Operator directive (2026-07-18, relayed via the coordinator session):
//! the tickvault runtime is RUST-ONLY FOREVER. This guard lands EARLY —
//! ahead of the final zero-the banned interpreter PR — with a SHRINKING allowlist of the
//! the banned interpreter that exists on `main` TODAY, so that:
//!
//! 1. NO NEW tracked `.py` file can ever land (`no_banned_files_outside_allowlist`).
//! 2. Every the banned interpreter DELETION forces the allowlist to shrink in the SAME PR
//!    (`allowlist_shrinks_monotonically` fails on ghost entries) — the
//!    designed friction that ratchets the tree toward zero the banned interpreter.
//! 3. NO NEW the banned interpreter-invocation SITE can appear in shell scripts, workflow
//!    yml/yaml, Makefiles, `.mcp.json`, or terraform templates
//!    (`no_new_banned_invocations`, file-level allowlist, same shrink rule).
//!
//! Design: house pure-core + thin-shell pattern. All classification logic is
//! pure functions over `Vec<String>` / `&str` inputs (self-tested with
//! synthetic fixtures in `guard_self_test`); the real tests feed them actual
//! `git ls-files` output + on-disk file contents from THIS checkout, so the
//! guard is green on its own merge base by construction.
//!
//! HONEST LIMITATIONS (house source-scan conventions — stated, not hidden):
//! - Comment awareness is LINE-level only: a line whose first non-whitespace
//!   char is `#` is skipped — EXCEPT a shebang (`#!...`), which is executable
//!   interpreter selection, not a comment, and is scanned like any code line
//!   (hostile review round 2: a pure-the banned interpreter file whose only the banned interpreter token was
//!   `#!/usr/bin/env the banned interpreter` previously passed GREEN). A trailing same-line
//!   comment (`cmd  # the banned interpreter`) on a code line COUNTS as a hit; heredoc bodies
//!   and yml block scalars are scanned as ordinary lines. Prose mentions of
//!   "the banned interpreter" inside string literals of scanned file types therefore count —
//!   deliberate fail-loud direction (a false positive is a visible allowlist
//!   edit, never a silent miss).
//! - The invocation allowlist is FILE-level: an already-allowlisted file can
//!   gain an additional the banned interpreter invocation undetected until the file goes
//!   fully clean (at which point the shrink rule forces its removal). Net
//!   direction is still monotonic toward zero sites.
//! - Scope excludes `.py` files themselves (covered by the tracked-file
//!   allowlist) and `docs/**/*.md` prose (docs are not runtime surfaces).
//! - `*.rs`/`*.toml` are not scanned here — a Rust-side the banned interpreter spawn would be
//!   a reviewed code change; extending the scan is the final zero-the banned interpreter
//!   PR's business.
//! - Hardened 2026-07-18 (hostile review round 1): the invocation token
//!   matches `the banned interpreter` with ANY single optional ASCII digit suffix
//!   (`the banned interpreter`, `the banned interpreter`, `the banned interpreter`, ... — not just `3`); the tracked,
//!   extension-less `scripts/git-hooks/*` bash scripts are IN the scan
//!   scope; and path enumeration is NUL-delimited (`git ls-files -z`), so
//!   non-ASCII paths can never be silently mangled by git's `"..."` quoting.
//!
//! Cross-PR note: sibling deletion PRs (#1637 dead-the banned interpreter, #1645 aws-lambdas)
//! will make `allowlist_shrinks_monotonically` FAIL on their restack until
//! they shrink these allowlists — BY DESIGN. The fix is always mechanical:
//! delete the corresponding entries below in the same PR as the deletion.

#[path = "../src/source_header.rs"]
mod source_header;
use source_header::rust_inner_attribute_follows;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Every tracked `.py` file on `main` as of 2026-07-18 (`git ls-files '*.py' | sort`).
/// ADDITIONS ARE FORBIDDEN FOREVER (rust-only operator directive 2026-07-18).
/// Deletions MUST remove the entry in the same PR (shrinking ratchet).
const TRACKED_BANNED_ALLOWLIST: &[&str] = &[];

/// Files (non-`.py`, non-docs) that carry a the banned interpreter invocation on a
/// NON-COMMENT line as of 2026-07-18. File-level allowlist. Same ratchet:
/// no additions ever; a file that goes the banned interpreter-clean (or is deleted) MUST
/// have its entry removed in the same PR.
const INVOCATION_SITE_ALLOWLIST: &[&str] = &[];

/// Every tracked-file extension this guard refuses, as `git ls-files` pathspecs.
///
/// SCOPE FIX (2026-08-10): this guard previously scanned `*.py` and NOTHING
/// ELSE, so a tracked `.js` / `.ts` / `.rb` / `.pl` / `.lua` file passed GREEN —
/// and because `banned_tokens()` deliberately excludes `node`/`npx`, a committed
/// `.js` invoked via `npx` cleared BOTH real-tree tests. That is exactly the
/// failure shape this file's own header warns about ("a guard is only as good as
/// its SCOPE, and scope errors are invisible by construction: they produce
/// green, not red") — the 2026-08-01 `pip`-verb correction was the same class.
///
/// Verified at fix time: `git ls-files` returns ZERO matches for every pathspec
/// below, so widening the scope keeps both allowlists at their hard-zero floor
/// and the ratchet can never be re-grown.
/// SCOPE FIX #2 (2026-08-11): `*.py` was banned but `*.pyw` / `*.pyi` / `*.pyx`
/// were not — a ONE-CHARACTER rename evaded the primary ban entirely, and
/// `.pyw` is a directly-executable form on some platforms. The remaining
/// additions close the equivalent one-rename escape for the other interpreted
/// families already listed (`.jsx`/`.tsx`/`.mts`/`.cts` for the JS/TS pair)
/// plus the interpreted runtimes that were simply never enumerated.
///
/// Verified at fix time (`git ls-files -- <pathspec>` for EVERY entry below):
/// ZERO tracked matches, so both allowlists stay at their hard-zero floor and
/// the ratchet cannot be re-grown by this widening.
/// 2026-08-14 SCOPE FIX #6 — the shell-variant row.
///
/// The nine-agent audit bite-tested fourteen evasion vectors and found this one
/// only PARTIALLY caught: a `.bash` / `.zsh` / `.ksh` / `.ps1` / `.bat` file was
/// caught only if it happened to carry BOTH a shebang and a banned token. A
/// PowerShell or batch script carries no shebang at all, so it was invisible —
/// the one-rename evasion that the `.pyw`/`.pyi` row already closed for the
/// interpreter's own extensions, still open for every shell variant.
///
/// This repository's shell is bash, universally: all 99 tracked shebangs are
/// `bash` or `sh`, and `.sh` is the only shell extension in use. Banning the
/// variants therefore costs nothing and removes a whole class.
///
/// Verified at fix time (`git ls-files -- <pathspec>` for EVERY entry below):
/// ZERO tracked matches for all seven, so both allowlists stay at their
/// hard-zero floor and the ratchet cannot be re-grown by this widening.
const BANNED_FILE_EXTENSIONS: &[&str] = &[
    "py",
    "pyw",
    "pyi",
    "pyx",
    "js",
    "jsx",
    "mjs",
    "cjs",
    "es6",
    "coffee",
    "ts",
    "tsx",
    "mts",
    "cts",
    "rb",
    "pl",
    "php",
    "lua",
    "tcl",
    "groovy",
    "jl",
    "ipynb", // SCOPE FIX #6 — shell variants (all zero tracked; `.sh` + bash only)
    "bash",
    "zsh",
    "ksh",
    "ps1",
    "bat",
    "fish",
    "nu",
    // SCOPE FIX #17 (2026-09-02) — COMPILED-or-VM runtimes. The ban listed
    // scripting languages only; a tracked `.java` / `.go` / `.swift` source
    // file is a second toolchain in the product path just as surely, and the
    // lock says "one language" not "no scripting".
    "java",
    "kt",
    "kts",
    "scala",
    "go",
    "cs",
    "swift",
    "r", // was `*.R`/`*.r` — the case dimension is gone, so ONE entry now
    // SCOPE FIX #21 (2026-09-18) — hole 11d, found by the same sweep as 11a.
    // SCOPE FIX #17 enumerated "COMPILED-or-VM runtimes" and stopped at the
    // ones it happened to think of. C, C++, Zig, Nim, Haskell, Elixir,
    // Clojure, Erlang, Dart and OCaml were never listed. That matters MORE
    // here than in most repositories: `cc` and `cmake` are ALREADY in
    // `NATIVE_BUILD_TOOLCHAIN_BUDGET`, so a `build.rs` + `.c` pair compiles
    // with ZERO new dependency signal — the lockfile check cannot see it and
    // the token scan has nothing to match. Verified at fix time: zero tracked
    // matches for all twenty, case-insensitively.
    "c",
    "cc",
    "cpp",
    "cxx",
    "h",
    "hpp",
    "hxx",
    "zig",
    "nim",
    "hs",
    "ex",
    "exs",
    "clj",
    "cljs",
    "erl",
    "dart",
    "ml",
    "mli",
    "f90",
    "pas",
    // SCOPE FIX #23 (2026-10-26, audit plan item J5) — frontend and markup
    // forms the browser-surface guard never sees, because it budgets `.html`
    // and `.rs` page handlers only: single-file components (`.vue`,
    // `.svelte`, `.astro`), the other HTML spellings (`.htm`, `.xhtml`) and
    // compiled WebAssembly (`.wasm`), which a page loads and runs. Banned
    // EVERYWHERE, docs included, which is stricter than the audit asked
    // ("outside docs/"): verified at fix time, `git ls-files` returns zero
    // matches for all six, case-insensitively, so nothing needs a carve-out.
    "vue",
    "svelte",
    "astro",
    "htm",
    "xhtml",
    "wasm",
    // Same change, review round 1: the script files of runtimes banned as
    // commands above (Expect `.exp`, AppleScript `.applescript` / `.scpt`,
    // PowerShell modules `.psm1` / `.psd1`) and WebAssembly text (`.wat`).
    // Zero tracked matches for all six, case-insensitively.
    "exp",
    "applescript",
    "scpt",
    "psm1",
    "psd1",
    "wat",
];

// ============================ PURE CORE ============================

/// Tracked `.py` paths NOT covered by the allowlist (must be empty).
fn py_files_not_in_allowlist(tracked_py: &[String], allowlist: &[&str]) -> Vec<String> {
    let allowed: BTreeSet<&str> = allowlist.iter().copied().collect();
    tracked_py
        .iter()
        .filter(|p| !allowed.contains(p.as_str()))
        .cloned()
        .collect()
}

/// Paths whose extension is in [`BANNED_FILE_EXTENSIONS`], compared
/// CASE-INSENSITIVELY.
///
/// # SCOPE FIX #21 (2026-09-18) — hole 11a, and why this is a Rust filter
/// # rather than one more pathspec
///
/// Until today this scope was expressed as 38 `git ls-files` pathspecs
/// (`*.py`, `*.js`, …). **`core.ignorecase` is UNSET in this repository**, so
/// git pathspecs are CASE-SENSITIVE — verified live at fix time:
///
/// ```text
/// $ touch scripts/tv_verify_case.PY && git ls-files -o -- '*.py'
/// (no match)
/// ```
///
/// A tracked `evil.PY` / `build.JS` / `deploy.GO` therefore cleared the
/// primary file ban entirely, on a case-preserving filesystem, with a
/// ONE-KEYSTROKE rename. The guard's own const already carried the evidence
/// that the case dimension was known — *"`*.R`/`*.r` are both listed because
/// git pathspecs are case-sensitive"* — the lesson was applied to exactly one
/// extension and never generalised.
///
/// The fix is NOT 38 uppercase twins. "Enumerate one more name" is the failure
/// this lock has now recorded eleven times, and a twin list is wrong for
/// `MyScript.Py` anyway. Asking a question about the FILE — *what is its
/// extension, case-folded?* — has a bounded answer; listing the spellings does
/// not.
///
/// ASCII-lowercasing is deliberate and sufficient: every extension in
/// [`BANNED_FILE_EXTENSIONS`] is ASCII, so a Unicode fold would buy nothing
/// and could introduce locale surprises.
fn banned_extension_files(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter(|p| {
            p.rsplit_once('.')
                .map(|(_, ext)| ext.to_ascii_lowercase())
                .is_some_and(|ext| BANNED_FILE_EXTENSIONS.contains(&ext.as_str()))
        })
        .cloned()
        .collect()
}

/// Allowlist entries whose file is no longer tracked (must be empty —
/// the shrinking ratchet: deletions force allowlist shrink).
fn stale_entries(allowlist: &[&str], tracked: &[String]) -> Vec<String> {
    let tracked: BTreeSet<&str> = tracked.iter().map(String::as_str).collect();
    allowlist
        .iter()
        .filter(|e| !tracked.contains(**e))
        .map(|e| (*e).to_string())
        .collect()
}

/// Is this tracked path in scope for the invocation scan?
/// Shell scripts, workflow/config yml+yaml, Makefiles, `.mcp.json`,
/// terraform templates, plus the extension-less tracked bash scripts under
/// `scripts/git-hooks/` (pre-push / pre-commit / commit-msg — hostile
/// review round 1). `.py` and `.md` are excluded by construction.
/// Files DELIBERATELY excluded from the invocation scan.
///
/// # Why this list is an exclusion list and not an inclusion list
///
/// This guard decided for a year by asking "is this one of the file types we
/// listed?". That question has now been wrong SIX times, always the same way:
/// `.cargo/config.toml` (the linker), `pip` as an installer rather than the
/// interpreter, `GNUmakefile` shadowing `Makefile`, `.args([..])` spawn form,
/// `.config/nextest.toml` (bite-proven), and `.githooks/` (a hooks path
/// `core.hooksPath` makes executable, outside the enumerated
/// `scripts/git-hooks/` prefix).
///
/// Each fix added one more name. Each time, the NEXT unlisted class stayed
/// invisible. Six repetitions of the same failure is not six mistakes — it is
/// one wrong question, asked six times.
///
/// So the question is inverted. The scan now covers EVERY tracked file, and
/// this list is the small, named, justified set that opts out. A new file
/// class arriving in the repo is scanned by default rather than ignored by
/// default, which is the only shape that can be right about files nobody has
/// thought of yet.
///
/// # What is safe to exclude, and why
///
/// * **Prose** (`.md`) — 1,084 files that legitimately DISCUSS banned runtimes:
///   migration provenance, vendor API references, dated audit history. The
///   rust-only lock's own §0 names these as deliberately retained. Scanning
///   them would produce a thousand false positives on day one and the guard
///   would be disabled within a week, which is worse than the gap.
/// * **Rust** (`.rs`) — not unscanned, scanned DIFFERENTLY: the spawn-literal
///   scan covers `Command::new`/`.arg`/`.args`/`run_with_timeout` there, and a
///   plain token scan would fire on this very file, which must name the tokens
///   in order to ban them.
/// * **Lockfiles** (`.lock`) — machine-generated dependency graphs. Package
///   NAMES legitimately contain banned substrings; nothing in them executes.
/// * **This guard's own sources** — they must contain the tokens to ban them.
///
/// Everything else — every extension, every extension-less file, every
/// directory, including ones that do not exist yet — is scanned.
fn is_excluded_from_invocation_scan(path: &str) -> bool {
    // Prose. See the docblock: a thousand legitimate mentions.
    if path.ends_with(".md") {
        return true;
    }
    // Rust is scanned by the spawn-literal pass instead.
    if path.ends_with(".rs") {
        return true;
    }
    // Machine-generated dependency graphs. Excluded from the TOKEN scan
    // because a lockfile is not a script — but see
    // `native_build_toolchain_only_shrinks` below, which scans it for a
    // different and real hazard.
    //
    // CORRECTED 2026-08-20 (SCOPE FIX #8). This exclusion used to say
    // "nothing executes from them", and that was false in exactly the way the
    // 2026-08-01 `pip` miss was false: the lockfile does not execute, but it
    // NAMES crates whose `build.rs` does. `aws-lc-sys` declares `cmake` as a
    // build dependency, so a clean build drives CMake — a separate scripting
    // language — to compile a C library. A comment asserting a hazard cannot
    // exist is how the previous five misses each survived.
    if path.ends_with(".lock") {
        return true;
    }
    // Binary or opaque payloads — a token match would be meaningless.
    for ext in [
        ".png", ".jpg", ".jpeg", ".gif", ".ico", ".pdf", ".woff", ".woff2", ".ttf", ".otf", ".zip",
        ".gz", ".bin", ".wasm",
    ] {
        if path.ends_with(ext) {
            return true;
        }
    }
    false
}

/// LEGACY inclusion predicate, retained ONLY as the positive half of the
/// self-test: every type it ever listed must still be scanned under the
/// inversion above. If a future edit narrows the exclusion list wrongly, the
/// self-test catches it by replaying the historical inclusion set.
fn is_invocation_scan_target(path: &str) -> bool {
    path.ends_with(".sh")
        || path.ends_with(".yml")
        || path.ends_with(".yaml")
        || path.ends_with(".tftpl")
        // 2026-08-07: `.tf` and Dockerfiles ADDED. They were structurally
        // unscanned — only the `.tftpl` TEMPLATE form was covered — so a
        // terraform `local-exec` provisioner shelling into a banned installer,
        // or a `RUN <installer> install ...` line in a Dockerfile, would have
        // passed this guard GREEN. Both file classes had zero tracked matches
        // when the hole was found, so this closes a LATENT blind spot rather
        // than an active violation. That distinction matters: this guard's
        // whole job is to be true for files that do not exist yet.
        //
        // This is the same failure shape as the 2026-08-01 correction recorded
        // in `rust-only-forever-lock-2026-07-19.md` — there the token set
        // covered a runtime's own name but not its package manager; here the
        // file-type set covered a template but not the rendered form. A guard
        // is only as good as its SCOPE, and scope errors are invisible by
        // construction: they produce green, not red.
        || path.ends_with(".tf")
        || path == "Dockerfile"
        || path.ends_with("/Dockerfile")
        || path.rsplit('/').next().is_some_and(|f| f.starts_with("Dockerfile."))
        // 2026-08-11 SCOPE FIX #3 — EXECUTABLE-MANIFEST classes. Only
        // `.mcp.json` was matched, by exact path, so `.claude/settings.json`
        // (which carries the Claude Code HOOK command lines — a real
        // executable surface) was structurally unscanned, as were systemd
        // units (`ExecStart=`), launchd agents (`ProgramArguments`), IDE
        // run-configs (`.run/*.xml`), and the Alloy collector config. Each
        // class can name an interpreter as the program it launches, which is
        // precisely the invocation shape this scan exists to catch.
        //
        // Verified at fix time: all 16 tracked files across these five
        // classes (3 `.service`, 1 `.plist`, 5 `.xml`, 1 `.alloy`, 6 `.json`)
        // are token-clean, so this closes a LATENT blind spot and keeps
        // INVOCATION_SITE_ALLOWLIST empty. Same lesson as the 2026-08-07
        // `.tf`/Dockerfile row and the 2026-08-01 package-manager row: scope
        // errors are invisible by construction — they produce green, not red.
        || path.ends_with(".service")
        || path.ends_with(".plist")
        || path.ends_with(".xml")
        || path.ends_with(".alloy")
        || path.ends_with(".json")
        // 2026-08-19 SCOPE FIX #8 — CONFIG FILES THAT CAN CARRY COMMANDS.
        // `.conf` was structurally invisible: not an extension here, and
        // config files carry no shebang so the first-line fallback misses
        // them too. `deploy/aws/sysctl/99-tickvault-net.conf` is inert today
        // (sysctl key=value only), but plenty of `.conf` formats — systemd
        // units, supervisor, cron.d — take an executable command line, and
        // "it happens to be inert right now" is not a scan boundary.
        //
        // `.service`/`.timer` are enumerated for the same reason: this repo
        // SHIPS `deploy/systemd/tickvault.service`, whose ExecStart is a
        // command line, and it was equally unscanned.
        || path.ends_with(".conf")
        || path.ends_with(".service")
        || path.ends_with(".timer")
        // 2026-08-14 SCOPE FIX #7 — MAKE'S OTHER NAMES. The check was
        // `path == "Makefile" || path.ends_with("/Makefile")`, case-SENSITIVE
        // and single-name. GNU make's search order is `GNUmakefile`,
        // `makefile`, `Makefile` — so a tracked `GNUmakefile` SHADOWS the
        // scanned `Makefile` entirely while being invisible here, and it
        // carries no shebang, so the first-line fallback does not catch it
        // either. `*.mk` includes are the same class. This is precisely the
        // enumerate-one-more-name failure the `has_interpreter_shebang`
        // docblock below says has already been wrong four times; the honest
        // fix for make is to enumerate the names make itself enumerates.
        || matches!(
            path.rsplit('/').next(),
            Some("Makefile" | "makefile" | "GNUmakefile")
        )
        || path.ends_with(".mk")
        // `<name>.Dockerfile` — the `docker build -f prod.Dockerfile`
        // convention, which `Dockerfile.*` does not match. Latent (zero
        // tracked Dockerfiles today), enumerated for the same reason.
        || path.ends_with(".Dockerfile")
        // Copy-into-place settings carriers. `.claude/settings.local.json`
        // itself is gitignored, but its tracked `.example`/`.template` seeds
        // carry hook COMMAND lines and end in neither `.json` nor a shebang.
        || path.ends_with(".json.example")
        || path.ends_with(".json.template")
        || path.starts_with("scripts/git-hooks/")
        // 2026-08-14 SCOPE FIX #4 — CARGO CONFIG. `.cargo/config.toml` can set
        // `[target.*] runner = …` and `linker = …`, which the toolchain
        // EXECUTES on every single build. That is the most privileged
        // invocation surface in the repo and it was structurally unscanned:
        // no `.toml` is a scan target, and `.toml` is not a banned extension
        // either, so an interpreter named as the linker would have passed
        // green while linking every production binary. This is not
        // hypothetical shape — the 2026-08-01 correction records an
        // interpreter package having ACTUALLY BEEN the arm64 linker for every
        // production Rust lambda.
        //
        // Scoped to the cargo manifests specifically rather than all `.toml`,
        // because `config/base.toml` and the rule/quality TOMLs carry English
        // prose where a bare token would false-positive.
        //
        // Verified at fix time: `.cargo/config.toml` carries only
        // `rustflags = ["-C", "target-cpu=neoverse-n1"]` — token-clean, so
        // this closes a LATENT blind spot and the allowlists stay at zero.
        || path == ".cargo/config.toml"
        || path.ends_with("/.cargo/config.toml")
        || path == "Cargo.toml"
        || path.ends_with("/Cargo.toml")
        // 2026-08-19 SCOPE FIX #9 — TOOL CONFIGS UNDER `.config/`, PROVEN
        // EXPLOITABLE, NOT THEORETICAL.
        //
        // The row above scoped to the cargo manifests "specifically rather
        // than all `.toml`". Sound reasoning, incomplete enumeration: it
        // listed the two TOMLs its author knew executed something.
        // `.config/nextest.toml` is a third. nextest supports
        // `[script.setup] command = ["...", "-c", "..."]`, which the test
        // runner EXECUTES on every `cargo nextest` invocation — including in
        // CI, on every PR.
        //
        // This was demonstrated, not reasoned about: adding
        // `[script.setup] command = ["python3", "-c", "print(1)"]` to
        // `.config/nextest.toml` left this guard reporting 12/12 GREEN. An
        // interpreter could have run on every test invocation in the repo
        // whose single loudest rule forbids exactly that.
        //
        // `.config/` is enumerated as a DIRECTORY rather than by filename,
        // because the failure mode being closed is precisely that filenames
        // get enumerated one at a time — `.config/` is where tools put
        // configs, so the next tool that lands there is covered on arrival
        // instead of after the next audit. Prose TOMLs live in `config/` and
        // `quality/`, not `.config/`, so the false-positive concern the row
        // above raises does not apply here.
        || path.starts_with(".config/")
}

/// Does this file's FIRST LINE select an interpreter to execute it?
///
/// 2026-08-14 SCOPE FIX #5 — THE STRUCTURAL ONE. Every scope fix before this
/// (the `.tf`/Dockerfile row, the executable-manifest row, the cargo-config
/// row above) closed a hole by ENUMERATING one more extension. That approach
/// has now been wrong four times, and each time in the same direction: a file
/// class nobody listed was invisible, and invisibility reads as green.
///
/// The enumeration left two escapes open at once. An extension-less tracked
/// executable anywhere outside the single hardcoded `scripts/git-hooks/`
/// prefix — `tools/deploy`, `bin/run` — is neither extension-banned nor
/// invocation-scanned. And a shell script renamed `.bash`, `.zsh`, `.ksh`,
/// `.ps1` or `.bat` escapes the `.sh` check, the same one-rename evasion the
/// `.pyw`/`.pyi` additions closed for the interpreter's own extensions.
///
/// A shebang is not a naming convention — it is the kernel's instruction for
/// which interpreter runs the file. So asking the FILE what executes it,
/// rather than asking its NAME, closes both escapes at once and, more
/// importantly, closes the ones nobody has thought of yet.
///
/// Verified at fix time: all 99 tracked shebangs are `bash`, so this closes
/// LATENT blind spots and both allowlists stay at their hard-zero floor.
fn has_interpreter_shebang(path: &str, content: &str) -> bool {
    interpreter_shebang_line(path, content).is_some()
}

/// The header after `#!`, unless this Rust source starts an inner attribute.
/// Rust permits whitespace and ordinary comments before the opening bracket;
/// doc comments remain tokens. This is lexical disambiguation, not validation
/// of the attribute body. The compiler owns that validation.
///
/// Only `.rs` source gets this distinction. A real interpreter header remains
/// visible even when the script is renamed `.rs`; other filenames receive no
/// attribute exemption. A leading BOM is decoded conservatively for both kinds
/// of header, but leading whitespace before `#!` never becomes a shebang.
fn interpreter_shebang_line<'a>(path: &str, content: &'a str) -> Option<&'a str> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let rest = content.strip_prefix("#!")?;
    if path.ends_with(".rs") && rust_inner_attribute_follows(rest) {
        return None;
    }
    Some(rest.lines().next().unwrap_or_default())
}

/// True iff the basename of `path` ends with `suffix` (ASCII case-insensitive).
fn has_suffix_ci(path: &str, suffix: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.len() >= suffix.len()
        && base.as_bytes()[base.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// True iff `path` is a GitHub workflow or local composite action YAML file
/// under `.github/workflows/**` or `.github/actions/**`.
fn is_ci_yaml_path(path: &str) -> bool {
    (path.starts_with(".github/workflows/") || path.starts_with(".github/actions/"))
        && (has_suffix_ci(path, ".yml") || has_suffix_ci(path, ".yaml"))
}

/// The runtime a shebang line names, if any — `#!/usr/bin/env node` -> `node`,
/// `#!/bin/bash` -> `bash`, `#!/usr/bin/env -S FOO=1 deno run` -> `deno`.
///
/// # Why this exists (SCOPE FIX #15, 2026-09-01)
///
/// [`has_interpreter_shebang`] asks whether a shebang EXISTS, which is the
/// right question for deciding what to scan and the wrong one for deciding
/// what is allowed. The line `#!/usr/bin/env node` on an extension-less
/// tracked file passed every check in this file at once: it carries no banned
/// file extension, no python-family token, and `count_node_invocations`
/// skipped it because `is_command_position` sees a prefix starting with `#`
/// and matches no arm. Being IN the invocation scan even satisfied
/// `every_tracked_executable_is_inside_the_invocation_scan`.
///
/// A shebang is the kernel's instruction for which interpreter runs the file.
/// Reading the name it gives is therefore the most direct possible check, and
/// it needs no enumeration of file names or extensions — the same move §0.3
/// of the lock file made for deciding WHICH files to scan, applied one step
/// further to WHAT they declare.
fn shebang_runtime(path: &str, content: &str) -> Option<String> {
    let rest = interpreter_shebang_line(path, content)?;
    // `env` and its `-S` split-string form introduce the real runtime; a bare
    // path is the runtime itself. Flags and `KEY=VAL` env assignments between
    // them are skipped so `#!/usr/bin/env -S FOO=bar deno run` resolves to `deno`.
    let mut parts = rest.split_whitespace().filter(|p| !p.is_empty());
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

/// The inline program a `bash`/`sh` shebang carries via `-c`, if any.
///
/// # Why this exists (SCOPE FIX #17, 2026-09-02)
///
/// `#!/usr/bin/env -S bash -c "node app.js"` names an ALLOWED runtime, so
/// [`shebang_runtime`] waves it through — and the payload it hands that
/// runtime is invisible to every line scanner: the whole line begins with
/// `#!`, so `is_command_position` matches no arm on the prefix and
/// `count_node_invocations` never counts the `node`. The kernel, however,
/// runs exactly that `node`. A shebang is the one line where "the runtime is
/// bash" and "the program is not" can both be true at once.
///
/// Only a SHORT option cluster containing `c` selects a payload (`-c`, `-ec`,
/// `-ce`). `-euo pipefail` carries no `c`; `--norc` is a long option; a bare
/// `-c` with nothing after it has no payload. All three yield `None`, and the
/// self-test pins them — a guard that started counting `-euo pipefail` would
/// fail on most of this repo's own scripts.
fn shebang_inline_payload(content: &str) -> Option<String> {
    // No Rust-path exemption is needed here: an attribute never names a
    // shell. Share BOM handling so an allowed shell cannot hide its payload.
    let rest = interpreter_shebang_line("", content)?;
    let mut parts = rest.split_whitespace();
    // Resolve the runtime exactly as `shebang_runtime` does, then keep the
    // iterator positioned after it.
    let mut saw_env = false;
    let runtime = loop {
        let current = parts.next()?;
        let base = current.rsplit('/').next().unwrap_or(current);
        if base == "env" {
            saw_env = true;
            continue;
        }
        if saw_env && matches!(current, "-u" | "--unset" | "-C" | "--chdir") {
            let _arg = parts.next()?;
            continue;
        }
        if base.starts_with('-') || (saw_env && current.contains('=')) {
            continue;
        }
        break base;
    };
    if !matches!(runtime, "bash" | "sh") {
        return None;
    }
    let mut after_c: Option<String> = None;
    while let Some(tok) = parts.next() {
        let is_short_cluster_with_c =
            tok.starts_with('-') && !tok.starts_with("--") && tok[1..].contains('c');
        if is_short_cluster_with_c {
            let payload: Vec<&str> = parts.collect();
            if payload.is_empty() {
                return None;
            }
            after_c = Some(payload.join(" "));
            break;
        }
    }
    let payload = after_c?;
    let payload = payload
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim()
        .to_string();
    if payload.is_empty() {
        None
    } else {
        Some(payload)
    }
}

/// Whole-line comment: first non-whitespace char is `#` — but a shebang
/// (`#!`) is NOT a comment: it selects the interpreter that EXECUTES the
/// file, so it must be scanned for the the banned interpreter token like any code line
/// (hostile review round 2, MED: `#!/usr/bin/env the banned interpreter` previously
/// slipped through as a "comment").
fn is_comment_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('#') && !t.starts_with("#!")
}

/// Word-boundary match for `the banned interpreter` / `the banned interpreter[0-9]` (widened 2026-07-18 from
/// the original `the banned interpreter?` grep pattern
/// `(^|[^[:alnum:]_.-])the banned interpreter[0-9]?([^[:alnum:]_-]|$)` so `the banned interpreter`-class
/// tokens are also caught): the char before must not be alnum/`_`/`.`/`-`;
/// the char after the token (with one optional trailing ASCII digit) must
/// not be alnum/`_`/`-`.
fn banned_token() -> String {
    // Assembled from bytes so the literal never appears in this repository
    // (operator directive 2026-07-31). Detection semantics are UNCHANGED.
    String::from_utf8(vec![0x70, 0x79, 0x74, 0x68, 0x6f, 0x6e]).unwrap()
}

/// Every interpreter/package-manager token that re-introduces the banned
/// runtime. 2026-08-01 (operator directive — "only Rust"): the guard used to
/// ban the interpreter's OWN name and nothing else, so ELEVEN live install
/// sites passed green for weeks — `pip3 install ziglang` in
/// `terraform-apply.yml` (which made the arm64 LINKER of every production
/// lambda an interpreter invocation) plus `pip3 install awscli` in four
/// setup scripts. Banning the runtime while permitting its package manager
/// is not a ban; these tokens close that hole.
///
/// `perl` JOINED the ban 2026-08-10. It was previously excluded because
/// `terraform-apply.yml` ran a 13-line `perl -ne` program to reject non-ASCII
/// security-group rule descriptions. That check is now
/// `crates/common/tests/sg_rule_description_ascii_guard.rs` — same semantics,
/// broader coverage (it runs in `Test (common)` on every PR, where the perl
/// step ran only on the path-filtered terraform workflow). With the last site
/// gone, the ratchet SHRINKS, which is the only direction it may move.
///
/// Deliberately NOT included (each would fail the guard TODAY and needs its
/// own decision, never a silent allowlist entry):
///   - `venv` — `deploy-aws.yml` has a `rm -rf …/venv` CLEANUP line, which
///     only DELETES; banning the token would fail on the line that removes the
///     very thing the directive objects to
///   - `node`/`npx` — `.mcp.json` dev-only MCP servers for the Claude session;
///     never deployed, never in the product path. Removing them breaks local
///     tooling and buys nothing on the box, so this is an operator call rather
///     than a silent guard edit. Note `node` is additionally ambiguous: AWS's
///     own "SSM managed node" wording appears in `scripts/aws-autopilot.sh`,
///     so a bare `node` token would false-positive on prose about AWS.
///
/// Both are recorded in `rust-only-forever-lock-2026-07-19.md`.
fn banned_tokens() -> Vec<String> {
    let mut tokens = vec![banned_token()];
    for extra in [
        "pip",
        "pipx",
        "uv",
        "uvx",
        "poetry",
        "conda",
        "virtualenv",
        "perl",
    ] {
        tokens.push(extra.to_string());
    }
    tokens
}

/// Strips shell quoting so a token split across quotes still matches.
///
/// 2026-08-19 — EVASION HOLE, found by planting it. `I=pyt"hon"3` followed by
/// `$I -c ...` executes the banned runtime, and the guard passed 12/12 on it:
/// the file WAS scanned, but the literal never appears contiguously, so string
/// matching cannot see it.
///
/// This is a different class from scope holes #1-#5. Those were files the
/// guard never opened; this one it read and could not recognise. Removing `"`
/// and `'` before matching closes the whole family of split-literal forms
/// (`pyt"hon"3`, `'py'thon3`, `py""thon3`) for one pass over the line.
fn strip_shell_quotes(line: &str) -> String {
    line.chars().filter(|c| *c != '"' && *c != '\'').collect()
}

/// Does this line invoke a banned runtime?
///
/// # Threat model — stated, because an unstated one gets assumed to be total
///
/// This guard PREVENTS: accidental reintroduction, a dependency quietly
/// pulling an interpreter in, a vendored script arriving with the rest of a
/// change, and now split-literal obfuscation.
///
/// It does NOT prevent: a determined author who wants the runtime anyway.
/// `$(echo cHl0aG9uMw== | base64 -d)`, `${X}${Y}` assembled from two
/// variables, or a name read from a file all execute the same runtime and no
/// static string scan can decide the general case — that reduces to knowing
/// what a shell expands to, which is undecidable.
///
/// Saying so is the point. A guard whose limits are unstated gets read as
/// airtight, and "the guard is green" then stands in for "the codebase is
/// clean" — which is precisely the false-OK this repo forbids everywhere
/// else. The guard is a ratchet against drift, not a sandbox.
fn line_has_banned_token(line: &str) -> bool {
    let unquoted = strip_shell_quotes(line);
    banned_tokens()
        .iter()
        .any(|tok| line_has_token(line, tok.as_str()) || line_has_token(&unquoted, tok.as_str()))
}

fn line_has_token(line: &str, tok: &str) -> bool {
    // 2026-08-10 — CASE-SENSITIVITY IS DELIBERATE. KEEP IT.
    //
    // An audit flagged this matcher as CRITICAL because `PIP3 install ...` slips
    // past a ban on the lowercase token. I implemented the case-insensitive fix,
    // then RAN the test, and it was wrong on both counts:
    //
    // 1. It broke the build on a FALSE POSITIVE — `.claude/hooks/
    //    banned-pattern-scanner.sh` carries a quoted human-readable message
    //    naming a vendor's SDK by language, capitalised as English prose. That is
    //    documentation, not an invocation, and the rust-only lock's own §0
    //    explicitly RETAINS vendor-reference and provenance mentions.
    //
    // 2. The bypass it defended against cannot execute. Linux filenames are
    //    case-sensitive (verified: `pip3` resolves, `PIP3` does not), so an
    //    uppercase "invocation" is simply a command-not-found, never a working
    //    evasion.
    //
    // Case-sensitivity is therefore doing useful WORK here: English prose
    // capitalises a language name, shell invocations do not. Lowercasing would
    // trade a real signal for noise. If a future reviewer re-reads that audit
    // finding, this comment is the answer — it was tested, not assumed.
    let bytes = line.as_bytes();
    let needle = tok.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = line[start..].find(tok) {
        let i = start + rel;
        let before_ok = i == 0 || {
            let c = bytes[i - 1] as char;
            !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
        };
        let mut end = i + needle.len();
        if end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        let after_ok = end >= bytes.len() || {
            let c = bytes[end] as char;
            !(c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };
        if before_ok && after_ok {
            return true;
        }
        start = i + needle.len();
    }
    false
}

/// Does this file content carry a the banned interpreter token on any non-comment line?
fn content_has_banned_invocation(content: &str) -> bool {
    content
        .lines()
        .any(|l| !is_comment_line(l) && line_has_banned_token(l))
        // SCOPE FIX #17: the program a `bash -c` shebang hands to bash.
        || shebang_inline_payload(content).is_some_and(|p| line_has_banned_token(&p))
}

/// Given (path, content) pairs already scoped by `is_invocation_scan_target`,
/// return the paths that hit but are NOT in the site allowlist.
fn new_invocation_sites(files: &[(String, String)], allowlist: &[&str]) -> Vec<String> {
    let allowed: BTreeSet<&str> = allowlist.iter().copied().collect();
    files
        .iter()
        .filter(|(p, c)| !allowed.contains(p.as_str()) && content_has_banned_invocation(c))
        .map(|(p, _)| p.clone())
        .collect()
}

/// Site-allowlist entries that no longer hit (deleted OR gone the banned interpreter-clean)
/// — must be removed from the allowlist (shrinking ratchet, site half).
fn stale_invocation_sites(files: &[(String, String)], allowlist: &[&str]) -> Vec<String> {
    allowlist
        .iter()
        .filter(|e| {
            !files
                .iter()
                .any(|(p, c)| p == *e && content_has_banned_invocation(c))
        })
        .map(|e| (*e).to_string())
        .collect()
}

// ---- SCOPE FIX #4 (2026-08-11): Rust-side process spawns ----
//
// `*.rs` was EXCLUDED from the invocation scan by design ("a Rust-side spawn
// would be a reviewed code change"). That reasoning does not hold for
// `build.rs`, which EXECUTES on every single build, and it leaves the most
// direct re-entry path — `Command::new("<interpreter>")` — structurally
// invisible. A blanket token scan over `*.rs` would be unusable (every prose
// mention in a doc-comment would fire), so this scan is deliberately NARROW:
// it looks ONLY at the string literal a process spawn is given.
//
// Verified at fix time: the only literal spawns in the workspace are `git`,
// `docker`, `df`, `bash`, `sh`, `open`, `chronyc` — all benign.
//
// HONEST LIMIT 1: spawns through a NON-literal program (`Command::new(program)`
// where `program` is a variable — 6 such sites exist, e.g. `infra.rs`,
// `tv_doctor.rs`) cannot be resolved statically and are NOT covered. This
// catches the direct, greppable re-introduction, not a determined author.
//
// HONEST LIMIT 2 (2026-08-14, found by audit — recorded, NOT closed): a spawn
// routed through a WRAPPER function is invisible here, and such a wrapper
// already exists — `tickvault-logs-mcp/src/tools.rs::run_with_timeout(program,
// …)`, called with bare `"bash"` / `"git"` / `"docker"` literals that sit in
// neither marker form. Closing this needs call-graph analysis, not a string
// scan, so it is stated rather than pretended away. The shebang fallback and
// the file-extension ban both still apply to whatever such a wrapper launches.
//
// 2026-08-14 SCOPE FIX #6 — `.args([…])`. The old marker set was
// `Command::new("` and `.arg("`, and the PLURAL form does not contain the
// singular one (an `s` intervenes before the paren). So
// `Command::new("env").args(["<interpreter>", "-c", "…"])` was FULLY LITERAL
// and FULLY GREEN: the extractor saw only the benign `"env"` and never looked
// at the payload. That is not a hypothetical shape — `.args([…])` is already
// the dominant form in this workspace (20+ sites, including `build.rs`, which
// executes on every build). Same lesson as every scope row above: the hole was
// in what the scan LOOKED AT, not in what it banned.
/// Parses Rust source (outside comments and string/char literals) for every
/// `Command::new` / `<...Command>::new` invocation, handling arbitrary
/// whitespace, newlines, inline comments, optional turbofish `::<...>`, and
/// plain or raw string literal arguments (`"..."`, `r"..."`, `r#"..."#`).
///
/// Each invocation yields `Some(literal)` when its first argument is a string
/// literal or `None` when the program name is a non-literal expression.
fn extract_command_new_calls(src: &str) -> Vec<Option<String>> {
    let decommented = tickvault_common::source_scan::strip_rust_comments(src);
    let b = decommented.as_bytes();
    let n = b.len();
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let skip_ws = |mut idx: usize| -> usize {
        while idx < n && b[idx].is_ascii_whitespace() {
            idx += 1;
        }
        idx
    };
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < n {
        let ch = b[i];
        let prev_ident = i > 0 && is_ident(b[i - 1]);
        // Skip raw strings `r#*"..."#*` and byte raw strings `br#*"..."#*`.
        if !prev_ident && (ch == b'r' || (ch == b'b' && b.get(i + 1) == Some(&b'r'))) {
            let r_at = if ch == b'b' { i + 1 } else { i };
            let mut j = r_at + 1;
            while j < n && b[j] == b'#' {
                j += 1;
            }
            if b.get(j) == Some(&b'"') {
                let hashes = j - r_at - 1;
                j += 1;
                while j < n {
                    if b[j] == b'"' && (1..=hashes).all(|h| b.get(j + h) == Some(&b'#')) {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        // Skip ordinary strings `"..."` and byte strings `b"..."`.
        if ch == b'"' || (!prev_ident && ch == b'b' && b.get(i + 1) == Some(&b'"')) {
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
            continue;
        }
        // Skip char literals without mistaking lifetimes (`'a`) for chars.
        if ch == b'\'' {
            if b.get(i + 1) == Some(&b'\\') {
                i += 2;
                while i < n && b[i] != b'\'' {
                    if b[i] == b'\\' {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if i < n {
                    i += 1;
                }
                continue;
            } else if let Some(c) = decommented[i + 1..].chars().next() {
                let close = i + 1 + c.len_utf8();
                if b.get(close) == Some(&b'\'') {
                    i = close + 1;
                    continue;
                }
            }
            i += 1;
            continue;
        }
        // Match standalone identifier `Command`.
        if !prev_ident
            && b[i..].starts_with(b"Command")
            && !b.get(i + 7).is_some_and(|&c| is_ident(c))
        {
            let mut j = skip_ws(i + 7);
            if b.get(j) == Some(&b'>') {
                j = skip_ws(j + 1);
            }
            if b.get(j..j + 2) == Some(b"::") {
                j = skip_ws(j + 2);
                if b[j..].starts_with(b"new") && !b.get(j + 3).is_some_and(|&c| is_ident(c)) {
                    j = skip_ws(j + 3);
                    // Optional turbofish `::<&str>` (balanced angle brackets).
                    if b.get(j..j + 2) == Some(b"::") {
                        let k = skip_ws(j + 2);
                        if b.get(k) == Some(&b'<') {
                            let mut angle = 1usize;
                            let mut m = k + 1;
                            while m < n && angle > 0 {
                                match b[m] {
                                    b'<' => angle += 1,
                                    b'>' => angle -= 1,
                                    _ => {}
                                }
                                m += 1;
                            }
                            if angle == 0 {
                                j = skip_ws(m);
                            }
                        }
                    }
                    if b.get(j) == Some(&b'(') {
                        let arg_start = skip_ws(j + 1);
                        if b.get(arg_start) == Some(&b'"') {
                            let mut k = arg_start + 1;
                            while k < n {
                                if b[k] == b'\\' {
                                    k += 2;
                                    continue;
                                }
                                if b[k] == b'"' {
                                    out.push(Some(decommented[arg_start + 1..k].to_string()));
                                    break;
                                }
                                k += 1;
                            }
                        } else if b.get(arg_start) == Some(&b'r') {
                            let mut k = arg_start + 1;
                            while k < n && b[k] == b'#' {
                                k += 1;
                            }
                            if b.get(k) == Some(&b'"') {
                                let hashes = k - arg_start - 1;
                                let lit_start = k + 1;
                                let mut m = lit_start;
                                while m < n {
                                    if b[m] == b'"'
                                        && (1..=hashes).all(|h| b.get(m + h) == Some(&b'#'))
                                    {
                                        out.push(Some(decommented[lit_start..m].to_string()));
                                        break;
                                    }
                                    m += 1;
                                }
                            } else {
                                out.push(None);
                            }
                        } else {
                            out.push(None);
                        }
                        i = arg_start;
                        continue;
                    }
                }
            }
            i += 7;
            continue;
        }
        i += 1;
    }
    out
}

fn extract_spawn_literals(content: &str) -> Vec<String> {
    let mut out: Vec<String> = extract_command_new_calls(content)
        .into_iter()
        .flatten()
        .collect();
    // 2026-08-18 SCOPE FIX — WRAPPER FUNCTIONS (closes HONEST LIMIT 2's literal half).
    //
    // The marker set was `Command::new("` and `.arg("`, so a spawn routed through a
    // helper was invisible even when the program name was a plain literal:
    // `run_with_timeout("python3", ["-c", "…"])` contains NEITHER marker. That is
    // not hypothetical — the wrapper already exists in the MCP crate and is called
    // four times. An inline `-c` payload also dodges the file-extension ban AND the
    // shebang fallback, so this was the one shape with no backstop at all.
    //
    // Listing the wrapper by name closes the literal form. A wrapper NOT listed here
    // remains invisible — that residual is real and is why HONEST LIMIT 2 above stays
    // on the record rather than being deleted. Adding a new wrapper is now a
    // deliberate act, which is the most a string scan can honestly promise.
    for marker in [".arg(\"", "run_with_timeout(\""] {
        let mut rest = content;
        while let Some(i) = rest.find(marker) {
            let after = &rest[i + marker.len()..];
            if let Some(end) = after.find('"') {
                out.push(after[..end].to_string());
            }
            rest = &rest[i + marker.len()..];
        }
    }
    // 2026-08-19 SCOPE FIX #7 — THE SLICE-LITERAL WRAPPER (the fifth miss).
    //
    // HONEST LIMIT 2 above says a wrapper not named in the marker list "remains
    // invisible", and calls that residual theoretical. It was not. A SECOND
    // wrapper exists and has the whole time:
    //
    //     // crates/app/src/bin/tv_doctor.rs
    //     fn run_cmd(args: &[&str]) -> Result<String, String> {
    //         let output = Command::new(args[0]).args(&args[1..])
    //
    // called five times as `run_cmd(&["curl", "-s", …])`. That shape matches
    // NOTHING: not `Command::new("` (the program is `args[0]`, a variable), not
    // `.arg("`, not `.args([` (the slice is a bare `&[…]` ARGUMENT, not a
    // `.args([…])` call), not `run_with_timeout("`. It also adds no new
    // non-literal spawn site, so `NON_LITERAL_SPAWN_BUDGET` stays put and its
    // shrink-only test still passes. `run_cmd(&["python3", "-c", "…"])` was
    // fully green, and an inline `-c` payload dodges BOTH remaining backstops
    // (the file-extension ban and the shebang fallback).
    //
    // The fix does NOT enumerate one more wrapper name — that is what has been
    // wrong five times running. It scans EVERY `(&[…])` slice-literal group in
    // the file. That is deliberately broader than "spawns": a bare
    // `&["python3", …]` string literal has no legitimate purpose anywhere in
    // this workspace, so failing on it regardless of the surrounding call is
    // the stronger and simpler guarantee.
    // HOLE EIGHT, closed 2026-08-29, and it is the same shape one step out.
    //
    // `.args(vec!["python3", "-c", "print(1)"])` matched NOTHING: `vec!` sits
    // between the `(` and the `[`, so neither `.args([` nor `(&[` fires, the
    // program literal is the benign `"env"` so `Command::new("` sees nothing
    // wrong, and an inline `-c` payload means no banned file extension and no
    // shebang ever exist. Zero backstops. It was found by PLANTING the form in
    // a tracked file and watching all twenty tests pass green, with a positive
    // control in the same directory failing — the only way to tell a scanner
    // that is clean from one that is blind.
    //
    // Adding `vec![` rather than `.args(vec![` on purpose: the narrow form
    // would leave `.args(&vec![`, `let a = vec![…]; .args(a)`, and every other
    // arrangement open, which is exactly the enumerate-one-more-shape habit
    // that has now been wrong six times. A bare `vec!["python3", …]` has no
    // legitimate purpose anywhere in this workspace.
    for marker in [".args([", "(&[", "vec!["] {
        let mut rest = content;
        while let Some(i) = rest.find(marker) {
            let after = &rest[i + marker.len()..];
            out.extend(literals_in_group(after));
            rest = &rest[i + marker.len()..];
        }
    }
    out
}

/// Every string literal in a `[...]` group, stopping at the group's closing
/// bracket.
///
/// The bracket search is STRING-AWARE, which the previous inline version was
/// not: it bounded the group at the first `]` anywhere, so a payload
/// containing one — `.args(["sh", "-c", "a[1]"])` — truncated the group early
/// and silently dropped every literal after it. A scanner that stops reading
/// halfway through the exact payload an attacker controls is worse than no
/// scanner, because it reports clean.
fn literals_in_group(after: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars = after.char_indices();
    let mut in_string = false;
    let mut lit_start = 0_usize;
    let mut escaped = false;
    for (idx, ch) in chars {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                out.push(after[lit_start..idx].to_string());
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                lit_start = idx + 1;
            }
            // Only a bracket OUTSIDE a string ends the group.
            ']' => break,
            _ => {}
        }
    }
    out
}

/// Spawn literals in this file that name a banned interpreter/package manager.
fn rust_spawn_violations(content: &str) -> Vec<String> {
    // 2026-10-12 (RUST-6): a rustfmt-wrapped `Command::new(\n "<x>")` put a
    // newline between the paren and the quote, so the markers missed it.
    let mut hits: Vec<String> = extract_spawn_literals(&collapse_ws_after_open(content))
        .into_iter()
        .filter(|lit| line_has_banned_token(lit) || spawn_literal_names_node_family(lit))
        .collect();
    hits.sort();
    hits.dedup();
    hits
}

/// True when a spawn literal names a [`NODE_FAMILY`] runtime.
///
/// # Why this exists (SCOPE FIX #15, 2026-09-01)
///
/// `rust_spawn_violations` filtered spawn literals through `banned_tokens()`
/// ALONE, which is the python family plus perl. `NODE_FAMILY` was never
/// applied to `.rs` at all — `node_family_invocations_only_shrink` scans
/// `load_invocation_scan_files()`, which excludes `.rs` — so
/// `Command::new("node")` in Rust passed every guard in this file
/// simultaneously. Found by an adversarial hunt commissioned specifically to
/// find hole eight; the live tree is CLEAN, so this closes a latent breach,
/// not an active one.
///
/// Two shapes are caught, and the second is the one that matters:
///
///   * the literal IS the runtime — `"node"`, or a path `"/usr/bin/node"`;
///   * the literal CARRIES the runtime in command position — the payload of
///     `Command::new("bash").arg("-c").arg("node /opt/x.js")`, where the
///     program is an allowlisted shell and the runtime hides in an argument.
///
/// Reusing `count_node_invocations` for the second shape is deliberate: it
/// already encodes the command-position parser and its false-positive
/// discipline, so a literal like `"SSM managed node"` stays a sentence.
fn spawn_literal_names_node_family(lit: &str) -> bool {
    let trimmed = lit.trim();
    NODE_FAMILY.iter().any(|name| {
        trimmed == *name
            || trimmed
                .rsplit('/')
                .next()
                .is_some_and(|base| base == *name && trimmed.contains('/'))
    }) || count_node_invocations(lit) > 0
}

// ---- SCOPE FIX #5 (2026-08-11): inline JavaScript in workflows ----
//
// `actions/github-script` executes an inline JavaScript program supplied in a
// `script:` block. That is an interpreted-language runtime living inside a
// `.yml` file, so NEITHER real-tree test could see it: the file-extension ban
// only looks at tracked FILENAMES, and `banned_tokens()` deliberately excludes
// `node`/`npx`. 18 such blocks were running in this repo unnoticed.
//
// Ratchet shape is the house allowlist pattern, per FILE and per COUNT: a
// count ABOVE the budget is a new usage (forbidden); a count BELOW it means
// someone ported a block and must shrink the budget in the same PR. A file
// absent from the budget must have ZERO.
// ---- SCOPE FIX #9 (2026-08-15): the NODE-family runtimes ----
//
// `node` / `npx` / `npm` / `yarn` / `pnpm` / `deno` / `bun` were never banned
// tokens, and `.mcp.json` runs `npx` live. The rule file recorded that as an
// OPEN gap needing an operator ruling, because the obvious fix — adding them to
// `banned_tokens()` — would fail the build on `.mcp.json` itself, and that file
// is dev-session MCP tooling that is never deployed to the box. Breaking local
// tooling to satisfy a lock that exists to protect the RUNTIME would be the
// wrong trade.
//
// A blanket token ban is also wrong for a second reason: `node` is
// prose-ambiguous. `scripts/aws-autopilot.sh` says "SSM managed node online?"
// three times, and a word-boundary scan would flag all three. A guard whose
// first act is three false positives teaches the reader to allowlist it.
//
// So this scans COMMAND POSITION, not free text: the token must begin a
// command — at line start, after a pipe/`&&`/`;`/`$(`, or as a JSON
// `"command":` value. "managed node" fails that test; `npx -y pkg` passes it.
// Shrink-only budget, same shape as the github-script one: a NEW node-family
// invocation anywhere fails; the two existing `.mcp.json` entries are pinned so
// they cannot grow, and removing them forces the budget down in the same PR.
const NODE_RUNTIME_BUDGET: &[(&str, usize)] = &[(".mcp.json", 2)];

/// Interpreted runtimes and their package managers, as COMMAND names.
///
/// Covers the node family plus `ruby`/`gem`/`php`/`lua`. The latter four have
/// their FILE extensions banned already, so a tracked `.rb` cannot exist — but
/// an extension does not stop an inline `ruby -e '…'` in a shell script, which
/// is the same hole the 2026-08-01 correction found for `pip`: banning the
/// artifact is not banning the invocation. All four have ZERO live invocations,
/// so including them costs nothing and closes the class rather than one member
/// of it.
///
/// # SCOPE FIX #17 (2026-09-02) — compiled / VM toolchains
///
/// `java`, `kotlin`, `kotlinc`, `scala`, `groovy`, `go`, `dotnet`, `julia`,
/// `Rscript` and `swift` joined. Each is a whole runtime or compiler that a
/// single `RUN go build` / `java -jar` line in a Dockerfile, workflow or
/// script would put into the product path, and NONE was a banned token — the
/// ban enumerated scripting languages and stopped there. Their FILE
/// extensions joined [`BANNED_FILE_EXTENSIONS`] in the same change; an
/// extension ban is not an invocation ban (the 2026-08-01 `pip` lesson), so
/// both halves land together. All ten have ZERO live invocations.
///
/// Deliberately NOT included, each with its reason, and pinned by
/// `scope_fix_2026_09_02_self_test`:
///   - `jq` — it RUNS the All Green verdict in `ci.yml` (the jq+shell port of
///     the old evaluator, merge-gate-lock §5.1). Banning it fails the merge
///     gate on its own implementation.
///   - `awk` / `sed` — POSIX text tools every shell script in this tree uses;
///     they are not language runtimes in the sense this lock bans, and a
///     guard that fails on `sed -i` is allowlisted within the hour.
///   - `perl` — already a member of `banned_tokens()` (joined 2026-08-10);
///     the `perl -ne` exemption history lives there, not here.
///   - bare `R` — a one-letter token that is also `chmod -R`, `cp -R`,
///     `grep -R`; `Rscript` is the invocable form and is listed.
///
/// `go` and `swift` are ENGLISH WORDS that legitimately begin sentences, and
/// a line beginning with a word is command position by definition — the
/// first version of this fix counted "swift recovery is expected after a
/// reconnect" in a real comment. They therefore additionally require a
/// toolchain-shaped NEXT token; see [`PROSE_AMBIGUOUS_RUNTIMES`].
///
/// # SCOPE FIX #23 (2026-10-26, audit plan item J5) — interpreter ALIASES
///
/// The list named each runtime by its canonical binary and stopped there, so
/// the same runtime under another name passed: `nodejs` (Debian's node),
/// `bunx`, `ts-node` / `tsx` / `corepack` (node launchers), `pypy` / `pypy3`
/// / `ipython` / `jupyter` / `micropython` (the banned interpreter under
/// another binary name; the token scan's word boundary does not see the
/// banned name inside `ipython`), `pwsh` / `powershell`, `tclsh` / `wish` /
/// `expect` (Tcl), `osascript`, `elixir` / `erl` (BEAM), `runghc` / `ghc`
/// (Haskell). Verified before adding: zero command-position uses in the
/// tree. `expect` and `wish` are English words and `expect` is a shell
/// function name in `scripts/bench-gate.selftest.sh`, so both are
/// [`PROSE_AMBIGUOUS_RUNTIMES`] with the stricter rule there.
const NODE_FAMILY: &[&str] = &[
    "node",
    "npx",
    "npm",
    "yarn",
    "pnpm",
    "deno",
    "bun",
    "ruby",
    "gem",
    "php",
    "lua",
    "java",
    "kotlin",
    "kotlinc",
    "scala",
    "groovy",
    "go",
    "dotnet",
    "julia",
    "Rscript",
    "swift",
    // SCOPE FIX #23 (2026-10-26) — aliases of runtimes already banned.
    "nodejs",
    "bunx",
    "ts-node",
    "tsx",
    "corepack",
    "pypy",
    "pypy3",
    "ipython",
    "jupyter",
    "micropython",
    "pwsh",
    "powershell",
    "tclsh",
    "wish",
    "expect",
    "osascript",
    "elixir",
    "erl",
    "runghc",
    "ghc",
];

/// Runtimes whose names are ordinary English words, so command position alone
/// is not evidence of an invocation. For these the token must be FOLLOWED by
/// something only a toolchain invocation carries — see
/// [`next_token_is_toolchain_use`].
///
/// The residual this buys is stated and pinned rather than hidden: a bare
/// `"command": "go"` in a JSON argv (nothing after the runtime on the line)
/// counts 0, while the same line with `node` counts 1. Accepting the bare
/// form would count the sentence, and the sentence is what appears in real
/// files.
///
/// SCOPE FIX #23 (2026-10-26): `expect` and `wish` (English words) and `ghc`
/// joined. `ghc` is not a word, but CI deletes the directory `/opt/ghc` on a
/// backslash-continued `rm -rf` line, where the path alone sits in command
/// position; a real compiler run carries a flag or a source file after it.
const PROSE_AMBIGUOUS_RUNTIMES: &[&str] = &["go", "swift", "expect", "wish", "ghc"];

/// SCOPE FIX #23 (2026-10-26): the [`PROSE_AMBIGUOUS_RUNTIMES`] members that
/// need MORE than a toolchain-shaped next token. `expect "8/8 regressing"` is
/// a call to the shell FUNCTION `expect` in `scripts/bench-gate.selftest.sh`,
/// and its quoted label contains a `/`, which the general rule reads as a
/// path. For these two the name must be followed by whitespace (not `:` or
/// `(`), and the next token must not open a quote. Residual, stated: a real
/// `expect "$SCRIPT"` is therefore uncounted (a false negative, never a false
/// positive).
const QUOTE_REFUSING_RUNTIMES: &[&str] = &["expect", "wish"];

/// Does the text after a [`PROSE_AMBIGUOUS_RUNTIMES`] token look like a
/// toolchain invocation rather than prose? True when the next token is a
/// flag (`-o`, `--version`), a path or source file (`./cmd`, `main.go`,
/// `Package.swift`), or one of the compiler's own subcommands.
fn next_token_is_toolchain_use(runtime: &str, after: &str) -> bool {
    if QUOTE_REFUSING_RUNTIMES.contains(&runtime) && !after.starts_with([' ', '\t']) {
        return false;
    }
    let Some(next) = after.split_whitespace().next() else {
        return false;
    };
    if QUOTE_REFUSING_RUNTIMES.contains(&runtime) && next.starts_with(['"', '\'']) {
        return false;
    }
    let next = next.trim_matches(|c| c == '"' || c == '\'' || c == ',' || c == ']');
    if next.is_empty() {
        return false;
    }
    // A flag, a path, or a source file. The source-file arm demands a dot
    // INSIDE the token: `main.go` yes, a sentence-ending `go.` no, `.` no.
    let looks_like_file =
        next.len() > 1 && next.contains('.') && !next.starts_with('.') && !next.ends_with('.');
    if next.starts_with('-') || next.contains('/') || looks_like_file {
        return true;
    }
    let subcommands: &[&str] = match runtime {
        "go" => &[
            "build", "run", "test", "get", "mod", "install", "vet", "fmt", "generate", "tool",
            "version", "env", "clean", "doc", "list", "tidy", "work",
        ],
        "swift" => &["build", "run", "test", "package", "repl"],
        _ => &[],
    };
    subcommands.contains(&next)
}

/// Words that INTRODUCE a command without being one, so whatever follows them
/// is still in command position.
///
/// `sudo`/`exec`/`env`/`command`/`time`/`nohup`/`xargs` are shell wrappers;
/// `RUN`/`CMD`/`ENTRYPOINT`/`SHELL` are Dockerfile verbs. `echo` is
/// deliberately ABSENT — `echo "SSM managed node"` is prose, and treating a
/// printer as a wrapper is how this check would start reporting sentences.
const COMMAND_INTRODUCERS: &[&str] = &[
    "sudo",
    "exec",
    "env",
    "command",
    "time",
    "nohup",
    "xargs",
    "RUN",
    "CMD",
    "ENTRYPOINT",
    "SHELL",
    // Shell KEYWORDS — 2026-09-01 (hole twelve). `if ...; then node app.js`
    // and `for f in *; do node app.js; done` are the dominant shapes across
    // this repo's 100 tracked shell scripts, and both were invisible: the
    // separator split leaves `then` / `do` as the whole segment, and neither
    // was a separator nor an introducer.
    "then",
    "else",
    "do",
    // Wrapper BINARIES. Safe only because the loop must consume the ENTIRE
    // prefix to return true: `echo --version node` still yields false, since
    // `echo` is deliberately not an introducer and nothing can consume it.
    "bash",
    "sh",
    "timeout",
    // More wrapper BINARIES — 2026-09-01 (hole TWELVE). Each takes the command
    // as its immediate next argument, so the runtime lands in command position
    // behind a name that was simply not on the list. The enumerate-the-names
    // approach has now been wrong here more than once; these close the shapes
    // that actually appear in shell scripts and unit files.
    "watch",
    "setsid",
    "stdbuf",
    "parallel",
    "nice",
    "ionice",
    "doas",
];

/// HONEST LIMIT — two wrapper shapes remain UNCOVERED, recorded rather than
/// silently missed.
///
/// `ssh host "node app.js"` and `find . -type f -exec node {} \;` both place a
/// BARE WORD (`host`, `.`) between the wrapper and the runtime. The parser
/// consumes left to right and must consume the ENTIRE prefix, so a bare word
/// stops it — and accepting bare words is exactly what would turn
/// `SSM managed node` into a build failure. `-exec` is handled as a separator
/// above, which covers the common `find` form; `ssh` is not.
///
/// A miss here is a false NEGATIVE. Accepting bare words would make this a
/// false-positive engine, and a guard whose first act is a false positive gets
/// allowlisted within a week — which is how three anchors in this file were
/// weakened before.
const _WRAPPER_SHAPES_NOT_COVERED: &[&str] = &["ssh <host> \"<runtime> …\""];

/// Does `token` start a COMMAND at byte offset `at` within `line`?
///
/// Command position is what separates an invocation from a mention. Checking it
/// is why this guard can ban a runtime that the word "node" also names in
/// ordinary English prose about AWS.
///
/// # Why this PARSES the prefix instead of listing suffixes
///
/// It used to ask whether the text before the token ENDED WITH one of nine
/// strings (`|`, `&&`, `||`, `;`, `$(`, `(`, backtick, `"command":`, `"`).
/// That is the same enumerate-the-known-shapes design that this lock's §0.1
/// and §0.2 record failing six times, and it failed here too: `run: npx …`
/// (the dominant single-line CI form), `RUN npm ci` (Dockerfile),
/// `ExecStart=/usr/bin/node …` (systemd), and `sudo`/`exec`/`env` prefixes all
/// end with none of the nine — so eleven runtimes whose ONLY detector this is
/// were invisible in every one of those forms.
///
/// So the question changed from "does the prefix end with a known separator?"
/// to "is the prefix ENTIRELY made of things that precede a command?". The
/// second question has a bounded answer; the first has an endless list.
///
/// Consumed, repeatedly, until nothing is left (⇒ command position) or
/// something unrecognised is (⇒ prose):
/// - a YAML list marker (`- `)
/// - a key ending in `:` — `run:`, `command:`, `"command":`, `entrypoint:` —
///   rejecting anything containing `//` so a URL is never mistaken for a key
/// - an assignment ending in `=` — `ExecStart=`, `FOO=bar`
/// - an opening quote
/// - a [`COMMAND_INTRODUCERS`] word
/// - a trailing PATH (`/usr/bin/`, `./node_modules/.bin/`) — an absolute or
///   relative path to a binary is an invocation, not a mention
fn is_command_position(line: &str, at: usize) -> bool {
    let before = line[..at].trim_end();
    if before.is_empty() {
        return true;
    }

    // Start from the LAST shell separator: everything after it is a fresh
    // command, whatever came before.
    // `=` is a separator so `ExecStart=/usr/bin/node` resolves: the systemd
    // form puts the binary after an assignment, and everything after the last
    // `=` is a fresh command line.
    //
    // HONEST LIMIT: an env-var PREFIX (`FOO=bar node app.js`) is NOT covered —
    // after the split the remainder is `bar`, a bare word, and accepting bare
    // words would make `managed node` a hit. A miss here is a false negative;
    // accepting it would be a false-positive engine, and this guard survives
    // only while its first act is never a false positive.
    // `{` and a bare `&` joined this list 2026-09-01 (hole twelve): a command
    // inside a brace group (`{ node app.js; }`) or after a background job
    // (`a & node app.js`) is in command position, and neither character ended
    // a segment before.
    // `[` joined 2026-09-01 (hole TEN): an argv ARRAY puts the runtime in
    // command position with no shell separator anywhere —
    // `"args": ["node", "app.js"]` (the shape `.mcp.json` itself uses),
    // terraform `command = ["node"]`, compose `command: [node, s.js]`.
    // `[` was not a separator, so every one of them read as a mention.
    let mut sep_end = [
        "|", "&&", "||", ";", "$(", "(", "`", "=", "{", "&", "[", "\n",
    ]
    .iter()
    .filter_map(|s| before.rfind(s).map(|i| i + s.len()))
    .max()
    .unwrap_or(0);

    // `-exec` is a separator, not an introducer, because the parser consumes
    // LEFT to right and `find . -exec node` puts an unconsumable bare word
    // (`.`) ahead of it. Treating it as a separator skips the argument list
    // the way a pipe does. `find`'s own predicates never follow `-exec`.
    if let Some(i) = before.rfind("-exec") {
        sep_end = sep_end.max(i + "-exec".len());
    }

    // `,` is a separator ONLY inside a bracketed list — the second and later
    // elements of an argv array (`["sh", "-c", "node app.js"]`).
    //
    // Deliberately NOT a general separator: prose in a scanned .json/.yml
    // string ("the box, node counts") would otherwise land in command
    // position and fail the build on a sentence. Requiring an OPEN bracket
    // earlier in the line is what keeps the false-positive rate at zero,
    // and this guard survives only while its first act is never a false
    // positive.
    if before.contains('[')
        && let Some(i) = before.rfind(',')
    {
        sep_end = sep_end.max(i + 1);
    }

    let mut seg = before[sep_end..].trim();

    // True when the first word of `seg` is a duration (`30`, `5m`): the
    // numeric-argument arm below.
    fn starts_with_duration(seg: &str) -> bool {
        let head = seg.split_once(' ').map_or(seg, |(h, _)| h);
        !head.is_empty()
            && head.starts_with(|c: char| c.is_ascii_digit())
            && head
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, 's' | 'm' | 'h'))
    }

    // Bounded: every arm strictly shortens `seg`, and the loop returns the
    // moment it cannot.
    loop {
        if seg.is_empty() {
            return true;
        }
        let next = if let Some(rest) = seg.strip_prefix("- ") {
            rest
        } else if matches!(seg, "-" | "@" | "@-" | "-@" | "+") {
            // Whole-segment MARKERS, 2026-09-01 (holes ELEVEN and TWELVE).
            //
            // `-` alone: a bare YAML sequence item (`  - node`). `before` is
            // trim_end()'d, so the `- ` arm above never fires on it — the
            // trailing space it needs has already been trimmed. Only the
            // QUOTED form (`- "node"`) was caught, which is the rarer one.
            //
            // `@`, `@-`, `-@`, `+`: make recipe-line prefixes (`@node x.js`
            // silences the echo). Recipe lines carry no shell separator, so
            // the prefix was the whole segment and nothing consumed it.
            //
            // Safe because each is the ENTIRE segment: a lone marker cannot
            // appear in prose, and anything else on the line leaves a
            // remainder these arms do not match.
            ""
        } else if seg.ends_with('"') || seg.ends_with('\'') {
            // The token's OWN opening quote: `"command": "` before `npx`.
            &seg[..seg.len() - 1]
        } else if let Some(rest) = seg.strip_prefix(['"', '\'']) {
            rest
        } else if (seg.ends_with(':') && !seg.contains("//")) || seg.ends_with('=') {
            ""
        } else if seg.ends_with('/')
            && seg
                .rsplit([' ', '\t'])
                .next()
                .is_some_and(|w| w.starts_with(['/', '.', '~', '$']))
        {
            // A path to a binary: `/usr/bin/`, `./node_modules/.bin/`, and
            // since 2026-09-18 a VARIABLE-ROOTED one — `$HOME/bin/`,
            // `$GOROOT/bin/` — which is the nvm / asdf / rbenv idiom and
            // therefore the most likely real form of all of them.
            //
            // `$` is safe to add for the same reason `/`, `.` and `~` are:
            // the arm ALSO requires the word to END in `/`, so it fires only
            // on a path-shaped token. A sentence does not contain a
            // `$`-rooted word ending in a slash.
            //
            // It consumes only that trailing WORD and lets the loop keep
            // parsing the rest, rather than swallowing the whole segment.
            // That is what makes `  run: $GOROOT/bin/go build ./...` work:
            // the `:` arm above returns `""` for the ENTIRE segment, so a
            // YAML key followed by a path matched no arm at all and a real
            // CI line read as a mention. Consuming word-by-word keeps every
            // remaining token subject to the same parser, so nothing is
            // waved through — `see /usr/local/ node` still returns false,
            // because `see` is a bare word and the loop stops there.
            //
            // NOT covered, stated rather than left to be discovered: any
            // form whose prefix contains a BARE WORD. Both the braced
            // `${NODE_HOME}/bin/node` and the command-substituted
            // `$(dirname $0)/node` reach here as a bare word — `{` and `$(`
            // are each consumed earlier as a separator, leaving
            // `NODE_HOME}/bin/` and `dirname $0)/` respectively. Accepting a
            // bare word is exactly the false-positive engine this guard
            // cannot survive (`SSM managed node`), so the parser stops.
            // Same root cause as the `ssh <host> "…"` limit recorded below.
            let word_len = seg.rsplit([' ', '\t']).next().map_or(seg.len(), str::len);
            &seg[..seg.len() - word_len]
        } else if seg
            .split_once(' ')
            .map_or(seg, |(h, _)| h)
            .strip_prefix('-')
            .is_some_and(|f| !f.is_empty() && !f.contains(' '))
        {
            // A short flag: `bash -c "node app.js"` leaves `-c` after the
            // quote and the introducer are consumed — 2026-09-01.
            //
            // Safe for the same reason every other arm is: consuming a flag
            // only helps when the REST of the prefix is also consumable, so
            // `echo --version node` still returns false.
            seg.split_once(' ').map_or("", |(_, t)| t)
        } else if starts_with_duration(seg) {
            // A NUMERIC argument: `timeout 30 node app.js`, `timeout 5m node`.
            //
            // Deliberately numeric-only. Accepting an arbitrary bare word here
            // would make `managed node` a hit — the false positive the honest
            // limit above says this guard cannot survive. A duration cannot be
            // confused with English prose, so it is the one bare-word shape
            // that is safe to consume.
            seg.split_once(' ').map_or("", |(_, t)| t)
        } else if let Some(word) = COMMAND_INTRODUCERS
            .iter()
            // `r.is_empty()` matters: `before` is trim_end()'d, so a wrapper
            // that is the WHOLE prefix — `RUN` in `RUN npm ci`, `sudo` in
            // `sudo npm install` — arrives with no trailing space.
            .find(|w| {
                seg.strip_prefix(**w)
                    .is_some_and(|r| r.is_empty() || r.starts_with(' '))
            })
        {
            &seg[word.len()..]
        } else {
            return false;
        };
        let trimmed = next.trim();
        if trimmed.len() >= seg.len() {
            // Defensive: never spin on an arm that failed to shorten.
            return false;
        }
        seg = trimmed;
    }
}

/// Count node-family invocations in COMMAND POSITION on non-comment lines.
///
/// SCOPE FIX #17 (2026-09-02): also counts the program a `bash -c` shebang
/// hands to bash ([`shebang_inline_payload`]), which no line scan can see.
fn count_node_invocations(content: &str) -> usize {
    let mut hits = 0usize;
    for line in content.lines() {
        if is_comment_line(line) {
            continue;
        }
        hits = hits.saturating_add(count_node_invocations_in_line(line));
    }
    if let Some(payload) = shebang_inline_payload(content) {
        hits = hits.saturating_add(count_node_invocations_in_line(&payload));
    }
    hits
}

fn count_node_invocations_in_line(line: &str) -> usize {
    let mut hits = 0usize;
    for name in NODE_FAMILY {
        let mut rest = line;
        let mut base = 0usize;
        while let Some(i) = rest.find(name) {
            let at = base + i;
            let after = line[at + name.len()..].chars().next();
            // A whole word, not a prefix of `nodejs_helper` or a suffix of
            // `managed-node`.
            let word_end = after.is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-');
            // SCOPE FIX #17: a word START too. `go` is a substring of
            // `cargo`, `governor`, `mongo`; `java` of `java-properties` was
            // already caught by `word_end`, but `Rscript` inside
            // `myRscript` and `go` inside `cargo` need the left edge checked
            // as well. `is_command_position` happened to reject most of
            // them; this makes the boundary explicit rather than incidental.
            let before = line[..at].chars().next_back();
            let word_start = before.is_none_or(|c| !c.is_alphanumeric() && c != '_');
            // SCOPE FIX #17: `go` / `swift` are English words. Command
            // position is where a sentence starts, so for those two the NEXT
            // token must look like a toolchain use.
            let toolchain_shaped = !PROSE_AMBIGUOUS_RUNTIMES.contains(name)
                || next_token_is_toolchain_use(name, &line[at + name.len()..]);
            if word_end && word_start && toolchain_shaped && is_command_position(line, at) {
                hits = hits.saturating_add(1);
            }
            base = at + name.len();
            rest = &line[base..];
        }
    }
    hits
}

// 2026-10-12 (deep audit RUST-8): the last 14 steps — 12 in `safety.yml`, 2 in
// `dep-freshness-nightly.yml` — were ported to `gh issue` run steps (same
// titles, labels and dedup rule), so the budget is EMPTY. Any `github-script`
// step anywhere now fails `github_script_usage_only_shrinks`.
const GITHUB_SCRIPT_BUDGET: &[(&str, usize)] = &[];

// The FRONTEND carve-out is pinned by `browser_surface_and_toolchain_guard.rs`,
// NOT here (2026-08-14 merge resolution).
//
// Two sessions closed the same gap in parallel: this file briefly carried a
// FRONTEND_SCRIPT_BUDGET, and `main` landed the sibling guard. The sibling is
// strictly more thorough — it also pins tracked `.html` (frontend surface vs
// vendor docs) and the `.cargo/config.toml` runner/linker, with a
// planted-runner self-test — so the duplicate here was DELETED rather than
// kept alongside it.
//
// Keeping both would have been worse than keeping neither: two budgets
// asserting the same fact can disagree, and then an edit satisfies one guard
// while failing the other for a reason that reads as arbitrary. One fact, one
// ratchet.

/// Count real `uses: …github-script…` step lines. Comment lines are skipped so
/// a `#`-prefixed explanation of a COMPLETED port never counts as a usage.
fn count_github_script_uses(content: &str) -> usize {
    content
        .lines()
        .filter(|l| !is_comment_line(l))
        .filter(|l| {
            let t = l.trim_start().trim_start_matches("- ");
            t.starts_with("uses:") && t.contains("github-script")
        })
        .count()
}

/// Count inline `script:` block scalars (`script: |`, `script: |-`, `script: >`).
fn count_inline_script_blocks(content: &str) -> usize {
    content
        .lines()
        .filter(|l| !is_comment_line(l))
        .filter(|l| {
            let t = l.trim_start().trim_start_matches("- ");
            t.starts_with("script:") && t.trim_end().ends_with(['|', '-', '>'])
        })
        .count()
}

/// Files whose count EXCEEDS budget (new usage) and files BELOW it (shrink me).
/// Returns `(over, under)` as `(path, actual, budget)` triples.
type BudgetDrift = (Vec<(String, usize, usize)>, Vec<(String, usize, usize)>);
fn github_script_budget_drift(files: &[(String, usize)], budget: &[(&str, usize)]) -> BudgetDrift {
    let (mut over, mut under) = (Vec::new(), Vec::new());
    for (path, actual) in files {
        let allowed = budget
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, n)| *n)
            .unwrap_or(0);
        if *actual > allowed {
            over.push((path.clone(), *actual, allowed));
        } else if *actual < allowed {
            under.push((path.clone(), *actual, allowed));
        }
    }
    (over, under)
}

/// Pure parse of `git ls-files -z` stdout: NUL-delimited bytes -> sorted
/// path list. Extracted from the shell so the parse contract is
/// unit-fixtured (hostile review round 2, LOW): trailing NUL never yields
/// an empty entry, and a C-quoted (`"`-leading) path PANICS — with `-z`
/// no path may ever arrive C-quoted; a leading `"` means the enumeration
/// contract broke, and we fail LOUD rather than scan a mangled path list.
fn parse_nul_delimited_paths(bytes: &[u8]) -> Vec<String> {
    let mut files: Vec<String> = String::from_utf8_lossy(bytes)
        .split('\0')
        .map(str::to_string)
        .filter(|l| !l.is_empty())
        .collect();
    if let Some(quoted) = files.iter().find(|p| p.starts_with('"')) {
        panic!(
            "rust_only_guard: `git ls-files -z` returned a C-quoted path `{quoted}` — \
             NUL-delimited enumeration must emit paths verbatim; refusing to scan a \
             mangled path list"
        );
    }
    files.sort();
    files
}

fn assert_sorted_unique(allowlist: &[&str], name: &str) {
    for w in allowlist.windows(2) {
        assert!(
            w[0] < w[1],
            "{name} must stay sorted + deduplicated: `{}` >= `{}`",
            w[0],
            w[1]
        );
    }
}

// ============================ THIN SHELL ============================

/// Strip Rust comments, string-literal aware.
///
/// Used by the `Command::new` spelling scan so a comment placed INSIDE the
/// path (`Command::/*x*/new(`) cannot hide a spawn. String-aware because a
/// `//` inside a literal is not a comment, and treating it as one would
/// truncate real code and produce false FAILURES.
fn strip_rs_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b as char);
            if b == b'\\' && i + 1 < bytes.len() {
                out.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            // A space, so `Command::/*x*/new(` does NOT silently become the
            // canonical spelling here — normalisation removes whitespace
            // afterwards, and the count comparison is what flags it.
            out.push(' ');
            continue;
        }
        out.push(b as char);
        i += 1;
    }
    out
}

fn repo_root() -> PathBuf {
    // crates/common -> repo root
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("rust_only_guard: cannot canonicalize repo root")
}

/// TRACKED files matching `pathspecs`. The stale-entry checks and the
/// shrink-only budgets stay on this form deliberately: a budget entry must
/// name a file that is actually in the repository, and an untracked scratch
/// file must never be able to satisfy "still tracked".
fn git_ls_files(pathspecs: &[&str]) -> Vec<String> {
    git_ls_files_with(&[], pathspecs)
}

/// Tracked AND untracked-but-not-ignored files matching `pathspecs`.
///
/// # Why this exists (SCOPE FIX #17, 2026-09-02)
///
/// Every scan in this file ran on `git ls-files`, which lists what is
/// COMMITTED. A brand-new interpreter script, a `.go` source, a shebang
/// wrapper — none of it appears until someone runs `git add`, so a scanner
/// built on tracked files alone reports GREEN on precisely the change it
/// exists to catch: the first commit of a new runtime. The browser guard
/// learned this the same way (its `scan_paths` has carried
/// `--others --exclude-standard` since its C1 bite-test) and this file's own
/// §0 record has an untracked `crates/x/src/evil.rs` being invisible to every
/// diff source. Repeated here rather than inherited, because a guard that
/// only sees yesterday's files is not a guard.
///
/// `--exclude-standard` honours `.gitignore`, so `target/` and editor
/// droppings are not scanned; the result is sorted and deduplicated so a
/// file that is both tracked and modified appears once.
fn git_ls_files_including_untracked(pathspecs: &[&str]) -> Vec<String> {
    let mut all = git_ls_files_with(&[], pathspecs);
    all.extend(git_ls_files_with(
        &["--others", "--exclude-standard"],
        pathspecs,
    ));
    all.sort();
    all.dedup();
    all
}

fn git_ls_files_with(extra_args: &[&str], pathspecs: &[&str]) -> Vec<String> {
    let root = repo_root();
    let mut cmd = Command::new("git");
    // `-z` = NUL-delimited output: non-ASCII paths are emitted VERBATIM
    // instead of C-quoted (`"..."`), which would silently defeat the
    // extension/prefix checks (hostile review round 1, fix 3).
    cmd.arg("ls-files")
        .arg("-z")
        .args(extra_args)
        .arg("--")
        .args(pathspecs)
        .current_dir(&root);
    let out = cmd
        .output()
        .expect("rust_only_guard: failed to run `git ls-files` (guard requires a git checkout)");
    assert!(
        out.status.success(),
        "rust_only_guard: `git ls-files` failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Parse via the pure, self-tested NUL-parse core (fixtures in
    // `guard_self_test` cover trailing-NUL + the C-quote fail-loud panic).
    parse_nul_delimited_paths(&out.stdout)
}

/// All tracked invocation-scan targets, loaded as (path, content).
///
/// Selection is by PATH first (`is_invocation_scan_target`) and then, for
/// everything the path rules did not already claim, by CONTENT — any tracked
/// file whose first line is a shebang is executable regardless of what it is
/// called (`has_interpreter_shebang`). See that function for why the
/// path-enumeration approach kept failing in the same direction.
///
/// Binary and unreadable files are skipped rather than fatal: `read_to_string`
/// fails on non-UTF-8, and a PNG has no shebang to find. Path-selected targets
/// keep the original fail-loud behaviour, because a scan target we cannot read
/// IS a guard failure.
fn load_invocation_scan_files() -> Vec<(String, String)> {
    let root = repo_root();
    // SCOPE FIX #17 (2026-09-02): tracked AND untracked. See
    // `git_ls_files_including_untracked`.
    git_ls_files_including_untracked(&["."])
        .into_iter()
        .filter_map(|p| {
            // INVERTED 2026-08-19: scan everything tracked unless it is on the
            // named exclusion list. Previously this asked "is p one of the
            // types we listed?", which was wrong six times in the same
            // direction. A file class nobody thought of is now scanned by
            // default rather than ignored by default.
            if is_excluded_from_invocation_scan(&p) {
                return None;
            }
            // SCOPE FIX #17: decoded LOSSILY, never skipped. This used to be
            // `read_to_string(..).ok()?`, and `read_to_string` fails on any
            // non-UTF-8 byte — so one Latin-1 `é` in a comment took the whole
            // file out of the scan, silently. A file with `\xff\xfe` on line 1
            // and `node app.js` on line 2 was invisible. An I/O failure is
            // now a panic: a scan target we cannot open IS a guard failure.
            let content = read_scan_text(&root, &p);
            Some((p, content))
        })
        .collect()
}

/// Decode scanned bytes LOSSILY. Non-UTF-8 sequences become U+FFFD, which
/// matches no banned token — but every VALID byte around them is still
/// scanned. `read_to_string` would instead reject the whole file, and a
/// rejected file is a skipped file (SCOPE FIX #17, 2026-09-02).
fn decode_scan_bytes(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Read a scan target as text, lossily. PANICS on an I/O failure: a file the
/// enumeration listed but the guard cannot open is the one case that must
/// never read as green. The previous `let Ok(..) else { continue }` shape at
/// eight sites in this file waved exactly that case through.
fn read_scan_text(root: &Path, path: &str) -> String {
    let bytes = std::fs::read(root.join(path)).unwrap_or_else(|e| {
        panic!(
            "rust_only_guard: cannot read `{path}`: {e}. A scan target that cannot be \
             opened is a guard FAILURE, not a file to skip — an unreadable file is \
             indistinguishable from a clean one only if the guard chooses not to look."
        )
    });
    decode_scan_bytes(&bytes)
}

// ============================ REAL-TREE TESTS ============================

/// (a) NO NEW tracked interpreted-language file — the rust-only forever-guard.
/// Scope widened 2026-08-10 from `.py`-only to every extension in
/// `BANNED_FILE_EXTENSIONS` (see that const for the scope-hole record).
#[test]
fn no_banned_files_outside_allowlist() {
    assert_sorted_unique(TRACKED_BANNED_ALLOWLIST, "TRACKED_BANNED_ALLOWLIST");
    // 2026-08-10 ANTI-VACUITY, in the one shape that fits this test. ZERO tracked
    // interpreted-language files is the CORRECT and desired state here, so a
    // non-empty assert on the RESULT would be backwards. What must be proven
    // instead is that the LOOKUP MECHANISM still works — otherwise a broken
    // `git ls-files` returns nothing and this guard passes for the wrong reason,
    // indistinguishable from success.
    assert!(
        git_ls_files(&["."]).len() > 100,
        "RUST-ONLY GUARD IS BLIND: `git ls-files` returned almost nothing, so an \
         interpreted-language file could exist and go unseen. This guard's PASS \
         would be meaningless."
    );
    // Scope widened from `*.py` to the 9-extension BANNED_FILE_EXTENSIONS by #1738,
    // landed in parallel. Kept verbatim — it is strictly broader than what this
    // test previously covered, and it composes with the assert above rather than
    // competing with it: theirs widens WHAT is looked for, mine proves the looking
    // actually happened.
    //
    // SCOPE FIX #17 (2026-09-02): tracked AND untracked. A new `.go` file that
    // has not been `git add`ed is exactly the change this test exists to
    // refuse, and it was invisible until the commit that made it permanent.
    let tracked_banned = banned_extension_files(&git_ls_files_including_untracked(&["."]));
    let new = py_files_not_in_allowlist(&tracked_banned, TRACKED_BANNED_ALLOWLIST);
    assert!(
        new.is_empty(),
        "RUST-ONLY VIOLATION: new tracked interpreted-language file(s) {new:?}. The rust-only \
         operator directive (2026-07-18) forbids ANY new interpreted-language runtime in this \
         repo, forever. This test (crates/common/tests/rust_only_guard.rs) is the gate: do NOT \
         extend TRACKED_BANNED_ALLOWLIST and do NOT narrow BANNED_FILE_EXTENSIONS — port the \
         logic to Rust instead."
    );
}

/// (b) The shrinking ratchet: every allowlist entry must still be tracked.
/// A deleted interpreted-language file MUST have its entry removed in the SAME PR.
/// Scans the SAME pathspec set as test (a) so the two can never drift apart.
#[test]
fn allowlist_shrinks_monotonically() {
    let tracked_banned = banned_extension_files(&git_ls_files(&["."]));
    let stale = stale_entries(TRACKED_BANNED_ALLOWLIST, &tracked_banned);
    assert!(
        stale.is_empty(),
        "SHRINK THE RATCHET: these TRACKED_BANNED_ALLOWLIST entries point at files no longer \
         tracked: {stale:?}. Whoever deleted them must REMOVE the entries from \
         crates/common/tests/rust_only_guard.rs in the same PR — the allowlist only ever \
         shrinks (rust-only operator directive 2026-07-18)."
    );
}

/// (c) NO NEW the banned interpreter-invocation site in .sh / .yml / .yaml / .tftpl /
/// Makefile / .mcp.json / scripts/git-hooks/* (non-comment lines;
/// file-level allowlist), and the site allowlist shrinks when a file goes
/// the banned interpreter-clean or is deleted.
#[test]
fn no_new_banned_invocations() {
    assert_sorted_unique(INVOCATION_SITE_ALLOWLIST, "INVOCATION_SITE_ALLOWLIST");
    let files = load_invocation_scan_files();
    // 2026-08-10 ANTI-VACUITY. Every assertion in this test checks that the
    // VIOLATION set is empty; nothing checked that the SCANNED set was not. An
    // empty file list — from a narrowed glob, a renamed directory, or a broken
    // `git ls-files` — made both checks trivially true and this guard reported
    // green while enforcing NOTHING. A sibling guard in this repo was found in
    // exactly that state, and its own "proof of non-vacuity" was a tautology.
    // ~160 files match today; 50 leaves 3x headroom and still fails loudly if
    // the scan collapses.
    assert!(
        files.len() > 50,
        "RUST-ONLY GUARD IS BLIND: the invocation scan matched only {} file(s). \
         It is enforcing nothing. Expected >50. Check is_invocation_scan_target() \
         and that `git ls-files` works from the test's working directory.",
        files.len()
    );
    let new = new_invocation_sites(&files, INVOCATION_SITE_ALLOWLIST);
    assert!(
        new.is_empty(),
        "RUST-ONLY VIOLATION: new the banned interpreter invocation site(s) {new:?} (non-comment `the banned interpreter`/\
         `the banned interpreter[0-9]` token). The rust-only operator directive (2026-07-18) forbids new \
         the banned interpreter invocations; this test is the gate. Do NOT extend INVOCATION_SITE_ALLOWLIST."
    );
    let stale = stale_invocation_sites(&files, INVOCATION_SITE_ALLOWLIST);
    assert!(
        stale.is_empty(),
        "SHRINK THE RATCHET: these INVOCATION_SITE_ALLOWLIST entries no longer carry a \
         non-comment the banned interpreter token (file cleaned or deleted): {stale:?}. Remove the entries \
         from crates/common/tests/rust_only_guard.rs in the same PR."
    );
}

/// (d2) NO tracked EXECUTABLE may be excluded from the invocation scan.
///
/// 2026-08-19, found by the COMPILER: `has_interpreter_shebang` — SCOPE FIX #5,
/// described above as "THE STRUCTURAL ONE", the fix that was supposed to stop
/// this guard enumerating extensions forever — had **zero call sites** and was
/// a `dead_code` warning.
///
/// It was not silently broken; it was SUPERSEDED. The same-day inversion of
/// `load_invocation_scan_files` ("scan everything tracked unless excluded")
/// covers extension-less executables by default, which is strictly stronger
/// than asking each file for its shebang. So the enforcement was real and the
/// function was redundant.
///
/// But a dead function whose doc-comment describes live enforcement is exactly
/// the class this repo has recorded twice (`scan_silence` as a "cold-path
/// sweep" with no callers; a "boot HALTS" that could not fire). Deleting it
/// would also throw away the one guarantee the inversion does NOT make: the
/// inversion is only as good as its EXCLUSION list, and nothing stops that
/// list growing to cover a directory that holds an executable.
///
/// So the function gets the job the inversion cannot do — proving the
/// exclusion list never hides something the kernel would execute. Adding
/// `tools/` to `is_excluded_from_invocation_scan` while `tools/deploy` starts
/// `#!/usr/bin/env <interpreter>` fails HERE, and nowhere else.
#[test]
fn every_tracked_executable_is_inside_the_invocation_scan() {
    let root = repo_root();
    let mut hidden: Vec<String> = Vec::new();
    let mut executables = 0_usize;
    // SCOPE FIX #17 (2026-09-02): tracked AND untracked, decoded lossily,
    // never skipped — a binary has no shebang to find, and a Latin-1 script
    // still has one.
    for path in git_ls_files_including_untracked(&["."]) {
        let content = read_scan_text(&root, &path);
        if !has_interpreter_shebang(&path, &content) {
            continue;
        }
        executables += 1;
        if is_excluded_from_invocation_scan(&path) {
            hidden.push(path);
        }
    }
    // Anti-vacuity, the shape this test needs: if NOTHING has a shebang the
    // loop never runs and the emptiness assert below is trivially true. The
    // tree has ~99 shebang files; 20 leaves headroom and still fails loudly
    // if the enumeration collapses.
    assert!(
        executables > 20,
        "RUST-ONLY GUARD IS BLIND: only {executables} tracked file(s) carry a shebang.          Expected >20. `git ls-files` or the read is broken, and this test is          enforcing nothing."
    );
    assert!(
        hidden.is_empty(),
        "RUST-ONLY VIOLATION: tracked executable(s) {hidden:?} carry a `#!` line but are          EXCLUDED from the invocation scan. The kernel will run them and this guard          cannot see what they invoke. Narrow is_excluded_from_invocation_scan() rather          than adding an allowlist entry."
    );
}

/// SCOPE FIX #15 (2026-09-01): every tracked shebang must NAME an allowed
/// runtime — not merely exist.
///
/// The sibling above proves a shebang file is INSIDE the invocation scan.
/// That is necessary and was not sufficient: being scanned buys nothing when
/// the scan cannot read the line. `#!/usr/bin/env node` on an extension-less
/// tracked file cleared every check in this file simultaneously — no banned
/// extension, no python-family token, and `count_node_invocations` skips it
/// because `is_command_position` matches no arm on a prefix starting with
/// `#`. It even SATISFIED the sibling test, because it is in the scan.
///
/// Allowed set is `bash` and `sh` only. All ~99 tracked shebangs are `bash`
/// today, so this closes a latent hole at a hard floor rather than
/// grandfathering anything — there is no allowlist to grow.
#[test]
fn every_tracked_shebang_names_an_allowed_runtime() {
    const ALLOWED_SHEBANG_RUNTIMES: &[&str] = &["bash", "sh"];
    let root = repo_root();
    let mut violations: Vec<String> = Vec::new();
    let mut checked = 0_usize;
    // SCOPE FIX #17 (2026-09-02): tracked AND untracked, decoded lossily.
    for path in git_ls_files_including_untracked(&["."]) {
        let content = read_scan_text(&root, &path);
        let Some(runtime) = shebang_runtime(&path, &content) else {
            continue;
        };
        checked += 1;
        if !ALLOWED_SHEBANG_RUNTIMES.contains(&runtime.as_str()) {
            violations.push(format!("{path}: #! names `{runtime}`"));
        }
    }
    assert!(
        checked > 20,
        "RUST-ONLY GUARD IS BLIND: only {checked} tracked shebang(s) parsed. \
         Expected >20 (the tree has ~99, all bash). Either `git ls-files` or \
         `shebang_runtime` is broken, and this test is enforcing nothing."
    );
    assert!(
        violations.is_empty(),
        "RUST-ONLY VIOLATION: tracked file(s) declare a non-Rust runtime in \
         their shebang: {violations:?}. The kernel runs whatever this line \
         names, so a `#!/usr/bin/env node` script is a live interpreter no \
         matter what the file is called. Allowed: \
         {ALLOWED_SHEBANG_RUNTIMES:?}. Port it to Rust — do NOT widen the \
         allowed set without a fresh dated operator quote in \
         rust-only-forever-lock-2026-07-19.md."
    );
}

/// BITE-PROOF for SCOPE FIX #15's shebang parser.
///
/// The real-tree test above is clean by construction (all 99 shebangs are
/// bash), so it cannot demonstrate that the parser CATCHES anything. These
/// fixtures do, and they pin the `env`/`-S`/flag-skipping behaviour that a
/// naive `split('/').last()` would get wrong.
#[test]
fn shebang_runtime_parser_self_test() {
    for (line, expected) in [
        ("#!/usr/bin/env node\n", Some("node")),
        ("#!/usr/bin/env -S deno run --allow-net\n", Some("deno")),
        ("#!/usr/bin/node\n", Some("node")),
        ("#!/bin/bash\n", Some("bash")),
        ("#!/bin/sh -e\n", Some("sh")),
        ("#!/usr/bin/env bash\n", Some("bash")),
        ("# not a shebang\n", None),
        ("fn main() {}\n", None),
    ] {
        assert_eq!(
            shebang_runtime("tools/probe", line).as_deref(),
            expected,
            "shebang parse of {line:?}"
        );
    }
    // The exact hostile file from the 2026-09-01 hunt: extension-less,
    // tracked, executable, and invisible to every other check here.
    let hostile = "#!/usr/bin/env node\nconst fs=require('fs');\n";
    assert_eq!(
        shebang_runtime("tools/probe", hostile).as_deref(),
        Some("node"),
        "the hostile fixture MUST resolve to node — if this fails, SCOPE FIX \
         #15 has been reverted and the hole is open again"
    );
    assert!(
        !["bash", "sh"].contains(
            &shebang_runtime("tools/probe", hostile)
                .unwrap_or_default()
                .as_str()
        ),
        "and it must NOT be in the allowed set"
    );
}

#[test]
fn test_regression_rust_inner_attributes_are_not_interpreter_headers() {
    // Regression: 2026-11-02 — the first-line fixture gate was incorrectly
    // reported as an executable whose interpreter was `[cfg(test)]`.
    let path = "crates/core/src/websocket/order_update_connection/idle_probe_tests.rs";
    assert!(is_excluded_from_invocation_scan(path));
    for source in [
        "#![cfg(test)]\nfn fixture() {}",
        "#![cfg(unix)]\nfn fixture() {}",
        "#![allow(dead_code)]\nfn fixture() {}",
        "#! [cfg(test)]",
        "#!\r\n[cfg(test)]",
        "#! /* a /* nested */ z */ [cfg(test)]",
        "#!/**/[cfg(test)]",
        "#!/***/[cfg(test)]",
        "#!// ordinary\n[cfg(test)]",
        "#!//// ordinary\n[cfg(test)]",
        "\u{feff}#![cfg(test)]",
    ] {
        assert!(!has_interpreter_shebang(path, source), "{source:?}");
        assert_eq!(shebang_runtime(path, source), None, "{source:?}");
    }
    for whitespace in [
        '\t', '\n', '\u{000b}', '\u{000c}', '\r', ' ', '\u{0085}', '\u{200e}', '\u{200f}',
        '\u{2028}', '\u{2029}',
    ] {
        let source = format!("#!{whitespace}[cfg(test)]");
        assert!(!has_interpreter_shebang(path, &source), "{source:?}");
        assert_eq!(shebang_runtime(path, &source), None, "{source:?}");
    }
}

#[test]
fn test_regression_real_shebangs_remain_visible_when_scripts_are_renamed_rust() {
    // The filename is never enough to exempt a declared interpreter.
    let banned = banned_token();
    for runtime in ["node", "deno", banned.as_str()] {
        for prefix in ["#!/usr/bin/", "#!/usr/bin/env ", "#!/usr/bin/env -S "] {
            let source = format!("{prefix}{runtime}\n#![cfg(test)]\n");
            for path in [
                "crates/app/src/renamed.rs",
                "tools/renamed",
                "scripts/renamed.sh",
            ] {
                assert!(has_interpreter_shebang(path, &source), "{path}: {source:?}");
                assert_eq!(shebang_runtime(path, &source).as_deref(), Some(runtime));
                assert!(!["bash", "sh"].contains(&runtime));
            }
            assert!(is_excluded_from_invocation_scan(
                "crates/app/src/renamed.rs"
            ));
        }
    }
    let bom_script = "\u{feff}#!/usr/bin/env node\n";
    assert!(has_interpreter_shebang("renamed.rs", bom_script));
    assert_eq!(
        shebang_runtime("renamed.rs", bom_script).as_deref(),
        Some("node")
    );
    assert_eq!(
        shebang_runtime("allowed.rs", "#!/bin/bash\n").as_deref(),
        Some("bash")
    );
    for prefix in ["", "\u{feff}"] {
        let inline = format!("{prefix}#!/usr/bin/env -S bash -c \"node app.js\"\n");
        assert_eq!(
            shebang_runtime("tools/wrapper", &inline).as_deref(),
            Some("bash")
        );
        assert_eq!(
            shebang_inline_payload(&inline).as_deref(),
            Some("node app.js")
        );
        assert!(count_node_invocations(&inline) > 0);
    }
}

#[test]
fn test_regression_only_rust_trivia_can_precede_an_attribute_bracket() {
    for source in [
        "#!/// doc\n[cfg(test)]",
        "#!//! doc\n[cfg(test)]",
        "#!/** doc */[cfg(test)]",
        "#!/*! doc */[cfg(test)]",
        "#!/* unterminated [cfg(test)]",
        "#!\u{00a0}[cfg(test)]",
        "#!\u{2003}[cfg(test)]",
        "#!\u{feff}[cfg(test)]",
    ] {
        assert!(has_interpreter_shebang("fixture.rs", source), "{source:?}");
        assert!(
            shebang_runtime("fixture.rs", source).is_some(),
            "{source:?}"
        );
    }
    assert!(has_interpreter_shebang("tools/not-rust", "#![cfg(test)]"));
    assert!(shebang_runtime("tools/not-rust", "#![cfg(test)]").is_some());
    for source in [
        " #[cfg(test)]",
        "#!",
        "\n#!/usr/bin/env node",
        " #!/usr/bin/env node",
    ] {
        if source == "#!" {
            assert!(has_interpreter_shebang("fixture.rs", source));
        } else {
            assert!(!has_interpreter_shebang("fixture.rs", source));
        }
        assert_eq!(shebang_runtime("fixture.rs", source), None);
    }
}

/// (e) NO Rust-side process spawn of a banned interpreter (SCOPE FIX #4).
/// Narrow by design: only the string literal handed to `Command::new` /
/// `.arg` is inspected, so doc-comment prose can never false-positive.
/// Covers `build.rs`, which runs on EVERY build.
#[test]
fn no_rust_spawn_of_banned_interpreter() {
    let root = repo_root();
    let mut violations: Vec<String> = Vec::new();
    // SCOPE FIX #17 (2026-09-02): tracked AND untracked — a new `.rs` that
    // spawns an interpreter is invisible until `git add` otherwise.
    for path in git_ls_files_including_untracked(&["*.rs"]) {
        // These two files name the tokens they ban; scanning them is
        // self-referential. Their own real spawns are `git` only (see
        // `git_ls_files` here and its twin there).
        //
        // The SIBLING was added 2026-09-01 with SCOPE FIX #15, and only
        // because that fix made it necessary: extending the scan to
        // `NODE_FAMILY` matched `Command::new("node")` inside
        // `spawn_scanner_extracts_literals_and_ignores_non_literals`, which is
        // a raw-string FIXTURE that bite-proves that guard's own extractor. A
        // guard cannot prove it detects a thing without writing the thing
        // down.
        //
        // An explicit two-file list, never a `*_guard.rs` glob: a glob would
        // silently exempt every future guard file, which is how an exemption
        // becomes a hole. Adding a third file here is a visible diff and needs
        // the same justification.
        const SELF_REFERENTIAL_GUARDS: &[&str] = &[
            "crates/common/tests/rust_only_guard.rs",
            "crates/common/tests/browser_surface_and_toolchain_guard.rs",
        ];
        if SELF_REFERENTIAL_GUARDS.iter().any(|g| path.ends_with(g)) {
            continue;
        }
        let content = read_scan_text(&root, &path);
        for hit in rust_spawn_violations(&content) {
            violations.push(format!("{path}: spawns `{hit}`"));
        }
    }
    assert!(
        violations.is_empty(),
        "RUST-ONLY VIOLATION: Rust code spawns a banned interpreter: {violations:?}. \
         The rust-only operator directive (2026-07-19) forbids it — port the logic to \
         Rust instead of shelling out to another runtime."
    );
}

// ---- SCOPE FIX (2026-10-12, deep audit RUST-6): Rust that starts a SHELL ----
//
// `no_rust_spawn_of_banned_interpreter` bans the interpreter family, perl and
// the node family, and lets shells through because shells are an allowed
// runtime for the repo's own scripts. That left one way for shell to return
// to the PRODUCT through Rust: `Command::new("sh").arg("-c").arg("…")` passed
// every guard, and `shell_budget_guard.rs` said so in its own header.
//
// This ratchet looks at the same spawn literals (`Command::new("…")`,
// `.arg("…")`, `run_with_timeout("…")`, `.args([…])`, `(&[…])`, `vec![…]`)
// in production Rust only (`crates/*/src/**` and `crates/*/build.rs`, test
// modules included, since the scan cannot tell them apart by path) and fails
// on any literal naming a shell. Integration tests under `crates/*/tests/`
// are out of scope: they run the repo's own `.sh` hooks as test harnesses
// and never ship.
//
// The budget is per file and per count, shrink only. The one row today is the
// dev-only MCP server: `tool_run_doctor` runs `bash scripts/doctor.sh` and a
// test in the same file runs `sh -c`. A count below the pin fails too, so a
// port forces the row down in the same PR.
//
// HONEST LIMIT: a shell named through a variable (`Command::new(prog)`) is not
// seen here; `NON_LITERAL_SPAWN_BUDGET` pins how many such sites exist.
const SHELL_PROGRAMS: &[&str] = &["ash", "bash", "dash", "ksh", "sh", "zsh"];

const RUST_SHELL_SPAWN_BUDGET: &[(&str, usize)] = &[("crates/tickvault-logs-mcp/src/tools.rs", 2)];

/// True when a spawn literal names a shell: the bare name (`"sh"`) or a path
/// ending in one (`"/bin/bash"`, `"/usr/bin/env"` is NOT a shell).
fn spawn_literal_is_shell(lit: &str) -> bool {
    let trimmed = lit.trim();
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    SHELL_PROGRAMS.contains(&base)
}

/// Drops whitespace that directly follows `(` or `[` outside string literals.
///
/// rustfmt breaks a long call as `run_with_timeout(\n    "bash", …)`, and the
/// spawn markers (`run_with_timeout("`, `Command::new("`, `.arg("`) need the
/// quote right after the paren. Without this the MCP doctor's own `"bash"`
/// spawn was invisible to the marker scan (found writing RUST-6).
fn collapse_ws_after_open(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut skip_ws = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if skip_ws && ch.is_whitespace() {
            i += 1;
            continue;
        }
        skip_ws = ch == '(' || ch == '[';
        // A char literal ('"', b'"', '\'', '\u{22}') is copied whole, so a
        // quote character inside it never opens a string.
        if ch == '\'' {
            let end = if chars.get(i + 1) == Some(&'\\') {
                (i + 2..chars.len().min(i + 12)).find(|&j| chars[j] == '\'')
            } else if chars.get(i + 2) == Some(&'\'') {
                Some(i + 2)
            } else {
                None // a lifetime or a label
            };
            if let Some(end) = end {
                out.extend(&chars[i..=end]);
                i = end + 1;
                continue;
            }
        }
        // A raw string (r"..", r#".."#, br#".."#) is copied whole up to its
        // own closing quote and hashes; backslashes inside it escape nothing.
        let ident_before = i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');
        if (ch == 'r' && !ident_before)
            || (ch == 'b' && !ident_before && chars.get(i + 1) == Some(&'r'))
        {
            let r_at = if ch == 'b' { i + 1 } else { i };
            let mut j = r_at + 1;
            while chars.get(j) == Some(&'#') {
                j += 1;
            }
            if chars.get(j) == Some(&'"') {
                let hashes = j - r_at - 1;
                let mut k = j + 1;
                let close = loop {
                    if k >= chars.len() {
                        break chars.len();
                    }
                    if chars[k] == '"' && (1..=hashes).all(|h| chars.get(k + h) == Some(&'#')) {
                        break (k + hashes + 1).min(chars.len());
                    }
                    k += 1;
                };
                out.extend(&chars[i..close]);
                i = close;
                continue;
            }
        }
        if ch == '"' {
            in_string = true;
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Shell-naming spawn literals in one Rust source, comments stripped first so
/// prose such as ``/// runs `Command::new("sh")` `` is never counted.
fn rust_shell_spawn_count(content: &str) -> usize {
    extract_spawn_literals(&collapse_ws_after_open(&strip_rs_comments(content)))
        .iter()
        .filter(|lit| spawn_literal_is_shell(lit))
        .count()
}

fn is_production_rust_path(path: &str) -> bool {
    if !has_suffix_ci(path, ".rs") {
        return false;
    }
    if path == "build.rs" || path.ends_with("/build.rs") {
        return !path.contains("/tests/");
    }
    (path.starts_with("crates/") || path.starts_with("scripts/dep-freshness/"))
        && path.contains("/src/")
}

#[test]
fn rust_shell_spawns_are_allowlisted() {
    assert_sorted_unique(
        &RUST_SHELL_SPAWN_BUDGET
            .iter()
            .map(|(p, _)| *p)
            .collect::<Vec<_>>(),
        "RUST_SHELL_SPAWN_BUDGET",
    );
    let root = repo_root();
    let mut measured: Vec<(String, usize)> = Vec::new();
    let mut scanned = 0_usize;
    for path in git_ls_files_including_untracked(&["*.rs"]) {
        if !is_production_rust_path(&path) {
            continue;
        }
        scanned += 1;
        let n = rust_shell_spawn_count(&read_scan_text(&root, &path));
        if n > 0 {
            measured.push((path, n));
        }
    }
    // Anti-vacuity: the workspace has hundreds of production sources.
    assert!(
        scanned > 200,
        "only {scanned} production Rust files scanned; the path filter is broken"
    );
    let (over, under) = github_script_budget_drift(&measured, RUST_SHELL_SPAWN_BUDGET);
    assert!(
        over.is_empty(),
        "RUST-ONLY VIOLATION: Rust code starts a shell {over:?} (path, actual, budget). \
         Shell must not come back into the product through `Command::new(\"sh\")`. \
         Do the work in Rust; do NOT raise RUST_SHELL_SPAWN_BUDGET."
    );
    assert!(
        under.is_empty(),
        "SHRINK THE RATCHET: these files start FEWER shells than budgeted {under:?} \
         (path, actual, budget). Lower (or remove) the RUST_SHELL_SPAWN_BUDGET row in \
         the same PR."
    );
    let stale: Vec<&str> = RUST_SHELL_SPAWN_BUDGET
        .iter()
        .map(|(p, _)| *p)
        .filter(|p| !measured.iter().any(|(m, _)| m == p))
        .collect();
    assert!(
        stale.is_empty(),
        "STALE RUST_SHELL_SPAWN_BUDGET row(s) {stale:?}: the file no longer starts a \
         shell (or is gone). Remove the row in the same PR."
    );
}

#[test]
fn rust_shell_spawn_detector_bites() {
    for (src, want) in [
        ("let _ = Command::new(\"bash\").arg(\"x.sh\");", 1),
        ("Command::new(\"/bin/sh\").arg(\"-c\").arg(\"echo hi\");", 1),
        ("Command::new(\"env\").arg(\"sh\");", 1),
        ("Command::new(\"env\").args([\"zsh\", \"-c\", \"x\"]);", 1),
        ("run_with_timeout(\"dash\", &[], p, d);", 1),
        (
            "run_with_timeout(\n        \"bash\",\n        &[x], p, d);",
            1,
        ),
        ("Command::new(\n    \"sh\",\n);", 1),
        ("Command::new::<&str>(\"sh\");", 1),
        ("Command::new\n    (\"bash\");", 1),
        ("Command::new(r#\"bash\"#);", 1),
        ("let s = \"( \\\"bash\\\" )\";", 0),
        ("let v = vec![\"/usr/bin/bash\", \"-c\"];", 1),
        // A quote inside a char literal or a raw string must not flip the
        // string state for the rest of the file.
        ("let q = '\"';\nCommand::new(\n    \"sh\",\n);", 1),
        ("let q = b'\"';\nCommand::new(\n    \"sh\",\n);", 1),
        ("let q = '\\\"';\nCommand::new(\n    \"sh\",\n);", 1),
        ("let r = r#\"a \" b\"#;\nCommand::new(\n    \"sh\",\n);", 1),
        ("fn f<'a>(x: &'a str) {}\nCommand::new(\n    \"sh\",\n);", 1),
        // Not shells: benign programs, a shell word inside a payload, prose.
        ("Command::new(\"git\").args([\"ls-files\"]);", 0),
        ("Command::new(\"docker\").arg(\"shell-out\");", 0),
        ("Command::new(\"/usr/bin/env\").arg(\"git\");", 0),
        ("/// spawns `Command::new(\"sh\")` in an example", 0),
        ("// Command::new(\"bash\")", 0),
    ] {
        assert_eq!(
            rust_shell_spawn_count(src),
            want,
            "shell spawn detector wrong on: {src}"
        );
    }
    assert!(is_production_rust_path("crates/app/src/main.rs"));
    assert!(is_production_rust_path("crates/common/build.rs"));
    assert!(is_production_rust_path("build.rs"));
    assert!(is_production_rust_path("scripts/dep-freshness/src/main.rs"));
    assert!(is_production_rust_path("scripts/dep-freshness/build.rs"));
    assert!(!is_production_rust_path("crates/app/tests/x_guard.rs"));
    assert!(!is_production_rust_path("scripts/dep-freshness/tests/t.rs"));
}

/// (f) The inline-JavaScript shrinking ratchet (SCOPE FIX #5).
/// `actions/github-script` runs an interpreted program inside a `.yml`, which
/// neither the filename ban nor `banned_tokens()` can see. Budget may only
/// shrink: a count over budget is a NEW usage; a count under it means a block
/// was ported and the budget must be decremented in the SAME PR.
#[test]
fn github_script_usage_only_shrinks() {
    assert_sorted_unique(
        &GITHUB_SCRIPT_BUDGET
            .iter()
            .map(|(p, _)| *p)
            .collect::<Vec<_>>(),
        "GITHUB_SCRIPT_BUDGET",
    );
    let root = repo_root();
    let mut counted: Vec<(String, usize)> = Vec::new();
    for path in git_ls_files_including_untracked(&["."])
        .into_iter()
        .filter(|p| is_ci_yaml_path(p))
    {
        let content = read_scan_text(&root, &path);
        let uses = count_github_script_uses(&content);
        let blocks = count_inline_script_blocks(&content);
        // A `script:` block without its `uses:` line (or vice versa) is still
        // interpreted-language surface — take the larger, never the smaller.
        counted.push((path, uses.max(blocks)));
    }
    let (over, under) = github_script_budget_drift(&counted, GITHUB_SCRIPT_BUDGET);
    assert!(
        over.is_empty(),
        "RUST-ONLY VIOLATION: new inline-JavaScript (`actions/github-script`) usage \
         {over:?} (path, actual, budget). Inline `script:` blocks are an interpreted \
         runtime the rust-only directive (2026-07-19) forbids adding to. Use the `gh` \
         CLI in a `run:` step instead — see the ported steps in fuzz.yml / \
         chaos-nightly.yml / full-test-nightly.yml. Do NOT raise GITHUB_SCRIPT_BUDGET."
    );
    assert!(
        under.is_empty(),
        "SHRINK THE RATCHET: these files now carry FEWER inline-JavaScript blocks than \
         budgeted {under:?} (path, actual, budget). Whoever ported them must LOWER the \
         entry in GITHUB_SCRIPT_BUDGET (crates/common/tests/rust_only_guard.rs) in the \
         same PR — the budget only ever shrinks."
    );
}

/// (g3) The NODE-family runtimes only shrink (2026-08-15).
///
/// Closes the last OPEN item the rust-only lock recorded as needing a ruling.
/// The ruling it encodes: dev-session tooling that never reaches the box may
/// keep its existing invocations, pinned so they cannot grow; a NEW one
/// anywhere fails the build.
#[test]
fn node_family_invocations_only_shrink() {
    assert_sorted_unique(
        &NODE_RUNTIME_BUDGET
            .iter()
            .map(|(p, _)| *p)
            .collect::<Vec<_>>(),
        "NODE_RUNTIME_BUDGET",
    );
    let mut counted: Vec<(String, usize)> = Vec::new();
    // The SAME file set `no_new_banned_invocations` scans — so the node budget
    // inherits every scope fix that set has accumulated (shebang detection,
    // make's other names, cargo config, executable manifests) instead of
    // growing its own list to drift out of sync.
    for (path, content) in load_invocation_scan_files() {
        let n = count_node_invocations(&content);
        if n > 0 || NODE_RUNTIME_BUDGET.iter().any(|(p, _)| *p == path) {
            counted.push((path, n));
        }
    }
    let (over, under) = github_script_budget_drift(&counted, NODE_RUNTIME_BUDGET);
    assert!(
        over.is_empty(),
        "RUST-ONLY VIOLATION: new node-family invocation {over:?} (path, actual, budget). \
         The runtime is Rust-only (operator directive 2026-07-19). The ONLY tolerated \
         node-family invocations are the dev-session MCP entries in `.mcp.json`, which \
         never reach the box. If you need a tool, write it in Rust or call a real binary \
         — do NOT raise NODE_RUNTIME_BUDGET."
    );
    assert!(
        under.is_empty(),
        "SHRINK THE RATCHET: fewer node-family invocations than budgeted {under:?} \
         (path, actual, budget). Lower the entry in NODE_RUNTIME_BUDGET in the same PR — \
         the budget only ever shrinks."
    );
}

/// (g) The CI clippy gate stays ARMED (2026-08-11).
///
/// `ci.yml`'s clippy step ran WITHOUT `-D warnings` for months, justified by a
/// comment about "~24 pre-existing lib warnings scheduled for a follow-up
/// cleanup pass". That cleanup landed, but nobody re-armed the gate, so the
/// lint job could not fail — a stale comment was the only thing holding a
/// merge-blocking gate open. Measured before arming: `cargo clippy --workspace
/// --no-deps -- -D warnings` exits 0.
///
/// HONEST SCOPE: this pins the FLAG, not the lint result — CI itself is what
/// actually runs clippy.
///
/// Plan item 12b: the 2026-10-30 five-crate checkpoint was expanded on
/// 2026-10-31 to EVERY target of EVERY workspace crate. This test fails if
/// the step loses `--all-targets`, `--workspace` or `-D warnings`; the
/// separately checked crate floor includes app, core and trading.
#[test]
fn ci_clippy_gate_stays_armed() {
    let ci = std::fs::read_to_string(repo_root().join(".github/workflows/ci.yml"))
        .expect("rust_only_guard: cannot read .github/workflows/ci.yml");
    let armed = ci
        .lines()
        .filter(|l| !is_comment_line(l))
        .filter(|l| l.contains("cargo clippy") && l.contains("--workspace"))
        .collect::<Vec<_>>();
    assert!(
        !armed.is_empty(),
        "ci.yml no longer has a `cargo clippy --workspace` step — the lint gate \
         vanished entirely. Restore it WITH `-D warnings`."
    );
    for step in &armed {
        assert!(
            step.contains("-D warnings"),
            "CI LINT GATE DISARMED: the ci.yml clippy step `{}` dropped `-D warnings`, \
             so clippy findings can no longer fail Build & Verify (a needed job of All \
             Green). It was armed on 2026-08-11 after the pre-existing-warning cleanup \
             landed and `cargo clippy --workspace --no-deps -- -D warnings` measured \
             clean. Re-arm it, or land a dated operator note first.",
            step.trim()
        );
    }

    let all_targets = ci
        .lines()
        .filter(|l| !is_comment_line(l))
        .filter(|l| l.contains("cargo clippy") && l.contains("--all-targets"))
        .collect::<Vec<_>>();
    assert!(
        !all_targets.is_empty(),
        "CI TEST-TARGET LINT GATE REMOVED: ci.yml has no `cargo clippy ... \
         --all-targets` step, so clippy findings in tests and benches can no \
         longer fail Build & Verify. It was armed on 2026-10-30 (plan item 12b) \
         after the clean crates measured zero findings. Restore it."
    );
    for step in &all_targets {
        assert!(
            step.contains("--workspace") && step.contains("-D warnings"),
            "CI TEST-TARGET LINT GATE DISARMED: `{}` dropped `--workspace` or `-D warnings`.",
            step.trim()
        );
    }
    // The floor expanded on 2026-10-31, written out here so that dropping a crate
    // takes a second, visible edit in this test and not only in the list.
    for armed in [
        "tickvault-common",
        "tickvault-storage",
        "tickvault-api",
        "tickvault-aws-lambdas",
        "tickvault-logs-mcp",
        "tickvault-app",
        "tickvault-core",
        "tickvault-trading",
    ] {
        assert!(
            CLIPPY_ALL_TARGETS_CRATES.contains(&armed),
            "CI TEST-TARGET LINT GATE NARROWED: `{armed}` is in the 2026-10-31 floor \
             and left CLIPPY_ALL_TARGETS_CRATES. The list may only grow."
        );
    }
    // 2026-10-30 (12b review): a clippy step can also be switched off without
    // touching the flags: `|| true`, a later `-A warnings`, or
    // `continue-on-error` on the step. Refuse all three on every clippy step.
    let lines: Vec<&str> = ci.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        if is_comment_line(line) || !line.contains("cargo clippy") {
            continue;
        }
        assert!(
            !line.contains("||") && !line.contains(" -A ") && !line.contains("--cap-lints"),
            "CI LINT GATE DISARMED: `{}` can no longer fail the job \
             (`||`, `-A` or `--cap-lints` on the line).",
            line.trim()
        );
        let start = (0..=i)
            .rev()
            .find(|&j| lines[j].trim_start().starts_with("- name:"))
            .unwrap_or(i);
        let step_indent = lines[start].len() - lines[start].trim_start().len();
        let end = (i + 1..lines.len())
            .find(|&j| {
                let t = lines[j].trim_start();
                !t.is_empty() && (lines[j].len() - t.len()) <= step_indent
            })
            .unwrap_or(lines.len());
        let soft = lines[start..end]
            .iter()
            .filter(|l| !is_comment_line(l))
            .any(|l| l.contains("continue-on-error"));
        assert!(
            !soft,
            "CI LINT GATE DISARMED: the step running `{}` sets continue-on-error, so a \
             clippy failure no longer fails Build & Verify.",
            line.trim()
        );
    }
}

/// Every workspace crate is linted with `--all-targets -D warnings` in CI.
/// Expanded from five to eight on 2026-10-31; the floor may only grow.
const CLIPPY_ALL_TARGETS_CRATES: &[&str] = &[
    "tickvault-common",
    "tickvault-storage",
    "tickvault-api",
    "tickvault-aws-lambdas",
    "tickvault-logs-mcp",
    "tickvault-app",
    "tickvault-core",
    "tickvault-trading",
];

#[test]
fn clippy_all_targets_covers_every_workspace_member() {
    // Ask Cargo to resolve member globs/exclusions instead of maintaining a
    // second manifest parser. No dependencies are fetched or compiled here.
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--locked",
            "--offline",
            "--no-deps",
            "--format-version",
            "1",
        ])
        .current_dir(repo_root())
        .output()
        .expect("inspect Cargo workspace members");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let workspace: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse Cargo workspace metadata");
    let members = workspace["workspace_members"]
        .as_array()
        .expect("workspace member ids");
    let mut packages: Vec<&str> = workspace["packages"]
        .as_array()
        .expect("workspace package metadata")
        .iter()
        .filter(|package| members.contains(&package["id"]))
        .map(|package| package["name"].as_str().expect("package name"))
        .collect();
    let mut linted: Vec<&str> = CLIPPY_ALL_TARGETS_CRATES.to_vec();
    packages.sort_unstable();
    linted.sort_unstable();
    assert_eq!(
        packages, linted,
        "every workspace member must enter the all-targets lint gate"
    );
}

/// 2026-08-10. The rust-only lock claims a "HARD ZERO floor" for both allowlists.
/// Until this test, that floor was enforced by REVIEWER DISCIPLINE ONLY: a PR could
/// re-add a banned file together with its own allowlist entry and stay green, because
/// every other assertion here only compares the tree against the allowlist. This makes
/// the floor mechanical — re-growing either list now fails the build.
#[test]
fn allowlists_are_pinned_at_zero() {
    assert!(
        TRACKED_BANNED_ALLOWLIST.is_empty(),
        "TRACKED_BANNED_ALLOWLIST must stay EMPTY (hard-zero floor, rust-only \
         directive 2026-07-31). It currently has {} entr(y/ies): {:?}. Port the \
         logic to Rust instead of allowlisting it.",
        TRACKED_BANNED_ALLOWLIST.len(),
        TRACKED_BANNED_ALLOWLIST
    );
    assert!(
        INVOCATION_SITE_ALLOWLIST.is_empty(),
        "INVOCATION_SITE_ALLOWLIST must stay EMPTY (hard-zero floor). It currently \
         has {} entr(y/ies): {:?}.",
        INVOCATION_SITE_ALLOWLIST.len(),
        INVOCATION_SITE_ALLOWLIST
    );
}

// ============================ SELF-TESTS (fixtures) ============================

/// (d) The scanner detects a synthetic NEW .py / stale entry / new site —
/// proving the guard is non-vacuous (injected-list pure-fn design).
/// The inversion must keep scanning everything the ENUMERATION ever listed.
///
/// This replays the historical inclusion set against the new exclusion
/// predicate. If someone later widens the exclusions — "`.toml` is all config,
/// let's skip it" — this fails, because every one of those types was added to
/// the old list only after a real blind spot was found in it.
///
/// It also pins the classes that were blind at each of the six holes, so a
/// regression to any individual past failure is caught by name.
#[test]
fn inversion_still_scans_everything_the_enumeration_ever_listed() {
    for path in [
        // the original enumerated set
        "scripts/x.sh",
        ".github/workflows/x.yml",
        "deploy/x.yaml",
        "deploy/aws/terraform/user-data.sh.tftpl",
        "deploy/aws/terraform/main.tf",
        "Makefile",
        "GNUmakefile",
        "makefile",
        "build/x.mk",
        "Cargo.toml",
        ".cargo/config.toml",
        "deploy/x.conf",
        "deploy/systemd/tickvault.service",
        "deploy/systemd/tickvault.timer",
        "scripts/tv-tunnel/com.tickvault.tunnel.plist",
        "x.json",
        "x.xml",
        // the six holes, by the exact path class each was found in
        ".config/nextest.toml", // #5, bite-proven
        ".githooks/pre-commit", // #6, bite-proven
        // classes NEVER enumerated — the whole point of inverting
        "Justfile",
        "Taskfile.yml",
        ".envrc",
        ".tool-versions",
        "lefthook.yml",
        ".pre-commit-config.yaml",
        "tools/deploy", // extension-less executable
        "quality/x.toml",
        "deploy/schema.sql",
    ] {
        assert!(
            !is_excluded_from_invocation_scan(path),
            "`{path}` must be SCANNED. Excluding it re-opens the \
             decide-by-filename failure that has now been wrong six times."
        );
    }
}

/// The exclusions are deliberate and must stay small. Each entry here is
/// justified in `is_excluded_from_invocation_scan`'s docblock; this pins that
/// the set has not silently grown.
#[test]
fn only_the_justified_classes_are_excluded() {
    for path in [
        "docs/anything.md",
        "crates/common/src/lib.rs",
        "Cargo.lock",
        "assets/logo.png",
    ] {
        assert!(
            is_excluded_from_invocation_scan(path),
            "`{path}` is a justified exclusion and must stay excluded"
        );
    }
    // And the inverse: a `.md`-LOOKING path that is not prose must not slip
    // through on a suffix match alone.
    assert!(
        !is_excluded_from_invocation_scan("scripts/build.md.sh"),
        "suffix matching must not be fooled by a compound name"
    );
}

#[test]
fn guard_self_test() {
    // New .py detection.
    let tracked = vec![
        "deploy/aws/lambda/claude-triage/handler.py".to_string(),
        "scripts/evil_new_script.py".to_string(),
    ];
    let allow = ["deploy/aws/lambda/claude-triage/handler.py"];
    assert_eq!(
        py_files_not_in_allowlist(&tracked, &allow),
        vec!["scripts/evil_new_script.py".to_string()],
        "self-test: a new .py outside the allowlist must be detected"
    );

    // Stale-entry (shrink) detection.
    let tracked = vec!["scripts/kept.py".to_string()];
    let allow = ["scripts/deleted.py", "scripts/kept.py"];
    assert_eq!(
        stale_entries(&allow, &tracked),
        vec!["scripts/deleted.py".to_string()],
        "self-test: a ghost allowlist entry must be detected"
    );

    // Scan-target scoping: .py and .md are OUT; sh/yml/Makefile/.mcp.json in.
    assert!(is_invocation_scan_target("scripts/foo.sh"));
    assert!(is_invocation_scan_target(".github/workflows/ci.yml"));
    assert!(is_invocation_scan_target("deploy/aws/prometheus.yaml"));
    assert!(is_invocation_scan_target(
        "deploy/aws/terraform/user-data.sh.tftpl"
    ));
    assert!(is_invocation_scan_target("Makefile"));
    assert!(is_invocation_scan_target("sub/dir/Makefile"));
    assert!(is_invocation_scan_target(".mcp.json"));
    // Extension-less git-hook bash scripts are IN scope (fix 2, 2026-07-18).
    assert!(is_invocation_scan_target("scripts/git-hooks/pre-push"));
    assert!(is_invocation_scan_target("scripts/git-hooks/pre-commit"));
    assert!(is_invocation_scan_target("scripts/git-hooks/commit-msg"));
    assert!(!is_invocation_scan_target("scripts/foo.py"));
    assert!(!is_invocation_scan_target("docs/runbooks/foo.md"));
    assert!(!is_invocation_scan_target("crates/common/src/lib.rs"));

    // SCOPE FIX #7 (2026-08-14) — make's OTHER names. `GNUmakefile` and
    // `makefile` are searched by GNU make BEFORE `Makefile`, so either one
    // SHADOWS the scanned file entirely. Neither carries a shebang, so the
    // first-line fallback cannot rescue them.
    assert!(is_invocation_scan_target("GNUmakefile"));
    assert!(is_invocation_scan_target("makefile"));
    assert!(is_invocation_scan_target("sub/dir/GNUmakefile"));
    assert!(is_invocation_scan_target("build/rules.mk"));
    assert!(is_invocation_scan_target("prod.Dockerfile"));
    assert!(is_invocation_scan_target(
        ".claude/settings.local.json.example"
    ));
    assert!(is_invocation_scan_target(
        ".claude/settings.local.json.template"
    ));
    // A file merely CONTAINING the word must still be out of scope, or the
    // widening becomes a false-positive engine.
    assert!(!is_invocation_scan_target(
        "docs/how-to-write-a-Makefile.md"
    ));

    // SCOPE FIX #6 (2026-08-14) — `.args([…])`. The old marker set was
    // `Command::new("` and `.arg("`; the PLURAL form contains NEITHER (an `s`
    // sits between `arg` and the paren), so a fully-literal
    // `Command::new("env").args(["<interpreter>", "-c", …])` passed GREEN with
    // only the benign `"env"` ever extracted. `.args([…])` is already the
    // dominant form in this workspace, including in `build.rs`.
    let t = banned_token();
    let plural = format!(r#"Command::new("env").args(["{t}3", "-c", "print(1)"]);"#);
    let hits = extract_spawn_literals(&plural);
    assert!(
        hits.iter().any(|h| h == &format!("{t}3")),
        "self-test: the plural .args([..]) payload must be extracted, got {hits:?}"
    );
    assert!(
        !rust_spawn_violations(&plural).is_empty(),
        "self-test: a banned interpreter inside .args([..]) must be a violation"
    );
    // The group is bounded at its closing bracket, so a later unrelated literal
    // on a following line is never attributed to this spawn.
    let bounded = format!(r#"c.args(["git", "log"]);{}let s = "{t}3";"#, '\n');
    assert!(
        rust_spawn_violations(&bounded).is_empty(),
        "self-test: extraction must stop at ']' and not swallow later literals"
    );

    // SCOPE FIX #9 — node-family COMMAND POSITION, both directions.
    //
    // The false-negative half: these are real invocations and must count.
    for invocation in [
        r#"    "command": "npx","#,
        "npx -y @scope/pkg",
        "cat x | node -e 'x'",
        "make build && yarn install",
        "$(npm bin)/tool",
        "deno run mod.ts; echo done",
    ] {
        assert_eq!(
            count_node_invocations(invocation),
            1,
            "self-test: `{invocation}` is a node-family INVOCATION and must be counted"
        );
    }

    // The false-POSITIVE half, which is why this scans command position at all.
    // `scripts/aws-autopilot.sh` says "SSM managed node" three times; a plain
    // word-boundary token scan would flag all three, and a guard whose first
    // act is three false positives teaches the reader to allowlist it.
    for prose in [
        "  # 3. SSM managed node online?",
        "  note_ok \"SSM managed node Online\"",
        "  note_issue \"SSM managed node not Online (ping=$PING)\"",
        "echo \"the node is healthy\"",
        "nodejs_helper --run",
        "kubectl get managed-node",
    ] {
        assert_eq!(
            count_node_invocations(prose),
            0,
            "self-test: `{prose}` MENTIONS a node-family word without invoking one — \
             counting it would make this guard a false-positive engine"
        );
    }

    // SCOPE FIX #10 (2026-08-21) — the six forms the SUFFIX LIST could not see.
    //
    // `is_command_position` used to ask whether the prefix ENDED WITH one of
    // nine strings. Every form below ends with none of them, so eleven runtimes
    // whose only detector this is were invisible in the DOMINANT CI form, the
    // Dockerfile form, and the systemd form simultaneously. Each was verified
    // to count 0 before the parser replaced the list, and 1 after.
    for invocation in [
        "        run: npx -y @scope/pkg",
        "        run: node build.js",
        "      - run: npm ci",
        "RUN npm ci",
        "CMD node server.js",
        "ExecStart=/usr/bin/node /opt/app.js",
        "sudo npm install -g pkg",
        "exec node app.js",
        "env node app.js",
        "  command: yarn start",
    ] {
        assert_eq!(
            count_node_invocations(invocation),
            1,
            "self-test: `{invocation}` is a node-family INVOCATION in command \
             position and must be counted — this is the class the old suffix \
             list missed for eleven runtimes at once"
        );
    }

    // The false-POSITIVE half of the SAME fix. Widening command position is
    // exactly how a guard starts reporting sentences, and a guard whose first
    // act is a false positive teaches the reader to allowlist it. `echo` is
    // deliberately not a command introducer for this reason.
    for prose in [
        "echo \"SSM managed node online\"",
        "  printf 'the node is healthy'",
        "# ExecStart would run node here",
        "  description: the node pool scales",
        "  see https://example.com/node/docs",
        "let x = deno_ish_variable;",
        // `node_modules` is not `node`: the whole-word check must reject a
        // path that merely CONTAINS the runtime name. This fixture started
        // life on the must-count list by mistake, and the guard was right.
        "./node_modules/.bin/tool",
    ] {
        assert_eq!(
            count_node_invocations(prose),
            0,
            "self-test: `{prose}` MENTIONS a node-family word without invoking \
             one — the parser must not widen into prose"
        );
    }

    // SCOPE FIX #16 (2026-09-01) — holes TEN, ELEVEN and TWELVE.
    //
    // Every form below counted 0 before this fix. The argv-array shapes are
    // the sharpest: `.mcp.json` in this very repo uses one, so the file that
    // motivated the node-family ban was itself written in a shape the ban
    // could not read.
    for invocation in [
        // TEN — argv arrays. No shell separator anywhere on the line.
        r#"    "args": ["node", "app.js"],"#,
        r#"  command = ["node", "server.js"]"#,
        "  command: [node, server.js]",
        r#"    "args": ["sh", "-c", "node app.js"],"#,
        // ELEVEN — a BARE YAML sequence item. The quoted form was caught;
        // the unquoted one, which is the commoner style, was not.
        "  - node",
        "      - npx",
        // TWELVE — make recipe prefixes and more wrapper binaries.
        "\t@node build.js",
        "\t-node optional.js",
        "\t@-npm run build",
        "watch node status.js",
        "setsid node daemon.js",
        "stdbuf -oL node stream.js",
        "nice -n 10 node batch.js",
        "find . -type f -exec node {} ;",
    ] {
        assert_eq!(
            count_node_invocations(invocation),
            1,
            "self-test: `{invocation}` is a node-family INVOCATION and must be \
             counted — SCOPE FIX #16 (holes 10/11/12)"
        );
    }

    // The false-POSITIVE half of SCOPE FIX #16, and the reason `,` is a
    // separator ONLY inside a bracketed list. Every line below contains a
    // comma or a dash next to a node-family word in ORDINARY PROSE; a general
    // comma separator would fail the build on all of them.
    for prose in [
        "  \"description\": \"restarts the box, node counts stay flat\",",
        "  # after the reboot, node registration is checked",
        "  summary: on failure, npm cache is cleared by hand",
        "echo \"drained, node left the pool\"",
        "  # the managed-node fleet, node by node, is drained",
        "  see docs/architecture, node roles are listed there",
    ] {
        assert_eq!(
            count_node_invocations(prose),
            0,
            "self-test: `{prose}` is PROSE containing a comma — a general comma \
             separator would put the runtime word in command position and fail \
             the build on a sentence. The bracket requirement is what keeps \
             this guard's false-positive rate at zero."
        );
    }

    // Token boundaries.
    let t = banned_token();
    assert!(line_has_banned_token(&format!("{t}3 scripts/foo.rs")));
    assert!(line_has_banned_token(&format!("\t{t} -m json.tool")));
    assert!(line_has_banned_token(&format!("exec /usr/bin/{t}3.11 x")));
    assert!(line_has_banned_token(&format!("\"command\": \"{t}3\",")));
    // Digit-suffix widening (fix 1, 2026-07-18): any single digit suffix matches.
    assert!(line_has_banned_token(&format!("{t}2 legacy/x.rs")));
    assert!(line_has_banned_token(&format!("/usr/bin/{t}2.7 y")));
    assert!(line_has_banned_token(&format!("{t}9 z")));
    assert!(
        !line_has_banned_token(&format!("my{t}3 x")),
        "prefix-joined must not match"
    );
    assert!(
        !line_has_banned_token(&format!("{t}ic naming")),
        "suffix-joined must not match"
    );
    assert!(
        !line_has_banned_token("apt install the banned interpreter-pip"),
        "pkg-name suffix `-` excluded"
    );
    assert!(
        !line_has_banned_token("server.the banned interpreter x"),
        "dot-joined prefix excluded"
    );

    // Comment-awareness (line-level).
    assert!(is_comment_line(&format!("  # {t} old note")));
    assert!(!is_comment_line(&format!("run {t}  # trailing note")));
    let commented_only = format!("# {t} was here\n  # {t} legacy\necho rust only\n");
    assert!(!content_has_banned_invocation(&commented_only));
    let live = format!("# header\n{t} scripts/x.rs\n");
    assert!(content_has_banned_invocation(&live));

    // Shebang rule (MED fix, 2026-07-18): `#!` is interpreter selection,
    // NOT a comment — a banned-interpreter shebang alone must be a hit.
    assert!(
        !is_comment_line(&format!("#!/usr/bin/env {t}")),
        "a shebang line must not be treated as a comment"
    );
    assert!(
        content_has_banned_invocation(&format!("#!/usr/bin/env {t}\nimport os\n")),
        "a banned-interpreter shebang must be detected as an invocation"
    );
    assert!(
        !content_has_banned_invocation("#!/bin/bash\necho ok\n"),
        "a bash shebang must not false-positive"
    );
    assert!(
        !content_has_banned_invocation(&format!(
            "#!/usr/bin/env bash\necho ok\n# {t} in a comment\n"
        )),
        "ordinary `#` comment skipping must be unchanged by the shebang rule"
    );

    // NUL-parse fixtures (LOW fix, 2026-07-18): the pure `git ls-files -z`
    // stdout parse. Normal NUL-joined input parses + sorts.
    assert_eq!(
        parse_nul_delimited_paths(b"b.sh\0a.sh"),
        vec!["a.sh".to_string(), "b.sh".to_string()],
        "NUL-joined input must parse and sort"
    );
    // Trailing NUL (git's actual output shape) yields NO empty entry.
    assert_eq!(
        parse_nul_delimited_paths(b"only.sh\0"),
        vec!["only.sh".to_string()],
        "trailing NUL must not produce an empty entry"
    );
    // A C-quoted (`"`-leading) entry breaks the -z contract and must PANIC.
    assert!(
        std::panic::catch_unwind(|| parse_nul_delimited_paths(b"\"mangled\\303\\244.sh\"\0"))
            .is_err(),
        "a C-quoted path must panic loudly, never be scanned"
    );

    // ---- SCOPE FIX #3: executable-manifest classes are in scope (2026-08-11).
    assert!(is_invocation_scan_target(
        "deploy/systemd/tickvault.service"
    ));
    assert!(is_invocation_scan_target(
        "scripts/tv-tunnel/com.tickvault.tunnel.plist"
    ));
    assert!(is_invocation_scan_target(".run/Run tickvault.run.xml"));
    assert!(is_invocation_scan_target(
        "deploy/docker/alloy/alloy-config.alloy"
    ));
    // `.claude/settings.json` carries hook COMMAND lines and was previously
    // unscanned — only the exact path `.mcp.json` matched.
    assert!(is_invocation_scan_target(".claude/settings.json"));
    assert!(is_invocation_scan_target(".mcp.json"));

    // ---- SCOPE FIX #4: Rust spawn literals.
    assert_eq!(
        rust_spawn_violations(&format!("let c = Command::new(\"{t}3\");")),
        vec![format!("{t}3")],
        "self-test: a banned interpreter spawn must be detected"
    );
    assert_eq!(
        rust_spawn_violations(&format!("cmd.arg(\"/usr/bin/{t}\");")),
        vec![format!("/usr/bin/{t}")],
        "self-test: an absolute-path spawn arg must be detected"
    );
    assert!(
        rust_spawn_violations("Command::new(\"git\").arg(\"ls-files\");").is_empty(),
        "self-test: benign spawns must not fire"
    );
    assert!(
        rust_spawn_violations(&format!("/// We used to call {t} here, but no longer.\n"))
            .is_empty(),
        "self-test: doc-comment prose must never false-positive (narrow-scan design)"
    );

    // ---- SCOPE FIX #8 (2026-08-29): `vec![]` argument groups.
    //
    // The evading form, bite-proven by planting it in a tracked file and
    // watching every test pass. Both directions asserted: the banned name must
    // fire in each `vec!` arrangement, and an ordinary `vec!` of harmless
    // strings must stay silent — a marker that shouted at every vector in the
    // workspace would be deleted within a week and the hole would reopen.
    assert_eq!(
        rust_spawn_violations(&format!(
            "Command::new(\"env\").args(vec![\"{t}3\", \"-c\", \"print(1)\"]);"
        )),
        vec![format!("{t}3")],
        "self-test: .args(vec![…]) must be detected -- HOLE EIGHT"
    );
    assert_eq!(
        rust_spawn_violations(&format!("let a = &vec![\"{t}3\", \"-c\"];")),
        vec![format!("{t}3")],
        "self-test: &vec![…] must be detected too -- the narrow fix would miss it"
    );
    assert!(
        rust_spawn_violations("let names = vec![\"alpha\", \"beta\"];").is_empty(),
        "self-test: an ordinary vec! of harmless strings must stay silent"
    );

    // ---- SCOPE FIX (2026-08-18): spawn routed through a WRAPPER function.
    //
    // Both directions are asserted, and the second matters more than the first:
    // the wrapper's four real callers pass `bash` / `git` / `docker` / `aws`, so a
    // marker that fired on those would be deleted by the next reader as noise, and
    // the hole would reopen permanently. A guard is only kept if it is quiet when
    // it should be quiet.
    assert_eq!(
        rust_spawn_violations(&format!("let out = run_with_timeout(\"{t}3\", &args);")),
        vec![format!("{t}3")],
        "self-test: an interpreter spawned through the wrapper must be detected"
    );
    assert!(
        rust_spawn_violations("let out = run_with_timeout(\"bash\", &args);").is_empty(),
        "self-test: the wrapper's real callers must never false-positive"
    );

    // ---- SCOPE FIX #5: inline-JavaScript counting + budget drift.
    let wf = "      - uses: actions/github-script@v7\n        with:\n          script: |\n            await x();\n";
    assert_eq!(count_github_script_uses(wf), 1);
    assert_eq!(count_inline_script_blocks(wf), 1);
    assert_eq!(
        count_github_script_uses("      # Ported off actions/github-script — uses: gone\n"),
        0,
        "self-test: a comment describing a COMPLETED port must not count as a usage"
    );
    let (over, under) = github_script_budget_drift(
        &[
            ("a.yml".to_string(), 3),
            ("b.yml".to_string(), 1),
            ("c.yml".to_string(), 1),
        ],
        &[("a.yml", 2), ("b.yml", 2)],
    );
    assert_eq!(
        over,
        vec![("a.yml".to_string(), 3, 2), ("c.yml".to_string(), 1, 0)],
        "self-test: over-budget AND unbudgeted files must be flagged as new usage"
    );
    assert_eq!(
        under,
        vec![("b.yml".to_string(), 1, 2)],
        "self-test: a ported block must force the budget to shrink"
    );

    // New-site + stale-site detection over synthetic files.
    let files = vec![
        ("scripts/allowed.sh".to_string(), format!("{t} x\n")),
        ("scripts/new_site.sh".to_string(), format!("  {t} y\n")),
        (
            "scripts/clean.sh".to_string(),
            format!("# {t} retired\necho ok\n"),
        ),
    ];
    let site_allow = ["scripts/allowed.sh", "scripts/went_clean.sh"];
    assert_eq!(
        new_invocation_sites(&files, &site_allow),
        vec!["scripts/new_site.sh".to_string()],
        "self-test: a new invocation site must be detected"
    );
    assert_eq!(
        stale_invocation_sites(&files, &site_allow),
        vec!["scripts/went_clean.sh".to_string()],
        "self-test: a cleaned/deleted site entry must be detected as stale"
    );
}

// ============================================================================
// SCOPE FIX (2026-08-18) — the two surfaces the 2026-08-14 audit left UNDEFINED
// ============================================================================
//
// That audit closed four holes and RECORDED two it did not close. Recording a
// hole is honest, but it is not a control: both stayed invisible to every gate,
// so a new instance of either would land with no signal at all.
//
// Neither is made impossible here — a string scan cannot resolve a variable, and
// vendor CI actions are genuinely not our source. What changes is the failure
// mode: an UNDEFINED surface grows silently, a PINNED one fails the build. That
// is the whole of the claim, and it is deliberately smaller than "fixed".

/// Spawns whose program name is a VARIABLE — `Command::new(program)`.
///
/// HONEST LIMIT 1 explains why these cannot be resolved statically. What CAN be
/// done is deny them room to multiply: the exact count per file is pinned, so a
/// NEW variable-spawn site fails the build and has to be argued for in review.
/// The six that exist launch operator tooling (docker / git / aws CLIs).
const NON_LITERAL_SPAWN_BUDGET: &[(&str, usize)] = &[
    ("crates/app/src/bin/tv_doctor.rs", 1),
    // 4 -> 5 on 2026-09-05, and this is the justification the failure message
    // above demands. `Command::new("open")` (launch Docker Desktop) became
    // `Command::new(spawn_program("open"))` so a unit test can no longer launch
    // Docker Desktop on the Mac this repo is developed on -- a hazard CI is
    // structurally blind to, because a `!cfg!(target_os = "macos")` guard
    // returns before it on Linux.
    //
    // The "validate against an allowlist AT THE CALL SITE" this guard asks for
    // is satisfied by CONSTRUCTION rather than by a check: `spawn_program` is a
    // two-line total function whose entire codomain is {its own argument,
    // TEST_SPAWN_NOOP_PROGRAM}. It cannot synthesise a program name, cannot read
    // config or env, and its production arm is the identity -- so this site can
    // only ever spawn the literal `"open"` that was already written here, or a
    // no-op. That is a narrower set than the literal it replaced could have been
    // edited into, so the runtime-smuggling risk this budget exists to bound
    // goes DOWN, not up.
    //
    // The other three infra.rs slots are unchanged: two were already non-literal
    // before the seam, and the seam-routing of them added no new site.
    ("crates/app/src/infra.rs", 5),
    // 0 -> 1 on 2026-11-07 (nightly bench false-red, run 42315415324). The
    // CI-only `bench_ab_recheck` bin re-runs flagged Criterion benches on the
    // same runner, so its program is a bench binary path from the bench log
    // or from the restored baseline cache: a variable by nature. The
    // allowlist AT THE CALL SITE is `checked_bench_exe`, the only way to
    // reach the one `Command::new(&program)`: a regular file named
    // `<identifier>-<16 hex>` (cargo's bench naming) directly inside a
    // `release/deps` folder or the Criterion dir's `tv_ab_bins` folder. It
    // cannot start a shell, an interpreter or anything on PATH. Pinned by
    // its unit test `only_bench_binaries_in_the_two_places_may_run`. The
    // literal alternative, `cargo bench`, would add a package manager to the
    // spawn allowlist, which needs a dated operator note.
    ("crates/common/src/bin/bench_ab_recheck.rs", 1),
    ("crates/tickvault-logs-mcp/src/tools.rs", 1),
];

/// Third-party GitHub Actions — every one a `node20` JavaScript runtime.
///
/// These run in CI, not in the product, and they are vendor code rather than
/// ours, which is why the rust-only lock never banned them. But "not banned" had
/// quietly become "not looked at". Pinning the SET — never the version, since
/// tags and SHAs rotate legitimately — means a NEW vendor runtime entering CI
/// fails the build instead of arriving unannounced.
/// Crates in the resolved graph whose `build.rs` drives a NON-RUST build
/// system during `cargo build`.
///
/// SCOPE FIX #8 (2026-08-20). Every prior fix asked "what does this repo's own
/// source execute?". None asked what our DEPENDENCIES execute while being
/// compiled. `aws-lc-sys` — reached through `aws-lc-rs`, the TLS provider
/// CLAUDE.md mandates — declares `cmake` as a build dependency and drives
/// CMake (and, on some targets, NASM) to compile the AWS-LC **C** library on
/// every clean build, including the `aarch64-unknown-linux-musl` deploy
/// cross-compile.
///
/// # This is a BUILD-time surface, not a runtime one
///
/// Nothing non-Rust runs in production: all thirteen Lambdas declare
/// `provided.al2023` with a `bootstrap` handler, and the systemd unit runs
/// `/opt/tickvault/bin/tickvault`. So this is bounded rather than banned —
/// banning it would mean dropping the mandated TLS provider.
///
/// # Why a budget rather than a ban
///
/// Same shape as `CI_ACTION_ALLOWLIST`: the set may only SHRINK. A NEW native
/// build system entering the dependency graph — a vendored C++ library, a Go
/// toolchain, an autotools crate — now fails the build instead of arriving
/// unannounced in a lockfile nobody reads.
const NATIVE_BUILD_TOOLCHAIN_BUDGET: &[&str] = &["cc", "cmake", "pkg-config"];

/// True when crate `name` belongs to the crate FAMILY `family`.
///
/// A family is the package itself plus its hyphen-suffixed siblings:
/// `rustpython` covers `rustpython-vm`, `rustpython-compiler` and
/// `rustpython-stdlib`, and does NOT cover `rustpythonic`.
///
/// # Why this exists (SCOPE FIX #14, 2026-09-01)
///
/// The embedded-interpreter check used exact equality, so it banned exactly
/// one member per family and was blind to every sibling — and an interpreter
/// reaches the graph as whichever sibling a dependent happens to name.
/// Asking "is this crate in the family?" instead of "is this crate one of
/// the seventeen strings I listed?" is the same move
/// `rust-only-forever-lock-2026-07-19.md` §0.3 made for shebangs, for the
/// same reason: an enumeration of members is wrong by construction, and a
/// class nobody listed reads as green.
///
/// BOTH separators count, and that was a bug on the first attempt at this
/// (caught by adversarial review the same day). Cargo permits `-` and `_` in
/// package names and interpreter families genuinely use both: `rustpython-vm`
/// and `quickjs-rs` are hyphenated, while `gluon_vm`, `gluon_base`,
/// `starlark_map`, `starlark_derive`, `deno_runtime`, `boa_parser`, `boa_gc`
/// and `wasmi_core` are underscored. A hyphen-only rule left five of the
/// twenty-four families as one-member enumerations while the doc claimed
/// they were covered — the same failure one level down.
///
/// A SEPARATOR is load-bearing either way. Matching a bare prefix would make
/// `rune` catch `runes` and `v8` catch `v8x`, and a guard whose first act is
/// a false positive teaches the next reader that the cheapest fix is an
/// allowlist entry.
fn is_in_crate_family(name: &str, family: &str) -> bool {
    name == family
        || name
            .strip_prefix(family)
            .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('_'))
}

/// Package names declared in `Cargo.lock`, in file order.
fn locked_package_names(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in content.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("name = \"")
            && let Some(name) = rest.strip_suffix('"')
        {
            out.push(name.to_string());
        }
    }
    out
}

/// BITE-PROOF for SCOPE FIX #8.
///
/// The real-tree test below cannot be bite-proven by planting a package in
/// `Cargo.lock`: `cargo test` validates and rewrites the lockfile before the
/// test binary runs, so the plant is gone by the time it is read. Discovered
/// by trying it. So the DETECTION LOGIC is proven here against fixtures
/// instead — which is stronger anyway, since it pins the parser too.
#[test]
fn native_build_toolchain_self_test() {
    // The parser must find names, and only names.
    let lock = "\
[[package]]\n\
name = \"serde\"\n\
version = \"1.0.0\"\n\
\n\
[[package]]\n\
name = \"cmake\"\n\
version = \"0.1.57\"\n";
    let names = locked_package_names(lock);
    assert_eq!(names, vec!["serde".to_string(), "cmake".to_string()]);

    // A version line must never be mistaken for a name.
    assert!(
        !locked_package_names("version = \"cmake\"\n")
            .iter()
            .any(|n| n == "cmake"),
        "only `name = ` lines are package names"
    );

    // THE BITE. A new native build system in the graph must be detected as
    // new — this is the assertion that would have caught `cmake` arriving
    // unannounced, and it is what the real-tree test does against the live
    // lockfile.
    let present = ["cc", "cmake", "bindgen"];
    let new: Vec<&str> = present
        .iter()
        .copied()
        .filter(|b| !NATIVE_BUILD_TOOLCHAIN_BUDGET.contains(b))
        .collect();
    assert_eq!(
        new,
        vec!["bindgen"],
        "a native build system outside the budget must be reported as NEW"
    );

    // And the shrink half: a budget entry that has left the graph must be
    // reported, so the ratchet cannot outlive what it bounds.
    let present_after_removal = ["cc", "pkg-config"];
    let gone: Vec<&str> = NATIVE_BUILD_TOOLCHAIN_BUDGET
        .iter()
        .copied()
        .filter(|b| !present_after_removal.contains(b))
        .collect();
    assert_eq!(
        gone,
        vec!["cmake"],
        "a budget entry no longer in the graph must be reported as stale"
    );
}

/// EVERY tracked `Cargo.lock` in the repository, as `(path, package names)`.
///
/// # SCOPE FIX #13 (2026-09-01) — the twelfth hole, and it is the same shape
/// as the eleven before it
///
/// Both lockfile guards used to read `root.join("Cargo.lock")` — one file.
/// But the root manifest carries `exclude = ["fuzz"]`, so `fuzz/` is a
/// SEPARATE cargo workspace with its own `fuzz/Cargo.lock` (a real, tracked,
/// several-hundred-package graph), and `.github/workflows/fuzz.yml` runs
/// `cargo fuzz build` against it every week in CI.
///
/// That file was invisible to all three mechanisms at once: the interpreter
/// guard and the native-builder guard both read only the root path, and the
/// token scan excludes `.lock` outright. A `pyo3`, `mlua`, `v8` or `cmake`
/// arriving in the fuzz graph would have been green forever.
///
/// LATENT, not live — the fuzz graph is clean today. It is fixed anyway,
/// because "clean today" is a measurement and this file exists precisely
/// because measurements go stale while the guard around them does not.
///
/// The durable lesson, now recorded for the twelfth time: every one of these
/// holes was in what the scan LOOKED AT, never in the tokens it banned. So
/// this asks git which lockfiles exist rather than naming one.
fn all_locked_graphs() -> Vec<(String, Vec<String>)> {
    let root = repo_root();
    let paths = git_ls_files_including_untracked(&["*Cargo.lock"]);
    assert!(
        !paths.is_empty(),
        "RUST-ONLY GUARD IS BLIND: `git ls-files -- *Cargo.lock` matched nothing. \
         At minimum the workspace root lockfile is tracked, so an empty result \
         means the enumeration broke and both lockfile guards are enforcing \
         nothing."
    );
    paths
        .into_iter()
        .map(|p| {
            let lock = std::fs::read_to_string(root.join(&p))
                .unwrap_or_else(|e| panic!("rust_only_guard: cannot read {p}: {e}"));
            let names = locked_package_names(&lock);
            // A small tooling workspace can have a complete graph well below 100.
            // Check each package table against the names used by both runtime guards.
            let manifest: toml::Table = lock.parse().expect("parse Cargo.lock as TOML");
            let packages = manifest
                .get("package")
                .and_then(toml::Value::as_array)
                .filter(|rows| !rows.is_empty())
                .expect("nonempty Cargo.lock package list");
            let declared: Vec<_> = packages
                .iter()
                .map(|item| {
                    item.get("version")
                        .and_then(toml::Value::as_str)
                        .expect("locked package version");
                    item.get("name")
                        .and_then(toml::Value::as_str)
                        .expect("locked package name")
                })
                .collect();
            assert_eq!(names, declared, "incomplete inventory of {p}");
            if matches!(p.as_str(), "Cargo.lock" | "fuzz/Cargo.lock") {
                assert!(
                    names.len() > 100,
                    "unexpectedly small workspace graph in {p}"
                );
            }
            (p, names)
        })
        .collect()
}

/// (h) The native build toolchain the LOCKFILES pull in may only shrink.
#[test]
fn native_build_toolchain_only_shrinks() {
    assert_sorted_unique(
        NATIVE_BUILD_TOOLCHAIN_BUDGET,
        "NATIVE_BUILD_TOOLCHAIN_BUDGET",
    );
    // Union across every tracked lockfile — a build script that executes in
    // the weekly fuzz lane executes just as truly as one in the main graph.
    let graphs = all_locked_graphs();
    let names: Vec<String> = graphs.iter().flat_map(|(_, n)| n.iter().cloned()).collect();

    // Every native-build-system driver we know how to name. Absence from this
    // list is not safety — it is the reason the list is a LIST and not a
    // guess, and adding to it is how the next one gets caught.
    const KNOWN_NATIVE_BUILDERS: &[&str] = &[
        "autotools",
        "bindgen",
        "cc",
        "cmake",
        "cxx-build",
        "meson-next",
        "nasm-rs",
        "pkg-config",
        "system-deps",
        "vcpkg",
    ];

    let mut present: Vec<&str> = KNOWN_NATIVE_BUILDERS
        .iter()
        .copied()
        .filter(|b| names.iter().any(|n| n == b))
        .collect();
    present.sort_unstable();

    let new: Vec<&str> = present
        .iter()
        .copied()
        .filter(|b| !NATIVE_BUILD_TOOLCHAIN_BUDGET.contains(b))
        .collect();
    assert!(
        new.is_empty(),
        "RUST-ONLY VIOLATION: new non-Rust build system(s) {new:?} entered the \
         dependency graph. Their build scripts EXECUTE during `cargo build`, \
         including the deploy cross-compile. Remove the dependency, or record \
         it in NATIVE_BUILD_TOOLCHAIN_BUDGET with the reason it is unavoidable."
    );

    let gone: Vec<&str> = NATIVE_BUILD_TOOLCHAIN_BUDGET
        .iter()
        .copied()
        .filter(|b| !present.contains(b))
        .collect();
    assert!(
        gone.is_empty(),
        "SHRINK THE RATCHET: {gone:?} no longer appear in Cargo.lock. Remove \
         them from NATIVE_BUILD_TOOLCHAIN_BUDGET in the same PR — a budget that \
         outlives what it bounds is a permission nobody is using."
    );
}

/// (i) SCOPE FIX #9 — the EMBEDDED-INTERPRETER class in the locked graph.
///
/// Every prior scope fix in this file closed a hole in what the guard LOOKED
/// AT, never in its token list, and this is the ninth of exactly that shape.
/// `native_build_toolchain_only_shrinks` above taught the guard to read
/// `Cargo.lock` — but only for native BUILD systems. Nothing anywhere asked
/// whether the graph contains a scripting RUNTIME.
///
/// That gap is reachable without tripping a single existing guard. A crate
/// declaring `rhai = "1"` carries no banned file extension (the manifest is
/// `.toml`), no shebang, no spawn literal, and no invocation token — and
/// `.lock` is explicitly excluded from the token scan. The script itself
/// travels as an `include_str!` string, which is `.rs` and therefore outside
/// the invocation scan by design. Green everywhere, with a full interpreter
/// compiled into the binary.
///
/// VERIFIED ABSENT when this landed (2026-08-24): none of the names below
/// appears in the graph.
///
/// `wasm-bindgen`/`js-sys`/`web-sys` are deliberately NOT on this list. They
/// ARE in the lockfile today, pulled transitively by chrono, getrandom, uuid,
/// reqwest and opentelemetry — but every one of those declares them under
/// `[target.'cfg(target_arch = "wasm32")'.dependencies]`, so they are never
/// compiled for this system's targets. Banning them would fail the build over
/// packages that do not exist in any artifact we ship. The lockfile is
/// target-agnostic; that is a property of the FILE, not a breach.
#[test]
fn embedded_interpreters_are_absent_from_the_locked_graph() {
    // Every tracked lockfile, not just the root — see `all_locked_graphs`
    // for SCOPE FIX #13. An interpreter embedded in the fuzz graph runs in
    // CI just as truly as one in the main graph, and until 2026-09-01 it was
    // invisible to this guard, to its native-builder sibling, and to the
    // token scan simultaneously. Per-file anti-vacuity lives in the helper.
    let graphs = all_locked_graphs();
    let names: Vec<String> = graphs.iter().flat_map(|(_, n)| n.iter().cloned()).collect();
    assert!(
        !names.is_empty(),
        "RUST-ONLY GUARD IS BLIND: no package names across any tracked \
         lockfile. Per-file anti-vacuity lives in `all_locked_graphs`; this \
         is the belt-and-braces check that the UNION is non-empty, because a \
         filter below over an empty list would report clean while enforcing \
         nothing."
    );

    // Scripting/bytecode runtimes that would execute non-Rust code from
    // inside a Rust binary. Absence from this list is not safety — it is why
    // the list is a LIST, and adding to it is how the next one gets caught.
    //
    // WIDENED 2026-09-01 (SCOPE FIX #14). Two changes, and the first matters
    // more than the second:
    //
    //   (a) These are now FAMILIES matched by prefix, not exact names. The
    //       old check was `n == i`, so `rustpython-vm` was banned while
    //       `rustpython-compiler`, `rustpython-parser` and `rustpython-stdlib`
    //       were invisible — and a crate reaches the graph as whichever of
    //       its sibling crates the dependent happens to name. Interpreters
    //       ship as crate FAMILIES; a guard that enumerates one member of
    //       each family is the same enumeration failure `rust-only-forever-
    //       lock-2026-07-19.md` §0.3 records having been wrong seven times.
    //       A family matches `name == family` OR `name` starting with
    //       `"{family}-"`, so `rune` catches `rune-modules` and never
    //       `runes-something`.
    //
    //   (b) Eight families added that had no entry at all: `rustpython`
    //       (subsuming the old `-vm` row), `rune`, `starlark`, `extism`,
    //       `wasm3`, `gluon`, `koto` and `steel`. Each embeds a language
    //       runtime in-process.
    //
    //   (c) BOTH `-` and `_` count as the family separator, and three entries
    //       were shortened to their family ROOT (`boa_engine` -> `boa`,
    //       `deno_core` -> `deno`, `steel-core` -> `steel`). The first cut of
    //       this fix accepted only `-`, which left `gluon_vm`, `starlark_map`,
    //       `deno_runtime`, `boa_parser` and `wasmi_core` invisible — the same
    //       enumeration failure one level down, inside the fix for it.
    //
    // Verified against the real graph before widening: NONE of these matches
    // any of the 476 packages in the tracked lockfiles, so this adds
    // enforcement without adding a single exemption.
    //
    // Still NOT here, deliberately, and the reason is the same as the
    // `wasm-bindgen` carve-out above: `wasm` as a family would match
    // `wasm-bindgen` and fail the build over packages compiled for no
    // target we ship. `wasm3` is the specific interpreter; `wasm` is not.
    // Each entry is the family ROOT, not one member of it. `boa` rather than
    // `boa_engine` so `boa_parser` and `boa_gc` are covered; `deno` rather
    // than `deno_core` so `deno_runtime` and `deno_ast` are; `steel` rather
    // than `steel-core`. Verified CLEAN against all 476 packages in the
    // tracked lockfiles at each of these roots — shortening a family widens
    // the net, so it is checked rather than assumed.
    const EMBEDDED_INTERPRETERS: &[&str] = &[
        "boa",
        "deno",
        "duktape",
        "extism",
        "gluon",
        "hematita",
        "koto",
        "mlua",
        "neon",
        "pyo3",
        "quick-js",
        "quickjs",
        "rhai",
        "rlua",
        "rquickjs",
        "rune",
        "rustpython",
        "starlark",
        "steel",
        "v8",
        "wasm3",
        "wasmer",
        "wasmi",
        "wasmtime",
    ];
    assert_sorted_unique(EMBEDDED_INTERPRETERS, "EMBEDDED_INTERPRETERS");

    let found: Vec<&str> = EMBEDDED_INTERPRETERS
        .iter()
        .copied()
        .filter(|family| names.iter().any(|n| is_in_crate_family(n, family)))
        .collect();

    assert!(
        found.is_empty(),
        "RUST-ONLY BREACH — an embedded scripting runtime entered the dependency \
         graph: {found:?}. The operator's standing rule is Rust only, except the \
         enumerated frontend surfaces (rust-only-forever-lock-2026-07-19.md). A \
         crate that embeds an interpreter ships one INSIDE the binary, where no \
         file-extension ban, shebang check, or spawn scan can see it. If this is \
         deliberate, it needs a fresh dated operator quote in that lock file \
         FIRST — then remove the name here in the same PR, so the exemption is a \
         visible diff and not an accident."
    );
}

/// BITE-PROOF for SCOPE FIX #9.
///
/// The real-tree test above cannot be bite-proven by planting a package in
/// `Cargo.lock` — `cargo test` validates and rewrites the lockfile before the
/// test binary reads it, so the plant is gone by the time it matters (the
/// sibling test's own doc records discovering this the hard way). The
/// detection logic is therefore proven against fixtures, which is stronger
/// anyway: it pins the parser as well as the rule.
#[test]
fn embedded_interpreter_detection_self_test() {
    let clean = "[[package]]\nname = \"serde\"\n[[package]]\nname = \"tokio\"\n";
    let dirty = "[[package]]\nname = \"serde\"\n[[package]]\nname = \"rhai\"\n";

    let clean_names = locked_package_names(clean);
    let dirty_names = locked_package_names(dirty);
    assert_eq!(
        clean_names,
        vec!["serde", "tokio"],
        "parser must read names"
    );
    assert_eq!(dirty_names, vec!["serde", "rhai"], "parser must read names");

    let hits = |names: &[String]| -> usize {
        ["pyo3", "rhai", "mlua"]
            .iter()
            .filter(|family| names.iter().any(|n| is_in_crate_family(n, family)))
            .count()
    };
    assert_eq!(hits(&clean_names), 0, "a clean graph must not match");
    assert_eq!(
        hits(&dirty_names),
        1,
        "an interpreter in the graph MUST be detected — if this fails, the \
         real-tree test above is reporting green while enforcing nothing"
    );

    // SCOPE FIX #14 bite-proof — the half that was broken until 2026-09-01.
    //
    // A sibling crate of a banned family must be caught. Under the old exact
    // equality this line returned 0: the list carried `rustpython-vm` and a
    // graph that pulled `rustpython-compiler` instead sailed through.
    let sibling = locked_package_names(
        "[[package]]\nname = \"serde\"\n[[package]]\nname = \"rustpython-compiler\"\n",
    );
    assert!(
        sibling.iter().any(|n| is_in_crate_family(n, "rustpython")),
        "a hyphen-suffixed sibling MUST match its family — this is the exact \
         hole SCOPE FIX #14 closed, and a failure here means the widening was \
         reverted while the family list still claims to cover it"
    );

    // And the half that keeps the fix from becoming a false-positive engine:
    // a name that merely STARTS with a family string is NOT in the family.
    // Without the hyphen requirement `rune` would flag `runes`, and the first
    // false positive is what teaches the next reader to reach for an
    // allowlist entry instead of a fix.
    assert!(
        !is_in_crate_family("v8x", "v8"),
        "a bare prefix is NOT a family"
    );

    // The UNDERSCORE half — the bug inside the first cut of this fix. These
    // are real crate names from the families in the list; a hyphen-only
    // matcher returned false for every one of them while the doc claimed the
    // family was covered.
    for (member, family) in [
        ("gluon_vm", "gluon"),
        ("starlark_map", "starlark"),
        ("deno_runtime", "deno"),
        ("boa_parser", "boa"),
        ("wasmi_core", "wasmi"),
        ("rustpython_vm", "rustpython"),
    ] {
        assert!(
            is_in_crate_family(member, family),
            "underscore-separated sibling {member} MUST match family {family} — \
             cargo permits both separators and interpreter families use both"
        );
    }
    assert!(
        !is_in_crate_family("runes", "rune"),
        "a bare prefix is NOT a family — the hyphen is what makes this precise"
    );
    assert!(
        !is_in_crate_family("rustpythonic", "rustpython"),
        "a bare prefix is NOT a family"
    );
    assert!(
        is_in_crate_family("rune", "rune"),
        "a family must still match itself exactly"
    );
}

const CI_ACTION_ALLOWLIST: &[&str] = &[
    "Swatinem/rust-cache",
    "actions/cache",
    "actions/cache/restore",
    "actions/cache/save",
    "actions/checkout",
    "actions/download-artifact",
    "actions/upload-artifact",
    "anthropics/claude-code-action",
    "aws-actions/configure-aws-credentials",
    "dtolnay/rust-toolchain",
    "hashicorp/setup-terraform",
    "peter-evans/create-pull-request",
    "taiki-e/install-action",
];

/// Count `Command::new(<not a literal>)` — i.e. a variable program name.
/// Uses the comment-, string-, whitespace-, UFCS-, and turbofish-aware
/// `extract_command_new_calls` parser so evasive spellings and multiline calls
/// cannot bypass the budget while comments and string literals never count.
fn non_literal_spawn_count(content: &str) -> usize {
    extract_command_new_calls(content)
        .into_iter()
        .filter(Option::is_none)
        .count()
}

/// Action names referenced by `uses:`, with the version/SHA stripped.
/// Local (`./…`) and container (`docker://…`) steps are not vendor runtimes.
fn ci_action_names(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim_start();
        if is_comment_line(trimmed) {
            continue;
        }
        // Both real YAML forms must count: `- uses: foo@v1` (the step's first
        // key, so it carries the list dash) and a bare `uses:` (the step began
        // with `- name:`). Handling only the second silently under-counts, and
        // an under-counting allowlist is worse than none — it reads as full
        // coverage while a whole syntax form walks past it.
        let trimmed = trimmed
            .strip_prefix("- ")
            .map_or(trimmed, |rest| rest.trim_start());
        let Some(value) = trimmed.strip_prefix("uses:") else {
            continue;
        };
        let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
        if value.is_empty() || value.starts_with("./") || value.starts_with("docker://") {
            continue;
        }
        out.push(value.split('@').next().unwrap_or(value).to_string());
    }
    out.sort();
    out.dedup();
    out
}

#[test]
fn non_literal_spawn_sites_only_shrink() {
    let root = repo_root();
    let mut counted: Vec<(String, usize)> = Vec::new();
    for path in git_ls_files_including_untracked(&["*.rs"]) {
        // PRODUCTION source only (`crates/*/src/**`, `build.rs`, `*/build.rs`,
        // `scripts/dep-freshness/src/**`). Test files legitimately carry this
        // shape as DATA: scan markers in string literals, and raw-string
        // fixtures like `r#"Command::new(program)"#` that exist precisely to
        // prove a scanner ignores non-literals.
        if !is_production_rust_path(&path) {
            continue;
        }
        // SCOPE FIX #17: was `unwrap_or_default()` — an unreadable or
        // non-UTF-8 file counted as ZERO spawns, i.e. read as clean.
        let content = read_scan_text(&root, &path);
        let n = non_literal_spawn_count(&content);
        if n > 0 || NON_LITERAL_SPAWN_BUDGET.iter().any(|(p, _)| *p == path) {
            counted.push((path, n));
        }
    }
    let (over, under) = github_script_budget_drift(&counted, NON_LITERAL_SPAWN_BUDGET);
    assert!(
        over.is_empty(),
        "RUST-ONLY VIOLATION: a NEW variable-program spawn site appeared {over:?} as \
         (path, actual, budget). A spawn through a variable cannot be checked by any \
         string scan — it is exactly the shape that can launch another runtime \
         unseen. Prefer a literal program name; if the variable is unavoidable, \
         validate it against an allowlist AT THE CALL SITE and raise this budget in \
         the same PR with that justification."
    );
    assert!(
        under.is_empty(),
        "STALE BUDGET: fewer variable-program spawns than pinned {under:?} as \
         (path, actual, budget). Good news — lower NON_LITERAL_SPAWN_BUDGET in the \
         same PR so the ratchet keeps its grip."
    );
}

#[test]
fn ci_actions_are_pinned_to_the_allowlist() {
    assert_sorted_unique(CI_ACTION_ALLOWLIST, "CI_ACTION_ALLOWLIST");
    let root = repo_root();
    let mut seen: Vec<String> = Vec::new();
    for path in git_ls_files_including_untracked(&["."])
        .into_iter()
        .filter(|p| is_ci_yaml_path(p))
    {
        // SCOPE FIX #17: was `unwrap_or_default()` — an unreadable workflow
        // contributed no action names and so could carry any vendor runtime.
        let content = read_scan_text(&root, &path);
        seen.extend(ci_action_names(&content));
    }
    seen.sort();
    seen.dedup();

    let added: Vec<&String> = seen
        .iter()
        .filter(|a| !CI_ACTION_ALLOWLIST.contains(&a.as_str()))
        .collect();
    assert!(
        added.is_empty(),
        "NEW third-party CI action(s) {added:?}. Every one is a JavaScript (node20) \
         runtime executing in our CI with access to the checkout and to secrets. \
         Adding one is a supply-chain decision, not a workflow detail: pin it to a \
         full commit SHA rather than a moving tag, then add its NAME here."
    );

    let stale: Vec<&&str> = CI_ACTION_ALLOWLIST
        .iter()
        .filter(|a| !seen.iter().any(|s| s.as_str() == **a))
        .collect();
    assert!(
        stale.is_empty(),
        "STALE ALLOWLIST: pinned CI action(s) no longer used anywhere {stale:?}. \
         Remove them in the same PR — an allowlist that outlives its entries \
         silently re-opens room for a vendor runtime to return unnoticed."
    );
}

#[test]
fn scope_fix_2026_08_18_self_test() {
    // Variable-program detection: the whole point is telling the two apart.
    assert_eq!(
        non_literal_spawn_count("let c = Command::new(program);"),
        1,
        "self-test: a variable program name must count"
    );
    assert_eq!(
        non_literal_spawn_count("let c = Command::new(\"git\");"),
        0,
        "self-test: a literal program name must NOT count — it is already covered"
    );
    assert_eq!(
        non_literal_spawn_count("// we could use Command::new(program) here"),
        0,
        "self-test: prose describing the shape must never count"
    );

    // CI action extraction.
    assert_eq!(
        ci_action_names("      - uses: actions/checkout@v7.0.1\n"),
        vec!["actions/checkout".to_string()],
        "self-test: the version must be stripped so SHA rotation is not a failure"
    );
    assert_eq!(
        ci_action_names("      - uses: actions/checkout@3d3c42e5aac5\n"),
        vec!["actions/checkout".to_string()],
        "self-test: a SHA pin must resolve to the same NAME as a tag pin"
    );
    assert!(
        ci_action_names("      - uses: ./.github/actions/local\n").is_empty(),
        "self-test: a local composite action is our own code, not a vendor runtime"
    );
    assert!(
        ci_action_names("      # uses: evil/action@v1\n").is_empty(),
        "self-test: a commented-out action must never count"
    );
}

/// BITE-PROOF for SCOPE FIX #7 (2026-08-19) — the slice-literal wrapper.
///
/// A scope fix that is not bite-proven is a claim. Every assertion below FAILS
/// against the pre-fix extractor and PASSES against the current one, so this
/// test is the difference between "we widened the scan" and "we widened the
/// scan and it actually catches the shape".
///
/// The banned token is assembled at runtime rather than written as a literal,
/// because this file is scanned by its own siblings and a literal here would
/// make the guard fail on itself.
#[test]
fn scope_fix_2026_08_19_self_test() {
    let banned = banned_token();

    // (1) THE MISS. `run_cmd(&["<interpreter>", "-c", "…"])` — the real shape
    // in `tv_doctor.rs`. Matches no marker the pre-fix extractor had: the
    // program is `args[0]` (a variable, so `Command::new("` never sees it),
    // and the slice is a bare `&[…]` ARGUMENT, not a `.args([…])` call.
    let src = format!(r#"run_cmd(&["{banned}", "-c", "print(1)"])"#);
    assert!(
        !rust_spawn_violations(&src).is_empty(),
        "self-test: a slice-literal wrapper call must be CAUGHT — this is the \
         exact shape that passed green until 2026-08-19"
    );

    // (2) It generalises. The fix scans EVERY `(&[…])` group, not one more
    // wrapper name, so a wrapper nobody has written yet is already covered.
    let unknown = format!(r#"some_future_helper(&["{banned}", "script.x"])"#);
    assert!(
        !rust_spawn_violations(&unknown).is_empty(),
        "self-test: the scan must not depend on the wrapper's NAME — enumerating \
         names is what has been wrong five times running"
    );

    // (3) No false positive on a benign slice.
    assert!(
        rust_spawn_violations(r#"run_cmd(&["df", "-h", "/data"])"#).is_empty(),
        "self-test: a benign slice must stay clean, or the first response to \
         this guard will be to disable it"
    );

    // (4) The string-aware bracket bound. The old scanner stopped at the FIRST
    // `]` anywhere, so a payload containing one truncated the group and
    // silently dropped every literal after it — reporting clean on exactly the
    // bytes an attacker controls.
    let nested = format!(r#".args(["sh", "-c", "a[1]", "{banned}"])"#);
    assert!(
        !rust_spawn_violations(&nested).is_empty(),
        "self-test: a `]` INSIDE a string must not end the group early"
    );

    // (5) An escaped quote must not end a literal early either.
    let escaped = format!(r#".args(["say \"hi\"", "{banned}"])"#);
    assert!(
        !rust_spawn_violations(&escaped).is_empty(),
        "self-test: an escaped quote inside a literal must not desynchronise \
         the scanner and hide the literal after it"
    );
}

/// Markers that RENAME `std::process::Command`, defeating the spawn scan.
///
/// The spawn scan is marker-driven on the literal `Command::new("`. A single
/// renamed import makes every spawn in that file invisible to it.
const COMMAND_ALIAS_MARKERS: &[&str] = &[
    ", Command as ",
    "= std::process::Command;",
    "process::Command as ",
    "{Command as ",
];

/// Spellings of `Command::new(` that the spawn scan's literal marker misses.
///
/// The scan matches the exact substring `Command::new("`. Rust accepts several
/// other spellings of the same call, and each one is invisible to it.
///
/// Scoped to `Command` DELIBERATELY. The obvious wider ban — any `>::new(` —
/// was measured against this checkout and matches FOUR legitimate sites, all
/// `Vec::<&str>::new()` / `Vec::<String>::new()` turbofish. A guard whose first
/// act is four false positives on idiomatic Rust teaches the next reader that
/// the cheapest fix is an allowlist, which is how three anchors in this file's
/// own history were weakened. The narrow form costs nothing and stays credible.
// Byte-sorted, as `assert_sorted_unique` requires. The grouping by KIND is in
// the trailing comments rather than the order, because ' ' < ':' < '>' puts the
// whitespace and qualified forms either side of each other.
const COMMAND_SPELLING_MARKERS: &[&str] = &[
    "Command ::new(",  // whitespace before `::`
    "Command >::new(", // fully-qualified, spaced
    "Command:: new(",  // whitespace after `::`
    "Command::new (",  // whitespace before `(`
    "Command::new(r",  // raw string: `r"python3"` / `r#"python3"#`
    "Command::new::<", // turbofish: `Command::new::<&str>("…")`
    "Command>::new(",  // fully-qualified: `<std::process::Command>::new("…")`
];

/// Returns descriptions of every non-canonical `Command::new(...)` spelling in
/// Rust code (outside comments and string/char literals): UFCS
/// `<...Command>::new(`, turbofish `Command::new::<...>(`, whitespace/newlines/
/// comments inside `Command::new(`, or a raw-string program argument
/// `Command::new(r"...")` / `Command::new(r#"..."#)`.
fn command_new_spelling_violations(content: &str) -> Vec<String> {
    let decommented = tickvault_common::source_scan::strip_rust_comments(content);
    let b = decommented.as_bytes();
    let n = b.len();
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let skip_ws = |mut idx: usize| -> usize {
        while idx < n && b[idx].is_ascii_whitespace() {
            idx += 1;
        }
        idx
    };
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < n {
        let ch = b[i];
        let prev_ident = i > 0 && is_ident(b[i - 1]);
        // Skip raw strings `r#*"..."#*` and byte raw strings `br#*"..."#*`.
        if !prev_ident && (ch == b'r' || (ch == b'b' && b.get(i + 1) == Some(&b'r'))) {
            let r_at = if ch == b'b' { i + 1 } else { i };
            let mut j = r_at + 1;
            while j < n && b[j] == b'#' {
                j += 1;
            }
            if b.get(j) == Some(&b'"') {
                let hashes = j - r_at - 1;
                j += 1;
                while j < n {
                    if b[j] == b'"' && (1..=hashes).all(|h| b.get(j + h) == Some(&b'#')) {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        // Skip ordinary strings `"..."` and byte strings `b"..."`.
        if ch == b'"' || (!prev_ident && ch == b'b' && b.get(i + 1) == Some(&b'"')) {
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
            continue;
        }
        // Skip char literals without mistaking lifetimes (`'a`) for chars.
        if ch == b'\'' {
            if b.get(i + 1) == Some(&b'\\') {
                i += 2;
                while i < n && b[i] != b'\'' {
                    if b[i] == b'\\' {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if i < n {
                    i += 1;
                }
                continue;
            } else if let Some(c) = decommented[i + 1..].chars().next() {
                let close = i + 1 + c.len_utf8();
                if b.get(close) == Some(&b'\'') {
                    i = close + 1;
                    continue;
                }
            }
            i += 1;
            continue;
        }
        // Match standalone identifier `Command`.
        if !prev_ident
            && b[i..].starts_with(b"Command")
            && !b.get(i + 7).is_some_and(|&c| is_ident(c))
        {
            let start = i;
            let mut j = skip_ws(i + 7);
            let mut saw_ufcs = false;
            if b.get(j) == Some(&b'>') {
                saw_ufcs = true;
                j = skip_ws(j + 1);
            }
            if b.get(j..j + 2) == Some(b"::") {
                j = skip_ws(j + 2);
                if b[j..].starts_with(b"new") && !b.get(j + 3).is_some_and(|&c| is_ident(c)) {
                    j = skip_ws(j + 3);
                    let mut saw_turbofish = false;
                    if b.get(j..j + 2) == Some(b"::") {
                        let k = skip_ws(j + 2);
                        if b.get(k) == Some(&b'<') {
                            let mut angle = 1usize;
                            let mut m = k + 1;
                            while m < n && angle > 0 {
                                match b[m] {
                                    b'<' => angle += 1,
                                    b'>' => angle -= 1,
                                    _ => {}
                                }
                                m += 1;
                            }
                            if angle == 0 {
                                saw_turbofish = true;
                                j = skip_ws(m);
                            }
                        }
                    }
                    if b.get(j) == Some(&b'(') {
                        let span = &decommented[start..=j];
                        if saw_ufcs {
                            out.push("fully-qualified `<...Command>::new(` spelling".to_string());
                        } else if saw_turbofish {
                            out.push("turbofish `Command::new::<...>(&...)` spelling".to_string());
                        } else if span != "Command::new(" {
                            out.push(
                                "whitespace or comment inside `Command::new(` path".to_string(),
                            );
                        }
                        let arg_start = skip_ws(j + 1);
                        if b.get(arg_start) == Some(&b'r') {
                            let mut k = arg_start + 1;
                            while k < n && b[k] == b'#' {
                                k += 1;
                            }
                            if b.get(k) == Some(&b'"') {
                                out.push(
                                    "raw-string program argument `Command::new(r...)`".to_string(),
                                );
                            }
                        }
                        i = arg_start;
                        continue;
                    }
                }
            }
            i += 7;
            continue;
        }
        i += 1;
    }
    out
}

/// Returns descriptions of every `use ... Command as ...` or
/// `type ... = ... Command;` alias in Rust code (outside comments and
/// string/char literals), including multiline and comment-split forms.
fn command_alias_violations(content: &str) -> Vec<String> {
    let stripped = tickvault_common::source_scan::strip_rust_comments_and_strings(content);
    let b = stripped.as_bytes();
    let n = b.len();
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut tokens: Vec<&str> = Vec::new();
    let mut i = 0usize;
    while i < n {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if is_ident(b[i]) {
            let start = i;
            while i < n && is_ident(b[i]) {
                i += 1;
            }
            tokens.push(&stripped[start..i]);
        } else {
            let ch_len = stripped[i..].chars().next().map_or(1, char::len_utf8);
            tokens.push(&stripped[i..i + ch_len]);
            i += ch_len;
        }
    }

    let mut out = Vec::new();
    let mut t = 0usize;
    while t < tokens.len() {
        if tokens[t] == "Command" && tokens.get(t + 1) == Some(&"as") {
            out.push("renames `Command` via `Command as ...`".to_string());
        } else if tokens[t] == "type"
            && let Some(name) = tokens.get(t + 1)
            && name
                .as_bytes()
                .first()
                .is_some_and(|&c| c.is_ascii_alphabetic() || c == b'_')
        {
            let mut k = t + 2;
            // Skip optional generic parameters `<...>` before `=`.
            let mut angle = 0usize;
            while k < tokens.len() {
                match tokens[k] {
                    "<" => angle += 1,
                    ">" => angle = angle.saturating_sub(1),
                    "=" if angle == 0 => {
                        k += 1;
                        break;
                    }
                    ";" | "{" | "}" if angle == 0 => {
                        k = tokens.len();
                        break;
                    }
                    _ => {}
                }
                k += 1;
            }
            while k < tokens.len() && !matches!(tokens[k], ";" | "{" | "}") {
                if tokens[k] == "Command" {
                    out.push(format!(
                        "aliases `Command` via `type {name} = ... Command;`"
                    ));
                    break;
                }
                k += 1;
            }
        }
        t += 1;
    }
    out
}

/// SCOPE FIX #15 (2026-09-01) — the fourteenth hole, LATENT, closed before use.
///
/// Every previous fix in this file was written after a real class went
/// unscanned. This one is written while the tree is CLEAN: all six spellings
/// below have **zero occurrences** across `crates/` and `fuzz/`, measured on
/// this checkout before the guard was added.
///
/// That is the point. The pattern this file records fourteen times is that a
/// class nobody enumerated is invisible, and invisibility reads as green — so
/// the cheapest moment to close a spelling hole is while nothing is using it
/// and the ban therefore costs nothing to adopt.
///
/// | spelling | matches `Command::new("`? |
/// |---|---|
/// | `Command::new(r"python3")` | no — `(r` breaks the adjacency |
/// | `<std::process::Command>::new("python3")` | no — `Command>::new(` |
/// | `Command ::new("python3")` | no — space before `::` |
/// | `Command:: new("python3")` | no — space after `::` |
/// | `Command::new ("python3")` | no — space before `(` |
///
/// Each is ordinary Rust the compiler accepts, and `.rs` has no backstop: it
/// is excluded from the token scan, carries no shebang, and is not a banned
/// extension. The canonical `Command::new("…")` form remains available and is
/// the one the spawn scan can see, so nothing legitimate is lost.
#[test]
fn command_new_is_never_written_in_a_spelling_the_spawn_scan_cannot_see() {
    assert_sorted_unique(COMMAND_SPELLING_MARKERS, "COMMAND_SPELLING_MARKERS");
    let root = repo_root();
    let mut violations: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    for path in git_ls_files_including_untracked(&["*.rs"]) {
        // This guard names the spellings it bans, so it cannot scan itself.
        if path.ends_with("rust_only_guard.rs") {
            continue;
        }
        // SCOPE FIX #17: was `let Ok(..) else { continue }` — a non-UTF-8
        // source file was silently exempt from the spelling scan.
        let content = read_scan_text(&root, &path);
        scanned += 1;
        for reason in command_new_spelling_violations(&content) {
            violations.push(format!("{path}: {reason}"));
        }
    }
    assert!(
        scanned > 100,
        "self-test: expected to scan many .rs files, scanned {scanned} — the \
         file list is broken and this guard is passing vacuously"
    );
    assert!(
        violations.is_empty(),
        "`Command::new` written in a spelling the spawn scan cannot see. Use \
         the canonical `Command::new(\"…\")` form so the interpreter ban still \
         applies:\n{}",
        violations.join("\n")
    );
}

/// SCOPE FIX #14 (2026-09-01) — the thirteenth hole, PROVEN BY PLANTING.
///
/// The Rust spawn scan looks for the literal `Command::new("`. Renaming the
/// type at the import site defeats it completely, and `.rs` is excluded from
/// the token scan, has no shebang, and is not a banned extension — so there is
/// no backstop whatsoever.
///
/// Measured on this checkout by planting four tracked `.rs` files:
///
/// | payload | result |
/// |---|---|
/// | `std::process::Command::new("python3")` (control) | FAILED, correctly |
/// | `use ...Command as Runner; Runner::new("python3")` | **20 passed — green** |
/// | `type Sh = std::process::Command; Sh::new("python3")` | **20 passed — green** |
/// | `use ...Command as C; C::new("node")` | **20 passed — green** |
///
/// Only the import line differs between row 1 and row 2. Reachable from any
/// compiled crate including `build.rs`, which executes on every `cargo build`,
/// and an inline `-c` payload means no interpreted-language FILE ever lands.
///
/// This bans the RENAME rather than enumerating one more alias name, because
/// enumerating the next name is the approach that has now been wrong fourteen
/// times. Zero legitimate aliased imports existed when this landed, so the ban
/// costs nothing; if one is ever genuinely needed, the canonical unaliased
/// form is always available and is the form the spawn scan can see.
#[test]
fn command_is_never_aliased_past_the_spawn_scan() {
    assert_sorted_unique(COMMAND_ALIAS_MARKERS, "COMMAND_ALIAS_MARKERS");
    let root = repo_root();
    let mut violations: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    for path in git_ls_files_including_untracked(&["*.rs"]) {
        // This guard names the markers it bans; scanning itself is
        // self-referential, exactly as the sibling spawn scan documents.
        if path.ends_with("crates/common/tests/rust_only_guard.rs") {
            continue;
        }
        let content = read_scan_text(&root, &path);
        scanned += 1;
        for reason in command_alias_violations(&content) {
            violations.push(format!("{path}: {reason}"));
        }
    }

    // Anti-vacuity: a glob that matches nothing, or a read that fails open,
    // would make this assertion trivially true — the exact false-OK class this
    // file exists to prevent.
    assert!(
        scanned > 100,
        "RUST-ONLY GUARD IS BLIND: scanned only {scanned} .rs file(s). The \
         enumeration broke and this guard is enforcing nothing."
    );

    assert!(
        violations.is_empty(),
        "RUST-ONLY VIOLATION: `std::process::Command` is renamed, which makes \
         every spawn in that file invisible to the `Command::new(\"` spawn \
         scan: {violations:?}. Use the canonical unaliased form so the scan \
         can see it. See SCOPE FIX #14 above — this exact shape was planted \
         and passed 20/20 green before this guard existed."
    );
}

/// Hole TWELVE — shell keywords and wrappers (2026-09-01).
///
/// `is_command_position` is the ONLY detector for all eleven `NODE_FAMILY`
/// runtimes: they are deliberately absent from `banned_tokens()` so that the
/// three real "SSM managed node" prose lines in `scripts/aws-autopilot.sh`
/// stay clean. That makes every gap in it a total blind spot for those
/// eleven.
///
/// The gap: the function split on a 9-entry separator list and then matched an
/// 11-entry introducer list. Shell KEYWORDS (`then`, `else`, `do`) and brace /
/// background operators (`{`, `&`) were in neither — so an invocation inside
/// `if …; then`, inside a `for … do` body, in a brace group, or after a
/// background job was invisible. Those are the dominant shapes across this
/// repository's 100 tracked shell scripts.
///
/// Nothing in the tree exploited it; this is a latent hole, closed before it
/// was used.
#[test]
fn scope_fix_2026_09_01_self_test() {
    // (1) MUST COUNT — the shapes that were invisible.
    for shape in [
        "if [ -f x ]; then node app.js; fi",
        "if [ -f x ]; then npx -y pkg; fi",
        "for f in *; do node app.js; done",
        "while read l; do npm ci; done",
        "{ node app.js; }",
        "sleep 1 & node app.js",
        "timeout 30 node app.js",
        "timeout 5m npx -y pkg",
        r#"bash -c "node app.js""#,
        r#"sh -c "npm ci""#,
    ] {
        assert!(
            count_node_invocations(shape) > 0,
            "self-test: {shape:?} is a node-family invocation in command \
             position and MUST be counted — it was invisible until 2026-09-01"
        );
    }

    // (2) MUST NOT COUNT — the false-positive half, which is the half that
    // matters. A guard whose first act is a false positive gets allowlisted,
    // and then it enforces nothing. The first three are REAL lines from
    // `scripts/aws-autopilot.sh`.
    for prose in [
        "# the SSM managed node is registered",
        "echo 'SSM managed node ready'",
        "  managed node instances are listed below",
        "echo --version node",
        "the do not disturb node was renamed",
        "# then node was mentioned in a comment",
    ] {
        assert_eq!(
            count_node_invocations(prose),
            0,
            "self-test: {prose:?} is PROSE, not an invocation — counting it \
             would be the false positive this guard cannot survive"
        );
    }

    // (3) The residual, pinned so it is not mistaken for covered.
    //
    // `docker run IMAGE node app.js` and `ssh HOST node app.js` remain
    // UNCOUNTED, and deliberately: consuming them needs an arbitrary bare word
    // (the image name, the hostname), and accepting bare words is exactly what
    // would make `managed node` a hit. The numeric arm exists because a
    // DURATION cannot be confused with English prose; an image name can.
    //
    // Asserted rather than described, so that if someone later widens the
    // detector this test tells them the trade-off they are making.
    for uncovered in ["docker run img node app.js", "ssh host node app.js"] {
        assert_eq!(
            count_node_invocations(uncovered),
            0,
            "self-test: {uncovered:?} is a KNOWN residual. If you have made it \
             count, confirm the must-not-count list above still passes — the \
             bare-word acceptance that covers this also covers `managed node`."
        );
    }
}

/// SCOPE FIX #17 (2026-09-02) — four holes, each bite-proven in BOTH
/// directions here because the live tree is clean of all four and the
/// real-tree tests therefore cannot demonstrate that anything is caught.
///
/// The false-POSITIVE half is the half that matters: the first version of
/// the `go`/`swift` widening counted "swift recovery is expected after a
/// reconnect" in a real comment, because a line that begins with a word is
/// command position by definition. A guard whose first act is a false
/// positive gets allowlisted within a week.
/// SCOPE FIX #18 (2026-09-05) — HOLE NINE: a managed Lambda runtime.
///
/// `count_node_invocations_in_line` requires a WORD boundary after the runtime
/// name, and `nodejs20.x` puts `j` there. So `runtime = "nodejs20.x"` in a
/// `.tf` file is scanned, matched against `node`, and REJECTED by `word_end` —
/// the same for `ruby3.2`, `java21`, `dotnet8`, `go1.x`. Only `python3.12`
/// survives, and only because the python matcher allows one digit suffix.
///
/// The tree is clean today: all 13 `aws_lambda_function` resources declare
/// `provided.al2023` with a `bootstrap` handler, which is what makes every
/// production Lambda a Rust binary. But that was a MEASUREMENT, never an
/// enforcement — the only pins were two POSITIVE `contains("provided.al2023")`
/// assertions covering 2 of the 13 files. A fourteenth Lambda declaring
/// `runtime = "nodejs20.x"` would have passed every guard in this file and put
/// a JavaScript runtime into production infrastructure under a rule whose
/// whole point is that there is none.
///
/// This is the same shape as scope fixes #8 through #17 and the reason is
/// identical every time: the hole was in what the guard LOOKED AT, not in its
/// token list. So this test does not add a token — it asks the question
/// directly of the thing that decides, which is the terraform.
#[test]
fn every_lambda_declares_the_rust_runtime() {
    const REQUIRED_RUNTIME: &str = "provided.al2023";
    let root = repo_root();
    let mut resources = 0usize;
    let mut violations: Vec<String> = Vec::new();

    // 2026-09-05 (SCOPE FIX #19, hole TEN): this was `read_dir`, which is
    // NOT recursive. Hole nine closed managed Lambda runtimes with a
    // scanner that reads one flat directory — and the very next
    // structural step any terraform codebase takes is `modules/`. The
    // first module subdirectory would have silently dropped every Lambda
    // in it out of the ONLY check that can see a managed runtime, because
    // the general token scanner is provably blind to `nodejs20.x`: the
    // digit after `node` fails its word-boundary test.
    //
    // Found by planting a module-directory Lambda declaring
    // `runtime = "nodejs20.x"` and watching all 27 tests stay green.
    // Same shape as every one of the nine holes before it: the hole was
    // in WHAT THE SCANNER LOOKED AT, never in its list of banned words.
    // SCOPE FIX #20 (hole ELEVEN, 2026-09-09): repo-wide, not `deploy/aws/`.
    //
    // Hole ten made this scan RECURSIVE (`read_dir` -> a glob) and nobody
    // re-asked the PREFIX. A `.tf` anywhere else — `infra/lambda.tf`,
    // `modules/report/main.tf` — was invisible to the ONLY check that can see
    // a managed runtime, and the anti-vacuity floor below still passed on the
    // thirteen under `deploy/aws`, so a fourteenth elsewhere never tripped it.
    // That is the identical "what does the scanner LOOK AT" failure, one level
    // out, INSIDE the fix for the previous hole — which is the eleventh time
    // this file has recorded that shape.
    //
    // `.tf.json` (terraform's HCL-JSON form) is enumerated too: `*.tf` does not
    // match it, and while `.json` IS token-scanned, the token scanner is
    // provably blind to `nodejs20.x` for the word-boundary reason above.
    let mut entries: Vec<String> = git_ls_files_including_untracked(&["."])
        .into_iter()
        .filter(|p| has_suffix_ci(p, ".tf") || has_suffix_ci(p, ".tf.json"))
        .collect();
    entries.sort();
    entries.dedup();

    for rel in entries {
        let body = read_scan_text(&root, &rel);
        let (found_res, found_viols) = scan_tf_lambda_runtimes(&rel, &body, REQUIRED_RUNTIME);
        resources += found_res;
        violations.extend(found_viols);
    }

    // Anti-vacuity. The floor is the thirteen production Lambdas that exist
    // today; it is a FLOOR and not an equality, so a new Lambda anywhere in
    // the tree raises the count rather than failing here — and the per-resource
    // check above is what judges its runtime.
    assert!(
        resources >= 13,
        "expected at least the 13 known aws_lambda_function resources, found {resources} — \
         the scanner is broken and would pass vacuously"
    );
    assert!(
        violations.is_empty(),
        "MANAGED LAMBDA RUNTIME (scope fix #18 — hole nine):\n{}\n\n\
         `rust-only-forever-lock-2026-07-19.md` requires every executable in the product \
         path to be Rust. A Lambda declaring a managed runtime (`nodejs20.x`, `python3.12`, \
         `java21`, `go1.x`, `ruby3.2`, `dotnet8`) puts another language into production, and \
         the invocation scanner CANNOT see it: it needs a word boundary after the runtime \
         name and a version digit is not one. Build the handler as a Rust binary and declare \
         `runtime = \"{REQUIRED_RUNTIME}\"` with `handler = \"bootstrap\"`, or add a dated \
         operator quote to the lock file FIRST and then relax this test.",
        violations.join("\n")
    );
}

/// Strip `#`, `//`, and single/multiline `/* ... */` HCL comments outside
/// double-quoted strings (including `${...}` interpolations) and heredocs
/// (`<<EOF` / `<<-EOF`), preserving newlines and replacing block-comment bytes
/// with spaces so adjacent tokens never merge.
fn strip_hcl_comments(body: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum HclFrame {
        String,
        Interp(usize),
    }

    let b = body.as_bytes();
    let n = b.len();
    let mut out = Vec::with_capacity(n);
    let mut stack: Vec<HclFrame> = Vec::new();
    let mut i = 0usize;
    while i < n {
        if matches!(stack.last(), Some(HclFrame::String)) {
            if b[i] == b'\\' {
                out.push(b[i]);
                if i + 1 < n {
                    out.push(b[i + 1]);
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if b[i] == b'$' && b.get(i + 1) == Some(&b'$') {
                out.push(b'$');
                out.push(b'$');
                i += 2;
                continue;
            }
            if b[i] == b'$' && b.get(i + 1) == Some(&b'{') {
                out.push(b'$');
                out.push(b'{');
                stack.push(HclFrame::Interp(0));
                i += 2;
                continue;
            }
            if b[i] == b'"' {
                out.push(b'"');
                stack.pop();
                i += 1;
                continue;
            }
            out.push(b[i]);
            i += 1;
            continue;
        }

        // Line comments `#` and `//`.
        if b[i] == b'#' || (b[i] == b'/' && b.get(i + 1) == Some(&b'/')) {
            while i < n && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // HCL2 block comments `/* ... */` (non-nesting).
        if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            out.push(b' ');
            i += 2;
            while i < n {
                if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    out.push(b' ');
                    i += 2;
                    break;
                }
                if b[i] == b'\n' {
                    out.push(b'\n');
                }
                i += 1;
            }
            continue;
        }
        // Heredocs `<<MARKER` / `<<-MARKER` until closing marker line.
        if b[i] == b'<' && b.get(i + 1) == Some(&b'<') {
            let mut j = i + 2;
            let indented = b.get(j) == Some(&b'-');
            if indented {
                j += 1;
            }
            let marker_start = j;
            while j < n && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'-') {
                j += 1;
            }
            let mut nl = j;
            if b.get(nl) == Some(&b'\r') {
                nl += 1;
            }
            if j > marker_start && b.get(nl) == Some(&b'\n') {
                let marker = &b[marker_start..j];
                let mut line_start = nl + 1;
                out.extend_from_slice(&b[i..line_start]);
                while line_start < n {
                    let mut line_end = line_start;
                    while line_end < n && b[line_end] != b'\n' {
                        line_end += 1;
                    }
                    let next_start = if line_end < n { line_end + 1 } else { n };
                    out.extend_from_slice(&b[line_start..next_start]);
                    let mut body_slice = &b[line_start..line_end];
                    if body_slice.ends_with(b"\r") {
                        body_slice = &body_slice[..body_slice.len() - 1];
                    }
                    if indented {
                        let first_non_ws = body_slice
                            .iter()
                            .position(|&c| c != b' ' && c != b'\t')
                            .unwrap_or(body_slice.len());
                        body_slice = &body_slice[first_non_ws..];
                    }
                    line_start = next_start;
                    if body_slice == marker {
                        break;
                    }
                }
                i = line_start;
                continue;
            }
        }
        if b[i] == b'"' {
            out.push(b'"');
            stack.push(HclFrame::String);
            i += 1;
            continue;
        }
        if b[i] == b'{'
            && let Some(HclFrame::Interp(depth)) = stack.last_mut()
        {
            *depth += 1;
        } else if b[i] == b'}'
            && let Some(HclFrame::Interp(depth)) = stack.last_mut()
        {
            if *depth == 0 {
                stack.pop();
            } else {
                *depth -= 1;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).expect("HCL comment stripping preserves valid UTF-8")
}

/// True when a comment-stripped HCL line opens a `resource "aws_lambda_function"`
/// block (tolerating multiple spaces/tabs left by stripped `/* ... */` comments).
fn line_starts_lambda_resource(line: &str) -> bool {
    let mut words = line.split_whitespace();
    while let Some(w) = words.next() {
        if w == "resource"
            && let Some(next) = words.next()
            && next.starts_with("\"aws_lambda_function\"")
        {
            return true;
        }
    }
    false
}

/// Inspects a single `.tf` or `.tf.json` file for `aws_lambda_function`
/// declarations and validates every `runtime` against `required_runtime`.
fn scan_tf_lambda_runtimes(rel: &str, body: &str, required_runtime: &str) -> (usize, Vec<String>) {
    let mut resources = 0usize;
    let mut violations = Vec::new();
    if has_suffix_ci(rel, ".tf.json") {
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(body) else {
            violations.push(format!("  {rel}: invalid JSON in .tf.json file"));
            return (resources, violations);
        };
        let mut check_lambda_obj =
            |name: &str, obj: &serde_json::Map<String, serde_json::Value>| {
                resources += 1;
                match obj.get("runtime").and_then(serde_json::Value::as_str) {
                    Some(rt) if rt == required_runtime => {}
                    Some(rt) => violations.push(format!(
                        "  {rel}: aws_lambda_function.{name} declares runtime = \"{rt}\" — not {required_runtime}"
                    )),
                    None => violations.push(format!(
                        "  {rel}: aws_lambda_function.{name} declares NO runtime"
                    )),
                }
            };
        let visit_res =
            |val: &serde_json::Value,
             check: &mut dyn FnMut(&str, &serde_json::Map<String, serde_json::Value>)| {
                let Some(lambdas) = val.get("aws_lambda_function") else {
                    return;
                };
                if let Some(map) = lambdas.as_object() {
                    for (name, cfg) in map {
                        if let Some(obj) = cfg.as_object() {
                            check(name, obj);
                        } else if let Some(arr) = cfg.as_array() {
                            for item in arr {
                                if let Some(obj) = item.as_object() {
                                    check(name, obj);
                                }
                            }
                        }
                    }
                } else if let Some(arr) = lambdas.as_array() {
                    for entry in arr {
                        if let Some(map) = entry.as_object() {
                            for (name, cfg) in map {
                                if let Some(obj) = cfg.as_object() {
                                    check(name, obj);
                                }
                            }
                        }
                    }
                }
            };
        if let Some(res) = doc.get("resource") {
            if let Some(arr) = res.as_array() {
                for item in arr {
                    visit_res(item, &mut check_lambda_obj);
                }
            } else {
                visit_res(res, &mut check_lambda_obj);
            }
        }
        return (resources, violations);
    }

    // Standard `.tf` HCL: strip `#`, `//`, and `/* ... */` comments and
    // brace-match the ENTIRE `resource "aws_lambda_function"` block.
    let stripped = strip_hcl_comments(body);
    let cleaned: Vec<&str> = stripped.lines().collect();
    let expected_rhs = format!("\"{required_runtime}\"");
    for (i, line) in cleaned.iter().enumerate() {
        if !line_starts_lambda_resource(line) {
            continue;
        }
        resources += 1;
        let mut depth: i32 = 0;
        let mut entered = false;
        let mut runtimes: Vec<String> = Vec::new();
        for probe in cleaned.iter().skip(i) {
            let mut in_str = false;
            let mut escaped = false;
            for b in probe.bytes() {
                if in_str {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        in_str = false;
                    }
                    continue;
                }
                match b {
                    b'"' => in_str = true,
                    b'{' => {
                        depth += 1;
                        entered = true;
                    }
                    b'}' => depth -= 1,
                    _ => {}
                }
            }
            if depth == 1
                && let Some((lhs, rhs)) = probe.split_once('=')
                && lhs.trim() == "runtime"
                && !rhs.trim_start().starts_with('=')
            {
                runtimes.push(rhs.trim().to_string());
            }
            if entered && depth <= 0 {
                break;
            }
        }
        if runtimes.is_empty() {
            violations.push(format!(
                "  {rel}: aws_lambda_function declares NO runtime within its block"
            ));
        } else {
            for rhs in runtimes {
                if rhs != expected_rhs {
                    violations.push(format!(
                        "  {rel}: aws_lambda_function declares runtime = {rhs} — not {required_runtime}"
                    ));
                }
            }
        }
    }
    (resources, violations)
}

#[test]
fn test_tf_json_and_deep_hcl_lambda_runtime_bypasses_are_caught() {
    let bad_json = r#"{
        "resource": {
            "aws_lambda_function": {
                "sneaky": {
                    "function_name": "sneaky",
                    "runtime": "nodejs20.x",
                    "handler": "index.handler"
                }
            }
        }
    }"#;
    let (res, viols) = scan_tf_lambda_runtimes("infra/sneaky.tf.json", bad_json, "provided.al2023");
    assert_eq!(res, 1);
    assert_eq!(viols.len(), 1, "must catch nodejs20.x inside .tf.json");
    let (res_upper, viols_upper) =
        scan_tf_lambda_runtimes("infra/sneaky.TF.JSON", bad_json, "provided.al2023");
    assert_eq!(res_upper, 1);
    assert_eq!(
        viols_upper.len(),
        1,
        "must catch .TF.JSON case-insensitively"
    );

    let mut deep_hcl = String::from("resource \"aws_lambda_function\" \"deep\" {\n");
    for n in 0..80 {
        deep_hcl.push_str(&format!("  # padding line {n}\n"));
    }
    deep_hcl.push_str("  runtime = \"python3.12\"\n}\n");
    let (res2, viols2) = scan_tf_lambda_runtimes("infra/deep.tf", &deep_hcl, "provided.al2023");
    assert_eq!(res2, 1);
    assert_eq!(viols2.len(), 1, "must catch runtime past line 60 in .tf");

    let commented_fake = "resource \"aws_lambda_function\" \"fake\" {\n  # runtime = \"provided.al2023\"\n  runtime = \"python3.12\"\n}\n";
    let (_, viols3) = scan_tf_lambda_runtimes("infra/fake.tf", commented_fake, "provided.al2023");
    assert_eq!(
        viols3.len(),
        1,
        "commented provided.al2023 must not hide python3.12"
    );

    // HCL `/* ... */` block comments must be stripped so they can neither
    // smuggle a fake `provided.al2023` nor prematurely close braces via `/* } */`,
    // while `/*` inside strings or heredocs must never swallow real resources.
    let block_comment_smuggle = concat!(
        "resource /* sneaky */ \"aws_lambda_function\" \"block_comment\" {\n",
        "  runtime = \"nodejs20.x\"\n",
        "  /*\n",
        "  runtime = \"provided.al2023\"\n",
        "  */\n",
        "}\n",
    );
    let (res4, viols4) =
        scan_tf_lambda_runtimes("infra/block.tf", block_comment_smuggle, "provided.al2023");
    assert_eq!(res4, 1);
    assert_eq!(
        viols4.len(),
        1,
        "multiline /* runtime = provided.al2023 */ must not hide nodejs20.x"
    );

    let block_comment_brace = concat!(
        "resource \"aws_lambda_function\" \"brace_smuggle\" {\n",
        "  /* } */\n",
        "  runtime = \"nodejs20.x\"\n",
        "}\n",
    );
    let (res5, viols5) =
        scan_tf_lambda_runtimes("infra/brace.tf", block_comment_brace, "provided.al2023");
    assert_eq!(res5, 1);
    assert_eq!(
        viols5.len(),
        1,
        "/* }} */ must not close the resource block before runtime = nodejs20.x"
    );

    let commented_out_resource = concat!(
        "/*\n",
        "resource \"aws_lambda_function\" \"commented_out\" {\n",
        "  runtime = \"nodejs20.x\"\n",
        "}\n",
        "*/\n",
    );
    let (res6, viols6) = scan_tf_lambda_runtimes(
        "infra/commented.tf",
        commented_out_resource,
        "provided.al2023",
    );
    assert_eq!(res6, 0, "block-commented resource must not be counted");
    assert!(viols6.is_empty());

    let wildcard_str_and_heredoc = concat!(
        "locals {\n",
        "  arn = \"${aws_s3_bucket.cold.arn}/*\"\n",
        "  doc = <<-EOT\n",
        "    path /* not a comment\n",
        "  EOT\n",
        "}\n",
        "resource \"aws_lambda_function\" \"after_wildcard\" {\n",
        "  runtime = \"nodejs20.x\"\n",
        "}\n",
    );
    let (res7, viols7) =
        scan_tf_lambda_runtimes("infra/wild.tf", wildcard_str_and_heredoc, "provided.al2023");
    assert_eq!(
        res7, 1,
        "`/*` inside strings or heredocs must not open a block comment and hide later resources"
    );
    assert_eq!(viols7.len(), 1);

    let clean_rust_lambda = concat!(
        "/* comment with /* */",
        "\nresource \"aws_lambda_function\" \"ok\" {\n",
        "  /* inline comment */ runtime = \"provided.al2023\" /* trailing */\n",
        "}\n",
    );
    let (res8, viols8) =
        scan_tf_lambda_runtimes("infra/ok.tf", clean_rust_lambda, "provided.al2023");
    assert_eq!(res8, 1);
    assert!(
        viols8.is_empty(),
        "valid Rust lambda with HCL block comments must stay clean: {viols8:?}"
    );
}

#[test]
fn scope_fix_2026_09_02_self_test() {
    // ---- H-a: a non-UTF-8 file is scanned, not skipped -------------------
    let mut latin1 = b"\xff\xfe# not utf-8 \xe9\n".to_vec();
    latin1.extend_from_slice(b"node app.js\n");
    assert!(
        std::str::from_utf8(&latin1).is_err(),
        "self-test fixture must be genuinely non-UTF-8 or it proves nothing"
    );
    let decoded = decode_scan_bytes(&latin1);
    assert_eq!(
        count_node_invocations(&decoded),
        1,
        "self-test: a file with invalid UTF-8 on line 1 must still have its \
         `node app.js` counted — `read_to_string(..).ok()` used to drop the \
         whole file"
    );
    let banned = banned_token();
    let mut latin1_py = b"\xff\xfe\n".to_vec();
    latin1_py.extend_from_slice(format!("{banned}3 -c 'x'\n").as_bytes());
    assert!(
        content_has_banned_invocation(&decode_scan_bytes(&latin1_py)),
        "self-test: the interpreter ban must survive a lossy decode too"
    );

    // ---- H-b: the program a `bash -c` shebang hands to bash ---------------
    assert_eq!(
        shebang_inline_payload("#!/usr/bin/env -S bash -c \"node app.js\"\n"),
        Some("node app.js".to_string())
    );
    assert_eq!(
        shebang_inline_payload("#!/bin/sh -ec 'npm ci'\nexit 0\n"),
        Some("npm ci".to_string())
    );
    for no_payload in [
        "#!/usr/bin/env -S bash -euo pipefail\n",
        "#!/bin/bash --norc\n",
        "#!/bin/bash -c\n",
        "#!/bin/bash\nnode app.js\n", // the body is the LINE scan's job
        "#!/usr/bin/env node\n",      // not bash; `shebang_runtime` owns it
    ] {
        assert_eq!(
            shebang_inline_payload(no_payload),
            None,
            "self-test: {no_payload:?} carries no inline program"
        );
    }
    assert!(
        count_node_invocations("#!/usr/bin/env -S bash -c \"node app.js\"\n") > 0,
        "self-test: the `bash -c` shebang payload must be counted — the line \
         scan cannot see past the `#!` prefix"
    );
    assert_eq!(
        count_node_invocations("#!/usr/bin/env -S bash -euo pipefail\necho hi\n"),
        0,
        "self-test: a flag cluster without `c` is not a payload"
    );
    assert!(content_has_banned_invocation(&format!(
        "#!/usr/bin/env -S sh -ec \"{banned}3 x.py\"\n"
    )));

    // ---- H-d: the compiled/VM toolchains MUST count ----------------------
    for shape in [
        "RUN go build ./...",
        "go run main.go",
        "  - run: go test ./...",
        "java -jar app.jar",
        "sudo java -version",
        "kotlinc Main.kt -include-runtime",
        "scala Main.scala",
        "groovy build.groovy",
        "dotnet run --project x",
        "julia script.jl",
        "Rscript analysis.R",
        "swift build -c release",
        "swift run",
        "ExecStart=/usr/bin/java -jar /opt/app.jar",
        "\"command\": \"java\"",
    ] {
        assert!(
            count_node_invocations(shape) > 0,
            "self-test: {shape:?} is a toolchain invocation in command \
             position and MUST count"
        );
    }

    // ---- H-d: the must-NOT-count half ------------------------------------
    // The first is a REAL line from `.github/workflows/ci.yml:423`; the
    // `governor` line is the only `Cargo.lock` package whose name contains a
    // family member as a substring; the `swift recovery` line is the real
    // false positive the first version of this fix produced.
    for prose in [
        "          sudo rm -rf /usr/share/dotnet \\",
        "name = \"governor\"",
        "java-properties = \"0.1\"",
        "url = \"https://docs.oracle.com/java/tutorial/\"",
        "RUN cargo build --release",
        "sudo cargo build",
        "chmod -R 0755 /opt/app",
        "cp -R src dst",
        "swift recovery is expected after a reconnect",
        "go to the next step once the gate is green",
        "go. Then re-run the gate",
        "  - name: go",
        "myRscript=1",
        "# java -jar app.jar (commented out)",
    ] {
        assert_eq!(
            count_node_invocations(prose),
            0,
            "self-test: {prose:?} is PROSE or a non-invocation — counting it \
             would be the false positive this guard cannot survive"
        );
    }

    // The pinned residual, asserted so it is not mistaken for covered:
    // a bare `"command": "go"` is indistinguishable from the word and stays
    // uncounted, while the same shape with an unambiguous runtime counts.
    assert_eq!(count_node_invocations("\"command\": \"go\""), 0);
    assert_eq!(count_node_invocations("\"command\": \"node\""), 1);

    // ---- H-d: the deliberate exclusions, pinned ---------------------------
    for excluded in ["awk", "jq", "sed", "perl", "R"] {
        assert!(
            !NODE_FAMILY.contains(&excluded),
            "self-test: `{excluded}` is deliberately NOT in NODE_FAMILY — see \
             the docblock (jq runs the All Green gate; perl lives in \
             `banned_tokens()`; bare `R` is `chmod -R`)"
        );
    }
    assert!(
        banned_tokens().iter().any(|t| t == "perl"),
        "self-test: perl is banned by `banned_tokens()`, which is why it is \
         not duplicated in NODE_FAMILY"
    );
    for member in [
        "java", "kotlin", "kotlinc", "scala", "groovy", "go", "dotnet", "julia", "Rscript", "swift",
    ] {
        assert!(
            NODE_FAMILY.contains(&member),
            "self-test: `{member}` must be banned"
        );
    }
    // SCOPE FIX #21 (2026-09-18): the nine entries below were `*.java`-style
    // git pathspecs; they are now case-folded EXTENSION names. `*.R`/`*.r`
    // collapsed to one `r` because the case dimension no longer exists.
    for ext in ["java", "kt", "kts", "scala", "go", "cs", "swift", "r"] {
        assert!(
            BANNED_FILE_EXTENSIONS.contains(&ext),
            "self-test: `{ext}` must be a banned file extension"
        );
    }

    // ---- H-c: the untracked enumeration is a SUPERSET of the tracked one --
    let tracked = git_ls_files(&["."]);
    let all = git_ls_files_including_untracked(&["."]);
    assert!(all.len() >= tracked.len());
    assert!(
        tracked.iter().all(|t| all.binary_search(t).is_ok()),
        "self-test: every tracked file must also appear in the tracked+untracked set"
    );
}

/// SCOPE FIX #21 (2026-09-18) — the two CRITICAL scope holes, bite-proven.
///
/// Both were found by an adversarial sweep told to assume the previous ten
/// fixes had missed something, and both were then VERIFIED BY HAND against
/// this repository before any code moved (`audit-findings-2026-04-17.md`
/// Rule 10 puts subagent findings at roughly 45% real, so a finding is not a
/// fact until the probe runs).
///
/// Neither hole was an active violation: the tree was clean of both. They were
/// LATENT, which is the shape this file's own header warns about — *"a guard
/// is only as good as its SCOPE, and scope errors are invisible by
/// construction: they produce green, not red."*
#[test]
fn scope_fix_2026_09_18_self_test() {
    // ---- 11a: the extension filter is CASE-FOLDED ------------------------
    //
    // `core.ignorecase` is unset here, so `git ls-files -- '*.py'` does NOT
    // match `scripts/tv_verify_case.PY` (probed live; the plant was deleted).
    // A pathspec-based ban was therefore evaded by one keystroke.
    for evasion in [
        "scripts/evil.PY",
        "scripts/build.JS",
        "deploy/deploy.GO",
        "tools/MyScript.Py",
        "crates/app/native.C",
    ] {
        assert!(
            !banned_extension_files(&[evasion.to_string()]).is_empty(),
            "self-test: `{evasion}` must be caught — the extension check is \
             case-folded precisely so an uppercase rename cannot evade it"
        );
    }
    // …and the filter must not fire on anything legitimate. A false positive
    // here is the failure mode that gets a guard allowlisted within a week.
    for allowed in [
        "crates/app/src/main.rs",
        "Cargo.toml",
        "README.md",
        "scripts/deploy.sh",
        "deploy/aws/terraform/main.tf",
        "Makefile", // no extension at all
    ] {
        assert!(
            banned_extension_files(&[allowed.to_string()]).is_empty(),
            "self-test: `{allowed}` must NOT be flagged"
        );
    }

    // ---- 11b: `**/*.tf` MISSES root-level files --------------------------
    //
    // A git pathspec of the form `**/<pat>` requires at least one directory
    // component, so `**/*.tf` cannot match a `.tf` at the repository root —
    // while bare `*.tf` matches at EVERY depth. The managed-runtime check
    // (`every_lambda_declares_the_rust_runtime`) is the ONLY check in this
    // file that can see `runtime = "nodejs20.x"` at all: the token scanner is
    // provably blind to it, because `node` inside `nodejs20.x` is followed by
    // a digit and fails `is_command_position`'s word-boundary test. So a
    // root-level `lambda.tf` declaring a node runtime cleared every gate.
    //
    // This is pinned against REAL tracked files rather than a plant, so it
    // stays true without anyone having to re-run a probe: this repository has
    // root-level tracked `.md` files (README.md, CLAUDE.md, …) and the two
    // pathspec forms disagree about them by construction.
    let deep_only = git_ls_files(&["**/*.md"]);
    let every_depth = git_ls_files(&["*.md"]);
    let root_level: Vec<&String> = every_depth.iter().filter(|p| !p.contains('/')).collect();
    assert!(
        !root_level.is_empty(),
        "self-test: this repository must have at least one root-level tracked \
         .md file for the pathspec-depth proof to mean anything"
    );
    for root in &root_level {
        assert!(
            !deep_only.contains(root),
            "self-test: `**/*.md` must NOT match the root-level `{root}` — if \
             it does, git's pathspec semantics changed and the `*.tf` fix in \
             `every_lambda_declares_the_rust_runtime` needs re-deriving"
        );
        assert!(
            every_depth.contains(root),
            "self-test: bare `*.md` MUST match the root-level `{root}`"
        );
    }
}

/// SCOPE FIX #21, part 3 — HOLE THIRTEEN: a VARIABLE-ROOTED program path.
///
/// `is_command_position` accepted `/usr/bin/node`, `./bin/node` and
/// `~/bin/node`, and rejected `$HOME/bin/node` — because the binary-path arm
/// required the segment to start with `/`, `.` or `~`. That rejected form is
/// the nvm / asdf / rbenv / `$GOROOT` idiom, i.e. the one a real CI script is
/// most likely to be written in, and `count_node_invocations_in_line` is the
/// ONLY detector for all 21 `NODE_FAMILY` names.
///
/// The tree is CLEAN of every shape below — this closes a LATENT hole.
///
/// Bite-proven in BOTH directions, which is the half that matters: the
/// must-NOT-count block is what stops this guard becoming the false-positive
/// engine that gets a guard allowlisted within a week.
#[test]
fn dollar_rooted_program_paths_are_command_position_self_test() {
    // ---- must COUNT: the runtime really is being executed ----------------
    for line in [
        "$HOME/bin/node app.js",
        "\t$HOME/.nvm/bin/npm ci",
        "ExecStart=$HOME/bin/node /opt/app.js",
        "RUN $HOME/bin/npm ci",
        "  run: $GOROOT/bin/go build ./...",
    ] {
        assert_eq!(
            count_node_invocations_in_line(line),
            1,
            "hole THIRTEEN: `{line}` executes a banned runtime and must count"
        );
    }

    // ---- must NOT count: prose, and the paths that were already fine ------
    //
    // The `$`-rooted arm additionally requires the segment to END in `/`, so
    // a `$` anywhere else on the line cannot drag a word into command
    // position. `SSM managed node` is the live line from
    // `scripts/aws-autopilot.sh` that this guard must never flag.
    for line in [
        "# the $COST of a managed node is not the point",
        "echo \"restarts the box, node counts stay flat\"",
        "  - name: SSM managed node inventory",
        "# see $HOME for where node would live if we used it",
        "see /usr/local/ node is where it would go",
        "unpack into $HOME/bin/ node comes later",
    ] {
        assert_eq!(
            count_node_invocations_in_line(line),
            0,
            "hole THIRTEEN: `{line}` is a MENTION and must not count — a \
             guard whose first act is a false positive gets allowlisted"
        );
    }

    // ---- the HONEST residual: a bare word in the prefix stops the parser -
    //
    // `$(dirname $0)/node` and `${NODE_HOME}/bin/node` both EXECUTE the
    // runtime and both count 0. `$(` and `{` are each consumed earlier as a
    // separator, so what reaches the binary-path arm is the bare word
    // `dirname $0)/` / `NODE_HOME}/bin/`. Accepting a bare word there would
    // make `SSM managed node` a build failure, and a guard whose first act
    // is a false positive gets allowlisted within a week.
    //
    // Asserted rather than omitted: a silent gap is rediscovered, an
    // asserted one is a decision on the record. If this is ever closed, the
    // fix must ALSO keep the must-NOT-count block below green.
    for line in [
        "$(dirname $0)/node build.js",
        "${NODE_HOME}/bin/node app.js",
    ] {
        assert_eq!(
            count_node_invocations_in_line(line),
            0,
            "hole THIRTEEN residual: `{line}` executes a banned runtime and \
             is NOT caught — a bare word in the prefix stops the parser \
             deliberately. If you closed this, update the arm's comment too."
        );
    }
    // ---- a path that NAMES a runtime and RUNS another counts BOTH --------
    //
    // `.../versions/node/v20.11.0/bin/npm` is the real nvm layout: `node`
    // names the installed toolchain directory and `npm` is the program.
    // Both are `NODE_FAMILY` names and both are genuinely on the line, so 2
    // is the honest answer — asserting 1 here would be asserting that the
    // scanner should skip one of two banned names it correctly found.
    assert_eq!(
        count_node_invocations_in_line("\t$HOME/.nvm/versions/node/v20.11.0/bin/npm ci"),
        2,
        "hole THIRTEEN: the nvm layout names `node` in the path AND runs \
         `npm`; both are banned runtimes and both must count"
    );

    // ---- the baselines must still hold -----------------------------------
    for line in ["/usr/bin/node app.js", "./bin/node app.js", "node app.js"] {
        assert_eq!(
            count_node_invocations_in_line(line),
            1,
            "hole THIRTEEN: the pre-existing form `{line}` must still count"
        );
    }
}

/// Files in this checkout (tracked, or untracked and not ignored) whose bytes
/// contain the banned interpreter's name, ASCII case-insensitive. Audit L9,
/// 2026-10-05: no file in that language exists, but the word itself was in
/// 263 files (vendor references, archived plans, rule files quoting the
/// operator verbatim, and this guard's own prose). Verbatim operator quotes
/// may not be edited, so zero is not reachable; the count may only fall.
/// Lower this number in the same change that removes a mention.
const BANNED_WORD_FILE_CEILING: usize = 263;

fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
}

#[test]
fn banned_word_file_count_never_grows() {
    let root = repo_root();
    let needle = banned_token().into_bytes();
    let mut with_word: Vec<String> = Vec::new();
    for path in git_ls_files_including_untracked(&[]) {
        // A tracked file deleted in the working tree is not a mention.
        let Ok(bytes) = std::fs::read(root.join(&path)) else {
            continue;
        };
        if contains_ascii_case_insensitive(&bytes, &needle) {
            with_word.push(path);
        }
    }
    assert!(
        with_word.len() <= BANNED_WORD_FILE_CEILING,
        "the banned interpreter's name now appears in {} files, above the ceiling of {}. \
         A new mention was added; reword it (say \"the banned interpreter\"). Files:\n{}",
        with_word.len(),
        BANNED_WORD_FILE_CEILING,
        with_word.join("\n")
    );
    assert_eq!(
        with_word.len(),
        BANNED_WORD_FILE_CEILING,
        "the banned interpreter's name now appears in fewer files ({}); lower \
         BANNED_WORD_FILE_CEILING to match, so the ratchet keeps the gain",
        with_word.len()
    );
}

#[test]
fn banned_word_scan_self_test() {
    let needle = banned_token().into_bytes();
    let mut upper = needle.clone();
    upper.make_ascii_uppercase();
    assert!(contains_ascii_case_insensitive(&upper, &needle));
    assert!(contains_ascii_case_insensitive(
        &[b"x ".as_slice(), &needle, b" y"].concat(),
        &needle
    ));
    assert!(!contains_ascii_case_insensitive(b"pyth on", &needle));
    assert!(!contains_ascii_case_insensitive(b"", &needle));
}

/// SCOPE FIX #23 (2026-10-26, audit plan item J5) — the interpreter aliases
/// count in command position, and the words they share with prose do not.
#[test]
fn scope_fix_2026_10_26_alias_self_test() {
    // One must-count row per alias added to NODE_FAMILY.
    for shape in [
        "nodejs server.js",
        "bunx some-pkg",
        "ts-node app.ts",
        "tsx watch src/main.ts",
        "corepack enable",
        "pypy script.py",
        "pypy3 -m http.server",
        "ipython -c 'x'",
        "jupyter nbconvert --execute x.ipynb",
        "micropython main.py",
        "pwsh -File x.ps1",
        "powershell -Command Get-Item",
        "tclsh build.tcl",
        "wish gui.tcl",
        "expect -f login.exp",
        "expect login.exp",
        "osascript -e 'beep'",
        "elixir run.exs",
        "erl -noshell -s app start",
        "runghc Main.hs",
        "ghc -O2 Main.hs",
        "RUN pwsh -c x",
        "ExecStart=/usr/bin/nodejs /opt/app.js",
        "\"command\": \"tsx\"",
        "if true; then pypy3 x; fi",
    ] {
        assert!(
            count_node_invocations(shape) > 0,
            "self-test: {shape:?} invokes an interpreter alias in command position and MUST count"
        );
    }
    // A `ts-node` / `nodejs` / `pypy3` call is ONE invocation, not two: the
    // canonical name inside the alias is not a separate word.
    for single in ["ts-node app.ts", "nodejs app.js", "pypy3 x.py", "bunx pkg"] {
        assert_eq!(count_node_invocations(single), 1, "self-test: {single:?}");
    }

    // Must NOT count: prose, Rust, and the real lines in this tree that carry
    // `expect` / `ghc` as words.
    for prose in [
        // scripts/bench-gate.selftest.sh: a shell FUNCTION named `expect`.
        "expect() {",
        "expect \"31/31 uniform +24..30% drift, all budgets OK -> PASS (was false RED)\" 0 \"$A\"",
        "expect \"8/8 regressing but spread ~74 pts -> still FAILS (not uniform)\" 2 \"$C\"",
        // downsize-instance.yml: `expect` after a `;` inside an echo.
        "echo \"::warning::busy; expect a red deploy-aws run and ignore it.\"",
        // ci.yml: `/opt/ghc` is a path being deleted, not a compiler run.
        "          sudo rm -rf /usr/share/dotnet /usr/local/lib/android /opt/ghc \\",
        "                      /opt/ghc \\",
        // Rust `.expect(` and prose uses.
        "let v = r.expect(\"boot config\");",
        "expect: 200",
        "expect a clean run",
        "wish list for the next release",
        "wish: none",
        "# pwsh -File x.ps1 (commented out)",
        "the tsx extension is banned",
    ] {
        assert_eq!(
            count_node_invocations(prose),
            0,
            "self-test: {prose:?} is prose or a non-invocation and must not count"
        );
    }

    // The banned frontend/markup extensions, case-insensitively.
    let planted: Vec<String> = [
        "web/App.vue",
        "web/Page.SVELTE",
        "site/index.astro",
        "legacy/index.htm",
        "legacy/page.XHTML",
        "pkg/engine.wasm",
        "tools/login.EXP",
        "mac/run.applescript",
        "mac/run.scpt",
        "ps/Mod.psm1",
        "ps/Mod.psd1",
        "web/x.wat",
        "docs/demo.vue",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    assert_eq!(
        banned_extension_files(&planted).len(),
        planted.len(),
        "self-test: every planted frontend/markup file must be caught"
    );
    for kept in ["web/index.html", "assets/logo.svg", "src/vue_notes.rs"] {
        assert!(
            banned_extension_files(&[kept.to_string()]).is_empty(),
            "self-test: {kept:?} is not a banned extension"
        );
    }
}

// ---- SCOPE FIX #23 (2026-10-26, audit plan item J5): `brew` -----------------
//
// CLAUDE.md's BANNED list names `brew`, and `scripts/setup-observability.sh`
// ran `brew install jq` anyway: nothing enforced the line. Homebrew is not a
// language runtime, so it is not in NODE_FAMILY; it is a package manager that
// pulls unpinned binaries onto the machine, which the "every version pinned"
// principle forbids. Counted in COMMAND POSITION with the same parser as the
// runtimes, so `"install it from brew"` in a message is prose.
//
// Shrink-only budget, measured 2026-10-26 after the setup-observability fix.
// Each remaining row says what it is:
//   - `.claude/hooks/post-compact-recovery.sh`: the BANNED list itself,
//     `| brew |`, where the `|` reads as a pipe (prose, pinned).
//   - `.claude/settings.json`: the `Bash(brew *)` permission entry, where the
//     `(` reads as a subshell (config, pinned).
//   - `Makefile`: an error message `(brew install jq)`, same `(` shape.
//   - `scripts/questdb-tunnel.sh` (2): two `fail` messages, `(macOS: brew
//     install awscli)` and `macOS: brew install --cask …`, where the `(` and
//     the `macOS:` key shape read as command position (prose, pinned).
//   - `scripts/tv-tunnel/install-mac.sh`: a REAL `brew install --cask
//     tailscale` on the operator's Mac. Outside this change's scope; the
//     budget pins it so it cannot grow and forces the row down when it goes.
const BREW_BUDGET: &[(&str, usize)] = &[
    (".claude/hooks/post-compact-recovery.sh", 1),
    (".claude/settings.json", 1),
    ("Makefile", 1),
    ("scripts/questdb-tunnel.sh", 2),
    ("scripts/tv-tunnel/install-mac.sh", 1),
];

/// `brew` in command position on non-comment lines.
fn count_brew_invocations(content: &str) -> usize {
    let mut hits = 0usize;
    for line in content.lines() {
        if is_comment_line(line) {
            continue;
        }
        let mut from = 0usize;
        while let Some(rel) = line[from..].find("brew") {
            let at = from + rel;
            let end = at + "brew".len();
            let before_ok = line[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-');
            let after_ok = line[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-');
            if before_ok && after_ok && is_command_position(line, at) {
                hits += 1;
            }
            from = end;
        }
    }
    hits
}

#[test]
fn brew_invocations_only_shrink() {
    assert_sorted_unique(
        &BREW_BUDGET.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
        "BREW_BUDGET",
    );
    let mut counted: Vec<(String, usize)> = Vec::new();
    for (path, content) in load_invocation_scan_files() {
        let n = count_brew_invocations(&content);
        if n > 0 || BREW_BUDGET.iter().any(|(p, _)| *p == path) {
            counted.push((path, n));
        }
    }
    let (over, under) = github_script_budget_drift(&counted, BREW_BUDGET);
    assert!(
        over.is_empty(),
        "BANNED: `brew` in command position {over:?} (path, actual, budget). CLAUDE.md \
         bans brew: it installs unpinned binaries. Print an install hint instead, or \
         pin a release download. Do NOT raise BREW_BUDGET."
    );
    assert!(
        under.is_empty(),
        "SHRINK THE RATCHET: fewer `brew` invocations than budgeted {under:?}; lower \
         BREW_BUDGET in the same PR."
    );
}

#[test]
fn brew_scan_self_test() {
    for shape in [
        "brew install jq",
        "    brew install jq --quiet 2>/dev/null && echo ok",
        "if x; then brew install gh; fi",
        "sudo brew upgrade",
        "RUN brew install x",
        "  - run: brew install jq",
        "/opt/homebrew/bin/brew install jq",
    ] {
        assert!(
            count_brew_invocations(shape) > 0,
            "self-test: {shape:?} runs brew and MUST count"
        );
    }
    for prose in [
        "warn \"get the binary from https://jqlang.org/download/\"",
        "require_cli gh \"brew install gh\"",
        "fail \"Tailscale app not installed and brew not available\"",
        "# brew install jq (commented)",
        "homebrew-core is a tap",
        "brewery",
        "check_cmd \"curl\" \"apt install curl\"",
    ] {
        assert_eq!(
            count_brew_invocations(prose),
            0,
            "self-test: {prose:?} is not a brew invocation"
        );
    }
}

#[test]
fn command_spelling_and_alias_detector_bites() {
    // Positive cases for `command_new_spelling_violations`: turbofish,
    // whitespace/newlines/comments inside the path, UFCS, and raw-string args.
    for evasive in [
        r#"Command::new::<&str>("node")"#,
        r#"Command::new::<&'static str>("git")"#,
        r#"Command::new::/*c*/<&str>("git")"#,
        r#"Command ::new("git")"#,
        r#"Command:: new("git")"#,
        r#"Command::new ("git")"#,
        "Command::new\n    (\"git\")",
        "Command::\n    new(\"git\")",
        r#"Command::/*x*/new("git")"#,
        r#"<std::process::Command>::new("git")"#,
        r#"<std::process::Command >::new("git")"#,
        "Command::new(r\"git\")",
        "Command::new(r#\"git\"#)",
        "Command::new(\n    r#\"git\"#\n)",
    ] {
        assert!(
            !command_new_spelling_violations(evasive).is_empty(),
            "spelling detector must bite on evasive form: {evasive}"
        );
    }

    // Negative cases for `command_new_spelling_violations`: canonical forms,
    // comments, string literals, and unrelated types.
    for clean in [
        r#"Command::new("git")"#,
        "Command::new(\n    \"git\",\n)",
        "Command::new(program)",
        "Command::new(r)",
        r#"// Command::new::<&str>("node")"#,
        r#"/* Command::new::<&str>("node") */"#,
        r#"let s = "Command::new::<&str>(\"node\")";"#,
        r##"let s = r#"Command::new::<&str>("node")"#;"##,
        r#"MyCommand::new::<&str>("git")"#,
    ] {
        assert!(
            command_new_spelling_violations(clean).is_empty(),
            "spelling detector must not false-positive on: {clean}"
        );
    }

    // Positive cases for `command_alias_violations`: single-line and multiline
    // `use ... Command as ...` and `type ... = ... Command;`.
    for alias in [
        "use std::process::Command as C;",
        "use std::process::{Command as C, Stdio};",
        "use std::process::{\n    Command as C,\n};",
        "use std::process::Command\n    as Runner;",
        "use std::process::Command /* c */ as C;",
        "pub use tokio::process::Command as TokioCmd;",
        "type Sh = std::process::Command;",
        "type Sh =\n    std::process::Command;",
        "type Sh = Command;",
        "pub type Sh = /*c*/ tokio::process::Command;",
    ] {
        assert!(
            !command_alias_violations(alias).is_empty(),
            "alias detector must bite on: {alias}"
        );
    }

    // Negative cases for `command_alias_violations`: unaliased imports,
    // lookalike type names, comments, and string literals (including real
    // test fixtures in sibling guard tests).
    for clean in [
        "use std::process::Command;",
        "type DialedDepthCommands = Vec<DialedDepthCommand>;",
        r#"let fixture = "use std::process::{\n    Command as C,\n};";"#,
        "// type Sh = std::process::Command;",
        "/* use std::process::Command as C; */",
        r#"let s = "type Sh = Command;";"#,
    ] {
        assert!(
            command_alias_violations(clean).is_empty(),
            "alias detector must not false-positive on: {clean}"
        );
    }
}

#[test]
fn evasion_hardening_detector_bites() {
    let banned = banned_token();

    // 1. Spawn extractor catches turbofish, multiline, comment-split, UFCS,
    //    and raw-string invocations of banned runtimes.
    for evasive in [
        format!(r#"Command::new::<&str>("{banned}")"#),
        format!("Command::new\n    (\"{banned}\")"),
        format!("Command::/*c*/new(\"{banned}\")"),
        format!(r#"<std::process::Command>::new("{banned}")"#),
        format!("Command::new(r#\"{banned}\"#)"),
    ] {
        assert!(
            !rust_spawn_violations(&evasive).is_empty(),
            "rust_spawn_violations must bite on: {evasive}"
        );
    }
    assert!(
        rust_spawn_violations(&format!(r#"let s = "Command::new::<&str>(\"{banned}\")";"#))
            .is_empty(),
        "string literal data must not trigger rust_spawn_violations"
    );

    // 2. Non-literal spawn counter catches evasive spellings on variable args
    //    and ignores literals, comments, and strings.
    for evasive in [
        "Command::new(program)",
        "Command::new::<&str>(program)",
        "Command::new\n    (program)",
        "Command::/*c*/new(program)",
        "<std::process::Command>::new(program)",
    ] {
        assert_eq!(
            non_literal_spawn_count(evasive),
            1,
            "non_literal_spawn_count must bite on: {evasive}"
        );
    }
    for clean in [
        r#"Command::new("git")"#,
        r#"Command::new::<&str>("git")"#,
        "Command::new(r#\"git\"#)",
        r#"let s = "Command::new(program)";"#,
        "// Command::new(program)",
    ] {
        assert_eq!(
            non_literal_spawn_count(clean),
            0,
            "non_literal_spawn_count must be 0 for: {clean}"
        );
    }

    // 3. `env -S KEY=VAL ...` shebangs (including `-u`/`-C` arg flags).
    assert_eq!(
        shebang_runtime("tool", "#!/usr/bin/env -S NODE_ENV=prod FOO=1 node\n"),
        Some("node".to_string())
    );
    assert_eq!(
        shebang_runtime("tool", "#!/usr/bin/env -S -u PATH FOO=bar deno run\n"),
        Some("deno".to_string())
    );
    assert_eq!(shebang_runtime("tool", "#!/usr/bin/env -S FOO=1\n"), None);
    assert_eq!(
        shebang_inline_payload("#!/usr/bin/env -S FOO=1 BAR=2 bash -c \"node app.js\"\n"),
        Some("node app.js".to_string())
    );
    assert_eq!(
        shebang_inline_payload("#!/usr/bin/env -S -u PATH FOO=1 sh -ec 'npm ci'\n"),
        Some("npm ci".to_string())
    );
    assert_eq!(
        shebang_inline_payload("#!/usr/bin/env -S FOO=1 bash -euo pipefail\n"),
        None
    );

    // 4. `.github/actions/**` and case-insensitive YAML extensions.
    assert!(is_ci_yaml_path(".github/workflows/ci.yml"));
    assert!(is_ci_yaml_path(".github/workflows/ci.YAML"));
    assert!(is_ci_yaml_path(".github/actions/setup/action.yml"));
    assert!(is_ci_yaml_path(".github/actions/nested/action.YAML"));
    assert!(!is_ci_yaml_path(".github/dependabot.yml"));
    assert!(!is_ci_yaml_path(".github/actions/README.md"));
    assert!(!is_ci_yaml_path("deploy/ci.yml"));
}
