//! Feeds the frame drain's per-message outcome to the durable day tally
//! (2026-12-24), and keeps the session's sums for the drain-ended log line
//! and the feeds screens. A message that was not read to its end also gets a
//! row of its own, naming it and its connection. Live main-feed messages only.
//! O(1) per message, no allocation.

use tickvault_common::constants::IST_UTC_OFFSET_NANOS;
use tickvault_common::feed::Feed;
use tickvault_common::feed_health::FeedHealthRegistry;
use tickvault_core::websocket::pool_supervisor::CapturedFrame;
use tickvault_storage::decode_day_tally::{DecodeCounts, decode_day_tally};
use tickvault_storage::feed_unreadable_frames_persistence::UnreadableFrameRow;

use super::FrameOutcome;
use crate::ws_audit_consumer::unreadable_frames::RECORDER;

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
        not_stored: out.not_stored,
    }
}

/// How many ticks `ingest` has refused for their price and for their trade
/// time. Two loads, read before and after one tick.
#[inline]
pub(super) const fn refusals(ingest: &super::LiveIngest) -> (u64, u64) {
    (ingest.refused_price, ingest.refused_timestamp)
}

/// Counts a tick that was read whole and left no row. A tick kept in
/// `feed_aux_packets` (no trade yet today) is not one of them, even when that
/// row fails to stage (the writer counts and logs it). `before` is
/// [`refusals`] just before the tick. One match for a stored tick; O(1), no
/// allocation.
#[inline]
pub(super) fn note_not_stored(
    out: &mut FrameOutcome,
    outcome: &super::IngestOutcome,
    before: (u64, u64),
    ingest: &super::LiveIngest,
) {
    use super::IngestOutcome;
    match outcome {
        IngestOutcome::Folded { .. }
        | IngestOutcome::WrittenOutOfSession
        | IngestOutcome::RefusedWrongDay => {}
        IngestOutcome::SeqUnrepresentable
        | IngestOutcome::AggregatorRefused
        | IngestOutcome::WriteFailed => {
            let after = refusals(ingest);
            let count = if after.0 != before.0 {
                &mut out.not_stored.bad_price
            } else if after.1 != before.1 {
                &mut out.not_stored.bad_time
            } else {
                &mut out.not_stored.other
            };
            *count = count.saturating_add(1);
        }
    }
}

/// The row for a message that was not read to its end; `None` when it was.
/// Pure, O(1).
fn unreadable_row(
    one: &DecodeCounts,
    frame: &CapturedFrame,
    received_at_nanos: i64,
) -> Option<UnreadableFrameRow> {
    if one.unreadable == 0 && one.cut_short == 0 && one.skipped == 0 {
        return None;
    }
    Some(UnreadableFrameRow {
        received_at_ist_nanos: received_at_nanos.saturating_add(IST_UTC_OFFSET_NANOS),
        feed: Feed::Dhan,
        connection_index: frame.connection_index,
        capture_seq: frame.seq,
        unreadable: one.unreadable,
        cut_short: one.cut_short,
        skipped: one.skipped,
        bytes_lost: one.bytes_lost,
        message_bytes: u64::try_from(frame.bytes.len()).unwrap_or(u64::MAX),
        in_log: frame.wal_backed,
    })
}

