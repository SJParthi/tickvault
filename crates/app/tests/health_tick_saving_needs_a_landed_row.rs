//! The health page's "prices are being saved" row turns green only for rows
//! that reached the database (2026-12-24 audit).
//!
//! The frame drain hands its rows to the writer thread. Until then it also set
//! the flag to "connected" on every hand-off, and even when the queue was full
//! and nothing moved, so a database that stopped answering read as saving.
//!
//! One test in its own binary: the reporter is installed once per process.

use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tickvault_api::state::SystemHealthStatus;
use tickvault_app::dhan_feed_stack::{LiveIngest, install_health_reporter};
use tickvault_common::config::QuestDbConfig;
use tickvault_common::feed::Feed;
use tickvault_common::feed_health::FeedHealthRegistry;
use tickvault_core::parser::{ParsedFrame, dispatch_frame};
use tickvault_storage::tick_ilp::TickIlpEncoder;
use tickvault_storage::tick_persistence::{FLUSH_QUEUE_DEPTH, TickWriter};

#[test]
fn a_hand_off_to_a_database_that_never_answers_is_not_reported_as_saved() {
    // The rescue tier writes under the working directory.
    let scratch = std::env::temp_dir().join(format!("tv-health-tick-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).expect("scratch folder");
    std::env::set_current_dir(&scratch).expect("enter the scratch folder");

    // Connections complete in the listener's backlog and nobody ever answers.
    let silent_db = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = silent_db.local_addr().expect("address").port();
    let config = QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: port,
        pg_port: port,
        ilp_port: port,
    };
    let health = Arc::new(SystemHealthStatus::new());
    assert!(install_health_reporter(Arc::clone(&health)));

    let writer = TickWriter::new_with_encoder(&config, Feed::Dhan, TickIlpEncoder::Own);
    let mut ingest = LiveIngest::new(writer, 4);
    ingest
        .spawn_offload_writer(Arc::new(FeedHealthRegistry::new()))
        .expect("the writer thread must spawn");

    let mut packet = [0u8; 16];
    packet[0] = 2; // ticker
    packet[1] = 16;
    packet[4..8].copy_from_slice(&13_u32.to_le_bytes());
    packet[8..12].copy_from_slice(&23_146.45_f32.to_le_bytes());
    packet[12..16].copy_from_slice(&1_779_355_000_u32.to_le_bytes());
    let Ok(ParsedFrame::Tick(tick)) = dispatch_frame(&packet, 1_779_355_000_000_000_000) else {
        panic!("a well-formed ticker packet must parse to a tick");
    };

    // Past the queue's depth, so the first hand-offs are queued and the last
    // finds the queue full: neither has saved anything.
    let started = Instant::now();
    for n in 0..FLUSH_QUEUE_DEPTH as u64 + 2 {
        ingest.ingest_tick(&tick, (n + 1) << 17, 1_779_355_000_000);
        assert_eq!(ingest.pending_rows(), 1, "tick {n} must be staged");
        assert_eq!(ingest.flush_ticks(), 1, "flush {n} covers the row");
        assert!(
            !health.tick_persistence_connected(),
            "flush {n}: nothing has reached the database"
        );
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the drain's flush never waits for the database"
    );

    drop(silent_db);
    ingest.close_offload_queues();
    ingest.shutdown_offload_writer(Instant::now() + Duration::from_secs(30));
    assert!(!health.tick_persistence_connected());
}
