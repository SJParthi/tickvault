//! Frees raw log segments early while the disk is past the pressure line
//! (operator Quote 69, row 8, 2026-12-25).
//!
//! The age and byte passes never look at free space, so on a nearly full disk
//! with both WAL folders under their caps the emergency sweep freed nothing.
//! This pass runs after them. Past [`WAL_PRESSURE_PRUNE_USED_PCT`] used it
//! takes segments oldest first, whatever their age and the folder's size,
//! until the disk would be back at that line.
//!
//! Only a segment the applied watermark has passed, with no skipped order-book
//! rows waiting, and with a verified S3 copy: the refusals of the other passes,
//! and one stricter. `archive/` is judged against the watermark here too, not
//! taken as applied because of where it lies. With the upload gate off, or no
//! usable watermark, nothing goes. S3 is never touched.
//!
//! Cold: the periodic sweep, one `statvfs` and, past the line, one listing and
//! one header read per segment. O(segments).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tracing::{debug, info, warn};

use super::{
    ArchivePruneOutcome, PruneAppliedView, SegmentAppliedState, UploadGate, applied_skip_enabled,
    is_open_segment, segment_applied_states,
};
use crate::disk_health_watcher::{DiskHealthOutcome, probe_disk_free_bytes};
use crate::wal_applied_watermark::AppliedSnapshot;
use crate::wal_deferred_depth::{DeferredDepthSnapshot, prune_view};

/// Used share of the volume past which segments may go early. The same line
/// that starts a disk-pressure episode (`pressure_high_water_pct`), pinned to
/// `config/base.toml` by a test.
const WAL_PRESSURE_PRUNE_USED_PCT: u8 = 75;

/// Bytes that must go before the volume is back at the line, 0 at or below it.
/// An impossible reading is 0: an unmeasured disk deletes nothing. O(1).
fn bytes_over_line(free_bytes: u64, total_bytes: u64) -> u64 {
    let Some(used) = total_bytes.checked_sub(free_bytes) else {
        return 0;
    };
    // u128: a share of a total can never overflow.
    let line = u128::from(total_bytes) * u128::from(WAL_PRESSURE_PRUNE_USED_PCT) / 100;
    used.saturating_sub(u64::try_from(line).unwrap_or(u64::MAX))
}

/// [`bytes_over_line`] of the volume holding `wal_dir`. One `statvfs`.
fn measured_over_line(wal_dir: &Path) -> u64 {
    #[cfg(test)]
    {
        if let Some(bytes) = tests::OVER_LINE.with(std::cell::Cell::get) {
            return bytes;
        }
    }
    match probe_disk_free_bytes(wal_dir) {
        DiskHealthOutcome::Ok {
            free_bytes,
            total_bytes,
        } => bytes_over_line(free_bytes, total_bytes),
        DiskHealthOutcome::ProbeFailed { .. } => 0,
    }
}

/// The pressure pass over one directory: `dir` is `wal_dir` itself or its
/// `archive/`. Adds what it deleted to `outcome` as byte-pass deletes.
///
/// The order-book marks are read here, AFTER the watermark: a frame's skipped
/// rows are marked before its segment can read as applied, so a mark made
/// while the passes before this one ran is still seen.
pub(super) fn relieve(
    wal_dir: &Path,
    dir: &Path,
    gate: UploadGate<'_>,
    outcome: &mut ArchivePruneOutcome,
) {
    let to_free = measured_over_line(wal_dir);
    if to_free == 0 || !gate.copy_in_s3() || !applied_skip_enabled() {
        return;
    }
    // Quiet: the active pass already reports a rejected watermark file.
    if let Ok(Some(applied)) = AppliedSnapshot::load_quiet(wal_dir) {
        let deferred = prune_view(wal_dir);
        take_oldest(dir, &applied, &deferred, gate, to_free, outcome);
    }
}

