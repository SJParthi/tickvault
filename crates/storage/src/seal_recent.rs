//! A synced copy of the candles QuestDB accepted in the last few minutes, so
//! a power cut cannot lose them (2026-12-24).
//!
//! QuestDB runs with commit mode `nosync`: it says "got it" while the row can
//! still sit in the host's page cache for up to about 30 s. A power cut in
//! that time loses the row. The restart re-reads prices from the capture log,
//! but starting inside a candle it refuses to write a half-seen one, so the
//! candle stayed missing and nothing said so.
//!
//! # What it does
//!
//! 1. After each commit the seal writer hands the candles here
//!    ([`note_committed`]). The `tv-seal-recent` thread appends them, as
//!    ordinary 128-byte spill records, to one of two files in turn (`a.bin`,
//!    `b.bin`) and syncs at most once a second. Each file covers
//!    [`FILE_COVERS_SECS`], so the pair always covers at least that long.
//! 2. At the next start ([`start_at_boot`]): when the previous process did not
//!    stop cleanly AND the machine itself restarted (the kernel's boot id
//!    changed), the kept candles become one ordinary seal spill file and the
//!    existing boot drain writes them again. One coded `warn!` names how many
//!    and which candle times. The table's key makes a repeat replace the same
//!    row.
//! 3. When only the program restarted, the page cache is intact but may not
//!    be on disk yet, so the kept candles move to `previous.bin` for the next
//!    [`FILE_COVERS_SECS`]: a power cut soon after the restart still finds
//!    them. A clean stop followed by a machine restart removes everything.
//!
//! Only the fullest copy of each candle is put back, whichever file it is in.
//!
//! 1-second candles are left out: they are most of the volume, and the
//! restart's own replay rebuilds them.
//!
//! # Cost
//!
//! On the seal writer task: O(candles in the commit), one buffer per commit
//! that holds such candles, one `try_send`; never a disk wait, and nothing on
//! the frame drain or per tick. While not started (tests, the day repair):
//! one load.
//!
//! # Honest limits
//!
//! - Candles committed in about the last second before the cut (not synced
//!   yet) can still be lost.
//! - A candle written again from here has empty receipt-delay columns: the
//!   spill record does not carry them.
//! - When the thread cannot keep up or cannot write, what it held is dropped
//!   rather than kept with a hole, because a missing newer copy would let an
//!   older one overwrite it. Counted on [`RECENT_RESET_COUNTER`].
//! - A power cut seconds after a CLEAN stop, with no start in between, reads
//!   as an ordinary machine restart: nothing is put back.
//! - Where the kernel gives no boot id (macOS), any unclean stop counts as a
//!   machine restart.
//! - Tested with files and a stub clock, never with a real power cut.

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use tickvault_common::error_code::ErrorCode;
use tickvault_trading::candles::{BufferedSeal, TfIndex};
use tracing::{info, warn};

use crate::seal_spill::{
    SEAL_SPILL_RECORD_SIZE, SerializedSeal, SpillRecordRead, decode_spill_record,
    live_spill_file_name, sync_directory,
};
use crate::seal_writer_loop::PreviousUnwritten;

/// Where the two files live. Outside the spill folder, so no replay, cap,
/// upload or retention pass sees them.
pub const RECENT_SEALS_DIR: &str = "data/state/seal-recent";

/// How long one file is appended to before the other takes over. Twice the
/// 60 s the WAL watermark already waits for the same writeback.
pub const FILE_COVERS_SECS: u64 = 120;

/// Largest either file may grow; reaching it hands over early.
const FILE_MAX_BYTES: u64 = 128 * 1024 * 1024;

const SYNC_EVERY_SECS: u64 = 1;

/// Commits waiting for the thread. One commit is at most 16,384 candles
/// (2 MiB), so a disk that stops answering costs at most 128 MiB here.
const QUEUE_COMMITS: usize = 64;

/// Times the kept candles were dropped. Local `/metrics` only.
pub const RECENT_RESET_COUNTER: &str = "tv_seal_recent_reset_total";

