//! Log lines raised before the tracing subscriber exists (added 2026-12-24).
//!
//! `main` binds the WAL records (`applied.tvaw`, the shed-depth marks, the
//! clock-step windows) inside `WsFrameSpill::new_with_guard`, long before it
//! installs the tracing subscriber. A line raised there went nowhere: a marks
//! file that could not be read kept every WAL segment with no stated cause,
//! and its coded `WS-SPILL-01` error could never page.
//!
//! [`log_now_or_after_init`] writes the line at once when a subscriber exists
//! and otherwise keeps it for [`write_deferred_lines`], which
//! `wal_unapplied_ranges::log_boot_fold_summary` calls right after the
//! subscriber is installed. Boot only, cold; allocates one box per kept line.

use std::sync::{Mutex, PoisonError};

use tracing::level_filters::LevelFilter;

/// One kept line: the closure that writes it.
type Line = Box<dyn FnOnce() + Send>;

/// Lines kept at most; a boot raises a handful. Past it a line is written into
/// the void, as every one was before.
const MAX_DEFERRED_LINES: usize = 32;

static DEFERRED: Mutex<Vec<Line>> = Mutex::new(Vec::new());

/// Runs `line` now when a tracing subscriber exists (the maximum level is
/// `OFF` until the first one is installed), else keeps it.
pub(crate) fn log_now_or_after_init(line: impl FnOnce() + Send + 'static) {
    log_or_keep(
        &DEFERRED,
        LevelFilter::current() != LevelFilter::OFF,
        Box::new(line),
    );
}

/// Writes every kept line, in the order they were raised, and returns how
/// many. Call it once the subscriber is installed.
pub(crate) fn write_deferred_lines() -> usize {
    write_kept(&DEFERRED)
}

fn log_or_keep(kept: &Mutex<Vec<Line>>, subscriber_exists: bool, line: Line) {
    if !subscriber_exists {
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        if kept.len() < MAX_DEFERRED_LINES {
            kept.push(line);
            return;
        }
    }
    line();
}

fn write_kept(kept: &Mutex<Vec<Line>>) -> usize {
    // Taken out first, so a line that defers another cannot deadlock.
    let lines = std::mem::take(&mut *kept.lock().unwrap_or_else(PoisonError::into_inner));
    let count = lines.len();
    // O(1) EXEMPT: at most MAX_DEFERRED_LINES, once per boot
    for line in lines {
        line();
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn push(seen: &Arc<Mutex<Vec<usize>>>, n: usize) -> Line {
        let seen = Arc::clone(seen);
        Box::new(move || seen.lock().expect("seen").push(n))
    }

    #[test]
    fn test_log_now_or_after_init_keeps_a_line_until_write_deferred_lines() {
        let kept = Mutex::new(Vec::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        log_or_keep(&kept, false, push(&seen, 1));
        log_or_keep(&kept, false, push(&seen, 2));
        assert!(
            seen.lock().expect("seen").is_empty(),
            "no subscriber: nothing is written into the void"
        );
        log_or_keep(&kept, true, push(&seen, 3));
        assert_eq!(*seen.lock().expect("seen"), [3], "a subscriber: at once");
        assert_eq!(write_kept(&kept), 2);
        assert_eq!(*seen.lock().expect("seen"), [3, 1, 2], "in order");
        assert_eq!(write_kept(&kept), 0, "each line once");
    }

    #[test]
    fn test_kept_lines_are_bounded() {
        let kept = Mutex::new(Vec::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        for n in 0..=MAX_DEFERRED_LINES {
            log_or_keep(&kept, false, push(&seen, n));
        }
        assert_eq!(*seen.lock().expect("seen"), [MAX_DEFERRED_LINES]);
        assert_eq!(write_kept(&kept), MAX_DEFERRED_LINES);
    }

    /// Regression 2026-12-24: every warning or error the boot binds raise goes
    /// through this module, and the post-subscriber step writes them.
    #[test]
    fn test_regression_boot_bind_lines_are_deferred() {
        for (file, source, marker) in [
            (
                "wal_deferred_depth.rs",
                include_str!("wal_deferred_depth.rs"),
                "source = \"deferred_depth_marks_rejected\"",
            ),
            (
                "wal_deferred_depth.rs",
                include_str!("wal_deferred_depth.rs"),
                "source = \"deferred_depth_persist_failed\"",
            ),
            (
                "wal_applied_watermark.rs",
                include_str!("wal_applied_watermark.rs"),
                "WAL applied-watermark file rejected",
            ),
            (
                "wal_clock_step.rs",
                include_str!("wal_clock_step.rs"),
                "source = \"clock_step_window_file_rejected\"",
            ),
            (
                "wal_clock_step.rs",
                include_str!("wal_clock_step.rs"),
                "source = \"clock_step_boot_counter_lead\"",
            ),
        ] {
            let at = source.find(marker).expect(marker);
            let before = &source[..at];
            let macro_at = before
                .rfind("warn!(")
                .max(before.rfind("error!("))
                .expect("a log macro");
            let head = before[..macro_at].trim_end();
            assert!(
                head.ends_with("log_now_or_after_init(move || {"),
                "{file}: {marker} is raised before the subscriber exists and must be deferred"
            );
        }
        let summary = include_str!("wal_unapplied_ranges.rs");
        let body = summary
            .split("pub fn log_boot_fold_summary() -> bool {")
            .nth(1)
            .expect("log_boot_fold_summary");
        assert!(
            body.find("write_deferred_lines()")
                .is_some_and(|at| at < body.find("BOOT_FOLD_REPORT").expect("report read")),
            "the kept lines are written first, whatever the fold did"
        );
    }
}
