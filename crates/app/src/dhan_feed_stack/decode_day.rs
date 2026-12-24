//! Feeds the frame drain's per-message outcome to the durable day tally
//! (2026-12-24), and keeps the session's sums for the drain-ended log line
//! and the feeds screens. Live main-feed messages only. O(1) per message, no
//! allocation.

use tickvault_common::constants::IST_UTC_OFFSET_NANOS;
use tickvault_common::feed::Feed;
use tickvault_common::feed_health::FeedHealthRegistry;
use tickvault_storage::decode_day_tally::{DecodeCounts, decode_day_tally};

use super::FrameOutcome;

/// One message's [`FrameOutcome`] as decode counts. Pure.
pub(super) const fn counts_of(out: &FrameOutcome) -> DecodeCounts {
    DecodeCounts {
        messages: 1,
        packets: out.packets,
        unreadable: out.unparseable,
        cut_short: out.cut_short,
        skipped: out.unknown_skipped,
        bytes_lost: out.abandoned_bytes,
        size_mismatch: out.length_mismatch,
    }
}

/// Adds one live message, received at `received_at_nanos` (UTC), to the
/// session's sums and to the process-wide day tally.
#[inline]
pub(super) fn note(session: &mut DecodeCounts, out: &FrameOutcome, received_at_nanos: i64) {
    let one = counts_of(out);
    session.messages = session.messages.saturating_add(one.messages);
    session.packets = session.packets.saturating_add(one.packets);
    session.unreadable = session.unreadable.saturating_add(one.unreadable);
    session.cut_short = session.cut_short.saturating_add(one.cut_short);
    session.skipped = session.skipped.saturating_add(one.skipped);
    session.bytes_lost = session.bytes_lost.saturating_add(one.bytes_lost);
    session.size_mismatch = session.size_mismatch.saturating_add(one.size_mismatch);
    decode_day_tally().note_message(received_at_nanos.saturating_add(IST_UTC_OFFSET_NANOS), &one);
}

/// Gives the feeds screens the prices read and saved (`folded`) and the
/// packets that could not be read or were stepped over, since this drain
/// started. The rest of a message cut short is known only in bytes, so it is
/// not in the second number. Two relaxed stores, on the drain's existing
/// half-second publish.
pub(super) fn publish(session: &DecodeCounts, folded: u64, feed_health: &FeedHealthRegistry) {
    let not_read = session.unreadable.saturating_add(session.skipped);
    feed_health.set_decode_counts(Feed::Dhan, folded, not_read);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_publish_gives_the_feeds_screens_read_and_not_read() {
        let session = DecodeCounts {
            messages: 50,
            packets: 48,
            unreadable: 1,
            skipped: 2,
            cut_short: 9,
            bytes_lost: 900,
            size_mismatch: 7,
        };
        let registry = FeedHealthRegistry::new();
        publish(&session, 45, &registry);
        let input = registry.snapshot(Feed::Dhan, true, true, true, 0).input;
        assert_eq!((input.decoded_emitted, input.decoded_dropped), (45, 3));
    }

    #[test]
    fn test_note_sums_the_session_and_maps_every_count() {
        let out = FrameOutcome {
            packets: 7,
            unparseable: 1,
            cut_short: 1,
            unknown_skipped: 2,
            abandoned_bytes: 40,
            length_mismatch: 3,
            ..FrameOutcome::default()
        };
        let one = DecodeCounts {
            messages: 1,
            packets: 7,
            unreadable: 1,
            cut_short: 1,
            skipped: 2,
            bytes_lost: 40,
            size_mismatch: 3,
        };
        assert_eq!(counts_of(&out), one);
        let mut session = DecodeCounts::default();
        // A receipt far in the past, so this test never resets the day a
        // parallel test counts on.
        note(&mut session, &out, 0);
        assert_eq!(session, one);
        note(&mut session, &out, 0);
        assert_eq!((session.messages, session.bytes_lost), (2, 80));
    }

    /// A ticker packet for NIFTY (code 2, 16 bytes) with a zero trade time:
    /// read by the parser, whatever the fold then makes of it.
    fn ticker() -> [u8; 16] {
        let mut p = [0u8; 16];
        p[0] = 2;
        p[1] = 16;
        p[4..8].copy_from_slice(&13_u32.to_le_bytes());
        p[8..12].copy_from_slice(&23_000.0_f32.to_le_bytes());
        p
    }

    /// The real drain, fed one good message, one unreadable one and one cut
    /// inside its second packet, puts all three on the day's tally. The tally
    /// is process-wide and other drain tests add to it, so each count is a
    /// lower bound.
    #[tokio::test]
    async fn test_regression_the_frame_drain_tallies_every_live_message_for_its_day() {
        use std::sync::Arc;

        use tickvault_core::websocket::pool_budget::DhanEndpointType;
        use tickvault_core::websocket::pool_supervisor::{CapturedFrame, RingByteBudget};
        use tickvault_storage::tick_conservation_ledger::TickConservationLedger;
        use tickvault_storage::tick_persistence::TickWriter;

        const RING_BYTES: usize = 1 << 20;
        const DRAIN_TIMEOUT_SECS: u64 = 5;
        let received_at = std::time::Instant::now();
        let received_at_nanos = tickvault_storage::ws_frame_spill::receipt_nanos_from(received_at);
        let day = TickConservationLedger::ist_day_of(received_at_nanos + IST_UTC_OFFSET_NANOS);
        let mut cut = ticker().to_vec();
        cut.extend_from_slice(&ticker()[..8]);
        let (tx, rx) = tickvault_core::websocket::frame_ring::frame_ring::<CapturedFrame>(8);
        for (seq, bytes) in [ticker().to_vec(), vec![0xEE, 0x03, 0x00], cut]
            .into_iter()
            .enumerate()
        {
            tx.try_send(CapturedFrame {
                seq: seq as u64 + 1,
                endpoint: DhanEndpointType::MainFeed,
                connection_index: 0,
                received_at,
                received_at_nanos,
                wal_backed: true,
                bytes: bytes::Bytes::from(bytes),
            })
            .expect("ring room");
        }
        drop(tx);
        let before = decode_day_tally().counts_on(day);
        let budget = || Arc::new(RingByteBudget::new(RING_BYTES));
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(DRAIN_TIMEOUT_SECS),
            super::super::run_frame_drain(
                rx,
                super::super::LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4),
                budget(),
                budget(),
                budget(),
                Arc::new(tokio::sync::Notify::new()),
                Arc::new(tickvault_common::feed_health::FeedHealthRegistry::new()),
                tokio::sync::mpsc::channel(1).1,
            ),
        )
        .await
        .expect("the drain ends when the ring closes");
        assert_eq!(outcome.frames_seen, 3);
        let after = decode_day_tally().counts_on(day);
        assert!(
            after.messages >= before.messages + 3,
            "{before:?} {after:?}"
        );
        assert!(after.packets >= before.packets + 2, "{before:?} {after:?}");
        assert!(after.unreadable > before.unreadable, "{after:?}");
        assert!(after.cut_short > before.cut_short, "{after:?}");
        assert!(after.bytes_lost >= before.bytes_lost + 11, "{after:?}");
    }
}
