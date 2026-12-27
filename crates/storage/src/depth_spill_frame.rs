//! Length-framed depth spill tier (plan item 49e, depth array rows step 1).
//!
//! # Why depth leaves the text spill
//!
//! The depth spill used to append a failed flush's ILP payload verbatim to a
//! `.ilp` file, and `tick_spill_replay` reads those files back by cutting at
//! newlines and reading the timestamp after the last space. That works only
//! while the payload is ILP v1 TEXT. The depth array-row switch (plan ITEM
//! 49d) needs ILP v2, whose binary doubles and arrays contain both `\n` and
//! spaces, so a spilled v2 batch would be cut apart on replay. This module
//! gives depth a spill format that never looks inside the payload:
//!
//! ```text
//! record = magic "TVDS" | version u8 | 3 reserved zero bytes
//!        | payload length u32 LE | CRC-32 u32 LE | payload
//! ```
//!
//! The CRC covers bytes 4..12 of the header (version, reserved, length) and
//! the payload, so a flipped length or a torn payload is caught. `version` is
//! the ILP protocol version the payload was built with (1 today; 2 once the
//! array table lands).
//!
//! # What replay does with each record
//!
//! A whole record is POSTed in one body, so a v2 batch is never split. A v1
//! record QuestDB permanently refuses is bisected at line boundaries exactly
//! as the text tier does (PR17), so one torn row costs only itself; a v2
//! record that is refused is kept whole in `quarantine/<file>.rejected-records`
//! (framed, so it can be replayed by hand). Bytes that do not form a valid
//! record (a torn write, a flipped bit) are copied to
//! `quarantine/<file>.corrupt-bytes` and the reader resynchronises on the next
//! record whose magic, length and CRC all check. Nothing is deleted.
//!
//! # No window filter here, on purpose
//!
//! The text tier filters replayed lines through the session window because
//! files written by binaries older than 2026-09-05 were spilled before the
//! writers gated their rows. Every framed record is written by this binary or
//! a later one, whose `DepthWriter::append_row` has already refused every
//! out-of-window row, so there is nothing for a replay filter to catch.
//!
//! # Complexity
//!
//! Cold path only: the writer runs after a flush already failed, the reader
//! on the replay task every five minutes. Append is one lock, two writes per
//! 8 MiB of payload and one CRC pass, O(payload). Replay is O(file bytes);
//! a resync after corruption is O(skipped bytes × candidates), with one CRC
//! over at most [`MAX_RECORD_PAYLOAD_BYTES`] per candidate that passes the
//! cheap header checks.

use std::fs::File;
use std::io::{Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};

use reqwest::Client;
use tickvault_common::error_code::ErrorCode;
use tracing::{error, info, warn};

use crate::tick_spill_replay::{
    EmptyOutcome, LineIsolation, QUARANTINE_DIR, REPLAY_LINES_REJECTED_COUNTER,
    REPLAY_MAX_CHUNK_BYTES, SPILL_REPLAY_HELD_COUNTER, SpillReplayOutcome, SpillSinkView,
    describe_send_error, empty_drained_closed_file, forget_resume_offset, fresh_sink_view,
    hold_has_begun, ilp_chunk_ranges, is_permanent_refusal, isolate_refused_lines, note_spill_ack,
    note_spill_file_unreadable, quarantine_spill_file, record_resume_offset, replay_policy_for_dir,
    resend_through_for, resume_offset_for, rewind_after_suspicion, set_aside_rejected_lines,
    spill_file_may_still_be_appended,
};

/// File extension of the framed depth spill. Deliberately not `ilp`, so the
/// text replay (`tick_spill_replay::list_spill_files`) never reads a framed
/// file as newline-delimited text.
pub const DEPTH_FRAMED_SPILL_EXTENSION: &str = "dspl";

/// The four bytes every record starts with.
pub const FRAME_MAGIC: [u8; 4] = *b"TVDS";

/// Header size: magic (4), version (1), reserved (3), length (4), CRC (4).
pub const FRAME_HEADER_BYTES: usize = 16;

/// ILP protocol version 1 (text). Every depth row today.
pub const ILP_VERSION_1: u8 = 1;

/// ILP protocol version 2 (binary doubles and arrays). Written once the
/// depth array table lands (plan ITEM 49d step 2).
pub const ILP_VERSION_2: u8 = 2;

/// Largest payload one record may carry. The depth producer buffer is bounded
/// at 32 MiB (`MAX_DEPTH_PRODUCER_BUFFER_BYTES`) and v1 payloads are cut into
/// records of about [`REPLAY_MAX_CHUNK_BYTES`], so a record past this length
/// is never written; the reader treats a header claiming more as corruption,
/// which also bounds the memory one candidate can make it read.
pub const MAX_RECORD_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Counter of byte regions and records set aside to quarantine by the framed
/// replay, labelled by `reason` (`refused`, `corrupt`, `torn_tail`).
pub const FRAMED_SET_ASIDE_COUNTER: &str = "tv_depth_framed_spill_set_aside_total";

/// Suffix of the quarantine file that keeps whole records QuestDB refused.
pub const REJECTED_RECORDS_SUFFIX: &str = ".rejected-records";

/// Suffix of the quarantine file that keeps bytes that did not form a record.
pub const CORRUPT_BYTES_SUFFIX: &str = ".corrupt-bytes";

/// Serialises appends to framed spill files inside this process. The writer
/// thread, the rescue thread and the drain's inline fallback can spill depth
/// at the same moment into the same hour file; a record is two writes (header
/// and payload), and two of them interleaving would cut both records apart.
/// Held only across the writes, never across the sync.
static FRAMED_APPEND_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Persistent consecutive permanent-refusal streak across replay rounds for
/// framed depth spill files (Wave-33 Reviewer 3 #4), mirroring
/// `CAS_DLQ_QUARANTINE_STREAK` so a table-wide schema/endpoint refusal stops at
/// 3 records total across rounds instead of quarantining 3 records per round.
static DEPTH_FRAMED_QUARANTINE_STREAK: std::sync::LazyLock<
    std::sync::Mutex<crate::tick_spill_replay::QuarantineStreak>,
> = std::sync::LazyLock::new(|| {
    std::sync::Mutex::new(crate::tick_spill_replay::QuarantineStreak::default())
});

fn depth_framed_quarantine_streak_stopped_for(status: u16) -> bool {
    DEPTH_FRAMED_QUARANTINE_STREAK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .stopped_for(status)
}

fn depth_framed_record_quarantine_streak(status: u16) -> (bool, u32) {
    let mut guard = DEPTH_FRAMED_QUARANTINE_STREAK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let stopped = guard.record(status);
    (stopped, guard.count())
}

fn depth_framed_reset_quarantine_streak() {
    DEPTH_FRAMED_QUARANTINE_STREAK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reset();
}

#[cfg(test)]
fn reset_depth_framed_quarantine_streak_for_test() {
    depth_framed_reset_quarantine_streak();
}

/// CRC-32 (IEEE) of the header fields after the magic and the payload.
fn record_crc(header_fields: &[u8], payload: &[u8]) -> u32 {
    crate::ws_frame_spill::crc32_ieee_of(&[header_fields, payload])
}

/// The 16-byte header for `payload`.
///
/// # Errors
/// `InvalidInput` when the payload is longer than
/// [`MAX_RECORD_PAYLOAD_BYTES`] or the version is not 1 or 2.
pub fn encode_header(version: u8, payload: &[u8]) -> std::io::Result<[u8; FRAME_HEADER_BYTES]> {
    if version != ILP_VERSION_1 && version != ILP_VERSION_2 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unknown ILP version {version} for a framed depth spill record"),
        ));
    }
    let len = u32::try_from(payload.len())
        .ok()
        .filter(|l| (*l as usize) <= MAX_RECORD_PAYLOAD_BYTES)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "a {}-byte payload is past the {MAX_RECORD_PAYLOAD_BYTES}-byte framed \
                     record limit",
                    payload.len()
                ),
            )
        })?;
    let mut header = [0_u8; FRAME_HEADER_BYTES];
    header[0..4].copy_from_slice(&FRAME_MAGIC);
    header[4] = version;
    header[8..12].copy_from_slice(&len.to_le_bytes());
    let crc = record_crc(&header[4..12], payload);
    header[12..16].copy_from_slice(&crc.to_le_bytes());
    Ok(header)
}

/// Appends `payload` to `file` as one or more framed records, syncing to stable
/// storage (`sync_data()`) outside [`FRAMED_APPEND_LOCK`], and returns how many
/// records were written.
///
/// Compatibility wrapper around [`append_framed_records_synced`] with
/// `sync = true`. Callers that control sync durability themselves (such as
/// `depth_persistence::spill_failed_depth_ilp`, which passes
/// `SPILL_UNSYNCED_ON_DRAIN` on the frame drain and a single `fdatasync` on
/// writer/rescue threads) call [`append_framed_records_synced`] directly with
/// `sync = false`.
///
/// # Errors
/// Any write or sync error, or `InvalidInput` from [`encode_header`].
pub fn append_framed_records(
    file: &mut File,
    payload: &[u8],
    version: u8,
) -> std::io::Result<usize> {
    let _bytes_written = append_framed_records_synced(file, payload, version, true)?;
    Ok(if version == ILP_VERSION_1 {
        ilp_chunk_ranges(payload, REPLAY_MAX_CHUNK_BYTES).len()
    } else {
        1
    })
}

/// Appends `payload` to `file` as one or more framed records with
/// caller-controlled durability (`sync`), returning exact bytes written by this
/// call (header + payload across every record written).
///
/// A v1 payload is cut at line boundaries into records of about
/// [`REPLAY_MAX_CHUNK_BYTES`], the size replay POSTs; a v2 payload is binary
/// and is written as one record. All records of one call are written under
/// one hold of [`FRAMED_APPEND_LOCK`], so no other spill can land between
/// them. When `sync` is `true`, calls `file.sync_data()?` outside the lock;
/// when `sync` is `false`, the caller owns sync scheduling (e.g. unsynced on
/// the frame drain, or a single caller-issued `fdatasync` off-drain).
///
/// # Errors
/// Any write or sync error, or `InvalidInput` from [`encode_header`]. A failed
/// write truncates the partial tail back to the last complete record boundary.
pub fn append_framed_records_synced(
    file: &mut File,
    payload: &[u8],
    version: u8,
    sync: bool,
) -> std::io::Result<u64> {
    // O(1) EXEMPT: begin — cold path, runs only after a flush already failed.
    let guard = FRAMED_APPEND_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut last_good_len = file.metadata().map(|m| m.len()).ok();
    let write_res: std::io::Result<u64> = (|| {
        let mut bytes_written = 0_u64;
        if version == ILP_VERSION_1 {
            for range in ilp_chunk_ranges(payload, REPLAY_MAX_CHUNK_BYTES) {
                let part = &payload[range];
                let header = encode_header(version, part)?;
                file.write_all(&header)?;
                file.write_all(part)?;
                let rec_bytes = u64::try_from(FRAME_HEADER_BYTES.saturating_add(part.len()))
                    .unwrap_or(u64::MAX);
                if let Some(len) = last_good_len.as_mut() {
                    *len = len.saturating_add(rec_bytes);
                }
                bytes_written = bytes_written.saturating_add(rec_bytes);
            }
        } else {
            let header = encode_header(version, payload)?;
            file.write_all(&header)?;
            file.write_all(payload)?;
            let rec_bytes =
                u64::try_from(FRAME_HEADER_BYTES.saturating_add(payload.len())).unwrap_or(u64::MAX);
            if let Some(len) = last_good_len.as_mut() {
                *len = len.saturating_add(rec_bytes);
            }
            bytes_written = rec_bytes;
        }
        Ok(bytes_written)
    })();
    if write_res.is_err()
        && let Some(good_len) = last_good_len
    {
        // Wave-28 (DB-H4 + Reviewer 2): truncate ONLY the partial/torn tail
        // back to `last_good_len` (never rewinding past an already-complete
        // record that a concurrent replayer could have observed and recorded
        // in `resume_offset`) and reposition the fd so non-O_APPEND handles
        // cannot create NUL-filled sparse holes.
        if let Err(err) = file.set_len(good_len) {
            tracing::debug!(good_len, error = %err, "framed spill rollback set_len failed");
        }
        if let Err(err) = file.seek(SeekFrom::Start(good_len)) {
            tracing::debug!(good_len, error = %err, "framed spill rollback seek failed");
        }
    }
    drop(guard);
    let bytes_written = write_res?;
    if sync {
        // `File::flush()` is a no-op on unbuffered `std::fs::File`; `sync_data()`
        // flushes framed depth records to stable storage outside `FRAMED_APPEND_LOCK`.
        file.sync_data()?;
    }
    Ok(bytes_written)
    // O(1) EXEMPT: end
}

/// What [`read_record_at`] found at an offset.
#[derive(Debug, PartialEq, Eq)]
pub enum RecordAt {
    /// A whole record whose CRC checks. The payload is in the caller's
    /// scratch buffer; `next` is the offset just after it.
    Whole { version: u8, next: u64 },
    /// The file ends inside the header or the payload: a write still in
    /// flight on the live file, or a torn tail on a closed one.
    Incomplete,
    /// Bad magic, an unknown version, non-zero reserved bytes, a length past
    /// the limit, or a CRC mismatch.
    Corrupt,
}

