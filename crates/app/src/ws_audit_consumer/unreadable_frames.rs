//! One `feed_unreadable_frames` row per live main-feed message that was not
//! read to its end (24 December 2026), naming the message and the connection.
//!
//! The frame drain hands a row over right after it read the message
//! (`dhan_feed_stack::decode_day::note`); this task writes it.
//!
//! ## Cost
//!
//! A message that read cleanly pays one test in the caller and never comes
//! here. A faulty one pays a day check and one push into a queue whose slots
//! were all allocated at start: O(1), no allocation, never a wait. The queue
//! may take its own wake-up lock while the writer sleeps, as the live frame
//! ring does.
//!
//! ## Honest limits
//!
//! - At most [`UNREADABLE_ROWS_PER_DAY_MAX`] rows a day from one process (a new
//!   packet kind can appear in every message); a restart starts the count
//!   again. Past it the day's totals in `tick_conservation_audit` still count
//!   every message.
//! - A row not yet written when the process ends is lost, and a message read
//!   again from the write-ahead log adds none: the message is in the log
//!   either way.
//! - Live main-feed messages only; order-book sockets are switched off and
//!   have their own refusal counters.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_core::websocket::frame_ring::{FrameRingReceiver, FrameRingSender, frame_ring};
use tickvault_storage::feed_unreadable_frames_persistence::{
    UnreadableFrameRow, ensure_feed_unreadable_frames_table, write_feed_unreadable_frames,
};
use tracing::{error, warn};

use super::{FlushBackoff, flush_failed_note};

/// Most rows one process hands to its writer in one IST day.
pub(crate) const UNREADABLE_ROWS_PER_DAY_MAX: u64 = 5_000;

/// Rows waiting for the writer task.
const QUEUE_ROWS: usize = 1_024;

/// Rows kept in memory while QuestDB refuses them: two full days.
const PENDING_ROWS_MAX: usize = 10_000;

const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// What became of one offered row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Offered {
    /// On its way to the writer.
    Queued,
    /// The day already has its rows.
    OverCap,
    /// The queue was full, or the writer is gone.
    NotQueued,
}

/// The drain's side: the queue and the day's cap. One caller (the frame
/// drain) is assumed; a second could let a few rows past the cap.
pub(crate) struct UnreadableRecorder {
    tx: FrameRingSender<UnreadableFrameRow>,
    daily_cap: u64,
    day: AtomicI64,
    today: AtomicU64,
    over_cap: metrics::Counter,
    not_queued: metrics::Counter,
}

impl UnreadableRecorder {
    /// A recorder that hands at most `daily_cap` rows a day to `tx`.
    pub(crate) fn new(tx: FrameRingSender<UnreadableFrameRow>, daily_cap: u64) -> Self {
        Self {
            tx,
            daily_cap,
            day: AtomicI64::new(i64::MIN),
            today: AtomicU64::new(0),
            over_cap: metrics::counter!("tv_feed_unreadable_rows_total", "outcome" => "over_cap"),
            not_queued: metrics::counter!("tv_feed_unreadable_rows_total", "outcome" => "not_queued"),
        }
    }

    /// Hands one row over without waiting. O(1), no allocation; one log line
    /// on the day's first row past the cap. A row the queue refused does not
    /// use up the cap, so a burst cannot spend the day's rows on nothing.
    pub(crate) fn offer(&self, row: UnreadableFrameRow) -> Offered {
        let day = row.received_at_ist_nanos.div_euclid(NANOS_PER_DAY);
        if day > self.day.load(Ordering::Relaxed) {
            self.day.store(day, Ordering::Relaxed);
            self.today.store(0, Ordering::Relaxed);
        }
        let today = self.today.load(Ordering::Relaxed);
        if today >= self.daily_cap {
            self.over_cap.increment(1);
            if today == self.daily_cap {
                self.today.store(today.saturating_add(1), Ordering::Relaxed);
                warn!(
                    daily_cap = self.daily_cap,
                    connection_index = row.connection_index,
                    capture_seq = row.capture_seq,
                    "Dhan live feed: more messages could not be read to their end today than \
                     feed_unreadable_frames keeps by name; the rest are in the day's totals only"
                );
            }
            return Offered::OverCap;
        }
        if self.tx.try_send(row).is_err() {
            self.not_queued.increment(1);
            return Offered::NotQueued;
        }
        self.today.store(today.saturating_add(1), Ordering::Relaxed);
        Offered::Queued
    }
}

