//! Wave 44 Lane 1 (`W44-1`) hot-path O(1) & concurrency hardening regression
//! and stress tests:
//! - F1: direct bounded `OffloadQueue` zero-blind-window shutdown + clean close/drop wake
//! - F2: `DepthFirstPacketTracker` bounded-CAS non-underflow + zero-alloc atomic latency buckets
//! - F3: single-snapshot tear-free `DepthSubscriptionView` + `publish_both_at` + `ahash`
//! - F4: `PlacementTracker` linearizable hour-boundary classification
//! - F5: `frame_ring_poll_only` + 4 app poll-only rings skipping `SeqCst` fence
//! - F6: load-before-`fetch_max` in `DailyLagHistogram` and `record_ring_dwell`

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
use tickvault_app::depth_first_packet::{
    DepthFirstPacketTracker, FIRST_PACKET_BUCKET_SLOTS, MAX_PENDING,
    pre_register_first_packet_counters,
};
use tickvault_app::depth_subscription_view::{
    DepthFrameClass, DepthSubscriptionView, GHOST_GRACE_SECS,
};
use tickvault_app::dhan_feed_stack::live_fill_tap::live_fill_tap_ring;
use tickvault_app::dhan_feed_stack::shutdown_residue::{
    BatchResidue, OffloadQueue, OffloadResidueHandle,
};
use tickvault_app::dhan_feed_stack::{record_ring_dwell, take_ring_dwell_max_ms};
use tickvault_app::option_chain::tap::ChainTap;
use tickvault_app::trade_diary::bars::BarTap;
use tickvault_common::feed::Feed;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::parser::depth::DepthFeedKind;
use tickvault_core::pipeline::feed_lag_monitor::{
    day_lag_summary, record_day_lag_ms, reset_day_lag_histogram,
};
use tickvault_core::websocket::frame_ring::{
    FrameRingTrySendError, frame_ring, frame_ring_poll_only,
};
use tickvault_core::websocket::frame_ring_wake::WakeGate;
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;
use tickvault_core::websocket::silent_swap::{SilentSwapRegister, SilentSwapWatch};
use tickvault_storage::tick_ts_placement::{Placement, TICKS_PARTITION_NANOS, classify, note_row};

fn measure_pair(b: &(u64, bool)) -> (u64, bool) {
    *b
}

