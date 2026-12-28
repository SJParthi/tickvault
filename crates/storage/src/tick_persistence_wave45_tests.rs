//! Wave 45 extracted inline tests and hardening tests for `tick_persistence`.

use super::tests::{sample_tick, scratch_dir, wal_has_it};
use super::*;
use questdb::ingress::ProtocolVersion;

// -----------------------------------------------------------------
// Off-drain flush (2026-08-25)
// -----------------------------------------------------------------

#[test]
fn offloaded_flush_hands_the_rows_off_and_does_not_touch_the_network() {
    // The whole point: a flush on the drain side must complete without a
    // network round trip. `for_test` has no sender at all, so if the
    // offload branch were skipped this would take the "QuestDB
    // unreachable" arm, rescue to disk, and return Err.
    let mut w = TickWriter::for_test(Feed::Dhan);
    w.append_tick_with_seq(&sample_tick(), 1).expect("append");
    w.append_tick_with_seq(&sample_tick(), 2).expect("append");
    let (mut producer, _sink, rx) = w.split_for_offload();
    assert_eq!(producer.pending(), 2);

    producer.flush().expect("offloaded flush must not error");

    assert_eq!(
        producer.pending(),
        0,
        "the rows left the producer once handed off"
    );
    let batch = rx.try_recv().expect("the batch must be on the queue");
    assert_eq!(batch.rows(), 2, "the batch carries the row count verbatim");
}

#[test]
fn a_sent_batch_takes_the_unbacked_mark_with_it() {
    // Review of G4-audit (2026-10-11): the mark was copied into the batch
    // and never cleared, so after ONE unbacked frame every later batch
    // read as unbacked and its rescue failure was reported as lost.
    let mut w = TickWriter::for_test(Feed::Dhan);
    w.append_tick_with_seq(&sample_tick(), 1).expect("append");
    let (mut producer, _sink, rx) = w.split_for_offload();
    producer.mark_pending_unbacked();
    producer.flush().expect("offloaded flush");
    let first = rx.try_recv().expect("first batch");
    assert!(first.unbacked, "the marked batch carries the mark");
    assert!(
        !producer.pending_unbacked(),
        "the Sent arm clears the producer's mark"
    );

    producer
        .append_tick_with_seq(&sample_tick(), 2)
        .expect("append");
    producer.flush().expect("offloaded flush");
    let second = rx.try_recv().expect("second batch");
    assert!(
        !second.unbacked,
        "a later, fully sequenced batch must read as backed"
    );
}

#[test]
fn a_full_queue_keeps_the_rows_and_never_reports_them_as_dropped() {
    // The arm that makes a BOUNDED queue safe. A full queue is
    // backpressure: the rows are still ours, still pending, and the next
    // flush retries. If this ever reported Err — or cleared `pending` —
    // the drain would either log a loss that did not happen or actually
    // lose the rows.
    let mut w = TickWriter::for_test(Feed::Dhan);
    w.append_tick_with_seq(&sample_tick(), 1).expect("append");
    let (mut producer, _sink, _rx) = w.split_for_offload();

    // Fill the queue to its depth, holding the receiver so nothing drains.
    for i in 0..FLUSH_QUEUE_DEPTH {
        producer.flush().expect("flush while the queue has room");
        // Strictly increasing, as production's `next_capture_seq` is:
        // reusing one value would exercise a shape the live writer never
        // produces.
        let seq = 2 + i64::try_from(i).expect("loop bound fits i64");
        producer
            .append_tick_with_seq(&sample_tick(), seq)
            .expect("append");
    }
    assert_eq!(producer.pending(), 1);

    producer
        .flush()
        .expect("a full queue is backpressure, never an error");

    assert_eq!(
        producer.pending(),
        1,
        "the row is RETAINED — it is still ours to flush next time"
    );
}

#[test]
fn the_producer_stops_widening_the_batch_and_spills_instead() {
    // THE condition the live measurement made load-bearing. `ticks` is
    // PARTITION BY HOUR on the exchange last-trade time, and 10% of a
    // day's ticks carry a ts over an hour behind arrival — so a wide
    // commit reopens closed hourly partitions and rewrites them. A
    // decoupled writer that accumulated without bound would have made the
    // write amplification WORSE, which is the own-goal a design pass
    // flagged before this was implemented.
    //
    // So: retaining is allowed, widening without limit is not.
    let dir = scratch_dir("offload-width-cap");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    w.append_tick_with_seq(&sample_tick(), 1).expect("append");
    let (mut producer, mut sink, _rx) = w.split_for_offload();
    sink.spill_dir = dir.clone();

    // Fill the queue so every later flush is refused.
    for i in 0..FLUSH_QUEUE_DEPTH {
        producer.flush().expect("flush while the queue has room");
        let seq = 2 + i64::try_from(i).expect("loop bound fits i64");
        producer
            .append_tick_with_seq(&sample_tick(), seq)
            .expect("append");
    }

    // Retained spans, up to the cap — rows KEPT and accumulating, nothing
    // spilled. Accumulation is the point: these rows are still ours and
    // still pending, which is what makes backpressure lossless.
    for span in 0..MAX_RETAINED_FLUSH_SPANS {
        let before = producer.pending();
        producer.flush().expect("a full queue is backpressure");
        assert_eq!(
            producer.pending(),
            before,
            "span {span} must RETAIN its rows — a retained flush neither \
             sends nor discards"
        );
        let seq = 100 + i64::from(span);
        producer
            .append_tick_with_seq(&sample_tick(), seq)
            .expect("append");
    }
    assert!(
        producer.pending() > 1,
        "retained spans accumulate — that is what makes backpressure lossless"
    );

    // One span past the cap: stop widening, spill instead.
    let capped = producer.flush();

    let msg = format!("{:#}", capped.expect_err("the width cap must report"));
    assert!(
        msg.contains("RESCUED to the spill tier"),
        "the message must say the rows are SAFE and where they went; got: {msg}"
    );
    assert!(
        !msg.contains("writer thread is gone"),
        "the writer is alive — reporting it gone would send an operator to \
         diagnose a healthy thread. Got: {msg}"
    );
    assert_eq!(
        producer.pending(),
        0,
        "the buffer was handed to the spill tier, so it is no longer pending"
    );
    assert!(
        std::fs::read_dir(&dir)
            .expect("spill dir")
            .filter_map(std::result::Result::ok)
            .count()
            >= 1,
        "the rows must be DURABLE on disk — capping width may never mean \
         dropping rows"
    );
}

// ---- buffer recycling (2026-09-22, item 44g) -------------------------

/// A spent batch with a real, non-zero capacity, for the recycle tests.
/// PF-4: `capacity` is in staged ROWS (the batch holds rows, not text).
fn spent_batch(capacity: usize) -> FlushBatch {
    FlushBatch {
        staged: StagedBatch::with_capacity_for_test(capacity),
        rows: 0,
        min_seq: 0,
        max_seq: 0,
        unbacked: false,
    }
}

#[test]
fn a_written_buffer_round_trips_back_to_the_producer_empty() {
    let dir = scratch_dir("recycle-round-trip");
    let mut w = TickWriter::for_test(Feed::Dhan);
    w.append_tick_with_seq(&sample_tick(), 1).expect("append");
    let (mut producer, mut sink, rx) = w.split_for_offload();
    sink.spill_dir = dir;
    producer.flush().expect("hand off");

    let mut batch = rx.try_recv().expect("batch queued");
    let spent_capacity = batch.staged.capacity();
    // The allocation itself, not its size: since K6 a fresh buffer is
    // pre-sized too, so equal capacity alone would not prove reuse.
    let spent_ptr = batch.staged.as_ptr_for_test();
    assert!(spent_capacity > 0, "a batch that held a row has capacity");
    // `write` rescues (no sender in for_test) and then returns the buffer.
    let _landed = sink.write(&mut batch);

    producer
        .append_tick_with_seq(&sample_tick(), 2)
        .expect("append");
    producer.flush().expect("second hand-off");
    assert_eq!(
        producer.staged.capacity(),
        spent_capacity,
        "the next batch must reuse the spent buffer, not regrow from zero"
    );
    assert_eq!(
        producer.staged.as_ptr_for_test(),
        spent_ptr,
        "the next batch must reuse the spent buffer's allocation"
    );
    assert!(
        producer.staged.is_empty(),
        "a recycled buffer must arrive EMPTY — a leftover row would be \
         written twice"
    );
}

#[test]
fn return_spare_buffer_drops_every_buffer_it_must_not_return() {
    // (case, capacity, pre-fill the lane, drop the producer, expect spares)
    let cases: [(&str, usize, bool, bool, usize); 4] = [
        ("normal buffer is returned", 1024, false, false, 1),
        (
            "oversized buffer is never returned",
            MAX_PRODUCER_ROWS + 1,
            false,
            false,
            0,
        ),
        (
            "full lane drops the spare",
            1024,
            true,
            false,
            FLUSH_QUEUE_DEPTH,
        ),
        ("gone producer drops the spare", 1024, false, true, 0),
    ];
    for (case, capacity, prefill, drop_producer, expect) in cases {
        let (producer, sink, _rx) = TickWriter::for_test(Feed::Dhan).split_for_offload();
        if prefill {
            for _ in 0..FLUSH_QUEUE_DEPTH {
                sink.return_spare_buffer(&mut spent_batch(16));
            }
        }
        let spares = if drop_producer {
            drop(producer);
            None
        } else {
            Some(producer)
        };

        let mut batch = spent_batch(capacity);
        // Must return — never block — in every case.
        sink.return_spare_buffer(&mut batch);

        assert_eq!(
            batch.staged.capacity(),
            0,
            "{case}: the spent buffer always leaves the batch"
        );
        if let Some(p) = spares {
            let lane = p.spare_buffers.as_ref().expect("split opens the lane");
            let mut got = 0;
            while let Ok(spare) = lane.try_recv() {
                assert!(spare.is_empty(), "{case}: spares are empty");
                assert!(
                    spare.capacity() <= MAX_PRODUCER_ROWS,
                    "{case}: no spare may exceed the producer bound"
                );
                got += 1;
            }
            assert_eq!(got, expect, "{case}");
        }
    }
}

// Regression: 2026-10-26 (K6) — the row buffer started at zero capacity
// and regrew by doubling inside the frames that appended to it (up to a
// 1 MiB copy, 0.27–0.35 ms in one frame on the feed_drain bench).
//
// PF-4 (2026-11-06): the drain stages rows into a pre-sized, pre-touched
// batch; the same invariant now holds for it (no regrowth, no
// reallocation below the pre-size, a spare-less hand-off reserves the
// pre-size on the flush arm).
#[test]
fn test_regression_tick_row_buffer_is_presized_and_never_regrows_on_append() {
    let mut w = TickWriter::for_test(Feed::Dhan);
    assert!(
        w.staged.capacity() >= crate::tick_stage::TICK_STAGED_ROWS_PRESIZE,
        "a new writer's staged batch is reserved up front"
    );
    let ptr = w.staged.as_ptr_for_test();
    let cap = w.staged.capacity();
    // Well under the pre-size: 2,000 rows.
    for seq in 1..=2_000_i64 {
        w.append_tick_with_seq(&sample_tick(), seq).expect("append");
    }
    assert!(!w.staged.is_empty());
    assert_eq!(w.staged.capacity(), cap, "no regrowth below the pre-size");
    assert_eq!(w.staged.as_ptr_for_test(), ptr, "no reallocation");

    // A hand-off that finds no spare waiting reserves the pre-size for
    // the next batch on the flush arm, never leaving a zero batch.
    let (mut producer, _sink, _rx) = w.split_for_offload();
    producer.flush().expect("hand off");
    assert!(producer.staged.is_empty());
    assert!(
        producer.staged.capacity() >= crate::tick_stage::TICK_STAGED_ROWS_PRESIZE,
        "the batch after a spare-less hand-off starts pre-sized"
    );
}

