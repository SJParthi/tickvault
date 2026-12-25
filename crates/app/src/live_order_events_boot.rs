//! The `live_order_events` writer task (plan item LF-6b; table from LF-5).
//!
//! Started when `[live_fill] enabled` is set, even while no strategy engine
//! exists, so spill files a previous process left behind still drain.
//!
//! Order of work (the LF-5 review's requirement, pinned by a source scan
//! below): the table's ensure (CREATE + columns + DEDUP key) is awaited and
//! retried until it answers keyed, then the audit disk tier's drain is
//! started for this table, and only then is the ILP writer built. A row that
//! comes meanwhile goes straight to the disk tier (2026-12-24: it waited in
//! memory, so stopping the app with the database still down lost it).
//!
//! The writer appends each row (O(columns)) and flushes once a second or at
//! 256 pending rows; a failed flush goes to the audit disk tier inside the
//! writer. Cold path: a few rows per paper order, never per tick.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_storage::audit_spill::{AuditSpillTable, spawn_audit_spill_drain_once};
use tickvault_storage::live_order_events_persistence::{
    LiveOrderEvent, LiveOrderEventsWriter, ensure_live_order_events_table,
};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::live_fill::event_loss::note_event_rows_lost;

/// Rows that trigger a flush before the 1 s timer.
pub const LIVE_ORDER_EVENTS_FLUSH_ROWS: usize = 256;
/// The timed flush cadence, seconds.
const FLUSH_INTERVAL_SECS: u64 = 1;
/// Longest wait between two ensure attempts.
const ENSURE_RETRY_MAX_SECS: u64 = 60;

/// Between two looks of [`rows_saved`], milliseconds.
const SAVED_POLL_MILLIS: u64 = 100;

/// How the writer's flushes ended, for [`rows_saved`].
struct Flushes {
    /// Every finished flush, an empty one included.
    done: AtomicU64,
    /// Those that lost their rows: the database and the disk tier refused.
    lost: AtomicU64,
}

impl Flushes {
    const fn new() -> Self {
        Self {
            done: AtomicU64::new(0),
            lost: AtomicU64::new(0),
        }
    }

    /// Books one finished flush: the loss first, so whoever sees the flush
    /// sees its loss too.
    fn note(&self, stored: bool) {
        if !stored {
            self.lost.fetch_add(1, Ordering::Release);
        }
        self.done.fetch_add(1, Ordering::Release);
    }
}

static FLUSHES: Flushes = Flushes::new();

/// Flushes that lost their rows so far; read it BEFORE sending the rows that
/// [`rows_saved`] is then asked about.
pub(crate) fn flushes_lost() -> u64 {
    FLUSHES.lost.load(Ordering::Acquire)
}

/// Waits until every row sent on `tx` before the call is in the database or on
/// the disk tier, for at most `limit`; `false` when that was not seen (a flush
/// that lost rows since `lost_before`, a silent database, a writer that is
/// behind). For a sender that writes down that its row was stored.
pub(crate) async fn rows_saved(
    tx: &mpsc::Sender<LiveOrderEvent>,
    lost_before: u64,
    limit: Duration,
) -> bool {
    rows_saved_in(tx, &FLUSHES, lost_before, limit).await
}

/// [`rows_saved`] against given counters (the test seam). The writer takes
/// rows in order and appends each before it does anything else, so a flush
/// that ended after the channel was seen empty holds them all.
async fn rows_saved_in<T>(
    tx: &mpsc::Sender<T>,
    flushes: &Flushes,
    lost_before: u64,
    limit: Duration,
) -> bool {
    let end = tokio::time::Instant::now() + limit;
    let mut taken_at: Option<u64> = None;
    loop {
        // `done` first: a flush counted here has its loss counted too.
        let done = flushes.done.load(Ordering::Acquire);
        if flushes.lost.load(Ordering::Acquire) != lost_before {
            return false;
        }
        match taken_at {
            // Read again after the empty channel, never before it.
            None if tx.capacity() == tx.max_capacity() => {
                taken_at = Some(flushes.done.load(Ordering::Acquire));
            }
            Some(n) if done != n => return true,
            _ => {}
        }
        if tokio::time::Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(SAVED_POLL_MILLIS)).await;
    }
}

/// The next ensure retry delay: 2 s doubling, capped at 60 s. Pure, O(1).
#[must_use]
pub fn ensure_retry_secs(attempt: u32) -> u64 {
    2u64.saturating_mul(1u64 << attempt.min(6))
        .min(ENSURE_RETRY_MAX_SECS)
}

/// Spawns the writer task. Cold, once per process.
// TEST-EXEMPT: tokio spawn wrapper; the order of work is pinned by test_spawn_live_order_events_writer_ensures_and_drains_before_it_builds_the_writer and the retry delay by test_ensure_retry_secs_doubles_to_the_cap.
pub fn spawn_live_order_events_writer(
    questdb: QuestDbConfig,
    rx: mpsc::Receiver<LiveOrderEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run_live_order_events_writer(questdb, rx))
}

