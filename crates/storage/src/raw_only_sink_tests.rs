//! The raw-only switch on the two writer threads (owner Quote 68 step 5): what
//! is left out of QuestDB, what is still stored, and that nothing is lost
//! either way.
//!
//! The sinks here have no network sender, so every row a sink decides to
//! WRITE is rescued to a scratch spill folder as text, where it is counted; a
//! row it leaves in the raw recording never appears there.

use super::*;
use crate::depth_persistence::{DEPTH_KIND_5, DepthBookPair, DepthWriter};
use crate::raw_only::{RawOnlyGate, RawOnlyTable};
use proptest::prelude::*;
use tickvault_common::constants::IST_UTC_OFFSET_NANOS;

/// 2026-12-28 12:00:00 IST in UTC nanos.
const NOON: i64 = 1_798_439_400_000_000_000;
const FRAME: i64 = 1 << 17;

/// Covers `tick_quotes` and the book, and the log vouches for every backed
/// batch.
const KEPT: RawOnlyGate = RawOnlyGate {
    covers: |_, _| true,
    wal_holds: |_, _, unbacked| !unbacked,
    decisions_settled: |_| true,
    note_left_out: |_, _| true,
};
/// Covers both tables, and the log vouches for nothing.
const UNPROVEN: RawOnlyGate = RawOnlyGate {
    covers: |_, _| true,
    wal_holds: |_, _, _| false,
    decisions_settled: |_| true,
    note_left_out: |_, _| true,
};

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tv-raw-only-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("dir");
    dir
}

fn tick(id: u64) -> ParsedTick {
    ParsedTick {
        security_id: id,
        exchange_segment_code: 2,
        last_traded_price: 101.35,
        exchange_timestamp: u32::try_from((NOON + IST_UTC_OFFSET_NANOS) / 1_000_000_000)
            .expect("fits"),
        received_at_nanos: NOON,
        volume: 1_000,
        ..ParsedTick::default()
    }
}

/// Every spilled line's table and capture sequence.
fn spilled(dir: &Path) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    let Ok(files) = std::fs::read_dir(dir) else {
        return out;
    };
    for path in files.flatten().map(|e| e.path()).filter(|p| p.is_file()) {
        let text = std::fs::read_to_string(&path).expect("text");
        for line in text.lines() {
            let table = line.split(',').next().unwrap_or("").to_owned();
            let seq = line
                .split("capture_seq=")
                .nth(1)
                .and_then(|r| r.split('i').next())
                .and_then(|n| n.parse().ok())
                .expect("capture_seq");
            out.push((table, seq));
        }
    }
    out.sort();
    out
}

