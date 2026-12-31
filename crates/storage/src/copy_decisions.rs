//! Which copy of a twice-subscribed packet the drain kept (owner Quote 68
//! step 5, 2026-12-24).
//!
//! The top contracts are subscribed on two main-feed sockets (scope lock
//! 2026-10-02). Both copies of a packet reach the write-ahead log and so the
//! raw recording; the drain writes one. The recording holds no socket and its
//! order is not the drain's order, so which copy was kept cannot be worked
//! out from it. This module records the choice: one 64-bit word per packet of
//! a backup contract, its capture sequence with the top bit set when the copy
//! was dropped.
//!
//! # Flow
//!
//! The drain pushes a word into a pre-sized buffer ([`CopyDecisionLog::note`],
//! O(1), no allocation, no clock, no lock, no system call). The drain's 500 ms
//! flush arm ([`CopyDecisionLog::hand_off`]), or a half-full buffer, moves the
//! buffer to the `tv-copy-decisions` thread with `try_send`, never waiting,
//! and takes a spent one back. The thread appends one checked block per IST
//! day to `data/copy-decisions/<day>/copy-decisions-<process start>.tvcd` and
//! syncs it. The app copies the files to `raw-frames/<day>/` after the close.
//!
//! # Loss is recorded, never silent
//!
//! A word that finds no room, or a block the disk refused, widens a HOLE: a
//! sequence range written with the next block that lands. A reader that finds
//! a hole, a torn block or a missing file cannot call the day complete.
//!
//! A process that is killed cannot write its last words down, so the next
//! one does: a clean shutdown ends the file with a CLOSED block, and at start
//! the thread looks for an earlier process's newest file that has none. From
//! that file's last word to the last frame the recording holds becomes a hole
//! in each day it touches. Every process opens its day file at start, so a
//! kill before the first word leaves that trace too.
//!
//! The writer threads also ask [`DecisionProgress::wait_settled`] before a
//! batch is left in the raw recording only (`crate::raw_only`): rows whose
//! verdicts are not on disk yet are stored, so a kill never leaves a packet
//! with neither a verdict nor a stored row. Verdicts of frames newer than the
//! batch do not hold it back: they are still in the drain's buffer nearly
//! always, and waiting for them would store almost every batch.
//!
//! # Honest limits
//!
//! - The hole a kill leaves starts one second before the file's last word and
//!   ends at the last recorded frame, so it is wider than what was lost, and
//!   verdicts a later replay records inside it do not narrow it: that day
//!   reads INCOMPLETE. A restart that shuts down cleanly leaves no hole.
//! - A process killed before its first word was written gets a hole from its
//!   own start, so verdicts its boot replay had just given older frames can be
//!   missing without one.

use std::io::{Read, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};

use tickvault_common::constants::IST_UTC_OFFSET_NANOS;
use tracing::{debug, warn};

use crate::wal_applied_watermark::REPLAY_REORDER_SLACK_SEQ;
use crate::ws_frame_spill::crc32_ieee_of;

/// Set on a word whose copy was dropped.
const DROPPED_BIT: u64 = 1 << 63;

/// Words the drain's buffer holds: at the measured 413 backup packets a
/// second dropped (about twice that judged) this is over a minute of verdicts.
pub const COPY_DECISIONS_BUFFER_WORDS: usize = 65_536;

/// A buffer at least this full is handed off at once (a WAL replay judges far
/// faster than the 500 ms arm).
const HAND_OFF_WORDS: usize = COPY_DECISIONS_BUFFER_WORDS / 2;

/// Buffers that can wait for the thread. SPACE: at most this many plus the
/// drain's own and the one being written, 512 KiB each.
const QUEUE_BLOCKS: usize = 4;

/// Seconds a shutdown waits for the thread to take and write the last block.
const CLOSE_WAIT_SECS: u64 = 2;

/// One step of [`DecisionProgress::wait_settled`].
const SETTLED_POLL_MILLIS: u64 = 1;

/// The folder the files are written under, relative to the app folder.
pub const COPY_DECISIONS_DIR: &str = "data/copy-decisions";

/// Start of every file name.
pub const COPY_DECISIONS_FILE_PREFIX: &str = "copy-decisions-";
/// End of every local file name.
pub const COPY_DECISIONS_FILE_SUFFIX: &str = ".tvcd";
/// Added to a killed process's file name for the note that says its hole is
/// written, so the next boot does not write it again.
const HOLE_NOTED_SUFFIX: &str = ".holed";
/// One hole is written into at most this many days after its first day and
/// before its last one (a kill then a long week-end, or a replay of a long
/// backlog). Days further from both ends are not marked.
const MAX_HOLE_DAYS: i64 = 10;

/// Verdicts recorded, by `copy` (`kept`, `dropped`). Local `/metrics` only.
pub const COPY_DECISIONS_COUNTER: &str = "tv_copy_decisions_recorded_total";
/// Verdicts that could not be recorded (each is inside a hole). Local only.
pub const COPY_DECISIONS_HOLE_COUNTER: &str = "tv_copy_decisions_unrecorded_total";

const FILE_MAGIC: &[u8; 8] = b"TVCD0001";
/// Magic, IST day number, process start (UTC nanos), app commit (40 bytes).
const HEADER_BYTES: usize = 8 + 8 + 8 + 40;
/// Kind, word count.
const BLOCK_HEAD_BYTES: usize = 1 + 4;
const BLOCK_CRC_BYTES: usize = 4;
const KIND_VERDICTS: u8 = 1;
const KIND_HOLE: u8 = 2;
/// No words: the process shut down cleanly after everything before it.
const KIND_CLOSED: u8 = 3;
/// A block claiming more words than this is damage, not data.
const MAX_BLOCK_WORDS: usize = COPY_DECISIONS_BUFFER_WORDS;

