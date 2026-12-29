//! The 14 MCP tools — behavior-parity ports of the retired reference implementation's tool functions
//! (`tool_tail_errors` .. `tool_cloudwatch_logs`) + the advertised registry
//! (byte-identical names / descriptions / inputSchema values; object key
//! ORDER is normalized by the parity harness, array order is preserved).
//!
//! Documented bounded deviations from the legacy runtime (each also listed in the PR
//! body; none reachable from the parity transcript):
//!   - Non-object JSON lines in errors.jsonl.* are skipped/filtered
//!     gracefully where legacy would raise AttributeError.
//!   - Non-string values for string-typed args produce a typed error
//!     instead of the legacy runtime's TypeError text.
//!   - OS/library-level failure TEXT (spawn errors, transport errors,
//!     invalid-regex details, JSON-decode details) differs from the legacy runtime's
//!     exception strings; the surrounding JSON shape is identical. The
//!     parity harness masks ONLY cutoff_utc, the grep invalid-regex error
//!     detail, and sorts `matches` arrays — transport-error text is NOT
//!     masked; the transcript AVOIDS those paths (the mock is always up).
//!   - Invalid UTF-8 in log files: legacy read_text() raises (tool error);
//!     Rust skips the file (tail/history) — the app's sinks are UTF-8.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::config::{self, Ctx, Env, RealEnv};
use crate::legacy_compat::{
    decode_utf8_ignore, decode_utf8_replace, legacy_fnmatch, legacy_int, legacy_slice_chars,
    legacy_splitlines, legacy_urllib_quote,
};
use crate::signature::signature_hash;
use crate::sigv4::{
    AmzNow, build_cloudwatch_sigv4_request_paged, filter_and_trim_portal_events,
    parse_cloudwatch_events_unsorted, parse_portal_logs_raw,
};

pub const ERRORS_JSONL_PREFIX: &str = "errors.jsonl";
pub const SUMMARY_FILENAME: &str = "errors.summary.md";
pub const AUTO_FIX_LOG: &str = "auto-fix.log";

/// Subprocess poll granularity while waiting on a spawned child
/// (parity: the retired reference implementation subprocess timeout loop).
const PROC_POLL_INTERVAL_MS: u64 = 25;

/// How long the parent waits for one pipe reader to reach end-of-stream after
/// the child has exited or been killed.
///
/// # The hang this bounds
///
/// `run_with_timeout` enforced its timeout against the CHILD and not against
/// the READERS. On the success path it called `join()` on both reader threads
/// with no bound, and `read_to_end` returns only at EOF — which arrives when
/// EVERY holder of the pipe's write end has closed it, not when the child
/// exits. A child that backgrounds anything (`&`, `nohup`, `docker compose up
/// -d` — which this repository's own session hook runs) leaves a GRANDCHILD
/// holding the inherited pipe, so EOF never comes, `join()` never returns, and
/// the MCP server hangs inside the function whose entire purpose is a timeout.
///
/// This is the same class as the `tiny_server` accept loop bounded in #1883: a
/// blocking call with nothing to notice a deadline with.
///
/// Five seconds because the child is already gone by this point — the pipes
/// either drain immediately or a grandchild is holding them, and no amount of
/// further waiting distinguishes the two.
const PROC_READER_DRAIN_TIMEOUT_MS: u64 = 5_000;

/// Bytes ONE captured stream may hold. 8 MiB.
///
/// The previous `read_to_end` had no ceiling, so a chatty or looping child
/// could grow the parent's heap without limit — the unbounded-growth shape this
/// repository bans everywhere else.
///
/// Honest consequence of capping: at the cap the reader stops and its end of
/// the pipe drops, so a child that keeps writing takes an EPIPE and usually
/// dies. That is a REPORTED death — the exit code reaches the caller — and it
/// is the better half of the trade against an unbounded parent heap.
const PROC_CAPTURE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Appended to `stderr` when a reader did not reach end-of-stream in time.
///
/// It goes into the OUTPUT rather than only a `bool`, because the failure it
/// describes is silent by construction: the caller otherwise sees a successful
/// exit code beside a short or empty stream and has no way to tell that from a
/// command that genuinely printed nothing.
const PROC_CAPTURE_TRUNCATED_NOTICE: &str = "\n[tickvault-logs-mcp] capture INCOMPLETE: a pipe \
     reader did not reach end-of-stream within the drain budget, so the output above may be \
     partial. The usual cause is a background grandchild that inherited the pipe and is still \
     holding it open.\n";
/// Subprocess timeout for `git log` (parity: the retired reference implementation timeout=10).
const GIT_LOG_TIMEOUT_SECS: u64 = 10;
/// Subprocess timeout for `docker compose ps` (parity: the retired reference implementation timeout=15).
const DOCKER_PS_TIMEOUT_SECS: u64 = 15;

/// Raw bytes of the retired runtime's own name. WIRE VALUE, not prose — two
/// tool error strings and one advertised `inputSchema` description echo it
/// byte-for-byte (parity-pinned against the legacy server), so it is
/// assembled from bytes here and its name never appears in this repository
/// (operator directive 2026-08-01) while the bytes stay byte-for-byte
/// IDENTICAL on the wire. Pinned by `runtime_name_wire_bytes_are_unchanged`.
const RUNTIME_NAME_BYTES: &[u8] = &[0x50, 0x79, 0x74, 0x68, 0x6f, 0x6e];
const RUNTIME_NAME: &str = match core::str::from_utf8(RUNTIME_NAME_BYTES) {
    Ok(s) => s,
    // Unreachable: ASCII. Evaluated at COMPILE time — a bad edit is a
    // build error, never a runtime panic.
    Err(_) => panic!("RUNTIME_NAME bytes are not valid UTF-8"),
};

/// `novel_cutoff` band-1 error text (the C-int `OverflowError` the legacy
/// server raised). WIRE VALUE — see `RUNTIME_NAME_BYTES`.
fn c_int_overflow_msg() -> String {
    format!("{RUNTIME_NAME} int too large to convert to C int")
}

/// Advertised `grep_codebase.pattern` schema description. WIRE VALUE —
/// byte-identical to the legacy registry; see `RUNTIME_NAME_BYTES`.
fn grep_pattern_description() -> String {
    format!("{RUNTIME_NAME} regex (anchors, character classes supported)")
}

// ---------------------------------------------------------------------------
// Small legacy-runtime-parity helpers
// ---------------------------------------------------------------------------

/// Maximum regex pattern length accepted by [`tool_grep_codebase`] (bytes).
const GREP_PATTERN_MAX_BYTES: usize = 1_024;

/// Compiled NFA and DFA size cap for [`tool_grep_codebase`] regexes (256 KiB).
const GREP_REGEX_SIZE_LIMIT_BYTES: usize = 256 * 1024;

/// legacy text-mode universal-newline translation (`\r\n`/`\r` -> `\n`) —
/// applied everywhere the retired reference implementation reads files / subprocess output in text
/// mode (read_text, open(..., "r"), subprocess text=True).
///
/// Short-circuits with `Cow::Borrowed` when no `\r` byte is present, avoiding a
/// redundant 64 MiB `String` allocation on Linux `\n`-delimited logs.
fn legacy_textmode(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\r') {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// Owned counterpart of [`legacy_textmode`] that moves `text` untouched when
/// it contains no `\r`.
fn legacy_textmode_owned(text: String) -> String {
    if !text.contains('\r') {
        text
    } else {
        legacy_textmode(&text).into_owned()
    }
}

/// Forward streaming line iterator over raw bytes matching [`legacy_splitlines`]
/// (`\n`, `\r\n`, `\r`) without decoding the whole file or allocating a `Vec<&str>`.
struct RawLines<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> RawLines<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }
}

impl<'a> Iterator for RawLines<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.bytes.len() {
            return None;
        }
        let start = self.pos;
        let mut i = start;
        while i < self.bytes.len() {
            match self.bytes[i] {
                b'\n' => {
                    self.pos = i + 1;
                    return Some(&self.bytes[start..i]);
                }
                b'\r' => {
                    self.pos = if i + 1 < self.bytes.len() && self.bytes[i + 1] == b'\n' {
                        i + 2
                    } else {
                        i + 1
                    };
                    return Some(&self.bytes[start..i]);
                }
                _ => i += 1,
            }
        }
        self.pos = self.bytes.len();
        Some(&self.bytes[start..])
    }
}

/// Reverse streaming line iterator over raw bytes yielding the exact reverse
/// sequence of [`RawLines`] (and [`legacy_splitlines`]) in O(1) memory.
struct RevRawLines<'a> {
    bytes: &'a [u8],
    end: usize,
    done: bool,
}

impl<'a> RevRawLines<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        if bytes.is_empty() {
            return Self {
                bytes,
                end: 0,
                done: true,
            };
        }
        let end = if bytes.ends_with(b"\r\n") {
            bytes.len() - 2
        } else if bytes.ends_with(b"\n") || bytes.ends_with(b"\r") {
            bytes.len() - 1
        } else {
            bytes.len()
        };
        Self {
            bytes,
            end,
            done: false,
        }
    }
}

impl<'a> Iterator for RevRawLines<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let mut i = self.end;
        while i > 0 && self.bytes[i - 1] != b'\n' && self.bytes[i - 1] != b'\r' {
            i -= 1;
        }
        let line = &self.bytes[i..self.end];
        if i == 0 {
            self.done = true;
            self.end = 0;
        } else if self.bytes[i - 1] == b'\n' && i >= 2 && self.bytes[i - 2] == b'\r' {
            self.end = i - 2;
        } else {
            self.end = i - 1;
        }
        Some(line)
    }
}

/// legacy file-object line iteration semantics AFTER universal-newline
/// translation, with terminators stripped: `"a\nb\n"` -> ["a","b"],
/// `"a\nb"` -> ["a","b"], `""` -> [].
fn legacy_file_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut v: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        v.pop();
    }
    v
}

/// legacy `lines[-limit:]` slice (handles 0 => everything, negatives).
fn legacy_neg_slice<T>(lines: &[T], limit: i64) -> &[T] {
    let n = lines.len() as i64;
    let start = if limit > 0 {
        (n - limit).max(0)
    } else {
        (-limit).min(n)
    };
    &lines[start as usize..]
}

/// legacy `datetime.isoformat()` for an offset-aware datetime: seconds,
/// `.ffffff` only when the microseconds are non-zero, offset as `+HH:MM`.
fn legacy_isoformat(dt: &chrono::DateTime<chrono::FixedOffset>) -> String {
    use chrono::{Offset, Timelike};
    let micros = dt.nanosecond() / 1_000;
    let mut s = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    if micros != 0 {
        s.push_str(&format!(".{micros:06}"));
    }
    let secs = dt.offset().fix().local_minus_utc();
    let sign = if secs < 0 { '-' } else { '+' };
    let a = secs.abs();
    s.push_str(&format!("{sign}{:02}:{:02}", a / 3600, (a % 3600) / 60));
    s
}

/// Resolved, trimmed env-var read: returns `None` when unset, empty/whitespace,
/// or an unresolved `.mcp.json` `${...}` placeholder.
fn env_resolved(env: &dyn Env, key: &str) -> Option<String> {
    env.get(key)
        .filter(|v| config::is_resolved(Some(v)))
        .map(|v| v.trim().to_string())
}

// ---------------------------------------------------------------------------
// errors.jsonl.* discovery + event parsing (the retired reference implementation:209-237)
// ---------------------------------------------------------------------------

const MAX_ERROR_LOG_DIR_ENTRIES: usize = 4_096;

/// Strict match for `errors.jsonl` or hourly rotation `errors.jsonl.YYYY-MM-DD-HH`,
/// rejecting temporary/backup/unrelated files sharing the prefix.
fn is_errors_jsonl_filename(name: &str) -> bool {
    if name == ERRORS_JSONL_PREFIX {
        return true;
    }
    let Some(suffix) = name.strip_prefix("errors.jsonl.") else {
        return false;
    };
    let b = suffix.as_bytes();
    b.len() == 13
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7 | 10) || c.is_ascii_digit())
}

/// Newest-first list of errors.jsonl.* files, with the 2026-07-05 grace
/// window merging the legacy top-level dir when `dir_path` is `machine/`.
/// Duplicate rotation names prefer the machine copy.
pub fn iter_errors_jsonl_files(dir_path: &Path) -> Vec<(String, PathBuf)> {
    use std::collections::BTreeMap;
    let mut seen: BTreeMap<String, PathBuf> = BTreeMap::new();
    let legacy_parent = if dir_path.file_name().and_then(|n| n.to_str()) == Some("machine") {
        dir_path.parent().map(Path::to_path_buf)
    } else {
        None
    };
    for candidate in [legacy_parent, Some(dir_path.to_path_buf())]
        .into_iter()
        .flatten()
    {
        if !candidate.is_dir() {
            continue;
        }
        if let Ok(rd) = std::fs::read_dir(&candidate) {
            for entry in rd.flatten().take(MAX_ERROR_LOG_DIR_ENTRIES) {
                if !entry.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_errors_jsonl_filename(&name) {
                    // Later dir (machine) overwrites the legacy copy — same as
                    // the legacy dict assignment.
                    seen.insert(name, entry.path());
                }
            }
        }
        // Wave-27: directly probe the last 48 UTC hours + bare `errors.jsonl`
        // (O(48) lstats) so active current-hour error logs are never missed
        // when `read_dir` reaches MAX_ERROR_LOG_DIR_ENTRIES in arbitrary order.
        let bare = candidate.join("errors.jsonl");
        if std::fs::symlink_metadata(&bare).is_ok_and(|m| m.file_type().is_file()) {
            seen.insert("errors.jsonl".to_string(), bare);
        }
        let now_utc = chrono::Utc::now();
        for hours_ago in 0..48i64 {
            let ts = now_utc - chrono::Duration::hours(hours_ago);
            let name = format!("errors.jsonl.{}", ts.format("%Y-%m-%d-%H"));
            let path = candidate.join(&name);
            if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
                seen.insert(name, path);
            }
        }
    }
    // Wave-33 H7(e): sort by filesystem mtime descending (falling back to
    // filename descending) so an active bare `errors.jsonl` is ordered by its
    // true recency instead of sorting dead last behind rotated `errors.jsonl.2*`.
    let mut decorated: Vec<(Option<std::time::SystemTime>, String, PathBuf)> = seen
        .into_iter()
        .map(|(name, path)| {
            let mtime = std::fs::symlink_metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok());
            (mtime, name, path)
        })
        .collect();
    decorated.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    decorated
        .into_iter()
        .map(|(_, name, path)| (name, path))
        .collect()
}

/// legacy `_parse_event`: strip, skip empty, JSON-parse or None.
pub fn parse_event(line: &str) -> Option<Value> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(t).ok()
}

/// `_signature_hash(ev.get("code"), ev.get("target") or "", ev.get("message") or "")`
/// over a parsed event object (non-string fields degrade to None/"" — a
/// documented deviation; legacy would raise on non-string values).
fn event_signature(ev: &Map<String, Value>) -> String {
    let code = ev.get("code").and_then(Value::as_str);
    let target = ev.get("target").and_then(Value::as_str).unwrap_or("");
    let message = ev.get("message").and_then(Value::as_str).unwrap_or("");
    signature_hash(code, target, message)
}

// ---------------------------------------------------------------------------
// File-backed tools
// ---------------------------------------------------------------------------

/// Bytes one log-file read may hold, taken from the END of the file. 32 MiB.
///
/// Every file tool used `std::fs::read`, which loads the whole file: a
/// day's `app.YYYY-MM-DD.log` on the box runs to gigabytes, and one tool
/// call held all of it (plus its line index) in this process's heap. Tail
/// tools only ever wanted the end, so the end is what is read. Each reply
/// says when a file was cut (`truncated` / `truncated_files`), so a short
/// history never reads as a complete one.
pub const LOG_READ_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Lines `app_log_tail` and `triage_log_tail` may return in one reply.
/// `limit <= 0` used to mean "every line", which on a full log was the
/// whole file as one JSON reply.
pub const LOG_TAIL_MAX_LINES: i64 = 5_000;

/// Bytes one call may read across ALL `errors.jsonl.*` files. 128 MiB.
///
/// Each file is already capped at `LOG_READ_MAX_BYTES`, but the files rotate
/// hourly and are never pruned by this tool, so a per-file cap alone scales
/// with how many hours of history sit in the directory. Files past the budget
/// are named in `skipped_files`, newest files first read.
pub const LOG_SCAN_MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

/// Bytes one runbook or rule file may hold before the runbook finder skips
/// it. 4 MiB: the largest file in the four trees is about 540 KB today.
pub const RUNBOOK_FILE_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Open a regular file without following symlinks or blocking on FIFOs
/// (`O_NOFOLLOW | O_NONBLOCK` + `fstat` regular-file verification).
pub(crate) fn open_regular_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
        opts.custom_flags(flags);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to read non-regular file",
        ));
    }
    Ok(file)
}

/// Read at most the last `cap` bytes of `path`. Returns `(buf, start, truncated)`
/// where `&buf[start..]` holds only whole lines (without shifting `buf`). When
/// `truncated` is `true`, the file was longer than `cap`: if the window landed
/// mid-line, `start` advances past the partial first line.
fn read_tail_capped(path: &Path, cap: u64) -> std::io::Result<(Vec<u8>, usize, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = open_regular_nofollow(path)?;
    let len = file.metadata()?.len();
    if len <= cap {
        // Read the length seen at the size check, not to EOF: a file that
        // grows meanwhile would otherwise end mid-line while reporting
        // `truncated = false`.
        let mut out = Vec::with_capacity(
            usize::try_from(len)
                .unwrap_or(0)
                .min(LOG_READ_MAX_BYTES as usize),
        );
        file.take(len).read_to_end(&mut out)?;
        return Ok((out, 0, false));
    }
    // Probe one byte before the window into a stack `[u8; 1]` so we never read
    // it into `out` and never `memmove` up to 32 MiB with `out.remove(0)`.
    file.seek(SeekFrom::Start(len - cap - 1))?;
    let mut probe = [0u8; 1];
    match file.read_exact(&mut probe) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Ok((Vec::new(), 0, true));
        }
        Err(e) => return Err(e),
    }
    let starts_on_boundary = probe[0] == b'\n';
    let mut out = Vec::with_capacity(
        usize::try_from(cap)
            .unwrap_or(0)
            .min(LOG_READ_MAX_BYTES as usize),
    );
    file.take(cap).read_to_end(&mut out)?;
    let start = if starts_on_boundary {
        0
    } else {
        match out.iter().position(|&b| b == b'\n') {
            Some(newline) => newline + 1,
            None => out.len(),
        }
    };
    Ok((out, start, true))
}

/// Locate the start offset of the last `limit` newline-terminated lines (plus an
/// unterminated last line) in `bytes` without mutating or moving the buffer.
/// Returns `(start_offset, total_lines)` where `&bytes[start_offset..]` is the
/// kept tail and `total_lines` is the line count of `bytes` by `\n` bytes.
///
/// Scans backward from the end to find `start_offset` in `O(tail_bytes)` time
/// (eliminating both the double forward scan and the 32 MiB `drain` `memmove`).
/// Splitting on `\n` alone keeps at least `limit` lines under the legacy
/// splitter too, which also breaks on `\r` and a few other separators.
fn keep_last_lines(bytes: &[u8], limit: i64) -> (usize, usize) {
    if bytes.is_empty() {
        return (0, 0);
    }
    // Every non-empty slice has `(# of '\n' in bytes[..end]) + 1` lines,
    // whether or not it ends with a trailing '\n'.
    let end = if bytes.last() == Some(&b'\n') {
        bytes.len() - 1
    } else {
        bytes.len()
    };
    if limit <= 0 {
        let total = bytes[..end].iter().filter(|&&b| b == b'\n').count() + 1;
        return (bytes.len(), total);
    }
    let keep = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut newlines_seen = 0usize;
    let mut start = 0usize;
    let mut cut_idx: Option<usize> = None;
    for (idx, &b) in bytes[..end].iter().enumerate().rev() {
        if b == b'\n' {
            newlines_seen += 1;
            if newlines_seen == keep {
                start = idx + 1;
                cut_idx = Some(idx);
                break;
            }
        }
    }
    let total = match cut_idx {
        Some(idx) => newlines_seen + bytes[..idx].iter().filter(|&&b| b == b'\n').count() + 1,
        None => newlines_seen + 1,
    };
    (start, total)
}

fn clamp_tail_limit(limit: i64) -> i64 {
    if limit <= 0 || limit > LOG_TAIL_MAX_LINES {
        LOG_TAIL_MAX_LINES
    } else {
        limit
    }
}

/// Read a whole UTF-8 file through ONE open, refusing it past `cap`:
/// `Ok(None)` when the file holds more than `cap` bytes. A separate size
/// check followed by `read_to_string` would still load a file that grew in
/// between. Reading raw bytes first avoids false `InvalidData` errors when a
/// multi-byte UTF-8 sequence straddles `cap + 1`.
fn read_whole_capped(path: &Path, cap: u64) -> std::io::Result<Option<String>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    open_regular_nofollow(path)?
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Ok(None);
    }
    let text = String::from_utf8(bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(text))
}

/// Adds to an error-log reply which files it covers and how fresh the newest
/// is. With NO file the reply is a failure: a host that never ran the app and
/// one that ran it without an error would otherwise both answer "0 errors".
fn describe_error_files(reply: &mut Value, dir: &Path, files: &[(String, PathBuf)]) {
    let Some(obj) = reply.as_object_mut() else {
        return;
    };
    let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    obj.insert("files_scanned".to_string(), json!(names));
    // `iter_errors_jsonl_files` sorts newest first.
    let Some((_, newest)) = files.first() else {
        obj.insert("ok".to_string(), json!(false));
        obj.insert(
            "error".to_string(),
            json!(format!(
                "no error log files found in {}: nothing was checked, so this is NOT zero \
                 errors. The app has not run on this host; use cloudwatch_logs for production",
                dir.to_string_lossy()
            )),
        );
        return;
    };
    let modified = std::fs::symlink_metadata(newest)
        .and_then(|m| m.modified())
        .ok()
        .map(|t| {
            chrono::DateTime::<chrono::Utc>::from(t)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        });
    obj.insert("newest_file_modified_utc".to_string(), json!(modified));
}

/// the retired reference implementation `tool_tail_errors`.
pub fn tool_tail_errors(ctx: &Ctx, limit: i64, code: Option<&str>) -> Value {
    let limit = clamp_tail_limit(limit);
    let dir_path = ctx.machine_logs_dir();
    let files = iter_errors_jsonl_files(&dir_path);
    let mut events: Vec<Value> = Vec::new();
    let mut truncated_files: Vec<String> = Vec::new();
    let mut skipped_files: Vec<String> = Vec::new();
    let mut unreadable_files: Vec<String> = Vec::new();
    let mut scanned_bytes: u64 = 0;
    for (name, f) in &files {
        let remaining_budget = LOG_SCAN_MAX_TOTAL_BYTES.saturating_sub(scanned_bytes);
        if remaining_budget == 0 {
            skipped_files.push(name.clone());
            continue;
        }
        // 2026-07-18 review LOW-1: lossy-decode (the app_log_tail
        // behavior) instead of silently dropping a WHOLE errors file on
        // invalid UTF-8 while still listing it in files_scanned — every
        // valid JSON line keeps parsing; a binary line fails the
        // per-line JSON parse and is skipped by the existing per-line
        // semantics. Wave-26: genuinely unreadable files are surfaced in
        // `unreadable_files` rather than vanishing silently.
        let per_file_cap = LOG_READ_MAX_BYTES.min(remaining_budget);
        let Ok((bytes, start, cut)) = read_tail_capped(f, per_file_cap) else {
            unreadable_files.push(name.clone());
            continue;
        };
        let tail = &bytes[start..];
        scanned_bytes = scanned_bytes.saturating_add(bytes.len() as u64);
        if cut {
            truncated_files.push(name.clone());
        }
        let needed = limit.saturating_sub(events.len() as i64);
        let fast_start = if code.is_none() {
            keep_last_lines(tail, needed).0
        } else {
            0
        };
        let mut scan_slice = |slice: &[u8]| -> bool {
            for raw_line in RevRawLines::new(slice) {
                let line = String::from_utf8_lossy(raw_line);
                let Some(ev) = parse_event(&line) else {
                    continue;
                };
                if let Some(want) = code {
                    let got = ev
                        .as_object()
                        .and_then(|o| o.get("code"))
                        .and_then(Value::as_str);
                    if got != Some(want) {
                        continue;
                    }
                }
                events.push(ev);
                if events.len() as i64 >= limit {
                    return true;
                }
            }
            events.len() as i64 >= limit
        };
        if !scan_slice(&tail[fast_start..]) && fast_start > 0 {
            scan_slice(&tail[..fast_start]);
        }
        if events.len() as i64 >= limit {
            break;
        }
    }
    let mut reply = json!({
        "dir": dir_path.to_string_lossy(),
        "count": events.len(),
        "truncated_files": truncated_files,
        "skipped_files": skipped_files,
        "unreadable_files": unreadable_files,
        "events": events,
    });
    describe_error_files(&mut reply, &dir_path, &files);
    reply
}

struct NovelInfo {
    code: Value,
    severity: Value,
    target: Value,
    message_trunc: String,
    first_seen_ts: Option<chrono::DateTime<chrono::FixedOffset>>,
}

/// legacy's `ts_str.replace("Z", "+00:00")` + `datetime.fromisoformat`.
fn parse_event_ts(ev: &Map<String, Value>) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let ts_str = ev.get("timestamp").and_then(Value::as_str)?;
    if ts_str.is_empty() {
        return None;
    }
    let normalised = ts_str.replace('Z', "+00:00");
    chrono::DateTime::parse_from_rfc3339(&normalised).ok()
}

/// Pure cutoff computation for `since_minutes` — MINUTES scale, never
/// seconds (legacy: `datetime.now(timezone.utc) - timedelta(minutes=...)`).
/// Pinned with an injected `now` by `tests::novel_cutoff_is_minutes_scale`:
/// a `Duration::minutes` -> `Duration::seconds` mutation moves the cutoff
/// 60x closer to `now` and fails that test.
///
/// NEVER panics for ANY i64 (PR #1644 R6 CRITICAL: bare
/// `chrono::Duration::minutes` aborted the whole server for
/// |m| >= 153_722_867_280_913). `Err` replicates the legacy runtime's exception
/// bands BYTE-EXACTLY (empirically mapped against the merge-base
/// the retired reference implementation, 2026-07-18; each `str(exc)` is wrapped by the dispatch
/// into `-32000 tool list_novel_signatures failed: {msg}`):
///  1. `timedelta(minutes=m)` computes `days = floor(m / 1440)` and
///     converts it to a C int (32-bit) BEFORE the magnitude check —
///     `days` outside i32 (|m| >= 3_092_376_453_120 pos /
///     -3_092_376_453_121 neg, incl. i64::MIN/MAX) raises
///     the C-int `OverflowError` — exact wire text built by
///     `c_int_overflow_msg()`.
///  2. `days` inside i32 but |days| > 999_999_999 raises
///     `OverflowError: days={days}; must have magnitude <= 999999999`.
///  3. timedelta constructible but `now - td` outside legacy's datetime
///     range [0001-01-01T00:00:00, 9999-12-31T23:59:59.999999] raises
///     `OverflowError: date value out of range`.
///  4. otherwise the cutoff is returned (the whole legacy success band
///     sits far inside chrono's representable/Duration ranges — max
///     |m| in it is ~4.2e9 minutes, vs chrono's 1.5e14 bound).
fn novel_cutoff(
    now: chrono::DateTime<chrono::Utc>,
    since_minutes: i64,
) -> Result<chrono::DateTime<chrono::Utc>, String> {
    let days = since_minutes.div_euclid(1440);
    if days > i64::from(i32::MAX) || days < i64::from(i32::MIN) {
        return Err(c_int_overflow_msg());
    }
    if days.abs() > 999_999_999 {
        return Err(format!("days={days}; must have magnitude <= 999999999"));
    }
    let out_of_range = || "date value out of range".to_string();
    // try_minutes cannot fail here (|m| <= ~1.44e12 after the days
    // checks, far below chrono's 1.5e14 bound) — but never panic.
    let delta = chrono::Duration::try_minutes(since_minutes).ok_or_else(out_of_range)?;
    // checked_sub_signed None == outside chrono's ±262k-year range,
    // which is strictly outside legacy's year 1..=9999 range too.
    let cutoff = now.checked_sub_signed(delta).ok_or_else(out_of_range)?;
    if cutoff < legacy_datetime_min() || cutoff > legacy_datetime_max() {
        return Err(out_of_range());
    }
    Ok(cutoff)
}

/// legacy `datetime.min` as aware-UTC: 0001-01-01T00:00:00.
fn legacy_datetime_min() -> chrono::DateTime<chrono::Utc> {
    use chrono::TimeZone;
    chrono::Utc
        .with_ymd_and_hms(1, 1, 1, 0, 0, 0)
        .single()
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MIN_UTC)
}

/// legacy `datetime.max` as aware-UTC: 9999-12-31T23:59:59.999999.
fn legacy_datetime_max() -> chrono::DateTime<chrono::Utc> {
    use chrono::TimeZone;
    chrono::Utc
        .with_ymd_and_hms(9999, 12, 31, 23, 59, 59)
        .single()
        .map(|dt| dt + chrono::Duration::microseconds(999_999))
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC)
}

/// Hard O(1) memory bound on distinct error signatures tracked in
/// `tool_list_novel_signatures` so a cardinality bug cannot OOM the MCP server.
const MAX_NOVEL_SIGNATURES: usize = 4_096;

/// the retired reference implementation `tool_list_novel_signatures`. `Err` == the legacy
/// OverflowError bands of `novel_cutoff` (computed FIRST, before any
/// file I/O — same order as legacy's line-312 cutoff).
pub fn tool_list_novel_signatures(ctx: &Ctx, since_minutes: i64) -> Result<Value, String> {
    use std::collections::HashMap;
    let cutoff = novel_cutoff(chrono::Utc::now(), since_minutes)?;
    let dir_path = ctx.machine_logs_dir();
    let files = iter_errors_jsonl_files(&dir_path);

    let mut order: Vec<String> = Vec::new();
    let mut first_seen: HashMap<String, NovelInfo> = HashMap::new();
    let mut truncated_files: Vec<String> = Vec::new();
    let mut skipped_files: Vec<String> = Vec::new();
    let mut unreadable_files: Vec<String> = Vec::new();
    let mut signatures_dropped: usize = 0;
    let mut scanned_bytes: u64 = 0;
    for (name, f) in &files {
        let remaining_budget = LOG_SCAN_MAX_TOTAL_BYTES.saturating_sub(scanned_bytes);
        if remaining_budget == 0 {
            skipped_files.push(name.clone());
            continue;
        }
        // 2026-07-18 review LOW-1: lossy-decode (the app_log_tail
        // behavior) instead of silently dropping a WHOLE errors file on
        // invalid UTF-8 while still listing it in files_scanned — every
        // valid JSON line keeps parsing; a binary line fails the
        // per-line JSON parse and is skipped by the existing per-line
        // semantics. Wave-26: genuinely unreadable files are surfaced in
        // `unreadable_files` rather than vanishing silently.
        let per_file_cap = LOG_READ_MAX_BYTES.min(remaining_budget);
        let Ok((bytes, start, cut)) = read_tail_capped(f, per_file_cap) else {
            unreadable_files.push(name.clone());
            continue;
        };
        let tail = &bytes[start..];
        scanned_bytes = scanned_bytes.saturating_add(bytes.len() as u64);
        if cut {
            truncated_files.push(name.clone());
        }
        for raw_line in RawLines::new(tail) {
            let line = String::from_utf8_lossy(raw_line);
            let Some(ev) = parse_event(&line) else {
                continue;
            };
            let Some(obj) = ev.as_object() else {
                continue; // documented deviation (legacy raises)
            };
            let sig = event_signature(obj);
            let ts = parse_event_ts(obj);
            let replace = match first_seen.get(&sig) {
                None => true,
                Some(existing) => match (&ts, &existing.first_seen_ts) {
                    (Some(new_ts), Some(old_ts)) => new_ts < old_ts,
                    (Some(_), None) => true,
                    _ => false,
                },
            };
            if replace {
                if !first_seen.contains_key(&sig) {
                    if first_seen.len() >= MAX_NOVEL_SIGNATURES {
                        signatures_dropped = signatures_dropped.saturating_add(1);
                        continue;
                    }
                    order.push(sig.clone());
                }
                first_seen.insert(
                    sig.clone(),
                    NovelInfo {
                        code: obj.get("code").cloned().unwrap_or(Value::Null),
                        severity: obj.get("severity").cloned().unwrap_or(Value::Null),
                        target: obj.get("target").cloned().unwrap_or(Value::Null),
                        message_trunc: legacy_slice_chars(
                            obj.get("message").and_then(Value::as_str).unwrap_or(""),
                            200,
                        )
                        .to_string(),
                        first_seen_ts: ts,
                    },
                );
            }
        }
    }

    let mut novel: Vec<Value> = Vec::new();
    for sig in &order {
        let Some(info) = first_seen.get(sig) else {
            continue;
        };
        if let Some(ts) = &info.first_seen_ts
            && *ts >= cutoff
        {
            novel.push(json!({
                "signature": sig,
                "code": info.code,
                "severity": info.severity,
                "target": info.target,
                "message": info.message_trunc,
                "first_seen_ts": legacy_isoformat(ts),
            }));
        }
    }

    // cutoff_utc: shape-parity only (isoformat of an aware-UTC now); the
    // harness masks this volatile field.
    let cutoff_fixed = cutoff.fixed_offset();
    let mut reply = json!({
        "dir": dir_path.to_string_lossy(),
        "since_minutes": since_minutes,
        "cutoff_utc": legacy_isoformat(&cutoff_fixed),
        "novel_count": novel.len(),
        "novel": novel,
        // Novelty is judged only over what was read: a file cut to its last
        // LOG_READ_MAX_BYTES, skipped past the scan budget, unreadable, or
        // exceeding MAX_NOVEL_SIGNATURES loses history.
        "caveat": if truncated_files.is_empty()
            && skipped_files.is_empty()
            && unreadable_files.is_empty()
            && signatures_dropped == 0
        {
            Value::Null
        } else {
            json!("some error files or signatures were cut, skipped, unreadable, or capped (truncated_files, skipped_files, unreadable_files, signatures_dropped); a signature first seen only in the unread part may be reported inaccurately")
        },
        "truncated_files": truncated_files,
        "skipped_files": skipped_files,
        "unreadable_files": unreadable_files,
        "signatures_dropped": signatures_dropped,
    });
    describe_error_files(&mut reply, &dir_path, &files);
    Ok(reply)
}

