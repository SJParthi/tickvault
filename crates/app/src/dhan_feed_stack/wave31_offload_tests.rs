#![cfg(test)]

use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

static RING_DWELL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_ring_dwell() -> std::sync::MutexGuard<'static, ()> {
    RING_DWELL_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn sample_ticker_bytes(security_id: u32, segment_code: u8, ltt_secs: u32) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0] = 2;
    p[1] = 16;
    p[3] = segment_code;
    p[4..8].copy_from_slice(&security_id.to_le_bytes());
    p[8..12].copy_from_slice(&23_146.45_f32.to_le_bytes());
    p[12..16].copy_from_slice(&ltt_secs.to_le_bytes());
    p
}

fn sample_tick() -> tickvault_common::tick_types::ParsedTick {
    let p = sample_ticker_bytes(13, 0, 1_779_355_000);
    let parsed = dispatch_frame(&p, 1_779_355_000_000_000_000).expect("ticker parses");
    let ParsedFrame::Tick(tick) = parsed else {
        panic!("response code 2 must dispatch to a Tick");
    };
    tick
}

fn append_sample_depth_rows(depth: &mut DepthIngest) -> u64 {
    let tick = tickvault_common::tick_types::ParsedTick {
        security_id: 13,
        exchange_segment_code: 0,
        ..Default::default()
    };
    let levels = [tickvault_common::tick_types::MarketDepthLevel {
        bid_quantity: 10,
        ask_quantity: 20,
        bid_orders: 1,
        ask_orders: 2,
        bid_price: 100.5,
        ask_price: 100.75,
    }; 5];
    append_inline_depth(
        depth,
        &tick,
        &levels,
        1_779_355_000_000_000_000,
        0,
        0,
        false,
        counters(),
    )
}

fn sample_instrument(security_id: u64) -> SubscribeInstrument {
    SubscribeInstrument {
        security_id,
        segment: tickvault_common::types::ExchangeSegment::NseFno,
    }
}