async fn run_live_order_events_writer(
    questdb: QuestDbConfig,
    mut rx: mpsc::Receiver<LiveOrderEvent>,
) {
    let keyed = async {
        let mut attempt: u32 = 0;
        while !ensure_live_order_events_table(&questdb).await {
            let wait = ensure_retry_secs(attempt);
            attempt = attempt.saturating_add(1);
            warn!(
                attempt,
                retry_in_secs = wait,
                "live_order_events: table not keyed yet; new rows are saved on disk"
            );
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
    };
    let mut on_disk =
        LiveOrderEventsWriter::disk_only(AuditSpillTable::LiveOrderEvents.default_dir());
    tokio::select! {
        () = save_until_closed(&mut rx, &mut on_disk) => {
            info!("live_order_events: channel closed before the table was keyed; rows are on disk");
            return;
        }
        () = keyed => {}
    }
    let _drain_spawned = spawn_audit_spill_drain_once(AuditSpillTable::LiveOrderEvents, &questdb);
    let mut writer = LiveOrderEventsWriter::new(&questdb);
    info!("live_order_events: writer running");
    let mut tick = tokio::time::interval(Duration::from_secs(FLUSH_INTERVAL_SECS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            row = rx.recv() => {
                let Some(row) = row else {
                    flush(&mut writer);
                    info!("live_order_events: channel closed; writer stopped");
                    return;
                };
                append(&mut writer, row);
                if writer.pending() >= LIVE_ORDER_EVENTS_FLUSH_ROWS {
                    flush(&mut writer);
                }
            }
            _ = tick.tick() => flush(&mut writer),
        }
    }
}

/// Saves each row that comes to `on_disk`, a [`LiveOrderEventsWriter::disk_only`]
/// writer, until every sender is gone. Safe to drop at its one wait: no row is
/// held across it. The timed flush is empty; it lets [`rows_saved`] see that
/// the row before it is on disk.
async fn save_until_closed(
    rx: &mut mpsc::Receiver<LiveOrderEvent>,
    on_disk: &mut LiveOrderEventsWriter,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(FLUSH_INTERVAL_SECS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            row = rx.recv() => {
                let Some(row) = row else {
                    return;
                };
                append(on_disk, row);
                while on_disk.pending() < LIVE_ORDER_EVENTS_FLUSH_ROWS
                    && let Ok(row) = rx.try_recv()
                {
                    append(on_disk, row);
                }
            }
            _ = tick.tick() => {}
        }
        flush(on_disk);
    }
}

/// Appends one row with its contract's facts; a refused row is counted.
fn append(writer: &mut LiveOrderEventsWriter, row: LiveOrderEvent) {
    let contract = crate::contract_facts::event_contract(&row);
    if let Err(err) = writer.append_with_contract(&row, contract.as_ref()) {
        note_event_rows_lost(1);
        error!(
            code = ErrorCode::Audit06OrderWriteFailed.code_str(),
            stage = "append",
            signal_id = row.signal_id,
            event = row.event.as_str(),
            ?err,
            "AUDIT-06: live_order_events row not appended (paper chain only)"
        );
    }
}