/// the retired reference implementation `tool_summary_snapshot`.
pub fn tool_summary_snapshot(ctx: &Ctx) -> Value {
    let mut path = ctx.machine_logs_dir().join(SUMMARY_FILENAME);
    if !path.exists() {
        let legacy = ctx.logs_dir().join(SUMMARY_FILENAME);
        if legacy.exists() {
            path = legacy;
        }
    }
    if !path.exists() {
        return json!({
            "path": path.to_string_lossy(),
            "exists": false,
            "markdown": "",
        });
    }
    // The summary writer keeps this file to a page; a file past the log-read
    // ceiling is not the summary, and is refused rather than loaded whole.
    match read_whole_capped(&path, LOG_READ_MAX_BYTES) {
        Ok(None) => json!({
            "path": path.to_string_lossy(),
            "exists": true,
            "error": format!("summary file is over the {LOG_READ_MAX_BYTES}-byte read ceiling"),
            "markdown": "",
        }),
        Err(err) => json!({
            "path": path.to_string_lossy(),
            "exists": true,
            "error": err.to_string(), // OS error text — documented deviation
            "markdown": "",
        }),
        Ok(Some(raw)) => {
            let markdown = legacy_textmode(&raw);
            let line_count = markdown.matches('\n').count();
            json!({
                "path": path.to_string_lossy(),
                "exists": true,
                "markdown": markdown,
                "line_count": line_count,
            })
        }
    }
}

/// the retired reference implementation `tool_triage_log_tail`.
pub fn tool_triage_log_tail(ctx: &Ctx, limit: i64) -> Value {
    let path = ctx.logs_dir().join(AUTO_FIX_LOG);
    if !path.exists() {
        return json!({"path": path.to_string_lossy(), "exists": false, "lines": []});
    }
    let (bytes, read_start, truncated) = match read_tail_capped(&path, LOG_READ_MAX_BYTES) {
        Ok(read) => read,
        Err(err) => {
            return json!({
                "path": path.to_string_lossy(),
                "exists": true,
                "error": err.to_string(),
                "lines": [],
            });
        }
    };
    let limit = clamp_tail_limit(limit);
    let tail_bytes = &bytes[read_start..];
    let (lines_start, lines_read) = keep_last_lines(tail_bytes, limit);
    let raw = decode_utf8_replace(&tail_bytes[lines_start..]);
    let text = legacy_textmode(&raw);
    let lines = legacy_splitlines(&text);
    let tail: &[&str] = if lines.len() as i64 > limit {
        legacy_neg_slice(&lines, limit)
    } else {
        &lines
    };
    json!({
        "path": path.to_string_lossy(),
        "exists": true,
        // Lines in the part that was read; the whole file when `truncated`
        // is false.
        "total_lines": if lines_read as i64 > limit { lines_read } else { lines.len() },
        "returned": tail.len(),
        "truncated": truncated,
        "lines": tail,
    })
}

/// the retired reference implementation `tool_signature_history`. `signature` is echoed verbatim
/// (legacy echoes whatever JSON value was passed).
pub fn tool_signature_history(ctx: &Ctx, signature: &Value, limit: i64) -> Value {
    let limit = clamp_tail_limit(limit);
    let want = signature.as_str();
    let dir_path = ctx.machine_logs_dir();
    let files = iter_errors_jsonl_files(&dir_path);
    let mut matches: Vec<Value> = Vec::new();
    let mut truncated_files: Vec<String> = Vec::new();
    let mut skipped_files: Vec<String> = Vec::new();
    let mut unreadable_files: Vec<String> = Vec::new();
    let mut scanned_bytes: u64 = 0;
    for (name, f) in &files {
        let remaining_budget = LOG_SCAN_MAX_TOTAL_BYTES.saturating_sub(scanned_bytes);
        if remaining_budget == 0 {
            skipped_files.push(name.clone());
            continue;
        }
        // 2026-07-18 review LOW-1: lossy-decode (the app_log_tail
        // behavior) instead of silently dropping a WHOLE errors file on
        // invalid UTF-8 while still listing it in files_scanned — every
        // valid JSON line keeps parsing; a binary line fails the
        // per-line JSON parse and is skipped by the existing per-line
        // semantics. Wave-26: genuinely unreadable files are surfaced in
        // `unreadable_files` rather than vanishing silently.
        let per_file_cap = LOG_READ_MAX_BYTES.min(remaining_budget);
        let Ok((bytes, start, cut)) = read_tail_capped(f, per_file_cap) else {
            unreadable_files.push(name.clone());
            continue;
        };
        let tail = &bytes[start..];
        scanned_bytes = scanned_bytes.saturating_add(bytes.len() as u64);
        if cut {
            truncated_files.push(name.clone());
        }
        // Newest first, like the files: at the limit the OLDEST are left out.
        for raw_line in RevRawLines::new(tail) {
            let line = String::from_utf8_lossy(raw_line);
            let Some(ev) = parse_event(&line) else {
                continue;
            };
            let Some(obj) = ev.as_object() else {
                continue; // documented deviation
            };
            let sig = event_signature(obj);
            if Some(sig.as_str()) == want {
                matches.push(ev);
                if matches.len() as i64 >= limit {
                    break;
                }
            }
        }
        if matches.len() as i64 >= limit {
            break;
        }
    }
    let mut reply = json!({
        "signature": signature,
        "count": matches.len(),
        // True: older matching events may exist beyond `count`.
        "limit_reached": matches.len() as i64 >= limit,
        "events": matches,
        "truncated_files": truncated_files,
        "skipped_files": skipped_files,
        "unreadable_files": unreadable_files,
    });
    describe_error_files(&mut reply, &dir_path, &files);
    reply
}

const MAX_RUNBOOK_DEPTH: usize = 8;
const MAX_RUNBOOK_FILES: usize = 1_024;
const MAX_RUNBOOK_PREVIEW_CHARS: usize = 2_000;

/// Recursive `*.md` walk (legacy `Path.rglob("*.md")` equivalent for the
/// runbook/rules trees — no symlinked dirs exist there), bounded in depth,
/// file count, and total directory entries visited so a pathological tree
/// (e.g. a non-`.md` flood) cannot stall or OOM the MCP server.
/// Returns `true` when any bound truncated the walk.
fn rglob_md(dir: &Path, out: &mut Vec<PathBuf>) -> bool {
    let mut entries_visited = 0usize;
    rglob_md_bounded(dir, out, 0, &mut entries_visited, MAX_GREP_ENTRIES)
}

fn rglob_md_bounded(
    dir: &Path,
    out: &mut Vec<PathBuf>,
    depth: usize,
    entries_visited: &mut usize,
    max_entries: usize,
) -> bool {
    if depth >= MAX_RUNBOOK_DEPTH
        || out.len() >= MAX_RUNBOOK_FILES
        || *entries_visited >= max_entries
    {
        return true;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut truncated = false;
    for entry_res in rd {
        if out.len() >= MAX_RUNBOOK_FILES || *entries_visited >= max_entries {
            truncated = true;
            break;
        }
        *entries_visited = entries_visited.saturating_add(1);
        let Ok(entry) = entry_res else { continue };
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            if rglob_md_bounded(&path, out, depth + 1, entries_visited, max_entries) {
                truncated = true;
            }
        } else if ft.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if legacy_fnmatch(&name, "*.md") {
                out.push(path);
            }
        }
    }
    truncated
}

/// the retired reference implementation `tool_find_runbook_for_code`.
pub fn tool_find_runbook_for_code(ctx: &Ctx, code: &str) -> Value {
    if code.trim().is_empty() {
        return json!({
            "code": code,
            "matches": [],
            "error": "code must not be empty",
        });
    }
    let root = &ctx.repo_root;
    let runbooks_dir = root.join("docs").join("runbooks");
    let rules_dir = root.join(".claude").join("rules");
    // Since the 2026-07-20 rules-tree diet the per-code runbooks live in
    // docs/error-runbooks, and the full rule texts behind the summary stubs
    // in docs/claude-rules-full — searching only the first two trees missed
    // most codes.
    let error_runbooks_dir = root.join("docs").join("error-runbooks");
    let rules_full_dir = root.join("docs").join("claude-rules-full");

    let mut matches: Vec<Value> = Vec::new();
    let mut truncated = false;
    for search_dir in [runbooks_dir, error_runbooks_dir, rules_dir, rules_full_dir] {
        if !search_dir.exists() {
            continue;
        }
        let mut md_files = Vec::new();
        if rglob_md(&search_dir, &mut md_files) {
            truncated = true;
        }
        for md in md_files {
            // Skipped when over RUNBOOK_FILE_MAX_BYTES or not UTF-8, like an
            // unreadable file before.
            let Ok(Some(raw)) = read_whole_capped(&md, RUNBOOK_FILE_MAX_BYTES) else {
                continue;
            };
            let text = legacy_textmode(&raw);
            if !text.contains(code) {
                continue;
            }
            let lines = legacy_splitlines(&text);
            for (idx, line) in lines.iter().enumerate() {
                if line.contains(code) {
                    let start = idx.saturating_sub(2);
                    let end = (idx + 4).min(lines.len());
                    let preview = lines[start..end].join("\n");
                    let rel = md
                        .strip_prefix(root)
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| md.to_string_lossy().into_owned());
                    matches.push(json!({
                        "file": rel,
                        "first_line": idx + 1,
                        "preview": legacy_slice_chars(&preview, MAX_RUNBOOK_PREVIEW_CHARS),
                    }));
                    break;
                }
            }
        }
    }

    json!({
        "code": code,
        "match_count": matches.len(),
        "truncated": truncated,
        "matches": matches,
    })
}

// ---------------------------------------------------------------------------
// HTTP tools (blocking reqwest — cold path, out-of-process)
// ---------------------------------------------------------------------------

static SHARED_HTTP_CLIENT: std::sync::OnceLock<reqwest::blocking::Client> =
    std::sync::OnceLock::new();

static SHARED_LOCAL_HTTP_CLIENT: std::sync::OnceLock<reqwest::blocking::Client> =
    std::sync::OnceLock::new();

const HTTP_DEFAULT_TIMEOUT_SECS: u64 = 30;
const QUESTDB_QUERY_TIMEOUT_SECS: u64 = 15;
const TICKVAULT_API_TIMEOUT_SECS: u64 = 10;
const HTTP_DEFAULT_TIMEOUT: Duration = Duration::from_secs(HTTP_DEFAULT_TIMEOUT_SECS);
const QUESTDB_QUERY_TIMEOUT: Duration = Duration::from_secs(QUESTDB_QUERY_TIMEOUT_SECS);
const TICKVAULT_API_TIMEOUT: Duration = Duration::from_secs(TICKVAULT_API_TIMEOUT_SECS);

/// Every tool talks to one fixed address (QuestDB, the app API, CloudWatch
/// Logs, the portal) and none of them answers with a redirect. Following one
/// would let a reply send the next request somewhere the tool never checked,
/// such as the database behind the read-only SQL gate, so redirects are off.
///
/// Cached in a process-wide `OnceLock` so the TLS root store and connection
/// pool are constructed once; callers pass their per-request `.timeout(...)`.
/// Used for external HTTPS targets (CloudWatch Logs, remote portal/API) that
/// may legitimately traverse a corporate `HTTPS_PROXY`.
pub(crate) fn http_client() -> Result<&'static reqwest::blocking::Client, String> {
    if let Some(client) = SHARED_HTTP_CLIENT.get() {
        return Ok(client);
    }
    let built = reqwest::blocking::Client::builder()
        .timeout(HTTP_DEFAULT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("http client build failed: {e}"))?;
    if SHARED_HTTP_CLIENT.set(built).is_err() {
        // Another thread initialized the shared client concurrently.
    }
    SHARED_HTTP_CLIENT
        .get()
        .ok_or_else(|| "http client cache init failed".to_string())
}

/// Loopback/local-endpoint `OnceLock` client with `.no_proxy()` so ambient
/// `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` environment variables can never
/// hijack or leak local QuestDB, loopback API (with bearer token), or `doctor`
/// health probes.
// TEST-EXEMPT: tested by test_http_client_does_not_follow_a_redirect and doctor tests
pub(crate) fn local_http_client() -> Result<&'static reqwest::blocking::Client, String> {
    if let Some(client) = SHARED_LOCAL_HTTP_CLIENT.get() {
        return Ok(client);
    }
    let built = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(HTTP_DEFAULT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("local http client build failed: {e}"))?;
    if SHARED_LOCAL_HTTP_CLIENT.set(built).is_err() {
        // Another thread initialized the local shared client concurrently.
    }
    SHARED_LOCAL_HTTP_CLIENT
        .get()
        .ok_or_else(|| "local http client cache init failed".to_string())
}

/// Bytes one HTTP reply may hold before the tool refuses it. 8 MiB, the same
/// ceiling as one captured subprocess stream (`PROC_CAPTURE_MAX_BYTES`).
///
/// `resp.bytes()` had no ceiling: a `select *` over a large table, or a
/// `LIMIT lo,hi` range (which the row cap deliberately leaves alone), could
/// grow this process's heap by gigabytes and then hand all of it to the
/// caller as one reply.
pub const HTTP_REPLY_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Why the questdb tool refused a query before sending it.
pub const QUESTDB_READ_ONLY_REFUSAL: &str = "refused: this tool is read-only. Send exactly ONE \
     statement starting with SELECT, SHOW, EXPLAIN or WITH, with no comments and no \
     data-changing keyword (insert, update, delete, drop, alter, truncate, create, copy and the \
     rest of the operator console's list). SELECT and WITH are capped at 1000 rows.";

/// Read a reply body up to `cap` bytes, preserving `std::io::Error` so callers
/// can distinguish read timeouts from other transport failures.
fn read_body_capped_io<R: std::io::Read>(
    body: R,
    cap: u64,
) -> Result<(Vec<u8>, bool), std::io::Error> {
    use std::io::Read;
    let mut out = Vec::new();
    body.take(cap.saturating_add(1)).read_to_end(&mut out)?;
    let over = out.len() as u64 > cap;
    if over {
        out.truncate(usize::try_from(cap).unwrap_or(usize::MAX));
    }
    Ok((out, over))
}

/// Read a reply body up to `cap` bytes. `Ok((bytes, true))` when the body
/// was LONGER than `cap` — the caller refuses it rather than parse a cut.
fn read_body_capped<R: std::io::Read>(body: R, cap: u64) -> Result<(Vec<u8>, bool), String> {
    read_body_capped_io(body, cap).map_err(|e| e.to_string())
}

fn reply_too_large_error() -> String {
    format!(
        "reply larger than {} MiB — narrow the query (fewer columns, a smaller LIMIT, or an \
         aggregate)",
        HTTP_REPLY_MAX_BYTES / (1024 * 1024)
    )
}

/// Strip embedded `user:pass@` authority userinfo from a URL before echoing it
/// in JSON tool replies or logs (WHATWG-consistent via `reqwest::Url::parse`).
fn redact_url_userinfo(url: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(url) {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            if parsed.set_username("***").is_ok() && parsed.set_password(None).is_ok() {
                return parsed.into();
            }
        } else {
            return url.to_string();
        }
    }
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let authority_start = scheme_end + 3;
    let rest = &url[authority_start..];
    let authority_end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return url.to_string();
    };
    let mut out = String::with_capacity(url.len());
    out.push_str(&url[..authority_start]);
    out.push_str("***@");
    out.push_str(&authority[at + 1..]);
    out.push_str(&rest[authority_end..]);
    out
}

/// Hard byte ceiling on QuestDB SQL queries accepted by [`tool_questdb_sql`]
/// before `sql_gate` scanning or GET URL encoding.
pub const MAX_SQL_LEN: usize = 20_000;

/// the retired reference implementation `tool_questdb_sql`, behind the
/// operator console's read-only gate (2026-09-27): the text is refused
/// before any connection unless `sql_gate::is_safe_sql` passes it, and
/// SELECT/WITH carry a 1000-row cap. `query` in the reply is what the
/// caller sent; `sent_query` is what reached the database.
pub fn tool_questdb_sql(ctx: &Ctx, query: &str) -> Value {
    if query.len() > MAX_SQL_LEN {
        return json!({
            "ok": false,
            "query": legacy_slice_chars(query, 200),
            "error": format!("query exceeds maximum length of {MAX_SQL_LEN} bytes"),
        });
    }
    if !crate::sql_gate::is_safe_sql(query) {
        return json!({"ok": false, "query": query, "error": QUESTDB_READ_ONLY_REFUSAL});
    }
    let sent = crate::sql_gate::cap_sql_rows(query);
    let env = RealEnv;
    let qdb = config::endpoint_url(
        &env,
        &ctx.cfg,
        "questdb_url",
        "TICKVAULT_QUESTDB_URL",
        "http://127.0.0.1:9000",
        None,
    );
    let qdb = qdb.trim_end_matches('/');
    let full = format!("{qdb}/exec?query={}", legacy_urllib_quote(&sent));
    let client = match local_http_client() {
        Ok(c) => c,
        Err(e) => return json!({"ok": false, "query": query, "sent_query": sent, "error": e}),
    };
    let resp = match client.get(&full).timeout(QUESTDB_QUERY_TIMEOUT).send() {
        Ok(r) => r,
        Err(e) => {
            // Transport error text differs from urllib's — a documented
            // deviation the parity transcript AVOIDS (the mock HTTP server
            // is always up, so this arm is unreachable in parity); the
            // harness does NOT mask transport-error text. Strip the URL so
            // any userinfo in `TICKVAULT_QUESTDB_URL` is never echoed.
            return json!({
                "ok": false,
                "query": query,
                "sent_query": sent,
                "error": e.without_url().to_string(),
            });
        }
    };
    let status = resp.status();
    if !status.is_success() {
        // legacy urlopen raises HTTPError; str(err) == "HTTP Error {code}: {reason}".
        let reason = status.canonical_reason().unwrap_or("");
        return json!({
            "ok": false,
            "query": query,
            "error": format!("HTTP Error {}: {}", status.as_u16(), reason),
        });
    }
    let body = match read_body_capped(resp, HTTP_REPLY_MAX_BYTES) {
        Ok((_, true)) => {
            return json!({"ok": false, "query": query, "sent_query": sent, "error": reply_too_large_error()});
        }
        Ok((b, false)) => decode_utf8_replace(&b),
        Err(e) => return json!({"ok": false, "query": query, "sent_query": sent, "error": e}),
    };
    match serde_json::from_str::<Value>(&body) {
        Ok(parsed) => {
            if let Some(err_val) = parsed.get("error").filter(|v| !v.is_null()) {
                let err_msg = match err_val.as_str() {
                    Some("") => "QuestDB returned an error envelope".to_owned(),
                    Some(s) => s.to_owned(),
                    None => err_val.to_string(),
                };
                json!({
                    "ok": false,
                    "query": query,
                    "sent_query": sent,
                    "error": err_msg,
                    "response": parsed,
                })
            } else {
                json!({"ok": true, "query": query, "sent_query": sent, "response": parsed})
            }
        }
        Err(e) => {
            // legacy JSONDecodeError text differs — documented deviation.
            json!({"ok": false, "query": query, "sent_query": sent, "error": e.to_string()})
        }
    }
}

/// Normalize parsed `reqwest::Url` host via WHATWG URL parsing + `IpAddr`
/// canonicalization (rejecting `\`-in-authority tricks and non-canonical IPs).
fn normalized_url_host(parsed: &reqwest::Url) -> Option<String> {
    let raw = parsed.host_str()?;
    let lower = raw.trim_matches(['[', ']']).to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if let Ok(ip) = lower.parse::<std::net::IpAddr>() {
        return Some(ip.to_string());
    }
    Some(lower)
}

/// WHATWG-consistent (lowercased scheme, normalized host) via `reqwest::Url::parse`.
/// Uses the same parser as `reqwest` so `\`-in-authority tricks cannot diverge
/// between the plaintext-bearer guard and the actual HTTP connection.
fn split_scheme_host(url: &str) -> (String, Option<String>) {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return (String::new(), None);
    };
    let scheme = parsed.scheme().to_ascii_lowercase();
    let host = normalized_url_host(&parsed);
    (scheme, host)
}

/// Refusal for a caller-supplied `base_url` (audit PR29b, 2026-09-27).
pub const API_BASE_OVERRIDE_REFUSAL: &str = "refused: base_url is no longer accepted. \
     tickvault_api only calls the configured app API (TICKVAULT_API_URL or the active \
     profile's tickvault_api_url).";

/// Refusal for a path outside the app API's read routes (audit PR29b).
pub const API_PATH_REFUSAL: &str = "refused: path must be /health or start with /api/, with \
     no '..', '%', '@', '\\', '#', '://', spaces or control characters.";

/// Refusal when the configured API base is the database's own address
/// (audit PR29b): a GET there would skip the read-only SQL gate.
pub const API_BASE_IS_QUESTDB_REFUSAL: &str = "refused: the configured tickvault API address \
     is the database's address, so a GET there would bypass questdb_sql's read-only gate. Fix \
     TICKVAULT_API_URL / tickvault_api_url.";

/// A `tickvault_api` path is allowed only when it is one of the app's own
/// read routes and carries nothing that could redirect the request
/// (audit PR29b; Wave 42 adds `/chain`, `/flow`, `/premarket`). O(len) over the path.
pub fn api_path_is_allowed(path: &str) -> bool {
    let route_matches = |prefix: &str, allow_subpath: bool| -> bool {
        if path == prefix {
            return true;
        }
        match path.strip_prefix(prefix) {
            Some(rest) if rest.starts_with('?') => true,
            Some(rest) if allow_subpath && rest.starts_with('/') => true,
            _ => false,
        }
    };
    let route_ok = route_matches("/health", false)
        || path.starts_with("/api/")
        || route_matches("/chain", true)
        || route_matches("/flow", true)
        || route_matches("/premarket", false);
    let chars_ok = path
        .chars()
        .all(|c| !c.is_control() && !c.is_whitespace() && !matches!(c, '%' | '@' | '\\' | '#'));
    route_ok && chars_ok && !path.contains("..") && !path.contains("://")
}

/// True when `host` is a loopback or unspecified local address (used solely for
/// same-origin and plaintext-bearer refusal guards, never as a dial target).
fn is_loopback_host(host: &str) -> bool {
    let h = host.strip_suffix('.').unwrap_or(host);
    // APPROVED: loopback allowlist for same-origin and plaintext-bearer refusal guards, never a connection target.
    h == "localhost"
        || h.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified(),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6
                        .to_ipv4_mapped()
                        .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
            }
        })
}

/// (scheme, host, port) of a URL with loopback/unspecified names (including
/// RFC 6761 `*.localhost`) folded together and the scheme's default port filled
/// in via `reqwest::Url::parse`. Returns `None` when unparseable or missing a
/// host/port (fail-closed).
fn url_origin(url: &str) -> Option<(String, String, u16)> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let raw_host = normalized_url_host(&parsed)?;
    let stripped = raw_host.strip_suffix('.').unwrap_or(&raw_host);
    let host = if is_loopback_host(&raw_host) || stripped.ends_with(".localhost") {
        std::net::Ipv4Addr::LOCALHOST.to_string()
    } else {
        raw_host
    };
    let port = parsed.port_or_known_default()?;
    Some((scheme, host, port))
}

/// True when the two URLs name the same address. An unparseable URL
/// compares as the same, so the check fails closed.
pub fn same_origin(a: &str, b: &str) -> bool {
    match (url_origin(a), url_origin(b)) {
        (Some(x), Some(y)) => x == y,
        _ => true,
    }
}

/// the retired reference implementation `tool_tickvault_api`, narrowed by
/// audit PR29b (2026-09-27): the caller can no longer name the host, the
/// path must be one of the app's read routes, and the call is refused
/// when the configured API address is the database's, so a GET can never
/// reach QuestDB's `/exec` around the read-only SQL gate and the bearer
/// token only ever goes to the configured API.
pub fn tool_tickvault_api(ctx: &Ctx, path: &str, base_url: Option<&str>) -> Value {
    tool_tickvault_api_with_env(ctx, &RealEnv, path, base_url)
}

fn tool_tickvault_api_with_env(
    ctx: &Ctx,
    env: &dyn Env,
    path: &str,
    base_url: Option<&str>,
) -> Value {
    if base_url.is_some_and(|b| !b.is_empty()) {
        return json!({"ok": false, "error": API_BASE_OVERRIDE_REFUSAL});
    }
    let api_url = config::endpoint_url(
        env,
        &ctx.cfg,
        "tickvault_api_url",
        "TICKVAULT_API_URL",
        "http://127.0.0.1:3001",
        None,
    );
    let api_url = api_url.trim_end_matches('/');
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    if !api_path_is_allowed(&path) {
        return json!({"ok": false, "error": API_PATH_REFUSAL, "path": path});
    }
    let qdb_url = config::endpoint_url(
        env,
        &ctx.cfg,
        "questdb_url",
        "TICKVAULT_QUESTDB_URL",
        "http://127.0.0.1:9000",
        None,
    );
    if same_origin(api_url, &qdb_url) {
        return json!({"ok": false, "error": API_BASE_IS_QUESTDB_REFUSAL});
    }
    let full = format!("{api_url}{path}");
    let safe_url = redact_url_userinfo(&full);
    let bearer = env_resolved(env, "TICKVAULT_API_BEARER_TOKEN").unwrap_or_default();
    let (scheme, host) = split_scheme_host(&full);
    let host = host.unwrap_or_default();
    let is_local = is_loopback_host(&host);
    let client = if is_local {
        local_http_client()
    } else {
        http_client()
    };
    let mut req_builder = match client {
        Ok(c) => c.get(&full).timeout(TICKVAULT_API_TIMEOUT),
        Err(e) => return json!({"ok": false, "error": e, "url": safe_url}),
    };
    if !bearer.is_empty() {
        // Security parity with the retired reference implementation (adversarial re-review 2026-07-04):
        // never send the bearer over plaintext http to a non-local host.
        if scheme != "https" && !is_local {
            return json!({
                "ok": false,
                "error": "refusing to send TICKVAULT_API_BEARER_TOKEN over plaintext http to a non-localhost host — use an https:// tickvault_api_url, or unset the token for the tokenless public GETs",
                "url": safe_url,
            });
        }
        req_builder = req_builder.header("Authorization", format!("Bearer {bearer}"));
    }
    let resp = match req_builder.send() {
        Ok(r) => r,
        Err(e) => {
            // Strip URL from reqwest Display so embedded userinfo never leaks.
            return json!({"ok": false, "error": e.without_url().to_string(), "url": safe_url});
        }
    };
    let status = resp.status();
    if !status.is_success() {
        let reason = status.canonical_reason().unwrap_or("");
        return json!({
            "ok": false,
            "status": status.as_u16(),
            "error": format!("HTTP Error {}: {}", status.as_u16(), reason),
            "url": safe_url,
        });
    }
    let status_code = status.as_u16();
    let body = match read_body_capped(resp, HTTP_REPLY_MAX_BYTES) {
        Ok((_, true)) => {
            return json!({"ok": false, "error": reply_too_large_error(), "url": safe_url});
        }
        Ok((b, false)) => decode_utf8_replace(&b),
        Err(e) => return json!({"ok": false, "error": e, "url": safe_url}),
    };
    match serde_json::from_str::<Value>(&body) {
        Ok(parsed) => json!({"ok": true, "status": status_code, "url": safe_url, "json": parsed}),
        Err(_) => json!({
            "ok": true,
            "status": status_code,
            "url": safe_url,
            "text": legacy_slice_chars(&body, 4000),
        }),
    }
}

// ---------------------------------------------------------------------------
// Subprocess tools (manual timeout — std only)
// ---------------------------------------------------------------------------

pub struct ProcResult {
    pub code: i64,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

pub enum ProcError {
    Spawn(String),
    /// Past its budget and killed, with what it had printed by then.
    Timeout {
        stdout: String,
        stderr: String,
    },
}

/// Kills a child that is still running, and everything it started: the child
/// leads its own process group ([`run_with_timeout`]). Killing the direct
/// child alone left its `cargo` children running, holding the build lock.
fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process_group};
        let _ignored = kill_process_group(Pid::from_child(child), Signal::KILL);
    }
    let _ignored = child.kill();
    let _ignored = child.wait();
}

/// Read one child pipe on its own thread, into a SHARED, CAPPED buffer.
///
/// Two properties the previous `read_to_end`-into-a-returned-`Vec` did not
/// have, and both are the point:
///
/// * the bytes are visible to the parent WHILE the thread is still running, so
///   a reader that never reaches EOF still yields what it received. With
///   `read_to_end` the result is all-or-nothing, so the hang and a genuinely
///   empty stream produced the identical observation.
/// * the buffer is bounded by [`PROC_CAPTURE_MAX_BYTES`].
///
/// The returned receiver fires once, when the thread is done. The parent waits
/// on THAT with a timeout rather than on `join()`, which cannot take one.
fn spawn_bounded_pipe_reader<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
) -> (
    std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::sync::mpsc::Receiver<()>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let shared = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let cap_hit = std::sync::Arc::new(AtomicBool::new(false));
    let sink = std::sync::Arc::clone(&shared);
    let cap_flag = std::sync::Arc::clone(&cap_hit);
    // Bounded by construction: exactly one message is ever sent, so a capacity
    // of 1 means `send` never blocks and the channel can never grow. An
    // unbounded `channel()` would carry the same single message and is banned
    // repo-wide, so the bounded form is both compliant and strictly narrower.
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);
    std::thread::spawn(move || {
        if let Some(mut pipe) = pipe {
            let mut chunk = [0_u8; 8192];
            // A non-EINTR read error ends the capture exactly as EOF does:
            // looping on a failing pipe is the busy-wait version of the hang
            // this function bounds, while EINTR is a transient signal wake.
            loop {
                let read = match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                // A poisoned lock means the parent panicked; stop rather than
                // spin, and let the parent's own unwind be the report.
                let Ok(mut held) = sink.lock() else { break };
                let Some(room) = PROC_CAPTURE_MAX_BYTES.checked_sub(held.len()) else {
                    cap_flag.store(true, Ordering::Relaxed);
                    break;
                };
                if room == 0 {
                    cap_flag.store(true, Ordering::Relaxed);
                    break;
                }
                if read > room {
                    held.extend_from_slice(&chunk[..room]);
                    cap_flag.store(true, Ordering::Relaxed);
                    break;
                }
                held.extend_from_slice(&chunk[..read]);
            }
        }
        let _ignored = done_tx.send(());
    });
    (shared, cap_hit, done_rx)
}

