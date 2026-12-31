//! Watches the two safe-log helper threads from OUTSIDE them (2026-12-24).
//!
//! The WAL writer thread publishes its own waiting line
//! (`tv_ws_frame_spill_queue_bytes`), so a frozen writer froze the number too
//! and it went on saying "empty". Neither the writer nor the `wal-syncer` was
//! among the watched workers. Nobody was told until the line was full.
//!
//! Now both leave a heartbeat (`HotTask::WalWriter`, `HotTask::WalSyncer`),
//! and the `tv-telemetry` thread, once a second, publishes the waiting bytes
//! itself and logs one coded `warn!` per episode when a helper stops.
//!
//! Log and screen only: `HOT-PATH-STALL-01` still watches the same three
//! tasks, because widening that page needs a dated owner quote (noise lock
//! §2.8). The waiting line in RECORDS is still published by the writer; the
//! bytes are the number that stays true when the writer is stuck.
//!
//! Cost: one clock read and one relaxed store per writer batch, on the writer
//! thread; a few atomic loads once a second on the telemetry thread. Nothing
//! on the socket read task or the frame drain.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use arc_swap::ArcSwapOption;
use tickvault_common::error_code::ErrorCode;
use tracing::{info, warn};

use crate::hot_path_telemetry::{
    HotTask, beat, busy_begin_at, busy_end_at, busy_seconds_at, heartbeat_age_at,
};

/// The writer wakes at least every `WAL_WRITER_STOP_POLL` (200 ms), so a
/// heartbeat this old means it is stuck in one disk write.
pub const WAL_WRITER_STUCK_SECS: f64 = 2.0;

/// One pass of the syncer longer than this is a disk that has stopped
/// answering, not a slow one.
pub const WAL_SYNCER_STUCK_SECS: f64 = 10.0;

/// The live writer's waiting-bytes counter; the newest writer wins.
static QUEUED_BYTES: ArcSwapOption<AtomicU64> = ArcSwapOption::const_empty();

/// The waiting-bytes counter of a new WAL writer, registered so the telemetry
/// thread can read it without asking the writer.
#[must_use]
pub fn register_queued_bytes() -> Arc<AtomicU64> {
    let counter = Arc::new(AtomicU64::new(0));
    // APPROVED: Arc::clone once per WAL writer, in its constructor (cold).
    QUEUED_BYTES.store(Some(Arc::clone(&counter)));
    counter
}

/// Bytes waiting for the newest WAL writer; `None` before the first one.
#[must_use]
pub fn queued_bytes_now() -> Option<u64> {
    QUEUED_BYTES
        .load()
        .as_ref()
        .map(|c| c.load(Ordering::Relaxed))
}

/// The WAL writer is about to look for its next record. O(1).
#[inline]
pub fn writer_beat() {
    beat(HotTask::WalWriter);
}

/// Runs one pass of the syncer with its busy time visible from outside.
pub fn watch_syncer(serve: impl FnOnce()) {
    busy_begin_at(HotTask::WalSyncer, Instant::now());
    serve();
    busy_end_at(HotTask::WalSyncer, Instant::now());
}

/// A change worth one log line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WatchEdge {
    /// The helper has been stuck for this many seconds.
    Stuck(HotTask, f64),
    /// It moves again.
    Moving(HotTask),
}

/// Edge latch for the two helpers. Pure.
#[derive(Debug, Default)]
pub struct WalWorkerWatch {
    writer_stuck: bool,
    syncer_stuck: bool,
    /// Cached gauge handle for `tv_ws_frame_spill_queue_bytes` (zero global
    /// state; preserves `metrics::with_local_recorder` isolation in tests).
    queue_bytes: Option<metrics::Gauge>,
}

impl WalWorkerWatch {
    /// Nothing stuck yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            writer_stuck: false,
            syncer_stuck: false,
            queue_bytes: None,
        }
    }

    /// Judges one second. `writer_age` is `None` when no writer ever ran.
    pub fn judge(&mut self, writer_age: Option<f64>, syncer_busy: f64) -> [Option<WatchEdge>; 2] {
        [
            edge(
                &mut self.writer_stuck,
                HotTask::WalWriter,
                writer_age.unwrap_or(0.0),
                WAL_WRITER_STUCK_SECS,
            ),
            edge(
                &mut self.syncer_stuck,
                HotTask::WalSyncer,
                syncer_busy,
                WAL_SYNCER_STUCK_SECS,
            ),
        ]
    }

    /// One second on the telemetry thread: publishes the waiting bytes and
    /// logs an edge. `stopping` (the process is shutting down) logs nothing.
    // TEST-EXEMPT: reads the process-wide heartbeats into the tested `judge`.
    pub fn publish(&mut self, now: Instant, stopping: bool) {
        let queued = queued_bytes_now();
        if let Some(bytes) = queued {
            // APPROVED: cast — a byte count far below 2^53, for a gauge.
            self.queue_bytes
                .get_or_insert_with(|| metrics::gauge!("tv_ws_frame_spill_queue_bytes"))
                .set(bytes as f64);
        }
        let edges = self.judge(
            heartbeat_age_at(HotTask::WalWriter, now),
            busy_seconds_at(HotTask::WalSyncer, now),
        );
        if stopping {
            return;
        }
        for e in edges.into_iter().flatten() {
            match e {
                WatchEdge::Stuck(task, secs) => warn!(
                    code = ErrorCode::WsSpill01WriterRespawn.code_str(),
                    source = "wal_helper_stuck",
                    helper = task.as_str(),
                    stuck_secs = secs,
                    waiting_bytes = queued.unwrap_or(0),
                    "a safe-log helper thread has stopped moving; messages are waiting \
                     in memory and would be missing from the safe log if the program \
                     were killed now. Check the disk."
                ),
                WatchEdge::Moving(task) => info!(
                    helper = task.as_str(),
                    "the safe-log helper thread is moving again"
                ),
            }
        }
    }
}

