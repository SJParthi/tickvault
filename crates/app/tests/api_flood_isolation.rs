//! A request flood on the web API takes nothing from price capture.
//!
//! 256 connections, the listener's cap, request `/health` and `/api/quote` as
//! fast as they are answered. Meanwhile a frame drain (the production per-frame
//! drain behind the production frame ring) folds synthetic Full frames and
//! hands its batches to the production tick writer thread, which POSTs them to
//! a loopback database.
//!
//! Asserted: the ring refuses no frame, every row reaches the database, and
//! the p99 of a hand-off stays inside [`HAND_OFF_P99_BUDGET`].
//!
//! Not shown: the production core placement (nothing is pinned here), the open
//! burst's frame rate, or a slow database. The budget is a stall detector, not
//! a speed claim: a hand-off takes microseconds, and CI machines are shared.

#[path = "../benches/support/full_frame_fixture.rs"]
#[allow(dead_code)] // APPROVED: shared bench fixture; this test uses its frames only
mod full_frame_fixture;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::StatusCode;
use axum::routing::{get, post};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use full_frame_fixture::{
    FRAME_POOL, SESSION_RECEIPT_NANOS, TICKS_PER_MAIN_FRAME, full_feed_frame,
};
use tickvault_api::listener::{HardenedTcpListener, MAX_CONCURRENT_CONNECTIONS};
use tickvault_api::state::{SharedAppState, SystemHealthStatus};
use tickvault_app::api_runtime::{lower_this_thread_priority, spawn_api_server};
use tickvault_app::dhan_feed_stack::{LiveIngest, counters, drain_main_feed_frame};
use tickvault_common::config::{DhanConfig, InstrumentConfig, QuestDbConfig};
use tickvault_common::feed::Feed;
use tickvault_common::feed_health::FeedHealthRegistry;
use tickvault_core::websocket::frame_ring::frame_ring;
use tickvault_storage::tick_ilp::TickIlpEncoder;
use tickvault_storage::tick_persistence::TickWriter;

/// Time between frames: 500 frames, 2,000 ticks a second.
const FRAME_GAP: Duration = Duration::from_millis(2);
/// About half a second of frames, so a drain held up longer than that by the
/// flood refuses one.
const RING_FRAMES: usize = 256;
/// Frames in one hand-off batch.
const FRAMES_PER_HAND_OFF: u64 = 8;
/// A tenth of the drain's 500 ms flush interval.
const HAND_OFF_P99_BUDGET: Duration = Duration::from_millis(50);
/// How long the last rows may take to reach the loopback database.
const ROWS_DEADLINE: Duration = Duration::from_secs(20);
/// How long one client waits for one answer.
const ANSWER_DEADLINE: Duration = Duration::from_secs(60);

fn runtime(workers: usize) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .expect("runtime")
}