/// Reads the record starting at `offset` into `scratch` (payload only).
///
/// # Errors
/// Only I/O errors; every malformed shape is a [`RecordAt`] verdict.
pub fn read_record_at(
    file: &File,
    offset: u64,
    file_len: u64,
    scratch: &mut Vec<u8>,
) -> std::io::Result<RecordAt> {
    let mut unlimited = u64::MAX;
    Ok(
        read_record_at_budgeted(file, offset, file_len, scratch, &mut unlimited)?
            .unwrap_or(RecordAt::Corrupt),
    )
}

/// Budgeted variant of [`read_record_at`] used during resync scanning so a
/// corrupt file packed with fake `FRAME_MAGIC` headers cannot trigger quadratic
/// disk reads. Returns `Ok(None)` when `remaining_budget` is exhausted before
/// the header or payload read is issued.
fn read_record_at_budgeted(
    file: &File,
    offset: u64,
    file_len: u64,
    scratch: &mut Vec<u8>,
    remaining_budget: &mut u64,
) -> std::io::Result<Option<RecordAt>> {
    let header_end = offset.saturating_add(FRAME_HEADER_BYTES as u64);
    if header_end > file_len {
        return Ok(Some(RecordAt::Incomplete));
    }
    let header_cost = FRAME_HEADER_BYTES as u64;
    if *remaining_budget < header_cost {
        return Ok(None);
    }
    *remaining_budget -= header_cost;
    let mut header = [0_u8; FRAME_HEADER_BYTES];
    file.read_exact_at(&mut header, offset)?;
    if header[0..4] != FRAME_MAGIC
        || (header[4] != ILP_VERSION_1 && header[4] != ILP_VERSION_2)
        || header[5..8] != [0, 0, 0]
    {
        return Ok(Some(RecordAt::Corrupt));
    }
    let len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    if len > MAX_RECORD_PAYLOAD_BYTES {
        return Ok(Some(RecordAt::Corrupt));
    }
    let next = header_end.saturating_add(len as u64);
    if next > file_len {
        return Ok(Some(RecordAt::Incomplete));
    }
    let payload_cost = len as u64;
    if *remaining_budget < payload_cost {
        return Ok(None);
    }
    *remaining_budget -= payload_cost;
    scratch.clear();
    scratch.resize(len, 0);
    file.read_exact_at(scratch, header_end)?;
    let crc = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
    if record_crc(&header[4..12], scratch) != crc {
        return Ok(Some(RecordAt::Corrupt));
    }
    Ok(Some(RecordAt::Whole {
        version: header[4],
        next,
    }))
}

/// Bytes scanned per read while looking for the next record after a bad one.
const RESYNC_WINDOW_BYTES: usize = 1024 * 1024;

/// Maximum total header + payload bytes verified during one [`find_next_record`]
/// resync scan. Bounds worst-case disk amplification to `min(2 * file_len, 128 MiB)`
/// even when a corrupt file repeats valid-looking `FRAME_MAGIC` headers.
const RESYNC_MAX_VERIFY_BUDGET_BYTES: u64 = 128 * 1024 * 1024;

/// The offset of the first whole, CRC-valid record at or after `from`, or
/// `None` when there is none before `file_len` (or the verification byte
/// budget is exhausted, in which case the caller quarantines the tail).
///
/// # Errors
/// Only I/O errors.
pub fn find_next_record(
    file: &File,
    from: u64,
    file_len: u64,
    scratch: &mut Vec<u8>,
) -> std::io::Result<Option<u64>> {
    // O(1) EXEMPT: begin — cold, runs only after a corrupt record.
    let mut verify_budget = file_len
        .saturating_mul(2)
        .min(RESYNC_MAX_VERIFY_BUDGET_BYTES);
    let mut window = vec![0_u8; RESYNC_WINDOW_BYTES]; // APPROVED: cold path, after corruption
    let mut start = from;
    while start < file_len {
        let want = usize::try_from(file_len - start)
            .unwrap_or(usize::MAX)
            .min(RESYNC_WINDOW_BYTES);
        if want < FRAME_MAGIC.len() {
            break;
        }
        file.read_exact_at(&mut window[..want], start)?;
        // Match all 4 bytes of FRAME_MAGIC inside the window. Offsets within
        // the trailing `FRAME_MAGIC.len() - 1` bytes are checked in full at the
        // start of the overlapping next window (and cannot start a whole record
        // on the final window because fewer than 4 bytes remain before EOF).
        let last_full = want - FRAME_MAGIC.len();
        let mut i = 0_usize;
        while i <= last_full {
            if window[i..i + FRAME_MAGIC.len()] == FRAME_MAGIC {
                let candidate = start + i as u64;
                match read_record_at_budgeted(
                    file,
                    candidate,
                    file_len,
                    scratch,
                    &mut verify_budget,
                )? {
                    Some(RecordAt::Whole { .. }) => return Ok(Some(candidate)),
                    Some(RecordAt::Incomplete | RecordAt::Corrupt) => {}
                    None => {
                        warn!(
                            from,
                            candidate,
                            file_len,
                            "depth framed resync hit verification byte cap; quarantining remaining tail"
                        );
                        return Ok(None);
                    }
                }
            }
            i += 1;
        }
        if start.saturating_add(want as u64) >= file_len {
            break;
        }
        // Overlap by the magic length less one, so a magic split across two
        // windows is still seen in full on the next window.
        let advance = want.saturating_sub(FRAME_MAGIC.len() - 1).max(1);
        start = start.saturating_add(advance as u64);
    }
    Ok(None)
    // O(1) EXEMPT: end
}

/// Lists framed depth spill files, oldest first (the name carries the hour).
/// Uses `symlink_metadata` so symlinks are never returned as spill files.
#[must_use]
pub fn list_framed_spill_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file())
                && p.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case(DEPTH_FRAMED_SPILL_EXTENSION))
        })
        .collect();
    files.sort();
    files
}

/// Whether a framed spill file was written ENTIRELY before the market-data
/// floor: the hour in its name has ended AND its mtime is, both at or before
/// the floor. `false` with no floor, a name with no hour, or an unreadable
/// mtime (doubt replays as before). O(1): two compares and one `SystemTime`
/// subtraction.
///
/// Honest limit: the file of the hour the floor falls in is replayed whole,
/// rows from before the floor included, because a binary v2 payload cannot be
/// judged row by row here.
fn framed_file_below_floor(
    path: &Path,
    meta: &std::fs::Metadata,
    floor_unix_nanos: Option<i64>,
) -> bool {
    let Some(floor) = floor_unix_nanos else {
        return false;
    };
    let Ok(floor_secs) = u64::try_from(floor.div_euclid(1_000_000_000)) else {
        return false;
    };
    let Some(hour) = crate::tick_spill_replay::spill_file_hour(path) else {
        return false;
    };
    let hour_ended_by_floor = hour
        .checked_add(1)
        .and_then(|h| h.checked_mul(3_600))
        .is_some_and(|end| end <= floor_secs);
    let written_by_floor = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|m| m.as_secs() <= floor_secs);
    hour_ended_by_floor && written_by_floor
}

/// Opens a regular quarantine side-file for append with `O_NOFOLLOW | O_NONBLOCK`,
/// returning `(file, pre_len, newly_created)`.
fn open_quarantine_append_file(target: &Path) -> std::io::Result<(File, u64, bool)> {
    let newly_created = match std::fs::symlink_metadata(target) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(std::io::Error::other(format!(
                "quarantine target {} is not a regular file",
                target.display()
            )));
        }
        Ok(_) => false,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => return Err(err),
    };
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let out = opts.open(target)?;
    let meta = out.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::other(format!(
            "quarantine descriptor {} is not a regular file",
            target.display()
        )));
    }
    let pre_len = meta.len();
    Ok((out, pre_len, newly_created))
}

/// Rolls back a failed quarantine append to `pre_len` (and unlinks `target`
/// when newly created and empty) so ENOSPC mid-write cannot leave corrupt
/// partial records or empty clutter in quarantine.
fn rollback_quarantine_append(
    out: File,
    target: &Path,
    quarantine: &Path,
    pre_len: u64,
    newly_created: bool,
) {
    drop(out.set_len(pre_len));
    drop(out.sync_data());
    drop(out);
    if newly_created && pre_len == 0 {
        drop(std::fs::remove_file(target));
        drop(crate::seal_spill::sync_directory(quarantine));
    }
}

/// Appends `bytes` to `<dir>/quarantine/<file name><suffix>`, syncs the file
/// and quarantine directory, and rolls back to `pre_len` (unlinking if newly
/// created) on any error.
fn set_aside(dir: &Path, spill_path: &Path, suffix: &str, bytes: &[u8]) -> std::io::Result<()> {
    let quarantine = dir.join(QUARANTINE_DIR);
    std::fs::create_dir_all(&quarantine)?;
    let name = spill_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("depth-spill");
    let target = quarantine.join(format!("{name}{suffix}"));
    let (mut out, pre_len, newly_created) = open_quarantine_append_file(&target)?;
    if let Err(err) = out
        .write_all(bytes)
        .and_then(|()| out.sync_data())
        .and_then(|()| crate::seal_spill::sync_directory(&quarantine))
    {
        rollback_quarantine_append(out, &target, &quarantine, pre_len, newly_created);
        crate::depth_persistence::invalidate_depth_spill_held_cache(dir);
        return Err(err);
    }
    crate::depth_persistence::invalidate_depth_spill_held_cache(dir);
    Ok(())
}

/// Copies `[from, to)` of `file` to the corrupt-bytes quarantine file in fixed
/// 64 KiB chunks so a large corrupt span never triggers an unbounded allocation,
/// rolling back to `pre_len` (and unlinking if newly created) on any error.
fn set_aside_region(
    dir: &Path,
    spill_path: &Path,
    file: &File,
    from: u64,
    to: u64,
) -> std::io::Result<u64> {
    // O(1) EXEMPT: begin — cold, after corruption; bounded fixed chunk buffer.
    const CHUNK_BYTES: usize = 64 * 1024;
    let total = to.saturating_sub(from);
    let quarantine = dir.join(QUARANTINE_DIR);
    std::fs::create_dir_all(&quarantine)?;
    let name = spill_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("depth-spill");
    let target = quarantine.join(format!("{name}{CORRUPT_BYTES_SUFFIX}"));
    let (mut out, pre_len, newly_created) = open_quarantine_append_file(&target)?;
    let copy_res: std::io::Result<()> = (|| {
        let mut buf = vec![0_u8; CHUNK_BYTES]; // APPROVED: cold path, fixed 64 KiB buffer
        let mut pos = from;
        while pos < to {
            let want = usize::try_from(to - pos)
                .unwrap_or(CHUNK_BYTES)
                .min(CHUNK_BYTES);
            file.read_exact_at(&mut buf[..want], pos)?;
            out.write_all(&buf[..want])?;
            pos = pos.saturating_add(want as u64);
        }
        out.sync_data()?;
        crate::seal_spill::sync_directory(&quarantine)?;
        Ok(())
    })();
    if let Err(err) = copy_res {
        rollback_quarantine_append(out, &target, &quarantine, pre_len, newly_created);
        crate::depth_persistence::invalidate_depth_spill_held_cache(dir);
        return Err(err);
    }
    crate::depth_persistence::invalidate_depth_spill_held_cache(dir);
    Ok(total)
    // O(1) EXEMPT: end
}

/// How one file's walk ended.
enum Walk {
    /// Every record up to the end of the file is dealt with.
    Done,
    /// The live file ends inside a record (a write may be in flight): stop
    /// here and resume next round.
    WaitForWriter,
    /// QuestDB refused transiently or could not be reached, or a quarantine
    /// write failed: stop the round.
    Failed,
    /// The next record holds rows for a table this process has not ensured
    /// (2026-11-07, `ilp_table_gate`): nothing of it is posted, the file is
    /// kept from this record on, and the round moves to the next file.
    HeldTableNotEnsured(crate::ilp_table_gate::GatedTable),
    /// The partition archiver claimed the quiesce lock while this replay paused
    /// for inter-chunk pacing: progress so far is kept and the round ends cleanly.
    HeldArchiveQuiesce,
    /// The in-session hold window began mid-file: progress so far is kept and
    /// the round ends cleanly without posting further records.
    HeldInSession,
    /// The WAL sink turned suspect mid-file: progress so far is kept and the
    /// round ends cleanly under `reason = "sink_suspect"`.
    HeldSinkSuspect,
}

/// Replays every framed depth spill file in `dir` into QuestDB.
///
/// Same contract as `tick_spill_replay::replay_spill_dir`: oldest file first;
/// the first transient failure stops the round, keeping the offset of the last
/// record dealt with; a file the writer may still append to (the last one, or
/// any whose hour has not passed or that was written in the last
/// `SPILL_LIVE_FILE_QUIET_SECS`) and a file that grew while it was read are
/// never truncated, their drained offset is remembered instead; a closed file
/// is truncated (not deleted) once every record is dealt with AND QuestDB's
/// acknowledgements are confirmed (audit DA-13b). Replaying a record twice is
/// harmless: the `market_depth` dedup key carries `depth_kind` and
/// `capture_seq`, so a row upserts onto itself.
pub async fn replay_framed_spill_dir(
    dir: &Path,
    url: &str,
    client: &Client,
    view: &SpillSinkView,
) -> SpillReplayOutcome {
    let hold = replay_policy_for_dir(dir).hold;
    replay_framed_spill_dir_quiesced(
        dir,
        url,
        client,
        view,
        crate::archive_quiesce::process_archive_quiesce(),
        crate::archive_quiesce::WRITER_QUIESCE_WAIT,
        || hold_has_begun(hold, dir, view),
    )
    .await
}