const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// A span of sequences whose verdicts were not all recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hole {
    pub low_seq: u64,
    pub high_seq: u64,
    /// Verdicts lost inside it.
    pub words: u64,
}

fn widen(hole: &mut Option<Hole>, seq: u64, words: u64) {
    let h = hole.get_or_insert(Hole {
        low_seq: seq,
        high_seq: seq,
        words: 0,
    });
    h.low_seq = h.low_seq.min(seq);
    h.high_seq = h.high_seq.max(seq);
    h.words = h.words.saturating_add(words);
}

/// One hand-off to the thread.
#[derive(Debug, Default)]
struct Block {
    words: Vec<u64>,
    hole: Option<Hole>,
    /// The last one of a clean shutdown: the file is closed after it.
    closing: bool,
}

/// How far the thread has come: verdicts handed to it, verdicts settled (on
/// disk as a word, or inside a hole that is on disk), and the lowest sequence
/// whose verdict the drain still holds.
#[derive(Debug)]
pub struct DecisionProgress {
    handed: AtomicU64,
    settled: AtomicU64,
    /// [`NOTHING_HELD`] while the drain's buffer is empty.
    held_from: AtomicU64,
}

/// No verdict waits in the drain's buffer.
const NOTHING_HELD: u64 = u64::MAX;

impl Default for DecisionProgress {
    fn default() -> Self {
        Self {
            handed: AtomicU64::new(0),
            settled: AtomicU64::new(0),
            held_from: AtomicU64::new(NOTHING_HELD),
        }
    }
}

impl DecisionProgress {
    /// Whether every verdict on a frame at or below `max_seq` given so far is
    /// settled, waiting at most `millis` for the thread. A writer thread asks
    /// for its own batch, whose verdicts were all given before the batch was
    /// handed to it. It can sleep: never on the frame drain.
    #[must_use]
    pub fn wait_settled(&self, max_seq: u64, millis: u64) -> bool {
        for _ in 0..millis {
            if self.is_settled(max_seq) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(SETTLED_POLL_MILLIS));
        }
        self.is_settled(max_seq)
    }

    /// The buffer first, then the hand-overs: the drain publishes them in the
    /// other order, so a verdict that has just left the buffer is always
    /// counted as handed over.
    fn is_settled(&self, max_seq: u64) -> bool {
        self.held_from.load(Ordering::Acquire) > max_seq
            && self.settled.load(Ordering::Acquire) >= self.handed.load(Ordering::Acquire)
    }
}

/// The drain's half: a pre-sized buffer and the thread's queue.
#[derive(Debug, Default)]
pub struct CopyDecisionLog {
    words: Vec<u64>,
    hole: Option<Hole>,
    to_thread: Option<SyncSender<Block>>,
    spent: Option<Receiver<Vec<u64>>>,
    /// A spent buffer taken for a hand-off the queue then refused.
    spare: Option<Vec<u64>>,
    /// The last hand-off was refused: only the flush arm tries again, so a
    /// stuck thread costs a packet nothing but the push.
    refused: bool,
    /// Verdicts given so far, published in `progress` at each hand-off.
    noted: u64,
    /// The lowest sequence in `words` or `hole`, as published.
    held_from: u64,
    progress: Option<Arc<DecisionProgress>>,
    done: Option<Receiver<()>>,
}

impl CopyDecisionLog {
    /// Records nothing: every caller but the live lane.
    #[must_use]
    pub const fn off() -> Self {
        Self {
            words: Vec::new(),
            hole: None,
            to_thread: None,
            spent: None,
            spare: None,
            refused: false,
            noted: 0,
            held_from: NOTHING_HELD,
            progress: None,
            done: None,
        }
    }

    /// The thread's progress; `None` while nothing is recorded.
    #[must_use]
    // TEST-EXEMPT: read by the settled tests in copy_decisions_tests.rs.
    pub fn progress(&self) -> Option<Arc<DecisionProgress>> {
        self.progress.clone()
    }