const FILES: [&str; 2] = ["a.bin", "b.bin"];
/// What the earlier process of this machine boot kept.
const PREVIOUS_FILE: &str = "previous.bin";
/// Every file that can hold kept candles, oldest first.
const KEPT_FILES: [&str; 3] = [PREVIOUS_FILE, FILES[0], FILES[1]];
const BOOT_ID_FILE: &str = "boot_id";
const KERNEL_BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

static QUEUE: OnceLock<Sender<Vec<u8>>> = OnceLock::new();
static MISSED: AtomicBool = AtomicBool::new(false);

/// The records of the candles worth keeping: every timeframe but 1 second.
fn encode(seals: &[BufferedSeal]) -> Vec<u8> {
    // Sized once: growing by doubling copied up to 2 MiB on the seal writer.
    let kept = seals.iter().filter(|s| s.tf != TfIndex::S1).count();
    let mut out = Vec::with_capacity(kept * SEAL_SPILL_RECORD_SIZE);
    for seal in seals.iter().filter(|s| s.tf != TfIndex::S1) {
        out.extend_from_slice(&SerializedSeal::from(seal).to_bytes());
    }
    out
}

/// Keeps a copy of candles QuestDB just accepted. A no-op until
/// [`start_at_boot`]. Seal writer task, once per commit.
pub fn note_committed(seals: &[BufferedSeal]) {
    let Some(queue) = QUEUE.get() else { return };
    let records = encode(seals);
    if !records.is_empty() && queue.try_send(records).is_err() {
        MISSED.store(true, Ordering::Release);
    }
}

/// The two files, one of them open.
struct RecentPair {
    dir: PathBuf,
    open: Option<File>,
    slot: usize,
    bytes: u64,
    opened_at: Instant,
    last_sync: Instant,
    dirty: bool,
    failing: bool,
    /// When [`PREVIOUS_FILE`] has outlived the writeback it waits for.
    previous_until: Option<Instant>,
}

impl RecentPair {
    fn new(dir: PathBuf, now: Instant) -> Self {
        Self {
            dir,
            open: None,
            slot: 0,
            bytes: 0,
            opened_at: now,
            last_sync: now,
            dirty: false,
            failing: false,
            previous_until: Some(now + Duration::from_secs(FILE_COVERS_SECS)),
        }
    }

    /// Removes the earlier process's candles once their rows are on disk.
    fn drop_previous_if_due(&mut self, now: Instant) {
        if self.previous_until.take_if(|until| now >= *until).is_some() {
            drop(std::fs::remove_file(self.dir.join(PREVIOUS_FILE)));
        }
    }

    fn try_append(&mut self, records: &[u8], now: Instant) -> std::io::Result<()> {
        let hand_over = self.bytes >= FILE_MAX_BYTES
            || now.saturating_duration_since(self.opened_at).as_secs() >= FILE_COVERS_SECS;
        if let Some(full) = self.open.take_if(|_| hand_over) {
            // Durable before the other file, which holds older candles, goes.
            full.sync_data()?;
            self.slot = 1 - self.slot;
        }
        let file = match &mut self.open {
            Some(file) => file,
            none => {
                let file = File::create(self.dir.join(FILES[self.slot]))?;
                sync_directory(&self.dir)?;
                self.bytes = 0;
                self.opened_at = now;
                none.insert(file)
            }
        };
        file.write_all(records)?;
        self.bytes += records.len() as u64;
        self.dirty = true;
        Ok(())
    }

    fn append(&mut self, records: &[u8], now: Instant) {
        match self.try_append(records, now) {
            Ok(()) => self.failing = false,
            Err(err) => self.reset(Some(&err)),
        }
    }

    fn sync_if_due(&mut self, now: Instant) {
        let due = now.saturating_duration_since(self.last_sync).as_secs() >= SYNC_EVERY_SECS;
        if !self.dirty || !due {
            return;
        }
        self.last_sync = now;
        let Some(file) = &self.open else { return };
        match file.sync_data() {
            Ok(()) => self.dirty = false,
            Err(err) => self.reset(Some(&err)),
        }
    }

