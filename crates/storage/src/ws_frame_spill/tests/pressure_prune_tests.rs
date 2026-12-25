//! Operator Quote 69, row 8 (2026-12-25): past the pressure line the sweep
//! takes applied segments with a verified S3 copy before their age and under
//! the folder caps, and still refuses every other one. Kept in its own file so
//! the parent stays under its size pin; it reuses the parent's helpers.

use super::super::pressure_prune::tests::OVER_LINE;
use super::*;

const RETENTION_SECS: u64 = 172_800;

/// Runs `sweep` as if the volume were `over` bytes past the line.
fn past_the_line<T>(over: u64, sweep: impl FnOnce() -> T) -> T {
    OVER_LINE.with(|cell| cell.set(Some(over)));
    let out = sweep();
    OVER_LINE.with(|cell| cell.set(None));
    out
}

/// Fresh segments of 1,000 s each, the last one open-ended, all of them
/// below the watermark except the one starting at `unapplied_at`.
fn plant(dir: &Path, segments_dir: &Path, count: u64, unapplied_at: u64) -> Vec<PathBuf> {
    std::fs::create_dir_all(segments_dir).unwrap();
    let mut applied = all_applied_through(wm_seq(100_000));
    mark_unapplied(&mut applied, wm_seq(unapplied_at + 500));
    write_wm_watermark(dir, &applied);
    (0..count)
        .map(|n| write_wm_segment(segments_dir, n * 1_000, 3, WalEndpoint::MainFeed))
        .collect()
}

fn on_disk(segments: &[PathBuf]) -> Vec<usize> {
    (0..segments.len())
        .filter(|&n| segments[n].exists())
        .collect()
}

/// Regression: a disk past 95% with both folders under their caps got nothing
/// back from the emergency sweep.
#[test]
fn test_regression_a_low_disk_takes_only_applied_and_uploaded_segments_early() {
    for archived in [false, true] {
        let dir = tmp_dir("pressure-prune");
        let folder = if archived {
            dir.join(ARCHIVE_SUBDIR)
        } else {
            dir.clone()
        };
        let segments = plant(&dir, &folder, 6, 1_000);
        // All but 2 have a verified copy; 1 is not applied, 5 is open-ended.
        for n in [0, 1, 3, 4, 5] {
            mark_uploaded(&dir, &segments[n], len_of(&segments[n]));
        }
        let sweep = |over| {
            past_the_line(over, || {
                if archived {
                    prune_archived_segments(&dir, RETENTION_SECS, u64::MAX, true)
                } else {
                    prune_active_segments(&dir, RETENTION_SECS, u64::MAX, true)
                }
            })
        };

        assert_eq!(sweep(0).size_deleted, 0);
        assert_eq!(on_disk(&segments), [0, 1, 2, 3, 4, 5], "below the line");

        let one = sweep(1);
        assert_eq!(on_disk(&segments), [1, 2, 3, 4, 5], "the oldest, no more");
        assert_eq!(one.size_deleted, 1);
        assert!(one.size_deleted_bytes > 0);

        assert_eq!(sweep(u64::MAX).size_deleted, 2);
        assert_eq!(on_disk(&segments), [1, 2, 5], "every refusal stands");
        let markers = crate::raw_frame_upload::markers_dir(&dir);
        assert!(!markers.join(segments[0].file_name().unwrap()).exists());
        assert!(markers.join(segments[1].file_name().unwrap()).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// With no watermark, or no rule that a copy must exist, nothing goes early.
#[test]
fn test_a_low_disk_takes_nothing_without_a_watermark_or_the_upload_rule() {
    let dir = tmp_dir("pressure-prune-closed");
    let segments = plant(&dir, &dir, 3, 50_000);
    for segment in &segments {
        mark_uploaded(&dir, segment, len_of(segment));
    }
    let sweep = |require_upload| {
        past_the_line(u64::MAX, || {
            prune_active_segments(&dir, RETENTION_SECS, u64::MAX, require_upload)
        })
    };
    assert_eq!(sweep(false).size_deleted, 0, "the upload rule is off");
    let watermark = dir.join(crate::wal_applied_watermark::APPLIED_WATERMARK_FILE);
    let saved = std::fs::read(&watermark).unwrap();
    std::fs::write(&watermark, b"not a watermark").unwrap();
    assert_eq!(sweep(true).size_deleted, 0, "no usable watermark");
    assert_eq!(on_disk(&segments), [0, 1, 2]);

    // Not vacuous: with both in place the bounded ones go.
    std::fs::write(&watermark, saved).unwrap();
    assert_eq!(sweep(true).size_deleted, 2);
    assert_eq!(on_disk(&segments), [2]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A segment holding skipped order-book rows is their only local source.
#[test]
fn test_a_low_disk_keeps_a_segment_with_order_book_rows_still_to_write() {
    let dir = tmp_dir("pressure-prune-deferred");
    let segments = plant(&dir, &dir, 4, 50_000);
    for segment in &segments {
        mark_uploaded(&dir, segment, len_of(segment));
    }
    let marks = crate::wal_deferred_depth::DeferredDepth::new_for_tests();
    marks.bind(&dir);
    marks.note_shed(wm_seq(1_500), crate::wal_deferred_depth::ShedDepth::Inline);
    assert!(marks.persist_checked());
    let outcome = past_the_line(u64::MAX, || {
        prune_active_segments(&dir, RETENTION_SECS, u64::MAX, true)
    });
    assert_eq!(on_disk(&segments), [1, 3], "1 is deferred, 3 open-ended");
    assert_eq!(outcome.size_deleted, 2);
    let _ = std::fs::remove_dir_all(&dir);
}