    /// Starts the writer thread over `dir`. A thread that cannot start leaves
    /// the log off and says so: the feed runs either way, and the day then
    /// has no decisions, which the reader reports.
    #[must_use]
    pub fn start(dir: PathBuf, commit: &str) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Block>(QUEUE_BLOCKS);
        let (spent_tx, spent_rx) = std::sync::mpsc::sync_channel::<Vec<u64>>(QUEUE_BLOCKS + 1);
        for _ in 0..=QUEUE_BLOCKS {
            // The lane has exactly this many slots, so none is refused.
            let _placed = spent_tx.try_send(Vec::with_capacity(COPY_DECISIONS_BUFFER_WORDS));
        }
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let mut files = DecisionFiles::new(dir, commit);
        files.counter_kept.increment(0);
        files.counter_dropped.increment(0);
        files.counter_hole.increment(0);
        let progress = Arc::new(DecisionProgress::default());
        let shared = Arc::clone(&progress);
        let spawned = std::thread::Builder::new()
            .name("tv-copy-decisions".to_owned())
            .spawn(move || {
                files.begin(process_stamp_nanos(), last_recorded_frame());
                while let Ok(mut block) = rx.recv() {
                    files.write(&block.words, block.hole);
                    if block.closing {
                        files.write_closed();
                    }
                    shared.settled.store(files.settled_words, Ordering::Release);
                    block.words.clear();
                    let _dropped_if_full = spent_tx.try_send(block.words);
                }
                let _drain_gone = done_tx.try_send(());
            });
        match spawned {
            Ok(_detached) => Self {
                words: Vec::with_capacity(COPY_DECISIONS_BUFFER_WORDS),
                hole: None,
                to_thread: Some(tx),
                spent: Some(spent_rx),
                spare: None,
                refused: false,
                noted: 0,
                held_from: NOTHING_HELD,
                progress: Some(progress),
                done: Some(done_rx),
            },
            Err(err) => {
                // APPROVED: no market data; the day then has no decisions file and the check reads INCOMPLETE.
                warn!(
                    %err,
                    "copy decisions: the writer thread could not start, so which backup copy \
                     was kept is not recorded this session (no tick is affected)"
                );
                Self::off()
            }
        }
    }

    /// Records one packet's verdict. O(1), no allocation; one branch while
    /// off. A half-full buffer is handed off here once; after a refusal only
    /// [`Self::hand_off`]'s own caller, the flush arm, tries again.
    #[inline]
    pub fn note(&mut self, capture_seq: u64, dropped: bool) {
        if self.to_thread.is_none() {
            return;
        }
        if self.words.len() >= HAND_OFF_WORDS && !self.refused {
            self.hand_off();
        }
        self.noted = self.noted.saturating_add(1);
        if capture_seq < self.held_from {
            self.held_from = capture_seq;
            if let Some(p) = &self.progress {
                // One writer: a store, never a read-modify-write.
                p.held_from.store(capture_seq, Ordering::Release);
            }
        }
        if self.words.len() < self.words.capacity() {
            self.words.push(if dropped {
                capture_seq | DROPPED_BIT
            } else {
                capture_seq
            });
        } else {
            widen(&mut self.hole, capture_seq, 1);
        }
    }

    /// Moves the buffer to the thread when it holds anything and both a spent
    /// buffer and a queue slot are free; otherwise keeps it for the next
    /// call. Never waits, never allocates. O(1).
    pub fn hand_off(&mut self) {
        if self.words.is_empty() && self.hole.is_none() {
            return;
        }
        let (Some(tx), Some(spent)) = (self.to_thread.as_ref(), self.spent.as_ref()) else {
            return;
        };
        let Some(fresh) = self.spare.take().or_else(|| spent.try_recv().ok()) else {
            self.refused = true;
            return;
        };
        let block = Block {
            words: std::mem::replace(&mut self.words, fresh),
            hole: self.hole.take(),
            closing: false,
        };
        match tx.try_send(block) {
            Ok(()) => {
                self.refused = false;
                self.held_from = NOTHING_HELD;
                if let Some(p) = &self.progress {
                    p.handed.store(self.noted, Ordering::Release);
                    p.held_from.store(NOTHING_HELD, Ordering::Release);
                }
            }
            Err(TrySendError::Full(back) | TrySendError::Disconnected(back)) => {
                // Not taken: keep the full buffer, and the fresh one for the
                // next try. A queue that stays full ends in a counted hole.
                self.spare = Some(std::mem::replace(&mut self.words, back.words));
                self.hole = back.hole;
                self.refused = true;
            }
        }
    }

    /// Shutdown: hands the last buffer over and waits, at most
    /// [`CLOSE_WAIT_SECS`], for the thread to write everything it was given.
    pub fn close(&mut self) {
        let Some(tx) = self.to_thread.take() else {
            return;
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(CLOSE_WAIT_SECS);
        // Sent even when empty: it closes the file. Not sent, the file stays
        // open and the next process writes the hole.
        let block = Block {
            words: std::mem::take(&mut self.words),
            hole: self.hole.take(),
            closing: true,
        };
        if matches!(
            crate::tick_persistence::hand_off_before(&tx, block, deadline),
            crate::tick_persistence::ShutdownHandOff::Sent
        ) {
            if let Some(p) = &self.progress {
                p.handed.store(self.noted, Ordering::Release);
                p.held_from.store(NOTHING_HELD, Ordering::Release);
            }
        } else {
            warn!(
                "copy decisions: the last verdicts were not handed over at shutdown; the next \
                 start records them as a hole"
            );
        }
        drop(tx);
        if let Some(done) = self.done.take() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if done.recv_timeout(left).is_err() {
                warn!("copy decisions: the writer did not finish before the shutdown deadline");
            }
        }
    }
}

/// The IST day number (days since 1970-01-01 IST) a capture sequence falls on.
/// A frame number is UTC nanoseconds, so this is the day it was received.
#[must_use]
// TEST-EXEMPT: asserted in copy_decisions_tests.rs.
pub fn ist_day_of_seq(seq: u64) -> i64 {
    i64::try_from(seq & !DROPPED_BIT)
        .unwrap_or(i64::MAX)
        .saturating_add(IST_UTC_OFFSET_NANOS)
        .div_euclid(NANOS_PER_DAY)
}

/// `YYYY-MM-DD` of an IST day number.
fn day_text(day: i64) -> Option<String> {
    let days = u64::try_from(day).ok()?;
    chrono::NaiveDate::default()
        .checked_add_days(chrono::Days::new(days))
        .map(|d| d.format("%Y-%m-%d").to_string())
}

/// The process start, UTC nanos, that names this process's files: read once.
#[must_use]
// TEST-EXEMPT: names the files the tests in copy_decisions_tests.rs read back.
pub fn process_stamp_nanos() -> i64 {
    static STAMP: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *STAMP.get_or_init(|| chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0))
}

/// The newest frame the recording holds from earlier processes: the boot
/// fold's own reading, or this process's start before the fold ran.
fn last_recorded_frame() -> u64 {
    crate::wal_applied_watermark::applied_watermark()
        .boot_frame_high()
        .filter(|s| *s > 0)
        .unwrap_or_else(|| u64::try_from(process_stamp_nanos()).unwrap_or(0))
}

