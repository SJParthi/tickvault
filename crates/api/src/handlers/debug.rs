//! Debug endpoints for Claude MCP / autonomous-ops observability.
//!
//! Read-only HTTP access to tickvault's error-log artefacts so that
//! remote Claude sessions (sandbox, cloud IDE, claude.ai) can reach
//! them over a Tailscale Funnel or reverse proxy without needing
//! filesystem sync. This is Layer 1 (Observability) of the autonomous
//! operations plan at `.claude/plans/autonomous-operations-100pct.md`.
//!
//! These endpoints expose the same files the MCP server reads locally:
//! - `errors.summary.md` (60s-refreshed signature-hash summary)
//! - `errors.jsonl.<YYYY-MM-DD-HH>` (hourly-rotated ERROR JSONL)
//!
//! They do NOT expose app.log, secrets, or any write action.

use std::path::{Path, PathBuf};

use axum::http::{StatusCode, header};
use axum::response::IntoResponse;

/// Default logs directory. Mirrors the MCP server's default resolution:
/// `<repo_root>/data/logs/machine` (2026-07-05 operator directive — every
/// machine sink lives under `data/logs/machine/`; the `data/logs/` top
/// level is the human log surface). Overridable via env var `TV_LOGS_DIR`
/// so deployments that store logs elsewhere (e.g. EFS mount on AWS) work
/// without code changes.
const DEFAULT_LOGS_DIR: &str = "data/logs/machine";
const ERRORS_SUMMARY_FILENAME: &str = "errors.summary.md";
const ERRORS_JSONL_PREFIX: &str = "errors.jsonl";

/// Env-var override for the logs directory location.
const LOGS_DIR_ENV: &str = "TV_LOGS_DIR";

/// Default spill directory. Matches `TICK_SPILL_DIR` in
/// `crates/storage/src/tick_persistence.rs`. Read-only diagnostics
/// only — never deletes or replays from this dir.
const DEFAULT_SPILL_DIR: &str = "data/spill";
const SPILL_DIR_ENV: &str = "TV_SPILL_DIR";

/// Default sibling seal-DLQ directory. Matches `SEAL_DLQ_DIR` in
/// `crates/storage/src/seal_dlq.rs`.
const DEFAULT_DLQ_DIR: &str = "data/dlq";
const DLQ_DIR_ENV: &str = "TV_DLQ_DIR";

/// Fixed audit spill table subdirectories under `<spill_dir>/audit/`.
/// Mirrors `AuditSpillTable::ALL` in `crates/storage/src/audit_spill.rs`.
const AUDIT_SPILL_TABLES: &[&str] = &[
    "order_audit",
    "pnl_audit",
    "order_leg_pnl",
    "live_order_events",
    "tick_conservation_audit",
    "cas_session_audit",
];

fn resolve_logs_dir() -> PathBuf {
    if let Ok(custom) = std::env::var(LOGS_DIR_ENV)
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    PathBuf::from(DEFAULT_LOGS_DIR)
}

/// GET /api/debug/logs/summary — returns errors.summary.md as text/markdown.
/// Returns 404 with `{"error": "summary not yet generated"}` if the file
/// does not exist. Never panics on missing files.
pub async fn logs_summary() -> impl IntoResponse {
    let Ok(_permit) = DEBUG_HEAVY_SEMAPHORE.try_acquire() else {
        return service_unavailable_json(
            "logs_summary_concurrency",
            "{\"error\":\"too many concurrent log summary reads\"}",
        );
    };
    let path = resolve_logs_dir().join(ERRORS_SUMMARY_FILENAME);
    read_text_file(&path, "text/markdown; charset=utf-8").await
}