/// [`replay_framed_spill_dir`] under a given archive quiesce lock, wait, and
/// `hold_began` predicate: the process lock, `WRITER_QUIESCE_WAIT`, and
/// `hold_has_begun` in production; a private lock and deterministic closures
/// in tests (PR AA + Wave-44 C3).
// TEST-EXEMPT: covered by test_framed_spill_round_ends_when_quiesce_busy_files_kept
pub(crate) async fn replay_framed_spill_dir_quiesced(
    dir: &Path,
    url: &str,
    client: &Client,
    view: &SpillSinkView,
    quiesce: &crate::archive_quiesce::ArchiveQuiesce,
    quiesce_wait: std::time::Duration,
    hold_began: impl Fn() -> bool,
) -> SpillReplayOutcome {
    let mut outcome = SpillReplayOutcome::default();
    for reason in ["refused", "corrupt", "torn_tail"] {
        metrics::counter!(FRAMED_SET_ASIDE_COUNTER, "reason" => reason).increment(0);
    }
    let files = list_framed_spill_files(dir);
    let last_index = files.len().saturating_sub(1);
    let mut scratch: Vec<u8> = Vec::new();
    let mut bytes_since_pace: u64 = 0;
    for (file_index, path) in files.into_iter().enumerate() {
        let file_view_owned = fresh_sink_view(view);
        let view = &file_view_owned;
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) => {
                note_spill_file_unreadable(&path, "spill_stat_failed", &err);
                outcome.files_failed = outcome.files_failed.saturating_add(1);
                return outcome;
            }
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let file_len = meta.len();
        if file_len == 0 {
            forget_resume_offset(&path);
            outcome.files_skipped_empty = outcome.files_skipped_empty.saturating_add(1);
            continue;
        }
        // The market-data floor (live audit F2/F5/F6, 2026-10-29). A framed
        // payload can be binary ILP v2, so its rows cannot be judged line by
        // line; a file is judged WHOLE, by the hour in its name and its
        // mtime, and moved to `quarantine/` (kept, never posted) only when
        // both end at or before the floor.
        if framed_file_below_floor(&path, &meta, view.market_data_floor_unix_nanos) {
            match quarantine_spill_file(dir, &path) {
                Ok(moved) => {
                    metrics::counter!(
                        crate::market_data_floor::SPILL_REPLAY_BELOW_FLOOR_COUNTER,
                        "dir" => "depth",
                        "unit" => "file"
                    )
                    .increment(1);
                    outcome.files_below_floor = outcome.files_below_floor.saturating_add(1);
                    warn!(
                        code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                        source = "spill_below_market_data_floor",
                        path = %moved.display(),
                        bytes = file_len,
                        floor_unix_nanos = view.market_data_floor_unix_nanos.unwrap_or_default(),
                        "a framed depth spill file written entirely before the market-data \
                         floor (the last reset) was moved to quarantine whole. It is NOT \
                         posted and every byte is kept, so a wipe is not undone by an old \
                         spill file."
                    );
                    continue;
                }
                Err(err) => {
                    note_spill_file_unreadable(&path, "spill_below_floor_move_failed", &err);
                    outcome.files_failed = outcome.files_failed.saturating_add(1);
                    return outcome;
                }
            }
        }
        let writer_may_still_append =
            spill_file_may_still_be_appended(&path, &meta, file_index == last_index, view, "depth");
        rewind_after_suspicion(&path, view, "depth");
        let raw = resume_offset_for(&path);
        let resume_from = if raw > file_len {
            forget_resume_offset(&path);
            0
        } else {
            raw
        };
        // Below this offset a rewound re-send does not set a damaged stretch
        // or a torn tail aside again (judged on the bytes on disk); a record
        // QuestDB refuses is still set aside (2026-10-13 (DA-13b review)).
        let resend_through = resend_through_for(&path);
        if resume_from == file_len {
            // Fully drained: empty it once its hour has closed and its acks
            // are confirmed (audit DA-13b; before, a file drained while live
            // was never emptied).
            if !writer_may_still_append {
                let empty_view = fresh_sink_view(view);
                match empty_drained_closed_file(&path, &empty_view, "depth", file_len) {
                    EmptyOutcome::Emptied => {
                        info!(
                            path = %path.display(),
                            "emptied a drained framed depth spill file whose acknowledgements \
                             are confirmed"
                        );
                    }
                    EmptyOutcome::Deferred => {
                        outcome.files_awaiting_confirm =
                            outcome.files_awaiting_confirm.saturating_add(1);
                    }
                    EmptyOutcome::Failed => {
                        outcome.files_failed = outcome.files_failed.saturating_add(1);
                        return outcome;
                    }
                }
            }
            outcome.files_skipped_empty = outcome.files_skipped_empty.saturating_add(1);
            continue;
        }
        // PR AA (owner Quote 51): the same per-file hold as the text spill
        // replay. A framed file holds depth rows of OLD hours, so it is
        // posted only while no archiver is copying and dropping one of them;
        // dropped around inter-chunk pacing sleeps so a waiting archiver is
        // never blocked during sleep. A bounded-wait miss ends the round with
        // the file kept as it is.
        let Some(quiesce_guard) = quiesce.shared(quiesce_wait).await else {
            crate::archive_quiesce::note_quiesce_held(
                crate::archive_quiesce::QuiesceWriter::FramedSpillReplay,
            );
            outcome.files_held_archive_quiesce =
                outcome.files_held_archive_quiesce.saturating_add(1);
            return outcome;
        };
        let mut quiesce_guard = Some(quiesce_guard);
        let mut open_opts = std::fs::OpenOptions::new();
        open_opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = match open_opts.open(&path) {
            Ok(f) => f,
            Err(err) => {
                note_spill_file_unreadable(&path, "spill_open_failed", &err);
                outcome.files_failed = outcome.files_failed.saturating_add(1);
                return outcome;
            }
        };
        let opened_meta = match file.metadata() {
            Ok(m) => m,
            Err(err) => {
                note_spill_file_unreadable(&path, "spill_stat_failed", &err);
                outcome.files_failed = outcome.files_failed.saturating_add(1);
                return outcome;
            }
        };
        if !opened_meta.file_type().is_file() {
            continue;
        }
        if opened_meta.len() < file_len {
            forget_resume_offset(&path);
            continue;
        }
        let walk_len = opened_meta.len().min(file_len);
        let mut offset = resume_from;
        let mut sent_bytes: u64 = 0;
        let walk = walk_file(
            dir,
            &path,
            &file,
            walk_len,
            writer_may_still_append,
            resend_through,
            client,
            url,
            view,
            quiesce,
            quiesce_wait,
            &mut quiesce_guard,
            &hold_began,
            &mut bytes_since_pace,
            &mut offset,
            &mut sent_bytes,
            &mut outcome,
            &mut scratch,
            view.ensured_tables,
        )
        .await;
        // Stamp on ANY progress, not only `sent_bytes`: a refused record whose
        // lines were isolated had its good halves acknowledged by QuestDB
        // without adding to `sent_bytes`, and those acks need confirming
        // before the file is emptied too. Stamping a set-aside-only round as
        // well costs at most one more confirm cycle before the empty-out.
        if sent_bytes > 0 || offset > resume_from {
            note_spill_ack(&path, view, resume_from, offset);
        }
        if offset > resume_from {
            record_resume_offset(&path, offset);
        }
        outcome.bytes_replayed = outcome.bytes_replayed.saturating_add(sent_bytes);
        metrics::counter!("tv_tick_spill_replayed_bytes_total").increment(sent_bytes);
        match walk {
            Walk::Failed => {
                outcome.files_failed = outcome.files_failed.saturating_add(1);
                metrics::counter!("tv_tick_spill_replay_failed_total").increment(1);
                return outcome;
            }
            Walk::HeldArchiveQuiesce => {
                crate::archive_quiesce::note_quiesce_held(
                    crate::archive_quiesce::QuiesceWriter::FramedSpillReplay,
                );
                outcome.files_held_archive_quiesce =
                    outcome.files_held_archive_quiesce.saturating_add(1);
                return outcome;
            }
            Walk::HeldSinkSuspect => {
                metrics::counter!(
                    SPILL_REPLAY_HELD_COUNTER,
                    "dir" => "depth",
                    "reason" => "sink_suspect"
                )
                .increment(1);
                outcome.files_held_sink_suspect = outcome.files_held_sink_suspect.saturating_add(1);
                return outcome;
            }
            Walk::HeldInSession => {
                metrics::counter!(
                    SPILL_REPLAY_HELD_COUNTER,
                    "dir" => "depth",
                    "reason" => "in_session"
                )
                .increment(1);
                outcome.files_held_in_session = outcome.files_held_in_session.saturating_add(1);
                return outcome;
            }
            // A file is counted as replayed only when rows reached QuestDB
            // this round (`sent_bytes`, which includes the good lines of an
            // isolated record), never for a round that only set bytes aside
            // (2026-10-13 (DA-13b review)).
            Walk::WaitForWriter => {
                if sent_bytes > 0 {
                    outcome.files_replayed = outcome.files_replayed.saturating_add(1);
                }
                continue;
            }
            // Held, not failed (2026-11-07): the offset of the last record
            // dealt with is already recorded above; the file is never emptied
            // here, and the round moves on.
            Walk::HeldTableNotEnsured(table) => {
                crate::ilp_table_gate::note_replay_held_table_not_ensured(
                    "depth", table, &path, offset,
                );
                outcome.files_held_table_not_ensured =
                    outcome.files_held_table_not_ensured.saturating_add(1);
                if sent_bytes > 0 {
                    outcome.files_replayed = outcome.files_replayed.saturating_add(1);
                }
                continue;
            }
            Walk::Done => {}
        }
        // Grown or shrank while read: never truncate on size mismatch.
        match std::fs::symlink_metadata(&path).map(|m| m.len()) {
            Ok(len_now) if len_now > file_len => {
                if sent_bytes > 0 {
                    outcome.files_replayed = outcome.files_replayed.saturating_add(1);
                }
                continue;
            }
            Ok(len_now) if len_now < file_len => {
                forget_resume_offset(&path);
                warn!(
                    path = %path.display(),
                    len_before = file_len,
                    len_now,
                    "framed depth spill file shrank while draining; skipping truncate and \
                     resetting resume offset"
                );
                if sent_bytes > 0 {
                    outcome.files_replayed = outcome.files_replayed.saturating_add(1);
                }
                continue;
            }
            Ok(_) => {}
            Err(err) => {
                // NOT truncating it; the next round resumes at the drained
                // offset.
                note_spill_file_unreadable(&path, "spill_recheck_failed", &err);
                outcome.files_failed = outcome.files_failed.saturating_add(1);
                return outcome;
            }
        }
        if sent_bytes > 0 {
            outcome.files_replayed = outcome.files_replayed.saturating_add(1);
        }
        if writer_may_still_append {
            if sent_bytes == 0 {
                continue;
            }
            info!(
                path = %path.display(),
                bytes = sent_bytes,
                resume_from = offset,
                "recovered spilled depth rows into the database. The writer may still append \
                 to this file, so it is left intact and the next round resumes at the drained \
                 offset"
            );
            continue;
        }
        let empty_view = fresh_sink_view(view);
        match empty_drained_closed_file(&path, &empty_view, "depth", file_len) {
            EmptyOutcome::Emptied if sent_bytes > 0 => {
                info!(
                    path = %path.display(),
                    bytes = sent_bytes,
                    "recovered spilled depth rows into the database and emptied the closed \
                     spill file"
                );
            }
            EmptyOutcome::Emptied => {
                info!(
                    path = %path.display(),
                    "emptied a drained framed depth spill file. Nothing was sent this round: \
                     its last bytes were set aside in quarantine"
                );
            }
            EmptyOutcome::Deferred => {
                outcome.files_awaiting_confirm = outcome.files_awaiting_confirm.saturating_add(1);
                if sent_bytes > 0 {
                    info!(
                        path = %path.display(),
                        bytes = sent_bytes,
                        "recovered spilled depth rows into the database; the drained file is \
                         kept until QuestDB's acknowledgement is confirmed, then emptied"
                    );
                }
            }
            EmptyOutcome::Failed => {
                outcome.files_failed = outcome.files_failed.saturating_add(1);
                return outcome;
            }
        }
    }
    outcome
}
/// Walks one file from `*offset`, POSTing each whole record.
#[allow(clippy::too_many_arguments)] // APPROVED: private helper of one caller; the state is the caller's
async fn walk_file<'q>(
    dir: &Path,
    path: &Path,
    file: &File,
    file_len: u64,
    live: bool,
    resend_through: u64,
    client: &Client,
    url: &str,
    view: &SpillSinkView,
    quiesce: &'q crate::archive_quiesce::ArchiveQuiesce,
    quiesce_wait: std::time::Duration,
    quiesce_guard: &mut Option<tokio::sync::RwLockReadGuard<'q, ()>>,
    hold_began: &impl Fn() -> bool,
    bytes_since_pace: &mut u64,
    offset: &mut u64,
    sent_bytes: &mut u64,
    outcome: &mut SpillReplayOutcome,
    scratch: &mut Vec<u8>,
    ensured: crate::ilp_table_gate::EnsuredTables,
) -> Walk {
    // Wave-33 Reviewer 3 #4: initialize false (never infer acceptance from
    // `*offset > 0`, which may only reflect prior quarantines/resyncs) and
    // flip to `true` ONLY when QuestDB actually accepts at least one row.
    let mut accepted_in_file = false;
    while *offset < file_len {
        let verdict = match read_record_at(file, *offset, file_len, scratch) {
            Ok(v) => v,
            Err(err) => {
                warn!(
                    path = %path.display(),
                    %err,
                    offset = *offset,
                    "framed depth spill replay could not read a record — leaving the file \
                     for the next round"
                );
                return Walk::Failed;
            }
        };
        let (version, next) = match verdict {
            RecordAt::Whole { version, next } => (version, next),
            RecordAt::Incomplete if live => return Walk::WaitForWriter,
            RecordAt::Incomplete | RecordAt::Corrupt => {
                // Look for the next good record. On the live file a corrupt
                // stretch with nothing good after it may still be followed by
                // records the writer has not appended yet, so wait.
                let resume = match find_next_record(file, *offset + 1, file_len, scratch) {
                    Ok(r) => r,
                    Err(err) => {
                        warn!(path = %path.display(), %err, "framed depth spill resync could not read");
                        return Walk::Failed;
                    }
                };
                let (to, reason) = match resume {
                    Some(n) => (n, "corrupt"),
                    None if live => return Walk::WaitForWriter,
                    None => (file_len, "torn_tail"),
                };
                if to <= resend_through {
                    // A rewound re-send (audit DA-13b review): the entire
                    // damaged stretch was already set aside and counted on the
                    // first pass. Safe to skip, unlike a refusal: whether bytes
                    // form a record depends only on the bytes on disk, which a
                    // rewind does not change.
                    *offset = to;
                    continue;
                }
                // Wave-32 F12: skip ONLY `[*offset .. to.min(resend_through)]`
                // and quarantine/count/log `[(*offset).max(resend_through) .. to]`
                // whenever `to > resend_through` so newly visible torn/corrupt
                // bytes past `resend_through` are never silently dropped.
                let fresh_from = (*offset).max(resend_through);
                match set_aside_region(dir, path, file, fresh_from, to) {
                    Ok(bytes) => {
                        metrics::counter!(FRAMED_SET_ASIDE_COUNTER, "reason" => reason)
                            .increment(1);
                        // Also on the paged rejected-lines counter, like any
                        // row kept out of the database (2026-10-13 (DA-13b
                        // review)): before, a torn tail or a damaged stretch
                        // moved only the local framed counter.
                        metrics::counter!(REPLAY_LINES_REJECTED_COUNTER, "dir" => "depth")
                            .increment(1);
                        error!(
                            code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                            path = %path.display(),
                            offset = fresh_from,
                            bytes,
                            reason,
                            "bytes in a framed depth spill file did not form a valid record (a \
                             torn write or a damaged disk block). They are kept in quarantine as \
                             <file>.corrupt-bytes and are NOT in the database; the replay carries \
                             on with the next valid record."
                        );
                        *offset = to;
                        continue;
                    }
                    Err(err) => {
                        warn!(
                            path = %path.display(),
                            %err,
                            "bytes that did not form a record could NOT be written to quarantine \
                             — the file is kept intact and retried next round"
                        );
                        return Walk::Failed;
                    }
                }
            }
        };
        // The ensure gate (2026-11-07, `ilp_table_gate`): a record for a table
        // this process has not ensured is never posted, so QuestDB cannot
        // auto-create that table with its timestamp named `timestamp`. This is
        // the path that made the live `market_depth_book` with that shape.
        if let Some(table) =
            crate::ilp_table_gate::first_unensured_in_record(version, scratch, ensured)
        {
            return Walk::HeldTableNotEnsured(table);
        }
        // Wave-44 C3: check BOTH fresh sink suspicion AND in-session hold
        // before each POST (parity with `tick_spill_replay::replay_spill_dir`).
        if fresh_sink_view(view).suspect {
            return Walk::HeldSinkSuspect;
        }
        if hold_began() {
            return Walk::HeldInSession;
        }
        // Pace once per cumulative `REPLAY_MAX_CHUNK_BYTES` posted (not per
        // small framed record), releasing the archive quiesce shared guard
        // across the sleep so a waiting archiver is never stalled behind it.
        if let Some(pace) = crate::tick_spill_replay::inter_chunk_pace_duration(
            view.live,
            *bytes_since_pace / (REPLAY_MAX_CHUNK_BYTES as u64),
        ) {
            *quiesce_guard = None;
            tokio::time::sleep(pace).await;
            *bytes_since_pace = 0;
            match quiesce.shared(quiesce_wait).await {
                Some(g) => *quiesce_guard = Some(g),
                None => return Walk::HeldArchiveQuiesce,
            }
            if fresh_sink_view(view).suspect {
                return Walk::HeldSinkSuspect;
            }
            if hold_began() {
                return Walk::HeldInSession;
            }
        }
        let body = bytes::Bytes::copy_from_slice(scratch);
        *bytes_since_pace = bytes_since_pace.saturating_add(body.len() as u64);
        let pre_ep = fresh_sink_view(view).suspect_episodes;
        match client.post(url).body(body.clone()).send().await {
            Ok(resp) if resp.status().is_success() => {
                *sent_bytes = sent_bytes.saturating_add(body.len() as u64);
                accepted_in_file = true;
                *offset = next;
                let post = fresh_sink_view(view);
                if !post.suspect && post.suspect_episodes == pre_ep {
                    depth_framed_reset_quarantine_streak();
                }
            }
            Ok(resp) if is_permanent_refusal(resp.status().as_u16()) => {
                let status = resp.status().as_u16();
                // Wave-33 Reviewer 3 #4: if the process-wide refusal streak has
                // already tripped for `status`, stop immediately BEFORE
                // quarantining and WITHOUT advancing `*offset` so subsequent
                // rounds never drain additional records into quarantine.
                if depth_framed_quarantine_streak_stopped_for(status) {
                    warn!(
                        code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                        path = %path.display(),
                        status,
                        offset = *offset,
                        "framed depth spill replay STOPPED before quarantine: refusal streak for \
                         this HTTP status already tripped — leaving record untouched for next round"
                    );
                    return Walk::Failed;
                }
                match set_aside_refused(
                    dir,
                    path,
                    version,
                    &body,
                    accepted_in_file,
                    *offset < resend_through,
                    client,
                    url,
                    outcome,
                    sent_bytes,
                )
                .await
                {
                    RefusalOutcome::LinesIsolated { accepted_any: true } => {
                        accepted_in_file = true;
                        *offset = next;
                        let post = fresh_sink_view(view);
                        if !post.suspect && post.suspect_episodes == pre_ep {
                            depth_framed_reset_quarantine_streak();
                        }
                    }
                    RefusalOutcome::LinesIsolated {
                        accepted_any: false,
                    }
                    | RefusalOutcome::WholeRecordQuarantined => {
                        *offset = next;
                        // Wave-33 Attacker 2 H3 / Reviewer 3 #4: cap consecutive
                        // zero-acceptance permanent refusals (whole-record OR
                        // all-lines-rejected ILP v1) of the same HTTP status (3)
                        // across rounds, so a table-wide schema/endpoint breakage
                        // leaves remaining records and files untouched on disk
                        // instead of quarantining the entire depth backlog.
                        let (tripped, records_in_a_row) =
                            depth_framed_record_quarantine_streak(status);
                        if tripped {
                            error!(
                                code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                path = %path.display(),
                                status,
                                records_in_a_row,
                                "framed depth spill replay STOPPED: consecutive records were \
                                 permanently refused by QuestDB with the same status. Remaining \
                                 records and files are left untouched and retried next round."
                            );
                            return Walk::Failed;
                        }
                    }
                    RefusalOutcome::WriteFailed => {
                        warn!(
                            path = %path.display(),
                            status,
                            "a refused framed depth record could not be set aside — the file \
                             is kept intact and retried next round"
                        );
                        return Walk::Failed;
                    }
                    RefusalOutcome::Transient => return Walk::Failed,
                }
            }
            Ok(resp) => {
                warn!(
                    path = %path.display(),
                    status = resp.status().as_u16(),
                    "framed depth spill replay was refused by QuestDB — the file is kept intact \
                     and retried next round"
                );
                return Walk::Failed;
            }
            Err(err) => {
                warn!(
                    path = %path.display(),
                    error_kind = %describe_send_error(&err),
                    "framed depth spill replay could not reach QuestDB — the file is kept intact \
                     and retried next round"
                );
                return Walk::Failed;
            }
        }
    }
    Walk::Done
}