/// One synchronous flush, off the async worker on a multi-thread runtime.
fn flush(writer: &mut LiveOrderEventsWriter) {
    let rows = u64::try_from(writer.pending()).unwrap_or(u64::MAX);
    let mut run = || writer.flush();
    let result = if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread
    {
        tokio::task::block_in_place(run)
    } else {
        run()
    };
    FLUSHES.note(result.is_ok());
    if let Err(err) = result {
        // `Err` means the disk tier refused the whole batch too.
        note_event_rows_lost(rows);
        error!(
            code = ErrorCode::Audit06OrderWriteFailed.code_str(),
            stage = "flush",
            ?err,
            "AUDIT-06: live_order_events flush failed and the disk tier refused the rows"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ensure_retry_secs_doubles_to_the_cap() {
        assert_eq!(ensure_retry_secs(0), 2);
        assert_eq!(ensure_retry_secs(1), 4);
        assert_eq!(ensure_retry_secs(4), 32);
        assert_eq!(ensure_retry_secs(5), 60);
        assert_eq!(ensure_retry_secs(u32::MAX), 60);
    }

    /// LF-5 review: the ensure and the disk-tier drain run BEFORE the writer
    /// is built, in this file. Fails the build if either call goes missing or
    /// moves after `LiveOrderEventsWriter::new`.
    #[test]
    fn test_spawn_live_order_events_writer_ensures_and_drains_before_it_builds_the_writer() {
        let src = include_str!("live_order_events_boot.rs");
        let body_start = src
            .find("async fn run_live_order_events_writer(")
            .expect("writer fn");
        let body = &src[body_start..];
        let ensure = body
            .find("ensure_live_order_events_table(&questdb).await")
            .expect("ensure awaited");
        let drain = body
            .find("spawn_audit_spill_drain_once(AuditSpillTable::LiveOrderEvents")
            .expect("disk-tier drain started");
        let new = body
            .find("LiveOrderEventsWriter::new(")
            .expect("writer built");
        assert!(
            ensure < drain && drain < new,
            "ensure, then drain, then the writer"
        );
    }

    /// The database is down from the start and the app stops: what waited is
    /// on disk, and the task ends by itself.
    #[tokio::test]
    async fn test_regression_rows_before_the_table_is_keyed_are_saved_on_disk() {
        use tickvault_common::types::ExchangeSegment;
        use tickvault_storage::live_order_events_persistence::LiveOrderEventKind;
        let dir = std::env::temp_dir().join(format!(
            "tv-live-order-events-boot-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let (tx, mut rx) = mpsc::channel(8);
        for signal in 1..=3 {
            let row = crate::restart_holding::bare_row(
                signal,
                LiveOrderEventKind::Position,
                (13, ExchangeSegment::NseFno),
                75,
            );
            tx.try_send(row).expect("room");
        }
        drop(tx);
        let mut on_disk = LiveOrderEventsWriter::disk_only(dir.clone());
        save_until_closed(&mut rx, &mut on_disk).await;
        assert_eq!(on_disk.pending(), 0);
        let saved: usize = std::fs::read_dir(&dir)
            .expect("saved")
            .flatten()
            .filter_map(|f| std::fs::read_to_string(f.path()).ok())
            .map(|text| text.lines().count())
            .sum();
        assert_eq!(saved, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_flush_on_a_current_thread_runtime_does_not_panic() {
        let mut w = LiveOrderEventsWriter::for_test();
        flush(&mut w);
        assert_eq!(w.pending(), 0);
    }

    fn a_row() -> LiveOrderEvent {
        crate::restart_holding::bare_row(
            1,
            tickvault_storage::live_order_events_persistence::LiveOrderEventKind::Position,
            (13, tickvault_common::types::ExchangeSegment::NseFno),
            75,
        )
    }

    /// With the table not keyed yet a row goes to disk at once, and the sender
    /// is told so; a flush refused by the database and the disk tier is a loss.
    #[tokio::test(start_paused = true)]
    async fn test_rows_saved_sees_the_disk_tier_and_flushes_lost_a_refused_batch() {
        let dir = std::env::temp_dir().join(format!("tv-rows-saved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lost = flushes_lost();
        let (tx, mut rx) = mpsc::channel(4);
        tx.try_send(a_row()).expect("room");
        let mut on_disk = LiveOrderEventsWriter::disk_only(dir.clone());
        let saved = tokio::select! {
            () = save_until_closed(&mut rx, &mut on_disk) => false,
            saved = rows_saved(&tx, lost, Duration::from_secs(10)) => saved,
        };
        assert!(saved);
        assert!(std::fs::read_dir(&dir).expect("on disk").next().is_some());
        // No sender and no disk tier: the batch is lost.
        let mut nowhere = LiveOrderEventsWriter::for_test();
        append(&mut nowhere, a_row());
        assert_eq!(nowhere.pending(), 1);
        flush(&mut nowhere);
        assert!(flushes_lost() > lost);
        assert!(!rows_saved(&tx, lost, Duration::from_secs(10)).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only a flush that ended after the row was taken from the channel says
    /// that the row left memory.
    #[tokio::test(start_paused = true)]
    async fn test_rows_saved_needs_a_flush_after_the_row_was_taken() {
        let limit = Duration::from_secs(5);
        let flushes = Flushes::new();
        flushes.note(true);
        let (tx, mut rx) = mpsc::channel::<u8>(4);
        tx.try_send(1).expect("room");
        // Still in the channel: a flush says nothing about it.
        let flushed_early = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            flushes.note(true);
        };
        let (saved, ()) = tokio::join!(rows_saved_in(&tx, &flushes, 0, limit), flushed_early);
        assert!(!saved, "nobody took the row");
        // Taken and never flushed.
        assert_eq!(rx.recv().await, Some(1));
        assert!(!rows_saved_in(&tx, &flushes, 0, limit).await);
        // Taken, then flushed.
        tx.try_send(2).expect("room");
        let writer = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(rx.recv().await, Some(2));
            tokio::time::sleep(Duration::from_secs(1)).await;
            flushes.note(true);
        };
        let (saved, ()) = tokio::join!(rows_saved_in(&tx, &flushes, 0, limit), writer);
        assert!(saved);
        // Taken, lost by its flush; the empty flush after it proves nothing.
        tx.try_send(3).expect("room");
        let writer = async {
            assert_eq!(rx.recv().await, Some(3));
            tokio::time::sleep(Duration::from_millis(250)).await;
            flushes.note(false);
            flushes.note(true);
        };
        let (saved, ()) = tokio::join!(rows_saved_in(&tx, &flushes, 0, limit), writer);
        assert!(!saved);
    }
}