fn service_unavailable_json(
    context: &'static str,
    error_json: &'static str,
) -> (StatusCode, [(header::HeaderName, &'static str); 2], String) {
    tracing::warn!(context, "debug blocking-pool task unavailable");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        error_json.to_string(),
    )
}

/// Max concurrent in-flight heavy debug payload reads across
/// `/api/debug/logs/summary`, `/api/debug/logs/jsonl/latest`,
/// `/api/debug/spill/status`, and `/api/debug/cross-verify/latest`, so
/// concurrent scrapes cannot stack multiple 10 MiB buffers or directory scans.
const DEBUG_HEAVY_CONCURRENCY_LIMIT: usize = 2;
static DEBUG_HEAVY_SEMAPHORE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(DEBUG_HEAVY_CONCURRENCY_LIMIT);

/// Upper bound in bytes for the JSONL truncation marker line
/// `{"truncated":true,"file_bytes":<u64>,"served_bytes":<u64>}\n` (<= 89 bytes).
const MAX_TRUNCATION_HEADER_BYTES: usize = 96;

/// GET /api/debug/logs/jsonl/latest — returns the newest errors.jsonl.*
/// file as application/x-ndjson. Lexical sort is sufficient because the
/// filenames embed ISO-8601 YYYY-MM-DD-HH suffixes.
/// Returns 404 if no errors.jsonl.* file exists yet.
///
/// Bounded read (audit J4, 2026-10-26): the hourly file has no byte cap, so
/// an error storm can make it gigabytes long. A file larger than
/// [`MAX_JSONL_RESPONSE_BYTES`] is served as its last 10 MiB, starting at a
/// line boundary, with the header [`TRUNCATED_HEADER`] set to `true` and a
/// first NDJSON line `{"truncated":true,"file_bytes":N,"served_bytes":M}`.
pub async fn logs_jsonl_latest() -> axum::response::Response {
    logs_jsonl_latest_in(resolve_logs_dir()).await
}

/// Core implementation of [`logs_jsonl_latest`] taking an explicit logs
/// directory so integration tests can verify 404/200/truncation behaviour
/// without process-global `std::env::set_var` races.
pub async fn logs_jsonl_latest_in(dir: PathBuf) -> axum::response::Response {
    let Ok(_permit) = DEBUG_HEAVY_SEMAPHORE.try_acquire() else {
        return service_unavailable_json(
            "logs_jsonl_latest_concurrency",
            "{\"error\":\"too many concurrent log reads\"}",
        )
        .into_response();
    };
    let path = match on_blocking_pool(move || newest_jsonl(&dir)).await {
        Some(Some(path)) => path,
        Some(None) => {
            return (
                StatusCode::NOT_FOUND,
                [
                    (header::CONTENT_TYPE, "application/json"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                "{\"error\":\"no errors.jsonl file present\"}".to_string(),
            )
                .into_response();
        }
        None => {
            return service_unavailable_json(
                "logs_jsonl_latest_scan",
                "{\"error\":\"log scan unavailable\"}",
            )
            .into_response();
        }
    };
    let read_path = path.clone();
    match on_blocking_pool(move || read_tail_inner(&read_path, MAX_JSONL_RESPONSE_BYTES, true))
        .await
    {
        Some(Ok(tail)) => {
            let truncated = if tail.truncated { "true" } else { "false" };
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8"),
                    (header::CACHE_CONTROL, "no-store"),
                    (header::HeaderName::from_static(TRUNCATED_HEADER), truncated),
                ],
                tail.body,
            )
                .into_response()
        }
        Some(Err(err)) => {
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown");
            let (status, msg) = if err.kind() == std::io::ErrorKind::NotFound {
                (StatusCode::NOT_FOUND, "file not found")
            } else {
                tracing::warn!(%err, file = file_name, "logs_jsonl_latest failed reading newest file");
                (StatusCode::SERVICE_UNAVAILABLE, "log read failed")
            };
            (
                status,
                [
                    (header::CONTENT_TYPE, "application/json"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                format!(
                    "{{\"error\":\"{msg}\",\"file\":\"{}\"}}",
                    json_escape(file_name)
                ),
            )
                .into_response()
        }
        None => service_unavailable_json(
            "logs_jsonl_latest_read",
            "{\"error\":\"log read unavailable\"}",
        )
        .into_response(),
    }
}

/// Largest JSONL body the debug endpoint serves (the same 10 MiB as
/// [`MAX_CROSS_VERIFY_CSV_BYTES`]).
const MAX_JSONL_RESPONSE_BYTES: u64 = 10 * 1024 * 1024;

/// Response header naming whether the JSONL body is a tail of a larger file.
const TRUNCATED_HEADER: &str = "x-tickvault-truncated";

/// The last bytes of a file, as read by [`read_tail`].
#[derive(Debug)]
struct FileTail {
    body: String,
    #[cfg(test)]
    file_bytes: u64,
    truncated: bool,
}

/// Reads at most `cap` bytes from the end of `path`. When the file is larger,
/// the reader seeks to `len - cap` and drops everything up to the first
/// newline, so the body starts on a whole line. Invalid UTF-8 is replaced,
/// never refused. Blocking: run it on the blocking pool.
///
/// Single-allocation fast path: for valid UTF-8 files (99.99% of JSONL), the
/// read buffer is shifted in place and converted via zero-copy
/// `String::from_utf8` — keeping peak memory at ~1x `cap` instead of 3x `cap`.
#[cfg(test)]
fn read_tail(path: &Path, cap: u64) -> std::io::Result<FileTail> {
    read_tail_inner(path, cap, false)
}

fn read_tail_inner(
    path: &Path,
    cap: u64,
    include_truncation_header: bool,
) -> std::io::Result<FileTail> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let file_bytes = file.metadata()?.len();
    let start = file_bytes.saturating_sub(cap);
    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    let truncated = start > 0;
    let prepend_header = truncated && include_truncation_header;
    let prefix_pad = if prepend_header {
        MAX_TRUNCATION_HEADER_BYTES
    } else {
        0
    };
    let to_read = usize::try_from(file_bytes - start).unwrap_or(0);
    let mut raw = Vec::with_capacity(prefix_pad.saturating_add(to_read));
    raw.resize(prefix_pad, 0);
    file.take(cap).read_to_end(&mut raw)?;

    let payload_start = if truncated {
        raw[prefix_pad..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(raw.len(), |i| prefix_pad + i + 1)
    } else {
        0
    };

    let body = if std::str::from_utf8(&raw[payload_start..]).is_ok() {
        let served_bytes = raw.len() - payload_start;
        if prepend_header {
            let header = format!(
                "{{\"truncated\":true,\"file_bytes\":{file_bytes},\"served_bytes\":{served_bytes}}}\n"
            );
            // `MAX_TRUNCATION_HEADER_BYTES` (96) always exceeds the maximum
            // formatted header length (89 bytes even for two `u64::MAX` values),
            // and `payload_start >= prefix_pad == 96`.
            let hlen = header.len().min(payload_start);
            raw[..hlen].copy_from_slice(&header.as_bytes()[..hlen]);
            raw.copy_within(payload_start.., hlen);
            raw.truncate(hlen + served_bytes);
            String::from_utf8(raw).unwrap_or_default()
        } else {
            if payload_start > 0 {
                raw.copy_within(payload_start.., 0);
                raw.truncate(served_bytes);
            }
            String::from_utf8(raw).unwrap_or_default()
        }
    } else {
        let payload = &raw[payload_start..];
        let served_bytes: usize = payload
            .utf8_chunks()
            .map(|chunk| chunk.valid().len() + if chunk.invalid().is_empty() { 0 } else { 3 })
            .sum();
        let mut out = if prepend_header {
            let header = format!(
                "{{\"truncated\":true,\"file_bytes\":{file_bytes},\"served_bytes\":{served_bytes}}}\n"
            );
            let mut s = String::with_capacity(header.len() + served_bytes);
            s.push_str(&header);
            s
        } else {
            String::with_capacity(served_bytes)
        };
        for chunk in payload.utf8_chunks() {
            out.push_str(chunk.valid());
            if !chunk.invalid().is_empty() {
                out.push('\u{FFFD}');
            }
        }
        out
    };

    Ok(FileTail {
        body,
        #[cfg(test)]
        file_bytes,
        truncated,
    })
}

fn resolve_spill_dir() -> PathBuf {
    if let Ok(custom) = std::env::var(SPILL_DIR_ENV)
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    PathBuf::from(DEFAULT_SPILL_DIR)
}

fn resolve_dlq_dir(spill_dir: &Path) -> PathBuf {
    if let Ok(custom) = std::env::var(DLQ_DIR_ENV)
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    let spill_overridden = std::env::var(SPILL_DIR_ENV).is_ok_and(|v| !v.trim().is_empty());
    if !spill_overridden {
        return PathBuf::from(DEFAULT_DLQ_DIR);
    }
    // Keep isolated temp-dir tests from reading host `data/dlq`: if the
    // custom spill path ends in `spill` (e.g. `<tmp>/spill`), check sibling
    // `<tmp>/dlq`; otherwise look under `<custom>/dlq`.
    if spill_dir.file_name().is_some_and(|n| n == "spill") {
        spill_dir.with_file_name("dlq")
    } else {
        spill_dir.join("dlq")
    }
}

/// GET /api/debug/spill/status — read-only spill-directory diagnostics.
///
/// Returns JSON of the form:
/// ```json
/// {
///   "spill_dir": "data/spill",
///   "exists": true,
///   "categories": {
///     "ticks": {"file_count": 0, "total_bytes": 0, "newest_file": null, "truncated": false},
///     "candles": {"file_count": 0, "total_bytes": 0, "newest_file": null, "truncated": false},
///     "depth":   {"file_count": 0, "total_bytes": 0, "newest_file": null, "truncated": false}
///   }
/// }
/// ```
///
/// Lets Claude / operator query "is anything spilled right now?" via MCP
/// without filesystem access. Strictly read-only — never deletes or
/// drains. The `auto-fix-drain-spill.sh` script (M3) consumes this
/// endpoint as its pre-flight check.
pub async fn spill_status() -> impl IntoResponse {
    spill_status_in(resolve_spill_dir()).await
}

/// Core implementation of [`spill_status`] taking an explicit spill directory
/// so integration tests avoid process-global `std::env::set_var` races.
pub async fn spill_status_in(dir: PathBuf) -> impl IntoResponse {
    let Ok(_permit) = DEBUG_HEAVY_SEMAPHORE.try_acquire() else {
        return service_unavailable_json(
            "spill_status_concurrency",
            "{\"error\":\"too many concurrent spill status scans\"}",
        );
    };
    // The scan stats every spill file, so it runs on the blocking pool and
    // never on a runtime worker (O(1) sweep S4, 2026-10-03).
    match on_blocking_pool(move || spill_status_body_in(&dir)).await {
        Some(body) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            body,
        ),
        None => service_unavailable_json("spill_status_scan", "{\"error\":\"spill scan failed\"}"),
    }
}

/// Upper bound on directory entries inspected per spill directory per
/// `/api/debug/spill/status` call so an outage backlog with thousands of rotated
/// files cannot saturate Tokio's blocking pool.
const MAX_SPILL_DIR_ENTRIES: usize = 4_096;

/// Builds the `spill_status` JSON body for `dir`. Blocking: bounded single-pass
/// `read_dir` + `stat` per spill directory, run on Tokio's blocking pool.
fn spill_status_body_in(dir: &Path) -> String {
    let dlq_dir = resolve_dlq_dir(dir);
    let exists = dir.is_dir();

    // Scan top-level `dir` ONCE, routing active candle `seals_v4-*` / `seals-*`
    // files into `candles` and legacy `ticks-*.bin` into `legacy_top_level`.
    let (
        (candle_count, candle_bytes, candle_newest, candle_trunc),
        (legacy_count, legacy_bytes, legacy_newest, legacy_trunc),
    ) = scan_root_and_candles(dir);
    // Single-pass scan of `ticks/` splitting `held-cas_snapshots-*.ilp` into its
    // own category so held CAS DDL backlogs never masquerade as tick outages.
    let (
        (ticks_count, ticks_bytes, ticks_newest, ticks_trunc),
        (held_cas_count, held_cas_bytes, held_cas_newest, held_cas_trunc),
    ) = scan_ticks_and_held_cas(&dir.join("ticks"));

    let mut categories = String::from("{");
    let mut first = true;
    // `top_volume` added 2026-10-13 (top_volume spill plan item 7).
    // `audit` (data/spill/audit/<6 tables>) and `dlq` (data/dlq + replaying)
    // added 2026-12-03; `cas_dlq` added Wave-21; `held_cas_snapshots` and
    // `cas_dlq_corrupt` added Wave-22; `audit_quarantine` added Wave-25.
    for kind in [
        "ticks",
        "held_cas_snapshots",
        "candles",
        "depth",
        "top_volume",
        "audit",
        "audit_quarantine",
        "dlq",
        "cas_dlq",
        "cas_dlq_corrupt",
    ] {
        let (count, bytes, newest, truncated) = match kind {
            "ticks" => (ticks_count, ticks_bytes, ticks_newest.clone(), ticks_trunc),
            "held_cas_snapshots" => (
                held_cas_count,
                held_cas_bytes,
                held_cas_newest.clone(),
                held_cas_trunc,
            ),
            "candles" => (
                candle_count,
                candle_bytes,
                candle_newest.clone(),
                candle_trunc,
            ),
            "audit" => scan_audit_spill(&dir.join("audit")),
            "audit_quarantine" => scan_audit_quarantine(&dir.join("audit")),
            "dlq" => scan_dlq_dir(&dlq_dir),
            "cas_dlq" => scan_cas_dlq_dir(&dlq_dir),
            "cas_dlq_corrupt" => scan_cas_dlq_corrupt_dir(&dlq_dir, &dir.join("ticks")),
            _ => {
                let cat_dir = dir.join(kind);
                scan_spill_category(&cat_dir)
            }
        };
        if !first {
            categories.push(',');
        }
        first = false;
        let newest_field = match newest {
            Some(name) => format!("\"{}\"", json_escape(&name)),
            None => "null".to_string(),
        };
        categories.push_str(&format!(
            "\"{kind}\":{{\"file_count\":{count},\"total_bytes\":{bytes},\"newest_file\":{newest_field},\"truncated\":{truncated}}}"
        ));
    }
    categories.push('}');

    let legacy_newest_field = match legacy_newest {
        Some(name) => format!("\"{}\"", json_escape(&name)),
        None => "null".to_string(),
    };
    let display_dir = if dir == Path::new(DEFAULT_SPILL_DIR) {
        DEFAULT_SPILL_DIR
    } else {
        "custom"
    };
    let awaiting_confirm = tickvault_storage::audit_spill::audit_spill_awaiting_confirm_total();

    format!(
        "{{\"spill_dir\":\"{}\",\"exists\":{},\"awaiting_confirm_files\":{awaiting_confirm},\"categories\":{},\"legacy_top_level\":{{\"file_count\":{legacy_count},\"total_bytes\":{legacy_bytes},\"newest_file\":{legacy_newest_field},\"truncated\":{legacy_trunc}}}}}",
        json_escape(display_dir),
        exists,
        categories
    )
}

/// True for active candle seal-spill and candle DLQ filenames written by
/// `SealSpillWriter` / `seal_writer_task` (`seals_v4-YYYY-MM-DD.bin`,
/// `seals_v4-YYYY-MM-DD.ndjson`, rotated/collision copies `*.1`,
/// `*.overflow.<nanos>`, or legacy `seals-*.bin`/`seals-*.ndjson`).
fn is_seal_spill_filename(name: &str) -> bool {
    if !(name.starts_with("seals_v4-") || name.starts_with("seals-")) {
        return false;
    }
    let mut base = name;
    loop {
        if let Some(stripped) = base.strip_suffix(".overflow") {
            base = stripped;
            continue;
        }
        if let Some((prefix, tail)) = base.rsplit_once('.')
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            base = prefix;
            continue;
        }
        break;
    }
    base.ends_with(".bin") || base.ends_with(".ndjson")
}

fn record_file_stat(
    name: String,
    meta: &std::fs::Metadata,
    count: &mut u64,
    bytes: &mut u64,
    newest: &mut Option<(std::time::SystemTime, String)>,
) {
    *count += 1;
    *bytes += meta.len();
    if let Ok(mtime) = meta.modified() {
        match newest {
            Some((existing, _)) if mtime <= *existing => {}
            _ => *newest = Some((mtime, name)),
        }
    }
}

/// Accumulates matching regular files in `dir` into `(count, bytes, newest)`,
/// decrementing a shared `remaining` entry budget so multi-directory scans stay
/// strictly bounded to [`MAX_SPILL_DIR_ENTRIES`] total entries. Sets
/// `*truncated = true` if entries remain after the budget hits zero.
fn accumulate_matching_files_budgeted(
    dir: &Path,
    predicate: impl Fn(&str) -> bool,
    remaining: &mut usize,
    truncated: &mut bool,
    count: &mut u64,
    bytes: &mut u64,
    newest: &mut Option<(std::time::SystemTime, String)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        if *remaining == 0 {
            *truncated = true;
            break;
        }
        *remaining -= 1;
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !predicate(&name) {
            continue;
        }
        record_file_stat(name, &meta, count, bytes, newest);
    }
}

/// Accumulates matching regular files in `dir` into `(count, bytes, newest)`,
/// bounded to [`MAX_SPILL_DIR_ENTRIES`] entries per call.
fn accumulate_matching_files(
    dir: &Path,
    predicate: impl Fn(&str) -> bool,
    truncated: &mut bool,
    count: &mut u64,
    bytes: &mut u64,
    newest: &mut Option<(std::time::SystemTime, String)>,
) {
    let mut remaining = MAX_SPILL_DIR_ENTRIES;
    accumulate_matching_files_budgeted(
        dir,
        predicate,
        &mut remaining,
        truncated,
        count,
        bytes,
        newest,
    );
}

type SpillScanSummary = (u64, u64, Option<String>, bool);

/// Single-pass scan of top-level `root` splitting active candle `seals_v4-*`
/// spills/DLQs from legacy top-level `*.bin` files, plus `replaying/` and
/// `candles/` (never `archive/` or `refused/`).
fn scan_root_and_candles(root: &Path) -> (SpillScanSummary, SpillScanSummary) {
    let (mut c_count, mut c_bytes, mut c_newest, mut c_trunc) = (0u64, 0u64, None, false);
    let (mut l_count, mut l_bytes, mut l_newest, mut l_trunc) = (0u64, 0u64, None, false);
    if let Ok(entries) = std::fs::read_dir(root) {
        let mut remaining = MAX_SPILL_DIR_ENTRIES;
        for entry in entries.filter_map(|e| e.ok()) {
            if remaining == 0 {
                c_trunc = true;
                l_trunc = true;
                break;
            }
            remaining -= 1;
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if is_seal_spill_filename(&name) {
                record_file_stat(name, &meta, &mut c_count, &mut c_bytes, &mut c_newest);
            } else if name.ends_with(".bin") {
                record_file_stat(name, &meta, &mut l_count, &mut l_bytes, &mut l_newest);
            }
        }
    }
    accumulate_matching_files(
        &root.join("replaying"),
        is_seal_spill_filename,
        &mut c_trunc,
        &mut c_count,
        &mut c_bytes,
        &mut c_newest,
    );
    accumulate_matching_files(
        &root.join("candles"),
        |name| name.ends_with(".bin") || name.ends_with(".ilp") || name.ends_with(".ndjson"),
        &mut c_trunc,
        &mut c_count,
        &mut c_bytes,
        &mut c_newest,
    );
    (
        (c_count, c_bytes, c_newest.map(|(_, n)| n), c_trunc),
        (l_count, l_bytes, l_newest.map(|(_, n)| n), l_trunc),
    )
}

