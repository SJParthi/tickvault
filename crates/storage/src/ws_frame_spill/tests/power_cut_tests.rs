//! One power cut, end to end (2026-12-24, promise R7).
//!
//! `chaos_wal_real_sigkill.rs` kills a process: the kernel's memory survives,
//! so it says nothing about the syncs. A power cut keeps only what was synced.
//! A test cannot cut the power, so this one runs the production writer loop
//! and the production sync pass ([`WalSyncer::serve`]) and writes down, at
//! every pass, how much of each segment and which file names that pass forced
//! down. It then builds the folder a cut would leave from those notes alone
//! and replays it.
//!
//! Honest limits: a sync that returned is taken as on the device (a drive that
//! lies about it is not modelled), and the file change is the idle seal's, not
//! the 128 MiB one; both close through `finalise_segment` and open through
//! `open_segment_tracked`.
//!
//! A child of `ws_frame_spill::tests`, kept in its own file so the parent
//! stays under its size pin; it reuses the parent's test helpers (`tmp_dir`,
//! `wal_files_in`, `wm_seq`, `replay_unguarded`, `FSYNC_ENV_LOCK`).

use super::*;
use crate::wal_applied_watermark::{AppliedWatermark, WATERMARK_DURABILITY_LAG_SECS};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard};

/// Room for a loaded test machine between a sync falling due and running.
const SCHEDULING_SLACK: Duration = Duration::from_secs(2);
/// How long any one step may take before the test calls it stuck.
const STEP_TIMEOUT: Duration = Duration::from_secs(20);

/// What the device holds: per segment the length its last sync covered, and
/// the file names the last folder sync covered.
#[derive(Default)]
struct Device {
    synced_len: BTreeMap<PathBuf, u64>,
    names: BTreeSet<PathBuf>,
    slowest_pass: Duration,
    /// The device stopped answering: no further pass runs.
    dead: bool,
}

fn device(d: &Mutex<Device>) -> MutexGuard<'_, Device> {
    d.lock().unwrap_or_else(|p| p.into_inner())
}

/// The `wal-syncer` thread body with a notebook: the same wait and the same
/// `serve`, plus what each pass covered. Lengths are read BEFORE the pass, so
/// a note can only be too small, never too large.
///
/// A pass with nothing due is not run (`serve` would do nothing): a request
/// arriving between the reads below and such a pass would be served with no
/// note, and the writer, told nothing, would never ask for that batch again.
fn recording_syncer(syncer: &WalSyncer, dir: &Path, notes: &Mutex<Device>) {
    while !syncer.stop.load(Ordering::Acquire) {
        let _woken_or_timed_out = syncer.wake_rx.recv_timeout(WAL_WRITER_STOP_POLL);
        let mut d = device(notes);
        if d.dead {
            continue;
        }
        let folder_due = syncer.dir_due.load().is_some();
        let open_due = syncer.due.load(Ordering::SeqCst);
        if !folder_due && !open_due && syncer.closed_rx.is_empty() {
            continue;
        }
        let open = syncer.current.load_full();
        let names = wal_files_in(dir);
        let open_len = open.as_ref().map_or(0, |f| f.metadata().unwrap().len());

        let started = Instant::now();
        syncer.serve();
        d.slowest_pass = d.slowest_pass.max(started.elapsed());

        if folder_due {
            d.names.extend(names.iter().cloned());
        }
        // Segments close in name order and are never written again.
        let closed = syncer.closed_synced.load(Ordering::SeqCst) as usize;
        for path in wal_files_in(dir).into_iter().take(closed) {
            let len = std::fs::metadata(&path).unwrap().len();
            d.synced_len.insert(path, len);
        }
        // The open segment, only if it was the same one all through the pass.
        let after = syncer.current.load_full();
        let same = matches!((&open, &after), (Some(a), Some(b)) if Arc::ptr_eq(a, b));
        if open_due
            && same
            && let Some(path) = names.last()
        {
            let len = d.synced_len.entry(path.clone()).or_insert(0);
            *len = (*len).max(open_len);
        }
    }
}

/// Stops both threads when the test body ends, by a failed check too: the
/// scope would otherwise wait for them for ever.
struct StopThreads<'a>(&'a WsFrameSpill);

impl Drop for StopThreads<'_> {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Release);
        self.0.syncer.request_stop();
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + STEP_TIMEOUT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn payload(seq: u64) -> Vec<u8> {
    let mut p = vec![0xC5; 120];
    p[..8].copy_from_slice(&seq.to_le_bytes());
    p
}