    /// Drops everything kept: a copy with a hole in it could put an older
    /// candle over a newer one.
    fn reset(&mut self, cause: Option<&std::io::Error>) {
        metrics::counter!(RECENT_RESET_COUNTER).increment(1);
        self.open = None;
        self.dirty = false;
        remove_files(&self.dir);
        if !self.failing {
            warn!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                source = "seal_recent",
                cause = ?cause,
                "the spare copy of the newest candles was dropped and starts again; the \
                 candles themselves went to QuestDB as usual"
            );
        }
        self.failing = true;
    }
}

fn remove_files(dir: &Path) {
    for name in KEPT_FILES {
        drop(std::fs::remove_file(dir.join(name)));
    }
}

fn run(rx: &Receiver<Vec<u8>>, mut pair: RecentPair) {
    loop {
        let got = rx.recv_timeout(Duration::from_secs(SYNC_EVERY_SECS));
        if MISSED.swap(false, Ordering::AcqRel) {
            // The queue was full, so a commit is missing somewhere behind
            // what is still waiting: drop it all and start again from here.
            while rx.try_recv().is_ok() {}
            pair.reset(None);
            continue;
        }
        match got {
            Ok(records) => pair.append(&records, Instant::now()),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        pair.sync_if_due(Instant::now());
        pair.drop_previous_if_due(Instant::now());
    }
}

/// What [`restore`] put back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Restored {
    candles: usize,
    /// Start of the earliest and latest candle, IST epoch seconds.
    range: Option<(u32, u32)>,
}

/// Security id, segment, feed, timeframe and start: one row of a candle table.
type CandleKey = (u64, u8, usize, u8, u32);

/// The fullest intact copy of every candle in the kept files. The files take
/// turns, so their order says nothing about which copy is newer. The tail a
/// power cut left torn or zeroed fails its checksum and is left out.
fn intact_records(dir: &Path) -> (Vec<u8>, Restored) {
    let mut bytes = Vec::new();
    let mut found = Restored::default();
    // How full each candle's kept copy is, and where that copy starts.
    let mut kept: HashMap<CandleKey, ((u32, u64), usize)> = HashMap::new();
    for name in KEPT_FILES {
        let Ok(raw) = std::fs::read(dir.join(name)) else {
            continue;
        };
        for record in raw.chunks_exact(SEAL_SPILL_RECORD_SIZE) {
            let Ok(record) = <&[u8; SEAL_SPILL_RECORD_SIZE]>::try_from(record) else {
                continue;
            };
            let SpillRecordRead::Seal(seal) = decode_spill_record(record) else {
                continue;
            };
            let at = seal.bucket_start_ist_secs;
            if at == 0 {
                continue; // a zeroed block is not a candle
            }
            let candle: CandleKey = (
                seal.security_id,
                seal.exchange_segment_code,
                seal.feed.index(),
                seal.tf_ordinal,
                at,
            );
            let fullness = (seal.tick_count, seal.volume);
            if let Some((held, start)) = kept.get_mut(&candle) {
                let slot = bytes.get_mut(*start..*start + SEAL_SPILL_RECORD_SIZE);
                if let Some(slot) = slot.filter(|_| fullness > *held) {
                    slot.copy_from_slice(record);
                    *held = fullness;
                }
                continue;
            }
            kept.insert(candle, (fullness, bytes.len()));
            bytes.extend_from_slice(record);
            found.candles += 1;
            found.range = Some(
                found
                    .range
                    .map_or((at, at), |(a, b)| (a.min(at), b.max(at))),
            );
        }
    }
    (bytes, found)
}

/// First copy-suffix tried for a restored file, far above the small numbers
/// the spill tier gives its own renamed copies.
const RESTORED_SUFFIX_FROM: u32 = 9_000;
const RESTORED_SUFFIX_TRIES: u32 = 1_000;