/// Adds one live message, received at `received_at_nanos` (UTC), to the
/// session's sums and to the process-wide day tally, and hands over its row
/// when it was not read to its end.
#[inline]
pub(super) fn note(
    session: &mut DecodeCounts,
    out: &FrameOutcome,
    frame: &CapturedFrame,
    received_at_nanos: i64,
) {
    let one = counts_of(out);
    *session = session.plus(&one);
    decode_day_tally().note_message(received_at_nanos.saturating_add(IST_UTC_OFFSET_NANOS), &one);
    if let Some(row) = unreadable_row(&one, frame, received_at_nanos)
        && let Some(recorder) = RECORDER.get()
    {
        let _outcome = recorder.offer(row);
    }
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

/// The last [`publish`], when the drain has ended, plus one save of the day's
/// counts, so a clean stop loses none of them.
pub(super) fn finish(session: &DecodeCounts, folded: u64, feed_health: &FeedHealthRegistry) {
    publish(session, folded, feed_health);
    let _written = tickvault_storage::decode_day_file::save_decode_day_now();
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_storage::decode_day_tally::NotStored;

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
            not_stored: NotStored::default(),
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
            not_stored: NotStored {
                bad_price: 4,
                bad_time: 5,
                other: 6,
            },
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
            not_stored: out.not_stored,
        };
        assert_eq!(counts_of(&out), one);
        let mut session = DecodeCounts::default();
        let frame = live_frame(1, Vec::new(), 0);
        // A receipt far in the past, so this test never resets the day a
        // parallel test counts on.
        note(&mut session, &out, &frame, 0);
        assert_eq!(session, one);
        note(&mut session, &out, &frame, 0);
        assert_eq!((session.messages, session.bytes_lost), (2, 80));
    }

    fn live_frame(seq: u64, bytes: Vec<u8>, received_at_nanos: i64) -> CapturedFrame {
        CapturedFrame {
            seq,
            endpoint: tickvault_core::websocket::pool_budget::DhanEndpointType::MainFeed,
            connection_index: 2,
            received_at: std::time::Instant::now(),
            received_at_nanos,
            wal_backed: true,
            bytes: bytes::Bytes::from(bytes),
        }
    }

    /// 2026-10-28 10:00:00 IST, in UTC nanos.
    const TEN_AM: i64 = 1_793_161_800 * 1_000_000_000;

    /// The row the real walk of `bytes` leads to.
    fn row_after_walk(bytes: Vec<u8>, wal_backed: bool) -> Option<UnreadableFrameRow> {
        let mut ingest = super::super::LiveIngest::new(
            tickvault_storage::tick_persistence::TickWriter::for_test(Feed::Dhan),
            4,
        );
        let frame = CapturedFrame {
            wal_backed,
            ..live_frame(9 << 17, bytes, TEN_AM)
        };
        let out = super::super::drain_main_feed_frame(
            &mut ingest,
            &frame,
            TEN_AM,
            1,
            super::super::counters(),
        );
        unreadable_row(&counts_of(&out), &frame, TEN_AM)
    }

    /// Regression, 2026-12-24: a message that was cut short was only counted;
    /// nothing said which message or which connection. Each way of not
    /// reading one to its end now names both.
    #[test]
    fn test_regression_unreadable_row_names_the_message_and_its_connection() {
        let row = |unreadable, cut_short, skipped, bytes_lost, message_bytes| {
            Some(UnreadableFrameRow {
                received_at_ist_nanos: TEN_AM + IST_UTC_OFFSET_NANOS,
                feed: Feed::Dhan,
                connection_index: 2,
                capture_seq: 9 << 17,
                unreadable,
                cut_short,
                skipped,
                bytes_lost,
                message_bytes,
                in_log: true,
            })
        };
        let with = |tail: &[u8]| [&ticker()[..], tail].concat();
        assert_eq!(row_after_walk(with(&ticker()), true), None, "read whole");
        // An unknown code whose length cannot be trusted ends the read.
        assert_eq!(
            row_after_walk(with(&[0xEE, 0x03, 0x00]), true),
            row(1, 0, 0, 3, 19)
        );
        // The message ends inside its second packet.
        assert_eq!(
            row_after_walk(with(&ticker()[..8]), true),
            row(0, 1, 0, 8, 24)
        );
        // An unknown code with a length that lands on the next packet.
        let mut unknown = vec![0xEE, 12, 0];
        unknown.resize(12, 0);
        unknown.extend_from_slice(&ticker());
        assert_eq!(row_after_walk(with(&unknown), true), row(0, 0, 1, 0, 44));
        // A message the log refused says so: there is no copy to read again.
        let refused = row_after_walk(with(&ticker()[..8]), false);
        assert_eq!(refused.map(|r| r.in_log), Some(false));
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

    /// 2026-05-21 14:46 IST as a UTC receipt, and a trade time the same day.
    const RECEIPT_NANOS: i64 = 1_779_355_000_000_000_000;
    const TRADE_IST_SECS: u32 = 1_779_355_000;

    /// One message holding `packets`, through the real frame drain.
    fn drain(packets: &[[u8; 16]], receipt_nanos: i64) -> FrameOutcome {
        use tickvault_core::websocket::pool_budget::DhanEndpointType;
        use tickvault_core::websocket::pool_supervisor::CapturedFrame;
        use tickvault_storage::tick_persistence::TickWriter;

        super::super::drain_main_feed_frame(
            &mut super::super::LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4),
            &CapturedFrame {
                seq: 1 << 40,
                endpoint: DhanEndpointType::MainFeed,
                connection_index: 0,
                received_at: std::time::Instant::now(),
                received_at_nanos: receipt_nanos,
                wal_backed: true,
                bytes: bytes::Bytes::from(packets.concat()),
            },
            receipt_nanos,
            1_000,
            super::super::counters(),
        )
    }

    fn priced(price: f32, trade: u32) -> [u8; 16] {
        let mut p = ticker();
        p[8..12].copy_from_slice(&price.to_le_bytes());
        p[12..16].copy_from_slice(&trade.to_le_bytes());
        p
    }

    /// Regression (2026-12-24): a readable tick refused for its price or trade
    /// time left only a live counter and a log line. It must be on the day's
    /// row, also after a restart.
    #[test]
    fn test_regression_a_bad_price_packet_is_on_the_saved_day_row() {
        use tickvault_storage::decode_day_file::DecodeDayFile;
        use tickvault_storage::decode_day_tally::DecodeDayTally;
        use tickvault_storage::tick_conservation_audit_persistence::{
            TickConservationAuditWriter, TickConservationRow,
        };
        use tickvault_storage::tick_conservation_ledger::TickConservationLedger;

        let good = priced(23_000.0, TRADE_IST_SECS);
        let out = drain(
            &[
                good,
                priced(f32::NAN, TRADE_IST_SECS),
                priced(-1.0, TRADE_IST_SECS),
                good,
            ],
            RECEIPT_NANOS,
        );
        assert_eq!((out.packets, out.folded), (4, 2), "{out:?}");
        let refused = NotStored {
            bad_price: 2,
            ..NotStored::default()
        };
        assert_eq!(out.not_stored, refused);
        // No receipt time to stand in for an impossible trade time.
        let out_of_time = drain(&[priced(23_000.0, u32::MAX)], 0);
        assert_eq!(
            out_of_time.not_stored,
            NotStored {
                bad_time: 1,
                ..NotStored::default()
            },
            "{out_of_time:?}"
        );

        let received_ist = RECEIPT_NANOS + IST_UTC_OFFSET_NANOS;
        let day = TickConservationLedger::ist_day_of(received_ist);
        let folder = std::env::temp_dir().join(format!("tv-decode-row-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&folder);
        let path = folder.join("decode-day.counts");
        let before_restart = DecodeDayTally::new();
        let file = DecodeDayFile::open(path.clone(), &before_restart);
        before_restart.note_message(received_ist, &counts_of(&out));
        assert!(file.save());

        let after_restart = DecodeDayTally::new();
        let _file = DecodeDayFile::open(path, &after_restart);
        after_restart.note_message(received_ist, &counts_of(&out));
        let mut writer = TickConservationAuditWriter::for_test();
        writer
            .append_row(&TickConservationRow {
                checked_at_ist_nanos: received_ist,
                day_ist_nanos: received_ist,
                feed: Feed::Dhan,
                verdict: "match",
                reason: "reconciled",
                accepted_rows: 4,
                db_tick_rows: 4,
                not_landed_rows: 0,
                count_reads: 1,
                process_start_ist_nanos: received_ist,
                decode: after_restart.counts_on(day),
            })
            .expect("the row fits the buffer");
        let row = writer.pending_ilp_for_test();
        for column in [
            "decode_messages=2i",
            "decode_packets=8i",
            "decode_bad_price=4i",
            "decode_bad_time=0i",
            "decode_not_saved=0i",
        ] {
            assert!(row.contains(column), "{column} missing in {row}");
        }
    }

    /// The drain's last act publishes the session's sums. That the real drain
    /// does it, and saves the day, is the test below.
    #[test]
    fn test_finish_publishes_the_sums_when_the_drain_ends() {
        let registry = FeedHealthRegistry::new();
        let session = DecodeCounts {
            skipped: 2,
            ..DecodeCounts::default()
        };
        finish(&session, 9, &registry);
        let input = registry.snapshot(Feed::Dhan, true, true, true, 0).input;
        assert_eq!((input.decoded_emitted, input.decoded_dropped), (9, 2));
    }

    /// The real drain, fed one good message, one unreadable one and one cut
    /// inside its second packet, puts all three on the day's tally, and as it
    /// ends saves them to the day's file and publishes the final sums. The
    /// tally is process-wide and other drain tests add to it, so each count is
    /// a lower bound.
    #[tokio::test]
    async fn test_regression_the_frame_drain_tallies_every_live_message_for_its_day() {
        use std::sync::Arc;

        use tickvault_core::websocket::pool_budget::DhanEndpointType;
        use tickvault_core::websocket::pool_supervisor::{CapturedFrame, RingByteBudget};
        use tickvault_storage::decode_day_file::{DecodeDayFile, start_decode_day_file};
        use tickvault_storage::decode_day_tally::DecodeDayTally;
        use tickvault_storage::tick_conservation_ledger::TickConservationLedger;
        use tickvault_storage::tick_persistence::TickWriter;

        use crate::ws_audit_consumer::unreadable_frames::UnreadableRecorder;

        /// Message numbers no other test uses, so its rows can be told apart.
        const FIRST_SEQ: u64 = 77_001;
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
                seq: seq as u64 + FIRST_SEQ,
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
        // The only unit test that installs the process's recorder.
        let (row_tx, mut row_rx) = tickvault_core::websocket::frame_ring::frame_ring(1_024);
        let recorder = UnreadableRecorder::new(row_tx, 1_024);
        assert!(RECORDER.set(recorder).is_ok(), "nothing else installs one");
        let before = decode_day_tally().counts_on(day);
        // The only unit test that starts the day's file. Its own thread first
        // saves after a minute, so what the file holds here a drain put there.
        let day_file = std::env::temp_dir().join(format!(
            "tv-drain-end-{}/decode-day.counts",
            std::process::id()
        ));
        let _absent = std::fs::remove_file(&day_file);
        start_decode_day_file(day_file.clone());
        let feed_health = Arc::new(FeedHealthRegistry::new());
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
                Arc::clone(&feed_health),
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
        let restarted = DecodeDayTally::new();
        let _file = DecodeDayFile::open(day_file, &restarted);
        let on_disk = restarted.counts_on(day);
        assert!(
            on_disk.messages >= before.messages + 3 && on_disk.cut_short > before.cut_short,
            "the ending drain saved the day after its last message: {before:?} {on_disk:?}"
        );
        let shown = feed_health
            .snapshot(Feed::Dhan, true, true, true, 0)
            .input
            .decoded_dropped;
        assert_eq!(shown, 1, "the final sums reached the feeds screens");
        let named: Vec<(u64, u8, u64)> = std::iter::from_fn(|| row_rx.try_recv())
            .filter(|r| (FIRST_SEQ..FIRST_SEQ + 3).contains(&r.capture_seq))
            .map(|r| (r.capture_seq, r.connection_index, r.bytes_lost))
            .collect();
        assert_eq!(
            named,
            [(FIRST_SEQ + 1, 0, 3), (FIRST_SEQ + 2, 0, 8)],
            "one row for each message not read to its end, none for the good one"
        );
    }
}
