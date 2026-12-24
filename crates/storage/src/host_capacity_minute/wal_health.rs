//! The safe log's (WAL) own health, tallied for the minute row (2026-12-24).
//!
//! Four numbers the `host_capacity_minute` row did not carry: failed writes,
//! records lost, failed disk syncs, and the longest writer queue seen in the
//! minute. The Prometheus series behind them are kept for days only, so the
//! table could not say which past minutes had a broken safe log.
//!
//! Every `note_*` is O(1): one relaxed atomic, no lock, no allocation. They
//! run on the WAL writer and sync threads (the queue depth once per written
//! batch), and on a socket read task only for a frame the queue already
//! refused; never for a frame that was accepted.
//!
//! Honest limits: the queue is sampled after each written batch and at every
//! retry on a full disk, so the peak can read slightly low, never high, and a
//! minute in which the writer finished no batch and was not retrying (nothing
//! arrived, or one write hung the whole minute) has no reading; a power cut
//! loses records nothing here can count.

use std::sync::atomic::{AtomicU64, Ordering};

static WRITE_ERRORS: AtomicU64 = AtomicU64::new(0);
static LOST_RECORDS: AtomicU64 = AtomicU64::new(0);
static SYNC_ERRORS: AtomicU64 = AtomicU64::new(0);
/// The highest depth plus one; 0 = no batch finished since the last take.
static QUEUE_PEAK: AtomicU64 = AtomicU64::new(0);

/// Process totals behind one minute's deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WalHealthTotals {
    /// Writes to the safe log that failed (a refused write or flush, or no
    /// open segment for the record).
    pub write_errors: u64,
    /// Records that never reached the safe log: refused at its queue, or
    /// accepted and then lost by the writer.
    pub lost_records: u64,
    /// Disk syncs of a segment that failed.
    pub sync_errors: u64,
}

/// One failed safe-log write. O(1).
pub fn note_wal_write_error() {
    WRITE_ERRORS.fetch_add(1, Ordering::Relaxed);
}

/// `records` that never reached the safe log. O(1).
pub fn note_wal_records_lost(records: u64) {
    LOST_RECORDS.fetch_add(records, Ordering::Relaxed);
}

/// One failed segment sync. O(1).
pub fn note_wal_sync_error() {
    SYNC_ERRORS.fetch_add(1, Ordering::Relaxed);
}

/// Records waiting for the writer after a batch: keeps the minute's highest.
/// O(1).
pub fn note_wal_queue_depth(records: u64) {
    QUEUE_PEAK.fetch_max(records.saturating_add(1), Ordering::Relaxed);
}

/// The totals over this process's life. O(1).
#[must_use]
pub fn wal_health_totals() -> WalHealthTotals {
    WalHealthTotals {
        write_errors: WRITE_ERRORS.load(Ordering::Relaxed),
        lost_records: LOST_RECORDS.load(Ordering::Relaxed),
        sync_errors: SYNC_ERRORS.load(Ordering::Relaxed),
    }
}

/// The longest queue since the last call (`None` when the writer finished no
/// batch, never a made-up zero), and starts a new minute. Called by the
/// minute close only. O(1).
#[must_use]
pub fn take_wal_queue_peak() -> Option<u64> {
    QUEUE_PEAK.swap(0, Ordering::Relaxed).checked_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The counters are process-wide and other tests in this binary write
    /// failing safe logs, so every assertion is a lower bound.
    #[test]
    fn test_note_wal_write_error_note_wal_records_lost_note_wal_sync_error_raise_wal_health_totals()
    {
        let before = wal_health_totals();
        note_wal_write_error();
        note_wal_records_lost(3);
        note_wal_sync_error();
        let after = wal_health_totals();
        assert!(after.write_errors > before.write_errors);
        assert!(after.lost_records >= before.lost_records + 3);
        assert!(after.sync_errors > before.sync_errors);
    }

    /// A record the fate table reports lost is counted, whatever its shed
    /// state, and so are the records past the writer's own tally.
    #[test]
    fn test_regression_every_lost_record_report_reaches_the_lost_total() {
        use crate::wal_frame_fate::{FrameFate, note_lost_untracked};
        let before = wal_health_totals().lost_records;
        let table: Box<FrameFate<8>> = Box::new(FrameFate::new());
        let seq = 5_u64 << crate::ws_frame_spill::PACKET_INDEX_BITS;
        let _fate = table.note_lost(seq, crate::ws_frame_spill::WsType::LiveFeed);
        note_lost_untracked(2);
        assert!(wal_health_totals().lost_records >= before + 3);
    }
}