/// Single-pass scan of `ticks/` splitting `held-cas_snapshots-*.ilp` into its
/// own category so held CAS DDL backlogs never masquerade as tick outages, and
/// skipping 0-byte already-drained `.ilp` files waiting for age-out.
fn scan_ticks_and_held_cas(dir: &Path) -> (SpillScanSummary, SpillScanSummary) {
    let (mut t_count, mut t_bytes, mut t_newest, mut trunc) = (0u64, 0u64, None, false);
    let (mut c_count, mut c_bytes, mut c_newest) = (0u64, 0u64, None);
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut remaining = MAX_SPILL_DIR_ENTRIES;
        for entry in entries.filter_map(|e| e.ok()) {
            if remaining == 0 {
                trunc = true;
                break;
            }
            remaining -= 1;
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with("held-cas_snapshots-") && name.ends_with(".ilp") {
                if meta.len() > 0 {
                    record_file_stat(name, &meta, &mut c_count, &mut c_bytes, &mut c_newest);
                }
            } else if name.ends_with(".bin")
                || name.ends_with(".dspl")
                || (name.ends_with(".ilp") && meta.len() > 0)
            {
                record_file_stat(name, &meta, &mut t_count, &mut t_bytes, &mut t_newest);
            }
        }
    }
    (
        (t_count, t_bytes, t_newest.map(|(_, n)| n), trunc),
        (c_count, c_bytes, c_newest.map(|(_, n)| n), trunc),
    )
}

fn scan_spill_category(dir: &Path) -> SpillScanSummary {
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut newest: Option<(std::time::SystemTime, String)> = None;
    let mut truncated = false;
    // `.ilp` counted since 2026-10-13 (non-empty only so 0-byte drained files
    // waiting to age out never show as backlog); `.dspl` added for length-framed
    // depth spills (`depth-{feed}-{hour}.dspl`) written by `depth_persistence.rs`.
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut remaining = MAX_SPILL_DIR_ENTRIES;
        for entry in entries.filter_map(|e| e.ok()) {
            if remaining == 0 {
                truncated = true;
                break;
            }
            remaining -= 1;
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.ends_with(".bin")
                || name.ends_with(".dspl")
                || (name.ends_with(".ilp") && meta.len() > 0)
            {
                record_file_stat(name, &meta, &mut count, &mut bytes, &mut newest);
            }
        }
    }
    (count, bytes, newest.map(|(_, n)| n), truncated)
}

/// Per-table O(1) entry ceiling for `scan_audit_spill` (6 tables x 1,024 = 6,144 max),
/// so a backlog in one table (`order_audit`) can never starve sibling tables.
const MAX_AUDIT_TABLE_ENTRIES: usize = 1_024;

/// Per-directory O(1) entry ceiling for `scan_dlq_dir` (`dlq/` + `dlq/replaying/` = 4,096 max),
/// so files in `dlq/` can never starve `dlq/replaying/`.
const MAX_DLQ_DIR_ENTRIES: usize = 2_048;

/// Scans `<spill_dir>/audit/<table_name>/` for waiting `.ilp` audit spills
/// across the 6 fixed audit tables (excluding `.ilp.tmp` and `quarantine/`),
/// bounded per table to [`MAX_AUDIT_TABLE_ENTRIES`] directory entries.
fn scan_audit_spill(audit_root: &Path) -> SpillScanSummary {
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut newest: Option<(std::time::SystemTime, String)> = None;
    let mut truncated = false;
    for table in AUDIT_SPILL_TABLES {
        let mut per_table_budget = MAX_AUDIT_TABLE_ENTRIES;
        accumulate_matching_files_budgeted(
            &audit_root.join(table),
            |name| name.ends_with(".ilp"),
            &mut per_table_budget,
            &mut truncated,
            &mut count,
            &mut bytes,
            &mut newest,
        );
    }
    (count, bytes, newest.map(|(_, n)| n), truncated)
}

/// Scans `<spill_dir>/audit/<table_name>/quarantine/` for permanently refused
/// audit spill files and `.rejected-lines` across the 6 fixed audit tables,
/// bounded per table to [`MAX_AUDIT_TABLE_ENTRIES`] entries.
fn scan_audit_quarantine(audit_root: &Path) -> SpillScanSummary {
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut newest: Option<(std::time::SystemTime, String)> = None;
    let mut truncated = false;
    for table in AUDIT_SPILL_TABLES {
        let mut per_table_budget = MAX_AUDIT_TABLE_ENTRIES;
        accumulate_matching_files_budgeted(
            &audit_root.join(table).join("quarantine"),
            |name| {
                name.ends_with(".ilp")
                    || name.ends_with(".ilp.tmp")
                    || name.ends_with(".rejected-lines")
            },
            &mut per_table_budget,
            &mut truncated,
            &mut count,
            &mut bytes,
            &mut newest,
        );
    }
    (count, bytes, newest.map(|(_, n)| n), truncated)
}

/// Scans `<dlq_dir>` and `<dlq_dir>/replaying` for active candle seal-DLQ
/// files (excluding `archive/` and `refused/`), bounded per directory to
/// [`MAX_DLQ_DIR_ENTRIES`] entries.
fn scan_dlq_dir(dlq_root: &Path) -> SpillScanSummary {
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut newest: Option<(std::time::SystemTime, String)> = None;
    let mut truncated = false;
    let mut top_budget = MAX_DLQ_DIR_ENTRIES;
    accumulate_matching_files_budgeted(
        dlq_root,
        is_seal_spill_filename,
        &mut top_budget,
        &mut truncated,
        &mut count,
        &mut bytes,
        &mut newest,
    );
    let mut replay_budget = MAX_DLQ_DIR_ENTRIES;
    accumulate_matching_files_budgeted(
        &dlq_root.join("replaying"),
        is_seal_spill_filename,
        &mut replay_budget,
        &mut truncated,
        &mut count,
        &mut bytes,
        &mut newest,
    );
    (count, bytes, newest.map(|(_, n)| n), truncated)
}

/// Scans `<dlq_dir>/cas` and `<dlq_dir>/cas/replaying` for active Tier-3 CAS
/// NDJSON DLQ files (`cas_v1-*.ndjson`), bounded per directory to
/// [`MAX_DLQ_DIR_ENTRIES`] entries.
fn scan_cas_dlq_dir(dlq_root: &Path) -> SpillScanSummary {
    let cas_root = dlq_root.join(tickvault_storage::cas_dlq::CAS_DLQ_SUBDIR);
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut newest: Option<(std::time::SystemTime, String)> = None;
    let mut truncated = false;
    let is_cas_active = |name: &str| name.starts_with("cas_v1-") && name.ends_with(".ndjson");
    let mut top_budget = MAX_DLQ_DIR_ENTRIES;
    accumulate_matching_files_budgeted(
        &cas_root,
        is_cas_active,
        &mut top_budget,
        &mut truncated,
        &mut count,
        &mut bytes,
        &mut newest,
    );
    let mut replay_budget = MAX_DLQ_DIR_ENTRIES;
    accumulate_matching_files_budgeted(
        &cas_root.join(tickvault_storage::cas_dlq::CAS_DLQ_REPLAYING_SUBDIR),
        is_cas_active,
        &mut replay_budget,
        &mut truncated,
        &mut count,
        &mut bytes,
        &mut newest,
    );
    (count, bytes, newest.map(|(_, n)| n), truncated)
}

/// Scans `<dlq_dir>/cas` (legacy `.corrupt`), `<dlq_dir>/cas/quarantine`
/// (`.corrupt*`, `.refused.*`, `.rejected-lines`, `.below-floor-lines`, `.ilp`),
/// and `<ticks_spill_dir>/quarantine` (`held-cas_snapshots-*`) for quarantined
/// CAS artifacts, bounded per directory to [`MAX_DLQ_DIR_ENTRIES`] entries.
fn scan_cas_dlq_corrupt_dir(dlq_root: &Path, ticks_spill_dir: &Path) -> SpillScanSummary {
    let cas_root = dlq_root.join(tickvault_storage::cas_dlq::CAS_DLQ_SUBDIR);
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut newest: Option<(std::time::SystemTime, String)> = None;
    let mut truncated = false;
    let mut legacy_budget = MAX_DLQ_DIR_ENTRIES;
    accumulate_matching_files_budgeted(
        &cas_root,
        |name| name.contains(".corrupt"),
        &mut legacy_budget,
        &mut truncated,
        &mut count,
        &mut bytes,
        &mut newest,
    );
    let mut quarantine_budget = MAX_DLQ_DIR_ENTRIES;
    accumulate_matching_files_budgeted(
        &cas_root.join(tickvault_storage::cas_dlq::CAS_DLQ_QUARANTINE_SUBDIR),
        |name| {
            name.contains(".corrupt")
                || name.contains(".refused.")
                || name.ends_with(".rejected-lines")
                || name.ends_with(".below-floor-lines")
                || name.ends_with(".ilp")
        },
        &mut quarantine_budget,
        &mut truncated,
        &mut count,
        &mut bytes,
        &mut newest,
    );
    let mut ticks_quarantine_budget = MAX_DLQ_DIR_ENTRIES;
    accumulate_matching_files_budgeted(
        &ticks_spill_dir.join(tickvault_storage::cas_dlq::CAS_DLQ_QUARANTINE_SUBDIR),
        |name| name.starts_with("held-cas_snapshots-"),
        &mut ticks_quarantine_budget,
        &mut truncated,
        &mut count,
        &mut bytes,
        &mut newest,
    );
    (count, bytes, newest.map(|(_, n)| n), truncated)
}

/// Default cross-verify artefact directory. The PRODUCER (the 15:31 IST
/// post-market run, `cross_verify_1m_boot.rs`) was RETIRED with the Dhan
/// live WS and deleted in PR-C3 (2026-07-14) — this endpoint keeps serving
/// the RETAINED forensic artifacts (`cross-verify-1m-YYYY-MM-DD.csv` + the
/// sibling `.summary.json`) read-only; no new files are written.
const DEFAULT_CROSS_VERIFY_DIR: &str = "data/cross-verify";
const CROSS_VERIFY_DIR_ENV: &str = "TV_CROSS_VERIFY_DIR";
const CROSS_VERIFY_CSV_PREFIX: &str = "cross-verify-1m-";
const CROSS_VERIFY_CSV_SUFFIX: &str = ".csv";
const CROSS_VERIFY_SUMMARY_SUFFIX: &str = ".summary.json";
/// RAM cap for serving the mismatch CSV inline. A normal day's file is a
/// few KB (mismatch rows only); beyond this cap the endpoint serves the
/// summary with `csv: null` instead of slurping the file into memory.
const MAX_CROSS_VERIFY_CSV_BYTES: u64 = 10 * 1024 * 1024;

