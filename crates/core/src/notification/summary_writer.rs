//! Phase 5 of `.claude/plans/active-plan.md` — `errors.summary.md` writer.
//!
//! Reads the most recent `data/logs/machine/errors.jsonl.YYYY-MM-DD-HH` files,
//! groups events by signature hash, and writes a human AND Claude-readable
//! markdown snapshot at `data/logs/machine/errors.summary.md` on a fixed cadence
//! (default 60 seconds).
//!
//! Claude Code `/loop 5m .claude/triage/claude-loop-prompt.md` reads the
//! single summary file instead of parsing raw JSONL, keeping the triage
//! flow O(1) on Claude's side.
//!
//! # Design
//!
//! - **Input**: glob `{dir}/errors.jsonl*` (the rolling appender file
//!   plus any older hourly-rotated files).
//! - **Window**: events whose `ts` is within `LOOKBACK_MINUTES` of now.
//! - **Grouping**: signature hash = `sha256(code + target + message)`
//!   truncated to 16 hex chars. Counts + first/last-seen timestamp.
//! - **Output**: markdown tables with the top N signatures + novel-today
//!   callout, written atomically (write `.tmp` → rename).
//!
//! # Hot-path compliance
//!
//! The writer runs as a dedicated tokio task with a 60s tick. File I/O
//! happens OFF the tick pipeline — the summary writer never blocks a
//! WebSocket frame parse or a QuestDB ILP flush.
//!
//! # Memory bound (audit J4, 2026-10-26)
//!
//! The hourly `errors.jsonl` files have no byte cap, so an error storm can
//! make one of them gigabytes long. Each file is read line by line through a
//! `BufReader`, and only its last [`MAX_TAIL_BYTES_PER_FILE`] (8 MiB): the
//! reader seeks there and drops the first, partial line. A line is read into
//! one reused buffer, so a single line is bounded by the same 8 MiB. The
//! signature map holds at most [`MAX_SIGNATURES`] (4,096) groups; an event of
//! a new signature past that is counted, not stored, and the count is written
//! into the summary. Worst case per run: one 8 MiB line buffer plus 4,096
//! groups of a few hundred bytes, whatever the size of the files.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// Default cadence for the summary refresh loop.
pub const DEFAULT_REFRESH_INTERVAL_SECS: u64 = 60;

/// Default lookback window (minutes) for "active errors".
pub const DEFAULT_LOOKBACK_MINUTES: i64 = 15;

/// Maximum number of signatures rendered in the top-signatures table.
pub const DEFAULT_TOP_SIGNATURES: usize = 10;

/// Bytes read from the END of each `errors.jsonl*` file per run. Events
/// earlier in a larger file are not read (the file is named truncated in the
/// summary). 8 MiB is tens of thousands of error lines, far beyond a
/// 15-minute window on a healthy box.
pub const MAX_TAIL_BYTES_PER_FILE: u64 = 8 * 1024 * 1024;

/// Most signature groups held per run. An event of a new signature past this
/// is counted in the summary's overflow line instead of stored.
pub const MAX_SIGNATURES: usize = 4096;

/// Output filename. Consumers (Claude loop, operator `make status`) depend
/// on this — do NOT rename without updating them.
pub const SUMMARY_FILENAME: &str = "errors.summary.md";

/// Prometheus counter: total successful summary regenerations.
/// Downstream alerts watch for rate drops as a liveness signal on the
/// observability chain itself. Renaming breaks the Grafana panel + alert
/// rule — guarded by `test_metric_names_are_canonical`.
pub const METRIC_REFRESH_TOTAL: &str = "tv_errors_summary_refresh_total";

/// Prometheus counter: total summary regenerations that returned `Err`.
/// Non-zero means the writer could not read the JSONL dir or could not
/// rename the tmp file into place. Operator action: check disk + permissions.
pub const METRIC_REFRESH_FAILED_TOTAL: &str = "tv_errors_summary_refresh_failed_total";

/// Minimal shape of a JSONL event we care about. Extra fields are ignored
/// via `serde(default)` / the flatten escape hatch.
#[derive(Debug, Deserialize)]
struct RawEvent {
    /// `tracing-subscriber::fmt().json()` writes the event time under
    /// `timestamp` by default.
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    target: Option<String>,
    /// Structured `code = ...` field set by migrated `error!` sites.
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    severity: Option<String>,
    /// Event message — `fmt().flatten_event(true)` hoists this to top level.
    #[serde(default)]
    message: Option<String>,
}

/// Aggregated view of a signature group.
#[derive(Debug, Clone)]
struct SignatureGroup {
    signature: String,
    code: Option<String>,
    severity: Option<String>,
    target: String,
    message_sample: String,
    count: usize,
    first_seen: String,
    last_seen: String,
    first_seen_epoch: Option<i64>,
    last_seen_epoch: Option<i64>,
}

/// Configuration for the summary writer task.
#[derive(Debug, Clone)]
pub struct SummaryWriterConfig {
    /// Directory containing `errors.jsonl*` files. Typically
    /// `observability::ERRORS_JSONL_DIR`.
    pub errors_dir: PathBuf,
    /// How often to regenerate the summary.
    pub refresh_interval: Duration,
    /// How far back to look when grouping events.
    pub lookback_minutes: i64,
    /// Maximum number of signatures to render in the top table.
    pub top_signatures: usize,
}

impl SummaryWriterConfig {
    /// Sensible defaults matching the constants above.
    #[must_use]
    pub fn new(errors_dir: impl Into<PathBuf>) -> Self {
        Self {
            errors_dir: errors_dir.into(),
            refresh_interval: Duration::from_secs(DEFAULT_REFRESH_INTERVAL_SECS),
            lookback_minutes: DEFAULT_LOOKBACK_MINUTES,
            top_signatures: DEFAULT_TOP_SIGNATURES,
        }
    }
}

/// Spawns the summary writer as a dedicated background tokio task.
///
/// Returns the JoinHandle so the caller can `.abort()` on shutdown.
/// Failures inside the loop log a WARN but never halt — the summary is
/// an ancillary feature and must not affect trading.
pub fn spawn(config: SummaryWriterConfig) -> JoinHandle<()> {
    tokio::spawn(async move {
        info!(
            errors_dir = %config.errors_dir.display(),
            refresh_interval_secs = config.refresh_interval.as_secs(),
            lookback_minutes = config.lookback_minutes,
            "errors.summary.md writer started"
        );
        loop {
            tokio::time::sleep(config.refresh_interval).await;
            // File reads, JSON parsing and an fsync: on the blocking pool,
            // never on a shared tokio worker (O(1) sweep, 2026-10-03). One
            // config clone a minute.
            let job = config.clone();
            let outcome = tokio::task::spawn_blocking(move || regenerate_summary(&job))
                .await
                .unwrap_or_else(|join| Err(anyhow::anyhow!("summary task failed: {join}")));
            match outcome {
                Ok(groups) => {
                    metrics::counter!(METRIC_REFRESH_TOTAL).increment(1);
                    debug!(signatures = groups, "errors.summary.md refreshed");
                }
                Err(err) => {
                    metrics::counter!(METRIC_REFRESH_FAILED_TOTAL).increment(1);
                    warn!(
                        ?err,
                        errors_dir = %config.errors_dir.display(),
                        "errors.summary.md refresh failed — will retry next tick"
                    );
                }
            }
        }
    })
}

