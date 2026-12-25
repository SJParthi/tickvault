//! "Kept in the raw recording only" switch for `market_depth_book` and
//! `tick_quotes` (owner Quote 68 step 5, 2026-12-24).
//!
//! Each table has a start: the first capture sequence whose rows are no
//! longer stored a second time in QuestDB, because the write-ahead log (and
//! so `raw-frames/` in the cold bucket) holds the packet they come from.
//! Both starts are "never" unless `[raw_only_tables]` names a date, and a
//! guard refuses a tracked date before the rebuild proof is recorded.
//!
//! # What is skipped, and what is still stored
//!
//! The decision is made per BATCH on the two writer threads, never on the
//! frame drain. A batch's rows for the table are skipped only when all hold:
//!
//! - every row's sequence is at or past the table's start;
//! - no row in the batch lacks a write-ahead-log record (`unbacked`);
//! - the log writer has flushed [`WAL_FLUSH_MARGIN_NANOS`] past the batch's
//!   newest frame and lost none at or after its oldest
//!   ([`crate::wal_frame_fate::rescue_may_defer_to_wal`]), or the whole batch
//!   was READ from the log by this boot's replay (its newest sequence is at or
//!   below the boot's own floor);
//! - every copy decision on the batch's frames is on disk
//!   ([`follow_decisions`]), so a kill cannot leave a twice-subscribed packet
//!   with no verdict and no row;
//! - a small file says this table left out rows of each IST day the batch
//!   touches ([`kept_since`]). The daily export's manifest reads that file,
//!   never the switch: the switch can be moved or cleared after the day.
//!
//! Every other batch is written, exported and archived as before, so a row
//! that exists nowhere else is never dropped by the switch. A skipped batch
//! is acknowledged on the applied watermark like a written one: its frames
//! need no replay, and a frozen watermark would pin the log and fill the disk.
//!
//! # Honest limits
//!
//! - "Flushed" means the bytes reached the operating system, not the disk: a
//!   power cut can lose about the last second of frames and their rows.
//! - A frame is numbered before it is queued for the log, so one numbered
//!   below the flushed mark can still wait in the queue. The margin covers a
//!   socket held up between the two steps for up to that long; one held up
//!   longer, on a process that then dies before the frame is written, is not
//!   seen.
//! - Rows a writer spills, parks or sends synchronously are stored whatever
//!   the switch says.
//!
//! O(1) per batch: a few atomic loads, plus at most [`WAL_FLUSH_WAIT_MILLIS`]
//! and [`DECISIONS_WAIT_MILLIS`] of sleep on the writer thread while the
//! newest frame or its copy decision is still being written, and one small
//! file write per table and day.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::NaiveDate;
use tickvault_common::constants::IST_UTC_OFFSET_NANOS;
use tracing::warn;

use crate::copy_decisions::{DecisionProgress, ist_day_of_seq};
use crate::ws_frame_spill::PACKET_INDEX_BITS;

/// Nanoseconds in a day.
const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// "Write as today": no sequence reaches it.
const NEVER: u64 = u64::MAX;

/// Longest wait, on the writer thread, for the log writer to flush the
/// batch's newest frame. The log writer wakes at most a millisecond apart
/// while frames flow, so this is about twenty of its rounds.
pub const WAL_FLUSH_WAIT_MILLIS: u64 = 20;

/// One step of that wait.
const WAL_FLUSH_WAIT_STEP_MILLIS: u64 = 1;

/// How far past a batch's newest frame the log writer must have flushed. A
/// sequence is UTC nanoseconds, so this is five milliseconds of frames; it
/// fits inside [`WAL_FLUSH_WAIT_MILLIS`] while frames flow, and a batch with
/// nothing after it is stored.
pub const WAL_FLUSH_MARGIN_NANOS: u64 = 5_000_000;

/// Longest wait, on the writer thread, for the copy decisions of a batch to
/// reach the disk (one hand-off, one write and one sync).
pub const DECISIONS_WAIT_MILLIS: u64 = 200;

/// Where the "this table left out rows of this day" files are, relative to
/// the app folder. Kept for good: two small files a day.
pub const RAW_ONLY_STATE_DIR: &str = "data/state/raw-only";

