//! The strategies' books on disk, so a restart in the middle of the day keeps
//! which strategy owns which position, each one's score, and every stop that
//! already fired.
//!
//! One small file, [`STRATEGY_BOOKS_STATE_PATH`]: one JSON line, then its
//! CRC-32 in hex. Written whole to a temp file, synced, renamed and the folder
//! synced, by its own thread (`tv-strategy-books`): the chain thread only
//! hands over the newest copy and never waits for the disk. A copy that cannot
//! be written is tried again every second, and until one lands no strategy
//! opens a new trade ([`BooksWriter::failing`]); closing is never stopped. A
//! write that neither lands nor fails within [`SAVE_STUCK_AFTER_SECS`] counts as
//! failed.
//!
//! A file for another day is ignored (paper positions do not carry over). A
//! file that cannot be read stops every new entry for the day: the positions
//! and the losses in it are unknown, and unknown never reads as zero.
//!
//! Cold: one write per booked paper order, never per tick.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tickvault_common::error_code::ErrorCode;
use tracing::{error, info};

use crate::day_repair::state::crc32_ieee;

/// Where the books are kept.
pub const STRATEGY_BOOKS_STATE_PATH: &str = "data/state/strategy-books.state";
const BOOKS_SCHEMA: u32 = 1;
/// A real file is a few KiB; anything past this is not ours.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// How long the writer waits before it tries a failed write again.
const WRITE_RETRY_SECS: u64 = 1;
/// How long a copy may stay unsaved before entries stop: a disk that hangs
/// returns no error.
const SAVE_STUCK_AFTER_SECS: u64 = 5;

/// Everything kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedBooks {
    /// IST day number (IST seconds / 86,400).
    pub day: i64,
    pub strategies: Vec<SavedStrategy>,
    pub holdings: Vec<SavedHolding>,
}

/// One strategy's day so far.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedStrategy {
    pub name: String,
    pub version: u32,
    pub realised_paise: i64,
    pub fills: u64,
    pub entries_refused: u64,
    /// The stop that fired today (`StopCause::as_str`), if any.
    pub stop: Option<String>,
}

/// One open position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedHolding {
    pub security_id: u64,
    pub segment: u8,
    /// The owning strategy's name; `None` when nobody knows whose it is.
    pub owner: Option<String>,
    /// Signed shares.
    pub shares: i64,
    /// What the open shares cost, signed like `shares`, paise.
    pub cost_paise: i64,
    pub lot_size: u32,
    /// The last 1 s close seen, paise (0 = none).
    pub mark_paise: i64,
}

/// What the file held at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadedBooks {
    /// No file: nothing was saved.
    Absent,
    /// A file for another day.
    OtherDay,
    Today(SavedBooks),
    /// Damaged, foreign or unreadable.
    Unreadable(String),
}

/// The file's text for `books`. O(positions held).
///
/// # Errors
/// The value could not be written as JSON.
pub fn encode_books(books: &SavedBooks) -> Result<String, String> {
    let line = serde_json::to_string(&(BOOKS_SCHEMA, books)).map_err(|e| e.to_string())?;
    let crc = crc32_ieee(line.as_bytes());
    Ok(format!("{line}\n{crc:08x}\n"))
}

/// Reads [`encode_books`]'s text back. O(text).
///
/// # Errors
/// A missing or wrong checksum, another schema, or text that is not ours.
pub fn decode_books(text: &str) -> Result<SavedBooks, String> {
    let body = text.strip_suffix('\n').ok_or("no final newline")?;
    let (line, crc) = body.split_once('\n').ok_or("no checksum line")?;
    if crc != format!("{:08x}", crc32_ieee(line.as_bytes())) {
        return Err("checksum differs".to_owned());
    }
    let (schema, books): (u32, SavedBooks) =
        serde_json::from_str(line).map_err(|e| e.to_string())?;
    if schema != BOOKS_SCHEMA {
        return Err(format!("schema {schema}, expected {BOOKS_SCHEMA}"));
    }
    Ok(books)
}

/// Reads the file for IST day `day`. One small read, at boot only.
#[must_use]
pub fn load_books(path: &Path, day: i64) -> LoadedBooks {
    match std::fs::metadata(path) {
        Ok(m) if m.len() > MAX_FILE_BYTES => {
            return LoadedBooks::Unreadable(format!("{} bytes", m.len()));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LoadedBooks::Absent,
        Err(e) => return LoadedBooks::Unreadable(e.to_string()),
    }
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => return LoadedBooks::Unreadable(e.to_string()),
    };
    match decode_books(&text) {
        Ok(b) if b.day == day => LoadedBooks::Today(b),
        Ok(_) => LoadedBooks::OtherDay,
        Err(e) => LoadedBooks::Unreadable(e),
    }
}