fn resolve_cross_verify_dir() -> PathBuf {
    if let Ok(custom) = std::env::var(CROSS_VERIFY_DIR_ENV)
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    PathBuf::from(DEFAULT_CROSS_VERIFY_DIR)
}

/// Newest per-day mismatch CSV by lexical order (filenames embed
/// ISO-8601 dates). STRICT filename predicate — both the
/// `cross-verify-1m-` prefix AND the `.csv` suffix are required, so the
/// sibling `.summary.json` (which shares the prefix and sorts AFTER the
/// `.csv` for the same date) and any foreign/symlinked file are never
/// selected (2026-06-10 pre-impl security review).
fn newest_cross_verify_csv(dir: &Path) -> Option<PathBuf> {
    // One pass keeping the greatest name: bounded O(<=4,096), no list, no sort.
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .take(MAX_SPILL_DIR_ENTRIES)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with(CROSS_VERIFY_CSV_PREFIX) && n.ends_with(CROSS_VERIFY_CSV_SUFFIX)
            })
        })
        .max()
}

enum CrossVerifyOutcome {
    Ok(String),
    NotFound,
    ReadFailed,
}

/// Synchronous TOCTOU-safe capped UTF-8 read used on Tokio's blocking pool so
/// multi-MiB debug artifact reads and parsing never run on runtime workers.
fn read_to_string_capped_sync(path: &Path, max_bytes: u64) -> Result<String, CappedReadError> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            CappedReadError::NotFound
        } else {
            CappedReadError::Io(err)
        }
    })?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(CappedReadError::Io)?;
    if buf.len() as u64 > max_bytes {
        return Err(CappedReadError::TooLarge);
    }
    String::from_utf8(buf)
        .map_err(|e| CappedReadError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
}

/// Blocking builder for [`cross_verify_latest`]: runs CSV capped read, line
/// counting, sibling `.summary.json` parse, and up-to-10 MiB response JSON
/// serialization off the async runtime worker threads.
fn build_cross_verify_response_blocking(dir: &Path, csv_path: &Path) -> CrossVerifyOutcome {
    // Bounded read (post-impl security review): a pathological mismatch
    // file is not slurped into RAM — `csv` goes null and the caller falls
    // back to the sibling summary counts.
    let csv_bytes = std::fs::metadata(csv_path).map(|m| m.len()).unwrap_or(0);
    let (csv, mismatch_rows) = if csv_bytes > MAX_CROSS_VERIFY_CSV_BYTES {
        (serde_json::Value::Null, serde_json::Value::Null)
    } else {
        match read_to_string_capped_sync(csv_path, MAX_CROSS_VERIFY_CSV_BYTES) {
            Ok(csv) => {
                // The CSV is header + one line per mismatched field-cell.
                let rows = csv.lines().filter(|l| !l.trim().is_empty()).count() as u64;
                (
                    serde_json::Value::String(csv),
                    serde_json::json!(rows.saturating_sub(1)),
                )
            }
            Err(CappedReadError::TooLarge) => (serde_json::Value::Null, serde_json::Value::Null),
            Err(CappedReadError::NotFound) => return CrossVerifyOutcome::NotFound,
            Err(CappedReadError::Io(err)) => {
                tracing::warn!(%err, file = ?csv_path.file_name(), "cross_verify_latest CSV read failed");
                return CrossVerifyOutcome::ReadFailed;
            }
        }
    };
    let file_name = csv_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();
    let date = file_name
        .strip_prefix(CROSS_VERIFY_CSV_PREFIX)
        .and_then(|rest| rest.strip_suffix(CROSS_VERIFY_CSV_SUFFIX))
        .unwrap_or_default()
        .to_string();
    // Sibling summary JSON (written by the same run); null when absent
    // or unparseable (runs that pre-date the summary artefact).
    let summary_path = dir.join(format!(
        "{CROSS_VERIFY_CSV_PREFIX}{date}{CROSS_VERIFY_SUMMARY_SUFFIX}"
    ));
    let summary: serde_json::Value =
        match read_to_string_capped_sync(&summary_path, MAX_CROSS_VERIFY_CSV_BYTES) {
            Ok(body) => serde_json::from_str(&body).unwrap_or(serde_json::Value::Null),
            Err(_) => serde_json::Value::Null,
        };
    // serde_json builds the body — the CSV payload (newlines, quotes) is
    // escaped correctly by construction, never by hand.
    let body = serde_json::json!({
        "date": date,
        "csv_file": file_name,
        "csv_bytes": csv_bytes,
        "mismatch_rows": mismatch_rows,
        "summary": summary,
        "csv": csv,
    })
    .to_string();
    CrossVerifyOutcome::Ok(body)
}

/// GET /api/debug/cross-verify/latest — the latest post-market 1-minute
/// cross-verification artefacts (visibility directive 2026-06-10).
///
/// Returns JSON:
/// ```json
/// {
///   "date": "2026-06-10",
///   "csv_file": "cross-verify-1m-2026-06-10.csv",
///   "mismatch_rows": 0,
///   "summary": { "compared": 91230, "mismatches": 0, ... } | null,
///   "csv": "run_ts,trading_date,...\n"
/// }
/// ```
///
/// `summary` is the parsed sibling `.summary.json` (null for runs that
/// pre-date the summary artefact). 404 with a GENERIC error body when no
/// run has happened yet — the resolved filesystem path is deliberately
/// NOT disclosed. Read-only; never blocks the app.
pub async fn cross_verify_latest() -> impl IntoResponse {
    let Ok(_permit) = DEBUG_HEAVY_SEMAPHORE.try_acquire() else {
        return service_unavailable_json(
            "cross_verify_latest_concurrency",
            "{\"error\":\"too many concurrent cross-verify reads\"}",
        );
    };
    let dir = resolve_cross_verify_dir();
    // Dynamic operator data — never cache (post-impl security review).
    let headers = || {
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ]
    };
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            headers(),
            "{\"error\":\"no cross-verify run yet\"}".to_string(),
        )
    };
    let scan_dir = dir.clone();
    let csv_path = match on_blocking_pool(move || newest_cross_verify_csv(&scan_dir)).await {
        Some(Some(p)) => p,
        Some(None) => return not_found(),
        None => {
            return service_unavailable_json(
                "cross_verify_latest_scan",
                "{\"error\":\"cross-verify scan unavailable\"}",
            );
        }
    };
    match on_blocking_pool(move || build_cross_verify_response_blocking(&dir, &csv_path)).await {
        Some(CrossVerifyOutcome::Ok(body)) => (StatusCode::OK, headers(), body),
        Some(CrossVerifyOutcome::NotFound) => not_found(),
        Some(CrossVerifyOutcome::ReadFailed) | None => service_unavailable_json(
            "cross_verify_latest_read",
            "{\"error\":\"cross-verify read failed\"}",
        ),
    }
}

/// RFC-8259-complete JSON string interior escaping (covers `\`, `"`, and all
/// control characters `\x00..=\x1f` via `serde_json`).
fn json_escape(s: &str) -> String {
    match serde_json::to_string(s) {
        Ok(quoted) => quoted
            .strip_prefix('"')
            .and_then(|inner| inner.strip_suffix('"'))
            .unwrap_or(&quoted)
            .to_owned(),
        Err(_) => s.replace('\\', "\\\\").replace('"', "\\\""),
    }
}

#[derive(Debug)]
enum CappedReadError {
    NotFound,
    TooLarge,
    Io(std::io::Error),
}

/// Reads at most `max_bytes` from `path` into a UTF-8 `String` (TOCTOU-safe).
/// Runs file I/O and UTF-8 validation on Tokio's blocking pool so up to 10 MiB
/// buffers never block async worker threads.
async fn read_to_string_capped(path: &Path, max_bytes: u64) -> Result<String, CappedReadError> {
    let owned = path.to_path_buf();
    on_blocking_pool(move || read_to_string_capped_sync(&owned, max_bytes))
        .await
        .unwrap_or_else(|| {
            Err(CappedReadError::Io(std::io::Error::other(
                "blocking file read unavailable",
            )))
        })
}

/// True for strict hourly-rotated `errors.jsonl.YYYY-MM-DD-HH` (or bare
/// `errors.jsonl`), rejecting `.tmp`/`.bak`/stray prefixes that could sort
/// lexically after real ISO-8601 hourly logs and hide active errors.
fn is_valid_errors_jsonl_filename(name: &str) -> bool {
    if name == ERRORS_JSONL_PREFIX {
        return true;
    }
    let Some(suffix) = name
        .strip_prefix(ERRORS_JSONL_PREFIX)
        .and_then(|rest| rest.strip_prefix('.'))
    else {
        return false;
    };
    let b = suffix.as_bytes();
    b.len() == 13
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'-'
        && [0, 1, 2, 3, 5, 6, 8, 9, 11, 12]
            .into_iter()
            .all(|idx| b[idx].is_ascii_digit())
}

/// Hours probed directly via O(1) `symlink_metadata` before falling back to
/// bounded `read_dir`, so directories with >4,096 old files still find the
/// current UTC hour immediately in O(48) = O(1).
const NEWEST_JSONL_RECENT_HOURS_PROBE: i64 = 48;

fn newest_jsonl(dir: &Path) -> Option<PathBuf> {
    let now = chrono::Utc::now();
    for offset in 0..NEWEST_JSONL_RECENT_HOURS_PROBE {
        let ts = now - chrono::Duration::hours(offset);
        let candidate = dir.join(format!(
            "{ERRORS_JSONL_PREFIX}.{}",
            ts.format("%Y-%m-%d-%H")
        ));
        if std::fs::symlink_metadata(&candidate).is_ok_and(|m| m.file_type().is_file()) {
            return Some(candidate);
        }
    }
    // Fallback for historical logs older than 48h or bare `errors.jsonl`:
    // one pass keeping the greatest regular-file name, bounded O(<=4,096).
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .take(MAX_SPILL_DIR_ENTRIES)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_valid_errors_jsonl_filename)
        })
        .max()
}

/// Runs a blocking directory scan on the blocking pool so it never holds a
/// runtime worker. `None` only when the task panicked or the runtime is
/// shutting down; callers answer as if nothing were found.
async fn on_blocking_pool<T: Send + 'static>(
    scan: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    tokio::task::spawn_blocking(scan).await.ok()
}

