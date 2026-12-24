//! Every STORAGE-GAP-03 error in the app that gives up on saving something
//! moves a counter (2026-12-24).
//!
//! The daily tables used to end their last failed save on that one log line,
//! and no phone alarm reads it, so a table could stay empty with nobody told.
//! Rows that are gone now count on `tv_daily_rows_given_up_total` (local
//! `/metrics` only, no page). A site that loses no row says why in the list below.

use std::path::{Path, PathBuf};

const CODE: &str = "StorageGap03AuditWriteFailed";

/// Error lines around a site in which its counter must stand.
const LINES_BEFORE: usize = 20;
const LINES_AFTER: usize = 14;
/// Lines after the code in which the site's own words stand.
const WORDS_AFTER: usize = 8;

/// Sites where no row is lost: file, a word of the line, why.
const NO_ROW_LOST: &[(&str, &str, &str)] = &[
    (
        "hot_path_proof_boot.rs",
        "FAILED TO START",
        "the writer never started; each minute is counted as dropped where it is offered",
    ),
    (
        "dhan_universe.rs",
        "index_diary_state_unreadable",
        "a file could not be read; nothing was built to save",
    ),
    (
        "market_halt/watcher.rs",
        "market_halt_state_read",
        "a state file could not be read; nothing was built to save",
    ),
    (
        "market_halt/watcher.rs",
        "market_halt_state_write",
        "a state file, saved again at the next change",
    ),
    (
        "candle_ddl_boot.rs",
        "audit_ddl_not_keyed",
        "a table statement, run again until it is accepted",
    ),
    (
        "tick_conservation.rs",
        "tick_conservation_audit_write",
        "the row is kept and tried again until midnight",
    ),
    (
        "dhan_universe/constituents_retry.rs",
        "constituency_day_not_saved",
        "the day's lists stay in its mapping file, which the joined/left diary reads",
    ),
    (
        "order_runtime_day_audit.rs",
        "order_runtime_day_pnl",
        "the writer counted the row when the disk tier refused it (tv_pnl_audit_rows_discarded_total)",
    ),
    (
        "premarket/save.rs",
        "premarket_checks",
        "the look is kept and tried every minute; one still unsaved when the next day comes is counted in `hold`",
    ),
    (
        "option_chain/save.rs",
        "option_greeks_not_saved",
        "the minute is kept and tried again; one dropped for want of room is counted in `Waiting::add`",
    ),
    (
        "option_chain/history/saved.rs",
        "stage = \"option_pcr_1m\",",
        "the rows wait in the writer and go out later; any it does not take is counted in `try_save`",
    ),
    (
        "option_chain/history/saved.rs",
        "option_pcr_1m_address",
        "nothing was built yet; with no writer `try_save` counts every minute's rows",
    ),
];

fn app_src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("source folder").flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

/// One `error!` that carries the code: its line and the text to judge.
#[derive(Debug)]
struct Site {
    line: usize,
    words: String,
    around: String,
}

fn error_sites(source: &str) -> Vec<Site> {
    let lines: Vec<&str> = source.lines().collect();
    let text = |from: usize, to: usize| lines[from..to.min(lines.len())].join("\n");
    lines
        .iter()
        .enumerate()
        .filter(|(at, line)| {
            line.contains(CODE)
                && line.trim_start().starts_with("code = ")
                && lines[..*at]
                    .iter()
                    .rev()
                    .find(|l| l.contains("error!(") || l.contains("warn!("))
                    .is_some_and(|l| l.contains("error!("))
        })
        .map(|(at, _)| Site {
            line: at + 1,
            words: text(at, at + WORDS_AFTER),
            around: text(at.saturating_sub(LINES_BEFORE), at + LINES_AFTER),
        })
        .collect()
}

fn moves_a_counter(site: &Site) -> bool {
    site.around.contains("count_given_up_rows(") || site.around.contains("metrics::counter!(")
}

#[test]
fn every_final_storage_gap_03_failure_moves_a_counter() {
    let root = app_src();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut sites = 0;
    let mut silent = Vec::new();
    let mut used = vec![false; NO_ROW_LOST.len()];
    for path in files {
        let name = path
            .strip_prefix(&root)
            .expect("under src")
            .display()
            .to_string();
        let source = std::fs::read_to_string(&path).expect("source file");
        for site in error_sites(&source) {
            sites += 1;
            let listed = NO_ROW_LOST
                .iter()
                .position(|(file, word, _)| *file == name && site.words.contains(word));
            match listed {
                Some(at) => used[at] = true,
                None if moves_a_counter(&site) => {}
                None => silent.push(format!("{name}:{}", site.line)),
            }
        }
    }
    assert!(sites >= 10, "the scan found only {sites} sites");
    assert!(
        silent.is_empty(),
        "these give up on a save and only log it: {silent:?}. Count the lost rows with \
         `ilp_overflow::count_given_up_rows`, or say in NO_ROW_LOST why none is lost"
    );
    let stale: Vec<_> = NO_ROW_LOST
        .iter()
        .zip(&used)
        .filter(|(_, used)| !**used)
        .map(|((file, word, _), _)| format!("{file}: {word}"))
        .collect();
    assert!(stale.is_empty(), "no such site any more: {stale:?}");
}