/// Replaces the file with `books`: temp file, sync, rename, folder sync.
///
/// # Errors
/// Any step failed; the previous file is then still whole.
pub fn store_books(path: &Path, books: &SavedBooks) -> std::io::Result<()> {
    let text = encode_books(books).map_err(std::io::Error::other)?;
    let folder = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(folder)?;
    let tmp = path.with_extension("state.tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(folder)?.sync_all()
}

#[derive(Debug, Default)]
struct Slot {
    /// The newest copy, and when the first change in it was handed over (as
    /// [`Shared::unsaved_since`]).
    latest: Option<(SavedBooks, u64)>,
    closed: bool,
}

#[derive(Debug)]
struct Shared {
    slot: Mutex<Slot>,
    wake: Condvar,
    failing: AtomicBool,
    started: Instant,
    /// When the oldest change not on disk yet was handed over: milliseconds
    /// since `started`, plus one. 0 = everything is saved. Written under
    /// `slot`.
    unsaved_since: AtomicU64,
    stuck_logged: AtomicBool,
}

impl Shared {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis())
            .unwrap_or(u64::MAX - 1)
            .saturating_add(1)
    }
}

/// The writer thread's handle. Dropping it lets the thread write what is
/// waiting and end.
#[derive(Debug)]
pub struct BooksWriter {
    shared: Arc<Shared>,
    stuck_after: Duration,
}

impl BooksWriter {
    /// Starts the `tv-strategy-books` thread. Cold, once per chain.
    ///
    /// # Errors
    /// The thread could not be started.
    pub fn start(path: PathBuf) -> std::io::Result<Self> {
        Self::start_with(Duration::from_secs(SAVE_STUCK_AFTER_SECS), move |books| {
            store_books(&path, books)
        })
    }

    /// [`Self::start`] with the save step and its longest time given.
    fn start_with(
        stuck_after: Duration,
        store: impl Fn(&SavedBooks) -> std::io::Result<()> + Send + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            slot: Mutex::default(),
            wake: Condvar::new(),
            failing: AtomicBool::new(false),
            started: Instant::now(),
            unsaved_since: AtomicU64::new(0),
            stuck_logged: AtomicBool::new(false),
        });
        let theirs = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("tv-strategy-books".to_owned())
            .spawn(move || write_loop(&store, &theirs))?;
        Ok(Self {
            shared,
            stuck_after,
        })
    }

    /// Hands over the newest books; an older copy still waiting is replaced.
    /// Never waits for the disk. O(1).
    pub fn publish(&self, books: SavedBooks) {
        let shared = &*self.shared;
        let now = shared.now_ms();
        let mut slot = shared.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let since = slot.latest.take().map_or(now, |(_, since)| since);
        slot.latest = Some((books, since));
        if shared.unsaved_since.load(Ordering::Acquire) == 0 {
            shared.unsaved_since.store(since, Ordering::Release);
        }
        drop(slot);
        shared.wake.notify_one();
    }

    /// Whether the last write failed and none has landed since, or a change
    /// has been waiting for the disk longer than [`SAVE_STUCK_AFTER_SECS`]. Two
    /// loads, and a clock read while a save is under way. O(1).
    #[must_use]
    pub fn failing(&self) -> bool {
        let shared = &*self.shared;
        if shared.failing.load(Ordering::Acquire) {
            return true;
        }
        let since = shared.unsaved_since.load(Ordering::Acquire);
        if since == 0 {
            return false;
        }
        let waited = Duration::from_millis(shared.now_ms().saturating_sub(since));
        if waited < self.stuck_after {
            return false;
        }
        // One line per episode.
        if !shared.stuck_logged.swap(true, Ordering::AcqRel) {
            error!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "strategy_books_not_saved",
                waited_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
                "strategy books: a save of the day's positions and scores has not returned \
                 (the disk hangs); no strategy opens a new paper trade until it lands \
                 (closing still works)"
            );
        }
        true
    }
}

impl Drop for BooksWriter {
    fn drop(&mut self) {
        self.shared
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
        self.shared.wake.notify_one();
    }
}