/// One-shot: scan errors.jsonl files, group events, write the summary.
///
/// Returns the number of signatures found (0 if no files or no events).
/// Public so it can be unit-tested without a tokio runtime.
pub fn regenerate_summary(config: &SummaryWriterConfig) -> Result<usize> {
    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let files = discover_jsonl_files_at(&config.errors_dir, now_epoch)?;
    let cutoff_epoch = now_epoch.saturating_sub(config.lookback_minutes.saturating_mul(60));

    let mut groups: HashMap<String, SignatureGroup> = HashMap::new();
    let mut stats = ScanStats::default();

    for path in files {
        // A file last written before the cutoff holds no event inside the
        // window (lines are appended in time order), so it is not read at
        // all. Bounds the work to the files of the lookback window instead of
        // every retained file (48 h) every minute (O(1) sweep, 2026-10-03).
        if file_last_written_before(&path, cutoff_epoch) {
            continue;
        }
        if let Err(err) = scan_file_tail(
            &path,
            MAX_TAIL_BYTES_PER_FILE,
            cutoff_epoch,
            &mut groups,
            &mut stats,
        ) {
            stats.unreadable_files = stats.unreadable_files.saturating_add(1);
            warn!(
                ?err,
                path = %path.display(),
                unreadable_files = stats.unreadable_files,
                "errors.jsonl read failed — summary is incomplete (no false-OK)"
            );
        }
    }

    let markdown = render_markdown(&groups, &stats, config, now_epoch);
    let out_path = config.errors_dir.join(SUMMARY_FILENAME);
    atomic_write(&out_path, &markdown)?;
    Ok(groups.len())
}

/// What one summary run could not show, written into the summary so a capped
/// or degraded run never reads as a complete one.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ScanStats {
    /// Files longer than the tail cap: only their last bytes were read.
    truncated_files: usize,
    /// Events of a new signature refused because the map was full.
    overflow_events: usize,
    /// Candidate `errors.jsonl*` files that could not be opened or read
    /// (permissions, symlink/FIFO refusal, I/O error). Surfaced loudly in the
    /// summary so read failures never turn into a false-OK zero-errors report.
    unreadable_files: usize,
}

/// Opens a candidate `errors.jsonl*` file read-only with `O_NOFOLLOW | O_NONBLOCK`
/// on Unix and verifies via `fstat` that it is a regular file (closing TOCTOU
/// symlink/FIFO swap races without blocking the blocking-pool thread).
fn open_jsonl_readonly(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "errors.jsonl path is not a regular file",
        ));
    }
    Ok(file)
}

/// Reads the last `max_tail_bytes` of `path` line by line and folds every
/// event inside the window into `groups`.
///
/// When the file is longer than the cap (`start > 0`), the reader inspects
/// `byte[start - 1]`: if `byte[start - 1] == b'\n'`, `start` lands cleanly at
/// the beginning of a complete JSONL record and that line is KEPT; only when
/// `byte[start - 1] != b'\n'` did the seek land mid-line, in which case the
/// partial first line is skipped. Lines go through one reused byte buffer, and
/// `take` bounds the total read, so memory is at most `max_tail_bytes`
/// whatever the file size. A line that is not UTF-8 or not JSON is skipped.
/// O(tail bytes) per file.
fn scan_file_tail(
    path: &Path,
    max_tail_bytes: u64,
    cutoff_epoch: i64,
    groups: &mut HashMap<String, SignatureGroup>,
    stats: &mut ScanStats,
) -> std::io::Result<()> {
    let mut file = open_jsonl_readonly(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max_tail_bytes);
    let mut skip_partial_first_line = false;
    if start > 0 {
        // Seek to `start - 1` and read the preceding byte: this simultaneously
        // checks whether `start` sits cleanly after a `\n` boundary AND leaves
        // the file cursor positioned at `start`.
        file.seek(SeekFrom::Start(start.saturating_sub(1)))?;
        let mut prev_byte = [0_u8; 1];
        file.read_exact(&mut prev_byte)?;
        skip_partial_first_line = prev_byte[0] != b'\n';
        stats.truncated_files = stats.truncated_files.saturating_add(1);
    }
    let mut reader = BufReader::new(file.take(max_tail_bytes));
    let mut line: Vec<u8> = Vec::new();
    if skip_partial_first_line {
        // The seek landed mid-line: the bytes up to the first newline belong
        // to an event we cannot read whole.
        reader.read_until(b'\n', &mut line)?;
    }
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<RawEvent>(text) else {
            continue;
        };
        record_event(event, cutoff_epoch, groups, stats);
    }
}

/// Folds one event into its signature group. An event with no parseable
/// timestamp is kept (better to show a suspicious event than hide it); a new
/// signature past [`MAX_SIGNATURES`] is counted in `stats`, not stored.
fn record_event(
    event: RawEvent,
    cutoff_epoch: i64,
    groups: &mut HashMap<String, SignatureGroup>,
    stats: &mut ScanStats,
) {
    let ts_epoch = event
        .timestamp
        .as_ref()
        .and_then(|s| parse_rfc3339_to_epoch(s));
    if let Some(ts) = ts_epoch
        && ts < cutoff_epoch
    {
        return;
    }
    let message = event.message.unwrap_or_default();
    let target = event.target.unwrap_or_default();
    let signature = signature_hash(&event.code, &target, &message);
    let timestamp_str = event.timestamp.unwrap_or_else(|| "unknown".to_string());
    if !groups.contains_key(&signature) && groups.len() >= MAX_SIGNATURES {
        stats.overflow_events = stats.overflow_events.saturating_add(1);
        return;
    }
    let entry = groups
        .entry(signature.clone())
        .or_insert_with(|| SignatureGroup {
            signature,
            code: event.code,
            severity: event.severity,
            target,
            message_sample: truncate(&message, 160),
            count: 0,
            first_seen: timestamp_str.clone(),
            last_seen: timestamp_str.clone(),
            first_seen_epoch: ts_epoch,
            last_seen_epoch: ts_epoch,
        });
    entry.count = entry.count.saturating_add(1);
    // Compare timestamps via parsed epoch seconds so sentinel "unknown"
    // never overwrites a real timestamp and mixed timezone offsets order
    // chronologically.
    if let Some(ts) = ts_epoch {
        if entry.first_seen_epoch.is_none_or(|cur| ts < cur) {
            entry.first_seen_epoch = Some(ts);
            entry.first_seen = timestamp_str.clone();
        }
        if entry.last_seen_epoch.is_none_or(|cur| ts > cur) {
            entry.last_seen_epoch = Some(ts);
            entry.last_seen = timestamp_str;
        }
    }
}

/// Number of hourly rolling filenames probed directly from the current IST
/// hour backwards (covers 48 IST hours as well as the current UTC hour and
/// last ~42 UTC hours in O(48) `lstat` calls without `read_dir`).
pub const DISCOVER_PROBE_HOURS: i64 = 48;

