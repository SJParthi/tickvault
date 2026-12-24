//! Wave-30 Lane C integration & chaos regression tests:
//! 1. All 13 remaining stateful ILP writers: `set_marker()` / `rewind_to_marker()`
//!    recovers cleanly from a negative/`i64::MIN` timestamp at BOTH `pending == 0`
//!    and `pending == 1` without poisoning subsequent valid `append_*` + `flush()`.
//! 2. `ws_frame_spill::replay_all_with_report_guarded`: off-by-one `*next_kept >= consumed`
//!    and deferred `pending_skips` archiving until after the `restore_failures != 0` gate.
//! 3. Untested `pub fn`s: `drain_recovered_seals_for_replay` and `ws_wal_active_max_bytes`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tickvault_common::config::QuestDbConfig;
use tickvault_common::feed::Feed;
use tickvault_common::feed_blame::BlameClass;
use tickvault_common::ws_event_types::{
    WsEventAuditRow, WsEventKind, WsSubscriptionDetail, WsType,
};
use tickvault_storage::dhan_live_crossverify_persistence::{
    DhanLiveXverifyAuditWriter, DhanLiveXverifyCellFinding, DhanLiveXverifyCellKind,
    DhanLiveXverifyDailyRow, DhanLiveXverifyMissingJudgeable, DhanLiveXverifyOutcome,
    DhanRestTapeRow, ensure_dhan_live_crossverify_tables,
};
use tickvault_storage::expiry_scope_audit_persistence::{ExpiryScopeAuditWriter, ExpiryScopeRow};
use tickvault_storage::feed_episode_audit_persistence::{
    FeedEpisodeAuditRow, FeedEpisodeAuditWriter,
};
use tickvault_storage::feed_gap_audit_persistence::{FeedGapAuditWriter, FeedGapRow};
use tickvault_storage::feed_scoreboard_persistence::{
    CoverageSource, FeedCoverageDailyRow, FeedScoreboardDailyRow, FeedScoreboardWriter,
    ScoreboardOutcome,
};
use tickvault_storage::live_fill_report_persistence::{
    LiveFillReportDailyRow, LiveFillReportDailyWriter,
};
use tickvault_storage::network_rtt_session_persistence::{NetworkRttRow, NetworkRttSessionWriter};
use tickvault_storage::option_contract_1m_rest_persistence::{
    OptionContract1mRestRow, OptionContract1mRestWriter,
};
use tickvault_storage::seal_spill::{SealSpillWriter, SerializedSeal};
use tickvault_storage::seal_writer_task::{
    BootDrainOutcome, MidSessionReplay, SealSink, drain_recovered_seals_for_replay,
};
use tickvault_storage::table_storage_probe::{TableStorageDailyWriter, TableStorageRow};
use tickvault_storage::tf_consistency_audit_persistence::{
    FindingCategory, TfConsistencyAuditWriter, TfConsistencyFinding,
};
use tickvault_storage::tick_conservation_audit_persistence::{
    TickConservationAuditWriter, TickConservationRow,
};
use tickvault_storage::wal_applied_watermark::{
    AppliedSnapshot, AppliedWatermark, REPLAY_REORDER_SLACK_SEQ, UNAPPLIED_BUCKET_SHIFT,
};
use tickvault_storage::ws_connection_daily_persistence::{
    WsConnectionDailyRow, WsConnectionDailyWriter,
};
use tickvault_storage::ws_event_audit_persistence::WsEventAuditWriter;
use tickvault_storage::ws_frame_spill::{
    WAL_REPLAY_RSS_STOP_PCT, WsFrameSpill, confirm_replayed, replay_all_with_report_guarded,
    ws_wal_active_max_bytes,
};
use tickvault_trading::candles::BufferedSeal;

const VALID_TS: i64 = 1_770_000_900_000_000_000;
const VALID_DAY: i64 = 1_769_990_400_000_000_000;

/// Mock QuestDB HTTP server that replies `200 OK` to `/exec` DDL queries and
/// `204 No Content` to `/write` ILP POSTs while recording every posted ILP body.
fn spawn_mock_questdb_http() -> (QuestDbConfig, Arc<Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock questdb");
    let port = listener.local_addr().expect("local addr").port();
    let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_bg = Arc::clone(&bodies);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                break;
            };
            let bodies_conn = Arc::clone(&bodies_bg);
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        for line in hdr.lines() {
                            if let Some(v) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && raw.len() >= end + content_len
                    {
                        break;
                    }
                }
                let req_line = raw
                    .split(|&b| b == b'\n')
                    .next()
                    .map(|l| String::from_utf8_lossy(l).into_owned())
                    .unwrap_or_default();
                if req_line.starts_with("POST ") {
                    if let Some(end) = header_end {
                        let body = String::from_utf8_lossy(&raw[end..]).into_owned();
                        bodies_conn
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(body);
                    }
                    let _ = stream.write_all(
                        b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"ddl\":\"OK\"}\r\n",
                    );
                }
            });
        }
    });
    let cfg = QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: port,
        pg_port: 1,
        ilp_port: 1,
    };
    (cfg, bodies)
}