/// Take what a reader has captured, waiting a BOUNDED time for it to finish.
///
/// Returns the bytes and whether the reader actually reached end-of-stream.
/// `false` is the hang case, and the caller must say so in the output rather
/// than hand back a short stream that reads as complete.
fn collect_bounded_stream(
    buffer: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: &std::sync::mpsc::Receiver<()>,
    deadline: std::time::Instant,
) -> (Vec<u8>, bool) {
    // ONE deadline SHARED by both streams, not one budget each. A grandchild
    // inherits stdout AND stderr, so a per-stream budget doubles the worst
    // case — the parent waits the full drain twice for a single cause. The
    // first draft of this fix did exactly that and its own regression test
    // caught it, failing at the harness bound.
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let finished = done.recv_timeout(remaining).is_ok();
    let bytes = buffer
        .lock()
        .map(|held| held.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
    (bytes, finished)
}

pub(crate) fn run_with_timeout(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
) -> Result<ProcResult, ProcError> {
    use std::process::{Command, Stdio};
    use std::sync::atomic::Ordering;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .spawn()
        .map_err(|e| ProcError::Spawn(e.to_string()))?;
    let (out_buffer, out_cap_hit, out_done) = spawn_bounded_pipe_reader(child.stdout.take());
    let (err_buffer, err_cap_hit, err_done) = spawn_bounded_pipe_reader(child.stderr.take());
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // BOUNDED, never `join()`. The child has exited; if a
                // grandchild it spawned still holds the pipe, EOF never comes
                // and an unbounded join would park the server here forever.
                let drain_by =
                    std::time::Instant::now() + Duration::from_millis(PROC_READER_DRAIN_TIMEOUT_MS);
                let (stdout, stdout_drained) =
                    collect_bounded_stream(&out_buffer, &out_done, drain_by);
                let (stderr, stderr_drained) =
                    collect_bounded_stream(&err_buffer, &err_done, drain_by);
                let code = match status.code() {
                    Some(c) => i64::from(c),
                    None => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::process::ExitStatusExt;
                            status.signal().map(|s| -i64::from(s)).unwrap_or(-1)
                        }
                        #[cfg(not(unix))]
                        {
                            -1
                        }
                    }
                };
                let mut stderr_text = legacy_textmode_owned(decode_utf8_replace(&stderr));
                let truncated = !stdout_drained
                    || !stderr_drained
                    || out_cap_hit.load(Ordering::Relaxed)
                    || err_cap_hit.load(Ordering::Relaxed);
                if truncated {
                    stderr_text.push_str(PROC_CAPTURE_TRUNCATED_NOTICE);
                }
                return Ok(ProcResult {
                    code,
                    stdout: legacy_textmode_owned(decode_utf8_replace(&stdout)),
                    stderr: stderr_text,
                    truncated,
                });
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    kill_process_tree(&mut child);
                    // Bounded here too. Killing the child usually closes the
                    // pipes and both readers return at once; when a grandchild
                    // holds them this reaps nothing and simply returns, rather
                    // than leaving the threads unwaited on every timeout.
                    let reap_by = std::time::Instant::now()
                        + Duration::from_millis(PROC_READER_DRAIN_TIMEOUT_MS);
                    let (stdout, _) = collect_bounded_stream(&out_buffer, &out_done, reap_by);
                    let (stderr, _) = collect_bounded_stream(&err_buffer, &err_done, reap_by);
                    return Err(ProcError::Timeout {
                        stdout: legacy_textmode_owned(decode_utf8_replace(&stdout)),
                        stderr: legacy_textmode_owned(decode_utf8_replace(&stderr)),
                    });
                }
                std::thread::sleep(Duration::from_millis(PROC_POLL_INTERVAL_MS));
            }
            Err(e) => {
                kill_process_tree(&mut child);
                return Err(ProcError::Spawn(e.to_string()));
            }
        }
    }
}

/// The health check's runtime sections (`crate::doctor`), in this process:
/// services, app health and log files. The compile check and the guard suite
/// are left out, because on a cold tree they take minutes; `make doctor` runs
/// everything.
pub fn tool_run_doctor(ctx: &Ctx) -> Value {
    let opts = crate::doctor::DoctorOptions {
        runtime_only: true,
        gate: false,
    };
    crate::doctor::run(ctx, opts).reply()
}

/// Pure parser for the `git log --pretty=format:%H%x1f%an%x1f%aI%x1f%s`
/// output (unit-testable).
pub fn parse_git_log_stdout(stdout: &str) -> Vec<Value> {
    let mut commits: Vec<Value> = Vec::new();
    for line in legacy_splitlines(stdout) {
        let parts: Vec<&str> = line.split('\u{1f}').collect();
        if parts.len() != 4 {
            continue;
        }
        commits.push(json!({
            "sha": legacy_slice_chars(parts[0], 12),
            "author": parts[1],
            "date": parts[2],
            "subject": parts[3],
        }));
    }
    commits
}

/// the retired reference implementation `tool_git_recent_log`.
pub fn tool_git_recent_log(ctx: &Ctx, limit: i64) -> Value {
    let limit = limit.clamp(1, 200);
    let fmt = "%H%x1f%an%x1f%aI%x1f%s";
    let out = match run_with_timeout(
        "git",
        &[
            "log".to_string(),
            format!("-{limit}"),
            format!("--pretty=format:{fmt}"),
        ],
        &ctx.repo_root,
        Duration::from_secs(GIT_LOG_TIMEOUT_SECS),
    ) {
        Ok(out) => out,
        Err(ProcError::Timeout { .. }) => return json!({"ok": false, "error": "git log timed out"}),
        Err(ProcError::Spawn(_)) => return json!({"ok": false, "error": "git not available"}),
    };
    if out.code != 0 {
        return json!({"ok": false, "truncated": out.truncated, "error": out.stderr.trim()});
    }
    let commits = parse_git_log_stdout(&out.stdout);
    let mut reply = json!({
        "ok": !out.truncated,
        "truncated": out.truncated,
        "count": commits.len(),
        "commits": commits,
    });
    attach_truncated_stderr(&mut reply, &out);
    reply
}

fn attach_truncated_stderr(reply: &mut Value, out: &ProcResult) {
    if out.truncated
        && let Some(obj) = reply.as_object_mut()
    {
        obj.insert(
            "stderr".to_string(),
            json!(legacy_slice_chars(out.stderr.trim(), 1000)),
        );
    }
}

fn format_docker_status_reply(out: &ProcResult) -> Value {
    if out.code != 0 {
        return json!({
            "ok": false,
            "exit_code": out.code,
            "truncated": out.truncated,
            "stderr": legacy_slice_chars(out.stderr.trim(), 1000),
        });
    }
    let mut containers: Vec<Value> = Vec::new();
    for line in legacy_splitlines(&out.stdout) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            containers.push(v);
        }
    }
    let mut reply = json!({
        "ok": !out.truncated,
        "truncated": out.truncated,
        "count": containers.len(),
        "containers": containers,
    });
    attach_truncated_stderr(&mut reply, out);
    reply
}

/// the retired reference implementation `tool_docker_status`.
pub fn tool_docker_status(ctx: &Ctx) -> Value {
    let compose_file = ctx
        .repo_root
        .join("deploy")
        .join("docker")
        .join("docker-compose.yml");
    if !compose_file.exists() {
        return json!({
            "ok": false,
            "error": format!("compose file not found: {}", compose_file.to_string_lossy()),
        });
    }
    let out = match run_with_timeout(
        "docker",
        &[
            "compose".to_string(),
            "-f".to_string(),
            compose_file.to_string_lossy().into_owned(),
            "ps".to_string(),
            "--format".to_string(),
            "json".to_string(),
        ],
        &ctx.repo_root,
        Duration::from_secs(DOCKER_PS_TIMEOUT_SECS),
    ) {
        Ok(out) => out,
        Err(ProcError::Spawn(_)) => {
            return json!({"ok": false, "error": "docker CLI not available"});
        }
        Err(ProcError::Timeout { .. }) => {
            return json!({"ok": false, "error": "docker compose ps timed out after 15s"});
        }
    };
    format_docker_status_reply(&out)
}

/// O(1) bounded lookup (`<= 24` direct `lstat` probes) for the latest hourly
/// structured app log under `<logs_dir>/machine/app.<YYYY-MM-DD>-HH` written by
/// `crates/app/src/observability.rs` on AWS production hosts.
fn latest_machine_app_log_with_hour(log_dir: &Path, date: &str) -> Option<(PathBuf, u8)> {
    let machine_dir = log_dir.join("machine");
    for hour in (0..24u8).rev() {
        let candidate = config::pathlib_lexical(&machine_dir.join(format!("app.{date}-{hour:02}")));
        if std::fs::symlink_metadata(&candidate).is_ok_and(|m| m.is_file()) {
            return Some((candidate, hour));
        }
    }
    None
}

enum AppLogSource {
    Direct(PathBuf),
    Hourly {
        path: PathBuf,
        date: String,
        hour: u8,
    },
}

impl AppLogSource {
    fn path(&self) -> &Path {
        match self {
            Self::Direct(p) | Self::Hourly { path: p, .. } => p,
        }
    }

    #[cfg(test)]
    fn into_path(self) -> PathBuf {
        match self {
            Self::Direct(p) | Self::Hourly { path: p, .. } => p,
        }
    }
}

/// Resolves the live application log source for `date` (`YYYY-MM-DD`).
///
/// `tracing_appender::rolling::hourly` stamps `machine/app.<YYYY-MM-DD>-HH`
/// in UTC, so between `00:00` and `05:30` IST the live file carries `utc_date`
/// (`ist_date - 1`). When `default_date_used` is true and `utc_date != date`,
/// falls back to `utc_date` hourly then direct file.
fn resolve_app_log_source(
    log_dir: &Path,
    date: &str,
    utc_date: &str,
    default_date_used: bool,
) -> Option<AppLogSource> {
    let direct_file = config::pathlib_lexical(&log_dir.join(format!("app.{date}.log")));
    if std::fs::symlink_metadata(&direct_file).is_ok_and(|m| m.file_type().is_file()) {
        return Some(AppLogSource::Direct(direct_file));
    }
    if let Some((path, hour)) = latest_machine_app_log_with_hour(log_dir, date) {
        return Some(AppLogSource::Hourly {
            path,
            date: date.to_string(),
            hour,
        });
    }
    if default_date_used && utc_date != date {
        if let Some((path, hour)) = latest_machine_app_log_with_hour(log_dir, utc_date) {
            return Some(AppLogSource::Hourly {
                path,
                date: utc_date.to_string(),
                hour,
            });
        }
        let utc_direct_file = config::pathlib_lexical(&log_dir.join(format!("app.{utc_date}.log")));
        if std::fs::symlink_metadata(&utc_direct_file).is_ok_and(|m| m.file_type().is_file()) {
            return Some(AppLogSource::Direct(utc_direct_file));
        }
    }
    None
}

#[cfg(test)]
fn resolve_app_log_file(
    log_dir: &Path,
    date: &str,
    utc_date: &str,
    default_date_used: bool,
) -> Option<PathBuf> {
    resolve_app_log_source(log_dir, date, utc_date, default_date_used).map(AppLogSource::into_path)
}

/// the retired reference implementation `tool_app_log_tail`.
pub fn tool_app_log_tail(ctx: &Ctx, limit: i64, date: Option<&str>) -> Value {
    let log_dir = ctx.logs_dir();
    let now_utc = chrono::Utc::now();
    let utc_date = now_utc.format("%Y-%m-%d").to_string();
    let default_date_used = date.is_none();
    let date = match date {
        Some(d) => d.to_string(),
        // Wave-24: default to IST (UTC+05:30) so 00:00-05:30 IST reads today's log.
        None => (now_utc + chrono::Duration::seconds(19_800))
            .format("%Y-%m-%d")
            .to_string(),
    };
    if !is_log_date(&date) {
        return json!({
            "ok": false,
            "error": format!("date must be YYYY-MM-DD, got {:?}", legacy_slice_chars(&date, 40)),
            "log_dir": log_dir.to_string_lossy(),
        });
    }
    let Some(source) = resolve_app_log_source(&log_dir, &date, &utc_date, default_date_used) else {
        let direct_file = config::pathlib_lexical(&log_dir.join(format!("app.{date}.log")));
        return json!({
            "ok": false,
            "error": format!("log file not found: {}", direct_file.to_string_lossy()),
            "log_dir": log_dir.to_string_lossy(),
        });
    };
    let primary_path = source.path().to_path_buf();
    let (bytes, read_start, mut truncated) =
        match read_tail_capped(&primary_path, LOG_READ_MAX_BYTES) {
            Ok(read) => read,
            Err(err) => {
                return json!({
                    "ok": false,
                    "error": err.to_string(),
                    "path": primary_path.to_string_lossy(),
                });
            }
        };
    let limit = clamp_tail_limit(limit);
    let limit_usize = usize::try_from(limit).unwrap_or(usize::MAX);
    let tail_bytes = &bytes[read_start..];
    let mut total_bytes_read = bytes.len() as u64;
    let (lines_start, lines_read) = keep_last_lines(tail_bytes, limit);
    let raw = decode_utf8_replace(&tail_bytes[lines_start..]);
    let text = legacy_textmode(&raw);
    let parsed_lines = legacy_file_lines(&text);
    let mut total_lines = if lines_read as i64 > limit {
        lines_read
    } else {
        parsed_lines.len()
    };
    let newest_tail: Vec<String> = legacy_neg_slice(&parsed_lines, limit)
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let mut collected_count = newest_tail.len();
    let mut chunks: Vec<Vec<String>> = vec![newest_tail];

    // Wave-29 [M6]: when an hourly `machine/app.<date>-HH` file just rolled
    // over and holds fewer than `limit` lines, roll backward across immediately
    // preceding contiguous hour file(s) — including across UTC midnight
    // (`00` -> `prev_day-23`, i.e. 05:30 IST), capped at 24 preceding hours —
    // within the shared `LOG_READ_MAX_BYTES` budget so a rollover never blinds triage.
    if let AppLogSource::Hourly {
        date: file_date,
        hour,
        ..
    } = source
    {
        let machine_dir = log_dir.join("machine");
        let step_prev_hour = |date_str: &str, h: u8| -> Option<(String, u8)> {
            if h > 0 {
                return Some((date_str.to_owned(), h - 1));
            }
            let prev_date = chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.pred_opt())?;
            Some((prev_date.format("%Y-%m-%d").to_string(), 23))
        };

        let mut cur_date = file_date;
        let mut cur_hour = hour;
        let mut hours_stepped: u32 = 0;
        while hours_stepped < 24 && collected_count < limit_usize && !truncated {
            let Some((next_date, next_hour)) = step_prev_hour(&cur_date, cur_hour) else {
                break;
            };
            cur_date = next_date;
            cur_hour = next_hour;
            hours_stepped += 1;

            let candidate =
                config::pathlib_lexical(&machine_dir.join(format!("app.{cur_date}-{cur_hour:02}")));
            if !std::fs::symlink_metadata(&candidate).is_ok_and(|m| m.is_file()) {
                // Wave-33 H7(b): keep stepping across missing overnight/idle
                // hours (e.g. 16:30 IST stop -> 08:30 IST boot) within the
                // 24-hour window instead of aborting on the first gap.
                continue;
            }
            let remaining_bytes = LOG_READ_MAX_BYTES.saturating_sub(total_bytes_read);
            if remaining_bytes == 0 {
                truncated = true;
                break;
            }
            let Ok((prev_bytes, prev_read_start, prev_cut)) =
                read_tail_capped(&candidate, remaining_bytes)
            else {
                truncated = true;
                break;
            };
            let prev_slice = &prev_bytes[prev_read_start..];
            total_bytes_read = total_bytes_read.saturating_add(prev_bytes.len() as u64);
            if prev_cut {
                truncated = true;
            }
            let needed = limit_usize.saturating_sub(collected_count);
            let needed_i64 = i64::try_from(needed).unwrap_or(LOG_TAIL_MAX_LINES);
            let (prev_lines_start, prev_lines_read) = keep_last_lines(prev_slice, needed_i64);
            let prev_raw = decode_utf8_replace(&prev_slice[prev_lines_start..]);
            let prev_text = legacy_textmode(&prev_raw);
            let prev_parsed = legacy_file_lines(&prev_text);
            let prev_total = if prev_lines_read as i64 > needed_i64 {
                prev_lines_read
            } else {
                prev_parsed.len()
            };
            let prev_tail: Vec<String> = legacy_neg_slice(&prev_parsed, needed_i64)
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            total_lines = total_lines.saturating_add(prev_total);
            collected_count = collected_count.saturating_add(prev_tail.len());
            chunks.push(prev_tail);
        }
    }

    chunks.reverse();
    let mut combined: Vec<String> = Vec::with_capacity(collected_count);
    for chunk in chunks {
        combined.extend(chunk);
    }
    let tail_start = combined.len().saturating_sub(limit_usize);
    let tail = &combined[tail_start..];
    json!({
        "ok": true,
        "path": primary_path.to_string_lossy(),
        // Lines in the part that was read; the whole file(s) when `truncated`
        // is false.
        "total_lines": total_lines,
        "returned": tail.len(),
        "truncated": truncated,
        "lines": tail,
    })
}

/// True for a `YYYY-MM-DD` shape: ten bytes, digits with `-` at 4 and 7.
///
/// `date` is joined into a path, so before 2026-09-27 a value such as
/// `x/../../../etc/y` named any `*.log` file on the machine. Only the shape
/// is checked — a well-shaped impossible date simply finds no file.
fn is_log_date(date: &str) -> bool {
    let b = date.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
}

// ---------------------------------------------------------------------------
// grep_codebase
// ---------------------------------------------------------------------------

const GREP_SKIP_DIRS: [&str; 5] = ["target", ".git", "node_modules", "data", ".terraform"];

// APPROVED: signature mirrors the archived legacy helper for byte-parity.
#[allow(clippy::too_many_arguments)]
/// legacy `Path.relative_to(root)` restricted to the grep_walk use:
/// `path` is a FILE strictly below some walked dir, both inputs are
/// pathlib-normalized. Pathlib compares PARTS, where the root part
/// itself distinguishes `/` from the POSIX `//` root — a string
/// `<root>/` prefix reproduces that exactly for a multi-component root
/// (a normalized root never carries a trailing slash). The bare `/` and
/// `//` roots are special-cased for totality: their string form IS the
/// separator, and pathlib still refuses `/` vs `//` cross-root strips.
fn legacy_relative_to(path: &Path, root: &Path) -> Option<String> {
    let p = path.to_string_lossy();
    let r = root.to_string_lossy();
    if r == "/" {
        let rest = p.strip_prefix('/')?;
        if rest.starts_with('/') {
            return None; // `//x` is NOT under the `/` root in pathlib
        }
        return Some(rest.to_string());
    }
    if r == "//" {
        let rest = p.strip_prefix("//")?;
        return Some(rest.to_string());
    }
    p.strip_prefix(&format!("{r}/")).map(str::to_string)
}

const MAX_GREP_DEPTH: usize = 32;
const MAX_GREP_FILES: usize = 10_000;
const MAX_GREP_ENTRIES: usize = 100_000;
const MAX_GREP_BYTES: u64 = 128 * 1024 * 1024;

struct GrepBudget {
    files_visited: usize,
    entries_visited: usize,
    max_entries: usize,
    bytes_read: u64,
    truncated: bool,
}

impl Default for GrepBudget {
    fn default() -> Self {
        Self::with_max_entries(MAX_GREP_ENTRIES)
    }
}

impl GrepBudget {
    fn with_max_entries(max_entries: usize) -> Self {
        Self {
            files_visited: 0,
            entries_visited: 0,
            max_entries,
            bytes_read: 0,
            truncated: false,
        }
    }
}

fn grep_single_file(
    path: &Path,
    name: &str,
    root: &Path,
    regex: &regex::Regex,
    file_glob: Option<&str>,
    max_matches: usize,
    budget: &mut GrepBudget,
    matches: &mut Vec<Value>,
) -> Result<(), String> {
    if matches.len() >= max_matches {
        return Ok(());
    }
    if budget.files_visited >= MAX_GREP_FILES || budget.bytes_read >= MAX_GREP_BYTES {
        budget.truncated = true;
        return Ok(());
    }
    if let Some(glob) = file_glob
        && !legacy_fnmatch(name, glob)
    {
        return Ok(());
    }
    let Ok(file) = open_regular_nofollow(path) else {
        return Ok(());
    };
    let Ok(meta) = file.metadata() else {
        return Ok(());
    };
    if !meta.file_type().is_file() || meta.len() > 2_000_000 {
        return Ok(());
    }
    budget.files_visited = budget.files_visited.saturating_add(1);
    let mut bytes = Vec::new();
    if std::io::Read::read_to_end(&mut std::io::Read::take(file, 2_000_001), &mut bytes).is_err()
        || bytes.len() > 2_000_000
    {
        return Ok(());
    }
    budget.bytes_read = budget.bytes_read.saturating_add(bytes.len() as u64);
    let raw = decode_utf8_ignore(&bytes);
    let text = legacy_textmode(&raw);
    for (idx, line) in legacy_file_lines(&text).iter().enumerate() {
        if regex.is_match(line) {
            let rel = match legacy_relative_to(path, root) {
                Some(p) => p,
                None => {
                    return Err(format!(
                        "'{}' is not in the subpath of '{}' OR one path is relative and the other is absolute.",
                        path.display(),
                        root.display()
                    ));
                }
            };
            matches.push(json!({
                "file": rel,
                "line": idx + 1,
                "text": legacy_slice_chars(line, 500),
            }));
            if matches.len() >= max_matches {
                break;
            }
        }
    }
    Ok(())
}

fn grep_walk(
    dir: &Path,
    root: &Path,
    regex: &regex::Regex,
    file_glob: Option<&str>,
    max_matches: usize,
    depth: usize,
    budget: &mut GrepBudget,
    matches: &mut Vec<Value>,
) -> Result<(), String> {
    if matches.len() >= max_matches {
        return Ok(());
    }
    if depth >= MAX_GREP_DEPTH
        || budget.files_visited >= MAX_GREP_FILES
        || budget.entries_visited >= budget.max_entries
        || budget.bytes_read >= MAX_GREP_BYTES
    {
        budget.truncated = true;
        return Ok(());
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for entry_res in rd {
        if matches.len() >= max_matches {
            break;
        }
        if budget.files_visited >= MAX_GREP_FILES
            || budget.entries_visited >= budget.max_entries
            || budget.bytes_read >= MAX_GREP_BYTES
        {
            budget.truncated = true;
            return Ok(());
        }
        budget.entries_visited = budget.entries_visited.saturating_add(1);
        let Ok(entry) = entry_res else { continue };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            if !GREP_SKIP_DIRS.contains(&name.as_str()) {
                subdirs.push(path);
            }
            continue;
        }
        // Only read regular files (never follow symlinks or block on FIFOs/devices).
        if !ft.is_file() {
            continue;
        }
        grep_single_file(
            &path,
            &name,
            root,
            regex,
            file_glob,
            max_matches,
            budget,
            matches,
        )?;
        // Wave-33 H7(a): stop scanning remaining files in this directory
        // immediately once `max_matches` is reached so a wide directory can
        // never blow past the 200-match cap.
        if matches.len() >= max_matches || budget.truncated {
            return Ok(());
        }
    }
    for sub in subdirs {
        grep_walk(
            &sub,
            root,
            regex,
            file_glob,
            max_matches,
            depth + 1,
            budget,
            matches,
        )?;
        if matches.len() >= max_matches || budget.truncated {
            return Ok(());
        }
    }
    Ok(())
}

/// the retired reference implementation `tool_grep_codebase` (max_matches fixed at 200 — the legacy
/// registry never passes it). `Err` = the legacy runtime `Path.relative_to`
/// ValueError for an absolute `path` outside the repo root (enforced BEFORE
/// walking so outside directories can never be probed as a regex oracle);
/// the dispatcher maps it to the -32000 `tool grep_codebase failed: ...` wrap.
pub fn tool_grep_codebase(
    ctx: &Ctx,
    pattern: &str,
    path: Option<&str>,
    file_glob: Option<&str>,
) -> Result<Value, String> {
    let max_matches = 200usize;
    if let Some(glob) = file_glob
        && glob.chars().count() > 256
    {
        return Ok(json!({
            "ok": false,
            "pattern": pattern,
            "error": "file_glob exceeds 256-character limit",
        }));
    }
    let root = &ctx.repo_root;
    // pathlib-normalize the arg-derived search root (legacy's
    // `root / path` drops `.` components at Path construction) so every
    // downstream path echo — rel matches AND the outside-root error —
    // uses the same string form as the legacy runtime.
    let search_root = match path {
        Some(p) => {
            let pb = PathBuf::from(p);
            config::pathlib_lexical(&if pb.is_absolute() { pb } else { root.join(pb) })
        }
        None => root.clone(),
    };
    // Wave-12: confine ALL search paths (relative, absolute, symlinked, or
    // POSIX `//` root) strictly inside canonical `repo_root` BEFORE walking,
    // eliminating the outside-root file-content regex presence oracle.
    if let Some(p) = path {
        let is_abs = Path::new(p).is_absolute();
        let outside = if p.starts_with("//") {
            true
        } else {
            match (root.canonicalize(), search_root.canonicalize()) {
                (Ok(canon_root), Ok(canon_search)) => !canon_search.starts_with(&canon_root),
                (Err(_), _) => true,
                (Ok(_), Err(_)) => {
                    search_root
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                        || legacy_relative_to(&search_root, root).is_none()
                }
            }
        };
        if outside {
            if is_abs {
                return Err(format!(
                    "'{}' is not in the subpath of '{}' OR one path is relative and the other is absolute.",
                    search_root.display(),
                    root.display()
                ));
            }
            return Ok(json!({
                "ok": false,
                "pattern": pattern,
                "error": "path escapes repository root",
            }));
        }
    }
    if pattern.len() > GREP_PATTERN_MAX_BYTES {
        return Ok(json!({
            "ok": false,
            "pattern": pattern,
            "error": format!(
                "invalid regex: pattern length {} exceeds {} byte cap",
                pattern.len(),
                GREP_PATTERN_MAX_BYTES
            ),
        }));
    }
    let regex = match regex::RegexBuilder::new(pattern)
        .size_limit(GREP_REGEX_SIZE_LIMIT_BYTES)
        .dfa_size_limit(GREP_REGEX_SIZE_LIMIT_BYTES)
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            // Rust regex error text differs from the legacy runtime `re.error` —
            // the harness verifies the "invalid regex: " prefix on both
            // sides then masks the detail.
            return Ok(json!({
                "ok": false,
                "pattern": pattern,
                "error": format!("invalid regex: {err}"),
            }));
        }
    };
    let mut matches: Vec<Value> = Vec::new();
    let mut budget = GrepBudget::default();
    // Wave-28 + Reviewer 3: refuse symlinked search_root and enforce
    // GREP_SKIP_DIRS on BOTH lexical and canonical relative paths (closes
    // symlink-to-`.git`/`data` and `target/..`/lexical bypasses).
    if path.is_some()
        && std::fs::symlink_metadata(&search_root).is_ok_and(|m| m.file_type().is_symlink())
    {
        return Ok(json!({
            "ok": false,
            "pattern": pattern,
            "error": "path escapes repository root",
        }));
    }
    let has_skipped_component = |rel: &Path| {
        rel.components().any(|c| {
            matches!(c, std::path::Component::Normal(os)
                if os.to_str().is_some_and(|s| GREP_SKIP_DIRS.contains(&s)))
        })
    };
    let lexical_skipped = search_root
        .strip_prefix(root)
        .ok()
        .is_some_and(has_skipped_component);
    let canonical_skipped = match (root.canonicalize(), search_root.canonicalize()) {
        (Ok(canon_root), Ok(canon_search)) => canon_search
            .strip_prefix(&canon_root)
            .ok()
            .is_some_and(has_skipped_component),
        _ => false,
    };
    let root_skipped = lexical_skipped || canonical_skipped;
    if root_skipped {
        // Skipped directory — return clean empty result without reading files.
    } else if std::fs::symlink_metadata(&search_root).is_ok_and(|m| m.file_type().is_file()) {
        let name = search_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        grep_single_file(
            &search_root,
            &name,
            root,
            &regex,
            file_glob,
            max_matches,
            &mut budget,
            &mut matches,
        )?;
    } else {
        grep_walk(
            &search_root,
            root,
            &regex,
            file_glob,
            max_matches,
            0,
            &mut budget,
            &mut matches,
        )?;
    }
    Ok(json!({
        "ok": true,
        "pattern": pattern,
        "match_count": matches.len(),
        "truncated": budget.truncated || matches.len() >= max_matches,
        "matches": matches,
    }))
}

// ---------------------------------------------------------------------------
// cloudwatch_logs — SigV4 -> portal chain (the aws CLI fallback was removed 2026-09-27)
// ---------------------------------------------------------------------------

fn cloudwatch_log_group(env: &dyn Env) -> String {
    env_resolved(env, "TICKVAULT_CLOUDWATCH_LOG_GROUP")
        .unwrap_or_else(|| "/tickvault/prod/app".to_string())
}

fn aws_region(env: &dyn Env) -> String {
    env_resolved(env, "AWS_REGION")
        .or_else(|| env_resolved(env, "AWS_DEFAULT_REGION"))
        .unwrap_or_else(|| "ap-south-1".to_string())
}

const MAX_CW_PAGES: usize = 10;
const CW_API_PAGE_LIMIT: i64 = 10_000;
/// Cumulative wall-clock budget across all CloudWatch pagination calls so a
/// slow CloudWatch API cannot stall the single-threaded MCP stdio loop for
/// `MAX_CW_PAGES` × per-request timeout.
pub const CLOUDWATCH_PAGINATION_DEADLINE_SECS: u64 = 45;
const CLOUDWATCH_PAGINATION_DEADLINE: Duration =
    Duration::from_secs(CLOUDWATCH_PAGINATION_DEADLINE_SECS);
const MIN_CW_PAGE_TIMEOUT_SECS: u64 = 1;
const MIN_CW_PAGE_TIMEOUT: Duration = Duration::from_secs(MIN_CW_PAGE_TIMEOUT_SECS);

fn aws_credentials(env: &dyn Env) -> (String, String, Option<String>) {
    (
        env_resolved(env, "AWS_ACCESS_KEY_ID").unwrap_or_default(),
        env_resolved(env, "AWS_SECRET_ACCESS_KEY").unwrap_or_default(),
        env_resolved(env, "AWS_SESSION_TOKEN"),
    )
}

fn is_valid_aws_region(region: &str) -> bool {
    let bytes = region.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    is_alnum(bytes[0])
        && is_alnum(bytes[bytes.len() - 1])
        && bytes.iter().all(|&b| is_alnum(b) || b == b'-')
        && !region.contains("--")
}

enum CloudWatchPageError {
    /// Any CloudWatch page request or body-read timeout. On `page > 0`, treated
    /// as graceful truncation (`Ok((buffer, true))`) so already-collected pages
    /// are returned with `truncated = true` instead of discarded.
    PageTimeout(Value),
    /// Hard transport, HTTP, or payload error (or any failure on `page == 0`).
    Fatal(Value),
}