/// A loopback database: counts the rows of every `/write` and answers every
/// `/exec` with an empty table.
async fn start_database(rows: Arc<AtomicU64>) -> SocketAddr {
    let app = Router::new()
        .route(
            "/write",
            post(move |body: axum::body::Bytes| {
                let rows = Arc::clone(&rows);
                async move {
                    let lines = body.iter().filter(|b| **b == b'\n').count();
                    rows.fetch_add(u64::try_from(lines).unwrap_or(0), Ordering::Relaxed);
                    StatusCode::NO_CONTENT
                }
            }),
        )
        .route("/exec", get(|| async { r#"{"dataset":[]}"# }))
        .layer(DefaultBodyLimit::disable());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind db");
    let addr = listener.local_addr().expect("db addr");
    tokio::spawn(async move {
        let _stopped = axum::serve(listener, app).await;
    });
    addr
}

fn questdb(addr: SocketAddr) -> QuestDbConfig {
    QuestDbConfig {
        host: addr.ip().to_string(),
        http_port: addr.port(),
        pg_port: 8812,
        ilp_port: 9009,
    }
}

fn api_state(database: SocketAddr) -> SharedAppState {
    SharedAppState::new(
        questdb(database),
        DhanConfig {
            websocket_url: "wss://test".to_string(),
            order_update_websocket_url: "wss://test".to_string(),
            rest_api_base_url: "https://test".to_string(),
            auth_base_url: "https://test".to_string(),
            instrument_csv_url: "https://test/csv".to_string(),
            instrument_csv_fallback_url: "https://test/csv2".to_string(),
            max_instruments_per_connection: 100,
            max_websocket_connections: 5,
            sandbox_base_url: String::new(),
        },
        InstrumentConfig {
            daily_download_time: "06:30:00".to_string(),
            csv_cache_directory: std::env::temp_dir().display().to_string(),
            csv_cache_filename: "test.csv".to_string(),
            csv_download_timeout_secs: 30,
            build_window_start: "06:00:00".to_string(),
            build_window_end: "09:15:00".to_string(),
        },
        Arc::new(SystemHealthStatus::new()),
    )
}

/// One client: asks again as soon as it is answered, and is answered at least
/// once. Every answer is counted in `served`.
async fn flood_client(api: SocketAddr, client: u64, served: Arc<AtomicU64>, stop: Arc<AtomicBool>) {
    let mut stream = TcpStream::connect(api).await.expect("connect");
    let mut buf = vec![0_u8; 16 * 1024];
    let mut answers = 0_u64;
    loop {
        let path = if answers.is_multiple_of(2) {
            "/health".to_string()
        } else {
            format!("/api/quote/{}", 1 + client + answers)
        };
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        stream.write_all(request.as_bytes()).await.expect("send");
        let read = tokio::time::timeout(ANSWER_DEADLINE, stream.read(&mut buf))
            .await
            .expect("an answer in time")
            .expect("read");
        assert!(read > 0, "the API closed client {client}");
        if answers == 0 {
            assert!(buf.starts_with(b"HTTP/1.1 "), "client {client}");
        }
        answers += 1;
        served.fetch_add(1, Ordering::Relaxed);
        if stop.load(Ordering::Relaxed) {
            return;
        }
    }
}

/// What the drain saw.
struct Drained {
    folded: u64,
    /// One duration per hand-off, sorted.
    hand_offs: Vec<Duration>,
}

#[test]
fn a_flood_on_the_web_api_costs_the_frame_drain_and_the_tick_writer_nothing() {
    let rows = Arc::new(AtomicU64::new(0));
    let database_rt = runtime(1);
    let database = database_rt.block_on(start_database(Arc::clone(&rows)));

    // The API as the app serves it.
    let main_rt = runtime(2);
    let api = main_rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind api");
        let addr = listener.local_addr().expect("api addr");
        let router = tickvault_api::build_router(api_state(database), &[], true);
        let _server = spawn_api_server(listener, |listener| async move {
            let _stopped = axum::serve(HardenedTcpListener::new(listener), router).await;
        })
        .expect("api runtime");
        addr
    });

    // The clients stand for other machines, so their own CPU use must not
    // compete with the drain: they run at the API's priority.
    let clients_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .on_thread_start(|| lower_this_thread_priority().expect("lower the clients"))
        .enable_all()
        .build()
        .expect("runtime");
    let stop = Arc::new(AtomicBool::new(false));
    let served = Arc::new(AtomicU64::new(0));
    let clients: Vec<_> = (0_u64..)
        .take(MAX_CONCURRENT_CONNECTIONS)
        .map(|client| {
            clients_rt.spawn(flood_client(
                api,
                client,
                Arc::clone(&served),
                Arc::clone(&stop),
            ))
        })
        .collect();

    let (ring_in, mut ring_out) = frame_ring(RING_FRAMES);
    let drain = std::thread::spawn({
        let rows = Arc::clone(&rows);
        move || {
            let writer =
                TickWriter::new_with_encoder(&questdb(database), Feed::Dhan, TickIlpEncoder::Own);
            let mut ingest = LiveIngest::new(writer, 8);
            ingest
                .spawn_offload_writer(Arc::new(FeedHealthRegistry::new()))
                .expect("tick writer thread");
            let drain_rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("drain runtime");
            let (mut frames, mut folded) = (0_u64, 0_u64);
            let mut hand_offs = Vec::new();
            drain_rt.block_on(async {
                while let Some(frame) = ring_out.recv().await {
                    let out = drain_main_feed_frame(
                        &mut ingest,
                        &frame,
                        SESSION_RECEIPT_NANOS,
                        1_000 + frames,
                        counters(),
                    );
                    folded += out.folded;
                    frames += 1;
                    if frames.is_multiple_of(FRAMES_PER_HAND_OFF) {
                        let started = Instant::now();
                        ingest.flush_ticks();
                        hand_offs.push(started.elapsed());
                    }
                }
            });
            // A batch a full queue gave back goes out on a later flush.
            let deadline = Instant::now() + ROWS_DEADLINE;
            while rows.load(Ordering::Relaxed) < folded && Instant::now() < deadline {
                ingest.flush_ticks();
                std::thread::sleep(Duration::from_millis(5));
            }
            ingest.close_offload_queues();
            ingest.shutdown_offload_writer(Instant::now() + ROWS_DEADLINE);
            ingest.shutdown_rescue_writer(Instant::now() + ROWS_DEADLINE);
            hand_offs.sort_unstable();
            Drained { folded, hand_offs }
        }
    });

    let frames: Vec<_> = (0..FRAME_POOL).map(full_feed_frame).collect();
    let mut refused = 0_u64;
    for frame in frames {
        std::thread::sleep(FRAME_GAP);
        refused += u64::from(ring_in.try_send(frame).is_err());
    }
    drop(ring_in);
    let drained = drain.join().expect("drain thread");
    // The flood covered every frame and every hand-off: it stops only now.
    let served_meanwhile = served.load(Ordering::Relaxed);
    stop.store(true, Ordering::Relaxed);
    clients_rt.block_on(async {
        for client in clients {
            client.await.expect("client");
        }
    });

    assert!(
        served_meanwhile >= u64::try_from(MAX_CONCURRENT_CONNECTIONS).unwrap_or(u64::MAX),
        "there was no flood: {served_meanwhile} answers while the frames ran"
    );
    assert_eq!(refused, 0, "the ring refused frames during the flood");
    assert_eq!(drained.folded, FRAME_POOL * TICKS_PER_MAIN_FRAME);
    assert_eq!(
        rows.load(Ordering::Relaxed),
        drained.folded,
        "every row reached the database once"
    );
    let n = drained.hand_offs.len();
    assert_eq!(
        u64::try_from(n).unwrap_or(0),
        FRAME_POOL / FRAMES_PER_HAND_OFF
    );
    let p99 = drained.hand_offs[(n * 99).div_ceil(100) - 1];
    assert!(
        p99 <= HAND_OFF_P99_BUDGET,
        "hand-off p99 {p99:?} over {HAND_OFF_P99_BUDGET:?} with {served_meanwhile} answers \
         served"
    );
}