fn edge(stuck: &mut bool, task: HotTask, secs: f64, limit: f64) -> Option<WatchEdge> {
    let now_stuck = secs >= limit;
    if now_stuck == *stuck {
        return None;
    }
    *stuck = now_stuck;
    Some(if now_stuck {
        WatchEdge::Stuck(task, secs)
    } else {
        WatchEdge::Moving(task)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_judge_reports_each_helper_once_per_episode() {
        let mut w = WalWorkerWatch::new();
        assert_eq!(w.judge(None, 0.0), [None, None], "no writer yet");
        assert_eq!(w.judge(Some(1.9), 9.9), [None, None]);
        assert_eq!(
            w.judge(Some(2.0), 0.0),
            [Some(WatchEdge::Stuck(HotTask::WalWriter, 2.0)), None]
        );
        assert_eq!(w.judge(Some(60.0), 0.0), [None, None], "once");
        assert_eq!(
            w.judge(Some(0.1), 10.0),
            [
                Some(WatchEdge::Moving(HotTask::WalWriter)),
                Some(WatchEdge::Stuck(HotTask::WalSyncer, 10.0)),
            ]
        );
        assert_eq!(
            w.judge(Some(0.1), 0.0),
            [None, Some(WatchEdge::Moving(HotTask::WalSyncer))]
        );
    }

    /// The number comes from the counter the socket threads add to, so it is
    /// right while the writer never runs. Other tests in this binary start
    /// writers too, so the read goes through the handle first.
    #[test]
    fn test_register_queued_bytes_and_queued_bytes_now_need_no_writer() {
        let counter = register_queued_bytes();
        counter.fetch_add(4_096, Ordering::Relaxed);
        assert_eq!(counter.load(Ordering::Relaxed), 4_096);
        assert!(queued_bytes_now().is_some());
    }

    #[test]
    fn test_writer_beat_and_watch_syncer_leave_their_marks() {
        writer_beat();
        assert!(heartbeat_age_at(HotTask::WalWriter, Instant::now()).is_some());
        let mut ran = false;
        watch_syncer(|| ran = true);
        assert!(ran);
        assert!(heartbeat_age_at(HotTask::WalSyncer, Instant::now()).is_some());
    }

    #[test]
    fn test_publish_caches_queue_bytes_gauge_handle_across_calls() {
        struct GaugeRecorder {
            registrations: Arc<AtomicU64>,
            sets: Arc<AtomicU64>,
        }
        struct GaugeHandle(Arc<AtomicU64>);
        impl metrics::GaugeFn for GaugeHandle {
            fn increment(&self, _: f64) {}
            fn decrement(&self, _: f64) {}
            fn set(&self, _: f64) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        impl metrics::Recorder for GaugeRecorder {
            fn describe_counter(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_gauge(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_histogram(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn register_counter(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Counter {
                metrics::Counter::noop()
            }
            fn register_gauge(
                &self,
                key: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Gauge {
                if key.name() == "tv_ws_frame_spill_queue_bytes" {
                    self.registrations.fetch_add(1, Ordering::Relaxed);
                    metrics::Gauge::from_arc(Arc::new(GaugeHandle(Arc::clone(&self.sets))))
                } else {
                    metrics::Gauge::noop()
                }
            }
            fn register_histogram(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Histogram {
                metrics::Histogram::noop()
            }
        }

        let _counter = register_queued_bytes();
        let registrations = Arc::new(AtomicU64::new(0));
        let sets = Arc::new(AtomicU64::new(0));
        let recorder = GaugeRecorder {
            registrations: Arc::clone(&registrations),
            sets: Arc::clone(&sets),
        };
        let mut watch = WalWorkerWatch::new();
        let now = Instant::now();
        metrics::with_local_recorder(&recorder, || {
            watch.publish(now, true);
            watch.publish(now, true);
            watch.publish(now, true);
        });
        assert_eq!(
            registrations.load(Ordering::Relaxed),
            1,
            "gauge handle must be resolved once per WalWorkerWatch"
        );
        assert_eq!(
            sets.load(Ordering::Relaxed),
            3,
            "each publish call must update the cached gauge handle"
        );
    }

    /// The three hooks the watch depends on, and the page it must not widen.
    #[test]
    fn the_wal_threads_and_the_telemetry_thread_are_wired() {
        let spill = include_str!("ws_frame_spill.rs");
        assert!(spill.contains("wal_worker_watch::register_queued_bytes()"));
        assert!(spill.contains("wal_worker_watch::writer_beat()"));
        assert!(spill.contains("wal_worker_watch::watch_syncer("));
        let telemetry = include_str!("hot_path_telemetry.rs");
        assert!(telemetry.contains("wal_watch.publish(now, is_shutting_down())"));
        for task in crate::hot_path_telemetry::WATCHED_TASKS {
            assert!(!matches!(task, HotTask::WalWriter | HotTask::WalSyncer));
        }
    }
}