/// Days one batch may touch; more (a replay across a long gap) is stored.
const MAX_BATCH_DAYS: i64 = 8;

/// Rows left out of QuestDB by the switch, by `table`; for `market_depth_book`
/// price LEVELS, the depth writer's unit, not rows. Not a loss: the raw
/// recording holds them. Local `/metrics` only.
pub const RAW_ONLY_ROWS_KEPT_COUNTER: &str = "tv_raw_only_rows_kept_in_raw_total";

/// Rows past a table's start that were stored anyway because the raw
/// recording could not vouch for them, by `table` (levels for the book, as
/// above). Local `/metrics` only.
pub const RAW_ONLY_ROWS_STORED_COUNTER: &str = "tv_raw_only_rows_stored_anyway_total";

/// The two tables the switch covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawOnlyTable {
    /// `market_depth_book`.
    MarketDepthBook,
    /// `tick_quotes`.
    TickQuotes,
}

impl RawOnlyTable {
    /// Both tables.
    pub const ALL: [Self; 2] = [Self::MarketDepthBook, Self::TickQuotes];

    /// The QuestDB table name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::MarketDepthBook => crate::depth_persistence::MARKET_DEPTH_BOOK_TABLE,
            Self::TickQuotes => crate::tick_quotes_persistence::TICK_QUOTES_TABLE,
        }
    }

    /// The table of that name, when it is one of the two.
    #[must_use]
    // TEST-EXEMPT: asserted by the install test below.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == name)
    }

    fn cell(self) -> &'static AtomicU64 {
        static BOOK_FROM: AtomicU64 = AtomicU64::new(NEVER);
        static QUOTES_FROM: AtomicU64 = AtomicU64::new(NEVER);
        match self {
            Self::MarketDepthBook => &BOOK_FROM,
            Self::TickQuotes => &QUOTES_FROM,
        }
    }
}

/// The first capture sequence of an IST day: 00:00 IST in UTC nanoseconds, the
/// clock frame numbers are minted from. `None` past the representable range.
#[must_use]
pub fn first_seq_of_ist_day(day: NaiveDate) -> Option<u64> {
    let midnight_ist = day.and_hms_opt(0, 0, 0)?.and_utc().timestamp_nanos_opt()?;
    u64::try_from(midnight_ist.checked_sub(IST_UTC_OFFSET_NANOS)?)
        .ok()
        .filter(|s| *s > 0)
}

/// The IST day a start sequence names (the inverse of [`first_seq_of_ist_day`]).
fn ist_day_of_start(seq: u64) -> Option<NaiveDate> {
    let ist = i64::try_from(seq).ok()?.checked_add(IST_UTC_OFFSET_NANOS)?;
    let days = u64::try_from(ist.div_euclid(NANOS_PER_DAY)).ok()?;
    NaiveDate::default().checked_add_days(chrono::Days::new(days))
}

/// Sets a table's start day (`None` = write as today) and registers its
/// counters at 0. Called once at boot, before the lane starts.
pub fn install(table: RawOnlyTable, from: Option<NaiveDate>) {
    let seq = from.and_then(first_seq_of_ist_day).unwrap_or(NEVER);
    table.cell().store(seq, Ordering::Release);
    metrics::counter!(RAW_ONLY_ROWS_KEPT_COUNTER, "table" => table.name()).increment(0);
    metrics::counter!(RAW_ONLY_ROWS_STORED_COUNTER, "table" => table.name()).increment(0);
}

/// The installed start day, `None` while the table is written as today.
#[must_use]
pub fn start_day(table: RawOnlyTable) -> Option<NaiveDate> {
    let seq = table.cell().load(Ordering::Acquire);
    if seq == NEVER {
        return None;
    }
    ist_day_of_start(seq)
}

/// Whether a batch whose oldest sequence is `min_seq` lies wholly past the
/// table's start. One atomic load and one compare: cheap enough for the drain.
#[inline]
#[must_use]
pub fn covers(table: RawOnlyTable, min_seq: u64) -> bool {
    covered_from(table.cell().load(Ordering::Relaxed), min_seq)
}

const fn covered_from(from: u64, min_seq: u64) -> bool {
    from != NEVER && min_seq != 0 && min_seq >= from
}