/// F1: direct bounded `OffloadQueue` eliminates the shutdown blind window,
/// mutex-held recv fallback, and detached relay threads.
#[test]
fn test_wave44_offload_queue_direct_bounded_zero_blind_window() {
    // 1. Stalled-worker stress loop: across 200 rounds, worker parks idle on
    //    `not_empty.wait()`, takes batch 1, stalls behind a gate while 3 more
    //    batches are queued and sender closes, and `abandoned_residue()` must
    //    account for 100% of batches/rows/unbacked_rows in ONE atomic lock.
    for round in 0..200_u64 {
        let (tx, queue) = OffloadQueue::<(u64, bool)>::bounded(4, measure_pair);
        let handle: OffloadResidueHandle<(u64, bool)> = queue.residue_handle();
        let took_first = Arc::new(AtomicBool::new(false));
        let took_first_w = Arc::clone(&took_first);
        let release = Arc::new(AtomicBool::new(false));
        let release_w = Arc::clone(&release);

        let worker = std::thread::spawn(move || {
            let first = queue.next().expect("batch 1");
            assert_eq!(first, (10 + round, true));
            took_first_w.store(true, Ordering::Release);
            while !release_w.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            queue.finished();
        });

        // Probe idle worker: `abandoned_residue()` must never starve into None.
        let idle = handle
            .abandoned_residue()
            .expect("idle worker in not_empty.wait() releases mutex");
        assert_eq!(idle, BatchResidue::default());

        tx.send((10 + round, true)).expect("send 1");
        while !took_first.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        tx.try_send((20, false)).expect("send 2");
        tx.try_send((5, true)).expect("send 3");
        tx.try_send((7, true)).expect("send 4");
        drop(tx);

        let residue = handle
            .abandoned_residue()
            .expect("single-lock residue drain");
        assert_eq!(
            residue,
            BatchResidue {
                batches: 4,
                rows: 42 + round,
                unbacked_rows: 22 + round,
            },
            "round {round} missed a batch or row in abandoned_residue"
        );

        release.store(true, Ordering::Release);
        worker.join().expect("worker exits cleanly");
    }

    // 2. Clean drop/close wakes BOTH `not_empty` (parked workers) and
    //    `not_full` (blocked producers) promptly with zero deadlock.
    let (tx, queue) = OffloadQueue::<(u64, bool)>::bounded(1, measure_pair);
    tx.try_send((1, false)).expect("fill cap=1");
    assert!(matches!(
        tx.try_send((2, false)),
        Err(std::sync::mpsc::TrySendError::Full((2, false)))
    ));
    let start = Instant::now();
    let blocked_producer = std::thread::spawn(move || tx.send((2, true)));
    std::thread::sleep(Duration::from_millis(10));
    drop(queue);
    assert!(
        blocked_producer.join().expect("producer join").is_err(),
        "dropping sole receiver must wake producer parked on not_full"
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "not_full close wakeup must not hang"
    );

    let (tx2, queue2) = OffloadQueue::<(u64, bool)>::bounded(2, measure_pair);
    let handle2 = queue2.residue_handle();
    let parked_worker = std::thread::spawn(move || queue2.next());
    std::thread::sleep(Duration::from_millis(10));
    drop(tx2);
    assert_eq!(
        parked_worker.join().expect("worker join"),
        None,
        "dropping last sender must wake worker parked on not_empty"
    );
    assert_eq!(
        handle2.abandoned_residue().expect("closed empty residue"),
        BatchResidue::default()
    );
}