/// Turns the kept candles into one seal spill file in `spill_dir`, which the
/// boot drain then reads like any other.
fn restore(dir: &Path, spill_dir: &Path, now_unix_secs: i64) -> std::io::Result<Restored> {
    let (bytes, found) = intact_records(dir);
    if found.candles > 0 {
        std::fs::create_dir_all(spill_dir)?;
        let name = live_spill_file_name(now_unix_secs);
        let free = (RESTORED_SUFFIX_FROM..RESTORED_SUFFIX_FROM + RESTORED_SUFFIX_TRIES)
            .map(|n| spill_dir.join(format!("{name}.{n}")))
            .find(|p| !p.exists())
            .ok_or_else(|| std::io::Error::other("no free spill file name"))?;
        // Stage the temp file inside `spill_dir` so the atomic rename never
        // crosses filesystems (EXDEV) when `dir` and `spill_dir` live on
        // different mounts.
        let tmp = spill_dir.join(format!("restore.{}.tmp", std::process::id()));
        let staged = crate::wal_applied_watermark::write_fresh(&tmp, &bytes)
            .and_then(|()| std::fs::rename(&tmp, &free));
        if let Err(err) = staged {
            drop(std::fs::remove_file(&tmp));
            return Err(err);
        }
        sync_directory(spill_dir)?;
    }
    remove_files(dir);
    Ok(found)
}

/// Sets what this machine boot's earlier process kept aside for the first
/// [`FILE_COVERS_SECS`] of this one. A crash loop adds to the same file, whose
/// oldest candles go past [`FILE_MAX_BYTES`].
fn keep_previous(dir: &Path) -> std::io::Result<()> {
    let (mut bytes, _) = intact_records(dir);
    let max = usize::try_from(FILE_MAX_BYTES).unwrap_or(usize::MAX);
    bytes.drain(..bytes.len().saturating_sub(max));
    if !bytes.is_empty() {
        let tmp = dir.join("previous.tmp");
        crate::wal_applied_watermark::write_fresh(&tmp, &bytes)?;
        std::fs::rename(&tmp, dir.join(PREVIOUS_FILE))?;
        // Durable before the files it was read from go.
        sync_directory(dir)?;
    }
    for name in FILES {
        drop(std::fs::remove_file(dir.join(name)));
    }
    Ok(())
}

/// Whether the candles kept by the previous process may be missing from the
/// database: it did not stop cleanly, and the machine restarted since (an
/// unknown boot id counts as restarted).
fn machine_went_down(
    previous: PreviousUnwritten,
    kept_boot_id: Option<&str>,
    boot_id: Option<&str>,
) -> bool {
    let clean = matches!(previous, PreviousUnwritten::Read(record) if record.clean);
    !clean && !same_machine_boot(kept_boot_id, boot_id)
}

/// Whether the machine is still in the boot the kept candles were written in.
fn same_machine_boot(kept_boot_id: Option<&str>, boot_id: Option<&str>) -> bool {
    kept_boot_id.is_some() && kept_boot_id == boot_id
}

