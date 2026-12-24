//! `/api/feeds/health` after a frame the ring shed and the log then lost
//! (2026-12-24 audit): the loss was counted and paged, and the card still said
//! "no loss". Its own binary, because the count is one per process.

use std::sync::Arc;

use axum::extract::State;
use tickvault_api::feed_state::FeedRuntimeState;
use tickvault_api::handlers::feeds::get_feeds_health;
use tickvault_api::state::{SharedAppState, SystemHealthStatus};
use tickvault_common::config::{DhanConfig, FeedsConfig, InstrumentConfig, QuestDbConfig};
use tickvault_common::feed::Feed;
use tickvault_common::feed_health::FeedHealthRegistry;
use tickvault_storage::wal_frame_fate::{FrameFate, ShedKind};
use tickvault_storage::ws_frame_spill::{PACKET_INDEX_BITS, WsType};

fn state() -> SharedAppState {
    let runtime = FeedRuntimeState::from_config(&FeedsConfig {
        dhan_enabled: true,
        ..Default::default()
    });
    runtime.set_dhan_lane_running(true);
    let registry = Arc::new(FeedHealthRegistry::new());
    registry.set_connected(Feed::Dhan, true);
    let now_ist = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        + tickvault_common::constants::IST_UTC_OFFSET_NANOS;
    registry.record_tick(Feed::Dhan, now_ist);
    SharedAppState::new_with_feed_runtime_and_health(
        QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        },
        DhanConfig {
            websocket_url: "wss://test".to_owned(),
            order_update_websocket_url: "wss://test".to_owned(),
            rest_api_base_url: "https://test".to_owned(),
            auth_base_url: "https://test".to_owned(),
            instrument_csv_url: "https://test/csv".to_owned(),
            instrument_csv_fallback_url: "https://test/csv2".to_owned(),
            max_instruments_per_connection: 100,
            max_websocket_connections: 5,
            sandbox_base_url: String::new(),
        },
        InstrumentConfig {
            daily_download_time: "06:30:00".to_owned(),
            csv_cache_directory: "/tmp".to_owned(),
            csv_cache_filename: "test.csv".to_owned(),
            csv_download_timeout_secs: 30,
            build_window_start: "06:00:00".to_owned(),
            build_window_end: "09:15:00".to_owned(),
        },
        Arc::new(SystemHealthStatus::new()),
        Arc::new(runtime),
        registry,
    )
}

/// The Dhan row: verdict, drops.
async fn dhan_row(state: &SharedAppState) -> (&'static str, u64) {
    let axum::Json(resp) = get_feeds_health(State(state.clone())).await;
    let row = resp
        .feeds
        .iter()
        .find(|r| r.feed == "dhan")
        .expect("a Dhan row");
    (row.verdict, row.drops_total)
}

#[tokio::test]
async fn a_frame_shed_and_then_lost_from_the_log_turns_the_card() {
    let state = state();
    assert_eq!(dhan_row(&state).await, ("ok", 0));

    // The live order: the full ring sheds a frame queued for the log, then
    // the log writer fails to write it.
    let fate = FrameFate::<64>::new();
    let seq = 10_u64 << PACKET_INDEX_BITS;
    fate.note_shed(seq, ShedKind::Ring, WsType::LiveFeed);
    assert_eq!(dhan_row(&state).await, ("ok", 0), "the log still has it");
    fate.note_lost(seq, WsType::LiveFeed);

    assert_eq!(dhan_row(&state).await, ("degraded", 1));
}
