//! Wave 51 integration tests for `tickvault-api` Choice B (`07:30 IST`) midnight
//! rollover behavior across `fno_stocks`, `stock_movers`, `option_chain_page`,
//! and `speed_health`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{NaiveDate, NaiveDateTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use tickvault_api::handlers::fno_stocks::{closed_read_anchor, fno_underlying_artifact_path};
use tickvault_api::handlers::option_chain_page::ban_date_for_snapshot;
use tickvault_api::handlers::speed_health::late_quotes_in_raw_only;
use tickvault_api::handlers::stock_movers::{
    INDEX_MAPPING_PREFIX, LiveClock, build_live_universe_in, closed_read_key, restamped,
};
use tickvault_api::state::{SharedAppState, SystemHealthStatus};
use tickvault_common::config::{DhanConfig, InstrumentConfig, QuestDbConfig};
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::operator_movers_universe::UniversePrices;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;

fn ist_dt(text: &str) -> NaiveDateTime {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").expect("valid IST datetime")
}

fn ist_secs(text: &str) -> i64 {
    ist_dt(text).and_utc().timestamp()
}

fn ist_clock(text: &str, market_open: bool) -> LiveClock {
    let now_ist = ist_dt(text);
    LiveClock {
        market_open,
        now_ist,
        now_epoch: now_ist.and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64,
    }
}

fn mock_state(port: u16) -> SharedAppState {
    SharedAppState::new(
        QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: port,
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
            csv_cache_directory: std::env::temp_dir().display().to_string(),
            csv_cache_filename: "test.csv".to_owned(),
            csv_download_timeout_secs: 30,
            build_window_start: "06:00:00".to_owned(),
            build_window_end: "09:15:00".to_owned(),
        },
        Arc::new(SystemHealthStatus::new()),
    )
}

async fn counting_questdb_server(body: String) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0u8; 16 * 1024];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    (port, hits)
}

#[test]
fn test_wave51_closed_read_anchor_rollover_boundaries() {
    let dec31_end = ist_dt("2026-12-31 23:59:59");
    // Post-midnight through 07:29:59 anchors back to prev_day 23:59:59 (including year rollover).
    assert_eq!(closed_read_anchor(ist_dt("2027-01-01 00:00:00")), dec31_end);
    assert_eq!(closed_read_anchor(ist_dt("2027-01-01 00:20:00")), dec31_end);
    assert_eq!(closed_read_anchor(ist_dt("2027-01-01 07:29:59")), dec31_end);

    // Exactly 07:30:00 and later stay untouched on the new calendar day.
    assert_eq!(
        closed_read_anchor(ist_dt("2027-01-01 07:30:00")),
        ist_dt("2027-01-01 07:30:00")
    );
    assert_eq!(
        closed_read_anchor(ist_dt("2027-01-01 15:45:00")),
        ist_dt("2027-01-01 15:45:00")
    );
    assert_eq!(closed_read_anchor(dec31_end), dec31_end);

    // Leap-year March 1 -> Feb 29 boundary.
    assert_eq!(
        closed_read_anchor(ist_dt("2028-03-01 00:10:00")),
        ist_dt("2028-02-29 23:59:59")
    );
    assert_eq!(
        closed_read_anchor(ist_dt("2028-03-01 07:30:00")),
        ist_dt("2028-03-01 07:30:00")
    );
}