/// Ported 2026-11-06 (PF-4) from `a_spare_of_another_protocol_is_never_installed`.
/// A spare used to be an ILP buffer, so one of the wrong protocol had to
/// be refused. A staged batch carries no encoder, so the check moved to
/// where text is written: every scratch the writer's rows are encoded
/// into (the writer thread's, the rescue thread's, the drain's cold one)
/// is built in the writer's encoder, so a recycled spare can never make
/// the next batch speak another protocol.
#[test]
fn a_spare_of_another_protocol_is_never_installed() {
    use crate::tick_ilp::TickRowBufferKind;
    for (encoder, kind) in [
        (
            TickIlpEncoder::Library,
            TickRowBufferKind::Library(ProtocolVersion::V1),
        ),
        (TickIlpEncoder::Own, TickRowBufferKind::Own),
    ] {
        let (mut producer, sink, _rx) =
            TickWriter::for_test_with_encoder(Feed::Dhan, encoder).split_for_offload();
        let (rescue, _rescue_rx) = producer.split_rescue_offload();
        let mut spare = StagedBatch::with_capacity_for_test(4_096);
        assert!(spare.capacity() >= 4_096);
        spare.clear();
        sink.spare_return
            .as_ref()
            .expect("split opens the lane")
            .try_send(spare)
            .expect("lane has room");
        producer
            .append_tick_with_seq(&sample_tick(), 1)
            .expect("append");
        producer.flush().expect("hand off");
        assert_eq!(sink.encode_buf.kind(), kind, "{encoder:?}: writer scratch");
        assert_eq!(
            rescue.scratch.borrow().kind(),
            kind,
            "{encoder:?}: rescue scratch"
        );
        assert_eq!(
            producer.cold_encode.kind(),
            kind,
            "{encoder:?}: cold scratch"
        );
        // The spare (4,096 rows) was installed, then reserved to the
        // pre-size on the flush arm.
        assert!(
            producer.staged.capacity() >= crate::tick_stage::TICK_STAGED_ROWS_PRESIZE,
            "{encoder:?}: the next batch starts pre-sized"
        );
    }
}

// Regression: 2026-11-16: a ring wait could not be traced to a
// spare-less hand-off, which reserves and touches a fresh 4.5 MiB batch
// on the drain. The fresh-reserve count moves only when no spare (of
// the pre-size) is waiting.
#[test]
fn test_regression_fresh_reserve_is_counted_only_when_no_spare_waits() {
    let (mut producer, sink, _rx) = TickWriter::for_test(Feed::Dhan).split_for_offload();
    let start = producer.flush_counters.stage_presize_fresh_count;
    // No spare waiting: the hand-off reserves fresh.
    producer
        .append_tick_with_seq(&sample_tick(), 1)
        .expect("append");
    producer.flush().expect("hand off");
    assert_eq!(
        producer.flush_counters.stage_presize_fresh_count,
        start + 1,
        "no spare waited, so the hand-off reserved a fresh batch"
    );
    // A pre-sized spare waiting: the hand-off takes it, no reserve.
    sink.return_spare_buffer(&mut spent_batch(
        crate::tick_stage::TICK_STAGED_ROWS_PRESIZE,
    ));
    producer
        .append_tick_with_seq(&sample_tick(), 2)
        .expect("append");
    producer.flush().expect("hand off");
    assert_eq!(
        producer.flush_counters.stage_presize_fresh_count,
        start + 1,
        "a waiting pre-sized spare must not count as a fresh reserve"
    );
    // A spare smaller than the pre-size is grown, which is a reserve.
    sink.return_spare_buffer(&mut spent_batch(512));
    producer
        .append_tick_with_seq(&sample_tick(), 3)
        .expect("append");
    producer.flush().expect("hand off");
    assert_eq!(producer.flush_counters.stage_presize_fresh_count, start + 2);
}

#[test]
fn a_full_queue_does_not_swallow_a_waiting_spare() {
    // The spare is taken only AFTER a successful hand-off. On the Full arm
    // the retained buffer comes back into the producer; a spare taken
    // earlier would have been silently dropped.
    let (mut producer, sink, _rx) = TickWriter::for_test(Feed::Dhan).split_for_offload();
    for i in 0..FLUSH_QUEUE_DEPTH {
        let seq = 1 + i64::try_from(i).expect("loop bound fits i64");
        producer
            .append_tick_with_seq(&sample_tick(), seq)
            .expect("append");
        producer.flush().expect("fills the queue");
    }
    // Drain whatever spares the fills could have taken (none: lane empty).
    sink.return_spare_buffer(&mut spent_batch(512));
    producer
        .append_tick_with_seq(&sample_tick(), 99)
        .expect("append");
    producer.flush().expect("backpressure is not a failure");
    assert_eq!(producer.pending(), 1, "the row is retained");
    let lane = producer.spare_buffers.as_ref().expect("lane");
    assert!(
        lane.try_recv().is_ok(),
        "the spare must still be waiting — the Full arm must not take it"
    );
}

#[test]
fn the_sink_reports_zero_rows_when_the_flush_fails() {
    // The sink's row count is what feeds `record_ticks`. A failed write
    // must return 0 so feed health DECAYS; returning the batch size would
    // forge liveness during a database outage, which is the exact
    // false-OK `flush_and_record`'s own docstring warns about.
    let dir = scratch_dir("offload-sink-fail");
    let mut w = TickWriter::for_test(Feed::Dhan);
    w.append_tick_with_seq(&sample_tick(), 1).expect("append");
    let (mut producer, mut sink, rx) = w.split_for_offload();
    sink.spill_dir = dir.clone();
    producer.flush().expect("hand off");

    let mut batch = rx.try_recv().expect("batch queued");
    // The sink has no sender (for_test), so the write must fail.
    let landed = sink.write(&mut batch);

    assert_eq!(landed, 0, "a failed write lands zero rows");
    let rescued: Vec<_> = std::fs::read_dir(&dir)
        .expect("spill dir")
        .filter_map(std::result::Result::ok)
        .collect();
    assert_eq!(
        rescued.len(),
        1,
        "the payload was RESCUED to the spill tier, not dropped"
    );
}

/// A local ILP endpoint that counts the requests it answers (B1).
fn counting_ilp_server() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = std::sync::Arc::clone(&hits);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = [0u8; 65_536];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        }
    });
    (port, hits)
}

/// Regression, B1 (2026-11-13): with its table not keyed, the live writer
/// thread must NOT post (QuestDB would create `ticks` in a shape that can
/// never take the DEDUP key); the batch is rescued to the spill instead.
/// The open-gate half proves the server would have been reached.
#[test]
fn test_regression_tick_sink_never_posts_into_an_unkeyed_table() {
    for (gate_open, expect_hits) in [(false, 0_usize), (true, 1)] {
        let dir = scratch_dir(if gate_open {
            "b1-gate-open"
        } else {
            "b1-gate-shut"
        });
        let (port, hits) = counting_ilp_server();
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: port,
            pg_port: 1,
            ilp_port: 1,
        };
        let gate: fn(&[crate::ilp_table_gate::GatedTable]) -> bool =
            if gate_open { |_| true } else { |_| false };
        let mut w = TickWriter::new(&cfg, Feed::Dhan).with_table_gate_for_test(gate);
        w.append_tick_with_seq(&sample_tick(), 1).expect("append");
        let (mut producer, mut sink, rx) = w.split_for_offload();
        sink.spill_dir = dir.clone();
        producer.flush().expect("hand off");
        let mut batch = rx.try_recv().expect("batch queued");
        let landed = sink.write(&mut batch);
        let spilled = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), expect_hits);
        if gate_open {
            assert_eq!(landed, 1, "an open gate posts");
        } else {
            assert_eq!(landed, 0, "a shut gate lands nothing");
            assert_eq!(spilled, 1, "the rows are rescued to the spill, not dropped");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Regression, B1 review 2 (2026-11-13): with `ticks` / `tick_quotes`
/// keyed and only `feed_aux_packets` not, the writer thread posts the
/// tick rows and sets ONLY the aux rows aside to the spill. Before, one
/// gate covered all three tables, so an auxiliary table that could not be
/// keyed held every live tick out of QuestDB for the whole session.
#[test]
fn test_regression_an_unkeyed_aux_table_does_not_hold_the_ticks() {
    let dir = scratch_dir("b1-aux-only-shut");
    let (port, hits) = counting_ilp_server();
    let cfg = QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port: port,
        pg_port: 1,
        ilp_port: 1,
    };
    let gate: fn(&[crate::ilp_table_gate::GatedTable]) -> bool =
        |t| !t.contains(&crate::ilp_table_gate::GatedTable::FeedAuxPackets);
    let mut w = TickWriter::new(&cfg, Feed::Dhan).with_table_gate_for_test(gate);
    w.append_tick_with_seq(&sample_tick(), 1).expect("append");
    let aux = AuxPacketRow::from_header(
        AuxPacketKind::MarketStatus,
        13,
        0,
        1_779_951_600_111_000_000,
        1_779_951_600_111_000_000,
    )
    .expect("row");
    w.append_aux(&aux).expect("append aux");
    let (mut producer, mut sink, rx) = w.split_for_offload();
    sink.spill_dir = dir.clone();
    producer.flush().expect("hand off");
    let mut batch = rx.try_recv().expect("batch queued");
    let landed = sink.write(&mut batch);
    assert_eq!(landed, 1, "the tick row is posted");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let files: Vec<_> = std::fs::read_dir(&dir)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    assert_eq!(files.len(), 1, "the aux row is set aside, not dropped");
    let text = std::fs::read_to_string(&files[0]).expect("spill text");
    assert!(text.starts_with("feed_aux_packets"), "{text}");
    assert!(!text.contains("\nticks") && !text.starts_with("ticks"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression, B1 review 3 (2026-11-13): with only `ticks` keyed, the
/// writer thread posts the tick row and sets the `tick_quotes` and the
/// `feed_aux_packets` rows aside, each to its OWN file. A tick batch
/// rescued later the same hour lands in the tick rescue file, which holds
/// no row of a table the replay is holding. Before, the quote rows held
/// the whole batch (one gate for `ticks` and `tick_quotes`) and the aux
/// rows went into `ticks-<feed>-<hour>.ilp`, so the replay held every
/// later rescued tick of that hour behind `feed_aux_packets`.
#[test]
fn test_regression_held_tables_are_set_aside_to_their_own_spill_files() {
    let dir = scratch_dir("b1r3-held-files");
    let (port, hits) = counting_ilp_server();
    let cfg = QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port: port,
        pg_port: 1,
        ilp_port: 1,
    };
    let only_ticks: fn(&[GatedTable]) -> bool = |t| t == [GatedTable::Ticks];
    let mut w = TickWriter::new(&cfg, Feed::Dhan).with_table_gate_for_test(only_ticks);
    w.append_tick_with_seq(&sample_tick(), 1).expect("append");
    w.append_tick_quote_with_seq(&sample_tick(), 2)
        .expect("append quote");
    let aux = AuxPacketRow::from_header(
        AuxPacketKind::MarketStatus,
        13,
        0,
        1_779_951_600_111_000_000,
        1_779_951_600_111_000_000,
    )
    .expect("row");
    w.append_aux(&aux).expect("append aux");
    let (mut producer, mut sink, rx) = w.split_for_offload();
    sink.spill_dir = dir.clone();
    producer.flush().expect("hand off");
    let mut batch = rx.try_recv().expect("batch queued");
    assert_eq!(sink.write(&mut batch), 1, "the tick row is posted");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    // A later tick batch rescued the same hour (QuestDB refusing it here
    // stands in for a stall): it goes to the tick rescue file.
    producer
        .append_tick_with_seq(&sample_tick(), 3)
        .expect("append");
    producer.flush().expect("hand off");
    let mut later = rx.try_recv().expect("batch queued");
    sink.sender = None;
    assert_eq!(sink.write(&mut later), 0, "rescued");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    assert_eq!(names.len(), 3, "{names:?}");
    for (name, table) in names
        .iter()
        .zip(["feed_aux_packets,", "tick_quotes,", "ticks,"])
    {
        let text = std::fs::read_to_string(dir.join(name)).expect("spill text");
        assert!(!text.is_empty(), "{name}");
        assert!(
            text.lines().all(|l| l.starts_with(table)),
            "{name} must hold only {table} rows: {text}"
        );
    }
    assert!(names[0].starts_with("held-feed_aux_packets-dhan-"));
    assert!(names[1].starts_with("held-tick_quotes-dhan-"));
    assert!(names[2].starts_with("ticks-dhan-"));
    for name in &names {
        assert!(
            crate::tick_spill_replay::spill_file_hour(&dir.join(name)).is_some(),
            "the replay must still read the hour of {name}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression, B1 review 3 (2026-11-13): the ensure judges `ticks` and
/// `tick_quotes` on their own key statements. A stand-in that refuses
/// only the `tick_quotes` DEDUP (QuestDB created that table itself) must
/// leave `ticks` keyed. Before, one chained verdict left `ticks` unkeyed
/// too and every live tick of the session went to the spill.
#[tokio::test]
async fn test_regression_a_refused_tick_quotes_key_leaves_ticks_keyed() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buf = [0u8; 8_192];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let head = String::from_utf8_lossy(&request);
            let refuse = head.contains("tick_quotes") && head.contains("DEDUP");
            let reply: &[u8] = if refuse {
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
            };
            let _ = stream.write_all(reply);
        }
    });
    let cfg = QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port: port,
        pg_port: 1,
        ilp_port: 1,
    };
    let verdict = ensure_ticks_tables_verdict(&cfg).await;
    assert!(!verdict.every_statement_accepted);
    assert!(verdict.ticks.accepted, "ticks keyed on its own statements");
    assert!(!verdict.ticks.refused_by_server);
    assert!(!verdict.tick_quotes.accepted);
    assert!(
        verdict.tick_quotes.refused_by_server,
        "only tick_quotes is probed for an auto-created shape"
    );
}

