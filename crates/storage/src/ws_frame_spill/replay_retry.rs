//! Boot-replay read retry and staging bookkeeping (plan item K2, 2026-10-26),
//! kept out of `ws_frame_spill.rs` so the parent stays under its size pin.
//!
//! A segment whose open or read hits an I/O error is kept for the next pass
//! (up to [`WAL_REPLAY_IO_RETRY_CAP`] attempts in one process) instead of
//! being staged and archived unread; a failed staging step is coded and
//! counted. Every function here runs on the boot or catch-up replay, never on
//! the frame path.

use super::*;

/// Counter: segments a replay pass could not open or read (an I/O error) and
/// KEPT for the next pass instead of archiving them unread (K2, 2026-10-26).
/// Local `/metrics` only; the give-up after [`WAL_REPLAY_IO_RETRY_CAP`] is
/// still counted on `tv_wal_replay_corrupted_segments_total`, which pages.
pub const WAL_REPLAY_READ_RETRIED_COUNTER: &str = "tv_wal_replay_segment_read_retried_total";

/// Replay passes that may fail to read a segment (open or read I/O error)
/// before it is given up on and archived unread, as before K2.
///
/// B1 review (2026-11-13): the count is now kept ACROSS processes in a small
/// book beside the WAL ([`READ_FAILURE_BOOK_FILE`]). Before, it lived only in
/// memory, and a boot reads a failing segment at most twice (the boot pass,
/// then the first catch-up round, after which the drain stops on it), so the
/// cap could never be reached: a segment that stays unreadable was never
/// given up on, never counted on the paged corrupted counter, and cut every
/// later catch-up drain to one round. Now the third failed read, on whichever
/// boot it falls, gives it up. B1 review 4: the book gains at most one per
/// process, so that read means the third separate boot (two passes in one
/// boot count once); three failed passes in one process still give it up.
/// Honest limit: a book that cannot be read or written falls back to the
/// in-memory count (more retries, never fewer).
pub const WAL_REPLAY_IO_RETRY_CAP: u32 = 3;

/// The file, in the WAL folder, that carries each failing segment's read
/// attempts across restarts (B1 review). One line per segment,
/// `<attempts> <file name>`; written atomically (temporary file, rename),
/// only on a failed read, at the give-up and when a counted segment is read
/// again. Not a `*.wal`, so no listing of segments ever sees it.
pub const READ_FAILURE_BOOK_FILE: &str = "replay_read_failures.tvrf";

/// Counter: replay passes refused because the live WAL folder or `replaying/`
/// could not be listed (K2, 2026-10-26). Local `/metrics` only.
pub const WAL_REPLAY_LISTING_REFUSED_COUNTER: &str = "tv_wal_replay_listing_refused_total";

/// Counter: WAL staging steps (`create_dir_all` of `replaying/`, or one
/// segment's rename into it) that failed (K2, 2026-10-26). A failed stage
/// leaves the segment a `*.wal` that the next pass re-reads, so it is not a
/// loss; it is counted so a stuck staging folder is visible. Local only.
pub const WAL_REPLAY_STAGE_FAILED_COUNTER: &str = "tv_wal_replay_stage_failed_total";

/// Most segments [`SEGMENT_READ_FAILURES`] tracks at once. Past it a new
/// failing segment is KEPT and retried, untracked (B1 review 5; before, it
/// was given up on at once), so the list cannot grow without bound.
const SEGMENT_READ_FAILURES_MAX: usize = 1_024;

/// In-memory + cached on-disk read-failure book state (Wave-30 F11).
///
/// Replaces the previous linear `Vec<(OsString, u32, u32)>` and per-segment
/// disk reads/rewrites with O(1) `HashMap` lookups and a cached on-disk book
/// flushed once per replay pass via [`flush_segment_read_failure_book`].
#[derive(Default)]
struct ReadFailureState {
    /// Segment file name -> `(passes_in_this_process, boots_counted_in_book)`.
    tracked: std::collections::HashMap<std::ffi::OsString, (u32, u32)>,
    /// Path of the currently cached book, if loaded.
    book_path: Option<PathBuf>,
    /// Cached contents of `book_path`: segment file name -> `(generation, boot_count)`.
    book_entries: std::collections::HashMap<std::ffi::OsString, (u64, u32)>,
    /// FIFO insertion order `(generation, segment_name)` so capacity eviction
    /// drops the oldest stale entry instead of blocking new failing segments.
    book_order: std::collections::VecDeque<(u64, std::ffi::OsString)>,
    /// Monotonic generation counter guarding `book_order` against tombstones.
    book_next_gen: u64,
    /// `true` when `book_entries` has unpersisted edits for `book_path`.
    book_dirty: bool,
}

