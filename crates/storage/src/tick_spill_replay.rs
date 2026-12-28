//! Automatic drain for the live-tick spill tier.
//!
//! # Why this exists
//!
//! `tick_persistence` rescues a failed ILP flush by writing the buffer to
//! `data/spill/ticks/ticks-{feed}-{hour}.ilp` instead of discarding it. That
//! converts a permanent in-memory loss into a replayable file — and then
//! stops, because the documented recovery is a `curl` a human has to run. A
//! rescue whose recovery step needs a person fails the standing
//! no-manual-intervention rule, and it fails it SILENTLY: the file sits on
//! disk looking exactly like success.
//!
//! This is a reinstatement, not an invention. A `tick_spill_drain` module
//! existed and was deleted in the 2026-07-17 stage-2 sweep along with the rest
//! of the dead Dhan tick chain (recorded in `lib.rs`). The rescue came back;
//! its drain did not.
//!
//! # Why the file IS the recovery
//!
//! `Buffer::as_bytes()` is InfluxDB line protocol — byte-for-byte the body
//! QuestDB's `/write` endpoint accepts. So there is no bespoke archive format
//! and no parser to keep in sync: replay is POSTing the bytes back.
//!
//! # Why replay is safe to repeat
//!
//! The `ticks` DEDUP key carries `capture_seq`, so a row written twice
//! produces identical keys and the second write UPSERTs onto the first. That
//! is what makes crash-safety free here: a crash between a successful POST and
//! the truncate simply re-POSTs next round. There is no offset file and no
//! bookkeeping state that can drift out of sync with the data.
//!
//! # Why success TRUNCATES rather than deletes
//!
//! `seal_spill::prune_spill_files` distinguishes an aged-out EMPTY file from
//! an aged-out file that still HELD records, and pages AGGREGATOR-DROP-01
//! (`source = "spill_retention"`; until audit PR40b it logged the
//! unregistered `SPILL-RETENTION-01`, which paged nobody) on
//! the latter with "the replay path has been broken for longer than the
//! retention window". A drained file must therefore end up empty, not absent,
//! or that distinction silently stops working.

use std::path::{Path, PathBuf};

use crate::archive_quiesce::{ArchiveQuiesce, QuiesceWriter, WRITER_QUIESCE_WAIT};
use reqwest::Client;
use tickvault_common::error_code::ErrorCode;
use tickvault_trading::candles::multi_tf_aggregator::{
    MAX_PLAUSIBLE_EXCHANGE_TS_SECS, MIN_PLAUSIBLE_EXCHANGE_TS_SECS,
};
use tracing::{error, info, warn};

mod refusal_streak;

/// Nanoseconds in one second. Local because `session_window`'s copy is private
/// and this is the only arithmetic in this module that needs it.
const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// Maximum bytes per `/write` POST.
///
/// A spill file may reach `tick_persistence::tick_spill_max_bytes()` (a fraction
/// of the volume; at least 512 MiB),
/// and posting that as one body is precisely the write pressure that caused
/// the spill in the first place. 8 MiB is large enough that a normal rescue is
/// one or two requests and small enough that a full-cap file is paced across
/// many.
pub const REPLAY_MAX_CHUNK_BYTES: usize = 8 * 1024 * 1024;

/// Bytes of one spill file held in RAM at a time while it is streamed out.
///
/// # Why this exists
///
/// Until 2026-09-03 this module did `std::fs::read(&path)` — it materialised
/// the WHOLE file before chunking it. That is fine for the half-gigabyte the
/// old doc comment assumed, and catastrophic for what the tier actually
/// permits: `spill_failed_ilp` appends to ONE file per feed per clock-hour,
/// and the size rail is a SOFT ceiling on the DIRECTORY which
/// `SpillCeilingVerdict::OverCeilingWithRoom` deliberately allows growth past
/// whenever free space is above the database reserve. There is no per-FILE cap
/// anywhere.
///
/// MEASURED ON PRODUCTION 2026-09-03: a 21 GB depth spill file put process RSS
/// at 20,964,align_bytes -- 20.96 GiB. `MemoryHigh` then throttled the process
/// so hard it could not deliver its 30-second systemd watchdog ping inside
/// `WatchdogSec=60` (raised to 150 the same day), and systemd SIGABRTed a
/// process that was alive and
/// working, every ~9 minutes. Moving that one file out of the drain's path
/// dropped RSS to 0.95 GiB and the kill loop stopped. 22x, from one `read`.
///
/// # Why 32 MiB
///
/// Four times `REPLAY_MAX_CHUNK_BYTES`, so one fill still yields four
/// full-size POSTs and the 8 MiB pacing is untouched: this changes how much is
/// READ, never how much is SENT. A `market_depth` line is ~180 bytes, so this
/// holds ~186,000 of them. Against the app's measured 0.29-1.54 GiB session
/// working set it is noise; against 21 GB it is the whole fix.
pub const REPLAY_STREAM_BUFFER_BYTES: usize = 4 * REPLAY_MAX_CHUNK_BYTES;

const _: () = assert!(
    REPLAY_STREAM_BUFFER_BYTES >= REPLAY_MAX_CHUNK_BYTES,
    "the read buffer must hold at least one full POST body, or `ilp_chunk_ranges` \
     can never emit a full-size chunk and the pacing quietly becomes something else"
);

/// Extension of a replayable spill file. Anything else in the directory is
/// ignored rather than guessed at.
pub const SPILL_FILE_EXTENSION: &str = "ilp";

/// What one replay round did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SpillReplayOutcome {
    /// Files whose rows QuestDB accepted this round. A closed file is emptied
    /// only once those acknowledgements are confirmed (audit DA-13b), so it
    /// may still hold its bytes; see `files_awaiting_confirm`. A file whose
    /// round only set bytes aside or refused them as out of window sent
    /// nothing and is not counted (2026-10-13 (DA-13b review)).
    pub files_replayed: usize,
    /// Files whose replay failed; left intact for the next round.
    pub files_failed: usize,
    /// Files already empty — left alone for the age-based pruner.
    pub files_skipped_empty: usize,
    /// Files permanently refused and moved aside so the queue keeps moving.
    pub files_quarantined: usize,
    /// Bytes QuestDB accepted this round.
    pub bytes_replayed: u64,
    /// Single lines QuestDB refused inside an otherwise accepted chunk, kept
    /// in `quarantine/<file>.rejected-lines` (PR17).
    pub lines_set_aside: u64,
    /// Closed files fully drained but kept, because their acknowledgements
    /// are not yet confirmed (audit DA-13b: suspect sink, fewer than two
    /// clean probes since, or inside the durability lag).
    pub files_awaiting_confirm: usize,
    /// Spill lines older than the market-data floor, kept in
    /// `quarantine/<file>.below-floor-lines` and never posted (live audit
    /// F2/F5/F6, 2026-10-29).
    pub lines_below_floor: u64,
    /// Framed depth files older than the market-data floor, moved whole to
    /// `quarantine/` and never posted.
    pub files_below_floor: usize,
    /// Files HELD (kept as they are, nothing posted from the held point)
    /// because they hold a row for a table this process has not yet ensured
    /// (2026-11-07, `ilp_table_gate`).
    pub files_held_table_not_ensured: usize,
    /// B1 review 4: lines of a table not yet ensured moved out of a tick
    /// rescue file into that table's own held file, so the file's tick rows
    /// could be posted.
    pub lines_moved_to_held_file: u64,
    /// Files left as they are because the partition archiver held the old-hour
    /// writers out for longer than the bounded wait (PR AA, owner Quote 51).
    /// The round ended there; the file is offered again next round.
    pub files_held_archive_quiesce: usize,
    /// Files kept in place because QuestDB is refusing their table
    /// (2026-12-24, `refusal_streak`): neither set aside nor failed.
    pub files_kept_refused: usize,
    /// The file a round stopped in because its in-session hold began while it
    /// ran (2026-12-24). What the round finished is kept; the rest waits.
    pub files_held_in_session: usize,
    /// The file a round stopped in because QuestDB's WAL sink turned suspect
    /// while it ran (DA-13b). What the round finished is kept; the rest waits.
    pub files_held_sink_suspect: usize,
}

impl SpillReplayOutcome {
    /// Adds another round's counts to this one (the depth directory drains
    /// its `.ilp` and its framed `.dspl` files in one round).
    pub fn absorb(&mut self, other: Self) {
        self.files_replayed = self.files_replayed.saturating_add(other.files_replayed);
        self.files_failed = self.files_failed.saturating_add(other.files_failed);
        self.files_skipped_empty = self
            .files_skipped_empty
            .saturating_add(other.files_skipped_empty);
        self.files_quarantined = self
            .files_quarantined
            .saturating_add(other.files_quarantined);
        self.bytes_replayed = self.bytes_replayed.saturating_add(other.bytes_replayed);
        self.lines_set_aside = self.lines_set_aside.saturating_add(other.lines_set_aside);
        self.files_awaiting_confirm = self
            .files_awaiting_confirm
            .saturating_add(other.files_awaiting_confirm);
        self.lines_below_floor = self
            .lines_below_floor
            .saturating_add(other.lines_below_floor);
        self.files_below_floor = self
            .files_below_floor
            .saturating_add(other.files_below_floor);
        self.files_held_table_not_ensured = self
            .files_held_table_not_ensured
            .saturating_add(other.files_held_table_not_ensured);
        self.lines_moved_to_held_file = self
            .lines_moved_to_held_file
            .saturating_add(other.lines_moved_to_held_file);
        self.files_held_archive_quiesce = self
            .files_held_archive_quiesce
            .saturating_add(other.files_held_archive_quiesce);
        self.files_kept_refused = self
            .files_kept_refused
            .saturating_add(other.files_kept_refused);
        self.files_held_in_session = self
            .files_held_in_session
            .saturating_add(other.files_held_in_session);
        self.files_held_sink_suspect = self
            .files_held_sink_suspect
            .saturating_add(other.files_held_sink_suspect);
    }
}

/// Splits an ILP payload into line-aligned byte ranges, each at most
/// `max_chunk` bytes.
///
/// # Why line alignment is not a nicety
///
/// Line protocol is newline-delimited. A chunk boundary landing mid-line would
/// hand QuestDB half a row and then start the next body with the other half —
/// corrupting two rows rather than splitting one. So the split point is always
/// the last newline at or before the cap.
///
/// # The one case that cannot obey the cap
///
/// A single line longer than `max_chunk` is emitted WHOLE, as an oversized
/// chunk. The alternatives are to split it (corrupt a row) or drop it (the
/// silent loss this whole tier exists to end), and an oversized POST is the
/// only one of the three that keeps the data intact.
///
/// # Guarantee
///
/// The returned ranges are contiguous, non-overlapping, and cover the entire
/// input — so concatenating them reproduces the payload exactly. Pinned by
/// `chunks_concatenate_back_to_the_exact_payload`.
#[must_use]
pub fn ilp_chunk_ranges(payload: &[u8], max_chunk: usize) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    if payload.is_empty() || max_chunk == 0 {
        return ranges;
    }
    let mut start = 0usize;
    while start < payload.len() {
        let remaining = payload.len() - start;
        if remaining <= max_chunk {
            ranges.push(start..payload.len());
            break;
        }
        // Wave-25: split only on unescaped row-ending newlines (`is_row_end`),
        // never on an escaped `\\\n` inside an ILP string field (multiline SEBI
        // audit rows > 8 MiB would otherwise slice one valid row into two 400s).
        // O(1) EXEMPT: begin: cold replay chunk boundary scan over one chunk window
        let end = match (start..start + max_chunk)
            .rev()
            .find(|&i| is_row_end(payload, i))
        {
            // +1 keeps the newline with the line it terminates.
            Some(nl) => nl + 1,
            // No row end inside the whole window: one row is longer than the
            // cap. Emit it whole rather than corrupt or drop it.
            None => match (start..payload.len()).find(|&i| is_row_end(payload, i)) {
                Some(nl) => nl + 1,
                None => payload.len(),
            },
        };
        // O(1) EXEMPT: end
        ranges.push(start..end);
        start = end;
    }
    ranges
}

/// Lists replayable spill files, oldest first.
///
/// Ordering is by filename, which encodes the hour (`ticks-{feed}-{hour}.ilp`),
/// so the oldest backlog drains first. A missing directory is not an error: a
/// box that never spilled has never created one.
#[must_use]
pub fn list_spill_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
                && p.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case(SPILL_FILE_EXTENSION))
        })
        .collect();
    files.sort_by(|a, b| {
        let a_held = a
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.starts_with("held-"));
        let b_held = b
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.starts_with("held-"));
        a_held.cmp(&b_held).then_with(|| a.cmp(b))
    });
    files
}

/// Builds the QuestDB HTTP `/write` URL.
///
/// Kept as a named function rather than an inline `format!` so the one place
/// that decides this is greppable — a replay pointed at the wrong endpoint
/// would fail every round while looking like a QuestDB outage.
#[must_use]
pub fn write_url(host: &str, http_port: u16) -> String {
    format!("http://{host}:{http_port}/write")
}

/// Directory (under the spill dir) where permanently-refused files are set
/// aside so the rest of the backlog can drain.
pub const QUARANTINE_DIR: &str = "quarantine";

/// Counter for files moved aside because QuestDB will never accept them.
pub const REPLAY_QUARANTINED_COUNTER: &str = "tv_tick_spill_replay_quarantined_total";

/// Is this HTTP status a PERMANENT refusal — one that retrying cannot fix?
///
/// The distinction is the whole point. A 5xx or a timeout means QuestDB is
/// struggling, and the existing "stop the round" behaviour is right: pushing
/// a backlog at a struggling server is how a bounded tick loss becomes an
/// unbounded outage. A 4xx means the PAYLOAD is wrong, and no number of
/// rounds will change a malformed byte — so the same behaviour that protects
/// the server in the first case strands every file behind the bad one in the
/// second. That is what happened on 2026-08-25: one torn line in a 401 KB
/// file kept a 512 MB file holding 1,662,318 intact ticks from ever being
/// attempted, for hours.
///
/// Only 400 (bad request), 413 (payload too large) and 422 (unprocessable)
/// describe the PAYLOAD (audit K1, 2026-10-26). Every other 4xx describes the
/// request or the server's state, not the bytes: 401/403 (auth on the HTTP
/// endpoint), 404 (wrong path or a proxy in the way), 408 (timeout), 429
/// (rate limit). Before K1 every 4xx except 408/429 quarantined the file, so a
/// misconfigured endpoint answering 401 or 404 set the whole backlog aside
/// one file at a time. Those now take the retry path like a 5xx: the file
/// stays waiting and the round stops.
#[must_use]
pub fn is_permanent_refusal(status: u16) -> bool {
    matches!(status, 400 | 413 | 422)
}

/// Files quarantined IN A ROW with the same HTTP status after which a replay
/// round stops (audit K1). One poison file is a torn write; three in a row
/// refused the same way is the server refusing everything (schema drift, a
/// table QuestDB will no longer accept), and carrying on would set the whole
/// backlog aside in one round. Stopping keeps the rest waiting for a fix.
pub const REPLAY_QUARANTINE_STREAK_STOP: u32 = 3;

/// Tracks consecutive whole-file quarantines that carried the same HTTP status
/// (audit K1). O(1), no allocation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct QuarantineStreak {
    status: Option<u16>,
    count: u32,
}

impl QuarantineStreak {
    /// Records one file quarantined for `status`. Returns `true` when the
    /// streak reached [`REPLAY_QUARANTINE_STREAK_STOP`] and the round must
    /// stop.
    #[must_use]
    pub fn record(&mut self, status: u16) -> bool {
        if self.status == Some(status) {
            self.count = self.count.saturating_add(1);
        } else {
            self.status = Some(status);
            self.count = 1;
        }
        self.count >= REPLAY_QUARANTINE_STREAK_STOP
    }

    /// Ends the streak: QuestDB took rows again.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Files in the current streak.
    #[must_use]
    pub fn count(&self) -> u32 {
        self.count
    }

    /// True iff the streak already reached [`REPLAY_QUARANTINE_STREAK_STOP`]
    /// on the same HTTP `status` (status-aware parity with `audit_spill`).
    #[must_use]
    pub fn stopped_for(&self, status: u16) -> bool {
        self.count >= REPLAY_QUARANTINE_STREAK_STOP && self.status == Some(status)
    }
}

/// Process-wide consecutive refusal streak for `held-cas_snapshots-*.ilp` so a
/// persistent CAS schema refusal stops at 3 files total across rounds (reset on
/// any clean `held-cas_snapshots` replay) without starving sibling spill files.
static CAS_HELD_QUARANTINE_STREAK: std::sync::Mutex<QuarantineStreak> =
    std::sync::Mutex::new(QuarantineStreak {
        status: None,
        count: 0,
    });

fn record_cas_held_quarantine_streak(status: u16) -> (bool, u32) {
    let mut guard = CAS_HELD_QUARANTINE_STREAK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tripped = guard.record(status);
    (tripped, guard.count())
}

fn reset_cas_held_quarantine_streak() {
    let prev = {
        let mut guard = CAS_HELD_QUARANTINE_STREAK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = *guard;
        guard.reset();
        prev
    };
    if prev.count() >= REPLAY_QUARANTINE_STREAK_STOP
        && let Ok(mut m) = ack_stamps().lock()
    {
        for (path, state) in m.iter_mut() {
            let is_held_cas = path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("held-cas_snapshots-"));
            if !is_held_cas {
                continue;
            }
            if let Some(pq) = state.pending_quarantine
                && let DeferredQuarantineReason::Refused { status } = pq.reason
                && prev.stopped_for(status)
            {
                state.uncredited_landed_bytes = state
                    .uncredited_landed_bytes
                    .saturating_add(pq.landed_this_round);
                state.pending_quarantine = None;
            }
        }
    }
}

fn cas_held_quarantine_streak_stopped_for(status: u16) -> bool {
    CAS_HELD_QUARANTINE_STREAK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .stopped_for(status)
}

/// Opens a spill file read-only with `O_NOFOLLOW | O_NONBLOCK` and verifies it
/// is a regular file so symlinks, FIFOs, and directories are rejected without
/// following links or blocking the replay worker.
fn open_regular_spill_for_read(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "refusing to replay non-regular spill file: {}",
                path.display()
            ),
        ));
    }
    Ok(file)
}

/// Moves a permanently-refused spill file into the quarantine directory.
///
/// Returns the new path on success. QUARANTINE, NEVER DELETE: the file's
/// surviving lines are usually recoverable by hand — on 2026-08-25, 1,292 of
/// 1,293 were — and a rescue tier that destroys what it cannot parse is worse
/// than the loss it exists to prevent.
///
/// A failure to MOVE the file is itself reported and leaves the file where it
/// is; the caller then treats it as a transient failure, because a file that
/// could not be set aside would otherwise be silently skipped and the queue
/// would appear to drain while it did not.
///
/// NEVER OVERWRITES (2026-10-02): spill files are named per feed and hour, so
/// the same name recurs; a plain `rename` onto an already-quarantined file of
/// that name destroyed it. The target is now chosen atomically via
/// `RENAME_NOREPLACE` across `<name>`, `<name>.1`, `<name>.2`, …, and both
/// `quarantine/` and the source directory are fsynced after the rename.
pub(crate) fn quarantine_spill_file(
    dir: &Path,
    path: &Path,
) -> std::io::Result<std::path::PathBuf> {
    let quarantine = dir.join(QUARANTINE_DIR);
    std::fs::create_dir_all(&quarantine)?;
    let name = path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("unnamed.ilp")); // APPROVED: infallible fallback, no panic on a pathological path
    let target = rename_to_free_quarantine_path(&quarantine, path, name)?;
    // The name recurs (one file per feed and hour), so an offset left behind
    // would make the NEXT file of this name start part-way in and skip its
    // first bytes, or read as already drained while it is shorter than the
    // stale offset. Forget the offset and invalidate the depth held-bytes cache
    // immediately after the rename succeeds so a directory-fsync error can
    // never leave a stale resume offset behind for the recurring filename.
    forget_resume_offset(path);
    if is_depth_spill_dir(dir) {
        crate::depth_persistence::invalidate_depth_spill_held_cache(dir);
    }
    crate::seal_spill::sync_directory(&quarantine)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        crate::seal_spill::sync_directory(parent)?;
    }
    Ok(target)
}

/// Most numbered alternatives tried before quarantining gives up (the file
/// then stays where it is and the round treats it as a transient failure).
const QUARANTINE_NAME_ATTEMPTS: u32 = 10_000;

/// Checks whether `candidate` is genuinely absent (`ErrorKind::NotFound`).
/// Any other error (`PermissionDenied`, `NotADirectory`, I/O error) fails closed.
fn quarantine_slot_is_free(candidate: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(candidate) {
        Ok(_) => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err),
    }
}

/// Atomically renames `src` into `quarantine` under the first unoccupied slot
/// (`name`, then `name.1` .. `name.9999`) using `RENAME_NOREPLACE`, failing
/// closed on any non-`NotFound` probe error or non-`AlreadyExists` rename error.
fn rename_to_free_quarantine_path(
    quarantine: &Path,
    src: &Path,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::path::PathBuf> {
    let base = quarantine.join(name);
    if quarantine_slot_is_free(&base)? {
        match crate::seal_spill::rename_noreplace(src, &base) {
            Ok(()) => return Ok(base),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    let stem = name.to_string_lossy();
    // O(1) EXEMPT: begin — cold quarantine path, bounded by QUARANTINE_NAME_ATTEMPTS
    for n in 1..QUARANTINE_NAME_ATTEMPTS {
        let candidate = quarantine.join(format!("{stem}.{n}"));
        if !quarantine_slot_is_free(&candidate)? {
            continue;
        }
        match crate::seal_spill::rename_noreplace(src, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    // O(1) EXEMPT: end
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free quarantine name left for this spill file",
    ))
}

mod hold_window;

pub use hold_window::{
    DEPTH_REPLAY_HOLD_END_SECS_OF_DAY_IST, DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST,
    DEPTH_REPLAY_MUHURAT_LEAD_SECS, ReplayHold, TICK_REPLAY_HOLD_END_SECS_OF_DAY_IST,
    TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST, TICK_REPLAY_IN_SESSION_FREE_FLOOR_BYTES,
    depth_replay_held_at, depth_replay_held_at_unix, depth_replay_held_on, replay_held,
    tick_replay_held_at, tick_replay_window_at, tick_replay_window_on,
};
use hold_window::{replay_held_at_unix, tick_replay_window_at_unix};

/// Whether `dir` is the depth spill directory (as opposed to the tick one).
#[must_use]
pub fn is_depth_spill_dir(dir: &Path) -> bool {
    dir_label(dir) == dir_label(Path::new(crate::depth_persistence::DEPTH_SPILL_DIR))
}

/// Which session window replay applies to a spill directory's lines.
///
/// Added 2026-10-13 (top_volume spill plan item 5) to replace the ad-hoc
/// per-directory check at the filter site. Each answer matches the WRITER
/// that spilled the rows, so replay refuses exactly what the writer would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayWindow {
    /// Exchange-clocked rows (ticks, and any unknown folder): the strict gate.
    Exchange,
    /// Arrival-clocked rows (depth): the gate with its arrival grace tail.
    Arrival,
    /// No filter (top_volume): its writer has no session gate, and the
    /// exchange gate would delete, for example, a Muhurat-evening board
    /// replayed the next day (`muhurat::current()` is per process).
    None,
}

/// How one spill directory is replayed: chosen from the directory by
/// [`replay_policy_for_dir`]. Ticks and depth map to exactly the behaviour
/// they had before this type existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayPolicy {
    /// The `dir` label on the replay counters.
    pub label: &'static str,
    /// Session window applied to every line.
    pub window: ReplayWindow,
    /// When the round is held.
    pub hold: ReplayHold,
    /// Whether the round also drains length-framed depth files (`.dspl`).
    pub framed_depth: bool,
    /// A pending file whose hour is older than this many seconds is moved to
    /// `quarantine/` instead of replayed (top_volume, owner decision Q4(b)).
    /// `None` replays every file whatever its age.
    pub max_file_age_secs: Option<u64>,
}

/// The replay policy of `dir`. O(1): one label lookup.
#[must_use]
pub fn replay_policy_for_dir(dir: &Path) -> ReplayPolicy {
    let label = dir_label(dir);
    let (window, hold, framed_depth) = match label {
        "depth" => (ReplayWindow::Arrival, ReplayHold::InSession, true),
        "ticks" => (
            ReplayWindow::Exchange,
            ReplayHold::InSessionUnlessLowDisk,
            false,
        ),
        _ => (ReplayWindow::Exchange, ReplayHold::Never, false),
    };
    ReplayPolicy {
        label,
        window,
        hold,
        framed_depth,
        max_file_age_secs: None,
    }
}

/// Whether `hold` has begun by now, asked again before each chunk of a round
/// already running (2026-12-24). The drain loop asks once, before the round: a
/// round started before 09:00 with a big backlog kept posting old rows through
/// the open, the load the hold exists to keep away. One clock read per chunk
/// of up to 8 MiB, plus one `statvfs` inside the tick window. A view a test
/// built (`live = false`) is never held by the wall clock.
pub(crate) fn hold_has_begun(hold: ReplayHold, dir: &Path, view: &SpillSinkView) -> bool {
    view.live
        && replay_held_at_unix(hold, chrono::Utc::now().timestamp(), || {
            spill_volume_free_bytes(dir)
        })
}

/// PR12 bounded inter-chunk pacing interval (milliseconds) between consecutive
/// HTTP POST chunks in live spill replay rounds so bulk backlog drains cannot
/// saturate QuestDB's WAL/disk bandwidth.
pub const REPLAY_INTER_CHUNK_PACE_MS: u64 = 100;

/// Returns the inter-chunk sleep duration for chunk index `chunks_posted` in a
/// replay round (`None` for the first chunk or non-live unit-test views). O(1).
#[must_use]
pub(crate) const fn inter_chunk_pace_duration(
    live: bool,
    chunks_posted: u64,
) -> Option<std::time::Duration> {
    if live && chunks_posted > 0 {
        Some(std::time::Duration::from_millis(REPLAY_INTER_CHUNK_PACE_MS))
    } else {
        None
    }
}

/// Free bytes of the volume holding `dir`, or `None` when the probe fails.
/// One `statvfs`; called from the blocking pool once per held-window round.
fn spill_volume_free_bytes(dir: &Path) -> Option<u64> {
    match crate::disk_health_watcher::probe_disk_free_bytes(dir) {
        crate::disk_health_watcher::DiskHealthOutcome::Ok { free_bytes, .. } => Some(free_bytes),
        _ => None,
    }
}

// `TOP_VOLUME_REPLAY_AGE_SLACK_SECS` and `top_volume_replay_max_age_secs`
// (the top_volume folder's age limit) REMOVED 2026-10-22 (plan item 62,
// operator Quote 34) with the top_volume writer, spill and replay. The
// set-aside machinery below (`ReplayPolicy::max_file_age_secs`,
// `set_aside_aged_spill_files`) is generic and kept; no production policy
// sets an age limit today.

/// Whether a spill file of hour `file_hour` is past `max_age_secs` at
/// `now_unix_secs`: its hour ENDED more than `max_age_secs` ago. Pure. O(1).
///
/// ⚠ CHANGED 2026-10-20 (audit C1): counted from the hour's END, not its
/// start. A file holds rows from anywhere in its hour, so its last rows are
/// only as old as the hour's end; counting from the start aged every file by
/// up to an hour it had not lived. Exactly at the limit the file is kept.
#[must_use]
pub fn spill_file_older_than(file_hour: u64, max_age_secs: u64, now_unix_secs: u64) -> bool {
    file_hour
        .saturating_add(1)
        .saturating_mul(SPILL_FILE_HOUR_SECS)
        .saturating_add(max_age_secs)
        < now_unix_secs
}

/// Moves every PENDING spill file of `dir` older than `max_age_secs` to
/// `quarantine/` (top_volume, owner decision Q4(b)). A file that is drained,
/// empty, or still being written (not closed and quiet) is left alone; a file
/// whose name carries no hour is handled by the 2026-10-20 rule below. Each
/// aged move is counted on `tv_spill_replay_aged_set_aside_total` and logged
/// once. Returns the files moved (aged and undated together).
///
/// ⚠ CHANGED 2026-10-20 (audit C1 review, LOW-2): a NON-EMPTY `.ilp` file
/// whose name carries no hour is no longer left alone. It is moved to the
/// same `quarantine/` folder (same naming, never overwritten, never deleted,
/// copied cold before any trim), counted on
/// `tv_spill_replay_undated_set_aside_total{dir}` and logged once, when it is
/// moved. Before, nothing ever moved it: this function could not age it, the
/// replay never empties a file it cannot date (`spill_file_closed_and_quiet`
/// reads it as live), and the resume offset is in memory only, so the file
/// was re-posted after every restart, every evening, for as long as it sat
/// there; and since the same change, the archive no longer held any
/// partition for it (the top_volume hold, itself removed 2026-10-22, skipped it),
/// so those re-posts could write into an hour already archived and dropped.
/// Moving it makes the replay and the archive agree: neither reads it. No age
/// or quiet check applies, because there is no hour to age and the spill
/// writer never makes such a name (`<tier>-<feed>-<hour>.ilp`), so nothing in
/// this process appends to it; a rename on the same volume also leaves any
/// open handle writing into the moved file, so nothing is lost. An empty
/// undated file holds nothing to replay and is left. Its rows reach the
/// database only by hand, after checking the cold archive of the hours they
/// cover. **Honest limit:** a file placed in the folder between this pass and
/// the replay's own listing in the same round is still posted once.
///
/// # Complexity
/// O(files in `dir`): one listing and one `stat` per file, on the replay
/// task's blocking round only.
pub fn set_aside_aged_spill_files(dir: &Path, max_age_secs: u64, view: &SpillSinkView) -> u64 {
    let label = dir_label(dir);
    let mut moved: u64 = 0;
    for path in list_spill_files(dir) {
        let Some(hour) = spill_file_hour(&path) else {
            if set_aside_undated_spill_file(dir, &path, label) {
                moved = moved.saturating_add(1);
            }
            continue;
        };
        if !spill_file_older_than(hour, max_age_secs, view.now_unix_secs) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        if !spill_file_pending(&path, meta.len())
            || !spill_file_closed_and_quiet(&path, &meta, view)
        {
            continue;
        }
        match quarantine_spill_file(dir, &path) {
            Ok(target) => {
                moved = moved.saturating_add(1);
                metrics::counter!("tv_spill_replay_aged_set_aside_total", "dir" => label)
                    .increment(1);
                warn!(
                    code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                    source = "spill_replay_aged_set_aside",
                    dir = label,
                    from = %path.display(),
                    to = %target.display(),
                    max_age_secs,
                    "spill file is older than its table's hot window allows, so it was SET \
                     ASIDE in quarantine instead of replayed: its hour may already be \
                     archived and dropped, and a replay would recreate that hour with only \
                     these rows. Kept on disk and copied to the cold bucket before any trim; \
                     re-ingest by hand only after checking the cold archive of that hour."
                );
            }
            Err(err) => note_spill_file_unreadable(&path, "spill_aged_set_aside_failed", &err),
        }
    }
    moved
}

/// Counter for non-empty spill files set aside because their name carries no
/// hour (audit C1 review, LOW-2, 2026-10-20).
pub const SPILL_REPLAY_UNDATED_SET_ASIDE_COUNTER: &str = "tv_spill_replay_undated_set_aside_total";

/// Moves one spill file whose name carries no hour to `quarantine/` when it
/// holds bytes (see [`set_aside_aged_spill_files`]). Returns whether it moved.
/// A file whose size cannot be read, or that vanished since the listing, is
/// left for the next round. Cold: one `stat` and at most one rename.
fn set_aside_undated_spill_file(dir: &Path, path: &Path, label: &'static str) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() == 0 {
        return false;
    }
    match quarantine_spill_file(dir, path) {
        Ok(target) => {
            metrics::counter!(SPILL_REPLAY_UNDATED_SET_ASIDE_COUNTER, "dir" => label).increment(1);
            warn!(
                code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                source = "spill_replay_undated_set_aside",
                dir = label,
                from = %path.display(),
                to = %target.display(),
                bytes = meta.len(),
                "spill file whose name carries no hour was SET ASIDE in quarantine instead \
                 of replayed: it carries no date, so the archive holds no hour for it and \
                 a replay might write into an hour already archived and dropped. The \
                 spill writer never makes such a name, so it came from outside this \
                 process. Kept on disk and copied to the cold bucket before any trim; \
                 re-ingest by hand only after checking the cold archive of the hours its \
                 rows cover."
            );
            true
        }
        Err(err) => {
            note_spill_file_unreadable(path, "spill_undated_set_aside_failed", &err);
            false
        }
    }
}

/// The spill ceiling of the directory `dir`: the depth ceiling for the depth
/// spill directory, the tick ceiling otherwise. The quarantine trim takes its
/// budget from the directory it trims (until 2026-10-02 the depth quarantine
/// was trimmed against the tick ceiling). O(1) after each ceiling's first
/// resolution.
///
/// ⚠ CHANGED 2026-10-13 (top_volume spill plan item 5): the top_volume
/// folder takes its own hard ceiling.
#[must_use]
pub fn spill_max_bytes_for_dir(dir: &Path) -> u64 {
    match dir_label(dir) {
        "depth" => crate::depth_persistence::depth_spill_max_bytes(),
        _ => crate::tick_persistence::tick_spill_max_bytes(),
    }
}

/// Replays every spill file in `dir` into QuestDB.
///
/// # Why a failing round stops the round
///
/// The spill exists because QuestDB was already too slow to accept a flush.
/// Pushing the whole backlog at a struggling server is how a bounded tick loss
/// becomes an unbounded outage of everything sharing that database. The first
/// non-2xx or transport error therefore ends both the file and the round; the
/// next round starts over from the same file, losing nothing.
/// Per-file resume offsets: how many bytes of each spill file are already in
/// the database.
///
/// # Why this REPLACED an in-place compaction
///
/// The current hour's spill file is held open by the writer with
/// `.append(true)`, so it can grow WHILE it is drained. Three answers were
/// tried on 2026-09-03 and only the third is safe:
///
///   1. Truncate the whole file — destroys the appended bytes. Real tick loss.
///   2. Skip the truncate — destroys nothing and NEVER converges: the whole
///      file, drained prefix included, is re-POSTed every 300 s at the
///      database whose slowness caused the spill.
///   3. Compact in place. This SHIPPED TO PRODUCTION, and an adversarial
///      review of the DEPLOYED code found it carries defect 1 one level down:
///      the tail length is snapshotted before the copy, so bytes appended
///      DURING the copy are never read and are then erased by `set_len`. The
///      window is the whole copy loop, not one syscall — WIDER than the bug
///      it replaced.
///
/// In-place compaction cannot be repaired. With a concurrent appender there is
/// no atomic "move the tail and shorten", and any partial failure leaves
/// [moved tail][stale prefix][new appends] — a torn seam that quarantines the
/// rest of the file on the next round.
///
/// So no bytes are moved and no live file is truncated. The drained offset is
/// REMEMBERED and the next round starts there: nothing to destroy, nothing
/// re-sent, and it converges because each round drains only what is new.
///
/// # Honest limit
///
/// In-memory, so a process restart forgets and re-sends from the start. That
/// is idempotent — the `ticks` dedup key carries `capture_seq`, so a replayed
/// row upserts onto itself — and it costs one extra drain of an at-most-hourly
/// file. Persisting it would need a sidecar with its own crash semantics and
/// its own race with the appender.
static RESUME_OFFSETS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, u64>>,
> = std::sync::OnceLock::new();

fn resume_offsets() -> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, u64>>
{
    RESUME_OFFSETS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// The byte offset this file has already been drained to, or 0.
pub(crate) fn resume_offset_for(path: &Path) -> u64 {
    resume_offsets()
        .lock()
        .map(|m| m.get(path).copied().unwrap_or(0))
        .unwrap_or(0)
}

/// Record how far a file has been drained. MONOTONE: never moves backwards, so
/// a short round cannot un-drain bytes a longer one already delivered.
pub(crate) fn record_resume_offset(path: &Path, offset: u64) {
    if let Ok(mut m) = resume_offsets().lock() {
        let slot = m.entry(path.to_path_buf()).or_insert(0);
        *slot = (*slot).max(offset);
    }
}

/// Forget a file we will never read again, so the map cannot grow without
/// bound as hours roll over. Also forgets its ack stamp (audit DA-13b): the
/// two describe the same drained bytes and must go together, or a new file of
/// the same name would inherit a stamp for bytes it never held.
pub(crate) fn forget_resume_offset(path: &Path) {
    if let Ok(mut m) = resume_offsets().lock() {
        m.remove(path);
    }
    if let Ok(mut m) = ack_stamps().lock() {
        m.remove(path);
    }
}

// ---------------------------------------------------------------------------
// Audit DA-13b (2026-10-13): when a drained spill file may be emptied.
//
// Three defects shared one cause: the replay emptied a file on the strength of
// facts it never checked.
//
// 1. "QuestDB said 2xx, so the rows are in the database." Not while a table is
//    WAL-suspended: it acknowledges and never applies (the 2026-08-25 disk-full
//    shape), and the rescued rows' WAL frames already read as applied, so the
//    spill file is their only local copy. Nor within seconds of the ack: with
//    `cairo.commit.mode=nosync` the rows sit in the page cache, which is why the
//    persisted watermark lags acks by `WATERMARK_DURABILITY_LAG_SECS`.
// 2. "Only the last file by name can still be written to." The writer names
//    files from the wall clock, so a clock step back across an hour (or a step
//    forward that left a future-named file behind) makes it append to a file
//    that is not last.
// 3. "A file drained while it was live will be emptied when its hour closes."
//    It never was: the fully-drained skip ran before the empty-out.
//
// So a closed, fully drained file is emptied only when every ack that drained
// it has stood for the durability lag, at least two clean QuestDB probes ran
// after the last of them (the seal mid-session replay's rule), no suspicion
// episode began since the first of them, and the sink is not suspect now. An
// episode since the first ack rewinds the file so it is POSTed again; the
// DEDUP keys collapse the rows that did land. Every direction keeps the file.
//
// 2026-10-13 (DA-13b review, round 2): once any check sees the acks
// confirmed they are settled for good, so a later run of episodes cannot
// rewind them into an hour the archive already dropped; a line QuestDB
// refuses on a re-send is kept in quarantine again (it may have been
// acknowledged, never applied, on the first pass); and a non-last file is
// closed only once its hour ended at least `SPILL_LIVE_FILE_QUIET_SECS` ago.
// ---------------------------------------------------------------------------

/// Clean QuestDB probes that must run after a spill file's last ack before the
/// file may be emptied. Same value and reason as the seal mid-session replay's
/// `SEAL_REPLAY_ARCHIVE_CONFIRM_PROBES`: one probe can race the ack; the second
/// ran wholly after it.
pub const SPILL_EMPTY_CONFIRM_PROBES: u64 = 2;

/// Seconds a non-last spill file must have been quiet (by mtime) before the
/// replay treats it as closed, and seconds that must have passed since its
/// HOUR ended. The second rule covers a rescue still writing into the previous
/// hour's file just after the rollover: it read the clock in that hour, then
/// listed the folder and probed the disk before it opened the file, so its
/// write can land after the rollover into a file whose last write was long
/// ago (2026-10-13 (DA-13b review); before, only the mtime was checked, and
/// such a file read as closed the moment the hour turned). An mtime ahead of
/// the clock after a backward step reads as live until the clock passes it.
pub const SPILL_LIVE_FILE_QUIET_SECS: u64 = 120;

/// Seconds in one spill-file hour (the writers name files `now / 3_600`).
const SPILL_FILE_HOUR_SECS: u64 = 3_600;

/// Counter: replay rounds held because the database is suspect.
pub const SPILL_REPLAY_HELD_COUNTER: &str = "tv_spill_replay_held_total";
/// Counter: drained closed files kept because their acks are not confirmed.
pub const SPILL_REPLAY_EMPTY_DEFERRED_COUNTER: &str = "tv_spill_replay_empty_deferred_total";
/// Counter: files rewound to be POSTed again after a suspicion episode.
pub const SPILL_REPLAY_REWOUND_COUNTER: &str = "tv_spill_replay_rewound_total";
/// Counter: non-last files treated as live (clock step, recent write).
pub const SPILL_REPLAY_NONLAST_LIVE_COUNTER: &str = "tv_spill_replay_nonlast_kept_live_total";

/// Reasons a drained closed file is kept for a later round.
const EMPTY_DEFER_REASONS: [&str; 3] = ["sink_suspect", "awaiting_clean_probes", "durability_lag"];

/// Counter: torn last lines of a closed spill file set aside, never POSTed
/// (audit DA-13b review). Local `/metrics` only.
pub const SPILL_REPLAY_TORN_TAIL_COUNTER: &str = "tv_spill_replay_torn_tail_set_aside_total";

/// Where the latest suspicion episode began, as the watermark recorded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpisodeStart {
    /// The episode's number (`suspect_episodes` once it had begun).
    pub episode: u64,
    /// Clean probes that had run when it began.
    pub clean_probes: u64,
    /// Wall clock when it began, Unix seconds.
    pub unix_secs: u64,
    /// Monotonic clock seconds (`wal_applied_watermark::mono_nanos() / 1_000_000_000`) when it began.
    pub mono_secs: u64,
}

/// What the replay knows about the database and the clock for one round.
///
/// Taken once per round by the caller ([`SpillSinkView::current`]) so a round
/// judges every file against the same instant, and so tests can drive time and
/// probes without touching the process-wide watermark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpillSinkView {
    /// A QuestDB table is suspended, its apply lag grows, or the probe is blind.
    pub suspect: bool,
    /// Clean probes reported this process.
    pub clean_probes: u64,
    /// Suspicion episodes begun this process.
    pub suspect_episodes: u64,
    /// Where the latest of those episodes began, when known.
    pub episode_start: Option<EpisodeStart>,
    /// Wall clock, Unix seconds (calendar-age retention only).
    pub now_unix_secs: u64,
    /// Monotonic clock seconds (`wal_applied_watermark::mono_nanos() / 1_000_000_000`),
    /// used strictly for DA-13b `WATERMARK_DURABILITY_LAG_SECS` confirmation.
    pub mono_secs: u64,
    /// Read from the process (`current`), so an ack stamps the probe count
    /// and clock AT THE ACK, not at the round's start: a long round's own
    /// probes must not count as having run after its last ack. `false`
    /// for a view a test built, which is stamped as given.
    pub live: bool,
    /// The market-data floor (Unix nanoseconds) installed at boot or by the
    /// fresh-start reset (`market_data_floor`). A spill line whose row
    /// timestamp is below it is set aside, never posted. `None`: no floor,
    /// the replay behaves as before it existed.
    pub market_data_floor_unix_nanos: Option<i64>,
    /// Which gated tables this process has ensured (2026-11-07,
    /// `ilp_table_gate`). A file holding a row for a table not in it is held,
    /// never posted, so QuestDB cannot auto-create that table with the wrong
    /// designated timestamp. Test views use `EnsuredTables::ALL`.
    pub ensured_tables: crate::ilp_table_gate::EnsuredTables,
}

impl SpillSinkView {
    /// The view right now, from the process-wide applied watermark and the
    /// wall + monotonic clocks. O(1): a few atomic loads and clock reads.
    ///
    /// The episode count is read BEFORE and AFTER the suspect flag (audit
    /// DA-13b review). The watcher sets the flag and then bumps the count, so
    /// a read that saw "not suspect" while an episode began reads two
    /// different counts, and the view is then marked suspect (the round is
    /// held). Without that, a view could read "not suspect" with the new
    /// count, and acks sent into the suspended table would be stamped with
    /// the episode they belong to and never rewound.
    #[must_use]
    pub fn current() -> Self {
        let wm = crate::wal_applied_watermark::applied_watermark();
        let episodes_before = wm.suspect_episode_count();
        let suspect = wm.is_sink_suspect();
        let clean_probes = wm.clean_probe_count();
        let episode_start =
            wm.last_episode_start_mono()
                .map(
                    |(episode, clean_probes, unix_secs, mono_secs)| EpisodeStart {
                        episode,
                        clean_probes,
                        unix_secs,
                        mono_secs,
                    },
                );
        let episodes_after = wm.suspect_episode_count();
        Self {
            suspect: suspect || episodes_before != episodes_after,
            clean_probes,
            suspect_episodes: episodes_before,
            episode_start,
            now_unix_secs: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            mono_secs: crate::wal_applied_watermark::mono_nanos() / 1_000_000_000,
            live: true,
            market_data_floor_unix_nanos:
                crate::market_data_floor::installed_market_data_floor_unix_nanos(),
            ensured_tables: crate::ilp_table_gate::EnsuredTables::current(),
        }
    }
}

/// Reads a bracketed [`SpillSinkView`] snapshot (live via [`SpillSinkView::current`]
/// when `view.live` is true, or the injected test `view` otherwise). O(1).
pub(crate) fn fresh_sink_view(view: &SpillSinkView) -> SpillSinkView {
    if view.live {
        SpillSinkView::current()
    } else {
        *view
    }
}

/// Acks of a spill file that are not yet confirmed: the byte range they
/// covered and when they landed.
#[derive(Debug, Clone, Copy)]
struct PendingAcks {
    /// Resume offset where the first unconfirmed ack's bytes began. A rewind
    /// returns here, never further: everything before it is confirmed.
    from: u64,
    /// Resume offset reached by the last unconfirmed ack.
    through: u64,
    /// Suspicion episodes when the FIRST unconfirmed ack landed: an episode
    /// after it may have lied about any of them.
    first_episode: u64,
    /// Monotonic second when the LAST ack landed, and how many clean probes had run by then.
    last_ack_mono_secs: u64,
    last_ack_probes: u64,
}

impl PendingAcks {
    /// `Ok` once these acks are confirmed: the sink is not suspect, at least
    /// [`SPILL_EMPTY_CONFIRM_PROBES`] clean probes ran after the last one and
    /// the durability lag passed on monotonic time, all before any suspicion
    /// episode began. An episode that began and ended between two rounds no
    /// longer voids acks it cannot have touched: the watermark records where
    /// the latest one began, and acks confirmed by then are settled. Only when
    /// more than one episode began since, or the start record is unreadable,
    /// does doubt remain, and doubt re-sends.
    fn confirmed_at(&self, view: &SpillSinkView) -> Result<(), &'static str> {
        if view.suspect {
            return Err(EMPTY_DEFER_REASONS[0]);
        }
        let lag = crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS;
        let needed_probes = self
            .last_ack_probes
            .saturating_add(SPILL_EMPTY_CONFIRM_PROBES);
        let needed_mono_secs = self.last_ack_mono_secs.saturating_add(lag);
        if view.suspect_episodes != self.first_episode {
            let settled_before_episode = view.suspect_episodes
                == self.first_episode.saturating_add(1)
                && view.episode_start.is_some_and(|start| {
                    start.episode == view.suspect_episodes
                        && start.clean_probes >= needed_probes
                        && start.mono_secs >= needed_mono_secs
                });
            return if settled_before_episode {
                Ok(())
            } else {
                Err(EMPTY_DEFER_REASONS[0])
            };
        }
        if view.clean_probes < needed_probes {
            Err(EMPTY_DEFER_REASONS[1])
        } else if view.mono_secs < needed_mono_secs {
            Err(EMPTY_DEFER_REASONS[2])
        } else {
            Ok(())
        }
    }
}

/// Why a whole-file quarantine was deferred pending DA-13b confirmation
/// (Wave-32 F07).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferredQuarantineReason {
    Refused { status: u16 },
    OverLongLine,
}

/// Whole-file quarantine deferred while earlier chunks of the same file still
/// have unconfirmed QuestDB acks (Wave-32 F07). Cleared on suspicion rewind so
/// the file replays from `confirmed_through` instead of losing Chunk 1.
#[derive(Debug, Clone, Copy)]
struct PendingQuarantine {
    reason: DeferredQuarantineReason,
    resume_from: u64,
    accepted_this_round: u64,
    landed_this_round: u64,
    file_len_at_start: u64,
}

/// Per-file ack bookkeeping beside the resume offset.
#[derive(Debug, Clone, Copy, Default)]
struct FileAckState {
    /// The acks not yet confirmed, if any.
    pending: Option<PendingAcks>,
    /// Bytes below this offset have been dealt with once already (POSTed, set
    /// aside or refused). After a rewind they are POSTed again. Only bytes
    /// that do not change between passes are skipped there: a torn tail and a
    /// damaged stretch of a framed file are judged on the bytes on disk, so
    /// they are not set aside a second time. A line QuestDB refuses on the
    /// re-send IS set aside and counted again (2026-10-13 (DA-13b review)):
    /// the first pass may have had a 2xx for it from a suspended table, so
    /// the re-send is its only chance to be kept.
    resend_through: u64,
    /// Wave-32 F07: deferred whole-file quarantine waiting for prior acks to
    /// settle across 2 clean probes + durability lag.
    pending_quarantine: Option<PendingQuarantine>,
    /// Wave 45: bytes already accepted by QuestDB from a cleared `PendingQuarantine`
    /// (for example when `reset_cas_held_quarantine_streak` strips a stale entry)
    /// awaiting DA-13b confirmation so `bytes_replayed` accounting never drifts.
    uncredited_landed_bytes: u64,
}

impl FileAckState {
    /// `Ok` when this file has no unconfirmed acks, else the reason to wait.
    /// The FIRST time the pending acks read as confirmed they are settled
    /// (`pending = None`), wherever that is seen (2026-10-13 (DA-13b
    /// review)): confirmation is sticky. Before, only the replay's rewind
    /// check settled them, at most one round later, so the archive could rely
    /// on "confirmed" and a second suspicion episode before that round
    /// (`confirmed_at` accepts only one episode since the first ack) read the
    /// same acks as doubtful again and rewound bytes into an hour the archive
    /// had already exported and dropped. O(1), under the caller's lock.
    fn settle_if_confirmed(&mut self, view: &SpillSinkView) -> Result<(), &'static str> {
        let Some(pending) = self.pending else {
            return Ok(());
        };
        pending.confirmed_at(view)?;
        self.pending = None;
        Ok(())
    }
}

/// Ack state per spill file. One entry per file with drained bytes not yet
/// emptied; removed with its resume offset, so it is bounded by the files in
/// the spill directories.
static ACK_STAMPS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, FileAckState>>,
> = std::sync::OnceLock::new();

fn ack_stamps()
-> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, FileAckState>> {
    ACK_STAMPS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Records a deferred whole-file quarantine for `path` (Wave-32 F07),
/// preserving any prior `landed_this_round` byte credit on `path`.
fn set_pending_quarantine(path: &Path, mut pq: PendingQuarantine) {
    if let Ok(mut m) = ack_stamps().lock() {
        let state = m.entry(path.to_path_buf()).or_default();
        if let Some(prev) = state.pending_quarantine {
            pq.landed_this_round = pq.landed_this_round.saturating_add(prev.landed_this_round);
        }
        state.pending_quarantine = Some(pq);
    }
}

/// Reads any deferred whole-file quarantine recorded for `path` (Wave-32 F07).
fn pending_quarantine_for(path: &Path) -> Option<PendingQuarantine> {
    ack_stamps()
        .lock()
        .ok()
        .and_then(|m| m.get(path).and_then(|s| s.pending_quarantine))
}

/// Clears any deferred whole-file quarantine for `path` without altering its
/// resume offset (Wave-32 Hostile Review #2: lets a streak-stopped confirmed
/// CAS file fall through to re-POST its refused chunk as a recovery canary).
fn clear_pending_quarantine(path: &Path) {
    if let Ok(mut m) = ack_stamps().lock()
        && let Some(state) = m.get_mut(path)
    {
        state.pending_quarantine = None;
    }
}

/// Drains any confirmed `uncredited_landed_bytes` carried over from a cleared
/// `PendingQuarantine` once `path` has no unconfirmed acks at `view`.
fn take_confirmed_uncredited_landed_bytes(path: &Path, view: &SpillSinkView) -> u64 {
    if view.suspect {
        return 0;
    }
    ack_stamps()
        .lock()
        .ok()
        .and_then(|mut m| {
            let state = m.get_mut(path)?;
            if state.uncredited_landed_bytes == 0 {
                return Some(0);
            }
            if state.settle_if_confirmed(view).is_ok() {
                Some(std::mem::take(&mut state.uncredited_landed_bytes))
            } else {
                Some(0)
            }
        })
        .unwrap_or(0)
}

/// Rewinds `path` back to `confirmed_through` and clears any pending acks /
/// deferred quarantine when QuestDB turns suspect mid-round (Wave-32 F07).
fn rewind_unconfirmed_to(
    path: &Path,
    confirmed_through: u64,
    drained_to: u64,
    dir_label: &'static str,
) {
    rewind_resume_offset(path, confirmed_through);
    if let Ok(mut m) = ack_stamps().lock()
        && let Some(state) = m.get_mut(path)
    {
        state.pending = None;
        state.pending_quarantine = None;
        state.uncredited_landed_bytes = 0;
        state.resend_through = state.resend_through.max(drained_to);
    }
    metrics::counter!(SPILL_REPLAY_REWOUND_COUNTER, "dir" => dir_label).increment(1);
}

/// Records that QuestDB acknowledged the bytes of `path` between resume
/// offsets `from` and `through` at `view`. Joins the file's pending range (the
/// first unconfirmed ack keeps its start and episode) or opens one. The
/// episode baseline is the ROUND's (an episode that began during the round
/// may have lied about this ack, so it must still rewind it), while the clock
/// and probe count are re-read at the ack for a live view (probes that ran
/// during a long round, before the ack, must not count towards its
/// confirmation). A confirmed range is settled the first time any check sees
/// it confirmed (`FileAckState::settle_if_confirmed`: the rewind check every
/// round runs first, the empty-out verdict, the quarantine report and the
/// archive's pending check), and a later ack opens a fresh range. Cold
/// replay path, one lock and one probe.
pub(crate) fn note_spill_ack(path: &Path, view: &SpillSinkView, from: u64, through: u64) {
    let (ack_mono_secs, ack_probes) = if view.live {
        let now = SpillSinkView::current();
        (
            now.mono_secs.max(view.mono_secs),
            now.clean_probes.max(view.clean_probes),
        )
    } else {
        (view.mono_secs, view.clean_probes)
    };
    if let Ok(mut m) = ack_stamps().lock() {
        let state = m.entry(path.to_path_buf()).or_default();
        state.pending = Some(match state.pending {
            Some(prev) => PendingAcks {
                through: prev.through.max(through),
                last_ack_mono_secs: ack_mono_secs,
                last_ack_probes: ack_probes,
                ..prev
            },
            None => PendingAcks {
                from,
                through,
                first_episode: view.suspect_episodes,
                last_ack_mono_secs: ack_mono_secs,
                last_ack_probes: ack_probes,
            },
        });
    }
}

/// Settles `path`'s pending acks once they are confirmed. If instead a
/// suspicion episode began after the first of them and they were not
/// confirmed before it, rewinds the resume offset to where those acks began
/// (never further: the confirmed prefix is not re-sent) and returns `true`.
/// The episode may have acknowledged rows it never applied; the DEDUP keys
/// collapse the ones that did land. Everything below the old offset is marked
/// as dealt with, so the re-send does not set a torn tail or a damaged stretch
/// aside twice (a line QuestDB refuses on the re-send is still set aside; see
/// `FileAckState::resend_through`).
///
/// Order (2026-10-13 (DA-13b review)): the offset is lowered FIRST and the
/// acks are cleared after, in two separate lock holds (never nested). At
/// every instant one of the two then says "pending" (the offset below the
/// length, or the unconfirmed acks), which is what the partition archive's
/// check (`spill_file_pending`) relies on. Before, the acks were cleared
/// first, and an archive check landing between the two steps read a drained
/// file with nothing unconfirmed while its rows were about to be sent again.
pub(crate) fn rewind_after_suspicion(
    path: &Path,
    view: &SpillSinkView,
    dir_label: &'static str,
) -> bool {
    let drained_to = resume_offset_for(path);
    let rewind_to = ack_stamps()
        .lock()
        .map(|mut m| {
            let state = m.get_mut(path)?;
            let pending = state.pending?;
            if pending.confirmed_at(view).is_ok() {
                state.pending = None;
                return None;
            }
            if pending.first_episode == view.suspect_episodes {
                return None;
            }
            // Decided, but the acks stay pending until the offset is lowered.
            Some(pending.from)
        })
        .unwrap_or(None);
    let Some(rewind_to) = rewind_to else {
        return false;
    };
    rewind_resume_offset(path, rewind_to);
    if let Ok(mut m) = ack_stamps().lock()
        && let Some(state) = m.get_mut(path)
    {
        state.pending = None;
        state.pending_quarantine = None;
        state.uncredited_landed_bytes = 0;
        state.resend_through = state.resend_through.max(drained_to);
    }
    metrics::counter!(SPILL_REPLAY_REWOUND_COUNTER, "dir" => dir_label).increment(1);
    warn!(
        code = ErrorCode::TickSpill01FileQuarantined.code_str(),
        source = "spill_rewound_after_suspicion",
        path = %path.display(),
        rewound_from = drained_to,
        rewound_to = rewind_to,
        "a QuestDB suspicion episode began before this spill file's latest \
         acknowledgements were confirmed, so they may not have been applied: the \
         bytes they covered are sent again (rows that did land collapse onto \
         themselves; a row QuestDB refuses this time is kept in quarantine and \
         counted, even if the first pass kept it already)"
    );
    true
}

/// Moves `path`'s resume offset BACK to `offset` (a rewind). The only caller
/// that may lower it; `record_resume_offset` stays monotone.
fn rewind_resume_offset(path: &Path, offset: u64) {
    if let Ok(mut m) = resume_offsets().lock() {
        m.insert(path.to_path_buf(), offset);
    }
}

/// Bytes of `path` below this offset were dealt with once already; a re-send
/// after a rewind does not set a torn tail or a damaged stretch aside again
/// there (a refused line still is; see `FileAckState::resend_through`).
pub(crate) fn resend_through_for(path: &Path) -> u64 {
    ack_stamps()
        .lock()
        .map(|m| m.get(path).map_or(0, |s| s.resend_through))
        .unwrap_or(0)
}

/// Where `path`'s CONFIRMED rows end, given that it was resumed at
/// `resume_from` this round: the start of its unconfirmed acks when it has
/// any, else `resume_from`. Read before a quarantine, which forgets both.
fn confirmed_through_for(path: &Path, view: &SpillSinkView, resume_from: u64) -> u64 {
    ack_stamps()
        .lock()
        .map(|mut m| {
            let Some(state) = m.get_mut(path) else {
                return resume_from;
            };
            match state.settle_if_confirmed(view) {
                Ok(()) => resume_from,
                Err(_) => state
                    .pending
                    .map_or(resume_from, |p| p.from.min(resume_from)),
            }
        })
        .unwrap_or(0)
}

/// What a whole-file quarantine reports about how much of the file reached
/// the database (audit DA-13b review).
struct QuarantineReport {
    /// Rows before this offset are confirmed in the database.
    confirmed_through: u64,
    /// Rows before this offset were acknowledged (confirmed or not).
    acked_through: u64,
    /// The file's length when it was moved, not at the start of the round.
    len_now: u64,
}

impl QuarantineReport {
    /// Bytes NOT confirmed in the database.
    fn unreplayed_bytes(&self) -> u64 {
        self.len_now.saturating_sub(self.confirmed_through)
    }
}

/// Builds the report for a file about to be quarantined: the confirmed and
/// acknowledged boundaries, and the length re-read now, because a live file
/// grows while it is read. Must run before the move, which forgets the
/// resume offset and the acks. Cold path: one lock and one `stat`.
fn quarantine_report(
    path: &Path,
    view: &SpillSinkView,
    resume_from: u64,
    accepted_this_round: u64,
    file_len_at_start: u64,
) -> QuarantineReport {
    let acked_through = resume_from.saturating_add(accepted_this_round);
    let len_now = std::fs::symlink_metadata(path)
        .map_or(file_len_at_start, |m| m.len())
        .max(file_len_at_start)
        .max(acked_through);
    QuarantineReport {
        confirmed_through: confirmed_through_for(path, view, resume_from),
        acked_through,
        len_now,
    }
}

/// Whether `path` holds acks QuestDB has not yet confirmed (audit DA-13b
/// review). The hour-granular partition archive counts such a file as
/// pending, because a rewind may still send its rows again into an hour the
/// archive would otherwise export and drop. One lock and one probe.
#[must_use]
pub(crate) fn has_unconfirmed_ack(path: &Path) -> bool {
    has_unconfirmed_ack_at(path, &SpillSinkView::current())
}

/// [`has_unconfirmed_ack`] at a given view. Acks it finds confirmed are
/// settled for good (`FileAckState::settle_if_confirmed`), so once this has
/// returned `false` for a file, no later suspicion episode can rewind those
/// bytes.
fn has_unconfirmed_ack_at(path: &Path, view: &SpillSinkView) -> bool {
    ack_stamps()
        .lock()
        .map(|mut m| {
            m.get_mut(path)
                .is_some_and(|state| state.settle_if_confirmed(view).is_err())
        })
        // A poisoned lock cannot vouch for anything: count it as pending.
        .unwrap_or(true)
}

/// Whether the partition archive must count the spill file `path`, now `len`
/// bytes long, as pending: bytes past its resume offset, or acks not yet
/// confirmed (2026-10-13 (DA-13b review)).
///
/// Reads the offset, then the acks, then the offset again, each under its own
/// lock (never nested), and calls the file drained only when all three agree.
/// The replay changes the pair in two steps: forward, it stamps the ack and
/// then raises the offset; a rewind lowers the offset and then clears the
/// ack. Either way one of the two says "pending" at every instant, but two
/// separate reads can each catch the other's quiet moment: offset-then-ack
/// can miss a rewind, ack-then-offset can miss a forward step. Reading the
/// offset on both sides of the ack catches both, because the ack read then
/// lies between two offset reads. O(1): two map probes and one ack probe.
#[must_use]
pub fn spill_file_pending(path: &Path, len: u64) -> bool {
    if len > resume_offset_for(path) {
        return true;
    }
    if len > 0 && has_unconfirmed_ack(path) {
        return true;
    }
    len > resume_offset_for(path)
}

/// Whether the drained spill file `path`, `len` bytes long, is still waiting
/// to be emptied (2026-12-24 audit): its hour ended at most two replay rounds
/// after the quiet period, or has not ended yet. How far a file was drained is
/// kept in memory, so a box stopped before the emptying reads the whole file
/// as pending next morning; the depth replay is held until the close, so all
/// that day no order-book hour could leave the disk. A name without an hour,
/// an hour that has not begun, and a file no round emptied in time read as
/// not waiting, so this never holds anything for long. O(1).
#[must_use]
pub fn drained_file_waits_to_be_emptied(path: &Path, len: u64, now_unix_secs: u64) -> bool {
    let Some(hour_start) = spill_file_hour(path).and_then(|h| h.checked_mul(SPILL_FILE_HOUR_SECS))
    else {
        return false;
    };
    let give_up_at = hour_start
        .saturating_add(SPILL_FILE_HOUR_SECS)
        .saturating_add(SPILL_LIVE_FILE_QUIET_SECS)
        .saturating_add(2 * REPLAY_INTERVAL_SECS);
    len > 0 && (hour_start..give_up_at).contains(&now_unix_secs) && !spill_file_pending(path, len)
}

/// Whether the after-close drain hold may leave the spill file `path` out of
/// the night's work (2026-11-07, `ilp_table_gate`): the replay holds it at its
/// current resume offset for a table this process has not ensured, and no ack
/// before that offset is still waiting to be confirmed. Such a file cannot
/// drain whatever the box does; counting it held the box to 07:30 IST every
/// night. Its bytes stay on disk and replay once the table is ensured.
/// O(1): two offset reads around one held-file probe, then one ack probe.
#[must_use]
// WIRING-EXEMPT: wired as a function value (no call parentheses) in `drain_hold::waiting_spill_files` and `drain_hold::measure_day_work`.
pub fn spill_file_held_for_unensured_table(path: &Path) -> bool {
    spill_file_held_for_unensured_table_at(path, crate::ilp_table_gate::EnsuredTables::current())
}

/// [`spill_file_held_for_unensured_table`] against the snapshot `ensured`.
fn spill_file_held_for_unensured_table_at(
    path: &Path,
    ensured: crate::ilp_table_gate::EnsuredTables,
) -> bool {
    let offset = resume_offset_for(path);
    crate::ilp_table_gate::held_and_unensured(path, offset, ensured)
        && resume_offset_for(path) == offset
        && !has_unconfirmed_ack(path)
}

/// Whether a fully drained, closed spill file may be emptied now: `Ok` when it
/// has no unconfirmed acks or they are all confirmed, else the reason to wait.
pub(crate) fn drained_file_empty_verdict(
    path: &Path,
    view: &SpillSinkView,
) -> Result<(), &'static str> {
    if view.suspect {
        return Err(EMPTY_DEFER_REASONS[0]);
    }
    match ack_stamps().lock() {
        // Settles the acks the first time they read as confirmed (sticky).
        Ok(mut m) => m
            .get_mut(path)
            .map_or(Ok(()), |state| state.settle_if_confirmed(view)),
        // A poisoned lock cannot vouch for anything: keep the file.
        Err(_) => Err(EMPTY_DEFER_REASONS[1]),
    }
}
/// The hour a spill file's name carries (`<tier>-<feed>-<hour>.<ext>`).
#[must_use]
pub(crate) fn spill_file_hour(path: &Path) -> Option<u64> {
    path.file_stem()?
        .to_str()?
        .rsplit('-')
        .next()?
        .parse::<u64>()
        .ok()
}

/// Whether the spill writer may still append to `path` (audit DA-13b).
///
/// A file is treated as closed only when the hour in its name is before the
/// current wall-clock hour AND its mtime is at least
/// [`SPILL_LIVE_FILE_QUIET_SECS`] in the past. A name that does not parse or
/// an mtime that cannot be read reads as live: doubt keeps the data. A
/// non-last file kept live is counted, so a clock step shows.
///
/// PR DP-8 (2026-11-06): the LAST file by name follows the same rule. Before,
/// it always read as live, so the newest file in a folder was never retired
/// even long after its hour closed: `data/spill/depth/depth-dhan-498258.dspl`
/// (2.6 GB, from 3 Nov) was replayed again every evening from a rewind. The
/// writer names files from the CURRENT hour, so a last file whose hour ended
/// and that has been quiet receives no more appends, exactly like any other.
/// A last file kept live is not counted (it is the normal case).
/// Cold replay path: one compare and one `SystemTime` subtraction.
pub(crate) fn spill_file_may_still_be_appended(
    path: &Path,
    meta: &std::fs::Metadata,
    is_last: bool,
    view: &SpillSinkView,
    dir_label: &'static str,
) -> bool {
    if is_last {
        return !spill_file_closed_and_quiet(path, meta, view);
    }
    let live = !spill_file_closed_and_quiet(path, meta, view);
    if live {
        metrics::counter!(SPILL_REPLAY_NONLAST_LIVE_COUNTER, "dir" => dir_label).increment(1);
    }
    live
}

/// Whether the hour in `path`'s name ended at least
/// [`SPILL_LIVE_FILE_QUIET_SECS`] ago AND the file has been quiet (by mtime)
/// for as long. The writer names files from the current hour, so such a file
/// receives no more appends; a name that does not parse or an unreadable
/// mtime reads as not closed. Also used for the LAST file's final line: a line
/// with no newline in a closed, quiet file is torn for good, not still being
/// written (audit DA-13b review).
///
/// Honest limit: a rescue that stalls for longer than the quiet period
/// between reading the clock and writing can still land in a file this
/// already reads as closed; a truncate by path cannot exclude a concurrent
/// appender, so closing that fully needs a rename-then-verify empty-out.
pub(crate) fn spill_file_closed_and_quiet(
    path: &Path,
    meta: &std::fs::Metadata,
    view: &SpillSinkView,
) -> bool {
    let hour_closed = spill_file_hour(path).is_some_and(|hour| {
        hour.saturating_add(1)
            .saturating_mul(SPILL_FILE_HOUR_SECS)
            .saturating_add(SPILL_LIVE_FILE_QUIET_SECS)
            <= view.now_unix_secs
    });
    let quiet = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|m| {
            m.as_secs().saturating_add(SPILL_LIVE_FILE_QUIET_SECS) <= view.now_unix_secs
        });
    hour_closed && quiet
}

/// What became of a closed, fully drained file this round.
pub(crate) enum EmptyOutcome {
    /// Truncated to zero bytes.
    Emptied,
    /// Kept for a later round; the reason was counted.
    Deferred,
    /// The truncate failed (coded error logged, failure counted).
    Failed,
}

/// Empties a closed, fully drained spill file once its acks are confirmed
/// (see the section comment above), or keeps it and counts why. Truncates
/// rather than deletes so the retention sweep can still tell a drained file
/// from an abandoned one. Cold replay path.
pub(crate) fn empty_drained_closed_file(
    path: &Path,
    view: &SpillSinkView,
    dir_label: &'static str,
    expected_len: u64,
) -> EmptyOutcome {
    let fresh = fresh_sink_view(view);
    if let Err(reason) = drained_file_empty_verdict(path, &fresh) {
        metrics::counter!(
            SPILL_REPLAY_EMPTY_DEFERRED_COUNTER,
            "dir" => dir_label,
            "reason" => reason
        )
        .increment(1);
        return EmptyOutcome::Deferred;
    }
    enum TruncateStep {
        Emptied,
        SizeChanged { len_now: u64 },
    }
    let truncate_result = (|| -> std::io::Result<TruncateStep> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = opts.open(path)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(std::io::Error::other(
                "refusing to truncate non-regular spill file",
            ));
        }
        let len_now = meta.len();
        if len_now != expected_len {
            return Ok(TruncateStep::SizeChanged { len_now });
        }
        file.set_len(0)?;
        file.sync_all()?;
        Ok(TruncateStep::Emptied)
    })();
    match truncate_result {
        Ok(TruncateStep::Emptied) => {
            forget_resume_offset(path);
            if dir_label == "depth"
                && let Some(dir) = path.parent()
            {
                crate::depth_persistence::invalidate_depth_spill_held_cache(dir);
            }
            EmptyOutcome::Emptied
        }
        Ok(TruncateStep::SizeChanged { len_now }) => {
            if len_now < expected_len {
                forget_resume_offset(path);
            }
            warn!(
                path = %path.display(),
                expected_len,
                len_now,
                "spill file size changed before truncate on opened fd — skipping set_len(0)"
            );
            EmptyOutcome::Deferred
        }
        Err(err) => {
            // The rows ARE in QuestDB; only the bookkeeping failed. The offset
            // stays, so the next round does not re-send; it retries the empty.
            error!(
                code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                source = "accepted_not_emptied",
                path = %path.display(),
                %err,
                "spilled rows were accepted by the database but the spill file could not \
                 be emptied — the rows are saved; the empty-out is retried next round"
            );
            metrics::counter!("tv_tick_spill_replay_failed_total").increment(1);
            EmptyOutcome::Failed
        }
    }
}

/// Counts and logs a spill file the replay could not stat, open, seek or
/// re-check (audit DA-13b, C10). Before, these returned with an uncoded
/// `warn!` and no counter, so a file that stays unreadable blocked every file
/// behind it, every round, invisibly. Cold replay path.
pub(crate) fn note_spill_file_unreadable(path: &Path, source: &'static str, err: &std::io::Error) {
    metrics::counter!("tv_tick_spill_replay_failed_total").increment(1);
    error!(
        code = ErrorCode::TickSpill01FileQuarantined.code_str(),
        source,
        path = %path.display(),
        %err,
        "the spill replay could not read a spill file. Nothing is quarantined and \
         nothing is lost: the file is left as it is and retried next round, but the \
         files behind it wait until it can be read. Check the file's owner, mode and \
         the disk."
    );
}

/// A `&'static str` label for the spill directory being replayed.
///
/// Static, not the path itself: a non-literal label VALUE drops
/// `metrics::counter!` to its allocating arm, and this loop runs once per
/// chunk. The label answers the only question worth asking of this counter --
/// were the refused rows ticks or depth -- and an unrecognised directory says
/// so rather than guessing.
fn dir_label(dir: &Path) -> &'static str {
    let p = dir.to_string_lossy();
    if p.ends_with("ticks") {
        "ticks"
    } else if p.ends_with("depth") {
        "depth"
    } else {
        "other"
    }
}

/// Drop the lines of one ILP chunk whose trailing timestamp is outside every
/// open window, and return the survivors.
///
/// # Why this exists — the one path that can still write an ungated row
///
/// The session-window gate lives in the three WRITERS
/// (`TickWriter::append_tick_with_seq`, `DepthWriter::append_row`,
/// `ShadowCandleWriter::append_row`), so every row that enters an ILP buffer
/// today has already passed it. Replay does not go through a writer: it streams
/// bytes off disk and POSTs them to `/write` verbatim. A spill file written by a
/// pre-gate binary therefore lands in `ticks` or `market_depth` unchecked — and
/// the operator's rule is about what is IN the table, not about which code path
/// put it there.
///
/// # Fail OPEN, deliberately, and this is the whole safety argument
///
/// A line is dropped ONLY when it is positively identified as out of window.
/// Anything this parser does not fully understand is KEPT. The two errors are
/// not symmetric: keeping an out-of-window row reproduces today's behaviour,
/// while dropping a row we merely failed to parse destroys captured market data
/// that the rescue tier exists to protect.
///
/// # How a timestamp is identified
///
/// An ILP line is `table,tags fields timestamp`. Every FIELD is `key=value`, so
/// the only trailing token that can be a bare integer is the timestamp — a line
/// with no timestamp at all (QuestDB then stamps server time) ends in something
/// like `quantity=100i`, which contains `=` and is left alone. Both conditions
/// must hold before a line is even a candidate.
///
/// The value is IST epoch nanoseconds, the same quantity the writers gate on:
/// they append with `.at(TimestampNanos::new(row.ts_ist_nanos))`.
///
/// # Complexity
///
/// O(bytes in the chunk), one pass, no per-line allocation. This is the cold
/// replay path — boot and a periodic drain — never the frame drain.
fn retain_lines_in_open_window(chunk: &[u8], is_arrival_clock: bool) -> (Vec<u8>, u64) {
    let mut kept = Vec::with_capacity(chunk.len());
    let mut dropped: u64 = 0;
    for line in split_ilp_rows(chunk) {
        if line_is_positively_out_of_window(line, is_arrival_clock) {
            dropped = dropped.saturating_add(1);
        } else {
            kept.extend_from_slice(line);
        }
    }
    (kept, dropped)
}

/// [`retain_lines_in_open_window`] on the clock `window` names, or no filter
/// at all for [`ReplayWindow::None`] (top_volume, 2026-10-13). O(bytes).
fn retain_lines_for_window(chunk: &[u8], window: ReplayWindow) -> (Vec<u8>, u64) {
    match window {
        ReplayWindow::Exchange => retain_lines_in_open_window(chunk, false),
        ReplayWindow::Arrival => retain_lines_in_open_window(chunk, true),
        // One copy, as the filter's own `kept` buffer is.
        ReplayWindow::None => (chunk.to_vec(), 0),
    }
}

/// True only when the line carries a parseable ILP timestamp that is BOTH a
/// plausible epoch AND outside every open window. Every other shape returns
/// `false` (keep it).
///
/// # Why the plausibility band is load-bearing, not belt-and-braces
///
/// A spill file's tail can be TORN — the writer was appending when the process
/// died, so the last line may end mid-timestamp: `... ltp=1.0 17160237`. That
/// truncated prefix still parses as an `i64`, and as nanoseconds it lands in
/// 1970 — comfortably outside every open window. Judging on the window alone
/// would therefore DELETE a real captured tick because its timestamp was cut
/// short by a crash, which is the exact loss the rescue tier exists to prevent.
///
/// So a value is only judged when its magnitude says it really is an epoch.
/// Anything below the band (torn, zero, a synthetic `1`, a stray integer) is
/// KEPT and POSTed, and QuestDB judges it — the module's pre-existing torn-tail
/// contract, unchanged.
///
/// The band is the same one the aggregator gates ticks on
/// (`MIN_PLAUSIBLE_EXCHANGE_TS_SECS` ..= `MAX_PLAUSIBLE_EXCHANGE_TS_SECS`), so
/// there is ONE definition of "this integer is a real market timestamp" in the
/// workspace rather than a second one invented here.
fn line_is_positively_out_of_window(line: &[u8], is_arrival_clock: bool) -> bool {
    let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    if trimmed.is_empty() {
        return false;
    }
    // A `feed_aux_packets` row shares the tick buffer and so its spill files
    // (item 45h). It is stamped at RECEIPT and exists precisely to keep the
    // packets the session window refuses, so the window must never drop it.
    if is_feed_aux_line(trimmed) {
        return false;
    }
    // A `tick_quotes` row (plan item M5) also shares the tick buffer, and its
    // `ts` is the ARRIVAL time, not the exchange time this window judges. The
    // writer accepted it (it gates on the exchange time), so the replay must
    // never drop it: a repeat quote that arrived after 15:40 was lost here
    // before (review finding, 2026-10-27).
    if is_tick_quotes_line(trimmed) {
        return false;
    }
    // A `cas_snapshots` row (Wave-19B) shares the tick buffer and carries
    // Closing Auction Session receipt timestamps (15:30-15:40 IST) that must
    // never be pruned by the tick session-window filter.
    if is_cas_line(trimmed) {
        return false;
    }
    let Some(last) = trimmed.rsplit(|b| *b == b' ').next() else {
        return false;
    };
    // A field is `key=value`; only the timestamp is a bare integer.
    if last.is_empty() || last.contains(&b'=') {
        return false;
    }
    let Ok(text) = std::str::from_utf8(last) else {
        return false;
    };
    let Ok(nanos) = text.parse::<i64>() else {
        return false;
    };
    if !nanos_are_a_plausible_epoch(nanos) {
        return false;
    }
    // CLOCK CHOICE -- load-bearing, added 2026-09-06.
    //
    // The depth spill carries ARRIVAL stamps: `market_depth` has no exchange
    // timestamp, so `DepthWriter` appends the receipt instant and gates it with
    // `arrival_row_is_in_an_open_window` (a bounded ARRIVAL_GRACE_TAIL_SECS tail
    // past the close, for the vendor lag measured at p99 46.4s / max 198.7s).
    // The tick spill carries EXCHANGE stamps and gets the strict form.
    //
    // Judging BOTH with the strict form -- which this function did until today --
    // deletes exactly the rows the writer was just taught to accept: a depth book
    // delivered 15:40:00-15:43:59 IST is written, fails its ILP flush, is rescued
    // to the depth spill, and is then DELETED on replay. The file is truncated
    // either way, so those bytes are gone permanently. That is the same defect
    // the writer fix closed, surviving one tier down in the rescue path.
    // B1 (2026-11-13): both predicates below judge the row with the Muhurat
    // flag of the ROW's own IST date (`session_window::row_day_had_muhurat`,
    // B1 review 2), so a Muhurat evening row replayed on a later day is kept.
    // B1 review 5: the replay had its own copy of that per-date lookup; it is
    // gone, so the writers and the replay share one definition. Pinned by
    // `crates/storage/tests/muhurat_spill_replay_window.rs`.
    // Wave 47 (Quote 71): `MCX_COMM` ILP lines persist through Choice B
    // [09:00, 23:34) summer / [09:00, 23:59) winter IST; all NSE/BSE and
    // untagged lines strictly retain the NSE/BSE exchange/arrival + Muhurat
    // window predicates. O(tags), zero allocation.
    let seg_code = ilp_line_segment_code(trimmed);
    if seg_code == tickvault_common::constants::EXCHANGE_SEGMENT_MCX_COMM {
        return !tickvault_common::session_window::nanos_in_session_window_for_segment(
            nanos, seg_code,
        );
    }
    if is_arrival_clock {
        !tickvault_common::session_window::arrival_row_is_in_an_open_window(nanos)
    } else {
        !tickvault_common::session_window::row_is_in_an_open_window(nanos)
    }
}

/// Extracts the Dhan wire segment code from an ILP line's `segment=<SEG>` tag
/// (before the first unescaped space), splitting tags only on unescaped `,` so
/// escaped commas (e.g. `foo=a\,segment=MCX_COMM`) cannot spoof
/// `segment=MCX_COMM`. Returns `u8::MAX` (fail-closed to non-MCX `[09:00, 15:45)`)
/// when absent or unrecognized. Pure, O(tags).
fn ilp_line_segment_code(line: &[u8]) -> u8 {
    let mut tag_start: Option<usize> = None;
    let mut idx = 0;
    while idx < line.len() {
        match line[idx] {
            b'\\' => {
                idx = idx.saturating_add(2);
                continue;
            }
            b',' | b' ' => {
                if let Some(start) = tag_start
                    && let Some(val) = line[start..idx].strip_prefix(b"segment=")
                    && let Ok(seg_str) = std::str::from_utf8(val)
                {
                    return tickvault_common::segment::segment_str_to_code(seg_str)
                        .unwrap_or(u8::MAX);
                }
                if line[idx] == b' ' {
                    return u8::MAX;
                }
                tag_start = Some(idx + 1);
                idx += 1;
            }
            _ => idx += 1,
        }
    }
    if let Some(start) = tag_start
        && let Some(val) = line[start..].strip_prefix(b"segment=")
        && let Ok(seg_str) = std::str::from_utf8(val)
    {
        return tickvault_common::segment::segment_str_to_code(seg_str).unwrap_or(u8::MAX);
    }
    u8::MAX
}

/// True when an ILP line names the `feed_aux_packets` table: the measurement
/// is the text before the first unescaped `,` or space. One prefix compare.
fn is_feed_aux_line(line: &[u8]) -> bool {
    let table = crate::feed_aux_persistence::FEED_AUX_PACKETS_TABLE.as_bytes();
    line.strip_prefix(table)
        .is_some_and(|rest| matches!(rest.first(), Some(b',' | b' ')))
}

/// True when an ILP line names the `tick_quotes` table. One prefix compare.
fn is_tick_quotes_line(line: &[u8]) -> bool {
    let table = crate::tick_quotes_persistence::TICK_QUOTES_TABLE.as_bytes();
    line.strip_prefix(table)
        .is_some_and(|rest| matches!(rest.first(), Some(b',' | b' ')))
}

/// True when `nanos` is large enough to be a real market timestamp rather than
/// a torn prefix, a zero, or a synthetic fixture value.
///
/// Counter for single lines QuestDB refused inside a chunk it otherwise
/// accepts, set aside to `quarantine/<file>.rejected-lines` (PR17). Paged
/// (the `market_data_refused` loss group). Since 2026-10-13 (DA-13b review)
/// it also counts a torn tail set aside (one per tail, `dir="ticks"` or
/// `"depth"`) and a damaged stretch of a framed depth file (one per stretch),
/// and a line refused again on a re-send after a rewind (counted again).
pub const REPLAY_LINES_REJECTED_COUNTER: &str = "tv_tick_spill_replay_lines_rejected_total";

/// Suffix of the file, in the quarantine directory, that keeps the lines
/// QuestDB refused one by one. Never deleted by the replay; the quarantine
/// trim deletes it only once a verified cold copy exists (copy gate).
pub const REJECTED_LINES_SUFFIX: &str = ".rejected-lines";

/// Most lines one refused chunk may lose to line isolation before the whole
/// file is quarantined instead. A torn line is one or two per crash or full
/// disk; dozens mean the refusal is about the table, not a line.
pub const REPLAY_MAX_REJECTED_LINES_PER_CHUNK: usize = 64;

/// Most POSTs one refused chunk may spend finding its bad lines, for a chunk
/// of `lines` lines (audit K1, 2026-10-26).
///
/// Bisection POSTs both halves at every level, so one bad line costs about
/// 2 × log2(lines) POSTs (about 32 for a full 8 MiB chunk of ~60,000 lines,
/// not the ~17 this comment used to say). The cap allows that for one more
/// line than [`REPLAY_MAX_REJECTED_LINES_PER_CHUNK`], so the LINE cap is the
/// one that trips. Before K1 a fixed 1,024 POSTs cut isolation off at about
/// 32 bad lines in a full chunk, half the documented 64. Still bounded:
/// 2 × 65 × 17 = 2,210 POSTs for a full chunk, on a cold path, only after a
/// permanent refusal. O(1).
#[must_use]
pub fn replay_max_isolation_posts(lines: usize) -> usize {
    // floor(log2(lines)) + 1 for lines >= 1, i.e. the bisection depth.
    let depth = (usize::BITS - lines.max(1).leading_zeros()) as usize;
    REPLAY_MAX_REJECTED_LINES_PER_CHUNK
        .saturating_add(1)
        .saturating_mul(2)
        .saturating_mul(depth)
}

/// What line isolation made of a chunk QuestDB permanently refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LineIsolation {
    /// Every other line is in QuestDB; these ranges (into the chunk) were
    /// refused one by one and must be set aside.
    Isolated(Vec<std::ops::Range<usize>>),
    /// No line was accepted, or the caps above were reached: quarantine the
    /// whole file, as before PR17.
    WholeFile,
    /// QuestDB stopped answering or answered with a retryable status: stop
    /// the round; the file is retried next round. Lines already accepted are
    /// re-POSTed then, idempotently (the dedup keys carry the row identity).
    Transient,
}

/// Where to split `range` of `bytes` into two non-empty runs of whole lines:
/// the line boundary nearest the middle. `None` when the range holds one line
/// (its only newline, if any, is its last byte).
///
/// O(range) at worst, cold path (line isolation only).
#[must_use]
pub fn split_at_line_boundary(bytes: &[u8], range: std::ops::Range<usize>) -> Option<usize> {
    let start = range.start;
    let end = range.end.min(bytes.len());
    if end <= start.saturating_add(1) {
        return None;
    }
    // The newline search starts one byte before the middle, so a boundary
    // exactly AT the middle (the byte before it is a newline) is found.
    let mid = (start + (end - start) / 2).saturating_sub(1).max(start);
    // O(1) EXEMPT: begin — cold line isolation, bounded by the chunk size.
    // A split point is the byte AFTER a row-ending newline, strictly inside
    // the range. B1 (2026-11-13): a newline escaped inside an ILP string
    // field (the audit tables write `\` + LF there) does not end a row, so a
    // split never lands inside one row.
    let after = (mid..end.saturating_sub(1))
        .find(|&i| is_row_end(bytes, i))
        .map(|i| i + 1);
    let split = after.or_else(|| {
        (start..mid)
            .rev()
            .find(|&i| is_row_end(bytes, i))
            .map(|i| i + 1)
    });
    // O(1) EXEMPT: end
    split.filter(|s| *s > start && *s < end)
}

/// Whether `bytes[i]` is a newline that ends an ILP row: a newline preceded
/// by an EVEN run of backslashes (an odd run means the newline itself is
/// escaped inside a string field). Cold path; O(backslash run).
#[must_use]
pub(crate) fn is_row_end(bytes: &[u8], i: usize) -> bool {
    if bytes.get(i) != Some(&b'\n') {
        return false;
    }
    let run = bytes
        .get(..i)
        .unwrap_or_default()
        .iter()
        .rev()
        .take_while(|b| **b == b'\\')
        .count();
    run % 2 == 0
}

/// Splits `bytes` into ILP rows terminated by unescaped newlines (`is_row_end`),
/// preserving any trailing partial row at EOF (matching `split_inclusive`).
fn split_ilp_rows(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut start = 0usize;
    std::iter::from_fn(move || {
        if start >= bytes.len() {
            return None;
        }
        let mut i = start;
        while i < bytes.len() {
            if bytes[i] == b'\n' && is_row_end(bytes, i) {
                let slice = &bytes[start..=i];
                start = i + 1;
                return Some(slice);
            }
            i += 1;
        }
        let slice = &bytes[start..];
        start = bytes.len();
        Some(slice)
    })
}

/// Returns the byte offset of the last unescaped newline (`is_row_end`) in `bytes`.
fn last_row_end(bytes: &[u8]) -> Option<usize> {
    let mut end = bytes.len();
    while let Some(nl) = bytes[..end].iter().rposition(|b| *b == b'\n') {
        if is_row_end(bytes, nl) {
            return Some(nl);
        }
        end = nl;
    }
    None
}

/// Finds the lines QuestDB refuses in a chunk it permanently refused whole.
///
/// PR17: before this, one torn line (a crash or a full disk in the middle of
/// a spill write) quarantined the whole file, so every intact row behind it
/// stayed out of the database until an operator salvaged it. Now the chunk is
/// split at line boundaries and each half re-POSTed; a refused half is split
/// again, down to single lines. Accepted halves are in QuestDB; single lines
/// still refused are returned to be set aside. QuestDB stays the judge, so
/// nothing here parses ILP.
///
/// Bounded: at most [`replay_max_isolation_posts`] POSTs and
/// [`REPLAY_MAX_REJECTED_LINES_PER_CHUNK`] refused lines, past either the
/// whole file is quarantined as before. A chunk with no accepted line is also
/// `WholeFile` (the refusal may be about the table, not a line), unless
/// `others_accepted`: other rows of the same file already reached QuestDB,
/// so the refused lines are set aside and the file keeps draining. Cold path:
/// runs only after a permanent refusal; allocates the range stack and one
/// `Bytes` slice per POST (no copy).
pub(crate) async fn isolate_refused_lines(
    client: &Client,
    url: &str,
    chunk: &bytes::Bytes,
    others_accepted: bool,
) -> LineIsolation {
    let Some(first_split) = split_at_line_boundary(chunk, 0..chunk.len()) else {
        // One line, already refused. When other rows of the same file were
        // accepted (a torn TAIL after good rows, the crash shape), the line
        // is set aside like any other; when nothing was, the refusal may be
        // about the table, so the file is quarantined as before.
        return if others_accepted {
            LineIsolation::Isolated(std::iter::once(0..chunk.len()).collect()) // APPROVED: cold path, one range
        } else {
            LineIsolation::WholeFile
        };
    };
    // Right half pushed first so the left half is POSTed first: rows reach
    // QuestDB roughly in file order (the dedup keys make order irrelevant).
    let mut stack = vec![first_split..chunk.len(), 0..first_split]; // APPROVED: cold path, after a permanent refusal
    let mut rejected: Vec<std::ops::Range<usize>> = Vec::new(); // APPROVED: cold path, at most REPLAY_MAX_REJECTED_LINES_PER_CHUNK
    let mut posts = 0_usize;
    // O(chunk) newline count, once, cold path (audit K1).
    let lines = chunk.iter().filter(|byte| **byte == b'\n').count().max(1);
    let post_cap = replay_max_isolation_posts(lines);
    let mut accepted_any = false;
    while let Some(range) = stack.pop() {
        if posts >= post_cap {
            return LineIsolation::WholeFile;
        }
        posts = posts.saturating_add(1);
        let body = chunk.slice(range.clone());
        match client.post(url).body(body).send().await {
            Ok(resp) if resp.status().is_success() => accepted_any = true,
            Ok(resp) if is_permanent_refusal(resp.status().as_u16()) => {
                match split_at_line_boundary(chunk, range.clone()) {
                    Some(split) => {
                        stack.push(split..range.end);
                        stack.push(range.start..split);
                    }
                    None => {
                        rejected.push(range);
                        if rejected.len() > REPLAY_MAX_REJECTED_LINES_PER_CHUNK {
                            return LineIsolation::WholeFile;
                        }
                    }
                }
            }
            Ok(_) | Err(_) => return LineIsolation::Transient,
        }
    }
    if accepted_any || others_accepted {
        LineIsolation::Isolated(rejected)
    } else {
        LineIsolation::WholeFile
    }
}

/// Appends the refused lines to `<dir>/quarantine/<file>.rejected-lines` and
/// syncs it, so a line QuestDB will never take is kept on disk, byte for
/// byte, and copied to the cold bucket like every quarantined file. A line
/// with no trailing newline (a torn tail) gets one, so the next set-aside
/// cannot join it. Returns the bytes kept.
///
/// Cold path, one file write per refused chunk.
pub(crate) fn set_aside_rejected_lines(
    dir: &Path,
    spill_path: &Path,
    chunk: &[u8],
    rejected: &[std::ops::Range<usize>],
) -> std::io::Result<u64> {
    set_aside_lines_with_suffix(dir, spill_path, chunk, rejected, REJECTED_LINES_SUFFIX)
}

/// What [`plan_unensured_split`] planned for one chunk before posting.
enum HeldPlan {
    /// Hold the whole file as before: not a tick rescue file, or the chunk
    /// names another table not yet ensured (`ticks` itself, or a depth row).
    HoldWholeFile,
    /// The chunk without the held lines, plus the deferred held-file writes
    /// committed only once the chunk is consumed (2xx / isolated / empty).
    Split {
        kept: Vec<u8>,
        rest: String,
        moved: Vec<(crate::ilp_table_gate::GatedTable, Vec<u8>)>,
        lines: u64,
    },
}

/// Pure in-memory split of movable unensured tables out of a tick rescue chunk.
/// Side-file writes and counter increments are deferred to [`commit_unensured_split_tracked`]
/// until QuestDB accepts the chunk (or nothing remains to POST), so transient
/// 503/timeout retries never amplify duplicate `held-*` rows or counters. Cold: O(chunk).
fn plan_unensured_split(
    spill_path: &Path,
    chunk: &[u8],
    ensured: crate::ilp_table_gate::EnsuredTables,
) -> HeldPlan {
    use crate::ilp_table_gate::GatedTable;
    let Some(rest) = spill_path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("ticks-"))
    else {
        return HeldPlan::HoldWholeFile;
    };
    let table_of = |line: &[u8]| {
        GatedTable::from_measurement(crate::ilp_table_gate::measurement_name(line))
            .filter(|t| !ensured.contains(*t))
    };
    let mut kept: Vec<u8> = Vec::with_capacity(chunk.len()); // APPROVED: cold replay path, once per held chunk
    let mut moved: Vec<(GatedTable, Vec<u8>)> = Vec::new(); // APPROVED: cold, at most one entry per gated table
    let mut lines = 0_u64;
    // O(1) EXEMPT: begin, cold, bounded by one chunk
    for line in split_ilp_rows(chunk) {
        match table_of(line) {
            None => kept.extend_from_slice(line),
            // Only the three tables the tick writer stages beside its ticks
            // are moved; anything else (`ticks` itself, or a depth row that
            // has no business in a tick file) holds the file as before.
            Some(
                table @ (GatedTable::TickQuotes
                | GatedTable::FeedAuxPackets
                | GatedTable::CasSnapshots),
            ) => {
                lines = lines.saturating_add(1);
                let at = match moved.iter().position(|(t, _)| *t == table) {
                    Some(at) => at,
                    None => {
                        moved.push((table, Vec::new()));
                        moved.len() - 1
                    }
                };
                if let Some((_, out)) = moved.get_mut(at) {
                    out.extend_from_slice(line);
                    let ends_row = line
                        .len()
                        .checked_sub(1)
                        .is_some_and(|i| is_row_end(line, i));
                    if !ends_row {
                        out.push(b'\n');
                    }
                }
            }
            Some(_) => return HeldPlan::HoldWholeFile,
        }
    }
    // O(1) EXEMPT: end
    HeldPlan::Split {
        kept,
        rest: rest.to_owned(),
        moved,
        lines,
    }
}

/// Non-mutating preflight check that no planned held-file destination is
/// occupied by a directory, symlink, or non-file node, so an unwritable path
/// holds the chunk BEFORE any ticks from that chunk are posted (B1 review 5)
/// without writing or creating any file on transient retries.
fn preflight_held_targets(
    dir: &Path,
    rest: &str,
    moved: &[(crate::ilp_table_gate::GatedTable, Vec<u8>)],
) -> std::io::Result<()> {
    for (table, _) in moved {
        let target = dir.join(format!(
            "{}-replay-{rest}",
            crate::tick_persistence::held_spill_prefix(*table)
        ));
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if !meta.is_file() => {
                return Err(std::io::Error::other(format!(
                    "held target {} is not a regular file",
                    target.display()
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Rolls back earlier side-file appends in a multi-target chunk commit to their
/// pre-append lengths (and unlinks newly created files that were empty before
/// this commit) so a later `ENOSPC`/I/O error cannot amplify duplicates or
/// leave empty clutter across retries (Chaos H2 + Wave-44 H3).
fn rollback_side_file_appends(written: &[(PathBuf, u64, bool)]) {
    for (path, prev_len, newly_created) in written.iter().rev() {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        if let Ok(file) = opts.open(path)
            && file.metadata().is_ok_and(|m| m.file_type().is_file())
        {
            drop(file.set_len(*prev_len));
            drop(file.sync_data());
        }
        if *newly_created && *prev_len == 0 {
            drop(std::fs::remove_file(path));
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                drop(crate::seal_spill::sync_directory(parent));
            }
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if is_depth_spill_dir(parent) {
                crate::depth_persistence::invalidate_depth_spill_held_cache(parent);
            } else if parent.file_name().and_then(|n| n.to_str()) == Some(QUARANTINE_DIR)
                && let Some(grandparent) = parent.parent().filter(|p| !p.as_os_str().is_empty())
                && is_depth_spill_dir(grandparent)
            {
                crate::depth_persistence::invalidate_depth_spill_held_cache(grandparent);
            }
        }
    }
}

/// Checks via `symlink_metadata` whether `target` does not exist yet (returning
/// `Ok(true)`), exists as a regular file (`Ok(false)`), or is a non-regular
/// node/symlink (`Err`).
fn side_file_newly_created(target: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(target) {
        Ok(meta) if !meta.file_type().is_file() => Err(std::io::Error::other(format!(
            "side-file target {} is not a regular file",
            target.display()
        ))),
        Ok(_) => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err),
    }
}

/// Commits deferred held-file appends after the chunk has been accepted (or
/// emptied), opening each side-file with `O_NOFOLLOW | O_NONBLOCK`, recording
/// each target's `(path, pre_len, newly_created)`, and rolling back (unlinking
/// newly created files) on any error so `ENOSPC` mid-chunk cannot duplicate
/// rows across retries. Cold: O(moved).
fn commit_unensured_split_tracked(
    dir: &Path,
    rest: &str,
    moved: &[(crate::ilp_table_gate::GatedTable, Vec<u8>)],
) -> std::io::Result<Vec<(PathBuf, u64, bool)>> {
    use std::io::Write as _;
    let mut committed: Vec<(PathBuf, u64, bool)> = Vec::with_capacity(moved.len());
    for (table, bytes) in moved {
        let target = dir.join(format!(
            "{}-replay-{rest}",
            crate::tick_persistence::held_spill_prefix(*table)
        ));
        let newly_created = match side_file_newly_created(&target) {
            Ok(nc) => nc,
            Err(err) => {
                rollback_side_file_appends(&committed);
                return Err(err);
            }
        };
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let appended = opts.open(&target).and_then(|mut file| {
            let meta = file.metadata()?;
            if !meta.file_type().is_file() {
                return Err(std::io::Error::other(format!(
                    "held target descriptor {} is not a regular file",
                    target.display()
                )));
            }
            let pre_len = meta.len();
            #[cfg(unix)]
            if pre_len > 0 {
                use std::os::unix::fs::FileExt;
                let mut last = [0u8; 1];
                if file.read_exact_at(&mut last, pre_len - 1).is_ok()
                    && last[0] != b'\n'
                    && let Err(err) = file.write_all(crate::tick_persistence::TORN_SPILL_LINE_END)
                {
                    drop(file.set_len(pre_len));
                    drop(file);
                    if newly_created && pre_len == 0 {
                        drop(std::fs::remove_file(&target));
                    }
                    return Err(err);
                }
            }
            if let Err(err) = file.write_all(bytes) {
                drop(file.set_len(pre_len));
                drop(file);
                if newly_created && pre_len == 0 {
                    drop(std::fs::remove_file(&target));
                }
                return Err(err);
            }
            if let Err(err) = file.sync_data() {
                drop(file.set_len(pre_len));
                drop(file);
                if newly_created && pre_len == 0 {
                    drop(std::fs::remove_file(&target));
                }
                return Err(err);
            }
            Ok(pre_len)
        });
        match appended {
            Ok(pre_len) => committed.push((target, pre_len, newly_created)),
            Err(err) => {
                rollback_side_file_appends(&committed);
                return Err(err);
            }
        }
    }
    if !moved.is_empty()
        && let Err(err) = crate::seal_spill::sync_directory(dir)
    {
        rollback_side_file_appends(&committed);
        return Err(err);
    }
    Ok(committed)
}

/// B1 review 4: lines moved out of a tick rescue file into their table's own
/// held file by [`commit_unensured_split_tracked`]. Not a loss (the lines
/// are kept and replayed once the table is ensured). Local `/metrics` only.
pub const SPILL_LINES_MOVED_TO_HELD_FILE_COUNTER: &str =
    "tv_spill_replay_lines_moved_to_held_file_total";

/// [`set_aside_rejected_lines`] into `quarantine/<file><suffix>`: the same
/// append and sync, for any reason a line is kept out of the database
/// (refused by QuestDB, or older than the market-data floor). Cold path.
pub(crate) fn set_aside_lines_with_suffix(
    dir: &Path,
    spill_path: &Path,
    chunk: &[u8],
    rejected: &[std::ops::Range<usize>],
    suffix: &str,
) -> std::io::Result<u64> {
    set_aside_lines_with_suffix_tracked(dir, spill_path, chunk, rejected, suffix)
        .map(|(bytes, _, _, _)| bytes)
}

/// Tracked variant of [`set_aside_lines_with_suffix`] returning
/// `(written_bytes, target_path, pre_len, newly_created)` so multi-side-file
/// callers can roll back `.below-floor-lines` too if a subsequent
/// `set_aside_rejected_lines` fails with `ENOSPC`.
fn set_aside_lines_with_suffix_tracked(
    dir: &Path,
    spill_path: &Path,
    chunk: &[u8],
    rejected: &[std::ops::Range<usize>],
    suffix: &str,
) -> std::io::Result<(u64, PathBuf, u64, bool)> {
    use std::io::Write as _;
    let quarantine = dir.join(QUARANTINE_DIR);
    std::fs::create_dir_all(&quarantine)?;
    let name = spill_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("spill");
    let target = quarantine.join(format!("{name}{suffix}"));
    let newly_created = side_file_newly_created(&target)?;
    let mut out: Vec<u8> = Vec::new(); // APPROVED: cold path, after a refusal or a below-floor line
    // O(1) EXEMPT: begin — cold, bounded by the lines of one chunk
    // (REPLAY_MAX_REJECTED_LINES_PER_CHUNK for a refusal, one chunk for the floor).
    for range in rejected {
        let line = chunk.get(range.clone()).unwrap_or_default();
        out.extend_from_slice(line);
        let ends_row = line
            .len()
            .checked_sub(1)
            .is_some_and(|i| is_row_end(line, i));
        if !ends_row {
            out.push(b'\n');
        }
    }
    // O(1) EXEMPT: end
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts.open(&target)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::other(format!(
            "quarantine descriptor {} is not a regular file",
            target.display()
        )));
    }
    let pre_len = meta.len();
    let rollback = |file: std::fs::File| {
        drop(file.set_len(pre_len));
        drop(file.sync_data());
        drop(file);
        if newly_created && pre_len == 0 {
            drop(std::fs::remove_file(&target));
            drop(crate::seal_spill::sync_directory(&quarantine));
        }
        if is_depth_spill_dir(dir) {
            crate::depth_persistence::invalidate_depth_spill_held_cache(dir);
        }
    };
    if let Err(err) = file.write_all(&out) {
        rollback(file);
        return Err(err);
    }
    if let Err(err) = file.sync_data() {
        rollback(file);
        return Err(err);
    }
    if let Err(err) = crate::seal_spill::sync_directory(&quarantine) {
        rollback(file);
        return Err(err);
    }
    if is_depth_spill_dir(dir) {
        crate::depth_persistence::invalidate_depth_spill_held_cache(dir);
    }
    Ok((out.len() as u64, target, pre_len, newly_created))
}

/// O(1): two integer compares against const bounds, no allocation.
fn nanos_are_a_plausible_epoch(nanos: i64) -> bool {
    let secs = nanos.div_euclid(NANOS_PER_SECOND);
    // O(1) EXEMPT: RangeInclusive::contains on a const range is two integer
    // compares, not a scan.
    u32::try_from(secs).is_ok_and(|s| {
        (MIN_PLAUSIBLE_EXCHANGE_TS_SECS..=MAX_PLAUSIBLE_EXCHANGE_TS_SECS).contains(&s)
    })
}

/// True when an ILP line names the `cas_snapshots` table. One prefix compare, O(1).
fn is_cas_line(line: &[u8]) -> bool {
    let table = crate::cas_persistence::CAS_SNAPSHOTS_TABLE.as_bytes();
    line.strip_prefix(table)
        .is_some_and(|rest| matches!(rest.first(), Some(b',' | b' ')))
}

/// Suffix of the quarantine file that keeps spill lines older than the
/// market-data floor (live audit F2/F5/F6, 2026-10-29).
pub const BELOW_FLOOR_LINES_SUFFIX: &str = ".below-floor-lines";

/// The trailing ILP timestamp of `line` when it is a bare integer that is a
/// plausible epoch. `None` for every other shape (a field, a torn stamp, no
/// stamp): such a line is never judged against the floor, exactly as the
/// window filter never judges it. O(line), no allocation.
fn plausible_line_timestamp(line: &[u8]) -> Option<i64> {
    let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    let last = trimmed.rsplit(|b| *b == b' ').next()?;
    if last.is_empty() || last.contains(&b'=') {
        return None;
    }
    let nanos = std::str::from_utf8(last).ok()?.parse::<i64>().ok()?;
    nanos_are_a_plausible_epoch(nanos).then_some(nanos)
}

/// The floor on the row clock: every spill row (`ticks`, `tick_quotes`,
/// `feed_aux_packets`, `market_depth`) is stamped in IST epoch nanoseconds,
/// and the floor file holds Unix (UTC) nanoseconds. O(1).
fn floor_on_row_clock(floor_unix_nanos: Option<i64>) -> Option<i64> {
    floor_unix_nanos.map(|f| f.saturating_add(tickvault_common::constants::IST_UTC_OFFSET_NANOS))
}

/// Splits the lines of `chunk` whose row timestamp is below `floor_ist_nanos`
/// out of it: their ranges go to `below` (cleared first), the rest is
/// returned. Borrowed when nothing is below the floor (the common case, and
/// always with no floor). One parse and one `i64` compare per line; cold
/// replay path only.
fn split_below_floor<'a>(
    chunk: &'a [u8],
    floor_ist_nanos: Option<i64>,
    below: &mut Vec<std::ops::Range<usize>>,
) -> std::borrow::Cow<'a, [u8]> {
    below.clear();
    let Some(floor) = floor_ist_nanos else {
        return std::borrow::Cow::Borrowed(chunk);
    };
    let mut at = 0_usize;
    for line in split_ilp_rows(chunk) {
        let end = at.saturating_add(line.len());
        if plausible_line_timestamp(line).is_some_and(|nanos| nanos < floor) {
            below.push(at..end);
        }
        at = end;
    }
    if below.is_empty() {
        return std::borrow::Cow::Borrowed(chunk);
    }
    let mut kept = Vec::with_capacity(chunk.len());
    let mut from = 0_usize;
    for range in below.iter() {
        kept.extend_from_slice(chunk.get(from..range.start).unwrap_or_default());
        from = range.end;
    }
    kept.extend_from_slice(chunk.get(from..).unwrap_or_default());
    std::borrow::Cow::Owned(kept)
}

/// Replays every text spill file in `dir` into QuestDB, judging liveness and
/// the empty-out against `view` (audit DA-13b; see the section comment above
/// [`SpillSinkView`]).
pub async fn replay_spill_dir(
    dir: &Path,
    url: &str,
    client: &Client,
    view: &SpillSinkView,
) -> SpillReplayOutcome {
    let hold = replay_policy_for_dir(dir).hold;
    replay_spill_dir_quiesced(
        dir,
        url,
        client,
        view,
        crate::archive_quiesce::process_archive_quiesce(),
        WRITER_QUIESCE_WAIT,
        || hold_has_begun(hold, dir, view),
    )
    .await
}

/// [`replay_spill_dir`] under a given archive quiesce lock and wait: the
/// process lock and [`WRITER_QUIESCE_WAIT`] in production, a private lock and
/// a short wait in tests (PR AA). `hold_began` is asked before each chunk
/// ([`hold_has_begun`]); once it is `true` the round ends there.
// TEST-EXEMPT: covered by test_spill_round_ends_when_quiesce_busy_files_kept
pub(crate) async fn replay_spill_dir_quiesced(
    dir: &Path,
    url: &str,
    client: &Client,
    view: &SpillSinkView,
    quiesce: &ArchiveQuiesce,
    quiesce_wait: std::time::Duration,
    hold_began: impl Fn() -> bool,
) -> SpillReplayOutcome {
    let mut outcome = SpillReplayOutcome::default();
    // FIRST-SAMPLE BASELINE. The CloudWatch agent computes a counter as the
    // delta between consecutive samples and DROPS the first sample of a series
    // it has never seen. A counter whose first increment IS the event therefore
    // publishes NOTHING on the one round that matters. Registering the series at
    // zero here -- once per round, before any file is opened -- makes the first
    // real refusal a visible delta. Same discipline as the tick and depth drop
    // counters (`register_drop_baseline`), and the same defect class that hid
    // `tv_depth_rows_spilled_total` on 2026-08-28.
    //
    // O(1) and allocation-free: `dir_label` returns `&'static str`, so the
    // metric name and the label value are both literals and `metrics::counter!`
    // stays on its non-allocating arm.
    metrics::counter!(
        "tv_spill_replay_rows_out_of_window_refused_total",
        "dir" => dir_label(dir)
    )
    .increment(0);
    metrics::counter!(REPLAY_LINES_REJECTED_COUNTER, "dir" => dir_label(dir)).increment(0);
    metrics::counter!(
        crate::market_data_floor::SPILL_REPLAY_BELOW_FLOOR_COUNTER,
        "dir" => dir_label(dir),
        "unit" => "line"
    )
    .increment(0);
    // The market-data floor on the row clock, read once per round (live
    // audit F2/F5/F6, 2026-10-29). `None` = no floor, nothing changes.
    let floor_ist_nanos = floor_on_row_clock(view.market_data_floor_unix_nanos);
    // Ranges of below-floor lines in the current chunk; reused across chunks.
    let mut below_floor: Vec<std::ops::Range<usize>> = Vec::new();
    // ONE buffer for the whole round, lazily allocated only when at least one
    // non-empty spill file actually needs streaming (saves 64 MiB/5m of
    // zero-fill when spill directories are empty or already drained).
    let mut buf: Vec<u8> = Vec::new();
    let mut chunks_posted: u64 = 0;
    // The writer appends to the file for the CURRENT hour, and `list_spill_files`
    // sorts by name (hour). Every entry, the LAST one included (PR DP-8,
    // 2026-11-06; before, the last was always live), is closed only when its
    // hour has passed AND it has been quiet for `SPILL_LIVE_FILE_QUIET_SECS`
    // (audit DA-13b), because the writer names files from the wall clock and
    // a clock step makes it append to a file that is not last. A closed file
    // has no appender, so emptying it cannot destroy anything.
    let label = dir_label(dir);
    let files = list_spill_files(dir);
    if files.is_empty() {
        return outcome;
    }
    let last_index = files.len().saturating_sub(1);
    // Audit K1: the streak of whole-file quarantines with the same status is
    // process-wide (`refusal_streak`); this only paces its probes.
    let mut refusal_pauses = refusal_streak::RoundPauses::default();
    let mut cas_streak_stopped = false;
    let mut cas_probed_past_head = false;
    for (file_index, path) in files.into_iter().enumerate() {
        let is_held_cas_file = path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.starts_with("held-cas_snapshots-"));
        if is_held_cas_file && cas_streak_stopped {
            continue;
        }
        let file_view_owned = fresh_sink_view(view);
        let view = &file_view_owned;
        let file_pre_ep = view.suspect_episodes;
        // Size from METADATA, never from a materialised read. This is the
        // 2026-09-03 fix: `std::fs::read` here held a 21 GB file in RAM.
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
            // Already drained. Leave it alone: truncating it again would
            // refresh its mtime every round and it would never age out.
            outcome.files_skipped_empty = outcome.files_skipped_empty.saturating_add(1);
            continue;
        }
        // Wave-22/23/24: short-circuit NON-EMPTY unensured `held-cas_snapshots-*.ilp`
        // BEFORE `File::open` and 32 MiB streaming read (zero wasted I/O while boot DDL
        // retries), AND register the hold in `ilp_table_gate::HELD_FILES` so
        // `drain_hold::measure_day_work()` does not stall evening box stop.
        // Placed AFTER `file_len == 0` so 0-byte drained files age out silently.
        if is_held_cas_file
            && !view
                .ensured_tables
                .contains(crate::ilp_table_gate::GatedTable::CasSnapshots)
        {
            crate::ilp_table_gate::note_replay_held_table_not_ensured(
                label,
                crate::ilp_table_gate::GatedTable::CasSnapshots,
                &path,
                resume_offset_for(&path),
            );
            outcome.files_held_table_not_ensured =
                outcome.files_held_table_not_ensured.saturating_add(1);
            continue;
        }
        // After the empty skip, so a just-emptied (fresh mtime) file is not
        // counted as a live non-last file.
        let writer_may_still_append =
            spill_file_may_still_be_appended(&path, &meta, file_index == last_index, view, label);
        // A final line with no newline in a file whose hour has passed and
        // that has been quiet is torn for good (a crash or a full disk cut
        // the append), even when the file is still the last one.
        let tail_torn_for_good = spill_file_closed_and_quiet(&path, &meta, view);
        // A suspicion episode before this file's latest acks were confirmed:
        // they may be lies, so send their bytes again (audit DA-13b).
        rewind_after_suspicion(&path, view, label);
        // Wave 45: credit any confirmed landed bytes carried over when a stale
        // `PendingQuarantine` was cleared by CAS recovery reset.
        let uncredited = take_confirmed_uncredited_landed_bytes(&path, view);
        if uncredited > 0 {
            outcome.bytes_replayed = outcome.bytes_replayed.saturating_add(uncredited);
            metrics::counter!("tv_tick_spill_replayed_bytes_total").increment(uncredited);
        }
        // Wave-32 F07: if an earlier round deferred whole-file quarantine while
        // prior chunks awaited DA-13b confirmation, either wait until 2 clean
        // probes + durability lag settle them, or execute the quarantine now
        // that they are confirmed (suspicion rewind above already cleared
        // `pending_quarantine` and rewound the resume offset to
        // `confirmed_through`).
        if let Some(pq) = pending_quarantine_for(&path) {
            if view.suspect || has_unconfirmed_ack_at(&path, view) {
                outcome.files_awaiting_confirm = outcome.files_awaiting_confirm.saturating_add(1);
                continue;
            }
            let drained = pq.resume_from.saturating_add(pq.accepted_this_round);
            match pq.reason {
                DeferredQuarantineReason::Refused { status } => {
                    // 2026-12-24: the same for every other file group
                    // (`refusal_streak`).
                    let still_refused = if is_held_cas_file {
                        cas_held_quarantine_streak_stopped_for(status)
                    } else {
                        refusal_streak::stopped_for(&path, status)
                    };
                    if still_refused {
                        // Wave-32 Hostile Review #2: earlier chunks are DA-13b confirmed
                        // (resume_offset already sits at `drained`, the start of the refused
                        // chunk). Credit `pq.landed_this_round` (Wave 45) before clearing
                        // pending_quarantine and falling through to re-POST the refused chunk
                        // as a live recovery canary; downstream keeps it staged without
                        // quarantining if QuestDB still refuses, and 204 resets the streak.
                        if pq.landed_this_round > 0 {
                            outcome.bytes_replayed =
                                outcome.bytes_replayed.saturating_add(pq.landed_this_round);
                            metrics::counter!("tv_tick_spill_replayed_bytes_total")
                                .increment(pq.landed_this_round);
                        }
                        clear_pending_quarantine(&path);
                    } else {
                        let report = quarantine_report(
                            &path,
                            view,
                            drained,
                            0,
                            pq.file_len_at_start.max(file_len),
                        );
                        match quarantine_spill_file(dir, &path) {
                            Ok(moved) => {
                                outcome.bytes_replayed =
                                    outcome.bytes_replayed.saturating_add(pq.landed_this_round);
                                metrics::counter!("tv_tick_spill_replayed_bytes_total")
                                    .increment(pq.landed_this_round);
                                if is_held_cas_file {
                                    error!(
                                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                        stage = "cas_held_spill_quarantined",
                                        path = %moved.display(),
                                        status,
                                        bytes = report.len_now,
                                        confirmed_through = report.confirmed_through,
                                        acked_through = report.acked_through,
                                        unreplayed_bytes = report.unreplayed_bytes(),
                                        "CAS-CAPTURE-01: DA-13b confirmed prior chunks; held cas_snapshots spill file permanently refused by QuestDB and moved to quarantine"
                                    );
                                    let (tripped, count) =
                                        record_cas_held_quarantine_streak(status);
                                    if tripped {
                                        error!(
                                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                            stage = "cas_held_spill_replay_stopped",
                                            dir = %dir.display(),
                                            status,
                                            files_in_a_row = count,
                                            "CAS-CAPTURE-01: paused held cas_snapshots spill replay after consecutive refusals while allowing sibling spill files to continue"
                                        );
                                        cas_streak_stopped = true;
                                    }
                                } else {
                                    metrics::counter!(REPLAY_QUARANTINED_COUNTER).increment(1);
                                    outcome.files_quarantined =
                                        outcome.files_quarantined.saturating_add(1);
                                    error!(
                                        code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                        path = %moved.display(),
                                        status,
                                        bytes = report.len_now,
                                        confirmed_through = report.confirmed_through,
                                        acked_through = report.acked_through,
                                        unreplayed_bytes = report.unreplayed_bytes(),
                                        "tick spill file PERMANENTLY refused by QuestDB and moved to \
                                         quarantine after DA-13b confirmation of earlier chunks"
                                    );
                                    let (tripped, files_in_a_row) =
                                        refusal_streak::record(&path, status);
                                    if tripped {
                                        error!(
                                            code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                            dir = %dir.display(),
                                            status,
                                            files_in_a_row,
                                            "spill replay STOPPED: consecutive files were all refused by QuestDB with the same status"
                                        );
                                        outcome.files_failed =
                                            outcome.files_failed.saturating_add(1);
                                        metrics::counter!("tv_tick_spill_replay_failed_total")
                                            .increment(1);
                                        return outcome;
                                    }
                                }
                                continue;
                            }
                            Err(err) => {
                                error!(
                                    code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                    path = %path.display(),
                                    status,
                                    %err,
                                    "confirmed refused tick spill file could not be moved to quarantine — stopping round"
                                );
                                outcome.files_failed = outcome.files_failed.saturating_add(1);
                                metrics::counter!("tv_tick_spill_replay_failed_total").increment(1);
                                return outcome;
                            }
                        }
                    }
                }
                DeferredQuarantineReason::OverLongLine => {
                    let report = quarantine_report(
                        &path,
                        view,
                        drained,
                        0,
                        pq.file_len_at_start.max(file_len),
                    );
                    match quarantine_spill_file(dir, &path) {
                        Ok(moved) => {
                            outcome.bytes_replayed =
                                outcome.bytes_replayed.saturating_add(pq.landed_this_round);
                            metrics::counter!("tv_tick_spill_replayed_bytes_total")
                                .increment(pq.landed_this_round);
                            if is_held_cas_file {
                                error!(
                                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                    stage = "cas_held_spill_over_long_line",
                                    path = %moved.display(),
                                    bytes = report.len_now,
                                    confirmed_through = report.confirmed_through,
                                    acked_through = report.acked_through,
                                    unreplayed_bytes = report.unreplayed_bytes(),
                                    window = REPLAY_STREAM_BUFFER_BYTES,
                                    "CAS-CAPTURE-01: DA-13b confirmed prior chunks; held cas_snapshots spill file contains an over-long line; moved to quarantine"
                                );
                            } else {
                                metrics::counter!(REPLAY_QUARANTINED_COUNTER).increment(1);
                                outcome.files_quarantined =
                                    outcome.files_quarantined.saturating_add(1);
                                error!(
                                    code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                    path = %moved.display(),
                                    bytes = report.len_now,
                                    confirmed_through = report.confirmed_through,
                                    acked_through = report.acked_through,
                                    unreplayed_bytes = report.unreplayed_bytes(),
                                    window = REPLAY_STREAM_BUFFER_BYTES,
                                    "tick spill file contains an over-long line and was moved to \
                                     quarantine after DA-13b confirmation of earlier chunks"
                                );
                            }
                            continue;
                        }
                        Err(err) => {
                            if is_held_cas_file {
                                error!(
                                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                    stage = "cas_held_spill_quarantine_failed",
                                    path = %path.display(),
                                    %err,
                                    "CAS-CAPTURE-01: corrupt held cas_snapshots spill file could not be moved aside; skipping remaining CAS files this round"
                                );
                                cas_streak_stopped = true;
                                continue;
                            }
                            error!(
                                code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                path = %path.display(),
                                %err,
                                "a corrupt tick spill file could not be moved aside — stopping the round"
                            );
                            outcome.files_failed = outcome.files_failed.saturating_add(1);
                            metrics::counter!("tv_tick_spill_replay_failed_total").increment(1);
                            return outcome;
                        }
                    }
                }
            }
        }
        // Start where the last round finished, not at 0. See RESUME_OFFSETS:
        // this is what makes a growing file converge WITHOUT moving bytes or
        // truncating a file the writer still holds open. If the file shrank
        // (replaced or truncated externally), forget the stale offset and
        // restart at 0 rather than clamping to `file_len` and silently wiping it.
        let raw = resume_offset_for(&path);
        let resume_from = if raw > file_len {
            forget_resume_offset(&path);
            0
        } else {
            raw
        };
        // Below this offset a rewound re-send sets nothing aside and counts
        // no refusal again: those were dealt with on the first pass.
        let resend_through = resend_through_for(&path);
        if resume_from == file_len {
            // Fully drained. A file drained while it was live is emptied here
            // once its hour has closed and its acks are confirmed; before
            // audit DA-13b this skip ran first and such a file was never
            // emptied for the life of the process.
            if !writer_may_still_append {
                match std::fs::symlink_metadata(&path).map(|m| (m.file_type().is_file(), m.len())) {
                    Ok((true, len_now)) if len_now == file_len => {
                        let empty_view = fresh_sink_view(view);
                        match empty_drained_closed_file(&path, &empty_view, label, file_len) {
                            EmptyOutcome::Emptied => {
                                info!(
                                    path = %path.display(),
                                    "emptied a drained spill file whose acknowledgements are confirmed"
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
                    Ok((true, len_now)) if len_now < file_len => {
                        forget_resume_offset(&path);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        note_spill_file_unreadable(&path, "spill_recheck_failed", &err);
                        outcome.files_failed = outcome.files_failed.saturating_add(1);
                        return outcome;
                    }
                }
            }
            outcome.files_skipped_empty = outcome.files_skipped_empty.saturating_add(1);
            continue;
        }
        if refusal_pauses.is_paused(&path) {
            outcome.files_kept_refused = outcome.files_kept_refused.saturating_add(1);
            continue;
        }
        // PR AA (owner Quote 51): a spill file holds rows of OLD hours, so
        // it is posted only while no archiver is copying and dropping one of
        // them. Held across each POST and released across inter-chunk pacing
        // sleeps so a waiting archiver is never blocked behind a sleep. An
        // archiver that does not finish within the bounded wait ends the round;
        // the file is kept as it is and offered again next round.
        let Some(quiesce_guard) = quiesce.shared(quiesce_wait).await else {
            crate::archive_quiesce::note_quiesce_held(QuiesceWriter::SpillReplay);
            outcome.files_held_archive_quiesce =
                outcome.files_held_archive_quiesce.saturating_add(1);
            return outcome;
        };
        let mut quiesce_guard = Some(quiesce_guard);
        let mut handle = match open_regular_spill_for_read(&path) {
            Ok(f) => f,
            Err(err) => {
                note_spill_file_unreadable(&path, "spill_open_failed", &err);
                outcome.files_failed = outcome.files_failed.saturating_add(1);
                return outcome;
            }
        };

        if resume_from > 0 {
            use std::io::Seek as _;
            if let Err(err) = handle.seek(std::io::SeekFrom::Start(resume_from)) {
                // Left for the next round rather than re-sent from the start.
                note_spill_file_unreadable(&path, "spill_seek_failed", &err);
                outcome.files_failed = outcome.files_failed.saturating_add(1);
                continue;
            }
        }

        let mut accepted: u64 = 0;
        // Bytes CONSUMED from the file that were deliberately refused by the
        // window filter and therefore never sent. Tracked separately because
        // `accepted` drives the resume offset and so must count every byte we
        // are done with, while `bytes_replayed` reports what actually reached
        // QuestDB. Folding refusals into the success metric would make it
        // claim rows it declined to write -- the class of false-OK this
        // repository has had to withdraw before.
        let mut refused_bytes: u64 = 0;
        // Lines of this file set aside as older than the market-data floor
        // this round: one coded warn per file, after the walk.
        let mut below_floor_lines: u64 = 0;
        let mut failed = false;
        let mut quarantined = false;
        // The HTTP status a whole-file quarantine carried (audit K1).
        let mut quarantined_status: Option<u16> = None;
        // Refused like the files that stopped its group (`refusal_streak`).
        let mut kept_refused = false;
        // The in-session hold began while this round was running.
        let mut held_in_session = false;
        // QuestDB's WAL sink turned suspect while this round was running (DA-13b).
        let mut held_sink_suspect = false;
        // The partition archiver claimed the quiesce lock during a pacing sleep.
        let mut held_archive_quiesce = false;
        let mut deferred_quarantine: Option<DeferredQuarantineReason> = None;
        let mut over_long_line = false;
        // The gated table that held this file (2026-11-07, `ilp_table_gate`).
        let mut held_table: Option<crate::ilp_table_gate::GatedTable> = None;
        // At least one chunk of this file got a 2xx this round (audit
        // DA-13b): the ack is stamped so the empty-out can wait for it to be
        // confirmed.
        let mut acked = false;
        // STREAMING WINDOW STATE.
        //
        // `carry` is the partial line at the FRONT of the buffer, kept from
        // the previous fill. It is the entire mechanism that keeps an ILP line
        // whole across a read boundary: a chunk boundary landing mid-line
        // hands QuestDB half a row and starts the next body with the other
        // half, corrupting TWO rows rather than splitting one.
        if buf.is_empty() {
            buf.resize(REPLAY_STREAM_BUFFER_BYTES, 0);
        }
        let mut carry: usize = 0;
        let mut eof = false;
        'file: while !eof || carry > 0 {
            use std::io::Read as _;
            let cap = buf.len();
            let mut filled = carry;
            while !eof && filled < cap {
                match handle.read(&mut buf[filled..cap]) {
                    Ok(0) => eof = true,
                    Ok(n) => filled = filled.saturating_add(n),
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(err) => {
                        warn!(
                            path = %path.display(),
                            %err,
                            offset = accepted,
                            "tick spill replay could not read a spill file — leaving it for the \
                             next round. Nothing already accepted is lost: a re-POST of the same \
                             bytes reproduces the same dedup key, so it upserts onto itself."
                        );
                        failed = true;
                        break 'file;
                    }
                }
            }
            if filled == 0 {
                break;
            }
            // File offset of `buf[0]`: every byte before it has been dealt
            // with this round.
            let window_at = resume_from.saturating_add(accepted);
            // Cut at the LAST unescaped row-ending newline in the window. Everything
            // before it is whole lines; everything after is carried to the next fill.
            let mut cut = match last_row_end(&buf[..filled]) {
                // +1 keeps the newline with the line it terminates, matching
                // `ilp_chunk_ranges`.
                Some(nl) => nl.saturating_add(1),
                // No newline in the FINAL read of a file that grew past the
                // size read at the start of this round, or of one the writer
                // may still append to and that is not yet closed and quiet:
                // that is a line still being written, not a torn one (audit
                // DA-13b). POSTing it would commit the half row (a prefix cut
                // before its timestamp is valid ILP, which QuestDB stamps with
                // its own time) and the next round would resume mid-line and
                // set the other half aside. Leave it unconsumed; the resume
                // offset stays on the last newline and a later round reads
                // the whole line.
                None if eof
                    && (window_at.saturating_add(filled as u64) > file_len
                        || (writer_may_still_append && !tail_torn_for_good)) =>
                {
                    break 'file;
                }
                // No newline in the FINAL read of a closed, quiet file: a tail
                // torn for good by a crash or a full disk mid-append. It is
                // NEVER POSTed (audit DA-13b review): a fragment cut before
                // its timestamp is valid ILP, which QuestDB would stamp with
                // its own time, a fabricated row. It is set aside whole in
                // `<file>.rejected-lines`, counted on the paged rejected-lines
                // counter like any other line kept out of the database
                // (2026-10-13 (DA-13b review); before, only on a local
                // counter), and the file moves past it. If the rescue that
                // wrote it failed, its frames read unapplied and the WAL still
                // holds the true rows; if the write was only stalled and later
                // completed, the row is in neither, which is why it is paged.
                None if eof => {
                    let len = filled as u64;
                    let to = window_at.saturating_add(len);
                    // Wave-32 F12: skip ONLY `[window_at .. to.min(resend_through)]`
                    // and quarantine/count/log `[window_at.max(resend_through) .. to]`
                    // whenever `to > resend_through`.
                    if to > resend_through {
                        let fresh_from = window_at.max(resend_through);
                        let skip_bytes =
                            usize::try_from(fresh_from.saturating_sub(window_at)).unwrap_or(filled);
                        let fresh_len = to.saturating_sub(fresh_from);
                        match set_aside_rejected_lines(
                            dir,
                            &path,
                            &buf[..filled],
                            std::slice::from_ref(&(skip_bytes..filled)),
                        ) {
                            Ok(_) => {
                                if is_held_cas_file {
                                    error!(
                                        code = ErrorCode::CasCapture01Anomaly.code_str(),
                                        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                        stage = "cas_held_spill_torn_tail",
                                        path = %path.display(),
                                        offset = fresh_from,
                                        bytes = fresh_len,
                                        "CAS-CAPTURE-01: set aside torn last line of held cas_snapshots spill file into quarantine without paging tick-spill alarms"
                                    );
                                } else {
                                    metrics::counter!(
                                        SPILL_REPLAY_TORN_TAIL_COUNTER,
                                        "dir" => label
                                    )
                                    .increment(1);
                                    metrics::counter!(
                                        REPLAY_LINES_REJECTED_COUNTER,
                                        "dir" => label
                                    )
                                    .increment(1);
                                    outcome.lines_set_aside =
                                        outcome.lines_set_aside.saturating_add(1);
                                    error!(
                                        code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                        source = "spill_torn_tail",
                                        path = %path.display(),
                                        offset = fresh_from,
                                        bytes = fresh_len,
                                        "the last line of a closed spill file is cut short (a crash \
                                         or a full disk during the append). It is NOT sent, because \
                                         QuestDB would store a cut row at its own time; it is kept \
                                         in quarantine as <file>.rejected-lines and is not in the \
                                         database from this file. If the rescue that wrote it \
                                         failed, the WAL still holds the rows; if a stalled write \
                                         completed later, this row is in neither, and its bytes \
                                         are kept here."
                                    );
                                }
                            }
                            Err(err) => {
                                warn!(
                                    path = %path.display(),
                                    %err,
                                    "the torn last line of a spill file could NOT be written to \
                                     quarantine — the file is kept intact and retried next round"
                                );
                                failed = true;
                                break 'file;
                            }
                        }
                    }
                    accepted = accepted.saturating_add(len);
                    refused_bytes = refused_bytes.saturating_add(len);
                    break 'file;
                }
                // No newline in a FULL buffer with more file behind it. At
                // 32 MiB that is not a long line, it is a torn file.
                //
                // ⚠ HONEST DIFFERENCE from the pre-streaming code, corrected
                // 2026-09-03 after a review caught the claim. An earlier
                // version of this comment said POSTing the window was
                // "byte-for-byte what this function did before streaming".
                // It is NOT. `ilp_chunk_ranges` scans FORWARD and emits an
                // over-long line WHOLE in one body; this cuts at the buffer
                // edge and sends the remainder as a separate body — the
                // split-a-row-across-two-POSTs failure the carry mechanism
                // above exists to prevent.
                //
                // FIXED 2026-09-03 (it was previously accepted-and-noted).
                // Splitting is not merely different, it is DANGEROUS: a
                // truncated ILP line that happens to be missing only its
                // trailing timestamp is still syntactically valid, so QuestDB
                // accepts it and stamps its own time. Half a row committed at
                // the wrong timestamp is worse than either a whole row or no
                // row, and the second half then quarantines the file anyway.
                //
                // A 32 MiB single line is not a legitimate ILP row from any
                // writer here (the depth writer's rows are ~120 bytes), so
                // this arm means the file is corrupt. Refuse it: quarantine
                // preserves every byte on disk for salvage and lets the rest
                // of the backlog drain, which is strictly better than
                // committing a fabricated row.
                None => {
                    over_long_line = true;
                    break 'file;
                }
            };
            // A rewound re-send: end this window exactly at `resend_through`
            // (a line boundary, it was a resume offset) so no chunk straddles
            // it, and every chunk is wholly a repeat or wholly new (the
            // repeat flag only labels the log lines; see below).
            if window_at < resend_through {
                let to_mark = usize::try_from(resend_through - window_at).unwrap_or(usize::MAX);
                if to_mark > 0 && to_mark < cut && is_row_end(&buf[..filled], to_mark - 1) {
                    cut = to_mark;
                }
            }
            let carried = filled.saturating_sub(cut);
            for range in ilp_chunk_ranges(&buf[..cut], REPLAY_MAX_CHUNK_BYTES) {
                if fresh_sink_view(view).suspect {
                    held_sink_suspect = true;
                    break 'file;
                }
                if hold_began() {
                    held_in_session = true;
                    break 'file;
                }
                // A chunk below `resend_through` was dealt with on an earlier
                // pass. Its refusals are STILL set aside and counted
                // (2026-10-13 (DA-13b review)): the rewind exists because the
                // first pass's 2xx may have come from a suspended table, so a
                // line refused now may never have been kept. The flag only
                // tells the log line the row may already be in quarantine.
                // Honest limit: a line refused on both passes is kept twice
                // and counted twice on the paged counter (errs loud, never
                // drops a row).
                let repeat = window_at.saturating_add(range.start as u64) < resend_through;
                let raw = &buf[range];
                // `len` counts the bytes CONSUMED from the file, not the bytes
                // sent: it drives the resume offset, so a refused line must
                // still advance it or the round would re-read the same bytes
                // forever and never converge.
                let len = raw.len() as u64;
                // The ensure gate BEFORE anything else (2026-11-07,
                // `ilp_table_gate`): a row for a table this process has not
                // ensured would let QuestDB auto-create that table with its
                // timestamp named `timestamp`. Hold the file here, before the
                // floor and window steps set anything aside or count it, so
                // the next round sees this chunk exactly as it is now.
                //
                // B1 review 4 (2026-11-13): a tick rescue file (`ticks-*.ilp`)
                // can hold `tick_quotes` / `feed_aux_packets` rows beside its
                // ticks (every rescue route but the writer's set-aside writes
                // the whole staged batch). Holding the whole file for one of
                // those tables kept every tick after that row out of QuestDB
                // until the table was repaired by hand. When `ticks` itself is
                // ensured, the held table's lines are moved to that table's
                // own held file and the rest of the chunk is posted.
                type PendingHeldSplit = (
                    crate::ilp_table_gate::GatedTable,
                    String,
                    Vec<(crate::ilp_table_gate::GatedTable, Vec<u8>)>,
                    u64,
                );
                let mut split_kept: Option<Vec<u8>> = None;
                let mut pending_held: Option<PendingHeldSplit> = None;
                if let Some(table) =
                    crate::ilp_table_gate::first_unensured_in_lines(raw, view.ensured_tables)
                {
                    match plan_unensured_split(&path, raw, view.ensured_tables) {
                        HeldPlan::HoldWholeFile => {
                            held_table = Some(table);
                            break 'file;
                        }
                        HeldPlan::Split {
                            kept,
                            rest,
                            moved,
                            lines,
                        } => {
                            if let Err(err) = preflight_held_targets(dir, &rest, &moved) {
                                // B1 review 5: held, not failed. A failed move
                                // (full disk, an unwritable held-file path) used
                                // to stop the whole round, so every spill file
                                // behind this one waited too. It is held exactly
                                // as before B1 (the file and its offset are kept,
                                // the round moves on to the next file).
                                warn!(
                                    code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                    source = "spill_held_lines_set_aside_failed",
                                    path = %path.display(),
                                    table = table.name(),
                                    %err,
                                    "tick spill rows for a table not yet created with its keys \
                                     could NOT be moved to their own held file; the spill file is \
                                     held intact and retried next round, nothing from this chunk \
                                     is posted, and the next spill file is still replayed"
                                );
                                held_table = Some(table);
                                break 'file;
                            }
                            split_kept = Some(kept);
                            pending_held = Some((table, rest, moved, lines));
                        }
                    }
                }
                let raw_for_floor: &[u8] = split_kept.as_deref().unwrap_or(raw);
                // The market-data floor FIRST (live audit F2/F5/F6,
                // 2026-10-29): the window filter judges the time of day only,
                // so after a wipe a file holding rows from earlier days was
                // replayed in full. A line older than the floor is kept in
                // `quarantine/<file>.below-floor-lines` and never posted.
                // Side-file appends (both held and below-floor) are deferred
                // until this chunk is actually consumed (empty, HTTP 2xx, or
                // per-line isolation), so a transient 503/timeout retry never
                // duplicates side-file bytes or counters. With no floor this
                // borrows `raw_for_floor`.
                let floor_kept =
                    split_below_floor(raw_for_floor, floor_ist_nanos, &mut below_floor);
                let raw: &[u8] = &floor_kept;
                // The depth spill is ARRIVAL-clocked (see the CLOCK CHOICE note in
                // `line_is_positively_out_of_window`); every other spill dir is
                // exchange-clocked. Deciding it HERE, from the dir being drained,
                // is what keeps replay in agreement with the writer that spilled it.
                // ⚠ CHANGED 2026-10-13 (top_volume spill plan item 5): chosen by
                // `replay_policy_for_dir`; the top_volume folder gets no filter.
                let (chunk, refused_lines) =
                    retain_lines_for_window(raw, replay_policy_for_dir(dir).window);
                let chunk_refused = len.saturating_sub(chunk.len() as u64);
                // Commits deferred held-table and below-floor side-file writes
                // once the chunk is consumed (empty, HTTP 2xx, or isolated).
                enum SideFileCommitErr {
                    Held(crate::ilp_table_gate::GatedTable),
                    BelowFloor,
                }
                type SideFileCommit = (Vec<(PathBuf, u64, bool)>, u64, u64);
                let mut commit_deferred_side_files =
                    || -> Result<SideFileCommit, SideFileCommitErr> {
                        let mut committed: Vec<(PathBuf, u64, bool)> = Vec::new();
                        let mut held_lines = 0u64;
                        let mut bf_lines = 0u64;
                        if let Some((table, rest, moved, lines)) = pending_held.take() {
                            match commit_unensured_split_tracked(dir, &rest, &moved) {
                                Ok(targets) => {
                                    committed.extend(targets);
                                    held_lines = lines;
                                }
                                Err(err) => {
                                    warn!(
                                        code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                        source = "spill_held_lines_set_aside_failed",
                                        path = %path.display(),
                                        table = table.name(),
                                        %err,
                                        "tick spill rows for a table not yet created with its keys \
                                         could NOT be moved to their own held file; the spill file is \
                                         held intact and retried next round, nothing from this chunk \
                                         is posted, and the next spill file is still replayed"
                                    );
                                    return Err(SideFileCommitErr::Held(table));
                                }
                            }
                        }
                        if !below_floor.is_empty() {
                            match set_aside_lines_with_suffix_tracked(
                                dir,
                                &path,
                                raw_for_floor,
                                &below_floor,
                                BELOW_FLOOR_LINES_SUFFIX,
                            ) {
                                Ok((_, bf_path, bf_pre_len, bf_created)) => {
                                    committed.push((bf_path, bf_pre_len, bf_created));
                                    bf_lines = below_floor.len() as u64;
                                }
                                Err(err) => {
                                    rollback_side_file_appends(&committed);
                                    warn!(
                                        code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                        source = "spill_below_floor_set_aside_failed",
                                        path = %path.display(),
                                        %err,
                                        "spill lines older than the market-data floor could NOT be \
                                         written to quarantine — the file is kept intact and retried \
                                         next round; nothing from this chunk is posted"
                                    );
                                    return Err(SideFileCommitErr::BelowFloor);
                                }
                            }
                        }
                        Ok((committed, held_lines, bf_lines))
                    };
                let record_side_file_counts =
                    |held_lines: u64,
                     bf_lines: u64,
                     outcome: &mut SpillReplayOutcome,
                     below_floor_lines: &mut u64| {
                        if bf_lines > 0 {
                            metrics::counter!(
                                crate::market_data_floor::SPILL_REPLAY_BELOW_FLOOR_COUNTER,
                                "dir" => dir_label(dir),
                                "unit" => "line"
                            )
                            .increment(bf_lines);
                            *below_floor_lines = below_floor_lines.saturating_add(bf_lines);
                            outcome.lines_below_floor =
                                outcome.lines_below_floor.saturating_add(bf_lines);
                        }
                        if held_lines > 0 {
                            metrics::counter!(SPILL_LINES_MOVED_TO_HELD_FILE_COUNTER)
                                .increment(held_lines);
                            outcome.lines_moved_to_held_file =
                                outcome.lines_moved_to_held_file.saturating_add(held_lines);
                        }
                    };
                // Counted on a re-send too (2026-10-13 (DA-13b review)): a
                // re-send must never drop a line without a count, whatever
                // the first pass did with it. The verdict depends only on the
                // line and this binary's session windows, so within one
                // process the first pass refused (and counted) the same lines;
                // they are then counted twice (errs loud).
                if refused_lines > 0 {
                    metrics::counter!(
                        "tv_spill_replay_rows_out_of_window_refused_total",
                        "dir" => dir_label(dir)
                    )
                    .increment(refused_lines);
                    warn!(
                        code = ErrorCode::StorageGapTickDedupSegment.code_str(),
                        refused_lines,
                        resent = repeat,
                        path = %path.display(),
                        "spill replay REFUSED lines whose ILP timestamp is a plausible epoch \
                         OUTSIDE every open window. These are rows a pre-gate binary spilled; \
                         the gate now lives in the writers, so anything spilled after \
                         2026-09-05 is already in window. The refusal is deliberate and is NOT \
                         tick loss: the row would have been refused at the writer too -- \
                         judged on the SAME clock the writer used, arrival for the depth \
                         spill and exchange for the rest. Note \
                         the file is still DRAINED -- a fully-refused closed file is truncated \
                         like any other, because leaving it would re-refuse the same bytes \
                         every round forever. A torn or unparseable stamp is never judged; it \
                         is POSTed and QuestDB decides."
                    );
                }
                if chunk.is_empty() {
                    match commit_deferred_side_files() {
                        Ok((_, held_lines, bf_lines)) => {
                            record_side_file_counts(
                                held_lines,
                                bf_lines,
                                &mut outcome,
                                &mut below_floor_lines,
                            );
                        }
                        Err(err) => {
                            match err {
                                SideFileCommitErr::Held(table) => held_table = Some(table),
                                SideFileCommitErr::BelowFloor => failed = true,
                            }
                            break 'file;
                        }
                    }
                    // Every line in this chunk was held, below floor, or out of window.
                    // Nothing to POST, and the bytes are consumed: count them accepted so
                    // the resume offset advances past them.
                    refused_bytes = refused_bytes.saturating_add(chunk_refused);
                    accepted = accepted.saturating_add(len);
                    continue;
                }
                // PR12 rate cap: space consecutive chunks in live replay rounds
                // so draining a multi-GB backlog cannot saturate QuestDB disk I/O.
                // Release the archive quiesce shared guard across the sleep so a
                // waiting archiver can proceed immediately without waiting out
                // the pace timer.
                if let Some(pace) = inter_chunk_pace_duration(view.live, chunks_posted) {
                    quiesce_guard = None;
                    tokio::time::sleep(pace).await;
                    match quiesce.shared(quiesce_wait).await {
                        Some(g) => quiesce_guard = Some(g),
                        None => {
                            held_archive_quiesce = true;
                            break 'file;
                        }
                    }
                    if fresh_sink_view(view).suspect {
                        held_sink_suspect = true;
                        break 'file;
                    }
                    if hold_began() {
                        held_in_session = true;
                        break 'file;
                    }
                }
                chunks_posted = chunks_posted.saturating_add(1);
                // `Bytes` so line isolation below can re-POST slices of the
                // same chunk without copying it (a refcount clone, O(1)).
                let chunk = bytes::Bytes::from(chunk);
                let sent = chunk.clone();
                let pre_ep = fresh_sink_view(view).suspect_episodes;
                match client.post(url).body(chunk).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        match commit_deferred_side_files() {
                            Ok((_, held_lines, bf_lines)) => {
                                record_side_file_counts(
                                    held_lines,
                                    bf_lines,
                                    &mut outcome,
                                    &mut below_floor_lines,
                                );
                            }
                            Err(err) => {
                                match err {
                                    SideFileCommitErr::Held(table) => held_table = Some(table),
                                    SideFileCommitErr::BelowFloor => failed = true,
                                }
                                break 'file;
                            }
                        }
                        refused_bytes = refused_bytes.saturating_add(chunk_refused);
                        accepted = accepted.saturating_add(len);
                        acked = true;
                        if is_held_cas_file {
                            let post = fresh_sink_view(view);
                            if !post.suspect && post.suspect_episodes == pre_ep {
                                reset_cas_held_quarantine_streak();
                            }
                        }
                    }
                    Ok(resp) => {
                        let status = resp.status().as_u16();
                        if is_permanent_refusal(status) {
                            let group_refused =
                                !is_held_cas_file && refusal_streak::stopped_for(&path, status);
                            // PR17: a torn or malformed LINE must not cost the
                            // whole file. Find the refused lines, keep them in
                            // quarantine, and carry on with the rest; only a
                            // refusal no single line explains falls through
                            // to quarantining the file.
                            // While the table is refused, rows an earlier
                            // round landed prove nothing about these lines.
                            match isolate_refused_lines(
                                client,
                                url,
                                &sent,
                                (resume_from > 0 && !group_refused) || acked,
                            )
                            .await
                            {
                                LineIsolation::Isolated(rejected) => {
                                    let rejected_bytes: u64 =
                                        rejected.iter().map(|r| r.len() as u64).sum();
                                    let (committed, held_lines, bf_lines) =
                                        match commit_deferred_side_files() {
                                            Ok(v) => v,
                                            Err(err) => {
                                                match err {
                                                    SideFileCommitErr::Held(table) => {
                                                        held_table = Some(table);
                                                    }
                                                    SideFileCommitErr::BelowFloor => failed = true,
                                                }
                                                break 'file;
                                            }
                                        };
                                    // Kept and counted on a re-send too (see
                                    // `repeat` above): a duplicate line in
                                    // quarantine is harmless, a dropped row
                                    // is not.
                                    match set_aside_rejected_lines(dir, &path, &sent, &rejected) {
                                        Ok(_) => {
                                            record_side_file_counts(
                                                held_lines,
                                                bf_lines,
                                                &mut outcome,
                                                &mut below_floor_lines,
                                            );
                                            let lines = rejected.len() as u64;
                                            outcome.lines_set_aside =
                                                outcome.lines_set_aside.saturating_add(lines);
                                            if is_held_cas_file {
                                                error!(
                                                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                                                    severity = ErrorCode::CasCapture01Anomaly
                                                        .severity()
                                                        .as_str(),
                                                    stage = "cas_held_spill_lines_rejected",
                                                    path = %path.display(),
                                                    status,
                                                    lines,
                                                    bytes = rejected_bytes,
                                                    resent = repeat,
                                                    "CAS-CAPTURE-01: QuestDB refused held cas_snapshots spill line(s); quarantined aside without paging tick spill alarms"
                                                );
                                            } else {
                                                metrics::counter!(
                                                    REPLAY_LINES_REJECTED_COUNTER,
                                                    "dir" => dir_label(dir)
                                                )
                                                .increment(lines);
                                                error!(
                                                    code = ErrorCode::TickSpill01FileQuarantined
                                                        .code_str(),
                                                    path = %path.display(),
                                                    status,
                                                    lines,
                                                    bytes = rejected_bytes,
                                                    resent = repeat,
                                                    "QuestDB refused single lines in a spill chunk \
                                                     (a torn or malformed row). They are kept in \
                                                     quarantine as <file>.rejected-lines and are \
                                                     NOT in the database; every other row of the \
                                                     chunk was accepted and the drain carries on \
                                                     with the rest of the file. resent=true: the \
                                                     chunk was sent again after a QuestDB \
                                                     suspicion episode, so a line may be kept \
                                                     twice."
                                                );
                                            }
                                            let chunk_accepted_bytes = u64::try_from(sent.len())
                                                .unwrap_or(u64::MAX)
                                                .saturating_sub(rejected_bytes);
                                            refused_bytes = refused_bytes
                                                .saturating_add(chunk_refused)
                                                .saturating_add(rejected_bytes);
                                            accepted = accepted.saturating_add(len);
                                            if chunk_accepted_bytes > 0 {
                                                acked = true;
                                                if is_held_cas_file {
                                                    let post = fresh_sink_view(view);
                                                    if !post.suspect
                                                        && post.suspect_episodes == pre_ep
                                                    {
                                                        reset_cas_held_quarantine_streak();
                                                    }
                                                }
                                            }
                                            continue;
                                        }
                                        Err(err) => {
                                            // Wave 44 H3: roll back every earlier side-file append
                                            // (`held-*` AND `.below-floor-lines`) before failing
                                            // the chunk so the next retry never duplicates rows.
                                            rollback_side_file_appends(&committed);
                                            warn!(
                                                path = %path.display(),
                                                status,
                                                %err,
                                                "spill lines QuestDB refused could NOT be \
                                                 written to quarantine — the file is kept \
                                                 intact and retried next round. The rows \
                                                 already accepted are re-POSTed then, \
                                                 idempotently."
                                            );
                                            failed = true;
                                            break 'file;
                                        }
                                    }
                                }
                                LineIsolation::Transient => {
                                    warn!(
                                        path = %path.display(),
                                        status,
                                        "QuestDB stopped answering while the refused lines of \
                                         a spill chunk were being isolated — the file is kept \
                                         intact and retried next round"
                                    );
                                    failed = true;
                                    break 'file;
                                }
                                LineIsolation::WholeFile => {}
                            }
                            // The payload is wrong, not the server. Retrying can
                            // never change a malformed byte, and the round-stops-
                            // on-failure rule below would strand every file behind
                            // this one — which is exactly what stranded 1,662,318
                            // intact ticks on 2026-08-25. Set it aside and keep
                            // going.
                            // Audit DA-13b (C11, and its review): the chunks
                            // before this one were acknowledged, but only the
                            // rows before `confirmed_through` are CONFIRMED in
                            // the database; acks after it (this round's, and
                            // any not yet past two clean probes and the
                            // durability lag) can come from a suspended table
                            // that never applies them. Read before the move,
                            // which forgets the offset and the acks, and with
                            // the length as it is NOW (a live file grows
                            // while it is read).
                            let report =
                                quarantine_report(&path, view, resume_from, accepted, file_len);
                            let landed_this_round = accepted.saturating_sub(refused_bytes);
                            // Wave-25: status-aware streak check + one-file lookahead probe
                            // (matching `audit_spill.rs`) so 4 consecutive poison CAS files
                            // never permanently wedge valid CAS files behind them.
                            if is_held_cas_file && cas_held_quarantine_streak_stopped_for(status) {
                                if !cas_probed_past_head {
                                    cas_probed_past_head = true;
                                    warn!(
                                        path = %path.display(),
                                        status,
                                        "held cas_snapshots canary still refused; probing one file past head before pausing CAS replay"
                                    );
                                    break 'file;
                                }
                                cas_streak_stopped = true;
                                error!(
                                    code = ErrorCode::CasCapture01Anomaly.code_str(),
                                    severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                    stage = "cas_held_spill_replay_stopped",
                                    path = %path.display(),
                                    status,
                                    "CAS-CAPTURE-01: held cas_snapshots canary still refused; leaving remaining CAS spill files intact while sibling spills continue"
                                );
                                break 'file;
                            }
                            if group_refused {
                                kept_refused = true;
                                if refusal_pauses.note_kept(&path) {
                                    metrics::counter!("tv_tick_spill_replay_failed_total")
                                        .increment(1);
                                    error!(
                                        code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                        source = "spill_table_still_refused",
                                        path = %path.display(),
                                        status,
                                        "QuestDB still refuses this table with the status that stopped \
                                         an earlier round. Its spill files stay in place, none is set \
                                         aside, and they are tried again next round; fix the table or \
                                         the endpoint."
                                    );
                                }
                                break 'file;
                            }
                            // Wave-32 F07: defer whole-file quarantine whenever earlier
                            // chunks were accepted this round or remain unconfirmed,
                            // so a suspicion episode before 2 clean probes + durability
                            // lag rewinds to `confirmed_through` instead of quarantining
                            // the only copy of unconfirmed chunks.
                            if accepted > 0 || has_unconfirmed_ack_at(&path, view) {
                                deferred_quarantine =
                                    Some(DeferredQuarantineReason::Refused { status });
                                break 'file;
                            }
                            match quarantine_spill_file(dir, &path) {
                                Ok(moved) => {
                                    outcome.bytes_replayed =
                                        outcome.bytes_replayed.saturating_add(landed_this_round);
                                    metrics::counter!("tv_tick_spill_replayed_bytes_total")
                                        .increment(landed_this_round);
                                    if is_held_cas_file {
                                        error!(
                                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                                            stage = "cas_held_spill_quarantined",
                                            path = %moved.display(),
                                            status,
                                            bytes = report.len_now,
                                            confirmed_through = report.confirmed_through,
                                            acked_through = report.acked_through,
                                            unreplayed_bytes = report.unreplayed_bytes(),
                                            "CAS-CAPTURE-01: held cas_snapshots spill file permanently refused by QuestDB and moved to quarantine without paging tick-spill alarms"
                                        );
                                    } else {
                                        metrics::counter!(REPLAY_QUARANTINED_COUNTER).increment(1);
                                        outcome.files_quarantined =
                                            outcome.files_quarantined.saturating_add(1);
                                        error!(
                                            code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                                            path = %moved.display(),
                                            status,
                                            bytes = report.len_now,
                                            confirmed_through = report.confirmed_through,
                                            acked_through = report.acked_through,
                                            unreplayed_bytes = report.unreplayed_bytes(),
                                            "tick spill file PERMANENTLY refused by QuestDB and moved to \
                                             quarantine so the rest of the backlog can drain. Rows before \
                                             byte confirmed_through are confirmed in the database. Rows \
                                             from confirmed_through to acked_through were acknowledged \
                                             but not yet confirmed (a suspended table acknowledges \
                                             without applying), so treat them as NOT in the database, \
                                             like the rest of the file. Most of the file is usually \
                                             salvageable — filter to well-formed lines and re-POST from \
                                             confirmed_through, which is safe to repeat because the \
                                             ticks dedup key carries capture_seq."
                                        );
                                    }
                                    // Deliberately NOT `failed = true`: this file
                                    // is dealt with, and the whole point is that
                                    // the queue keeps moving.
                                    quarantined = true;
                                    quarantined_status = Some(status);
                                    break 'file;
                                }
                                Err(err) => {
                                    // Could not set it aside. Treat as transient
                                    // rather than skipping it — a file that stays
                                    // in place while being reported as handled
                                    // would make the queue look drained when it
                                    // is not.
                                    warn!(
                                        path = %path.display(),
                                        status,
                                        %err,
                                        "tick spill file was permanently refused but could NOT be \
                                         moved to quarantine — left in place and retried, so the \
                                         backlog behind it is still blocked"
                                    );
                                    failed = true;
                                    break 'file;
                                }
                            }
                        }
                        warn!(
                            path = %path.display(),
                            status,
                            "tick spill replay was refused by QuestDB — the file is kept intact and \
                             retried next round"
                        );
                        failed = true;
                        break 'file;
                    }
                    Err(err) => {
                        warn!(
                            path = %path.display(),
                            error_kind = %describe_send_error(&err),
                            "tick spill replay could not reach QuestDB — the file is kept intact and \
                             retried next round"
                        );
                        failed = true;
                        break 'file;
                    }
                }
            }
            // Carry the partial tail to the front for the next fill.
            carry = carried;
            if carry > 0 {
                buf.copy_within(cut..filled, 0);
            }
        }

        // One coded warn per file for the lines the market-data floor kept
        // out (live audit F2/F5/F6, 2026-10-29).
        if below_floor_lines > 0 {
            warn!(
                code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                source = "spill_below_market_data_floor",
                path = %path.display(),
                lines = below_floor_lines,
                floor_unix_nanos = view.market_data_floor_unix_nanos.unwrap_or_default(),
                "spill replay set aside lines whose row timestamp is OLDER than the \
                 market-data floor (the last reset). They are NOT posted: they are kept, \
                 byte for byte, in quarantine as <file>.below-floor-lines, so a wipe is not \
                 undone by an old spill file."
            );
        }

        if over_long_line && (accepted > 0 || has_unconfirmed_ack_at(&path, view)) {
            deferred_quarantine = Some(DeferredQuarantineReason::OverLongLine);
        }

        if let Some(reason) = deferred_quarantine {
            let drained_to = resume_from.saturating_add(accepted);
            let landed_this_round = accepted.saturating_sub(refused_bytes);
            let post_view = if view.live {
                SpillSinkView::current()
            } else {
                *view
            };
            if post_view.suspect || post_view.suspect_episodes != view.suspect_episodes {
                let confirmed = confirmed_through_for(&path, &post_view, resume_from);
                rewind_unconfirmed_to(&path, confirmed, drained_to, label);
                warn!(
                    path = %path.display(),
                    confirmed_through = confirmed,
                    drained_to,
                    "QuestDB turned suspect before deferred whole-file quarantine could settle; rewinding to confirmed_through"
                );
                outcome.files_failed = outcome.files_failed.saturating_add(1);
                metrics::counter!("tv_tick_spill_replay_failed_total").increment(1);
                return outcome;
            }
            if accepted > 0 {
                note_spill_ack(&path, &post_view, resume_from, drained_to);
                record_resume_offset(&path, drained_to);
            }
            set_pending_quarantine(
                &path,
                PendingQuarantine {
                    reason,
                    resume_from,
                    accepted_this_round: accepted,
                    landed_this_round,
                    file_len_at_start: file_len,
                },
            );
            outcome.files_awaiting_confirm = outcome.files_awaiting_confirm.saturating_add(1);
            continue;
        }

        if over_long_line {
            // A line longer than the whole read window means a corrupt file,
            // not a long row. Set it aside INTACT rather than sending half of
            // it: quarantine preserves every byte for salvage and lets the
            // backlog behind it drain, while a split row can be silently
            // accepted with a server-assigned timestamp.
            // Same accounting as the whole-file refusal above (audit DA-13b
            // review): read before the move, which forgets the offset and
            // the acks.
            let report = quarantine_report(&path, view, resume_from, accepted, file_len);
            let landed_this_round = accepted.saturating_sub(refused_bytes);
            match quarantine_spill_file(dir, &path) {
                Ok(moved) => {
                    outcome.bytes_replayed =
                        outcome.bytes_replayed.saturating_add(landed_this_round);
                    metrics::counter!("tv_tick_spill_replayed_bytes_total")
                        .increment(landed_this_round);
                    if is_held_cas_file {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "cas_held_spill_over_long_line",
                            path = %moved.display(),
                            bytes = report.len_now,
                            confirmed_through = report.confirmed_through,
                            acked_through = report.acked_through,
                            unreplayed_bytes = report.unreplayed_bytes(),
                            window = REPLAY_STREAM_BUFFER_BYTES,
                            "CAS-CAPTURE-01: held cas_snapshots spill file contains an over-long line; moved to quarantine without paging tick-spill alarms"
                        );
                    } else {
                        metrics::counter!(REPLAY_QUARANTINED_COUNTER).increment(1);
                        outcome.files_quarantined = outcome.files_quarantined.saturating_add(1);
                        error!(
                            code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                            path = %moved.display(),
                            bytes = report.len_now,
                            confirmed_through = report.confirmed_through,
                            acked_through = report.acked_through,
                            unreplayed_bytes = report.unreplayed_bytes(),
                            window = REPLAY_STREAM_BUFFER_BYTES,
                            "tick spill file contains a line longer than the entire read window, \
                             which no writer here produces — the file is corrupt. Moved to \
                             quarantine with every byte intact rather than POSTing a partial row, \
                             which QuestDB can accept with its own timestamp. Rows before byte \
                             confirmed_through are confirmed in the database; rows from \
                             confirmed_through to acked_through were acknowledged but not yet \
                             confirmed, so treat them, and the rest of the file, as NOT in the \
                             database. Salvage by filtering to well-formed lines and re-POSTing \
                             from confirmed_through, which is safe to repeat because the ticks \
                             dedup key carries capture_seq."
                        );
                    }
                    continue;
                }
                Err(err) => {
                    if is_held_cas_file {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "cas_held_spill_quarantine_failed",
                            path = %path.display(),
                            %err,
                            "CAS-CAPTURE-01: corrupt held cas_snapshots spill file could not be moved aside; skipping remaining CAS files this round"
                        );
                        cas_streak_stopped = true;
                        continue;
                    }
                    error!(
                        code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                        path = %path.display(),
                        %err,
                        "a corrupt tick spill file could not be moved aside — stopping the \
                         round rather than reporting a queue as drained while it is not"
                    );
                    outcome.files_failed = outcome.files_failed.saturating_add(1);
                    metrics::counter!("tv_tick_spill_replay_failed_total").increment(1);
                    return outcome;
                }
            }
        }

        if is_held_cas_file && cas_streak_stopped {
            continue;
        }

        if quarantined {
            // Audit K1: three files in a row refused with the same status is
            // the server refusing everything, not a poison file. Stop the
            // round so the rest of the backlog stays waiting for a fix
            // instead of being set aside one file at a time.
            // Wave-22/23: `held-cas_snapshots-*` uses its own persistent
            // cross-round streak AND only skips remaining CAS files (never
            // `return outcome;`, so sibling `held-feed_aux_packets-*` and
            // `held-tick_quotes-*` keep draining!).
            if let Some(status) = quarantined_status {
                if is_held_cas_file {
                    let (tripped, count) = record_cas_held_quarantine_streak(status);
                    if tripped {
                        error!(
                            code = ErrorCode::CasCapture01Anomaly.code_str(),
                            severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                            stage = "cas_held_spill_replay_stopped",
                            dir = %dir.display(),
                            status,
                            files_in_a_row = count,
                            "CAS-CAPTURE-01: paused held cas_snapshots spill replay after consecutive refusals while allowing sibling spill files to continue"
                        );
                        cas_streak_stopped = true;
                    }
                    continue;
                }
                let (tripped, files_in_a_row) = refusal_streak::record(&path, status);
                if tripped {
                    error!(
                        code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                        dir = %dir.display(),
                        status,
                        files_in_a_row,
                        "spill replay STOPPED: consecutive files were all refused by QuestDB with the \
                         same status, which means QuestDB is refusing every file (for example a \
                         schema change), not that each file is bad. The remaining files are kept \
                         waiting and retried next round; fix the table or the endpoint."
                    );
                    // Counted as a failed round, like any other stop, so the
                    // caller does not read the round as drained (the framed depth
                    // pass, for one, runs only after a round with no failure).
                    outcome.files_failed = outcome.files_failed.saturating_add(1);
                    metrics::counter!("tv_tick_spill_replay_failed_total").increment(1);
                    return outcome;
                }
            }
            // Moved aside, not drained. Continue to the NEXT file — the whole
            // reason this branch exists is that the backlog behind a poison
            // file is usually intact and just needs to be attempted.
            continue;
        }
        drop(quiesce_guard);
        let post = fresh_sink_view(view);
        if !post.suspect && post.suspect_episodes == file_pre_ep {
            if is_held_cas_file {
                if acked && accepted > refused_bytes {
                    reset_cas_held_quarantine_streak();
                }
            } else if acked && accepted > refused_bytes {
                // Only rows QuestDB took end the streak: a file that failed,
                // was held or had nothing to send says nothing about the table.
                refusal_streak::reset(&path);
            }
        }

        // Audit DA-13b: stamp the acks of this file so its empty-out waits
        // until they are confirmed, and so a suspicion episode after them
        // rewinds it.
        if acked {
            let ack_view = SpillSinkView {
                suspect_episodes: file_pre_ep,
                ..post
            };
            note_spill_ack(
                &path,
                &ack_view,
                resume_from,
                resume_from.saturating_add(accepted),
            );
        }
        // Where this round stopped, always on a line boundary: every chunk is
        // cut at a newline, and a half-written last line of a live file is
        // left unconsumed. Before audit DA-13b the grown and live branches
        // recorded the `file_len` snapshot instead, which can fall mid-line
        // while the writer is appending, so the next round started inside a
        // row.
        let drained_to = resume_from.saturating_add(accepted);
        // Bytes QuestDB actually took this round. `accepted` also counts bytes
        // set aside (a torn tail, refused lines) or refused by the window
        // filter, so a round with `accepted > 0` may have sent nothing; it is
        // then no recovery and is not reported as one (2026-10-13 (DA-13b
        // review)).
        let landed = accepted.saturating_sub(refused_bytes);
        if held_archive_quiesce {
            if accepted > 0 {
                record_resume_offset(&path, drained_to);
                outcome.bytes_replayed = outcome.bytes_replayed.saturating_add(landed);
                metrics::counter!("tv_tick_spill_replayed_bytes_total").increment(landed);
            }
            crate::archive_quiesce::note_quiesce_held(QuiesceWriter::SpillReplay);
            outcome.files_held_archive_quiesce =
                outcome.files_held_archive_quiesce.saturating_add(1);
            return outcome;
        }
        if held_sink_suspect {
            // DA-13b: WAL sink turned suspect mid-file — keep what this round
            // finished and end the round under `reason = "sink_suspect"`, never
            // mislabeling it `reason = "in_session"`.
            if accepted > 0 {
                record_resume_offset(&path, drained_to);
                outcome.bytes_replayed = outcome.bytes_replayed.saturating_add(landed);
                metrics::counter!("tv_tick_spill_replayed_bytes_total").increment(landed);
            }
            metrics::counter!(
                SPILL_REPLAY_HELD_COUNTER,
                "dir" => label,
                "reason" => "sink_suspect"
            )
            .increment(1);
            outcome.files_held_sink_suspect = outcome.files_held_sink_suspect.saturating_add(1);
            return outcome;
        }
        if held_in_session {
            // Held, not failed: keep what this round finished, exactly as the
            // held-table arm below does, and end the round.
            if accepted > 0 {
                record_resume_offset(&path, drained_to);
                outcome.bytes_replayed = outcome.bytes_replayed.saturating_add(landed);
                metrics::counter!("tv_tick_spill_replayed_bytes_total").increment(landed);
            }
            metrics::counter!(
                SPILL_REPLAY_HELD_COUNTER,
                "dir" => label,
                "reason" => "in_session"
            )
            .increment(1);
            outcome.files_held_in_session = outcome.files_held_in_session.saturating_add(1);
            return outcome;
        }
        if kept_refused {
            if accepted > 0 {
                record_resume_offset(&path, drained_to);
                outcome.bytes_replayed = outcome.bytes_replayed.saturating_add(landed);
                metrics::counter!("tv_tick_spill_replayed_bytes_total").increment(landed);
            }
            outcome.files_kept_refused = outcome.files_kept_refused.saturating_add(1);
            continue;
        }
        if let Some(table) = held_table {
            // HELD, not failed (2026-11-07, `ilp_table_gate`): keep what this
            // round finished, exactly as the failure arm below does, and move
            // on to the next file instead of stopping the round. The file is
            // never emptied or truncated here; its bytes from the resume
            // offset on wait for the table's ensure.
            if accepted > 0 {
                record_resume_offset(&path, drained_to);
                outcome.bytes_replayed = outcome.bytes_replayed.saturating_add(landed);
                metrics::counter!("tv_tick_spill_replayed_bytes_total").increment(landed);
            }
            crate::ilp_table_gate::note_replay_held_table_not_ensured(
                label, table, &path, drained_to,
            );
            outcome.files_held_table_not_ensured =
                outcome.files_held_table_not_ensured.saturating_add(1);
            continue;
        }
        if failed {
            // Keep what this round finished. `accepted` counts only chunks
            // that were fully handled (POSTed and accepted, refused as out of
            // window, or their refused lines written to quarantine), each one
            // cut on a line boundary, so `resume_from + accepted` is the start
            // of the first chunk not handled. Before 2026-10-04 a failure
            // later in the file dropped this, the next round restarted at the
            // old offset, and every line already set aside was isolated and
            // appended to `<file>.rejected-lines` again, once per retry (audit
            // N1). Re-POSTing the accepted rows was harmless (they upsert onto
            // themselves); the duplicate quarantine lines and the repeated
            // bisection work were not.
            if accepted > 0 {
                record_resume_offset(&path, drained_to);
                outcome.bytes_replayed = outcome
                    .bytes_replayed
                    .saturating_add(accepted.saturating_sub(refused_bytes));
                metrics::counter!("tv_tick_spill_replayed_bytes_total")
                    .increment(accepted.saturating_sub(refused_bytes));
            }
            outcome.files_failed = outcome.files_failed.saturating_add(1);
            metrics::counter!("tv_tick_spill_replay_failed_total").increment(1);
            // Stop the whole round: QuestDB is unhappy and the rest of the
            // backlog would only make it unhappier.
            return outcome;
        }

        // GROWTH CHECK -- added 2026-09-03 with the streaming rewrite.
        //
        // `list_spill_files` does NOT exclude the file the writer is currently
        // appending to: `spill_failed_ilp` opens `<tier>-<feed>-<hour>.ilp`
        // with `.append(true)`, so the CURRENT hour's file is live while we
        // drain it. `File::create` below truncates the shared inode to zero,
        // which would destroy any bytes appended after our last read.
        //
        // This was already a bug with the whole-file `read` -- the window was
        // one syscall. Streaming widens that window from a syscall to minutes
        // on a large file, so the check lands with the fix rather than after
        // it. Cost is one `stat`. The failure direction is deliberately safe:
        // a spurious skip costs one extra round of re-POSTs, which are free
        // because the dedup key makes them upsert onto themselves; a missed
        // skip costs real market data.
        match std::fs::symlink_metadata(&path).map(|meta| meta.len()) {
            Ok(len_now) if len_now > file_len => {
                outcome.bytes_replayed = outcome
                    .bytes_replayed
                    .saturating_add(accepted.saturating_sub(refused_bytes));
                metrics::counter!("tv_tick_spill_replayed_bytes_total")
                    .increment(accepted.saturating_sub(refused_bytes));

                // The writer appended while we drained. Both obvious answers
                // are wrong, and the first version of this shipped one of them.
                //
                //   * Truncate the whole file: destroys the appended bytes.
                //     That is the pre-2026-09-03 behaviour and it is real tick
                //     loss.
                //   * Skip the truncate and retry next round: destroys nothing
                //     and NEVER CONVERGES. `list_spill_files` includes the
                //     CURRENT hour's file, which is open with `.append(true)`,
                //     so during an ongoing spill episode it grows every round
                //     — and the whole file, drained prefix included, is
                //     re-POSTed every 300 s at the database whose slowness
                //     caused the spill. At 21 GB that is the module header's
                //     own warning ("pushing the whole backlog at a struggling
                //     server is how a bounded tick loss becomes an unbounded
                //     outage") arriving through the door meant to prevent it.
                //
                // So: drop exactly the drained PREFIX and keep the tail. The
                // copy moves toward the FRONT (dst offset always below src),
                // so a forward chunked copy can never overwrite a source byte
                // it has not read yet, and it is bounded by what was appended
                // during one drain rather than by the file.
                // NOTHING IS MOVED AND NOTHING IS TRUNCATED. The in-place
                // compaction that shipped here was found by an adversarial
                // review of the DEPLOYED code to carry the very defect it
                // replaced — it froze the tail length before copying, so bytes
                // appended DURING the copy were erased by `set_len`. See
                // RESUME_OFFSETS for why that cannot be repaired in place.
                record_resume_offset(&path, drained_to);
                info!(
                    path = %path.display(),
                    len_before = file_len,
                    len_now,
                    resume_from = drained_to,
                    bytes = accepted,
                    "spilled rows were accepted; the file GREW while draining, so it is left \
                     BYTE-FOR-BYTE INTACT and the next round resumes at the drained offset. \
                     Nothing is moved, nothing is truncated, nothing is re-sent."
                );
                if landed > 0 {
                    outcome.files_replayed = outcome.files_replayed.saturating_add(1);
                }
                continue;
            }
            Ok(len_now) if len_now < file_len => {
                // Chaos H2: file shrank (e.g., replaced or externally truncated) while
                // draining; abort truncate and reset stale resume offset so the next
                // round reads the replacement contents from byte 0.
                forget_resume_offset(&path);
                outcome.bytes_replayed = outcome
                    .bytes_replayed
                    .saturating_add(accepted.saturating_sub(refused_bytes));
                metrics::counter!("tv_tick_spill_replayed_bytes_total")
                    .increment(accepted.saturating_sub(refused_bytes));
                warn!(
                    path = %path.display(),
                    len_before = file_len,
                    len_now,
                    "spill file shrank while draining; skipping truncate and resetting resume offset"
                );
                if landed > 0 {
                    outcome.files_replayed = outcome.files_replayed.saturating_add(1);
                }
                continue;
            }
            Ok(_) => {}
            Err(err) => {
                // NOT truncating, so no appended bytes can be destroyed. The
                // rows already accepted keep their offset; the next round
                // resumes after them and never re-sends them, so they are
                // counted here like every other exit counts them (2026-10-13
                // (DA-13b review); before, they were never counted).
                if accepted > 0 {
                    record_resume_offset(&path, drained_to);
                    outcome.bytes_replayed = outcome.bytes_replayed.saturating_add(landed);
                    metrics::counter!("tv_tick_spill_replayed_bytes_total").increment(landed);
                }
                note_spill_file_unreadable(&path, "spill_recheck_failed", &err);
                outcome.files_failed = outcome.files_failed.saturating_add(1);
                return outcome;
            }
        }

        // Every chunk accepted.
        //
        // ⚠ THE LAST PLACE AN APPEND COULD STILL BE DESTROYED, closed
        // 2026-09-03. `File::create` truncates the shared inode, and the
        // writer can append between the size re-check above and this call —
        // a race the size check narrows and cannot close. An adversarial
        // review of the deployed code named it, and it is the third variant
        // of the same bug found in one day.
        //
        // So the truncate now runs ONLY on a file the writer has provably
        // moved on from: not the last (current-hour) entry. For the live
        // file the drained offset is recorded instead — the same mechanism
        // the grown-file branch uses, with the same guarantee: nothing is
        // touched, so nothing can be lost, and the next round resumes rather
        // than re-sending.
        // Rows accepted this round are counted when they are accepted; the
        // empty-out of a closed file is a separate, later decision.
        record_resume_offset(&path, drained_to);
        outcome.bytes_replayed = outcome
            .bytes_replayed
            .saturating_add(accepted.saturating_sub(refused_bytes));
        metrics::counter!("tv_tick_spill_replayed_bytes_total")
            .increment(accepted.saturating_sub(refused_bytes));
        if writer_may_still_append || drained_to < file_len {
            // Nothing reached QuestDB this round (only a line still being
            // written was found, or only bytes set aside or refused by the
            // window filter): no "recovered" line and no count (audit DA-13b
            // review: it read as a recovery every 300 s).
            if landed == 0 {
                continue;
            }
            outcome.files_replayed = outcome.files_replayed.saturating_add(1);
            info!(
                path = %path.display(),
                bytes = landed,
                resume_from = drained_to,
                "recovered spilled ticks into the database. The writer may still append to \
                 this file (or its last line is still being written), so it is left \
                 BYTE-FOR-BYTE INTACT and the next round resumes at the drained offset — \
                 emptying it here could destroy a concurrent append."
            );
            continue;
        }

        // A closed file: no writer holds it, so truncating is safe once the
        // acks that drained it are confirmed (audit DA-13b). Until then it is
        // kept, and a later round empties it from the fully-drained branch
        // at the top of the loop. Counted and logged as a recovery only when
        // rows reached QuestDB this round.
        if landed > 0 {
            outcome.files_replayed = outcome.files_replayed.saturating_add(1);
        }
        let empty_view = fresh_sink_view(view);
        match empty_drained_closed_file(&path, &empty_view, label, file_len) {
            EmptyOutcome::Emptied if landed > 0 => {
                info!(
                    path = %path.display(),
                    bytes = landed,
                    "recovered spilled ticks into the database — rows a failed flush would \
                     otherwise have lost are now queryable"
                );
            }
            EmptyOutcome::Emptied => {
                info!(
                    path = %path.display(),
                    bytes = accepted,
                    "emptied a drained spill file. Nothing was sent this round: its last \
                     bytes were set aside in quarantine or refused as out of window"
                );
            }
            EmptyOutcome::Deferred => {
                outcome.files_awaiting_confirm = outcome.files_awaiting_confirm.saturating_add(1);
                if landed > 0 {
                    info!(
                        path = %path.display(),
                        bytes = landed,
                        "recovered spilled ticks into the database; the drained file is kept \
                         until QuestDB's acknowledgement is confirmed (two clean probes and \
                         the durability lag), then emptied"
                    );
                } else {
                    info!(
                        path = %path.display(),
                        bytes = accepted,
                        "drained a spill file with nothing sent this round (its last bytes \
                         were set aside or refused as out of window); it is kept until its \
                         earlier acknowledgements are confirmed, then emptied"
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

/// Describes a transport failure without echoing the URL.
///
/// `reqwest::Error`'s `Display` embeds the request URL, and a proxy-bearing URL
/// can carry Basic-Auth userinfo — the same hazard `http_client::redact_userinfo`
/// exists for. The endpoint is ours and fixed, so the KIND is the whole
/// diagnostic value.
#[must_use]
pub fn describe_send_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connect"
    } else if err.is_body() {
        "body"
    } else if err.is_decode() {
        "decode"
    } else {
        "other"
    }
}

/// Pre-registers both replay counters at zero.
///
/// A replay round is rare, so its first increment would otherwise be consumed
/// as the CloudWatch delta baseline and the episode would go unreported — the
/// same reason `tick_persistence` pre-registers its drop and spill counters.
pub fn register_replay_baseline() {
    metrics::counter!("tv_tick_spill_replayed_bytes_total").increment(0);
    // Live audit F2/F5/F6 (2026-10-29): the market-data floor counters.
    crate::market_data_floor::register_market_data_floor_baseline();
    metrics::counter!("tv_tick_spill_replay_failed_total").increment(0);
    // Audit DA-13b: the empty-out gate's local counters, every label pair.
    for dir in ["ticks", "depth"] {
        metrics::counter!(SPILL_REPLAY_HELD_COUNTER, "dir" => dir, "reason" => "sink_suspect")
            .increment(0);
        metrics::counter!(SPILL_REPLAY_HELD_COUNTER, "dir" => dir, "reason" => "in_session")
            .increment(0);
        metrics::counter!(SPILL_REPLAY_REWOUND_COUNTER, "dir" => dir).increment(0);
        metrics::counter!(SPILL_REPLAY_NONLAST_LIVE_COUNTER, "dir" => dir).increment(0);
        metrics::counter!(SPILL_REPLAY_TORN_TAIL_COUNTER, "dir" => dir).increment(0);
        for reason in EMPTY_DEFER_REASONS {
            metrics::counter!(SPILL_REPLAY_EMPTY_DEFERRED_COUNTER, "dir" => dir, "reason" => reason)
                .increment(0);
        }
    }
}

/// Seconds between replay rounds.
///
/// Five minutes, not five seconds. A spill only exists because QuestDB was
/// already too slow to accept a flush, so the drain is deliberately unhurried:
/// the rows are safe on disk, and the cost of arriving late is a query that
/// misses them for a few minutes. The cost of arriving too eagerly is adding
/// write pressure to a database that just proved it had none to spare.
pub const REPLAY_INTERVAL_SECS: u64 = 300;

/// Seconds before a died-and-respawned drain tries again.
pub const REPLAY_RESPAWN_BACKOFF_SECS: u64 = 30;

/// Request timeout for one chunk POST.
///
/// Far longer than the 2s readiness probe: this body can be 8 MiB and is being
/// sent to a server whose slowness is the reason the file exists. Timing out
/// early would turn a slow-but-working recovery into a permanent failure loop.
pub const REPLAY_REQUEST_TIMEOUT_SECS: u64 = 60;

/// Runs replay rounds forever.
///
/// Returns only if the HTTP client cannot be built, which the supervisor
/// treats as a respawn-worthy exit.
async fn run_replay_loop(dir: PathBuf, url: String, require_upload: bool, policy: ReplayPolicy) {
    let client = match crate::http_client::build_probe_client(REPLAY_REQUEST_TIMEOUT_SECS) {
        Ok(client) => client,
        Err(err) => {
            error!(
                code = tickvault_common::error_code::ErrorCode::TickFlush01WorkerRespawn.code_str(),
                %err,
                "tick spill drain could not build an HTTP client — spilled ticks will stay on \
                 disk until this is resolved; they are not lost, but they are not queryable"
            );
            return;
        }
    };
    register_replay_baseline();
    // ⚠ CHANGED 2026-10-13 (top_volume spill plan item 5): the hold comes
    // from the directory's `ReplayPolicy`. Depth is held in session exactly as
    // before; the top_volume folder is also held until its tables are keyed.
    let holds_in_session = policy.hold == ReplayHold::InSession;
    if holds_in_session {
        metrics::counter!("tv_depth_spill_replay_held_total").increment(0);
    }
    // One coded `warn!` per suspicion episode, not one per held round.
    let mut suspect_logged = false;
    // DRAIN FIRST, THEN SLEEP (2026-08-25). This loop slept 300s before its
    // first round, and that ordering cost 1,695,983 ticks on the live box this
    // morning — permanently, in a single event.
    //
    // The sequence, from the box's own log and counters:
    //
    // | 08:31:09 | boot #1's WAL-replay flush fails; 1,774,802 rows are
    //              RESCUED, writing 544,034,728 bytes — one rescue that alone
    //              exceeds the 512 MiB ceiling |
    // | 08:31:56 | the deploy swaps the binary; the process restarts, and this
    //              loop's 300s timer restarts with it |
    // | 08:33:44 | boot #2's flush fails; the rescue is REFUSED, "at or past
    //              its 536870912-byte cap"; 1,695,983 ticks dropped and
    //              `tv_ticks_spilled_total` stays 0 |
    // | ~08:37:12 | this loop finally wakes and drains that 544 MB — two and a
    //              half minutes after the room it would have freed was needed |
    //
    // Note what the backlog actually WAS: not yesterday's leftover, but the
    // first boot's own successful rescue, 2.5 minutes earlier. A restart
    // during boot therefore produces two large rescues in quick succession
    // while this timer is resetting through both of them.
    //
    // Boot is the WORST possible moment to be asleep. The boot WAL replay is
    // the largest single flush the process ever attempts, so it is both the
    // most likely rescue to be needed AND the one most likely to find the
    // directory already occupied — and a deploy restart, which is exactly when
    // boots happen twice, resets this timer each time.
    //
    // The interval is unchanged and its reasoning still holds: a spill exists
    // because QuestDB was already too slow, so steady-state draining stays
    // unhurried. That argument is about the SECOND round onward. It never
    // argued for entering the day with a full dir.
    loop {
        // ⚠ CHANGED 2026-10-03 (O(1) sweep S3): the round runs on the blocking
        // pool. `replay_spill_dir` reads each spill file in 8 MiB chunks with
        // `std::fs`, and the quarantine trim lists and deletes files — both
        // block. On a tokio worker they held a thread that the frame drain and
        // the socket readers also run on, for as long as a slow disk took.
        // The HTTP posts still run on this runtime (`Handle::block_on` drives
        // the future from the blocking thread; the runtime's drivers serve it).
        let round_dir = dir.clone();
        let round_url = url.clone();
        let round_client = client.clone();
        let runtime = tokio::runtime::Handle::current();
        // The depth directory waits for the close (see `depth_replay_held_at`);
        // the tick directory too unless its volume runs low (plan item M1,
        // `tick_replay_held_at`). The quarantine trim below still runs every
        // round. The free-space probe is one `statvfs`, on the blocking pool,
        // and only for the tick policy inside its window.
        let now_utc = chrono::Utc::now().timestamp();
        let free_bytes = if policy.hold == ReplayHold::InSessionUnlessLowDisk
            && tick_replay_window_at_unix(now_utc)
        {
            let probe_dir = dir.clone();
            tokio::task::spawn_blocking(move || spill_volume_free_bytes(&probe_dir))
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let held = replay_held_at_unix(policy.hold, now_utc, || free_bytes);
        if held && holds_in_session {
            metrics::counter!("tv_depth_spill_replay_held_total").increment(1);
        }
        if held {
            metrics::counter!(
                SPILL_REPLAY_HELD_COUNTER,
                "dir" => dir_label(&dir),
                "reason" => "in_session"
            )
            .increment(1);
        }
        // Audit DA-13b: while a QuestDB table is suspended (or its apply lag
        // grows, or the probe is blind), a 2xx is not proof the rows were
        // applied, so nothing is POSTed and nothing is emptied. Logged once
        // per episode, counted every held round.
        let view = SpillSinkView::current();
        if view.suspect {
            metrics::counter!(
                SPILL_REPLAY_HELD_COUNTER,
                "dir" => dir_label(&dir),
                "reason" => "sink_suspect"
            )
            .increment(1);
            if !suspect_logged {
                suspect_logged = true;
                warn!(
                    code = ErrorCode::TickSpill01FileQuarantined.code_str(),
                    source = "spill_replay_held_sink_suspect",
                    dir = %dir.display(),
                    "spill replay is holding: QuestDB reports a suspended table, a growing \
                     apply lag, or its probe is blind, so an acknowledgement would not prove the \
                     rows were applied. The spill files are kept as they are and the replay \
                     resumes once a probe is clean."
                );
            }
        } else {
            suspect_logged = false;
        }
        let held_suspect = view.suspect;
        let max_file_age_secs = policy.max_file_age_secs;
        let framed_depth = policy.framed_depth;
        let round = tokio::task::spawn_blocking(move || {
            // Owner decision Q4(b) (top_volume, 2026-10-13): a file too old
            // for its table's hot window is set aside BEFORE any replay, on
            // every round, held or not.
            if let Some(max_age) = max_file_age_secs {
                let _set_aside = set_aside_aged_spill_files(&round_dir, max_age, &view);
            }
            let outcome = if held || held_suspect {
                SpillReplayOutcome::default()
            } else {
                let mut outcome = runtime.block_on(replay_spill_dir(
                    &round_dir,
                    &round_url,
                    &round_client,
                    &view,
                ));
                // The depth directory also holds length-framed `.dspl` files
                // (plan item 49e, 2026-10-09). Older `.ilp` files drain first;
                // a failed text round leaves the framed files for the next
                // round, as any failure stops the round. So does a round the
                // archive quiesce lock held (PR AA): the archiver is still
                // copying, so the framed files would only wait again.
                if framed_depth
                    && outcome.files_failed == 0
                    && outcome.files_held_archive_quiesce == 0
                    && outcome.files_held_in_session == 0
                    && outcome.files_held_sink_suspect == 0
                {
                    let framed_view = SpillSinkView::current();
                    if !framed_view.suspect {
                        outcome.absorb(runtime.block_on(
                            crate::depth_spill_frame::replay_framed_spill_dir(
                                &round_dir,
                                &round_url,
                                &round_client,
                                &framed_view,
                            ),
                        ));
                    }
                }
                // Wave-21 / Wave-22 / Wave-26: replay Tier-3 CAS NDJSON DLQ (`data/dlq/cas/`)
                // on the tick spill loop (zero new threads, zero edits to main.rs)
                // with a fresh `SpillSinkView::current()` so a long `replay_spill_dir`
                // pass never feeds a stale suspicion view or episode count into CAS DLQ.
                if !framed_depth
                    && outcome.files_held_in_session == 0
                    && outcome.files_held_sink_suspect == 0
                {
                    let cas_view = SpillSinkView::current();
                    let cas_replayed = runtime.block_on(crate::cas_dlq::replay_cas_dlq_dir(
                        &round_dir,
                        &round_url,
                        &round_client,
                        &cas_view,
                    ));
                    if cas_replayed > 0 {
                        info!(
                            cas_rows_replayed = cas_replayed,
                            "Tier-3 CAS DLQ replay pass completed"
                        );
                    }
                }
                outcome
            };
            // Refresh on-disk Tier-3 CAS DLQ and Tier-2 held CAS spill gauges
            // on every round (even when held) so `/dashboard` and `/api/debug/cas`
            // reflect restart-surviving CAS disk backlogs immediately.
            if !framed_depth {
                crate::cas_dlq::refresh_cas_disk_backlogs(&round_dir);
            }
            // Trim quarantine on every round, not only at boot (2026-08-28,
            // round-2 fix). Quarantine is written BY THIS LOOP during the
            // session — a permanently-refused file is set aside here — so a
            // boot-only trim lets a heavy-quarantine day ratchet past the
            // ceiling mid-morning and re-disable the rescue tier until the
            // next boot, which is the exact failure the trim exists to
            // prevent. Cheap: it reads one flat directory and returns
            // immediately when the bytes are inside budget.
            //
            // 2026-10-02: the budget is THIS directory's: the depth quarantine
            // used to be trimmed against the tick spill ceiling. And a file is
            // deleted only with a verified cold copy (plan item 45e-1).
            let pruned = crate::tick_persistence::prune_quarantine(
                &round_dir,
                spill_max_bytes_for_dir(&round_dir),
                require_upload,
            );
            if pruned > 0 && is_depth_spill_dir(&round_dir) {
                crate::depth_persistence::invalidate_depth_spill_held_cache(&round_dir);
            }
            (outcome, pruned)
        })
        .await;
        // A panicked round ends this loop; the supervisor logs it, counts it
        // and respawns after its backoff, exactly as for a panic here.
        let Ok((outcome, pruned)) = round else {
            return;
        };
        if outcome.files_replayed > 0
            || outcome.files_failed > 0
            || outcome.files_held_archive_quiesce > 0
            || outcome.files_kept_refused > 0
            || outcome.files_held_in_session > 0
            || outcome.files_held_sink_suspect > 0
        {
            info!(
                files_replayed = outcome.files_replayed,
                files_failed = outcome.files_failed,
                files_held_archive_quiesce = outcome.files_held_archive_quiesce,
                files_kept_refused = outcome.files_kept_refused,
                files_held_in_session = outcome.files_held_in_session,
                files_held_sink_suspect = outcome.files_held_sink_suspect,
                bytes_replayed = outcome.bytes_replayed,
                "tick spill drain round complete"
            );
        }
        if pruned > 0 {
            warn!(
                files = pruned,
                "trimmed the quarantine directory mid-session — see the preceding coded \
                 lines for each file"
            );
        }
        tokio::time::sleep(std::time::Duration::from_secs(REPLAY_INTERVAL_SECS)).await;
    }
}

/// Spawns the drain under a supervisor that respawns it if it ever exits.
///
/// # Why supervised
///
/// An unsupervised background task that dies takes its whole job with it and
/// says nothing — and this job is the recovery arm of the tick rescue tier, so
/// its silent death would mean spilled ticks accumulate to the 512 MiB cap and
/// are then dropped, with the operator seeing only the drop. Same shape as the
/// disk-health watcher and the pool supervisor.
///
/// `TICK-FLUSH-01` is reused rather than duplicated: its meaning is "the
/// off-thread tick ILP flush worker died and the supervisor respawned it",
/// which is exactly this. Its previous emit site was deleted in the 2026-07-17
/// sweep; the runbook carries a dated note recording this revival.
///
/// `require_upload` is `[raw_frame_archive] require_upload_before_prune`: the
/// per-round quarantine trim then deletes only files with a verified cold
/// copy (plan item 45e-1).
pub fn spawn_supervised_tick_spill_replay(
    dir: PathBuf,
    host: &str,
    http_port: u16,
    require_upload: bool,
) -> tokio::task::JoinHandle<()> {
    let policy = replay_policy_for_dir(&dir);
    // Live audit F2/F5/F6 (2026-10-29): read the market-data floor once per
    // process, before the first round, so a wipe is not undone by an old
    // spill file. No file: nothing changes.
    crate::market_data_floor::ensure_market_data_floor_loaded();
    spawn_supervised_spill_replay(dir, write_url(host, http_port), require_upload, policy)
}

// `spawn_supervised_top_volume_spill_replay` and `top_volume_replay_policy`
// REMOVED 2026-10-22 (plan item 62, operator Quote 34): nothing writes the
// top_volume spill folder any more. Files left in it are kept on disk (never
// deleted); its `quarantine/` is still copied cold by the raw upload.

fn spawn_supervised_spill_replay(
    dir: PathBuf,
    url: String,
    require_upload: bool,
    policy: ReplayPolicy,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let handle = tokio::spawn(run_replay_loop(
                dir.clone(),
                url.clone(),
                require_upload,
                policy,
            ));
            let join_result = handle.await;
            let reason = if join_result.is_ok() {
                "returned"
            } else {
                "panicked"
            };
            error!(
                reason,
                code = tickvault_common::error_code::ErrorCode::TickFlush01WorkerRespawn.code_str(),
                backoff_secs = REPLAY_RESPAWN_BACKOFF_SECS,
                path = %dir.display(),
                "TICK-FLUSH-01: the tick spill drain exited — respawning so spilled ticks keep \
                 being recovered into the database instead of accumulating until they are dropped"
            );
            metrics::counter!("tv_tick_flush_worker_respawn_total", "reason" => reason)
                .increment(1);
            tokio::time::sleep(std::time::Duration::from_secs(REPLAY_RESPAWN_BACKOFF_SECS)).await;
        }
    })
}
#[cfg(test)]
pub(crate) mod tests {
    // Test views shared with `depth_spill_frame`'s tests (audit DA-13b).
    /// Test view: a clean sink with no probes yet and the clock two hours ahead,
    /// so a fixture written just now with a small hour in its name reads as
    /// closed and quiet (unless it is the last file).
    pub(crate) fn test_spill_view() -> SpillSinkView {
        let mut view = SpillSinkView::current();
        view.suspect = false;
        view.clean_probes = 0;
        view.suspect_episodes = 0;
        view.live = false;
        view.episode_start = None;
        view.now_unix_secs = view.now_unix_secs.saturating_add(2 * SPILL_FILE_HOUR_SECS);
        // Every table ensured: these tests predate the ensure gate and run
        // without the boot ensures. The gate's own tests clear it.
        view.ensured_tables = crate::ilp_table_gate::EnsuredTables::ALL;
        view
    }

    /// An hour a spill file can carry in its name to read as the file the
    /// writer is still appending, under `view` and under every later test
    /// view that advances the clock by less than an hour (PR DP-8: an
    /// older-hour file is closed once quiet, even when it is the last one in
    /// its folder). The hour after the view's, so a test running near an hour
    /// boundary cannot see it close.
    pub(crate) fn live_spill_hour(view: &SpillSinkView) -> u64 {
        view.now_unix_secs / SPILL_FILE_HOUR_SECS + 1
    }

    /// Test view: `view` after two clean probes and the durability lag, so the
    /// acks it stamped are confirmed.
    pub(crate) fn confirmed_spill_view(view: &SpillSinkView) -> SpillSinkView {
        let mut later = *view;
        later.clean_probes = later
            .clean_probes
            .saturating_add(SPILL_EMPTY_CONFIRM_PROBES);
        later.now_unix_secs = later
            .now_unix_secs
            .saturating_add(crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS);
        later.mono_secs = later
            .mono_secs
            .saturating_add(crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS);
        later
    }

    // ---- 2026-09-03 STREAMING FIX: the tests that bite ----------------------

    /// IST epoch nanos for a seconds-of-day on an arbitrary real trading date.
    fn ist_at(secs_of_day: i64) -> i64 {
        // 2024-05-18 IST-epoch midnight, chosen because 1_716_023_700 (09:15)
        // is the base every other fixture in this workspace counts from.
        1_715_990_400_i64
            .saturating_add(secs_of_day)
            .saturating_mul(1_000_000_000)
    }

    fn tick_line(secs_of_day: i64) -> String {
        format!(
            "ticks,segment=NSE_FNO,feed=dhan ltp=100.5,volume=10i {}\n",
            ist_at(secs_of_day)
        )
    }

    #[test]
    fn an_out_of_window_spill_line_is_refused_and_an_in_window_one_survives() {
        let mut chunk = String::new();
        chunk.push_str(&tick_line(12 * 3600)); // 12:00 — keep
        chunk.push_str(&tick_line(22 * 3600)); // 22:00 — refuse
        chunk.push_str(&tick_line(9 * 3600)); //  09:00 — keep, boundary
        let (kept, dropped) = retain_lines_in_open_window(chunk.as_bytes(), false);

        assert_eq!(dropped, 1, "exactly the 22:00 line is refused");
        let kept = String::from_utf8(kept).expect("utf8");
        assert_eq!(kept.lines().count(), 2);
        assert!(!kept.contains(&ist_at(22 * 3600).to_string()));
        assert!(kept.contains(&ist_at(12 * 3600).to_string()));
        assert!(kept.contains(&ist_at(9 * 3600).to_string()));
    }

    #[test]
    fn a_line_with_no_timestamp_is_kept_because_we_cannot_judge_it() {
        // QuestDB stamps server time for a line with no trailing timestamp.
        // The last token is then a FIELD (`key=value`), never a bare integer.
        // Dropping it would destroy a row on the strength of not understanding
        // it, which is the one error this filter must never make.
        let chunk = b"ticks,segment=NSE_EQ,feed=dhan ltp=100.5,volume=10i\n";
        let (kept, dropped) = retain_lines_in_open_window(chunk, false);
        assert_eq!(dropped, 0);
        assert_eq!(kept, chunk, "kept byte-for-byte");
    }

    #[test]
    fn an_unparseable_or_torn_line_is_kept_never_dropped() {
        // Fail OPEN. Each of these is a shape the parser does not fully
        // understand; keeping them reproduces today's behaviour, while dropping
        // them loses captured market data.
        for raw in [
            &b"not ilp at all\n"[..],
            &b"ticks,segment=NSE_EQ ltp=1.0 notanumber\n"[..],
            &b"ticks,segment=NSE_EQ ltp=1.0 \n"[..],
            &b"\n"[..],
            &b"ticks,segment=NSE_EQ ltp=1.0 17160237"[..], // torn tail, no newline
            &[0xff, 0xfe, b' ', b'1', b'2', b'3', b'\n'][..], // invalid utf8
        ] {
            let (kept, dropped) = retain_lines_in_open_window(raw, false);
            assert_eq!(dropped, 0, "must keep: {raw:?}");
            assert_eq!(kept, raw, "must keep byte-for-byte: {raw:?}");
        }
    }

    #[test]
    fn a_torn_tail_carrying_an_out_of_window_stamp_is_still_refused() {
        // The final read of a crash-torn file has no trailing newline. The
        // stamp is still a stamp, so the judgement still applies.
        let line = format!(
            "ticks,segment=NSE_EQ,feed=dhan ltp=1.0 {}",
            ist_at(23 * 3600)
        );
        let (kept, dropped) = retain_lines_in_open_window(line.as_bytes(), false);
        assert_eq!(dropped, 1);
        assert!(kept.is_empty());
    }

    #[test]
    fn a_torn_timestamp_is_kept_because_its_magnitude_is_not_an_epoch() {
        // BITE: this is the fail-open half of the contract, and it is the half
        // that costs real data when it is wrong. `17160237` is a crash-truncated
        // prefix of a nanosecond stamp. It parses cleanly as an integer and, read
        // as nanoseconds, lands in 1970 -- out of window by any measure. Judging
        // on the window alone would DELETE a captured tick because a crash cut
        // its timestamp short.
        let torn = b"ticks,segment=NSE_EQ ltp=1.0 17160237\n";
        assert!(
            !line_is_positively_out_of_window(torn, false),
            "a torn timestamp must never be judged"
        );

        // The same line with a COMPLETE out-of-window stamp IS judged, so the
        // guard above is not simply disabling the gate.
        let complete = format!("ticks,segment=NSE_EQ ltp=1.0 {}\n", ist_at(23 * 3600));
        assert!(
            line_is_positively_out_of_window(complete.as_bytes(), false),
            "a complete out-of-window stamp must still be refused"
        );
    }

    /// Item 45h: a `feed_aux_packets` row rides the tick spill files and is
    /// stamped at receipt, often outside the session window (a 15:45 tick, a
    /// pre-open connect snapshot). The replay window filter must keep it; the
    /// same stamp on a `ticks` line is still dropped.
    #[test]
    fn a_feed_aux_line_outside_the_window_is_kept_but_a_tick_line_is_not() {
        let late = ist_at(23 * 3600);
        let aux =
            format!("feed_aux_packets,segment=NSE_EQ,kind=out_of_window_tick ltp=1.0 {late}\n");
        assert!(
            !line_is_positively_out_of_window(aux.as_bytes(), false),
            "an aux row must never be judged by the tick window"
        );
        let tick = format!("ticks,segment=NSE_EQ ltp=1.0 {late}\n");
        assert!(line_is_positively_out_of_window(tick.as_bytes(), false));
        let (kept, dropped) = retain_lines_in_open_window(format!("{aux}{tick}").as_bytes(), false);
        assert_eq!(dropped, 1);
        assert_eq!(kept, aux.as_bytes());
        // A table that merely STARTS with the name is not the aux table.
        assert!(!is_feed_aux_line(b"feed_aux_packets_old,x=1 1"));
        assert!(is_feed_aux_line(b"feed_aux_packets x=1 1"));
    }

    /// Review finding (2026-10-27): a `tick_quotes` row carries its ARRIVAL
    /// time; one that arrived after 15:40 was accepted by the writer and must
    /// survive a spill replay. The same stamp on a `ticks` line is dropped.
    #[test]
    fn test_regression_spill_replay_keeps_a_late_arriving_tick_quotes_line() {
        let late = ist_at(15 * 3600 + 45 * 60 + 10);
        let quote = format!("tick_quotes,segment=NSE_FNO,feed=dhan ltp=1.0 {late}\n");
        assert!(!line_is_positively_out_of_window(quote.as_bytes(), false));
        let tick = format!("ticks,segment=NSE_FNO,feed=dhan ltp=1.0 {late}\n");
        assert!(line_is_positively_out_of_window(tick.as_bytes(), false));
        let (kept, dropped) =
            retain_lines_in_open_window(format!("{quote}{tick}").as_bytes(), false);
        assert_eq!(dropped, 1);
        assert_eq!(kept, quote.as_bytes());
        assert!(!is_tick_quotes_line(b"tick_quotes_old,x=1 1"));
        assert!(is_tick_quotes_line(b"tick_quotes x=1 1"));
        assert!(!is_tick_quotes_line(b"ticks,x=1 1"));
    }

    #[test]
    fn the_plausible_epoch_band_is_the_aggregator_band_not_a_second_one() {
        // One definition of "this integer is a real market timestamp" in the
        // workspace. If the aggregator's band moves, this moves with it.
        let below = (i64::from(MIN_PLAUSIBLE_EXCHANGE_TS_SECS) - 1) * NANOS_PER_SECOND;
        let at_min = i64::from(MIN_PLAUSIBLE_EXCHANGE_TS_SECS) * NANOS_PER_SECOND;
        let at_max = i64::from(MAX_PLAUSIBLE_EXCHANGE_TS_SECS) * NANOS_PER_SECOND;
        let above = (i64::from(MAX_PLAUSIBLE_EXCHANGE_TS_SECS) + 1) * NANOS_PER_SECOND;

        assert!(!nanos_are_a_plausible_epoch(below));
        assert!(nanos_are_a_plausible_epoch(at_min));
        assert!(nanos_are_a_plausible_epoch(at_max));
        assert!(!nanos_are_a_plausible_epoch(above));

        // The shapes that actually turn up on a torn tail.
        assert!(!nanos_are_a_plausible_epoch(0));
        assert!(!nanos_are_a_plausible_epoch(1));
        assert!(!nanos_are_a_plausible_epoch(-1));
        assert!(!nanos_are_a_plausible_epoch(i64::MIN));
        assert!(!nanos_are_a_plausible_epoch(i64::MAX));
    }

    #[test]
    fn the_filter_preserves_every_byte_of_every_surviving_line() {
        // Concatenation, not reconstruction: the filter must never normalise
        // whitespace, re-order tags, or drop a `\r`. A rewritten line is a
        // different row.
        let odd = format!(
            "ticks,segment=NSE_FNO,feed=dhan  ltp=1.0,x=\"a b\" {}\r\n",
            ist_at(11 * 3600)
        );
        let (kept, dropped) = retain_lines_in_open_window(odd.as_bytes(), false);
        assert_eq!(dropped, 0);
        assert_eq!(kept, odd.as_bytes(), "surviving lines are copied verbatim");
    }

    #[test]
    fn dir_label_is_static_and_names_the_two_real_spill_dirs() {
        assert_eq!(
            dir_label(Path::new(crate::tick_persistence::TICK_SPILL_DIR)),
            "ticks"
        );
        assert_eq!(
            dir_label(Path::new(crate::depth_persistence::DEPTH_SPILL_DIR)),
            "depth"
        );
        assert_eq!(dir_label(Path::new("/tmp/whatever")), "other");
    }

    /// STRUCTURAL BITE-PROOF for the 2026-09-03 OOM.
    ///
    /// MEASURED: a 21 GB depth spill file read whole put process RSS at
    /// 20.96 GiB; `MemoryHigh` throttling then starved the systemd watchdog
    /// ping and the app was SIGABRTed every ~9 minutes. Moving that one file
    /// out of the drain's path dropped RSS to 0.95 GiB. 22x, from one `read`.
    ///
    /// This fails the build if anyone puts a whole-file read back on the
    /// replay path -- including the subtler regression of reading the file
    /// whole and then handing the slice to a still-bounded helper, which
    /// would leave every other test in this module green.
    #[test]
    fn the_replay_path_never_reads_a_whole_spill_file_into_memory() {
        let src = include_str!("tick_spill_replay.rs");
        let test_marker = concat!("#[cfg(", "test)]");
        // Comment-stripped: this guard's OWN docstring names the banned call
        // in order to explain it, and a scanner that cannot tell code from
        // prose fails on its own explanation. The house convention is to
        // strip, not to reword the explanation away.
        let production: String = src
            .split(test_marker)
            .next()
            .unwrap_or(src)
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let production = production.as_str();
        for banned in ["fs::read(", "read_to_end", "read_to_string"] {
            assert!(
                !production.contains(banned),
                "`{banned}` on the replay path materialises a WHOLE spill file. There is no \
                 per-file cap: `spill_failed_ilp` appends to one file per feed per clock-hour, \
                 and `SpillCeilingVerdict::OverCeilingWithRoom` lets the directory grow past \
                 its soft ceiling whenever free space is above the database reserve. On \
                 2026-09-03 that reached 21 GB and kill-looped the app."
            );
        }
        assert!(
            production.contains("REPLAY_STREAM_BUFFER_BYTES"),
            "the bounded read buffer must still be what the replay path reads through"
        );
        assert!(
            production.contains("rposition(|b| *b == b'\\n')"),
            "the streaming loop must still cut at the LAST newline in its window. Without that \
             cut a chunk boundary lands mid-line, which hands QuestDB half a row and starts the \
             next body with the other half -- corrupting TWO rows rather than splitting one."
        );
    }

    /// The buffer must hold at least one full POST body, or `ilp_chunk_ranges`
    /// can never emit a full-size chunk and the 8 MiB pacing quietly becomes
    /// something else. Also pins that this change altered how much is READ,
    /// never how much is SENT.
    #[test]
    fn the_read_buffer_is_a_whole_multiple_of_the_post_cap() {
        assert!(REPLAY_STREAM_BUFFER_BYTES >= REPLAY_MAX_CHUNK_BYTES);
        assert_eq!(REPLAY_STREAM_BUFFER_BYTES % REPLAY_MAX_CHUNK_BYTES, 0);
        assert!(
            REPLAY_STREAM_BUFFER_BYTES <= 64 * 1024 * 1024,
            "the buffer is resident for the life of a round -- a large one re-creates the \
             memory pressure this constant exists to bound"
        );
    }

    /// The truncate must not run when the writer appended during the drain.
    ///
    /// `list_spill_files` does not exclude the hour currently being written,
    /// and `File::create` zeroes the shared inode. Pre-existing with the
    /// whole-file read; streaming widens the window from one syscall to
    /// A growing file is left BYTE-FOR-BYTE INTACT and the offset is
    /// remembered.
    ///
    /// Replaces two tests for an in-place compaction DELETED on 2026-09-03
    /// after an adversarial review of the deployed code proved it could erase
    /// a concurrent append. Nothing is moved now, so there is nothing to
    /// corrupt — and this asserts the FILE IS UNCHANGED, which is the property
    /// that makes an appended row impossible to lose.
    #[test]
    fn a_grown_file_is_left_intact_and_the_offset_is_remembered() {
        let dir = std::env::temp_dir().join(format!("tv-resume-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("depth-dhan-000009.ilp");

        let drained = b"old-row-1\nold-row-2\n";
        let appended = b"new-row-1\nnew-row-2\nnew-row-3\n";
        let mut whole = drained.to_vec();
        whole.extend_from_slice(appended);
        std::fs::write(&path, &whole).expect("write fixture");

        super::record_resume_offset(&path, drained.len() as u64);

        let after = std::fs::read(&path).expect("read back");
        assert_eq!(
            after.as_slice(),
            whole.as_slice(),
            "the spill file must be left byte-for-byte intact — every version \
             of this code that MOVED bytes could destroy a concurrent append"
        );
        assert_eq!(super::resume_offset_for(&path), drained.len() as u64);

        super::record_resume_offset(&path, 1);
        assert_eq!(
            super::resume_offset_for(&path),
            drained.len() as u64,
            "the resume offset moved BACKWARDS — that re-sends rows and invites \
             a future edit to treat it as a rewind"
        );

        super::forget_resume_offset(&path);
        assert_eq!(super::resume_offset_for(&path), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The grown-file branch must NEITHER truncate NOR move bytes.
    ///
    /// REPLACES a guard that pinned the opposite ("must compact"), written
    /// 2026-09-03 and wrong within hours. It passed on the broken version
    /// because it only checked the branch CALLED the compactor — the same
    /// false-OK shape as the cgroup guard earlier the same day. This one pins
    /// the property that actually makes appends safe: the branch touches
    /// NOTHING on disk. Both destructive answers are banned outright, because
    /// either erases a concurrent append and both read as the tidy finish.
    #[test]
    fn the_grown_file_branch_never_destroys_a_concurrent_append() {
        let src = include_str!("tick_spill_replay.rs");
        let stripped: String = src
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !t.starts_with("//") && !t.starts_with("///")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let branch = stripped
            .find("Ok(len_now) if len_now > file_len")
            .expect("the grown-file branch must exist");
        let tail = &stripped[branch..];
        let end = tail.find("Ok(_) => {}").unwrap_or(tail.len());
        let body = &tail[..end];

        assert!(
            body.contains("record_resume_offset"),
            "the grown-file branch no longer records a resume offset. Without \
             it the drained prefix is re-POSTed every 300s at the database \
             whose slowness caused the spill, and it never converges."
        );
        for destructive in ["set_len", "File::create", "compact_drained_prefix"] {
            assert!(
                !body.contains(destructive),
                "the grown-file branch calls `{destructive}`, which can erase \
                 bytes the writer appended while the drain ran. The file is \
                 held open with `.append(true)`; there is no atomic way to \
                 shorten it, so it must be left BYTE-FOR-BYTE INTACT."
            );
        }
    }

    /// minutes, so the guard lands with the fix.
    #[test]
    fn the_truncate_is_gated_on_the_file_not_having_grown() {
        let src = include_str!("tick_spill_replay.rs");
        let test_marker = concat!("#[cfg(", "test)]");
        let production = src.split(test_marker).next().unwrap_or(src);
        let body = &production[production
            .find("pub async fn replay_spill_dir(")
            .expect("replay_spill_dir must exist")..];
        // The empty-out after a drain is the LAST call in the function; the
        // earlier one empties a file drained in an earlier round, which has
        // not grown since (its resume offset still equals its length).
        let create_at = body
            .rfind("empty_drained_closed_file(&path")
            .expect("the truncate site must still exist");
        let guard_at = body
            .find("Ok(len_now) if len_now > file_len")
            .expect("the growth check must exist");
        assert!(
            guard_at < create_at,
            "the growth check sits BELOW the truncate, so a file the writer appended to during \
             the drain is zeroed before the check can refuse it -- destroying rows that were \
             never POSTed"
        );
    }

    use super::*;

    /// What [`split_unensured_out_of_tick_file`] did with one chunk.
    enum HeldSplit {
        /// Hold the whole file as before: not a tick rescue file, or the chunk
        /// names another table not yet ensured (`ticks` itself, or a depth row).
        HoldWholeFile,
        /// Moving the held lines failed; nothing from the chunk is posted.
        #[allow(dead_code)]
        Failed(std::io::Error),
        /// The chunk without the held lines, and how many lines were moved.
        Kept(Vec<u8>, u64),
    }

    /// B1 review 4 helper combining [`plan_unensured_split`] and [`commit_unensured_split_tracked`].
    fn split_unensured_out_of_tick_file(
        dir: &Path,
        spill_path: &Path,
        chunk: &[u8],
        ensured: crate::ilp_table_gate::EnsuredTables,
    ) -> HeldSplit {
        match plan_unensured_split(spill_path, chunk, ensured) {
            HeldPlan::HoldWholeFile => HeldSplit::HoldWholeFile,
            HeldPlan::Split {
                kept,
                rest,
                moved,
                lines,
            } => match commit_unensured_split_tracked(dir, &rest, &moved) {
                Ok(_) => {
                    metrics::counter!(SPILL_LINES_MOVED_TO_HELD_FILE_COUNTER).increment(lines);
                    HeldSplit::Kept(kept, lines)
                }
                Err(err) => HeldSplit::Failed(err),
            },
        }
    }

    fn cat(payload: &[u8], ranges: &[std::ops::Range<usize>]) -> Vec<u8> {
        let mut out = Vec::new();
        for r in ranges {
            out.extend_from_slice(&payload[r.clone()]);
        }
        out
    }

    #[test]
    fn ilp_chunk_ranges_splits_only_on_newlines() {
        let payload = b"aaaa\nbbbb\ncccc\n";
        let ranges = ilp_chunk_ranges(payload, 6);
        for r in &ranges {
            assert!(
                r.end == payload.len() || payload[r.end - 1] == b'\n',
                "a chunk must end on a newline or at end-of-payload, got {r:?}"
            );
        }
        assert!(
            ranges.len() > 1,
            "the cap must actually have forced a split"
        );
    }

    #[test]
    fn chunks_concatenate_back_to_the_exact_payload() {
        // THE zero-loss property. If the chunker ever drops or duplicates a
        // byte, replay writes the wrong rows — and every other assertion here
        // would still pass.
        for cap in [1usize, 2, 3, 5, 8, 13, 64, 4096] {
            let payload = b"cpu,host=a v=1i 1\ncpu,host=b v=2i 2\ncpu,host=c v=3i 3\n";
            let ranges = ilp_chunk_ranges(payload, cap);
            assert_eq!(
                cat(payload, &ranges),
                payload.to_vec(),
                "cap {cap} lost or duplicated bytes"
            );
        }
    }

    #[test]
    fn ilp_chunk_ranges_keeps_an_over_long_line_whole() {
        // Splitting it corrupts two rows; dropping it is silent loss. Whole is
        // the only option that keeps the data.
        let payload = b"aaaaaaaaaaaaaaaaaaaa\nbb\n";
        let ranges = ilp_chunk_ranges(payload, 4);
        assert_eq!(&payload[ranges[0].clone()], b"aaaaaaaaaaaaaaaaaaaa\n");
        assert_eq!(cat(payload, &ranges), payload.to_vec());
    }

    #[test]
    fn ilp_chunk_ranges_handles_a_payload_with_no_trailing_newline() {
        let payload = b"aaaa\nbbbb";
        let ranges = ilp_chunk_ranges(payload, 5);
        assert_eq!(cat(payload, &ranges), payload.to_vec());
        assert_eq!(ranges.last().expect("a chunk").end, payload.len());
    }

    #[test]
    fn ilp_chunk_ranges_on_empty_or_zero_cap_yields_nothing() {
        assert!(ilp_chunk_ranges(b"", 16).is_empty());
        assert!(
            ilp_chunk_ranges(b"a\n", 0).is_empty(),
            "a zero cap must not loop forever"
        );
    }

    #[test]
    fn list_spill_files_ignores_everything_that_is_not_an_ilp_file() {
        let dir = std::env::temp_dir().join(format!("tv-spill-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("ticks-dhan-1.ilp"), b"x\n").expect("write");
        std::fs::write(dir.join("ticks-dhan-2.ilp"), b"y\n").expect("write");
        std::fs::write(dir.join("notes.txt"), b"z\n").expect("write");
        std::fs::create_dir_all(dir.join("sub.ilp")).expect("subdir");

        let files = list_spill_files(&dir);
        assert_eq!(files.len(), 2, "only the two .ilp FILES may be listed");
        assert!(files[0] < files[1], "oldest hour must drain first");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_spill_files_on_a_missing_directory_is_not_an_error() {
        // A box that never spilled has no such directory, and that is health,
        // not a fault to report.
        let missing = std::env::temp_dir().join("tv-spill-does-not-exist-9f3a");
        let _ = std::fs::remove_dir_all(&missing);
        assert!(list_spill_files(&missing).is_empty());
    }

    #[test]
    fn write_url_points_at_the_questdb_write_endpoint() {
        assert_eq!(write_url("localhost", 9000), "http://localhost:9000/write");
    }

    #[test]
    fn register_replay_baseline_pre_registers_both_counters() {
        // No recorder is installed under test, so this asserts the call is
        // total and panic-free; the naming of the counters is pinned by the
        // source scan below.
        register_replay_baseline();
        let src = include_str!("tick_spill_replay.rs");
        let body = src
            .split("pub fn register_replay_baseline")
            .nth(1)
            .expect("register_replay_baseline must exist");
        // The closing brace is written as an escape, not a literal: a bare one
        // inside a string unbalances the brace-depth tracker in
        // .claude/hooks/banned-pattern-scanner.sh, which then stops treating this
        // module as test code and flags every `.expect()` below it.
        let decl = &body[..body.find("\n\u{7d}\n").unwrap_or(body.len())];
        assert!(decl.contains("tv_tick_spill_replayed_bytes_total"));
        assert!(decl.contains("tv_tick_spill_replay_failed_total"));
    }

    #[tokio::test]
    async fn replay_spill_dir_skips_an_empty_file_without_touching_it() {
        // An already-drained file must be left for the age-based pruner. If
        // replay re-truncated it every round its mtime would never age and it
        // would live forever.
        let dir = std::env::temp_dir().join(format!("tv-spill-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("ticks-dhan-1.ilp");
        std::fs::write(&path, b"").expect("write");
        let before = std::fs::metadata(&path).expect("meta").modified().ok();

        let client = crate::http_client::build_probe_client(1).expect("client");
        let outcome = replay_spill_dir(
            &dir,
            "http://127.0.0.1:1/write",
            &client,
            &test_spill_view(),
        )
        .await;

        assert_eq!(outcome.files_skipped_empty, 1);
        assert_eq!(outcome.files_replayed, 0);
        assert_eq!(outcome.files_failed, 0, "an empty file is not a failure");
        let after = std::fs::metadata(&path).expect("meta").modified().ok();
        assert_eq!(before, after, "an empty file must not be rewritten");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn replay_spill_dir_keeps_the_file_when_questdb_is_unreachable() {
        // The whole point of the tier: an unreachable database must never cost
        // the bytes. Port 1 is reserved and refuses immediately.
        let dir = std::env::temp_dir().join(format!("tv-spill-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("ticks-dhan-1.ilp");
        std::fs::write(&path, b"ticks value=1i 1\n").expect("write");

        let client = crate::http_client::build_probe_client(1).expect("client");
        let outcome = replay_spill_dir(
            &dir,
            "http://127.0.0.1:1/write",
            &client,
            &test_spill_view(),
        )
        .await;

        assert_eq!(outcome.files_failed, 1);
        assert_eq!(outcome.files_replayed, 0);
        assert_eq!(
            std::fs::read(&path).expect("read").len(),
            17,
            "a failed replay must leave the payload byte-for-byte intact"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn replay_spill_dir_on_a_missing_directory_is_a_no_op() {
        let missing = std::env::temp_dir().join("tv-spill-replay-absent-4c1e");
        let _ = std::fs::remove_dir_all(&missing);
        let client = crate::http_client::build_probe_client(1).expect("client");
        let outcome = replay_spill_dir(
            &missing,
            "http://127.0.0.1:1/write",
            &client,
            &test_spill_view(),
        )
        .await;
        assert_eq!(outcome, SpillReplayOutcome::default());
    }

    #[test]
    fn describe_send_error_never_echoes_a_url() {
        // reqwest's Display embeds the request URL, which can carry proxy
        // userinfo. Only the kind may reach a log line.
        let src = include_str!("tick_spill_replay.rs");
        let body = src
            .split("pub fn describe_send_error")
            .nth(1)
            .expect("describe_send_error must exist");
        // The closing brace is written as an escape, not a literal: a bare one
        // inside a string unbalances the brace-depth tracker in
        // .claude/hooks/banned-pattern-scanner.sh, which then stops treating this
        // module as test code and flags every `.expect()` below it.
        let decl = &body[..body.find("\n\u{7d}\n").unwrap_or(body.len())];
        assert!(
            !decl.contains("err)") || !decl.contains("format!"),
            "the kind is a &'static str; nothing may be formatted from the error"
        );
        for kind in ["timeout", "connect", "body", "decode", "other"] {
            assert!(decl.contains(kind), "missing kind {kind}");
        }
    }

    #[test]
    fn the_drain_loop_replays_before_it_sleeps() {
        // 2026-08-25. This loop slept `REPLAY_INTERVAL_SECS` BEFORE its first
        // round, and that ordering contributed to losing 1,695,983 ticks on
        // the live box in a single event: boot #1's WAL-replay flush was
        // rescued at 08:31:09, writing 544 MB; the deploy restarted the
        // process at 08:31:56, resetting this timer; boot #2's flush at
        // 08:33:44 was then REFUSED with "tick spill dir at or past its
        // 536870912-byte cap"; and this loop woke at ~08:37:12 and freed that
        // same 544 MB, minutes after the room was needed.
        //
        // Boot is precisely when the largest single flush of the process is
        // attempted, and a deploy restart makes boots happen twice in quick
        // succession while this timer resets through both. Sleeping through
        // that is exactly backwards.
        //
        // Swap the two statements back and this test fails.
        let src = include_str!("tick_spill_replay.rs");
        let body = src
            .split("async fn run_replay_loop")
            .nth(1)
            .expect("the drain loop must exist");
        let loop_body = &body[body.find("loop {").expect("the loop must exist")..];
        let first_sleep = loop_body
            .find("tokio::time::sleep")
            .expect("the loop must still pace itself");
        let first_replay = loop_body
            .find("replay_spill_dir(")
            .expect("the loop must still drain");
        assert!(
            first_replay < first_sleep,
            "the drain must run BEFORE the first sleep — a boot-time backlog is \
             the defining case, not an edge case"
        );
    }

    #[test]
    fn the_drain_round_runs_on_the_blocking_pool() {
        // 2026-10-03 (O(1) sweep S3). The round reads spill files with
        // `std::fs` and the trim lists and deletes files; both must run off
        // the tokio workers the frame drain shares.
        let src = include_str!("tick_spill_replay.rs");
        let body = src
            .split("async fn run_replay_loop")
            .nth(1)
            .expect("the drain loop must exist");
        let body = &body[..body.find("\n}\n").expect("the loop function must end")];
        let blocking = body
            .find("spawn_blocking(")
            .expect("the round must run on the blocking pool");
        for step in ["replay_spill_dir(", "prune_quarantine("] {
            let at = body.find(step).expect("the round step must exist");
            assert!(
                at > blocking,
                "`{step}` must run inside the spawn_blocking closure, not on a worker"
            );
        }
    }

    #[test]
    fn spawn_supervised_tick_spill_replay_uses_a_generous_request_timeout() {
        // The body can be 8 MiB and the server's slowness is WHY the file
        // exists. A probe-length timeout would convert a slow-but-working
        // recovery into a permanent failure loop.
        assert!(
            REPLAY_REQUEST_TIMEOUT_SECS >= 30,
            "a chunk POST needs far longer than the readiness probe's 2s"
        );
        assert!(
            REPLAY_INTERVAL_SECS >= 60,
            "the drain must be unhurried — the rows are safe on disk, and eagerness \
             adds write pressure to a database that just proved it had none to spare"
        );
        // Structural: the supervisor must respawn and must say so with a code.
        let src = include_str!("tick_spill_replay.rs");
        let body = src
            .split("\nfn spawn_supervised_spill_replay(")
            .nth(1)
            .expect("the supervised spawn must exist");
        // The closing brace is written as an escape, not a literal: a bare one
        // inside a string unbalances the brace-depth tracker in
        // .claude/hooks/banned-pattern-scanner.sh, which then stops treating this
        // module as test code and flags every `.expect()` below it.
        let decl = &body[..body.find("\n\u{7d}\n").unwrap_or(body.len())];
        assert!(
            decl.contains("TickFlush01WorkerRespawn"),
            "a silent respawn is the failure mode this supervisor exists to prevent"
        );
        assert!(
            decl.contains("loop {"),
            "the supervisor must respawn, not exit after one death"
        );
    }

    #[test]
    fn test_replay_policy_for_dir_holds_only_the_depth_directory() {
        assert!(is_depth_spill_dir(Path::new(
            crate::depth_persistence::DEPTH_SPILL_DIR
        )));
        assert!(!is_depth_spill_dir(Path::new(
            crate::tick_persistence::TICK_SPILL_DIR
        )));
        let src = include_str!("tick_spill_replay.rs");
        let body = src
            .split("async fn run_replay_loop")
            .nth(1)
            .expect("the replay loop must exist");
        let body = &body[..body.find("\n\u{7d}\n").unwrap_or(body.len())];
        // 2026-10-13 (top_volume spill plan item 5): the hold is the policy's.
        assert_eq!(
            replay_policy_for_dir(Path::new(crate::depth_persistence::DEPTH_SPILL_DIR)).hold,
            ReplayHold::InSession
        );
        // ⚠ CHANGED 2026-10-26 (plan item M1): ticks are held too, unless
        // their volume runs low.
        assert_eq!(
            replay_policy_for_dir(Path::new(crate::tick_persistence::TICK_SPILL_DIR)).hold,
            ReplayHold::InSessionUnlessLowDisk,
        );
        assert!(
            body.contains("let held = replay_held_at_unix(policy.hold, now_utc, || free_bytes);"),
            "a held round must consult the policy and the single-timestamp IST window"
        );
        assert!(
            body.contains("tv_depth_spill_replay_held_total"),
            "every held round must be counted"
        );
        let trim = body.find("prune_quarantine(").expect("trim");
        let held = body.find("let outcome = if held").expect("held branch");
        assert!(
            held < trim,
            "the quarantine trim still runs on a held round"
        );
    }

    use std::time::{Duration, Instant};

    /// How long [`tiny_server`] keeps waiting for the `n`-th connection before
    /// it gives up and lets the thread end.
    ///
    /// Generous on purpose: the tests build their client with
    /// `build_probe_client(5)`, so a legitimate request has a 5-second budget
    /// and a healthy run finishes in milliseconds. This is not a latency knob,
    /// it is the bound that turns "parked forever" into "returned".
    const TINY_SERVER_DEADLINE: Duration = Duration::from_secs(30);

    /// How long one accepted socket may take to deliver its request line.
    ///
    /// Without it a client that connects and then sends nothing parks the read
    /// instead of the accept — the same hang one layer in.
    const TINY_SERVER_READ_TIMEOUT: Duration = Duration::from_secs(5);

    /// A one-shot local HTTP server that answers `n` requests with `status`.
    ///
    /// # Why a real socket rather than a mock
    ///
    /// The success arm of [`replay_spill_dir`] is the arm that matters: it is
    /// what truncates the file and reports the bytes as recovered. A mock would
    /// prove only that the mock was called. Twenty lines of `TcpListener`
    /// exercise the real `reqwest` round trip, the real status check, and the
    /// real truncate — with no QuestDB and no new dependency.
    ///
    /// # Why the accept loop is DEADLINE-BOUNDED (2026-09-06)
    ///
    /// Until 2026-09-06 this performed exactly `n` BLOCKING `accept()` calls
    /// and every caller then joined the thread unconditionally. If the client
    /// opened fewer than `n` TCP connections — pooled-connection reuse, a retry
    /// landing on the same socket, any timing shift — the thread parked forever
    /// in `accept()`, `join()` never returned, and the whole test binary hung.
    ///
    /// That is measured, not theoretical. On CI run 34057591677 the test
    /// `replay_spill_dir_truncates_a_closed_file_and_leaves_the_live_one_intact`
    /// hung for 50 minutes and consumed the entire 60-minute `Coverage & Perf`
    /// job budget, while `Test (storage)` passed on the SAME commit in the same
    /// run in 1m35s. A plain `cargo test` and an llvm-cov-instrumented run
    /// differ only in timing, which is exactly what this shape is sensitive to.
    ///
    /// The deadline does not make a missing connection acceptable — it makes it
    /// LOUD. The thread returns, `join()` returns, and the caller's own
    /// assertions fail on the replay that did not happen, naming the cause in
    /// seconds instead of the job dying at its timeout with no verdict at all.
    ///
    /// The two `n > 1` call sites are the exposed ones (`n = 2` and `n = 3`);
    /// a single unconditional connection cannot under-run its own count.
    ///
    /// # Why the handle yields the SERVED COUNT (2026-09-07)
    ///
    /// An adversarial re-read of this fix found that bounding the loop is not
    /// enough on its own: a caller that only asserts on `replay_spill_dir`'s
    /// outcome cannot tell "the server answered 500" from "the server never
    /// ran at all", because a dead listener is dropped, the client gets
    /// `ECONNREFUSED`, and the replay reports the SAME failure tuple. That
    /// test would have passed green straight through the very hang this
    /// change exists to fix. The thread therefore returns how many requests
    /// it actually served, so a caller can assert the response was DELIVERED
    /// rather than merely that the round failed.
    fn tiny_server(status: &'static str, n: usize) -> (String, std::thread::JoinHandle<usize>) {
        tiny_server_with_deadline(status, n, TINY_SERVER_DEADLINE)
    }

    /// [`tiny_server`] with an explicit deadline, so the bound itself is
    /// testable without a test that waits 30 seconds to prove it.
    fn tiny_server_with_deadline(
        status: &'static str,
        n: usize,
        deadline: Duration,
    ) -> (String, std::thread::JoinHandle<usize>) {
        let (url, _stop, handle) = tiny_server_with_stop(status, n, deadline);
        (url, handle)
    }

    /// [`tiny_server_with_deadline`] with an explicit stop flag so callers that
    /// expect fewer than `n` requests can stay up under 10–20× TSan slowdown
    /// (bounded by `deadline`) and exit within ~5 ms once replay finishes.
    fn tiny_server_with_stop(
        status: &'static str,
        n: usize,
        deadline: Duration,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<usize>,
    ) {
        use std::io::{Read, Write};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        // Non-blocking so the loop can NOTICE the deadline and stop flag. A
        // blocking accept has nothing to notice them with, which is the entire
        // defect.
        listener.set_nonblocking(true).expect("set_nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let give_up_at = Instant::now() + deadline;
            let mut served = 0usize;
            while served < n {
                if Instant::now() >= give_up_at {
                    return served;
                }
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        // The accepted socket must be BLOCKING: it inherits
                        // nothing useful here, and a non-blocking read would
                        // return WouldBlock before the request arrived and we
                        // would answer an empty request.
                        let _ = sock.set_nonblocking(false);
                        let _ = sock.set_read_timeout(Some(TINY_SERVER_READ_TIMEOUT));
                        let mut buf = [0u8; 4096];
                        // One read is enough: we never inspect the body, and
                        // draining it fully would block on a request larger
                        // than the buffer.
                        let _ = sock.read(&mut buf);
                        let _ = sock.write_all(status.as_bytes());
                        let _ = sock.flush();
                        served = served.saturating_add(1);
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
                                | std::io::ErrorKind::ConnectionAborted
                        ) =>
                    {
                        if stop_bg.load(Ordering::Acquire) {
                            return served;
                        }
                        // WouldBlock is the normal no-pending-connection poll.
                        // Interrupted (EINTR) and ConnectionAborted
                        // (ECONNABORTED — a client that vanished between the
                        // SYN and our accept) are TRANSIENT: std does not
                        // retry `accept` for us, so returning here would end
                        // the server on a hiccup and hand the caller the same
                        // never-ran ambiguity the served count exists to
                        // remove. The deadline still bounds the retry.
                        //
                        // 5 ms: short enough that a real connection is served
                        // essentially immediately, long enough that the poll
                        // costs nothing across a whole suite.
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    // Anything else (EMFILE, EBADF, a closed listener) is not
                    // retryable — end, and report what was served so the
                    // caller's assertion names the shortfall.
                    Err(_) => return served,
                }
            }
            served
        });
        (format!("http://127.0.0.1:{port}/write"), stop, handle)
    }

    /// The accept loop must END when the `n`-th connection never arrives.
    ///
    /// This is the regression test for the 2026-09-06 CI hang: it asks for two
    /// connections, makes ZERO, and proves the thread terminated anyway.
    ///
    /// # Why the join runs on a helper thread
    ///
    /// A bite test for a HANG cannot simply call `join()`. If the bound is
    /// removed, that call parks and the TEST hangs rather than failing — which
    /// is the very outcome being fixed, and is worthless as a signal: a hung
    /// test looks identical to a slow one until the job dies at its timeout
    /// with no verdict. Joining on a helper thread and waiting on a channel
    /// converts "parked forever" into a NAMED assertion failure in five
    /// seconds. On failure the helper is deliberately left running: it is
    /// parked in `accept()`, which is exactly what the assertion reports.
    #[test]
    fn tiny_server_gives_up_instead_of_parking_when_a_connection_never_arrives() {
        // Two expected, none made — the shape that hung CI, with the deadline
        // shrunk so the bound is provable without a 30-second test.
        let (_url, server) = tiny_server_with_deadline(
            "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            2,
            Duration::from_millis(200),
        );

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let ended_cleanly = server.join().is_ok();
            let _ = tx.send(ended_cleanly);
        });

        let ended_cleanly = rx.recv_timeout(Duration::from_secs(5)).expect(
            "the accept loop must be deadline-bounded, and it never returned. \
             That is the hang which consumed the entire 60-minute Coverage & Perf \
             budget on CI run 34057591677 while Test (storage) passed on the same \
             commit in 1m35s",
        );
        assert!(
            ended_cleanly,
            "the server thread must end by deadline, not by panicking"
        );
    }

    /// The deadline must not cost a HEALTHY run anything: the same helper still
    /// serves every connection it promised.
    ///
    /// Without this, the test above could be satisfied by a server that never
    /// serves anyone — a bound that works by breaking the thing it bounds.
    ///
    /// # Why ONE pooled client, and why that is the point (2026-09-07)
    ///
    /// The first version of this test used two SEPARATE clients so neither
    /// could reuse the other's socket. That proved the deadline was harmless
    /// and proved nothing about the actual failure: every real call site — and
    /// `replay_spill_dir` itself — reuses ONE `build_probe_client` across all
    /// its requests, and `build_probe_client` sets no `pool_max_idle_per_host`,
    /// so reqwest keeps the connection alive by default. Under-connecting was
    /// never a hypothetical; it was the production shape.
    ///
    /// So this now drives two requests through ONE client and asserts the
    /// server SERVED both — the shape that can actually under-run.
    ///
    /// # ⚠ What this does NOT prove, measured 2026-09-07
    ///
    /// The `connection: close` header on every response was added in the same
    /// change on the theory that it is what stops reqwest pooling the socket.
    /// **Bite-tested, and the bite did NOT fire:** removing the header from
    /// this test leaves it passing with `served == 2`. The reason is in the
    /// accept loop above — `sock` is bound inside the `Ok((mut sock, _))` arm
    /// and DROPPED at the end of it, which sends FIN, so the helper closes
    /// every connection server-side whether or not the header says so. The
    /// header is therefore honest hygiene and redundant belt-and-braces, NOT
    /// the load-bearing mechanism, and it is recorded that way rather than
    /// claimed as a fix.
    ///
    /// Which leaves the original under-connection cause UNEXPLAINED. The
    /// deadline is what makes that survivable: whatever the mechanism, the
    /// thread ends and the caller's assertion names the shortfall in seconds
    /// instead of the job dying at its timeout with no verdict.
    #[test]
    fn tiny_server_still_serves_every_connection_it_promised() {
        let (url, server) = tiny_server_with_deadline(
            "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            2,
            Duration::from_secs(30),
        );

        // ONE client, reused — the shape `replay_spill_dir` actually uses.
        let client = crate::http_client::build_probe_client(5).expect("client");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        for _ in 0..2 {
            let sent = rt.block_on(async { client.post(&url).body("x").send().await.is_ok() });
            assert!(sent, "the server must answer a real request");
        }

        let served = server.join().expect("server thread");
        assert_eq!(
            served, 2,
            "a pooled client must still get two connections served — the helper drops each socket after answering, so the count is what proves it"
        );
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tv-spill-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[tokio::test]
    async fn replay_spill_dir_truncates_a_closed_file_and_leaves_the_live_one_intact() {
        // THE success arm, and the two outcomes are DIFFERENT by design.
        //
        // A CLOSED file (the hour rolled; no writer holds it) is emptied, not
        // deleted, so `prune_spill_files` can still tell a drained file from an
        // abandoned one.
        //
        // The CURRENT file — the last by name, the one the writer is still
        // appending to — is left BYTE-FOR-BYTE INTACT and its drained offset is
        // recorded instead. Emptying it would race the appender between the
        // size check and `File::create`, which is the third variant of the
        // append-destroying bug found on 2026-09-03. Bounded cost: at most one
        // hour of spill stays on disk until the rollover makes it closed.
        let dir = temp_dir("ok");
        let view = test_spill_view();
        let closed = dir.join("ticks-dhan-1.ilp");
        // PR DP-8: the live file carries the view's current hour (an older
        // hour, quiet, is closed even when it is the last file).
        let live = dir.join(format!("ticks-dhan-{}.ilp", live_spill_hour(&view)));
        let payload = b"ticks value=1i 1\nticks value=2i 2\n";
        std::fs::write(&closed, payload).expect("write closed");
        std::fs::write(&live, payload).expect("write live");

        let (url, server) = tiny_server(
            "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            2,
        );
        let client = crate::http_client::build_probe_client(5).expect("client");
        let outcome = replay_spill_dir(&dir, &url, &client, &view).await;
        let _ = server.join();

        assert_eq!(outcome.files_replayed, 2);
        assert_eq!(outcome.files_failed, 0);
        assert_eq!(outcome.bytes_replayed, (payload.len() as u64) * 2);
        // Audit DA-13b: the closed file is kept until the acks are confirmed.
        assert_eq!(outcome.files_awaiting_confirm, 1);
        assert_eq!(
            std::fs::metadata(&closed).expect("meta").len(),
            payload.len() as u64,
            "a closed file is emptied only after its acks are confirmed"
        );
        // A later round, two clean probes and the durability lag on: emptied,
        // with nothing POSTed (the server above served its two requests).
        let later = replay_spill_dir(&dir, &url, &client, &confirmed_spill_view(&view)).await;
        assert_eq!(later.files_failed, 0);
        assert_eq!(later.bytes_replayed, 0, "nothing is re-sent");

        assert_eq!(
            std::fs::metadata(&closed).expect("meta").len(),
            0,
            "a drained CLOSED file must be EMPTY, not absent — prune_spill_files \
             distinguishes the two and pages AGGREGATOR-DROP-01 on the other"
        );
        assert_eq!(
            std::fs::read(&live).expect("read live").as_slice(),
            payload.as_slice(),
            "the file the writer is still appending to must be left byte-for-byte \
             intact — truncating it races the appender and destroys whatever \
             landed between the size check and the truncate"
        );
        assert_eq!(
            super::resume_offset_for(&live),
            payload.len() as u64,
            "the live file's drained offset must be recorded, or the next round \
             re-sends the whole file and never converges"
        );
        super::forget_resume_offset(&live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_permanently_refused_file_is_quarantined_not_left_in_the_queue() {
        // A 4xx is not a transport failure: the bytes arrived and were
        // rejected, so no number of retries can change the outcome. The file
        // must SURVIVE byte-for-byte — the operator's manual replay of the
        // salvageable lines is still the recovery — but it must leave the
        // drain queue, because leaving it there strands every file behind it.
        //
        // Before 2026-08-25 this test asserted the file stayed put. That was
        // the bug: on that day one torn line kept a 512 MB file holding
        // 1,662,318 intact ticks from ever being attempted.
        let dir = temp_dir("refused");
        let path = dir.join("ticks-dhan-1.ilp");
        std::fs::write(&path, b"ticks value=1i 1\n").expect("write");

        let (url, server) = tiny_server(
            "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            1,
        );
        let client = crate::http_client::build_probe_client(5).expect("client");
        let outcome = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        let _ = server.join();

        assert_eq!(outcome.files_quarantined, 1);
        assert_eq!(outcome.files_replayed, 0);
        assert_eq!(outcome.bytes_replayed, 0);
        assert_eq!(
            outcome.files_failed, 0,
            "a quarantined file is handled, not failed — counting it as a \
             failure would keep reporting a backlog that is no longer blocked"
        );
        assert!(!path.exists(), "it must leave the drain queue");
        let moved = dir.join(QUARANTINE_DIR).join("ticks-dhan-1.ilp");
        assert_eq!(
            std::fs::read(&moved).expect("read"),
            b"ticks value=1i 1\n",
            "a refused replay must leave the payload byte-for-byte intact"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PR AA step 1: while the partition archiver holds the old-hour writers
    /// out, a spill round posts NOTHING, keeps the file byte for byte and
    /// ends (counted, not failed). Once the archiver lets go, the same file
    /// is posted. The URL of the held round points at a port nothing listens
    /// on, so a POST there would have read as a failed file.
    #[tokio::test]
    async fn test_spill_round_ends_when_quiesce_busy_files_kept() {
        let dir = temp_dir("quiesce-held");
        let path = dir.join("ticks-dhan-1.ilp");
        let payload = b"ticks value=1i 1\n";
        std::fs::write(&path, payload).expect("write");
        let client = crate::http_client::build_probe_client(5).expect("client");
        let quiesce = ArchiveQuiesce::new();
        let wait = std::time::Duration::from_millis(50);

        let archiver = quiesce.hold_writers(wait).await;
        assert!(archiver.is_some(), "the private lock starts free");
        let held = replay_spill_dir_quiesced(
            &dir,
            "http://127.0.0.1:9/write",
            &client,
            &test_spill_view(),
            &quiesce,
            wait,
            || false,
        )
        .await;
        assert_eq!(held.files_held_archive_quiesce, 1);
        assert_eq!(held.files_failed, 0, "a held file is deferred, not failed");
        assert_eq!(held.files_replayed, 0);
        assert_eq!(held.bytes_replayed, 0, "nothing is posted while held");
        assert_eq!(std::fs::read(&path).expect("read"), payload);
        assert_eq!(super::resume_offset_for(&path), 0, "no progress recorded");

        drop(archiver);
        let (url, server) = tiny_server(
            "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            1,
        );
        let released = replay_spill_dir_quiesced(
            &dir,
            &url,
            &client,
            &test_spill_view(),
            &quiesce,
            wait,
            || false,
        )
        .await;
        let _ = server.join();
        assert_eq!(released.files_held_archive_quiesce, 0);
        assert_eq!(
            released.files_replayed, 1,
            "the file is posted once released"
        );
        assert_eq!(released.bytes_replayed, payload.len() as u64);
        super::forget_resume_offset(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (2026-12-24): a round that started before the hold kept
    /// posting old rows after it began, because the clock was read once per
    /// round. The hold now ends the round at the next chunk: what was accepted
    /// stays accepted, the rest is sent after the close, and nothing is lost
    /// or sent twice.
    #[tokio::test]
    async fn test_regression_a_running_round_stops_when_the_in_session_hold_begins() {
        let dir = temp_dir("hold-mid-round");
        let path = dir.join("ticks-dhan-1.ilp");
        let line = format!("ticks,pad={} value=1i 1\n", "x".repeat(1_000));
        let lines = REPLAY_MAX_CHUNK_BYTES / line.len() + 100;
        let payload = line.repeat(lines);
        std::fs::write(&path, &payload).expect("write");
        let (url, server) = spawn_flip_server(std::sync::Arc::new(
            std::sync::atomic::AtomicBool::new(false),
        ))
        .await;
        let client = crate::http_client::build_probe_client(30).expect("client");
        let quiesce = ArchiveQuiesce::new();
        let wait = std::time::Duration::from_millis(50);
        let view = test_spill_view();

        // The hold begins after the first of the file's two chunks.
        let asked = std::cell::Cell::new(0_u32);
        let first = replay_spill_dir_quiesced(&dir, &url, &client, &view, &quiesce, wait, || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        })
        .await;
        assert_eq!(first.files_held_in_session, 1);
        assert_eq!(first.files_failed, 0, "held, not failed");
        let sent = first.bytes_replayed;
        assert!(sent > 0 && sent < payload.len() as u64, "one chunk only");
        assert_eq!(super::resume_offset_for(&path), sent);
        assert_eq!(std::fs::read(&path).expect("read"), payload.as_bytes());

        // Held from the start: nothing is sent.
        let held =
            replay_spill_dir_quiesced(&dir, &url, &client, &view, &quiesce, wait, || true).await;
        assert_eq!((held.files_held_in_session, held.bytes_replayed), (1, 0));

        // After the close: only the rest goes out.
        let after =
            replay_spill_dir_quiesced(&dir, &url, &client, &view, &quiesce, wait, || false).await;
        server.abort();
        assert_eq!(after.files_held_in_session, 0);
        assert_eq!(sent + after.bytes_replayed, payload.len() as u64);
        super::forget_resume_offset(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The wall clock holds a live round only, and only by its folder's own
    /// policy; the folders tests use are never held.
    #[test]
    fn test_hold_has_begun_reads_the_clock_for_a_live_view_only() {
        let dir = Path::new("/tmp/whatever");
        let mut view = test_spill_view();
        for hold in [ReplayHold::InSession, ReplayHold::InSessionUnlessLowDisk] {
            assert!(!super::hold_has_begun(hold, dir, &view));
        }
        view.live = true;
        assert!(!super::hold_has_begun(ReplayHold::Never, dir, &view));
        let src = include_str!("tick_spill_replay.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or_default();
        assert!(
            production.contains("|| hold_has_begun(hold, dir, view),"),
            "the drain must ask the clock again while a round runs"
        );
    }

    /// The spill drain loop does not start the framed depth replay in a
    /// round the quiesce lock held: the archiver is still copying.
    #[test]
    fn test_framed_replay_is_skipped_after_a_quiesce_held_text_round() {
        let src = include_str!("tick_spill_replay.rs");
        let body = src
            .split("async fn run_replay_loop")
            .nth(1)
            .expect("the drain loop must exist");
        let framed = body
            .find("replay_framed_spill_dir(")
            .expect("the framed replay must still run");
        let gate = body[..framed]
            .rfind("outcome.files_held_archive_quiesce == 0")
            .expect("the framed replay must be gated on a quiesce-free text round");
        assert!(gate < framed);
    }

    /// `absorb` adds the quiesce-held count like every other count.
    #[test]
    fn test_absorb_adds_files_held_archive_quiesce() {
        let mut a = SpillReplayOutcome {
            files_held_archive_quiesce: 1,
            files_held_in_session: 1,
            ..SpillReplayOutcome::default()
        };
        a.absorb(SpillReplayOutcome {
            files_held_archive_quiesce: 2,
            files_held_in_session: 2,
            ..SpillReplayOutcome::default()
        });
        assert_eq!(a.files_held_archive_quiesce, 3);
        assert_eq!(a.files_held_in_session, 3);
    }

    /// Audit K1: the streak counts only the SAME status, and resets.
    #[test]
    fn test_quarantine_streak_stops_at_three_of_the_same_status() {
        let mut streak = QuarantineStreak::default();
        assert!(!streak.record(400));
        assert!(!streak.record(400));
        assert!(streak.record(400), "the third 400 in a row stops the round");

        let mut mixed = QuarantineStreak::default();
        assert!(!mixed.record(400));
        assert!(!mixed.record(422), "a different status starts a new streak");
        assert!(!mixed.record(422));
        assert_eq!(mixed.count(), 2);
        mixed.reset();
        assert_eq!(mixed.count(), 0);
        assert!(!mixed.record(422), "a replayed file between them breaks it");
    }

    /// Audit K1: a QuestDB that refuses every file stops the round after
    /// three quarantines; the fourth file is never attempted and stays.
    #[tokio::test]
    async fn test_regression_three_quarantines_in_a_row_stop_the_round() {
        let dir = temp_dir("streak");
        for n in 1..=4 {
            std::fs::write(
                dir.join(format!("ticks-dhan-{n}.ilp")),
                b"ticks value=1i 1\n",
            )
            .expect("write");
        }
        // Ready to serve FOUR, so a fourth POST would be answered and counted:
        // `served == 3` proves the fourth file was never attempted (a server
        // that stopped at three would make an attempt read as a refused
        // connect, which looks the same in the outcome).
        let (url, stop, server) = tiny_server_with_stop(
            "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            4,
            Duration::from_secs(60),
        );
        let client = crate::http_client::build_probe_client(30).expect("client");
        let outcome = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        stop.store(true, std::sync::atomic::Ordering::Release);
        let served = server.join().expect("server thread");

        assert_eq!(
            served, 3,
            "exactly three refusals, the fourth file never sent"
        );
        assert_eq!(outcome.files_quarantined, 3);
        assert_eq!(
            outcome.files_failed, 1,
            "the stop is reported as a failed round"
        );
        assert_eq!(
            std::fs::read(dir.join("ticks-dhan-4.ilp")).expect("read"),
            b"ticks value=1i 1\n",
            "the fourth file must be left waiting, byte for byte"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit K1: a 401 is retried like a 5xx, never quarantined.
    #[tokio::test]
    async fn test_regression_a_401_keeps_the_file_waiting() {
        let dir = temp_dir("unauth");
        let path = dir.join("ticks-dhan-1.ilp");
        std::fs::write(&path, b"ticks value=1i 1\n").expect("write");
        let (url, server) = tiny_server(
            "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            1,
        );
        let client = crate::http_client::build_probe_client(5).expect("client");
        let outcome = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        let served = server.join().expect("server thread");

        assert_eq!(served, 1);
        assert_eq!(
            outcome.files_quarantined, 0,
            "a 401 is not a payload refusal"
        );
        assert_eq!(outcome.files_failed, 1, "the round stops as on a 5xx");
        assert_eq!(std::fs::read(&path).expect("read"), b"ticks value=1i 1\n");
        assert!(!dir.join(QUARANTINE_DIR).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failing_file_stops_the_whole_round() {
        // The spill exists because the database was already too slow. Pushing
        // the rest of the backlog at it is how a bounded tick loss becomes an
        // unbounded outage — so the SECOND file must not even be attempted.
        let dir = temp_dir("stop");
        let first = dir.join("ticks-dhan-1.ilp");
        let second = dir.join("ticks-dhan-2.ilp");
        std::fs::write(&first, b"ticks value=1i 1\n").expect("write");
        std::fs::write(&second, b"ticks value=2i 2\n").expect("write");

        let (url, server) = tiny_server(
            "HTTP/1.1 500 Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            1,
        );
        let client = crate::http_client::build_probe_client(5).expect("client");
        let outcome = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        let served = server.join().expect("server thread");

        // The response must have been DELIVERED, not merely absent.
        //
        // Without this line the test is VACUOUS: a server that never ran drops
        // its listener, the client gets ECONNREFUSED, and `replay_spill_dir`
        // reports the identical tuple below — one file failed, none replayed,
        // second file untouched. That is exactly the state the 2026-09-06 CI
        // hang produced, so this assertion is what makes the rest of the test
        // mean "the round stops on a 500" instead of "the round stops".
        assert_eq!(served, 1, "the 500 must actually have been served");
        assert_eq!(outcome.files_failed, 1, "exactly ONE file may be attempted");
        assert_eq!(outcome.files_replayed, 0);
        assert!(
            !std::fs::read(&second).expect("read").is_empty(),
            "the second file must be untouched — the round stops at the first failure"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn replay_spill_dir_drains_every_file_when_all_succeed() {
        // The multi-file loop: oldest hour first, and the round continues.
        let dir = temp_dir("many");
        for n in 1..=3 {
            std::fs::write(dir.join(format!("ticks-dhan-{n}.ilp")), b"ticks v=1i 1\n")
                .expect("write");
        }
        let (url, server) = tiny_server(
            "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            3,
        );
        let client = crate::http_client::build_probe_client(5).expect("client");
        let outcome = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        let _ = server.join();

        assert_eq!(outcome.files_replayed, 3);
        assert_eq!(outcome.files_failed, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn describe_send_error_reports_connect_and_timeout_by_kind() {
        // Both real failures, because the point of this function is that a
        // reqwest error's Display embeds the URL and must never be logged.
        let client = crate::http_client::build_probe_client(1).expect("client");

        let refused = client
            .post("http://127.0.0.1:1/write")
            .body(vec![1u8])
            .send()
            .await
            .expect_err("port 1 must refuse");
        assert_eq!(describe_send_error(&refused), "connect");

        // A listener that accepts and never answers: the client times out.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let hang = std::thread::spawn(move || {
            let _keep = listener.accept();
            std::thread::sleep(std::time::Duration::from_millis(2_500));
        });
        let timed_out = client
            .post(format!("http://127.0.0.1:{port}/write"))
            .body(vec![1u8])
            .send()
            .await
            .expect_err("a server that never answers must time out");
        assert_eq!(describe_send_error(&timed_out), "timeout");
        let _ = hang.join();
    }

    #[tokio::test]
    async fn the_supervised_drain_starts_and_stays_running() {
        // `run_replay_loop` builds its HTTP client and pre-registers both
        // counters BEFORE its first sleep, so a plain spawn-and-yield covers
        // that entry path — and the assertion that matters is that the
        // supervisor is still alive, because a drain that exits quietly is how
        // rescued ticks accumulate to the 512 MiB cap unnoticed.
        //
        // Paused time is deliberately NOT used: it needs tokio's `test-util`
        // feature, and adding a dependency feature to reach one sleep would be
        // a worse trade than covering the entry path directly.
        let dir = temp_dir("supervised");
        let handle = spawn_supervised_tick_spill_replay(dir.clone(), "127.0.0.1", 1, true);
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !handle.is_finished(),
            "the supervisor must keep running — a drain that exits quietly is \
             how rescued ticks accumulate to the cap unnoticed"
        );
        handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The permanent-vs-transient split IS the fix. A 5xx must still stop the
    /// round (pushing a backlog at a struggling server is how a bounded loss
    /// becomes an outage); a 4xx must not, because retrying a malformed byte
    /// can never succeed.
    #[test]
    fn permanent_refusal_is_only_the_three_payload_statuses() {
        for s in [400, 413, 422] {
            assert!(
                is_permanent_refusal(s),
                "{s} is a payload-level refusal — retrying it forever blocks the queue"
            );
        }
        // Audit K1: auth, path and proxy refusals say nothing about the bytes.
        // Quarantining on them set a healthy backlog aside one file at a time.
        for s in [401, 403, 404, 405, 409, 410, 411, 415, 451] {
            assert!(
                !is_permanent_refusal(s),
                "{s} is about the request or the endpoint, not the payload — it retries"
            );
        }
        // Transient by meaning despite being 4xx by number.
        assert!(!is_permanent_refusal(408), "408 is a timeout — it retries");
        assert!(
            !is_permanent_refusal(429),
            "429 is a rate limit — it retries"
        );
        // Server-side: the original stop-the-round reasoning still applies.
        for s in [500, 502, 503, 504] {
            assert!(
                !is_permanent_refusal(s),
                "{s} means QuestDB is struggling — the round must still stop"
            );
        }
        assert!(!is_permanent_refusal(200), "success is not a refusal");
    }

    /// Quarantine MOVES, never deletes. On 2026-08-25 the refused file still
    /// held 1,292 recoverable lines out of 1,293; a rescue tier that destroys
    /// what it cannot parse is worse than the loss it exists to prevent.
    #[test]
    fn quarantine_moves_the_file_and_preserves_every_byte() {
        let dir = temp_dir("quarantine");
        let spill = dir.join("ticks-dhan-1.ilp");
        let body = b"ticks,segment=NSE_EQ,feed=dhan security_id=1i 1\ntorn";
        std::fs::write(&spill, body).expect("write"); // APPROVED: test

        let moved = quarantine_spill_file(&dir, &spill).expect("quarantine"); // APPROVED: test

        assert!(!spill.exists(), "the file must leave the drain queue");
        assert!(moved.exists(), "and must still exist in quarantine");
        assert_eq!(
            std::fs::read(&moved).expect("read back"), // APPROVED: test
            body,
            "quarantine must preserve every byte — the surviving lines are \
             what the operator salvages"
        );
        assert_eq!(
            moved.parent().and_then(std::path::Path::file_name),
            Some(std::ffi::OsStr::new(QUARANTINE_DIR)),
            "it must land in the quarantine directory, not somewhere ad hoc"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-10-02: spill names recur per feed and hour, and a plain rename
    /// onto an already-quarantined file of the same name destroyed it.
    #[test]
    fn test_regression_quarantine_never_overwrites_an_existing_file() {
        let dir = temp_dir("quarantine-no-overwrite");
        let spill = dir.join("ticks-dhan-1.ilp");
        std::fs::write(&spill, b"first").expect("write"); // APPROVED: test
        let first = quarantine_spill_file(&dir, &spill).expect("q1"); // APPROVED: test
        std::fs::write(&spill, b"second").expect("write"); // APPROVED: test
        let second = quarantine_spill_file(&dir, &spill).expect("q2"); // APPROVED: test
        std::fs::write(&spill, b"third").expect("write"); // APPROVED: test
        let third = quarantine_spill_file(&dir, &spill).expect("q3"); // APPROVED: test
        assert_ne!(first, second);
        assert_ne!(second, third);
        assert_eq!(std::fs::read(&first).expect("r"), b"first"); // APPROVED: test
        assert_eq!(std::fs::read(&second).expect("r"), b"second"); // APPROVED: test
        assert_eq!(std::fs::read(&third).expect("r"), b"third"); // APPROVED: test
        assert!(second.to_string_lossy().ends_with("ticks-dhan-1.ilp.1"));
        assert!(third.to_string_lossy().ends_with("ticks-dhan-1.ilp.2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_free_quarantine_path_counts_a_dangling_link_as_occupied() {
        let dir = temp_dir("quarantine-free");
        let name = std::ffi::OsStr::new("x.ilp");
        assert_eq!(
            free_quarantine_path(&dir, name).expect("free"), // APPROVED: test
            dir.join("x.ilp")
        );
        std::os::unix::fs::symlink(dir.join("nowhere"), dir.join("x.ilp")).expect("link"); // APPROVED: test
        assert_eq!(
            free_quarantine_path(&dir, name).expect("free"), // APPROVED: test
            dir.join("x.ilp.1")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_depth_spill_dir_names_only_the_depth_directory() {
        assert!(is_depth_spill_dir(Path::new(
            crate::depth_persistence::DEPTH_SPILL_DIR
        )));
        assert!(!is_depth_spill_dir(Path::new(
            crate::tick_persistence::TICK_SPILL_DIR
        )));
        assert!(!is_depth_spill_dir(Path::new("/tmp/whatever")));
    }

    /// The depth quarantine is trimmed against the depth ceiling, not the
    /// tick one (until 2026-10-02 both used the tick ceiling).
    #[test]
    fn test_spill_max_bytes_for_dir_gives_depth_its_own_budget() {
        assert_eq!(
            spill_max_bytes_for_dir(Path::new(crate::depth_persistence::DEPTH_SPILL_DIR)),
            crate::depth_persistence::depth_spill_max_bytes()
        );
        assert_eq!(
            spill_max_bytes_for_dir(Path::new(crate::tick_persistence::TICK_SPILL_DIR)),
            crate::tick_persistence::tick_spill_max_bytes()
        );
        assert_eq!(
            spill_max_bytes_for_dir(Path::new("/tmp/whatever")),
            crate::tick_persistence::tick_spill_max_bytes()
        );
    }

    /// A one-shot HTTP responder: 400 for a payload containing `poison`,
    /// 204 otherwise. Hand-rolled on tokio rather than pulling a mock-server
    /// dependency in, because adding a crate needs operator approval and this
    /// is thirty lines.
    async fn spawn_selective_server() -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind"); // APPROVED: test
        let addr = listener.local_addr().expect("addr"); // APPROVED: test
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0_u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0); // APPROVED: test
                let body = String::from_utf8_lossy(&buf[..n]).to_string();
                let resp = if body.contains("poison") {
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/write"), handle)
    }

    /// The behaviour that actually stranded the data: a permanently-refused
    /// file must not prevent the NEXT file from being attempted.
    ///
    /// Bite-proof: make `is_permanent_refusal` return `false` and this fails
    /// at `files_replayed`, because the round stops at the poison file and the
    /// intact one behind it is never posted — precisely the live shape on
    /// 2026-08-25.
    #[tokio::test]
    async fn a_poison_file_does_not_strand_the_files_behind_it() {
        let dir = temp_dir("poison");
        // Oldest first by name, so `-1` is attempted before `-2`.
        std::fs::write(dir.join("ticks-dhan-1.ilp"), b"poison\n").expect("w1"); // APPROVED: test
        std::fs::write(
            dir.join("ticks-dhan-2.ilp"),
            b"ticks,segment=NSE_EQ,feed=dhan security_id=1i 1\n",
        )
        .expect("w2"); // APPROVED: test

        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let out = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        server.abort();

        assert_eq!(
            out.files_quarantined, 1,
            "the poison file must be set aside"
        );
        assert_eq!(
            out.files_replayed, 1,
            "and the file BEHIND it must still be replayed — this is the whole \
             defect: on 2026-08-25 a 512 MB file holding 1,662,318 intact ticks \
             was never once attempted, because a 401 KB file ahead of it kept \
             being refused and the round stopped there every time"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- PR17 (2026-10-04): one torn line no longer costs the whole file ---

    #[test]
    fn split_at_line_boundary_splits_whole_lines_near_the_middle() {
        let bytes = b"aa\nbb\ncc\ndd\n";
        let split = split_at_line_boundary(bytes, 0..bytes.len()).expect("splits");
        assert_eq!(split, 6, "the boundary nearest the middle");
        assert_eq!(&bytes[..split], b"aa\nbb\n");
        // A single line, with or without its newline, does not split.
        assert_eq!(split_at_line_boundary(b"aa\n", 0..3), None);
        assert_eq!(split_at_line_boundary(b"aaaa", 0..4), None);
        assert_eq!(split_at_line_boundary(b"", 0..0), None);
        // A sub-range of two lines splits between them.
        assert_eq!(split_at_line_boundary(bytes, 3..9), Some(6));
        // A torn tail (no final newline) is its own line.
        let torn = b"aa\nbbbbbbbb";
        assert_eq!(split_at_line_boundary(torn, 0..torn.len()), Some(3));
        // Regression B1 (2026-11-13): a newline escaped inside a string field
        // (`\` + LF, as the audit writers emit) is not a row end, so the
        // split never cuts a row in two; an escaped backslash before a real
        // newline still ends the row.
        let escaped = b"t x=1i 1\nt s=\"a\\\nb\" 2\n";
        assert_eq!(
            split_at_line_boundary(escaped, 0..escaped.len()),
            Some(9),
            "the newline at 16 is escaped inside the string, not a row end"
        );
        assert!(!is_row_end(escaped, 16));
    }

    #[test]
    fn test_is_row_end_counts_the_backslash_run() {
        assert!(
            !is_row_end(b"x\\\n", 2),
            "one backslash escapes the newline"
        );
        assert!(is_row_end(b"x\\\\\n", 3), "an escaped backslash does not");
        assert!(is_row_end(b"\n", 0));
        assert!(!is_row_end(b"x", 0), "not a newline");
        assert!(!is_row_end(b"x", 5), "out of range");
    }

    /// The defect: a torn line in the middle of a spill file used to
    /// quarantine the whole file, so the intact rows behind it never reached
    /// QuestDB. Now only the refused line is set aside, kept byte for byte.
    ///
    /// Bite-proof: make `isolate_refused_lines` return `WholeFile` and this
    /// fails at `files_quarantined`.
    #[tokio::test]
    async fn a_torn_line_is_set_aside_and_the_rest_of_the_file_is_replayed() {
        let dir = temp_dir("torn-mid");
        let path = dir.join("ticks-dhan-1.ilp");
        let body = b"ticks,segment=NSE_EQ,feed=dhan security_id=1i 1\n\
ticks,segment=NSE_EQ,feed=dhan security_id=2i 2\n\
ticks,segment=NSE_EQ,feed=dhan secupoison\n\
ticks,segment=NSE_EQ,feed=dhan security_id=3i 3\n\
ticks,segment=NSE_EQ,feed=dhan security_id=4i 4\n";
        std::fs::write(&path, body).expect("write"); // APPROVED: test

        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let out = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        server.abort();

        assert_eq!(
            out.files_quarantined, 0,
            "one bad line must not quarantine the file"
        );
        assert_eq!(out.files_failed, 0);
        assert_eq!(out.files_replayed, 1);
        assert_eq!(out.lines_set_aside, 1);
        let kept = std::fs::read(
            dir.join(QUARANTINE_DIR)
                .join(format!("ticks-dhan-1.ilp{REJECTED_LINES_SUFFIX}")),
        )
        .expect("the refused line is kept"); // APPROVED: test
        assert_eq!(kept, b"ticks,segment=NSE_EQ,feed=dhan secupoison\n");
        let line = b"ticks,segment=NSE_EQ,feed=dhan secupoison\n".len() as u64;
        assert_eq!(
            out.bytes_replayed,
            body.len() as u64 - line,
            "every other byte reached QuestDB"
        );
        forget_resume_offset(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A torn TAIL (the crash cut the last append) is set aside the same way
    /// and gets a newline in the kept file, so the next set-aside cannot join
    /// it.
    #[tokio::test]
    async fn a_torn_tail_is_set_aside_with_a_newline() {
        let dir = temp_dir("torn-tail");
        let path = dir.join("ticks-dhan-1.ilp");
        std::fs::write(
            &path,
            b"ticks,segment=NSE_EQ,feed=dhan security_id=1i 1\nticks,poison-torn",
        )
        .expect("write"); // APPROVED: test
        // A later hour's file, so `-1` is closed: only a CLOSED file's last
        // line without a newline is a crash-torn tail (audit DA-13b). On the
        // live file it is a line still being written and is left alone.
        std::fs::write(
            dir.join("ticks-dhan-2.ilp"),
            b"ticks,segment=NSE_EQ,feed=dhan security_id=2i 2\n",
        )
        .expect("write"); // APPROVED: test

        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let out = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        server.abort();

        assert_eq!(out.files_quarantined, 0);
        assert_eq!(out.lines_set_aside, 1);
        let kept = std::fs::read(
            dir.join(QUARANTINE_DIR)
                .join(format!("ticks-dhan-1.ilp{REJECTED_LINES_SUFFIX}")),
        )
        .expect("kept"); // APPROVED: test
        assert_eq!(kept, b"ticks,poison-torn\n");
        forget_resume_offset(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An HTTP responder that reads the WHOLE body (by `Content-Length`, so a
    /// full 8 MiB chunk is answered only after it arrived): 400 for a body
    /// containing `poison`, 503 for `busy` when `busy_is_transient`, 204
    /// otherwise.
    async fn spawn_full_body_server(
        busy_is_transient: bool,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
                    let n = sock.read(&mut buf).await.unwrap_or(0); // APPROVED: test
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
                let body = &req[body_start.unwrap_or(req.len()).min(req.len())..];
                let has = |needle: &[u8]| body.windows(needle.len()).any(|w| w == needle);
                let resp = if has(b"poison") {
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if busy_is_transient && has(b"busy") {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/write"), handle)
    }

    /// Audit K1: the POST cap covers the 64-line cap at every chunk size, so
    /// the LINE cap is the one that trips.
    #[test]
    fn test_replay_max_isolation_posts_follows_the_line_cap() {
        for lines in [1_usize, 2, 7, 100, 4_096, 60_000, 700_000] {
            let depth = (usize::BITS - lines.leading_zeros()) as usize;
            let needed = 2 * (REPLAY_MAX_REJECTED_LINES_PER_CHUNK + 1) * depth;
            assert!(
                replay_max_isolation_posts(lines) >= needed,
                "{lines} lines: 2 x 65 x depth POSTs must fit"
            );
        }
        assert!(
            replay_max_isolation_posts(60_000) > 1_024,
            "a full chunk needs more than the old fixed 1,024"
        );
        assert_eq!(
            replay_max_isolation_posts(0),
            replay_max_isolation_posts(1),
            "an empty chunk is treated as one line"
        );
    }

    /// Audit K1: sixty bad lines spread through a 60,000-line chunk need
    /// more than the old fixed 1,024 POSTs; with the cap following the line
    /// cap they are all isolated instead of the whole file being quarantined.
    #[tokio::test]
    async fn test_regression_sixty_bad_lines_in_a_full_chunk_are_isolated() {
        let mut chunk: Vec<u8> = Vec::with_capacity(60_000 * 16);
        for n in 0..60_000_usize {
            if n % 1_000 == 500 {
                chunk.extend_from_slice(b"ticks poison\n");
            } else {
                chunk.extend_from_slice(b"ticks v=1i 1\n");
            }
        }
        let chunk = bytes::Bytes::from(chunk);
        let (url, server) = spawn_full_body_server(false).await;
        let client = crate::http_client::build_probe_client(10).expect("client"); // APPROVED: test
        let verdict = isolate_refused_lines(&client, &url, &chunk, false).await;
        server.abort();
        match verdict {
            LineIsolation::Isolated(ranges) => {
                assert_eq!(ranges.len(), 60, "every bad line, and only those");
                for range in ranges {
                    assert_eq!(&chunk[range], b"ticks poison\n");
                }
            }
            other => assert!(
                matches!(other, LineIsolation::Isolated(_)),
                "expected the lines isolated, got {other:?}"
            ),
        }
    }

    /// Audit N1 (2026-10-04): a transient failure LATER in a file used to
    /// throw away what the round had finished, so the next round restarted
    /// at the old offset and set the same refused line aside a second time.
    ///
    /// The file holds a full first chunk with one torn line and a second
    /// chunk QuestDB answers 503. Round 1 sets the torn line aside, then
    /// stops at the 503. Round 2 must resume at the second chunk.
    ///
    /// Bite-proof: drop the `record_resume_offset` in the `failed` branch and
    /// round 2 re-sends the first chunk, isolates the torn line again, and the
    /// kept file holds it twice.
    #[tokio::test]
    async fn a_failure_later_in_a_file_does_not_set_the_same_line_aside_twice() {
        let dir = temp_dir("n1-resume");
        let path = dir.join("ticks-dhan-1.ilp");
        let torn: &[u8] = b"ticks,segment=NSE_EQ,feed=dhan secupoison\n";
        let mut body: Vec<u8> = Vec::with_capacity(REPLAY_MAX_CHUNK_BYTES + 4096);
        body.extend_from_slice(torn);
        let mut sid: u64 = 0;
        while body.len() <= REPLAY_MAX_CHUNK_BYTES {
            sid += 1;
            body.extend_from_slice(
                format!("ticks,segment=NSE_EQ,feed=dhan security_id={sid}i 1\n").as_bytes(),
            );
        }
        body.extend_from_slice(b"ticks,segment=NSE_EQ,feed=dhan busy=1i 1\n");
        std::fs::write(&path, &body).expect("write"); // APPROVED: test
        let client = crate::http_client::build_probe_client(30).expect("client"); // APPROVED: test

        let (url, server) = spawn_full_body_server(true).await;
        let first = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        server.abort();
        assert_eq!(first.lines_set_aside, 1, "round 1 sets the torn line aside");
        assert_eq!(first.files_failed, 1, "and stops at the 503");
        assert!(
            resume_offset_for(&path) > 0,
            "the finished first chunk is remembered"
        );

        let (url, server) = spawn_full_body_server(false).await;
        let second = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        server.abort();
        assert_eq!(second.files_failed, 0);
        assert_eq!(
            second.lines_set_aside, 0,
            "round 2 resumes past the first chunk and never isolates the torn line again"
        );
        let kept = std::fs::read(
            dir.join(QUARANTINE_DIR)
                .join(format!("ticks-dhan-1.ilp{REJECTED_LINES_SUFFIX}")),
        )
        .expect("kept"); // APPROVED: test
        assert_eq!(kept, torn, "the torn line is kept exactly once");
        forget_resume_offset(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Spill names recur (one per feed and hour). A quarantined file must not
    /// leave its resume offset for the next file of the same name, or that
    /// file starts part-way in and its first bytes are never replayed.
    ///
    /// Bite-proof: drop the `forget_resume_offset` in `quarantine_spill_file`
    /// and the offset survives the move.
    #[test]
    fn quarantining_a_file_forgets_its_resume_offset() {
        let dir = temp_dir("quarantine-forgets-offset");
        let spill = dir.join("ticks-dhan-1.ilp");
        std::fs::write(&spill, b"aaaa\nbbbb\n").expect("write"); // APPROVED: test
        record_resume_offset(&spill, 5);
        assert_eq!(resume_offset_for(&spill), 5);
        quarantine_spill_file(&dir, &spill).expect("quarantine"); // APPROVED: test
        assert_eq!(
            resume_offset_for(&spill),
            0,
            "a new file of the same name starts at the beginning"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A refusal no single line explains (every line refused: the table, not
    /// a row) still quarantines the whole file, as before PR17.
    #[tokio::test]
    async fn a_chunk_with_every_line_refused_still_quarantines_the_file() {
        let dir = temp_dir("all-refused");
        let path = dir.join("ticks-dhan-1.ilp");
        let body = b"poison 1\npoison 2\npoison 3\n";
        std::fs::write(&path, body).expect("write"); // APPROVED: test

        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let out = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        server.abort();

        assert_eq!(out.files_quarantined, 1);
        assert_eq!(out.lines_set_aside, 0);
        assert_eq!(
            std::fs::read(dir.join(QUARANTINE_DIR).join("ticks-dhan-1.ilp")).expect("moved"), // APPROVED: test
            body.to_vec(),
            "the file is moved intact"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The depth spill is ARRIVAL-clocked, so replay must judge it on the same
    /// clock the depth WRITER used — otherwise replay deletes precisely the rows
    /// the writer was just taught to keep.
    ///
    /// 15:41 IST is past the 15:39:59 window end but inside
    /// `ARRIVAL_GRACE_TAIL_SECS`. `DepthWriter` accepts such a book (the vendor's
    /// measured lag is p99 46.4 s, max 198.7 s). Before this fix, replay judged it
    /// on the exchange clock and DELETED it — and because a fully-refused file is
    /// truncated like any other, those bytes were gone permanently.
    ///
    /// Bite-proof in both directions: the first assert fails if the depth arm is
    /// reverted to the strict clock; the second fails if the grace is wrongly
    /// applied to exchange-clocked spills, which would admit genuinely late ticks.
    #[test]
    fn a_late_depth_spill_line_survives_replay_but_the_same_tick_line_does_not() {
        let late = 15 * 3600 + 46 * 60; // 15:46 IST — inside the arrival grace (Wave-19A: 15:45 close)
        let chunk = tick_line(late);

        let (kept_depth, dropped_depth) =
            retain_lines_in_open_window(chunk.as_bytes(), /* is_arrival_clock */ true);
        assert_eq!(
            dropped_depth, 0,
            "a 15:46 ARRIVAL-clocked row is inside the grace the depth writer \
             accepts; replay must not delete it (the file is truncated either \
             way, so a refusal here is permanent loss)"
        );
        assert_eq!(
            String::from_utf8(kept_depth).expect("utf8").lines().count(),
            1
        );

        let (kept_tick, dropped_tick) =
            retain_lines_in_open_window(chunk.as_bytes(), /* is_arrival_clock */ false);
        assert_eq!(
            dropped_tick, 1,
            "the SAME stamp on an EXCHANGE-clocked spill is genuinely out of \
             window — the grace must not leak onto the tick path"
        );
        assert!(kept_tick.is_empty());
    }

    /// The clock is chosen from the directory being drained, so the depth dir
    /// must be the one that maps to the arrival clock. Pins the mapping itself,
    /// not just the predicate: a rename of `DEPTH_SPILL_DIR` that missed the
    /// replay call site would otherwise silently restore the loss.
    #[test]
    fn the_depth_spill_dir_is_the_one_that_selects_the_arrival_clock() {
        use std::path::Path;
        let depth = dir_label(Path::new(crate::depth_persistence::DEPTH_SPILL_DIR));
        let tick = dir_label(Path::new(crate::tick_persistence::TICK_SPILL_DIR));
        assert_ne!(
            depth, tick,
            "the two spill dirs must be distinguishable, or replay cannot pick a clock"
        );
        assert_eq!(
            depth, "depth",
            "the replay call site compares against this label"
        );
    }

    // --- Audit DA-13b (2026-10-13): when a drained spill file may be emptied ---

    const GOOD_LINE: &[u8] = b"ticks,segment=NSE_EQ,feed=dhan security_id=1i 1\n";

    /// C4 / C15 / split 0: a 2xx is not proof of durable application. A
    /// drained closed file is emptied only once two clean probes ran after
    /// its last ack, the durability lag passed, and the sink is not suspect.
    ///
    /// Bite: make `drained_file_empty_verdict` return `Ok(())` and the file
    /// is emptied in the first round.
    #[tokio::test]
    async fn test_regression_da13b_a_drained_closed_file_waits_for_confirmed_acks() {
        let dir = temp_dir("da13b-confirm");
        let view = test_spill_view();
        let closed = dir.join("ticks-dhan-1.ilp");
        // PR DP-8: the live file carries an hour the view reads as open.
        let live = dir.join(format!("ticks-dhan-{}.ilp", live_spill_hour(&view)));
        std::fs::write(&closed, GOOD_LINE).expect("write"); // APPROVED: test
        std::fs::write(&live, GOOD_LINE).expect("write"); // APPROVED: test
        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let len = GOOD_LINE.len() as u64;
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);

        let first = replay_spill_dir(&dir, &url, &client, &view).await;
        assert_eq!(first.bytes_replayed, 2 * len);
        assert_eq!(first.files_awaiting_confirm, 1);
        assert_eq!(
            size(&closed),
            len,
            "not emptied on the round that POSTed it"
        );

        // One clean probe only.
        let mut one_probe = confirmed_spill_view(&view);
        one_probe.clean_probes = view.clean_probes + 1;
        let _ = replay_spill_dir(&dir, &url, &client, &one_probe).await;
        assert_eq!(size(&closed), len, "one clean probe can race the ack");

        // Two probes, inside the durability lag.
        let mut early = confirmed_spill_view(&view);
        early.now_unix_secs = view.now_unix_secs + 1;
        early.mono_secs = view.mono_secs + 1;
        let _ = replay_spill_dir(&dir, &url, &client, &early).await;
        assert_eq!(size(&closed), len, "inside the durability lag");

        // Everything else confirmed, but the sink is suspect now.
        let mut suspect = confirmed_spill_view(&view);
        suspect.suspect = true;
        let _ = replay_spill_dir(&dir, &url, &client, &suspect).await;
        assert_eq!(size(&closed), len, "a suspect sink empties nothing");

        let done = replay_spill_dir(&dir, &url, &client, &confirmed_spill_view(&view)).await;
        server.abort();
        assert_eq!(done.bytes_replayed, 0, "nothing re-sent");
        assert_eq!(size(&closed), 0, "emptied once the acks are confirmed");
        assert_eq!(size(&live), len, "the live file is never emptied");
        forget_resume_offset(&live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C4 / split 0: a suspicion episode that began after the ack (even one
    /// that ended between two rounds) means the ack may have been a lie, so
    /// the file is POSTed again rather than emptied.
    ///
    /// Bite: make `rewind_after_suspicion` never rewind and round 2 empties
    /// the file with nothing re-sent.
    #[tokio::test]
    async fn test_regression_da13b_a_suspicion_episode_after_the_ack_rewinds_the_file() {
        let dir = temp_dir("da13b-rewind");
        let closed = dir.join("ticks-dhan-1.ilp");
        std::fs::write(&closed, GOOD_LINE).expect("write"); // APPROVED: test
        std::fs::write(dir.join("ticks-dhan-2.ilp"), b"").expect("write"); // APPROVED: test
        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let len = GOOD_LINE.len() as u64;

        let view = test_spill_view();
        let first = replay_spill_dir(&dir, &url, &client, &view).await;
        assert_eq!(first.bytes_replayed, len);

        // Probes and lag satisfied, but an episode began (and ended) since.
        let mut after_episode = confirmed_spill_view(&view);
        after_episode.suspect_episodes = view.suspect_episodes + 1;
        let second = replay_spill_dir(&dir, &url, &client, &after_episode).await;
        assert_eq!(second.bytes_replayed, len, "the file is POSTed again");
        assert_eq!(
            std::fs::metadata(&closed).expect("m").len(),
            len,
            "and kept until the new acks are confirmed"
        );

        let third =
            replay_spill_dir(&dir, &url, &client, &confirmed_spill_view(&after_episode)).await;
        server.abort();
        assert_eq!(third.bytes_replayed, 0);
        assert_eq!(std::fs::metadata(&closed).expect("m").len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review finding (MED): an ack confirmed BEFORE a suspicion episode that
    /// began and ended between two rounds is settled by the episode's
    /// recorded start, not rewound; an ack the episode could have touched
    /// still is.
    ///
    /// Bite: drop the `settled_before_episode` arm of `confirmed_at` and the
    /// first rewind returns true.
    #[test]
    fn test_regression_da13b_an_ack_confirmed_before_an_episode_began_is_settled() {
        let path = temp_dir("da13b-episode-start").join("ticks-dhan-1.ilp");
        let view = test_spill_view();
        note_spill_ack(&path, &view, 0, 42);
        record_resume_offset(&path, 42);
        let lag = crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS;
        let mut after_episode = view;
        after_episode.suspect_episodes = view.suspect_episodes + 1;
        after_episode.clean_probes = view.clean_probes + 5;
        after_episode.now_unix_secs = view.now_unix_secs + 300;
        after_episode.mono_secs = view.mono_secs + 300;
        // The episode began after two clean probes and the lag had passed.
        after_episode.episode_start = Some(EpisodeStart {
            episode: after_episode.suspect_episodes,
            clean_probes: view.clean_probes + SPILL_EMPTY_CONFIRM_PROBES,
            unix_secs: view.now_unix_secs + lag,
            mono_secs: view.mono_secs + lag,
        });
        assert!(
            !rewind_after_suspicion(&path, &after_episode, "ticks"),
            "confirmed before the episode began: settled, never re-sent"
        );
        assert_eq!(resume_offset_for(&path), 42);
        assert_eq!(drained_file_empty_verdict(&path, &after_episode), Ok(()));

        // The same, but the episode began after only one clean probe: the
        // ack may be a lie, so its bytes are sent again.
        note_spill_ack(&path, &view, 42, 84);
        record_resume_offset(&path, 84);
        let mut early = after_episode;
        early.episode_start = Some(EpisodeStart {
            episode: early.suspect_episodes,
            clean_probes: view.clean_probes + 1,
            unix_secs: view.now_unix_secs + lag,
            mono_secs: view.mono_secs + lag,
        });
        // Two episodes since the ack, or no start record: doubt re-sends.
        let mut two_episodes = after_episode;
        two_episodes.suspect_episodes += 1;
        assert!(drained_file_empty_verdict(&path, &two_episodes).is_err());
        assert!(rewind_after_suspicion(&path, &early, "ticks"));
        assert_eq!(
            resume_offset_for(&path),
            42,
            "rewound to where the unconfirmed acks began, not to 0"
        );
        forget_resume_offset(&path);
    }

    /// A live view's ack is stamped with the monotonic clock read AT the ack,
    /// not the round's start: probes and time that passed during a long round,
    /// before the ack, must not count towards its confirmation, and a wall-clock
    /// jump cannot bypass `WATERMARK_DURABILITY_LAG_SECS`.
    #[test]
    fn test_regression_da13b_a_live_ack_is_stamped_at_the_ack_not_the_round_start() {
        let path = temp_dir("da13b-live-stamp").join("ticks-dhan-1.ilp");
        let mut round_start = test_spill_view();
        round_start.live = true;
        round_start.now_unix_secs = 0;
        round_start.mono_secs = 0;
        note_spill_ack(&path, &round_start, 0, 1);
        let mut later = round_start;
        later.live = false;
        later.clean_probes = u64::MAX / 2;
        later.now_unix_secs = 1_000_000;
        later.mono_secs = SpillSinkView::current().mono_secs.saturating_add(1);
        assert_eq!(
            drained_file_empty_verdict(&path, &later),
            Err("durability_lag"),
            "the ack was stamped at the monotonic clock, so a wall jump cannot bypass lag"
        );
        // Rewinding wall clock while advancing monotonic clock past lag confirms cleanly.
        later.now_unix_secs = 0;
        later.mono_secs = SpillSinkView::current()
            .mono_secs
            .saturating_add(crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS + 1);
        assert_eq!(
            drained_file_empty_verdict(&path, &later),
            Ok(()),
            "backward wall-clock step must not freeze monotonic durability confirmation"
        );
        forget_resume_offset(&path);
    }

    /// A stamp a round finds confirmed is settled, so a LATER episode does
    /// not rewind (and re-send) bytes whose acks were already confirmed
    /// before it began; the live hour file can be gigabytes.
    ///
    /// Bite: remove the settle arm of `rewind_after_suspicion` and the last
    /// call rewinds.
    #[test]
    fn test_regression_da13b_a_stamp_confirmed_before_an_episode_is_never_rewound() {
        let path = temp_dir("da13b-settle").join("ticks-dhan-1.ilp");
        let view = test_spill_view();
        note_spill_ack(&path, &view, 0, 42);
        record_resume_offset(&path, 42);
        let confirmed = confirmed_spill_view(&view);
        assert!(!rewind_after_suspicion(&path, &confirmed, "ticks"));
        let mut after_episode = confirmed;
        after_episode.suspect_episodes += 1;
        assert!(
            !rewind_after_suspicion(&path, &after_episode, "ticks"),
            "acks confirmed before the episode are settled"
        );
        assert_eq!(resume_offset_for(&path), 42, "the offset is kept");
        assert_eq!(drained_file_empty_verdict(&path, &after_episode), Ok(()));
        forget_resume_offset(&path);
    }

    /// C4: the replay loop holds the whole round while the sink is suspect.
    /// Source scan, because the loop's sleep makes a live run impractical.
    #[test]
    fn test_regression_da13b_the_replay_loop_holds_while_the_sink_is_suspect() {
        let src = include_str!("tick_spill_replay.rs");
        let body = src
            .split("async fn run_replay_loop")
            .nth(1)
            .expect("run_replay_loop must exist");
        let view_at = body
            .find("SpillSinkView::current()")
            .expect("the loop takes a view each round");
        let hold_at = body
            .find("if held || held_suspect")
            .expect("the round is held while the sink is suspect");
        let call_at = body
            .find("replay_spill_dir(")
            .expect("the loop still replays");
        assert!(view_at < hold_at && hold_at < call_at);
        let mut suspect = test_spill_view();
        suspect.suspect = true;
        assert_eq!(
            drained_file_empty_verdict(Path::new("no-such-spill-file"), &suspect),
            Err("sink_suspect")
        );
    }

    /// C2 / C16 / split 1: a file that is not last is still live when the hour
    /// in its name has not passed, when it was written recently, when its
    /// name does not parse, or when its hour is in the future.
    ///
    /// Bite: make `spill_file_may_still_be_appended` return `is_last` and
    /// every non-last "live" assertion below fails.
    #[test]
    fn test_regression_da13b_a_non_last_file_of_the_current_hour_or_recently_written_is_live() {
        let dir = temp_dir("da13b-live");
        let now = test_spill_view();
        let real_now = SpillSinkView::current();
        let hour_now = now.now_unix_secs / SPILL_FILE_HOUR_SECS;
        let check = |name: String, view: &SpillSinkView| {
            let p = dir.join(name);
            std::fs::write(&p, GOOD_LINE).expect("write"); // APPROVED: test
            let meta = std::fs::metadata(&p).expect("meta"); // APPROVED: test
            spill_file_may_still_be_appended(&p, &meta, false, view, "ticks")
        };
        assert!(
            !check("ticks-dhan-1.ilp".into(), &now),
            "an old hour, quiet for two hours: closed"
        );
        assert!(
            check("ticks-dhan-2.ilp".into(), &real_now),
            "written just now: live, whatever its name says"
        );
        assert!(
            check(format!("ticks-dhan-{hour_now}.ilp"), &now),
            "the current hour (a clock stepped back across the hour): live"
        );
        assert!(
            check(format!("ticks-dhan-{}.ilp", hour_now + 5), &now),
            "a future hour (a clock that stepped forward): live"
        );
        assert!(
            check("ticks-dhan-x.ilp".into(), &now),
            "a name that does not parse: live"
        );
        // PR DP-8: the last file follows the same rule: live while its hour
        // is open, closed once its hour ended and it has been quiet.
        let last = dir.join(format!("ticks-dhan-{}.ilp", live_spill_hour(&now)));
        std::fs::write(&last, GOOD_LINE).expect("write"); // APPROVED: test
        let meta = std::fs::metadata(&last).expect("meta"); // APPROVED: test
        assert!(spill_file_may_still_be_appended(
            &last, &meta, true, &now, "ticks"
        ));
        let old_last = dir.join("ticks-dhan-3.ilp");
        std::fs::write(&old_last, GOOD_LINE).expect("write"); // APPROVED: test
        let meta = std::fs::metadata(&old_last).expect("meta"); // APPROVED: test
        assert!(!spill_file_may_still_be_appended(
            &old_last, &meta, true, &now, "ticks"
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C2 / C16, end to end: the writer still appends to the current hour's
    /// file while a future-named file sorts last. It is never emptied.
    #[tokio::test]
    async fn test_regression_da13b_the_current_hour_file_is_never_emptied_when_not_last() {
        let dir = temp_dir("da13b-step");
        let view = test_spill_view();
        let hour_now = view.now_unix_secs / SPILL_FILE_HOUR_SECS;
        let current = dir.join(format!("ticks-dhan-{hour_now}.ilp"));
        let future = dir.join(format!("ticks-dhan-{}.ilp", hour_now + 3));
        std::fs::write(&current, GOOD_LINE).expect("write"); // APPROVED: test
        std::fs::write(&future, GOOD_LINE).expect("write"); // APPROVED: test
        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let _ = replay_spill_dir(&dir, &url, &client, &view).await;
        let _ = replay_spill_dir(&dir, &url, &client, &confirmed_spill_view(&view)).await;
        server.abort();
        assert_eq!(
            std::fs::metadata(&current).expect("m").len(),
            GOOD_LINE.len() as u64,
            "a file the writer may still append to is never emptied"
        );
        forget_resume_offset(&current);
        forget_resume_offset(&future);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C3 / C12: the last line of the live file without a newline is a line
    /// still being written. It is not POSTed, and the resume offset stays on
    /// the last newline, so the next round sends the whole line once.
    ///
    /// Bite: drop the live-file arm of the `None if eof` match and round 1
    /// POSTs the half line and resumes at the snapshot length.
    #[tokio::test]
    async fn test_regression_da13b_a_half_written_last_line_of_the_live_file_is_not_posted() {
        let dir = temp_dir("da13b-half");
        let live = dir.join("ticks-dhan-1.ilp");
        let half: &[u8] = b"ticks,segment=NSE_EQ,feed=dhan secu";
        let rest: &[u8] = b"rity_id=3i 3\n";
        let mut body = GOOD_LINE.to_vec();
        body.extend_from_slice(GOOD_LINE);
        body.extend_from_slice(half);
        std::fs::write(&live, &body).expect("write"); // APPROVED: test
        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        // The clock at the real time: the file was written just now, so its
        // half-written last line is still being written, not torn for good.
        let mut view = test_spill_view();
        view.now_unix_secs = SpillSinkView::current().now_unix_secs;
        let whole = 2 * GOOD_LINE.len() as u64;

        let first = replay_spill_dir(&dir, &url, &client, &view).await;
        assert_eq!(first.bytes_replayed, whole, "only whole lines are sent");
        assert_eq!(first.lines_set_aside, 0);
        assert_eq!(
            resume_offset_for(&live),
            whole,
            "resume on the last newline"
        );

        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&live)
            .expect("open"); // APPROVED: test
        std::io::Write::write_all(&mut f, rest).expect("append"); // APPROVED: test
        drop(f);
        let second = replay_spill_dir(&dir, &url, &client, &view).await;
        server.abort();
        assert_eq!(
            second.bytes_replayed,
            (half.len() + rest.len()) as u64,
            "the completed line is sent whole, once"
        );
        assert_eq!(second.lines_set_aside, 0);
        forget_resume_offset(&live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C6: a file drained while it was the live one is emptied once its hour
    /// has closed. Before, the fully-drained skip ran first and it never was.
    ///
    /// Bite: move the `resume_from == file_len` skip back above the empty-out.
    #[tokio::test]
    async fn test_regression_da13b_a_file_drained_while_live_is_emptied_after_its_hour_closes() {
        let dir = temp_dir("da13b-c6");
        let first_file = dir.join("ticks-dhan-1.ilp");
        std::fs::write(&first_file, GOOD_LINE).expect("write"); // APPROVED: test
        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let view = test_spill_view();
        let _ = replay_spill_dir(&dir, &url, &client, &view).await;
        assert_eq!(resume_offset_for(&first_file), GOOD_LINE.len() as u64);
        // The hour rolls over: a new file is now the last.
        let next = dir.join("ticks-dhan-2.ilp");
        std::fs::write(&next, GOOD_LINE).expect("write"); // APPROVED: test
        let _ = replay_spill_dir(&dir, &url, &client, &confirmed_spill_view(&view)).await;
        server.abort();
        assert_eq!(
            std::fs::metadata(&first_file).expect("m").len(),
            0,
            "a fully drained closed file must be emptied, not held for the life of the process"
        );
        forget_resume_offset(&next);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C10: a spill file the replay cannot stat, open, seek or re-check is
    /// counted on the replay-failed counter with a coded error. Source scan:
    /// running as root, a test cannot make an existing file unreadable.
    ///
    /// Bite: remove any one `note_spill_file_unreadable` call.
    #[test]
    fn test_regression_da13b_every_unreadable_branch_is_counted() {
        let tick = include_str!("tick_spill_replay.rs");
        let tick_fn = tick
            .split(concat!(
                "pub(crate) async ",
                "fn replay_spill_dir_quiesced("
            ))
            .nth(1)
            .expect("replay_spill_dir_quiesced (the body of replay_spill_dir)");
        let tick_fn = &tick_fn[..tick_fn.find("\n\u{7d}\n").unwrap_or(tick_fn.len())];
        for source in [
            "spill_stat_failed",
            "spill_open_failed",
            "spill_seek_failed",
            "spill_recheck_failed",
        ] {
            assert!(
                tick_fn.contains(&format!("note_spill_file_unreadable(&path, \"{source}\"")),
                "replay_spill_dir must count and log `{source}`"
            );
        }
        let depth = include_str!("depth_spill_frame.rs");
        let depth_fn = depth
            .split(concat!(
                "pub(crate) async ",
                "fn replay_framed_spill_dir_quiesced("
            ))
            .nth(1)
            .expect("replay_framed_spill_dir_quiesced (the body of replay_framed_spill_dir)");
        let depth_fn = &depth_fn[..depth_fn.find("\n\u{7d}\n").unwrap_or(depth_fn.len())];
        for source in [
            "spill_stat_failed",
            "spill_open_failed",
            "spill_recheck_failed",
        ] {
            assert!(
                depth_fn.contains(&format!("note_spill_file_unreadable(&path, \"{source}\"")),
                "replay_framed_spill_dir must count and log `{source}`"
            );
        }
        let helper = tick
            .split("pub(crate) fn note_spill_file_unreadable")
            .nth(1)
            .expect("helper");
        let helper = &helper[..helper.find("\n\u{7d}\n").unwrap_or(helper.len())];
        assert!(helper.contains("tv_tick_spill_replay_failed_total"));
        assert!(helper.contains("error!("));
        assert!(helper.contains("code = ErrorCode::"));
    }

    /// C11: when a later chunk is refused whole and the file is quarantined,
    /// the chunks QuestDB already accepted this round are counted as
    /// replayed, not reported as missing.
    ///
    /// Bite: drop the `landed_this_round` increment and `bytes_replayed`
    /// reads 0.
    #[tokio::test]
    async fn test_regression_da13b_a_whole_file_quarantine_counts_the_chunks_already_accepted() {
        let dir = temp_dir("da13b-c11");
        let path = dir.join("ticks-dhan-1.ilp");
        // Whole good lines up to just under one chunk, then a poison line long
        // enough to cross the chunk edge, so the first chunk is all good and
        // the second is all poison (refused whole).
        let mut body: Vec<u8> = Vec::with_capacity(REPLAY_MAX_CHUNK_BYTES + 1024);
        let mut sid: u64 = 0;
        loop {
            sid += 1;
            let line = format!("ticks,segment=NSE_EQ,feed=dhan security_id={sid}i 1\n");
            if body.len() + line.len() > REPLAY_MAX_CHUNK_BYTES - 64 {
                break;
            }
            body.extend_from_slice(line.as_bytes());
        }
        let good = body.len() as u64;
        body.extend_from_slice(format!("poison {}\n", "p".repeat(256)).as_bytes());
        // More refused lines than isolation may set aside, so the chunk is
        // refused WHOLE although the first chunk was accepted.
        for n in 0..=REPLAY_MAX_REJECTED_LINES_PER_CHUNK {
            body.extend_from_slice(format!("poison {n}\n").as_bytes());
        }
        std::fs::write(&path, &body).expect("write"); // APPROVED: test
        let (url, server) = spawn_full_body_server(false).await;
        let client = crate::http_client::build_probe_client(30).expect("client"); // APPROVED: test
        let view1 = test_spill_view();
        let out1 = replay_spill_dir(&dir, &url, &client, &view1).await;
        // Wave-32 F07: whole-file quarantine is deferred while the accepted
        // first chunk awaits DA-13b confirmation (2 clean probes + lag).
        assert_eq!(out1.files_quarantined, 0);
        assert_eq!(out1.files_awaiting_confirm, 1);
        assert!(path.exists(), "file must remain staged until confirmed");
        let confirmed = SpillSinkView {
            clean_probes: view1.clean_probes + SPILL_EMPTY_CONFIRM_PROBES,
            mono_secs: view1.mono_secs
                + crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS,
            ..view1
        };
        let out2 = replay_spill_dir(&dir, &url, &client, &confirmed).await;
        server.abort();
        assert_eq!(out2.files_quarantined, 1);
        assert_eq!(
            out2.bytes_replayed, good,
            "the accepted first chunk is in the database and is counted on confirmation"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- Audit DA-13b review (2026-10-13): the rewind and the accounting ---

    fn rejected_lines_of(dir: &Path, name: &str) -> Vec<u8> {
        std::fs::read(
            dir.join(QUARANTINE_DIR)
                .join(format!("{name}{REJECTED_LINES_SUFFIX}")),
        )
        .unwrap_or_default()
    }

    /// Review finding (HIGH): a rewind after a suspicion episode re-sends
    /// only the bytes whose acks were still unconfirmed, never the confirmed
    /// prefix. A line refused again on the re-send is kept again (2026-10-13
    /// (DA-13b review): a duplicate quarantine line is harmless, a dropped
    /// row is not), but the confirmed prefix's refused line is not.
    ///
    /// Bite: rewind to 0 and round 4 re-sends the prefix (bytes) and keeps
    /// poison A a second time.
    #[tokio::test]
    async fn test_regression_da13b_a_rewind_resends_only_the_unconfirmed_range_once() {
        let dir = temp_dir("da13b-rewind-range");
        let live = dir.join("ticks-dhan-1.ilp");
        let poison_a: &[u8] = b"ticks,poison=a 1\n";
        let poison_b: &[u8] = b"ticks,poison=b 2\n";
        let mut part_a = GOOD_LINE.to_vec();
        part_a.extend_from_slice(poison_a);
        let mut part_b = GOOD_LINE.to_vec();
        part_b.extend_from_slice(poison_b);
        part_b.extend_from_slice(GOOD_LINE);
        std::fs::write(&live, &part_a).expect("write"); // APPROVED: test
        let (url, server) = spawn_full_body_server(false).await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test

        // Round 1 drains part A (one line set aside); round 2 confirms it.
        let view = test_spill_view();
        let r1 = replay_spill_dir(&dir, &url, &client, &view).await;
        assert_eq!(r1.lines_set_aside, 1);
        let confirmed = confirmed_spill_view(&view);
        let _ = replay_spill_dir(&dir, &url, &client, &confirmed).await;

        // The writer appends part B; round 3 drains it (one more set aside).
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&live)
            .expect("open"); // APPROVED: test
        std::io::Write::write_all(&mut f, &part_b).expect("append"); // APPROVED: test
        drop(f);
        let r3 = replay_spill_dir(&dir, &url, &client, &confirmed).await;
        assert_eq!(r3.lines_set_aside, 1);

        // An episode begins before part B's acks are confirmed.
        let mut after_episode = confirmed_spill_view(&confirmed);
        after_episode.suspect_episodes += 1;
        let r4 = replay_spill_dir(&dir, &url, &client, &after_episode).await;
        server.abort();
        assert_eq!(
            r4.bytes_replayed,
            2 * GOOD_LINE.len() as u64,
            "only part B's good lines are sent again, not part A"
        );
        assert_eq!(r4.lines_set_aside, 1, "the re-sent refusal is kept again");
        let mut expected = poison_a.to_vec();
        expected.extend_from_slice(poison_b);
        expected.extend_from_slice(poison_b);
        assert_eq!(
            rejected_lines_of(&dir, "ticks-dhan-1.ilp"),
            expected,
            "poison A once (confirmed prefix), poison B once per pass"
        );
        forget_resume_offset(&live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review finding (MED): the torn last line of a CLOSED file is never
    /// POSTed, even when QuestDB would accept it (a line cut before its
    /// timestamp is valid ILP and would be stored at the server's time). It
    /// is set aside and counted.
    ///
    /// Bite: POST the tail (`None if eof => filled`) and `bytes_replayed`
    /// includes it while nothing is set aside.
    #[tokio::test]
    async fn test_regression_da13b_a_torn_tail_of_a_closed_file_is_never_posted() {
        let dir = temp_dir("da13b-torn-closed");
        let closed = dir.join("ticks-dhan-1.ilp");
        let torn: &[u8] = b"ticks,segment=NSE_EQ,feed=dhan security_id=3i";
        let mut body = GOOD_LINE.to_vec();
        body.extend_from_slice(torn);
        std::fs::write(&closed, &body).expect("write"); // APPROVED: test
        std::fs::write(dir.join("ticks-dhan-2.ilp"), GOOD_LINE).expect("write"); // APPROVED: test
        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let out = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        server.abort();
        assert_eq!(
            out.bytes_replayed,
            2 * GOOD_LINE.len() as u64,
            "the torn fragment is not sent"
        );
        assert_eq!(out.lines_set_aside, 1);
        let mut kept = torn.to_vec();
        kept.push(b'\n');
        assert_eq!(rejected_lines_of(&dir, "ticks-dhan-1.ilp"), kept);
        assert_eq!(resume_offset_for(&closed), body.len() as u64);
        forget_resume_offset(&closed);
        forget_resume_offset(&dir.join("ticks-dhan-2.ilp"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review finding (LOW): a live file whose only new bytes are a line
    /// still being written made no progress, so it is not counted as
    /// replayed (it read as a recovery every 300 s).
    ///
    /// Bite: count `files_replayed` when `accepted == 0`.
    #[tokio::test]
    async fn test_regression_da13b_a_live_file_with_only_a_partial_line_is_not_counted() {
        let dir = temp_dir("da13b-partial-count");
        let live = dir.join("ticks-dhan-1.ilp");
        let mut body = GOOD_LINE.to_vec();
        body.extend_from_slice(b"ticks,segment=NSE_EQ,feed=dhan secu");
        std::fs::write(&live, &body).expect("write"); // APPROVED: test
        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        // The clock at the real time: the file was written just now, so its
        // partial last line is still being written.
        let mut view = test_spill_view();
        view.now_unix_secs = SpillSinkView::current().now_unix_secs;
        let first = replay_spill_dir(&dir, &url, &client, &view).await;
        assert_eq!(first.files_replayed, 1);
        let second = replay_spill_dir(&dir, &url, &client, &view).await;
        server.abort();
        assert_eq!(second.files_replayed, 0, "no progress, no count");
        assert_eq!(second.bytes_replayed, 0);
        forget_resume_offset(&live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review findings (MED): a quarantine reports how much is CONFIRMED in
    /// the database (not merely acknowledged), and the length as it is when
    /// the file is moved (a live file grows while it is read).
    ///
    /// Bite: report `resume_from` as confirmed, or the round-start length.
    #[test]
    fn test_regression_da13b_a_quarantine_reports_confirmed_rows_and_the_current_length() {
        let dir = temp_dir("da13b-report");
        let path = dir.join("ticks-dhan-1.ilp");
        std::fs::write(&path, vec![b'x'; 300]).expect("write"); // APPROVED: test
        let view = test_spill_view();
        // Bytes 100..200 were acknowledged last round and are not confirmed.
        note_spill_ack(&path, &view, 100, 200);
        let report = quarantine_report(&path, &view, 200, 50, 250);
        assert_eq!(report.confirmed_through, 100);
        assert_eq!(report.acked_through, 250);
        assert_eq!(report.len_now, 300, "re-read now, not the 250 at the start");
        assert_eq!(report.unreplayed_bytes(), 200);
        // Once confirmed, everything before the round's start is confirmed.
        let confirmed = confirmed_spill_view(&view);
        let report = quarantine_report(&path, &confirmed, 200, 50, 250);
        assert_eq!(report.confirmed_through, 200);
        forget_resume_offset(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review finding (LOW): the over-long-line quarantine counts the chunks
    /// already accepted, like the whole-file refusal.
    ///
    /// Bite: drop the `landed_this_round` increment in that branch.
    #[tokio::test]
    async fn test_regression_da13b_an_over_long_line_quarantine_counts_accepted_chunks() {
        let dir = temp_dir("da13b-over-long");
        let path = dir.join("ticks-dhan-1.ilp");
        let mut body = GOOD_LINE.to_vec();
        body.extend_from_slice(GOOD_LINE);
        body.resize(body.len() + REPLAY_STREAM_BUFFER_BYTES + 1024, b'x');
        std::fs::write(&path, &body).expect("write"); // APPROVED: test
        drop(body);
        let (url, server) = spawn_selective_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let view1 = test_spill_view();
        let out1 = replay_spill_dir(&dir, &url, &client, &view1).await;
        assert_eq!(out1.files_quarantined, 0);
        assert_eq!(out1.files_awaiting_confirm, 1);
        assert!(path.exists(), "file must remain staged until confirmed");
        let confirmed = SpillSinkView {
            clean_probes: view1.clean_probes + SPILL_EMPTY_CONFIRM_PROBES,
            mono_secs: view1.mono_secs
                + crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS,
            ..view1
        };
        let out2 = replay_spill_dir(&dir, &url, &client, &confirmed).await;
        server.abort();
        assert_eq!(out2.files_quarantined, 1);
        assert_eq!(out2.bytes_replayed, 2 * GOOD_LINE.len() as u64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review finding (LOW): the view reads the episode count before AND
    /// after the suspect flag, and reads "suspect" when they differ, so an
    /// episode beginning mid-read can never yield "not suspect" with the new
    /// count. Source scan: the race is nanoseconds wide.
    ///
    /// Bite: read the count after the flag only.
    #[test]
    fn test_regression_da13b_the_view_reads_the_episode_count_around_the_suspect_flag() {
        let src = include_str!("tick_spill_replay.rs");
        let body = src
            .split("pub fn current() -> Self {")
            .nth(1)
            .expect("current()");
        let body = &body[..body.find("\n    }\n").unwrap_or(body.len())];
        let before = body
            .find("let episodes_before = wm.suspect_episode_count();")
            .expect("count read first");
        let flag = body.find("wm.is_sink_suspect()").expect("flag read");
        let after = body
            .find("let episodes_after = wm.suspect_episode_count();")
            .expect("count read again");
        assert!(before < flag && flag < after);
        assert!(body.contains("suspect || episodes_before != episodes_after"));
    }

    // --- DA-13b review, round 2 (2026-10-13): C1 to C7 ---

    /// Counts one counter name, every label set summed, through a recorder
    /// scoped with `metrics::with_local_recorder` (never a global install, so
    /// parallel tests cannot steal each other's counts). Same shape as the
    /// one in `seal_spill`'s tests; shared with `depth_spill_frame`'s tests.
    #[derive(Clone)]
    pub(crate) struct OneCounterRecorder {
        name: &'static str,
        total: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    struct OneCounter {
        total: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl metrics::CounterFn for OneCounter {
        fn increment(&self, value: u64) {
            self.total
                .fetch_add(value, std::sync::atomic::Ordering::Relaxed);
        }
        fn absolute(&self, _: u64) {}
    }

    impl metrics::Recorder for OneCounterRecorder {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            if key.name() == self.name {
                metrics::Counter::from_arc(std::sync::Arc::new(OneCounter {
                    total: std::sync::Arc::clone(&self.total),
                }))
            } else {
                metrics::Counter::noop()
            }
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    impl OneCounterRecorder {
        pub(crate) fn new(name: &'static str) -> Self {
            Self {
                name,
                total: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            }
        }

        /// Runs `fut` to completion on `rt`, on THIS thread, with this
        /// recorder installed for this thread only, and returns what it
        /// returned and how much the counter moved. Tasks the test spawned
        /// on `rt` (a test server) run on its worker threads.
        // TEST-EXEMPT: test-only helper (inside #[cfg(test)], shared with depth_spill_frame's tests)
        pub(crate) fn count_during<F: std::future::Future>(
            &self,
            rt: &tokio::runtime::Runtime,
            fut: F,
        ) -> (F::Output, u64) {
            let before = self.total.load(std::sync::atomic::Ordering::Relaxed);
            let out = metrics::with_local_recorder(self, || rt.block_on(fut));
            let after = self.total.load(std::sync::atomic::Ordering::Relaxed);
            (out, after.saturating_sub(before))
        }
    }

    /// A multi-thread runtime for the counter tests: `block_on` runs the
    /// replay on the calling thread (where the local recorder is), the test
    /// server on the workers.
    pub(crate) fn counter_test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime") // APPROVED: test
    }

    /// A test server that answers 204 to everything until `refuse` is set,
    /// then 400 to any body holding `flip`. Models the C1 shape: the first
    /// pass's 2xx (from a suspended table) for a row QuestDB refuses on the
    /// re-send. Shared with `depth_spill_frame`'s tests.
    pub(crate) async fn spawn_flip_server(
        refuse: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
                    let n = sock.read(&mut buf).await.unwrap_or(0); // APPROVED: test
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
                let body = &req[body_start.unwrap_or(req.len()).min(req.len())..];
                let flip = body.windows(4).any(|w| w == b"flip");
                let resp = if flip && refuse.load(std::sync::atomic::Ordering::SeqCst) {
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/write"), handle)
    }

    /// C1 (tick): the first pass got a 2xx for every line (from a suspended
    /// table); after the episode the re-send is refused for one line. That
    /// line is the only copy of the row and must be kept in quarantine and
    /// counted, although it lies below `resend_through`.
    ///
    /// Bite: put back the `if repeat { ...; continue; }` skip in the
    /// isolated arm and round 2 keeps nothing, then empties the file.
    #[tokio::test]
    async fn test_regression_da13b_a_repeat_refusal_is_set_aside() {
        let dir = temp_dir("da13b-c1-tick");
        let closed = dir.join("ticks-dhan-1.ilp");
        let flip: &[u8] = b"ticks,flip=1 security_id=9i 1\n";
        let mut body = GOOD_LINE.to_vec();
        body.extend_from_slice(flip);
        std::fs::write(&closed, &body).expect("write"); // APPROVED: test
        std::fs::write(dir.join("ticks-dhan-2.ilp"), b"").expect("write"); // APPROVED: test
        let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (url, server) = spawn_flip_server(std::sync::Arc::clone(&refuse)).await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test

        let view = test_spill_view();
        let first = replay_spill_dir(&dir, &url, &client, &view).await;
        assert_eq!(first.bytes_replayed, body.len() as u64, "all acked");
        assert_eq!(first.lines_set_aside, 0);

        refuse.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut after_episode = confirmed_spill_view(&view);
        after_episode.suspect_episodes += 1;
        let second = replay_spill_dir(&dir, &url, &client, &after_episode).await;
        assert_eq!(second.lines_set_aside, 1, "the refused re-send is kept");
        assert_eq!(rejected_lines_of(&dir, "ticks-dhan-1.ilp"), flip);

        // Confirmed: the file is emptied, and the row survives in quarantine.
        let _ = replay_spill_dir(&dir, &url, &client, &confirmed_spill_view(&after_episode)).await;
        server.abort();
        assert_eq!(std::fs::metadata(&closed).expect("m").len(), 0);
        assert_eq!(rejected_lines_of(&dir, "ticks-dhan-1.ilp"), flip);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C1 (tick): lines the window filter refuses on a re-send are counted
    /// too, never dropped without a count.
    ///
    /// Bite: put back `&& !repeat` on the out-of-window count and round 2
    /// counts 0.
    #[test]
    fn test_regression_da13b_repeat_out_of_window_lines_are_counted() {
        let dir = temp_dir("da13b-c1-window");
        let closed = dir.join("ticks-dhan-1.ilp");
        let mut body = tick_line(12 * 3600).into_bytes();
        body.extend_from_slice(tick_line(22 * 3600).as_bytes());
        std::fs::write(&closed, &body).expect("write"); // APPROVED: test
        std::fs::write(dir.join("ticks-dhan-2.ilp"), b"").expect("write"); // APPROVED: test
        let rt = counter_test_runtime();
        let (url, server) = rt.block_on(spawn_selective_server());
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let rec = OneCounterRecorder::new("tv_spill_replay_rows_out_of_window_refused_total");
        let view = test_spill_view();
        let (_, first) = rec.count_during(&rt, replay_spill_dir(&dir, &url, &client, &view));
        assert_eq!(first, 1);
        let mut after_episode = confirmed_spill_view(&view);
        after_episode.suspect_episodes += 1;
        let (second, counted) =
            rec.count_during(&rt, replay_spill_dir(&dir, &url, &client, &after_episode));
        server.abort();
        assert!(second.bytes_replayed > 0, "the file was sent again");
        assert_eq!(counted, 1, "the re-sent out-of-window line is counted");
        forget_resume_offset(&closed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C2: a non-last file whose hour ended less than the quiet period ago
    /// is still live, even when its last write is long past: a rescue that
    /// read the clock in that hour may still be opening it.
    ///
    /// Bite: drop the `+ SPILL_LIVE_FILE_QUIET_SECS` on the hour end and the
    /// first assert fails.
    #[test]
    fn test_regression_da13b_a_file_is_closed_only_a_quiet_period_after_its_hour() {
        let dir = temp_dir("da13b-c2");
        let real = SpillSinkView::current();
        // An hour well ahead of the real clock, so the file's real mtime is
        // hours before the view's instant (quiet by mtime).
        let hour = real.now_unix_secs / SPILL_FILE_HOUR_SECS + 5;
        let path = dir.join(format!("ticks-dhan-{hour}.ilp"));
        std::fs::write(&path, GOOD_LINE).expect("write"); // APPROVED: test
        let meta = std::fs::metadata(&path).expect("meta"); // APPROVED: test
        let hour_end = (hour + 1) * SPILL_FILE_HOUR_SECS;
        let mut view = test_spill_view();
        view.now_unix_secs = hour_end + SPILL_LIVE_FILE_QUIET_SECS - 1;
        assert!(
            !spill_file_closed_and_quiet(&path, &meta, &view),
            "the hour ended under the quiet period ago: still live"
        );
        assert!(spill_file_may_still_be_appended(
            &path, &meta, false, &view, "ticks"
        ));
        view.now_unix_secs = hour_end + SPILL_LIVE_FILE_QUIET_SECS;
        assert!(spill_file_closed_and_quiet(&path, &meta, &view));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-12-24 audit: a drained file of the current hour waits for the
    /// round that empties it, for a bounded time only.
    #[test]
    fn test_drained_file_waits_to_be_emptied_only_until_the_next_rounds() {
        let hour = 700_000_u64;
        let start = hour * SPILL_FILE_HOUR_SECS;
        let path = temp_dir("drained-waits").join(format!("depth-dhan-{hour}.dspl"));
        let waits = |len, now| drained_file_waits_to_be_emptied(&path, len, now);
        assert!(!waits(42, start + 60), "undrained: pending, counted there");
        record_resume_offset(&path, 42);
        assert!(!waits(42, start - 1), "an hour that has not begun");
        assert!(waits(42, start), "drained, still full size");
        let quiet_end = start + SPILL_FILE_HOUR_SECS + SPILL_LIVE_FILE_QUIET_SECS;
        assert!(waits(42, quiet_end), "closed, the next round empties it");
        assert!(!waits(0, quiet_end), "emptied");
        assert!(!waits(42, quiet_end + 2 * REPLAY_INTERVAL_SECS), "bounded");
        let odd = path.with_file_name("notes.dspl");
        assert!(!drained_file_waits_to_be_emptied(&odd, 42, start));
        forget_resume_offset(&path);
    }

    /// C3: the rewind lowers the offset BEFORE it clears the acks, and the
    /// archive's check reads the offset on both sides of the acks, so no
    /// interleaving reads a drained file with nothing unconfirmed. The race
    /// is a few instructions wide, so the order is pinned by a source scan
    /// and the mid-rewind state by a direct check.
    ///
    /// Bite: clear `pending` before `rewind_resume_offset`, or drop either
    /// offset read in `spill_file_pending`.
    #[test]
    fn test_regression_da13b_a_rewind_never_reads_drained_with_nothing_pending() {
        let src = include_str!("tick_spill_replay.rs");
        let rewind = src
            .split("pub(crate) fn rewind_after_suspicion(")
            .nth(1)
            .expect("rewind_after_suspicion");
        let rewind = &rewind[..rewind.find("\n\u{7d}\n").unwrap_or(rewind.len())];
        let lowered = rewind
            .find("rewind_resume_offset(path, rewind_to);")
            .expect("the rewind lowers the offset");
        let cleared = rewind
            .rfind("state.pending = None;")
            .expect("the rewind clears the acks");
        assert!(
            lowered < cleared,
            "offset lowered before the acks are cleared"
        );
        let helper = src
            .split("pub fn spill_file_pending(")
            .nth(1)
            .expect("spill_file_pending");
        let helper = &helper[..helper.find("\n\u{7d}\n").unwrap_or(helper.len())];
        let first = helper.find("resume_offset_for(path)").expect("offset read");
        let ack = helper.find("has_unconfirmed_ack(path)").expect("ack read");
        let again = helper
            .rfind("resume_offset_for(path)")
            .expect("offset re-read");
        assert!(first < ack && ack < again, "offset, acks, offset");
        let archive = include_str!("partition_archive.rs");
        assert!(archive.contains("crate::tick_spill_replay::spill_file_pending(&entry.path()"));

        // The state between the rewind's two steps (offset lowered, acks
        // still pending) and after both read pending; a drained file with
        // nothing pending does not.
        let path = temp_dir("da13b-c3").join("depth-dhan-1.dspl");
        let view = test_spill_view();
        note_spill_ack(&path, &view, 10, 42);
        record_resume_offset(&path, 42);
        rewind_resume_offset(&path, 10);
        assert!(spill_file_pending(&path, 42), "mid-rewind: pending");
        let mut after_episode = view;
        after_episode.suspect_episodes += 1;
        record_resume_offset(&path, 42);
        assert!(rewind_after_suspicion(&path, &after_episode, "depth"));
        assert!(spill_file_pending(&path, 42), "rewound: pending");
        forget_resume_offset(&path);
        record_resume_offset(&path, 42);
        assert!(!spill_file_pending(&path, 42), "drained, nothing pending");
        forget_resume_offset(&path);
    }

    /// C4: confirmation is sticky. Acks a check has once seen confirmed are
    /// settled, so a later run of suspicion episodes (more than one, which
    /// `confirmed_at` alone reads as doubt) never rewinds them, from any of
    /// the three places that can see the confirmation first.
    ///
    /// Bite: make any of `drained_file_empty_verdict`,
    /// `has_unconfirmed_ack_at` or `confirmed_through_for` read the acks
    /// without settling them, and its file is rewound.
    #[test]
    fn test_regression_da13b_confirmation_is_sticky() {
        let dir = temp_dir("da13b-c4");
        let view = test_spill_view();
        let confirmed = confirmed_spill_view(&view);
        let mut two_episodes = confirmed;
        two_episodes.suspect_episodes += 2;
        let paths: Vec<PathBuf> = (1..=3)
            .map(|n| dir.join(format!("ticks-dhan-{n}.ilp")))
            .collect();
        for path in &paths {
            note_spill_ack(path, &view, 0, 42);
            record_resume_offset(path, 42);
        }
        assert_eq!(drained_file_empty_verdict(&paths[0], &confirmed), Ok(()));
        assert!(!has_unconfirmed_ack_at(&paths[1], &confirmed));
        assert_eq!(confirmed_through_for(&paths[2], &confirmed, 42), 42);
        for path in &paths {
            assert!(
                !rewind_after_suspicion(path, &two_episodes, "ticks"),
                "{}: settled once seen confirmed, never rewound",
                path.display()
            );
            assert_eq!(resume_offset_for(path), 42);
            assert!(!has_unconfirmed_ack_at(path, &two_episodes));
            forget_resume_offset(path);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A test server that deletes `victim` when it receives the first POST,
    /// then answers 204, so the round's size re-check after the drain fails.
    async fn spawn_deleting_server(victim: PathBuf) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind"); // APPROVED: test
        let addr = listener.local_addr().expect("addr"); // APPROVED: test
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0_u8; 65536];
                let _ = sock.read(&mut buf).await;
                let _ = std::fs::remove_file(&victim);
                let resp =
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/write"), handle)
    }

    /// C5: a size re-check that fails after QuestDB accepted the drain still
    /// counts the accepted bytes. The offset is kept, so the next round never
    /// re-sends (or counts) them.
    ///
    /// Bite: drop the `bytes_replayed` increment in the re-check's `Err` arm
    /// and `bytes_replayed` reads 0.
    #[tokio::test]
    async fn test_regression_da13b_a_failed_recheck_counts_the_accepted_bytes() {
        let dir = temp_dir("da13b-c5");
        let path = dir.join("ticks-dhan-1.ilp");
        std::fs::write(&path, GOOD_LINE).expect("write"); // APPROVED: test
        let (url, server) = spawn_deleting_server(path.clone()).await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let out = replay_spill_dir(&dir, &url, &client, &test_spill_view()).await;
        server.abort();
        assert_eq!(out.files_failed, 1, "the re-check failed");
        assert_eq!(out.bytes_replayed, GOOD_LINE.len() as u64);
        assert_eq!(resume_offset_for(&path), GOOD_LINE.len() as u64);
        forget_resume_offset(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C6: a round that only set a torn tail aside sent nothing, so it is not
    /// counted (or logged) as a recovery, on a closed file or on the last.
    ///
    /// Bite: count `files_replayed` on `accepted > 0` instead of the bytes
    /// QuestDB took, and `files_replayed` reads 2.
    #[tokio::test]
    async fn test_regression_da13b_a_set_aside_only_round_is_not_a_recovery() {
        let dir = temp_dir("da13b-c6-torn");
        let torn: &[u8] = b"ticks,segment=NSE_EQ,feed=dhan security_id=3i";
        std::fs::write(dir.join("ticks-dhan-1.ilp"), torn).expect("write"); // APPROVED: test
        std::fs::write(dir.join("ticks-dhan-2.ilp"), torn).expect("write"); // APPROVED: test
        // Nothing is POSTed: an address nobody listens on.
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let out = replay_spill_dir(
            &dir,
            "http://127.0.0.1:9/write",
            &client,
            &test_spill_view(),
        )
        .await;
        assert_eq!(out.lines_set_aside, 2);
        assert_eq!(out.bytes_replayed, 0);
        assert_eq!(out.files_replayed, 0, "nothing reached the database");
        forget_resume_offset(&dir.join("ticks-dhan-1.ilp"));
        forget_resume_offset(&dir.join("ticks-dhan-2.ilp"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C7: a torn tail set aside moves the PAGED rejected-lines counter, like
    /// any other row kept out of the database.
    ///
    /// Bite: drop the `REPLAY_LINES_REJECTED_COUNTER` increment in the torn
    /// tail arm and the count reads 0.
    #[test]
    fn test_regression_da13b_a_torn_tail_is_paged() {
        let dir = temp_dir("da13b-c7-tick");
        let closed = dir.join("ticks-dhan-1.ilp");
        let mut body = GOOD_LINE.to_vec();
        body.extend_from_slice(b"ticks,segment=NSE_EQ,feed=dhan security_id=3i");
        std::fs::write(&closed, &body).expect("write"); // APPROVED: test
        std::fs::write(dir.join("ticks-dhan-2.ilp"), b"").expect("write"); // APPROVED: test
        let rt = counter_test_runtime();
        let (url, server) = rt.block_on(spawn_selective_server());
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let rec = OneCounterRecorder::new(REPLAY_LINES_REJECTED_COUNTER);
        let (out, paged) = rec.count_during(
            &rt,
            replay_spill_dir(&dir, &url, &client, &test_spill_view()),
        );
        server.abort();
        assert_eq!(out.lines_set_aside, 1);
        assert_eq!(paged, 1, "the torn tail is on the paged counter");
        forget_resume_offset(&closed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- DA-13b: direct tests for the spill-replay helpers -------------------

    #[test]
    fn test_note_spill_ack_opens_and_joins_one_pending_range() {
        let path = temp_dir("da13b-direct-ack").join("ticks-dhan-1.ilp");
        let view = test_spill_view();
        assert!(!has_unconfirmed_ack_at(&path, &view), "no ack yet");
        note_spill_ack(&path, &view, 10, 20);
        note_spill_ack(&path, &view, 20, 42);
        assert!(has_unconfirmed_ack_at(&path, &view), "acks pending");
        // The joined range kept the first ack's start: a rewind returns to 10.
        record_resume_offset(&path, 42);
        let mut after_episode = view;
        after_episode.suspect_episodes += 1;
        assert!(rewind_after_suspicion(&path, &after_episode, "ticks"));
        assert_eq!(resume_offset_for(&path), 10);
        forget_resume_offset(&path);
    }

    #[test]
    fn test_rewind_after_suspicion_rewinds_only_unconfirmed_acks_after_an_episode() {
        let path = temp_dir("da13b-direct-rewind").join("ticks-dhan-1.ilp");
        let view = test_spill_view();
        assert!(
            !rewind_after_suspicion(&path, &view, "ticks"),
            "no acks: nothing to rewind"
        );
        note_spill_ack(&path, &view, 0, 30);
        record_resume_offset(&path, 30);
        assert!(
            !rewind_after_suspicion(&path, &view, "ticks"),
            "same episode: no rewind"
        );
        let confirmed = confirmed_spill_view(&view);
        assert!(
            !rewind_after_suspicion(&path, &confirmed, "ticks"),
            "confirmed acks are settled, not rewound"
        );
        let mut after_episode = confirmed;
        after_episode.suspect_episodes += 2;
        assert!(
            !rewind_after_suspicion(&path, &after_episode, "ticks"),
            "settled acks stay settled after later episodes"
        );
        assert_eq!(resume_offset_for(&path), 30);
        forget_resume_offset(&path);
    }

    #[test]
    fn test_resend_through_for_is_zero_until_a_rewind_marks_the_old_offset() {
        let path = temp_dir("da13b-direct-resend").join("ticks-dhan-1.ilp");
        let view = test_spill_view();
        assert_eq!(resend_through_for(&path), 0, "unknown file");
        note_spill_ack(&path, &view, 5, 50);
        record_resume_offset(&path, 50);
        assert_eq!(resend_through_for(&path), 0, "no rewind yet");
        let mut after_episode = view;
        after_episode.suspect_episodes += 1;
        assert!(rewind_after_suspicion(&path, &after_episode, "ticks"));
        assert_eq!(resend_through_for(&path), 50, "old offset dealt with");
        forget_resume_offset(&path);
        assert_eq!(resend_through_for(&path), 0, "forgotten with the offset");
    }

    #[test]
    fn test_spill_file_pending_reads_unsent_bytes_and_unconfirmed_acks() {
        let path = temp_dir("da13b-direct-pending").join("ticks-dhan-1.ilp");
        let view = test_spill_view();
        assert!(!spill_file_pending(&path, 0), "empty file");
        assert!(spill_file_pending(&path, 10), "bytes past the offset");
        record_resume_offset(&path, 10);
        assert!(!spill_file_pending(&path, 10), "drained, no acks");
        // The ack is stamped two hours ahead of the real clock, so the real
        // view cannot have confirmed it yet: the drained file stays pending.
        note_spill_ack(&path, &view, 0, 10);
        assert!(spill_file_pending(&path, 10), "drained, ack unconfirmed");
        forget_resume_offset(&path);
    }

    #[test]
    fn test_drained_file_empty_verdict_waits_for_confirmation() {
        let path = temp_dir("da13b-direct-verdict").join("ticks-dhan-1.ilp");
        let view = test_spill_view();
        assert_eq!(drained_file_empty_verdict(&path, &view), Ok(()), "no acks");
        let mut suspect = view;
        suspect.suspect = true;
        assert_eq!(
            drained_file_empty_verdict(&path, &suspect),
            Err(EMPTY_DEFER_REASONS[0])
        );
        note_spill_ack(&path, &view, 0, 10);
        assert_eq!(
            drained_file_empty_verdict(&path, &view),
            Err(EMPTY_DEFER_REASONS[1]),
            "no clean probes since the ack"
        );
        assert_eq!(
            drained_file_empty_verdict(&path, &confirmed_spill_view(&view)),
            Ok(())
        );
        forget_resume_offset(&path);
    }

    #[test]
    fn test_spill_file_hour_parses_the_last_dash_field() {
        assert_eq!(
            spill_file_hour(Path::new("/x/ticks-dhan-493517.ilp")),
            Some(493_517)
        );
        assert_eq!(spill_file_hour(Path::new("/x/depth-dhan-7.dspl")), Some(7));
        assert_eq!(spill_file_hour(Path::new("/x/ticks-dhan-abc.ilp")), None);
        assert_eq!(spill_file_hour(Path::new("/x/ticks.ilp")), None);
    }

    #[test]
    fn test_spill_file_closed_and_quiet_needs_a_parsed_past_hour() {
        let dir = temp_dir("da13b-direct-closed");
        let closed = dir.join("ticks-dhan-1.ilp");
        let unnamed = dir.join("ticks-dhan-x.ilp");
        std::fs::write(&closed, GOOD_LINE).expect("write"); // APPROVED: test
        std::fs::write(&unnamed, GOOD_LINE).expect("write"); // APPROVED: test
        let view = test_spill_view();
        let meta = std::fs::metadata(&closed).expect("meta"); // APPROVED: test
        assert!(spill_file_closed_and_quiet(&closed, &meta, &view));
        let meta_unnamed = std::fs::metadata(&unnamed).expect("meta"); // APPROVED: test
        assert!(
            !spill_file_closed_and_quiet(&unnamed, &meta_unnamed, &view),
            "a name that does not parse reads as not closed"
        );
        let mut now = view;
        now.now_unix_secs = SpillSinkView::current().now_unix_secs;
        let current_hour = now.now_unix_secs / SPILL_FILE_HOUR_SECS;
        let live = dir.join(format!("ticks-dhan-{current_hour}.ilp"));
        std::fs::write(&live, GOOD_LINE).expect("write"); // APPROVED: test
        let meta_live = std::fs::metadata(&live).expect("meta"); // APPROVED: test
        assert!(
            !spill_file_closed_and_quiet(&live, &meta_live, &now),
            "the current hour is not closed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_spill_file_may_still_be_appended_closed_last_is_not_live_and_counts_nonlast_live() {
        let dir = temp_dir("da13b-direct-appended");
        let closed = dir.join("ticks-dhan-1.ilp");
        let unnamed = dir.join("ticks-dhan-x.ilp");
        std::fs::write(&closed, GOOD_LINE).expect("write"); // APPROVED: test
        std::fs::write(&unnamed, GOOD_LINE).expect("write"); // APPROVED: test
        let meta = std::fs::metadata(&closed).expect("meta"); // APPROVED: test
        let meta_unnamed = std::fs::metadata(&unnamed).expect("meta"); // APPROVED: test
        let view = test_spill_view();
        let rec = OneCounterRecorder::new(SPILL_REPLAY_NONLAST_LIVE_COUNTER);
        let (last_closed, last_unnamed, closed_nonlast, unnamed_nonlast) =
            metrics::with_local_recorder(&rec, || {
                (
                    spill_file_may_still_be_appended(&closed, &meta, true, &view, "ticks"),
                    spill_file_may_still_be_appended(&unnamed, &meta_unnamed, true, &view, "ticks"),
                    spill_file_may_still_be_appended(&closed, &meta, false, &view, "ticks"),
                    spill_file_may_still_be_appended(
                        &unnamed,
                        &meta_unnamed,
                        false,
                        &view,
                        "ticks",
                    ),
                )
            });
        // Regression: 2026-11-06 (PR DP-8) — the last file always read as
        // live, so a 2.6 GB depth spill file from 3 Nov was never retired.
        assert!(
            !last_closed,
            "a closed, quiet LAST file is not live either (PR DP-8)"
        );
        assert!(last_unnamed, "doubt keeps the last file live");
        assert!(!closed_nonlast, "a closed, quiet non-last file is not live");
        assert!(unnamed_nonlast, "doubt keeps the file live");
        assert_eq!(
            rec.total.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "only the non-last live file is counted"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_empty_drained_closed_file_empties_only_once_confirmed() {
        let dir = temp_dir("da13b-direct-empty");
        let path = dir.join("ticks-dhan-1.ilp");
        std::fs::write(&path, GOOD_LINE).expect("write"); // APPROVED: test
        let view = test_spill_view();
        note_spill_ack(&path, &view, 0, GOOD_LINE.len() as u64);
        record_resume_offset(&path, GOOD_LINE.len() as u64);
        assert!(matches!(
            empty_drained_closed_file(&path, &view, "ticks", GOOD_LINE.len() as u64),
            EmptyOutcome::Deferred
        ));
        assert_eq!(
            std::fs::metadata(&path).expect("meta").len(), // APPROVED: test
            GOOD_LINE.len() as u64,
            "a deferred file keeps its bytes"
        );
        assert!(matches!(
            empty_drained_closed_file(
                &path,
                &confirmed_spill_view(&view),
                "ticks",
                GOOD_LINE.len() as u64
            ),
            EmptyOutcome::Emptied
        ));
        assert_eq!(std::fs::metadata(&path).expect("meta").len(), 0); // APPROVED: test
        assert_eq!(resume_offset_for(&path), 0, "offset forgotten on empty");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_note_spill_file_unreadable_counts_one_failure() {
        let rec = OneCounterRecorder::new("tv_tick_spill_replay_failed_total");
        let err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        metrics::with_local_recorder(&rec, || {
            note_spill_file_unreadable(Path::new("/x/ticks-dhan-1.ilp"), "stat", &err);
        });
        assert_eq!(rec.total.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    // ---- top_volume spill plan item 5 (2026-10-13): the replay policy ------

    #[test]
    fn test_replay_policy_for_ticks_and_depth_is_unchanged() {
        let ticks = replay_policy_for_dir(Path::new(crate::tick_persistence::TICK_SPILL_DIR));
        assert_eq!(ticks.label, "ticks");
        assert_eq!(ticks.window, ReplayWindow::Exchange);
        // ⚠ CHANGED 2026-10-26 (plan item M1).
        assert_eq!(ticks.hold, ReplayHold::InSessionUnlessLowDisk);
        assert!(!ticks.framed_depth);
        assert_eq!(ticks.max_file_age_secs, None);
        let depth = replay_policy_for_dir(Path::new(crate::depth_persistence::DEPTH_SPILL_DIR));
        assert_eq!(depth.label, "depth");
        assert_eq!(depth.window, ReplayWindow::Arrival);
        assert_eq!(depth.hold, ReplayHold::InSession);
        assert!(
            depth.framed_depth,
            "only depth drains the framed .dspl files"
        );
        assert_eq!(depth.max_file_age_secs, None);
        // An unknown folder keeps the old default: exchange clock, no hold.
        let other = replay_policy_for_dir(Path::new("/tmp/whatever"));
        assert_eq!(other.label, "other");
        assert_eq!(other.window, ReplayWindow::Exchange);
        assert_eq!(other.hold, ReplayHold::Never);
        // 2026-10-22 (plan item 62): the top_volume folder has no policy or
        // ceiling of its own any more; it reads as an unknown folder.
        let tv = replay_policy_for_dir(Path::new("data/spill/top_volume"));
        assert_eq!(tv.label, "other");
        assert_eq!(tv.window, ReplayWindow::Exchange);
        assert_eq!(tv.hold, ReplayHold::Never);
        assert_eq!(
            spill_max_bytes_for_dir(Path::new("data/spill/top_volume")),
            crate::tick_persistence::tick_spill_max_bytes()
        );
    }

    // Hold-window unit tests moved to `tick_spill_replay/hold_window.rs`.

    #[test]
    fn test_top_volume_replay_applies_no_window_filter() {
        // A 22:00 IST stamp is outside every exchange window: ticks drop it,
        // top_volume keeps it (Muhurat boards, E5).
        let mut chunk = tick_line(12 * 3600);
        chunk.push_str(&tick_line(22 * 3600));
        let (kept, dropped) = retain_lines_for_window(chunk.as_bytes(), ReplayWindow::None);
        assert_eq!(dropped, 0);
        assert_eq!(kept, chunk.as_bytes());
        let (_, dropped_ticks) = retain_lines_for_window(chunk.as_bytes(), ReplayWindow::Exchange);
        assert_eq!(dropped_ticks, 1);
        let src = include_str!("tick_spill_replay.rs");
        let body = src
            .split("pub async fn replay_spill_dir(")
            .nth(1)
            .expect("replay_spill_dir");
        assert!(
            body.contains("retain_lines_for_window(raw, replay_policy_for_dir(dir).window)"),
            "the filter must follow the directory's policy"
        );
    }

    /// The age test counts from the END of the file's hour (audit C1,
    /// 2026-10-20). The top_volume age limit that fed it is gone (2026-10-22,
    /// plan item 62); the arithmetic is generic and stays pinned.
    #[test]
    fn test_spill_file_older_than_counts_from_the_hour_end_and_saturates() {
        let hour = 497_756_u64;
        let end = (hour + 1) * SPILL_FILE_HOUR_SECS;
        let age = 34 * 3_600;
        assert!(
            !spill_file_older_than(hour, age, end + age),
            "exactly at the limit: kept"
        );
        assert!(spill_file_older_than(hour, age, end + age + 1));
        assert!(!spill_file_older_than(hour, age, end - 1));
        assert!(
            !spill_file_older_than(hour, 0, end),
            "zero age, exactly at the end: kept"
        );
        assert!(spill_file_older_than(hour, 0, end + 1));
        assert!(
            !spill_file_older_than(u64::MAX, age, u64::MAX),
            "saturates, no panic"
        );
        assert!(!spill_file_older_than(u64::MAX - 1, u64::MAX, u64::MAX));
    }

    #[test]
    fn test_set_aside_aged_spill_files_moves_only_old_pending_closed_files() {
        let dir = temp_dir("q4b-aged").join("top_volume");
        std::fs::create_dir_all(&dir).expect("mkdir"); // APPROVED: test
        let now = SpillSinkView::current().now_unix_secs;
        let this_hour = now / SPILL_FILE_HOUR_SECS;
        let old = dir.join(format!("top_volume-dhan-{}.ilp", this_hour - 48));
        let old_empty = dir.join(format!("top_volume-dhan-{}.ilp", this_hour - 47));
        let fresh = dir.join(format!("top_volume-dhan-{this_hour}.ilp"));
        std::fs::write(&old, GOOD_LINE).expect("write"); // APPROVED: test
        std::fs::write(&old_empty, b"").expect("write"); // APPROVED: test
        std::fs::write(&fresh, GOOD_LINE).expect("write"); // APPROVED: test
        let mut view = test_spill_view();
        view.now_unix_secs = now + 600;
        // Written just now: not yet quiet, so even the old-named file stays.
        let mut early = view;
        early.now_unix_secs = now;
        assert_eq!(set_aside_aged_spill_files(&dir, 86_400, &early), 0);
        assert_eq!(set_aside_aged_spill_files(&dir, 86_400, &view), 1);
        assert!(!old.exists(), "the old pending file is set aside");
        assert!(
            dir.join(QUARANTINE_DIR)
                .join(old.file_name().expect("name"))
                .exists()
        );
        assert!(old_empty.exists(), "an empty file has nothing to replay");
        assert!(
            fresh.exists(),
            "a file inside the age limit is replayed, not moved"
        );
        let _ = std::fs::remove_dir_all(dir.parent().expect("parent"));
    }

    /// Regression (audit C1 review, LOW-2, 2026-10-20): a non-empty `.ilp`
    /// file whose name carries no hour used to be skipped here, never emptied
    /// by the replay, and re-posted after every restart, while the archive
    /// (since C1) holds no hour for it. It is now set aside in `quarantine/`
    /// on the first round, with no age or quiet check, so the replay's own
    /// listing no longer sees it.
    #[test]
    fn test_undated_top_volume_spill_file_is_set_aside() {
        let dir = temp_dir("c1-undated").join("top_volume");
        std::fs::create_dir_all(&dir).expect("mkdir"); // APPROVED: test
        let now = SpillSinkView::current().now_unix_secs;
        let this_hour = now / SPILL_FILE_HOUR_SECS;
        let undated = dir.join("top_volume-dhan-notanhour.ilp");
        let undated_empty = dir.join("top_volume-dhan-empty.ilp");
        let not_spill = dir.join("notes.txt");
        let fresh = dir.join(format!("top_volume-dhan-{this_hour}.ilp"));
        std::fs::write(&undated, GOOD_LINE).expect("write"); // APPROVED: test
        std::fs::write(&undated_empty, b"").expect("write"); // APPROVED: test
        std::fs::write(&not_spill, GOOD_LINE).expect("write"); // APPROVED: test
        std::fs::write(&fresh, GOOD_LINE).expect("write"); // APPROVED: test
        assert!(list_spill_files(&dir).contains(&undated), "replay reads it");

        // Written this instant: no quiet check holds an undated file back.
        let mut view = test_spill_view();
        view.now_unix_secs = now;
        assert_eq!(set_aside_aged_spill_files(&dir, 86_400, &view), 1);
        assert!(!undated.exists(), "the undated file is set aside");
        let moved = dir
            .join(QUARANTINE_DIR)
            .join("top_volume-dhan-notanhour.ilp");
        assert_eq!(
            std::fs::read(&moved).expect("moved"), // APPROVED: test
            GOOD_LINE,
            "kept whole in quarantine, never deleted"
        );
        assert!(
            !list_spill_files(&dir).contains(&undated),
            "the replay's listing no longer sees it"
        );
        assert!(
            undated_empty.exists(),
            "an empty file has nothing to replay"
        );
        assert!(not_spill.exists(), "only .ilp files are spill files");
        assert!(fresh.exists(), "a dated file inside the age limit stays");

        // A second file of the same name never overwrites the first.
        std::fs::write(&undated, b"second\n").expect("write"); // APPROVED: test
        assert_eq!(set_aside_aged_spill_files(&dir, 86_400, &view), 1);
        assert_eq!(std::fs::read(&moved).expect("first"), GOOD_LINE); // APPROVED: test
        assert_eq!(
            std::fs::read(
                dir.join(QUARANTINE_DIR)
                    .join("top_volume-dhan-notanhour.ilp.1")
            )
            .expect("second"), // APPROVED: test
            b"second\n"
        );
        // Nothing left to move: the next round is a no-op.
        assert_eq!(set_aside_aged_spill_files(&dir, 86_400, &view), 0);
        let _ = std::fs::remove_dir_all(dir.parent().expect("parent"));
    }

    // `test_replayed_top_volume_rows_upsert_onto_themselves` REMOVED
    // 2026-10-22 (plan item 62): nothing replays the top_volume folder.

    // ---- Live audit F2/F5/F6 (2026-10-29): the market-data floor ----------

    /// Unix nanos of an IST epoch-nanos row stamp.
    fn unix_of_ist(ist_nanos: i64) -> i64 {
        ist_nanos - tickvault_common::constants::IST_UTC_OFFSET_NANOS
    }

    /// A 12:00 IST tick line `days` days after the fixture date.
    fn tick_line_on_day(days: i64) -> String {
        tick_line(days * 86_400 + 12 * 3600)
    }

    #[test]
    fn test_split_below_floor_keeps_everything_with_no_floor() {
        let chunk = format!("{}{}", tick_line_on_day(0), tick_line_on_day(7));
        let mut below = vec![0..1, 2..3]; // stale ranges the call must clear
        let kept = split_below_floor(chunk.as_bytes(), None, &mut below);
        assert!(below.is_empty());
        assert!(matches!(kept, std::borrow::Cow::Borrowed(_)));
        assert_eq!(&*kept, chunk.as_bytes());
    }

    #[test]
    fn test_split_below_floor_sets_aside_only_lines_below_the_floor() {
        let old = tick_line_on_day(0);
        let new = tick_line_on_day(7);
        let at_floor = tick_line_on_day(3);
        let torn = "ticks,segment=NSE_EQ ltp=1.0 17160237\n".to_string();
        let no_ts = "ticks,segment=NSE_EQ ltp=1.0,volume=1i\n".to_string();
        let chunk = format!("{old}{new}{at_floor}{torn}{no_ts}{old}");
        let floor_ist = ist_at(3 * 86_400 + 12 * 3600);
        let mut below = Vec::new();
        let kept = split_below_floor(chunk.as_bytes(), Some(floor_ist), &mut below);
        assert_eq!(below.len(), 2, "both old lines, nothing else");
        for range in &below {
            assert_eq!(&chunk.as_bytes()[range.clone()], old.as_bytes());
        }
        assert_eq!(
            String::from_utf8(kept.into_owned()).expect("utf8"),
            format!("{new}{at_floor}{torn}{no_ts}"),
            "a line AT the floor, a torn stamp and a stampless line are kept"
        );
    }

    #[test]
    fn test_floor_on_row_clock_shifts_unix_to_ist() {
        assert_eq!(floor_on_row_clock(None), None);
        assert_eq!(
            floor_on_row_clock(Some(5)),
            Some(5 + tickvault_common::constants::IST_UTC_OFFSET_NANOS)
        );
    }

    /// Records every POST body and answers 204.
    async fn spawn_recording_server() -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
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
                    let n = sock.read(&mut buf).await.unwrap_or(0); // APPROVED: test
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
                let start = body_start.unwrap_or(req.len()).min(req.len());
                if let Ok(mut all) = sink.lock() {
                    all.extend_from_slice(&req[start..]);
                }
                let resp =
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/write"), seen, handle)
    }

    /// The defect (live audit F2/F5/F6): a spill file holding rows from
    /// earlier days was replayed in full after a wipe. With a floor, a line
    /// below it is kept in quarantine and NOT posted; a line at or above it
    /// is posted.
    #[tokio::test]
    async fn test_regression_a_spill_line_below_the_floor_is_quarantined_not_posted() {
        let dir = temp_dir("below-floor");
        let path = dir.join("ticks-dhan-1.ilp");
        let old = tick_line_on_day(0);
        let at_floor = tick_line_on_day(3);
        let new = tick_line_on_day(7);
        std::fs::write(&path, format!("{old}{at_floor}{new}")).expect("write"); // APPROVED: test
        let (url, seen, server) = spawn_recording_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let mut view = test_spill_view();
        view.market_data_floor_unix_nanos = Some(unix_of_ist(ist_at(3 * 86_400 + 12 * 3600)));
        let out = replay_spill_dir(&dir, &url, &client, &view).await;
        server.abort();
        let posted = String::from_utf8(seen.lock().expect("lock").clone()).expect("utf8");
        assert!(
            !posted.contains(&old),
            "the line below the floor must NOT be posted"
        );
        assert!(posted.contains(&at_floor), "a line AT the floor is posted");
        assert!(posted.contains(&new), "a line above the floor is posted");
        assert_eq!(out.lines_below_floor, 1);
        assert_eq!(out.files_failed, 0);
        let kept = std::fs::read_to_string(
            dir.join(QUARANTINE_DIR)
                .join(format!("ticks-dhan-1.ilp{BELOW_FLOOR_LINES_SUFFIX}")),
        )
        .expect("the below-floor line is kept in quarantine"); // APPROVED: test
        assert_eq!(kept, old, "kept byte for byte");
        forget_resume_offset(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (2026-11-07, `ilp_table_gate`): the live `market_depth_book`
    /// was created by QuestDB itself, with its timestamp named `timestamp`,
    /// because a spilled row reached it before this process ran the table's
    /// ensure. A file holding a row for a table not yet ensured is HELD:
    /// nothing from the held point is posted, the file and its resume offset
    /// are untouched, nothing is failed or set aside, and the round carries
    /// on with the next file, whose table IS ensured.
    ///
    /// Bite: remove the gate in the chunk loop and the held file's line is
    /// posted (first assert).
    #[tokio::test]
    async fn test_regression_a_spill_row_for_an_unensured_table_is_held_not_posted() {
        let dir = temp_dir("unensured-table");
        let held = dir.join("ticks-dhan-1.ilp");
        let held_line = tick_line_on_day(7);
        std::fs::write(&held, &held_line).expect("write"); // APPROVED: test
        let other = dir.join("ticks-dhan-2.ilp");
        let level_line = tick_line_on_day(7).replacen("ticks,", "market_depth,", 1);
        std::fs::write(&other, &level_line).expect("write"); // APPROVED: test
        let (url, seen, server) = spawn_recording_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let mut view = test_spill_view();
        view.ensured_tables = crate::ilp_table_gate::EnsuredTables::NONE
            .with(crate::ilp_table_gate::GatedTable::MarketDepth);
        let out = replay_spill_dir(&dir, &url, &client, &view).await;
        let posted = String::from_utf8(seen.lock().expect("lock").clone()).expect("utf8");
        assert!(
            !posted.contains(&held_line),
            "a row for an unensured table must never be posted"
        );
        assert!(
            posted.contains(&level_line),
            "the next file (ensured table) still drains"
        );
        assert_eq!(out.files_held_table_not_ensured, 1);
        assert_eq!(out.files_failed, 0, "a hold is not a failure");
        assert_eq!(out.lines_set_aside, 0, "nothing is set aside");
        assert_eq!(
            std::fs::read_to_string(&held).expect("read"),
            held_line,
            "the held file is kept byte for byte"
        );
        assert_eq!(resume_offset_for(&held), 0, "its offset does not move");
        assert!(!dir.join(QUARANTINE_DIR).exists());

        // Once the table is ensured, the same file drains.
        seen.lock().expect("lock").clear();
        view.ensured_tables = crate::ilp_table_gate::EnsuredTables::ALL;
        let out = replay_spill_dir(&dir, &url, &client, &view).await;
        server.abort();
        let posted = String::from_utf8(seen.lock().expect("lock").clone()).expect("utf8");
        assert!(posted.contains(&held_line), "posted once ensured");
        assert_eq!(out.files_held_table_not_ensured, 0);
        forget_resume_offset(&held);
        forget_resume_offset(&other);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression, B1 review 4: a tick rescue file written by a route other
    /// than the writer's set-aside (the rescue thread, the drain's inline
    /// spill, or a batch rescued while `ticks` was not keyed) holds
    /// `feed_aux_packets` and `tick_quotes` rows beside its ticks. With only
    /// those tables not ensured, the replay used to hold the whole file from
    /// the first such row, so the ticks after it never reached QuestDB. Now
    /// the held tables' lines move to their own held files and the ticks are
    /// posted; the held files are held whole until their table is ensured.
    ///
    /// Bite: make `split_unensured_out_of_tick_file` return `HoldWholeFile`
    /// and the tick line is never posted (first assert).
    #[tokio::test]
    async fn test_regression_a_held_table_in_a_tick_file_never_holds_its_ticks() {
        use crate::ilp_table_gate::{EnsuredTables, GatedTable};
        let dir = temp_dir("mixed-tick-file");
        let path = dir.join("ticks-dhan-2026111309.ilp");
        let aux = tick_line_on_day(7).replacen("ticks,", "feed_aux_packets,", 1);
        let quote = tick_line_on_day(7).replacen("ticks,", "tick_quotes,", 1);
        let tick = tick_line_on_day(7).replacen("ltp=", "ltp_mark=1.0,ltp=", 1);
        std::fs::write(&path, format!("{aux}{tick}{quote}")).expect("write"); // APPROVED: test
        let (url, seen, server) = spawn_recording_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let mut view = test_spill_view();
        view.ensured_tables = EnsuredTables::NONE
            .with(GatedTable::Ticks)
            .with(GatedTable::MarketDepth)
            .with(GatedTable::MarketDepthBook);
        let out = replay_spill_dir(&dir, &url, &client, &view).await;
        let posted = String::from_utf8(seen.lock().expect("lock").clone()).expect("utf8");
        assert!(posted.contains(&tick), "the tick row is posted: {posted:?}");
        assert!(
            !posted.contains(&aux),
            "an unensured aux row is never posted"
        );
        assert!(
            !posted.contains(&quote),
            "an unensured quote row is never posted"
        );
        assert_eq!(out.lines_moved_to_held_file, 2, "{out:?}");
        assert_eq!(out.files_failed, 0);
        let aux_file = dir.join("held-feed_aux_packets-replay-dhan-2026111309.ilp");
        let quote_file = dir.join("held-tick_quotes-replay-dhan-2026111309.ilp");
        assert_eq!(std::fs::read_to_string(&aux_file).expect("aux held"), aux);
        assert_eq!(
            std::fs::read_to_string(&quote_file).expect("quote held"),
            quote
        );

        // A later round holds the held files whole, posting nothing.
        seen.lock().expect("lock").clear();
        let out = replay_spill_dir(&dir, &url, &client, &view).await;
        let posted = String::from_utf8(seen.lock().expect("lock").clone()).expect("utf8");
        assert!(
            !posted.contains(&aux) && !posted.contains(&quote),
            "{posted:?}"
        );
        assert_eq!(out.files_held_table_not_ensured, 2, "{out:?}");
        assert_eq!(
            out.lines_moved_to_held_file, 0,
            "a held file is never split again"
        );

        // Once ensured, they drain.
        seen.lock().expect("lock").clear();
        view.ensured_tables = EnsuredTables::ALL;
        let _ = replay_spill_dir(&dir, &url, &client, &view).await;
        server.abort();
        let posted = String::from_utf8(seen.lock().expect("lock").clone()).expect("utf8");
        assert!(
            posted.contains(&aux) && posted.contains(&quote),
            "{posted:?}"
        );
        forget_resume_offset(&path);
        forget_resume_offset(&aux_file);
        forget_resume_offset(&quote_file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression, B1 review 5: when the held lines of a mixed tick file
    /// cannot be moved to their own held file (here a directory sits on the
    /// held-file path), the file is HELD as before B1 and the round carries
    /// on. It used to stop the whole round, so a pure tick file behind it was
    /// never posted while the move kept failing (a full disk, for one).
    ///
    /// Bite: set `failed = true` in the `HeldSplit::Failed` arm and the second
    /// file's tick is never posted (first assert).
    #[tokio::test]
    async fn test_regression_a_failed_held_move_holds_the_file_and_the_round_goes_on() {
        use crate::ilp_table_gate::{EnsuredTables, GatedTable};
        let dir = temp_dir("held-move-failed");
        let mixed = dir.join("ticks-dhan-2026111309.ilp");
        let aux = tick_line_on_day(7).replacen("ticks,", "feed_aux_packets,", 1);
        let tick = tick_line_on_day(7).replacen("ltp=", "ltp_mark=1.0,ltp=", 1);
        std::fs::write(&mixed, format!("{aux}{tick}")).expect("write"); // APPROVED: test
        std::fs::create_dir_all(dir.join("held-feed_aux_packets-replay-dhan-2026111309.ilp"))
            .expect("squatting directory");
        let pure = dir.join("ticks-dhan-2026111310.ilp");
        let later = tick_line_on_day(7).replacen("ltp=", "ltp_later=2.0,ltp=", 1);
        std::fs::write(&pure, &later).expect("write"); // APPROVED: test
        let (url, seen, server) = spawn_recording_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let mut view = test_spill_view();
        view.ensured_tables = EnsuredTables::NONE
            .with(GatedTable::Ticks)
            .with(GatedTable::MarketDepth)
            .with(GatedTable::MarketDepthBook);
        let out = replay_spill_dir(&dir, &url, &client, &view).await;
        server.abort();
        let posted = String::from_utf8(seen.lock().expect("lock").clone()).expect("utf8");
        assert!(
            posted.contains(&later),
            "the file behind a failed move is still posted: {posted:?}"
        );
        assert!(!posted.contains(&aux), "the unensured row is never posted");
        assert!(
            !posted.contains(&tick),
            "nothing from the chunk whose move failed is posted"
        );
        assert_eq!(out.files_failed, 0, "a failed move is a hold: {out:?}");
        assert_eq!(out.files_held_table_not_ensured, 1, "{out:?}");
        assert_eq!(
            std::fs::read_to_string(&mixed).expect("read"),
            format!("{aux}{tick}"),
            "the held file is kept byte for byte"
        );
        assert_eq!(resume_offset_for(&mixed), 0, "its offset does not move");
        forget_resume_offset(&mixed);
        forget_resume_offset(&pure);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Production wiring (2026-11-07): the round's view reads the process's
    /// ensure flags, never a constant. Test views set `EnsuredTables::ALL`, so
    /// without this a revert of `SpillSinkView::current` to `ALL` would pass
    /// every other test while posting into tables the process never ensured.
    ///
    /// Bite: set `ensured_tables` to `EnsuredTables::ALL` in `current()` and
    /// the source pin fails (and the runtime check too, whenever any flag is
    /// still unset in this test process).
    #[test]
    fn test_spill_sink_view_current_reads_the_process_ensure_flags() {
        use crate::ilp_table_gate::{EnsuredTables, GatedTable};
        let before = EnsuredTables::current();
        let view = SpillSinkView::current();
        let after = EnsuredTables::current();
        // The flags only ever grow, so the view lies between the two reads.
        for table in GatedTable::ALL {
            if before.contains(table) {
                assert!(view.ensured_tables.contains(table), "{table:?} lost");
            }
            if view.ensured_tables.contains(table) {
                assert!(
                    after.contains(table),
                    "{table:?} read as ensured but the process never marked it"
                );
            }
        }
        let src = include_str!("tick_spill_replay.rs");
        let current = src
            .split("    pub fn current() -> Self {")
            .nth(1)
            .and_then(|rest| rest.split("\n    }\n").next())
            .expect("SpillSinkView::current");
        assert!(
            current.contains("ensured_tables: crate::ilp_table_gate::EnsuredTables::current(),"),
            "SpillSinkView::current must read the process ensure flags"
        );
    }

    /// The drain hold may leave a held file out of the night's work only while
    /// the replay holds it at its current offset for a table still not
    /// ensured, and no earlier ack waits for confirmation (2026-11-07).
    #[test]
    fn test_spill_file_held_for_unensured_table_needs_hold_offset_and_no_ack() {
        use crate::ilp_table_gate::{EnsuredTables, GatedTable};
        let path = PathBuf::from("/x/held-for-drain-hold/depth-dhan-5.dspl");
        let none = EnsuredTables::NONE;
        assert!(
            !spill_file_held_for_unensured_table_at(&path, none),
            "never held: work"
        );
        crate::ilp_table_gate::note_replay_held_table_not_ensured(
            "depth",
            GatedTable::MarketDepthBook,
            &path,
            0,
        );
        assert!(spill_file_held_for_unensured_table_at(&path, none));
        assert!(
            !spill_file_held_for_unensured_table_at(&path, EnsuredTables::ALL),
            "the table is ensured now: work"
        );
        // An ack not yet confirmed: still work (a rewind may re-send it).
        let mut unconfirmed = test_spill_view();
        unconfirmed.clean_probes = u64::MAX / 2;
        note_spill_ack(&path, &unconfirmed, 0, 10);
        assert!(!spill_file_held_for_unensured_table_at(&path, none));
        forget_resume_offset(&path);
        // The offset moved past the held point: work.
        record_resume_offset(&path, 5);
        assert!(!spill_file_held_for_unensured_table_at(&path, none));
        forget_resume_offset(&path);
    }

    /// A file whose first chunk was already posted keeps that progress when a
    /// later chunk is held: the resume offset moves to the end of the posted
    /// chunk, never past the held one.
    #[tokio::test]
    async fn test_a_hold_after_a_posted_chunk_keeps_the_posted_offset() {
        let dir = temp_dir("unensured-after-posted");
        let path = dir.join("ticks-dhan-1.ilp");
        // One line longer than a whole chunk, so the two lines are two chunks.
        let pad = "x".repeat(REPLAY_MAX_CHUNK_BYTES);
        let first =
            tick_line_on_day(7).replacen("ltp=100.5", &format!("ltp=100.5,pad=\"{pad}\""), 1);
        let second = tick_line_on_day(7).replacen("ticks,", "market_depth_book,", 1);
        std::fs::write(&path, format!("{first}{second}")).expect("write"); // APPROVED: test
        let (url, seen, server) = spawn_recording_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let mut view = test_spill_view();
        view.ensured_tables = crate::ilp_table_gate::EnsuredTables::NONE
            .with(crate::ilp_table_gate::GatedTable::Ticks);
        let out = replay_spill_dir(&dir, &url, &client, &view).await;
        server.abort();
        let posted = String::from_utf8(seen.lock().expect("lock").clone()).expect("utf8");
        assert!(posted.contains(&first), "the ensured first chunk is posted");
        assert!(!posted.contains(&second), "the held chunk is not");
        assert_eq!(out.files_held_table_not_ensured, 1);
        assert_eq!(resume_offset_for(&path), first.len() as u64);
        forget_resume_offset(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No floor (no floor file): every line is posted, nothing is set aside,
    /// exactly as before the floor existed.
    #[tokio::test]
    async fn test_no_floor_posts_every_line_as_before() {
        let dir = temp_dir("no-floor");
        let path = dir.join("ticks-dhan-1.ilp");
        let old = tick_line_on_day(0);
        let new = tick_line_on_day(7);
        std::fs::write(&path, format!("{old}{new}")).expect("write"); // APPROVED: test
        let (url, seen, server) = spawn_recording_server().await;
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let mut view = test_spill_view();
        view.market_data_floor_unix_nanos = None;
        let out = replay_spill_dir(&dir, &url, &client, &view).await;
        server.abort();
        let posted = String::from_utf8(seen.lock().expect("lock").clone()).expect("utf8");
        assert!(posted.contains(&old) && posted.contains(&new));
        assert_eq!(out.lines_below_floor, 0);
        assert!(!dir.join(QUARANTINE_DIR).exists());
        forget_resume_offset(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_set_aside_lines_with_suffix_appends_whole_lines_to_its_own_file() {
        let dir = temp_dir("suffix-set-aside");
        let spill = dir.join("ticks-dhan-9.ilp");
        let chunk = b"a 1\nb 2\nc 3";
        let kept = set_aside_lines_with_suffix(
            &dir,
            &spill,
            chunk,
            &[0..4, 8..11],
            BELOW_FLOOR_LINES_SUFFIX,
        )
        .expect("set aside"); // APPROVED: test
        assert_eq!(kept, 8, "two lines, the torn one given its newline");
        let target = dir
            .join(QUARANTINE_DIR)
            .join(format!("ticks-dhan-9.ilp{BELOW_FLOOR_LINES_SUFFIX}"));
        assert_eq!(std::fs::read(&target).expect("read"), b"a 1\nc 3\n"); // APPROVED: test
        assert!(
            !dir.join(QUARANTINE_DIR)
                .join(format!("ticks-dhan-9.ilp{REJECTED_LINES_SUFFIX}"))
                .exists(),
            "the floor's lines never mix with QuestDB's refusals"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_quarantine_spill_file_moves_the_file_and_never_overwrites() {
        let dir = temp_dir("quarantine-move");
        let path = dir.join("depth-dhan-3.dspl");
        std::fs::write(&path, b"first").expect("w1"); // APPROVED: test
        let first = quarantine_spill_file(&dir, &path).expect("move 1"); // APPROVED: test
        std::fs::write(&path, b"second").expect("w2"); // APPROVED: test
        let second = quarantine_spill_file(&dir, &path).expect("move 2"); // APPROVED: test
        assert!(!path.exists());
        assert_ne!(
            first, second,
            "a second file of the same name gets a new name"
        );
        assert_eq!(std::fs::read(&first).expect("r1"), b"first"); // APPROVED: test
        assert_eq!(std::fs::read(&second).expect("r2"), b"second"); // APPROVED: test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_wave24_zero_byte_unensured_held_cas_skips_cleanly_without_hold_flag() {
        let dir = temp_dir("wave24-zero-byte-held-cas");
        let empty_cas = dir.join("held-cas_snapshots-dhan-1.ilp");
        std::fs::write(&empty_cas, b"").expect("write empty"); // APPROVED: test
        let client = crate::http_client::build_probe_client(5).expect("client"); // APPROVED: test
        let mut view = test_spill_view();
        view.ensured_tables = crate::ilp_table_gate::EnsuredTables::NONE;
        let out = replay_spill_dir(&dir, "http://127.0.0.1:1/write", &client, &view).await;
        assert_eq!(out.files_skipped_empty, 1);
        assert_eq!(
            out.files_held_table_not_ensured, 0,
            "0-byte drained held-cas_snapshots file must never trigger unensured hold warning"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave25_ilp_chunk_ranges_respects_escaped_newline_and_quarantine_streak_stopped_for() {
        // An escaped newline (`\\\n`) inside an ILP string field must NEVER be treated
        // as a chunk split boundary even when it sits right below `max_chunk`.
        let payload = b"order_audit msg=\"hello\\\nworld\" 1\norder_audit msg=\"ok\" 2\n";
        let ranges = ilp_chunk_ranges(payload, 24);
        assert_eq!(
            ranges.len(),
            2,
            "must emit 2 whole rows, never slice mid-string"
        );
        assert_eq!(
            &payload[ranges[0].clone()],
            b"order_audit msg=\"hello\\\nworld\" 1\n"
        );
        assert_eq!(&payload[ranges[1].clone()], b"order_audit msg=\"ok\" 2\n");

        // Status-aware `QuarantineStreak::stopped_for`: stopped for 400 does NOT stop 422.
        let mut streak = QuarantineStreak::default();
        for _ in 0..REPLAY_QUARANTINE_STREAK_STOP {
            let _ = streak.record(400);
        }
        assert!(streak.stopped_for(400));
        assert!(!streak.stopped_for(422));
        streak.reset();
        assert!(!streak.stopped_for(400));

        // `split_unensured_out_of_tick_file` ends a torn trailing line (`TORN_SPILL_LINE_END`)
        // before appending new held rows so two ILP records never fuse onto one line.
        let dir = temp_dir("wave25-split-torn-tail");
        let tick_file = dir.join("ticks-dhan-100.ilp");
        let held_path = dir.join("held-cas_snapshots-replay-dhan-100.ilp");
        std::fs::write(&held_path, b"cas_snapshots,feed=dhan iep=100.0 1").unwrap();
        let new_held = b"cas_snapshots,feed=dhan iep=101.0 2\n";
        let ensured = crate::ilp_table_gate::EnsuredTables::NONE
            .with(crate::ilp_table_gate::GatedTable::Ticks);
        let split = split_unensured_out_of_tick_file(&dir, &tick_file, new_held, ensured);
        assert!(matches!(split, HeldSplit::Kept(_, 1)));
        if let HeldSplit::Kept(kept, moved) = split {
            assert!(kept.is_empty(), "only unensured CAS line was in chunk");
            assert_eq!(moved, 1);
        }
        let combined = std::fs::read(&held_path).unwrap();
        assert_eq!(
            combined,
            [
                b"cas_snapshots,feed=dhan iep=100.0 1".as_slice(),
                crate::tick_persistence::TORN_SPILL_LINE_END,
                b"cas_snapshots,feed=dhan iep=101.0 2\n",
            ]
            .concat(),
            "a torn tail is ended so QuestDB refuses it, never joined to the next row"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave32_cas_held_quarantine_streak_and_recovery_clears_stale_pending() {
        let _guard = CAS_STREAK_TEST_LOCK.blocking_lock();
        reset_cas_held_quarantine_streak();
        assert!(!cas_held_quarantine_streak_stopped_for(400));

        // Drive the process-wide CAS held streak to REPLAY_QUARANTINE_STREAK_STOP.
        let mut last_tripped = false;
        let mut last_count = 0;
        for _ in 0..REPLAY_QUARANTINE_STREAK_STOP {
            let (tripped, count) = record_cas_held_quarantine_streak(400);
            last_tripped = tripped;
            last_count = count;
        }
        assert!(last_tripped);
        assert!(last_count >= REPLAY_QUARANTINE_STREAK_STOP);
        assert!(cas_held_quarantine_streak_stopped_for(400));
        assert!(!cas_held_quarantine_streak_stopped_for(422));

        // Seed ack_stamps() with one stale CAS held pending_quarantine matching 400,
        // one CAS held for 422, and one NON-CAS tick spill file matching 400.
        let k400 = std::path::PathBuf::from("/tmp/held-cas_snapshots-wave32-400.ilp");
        let k422 = std::path::PathBuf::from("/tmp/held-cas_snapshots-wave32-422.ilp");
        let k_non_cas = std::path::PathBuf::from("/tmp/ticks-dhan-wave33-400.ilp");
        {
            let mut m = ack_stamps()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.insert(
                k400.clone(),
                FileAckState {
                    pending: None,
                    resend_through: 0,
                    pending_quarantine: Some(PendingQuarantine {
                        reason: DeferredQuarantineReason::Refused { status: 400 },
                        resume_from: 0,
                        accepted_this_round: 0,
                        landed_this_round: 0,
                        file_len_at_start: 128,
                    }),
                    uncredited_landed_bytes: 0,
                },
            );
            m.insert(
                k422.clone(),
                FileAckState {
                    pending: None,
                    resend_through: 0,
                    pending_quarantine: Some(PendingQuarantine {
                        reason: DeferredQuarantineReason::Refused { status: 422 },
                        resume_from: 0,
                        accepted_this_round: 0,
                        landed_this_round: 0,
                        file_len_at_start: 128,
                    }),
                    uncredited_landed_bytes: 0,
                },
            );
            m.insert(
                k_non_cas.clone(),
                FileAckState {
                    pending: None,
                    resend_through: 0,
                    pending_quarantine: Some(PendingQuarantine {
                        reason: DeferredQuarantineReason::Refused { status: 400 },
                        resume_from: 0,
                        accepted_this_round: 0,
                        landed_this_round: 0,
                        file_len_at_start: 128,
                    }),
                    uncredited_landed_bytes: 0,
                },
            );
        }

        // Recovery reset clears the 400 streak AND strips stale 400 pending_quarantine entries
        // ONLY for `held-cas_snapshots-*`, preserving unrelated 422 entries AND non-CAS tick files.
        reset_cas_held_quarantine_streak();
        assert!(!cas_held_quarantine_streak_stopped_for(400));
        {
            let mut m = ack_stamps()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                m.get(&k400).and_then(|s| s.pending_quarantine).is_none(),
                "stale 400 CAS held pending_quarantine must be cleared on recovery reset"
            );
            assert!(
                m.get(&k422).and_then(|s| s.pending_quarantine).is_some(),
                "unrelated 422 CAS held pending_quarantine must stay intact"
            );
            assert!(
                m.get(&k_non_cas)
                    .and_then(|s| s.pending_quarantine)
                    .is_some(),
                "Wave-33 H2: non-CAS tick spill pending_quarantine must NEVER be wiped by CAS streak reset"
            );
            m.remove(&k400);
            m.remove(&k422);
            m.remove(&k_non_cas);
        }
    }

    #[test]
    fn test_wave33_fresh_sink_view_returns_frozen_when_not_live_and_reads_live_when_live() {
        let frozen = SpillSinkView {
            ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
            suspect: false,
            live: false,
            clean_probes: 77,
            suspect_episodes: 3,
            episode_start: None,
            now_unix_secs: 1_796_900_000,
            mono_secs: 555,
            market_data_floor_unix_nanos: None,
        };
        let got_frozen = fresh_sink_view(&frozen);
        assert_eq!(got_frozen.clean_probes, 77);
        assert_eq!(got_frozen.suspect_episodes, 3);
        assert_eq!(got_frozen.mono_secs, 555);
        assert!(!got_frozen.live);

        let live_view = SpillSinkView {
            live: true,
            ..frozen
        };
        let got_live = fresh_sink_view(&live_view);
        assert!(got_live.live);
        assert_eq!(
            got_live.ensured_tables,
            SpillSinkView::current().ensured_tables
        );
    }

    #[test]
    fn test_wave42_chaos_c1_c5_h2_escaped_newlines_symlinks_rollback_and_shrink() {
        // 1. Escaped newlines inside ILP string fields must never split a row.
        let row1 = b"ticks,sym=A msg=\"line1\\\nline2\" 1700000000000000000\n";
        let row2 = b"ticks,sym=B msg=\"ok\" 1700000001000000000\n";
        let mut combined = Vec::new();
        combined.extend_from_slice(row1);
        combined.extend_from_slice(row2);
        let rows: Vec<&[u8]> = split_ilp_rows(&combined).collect();
        assert_eq!(rows.len(), 2, "escaped newline must not split row1");
        assert_eq!(rows[0], row1);
        assert_eq!(rows[1], row2);
        assert_eq!(last_row_end(&combined), Some(combined.len() - 1));
        assert_eq!(
            last_row_end(&row1[..row1.len() - 1]),
            None,
            "row1 without its final newline has only an escaped newline"
        );

        let dir = std::env::temp_dir().join(format!(
            "tv-wave42-chaos-replay-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");

        // 2. Symlinks must be ignored by list_spill_files and rejected by preflight_held_targets.
        #[cfg(unix)]
        {
            let real_target = dir.join("real-target.txt");
            std::fs::write(&real_target, b"ticks,sym=A p=1 1\n").expect("write real");
            let sym_spill = dir.join("ticks-dhan-2026122509.ilp");
            std::os::unix::fs::symlink(&real_target, &sym_spill).expect("symlink spill");
            assert!(
                list_spill_files(&dir).is_empty(),
                "list_spill_files must not follow symlinks"
            );

            let held_sym = dir.join(format!(
                "{}-replay-dhan-2026122509.ilp",
                crate::tick_persistence::held_spill_prefix(
                    crate::ilp_table_gate::GatedTable::TickQuotes
                )
            ));
            std::os::unix::fs::symlink(&real_target, &held_sym).expect("symlink held");
            let moved = vec![(
                crate::ilp_table_gate::GatedTable::TickQuotes,
                b"tick_quotes,sym=A p=1 1\n".to_vec(),
            )];
            assert!(
                preflight_held_targets(&dir, "dhan-2026122509.ilp", &moved).is_err(),
                "preflight_held_targets must reject symlink targets"
            );
            let _ = std::fs::remove_file(&held_sym);
            let _ = std::fs::remove_file(&sym_spill);
        }

        // 3. commit_unensured_split_tracked must roll back earlier targets on later error.
        let rest = "dhan-2026122510.ilp";
        let first_target = dir.join(format!(
            "{}-replay-{rest}",
            crate::tick_persistence::held_spill_prefix(
                crate::ilp_table_gate::GatedTable::TickQuotes
            )
        ));
        let second_target = dir.join(format!(
            "{}-replay-{rest}",
            crate::tick_persistence::held_spill_prefix(
                crate::ilp_table_gate::GatedTable::FeedAuxPackets
            )
        ));
        std::fs::write(&first_target, b"existing-line\n").expect("seed first");
        std::fs::create_dir_all(&second_target).expect("block second with dir");
        let moved = vec![
            (
                crate::ilp_table_gate::GatedTable::TickQuotes,
                b"tick_quotes,sym=A p=1 1\n".to_vec(),
            ),
            (
                crate::ilp_table_gate::GatedTable::FeedAuxPackets,
                b"feed_aux_packets,sym=A p=1 1\n".to_vec(),
            ),
        ];
        assert!(
            commit_unensured_split_tracked(&dir, rest, &moved).is_err(),
            "second target directory must fail commit"
        );
        assert_eq!(
            std::fs::read(&first_target).expect("read first after rollback"),
            b"existing-line\n",
            "earlier side-file target must be rolled back to its pre-append length"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_inter_chunk_pace_duration() {
        // inter_chunk_pace_duration: live=true with chunks_posted > 0 paces; 0 or !live does not.
        assert_eq!(inter_chunk_pace_duration(false, 0), None);
        assert_eq!(inter_chunk_pace_duration(false, 1), None);
        assert_eq!(inter_chunk_pace_duration(true, 0), None);
        assert_eq!(
            inter_chunk_pace_duration(true, 1),
            Some(std::time::Duration::from_millis(REPLAY_INTER_CHUNK_PACE_MS))
        );
        assert_eq!(
            inter_chunk_pace_duration(true, 5),
            Some(std::time::Duration::from_millis(REPLAY_INTER_CHUNK_PACE_MS))
        );
    }

    #[tokio::test]
    async fn test_suspect_pause_distinct_from_in_session_and_non_regular_empty_refused() {
        let dir = temp_dir("suspect-and-nonreg");
        let path = dir.join("ticks-dhan-1.ilp");
        let payload = "ticks,sym=A p=1i 1\n";
        std::fs::write(&path, payload).expect("write spill");

        let client = crate::http_client::build_probe_client(5).expect("client");
        let quiesce = ArchiveQuiesce::new();
        let wait = std::time::Duration::from_millis(50);
        let mut view = test_spill_view();
        view.suspect = true;

        let out = replay_spill_dir_quiesced(
            &dir,
            "http://127.0.0.1:9/write",
            &client,
            &view,
            &quiesce,
            wait,
            || false,
        )
        .await;
        assert_eq!(out.files_held_sink_suspect, 1);
        assert_eq!(
            out.files_held_in_session, 0,
            "WAL-suspect pause must not be mislabeled as in_session"
        );
        assert_eq!(out.files_failed, 0);
        assert_eq!(out.bytes_replayed, 0);
        assert_eq!(std::fs::read_to_string(&path).expect("intact"), payload);

        let mut merged = SpillReplayOutcome {
            files_held_sink_suspect: 2,
            ..SpillReplayOutcome::default()
        };
        merged.absorb(out);
        assert_eq!(merged.files_held_sink_suspect, 3);

        // Clean view for empty_drained_closed_file regular vs non-regular checks.
        let clean = test_spill_view();
        assert!(matches!(
            empty_drained_closed_file(&path, &clean, "ticks", payload.len() as u64),
            EmptyOutcome::Emptied
        ));
        assert_eq!(std::fs::metadata(&path).expect("meta").len(), 0);

        #[cfg(unix)]
        {
            // Character device (/dev/null) opens with O_WRONLY | O_NOFOLLOW | O_NONBLOCK
            // without truncating and is refused by the `is_file()` descriptor check.
            let dev_null = Path::new("/dev/null");
            assert!(matches!(
                empty_drained_closed_file(dev_null, &clean, "ticks", 0),
                EmptyOutcome::Failed
            ));

            // Symlink to a regular file is refused by O_NOFOLLOW without truncating target.
            let victim = dir.join("victim.ilp");
            std::fs::write(&victim, b"precious-rows\n").expect("seed victim");
            let link = dir.join("ticks-dhan-2.ilp");
            std::os::unix::fs::symlink(&victim, &link).expect("symlink");
            assert!(matches!(
                empty_drained_closed_file(&link, &clean, "ticks", 14),
                EmptyOutcome::Failed
            ));
            assert_eq!(
                std::fs::read(&victim).expect("victim intact"),
                b"precious-rows\n",
                "symlink target must never be truncated"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave47_spill_replay_mcx_choice_b_and_nse_strict_1545() {
        let ist_ns = |y: i32, m: u32, d: u32, h: u32, min: u32, s: u32| -> i64 {
            chrono::NaiveDate::from_ymd_opt(y, m, d)
                .and_then(|date| date.and_hms_opt(h, min, s))
                .expect("valid IST")
                .and_utc()
                .timestamp()
                .saturating_mul(1_000_000_000)
        };
        let line = |table: &str, seg: &str, ns: i64| -> Vec<u8> {
            format!("{table},segment={seg},feed=dhan security_id=1i,ltp=1.0 {ns}\n").into_bytes()
        };
        // Summer (2026-07-15): MCX accepts through 23:33:59, refuses 23:34:00; NSE refuses 15:45:00.
        assert!(!line_is_positively_out_of_window(
            &line("ticks", "MCX_COMM", ist_ns(2026, 7, 15, 23, 33, 59)),
            false
        ));
        assert!(line_is_positively_out_of_window(
            &line("ticks", "MCX_COMM", ist_ns(2026, 7, 15, 23, 34, 0)),
            false
        ));
        assert!(line_is_positively_out_of_window(
            &line("ticks", "NSE_EQ", ist_ns(2026, 7, 15, 15, 45, 0)),
            false
        ));
        // Winter (2026-12-16): MCX accepts through 23:58:59, refuses 23:59:00 (both clocks).
        assert!(!line_is_positively_out_of_window(
            &line("market_depth", "MCX_COMM", ist_ns(2026, 12, 16, 23, 58, 59)),
            true
        ));
        assert!(line_is_positively_out_of_window(
            &line("market_depth", "MCX_COMM", ist_ns(2026, 12, 16, 23, 59, 0)),
            true
        ));
        // Untagged line fails closed to NSE/BSE window.
        let untagged = format!(
            "ticks,feed=dhan ltp=1.0 {}\n",
            ist_ns(2026, 12, 16, 18, 0, 0)
        );
        assert!(line_is_positively_out_of_window(untagged.as_bytes(), false));
        // RT3-L1: an escaped comma in a tag value or measurement name MUST NOT
        // spoof `segment=MCX_COMM`, whereas an escaped backslash right before a
        // real unescaped comma (`\\,segment=MCX_COMM`) IS a real tag separator.
        let winter_evening = ist_ns(2026, 12, 16, 20, 0, 0);
        let spoof_val = format!("ticks,foo=a\\,segment=MCX_COMM ltp=1.0 {winter_evening}\n");
        assert_eq!(ilp_line_segment_code(spoof_val.as_bytes()), u8::MAX);
        assert!(line_is_positively_out_of_window(
            spoof_val.as_bytes(),
            false
        ));
        let spoof_meas = format!("ticks\\,segment=MCX_COMM,feed=dhan ltp=1.0 {winter_evening}\n");
        assert_eq!(ilp_line_segment_code(spoof_meas.as_bytes()), u8::MAX);
        assert!(line_is_positively_out_of_window(
            spoof_meas.as_bytes(),
            false
        ));
        let real_after_escaped_bs =
            format!("ticks,foo=a\\\\,segment=MCX_COMM ltp=1.0 {winter_evening}\n");
        assert_eq!(
            ilp_line_segment_code(real_after_escaped_bs.as_bytes()),
            tickvault_common::constants::EXCHANGE_SEGMENT_MCX_COMM
        );
        assert!(!line_is_positively_out_of_window(
            real_after_escaped_bs.as_bytes(),
            false
        ));
        let escaped_space_val = format!("ticks,segment=MCX_COMM\\  ltp=1.0 {winter_evening}\n");
        assert_eq!(ilp_line_segment_code(escaped_space_val.as_bytes()), u8::MAX);
        assert!(line_is_positively_out_of_window(
            escaped_space_val.as_bytes(),
            false
        ));
    }
}

/// The first path in `quarantine` named `name` or `name.<n>` that nothing
/// occupies. `symlink_metadata`, so a dangling link also counts as occupied,
/// and only `ErrorKind::NotFound` is treated as free (fail closed on
/// `PermissionDenied` or other metadata errors).
/// Cold path: bounded by [`QUARANTINE_NAME_ATTEMPTS`].
#[cfg(test)]
fn free_quarantine_path(
    quarantine: &Path,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::path::PathBuf> {
    let base = quarantine.join(name);
    if quarantine_slot_is_free(&base)? {
        return Ok(base);
    }
    let stem = name.to_string_lossy();
    // O(1) EXEMPT: begin — cold quarantine path, bounded by QUARANTINE_NAME_ATTEMPTS
    for n in 1..QUARANTINE_NAME_ATTEMPTS {
        let candidate = quarantine.join(format!("{stem}.{n}"));
        if quarantine_slot_is_free(&candidate)? {
            return Ok(candidate);
        }
    }
    // O(1) EXEMPT: end
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free quarantine name left for this spill file",
    ))
}

#[cfg(test)]
static CAS_STREAK_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod wave45_tests;