fn read_metric_counter(
    handle: &metrics_exporter_prometheus::PrometheusHandle,
    prefix: &str,
) -> u64 {
    handle
        .render()
        .lines()
        .find_map(|l| l.strip_prefix(prefix))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

#[test]
fn test_record_ring_dwell_keeps_maximum_and_ignores_lower_values() {
    let _guard = lock_ring_dwell();
    let _ = take_ring_dwell_max_ms();

    record_ring_dwell(1_500_000); // 1.5 ms
    record_ring_dwell(8_250_000); // 8.25 ms
    record_ring_dwell(500_000); // 0.5 ms — must not lower peak
    record_ring_dwell(-1_000_000); // negative clock skew — must not lower peak

    let peak_ms = take_ring_dwell_max_ms();
    assert!(
        (peak_ms - 8.25).abs() < 1e-9,
        "expected maximum dwell 8.25 ms, got {peak_ms}"
    );
}

#[test]
fn test_take_ring_dwell_max_ms_resets_on_read_and_saturates_huge_dwell() {
    let _guard = lock_ring_dwell();
    let _ = take_ring_dwell_max_ms();

    assert!(
        take_ring_dwell_max_ms().abs() < 1e-9,
        "idle ring dwell must read 0.0 ms"
    );

    record_ring_dwell(5_000_000); // 5.0 ms
    let first = take_ring_dwell_max_ms();
    assert!(
        (first - 5.0).abs() < 1e-9,
        "first read must return recorded 5.0 ms, got {first}"
    );
    let second = take_ring_dwell_max_ms();
    assert!(
        second.abs() < 1e-9,
        "second read with no new samples must reset to 0.0 ms, got {second}"
    );

    record_ring_dwell(i64::MAX);
    let saturated = take_ring_dwell_max_ms();
    let expected_max = f64::from(u32::MAX) / 1_000.0;
    assert!(
        (saturated - expected_max).abs() < 1e-6,
        "overflow dwell must saturate at u32::MAX micros ({expected_max} ms), got {saturated}"
    );
    assert!(
        take_ring_dwell_max_ms().abs() < 1e-9,
        "post-saturation read must reset to 0.0 ms"
    );
}

#[test]
fn test_install_health_reporter_first_writer_wins_and_routes_updates() {
    let first = Arc::new(tickvault_api::state::SystemHealthStatus::new());
    let second = Arc::new(tickvault_api::state::SystemHealthStatus::new());
    assert!(!first.tick_persistence_reported());
    assert!(!second.tick_persistence_reported());

    assert!(
        install_health_reporter(Arc::clone(&first)),
        "first install_health_reporter call must succeed"
    );
    assert!(
        !install_health_reporter(Arc::clone(&second)),
        "second install_health_reporter call must be rejected (first writer wins)"
    );
    let installed = HEALTH_REPORTER
        .get()
        .expect("HEALTH_REPORTER must be populated after install");
    assert!(
        Arc::ptr_eq(installed, &first),
        "HEALTH_REPORTER must retain the first reporter Arc"
    );
    assert!(
        !Arc::ptr_eq(installed, &second),
        "rejected reporter must not overwrite HEALTH_REPORTER"
    );

    report_tick_persistence(true);
    assert!(
        first.tick_persistence_reported(),
        "report_tick_persistence must deliver updates to the installed reporter"
    );
    assert!(
        !second.tick_persistence_reported(),
        "rejected reporter must never receive health updates"
    );
}

#[test]
fn test_install_feed_health_first_writer_wins_and_tracks_connection_state() {
    let first = Arc::new(tickvault_common::feed_health::FeedHealthRegistry::new());
    let second = Arc::new(tickvault_common::feed_health::FeedHealthRegistry::new());

    assert!(
        install_feed_health(Arc::clone(&first)),
        "first install_feed_health call must succeed"
    );
    assert!(
        !install_feed_health(Arc::clone(&second)),
        "second install_feed_health call must be rejected (first writer wins)"
    );
    let installed = FEED_HEALTH
        .get()
        .expect("FEED_HEALTH must be populated after install");
    assert!(
        Arc::ptr_eq(installed, &first),
        "FEED_HEALTH must retain the first registry Arc"
    );
    assert!(
        !Arc::ptr_eq(installed, &second),
        "rejected registry must not overwrite FEED_HEALTH"
    );

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    metrics::with_local_recorder(&recorder, || {
        publish_alive_connections(1);
    });
    let snap_first = first.snapshot(Feed::Dhan, true, true, true, 0);
    let snap_second = second.snapshot(Feed::Dhan, true, true, true, 0);
    assert!(
        snap_first.input.instrumented,
        "installed feed-health registry must be marked instrumented by publish_alive_connections"
    );
    assert!(
        !snap_second.input.instrumented,
        "rejected feed-health registry must remain uninstrumented"
    );
}

#[test]
fn test_depth_pending_rows_reflects_buffered_depth_and_zero_without_sink() {
    let without_depth = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4);
    assert_eq!(
        without_depth.depth_pending_rows(),
        0,
        "lane without inline depth sink must report 0 pending depth rows"
    );

    let mut depth = DepthIngest::for_test();
    let appended = append_sample_depth_rows(&mut depth);
    assert_eq!(appended, 10);

    let mut with_depth =
        LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4).with_inline_depth(depth);
    assert_eq!(
        with_depth.depth_pending_rows(),
        10,
        "depth_pending_rows must report buffered rows from the inline depth sink"
    );

    let _ = with_depth.flush();
    assert_eq!(
        with_depth.depth_pending_rows(),
        0,
        "depth_pending_rows must return to 0 once flushed"
    );
}

#[test]
fn test_depth_dropped_rows_counts_discarded_rows_and_zero_without_sink() {
    let without_depth = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4);
    assert_eq!(
        without_depth.depth_dropped_rows(),
        0,
        "lane without inline depth sink must report 0 dropped depth rows"
    );

    let mut depth = DepthIngest::for_test();
    let appended = append_sample_depth_rows(&mut depth);
    assert_eq!(appended, 10);

    let mut with_depth =
        LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4).with_inline_depth(depth);
    assert_eq!(
        with_depth.depth_dropped_rows(),
        0,
        "buffered depth rows are not dropped before a failed flush"
    );

    // `DepthWriter::for_test` has no ILP sender, so flushing discards the
    // 10 buffered rows and increments `dropped_rows`.
    let _ = with_depth.flush();
    assert_eq!(
        with_depth.depth_dropped_rows(),
        10,
        "depth_dropped_rows must reflect rows discarded by the inline depth sink"
    );
}

