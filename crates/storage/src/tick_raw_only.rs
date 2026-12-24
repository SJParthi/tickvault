//! The two pieces owner Quote 68 step 5 adds to the tick writer (2026-12-24):
//! the writer whose rows are taken out as values (the offline raw rebuild
//! check), and the writer thread's question whether a batch's `tick_quotes`
//! rows stay in the raw recording only. A child of `tick_persistence.rs`, kept
//! apart from it for size.

use tickvault_common::feed::Feed;

use super::{FlushBatch, TickIlpEncoder, TickWriter, TickWriterSink};

impl TickWriter {
    /// A writer with no network sender whose rows are taken out as values
    /// ([`Self::take_tick_rows`]), for the offline raw rebuild check (Quote 68
    /// step 5). Every gate and route is the production one. Never flush it:
    /// with no sender a flush rescues to the spill folder.
    #[must_use]
    pub fn capture(feed: Feed) -> Self {
        Self::from_parts(feed, None, TickIlpEncoder::Library)
    }

    /// Hands every pending `ticks` and `tick_quotes` row to `visit`, as the
    /// encoding thread would write it, and empties the writer. Rows of other
    /// tables are dropped unvisited (the check does not cover them). Returns
    /// the rows removed. O(rows).
    pub fn take_tick_rows(
        &mut self,
        visit: impl FnMut(crate::captured_rows::CapturedTick<'_>),
    ) -> usize {
        self.staged.visit_tick_rows(visit);
        let taken = self.pending;
        self.staged.clear_rows();
        self.pending = 0;
        let _range = self.take_pending_range();
        self.pending_unbacked = false;
        taken
    }
}

impl TickWriterSink {
    /// Test-only: replaces the raw-only gate.
    #[cfg(test)]
    #[must_use]
    // TEST-EXEMPT: test-only seam.
    pub(crate) fn with_raw_only_gate_for_test(
        mut self,
        gate: crate::raw_only::RawOnlyGate,
    ) -> Self {
        self.raw_only = gate;
        self
    }

    /// Quote 68 step 5: how many of the batch's rows are `tick_quotes` rows
    /// the raw recording holds and QuestDB is not given; `0` while the table
    /// is written as today. Counts them on the conservation ledger, per IST
    /// day, exactly as they were counted accepted. Two loads and two compares
    /// while off; O(rows) for a covered batch, on this thread.
    pub(super) fn quotes_kept_in_raw(&self, batch: &FlushBatch) -> usize {
        let table = crate::raw_only::RawOnlyTable::TickQuotes;
        if batch.rows == 0 || !(self.raw_only.covers)(table, batch.min_seq) {
            return 0;
        }
        let quotes = batch.staged.for_each_quote(|_| {});
        let range = (batch.min_seq, batch.max_seq);
        if !self
            .raw_only
            .keep_in_raw(table, range, batch.unbacked, quotes)
        {
            return 0;
        }
        if self.feed == Feed::Dhan {
            let ledger = crate::tick_conservation_ledger::ledger();
            let _counted = batch.staged.for_each_quote(|arrival| {
                if let Some(ist_nanos) = arrival {
                    ledger.note_row_kept_in_raw(ist_nanos);
                }
            });
        }
        quotes
    }
}