/// Deletes the oldest segments of `dir` that may go until `to_free` bytes are.
fn take_oldest(
    dir: &Path,
    applied: &AppliedSnapshot,
    deferred: &DeferredDepthSnapshot,
    gate: UploadGate<'_>,
    to_free: u64,
    outcome: &mut ArchivePruneOutcome,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // Every segment, the open one included: it bounds the one before it.
    let mut segments: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "wal"))
        .collect();
    // One folder, so path order is name order, which is capture order.
    segments.sort();
    let states = segment_applied_states(&segments, PruneAppliedView::Watermark(Some(applied)));
    let now = SystemTime::now();
    let (mut freed, mut deleted) = (0_u64, 0_usize);
    let (mut kept_not_applied, mut kept_no_copy) = (0_usize, 0_usize);
    for (path, (state, first_seq, last_seq)) in segments.iter().zip(states) {
        if freed >= to_free {
            break;
        }
        if is_open_segment(path)
            || state != SegmentAppliedState::Applied
            || deferred.segment_is_deferred(first_seq, last_seq)
        {
            kept_not_applied += 1;
            continue;
        }
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if !gate.satisfied(path, Some(meta.len())) {
            kept_no_copy += 1;
            continue;
        }
        match gate.remove(path) {
            Ok(true) => {
                gate.forget(path);
                freed = freed.saturating_add(meta.len());
                deleted += 1;
                let age_secs = meta
                    .modified()
                    .ok()
                    .and_then(|mtime| now.duration_since(mtime).ok())
                    .map_or(0, |age| age.as_secs());
                outcome.size_deleted_oldest_age_secs =
                    outcome.size_deleted_oldest_age_secs.max(age_secs);
            }
            Ok(false) => kept_no_copy += 1,
            Err(err) => {
                outcome.failed += 1;
                warn!(
                    path = %path.display(),
                    error = %err,
                    "WAL pressure prune: deletion failed; retried next pass"
                );
            }
        }
    }
    outcome.size_deleted += deleted;
    outcome.size_deleted_bytes = outcome.size_deleted_bytes.saturating_add(freed);
    outcome.kept = outcome.kept.saturating_sub(deleted);
    outcome.bytes_after = outcome.bytes_after.saturating_sub(freed);
    if deleted > 0 {
        info!(
            dir = %dir.display(),
            deleted,
            freed,
            to_free,
            kept_not_applied,
            kept_no_copy,
            used_pct_line = WAL_PRESSURE_PRUNE_USED_PCT,
            "the disk is past the pressure line: deleted the oldest raw log segments early. \
             Each is in the database and has a verified copy in S3"
        );
    } else {
        debug!(
            dir = %dir.display(),
            to_free,
            kept_not_applied,
            kept_no_copy,
            "the disk is past the pressure line and no raw log segment here may go early"
        );
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    thread_local! {
        /// What [`measured_over_line`] reads on this test's thread.
        pub(in crate::ws_frame_spill) static OVER_LINE: std::cell::Cell<Option<u64>> =
            const { std::cell::Cell::new(None) };
    }

    #[test]
    fn test_bytes_over_line_is_zero_up_to_the_line_and_for_a_bad_reading() {
        assert_eq!(bytes_over_line(26, 100), 0);
        assert_eq!(bytes_over_line(25, 100), 0, "at the line");
        assert_eq!(bytes_over_line(24, 100), 1);
        assert_eq!(bytes_over_line(0, 100), 25);
        assert_eq!(bytes_over_line(101, 100), 0, "more free than there is");
        assert_eq!(bytes_over_line(0, 0), 0);
        assert_eq!(bytes_over_line(0, u64::MAX), u64::MAX / 4 + 1);
    }

    /// Quote 69 names the line at which a pressure episode starts.
    #[test]
    fn test_the_line_is_the_configured_pressure_line() {
        let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/base.toml");
        let text = std::fs::read_to_string(config).expect("config/base.toml");
        let line = format!("\npressure_high_water_pct = {WAL_PRESSURE_PRUNE_USED_PCT}\n");
        assert!(text.contains(&line), "move this constant with the config");
    }
}
