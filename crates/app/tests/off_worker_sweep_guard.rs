//! Source-scan ratchet — sweep S5 (2026-10-03): the cold loops that keep
//! running through the trading session do their disk, child-process and ILP
//! steps through `tickvault_storage::off_worker::off_worker`, never bare on a
//! tokio worker. The runtime has two workers, shared with the frame drain and
//! the socket readers, so one slow `df`, directory walk or HTTP flush on a
//! worker delays the live feed.
//!
//! Each row names a file and a call that must stay wrapped. The match is made
//! on whitespace-collapsed source so a rustfmt reflow does not trip it.

use std::fs;
use std::path::PathBuf;

/// `(file under the workspace root, wrapped call that must be present)`.
const WRAPPED: &[(&str, &str)] = &[
    // Every 60 s: `statvfs` can hang on a wedged disk — wrapped in a bounded
    // `spawn_blocking` timeout via `probe_disk_bounded`.
    (
        "crates/app/src/disk_pressure_boot.rs",
        "probe_disk_bounded(move || probe_disk_free_bytes(&probe_dir))",
    ),
    (
        "crates/app/src/disk_pressure_boot.rs",
        "tokio::time::timeout(timeout, tokio::task::spawn_blocking(probe))",
    ),
    // Attach retry loop (15 s / 60 s) while the main feed is live.
    (
        "crates/app/src/dhan_contract_universe.rs",
        "off_worker(|| read_contract_artifact_on_this_thread(date_ist))",
    ),
    (
        "crates/app/src/dhan_contract_universe.rs",
        "off_worker(|| read_symbol_map_on_this_thread(date_ist))",
    ),
    (
        "crates/app/src/depth20_static.rs",
        "off_worker(|| read_fno_spot_instruments_on_this_thread(date_ist))",
    ),
    (
        "crates/app/src/depth_seed.rs",
        "off_worker(|| read_depth_seed_on_this_thread(path))",
    ),
    // Per minute on the steering task, when the held set grows.
    (
        "crates/app/src/depth_subscription_view.rs",
        "off_worker(|| write_held_today_file(path, day, keys))",
    ),
    // Close of session and the once-a-day probe latch.
    (
        "crates/app/src/depth_rebalance.rs",
        "off_worker(|| { crate::depth_seed::write_depth_seed(&path, &seed)",
    ),
    (
        "crates/app/src/depth_rebalance.rs",
        "crate::depth_unsubscribe_probe::mark_probe_ran_today(&probe_latch, probe_day)",
    ),
    // Hourly log retention loops.
    (
        "crates/app/src/main.rs",
        "observability::sweep_errors_jsonl_retention(dir, RETENTION_HOURS)",
    ),
    (
        "crates/app/src/main.rs",
        "observability::sweep_app_log_retention(dir, RETENTION_HOURS)",
    ),
    // Daily build (also on a mid-session restart).
    (
        "crates/app/src/dhan_universe.rs",
        "off_worker(|| sweep_stale_artifacts(date, proven))",
    ),
    // Post-close ILP flushes.
    (
        "crates/app/src/tf_consistency_boot.rs",
        "off_worker(|| state.writer.flush())",
    ),
    (
        "crates/app/src/ws_connection_rollup.rs",
        "off_worker(|| writer.flush())",
    ),
    (
        "crates/app/src/table_storage_rollup.rs",
        "off_worker(|| writer.flush())",
    ),
    (
        "crates/app/src/feed_scoreboard_boot.rs",
        "off_worker(|| writer.flush())",
    ),
    (
        "crates/app/src/dhan_live_crossverify_boot.rs",
        "off_worker(|| w.flush())",
    ),
    (
        "crates/app/src/dhan_live_crossverify_boot.rs",
        "off_worker(|| { crate::xverify_day_record::read_spot_day_record(today) })",
    ),
    (
        "crates/app/src/dhan_live_crossverify_boot.rs",
        "off_worker(|| { crate::xverify_day_record::record_spot_subscribed(day, boot_set, secs, basis) })",
    ),
    (
        "crates/app/src/dhan_live_crossverify_boot.rs",
        "off_worker(|| { try_write_daily_marker_keeping( CROSSVERIFY_MARKER_TASK, today, CROSSVERIFY_MARKER_KEEP_DAYS, ) })",
    ),
    (
        "crates/app/src/dhan_live_crossverify_boot.rs",
        "off_worker(|| { try_write_daily_marker(CROSSVERIFY_REFUSED_MARKER_TASK, day) })",
    ),
    (
        "crates/app/src/dhan_live_crossverify_boot.rs",
        "off_worker(|| { daily_marker_exists(CROSSVERIFY_MARKER_TASK, today) })",
    ),
    // Storage loops: audit spill drain (60 s per table), OOM probe (60 s),
    // partition export under disk pressure.
    (
        "crates/storage/src/audit_spill.rs",
        "crate::off_worker::off_worker(move || { quarantine_stale_tmp_files(&dir_for_scan, table); list_spill_files(&dir_for_scan) })",
    ),
    (
        "crates/storage/src/audit_spill.rs",
        "crate::off_worker::off_worker(|| { let oldest_nanos =",
    ),
    (
        "crates/storage/src/oom_monitor.rs",
        "crate::off_worker::off_worker(|| probe_oom_kill_count(&memory_events_path))",
    ),
    // 2026-11-15: the export's gzip write moved to the sliced export.
    (
        "crates/storage/src/partition_archive/sliced_export.rs",
        "crate::off_worker::off_worker(|| encoder.write_all(bytes))",
    ),
    (
        "crates/storage/src/partition_archive.rs",
        "crate::off_worker::off_worker(|| sender.flush(buffer))",
    ),
    // Per uncached `/board` request.
    (
        "crates/api/src/handlers/board.rs",
        "tickvault_storage::off_worker::off_worker(read_proc_rss_bytes)",
    ),
];

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn workspace_file(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let path = root.join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

#[test]
fn every_session_loop_step_runs_off_the_worker() {
    let mut missing = Vec::new();
    for (file, call) in WRAPPED {
        let src = collapse(&workspace_file(file));
        if !src.contains(&collapse(call)) {
            missing.push(format!("{file}: {call}"));
        }
    }
    assert!(
        missing.is_empty(),
        "these blocking steps are no longer wrapped in off_worker / spawn_blocking; \
         a bare call holds a tokio worker the frame drain and the socket readers share:\n  {}",
        missing.join("\n  ")
    );
}

#[test]
fn the_guard_bites_on_a_bare_call() {
    let bare = collapse("let probe = match probe_disk_free_bytes(&data_dir) {");
    assert!(
        !bare.contains(&collapse(WRAPPED[0].1)),
        "a bare probe must not satisfy the wrapped pattern"
    );
}

#[test]
fn test_regression_post_close_stamps_heartbeat_and_off_worker_reads_contract_artifact() {
    let source = workspace_file("crates/app/src/depth_rebalance.rs");
    let production = source
        .split_once("\n#[cfg(test)]")
        .map_or(source.as_str(), |(before, _)| before);
    let gate = production
        .find("TOP_VOLUME_CAPTURE_END_SECS_OF_DAY_IST {")
        .expect("post-close gate");
    let cont = production[gate..]
        .find("continue;")
        .expect("post-close continue");
    let post_close_block = &production[gate..gate + cont];
    assert!(
        post_close_block.contains("heartbeat.store(now_epoch_secs(),"),
        "post-15:40 IST branch must stamp heartbeat before continue"
    );
    let seed_fn = production
        .find("fn write_tomorrows_seed(")
        .expect("write_tomorrows_seed");
    let seed_rest = &production[seed_fn..];
    let seed_end = seed_rest
        .find("\n}\n")
        .expect("write_tomorrows_seed closing brace");
    let seed_body = collapse(&seed_rest[..seed_end]);
    assert!(
        seed_body.contains(&collapse(
            "off_worker(|| { crate::dhan_contract_universe::read_contract_artifact(date_ist) })"
        )),
        "write_tomorrows_seed must wrap read_contract_artifact in off_worker"
    );
}

/// `src` with comments, string literals and character literals blanked out,
/// so a parenthesis in prose never counts as code.
fn blank_text(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
        } else if b[i] == b'"' {
            out.push(b' ');
            i += 1;
            while i < b.len() && b[i] != b'"' {
                let step = if b[i] == b'\\' { 2 } else { 1 };
                out.extend(std::iter::repeat_n(b' ', step));
                i += step;
            }
            out.push(b' ');
            i += 1;
        } else if b[i] == b'\'' && b.get(i + 2) == Some(&b'\'') {
            out.extend_from_slice(b"   ");
            i += 3;
        } else {
            out.push(if b[i].is_ascii() { b[i] } else { b' ' });
            i += 1;
        }
    }
    String::from_utf8(out).expect("ascii")
}