impl ReadFailureState {
    /// Loads `book` from disk into cache in file FIFO order.
    fn load_book(&mut self, book: &Path) {
        self.book_entries.clear();
        self.book_order.clear();
        // O(1) EXEMPT: begin: boot replay error path, bounded by SEGMENT_READ_FAILURES_MAX
        for (name, boots) in read_failure_book(book) {
            self.upsert_book_entry(&name, boots);
        }
        // O(1) EXEMPT: end
        self.book_path = Some(book.to_path_buf());
        self.book_dirty = false;
    }

    /// Ensures `book` is loaded in cache. If a different book was cached and
    /// dirty (e.g. concurrent tests in separate temp dirs), flushes the old
    /// book first so no durability update is lost.
    fn ensure_book_loaded(&mut self, book: &Path) {
        if self.book_path.as_deref() == Some(book) {
            return;
        }
        self.flush_book_if_dirty();
        self.load_book(book);
    }

    /// Inserts or updates `name` -> `boots` in `book_entries`, evicting the
    /// oldest FIFO entry when already at [`SEGMENT_READ_FAILURES_MAX`].
    /// Returns `true` only when `book_entries` actually changed.
    fn upsert_book_entry(&mut self, name: &std::ffi::OsStr, boots: u32) -> bool {
        if let Some((_, existing_boots)) = self.book_entries.get_mut(name) {
            if *existing_boots == boots {
                return false;
            }
            *existing_boots = boots;
            return true;
        }
        // O(1) EXEMPT: begin: amortized FIFO eviction, bounded by SEGMENT_READ_FAILURES_MAX
        while self.book_entries.len() >= SEGMENT_READ_FAILURES_MAX {
            let Some((queued_gen, oldest)) = self.book_order.pop_front() else {
                if let Some(evict) = self.book_entries.keys().next().cloned() {
                    self.book_entries.remove(&evict);
                } else {
                    break;
                }
                continue;
            };
            if self
                .book_entries
                .get(&oldest)
                .is_some_and(|(cur_gen, _)| *cur_gen == queued_gen)
            {
                self.book_entries.remove(&oldest);
            }
        }
        // O(1) EXEMPT: end
        self.book_next_gen = self.book_next_gen.wrapping_add(1);
        let entry_gen = self.book_next_gen;
        let owned = name.to_os_string();
        self.book_order.push_back((entry_gen, owned.clone())); // APPROVED: boot replay error path, bounded book
        self.book_entries.insert(owned, (entry_gen, boots)); // APPROVED: boot replay error path, bounded book
        true
    }

    /// Removes `name` from `book_entries`, compacting stale `book_order`
    /// tombstones lazily. Returns `true` only when `name` was present.
    fn remove_book_entry(&mut self, name: &std::ffi::OsStr) -> bool {
        if self.book_entries.remove(name).is_none() {
            return false;
        }
        if self.book_order.len() > SEGMENT_READ_FAILURES_MAX.saturating_mul(2) {
            // O(1) EXEMPT: begin: amortized compaction, bounded by 2 * SEGMENT_READ_FAILURES_MAX
            self.book_order.retain(|(queued_gen, k)| {
                self.book_entries
                    .get(k)
                    .is_some_and(|(cur_gen, _)| *cur_gen == *queued_gen)
            });
            // O(1) EXEMPT: end
        }
        true
    }

    fn flush_book_if_dirty(&mut self) {
        if !self.book_dirty {
            return;
        }
        let persisted = match self.book_path.as_deref() {
            Some(book) => write_read_failure_book(book, &self.book_entries, &self.book_order),
            None => true,
        };
        if persisted {
            self.book_dirty = false;
        }
    }