/// The unsplit (synchronous) arm: a batch with no aux row is not held by
/// an unkeyed auxiliary table (B1 review 2).
#[test]
fn test_sync_flush_posts_ticks_while_only_the_aux_table_is_unkeyed() {
    let (port, hits) = counting_ilp_server();
    let cfg = QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port: port,
        pg_port: 1,
        ilp_port: 1,
    };
    let gate: fn(&[crate::ilp_table_gate::GatedTable]) -> bool =
        |t| !t.contains(&crate::ilp_table_gate::GatedTable::FeedAuxPackets);
    let mut w = TickWriter::new(&cfg, Feed::Dhan).with_table_gate_for_test(gate);
    w.append_tick_with_seq(&sample_tick(), 1).expect("append");
    w.flush().expect("a ticks-only batch posts");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// The drain must not write the rescue file itself.
///
/// This is the defect the split exists to remove: `discard_pending` used to
/// do `create_dir_all`, a `read_dir` + per-entry `metadata()` walk of the
/// spill directory AND its quarantine subdirectory, a live free-space probe
/// (a forked `df` until 2026-10-12, one `statvfs` call since), and up to
/// 32 MiB of file write —
/// all on the frame-drain task, and all at the one moment the disk is
/// already wedged, because the cut that calls it only trips when the flush
/// queue has been full for several consecutive flushes.
#[test]
fn a_split_writer_hands_the_rescue_off_instead_of_writing_it() {
    let dir = scratch_dir("rescue-handoff");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (_sink, rx) = w.split_rescue_offload();

    w.append_tick_with_seq(&sample_tick(), 1).expect("append");
    assert_eq!(w.pending(), 1);

    let rescued = w.discard_pending();

    assert_eq!(rescued, 1, "the rows are accounted for either way");
    assert_eq!(w.pending(), 0, "the producer must let go of them");
    let batch = rx
        .try_recv()
        .expect("the payload must be on the rescue queue, not on disk");
    assert_eq!(batch.rows(), 1);
    assert!(
        std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0) == 0,
        "the drain must not have touched the spill directory"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Settles every queued and parked rescue batch through the sink, so the
/// watermark floors they hold are released for the other tests sharing
/// the process-wide floor table.
fn settle_rescues(
    w: &mut TickWriter,
    sink: &TickRescueSink,
    rx: &std::sync::mpsc::Receiver<RescueBatch>,
) {
    loop {
        while let Ok(batch) = rx.try_recv() {
            sink.rescue(&batch);
        }
        if w.parked_rescue.is_empty() {
            break;
        }
        let _ = w.flush();
    }
}

/// A full rescue queue falls back to the OLD behaviour, never to a drop.
///
/// The whole point of the fallback: a slow drain is bad, a lost tick is
/// worse. If this ever became a refusal, the change would have traded a
/// stall for exactly the loss it was built to prevent.
///
/// Since 2026-09-26 (audit fix PR3) this holds for rows with NO
/// write-ahead-log backing (a minted sequence, as `append_tick` uses).
/// WAL-backed rows are deferred to the WAL instead — see
/// `full_rescue_queue_defers_to_wal_without_file_io`.
///
/// H4 (2026-10-03): the drain first PARKS such a batch in RAM, up to
/// [`PARKED_RESCUE_MAX_BATCHES`]; only past that bound does it write inline.
#[test]
fn a_full_rescue_queue_writes_inline_rather_than_dropping() {
    let dir = scratch_dir("rescue-full");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (sink, rx) = w.split_rescue_offload();

    // Fill the queue, then the park, with nothing draining.
    for _ in 0..RESCUE_QUEUE_DEPTH + PARKED_RESCUE_MAX_BATCHES {
        w.append_tick(&sample_tick()).expect("append");
        assert_eq!(w.discard_pending(), 1);
    }
    assert_eq!(
        std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0),
        0,
        "queue and park absorb the burst without a file write on the drain"
    );
    // The next one fits nowhere and must therefore land on disk.
    w.append_tick(&sample_tick()).expect("append");
    assert_eq!(w.discard_pending(), 1);

    let files = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
    assert!(
        files > 0,
        "with the queue and the park full the rescue must have been written inline"
    );
    settle_rescues(&mut w, &sink, &rx);
    let _ = std::fs::remove_dir_all(&dir);
}