#[test]
fn test_spawn_offload_writer_live_ingest_rolls_back_cleanly_on_rescue_spawn_failure() {
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4);
    let health = Arc::new(tickvault_common::feed_health::FeedHealthRegistry::new());

    // Case 1: Thread #1 (`tv-tick-writer`) fails -> immediate Err, zero mutation,
    // thread #2 is never attempted.
    let calls = AtomicUsize::new(0);
    let err = ingest
        .spawn_offload_writer_with(Arc::clone(&health), |_name, _task| {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "simulated primary writer EAGAIN",
            ))
        })
        .expect_err("primary writer spawn failure must return Err");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!ingest.writer_is_offloaded());
    assert!(ingest.writer_thread.is_none());
    assert!(ingest.writer_done.is_none());
    assert!(ingest.writer_queue.is_none());
    assert!(ingest.rescue_thread.is_none());
    assert!(ingest.rescue_queue.is_none());

    // Case 2 (Attacker 3R #1): Thread #1 spawns and parks, then thread #2
    // (`tv-tick-rescue`) fails to spawn. Thread #1 must already have exited
    // and been joined before Err is returned, and ZERO mutation must have
    // happened to `self.writer` or any offload state.
    let primary_exited = Arc::new(AtomicBool::new(false));
    let seen_names = std::cell::RefCell::new(Vec::<String>::new());
    let err = ingest
        .spawn_offload_writer_with(Arc::clone(&health), |name, task| {
            seen_names.borrow_mut().push(name.clone());
            if name == "tv-tick-writer" {
                let flag = Arc::clone(&primary_exited);
                std::thread::Builder::new().name(name).spawn(move || {
                    task();
                    flag.store(true, Ordering::Release);
                })
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "simulated rescue EAGAIN",
                ))
            }
        })
        .expect_err("rescue spawn failure must return Err");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(
        *seen_names.borrow(),
        vec!["tv-tick-writer".to_owned(), "tv-tick-rescue".to_owned()]
    );
    assert!(
        primary_exited.load(Ordering::Acquire),
        "parked tv-tick-writer thread must have exited and been joined before Err returned \
         — zero orphaned thread"
    );
    assert!(
        !ingest.writer_is_offloaded(),
        "writer_offloaded must remain false after rollback"
    );
    assert!(ingest.writer_thread.is_none());
    assert!(ingest.writer_done.is_none());
    assert!(ingest.writer_queue.is_none());
    assert!(ingest.rescue_thread.is_none());
    assert!(ingest.rescue_queue.is_none());

    // Case 3: Because rollback left `self.writer` untouched, a subsequent
    // real `spawn_offload_writer` succeeds and drains cleanly.
    ingest
        .spawn_offload_writer(Arc::clone(&health))
        .expect("clean retry after rollback must succeed");
    assert!(ingest.writer_is_offloaded());
    assert!(ingest.writer_thread.is_some());
    assert!(ingest.writer_done.is_some());
    assert!(ingest.rescue_thread.is_some());

    let tick = sample_tick();
    ingest.ingest_tick(&tick, 1, 1_779_355_000_000);
    assert_eq!(ingest.flush(), 1);
    assert_eq!(ingest.pending_rows(), 0);

    let deadline = Instant::now() + OFFLOAD_SHUTDOWN_GRACE;
    ingest.close_offload_queues();
    ingest.shutdown_offload_writer(deadline);
    ingest.shutdown_rescue_writer(deadline);
    assert!(!ingest.writer_is_offloaded());
    assert!(ingest.writer_thread.is_none());
    assert!(ingest.rescue_thread.is_none());
}

