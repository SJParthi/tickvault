//! The `ticks`, `tick_quotes` and `market_depth_book` rows one recorded frame
//! produces, for the offline raw rebuild check (owner Quote 68 step 5,
//! `crate::raw_rebuild`).
//!
//! Every frame goes through [`super::drain_main_feed_frame`] ITSELF, the
//! function the live drain runs, on an ingest whose two writers keep their
//! rows as values ([`TickWriter::capture`], [`DepthWriter::capture_book`]).
//! So the dispatcher (with its trade-time correction), the packet walk and
//! its recovery, the packet numbering, the `ticks` / `tick_quotes` route, the
//! fold's verdict on a wrong-day tick, the window gates and the contract-name
//! lookup are the live ones, not a second copy of them.
//!
//! Three things differ from the live run, and the caller answers for each:
//!
//! - no backup set is installed, so BOTH copies of a twice-subscribed packet
//!   come out; the recorded choice (`tickvault_storage::copy_decisions`)
//!   decides which one live wrote;
//! - a frame the log stored with no receipt time is handed on with receipt 0;
//!   live used its own clock, which nothing recorded;
//! - the fold's candles are not wanted: a queue whose reader throws them away
//!   must be installed first ([`install_discarded_seals`]), or a sealed bar
//!   would go to the disk spill.
//!
//! O(packets) per frame, offline only: nothing on the live lane builds one.

use tickvault_common::feed::Feed;
use tickvault_storage::captured_rows::{CapturedBook, CapturedTick};
use tickvault_storage::ws_frame_spill::WalEndpoint;

use super::{
    AGGREGATOR_MAX_SLOTS, BookMode, CapturedFrame, DepthIngest, DepthLevelBuffer, DepthWriter,
    DhanEndpointType, FrameOutcome, LiveIngest, TickWriter, counters, drain_main_feed_frame,
    is_depth_socket_frame,
};

/// A fold that keeps its rows as values.
pub(crate) struct RawRowSource {
    ingest: LiveIngest,
}

impl RawRowSource {
    /// A source for the IST day starting at `day_start_ist_secs` (00:00 IST
    /// as fold seconds). The fold is seeded to THAT day, never to today, so a
    /// past day's ticks get the verdicts they got live.
    #[must_use]
    pub(crate) fn new(day_start_ist_secs: u32) -> Self {
        let depth = DepthIngest {
            writer: DepthWriter::capture_book(Feed::Dhan),
            buf: DepthLevelBuffer::new(),
            // Book-only: a replayed frame goes to the array rows whatever its
            // receipt, as every live frame does while array rows are on.
            book: Some(BookMode::boxed_book_only(0)),
            writer_thread: None,
            rescue_thread: None,
            writer_done: None,
            writer_queue: None,
            rescue_queue: None,
        };
        let mut ingest = LiveIngest::new(TickWriter::capture(Feed::Dhan), AGGREGATOR_MAX_SLOTS)
            .with_detector_capacity(AGGREGATOR_MAX_SLOTS)
            .with_inline_depth(depth);
        ingest.aggregator.set_replay_mode(false);
        ingest
            .aggregator
            .seed_watermark_at_least(day_start_ist_secs);
        ingest.aggregator.set_live_capture_start(day_start_ist_secs);
        Self { ingest }
    }

    /// Folds one recorded frame and hands out the rows it made, ticks first.
    /// `None` for a frame of another socket kind (its rows are not covered).
    pub(crate) fn frame(
        &mut self,
        (seq, receipt_nanos, endpoint, bytes): (u64, i64, WalEndpoint, bytes::Bytes),
        on_tick: &mut dyn FnMut(CapturedTick<'_>),
        on_book: &mut dyn FnMut(CapturedBook<'_>),
    ) -> Option<FrameOutcome> {
        if matches!(endpoint, WalEndpoint::Depth20 | WalEndpoint::Depth200)
            || is_depth_socket_frame(&bytes)
        {
            return None;
        }
        let frame = CapturedFrame {
            seq,
            endpoint: DhanEndpointType::MainFeed,
            // No socket: as in the write-ahead-log replay.
            connection_index: u8::MAX,
            received_at: std::time::Instant::now(),
            received_at_nanos: receipt_nanos,
            wal_backed: true,
            bytes,
        };
        let outcome = drain_main_feed_frame(&mut self.ingest, &frame, receipt_nanos, 0, counters());
        self.ingest.writer.take_tick_rows(on_tick);
        if let Some(depth) = self.ingest.inline_depth.as_mut() {
            depth.writer.take_book_rows(on_book);
        }
        Some(outcome)
    }
}

/// Installs a sealed-candle queue whose reader throws every bar away, for a
/// process that folds only to get rows. Returns `false` when this process
/// already has a queue (then nothing is discarded, and the caller must stop).
// TEST-EXEMPT: one call that sets process-wide state; see install_discarding_seal_sender.
pub(crate) fn install_discarded_seals() -> bool {
    tickvault_storage::seal_writer_runner::install_discarding_seal_sender()
}

#[cfg(test)]
#[path = "raw_rows_tests.rs"]
mod raw_rows_tests;