/// What a killed process left unrecorded.
#[derive(Debug, PartialEq, Eq)]
struct Unrecorded {
    low_seq: u64,
    high_seq: u64,
    /// The file it stopped in.
    file: PathBuf,
}

/// Every earlier process whose newest file does not end with a CLOSED block
/// and has no note yet. `own` is this process's stamp, `last_frame` the
/// newest frame recorded before it. O(files), plus O(bytes) of each killed
/// process's newest file. Cold: once per start, on the thread.
fn killed_processes(dir: &Path, own: i64, last_frame: u64) -> std::io::Result<Vec<Unrecorded>> {
    // Newest file of each process: the last by day, then by part number.
    let mut newest: std::collections::BTreeMap<i64, (String, u32, PathBuf)> =
        std::collections::BTreeMap::new();
    for (day, path) in list_local_files(dir)? {
        let Some((stamp, part)) = stamp_and_part(&path).filter(|(s, _)| *s != own) else {
            continue;
        };
        let place = (day, part, path);
        if newest.get(&stamp).is_none_or(|held| *held < place) {
            newest.insert(stamp, place);
        }
    }
    let starts: Vec<i64> = newest.keys().copied().collect();
    let mut out = Vec::new();
    for (i, (stamp, (_, _, file))) in newest.into_iter().enumerate() {
        if ends_closed(&file)? || hole_note_of(&file).exists() {
            continue;
        }
        let mut last_word = None;
        let mut reader = std::io::BufReader::new(std::fs::File::open(&file)?);
        let mut header = [0_u8; HEADER_BYTES];
        let whole = fill(&mut reader, &mut header)? == HEADER_BYTES;
        while whole && let NextBlock::Block(kind, words) = next_block(&mut reader)? {
            if kind == KIND_VERDICTS {
                last_word = words.last().map(|w| w & !DROPPED_BIT).or(last_word);
            }
        }
        let from = last_word.unwrap_or_else(|| u64::try_from(stamp).unwrap_or(0));
        // It received nothing after the next process started.
        let until = starts
            .get(i + 1)
            .and_then(|next| u64::try_from(*next).ok())
            .map_or(last_frame, |next| next.min(last_frame));
        let low_seq = from.saturating_sub(REPLAY_REORDER_SLACK_SEQ);
        out.push(Unrecorded {
            low_seq,
            high_seq: until.max(from),
            file,
        });
    }
    Ok(out)
}

/// Whether a copied file of an earlier process may be deleted without losing
/// what a start still has to learn from it. That process's newest file says
/// whether it was killed, so it stays until its older files are gone, and until
/// it is closed or its hole is noted. Every other file may go. O(files), cold.
///
/// # Errors
/// The folder could not be listed or the file could not be read.
pub fn may_remove(dir: &Path, file: &Path) -> std::io::Result<bool> {
    let Some((stamp, part)) = stamp_and_part(file) else {
        return Ok(false);
    };
    let (mut newer, mut others) = (false, false);
    let day_of = |p: &Path| p.parent().and_then(Path::file_name).map(ToOwned::to_owned);
    let own_place = (day_of(file), part);
    for (_, path) in list_local_files(dir)? {
        if path == file {
            continue;
        }
        if let Some((s, p)) = stamp_and_part(&path)
            && s == stamp
        {
            others = true;
            newer |= (day_of(&path), p) > own_place;
        }
    }
    if newer {
        return Ok(true);
    }
    Ok(!others && (ends_closed(file)? || hole_note_of(file).exists()))
}

/// Whether the file's last block is the CLOSED one, from its last bytes. O(1).
fn ends_closed(file: &Path) -> std::io::Result<bool> {
    let mut want = Vec::with_capacity(BLOCK_HEAD_BYTES + BLOCK_CRC_BYTES);
    encode_block(&mut want, KIND_CLOSED, &[]);
    let mut file = std::fs::File::open(file)?;
    if file.metadata()?.len() < (HEADER_BYTES + want.len()) as u64 {
        return Ok(false);
    }
    file.seek(std::io::SeekFrom::End(-(want.len() as i64)))?;
    let mut tail = vec![0_u8; want.len()];
    Ok(fill(&mut file, &mut tail)? == want.len() && tail == want)
}

/// The process start and part number in a file name.
fn stamp_and_part(path: &Path) -> Option<(i64, u32)> {
    let name = path
        .file_name()?
        .to_str()?
        .strip_prefix(COPY_DECISIONS_FILE_PREFIX)?
        .strip_suffix(COPY_DECISIONS_FILE_SUFFIX)?;
    match name.split_once('-') {
        Some((stamp, part)) => Some((stamp.parse().ok()?, part.parse().ok()?)),
        None => Some((name.parse().ok()?, 0)),
    }
}

fn hole_note_of(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(HOLE_NOTED_SUFFIX);
    PathBuf::from(name)
}

/// The thread's half: the open day file and the hole a failed write left.
struct DecisionFiles {
    dir: PathBuf,
    commit: [u8; 40],
    open: Option<(i64, std::fs::File)>,
    /// The newest day this process has a file for: the one closed at shutdown
    /// and read at the next start.
    newest_day: Option<i64>,
    /// A day and the first part of its file not known to end inside a block,
    /// so a disk that keeps refusing never has the parts before it read again.
    first_whole_part: (i64, u32),
    hole: Option<Hole>,
    scratch: Vec<u8>,
    failures: u64,
    /// Verdicts taken from the drain, and how many of them are on disk (as a
    /// word or inside a written hole).
    taken_words: u64,
    settled_words: u64,
    /// Pre-resolved counter handles (resolved once per writer instance; zero
    /// registry lookups per batch while preserving `with_local_recorder`
    /// isolation in tests).
    counter_dropped: metrics::Counter,
    counter_kept: metrics::Counter,
    counter_hole: metrics::Counter,
}

