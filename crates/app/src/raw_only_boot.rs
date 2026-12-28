//! Boot wiring of owner Quote 68 step 5: the per-table "kept in the raw
//! recording only" switch, and the upload of the copy-decisions files.
//!
//! The switch ships off. A table is left out of QuestDB only from the IST
//! date `[raw_only_tables]` names for it, and only when this process also has
//! a cold bucket and the rule that no raw segment is deleted without a
//! verified copy: without either, the raw recording is not a safe only copy,
//! so the table is written as today and the refusal is logged.
//!
//! The copy-decisions files ([`tickvault_storage::copy_decisions`]) are copied
//! to `raw-frames/<day>/` and verified. This process's own file is copied once
//! the day's last session hour has ended and once more after midnight, which
//! is all a later reader needs of a day. An earlier process's file is copied
//! when it has none, and removed only once its day is over and no skipped
//! order-book bucket of the day is left: the after-close depth pass reads the
//! local files to know which copy was kept. A file that shows its process was
//! killed also stays until the lane has written that kill's hole. A failed copy
//! keeps the file and is tried again.
//!
//! While either table left out rows of a day, that day is sealed for Brutex,
//! and the box stopped after the close, only when nothing of its recording is
//! waiting for a copy ([`copies_waiting`]): the day's last raw segment is
//! asked to close first, because after the close no frame arrives to fill it.
//!
//! Honest limit: this process's own decisions file counts as copied from its
//! copy after the last session hour on. Decisions a later evening replay adds
//! reach the bucket with the next copy, after midnight or at the next start;
//! until then those packets rebuild from both copies.
//!
//! Cold: one folder listing every [`UPLOAD_EVERY_SECS`], and one listing of
//! the segments per question, never on the drain.

use std::path::{Path, PathBuf};

use chrono::{NaiveDate, NaiveDateTime};
use tickvault_common::config::ApplicationConfig;
use tickvault_common::constants::{IST_UTC_OFFSET_NANOS, IST_UTC_OFFSET_SECONDS_I64};
use tickvault_common::error_code::ErrorCode;
use tickvault_storage::copy_decisions::{
    COPY_DECISIONS_DIR, cold_key, is_this_process, list_local_files, may_remove,
};
use tickvault_storage::partition_archive::daily_export::{
    ARRIVAL_SETTLE_SECS, arrival_close_secs_on, session_info,
};
use tickvault_storage::raw_frame_upload::{
    ColdObjectStore, SegmentOutcome, copy_file_verified, segments_without_copy, upload_window_open,
};
use tickvault_storage::raw_only::{RawOnlyTable, any_table_kept, first_seq_of_ist_day, install};
use tickvault_storage::s3_cold::{S3Cold, resolve_archive_bucket, runtime_environment};
use tracing::{error, info, warn};

/// Seconds between two upload rounds.
const UPLOAD_EVERY_SECS: u64 = 300;

/// When the last session hour of a day with no session is taken to have
/// ended (16:02 IST), so its file is still copied.
const NO_SESSION_CLOSE_SECS: u32 = 16 * 3_600 + ARRIVAL_SETTLE_SECS;

/// Added to a file's name for the note of its last verified copy.
const COPIED_NOTE_SUFFIX: &str = ".copied";

const SECS_PER_DAY: i64 = 86_400;
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// Copy-decisions uploads, by `outcome`. Local `/metrics` only.
const UPLOAD_COUNTER: &str = "tv_copy_decisions_uploads_total";

/// What the boot decides for one table.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    /// No date: written as today.
    Write,
    /// A date is set and cannot be honoured: written as today, and said so.
    Refused(String),
    /// Kept in the raw recording only from this IST day on.
    From(NaiveDate),
}