/// Strict filename validator for `errors.jsonl` or hourly-rotated
/// `errors.jsonl.YYYY-MM-DD-HH` (validating digit positions and calendar/hour
/// bounds). Rejects `.tmp`, `.bak`, subdirs, symlinks, and traversal tokens.
#[must_use]
pub fn is_valid_errors_jsonl_filename(name: &str) -> bool {
    if name == "errors.jsonl" {
        return true;
    }
    let Some(suffix) = name.strip_prefix("errors.jsonl.") else {
        return false;
    };
    let b = suffix.as_bytes();
    if b.len() != 13 || b[4] != b'-' || b[7] != b'-' || b[10] != b'-' {
        return false;
    }
    if !b
        .iter()
        .enumerate()
        .all(|(i, c)| matches!(i, 4 | 7 | 10) || c.is_ascii_digit())
    {
        return false;
    }
    let month: u8 = suffix[5..7].parse().unwrap_or(0);
    let day: u8 = suffix[8..10].parse().unwrap_or(0);
    let hour: u8 = suffix[11..13].parse().unwrap_or(u8::MAX);
    (1..=12).contains(&month) && (1..=31).contains(&day) && hour <= 23
}

/// True only when the file's modification time is known and earlier than
/// `cutoff_epoch`. An unreadable time reads as "maybe recent", so the file is
/// still scanned (never hides an event).
fn file_last_written_before(path: &Path, cutoff_epoch: i64) -> bool {
    fs::symlink_metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .is_some_and(|written| written < cutoff_epoch)
}

/// O(48) direct probe over the last [`DISCOVER_PROBE_HOURS`] IST hour
/// `errors.jsonl.YYYY-MM-DD-HH` filenames (plus bare `errors.jsonl` fallback)
/// without an unbounded or capped `read_dir` scan that can miss the active
/// hour when thousands of unrelated files exist in `dir` (Wave-33).
///
/// Returned newest-first; only regular non-symlink files are included.
pub fn discover_jsonl_files_at(dir: &Path, now_epoch: i64) -> Result<Vec<PathBuf>> {
    match fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => anyhow::bail!("errors_dir is not a directory: {}", dir.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("metadata {}", dir.display())),
    }

    let mut files: Vec<PathBuf> = Vec::new();
    let ist = tickvault_common::trading_calendar::ist_offset();
    if let Some(now_utc) = chrono::DateTime::from_timestamp(now_epoch, 0) {
        let now_ist = now_utc.with_timezone(&ist);
        for hours_ago in 0..DISCOVER_PROBE_HOURS {
            let Some(ts) = now_ist.checked_sub_signed(chrono::TimeDelta::hours(hours_ago)) else {
                continue;
            };
            let name = format!("errors.jsonl.{}", ts.format("%Y-%m-%d-%H"));
            if !is_valid_errors_jsonl_filename(&name) {
                continue;
            }
            let path = dir.join(&name);
            if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file()) {
                files.push(path);
            }
        }
    }
    let bare = dir.join("errors.jsonl");
    if is_valid_errors_jsonl_filename("errors.jsonl")
        && fs::symlink_metadata(&bare).is_ok_and(|meta| meta.file_type().is_file())
    {
        files.push(bare);
    }
    files.sort();
    files.reverse();
    Ok(files)
}

#[cfg(test)]
fn discover_jsonl_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    discover_jsonl_files_at(dir, now_epoch)
}

/// Short, stable hash of (code, target, message). 16 hex chars.
///
/// Uses a constant seed so output is reproducible across processes.
/// `sha256` would be nicer but adds a dep; `std::hash::DefaultHasher`
/// would change across compiler versions. A small hand-rolled FNV-1a
/// gives us 64 bits, plenty for deduplication at this volume.
fn signature_hash(code: &Option<String>, target: &str, message: &str) -> String {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash: u64 = FNV_OFFSET;
    let mut feed = |s: &str| {
        for byte in s.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    };
    if let Some(c) = code {
        feed(c);
    }
    feed("|");
    feed(target);
    feed("|");
    // Only hash the first 160 chars of the message so trailing variable
    // data (timestamps, IDs) doesn't explode the signature space.
    feed(&truncate(message, 160));
    format!("{hash:016x}")
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect()
}

/// Best-effort RFC3339 → epoch-seconds parse. Returns None on error.
fn parse_rfc3339_to_epoch(ts: &str) -> Option<i64> {
    // tracing-subscriber's JSON formatter emits RFC3339-ish with nanos:
    // "2026-04-18T09:45:11.123456789Z" or "2026-04-18T15:15:11.123+05:30".
    // chrono can parse both.
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.timestamp())
}

/// Renders the groups as Claude-readable markdown.
fn render_markdown(
    groups: &HashMap<String, SignatureGroup>,
    stats: &ScanStats,
    config: &SummaryWriterConfig,
    now_epoch: i64,
) -> String {
    let mut sorted: Vec<&SignatureGroup> = groups.values().collect();
    sorted.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.signature.cmp(&b.signature))
    });

    let mut out = String::new();
    out.push_str("# tickvault — errors.summary.md\n\n");
    out.push_str(&format!(
        "Generated at epoch **{now_epoch}** (UTC).  \
         Lookback window: last **{}** minutes.  \
         Source: `data/logs/machine/errors.jsonl.*`\n\n",
        config.lookback_minutes
    ));

    if stats.unreadable_files > 0 {
        out.push_str(&format!(
            "**WARNING — Unreadable files:** {} file(s) could not be read; \
             errors in those files are NOT included in this summary.\n\n",
            stats.unreadable_files,
        ));
    }
    if stats.truncated_files > 0 {
        out.push_str(&format!(
            "**Partial read:** {} file(s) were larger than {} MiB; only their last {} MiB \
             were read, so earlier events in them are not counted.\n\n",
            stats.truncated_files,
            MAX_TAIL_BYTES_PER_FILE / (1024 * 1024),
            MAX_TAIL_BYTES_PER_FILE / (1024 * 1024),
        ));
    }
    if stats.overflow_events > 0 {
        out.push_str(&format!(
            "**Signature cap reached:** {} event(s) of signatures beyond the first {} \
             were counted but not listed.\n\n",
            stats.overflow_events, MAX_SIGNATURES,
        ));
    }

    if sorted.is_empty() {
        if stats.unreadable_files > 0 {
            out.push_str(&format!(
                "**Incomplete scan:** 0 readable ERROR-level events in the lookback window, \
                 but {} file(s) were unreadable.\n",
                stats.unreadable_files,
            ));
        } else {
            out.push_str("**Zero ERROR-level events in the lookback window.**\n");
        }
        return out;
    }

    out.push_str(&format!(
        "## Top {} active error signatures\n\n",
        config.top_signatures.min(sorted.len())
    ));
    out.push_str(
        "| # | signature | code | severity | count | target | first_seen | last_seen | message |\n",
    );
    out.push_str(
        "|---|-----------|------|----------|-------|--------|------------|-----------|---------|\n",
    );
    for (idx, group) in sorted.iter().take(config.top_signatures).enumerate() {
        out.push_str(&format!(
            "| {} | `{}` | {} | {} | {} | `{}` | {} | {} | {} |\n",
            idx + 1,
            group.signature,
            escape_md(group.code.as_deref().unwrap_or("-")),
            escape_md(group.severity.as_deref().unwrap_or("-")),
            group.count,
            escape_md(&group.target),
            escape_md(&group.first_seen),
            escape_md(&group.last_seen),
            escape_md(&group.message_sample),
        ));
    }

    // Novel = count == 1 AND signature only appears in the lookback window.
    // We approximate "novel" here as single-occurrence — the persistent
    // triage state tracker in Phase 6 will upgrade this to "never seen
    // before across all time".
    let novel: Vec<&&SignatureGroup> = sorted.iter().filter(|g| g.count == 1).collect();
    if !novel.is_empty() {
        out.push_str("\n## Novel signatures (single occurrence in window)\n\n");
        for group in novel {
            out.push_str(&format!(
                "- `{}` — {} — {}\n",
                group.signature,
                escape_md(group.code.as_deref().unwrap_or("(no code)")),
                escape_md(&group.message_sample)
            ));
        }
        out.push('\n');
    }

    out.push_str("\n---\n");
    out.push_str("Refresh interval: ");
    out.push_str(&format!("{}s", config.refresh_interval.as_secs()));
    out.push_str(".  ");
    out.push_str("Writer: `crates/core/src/notification/summary_writer.rs`.\n");
    out
}

