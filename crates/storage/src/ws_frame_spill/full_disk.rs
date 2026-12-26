//! What the WAL writer does while the disk is full, and the folder sync of a
//! new segment (2026-12-24). Kept out of `ws_frame_spill.rs` so the parent
//! stays under its size pin.
//!
//! # A full disk no longer empties the queue
//!
//! Until 2026-12-24 a failed flush dropped the segment buffer and moved on to
//! the next batch, so a disk that was full for a minute lost the WAL copy of
//! every frame of that minute while the queue, which holds minutes of frames,
//! stood almost empty. `BufWriter` keeps the bytes a failed flush did not
//! write, and the next flush continues where it stopped, so on a full disk the
//! writer now waits and flushes the SAME buffer again. New frames wait in the
//! queue; past its slots or its byte budget `append` refuses and counts them,
//! as it always did.
//!
//! Honest limits: a batch larger than the 256 KiB buffer flushes inside
//! `write_record`, and a failure there still drops the buffer (counted). Any
//! error other than a full disk, and any failure once a stop is requested,
//! takes the old path.

use std::cell::Cell;
use std::io::{BufWriter, Error, ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use crossbeam_channel::Receiver;
use tickvault_common::error_code::ErrorCode;
use tracing::{debug, error};

/// Attempts between two log lines while the disk stays full: about one line a
/// minute at the writer's 50 ms retry pause.
const LOG_EVERY_ATTEMPTS: u64 = 1_200;

thread_local! {
    /// Set by the WAL writer thread when its most recent segment open or
    /// `write_record` failed with an unwritable-disk error (`ENOSPC`/`EROFS`/
    /// `EACCES`/`EDQUOT`), so `writer_loop` can exit cleanly on shutdown
    /// instead of spinning through the queue creating 0-byte `.wal` files.
    static LAST_IO_UNWRITABLE: Cell<bool> = const { Cell::new(false) };
}

/// Records whether the writer thread's latest open/write I/O error is an
/// unwritable-disk condition.
pub(super) fn note_open_error(err: Option<&Error>) {
    LAST_IO_UNWRITABLE.with(|flag| flag.set(err.is_some_and(is_unwritable_on_stop)));
}

/// Returns and clears the writer thread's unwritable-disk latch.
pub(super) fn take_open_unwritable() -> bool {
    LAST_IO_UNWRITABLE.with(|flag| flag.replace(false))
}

/// Whether `err` means the volume (or this user's share of it) has no space.
fn is_disk_full(err: &Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded
    )
}

/// Whether `err` indicates a persistent unwritable-disk condition (`ENOSPC`,
/// `EDQUOT`, `EROFS`, `EACCES`) where spinning during shutdown (`stop == true`)
/// would only create 0-byte segments and burn the stop deadline.
pub(super) fn is_unwritable_on_stop(err: &Error) -> bool {
    if matches!(
        err.kind(),
        ErrorKind::StorageFull
            | ErrorKind::QuotaExceeded
            | ErrorKind::ReadOnlyFilesystem
            | ErrorKind::PermissionDenied
    ) {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        return matches!(
            code,
            libc::ENOSPC | libc::EDQUOT | libc::EROFS | libc::EACCES
        );
    }
    false
}

/// Best-effort removes a newly opened WAL segment that failed its first flush
/// with 0 bytes on disk so a full/unwritable disk never leaves empty `.wal` litter.
pub(super) fn unlink_empty_segment(path: Option<&Path>, on_disk_bytes: u64) {
    if on_disk_bytes == 0
        && let Some(p) = path
    {
        drop(std::fs::remove_file(p));
    }
}

/// Checks `path` after discarding a failed writer and unlinks it if it is a
/// regular 0-byte file so a failed first flush leaves no empty `.wal` litter.
pub(super) fn unlink_if_empty_segment(path: Option<&Path>) {
    if let Some(p) = path
        && let Ok(meta) = std::fs::symlink_metadata(p)
        && meta.file_type().is_file()
    {
        unlink_empty_segment(Some(p), meta.len());
    }
}