#[test]
fn test_spawn_offload_writer_depth_ingest_rolls_back_cleanly_on_rescue_spawn_failure() {
    let mut depth = DepthIngest::for_test();

    // Case 1: Primary depth writer spawn failure -> immediate Err, zero mutation.
    let calls = AtomicUsize::new(0);
    let err = depth
        .spawn_offload_writer_with(|_name, _task| {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "simulated depth writer EAGAIN",
            ))
        })
        .expect_err("depth writer spawn failure must return Err");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!depth.is_offloaded());
    assert!(depth.writer_thread.is_none());
    assert!(depth.writer_done.is_none());
    assert!(depth.writer_queue.is_none());
    assert!(depth.rescue_thread.is_none());
    assert!(depth.rescue_queue.is_none());

    // Case 2 (Attacker 3R #1): Primary depth writer spawns and parks, then
    // `tv-depth-rescue` fails to spawn -> primary thread joined before Err
    // returns and ZERO mutation to `depth.writer`.
    let primary_exited = Arc::new(AtomicBool::new(false));
    let seen_names = std::cell::RefCell::new(Vec::<String>::new());
    let err = depth
        .spawn_offload_writer_with(|name, task| {
            seen_names.borrow_mut().push(name.clone());
            if name == "tv-depth-writer" {
                let flag = Arc::clone(&primary_exited);
                std::thread::Builder::new().name(name).spawn(move || {
                    task();
                    flag.store(true, Ordering::Release);
                })
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "simulated depth rescue EAGAIN",
                ))
            }
        })
        .expect_err("depth rescue spawn failure must return Err");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(
        *seen_names.borrow(),
        vec!["tv-depth-writer".to_owned(), "tv-depth-rescue".to_owned()]
    );
    assert!(
        primary_exited.load(Ordering::Acquire),
        "parked tv-depth-writer thread must have exited and been joined before Err returned \
         — zero orphaned thread"
    );
    assert!(
        !depth.is_offloaded(),
        "depth writer must never have been split before both threads existed"
    );
    assert!(depth.writer_thread.is_none());
    assert!(depth.writer_done.is_none());
    assert!(depth.writer_queue.is_none());
    assert!(depth.rescue_thread.is_none());
    assert!(depth.rescue_queue.is_none());

    // Case 3: Subsequent real `DepthIngest::spawn_offload_writer` succeeds
    // and shuts down cleanly.
    depth
        .spawn_offload_writer()
        .expect("clean retry after depth rollback must succeed");
    assert!(depth.is_offloaded());
    assert!(depth.writer_thread.is_some());
    assert!(depth.writer_done.is_some());
    assert!(depth.rescue_thread.is_some());

    let deadline = Instant::now() + OFFLOAD_SHUTDOWN_GRACE;
    depth.close_offload_queue();
    depth.shutdown_offload_writer(deadline);
    depth.shutdown_rescue_writer(deadline);
    assert!(!depth.is_offloaded());
    assert!(depth.writer_thread.is_none());
    assert!(depth.rescue_thread.is_none());
}

#[test]
fn test_spawn_depth_offload_writer_noops_without_depth_and_offloads_with_depth() {
    let mut without_depth = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4);
    without_depth
        .spawn_depth_offload_writer()
        .expect("no-depth lane must succeed as a no-op");
    assert!(without_depth.depth_sink().is_none());

    let mut with_depth = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4)
        .with_inline_depth(DepthIngest::for_test());
    with_depth
        .spawn_depth_offload_writer()
        .expect("depth offload writer must spawn");
    assert!(
        with_depth
            .depth_sink()
            .expect("inline depth wired")
            .is_offloaded(),
        "spawn_depth_offload_writer must offload the wired depth sink"
    );

    let deadline = Instant::now() + OFFLOAD_SHUTDOWN_GRACE;
    with_depth.close_offload_queues();
    with_depth.shutdown_depth_offload_writer(deadline);
    let depth = with_depth.depth_sink().expect("inline depth still present");
    assert!(!depth.is_offloaded());
    assert!(depth.writer_thread.is_none());
    assert!(depth.rescue_thread.is_none());
}

#[test]
fn test_shutdown_depth_offload_writer_joins_threads_and_is_idempotent() {
    let deadline = Instant::now() + OFFLOAD_SHUTDOWN_GRACE;

    // Safe no-op without an inline depth sink.
    let mut without_depth = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4);
    without_depth.shutdown_depth_offload_writer(deadline);
    assert!(without_depth.depth_sink().is_none());

    // With an offloaded inline depth sink, closes and joins both writer and
    // rescue threads, and a second call is an idempotent no-op.
    let mut with_depth = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4)
        .with_inline_depth(DepthIngest::for_test());
    with_depth
        .spawn_depth_offload_writer()
        .expect("depth offload must spawn");
    with_depth.close_offload_queues();
    with_depth.shutdown_depth_offload_writer(deadline);
    {
        let depth = with_depth.depth_sink().expect("inline depth present");
        assert!(depth.writer_thread.is_none());
        assert!(depth.rescue_thread.is_none());
        assert!(depth.writer_done.is_none());
    }
    // Idempotent second call must not panic or block.
    with_depth.shutdown_depth_offload_writer(deadline);
    let depth = with_depth.depth_sink().expect("inline depth present");
    assert!(depth.writer_thread.is_none());
    assert!(depth.rescue_thread.is_none());
}