#[tokio::test]
async fn test_wave51_stock_movers_closed_read_key_restamped_and_universe_across_midnight() {
    let dir = std::env::temp_dir().join(format!("tv-api-wave51-movers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");

    let fno_json = r#"{"count":1,"mappings":[
        {"index_name":"FNO_UNDERLYING","symbol":"RELIANCE","isin":"INE002A01018","security_id":2885,"exchange_segment":1}
    ]}"#;
    std::fs::write(fno_underlying_artifact_path(&dir, "2026-12-31"), fno_json)
        .expect("write dec 31 fno list");

    let mapping_json = r#"{"trading_date_ist":"2026-12-31","resolved":1,"unresolved":0,"mappings":[
        {"index_name":"Nifty 50","symbol":"RELIANCE","security_id":2885,"exchange_segment":1}
    ]}"#;
    std::fs::write(
        dir.join(format!("{INDEX_MAPPING_PREFIX}2026-12-31.json")),
        mapping_json,
    )
    .expect("write dec 31 mapping");

    let db_body = serde_json::json!({
        "dataset": [
            [2885, "NSE_EQ", 1455.0, 1400.0, 1205000, 1431.0, "2026-12-31T15:42:10.000000Z"]
        ]
    })
    .to_string();
    let (port, hits) = counting_questdb_server(db_body).await;
    let state = mock_state(port);

    // Dec 31 23:55:00 -> Jan 1 00:00:00, 00:20:00, 07:29:59 share identical ClosedReadKey.
    let c_2355 = ist_clock("2026-12-31 23:55:00", false);
    let c_0000 = ist_clock("2027-01-01 00:00:00", false);
    let c_0020 = ist_clock("2027-01-01 00:20:00", false);
    let c_072959 = ist_clock("2027-01-01 07:29:59", false);
    let c_0730 = ist_clock("2027-01-01 07:30:00", false);

    let key = closed_read_key(c_2355).expect("23:55 key");
    assert_eq!(key.date_ist, "2026-12-31");
    assert_eq!(key.window_end_ist_secs, ist_secs("2026-12-31 15:45:00"));
    assert_eq!(closed_read_key(c_0000), Some(key.clone()));
    assert_eq!(closed_read_key(c_0020), Some(key.clone()));
    assert_eq!(closed_read_key(c_072959), Some(key.clone()));
    assert_eq!(closed_read_key(c_0730), None);

    // Build universe at Dec 31 23:55:00 and restamp across midnight with zero DB hits.
    let u_2355 = build_live_universe_in(&state, c_2355, &dir).await;
    assert_eq!(u_2355.trading_date_ist, "2026-12-31");
    assert!(!u_2355.market_open);
    let UniversePrices::Rows { rows } = &u_2355.prices else {
        panic!("expected priced rows at 23:55, got {:?}", u_2355.prices);
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].security_id, 2885);

    let hits_after_2355 = hits.load(Ordering::SeqCst);
    let reused_0020 = restamped(&u_2355, &key, c_0020).expect("restamp at 00:20");
    assert_eq!(reused_0020.trading_date_ist, "2026-12-31");
    assert_eq!(reused_0020.observed_at_epoch_secs, c_0020.now_epoch);
    assert_eq!(
        reused_0020.read_at_ist_secs,
        ist_secs("2026-12-31 23:59:59")
    );
    assert_eq!(reused_0020.prices, u_2355.prices);
    assert!(restamped(&u_2355, &key, c_072959).is_some());
    assert!(restamped(&u_2355, &key, c_0730).is_none());
    assert_eq!(hits.load(Ordering::SeqCst), hits_after_2355);

    // Direct cold build at 2027-01-01 00:20:00 loads Dec 31 artifacts and rows.
    let u_0020 = build_live_universe_in(&state, c_0020, &dir).await;
    assert_eq!(u_0020.trading_date_ist, "2026-12-31");
    assert_eq!(u_0020.observed_at_epoch_secs, c_0020.now_epoch);
    assert_eq!(u_0020.prices, u_2355.prices);

    // At 2027-01-01 07:30:00, live build rolls cleanly to BeforeSession on Jan 1 with zero DB hits.
    let hits_before_0730 = hits.load(Ordering::SeqCst);
    let u_0730 = build_live_universe_in(&state, c_0730, &dir).await;
    assert_eq!(u_0730.trading_date_ist, "2027-01-01");
    assert_eq!(u_0730.prices, UniversePrices::BeforeSession);
    assert_eq!(hits.load(Ordering::SeqCst), hits_before_0730);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_wave51_ban_date_for_snapshot_day_and_0730_fallback() {
    let dec31 = NaiveDate::from_ymd_opt(2026, 12, 31).expect("dec31");
    let jan01 = NaiveDate::from_ymd_opt(2027, 1, 1).expect("jan01");
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch");

    let dec31_day = ist_secs("2026-12-31 00:00:00").div_euclid(SECS_PER_DAY);
    let jan01_day = ist_secs("2027-01-01 00:00:00").div_euclid(SECS_PER_DAY);

    // Valid non-negative snapshot day always resolves directly to that snapshot's date.
    assert_eq!(
        ban_date_for_snapshot(dec31_day, ist_secs("2027-01-01 00:25:00") * NANOS_PER_SEC),
        dec31
    );
    assert_eq!(
        ban_date_for_snapshot(dec31_day, ist_secs("2027-01-01 08:00:00") * NANOS_PER_SEC),
        dec31
    );
    assert_eq!(
        ban_date_for_snapshot(jan01_day, ist_secs("2027-01-01 00:25:00") * NANOS_PER_SEC),
        jan01
    );
    assert_eq!(
        ban_date_for_snapshot(0, ist_secs("2027-01-01 00:25:00") * NANOS_PER_SEC),
        epoch
    );

    // Negative snapshot_ist_day falls back to archive_session_day_0730(now_ist_ns).
    assert_eq!(
        ban_date_for_snapshot(-1, ist_secs("2027-01-01 00:00:00") * NANOS_PER_SEC),
        dec31
    );
    assert_eq!(
        ban_date_for_snapshot(-1, ist_secs("2027-01-01 00:25:00") * NANOS_PER_SEC),
        dec31
    );
    assert_eq!(
        ban_date_for_snapshot(-1, ist_secs("2027-01-01 07:29:59") * NANOS_PER_SEC),
        dec31
    );
    assert_eq!(
        ban_date_for_snapshot(-1, ist_secs("2027-01-01 07:30:00") * NANOS_PER_SEC),
        jan01
    );
    assert_eq!(
        ban_date_for_snapshot(-1, ist_secs("2027-01-01 15:45:00") * NANOS_PER_SEC),
        jan01
    );

    // Overflowing snapshot_ist_day falls back cleanly without panicking.
    assert_eq!(
        ban_date_for_snapshot(i64::MAX, ist_secs("2027-01-01 07:29:59") * NANOS_PER_SEC),
        dec31
    );
    assert_eq!(
        ban_date_for_snapshot(i64::MAX, ist_secs("2027-01-01 07:30:00") * NANOS_PER_SEC),
        jan01
    );
}