/// The live lane's copy-decisions progress, asked before a batch is left out.
static DECISIONS: Mutex<Option<Arc<DecisionProgress>>> = Mutex::new(None);

/// Names the copy-decisions log the live lane writes to. `None` (no log
/// running) means every batch is stored. Called once per lane start.
// TEST-EXEMPT: one store; the wait it feeds is tested in copy_decisions_tests.rs.
pub fn follow_decisions(progress: Option<Arc<DecisionProgress>>) {
    *DECISIONS.lock().unwrap_or_else(PoisonError::into_inner) = progress;
}

/// Whether every copy decision on a frame at or below `max_seq` is on disk.
/// Writer threads only: it can sleep.
fn decisions_settled(max_seq: u64) -> bool {
    let progress = DECISIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    progress.is_some_and(|p| p.wait_settled(max_seq, DECISIONS_WAIT_MILLIS))
}

fn day_file(dir: &Path, table: RawOnlyTable, day: NaiveDate) -> PathBuf {
    dir.join(format!("{}-{}", table.name(), day.format("%Y-%m-%d")))
}

/// Writes the file that says `table` left out rows of `day`, holding the
/// first day of the switch in force. One already there is left alone.
fn note_day(
    dir: &Path,
    table: RawOnlyTable,
    day: NaiveDate,
    from: NaiveDate,
) -> std::io::Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
    let path = day_file(dir, table, day);
    if path.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("raw-only");
    let tmp = dir.join(format!("{file_name}.{}.{seq}.tmp", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(from.format("%Y-%m-%d").to_string().as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        std::fs::File::open(dir)?.sync_all()
    })();
    if written.is_err() {
        drop(std::fs::remove_file(&tmp));
    }
    written
}

/// Records every IST day of `[first_seq, last_seq]` before the first batch of
/// a day is left out. `false` stores the batch.
fn note_left_out_in(dir: &Path, table: RawOnlyTable, range: (u64, u64), from: NaiveDate) -> bool {
    let (first, last) = (ist_day_of_seq(range.0), ist_day_of_seq(range.1));
    if last < first || last - first >= MAX_BATCH_DAYS {
        return false;
    }
    (first..=last).all(|number| {
        let Some(day) = u64::try_from(number)
            .ok()
            .and_then(|n| NaiveDate::default().checked_add_days(chrono::Days::new(n)))
        else {
            return false;
        };
        match note_day(dir, table, day, from) {
            Ok(()) => true,
            Err(err) => {
                // APPROVED: no loss; the batch is stored in QuestDB instead.
                warn!(
                    %err,
                    table = table.name(),
                    %day,
                    "raw only: the file that marks this day could not be written, so its rows \
                     are stored in the database as before"
                );
                false
            }
        }
    })
}

/// [`note_left_out_in`] for the running process: a day already recorded costs
/// one load and one compare.
fn note_left_out(table: RawOnlyTable, range: (u64, u64)) -> bool {
    static BOOK_DAY: AtomicI64 = AtomicI64::new(i64::MIN);
    static QUOTES_DAY: AtomicI64 = AtomicI64::new(i64::MIN);
    let recorded = match table {
        RawOnlyTable::MarketDepthBook => &BOOK_DAY,
        RawOnlyTable::TickQuotes => &QUOTES_DAY,
    };
    let (first, last) = (ist_day_of_seq(range.0), ist_day_of_seq(range.1));
    if first == last && recorded.load(Ordering::Relaxed) == first {
        return true;
    }
    let Some(from) = start_day(table) else {
        return false;
    };
    let noted = note_left_out_in(Path::new(RAW_ONLY_STATE_DIR), table, range, from);
    if noted {
        recorded.store(last, Ordering::Relaxed);
    }
    noted
}

/// Whether rows of `table` received on `day` were left out of QuestDB, and
/// from which IST day (`YYYY-MM-DD`) the switch was set when they were. Read
/// from the day's own record, so a later change of the switch cannot rewrite
/// a past day. A record that cannot be understood still says rows are
/// missing. One small file read.
///
/// # Errors
/// The record exists or may exist and could not be read.
pub fn kept_since(table: RawOnlyTable, day: NaiveDate) -> std::io::Result<Option<String>> {
    kept_since_in(Path::new(RAW_ONLY_STATE_DIR), table, day)
}