#[test]
fn test_close_offload_queues_closes_tick_and_depth_and_rescues_pending_rows() {
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4)
        .with_inline_depth(DepthIngest::for_test());
    let health = Arc::new(tickvault_common::feed_health::FeedHealthRegistry::new());
    ingest
        .spawn_offload_writer(Arc::clone(&health))
        .expect("tick offload must spawn");
    ingest
        .spawn_depth_offload_writer()
        .expect("depth offload must spawn");
    assert!(ingest.writer_is_offloaded());
    assert!(ingest.depth_sink().expect("depth wired").is_offloaded());

    // Buffer one tick and 10 depth rows without flushing them first.
    let tick = sample_tick();
    ingest.ingest_tick(&tick, 7, 1_779_355_000_000);
    let depth_appended = append_sample_depth_rows(ingest.depth_sink().expect("depth wired"));
    assert_eq!(ingest.pending_rows(), 1);
    assert_eq!(depth_appended, 10);
    assert_eq!(ingest.depth_pending_rows(), 10);

    ingest.close_offload_queues();
    assert!(
        !ingest.writer_is_offloaded(),
        "tick writer must return to synchronous/inline mode"
    );
    assert!(
        !ingest.depth_sink().expect("depth wired").is_offloaded(),
        "depth writer must return to synchronous/inline mode"
    );
    assert_eq!(
        ingest.pending_rows(),
        0,
        "close_offload_queues must discard/rescue pending tick rows"
    );
    assert_eq!(
        ingest.depth_pending_rows(),
        0,
        "close_offload_queues must discard/rescue pending depth rows"
    );

    let deadline = Instant::now() + OFFLOAD_SHUTDOWN_GRACE;
    ingest.shutdown_offload_writer(deadline);
    ingest.shutdown_rescue_writer(deadline);
    ingest.shutdown_depth_offload_writer(deadline);
}

#[test]
fn test_close_offload_queue_closes_depth_writer_and_rescues_pending_rows() {
    let mut depth = DepthIngest::for_test();
    depth
        .spawn_offload_writer()
        .expect("depth offload must spawn");
    assert!(depth.is_offloaded());

    let appended = append_sample_depth_rows(&mut depth);
    assert_eq!(appended, 10);
    assert_eq!(depth.pending_rows(), 10);

    depth.close_offload_queue();
    assert!(
        !depth.is_offloaded(),
        "close_offload_queue must exit offloaded mode"
    );
    assert_eq!(
        depth.pending_rows(),
        0,
        "close_offload_queue must rescue/discard pending rows held by producer"
    );

    let deadline = Instant::now() + OFFLOAD_SHUTDOWN_GRACE;
    depth.shutdown_offload_writer(deadline);
    depth.shutdown_rescue_writer(deadline);
    assert!(depth.writer_thread.is_none());
    assert!(depth.rescue_thread.is_none());
}