    fn is_non_empty(&self) -> bool {
        !self.tracked.is_empty() || !self.book_entries.is_empty() || self.book_dirty
    }
}

/// Process-wide read-failure state, guarded by a mutex and paired with a
/// pass-local [`ReadFailurePass`] loaded once per `wal_dir` so healthy boot
/// replay pays zero per-segment locks and zero per-segment disk opens while
/// switching directories always loads that directory's own book.
static SEGMENT_READ_FAILURES: std::sync::LazyLock<std::sync::Mutex<ReadFailureState>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(ReadFailureState::default()));

/// `true` while `ReadFailureState::book_dirty` has unpersisted book edits.
static BOOK_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn sync_book_dirty(state: &ReadFailureState) {
    BOOK_DIRTY.store(state.book_dirty, std::sync::atomic::Ordering::Release);
}

/// Pass-local read-failure handle created once at the start of
/// `replay_all_with_report_guarded(wal_dir)`.
pub(super) struct ReadFailurePass {
    has_entries: bool,
}

impl ReadFailurePass {
    /// Loads `wal_dir`'s read-failure book once for this replay pass.
    pub(super) fn begin(wal_dir: &Path) -> Self {
        let book = wal_dir.join(READ_FAILURE_BOOK_FILE);
        let has_entries = SEGMENT_READ_FAILURES
            .lock()
            .map(|mut state| {
                state.flush_book_if_dirty();
                state.load_book(&book);
                sync_book_dirty(&state);
                state.is_non_empty()
            })
            .unwrap_or(true);
        Self { has_entries }
    }

    /// Forgets `path` if this pass's book or tracked state had entries;
    /// zero locks and zero disk I/O per healthy segment on a clean WAL dir.
    pub(super) fn forget(&self, path: &Path) {
        if self.has_entries {
            forget_segment_read_failures(path);
        }
    }

    /// Flushes any dirty read-failure book edits once at the end of the pass.
    pub(super) fn finish(self) {
        flush_segment_read_failure_book();
    }
}

/// Records one failed read of `path` and returns its attempts so far: the
/// larger of the failed passes in this process and the boots that failed to
/// read it ([`READ_FAILURE_BOOK_FILE`], B1 review). The book gains at most
/// ONE per process (B1 review 4): a boot reads a failing segment twice in
/// seconds (the boot pass, then the first catch-up round), so counting each
/// pass let one short I/O blip use two of the three attempts and give the
/// whole backlog up on the next boot's first blip. So the cap means three
/// separate boots (or, as before K2's book, three passes in one process).
/// At the cap the segment leaves the book (it is given up on and archived).
///
/// Returns [`WAL_REPLAY_IO_RETRY_CAP`] (give up) when the lock is poisoned.
/// B1 review 5: when the map is FULL a new failing segment is KEPT (returns
/// 1), no longer given up. Wave-30 F11: O(1) `HashMap` lookup/update +
/// cached book flushed once at the end of the replay pass (eliminating the
/// previous O(N²) disk book re-reads and rewrites).
pub(super) fn note_segment_read_failure(path: &Path) -> u32 {
    let Ok(mut state) = SEGMENT_READ_FAILURES.lock() else {
        return WAL_REPLAY_IO_RETRY_CAP;
    };
    let attempts = note_segment_read_failure_in(&mut state, path);
    sync_book_dirty(&state);
    attempts
}