fn write_loop(store: &impl Fn(&SavedBooks) -> std::io::Result<()>, shared: &Shared) {
    loop {
        let mut slot = shared.slot.lock().unwrap_or_else(PoisonError::into_inner);
        while slot.latest.is_none() && !slot.closed {
            slot = shared
                .wake
                .wait(slot)
                .unwrap_or_else(PoisonError::into_inner);
        }
        let closed = slot.closed;
        let Some((books, since)) = slot.latest.take() else {
            return;
        };
        drop(slot);
        match store(&books) {
            Ok(()) => {
                let slot = shared.slot.lock().unwrap_or_else(PoisonError::into_inner);
                let next = slot.latest.as_ref().map_or(0, |(_, since)| *since);
                shared.unsaved_since.store(next, Ordering::Release);
                drop(slot);
                let failed = shared.failing.swap(false, Ordering::AcqRel);
                if shared.stuck_logged.swap(false, Ordering::AcqRel) || failed {
                    info!("strategy books: saved again; new paper entries may resume");
                }
            }
            Err(e) => {
                // One line per episode, not one per try.
                if !shared.failing.swap(true, Ordering::AcqRel) {
                    error!(
                        code = ErrorCode::OrderReady01GateRefused.code_str(),
                        source = "strategy_books_not_saved",
                        error = %e,
                        "strategy books: the day's positions and scores could not be saved; \
                         no strategy opens a new paper trade until a save lands (closing \
                         still works)"
                    );
                }
                let mut slot = shared.slot.lock().unwrap_or_else(PoisonError::into_inner);
                if closed || slot.closed {
                    return;
                }
                if slot.latest.is_none() {
                    slot.latest = Some((books, since));
                }
                drop(slot);
                std::thread::sleep(Duration::from_secs(WRITE_RETRY_SECS));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn books(day: i64) -> SavedBooks {
        SavedBooks {
            day,
            strategies: vec![SavedStrategy {
                name: "a \"b\"\n".to_owned(),
                version: 3,
                realised_paise: i64::MIN,
                fills: 2,
                entries_refused: 1,
                stop: Some("strategy_loss_limit".to_owned()),
            }],
            holdings: vec![SavedHolding {
                security_id: u64::MAX,
                segment: 2,
                owner: None,
                shares: -75,
                cost_paise: i64::MAX,
                lot_size: 75,
                mark_paise: 0,
            }],
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tv-sbooks-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn wait(what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !f() {
            assert!(Instant::now() < end, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn test_encode_books_and_decode_books_round_trip_and_refuse_every_flipped_byte() {
        let text = encode_books(&books(9)).expect("encode");
        assert_eq!(decode_books(&text), Ok(books(9)));
        for i in 0..text.len() {
            let mut bad = text.clone().into_bytes();
            bad[i] ^= 1;
            if let Ok(t) = String::from_utf8(bad) {
                assert!(decode_books(&t).is_err(), "byte {i} flipped was accepted");
            }
        }
        for cut in 0..text.len() {
            assert!(decode_books(&text[..cut]).is_err(), "torn at {cut}");
        }
        let other = serde_json::to_string(&(2u32, books(9))).expect("json");
        let crc = crc32_ieee(other.as_bytes());
        assert!(decode_books(&format!("{other}\n{crc:08x}\n")).is_err());
    }

    #[test]
    fn test_store_books_then_load_books_today_other_day_absent_and_unreadable() {
        let dir = scratch("store");
        let p = dir.join("deep/x.state");
        assert_eq!(load_books(&p, 9), LoadedBooks::Absent);
        store_books(&p, &books(9)).expect("store");
        assert_eq!(load_books(&p, 9), LoadedBooks::Today(books(9)));
        assert_eq!(load_books(&p, 10), LoadedBooks::OtherDay);
        std::fs::write(&p, "junk").expect("write");
        assert!(matches!(load_books(&p, 9), LoadedBooks::Unreadable(_)));
        assert!(
            matches!(load_books(&dir, 9), LoadedBooks::Unreadable(_)),
            "a folder in its place is not an empty book"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: a write that never returned gave no error, so it was not a
    /// failed save and strategies went on opening trades that were not saved.
    #[test]
    fn test_regression_failing_when_a_save_hangs_and_clears_when_it_lands() {
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let (begun, saw) = std::sync::mpsc::channel::<i64>();
        let w = BooksWriter::start_with(Duration::from_millis(50), move |b| {
            let _heard = begun.send(b.day);
            let _released = gate.recv();
            Ok(())
        })
        .expect("start");
        assert!(!w.failing(), "nothing to save");
        w.publish(books(1));
        assert_eq!(saw.recv(), Ok(1), "the save is under way");
        wait("the hang shows", || w.failing());
        // A newer copy does not make the old one saved.
        w.publish(books(2));
        assert!(w.failing());
        go.send(()).expect("first save");
        assert_eq!(saw.recv(), Ok(2));
        wait("the second hang shows", || w.failing());
        go.send(()).expect("second save");
        wait("all saved", || !w.failing());
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !w.failing(),
            "nothing waits, however long ago the last save"
        );
        drop(go);
    }

    #[test]
    fn test_books_writer_start_publish_lands_and_failing_clears_when_the_disk_returns() {
        let dir = scratch("writer");
        std::fs::create_dir_all(&dir).expect("dir");
        // The parent is a file, so every write fails.
        let parent = dir.join("p");
        std::fs::write(&parent, "x").expect("file");
        let p = parent.join("x.state");
        let w = BooksWriter::start(p.clone()).expect("start");
        assert!(!w.failing());
        w.publish(books(1));
        wait("the failure shows", || w.failing());
        std::fs::remove_file(&parent).expect("rm");
        w.publish(books(2));
        wait("a save lands", || !w.failing());
        wait("the newest copy lands", || {
            load_books(&p, 2) == LoadedBooks::Today(books(2))
        });
        w.publish(books(3));
        drop(w);
        wait("the waiting copy is written on drop", || {
            load_books(&p, 3) == LoadedBooks::Today(books(3))
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
