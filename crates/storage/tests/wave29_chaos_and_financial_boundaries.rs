//! Wave-29 storage chaos regression tests (H1, H2, H3, H6, M1, M2, M3, M4) and
//! financial boundary tests closing all `NO_TEST` / `NO_BOUNDARY` gaps in
//! `crates/storage/`.
//!
//! Every financial boundary test uses sync `#[test]` with
//! `fn test_<exact_fn_name>_boundary_<case>()` on the exact next line so
//! `.claude/hooks/financial-test-guard.sh` verifies coverage cleanly.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tickvault_common::broker_order_events::{OrderUpdateEventRecord, PositionUpdateEventRecord};
use tickvault_common::config::QuestDbConfig;
use tickvault_common::feed::Feed;
use tickvault_common::types::ExchangeSegment;
use tickvault_common::ws_event_types::{
    WsEventAuditRow, WsEventKind, WsSubscriptionDetail, WsType,
};
use tickvault_trading::candles::TF_COUNT;

use tickvault_storage::candle_contract_labels::{
    CandleContractLabels, candle_contract_labels, candle_contract_labels_generation,
    publish_candle_contract_labels, publish_candle_contract_labels_if_empty,
};
use tickvault_storage::cas_persistence::{cas_f32_price, cas_f64_price};
use tickvault_storage::cas_session_audit_persistence::CasSessionAuditRow;
use tickvault_storage::day_repair_audit_persistence::{
    DayRepairAuditRow, DayRepairAuditWriter, DayRepairOutcome, DayRepairStep,
};
use tickvault_storage::dhan_live_crossverify_persistence::{
    DhanLiveXverifyAuditWriter, DhanLiveXverifyCellFinding, DhanLiveXverifyCellKind,
    DhanRestTapeRow, ensure_dhan_live_crossverify_tables,
};
use tickvault_storage::expiry_scope_audit_persistence::ExpiryScopeRow;
use tickvault_storage::feed_gap_audit_persistence::{FeedGapAuditWriter, FeedGapRow};
use tickvault_storage::feed_scoreboard_persistence::{
    CoverageSource, FeedScoreboardDailyRow, FeedScoreboardWriter, ScoreboardOutcome,
};
use tickvault_storage::ilp_overflow::MAX_PENDING_ROWS;
use tickvault_storage::index_constituency_persistence::{
    IndexConstituencyRow, append_index_constituency_rows,
};
use tickvault_storage::live_fill_report_persistence::{
    DEDUP_KEY_LIVE_FILL_REPORT_DAILY, LiveFillReportDailyRow, ensure_live_fill_report_daily_table,
    live_fill_report_daily_create_ddl, live_fill_report_daily_ddl_statements,
};
use tickvault_storage::live_order_events_persistence::{
    DEDUP_KEY_LIVE_ORDER_EVENTS, LIVE_ORDER_EVENTS_FEED_DHAN, LiveOrderEvent, LiveOrderEventKind,
    LiveOrderMode, LiveOrderSide, ensure_live_order_events_table, live_order_events_create_ddl,
    live_order_events_ensure_statements, write_csv_record,
};
use tickvault_storage::network_rtt_session_persistence::NetworkRttRow;
use tickvault_storage::option_contract_1m_rest_persistence::{
    OptionContract1mRestRow, OptionContract1mRestWriter,
};
use tickvault_storage::order_audit_persistence::{
    DEDUP_KEY_ORDER_AUDIT, ensure_order_audit_table, order_audit_create_ddl,
};
use tickvault_storage::order_leg_pnl_persistence::{
    DEDUP_KEY_ORDER_LEG_PNL, OrderLegPnlRecord, OrderLegPnlWriter, ensure_order_leg_pnl_table,
    order_leg_pnl_create_ddl,
};
use tickvault_storage::order_update_events_persistence::{
    DEDUP_KEY_ORDER_UPDATE_EVENTS, OrderUpdateEventsWriter, ensure_order_update_events_table,
    order_update_events_create_ddl,
};
use tickvault_storage::partition_archive::daily_export::{archiver_export_order, export_order_by};
use tickvault_storage::pnl_audit_persistence::{
    DEDUP_KEY_PNL_AUDIT, ensure_pnl_audit_table, pnl_audit_create_ddl,
};
use tickvault_storage::position_update_events_persistence::{
    DEDUP_KEY_POSITION_UPDATE_EVENTS, PositionUpdateEventsWriter,
    ensure_position_update_events_table, position_update_events_create_ddl,
};
use tickvault_storage::seal_dlq::dlq_bytes_at;
use tickvault_storage::shadow_candle_writer::count_nonfinite_candle_floats;
use tickvault_storage::shadow_persistence::{
    DEDUP_KEY_CANDLES, candle_table_names, drop_legacy_candle_objects, drop_retired_candle_tables,
    emitted_candle_table_names, ensure_shadow_candle_tables, retired_candle_table_names,
};
use tickvault_storage::shadow_seal_columns::ShadowSealRow;
use tickvault_storage::tf_consistency_audit_persistence::{
    FindingCategory, TfConsistencyAuditWriter, TfConsistencyFinding,
};
use tickvault_storage::tick_conservation_audit_persistence::TickConservationRow;
use tickvault_storage::tick_persistence::DEDUP_KEY_TICKS;
use tickvault_storage::wal_deferred_depth::{DEFERRED_DEPTH_FILE, prune_view};
use tickvault_storage::wal_frame_fate::{LostFate, frame_fate};
use tickvault_storage::ws_event_audit_persistence::WsEventAuditWriter;

static LABELS_TEST_LOCK: Mutex<()> = Mutex::new(());
static TEMP_DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current_thread tokio runtime")
        .block_on(fut)
}

fn mock_cfg(http_port: u16) -> QuestDbConfig {
    QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port,
        pg_port: 1,
        ilp_port: 1,
    }
}

fn unreachable_cfg() -> QuestDbConfig {
    mock_cfg(1)
}

fn fresh_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tv-wave29-{tag}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Local blocking HTTP test server supporting:
/// - `GET /exec` returning 200 OK (or 500 once on the first `ADD COLUMN` query)
/// - `POST /write` capturing the exact ILP wire body and replying 204 No Content
struct MockQuestDbServer {
    port: u16,
    stop: Arc<AtomicBool>,
    captured_posts: Arc<Mutex<Vec<String>>>,
    add_column_failures: Arc<AtomicUsize>,
    handle: Option<JoinHandle<()>>,
}