/// [`note_segment_read_failure`] on an explicit state (the static one in
/// production), so a test can fill a map without touching the shared one.
fn note_segment_read_failure_in(state: &mut ReadFailureState, path: &Path) -> u32 {
    let Some(name) = path.file_name() else {
        return WAL_REPLAY_IO_RETRY_CAP;
    };
    let is_tracked = state.tracked.contains_key(name);
    if !is_tracked && state.tracked.len() >= SEGMENT_READ_FAILURES_MAX {
        // B1 review 5: keep it (see the doc above), never give it up here.
        return 1;
    }
    if let Some(book) = read_failure_book_path(path) {
        state.ensure_book_loaded(&book);
    }
    let in_book = state
        .book_entries
        .get(name)
        .map(|(_, boots)| *boots)
        .unwrap_or(0);
    let (attempts, book_changes, boots_for_book) =
        if let Some((passes, boots)) = state.tracked.get_mut(name) {
            // Already counted in the book by this process: only the pass
            // count moves.
            *passes = passes.saturating_add(1);
            let attempts = (*passes).max(*boots);
            (attempts, attempts >= WAL_REPLAY_IO_RETRY_CAP, *boots)
        } else {
            let boots = in_book.saturating_add(1);
            state.tracked.insert(name.to_os_string(), (1, boots)); // APPROVED: boot replay error path, bounded map
            (boots, true, boots)
        };
    if book_changes {
        let modified = if attempts < WAL_REPLAY_IO_RETRY_CAP {
            state.upsert_book_entry(name, boots_for_book)
        } else {
            state.remove_book_entry(name)
        };
        if modified {
            state.book_dirty = true;
        }
    }
    if attempts >= WAL_REPLAY_IO_RETRY_CAP {
        // Given up on and archived: its slot is freed, so given-up segments
        // never fill the map (B1 review 5).
        state.tracked.remove(name);
    }
    attempts
}

/// Drops `path`'s failure count after it was read: from this process's map
/// and from the cached book for `path`'s WAL directory. Never shortcuts via a
/// path-blind global flag, so switching WAL directories always checks
/// `path.parent()`'s own book accurately.
pub(super) fn forget_segment_read_failures(path: &Path) {
    let Some(name) = path.file_name() else {
        return;
    };
    if let Ok(mut state) = SEGMENT_READ_FAILURES.lock() {
        state.tracked.remove(name);
        if let Some(book) = read_failure_book_path(path) {
            state.ensure_book_loaded(&book);
            if state.remove_book_entry(name) {
                state.book_dirty = true;
            }
        }
        sync_book_dirty(&state);
    }
}

/// Flushes any dirty read-failure book edits once at the end of a replay pass
/// (Wave-30 F11). Lock-free no-op when no segment failed or recovered during
/// the pass.
pub(super) fn flush_segment_read_failure_book() {
    if !BOOK_DIRTY.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    if let Ok(mut state) = SEGMENT_READ_FAILURES.lock() {
        state.flush_book_if_dirty();
        sync_book_dirty(&state);
    }
}

/// The book for a segment read from the WAL folder or its `replaying/`
/// subfolder: always the WAL folder's. `None` for a path with no parent.
fn read_failure_book_path(segment: &Path) -> Option<PathBuf> {
    let parent = segment.parent()?;
    let wal_dir = if parent.file_name().is_some_and(|n| n == REPLAYING_SUBDIR) {
        parent.parent()?
    } else {
        parent
    };
    Some(wal_dir.join(READ_FAILURE_BOOK_FILE))
}

/// The book's entries in FIFO file order; empty when missing or unreadable (a
/// line it cannot parse is skipped). O(book bytes), cold.
fn read_failure_book(book: &Path) -> Vec<(std::ffi::OsString, u32)> {
    let Ok(text) = std::fs::read_to_string(book) else {
        return Vec::new();
    };
    // O(1) EXEMPT: begin: boot replay error path, at most SEGMENT_READ_FAILURES_MAX lines
    text.lines()
        .filter_map(|line| {
            let (count, name) = line.split_once(' ')?;
            let count = count.parse::<u32>().ok()?;
            (!name.is_empty()).then(|| (std::ffi::OsString::from(name), count))
        })
        .take(SEGMENT_READ_FAILURES_MAX)
        .collect()
    // O(1) EXEMPT: end
}