/// The body of the function that starts with `head`, to its closing brace in
/// column 0.
fn body_of<'a>(src: &'a str, head: &str) -> &'a str {
    let at = src
        .find(head)
        .unwrap_or_else(|| panic!("`{head}` not found"));
    let end = src[at..].find("\n}\n").expect("the function closes");
    &src[at..at + end]
}

/// The calls of `call` in `body` that do NOT sit inside the parentheses of an
/// `off_worker(` or `block_in_place(` call, and how many calls there are.
fn bare_calls(body: &str, call: &str) -> (usize, usize) {
    let mut open: Vec<bool> = Vec::new();
    let mut inside = vec![false; body.len()];
    for (i, c) in body.char_indices() {
        match c {
            '(' => open
                .push(body[..i].ends_with("off_worker") || body[..i].ends_with("block_in_place")),
            ')' => {
                open.pop();
            }
            _ => {}
        }
        inside[i] = open.contains(&true);
    }
    let calls: Vec<usize> = body.match_indices(call).map(|(i, _)| i).collect();
    (calls.iter().filter(|i| !inside[**i]).count(), calls.len())
}

/// The steps that walk a whole instrument file, in the two places that run
/// while prices are arriving: the daily build and every contract attach try.
#[test]
fn test_regression_whole_file_steps_of_the_build_and_the_attach_run_off_the_worker() {
    let build = blank_text(&workspace_file("crates/app/src/dhan_universe.rs"));
    let build = body_of(&build, "async fn build_once(");
    for (call, times) in [
        ("parse_detailed_master(", 1),
        ("build_isin_index(", 1),
        ("contract_rows_from_master(", 1),
        ("write_days_contracts(", 1),
        ("join_constituents(", 2),
        ("write_narrowed_spot_artifacts(", 2),
        ("write_fno_underlying_set(", 1),
        ("write_mapping_atomic(", 1),
        ("save_stock_watch(", 1),
    ] {
        assert_eq!(bare_calls(build, call), (0, times), "build_once: `{call}`");
    }

    let attach = blank_text(&workspace_file("crates/app/src/dhan_contract_universe.rs"));
    let load = body_of(&attach, "pub async fn load_contract_universe(");
    assert_eq!(bare_calls(load, "select_and_publish_contracts("), (0, 1));
    let blocking = body_of(&attach, "fn select_and_publish_contracts(attach");
    for call in [
        "to_master_row)",
        "select_contract_universe(",
        "legs_from_artifact(",
        "order_selected_first(",
        "labels_from_artifact_selected_first(",
        "publish_from_legs_selected_first(",
        "publish_for_attach(",
        "spot_labels_from(",
    ] {
        assert!(!load.contains(call), "`{call}` is back on the async side");
        assert!(blocking.contains(call), "`{call}` left the attach");
    }
}

#[test]
fn test_bare_calls_bites_on_a_call_beside_the_wrapper() {
    let src = blank_text(
        "a(\")\"); x::off_worker(|| { heavy(1) }); // off_worker(\nheavy(2); other(heavy(3));",
    );
    assert_eq!(bare_calls(&src, "heavy("), (2, 3));
}