/// Each daily table that can lose rows is on the wire at zero from boot.
#[test]
fn every_counted_table_is_registered_at_zero() {
    for (file, table) in [
        ("coverage_report_boot.rs", "INSTRUMENT_COVERAGE_TABLE"),
        (
            "contract_quality/evening.rs",
            "CONTRACT_QUALITY_DAILY_TABLE",
        ),
        ("expiry_scope_check.rs", "EXPIRY_SCOPE_AUDIT_TABLE"),
        ("tick_conservation.rs", "FEED_GAP_AUDIT_TABLE"),
        ("tick_conservation.rs", "TICK_CONSERVATION_AUDIT_TABLE"),
        ("premarket/save.rs", "PREMARKET_CHECKS_TABLE"),
        ("option_chain/save.rs", "OPTION_GREEKS_TABLE"),
        ("option_chain/history/saved.rs", "OPTION_PCR_1M_TABLE"),
    ] {
        let source = std::fs::read_to_string(app_src().join(file)).expect("source file");
        assert!(
            source.contains(&format!("count_given_up_rows({table}")),
            "{file} no longer counts {table}"
        );
        assert!(
            source.contains("register_given_up_rows("),
            "{file} counts {table} without registering it"
        );
    }
    let boot = std::fs::read_to_string(app_src().join("contract_quality/mod.rs")).expect("mod");
    assert!(boot.contains("evening::register_unsaved_rows();"));
}

#[test]
fn register_given_up_rows_shows_zero_and_count_given_up_rows_adds_the_rows() {
    use tickvault_storage::ilp_overflow::{
        GIVEN_UP_ROWS_COUNTER, count_given_up_rows, register_given_up_rows,
    };
    const TABLE: &str = "instrument_coverage_daily";
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let shows = |rows: usize| {
        let line = format!("{GIVEN_UP_ROWS_COUNTER}{{table=\"{TABLE}\"}} {rows}");
        handle.render().lines().any(|l| l == line)
    };
    metrics::with_local_recorder(&recorder, || {
        register_given_up_rows(TABLE);
        assert!(shows(0));
        count_given_up_rows(TABLE, 0);
        assert!(shows(0), "no row, no loss");
        count_given_up_rows(TABLE, 2_345);
        count_given_up_rows(TABLE, 1);
        assert!(shows(2_346));
    });
}

#[test]
fn the_scan_tells_a_silent_failure_from_a_counted_one() {
    let site = |macro_name: &str, after: &str| {
        format!(
            "fn f() {{\n    {macro_name}!(\n        code = ErrorCode::{CODE}.code_str(),\n        \
             \"not saved\"\n    );\n    {after}\n}}\n"
        )
    };
    let silent = error_sites(&site("error", "return;"));
    assert_eq!(silent.len(), 1);
    assert_eq!(silent[0].line, 3);
    assert!(!moves_a_counter(&silent[0]));
    let counted = error_sites(&site("error", "count_given_up_rows(T, 1);"));
    assert!(moves_a_counter(&counted[0]));
    assert!(error_sites(&site("warn", "return;")).is_empty(), "retried");
}

/// A report that could not be saved is not a lost tick: no alarm, metric
/// filter or shipped-metric list may name its counter without a dated owner
/// row in the noise lock.
#[test]
fn test_count_given_up_rows_counter_is_read_by_no_page() {
    use tickvault_storage::ilp_overflow::{GIVEN_UP_ROWS_COUNTER, PENDING_DISCARDED_COUNTER};
    assert_ne!(GIVEN_UP_ROWS_COUNTER, PENDING_DISCARDED_COUNTER);
    let terraform = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/aws/terraform");
    let (mut read, mut paged_one) = (0, false);
    for entry in std::fs::read_dir(terraform)
        .expect("terraform folder")
        .flatten()
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        read += 1;
        paged_one |= text.contains(PENDING_DISCARDED_COUNTER);
        assert!(
            !text.contains(GIVEN_UP_ROWS_COUNTER),
            "{} names {GIVEN_UP_ROWS_COUNTER}",
            path.display()
        );
    }
    assert!(read > 20 && paged_one, "the scan read only {read} files");
}