async fn read_text_file(
    path: &Path,
    content_type: &'static str,
) -> (StatusCode, [(header::HeaderName, &'static str); 2], String) {
    match read_to_string_capped(path, MAX_CROSS_VERIFY_CSV_BYTES).await {
        Ok(body) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, content_type),
                (header::CACHE_CONTROL, "no-store"),
            ],
            body,
        ),
        Err(CappedReadError::NotFound) => (
            StatusCode::NOT_FOUND,
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            "{\"error\":\"file not found\"}".to_string(),
        ),
        Err(CappedReadError::TooLarge) => {
            tracing::warn!(file = ?path.file_name(), "debug read_text_file exceeded size cap");
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                [
                    (header::CONTENT_TYPE, "application/json"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                "{\"error\":\"file exceeds max size\"}".to_string(),
            )
        }
        Err(CappedReadError::Io(err)) => {
            tracing::warn!(%err, file = ?path.file_name(), "debug read_text_file failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [
                    (header::CONTENT_TYPE, "application/json"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                "{\"error\":\"file read failed\"}".to_string(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn spill_status_body() -> String {
        spill_status_body_in(&resolve_spill_dir())
    }

    /// O(1) sweep S4 (2026-10-03): every directory scan behind a handler
    /// runs on the blocking pool. A bare `read_dir` in an async handler
    /// holds a runtime worker for as long as the disk takes.
    #[test]
    fn every_handler_scan_runs_on_the_blocking_pool() {
        let src = include_str!("debug.rs");
        let production = tickvault_common::source_scan::production_code_only(src);
        for (handler, scan) in [
            (
                "pub async fn logs_jsonl_latest(",
                "logs_jsonl_latest_in(resolve_logs_dir())",
            ),
            (
                "pub async fn logs_jsonl_latest_in(",
                "on_blocking_pool(move || newest_jsonl(",
            ),
            (
                "pub async fn spill_status(",
                "spill_status_in(resolve_spill_dir())",
            ),
            (
                "pub async fn spill_status_in(",
                "on_blocking_pool(move || spill_status_body_in(",
            ),
            (
                "pub async fn cross_verify_latest",
                "on_blocking_pool(move || newest_cross_verify_csv(",
            ),
        ] {
            let rest = production.split(handler).nth(1).expect("handler exists");
            // Up to the next top-level item, so one handler's check cannot
            // be satisfied by its neighbour.
            let end = ["\nfn ", "\npub ", "\nasync fn "]
                .iter()
                .filter_map(|item| rest.find(item))
                .min()
                .unwrap_or(rest.len());
            let body = &rest[..end];
            assert!(
                body.contains(scan),
                "{handler} must run its scan via `{scan}`"
            );
        }
    }

    /// Process-global env-var lock. Plain `cargo test` runs every `#[test]`
    /// in this binary as a parallel THREAD of ONE process, and
    /// `LOGS_DIR_ENV` / `SPILL_DIR_ENV` are process-global state — two
    /// tests mutating them concurrently race. Reproduced locally at 3/60
    /// runs (`spill_status_reports_real_counts_when_dir_populated` reads
    /// `"exists":false` after its sibling swaps the var); on CI this was
    /// the chronic "Coverage & Perf" red, because that job runs plain
    /// `cargo test` under llvm-cov while the green Test (api) job uses
    /// nextest, whose process-per-test isolation masks the race.
    /// Every test that sets/removes/depends-on these vars takes this lock
    /// first. Poison is swallowed so one failing test doesn't cascade.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Minimal tempdir helper — avoids pulling in the `tempfile` crate
    /// (which isn't in the workspace deps). Returns a unique
    /// per-invocation path under the OS temp dir. Caller is responsible
    /// for cleanup on drop via the `DropDir` guard.
    fn mktemp(prefix: &str) -> DropDir {
        static CTR: AtomicU64 = AtomicU64::new(0);
        let n = CTR.fetch_add(1, Ordering::SeqCst);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("tv-debug-{prefix}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create tmp dir");
        DropDir(path)
    }

    struct DropDir(PathBuf);
    impl DropDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for DropDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolve_logs_dir_respects_env_override() {
        let _env = env_guard();
        // SAFETY: set_var/remove_var mutate the process environment; the
        // ENV_LOCK guard above serializes every test that touches it.
        unsafe {
            std::env::set_var(LOGS_DIR_ENV, "/tmp/tickvault-debug-test");
        }
        let dir = resolve_logs_dir();
        assert_eq!(dir, PathBuf::from("/tmp/tickvault-debug-test"));
        unsafe {
            std::env::remove_var(LOGS_DIR_ENV);
        }
    }

    #[test]
    fn resolve_logs_dir_default_when_env_unset() {
        let _env = env_guard();
        unsafe {
            std::env::remove_var(LOGS_DIR_ENV);
        }
        let dir = resolve_logs_dir();
        assert_eq!(dir, PathBuf::from(DEFAULT_LOGS_DIR));
    }

    #[test]
    fn resolve_logs_dir_ignores_whitespace_env() {
        let _env = env_guard();
        unsafe {
            std::env::set_var(LOGS_DIR_ENV, "   ");
        }
        let dir = resolve_logs_dir();
        assert_eq!(dir, PathBuf::from(DEFAULT_LOGS_DIR));
        unsafe {
            std::env::remove_var(LOGS_DIR_ENV);
        }
    }

    #[test]
    fn newest_jsonl_picks_latest_by_lex_order() {
        let tmp = mktemp("newest_jsonl");
        let dir = tmp.path();
        fs::write(dir.join("errors.jsonl.2026-04-18-15"), "").unwrap();
        fs::write(dir.join("errors.jsonl.2026-04-18-17"), "").unwrap();
        fs::write(dir.join("errors.jsonl.2026-04-18-16"), "").unwrap();
        fs::write(dir.join("unrelated.log"), "").unwrap();

        let newest = newest_jsonl(dir).expect("should find one");
        assert!(
            newest
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with("2026-04-18-17")
        );
    }

    #[test]
    fn newest_jsonl_returns_none_when_dir_empty() {
        let tmp = mktemp("test");
        assert!(newest_jsonl(tmp.path()).is_none());
    }

    #[test]
    fn newest_jsonl_returns_none_when_no_match() {
        let tmp = mktemp("test");
        fs::write(tmp.path().join("app.log"), "").unwrap();
        fs::write(tmp.path().join("other.txt"), "").unwrap();
        assert!(newest_jsonl(tmp.path()).is_none());
    }

    #[test]
    fn newest_jsonl_returns_none_when_dir_missing() {
        let path = PathBuf::from("/nonexistent/path/claude-debug-test");
        assert!(newest_jsonl(&path).is_none());
    }

    #[tokio::test]
    async fn read_text_file_returns_404_when_missing() {
        let path = PathBuf::from("/nonexistent/claude-debug-test.md");
        let (status, _, body) = read_text_file(&path, "text/markdown").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("file not found"));
    }

    #[tokio::test]
    async fn read_text_file_returns_200_with_contents() {
        let tmp = mktemp("test");
        let path = tmp.path().join("summary.md");
        fs::write(&path, "# Errors\nnovel=0\n").unwrap();
        let (status, _, body) = read_text_file(&path, "text/markdown").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("novel=0"));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: ENV_LOCK must cover the await that reads the env var; each tokio::test is its own current-thread runtime, so no other task on this runtime can wait on it.
    async fn logs_summary_returns_404_when_file_missing() {
        let _env = env_guard();
        unsafe {
            std::env::set_var(LOGS_DIR_ENV, "/nonexistent-tickvault-logs-test");
        }
        let response = logs_summary().await.into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        unsafe {
            std::env::remove_var(LOGS_DIR_ENV);
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: ENV_LOCK must cover the await that reads the env var; each tokio::test is its own current-thread runtime, so no other task on this runtime can wait on it.
    async fn logs_jsonl_latest_returns_404_when_dir_empty() {
        let _env = env_guard();
        let tmp = mktemp("test");
        unsafe {
            std::env::set_var(LOGS_DIR_ENV, tmp.path().to_str().unwrap());
        }
        let response = logs_jsonl_latest().await.into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        unsafe {
            std::env::remove_var(LOGS_DIR_ENV);
        }
    }

    #[test]
    fn read_tail_serves_a_small_file_whole() {
        let tmp = mktemp("tail-whole");
        let path = tmp.path().join("errors.jsonl.2026-10-26-09");
        fs::write(&path, "{\"a\":1}\n{\"b\":2}\n").unwrap();
        let tail = read_tail(&path, MAX_JSONL_RESPONSE_BYTES).unwrap();
        assert!(!tail.truncated);
        assert_eq!(tail.file_bytes, 16);
        assert_eq!(tail.body, "{\"a\":1}\n{\"b\":2}\n");
    }

    #[test]
    fn read_tail_caps_a_large_file_at_a_line_boundary() {
        // Audit J4: a file over the cap is served as its tail, never read
        // whole, and the cut line is dropped.
        let tmp = mktemp("tail-cut");
        let path = tmp.path().join("errors.jsonl.2026-10-26-09");
        let line = "{\"message\":\"storm\"}\n";
        let body = line.repeat(100);
        fs::write(&path, &body).unwrap();
        // A cap that lands mid-line: 10 whole lines plus half of one.
        let cap = (line.len() * 10 + line.len() / 2) as u64;
        let tail = read_tail(&path, cap).unwrap();
        assert!(tail.truncated);
        assert_eq!(tail.file_bytes, body.len() as u64);
        assert_eq!(tail.body, line.repeat(10));
        assert!(tail.body.len() as u64 <= cap);
    }

    #[test]
    fn read_tail_errors_on_a_missing_file() {
        let tmp = mktemp("tail-missing");
        assert!(read_tail(&tmp.path().join("nope"), 1024).is_err());
    }

    #[test]
    fn read_tail_with_no_newline_in_the_tail_serves_nothing_rather_than_half_a_line() {
        let tmp = mktemp("tail-noline");
        let path = tmp.path().join("errors.jsonl.2026-10-26-09");
        fs::write(&path, "x".repeat(4096)).unwrap();
        let tail = read_tail(&path, 100).unwrap();
        assert!(tail.truncated);
        assert_eq!(tail.file_bytes, 4096);
        assert!(tail.body.is_empty());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: ENV_LOCK must cover the await that reads the env var; each tokio::test is its own current-thread runtime, so no other task on this runtime can wait on it.
    async fn logs_jsonl_latest_answers_404_when_the_newest_entry_cannot_be_read() {
        // Wave-25: a stray directory or `.tmp` file carrying the `errors.jsonl`
        // prefix is ignored by `newest_jsonl`, never shadowing real logs and
        // never leaking the host directory path in 404 JSON bodies.
        let _env = env_guard();
        let tmp = mktemp("jsonl-unreadable");
        fs::create_dir(tmp.path().join("errors.jsonl.2026-10-26-09")).unwrap();
        fs::write(tmp.path().join("errors.jsonl.tmp"), b"noise\n").unwrap();
        unsafe {
            std::env::set_var(LOGS_DIR_ENV, tmp.path().to_str().unwrap());
        }
        let response = logs_jsonl_latest().await;
        unsafe {
            std::env::remove_var(LOGS_DIR_ENV);
        }
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("no errors.jsonl file present"), "{text}");
        assert!(
            !text.contains(tmp.path().to_str().unwrap()),
            "host filesystem path must never leak in 404 body: {text}"
        );

        // Also cover the `Some(Err(err))` read-failure branch when a valid
        // regular `errors.jsonl.*` file exists but cannot be opened (e.g.
        // mode 000): must return 503 SERVICE_UNAVAILABLE with basename only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let unreadable = tmp.path().join("errors.jsonl.2026-10-26-10");
            fs::write(&unreadable, b"{\"code\":\"TEST\"}\n").unwrap();
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
            unsafe {
                std::env::set_var(LOGS_DIR_ENV, tmp.path().to_str().unwrap());
            }
            let resp2 = logs_jsonl_latest().await;
            unsafe {
                std::env::remove_var(LOGS_DIR_ENV);
            }
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o644)).unwrap();
            if resp2.status() == StatusCode::SERVICE_UNAVAILABLE {
                let body2 = axum::body::to_bytes(resp2.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let text2 = std::str::from_utf8(&body2).unwrap();
                assert!(
                    text2.contains("\"file\":\"errors.jsonl.2026-10-26-10\""),
                    "expected redacted basename only: {text2}"
                );
                assert!(
                    !text2.contains(tmp.path().to_str().unwrap()),
                    "host filesystem path must never leak on read error: {text2}"
                );
            }
            // Cover `read_text_file` 503 on unreadable file + 413 on TooLarge via `read_to_string_capped`.
            let summary_file = tmp.path().join("unreadable.txt");
            fs::write(&summary_file, b"hello").unwrap();
            fs::set_permissions(&summary_file, fs::Permissions::from_mode(0o000)).unwrap();
            let (st_io, _, _) = read_text_file(&summary_file, "text/plain").await;
            fs::set_permissions(&summary_file, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(matches!(
                st_io,
                StatusCode::SERVICE_UNAVAILABLE | StatusCode::OK
            ));
            let too_big = read_to_string_capped(&summary_file, 2).await;
            assert!(matches!(too_big, Err(CappedReadError::TooLarge)));
            // Cover O(48) fast path in `newest_jsonl` with current UTC hour file.
            let now_hour = chrono::Utc::now().format("%Y-%m-%d-%H");
            let fresh = tmp.path().join(format!("{ERRORS_JSONL_PREFIX}.{now_hour}"));
            fs::write(&fresh, b"{}\n").unwrap();
            assert_eq!(newest_jsonl(tmp.path()).as_deref(), Some(fresh.as_path()));
        }

        // Cover `remaining == 0` truncation guard in `accumulate_matching_files_budgeted`.
        let mut remaining = 0usize;
        let mut truncated = false;
        let mut count = 0u64;
        let mut bytes = 0u64;
        let mut newest = None;
        accumulate_matching_files_budgeted(
            tmp.path(),
            |_| true,
            &mut remaining,
            &mut truncated,
            &mut count,
            &mut bytes,
            &mut newest,
        );
        assert!(truncated, "zero remaining budget must flag truncated=true");
        assert_eq!(count, 0);
    }

    #[test]
    fn jsonl_response_cap_matches_the_cross_verify_cap() {
        assert_eq!(MAX_JSONL_RESPONSE_BYTES, MAX_CROSS_VERIFY_CSV_BYTES);
        assert_eq!(MAX_JSONL_RESPONSE_BYTES, 10 * 1024 * 1024);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: ENV_LOCK must cover the await that reads the env var; each tokio::test is its own current-thread runtime, so no other task on this runtime can wait on it.
    async fn logs_jsonl_latest_serves_a_small_file_untruncated() {
        let _env = env_guard();
        let tmp = mktemp("jsonl-small");
        fs::write(
            tmp.path().join("errors.jsonl.2026-10-26-09"),
            "{\"m\":\"x\"}\n",
        )
        .unwrap();
        unsafe {
            std::env::set_var(LOGS_DIR_ENV, tmp.path().to_str().unwrap());
        }
        let response = logs_jsonl_latest().await;
        unsafe {
            std::env::remove_var(LOGS_DIR_ENV);
        }
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get(TRUNCATED_HEADER).unwrap(), "false");
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"{\"m\":\"x\"}\n");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: ENV_LOCK must cover the await that reads the env var; each tokio::test is its own current-thread runtime, so no other task on this runtime can wait on it.
    async fn logs_jsonl_latest_marks_a_file_over_the_cap_as_truncated() {
        let _env = env_guard();
        let tmp = mktemp("jsonl-big");
        let line = format!("{{\"message\":\"{}\"}}\n", "e".repeat(1000));
        let lines = (MAX_JSONL_RESPONSE_BYTES as usize / line.len()) + 50;
        fs::write(
            tmp.path().join("errors.jsonl.2026-10-26-09"),
            line.repeat(lines),
        )
        .unwrap();
        unsafe {
            std::env::set_var(LOGS_DIR_ENV, tmp.path().to_str().unwrap());
        }
        let response = logs_jsonl_latest().await;
        unsafe {
            std::env::remove_var(LOGS_DIR_ENV);
        }
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get(TRUNCATED_HEADER).unwrap(), "true");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        let first = text.lines().next().unwrap();
        assert!(
            first.starts_with("{\"truncated\":true,\"file_bytes\":"),
            "{first}"
        );
        // Marker line plus at most the cap.
        assert!(body.len() as u64 <= MAX_JSONL_RESPONSE_BYTES + 128);
        assert!(text.lines().skip(1).all(|l| l == line.trim_end()));
    }

    #[test]
    fn resolve_spill_dir_default_when_env_unset() {
        let _env = env_guard();
        unsafe {
            std::env::remove_var(SPILL_DIR_ENV);
        }
        assert_eq!(resolve_spill_dir(), PathBuf::from(DEFAULT_SPILL_DIR));
    }

    #[test]
    fn resolve_spill_dir_respects_env_override() {
        let _env = env_guard();
        unsafe {
            std::env::set_var(SPILL_DIR_ENV, "/tmp/tv-spill-test");
        }
        assert_eq!(resolve_spill_dir(), PathBuf::from("/tmp/tv-spill-test"));
        unsafe {
            std::env::remove_var(SPILL_DIR_ENV);
        }
    }

    #[test]
    fn scan_spill_category_returns_zero_when_dir_missing() {
        let path = PathBuf::from("/nonexistent/spill-test-dir");
        let (count, bytes, newest, truncated) = scan_spill_category(&path);
        assert_eq!(count, 0);
        assert_eq!(bytes, 0);
        assert!(newest.is_none());
        assert!(!truncated);
    }

    #[test]
    fn scan_spill_category_counts_bin_files_and_picks_newest() {
        let tmp = mktemp("scan_spill");
        let dir = tmp.path();
        fs::write(dir.join("ticks-1.bin"), b"abc").unwrap();
        fs::write(dir.join("ticks-2.bin"), b"defgh").unwrap();
        fs::write(dir.join("not-spill.txt"), b"ignored").unwrap();
        let (count, bytes, newest, truncated) = scan_spill_category(dir);
        assert_eq!(count, 2);
        assert_eq!(bytes, 8);
        assert!(newest.is_some());
        assert!(!truncated);
    }

    #[test]
    fn json_escape_handles_quotes_and_backslashes() {
        assert_eq!(json_escape("simple"), "simple");
        assert_eq!(json_escape(r#"path"with"quotes"#), r#"path\"with\"quotes"#);
        assert_eq!(json_escape(r"back\slash"), r"back\\slash");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: ENV_LOCK must cover the await that reads the env var; each tokio::test is its own current-thread runtime, so no other task on this runtime can wait on it.
    async fn spill_status_returns_200_with_categories_even_when_dir_missing() {
        let _env = env_guard();
        unsafe {
            std::env::set_var(SPILL_DIR_ENV, "/nonexistent/spill-test-dir-xyz");
        }
        let response = spill_status().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body).unwrap();
        assert!(body_str.contains("\"exists\":false"));
        assert!(body_str.contains("\"ticks\""));
        assert!(body_str.contains("\"candles\""));
        assert!(body_str.contains("\"depth\""));
        assert!(body_str.contains("\"audit_quarantine\""));
        assert!(body_str.contains("\"file_count\":0"));
        unsafe {
            std::env::remove_var(SPILL_DIR_ENV);
        }
    }

    // -------------------------------------------------------------------
    // GET /api/debug/cross-verify/latest (visibility directive 2026-06-10)
    // -------------------------------------------------------------------

    #[test]
    fn newest_cross_verify_csv_excludes_summary_json_and_foreign_files() {
        // Pre-impl findings H3 + S-H2: the sibling .summary.json shares the
        // prefix and sorts AFTER the .csv for the same date — the strict
        // .csv suffix predicate must keep it (and foreign files) out.
        let tmp = mktemp("cv_newest");
        let dir = tmp.path();
        fs::write(dir.join("cross-verify-1m-2026-06-09.csv"), "h\n").unwrap();
        fs::write(dir.join("cross-verify-1m-2026-06-10.csv"), "h\n").unwrap();
        fs::write(dir.join("cross-verify-1m-2026-06-10.summary.json"), "{}").unwrap();
        fs::write(dir.join("evil.csv"), "h\n").unwrap();
        fs::write(dir.join("unrelated.txt"), "x").unwrap();
        let newest = newest_cross_verify_csv(dir).expect("should find a csv");
        assert_eq!(
            newest.file_name().unwrap().to_str().unwrap(),
            "cross-verify-1m-2026-06-10.csv"
        );
    }

    #[test]
    fn newest_cross_verify_csv_returns_none_when_dir_missing_or_empty() {
        assert!(newest_cross_verify_csv(Path::new("/nonexistent/cv-test")).is_none());
        let tmp = mktemp("cv_empty");
        assert!(newest_cross_verify_csv(tmp.path()).is_none());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: ENV_LOCK must cover the await that reads the env var; each tokio::test is its own current-thread runtime, so no other task on this runtime can wait on it.
    async fn cross_verify_latest_returns_404_when_missing() {
        let _env = env_guard();
        unsafe {
            std::env::set_var(CROSS_VERIFY_DIR_ENV, "/nonexistent-tv-cross-verify-test");
        }
        let response = cross_verify_latest().await.into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body).unwrap();
        assert!(body_str.contains("no cross-verify run yet"));
        // Pre-impl finding S-M1: the resolved filesystem path must NOT be
        // disclosed in the 404 body.
        assert!(!body_str.contains("nonexistent-tv-cross-verify-test"));
        unsafe {
            std::env::remove_var(CROSS_VERIFY_DIR_ENV);
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: ENV_LOCK must cover the await that reads the env var; each tokio::test is its own current-thread runtime, so no other task on this runtime can wait on it.
    async fn cross_verify_latest_returns_200_with_content() {
        let _env = env_guard();
        let tmp = mktemp("cv_latest");
        let csv = "run_ts,trading_date,security_id\n1,2026-06-10,13\n";
        fs::write(tmp.path().join("cross-verify-1m-2026-06-10.csv"), csv).unwrap();
        unsafe {
            std::env::set_var(CROSS_VERIFY_DIR_ENV, tmp.path().to_str().unwrap());
        }
        let response = cross_verify_latest().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).expect("valid JSON");
        assert_eq!(v["date"], "2026-06-10");
        assert_eq!(v["csv_file"], "cross-verify-1m-2026-06-10.csv");
        assert_eq!(v["mismatch_rows"], 1, "header excluded from the count");
        assert!(v["summary"].is_null(), "no summary.json on disk → null");
        assert_eq!(v["csv"].as_str().unwrap(), csv, "CSV served verbatim");
        unsafe {
            std::env::remove_var(CROSS_VERIFY_DIR_ENV);
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: ENV_LOCK must cover the await that reads the env var; each tokio::test is its own current-thread runtime, so no other task on this runtime can wait on it.
    async fn cross_verify_latest_merges_summary_json() {
        let _env = env_guard();
        let tmp = mktemp("cv_summary");
        fs::write(
            tmp.path().join("cross-verify-1m-2026-06-10.csv"),
            "header-only\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("cross-verify-1m-2026-06-10.summary.json"),
            r#"{"compared":91230,"mismatches":0,"degraded":false}"#,
        )
        .unwrap();
        unsafe {
            std::env::set_var(CROSS_VERIFY_DIR_ENV, tmp.path().to_str().unwrap());
        }
        let response = cross_verify_latest().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).expect("valid JSON");
        assert_eq!(v["mismatch_rows"], 0, "header-only CSV = zero mismatches");
        assert_eq!(v["summary"]["compared"], 91_230);
        assert_eq!(v["summary"]["degraded"], false);
        unsafe {
            std::env::remove_var(CROSS_VERIFY_DIR_ENV);
        }
    }

    #[test]
    fn resolve_cross_verify_dir_default_and_override() {
        let _env = env_guard();
        unsafe {
            std::env::remove_var(CROSS_VERIFY_DIR_ENV);
        }
        assert_eq!(
            resolve_cross_verify_dir(),
            PathBuf::from(DEFAULT_CROSS_VERIFY_DIR)
        );
        unsafe {
            std::env::set_var(CROSS_VERIFY_DIR_ENV, "/tmp/tv-cv-test");
        }
        assert_eq!(resolve_cross_verify_dir(), PathBuf::from("/tmp/tv-cv-test"));
        unsafe {
            std::env::remove_var(CROSS_VERIFY_DIR_ENV);
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: ENV_LOCK must cover the await that reads the env var; each tokio::test is its own current-thread runtime, so no other task on this runtime can wait on it.
    async fn spill_status_reports_real_counts_when_dir_populated() {
        let _env = env_guard();
        let tmp = mktemp("spill_status");
        // Create category subdirs with one bin each
        for kind in ["ticks", "candles", "depth"] {
            let cat_dir = tmp.path().join(kind);
            fs::create_dir_all(&cat_dir).unwrap();
            fs::write(cat_dir.join(format!("{kind}-2026-04-19.bin")), b"hello").unwrap();
        }
        unsafe {
            std::env::set_var(SPILL_DIR_ENV, tmp.path().to_str().unwrap());
        }
        let response = spill_status().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body).unwrap();
        assert!(body_str.contains("\"exists\":true"));
        assert!(body_str.contains("\"file_count\":1"));
        assert!(body_str.contains("\"total_bytes\":5"));
        assert!(body_str.contains("ticks-2026-04-19.bin"));
        unsafe {
            std::env::remove_var(SPILL_DIR_ENV);
        }
    }

    #[test]
    fn spill_status_reports_the_top_volume_ilp_folder() {
        // 2026-10-13 (top_volume spill plan item 7): the top_volume folder is
        // a category, and ILP spill files are counted.
        let _env = env_guard();
        let tmp = mktemp("spill_status_tv");
        let cat_dir = tmp.path().join("top_volume");
        fs::create_dir_all(&cat_dir).unwrap();
        fs::write(cat_dir.join("top_volume-dhan-490000.ilp"), b"row\n").unwrap();
        unsafe {
            std::env::set_var(SPILL_DIR_ENV, tmp.path().to_str().unwrap());
        }
        let body = spill_status_body();
        unsafe {
            std::env::remove_var(SPILL_DIR_ENV);
        }
        let v: serde_json::Value = serde_json::from_str(&body).expect("valid json");
        assert_eq!(v["categories"]["top_volume"]["file_count"], 1, "{body}");
        assert_eq!(v["categories"]["top_volume"]["total_bytes"], 4, "{body}");
        assert_eq!(
            v["categories"]["top_volume"]["newest_file"],
            "top_volume-dhan-490000.ilp"
        );
        assert_eq!(v["categories"]["top_volume"]["truncated"], false);
    }

    #[test]
    fn spill_status_counts_flat_replaying_candle_seals_and_depth_dspl() {
        let _env = env_guard();
        let tmp = mktemp("spill_status_seals_dspl");
        let replaying = tmp.path().join("replaying");
        let archive = tmp.path().join("archive");
        let refused = tmp.path().join("refused");
        let depth = tmp.path().join("depth");
        fs::create_dir_all(&replaying).unwrap();
        fs::create_dir_all(&archive).unwrap();
        fs::create_dir_all(&refused).unwrap();
        fs::create_dir_all(&depth).unwrap();

        // Active flat seal spills + DLQ (.ndjson) + rotated + overflow + staged replaying
        fs::write(tmp.path().join("seals_v4-2026-12-02.bin"), b"12345").unwrap();
        fs::write(tmp.path().join("seals_v4-2026-12-02.bin.1"), b"1234").unwrap();
        fs::write(tmp.path().join("seals_v4-2026-12-02.ndjson"), b"123456").unwrap();
        fs::write(replaying.join("seals_v4-2026-12-01.bin.overflow"), b"123").unwrap();
        // Ignored finished/refused folders
        fs::write(archive.join("seals_v4-2026-11-30.bin"), b"999999").unwrap();
        fs::write(refused.join("seals_v4-2026-11-29.bin"), b"888888").unwrap();
        // Legacy top-level tick spill stays in legacy_top_level (not double-counted)
        fs::write(tmp.path().join("ticks-20261202.bin"), b"ab").unwrap();
        // Modern length-framed depth spill
        fs::write(depth.join("depth-dhan-490000.dspl"), b"1234567").unwrap();

        unsafe {
            std::env::set_var(SPILL_DIR_ENV, tmp.path().to_str().unwrap());
        }
        let body = spill_status_body();
        unsafe {
            std::env::remove_var(SPILL_DIR_ENV);
        }

        let v: serde_json::Value = serde_json::from_str(&body).expect("valid json");
        assert_eq!(v["categories"]["candles"]["file_count"], 4, "{body}");
        assert_eq!(v["categories"]["candles"]["total_bytes"], 18, "{body}");
        assert_eq!(v["categories"]["depth"]["file_count"], 1, "{body}");
        assert_eq!(v["categories"]["depth"]["total_bytes"], 7, "{body}");
        assert_eq!(
            v["categories"]["depth"]["newest_file"],
            "depth-dhan-490000.dspl"
        );
        assert_eq!(v["legacy_top_level"]["file_count"], 1, "{body}");
        assert_eq!(v["legacy_top_level"]["total_bytes"], 2, "{body}");
        assert!(is_seal_spill_filename("seals_v4-2026-12-02.bin.2.overflow"));
        assert!(is_seal_spill_filename("seals_v4-2026-12-02.ndjson.1"));
        assert!(is_seal_spill_filename(
            "seals-2026-12-02.ndjson.overflow.12345"
        ));
        assert!(!is_seal_spill_filename("ticks-20261202.bin"));
        assert!(!is_seal_spill_filename("seals_v4-2026-12-02.txt"));
    }

    #[test]
    fn spill_status_counts_audit_tables_and_sibling_dlq_excluding_tmp_quarantine_and_archive() {
        let _env = env_guard();
        let root = mktemp("spill_status_audit_dlq");
        let spill = root.path().join("spill");
        let dlq = root.path().join("dlq");
        let audit_order = spill.join("audit").join("order_audit");
        let audit_pnl = spill.join("audit").join("pnl_audit");
        let audit_quarantine = audit_order.join("quarantine");
        let dlq_replaying = dlq.join("replaying");
        let dlq_archive = dlq.join("archive");
        let dlq_refused = dlq.join("refused");

        for d in [
            &audit_order,
            &audit_pnl,
            &audit_quarantine,
            &dlq_replaying,
            &dlq_archive,
            &dlq_refused,
        ] {
            fs::create_dir_all(d).unwrap();
        }

        fs::write(
            audit_order.join("00000000000000000001-10-0000000001-5.ilp"),
            b"1234",
        )
        .unwrap();
        fs::write(
            audit_pnl.join("00000000000000000002-10-0000000002-3.ilp"),
            b"12345",
        )
        .unwrap();
        // In-progress .ilp.tmp is excluded from active `audit`; quarantined files
        // are excluded from `audit` and surfaced in `audit_quarantine`.
        fs::write(audit_order.join("partial.ilp.tmp"), b"999999").unwrap();
        fs::write(audit_quarantine.join("bad.ilp"), b"888888").unwrap();

        // Active DLQ + staged replaying files
        fs::write(dlq.join("seals_v4-2026-12-03.ndjson"), b"abcdef").unwrap();
        fs::write(dlq_replaying.join("seals_v4-2026-12-02.ndjson.1"), b"xyz").unwrap();
        // Tier-3 CAS DLQ active + replaying files appear ONLY in `cas_dlq`; corrupt/quarantine ONLY in `cas_dlq_corrupt`
        let dlq_cas = dlq.join("cas");
        let dlq_cas_replaying = dlq_cas.join("replaying");
        let dlq_cas_quarantine = dlq_cas.join("quarantine");
        fs::create_dir_all(&dlq_cas_replaying).unwrap();
        fs::create_dir_all(&dlq_cas_quarantine).unwrap();
        fs::write(dlq_cas.join("cas_v1-2026-12-10.ndjson"), b"{\"v\":1}\n").unwrap();
        fs::write(
            dlq_cas_replaying.join("cas_v1-2026-12-09.ndjson"),
            b"{\"v\":1}\n",
        )
        .unwrap();
        fs::write(
            dlq_cas_quarantine.join("cas_v1-2026-12-08.ndjson.corrupt.1"),
            b"bad",
        )
        .unwrap();
        fs::write(
            dlq_cas_quarantine.join("cas_v1-2026-12-08.rejected-lines"),
            b"refused",
        )
        .unwrap();
        fs::write(
            dlq_cas_quarantine.join("cas_v1-2026-12-07.ndjson.refused.1.1"),
            b"400x",
        )
        .unwrap();
        // Separate held-cas_snapshots-*.ilp from regular ticks spills in `spill/ticks/`
        // (0-byte already-drained held-cas file must NOT count as waiting; quarantined
        // held-cas file in `ticks/quarantine/` must surface in `cas_dlq_corrupt`).
        let spill_ticks = spill.join("ticks");
        let spill_ticks_q = spill_ticks.join("quarantine");
        fs::create_dir_all(&spill_ticks_q).unwrap();
        fs::write(spill_ticks.join("ticks-dhan-490000.ilp"), b"tick\n").unwrap();
        fs::write(
            spill_ticks.join("held-cas_snapshots-dhan-490000.ilp"),
            b"cas-held\n",
        )
        .unwrap();
        fs::write(spill_ticks.join("held-cas_snapshots-dhan-489999.ilp"), b"").unwrap();
        fs::write(
            spill_ticks_q.join("held-cas_snapshots-dhan-489998.ilp"),
            b"qcas!",
        )
        .unwrap();
        // Wave-22: 6th audit table `cas_session_audit` is also scanned under `audit`
        let audit_cas = spill.join("audit").join("cas_session_audit");
        fs::create_dir_all(&audit_cas).unwrap();
        fs::write(
            audit_cas.join("00000000000000000003-10-0000000003-1.ilp"),
            b"123",
        )
        .unwrap();
        // Archived / refused DLQ files must NOT be counted
        fs::write(dlq_archive.join("seals_v4-2026-12-01.ndjson"), b"777777").unwrap();
        fs::write(dlq_refused.join("seals_v4-2026-11-30.ndjson"), b"666666").unwrap();

        unsafe {
            std::env::set_var(SPILL_DIR_ENV, spill.to_str().unwrap());
            std::env::remove_var(DLQ_DIR_ENV);
        }
        let body = spill_status_body();
        unsafe {
            std::env::remove_var(SPILL_DIR_ENV);
        }

        let v: serde_json::Value = serde_json::from_str(&body).expect("valid json");
        assert_eq!(v["categories"]["ticks"]["file_count"], 1, "{body}");
        assert_eq!(v["categories"]["ticks"]["total_bytes"], 5, "{body}");
        assert_eq!(
            v["categories"]["held_cas_snapshots"]["file_count"], 1,
            "{body}"
        );
        assert_eq!(
            v["categories"]["held_cas_snapshots"]["total_bytes"], 9,
            "{body}"
        );
        assert_eq!(v["categories"]["audit"]["file_count"], 3, "{body}");
        assert_eq!(v["categories"]["audit"]["total_bytes"], 12, "{body}");
        assert_eq!(
            v["categories"]["audit_quarantine"]["file_count"], 1,
            "{body}"
        );
        assert_eq!(
            v["categories"]["audit_quarantine"]["total_bytes"], 6,
            "{body}"
        );
        assert_eq!(v["categories"]["dlq"]["file_count"], 2, "{body}");
        assert_eq!(v["categories"]["dlq"]["total_bytes"], 9, "{body}");
        assert_eq!(v["categories"]["cas_dlq"]["file_count"], 2, "{body}");
        assert_eq!(v["categories"]["cas_dlq"]["total_bytes"], 16, "{body}");
        assert_eq!(
            v["categories"]["cas_dlq_corrupt"]["file_count"], 4,
            "{body}"
        );
        assert_eq!(
            v["categories"]["cas_dlq_corrupt"]["total_bytes"], 19,
            "{body}"
        );

        // Explicit TV_DLQ_DIR override works independently of TV_SPILL_DIR
        let custom_dlq = root.path().join("custom_dlq");
        fs::create_dir_all(&custom_dlq).unwrap();
        fs::write(custom_dlq.join("seals_v4-2026-12-03.ndjson"), b"12345678").unwrap();
        unsafe {
            std::env::set_var(SPILL_DIR_ENV, spill.to_str().unwrap());
            std::env::set_var(DLQ_DIR_ENV, custom_dlq.to_str().unwrap());
        }
        let body2 = spill_status_body();
        unsafe {
            std::env::remove_var(SPILL_DIR_ENV);
            std::env::remove_var(DLQ_DIR_ENV);
        }
        let v2: serde_json::Value = serde_json::from_str(&body2).expect("valid json");
        assert_eq!(v2["categories"]["dlq"]["file_count"], 1, "{body2}");
        assert_eq!(v2["categories"]["dlq"]["total_bytes"], 8, "{body2}");

        let (st, hdrs, err_body) =
            service_unavailable_json("test_scan", "{\"error\":\"unavailable\"}");
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(hdrs[0], (header::CONTENT_TYPE, "application/json"));
        assert_eq!(hdrs[1], (header::CACHE_CONTROL, "no-store"));
        assert_eq!(err_body, "{\"error\":\"unavailable\"}");
    }

    #[test]
    fn read_tail_inner_prepends_exact_header_for_valid_and_invalid_utf8() {
        let tmp = mktemp("tail-header-utf8");
        // Valid UTF-8 truncated file
        let valid_path = tmp.path().join("errors.jsonl.2026-12-15-10");
        let line = "{\"msg\":\"ok\"}\n";
        fs::write(&valid_path, line.repeat(20)).unwrap();
        let cap = (line.len() * 5 + 3) as u64;
        let tail = read_tail_inner(&valid_path, cap, true).expect("read valid tail");
        assert!(tail.truncated);
        let (first_line, rest) = tail.body.split_once('\n').expect("header newline");
        let meta: serde_json::Value =
            serde_json::from_str(first_line).expect("truncation header is valid JSON");
        assert_eq!(meta["truncated"], true);
        assert_eq!(meta["file_bytes"], (line.len() * 20) as u64);
        assert_eq!(meta["served_bytes"], rest.len() as u64);
        assert_eq!(rest, line.repeat(5));

        // Invalid UTF-8 bytes inside truncated tail: replaced with U+FFFD and
        // `served_bytes` reflects the exact UTF-8-replaced payload byte length.
        let invalid_path = tmp.path().join("errors.jsonl.2026-12-15-11");
        let mut raw = Vec::new();
        raw.extend_from_slice(b"prefix-dropped-line\n");
        raw.extend_from_slice(b"{\"bad\":\"");
        raw.extend_from_slice(&[0xff, 0xfe]);
        raw.extend_from_slice(b"\"}\n");
        fs::write(&invalid_path, &raw).unwrap();
        let tail_bad =
            read_tail_inner(&invalid_path, (raw.len() - 5) as u64, true).expect("read bad tail");
        assert!(tail_bad.truncated);
        let (hdr, payload) = tail_bad.body.split_once('\n').expect("header newline");
        let meta_bad: serde_json::Value = serde_json::from_str(hdr).expect("valid header json");
        assert_eq!(meta_bad["file_bytes"], raw.len() as u64);
        assert_eq!(meta_bad["served_bytes"], payload.len() as u64);
        assert!(
            payload.contains('\u{FFFD}'),
            "invalid bytes must become U+FFFD"
        );

        // Non-truncated invalid UTF-8 tail (`prepend_header == false`).
        let small_bad = tmp.path().join("errors.jsonl.2026-12-15-12");
        fs::write(&small_bad, [b'{', 0xff, b'}', b'\n']).unwrap();
        let tail_small_bad =
            read_tail_inner(&small_bad, 1024, false).expect("read small invalid utf8 tail");
        assert!(!tail_small_bad.truncated);
        assert!(tail_small_bad.body.contains('\u{FFFD}'));

        // `read_to_string_capped_sync` covers Ok, NotFound, TooLarge, InvalidData, and Io (dir).
        let ok_file = tmp.path().join("small.txt");
        fs::write(&ok_file, "hello").unwrap();
        assert_eq!(
            read_to_string_capped_sync(&ok_file, 16).expect("ok read"),
            "hello"
        );
        assert!(matches!(
            read_to_string_capped_sync(&tmp.path().join("missing.txt"), 16),
            Err(CappedReadError::NotFound)
        ));
        assert!(matches!(
            read_to_string_capped_sync(&ok_file, 3),
            Err(CappedReadError::TooLarge)
        ));
        assert!(matches!(
            read_to_string_capped_sync(&small_bad, 1024),
            Err(CappedReadError::Io(_))
        ));
        assert!(matches!(
            read_to_string_capped_sync(tmp.path(), 16),
            Err(CappedReadError::Io(_))
        ));

        // `build_cross_verify_response_blocking` covers NotFound, ReadFailed, and Ok+summary.
        let missing_csv = tmp.path().join("cross-verify-1m-2026-12-15.csv");
        assert!(matches!(
            build_cross_verify_response_blocking(tmp.path(), &missing_csv),
            CrossVerifyOutcome::NotFound
        ));
        fs::write(&missing_csv, [0xff, 0xfe, b'\n']).unwrap();
        assert!(matches!(
            build_cross_verify_response_blocking(tmp.path(), &missing_csv),
            CrossVerifyOutcome::ReadFailed
        ));
        fs::write(&missing_csv, "col1,col2\nrow1,val1\n").unwrap();
        let summary_file = tmp.path().join("cross-verify-1m-2026-12-15.summary.json");
        fs::write(&summary_file, r#"{"compared":10,"mismatches":1}"#).unwrap();
        let CrossVerifyOutcome::Ok(json_body) =
            build_cross_verify_response_blocking(tmp.path(), &missing_csv)
        else {
            panic!("expected Ok cross-verify outcome");
        };
        let parsed: serde_json::Value = serde_json::from_str(&json_body).expect("valid json");
        assert_eq!(parsed["mismatch_rows"], 1);
        assert_eq!(parsed["summary"]["compared"], 10);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: ENV_LOCK serializes global semaphore/env state across tests.
    async fn debug_heavy_endpoints_shed_with_503_when_semaphore_saturated() {
        let _env = env_guard();
        let tmp = mktemp("heavy-sem");
        let p1 = DEBUG_HEAVY_SEMAPHORE.try_acquire().expect("first permit");
        let p2 = DEBUG_HEAVY_SEMAPHORE.try_acquire().expect("second permit");
        assert!(
            DEBUG_HEAVY_SEMAPHORE.try_acquire().is_err(),
            "cap must be exactly {DEBUG_HEAVY_CONCURRENCY_LIMIT}"
        );

        let log_resp = logs_jsonl_latest_in(tmp.path().to_path_buf()).await;
        assert_eq!(log_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let log_body = axum::body::to_bytes(log_resp.into_body(), usize::MAX)
            .await
            .expect("log 503 body");
        assert!(
            std::str::from_utf8(&log_body)
                .expect("utf8")
                .contains("too many concurrent log reads")
        );

        let cv_resp = cross_verify_latest().await.into_response();
        assert_eq!(cv_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let cv_body = axum::body::to_bytes(cv_resp.into_body(), usize::MAX)
            .await
            .expect("cv 503 body");
        assert!(
            std::str::from_utf8(&cv_body)
                .expect("utf8")
                .contains("too many concurrent cross-verify reads")
        );

        let sum_resp = logs_summary().await.into_response();
        assert_eq!(sum_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let sum_body = axum::body::to_bytes(sum_resp.into_body(), usize::MAX)
            .await
            .expect("summary 503 body");
        assert!(
            std::str::from_utf8(&sum_body)
                .expect("utf8")
                .contains("too many concurrent log summary reads")
        );

        let spill_resp = spill_status_in(tmp.path().to_path_buf())
            .await
            .into_response();
        assert_eq!(spill_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let spill_body = axum::body::to_bytes(spill_resp.into_body(), usize::MAX)
            .await
            .expect("spill 503 body");
        assert!(
            std::str::from_utf8(&spill_body)
                .expect("utf8")
                .contains("too many concurrent spill status scans")
        );

        drop((p1, p2));
        // Once permits are released, empty dir returns 404 (not 503) and spill_status returns 200.
        let after = logs_jsonl_latest_in(tmp.path().to_path_buf()).await;
        assert_eq!(after.status(), StatusCode::NOT_FOUND);
        let after_spill = spill_status_in(tmp.path().to_path_buf())
            .await
            .into_response();
        assert_eq!(after_spill.status(), StatusCode::OK);
    }

    #[test]
    fn cross_verify_latest_offloads_response_building_to_blocking_pool() {
        let src = include_str!("debug.rs");
        let production = tickvault_common::source_scan::production_code_only(src);
        let body = production
            .split("pub async fn cross_verify_latest")
            .nth(1)
            .expect("cross_verify_latest exists");
        let end = ["\nfn ", "\npub ", "\nasync fn "]
            .iter()
            .filter_map(|item| body.find(item))
            .min()
            .unwrap_or(body.len());
        let fn_body = &body[..end];
        assert!(
            fn_body.contains("on_blocking_pool(move || build_cross_verify_response_blocking("),
            "cross_verify_latest must offload CSV line counting, summary parse, and JSON serialization to on_blocking_pool"
        );
    }

    #[tokio::test]
    async fn test_read_text_file_and_errors_jsonl_filename_edge_branches() {
        assert!(is_valid_errors_jsonl_filename(ERRORS_JSONL_PREFIX));
        assert!(!is_valid_errors_jsonl_filename("errors.jsonl.tmp"));

        let tmp = mktemp("read-text-edge");
        // Sparse file strictly larger than MAX_CROSS_VERIFY_CSV_BYTES -> 413 PAYLOAD_TOO_LARGE.
        let huge = tmp.path().join("huge.csv");
        let f = std::fs::File::create(&huge).expect("create sparse file");
        f.set_len(MAX_CROSS_VERIFY_CSV_BYTES + 1)
            .expect("set sparse len");
        drop(f);
        let (status, _, body) = read_text_file(&huge, "text/csv").await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(body.contains("exceeds max size"), "body={body}");

        // Reading a directory as a file returns an Io error -> 503 SERVICE_UNAVAILABLE.
        let (dir_status, _, dir_body) = read_text_file(tmp.path(), "text/csv").await;
        assert_eq!(dir_status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(dir_body.contains("file read failed"), "body={dir_body}");
    }
}