fn kept_since_in(
    dir: &Path,
    table: RawOnlyTable,
    day: NaiveDate,
) -> std::io::Result<Option<String>> {
    match std::fs::read(day_file(dir, table, day)) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes).trim().to_owned();
            let known = NaiveDate::parse_from_str(&text, "%Y-%m-%d").is_ok();
            Ok(Some(if known {
                text
            } else {
                day.format("%Y-%m-%d").to_string()
            }))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Whether either table left out rows of `day`; a record that cannot be read
/// counts as yes.
#[must_use]
// TEST-EXEMPT: two calls of kept_since, tested below.
pub fn any_table_kept(day: NaiveDate) -> bool {
    RawOnlyTable::ALL
        .into_iter()
        .any(|table| !matches!(kept_since(table, day), Ok(None)))
}

/// Whether the raw recording holds every frame of a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalHolds {
    Yes,
    /// The newest frame is not flushed yet; ask again shortly.
    NotYet,
    /// It never will be provable: store the rows.
    No,
}

/// The judgement against given marks. Pure.
const fn wal_holds_at(
    min_seq: u64,
    max_seq: u64,
    unbacked: bool,
    flushed: u64,
    lost: u64,
    boot_own_floor: u64,
) -> WalHolds {
    if min_seq == 0 || unbacked || max_seq < min_seq {
        return WalHolds::No;
    }
    // Every frame this process receives is numbered above the boot's own
    // floor, so a batch at or below it was read back from the log.
    if boot_own_floor != 0 && max_seq <= boot_own_floor {
        return WalHolds::Yes;
    }
    if lost != 0 && (lost >> PACKET_INDEX_BITS) >= (min_seq >> PACKET_INDEX_BITS) {
        return WalHolds::No;
    }
    let past_newest = max_seq.saturating_add(WAL_FLUSH_MARGIN_NANOS);
    if crate::wal_frame_fate::rescue_may_defer_to_wal_at(
        min_seq,
        past_newest,
        unbacked,
        flushed,
        lost,
    ) {
        WalHolds::Yes
    } else {
        WalHolds::NotYet
    }
}

/// Whether the raw recording holds every frame of `[min_seq, max_seq]`,
/// waiting at most [`WAL_FLUSH_WAIT_MILLIS`] for the newest one to be flushed.
/// Writer threads only: it can sleep.
#[must_use]
pub fn wal_holds(min_seq: u64, max_seq: u64, unbacked: bool) -> bool {
    let own_floor = crate::wal_applied_watermark::applied_watermark().boot_own_floor();
    let mut waited = 0_u64;
    loop {
        match wal_holds_at(
            min_seq,
            max_seq,
            unbacked,
            crate::wal_frame_fate::flushed_high_seq(),
            crate::wal_frame_fate::lost_high_seq(),
            own_floor,
        ) {
            WalHolds::Yes => return true,
            WalHolds::No => return false,
            WalHolds::NotYet if waited >= WAL_FLUSH_WAIT_MILLIS => return false,
            WalHolds::NotYet => {
                std::thread::sleep(std::time::Duration::from_millis(WAL_FLUSH_WAIT_STEP_MILLIS));
                waited = waited.saturating_add(WAL_FLUSH_WAIT_STEP_MILLIS);
            }
        }
    }
}

/// The questions a writer thread asks, as function pointers so a test can
/// answer them without the process-wide state. Production is always
/// [`RawOnlyGate::PRODUCTION`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct RawOnlyGate {
    pub(crate) covers: fn(RawOnlyTable, u64) -> bool,
    pub(crate) wal_holds: fn(u64, u64, bool) -> bool,
    /// Every copy decision on frames up to this sequence is on disk.
    pub(crate) decisions_settled: fn(u64) -> bool,
    /// The day's record is on disk. Asked last: it says rows ARE left out.
    pub(crate) note_left_out: fn(RawOnlyTable, (u64, u64)) -> bool,
}

impl RawOnlyGate {
    pub(crate) const PRODUCTION: Self = Self {
        covers,
        wal_holds,
        decisions_settled,
        note_left_out,
    };