/// How one file whose last bytes were not synced looks after the cut.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Tail {
    /// Cut to the last synced length.
    Cut,
    /// The new length survived and the bytes did not: zeros.
    Zeros,
    /// As `Cut`, and a file whose name was never synced is not there.
    CutAndUnsyncedNamesGone,
}

/// Builds the folder a power cut leaves from the device's notes alone.
fn folder_after_cut(live: &Path, d: &Device, tail: Tail) -> PathBuf {
    let copy = tmp_dir(&format!("power-cut-{tail:?}"));
    for path in wal_files_in(live) {
        if tail == Tail::CutAndUnsyncedNamesGone && !d.names.contains(&path) {
            continue;
        }
        let mut bytes = std::fs::read(&path).unwrap();
        let kept = d.synced_len.get(&path).map_or(0, |&l| l as usize);
        match tail {
            Tail::Zeros => bytes[kept..].fill(0),
            Tail::Cut | Tail::CutAndUnsyncedNamesGone => bytes.truncate(kept),
        }
        std::fs::write(copy.join(path.file_name().unwrap()), bytes).unwrap();
    }
    copy
}

/// Saves the bookmark through the production persist path: `old` was
/// acknowledged a full durability lag before the cut, `newest` (messages the
/// device may not even hold) an instant before it.
fn save_bookmark(dir: &Path, old: u64, newest: u64) {
    let wm = AppliedWatermark::new_for_tests();
    wm.bind(dir);
    let first_ack = 1_000_000_000;
    wm.note_ticks_acked(old);
    wm.note_depth_acked(old);
    wm.persist_at(first_ack);
    wm.note_ticks_acked(newest);
    wm.note_depth_acked(newest);
    wm.persist_at(first_ack + WATERMARK_DURABILITY_LAG_SECS * 1_000_000_000);
}