impl DecisionFiles {
    fn new(dir: PathBuf, commit: &str) -> Self {
        let mut id = [b' '; 40];
        for (slot, byte) in id.iter_mut().zip(commit.bytes()) {
            *slot = byte;
        }
        Self {
            dir,
            commit: id,
            open: None,
            newest_day: None,
            first_whole_part: (0, 0),
            hole: None,
            scratch: Vec::new(),
            failures: 0,
            taken_words: 0,
            settled_words: 0,
            counter_dropped: metrics::counter!(COPY_DECISIONS_COUNTER, "copy" => "dropped"),
            counter_kept: metrics::counter!(COPY_DECISIONS_COUNTER, "copy" => "kept"),
            counter_hole: metrics::counter!(COPY_DECISIONS_HOLE_COUNTER),
        }
    }

    /// Opens today's file, so a kill at any moment leaves a file with no
    /// CLOSED block, and records what earlier killed processes lost.
    fn begin(&mut self, now_nanos: i64, last_frame: u64) {
        let today = ist_day_of_seq(u64::try_from(now_nanos).unwrap_or(0));
        self.scratch.clear();
        if let Err(err) = self.append(today) {
            // APPROVED: no market data; the next write tries again and says so.
            warn!(%err, "copy decisions: today's file could not be opened at start");
        }
        let killed = match killed_processes(&self.dir, process_stamp_nanos(), last_frame) {
            Ok(killed) => killed,
            Err(err) => {
                // APPROVED: no market data; the next start looks again.
                warn!(%err, "copy decisions: earlier files could not be checked for a kill");
                return;
            }
        };
        for lost in killed {
            match self.write_unrecorded(&lost) {
                Ok(()) => warn!(
                    file = %lost.file.display(),
                    low_seq = lost.low_seq,
                    high_seq = lost.high_seq,
                    "copy decisions: the app ended without a shutdown, so its last verdicts are \
                     recorded as a hole and that day cannot be proved (no tick is affected)"
                ),
                Err(err) => {
                    // APPROVED: no market data; no note is written, so the next start tries again.
                    warn!(%err, "copy decisions: a killed process's hole could not be written");
                }
            }
        }
    }

    /// Writes one killed process's hole into every day it touches, then the
    /// note that says so.
    fn write_unrecorded(&mut self, lost: &Unrecorded) -> std::io::Result<()> {
        self.append_hole_to_its_days(Hole {
            low_seq: lost.low_seq,
            high_seq: lost.high_seq,
            words: 0,
        })?;
        let note = hole_note_of(&lost.file);
        crate::wal_applied_watermark::write_fresh(&note, b"")?;
        if let Some(parent) = note.parent() {
            crate::seal_spill::sync_directory(parent)?;
        }
        Ok(())
    }

    /// Writes one hole into the file of every day it touches: a day's reader
    /// opens that day's files only. The last day always gets it: it is the one
    /// being recorded now. A refused day leaves another day's open file alone.
    fn append_hole_to_its_days(&mut self, h: Hole) -> std::io::Result<()> {
        let (first, last) = (ist_day_of_seq(h.low_seq), ist_day_of_seq(h.high_seq));
        let near = |d: &i64| {
            d.saturating_sub(first) <= MAX_HOLE_DAYS || last.saturating_sub(*d) <= MAX_HOLE_DAYS
        };
        for day in (first..=last).filter(near) {
            self.scratch.clear();
            encode_block(
                &mut self.scratch,
                KIND_HOLE,
                &[h.low_seq, h.high_seq, h.words],
            );
            if let Err(err) = self.append(day) {
                self.open = self.open.take().filter(|(open, _)| *open != day);
                return Err(err);
            }
        }
        Ok(())
    }

    /// Ends this process's newest day file, whichever day was written last (a
    /// replay writes older days): the next start looks for the end there.
    /// Everything this process judged is on disk by then; not written while a
    /// hole still waits.
    fn write_closed(&mut self) {
        if self.hole.is_some() {
            return;
        }
        self.scratch.clear();
        encode_block(&mut self.scratch, KIND_CLOSED, &[]);
        if let Some(day) = self.newest_day
            && let Err(err) = self.append(day)
        {
            // APPROVED: no market data; the next start records a hole instead.
            warn!(%err, "copy decisions: the file could not be closed at shutdown");
        }
    }

    /// Writes one hand-off: a hole record first, then one block per run of
    /// words of one IST day, synced once per run. O(words).
    fn write(&mut self, words: &[u64], hole: Option<Hole>) {
        self.taken_words = self
            .taken_words
            .saturating_add(words.len() as u64)
            .saturating_add(hole.map_or(0, |h| h.words));
        if let Some(h) = hole {
            self.counter_hole.increment(h.words);
            widen(&mut self.hole, h.low_seq, h.words);
            widen(&mut self.hole, h.high_seq, 0);
        }
        let mut rest = words;
        while let Some(first) = rest.first() {
            let day = ist_day_of_seq(*first);
            let run = rest
                .iter()
                .position(|w| ist_day_of_seq(*w) != day)
                .unwrap_or(rest.len());
            let (block, tail) = rest.split_at(run);
            self.write_run(day, block);
            rest = tail;
        }
        if words.is_empty()
            && let Some(h) = self.hole
        {
            self.write_run(ist_day_of_seq(h.low_seq), &[]);
        }
        if self.hole.is_none() {
            self.settled_words = self.taken_words;
        }
    }