    /// Whether `rows` rows of `table` in a batch may be left out of QuestDB;
    /// counts the outcome. O(1) apart from the two bounded waits and the
    /// day's one record.
    pub(crate) fn keep_in_raw(
        self,
        table: RawOnlyTable,
        range: (u64, u64),
        unbacked: bool,
        rows: usize,
    ) -> bool {
        if rows == 0 || !(self.covers)(table, range.0) {
            return false;
        }
        let keep = (self.wal_holds)(range.0, range.1, unbacked)
            && (self.decisions_settled)(range.1)
            && (self.note_left_out)(table, range);
        let counter = if keep {
            RAW_ONLY_ROWS_KEPT_COUNTER
        } else {
            RAW_ONLY_ROWS_STORED_COUNTER
        };
        metrics::counter!(counter, "table" => table.name()).increment(rows as u64);
        keep
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const F: u64 = 1 << PACKET_INDEX_BITS;

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).expect("date")
    }

    #[test]
    fn test_first_seq_of_ist_day_is_midnight_ist_and_round_trips() {
        let d = day(2027, 1, 4);
        let seq = first_seq_of_ist_day(d).expect("in range");
        // 2027-01-03T18:30:00Z.
        assert_eq!(seq, 1_799_001_000_000_000_000);
        assert_eq!(ist_day_of_start(seq), Some(d));
        assert_eq!(first_seq_of_ist_day(day(1970, 1, 1)), None);
    }

    #[test]
    fn test_covers_needs_the_whole_batch_past_the_start() {
        let from = 100 * F;
        assert!(!covered_from(NEVER, u64::MAX), "off covers nothing");
        assert!(
            !covered_from(from, 0),
            "an unknown sequence is never covered"
        );
        assert!(
            !covered_from(from, from - 1),
            "a batch reaching back is written"
        );
        assert!(covered_from(from, from));
    }

    /// Nothing may be installed by default: the shipped state writes both
    /// tables. (No test installs a start in this process: the cells are
    /// process-wide and other tests drive the real writers.)
    #[test]
    fn test_install_none_and_start_day_read_as_written() {
        for t in RawOnlyTable::ALL {
            install(t, None);
            assert_eq!(start_day(t), None);
            assert!(!covers(t, u64::MAX));
            assert_eq!(RawOnlyTable::from_name(t.name()), Some(t));
        }
        assert_eq!(RawOnlyTable::from_name("ticks"), None);
    }

    #[test]
    fn test_wal_holds_at_covers_live_replayed_lost_and_unbacked() {
        let (min, max) = (10 * F, 12 * F + 3);
        let flushed = max + WAL_FLUSH_MARGIN_NANOS;
        // Live: needs the flushed mark the margin past the newest frame.
        assert_eq!(wal_holds_at(min, max, false, flushed, 0, 0), WalHolds::Yes);
        // A frame numbered just below the mark can still be in the queue.
        assert_eq!(wal_holds_at(min, max, false, max, 0, 0), WalHolds::NotYet);
        assert_eq!(
            wal_holds_at(min, max, false, flushed - F, 0, 0),
            WalHolds::NotYet
        );
        assert_eq!(wal_holds_at(min, max, false, 0, 0, 0), WalHolds::NotYet);
        // A record lost at or after the oldest frame: never provable.
        assert_eq!(
            wal_holds_at(min, max, false, flushed, 10 * F, 0),
            WalHolds::No
        );
        assert_eq!(
            wal_holds_at(min, max, false, flushed, 30 * F, 0),
            WalHolds::No
        );
        assert_eq!(
            wal_holds_at(min, max, false, flushed, 9 * F, 0),
            WalHolds::Yes
        );
        // No log record behind a row, or no sequence.
        assert_eq!(
            wal_holds_at(min, max, true, flushed, 0, 50 * F),
            WalHolds::No
        );
        assert_eq!(
            wal_holds_at(0, max, false, flushed, 0, 50 * F),
            WalHolds::No
        );
        // Read back by this boot's replay: held whatever the live marks say.
        assert_eq!(wal_holds_at(min, max, false, 0, 0, 13 * F), WalHolds::Yes);
        // A batch that straddles the boot floor is judged as live.
        assert_eq!(
            wal_holds_at(min, max, false, 0, 0, 11 * F),
            WalHolds::NotYet
        );
    }

    #[test]
    fn test_wal_holds_gives_up_within_its_bound() {
        let started = std::time::Instant::now();
        // Far above anything this test process flushed: never provable.
        assert!(!wal_holds(u64::MAX - 2 * F, u64::MAX - F, false));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(!wal_holds(F, F, true), "unbacked is refused at once");
    }

    #[test]
    fn test_keep_in_raw_asks_coverage_first_and_skips_empty() {
        let gate = RawOnlyGate {
            covers: |_, _| false,
            wal_holds: |_, _, _| unreachable!("not asked when not covered"),
            ..RawOnlyGate::PRODUCTION
        };
        assert!(!gate.keep_in_raw(RawOnlyTable::TickQuotes, (F, F), false, 5));
        let yes = RawOnlyGate {
            covers: |_, _| true,
            wal_holds: |_, _, unbacked| !unbacked,
            decisions_settled: |_| true,
            note_left_out: |_, _| true,
        };
        assert!(yes.keep_in_raw(RawOnlyTable::TickQuotes, (F, F), false, 5));
        assert!(!yes.keep_in_raw(RawOnlyTable::TickQuotes, (F, F), true, 5));
        assert!(!yes.keep_in_raw(RawOnlyTable::TickQuotes, (F, F), false, 0));
        // An unsettled copy decision, or a day that cannot be recorded, stores
        // the batch.
        let unsettled = RawOnlyGate {
            decisions_settled: |_| false,
            note_left_out: |_, _| unreachable!("the record says rows ARE left out"),
            ..yes
        };
        assert!(!unsettled.keep_in_raw(RawOnlyTable::TickQuotes, (F, F), false, 5));
        let unrecorded = RawOnlyGate {
            note_left_out: |_, _| false,
            ..yes
        };
        assert!(!unrecorded.keep_in_raw(RawOnlyTable::TickQuotes, (F, F), false, 5));
        assert!(
            !decisions_settled(F),
            "no log followed in this process: nothing is left out"
        );
    }

    /// The day's own record answers for a past day, whatever the switch says
    /// now: cleared or moved later, the day still says rows were left out, and
    /// a day fully stored never does.
    #[test]
    fn test_kept_since_reads_the_days_record_not_the_switch() {
        let dir = std::env::temp_dir().join(format!(
            "tv-raw-only-days-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let book = RawOnlyTable::MarketDepthBook;
        let (d3, d4, d5) = (day(2027, 1, 3), day(2027, 1, 4), day(2027, 1, 5));
        let noon = |d| first_seq_of_ist_day(d).expect("seq") + 43_200 * 1_000_000_000;
        let read = |t, d| kept_since_in(&dir, t, d).expect("read");
        assert_eq!(read(book, d4), None);
        assert!(note_left_out_in(&dir, book, (noon(d4), noon(d4) + 1), d3));
        assert_eq!(start_day(book), None, "the switch is off in this process");
        assert_eq!(read(book, d4).as_deref(), Some("2027-01-03"));
        assert_eq!(read(book, d5), None, "a day fully stored");
        assert_eq!(read(RawOnlyTable::TickQuotes, d4), None, "the other table");
        // The first record stands; a batch over midnight records both days.
        assert!(note_left_out_in(&dir, book, (noon(d4), noon(d5)), d5));
        assert_eq!(read(book, d4).as_deref(), Some("2027-01-03"));
        assert_eq!(read(book, d5).as_deref(), Some("2027-01-05"));
        // A damaged record still says rows are missing.
        std::fs::write(day_file(&dir, book, d5), b"\xff").expect("damage");
        assert_eq!(read(book, d5).as_deref(), Some("2027-01-05"));
        // A replay over a long gap, or a folder that refuses, stores the rows.
        assert!(!note_left_out_in(
            &dir,
            book,
            (noon(d4), noon(day(2027, 1, 12))),
            d3
        ));
        let blocked = dir.join("a-file");
        std::fs::write(&blocked, b"").expect("file");
        assert!(!note_left_out_in(&blocked, book, (noon(d4), noon(d4)), d3));
        assert!(kept_since_in(&blocked, book, d4).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