/// Writes the book (temporary file, then rename) in FIFO order, or removes it
/// when nothing is left; keeps at most [`SEGMENT_READ_FAILURES_MAX`] entries.
/// A failed write is logged and otherwise ignored: the in-memory count still
/// holds for this process, so a lost book only means more retries. Cold.
fn write_read_failure_book(
    book: &Path,
    entries: &std::collections::HashMap<std::ffi::OsString, (u64, u32)>,
    order: &std::collections::VecDeque<(u64, std::ffi::OsString)>,
) -> bool {
    if entries.is_empty() {
        match std::fs::remove_file(book) {
            Ok(()) => return true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
            Err(err) => {
                debug!(book = ?book, error = %err, "WAL replay read-failure book: remove failed");
                return false;
            }
        }
    }
    let count = entries.len().min(SEGMENT_READ_FAILURES_MAX);
    let mut text = String::with_capacity(count * 48); // APPROVED: boot replay error path, bounded book
    let mut written_count = 0usize;
    // O(1) EXEMPT: begin: bounded by SEGMENT_READ_FAILURES_MAX, once per failing replay pass
    for (queued_gen, name) in order {
        if written_count >= SEGMENT_READ_FAILURES_MAX {
            break;
        }
        if let Some((cur_gen, attempts)) = entries.get(name)
            && *cur_gen == *queued_gen
        {
            text.push_str(&attempts.to_string()); // APPROVED: boot replay error path
            text.push(' ');
            text.push_str(&name.to_string_lossy());
            text.push('\n');
            written_count += 1;
        }
    }
    // O(1) EXEMPT: end
    let tmp = book.with_extension("tvrf.tmp");
    let written = crate::wal_applied_watermark::write_fresh(&tmp, text.as_bytes())
        .and_then(|()| std::fs::rename(&tmp, book))
        .and_then(|()| {
            if let Some(parent) = book.parent()
                && !parent.as_os_str().is_empty()
            {
                crate::seal_spill::sync_directory(parent)?;
            }
            Ok(())
        });
    if let Err(err) = written {
        warn!(
            code = ErrorCode::WsSpill04SegmentUnreadable.code_str(),
            book = ?book,
            error = %err,
            "WAL replay read-failure book could not be written; a failing segment's \
             attempts are counted in this process only (more retries, never fewer)"
        );
        return false;
    }
    true
}

/// Counts and logs one failed staging step of a replay pass (K2). The segment
/// stays a `*.wal`, so the next pass re-reads it: degraded, not lost.
pub(super) fn note_stage_failure(source: &'static str, path: &Path, err: &std::io::Error) {
    metrics::counter!(WAL_REPLAY_STAGE_FAILED_COUNTER, "step" => source).increment(1);
    // APPROVED: warn, not error — nothing is lost: the segment stays a `*.wal` and the next pass re-reads it; counted on WAL_REPLAY_STAGE_FAILED_COUNTER
    warn!(
        code = ErrorCode::HotPath01SyncFsFailed.code_str(),
        source,
        path = ?path,
        error = %err,
        "WAL replay staging step failed: the segment stays a *.wal in the live folder \
         and is read again by the next pass"
    );
}

/// Counts and logs one replay pass refused because a segment folder could not
/// be listed (K2). Nothing is staged or archived; every segment stays where it
/// is for the next pass.
// TEST-EXEMPT: covered by test_regression_k2_unlistable_replaying_folder_refuses_the_pass (asserts the counter moves).
pub(super) fn note_listing_refused(wal_dir: &Path, err: &std::io::Error) {
    metrics::counter!(WAL_REPLAY_LISTING_REFUSED_COUNTER).increment(1);
    error!(
        code = ErrorCode::WsSpill04SegmentUnreadable.code_str(),
        wal_dir = ?wal_dir,
        error = %err,
        "WAL replay REFUSED: a segment folder could not be listed, so this pass \
         cannot know which segments it would leave behind. Nothing is staged or \
         archived; every segment stays where it is for the next pass"
    );
}

/// Test-only: forgets `name`'s in-memory count and clears the book cache, as a
/// restart does, leaving the on-disk book untouched. Kept below every
/// production fn: the loss-counter guard reads a column-0 `#[cfg(test)]` as
/// the start of test code, so one above the counter emits hid them from it.
#[cfg(test)]
pub(super) fn forget_in_memory_for_test(name: &str) {
    if let Ok(mut state) = SEGMENT_READ_FAILURES.lock() {
        state.flush_book_if_dirty();
        state.tracked.remove(std::ffi::OsStr::new(name));
        state.book_path = None;
        state.book_entries.clear();
        state.book_order.clear();
        state.book_dirty = false;
        sync_book_dirty(&state);
    }
}

