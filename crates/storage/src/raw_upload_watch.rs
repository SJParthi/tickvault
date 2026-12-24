//! Notices when the cold-bucket copy helper goes quiet.
//!
//! The backup alarm counts copies that FAILED. A helper that never started
//! (no cold bucket) or hung makes no copy, so it never failed either, and
//! files piled up until the disk was nearly full. This watch counts one
//! failure on the same counter ([`RAW_UPLOAD_FAILED_COUNTER`]) every
//! [`WATCH_INTERVAL_SECS`] while no file and no pass has finished for
//! [`STALLED_AFTER_SECS`] inside the copy hours, so the existing alarm rings.
//!
//! The limit is generous: each step of one file is bounded (60 s plus 1 s per
//! MiB). The longest path is a segment whose key already holds other bytes: a
//! look at the key, two downloads to compare and an upload to a second key,
//! about 9 minutes at the 64 MiB a segment's gzip takes. A pass is due every 2
//! minutes.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::error_code::ErrorCode;

use crate::raw_frame_upload::{
    RAW_UPLOAD_FAILED_COUNTER, SESSION_END_SECS_IST, upload_window_open,
};

/// Quiet time in the copy hours that counts as stopped.
pub const STALLED_AFTER_SECS: i64 = 900;

/// How often it is judged. Three checks fall in each 15-minute alarm period.
pub const WATCH_INTERVAL_SECS: u64 = 300;

const SECS_PER_DAY: i64 = 86_400;

/// When a file or a pass last finished, unix seconds; 0 = never.
static LAST_PROGRESS_UNIX_SECS: AtomicI64 = AtomicI64::new(0);

/// A file or a pass finished, whatever its outcome: failures are counted on
/// their own. One relaxed store.
pub(crate) fn note_upload_progress() {
    LAST_PROGRESS_UNIX_SECS.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
}

/// Seconds the helper has been quiet while it was allowed to copy, `None`
/// outside the copy hours. Quiet time starts at the latest of the last
/// finished work, the watch's own start and the opening of the hours. Pure.
fn quiet_secs(now: i64, watch_start: i64, last_progress: i64) -> Option<i64> {
    if !upload_window_open(now) {
        return None;
    }
    let ist = now.saturating_add(IST_UTC_OFFSET_SECONDS_I64);
    let since_open = ist
        .saturating_sub(SESSION_END_SECS_IST)
        .rem_euclid(SECS_PER_DAY);
    let opened = now.saturating_sub(since_open);
    Some(now.saturating_sub(opened.max(watch_start).max(last_progress)))
}

/// Starts the watch on its own slow task. `required` is
/// `[raw_frame_archive] require_upload_before_prune`: with the gate off no
/// file waits for a copy, so there is nothing to watch.
pub fn spawn_raw_upload_watch(required: bool) {
    if !required {
        return;
    }
    tokio::spawn(async {
        let watch_start = chrono::Utc::now().timestamp();
        // The counter moves on every check, so the alarm sees it hold; the
        // line is written once per stall.
        let mut reported = false;
        loop {
            tokio::time::sleep(Duration::from_secs(WATCH_INTERVAL_SECS)).await;
            let last = LAST_PROGRESS_UNIX_SECS.load(Ordering::Relaxed);
            let quiet = quiet_secs(chrono::Utc::now().timestamp(), watch_start, last);
            let Some(quiet_secs) = quiet.filter(|&secs| secs >= STALLED_AFTER_SECS) else {
                reported = false;
                continue;
            };
            metrics::counter!(RAW_UPLOAD_FAILED_COUNTER).increment(1);
            if !reported {
                reported = true;
                tracing::error!(
                    code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                    source = "raw_upload_stalled",
                    quiet_secs,
                    ever_finished_a_file = last > 0,
                    "the cold-bucket copy helper has finished nothing for this long, or never \
                     started; every file is kept on the disk until it runs again"
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-24 at `secs_of_day` IST, unix seconds.
    fn at(secs_of_day: i64) -> i64 {
        20_811 * SECS_PER_DAY + secs_of_day - IST_UTC_OFFSET_SECONDS_I64
    }

    #[test]
    fn test_quiet_secs_starts_at_the_latest_of_work_start_and_opening() {
        let evening = SESSION_END_SECS_IST;
        let boot = at(30_600); // 08:30
        // Never finished anything since a morning boot.
        assert_eq!(quiet_secs(at(31_500), boot, 0), Some(900));
        // The evening counts from 15:45, not from the morning's last file.
        assert_eq!(quiet_secs(at(evening), boot, at(32_000)), Some(0));
        assert_eq!(quiet_secs(at(evening + 900), boot, at(32_000)), Some(900));
        // A file just finished.
        assert_eq!(
            quiet_secs(at(evening + 900), boot, at(evening + 880)),
            Some(20)
        );
        // Past midnight the hours that opened yesterday still count.
        assert_eq!(
            quiet_secs(at(600), at(0) - SECS_PER_DAY, 0),
            Some(600 + SECS_PER_DAY - evening)
        );
    }

    #[test]
    fn test_quiet_secs_is_silent_while_copies_are_not_allowed() {
        let boot = at(30_600);
        for in_session in [32_400, 45_000, SESSION_END_SECS_IST - 1] {
            assert_eq!(quiet_secs(at(in_session), boot, 0), None);
        }
    }

    /// No runtime here: starting a task would panic.
    #[test]
    fn test_spawn_raw_upload_watch_starts_nothing_when_no_copy_is_required_no_panic() {
        spawn_raw_upload_watch(false);
    }

    #[test]
    fn test_note_upload_progress_stamps_now() {
        let before = chrono::Utc::now().timestamp();
        note_upload_progress();
        assert!(LAST_PROGRESS_UNIX_SECS.load(Ordering::Relaxed) >= before);
    }
}