/// Judges one table's setting. Pure.
fn decide(table: RawOnlyTable, from: &str, config: &ApplicationConfig, bucket: bool) -> Decision {
    if from.trim().is_empty() {
        return Decision::Write;
    }
    let Ok(day) = NaiveDate::parse_from_str(from.trim(), "%Y-%m-%d") else {
        return Decision::Refused(format!("{from:?} is not a YYYY-MM-DD date"));
    };
    if !config.raw_frame_archive.require_upload_before_prune {
        return Decision::Refused(
            "raw segments may be deleted here without a verified cold copy".to_owned(),
        );
    }
    if !bucket {
        return Decision::Refused("no cold bucket resolves for the raw segments".to_owned());
    }
    if table == RawOnlyTable::MarketDepthBook && !config.depth_storage.array_rows {
        return Decision::Refused(
            "depth is not written as array rows here, so its rows go to another table".to_owned(),
        );
    }
    Decision::From(day)
}

/// Installs the switch and starts the copy-decisions upload. Call once at
/// boot, before the archive and export loops and the feed lane start.
pub fn start(config: &ApplicationConfig) {
    // Quote 68 step 4: before the uploader starts.
    tickvault_storage::raw_frame_upload::set_pack_segments(config.raw_frame_archive.pack_segments);
    let environment = runtime_environment();
    let configured = config.partition_retention.archive_bucket.clone();
    let bucket = resolve_archive_bucket(&configured, environment.as_deref()).is_some();
    let settings = &config.raw_only_tables;
    for (table, from) in [
        (
            RawOnlyTable::MarketDepthBook,
            settings.market_depth_book_from.as_str(),
        ),
        (RawOnlyTable::TickQuotes, settings.tick_quotes_from.as_str()),
    ] {
        match decide(table, from, config, bucket) {
            Decision::Write => install(table, None),
            Decision::Refused(why) => {
                install(table, None);
                error!(
                    code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                    source = "raw_only_refused",
                    table = table.name(),
                    why,
                    "the table is set to be kept in the raw recording only, which is not safe \
                     here: its rows are written to QuestDB as before (nothing is lost)"
                );
            }
            Decision::From(day) => {
                install(table, Some(day));
                info!(
                    table = table.name(),
                    from = %day,
                    "rows received from this day on are kept in the raw recording only; a row \
                     the recording cannot prove it holds is still written"
                );
            }
        }
    }
    if bucket {
        tokio::spawn(upload_loop(configured));
    }
}

async fn upload_loop(configured_bucket: String) {
    for outcome in ["copied", "failed"] {
        metrics::counter!(UPLOAD_COUNTER, "outcome" => outcome).increment(0);
    }
    let Some(store) = S3Cold::load(&configured_bucket).await else {
        return;
    };
    loop {
        let now = chrono::Utc::now().timestamp();
        if upload_window_open(now) {
            let marks = tickvault_storage::wal_deferred_depth::deferred_depth().snapshot();
            let depth_waits = |day: NaiveDate| {
                let last = day.succ_opt().and_then(first_seq_of_ist_day);
                first_seq_of_ist_day(day).is_none_or(|from| marks.kinds_in_range(from, last) != 0)
            };
            upload_round(&store, Path::new(COPY_DECISIONS_DIR), now, &depth_waits).await;
        }
        tokio::time::sleep(std::time::Duration::from_secs(UPLOAD_EVERY_SECS)).await;
    }
}

/// When a local file was last copied and verified, and its size then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Copied {
    bytes: u64,
    at_unix: i64,
}

fn note_path(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(COPIED_NOTE_SUFFIX);
    PathBuf::from(name)
}

/// The file's copy note; `None` when there is none or it cannot be read (the
/// file is then copied again, which changes nothing in the bucket).
fn copied(file: &Path) -> Option<Copied> {
    let text = std::fs::read_to_string(note_path(file)).ok()?;
    let (bytes, at_unix) = text.trim().split_once(' ')?;
    Some(Copied {
        bytes: bytes.parse().ok()?,
        at_unix: at_unix.parse().ok()?,
    })
}