/// Chaos H1: abandons remaining queued records cleanly when shutdown (`stop`)
/// encounters a persistent unwritable-disk error (`ENOSPC`/`EROFS`/`EACCES`),
/// accounting every abandoned frame via `drop_critical`, `wal_frame_fate`,
/// `queued_bytes`, and `WAL_SPILL_SHUTDOWN_INCOMPLETE_COUNTER`.
pub(super) fn abandon_unwritable_on_stop(
    rx: &Receiver<super::WalRecord>,
    drop_critical: &AtomicU64,
    queued_bytes: &AtomicU64,
    stage: &'static str,
) {
    let fate = crate::wal_frame_fate::frame_fate();
    let mut abandoned: u64 = 0;
    let mut released_bytes: u64 = 0;
    // O(1) EXEMPT: begin — once at writer shutdown on unwritable disk, bounded by channel capacity
    for r in rx.try_iter() {
        released_bytes = released_bytes.saturating_add(r.frame.len() as u64);
        let _fate = fate.note_lost(r.frame_seq, r.ws_type);
        abandoned = abandoned.saturating_add(1);
    }
    // O(1) EXEMPT: end
    if released_bytes > 0 {
        let _previous = queued_bytes.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            Some(cur.saturating_sub(released_bytes))
        });
    }
    if abandoned > 0 {
        drop_critical.fetch_add(abandoned, Ordering::Relaxed);
        metrics::counter!(super::WAL_SPILL_SHUTDOWN_INCOMPLETE_COUNTER).increment(abandoned);
    }
    error!(
        code = ErrorCode::WsSpill01WriterRespawn.code_str(),
        stage,
        abandoned,
        "WAL spill writer stopping immediately on unwritable disk — abandoned remaining queued frames instead of spinning"
    );
}

pub(super) fn abandon_on_stop(
    rx: &Receiver<super::WalRecord>,
    drop_critical: &AtomicU64,
    queued_bytes: &AtomicU64,
    stage: &'static str,
) {
    abandon_unwritable_on_stop(rx, drop_critical, queued_bytes, stage);
}

/// Flushes `w`. While the disk is full it waits `pause`, calls `waiting` and
/// flushes the same buffer again, until the flush lands, another error comes
/// back, or `stop` is set. WAL writer thread only.
pub(super) fn flush_waiting_for_space<W: Write>(
    w: &mut BufWriter<W>,
    stop: &AtomicBool,
    pause: Duration,
    mut waiting: impl FnMut(),
) -> std::io::Result<()> {
    let mut attempts: u64 = 0;
    loop {
        match w.flush() {
            Err(err) if is_disk_full(&err) && !stop.load(Ordering::Acquire) => {
                metrics::counter!("tv_ws_frame_spill_write_errors_total", "stage" => "flush")
                    .increment(1);
                // The minute row counts what the counter above counts, or a
                // disk full for minutes reads as minutes with no failed write.
                crate::host_capacity_minute::wal_health::note_wal_write_error();
                if attempts.is_multiple_of(LOG_EVERY_ATTEMPTS) {
                    error!(
                        code = ErrorCode::WsSpill01WriterRespawn.code_str(),
                        stage = "flush_disk_full",
                        attempts,
                        error = %err,
                        "WAL spill writer: the disk is full — the batch is kept and retried, \
                         and new frames wait in the queue until there is space"
                    );
                }
                attempts = attempts.saturating_add(1);
                // Keep the WAL writer watchdog heartbeat fresh during controlled
                // full-disk waits so ENOSPC recovery never false-trips WAL_WRITER_STUCK_SECS.
                crate::wal_worker_watch::writer_beat();
                waiting();
                std::thread::sleep(pause);
            }
            done => return done,
        }
    }
}

/// Hard per-segment CPU DoS ceiling on total bytes CRC32-verified by
/// `resync_from` across a single WAL segment (128 MiB).
pub(super) const RESYNC_MAX_VERIFY_BUDGET_BYTES: usize = 128 * 1024 * 1024;

/// Deducts `bytes` from the remaining resync CRC32 verification budget.
/// Returns `false` (and zeroes the budget) when `bytes` would exceed remaining
/// budget so `resync_from` stops in bounded time rather than hashing quadratically.
pub(super) fn consume_resync_budget(budget: &mut usize, bytes: usize) -> bool {
    if *budget < bytes {
        *budget = 0;
        return false;
    }
    *budget -= bytes;
    true
}