    /// Appends the pending hole (if any) and `block` to `day`'s file. A hole
    /// that touches another day goes to its own days' files first, and stays
    /// pending while one of them refuses it: in this day's file its own day
    /// would read as complete. A failure widens the hole over the block and is
    /// tried again with the next one.
    fn write_run(&mut self, day: i64, block: &[u64]) {
        let only_here =
            |h: &Hole| ist_day_of_seq(h.low_seq) == day && ist_day_of_seq(h.high_seq) == day;
        if let Some(h) = self.hole.filter(|h| !only_here(h)) {
            match self.append_hole_to_its_days(h) {
                Ok(()) => self.hole = None,
                Err(err) => self.note_failure(&err),
            }
        }
        let hole_here = self.hole.filter(only_here);
        self.scratch.clear();
        if let Some(h) = hole_here {
            encode_block(
                &mut self.scratch,
                KIND_HOLE,
                &[h.low_seq, h.high_seq, h.words],
            );
        }
        if !block.is_empty() {
            encode_block(&mut self.scratch, KIND_VERDICTS, block);
        }
        if self.scratch.is_empty() {
            return;
        }
        match self.append(day) {
            Ok(()) => {
                if hole_here.is_some() {
                    self.hole = None;
                }
                let dropped = block.iter().filter(|w| **w & DROPPED_BIT != 0).count();
                self.counter_dropped.increment(dropped as u64);
                self.counter_kept
                    .increment(block.len().saturating_sub(dropped) as u64);
            }
            Err(err) => {
                // A torn block may be on disk; a new file never follows it.
                self.open = None;
                for w in block {
                    widen(&mut self.hole, *w & !DROPPED_BIT, 1);
                }
                self.counter_hole.increment(block.len() as u64);
                self.note_failure(&err);
            }
        }
    }

    /// Counts one refused write and says so at powers of two.
    fn note_failure(&mut self, err: &std::io::Error) {
        self.failures = self.failures.saturating_add(1);
        if self.failures.is_power_of_two() {
            // APPROVED: no market data; the unwritten words are counted and recorded as a hole.
            warn!(
                %err,
                failures_so_far = self.failures,
                "copy decisions: a block could not be written; its sequences are recorded as a \
                 hole once their day's file takes it (no tick is affected)"
            );
        }
    }

    fn append(&mut self, day: i64) -> std::io::Result<()> {
        if self.open.as_ref().is_none_or(|(d, _)| *d != day) {
            self.open = Some((day, self.open_day(day)?));
            self.newest_day = self.newest_day.max(Some(day));
        }
        let Some((_, file)) = self.open.as_mut() else {
            return Err(std::io::Error::other("no open day file"));
        };
        file.write_all(&self.scratch)?;
        file.sync_data()
    }

    /// Opens this process's file for `day`, writing the header when new. A
    /// file that ends inside a block (a failed write) is not appended to:
    /// the next free name (`-1`, `-2`, ...) is taken instead.
    fn open_day(&mut self, day: i64) -> std::io::Result<std::fs::File> {
        let name = day_text(day).ok_or_else(|| std::io::Error::other("no such day"))?;
        let dir = self.dir.join(name);
        std::fs::create_dir_all(&dir)?;
        let stamp = process_stamp_nanos();
        if self.first_whole_part.0 != day {
            self.first_whole_part = (day, 0);
        }
        for part in self.first_whole_part.1..1_000 {
            let suffix = if part == 0 {
                String::new()
            } else {
                format!("-{part}")
            };
            let path = dir.join(format!(
                "{COPY_DECISIONS_FILE_PREFIX}{stamp}{suffix}{COPY_DECISIONS_FILE_SUFFIX}"
            ));
            match std::fs::OpenOptions::new()
                .append(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    let mut header = Vec::with_capacity(HEADER_BYTES);
                    header.extend_from_slice(FILE_MAGIC);
                    header.extend_from_slice(&day.to_le_bytes());
                    header.extend_from_slice(&stamp.to_le_bytes());
                    header.extend_from_slice(&self.commit);
                    let started = file.write_all(&header).and_then(|()| file.sync_all());
                    keep_if_started(&path, started)?;
                    std::fs::File::open(&dir)?.sync_all()?;
                    return Ok(file);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if file_is_intact(&path)? {
                        return std::fs::OpenOptions::new().append(true).open(&path);
                    }
                    self.first_whole_part = (day, part.saturating_add(1));
                    debug!(path = %path.display(), "copy decisions: file ends mid-block; next name");
                }
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::other("no free copy-decisions file name"))
    }
}

/// Streams a copy-decisions file block by block using a `BufReader` to verify
/// its header and every block checksum without loading the entire file into RAM.
fn file_is_intact(path: &Path) -> std::io::Result<bool> {
    let mut reader = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut header = [0_u8; HEADER_BYTES];
    if fill(&mut reader, &mut header)? != HEADER_BYTES || !header.starts_with(FILE_MAGIC) {
        return Ok(false);
    }
    loop {
        match next_block(&mut reader)? {
            NextBlock::End => return Ok(true),
            NextBlock::Block(KIND_VERDICTS, _) => {}
            NextBlock::Block(KIND_HOLE, words) if words.len() == 3 => {}
            NextBlock::Block(KIND_CLOSED, words) if words.is_empty() => {}
            NextBlock::Block(..) | NextBlock::Torn => return Ok(false),
        }
    }
}

/// Passes on whether a new file's header landed, removing the file when it
/// did not. A full disk still makes empty files: each one kept its name, and
/// after 1,000 tries (about 8 minutes) no name was free for the rest of the
/// day, disk space or not.
fn keep_if_started(path: &Path, started: std::io::Result<()>) -> std::io::Result<()> {
    if started.is_err() {
        // Best effort: one that stays only costs its name.
        drop(std::fs::remove_file(path));
    }
    started
}

