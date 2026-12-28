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

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::error_code::ErrorCode;

use crate::raw_frame_upload::{
    RAW_UPLOAD_FAILED_COUNTER, SESSION_END_SECS_IST, session_end_secs_ist_on, upload_window_open,
};

/// Quiet time in the copy hours that counts as stopped.
pub const STALLED_AFTER_SECS: i64 = 900;

/// How often it is judged. Three checks fall in each 15-minute alarm period.
pub const WATCH_INTERVAL_SECS: u64 = 300;

const SECS_PER_DAY: i64 = 86_400;

/// Process-local monotonic origin for upload stall elapsed measurements.
static MONO_EPOCH: OnceLock<Instant> = OnceLock::new();

/// Monotonic seconds since [`MONO_EPOCH`] (+ 1 so 0 means "never") when a file
/// or pass last finished.
static LAST_PROGRESS_MONO_SECS: AtomicU64 = AtomicU64::new(0);

fn mono_secs_since_epoch() -> u64 {
    MONO_EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs()
        .saturating_add(1)
}

/// A file or a pass finished, whatever its outcome: failures are counted on
/// their own. One relaxed store on the monotonic clock (immune to NTP steps).
pub(crate) fn note_upload_progress() {
    LAST_PROGRESS_MONO_SECS.store(mono_secs_since_epoch(), Ordering::Relaxed);
}

/// Seconds the helper has been quiet while it was allowed to copy, `None`
/// outside the copy hours. Quiet time is bounded by the smallest of:
/// - seconds elapsed since the current copy window opened (wall clock IST, in
///   lockstep with [`crate::raw_frame_upload::upload_window_open`] using
///   `mcx_persist_end_secs_of_day_ist`: `23:34` US-DST summer / `23:59` winter),
/// - monotonic seconds elapsed since the watch started,
/// - monotonic seconds elapsed since the last finished work (if any).
/// Pure, O(1).
#[must_use]
pub fn quiet_secs(
    now_unix: i64,
    since_watch_start_secs: i64,
    since_last_progress_secs: Option<i64>,
) -> Option<i64> {
    if !upload_window_open(now_unix) {
        return None;
    }
    let ist = now_unix.saturating_add(IST_UTC_OFFSET_SECONDS_I64);
    let ist_sod = ist.rem_euclid(SECS_PER_DAY);
    let since_open = match chrono::DateTime::from_timestamp(ist, 0).map(|dt| dt.date_naive()) {
        Some(date) => {
            let today_end = session_end_secs_ist_on(date);
            if ist_sod >= today_end {
                ist_sod - today_end
            } else {
                let prev_end = date.pred_opt().map_or(today_end, session_end_secs_ist_on);
                ist_sod + SECS_PER_DAY - prev_end
            }
        }
        None => ist
            .saturating_sub(SESSION_END_SECS_IST)
            .rem_euclid(SECS_PER_DAY),
    };
    let mut quiet = since_open.min(since_watch_start_secs.max(0));
    if let Some(since_last) = since_last_progress_secs {
        quiet = quiet.min(since_last.max(0));
    }
    Some(quiet)
}