/// Stages `quotes` (`true` = a repeat quote) and runs one batch through a
/// sink with `gate`. Returns what the sink reported and what it wrote.
fn run(quotes: &[bool], gate: RawOnlyGate, unbacked: bool) -> (usize, Vec<(String, i64)>) {
    let dir = scratch("ticks");
    let mut w = TickWriter::for_test(Feed::Dhan);
    if unbacked {
        w.mark_pending_unbacked();
    }
    for (i, quote) in quotes.iter().enumerate() {
        let seq = (i as i64 + 1) * FRAME;
        let t = tick(900_100_000 + i as u64);
        if *quote {
            w.append_tick_quote_with_seq(&t, seq).expect("quote");
        } else {
            w.append_tick_with_seq(&t, seq).expect("tick");
        }
    }
    let (mut producer, sink, rx) = w.split_for_offload();
    let mut sink = sink.with_raw_only_gate_for_test(gate);
    sink.spill_dir = dir.clone();
    producer.flush().expect("hand off");
    let reported = rx.try_recv().map_or(0, |mut batch| sink.write(&mut batch));
    let written = spilled(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    (reported, written)
}

#[test]
fn test_the_sinks_start_with_the_production_gate_which_writes_everything() {
    let (_producer, sink, _rx) = TickWriter::for_test(Feed::Dhan).split_for_offload();
    assert!(!(sink.raw_only.covers)(RawOnlyTable::TickQuotes, u64::MAX));
    let (_, written) = run(&[true, false, true], RawOnlyGate::PRODUCTION, false);
    assert_eq!(written.len(), 3, "the shipped state stores every row");
}

#[test]
fn test_kept_quotes_are_left_out_and_every_tick_is_still_written() {
    let (_, written) = run(&[true, false, true, false], KEPT, false);
    assert_eq!(
        written,
        vec![
            ("ticks".to_owned(), 2 * FRAME),
            ("ticks".to_owned(), 4 * FRAME)
        ]
    );
    // Only repeat quotes: nothing to write, and the rows count as kept safe,
    // so the feed never reads as failing.
    assert_eq!(run(&[true, true], KEPT, false), (2, Vec::new()));
}

/// A frame the log refused, or one it cannot vouch for, exists nowhere else;
/// one whose copy decision is not on disk yet, or whose day cannot be
/// recorded, could not be rebuilt or would be missing without a word.
#[test]
fn test_unbacked_or_unproven_quotes_are_still_written() {
    let unsettled = RawOnlyGate {
        decisions_settled: |_| false,
        ..KEPT
    };
    let unrecorded = RawOnlyGate {
        note_left_out: |_, _| false,
        ..KEPT
    };
    for (gate, unbacked) in [
        (KEPT, true),
        (UNPROVEN, false),
        (unsettled, false),
        (unrecorded, false),
    ] {
        let (_, written) = run(&[true, false], gate, unbacked);
        assert_eq!(written.len(), 2, "both rows are stored");
        assert!(written.iter().any(|(t, _)| t == "tick_quotes"));
    }
}

#[test]
fn test_kept_quotes_are_counted_under_their_arrival_day() {
    let ledger = crate::tick_conservation_ledger::ledger();
    let day = crate::tick_conservation_ledger::TickConservationLedger::ist_day_of(
        NOON + IST_UTC_OFFSET_NANOS,
    );
    let before = ledger.kept_in_raw_rows_on(day);
    let _ran = run(&[true, false, true], KEPT, false);
    assert!(ledger.kept_in_raw_rows_on(day) >= before + 2);
}

fn book_batch(unbacked: bool) -> (DepthWriter, usize) {
    let mut w = DepthWriter::for_test_book(Feed::Dhan);
    if unbacked {
        w.mark_pending_unbacked();
    }
    let v = [1.0; 5];
    let pair = DepthBookPair {
        security_id: 900_200_001,
        segment: "NSE_FNO",
        depth_kind: DEPTH_KIND_5,
        bid_prices: &v,
        bid_quantities: &v,
        bid_orders: &v,
        ask_prices: &v,
        ask_quantities: &v,
        ask_orders: &v,
        capture_seq: 7 * FRAME,
        ts_nanos: NOON + IST_UTC_OFFSET_NANOS,
    };
    let (bid, ask) = w.append_book_pair(&pair);
    assert!(bid.is_ok() && ask.is_ok());
    let rows = w.pending();
    (w, rows)
}

/// A kept book batch reports its rows and is not written; one the log cannot
/// vouch for takes the path it takes today (here: no sender, so 0 landed).
#[test]
fn test_a_kept_book_batch_reports_its_rows_without_a_sender() {
    for (gate, unbacked, kept) in [
        (KEPT, false, true),
        (KEPT, true, false),
        (UNPROVEN, false, false),
        (RawOnlyGate::PRODUCTION, false, false),
    ] {
        let (w, rows) = book_batch(unbacked);
        let (mut producer, sink, rx) = w.split_for_offload();
        let mut sink = sink.with_raw_only_gate_for_test(gate);
        producer.flush().expect("hand off");
        let mut batch = rx.try_recv().expect("queued");
        let landed = sink.write(&mut batch);
        assert_eq!(landed, if kept { rows } else { 0 });
        assert_eq!(batch.rows(), 0, "the batch is spent either way");
    }
}

/// The level writer's table is not one the switch covers.
#[test]
fn test_a_level_batch_is_never_kept_in_raw() {
    let mut w = DepthWriter::for_test(Feed::Dhan);
    let row = crate::depth_persistence::DepthRow {
        security_id: 900_200_002,
        segment: "NSE_FNO",
        depth_kind: DEPTH_KIND_5,
        side: crate::depth_persistence::DEPTH_SIDE_BID,
        level: 1,
        price: 1.0,
        quantity: 1,
        orders: 1,
        capture_seq: 9 * FRAME,
        ts_nanos: NOON + IST_UTC_OFFSET_NANOS,
    };
    w.append_row(&row).expect("row");
    let (mut producer, sink, rx) = w.split_for_offload();
    let mut sink = sink.with_raw_only_gate_for_test(KEPT);
    producer.flush().expect("hand off");
    let mut batch = rx.try_recv().expect("queued");
    assert_eq!(sink.write(&mut batch), 0, "no sender: rescued, not kept");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    /// Kept plus written is every row, for any mix and any gate answer.
    #[test]
    fn proptest_kept_plus_written_is_every_row(
        quotes in proptest::collection::vec(any::<bool>(), 1..40),
        proven in any::<bool>(),
        unbacked in any::<bool>(),
    ) {
        let gate = if proven { KEPT } else { UNPROVEN };
        let (_, written) = run(&quotes, gate, unbacked);
        let keeps = proven && !unbacked;
        let want: Vec<(String, i64)> = {
            let mut w: Vec<(String, i64)> = quotes
                .iter()
                .enumerate()
                .filter(|(_, quote)| !(**quote && keeps))
                .map(|(i, quote)| {
                    let table = if *quote { "tick_quotes" } else { "ticks" };
                    (table.to_owned(), (i as i64 + 1) * FRAME)
                })
                .collect();
            w.sort();
            w
        };
        prop_assert_eq!(written, want);
    }
}