pub fn paginate_cloudwatch_pages<F>(
    limit: i64,
    mut fetch_page: F,
) -> Result<(Vec<Value>, bool), Value>
where
    F: FnMut(Option<&str>) -> Result<Value, Value>,
{
    paginate_cloudwatch_pages_with_deadline(
        limit,
        CLOUDWATCH_PAGINATION_DEADLINE,
        |tok, _remaining| fetch_page(tok).map_err(CloudWatchPageError::Fatal),
    )
}

struct CwHeapEntry {
    ts_ms: f64,
    seq: u64,
    event: Value,
}

impl PartialEq for CwHeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.ts_ms.total_cmp(&other.ts_ms) == std::cmp::Ordering::Equal && self.seq == other.seq
    }
}

impl Eq for CwHeapEntry {}

impl Ord for CwHeapEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.ts_ms
            .total_cmp(&other.ts_ms)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

impl PartialOrd for CwHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn finalize_cw_events(
    mut heap: std::collections::BinaryHeap<std::cmp::Reverse<CwHeapEntry>>,
    mut unbounded: Vec<CwHeapEntry>,
) -> Vec<Value> {
    if !heap.is_empty() {
        let mut out = Vec::with_capacity(heap.len());
        while let Some(std::cmp::Reverse(entry)) = heap.pop() {
            out.push(entry.event);
        }
        return out;
    }
    unbounded.sort();
    unbounded.into_iter().map(|entry| entry.event).collect()
}

fn paginate_cloudwatch_pages_with_deadline<F>(
    limit: i64,
    deadline: Duration,
    mut fetch_page: F,
) -> Result<(Vec<Value>, bool), Value>
where
    F: FnMut(Option<&str>, Duration) -> Result<Value, CloudWatchPageError>,
{
    let started = std::time::Instant::now();
    let keep = if limit > 0 {
        Some(usize::try_from(limit).unwrap_or(usize::MAX))
    } else {
        None
    };
    let mut heap: std::collections::BinaryHeap<std::cmp::Reverse<CwHeapEntry>> =
        std::collections::BinaryHeap::with_capacity(keep.map_or(0, |k| k.min(1_024)));
    let mut unbounded: Vec<CwHeapEntry> = Vec::new();
    let mut seq: u64 = 0;
    let mut next_token: Option<String> = None;
    let mut seen_tokens: std::collections::HashSet<String> = std::collections::HashSet::new();
    for page in 0..MAX_CW_PAGES {
        let remaining = deadline.saturating_sub(started.elapsed());
        if page > 0 && remaining < MIN_CW_PAGE_TIMEOUT {
            break;
        }
        let parsed = match fetch_page(next_token.as_deref(), remaining) {
            Ok(parsed) => parsed,
            Err(CloudWatchPageError::PageTimeout(_)) if page > 0 => {
                return Ok((finalize_cw_events(heap, unbounded), true));
            }
            Err(CloudWatchPageError::PageTimeout(err) | CloudWatchPageError::Fatal(err)) => {
                return Err(err);
            }
        };
        let page_next_token = parsed
            .get("nextToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        for (ts_ms, event) in parse_cloudwatch_events_unsorted(parsed) {
            let entry = CwHeapEntry { ts_ms, seq, event };
            seq = seq.saturating_add(1);
            if let Some(k) = keep {
                if heap.len() < k {
                    heap.push(std::cmp::Reverse(entry));
                } else if let Some(mut min_entry) = heap.peek_mut()
                    && entry > min_entry.0
                {
                    min_entry.0 = entry;
                }
            } else {
                unbounded.push(entry);
            }
        }
        let Some(tok) = page_next_token else {
            next_token = None;
            break;
        };
        // Wave-33 H7(c): break immediately if CloudWatch repeats the previous
        // (or any earlier) `nextToken` so a stalled/cyclic cursor never loops.
        if next_token.as_deref() == Some(tok.as_str()) || seen_tokens.contains(tok.as_str()) {
            next_token = Some(tok);
            break;
        }
        if let Some(prev) = next_token.replace(tok) {
            seen_tokens.insert(prev);
        }
    }
    Ok((finalize_cw_events(heap, unbounded), next_token.is_some()))
}

/// Scrub AWS access keys, SigV4 authorization headers, signatures, session
/// tokens, and bearer/basic tokens from CloudWatch transport or HTTP error
/// text before surfacing it to MCP clients (Wave-33 H7(d)).
pub fn scrub_aws_credentials(text: &str) -> String {
    static RE_AWS_KEY: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    static RE_SIGV4: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    static RE_KV: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    static RE_AUTH: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();

    let mut out = text.to_string();
    if let Some(re) =
        RE_SIGV4.get_or_init(|| regex::Regex::new(r#"(?i)AWS4-HMAC-SHA256[^\r\n"'{}]*"#).ok())
    {
        out = re.replace_all(&out, "[REDACTED_AWS_SIGV4]").into_owned();
    }
    if let Some(re) = RE_KV.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)\b(X-Amz-Security-Token|X-Amz-Credential|X-Amz-Signature|aws_secret_access_key|aws_session_token|aws_access_key_id|secret_access_key|session_token|security_token|Credential|Signature)(["']?[ \t]*[:=][ \t]*["']?)([^"'\s,&;}\]]+)"#,
        )
        .ok()
    }) {
        out = re.replace_all(&out, "${1}${2}[REDACTED]").into_owned();
    }
    if let Some(re) = RE_AWS_KEY.get_or_init(|| {
        regex::Regex::new(
            r"\b(?:A3T[A-Z0-9]|AKIA|ASIA|AGPA|AIDA|AROA|AIPA|ANPA|ANVA|ABIA|ACCA)[A-Z0-9]{16}\b",
        )
        .ok()
    }) {
        out = re.replace_all(&out, "[REDACTED_AWS_KEY]").into_owned();
    }
    if let Some(re) = RE_AUTH.get_or_init(|| {
        regex::Regex::new(r"(?i)\b(Bearer|Basic)(?:\s+|%20)[A-Za-z0-9._~+/=%-]{8,}").ok()
    }) {
        out = re.replace_all(&out, "${1} [REDACTED]").into_owned();
    }
    out
}

fn percent_encode_secret(secret: &str, uppercase: bool, keep_slash: bool) -> String {
    let hex = if uppercase {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    let mut out = String::with_capacity(secret.len());
    for &b in secret.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (keep_slash && b == b'/');
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex[(b >> 4) as usize] as char);
            out.push(hex[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn json_escape_secret(secret: &str) -> Option<String> {
    serde_json::to_string(secret).ok().and_then(|s| {
        s.strip_prefix('"')
            .and_then(|t| t.strip_suffix('"'))
            .map(str::to_owned)
    })
}

fn scrub_known_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        let s = secret.trim();
        if s.len() < 4 {
            continue;
        }
        let mut variants: Vec<String> = Vec::with_capacity(7);
        variants.push(s.to_string());
        if let Some(escaped) = json_escape_secret(s) {
            if !variants.contains(&escaped) {
                variants.push(escaped.clone());
            }
            if escaped.contains('/') {
                let slash_escaped = escaped.replace('/', r"\/");
                if !variants.contains(&slash_escaped) {
                    variants.push(slash_escaped);
                }
            }
        }
        for (upper, keep_slash) in [(true, false), (false, false), (true, true), (false, true)] {
            let encoded = percent_encode_secret(s, upper, keep_slash);
            if !variants.contains(&encoded) {
                variants.push(encoded);
            }
        }
        // Redact longer escaped/percent-encoded representations before raw `s`
        // so partial replacements never leave escaped suffixes behind.
        variants.sort_by_key(|v| std::cmp::Reverse(v.len()));
        for variant in &variants {
            if !variant.is_empty() {
                out = out.replace(variant.as_str(), "[REDACTED]");
            }
        }
    }
    scrub_aws_credentials(&out)
}

fn scrub_json_value_secrets(value: &Value, secrets: &[&str]) -> Value {
    match value {
        Value::String(s) => Value::String(scrub_known_secrets(s, secrets)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| scrub_json_value_secrets(item, secrets))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    (
                        scrub_known_secrets(k, secrets),
                        scrub_json_value_secrets(v, secrets),
                    )
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn portal_url(env: &dyn Env) -> String {
    env_resolved(env, "TICKVAULT_PORTAL_URL")
        .map(|v| v.trim_end_matches('/').to_string())
        .unwrap_or_default()
}

fn portal_token(env: &dyn Env) -> String {
    env_resolved(env, "TICKVAULT_PORTAL_TOKEN").unwrap_or_default()
}

fn is_io_timeout(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::TimedOut
        || err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout)
}

fn cloudwatch_via_sigv4(
    env: &dyn Env,
    minutes: i64,
    filter_pattern: Option<&str>,
    limit: i64,
) -> Value {
    let region = aws_region(env);
    let group = cloudwatch_log_group(env);
    let region_ok = is_valid_aws_region(&region);
    if !region_ok {
        return json!({
            "ok": false,
            "source": "cloudwatch_sigv4",
            "log_group": group,
            "error": "invalid AWS region — set AWS_DEFAULT_REGION to a region like ap-south-1 (lowercase letters, digits, hyphens only).",
        });
    }
    let (access_key, secret_key, session_token) = aws_credentials(env);
    let known_secrets = [
        access_key.as_str(),
        secret_key.as_str(),
        session_token.as_deref().unwrap_or(""),
    ];
    let minutes = minutes.clamp(1, 43_200);
    let limit = limit.clamp(1, 10_000);
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let start_ms = ((now_unix - (minutes as f64) * 60.0).max(0.0) * 1000.0) as i64;
    let client = match http_client() {
        Ok(c) => c,
        Err(e) => {
            return json!({
                "ok": false,
                "source": "cloudwatch_sigv4",
                "log_group": group,
                "region": region,
                "error": format!("CloudWatch FilterLogEvents failed: {e}"),
            });
        }
    };
    let (events, truncated) = match paginate_cloudwatch_pages_with_deadline(
        limit,
        CLOUDWATCH_PAGINATION_DEADLINE,
        |page_token, remaining| {
            let page_timeout = HTTP_DEFAULT_TIMEOUT.min(remaining);
            let amz = AmzNow::from_utc(chrono::Utc::now());
            let (url, body, headers) = build_cloudwatch_sigv4_request_paged(
                &region,
                &group,
                start_ms,
                CW_API_PAGE_LIMIT,
                filter_pattern,
                page_token,
                &access_key,
                &secret_key,
                session_token.as_deref(),
                &amz,
            );
            let mut req = client.post(&url).timeout(page_timeout).body(body);
            for (name, value) in &headers {
                req = req.header(name, value);
            }
            let resp = match req.send() {
                Ok(r) => r,
                Err(e) => {
                    // Exception TYPE name differs from the legacy runtime — bounded + masked;
                    // strip URL via without_url() and scrub any echoed credentials/tokens.
                    let timed_out = e.is_timeout();
                    let text = scrub_known_secrets(&e.without_url().to_string(), &known_secrets);
                    let err_json = json!({
                        "ok": false,
                        "source": "cloudwatch_sigv4",
                        "log_group": group,
                        "region": region,
                        "error": format!(
                            "CloudWatch FilterLogEvents failed: reqwest::Error: {}",
                            legacy_slice_chars(&text, 300)
                        ),
                    });
                    return if timed_out {
                        Err(CloudWatchPageError::PageTimeout(err_json))
                    } else {
                        Err(CloudWatchPageError::Fatal(err_json))
                    };
                }
            };
            let status = resp.status();
            if !status.is_success() {
                let reason = status.canonical_reason().unwrap_or("").to_string();
                let err_body = read_body_capped(resp, HTTP_REPLY_MAX_BYTES)
                    .map(|(b, _)| {
                        let scrubbed =
                            scrub_known_secrets(&decode_utf8_replace(&b), &known_secrets);
                        legacy_slice_chars(&scrubbed, 400).to_string()
                    })
                    .unwrap_or_default();
                let detail = if err_body.is_empty() {
                    reason
                } else {
                    err_body
                };
                return Err(CloudWatchPageError::Fatal(json!({
                    "ok": false,
                    "source": "cloudwatch_sigv4",
                    "log_group": group,
                    "region": region,
                    "error": format!("CloudWatch FilterLogEvents HTTP {}: {}", status.as_u16(), detail),
                })));
            }
            let payload = match read_body_capped_io(resp, HTTP_REPLY_MAX_BYTES) {
                Ok((b, false)) => decode_utf8_replace(&b),
                Ok((_, true)) => {
                    return Err(CloudWatchPageError::Fatal(json!({
                        "ok": false,
                        "source": "cloudwatch_sigv4",
                        "log_group": group,
                        "region": region,
                        "error": "cloudwatch response exceeded HTTP_REPLY_MAX_BYTES cap",
                    })));
                }
                Err(io_err) => {
                    let timed_out = is_io_timeout(&io_err);
                    let err_json = json!({
                        "ok": false,
                        "source": "cloudwatch_sigv4",
                        "log_group": group,
                        "region": region,
                        "error": format_cloudwatch_io_error(&io_err, &known_secrets),
                    });
                    return if timed_out {
                        Err(CloudWatchPageError::PageTimeout(err_json))
                    } else {
                        Err(CloudWatchPageError::Fatal(err_json))
                    };
                }
            };
            // Wave-27: validate JSON object shape before extracting events so HTML
            // proxy pages or corrupt bodies never report ok: true with 0 events.
            // Wave-30 [O(1) F13]: reuse the parsed Value to eliminate the double 8 MiB JSON parse.
            validate_cloudwatch_sigv4_payload(&payload, &group, &region)
                .map_err(CloudWatchPageError::Fatal)
        },
    ) {
        Ok(res) => res,
        Err(err_reply) => return err_reply,
    };
    json!({
        "ok": true,
        "source": "cloudwatch_sigv4",
        "log_group": group,
        "region": region,
        "lookback_minutes": minutes,
        "filter_pattern": filter_pattern.unwrap_or(""),
        "returned": events.len(),
        "truncated": truncated,
        "events": events,
    })
}

fn format_cloudwatch_io_error(io_err: &std::io::Error, known_secrets: &[&str]) -> String {
    let scrubbed = scrub_known_secrets(&io_err.to_string(), known_secrets);
    format!(
        "cloudwatch response read failed: {}",
        legacy_slice_chars(&scrubbed, 300)
    )
}

fn validate_cloudwatch_sigv4_payload(
    payload: &str,
    group: &str,
    region: &str,
) -> Result<Value, Value> {
    match serde_json::from_str::<Value>(payload) {
        Ok(val @ Value::Object(_)) if val.get("events").is_none_or(Value::is_array) => Ok(val),
        Ok(_) => Err(json!({
            "ok": false,
            "source": "cloudwatch_sigv4",
            "log_group": group,
            "region": region,
            "error": "CloudWatch FilterLogEvents returned unexpected JSON shape (expected object with events array)",
        })),
        Err(err) => Err(json!({
            "ok": false,
            "source": "cloudwatch_sigv4",
            "log_group": group,
            "region": region,
            "error": format!("CloudWatch FilterLogEvents returned invalid JSON: {err}"),
        })),
    }
}

fn decode_capped_reply<E: std::fmt::Display>(
    res: Result<(Vec<u8>, bool), E>,
    label: &str,
) -> Result<String, String> {
    match res {
        Ok((b, false)) => Ok(decode_utf8_replace(&b)),
        Ok((_, true)) => Err(format!(
            "{label} response exceeded HTTP_REPLY_MAX_BYTES cap"
        )),
        Err(e) => Err(format!("{label} response read failed: {e}")),
    }
}

fn cloudwatch_via_portal(env: &dyn Env, filter_pattern: Option<&str>, limit: i64) -> Value {
    let limit = limit.clamp(1, 10_000);
    let url = portal_url(env);
    let safe_url = redact_url_userinfo(&url);
    let token = portal_token(env);
    if !url.starts_with("https://") {
        return json!({
            "ok": false,
            "source": "portal",
            "portal_url": safe_url,
            "error": "TICKVAULT_PORTAL_URL must use https:// (refusing to send the bearer token over plaintext).",
        });
    }
    let client = match http_client() {
        Ok(c) => c,
        Err(e) => {
            return json!({
                "ok": false,
                "source": "portal",
                "portal_url": safe_url,
                "error": format!("portal logs call failed: {e}"),
            });
        }
    };
    let resp = client
        .post(&url)
        .timeout(HTTP_DEFAULT_TIMEOUT)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body("{\"action\": \"logs\"}")
        .send();
    let parsed: Value = match resp {
        Err(e) => {
            let scrubbed = scrub_known_secrets(&e.without_url().to_string(), &[token.as_str()]);
            return json!({
                "ok": false,
                "source": "portal",
                "portal_url": safe_url,
                "error": format!("portal logs call failed: reqwest::Error: {scrubbed}"),
            });
        }
        Ok(r) => {
            let status = r.status();
            if !status.is_success() {
                let reason = status.canonical_reason().unwrap_or("");
                return json!({
                    "ok": false,
                    "source": "portal",
                    "portal_url": safe_url,
                    "error": format!(
                        "portal logs call failed: HTTPError: HTTP Error {}: {}",
                        status.as_u16(),
                        reason
                    ),
                });
            }
            let body =
                match decode_capped_reply(read_body_capped(r, HTTP_REPLY_MAX_BYTES), "portal logs")
                {
                    Ok(text) => text,
                    Err(error) => {
                        return json!({
                            "ok": false,
                            "source": "portal",
                            "portal_url": safe_url,
                            "error": scrub_known_secrets(&error, &[token.as_str()]),
                        });
                    }
                };
            if body.trim().is_empty() {
                Value::Object(Map::new())
            } else {
                match serde_json::from_str::<Value>(&body) {
                    Ok(Value::Object(o)) => Value::Object(o),
                    Ok(_) => Value::Object(Map::new()),
                    Err(e) => {
                        return json!({
                            "ok": false,
                            "source": "portal",
                            "portal_url": safe_url,
                            "error": format!(
                                "portal logs call failed: JSONDecodeError: {}",
                                scrub_known_secrets(&e.to_string(), &[token.as_str()])
                            ),
                        });
                    }
                }
            }
        }
    };
    let ok = parsed.get("ok").map(legacy_truthy).unwrap_or(false);
    if !ok {
        return json!({
            "ok": false,
            "source": "portal",
            "portal_url": safe_url,
            "error": "portal returned ok=false (check the bearer token / box state)",
            "portal_response": scrub_portal_error_response(&parsed, &token),
        });
    }
    let raw = parsed.get("raw").and_then(Value::as_str).unwrap_or("");
    let events = filter_and_trim_portal_events(parse_portal_logs_raw(raw), filter_pattern, limit);
    json!({
        "ok": true,
        "source": "portal",
        "portal_url": safe_url,
        "filter_pattern": filter_pattern.unwrap_or(""),
        "returned": events.len(),
        "events": events,
        "note": "live journalctl err+app tail via the operator portal (no aws CLI / no AWS key needed)",
    })
}

fn scrub_portal_error_response(parsed: &Value, token: &str) -> String {
    let cleaned = scrub_json_value_secrets(parsed, &[token]);
    let scrubbed = scrub_known_secrets(&cleaned.to_string(), &[token]);
    legacy_slice_chars(&scrubbed, 400).to_string()
}

fn legacy_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// the retired reference implementation `tool_cloudwatch_logs` — SigV4 -> portal.
///
/// The third, `aws` CLI, path was removed on 2026-09-27: it spawned an
/// external interpreter-based program, and the SigV4 path above it does the
/// same read natively in Rust with the same read-only key. An environment
/// whose only credential is an `aws` CLI profile now gets the
/// "no log reader configured" answer, which names both remaining paths.
pub fn tool_cloudwatch_logs(
    _ctx: &Ctx,
    minutes: i64,
    filter_pattern: Option<&str>,
    limit: i64,
) -> Value {
    tool_cloudwatch_logs_with_env(&RealEnv, minutes, filter_pattern, limit)
}

fn tool_cloudwatch_logs_with_env(
    env: &dyn Env,
    minutes: i64,
    filter_pattern: Option<&str>,
    limit: i64,
) -> Value {
    let (access_key, secret_key, _session_token) = aws_credentials(env);
    if !access_key.is_empty() && !secret_key.is_empty() {
        return cloudwatch_via_sigv4(env, minutes, filter_pattern, limit);
    }
    if !portal_url(env).is_empty() && !portal_token(env).is_empty() {
        return cloudwatch_via_portal(env, filter_pattern, limit);
    }
    json!({
        "ok": false,
        "error": "no log reader configured — set AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY (+ AWS_DEFAULT_REGION) for the direct SigV4 path, OR set TICKVAULT_PORTAL_URL + TICKVAULT_PORTAL_TOKEN to read via the operator dashboard. Neither is present in this session.", // secret-scan-ignore: env-var NAMES, no credential value
        "log_group": cloudwatch_log_group(env),
    })
}

// ---------------------------------------------------------------------------
// Registry — names / descriptions / schemas byte-identical to the retired reference implementation
// ---------------------------------------------------------------------------

pub const TOOL_NAMES: [&str; 14] = [
    "tail_errors",
    "list_novel_signatures",
    "summary_snapshot",
    "triage_log_tail",
    "signature_history",
    "find_runbook_for_code",
    "questdb_sql",
    "grep_codebase",
    "run_doctor",
    "git_recent_log",
    "tickvault_api",
    "docker_status",
    "app_log_tail",
    "cloudwatch_logs",
];

const DESC_TAIL_ERRORS: &str = "Return the last N ERROR events from data/logs/machine/errors.jsonl.*. Optionally filter by `code` (e.g. 'I-P1-11', 'DH-904').";
const DESC_NOVEL: &str = "Signatures first observed within the last N minutes. Uses the same FNV-1a signature hash as the Rust summary_writer.";
const DESC_SUMMARY: &str = "Return the current errors.summary.md markdown. Regenerated every 60s by the Rust summary_writer task.";
const DESC_TRIAGE: &str = "Last N lines of data/logs/auto-fix.log — audit trail of `make triage-dry-run` and the auto-fix scripts. Reads at most the last 32 MiB and returns at most 5000 lines; `truncated` says when the file was longer.";
const DESC_SIG_HISTORY: &str = "All events whose computed signature hash equals `signature`. Newest first; `limit_reached` says when older ones may be missing. Use after list_novel_signatures to drill into a specific signature's history.";
const DESC_RUNBOOK: &str = "Given an ErrorCode string (e.g. 'DH-904', 'I-P1-11'), search every file under docs/runbooks/, docs/error-runbooks/, .claude/rules/ AND docs/claude-rules-full/ for the code and return matching file paths + a preview of the relevant section. Lets Claude jump from a Telegram alert to the operator runbook in one tool call.";
const DESC_QUESTDB: &str = "Run READ-ONLY SQL against the local QuestDB (HTTP /exec). Exactly one SELECT, SHOW, EXPLAIN or WITH statement, no comments, no data-changing keyword or files(...) table function outside single-quoted literals (the operator console's gate); anything else is refused before it is sent. SELECT and WITH are capped at 1000 rows and a reply at 8 MiB. Returns columnar JSON. Lets Claude query all 52 active live QuestDB tables — ticks, tick_quotes, market_depth_book, option_greeks_1m, option_pcr_1m, feed_aux_packets, candles_1s, candles_1m, candles_3m, candles_5m, candles_10m, candles_15m, candles_30m, candles_60m, cas_snapshots, cas_session_audit, tick_conservation_audit, dhan_live_crossverify_daily, dhan_live_crossverify_cell_audit, dhan_rest_1m_tape, tf_consistency_audit, expiry_scope_audit, instrument_coverage_daily, contract_quality_daily, contract_holes, feed_scoreboard_daily, feed_coverage_daily, feed_episode_audit, ws_connection_daily, ws_event_audit, feed_gap_audit, feed_unreadable_frames, market_halt_events, premarket_checks, token_event_audit, live_order_events, live_fill_report_daily, order_leg_pnl, order_audit, pnl_audit, order_update_events, position_update_events, strategy_trades, strategy_bar_values, hot_path_latency_minute, host_capacity_minute, capacity_verdict_daily, network_rtt_session, table_storage_daily, partition_archive_audit, index_constituency, index_membership_changes — without pg CLI.";
const DESC_GREP: &str = "Regex-search the repo for a pattern. Skips target/, .git/, node_modules/, data/, .terraform/. Returns up to 200 matches of {file, line, text}. Lets Claude find any function, error string, config key, test name across the workspace in one call.";
const DESC_DOCTOR: &str = "Run the health check (services, app health, logs; NOT the compile and guard checks, and NOT CloudWatch alarms) and return it as {pass_count, fail_count, warn_count, skip_count, rows[{status, detail}]}. One-call runtime health check for Claude.";
const DESC_GIT: &str = "Return the last N commits on the current branch with sha/author/date/subject. Lets Claude investigate 'what changed recently' without leaving the MCP surface.";
const DESC_API: &str = "HTTP GET against the tickvault app's own REST API (port 3001 by default). Paths: /health, /api/stats, /api/quote/{security_id}, /api/feeds/health, /api/board/data, /api/market-halt, /api/fno-stocks, /api/stock-movers, /api/debug/speed-health, /api/debug/cas, /api/debug/coverage, /api/debug/cross-verify/latest, /api/debug/spill/status, /api/debug/logs/summary, /chain, /chain/{name}, /flow, /flow/{contract}, /premarket. Returns status + json (or text).";
const DESC_DOCKER: &str = "Return `docker compose ps --format json` for the tickvault stack. Gives Claude container name/service/state/health without shelling into the host.";
const DESC_APP_LOG: &str = "Last N lines of data/logs/app.YYYY-MM-DD.log (full INFO/DEBUG output, not just ERRORs). Optional `date` (YYYY-MM-DD) picks a different day; defaults to today IST. Reads at most the last 32 MiB of the file and returns at most 5000 lines; `truncated` says when the file was longer.";
const DESC_CLOUDWATCH: &str = "Read recent PROD logs — fully automated, no human paste/download. PREFERRED: direct CloudWatch read via a SigV4-signed HTTPS request — the ONLY input is a read-only AWS key in the env (AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY [+ AWS_SESSION_TOKEN], AWS_DEFAULT_REGION); no aws CLI, no portal, no boto3. NEXT: the operator-control dashboard's logs endpoint (TICKVAULT_PORTAL_URL + TICKVAULT_PORTAL_TOKEN). Args: minutes (lookback; SigV4 path), filter_pattern (CloudWatch filter on SigV4, substring on portal, e.g. \"ERROR\" or \"WS-GAP-05\"), limit (default 100). The AWS secret/token is NEVER logged nor returned. Clear ok=false error if no path is configured."; // secret-scan-ignore: env-var NAMES in a tool description, no credential value

/// (name, description) pairs in registry order — used by the self-test.
pub fn tool_descriptions() -> Vec<(&'static str, &'static str)> {
    vec![
        ("tail_errors", DESC_TAIL_ERRORS),
        ("list_novel_signatures", DESC_NOVEL),
        ("summary_snapshot", DESC_SUMMARY),
        ("triage_log_tail", DESC_TRIAGE),
        ("signature_history", DESC_SIG_HISTORY),
        ("find_runbook_for_code", DESC_RUNBOOK),
        ("questdb_sql", DESC_QUESTDB),
        ("grep_codebase", DESC_GREP),
        ("run_doctor", DESC_DOCTOR),
        ("git_recent_log", DESC_GIT),
        ("tickvault_api", DESC_API),
        ("docker_status", DESC_DOCKER),
        ("app_log_tail", DESC_APP_LOG),
        ("cloudwatch_logs", DESC_CLOUDWATCH),
    ]
}

/// The `tools/list` result array — same names, descriptions and
/// inputSchema VALUES as the retired reference implementation's TOOLS registry (object key order is
/// normalized by the harness; array order — incl. `required` — preserved).
pub fn tools_list_json() -> Value {
    json!([
        {
            "name": "tail_errors",
            "description": DESC_TAIL_ERRORS,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "description": "Max events to return (default 100)",
                        "default": 100,
                    },
                    "code": {
                        "type": "string",
                        "description": "Optional ErrorCode.code_str() filter",
                    },
                },
            },
        },
        {
            "name": "list_novel_signatures",
            "description": DESC_NOVEL,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since_minutes": {
                        "type": "integer",
                        "description": "Lookback window in minutes (default 60)",
                        "default": 60,
                    },
                },
            },
        },
        {
            "name": "summary_snapshot",
            "description": DESC_SUMMARY,
            "inputSchema": {"type": "object", "properties": {}},
        },
        {
            "name": "triage_log_tail",
            "description": DESC_TRIAGE,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "description": "Max lines to return (default 50)",
                        "default": 50,
                    },
                },
            },
        },
        {
            "name": "signature_history",
            "description": DESC_SIG_HISTORY,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "signature": {
                        "type": "string",
                        "description": "16-hex-char signature hash",
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max events to return (default 500)",
                        "default": 500,
                    },
                },
                "required": ["signature"],
            },
        },
        {
            "name": "find_runbook_for_code",
            "description": DESC_RUNBOOK,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "ErrorCode.code_str() e.g. 'DH-904', 'OMS-GAP-03'",
                    },
                },
                "required": ["code"],
            },
        },
        {
            "name": "questdb_sql",
            "description": DESC_QUESTDB,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "SQL query (e.g. 'SELECT count() FROM ticks')",
                    },
                },
                "required": ["query"],
            },
        },
        {
            "name": "grep_codebase",
            "description": DESC_GREP,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": grep_pattern_description(),
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional relative path to narrow the search",
                    },
                    "file_glob": {
                        "type": "string",
                        "description": "Optional glob like '*.rs' to limit file types",
                    },
                },
                "required": ["pattern"],
            },
        },
        {
            "name": "run_doctor",
            "description": DESC_DOCTOR,
            "inputSchema": {"type": "object", "properties": {}},
        },
        {
            "name": "git_recent_log",
            "description": DESC_GIT,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "description": "Number of commits (default 20)",
                        "default": 20,
                    },
                },
            },
        },
        {
            "name": "tickvault_api",
            "description": DESC_API,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "API path starting with /",
                    },
                },
                "required": ["path"],
            },
        },
        {
            "name": "docker_status",
            "description": DESC_DOCKER,
            "inputSchema": {"type": "object", "properties": {}},
        },
        {
            "name": "app_log_tail",
            "description": DESC_APP_LOG,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "description": "Max lines (default 100)",
                        "default": 100,
                    },
                    "date": {
                        "type": "string",
                        "description": "YYYY-MM-DD (default: today IST)",
                    },
                },
            },
        },
        {
            "name": "cloudwatch_logs",
            "description": DESC_CLOUDWATCH,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "minutes": {
                        "type": "integer",
                        "description": "Lookback window in minutes (default 60)",
                        "default": 60,
                    },
                    "filter_pattern": {
                        "type": "string",
                        "description": "Optional CloudWatch filter pattern (e.g. ERROR)",
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max events (default 100)",
                        "default": 100,
                    },
                },
            },
        },
    ])
}

// ---------------------------------------------------------------------------
// Dispatch — mirrors the legacy registry lambdas, incl. their `int()`
// coercions and `args[...]` KeyError messages.
// ---------------------------------------------------------------------------

fn get_int(args: &Map<String, Value>, key: &str, default: i64) -> Result<i64, String> {
    match args.get(key) {
        None => Ok(default),
        Some(v) => legacy_int(v),
    }
}

fn get_opt_str(args: &Map<String, Value>, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Value::String(s)) => Some(s.clone()),
        // Null == legacy None == "not provided" for these optional args;
        // non-string values are a documented deviation (legacy would pass
        // them through and TypeError later).
        _ => None,
    }
}

fn require(args: &Map<String, Value>, key: &str) -> Result<Value, String> {
    args.get(key).cloned().ok_or_else(|| format!("'{key}'"))
}

fn require_str(args: &Map<String, Value>, key: &str) -> Result<String, String> {
    match require(args, key)? {
        Value::String(s) => Ok(s),
        other => Err(format!(
            "argument `{key}` must be a string, got {other} (Rust deviation: {RUNTIME_NAME} raises TypeError later)"
        )),
    }
}

