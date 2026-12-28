//! Wave 45 extracted inline tests and hardening tests for `depth_persistence`.

use super::tests::{row, spent_batch, spill_tmp, wal_has_it};
use super::*;

// Regression: 2026-10-28 (DT-A2) — the depth row buffer started at zero
// capacity and regrew by doubling inside the frames that appended to it
// (up to an 8 MiB copy into a 16 MiB buffer on the book layout), on the
// frame drain. The tick writer had been fixed two days earlier (K6).
#[test]
fn test_regression_depth_row_buffer_is_presized_and_never_regrows_on_append() {
    for (layout, w) in [
        (DepthLayout::Levels, DepthWriter::for_test(Feed::Dhan)),
        (DepthLayout::Book, DepthWriter::for_test_book(Feed::Dhan)),
    ] {
        // PF-4b (2026-11-06): a book writer stages its rows; its STAGED
        // batch is the one reserved up front, its text buffer is not.
        match layout {
            DepthLayout::Levels => assert!(
                w.buffer.capacity() >= layout.row_buffer_presize_bytes(),
                "{layout:?}: a new writer's row buffer is reserved up front"
            ),
            DepthLayout::Book => assert!(
                w.staged.ram_bytes()
                    >= crate::depth_stage::DEPTH_STAGED_ROWS_PRESIZE
                        * crate::depth_stage::STAGED_BOOK_ROW_BYTES,
                "{layout:?}: a new writer's staged batch is reserved up front"
            ),
        }
        assert_eq!(w.buffer.protocol_version(), layout.protocol());
    }

    // Levels: a full live batch (the drain cuts at 10,000 rows,
    // `DEPTH_FLUSH_ROW_THRESHOLD` in the app crate) never reallocates.
    let mut w = DepthWriter::for_test(Feed::Dhan);
    let ptr = w.buffer.as_bytes().as_ptr();
    let cap = w.buffer.capacity();
    for _ in 0..10_000 {
        w.append_row(&row()).expect("append");
    }
    assert!(!w.buffer.as_bytes().is_empty());
    assert_eq!(w.buffer.capacity(), cap, "no regrowth below the pre-size");
    assert_eq!(w.buffer.as_bytes().as_ptr(), ptr, "no reallocation");

    // Book (PF-4b, 2026-11-06): the drain STAGES rows, so the pre-size
    // that matters is the staged batch's. Inline five-level rows up to
    // the byte cut (`book_flush_due`) never reallocate it.
    let mut book = DepthWriter::for_test_book(Feed::Dhan);
    let rows_ptr = book.staged.as_ptr_for_test();
    let values_ptr = book.staged.values_ptr_for_test();
    let caps = book.staged.capacities_for_test();
    let (p, q, o) = book_levels(5);
    let mut seq = 1_i64;
    while !book.book_flush_due() {
        book.append_book_row(&book_row(&p[..5], &q[..5], &o[..5], seq))
            .expect("append");
        seq += 1;
        assert!(
            seq < 100_000,
            "8 MiB must arrive within tens of thousands of rows"
        );
    }
    assert_eq!(
        book.staged.capacities_for_test(),
        caps,
        "book: five-level rows never regrow the staged batch to the cut"
    );
    assert_eq!(book.staged.as_ptr_for_test(), rows_ptr, "book: rows kept");
    assert_eq!(
        book.staged.values_ptr_for_test(),
        values_ptr,
        "book: values kept"
    );
    assert!(
        book.buffer.as_bytes().is_empty(),
        "book: the drain wrote no text"
    );
    // 200-level rows (depth-200 sockets, switched off today) DO grow the
    // value arena before the cut (counted on `tv_depth_stage_grow_total`),
    // and the grown batch is still small enough to be recycled.
    let mut wide = DepthWriter::for_test_book(Feed::Dhan);
    let caps = wide.staged.capacities_for_test();
    let (p, q, o) = book_levels(200);
    while !wide.book_flush_due() {
        wide.append_book_row(&book_row(&p, &q, &o, seq))
            .expect("append");
        seq += 1;
    }
    assert!(
        wide.staged.capacities_for_test().1 > caps.1,
        "200-level rows grow the value arena"
    );
    assert!(
        wide.staged.ram_bytes() <= MAX_DEPTH_STAGED_SPARE_RAM_BYTES,
        "a batch grown only up to the flush trigger is still recycled: {} > {}",
        wide.staged.ram_bytes(),
        MAX_DEPTH_STAGED_SPARE_RAM_BYTES
    );

    // A hand-off that finds no spare waiting reserves the pre-size for the
    // next batch at the hand-off, never leaving a zero buffer.
    let (mut producer, _sink, _rx) = w.split_for_offload();
    producer.flush().expect("hand off");
    assert!(producer.buffer.as_bytes().is_empty());
    assert!(
        producer.buffer.capacity() >= DepthLayout::Levels.row_buffer_presize_bytes(),
        "the batch after a spare-less hand-off starts pre-sized"
    );
}

#[test]
fn test_row_buffer_presize_bytes_per_layout() {
    assert_eq!(
        DepthLayout::Levels.row_buffer_presize_bytes(),
        DEPTH_LEVEL_ROW_BUFFER_PRESIZE_BYTES
    );
    assert_eq!(
        DepthLayout::Book.row_buffer_presize_bytes(),
        DEPTH_BOOK_ROW_BUFFER_PRESIZE_BYTES
    );
    // A full book batch plus a frame fits without a doubling.
    assert!(DEPTH_BOOK_ROW_BUFFER_PRESIZE_BYTES > DEPTH_BOOK_FLUSH_BYTES);
    // 10,000 level rows at ~179 B (the live cut) fit with room to spare.
    assert!(DEPTH_LEVEL_ROW_BUFFER_PRESIZE_BYTES >= 10_000 * 179 * 2);
}

#[test]
fn a_full_depth_queue_does_not_swallow_a_waiting_spare() {
    let (mut w, sink, _rx) = DepthWriter::for_test(Feed::Dhan).split_for_offload();
    for _ in 0..DEPTH_FLUSH_QUEUE_DEPTH {
        w.append_row(&row()).expect("append");
        w.flush().expect("fills the queue");
    }
    sink.return_spare_buffer(&mut spent_batch(512));
    w.append_row(&row()).expect("append");
    w.flush().expect("backpressure is not a failure");
    assert_eq!(w.pending(), 1, "the row is retained");
    let lane = w.spare_buffers.as_ref().expect("lane");
    assert!(
        lane.try_recv().is_ok(),
        "the spare must still be waiting — the Full arm must not take it"
    );
}

#[test]
fn a_split_writer_hands_the_batch_to_the_queue_instead_of_the_network() {
    let (mut w, _sink, rx) = DepthWriter::for_test(Feed::Dhan).split_for_offload();
    assert!(w.is_offloaded(), "the split must open the hand-off queue");
    w.append_row(&row()).expect("append");
    assert_eq!(w.pending(), 1);

    w.flush().expect("a healthy hand-off is not a failure");

    assert_eq!(w.pending(), 0, "the rows left the producer");
    let batch = rx.try_recv().expect("the batch must be on the queue");
    assert_eq!(batch.rows(), 1, "and it must carry the row count");
}

#[test]
fn a_sent_depth_batch_takes_the_unbacked_mark_with_it() {
    // Review of G4-audit (2026-10-11): the mark was copied into the batch
    // and never cleared, so after ONE unbacked frame every later batch
    // read as unbacked and its rescue failure was reported as lost.
    let (mut w, _sink, rx) = DepthWriter::for_test(Feed::Dhan).split_for_offload();
    w.append_row(&row()).expect("append");
    w.mark_pending_unbacked();
    w.flush().expect("hand-off");
    let first = rx.try_recv().expect("first batch");
    assert!(first.unbacked, "the marked batch carries the mark");
    assert!(first.has_unbacked_rows(), "the accessor reads the mark");
    assert!(!w.pending_unbacked(), "the Sent arm clears the mark");

    w.append_row(&row()).expect("append");
    w.flush().expect("hand-off");
    let second = rx.try_recv().expect("second batch");
    assert!(
        !second.unbacked,
        "a later, fully sequenced batch must read as backed"
    );
    assert!(!second.has_unbacked_rows(), "the accessor reads the mark");
}

#[test]
fn a_full_queue_retains_the_rows_and_is_never_reported_as_a_failure() {
    // THE test. A full queue means the writer is behind, not that anything
    // was lost — the producer keeps its buffer and the next flush retries.
    // Reporting this as `Err` would decay feed health and log a loss for a
    // batch that is still entirely in hand, which is the exact false-loss
    // shape this arm exists to prevent.
    let (mut w, _sink, _rx) = DepthWriter::for_test(Feed::Dhan).split_for_offload();
    for _ in 0..DEPTH_FLUSH_QUEUE_DEPTH {
        w.append_row(&row()).expect("append");
        w.flush().expect("fills the queue");
    }
    // The queue is now full and `_rx` is deliberately not drained.
    w.append_row(&row()).expect("append");
    assert_eq!(w.pending(), 1);

    w.flush()
        .expect("backpressure is not a failure — the rows are still held");

    assert_eq!(
        w.pending(),
        1,
        "the row must still be pending, not silently consumed"
    );
}