#[test]
fn test_wave51_late_quotes_in_raw_only_midnight_rollover() {
    let dec31 = NaiveDate::from_ymd_opt(2026, 12, 31).expect("dec31");
    let jan01 = NaiveDate::from_ymd_opt(2027, 1, 1).expect("jan01");

    // start = Some(2027-01-01): 00:00..07:29:59 Jan 1 stays on Dec 31 -> false; 07:30 -> true.
    assert!(!late_quotes_in_raw_only(
        Some(jan01),
        ist_secs("2026-12-31 23:55:00")
    ));
    assert!(!late_quotes_in_raw_only(
        Some(jan01),
        ist_secs("2027-01-01 00:00:00")
    ));
    assert!(!late_quotes_in_raw_only(
        Some(jan01),
        ist_secs("2027-01-01 00:20:00")
    ));
    assert!(!late_quotes_in_raw_only(
        Some(jan01),
        ist_secs("2027-01-01 07:29:59")
    ));
    assert!(late_quotes_in_raw_only(
        Some(jan01),
        ist_secs("2027-01-01 07:30:00")
    ));
    assert!(late_quotes_in_raw_only(
        Some(jan01),
        ist_secs("2027-01-01 09:15:00")
    ));

    // start = Some(2026-12-31): already active on Dec 31 and throughout Jan 1 rollover.
    assert!(late_quotes_in_raw_only(
        Some(dec31),
        ist_secs("2027-01-01 00:20:00")
    ));
    assert!(late_quotes_in_raw_only(
        Some(dec31),
        ist_secs("2027-01-01 07:29:59")
    ));
    assert!(late_quotes_in_raw_only(
        Some(dec31),
        ist_secs("2027-01-01 07:30:00")
    ));

    // start = None: never active.
    assert!(!late_quotes_in_raw_only(
        None,
        ist_secs("2027-01-01 07:30:00")
    ));
}