/// Computes `(lo, hi)` sequence bounds for capture-ordered WAL segments in a
/// single O(N) backward pass.
///
/// Each segment's upper bound `hi` is the next **non-zero** successor's first
/// sequence minus one (skipping empty / unreadable `0`-seq segments in between
/// so an empty successor never blinds its predecessor). Segments with `lo == 0`
/// themselves remain un-skippable and un-prunable because callers require
/// `lo > 0`.
pub(super) fn segment_bounds(
    paths: &[std::path::PathBuf],
    read_first: fn(&Path) -> u64,
) -> Vec<(u64, Option<u64>)> {
    // O(1) EXEMPT: begin — cold boot replay / prune pass, one header read per segment
    let firsts: Vec<u64> = paths.iter().map(|p| read_first(p)).collect(); // APPROVED: cold boot/prune
    let mut bounds: Vec<(u64, Option<u64>)> = vec![(0, None); firsts.len()]; // APPROVED: cold boot/prune
    let mut next_nonzero: Option<u64> = None;
    for idx in (0..firsts.len()).rev() {
        let lo = firsts[idx];
        let hi = next_nonzero.and_then(|n| n.checked_sub(1));
        bounds[idx] = (lo, hi);
        if lo > 0 {
            next_nonzero = Some(lo);
        }
    }
    // O(1) EXEMPT: end
    bounds
}

/// Syncs the WAL folder so a new segment's name survives a power cut. Runs on
/// the `wal-syncer` thread: on the writer (until 2026-12-24) a slow device
/// stopped the queue at every rotation, and a failure was reported by nothing.
/// A folder that is gone, or a filesystem that cannot sync one, is not a
/// failure of the device.
pub(super) fn sync_wal_dir(dir: &Path) {
    report_dir_sync_result(dir, crate::seal_spill::sync_directory(dir));
}

/// Reports the outcome of syncing a WAL folder. Real I/O failures raise the
/// WAL lost high-water mark (via [`super::sync_failure_raises_lost_mark`],
/// which also increments `wal_health`'s sync-error counter) so spill rescues do
/// not defer to a segment whose directory entry may not survive a power cut.
// TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_wal_dir_sync_failure_raises_lost_mark_and_watermark_unlocks_fsync
pub(crate) fn report_dir_sync_result(dir: &Path, result: std::io::Result<()>) {
    let Err(err) = result else {
        return;
    };
    if is_sync_not_applicable(err.kind()) {
        debug!(dir = %dir.display(), error = %err, "WAL folder not synced");
        return;
    }
    metrics::counter!("tv_wal_fsync_errors_total").increment(1);
    super::sync_failure_raises_lost_mark();
    error!(
        code = ErrorCode::WsSpill01WriterRespawn.code_str(),
        stage = "fsync_dir",
        dir = %dir.display(),
        error = %err,
        "WAL folder sync FAILED after a new segment was created — a power cut before \
         the kernel writes the folder back could lose that segment's name"
    );
}