/// A power cut loses only messages younger than the sync interval plus the
/// time the sync takes; everything older comes back, once and in order, and
/// the saved bookmark skips none of the messages it had no right to skip.
///
/// Bite: remove the `maybe_sync_segment` call from the writer's idle arm and
/// the last messages before the quiet spell are never synced, so they are
/// missing here. Persist the live watermark instead of the lagged one and the
/// bookmark half fails.
#[test]
fn test_power_cut_loses_only_the_last_sync_interval() {
    let _env = FSYNC_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let interval = Duration::from_millis(WAL_FSYNC_INTERVAL_MS_DEFAULT);
    assert_eq!(resolve_wal_fsync_interval(), Some(interval), "setup");

    let (spill, rx) = WsFrameSpill::new_with_held_writer_for_test(64);
    let dir = spill.wal_dir.clone();
    let syncer = &spill.syncer;
    let notes = Mutex::new(Device::default());
    // Every message with the instant it was handed to the log.
    let mut sent: Vec<(u64, Instant)> = Vec::new();

    let first_file: Vec<u64> = (0..20).map(wm_seq).collect();
    let before_quiet: Vec<u64> = (1_000..1_005).map(wm_seq).collect();
    let last_before_quiet: Vec<u64> = (1_005..1_015).map(wm_seq).collect();
    let after_quiet: Vec<u64> = (2_000..2_005).map(wm_seq).collect();
    let in_new_file: Vec<u64> = (3_000..3_005).map(wm_seq).collect();

    let (cut_at, window, copies) = thread::scope(|s| {
        let _stop = StopThreads(&spill);
        s.spawn(|| {
            writer_loop(
                &rx,
                &dir,
                RecordCounts {
                    persisted: &spill.persisted_total,
                    flushed: &spill.flushed_total,
                    drop_critical: &spill.drop_critical,
                },
                &spill.stop,
                &spill.queued_bytes,
                &spill.abort_drain,
                syncer,
            )
            .unwrap();
        });
        s.spawn(|| recording_syncer(syncer, &dir, &notes));

        let mut send = |seqs: &[u64]| {
            for &seq in seqs {
                let out = spill.append_with_seq_at(
                    WsType::LiveFeed,
                    payload(seq),
                    seq,
                    WAL_RECEIPT_UNKNOWN_NANOS,
                    WalEndpoint::MainFeed,
                );
                assert_eq!(out, AppendOutcome::Spilled);
                sent.push((seq, Instant::now()));
            }
            let all = sent.len() as u64;
            wait_for("the batch to reach the kernel", || {
                spill.flushed_total.load(Ordering::SeqCst) >= all
            });
        };

        // The first file, closed by a file change.
        send(&first_file);
        crate::wal_idle_seal::request_idle_seal(&dir);
        wait_for("the closed file's last sync", || {
            syncer.closed_synced.load(Ordering::SeqCst) == 1
        });

        // The second file. Its last batch is sent only once the one before it is
        // synced, so nothing but the quiet spell's own sync can cover it.
        thread::sleep(interval);
        send(&before_quiet);
        wait_for("the sync of the batch before the last", || {
            let files = wal_files_in(&dir);
            let on_disk = std::fs::metadata(&files[1]).unwrap().len();
            device(&notes).synced_len.get(&files[1]) == Some(&on_disk)
        });
        send(&last_before_quiet);
        let quiet_from = Instant::now();
        // The quiet spell: exactly as long as the promise allows a message to
        // stay unsynced. One poll to notice the lull, one for the syncer.
        let window = loop {
            let allowed = interval
                + 2 * WAL_WRITER_STOP_POLL
                + device(&notes).slowest_pass
                + SCHEDULING_SLACK;
            if quiet_from.elapsed() > allowed {
                break allowed;
            }
            thread::sleep(Duration::from_millis(20));
        };

        // From here nothing more reaches the device: a batch in the second
        // file, a file change, and a batch in a third file, then the cut.
        device(&notes).dead = true;
        send(&after_quiet);
        crate::wal_idle_seal::request_idle_seal(&dir);
        wait_for("the second file change", || syncer.closed_rx.len() == 1);
        send(&in_new_file);

        let cut_at = Instant::now();
        let d = device(&notes);
        assert_eq!(
            syncer.closed_inline_fallbacks.load(Ordering::SeqCst),
            0,
            "setup: a sync the notes did not see"
        );
        let files = wal_files_in(&dir);
        assert_eq!(files.len(), 3, "setup: two file changes, {files:?}");
        assert!(
            d.names.contains(&files[0]) && d.names.contains(&files[1]),
            "a segment's name is on the device by the first pass after it opens"
        );
        assert!(!d.names.contains(&files[2]), "setup: the third name is not");
        let copies = [Tail::Cut, Tail::Zeros, Tail::CutAndUnsyncedNamesGone].map(|tail| {
            let copy = || folder_after_cut(&dir, &d, tail);
            (tail, copy(), copy())
        });
        (cut_at, window, copies)
    });

    // What must come back, by age alone.
    let old_enough: Vec<u64> = sent
        .iter()
        .filter(|(_, at)| cut_at.duration_since(*at) > window)
        .map(|(seq, _)| *seq)
        .collect();
    let up_to_the_quiet = [&first_file[..], &before_quiet[..], &last_before_quiet[..]].concat();
    assert_eq!(
        old_enough, up_to_the_quiet,
        "setup: the age rule covers everything up to the quiet spell"
    );

    let newest = sent.last().unwrap().0;
    let acked_long_ago = *first_file.last().unwrap();
    for (tail, plain, bookmarked) in copies {
        // No bookmark: everything old enough, in order, intact, and nothing
        // the device never held.
        let batch = replay_unguarded(&plain);
        let back: Vec<u64> = batch.frames.iter().map(|f| f.frame_seq).collect();
        assert_eq!(back, old_enough, "{tail:?}: messages lost in the cut");
        for f in &batch.frames {
            assert_eq!(f.frame, payload(f.frame_seq), "{tail:?}");
        }

        // With the bookmark: it may skip only what was acknowledged a full
        // durability lag before the cut.
        save_bookmark(&bookmarked, acked_long_ago, newest);
        let back: Vec<u64> = replay_unguarded(&bookmarked)
            .frames
            .iter()
            .map(|f| f.frame_seq)
            .collect();
        let skipped: Vec<u64> = old_enough
            .iter()
            .copied()
            .filter(|seq| !back.contains(seq))
            .collect();
        assert!(!skipped.is_empty(), "{tail:?}: the bookmark did nothing");
        assert!(
            skipped.iter().all(|&seq| seq <= acked_long_ago),
            "{tail:?}: the bookmark skipped messages acknowledged too recently: {skipped:?}"
        );

        let _ = std::fs::remove_dir_all(&plain);
        let _ = std::fs::remove_dir_all(&bookmarked);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