/// The process's recorder. Empty until the live lane starts its writer; the
/// drain reads it with one load.
pub(crate) static RECORDER: OnceLock<UnreadableRecorder> = OnceLock::new();

/// Installs the recorder and spawns its writer. A second call in one process
/// does nothing: the first writer already has the rows.
// TEST-EXEMPT: spawn wrapper; `offer`, `run_writer` and the storage calls are tested on their own.
pub(super) fn spawn_unreadable_frame_writer(questdb_cfg: &QuestDbConfig) {
    let (tx, rx) = frame_ring(QUEUE_ROWS);
    let recorder = UnreadableRecorder::new(tx, UNREADABLE_ROWS_PER_DAY_MAX);
    recorder.over_cap.increment(0);
    recorder.not_queued.increment(0);
    if RECORDER.set(recorder).is_err() {
        return;
    }
    let cfg = questdb_cfg.clone();
    tokio::spawn(async move {
        let keyed = Arc::new(AtomicBool::new(
            ensure_feed_unreadable_frames_table(&cfg).await,
        ));
        run_writer(rx, move |rows| {
            let (cfg, keyed) = (cfg.clone(), Arc::clone(&keyed));
            async move {
                // Never the write that would make QuestDB create the table
                // itself, without its key.
                if !keyed.load(Ordering::Acquire) {
                    anyhow::ensure!(
                        ensure_feed_unreadable_frames_table(&cfg).await,
                        "the feed_unreadable_frames table is not ready"
                    );
                    keyed.store(true, Ordering::Release);
                }
                write_feed_unreadable_frames(&cfg, &rows).await
            }
        })
        .await;
    });
}

/// The next row, or none when `retry_at` came first; and whether every sender
/// is gone.
async fn next_row(
    rx: &mut FrameRingReceiver<UnreadableFrameRow>,
    retry_at: Option<Instant>,
) -> (Option<UnreadableFrameRow>, bool) {
    let row = match retry_at {
        Some(at) => tokio::select! {
            row = rx.recv() => row,
            () = tokio::time::sleep_until(tokio::time::Instant::from_std(at)) => {
                return (None, false);
            }
        },
        None => rx.recv().await,
    };
    (row, row.is_none())
}