#[cfg(test)]
mod b1_review5_tests {
    use super::*;

    fn temp_wal_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tv-b1r5-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    /// Regression, B1 review 5: with more failing segments than the map
    /// holds (a volume-wide read error during one pass), none is given up on
    /// its FIRST failure. Before, every segment past the 1,024th returned the
    /// cap at once and was archived unread and paged as corrupted, although
    /// the error cleared by the next boot.
    ///
    /// Bite: make the full-map arm return `WAL_REPLAY_IO_RETRY_CAP` and the
    /// first assert fails at segment 1,025.
    #[test]
    fn test_regression_a_full_list_keeps_a_new_failing_segment() {
        let dir = temp_wal_dir("full");
        let mut state = ReadFailureState::default();
        for i in 0..(SEGMENT_READ_FAILURES_MAX + 8) {
            let path = dir.join(format!("ws-frames-{i:020}.wal"));
            let attempts = note_segment_read_failure_in(&mut state, &path);
            assert!(
                attempts < WAL_REPLAY_IO_RETRY_CAP,
                "segment {i} given up on its first failed read"
            );
        }
        assert_eq!(
            state.tracked.len(),
            SEGMENT_READ_FAILURES_MAX,
            "the map stays bounded"
        );
        // Wave-30 F11: book is batched dirty in memory until flushed once.
        assert!(state.book_dirty);
        assert!(!dir.join(READ_FAILURE_BOOK_FILE).exists());
        state.flush_book_if_dirty();
        assert!(!state.book_dirty);
        assert!(dir.join(READ_FAILURE_BOOK_FILE).exists());
        let loaded = read_failure_book(&dir.join(READ_FAILURE_BOOK_FILE));
        assert_eq!(loaded.len(), SEGMENT_READ_FAILURES_MAX);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B1 review 5: a segment given up on (at the cap) frees its slot, so
    /// given-up segments cannot fill the map over a long process.
    #[test]
    fn test_a_given_up_segment_frees_its_slot() {
        let dir = temp_wal_dir("slot");
        let mut state = ReadFailureState::default();
        let path = dir.join("ws-frames-00000000000000000001.wal");
        let mut last = 0;
        for _ in 0..WAL_REPLAY_IO_RETRY_CAP {
            last = note_segment_read_failure_in(&mut state, &path);
        }
        assert_eq!(last, WAL_REPLAY_IO_RETRY_CAP, "three passes give it up");
        assert!(state.tracked.is_empty(), "its slot is freed");
        state.flush_book_if_dirty();
        assert!(!dir.join(READ_FAILURE_BOOK_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wave-30 hostile review fix: 1,024 stale entries in the on-disk book must
    /// be evicted in FIFO order so newly failing segments persist their
    /// cross-boot retry counts and reach the cap across restarts.
    #[test]
    fn test_wave30_book_fifo_evicts_oldest_stale_entries_and_tracks_dirty_precisely() {
        let dir = temp_wal_dir("book-fifo");
        let book = dir.join(READ_FAILURE_BOOK_FILE);
        let mut stale = String::new();
        for i in 0..SEGMENT_READ_FAILURES_MAX {
            stale.push_str(&format!("1 stale-{i:04}.wal\n"));
        }
        std::fs::write(&book, &stale).expect("write 1024 stale entries");

        // Boot 1 after stale book: two new failing segments evict stale-0000 and stale-0001.
        let mut state = ReadFailureState::default();
        let new_a = dir.join("new-a.wal");
        let new_b = dir.join("new-b.wal");
        assert_eq!(note_segment_read_failure_in(&mut state, &new_a), 1);
        assert_eq!(note_segment_read_failure_in(&mut state, &new_b), 1);
        assert!(state.book_dirty);
        assert_eq!(state.book_entries.len(), SEGMENT_READ_FAILURES_MAX);
        assert!(
            !state
                .book_entries
                .contains_key(std::ffi::OsStr::new("stale-0000.wal"))
        );
        assert!(
            !state
                .book_entries
                .contains_key(std::ffi::OsStr::new("stale-0001.wal"))
        );
        assert!(
            state
                .book_entries
                .contains_key(std::ffi::OsStr::new("stale-0002.wal"))
        );
        state.flush_book_if_dirty();
        assert!(!state.book_dirty);

        // Removing an absent segment must NOT mark book_dirty.
        assert!(!state.remove_book_entry(std::ffi::OsStr::new("never-failed.wal")));
        assert!(!state.book_dirty);

        // Verify FIFO order persisted on disk: stale-0002 first, new-a and new-b at tail.
        let persisted = read_failure_book(&book);
        assert_eq!(persisted.len(), SEGMENT_READ_FAILURES_MAX);
        assert_eq!(
            persisted[0],
            (std::ffi::OsString::from("stale-0002.wal"), 1)
        );
        assert_eq!(
            persisted[SEGMENT_READ_FAILURES_MAX - 2],
            (std::ffi::OsString::from("new-a.wal"), 1)
        );
        assert_eq!(
            persisted[SEGMENT_READ_FAILURES_MAX - 1],
            (std::ffi::OsString::from("new-b.wal"), 1)
        );

        // Simulated boot 2 & boot 3: new-a progresses 1 -> 2 -> 3 (cap).
        let mut boot2 = ReadFailureState::default();
        assert_eq!(note_segment_read_failure_in(&mut boot2, &new_a), 2);
        boot2.flush_book_if_dirty();

        let mut boot3 = ReadFailureState::default();
        assert_eq!(
            note_segment_read_failure_in(&mut boot3, &new_a),
            WAL_REPLAY_IO_RETRY_CAP
        );
        assert!(boot3.book_dirty);
        boot3.flush_book_if_dirty();
        let after_cap = read_failure_book(&book);
        assert!(
            !after_cap.iter().any(|(n, _)| n == "new-a.wal"),
            "given-up new-a must leave the book"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wave-30 hostile review fix: standalone `forget_segment_read_failures`
    /// must check `path.parent()`'s own book even right after a clean pass in
    /// another WAL directory.
    #[test]
    fn test_wave30_standalone_forget_across_wal_dirs_cleans_second_dir_book() {
        let dir_a = temp_wal_dir("dir-a-clean");
        let dir_b = temp_wal_dir("dir-b-book");
        let seg_a = dir_a.join("ws-frames-00000000000000000001.wal");
        let seg_b = dir_b.join("ws-frames-00000000000000000002.wal");
        let book_b = dir_b.join(READ_FAILURE_BOOK_FILE);
        std::fs::write(&book_b, "2 ws-frames-00000000000000000002.wal\n").expect("write book B");

        // Clean pass on dir_a populates cache with empty dir_a book.
        let pass_a = ReadFailurePass::begin(&dir_a);
        pass_a.forget(&seg_a);
        pass_a.finish();

        // Standalone forget on dir_b must load dir_b's book and clean it.
        forget_segment_read_failures(&seg_b);
        flush_segment_read_failure_book();
        assert!(
            !book_b.exists(),
            "dir_b's replay_read_failures.tvrf must be cleaned after dir_a's clean pass"
        );

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn test_wave42_chaos_m2_book_dirty_stays_true_on_write_failure() {
        let dir = temp_wal_dir("chaos-m2-dirty");
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"x").expect("write blocker");
        let unwritable_book = blocker.join(READ_FAILURE_BOOK_FILE);

        let mut state = ReadFailureState {
            book_path: Some(unwritable_book),
            ..Default::default()
        };
        assert!(state.upsert_book_entry(std::ffi::OsStr::new("seg-a.wal"), 1));
        state.book_dirty = true;
        state.flush_book_if_dirty();
        assert!(
            state.book_dirty,
            "Chaos M2: book_dirty must stay true when write_read_failure_book fails"
        );

        let writable_book = dir.join(READ_FAILURE_BOOK_FILE);
        state.book_path = Some(writable_book.clone());
        state.flush_book_if_dirty();
        assert!(
            !state.book_dirty,
            "book_dirty clears only after write_read_failure_book succeeds"
        );
        assert_eq!(
            read_failure_book(&writable_book),
            vec![(std::ffi::OsString::from("seg-a.wal"), 1)]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