/// H4: a parked batch reaches the rescue thread on the next flush once the
/// queue has room, even with nothing pending, and oldest first.
#[test]
fn test_regression_h4_a_parked_rescue_is_handed_on_by_the_next_flush() {
    let dir = scratch_dir("h4-park-retry");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (sink, rx) = w.split_rescue_offload();
    for _ in 0..RESCUE_QUEUE_DEPTH + 2 {
        w.append_tick(&sample_tick()).expect("append");
        assert_eq!(w.discard_pending(), 1);
    }
    assert_eq!(w.parked_rescue.len(), 2, "two batches parked");
    // The rescue thread takes what was queued.
    let mut settled = Vec::new();
    for _ in 0..RESCUE_QUEUE_DEPTH {
        settled.push(rx.try_recv().expect("queued"));
    }
    w.flush()
        .expect("nothing pending; the flush still retries the park");
    assert!(
        w.parked_rescue.is_empty(),
        "the park emptied into the queue"
    );
    assert_eq!(w.parked_rescue_slots, 0);
    settled.extend(rx.try_iter());
    assert_eq!(
        settled.len(),
        RESCUE_QUEUE_DEPTH + 2,
        "both parked batches were handed on"
    );
    assert_eq!(
        std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0),
        0,
        "nothing was written on the drain"
    );
    for batch in &settled {
        sink.rescue(batch);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// H4: shutdown hands every parked batch to the rescue thread before the
/// queue closes, so nothing parked is left behind.
#[test]
fn test_regression_h4_closing_the_rescue_queue_hands_on_the_park() {
    let dir = scratch_dir("h4-park-close");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (sink, rx) = w.split_rescue_offload();
    for _ in 0..RESCUE_QUEUE_DEPTH + 1 {
        w.append_tick(&sample_tick()).expect("append");
        assert_eq!(w.discard_pending(), 1);
    }
    assert_eq!(w.parked_rescue.len(), 1);
    for _ in 0..RESCUE_QUEUE_DEPTH {
        sink.rescue(&rx.try_recv().expect("queued"));
    }
    w.close_rescue_offload();
    assert!(w.parked_rescue.is_empty());
    let handed: Vec<_> = rx.try_iter().collect();
    assert_eq!(handed.len(), 1, "the parked batch reached the thread");
    for batch in &handed {
        sink.rescue(batch);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// H4: a parked batch whose rescue thread dies is written inline on the
/// next retry, never dropped.
#[test]
fn test_regression_h4_a_parked_rescue_survives_a_dead_rescue_thread() {
    let dir = scratch_dir("h4-park-dead");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (sink, rx) = w.split_rescue_offload();
    for _ in 0..RESCUE_QUEUE_DEPTH + 1 {
        w.append_tick(&sample_tick()).expect("append");
        assert_eq!(w.discard_pending(), 1);
    }
    assert_eq!(w.parked_rescue.len(), 1);
    while let Ok(batch) = rx.try_recv() {
        sink.rescue(&batch);
    }
    // The thread dies with the batch still parked.
    drop(rx);
    let _ = w.flush();
    assert!(w.parked_rescue.is_empty());
    assert!(
        std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0) > 0,
        "the parked rows must be on disk"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Audit K1: the shutdown hand-off never waits past its deadline.
#[test]
fn test_hand_off_before_sends_gives_back_on_gone_and_times_out_on_full() {
    let (tx, rx) = std::sync::mpsc::sync_channel::<u32>(1);
    let far = std::time::Instant::now() + std::time::Duration::from_secs(60);
    assert!(matches!(
        hand_off_before(&tx, 1, far),
        ShutdownHandOff::Sent
    ));
    // Full, receiver alive, never drained: the deadline gives it back.
    let started = std::time::Instant::now();
    let soon = started + std::time::Duration::from_millis(50);
    let timed = hand_off_before(&tx, 2, soon);
    assert!(
        matches!(timed, ShutdownHandOff::TimedOut(2)),
        "expected a timeout with payload 2, got {timed:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "bounded by the deadline plus one poll"
    );
    drop(rx);
    let gone = hand_off_before(&tx, 3, far);
    assert!(
        matches!(gone, ShutdownHandOff::Gone(3)),
        "expected gone with payload 3, got {gone:?}"
    );
}

/// Audit K1: a rescue thread that is alive but never takes a batch (a
/// wedged disk) no longer holds the shutdown: the parked batches are
/// written inline once the budget passes. Before K1 this test hung on
/// the blocking `send`.
#[test]
fn test_regression_k1_shutdown_hand_off_has_a_deadline() {
    let dir = scratch_dir("k1-park-deadline");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (_sink, rx) = w.split_rescue_offload();
    for _ in 0..RESCUE_QUEUE_DEPTH + 2 {
        w.append_tick(&sample_tick()).expect("append");
        assert_eq!(w.discard_pending(), 1);
    }
    assert_eq!(w.parked_rescue.len(), 2, "two batches parked");
    // `rx` stays alive and is never drained: the queue stays full.
    let started = std::time::Instant::now();
    w.close_rescue_offload();
    let took = started.elapsed();
    assert!(
        took < RESCUE_SHUTDOWN_HANDOFF_BUDGET + std::time::Duration::from_secs(3),
        "the close returned in {took:?}, within the budget"
    );
    assert!(w.parked_rescue.is_empty());
    assert!(
        std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0) > 0,
        "the parked rows were written inline, not dropped"
    );
    drop(rx);
    let _ = std::fs::remove_dir_all(&dir);
}

/// H4: WAL-backed rows are never parked; the WAL defers them as before.
#[test]
fn test_regression_h4_wal_backed_rows_are_deferred_not_parked() {
    let dir = scratch_dir("h4-park-backed");
    let mut w = TickWriter::for_test(Feed::Dhan)
        .with_spill_dir_for_test(dir.clone())
        .with_wal_defer_check_for_test(wal_has_it);
    let (sink, rx) = w.split_rescue_offload();
    for k in 0..RESCUE_QUEUE_DEPTH as i64 + 1 {
        w.append_tick_with_seq(&sample_tick(), (1 << 20) + k)
            .expect("append");
        assert_eq!(w.discard_pending(), 1);
    }
    assert!(w.parked_rescue.is_empty(), "backed rows go to the WAL");
    settle_rescues(&mut w, &sink, &rx);
    let _ = std::fs::remove_dir_all(&dir);
}

/// H4: the park stays within its byte bound, and the bound is the same
/// on the tick and depth writers. PF-4 (2026-11-06): the tick park holds
/// staged rows, so its bound is rows; the TEXT those rows can encode to is
/// still exactly the depth park's 128 MiB, and the RAM they hold is below it.
#[test]
fn the_rescue_park_is_bounded_like_the_depth_one() {
    assert_eq!(
        PARKED_RESCUE_MAX_BATCHES,
        crate::depth_persistence::DEPTH_PARKED_RESCUE_MAX_BATCHES
    );
    assert_eq!(
        PARKED_RESCUE_MAX_ROWS * crate::tick_stage::MAX_ILP_LINE_BYTES,
        crate::depth_persistence::DEPTH_PARKED_RESCUE_MAX_BYTES,
        "the parked rows' worst-case text equals the depth park's bound"
    );
    assert_eq!(
        PARKED_RESCUE_MAX_BYTES,
        PARKED_RESCUE_MAX_ROWS * crate::tick_stage::STAGED_SLOT_BYTES
    );
    assert!(PARKED_RESCUE_MAX_BYTES <= 128 * 1024 * 1024);
}

/// A writer that was never split behaves exactly as before.
#[test]
fn an_unsplit_writer_still_rescues_inline() {
    let dir = scratch_dir("rescue-unsplit");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    w.append_tick_with_seq(&sample_tick(), 1).expect("append");

    assert_eq!(w.discard_pending(), 1);
    assert!(
        std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0) > 0,
        "no rescue channel means the old synchronous path, unchanged"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Closing the rescue queue must leave the writer rescuing inline, not
/// refusing — the end-of-session rows still have to reach the spill tier.
#[test]
fn closing_the_rescue_queue_restores_the_inline_path() {
    let dir = scratch_dir("rescue-closed");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (_sink, _rx) = w.split_rescue_offload();
    w.close_rescue_offload();

    w.append_tick_with_seq(&sample_tick(), 1).expect("append");
    assert_eq!(w.discard_pending(), 1);
    assert!(
        std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0) > 0,
        "after close the rescue must still land on disk"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The queue is deliberately shallow: every payload in it is rows that
/// exist nowhere else, so depth here is a crash-loss window.
#[test]
fn the_rescue_queue_is_shallow_on_purpose() {
    assert!(
        RESCUE_QUEUE_DEPTH >= 1 && RESCUE_QUEUE_DEPTH <= 4,
        "one payload in flight plus a slot to hand the next one over; \
         deeper holds more rows that exist only in this process"
    );
}

#[test]
fn a_writer_that_was_never_split_behaves_exactly_as_before() {
    // The offload is opt-in at ONE call site. Every other caller — and
    // every existing test — must be untouched, so a writer that was never
    // split still takes the synchronous no-sender arm and still rescues.
    let dir = scratch_dir("offload-unsplit");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    w.append_tick_with_seq(&sample_tick(), 1).expect("append");

    let err = w.flush().expect_err("no sender is still an error");

    assert!(
        format!("{err:#}").contains("no ILP sender"),
        "unchanged message, got: {err:#}"
    );
    assert_eq!(w.pending(), 0, "the buffer was cleared by the rescue");
    assert_eq!(
        std::fs::read_dir(&dir)
            .expect("spill dir")
            .filter_map(std::result::Result::ok)
            .count(),
        1,
        "the synchronous rescue tier still runs for an unsplit writer"
    );
}

/// 2026-10-13 (top_volume spill plan item 1): the tick spill now runs
/// through the shared `spill_failed_ilp_to`, fed `tick_spill_spec`. This
/// pins that the spec is built from exactly the constants the tick-only
/// function used, so the tick tier's file name, ceiling, reserves, blind
/// policy and drain total are unchanged.
#[test]
fn test_spill_failed_ilp_to_with_tick_spill_spec_reproduces_the_old_file_name_and_reserve() {
    let dir = scratch_dir("tick-spec");
    let spec = tick_spill_spec(&dir, Feed::Dhan);
    assert_eq!(spec.dir, dir.as_path());
    assert_eq!(spec.file_prefix, "ticks");
    assert_eq!(spec.feed, Feed::Dhan);
    assert_eq!((spec.ceiling)(), tick_spill_max_bytes());
    assert_eq!(
        spec.ceiling_kind,
        SpillCeilingKind::Soft {
            reserve: SPILL_SOFT_CEILING_FREE_RESERVE_BYTES
        }
    );
    assert_eq!(spec.free_reserve, SPILL_MIN_FREE_HEADROOM_BYTES);
    assert_eq!(spec.blind, BlindWritePolicy::FailOpen);
    assert_eq!(spec.tier, SpillTier::Tick);
    assert!(
        spec.drain_held
            .is_some_and(|cache| std::ptr::eq(cache, &TICK_DRAIN_SPILL_HELD)),
        "the tick spec must keep the drain's remembered folder total"
    );

    // The file name is the pre-2026-10-13 one: `ticks-<feed>-<unix hour>.ilp`.
    let path = spill_failed_ilp(
        &dir,
        b"t\n",
        Feed::Dhan,
        1_700_000_000,
        SPILL_SYNC_OFF_DRAIN,
    )
    .expect("spill");
    assert_eq!(
        path.file_name().and_then(|n| n.to_str()),
        Some("ticks-dhan-472222.ilp")
    );
    // The wrapper and the shared function with the tick spec are one
    // path: both append to the same file.
    let same = spill_failed_ilp_to(&spec, b"u\n", 1_700_000_000, SPILL_SYNC_OFF_DRAIN)
        .expect("spill through the shared function");
    assert_eq!(same, path);
    assert_eq!(std::fs::read(&path).expect("readable"), b"t\nu\n".to_vec());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_spill_tier_labels_are_the_counter_labels() {
    // The labels double as `tv_spill_free_probe_blind_total{tier}` values,
    // which the boot seed pre-registers by the same literals.
    assert_eq!(SpillTier::Tick.label(), "tick");
    // Counting with no recorder installed must not panic.
    SpillTier::Tick.count_free_probe_blind();
}

#[test]
fn spill_failed_ilp_writes_the_payload_verbatim_so_it_can_be_replayed() {
    // The whole point of storing ILP text rather than a bespoke format:
    // the file IS a valid QuestDB /write body. If this ever stored a
    // re-encoded shape, the documented one-command recovery would be a
    // lie and nobody would find out until they needed it.
    let dir = scratch_dir("verbatim");
    let payload = b"ticks,feed=dhan,segment=IDX_I security_id=13i 1700000000000000000\n";
    let path = spill_failed_ilp(
        &dir,
        payload,
        Feed::Dhan,
        1_700_000_000,
        SPILL_SYNC_OFF_DRAIN,
    )
    .expect("spill writes to a fresh dir");
    let written = std::fs::read(&path).expect("spill file is readable");
    assert_eq!(
        written.as_slice(),
        payload,
        "the spill must be byte-identical to the ILP the flush would have sent"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn spill_failed_ilp_appends_rather_than_truncating_a_second_failure() {
    // Two failures in one hour land in the same file. Truncating would
    // silently discard the first episode's rows while reporting both as
    // rescued -- a false-OK inside the rescue itself.
    let dir = scratch_dir("append");
    let first = b"ticks first=1i 1700000000000000000\n";
    let second = b"ticks second=2i 1700000000000000001\n";
    let p1 = spill_failed_ilp(&dir, first, Feed::Dhan, 1_700_000_000, SPILL_SYNC_OFF_DRAIN)
        .expect("first spill");
    let p2 = spill_failed_ilp(
        &dir,
        second,
        Feed::Dhan,
        1_700_000_000,
        SPILL_SYNC_OFF_DRAIN,
    )
    .expect("second spill");
    assert_eq!(p1, p2, "same feed, same hour, same file");
    let written = std::fs::read(&p1).expect("readable");
    let mut expected = first.to_vec();
    expected.extend_from_slice(second);
    assert_eq!(written, expected, "both episodes survive");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Audit K1: a torn fragment (no final newline) left by a failed append
/// is ended before the next append, so the next row is not joined onto
/// it. Bite: drop the `file_ends_mid_line` guard and the file reads
/// `...torntrue second=...` on one line.
#[test]
fn test_regression_spill_append_ends_a_torn_fragment_first() {
    let dir = scratch_dir("torn-fragment");
    let first = b"ticks first=1i 1700000000000000000\n";
    let p1 = spill_failed_ilp(&dir, first, Feed::Dhan, 1_700_000_000, SPILL_SYNC_OFF_DRAIN)
        .expect("first spill");
    // A failed partial write: a fragment with no newline.
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&p1)
            .expect("open"); // APPROVED: test
        f.write_all(b"ticks torn").expect("fragment"); // APPROVED: test
    }
    let second = b"ticks second=2i 1700000000000000001\n";
    let p2 = spill_failed_ilp(
        &dir,
        second,
        Feed::Dhan,
        1_700_000_000,
        SPILL_SYNC_OFF_DRAIN,
    )
    .expect("second spill");
    assert_eq!(p1, p2);
    let written = std::fs::read(&p1).expect("readable");
    let mut expected = first.to_vec();
    expected.extend_from_slice(b"ticks torn torn torn_spill_line\n");
    expected.extend_from_slice(second);
    assert_eq!(written, expected, "the second row stays on its own line");
    // A file that already ends in a newline gets no extra byte.
    assert!(!file_ends_mid_line(&std::fs::File::open(&p1).expect("open")).expect("probe"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn spill_failed_ilp_separates_feeds_and_hours() {
    // Bounded file count with a replayable granularity: an operator
    // repairing a known-bad window must not have to re-ingest the day.
    let dir = scratch_dir("split");
    let a = spill_failed_ilp(
        &dir,
        b"a\n",
        Feed::Dhan,
        1_700_000_000,
        SPILL_SYNC_OFF_DRAIN,
    )
    .expect("a");
    let b = spill_failed_ilp(
        &dir,
        b"b\n",
        Feed::Dhan,
        1_700_003_600,
        SPILL_SYNC_OFF_DRAIN,
    )
    .expect("b");
    assert_ne!(a, b, "a different hour is a different file");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn spill_dir_bytes_sums_only_files_and_survives_an_unreadable_dir() {
    // Non-vacuity plus the fail-soft arm: failing to MEASURE the cap must
    // not fail the rescue the cap protects, so a missing dir reads 0
    // rather than propagating.
    let dir = scratch_dir("bytes");
    assert_eq!(
        spill_dir_bytes(&dir),
        0,
        "a dir that does not exist reads 0"
    );
    spill_failed_ilp(
        &dir,
        b"0123456789",
        Feed::Dhan,
        1_700_000_000,
        SPILL_SYNC_OFF_DRAIN,
    )
    .expect("spill");
    assert_eq!(spill_dir_bytes(&dir), 10, "exactly the bytes written");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Quarantined files count toward the spill ceiling.
///
/// Before 2026-08-28 `spill_dir_bytes` was non-recursive and `quarantine/`
/// is a subdirectory, so files the replay set aside as permanently refused
/// counted toward NOTHING — not this ceiling and not any free-space check.
/// They grew without any bound at all, on the same volume that filled
/// completely on 2026-08-25 and WAL-suspended fifteen tables.
///
/// They are not junk: a whole file is quarantined because ONE row is
/// malformed, and a recorded case had 1,292 good rows out of 1,293. So this
/// was real tick data silently consuming the disk.
#[test]
fn quarantined_bytes_count_toward_the_spill_ceiling() {
    let dir = scratch_dir("quarantine-counts");
    spill_failed_ilp(
        &dir,
        b"0123456789",
        Feed::Dhan,
        1_700_000_000,
        SPILL_SYNC_OFF_DRAIN,
    )
    .expect("spill");
    assert_eq!(spill_dir_bytes(&dir), 10, "baseline: the live spill file");

    let q = dir.join(crate::tick_spill_replay::QUARANTINE_DIR);
    std::fs::create_dir_all(&q).expect("quarantine dir");
    std::fs::write(q.join("refused-0001.ilp"), b"abcdefghijklmno").expect("quarantined file");

    assert_eq!(
        spill_dir_bytes(&dir),
        25,
        "a quarantined file must count against the ceiling — uncounted, it \
         grows without bound and consumes the volume instead, which is what \
         took fifteen tables down on 2026-08-25"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The descent is exactly one level. A directory nested INSIDE quarantine is
/// not walked, so this can never become an unbounded filesystem sweep on a
/// path that runs before every rescue.
#[test]
fn the_spill_size_walk_descends_exactly_one_level() {
    let dir = scratch_dir("quarantine-depth");
    let q = dir.join(crate::tick_spill_replay::QUARANTINE_DIR);
    let deeper = q.join("nested");
    std::fs::create_dir_all(&deeper).expect("nested dir");
    std::fs::write(q.join("counted.ilp"), b"12345").expect("counted");
    std::fs::write(deeper.join("ignored.ilp"), b"9999999999").expect("ignored");

    assert_eq!(
        spill_dir_bytes(&dir),
        5,
        "only the quarantine directory itself is walked; going deeper would \
         make a pre-rescue sizing call an unbounded tree walk"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_spill_ceiling_is_a_real_bound_that_scales_with_the_volume() {
    // A rescue that can fill the root volume is not a rescue: QuestDB and
    // the frame WAL share this disk. Past the ceiling the rows are dropped
    // and counted -- an honest failure, never a hidden one.
    //
    // But the ceiling must also be big enough to actually rescue. The
    // fixed 512 MiB it replaced was 0.26% of the 200 GB volume, and on
    // 2026-08-25 it refused a boot-time rescue and 1,695,983 ticks were
    // lost permanently in one event.
    assert!(
        TICK_SPILL_MIN_MAX_BYTES > 0,
        "the floor must be a real bound"
    );
    let ceiling = tick_spill_max_bytes();
    assert!(
        ceiling >= TICK_SPILL_MIN_MAX_BYTES,
        "the derived ceiling must never be SMALLER than the old fixed cap — \
         this change exists to stop losing ticks, not to tighten the bound"
    );
    // Resolved once: the enforcement can never disagree with a logged value.
    assert_eq!(ceiling, tick_spill_max_bytes(), "must be memoised");
    // And it must stay a small fraction, whatever the disk.
    assert!(
        TICK_SPILL_VOLUME_FRACTION >= 16,
        "the tier must never be able to threaten the database it rescues from"
    );
    assert_eq!(TICK_SPILL_DIR, "data/spill/ticks");
}

#[test]
fn discard_pending_on_an_empty_buffer_writes_no_spill_file() {
    // Non-vacuity for the whole rescue: a healthy writer must never touch
    // the spill path. Without this, a rescue that fired unconditionally
    // would pass every test above while writing a file per flush.
    let mut writer = TickWriter::for_test(Feed::Dhan);
    assert_eq!(
        writer.discard_pending(),
        0,
        "nothing pending, nothing rescued"
    );
}

#[test]
fn discard_pending_rescues_real_rows_to_the_spill_instead_of_dropping_them() {
    // The behaviour that actually matters, exercised through the REAL
    // path rather than the helper. 1,377 unrepeatable ticks were dropped
    // on 2026-08-21 by the code this replaces; this asserts they would
    // now be on disk and replayable.
    let dir = scratch_dir("rescue");
    let mut writer = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    writer
        .append_tick(&sample_tick())
        .expect("a tick buffers without a sender");
    assert_eq!(writer.pending(), 1, "one row is pending");

    let moved = writer.discard_pending();

    assert_eq!(moved, 1, "the row left the buffer");
    assert_eq!(writer.pending(), 0, "the buffer is cleared either way");
    let files: Vec<_> = std::fs::read_dir(&dir)
        .expect("the rescue created the dir")
        .filter_map(std::result::Result::ok)
        .collect();
    assert_eq!(files.len(), 1, "exactly one spill file");
    let body = std::fs::read_to_string(files[0].path()).expect("readable");
    assert!(
        body.contains("ticks"),
        "the spill holds the ILP row, not an empty file: {body}"
    );
    assert!(
        !body.is_empty(),
        "a zero-byte rescue would report success while losing the rows"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 2026-09-26 audit fix PR3: with the rescue thread gone, rows that carry
/// a capture sequence are handed to the WAL and NO spill file is written
/// on the drain.
#[test]
fn full_rescue_queue_defers_to_wal_without_file_io() {
    let dir = scratch_dir("defer-wal");
    let mut writer = TickWriter::for_test(Feed::Dhan)
        .with_spill_dir_for_test(dir.clone())
        .with_wal_defer_check_for_test(wal_has_it);
    let (_sink, rx) = writer.split_rescue_offload();
    drop(rx); // thread gone -> Disconnected on try_send
    writer
        .append_tick_with_seq(&sample_tick(), 1 << 20)
        .expect("buffers without a sender");
    assert_eq!(writer.pending(), 1);

    let moved = writer.discard_pending();

    assert_eq!(moved, 1, "the row left the buffer");
    assert_eq!(writer.pending(), 0);
    let spilled = std::fs::read_dir(&dir)
        .map(|d| d.filter_map(std::result::Result::ok).count())
        .unwrap_or(0);
    assert_eq!(spilled, 0, "the drain must not write a spill file");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Rows WITHOUT a capture sequence exist nowhere else, so they keep the
/// inline spill even when the rescue thread is gone.
#[test]
fn deferred_rows_without_capture_seq_still_spill_inline() {
    let dir = scratch_dir("defer-noseq");
    let mut writer = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (_sink, rx) = writer.split_rescue_offload();
    drop(rx);
    writer.append_tick(&sample_tick()).expect("buffers");

    assert_eq!(writer.discard_pending(), 1);

    let spilled = std::fs::read_dir(&dir)
        .expect("the inline rescue created the dir")
        .filter_map(std::result::Result::ok)
        .count();
    assert_eq!(
        spilled, 1,
        "no capture sequence -> inline spill, never a drop"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 2026-10-02: rows from a frame the WAL REFUSED carry a real, non-zero
/// capture sequence yet exist in no WAL segment. Marked unbacked, they must
/// take the inline spill when the rescue thread is gone — never the
/// "deferred to the WAL" drop, whose replay can never come.
#[test]
fn mark_pending_unbacked_keeps_rows_in_the_inline_spill() {
    let dir = scratch_dir("unbacked-inline");
    let mut writer = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (_sink, rx) = writer.split_rescue_offload();
    drop(rx); // thread gone -> Disconnected on try_send
    writer
        .append_tick_with_seq(&sample_tick(), 1 << 20)
        .expect("buffers without a sender");
    assert!(
        !writer.pending_unbacked(),
        "a WAL-shaped sequence alone reads as backed"
    );
    writer.mark_pending_unbacked();
    assert!(writer.pending_unbacked());

    assert_eq!(writer.discard_pending(), 1, "the row left the buffer");

    let spilled = std::fs::read_dir(&dir)
        .expect("the inline rescue created the dir")
        .filter_map(std::result::Result::ok)
        .count();
    assert_eq!(
        spilled, 1,
        "an unbacked row must be written inline, never dropped as WAL-backed"
    );
    assert!(
        !writer.pending_unbacked(),
        "discard_pending consumes the mark"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A fresh writer reads as backed; the mark sets it and nothing but
/// `discard_pending` clears it.
#[test]
fn pending_unbacked_is_false_until_marked() {
    let mut writer = TickWriter::for_test(Feed::Dhan);
    assert!(!writer.pending_unbacked());
    writer.mark_pending_unbacked();
    assert!(writer.pending_unbacked());
    writer.mark_pending_unbacked();
    assert!(writer.pending_unbacked(), "marking twice is idempotent");
}

#[test]
fn deferred_to_wal_names_are_pinned() {
    assert_eq!(
        TICK_RESCUE_DEFERRED_TO_WAL_COUNTER,
        "tv_tick_rescue_deferred_to_wal_total"
    );
    assert_eq!(RESCUE_DEFERRED_TO_WAL_SOURCE, "rescue_deferred_to_wal");
    assert_ne!(RESCUE_DEFERRED_TO_WAL_SOURCE, RESCUED_TO_SPILL_SOURCE);
}

// -- never-traded sentinel timestamp (2026-08-21) -----------------------

/// Dhan's measured never-traded LTT sentinel: 1980-01-01, IST-epoch secs.
const SENTINEL_LTT: u32 = 315_532_800;

/// BITE TEST (2026-08-25) — the year-2106 partition.
///
/// `exchange_timestamp` is a raw `u32` off the wire, so `0xFFFFFFFF` is
/// ~2106-02-07. The stamp had a FLOOR only, so that value passed straight
/// through and became the row's DESIGNATED timestamp — a far-future
/// QuestDB partition that retention and archival, which key on the trading
/// day, can never reach, while every `max(ts)` and range scan over `ticks`
/// silently includes it.
///
/// Deleting the `<= MAX_PLAUSIBLE_EXCHANGE_TS_SECS` half of the guard makes
/// this fail.
#[test]
fn an_all_ones_exchange_timestamp_never_stamps_a_year_2106_partition() {
    let received = 1_787_000_000_i64 * 1_000_000_000;
    let stamped = row_timestamp_ist_nanos(u32::MAX, Some(received));
    assert_eq!(
        stamped, received,
        "an out-of-band LTT must fall back to the receipt time, exactly as \
         a below-floor one does"
    );
    // And the ceiling is a real edge, not a rounded-off approximation.
    let max = tickvault_trading::candles::multi_tf_aggregator::MAX_PLAUSIBLE_EXCHANGE_TS_SECS;
    assert_eq!(
        row_timestamp_ist_nanos(max, Some(received)),
        i64::from(max) * 1_000_000_000,
        "the last in-band second must still keep the exchange's own time"
    );
    assert_eq!(
        row_timestamp_ist_nanos(max + 1, Some(received)),
        received,
        "one second past the ceiling must fall back"
    );
}

/// BITE TEST (2026-08-25) — a NaN `average_traded_price` reaching ILP.
///
/// The finiteness loop guarded five fields (the LTP alone since
/// 2026-10-01); `average_traded_price` was never in it. `NaN != 0.0` is
/// true, so it passed the "not carried" gate and went to the wire — the
/// exact batch-reject → spill → wedged-replay chain that
/// `TickRowError::PriceNotFinite` documents as closed.
#[test]
fn a_non_finite_average_traded_price_becomes_null_and_never_refuses_the_tick() {
    let tick = tickvault_common::tick_types::ParsedTick {
        security_id: 13,
        exchange_segment_code: 0,
        last_traded_price: 100.0,
        exchange_timestamp: 1_787_000_000,
        average_traded_price: f32::NAN,
        ..Default::default()
    };
    let row = TickRow::from_parsed_tick(&tick, 1).expect("a good LTP must still produce a row"); // APPROVED: test
    assert_eq!(
        row.avg_price, None,
        "a non-finite optional price must be NULL, never NaN on the wire"
    );
    assert!(
        (row.ltp - 100.0).abs() < f64::EPSILON,
        "and the tick itself must survive — refusing it would lose a good \
         LTP to protect an auxiliary column"
    );
}

#[test]
fn row_timestamp_ist_nanos_keeps_a_real_exchange_time_untouched() {
    // Non-vacuity, and the one that protects every NORMAL row: a traded
    // tick must keep the exchange's own time. If this ever returned the
    // receipt time, every price in the database would be stamped with when
    // WE saw it rather than when it TRADED -- silently, and for everything.
    let ltt: u32 = 1_787_000_000;
    assert_eq!(
        row_timestamp_ist_nanos(ltt, Some(9_999_999_999_999_999)),
        i64::from(ltt) * 1_000_000_000,
        "a plausible LTT wins over the receipt time, always"
    );
}

#[test]
fn row_timestamp_ist_nanos_falls_back_for_the_1980_sentinel() {
    // The measured case: 945,501 rows on 2026-08-21 carried this exact
    // value, and 99.2% of them carried a real order book with it.
    let received = 1_787_300_000_000_000_000_i64;
    assert_eq!(
        row_timestamp_ist_nanos(SENTINEL_LTT, Some(received)),
        received,
        "a sentinel is not a time — the row takes its receipt time"
    );
}

#[test]
fn row_timestamp_ist_nanos_falls_back_for_a_literal_zero_ltt() {
    // The other 7,282 rows. Both sentinel shapes must behave identically,
    // or one of them silently keeps landing in 1970.
    let received = 1_787_300_000_000_000_000_i64;
    assert_eq!(row_timestamp_ist_nanos(0, Some(received)), received);
}

#[test]
fn row_timestamp_ist_nanos_keeps_the_sentinel_when_no_receipt_time_exists() {
    // Fail-safe. With no real time available, a GUESS would be worse than a
    // value that is visibly wrong: the row stays out of the live range and
    // stays findable as an anomaly, exactly as it does today.
    assert_eq!(
        row_timestamp_ist_nanos(SENTINEL_LTT, None),
        315_532_800_000_000_000
    );
    assert_eq!(row_timestamp_ist_nanos(0, None), 0);
}

#[test]
fn row_timestamp_ist_nanos_agrees_with_the_aggregators_own_floor() {
    // The floor is SHARED with the aggregator rather than re-declared, so
    // the candle refusal and the timestamp fallback can never disagree
    // about what counts as a real time. Pinned at the exact boundary.
    let floor = tickvault_trading::candles::multi_tf_aggregator::MIN_PLAUSIBLE_EXCHANGE_TS_SECS;
    let received = 1_787_300_000_000_000_000_i64;
    assert_eq!(
        row_timestamp_ist_nanos(floor, Some(received)),
        i64::from(floor) * 1_000_000_000,
        "exactly AT the floor is plausible and must be kept"
    );
    assert_eq!(
        row_timestamp_ist_nanos(floor - 1, Some(received)),
        received,
        "one second below the floor is a sentinel"
    );
}

#[test]
fn a_sentinel_row_is_stamped_at_receipt_and_keeps_its_order_book() {
    // The whole reason these rows are kept rather than dropped: they carry
    // a live book. This drives the REAL row builder and asserts the row is
    // findable in the live time range. The raw sentinel column is gone
    // (2026-09-22); "never traded" stays recoverable because the row's
    // `ts` is EXACTLY its receipt instant, which a real whole-second trade
    // time never is -- `WHERE ts = received_at` in SQL.
    let mut tick = sample_tick();
    tick.exchange_timestamp = SENTINEL_LTT;
    tick.last_traded_price = 0.0;
    tick.total_buy_quantity = 8_397_000;
    tick.total_sell_quantity = 9_019_000;
    tick.received_at_nanos = 1_787_300_000_123_456_789;

    let row = TickRow::from_parsed_tick(&tick, 1).expect("a sentinel tick still builds a row");

    assert_ne!(
        row.ts_ist_nanos,
        i64::from(SENTINEL_LTT) * 1_000_000_000,
        "the row must no longer be stamped into the 1980 partition"
    );
    assert_eq!(
        Some(row.ts_ist_nanos),
        row.received_at_ist_nanos,
        "a sentinel row's ts IS its receipt instant, which is what makes it \
         recoverable in SQL without the removed raw-LTT column"
    );
    assert_ne!(
        row.ts_ist_nanos % 1_000_000_000,
        0,
        "the receipt carries nanoseconds, so it can never be mistaken for a \
         whole-second trade time"
    );
    assert_eq!(row.total_buy_qty, Some(8_397_000), "the book survives");
    assert_eq!(row.total_sell_qty, Some(9_019_000), "the book survives");
}

#[test]
fn the_rescue_path_still_increments_the_alarmed_counter() {
    // REGRESSION RATCHET (2026-08-21). The first version of the spill
    // rescue incremented ONLY `tv_ticks_spilled_total`, which is neither
    // EMF-selected nor alarmed, and thereby diverted the common flush
    // failure off `dhan_ticks_dropped` — the only pager watching it. The
    // rescue made the loss recoverable and simultaneously made it
    // INVISIBLE, which is a strictly worse trade and the exact false-OK
    // this repo forbids.
    //
    // Source-scan rather than a recorder assertion, deliberately: what
    // must never regress is that the ALARMED NAME appears on the success
    // arm. A behavioural test on a metrics recorder would still pass if
    // someone renamed the counter to another unalarmed one.
    let src = include_str!("tick_persistence.rs");
    let ok_arm = src
        .split("Ok(path) => {")
        .nth(1)
        .expect("the spill-success arm exists");
    let arm_body = ok_arm
        .split("Err(err) => {")
        .next()
        .expect("bounded by the failure arm");
    assert!(
        arm_body.contains("tv_ticks_dropped_total"),
        "the ALARMED counter must fire on a rescue too — a rescued row is \
         still absent from QuestDB, which is what dhan_ticks_dropped pages \
         on. Removing it silently un-pages the flush failure."
    );
    assert!(
        arm_body.contains("tv_ticks_spilled_total"),
        "the recoverable-subset counter must also fire, or the operator \
         cannot tell a rescued loss from a permanent one"
    );
}

/// The ratchet this closes: quarantine grows, counts toward the ceiling,
/// and nothing ever removed from it — so it could permanently disable the
/// rescue tier for every future boot.
#[test]
fn quarantine_is_trimmed_to_its_share_of_the_spill_ceiling() {
    let dir = std::env::temp_dir().join(format!(
        "tv-quarantine-prune-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let q = dir.join(crate::tick_spill_replay::QUARANTINE_DIR);
    std::fs::create_dir_all(&q).expect("temp quarantine");

    // Budget = ceiling / 4. With a 400-byte ceiling that is 100 bytes.
    let ceiling = 400u64;
    for (i, name) in ["a.ilp", "b.ilp", "c.ilp", "d.ilp"].iter().enumerate() {
        std::fs::write(q.join(name), vec![b'x'; 60]).expect("write");
        // Distinct mtimes so "oldest first" is well-defined rather than
        // filesystem-order luck — a prune that deletes in an arbitrary
        // order would pass a byte-only assertion while destroying the
        // newest file, which is the one an investigation is about.
        let t = std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::from_secs(1_700_000_000 + i as u64 * 60);
        let f = std::fs::File::options()
            .write(true)
            .open(q.join(name))
            .expect("reopen");
        f.set_modified(t).expect("set mtime");
    }

    let removed = prune_quarantine(&dir, ceiling, false);

    assert!(
        removed >= 3,
        "240 bytes must be trimmed to 100, got {removed} removed"
    );
    assert!(
        !q.join("a.ilp").exists(),
        "the OLDEST file must go first — a quarantined file's recoverability decays, \
         and the newest is the one an active investigation is about"
    );
    assert!(
        q.join("d.ilp").exists(),
        "the NEWEST quarantined file must survive the trim"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Operator Quotes 27 + 28: with the copy gate on, a quarantined file over
/// the budget is deleted only when a verified cold copy is recorded; the
/// rest are kept even though the directory stays over budget.
#[test]
fn test_prune_quarantine_over_budget_keeps_files_without_a_marker() {
    let dir = std::env::temp_dir().join(format!(
        "tv-quarantine-gate-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let q = dir.join(crate::tick_spill_replay::QUARANTINE_DIR);
    std::fs::create_dir_all(&q).expect("temp quarantine");
    for (i, name) in ["a.ilp", "b.ilp", "c.ilp", "d.ilp"].iter().enumerate() {
        std::fs::write(q.join(name), vec![b'x'; 60]).expect("write");
        let t = std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::from_secs(1_700_000_000 + i as u64 * 60);
        let f = std::fs::File::options()
            .write(true)
            .open(q.join(name))
            .expect("reopen");
        f.set_modified(t).expect("set mtime");
    }
    // Only the second-oldest has a verified copy.
    crate::raw_frame_upload::write_file_marker_for_test(&q.join("b.ilp"));

    // Budget = 400 / 4 = 100 bytes against 240 on disk.
    let removed = prune_quarantine(&dir, 400, true);

    assert_eq!(removed, 1, "only the copied file may go");
    assert!(!q.join("b.ilp").exists());
    assert!(
        !q.join(crate::raw_frame_upload::UPLOADED_SUBDIR)
            .join("b.ilp")
            .exists(),
        "its marker goes with it"
    );
    for kept in ["a.ilp", "c.ilp", "d.ilp"] {
        assert!(q.join(kept).exists(), "{kept} has no copy and must stay");
    }
    // The markers directory is never taken for a quarantined file.
    assert!(q.join(crate::raw_frame_upload::UPLOADED_SUBDIR).is_dir());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_quarantine_inside_its_budget_is_never_touched() {
    // The never-delete promise still holds for everything that fits. A
    // prune that trimmed unconditionally would destroy recoverable lines
    // for no reason — on 2026-08-25, 1,292 of 1,293 lines in a quarantined
    // file were recoverable by hand.
    let dir = std::env::temp_dir().join(format!(
        "tv-quarantine-keep-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let q = dir.join(crate::tick_spill_replay::QUARANTINE_DIR);
    std::fs::create_dir_all(&q).expect("temp quarantine");
    std::fs::write(q.join("small.ilp"), b"tiny").expect("write");

    assert_eq!(prune_quarantine(&dir, 4096, false), 0);
    assert!(q.join("small.ilp").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_quarantine_directory_is_not_an_error() {
    // Boot housekeeping must never fail a boot. Most sessions have no
    // quarantine at all.
    let dir = std::env::temp_dir().join(format!(
        "tv-quarantine-absent-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    assert_eq!(prune_quarantine(&dir, 4096, false), 0);
}

#[test]
fn quarantine_can_never_claim_the_majority_of_the_spill_budget() {
    // Quarantine holds files QuestDB has ALREADY refused; the rest of the
    // budget holds rows it would still accept. Letting the refused half
    // win would trade recoverable-by-hand bytes for rows lost outright.
    assert!(
        QUARANTINE_BUDGET_FRACTION >= 2,
        "a fraction below 2 lets quarantine take at least half the spill ceiling, \
         starving the LIVE rescue path that keeps rows QuestDB would still accept"
    );
}

/// Both `tier` label values must be seeded, not just one.
///
/// The CloudWatch agent computes its delta PER LABEL SET, so seeding one
/// tier leaves the other exactly as blind as before — a partially-seeded
/// family is a partial blind spot wearing the appearance of a covered one.
/// This is the failure this repository already paid for on the depth loss
/// counters, which is why it is pinned rather than assumed.
#[test]
fn test_seed_spill_free_probe_blind_counters_seeds_both_tiers() {
    // Runs clean with no recorder installed, and twice — boot may call it
    // on a re-spawn path and a panic there would take the lane down for a
    // metric.
    seed_spill_free_probe_blind_counters();
    seed_spill_free_probe_blind_counters();

    // The property that actually matters is WHICH label values are seeded,
    // and that cannot be read back from the metrics facade without a
    // recorder. Pin it at the source instead.
    let src = include_str!("tick_persistence.rs");
    let body = src
        // Needle assembled from parts on PURPOSE: spelled as one literal it
        // reads as a `pub fn` DECLARATION to `pub-fn-test-guard.sh`, which
        // greps source, and this test would then count itself as a second
        // untested pub fn. Found by the guard blocking the push.
        .split_once(concat!(
            "pub ",
            "fn ",
            "seed_spill_free_probe_blind_counters()"
        ))
        .map(|(_, rest)| rest.split_once("\n}").map_or(rest, |(b, _)| b))
        .unwrap_or_default();
    for tier in ["\"tick\"", "\"depth\"", "\"seal\""] {
        assert!(
            body.contains(tier),
            "the seeding function does not register the {tier} tier — the \
             agent seeds per LABEL SET, so that tier's first blind write \
             would be eaten as its baseline and never seen"
        );
    }
    assert_eq!(
        body.matches("increment(0)").count(),
        3,
        "expected exactly three seeded label sets (tick, depth, seal; top_volume removed 2026-10-22)"
    );
}

#[test]
fn an_out_of_order_rescue_never_advances_the_watermark() {
    // The global is shared across the test binary; use ranges far above
    // anything another test acks so the assertion is about THIS call.
    let wm = crate::wal_applied_watermark::applied_watermark();
    let base = 1u64 << 62;
    let before = wm.snapshot().hwm_ticks;
    note_rescue_outcome_ticks(true, (base, base + 10), false);
    assert_eq!(
        wm.snapshot().hwm_ticks,
        before,
        "a producer-side or rescue-thread landing acks nothing"
    );
    let unlanded = wm.unlanded_total();
    note_rescue_outcome_ticks(false, (base + 20, base + 30), false);
    assert_eq!(wm.unlanded_total(), unlanded + 1);
    assert!(wm.snapshot().range_has_unapplied(base + 25, base + 25));
}

/// A benign storm on one reason must not silence the rare one.
///
/// This is the shape the shared `static SEEN` produced: depth carries a
/// measured 24x the tick row volume and refuses EVERY row outside
/// 09:00-15:39:59 IST, so the pre-open burst drove the process-wide
/// counter far past the next power of two, and the corrupt-frame reason --
/// whose only production surface is this log -- waited hundreds of
/// thousands of events for permission to speak.
#[test]
fn the_refusal_log_throttle_is_per_reason_not_process_wide() {
    let c = OutOfWindowCounters::new(
        Feed::Dhan,
        TICK_OUT_OF_WINDOW_COUNTER,
        TICK_OUT_OF_WINDOW_REASONS,
    );

    // The ordinary pre-open storm, on the time-of-day reason.
    for _ in 0..1_000 {
        let _ = c.throttle_tick(0);
    }

    // The rare corrupt-frame reason has seen nothing, so its FIRST
    // occurrence must be allowed to log. Under the shared static its count
    // read 1_001 and it stayed silent until the 2_048th event.
    assert_eq!(
        c.throttle_tick(2),
        Some(1),
        "the corrupt-frame reason inherited the storm's count -- the \
         throttle is shared again, and the one signal with no metric and \
         no alarm is silenced by ordinary pre-open volume"
    );
    // The untouched middle reason is likewise unaffected.
    assert_eq!(c.throttle_tick(1), Some(1));
}

/// Two WRITERS must not share the throttle either.
///
/// `market_depth` and `ticks` build separate instances with different
/// reason vocabularies; a process-wide static made the depth writer's
/// volume decide when the tick writer was allowed to speak.
#[test]
fn two_writers_do_not_share_the_refusal_log_throttle() {
    let a = OutOfWindowCounters::new(
        Feed::Dhan,
        TICK_OUT_OF_WINDOW_COUNTER,
        TICK_OUT_OF_WINDOW_REASONS,
    );
    let b = OutOfWindowCounters::new(
        Feed::Dhan,
        TICK_OUT_OF_WINDOW_COUNTER,
        TICK_OUT_OF_WINDOW_REASONS,
    );
    for _ in 0..64 {
        let _ = a.throttle_tick(0);
    }
    assert_eq!(
        b.throttle_tick(0),
        Some(1),
        "the second writer inherited the first writer's count -- depth \
         carries 24x the tick row volume, so a shared throttle lets the \
         depth writer decide when the tick writer may speak"
    );
}

/// An unrecognised reason is counted as the LAST arm, deliberately.
///
/// Recorded as a test rather than left to the comment on
/// `TICK_OUT_OF_WINDOW_REASONS`, because it reads like a bug and was
/// nearly "fixed" on 2026-09-06: an unmatched string increments a handle
/// labelled with a reason that did not happen. That is a real cost, and it
/// is the deliberately chosen one -- index 2 is the most ALARMING reason in
/// both vocabularies (`ts_out_of_plausible_band` for ticks,
/// `arrival_out_of_plausible_band` for depth), so an unrecognised refusal
/// surfaces as a corrupt-frame signal rather than hiding inside an ordinary
/// pre-open count. Unreachable today (`is_noteworthy` gates out
/// `in_window`, and every other call site passes an element of the array
/// itself); this pins the direction for the day a fourth reason is added.
#[test]
fn an_unrecognised_reason_lands_on_the_most_alarming_arm() {
    let c = OutOfWindowCounters::new(
        Feed::Dhan,
        TICK_OUT_OF_WINDOW_COUNTER,
        TICK_OUT_OF_WINDOW_REASONS,
    );
    c.note("a_reason_this_writer_has_never_heard_of");
    // Slot 2 advanced, so its next tick is 2; slots 0 and 1 did not, so
    // theirs is still 1. Read through the decision function rather than
    // the field, for the reason `throttle_tick` records.
    assert_eq!(
        c.throttle_tick(2),
        Some(2),
        "an unrecognised reason must fall to the most alarming arm, not the \
         first one -- silently attributing a corrupt frame to an ordinary \
         pre-open refusal is the failure this ordering exists to prevent"
    );
    assert_eq!(c.throttle_tick(0), Some(1));
    assert_eq!(c.throttle_tick(1), Some(1));
}

/// Plan item 49e review fix: one array row of 200 refused levels moves
/// the counter by 200 but advances the log throttle once; zero does
/// nothing at all.
#[test]
fn test_note_n_advances_the_throttle_once_and_zero_is_a_no_op() {
    let c = OutOfWindowCounters::new(
        Feed::Dhan,
        TICK_OUT_OF_WINDOW_COUNTER,
        TICK_OUT_OF_WINDOW_REASONS,
    );
    let reason = TICK_OUT_OF_WINDOW_REASONS[0];
    c.note_n(reason, 0);
    c.note_n(reason, 200);
    // Exactly one advance so far, so the next tick is 2. Had zero
    // advanced it the next would be 3; had 200 advanced it 200 times,
    // 201. Neither is a power of two.
    assert_eq!(c.throttle_tick(0), Some(2));
}

// -- Z7 / Z8a (2026-10-02): queued-rescue floors and synced spills ------

/// Sequences far above anything another test in this binary acks (strictly
/// above `1 << 62` and disjoint from `depth_persistence_wave45_tests`'s
/// `1 << 61` band), so the shared global watermark answers about THIS test
/// only and cannot be engulfed by lower-band bucket collisions.
fn z7_seq(k: u64) -> i64 {
    i64::try_from((3u64 << 61) + (k << 40)).expect("fits")
}

#[test]
fn test_regression_tick_queued_rescue_holds_a_floor_until_the_rescue_thread_settles_it() {
    let dir = scratch_dir("z7-floor");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (sink, rx) = w.split_rescue_offload();
    // Strictly above `z7_seq(2..=30)` used by the refused/failed-sync tests in
    // this binary so an unrelated bucket collision from those tests cannot
    // raise `overflow_high_seq` over this batch's sequence.
    let seq = z7_seq(100);
    let seq_u64 = u64::try_from(seq).expect("positive z7 seq");
    w.append_tick_with_seq(&sample_tick(), seq).expect("append");
    assert_eq!(w.discard_pending(), 1);
    let batch = rx.try_recv().expect("queued");
    let wm = crate::wal_applied_watermark::applied_watermark();
    let sink_kind = crate::wal_applied_watermark::AppliedSink::Ticks;
    assert!(
        batch.floor.is_some(),
        "a WAL-backed queued batch holds a floor"
    );
    assert!(wm.rescue_floor_is_held(sink_kind, seq_u64));
    let before_snap = wm.snapshot();
    let before_suspect = wm.suspect_episode_count();
    let before_is_suspect = wm.is_sink_suspect();
    sink.rescue(&batch);
    let after_snap = wm.snapshot();
    let after_suspect = wm.suspect_episode_count();
    let after_is_suspect = wm.is_sink_suspect();
    assert!(
        !wm.rescue_floor_is_held(sink_kind, seq_u64),
        "the rescue thread releases the floor once the spill is synced"
    );
    let landed_bytes: u64 = std::fs::read_dir(&dir)
        .expect("read spill dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "ilp"))
        .filter_map(|entry| entry.metadata().ok().map(|meta| meta.len()))
        .sum();
    assert!(
        landed_bytes > 0,
        "a landed rescue must persist non-empty ILP spill bytes"
    );
    let bucket_id = seq_u64 >> crate::wal_applied_watermark::UNAPPLIED_BUCKET_SHIFT;
    let slot =
        usize::try_from(bucket_id % (crate::wal_applied_watermark::UNAPPLIED_BUCKETS as u64))
            .expect("slot fits usize");
    assert_ne!(
        after_snap.buckets[slot].0, bucket_id,
        "a landed rescue must never mark its own sequence bucket unapplied"
    );
    assert!(
        after_snap.overflow_high_seq < seq_u64 || before_snap.overflow_high_seq >= seq_u64,
        "a landed rescue must never raise bucket-table overflow at its own sequence"
    );
    // Process-global `applied_watermark()` can receive unrelated
    // `note_questdb_probe(false)` suspicion episodes from parallel tests; when
    // none is active or raced across this call, the whole-range check must
    // also stay clean.
    if !before_snap.range_has_unapplied(seq_u64, seq_u64)
        && !before_is_suspect
        && !after_is_suspect
        && after_suspect == before_suspect
    {
        assert!(
            !after_snap.range_has_unapplied(seq_u64, seq_u64),
            "a landed rescue marks nothing"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_regression_tick_refused_rescue_hand_off_retracts_its_floor() {
    let dir = scratch_dir("z7-refused");
    let mut w = TickWriter::for_test(Feed::Dhan)
        .with_spill_dir_for_test(dir.clone())
        .with_wal_defer_check_for_test(wal_has_it);
    let (_sink, rx) = w.split_rescue_offload();
    drop(rx); // Disconnected
    let seq = z7_seq(2);
    w.append_tick_with_seq(&sample_tick(), seq).expect("append");
    assert_eq!(w.discard_pending(), 1);
    let wm = crate::wal_applied_watermark::applied_watermark();
    assert!(
        !wm.rescue_floor_is_held(crate::wal_applied_watermark::AppliedSink::Ticks, seq as u64),
        "a hand-off the thread never received must not leave a floor behind"
    );
    assert!(
        wm.snapshot().range_has_unapplied(seq as u64, seq as u64),
        "the deferred-to-WAL arm marks the range itself"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_regression_tick_full_rescue_queue_retracts_the_refused_batch_floor() {
    let dir = scratch_dir("z7-full");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    w.wal_defer_check = wal_has_it; // deferred to the WAL, so not parked
    let (sink, rx) = w.split_rescue_offload();
    let wm = crate::wal_applied_watermark::applied_watermark();
    let kind = crate::wal_applied_watermark::AppliedSink::Ticks;
    let mut queued = Vec::new();
    for k in 0..RESCUE_QUEUE_DEPTH as u64 {
        let seq = z7_seq(10 + k);
        w.append_tick_with_seq(&sample_tick(), seq).expect("append");
        assert_eq!(w.discard_pending(), 1);
        queued.push(seq as u64);
    }
    let refused = z7_seq(20);
    w.append_tick_with_seq(&sample_tick(), refused)
        .expect("append");
    assert_eq!(w.discard_pending(), 1);
    assert!(!wm.rescue_floor_is_held(kind, refused as u64));
    for seq in &queued {
        assert!(
            wm.rescue_floor_is_held(kind, *seq),
            "queued batches still hold theirs"
        );
    }
    while let Ok(batch) = rx.try_recv() {
        sink.rescue(&batch);
    }
    for seq in &queued {
        assert!(!wm.rescue_floor_is_held(kind, *seq));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_regression_tick_rescue_sink_reports_a_failed_sync_as_a_failed_rescue() {
    let dir = scratch_dir("z8a-sync-fail");
    let mut w = TickWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (mut sink, rx) = w.split_rescue_offload();
    sink.spill_sync = Some(|_| Err(std::io::Error::other("injected fdatasync failure")));
    let seq = z7_seq(30);
    w.append_tick_with_seq(&sample_tick(), seq).expect("append");
    assert_eq!(w.discard_pending(), 1);
    let batch = rx.try_recv().expect("queued");
    let wm = crate::wal_applied_watermark::applied_watermark();
    let unlanded = wm.unlanded_total();
    sink.rescue(&batch);
    assert!(
        wm.unlanded_total() > unlanded,
        "a spill that never reached the disk is counted as landing nowhere"
    );
    assert!(
        wm.snapshot().range_has_unapplied(seq as u64, seq as u64),
        "its range must replay from the WAL"
    );
    assert!(!wm.rescue_floor_is_held(crate::wal_applied_watermark::AppliedSink::Ticks, seq as u64));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn spill_failed_ilp_returns_err_when_the_sync_fails() {
    let dir = scratch_dir("z8a-direct");
    let failing: Option<SpillSyncFn> = Some(|_| Err(std::io::Error::other("injected")));
    assert!(spill_failed_ilp(&dir, b"x\n", Feed::Dhan, 1_700_000_000, failing).is_err());
    assert!(
        spill_failed_ilp(
            &dir,
            b"y\n",
            Feed::Dhan,
            1_700_000_000,
            SPILL_UNSYNCED_ON_DRAIN
        )
        .is_ok()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sync_spill_data_syncs_a_real_file() {
    let dir = scratch_dir("z8a-sync-real");
    std::fs::create_dir_all(&dir).expect("dir");
    let file = std::fs::File::create(dir.join("f")).expect("file");
    sync_spill_data(&file).expect("fdatasync on a regular file");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_wave45_tick_spill_nofollow_nonblock_and_sync_fail_rollback() {
    fn fail_sync(_: &std::fs::File) -> std::io::Result<()> {
        Err(std::io::Error::other("injected sync failure"))
    }

    let dir = scratch_dir("w45-tick-spill-harden");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let now = 1_796_900_000i64;
    let hour = now / 3_600;
    let target = dir.join(format!("held-cas_snapshots-dhan-{hour}.ilp"));

    // 1. Sync failure on newly created file with truncate_failed_append=true rolls back and unlinks it.
    let mut spec = tick_spill_spec(&dir, Feed::Dhan);
    spec.file_prefix = "held-cas_snapshots";
    spec.truncate_failed_append = true;
    let err = spill_failed_ilp_to(
        &spec,
        b"cas_snapshots,feed=dhan a=1i 1\n",
        now,
        Some(fail_sync),
    )
    .expect_err("sync failure must fail spill");
    assert_eq!(err.kind(), std::io::ErrorKind::Other);
    assert!(
        !target.exists(),
        "newly created spill file must be unlinked on sync failure rollback"
    );

    // 2. Sync failure on pre-existing file truncates back to pre_len without deleting it.
    std::fs::write(&target, b"existing-row\n").expect("seed existing");
    let err2 = spill_failed_ilp_to(
        &spec,
        b"cas_snapshots,feed=dhan b=2i 2\n",
        now,
        Some(fail_sync),
    )
    .expect_err("sync failure on existing");
    assert_eq!(err2.kind(), std::io::ErrorKind::Other);
    assert_eq!(
        std::fs::read(&target).expect("read existing"),
        b"existing-row\n",
        "existing spill file must truncate back to pre_len on sync failure"
    );
    let _ = std::fs::remove_file(&target);

    #[cfg(unix)]
    {
        // 3. Symlink at spill target is rejected via O_NOFOLLOW without writing through.
        let victim = dir.join("victim.ilp");
        std::fs::write(&victim, b"untouched\n").expect("seed victim");
        std::os::unix::fs::symlink(&victim, &target).expect("symlink");
        assert!(
            spill_failed_ilp_to(
                &spec,
                b"cas_snapshots,feed=dhan c=3i 3\n",
                now,
                SPILL_SYNC_OFF_DRAIN
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&victim).expect("victim"), b"untouched\n");
        let _ = std::fs::remove_file(&target);

        // 4. FIFO at spill target fails non-blockingly without hanging.
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &target,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .expect("create fifo");
        assert!(
            spill_failed_ilp_to(
                &spec,
                b"cas_snapshots,feed=dhan d=4i 4\n",
                now,
                SPILL_SYNC_OFF_DRAIN
            )
            .is_err()
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_wave45_ensure_ticks_tables_rejects_http_200_error_envelope() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let server = tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let body = r#"{"query":"CREATE TABLE ...","error":"syntax error","position":0}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });

    let cfg = QuestDbConfig {
        host: "127.0.0.1".to_string(),
        ilp_port: 9009,
        http_port: port,
        pg_port: 8812,
    };
    let verdict = ensure_ticks_tables_verdict(&cfg).await;
    server.abort();
    assert!(
        !verdict.every_statement_accepted,
        "HTTP 200 JSON error envelope must be rejected as a DDL failure"
    );
    assert!(verdict.ticks.refused_by_server);
}