#[test]
fn test_shutdown_offload_writer_live_and_depth_join_cleanly_and_count_timeout() {
    let deadline = Instant::now() + OFFLOAD_SHUTDOWN_GRACE;
    let health = Arc::new(tickvault_common::feed_health::FeedHealthRegistry::new());

    // 1. LiveIngest: never-offloaded is a no-op; offloaded joins cleanly and is idempotent.
    let mut live = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4);
    live.shutdown_offload_writer(deadline);
    live.spawn_offload_writer(Arc::clone(&health))
        .expect("live offload must spawn");
    live.close_offload_queues();
    live.shutdown_offload_writer(deadline);
    assert!(live.writer_thread.is_none());
    assert!(live.writer_done.is_none());
    live.shutdown_offload_writer(deadline);
    live.shutdown_rescue_writer(deadline);

    // 2. LiveIngest timeout path increments OFFLOAD_SHUTDOWN_INCOMPLETE_COUNTER{writer="tick"}.
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let (_never_done_tx, never_done_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    live.writer_done = Some(never_done_rx);
    live.writer_thread = Some(std::thread::spawn(move || {
        let _ = release_rx.recv();
    }));
    metrics::with_local_recorder(&recorder, || {
        live.shutdown_offload_writer(Instant::now());
    });
    drop(release_tx);
    let tick_incomplete_prefix =
        format!("{OFFLOAD_SHUTDOWN_INCOMPLETE_COUNTER}{{writer=\"tick\"}} ");
    assert_eq!(
        read_metric_counter(&handle, &tick_incomplete_prefix),
        1,
        "expired LiveIngest::shutdown_offload_writer deadline must increment incomplete counter"
    );

    // 3. DepthIngest: never-offloaded is a no-op; offloaded joins cleanly and is idempotent.
    let mut depth = DepthIngest::for_test();
    depth.shutdown_offload_writer(deadline);
    depth
        .spawn_offload_writer()
        .expect("depth offload must spawn");
    depth.close_offload_queue();
    depth.shutdown_offload_writer(deadline);
    assert!(depth.writer_thread.is_none());
    assert!(depth.writer_done.is_none());
    depth.shutdown_offload_writer(deadline);
    depth.shutdown_rescue_writer(deadline);

    // 4. DepthIngest timeout path increments OFFLOAD_SHUTDOWN_INCOMPLETE_COUNTER{writer="depth"}.
    let (_depth_done_tx, depth_done_rx) = std::sync::mpsc::channel::<()>();
    let (depth_rel_tx, depth_rel_rx) = std::sync::mpsc::channel::<()>();
    depth.writer_done = Some(depth_done_rx);
    depth.writer_thread = Some(std::thread::spawn(move || {
        let _ = depth_rel_rx.recv();
    }));
    metrics::with_local_recorder(&recorder, || {
        depth.shutdown_offload_writer(Instant::now());
    });
    drop(depth_rel_tx);
    let depth_incomplete_prefix =
        format!("{OFFLOAD_SHUTDOWN_INCOMPLETE_COUNTER}{{writer=\"depth\"}} ");
    assert_eq!(
        read_metric_counter(&handle, &depth_incomplete_prefix),
        1,
        "expired DepthIngest::shutdown_offload_writer deadline must increment incomplete counter"
    );
}

#[test]
fn test_shutdown_rescue_writer_live_and_depth_join_cleanly_and_count_timeout() {
    let deadline = Instant::now() + OFFLOAD_SHUTDOWN_GRACE;
    let health = Arc::new(tickvault_common::feed_health::FeedHealthRegistry::new());

    // 1. LiveIngest rescue shutdown: no-op when unspawned, clean join when closed, idempotent.
    let mut live = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 4);
    live.shutdown_rescue_writer(deadline);
    live.spawn_offload_writer(Arc::clone(&health))
        .expect("live offload must spawn");
    live.close_offload_queues();
    live.shutdown_rescue_writer(deadline);
    assert!(live.rescue_thread.is_none());
    live.shutdown_rescue_writer(deadline);
    live.shutdown_offload_writer(deadline);

    // 2. LiveIngest rescue timeout increments TICK_RESCUE_ABANDONED_COUNTER{writer="tick"}.
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let (live_rel_tx, live_rel_rx) = std::sync::mpsc::channel::<()>();
    live.rescue_thread = Some(std::thread::spawn(move || {
        let _ = live_rel_rx.recv();
    }));
    metrics::with_local_recorder(&recorder, || {
        live.shutdown_rescue_writer(Instant::now());
    });
    drop(live_rel_tx);
    let tick_rescue_prefix = format!(
        "{}{{writer=\"tick\"}} ",
        tickvault_storage::tick_persistence::TICK_RESCUE_ABANDONED_COUNTER
    );
    assert_eq!(
        read_metric_counter(&handle, &tick_rescue_prefix),
        1,
        "expired LiveIngest::shutdown_rescue_writer deadline must increment abandoned counter"
    );

    // 3. DepthIngest rescue shutdown: no-op when unspawned, clean join when closed, idempotent.
    let mut depth = DepthIngest::for_test();
    depth.shutdown_rescue_writer(deadline);
    depth
        .spawn_offload_writer()
        .expect("depth offload must spawn");
    depth.close_offload_queue();
    depth.shutdown_rescue_writer(deadline);
    assert!(depth.rescue_thread.is_none());
    depth.shutdown_rescue_writer(deadline);
    depth.shutdown_offload_writer(deadline);

    // 4. DepthIngest rescue timeout increments DEPTH_RESCUE_ABANDONED_COUNTER{writer="depth"}.
    let (depth_rel_tx, depth_rel_rx) = std::sync::mpsc::channel::<()>();
    depth.rescue_thread = Some(std::thread::spawn(move || {
        let _ = depth_rel_rx.recv();
    }));
    metrics::with_local_recorder(&recorder, || {
        depth.shutdown_rescue_writer(Instant::now());
    });
    drop(depth_rel_tx);
    let depth_rescue_prefix = format!(
        "{}{{writer=\"depth\"}} ",
        tickvault_storage::depth_persistence::DEPTH_RESCUE_ABANDONED_COUNTER
    );
    assert_eq!(
        read_metric_counter(&handle, &depth_rescue_prefix),
        1,
        "expired DepthIngest::shutdown_rescue_writer deadline must increment abandoned counter"
    );
}