/// F2: `DepthFirstPacketTracker` bounded-CAS reservation prevents `pending_count`
/// underflow (`0 -> usize::MAX`) under concurrent subscribe/observe/forget/sweep,
/// and `observe_at` records into fixed atomic buckets without touching the
/// Prometheus histogram `AtomicBucket` on the hot path.
#[test]
fn test_wave44_depth_first_packet_no_underflow_and_zero_alloc_bucket() {
    const T0: i64 = 1_750_000_000 * 1_000_000_000;
    const MILLI: i64 = 1_000_000;

    // 1. Concurrent stress: 8 threads hammering subscribe/observe/forget/sweep
    //    over overlapping keys past MAX_PENDING. Any `0 -> usize::MAX` underflow
    //    would latch `pending_count >= MAX_PENDING` and break all later subscribes.
    let tracker = Arc::new(DepthFirstPacketTracker::new());
    let start_gate = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for tid in 0..8_u64 {
        let t = Arc::clone(&tracker);
        let gate = Arc::clone(&start_gate);
        handles.push(std::thread::spawn(move || {
            gate.wait();
            for step in 0..1_500_u64 {
                let id = (tid * 37 + step) % (MAX_PENDING as u64 + 128);
                let pool = if step % 2 == 0 {
                    DepthFeedKind::Twenty
                } else {
                    DepthFeedKind::TwoHundred
                };
                let ts = T0 + (step as i64) * MILLI;
                match (tid + step) % 4 {
                    0 | 1 => {
                        let _ = t.record_subscribe_at(id, ExchangeSegment::NseFno, pool, ts, false);
                        assert!(
                            t.pending_len() <= MAX_PENDING,
                            "pending_len must never exceed MAX_PENDING"
                        );
                    }
                    2 => {
                        let _ = t.observe_at(
                            id,
                            ExchangeSegment::NseFno.binary_code(),
                            pool,
                            ts + 5 * MILLI,
                        );
                    }
                    _ => {
                        let _ = t.forget(id, ExchangeSegment::NseFno, pool);
                    }
                }
                if step % 250 == 0 {
                    let _ = t.sweep_expired_at(ts + 200 * 1_000_000_000);
                }
            }
        }));
    }
    for h in handles {
        h.join().expect("stress worker");
    }
    // Sweep everything remaining and confirm tracker accepts fresh subscribes.
    let _ = tracker.sweep_expired_at(T0 + 10_000 * 1_000_000_000);
    assert_eq!(tracker.pending_len(), 0);
    assert!(
        tracker.record_subscribe_at(
            999_999,
            ExchangeSegment::NseFno,
            DepthFeedKind::Twenty,
            T0,
            false,
        ),
        "pending_count must never underflow to usize::MAX and refuse fresh subscribes"
    );
    assert_eq!(
        tracker.observe_at(
            999_999,
            ExchangeSegment::NseFno.binary_code(),
            DepthFeedKind::Twenty,
            T0 + 12 * MILLI,
        ),
        Some(12 * MILLI)
    );

    // 2. Zero-alloc bucket proof with `PrometheusBuilder` recorder installed:
    //    500 resolutions (> 7x the 64-slot AtomicBucket block size) fold into
    //    fixed atomic buckets without touching the histogram recorder on
    //    `observe_at`, then flush cleanly on `sweep_expired_at`.
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let bucket_tracker = DepthFirstPacketTracker::new();
    metrics::with_local_recorder(&recorder, || {
        pre_register_first_packet_counters();
        for i in 0..500_u64 {
            assert!(bucket_tracker.record_subscribe_at(
                i,
                ExchangeSegment::NseFno,
                DepthFeedKind::Twenty,
                T0,
                false,
            ));
            let latency_ms = ((i % 20) + 1) as i64;
            assert_eq!(
                bucket_tracker.observe_at(
                    i,
                    ExchangeSegment::NseFno.binary_code(),
                    DepthFeedKind::Twenty,
                    T0 + latency_ms * MILLI,
                ),
                Some(latency_ms * MILLI)
            );
        }

        // Before cold flush: `observe_at` must NEVER have recorded into a
        // Prometheus histogram (zero AtomicBucket allocations on hot path).
        let before_flush = handle.render();
        assert!(
            !before_flush.contains("tv_depth_first_packet_latency_ms"),
            "hot observe_at must not touch Prometheus histogram AtomicBucket: {before_flush}"
        );
        let snap = bucket_tracker.latency_snapshot();
        assert_eq!(snap.count, 500);
        assert_eq!(snap.max_nanos, 20 * MILLI as u64);
        assert_eq!(snap.buckets[FIRST_PACKET_BUCKET_SLOTS - 1], 500);

        // Cold per-minute `sweep_expired_at` flushes the atomic buckets even
        // when `pending_count == 0`.
        assert_eq!(bucket_tracker.sweep_expired_at(T0 + 60 * 1_000_000_000), 0);
        let after_flush = handle.render();
        assert!(
            after_flush.contains("tv_depth_first_packet_latency_ms_count 500"),
            "expected flushed count == 500: {after_flush}"
        );
        assert!(
            after_flush.contains("tv_depth_first_packet_latency_ms_bucket{le=\"+Inf\"} 500"),
            "expected flushed +Inf == 500: {after_flush}"
        );
        assert!(
            after_flush.contains("tv_depth_first_packet_arrived_total 500"),
            "expected arrived twin == 500: {after_flush}"
        );
    });
}