fn read_trimmed(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Restores, sets aside or clears what the previous process kept, and leaves
/// the folder ready for this one.
fn prepare(
    dir: &Path,
    spill_dir: &Path,
    previous: PreviousUnwritten,
    boot_id: Option<&str>,
    now_unix_secs: i64,
) -> std::io::Result<Restored> {
    std::fs::create_dir_all(dir)?;
    let boot_id_path = dir.join(BOOT_ID_FILE);
    let kept_boot_id = read_trimmed(&boot_id_path);
    if same_machine_boot(kept_boot_id.as_deref(), boot_id) {
        // Left behind, stale files could be put back over newer candles. The
        // boot id file already names this boot.
        keep_previous(dir).inspect_err(|_| remove_files(dir))?;
        return Ok(Restored::default());
    }
    let restored = if machine_went_down(previous, kept_boot_id.as_deref(), boot_id) {
        restore(dir, spill_dir, now_unix_secs)?
    } else {
        remove_files(dir);
        Restored::default()
    };
    match boot_id {
        Some(id) => crate::wal_applied_watermark::write_fresh(&boot_id_path, id.as_bytes())?,
        None => drop(std::fs::remove_file(&boot_id_path)),
    }
    sync_directory(dir)?;
    Ok(restored)
}

/// Call once at boot, after the previous process's marker is published
/// ([`crate::seal_writer_loop::publish_previous_unwritten`]) and before the
/// seal writer's boot drain. Cold: reads what was kept and writes it once.
// TEST-EXEMPT: the process-wide wiring over the tested `prepare`, `RecentPair` and `run`.
pub fn start_at_boot(spill_dir: &Path) {
    metrics::counter!(RECENT_RESET_COUNTER).increment(0);
    let dir = Path::new(RECENT_SEALS_DIR);
    let previous =
        crate::seal_writer_loop::previous_unwritten().unwrap_or(PreviousUnwritten::Unreadable);
    let boot_id = read_trimmed(Path::new(KERNEL_BOOT_ID));
    let now = chrono::Utc::now().timestamp();
    match prepare(dir, spill_dir, previous, boot_id.as_deref(), now) {
        Ok(restored) => {
            if let Some((first, last)) = restored.range {
                warn!(
                    code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                    source = "seal_recent_restored",
                    candles = restored.candles,
                    first_candle_ist = %ist_text(first),
                    last_candle_ist = %ist_text(last),
                    "the machine went down without a clean stop. The candles saved in its \
                     last minutes may not have reached the disk, so this start puts them \
                     into the database again"
                );
            }
        }
        Err(err) => {
            warn!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                source = "seal_recent",
                ?err,
                "the spare copy of the newest candles is off for this run: its folder is \
                 not usable. If the machine had just gone down without a clean stop, the \
                 candles of its last minutes were not put back"
            );
            return;
        }
    }
    let (tx, rx) = bounded(QUEUE_COMMITS);
    let pair = RecentPair::new(dir.to_path_buf(), Instant::now());
    let spawned = std::thread::Builder::new()
        .name("tv-seal-recent".to_owned())
        .spawn(move || run(&rx, pair));
    match spawned {
        Ok(_detached) => {
            let first = QUEUE.set(tx).is_ok();
            info!(first, "spare copy of the newest candles is on");
        }
        Err(err) => {
            // Nothing would ever drop what was set aside, and hours later it
            // could be put back over newer candles.
            remove_files(dir);
            warn!(
                code = ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                source = "seal_recent",
                ?err,
                "the spare copy of the newest candles is off for this run: no thread"
            );
        }
    }
}