fn take_bodies(bodies: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    std::mem::take(
        &mut *bodies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

/// Exercises the exact Wave-30 Task 2 contract on any stateful ILP writer:
/// 1. At `pending == 0`: bad append (`i64::MIN`) returns `Err` and leaves
///    `pending == 0`; a following valid append + `flush()` succeeds and posts
///    exactly 1 clean ILP line.
/// 2. At `pending == 1`: valid append #1 (`pending == 1`), bad append
///    (`i64::MIN`) returns `Err` while preserving `pending == 1`, valid
///    append #2 (`pending == 2`), then `flush()` succeeds and posts exactly
///    2 clean ILP lines with zero poisoned fragments.
fn assert_marker_rewind_contract<W>(
    label: &str,
    bodies: &Arc<Mutex<Vec<String>>>,
    mut writer: W,
    pending_fn: impl Fn(&W) -> usize,
    append_bad: impl Fn(&mut W) -> anyhow::Result<()>,
    append_good: impl Fn(&mut W) -> anyhow::Result<()>,
    flush_fn: impl Fn(&mut W) -> anyhow::Result<()>,
    expected_table_prefix: &str,
) {
    // --- Case 1: pending == 0 ---
    assert_eq!(pending_fn(&writer), 0, "{label}: starts empty");
    assert!(
        append_bad(&mut writer).is_err(),
        "{label}: i64::MIN designated timestamp at pending==0 must fail"
    );
    assert_eq!(
        pending_fn(&writer),
        0,
        "{label}: failed append at pending==0 must leave pending==0"
    );
    append_good(&mut writer).expect("valid append after rewind at pending==0 must succeed");
    assert_eq!(
        pending_fn(&writer),
        1,
        "{label}: pending==1 after valid row"
    );
    flush_fn(&mut writer).expect("flush after rewind at pending==0 must succeed");
    assert_eq!(pending_fn(&writer), 0, "{label}: pending==0 after flush");
    let posted_1 = take_bodies(bodies);
    assert_eq!(
        posted_1.len(),
        1,
        "{label}: expected 1 HTTP POST for case 1"
    );
    let lines_1: Vec<&str> = posted_1[0].lines().collect();
    assert_eq!(
        lines_1.len(),
        1,
        "{label}: case 1 must contain exactly 1 clean ILP line, got {:?}",
        posted_1[0]
    );
    assert!(
        lines_1[0].starts_with(expected_table_prefix),
        "{label}: line must start cleanly with {expected_table_prefix}, got {:?}",
        lines_1[0]
    );

    // --- Case 2: pending == 1 ---
    append_good(&mut writer).expect("first valid append for case 2");
    assert_eq!(
        pending_fn(&writer),
        1,
        "{label}: pending==1 before bad append"
    );
    assert!(
        append_bad(&mut writer).is_err(),
        "{label}: i64::MIN designated timestamp at pending==1 must fail"
    );
    assert_eq!(
        pending_fn(&writer),
        1,
        "{label}: failed append at pending==1 must preserve the 1 already-buffered row"
    );
    append_good(&mut writer).expect("second valid append after rewind at pending==1 must succeed");
    assert_eq!(
        pending_fn(&writer),
        2,
        "{label}: pending==2 after second valid row"
    );
    flush_fn(&mut writer).expect("flush after rewind at pending==1 must succeed");
    assert_eq!(
        pending_fn(&writer),
        0,
        "{label}: pending==0 after second flush"
    );
    let posted_2 = take_bodies(bodies);
    assert_eq!(
        posted_2.len(),
        1,
        "{label}: expected 1 HTTP POST for case 2"
    );
    let lines_2: Vec<&str> = posted_2[0].lines().collect();
    assert_eq!(
        lines_2.len(),
        2,
        "{label}: case 2 must contain exactly 2 clean ILP lines, got {:?}",
        posted_2[0]
    );
    for (idx, line) in lines_2.iter().enumerate() {
        assert!(
            line.starts_with(expected_table_prefix),
            "{label}: line {idx} must start cleanly with {expected_table_prefix}, got {line:?}"
        );
    }
}

#[tokio::test]
async fn test_wave30_all_13_stateful_ilp_writers_rewind_cleanly_without_poisoning_buffer() {
    let (cfg, bodies) = spawn_mock_questdb_http();
    // Key the cross-verify tables so DhanLiveXverifyAuditWriter::flush() posts over HTTP.
    assert!(
        ensure_dhan_live_crossverify_tables(&cfg).await,
        "mock /exec must key dhan_live_crossverify tables"
    );

    // 1. ws_event_audit_persistence
    {
        let good = WsEventAuditRow {
            event_ts_ist_nanos: VALID_TS,
            trading_date_ist_nanos: VALID_DAY,
            feed: Feed::Dhan,
            ws_type: WsType::MainFeed,
            connection_index: 0,
            pool_size: 1,
            event_kind: WsEventKind::Connected,
            source: "test".to_owned(),
            reason: "ok".to_owned(),
            dhan_code: 0,
            down_secs: 0,
            attempts: 1,
            market_hours: true,
            subscription: WsSubscriptionDetail::NONE,
        };
        let mut bad = good.clone();
        bad.event_ts_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "ws_event_audit",
            &bodies,
            WsEventAuditWriter::new(&cfg),
            WsEventAuditWriter::pending,
            |w| w.append_row(&bad),
            |w| w.append_row(&good),
            WsEventAuditWriter::flush,
            "ws_event_audit,",
        );
    }

    // 2. ws_connection_daily_persistence
    {
        let good = WsConnectionDailyRow {
            ts_ist_nanos: VALID_TS,
            trading_date_ist_nanos: VALID_DAY,
            feed: "dhan".to_owned(),
            ws_type: "main_feed".to_owned(),
            connection_index: 0,
            pool_size: 1,
            connects: 1,
            reconnects: 0,
            disconnect_events: 0,
            disconnects_market: 0,
            disconnects_off_hours: 0,
            stalls: 0,
            restarts: 0,
            blame_broker: 0,
            blame_ours: 0,
            blame_indeterminate: 0,
            total_down_secs: 0,
            max_down_secs: 0,
            total_attempts: 1,
            max_attempts: 1,
            saw_any_event: true,
            dial_started: true,
            episodes_complete: true,
            still_down: false,
        };
        let mut bad = good.clone();
        bad.ts_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "ws_connection_daily",
            &bodies,
            WsConnectionDailyWriter::new(&cfg),
            WsConnectionDailyWriter::pending,
            |w| w.append_row(&bad),
            |w| w.append_row(&good),
            WsConnectionDailyWriter::flush,
            "ws_connection_daily,",
        );
    }

    // 3. feed_gap_audit_persistence
    {
        let good = FeedGapRow {
            gap_start_ist_nanos: VALID_TS,
            gap_end_ist_nanos: VALID_TS + 5_000_000_000,
            feed: Feed::Dhan,
            ws_type: WsType::MainFeed,
            connection_index: 0,
            reason: "disconnect",
            dhan_code: 0,
            instruments_held: 10,
            attempts: 1,
            open_at_shutdown: false,
            silent_secs: None,
        };
        let mut bad = good;
        bad.gap_start_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "feed_gap_audit",
            &bodies,
            FeedGapAuditWriter::new(&cfg),
            FeedGapAuditWriter::pending,
            |w| w.append_row(&bad),
            |w| w.append_row(&good),
            FeedGapAuditWriter::flush,
            "feed_gap_audit,",
        );
    }

    // 4. feed_episode_audit_persistence
    {
        let good = FeedEpisodeAuditRow {
            ts_ist_nanos: VALID_TS,
            trading_date_ist_nanos: VALID_DAY,
            feed: "dhan".to_owned(),
            ws_type: "main_feed".to_owned(),
            connection_index: 0,
            episode_kind: "disconnect",
            blame: BlameClass::Broker,
            blame_reason: "peer_reset",
            source: "ws".to_owned(),
            dhan_code: 807,
            detector: "watchdog",
            down_secs: 2,
            market_hours: true,
            evidence: "ok".to_owned(),
            run_partial: false,
        };
        let mut bad = good.clone();
        bad.ts_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "feed_episode_audit",
            &bodies,
            FeedEpisodeAuditWriter::new(&cfg),
            FeedEpisodeAuditWriter::pending,
            |w| w.append_row(&bad),
            |w| w.append_row(&good),
            FeedEpisodeAuditWriter::flush,
            "feed_episode_audit,",
        );
    }

    // 5a. feed_scoreboard_persistence (append_daily_row)
    {
        let good = FeedScoreboardDailyRow {
            ts_ist_nanos: VALID_TS,
            trading_date_ist_nanos: VALID_DAY,
            feed: "dhan",
            ticks_captured: 100,
            instruments_seen: 10,
            mapped_instruments: 10,
            unmapped_instruments: 0,
            covered_instrument_minutes: 100,
            unique_win_minutes: 0,
            both_minutes: 100,
            lag_p50_ms: 1,
            lag_p99_ms: 5,
            lag_max_ms: 10,
            lag_samples: 100,
            lag_floor_ms: 0,
            disconnects_market: 0,
            disconnects_off_hours: 0,
            reconnects: 0,
            stalls: 0,
            blame_broker: 0,
            blame_ours: 0,
            blame_indeterminate: 0,
            restarts_detected: 0,
            streaming_minutes: 375,
            session_minutes: 375,
            uptime_pct: 100.0,
            partial_coverage: false,
            coverage_source: CoverageSource::InMemory,
            outcome: ScoreboardOutcome::Complete,
        };
        let mut bad = good.clone();
        bad.ts_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "feed_scoreboard_daily",
            &bodies,
            FeedScoreboardWriter::new(&cfg),
            FeedScoreboardWriter::pending,
            |w| w.append_daily_row(&bad),
            |w| w.append_daily_row(&good),
            FeedScoreboardWriter::flush,
            "feed_scoreboard_daily,",
        );
    }

    // 5b. feed_scoreboard_persistence (append_coverage_row)
    {
        let good = FeedCoverageDailyRow {
            ts_ist_nanos: VALID_TS,
            trading_date_ist_nanos: VALID_DAY,
            security_id: 1333,
            exchange_segment: "NSE_EQ".to_owned(),
            feed: "dhan".to_owned(),
            symbol_name: "HDFCBANK".to_owned(),
            dhan_minutes: 375,
            groww_minutes: 375,
            dhan_only_minutes: 0,
            groww_only_minutes: 0,
            both_minutes: 375,
            mapped: true,
            partial_coverage: false,
        };
        let mut bad = good.clone();
        bad.ts_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "feed_coverage_daily",
            &bodies,
            FeedScoreboardWriter::new(&cfg),
            FeedScoreboardWriter::pending,
            |w| w.append_coverage_row(&bad),
            |w| w.append_coverage_row(&good),
            FeedScoreboardWriter::flush,
            "feed_coverage_daily,",
        );
    }

    // 6. expiry_scope_audit_persistence
    {
        let good = ExpiryScopeRow {
            checked_at_ist_nanos: VALID_TS,
            day_ist_nanos: VALID_DAY,
            feed: Feed::Dhan,
            verdict: "ok",
            reason: "clean",
            rows_read: 10,
            contracts_checked: 10,
            off_expiry: 0,
            expired: 0,
            unlabelled: 0,
            unknown_underlying: 0,
            malformed_labels: 0,
            label_mismatch: 0,
            unresolved: 0,
            subscribe_refused: 0,
            sample_offender: String::new(),
            clock: Default::default(),
        };
        let mut bad = good.clone();
        bad.checked_at_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "expiry_scope_audit",
            &bodies,
            ExpiryScopeAuditWriter::new(&cfg),
            ExpiryScopeAuditWriter::pending,
            |w| w.append_row(&bad),
            |w| w.append_row(&good),
            ExpiryScopeAuditWriter::flush,
            "expiry_scope_audit,",
        );
    }

    // 7. live_fill_report_persistence
    {
        let good = LiveFillReportDailyRow {
            reported_at_ist_nanos: VALID_TS,
            day_ist_nanos: VALID_DAY,
            feed: "dhan",
            status: "ok",
            light: "green",
            orders: 1,
            filled: 1,
            partial: 0,
            unfilled: 0,
            skipped: 0,
            rejected: 0,
            worse_than_worst: 0,
            better_than_worst: 0,
            recheck_skipped: 0,
            p99_decision_to_sent_us: 100,
            p99_feed_lag_us: 200,
            max_api_rtt_us: 300,
            s3_uploaded: true,
        };
        let mut bad = good;
        bad.day_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "live_fill_report_daily",
            &bodies,
            LiveFillReportDailyWriter::new(&cfg),
            LiveFillReportDailyWriter::pending,
            |w| w.append_row(&bad),
            |w| w.append_row(&good),
            LiveFillReportDailyWriter::flush,
            "live_fill_report_daily,",
        );
    }

    // 8. network_rtt_session_persistence
    {
        let good = NetworkRttRow {
            attempt_at_ist_nanos: VALID_TS,
            feed: Feed::Dhan,
            host: "api.dhan.co".to_owned(),
            sample_idx: 0,
            tcp_connect_us: Some(500),
            tls_handshake_us: Some(900),
            total_us: 1400,
            ok: true,
            error: None,
        };
        let mut bad = good.clone();
        bad.attempt_at_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "network_rtt_session",
            &bodies,
            NetworkRttSessionWriter::new(&cfg),
            NetworkRttSessionWriter::pending,
            |w| w.append_row(&bad),
            |w| w.append_row(&good),
            NetworkRttSessionWriter::flush,
            "network_rtt_session,",
        );
    }

    // 9. tick_conservation_audit_persistence
    {
        let good = TickConservationRow {
            checked_at_ist_nanos: VALID_TS,
            day_ist_nanos: VALID_DAY,
            feed: Feed::Dhan,
            verdict: "ok",
            reason: "balanced",
            accepted_rows: 100,
            db_tick_rows: 100,
            not_landed_rows: 0,
            count_reads: 1,
            process_start_ist_nanos: VALID_DAY,
            decode: Default::default(),
        };
        let mut bad = good;
        bad.checked_at_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "tick_conservation_audit",
            &bodies,
            TickConservationAuditWriter::new(&cfg),
            TickConservationAuditWriter::pending,
            |w| w.append_row(&bad),
            |w| w.append_row(&good),
            TickConservationAuditWriter::flush,
            "tick_conservation_audit,",
        );
    }

    // 10. table_storage_probe
    {
        let good = TableStorageRow {
            ts_ist_nanos: VALID_TS,
            trading_date_ist_nanos: VALID_DAY,
            table_name: "ticks".to_owned(),
            disk_bytes: 1024,
            partition_count: 1,
            row_count: 10,
            measured: true,
        };
        let mut bad = good.clone();
        bad.ts_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "table_storage_daily",
            &bodies,
            TableStorageDailyWriter::new(&cfg),
            TableStorageDailyWriter::pending,
            |w| w.append_row(&bad),
            |w| w.append_row(&good),
            TableStorageDailyWriter::flush,
            "table_storage_daily,",
        );
    }

    // 11a. dhan_live_crossverify_persistence (append_cell)
    {
        let good = DhanLiveXverifyCellFinding {
            run_ts_ist_nanos: VALID_TS,
            trading_date_ist_nanos: VALID_DAY,
            security_id: 1333,
            segment: "NSE_EQ".to_owned(),
            minute_ts_ist_nanos: VALID_TS,
            kind: DhanLiveXverifyCellKind::Diverged,
            field: "close",
            live_value: 100.0,
            rest_value: 100.5,
            live_volume: 10,
            rest_volume: 10,
            diff_paise: 50,
        };
        let mut bad = good.clone();
        bad.run_ts_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "dhan_live_xverify_cell",
            &bodies,
            DhanLiveXverifyAuditWriter::new(&cfg),
            DhanLiveXverifyAuditWriter::pending,
            |w| w.append_cell(&bad, VALID_TS),
            |w| w.append_cell(&good, VALID_TS),
            DhanLiveXverifyAuditWriter::flush,
            "dhan_live_crossverify_cell_audit,",
        );
    }

    // 11b. dhan_live_crossverify_persistence (append_rest_tape)
    {
        let good = DhanRestTapeRow {
            minute_ts_ist_nanos: VALID_TS,
            trading_date_ist_nanos: VALID_DAY,
            security_id: 1333,
            segment: "NSE_EQ".to_owned(),
            instrument: "EQUITY".to_owned(),
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.5,
            volume: 100,
            fetched_at_nanos: VALID_TS,
        };
        let mut bad = good.clone();
        bad.minute_ts_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "dhan_rest_1m_tape",
            &bodies,
            DhanLiveXverifyAuditWriter::new(&cfg),
            DhanLiveXverifyAuditWriter::pending,
            |w| w.append_rest_tape(&bad),
            |w| w.append_rest_tape(&good),
            DhanLiveXverifyAuditWriter::flush,
            "dhan_rest_1m_tape,",
        );
    }

    // 11c. dhan_live_crossverify_persistence (append_daily)
    {
        let good = DhanLiveXverifyDailyRow {
            run_ts_ist_nanos: VALID_TS,
            trading_date_ist_nanos: VALID_DAY,
            instruments: 1,
            minutes_compared: 1,
            cells_diverged: 0,
            missing_live: 0,
            missing_live_traded: 0,
            missing_live_zero_volume: 0,
            missing_rest: 0,
            tail_unsealed: 0,
            out_of_session: 0,
            noise_p50_paise: 0,
            noise_p95_paise: 0,
            noise_max_paise: 0,
            tolerance_paise: 5,
            outcome: DhanLiveXverifyOutcome::Clean,
            late_excused: 0,
            missing_live_unjudged: 0,
            missing_judgeable: DhanLiveXverifyMissingJudgeable::Judged,
            attempt_at_ist_nanos: VALID_TS,
            run_complete: true,
            missing_minutes_would_page: false,
            planned_instrument_minutes: 1,
            covered_instrument_minutes: 1,
            coverage_known: true,
            cells_boundary_consistent: 0,
            cells_close_within_bar: 0,
            cells_unexplained: 0,
            cells_unexplained_open: 0,
            cells_unexplained_high: 0,
            cells_unexplained_low: 0,
            cells_unexplained_close: 0,
            index_missing_rest_closing: 0,
            volume_cells: 0,
            volume_exact: 0,
            volume_capture_p50_pct: 0,
            volume_capture_p05_pct: 0,
            volume_capture_min_pct: 0,
        };
        let mut bad = good.clone();
        bad.run_ts_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "dhan_live_xverify_daily",
            &bodies,
            DhanLiveXverifyAuditWriter::new(&cfg),
            DhanLiveXverifyAuditWriter::pending,
            |w| w.append_daily(&bad),
            |w| w.append_daily(&good),
            DhanLiveXverifyAuditWriter::flush,
            "dhan_live_crossverify_daily,",
        );
    }

    // 12. option_contract_1m_rest_persistence
    {
        let good = OptionContract1mRestRow {
            ts_ist_nanos: VALID_TS,
            trading_date_ist_nanos: VALID_DAY,
            security_id: 55001,
            exchange_segment: "NSE_FNO",
            underlying_symbol: "NIFTY",
            leg: "CE",
            groww_symbol: "NSE-NIFTY-28Jan27-24000-CE".to_owned(),
            expiry_ist_nanos: VALID_DAY,
            strike: 24000.0,
            open: 120.0,
            high: 125.0,
            low: 118.0,
            close: 122.0,
            volume: 500,
            oi: 1000,
            close_to_data_ms: 250,
            fetched_at_ist_nanos: VALID_TS,
            underlying_spot: 24050.0,
            moneyness: "ITM",
        };
        let mut bad = good.clone();
        bad.ts_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "option_contract_1m_rest",
            &bodies,
            OptionContract1mRestWriter::new(&cfg),
            OptionContract1mRestWriter::pending,
            |w| w.append_row(&bad),
            |w| w.append_row(&good),
            OptionContract1mRestWriter::flush,
            "rest_option_contract_1m,",
        );
    }

    // 13. tf_consistency_audit_persistence
    {
        let good = TfConsistencyFinding {
            run_ts_ist_nanos: VALID_TS,
            trading_date_ist_nanos: VALID_DAY,
            feed: "dhan",
            security_id: 1333,
            segment: "NSE_EQ".to_owned(),
            tf: "5m",
            bucket_ts_ist_nanos: VALID_TS,
            category: FindingCategory::Mismatch,
            field: "close",
            stored_value: 100.0,
            recomputed_value: 101.0,
            stored_volume: 10,
            recomputed_volume: 10,
            one_m_rows: 5,
        };
        let mut bad = good.clone();
        bad.run_ts_ist_nanos = i64::MIN;
        assert_marker_rewind_contract(
            "tf_consistency_audit",
            &bodies,
            TfConsistencyAuditWriter::new(&cfg),
            TfConsistencyAuditWriter::pending,
            |w| w.append_finding(&bad),
            |w| w.append_finding(&good),
            TfConsistencyAuditWriter::flush,
            "tf_consistency_audit,",
        );
    }
}

