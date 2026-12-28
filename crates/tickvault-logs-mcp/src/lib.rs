//! tickvault-logs MCP server — Rust port of
//! the retired reference implementation, formerly under
//! `scripts/mcp-servers/tickvault-logs/` (rust-only purge phase 2c, 2026-07-18).
//!
//! Behavior-parity port: same 14 tools, same tool names, same inputSchema
//! JSON, same output shapes, same JSON-RPC 2.0 newline-delimited stdio
//! framing (MCP 2024-11-05 subset), same FNV-1a signature hash (bit-exact),
//! same hand-rolled AWS SigV4 signing chain. The parity harness
//! (`tests/parity.rs`) drives BOTH this binary and the surviving legacy
//! server over an identical scripted transcript and diffs the responses
//! after a defined normalization.
//!
//! Design goals mirror the legacy original:
//!   - Read-only by default: never writes, never mutates repo state.
//!   - Structured JSON out — one tool per question.
//!   - Cold path, out-of-process: not bound by the hot-path zero-alloc
//!     rules (this process never touches the tick pipeline).
//!
//! Known deliberate deviations from the retired reference implementation (each documented at the
//! deviation site and in the PR body):
//!   - Repo-root resolution: legacy uses `__file__`; this binary resolves
//!     the repo root from `TICKVAULT_MCP_REPO_ROOT` (if set + resolved),
//!     else walks up from the current dir looking for `.mcp.json` /
//!     `config/claude-mcp-endpoints.toml`, else uses the current dir.
//!     The `.mcp.json` launcher runs from the repo root, so the resolved
//!     root is identical in practice.
//!   - Error TEXT for OS/library-level failures (spawn errors, HTTP
//!     transport errors, invalid-regex details) necessarily differs from
//!     the legacy runtime's exception strings; the surrounding JSON shape is
//!     identical. The parity harness's masking covers ONLY cutoff_utc,
//!     the grep invalid-regex error detail, and `matches`-array sort
//!     order; transport-error text is NOT masked — the parity transcript
//!     AVOIDS transport-error paths (the mock HTTP server is always up).
//!   - stdout write failures (broken pipe): this binary ignores stdout
//!     write/flush errors and exits 0 at stdin EOF; the legacy runtime dies exit 1
//!     with a BrokenPipeError traceback on stderr. Unreachable in the
//!     real MCP lifecycle (the client holds the pipe open until it
//!     closes our stdin); the Rust direction is strictly safer.
//!   - grep_codebase with an absolute `path` outside the repo root:
//!     PARITY-MATCHED since review r3 — the first match returns the
//!     legacy runtime 3.11 `Path.relative_to` ValueError text through the
//!     -32000 `tool grep_codebase failed: ...` wrap (previously ok:true
//!     with lossy absolute paths — a success-vs-error class divergence).
//!     Since review r4 (2026-07-18) the POSIX `//`-root is also
//!     parity-matched: pathlib_lexical preserves an exactly-two-slash
//!     root (pathlib rule) and the rel computation compares pathlib
//!     PARTS, so `path="//<root>/sub"` errors like the legacy runtime ('//' and
//!     '/' are different root parts) instead of failing open, and a
//!     `//`-prefixed outside path quotes the `//` form byte-for-byte.
//!     Residuals (exact list):
//!       1. Quoting: the replicated text uses plain single quotes;
//!          the legacy runtime uses repr(), which would escape a quote/control
//!          character inside a path — unreachable for real repo/fixture
//!          paths.
//!       2. NUL byte in the `path` arg (review r4, 2026-07-18):
//!          adversarial-client-only input. The legacy runtime raises -32000
//!          "embedded null byte" at os.walk/open; Rust's read_dir Err is
//!          swallowed by the walk's `else return Ok(())` arm, answering
//!          ok:true with 0 matches. Divergence class: ok-empty-vs-error,
//!          rust in the FAIL-SAFE direction (empty result, no error text,
//!          no data exposure). Deliberately unchanged.
//!   - app_log_tail `date`: REFUSED unless YYYY-MM-DD since 2026-09-27
//!     (the date is joined into a path, so a path-shaped value reached
//!     files outside the log directory). The old review-r3 parity for a
//!     dotted date like "x/./y" is retired with it.
//!   - list_novel_signatures `since_minutes` overflow: PARITY-MATCHED
//!     since review r6 (2026-07-18) — the bare `Duration::minutes` call
//!     PANICKED (whole-process abort, all later requests dropped) for
//!     |m| >= 153_722_867_280_913. `novel_cutoff` now replicates
//!     the legacy runtime's OverflowError bands byte-for-byte through the -32000
//!     wrap (empirically mapped, thresholds in the fn doc): 32-bit
//!     C-int days overflow (the `tools::c_int_overflow_msg()` text —
//!     a byte-assembled WIRE VALUE, see `RUNTIME_NAME_BYTES`),
//!     timedelta days magnitude ("days={n}; must have magnitude
//!     <= 999999999"), and "date value out of range" for cutoffs
//!     outside legacy's year 1..=9999 — and the server keeps serving.
//!     No residual.
//!   - Non-ASCII JSON escaping (`json.dumps` `ensure_ascii=True`):
//!     PARITY-MATCHED since review r8 (2026-07-18) — the inner
//!     tool-result text, the outer JSON-RPC envelope line, and the
//!     self-test demo blocks all pass through
//!     `legacy_compat::ensure_ascii`, replicating the legacy runtime's default escaping
//!     (every char >= U+007F, DEL included, as lowercase `\uXXXX`;
//!     astral chars as UTF-16 surrogate pairs). Previously raw UTF-8
//!     rode the wire (e.g. a runbook em-dash), a byte divergence the
//!     harness's inner canonicalization absorbed but real-transcript
//!     byte diffing showed. Verified live: the inner tool-result text
//!     for find_runbook_for_code("WS-GAP-05") over the real repo is now
//!     byte-identical to the retired reference implementation's. No ESCAPING residual on the stdio
//!     wire; the envelope's key ORDER (insertion vs sorted) and compact
//!     vs `", "`/`": "` separators remain the pre-existing documented
//!     canonicalization, unrelated to escaping. Outbound HTTP request
//!     bodies (CloudWatch filterPattern) remain raw UTF-8 vs legacy's
//!     escaped form — semantically identical JSON, each side signs its
//!     own bytes, not part of the parity wire.
//!   - errors.jsonl files containing invalid UTF-8 (review LOW-1,
//!     2026-07-18): the legacy oracle's `read_text()` raised
//!     UnicodeDecodeError → the -32000 `tool ... failed:` LOUD failure
//!     for the whole call. Rust lossy-decodes (U+FFFD replacement — the
//!     pre-existing app_log_tail behavior) in tail_errors /
//!     list_novel_signatures / signature_history: the binary line fails
//!     the per-line JSON parse and is skipped, every valid JSON line
//!     still parses. Strictly MORE AVAILABLE than legacy (valid lines
//!     preserved instead of a whole-call error). Pre-fix Rust silently
//!     dropped the WHOLE file while still listing it in files_scanned —
//!     the worst of both. A genuinely unreadable file (io error) keeps
//!     the skip-continue semantics. The parity transcript uses
//!     valid-UTF-8 files only, so the byte-parity gate is unaffected.