/// Outcome of handling a permanently refused framed depth record.
enum RefusalOutcome {
    /// Specific ILP v1 lines were isolated into `.rejected-lines`; `accepted_any`
    /// is true when at least one good line from the record was accepted.
    LinesIsolated { accepted_any: bool },
    /// The whole record was permanently refused and set aside in `.rejected-records`.
    WholeRecordQuarantined,
    /// Writing to quarantine failed; leave file intact and stop the round.
    WriteFailed,
    /// QuestDB stopped answering transiently during line isolation; leave file intact.
    Transient,
}

/// Deals with a record QuestDB permanently refused, distinguishing partial
/// ILP v1 line isolation from whole-record quarantine so [`walk_file`] can
/// enforce [`crate::tick_spill_replay::QuarantineStreak`] on consecutive
/// whole-record permanent refusals (Wave-33 Attacker 2 H3).
///
/// `repeat` (the record lies below the file's `resend_through`, a re-send
/// after a rewind) no longer skips anything (2026-10-13 (DA-13b review)): the
/// rewind exists because the first pass's 2xx may have come from a suspended
/// table, so a record refused now may never have been kept. It is set aside
/// and counted again, and `repeat` only labels the log line. Honest limit: a
/// record refused on both passes is kept twice and counted twice on the
/// paged counter (errs loud, never drops a row). The good lines an isolation
/// re-POSTed are added to `sent_bytes`, so a round whose only rows landed
/// that way still reads as a recovery.
#[allow(clippy::too_many_arguments)] // APPROVED: private helper of one caller
async fn set_aside_refused(
    dir: &Path,
    path: &Path,
    version: u8,
    body: &bytes::Bytes,
    others_accepted: bool,
    repeat: bool,
    client: &Client,
    url: &str,
    outcome: &mut SpillReplayOutcome,
    sent_bytes: &mut u64,
) -> RefusalOutcome {
    if version == ILP_VERSION_1 {
        match isolate_refused_lines(client, url, body, others_accepted).await {
            LineIsolation::Isolated(rejected) => {
                return match set_aside_rejected_lines(dir, path, body, &rejected) {
                    Ok(bytes) => {
                        let rejected_bytes: u64 = rejected.iter().map(|r| r.len() as u64).sum();
                        let accepted_bytes = (body.len() as u64).saturating_sub(rejected_bytes);
                        *sent_bytes = sent_bytes.saturating_add(accepted_bytes);
                        let lines = rejected.len() as u64;
                        metrics::counter!(REPLAY_LINES_REJECTED_COUNTER, "dir" => "depth")
                            .increment(lines);
                        outcome.lines_set_aside = outcome.lines_set_aside.saturating_add(lines);
                        error!(
                            code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                            path = %path.display(),
                            lines,
                            bytes,
                            resent = repeat,
                            "QuestDB refused single depth rows in a framed spill record. They \
                             are kept in quarantine as <file>.rejected-lines and are NOT in the \
                             database; every other row of the record was accepted. \
                             resent=true: sent again after a QuestDB suspicion episode, so a \
                             row may be kept twice."
                        );
                        RefusalOutcome::LinesIsolated {
                            accepted_any: accepted_bytes > 0,
                        }
                    }
                    Err(_) => RefusalOutcome::WriteFailed,
                };
            }
            LineIsolation::Transient => return RefusalOutcome::Transient,
            LineIsolation::WholeFile => {}
        }
    }
    let Ok(header) = encode_header(version, body) else {
        return RefusalOutcome::WriteFailed;
    };
    let mut framed = Vec::with_capacity(FRAME_HEADER_BYTES + body.len()); // APPROVED: cold path, after a permanent refusal
    framed.extend_from_slice(&header);
    framed.extend_from_slice(body);
    match set_aside(dir, path, REJECTED_RECORDS_SUFFIX, &framed) {
        Ok(()) => {
            metrics::counter!(FRAMED_SET_ASIDE_COUNTER, "reason" => "refused").increment(1);
            // Audit K1: also on the PAGED rejected-lines counter, one per
            // record, like the torn-region branch above. Before, a whole
            // refused record moved only the local framed counter, so its
            // rows left the database with no page.
            metrics::counter!(REPLAY_LINES_REJECTED_COUNTER, "dir" => "depth").increment(1);
            outcome.files_quarantined = outcome.files_quarantined.saturating_add(1);
            error!(
                code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                path = %path.display(),
                bytes = body.len(),
                version,
                resent = repeat,
                "QuestDB permanently refused a whole framed depth spill record. It is kept, \
                 framed, in quarantine as <file>.rejected-records and is NOT in the database; \
                 the replay carries on with the next record. resent=true: sent again after a \
                 QuestDB suspicion episode, so the record may be kept twice."
            );
            RefusalOutcome::WholeRecordQuarantined
        }
        Err(_) => RefusalOutcome::WriteFailed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    static DEPTH_FRAMED_STREAK_TEST_LOCK: tokio::sync::Mutex<()> =
        tokio::sync::Mutex::const_new(());

    async fn lock_depth_streak() -> tokio::sync::MutexGuard<'static, ()> {
        let guard = DEPTH_FRAMED_STREAK_TEST_LOCK.lock().await;
        reset_depth_framed_quarantine_streak_for_test();
        guard
    }

    fn lock_depth_streak_blocking() -> tokio::sync::MutexGuard<'static, ()> {
        let guard = DEPTH_FRAMED_STREAK_TEST_LOCK.blocking_lock();
        reset_depth_framed_quarantine_streak_for_test();
        guard
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("tv-dspl-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir"); // APPROVED: test
        dir
    }

    fn write_records(path: &Path, payloads: &[(&[u8], u8)]) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open"); // APPROVED: test
        for (p, v) in payloads {
            append_framed_records(&mut f, p, *v).expect("append"); // APPROVED: test
        }
    }

    fn read_all_records(path: &Path) -> Vec<(u8, Vec<u8>)> {
        let f = File::open(path).expect("open"); // APPROVED: test
        let len = f.metadata().expect("meta").len(); // APPROVED: test
        let mut out = Vec::new();
        let mut off = 0;
        let mut scratch = Vec::new();
        while off < len {
            match read_record_at(&f, off, len, &mut scratch).expect("read") {
                RecordAt::Whole { version, next } => {
                    out.push((version, scratch.clone()));
                    off = next;
                }
                other => panic!("unexpected {other:?} at {off}"),
            }
        }
        out
    }

    /// An HTTP responder that reads the whole body and records it: 400 for a
    /// body containing `poison`, 503 for `busy`, 204 otherwise.
    async fn spawn_recording_server() -> (
        String,
        Arc<Mutex<Vec<Vec<u8>>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let bodies: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&bodies);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind"); // APPROVED: test
        let addr = listener.local_addr().expect("addr"); // APPROVED: test
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut req: Vec<u8> = Vec::new();
                let mut buf = vec![0_u8; 65536];
                let mut body_start = None;
                let mut content_len = 0_usize;
                loop {
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if body_start.is_none()
                        && let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        body_start = Some(i + 4);
                        let head = String::from_utf8_lossy(&req[..i]).to_ascii_lowercase();
                        content_len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                    }
                    if let Some(start) = body_start
                        && req.len() >= start + content_len
                    {
                        break;
                    }
                }
                let body = req[body_start.unwrap_or(req.len()).min(req.len())..].to_vec();
                let has = |needle: &[u8]| body.windows(needle.len()).any(|w| w == needle);
                let resp = if has(b"poison") {
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if has(b"busy") {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                if let Ok(mut b) = seen.lock() {
                    b.push(body);
                }
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/write"), bodies, handle)
    }

    fn client() -> Client {
        crate::http_client::build_probe_client(5).expect("client") // APPROVED: test
    }

    #[test]
    fn test_framed_record_round_trips_v1_and_v2_payloads() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("depth-dhan-1.dspl");
        // A v2-like payload: binary with newlines and spaces inside.
        let v2: &[u8] = b"market_depth,a=b \x10\n\x00 \n=\x0e\x01price \n";
        write_records(&path, &[(b"market_depth,x=1 y=2i 3\n", 1), (v2, 2)]);
        let records = read_all_records(&path);
        assert_eq!(
            records,
            vec![(1, b"market_depth,x=1 y=2i 3\n".to_vec()), (2, v2.to_vec())]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_append_framed_records_cuts_a_large_v1_payload_into_whole_line_records() {
        let dir = temp_dir("cut");
        let path = dir.join("depth-dhan-1.dspl");
        let mut payload = Vec::new();
        let mut sid = 0_u64;
        while payload.len() <= REPLAY_MAX_CHUNK_BYTES + 1024 {
            sid += 1;
            payload
                .extend_from_slice(format!("market_depth,s=1 security_id={sid}i 1\n").as_bytes());
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .expect("open");
        assert_eq!(
            append_framed_records(&mut f, &payload, 1).expect("append"),
            2
        );
        drop(f);
        let records = read_all_records(&path);
        assert_eq!(records.len(), 2);
        assert!(
            records.iter().all(|(_, p)| p.ends_with(b"\n")),
            "records hold whole lines"
        );
        let joined: Vec<u8> = records.into_iter().flat_map(|(_, p)| p).collect();
        assert_eq!(joined, payload, "no byte lost or reordered across records");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_encode_header_refuses_unknown_version_and_oversized_payload() {
        assert!(encode_header(3, b"x").is_err());
        assert!(encode_header(0, b"x").is_err());
        let big = vec![0_u8; MAX_RECORD_PAYLOAD_BYTES + 1];
        assert!(encode_header(2, &big).is_err());
        assert!(encode_header(2, &big[..MAX_RECORD_PAYLOAD_BYTES]).is_ok());
    }

    #[test]
    fn test_read_record_at_reports_torn_header_torn_payload_and_bad_crc() {
        let dir = temp_dir("torn");
        let path = dir.join("depth-dhan-1.dspl");
        write_records(&path, &[(b"abc def\n", 1)]);
        let f = File::open(&path).expect("open");
        let full = f.metadata().expect("meta").len();
        let mut s = Vec::new();
        assert_eq!(
            read_record_at(&f, 0, 10, &mut s).expect("r"),
            RecordAt::Incomplete
        );
        assert_eq!(
            read_record_at(&f, 0, full - 1, &mut s).expect("r"),
            RecordAt::Incomplete
        );
        assert!(matches!(
            read_record_at(&f, 0, full, &mut s).expect("r"),
            RecordAt::Whole { version: 1, .. }
        ));
        drop(f);
        // Flip one payload byte: the CRC must catch it.
        let mut bytes = std::fs::read(&path).expect("read");
        let last = bytes.len() - 2;
        bytes[last] ^= 0x01;
        std::fs::write(&path, &bytes).expect("write");
        let f = File::open(&path).expect("open");
        assert_eq!(
            read_record_at(&f, 0, full, &mut s).expect("r"),
            RecordAt::Corrupt
        );
        // Flip a length byte: also caught (CRC covers the length).
        bytes[last] ^= 0x01;
        bytes[8] ^= 0x01;
        std::fs::write(&path, &bytes).expect("write");
        let f = File::open(&path).expect("open");
        assert_ne!(
            read_record_at(&f, 0, full, &mut s).expect("r"),
            RecordAt::Whole {
                version: 1,
                next: full
            }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_replay_posts_each_record_whole_and_truncates_a_closed_file() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("replay");
        let view = crate::tick_spill_replay::tests::test_spill_view();
        let closed = dir.join("depth-dhan-1.dspl");
        // PR DP-8: the live file carries the view's current hour.
        let live = dir.join(format!(
            "depth-dhan-{}.dspl",
            crate::tick_spill_replay::tests::live_spill_hour(&view)
        ));
        let v2: &[u8] = b"bin \n with \n newlines \x00\x01";
        write_records(&closed, &[(b"market_depth,a=1 b=1i 1\n", 1), (v2, 2)]);
        write_records(&live, &[(b"market_depth,a=2 b=2i 2\n", 1)]);
        let (url, bodies, server) = spawn_recording_server().await;
        let out = replay_framed_spill_dir(&dir, &url, &client(), &view).await;
        server.abort();
        let bodies = bodies.lock().expect("lock").clone();
        assert_eq!(
            bodies,
            vec![
                b"market_depth,a=1 b=1i 1\n".to_vec(),
                v2.to_vec(),
                b"market_depth,a=2 b=2i 2\n".to_vec()
            ],
            "each record POSTed whole, in file order; the v2 body is not cut at its newlines"
        );
        assert_eq!(out.files_replayed, 2);
        assert_eq!(out.files_failed, 0);
        assert_eq!(
            out.files_awaiting_confirm, 1,
            "audit DA-13b: the closed file waits for its acks to be confirmed"
        );
        assert!(std::fs::metadata(&closed).expect("m").len() > 0);
        assert!(
            std::fs::metadata(&live).expect("m").len() > 0,
            "the live file is never truncated"
        );
        // A second round, acks confirmed, re-sends nothing and empties the
        // closed file.
        let (url, bodies, server) = spawn_recording_server().await;
        let _ = replay_framed_spill_dir(
            &dir,
            &url,
            &client(),
            &crate::tick_spill_replay::tests::confirmed_spill_view(&view),
        )
        .await;
        server.abort();
        assert!(
            bodies.lock().expect("lock").is_empty(),
            "the drained offset is remembered"
        );
        assert_eq!(
            std::fs::metadata(&closed).expect("m").len(),
            0,
            "closed file emptied"
        );
        forget_resume_offset(&live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PR AA step 1: while the partition archiver holds the old-hour writers
    /// out, a framed round posts nothing, keeps the file byte for byte and
    /// ends (counted, not failed); once released, the same record is posted.
    #[tokio::test]
    async fn test_framed_spill_round_ends_when_quiesce_busy_files_kept() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("quiesce-held");
        let view = crate::tick_spill_replay::tests::test_spill_view();
        let closed = dir.join("depth-dhan-1.dspl");
        write_records(&closed, &[(b"market_depth,a=1 b=1i 1\n", 1)]);
        let before = std::fs::read(&closed).expect("read"); // APPROVED: test
        let quiesce = crate::archive_quiesce::ArchiveQuiesce::new();
        let wait = std::time::Duration::from_millis(50);

        let (url, bodies, server) = spawn_recording_server().await;
        let archiver = quiesce.hold_writers(wait).await;
        assert!(archiver.is_some(), "the private lock starts free");
        let held =
            replay_framed_spill_dir_quiesced(&dir, &url, &client(), &view, &quiesce, wait, || {
                false
            })
            .await;
        assert_eq!(held.files_held_archive_quiesce, 1);
        assert_eq!(held.files_failed, 0, "a held file is deferred, not failed");
        assert_eq!(held.bytes_replayed, 0);
        assert!(
            bodies.lock().expect("lock").is_empty(),
            "nothing is posted while the archiver holds the writers out"
        );
        assert_eq!(std::fs::read(&closed).expect("read"), before);

        drop(archiver);
        let released =
            replay_framed_spill_dir_quiesced(&dir, &url, &client(), &view, &quiesce, wait, || {
                false
            })
            .await;
        server.abort();
        assert_eq!(released.files_held_archive_quiesce, 0);
        assert_eq!(
            released.files_replayed, 1,
            "the file is posted once released"
        );
        assert_eq!(
            bodies.lock().expect("lock").clone(),
            vec![b"market_depth,a=1 b=1i 1\n".to_vec()]
        );
        forget_resume_offset(&closed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_append_framed_records_synced_respects_sync_flag() {
        let dir = temp_dir("synced-flag");
        let path = dir.join("depth-dhan-1.dspl");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .expect("open");
        let rec1 = b"market_depth,x=1 y=1i 1\n";
        let rec2 = b"market_depth,x=2 y=2i 2\n";
        assert_eq!(
            append_framed_records_synced(&mut f, rec1, ILP_VERSION_1, false)
                .expect("unsynced append"),
            (FRAME_HEADER_BYTES + rec1.len()) as u64
        );
        assert_eq!(
            append_framed_records_synced(&mut f, rec2, ILP_VERSION_1, true).expect("synced append"),
            (FRAME_HEADER_BYTES + rec2.len()) as u64
        );
        drop(f);
        let records = read_all_records(&path);
        assert_eq!(
            records,
            vec![
                (ILP_VERSION_1, rec1.to_vec()),
                (ILP_VERSION_1, rec2.to_vec()),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (2026-11-07, `ilp_table_gate`): THE path that made the live
    /// `market_depth_book` with its timestamp named `timestamp`. The depth
    /// replay is spawned before the lane ensures the book table and, outside
    /// 08:00 to 15:45 IST, posts at once; a framed book (ILP v2) record that
    /// reaches a QuestDB with no such table makes QuestDB create it. A record
    /// for a table not ensured is now HELD: not posted, the file kept from it
    /// on, the round not failed, the next file still drained.
    ///
    /// Bite: remove the gate in `walk_file` and the book record is posted
    /// (first assert).
    #[tokio::test]
    async fn test_regression_a_book_record_is_held_until_its_table_is_ensured() {
        let _streak_guard = lock_depth_streak().await;
        use crate::ilp_table_gate::{EnsuredTables, GatedTable};
        let dir = temp_dir("book-held");
        let book = dir.join("depth-dhan-1.dspl");
        let book_v2: &[u8] = b"market_depth_book,security_id=1 bid=\x0e\n\x01 7";
        write_records(&book, &[(b"market_depth,a=1 b=1i 1\n", 1), (book_v2, 2)]);
        let levels = dir.join("depth-dhan-2.dspl");
        write_records(&levels, &[(b"market_depth,a=2 b=2i 2\n", 1)]);
        let mut view = crate::tick_spill_replay::tests::test_spill_view();
        view.ensured_tables = EnsuredTables::NONE.with(GatedTable::MarketDepth);
        let (url, bodies, server) = spawn_recording_server().await;
        let out = replay_framed_spill_dir(&dir, &url, &client(), &view).await;
        let posted = bodies.lock().expect("lock").clone();
        assert!(
            !posted.iter().any(|b| b.as_slice() == book_v2),
            "a book record must never be posted before its table is ensured"
        );
        assert_eq!(
            posted,
            vec![
                b"market_depth,a=1 b=1i 1\n".to_vec(),
                b"market_depth,a=2 b=2i 2\n".to_vec()
            ],
            "the level record before it and the next file still drain"
        );
        assert_eq!(out.files_held_table_not_ensured, 1);
        assert_eq!(out.files_failed, 0, "a hold is not a failure");
        let held_at = crate::tick_spill_replay::resume_offset_for(&book);
        assert!(held_at > 0, "the posted level record is kept as progress");
        assert!(
            held_at < std::fs::metadata(&book).expect("m").len(),
            "the book record is still waiting in the file"
        );

        // Once the table is ensured, the book record is posted.
        bodies.lock().expect("lock").clear();
        view.ensured_tables = EnsuredTables::ALL;
        let out = replay_framed_spill_dir(&dir, &url, &client(), &view).await;
        server.abort();
        let posted = bodies.lock().expect("lock").clone();
        assert_eq!(posted, vec![book_v2.to_vec()]);
        assert_eq!(out.files_held_table_not_ensured, 0);
        crate::tick_spill_replay::forget_resume_offset(&book);
        crate::tick_spill_replay::forget_resume_offset(&levels);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_a_torn_tail_on_the_live_file_waits_for_the_writer() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("live-torn");
        // PR DP-8: the live file carries the view's current hour.
        let live = dir.join(format!(
            "depth-dhan-{}.dspl",
            crate::tick_spill_replay::tests::live_spill_hour(
                &crate::tick_spill_replay::tests::test_spill_view()
            )
        ));
        write_records(&live, &[(b"market_depth,a=1 b=1i 1\n", 1)]);
        // Half a record: a write in flight.
        let header = encode_header(1, b"market_depth,a=2 b=2i 2\n").expect("h");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&live)
            .expect("open");
        f.write_all(&header).expect("w");
        f.write_all(b"market_depth,a=2").expect("w");
        drop(f);
        let (url, bodies, server) = spawn_recording_server().await;
        let out = replay_framed_spill_dir(
            &dir,
            &url,
            &client(),
            &crate::tick_spill_replay::tests::test_spill_view(),
        )
        .await;
        assert_eq!(
            bodies.lock().expect("lock").len(),
            1,
            "only the whole record is sent"
        );
        assert_eq!(out.files_failed, 0);
        assert!(
            !dir.join(QUARANTINE_DIR).exists(),
            "nothing set aside on the live file"
        );
        // The writer finishes the record; the next round sends exactly it.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&live)
            .expect("open");
        f.write_all(b" b=2i 2\n").expect("w");
        drop(f);
        let _ = replay_framed_spill_dir(
            &dir,
            &url,
            &client(),
            &crate::tick_spill_replay::tests::test_spill_view(),
        )
        .await;
        server.abort();
        let bodies = bodies.lock().expect("lock").clone();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[1], b"market_depth,a=2 b=2i 2\n".to_vec());
        forget_resume_offset(&live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_replay_framed_spill_dir_sets_aside_corrupt_bytes_and_resyncs() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("resync");
        let closed = dir.join("depth-dhan-1.dspl");
        write_records(&closed, &[(b"market_depth,a=1 b=1i 1\n", 1)]);
        let first_len = std::fs::metadata(&closed).expect("m").len();
        write_records(&closed, &[(b"market_depth,a=2 b=2i 2\n", 1)]);
        let second_end = std::fs::metadata(&closed).expect("m").len();
        write_records(&closed, &[(b"market_depth,a=3 b=3i 3\n", 1)]);
        // Damage the second record's payload.
        let mut bytes = std::fs::read(&closed).expect("read");
        bytes[(second_end - 3) as usize] ^= 0xFF;
        std::fs::write(&closed, &bytes).expect("write");
        // A later file so `closed` is not the live one.
        write_records(
            &dir.join("depth-dhan-2.dspl"),
            &[(b"market_depth,a=4 b=4i 4\n", 1)],
        );
        let (url, bodies, server) = spawn_recording_server().await;
        let out = replay_framed_spill_dir(
            &dir,
            &url,
            &client(),
            &crate::tick_spill_replay::tests::test_spill_view(),
        )
        .await;
        server.abort();
        let bodies = bodies.lock().expect("lock").clone();
        assert_eq!(
            bodies,
            vec![
                b"market_depth,a=1 b=1i 1\n".to_vec(),
                b"market_depth,a=3 b=3i 3\n".to_vec(),
                b"market_depth,a=4 b=4i 4\n".to_vec()
            ]
        );
        assert_eq!(out.files_failed, 0);
        let kept = std::fs::read(
            dir.join(QUARANTINE_DIR)
                .join(format!("depth-dhan-1.dspl{CORRUPT_BYTES_SUFFIX}")),
        )
        .expect("kept");
        assert_eq!(
            kept,
            bytes[first_len as usize..second_end as usize].to_vec(),
            "exactly the damaged record's bytes are kept"
        );
        forget_resume_offset(&dir.join("depth-dhan-2.dspl"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_a_torn_tail_on_a_closed_file_is_kept_in_quarantine() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("closed-torn");
        let closed = dir.join("depth-dhan-1.dspl");
        write_records(&closed, &[(b"market_depth,a=1 b=1i 1\n", 1)]);
        let header = encode_header(1, b"market_depth,a=2 b=2i 2\n").expect("h");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&closed)
            .expect("open");
        f.write_all(&header).expect("w");
        f.write_all(b"market_depth").expect("w");
        drop(f);
        write_records(
            &dir.join("depth-dhan-2.dspl"),
            &[(b"market_depth,a=3 b=3i 3\n", 1)],
        );
        let (url, _bodies, server) = spawn_recording_server().await;
        let view = crate::tick_spill_replay::tests::test_spill_view();
        let out = replay_framed_spill_dir(&dir, &url, &client(), &view).await;
        assert_eq!(out.files_failed, 0);
        let kept = std::fs::read(
            dir.join(QUARANTINE_DIR)
                .join(format!("depth-dhan-1.dspl{CORRUPT_BYTES_SUFFIX}")),
        )
        .expect("kept");
        assert_eq!(kept.len(), FRAME_HEADER_BYTES + b"market_depth".len());
        let _ = replay_framed_spill_dir(
            &dir,
            &url,
            &client(),
            &crate::tick_spill_replay::tests::confirmed_spill_view(&view),
        )
        .await;
        server.abort();
        assert_eq!(std::fs::metadata(&closed).expect("m").len(), 0);
        forget_resume_offset(&dir.join("depth-dhan-2.dspl"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_a_refused_v2_record_is_kept_whole_and_a_busy_one_stops_the_round() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("refused");
        let closed = dir.join("depth-dhan-1.dspl");
        let v2_poison: &[u8] = b"bin poison \n\x00";
        write_records(
            &closed,
            &[
                (v2_poison, 2),
                (b"market_depth,a=1 b=1i 1\n", 1),
                (b"busy\n", 1),
                (b"market_depth,a=2 b=2i 2\n", 1),
            ],
        );
        write_records(
            &dir.join("depth-dhan-2.dspl"),
            &[(b"market_depth,a=3 b=3i 3\n", 1)],
        );
        let (url, bodies, server) = spawn_recording_server().await;
        let out = replay_framed_spill_dir(
            &dir,
            &url,
            &client(),
            &crate::tick_spill_replay::tests::test_spill_view(),
        )
        .await;
        server.abort();
        assert_eq!(out.files_failed, 1, "the 503 stops the round");
        let bodies = bodies.lock().expect("lock").clone();
        assert_eq!(
            bodies.len(),
            3,
            "poison, the good record, then busy; nothing after"
        );
        let rejected = dir
            .join(QUARANTINE_DIR)
            .join(format!("depth-dhan-1.dspl{REJECTED_RECORDS_SUFFIX}"));
        let kept = read_all_records(&rejected);
        assert_eq!(kept, vec![(2, v2_poison.to_vec())], "kept framed and whole");
        assert!(
            std::fs::metadata(&closed).expect("m").len() > 0,
            "not truncated after a failure"
        );
        // Next round resumes at the busy record, not at the start.
        let start = resume_offset_for(&closed);
        assert!(start > 0);
        forget_resume_offset(&closed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_isolate_refused_lines_and_set_aside_rejected_lines_keep_a_refused_v1_line() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("v1-line");
        let closed = dir.join("depth-dhan-1.dspl");
        write_records(
            &closed,
            &[(
                b"market_depth,a=1 b=1i 1\nmarket_depth,poison\nmarket_depth,a=2 b=2i 2\n",
                1,
            )],
        );
        // PR DP-8: the live file carries the view's current hour.
        let live = dir.join(format!(
            "depth-dhan-{}.dspl",
            crate::tick_spill_replay::tests::live_spill_hour(
                &crate::tick_spill_replay::tests::test_spill_view()
            )
        ));
        write_records(&live, &[(b"market_depth,a=3 b=3i 3\n", 1)]);
        let (url, _bodies, server) = spawn_recording_server().await;
        let out = replay_framed_spill_dir(
            &dir,
            &url,
            &client(),
            &crate::tick_spill_replay::tests::test_spill_view(),
        )
        .await;
        server.abort();
        assert_eq!(out.files_failed, 0);
        assert_eq!(out.lines_set_aside, 1);
        let kept = std::fs::read(dir.join(QUARANTINE_DIR).join(format!(
            "depth-dhan-1.dspl{}",
            crate::tick_spill_replay::REJECTED_LINES_SUFFIX
        )))
        .expect("kept");
        assert_eq!(kept, b"market_depth,poison\n");
        // Audit DA-13b: the good lines were acknowledged during isolation,
        // so the drained file waits for those acks to be confirmed. Bite:
        // stamp only on `sent_bytes > 0` and the file is emptied here.
        assert_eq!(out.files_awaiting_confirm, 1);
        assert!(
            std::fs::metadata(&closed).expect("m").len() > 0,
            "acks won by line isolation are confirmed before the file is emptied"
        );
        forget_resume_offset(&closed);
        forget_resume_offset(&live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_concurrent_appends_never_interleave_records() {
        let dir = temp_dir("concurrent");
        let path = dir.join("depth-dhan-1.dspl");
        let mut threads = Vec::new();
        for t in 0..4_u8 {
            let p = path.clone();
            threads.push(std::thread::spawn(move || {
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&p)
                    .expect("open");
                let payload = vec![b'a' + t; 64 * 1024];
                for _ in 0..50 {
                    append_framed_records(&mut f, &payload, 2).expect("append");
                }
            }));
        }
        for t in threads {
            t.join().expect("join");
        }
        let records = read_all_records(&path);
        assert_eq!(records.len(), 200);
        assert!(records.iter().all(|(_, p)| p.iter().all(|b| *b == p[0])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_list_framed_spill_files_sees_the_framed_extension_and_the_text_replay_does_not() {
        let dir = temp_dir("ext");
        write_records(&dir.join("depth-dhan-1.dspl"), &[(b"x 1\n", 1)]);
        assert!(crate::tick_spill_replay::list_spill_files(&dir).is_empty());
        assert_eq!(list_framed_spill_files(&dir).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_find_next_record_skips_garbage_to_the_next_whole_record() {
        let dir = temp_dir("find-next");
        let path = dir.join("depth-dhan-1.dspl");
        let garbage = b"TVDS not a record at all";
        std::fs::write(&path, garbage).expect("garbage");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open");
        append_framed_records(&mut f, b"market_depth x=1 1\n", ILP_VERSION_1).expect("append");
        let file = File::open(&path).expect("reopen");
        let len = file.metadata().expect("meta").len();
        let mut scratch = Vec::new();
        assert_eq!(
            find_next_record(&file, 0, len, &mut scratch).expect("scan"),
            Some(garbage.len() as u64),
            "the false magic at offset 0 fails its CRC, so the scan lands on the real record"
        );
        let after = garbage.len() as u64 + 1;
        assert_eq!(
            find_next_record(&file, after, len, &mut scratch).expect("scan"),
            None,
            "nothing whole starts after the only record's first byte"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_crc32_ieee_of_matches_the_standard_check_value_across_chunks() {
        // The standard CRC-32/IEEE check value for "123456789".
        let whole = crate::ws_frame_spill::crc32_ieee_of(&[b"123456789"]);
        assert_eq!(whole, 0xCBF4_3926);
        let chunked = crate::ws_frame_spill::crc32_ieee_of(&[b"1234", b"", b"56789"]);
        assert_eq!(chunked, whole, "chunking must not change the checksum");
    }

    #[test]
    fn test_resume_offset_for_record_resume_offset_and_forget_resume_offset_round_trip() {
        let path = temp_dir("resume").join("depth-dhan-9.dspl");
        assert_eq!(resume_offset_for(&path), 0);
        record_resume_offset(&path, 42);
        record_resume_offset(&path, 10);
        assert_eq!(
            resume_offset_for(&path),
            42,
            "the offset never moves backwards"
        );
        forget_resume_offset(&path);
        assert_eq!(resume_offset_for(&path), 0);
    }

    /// Audit DA-13b review (depth twin), corrected 2026-10-13 (DA-13b review,
    /// round 2): a rewound re-send of a framed file keeps a line QuestDB
    /// refuses AGAIN, because the first pass's verdict may have come from a
    /// suspended table. A duplicate quarantine line is harmless; a dropped
    /// row is not.
    ///
    /// Bite: put back the `Isolated(_) if repeat` skip in `set_aside_refused`
    /// and round 2 keeps nothing.
    #[tokio::test]
    async fn test_regression_da13b_a_rewound_depth_file_keeps_a_refused_line_again() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("da13b-depth-rewind");
        let closed = dir.join("depth-dhan-1.dspl");
        write_records(
            &closed,
            &[(
                b"market_depth,a=1 b=1i 1\nmarket_depth,poison\nmarket_depth,a=2 b=2i 2\n",
                1,
            )],
        );
        write_records(
            &dir.join("depth-dhan-2.dspl"),
            &[(b"market_depth,a=3 b=3i 3\n", 1)],
        );
        let (url, _bodies, server) = spawn_recording_server().await;
        let view = crate::tick_spill_replay::tests::test_spill_view();
        let first = replay_framed_spill_dir(&dir, &url, &client(), &view).await;
        assert_eq!(first.lines_set_aside, 1);
        // An episode begins before the acks are confirmed: the file is sent
        // again from where those acks began.
        let mut after_episode = crate::tick_spill_replay::tests::confirmed_spill_view(&view);
        after_episode.suspect_episodes += 1;
        let second = replay_framed_spill_dir(&dir, &url, &client(), &after_episode).await;
        server.abort();
        assert!(second.bytes_replayed > 0, "the file is sent again");
        assert_eq!(
            second.lines_set_aside, 1,
            "the re-sent refusal is kept again"
        );
        let kept = std::fs::read(dir.join(QUARANTINE_DIR).join(format!(
            "depth-dhan-1.dspl{}",
            crate::tick_spill_replay::REJECTED_LINES_SUFFIX
        )))
        .expect("kept");
        assert_eq!(kept, b"market_depth,poison\nmarket_depth,poison\n");
        forget_resume_offset(&closed);
        forget_resume_offset(&dir.join("depth-dhan-2.dspl"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- DA-13b review, round 2 (2026-10-13): C1, C6, C7 on the depth twin ---

    fn rejected_of(dir: &Path, name: &str, suffix: &str) -> Vec<u8> {
        std::fs::read(dir.join(QUARANTINE_DIR).join(format!("{name}{suffix}"))).unwrap_or_default()
    }

    /// C1 (depth): every record got a 2xx on the first pass (from a
    /// suspended table); after the episode QuestDB refuses one line of a v1
    /// record and a whole v2 record. Both are the only copies of their rows
    /// and must be kept in quarantine, although they lie below
    /// `resend_through`.
    ///
    /// Bite: put back either `repeat` skip in `set_aside_refused` and round 2
    /// keeps nothing for that record.
    #[tokio::test]
    async fn test_regression_da13b_depth_repeat_refusal_is_set_aside() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("da13b-c1-depth");
        let closed = dir.join("depth-dhan-1.dspl");
        let flip_line: &[u8] = b"market_depth,flip=1 b=2i 2\n";
        let mut v1 = b"market_depth,a=1 b=1i 1\n".to_vec();
        v1.extend_from_slice(flip_line);
        let v2_flip: &[u8] = b"bin flip \n\x00";
        write_records(&closed, &[(&v1, 1), (v2_flip, 2)]);
        write_records(
            &dir.join("depth-dhan-2.dspl"),
            &[(b"market_depth,a=3 b=3i 3\n", 1)],
        );
        let refuse = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (url, server) =
            crate::tick_spill_replay::tests::spawn_flip_server(Arc::clone(&refuse)).await;
        let view = crate::tick_spill_replay::tests::test_spill_view();
        let first = replay_framed_spill_dir(&dir, &url, &client(), &view).await;
        assert_eq!(first.lines_set_aside, 0);
        assert_eq!(first.files_quarantined, 0);

        refuse.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut after_episode = crate::tick_spill_replay::tests::confirmed_spill_view(&view);
        after_episode.suspect_episodes += 1;
        let second = replay_framed_spill_dir(&dir, &url, &client(), &after_episode).await;
        server.abort();
        assert_eq!(second.lines_set_aside, 1, "the refused v1 line is kept");
        assert_eq!(
            rejected_of(
                &dir,
                "depth-dhan-1.dspl",
                crate::tick_spill_replay::REJECTED_LINES_SUFFIX
            ),
            flip_line
        );
        let kept_record = rejected_of(&dir, "depth-dhan-1.dspl", REJECTED_RECORDS_SUFFIX);
        assert_eq!(
            kept_record.len(),
            FRAME_HEADER_BYTES + v2_flip.len(),
            "the refused v2 record is kept whole"
        );
        forget_resume_offset(&closed);
        forget_resume_offset(&dir.join("depth-dhan-2.dspl"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A closed framed file holding only a torn record: nothing in it can
    /// ever reach QuestDB.
    fn write_torn_only(path: &Path) {
        let header = encode_header(1, b"market_depth,a=2 b=2i 2\n").expect("h"); // APPROVED: test
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open"); // APPROVED: test
        f.write_all(&header).expect("w"); // APPROVED: test
        f.write_all(b"market_depth").expect("w"); // APPROVED: test
    }

    /// C6 (depth): a round that only set a torn record aside sent nothing,
    /// so it is not counted (or logged) as a recovery.
    ///
    /// Bite: count `files_replayed` without `sent_bytes > 0` and it reads 1.
    #[tokio::test]
    async fn test_regression_da13b_depth_set_aside_only_round_is_not_a_recovery() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("da13b-c6-depth");
        let closed = dir.join("depth-dhan-1.dspl");
        write_torn_only(&closed);
        std::fs::write(dir.join("depth-dhan-2.dspl"), b"").expect("w"); // APPROVED: test
        // Nothing is POSTed: an address nobody listens on.
        let view = crate::tick_spill_replay::tests::test_spill_view();
        let out = replay_framed_spill_dir(&dir, "http://127.0.0.1:9/write", &client(), &view).await;
        assert_eq!(out.files_failed, 0);
        assert_eq!(out.bytes_replayed, 0);
        assert_eq!(out.files_replayed, 0, "nothing reached the database");
        forget_resume_offset(&closed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C7 (depth): a torn record set aside moves the PAGED rejected-lines
    /// counter, like any other row kept out of the database.
    ///
    /// Bite: drop the `REPLAY_LINES_REJECTED_COUNTER` increment beside the
    /// `torn_tail` set-aside and the count reads 0.
    #[test]
    fn test_regression_da13b_depth_torn_tail_is_paged() {
        let _streak_guard = lock_depth_streak_blocking();
        let dir = temp_dir("da13b-c7-depth");
        let closed = dir.join("depth-dhan-1.dspl");
        write_torn_only(&closed);
        std::fs::write(dir.join("depth-dhan-2.dspl"), b"").expect("w"); // APPROVED: test
        let rt = crate::tick_spill_replay::tests::counter_test_runtime();
        let rec =
            crate::tick_spill_replay::tests::OneCounterRecorder::new(REPLAY_LINES_REJECTED_COUNTER);
        let view = crate::tick_spill_replay::tests::test_spill_view();
        let client = client();
        let (out, paged) = rec.count_during(
            &rt,
            replay_framed_spill_dir(&dir, "http://127.0.0.1:9/write", &client, &view),
        );
        assert_eq!(out.files_failed, 0);
        assert_eq!(paged, 1, "the torn record is on the paged counter");
        forget_resume_offset(&closed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit K1: a whole framed record QuestDB refuses moves the PAGED
    /// rejected-lines counter, like the torn-region branch.
    ///
    /// Bite: drop the `REPLAY_LINES_REJECTED_COUNTER` increment in
    /// `set_aside_refused`'s whole-record arm and the count reads 0.
    #[test]
    fn test_regression_k1_a_whole_refused_depth_record_is_paged() {
        let _streak_guard = lock_depth_streak_blocking();
        let dir = temp_dir("k1-whole-record");
        let closed = dir.join("depth-dhan-1.dspl");
        let v2_poison: &[u8] = b"bin poison \n\x00";
        write_records(&closed, &[(v2_poison, 2)]);
        std::fs::write(dir.join("depth-dhan-2.dspl"), b"").expect("w"); // APPROVED: test
        let rt = crate::tick_spill_replay::tests::counter_test_runtime();
        let (url, _bodies, server) = rt.block_on(spawn_recording_server());
        let rec =
            crate::tick_spill_replay::tests::OneCounterRecorder::new(REPLAY_LINES_REJECTED_COUNTER);
        let view = crate::tick_spill_replay::tests::test_spill_view();
        let client = client();
        let (out, paged) =
            rec.count_during(&rt, replay_framed_spill_dir(&dir, &url, &client, &view));
        server.abort();
        assert_eq!(out.files_failed, 0);
        assert_eq!(out.files_quarantined, 1, "the record was set aside whole");
        assert_eq!(paged, 1, "the refused record is on the paged counter");
        forget_resume_offset(&closed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Live audit F2/F5/F6 (2026-10-29): the market-data floor ----------

    fn now_unix_nanos() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
    }

    #[test]
    fn test_framed_file_below_floor_needs_both_the_hour_and_the_mtime() {
        let dir = temp_dir("floor-judge");
        let path = dir.join("depth-dhan-1.dspl");
        write_records(&path, &[(b"market_depth,a=1 b=1i 1\n", 1)]);
        let meta = std::fs::metadata(&path).expect("meta"); // APPROVED: test
        let day = 86_400 * 1_000_000_000_i64;
        assert!(!framed_file_below_floor(&path, &meta, None), "no floor");
        assert!(
            framed_file_below_floor(&path, &meta, Some(now_unix_nanos() + day)),
            "hour 1 and an mtime of now are both before a floor a day ahead"
        );
        assert!(
            !framed_file_below_floor(&path, &meta, Some(now_unix_nanos() - day)),
            "written AFTER the floor (mtime): replayed"
        );
        let unnamed = dir.join("depth-dhan-x.dspl");
        write_records(&unnamed, &[(b"market_depth,a=1 b=1i 1\n", 1)]);
        let meta = std::fs::metadata(&unnamed).expect("meta"); // APPROVED: test
        assert!(
            !framed_file_below_floor(&unnamed, &meta, Some(now_unix_nanos() + day)),
            "no hour in the name: doubt replays"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A framed depth file written wholly before the floor is moved to
    /// quarantine whole and NOT posted.
    #[tokio::test]
    async fn test_regression_a_framed_file_below_the_floor_is_quarantined_not_posted() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("floor-replay");
        let old = dir.join("depth-dhan-1.dspl");
        write_records(&old, &[(b"market_depth,a=1 b=1i 1\n", 1)]);
        let (url, bodies, server) = spawn_recording_server().await;
        let mut view = crate::tick_spill_replay::tests::test_spill_view();
        view.market_data_floor_unix_nanos = Some(now_unix_nanos() + 86_400 * 1_000_000_000);
        let out = replay_framed_spill_dir(&dir, &url, &client(), &view).await;
        server.abort();
        assert!(
            bodies.lock().expect("lock").is_empty(),
            "nothing below the floor is posted"
        );
        assert_eq!(out.files_below_floor, 1);
        assert_eq!(out.files_failed, 0);
        assert!(!old.exists(), "moved out of the replay folder");
        assert!(
            dir.join(QUARANTINE_DIR).join("depth-dhan-1.dspl").exists(),
            "kept whole in quarantine"
        );
        // With no floor the same file is posted, as before.
        let again = dir.join("depth-dhan-2.dspl");
        write_records(&again, &[(b"market_depth,a=2 b=2i 2\n", 1)]);
        let (url, bodies, server) = spawn_recording_server().await;
        view.market_data_floor_unix_nanos = None;
        let out = replay_framed_spill_dir(&dir, &url, &client(), &view).await;
        server.abort();
        assert_eq!(
            bodies.lock().expect("lock").clone(),
            vec![b"market_depth,a=2 b=2i 2\n".to_vec()]
        );
        assert_eq!(out.files_below_floor, 0);
        forget_resume_offset(&again);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wave-33 Attacker 2 H3 / Reviewer 3 #4: 3 consecutive whole-record
    /// permanent refusals of the same HTTP status trip the persistent
    /// `DEPTH_FRAMED_QUARANTINE_STREAK`, failing round 1 AND stopping round 2
    /// before quarantining or advancing resume offset while 400 persists;
    /// recovery to 2xx resets the streak and drains all remaining records.
    #[tokio::test]
    async fn test_wave33_h3_quarantine_streak_trips_after_three_refused_records_and_recovers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("wave33-h3-streak");
        let f1 = dir.join("depth-dhan-1.dspl");
        let f2 = dir.join("depth-dhan-2.dspl");
        write_records(
            &f1,
            &[
                (b"bin-rec-1\x00", 2),
                (b"bin-rec-2\x00", 2),
                (b"bin-rec-3\x00", 2),
                (b"bin-rec-4\x00", 2),
                (b"bin-rec-5\x00", 2),
            ],
        );
        write_records(&f2, &[(b"bin-file-2\x00", 2)]);

        let status = Arc::new(std::sync::atomic::AtomicU16::new(400));
        let accepted = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
        let status_srv = Arc::clone(&status);
        let accepted_srv = Arc::clone(&accepted);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let st = status_srv.load(std::sync::atomic::Ordering::SeqCst);
                let acc = Arc::clone(&accepted_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let resp = if st == 204 {
                        if let Some(pos) = buf[..n].windows(4).position(|w| w == b"\r\n\r\n") {
                            acc.lock().expect("lock").push(buf[pos + 4..n].to_vec());
                        }
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: 10\r\nConnection: close\r\n\r\nbad schema"
                    };
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });
        let url = format!("http://{addr}/write");
        let view = crate::tick_spill_replay::tests::test_spill_view();

        let out1 = replay_framed_spill_dir(&dir, &url, &client(), &view).await;
        assert_eq!(
            out1.files_failed, 1,
            "H3: 3 consecutive whole-record 400s must trip QuarantineStreak and fail the round"
        );
        assert_eq!(out1.files_quarantined, 3);
        let resume_after_r1 = resume_offset_for(&f1);
        assert!(resume_after_r1 > 0);
        assert!(
            f1.exists(),
            "file 1 must remain on disk with records #4/#5 untouched"
        );
        assert!(
            f2.exists(),
            "file 2 must remain untouched after streak trip"
        );

        // Round 2 while QuestDB STILL returns 400: persistent streak must stop
        // immediately BEFORE quarantining record #4 or advancing resume offset!
        let out_still_400 = replay_framed_spill_dir(&dir, &url, &client(), &view).await;
        assert_eq!(out_still_400.files_failed, 1);
        assert_eq!(
            out_still_400.files_quarantined, 0,
            "R3 #4: tripped streak must persist across rounds and quarantine ZERO additional records"
        );
        assert_eq!(
            resume_offset_for(&f1),
            resume_after_r1,
            "R3 #4: stopped round must NOT advance resume offset past untouched record #4"
        );

        // Recover QuestDB to 204 -> remaining records (#4, #5 in f1 + record in f2)
        // must replay cleanly!
        status.store(204, std::sync::atomic::Ordering::SeqCst);
        let out2 = replay_framed_spill_dir(&dir, &url, &client(), &view).await;
        srv.abort();
        assert_eq!(out2.files_failed, 0);
        assert!(out2.bytes_replayed > 0);
        let got = accepted.lock().expect("lock").clone();
        assert!(
            got.iter().any(|b| b == b"bin-rec-4\x00"),
            "record #4 must replay after recovery: {got:?}"
        );
        assert!(
            got.iter().any(|b| b == b"bin-rec-5\x00"),
            "record #5 must replay after recovery: {got:?}"
        );
        assert!(
            got.iter().any(|b| b == b"bin-file-2\x00"),
            "file #2 must replay after recovery: {got:?}"
        );

        forget_resume_offset(&f1);
        forget_resume_offset(&f2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wave-33 Reviewer 3 #4: ILP v1 table-wide 400s MUST trip the cap-3
    /// stopper in round 1 both (a) from byte 0 (without falsely setting
    /// `accepted_in_file = true` on `WholeRecordQuarantined`) and (b) after an
    /// earlier accepted record in the same file (`LinesIsolated { accepted_any: false }`),
    /// persist across rounds without quarantining or advancing resume offset,
    /// and recover cleanly when QuestDB returns 204.
    #[tokio::test]
    async fn test_wave33_r3_ilp_v1_table_wide_400_trips_streak_and_persists_across_rounds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _streak_guard = lock_depth_streak().await;
        let fail_mode = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let accept_good_prefix = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accepted = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));

        let fail_srv = Arc::clone(&fail_mode);
        let good_srv = Arc::clone(&accept_good_prefix);
        let acc_srv = Arc::clone(&accepted);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let fail = Arc::clone(&fail_srv);
                let good = Arc::clone(&good_srv);
                let acc = Arc::clone(&acc_srv);
                tokio::spawn(async move {
                    let mut req: Vec<u8> = Vec::new();
                    let mut buf = vec![0_u8; 8192];
                    let mut body_start = None;
                    let mut content_len = 0_usize;
                    loop {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&buf[..n]);
                        if body_start.is_none()
                            && let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            body_start = Some(i + 4);
                            let head = String::from_utf8_lossy(&req[..i]).to_ascii_lowercase();
                            content_len = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse().ok())
                                .unwrap_or(0);
                        }
                        if let Some(start) = body_start
                            && req.len() >= start + content_len
                        {
                            break;
                        }
                    }
                    let body = req[body_start.unwrap_or(req.len()).min(req.len())..].to_vec();
                    let allow_good = good.load(std::sync::atomic::Ordering::SeqCst)
                        && body.windows(b"good=0".len()).any(|w| w == b"good=0");
                    let resp = if !fail.load(std::sync::atomic::Ordering::SeqCst) || allow_good {
                        acc.lock().expect("lock").push(body);
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: 10\r\nConnection: close\r\n\r\nbad schema"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let url = format!("http://{addr}/write");
        let view = crate::tick_spill_replay::tests::test_spill_view();

        // Case A: ILP v1 table-wide 400 from offset 0 (no prior accepted record).
        let dir_a = temp_dir("wave33-r3-v1-from-zero");
        let fa = dir_a.join("depth-dhan-1.dspl");
        let r4_a: &[u8] = b"market_depth,a=6 b=6i 6\n";
        let r5_a: &[u8] = b"market_depth,a=7 b=7i 7\n";
        write_records(
            &fa,
            &[
                (b"market_depth,a=1 b=1i 1\nmarket_depth,a=2 b=2i 2\n", 1),
                (b"market_depth,a=3 b=3i 3\n", 1),
                (b"market_depth,a=4 b=4i 4\nmarket_depth,a=5 b=5i 5\n", 1),
                (r4_a, 1),
                (r5_a, 1),
            ],
        );

        let out_a1 = replay_framed_spill_dir(&dir_a, &url, &client(), &view).await;
        assert_eq!(out_a1.files_failed, 1);
        assert_eq!(
            out_a1.files_quarantined, 3,
            "R3 #4: ILP v1 table-wide 400 from offset 0 must trip cap-3 whole-record quarantine"
        );
        assert_eq!(out_a1.lines_set_aside, 0);
        let resume_a = resume_offset_for(&fa);
        assert!(resume_a > 0);

        let out_a2 = replay_framed_spill_dir(&dir_a, &url, &client(), &view).await;
        assert_eq!(out_a2.files_failed, 1);
        assert_eq!(out_a2.files_quarantined, 0);
        assert_eq!(out_a2.lines_set_aside, 0);
        assert_eq!(resume_offset_for(&fa), resume_a);

        fail_mode.store(false, std::sync::atomic::Ordering::SeqCst);
        let out_a3 = replay_framed_spill_dir(&dir_a, &url, &client(), &view).await;
        assert_eq!(out_a3.files_failed, 0);
        {
            let got = accepted.lock().expect("lock").clone();
            assert!(got.iter().any(|b| b.as_slice() == r4_a));
            assert!(got.iter().any(|b| b.as_slice() == r5_a));
        }
        forget_resume_offset(&fa);
        let _ = std::fs::remove_dir_all(&dir_a);

        // Case B: 1 accepted ILP v1 record sets `accepted_in_file = true`, then
        // table-wide 400 hits (`LinesIsolated { accepted_any: false }`) -> MUST
        // STILL trip cap-3 stopper in round 1 and persist across round 2!
        reset_depth_framed_quarantine_streak_for_test();
        accepted.lock().expect("lock").clear();
        fail_mode.store(true, std::sync::atomic::Ordering::SeqCst);
        accept_good_prefix.store(true, std::sync::atomic::Ordering::SeqCst);

        let dir_b = temp_dir("wave33-r3-v1-after-accepted");
        let fb = dir_b.join("depth-dhan-1.dspl");
        let r4_b: &[u8] = b"market_depth,a=5 b=5i 6\n";
        let r5_b: &[u8] = b"market_depth,a=6 b=6i 7\n";
        write_records(
            &fb,
            &[
                (b"market_depth,good=0 b=0i 1\n", 1),
                (b"market_depth,a=1 b=1i 2\n", 1),
                (b"market_depth,a=2 b=2i 3\nmarket_depth,a=3 b=3i 4\n", 1),
                (b"market_depth,a=4 b=4i 5\n", 1),
                (r4_b, 1),
                (r5_b, 1),
            ],
        );

        let out_b1 = replay_framed_spill_dir(&dir_b, &url, &client(), &view).await;
        assert_eq!(
            out_b1.files_failed, 1,
            "R3 #4: 3 consecutive LinesIsolated{{accepted_any: false}} must trip cap-3 in round 1"
        );
        assert_eq!(out_b1.lines_set_aside, 4);
        let resume_b = resume_offset_for(&fb);
        assert!(resume_b > 0);

        let out_b2 = replay_framed_spill_dir(&dir_b, &url, &client(), &view).await;
        assert_eq!(out_b2.files_failed, 1);
        assert_eq!(out_b2.lines_set_aside, 0);
        assert_eq!(out_b2.files_quarantined, 0);
        assert_eq!(resume_offset_for(&fb), resume_b);

        fail_mode.store(false, std::sync::atomic::Ordering::SeqCst);
        let out_b3 = replay_framed_spill_dir(&dir_b, &url, &client(), &view).await;
        srv.abort();
        assert_eq!(out_b3.files_failed, 0);
        let got_b = accepted.lock().expect("lock").clone();
        assert!(got_b.iter().any(|b| b.as_slice() == r4_b));
        assert!(got_b.iter().any(|b| b.as_slice() == r5_b));

        forget_resume_offset(&fb);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[tokio::test]
    async fn test_hold_has_begun_and_suspect_stop_framed_replay_mid_file() {
        let _streak_guard = lock_depth_streak().await;
        let dir = temp_dir("w44-c3-hold-suspect");
        let f = dir.join("depth-dhan-1.dspl");
        write_records(
            &f,
            &[
                (b"market_depth,a=1 b=1i 1\n", 1),
                (b"market_depth,a=2 b=2i 2\n", 1),
            ],
        );
        let (url, posts, srv) = spawn_recording_server().await;
        let quiesce = crate::archive_quiesce::ArchiveQuiesce::new();

        // 1. hold_began returning true stops BEFORE the first POST (0 posts, files_failed == 0).
        let view = crate::tick_spill_replay::tests::test_spill_view();
        let out_held = replay_framed_spill_dir_quiesced(
            &dir,
            &url,
            &client(),
            &view,
            &quiesce,
            std::time::Duration::from_secs(1),
            || true,
        )
        .await;
        assert_eq!(out_held.files_failed, 0);
        assert_eq!(out_held.bytes_replayed, 0);
        assert!(
            posts.lock().expect("lock").is_empty(),
            "hold_began must stop framed replay before POST"
        );

        // 2. Suspect sink view stops before POST and increments files_held_sink_suspect.
        let suspect_view = SpillSinkView {
            suspect: true,
            ..view
        };
        let out_suspect = replay_framed_spill_dir_quiesced(
            &dir,
            &url,
            &client(),
            &suspect_view,
            &quiesce,
            std::time::Duration::from_secs(1),
            || false,
        )
        .await;
        assert_eq!(out_suspect.files_held_sink_suspect, 1);
        assert_eq!(out_suspect.files_failed, 0);
        assert!(posts.lock().expect("lock").is_empty());

        // 3. Direct smoke check of hold_has_begun with ReplayHold::Never returns false.
        assert!(!hold_has_begun(
            crate::tick_spill_replay::ReplayHold::Never,
            &dir,
            &view
        ));

        srv.abort();
        forget_resume_offset(&f);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave45_quarantine_open_rollback_and_set_aside_region_error() {
        let base = std::env::temp_dir().join(format!(
            "tv-w45-depth-q-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.as_path();
        let quarantine = dir.join(QUARANTINE_DIR);
        std::fs::create_dir_all(&quarantine).expect("mkdir quarantine");

        // 1. open_quarantine_append_file rejects FIFO non-blockingly via O_NONBLOCK + is_file().
        #[cfg(unix)]
        {
            let fifo = quarantine.join("fifo.rejected-records");
            rustix::fs::mknodat(
                rustix::fs::CWD,
                &fifo,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
                0,
            )
            .expect("create fifo");
            assert!(
                open_quarantine_append_file(&fifo).is_err(),
                "FIFO quarantine target must be rejected"
            );
        }

        // 2. rollback_quarantine_append truncates and unlinks newly-created empty targets,
        //    and truncates back to pre_len while keeping existing non-empty targets.
        let new_target = quarantine.join("new_rollback.rejected-records");
        let (mut f_new, pre_new, created_new) =
            open_quarantine_append_file(&new_target).expect("open new");
        assert!(created_new);
        assert_eq!(pre_new, 0);
        f_new.write_all(b"partial-write").expect("write");
        rollback_quarantine_append(f_new, &new_target, &quarantine, pre_new, created_new);
        assert!(
            !new_target.exists(),
            "rollback must unlink newly created zero-pre_len file"
        );

        let existing = quarantine.join("existing_rollback.rejected-records");
        std::fs::write(&existing, b"keep-me").expect("seed");
        let (mut f_ex, pre_ex, created_ex) =
            open_quarantine_append_file(&existing).expect("open existing");
        assert!(!created_ex);
        assert_eq!(pre_ex, 7);
        f_ex.write_all(b"corrupt-tail").expect("write");
        rollback_quarantine_append(f_ex, &existing, &quarantine, pre_ex, created_ex);
        assert_eq!(
            std::fs::read(&existing).expect("read"),
            b"keep-me",
            "rollback must truncate existing file back to pre_len"
        );

        // 3. set_aside_region rolls back cleanly when `to` exceeds source file length.
        let src_path = dir.join("depth-dhan-2026122710.ilp");
        std::fs::write(&src_path, b"tiny").expect("write src");
        let src_file = std::fs::File::open(&src_path).expect("open src");
        let err = set_aside_region(dir, &src_path, &src_file, 0, 1024);
        assert!(
            err.is_err(),
            "past-EOF read_exact_at must fail and roll back"
        );
        let expected_q =
            quarantine.join(format!("depth-dhan-2026122710.ilp{CORRUPT_BYTES_SUFFIX}"));
        assert!(
            !expected_q.exists(),
            "failed set_aside_region must not leave an empty corrupt-bytes file"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