fn fresh_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("tv-wave30-{tag}-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Writes one standalone `.wal` segment file into `dest_dir` under `file_name`
/// containing one valid V4 frame per entry in `frame_seqs`.
fn create_wal_segment_seqs(dest_dir: &Path, file_name: &str, frame_seqs: &[u64]) -> PathBuf {
    let first = frame_seqs.first().copied().unwrap_or(0);
    let scratch = fresh_temp_dir(&format!("seg-{first}"));
    let spill = WsFrameSpill::new(&scratch).expect("spill writer");
    for &seq in frame_seqs {
        let _ = spill.append_with_seq(
            tickvault_storage::ws_frame_spill::WsType::LiveFeed,
            Bytes::from_static(&[1u8; 32]),
            seq,
        );
    }
    let _ = spill.shutdown(Duration::from_secs(5));
    let created = std::fs::read_dir(&scratch)
        .expect("read scratch")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "wal"))
        .expect("one wal segment written");
    std::fs::create_dir_all(dest_dir).expect("dest dir");
    let dest = dest_dir.join(file_name);
    std::fs::copy(&created, &dest).expect("copy segment");
    let _ = std::fs::remove_dir_all(&scratch);
    dest
}

fn create_wal_segment(dest_dir: &Path, file_name: &str, frame_seq: u64) -> PathBuf {
    create_wal_segment_seqs(dest_dir, file_name, &[frame_seq])
}