/// Starts the watch on its own slow task. `required` is
/// `[raw_frame_archive] require_upload_before_prune`: with the gate off no
/// file waits for a copy, so there is nothing to watch.
pub fn spawn_raw_upload_watch(required: bool) {
    if !required {
        return;
    }
    tokio::spawn(async {
        let watch_start = Instant::now();
        // The counter moves on every check, so the alarm sees it hold; the
        // line is written once per stall.
        let mut reported = false;
        loop {
            tokio::time::sleep(Duration::from_secs(WATCH_INTERVAL_SECS)).await;
            let now_mono = mono_secs_since_epoch();
            let last_mono = LAST_PROGRESS_MONO_SECS.load(Ordering::Relaxed);
            let since_watch = i64::try_from(watch_start.elapsed().as_secs()).unwrap_or(i64::MAX);
            let since_last = (last_mono > 0)
                .then(|| i64::try_from(now_mono.saturating_sub(last_mono)).unwrap_or(i64::MAX));
            let quiet = quiet_secs(chrono::Utc::now().timestamp(), since_watch, since_last);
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
                    ever_finished_a_file = last_mono > 0,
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

    /// 2026-12-24 (Thursday, US-STD winter -> MCX persist end 23:59 IST) at
    /// `secs_of_day` IST, unix seconds.
    fn at(secs_of_day: i64) -> i64 {
        20_811 * SECS_PER_DAY + secs_of_day - IST_UTC_OFFSET_SECONDS_I64
    }

    /// 2026-07-15 (Wednesday, US-DST summer -> MCX persist end 23:34 IST) at
    /// `secs_of_day` IST, unix seconds.
    fn at_summer(secs_of_day: i64) -> i64 {
        20_649 * SECS_PER_DAY + secs_of_day - IST_UTC_OFFSET_SECONDS_I64
    }

    #[test]
    fn test_quiet_secs_starts_at_the_latest_of_work_start_and_opening() {
        // Winter 2026-12-24: window opens at 23:59 IST (86_340).
        let winter_evening = SESSION_END_SECS_IST;
        // Never finished anything since a morning boot 900 s ago (08:45 IST).
        assert_eq!(quiet_secs(at(31_500), 900, None), Some(900));
        // The winter evening counts from 23:59 IST, not from the morning's last file.
        assert_eq!(
            quiet_secs(
                at(winter_evening),
                winter_evening - 30_600,
                Some(winter_evening - 32_000)
            ),
            Some(0)
        );
        // 900 s past 23:59 IST is 00:14 IST on 2026-12-25 -> exact 900 s.
        assert_eq!(
            quiet_secs(
                at(winter_evening + 900),
                winter_evening + 900 - 30_600,
                Some(winter_evening + 900 - 32_000)
            ),
            Some(900)
        );
        // A file just finished 20 monotonic seconds ago.
        assert_eq!(
            quiet_secs(
                at(winter_evening + 900),
                winter_evening + 900 - 30_600,
                Some(20)
            ),
            Some(20)
        );
        // Past midnight (00:10 IST = 600 s) after winter 23:59 close -> 660 s < STALLED_AFTER_SECS.
        assert_eq!(
            quiet_secs(at(600), SECS_PER_DAY + 600, None),
            Some(600 + SECS_PER_DAY - winter_evening)
        );
        // Monotonic elapsed time is immune to NTP forward/backward wall jumps:
        // even if wall clock jumped 2 hours past window open, a progress event
        // 15 monotonic seconds ago reports 15s (not a false stall).
        assert_eq!(
            quiet_secs(at(winter_evening + 7_200), 7_200, Some(15)),
            Some(15)
        );

        // Summer 2026-07-15: window opens at 23:34 IST (84_840).
        let summer_evening: i64 = 23 * 3_600 + 34 * 60;
        assert_eq!(quiet_secs(at_summer(summer_evening - 1), 3_600, None), None);
        assert_eq!(quiet_secs(at_summer(summer_evening), 3_600, None), Some(0));
        assert_eq!(
            quiet_secs(at_summer(summer_evening + 900), 3_600, None),
            Some(900)
        );
    }

    #[test]
    fn test_quiet_secs_is_silent_while_copies_are_not_allowed() {
        for in_session in [32_400, 45_000, 56_700, 72_000, SESSION_END_SECS_IST - 1] {
            assert_eq!(quiet_secs(at(in_session), 3_600, None), None);
        }
    }

    /// No runtime here: starting a task would panic.
    #[test]
    fn test_spawn_raw_upload_watch_starts_nothing_when_no_copy_is_required_no_panic() {
        spawn_raw_upload_watch(false);
    }

    #[test]
    fn test_note_upload_progress_stamps_monotonic_now() {
        let before = mono_secs_since_epoch();
        note_upload_progress();
        assert!(LAST_PROGRESS_MONO_SECS.load(Ordering::Relaxed) >= before);
    }
}