#[test]
fn test_install_replay_backup_dedups_backed_up_frames_and_passes_through_when_none() {
    let fno = tickvault_common::types::ExchangeSegment::NseFno.binary_code();
    let recv = 1_779_355_000_000_000_000_i64;
    let packet = sample_ticker_bytes(43_210, fno, 1_779_355_000);
    let frames = [
        (
            1u64 << 21,
            recv,
            WalEndpoint::MainFeed,
            bytes::Bytes::copy_from_slice(&packet),
        ),
        (
            2u64 << 21,
            recv,
            WalEndpoint::MainFeed,
            bytes::Bytes::copy_from_slice(&packet),
        ),
    ];
    let history = crate::main_feed_backup::PersistedBackupHistory {
        publications: vec![crate::main_feed_backup::PersistedBackupSet {
            published_at_nanos: recv - 1_000_000_000,
            process_started_at_nanos: 0,
            contracts: vec![(43_210_u64, fno)],
        }],
        trimmed_through_day: None,
    };

    let mut with_backup = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    assert!(!with_backup.replay_backup_loaded);
    with_backup.install_replay_backup(Some(&history));
    assert!(with_backup.replay_backup_loaded);
    assert!(with_backup.replay_backup.is_some());
    let out = refold_wal_frames(&mut with_backup, &frames, &[], None);
    assert_eq!(out.refolded, 1, "backed-up duplicate must fold once");
    assert_eq!(
        out.backup_dropped, 1,
        "second copy of backed-up packet must be deduplicated"
    );

    let mut without_backup = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    without_backup.install_replay_backup(None);
    assert!(without_backup.replay_backup_loaded);
    assert!(without_backup.replay_backup.is_none());
    let plain = refold_wal_frames(&mut without_backup, &frames, &[], None);
    assert_eq!(
        (plain.refolded, plain.backup_dropped),
        (2, 0),
        "None history must pass all frames through untouched"
    );
}

#[test]
fn test_budget_fill_pct_handles_zero_cap_partial_full_and_clamps_overflow() {
    assert_eq!(budget_fill_pct(0, 0), 0.0, "0/0 must return 0.0, not NaN");
    assert_eq!(
        budget_fill_pct(512, 0),
        0.0,
        "non-zero/0 must return 0.0, not Inf"
    );
    assert_eq!(budget_fill_pct(0, 1_000), 0.0);
    assert!((budget_fill_pct(250, 1_000) - 25.0).abs() < 1e-9);
    assert!((budget_fill_pct(1_000, 1_000) - 100.0).abs() < 1e-9);
    assert!(
        (budget_fill_pct(2_500, 1_000) - 100.0).abs() < 1e-9,
        "resident > cap must clamp at 100.0%"
    );
    let huge = budget_fill_pct(usize::MAX, usize::MAX);
    assert!(huge.is_finite() && (huge - 100.0).abs() < 1e-9);
}