/// The unix seconds after which a day's own file must have been copied: the
/// end of its last session hour (including Choice B MCX evening capture through
/// `00:02 D+1` on trading days), then the day's end.
fn own_file_cuts(day: NaiveDate) -> [i64; 2] {
    let midnight = day
        .and_time(chrono::NaiveTime::MIN)
        .and_utc()
        .timestamp()
        .saturating_sub(IST_UTC_OFFSET_SECONDS_I64);
    let close = arrival_close_secs_on(day, session_info(day)).unwrap_or(NO_SESSION_CLOSE_SECS);
    [
        midnight.saturating_add(i64::from(close)),
        midnight
            .saturating_add(SECS_PER_DAY)
            .saturating_add(i64::from(ARRIVAL_SETTLE_SECS)),
    ]
}

/// Whether a file must be copied now. Pure.
fn copy_due(own: bool, bytes: u64, copied: Option<Copied>, cuts: [i64; 2], now: i64) -> bool {
    if own {
        cuts.iter()
            .any(|cut| now >= *cut && copied.is_none_or(|c| c.at_unix < *cut))
    } else {
        copied.is_none_or(|c| c.bytes != bytes)
    }
}

/// One round over `dir`: copies what is due, then removes the copied files of
/// earlier processes whose day is over and has no depth left to write back
/// (`depth_waits`). O(files).
async fn upload_round<S: ColdObjectStore>(
    store: &S,
    dir: &Path,
    now_utc_secs: i64,
    depth_waits: &(dyn Fn(NaiveDate) -> bool + Send + Sync),
) {
    let root = dir.to_path_buf();
    let files = match tokio::task::spawn_blocking(move || list_local_files(&root)).await {
        Ok(Ok(files)) => files,
        Ok(Err(err)) => {
            warn!(%err, "copy decisions: the local folder could not be listed");
            return;
        }
        Err(err) => {
            warn!(%err, "copy decisions: the listing task failed");
            return;
        }
    };
    for (day_name, path) in files {
        let own = is_this_process(&path);
        let path_stat = path.clone();
        let stat = tokio::task::spawn_blocking(move || {
            let size = std::fs::metadata(&path_stat).ok()?.len();
            let prev = copied(&path_stat);
            Some((size, prev))
        })
        .await
        .ok()
        .flatten();
        let (Some((size, prev_copied)), Ok(day)) =
            (stat, NaiveDate::parse_from_str(&day_name, "%Y-%m-%d"))
        else {
            continue;
        };
        let cuts = own_file_cuts(day);
        if copy_due(own, size, prev_copied, cuts, now_utc_secs) {
            let Some(key) = cold_key(&day_name, &path) else {
                continue;
            };
            match copy_file_verified(store, &path, &key).await {
                SegmentOutcome::Uploaded { .. }
                | SegmentOutcome::UploadedSidecar { .. }
                | SegmentOutcome::Reused { .. } => {
                    metrics::counter!(UPLOAD_COUNTER, "outcome" => "copied").increment(1);
                    let note = note_path(&path);
                    let body = format!("{size} {now_utc_secs}");
                    let noted = tokio::task::spawn_blocking(move || std::fs::write(note, body))
                        .await
                        .unwrap_or_else(|e| {
                            Err(std::io::Error::other(format!("blocking task failed: {e}")))
                        });
                    if let Err(err) = noted {
                        warn!(path = %path.display(), %err, "copy decisions: the copy was not noted");
                        continue;
                    }
                }
                SegmentOutcome::Failed { reason }
                | SegmentOutcome::Unreadable { reason }
                | SegmentOutcome::TimedOut { reason } => {
                    metrics::counter!(UPLOAD_COUNTER, "outcome" => "failed").increment(1);
                    warn!(
                        code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                        source = "copy_decisions_upload",
                        path = %path.display(),
                        reason,
                        "copy decisions: the file was not copied to the cold bucket; it is kept \
                         and tried again (no tick is affected)"
                    );
                    continue;
                }
            }
        }
        if !own && now_utc_secs >= cuts[1] && !depth_waits(day) {
            let dir_buf = dir.to_path_buf();
            let path_buf = path.clone();
            match tokio::task::spawn_blocking(move || match may_remove(&dir_buf, &path_buf) {
                Ok(true) => {
                    remove_copied(&path_buf);
                    Ok(())
                }
                Ok(false) => Ok(()),
                Err(err) => Err(err),
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!(path = %path.display(), %err, "copy decisions: a copied file is kept");
                }
                Err(err) => {
                    warn!(path = %path.display(), %err, "copy decisions: removal task failed");
                }
            }
        }
    }
}