impl MockQuestDbServer {
    fn start(fail_first_add_column: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock QuestDB");
        let port = listener.local_addr().expect("mock local_addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let captured_posts = Arc::new(Mutex::new(Vec::new()));
        let add_column_failures = Arc::new(AtomicUsize::new(0));

        let stop_bg = Arc::clone(&stop);
        let posts_bg = Arc::clone(&captured_posts);
        let add_fail_bg = Arc::clone(&add_column_failures);

        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut raw = Vec::new();
                let mut chunk = [0_u8; 4096];
                let header_end = loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break None,
                        Ok(n) => {
                            raw.extend_from_slice(&chunk[..n]);
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                        }
                    }
                };
                let Some(header_end) = header_end else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                let content_length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while raw.len() < header_end + content_length {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => raw.extend_from_slice(&chunk[..n]),
                    }
                }
                if headers.starts_with("POST ") {
                    let body_end = (header_end + content_length).min(raw.len());
                    let body = String::from_utf8_lossy(&raw[header_end..body_end]).into_owned();
                    posts_bg
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(body);
                    let _ = stream.write_all(
                        b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let first_line = headers.lines().next().unwrap_or("");
                    let is_add_col =
                        first_line.contains("ADD+COLUMN") || first_line.contains("ADD%20COLUMN");
                    if fail_first_add_column
                        && is_add_col
                        && add_fail_bg.fetch_add(1, Ordering::AcqRel) == 0
                    {
                        let _ = stream.write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"error\":\"x\"}",
                        );
                    } else {
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        );
                    }
                }
                let _ = stream.flush();
            }
        });

        Self {
            port,
            stop,
            captured_posts,
            add_column_failures,
            handle: Some(handle),
        }
    }

    fn posts(&self) -> Vec<String> {
        self.captured_posts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Drop for MockQuestDbServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn sample_shadow_seal_row() -> ShadowSealRow {
    ShadowSealRow {
        table_name: "candles_1m",
        timestamp_ist_nanos: 1_794_700_000_000_000_000,
        security_id: 2885,
        segment: "NSE_EQ",
        feed: "dhan",
        open: 100.0,
        high: 105.0,
        low: 99.0,
        close: 102.5,
        volume: 1000,
        oi: 0,
        tick_count: 10,
        close_pct_from_prev_day: 1.5,
        open_pct: 0.5,
        change_pct: 1.5,
        open_gap_pct: 0.25,
        total_buy_qty: 500,
        total_sell_qty: 400,
        open_latency_ns: Some(1_000),
        close_latency_ns: Some(2_000),
        window_span_latency_ns: Some(0),
    }
}

fn sample_order_update_record(ts_ist_nanos: i64) -> OrderUpdateEventRecord {
    OrderUpdateEventRecord {
        ts_ist_nanos,
        feed: Feed::Dhan,
        event_seq: 1,
        order_id: "ORD1".to_string(),
        exch_order_id: "EX1".to_string(),
        correlation_id: "CORR1".to_string(),
        status: "pending".to_string(),
        raw_status: "PENDING".to_string(),
        leg_no: 1,
        product: "INTRADAY".to_string(),
        order_type: "LIMIT".to_string(),
        transaction_type: "BUY".to_string(),
        validity: "DAY".to_string(),
        exchange: "NSE".to_string(),
        exchange_segment: "NSE_EQ".to_string(),
        security_id: 2885,
        symbol: "RELIANCE".to_string(),
        quantity: 10,
        disclosed_qty: 0,
        remaining_qty: 10,
        traded_qty: 0,
        price: 100.0,
        trigger_price: 0.0,
        avg_traded_price: 0.0,
        last_traded_price: 0.0,
        reject_reason: String::new(),
        remarks: String::new(),
        source: "P".to_string(),
        off_mkt_flag: String::new(),
        opt_type: String::new(),
        algo_ord_no: String::new(),
        algo_id: String::new(),
        mkt_type: String::new(),
        series: String::new(),
        good_till_days_date: String::new(),
        ref_ltp: 0.0,
        tick_size: 0.05,
        multiplier: 1,
        instrument: "EQUITY".to_string(),
        broker_create_time: String::new(),
        broker_update_time: String::new(),
        exchange_time: String::new(),
        exchange_ts_ms: -1,
        contract_id: String::new(),
        gui_order_id: String::new(),
        stage_trail: String::new(),
        detail_raw: String::new(),
    }
}

fn sample_position_update_record(ts_ist_nanos: i64) -> PositionUpdateEventRecord {
    PositionUpdateEventRecord {
        ts_ist_nanos,
        feed: Feed::Dhan,
        event_seq: 1,
        symbol_isin: "INE002A01018".to_string(),
        security_id: 2885,
        exchange_segment: "NSE_EQ".to_string(),
        symbol: "RELIANCE".to_string(),
        exchange: "NSE".to_string(),
        tr_time_stamp: 0,
        search_id: "reliance".to_string(),
        product: "CNC".to_string(),
        contract_id: String::new(),
        equity_type: "EQ".to_string(),
        display_name: "RELIANCE".to_string(),
        underlying_id: String::new(),
        nse_market_lot: 1,
        bse_market_lot: 1,
        underlying_asset_type: "EQ".to_string(),
        freeze_qty: 0,
        nse_credit_qty: Some(10.0),
        nse_credit_price: Some(100.0),
        nse_debit_qty: None,
        nse_debit_price: None,
        bse_credit_qty: None,
        bse_credit_price: None,
        bse_debit_qty: None,
        bse_debit_price: None,
        detail_raw: String::new(),
    }
}

fn sample_live_order_event(ts_ist_nanos: i64) -> LiveOrderEvent {
    LiveOrderEvent {
        ts_ist_nanos,
        event: LiveOrderEventKind::Decision,
        signal_id: 1,
        seq: 0,
        feed: LIVE_ORDER_EVENTS_FEED_DHAN,
        mode: LiveOrderMode::Paper,
        recipe: "orb_5s".to_string(),
        recipe_version: 1,
        security_id: 2885,
        segment: ExchangeSegment::NseEquity,
        symbol: "RELIANCE".to_string(),
        side: LiveOrderSide::Buy,
        qty: 10,
        slot_paise: 100_000,
        candle_start_ist_nanos: None,
        candle_end_ist_nanos: None,
        last_tick_exchange_ist_nanos: None,
        last_tick_receipt_ist_nanos: None,
        close_by: None,
        decision_ist_nanos: None,
        best_bid_paise: None,
        best_bid_qty: None,
        best_ask_paise: None,
        best_ask_qty: None,
        ltp_paise: None,
        second_volume: None,
        limit_paise: None,
        limit_bound: None,
        queue_wait_us: None,
        feed_lag_us: None,
        api_rtt_us: None,
        order_id: None,
        exchange_order_ist_nanos: None,
        exchange_trade_ist_nanos: None,
        fill_qty: None,
        fill_price_paise: None,
        avg_price_paise: None,
        remainder_qty: None,
        model_price_paise: None,
        worse_than_model: None,
        reason: None,
        charges_paise: None,
        tick_paise: None,
        lot_size: None,
        participation_bps: None,
        max_fill_seconds: None,
    }
}

// ===========================================================================
// Chaos Regression Tests (H1, H2, H3, H6, M1, M2, M3, M4)
// ===========================================================================

#[test]
fn test_h1_day_repair_audit_writer_rewinds_on_mid_row_error_and_discards_uncommitted() {
    let mut writer = DayRepairAuditWriter::for_test();
    let mut good_row = DayRepairAuditRow {
        ts_ist_nanos: 1_795_100_000_000_000_000,
        repair_day: "2026-11-20".to_string(),
        step: DayRepairStep::Copy,
        object: "ticks/2026-11-20T09".to_string(),
        outcome: DayRepairOutcome::Copied,
        run_id: "wave29".to_string(),
        row_count: Some(10),
        byte_count: Some(1024),
        sha256: "abc".to_string(),
        s3_key: "key".to_string(),
        detail: String::new(),
    };
    let mut bad_row = good_row.clone();
    bad_row.ts_ist_nanos = -1; // fails inside at(TimestampNanos) AFTER partial bytes enter buffer

    // Case 1: mid-row failure on empty buffer must rewind immediately so the
    // next valid append_row succeeds WITHOUT calling discard_pending().
    assert!(
        writer.append_row(&bad_row).is_err(),
        "negative timestamp must fail mid-row"
    );
    assert_eq!(writer.pending(), 0);
    writer
        .append_row(&good_row)
        .expect("subsequent valid append_row must succeed immediately after mid-row rewind");
    assert_eq!(writer.pending(), 1);

    // Case 2: mid-row failure with 1 valid row already buffered must preserve
    // that buffered row and allow a second valid row to append cleanly.
    assert!(writer.append_row(&bad_row).is_err());
    assert_eq!(
        writer.pending(),
        1,
        "failed row must preserve already-buffered pending count"
    );
    good_row.ts_ist_nanos += 1_000_000_000;
    writer
        .append_row(&good_row)
        .expect("second valid append_row must succeed after mid-row rewind on non-empty buffer");
    assert_eq!(writer.pending(), 2);

    writer.discard_pending();
    assert_eq!(writer.pending(), 0);
}

#[test]
fn test_h2_none_sender_enforces_ilp_overflow_bound_across_all_10_writers() {
    // 1. Behavioural proof on two disconnected (`sender = None`) writers at MAX_PENDING_ROWS.
    let mut ws_writer = WsEventAuditWriter::for_test();
    let ws_row = WsEventAuditRow {
        event_ts_ist_nanos: 1_794_700_000_000_000_000,
        trading_date_ist_nanos: 1_794_614_400_000_000_000,
        feed: Feed::Dhan,
        ws_type: WsType::MainFeed,
        connection_index: 0,
        pool_size: 1,
        event_kind: WsEventKind::Connected,
        source: "n/a".to_string(),
        reason: String::new(),
        dhan_code: -1,
        down_secs: 0,
        attempts: 0,
        market_hours: true,
        subscription: WsSubscriptionDetail::NONE,
    };
    for _ in 0..MAX_PENDING_ROWS {
        ws_writer.append_row(&ws_row).expect("append ws row");
    }
    assert_eq!(ws_writer.pending(), MAX_PENDING_ROWS);
    let err = ws_writer
        .flush()
        .expect_err("disconnected flush must error");
    assert!(
        err.to_string().contains("no ILP sender"),
        "must preserve disconnected error text: {err}"
    );
    assert_eq!(
        ws_writer.pending(),
        0,
        "H2: sender=None flush at MAX_PENDING_ROWS must discard buffer to enforce bound"
    );

    let mut gap_writer = FeedGapAuditWriter::for_test();
    let gap_row = FeedGapRow {
        gap_start_ist_nanos: 1_794_700_000_000_000_000,
        gap_end_ist_nanos: 1_794_700_010_000_000_000,
        feed: Feed::Dhan,
        ws_type: WsType::MainFeed,
        connection_index: 0,
        reason: "eof",
        dhan_code: -1,
        instruments_held: 10,
        attempts: 1,
        open_at_shutdown: false,
        silent_secs: None,
    };
    for _ in 0..MAX_PENDING_ROWS {
        gap_writer.append_row(&gap_row).expect("append gap row");
    }
    assert_eq!(gap_writer.pending(), MAX_PENDING_ROWS);
    assert!(gap_writer.flush().is_err());
    assert_eq!(
        gap_writer.pending(),
        0,
        "H2: feed_gap_audit sender=None flush must enforce overflow bound"
    );

    // 2. Structural ratchet across ALL 10 ilp_overflow-backed writers: every
    //    `let Some(sender) = self.sender.as_mut() else { ... }` arm must call
    //    `discard_if_overflowing` before `anyhow::bail!`.
    let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for file in [
        "ws_event_audit_persistence.rs",
        "ws_connection_daily_persistence.rs",
        "tick_conservation_audit_persistence.rs",
        "table_storage_probe.rs",
        "live_fill_report_persistence.rs",
        "network_rtt_session_persistence.rs",
        "feed_gap_audit_persistence.rs",
        "feed_scoreboard_persistence.rs",
        "feed_episode_audit_persistence.rs",
        "expiry_scope_audit_persistence.rs",
    ] {
        let src = std::fs::read_to_string(src_dir.join(file)).expect("read writer source");
        let else_start = src
            .find("let Some(sender) = self.sender.as_mut() else {")
            .unwrap_or_else(|| panic!("{file}: missing sender None arm"));
        let block = &src[else_start..];
        let block_end = block
            .find("};")
            .unwrap_or_else(|| panic!("{file}: unterminated sender None arm"));
        let arm = &block[..block_end];
        let discard_pos = arm
            .find("discard_if_overflowing")
            .unwrap_or_else(|| panic!("{file}: sender=None arm missing discard_if_overflowing"));
        let bail_pos = arm
            .find("anyhow::bail!")
            .unwrap_or_else(|| panic!("{file}: sender=None arm missing anyhow::bail!"));
        assert!(
            discard_pos < bail_pos,
            "{file}: discard_if_overflowing must run BEFORE anyhow::bail!"
        );
    }
}

#[test]
fn test_h3_nonfinite_f64_omitted_before_column_f64_in_all_four_batch_writers() {
    let server = MockQuestDbServer::start(false);
    let cfg = mock_cfg(server.port);

    // 1. dhan_live_crossverify_persistence (append_cell + append_rest_tape)
    assert!(block_on(ensure_dhan_live_crossverify_tables(&cfg)));
    let mut xv = DhanLiveXverifyAuditWriter::new(&cfg);
    xv.append_cell(
        &DhanLiveXverifyCellFinding {
            run_ts_ist_nanos: 1_794_700_000_000_000_000,
            trading_date_ist_nanos: 1_794_614_400_000_000_000,
            security_id: 2885,
            segment: "NSE_EQ".to_string(),
            minute_ts_ist_nanos: 1_794_647_700_000_000_000,
            kind: DhanLiveXverifyCellKind::Diverged,
            field: "close",
            live_value: f64::NAN,
            rest_value: f64::INFINITY,
            live_volume: 100,
            rest_volume: 100,
            diff_paise: 0,
        },
        1_794_700_000_000_000_000,
    )
    .expect("append_cell with non-finite f64");
    xv.append_rest_tape(&DhanRestTapeRow {
        minute_ts_ist_nanos: 1_794_647_700_000_000_000,
        trading_date_ist_nanos: 1_794_614_400_000_000_000,
        security_id: 2885,
        segment: "NSE_EQ".to_string(),
        instrument: "EQUITY".to_string(),
        open: f64::NAN,
        high: f64::INFINITY,
        low: f64::NEG_INFINITY,
        close: 123.45,
        volume: 500,
        fetched_at_nanos: 1_794_700_000_000_000_000,
    })
    .expect("append_rest_tape with non-finite f64");
    xv.flush().expect("flush dhan_live_crossverify");

    // 2. option_contract_1m_rest_persistence
    let mut opt = OptionContract1mRestWriter::new(&cfg);
    opt.append_row(&OptionContract1mRestRow {
        ts_ist_nanos: 1_794_647_700_000_000_000,
        trading_date_ist_nanos: 1_794_614_400_000_000_000,
        security_id: 50001,
        exchange_segment: "NSE_FNO",
        underlying_symbol: "NIFTY",
        leg: "CE",
        groww_symbol: "NSE-NIFTY-26Nov26-24000-CE".to_string(),
        expiry_ist_nanos: 1_795_651_200_000_000_000,
        strike: f64::NAN,
        open: f64::INFINITY,
        high: f64::NEG_INFINITY,
        low: f64::NAN,
        close: 55.25,
        volume: 10,
        oi: 1000,
        close_to_data_ms: 500,
        fetched_at_ist_nanos: 1_794_647_760_000_000_000,
        underlying_spot: f64::INFINITY,
        moneyness: "ATM",
    })
    .expect("append option_contract_1m_rest row");
    opt.flush().expect("flush option_contract_1m_rest");

    // 3. tf_consistency_audit_persistence
    let mut tf = TfConsistencyAuditWriter::new(&cfg);
    tf.append_finding(&TfConsistencyFinding {
        run_ts_ist_nanos: 1_794_700_000_000_000_000,
        trading_date_ist_nanos: 1_794_614_400_000_000_000,
        feed: "dhan",
        security_id: 2885,
        segment: "NSE_EQ".to_string(),
        tf: "5m",
        bucket_ts_ist_nanos: 1_794_647_700_000_000_000,
        category: FindingCategory::Mismatch,
        field: "close",
        stored_value: f64::NAN,
        recomputed_value: f64::NEG_INFINITY,
        stored_volume: 100,
        recomputed_volume: 100,
        one_m_rows: 5,
    })
    .expect("append tf_consistency finding");
    tf.flush().expect("flush tf_consistency");

    // 4. feed_scoreboard_persistence
    let mut sb = FeedScoreboardWriter::new(&cfg);
    sb.append_daily_row(&FeedScoreboardDailyRow {
        ts_ist_nanos: 1_794_700_000_000_000_000,
        trading_date_ist_nanos: 1_794_614_400_000_000_000,
        feed: "dhan",
        ticks_captured: 1000,
        instruments_seen: 50,
        mapped_instruments: 50,
        unmapped_instruments: 0,
        covered_instrument_minutes: 375,
        unique_win_minutes: 0,
        both_minutes: 375,
        lag_p50_ms: 5,
        lag_p99_ms: 20,
        lag_max_ms: 50,
        lag_samples: 1000,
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
        uptime_pct: f64::NAN,
        partial_coverage: false,
        coverage_source: CoverageSource::InMemory,
        outcome: ScoreboardOutcome::Complete,
    })
    .expect("append feed_scoreboard row");
    sb.flush().expect("flush feed_scoreboard");

    let posts = server.posts();
    assert_eq!(posts.len(), 4, "all 4 batch writers must post to QuestDB");

    // Verify omitted non-finite columns and retained finite columns on each wire payload.
    assert!(!posts[0].contains("live_value="), "{}", posts[0]);
    assert!(!posts[0].contains("rest_value="), "{}", posts[0]);
    assert!(!posts[0].contains("open="), "{}", posts[0]);
    assert!(!posts[0].contains("high="), "{}", posts[0]);
    assert!(!posts[0].contains("low="), "{}", posts[0]);
    assert!(posts[0].contains("close=123.45"), "{}", posts[0]);

    assert!(!posts[1].contains("strike="), "{}", posts[1]);
    assert!(!posts[1].contains("open="), "{}", posts[1]);
    assert!(!posts[1].contains("high="), "{}", posts[1]);
    assert!(!posts[1].contains("low="), "{}", posts[1]);
    assert!(!posts[1].contains("underlying_spot="), "{}", posts[1]);
    assert!(posts[1].contains("close=55.25"), "{}", posts[1]);

    assert!(!posts[2].contains("stored_value="), "{}", posts[2]);
    assert!(!posts[2].contains("recomputed_value="), "{}", posts[2]);

    assert!(!posts[3].contains("uptime_pct="), "{}", posts[3]);

    for (i, payload) in posts.iter().enumerate() {
        assert!(
            !payload.contains("=NaN") && !payload.contains("=inf") && !payload.contains("=-inf"),
            "payload {i} leaked non-finite float onto ILP wire: {payload}"
        );
    }
}

#[test]
fn test_h6_wal_deferred_depth_prune_view_fails_closed_on_rejected_marks_file() {
    let dir = fresh_temp_dir("h6-rejected");
    // Write a corrupt/truncated deferred_depth.tvdd so load_file() returns MarksFile::Rejected.
    std::fs::write(dir.join(DEFERRED_DEPTH_FILE), b"corrupt-tvdd-bytes")
        .expect("write corrupt marks file");

    let view = prune_view(&dir);
    assert!(
        view.overflowed,
        "H6: prune_view must fail closed (overflowed=true) on MarksFile::Rejected"
    );
    assert!(
        view.overflow_height().is_none(),
        "H6: unknown overflow height (u64::MAX) must taint every sequence range"
    );
    assert!(
        view.range_is_deferred(1, Some(100)),
        "low sequence range must be protected"
    );
    assert!(
        view.range_is_deferred(u64::MAX - 10, Some(u64::MAX)),
        "high sequence range must be protected"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_m1_all_six_ensure_table_helpers_return_false_on_intermediate_add_column_500() {
    // Each call gets a fresh server that returns 200 on CREATE + DEDUP ENABLE,
    // and 500 on the first intermediate `ADD COLUMN` statement.
    let s1 = MockQuestDbServer::start(true);
    assert!(
        !block_on(ensure_order_leg_pnl_table(&mock_cfg(s1.port))),
        "ensure_order_leg_pnl_table must return false when ADD COLUMN fails"
    );
    assert!(s1.add_column_failures.load(Ordering::Acquire) >= 1);

    let s2 = MockQuestDbServer::start(true);
    assert!(
        !block_on(ensure_pnl_audit_table(&mock_cfg(s2.port))),
        "ensure_pnl_audit_table must return false when ADD COLUMN fails"
    );
    assert!(s2.add_column_failures.load(Ordering::Acquire) >= 1);

    let s3 = MockQuestDbServer::start(true);
    assert!(
        !block_on(ensure_order_audit_table(&mock_cfg(s3.port))),
        "ensure_order_audit_table must return false when ADD COLUMN fails"
    );
    assert!(s3.add_column_failures.load(Ordering::Acquire) >= 1);

    let s4 = MockQuestDbServer::start(true);
    assert!(
        !block_on(ensure_live_order_events_table(&mock_cfg(s4.port))),
        "ensure_live_order_events_table must return false when ADD COLUMN fails"
    );
    assert!(s4.add_column_failures.load(Ordering::Acquire) >= 1);

    let s5 = MockQuestDbServer::start(true);
    assert!(
        !block_on(ensure_order_update_events_table(&mock_cfg(s5.port))),
        "ensure_order_update_events_table must return false when ADD COLUMN fails"
    );
    assert!(s5.add_column_failures.load(Ordering::Acquire) >= 1);

    let s6 = MockQuestDbServer::start(true);
    assert!(
        !block_on(ensure_position_update_events_table(&mock_cfg(s6.port))),
        "ensure_position_update_events_table must return false when ADD COLUMN fails"
    );
    assert!(s6.add_column_failures.load(Ordering::Acquire) >= 1);
}

#[test]
fn test_m2_index_constituency_omits_isin_when_sanitization_leaves_empty() {
    let server = MockQuestDbServer::start(false);
    let cfg = mock_cfg(server.port);
    let row = IndexConstituencyRow {
        trading_date_ist_nanos: 1_794_614_400_000_000_000,
        index_name: "NIFTY 50",
        security_id: 2885,
        exchange_segment: "NSE_EQ",
        symbol_name: "RELIANCE",
        // Non-empty raw string that sanitizes to empty:
        isin: ",=\x00\n\t",
        via_isin: false,
        source: "niftyindices",
        dry_run: false,
        feed: "dhan",
    };
    block_on(append_index_constituency_rows(&cfg, &[row])).expect("append constituency row");
    let posts = server.posts();
    assert_eq!(posts.len(), 1);
    assert!(
        !posts[0].contains(",isin="),
        "M2: sanitized-empty isin must be omitted rather than emitting empty ILP tag: {}",
        posts[0]
    );
}

#[test]
fn test_m3_trading_date_ist_nanos_saturates_on_i64_min_without_underflow_abort() {
    let live_fill = LiveFillReportDailyRow {
        reported_at_ist_nanos: 0,
        day_ist_nanos: i64::MIN,
        feed: "dhan",
        status: "no_orders",
        light: "green",
        orders: 0,
        filled: 0,
        partial: 0,
        unfilled: 0,
        skipped: 0,
        rejected: 0,
        worse_than_worst: 0,
        better_than_worst: 0,
        recheck_skipped: 0,
        p99_decision_to_sent_us: -1,
        p99_feed_lag_us: -1,
        max_api_rtt_us: -1,
        s3_uploaded: false,
    };
    assert_eq!(live_fill.trading_date_ist_nanos(), i64::MIN);

    let cas = CasSessionAuditRow {
        checked_at_ist_nanos: 0,
        day_ist_nanos: i64::MIN,
        feed: Feed::Dhan,
        verdict: "ok",
        reason: "none",
        cohort_universe_len: 0,
        cohort_fno_count: 0,
        cohort_truncated_count: 0,
        subscribed: 0,
        aborted_today: false,
        abort_code: 0,
        stock_packets: 0,
        index_id_packets: 0,
        index_name_packets: 0,
        ato_packets: 0,
        rows_staged: 0,
        rows_encoded: 0,
        rows_spilled: 0,
        rows_wal_deferred: 0,
        rows_dropped: 0,
        rows_encode_failed: 0,
        dlq_rescued: 0,
        dlq_replayed: 0,
        db_cas_rows: 0,
    };
    assert_eq!(cas.trading_date_ist_nanos(), i64::MIN);

    let gap = FeedGapRow {
        gap_start_ist_nanos: i64::MIN,
        gap_end_ist_nanos: i64::MIN,
        feed: Feed::Dhan,
        ws_type: WsType::MainFeed,
        connection_index: 0,
        reason: "eof",
        dhan_code: -1,
        instruments_held: 0,
        attempts: 0,
        open_at_shutdown: false,
        silent_secs: None,
    };
    assert_eq!(gap.trading_date_ist_nanos(), i64::MIN);

    let expiry = ExpiryScopeRow {
        checked_at_ist_nanos: 0,
        day_ist_nanos: i64::MIN,
        feed: Feed::Dhan,
        verdict: "clean",
        reason: "none",
        rows_read: 0,
        contracts_checked: 0,
        off_expiry: 0,
        expired: 0,
        unlabelled: 0,
        unknown_underlying: 0,
        malformed_labels: 0,
        label_mismatch: 0,
        unresolved: 0,
        subscribe_refused: -1,
        sample_offender: String::new(),
        clock: Default::default(),
    };
    assert_eq!(expiry.trading_date_ist_nanos(), i64::MIN);

    let rtt = NetworkRttRow {
        attempt_at_ist_nanos: i64::MIN,
        feed: Feed::Dhan,
        host: "api.dhan.co".to_string(),
        sample_idx: 0,
        tcp_connect_us: None,
        tls_handshake_us: None,
        total_us: 0,
        ok: true,
        error: None,
    };
    assert_eq!(rtt.trading_date_ist_nanos(), i64::MIN);

    let cons = TickConservationRow {
        checked_at_ist_nanos: 0,
        day_ist_nanos: i64::MIN,
        feed: Feed::Dhan,
        verdict: "match",
        reason: "none",
        accepted_rows: 0,
        db_tick_rows: 0,
        not_landed_rows: 0,
        count_reads: 1,
        process_start_ist_nanos: 0,
        decode: Default::default(),
    };
    assert_eq!(cons.trading_date_ist_nanos(), i64::MIN);

    // OrderLegPnlWriter uses ist_midnight_nanos internally; i64::MIN must return
    // Err (negative timestamp rejected by ILP) rather than aborting on underflow.
    let mut leg_writer = OrderLegPnlWriter::for_test();
    let leg_rec = OrderLegPnlRecord {
        ts_ist_nanos: i64::MIN,
        feed: "dhan",
        security_id: 2885,
        segment: "NSE_FNO",
        event_seq: 1,
        event_kind: "mark",
        underlying: "NIFTY".to_string(),
        expiry: "2026-11-26".to_string(),
        strike_paise: 2_400_000,
        option_type: "CE",
        net_lots: 1,
        lot_size: 75,
        avg_entry_price: 100.0,
        mark_price: 105.0,
        realized_pnl: 0.0,
        unrealized_pnl: 375.0,
        charges: None,
    };
    assert!(
        leg_writer.append(&leg_rec).is_err(),
        "i64::MIN must fail cleanly without underflow panic"
    );
}

#[test]
fn test_m4_seal_dlq_bytes_at_includes_replaying_refused_and_suffixed_ndjson_skips_cas() {
    let dir = fresh_temp_dir("m4-dlq-bytes");
    let replaying = dir.join("replaying");
    let refused = dir.join("refused");
    let cas = dir.join("cas");
    std::fs::create_dir_all(&replaying).expect("mkdir replaying");
    std::fs::create_dir_all(&refused).expect("mkdir refused");
    std::fs::create_dir_all(&cas).expect("mkdir cas");

    std::fs::write(dir.join("seals_v4-2026-11-20.ndjson"), vec![0_u8; 100]).expect("root");
    std::fs::write(dir.join("seals-2026-11-19.ndjson.1"), vec![0_u8; 50]).expect("suffixed");
    std::fs::write(
        replaying.join("seals_v4-2026-11-20.ndjson.overflow"),
        vec![0_u8; 200],
    )
    .expect("replaying");
    std::fs::write(refused.join("seals_v4-2026-11-18.ndjson"), vec![0_u8; 300]).expect("refused");

    // Excluded files:
    std::fs::write(dir.join("notes.txt"), vec![0_u8; 999]).expect("foreign");
    std::fs::write(cas.join("seals_v4-2026-11-20.ndjson"), vec![0_u8; 888]).expect("cas");

    assert_eq!(
        dlq_bytes_at(&dir),
        100 + 50 + 200 + 300,
        "M4: must sum root + replaying + refused seal files (including .ndjson.* suffixes) and skip cas/ and non-seal files"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ===========================================================================
// Financial Boundary Tests (31 public storage functions in financial_155_gaps)
// ===========================================================================

#[test]
fn test_order_leg_pnl_create_ddl_boundary_schema_and_dedup() {
    let ddl = order_leg_pnl_create_ddl();
    assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS order_leg_pnl"));
    assert!(ddl.contains("PARTITION BY DAY"));
    assert!(ddl.contains(DEDUP_KEY_ORDER_LEG_PNL));
}

#[test]
fn test_ensure_order_leg_pnl_table_boundary_unreachable_and_200() {
    assert!(!block_on(ensure_order_leg_pnl_table(&unreachable_cfg())));
    let server = MockQuestDbServer::start(false);
    assert!(block_on(ensure_order_leg_pnl_table(&mock_cfg(server.port))));
}

#[test]
fn test_candle_table_names_boundary_tf_count_and_distinct() {
    let names = candle_table_names();
    assert_eq!(names.len(), TF_COUNT);
    let unique: BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), TF_COUNT);
    for name in names {
        assert!(name.starts_with("candles_"), "{name}");
    }
}

#[test]
fn test_emitted_candle_table_names_boundary_nonempty_and_no_retired() {
    let emitted = emitted_candle_table_names();
    let retired = retired_candle_table_names();
    assert_eq!(emitted.len(), TF_COUNT);
    assert!(!emitted.is_empty());
    for name in &emitted {
        assert!(
            !retired.contains(name),
            "emitted table {name} must never appear in retired list"
        );
    }
}

#[test]
fn test_retired_candle_table_names_boundary_disjoint_from_emitted() {
    let retired = retired_candle_table_names();
    let emitted = emitted_candle_table_names();
    assert_eq!(retired.len(), 15);
    assert!(!retired.contains(&"candles_10m"));
    for name in &retired {
        assert!(name.starts_with("candles_"), "{name}");
        assert!(!emitted.contains(name), "retired {name} overlaps emitted");
    }
}

#[test]
fn test_ensure_shadow_candle_tables_boundary_unreachable_returns_false() {
    assert!(!block_on(ensure_shadow_candle_tables(&unreachable_cfg())));
}

#[test]
fn test_drop_legacy_candle_objects_boundary_unreachable_degrades() {
    let marker = std::path::Path::new("data/state/legacy_candle_objects_dropped.marker");
    let existed_before = marker.exists();
    let started = std::time::Instant::now();
    block_on(drop_legacy_candle_objects(&unreachable_cfg()));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "unreachable QuestDB drop sweep must fail fast"
    );
    assert_eq!(
        marker.exists(),
        existed_before,
        "unreachable QuestDB must never write legacy drop marker"
    );
}

#[test]
fn test_drop_retired_candle_tables_boundary_unreachable_degrades() {
    let marker = std::path::Path::new("data/state/retired_candle_tables_dropped.marker");
    let existed_before = marker.exists();
    let started = std::time::Instant::now();
    block_on(drop_retired_candle_tables(&unreachable_cfg()));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "unreachable QuestDB retired drop sweep must fail fast"
    );
    assert_eq!(
        marker.exists(),
        existed_before,
        "unreachable QuestDB must never write retired drop marker"
    );
}

#[test]
fn test_pnl_audit_create_ddl_boundary_schema_and_dedup() {
    let ddl = pnl_audit_create_ddl();
    assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS pnl_audit"));
    assert!(ddl.contains("PARTITION BY DAY"));
    assert!(ddl.contains(DEDUP_KEY_PNL_AUDIT));
}

#[test]
fn test_archiver_export_order_boundary_window_and_existence_gates() {
    assert_eq!(archiver_export_order("ticks", false, false), None);
    assert_eq!(archiver_export_order("ticks", true, true), None);
    assert_eq!(archiver_export_order("ticks", false, true), None);
    assert_eq!(
        archiver_export_order("ticks", true, false),
        Some(DEDUP_KEY_TICKS)
    );
    assert_eq!(archiver_export_order("unknown_table", true, false), None);
    assert_eq!(archiver_export_order("", true, false), None);
}

#[test]
fn test_export_order_by_boundary_known_and_unknown_tables() {
    assert_eq!(export_order_by("ticks"), Some(DEDUP_KEY_TICKS));
    assert_eq!(export_order_by("candles_1m"), Some(DEDUP_KEY_CANDLES));
    assert_eq!(export_order_by(""), None);
    assert_eq!(export_order_by("nonexistent_table"), None);
}

#[test]
fn test_frame_fate_boundary_singleton_and_zero_seq() {
    use tickvault_storage::ws_frame_spill::WsType as SpillWsType;
    let a = frame_fate();
    let b = frame_fate();
    assert!(std::ptr::eq(a, b));
    assert_eq!(a.note_lost(0, SpillWsType::LiveFeed), LostFate::Unknown);
    assert!(a.allow_drain_shed(0, SpillWsType::LiveFeed));
    assert_eq!(
        a.count_unflushed_sheds(u64::MAX, SpillWsType::LiveFeed),
        (0, 0)
    );
}

#[test]
fn test_count_nonfinite_candle_floats_boundary_zero_nan_and_inf() {
    let mut row = sample_shadow_seal_row();
    assert_eq!(count_nonfinite_candle_floats(&row), 0);

    row.open = f64::NAN;
    assert_eq!(count_nonfinite_candle_floats(&row), 1);

    row.high = f64::INFINITY;
    row.low = f64::NEG_INFINITY;
    row.close = f64::NAN;
    row.change_pct = f64::INFINITY;
    row.open_pct = f64::NEG_INFINITY;
    assert_eq!(count_nonfinite_candle_floats(&row), 6);
}

#[test]
fn test_position_update_events_create_ddl_boundary_schema_and_dedup() {
    let ddl = position_update_events_create_ddl();
    assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS position_update_events"));
    assert!(ddl.contains("PARTITION BY DAY"));
    assert!(ddl.contains(DEDUP_KEY_POSITION_UPDATE_EVENTS));
}

#[test]
fn test_append_position_update_event_boundary_i64_min_and_nonfinite() {
    let mut w = PositionUpdateEventsWriter::for_test();
    let mut bad = sample_position_update_record(i64::MIN);
    bad.nse_credit_price = Some(f64::NAN);
    assert!(
        w.append_position_update_event(&bad).is_err(),
        "i64::MIN must return Err cleanly without underflow panic"
    );
    assert_eq!(w.pending(), 0);

    let mut good = sample_position_update_record(1_794_700_000_000_000_000);
    good.nse_credit_qty = Some(f64::NAN);
    good.nse_credit_price = Some(f64::INFINITY);
    good.symbol_isin = ",=\n".to_string();
    w.append_position_update_event(&good)
        .expect("finite timestamp with non-finite floats must clamp and append");
    assert_eq!(w.pending(), 1);
}

#[test]
fn test_live_order_events_create_ddl_boundary_schema_and_dedup() {
    let ddl = live_order_events_create_ddl();
    assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS live_order_events"));
    assert!(ddl.contains("PARTITION BY DAY"));
    assert!(ddl.contains(DEDUP_KEY_LIVE_ORDER_EVENTS));
}

#[test]
fn test_live_order_events_ensure_statements_boundary_order_and_count() {
    let stmts = live_order_events_ensure_statements();
    assert!(stmts.len() >= 3);
    assert_eq!(stmts[0], live_order_events_create_ddl());
    assert!(
        stmts
            .last()
            .expect("last ddl")
            .contains("DEDUP ENABLE UPSERT KEYS")
    );
}

#[test]
fn test_write_csv_record_boundary_negative_ts_and_escaping() {
    let mut event = sample_live_order_event(-1);
    event.reason = Some("quoted,\"val\"\n".to_string());
    let mut out = Vec::new();
    write_csv_record(&event, &mut out).expect("write negative-ts csv record");
    let text = String::from_utf8(out).expect("utf8");
    assert!(text.starts_with("1969-12-31T23:59:59.999999999,"));
    assert!(text.ends_with('\n'));

    let zero_event = sample_live_order_event(0);
    let mut out_zero = Vec::new();
    write_csv_record(&zero_event, &mut out_zero).expect("write zero-ts csv record");
    let zero_text = String::from_utf8(out_zero).expect("utf8");
    assert!(zero_text.starts_with("1970-01-01T00:00:00.000000000,"));
}

#[test]
fn test_order_audit_create_ddl_boundary_schema_and_dedup() {
    let ddl = order_audit_create_ddl();
    assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS order_audit"));
    assert!(ddl.contains("PARTITION BY DAY"));
    assert!(ddl.contains(DEDUP_KEY_ORDER_AUDIT));
}

#[test]
fn test_live_fill_report_daily_create_ddl_boundary_schema_and_dedup() {
    let ddl = live_fill_report_daily_create_ddl();
    assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS live_fill_report_daily"));
    assert!(ddl.contains("PARTITION BY DAY"));
    assert!(ddl.contains(DEDUP_KEY_LIVE_FILL_REPORT_DAILY));
}

#[test]
fn test_live_fill_report_daily_ddl_statements_boundary_order_and_count() {
    let stmts = live_fill_report_daily_ddl_statements();
    assert!(stmts.len() >= 3);
    assert_eq!(stmts[0], live_fill_report_daily_create_ddl());
    assert!(
        stmts
            .last()
            .expect("last ddl")
            .contains("DEDUP ENABLE UPSERT KEYS")
    );
}

#[test]
fn test_ensure_live_fill_report_daily_table_boundary_unreachable_and_200() {
    assert!(!block_on(ensure_live_fill_report_daily_table(
        &unreachable_cfg()
    )));
    let server = MockQuestDbServer::start(false);
    assert!(block_on(ensure_live_fill_report_daily_table(&mock_cfg(
        server.port
    ))));
    let failing = MockQuestDbServer::start(true);
    assert!(!block_on(ensure_live_fill_report_daily_table(&mock_cfg(
        failing.port
    ))));
}

#[test]
fn test_cas_f32_price_boundary_nan_inf_neg_zero_and_ato() {
    assert_eq!(cas_f32_price(f32::NAN), None);
    assert_eq!(cas_f32_price(f32::INFINITY), None);
    assert_eq!(cas_f32_price(f32::NEG_INFINITY), None);

    let zero = cas_f32_price(-0.0_f32).expect("neg zero normalizes");
    assert_eq!(zero, 0.0);
    assert!(zero.is_sign_positive());

    assert_eq!(cas_f32_price(-0.01_f32), Some(-0.01));
    assert_eq!(cas_f32_price(123.45_f32), Some(123.45));
    assert!(cas_f32_price(f32::MAX).is_some());
}

#[test]
fn test_cas_f64_price_boundary_nan_inf_neg_zero_and_extremes() {
    assert_eq!(cas_f64_price(f64::NAN), None);
    assert_eq!(cas_f64_price(f64::INFINITY), None);
    assert_eq!(cas_f64_price(f64::NEG_INFINITY), None);

    let zero = cas_f64_price(-0.0_f64).expect("neg zero normalizes");
    assert_eq!(zero, 0.0);
    assert!(zero.is_sign_positive());

    assert_eq!(cas_f64_price(f64::MIN), Some(f64::MIN));
    assert_eq!(cas_f64_price(f64::MAX), Some(f64::MAX));
    assert_eq!(cas_f64_price(-0.01_f64), Some(-0.01));
}

#[test]
fn test_order_update_events_create_ddl_boundary_schema_and_dedup() {
    let ddl = order_update_events_create_ddl();
    assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS order_update_events"));
    assert!(ddl.contains("PARTITION BY DAY"));
    assert!(ddl.contains(DEDUP_KEY_ORDER_UPDATE_EVENTS));
}

#[test]
fn test_append_order_update_event_boundary_i64_min_and_nonfinite() {
    let mut w = OrderUpdateEventsWriter::for_test();
    let bad = sample_order_update_record(i64::MIN);
    assert!(
        w.append_order_update_event(&bad).is_err(),
        "i64::MIN must return Err cleanly without underflow panic"
    );
    assert_eq!(w.pending(), 0);

    let mut good = sample_order_update_record(1_794_700_000_000_000_000);
    good.price = f64::NAN;
    good.trigger_price = f64::INFINITY;
    good.avg_traded_price = f64::NEG_INFINITY;
    good.order_id = ",=\n".to_string();
    w.append_order_update_event(&good)
        .expect("finite timestamp with non-finite floats must clamp and append");
    assert_eq!(w.pending(), 1);
}

#[test]
fn test_candle_contract_labels_generation_boundary_monotonic() {
    let _guard = LABELS_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let before = candle_contract_labels_generation();
    let _ = publish_candle_contract_labels(CandleContractLabels::default());
    let after = candle_contract_labels_generation();
    assert!(after >= before + 2, "generation advances by 2 per publish");
    assert_eq!(after % 2, 0, "settled generation is even");
}

#[test]
fn test_publish_candle_contract_labels_boundary_empty_and_sanitized() {
    let _guard = LABELS_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut map = CandleContractLabels::default();
    map.insert((1, "NSE_FNO"), Arc::from("NIFTY-26Nov2026-24000-CE"));
    // M2: entries whose sanitized text is empty must be removed so no empty ILP tag leaks.
    map.insert((2, "NSE_FNO"), Arc::from(""));
    map.insert((3, "NSE_FNO"), Arc::from(",=\x00\n\t"));
    let count = publish_candle_contract_labels(map);
    assert_eq!(
        count, 1,
        "M2: empty and delimiter-only labels must be dropped"
    );
    let loaded = candle_contract_labels();
    assert_eq!(
        loaded.get(&(1, "NSE_FNO")).map(Deref::deref),
        Some("NIFTY-26Nov2026-24000-CE")
    );
    assert!(loaded.get(&(2, "NSE_FNO")).is_none());
    assert!(loaded.get(&(3, "NSE_FNO")).is_none());

    // Publishing an empty map clears all previous entries.
    assert_eq!(
        publish_candle_contract_labels(CandleContractLabels::default()),
        0
    );
}

#[test]
fn test_publish_candle_contract_labels_if_empty_boundary_cas_semantics() {
    let _guard = LABELS_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = publish_candle_contract_labels(CandleContractLabels::default());

    let mut first = CandleContractLabels::default();
    first.insert((10, "IDX_I"), Arc::from("NIFTY"));
    assert!(publish_candle_contract_labels_if_empty(first));

    let mut second = CandleContractLabels::default();
    second.insert((20, "IDX_I"), Arc::from("BANKNIFTY"));
    assert!(
        !publish_candle_contract_labels_if_empty(second),
        "must not overwrite a non-empty published table"
    );
    assert_eq!(
        candle_contract_labels()
            .get(&(10, "IDX_I"))
            .map(Deref::deref),
        Some("NIFTY")
    );

    let _ = publish_candle_contract_labels(CandleContractLabels::default());
}

#[test]
fn test_candle_contract_labels_boundary_reads_latest_published() {
    let _guard = LABELS_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = publish_candle_contract_labels(CandleContractLabels::default());
    assert!(candle_contract_labels().is_empty());

    let mut map = CandleContractLabels::default();
    map.insert((2885, "NSE_EQ"), Arc::from("RELIANCE"));
    let _ = publish_candle_contract_labels(map);
    assert_eq!(
        candle_contract_labels()
            .get(&(2885, "NSE_EQ"))
            .map(Deref::deref),
        Some("RELIANCE")
    );

    let _ = publish_candle_contract_labels(CandleContractLabels::default());
}