#![cfg_attr(not(test), deny(unsafe_code))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![deny(clippy::print_stdout)]
#![deny(clippy::print_stderr)]
#![deny(clippy::dbg_macro)]
#![cfg_attr(not(test), deny(unused_must_use))]
#![cfg_attr(not(test), warn(clippy::let_underscore_must_use))]

pub mod config;
pub mod doctor;
pub mod legacy_compat;
pub mod rpc;
pub mod selftest;
pub mod signature;
pub mod sigv4;
pub mod sql_gate;
pub mod tools;
pub mod triage;

#[cfg(test)]
pub(crate) mod test_fifo {
    #[cfg(unix)]
    pub(crate) fn create_fifo(path: &std::path::Path) -> std::io::Result<()> {
        #[cfg(not(target_vendor = "apple"))]
        {
            rustix::fs::mknodat(
                rustix::fs::CWD,
                path,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::from_bits_truncate(0o600),
                0,
            )
            .map_err(std::io::Error::from)
        }

        #[cfg(target_vendor = "apple")]
        {
            use std::os::unix::ffi::OsStrExt as _;
            type PosixModeT = u16;
            unsafe extern "C" {
                fn mkfifo(path: *const std::ffi::c_char, mode: PosixModeT) -> std::ffi::c_int;
            }
            let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
            // SAFETY: `c_path` is a valid NUL-terminated path passed to POSIX `mkfifo`.
            let rc = unsafe { mkfifo(c_path.as_ptr(), 0o600) };
            if rc == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_create_fifo_creates_real_fifo_handles_eexist_and_rejects_interior_nul() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::FileTypeExt as _;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("tv-mcp-test-fifo-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir temp dir");

        let fifo = dir.join("sample.fifo");
        create_fifo(&fifo).expect("create_fifo should succeed on fresh path");
        let meta = std::fs::symlink_metadata(&fifo).expect("stat created fifo");
        assert!(
            meta.file_type().is_fifo(),
            "created path must be a real FIFO"
        );

        let eexist = create_fifo(&fifo).expect_err("duplicate create_fifo must fail with EEXIST");
        assert_eq!(
            eexist.kind(),
            std::io::ErrorKind::AlreadyExists,
            "expected AlreadyExists on duplicate FIFO, got {eexist:?}"
        );

        let nul_path = dir.join(std::ffi::OsStr::from_bytes(b"bad\0name.fifo"));
        let nul_err = create_fifo(&nul_path).expect_err("interior NUL byte must be rejected");
        assert_eq!(
            nul_err.kind(),
            std::io::ErrorKind::InvalidInput,
            "expected InvalidInput on interior NUL byte, got {nul_err:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