/// Removes a copied file of an earlier process, its notes, and its folder
/// when that was the last one.
fn remove_copied(path: &Path) {
    if let Err(err) = std::fs::remove_file(path) {
        warn!(path = %path.display(), %err, "copy decisions: a copied file was not removed");
        return;
    }
    let Some(folder) = path.parent() else {
        return;
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let notes = std::fs::read_dir(folder).into_iter().flatten().flatten();
    for note in notes.map(|e| e.path()) {
        let belongs = note
            .file_name()
            .zip(name.as_deref())
            .is_some_and(|(n, file)| n.to_string_lossy().starts_with(&format!("{file}.")));
        if belongs && let Err(err) = std::fs::remove_file(&note) {
            warn!(path = %note.display(), %err, "copy decisions: a note was not removed");
        }
    }
    // Empty once its last file is gone; anything else stays.
    let _still_in_use = std::fs::remove_dir(folder);
}

/// How many files of `day`'s raw recording still have no verified cold copy:
/// raw segments holding a frame received before `open_from` (the end of the
/// day when `None`), and copy-decisions files with no copy: this process's own
/// counts until it is copied after the day's last session hour, an earlier
/// process's until it is copied whole. `0` for a day no table left rows out
/// of. An open
/// segment is asked to close, so it can be copied. What cannot be read counts
/// as one. O(files), cold, blocking.
#[must_use]
pub fn copies_waiting(day: NaiveDate, open_from: Option<NaiveDateTime>) -> u64 {
    if !any_table_kept(day) {
        return 0;
    }
    copies_waiting_in(
        &crate::boot_helpers::ws_wal_dir(),
        Path::new(COPY_DECISIONS_DIR),
        day,
        open_from,
    )
}

/// Whether a local copy-decisions file needs no further copy before its day is
/// sealed. An earlier process's file no longer grows, so one copy of its size
/// is enough whenever it was made: the evening restart copies the day's file
/// before the last session hour has ended.
fn decisions_copied(path: &Path, close: i64) -> bool {
    copied(path).is_some_and(|c| {
        if is_this_process(path) {
            c.at_unix >= close
        } else {
            std::fs::metadata(path).is_ok_and(|m| m.len() == c.bytes)
        }
    })
}

/// [`copies_waiting`] over given folders, for a day already known to count.
fn copies_waiting_in(
    wal_dir: &Path,
    decisions: &Path,
    day: NaiveDate,
    open_from: Option<NaiveDateTime>,
) -> u64 {
    let utc_nanos = |t: NaiveDateTime| {
        t.and_utc()
            .timestamp()
            .saturating_mul(NANOS_PER_SEC)
            .saturating_sub(IST_UTC_OFFSET_NANOS)
    };
    let from = utc_nanos(day.and_time(chrono::NaiveTime::MIN));
    let to = open_from.map_or(from.saturating_add(SECS_PER_DAY * NANOS_PER_SEC), utc_nanos);
    let segments = match segments_without_copy(wal_dir, from, to) {
        Ok(gap) => {
            if gap.open {
                tickvault_storage::wal_idle_seal::request_idle_seal(wal_dir);
            }
            gap.segments
        }
        Err(err) => {
            warn!(%err, "raw only: the raw segments could not be listed, so none counts as copied");
            1
        }
    };
    let close = own_file_cuts(day)[0];
    let name = day.format("%Y-%m-%d").to_string();
    let verdicts = match list_local_files(decisions) {
        Ok(files) => files
            .iter()
            .filter(|(d, path)| *d == name && !decisions_copied(path, close))
            .count(),
        Err(err) => {
            warn!(%err, "raw only: the copy decisions could not be listed, so none counts as copied");
            1
        }
    };
    segments.saturating_add(u64::try_from(verdicts).unwrap_or(u64::MAX))
}

#[cfg(test)]
#[path = "raw_only_boot_tests.rs"]
mod tests;