/// F3: single-snapshot `DepthSubscriptionView` (`ArcSwap<DepthViewSnapshot>` +
/// `ahash` + `publish_both_at`) is strictly tear-free under concurrent publishes
/// and high-rate hot-path `classify_raw` / `published_counts` readers.
#[test]
fn test_wave44_depth_subscription_view_single_snapshot_tear_free() {
    const T0: i64 = 1_800_000_000;
    let fno = ExchangeSegment::NseFno;
    let fno_code = fno.binary_code();

    let view = Arc::new(DepthSubscriptionView::new());
    // Seed initial state A: (depth20 = 20 keys, depth200 = 5 keys).
    let set_a_20: Vec<(u64, ExchangeSegment)> = (1..=20).map(|id| (id, fno)).collect();
    let set_a_200: Vec<(u64, ExchangeSegment)> = (101..=105).map(|id| (id, fno)).collect();
    let set_b_20: Vec<(u64, ExchangeSegment)> = (1_001..=1_010).map(|id| (id, fno)).collect();
    let set_b_200: Vec<(u64, ExchangeSegment)> = (2_001..=2_002).map(|id| (id, fno)).collect();
    view.publish_both_at(set_a_20.clone(), set_a_200.clone(), T0);

    let done = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let v = Arc::clone(&view);
        let d = Arc::clone(&done);
        let r = Arc::clone(&reads);
        readers.push(std::thread::spawn(move || {
            while !d.load(Ordering::Acquire) {
                // Tear-free check: `published_counts()` reads ONE snapshot, so
                // it can ONLY observe State A `(20, 5)` or State B `(10, 2)`,
                // never a torn cross-pool pair `(20, 2)` or `(10, 5)`.
                let counts = v.published_counts();
                assert!(
                    counts == (20, 5) || counts == (10, 2),
                    "observed torn cross-pool snapshot counts: {counts:?}"
                );
                // Key 1 is always either Held (State A) or RecentlyDropped
                // (State B within grace), never Ghost or Unknown.
                let class = v.classify_raw(1, fno_code, T0 + 5);
                assert!(
                    matches!(
                        class,
                        DepthFrameClass::Held | DepthFrameClass::RecentlyDropped
                    ),
                    "unexpected class for key 1 under atomic swaps: {class:?}"
                );
                // Never-held key is ALWAYS Unknown.
                assert_eq!(
                    v.classify_raw(9_999_999, fno_code, T0 + 5),
                    DepthFrameClass::Unknown
                );
                r.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    for iter in 0..600_i64 {
        if iter % 2 == 0 {
            view.publish_both_at(set_b_20.clone(), set_b_200.clone(), T0 + 1);
        } else {
            view.publish_both_at(set_a_20.clone(), set_a_200.clone(), T0 + 2);
        }
    }
    done.store(true, Ordering::Release);
    for h in readers {
        h.join().expect("reader thread");
    }
    assert!(reads.load(Ordering::Relaxed) > 0);

    // Concurrent single-pool publishers serialize on `publish_lock` without
    // losing drops from either pool.
    let view2 = Arc::new(DepthSubscriptionView::new());
    view2.publish_both_at([(10, fno)], [(20, fno)], T0);
    let gate = Arc::new(Barrier::new(2));
    let v20 = Arc::clone(&view2);
    let g20 = Arc::clone(&gate);
    let t20 = std::thread::spawn(move || {
        g20.wait();
        v20.publish_depth20_at(std::iter::empty(), T0 + 60);
    });
    let v200 = Arc::clone(&view2);
    let g200 = Arc::clone(&gate);
    let t200 = std::thread::spawn(move || {
        g200.wait();
        v200.publish_depth200_at(std::iter::empty(), T0 + 60);
    });
    t20.join().expect("t20");
    t200.join().expect("t200");
    assert_eq!(view2.dropped_count(), 2, "neither pool's drop may be lost");
    assert_eq!(
        view2.classify_raw(10, fno_code, T0 + 60 + GHOST_GRACE_SECS),
        DepthFrameClass::Ghost
    );
    assert_eq!(
        view2.classify_raw(20, fno_code, T0 + 60 + GHOST_GRACE_SECS),
        DepthFrameClass::Ghost
    );
}

/// F5: `frame_ring_poll_only` and all app poll-only rings skip `fence(SeqCst)`
/// and `Notify` wakes while delivering every item across concurrent producers.
#[test]
fn test_wave44_poll_only_ring_skips_seqcst_fence_and_loom() {
    // 1. Direct `WakeGate::new_poll_only` skips wake completely.
    let gate = WakeGate::new_poll_only();
    assert!(gate.is_poll_only());
    assert!(gate.is_busy_polling());
    gate.after_push(|| panic!("poll-only WakeGate must never call wake()"));

    // 2. Wake-capable vs poll-only ring constructors.
    let (_wtx, wrx) = frame_ring::<u32>(8);
    assert!(!wrx.is_poll_only());
    assert!(!wrx.is_busy_polling());

    // 3. All app poll-only ring factories construct poll-only receivers.
    let chain_tap = ChainTap::new();
    let chain_rx = chain_tap.arm(16).expect("arm option chain tap");
    assert!(chain_rx.is_poll_only());
    assert!(chain_rx.is_busy_polling());

    let (_lf_tx, lf_rx) = live_fill_tap_ring(16);
    assert!(lf_rx.is_poll_only());
    assert!(lf_rx.is_busy_polling());

    let (_bar_tap, bar_rx) = BarTap::new(4, 2);
    assert!(bar_rx.is_poll_only());
    assert!(bar_rx.is_busy_polling());

    // 4. Multi-producer concurrent delivery over `frame_ring_poll_only`.
    const PRODUCERS: u64 = 4;
    const PER_PRODUCER: u64 = 5_000;
    let (tx, mut rx) = frame_ring_poll_only::<u64>(128);
    assert!(rx.is_poll_only());
    let mut producers = Vec::new();
    for p in 0..PRODUCERS {
        let tx = tx.clone();
        producers.push(std::thread::spawn(move || {
            let mut sent = 0_u64;
            while sent < PER_PRODUCER {
                match tx.try_send(p * PER_PRODUCER + sent) {
                    Ok(()) => sent += 1,
                    Err(FrameRingTrySendError::Full(_)) => std::thread::yield_now(),
                    Err(FrameRingTrySendError::Closed(_)) => panic!("receiver alive"),
                }
            }
        }));
    }
    drop(tx);
    let mut count = 0_u64;
    let mut sum = 0_u64;
    let expected_total = PRODUCERS * PER_PRODUCER;
    while count < expected_total {
        if let Some(v) = rx.try_recv() {
            sum = sum.wrapping_add(v);
            count += 1;
        } else {
            std::thread::yield_now();
        }
    }
    for h in producers {
        h.join().expect("producer");
    }
    assert_eq!(rx.try_recv(), None);
    assert_eq!(sum, expected_total * (expected_total - 1) / 2);
}

/// F4 & F6: `PlacementTracker` hour-boundary linearizability plus
/// load-before-`fetch_max` in `DailyLagHistogram` and `record_ring_dwell`.
#[test]
fn test_wave44_placement_tracker_hour_boundary_linearizable() {
    // 1. Multi-thread `note_row` across rapid hour boundaries above any real
    //    timestamp, checking monotonic consistency with `classify`.
    let base = (i64::MAX / 4).div_euclid(TICKS_PARTITION_NANOS) * TICKS_PARTITION_NANOS;
    let in_order = Arc::new(AtomicU64::new(0));
    let older = Arc::new(AtomicU64::new(0));
    let mut threads = Vec::new();
    for tid in 0..4_i64 {
        let io = Arc::clone(&in_order);
        let ol = Arc::clone(&older);
        threads.push(std::thread::spawn(move || {
            for hour in 0..6_i64 {
                let ts_new = base + hour * TICKS_PARTITION_NANOS + (tid + 1) * 1_000_000_000;
                if note_row(ts_new) == Placement::InOrder {
                    io.fetch_add(1, Ordering::Relaxed);
                }
                // Strictly older hour partition relative to `ts_new` (and any higher ts).
                let ts_old = base - TICKS_PARTITION_NANOS - tid;
                assert_eq!(
                    note_row(ts_old),
                    Placement::OlderPartition,
                    "timestamp before base hour must always be OlderPartition"
                );
                ol.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    for h in threads {
        h.join().expect("placement worker");
    }
    assert!(in_order.load(Ordering::Relaxed) >= 6);
    assert_eq!(older.load(Ordering::Relaxed), 24);
    assert_eq!(
        classify(
            base + 5 * TICKS_PARTITION_NANOS,
            base + 5 * TICKS_PARTITION_NANOS + 1
        ),
        Placement::LateSameHour
    );

    // 2. F6 `record_ring_dwell` load-before-`fetch_max` keeps true peak and resets.
    let _ = take_ring_dwell_max_ms();
    record_ring_dwell(2_500_000);
    record_ring_dwell(1_000_000); // lower -> skips RMW
    record_ring_dwell(7_250_000); // higher -> updates peak
    record_ring_dwell(5_000_000); // lower -> skips RMW
    let peak_ms = take_ring_dwell_max_ms();
    assert!(
        (peak_ms - 7.25).abs() < 1e-6,
        "expected 7.25 ms, got {peak_ms}"
    );
    assert_eq!(take_ring_dwell_max_ms(), 0.0, "reset on take");

    // 3. F6 `DailyLagHistogram` load-before-`fetch_max` keeps true max.
    reset_day_lag_histogram(Feed::Dhan);
    for i in 0..60_u64 {
        record_day_lag_ms(Feed::Dhan, 200);
        record_day_lag_ms(Feed::Dhan, 50 + i);
    }
    record_day_lag_ms(Feed::Dhan, 1_234);
    record_day_lag_ms(Feed::Dhan, 400);
    let summary = day_lag_summary(Feed::Dhan).expect("day lag summary");
    assert_eq!(summary.max_ms, 1_234);
    assert_eq!(summary.samples, 122);
    reset_day_lag_histogram(Feed::Dhan);
}

/// Fix-1 regression (HIGH-1, HIGH-2, HIGH-3):
/// - Dropping the sole consuming `OffloadQueue` while `OffloadResidueHandle`
///   clones remain alive MUST wake blocked `send()` producers with `SendError`
///   and reject `try_send()` with `Disconnected`, while preserving residue
///   readability on the monitoring handle.
/// - On `OffloadQueue::new(mpsc::Receiver)`, while the worker is parked inside
///   `rx.recv()` (`rx_checked_out == true`), `abandoned_residue()` MUST return
///   `None` (unknown `(-1, -1, -1)`) instead of a false `(0, 0, 0)` all-clear.
/// - Calling `close()` BEFORE `next()` on an `mpsc`-backed `OffloadQueue` MUST
///   drain already-queued batches and then return `None` promptly without
///   blocking in `rx.recv()`, restoring `rx` and clearing `rx_checked_out`.
#[test]
fn test_wave44_fix1_offload_queue_worker_drop_rx_checked_out_and_close_before_next() {
    // 1. HIGH-1: worker drop wakes blocked `send()` even while residue handles live.
    let (tx, queue) = OffloadQueue::<(u64, bool)>::bounded(1, measure_pair);
    let mon = queue.residue_handle();
    let mon_clone = mon.clone();
    tx.try_send((17, true)).expect("fill cap=1");
    let tx_blocked = tx.clone();
    let started = Instant::now();
    let producer = std::thread::spawn(move || tx_blocked.send((99, true)));
    std::thread::sleep(Duration::from_millis(15));
    // Simulate worker thread exiting / panicking and dropping the sole consumer.
    drop(queue);
    assert_eq!(
        producer.join().expect("producer join"),
        Err(std::sync::mpsc::SendError((99, true))),
        "dropping sole OffloadQueue must wake blocked send() even with OffloadResidueHandle alive"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "blocked producer must wake promptly on sole consumer drop"
    );
    assert_eq!(
        tx.try_send((5, false)),
        Err(std::sync::mpsc::TrySendError::Disconnected((5, false))),
        "subsequent try_send must see Disconnected"
    );
    assert_eq!(
        mon_clone
            .abandoned_residue()
            .expect("residue remains readable after worker drop"),
        BatchResidue {
            batches: 1,
            rows: 17,
            unbacked_rows: 17,
        }
    );
    assert_eq!(
        mon.abandoned_residue().expect("drained"),
        BatchResidue::default()
    );

    // 2. HIGH-2: `rx_checked_out == true` returns `None`, never a false `(0, 0, 0)`.
    let (mpsc_tx, mpsc_rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(4);
    let mpsc_queue = OffloadQueue::new(mpsc_rx, measure_pair);
    let mpsc_mon = mpsc_queue.residue_handle();
    let (got_tx, got_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let worker = std::thread::spawn(move || {
        let first = mpsc_queue.next().expect("batch 1");
        assert_eq!(first, (13, true));
        let _ = got_tx.send(());
        let _ = done_rx.recv();
        mpsc_queue.finished();
    });
    std::thread::sleep(Duration::from_millis(15));
    assert_eq!(
        mpsc_mon.abandoned_residue(),
        None,
        "while mpsc rx is checked out in rx.recv(), abandoned_residue() must return None (unknown)"
    );
    mpsc_tx.send((13, true)).expect("send batch 1");
    got_rx.recv().expect("worker took batch 1 and restored rx");
    mpsc_tx.send((7, false)).expect("send batch 2");
    assert_eq!(
        mpsc_mon
            .abandoned_residue()
            .expect("rx restored -> full residue readable"),
        BatchResidue {
            batches: 2,
            rows: 20,
            unbacked_rows: 13,
        }
    );
    let _ = done_tx.send(());
    worker.join().expect("worker exit");
    drop(mpsc_tx);

    // 3. HIGH-3: `close()` before `next()` on mpsc queue does not hang in `rx.recv()`.
    let (close_tx, close_rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(4);
    let close_queue = OffloadQueue::new(close_rx, measure_pair);
    let close_mon = close_queue.residue_handle();
    close_tx.send((4, true)).expect("pre-queued item");
    close_mon.close();
    let close_start = Instant::now();
    // Already-queued item is drained first, then `Empty && guard.closed`
    // restores `guard.rx`, clears `rx_checked_out`, and returns `None` immediately
    // even while `close_tx` is still open.
    assert_eq!(close_queue.next(), Some((4, true)));
    close_queue.finished();
    assert_eq!(close_queue.next(), None);
    assert!(
        close_start.elapsed() < Duration::from_secs(1),
        "close() before next() on mpsc OffloadQueue must not block in rx.recv()"
    );
    assert_eq!(
        close_mon
            .abandoned_residue()
            .expect("rx restored and rx_checked_out cleared after Empty && closed"),
        BatchResidue::default()
    );
    drop(close_tx);
}

/// Fix-1 regression (HIGH-4): `depth_first_packet` and `silent_swap` share the
/// exact same fixed-bucket counter families (`tv_depth_first_packet_latency_ms_{bucket,count,sum}`)
/// with ZERO Prometheus `# TYPE` collision (`counter` vs `histogram`/`summary`)
/// under both default and production-bucketed `PrometheusBuilder` recorders.
#[test]
fn test_wave44_fix1_depth_first_packet_and_silent_swap_zero_prometheus_type_collision() {
    use std::collections::HashMap;

    const T0: i64 = 1_760_000_000 * 1_000_000_000;
    const MILLI: i64 = 1_000_000;
    const MS_BUCKETS: &[f64] = &[
        1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1_000.0, 2_500.0, 5_000.0, 10_000.0,
        30_000.0, 60_000.0,
    ];

    for with_ms_matcher in [false, true] {
        let mut builder = PrometheusBuilder::new();
        if with_ms_matcher {
            builder = builder
                .set_buckets_for_metric(Matcher::Suffix("_ms".to_string()), MS_BUCKETS)
                .expect("valid _ms bucket matcher");
        }
        let recorder = builder.build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            // 1. Emit via `depth_first_packet` (unlabelled counter families).
            let tracker = DepthFirstPacketTracker::new();
            assert!(tracker.record_subscribe_at(
                501,
                ExchangeSegment::NseFno,
                DepthFeedKind::Twenty,
                T0,
                false,
            ));
            assert_eq!(
                tracker.observe_at(
                    501,
                    ExchangeSegment::NseFno.binary_code(),
                    DepthFeedKind::Twenty,
                    T0 + 18 * MILLI,
                ),
                Some(18 * MILLI)
            );
            tracker.publish_latency_metrics();

            // 2. Emit via `silent_swap` (`basis="depth200_socket"` counter families).
            let reg = SilentSwapRegister::new();
            let mut watch = SilentSwapWatch::new_in(&reg, 4);
            let now = Instant::now();
            watch.arm_in(
                &reg,
                SubscribeInstrument {
                    security_id: 77_001,
                    segment: ExchangeSegment::NseFno,
                },
                now,
                T0,
                Duration::from_secs(90),
            );
            assert_eq!(
                reg.note_packet(
                    4,
                    77_001,
                    ExchangeSegment::NseFno.binary_code(),
                    T0 + 42 * MILLI,
                ),
                Some(42 * MILLI)
            );
            assert_eq!(watch.poll_in(&reg, now + Duration::from_secs(1)), None);
        });

        let rendered = handle.render();

        // Parse every `# TYPE <name> <kind>` header and prove zero duplicates
        // or conflicting types (especially no `histogram` or `summary` on
        // `tv_depth_first_packet_latency_ms`).
        let mut type_headers: HashMap<&str, &str> = HashMap::new();
        for line in rendered.lines() {
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                let mut parts = rest.split_whitespace();
                let name = parts.next().expect("metric name in # TYPE");
                let kind = parts.next().expect("metric kind in # TYPE");
                let prev = type_headers.insert(name, kind);
                assert_eq!(
                    prev, None,
                    "duplicate/conflicting # TYPE header for {name} (with_ms_matcher={with_ms_matcher}):\n{rendered}"
                );
            }
        }

        assert!(
            !type_headers.contains_key("tv_depth_first_packet_latency_ms"),
            "bare tv_depth_first_packet_latency_ms histogram/summary must not exist:\n{rendered}"
        );
        assert_eq!(
            type_headers.get("tv_depth_first_packet_latency_ms_bucket"),
            Some(&"counter"),
            "bucket series must be counter:\n{rendered}"
        );
        assert_eq!(
            type_headers.get("tv_depth_first_packet_latency_ms_count"),
            Some(&"counter"),
            "count series must be counter:\n{rendered}"
        );
        assert_eq!(
            type_headers.get("tv_depth_first_packet_latency_ms_sum"),
            Some(&"counter"),
            "sum series must be counter:\n{rendered}"
        );

        // Both producers' series are present in the same scrape.
        assert!(
            rendered.contains("tv_depth_first_packet_latency_ms_bucket{le=\"25\"} 1"),
            "expected depth_first_packet bucket series:\n{rendered}"
        );
        assert!(
            rendered.contains("tv_depth_first_packet_latency_ms_count 1"),
            "expected depth_first_packet count series:\n{rendered}"
        );
        assert!(
            rendered.contains(
                "tv_depth_first_packet_latency_ms_bucket{basis=\"depth200_socket\",le=\"50\"} "
            ),
            "expected silent_swap bucket series:\n{rendered}"
        );
        assert!(
            rendered.contains("tv_depth_first_packet_latency_ms_count{basis=\"depth200_socket\"} "),
            "expected silent_swap count series:\n{rendered}"
        );
        assert!(
            rendered.contains("tv_depth_first_packet_latency_ms_sum{basis=\"depth200_socket\"} "),
            "expected silent_swap sum series:\n{rendered}"
        );
    }
}