fn escape_md(s: &str) -> String {
    s.replace('|', "\\|").replace(['\r', '\n'], " ")
}

/// Atomic write: `{path}.tmp` → rename → `{path}`.
///
/// 2026-04-24 audit finding #7: previously `f.sync_all().ok()` silently
/// discarded the flush-to-disk error. After a hard poweroff the rename
/// could promote a partially-flushed file, and `errors.summary.md` is
/// part of the zero-touch triage chain (see observability-architecture.md)
/// so silent staleness matters. The sync error now propagates via `?` so
/// the caller can retry on the next 60s tick instead of shipping a
/// potentially-unflushed file to the rename step.
fn atomic_write(path: &Path, contents: &str) -> Result<()> {
    let tmp = path.with_extension("md.tmp");
    {
        let mut f = fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(contents.as_bytes())
            .with_context(|| format!("write {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("sync_all {}", tmp.display()))?;
    }
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_spawn_summary_writer_produces_output_file() {
        let tmp = std::env::temp_dir().join(format!(
            "tv-spawn-smoke-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("mkdir: {e}"));

        let cfg = SummaryWriterConfig {
            errors_dir: tmp.clone(),
            refresh_interval: Duration::from_millis(50),
            lookback_minutes: DEFAULT_LOOKBACK_MINUTES,
            top_signatures: DEFAULT_TOP_SIGNATURES,
        };
        let handle = spawn(cfg);

        // Poll for the first refresh instead of sleeping a fixed 200 ms:
        // on a loaded CI runner the first tick can land later, and this
        // test passed only on retry in CI (2026-10-05). The file is
        // written by rename, so a non-empty read is a complete one.
        let summary_path = tmp.join(SUMMARY_FILENAME);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut body = String::new();
        while tokio::time::Instant::now() < deadline {
            body = fs::read_to_string(&summary_path).unwrap_or_default();
            if !body.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Summary file should now exist — spawn drove regenerate_summary
        // at least once via the interval tick.
        assert!(
            summary_path.exists(),
            "spawn() should have produced {} within 10s",
            summary_path.display()
        );
        // Content should include either the empty marker or a populated
        // table — both indicate the writer ran.
        assert!(
            !body.is_empty(),
            "summary file produced by spawn() must not be empty"
        );

        handle.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn constants_are_stable() {
        assert_eq!(SUMMARY_FILENAME, "errors.summary.md");
        assert_eq!(DEFAULT_REFRESH_INTERVAL_SECS, 60);
        assert_eq!(DEFAULT_LOOKBACK_MINUTES, 15);
        assert_eq!(DEFAULT_TOP_SIGNATURES, 10);
    }

    #[test]
    fn config_new_populates_defaults() {
        let cfg = SummaryWriterConfig::new("/tmp/foo");
        assert_eq!(cfg.errors_dir, PathBuf::from("/tmp/foo"));
        assert_eq!(cfg.refresh_interval, Duration::from_secs(60));
        assert_eq!(cfg.lookback_minutes, 15);
        assert_eq!(cfg.top_signatures, 10);
    }

    #[test]
    fn signature_hash_is_deterministic() {
        let a = signature_hash(&Some("I-P1-11".to_string()), "module", "msg");
        let b = signature_hash(&Some("I-P1-11".to_string()), "module", "msg");
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn signature_hash_discriminates_on_code() {
        let a = signature_hash(&Some("A".to_string()), "m", "x");
        let b = signature_hash(&Some("B".to_string()), "m", "x");
        assert_ne!(a, b);
    }

    #[test]
    fn signature_hash_discriminates_on_message() {
        let a = signature_hash(&None, "m", "alpha");
        let b = signature_hash(&None, "m", "beta");
        assert_ne!(a, b);
    }

    #[test]
    fn truncate_preserves_short_strings() {
        assert_eq!(truncate("short", 160), "short");
    }

    #[test]
    fn truncate_shortens_long_strings() {
        let input = "x".repeat(200);
        let result = truncate(&input, 160);
        assert_eq!(result.len(), 160);
    }

    #[test]
    fn parse_rfc3339_handles_utc() {
        let epoch = parse_rfc3339_to_epoch("2026-04-18T09:45:11Z");
        assert!(epoch.is_some());
    }

    #[test]
    fn parse_rfc3339_handles_offset() {
        let epoch = parse_rfc3339_to_epoch("2026-04-18T15:15:11+05:30");
        assert!(epoch.is_some());
    }

    #[test]
    fn parse_rfc3339_returns_none_on_garbage() {
        assert!(parse_rfc3339_to_epoch("not a timestamp").is_none());
    }

    #[test]
    fn regenerate_summary_with_no_files_writes_empty_message() {
        let tmp = std::env::temp_dir().join(format!("tv-summary-none-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("mkdir: {e}"));
        let cfg = SummaryWriterConfig::new(&tmp);
        let count = regenerate_summary(&cfg).unwrap_or_else(|e| panic!("regen: {e}"));
        assert_eq!(count, 0);

        let out = fs::read_to_string(tmp.join(SUMMARY_FILENAME))
            .unwrap_or_else(|e| panic!("read summary: {e}"));
        assert!(out.contains("Zero ERROR-level events"));

        let _ = fs::remove_dir_all(&tmp);
    }

    fn recent_ist_hour_filename(hours_ago: i64) -> String {
        let ist = tickvault_common::trading_calendar::ist_offset();
        let ts = chrono::Utc::now().with_timezone(&ist) - chrono::TimeDelta::hours(hours_ago);
        format!("errors.jsonl.{}", ts.format("%Y-%m-%d-%H"))
    }

    #[test]
    fn regenerate_summary_groups_duplicate_events() {
        let tmp = std::env::temp_dir().join(format!("tv-summary-dups-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("mkdir: {e}"));

        // Use timestamp inside the lookback window.
        let now = chrono::Utc::now();
        let ts = now.to_rfc3339();
        let jsonl = format!(
            r#"{{"timestamp":"{ts}","level":"ERROR","target":"t::a","code":"I-P1-11","severity":"medium","message":"collision A"}}
{{"timestamp":"{ts}","level":"ERROR","target":"t::a","code":"I-P1-11","severity":"medium","message":"collision A"}}
{{"timestamp":"{ts}","level":"ERROR","target":"t::b","code":"DH-904","severity":"high","message":"rate limit"}}
"#
        );
        fs::write(tmp.join(recent_ist_hour_filename(0)), &jsonl)
            .unwrap_or_else(|e| panic!("write jsonl: {e}"));

        let cfg = SummaryWriterConfig::new(&tmp);
        let count = regenerate_summary(&cfg).unwrap_or_else(|e| panic!("regen: {e}"));
        assert_eq!(count, 2, "two distinct signatures expected");

        let out = fs::read_to_string(tmp.join(SUMMARY_FILENAME))
            .unwrap_or_else(|e| panic!("read summary: {e}"));
        assert!(out.contains("I-P1-11"));
        assert!(out.contains("DH-904"));
        assert!(out.contains("collision A"));
        // Count column should show 2 for the duplicate.
        assert!(out.contains("| 2 |"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn regenerate_summary_filters_out_events_older_than_lookback() {
        let tmp = std::env::temp_dir().join(format!("tv-summary-oldfilter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("mkdir: {e}"));

        // 1 hour ago — outside the 15-minute default lookback.
        let old = (chrono::Utc::now() - chrono::TimeDelta::hours(1)).to_rfc3339();
        let jsonl = format!(
            r#"{{"timestamp":"{old}","level":"ERROR","target":"t","code":"X","message":"old"}}
"#
        );
        fs::write(tmp.join(recent_ist_hour_filename(0)), &jsonl)
            .unwrap_or_else(|e| panic!("write: {e}"));

        let cfg = SummaryWriterConfig::new(&tmp);
        let count = regenerate_summary(&cfg).unwrap_or_else(|e| panic!("regen: {e}"));
        assert_eq!(count, 0, "old events must be filtered out");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn regenerate_summary_skips_a_file_last_written_before_the_window() {
        let tmp = std::env::temp_dir().join(format!("tv-summary-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("mkdir: {e}"));

        // The event carries no timestamp, which the scan includes
        // conservatively when it reads the file. The file itself was last
        // written two hours ago, so it is not read at all.
        let path = tmp.join(recent_ist_hour_filename(1));
        fs::write(
            &path,
            "{\"level\":\"ERROR\",\"target\":\"t\",\"code\":\"X\",\"message\":\"stale\"}\n",
        )
        .unwrap_or_else(|e| panic!("write: {e}"));
        let cfg = SummaryWriterConfig::new(&tmp);
        assert_eq!(
            regenerate_summary(&cfg).unwrap_or_else(|e| panic!("regen: {e}")),
            1,
            "a fresh file is read"
        );
        let two_hours_ago = SystemTime::now() - Duration::from_secs(2 * 3600);
        fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(two_hours_ago))
            .unwrap_or_else(|e| panic!("set mtime: {e}"));
        assert_eq!(
            regenerate_summary(&cfg).unwrap_or_else(|e| panic!("regen: {e}")),
            0,
            "a file last written before the window is skipped"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn regenerate_summary_is_idempotent() {
        let tmp = std::env::temp_dir().join(format!("tv-summary-idem-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("mkdir: {e}"));

        let cfg = SummaryWriterConfig::new(&tmp);
        let a = regenerate_summary(&cfg).unwrap_or_else(|e| panic!("regen a: {e}"));
        let b = regenerate_summary(&cfg).unwrap_or_else(|e| panic!("regen b: {e}"));
        assert_eq!(a, b);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn regenerate_summary_handles_missing_dir() {
        let tmp = std::env::temp_dir().join(format!("tv-summary-missing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);

        let cfg = SummaryWriterConfig::new(&tmp);
        // Missing dir -> discover returns 0 files, then atomic write into the
        // non-existent directory must return Err (never silently succeed or panic).
        let result = regenerate_summary(&cfg);
        assert!(result.is_err(), "writing into missing dir must return Err");
    }

    #[test]
    fn escape_md_escapes_pipes() {
        assert_eq!(escape_md("a|b"), "a\\|b");
    }

    #[test]
    fn escape_md_collapses_newlines() {
        assert_eq!(escape_md("line1\nline2"), "line1 line2");
    }

    #[test]
    fn test_metric_names_are_canonical() {
        // Grafana panels + Prometheus alert rules reference these exact
        // strings. Renaming would silently break downstream monitoring.
        assert_eq!(METRIC_REFRESH_TOTAL, "tv_errors_summary_refresh_total");
        assert_eq!(
            METRIC_REFRESH_FAILED_TOTAL,
            "tv_errors_summary_refresh_failed_total"
        );
    }

    /// Regression: production logs emit timestamps like
    /// `2026-04-21T20:55:26.375979+05:30` (microsecond precision, IST
    /// offset). The parser must accept this exact shape, or every event
    /// ends up in the "no-timestamp" fallback bucket and the lookback
    /// filter becomes a no-op.
    #[test]
    fn parse_rfc3339_handles_microsecond_ist_offset_from_prod_logs() {
        let sample = "2026-04-21T20:55:26.375979+05:30";
        let epoch = parse_rfc3339_to_epoch(sample);
        assert!(epoch.is_some(), "prod-format timestamp {sample} must parse");
        // Independently compute expected epoch via chrono — if both
        // paths agree, the parser is honoring the +05:30 offset (not
        // silently treating the value as UTC, which would shift it by
        // 19800 seconds).
        let expected = chrono::DateTime::parse_from_rfc3339(sample)
            .unwrap_or_else(|e| panic!("reference parse failed: {e}"))
            .timestamp();
        assert_eq!(epoch.unwrap_or(0), expected);
    }

    #[test]
    fn regenerate_summary_accepts_production_timestamp_format() {
        // End-to-end regression: a JSONL line with the exact timestamp
        // format the running system emits must be grouped (not filtered
        // out for unparseable timestamp).
        let tmp = std::env::temp_dir().join(format!("tv-summary-prodts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("mkdir: {e}"));

        // Timestamp = now, in microsecond+IST format, inside lookback.
        let now = chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(19800).unwrap());
        let ts = now.format("%Y-%m-%dT%H:%M:%S%.6f%:z").to_string();
        let jsonl = format!(
            r#"{{"timestamp":"{ts}","level":"ERROR","target":"tickvault_core::notification::summary_writer","code":"I-P1-11","severity":"medium","message":"prod-format regression"}}
"#
        );
        fs::write(tmp.join(recent_ist_hour_filename(0)), &jsonl)
            .unwrap_or_else(|e| panic!("write jsonl: {e}"));

        let cfg = SummaryWriterConfig::new(&tmp);
        let count = regenerate_summary(&cfg).unwrap_or_else(|e| panic!("regen: {e}"));
        assert_eq!(count, 1, "prod-format event must be grouped, not dropped");

        let out = fs::read_to_string(tmp.join(SUMMARY_FILENAME))
            .unwrap_or_else(|e| panic!("read summary: {e}"));
        assert!(out.contains("I-P1-11"), "signature code must appear");
        assert!(
            out.contains("prod-format regression"),
            "message sample must appear"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn atomic_write_overwrites_existing_file() {
        let tmp = std::env::temp_dir().join(format!("tv-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("mkdir: {e}"));
        let path = tmp.join(SUMMARY_FILENAME);

        atomic_write(&path, "first").unwrap_or_else(|e| panic!("first write: {e}"));
        atomic_write(&path, "second").unwrap_or_else(|e| panic!("second write: {e}"));
        let got = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read: {e}"));
        assert_eq!(got, "second");

        let _ = fs::remove_dir_all(&tmp);
    }

    fn event_line(code: &str, message: &str) -> String {
        let ts = chrono::Utc::now().to_rfc3339();
        format!(
            r#"{{"timestamp":"{ts}","level":"ERROR","target":"t::j4","code":"{code}","message":"{message}"}}"#
        )
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tv-summary-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir: {e}"));
        dir
    }

    #[test]
    fn test_scan_file_tail_reads_only_the_tail_and_drops_the_partial_first_line() {
        // Audit J4: a file larger than the cap is read from `len - cap`; the
        // events before the tail are not read, and the line the seek cut in
        // half is dropped rather than parsed as garbage.
        let dir = scratch_dir("tail");
        let head = event_line("HEAD-01", "early event");
        let tail = event_line("TAIL-01", "late event");
        let body = format!("{head}\n{head}\n{head}\n{tail}\n");
        let path = dir.join("errors.jsonl.2099-01-01-00");
        fs::write(&path, &body).unwrap_or_else(|e| panic!("write: {e}"));

        // A cap that lands inside the third head line.
        let cap = (tail.len() + 1 + head.len() / 2) as u64;
        let mut groups = HashMap::new();
        let mut stats = ScanStats::default();
        scan_file_tail(&path, cap, 0, &mut groups, &mut stats)
            .unwrap_or_else(|e| panic!("scan: {e}"));

        assert_eq!(stats.truncated_files, 1);
        assert_eq!(groups.len(), 1, "only the tail event is read: {groups:?}");
        let only = groups
            .values()
            .next()
            .unwrap_or_else(|| panic!("one group"));
        assert_eq!(only.code.as_deref(), Some("TAIL-01"));
        assert_eq!(only.count, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_scan_file_tail_reads_a_small_file_whole_without_marking_it_truncated() {
        let dir = scratch_dir("whole");
        let line = event_line("WHOLE-01", "small file");
        let path = dir.join("errors.jsonl.2099-01-01-00");
        fs::write(&path, format!("{line}\n{line}\n")).unwrap_or_else(|e| panic!("write: {e}"));
        let mut groups = HashMap::new();
        let mut stats = ScanStats::default();
        scan_file_tail(&path, MAX_TAIL_BYTES_PER_FILE, 0, &mut groups, &mut stats)
            .unwrap_or_else(|e| panic!("scan: {e}"));
        assert_eq!(stats, ScanStats::default());
        assert_eq!(groups.values().map(|g| g.count).sum::<usize>(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_signature_map_is_capped_and_overflow_is_counted_and_rendered() {
        // Audit J4: the map never grows past MAX_SIGNATURES; an event of a
        // known signature still counts, a new one is counted as overflow.
        let mut groups = HashMap::new();
        let mut stats = ScanStats::default();
        let make = |code: String| RawEvent {
            timestamp: None,
            target: Some("t::cap".to_string()),
            code: Some(code),
            severity: None,
            message: Some("cap".to_string()),
        };
        for i in 0..MAX_SIGNATURES + 7 {
            record_event(make(format!("C-{i}")), 0, &mut groups, &mut stats);
        }
        // A repeat of a stored signature is still counted in its group.
        record_event(make("C-0".to_string()), 0, &mut groups, &mut stats);

        assert_eq!(groups.len(), MAX_SIGNATURES);
        assert_eq!(stats.overflow_events, 7);
        let repeat = signature_hash(&Some("C-0".to_string()), "t::cap", "cap");
        assert_eq!(groups.get(&repeat).map(|g| g.count), Some(2));

        let cfg = SummaryWriterConfig::new("/tmp/unused");
        let md = render_markdown(&groups, &stats, &cfg, 0);
        assert!(md.contains("Signature cap reached"), "{md}");
        assert!(md.contains("7 event(s)"));
    }

    #[test]
    fn test_render_markdown_names_a_partial_read() {
        let stats = ScanStats {
            truncated_files: 2,
            overflow_events: 0,
            unreadable_files: 0,
        };
        let cfg = SummaryWriterConfig::new("/tmp/unused");
        let md = render_markdown(&HashMap::new(), &stats, &cfg, 0);
        assert!(md.contains("Partial read:** 2 file(s)"), "{md}");
        assert!(
            md.contains("larger than 8 MiB; only their last 8 MiB"),
            "partial read banner must report exact 8 MiB tail cap: {md}"
        );
        assert!(md.contains("Zero ERROR-level events"));
    }

    #[test]
    fn test_max_tail_bytes_per_file_is_exact_8_mib() {
        assert_eq!(MAX_TAIL_BYTES_PER_FILE, 8_388_608);
    }

    #[test]
    fn test_scan_file_tail_preserves_complete_line_after_newline_and_drops_mid_line() {
        let dir = scratch_dir("cut-valid");
        let early = event_line("EARLY-01", "before tail");
        let cut_valid = event_line("CUT-01", "valid json right at seek offset");
        let tail = event_line("TAIL-01", "surviving tail event");
        let body = format!("{early}\n{cut_valid}\n{tail}\n");
        let path = dir.join("errors.jsonl.2099-01-01-00");
        fs::write(&path, &body).unwrap_or_else(|e| panic!("write: {e}"));

        // Seek lands right after `\n` (`start == early.len() + 1 > 0`):
        // byte[start - 1] == b'\n', so `cut_valid` is a complete record and
        // MUST NOT be dropped (Wave-33 boundary fix).
        let exact_boundary_cap = (cut_valid.len() + 1 + tail.len() + 1) as u64;
        let mut groups = HashMap::new();
        let mut stats = ScanStats::default();
        scan_file_tail(&path, exact_boundary_cap, 0, &mut groups, &mut stats)
            .unwrap_or_else(|e| panic!("scan: {e}"));
        assert_eq!(stats.truncated_files, 1);
        assert_eq!(
            groups.len(),
            2,
            "complete record right after \\n must be kept alongside tail: {groups:?}"
        );

        // Seek lands 1 byte INSIDE `cut_valid` (`byte[start - 1] == b'{' != b'\n'`):
        // partial first line MUST be dropped, keeping only `TAIL-01`.
        let mid_line_cap = (cut_valid.len() + tail.len() + 1) as u64;
        let mut mid_groups = HashMap::new();
        let mut mid_stats = ScanStats::default();
        scan_file_tail(&path, mid_line_cap, 0, &mut mid_groups, &mut mid_stats)
            .unwrap_or_else(|e| panic!("scan mid: {e}"));
        assert_eq!(mid_stats.truncated_files, 1);
        assert_eq!(
            mid_groups.len(),
            1,
            "mid-line partial record must be dropped: {mid_groups:?}"
        );
        assert_eq!(
            mid_groups.values().next().and_then(|g| g.code.as_deref()),
            Some("TAIL-01")
        );

        // Exact-size cap (`len == max_tail_bytes` => `start == 0`) reads whole without truncation.
        let mut whole_groups = HashMap::new();
        let mut whole_stats = ScanStats::default();
        scan_file_tail(
            &path,
            body.len() as u64,
            0,
            &mut whole_groups,
            &mut whole_stats,
        )
        .unwrap_or_else(|e| panic!("scan whole: {e}"));
        assert_eq!(whole_stats, ScanStats::default());
        assert_eq!(whole_groups.len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_record_event_cutoff_boundary_and_out_of_order_first_last_seen() {
        let cutoff_ts = "2026-04-18T10:00:00Z";
        let cutoff_epoch = parse_rfc3339_to_epoch(cutoff_ts).expect("valid rfc3339");
        let make = |ts: &str, code: &str| RawEvent {
            timestamp: Some(ts.to_string()),
            target: Some("t::boundary".to_string()),
            code: Some(code.to_string()),
            severity: Some("high".to_string()),
            message: Some("same msg".to_string()),
        };

        // ts == cutoff_epoch - 1 is excluded; ts == cutoff_epoch is included.
        let mut groups = HashMap::new();
        let mut stats = ScanStats::default();
        record_event(
            make("2026-04-18T09:59:59Z", "OLD-01"),
            cutoff_epoch,
            &mut groups,
            &mut stats,
        );
        assert!(groups.is_empty(), "event 1s before cutoff must be excluded");

        record_event(
            make(cutoff_ts, "EQ-01"),
            cutoff_epoch,
            &mut groups,
            &mut stats,
        );
        assert_eq!(
            groups.len(),
            1,
            "event at exact cutoff_epoch must be included"
        );

        // Out-of-order timestamps (t2, t1, t3) must compute exact first_seen=t1, last_seen=t3.
        let mut ooo_groups = HashMap::new();
        let mut ooo_stats = ScanStats::default();
        let t1 = "2026-04-18T10:00:01Z";
        let t2 = "2026-04-18T10:00:02Z";
        let t3 = "2026-04-18T10:00:03Z";
        record_event(
            make(t2, "OOO-01"),
            cutoff_epoch,
            &mut ooo_groups,
            &mut ooo_stats,
        );
        record_event(
            make(t1, "OOO-01"),
            cutoff_epoch,
            &mut ooo_groups,
            &mut ooo_stats,
        );
        record_event(
            make(t3, "OOO-01"),
            cutoff_epoch,
            &mut ooo_groups,
            &mut ooo_stats,
        );

        assert_eq!(ooo_groups.len(), 1);
        let group = ooo_groups.values().next().expect("one group");
        assert_eq!(group.count, 3);
        assert_eq!(group.first_seen, t1);
        assert_eq!(group.last_seen, t3);
    }

    #[test]
    fn test_file_last_written_before_exact_mtime_boundary() {
        let dir = scratch_dir("mtime-exact");
        let path = dir.join("errors.jsonl.2099-01-01-00");
        fs::write(&path, "{}\n").unwrap_or_else(|e| panic!("write: {e}"));

        let mtime_secs = i64::try_from(
            fs::metadata(&path)
                .and_then(|m| m.modified())
                .expect("mtime")
                .duration_since(UNIX_EPOCH)
                .expect("post-epoch")
                .as_secs(),
        )
        .expect("fits i64");

        assert!(
            !file_last_written_before(&path, mtime_secs),
            "mtime == cutoff_epoch must NOT be skipped"
        );
        assert!(
            !file_last_written_before(&path, mtime_secs - 1),
            "mtime > cutoff_epoch must NOT be skipped"
        );
        assert!(
            file_last_written_before(&path, mtime_secs + 1),
            "mtime < cutoff_epoch MUST be skipped"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_discover_jsonl_files_missing_dir_ok_empty_regular_file_err_and_newest_first() {
        let dir = scratch_dir("discover");
        let missing = dir.join("does-not-exist");
        let empty = discover_jsonl_files(&missing).expect("missing dir returns Ok(vec![])");
        assert!(empty.is_empty());

        let regular_file = dir.join("not-a-directory");
        fs::write(&regular_file, "plain").unwrap_or_else(|e| panic!("write: {e}"));
        assert!(
            discover_jsonl_files(&regular_file).is_err(),
            "non-directory errors_dir path must propagate Err"
        );

        let older = dir.join(recent_ist_hour_filename(2));
        let newer = dir.join(recent_ist_hour_filename(1));
        let unrelated = dir.join("other.log");
        fs::write(&older, "").unwrap_or_else(|e| panic!("write: {e}"));
        fs::write(&newer, "").unwrap_or_else(|e| panic!("write: {e}"));
        fs::write(&unrelated, "").unwrap_or_else(|e| panic!("write: {e}"));

        let found = discover_jsonl_files(&dir).expect("discover existing dir");
        assert_eq!(found, vec![newer, older]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_render_markdown_default_banners_absent_and_novel_signatures_filtering() {
        let cfg = SummaryWriterConfig::new("/tmp/unused");

        // Default stats: neither Partial read nor Signature cap reached banner appears.
        let empty_md = render_markdown(&HashMap::new(), &ScanStats::default(), &cfg, 100);
        assert!(!empty_md.contains("**Partial read:**"), "{empty_md}");
        assert!(
            !empty_md.contains("**Signature cap reached:**"),
            "{empty_md}"
        );
        assert!(!empty_md.contains("## Novel signatures"), "{empty_md}");

        let make_group = |sig: &str, code: &str, count: usize| SignatureGroup {
            signature: sig.to_string(),
            code: Some(code.to_string()),
            severity: Some("high".to_string()),
            target: "t::md".to_string(),
            message_sample: format!("msg {code}"),
            count,
            first_seen: "2026-04-18T10:00:00Z".to_string(),
            last_seen: "2026-04-18T10:05:00Z".to_string(),
            first_seen_epoch: Some(1_776_506_400),
            last_seen_epoch: Some(1_776_506_700),
        };

        // Mixed DUP-01 (count 2) and NOVEL-01 (count 1).
        let mut mixed = HashMap::new();
        mixed.insert("aaaa".to_string(), make_group("aaaa", "DUP-01", 2));
        mixed.insert("bbbb".to_string(), make_group("bbbb", "NOVEL-01", 1));
        let mixed_md = render_markdown(&mixed, &ScanStats::default(), &cfg, 200);
        assert!(!mixed_md.contains("**Partial read:**"), "{mixed_md}");
        assert!(
            !mixed_md.contains("**Signature cap reached:**"),
            "{mixed_md}"
        );
        assert!(mixed_md.contains("| 1 | `aaaa` | DUP-01 |"), "{mixed_md}");
        assert!(mixed_md.contains("| 2 | `bbbb` | NOVEL-01 |"), "{mixed_md}");
        let (_, novel_section) = mixed_md
            .split_once("## Novel signatures (single occurrence in window)")
            .expect("Novel signatures section must be rendered when a count==1 group exists");
        assert!(novel_section.contains("NOVEL-01"), "{novel_section}");
        assert!(!novel_section.contains("DUP-01"), "{novel_section}");

        // Only count > 1 groups -> Novel signatures section must be absent.
        let mut dups_only = HashMap::new();
        dups_only.insert("aaaa".to_string(), make_group("aaaa", "DUP-01", 2));
        let dups_md = render_markdown(&dups_only, &ScanStats::default(), &cfg, 200);
        assert!(
            !dups_md.contains("## Novel signatures"),
            "Novel signatures section must be absent when no group has count == 1: {dups_md}"
        );
    }

    #[test]
    fn test_record_event_orders_timestamps_by_epoch_and_never_lets_unknown_overwrite() {
        let mut groups = HashMap::new();
        let mut stats = ScanStats::default();
        let cutoff = 1_776_500_000;

        // First event has missing timestamp -> starts as "unknown"
        record_event(
            RawEvent {
                timestamp: None,
                target: Some("t::ts".into()),
                code: Some("TS-01".into()),
                severity: Some("high".into()),
                message: Some("same error".into()),
            },
            cutoff,
            &mut groups,
            &mut stats,
        );
        // Second event has a real IST timestamp (09:45:11Z) -> replaces "unknown"
        record_event(
            RawEvent {
                timestamp: Some("2026-04-18T15:15:11+05:30".into()),
                target: Some("t::ts".into()),
                code: Some("TS-01".into()),
                severity: Some("high".into()),
                message: Some("same error".into()),
            },
            cutoff,
            &mut groups,
            &mut stats,
        );
        // Third event has an EARLIER UTC timestamp (09:45:10Z) despite lex-comparison
        // against "+05:30" string: epoch compare must pick 09:45:10Z as first_seen.
        record_event(
            RawEvent {
                timestamp: Some("2026-04-18T09:45:10Z".into()),
                target: Some("t::ts".into()),
                code: Some("TS-01".into()),
                severity: Some("high".into()),
                message: Some("same error".into()),
            },
            cutoff,
            &mut groups,
            &mut stats,
        );
        // Fourth event has missing timestamp ("unknown") -> must NOT overwrite last_seen!
        record_event(
            RawEvent {
                timestamp: None,
                target: Some("t::ts".into()),
                code: Some("TS-01".into()),
                severity: Some("high".into()),
                message: Some("same error".into()),
            },
            cutoff,
            &mut groups,
            &mut stats,
        );

        let group = groups.values().next().expect("single signature group");
        assert_eq!(group.count, 4);
        assert_eq!(group.first_seen, "2026-04-18T09:45:10Z");
        assert_eq!(group.last_seen, "2026-04-18T15:15:11+05:30");
    }

    #[test]
    fn test_escape_md_escapes_cr_and_all_table_fields() {
        assert_eq!(escape_md("a|b\rc\nd"), "a\\|b c d");
        let cfg = SummaryWriterConfig::new("/tmp/unused");
        let mut groups = HashMap::new();
        groups.insert(
            "deadbeef01234567".to_string(),
            SignatureGroup {
                signature: "deadbeef01234567".to_string(),
                code: Some("C|1\r\nX".to_string()),
                severity: Some("hi|gh\r".to_string()),
                target: "mod|a\nb".to_string(),
                message_sample: "msg|1\r\n2".to_string(),
                count: 1,
                first_seen: "t1|a\r".to_string(),
                last_seen: "t2|b\n".to_string(),
                first_seen_epoch: None,
                last_seen_epoch: None,
            },
        );
        let md = render_markdown(&groups, &ScanStats::default(), &cfg, 100);
        assert!(
            !md.contains('\r'),
            "markdown must contain zero CR bytes: {md:?}"
        );
        assert!(md.contains("C\\|1  X"), "{md}");
        assert!(md.contains("hi\\|gh "), "{md}");
        assert!(md.contains("`mod\\|a b`"), "{md}");
        assert!(md.contains("t1\\|a "), "{md}");
        assert!(md.contains("t2\\|b "), "{md}");
        assert!(md.contains("msg\\|1  2"), "{md}");
    }

    #[test]
    fn test_discover_jsonl_files_ignores_directories_and_symlinks() {
        let tmp = std::env::temp_dir().join(format!(
            "tv-discover-regular-only-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("create temp dir");
        let regular = tmp.join(recent_ist_hour_filename(0));
        fs::write(&regular, "{}\n").expect("write regular file");
        fs::create_dir(tmp.join(recent_ist_hour_filename(1))).expect("create subdir");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&regular, tmp.join(recent_ist_hour_filename(2)))
            .expect("create symlink");

        let found = discover_jsonl_files(&tmp).expect("discover");
        assert_eq!(
            found,
            vec![regular],
            "discover_jsonl_files must return only regular files"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_regenerate_summary_has_no_whole_file_read() {
        // The storm fix, mechanically: the production half reads through
        // the bounded tail reader, never a whole-file read.
        let src = include_str!("summary_writer.rs");
        let marker = concat!("#[cfg(", "test)]");
        let production = src.split(marker).next().unwrap_or(src);
        assert!(!production.contains(concat!("read_to_", "string(")));
        assert!(production.contains("scan_file_tail("));
    }

    #[test]
    fn test_is_valid_errors_jsonl_filename_strict_validation() {
        assert!(is_valid_errors_jsonl_filename("errors.jsonl"));
        assert!(is_valid_errors_jsonl_filename("errors.jsonl.2026-12-20-00"));
        assert!(is_valid_errors_jsonl_filename("errors.jsonl.2026-12-20-23"));

        for invalid in [
            "",
            "errors.jsonl.",
            "errors.jsonl.tmp",
            "errors.jsonl.2026-12-20-24",
            "errors.jsonl.2026-13-01-10",
            "errors.jsonl.2026-00-01-10",
            "errors.jsonl.2026-12-00-10",
            "errors.jsonl.2026-12-32-10",
            "errors.jsonl.2026-12-20-10.bak",
            "errors.jsonl.2026/12/20/10",
            "../errors.jsonl",
            "other.jsonl.2026-12-20-10",
        ] {
            assert!(
                !is_valid_errors_jsonl_filename(invalid),
                "filename {invalid:?} must be rejected"
            );
        }
    }

    #[test]
    fn test_discover_jsonl_files_direct_probe_finds_current_hour_amidst_5000_junk_files() {
        let tmp = std::env::temp_dir().join(format!(
            "tv-discover-o48-junk-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("create temp dir");

        // Create 5,000 unrelated files that would have exceeded the old 4096
        // read_dir entry cap and hidden the current-hour errors.jsonl file.
        for i in 0..5_000_u32 {
            fs::write(tmp.join(format!("junk-{i:05}.log")), b"").expect("write junk");
        }
        let current = tmp.join(recent_ist_hour_filename(0));
        let bare = tmp.join("errors.jsonl");
        fs::write(&current, "{}\n").expect("write current hour");
        fs::write(&bare, "{}\n").expect("write bare fallback");

        let found = discover_jsonl_files(&tmp).expect("discover");
        assert!(
            found.contains(&current),
            "O(48) direct probe must find current-hour file even with 5,000 junk files"
        );
        assert!(
            found.contains(&bare),
            "O(48) direct probe must include bare errors.jsonl fallback"
        );
        assert_eq!(found.len(), 2, "must not return any junk files: {found:?}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn test_open_jsonl_readonly_rejects_symlink_and_directory() {
        let tmp = std::env::temp_dir().join(format!(
            "tv-open-nofollow-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("create temp dir");

        let real = tmp.join("real.jsonl");
        fs::write(&real, "{}\n").expect("write real");
        let link = tmp.join("errors.jsonl");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");
        let subdir = tmp.join("subdir");
        fs::create_dir(&subdir).expect("create subdir");

        assert!(
            open_jsonl_readonly(&link).is_err(),
            "O_NOFOLLOW must reject symlink"
        );
        assert!(
            open_jsonl_readonly(&subdir).is_err(),
            "fstat regular-file check must reject directory"
        );
        assert!(
            open_jsonl_readonly(&real).is_ok(),
            "regular file must open cleanly"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_render_markdown_surfaces_unreadable_files_loudly_no_false_ok() {
        let cfg = SummaryWriterConfig::new("/tmp/unused");
        let stats = ScanStats {
            truncated_files: 0,
            overflow_events: 0,
            unreadable_files: 2,
        };
        let md = render_markdown(&HashMap::new(), &stats, &cfg, 1_700_000_000);
        assert!(
            md.contains("**WARNING — Unreadable files:** 2 file(s)"),
            "markdown must loudly surface unreadable_files:\n{md}"
        );
        assert!(
            md.contains("**Incomplete scan:** 0 readable ERROR-level events"),
            "zero groups with unreadable_files > 0 must NOT render a false-OK message:\n{md}"
        );
        assert!(
            !md.contains("Zero ERROR-level events in the lookback window"),
            "false-OK line must be suppressed when unreadable_files > 0:\n{md}"
        );
    }
}