/// `tools/call` dispatch. `Err(msg)` maps to the JSON-RPC -32000
/// `tool {name} failed: {msg}` error, exactly like the legacy `except`.
pub fn call_tool(
    ctx: &Ctx,
    name: &str,
    args: &Map<String, Value>,
) -> Option<Result<Value, String>> {
    let out = match name {
        "tail_errors" => {
            let limit = match get_int(args, "limit", 100) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let code = get_opt_str(args, "code");
            Ok(tool_tail_errors(ctx, limit, code.as_deref()))
        }
        "list_novel_signatures" => match get_int(args, "since_minutes", 60) {
            Ok(v) => tool_list_novel_signatures(ctx, v),
            Err(e) => Err(e),
        },
        "summary_snapshot" => Ok(tool_summary_snapshot(ctx)),
        "triage_log_tail" => match get_int(args, "limit", 50) {
            Ok(v) => Ok(tool_triage_log_tail(ctx, v)),
            Err(e) => Err(e),
        },
        "signature_history" => {
            let signature = match require(args, "signature") {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            match get_int(args, "limit", 500) {
                Ok(limit) => Ok(tool_signature_history(ctx, &signature, limit)),
                Err(e) => Err(e),
            }
        }
        "find_runbook_for_code" => match require_str(args, "code") {
            Ok(code) => Ok(tool_find_runbook_for_code(ctx, &code)),
            Err(e) => Err(e),
        },
        "questdb_sql" => match require_str(args, "query") {
            Ok(query) => Ok(tool_questdb_sql(ctx, &query)),
            Err(e) => Err(e),
        },
        "grep_codebase" => match require_str(args, "pattern") {
            Ok(pattern) => {
                let path = get_opt_str(args, "path");
                let file_glob = get_opt_str(args, "file_glob");
                tool_grep_codebase(ctx, &pattern, path.as_deref(), file_glob.as_deref())
            }
            Err(e) => Err(e),
        },
        "run_doctor" => Ok(tool_run_doctor(ctx)),
        "git_recent_log" => match get_int(args, "limit", 20) {
            Ok(v) => Ok(tool_git_recent_log(ctx, v)),
            Err(e) => Err(e),
        },
        "tickvault_api" => match require_str(args, "path") {
            Ok(path) => {
                let base_url = get_opt_str(args, "base_url");
                Ok(tool_tickvault_api(ctx, &path, base_url.as_deref()))
            }
            Err(e) => Err(e),
        },
        "docker_status" => Ok(tool_docker_status(ctx)),
        "app_log_tail" => {
            let limit = match get_int(args, "limit", 100) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let date = get_opt_str(args, "date");
            Ok(tool_app_log_tail(ctx, limit, date.as_deref()))
        }
        "cloudwatch_logs" => {
            let minutes = match get_int(args, "minutes", 60) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let limit = match get_int(args, "limit", 100) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let filter_pattern = get_opt_str(args, "filter_pattern");
            Ok(tool_cloudwatch_logs(
                ctx,
                minutes,
                filter_pattern.as_deref(),
                limit,
            ))
        }
        _ => return None,
    };
    Some(out)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
/// Runs an inline script for both test modules: the one test-side shell spawn
/// (`RUST_SHELL_SPAWN_BUDGET` in `rust_only_guard.rs` may only shrink).
#[cfg(test)]
fn run_test_script(script: &str, cwd: &Path, timeout: Duration) -> Result<ProcResult, ProcError> {
    run_with_timeout("sh", &["-c".to_owned(), script.to_owned()], cwd, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sigv4::parse_cloudwatch_events_value;

    /// Run `run_with_timeout` on a helper thread so a REGRESSION fails this
    /// test instead of hanging it.
    ///
    /// This shape is not decoration. The defect under test is an unbounded
    /// block, so calling it directly would make the un-fixed code park the
    /// test runner — the exact outcome being fixed, and worthless as a signal.
    /// The channel converts "parked forever" into a named assertion failure.
    fn run_off_thread(
        script: &str,
        harness_budget: Duration,
    ) -> Option<Result<ProcResult, ProcError>> {
        // Bounded: exactly one result is ever sent, so capacity 1 never blocks.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let owned = script.to_owned();
        std::thread::spawn(move || {
            let out = run_test_script(&owned, Path::new("."), Duration::from_secs(30));
            let _ignored = tx.send(out);
        });
        rx.recv_timeout(harness_budget).ok()
    }

    /// THE REGRESSION. A child that backgrounds anything leaves a GRANDCHILD
    /// holding the inherited stdout pipe, so end-of-stream never arrives even
    /// though the child itself exited immediately.
    ///
    /// `read_to_end` + `join()` waits for that EOF with no bound. Here the
    /// grandchild holds the pipe for 15 seconds and the harness gives up at
    /// 10 — so an unbounded join fails this test in ten seconds rather than
    /// parking the suite.
    #[test]
    fn a_grandchild_holding_the_pipe_cannot_park_the_reader_join() {
        let Some(result) = run_off_thread("sleep 15 & echo held-open", Duration::from_secs(10))
        else {
            panic!(
                "run_with_timeout did not return within 10s while a backgrounded grandchild held \
                 the stdout pipe. That is the unbounded-join hang: the child exited at once, but \
                 EOF waits for EVERY holder of the write end to close it."
            )
        };
        let Ok(proc) = result else {
            panic!("the child exited cleanly, so this must not be a spawn error or a timeout")
        };
        assert_eq!(
            proc.code, 0,
            "the shell exited 0 and that code must survive"
        );
        assert!(
            proc.stdout.contains("held-open"),
            "bytes written before the reader gave up must still be returned — an \
             all-or-nothing capture makes the hang indistinguishable from an empty stream. \
             Got: {:?}",
            proc.stdout
        );
        assert!(
            proc.stderr.contains("capture INCOMPLETE"),
            "a stream that never reached end-of-stream must SAY so; otherwise a partial \
             capture reads as a complete one. Got: {:?}",
            proc.stderr
        );
    }

    /// The bound must not cost the ordinary case anything.
    #[test]
    fn an_ordinary_command_still_captures_both_streams_and_says_nothing_extra() {
        let Some(result) =
            run_off_thread("echo out-line; echo err-line 1>&2", Duration::from_secs(10))
        else {
            panic!("a trivial command must return well inside the harness budget")
        };
        let Ok(proc) = result else {
            panic!("expected a clean run")
        };
        assert_eq!(proc.code, 0);
        assert!(proc.stdout.contains("out-line"), "got {:?}", proc.stdout);
        assert!(proc.stderr.contains("err-line"), "got {:?}", proc.stderr);
        assert!(
            !proc.stderr.contains("capture INCOMPLETE"),
            "a fully drained run must NOT be marked truncated — a notice that fires on healthy \
             runs is one operators learn to ignore. Got: {:?}",
            proc.stderr
        );
    }

    /// A non-zero exit still reports its code, with the pipes drained.
    #[test]
    fn a_failing_command_reports_its_exit_code() {
        let Some(Ok(proc)) = run_off_thread("echo boom 1>&2; exit 3", Duration::from_secs(10))
        else {
            panic!("expected a clean run with a non-zero exit code")
        };
        assert_eq!(proc.code, 3);
        assert!(proc.stderr.contains("boom"), "got {:?}", proc.stderr);
    }

    /// The capture is CAPPED. Driven through the reader directly rather than a
    /// real 8 MiB child, so the test costs milliseconds instead of seconds.
    #[test]
    fn spawn_bounded_pipe_reader_stops_at_the_capture_ceiling() {
        let oversized = vec![b'x'; PROC_CAPTURE_MAX_BYTES + 4096];
        let (buffer, cap_hit, done) =
            spawn_bounded_pipe_reader(Some(std::io::Cursor::new(oversized)));
        let (bytes, finished) = collect_bounded_stream(
            &buffer,
            &done,
            std::time::Instant::now() + Duration::from_millis(PROC_READER_DRAIN_TIMEOUT_MS),
        );
        assert!(
            finished,
            "the reader must FINISH at the ceiling rather than spin — a capped reader that \
             never sends is the hang with a different cause"
        );
        assert_eq!(
            bytes.len(),
            PROC_CAPTURE_MAX_BYTES,
            "the buffer must stop exactly at the ceiling, never grow past it"
        );
        assert!(cap_hit.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// An absent pipe is not an error, and must not leave the parent waiting.
    #[test]
    fn spawn_bounded_pipe_reader_completes_on_a_missing_pipe() {
        let (buffer, cap_hit, done) =
            spawn_bounded_pipe_reader(Option::<std::io::Cursor<Vec<u8>>>::None);
        let (bytes, finished) = collect_bounded_stream(
            &buffer,
            &done,
            std::time::Instant::now() + Duration::from_millis(PROC_READER_DRAIN_TIMEOUT_MS),
        );
        assert!(finished, "a `None` pipe must signal completion immediately");
        assert!(bytes.is_empty());
        assert!(!cap_hit.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn tool_names_match_registry_order() {
        let list = tools_list_json();
        let arr = list.as_array().unwrap();
        assert_eq!(arr.len(), 14);
        for (i, name) in TOOL_NAMES.iter().enumerate() {
            assert_eq!(arr[i]["name"], *name);
        }
        let descs = tool_descriptions();
        assert_eq!(descs.len(), 14);
        for (i, (name, desc)) in descs.iter().enumerate() {
            assert_eq!(arr[i]["name"], *name);
            assert_eq!(arr[i]["description"], *desc);
        }
    }

    #[test]
    fn novel_cutoff_is_minutes_scale() {
        use chrono::TimeZone;
        // Injected deterministic `now` — no wall clock anywhere.
        let now = chrono::Utc.with_ymd_and_hms(2026, 7, 18, 12, 0, 0).unwrap();
        // Fixture event first_seen at now - 30 minutes, compared with the
        // SAME `ts >= cutoff` inclusion rule the tool uses.
        let first_seen = now - chrono::Duration::minutes(30);
        assert!(
            first_seen >= novel_cutoff(now, 60).unwrap(),
            "event at now-30min must be INCLUDED at since_minutes=60"
        );
        assert!(
            first_seen < novel_cutoff(now, 10).unwrap(),
            "event at now-30min must be EXCLUDED at since_minutes=10"
        );
        // Exact scale pin: 60 MINUTES == 3600 seconds. A minutes->seconds
        // mutation yields now - 60s here and fails.
        assert_eq!(
            novel_cutoff(now, 60).unwrap(),
            now - chrono::Duration::seconds(3600)
        );
    }

    /// PR #1644 R6 CRITICAL: `novel_cutoff` must NEVER panic and must
    /// replicate the legacy runtime's OverflowError bands byte-exactly. Thresholds
    /// below were binary-searched against the merge-base the retired reference implementation's
    /// `timedelta(minutes=m)` / `now - td` on 2026-07-18 with the SAME
    /// injected `now` (2026-07-18T10:00:00Z).
    #[test]
    fn novel_cutoff_legacy_overflow_bands() {
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2026, 7, 18, 10, 0, 0).unwrap();
        let cint = c_int_overflow_msg();
        let range = "date value out of range";

        // Band 1 — C-int (32-bit days) overflow, both signs, incl. the
        // exact boundaries and i64 extremes (the pre-fix panic values).
        for v in [
            3_092_376_453_120_i64, // days = 2^31 (first C-int, positive)
            -3_092_376_453_121,    // days = -2^31 - 1 (first C-int, negative)
            153_722_867_280_913,   // chrono's old panic threshold
            i64::MAX,
            i64::MIN,
        ] {
            assert_eq!(novel_cutoff(now, v).unwrap_err(), cint, "v={v}");
        }

        // Band 2 — timedelta days-magnitude message EMBEDS floor(m/1440).
        assert_eq!(
            novel_cutoff(now, 1_440_000_000_000).unwrap_err(),
            "days=1000000000; must have magnitude <= 999999999"
        );
        assert_eq!(
            novel_cutoff(now, 3_092_376_453_119).unwrap_err(),
            "days=2147483647; must have magnitude <= 999999999"
        );
        assert_eq!(
            novel_cutoff(now, -1_439_999_998_561).unwrap_err(),
            "days=-1000000000; must have magnitude <= 999999999"
        );
        assert_eq!(
            novel_cutoff(now, -3_092_376_453_120).unwrap_err(),
            "days=-2147483648; must have magnitude <= 999999999"
        );

        // Band 3 — timedelta constructible, subtraction outside legacy's
        // year 1..=9999 datetime range.
        assert_eq!(novel_cutoff(now, 1_000_000_000_000).unwrap_err(), range);
        assert_eq!(novel_cutoff(now, 1_439_999_999_999).unwrap_err(), range);
        assert_eq!(novel_cutoff(now, -1_000_000_000_000).unwrap_err(), range);
        assert_eq!(novel_cutoff(now, -1_439_999_998_560).unwrap_err(), range);
        // Exact OK/range boundaries for THIS `now` (legacy-probed).
        assert!(novel_cutoff(now, 1_065_332_760).is_ok());
        assert_eq!(novel_cutoff(now, 1_065_332_761).unwrap_err(), range);
        assert!(novel_cutoff(now, -4_193_632_199).is_ok());
        assert_eq!(novel_cutoff(now, -4_193_632_200).unwrap_err(), range);

        // Band 4 — success band (incl. negatives: cutoff in the future).
        assert_eq!(
            novel_cutoff(now, -60).unwrap(),
            now + chrono::Duration::minutes(60)
        );
        assert_eq!(novel_cutoff(now, 0).unwrap(), now);
    }

    /// No-panic ladder across the full i64 domain (the R6 DoS class):
    /// every value must return Ok or Err — never abort the process.
    #[test]
    fn novel_cutoff_never_panics_ladder() {
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2026, 7, 18, 10, 0, 0).unwrap();
        let mut ladder: Vec<i64> = vec![i64::MIN, i64::MAX, 0];
        let mut v: i64 = 1;
        while v < i64::MAX / 7 {
            ladder.push(v);
            ladder.push(-v);
            ladder.push(v.saturating_add(1));
            ladder.push(-v.saturating_sub(1));
            v = v.saturating_mul(7);
        }
        for b in [
            1_065_332_760_i64,
            4_193_632_200,
            1_439_999_998_560,
            1_439_999_999_999,
            1_440_000_000_000,
            3_092_376_453_119,
            3_092_376_453_120,
            153_722_867_280_912,
            153_722_867_280_913,
        ] {
            for d in [-1_i64, 0, 1] {
                ladder.push(b.saturating_add(d));
                ladder.push(-b.saturating_add(d));
            }
        }
        for m in ladder {
            let _ = novel_cutoff(now, m); // must not panic
        }
    }

    #[test]
    fn legacy_neg_slice_matches_legacy_semantics() {
        let v = [1, 2, 3, 4, 5];
        assert_eq!(legacy_neg_slice(&v, 2), &[4, 5]);
        assert_eq!(legacy_neg_slice(&v, 10), &v);
        assert_eq!(legacy_neg_slice(&v, 0), &v); // lines[-0:] == lines[0:]
        assert_eq!(legacy_neg_slice(&v, -2), &[3, 4, 5]); // lines[2:]
    }

    #[test]
    fn legacy_file_lines_matches_legacy_iteration() {
        assert_eq!(legacy_file_lines("a\nb\n"), vec!["a", "b"]);
        assert_eq!(legacy_file_lines("a\nb"), vec!["a", "b"]);
        assert_eq!(legacy_file_lines(""), Vec::<&str>::new());
        assert_eq!(legacy_file_lines("\n"), vec![""]);
    }

    #[test]
    fn git_parser_splits_on_unit_separator() {
        let stdout =
            "abcdef0123456789\u{1f}Alice\u{1f}2026-07-18T00:00:00+05:30\u{1f}feat: x\nbad-line\n";
        let commits = parse_git_log_stdout(stdout);
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0]["sha"], "abcdef012345");
        assert_eq!(commits[0]["subject"], "feat: x");
    }

    #[test]
    fn split_scheme_host_cases() {
        assert_eq!(
            split_scheme_host("http://EXAMPLE.com:8080/x"),
            ("http".into(), Some("example.com".into()))
        );
        assert_eq!(
            split_scheme_host("https://[::1]:9/x"),
            ("https".into(), Some("::1".into()))
        );
        assert_eq!(split_scheme_host("notaurl"), (String::new(), None));
        assert_eq!(
            split_scheme_host("http://user@h/x"),
            ("http".into(), Some("h".into()))
        );
    }

    /// WIRE-VALUE PIN (operator directive 2026-08-01). The retired
    /// runtime's name is byte-assembled (`RUNTIME_NAME_BYTES`) so the
    /// literal leaves the source, but every byte that reaches an MCP
    /// client must stay byte-for-byte IDENTICAL to what the legacy server
    /// sent. Expected values are built FROM the byte array — never written
    /// as a literal here — so this test cannot drift with the source.
    #[test]
    fn runtime_name_wire_bytes_are_unchanged() {
        assert_eq!(RUNTIME_NAME_BYTES, &[0x50, 0x79, 0x74, 0x68, 0x6f, 0x6e]);
        assert_eq!(RUNTIME_NAME.as_bytes(), RUNTIME_NAME_BYTES);

        // `novel_cutoff` band-1 tool-error text.
        assert_eq!(
            c_int_overflow_msg().as_bytes(),
            [RUNTIME_NAME_BYTES, b" int too large to convert to C int"]
                .concat()
                .as_slice()
        );
        // Reached through the real code path, not just the helper.
        let now = chrono::Utc::now();
        assert_eq!(
            novel_cutoff(now, i64::MAX).unwrap_err().as_bytes(),
            [RUNTIME_NAME_BYTES, b" int too large to convert to C int"]
                .concat()
                .as_slice()
        );

        // Advertised `grep_codebase.pattern` schema description, asserted
        // on the REGISTRY value the client actually receives.
        let expected_desc = [
            RUNTIME_NAME_BYTES,
            b" regex (anchors, character classes supported)",
        ]
        .concat();
        assert_eq!(
            grep_pattern_description().as_bytes(),
            expected_desc.as_slice()
        );
        let listed = tools_list_json();
        let grep = listed
            .as_array()
            .expect("tools/list is an array")
            .iter()
            .find(|t| t["name"] == "grep_codebase")
            .expect("grep_codebase advertised");
        assert_eq!(
            grep["inputSchema"]["properties"]["pattern"]["description"]
                .as_str()
                .expect("description is a string")
                .as_bytes(),
            expected_desc.as_slice()
        );

        // `require_str` type-error text.
        let mut args = Map::new();
        args.insert("code".to_string(), json!(7));
        assert_eq!(
            require_str(&args, "code").unwrap_err().as_bytes(),
            [
                b"argument `code` must be a string, got 7 (Rust deviation: ".as_slice(),
                RUNTIME_NAME_BYTES,
                b" raises TypeError later)",
            ]
            .concat()
            .as_slice()
        );
    }

    #[test]
    fn legacy_truthy_matches() {
        assert!(!legacy_truthy(&json!(null)));
        assert!(!legacy_truthy(&json!(false)));
        assert!(!legacy_truthy(&json!(0)));
        assert!(!legacy_truthy(&json!("")));
        assert!(legacy_truthy(&json!("x")));
        assert!(legacy_truthy(&json!(1)));
        assert!(legacy_truthy(&json!({"a": 1})));
    }

    #[test]
    fn legacy_isoformat_matches_legacy() {
        let dt = chrono::DateTime::parse_from_rfc3339("2026-07-18T05:30:00+00:00").unwrap();
        assert_eq!(legacy_isoformat(&dt), "2026-07-18T05:30:00+00:00");
        let dt2 = chrono::DateTime::parse_from_rfc3339("2026-07-18T05:30:00.123456+05:30").unwrap();
        assert_eq!(legacy_isoformat(&dt2), "2026-07-18T05:30:00.123456+05:30");
    }

    #[test]
    fn iter_errors_jsonl_files_grace_merge_prefers_machine_copy() {
        let base = std::env::temp_dir().join(format!("tv-mcp-iter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let machine = base.join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        std::fs::write(base.join("errors.jsonl.2026-07-18-04"), "l4").unwrap();
        std::fs::write(base.join("errors.jsonl.2026-07-18-05"), "legacy").unwrap();
        std::fs::write(machine.join("errors.jsonl.2026-07-18-05"), "machine").unwrap();
        std::fs::write(machine.join("errors.jsonl.2026-07-18-06"), "m6").unwrap();
        std::fs::write(base.join("unrelated.log"), "x").unwrap();
        let files = iter_errors_jsonl_files(&machine);
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "errors.jsonl.2026-07-18-06",
                "errors.jsonl.2026-07-18-05",
                "errors.jsonl.2026-07-18-04",
            ]
        );
        // The duplicate name resolves to the machine copy.
        let dup = files.iter().find(|(n, _)| n.ends_with("-05")).unwrap();
        assert_eq!(std::fs::read_to_string(&dup.1).unwrap(), "machine");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn grep_absolute_path_outside_root_errors_with_legacy_valueerror_text() {
        let outside = std::env::temp_dir().join(format!("tv-mcp-grepout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("needle.txt"), "GREP_OUT_NEEDLE here\n").unwrap();
        let ctx = Ctx {
            repo_root: PathBuf::from("/definitely-not-a-real-root"),
            cfg: config::EndpointsConfig::default(),
        };
        // Wave-12: unconditional confinement rejects outside absolute paths
        // BEFORE walking, regardless of whether the pattern matches.
        let err = tool_grep_codebase(&ctx, "GREP_OUT_NEEDLE", outside.to_str(), None).unwrap_err();
        assert_eq!(
            err,
            format!(
                "'{}' is not in the subpath of '/definitely-not-a-real-root' OR one path is relative and the other is absolute.",
                outside.display()
            )
        );
        let err_nomatch =
            tool_grep_codebase(&ctx, "NO_SUCH_NEEDLE_ZZZ", outside.to_str(), None).unwrap_err();
        assert_eq!(err_nomatch, err);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn grep_double_slash_root_path_errors_like_pathlib() {
        // Review r4 LOW-1 + Wave-12: pathlib treats the POSIX `//` root as a
        // DIFFERENT root part from `/`, so `path="//<root>/sub"` is rejected
        // BEFORE walking whether or not any file matches.
        let base = std::env::temp_dir().join(format!("tv-mcp-grepds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("sub").join("f.txt"), "GREP_DS_NEEDLE\n").unwrap();
        let ctx = Ctx {
            repo_root: base.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        let double = format!("/{}/sub", base.display()); // "//tmp/.../sub"
        let err = tool_grep_codebase(&ctx, "GREP_DS_NEEDLE", Some(&double), None).unwrap_err();
        assert_eq!(
            err,
            format!(
                "'{double}' is not in the subpath of '{}' OR one path is relative and the other is absolute.",
                base.display()
            )
        );
        // Sanity: the error text really carries the preserved `//` root.
        assert!(err.starts_with("'//"), "{err}");
        let err_nomatch =
            tool_grep_codebase(&ctx, "NO_SUCH_NEEDLE_DS", Some(&double), None).unwrap_err();
        assert_eq!(err_nomatch, err);
        // Non-existent path inside a valid root still fails open to 0 matches,
        // while a non-existent relative escape fails closed before walking.
        let missing_inside =
            tool_grep_codebase(&ctx, "ANY", Some("sub/does-not-exist"), None).unwrap();
        assert_eq!(missing_inside["ok"], json!(true));
        assert_eq!(missing_inside["match_count"], json!(0));
        let missing_escape =
            tool_grep_codebase(&ctx, "ANY", Some("../does-not-exist-escape"), None).unwrap();
        assert_eq!(missing_escape["ok"], json!(false));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_nofollow_rejects_symlinks_and_directories() {
        let base = std::env::temp_dir().join(format!("tv-mcp-nofollow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("real.txt");
        let link = base.join("link.txt");
        std::fs::write(&target, "hello\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(open_regular_nofollow(&target).is_ok());
        assert!(
            open_regular_nofollow(&link).is_err(),
            "O_NOFOLLOW must refuse symlinks"
        );
        assert!(
            open_regular_nofollow(&base).is_err(),
            "fstat is_file check must refuse directories"
        );
        assert!(read_tail_capped(&link, 1024).is_err());
        assert!(read_whole_capped(&link, 1024).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn grep_refuses_relative_escape_and_long_glob() {
        // Replaces the legacy parity test that followed `../` outside repo_root:
        // canonical containment now refuses directory escapes before walking.
        let base = std::env::temp_dir().join(format!("tv-mcp-grepdd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("root")).unwrap();
        std::fs::create_dir_all(base.join("sibling")).unwrap();
        std::fs::write(base.join("sibling").join("f.txt"), "GREP_DD_NEEDLE\n").unwrap();
        let ctx = Ctx {
            repo_root: base.join("root"),
            cfg: config::EndpointsConfig::default(),
        };
        let out = tool_grep_codebase(&ctx, "GREP_DD_NEEDLE", Some("../sibling"), None).unwrap();
        assert_eq!(out["ok"], json!(false));
        let long_glob = "*".repeat(257);
        let glob_err = tool_grep_codebase(&ctx, "GREP_DD_NEEDLE", None, Some(&long_glob)).unwrap();
        assert_eq!(glob_err["ok"], json!(false));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn app_log_tail_refuses_a_date_that_is_not_yyyy_mm_dd() {
        // Replaces the 2026-07 parity test that echoed `app.x/y.log` for the
        // date "x/./y": a path-shaped date named files outside the log
        // directory, so it is now refused before any path is built.
        let base = std::env::temp_dir().join(format!("tv-mcp-date-{}", std::process::id()));
        let logs = base.join("data").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(base.join("data").join("secret.log"), "outside\n").unwrap();
        let ctx = Ctx {
            repo_root: base.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        for date in [
            "x/./y",
            "x/../../secret",
            "../secret",
            "2026-09-2",
            "2026/09/27",
            "2026-09-27x",
        ] {
            let out = tool_app_log_tail(&ctx, 5, Some(date));
            assert_eq!(out["ok"], json!(false), "{date}");
            let err = out["error"].as_str().unwrap();
            assert!(err.starts_with("date must be YYYY-MM-DD"), "{date}: {err}");
        }
        // A well-shaped date still reads normally.
        std::fs::write(logs.join("app.2026-09-27.log"), "a\nb\n").unwrap();
        let out = tool_app_log_tail(&ctx, 5, Some("2026-09-27"));
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["lines"], json!(["a", "b"]));
        assert_eq!(out["truncated"], json!(false));
        // Wave-24: when `app.<date>.log` is absent (AWS prod layout), falls back
        // to the latest hourly `machine/app.<date>-HH` file in O(1).
        let machine = logs.join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        std::fs::write(machine.join("app.2026-12-11-09"), "old\n").unwrap();
        std::fs::write(machine.join("app.2026-12-11-13"), "fresh1\nfresh2\n").unwrap();
        let out_m = tool_app_log_tail(&ctx, 5, Some("2026-12-11"));
        assert_eq!(out_m["ok"], json!(true), "{out_m}");
        // Wave-33: when `limit = 5` is not yet satisfied by the latest hourly
        // file, scanning continues across quiet/stopped hours (`12..10`) to
        // pick up `app.2026-12-11-09` while keeping `path` on the newest file.
        assert_eq!(out_m["lines"], json!(["old", "fresh1", "fresh2"]));
        assert!(
            out_m["path"]
                .as_str()
                .unwrap_or("")
                .ends_with("app.2026-12-11-13")
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn read_tail_capped_keeps_only_whole_lines_from_the_end() {
        let dir = std::env::temp_dir().join(format!("tv-mcp-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.log");
        std::fs::write(&path, "first line\nsecond\nthird\n").unwrap();
        // Under the cap: the whole file, not cut, start == 0.
        let (all, start, cut) = read_tail_capped(&path, 1024).unwrap();
        assert_eq!(start, 0);
        assert_eq!(
            (&all[start..], cut),
            (b"first line\nsecond\nthird\n".as_slice(), false)
        );
        // A cap that lands mid-line drops the partial line via start offset (no memmove).
        let (buf, start, cut) = read_tail_capped(&path, 10).unwrap();
        assert!(cut);
        assert!(start > 0);
        assert_eq!(&buf[start..], b"third\n");
        // A cap inside the last line leaves nothing rather than half a line.
        let (buf, start, cut) = read_tail_capped(&path, 3).unwrap();
        assert!(cut);
        assert!(buf[start..].is_empty());
        // A window that starts exactly on a line boundary keeps that line at start == 0
        // (the off-by-one the first version had: it dropped it).
        let (buf, start, cut) = read_tail_capped(&path, 6).unwrap();
        assert!(cut);
        assert_eq!(start, 0);
        assert_eq!(&buf[start..], b"third\n");
        let (buf, start, cut) = read_tail_capped(&path, 13).unwrap();
        assert!(cut);
        assert_eq!(start, 0);
        assert_eq!(&buf[start..], b"second\nthird\n");
        // A last line with no trailing newline survives a cut too.
        let open_ended = dir.join("g.log");
        std::fs::write(&open_ended, "a\nb\nc").unwrap();
        let (buf, start, cut) = read_tail_capped(&open_ended, 3).unwrap();
        assert!(cut);
        assert_eq!(start, 0);
        assert_eq!(&buf[start..], b"b\nc");
        // Exactly at the file length is not a cut.
        let len = std::fs::metadata(&path).unwrap().len();
        let (_, start, cut) = read_tail_capped(&path, len).unwrap();
        assert_eq!(start, 0);
        assert!(!cut);

        // Empty file returns empty slice with truncated == false (even at cap == 0).
        let empty = dir.join("empty.log");
        std::fs::write(&empty, "").unwrap();
        let (buf, start, cut) = read_tail_capped(&empty, 0).unwrap();
        assert_eq!((&buf[start..], cut), (b"".as_slice(), false));

        // Non-empty file at cap == 0 returns empty slice with truncated == true.
        let (buf, start, cut) = read_tail_capped(&path, 0).unwrap();
        assert_eq!((&buf[start..], cut), (b"".as_slice(), true));

        // Single line with no newline truncated mid-line yields empty slice.
        let no_nl = dir.join("nonl.log");
        std::fs::write(&no_nl, "abcdefghij").unwrap();
        let (buf, start, cut) = read_tail_capped(&no_nl, 5).unwrap();
        assert!(cut);
        assert!(buf[start..].is_empty());

        // CRLF exact boundary, split between \r and \n, and mid-line truncation.
        let crlf = dir.join("crlf.log");
        std::fs::write(&crlf, "line1\r\nline2\r\nline3\r\n").unwrap();
        // Exact boundary before "line3\r\n" (7 bytes) keeps whole line3.
        let (buf, start, cut) = read_tail_capped(&crlf, 7).unwrap();
        assert!(cut);
        assert_eq!(start, 0);
        assert_eq!(&buf[start..], b"line3\r\n");
        // Landing between \r and \n (cap == 8: "\nline3\r\n") skips stray \n cleanly.
        let (buf, start, cut) = read_tail_capped(&crlf, 8).unwrap();
        assert!(cut);
        assert_eq!(&buf[start..], b"line3\r\n");
        // Mid-line CRLF truncation drops partial line2 and keeps line3.
        let (buf, start, cut) = read_tail_capped(&crlf, 10).unwrap();
        assert!(cut);
        assert_eq!(&buf[start..], b"line3\r\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_limit_is_clamped() {
        assert_eq!(clamp_tail_limit(0), LOG_TAIL_MAX_LINES);
        assert_eq!(clamp_tail_limit(-3), LOG_TAIL_MAX_LINES);
        assert_eq!(clamp_tail_limit(LOG_TAIL_MAX_LINES + 1), LOG_TAIL_MAX_LINES);
        assert_eq!(clamp_tail_limit(7), 7);
    }

    #[test]
    fn keep_last_lines_sizes_the_index_by_the_reply() {
        let b = b"1\n2\n3\n4\n";
        let (start, total) = keep_last_lines(b, 2);
        assert_eq!(total, 4);
        assert_eq!(&b[start..], b"3\n4\n");
        // Exact limit == lines keeps everything from offset 0.
        let (start, total) = keep_last_lines(b, 4);
        assert_eq!((start, total), (0, 4));
        assert_eq!(&b[start..], b"1\n2\n3\n4\n");
        // limit == 1 keeps only the final line.
        let (start, total) = keep_last_lines(b, 1);
        assert_eq!(total, 4);
        assert_eq!(&b[start..], b"4\n");
        // limit == 0 and negative limit return empty tail while preserving total_lines.
        let (start, total) = keep_last_lines(b, 0);
        assert_eq!(total, 4);
        assert!(b[start..].is_empty());
        let (start, total) = keep_last_lines(b, -3);
        assert_eq!(total, 4);
        assert!(b[start..].is_empty());
        // An unterminated last line counts as a line and is kept.
        let b = b"1\n2\n3";
        let (start, total) = keep_last_lines(b, 2);
        assert_eq!(total, 3);
        assert_eq!(&b[start..], b"2\n3");
        let (start, total) = keep_last_lines(b, 1);
        assert_eq!(total, 3);
        assert_eq!(&b[start..], b"3");
        // CRLF lines keep exact CRLF bytes and count accurately.
        let b = b"a\r\nb\r\nc\r\n";
        let (start, total) = keep_last_lines(b, 2);
        assert_eq!(total, 3);
        assert_eq!(&b[start..], b"b\r\nc\r\n");
        // Fewer lines than the limit: untouched from offset 0.
        let b = b"1\n2\n";
        let (start, total) = keep_last_lines(b, 5);
        assert_eq!((start, total), (0, 2));
        assert_eq!(&b[start..], b"1\n2\n");
        // Empty input.
        let (start, total) = keep_last_lines(b"", 3);
        assert_eq!((start, total), (0, 0));
    }

    #[test]
    fn wave30_sigv4_single_parse_returns_value_and_parses_events() {
        let raw = r#"{"events":[
            {"timestamp": 300, "logStreamName": "s3", "message": "third\n\n"},
            {"timestamp": 100, "logStreamName": "s1", "message": "first"},
            {"timestamp": 200, "logStreamName": "s2", "message": "second\n"},
            "ignored-non-object"
        ]}"#;
        let parsed = validate_cloudwatch_sigv4_payload(raw, "/tv/app", "ap-south-1")
            .expect("valid CloudWatch JSON must return parsed Value");
        assert!(parsed.is_object());
        let events = parse_cloudwatch_events_value(parsed, 2);
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            json!({"ts_ms": 200, "stream": "s2", "message": "second"})
        );
        assert_eq!(
            events[1],
            json!({"ts_ms": 300, "stream": "s3", "message": "third"})
        );

        // Object with omitted `events` key validates and yields empty event list.
        let empty_obj = validate_cloudwatch_sigv4_payload("{}", "/tv/app", "ap-south-1")
            .expect("empty JSON object is valid");
        assert!(parse_cloudwatch_events_value(empty_obj, 10).is_empty());
    }

    #[test]
    fn read_whole_capped_refuses_a_file_over_the_cap() {
        let dir = std::env::temp_dir().join(format!("tv-mcp-whole-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.json");
        std::fs::write(&path, "abcdef").unwrap();
        assert_eq!(
            read_whole_capped(&path, 6).unwrap().as_deref(),
            Some("abcdef")
        );
        assert_eq!(read_whole_capped(&path, 5).unwrap(), None);
        assert!(read_whole_capped(&dir.join("missing"), 5).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_log_tail_returns_the_last_lines_of_a_long_file() {
        let base = std::env::temp_dir().join(format!("tv-mcp-long-{}", std::process::id()));
        let logs = base.join("data").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let body: String = (0..10).map(|i| format!("line{i}\n")).collect();
        std::fs::write(logs.join("app.2026-09-27.log"), body).unwrap();
        let ctx = Ctx {
            repo_root: base.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        let out = tool_app_log_tail(&ctx, 3, Some("2026-09-27"));
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["lines"], json!(["line7", "line8", "line9"]));
        assert_eq!(out["total_lines"], json!(10));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn read_body_capped_refuses_a_reply_over_the_cap() {
        let (b, over) = read_body_capped(&b"abcdef"[..], 6).unwrap();
        assert_eq!((b.as_slice(), over), (b"abcdef".as_slice(), false));
        let (b, over) = read_body_capped(&b"abcdefg"[..], 6).unwrap();
        assert!(over);
        assert_eq!(b.len(), 6);
    }

    #[test]
    fn questdb_sql_refuses_a_destructive_query_before_connecting() {
        // The gate runs before any endpoint is resolved or any client is
        // built, so a refused query comes back as the read-only refusal —
        // never a connection error — whatever the environment points at.
        let cfg = config::EndpointsConfig::default();
        let ctx = Ctx {
            repo_root: std::env::temp_dir(),
            cfg,
        };
        for q in [
            "drop table ticks",
            "truncate table ticks",
            "select 1; drop table ticks",
        ] {
            let out = tool_questdb_sql(&ctx, q);
            assert_eq!(out["ok"], json!(false), "{q}");
            assert_eq!(out["error"], json!(QUESTDB_READ_ONLY_REFUSAL), "{q}");
        }
    }

    /// 2026-07-18 review LOW-1: an errors.jsonl file containing an
    /// invalid-UTF-8 line must be LOSSY-decoded, never silently dropped
    /// whole — the valid JSON lines on either side of the binary line
    /// must both survive (the binary line itself fails the per-line
    /// JSON parse and is skipped by the existing per-line semantics).
    #[test]
    fn tail_errors_lossy_decodes_invalid_utf8_errors_file() {
        let base = std::env::temp_dir().join(format!("tv-mcp-lossy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let machine = base.join("data").join("logs").join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(b"{\"code\":\"AAA-01\",\"message\":\"first\"}\n");
        bytes.extend_from_slice(&[0xff, 0xfe, 0x80]); // invalid UTF-8 line
        bytes.extend_from_slice(b"\n{\"code\":\"BBB-02\",\"message\":\"second\"}\n");
        std::fs::write(machine.join("errors.jsonl.2026-07-18-05"), &bytes).unwrap();
        let ctx = Ctx {
            repo_root: base.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        let out = tool_tail_errors(&ctx, 10, None);
        let events = out["events"].as_array().unwrap();
        let codes: Vec<&str> = events.iter().filter_map(|e| e["code"].as_str()).collect();
        assert!(
            codes.contains(&"AAA-01"),
            "valid line BEFORE the binary line must survive lossy decode: {out}"
        );
        assert!(
            codes.contains(&"BBB-02"),
            "valid line AFTER the binary line must survive lossy decode: {out}"
        );
        assert_eq!(
            events.len(),
            2,
            "exactly the two valid events (binary line skipped per-line): {out}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn api_path_is_allowed_only_for_the_app_read_routes() {
        for ok in [
            "/health",
            "/health?x=1",
            "/api/stats",
            "/api/quote/13",
            "/api/debug/logs/summary",
            "/api/debug/cas",
            "/api/debug/cas?security_id=1333&kind=stock_cas&limit=10",
            "/api/debug/spill/status",
            "/api/debug/speed-health",
            "/chain",
            "/chain?symbol=NIFTY",
            "/chain/NIFTY",
            "/chain/BANKNIFTY?expiry=20261229",
            "/flow",
            "/flow?sort=oi",
            "/flow/NIFTY-29Dec2026-24000-CE",
            "/premarket",
            "/premarket?date=2026-12-25",
        ] {
            assert!(api_path_is_allowed(ok), "{ok}");
        }
        for bad in [
            "/",
            "/exec?query=SELECT 1",
            "/exec",
            "/imp",
            "/healthz",
            "/chainz",
            "/flower",
            "/premarketz",
            "/premarket/extra",
            "/api",
            "/api/../exec",
            "/api/%2e%2e/exec",
            "//127.0.0.1:9000/exec",
            "/api/x@127.0.0.1:9000/x",
            "/api/x\\y",
            "/health#/exec",
            "/api/http://127.0.0.1:9000/exec",
            "/api/x y",
            "/api/x\ny",
            "/api/x\ty",
        ] {
            assert!(!api_path_is_allowed(bad), "{bad:?}");
        }
    }

    #[test]
    fn same_origin_folds_loopback_spellings_and_default_ports() {
        assert!(same_origin(
            "http://127.0.0.1:9000",
            "http://localhost:9000"
        ));
        assert!(same_origin("http://127.0.0.1:9000/", "http://[::1]:9000"));
        assert!(same_origin(
            "http://0.0.0.0:9000",
            "http://127.0.0.1:9000/exec"
        ));
        assert!(same_origin("http://host", "http://host:80"));
        assert!(same_origin("https://host", "https://host:443"));
        assert!(same_origin(
            "http://user@127.0.0.1:9000",
            "http://127.0.0.1:9000"
        ));
        assert!(!same_origin(
            "http://127.0.0.1:3001",
            "http://127.0.0.1:9000"
        ));
        assert!(!same_origin(
            "http://127.0.0.1:9000",
            "https://127.0.0.1:9000"
        ));
        assert!(!same_origin("http://a:9000", "http://b:9000"));
        // Unparseable fails closed (reads as the same address).
        assert!(same_origin("not a url", "http://127.0.0.1:9000"));
        assert!(same_origin(
            "http://127.0.0.1:notaport",
            "http://127.0.0.1:9000"
        ));
    }

    #[test]
    fn tickvault_api_refuses_a_caller_base_url_before_any_network() {
        let ctx = Ctx {
            repo_root: std::path::PathBuf::from("/nonexistent"),
            cfg: config::EndpointsConfig::default(),
        };
        let out = tool_tickvault_api(&ctx, "/health", Some("http://127.0.0.1:9000"));
        assert_eq!(out["ok"], false);
        assert_eq!(out["error"], API_BASE_OVERRIDE_REFUSAL);
    }
}

// ---------------------------------------------------------------------------
// Failure arms of the file and HTTP tools that the parity tests above do not
// reach: a log path that cannot be read, a summary past the read ceiling, and
// the two CloudWatch readers' refusals. Every case asserts the tool answers
// `ok:false` / `error` instead of panicking, and that no credential travels.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod failure_arm_tests {
    use super::*;
    use crate::config::MapEnv;

    /// A throwaway repo root with `data/logs/` (and `data/logs/machine/`).
    fn scratch_root(tag: &str) -> (PathBuf, Ctx) {
        let base = std::env::temp_dir().join(format!(
            "tv-mcp-arm-{tag}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(base.join("data").join("logs").join("machine")).unwrap();
        let ctx = Ctx {
            repo_root: base.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        (base, ctx)
    }

    fn map_env(pairs: &[(&str, &str)]) -> MapEnv {
        MapEnv(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn summary_snapshot_refuses_a_file_past_the_read_ceiling() {
        let (base, ctx) = scratch_root("summary-big");
        let path = ctx.machine_logs_dir().join(SUMMARY_FILENAME);
        // Sparse: one byte past the ceiling, no disk spent.
        std::fs::File::create(&path)
            .unwrap()
            .set_len(LOG_READ_MAX_BYTES + 1)
            .unwrap();
        let out = tool_summary_snapshot(&ctx);
        assert_eq!(out["exists"], json!(true));
        assert_eq!(out["markdown"], json!(""));
        assert!(
            out["error"].as_str().unwrap_or("").contains("read ceiling"),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn summary_snapshot_reports_an_unreadable_path_as_an_error() {
        let (base, ctx) = scratch_root("summary-dir");
        std::fs::create_dir_all(ctx.machine_logs_dir().join(SUMMARY_FILENAME)).unwrap();
        let out = tool_summary_snapshot(&ctx);
        assert_eq!(out["exists"], json!(true));
        assert!(
            out["error"].as_str().is_some_and(|e| !e.is_empty()),
            "{out}"
        );
        assert_eq!(out["markdown"], json!(""));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn summary_snapshot_falls_back_to_the_legacy_top_level_file() {
        let (base, ctx) = scratch_root("summary-legacy");
        std::fs::remove_dir_all(base.join("data").join("logs").join("machine")).unwrap();
        std::fs::write(ctx.logs_dir().join(SUMMARY_FILENAME), "# ok\nline\n").unwrap();
        let out = tool_summary_snapshot(&ctx);
        assert_eq!(out["markdown"], json!("# ok\nline\n"));
        assert_eq!(out["line_count"], json!(2));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn triage_log_tail_reports_an_unreadable_path_as_an_error() {
        let (base, ctx) = scratch_root("triage-dir");
        std::fs::create_dir_all(ctx.logs_dir().join(AUTO_FIX_LOG)).unwrap();
        let out = tool_triage_log_tail(&ctx, 5);
        assert_eq!(out["exists"], json!(true));
        assert_eq!(out["lines"], json!([]));
        assert!(
            out["error"].as_str().is_some_and(|e| !e.is_empty()),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn app_log_tail_reports_an_unreadable_path_as_an_error() {
        let (base, ctx) = scratch_root("applog-dir");
        std::fs::create_dir_all(ctx.logs_dir().join("app.2026-10-30.log")).unwrap();
        let out = tool_app_log_tail(&ctx, 5, Some("2026-10-30"));
        assert_eq!(out["ok"], json!(false), "{out}");
        assert!(out["error"].as_str().is_some_and(|e| !e.is_empty()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn app_log_tail_refuses_a_path_shaped_date_and_a_missing_file() {
        let (base, ctx) = scratch_root("applog-date");
        let out = tool_app_log_tail(&ctx, 5, Some("x/../../etc/passwd"));
        assert_eq!(out["ok"], json!(false));
        assert!(
            out["error"]
                .as_str()
                .unwrap_or("")
                .starts_with("date must be YYYY-MM-DD")
        );
        let out = tool_app_log_tail(&ctx, 5, Some("2026-01-01"));
        assert_eq!(out["ok"], json!(false));
        assert!(
            out["error"]
                .as_str()
                .unwrap_or("")
                .starts_with("log file not found")
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn app_log_tail_keeps_only_whole_lines_of_a_file_past_the_ceiling() {
        use std::io::{Seek, SeekFrom, Write};
        let (base, ctx) = scratch_root("applog-big");
        let path = ctx.logs_dir().join("app.2026-10-30.log");
        let mut file = std::fs::File::create(&path).unwrap();
        // A sparse head of NULs (no newline) then two real lines at the end:
        // the cut lands inside the head, so only the two lines come back.
        file.seek(SeekFrom::Start(LOG_READ_MAX_BYTES + 10)).unwrap();
        file.write_all(b"\ntail-one\ntail-two\n").unwrap();
        drop(file);
        let out = tool_app_log_tail(&ctx, 5, Some("2026-10-30"));
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["truncated"], json!(true));
        let lines = out["lines"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            lines,
            vec![json!("tail-one"), json!("tail-two")],
            "only both complete tail lines survive, without the partial NUL prefix: {out}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cloudwatch_sigv4_refuses_an_invalid_region_before_any_request() {
        let env = map_env(&[
            ("AWS_REGION", "AP_SOUTH_1"),
            ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE"),
            ("AWS_SECRET_ACCESS_KEY", "never-sent-secret"),
        ]);
        let out = cloudwatch_via_sigv4(&env, 5, Some("ERROR"), 10);
        assert_eq!(out["ok"], json!(false));
        assert_eq!(out["source"], json!("cloudwatch_sigv4"));
        assert_eq!(out["log_group"], json!("/tickvault/prod/app"));
        assert!(
            out["error"]
                .as_str()
                .unwrap_or("")
                .starts_with("invalid AWS region")
        );
        assert!(!out.to_string().contains("never-sent-secret"));
    }

    #[test]
    fn cloudwatch_region_falls_back_through_the_default_region() {
        assert_eq!(aws_region(&map_env(&[])), "ap-south-1");
        assert_eq!(
            aws_region(&map_env(&[("AWS_DEFAULT_REGION", "us-east-1")])),
            "us-east-1"
        );
        assert_eq!(
            aws_region(&map_env(&[
                ("AWS_REGION", "eu-west-1"),
                ("AWS_DEFAULT_REGION", "us-east-1")
            ])),
            "eu-west-1"
        );
        assert_eq!(
            cloudwatch_log_group(&map_env(&[("TICKVAULT_CLOUDWATCH_LOG_GROUP", "/g")])),
            "/g"
        );
        let (key, secret, token) = aws_credentials(&map_env(&[("AWS_SESSION_TOKEN", "")]));
        assert_eq!((key.as_str(), secret.as_str(), token), ("", "", None));
    }

    #[test]
    fn cloudwatch_portal_refuses_plaintext_http() {
        let env = map_env(&[
            ("TICKVAULT_PORTAL_URL", "http://portal.example/"),
            ("TICKVAULT_PORTAL_TOKEN", "never-sent-token"),
        ]);
        let out = cloudwatch_via_portal(&env, None, 10);
        assert_eq!(out["ok"], json!(false));
        assert_eq!(out["source"], json!("portal"));
        assert_eq!(out["portal_url"], json!("http://portal.example"));
        assert!(
            out["error"]
                .as_str()
                .unwrap_or("")
                .contains("must use https://")
        );
        assert!(!out.to_string().contains("never-sent-token"));
    }

    #[test]
    fn cloudwatch_portal_reports_an_unreachable_host_without_the_token() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let url = format!("https://127.0.0.1:{port}/logs");
        let env = map_env(&[
            ("TICKVAULT_PORTAL_URL", url.as_str()),
            ("TICKVAULT_PORTAL_TOKEN", "never-sent-token"),
        ]);
        let out = cloudwatch_via_portal(&env, Some("ERROR"), 10);
        assert_eq!(out["ok"], json!(false), "{out}");
        assert_eq!(out["source"], json!("portal"));
        assert!(
            out["error"]
                .as_str()
                .unwrap_or("")
                .starts_with("portal logs call failed"),
            "{out}"
        );
        assert!(!out.to_string().contains("never-sent-token"));
    }

    #[test]
    fn legacy_truthy_matches_the_reference_truthiness() {
        assert!(!legacy_truthy(&Value::Null));
        assert!(!legacy_truthy(&json!(false)));
        assert!(legacy_truthy(&json!(true)));
        assert!(!legacy_truthy(&json!(0)));
        assert!(legacy_truthy(&json!(1.5)));
        assert!(!legacy_truthy(&json!("")));
        assert!(legacy_truthy(&json!("x")));
        assert!(!legacy_truthy(&json!([])));
        assert!(legacy_truthy(&json!([0])));
        assert!(!legacy_truthy(&json!({})));
        assert!(legacy_truthy(&json!({"a": 1})));
    }

    #[test]
    fn decode_capped_reply_covers_ok_cap_and_error() {
        let ok: Result<(Vec<u8>, bool), &str> = Ok((b"hello".to_vec(), false));
        assert_eq!(decode_capped_reply(ok, "cloudwatch").unwrap(), "hello");

        let over: Result<(Vec<u8>, bool), &str> = Ok((b"truncated".to_vec(), true));
        let over_err = decode_capped_reply(over, "portal logs").unwrap_err();
        assert!(over_err.contains("HTTP_REPLY_MAX_BYTES"));

        let err: Result<(Vec<u8>, bool), &str> = Err("io timeout");
        let io_err = decode_capped_reply(err, "cloudwatch").unwrap_err();
        assert!(io_err.contains("io timeout"));
    }

    #[cfg(unix)]
    #[test]
    fn grep_walk_skips_symlinks_and_oversized_files() {
        let base = std::env::temp_dir().join(format!("tv-mcp-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = base.join("secret.txt");
        std::fs::write(&outside, "SECRET_SYMLINK_NEEDLE\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link.txt")).unwrap();
        std::fs::write(root.join("big.txt"), vec![b'a'; 2_000_005]).unwrap();
        std::fs::write(root.join("ok.txt"), "OK_REGULAR_NEEDLE\n").unwrap();

        let ctx = Ctx {
            repo_root: root,
            cfg: config::EndpointsConfig::default(),
        };
        let sym_out = tool_grep_codebase(&ctx, "SECRET_SYMLINK_NEEDLE", None, None).unwrap();
        assert_eq!(sym_out["ok"], json!(true));
        assert_eq!(sym_out["match_count"], json!(0));

        let ok_out = tool_grep_codebase(&ctx, "OK_REGULAR_NEEDLE", None, None).unwrap();
        assert_eq!(ok_out["ok"], json!(true));
        assert_eq!(ok_out["match_count"], json!(1));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_wave25_mcp_bounds_empty_code_and_portal_token_trim() {
        let base = std::env::temp_dir().join(format!("tv-mcp-w25-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ctx = Ctx {
            repo_root: base.clone(),
            cfg: config::EndpointsConfig::default(),
        };

        // 1) Empty / whitespace code in tool_find_runbook_for_code fails closed.
        let empty_out = tool_find_runbook_for_code(&ctx, "   ");
        assert_eq!(empty_out["matches"], json!([]));
        assert!(empty_out["error"].as_str().unwrap_or("").contains("empty"));

        // 2) rglob_md respects MAX_RUNBOOK_DEPTH so deeply nested trees cannot recurse endlessly.
        let mut deep = base.clone();
        for i in 0..=MAX_RUNBOOK_DEPTH {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("too_deep.md"), "# deep\n").unwrap();
        std::fs::write(base.join("d0").join("ok.md"), "# ok\n").unwrap();
        let mut found = Vec::new();
        rglob_md(&base, &mut found);
        assert_eq!(found.len(), 1);
        assert!(found[0].ends_with("ok.md"));

        // 3) portal_token trims trailing newline / whitespace.
        let mut env_map = std::collections::BTreeMap::new();
        env_map.insert(
            "TICKVAULT_PORTAL_TOKEN".to_string(),
            "  secret-token\r\n".to_string(),
        );
        let env = config::MapEnv(env_map);
        assert_eq!(portal_token(&env), "secret-token");

        // 4) resolve_app_log_file falls back to UTC-dated hourly & direct logs between 00:00-05:30 IST.
        let log_dir = base.join("logs");
        let machine_dir = log_dir.join("machine");
        std::fs::create_dir_all(&machine_dir).unwrap();
        let utc_direct = log_dir.join("app.2026-12-12.log");
        std::fs::write(&utc_direct, "utc direct\n").unwrap();
        assert_eq!(
            resolve_app_log_file(&log_dir, "2026-12-13", "2026-12-12", true),
            Some(utc_direct.clone())
        );
        // Explicit caller-pinned date must NOT silently fall back to UTC date.
        assert_eq!(
            resolve_app_log_file(&log_dir, "2026-12-13", "2026-12-12", false),
            None
        );
        // UTC hourly file takes precedence over UTC direct file during 00:00-05:30 IST.
        let utc_hourly = machine_dir.join("app.2026-12-12-22");
        std::fs::write(&utc_hourly, "utc hourly\n").unwrap();
        assert_eq!(
            resolve_app_log_file(&log_dir, "2026-12-13", "2026-12-12", true),
            Some(utc_hourly)
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_wave26_mcp_hardening_bounds_redaction_and_single_file_grep() {
        let base = std::env::temp_dir().join(format!("tv-mcp-w26-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // 1) Strict errors.jsonl filename matching rejects temp/backup noise.
        assert!(is_errors_jsonl_filename("errors.jsonl"));
        assert!(is_errors_jsonl_filename("errors.jsonl.2026-12-13-09"));
        assert!(!is_errors_jsonl_filename("errors.jsonl.tmp"));
        assert!(!is_errors_jsonl_filename("errors.jsonl.2026-12-13-09.bak"));
        assert!(!is_errors_jsonl_filename("errors.jsonl.bad"));

        // 2) redact_url_userinfo strips user:pass@ while leaving clean URLs intact.
        assert_eq!(
            redact_url_userinfo("https://alice:s3cr3t@portal.example.com/api?k=1"),
            "https://***@portal.example.com/api?k=1"
        );
        assert_eq!(
            redact_url_userinfo("http://127.0.0.1:3001/health"),
            "http://127.0.0.1:3001/health"
        );
        assert_eq!(redact_url_userinfo("no-scheme"), "no-scheme");

        // 3) cloudwatch_via_portal redacts userinfo and clamps negative/huge limits.
        let mut env_map = std::collections::BTreeMap::new();
        env_map.insert(
            "TICKVAULT_PORTAL_URL".to_string(),
            "http://user:pw@example.com/portal".to_string(),
        );
        let env = config::MapEnv(env_map);
        let portal_out = cloudwatch_via_portal(&env, None, -50);
        assert_eq!(portal_out["ok"], json!(false));
        assert_eq!(
            portal_out["portal_url"],
            json!("http://***@example.com/portal")
        );

        // 4) tool_grep_codebase handles single regular file paths AND enforces MAX_GREP_DEPTH.
        let single_file = base.join("single.rs");
        std::fs::write(&single_file, "fn alpha() {}\nfn WAVE26_SINGLE_HIT() {}\n").unwrap();
        let ctx = Ctx {
            repo_root: base.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        let single_out = tool_grep_codebase(&ctx, "WAVE26_SINGLE_HIT", Some("single.rs"), None)
            .expect("single-file grep succeeds");
        assert_eq!(single_out["ok"], json!(true));
        assert_eq!(single_out["match_count"], json!(1));
        assert_eq!(single_out["matches"][0]["file"], json!("single.rs"));
        assert_eq!(single_out["matches"][0]["line"], json!(2));

        let mut deep = base.join("deep");
        for i in 0..=MAX_GREP_DEPTH {
            deep = deep.join(format!("l{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("leaf.txt"), "WAVE26_TOO_DEEP\n").unwrap();
        let deep_out = tool_grep_codebase(&ctx, "WAVE26_TOO_DEEP", Some("deep"), None)
            .expect("deep grep stays bounded");
        assert_eq!(deep_out["match_count"], json!(0));
        assert_eq!(deep_out["truncated"], json!(true));

        // 5) tool_find_runbook_for_code propagates `truncated` and caps preview at 2_000 chars.
        let runbooks = base.join("docs").join("runbooks");
        std::fs::create_dir_all(&runbooks).unwrap();
        let huge_line = format!("CODE-W26 {}", "x".repeat(3_500));
        std::fs::write(runbooks.join("huge.md"), huge_line).unwrap();
        let mut deep_rb = runbooks.clone();
        for i in 0..=MAX_RUNBOOK_DEPTH {
            deep_rb = deep_rb.join(format!("r{i}"));
        }
        std::fs::create_dir_all(&deep_rb).unwrap();
        let rb_out = tool_find_runbook_for_code(&ctx, "CODE-W26");
        assert_eq!(rb_out["match_count"], json!(1));
        assert_eq!(rb_out["truncated"], json!(true));
        assert!(
            rb_out["matches"][0]["preview"]
                .as_str()
                .unwrap()
                .chars()
                .count()
                <= MAX_RUNBOOK_PREVIEW_CHARS
        );

        // 6) unreadable_files is surfaced when an errors.jsonl file cannot be read.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let machine = base.join("data").join("logs").join("machine");
            std::fs::create_dir_all(&machine).unwrap();
            let locked = machine.join("errors.jsonl.2026-12-13-09");
            std::fs::write(&locked, "{\"code\":\"E1\"}\n").unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let tail = tool_tail_errors(&ctx, 10, None);
            let novel = tool_list_novel_signatures(&ctx, 60).unwrap();
            let hist = tool_signature_history(&ctx, &json!("deadbeef"), 10);
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
            // When running as non-root (`antigravity`), mode 0o000 fails open and is surfaced.
            assert_eq!(
                tail["unreadable_files"],
                json!(["errors.jsonl.2026-12-13-09"])
            );
            assert_eq!(
                novel["unreadable_files"],
                json!(["errors.jsonl.2026-12-13-09"])
            );
            assert!(novel["caveat"].is_string());
            assert_eq!(
                hist["unreadable_files"],
                json!(["errors.jsonl.2026-12-13-09"])
            );
        }

        // 7) spawn_bounded_pipe_reader sets cap_hit when a stream exceeds PROC_CAPTURE_MAX_BYTES.
        let oversized = std::io::Cursor::new(vec![b'a'; PROC_CAPTURE_MAX_BYTES + 64]);
        let (buf, cap_hit, done) = spawn_bounded_pipe_reader(Some(oversized));
        let (bytes, finished) = collect_bounded_stream(
            &buf,
            &done,
            std::time::Instant::now() + Duration::from_secs(5),
        );
        assert!(finished);
        assert_eq!(bytes.len(), PROC_CAPTURE_MAX_BYTES);
        assert!(cap_hit.load(std::sync::atomic::Ordering::Relaxed));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_wave27_url_host_normalization_non2xx_and_hourly_probe() {
        // 1) Userinfo authority trick (`127.0.0.1@evil.example`) must extract the real host
        // (`evil.example`), and loopback spellings fold together in `same_origin`.
        let evil = reqwest::Url::parse("http://127.0.0.1@evil.example/api").expect("url");
        assert_eq!(
            normalized_url_host(&evil).as_deref(),
            Some("evil.example"),
            "userinfo authority trick must extract real target host"
        );
        assert!(same_origin(
            "http://127.0.0.1:9000",
            "http://localhost:9000"
        ));
        assert!(same_origin("http://[::1]:9000", "http://localhost:9000"));
        for (ok_url, expected) in [
            ("http://localhost:3001/health", "localhost"),
            ("http://127.0.0.1:9000/exec", "127.0.0.1"),
            ("http://[::1]:3001/health", "::1"),
        ] {
            let parsed = reqwest::Url::parse(ok_url).expect("loopback url");
            assert_eq!(normalized_url_host(&parsed).as_deref(), Some(expected));
        }

        // 2) HTTP 302 redirect on profile-configured local mock server must return ok=false.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 512];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/\r\nContent-Length: 0\r\n\r\n",
                );
            }
        });
        let base = std::env::temp_dir().join(format!("tv_mcp_w27_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let machine = base.join("data").join("logs").join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        let mut local_profile = std::collections::BTreeMap::new();
        local_profile.insert(
            "tickvault_api_url".to_owned(),
            toml::Value::String(format!("http://{addr}")),
        );
        let mut profiles = std::collections::BTreeMap::new();
        profiles.insert("local".to_owned(), local_profile);
        let ctx = Ctx {
            repo_root: base.clone(),
            cfg: config::EndpointsConfig {
                active: "local".to_owned(),
                profiles,
            },
        };
        let api_res = tool_tickvault_api(&ctx, "/health", None);
        assert_eq!(api_res["ok"], json!(false), "302 must not be ok=true");
        assert!(
            api_res["error"]
                .as_str()
                .is_some_and(|s| s.contains("HTTP Error 302")),
            "expected HTTP Error 302, got {api_res}"
        );
        let _ = server.join();

        // 3) O(48) direct UTC hourly error-log probe finds current UTC hour file.
        let now_suffix = chrono::Utc::now().format("%Y-%m-%d-%H").to_string();
        let hourly = machine.join(format!("errors.jsonl.{now_suffix}"));
        std::fs::write(
            &hourly,
            "{\"timestamp\":\"2026-12-13T10:00:00Z\",\"level\":\"ERROR\",\"code\":\"W27-PROBE\",\"message\":\"hit\"}\n",
        )
        .unwrap();
        let tail = tool_tail_errors(&ctx, 5, Some("W27-PROBE"));
        assert_eq!(tail["count"], json!(1));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_wave27_sigv4_shape_docker_truncation_bare_errors_and_raw_redaction() {
        // 1) CloudWatch SigV4 payload shape + invalid JSON validation.
        assert!(validate_cloudwatch_sigv4_payload(r#"{"events":[]}"#, "/tv", "ap-south-1").is_ok());
        assert!(validate_cloudwatch_sigv4_payload(r#"{}"#, "/tv", "ap-south-1").is_ok());
        let bad_shape =
            validate_cloudwatch_sigv4_payload(r#"{"events":"not-an-array"}"#, "/tv", "ap-south-1")
                .expect_err("non-array events must fail");
        assert_eq!(bad_shape["ok"], json!(false));
        assert!(
            bad_shape["error"]
                .as_str()
                .is_some_and(|s| s.contains("unexpected JSON shape"))
        );
        let bad_root = validate_cloudwatch_sigv4_payload(r#"[1,2,3]"#, "/tv", "ap-south-1")
            .expect_err("non-object root must fail");
        assert_eq!(bad_root["ok"], json!(false));
        let bad_json = validate_cloudwatch_sigv4_payload("<html>502</html>", "/tv", "ap-south-1")
            .expect_err("invalid JSON must fail");
        assert_eq!(bad_json["ok"], json!(false));
        assert!(
            bad_json["error"]
                .as_str()
                .is_some_and(|s| s.contains("invalid JSON"))
        );

        // 2) Docker status formatting + truncation surfacing + stderr attachment.
        let nonzero = format_docker_status_reply(&ProcResult {
            code: 2,
            stdout: String::new(),
            stderr: "daemon down".to_owned(),
            truncated: true,
        });
        assert_eq!(nonzero["ok"], json!(false));
        assert_eq!(nonzero["exit_code"], json!(2));
        assert_eq!(nonzero["truncated"], json!(true));

        let ok_reply = format_docker_status_reply(&ProcResult {
            code: 0,
            stdout: "\n{\"Name\":\"questdb\"}\nnot-json\n".to_owned(),
            stderr: String::new(),
            truncated: false,
        });
        assert_eq!(ok_reply["ok"], json!(true));
        assert_eq!(ok_reply["count"], json!(1));
        assert!(ok_reply.get("stderr").is_none());

        let trunc_reply = format_docker_status_reply(&ProcResult {
            code: 0,
            stdout: "{\"Name\":\"questdb\"}\n".to_owned(),
            stderr: "output capped".to_owned(),
            truncated: true,
        });
        assert_eq!(trunc_reply["ok"], json!(false));
        assert_eq!(trunc_reply["truncated"], json!(true));
        assert_eq!(trunc_reply["stderr"], json!("output capped"));

        // 3) Malformed URL fallback in redact_url_userinfo strips user:pass@.
        assert_eq!(
            redact_url_userinfo("http://u:secret@bad host/path"),
            "http://***@bad host/path"
        );
        assert_eq!(redact_url_userinfo("not-a-url"), "not-a-url");
        assert_eq!(
            redact_url_userinfo("http://bad host/no-at"),
            "http://bad host/no-at"
        );

        // 4) Bare machine/errors.jsonl fallback discovered by iter_errors_jsonl_files.
        let base = std::env::temp_dir().join(format!("tv_mcp_bare_w27_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let machine = base.join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        let bare = machine.join("errors.jsonl");
        std::fs::write(&bare, "{}\n").unwrap();
        let found = iter_errors_jsonl_files(&machine);
        assert!(
            found.iter().any(|(_, p)| p == &bare),
            "bare errors.jsonl must be discovered"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_wave28_loopback_ipv4_mapped_and_trailing_dot_and_grep_skip_root() {
        assert!(is_loopback_host("localhost."));
        assert!(!is_loopback_host("localhost.."));
        assert!(is_loopback_host("::ffff:127.0.0.1"));
        assert!(is_loopback_host("::ffff:0.0.0.0"));
        assert!(!is_loopback_host("example.com."));
        assert!(!is_loopback_host("::ffff:8.8.8.8"));
        assert!(same_origin(
            "http://[::ffff:127.0.0.1]:9000",
            "http://127.0.0.1:9000"
        ));
        assert!(same_origin(
            "http://localhost.:9000",
            "http://127.0.0.1:9000"
        ));
        assert!(same_origin(
            "http://foo.localhost:9000",
            "http://127.0.0.1:9000"
        ));

        // Direct grep against a GREP_SKIP_DIRS root (e.g., `data`) returns 0 matches.
        let base = std::env::temp_dir().join(format!("tv_mcp_skip_w28_{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        let data_dir = base.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(data_dir.join("secret.txt"), "SENSITIVE_NEEDLE\n").unwrap();
        let mut ctx = config::Ctx::from_process_env();
        ctx.repo_root = base.clone();
        let res = tool_grep_codebase(&ctx, "SENSITIVE_NEEDLE", Some("data"), None).unwrap();
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["match_count"], json!(0));
        drop(std::fs::remove_dir_all(&base));
    }

    #[test]
    fn test_wave29_grep_walk_and_rglob_cap_non_matching_entries() {
        let base = std::env::temp_dir().join(format!("tv_mcp_entries_w29_{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        std::fs::create_dir_all(&base).unwrap();
        for i in 0..200usize {
            std::fs::write(base.join(format!("nonmatch_{i:03}.txt")), "hello\n").unwrap();
        }

        // 1) grep_walk increments entries_visited BEFORE file_glob/metadata/size
        //    filtering so 200 non-matching files hit a 50-entry cap and set truncated=true.
        let regex = regex::Regex::new("hello").unwrap();
        let mut budget = GrepBudget::with_max_entries(50);
        let mut matches = Vec::new();
        grep_walk(
            &base,
            &base,
            &regex,
            Some("*.rs"),
            200,
            0,
            &mut budget,
            &mut matches,
        )
        .unwrap();
        assert!(
            budget.truncated,
            "grep_walk must set truncated=true when non-matching entries exceed max_entries"
        );
        assert_eq!(budget.entries_visited, 50);
        assert_eq!(
            budget.files_visited, 0,
            "non-matching files must not be opened"
        );
        assert!(matches.is_empty());

        // 2) rglob_md_bounded likewise caps non-.md directory floods.
        let mut md_found = Vec::new();
        let mut md_entries_visited = 0usize;
        let md_truncated = rglob_md_bounded(&base, &mut md_found, 0, &mut md_entries_visited, 50);
        assert!(
            md_truncated,
            "rglob_md_bounded must report truncated=true on non-.md entry flood"
        );
        assert_eq!(md_entries_visited, 50);
        assert!(md_found.is_empty());

        drop(std::fs::remove_dir_all(&base));
    }

    #[test]
    fn test_wave29_app_log_tail_spans_preceding_hour_and_desc_mentions_ist() {
        let base =
            std::env::temp_dir().join(format!("tv_mcp_hour_roll_w29_{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        let machine = base.join("data").join("logs").join("machine");
        std::fs::create_dir_all(&machine).unwrap();

        let hour09_body: String = (0..50).map(|i| format!("h09-line{i:02}\n")).collect();
        std::fs::write(machine.join("app.2026-12-14-09"), hour09_body).unwrap();
        std::fs::write(
            machine.join("app.2026-12-14-10"),
            "h10-line00\nh10-line01\n",
        )
        .unwrap();

        let ctx = Ctx {
            repo_root: base.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        let out = tool_app_log_tail(&ctx, 20, Some("2026-12-14"));
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["returned"], json!(20));
        assert_eq!(out["total_lines"], json!(52));
        assert_eq!(out["truncated"], json!(false));
        assert!(
            out["path"]
                .as_str()
                .unwrap_or("")
                .ends_with("app.2026-12-14-10"),
            "primary path should remain newest hour file: {out}"
        );

        let mut expected: Vec<Value> = (32..50).map(|i| json!(format!("h09-line{i:02}"))).collect();
        expected.push(json!("h10-line00"));
        expected.push(json!("h10-line01"));
        assert_eq!(out["lines"], Value::Array(expected));

        assert!(DESC_APP_LOG.contains("defaults to today IST"));
        assert!(!DESC_APP_LOG.contains("defaults to today UTC"));

        // Hostile-review R3-MEDIUM-2: midnight UTC rollover (hour 00 -> prev_day-23).
        std::fs::write(
            machine.join("app.2026-12-14-23"),
            "prev23-a\nprev23-b\nprev23-c\n",
        )
        .unwrap();
        std::fs::write(machine.join("app.2026-12-15-00"), "mid00-a\n").unwrap();
        let midnight = tool_app_log_tail(&ctx, 4, Some("2026-12-15"));
        assert_eq!(midnight["ok"], json!(true), "{midnight}");
        assert_eq!(midnight["returned"], json!(4));
        assert_eq!(midnight["truncated"], json!(false));
        assert_eq!(
            midnight["lines"],
            json!(["prev23-a", "prev23-b", "prev23-c", "mid00-a"])
        );

        drop(std::fs::remove_dir_all(&base));
    }

    fn fresh_temp_ctx(tag: &str) -> (PathBuf, Ctx) {
        let base = std::env::temp_dir().join(format!(
            "tv_mcp_{tag}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let ctx = Ctx {
            repo_root: base.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        (base, ctx)
    }

    #[test]
    fn test_wave31_cloudwatch_pagination_empty_page1_rolling_buffer_and_truncation() {
        // 1) Page 1 has 0 matching events + nextToken (e.g., >1 MiB non-matching logs),
        //    page 2 returns matches + nextToken, page 3 returns newer + older matches.
        let mut seen_tokens: Vec<Option<String>> = Vec::new();
        let mut call = 0usize;
        let (events, truncated) = paginate_cloudwatch_pages(2, |tok| {
            seen_tokens.push(tok.map(str::to_string));
            call += 1;
            match call {
                1 => Ok(json!({"events": [], "nextToken": "tok-2"})),
                2 => Ok(json!({
                    "events": [
                        {"timestamp": 100, "logStreamName": "s", "message": "old"},
                        {"timestamp": 300, "logStreamName": "s", "message": "mid"}
                    ],
                    "nextToken": "tok-3"
                })),
                3 => Ok(json!({
                    "events": [
                        {"timestamp": 200, "logStreamName": "s", "message": "older"},
                        {"timestamp": 400, "logStreamName": "s", "message": "newest"}
                    ]
                })),
                _ => unreachable!("pagination must stop when nextToken is absent"),
            }
        })
        .unwrap();
        assert_eq!(
            seen_tokens,
            vec![None, Some("tok-2".to_string()), Some("tok-3".to_string())]
        );
        assert!(!truncated);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["message"], json!("mid"));
        assert_eq!(events[1]["message"], json!("newest"));

        // 2) Bounded cap at MAX_CW_PAGES = 10 surfaces truncated = true.
        let mut pages = 0usize;
        let (capped_events, capped_truncated) = paginate_cloudwatch_pages(3, |_| {
            pages += 1;
            Ok(json!({
                "events": [{"timestamp": (pages * 10) as i64, "logStreamName": "s", "message": format!("p{pages}")}],
                "nextToken": format!("tok-{}", pages + 1)
            }))
        })
        .unwrap();
        assert_eq!(pages, MAX_CW_PAGES);
        assert!(capped_truncated);
        assert_eq!(capped_events.len(), 3);
        assert_eq!(capped_events[0]["message"], json!("p8"));
        assert_eq!(capped_events[2]["message"], json!("p10"));

        // 3) Error on page 2 propagates immediately.
        let err = paginate_cloudwatch_pages(5, |tok| {
            if tok.is_none() {
                Ok(json!({"events": [], "nextToken": "tok-err"}))
            } else {
                Err(json!({"ok": false, "error": "boom"}))
            }
        })
        .unwrap_err();
        assert_eq!(err["ok"], json!(false));
        assert_eq!(err["error"], json!("boom"));
    }

    #[test]
    fn test_wave33_cloudwatch_repeated_token_breaks_and_scrub_aws_credentials() {
        let mut calls = 0usize;
        let (events, truncated) = paginate_cloudwatch_pages(5, |_| {
            calls += 1;
            Ok(json!({
                "events": [{"timestamp": calls as i64 * 10, "logStreamName": "s", "message": "m"}],
                "nextToken": "same-tok"
            }))
        })
        .unwrap();
        assert_eq!(calls, 2, "must break immediately on repeated nextToken");
        assert!(truncated);
        assert_eq!(events.len(), 2);

        let fake_ak = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
        let fake_asia = ["ASIA", "IOSFODNN7EXAMPLE"].concat();
        let raw = format!(
            "Authorization: AWS4-HMAC-SHA256 Credential={fake_ak}/20261220/ap-south-1/logs/aws4_request, Signature=deadbeef0123456789 X-Amz-Security-Token=FwoGZXIvYXdzE Secret {fake_asia} Bearer tok_secret_12345678"
        );
        let scrubbed = scrub_aws_credentials(&raw);
        assert!(!scrubbed.contains(&fake_ak), "{scrubbed}");
        assert!(!scrubbed.contains(&fake_asia), "{scrubbed}");
        assert!(!scrubbed.contains("deadbeef0123456789"), "{scrubbed}");
        assert!(!scrubbed.contains("FwoGZXIvYXdzE"), "{scrubbed}");
        assert!(!scrubbed.contains("tok_secret_12345678"), "{scrubbed}");
    }

    #[test]
    fn test_wave31_aws_credentials_trimming_and_strict_region_validation() {
        let (ak, sk, tok) = aws_credentials(&map_env(&[
            ("AWS_ACCESS_KEY_ID", "  AKIA123\n"),
            ("AWS_SECRET_ACCESS_KEY", "\tSECRET456 \r\n"),
            ("AWS_SESSION_TOKEN", "  TOK789\n"),
        ]));
        assert_eq!(ak, "AKIA123");
        assert_eq!(sk, "SECRET456");
        assert_eq!(tok.as_deref(), Some("TOK789"));

        let (_, _, empty_tok) = aws_credentials(&map_env(&[("AWS_SESSION_TOKEN", " \t\r\n ")]));
        assert_eq!(empty_tok, None);

        assert!(is_valid_aws_region("ap-south-1"));
        assert!(is_valid_aws_region("us-gov-west-1"));
        assert!(is_valid_aws_region("a1"));
        for bad in [
            "",
            "-",
            "-ap-south-1",
            "ap-south-1-",
            "ap--south-1",
            "AP-SOUTH-1",
            "ap.south.1",
        ] {
            assert!(!is_valid_aws_region(bad), "region `{bad}` must be rejected");
            let env = map_env(&[
                ("AWS_REGION", bad),
                ("AWS_ACCESS_KEY_ID", "AK"),
                ("AWS_SECRET_ACCESS_KEY", "SK"),
            ]);
            if !bad.is_empty() {
                let out = cloudwatch_via_sigv4(&env, 5, None, 10);
                assert_eq!(out["ok"], json!(false), "region `{bad}` must fail closed");
            }
        }
    }

    #[test]
    fn test_tool_tail_errors_filters_by_code_and_caps_limit() {
        let (base, ctx) = fresh_temp_ctx("tail_errors");
        let machine = base.join("data").join("logs").join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        std::fs::write(
            machine.join("errors.jsonl"),
            concat!(
                "{\"timestamp\":\"2026-12-16T01:00:00Z\",\"level\":\"ERROR\",\"code\":\"DH-904\",\"message\":\"first\"}\n",
                "{\"timestamp\":\"2026-12-16T01:01:00Z\",\"level\":\"ERROR\",\"code\":\"I-P1-11\",\"message\":\"other\"}\n",
                "{\"timestamp\":\"2026-12-16T01:02:00Z\",\"level\":\"ERROR\",\"code\":\"DH-904\",\"message\":\"second\"}\n"
            ),
        )
        .unwrap();
        let res = tool_tail_errors(&ctx, 1, Some("DH-904"));
        assert_eq!(res["count"], json!(1));
        assert_eq!(res["events"][0]["message"], json!("second"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_tool_list_novel_signatures_finds_recent_errors() {
        let (base, ctx) = fresh_temp_ctx("novel_sigs");
        let machine = base.join("data").join("logs").join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        let ts = chrono::Utc::now().to_rfc3339();
        let line = json!({
            "timestamp": ts,
            "level": "ERROR",
            "code": "WS-GAP-05",
            "target": "ws",
            "message": "novel spike"
        });
        std::fs::write(machine.join("errors.jsonl"), format!("{line}\n")).unwrap();
        let res = tool_list_novel_signatures(&ctx, 60).unwrap();
        assert_eq!(res["novel_count"], json!(1));
        assert_eq!(res["novel"][0]["code"], json!("WS-GAP-05"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_tool_summary_snapshot_reads_existing_and_reports_missing() {
        let (base, ctx) = fresh_temp_ctx("summary_snap");
        let missing = tool_summary_snapshot(&ctx);
        assert_eq!(missing["exists"], json!(false));
        let machine = base.join("data").join("logs").join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        std::fs::write(machine.join(SUMMARY_FILENAME), "# Summary\nok\n").unwrap();
        let found = tool_summary_snapshot(&ctx);
        assert_eq!(found["exists"], json!(true));
        assert!(found["markdown"].as_str().unwrap().contains("# Summary"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_tool_triage_log_tail_reads_lines_and_handles_missing() {
        let (base, ctx) = fresh_temp_ctx("triage_tail");
        let missing = tool_triage_log_tail(&ctx, 10);
        assert_eq!(missing["exists"], json!(false));
        let logs = base.join("data").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join(AUTO_FIX_LOG), "line1\nline2\nline3\n").unwrap();
        let out = tool_triage_log_tail(&ctx, 2);
        assert_eq!(out["exists"], json!(true));
        assert_eq!(out["lines"], json!(["line2", "line3"]));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_tool_signature_history_matches_target_hash() {
        let (base, ctx) = fresh_temp_ctx("sig_hist");
        let machine = base.join("data").join("logs").join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        let target_sig = signature_hash(Some("DH-904"), "oms", "rate limit");
        std::fs::write(
            machine.join("errors.jsonl"),
            concat!(
                "{\"timestamp\":\"2026-12-16T01:00:00Z\",\"code\":\"DH-904\",\"target\":\"oms\",\"message\":\"rate limit\"}\n",
                "{\"timestamp\":\"2026-12-16T01:01:00Z\",\"code\":\"OTHER\",\"target\":\"oms\",\"message\":\"different\"}\n"
            ),
        )
        .unwrap();
        let out = tool_signature_history(&ctx, &json!(target_sig), 10);
        assert_eq!(out["count"], json!(1));
        assert_eq!(out["events"][0]["code"], json!("DH-904"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// At the limit the newest events must survive, and the reply must say
    /// that older ones may be missing.
    #[test]
    fn test_regression_signature_history_keeps_the_newest_and_reports_the_limit() {
        let (base, ctx) = fresh_temp_ctx("sig_hist_limit");
        let machine = base.join("data").join("logs").join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        let sig = signature_hash(Some("DH-904"), "oms", "rate limit");
        let body: String = (0..5)
            .map(|i| {
                format!(
                    "{{\"timestamp\":\"2026-12-16T01:0{i}:00Z\",\"code\":\"DH-904\",\"target\":\"oms\",\"message\":\"rate limit\"}}\n"
                )
            })
            .collect();
        std::fs::write(machine.join("errors.jsonl"), body).unwrap();
        let cut = tool_signature_history(&ctx, &json!(sig), 2);
        assert_eq!(cut["count"], json!(2));
        assert_eq!(cut["limit_reached"], json!(true));
        assert_eq!(cut["events"][0]["timestamp"], json!("2026-12-16T01:04:00Z"));
        assert_eq!(cut["events"][1]["timestamp"], json!("2026-12-16T01:03:00Z"));
        let all = tool_signature_history(&ctx, &json!(sig), 10);
        assert_eq!(all["count"], json!(5));
        assert_eq!(all["limit_reached"], json!(false));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// "Nothing was read" and "read, and found no error" must not look alike.
    #[test]
    fn test_regression_error_tools_fail_when_there_is_no_log_file() {
        let (base, ctx) = fresh_temp_ctx("no_error_files");
        let replies = |ctx: &Ctx| {
            [
                tool_tail_errors(ctx, 10, None),
                tool_list_novel_signatures(ctx, 60).unwrap(),
                tool_signature_history(ctx, &json!("0000000000000000"), 10),
            ]
        };
        for reply in replies(&ctx) {
            assert_eq!(reply["ok"], json!(false), "{reply}");
            assert!(
                reply["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("NOT zero errors")),
                "{reply}"
            );
            assert_eq!(reply["files_scanned"], json!([]));
        }
        let machine = base.join("data").join("logs").join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        std::fs::write(machine.join("errors.jsonl"), "").unwrap();
        for reply in replies(&ctx) {
            assert!(reply.get("ok").is_none(), "{reply}");
            assert!(reply.get("error").is_none(), "{reply}");
            assert_eq!(reply["files_scanned"], json!(["errors.jsonl"]));
            assert!(reply["newest_file_modified_utc"].is_string(), "{reply}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn test_run_with_timeout_gives_the_exit_code_and_the_output() {
        let out = run_test_script(
            "echo out; echo err >&2; exit 3",
            &std::env::temp_dir(),
            Duration::from_secs(20),
        )
        .unwrap_or_else(|_| panic!("echo must run"));
        assert_eq!((out.code, out.truncated), (3, false));
        assert_eq!((out.stdout.trim(), out.stderr.trim()), ("out", "err"));
    }

    /// Following a redirect would let a reply pick the next address asked.
    #[test]
    fn test_http_client_does_not_follow_a_redirect() {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a", server.local_addr().unwrap());
        let next = url.clone();
        let two_replies = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut conn, _) = server.accept().unwrap();
                let _ = conn.read(&mut [0u8; 1024]).unwrap();
                write!(
                    conn,
                    "HTTP/1.1 302 Found\r\nLocation: {next}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });
        let c1 = http_client().unwrap();
        let c2 = http_client().unwrap();
        assert!(
            std::ptr::eq(c1, c2),
            "http_client must reuse OnceLock client"
        );
        let resp = c1.get(&url).timeout(Duration::from_secs(5)).send().unwrap();
        assert_eq!(resp.status().as_u16(), 302);

        let l1 = local_http_client().unwrap();
        let l2 = local_http_client().unwrap();
        assert!(
            std::ptr::eq(l1, l2),
            "local_http_client must reuse OnceLock client"
        );
        let local_resp = l1.get(&url).timeout(Duration::from_secs(5)).send().unwrap();
        assert_eq!(local_resp.status().as_u16(), 302);
        two_replies.join().unwrap();
    }

    /// A run cut at its budget keeps what it printed, and its children die.
    #[cfg(unix)]
    #[test]
    fn test_regression_a_timeout_keeps_the_output_and_kills_the_children() {
        let (base, _ctx) = fresh_temp_ctx("proc_timeout");
        std::fs::create_dir_all(&base).unwrap();
        let script = "echo '[PASS] first check'; (sleep 3; touch survived) & sleep 30";
        let out = run_test_script(script, &base, Duration::from_secs(1));
        let Err(ProcError::Timeout { stdout, .. }) = out else {
            panic!("a 30 s command must hit a 1 s budget");
        };
        assert_eq!(stdout.trim_end(), "[PASS] first check");
        std::thread::sleep(Duration::from_secs(4));
        assert!(
            !base.join("survived").exists(),
            "the background child outlived the timeout"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_tool_find_runbook_for_code_rejects_empty_and_finds_match() {
        let (base, ctx) = fresh_temp_ctx("find_runbook");
        let empty = tool_find_runbook_for_code(&ctx, "   ");
        assert!(empty["error"].as_str().is_some());
        let rb = base.join("docs").join("runbooks");
        std::fs::create_dir_all(&rb).unwrap();
        std::fs::write(rb.join("dh904.md"), "# DH-904\nBack off requests.\n").unwrap();
        let found = tool_find_runbook_for_code(&ctx, "DH-904");
        assert_eq!(found["match_count"], json!(1));
        assert!(
            found["matches"][0]["file"]
                .as_str()
                .unwrap()
                .contains("dh904.md")
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_tool_questdb_sql_refuses_mutations_and_queries_mock_server() {
        let (base, mut ctx) = fresh_temp_ctx("qdb_sql");
        let refused = tool_questdb_sql(&ctx, "DROP TABLE ticks");
        assert_eq!(refused["ok"], json!(false));
        assert_eq!(refused["error"], json!(QUESTDB_READ_ONLY_REFUSAL));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let body = r#"{"query":"SELECT 1","columns":[{"name":"1","type":"INT"}],"dataset":[[1]],"count":1}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let mut prof = std::collections::BTreeMap::new();
        prof.insert(
            "questdb_url".to_string(),
            toml::Value::String(format!("http://{addr}")),
        );
        ctx.cfg.profiles.insert("local".to_string(), prof);
        let ok = tool_questdb_sql(&ctx, "SELECT 1");
        assert_eq!(ok["ok"], json!(true), "{ok}");
        assert_eq!(ok["response"]["count"], json!(1));
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_tool_tickvault_api_refuses_base_override_and_queries_mock_server() {
        let (base, mut ctx) = fresh_temp_ctx("tv_api");
        let refused = tool_tickvault_api(&ctx, "/health", Some("http://169.254.169.254"));
        assert_eq!(refused["ok"], json!(false));
        assert_eq!(refused["error"], json!(API_BASE_OVERRIDE_REFUSAL));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let body = r#"{"status":"healthy"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let mut prof = std::collections::BTreeMap::new();
        prof.insert(
            "tickvault_api_url".to_string(),
            toml::Value::String(format!("http://{addr}")),
        );
        ctx.cfg.profiles.insert("local".to_string(), prof);
        let ok = tool_tickvault_api(&ctx, "/health", None);
        assert_eq!(ok["ok"], json!(true), "{ok}");
        assert_eq!(ok["json"]["status"], json!("healthy"));
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An empty folder has no logs, so the tool answers with rows and a
    /// failure instead of an error about a missing script.
    #[test]
    fn test_tool_run_doctor_reports_rows_from_this_process() {
        let (base, ctx) = fresh_temp_ctx("run_doctor");
        let out = tool_run_doctor(&ctx);
        assert_eq!(out["ok"], json!(false), "{out}");
        let rows = out["rows"].as_array().unwrap();
        assert!(rows.len() >= 10, "{out}");
        assert!(
            rows.iter()
                .any(|r| r["status"] == "SKIP"
                    && r["detail"].as_str().unwrap().contains("--runtime")),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_parse_git_log_stdout_parses_commits_and_skips_malformed() {
        let raw =
            "0123456789abcdef\u{1f}Alice\u{1f}2026-12-16T00:00:00Z\u{1f}feat: test\nbad-line\n";
        let commits = parse_git_log_stdout(raw);
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0]["sha"], json!("0123456789ab"));
        assert_eq!(commits[0]["author"], json!("Alice"));
        assert_eq!(commits[0]["subject"], json!("feat: test"));
    }

    #[test]
    fn test_tool_docker_status_reports_missing_compose_file() {
        let (base, ctx) = fresh_temp_ctx("docker_status");
        let out = tool_docker_status(&ctx);
        assert_eq!(out["ok"], json!(false));
        assert!(
            out["error"]
                .as_str()
                .unwrap()
                .contains("docker-compose.yml")
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_tool_app_log_tail_reads_explicit_date_lines() {
        let (base, ctx) = fresh_temp_ctx("app_log_tail");
        let logs = base.join("data").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("app.2026-12-16.log"), "a\nb\nc\n").unwrap();
        let out = tool_app_log_tail(&ctx, 2, Some("2026-12-16"));
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["lines"], json!(["b", "c"]));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_tool_grep_codebase_finds_pattern_and_respects_glob() {
        let (base, ctx) = fresh_temp_ctx("grep_cb");
        let src = base.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.rs"), "fn needle_hit() {}\n").unwrap();
        std::fs::write(src.join("b.txt"), "needle_hit\n").unwrap();
        let out = tool_grep_codebase(&ctx, "needle_hit", Some("src"), Some("*.rs")).unwrap();
        assert_eq!(out["ok"], json!(true));
        assert_eq!(out["match_count"], json!(1));
        assert_eq!(out["matches"][0]["file"], json!("src/a.rs"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_tool_cloudwatch_logs_returns_structured_json() {
        let env = MapEnv::default();
        let out = tool_cloudwatch_logs_with_env(&env, 5, Some("ERROR"), 10);
        assert_eq!(out["ok"], json!(false), "{out}");
        assert!(
            out["error"]
                .as_str()
                .unwrap_or("")
                .contains("no log reader configured"),
            "{out}"
        );
        assert_eq!(out["log_group"], json!("/tickvault/prod/app"));
        assert_eq!(CW_API_PAGE_LIMIT, 10_000);
    }

    #[test]
    fn test_tool_descriptions_matches_tool_names_in_order() {
        let descs = tool_descriptions();
        assert_eq!(descs.len(), TOOL_NAMES.len());
        for ((name, desc), expected) in descs.iter().zip(TOOL_NAMES.iter()) {
            assert_eq!(name, expected);
            assert!(!desc.is_empty());
        }
    }

    #[test]
    fn test_tools_list_json_contains_all_14_schemas() {
        let list = tools_list_json();
        let arr = list.as_array().expect("tools list must be an array");
        assert_eq!(arr.len(), TOOL_NAMES.len());
        for (entry, expected) in arr.iter().zip(TOOL_NAMES.iter()) {
            assert_eq!(entry["name"], json!(expected));
            assert_eq!(entry["inputSchema"]["type"], json!("object"));
        }
    }

    #[test]
    fn test_w32_a5_01_placeholders_never_poison_sigv4_portal_or_api_bearer() {
        // 1) All unresolved `.mcp.json` `${...}` placeholders (and padded/whitespace forms)
        //    must resolve cleanly to defaults / None / empty.
        let placeholder_env = map_env(&[
            ("AWS_ACCESS_KEY_ID", "${AWS_ACCESS_KEY_ID}"),
            ("AWS_SECRET_ACCESS_KEY", "  ${AWS_SECRET_ACCESS_KEY}  "),
            ("AWS_SESSION_TOKEN", "\t${AWS_SESSION_TOKEN}\n"),
            ("AWS_REGION", "${AWS_REGION}"),
            ("AWS_DEFAULT_REGION", "  ${AWS_DEFAULT_REGION} "),
            (
                "TICKVAULT_CLOUDWATCH_LOG_GROUP",
                "${TICKVAULT_CLOUDWATCH_LOG_GROUP}",
            ),
            ("TICKVAULT_PORTAL_URL", "${TICKVAULT_PORTAL_URL}"),
            ("TICKVAULT_PORTAL_TOKEN", " ${TICKVAULT_PORTAL_TOKEN} "),
            (
                "TICKVAULT_API_BEARER_TOKEN",
                "${TICKVAULT_API_BEARER_TOKEN}",
            ),
        ]);
        assert_eq!(
            aws_credentials(&placeholder_env),
            (String::new(), String::new(), None)
        );
        assert_eq!(aws_region(&placeholder_env), "ap-south-1");
        assert_eq!(
            cloudwatch_log_group(&placeholder_env),
            "/tickvault/prod/app"
        );
        assert_eq!(portal_url(&placeholder_env), "");
        assert_eq!(portal_token(&placeholder_env), "");
        assert_eq!(
            env_resolved(&placeholder_env, "TICKVAULT_API_BEARER_TOKEN"),
            None
        );

        // Unconfigured error when all placeholders are unresolved (never attempts SigV4 or portal).
        let unconfigured = tool_cloudwatch_logs_with_env(&placeholder_env, 5, None, 10);
        assert_eq!(unconfigured["ok"], json!(false));
        assert!(
            unconfigured["error"]
                .as_str()
                .unwrap_or("")
                .contains("no log reader configured"),
            "{unconfigured}"
        );

        // 2) Real AWS keys + placeholder AWS_SESSION_TOKEN must produce session_token = None
        //    so SigV4 never sends `X-Amz-Security-Token: ${AWS_SESSION_TOKEN}`!
        let mixed_aws = map_env(&[
            ("AWS_ACCESS_KEY_ID", "  AKIAEXAMPLE  "),
            ("AWS_SECRET_ACCESS_KEY", "  SECRETEXAMPLE\n"),
            ("AWS_SESSION_TOKEN", "${AWS_SESSION_TOKEN}"),
            ("AWS_REGION", "${AWS_REGION}"),
            ("AWS_DEFAULT_REGION", "  eu-west-1 \n"),
            ("TICKVAULT_CLOUDWATCH_LOG_GROUP", "  /custom/log-group  "),
        ]);
        assert_eq!(
            aws_credentials(&mixed_aws),
            ("AKIAEXAMPLE".to_string(), "SECRETEXAMPLE".to_string(), None)
        );
        assert_eq!(aws_region(&mixed_aws), "eu-west-1");
        assert_eq!(cloudwatch_log_group(&mixed_aws), "/custom/log-group");

        // 3) Unresolved AWS placeholders must NOT hijack portal fallback (plaintext portal
        //    rejection proves dispatch reached portal_logs instead of trying SigV4).
        let fallback_env = map_env(&[
            ("AWS_ACCESS_KEY_ID", "${AWS_ACCESS_KEY_ID}"),
            ("AWS_SECRET_ACCESS_KEY", "${AWS_SECRET_ACCESS_KEY}"),
            ("TICKVAULT_PORTAL_URL", "  http://portal.example/  "),
            ("TICKVAULT_PORTAL_TOKEN", "  real-portal-tok\n"),
        ]);
        assert_eq!(portal_url(&fallback_env), "http://portal.example");
        assert_eq!(portal_token(&fallback_env), "real-portal-tok");
        let portal_out = tool_cloudwatch_logs_with_env(&fallback_env, 5, None, 10);
        assert_eq!(portal_out["source"], json!("portal"));
        assert!(
            portal_out["error"]
                .as_str()
                .unwrap_or("")
                .contains("https://"),
            "{portal_out}"
        );

        // 4) TICKVAULT_API_BEARER_TOKEN placeholder over non-localhost http:// must NOT trigger
        //    plaintext-bearer refusal (whereas a real resolved token DOES trigger it).
        let (base, ctx) = fresh_temp_ctx("w32_bearer");
        let non_local_with_placeholder = map_env(&[
            ("TICKVAULT_API_URL", "http://198.51.100.1:1"),
            (
                "TICKVAULT_API_BEARER_TOKEN",
                "  ${TICKVAULT_API_BEARER_TOKEN}  ",
            ),
        ]);
        let res_placeholder =
            tool_tickvault_api_with_env(&ctx, &non_local_with_placeholder, "/health", None);
        assert!(
            !res_placeholder["error"]
                .as_str()
                .unwrap_or("")
                .contains("refusing to send TICKVAULT_API_BEARER_TOKEN"),
            "placeholder token must be ignored, not treated as a real bearer: {res_placeholder}"
        );

        let non_local_with_real = map_env(&[
            ("TICKVAULT_API_URL", "http://198.51.100.1:1"),
            ("TICKVAULT_API_BEARER_TOKEN", "  real-secret-token \n"),
        ]);
        let res_real = tool_tickvault_api_with_env(&ctx, &non_local_with_real, "/health", None);
        assert!(
            res_real["error"]
                .as_str()
                .unwrap_or("")
                .contains("refusing to send TICKVAULT_API_BEARER_TOKEN"),
            "real token over non-localhost http must still be refused: {res_real}"
        );

        // 5) Whitespace-only values behave identically to unset across all helpers.
        let ws_env = map_env(&[
            ("AWS_ACCESS_KEY_ID", "   "),
            ("AWS_SECRET_ACCESS_KEY", "\t\n"),
            ("AWS_SESSION_TOKEN", " \r\n "),
            ("AWS_REGION", "  "),
            ("AWS_DEFAULT_REGION", "\t"),
            ("TICKVAULT_CLOUDWATCH_LOG_GROUP", "   "),
            ("TICKVAULT_PORTAL_URL", "   "),
            ("TICKVAULT_PORTAL_TOKEN", " \n "),
            ("TICKVAULT_API_BEARER_TOKEN", "  \t "),
        ]);
        assert_eq!(
            aws_credentials(&ws_env),
            (String::new(), String::new(), None)
        );
        assert_eq!(aws_region(&ws_env), "ap-south-1");
        assert_eq!(cloudwatch_log_group(&ws_env), "/tickvault/prod/app");
        assert_eq!(portal_url(&ws_env), "");
        assert_eq!(portal_token(&ws_env), "");
        assert_eq!(env_resolved(&ws_env, "TICKVAULT_API_BEARER_TOKEN"), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_wave43_cloudwatch_pagination_deadline_portal_scrub_and_52_tables() {
        // 1) Cumulative wall-clock pagination deadline is 45s and stops before starting
        //    `page > 0` whenever `remaining < MIN_CW_PAGE_TIMEOUT`.
        assert_eq!(CLOUDWATCH_PAGINATION_DEADLINE_SECS, 45);
        let mut pages_called = 0usize;
        let mut observed_remaining: Vec<Duration> = Vec::new();
        let (events, truncated) = paginate_cloudwatch_pages_with_deadline(
            10,
            MIN_CW_PAGE_TIMEOUT + Duration::from_millis(30),
            |_, remaining| {
                pages_called += 1;
                observed_remaining.push(remaining);
                std::thread::sleep(Duration::from_millis(50));
                Ok(json!({
                    "events": [{
                        "timestamp": (pages_called * 100) as i64,
                        "logStreamName": "s",
                        "message": format!("slow-page-{pages_called}")
                    }],
                    "nextToken": format!("tok-{}", pages_called + 1)
                }))
            },
        )
        .unwrap();
        assert_eq!(
            pages_called, 1,
            "pagination must stop before page > 0 once remaining < MIN_CW_PAGE_TIMEOUT"
        );
        assert!(
            truncated,
            "deadline stop with pending nextToken must report truncated=true"
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["message"], json!("slow-page-1"));
        assert!(
            observed_remaining[0] <= MIN_CW_PAGE_TIMEOUT + Duration::from_millis(30),
            "remaining budget passed into fetch_page must reflect deadline: {observed_remaining:?}"
        );

        // 1b) On `page > 0`, a budget-clamped timeout preserves already-buffered events
        //     as graceful truncation `Ok((buffer, true))` instead of discarding them.
        let mut page_idx = 0usize;
        let (clamped_events, clamped_truncated) = paginate_cloudwatch_pages_with_deadline(
            10,
            CLOUDWATCH_PAGINATION_DEADLINE,
            |_, remaining| {
                page_idx += 1;
                assert!(remaining <= CLOUDWATCH_PAGINATION_DEADLINE);
                if page_idx == 1 {
                    Ok(json!({
                        "events": [{
                            "timestamp": 100,
                            "logStreamName": "s",
                            "message": "buffered-page-1"
                        }],
                        "nextToken": "tok-2"
                    }))
                } else {
                    Err(CloudWatchPageError::PageTimeout(
                        json!({"ok": false, "error": "clamped timeout"}),
                    ))
                }
            },
        )
        .unwrap();
        assert_eq!(page_idx, 2);
        assert!(clamped_truncated);
        assert_eq!(clamped_events.len(), 1);
        assert_eq!(clamped_events[0]["message"], json!("buffered-page-1"));

        // 1c) On `page == 0`, even a budget-clamped timeout still propagates Err (never empty ok=true).
        let page0_err =
            paginate_cloudwatch_pages_with_deadline(10, CLOUDWATCH_PAGINATION_DEADLINE, |_, _| {
                Err(CloudWatchPageError::PageTimeout(
                    json!({"ok": false, "error": "page0 timeout"}),
                ))
            })
            .unwrap_err();
        assert_eq!(page0_err["ok"], json!(false));

        // 1d) A hard (non-clamped) failure on `page > 0` still propagates Err.
        let mut hard_idx = 0usize;
        let hard_err =
            paginate_cloudwatch_pages_with_deadline(10, CLOUDWATCH_PAGINATION_DEADLINE, |_, _| {
                hard_idx += 1;
                if hard_idx == 1 {
                    Ok(json!({"events": [], "nextToken": "tok-2"}))
                } else {
                    Err(CloudWatchPageError::Fatal(
                        json!({"ok": false, "error": "http 500"}),
                    ))
                }
            })
            .unwrap_err();
        assert_eq!(hard_err["error"], json!("http 500"));

        // 2) portal_response scrubs portal_token (raw, JSON-escaped, percent-encoded upper/lower)
        //    recursively across Value::String leaves BEFORE serialization, plus Bearer/Basic tokens
        //    with whitespace or `%20` and `%` escapes.
        let secret_token = "tv-portal-tok-super-secret-998877";
        let synthetic_header = concat!("Bea", "rer ", "test_fake_portal_secret_token_999");
        let echoed = json!({
            "ok": false,
            "error": format!("unauthorized token={secret_token} header={synthetic_header}")
        });
        let scrubbed = scrub_portal_error_response(&echoed, secret_token);
        assert!(
            !scrubbed.contains(secret_token),
            "portal_response must never leak portal_token: {scrubbed}"
        );
        assert!(
            !scrubbed.contains("test_fake_portal_secret_token_999"),
            "portal_response must redact auth header tokens: {scrubbed}"
        );
        assert!(scrubbed.contains("[REDACTED]"), "{scrubbed}");

        // 2b) Special characters (`"`, `\`, `/`, `+`, `=`) in known secret + nested JSON leaves +
        //     uppercase/lowercase percent-encoding + `%20`-delimited Bearer/Basic auth headers.
        let tricky_secret = "tok\"quote\\slash/plus+eq=99";
        let encoded_upper = "tok%22quote%5Cslash%2Fplus%2Beq%3D99";
        let encoded_lower = "tok%22quote%5cslash%2fplus%2beq%3d99";
        let json_escaped = r#"tok\"quote\\slash/plus+eq=99"#;
        let pct_bearer = concat!("Bea", "rer%20test_fake_pct%2Ftok%2B123%3D");
        let pct_basic = concat!("Ba", "sic%20dGVzdF9mYWtlX3VzZXI%3D");
        let nested = json!({
            "ok": false,
            "leaf": format!("raw={tricky_secret}"),
            "escaped_leaf": format!("esc={json_escaped}"),
            "arr": [
                format!("up={encoded_upper}"),
                format!("lo={encoded_lower}"),
                { "auth": format!("{pct_bearer} and {pct_basic}") }
            ]
        });
        let nested_scrubbed = scrub_portal_error_response(&nested, tricky_secret);
        for forbidden in [
            tricky_secret,
            json_escaped,
            encoded_upper,
            encoded_lower,
            "quote\\slash",
            "test_fake_pct",
            "dGVzdF9mYWtlX3VzZXI",
        ] {
            assert!(
                !nested_scrubbed.contains(forbidden),
                "scrub_portal_error_response leaked `{forbidden}` in: {nested_scrubbed}"
            );
        }
        assert!(nested_scrubbed.contains("[REDACTED]"), "{nested_scrubbed}");

        // 3) DESC_QUESTDB advertises all 52 active live QuestDB tables.
        let expected_52 = [
            "ticks",
            "tick_quotes",
            "market_depth_book",
            "option_greeks_1m",
            "option_pcr_1m",
            "feed_aux_packets",
            "candles_1s",
            "candles_1m",
            "candles_3m",
            "candles_5m",
            "candles_10m",
            "candles_15m",
            "candles_30m",
            "candles_60m",
            "cas_snapshots",
            "cas_session_audit",
            "tick_conservation_audit",
            "dhan_live_crossverify_daily",
            "dhan_live_crossverify_cell_audit",
            "dhan_rest_1m_tape",
            "tf_consistency_audit",
            "expiry_scope_audit",
            "instrument_coverage_daily",
            "contract_quality_daily",
            "contract_holes",
            "feed_scoreboard_daily",
            "feed_coverage_daily",
            "feed_episode_audit",
            "ws_connection_daily",
            "ws_event_audit",
            "feed_gap_audit",
            "feed_unreadable_frames",
            "market_halt_events",
            "premarket_checks",
            "token_event_audit",
            "live_order_events",
            "live_fill_report_daily",
            "order_leg_pnl",
            "order_audit",
            "pnl_audit",
            "order_update_events",
            "position_update_events",
            "strategy_trades",
            "strategy_bar_values",
            "hot_path_latency_minute",
            "host_capacity_minute",
            "capacity_verdict_daily",
            "network_rtt_session",
            "table_storage_daily",
            "partition_archive_audit",
            "index_constituency",
            "index_membership_changes",
        ];
        assert_eq!(expected_52.len(), 52);
        for table in expected_52 {
            assert!(
                DESC_QUESTDB.contains(table),
                "DESC_QUESTDB missing active live table `{table}`"
            );
        }

        // 4) open_regular_nofollow rejects FIFOs immediately without blocking.
        #[cfg(unix)]
        {
            let base =
                std::env::temp_dir().join(format!("tv-tools-w43-fifo-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            let fifo = base.join("pipe.fifo");
            crate::test_fifo::create_fifo(&fifo).unwrap();
            assert!(
                open_regular_nofollow(&fifo).is_err(),
                "FIFO must be rejected immediately via O_NONBLOCK + fstat"
            );
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn test_wave44_scan_budget_charges_disk_bytes_on_newline_free_files_and_clamps_last_file() {
        use std::io::Write as _;

        // 1. Five newline-free sparse files of size LOG_READ_MAX_BYTES + 1 (32 MiB + 1 byte).
        //    Each file has ZERO '\n' bytes, so `tail.len() == 0` while `bytes.len() == 32 MiB`.
        //    Charging `bytes.len()` exhausts the 128 MiB budget after 4 files and skips the 5th.
        let root1 =
            std::env::temp_dir().join(format!("tv-mcp-w44-scan-budget-1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root1);
        let machine1 = root1.join("data/logs/machine");
        std::fs::create_dir_all(&machine1).unwrap();
        let ctx1 = Ctx {
            repo_root: root1.clone(),
            cfg: config::EndpointsConfig::default(),
        };

        for hour in 10u8..=14 {
            let p = machine1.join(format!("errors.jsonl.2026-12-26-{hour:02}"));
            let f = std::fs::File::create(&p).unwrap();
            f.set_len(LOG_READ_MAX_BYTES + 1).unwrap();
        }

        let tail_res = tool_tail_errors(&ctx1, 50, None);
        assert_eq!(
            tail_res["truncated_files"].as_array().unwrap().len(),
            4,
            "first 4 newline-free 32 MiB+ files should be read and truncated: {tail_res}"
        );
        assert_eq!(
            tail_res["skipped_files"].as_array().unwrap().len(),
            1,
            "5th file must be skipped once 4 * 32 MiB = 128 MiB disk bytes are charged: {tail_res}"
        );

        let novel_res = tool_list_novel_signatures(&ctx1, 60).unwrap();
        assert_eq!(
            novel_res["truncated_files"].as_array().unwrap().len(),
            4,
            "{novel_res}"
        );
        assert_eq!(
            novel_res["skipped_files"].as_array().unwrap().len(),
            1,
            "{novel_res}"
        );

        let hist_res = tool_signature_history(&ctx1, &json!("deadbeef"), 50);
        assert_eq!(
            hist_res["truncated_files"].as_array().unwrap().len(),
            4,
            "{hist_res}"
        );
        assert_eq!(
            hist_res["skipped_files"].as_array().unwrap().len(),
            1,
            "{hist_res}"
        );
        let _ = std::fs::remove_dir_all(&root1);

        // 2. Partial remaining budget clamping:
        //    Create oldest files first so both mtime and filename order place:
        //    - hours 14, 13, 12, 11 first: 4 * 30 MiB = 120 MiB (none individually > 32 MiB)
        //    - hour 10 next: 10 MiB (> remaining 8 MiB -> per-file cap clamps to 8 MiB, truncated!)
        //    - hour 09 last: 1 KiB (remaining budget 0 -> skipped!)
        let root2 =
            std::env::temp_dir().join(format!("tv-mcp-w44-scan-budget-2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root2);
        let machine2 = root2.join("data/logs/machine");
        std::fs::create_dir_all(&machine2).unwrap();
        let ctx2 = Ctx {
            repo_root: root2.clone(),
            cfg: config::EndpointsConfig::default(),
        };

        let mib = 1024 * 1024u64;
        // hour 09 (oldest): small valid file that must be skipped once budget hits 128 MiB.
        std::fs::write(
            machine2.join("errors.jsonl.2026-12-26-09"),
            "{\"timestamp\":\"2026-12-26T09:00:00Z\",\"code\":\"TEST-09\",\"message\":\"skipped\"}\n",
        )
        .unwrap();
        // hour 10: 10 MiB sparse file with a valid trailing JSON line (must be clamped to 8 MiB!).
        {
            let p10 = machine2.join("errors.jsonl.2026-12-26-10");
            let f = std::fs::File::create(&p10).unwrap();
            f.set_len(10 * mib).unwrap();
            let mut f = std::fs::OpenOptions::new().append(true).open(&p10).unwrap();
            writeln!(
                f,
                "\n{{\"timestamp\":\"2026-12-26T10:00:00Z\",\"code\":\"TEST-10\",\"message\":\"kept-tail\"}}"
            )
            .unwrap();
        }
        // hours 11..=14 (newest): 4 * 30 MiB = 120 MiB.
        for hour in 11u8..=14 {
            let p = machine2.join(format!("errors.jsonl.2026-12-26-{hour:02}"));
            let f = std::fs::File::create(&p).unwrap();
            f.set_len(30 * mib).unwrap();
        }

        let res2 = tool_tail_errors(&ctx2, 50, None);
        assert_eq!(
            res2["truncated_files"],
            json!(["errors.jsonl.2026-12-26-10"]),
            "10 MiB file with 8 MiB remaining budget must be clamped and reported truncated: {res2}"
        );
        assert_eq!(
            res2["skipped_files"],
            json!(["errors.jsonl.2026-12-26-09"]),
            "6th file after 128 MiB budget exhaustion must be skipped: {res2}"
        );
        assert_eq!(
            res2["count"],
            json!(1),
            "trailing valid JSON event inside the clamped 8 MiB tail should still be returned: {res2}"
        );
        let _ = std::fs::remove_dir_all(&root2);

        // 3. tool_app_log_tail hourly rollover respects LOG_READ_MAX_BYTES using actual bytes.len().
        let root3 =
            std::env::temp_dir().join(format!("tv-mcp-w44-app-log-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root3);
        let machine3 = root3.join("data/logs/machine");
        std::fs::create_dir_all(&machine3).unwrap();
        let ctx3 = Ctx {
            repo_root: root3.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        // Hour 10: 20 MiB sparse + 1 line. Hour 11: 20 MiB sparse + 1 line (total > 32 MiB).
        for hour in [10u8, 11u8] {
            let p = machine3.join(format!("app.2026-12-26-{hour:02}"));
            let f = std::fs::File::create(&p).unwrap();
            f.set_len(20 * mib).unwrap();
            let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
            writeln!(f, "\nhour-{hour}-line").unwrap();
        }
        let app_res = tool_app_log_tail(&ctx3, 50, Some("2026-12-26"));
        assert_eq!(app_res["ok"], json!(true), "{app_res}");
        assert_eq!(
            app_res["truncated"],
            json!(true),
            "hourly rollover exceeding 32 MiB actual bytes read must clamp and report truncated=true: {app_res}"
        );
        let _ = std::fs::remove_dir_all(&root3);
    }

    #[test]
    fn test_wave45_mcp_nofollow_config_doctor_and_cloudwatch_partial_page_timeout() {
        // 1. config::load_endpoints_config uses capped O_NOFOLLOW read (refuses symlinks and > cap).
        let dir = std::env::temp_dir().join(format!("tv-mcp-w45-hardening-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let valid_cfg = dir.join("endpoints.toml");
        std::fs::write(&valid_cfg, "active = \"aws-prod\"\n").unwrap();
        assert_eq!(config::load_endpoints_config(&valid_cfg).active, "aws-prod");

        let oversized_cfg = dir.join("oversized.toml");
        let mut oversized = String::from("active = \"aws-prod\"\n# ");
        oversized.push_str(&"x".repeat(config::ENDPOINTS_CONFIG_MAX_BYTES as usize + 16));
        std::fs::write(&oversized_cfg, oversized).unwrap();
        assert_eq!(
            config::load_endpoints_config(&oversized_cfg).active,
            "local",
            "oversized endpoints config must fail closed to default"
        );

        #[cfg(unix)]
        {
            let link_cfg = dir.join("link-endpoints.toml");
            std::os::unix::fs::symlink(&valid_cfg, &link_cfg).unwrap();
            assert_eq!(
                config::load_endpoints_config(&link_cfg).active,
                "local",
                "symlinked endpoints config must be refused via O_NOFOLLOW"
            );

            // Consistent symlink_metadata().is_file() in resolve_app_log_source.
            let target_log = dir.join("real.log");
            std::fs::write(&target_log, "line\n").unwrap();
            let direct_link = dir.join("app.2026-12-27.log");
            std::os::unix::fs::symlink(&target_log, &direct_link).unwrap();
            assert!(
                resolve_app_log_source(&dir, "2026-12-27", "2026-12-27", true).is_none(),
                "symlinked app.YYYY-MM-DD.log must be ignored by symlink_metadata().is_file()"
            );
        }

        // 2. doctor: fail-closed HEALTH_BODY_MAX_BYTES + 1 body cap & QuestDB SELECT 1 JSON check.
        let at_cap = vec![b'a'; crate::doctor::HEALTH_BODY_MAX_BYTES as usize];
        assert!(
            crate::doctor::read_health_body_capped(
                std::io::Cursor::new(at_cap),
                crate::doctor::HEALTH_BODY_MAX_BYTES,
            )
            .is_some()
        );
        let over_cap = vec![b'a'; crate::doctor::HEALTH_BODY_MAX_BYTES as usize + 1];
        assert!(
            crate::doctor::read_health_body_capped(
                std::io::Cursor::new(over_cap),
                crate::doctor::HEALTH_BODY_MAX_BYTES,
            )
            .is_none(),
            "health body exceeding HEALTH_BODY_MAX_BYTES must fail closed"
        );
        assert!(crate::doctor::questdb_select_one_body_is_ok(
            r#"{"query":"SELECT 1","dataset":[[1]],"count":1}"#
        ));
        for bad in [
            "<html>502 Bad Gateway</html>",
            r#"{"error":"syntax error"}"#,
            r#"{"dataset":[]}"#,
            r#"{"dataset":[[0]]}"#,
            "",
        ] {
            assert!(
                !crate::doctor::questdb_select_one_body_is_ok(bad),
                "QuestDB SELECT 1 validator must reject `{bad}`"
            );
        }

        // 3. CloudWatch pagination: page > 0 PageTimeout preserves collected pages + truncated=true
        //    instead of discarding everything; page == 0 still propagates Err.
        let mut idx = 0usize;
        let (partial_events, partial_truncated) =
            paginate_cloudwatch_pages_with_deadline(10, CLOUDWATCH_PAGINATION_DEADLINE, |_, _| {
                idx += 1;
                if idx == 1 {
                    Ok(json!({
                        "events": [
                            {"timestamp": 100, "logStreamName": "s", "message": "page0-a"},
                            {"timestamp": 200, "logStreamName": "s", "message": "page0-b"}
                        ],
                        "nextToken": "tok-page-2"
                    }))
                } else {
                    Err(CloudWatchPageError::PageTimeout(
                        json!({"ok": false, "error": "page 1 timed out"}),
                    ))
                }
            })
            .expect("page > 0 timeout must preserve collected pages");
        assert_eq!(idx, 2);
        assert!(partial_truncated);
        assert_eq!(partial_events.len(), 2);
        assert_eq!(partial_events[0]["message"], json!("page0-a"));
        assert_eq!(partial_events[1]["message"], json!("page0-b"));

        let p0_err =
            paginate_cloudwatch_pages_with_deadline(10, CLOUDWATCH_PAGINATION_DEADLINE, |_, _| {
                Err(CloudWatchPageError::PageTimeout(
                    json!({"ok": false, "error": "page 0 timed out"}),
                ))
            })
            .unwrap_err();
        assert_eq!(p0_err["ok"], json!(false));

        // 4. CloudWatch io_err scrubbing before surfacing.
        let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let io_err = std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("read failed AKIAIOSFODNN7EXAMPLE secret={secret}"), // secret-scan-ignore: synthetic Wave 45 test fixture
        );
        let msg = format_cloudwatch_io_error(&io_err, &[secret]);
        assert!(
            !msg.contains(secret) && !msg.contains("AKIAIOSFODNN7EXAMPLE"), // secret-scan-ignore: synthetic Wave 45 test fixture
            "io_err message must be scrubbed before surfacing: {msg}"
        );

        // 5. MAX_SQL_LEN = 20_000 enforced before scanning or connecting.
        assert_eq!(MAX_SQL_LEN, 20_000);
        let ctx = Ctx {
            repo_root: dir.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        let huge_sql = format!("SELECT 1 -- {}", "a".repeat(MAX_SQL_LEN));
        let sql_res = tool_questdb_sql(&ctx, &huge_sql);
        assert_eq!(sql_res["ok"], json!(false));
        assert!(
            sql_res["error"]
                .as_str()
                .is_some_and(|e| e.contains("20000")),
            "oversized SQL must report MAX_SQL_LEN refusal: {sql_res}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave48_cow_textmode_streaming_lines_and_grep_regex_caps() {
        use std::borrow::Cow;

        // 1. legacy_textmode short-circuits with Cow::Borrowed when no '\r' exists.
        assert!(matches!(
            legacy_textmode("alpha\nbeta\ngamma\n"),
            Cow::Borrowed("alpha\nbeta\ngamma\n")
        ));
        assert!(matches!(
            legacy_textmode("alpha\r\nbeta\rgamma"),
            Cow::Owned(ref s) if s == "alpha\nbeta\ngamma"
        ));
        assert_eq!(
            legacy_textmode_owned("plain\nlines\n".to_string()),
            "plain\nlines\n"
        );
        assert_eq!(
            legacy_textmode_owned("win\r\nmac\rend".to_string()),
            "win\nmac\nend"
        );

        // 2. RawLines & RevRawLines exact parity with legacy_splitlines across LF/CRLF/CR/empty/invalid UTF-8.
        let corpus: &[&[u8]] = &[
            b"",
            b"\n",
            b"\r\n",
            b"\r",
            b"\n\r",
            b"\r\n\r",
            b"\r\r\n",
            b"\r\n\n",
            b"single",
            b"a\nb\n",
            b"a\r\nb\r\n",
            b"a\rb\r",
            b"a\r\n\nb\rc",
            b"ok\n\xff\xfe bad\nlast\r\n",
        ];
        for bytes in corpus {
            let raw = decode_utf8_replace(bytes);
            let text = legacy_textmode(&raw);
            let expected: Vec<String> = legacy_splitlines(&text)
                .into_iter()
                .map(str::to_owned)
                .collect();
            let fwd: Vec<String> = RawLines::new(bytes)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .collect();
            let rev: Vec<String> = RevRawLines::new(bytes)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .collect();
            let mut rev_reversed = rev;
            rev_reversed.reverse();
            assert_eq!(fwd, expected, "RawLines mismatch on {bytes:?}");
            assert_eq!(rev_reversed, expected, "RevRawLines mismatch on {bytes:?}");
        }

        // 3. Streaming tool_tail_errors (fast-path + fallback over trailing corrupt/blank lines),
        //    tool_list_novel_signatures, and tool_signature_history.
        let dir = std::env::temp_dir().join(format!(
            "tv-mcp-wave48-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let machine_dir = dir.join("data/logs/machine");
        std::fs::create_dir_all(&machine_dir).unwrap();
        let now_rfc = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let mut payload = Vec::new();
        for idx in 1..=5 {
            let line = format!(
                "{{\"timestamp\":\"{now_rfc}\",\"level\":\"ERROR\",\"code\":\"W48-0{idx}\",\"target\":\"tv::test\",\"message\":\"err {idx}\"}}\n"
            );
            payload.extend_from_slice(line.as_bytes());
        }
        // Append trailing blank + invalid UTF-8 + non-JSON lines to force tail_errors fast-path fallback.
        payload.extend_from_slice(b"\nnot-json\r\n\xff\xfe corrupt\n\n");
        std::fs::write(machine_dir.join("errors.jsonl.2026-12-28-05"), &payload).unwrap();

        let ctx = Ctx {
            repo_root: dir.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        let tailed = tool_tail_errors(&ctx, 3, None);
        assert_eq!(tailed["count"], json!(3));
        assert_eq!(tailed["events"][0]["code"], json!("W48-05"));
        assert_eq!(tailed["events"][1]["code"], json!("W48-04"));
        assert_eq!(tailed["events"][2]["code"], json!("W48-03"));

        let filtered = tool_tail_errors(&ctx, 2, Some("W48-02"));
        assert_eq!(filtered["count"], json!(1));
        assert_eq!(filtered["events"][0]["code"], json!("W48-02"));

        let novel = tool_list_novel_signatures(&ctx, 24).unwrap();
        assert_eq!(novel["novel_count"], json!(5));
        let sig = novel["novel"][0]["signature"].as_str().unwrap().to_string();
        let hist = tool_signature_history(&ctx, &json!(sig), 10);
        assert_eq!(hist["count"], json!(1));

        // 4. tool_grep_codebase caps pattern length at 1024 bytes and compiled regex size at 256 KiB.
        std::fs::write(dir.join("sample.rs"), "fn hello_wave48() {}\n").unwrap();
        let ok_grep = tool_grep_codebase(&ctx, "hello_wave48", Some("sample.rs"), None).unwrap();
        assert_eq!(ok_grep["ok"], json!(true));
        assert_eq!(ok_grep["match_count"], json!(1));

        let too_long = "a".repeat(GREP_PATTERN_MAX_BYTES + 1);
        let long_res = tool_grep_codebase(&ctx, &too_long, Some("sample.rs"), None).unwrap();
        assert_eq!(long_res["ok"], json!(false));
        assert!(
            long_res["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("invalid regex:") && e.contains("1024")),
            "oversized pattern must fail with invalid regex error: {long_res}"
        );

        let huge_nfa = "a{1000}{1000}";
        let nfa_res = tool_grep_codebase(&ctx, huge_nfa, Some("sample.rs"), None).unwrap();
        assert_eq!(nfa_res["ok"], json!(false));
        assert!(
            nfa_res["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("invalid regex:")),
            "oversized NFA must fail RegexBuilder size_limit: {nfa_res}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave50_paginate_cloudwatch_multi_page_matches_sorted_tail_limit() {
        let pages: Vec<Value> = vec![
            json!({
                "events": [
                    {"timestamp": 500, "logStreamName": "s0", "message": "p0-500-a\n"},
                    {"timestamp": 100, "logStreamName": "s0", "message": "p0-100"},
                    {"timestamp": 800, "logStreamName": "s0", "message": "p0-800\n\n"}
                ],
                "nextToken": "tok-1"
            }),
            json!({
                "events": [
                    {"timestamp": 500, "logStreamName": "s1", "message": "p1-500-b"},
                    {"timestamp": 300, "logStreamName": "s1", "message": "p1-300"},
                    {"logStreamName": "s1", "message": "p1-null-ts"}
                ],
                "nextToken": "tok-2"
            }),
            json!({
                "events": [
                    {"timestamp": 900, "logStreamName": "s2", "message": "p2-900"},
                    {"timestamp": 500, "logStreamName": "s2", "message": "p2-500-c"},
                    {"timestamp": 200, "logStreamName": "s2", "message": "p2-200"}
                ],
                "nextToken": "tok-3"
            }),
            json!({
                "events": [
                    {"timestamp": 700, "logStreamName": "s3", "message": "p3-700"},
                    {"timestamp": 500, "logStreamName": "s3", "message": "p3-500-d"}
                ]
            }),
        ];

        for limit in [1_i64, 3, 5, 8, 100, 0] {
            let mut idx = 0usize;
            let (got, truncated) = paginate_cloudwatch_pages(limit, |tok| {
                if idx == 0 {
                    assert!(tok.is_none());
                } else {
                    assert_eq!(tok, Some(format!("tok-{idx}").as_str()));
                }
                let page = pages[idx].clone();
                idx += 1;
                Ok(page)
            })
            .expect("pagination succeeds");
            assert!(!truncated);
            assert_eq!(idx, pages.len());

            let mut oracle_keyed: Vec<(f64, Value)> = Vec::new();
            for page in &pages {
                oracle_keyed.extend(parse_cloudwatch_events_unsorted(page.clone()));
            }
            oracle_keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
            let oracle = crate::sigv4::tail_limit(
                oracle_keyed.into_iter().map(|(_, ev)| ev).collect(),
                limit,
            );
            assert_eq!(got, oracle, "mismatch for limit={limit}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_wave50_app_log_tail_marks_truncated_when_older_hourly_file_unreadable() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "tv-mcp-wave50-hourly-trunc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let machine_dir = dir.join("data/logs/machine");
        std::fs::create_dir_all(&machine_dir).unwrap();
        let newer = machine_dir.join("app.2026-12-28-10");
        let older = machine_dir.join("app.2026-12-28-09");
        std::fs::write(&newer, "line-1\nline-2\n").unwrap();
        std::fs::write(&older, "older-1\nolder-2\n").unwrap();
        std::fs::set_permissions(&older, std::fs::Permissions::from_mode(0o000)).unwrap();

        let ctx = Ctx {
            repo_root: dir.clone(),
            cfg: config::EndpointsConfig::default(),
        };
        let res = tool_app_log_tail(&ctx, 10, Some("2026-12-28"));

        std::fs::set_permissions(&older, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["truncated"], json!(true));
        assert_eq!(res["lines"], json!(["line-1", "line-2"]));
    }
}
