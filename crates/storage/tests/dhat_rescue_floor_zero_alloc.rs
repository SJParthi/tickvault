//! DHAT zero-allocation ratchet for the queued-rescue floors (Z7) and the
//! durability-lag ring (Z8b), 2026-10-02.
//!
//! `hold_rescue_floor` runs on the frame drain whenever a batch is handed to
//! a rescue thread, and `release_rescue_floor` on that thread or on the
//! drain when the hand-off is refused. Both must stay atomics only: a
//! fixed table of compare-and-swaps, never a `Vec` or a lock. The lag ring
//! is touched once a second under the persist lock and is a fixed array; it
//! must never allocate after construction either, however many samples it
//! takes or however often it wraps.
//!
//! The full-table fallback (a counter and a range mark) is a cold arm and is
//! deliberately outside the measured window: every batch in the window
//! releases its floor before the next one holds.
//!
//! **Added 2026-10-12 (deep audit DA-12):** the free-space probe the same
//! rescue arm runs (`disk_health_watcher::probe_disk_free_bytes`) is one
//! `statvfs` call now, no longer a forked `df` process. Its one allocation is
//! the NUL-terminated copy of the path the kernel needs; the second window
//! below pins it at exactly one block per call (a fork plus a parsed `df`
//! output allocated far more).
//!
//! **Added 2026-12-24 (owner Quote 68 step 5):** `CopyDecisionLog::note`, which
//! the frame drain calls once per packet of a twice-subscribed contract, is a
//! push into a pre-sized buffer; the third window pins it at zero.

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use tickvault_storage::copy_decisions::{CopyDecisionLog, DayDecisions, decode, list_local_files};
use tickvault_storage::disk_health_watcher::{DiskHealthOutcome, probe_disk_free_bytes};
use tickvault_storage::wal_applied_watermark::{
    AppliedSink, DURABILITY_SAMPLE_SLOTS, DurabilityLag, applied_watermark,
};

mod dhat_support;

const BUDGET_BYTES: u64 = 0;
const BUDGET_BLOCKS: u64 = 0;

#[test]
#[allow(clippy::assertions_on_constants)] // APPROVED: this guard pins a relation between compile-time constants and is meant to fail when one is edited.
fn dhat_rescue_floor_and_durability_lag_are_zero_allocation() {
    let wm = applied_watermark();
    let lag: &'static mut DurabilityLag = Box::leak(Box::new(DurabilityLag::new()));
    let base: u64 = 1_780_000_000_000_000_000;
    let mut held = 0u64;

    let _profiler = dhat::Profiler::builder().testing().build();

    let (bytes, blocks) = dhat_support::measure_with_phantom_retry(
        BUDGET_BYTES,
        BUDGET_BLOCKS,
        || {},
        || {
            for i in 0..10_000_u64 {
                let sink = if i % 2 == 0 {
                    AppliedSink::Ticks
                } else {
                    AppliedSink::Depth
                };
                // Two batches queued at once, as with a rescue queue of 2.
                let a = wm.hold_rescue_floor(sink, base + i * 10, base + i * 10 + 5);
                let b = wm.hold_rescue_floor(sink, base + i * 10 + 6, base + i * 10 + 9);
                if a.is_some() && b.is_some() {
                    held += 1;
                }
                if let Some(f) = a {
                    wm.release_rescue_floor(f);
                }
                if let Some(f) = b {
                    wm.release_rescue_floor(f);
                }
                // One persist-tick sample per iteration, wrapping the ring
                // ~78 times; the jitter puts some samples inside the spacing
                // window, which refreshes the newest slot instead.
                let now = i * 1_000_000_000 - (i % 7) * 10;
                lag.record(now, i, i);
                std::hint::black_box(lag.durable_at(now, 60_000_000_000));
            }
        },
    );

    assert!(
        bytes == BUDGET_BYTES && blocks == BUDGET_BLOCKS,
        "the rescue floors / durability lag allocated {bytes} bytes / {blocks} blocks over \
         10,000 iterations. hold/release run on the frame drain's rescue arm and must stay \
         atomics only; the lag ring is a fixed array."
    );
    // Non-vacuity: the floors really were taken, and the ring really wrapped.
    assert!(held > 0, "the floors were held");
    assert!(10_000 > 2 * DURABILITY_SAMPLE_SLOTS, "the ring wrapped");

    // Second window: the statvfs free-space probe, one block per call.
    const PROBES: u64 = 1_000;
    let dir = std::env::temp_dir();
    let path_bytes = dir.as_os_str().len() as u64 + 1;
    let mut answered = 0u64;
    let (bytes, blocks) = dhat_support::measure_with_phantom_retry(
        PROBES * path_bytes,
        PROBES,
        || {},
        || {
            answered = 0;
            for _ in 0..PROBES {
                if matches!(probe_disk_free_bytes(&dir), DiskHealthOutcome::Ok { .. }) {
                    answered += 1;
                }
            }
        },
    );
    assert!(
        blocks <= PROBES && bytes <= PROBES * path_bytes,
        "the free-space probe allocated {bytes} bytes / {blocks} blocks over {PROBES} calls; \
         it must be one statvfs call with one path copy, never a child process"
    );
    assert_eq!(
        answered, PROBES,
        "statvfs answered every probe on the temp dir"
    );

    // Third window: the drain's per-packet copy decision. Three attempts stay
    // under the hand-off size, so the writer thread sleeps throughout.
    const NOTES: u64 = 10_000;
    let folder = dir.join(format!("tv-dhat-copy-decisions-{}", std::process::id()));
    let mut log = CopyDecisionLog::start(folder.clone(), "dhat");
    // Its thread opens the day's file at the start, which allocates: let that
    // finish before the window opens.
    for _ in 0..200 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        if list_local_files(&folder).is_ok_and(|files| !files.is_empty()) {
            break;
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(20));
    let mut noted = 0u64;
    let (bytes, blocks) = dhat_support::measure_with_phantom_retry(
        BUDGET_BYTES,
        BUDGET_BLOCKS,
        || {},
        || {
            for _ in 0..NOTES {
                log.note(base + noted, noted % 2 == 1);
                noted += 1;
            }
        },
    );
    assert!(
        bytes == BUDGET_BYTES && blocks == BUDGET_BLOCKS,
        "CopyDecisionLog::note allocated {bytes} bytes / {blocks} blocks over {NOTES} packets; it \
         runs on the frame drain and must stay a push into a pre-sized buffer"
    );
    // Non-vacuity: every verdict was recorded, none fell into a hole.
    log.close();
    let mut day = DayDecisions::default();
    for (_, file) in list_local_files(&folder).expect("listed") {
        day.add(&decode(&std::fs::read(file).expect("read")).expect("decoded"));
    }
    assert_eq!(day.len() as u64, noted);
    assert!(day.holes.is_empty());
    let _ = std::fs::remove_dir_all(&folder);
}