fn ist_text(ist_epoch_secs: u32) -> String {
    chrono::DateTime::from_timestamp(i64::from(ist_epoch_secs), 0)
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit_spill::test_support::TestDir;
    use crate::seal_writer_loop::UnwrittenSealRecord;
    use tickvault_common::feed::Feed;
    use tickvault_trading::candles::LiveCandleState;

    const DAY: u32 = 1_779_321_600;

    fn seal(id: u64, tf: TfIndex, bucket: u32, ticks: u32) -> BufferedSeal {
        let mut state = LiveCandleState::empty();
        state.bucket_start_ist_secs = bucket;
        state.open = 100.0;
        state.high = 101.0;
        state.low = 99.0;
        state.close = 100.5;
        state.tick_count = ticks;
        BufferedSeal::new(id, 1, tf, state, Feed::Dhan)
    }

    fn unclean() -> PreviousUnwritten {
        PreviousUnwritten::Read(UnwrittenSealRecord {
            unwritten: 0,
            clean: false,
            sampled_at_unix_secs: 1,
            drained_at_unix_secs: None,
        })
    }

    fn clean() -> PreviousUnwritten {
        match unclean() {
            PreviousUnwritten::Read(r) => {
                PreviousUnwritten::Read(UnwrittenSealRecord { clean: true, ..r })
            }
            other => other,
        }
    }

    fn spill_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect()
    }

    #[test]
    fn test_encode_keeps_every_timeframe_but_one_second() {
        let seals = [
            seal(1, TfIndex::S1, DAY + 36_000, 1),
            seal(1, TfIndex::M1, DAY + 36_000, 5),
            seal(1, TfIndex::M5, DAY + 36_000, 9),
        ];
        assert_eq!(encode(&seals).len(), 2 * SEAL_SPILL_RECORD_SIZE);
        assert!(encode(&seals[..1]).is_empty());
    }

    #[test]
    fn test_encode_sizes_its_buffer_once() {
        let seals: Vec<BufferedSeal> = (0..1_000)
            .flat_map(|id| [TfIndex::S1, TfIndex::M1].map(|tf| seal(id, tf, DAY + 36_000, 1)))
            .collect();
        let out = encode(&seals);
        assert_eq!(out.len(), 1_000 * SEAL_SPILL_RECORD_SIZE);
        assert_eq!(out.capacity(), out.len(), "grown by doubling");
        assert_eq!(encode(&seals[..1]).capacity(), 0, "1-second bars only");
    }

    /// The database loses its last rows with the machine; every candle kept
    /// here comes back as a spill file the boot drain reads, and the torn tail
    /// does not become a "damaged candle" page.
    #[test]
    fn a_machine_that_went_down_gets_its_last_candles_back() {
        let recent = TestDir::new();
        let spill = TestDir::new();
        let t0 = Instant::now();
        assert_eq!(
            prepare(recent.path(), spill.path(), clean(), Some("boot-1"), 0).expect("first boot"),
            Restored::default()
        );
        let mut pair = RecentPair::new(recent.path().to_path_buf(), t0);
        let first = seal(7, TfIndex::M1, DAY + 36_000, 5);
        let fuller = seal(7, TfIndex::M1, DAY + 36_000, 6);
        let later = seal(8, TfIndex::M15, DAY + 36_900, 40);
        pair.append(&encode(&[first]), t0);
        pair.append(&encode(&[fuller, later]), t0);
        pair.sync_if_due(t0 + Duration::from_secs(SYNC_EVERY_SECS));
        assert!(!pair.dirty);
        drop(pair);
        // The cut leaves a zeroed block and half a record at the end.
        let path = recent.path().join(FILES[0]);
        let mut raw = std::fs::read(&path).expect("kept");
        raw.extend([0u8; SEAL_SPILL_RECORD_SIZE]);
        raw.extend([7u8; 40]);
        std::fs::write(&path, raw).expect("torn");

        let restored = prepare(
            recent.path(),
            spill.path(),
            unclean(),
            Some("boot-2"),
            1_779_340_000,
        )
        .expect("second boot");
        assert_eq!(
            restored,
            Restored {
                candles: 2,
                range: Some((DAY + 36_000, DAY + 36_900)),
            }
        );
        let files = spill_files(spill.path());
        assert_eq!(files.len(), 1);
        let name = files[0].file_name().and_then(|n| n.to_str()).expect("name");
        assert!(crate::seal_spill::is_spill_record_name(name), "{name}");
        assert_eq!(
            std::fs::read(&files[0]).expect("spill"),
            encode(&[fuller, later]),
            "one record per candle, the fuller copy"
        );
        assert!(!path.exists(), "restored once");
        let again = prepare(
            recent.path(),
            spill.path(),
            unclean(),
            Some("boot-3"),
            1_779_340_000,
        )
        .expect("third boot");
        assert_eq!(again, Restored::default());
        assert_eq!(spill_files(spill.path()).len(), 1);
    }

    /// The files take turns, so the amended copy can sit in the one read
    /// first. Only it may come back, whichever file holds it.
    #[test]
    fn test_regression_the_fuller_copy_comes_back_whichever_file_holds_it() {
        let first = seal(7, TfIndex::M5, DAY + 36_000, 5);
        let mut amended = seal(7, TfIndex::M5, DAY + 36_000, 6);
        amended.state.close = 101.0;
        // Same id and time on another segment and timeframe: other candles.
        let segment = BufferedSeal::new(7, 2, TfIndex::M5, first.state, Feed::Dhan);
        let frame = BufferedSeal::new(7, 1, TfIndex::M1, first.state, Feed::Dhan);
        for (older, newer) in [(FILES[0], FILES[1]), (FILES[1], FILES[0])] {
            let recent = TestDir::new();
            let old = encode(&[first, segment, frame]);
            std::fs::write(recent.path().join(older), old).expect("older file");
            std::fs::write(recent.path().join(newer), encode(&[amended])).expect("newer file");
            let (bytes, found) = intact_records(recent.path());
            assert_eq!(found.candles, 3, "newer copy in {newer}");
            let record = |seal: &BufferedSeal| encode(std::slice::from_ref(seal));
            let back: Vec<&[u8]> = bytes.chunks_exact(SEAL_SPILL_RECORD_SIZE).collect();
            for expected in [&amended, &segment, &frame] {
                assert!(back.contains(&record(expected).as_slice()), "{newer}");
            }
        }
    }

    /// The program restarts on the same machine boot, crashed or not, and the
    /// power goes seconds later, before the first rows reached the disk.
    #[test]
    fn test_regression_a_cut_soon_after_a_program_restart_loses_no_candle() {
        for stop in [unclean, clean] {
            let recent = TestDir::new();
            let spill = TestDir::new();
            let now = Instant::now();
            let boot = |previous, id| prepare(recent.path(), spill.path(), previous, Some(id), 0);
            boot(clean(), "boot-1").expect("first start");
            // Three processes in the one machine boot, each keeping a candle.
            for minute in 0..3_u32 {
                let mut pair = RecentPair::new(recent.path().to_path_buf(), now);
                let kept = seal(9, TfIndex::M5, DAY + 36_000 + minute * 300, 5);
                pair.append(&encode(&[kept]), now);
                drop(pair);
                if minute < 2 {
                    let again = boot(stop(), "boot-1").expect("program restart");
                    assert_eq!(again, Restored::default(), "nothing is written again yet");
                    assert!(spill_files(spill.path()).is_empty());
                }
            }
            let restored = boot(unclean(), "boot-2").expect("after the cut");
            assert_eq!(restored.candles, 3);
            assert_eq!(restored.range, Some((DAY + 36_000, DAY + 36_600)));
            assert_eq!(spill_files(spill.path()).len(), 1);
            assert!(!recent.path().join(PREVIOUS_FILE).exists(), "put back once");
        }
    }

    /// The earlier process's candles go once their rows are on disk, and at
    /// once when the copy is dropped for a hole.
    #[test]
    fn test_previous_candles_are_dropped_after_the_window_and_on_a_reset() {
        let recent = TestDir::new();
        let previous = recent.path().join(PREVIOUS_FILE);
        let now = Instant::now();
        let window = Duration::from_secs(FILE_COVERS_SECS);
        std::fs::write(&previous, b"kept").expect("previous");
        let mut pair = RecentPair::new(recent.path().to_path_buf(), now);
        pair.drop_previous_if_due(now + window - Duration::from_secs(1));
        assert!(previous.exists());
        pair.drop_previous_if_due(now + window);
        assert!(!previous.exists());

        std::fs::write(&previous, b"kept").expect("previous");
        pair.reset(None);
        assert!(!previous.exists(), "a hole drops both");
    }

    #[test]
    fn test_machine_went_down_needs_an_unclean_stop_and_another_boot() {
        assert!(machine_went_down(unclean(), Some("a"), Some("b")));
        assert!(
            !machine_went_down(unclean(), Some("a"), Some("a")),
            "crash only"
        );
        assert!(!machine_went_down(clean(), Some("a"), Some("b")));
        assert!(machine_went_down(unclean(), None, None), "no boot id");
        assert!(machine_went_down(
            PreviousUnwritten::Unreadable,
            None,
            Some("b")
        ));
    }

    #[test]
    fn a_clean_stop_writes_nothing_again() {
        let recent = TestDir::new();
        let spill = TestDir::new();
        let now = Instant::now();
        let mut pair = RecentPair::new(recent.path().to_path_buf(), now);
        pair.append(&encode(&[seal(1, TfIndex::M1, DAY + 36_000, 5)]), now);
        drop(pair);
        let restored = prepare(recent.path(), spill.path(), clean(), Some("b"), 0).expect("boot");
        assert_eq!(restored, Restored::default());
        assert!(spill_files(spill.path()).is_empty());
        assert!(!recent.path().join(FILES[0]).exists());
    }

    /// Whenever the cut comes, everything of the last `FILE_COVERS_SECS` is
    /// still kept, and what is kept stays bounded to two files' worth.
    #[test]
    fn the_two_files_always_cover_the_window() {
        let recent = TestDir::new();
        let t0 = Instant::now();
        let mut pair = RecentPair::new(recent.path().to_path_buf(), t0);
        for minute in 0..20u32 {
            let at = t0 + Duration::from_secs(u64::from(minute) * 60);
            pair.append(
                &encode(&[seal(1, TfIndex::M1, DAY + 36_000 + minute * 60, 1)]),
                at,
            );
            let (_, kept) = intact_records(recent.path());
            let (first, last) = kept.range.expect("kept");
            assert_eq!(last, DAY + 36_000 + minute * 60);
            let covered = u64::from(last - first);
            assert!(
                covered >= FILE_COVERS_SECS.min(u64::from(minute) * 60) && kept.candles <= 5,
                "minute {minute}: {covered} s, {} candles",
                kept.candles
            );
        }
    }

    #[test]
    fn a_failed_write_drops_everything_kept() {
        let recent = TestDir::new();
        let now = Instant::now();
        let mut pair = RecentPair::new(recent.path().to_path_buf(), now);
        let one = encode(&[seal(1, TfIndex::M1, DAY + 36_000, 1)]);
        pair.append(&one, now);
        // The second file's name is a folder: the hand-over cannot open it.
        std::fs::create_dir(recent.path().join(FILES[1])).expect("block");
        pair.append(&one, now + Duration::from_secs(FILE_COVERS_SECS));
        assert!(pair.failing && pair.open.is_none());
        assert!(!recent.path().join(FILES[0]).exists());
    }

    /// A commit that did not fit the queue drops what was waiting too: an
    /// older copy kept without its newer one could overwrite it.
    #[test]
    fn a_missed_commit_drops_what_was_waiting() {
        let recent = TestDir::new();
        let (tx, rx) = bounded(4);
        let old = encode(&[seal(1, TfIndex::M1, DAY + 36_000, 1)]);
        tx.send(old.clone()).expect("queued");
        tx.send(old).expect("queued");
        MISSED.store(true, Ordering::Release);
        drop(tx);
        run(
            &rx,
            RecentPair::new(recent.path().to_path_buf(), Instant::now()),
        );
        assert_eq!(intact_records(recent.path()).1, Restored::default());
    }

    /// Not started in this test binary, so this is the no-op arm; the source
    /// scan pins the two places that must call it.
    #[test]
    fn test_note_committed_is_called_after_both_kinds_of_commit() {
        note_committed(&[seal(1, TfIndex::M1, DAY + 36_000, 1)]);
        let absorption = include_str!("seal_absorption.rs");
        assert!(absorption.contains("crate::seal_recent::note_committed(committed);"));
        let task = include_str!("seal_writer_task.rs");
        assert!(task.contains("crate::seal_recent::note_committed(&self.batch);"));
    }

    /// The start reads the previous process's answer, and puts candles back
    /// before the saver drains the spill folder.
    #[test]
    fn test_start_at_boot_runs_between_the_previous_answer_and_the_saver() {
        let main = include_str!("../../app/src/main.rs");
        let published = main.find("publish_previous_unwritten(").expect("publish");
        let started = main.find("seal_recent::start_at_boot(").expect("start");
        let looped = main.find("run_seal_writer_loop(runner").expect("loop");
        assert!(published < started && started < looped);
    }
}