fn list_wal_names(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "wal"))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// Wave-30 Task 9a: when `pending_skips` records `(S1, next_kept = 1)` between
/// `K0` (index 0) and `K1` (index 1), and the budget stops after consuming only
/// `K0` (`consumed == 1`), `S1` MUST NOT be archived (`*next_kept >= consumed`)
/// so the next replay pass still observes the gap before `K1`.
#[test]
fn test_wave30_replay_skips_off_by_one_preserves_gap_before_deferred_kept_segment() {
    let dir = fresh_temp_dir("task9-off-by-one");
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos() as u64;
    let bucket = 1u64 << UNAPPLIED_BUCKET_SHIFT;
    let slack = REPLAY_REORDER_SLACK_SEQ;
    // Three segments in DISTINCT 2^38-ns buckets well below `now_ns`:
    //   K0: unapplied (marked explicitly unapplied in its own bucket)
    //   S1: applied (hi = k1_first - 1 <= hwm - slack, no unapplied bucket overlap)
    //   K1: last segment (starts at k1_first below hwm, carries a live frame above hwm)
    let k0_seq = now_ns - 10 * bucket;
    let s1_seq = now_ns - 6 * bucket;
    let k1_first = now_ns - 2 * bucket;
    let hwm = now_ns - bucket;
    let k1_live = now_ns - 10 * slack;

    create_wal_segment(&dir, "ws-frames-00000000000000000010.wal", k0_seq);
    create_wal_segment(&dir, "ws-frames-00000000000000000020.wal", s1_seq);
    create_wal_segment_seqs(
        &dir,
        "ws-frames-00000000000000000030.wal",
        &[k1_first, k1_live],
    );

    let wm = AppliedWatermark::new();
    wm.bind(&dir);
    wm.seed(&AppliedSnapshot {
        hwm_ticks: hwm,
        hwm_depth: hwm,
        ..AppliedSnapshot::default()
    });
    // Mark K0's bucket unapplied so K0 is kept (idx 0), S1 is skipped (next_kept = 1),
    // and K1 is kept (idx 1, because it is the last segment).
    wm.note_unapplied(k0_seq);
    wm.persist_now();

    // Budget = 1 byte: consumes only K0 (`consumed == 1`) and defers K1 (idx 1).
    let pass1 = replay_all_with_report_guarded(&dir, 1, || None, None, WAL_REPLAY_RSS_STOP_PCT)
        .expect("pass 1");
    assert_eq!(pass1.frames.len(), 1, "only K0 consumed in pass 1");
    assert_eq!(pass1.frames[0].frame_seq, k0_seq);
    assert!(
        list_wal_names(&dir.join("archive")).is_empty(),
        "S1 (next_kept=1 == consumed=1) must NOT be archived before K1 is consumed"
    );
    assert!(
        dir.join("ws-frames-00000000000000000020.wal").exists(),
        "S1 must remain in live WAL dir so pass 2 still detects the gap before K1"
    );

    confirm_replayed(&dir);
    // Pass 2 consumes K1 and must observe `leading_gap == true` because S1 was preserved!
    let pass2 =
        replay_all_with_report_guarded(&dir, usize::MAX, || None, None, WAL_REPLAY_RSS_STOP_PCT)
            .expect("pass 2");
    assert_eq!(pass2.frames.len(), 1, "K1 live frame consumed in pass 2");
    assert_eq!(pass2.frames[0].frame_seq, k1_live);
    assert!(
        pass2.leading_gap,
        "pass 2 must see leading_gap=true because S1 stayed until K1 was consumed"
    );
    assert!(
        pass2.frames[0].after_gap,
        "K1's first emitted frame must carry after_gap=true"
    );
    assert_eq!(
        list_wal_names(&dir.join("archive")),
        vec![
            "ws-frames-00000000000000000010.wal".to_owned(),
            "ws-frames-00000000000000000020.wal".to_owned(),
        ],
        "S1 is archived only once K1 is actually consumed"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Wave-30 Task 9b: when restoring a deferred staged segment fails
/// (`restore_failures != 0`), `replay_all_with_report_guarded` must bail BEFORE
/// archiving any `pending_skips` segment (even ones before `consumed`).
#[test]
fn test_wave30_replay_defers_skip_archiving_until_after_restore_failures_gate() {
    let dir = fresh_temp_dir("task9-defer-archive");
    let replaying = dir.join("replaying");
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos() as u64;
    let slack = REPLAY_REORDER_SLACK_SEQ;

    // Pre-stage [S0 (applied, hi = k0_first - 1 <= hwm - slack, next_kept = 0),
    // K0 (kept, emits live frame k0_live > hwm so bytes_held >= 1 stops the pass),
    // K1 (deferred in replaying/, idx = 1)] in `replaying/`.
    let s0_seq = now_ns - 800 * slack;
    let k0_first = now_ns - 550 * slack;
    let hwm = now_ns - 500 * slack;
    let k0_live = now_ns - 200 * slack;
    let k1_seq = now_ns - 100 * slack;

    let s0_name = "ws-frames-00000000000000000010.wal";
    let k0_name = "ws-frames-00000000000000000020.wal";
    let k1_name = "ws-frames-00000000000000000030.wal";
    create_wal_segment(&replaying, s0_name, s0_seq);
    create_wal_segment_seqs(&replaying, k0_name, &[k0_first, k0_live]);
    create_wal_segment(&replaying, k1_name, k1_seq);

    let wm = AppliedWatermark::new();
    wm.bind(&dir);
    wm.seed(&AppliedSnapshot {
        hwm_ticks: hwm,
        hwm_depth: hwm,
        ..AppliedSnapshot::default()
    });
    wm.persist_now();

    // Obstruct K1's live restore destination with a directory so restoring
    // deferred K1 from `replaying/` fails (`restore_failures == 1`).
    let obstruction = dir.join(k1_name);
    std::fs::create_dir(&obstruction).expect("obstruction dir");

    let err = replay_all_with_report_guarded(&dir, 1, || None, None, WAL_REPLAY_RSS_STOP_PCT)
        .expect_err("restore failure must bail the replay pass");
    assert!(
        err.to_string().contains("could not be restored"),
        "unexpected error: {err}"
    );
    assert!(
        list_wal_names(&dir.join("archive")).is_empty(),
        "S0 (next_kept=0 < consumed=1) must NOT be archived when restore_failures != 0"
    );
    assert!(
        replaying.join(s0_name).exists(),
        "S0 must remain untouched in replaying/ for the retry pass"
    );

    // Clear the obstruction; the retry pass succeeds and archives S0 cleanly.
    std::fs::remove_dir(&obstruction).expect("remove obstruction");
    let retry =
        replay_all_with_report_guarded(&dir, usize::MAX, || None, None, WAL_REPLAY_RSS_STOP_PCT)
            .expect("retry succeeds");
    assert_eq!(
        retry.frames.iter().map(|f| f.frame_seq).collect::<Vec<_>>(),
        vec![k0_live, k1_seq]
    );
    assert_eq!(
        list_wal_names(&dir.join("archive")),
        vec![s0_name.to_owned()],
        "S0 is archived once the pass succeeds with zero restore failures"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Wave-30 Task 14: test `drain_recovered_seals_for_replay` on both empty
/// directories and populated spill files.
#[test]
fn test_wave30_drain_recovered_seals_for_replay_recovers_and_archives() {
    #[derive(Default)]
    struct RecordingSink {
        staged: Vec<u64>,
        flushed: Vec<u64>,
    }
    impl SealSink for RecordingSink {
        fn append_seal(&mut self, seal: &BufferedSeal) -> anyhow::Result<()> {
            self.staged.push(seal.security_id);
            Ok(())
        }
        fn flush(&mut self) -> anyhow::Result<()> {
            self.flushed.append(&mut self.staged);
            Ok(())
        }
        fn discard_pending(&mut self) {
            self.staged.clear();
        }
    }

    let root = fresh_temp_dir("task14-drain-replay");
    let spill_dir = root.join("spill");
    let dlq_dir = root.join("dlq");
    std::fs::create_dir_all(&spill_dir).expect("spill dir");
    std::fs::create_dir_all(&dlq_dir).expect("dlq dir");

    // 1. Empty directory -> default BootDrainOutcome.
    let mut sink = RecordingSink::default();
    let mut replay = MidSessionReplay::default();
    let empty_out =
        drain_recovered_seals_for_replay(&mut sink, &spill_dir, &dlq_dir, 64, &mut replay);
    assert_eq!(empty_out, BootDrainOutcome::default());
    assert!(sink.flushed.is_empty());

    // 2. Populated spill file -> recovers, re-ingests, and archives all 3 seals.
    let writer = SealSpillWriter::with_spill_dir_for_test(spill_dir.clone());
    let now_secs = 1_770_000_900;
    for sid in [101u64, 102, 103] {
        let seal = SerializedSeal {
            security_id: sid,
            exchange_segment_code: 1,
            tf_ordinal: 0,
            feed: Feed::Dhan,
            bucket_start_ist_secs: 1_770_000_900,
            tick_count: 5,
            volume: 100,
            bucket_start_cumulative: 100,
            oi: 0,
            open: 100.0,
            high: 105.0,
            low: 99.0,
            close: 102.0,
            close_pct_from_prev_day: 0.5,
            bucket_open_prev_close: 101.5,
            total_buy_qty: 60,
            total_sell_qty: 40,
            open_pct: 0.1,
            change_pct: 0.5,
            open_gap_pct: 0.0,
        };
        writer.append_seal(&seal, now_secs).expect("append seal");
    }

    let outcome =
        drain_recovered_seals_for_replay(&mut sink, &spill_dir, &dlq_dir, 64, &mut replay);
    assert_eq!(outcome.seals_recovered, 3);
    assert_eq!(outcome.seals_reingested, 3);
    assert_eq!(outcome.files_staged, 1);
    assert_eq!(outcome.files_archived, 1);
    assert_eq!(outcome.seals_left_pending, 0);
    assert_eq!(sink.flushed, vec![101, 102, 103]);
    let _ = std::fs::remove_dir_all(&root);
}

/// Wave-30 Task 14: test `ws_wal_active_max_bytes` ancestor probe, 8 GiB floor,
/// and cached idempotence.
#[test]
fn test_wave30_ws_wal_active_max_bytes_respects_floor_and_caches() {
    const EIGHT_GIB: u64 = 8 * 1024 * 1024 * 1024;
    let nonexistent = std::env::temp_dir()
        .join("tv-wave30-nonexistent-parent")
        .join("deep-child-wal");
    let first = ws_wal_active_max_bytes(&nonexistent);
    let second = ws_wal_active_max_bytes(std::env::temp_dir());
    assert!(
        first >= EIGHT_GIB,
        "active WAL ceiling must be at least 8 GiB, got {first}"
    );
    assert_eq!(
        first, second,
        "resolved OnceLock ceiling must be idempotent across calls"
    );
}

/// Wave-30 hostile review fix (Finding 2): a clean replay pass in `wal_dir_A`
/// must NEVER suppress cleaning `wal_dir_B`'s existing `replay_read_failures.tvrf`
/// when `wal_dir_B/seg.wal` subsequently reads cleanly.
#[test]
fn test_wave30_replay_clean_wal_dir_a_still_cleans_wal_dir_b_read_failure_book() {
    let dir_a = fresh_temp_dir("hostile-f2-dir-a");
    let dir_b = fresh_temp_dir("hostile-f2-dir-b");
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos() as u64;

    let seg_a = "ws-frames-00000000000000000101.wal";
    let seg_b = "ws-frames-00000000000000000102.wal";
    create_wal_segment(&dir_a, seg_a, now_ns - 10_000);
    create_wal_segment(&dir_b, seg_b, now_ns - 5_000);

    // Pre-populate dir_b's on-disk book with 2 prior boot failures for seg_b.
    let book_b = dir_b.join(tickvault_storage::ws_frame_spill::READ_FAILURE_BOOK_FILE);
    std::fs::write(&book_b, format!("2 {seg_b}\n")).expect("seed dir_b book");
    assert!(book_b.exists());

    // 1. Clean replay pass on dir_a (no book file in dir_a).
    let pass_a =
        replay_all_with_report_guarded(&dir_a, usize::MAX, || None, None, WAL_REPLAY_RSS_STOP_PCT)
            .expect("dir_a replay");
    assert_eq!(pass_a.frames.len(), 1);
    assert_eq!(pass_a.read_failed_segments, 0);

    // 2. Replay pass on dir_b reads seg_b cleanly and MUST clean dir_b's book.
    let pass_b =
        replay_all_with_report_guarded(&dir_b, usize::MAX, || None, None, WAL_REPLAY_RSS_STOP_PCT)
            .expect("dir_b replay");
    assert_eq!(pass_b.frames.len(), 1);
    assert_eq!(pass_b.read_failed_segments, 0);
    assert!(
        !book_b.exists(),
        "wal_dir_B's replay_read_failures.tvrf must be removed after seg_b reads cleanly"
    );

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

/// Wave-30 hostile review fix (Finding 5): when skipped segment `S1` sits in
/// `replaying/` immediately before kept segment `K1` (`next_kept = 1`), and
/// `K1` fails to read with a transient I/O error below the retry cap
/// (`read_failed[1] == true`, `consumed == 2`), `S1` must be restored to the
/// live WAL dir and NOT archived so the retry pass when `K1` recovers still
/// reports `leading_gap == true` and `after_gap == true`.
#[test]
fn test_wave30_replay_read_failed_kept_segment_preserves_preceding_skip_gap() {
    let dir = fresh_temp_dir("hostile-f5-read-failed-skip");
    let replaying = dir.join("replaying");
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos() as u64;
    let bucket = 1u64 << UNAPPLIED_BUCKET_SHIFT;
    let slack = REPLAY_REORDER_SLACK_SEQ;

    let k0_seq = now_ns - 10 * bucket;
    let s1_seq = now_ns - 6 * bucket;
    let k1_first = now_ns - 2 * bucket;
    let hwm = now_ns - bucket;
    let k1_live = now_ns - 10 * slack;

    let k0_name = "ws-frames-00000000000000000201.wal";
    let s1_name = "ws-frames-00000000000000000202.wal";
    let k1_name = "ws-frames-00000000000000000203.wal";
    create_wal_segment(&replaying, k0_name, k0_seq);
    create_wal_segment(&replaying, s1_name, s1_seq);
    let k1_path = create_wal_segment_seqs(&dir, k1_name, &[k1_first, k1_live]);
    let k1_bytes = std::fs::read(&k1_path).expect("read K1 backup bytes");

    let wm = AppliedWatermark::new();
    wm.bind(&dir);
    wm.seed(&AppliedSnapshot {
        hwm_ticks: hwm,
        hwm_depth: hwm,
        ..AppliedSnapshot::default()
    });
    // Keep K0 (idx 0), skip S1 (next_kept = 1), keep K1 (idx 1, last segment).
    wm.note_unapplied(k0_seq);
    wm.persist_now();

    // Inject a transient I/O error on K1 right after K0 is consumed (so K1's
    // header was readable during the skip scan, making S1 skipped with
    // `next_kept = 1`, and then K1 hits EISDIR during `replay_segment_core`).
    let k1_for_probe = k1_path.clone();
    let pass1 = replay_all_with_report_guarded(
        &dir,
        usize::MAX,
        move || {
            if k1_for_probe.is_file() {
                std::fs::remove_file(&k1_for_probe).expect("remove K1 file");
                std::fs::create_dir(&k1_for_probe).expect("replace K1 with dir for EISDIR");
            }
            None
        },
        None,
        WAL_REPLAY_RSS_STOP_PCT,
    )
    .expect("pass 1");
    assert_eq!(pass1.frames.len(), 1, "only K0 frame replayed in pass 1");
    assert_eq!(pass1.frames[0].frame_seq, k0_seq);
    assert_eq!(
        pass1.read_failed_segments, 1,
        "K1 must be recorded as read-failed below retry cap"
    );
    assert!(
        list_wal_names(&dir.join("archive")).is_empty(),
        "S1 (next_kept=1, read_failed[1]=true) must NOT be archived"
    );
    assert!(
        dir.join(s1_name).is_file() && !replaying.join(s1_name).exists(),
        "staged S1 must be restored from replaying/ back to live WAL dir"
    );

    // Confirm K0, restore K1's valid segment file, and run pass 2.
    confirm_replayed(&dir);
    std::fs::remove_dir(&k1_path).expect("remove EISDIR stub");
    std::fs::write(&k1_path, &k1_bytes).expect("restore K1 file");

    let pass2 =
        replay_all_with_report_guarded(&dir, usize::MAX, || None, None, WAL_REPLAY_RSS_STOP_PCT)
            .expect("pass 2");
    assert_eq!(pass2.frames.len(), 1, "K1 live frame replayed in pass 2");
    assert_eq!(pass2.frames[0].frame_seq, k1_live);
    assert!(
        pass2.leading_gap,
        "pass 2 must report leading_gap=true because S1 was preserved until K1 was read"
    );
    assert!(
        pass2.frames[0].after_gap,
        "K1's first emitted frame must carry after_gap=true"
    );
    assert_eq!(
        list_wal_names(&dir.join("archive")),
        vec![k0_name.to_owned(), s1_name.to_owned()],
        "S1 is archived only after K1 is actually read"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