#[test]
fn test_preopen_deadline_applies_before_and_at_deadline_boundary() {
    assert!(
        preopen_deadline_applies(0),
        "midnight IST start is racing the open"
    );
    assert!(
        preopen_deadline_applies(8 * 3_600 + 30 * 60),
        "08:30 IST start is racing the open"
    );
    assert!(
        preopen_deadline_applies(PREOPEN_READY_DEADLINE_IST_SECS - 1),
        "one second before deadline still applies"
    );
    assert!(
        !preopen_deadline_applies(PREOPEN_READY_DEADLINE_IST_SECS),
        "start AT the deadline must not apply (strict `<`)"
    );
    assert!(
        !preopen_deadline_applies(10 * 3_600),
        "10:00 IST mid-session restart is not racing the pre-open"
    );
    assert!(
        !preopen_deadline_applies(19 * 3_600 + 21 * 60),
        "19:21 IST post-close restart must not trigger preopen deadline"
    );
}

#[test]
fn test_ist_second_of_day_now_is_in_day_range_and_matches_utc_offset() {
    let day_secs = i64::from(tickvault_common::constants::SECONDS_PER_DAY);
    let offset = i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS);

    let utc_before = chrono::Utc::now().timestamp();
    let got = ist_second_of_day_now();
    let utc_after = chrono::Utc::now().timestamp();

    assert!(
        got < tickvault_common::constants::SECONDS_PER_DAY,
        "IST second-of-day must be strictly less than SECONDS_PER_DAY; got {got}"
    );
    let expected_before =
        u32::try_from((utc_before.saturating_add(offset)).rem_euclid(day_secs)).unwrap_or(0);
    let expected_after =
        u32::try_from((utc_after.saturating_add(offset)).rem_euclid(day_secs)).unwrap_or(0);
    assert!(
        got == expected_before || got == expected_after,
        "ist_second_of_day_now() returned {got}, expected {expected_before} or {expected_after}"
    );
}

#[test]
fn test_depth200_rebalance_sockets_filters_single_instrument_sockets_in_dial_order() {
    let mut keep_rx = Vec::new();
    let mut mk = |ep: DhanEndpointType, idx: u8, insts: Vec<SubscribeInstrument>| {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        keep_rx.push(rx);
        (ep, idx, tx, insts)
    };

    let sockets = depth200_rebalance_sockets(vec![
        mk(DhanEndpointType::Depth200, 10, vec![sample_instrument(101)]),
        mk(DhanEndpointType::Depth20, 5, vec![sample_instrument(102)]),
        mk(DhanEndpointType::Depth200, 11, vec![]),
        mk(
            DhanEndpointType::Depth200,
            12,
            vec![sample_instrument(103), sample_instrument(104)],
        ),
        mk(DhanEndpointType::MainFeed, 0, vec![sample_instrument(105)]),
        mk(DhanEndpointType::Depth200, 13, vec![sample_instrument(106)]),
    ]);

    assert_eq!(sockets.len(), 2);
    assert_eq!(sockets[0].connection_index, 10);
    assert_eq!(sockets[0].held, Some(sample_instrument(101)));
    assert!(sockets[0].pending.is_none());
    assert_eq!(sockets[1].connection_index, 13);
    assert_eq!(sockets[1].held, Some(sample_instrument(106)));
    assert!(sockets[1].pending.is_none());
    drop(keep_rx);
}

#[test]
fn test_depth20_track_sockets_keeps_non_empty_depth20_and_skips_empty_or_other() {
    let mut keep_rx = Vec::new();
    let mut mk = |ep: DhanEndpointType, idx: u8, insts: Vec<SubscribeInstrument>| {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        keep_rx.push(rx);
        (ep, idx, tx, insts)
    };

    let dialed = vec![
        mk(DhanEndpointType::Depth20, 5, vec![sample_instrument(201)]),
        mk(DhanEndpointType::Depth20, 6, vec![]),
        mk(DhanEndpointType::Depth200, 10, vec![sample_instrument(202)]),
        mk(
            DhanEndpointType::Depth20,
            7,
            vec![sample_instrument(203), sample_instrument(204)],
        ),
        mk(DhanEndpointType::MainFeed, 0, vec![sample_instrument(205)]),
    ];

    let tracked = depth20_track_sockets(&dialed);
    assert_eq!(tracked.len(), 2);
    assert_eq!(tracked[0].held, vec![sample_instrument(201)]);
    assert!(tracked[0].pending.is_empty());
    assert_eq!(
        tracked[1].held,
        vec![sample_instrument(203), sample_instrument(204)]
    );
    assert!(tracked[1].pending.is_empty());
    drop(keep_rx);
}
