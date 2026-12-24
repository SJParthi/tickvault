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

use std::io::{BufWriter, Error, ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tickvault_common::error_code::ErrorCode;
use tracing::{debug, error};

/// Attempts between two log lines while the disk stays full: about one line a
/// minute at the writer's 50 ms retry pause.
const LOG_EVERY_ATTEMPTS: u64 = 1_200;

/// Whether `err` means the volume (or this user's share of it) has no space.
fn is_disk_full(err: &Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded
    )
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
                waiting();
                std::thread::sleep(pause);
            }
            done => return done,
        }
    }
}

/// Syncs the WAL folder so a new segment's name survives a power cut. Runs on
/// the `wal-syncer` thread: on the writer (until 2026-12-24) a slow device
/// stopped the queue at every rotation, and a failure was reported by nothing.
/// A folder that is gone, or a filesystem that cannot sync one, is not a
/// failure of the device.
pub(super) fn sync_wal_dir(dir: &Path) {
    let Err(err) = crate::seal_spill::sync_directory(dir) else {
        return;
    };
    if is_sync_not_applicable(err.kind()) {
        debug!(dir = %dir.display(), error = %err, "WAL folder not synced");
        return;
    }
    metrics::counter!("tv_wal_fsync_errors_total").increment(1);
    crate::host_capacity_minute::wal_health::note_wal_sync_error();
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
        assert!(sync.contains("note_wal_sync_error()"), "{sync}");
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
}