fn encode_block(out: &mut Vec<u8>, kind: u8, words: &[u64]) {
    let start = out.len();
    out.push(kind);
    out.extend_from_slice(&u32::try_from(words.len()).unwrap_or(u32::MAX).to_le_bytes());
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    let crc = crc32_ieee_of(&[&out[start..]]);
    out.extend_from_slice(&crc.to_le_bytes());
}

/// One file's contents.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DecodedFile {
    /// The IST day number the file is for.
    pub day: i64,
    /// When the process that wrote it started (UTC nanos).
    pub process_start_nanos: i64,
    /// `(capture sequence, dropped)`, in the order the drain judged them.
    pub verdicts: Vec<(u64, bool)>,
    pub holes: Vec<Hole>,
    /// The file ends inside a block, or a block fails its check: everything
    /// after it was not read.
    pub torn: bool,
    /// The last block is the one a clean shutdown writes.
    pub closed: bool,
}

/// Reads one file (unzipped). O(bytes).
///
/// # Errors
/// The header is not one of this format's.
pub fn decode(bytes: &[u8]) -> anyhow::Result<DecodedFile> {
    let (Some(magic), Some(day), Some(start)) =
        (bytes.get(..8), le_i64(bytes, 8), le_i64(bytes, 16))
    else {
        anyhow::bail!("shorter than a copy-decisions header");
    };
    anyhow::ensure!(
        magic == FILE_MAGIC && bytes.len() >= HEADER_BYTES,
        "not a copy-decisions file"
    );
    let mut out = DecodedFile {
        day,
        process_start_nanos: start,
        ..DecodedFile::default()
    };
    let mut rest = &bytes[HEADER_BYTES..];
    loop {
        // Reading from memory cannot fail.
        let block = next_block(&mut rest)?;
        out.closed = matches!(block, NextBlock::Block(KIND_CLOSED, _))
            || (out.closed && matches!(block, NextBlock::End));
        match block {
            NextBlock::End => return Ok(out),
            NextBlock::Block(KIND_VERDICTS, words) => out.verdicts.extend(
                words
                    .iter()
                    .map(|w| (w & !DROPPED_BIT, w & DROPPED_BIT != 0)),
            ),
            NextBlock::Block(KIND_HOLE, words) if words.len() == 3 => out.holes.push(Hole {
                low_seq: words[0],
                high_seq: words[1],
                words: words[2],
            }),
            NextBlock::Block(KIND_CLOSED, words) if words.is_empty() => {}
            NextBlock::Block(..) | NextBlock::Torn => {
                out.torn = true;
                out.closed = false;
                return Ok(out);
            }
        }
    }
}

fn le_i64(bytes: &[u8], at: usize) -> Option<i64> {
    let b = bytes.get(at..at.checked_add(8)?)?;
    Some(i64::from_le_bytes(b.try_into().ok()?))
}

/// What a reader finds next in a file.
enum NextBlock {
    /// Kind and words.
    Block(u8, Vec<u64>),
    /// The file ends here, between blocks.
    End,
    /// The file ends inside a block, or the block fails its check.
    Torn,
}