/// A missing folder has nothing to sync, and some filesystems refuse to sync
/// a folder at all.
fn is_sync_not_applicable(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::NotFound | ErrorKind::Unsupported | ErrorKind::InvalidInput
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Takes `room` bytes, then fails with `kind` until `failures_left` runs
    /// out, after which there is space for everything.
    struct FullDisk {
        written: Vec<u8>,
        room: usize,
        failures_left: usize,
        kind: ErrorKind,
    }

    impl Write for FullDisk {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.room == 0 {
                if self.failures_left > 0 {
                    self.failures_left -= 1;
                    return Err(self.kind.into());
                }
                self.room = usize::MAX;
            }
            let n = buf.len().min(self.room);
            self.written.extend_from_slice(&buf[..n]);
            self.room -= n;
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn buffered(failures: usize, kind: ErrorKind) -> BufWriter<FullDisk> {
        let mut w = BufWriter::with_capacity(
            64,
            FullDisk {
                written: Vec::new(),
                // Full in the MIDDLE of the buffer: a retry must continue there.
                room: 5,
                failures_left: failures,
                kind,
            },
        );
        w.write_all(b"frame-one|frame-two|")
            .expect("fits the buffer");
        w
    }

    #[test]
    fn test_regression_flush_waiting_for_space_loses_no_byte_on_a_full_disk() {
        let mut w = buffered(7, ErrorKind::StorageFull);
        let mut waits = 0;
        flush_waiting_for_space(&mut w, &AtomicBool::new(false), Duration::ZERO, || {
            waits += 1;
        })
        .expect("space came back");
        assert_eq!(waits, 7, "one wait per failed attempt");
        assert_eq!(
            w.get_ref().written,
            b"frame-one|frame-two|",
            "every byte once, in order"
        );
    }

    #[test]
    fn test_flush_waiting_for_space_gives_up_on_a_stop_or_another_error() {
        let mut w = buffered(usize::MAX, ErrorKind::StorageFull);
        let err = flush_waiting_for_space(&mut w, &AtomicBool::new(true), Duration::ZERO, || {
            panic!("a stopping writer never waits")
        })
        .expect_err("still full");
        assert_eq!(err.kind(), ErrorKind::StorageFull);

        let mut w = buffered(1, ErrorKind::Other);
        let err = flush_waiting_for_space(&mut w, &AtomicBool::new(false), Duration::ZERO, || {
            panic!("only a full disk is waited for")
        })
        .expect_err("a device error");
        assert_eq!(err.kind(), ErrorKind::Other);

        // A stop that arrives during the wait ends it.
        let stop = AtomicBool::new(false);
        let mut w = buffered(usize::MAX, ErrorKind::StorageFull);
        let mut waits = 0;
        let ended = flush_waiting_for_space(&mut w, &stop, Duration::ZERO, || {
            waits += 1;
            stop.store(waits == 3, Ordering::Release);
        });
        assert!(ended.is_err());
        assert_eq!(waits, 3);
    }

    #[test]
    fn test_sync_wal_dir_reports_only_a_real_failure() {
        assert!(is_sync_not_applicable(ErrorKind::NotFound));
        assert!(is_sync_not_applicable(ErrorKind::Unsupported));
        assert!(!is_sync_not_applicable(ErrorKind::PermissionDenied));
        assert!(!is_sync_not_applicable(ErrorKind::Other));
        sync_wal_dir(&std::env::temp_dir());
    }

    /// The minute row (`wal_health`) sees a full disk too: every failed
    /// attempt counts, the waiting line is sampled while the writer waits (it
    /// finishes no batch, so nothing else samples it), and a failed folder
    /// sync counts like any other.
    #[test]
    fn test_regression_a_full_disk_reaches_the_minute_row() {
        use crate::host_capacity_minute::wal_health::wal_health_totals;
        const FAILURES: usize = 1_000;
        let before = wal_health_totals().write_errors;
        let mut w = buffered(FAILURES, ErrorKind::StorageFull);
        flush_waiting_for_space(&mut w, &AtomicBool::new(false), Duration::ZERO, || {})
            .expect("space came back");
        assert!(wal_health_totals().write_errors >= before + FAILURES as u64);

        let parent = include_str!("../ws_frame_spill.rs");
        let wait = parent
            .split_once("full_disk::flush_waiting_for_space(")
            .and_then(|(_, rest)| rest.split_once("match flushed"))
            .expect("the writer's wait")
            .0;
        assert!(wait.contains("wal_health::note_wal_queue_depth("), "{wait}");
        let own = include_str!("full_disk.rs");
        let (sync, _) = own
            .split_once("fn sync_wal_dir(")
            .and_then(|(_, rest)| rest.split_once("fn is_sync_not_applicable("))
            .expect("the folder sync");
        assert!(
            sync.contains("sync_failure_raises_lost_mark()"),
            "folder sync failure must raise the WAL lost mark and count sync_errors: {sync}"
        );
    }

    /// The writer waits on a full disk, and the folder sync left it: both are
    /// wired in the parent.
    #[test]
    fn test_flush_waiting_for_space_and_sync_wal_dir_are_wired() {
        let parent = include_str!("../ws_frame_spill.rs");
        let body = |from: &str| {
            let at = parent.find(from).expect(from);
            let rest = &parent[at..];
            &rest[..rest.find("\n}\n").expect("end of the function")]
        };
        assert!(body("fn writer_loop(").contains("full_disk::flush_waiting_for_space("));
        assert!(body("fn open_segment_tracked(").contains("syncer.dir_due.store("));
        assert!(!body("fn open_new_segment(").contains("sync_"));
        let syncer = body("impl WalSyncer {");
        assert!(syncer.contains("full_disk::sync_wal_dir("));
    }

    #[test]
    fn test_wave42_chaos_c4_and_h1_seq_cap_and_unwritable_stop() {
        // Chaos C4: frame sequence ceiling never exceeds i64::MAX in both
        // next_frame_seq and seed_frame_seq_from_disk (verified without mutating
        // process-global WAL_FRAME_SEQ to i64::MAX).
        let cap_base = (i64::MAX as u64) >> super::super::PACKET_INDEX_BITS;
        let minted = super::super::mint_base(
            u64::MAX >> super::super::PACKET_INDEX_BITS,
            u64::MAX >> super::super::PACKET_INDEX_BITS,
            cap_base,
        );
        assert!(
            (minted << super::super::PACKET_INDEX_BITS) <= i64::MAX as u64,
            "minted base shifted back must stay <= i64::MAX"
        );
        let parent = include_str!("../ws_frame_spill.rs");
        let seed_fn = parent
            .split_once("pub fn seed_frame_seq_from_disk(")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .expect("seed_frame_seq_from_disk exists")
            .0;
        assert!(
            seed_fn.contains("(i64::MAX as u64) >> PACKET_INDEX_BITS"),
            "seed_frame_seq_from_disk must cap to i64::MAX >> PACKET_INDEX_BITS"
        );

        // Chaos H1: unwritable-on-stop error classification + empty segment unlink.
        assert!(is_unwritable_on_stop(&Error::from(ErrorKind::StorageFull)));
        assert!(is_unwritable_on_stop(&Error::from(
            ErrorKind::ReadOnlyFilesystem
        )));
        assert!(is_unwritable_on_stop(&Error::from(
            ErrorKind::PermissionDenied
        )));
        assert!(!is_unwritable_on_stop(&Error::from(ErrorKind::Interrupted)));

        let dir = std::env::temp_dir().join(format!(
            "tv-wave42-chaos-h1-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");

        let empty_seg = dir.join("ws-frames-00000000000000000001.wal");
        let nonempty_seg = dir.join("ws-frames-00000000000000000002.wal");
        std::fs::write(&empty_seg, b"").expect("write empty");
        std::fs::write(&nonempty_seg, b"payload").expect("write nonempty");
        unlink_if_empty_segment(Some(&empty_seg));
        unlink_if_empty_segment(Some(&nonempty_seg));
        assert!(!empty_seg.exists(), "0-byte segment must be unlinked");
        assert!(nonempty_seg.exists(), "non-empty segment must be kept");

        // Chaos H1: abandon_unwritable_on_stop accounts queued records via
        // drop_critical and releases queued_bytes.
        let (tx, rx) = crossbeam_channel::bounded(16);
        let queued_bytes = AtomicU64::new(0);
        let drop_critical = AtomicU64::new(0);
        for i in 0..5u64 {
            let frame = bytes::Bytes::from_static(b"1234567890");
            queued_bytes.fetch_add(frame.len() as u64, Ordering::Relaxed);
            tx.try_send(super::super::WalRecord {
                ws_type: super::super::WsType::LiveFeed,
                frame_seq: (i + 1) << super::super::PACKET_INDEX_BITS,
                received_at_nanos: 1,
                endpoint: super::super::WalEndpoint::MainFeed,
                frame,
            })
            .expect("enqueue");
        }
        abandon_unwritable_on_stop(&rx, &drop_critical, &queued_bytes, "test");
        assert_eq!(drop_critical.load(Ordering::Relaxed), 5);
        assert_eq!(queued_bytes.load(Ordering::Relaxed), 0);
        assert!(rx.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