/// Writes queued rows with `save`, everything waiting in one request. Rows a
/// failed save left are kept and sent again after [`FlushBackoff`].
async fn run_writer<F, Fut>(mut rx: FrameRingReceiver<UnreadableFrameRow>, save: F)
where
    F: Fn(Vec<UnreadableFrameRow>) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let saved = metrics::counter!("tv_feed_unreadable_rows_total", "outcome" => "saved");
    let not_saved = metrics::counter!("tv_feed_unreadable_rows_total", "outcome" => "not_saved");
    saved.increment(0);
    not_saved.increment(0);
    let mut pending: Vec<UnreadableFrameRow> = Vec::new();
    let mut backoff = FlushBackoff::new();
    loop {
        let (mut next, closed) = next_row(&mut rx, backoff.wait_until(pending.len())).await;
        while let Some(row) = next {
            if pending.len() < PENDING_ROWS_MAX {
                pending.push(row);
            } else {
                not_saved.increment(1);
            }
            next = rx.try_recv();
        }
        if !pending.is_empty() && (closed || backoff.may_flush(Instant::now())) {
            let rows = u64::try_from(pending.len()).unwrap_or(u64::MAX);
            match save(pending.clone()).await {
                Ok(()) => {
                    saved.increment(rows);
                    pending.clear();
                    backoff.on_success();
                }
                Err(err) => {
                    let retry_in_secs = backoff.on_failure(Instant::now());
                    error!(
                        code = ErrorCode::AuditWs01EventWriteFailed.code_str(),
                        source = "feed_unreadable_frames",
                        pending = rows,
                        retry_in_secs,
                        ?err,
                        "feed_unreadable_frames: write failed; {}",
                        flush_failed_note(false, false, closed)
                    );
                    if closed {
                        not_saved.increment(rows);
                    }
                }
            }
        }
        if closed {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tickvault_common::feed::Feed;

    const DAY: i64 = 20_800;

    fn row(day: i64, capture_seq: u64) -> UnreadableFrameRow {
        UnreadableFrameRow {
            received_at_ist_nanos: day * NANOS_PER_DAY + 36_000 * 1_000_000_000,
            feed: Feed::Dhan,
            connection_index: 2,
            capture_seq,
            unreadable: 1,
            cut_short: 0,
            skipped: 0,
            bytes_lost: 16,
            message_bytes: 66,
            in_log: true,
        }
    }

    #[test]
    fn test_offer_stops_at_the_daily_cap_and_starts_again_the_next_day() {
        let (tx, mut rx) = frame_ring(8);
        let recorder = UnreadableRecorder::new(tx, 2);
        assert_eq!(recorder.offer(row(DAY, 1)), Offered::Queued);
        assert_eq!(recorder.offer(row(DAY, 2)), Offered::Queued);
        assert_eq!(recorder.offer(row(DAY, 3)), Offered::OverCap);
        assert_eq!(recorder.offer(row(DAY, 4)), Offered::OverCap);
        assert_eq!(recorder.offer(row(DAY + 1, 5)), Offered::Queued);
        assert_eq!(
            recorder.offer(row(DAY, 6)),
            Offered::Queued,
            "a clock stepped back does not start the count again"
        );
        assert_eq!(recorder.offer(row(DAY, 7)), Offered::OverCap);
        let queued: Vec<u64> = std::iter::from_fn(|| rx.try_recv())
            .map(|r| r.capture_seq)
            .collect();
        assert_eq!(queued, [1, 2, 5, 6]);
    }

    /// A full queue refuses at once and costs the day nothing: the cap is
    /// still there once the writer has caught up.
    #[test]
    fn test_offer_never_waits_for_a_full_or_closed_queue() {
        let (tx, mut rx) = frame_ring(1);
        let recorder = UnreadableRecorder::new(tx, 2);
        assert_eq!(recorder.offer(row(DAY, 1)), Offered::Queued);
        assert_eq!(recorder.offer(row(DAY, 2)), Offered::NotQueued);
        assert_eq!(recorder.offer(row(DAY, 3)), Offered::NotQueued);
        assert_eq!(rx.try_recv().map(|r| r.capture_seq), Some(1));
        assert_eq!(recorder.offer(row(DAY, 4)), Offered::Queued);
        assert_eq!(recorder.offer(row(DAY, 5)), Offered::OverCap);
        drop(rx);
        assert_eq!(recorder.offer(row(DAY + 1, 6)), Offered::NotQueued);
    }

    /// Every save `run_writer` made, as message numbers; the first `fail`
    /// saves are refused.
    async fn saves_of(rx: FrameRingReceiver<UnreadableFrameRow>, fail: usize) -> Vec<Vec<u64>> {
        let seen: Arc<Mutex<Vec<Vec<u64>>>> = Arc::default();
        let log = Arc::clone(&seen);
        run_writer(rx, move |rows| {
            let mut log = log.lock().expect("log");
            log.push(rows.iter().map(|r| r.capture_seq).collect());
            let refused = log.len() <= fail;
            async move {
                anyhow::ensure!(!refused, "refused");
                Ok(())
            }
        })
        .await;
        seen.lock().expect("log").clone()
    }

    #[tokio::test]
    async fn test_run_writer_sends_every_waiting_row_in_one_save() {
        let (tx, rx) = frame_ring(8);
        for seq in 1..=3 {
            tx.try_send(row(DAY, seq)).expect("room");
        }
        drop(tx);
        assert_eq!(saves_of(rx, 0).await, [vec![1, 2, 3]]);
    }

    /// A refused save keeps its rows: they go out again, with the later one,
    /// in the last save as the app stops.
    #[tokio::test]
    async fn test_run_writer_keeps_the_rows_of_a_refused_save() {
        let (tx, rx) = frame_ring(8);
        tx.try_send(row(DAY, 1)).expect("room");
        let feeder = async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            tx.try_send(row(DAY, 2)).expect("room");
            drop(tx);
        };
        let (saves, ()) = tokio::join!(saves_of(rx, 1), feeder);
        assert_eq!(saves, [vec![1], vec![1, 2]]);
    }
}