/// Reads until `buf` is full or the file ends; returns the bytes read.
fn fill(from: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut at = 0;
    while at < buf.len() {
        match from.read(&mut buf[at..]) {
            Ok(0) => break,
            Ok(n) => at += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(at)
}

/// Reads one block. O(words).
fn next_block(from: &mut impl Read) -> std::io::Result<NextBlock> {
    let mut head = [0_u8; BLOCK_HEAD_BYTES];
    match fill(from, &mut head)? {
        0 => return Ok(NextBlock::End),
        BLOCK_HEAD_BYTES => {}
        _ => return Ok(NextBlock::Torn),
    }
    let [kind, count @ ..] = head;
    let count = usize::try_from(u32::from_le_bytes(count)).unwrap_or(usize::MAX);
    if count > MAX_BLOCK_WORDS {
        return Ok(NextBlock::Torn);
    }
    let mut body = vec![0_u8; count * 8 + BLOCK_CRC_BYTES];
    if fill(from, &mut body)? != body.len() {
        return Ok(NextBlock::Torn);
    }
    let (words, crc) = body.split_at(count * 8);
    if crc32_ieee_of(&[&head[..], words]).to_le_bytes() != crc {
        return Ok(NextBlock::Torn);
    }
    let words = words
        .chunks_exact(8)
        .filter_map(|b| b.try_into().ok().map(u64::from_le_bytes))
        .collect();
    Ok(NextBlock::Block(kind, words))
}

/// The day's verdicts, joined from every process's file.
#[derive(Debug, Default)]
pub struct DayDecisions {
    /// `true` = kept at least once. A packet dropped by one process and kept
    /// by a later replay reached the tables.
    // APPROVED: keyed on a packet's capture sequence, which is unique, not on an instrument.
    kept: std::collections::HashMap<u64, bool, ahash::RandomState>,
    pub holes: Vec<Hole>,
    /// Files that end inside a block.
    pub torn_files: u64,
    pub files: u64,
}

/// What the files say about one packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyVerdict {
    /// The drain (or a replay) wrote this copy.
    Kept,
    /// Every process that judged it dropped it.
    Dropped,
    /// No file mentions it.
    Unknown,
}

impl DayDecisions {
    /// Joins one file. O(verdicts).
    pub fn add(&mut self, file: &DecodedFile) {
        for (seq, dropped) in &file.verdicts {
            let kept = self.kept.entry(*seq).or_insert(false);
            *kept |= !dropped;
        }
        self.holes.extend_from_slice(&file.holes);
        self.torn_files = self.torn_files.saturating_add(u64::from(file.torn));
        self.files = self.files.saturating_add(1);
    }

    /// The verdicts of `[low_seq, high_seq]` from the local files under `dir`
    /// (every process's, this one included), block by block, so memory holds
    /// only the span's. For the after-close depth pass, once per bucket.
    /// O(bytes of the days the span touches).
    ///
    /// # Errors
    /// The folder or a file could not be read.
    pub fn read_local(dir: &Path, low_seq: u64, high_seq: u64) -> std::io::Result<Self> {
        let mut out = Self::default();
        let days = ist_day_of_seq(low_seq)..=ist_day_of_seq(high_seq);
        for (day, path) in list_local_files(dir)? {
            if !days.clone().any(|d| day_text(d).as_deref() == Some(&*day)) {
                continue;
            }
            out.files = out.files.saturating_add(1);
            let mut reader = std::io::BufReader::new(std::fs::File::open(&path)?);
            let mut header = [0_u8; HEADER_BYTES];
            let mut torn =
                fill(&mut reader, &mut header)? != HEADER_BYTES || !header.starts_with(FILE_MAGIC);
            while !torn {
                match next_block(&mut reader)? {
                    NextBlock::End => break,
                    NextBlock::Torn => torn = true,
                    NextBlock::Block(KIND_VERDICTS, words) => {
                        for w in words {
                            let seq = w & !DROPPED_BIT;
                            if (low_seq..=high_seq).contains(&seq) {
                                *out.kept.entry(seq).or_insert(false) |= w & DROPPED_BIT == 0;
                            }
                        }
                    }
                    NextBlock::Block(KIND_HOLE, words) if words.len() == 3 => {
                        let hole = Hole {
                            low_seq: words[0],
                            high_seq: words[1],
                            words: words[2],
                        };
                        if hole.high_seq >= low_seq && hole.low_seq <= high_seq {
                            out.holes.push(hole);
                        }
                    }
                    NextBlock::Block(KIND_CLOSED, words) if words.is_empty() => {}
                    NextBlock::Block(..) => torn = true,
                }
            }
            out.torn_files = out.torn_files.saturating_add(u64::from(torn));
        }
        Ok(out)
    }

    /// Verdicts held (distinct packets).
    #[must_use]
    pub fn len(&self) -> usize {
        self.kept.len()
    }

    /// No verdict at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.kept.is_empty()
    }

    /// The sequences of the packets kept at least once, in no order. The
    /// raw rebuild check expects each in the recording. O(verdicts).
    // TEST-EXEMPT: driven by the raw rebuild check's missing-segment test (app crate).
    pub fn kept_seqs(&self) -> impl Iterator<Item = u64> + '_ {
        self.kept.iter().filter(|(_, kept)| **kept).map(|(s, _)| *s)
    }

    /// The verdict on one packet. O(1) average.
    #[must_use]
    pub fn verdict(&self, seq: u64) -> CopyVerdict {
        match self.kept.get(&seq) {
            Some(true) => CopyVerdict::Kept,
            Some(false) => CopyVerdict::Dropped,
            None => CopyVerdict::Unknown,
        }
    }
}

/// The local files under `dir`, as `(IST day text, path)`, sorted. Names that
/// are not this format's are ignored. O(files), cold.
///
/// # Errors
/// The folder exists and cannot be listed.
// TEST-EXEMPT: every read-back in copy_decisions_tests.rs goes through it.
pub fn list_local_files(dir: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let days = match std::fs::read_dir(dir) {
        Ok(days) => days,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(err) => return Err(err),
    };
    for day in days {
        let day = day?;
        let name = day.file_name();
        let Some(day_name) = name
            .to_str()
            .filter(|n| n.len() == 10 && chrono::NaiveDate::parse_from_str(n, "%Y-%m-%d").is_ok())
        else {
            continue;
        };
        for file in std::fs::read_dir(day.path())? {
            let file = file?;
            if file.file_name().to_str().is_some_and(|n| {
                n.starts_with(COPY_DECISIONS_FILE_PREFIX) && n.ends_with(COPY_DECISIONS_FILE_SUFFIX)
            }) {
                out.push((day_name.to_owned(), file.path()));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// The cold-bucket key of a local file: beside the day's raw frames, under a
/// name the raw segment lister ignores. `None` for a path with no file name.
#[must_use]
pub fn cold_key(day: &str, path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    Some(format!(
        "{}/{day}/{name}.gz",
        crate::raw_frame_upload::RAW_FRAME_S3_PREFIX
    ))
}

/// Whether a bucket key is a copy-decisions file (a content-addressed second
/// copy included: both are read and joined). Pure.
#[must_use]
// TEST-EXEMPT: asserted in copy_decisions_tests.rs.
pub fn is_decisions_key(key: &str) -> bool {
    key.rsplit('/').next().is_some_and(|n| {
        n.starts_with(COPY_DECISIONS_FILE_PREFIX)
            && n.contains(COPY_DECISIONS_FILE_SUFFIX)
            && n.ends_with(".gz")
    })
}

/// Whether this process wrote (and may still append to) a local file.
#[must_use]
// TEST-EXEMPT: asserted in copy_decisions_tests.rs.
pub fn is_this_process(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n.strip_prefix(COPY_DECISIONS_FILE_PREFIX)
            .is_some_and(|r| r.starts_with(&process_stamp_nanos().to_string()))
    })
}

#[cfg(test)]
// TEST-EXEMPT: Wave 42 test helper exercised by test_wave42_candle_sink_view_unsafe_episodes_and_copy_decisions_holes
pub(crate) fn write_hole_and_verdict_for_test(dir: &Path, words: &[u64], hole: Option<Hole>) {
    let mut files = DecisionFiles::new(dir.to_path_buf(), "wave42");
    files.write(words, hole);
}

#[cfg(test)]
#[path = "copy_decisions_tests.rs"]
mod tests;