#[test]
fn retaining_past_the_span_bound_rescues_rather_than_widening_forever() {
    // "Keep appending while the writer is behind" is correct exactly twice.
    // Past that it is an unbounded memory path wearing a backpressure
    // costume, so the producer cuts to the durable tier and says so.
    let dir = temp_depth_spill_dir();
    let (mut w, _sink, _rx) = DepthWriter::for_test(Feed::Dhan)
        .with_spill_dir_for_test(dir.clone())
        .split_for_offload();
    for _ in 0..DEPTH_FLUSH_QUEUE_DEPTH {
        w.append_row(&row()).expect("append");
        w.flush().expect("fills the queue");
    }
    // Every flush from here finds the queue full.
    let mut last = Ok(());
    for _ in 0..=MAX_DEPTH_RETAINED_FLUSH_SPANS {
        w.append_row(&row()).expect("append");
        last = w.flush();
    }
    assert!(
        last.is_err(),
        "the span past the retention bound must report that rows left the buffer"
    );
    assert_eq!(w.pending(), 0, "and the buffer must be empty afterwards");
    let spilled: Vec<_> = std::fs::read_dir(&dir)
        .expect("spill dir")
        .filter_map(std::result::Result::ok)
        .collect();
    assert!(
        !spilled.is_empty(),
        "the rescue must be DURABLE — a width cap that drops rows is worse \
         than the accumulation it prevents"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_dead_writer_thread_rescues_the_rows_and_reports_it() {
    let dir = temp_depth_spill_dir();
    let (mut w, _sink, rx) = DepthWriter::for_test(Feed::Dhan)
        .with_spill_dir_for_test(dir.clone())
        .split_for_offload();
    drop(rx); // the writer thread died
    w.append_row(&row()).expect("append");

    let outcome = w.flush();

    assert!(
        outcome.is_err(),
        "a gone writer moved rows out of the buffer — that is a failure, \
         and reporting Ok here would forge feed health"
    );
    assert_eq!(w.pending(), 0);
    let spilled: Vec<_> = std::fs::read_dir(&dir)
        .expect("spill dir")
        .filter_map(std::result::Result::ok)
        .collect();
    assert!(
        !spilled.is_empty(),
        "a dead writer must rescue, not drop — the rows are re-ingestable"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn close_offload_returns_the_writer_to_the_synchronous_arm() {
    // Shutdown ordering: the queue closes so the writer thread's blocking
    // recv ends, and any last rows then take the synchronous arm — which,
    // with the sender long gone to the sink, rescues to disk. Rows on disk
    // and named is the correct end-of-session outcome; a wedged join is not.
    let (mut w, _sink, _rx) = DepthWriter::for_test(Feed::Dhan).split_for_offload();
    assert!(w.is_offloaded());
    w.close_offload();
    assert!(
        !w.is_offloaded(),
        "after close the writer must take the synchronous arm"
    );
}

#[test]
fn the_sink_rescues_a_batch_the_network_refused() {
    // `for_test` has no ILP sender, so the sink's write is the
    // QuestDB-unreachable arm — the same one a real network failure takes.
    let dir = temp_depth_spill_dir();
    let (mut w, mut sink, rx) = DepthWriter::for_test(Feed::Dhan)
        .with_spill_dir_for_test(dir.clone())
        .split_for_offload();
    sink.spill_dir.clone_from(&dir);
    w.append_row(&row()).expect("append");
    w.flush().expect("hand-off");
    let mut batch = rx.try_recv().expect("batch");

    let landed = sink.write(&mut batch);

    assert_eq!(
        landed, 0,
        "a failed write must report ZERO rows landed — the caller derives \
         feed health from this number, so it may decay it but never forge it"
    );
    assert_eq!(batch.rows(), 0, "and the batch must not be re-writable");
    let spilled: Vec<_> = std::fs::read_dir(&dir)
        .expect("spill dir")
        .filter_map(std::result::Result::ok)
        .collect();
    assert!(
        !spilled.is_empty(),
        "the sink rescues exactly as the producer does"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_sink_reports_the_rows_that_actually_landed() {
    // Zero rows is not a failure and must not touch the spill tier — an
    // empty flush that wrote a rescue file every 500 ms would fill the
    // 512 MiB cap with nothing.
    let dir = temp_depth_spill_dir();
    let (_w, mut sink, _rx) = DepthWriter::for_test(Feed::Dhan)
        .with_spill_dir_for_test(dir.clone())
        .split_for_offload();
    sink.spill_dir.clone_from(&dir);
    let mut empty = DepthFlushBatch {
        buffer: Buffer::new(questdb::ingress::ProtocolVersion::V1),
        staged: crate::depth_stage::DepthStagedBatch::new(),
        rows: 0,
        min_seq: 0,
        max_seq: 0,
        unbacked: false,
    };
    assert_eq!(sink.write(&mut empty), 0);
    assert!(
        std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0) == 0,
        "an empty batch must never write a rescue file"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_split_takes_the_sender_so_the_producer_cannot_touch_the_network() {
    // The one-way door. If the producer kept a sender, a stray synchronous
    // flush would put a 5 s blocking round trip back on the drain — the
    // exact coupling this change removes — and nothing would catch it.
    let w = DepthWriter::for_test(Feed::Dhan);
    let had_sender = w.sender.is_some();
    let (producer, sink, _rx) = w.split_for_offload();
    assert!(
        producer.sender.is_none(),
        "the producer must not retain the ILP sender after the split"
    );
    assert_eq!(
        sink.sender.is_some(),
        had_sender,
        "and the sink must hold whatever sender there was"
    );
}

#[test]
fn the_depth_producer_ceiling_leaves_headroom_under_the_questdb_wedge() {
    // Const-asserted at the definition too; restated as a test so the
    // reasoning is discoverable from the test list rather than only from a
    // compile error nobody sees until it fires.
    assert!(
        MAX_DEPTH_PRODUCER_BUFFER_BYTES * 2 <= crate::tick_persistence::QUESTDB_MAX_BUF_SIZE_BYTES,
        "past the questdb-rs max_buf_size EVERY flush fails permanently — a wedge, \
         not a degrade — so the rescue arm must fire well before it"
    );
    assert!(
        MAX_DEPTH_RETAINED_FLUSH_SPANS >= 1,
        "a retention bound of zero spills on the first hiccup, which converts \
         ordinary backpressure into disk writes"
    );
    assert!(
        DEPTH_FLUSH_QUEUE_DEPTH >= 1,
        "a zero-depth queue makes every flush a QueueFull and the split pointless"
    );
}

/// The offloaded buffer swap is safe only while every identifier we emit
/// fits the DEFAULT name limit.
///
/// # The residual this pins
///
/// A healthy writer builds its buffer with `sender.new_buffer()`, which
/// carries the sender's negotiated `max_name_len`. `offload_flush` replaces
/// a handed-off buffer with `Buffer::new(protocol)`, which uses the
/// questdb-rs default of 127 — and `Buffer` exposes no getter, so the
/// negotiated value cannot be carried across without pooling buffers or
/// pinning the conf.
///
/// That is a real divergence and it is deliberately NOT engineered around,
/// because it cannot bite: every table and column name this writer emits is
/// far under 127 bytes, so both limits validate identically. The failure
/// would need a server reporting a limit BELOW our longest identifier,
/// which this test makes impossible to reach silently — add a long column
/// name and it fires here rather than as whole rejected flushes in prod.
#[test]
fn every_depth_identifier_fits_the_default_name_limit() {
    // questdb-rs `MAX_NAME_LEN_DEFAULT`, restated rather than imported: it
    // is not re-exported, and a number that only exists in a dependency's
    // private module is a number nothing here can check.
    const QUESTDB_DEFAULT_MAX_NAME_LEN: usize = 127;
    // A generous floor under it. If an identifier ever approaches the real
    // limit, the design decision above needs revisiting rather than the
    // test re-blessing.
    const HEADROOM_FLOOR: usize = 64;

    let mut names: Vec<&str> = vec![MARKET_DEPTH_TABLE];
    names.extend(DEDUP_KEY_MARKET_DEPTH.split(',').map(str::trim));
    for name in names {
        assert!(
            name.len() <= HEADROOM_FLOOR,
            "`{name}` is {} bytes. The offloaded flush replaces the buffer with one \
             built at the questdb-rs default limit of {QUESTDB_DEFAULT_MAX_NAME_LEN}, \
             which is safe only while every identifier sits comfortably under it. \
             Past this floor, carry the sender's negotiated max_name_len across the \
             split instead of re-blessing this number.",
            name.len()
        );
    }
}

/// The `mem::replace` placeholder must carry the REAL floor.
///
/// `for_test` sets the floor to 0, and 0 means NO floor on the sighted
/// path — a writer that always has room. Production briefly holds a
/// placeholder while swapping the live writer for its offload split; the
/// window is transient today, but a floor-0 depth writer escaping it would
/// spill with nothing checking free space, which is the exact inversion
/// the typed blind-write policy was introduced to make impossible.
#[test]
fn the_mem_replace_placeholder_carries_the_production_floor() {
    let placeholder = DepthWriter::placeholder_for_offload_swap(Feed::Dhan);
    assert_eq!(
        placeholder.spill_min_free_headroom,
        crate::tick_persistence::DEPTH_SPILL_MIN_FREE_HEADROOM_BYTES,
        "the placeholder must carry the production depth floor, not the \
         test writer's zero"
    );
    assert!(
        placeholder.spill_min_free_headroom > 0,
        "a floor of zero is not a floor — it allows any write the probe \
         can see space for, however little"
    );
    // Non-vacuous: the thing it is derived FROM really does carry zero, so
    // this test would fail if someone "simplified" the placeholder back to
    // `for_test`.
    assert_eq!(
        DepthWriter::for_test(Feed::Dhan).spill_min_free_headroom,
        0,
        "for_test is expected to carry 0 — if that changed, this test is \
         no longer proving anything and should be re-derived"
    );
}

/// The unsanitised symbol path is guarded in debug — 2026-09-01.
///
/// `append_row` deliberately skips `sanitize_ilp_symbol` because the
/// `const _` block proves every member of the closed sets is ILP-safe.
/// The proof cannot cover a CALLER, and the four fields are `pub`.
///
/// This pins that a value outside the proven sets is caught rather than
/// written. It is a `should_panic` on a `debug_assert!`, so it exercises
/// exactly the build configuration tests and CI run in — and costs
/// nothing in release, which is the point: the highest-volume writer in
/// the process keeps the optimisation.
#[test]
#[should_panic(expected = "is not ILP-safe")]
fn a_hostile_segment_is_refused_in_debug_rather_than_forging_a_row() {
    let mut w = DepthWriter::for_test(Feed::Dhan);
    let mut r = row();
    // A raw newline is the specific value that defeats the encoder: it is
    // escaped as a backslash plus a REAL newline, so it still reaches the
    // wire and splits one record into two.
    r.segment = "NSE\nFNO";
    let _ = w.append_row(&r);
}

/// Same guard, on the field that is part of the DEDUP key.
#[test]
#[should_panic(expected = "is not ILP-safe")]
fn a_hostile_depth_kind_is_refused_in_debug() {
    let mut w = DepthWriter::for_test(Feed::Dhan);
    let mut r = row();
    r.depth_kind = "d20,evil=1";
    let _ = w.append_row(&r);
}

/// And the happy path must still be untouched — a guard that fires on
/// legitimate input would be worse than none.
#[test]
fn every_proven_label_still_appends_cleanly() {
    let mut w = DepthWriter::for_test(Feed::Dhan);
    for (kind, side) in [
        (DEPTH_KIND_5, DEPTH_SIDE_BID),
        (DEPTH_KIND_20, DEPTH_SIDE_ASK),
        (DEPTH_KIND_200, DEPTH_SIDE_BID),
    ] {
        let mut r = row();
        r.depth_kind = kind;
        r.side = side;
        w.append_row(&r).expect("proven labels must append"); // APPROVED: test-only
    }
}

/// Depth's own out-of-window refusal, and it must NOT read as a loss.
///
/// The three counters the callers watch (`tv_depth_rows_dropped_total`
/// and its rescued twin) must be untouched, and `append_row` must return
/// `Ok(())` -- an `Err` here would mark the frame unapplied and the next
/// replay would refuse it again, forever, paging on every cycle.
#[test]
fn an_out_of_window_depth_row_is_refused_as_ok_never_as_a_loss() {
    let mut w = DepthWriter::for_test(Feed::Dhan);
    let mut r = row();
    // 22:13:20 IST -- the old fixture value, now a refusal.
    r.ts_nanos = 1_700_000_000_000_000_000;
    assert!(
        w.append_row(&r).is_ok(),
        "a refusal is Ok(()): an Err marks the frame unapplied and the \
         callers count it as tv_depth_rows_dropped_total, which is alarmed"
    );
    assert_eq!(w.pending, 0, "the refused row must not reach the buffer");
    assert_eq!(w.dropped, 0, "a refusal is NOT a drop");
    assert_eq!(w.rescued, 0, "and it is not a rescue either");
}

/// The closing-auction book, delivered late, is now KEPT.
///
/// This is the regression this whole arrival-grace change exists for, and
/// it fails on the tree as it stood before: the gate asked
/// `row_is_in_an_open_window` of a number that is the ARRIVAL instant, so a
/// snapshot of the 15:39 book handed over at 15:40:05 was refused -- with
/// `Ok(())` returned and no `note_unapplied`, so no replay ever re-offered
/// it. At the measured p99 Dhan lag of 46.37 s that discarded the tail of
/// every session for the slowest 1% of depth frames.
#[test]
fn a_late_delivered_closing_book_is_written_not_silently_refused() {
    let day = row().ts_nanos - (row().ts_nanos % 86_400_000_000_000);
    let at = |secs: i64| day + secs * 1_000_000_000;
    let end = i64::from(tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST);
    let grace = i64::from(tickvault_common::constants::ARRIVAL_GRACE_TAIL_SECS);

    // 15:40:05 -- five seconds past the ungraced close, well inside the
    // measured delivery lag, describing book state from before it.
    let mut w = DepthWriter::for_test(Feed::Dhan);
    let mut r = row();
    r.ts_nanos = at(end + 5);
    assert!(w.append_row(&r).is_ok());
    assert_eq!(
        w.pending, 1,
        "a depth frame delivered 5s past the close must be WRITTEN: its \
         one clock is the arrival instant, so refusing it discards real \
         15:39 book state because the vendor was slow"
    );

    // The measured worst case, 198.69 s, rounded up.
    let mut w = DepthWriter::for_test(Feed::Dhan);
    r.ts_nanos = at(end + 199);
    assert!(w.append_row(&r).is_ok());
    assert_eq!(
        w.pending, 1,
        "the measured 198.69 s worst-case lag must be inside the grace"
    );

    // And the grace still CLOSES -- an open-ended tail is not a grace.
    let mut w = DepthWriter::for_test(Feed::Dhan);
    r.ts_nanos = at(end + grace);
    assert!(w.append_row(&r).is_ok());
    assert_eq!(
        w.pending, 0,
        "past the grace the row must still be refused, or the window has \
         simply been removed for depth"
    );

    // The junk class the window exists for is untouched: an evening
    // restart is hours out and must never be admitted.
    let mut w = DepthWriter::for_test(Feed::Dhan);
    r.ts_nanos = at(18 * 3600);
    assert!(w.append_row(&r).is_ok());
    assert_eq!(w.pending, 0, "an 18:00 restart must still be refused");
    assert_eq!(w.dropped, 0, "and a refusal is still never a drop");
}

/// The pre-TVW3 WAL sentinel: no receipt at all.
///
/// `ws_frame_spill` maps an absent receipt to 0, and the depth row is then
/// stamped `0 + IST_UTC_OFFSET_NANOS` = 1970-01-01 05:30 IST. It must be
/// refused -- a 1970 partition is unreachable by retention and archival,
/// both of which key on the trading day -- but under its OWN reason, not
/// as an ordinary out-of-hours row.
#[test]
fn the_pre_tvw3_wal_sentinel_is_refused_under_its_own_reason() {
    let mut w = DepthWriter::for_test(Feed::Dhan);
    let mut r = row();
    r.ts_nanos = tickvault_common::constants::IST_UTC_OFFSET_NANOS;
    assert!(w.append_row(&r).is_ok());
    assert_eq!(w.pending, 0);
    assert_eq!(w.dropped, 0);
    assert_ne!(
        DEPTH_OUT_OF_WINDOW_REASONS[1], DEPTH_OUT_OF_WINDOW_REASONS[0],
        "the sentinel must be distinguishable from an out-of-hours row"
    );
}

/// A corrupt far-future stamp whose TIME OF DAY looks perfectly normal.
///
/// 2_600_000_000 s is in the year 2052; its seconds-of-day is 51_200 =
/// 14:13:20, squarely inside the session. Only the absolute band check
/// catches it, which is why that check runs BEFORE the window check.
#[test]
fn a_far_future_depth_stamp_that_looks_in_window_is_refused() {
    let mut w = DepthWriter::for_test(Feed::Dhan);
    let mut r = row();
    r.ts_nanos = 2_600_000_000_i64 * 1_000_000_000;
    assert_eq!(
        (2_600_000_000_i64 % 86_400) as u32,
        51_200,
        "fixture precondition: this stamp's time-of-day IS in window"
    );
    assert!(w.append_row(&r).is_ok());
    assert_eq!(w.pending, 0, "the band check must refuse it anyway");
}

/// Depth speaks `arrival_*`, never `ts_*`.
///
/// Depth has ONE clock and it is the arrival stamp; there is no exchange
/// timestamp in the depth protocol at all. A reason label saying `ts_`
/// would tell an operator the EXCHANGE stamped the row out of window --
/// a claim depth cannot express.
#[test]
fn every_depth_reason_says_arrival_because_depth_has_no_exchange_clock() {
    for reason in DEPTH_OUT_OF_WINDOW_REASONS {
        assert!(
            reason.starts_with("arrival_"),
            "{reason} must say arrival: DepthRow::ts_nanos IS the receipt"
        );
    }
    let mut seen = DEPTH_OUT_OF_WINDOW_REASONS;
    seen.sort_unstable();
    seen.windows(2).for_each(|w| {
        assert_ne!(w[0], w[1], "two reasons must never share a metric label");
    });
}

/// The boundary the operator asked for, on the depth path specifically.
///
/// ⚠ AMENDED 2026-09-06 — the 15:40:00 row moved from REFUSED to ACCEPTED,
/// and that is a deliberate behaviour change, not a relaxed assertion.
///
/// The operator's 2026-09-05 rule binds the EVENT clock: a trade the
/// exchange stamped outside [09:00, 15:40) is out of session, and this test
/// pinned exactly that. But `market_depth` has no event clock — the depth
/// protocol carries no exchange timestamp, so `ts_nanos` IS the instant the
/// frame reached us. Judging it on 15:40:00 therefore refused a snapshot of
/// the 15:39 book because the VENDOR was slow, silently and permanently
/// (`Ok(())`, no `note_unapplied`, so no replay re-offers it). At this
/// repository's measured p99 Dhan lag of 46.37 s that discarded the tail of
/// every session for the slowest 1% of depth frames; at the measured max of
/// 198.69 s, the last ~3.3 minutes — the closing-auction book.
///
/// So the boundary below is now the GRACED one, and the two rows that
/// matter are both still pinned: the grace CLOSES at
/// `ARRIVAL_GRACE_TAIL_SECS`, and the window START is not graced at all
/// (08:59:59 is still refused — delivery lag makes a row late, never
/// early). The ungraced event-clock boundary is unchanged and is pinned by
/// `session_window::tests::arrival_grace_does_not_widen_the_event_clock_path`.
#[test]
fn depth_accepts_the_last_in_window_instant_and_refuses_the_next() {
    let midnight = 1_699_920_000_i64;
    let grace = i64::from(tickvault_common::constants::ARRIVAL_GRACE_TAIL_SECS);
    for (sod, want_pending, label) in [
        (32_400_i64, 1_usize, "09:00:00 accepted"),
        (56_699, 1, "15:44:59 accepted"),
        (
            56_700,
            1,
            "15:45:00 accepted — arrival-clocked, inside the grace",
        ),
        (56_700 + grace - 1, 1, "the last graced instant accepted"),
        (56_700 + grace, 0, "one second past the grace refused"),
        (32_399, 0, "08:59:59 refused — the START is never graced"),
    ] {
        let mut w = DepthWriter::for_test(Feed::Dhan);
        let mut r = row();
        r.ts_nanos = (midnight + sod) * 1_000_000_000;
        assert!(w.append_row(&r).is_ok(), "{label}: always Ok");
        assert_eq!(w.pending, want_pending, "{label}");
    }
}

// -- Z7 / Z8a (2026-10-02): queued-rescue floors and synced spills ------

/// A depth row at a sequence far above anything another test acks.
fn z7_row(k: u64) -> (DepthRow, u64) {
    let seq = (1u64 << 61) + (k << 40);
    let mut r = row();
    r.capture_seq = i64::try_from(seq).expect("fits");
    (r, seq)
}

#[test]
fn test_regression_depth_queued_rescue_holds_a_floor_until_the_rescue_thread_settles_it() {
    let dir = spill_tmp("z7-depth-floor");
    let mut w = DepthWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (sink, rx) = w.split_rescue_offload();
    let (r, seq) = z7_row(1);
    w.append_row(&r).expect("append");
    assert_eq!(w.discard_pending(), 1);
    let batch = rx.try_recv().expect("queued");
    let wm = crate::wal_applied_watermark::applied_watermark();
    let kind = crate::wal_applied_watermark::AppliedSink::Depth;
    assert!(batch.floor.is_some());
    assert!(wm.rescue_floor_is_held(kind, seq));
    sink.rescue(&batch);
    assert!(!wm.rescue_floor_is_held(kind, seq));
    assert!(!wm.snapshot().range_has_unapplied(seq, seq));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_regression_depth_refused_rescue_hand_off_retracts_its_floor() {
    let dir = spill_tmp("z7-depth-refused");
    let mut w = DepthWriter::for_test(Feed::Dhan)
        .with_spill_dir_for_test(dir.clone())
        .with_wal_defer_check_for_test(wal_has_it);
    let (sink, rx) = w.split_rescue_offload();
    let wm = crate::wal_applied_watermark::applied_watermark();
    let kind = crate::wal_applied_watermark::AppliedSink::Depth;
    let mut queued = Vec::new();
    for k in 0..DEPTH_RESCUE_QUEUE_DEPTH as u64 {
        let (r, seq) = z7_row(10 + k);
        w.append_row(&r).expect("append");
        assert_eq!(w.discard_pending(), 1);
        queued.push(seq);
    }
    let (r, refused) = z7_row(20);
    w.append_row(&r).expect("append");
    assert_eq!(w.discard_pending(), 1);
    assert!(
        !wm.rescue_floor_is_held(kind, refused),
        "queue full: floor retracted"
    );
    assert!(
        wm.snapshot().range_has_unapplied(refused, refused),
        "deferred to the WAL"
    );
    for seq in &queued {
        assert!(wm.rescue_floor_is_held(kind, *seq));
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
fn test_regression_depth_rescue_sink_reports_a_failed_sync_as_a_failed_rescue() {
    let dir = spill_tmp("z8a-depth-sync-fail");
    let mut w = DepthWriter::for_test(Feed::Dhan).with_spill_dir_for_test(dir.clone());
    let (mut sink, rx) = w.split_rescue_offload();
    sink.spill_sync = Some(|_| Err(std::io::Error::other("injected fdatasync failure")));
    let (r, seq) = z7_row(30);
    w.append_row(&r).expect("append");
    assert_eq!(w.discard_pending(), 1);
    let batch = rx.try_recv().expect("queued");
    let wm = crate::wal_applied_watermark::applied_watermark();
    let unlanded = wm.unlanded_total();
    sink.rescue(&batch);
    assert!(wm.unlanded_total() > unlanded);
    assert!(wm.snapshot().range_has_unapplied(seq, seq));
    assert!(!wm.rescue_floor_is_held(crate::wal_applied_watermark::AppliedSink::Depth, seq));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn spill_failed_depth_ilp_returns_err_when_the_sync_fails() {
    let dir = spill_tmp("z8a-depth-direct");
    let failing: Option<crate::tick_persistence::SpillSyncFn> =
        Some(|_| Err(std::io::Error::other("injected")));
    assert!(
        spill_failed_depth_ilp(
            &dir,
            b"x\n",
            crate::depth_spill_frame::ILP_VERSION_1,
            Feed::Dhan,
            1_700_000_000,
            u64::MAX,
            0,
            failing
        )
        .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// -----------------------------------------------------------------------
// Array-row table, plan item 49e step 2
// -----------------------------------------------------------------------

/// 12:30:00 IST, the same in-window instant `row()` uses.
const BOOK_TS_NANOS: i64 = 1_699_965_000_000_000_000;

fn book_levels(
    n: usize,
) -> (
    [f64; MAX_DEPTH_BOOK_LEVELS],
    [f64; MAX_DEPTH_BOOK_LEVELS],
    [f64; MAX_DEPTH_BOOK_LEVELS],
) {
    let mut p = [0.0_f64; MAX_DEPTH_BOOK_LEVELS];
    let mut q = [0.0_f64; MAX_DEPTH_BOOK_LEVELS];
    let mut o = [0.0_f64; MAX_DEPTH_BOOK_LEVELS];
    for i in 0..n {
        p[i] = 24_500.25 - i as f64 * 0.05;
        q[i] = (750 + i) as f64;
        o[i] = (12 + i) as f64;
    }
    (p, q, o)
}

fn book_row<'a>(p: &'a [f64], q: &'a [f64], o: &'a [f64], seq: i64) -> DepthBookRow<'a> {
    DepthBookRow {
        security_id: 52_175,
        segment: "NSE_FNO",
        depth_kind: DEPTH_KIND_200,
        side: DEPTH_SIDE_BID,
        prices: p,
        quantities: q,
        orders: o,
        capture_seq: seq,
        ts_nanos: BOOK_TS_NANOS,
    }
}

#[test]
fn test_market_depth_book_create_ddl_holds_three_double_arrays() {
    let ddl = market_depth_book_create_ddl();
    for col in [
        "price DOUBLE[]",
        "quantity DOUBLE[]",
        "orders DOUBLE[]",
        "levels LONG",
    ] {
        assert!(ddl.contains(col), "{col} missing from {ddl}");
    }
    assert!(
        !ddl.contains("level LONG"),
        "a book row carries no per-level column"
    );
    assert!(ddl.contains("PARTITION BY HOUR WAL"));
    assert!(ddl.contains(MARKET_DEPTH_BOOK_TABLE));
}

#[test]
fn test_market_depth_book_ensure_statements_never_drop_and_end_on_the_dedup_key() {
    let stmts = market_depth_book_ensure_statements();
    assert_eq!(stmts.first(), Some(&market_depth_book_create_ddl()));
    assert_eq!(stmts.len(), 1 + MARKET_DEPTH_BOOK_COLUMNS.len() + 1);
    assert!(
        stmts
            .iter()
            .all(|s| !s.to_ascii_uppercase().contains("DROP"))
    );
    assert_eq!(
        stmts.last().map(String::as_str),
        Some(
            "ALTER TABLE market_depth_book DEDUP ENABLE UPSERT KEYS(ts, security_id, segment, depth_kind, side, capture_seq, feed)"
        )
    );
}

/// The book key is the level key with `level` removed and nothing else
/// changed: `segment` (I-P1-11), `depth_kind`, `capture_seq` and `feed`
/// all stay.
#[test]
fn test_book_dedup_key_is_the_level_key_without_level() {
    let level_cols: Vec<&str> = DEDUP_KEY_MARKET_DEPTH
        .split(", ")
        .filter(|c| *c != "level")
        .collect();
    let book_cols: Vec<&str> = DEDUP_KEY_MARKET_DEPTH_BOOK.split(", ").collect();
    assert_eq!(level_cols, book_cols);
    for must in ["segment", "feed", "depth_kind", "capture_seq", "side"] {
        assert!(
            book_cols.contains(&must),
            "{must} missing from the book key"
        );
    }
}

/// Pinned, never negotiated: arrays exist only in ILP v2, and an unpinned
/// client negotiates v3, which fails a v2 buffer at flush.
#[test]
fn test_depth_layout_protocol_number_pins_v1_and_v2_in_the_conf() {
    let cfg = QuestDbConfig {
        host: "tv-questdb".to_string(),
        http_port: 9000,
        pg_port: 1,
        ilp_port: 1,
    };
    let levels = depth_ilp_http_conf(&cfg, DepthLayout::Levels);
    let book = depth_ilp_http_conf(&cfg, DepthLayout::Book);
    assert!(levels.contains("protocol_version=1;"), "{levels}");
    assert!(book.contains("protocol_version=2;"), "{book}");
    for conf in [&levels, &book] {
        assert!(conf.contains("retry_timeout=0;"));
        assert!(conf.contains("request_timeout=5000;"));
    }
    assert_eq!(DepthLayout::Book.protocol(), ProtocolVersion::V2);
    assert_eq!(DepthLayout::Levels.protocol(), ProtocolVersion::V1);
}

#[test]
fn test_append_book_row_writes_a_200_level_side_as_one_row() {
    let mut w = DepthWriter::for_test_book(Feed::Dhan);
    assert_eq!(w.layout(), DepthLayout::Book);
    let (p, q, o) = book_levels(200);
    w.append_book_row(&book_row(&p, &q, &o, 7)).expect("append");
    // ONE line in the buffer, counted as its 200 levels so every flush
    // and loss counter reads the unit the level layout counts.
    assert_eq!(
        w.pending(),
        200,
        "pending counts the levels the row carries"
    );
    let bytes = w.pending_ilp_bytes();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.starts_with("market_depth_book,"), "{}", &text[..40]);
    assert!(text.contains("levels=200i"));
    assert!(text.contains("depth_kind=d200"));
    assert!(text.contains("segment=NSE_FNO"));
    assert!(text.contains("feed=dhan"));
    // A level row for the same side would be ~200 lines; the book is one.
    assert_eq!(bytes.last(), Some(&b'\n'));
    assert!(
        w.pending_bytes() > 200 * 8 * 3,
        "three arrays of 200 doubles"
    );
}

#[test]
fn test_a_refused_level_travels_as_nan_in_its_slot() {
    let mut w = DepthWriter::for_test_book(Feed::Dhan);
    let (mut p, q, o) = book_levels(20);
    p[3] = f64::NAN;
    w.append_book_row(&book_row(&p[..20], &q[..20], &o[..20], 9))
        .expect("a NaN slot is kept, never skipped");
    assert_eq!(w.pending(), 20, "the NaN slot still counts as a level");
    assert!(String::from_utf8_lossy(&w.pending_ilp_bytes()).contains("levels=20i"));
}

#[test]
fn test_an_empty_book_is_one_row_with_empty_arrays() {
    let mut w = DepthWriter::for_test_book(Feed::Dhan);
    w.append_book_row(&book_row(&[], &[], &[], 11))
        .expect("empty book");
    assert_eq!(w.pending(), 1, "a side with no levels still counts one");
    assert!(String::from_utf8_lossy(&w.pending_ilp_bytes()).contains("levels=0i"));
}

#[test]
fn test_unequal_or_oversized_arrays_are_refused_with_nothing_written() {
    let mut w = DepthWriter::for_test_book(Feed::Dhan);
    let (p, q, o) = book_levels(20);
    assert!(
        w.append_book_row(&book_row(&p[..20], &q[..19], &o[..20], 3))
            .is_err()
    );
    assert!(
        w.append_book_row(&book_row(&p[..20], &q[..20], &o[..21], 3))
            .is_err()
    );
    let big = [1.0_f64; MAX_DEPTH_BOOK_LEVELS + 1];
    assert!(w.append_book_row(&book_row(&big, &big, &big, 3)).is_err());
    assert_eq!(w.pending(), 0);
    assert!(
        w.buffer.as_bytes().is_empty(),
        "a refusal writes no partial line"
    );
}

/// One writer writes one table: a level row on a book writer would leave
/// the arrays NULL over a stored book.
#[test]
fn test_each_writer_refuses_the_other_layout() {
    let mut book = DepthWriter::for_test_book(Feed::Dhan);
    assert!(book.append_row(&row()).is_err());
    assert_eq!(book.pending(), 0);
    let mut levels = DepthWriter::for_test(Feed::Dhan);
    let (p, q, o) = book_levels(5);
    assert!(
        levels
            .append_book_row(&book_row(&p[..5], &q[..5], &o[..5], 4))
            .is_err()
    );
    assert_eq!(levels.pending(), 0);
    assert!(levels.append_row(&row()).is_ok());
}

#[test]
fn test_an_out_of_window_book_row_is_refused_like_a_level_row() {
    let mut w = DepthWriter::for_test_book(Feed::Dhan);
    let (p, q, o) = book_levels(5);
    let mut r = book_row(&p[..5], &q[..5], &o[..5], 5);
    r.ts_nanos = tickvault_common::constants::IST_UTC_OFFSET_NANOS;
    w.append_book_row(&r).expect("refused rows are Ok, counted");
    // 22:13:20 IST, outside every session window.
    r.ts_nanos = 1_700_000_000_000_000_000;
    w.append_book_row(&r).expect("refused rows are Ok, counted");
    assert_eq!(w.pending(), 0);
    assert_eq!(
        depth_arrival_window_refusal(BOOK_TS_NANOS),
        None,
        "the in-window fixture is still in window"
    );
}

/// Plan item 49e step 3: with QuestDB unreachable the book-table ensure
/// reports false (every statement refused), so the boot DDL report shows
/// the depth tables as not ensured rather than a false OK.
#[tokio::test]
async fn test_ensure_market_depth_book_table_reports_false_when_questdb_is_unreachable() {
    let cfg = QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port: 1,
        pg_port: 1,
        ilp_port: 1,
    };
    assert_eq!(
        ensure_market_depth_book_table(&cfg).await,
        BookEnsureOutcome::Failed
    );
}

/// Review 2026-10-29: the LH-01 refusal loses nothing (depth stays in
/// `market_depth`), so it must not move `tv_depth_persist_errors_total`,
/// the series the always-armed market-data persistence-loss alarm sums.
/// Before the fix it bumped `{stage="ensure_ddl"}` on every boot.
#[test]
fn test_lh01_refusal_does_not_move_the_persistence_loss_counter() {
    let rt = crate::tick_spill_replay::tests::counter_test_runtime();
    let port = rt.block_on(lh01_spawn_stub(
        lh01_http_200(LH01_AUTO_CREATED_COLUMNS),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    ));
    let loss =
        crate::tick_spill_replay::tests::OneCounterRecorder::new("tv_depth_persist_errors_total");
    let (outcome, loss_moved) = loss.count_during(
        &rt,
        ensure_market_depth_book_table_at(&lh01_cfg(port), DP5_OUT_OF_HOLD_UNIX),
    );
    assert_eq!(outcome, BookEnsureOutcome::LayoutRefused);
    assert!(!outcome.is_ensured());
    assert_eq!(loss_moved, 0, "a no-loss refusal is not a persistence loss");
    // It is still counted, on the non-loss series.
    let refused = crate::tick_spill_replay::tests::OneCounterRecorder::new(
        MARKET_DEPTH_BOOK_LAYOUT_REFUSED_COUNTER,
    );
    let (outcome2, refused_moved) = refused.count_during(
        &rt,
        ensure_market_depth_book_table_at(&lh01_cfg(port), DP5_OUT_OF_HOLD_UNIX),
    );
    assert_eq!(outcome2, BookEnsureOutcome::LayoutRefused);
    assert_eq!(refused_moved, 1);
}

/// Only `Ensured` arms the array-row writer.
#[test]
fn test_book_ensure_outcome_is_ensured_only_when_ensured() {
    assert!(BookEnsureOutcome::Ensured.is_ensured());
    assert!(!BookEnsureOutcome::Failed.is_ensured());
    assert!(!BookEnsureOutcome::LayoutRefused.is_ensured());
}

/// Review 2026-10-29: the remedy never drops a table with rows (it is
/// renamed), and says to start inside the depth replay hold, so a spilled
/// book row cannot auto-create the table again before the boot CREATE.
#[test]
fn test_lh01_remedy_keeps_rows_and_starts_inside_the_depth_replay_hold() {
    let r = MARKET_DEPTH_BOOK_TS_REMEDY;
    assert!(r.contains("RENAME TABLE market_depth_book TO"), "{r}");
    assert!(
        r.contains("If it is 0, DROP TABLE market_depth_book"),
        "{r}"
    );
    assert!(r.contains("08:30 IST start"), "{r}");
    assert!(r.contains("data/spill/depth"), "{r}");
    // The window the remedy names is the replay hold the code enforces
    // (Wave 47 Choice B: held through live MCX persist close 23:34/23:59 IST).
    let today_ist = chrono::DateTime::from_timestamp(
        chrono::Utc::now()
            .timestamp()
            .saturating_add(tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64),
        0,
    )
    .expect("today IST")
    .date_naive();
    let today_end = tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(today_ist);
    assert!(crate::tick_spill_replay::depth_replay_held_at(
        8 * 3600 + 30 * 60
    ));
    assert!(crate::tick_spill_replay::depth_replay_held_at(
        crate::tick_spill_replay::DEPTH_REPLAY_HOLD_END_SECS_OF_DAY_IST
    ));
    assert!(!crate::tick_spill_replay::depth_replay_held_at(today_end));
    assert!(
        r.contains("00:35 IST stop") && r.contains("08:00") && r.contains("23:34/23:59"),
        "{r}"
    );
}

/// The column list of a `market_depth_book` the boot CREATE would have
/// made: every data column plus a designated `ts`.
fn book_columns_as_created() -> Vec<TableColumn> {
    let mut out: Vec<TableColumn> = MARKET_DEPTH_BOOK_COLUMNS
        .iter()
        .map(|(name, ty)| TableColumn {
            name: (*name).to_string(),
            ty: (*ty).to_string(),
            designated: false,
        })
        .collect();
    out.push(TableColumn {
        name: "ts".to_string(),
        ty: "TIMESTAMP".to_string(),
        designated: true,
    });
    out
}

/// LH-01: a table created by the boot CREATE has its designated `ts`, so
/// the ensure goes ahead.
#[test]
fn test_book_ts_check_accepts_the_table_the_create_makes() {
    assert_eq!(
        market_depth_book_designated_ts_problem(&book_columns_as_created()),
        None
    );
}

/// LH-01: an absent table (no columns) is left to the CREATE.
#[test]
fn test_book_ts_check_leaves_an_absent_table_to_the_create() {
    assert_eq!(market_depth_book_designated_ts_problem(&[]), None);
}

/// LH-01 (live, 2026-10-28): the table an ILP write auto-creates names its
/// designated timestamp `timestamp`, so every boot's DEDUP ALTER failed with
/// "deduplicate key column not found [column=ts]". The check names it.
#[test]
fn test_book_ts_check_names_a_designated_timestamp_under_another_name() {
    let mut cols = book_columns_as_created();
    cols.retain(|c| c.name != "ts");
    cols.push(TableColumn {
        name: "timestamp".to_string(),
        ty: "TIMESTAMP".to_string(),
        designated: true,
    });
    assert_eq!(
        market_depth_book_designated_ts_problem(&cols),
        Some(BookTimestampProblem::Misnamed {
            designated: "timestamp".to_string(),
            plain_ts_present: false,
        })
    );
}

/// LH-01: a `ts` column that is not the designated timestamp is still a
/// refusal: the DEDUP key needs `ts` to BE the designated timestamp.
#[test]
fn test_book_ts_check_refuses_a_plain_ts_column() {
    let mut cols = book_columns_as_created();
    for c in &mut cols {
        c.designated = false;
    }
    assert_eq!(
        market_depth_book_designated_ts_problem(&cols),
        Some(BookTimestampProblem::Missing {
            plain_ts_present: true,
        })
    );
    cols.push(TableColumn {
        name: "timestamp".to_string(),
        ty: "TIMESTAMP".to_string(),
        designated: true,
    });
    assert_eq!(
        market_depth_book_designated_ts_problem(&cols),
        Some(BookTimestampProblem::Misnamed {
            designated: "timestamp".to_string(),
            plain_ts_present: true,
        })
    );
}

/// LH-01: a table with no `ts` and no designated timestamp at all.
#[test]
fn test_book_ts_check_refuses_a_table_with_no_designated_timestamp() {
    let mut cols = book_columns_as_created();
    cols.retain(|c| c.name != "ts");
    assert_eq!(
        market_depth_book_designated_ts_problem(&cols),
        Some(BookTimestampProblem::Missing {
            plain_ts_present: false,
        })
    );
}

/// LH-01: the `/exec` answer to `SELECT * FROM table_columns(..)` is read
/// by column NAME, so a QuestDB that adds or reorders columns still parses.
#[test]
fn test_parse_table_columns_answer_reads_by_column_name() {
    let body = r#"{"query":"x","columns":[{"name":"designated","type":"BOOLEAN"},{"name":"indexed","type":"BOOLEAN"},{"name":"column","type":"STRING"},{"name":"type","type":"STRING"}],"timestamp":-1,"dataset":[[false,false,"feed","SYMBOL"],[true,false,"timestamp","TIMESTAMP"]],"count":2}"#;
    let cols = parse_table_columns_answer(body).expect("parses");
    assert_eq!(cols.len(), 2);
    assert_eq!(cols[1].name, "timestamp");
    assert_eq!(cols[1].ty, "TIMESTAMP");
    assert!(cols[1].designated);
    assert!(!cols[0].designated);
    assert_eq!(
        market_depth_book_designated_ts_problem(&cols),
        Some(BookTimestampProblem::Misnamed {
            designated: "timestamp".to_string(),
            plain_ts_present: false,
        })
    );
}

/// LH-01: an answer the check cannot read is `None`, never a refusal:
/// the ensure then runs as before and reports what QuestDB says.
#[test]
fn test_parse_table_columns_answer_refuses_nothing_it_cannot_read() {
    assert_eq!(parse_table_columns_answer("not json"), None);
    assert_eq!(
        parse_table_columns_answer(r#"{"error":"table does not exist"}"#),
        None
    );
    let no_designated = r#"{"columns":[{"name":"column","type":"STRING"}],"dataset":[["feed"]]}"#;
    assert_eq!(parse_table_columns_answer(no_designated), None);
}

/// The answer an ILP-auto-created `market_depth_book` gives to
/// `table_columns(..)`: designated timestamp named `timestamp`, no `ts`.
const LH01_AUTO_CREATED_COLUMNS: &str = r#"{"query":"x","columns":[{"name":"column","type":"STRING"},{"name":"type","type":"STRING"},{"name":"designated","type":"BOOLEAN"}],"timestamp":-1,"dataset":[["feed","SYMBOL",false],["price","DOUBLE[]",false],["timestamp","TIMESTAMP",true]],"count":3}"#;

fn lh01_http_200(body: &str) -> &'static str {
    let resp = String::from("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: ")
        + &body.len().to_string()
        + "\r\n\r\n"
        + body;
    Box::leak(resp.into_boxed_str())
}

/// A stub QuestDB: `columns_answer` for the `table_columns` probe, `{}`
/// (200) for every other statement; `dedup_seen` turns true when any
/// request carries a DEDUP statement.
async fn lh01_spawn_stub(
    columns_answer: &'static str,
    dedup_seen: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> u16 {
    let other = lh01_http_200("[]");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let dedup_seen = std::sync::Arc::clone(&dedup_seen);
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = Vec::with_capacity(2048);
                let mut tmp = [0u8; 2048];
                while let Ok(n) = stream.read(&mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 16_384 {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&buf);
                let first = request.lines().next().unwrap_or("");
                if first.contains("DEDUP") {
                    dedup_seen.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let resp = if first.contains("table_columns") {
                    columns_answer
                } else {
                    other
                };
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            });
        }
    });
    port
}

/// PR DP-5 stub QuestDB: the auto-created (wrong-timestamp) columns for
/// the `table_columns` probe, `count_answer` for `SELECT count()`, the
/// i-th of `wal_answers` for the i-th `wal_tables()` read (the last one
/// repeats), `rename_answer` for `RENAME TABLE`, `[]` (200) for everything
/// else. Returns the port, whether a RENAME, a DROP and a DEDUP statement
/// were seen.
async fn dp5_spawn_stub(
    count_answer: &'static str,
    wal_answers: Vec<&'static str>,
    rename_answer: &'static str,
) -> (
    u16,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let other = lh01_http_200("[]");
    let columns = lh01_http_200(LH01_AUTO_CREATED_COLUMNS);
    let (rename_seen, drop_seen, dedup_seen) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let wal_reads = Arc::new(AtomicUsize::new(0));
    let wal_answers = Arc::new(wal_answers);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let flags = (
        Arc::clone(&rename_seen),
        Arc::clone(&drop_seen),
        Arc::clone(&dedup_seen),
    );
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let (rename_flag, drop_flag, dedup_flag) = (
                Arc::clone(&flags.0),
                Arc::clone(&flags.1),
                Arc::clone(&flags.2),
            );
            let (wal_reads, wal_answers) = (Arc::clone(&wal_reads), Arc::clone(&wal_answers));
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let first = request.lines().next().unwrap_or("");
                if first.contains("DEDUP") {
                    dedup_flag.store(true, Ordering::SeqCst);
                }
                let resp = if first.contains("wal_tables") {
                    let i = wal_reads.fetch_add(1, Ordering::SeqCst);
                    wal_answers[i.min(wal_answers.len() - 1)]
                } else if first.contains("count%28%29") {
                    count_answer
                } else if first.contains("RENAME") {
                    rename_flag.store(true, Ordering::SeqCst);
                    rename_answer
                } else if first.contains("DROP") {
                    drop_flag.store(true, Ordering::SeqCst);
                    other
                } else if first.contains("table_columns") {
                    columns
                } else {
                    other
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    (port, rename_seen, drop_seen, dedup_seen)
}

fn dp5_count(n: i64) -> &'static str {
    lh01_http_200(&format!(
        r#"{{"query":"x","columns":[{{"name":"count","type":"LONG"}}],"dataset":[[{n}]],"count":1}}"#
    ))
}

fn dp5_wal(writer: i64, sequencer: i64, suspended: bool) -> &'static str {
    lh01_http_200(&format!(
        r#"{{"query":"x","columns":[{{"name":"name","type":"STRING"}},{{"name":"suspended","type":"BOOLEAN"}},{{"name":"writerTxn","type":"LONG"}},{{"name":"sequencerTxn","type":"LONG"}}],"dataset":[["market_depth_book",{suspended},{writer},{sequencer}]],"count":1}}"#
    ))
}

/// 2026-11-06 10:00 IST (inside the depth spill replay hold).
const DP5_IN_HOLD_UNIX: i64 = 1_793_939_400;
/// 2026-11-06 01:00 IST (outside the Choice B 08:00–23:59 IST hold: the replay can post a row).
const DP5_OUT_OF_HOLD_UNIX: i64 = DP5_IN_HOLD_UNIX - 9 * 3_600;

// Regression: 2026-11-06 (PR DP-5) — market_depth_book existed with
// designated timestamp `timestamp` and 0 rows, so every boot refused
// array rows and inline depth wrote ~7 GiB an hour of level rows.
#[tokio::test]
async fn test_regression_dp5_an_empty_applied_wrong_ts_book_is_renamed_never_dropped() {
    let (port, rename_seen, drop_seen, dedup_seen) = dp5_spawn_stub(
        dp5_count(0),
        vec![dp5_wal(7, 7, false)],
        lh01_http_200("{}"),
    )
    .await;
    assert_eq!(
        ensure_market_depth_book_table_at(&lh01_cfg(port), DP5_IN_HOLD_UNIX).await,
        BookEnsureOutcome::Ensured
    );
    assert!(rename_seen.load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        !drop_seen.load(std::sync::atomic::Ordering::SeqCst),
        "nothing is ever dropped"
    );
    assert!(
        dedup_seen.load(std::sync::atomic::Ordering::SeqCst),
        "re-created with its DEDUP key"
    );
}

// Review (PR DP): outside 08:00-15:45 IST the depth spill replay is live
// and can ack a row between the count and the rename.
#[tokio::test]
async fn test_dp5_outside_the_depth_replay_hold_the_book_is_kept() {
    let (port, rename_seen, drop_seen, _) = dp5_spawn_stub(
        dp5_count(0),
        vec![dp5_wal(7, 7, false)],
        lh01_http_200("{}"),
    )
    .await;
    assert_eq!(
        ensure_market_depth_book_table_at(&lh01_cfg(port), DP5_OUT_OF_HOLD_UNIX).await,
        BookEnsureOutcome::LayoutRefused
    );
    assert!(!rename_seen.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!drop_seen.load(std::sync::atomic::Ordering::SeqCst));
}

// Review (PR DP): a sequencer transaction landing between the two reads
// around the count means a writer reached the table: kept.
#[tokio::test]
async fn test_dp5_a_sequencer_moving_around_the_count_keeps_the_book() {
    let (port, rename_seen, _, _) = dp5_spawn_stub(
        dp5_count(0),
        vec![dp5_wal(7, 7, false), dp5_wal(8, 8, false)],
        lh01_http_200("{}"),
    )
    .await;
    assert_eq!(
        ensure_market_depth_book_table_at(&lh01_cfg(port), DP5_IN_HOLD_UNIX).await,
        BookEnsureOutcome::LayoutRefused
    );
    assert!(!rename_seen.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn test_dp5_a_book_with_rows_is_never_renamed() {
    let (port, rename_seen, drop_seen, _) = dp5_spawn_stub(
        dp5_count(5),
        vec![dp5_wal(7, 7, false)],
        lh01_http_200("{}"),
    )
    .await;
    assert_eq!(
        ensure_market_depth_book_table_at(&lh01_cfg(port), DP5_IN_HOLD_UNIX).await,
        BookEnsureOutcome::LayoutRefused
    );
    assert!(!rename_seen.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!drop_seen.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn test_dp5_unreadable_count_or_unapplied_wal_refuses_and_keeps_the_table() {
    for (count, wal) in [
        (lh01_http_200("[]"), dp5_wal(7, 7, false)),
        (
            lh01_http_200("HTTP/1.1 500 Internal Server Error\r\n\r\n"),
            dp5_wal(7, 7, false),
        ),
        (dp5_count(0), dp5_wal(6, 7, false)),
        (dp5_count(0), dp5_wal(7, 7, true)),
        (dp5_count(0), lh01_http_200("[]")),
    ] {
        let (port, rename_seen, _, _) = dp5_spawn_stub(count, vec![wal], lh01_http_200("{}")).await;
        assert_eq!(
            ensure_market_depth_book_table_at(&lh01_cfg(port), DP5_IN_HOLD_UNIX).await,
            BookEnsureOutcome::LayoutRefused
        );
        assert!(
            !rename_seen.load(std::sync::atomic::Ordering::SeqCst),
            "never renamed on a guess"
        );
    }
}

#[tokio::test]
async fn test_dp5_a_failed_rename_keeps_the_refusal() {
    let failed = "HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\n\r\n{}";
    let (port, rename_seen, _, dedup_seen) =
        dp5_spawn_stub(dp5_count(0), vec![dp5_wal(7, 7, false)], failed).await;
    assert_eq!(
        ensure_market_depth_book_table_at(&lh01_cfg(port), DP5_IN_HOLD_UNIX).await,
        BookEnsureOutcome::LayoutRefused
    );
    assert!(rename_seen.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!dedup_seen.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn test_dp5_book_self_heal_decision_book_wal_applied_book_sequencer_txn_book_self_heal_rename_target()
 {
    let ok = BookSelfHealReadings {
        replay_held: true,
        row_count: Some(0),
        wal_applied_before: Some(true),
        wal_applied: Some(true),
        sequencer_before: Some(7),
        sequencer_after: Some(7),
    };
    assert_eq!(book_self_heal_decision(ok), Ok(()));
    assert_eq!(
        book_self_heal_decision(BookSelfHealReadings {
            replay_held: false,
            ..ok
        }),
        Err(BookSelfHeal::RefusedReplayLive)
    );
    assert_eq!(
        book_self_heal_decision(BookSelfHealReadings {
            sequencer_after: Some(8),
            ..ok
        }),
        Err(BookSelfHeal::RefusedTxnMoved)
    );
    assert_eq!(
        book_self_heal_decision(BookSelfHealReadings {
            row_count: Some(1),
            ..ok
        }),
        Err(BookSelfHeal::RefusedRows)
    );
    assert_eq!(
        book_self_heal_decision(BookSelfHealReadings {
            row_count: Some(9),
            wal_applied: None,
            ..ok
        }),
        Err(BookSelfHeal::RefusedRows)
    );
    for r in [
        BookSelfHealReadings {
            row_count: None,
            ..ok
        },
        BookSelfHealReadings {
            wal_applied: Some(false),
            ..ok
        },
        BookSelfHealReadings {
            wal_applied: None,
            ..ok
        },
        // Regression: 2026-11-06 combined review — rows committed but not
        // yet applied at the count, applied by the second read.
        BookSelfHealReadings {
            wal_applied_before: Some(false),
            ..ok
        },
        BookSelfHealReadings {
            wal_applied_before: None,
            ..ok
        },
        BookSelfHealReadings {
            row_count: Some(-1),
            ..ok
        },
        BookSelfHealReadings {
            sequencer_before: None,
            ..ok
        },
    ] {
        assert_eq!(
            book_self_heal_decision(r),
            Err(BookSelfHeal::RefusedUnknown)
        );
    }
    let row = |name: &str, suspended, w, s| crate::wal_suspension_watcher::WalTableRow {
        name: name.to_string(),
        suspended,
        writer_txn: w,
        sequencer_txn: s,
        error_tag: None,
        error_message: None,
    };
    assert_eq!(book_wal_applied(&[]), None);
    assert_eq!(
        book_wal_applied(&[row("ticks", false, Some(1), Some(1))]),
        None
    );
    assert_eq!(
        book_wal_applied(&[row(MARKET_DEPTH_BOOK_TABLE, false, Some(3), Some(3))]),
        Some(true)
    );
    assert_eq!(
        book_wal_applied(&[row(MARKET_DEPTH_BOOK_TABLE, false, Some(2), Some(3))]),
        Some(false)
    );
    assert_eq!(
        book_wal_applied(&[row(MARKET_DEPTH_BOOK_TABLE, true, Some(3), Some(3))]),
        Some(false)
    );
    assert_eq!(
        book_wal_applied(&[row(MARKET_DEPTH_BOOK_TABLE, false, None, Some(3))]),
        None
    );
    assert_eq!(
        book_sequencer_txn(&[row(MARKET_DEPTH_BOOK_TABLE, false, None, Some(3))]),
        Some(3)
    );
    assert_eq!(
        book_sequencer_txn(&[row("ticks", false, None, Some(3))]),
        None
    );
    assert_eq!(
        book_self_heal_rename_target(DP5_IN_HOLD_UNIX),
        "market_depth_book_lh01_20261106"
    );
    assert!(crate::tick_spill_replay::depth_replay_held_at_unix(
        DP5_IN_HOLD_UNIX
    ));
    assert!(!crate::tick_spill_replay::depth_replay_held_at_unix(
        DP5_OUT_OF_HOLD_UNIX
    ));
    for o in BookSelfHeal::ALL {
        assert!(!o.as_str().is_empty());
    }
}
fn lh01_cfg(http_port: u16) -> QuestDbConfig {
    QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port,
        pg_port: 1,
        ilp_port: 1,
    }
}

/// LH-01 end to end: against a QuestDB whose `market_depth_book` names its
/// designated timestamp `timestamp`, the ensure refuses BEFORE it sends any
/// statement (so no generic DEDUP failure) and reports false. Before the
/// fix it sent every statement and, with a QuestDB that accepts them,
/// reported true over a table whose DEDUP key can never exist.
#[tokio::test]
async fn test_ensure_market_depth_book_refuses_a_misnamed_designated_timestamp() {
    let dedup_seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let port = lh01_spawn_stub(
        lh01_http_200(LH01_AUTO_CREATED_COLUMNS),
        std::sync::Arc::clone(&dedup_seen),
    )
    .await;
    assert_eq!(
        ensure_market_depth_book_table(&lh01_cfg(port)).await,
        BookEnsureOutcome::LayoutRefused
    );
    assert!(
        !dedup_seen.load(std::sync::atomic::Ordering::SeqCst),
        "the refusal comes before the DEDUP statement"
    );
}

/// LH-01: a probe answer it cannot read refuses nothing; the ensure runs
/// every statement as before (the DEDUP one included) and reports true.
#[tokio::test]
async fn test_ensure_market_depth_book_runs_as_before_when_the_probe_is_unreadable() {
    let dedup_seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let port = lh01_spawn_stub(lh01_http_200("[]"), std::sync::Arc::clone(&dedup_seen)).await;
    assert_eq!(
        ensure_market_depth_book_table(&lh01_cfg(port)).await,
        BookEnsureOutcome::Ensured
    );
    assert!(dedup_seen.load(std::sync::atomic::Ordering::SeqCst));
}

/// LH-01: the refusal names the cause and the manual remedy, and never
/// drops anything itself.
#[test]
fn test_book_ts_problem_text_names_cause_and_remedy() {
    let text = BookTimestampProblem::Misnamed {
        designated: "timestamp".to_string(),
        plain_ts_present: false,
    }
    .cause();
    assert!(text.contains("timestamp"), "{text}");
    let missing = BookTimestampProblem::Missing {
        plain_ts_present: true,
    }
    .cause();
    assert!(missing.contains("not the designated"), "{missing}");
    assert!(MARKET_DEPTH_BOOK_TS_REMEDY.contains("outside market hours"));
    assert!(MARKET_DEPTH_BOOK_TS_REMEDY.contains("DROP TABLE market_depth_book"));
}

#[test]
fn test_buffer_bytes_returns_the_binary_book_line_buffer_utf8_cannot_show() {
    let mut w = DepthWriter::for_test_book(Feed::Dhan);
    assert!(w.buffer_bytes().is_empty());
    let (p, q, o) = book_levels(3);
    w.append_book_row(&book_row(&p[..3], &q[..3], &o[..3], 7))
        .expect("append");
    // PF-4b (2026-11-06): the drain stages the row, so the text buffer
    // stays empty and `pending_ilp_bytes` writes it as the writer would;
    // `pending_bytes` is that text's exact size.
    assert!(w.buffer_bytes().is_empty(), "the drain wrote no text");
    let bytes = w.pending_ilp_bytes();
    assert!(bytes.starts_with(MARKET_DEPTH_BOOK_TABLE.as_bytes()));
    assert_eq!(bytes.len(), w.pending_bytes());
}

#[test]
fn test_book_flush_due_by_pending_bytes_never_for_a_level_writer() {
    let mut w = DepthWriter::for_test_book(Feed::Dhan);
    let (p, q, o) = book_levels(200);
    let mut seq = 1_i64;
    while !w.book_flush_due() {
        w.append_book_row(&book_row(&p, &q, &o, seq))
            .expect("append");
        seq += 1;
        assert!(seq < 10_000, "8 MiB must arrive within a few thousand rows");
    }
    assert!(w.pending_bytes() >= DEPTH_BOOK_FLUSH_BYTES);
    assert!(
        w.pending_bytes() < DEPTH_BOOK_FLUSH_BYTES + 16 * 1024,
        "due on the row that crosses the bound, not later"
    );
    let mut levels = DepthWriter::for_test(Feed::Dhan);
    for _ in 0..10 {
        levels.append_row(&row()).expect("append");
    }
    assert!(!levels.book_flush_due());
    // A full flush queue of book batches holds at most one producer
    // buffer's worth of bytes.
    assert!(DEPTH_BOOK_FLUSH_BYTES * DEPTH_FLUSH_QUEUE_DEPTH <= MAX_DEPTH_PRODUCER_BUFFER_BYTES);
}

/// Regression (2026-12-24): a full queue hands the batch back still at the
/// 8 MiB trigger, and the drain asks after every frame, so the retained
/// spans were used up by three frames and the batch went to the spill at
/// once. Each retained span must now hold another 8 MiB.
#[test]
fn test_regression_book_flush_due_waits_for_another_span_after_a_full_queue() {
    let dir = temp_depth_spill_dir();
    let (mut w, _sink, _rx) = DepthWriter::for_test_book(Feed::Dhan)
        .with_spill_dir_for_test(dir.clone())
        .split_for_offload();
    let (p, q, o) = book_levels(200);
    let mut seq = 1_i64;
    for _ in 0..DEPTH_FLUSH_QUEUE_DEPTH {
        w.append_book_row(&book_row(&p, &q, &o, seq))
            .expect("append");
        seq += 1;
        w.flush().expect("fills the queue");
    }
    // The queue is full and nothing drains it.
    for span in 1..=MAX_DEPTH_RETAINED_FLUSH_SPANS as usize + 1 {
        while !w.book_flush_due() {
            w.append_book_row(&book_row(&p, &q, &o, seq))
                .expect("append");
            seq += 1;
        }
        assert!(
            w.pending_bytes() >= span * DEPTH_BOOK_FLUSH_BYTES,
            "span {span} came due at {} bytes",
            w.pending_bytes()
        );
        assert!(w.pending_bytes() < MAX_DEPTH_PRODUCER_BUFFER_BYTES);
        let flushed = w.flush();
        if span <= MAX_DEPTH_RETAINED_FLUSH_SPANS as usize {
            flushed.expect("retained, not a failure");
            assert!(!w.book_flush_due(), "the next frame must not flush again");
        } else {
            assert!(flushed.is_err(), "past the bound the rows are rescued");
            assert_eq!(w.pending(), 0);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A binary v2 batch must spill as ONE framed record: cut at line
/// boundaries as v1 text, a newline byte inside a double would split a
/// row apart on replay.
#[test]
fn test_a_v2_batch_spills_as_one_whole_record_and_reads_back_byte_for_byte() {
    use std::io::Read as _;
    let mut w = DepthWriter::for_test_book(Feed::Dhan);
    let (p, q, o) = book_levels(200);
    for seq in 1..=3 {
        w.append_book_row(&book_row(&p, &q, &o, seq))
            .expect("append");
    }
    // PF-4b (2026-11-06): the drain stages book rows, so the payload is
    // the staged rows written as text, exactly as a spill writes them.
    let payload = w.pending_ilp_bytes();
    assert!(
        payload.len() > 3 * 200 * 8 * 3,
        "the payload must hold the three 200-level rows ({} bytes)",
        payload.len()
    );
    assert!(
        payload.contains(&b'\n'),
        "a v2 payload carries newline bytes"
    );
    let version = spill_version_of(w.buffer.protocol_version());
    assert_eq!(version, crate::depth_spill_frame::ILP_VERSION_2);
    assert_eq!(
        spill_version_of(ProtocolVersion::V1),
        crate::depth_spill_frame::ILP_VERSION_1
    );
    let dir = temp_depth_spill_dir();
    let path = spill_failed_depth_ilp(
        &dir,
        &payload,
        version,
        Feed::Dhan,
        1_699_965_000,
        u64::MAX,
        0,
        None,
    )
    .expect("spill");
    let file = std::fs::File::open(&path).expect("open");
    let len = file.metadata().expect("meta").len();
    let mut scratch = Vec::new();
    let rec = crate::depth_spill_frame::read_record_at(&file, 0, len, &mut scratch).expect("read");
    assert!(
        matches!(
            rec,
            crate::depth_spill_frame::RecordAt::Whole { version, next }
                if version == crate::depth_spill_frame::ILP_VERSION_2 && next == len
        ),
        "expected one whole v2 record ending at {len}, got {rec:?}"
    );
    assert_eq!(scratch, payload, "replayed byte for byte");
    let mut all = Vec::new();
    std::fs::File::open(&path)
        .expect("open")
        .read_to_end(&mut all)
        .expect("read");
    assert_eq!(
        all.len(),
        crate::depth_spill_frame::FRAME_HEADER_BYTES + payload.len()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `new_book` builds a v2 writer whether or not QuestDB answers: the pinned
/// version means the client never calls `/settings` at construction.
#[test]
fn test_new_book_builds_a_v2_book_writer_with_no_questdb() {
    let cfg = QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port: 1,
        pg_port: 1,
        ilp_port: 1,
    };
    let mut w = DepthWriter::new_book(&cfg, Feed::Dhan);
    assert_eq!(w.layout(), DepthLayout::Book);
    assert_eq!(w.buffer.protocol_version(), ProtocolVersion::V2);
    assert!(
        w.sender.is_some(),
        "a pinned v2 conf builds without a server"
    );
    let (p, q, o) = book_levels(5);
    w.append_book_row(&book_row(&p[..5], &q[..5], &o[..5], 21))
        .expect("append");
    assert_eq!(w.pending(), 5);
    assert_eq!(
        DepthWriter::new(&cfg, Feed::Dhan).layout(),
        DepthLayout::Levels
    );
}

// ---- DT-A2 worst-case width and crossing-frame bounds (2026-10-28) ----

/// Rows the app drain cuts a level batch at (`DEPTH_FLUSH_ROW_THRESHOLD`
/// in the app crate; the storage crate cannot import it).
const LEVEL_CUT_ROWS: usize = 10_000;

/// The largest number of Full packets (10 level rows each) in the frame
/// that crosses the 10,000-row cut for which the level pre-size still
/// holds the whole batch at the WIDEST legal row. Derived in
/// `test_level_presize_holds_the_cut_plus_a_crossing_frame_of_widest_rows`
/// as `(PRESIZE / W - 10,000) / 10`; a frame with more packets than this
/// regrows the buffer on the drain (MAX_PACKETS_PER_FRAME is 70,000).
const LEVEL_CROSSING_PACKETS_MAX: usize = 815;

/// The same bound for the book layout: Full packets (2 inline 5-level
/// rows each) in the frame that crosses the 8 MiB cut, from
/// `(PRESIZE - DEPTH_BOOK_FLUSH_BYTES) / (2 * W)`.
const BOOK_CROSSING_PACKETS_MAX: usize = 1_565;

/// Prices tried for the widest text rendering of a level price.
const WIDE_PRICES: [f64; 7] = [
    24_500.25,
    123_456.789_012_345_67,
    99_999_999.999_999_99,
    0.000_123_456_789_012_345_67,
    1.234_567_890_123_456_7e-7,
    f64::MAX,
    f64::MIN_POSITIVE,
];

fn widest_level_row(price: f64) -> DepthRow {
    DepthRow {
        security_id: i64::from(u32::MAX),
        segment: "NSE_CURRENCY",
        depth_kind: DEPTH_KIND_200,
        side: DEPTH_SIDE_BID,
        level: 200,
        price,
        quantity: i64::from(u32::MAX),
        orders: i64::from(u32::MAX),
        capture_seq: i64::MAX,
        ts_nanos: row().ts_nanos,
    }
}

/// Bytes one level row takes in the buffer.
fn level_row_width(r: &DepthRow) -> usize {
    let mut w = DepthWriter::for_test(Feed::Truedata);
    w.append_row(r).expect("append");
    w.pending_bytes()
}

/// The widest legal level row and its width W.
fn widest_level_row_and_width() -> (DepthRow, usize) {
    WIDE_PRICES
        .iter()
        .map(|&p| {
            let r = widest_level_row(p);
            let w = level_row_width(&r);
            (r, w)
        })
        .max_by_key(|(_, w)| *w)
        .expect("prices")
}

#[test]
fn test_level_presize_holds_the_cut_plus_a_crossing_frame_of_widest_rows() {
    let (wide, w) = widest_level_row_and_width();
    assert!(w > level_row_width(&row()), "the wide row is wider");
    let presize = DepthLayout::Levels.row_buffer_presize_bytes();
    let derived = (presize / w - LEVEL_CUT_ROWS) / 10;
    assert_eq!(derived, LEVEL_CROSSING_PACKETS_MAX, "W = {w} B");
    assert!((LEVEL_CUT_ROWS + 10 * LEVEL_CROSSING_PACKETS_MAX) * w <= presize);
    assert!((LEVEL_CUT_ROWS + 10 * (LEVEL_CROSSING_PACKETS_MAX + 1)) * w > presize);

    for p in [1usize, 4, LEVEL_CROSSING_PACKETS_MAX] {
        let mut wr = DepthWriter::for_test(Feed::Truedata);
        let ptr = wr.buffer.as_bytes().as_ptr();
        let cap = wr.buffer.capacity();
        for _ in 0..LEVEL_CUT_ROWS + 10 * p {
            wr.append_row(&wide).expect("append");
        }
        assert_eq!(wr.pending_bytes(), (LEVEL_CUT_ROWS + 10 * p) * w);
        assert_eq!(wr.buffer.capacity(), cap, "P={p}: no regrowth");
        assert_eq!(wr.buffer.as_bytes().as_ptr(), ptr, "P={p}: no reallocation");
    }
    // One packet past the bound regrows: the documented limit.
    let mut wr = DepthWriter::for_test(Feed::Truedata);
    let cap = wr.buffer.capacity();
    for _ in 0..LEVEL_CUT_ROWS + 10 * (LEVEL_CROSSING_PACKETS_MAX + 1) {
        wr.append_row(&wide).expect("append");
    }
    assert!(
        wr.buffer.capacity() > cap,
        "past the bound the buffer regrows"
    );
}

/// One inline book row (5 levels) at the widest legal values.
fn widest_book_row<'a>(p: &'a [f64], q: &'a [f64], o: &'a [f64]) -> DepthBookRow<'a> {
    DepthBookRow {
        security_id: i64::from(u32::MAX),
        segment: "NSE_CURRENCY",
        depth_kind: DEPTH_KIND_200,
        side: DEPTH_SIDE_ASK,
        prices: p,
        quantities: q,
        orders: o,
        capture_seq: i64::MAX,
        ts_nanos: BOOK_TS_NANOS,
    }
}

#[test]
fn test_book_presize_holds_the_cut_plus_a_crossing_frame_of_widest_rows() {
    let p = [f64::MAX; 5];
    let q = [f64::from(u32::MAX); 5];
    let o = [f64::from(u32::MAX); 5];
    let wide = widest_book_row(&p, &q, &o);
    let mut probe = DepthWriter::for_test_book(Feed::Truedata);
    probe.append_book_row(&wide).expect("append");
    let w = probe.pending_bytes();
    let presize = DepthLayout::Book.row_buffer_presize_bytes();
    let derived = (presize - DEPTH_BOOK_FLUSH_BYTES) / (2 * w);
    assert_eq!(derived, BOOK_CROSSING_PACKETS_MAX, "W = {w} B");
    assert!(DEPTH_BOOK_FLUSH_BYTES + 2 * BOOK_CROSSING_PACKETS_MAX * w <= presize);
    assert!(DEPTH_BOOK_FLUSH_BYTES + 2 * (BOOK_CROSSING_PACKETS_MAX + 1) * w > presize);

    for packets in [1usize, 4, BOOK_CROSSING_PACKETS_MAX] {
        let mut wr = DepthWriter::for_test_book(Feed::Truedata);
        // PF-4b (2026-11-06): the drain stages book rows, so the pre-size
        // that must hold the crossing frame is the STAGED batch's.
        let rows_ptr = wr.staged.as_ptr_for_test();
        let values_ptr = wr.staged.values_ptr_for_test();
        let caps = wr.staged.capacities_for_test();
        // Fill to within one row of the cut, not yet due.
        while wr.pending_bytes() + w < DEPTH_BOOK_FLUSH_BYTES {
            wr.append_book_row(&wide).expect("fill");
        }
        assert!(!wr.book_flush_due(), "packets={packets}: not yet due");
        for _ in 0..2 * packets {
            wr.append_book_row(&wide).expect("crossing frame");
        }
        assert!(
            wr.book_flush_due(),
            "packets={packets}: the frame crossed the cut"
        );
        assert_eq!(
            wr.staged.capacities_for_test(),
            caps,
            "packets={packets}: no regrowth"
        );
        assert_eq!(
            wr.staged.as_ptr_for_test(),
            rows_ptr,
            "packets={packets}: rows not reallocated"
        );
        assert_eq!(
            wr.staged.values_ptr_for_test(),
            values_ptr,
            "packets={packets}: values not reallocated"
        );
        assert!(wr.buffer.as_bytes().is_empty(), "the drain wrote no text");
    }
}

/// `install_spare_buffer` at the pre-size boundary, both layouts: a spare
/// of capacity >= the pre-size is installed as is (same pointer, never
/// shrunk); below it the buffer is reserved up to the pre-size.
#[test]
fn test_install_spare_buffer_keeps_or_reserves_at_the_presize_boundary() {
    // PF-4b (2026-11-06): a BOOK writer stages its rows, so its text buffer
    // is no longer recycled; its staged batch is (see the depth_stage
    // oracle tests). The level layout keeps this contract.
    for layout in [DepthLayout::Levels] {
        let pre = layout.row_buffer_presize_bytes();
        for spare_cap in [0, pre - 1, pre, pre + 1, MAX_DEPTH_PRODUCER_BUFFER_BYTES] {
            let writer = match layout {
                DepthLayout::Levels => DepthWriter::for_test(Feed::Dhan),
                DepthLayout::Book => DepthWriter::for_test_book(Feed::Dhan),
            };
            let (mut w, sink, _rx) = writer.split_for_offload();
            let mut spare = Buffer::new(layout.protocol());
            if spare_cap > 0 {
                spare.reserve(spare_cap);
            }
            let got_cap = spare.capacity();
            assert!(got_cap >= spare_cap);
            let spare_ptr = spare.as_bytes().as_ptr();
            sink.spare_return
                .as_ref()
                .expect("split opens the lane")
                .try_send(spare)
                .expect("lane has room");
            match layout {
                DepthLayout::Levels => w.append_row(&row()).expect("append"),
                DepthLayout::Book => {
                    let (p, q, o) = book_levels(5);
                    w.append_book_row(&book_row(&p[..5], &q[..5], &o[..5], 1))
                        .expect("append");
                }
            }
            w.flush().expect("hand off");
            let case = format!("{layout:?} spare {spare_cap}");
            assert!(w.buffer.as_bytes().is_empty(), "{case}");
            assert_eq!(w.buffer.protocol_version(), layout.protocol(), "{case}");
            assert!(w.buffer.capacity() >= pre, "{case}: at least the pre-size");
            if got_cap >= pre {
                assert_eq!(w.buffer.as_bytes().as_ptr(), spare_ptr, "{case}: kept");
                assert_eq!(w.buffer.capacity(), got_cap, "{case}: never shrunk");
            }
            assert!(
                w.buffer.capacity() <= MAX_DEPTH_PRODUCER_BUFFER_BYTES,
                "{case}"
            );
        }
    }
}

/// BUG (DT-A2): a returned spare just under the pre-size is grown with
/// `reserve(presize - len)`, whose amortized growth doubles it (a
/// Levels spare of 4 MiB - 1 becomes 8 MiB - 2), so the installed buffer
/// is about twice the pre-size the doc states. Address space only (no
/// page is committed) and still under the producer bound.
#[test]
fn test_install_spare_buffer_reserves_exactly_the_presize_below_it() {
    // PF-4b: the level layout only (see the test above).
    for layout in [DepthLayout::Levels] {
        let pre = layout.row_buffer_presize_bytes();
        for spare_cap in [0, pre / 2 + 1, pre - 1] {
            let writer = match layout {
                DepthLayout::Levels => DepthWriter::for_test(Feed::Dhan),
                DepthLayout::Book => DepthWriter::for_test_book(Feed::Dhan),
            };
            let (mut w, sink, _rx) = writer.split_for_offload();
            let mut spare = Buffer::new(layout.protocol());
            if spare_cap > 0 {
                spare.reserve(spare_cap);
            }
            sink.spare_return
                .as_ref()
                .expect("split opens the lane")
                .try_send(spare)
                .expect("lane has room");
            match layout {
                DepthLayout::Levels => w.append_row(&row()).expect("append"),
                DepthLayout::Book => {
                    let (p, q, o) = book_levels(5);
                    w.append_book_row(&book_row(&p[..5], &q[..5], &o[..5], 1))
                        .expect("append");
                }
            }
            w.flush().expect("hand off");
            assert_eq!(
                w.buffer.capacity(),
                pre,
                "{layout:?} spare {spare_cap}: reserved to exactly the pre-size"
            );
        }
    }
}

/// PF-4b review round 1: the BOOK twin of the two tests above. A book
/// writer's hand-off installs a STAGED spare from `spare_staged`: one at
/// or above the staged pre-size is installed as is (same allocation,
/// never shrunk), one below it is grown to the pre-size, and an empty
/// lane reserves a fresh pre-sized batch. Its text buffer is never
/// reserved.
#[test]
fn test_book_hand_off_installs_a_staged_spare_at_the_presize_boundary() {
    use crate::depth_stage::{
        DEPTH_STAGED_ROWS_PRESIZE as ROWS, DEPTH_STAGED_VALUES_PRESIZE as VALUES, DepthStagedBatch,
    };
    let (p, q, o) = book_levels(5);
    // (spare rows, spare values, expect the same allocation back)
    let cases: [(Option<(usize, usize)>, bool); 4] = [
        (None, false),
        (Some((ROWS / 2, VALUES / 2)), false),
        (Some((ROWS, VALUES)), true),
        (Some((ROWS * 2, VALUES * 2)), true),
    ];
    for (spare, kept) in cases {
        let (mut w, _sink, _rx) = DepthWriter::for_test_book(Feed::Dhan).split_for_offload();
        let mut spare_ptrs = None;
        if let Some((rows, values)) = spare {
            let batch = DepthStagedBatch::with_capacity_for_test(rows, values);
            spare_ptrs = Some((batch.as_ptr_for_test(), batch.capacities_for_test()));
            w.spare_staged_tx
                .as_ref()
                .expect("split opens the staged lane")
                .try_send(batch)
                .expect("lane has room");
        }
        let handed = w.staged.as_ptr_for_test();
        let fresh_before = w.flush_counters.stage_presize_fresh_count;
        w.append_book_row(&book_row(&p[..5], &q[..5], &o[..5], 1))
            .expect("append");
        w.flush().expect("hand off");
        let case = format!("spare {spare:?}");
        // 2026-11-16: the fresh-reserve count moves only when no spare of
        // the pre-size was waiting.
        assert_eq!(
            w.flush_counters.stage_presize_fresh_count - fresh_before,
            u64::from(!kept),
            "{case}: fresh reserve counted only without a pre-sized spare"
        );
        assert!(w.staged.is_empty(), "{case}");
        assert_ne!(w.staged.as_ptr_for_test(), handed, "{case}: a new batch");
        let (rows, values) = w.staged.capacities_for_test();
        assert!(
            rows >= ROWS && values >= VALUES,
            "{case}: at least the pre-size"
        );
        if let (Some((ptr, caps)), true) = (spare_ptrs, kept) {
            assert_eq!(w.staged.as_ptr_for_test(), ptr, "{case}: kept");
            assert_eq!(w.staged.capacities_for_test(), caps, "{case}: never shrunk");
        }
        assert_eq!(w.buffer.capacity(), 0, "{case}: no text buffer reserved");
    }
}

/// PF-4b review round 1: a book writer's text buffer that a cold path
/// grew and that then rode an offloaded batch is dropped on the writer
/// thread, never parked in the buffer lane a book writer does not read;
/// the staged batch still comes back on its own lane.
#[test]
fn test_book_writer_thread_drops_a_grown_text_buffer_instead_of_parking_it() {
    let dir = spill_tmp("pf4b-book-buffer-lane");
    let (mut w, mut sink, rx) = DepthWriter::for_test_book(Feed::Dhan)
        .with_spill_dir_for_test(dir.clone())
        .split_for_offload();
    // What `materialize_staged` or the unsplit flush leaves behind: an
    // empty text buffer with a large capacity.
    w.buffer.reserve(1 << 20);
    assert!(w.buffer.capacity() >= 1 << 20);
    let (p, q, o) = book_levels(5);
    w.append_book_row(&book_row(&p[..5], &q[..5], &o[..5], 1))
        .expect("append");
    w.flush().expect("hand off");
    let mut batch = rx.try_recv().expect("handed off");
    assert!(
        batch.buffer.capacity() >= 1 << 20,
        "the grown buffer rode the batch"
    );
    let _ = sink.write(&mut batch);
    assert!(
        w.spare_buffers
            .as_ref()
            .expect("split opens the lane")
            .try_recv()
            .is_err(),
        "a book writer's text buffer must never wait in a lane nobody reads"
    );
    assert!(
        w.spare_staged
            .as_ref()
            .expect("split opens the staged lane")
            .try_recv()
            .is_ok(),
        "the staged batch is still recycled"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_clear_pending_in_memory_clears_buffers_without_spilling() {
    let level_dir = spill_tmp("clear-pending-in-memory-level");
    let mut level_writer =
        DepthWriter::for_test(Feed::Dhan).with_spill_dir_for_test(level_dir.clone());
    let ts = 1_793_268_000_000_000_000_i64;
    level_writer
        .append_row(&DepthRow {
            security_id: 13,
            segment: "NSE_EQ",
            depth_kind: DEPTH_KIND_20,
            side: DEPTH_SIDE_BID,
            level: 1,
            price: 100.5,
            quantity: 10,
            orders: 1,
            capture_seq: 42,
            ts_nanos: ts,
        })
        .expect("append level row");
    level_writer.mark_pending_unbacked();
    level_writer.retained_spans = 3;
    assert_eq!(level_writer.pending(), 1);
    assert!(!level_writer.buffer_bytes().is_empty());
    assert_eq!(level_writer.pending_min_seq, 42);
    assert_eq!(level_writer.pending_max_seq, 42);
    assert!(level_writer.pending_unbacked());

    level_writer.clear_pending_in_memory();

    assert_eq!(level_writer.pending(), 0);
    assert!(level_writer.buffer_bytes().is_empty());
    assert_eq!(level_writer.pending_min_seq, 0);
    assert_eq!(level_writer.pending_max_seq, 0);
    assert!(!level_writer.pending_unbacked());
    assert_eq!(level_writer.retained_spans, 0);
    assert_eq!(level_writer.dropped(), 0);
    assert_eq!(level_writer.rescued(), 0);
    assert!(
        !level_dir.exists()
            || std::fs::read_dir(&level_dir)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false),
        "clear_pending_in_memory must never create spill files"
    );

    let book_dir = spill_tmp("clear-pending-in-memory-book");
    let mut book_writer =
        DepthWriter::for_test_book(Feed::Dhan).with_spill_dir_for_test(book_dir.clone());
    let (p, q, o) = book_levels(5);
    book_writer
        .append_book_row(&book_row(&p[..5], &q[..5], &o[..5], 77))
        .expect("append book row");
    book_writer.mark_pending_unbacked();
    assert!(book_writer.pending() > 0);
    assert!(!book_writer.staged.is_empty());

    book_writer.clear_pending_in_memory();

    assert_eq!(book_writer.pending(), 0);
    assert!(book_writer.buffer_bytes().is_empty());
    assert!(book_writer.staged.is_empty());
    assert_eq!(book_writer.pending_min_seq, 0);
    assert_eq!(book_writer.pending_max_seq, 0);
    assert!(!book_writer.pending_unbacked());
    assert_eq!(book_writer.dropped(), 0);
    assert_eq!(book_writer.rescued(), 0);
    assert!(
        !book_dir.exists()
            || std::fs::read_dir(&book_dir)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false),
        "clear_pending_in_memory must never spill book rows"
    );

    let _ = std::fs::remove_dir_all(&level_dir);
    let _ = std::fs::remove_dir_all(&book_dir);
}

#[test]
fn test_questdb_http_200_error_envelope_rejects_error_json_and_allows_data() {
    assert!(questdb_http_200_error_envelope(r#"{"error":"table suspended"}"#).is_some());
    assert!(
        questdb_http_200_error_envelope(
            r#"{"query":"CREATE TABLE x","error":"syntax error","position":0}"#
        )
        .is_some()
    );
    assert!(questdb_http_200_error_envelope(r#"{"error":null,"ddl":"OK"}"#).is_none());
    assert!(questdb_http_200_error_envelope(r#"{"ddl":"OK"}"#).is_none());
    assert!(
        questdb_http_200_error_envelope(r#"{"columns":[{"name":"count"}],"dataset":[[42]]}"#)
            .is_none()
    );
    assert!(questdb_http_200_error_envelope("not json").is_none());
    assert!(questdb_http_200_error_envelope("").is_none());
}

#[test]
fn test_wave45_depth_spill_nofollow_nonblock_sync_preserves_prior_frames_and_held_cache() {
    fn fail_sync(_: &std::fs::File) -> std::io::Result<()> {
        Err(std::io::Error::other("injected depth sync failure"))
    }

    let dir = spill_tmp("w45-depth-harden");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let now = 1_796_900_000i64;
    let hour = now / 3_600;
    let target = dir.join(format!(
        "depth-dhan-{hour}.{}",
        crate::depth_spill_frame::DEPTH_FRAMED_SPILL_EXTENSION
    ));

    // 1. Sync failure on newly created depth spill returns Err, does NOT unlink
    //    the shared hourly file (concurrent writers may share it outside
    //    FRAMED_APPEND_LOCK), and does NOT falsely increment DEPTH_DRAIN_SPILL_HELD.
    let err = spill_failed_depth_ilp(
        &dir,
        b"market_depth,feed=dhan a=1i 1\n",
        1,
        Feed::Dhan,
        now,
        1024 * 1024,
        0,
        Some(fail_sync),
    )
    .expect_err("sync failure must fail depth spill");
    assert_eq!(err.kind(), std::io::ErrorKind::Other);
    assert!(
        !DEPTH_DRAIN_SPILL_HELD
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .contains_key(&dir),
        "sync failure must invalidate DEPTH_DRAIN_SPILL_HELD rather than falsely incrementing it"
    );
    let _ = std::fs::remove_file(&target);

    // 2. Prior committed frame survives a failed subsequent append/sync intact
    //    (NEVER truncated or unlinked!), and DEPTH_DRAIN_SPILL_HELD is not
    //    falsely incremented on the failed sync.
    let committed_path = spill_failed_depth_ilp(
        &dir,
        b"market_depth,feed=dhan committed=1i 1\n",
        1,
        Feed::Dhan,
        now,
        1024 * 1024,
        0,
        crate::tick_persistence::SPILL_SYNC_OFF_DRAIN,
    )
    .expect("first committed depth spill must succeed");
    assert_eq!(committed_path, target);
    let committed_bytes = std::fs::read(&target).expect("read committed frame");
    assert!(!committed_bytes.is_empty());
    let held_before =
        DEPTH_DRAIN_SPILL_HELD.held(&dir, std::time::Instant::now(), depth_spill_dir_bytes);
    assert_eq!(held_before, committed_bytes.len() as u64);

    let err2 = spill_failed_depth_ilp(
        &dir,
        b"market_depth,feed=dhan b=2i 2\n",
        1,
        Feed::Dhan,
        now,
        1024 * 1024,
        0,
        Some(fail_sync),
    )
    .expect_err("sync failure on existing depth spill");
    assert_eq!(err2.kind(), std::io::ErrorKind::Other);
    let after_bytes = std::fs::read(&target).expect("prior committed file must survive");
    assert!(
        after_bytes.starts_with(&committed_bytes),
        "committed prior frame must survive a failed subsequent sync without truncation"
    );
    assert!(
        !DEPTH_DRAIN_SPILL_HELD
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .contains_key(&dir),
        "failed sync must not leave a falsely incremented DEPTH_DRAIN_SPILL_HELD cache entry"
    );
    let _ = std::fs::remove_file(&target);

    #[cfg(unix)]
    {
        // 3. Symlink at depth spill path is refused via O_NOFOLLOW.
        let victim = dir.join("victim.dspl");
        std::fs::write(&victim, b"safe").expect("seed victim");
        std::os::unix::fs::symlink(&victim, &target).expect("symlink");
        assert!(
            spill_failed_depth_ilp(
                &dir,
                b"market_depth,feed=dhan c=3i 3\n",
                1,
                Feed::Dhan,
                now,
                1024 * 1024,
                0,
                crate::tick_persistence::SPILL_SYNC_OFF_DRAIN,
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&victim).expect("victim intact"), b"safe");
        let _ = std::fs::remove_file(&target);

        // 4. FIFO at depth spill path fails non-blockingly without hanging.
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &target,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .expect("create fifo");
        assert!(
            spill_failed_depth_ilp(
                &dir,
                b"market_depth,feed=dhan d=4i 4\n",
                1,
                Feed::Dhan,
                now,
                1024 * 1024,
                0,
                crate::tick_persistence::SPILL_SYNC_OFF_DRAIN,
            )
            .is_err()
        );
    }

    invalidate_depth_spill_held_cache(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}
