//! The drain's side of the copy-decisions log (owner Quote 68 step 5) and of
//! the raw-only switch for `market_depth_book`.
//!
//! Both places that judge the second copy of a twice-subscribed packet, the
//! live drain and the write-ahead-log replay, go through the two helpers here,
//! so a verdict that decides whether a row is stored is always recorded. The
//! file format, the thread and the honest limits are in
//! [`tickvault_storage::copy_decisions`].

use tickvault_common::tick_types::ParsedTick;
use tickvault_core::websocket::pool_supervisor::CapturedFrame;
use tickvault_storage::copy_decisions::CopyDecisionLog;
use tickvault_storage::raw_only::{RawOnlyTable, covers, follow_decisions};
use tickvault_storage::ws_frame_spill::packet_capture_seq;

use super::{DepthIngest, LiveIngest};
use crate::main_feed_backup::BackupVerdict;

/// Whether a frame's inline book is kept whatever the disk or the database
/// says: past the table's start its writer thread leaves the rows in the raw
/// recording, so shedding them saves nothing and would only leave the
/// after-close pass to write back rows the recording already holds. Never
/// without that thread: the drain would then send every row itself, on a slow
/// database at the moment the shed exists for. Two loads, one compare.
#[inline]
pub(super) fn inline_book_is_raw_only(sink: &DepthIngest, frame_seq: u64) -> bool {
    raw_only_unshed(
        sink.is_offloaded(),
        covers(RawOnlyTable::MarketDepthBook, frame_seq),
    )
}

/// The rule behind [`inline_book_is_raw_only`]. Pure.
const fn raw_only_unshed(offloaded: bool, covered: bool) -> bool {
    offloaded && covered
}

impl LiveIngest {
    /// Installs the copy-decisions log and names it to the writer threads,
    /// which leave a batch in the raw recording only once its decisions are on
    /// disk. Live lane only; every other ingest keeps the one that records
    /// nothing.
    #[must_use]
    pub(super) fn with_copy_decisions(mut self, log: CopyDecisionLog) -> Self {
        follow_decisions(log.progress());
        self.copy_decisions = log;
        self
    }

    /// Whether the live drain skips this packet as a second copy, recording
    /// the choice for a backup contract. O(1), no allocation.
    #[inline]
    pub(super) fn live_backup_drops_tick(
        &mut self,
        tick: &ParsedTick,
        packet: &[u8],
        frame: &CapturedFrame,
        packet_index: u32,
        recv_millis: u64,
    ) -> bool {
        let verdict = self
            .backup
            .admit_tick(tick, packet, frame.connection_index, recv_millis);
        self.record_copy_verdict(verdict, frame.seq, packet_index)
    }

    /// Whether the replay's dedup drops this replayed tick packet as a second
    /// copy, recorded the same way. A replayed frame carries no socket. O(1),
    /// no allocation.
    #[inline]
    pub(super) fn replay_backup_drops_tick(
        &mut self,
        tick: &ParsedTick,
        packet: &[u8],
        frame_seq: u64,
        packet_index: u32,
    ) -> bool {
        let verdict = self
            .replay_backup
            .as_mut()
            .map_or(BackupVerdict::NotBackup, |r| {
                r.dedup_mut().admit_tick(tick, packet, u8::MAX, 0)
            });
        self.record_copy_verdict(verdict, frame_seq, packet_index)
    }

    /// Records a backup contract's verdict and returns whether it is a drop.
    #[inline]
    fn record_copy_verdict(
        &mut self,
        verdict: BackupVerdict,
        frame_seq: u64,
        packet_index: u32,
    ) -> bool {
        let dropped = verdict.is_drop();
        if verdict != BackupVerdict::NotBackup
            && let Some(seq) = packet_capture_seq(frame_seq, u64::from(packet_index))
        {
            self.copy_decisions.note(seq, dropped);
        }
        dropped
    }

    /// A frame the log stored with no receipt time gets its book rows' `ts`
    /// from this process's clock, which the raw recording cannot reproduce:
    /// past the table's start its batch is marked so the writer stores it.
    /// Runs before any row of the frame is staged. One bool test normally.
    #[inline]
    pub(super) fn keep_unstamped_book_stored(&mut self, frame_seq: u64) {
        if !self.frame_receipt_is_wal_stamp
            && covers(RawOnlyTable::MarketDepthBook, frame_seq)
            && let Some(depth) = self.inline_depth.as_mut()
        {
            depth.mark_all_pending_unbacked();
        }
    }
}

#[cfg(test)]
#[path = "copy_decisions_tests.rs"]
mod copy_decisions_tests;
