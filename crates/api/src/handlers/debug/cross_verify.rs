//! `GET /api/debug/cross-verify/latest`: the newest daily price check
//! against Dhan's own record, read from the row the check saves.
//!
//! Until 2026-12-24 this read files under `data/cross-verify/` that a check
//! deleted in July wrote, so it answered "no run yet" although a check runs
//! every trading day.

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use serde_json::{Map, Value, json};

use super::{DEBUG_HEAVY_SEMAPHORE, service_unavailable_json};
use crate::handlers::speed_health::daily_checks::cross_verify_sql;
use crate::handlers::speed_health::{QueryOutcome, ist_now_secs, query_rows};
use crate::state::SharedAppState;

/// How far back the newest check is looked for.
const LOOKBACK_DAYS: i64 = 30;

/// The newest check as a JSON body, or `None` when no row came back.
///
/// `differences` is the row's own count of prices that did not match; `null`
/// when the row does not carry one. `check` is the whole row by column name.
fn newest_check_body(columns: &[String], rows: &[Vec<Value>]) -> Option<String> {
    let row = rows.first()?;
    let check: Map<String, Value> = columns.iter().cloned().zip(row.iter().cloned()).collect();
    let field = |name: &str| check.get(name).cloned().unwrap_or(Value::Null);
    let date = check
        .get("trading_date_ist")
        .and_then(Value::as_str)
        .and_then(|text| text.get(..10))
        .map_or(Value::Null, Value::from);
    Some(
        json!({
            "date": date,
            "outcome": field("outcome"),
            "differences": field("cells_diverged"),
            "check": check,
        })
        .to_string(),
    )
}

/// Answers with the newest check: 200 with its row, 404 when none was saved
/// in the last [`LOOKBACK_DAYS`] days, 503 when the database could not be
/// read. One bounded query; read-only; never cached.
pub async fn cross_verify_latest(State(state): State<SharedAppState>) -> impl IntoResponse {
    let Ok(_permit) = DEBUG_HEAVY_SEMAPHORE.try_acquire() else {
        return service_unavailable_json(
            "cross_verify_latest_concurrency",
            "{\"error\":\"too many concurrent cross-verify reads\"}",
        );
    };
    let headers = [
        (header::CONTENT_TYPE, "application/json"),
        (header::CACHE_CONTROL, "no-store"),
    ];
    let cfg = state.questdb_config();
    let base_url = format!("http://{}:{}", cfg.host, cfg.http_port);
    let sql = cross_verify_sql(ist_now_secs(), LOOKBACK_DAYS);
    match query_rows(state.questdb_http_client(), &base_url, &sql).await {
        QueryOutcome::Rows { columns, rows } => match newest_check_body(&columns, &rows) {
            Some(body) => (StatusCode::OK, headers, body),
            None => (
                StatusCode::NOT_FOUND,
                headers,
                "{\"error\":\"no cross-verify run in the last 30 days\"}".to_string(),
            ),
        },
        QueryOutcome::Missing => (
            StatusCode::NOT_FOUND,
            headers,
            "{\"error\":\"no cross-verify run saved yet\"}".to_string(),
        ),
        QueryOutcome::Refused | QueryOutcome::Unreachable => service_unavailable_json(
            "cross_verify_latest_read",
            "{\"error\":\"cross-verify read failed\"}",
        ),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::feed_state::FeedRuntimeState;
    use std::sync::Arc;
    use tickvault_common::config::{DhanConfig, FeedsConfig, InstrumentConfig, QuestDbConfig};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// App state whose database is on this local port.
    pub(in super::super) fn state_with_port(http_port: u16) -> SharedAppState {
        SharedAppState::new_with_feed_runtime(
            QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port,
                pg_port: 8812,
                ilp_port: 9009,
            },
            DhanConfig {
                websocket_url: "wss://api-feed.dhan.co".to_string(),
                order_update_websocket_url: "wss://api-order-update.dhan.co".to_string(),
                rest_api_base_url: "https://api.dhan.co/v2".to_string(),
                auth_base_url: "https://auth.dhan.co".to_string(),
                instrument_csv_url: "https://images.dhan.co/api-data/api-scrip-master-detailed.csv"
                    .to_string(),
                instrument_csv_fallback_url: "https://images.dhan.co/api-data/api-scrip-master.csv"
                    .to_string(),
                max_instruments_per_connection: 5000,
                max_websocket_connections: 5,
                sandbox_base_url: String::new(),
            },
            InstrumentConfig {
                daily_download_time: "08:55:00".to_string(),
                csv_cache_directory: "/tmp/tv-cache".to_string(),
                csv_cache_filename: "instruments.csv".to_string(),
                csv_download_timeout_secs: 120,
                build_window_start: "08:25:00".to_string(),
                build_window_end: "08:55:00".to_string(),
            },
            Arc::new(crate::state::SystemHealthStatus::new()),
            Arc::new(FeedRuntimeState::from_config(&FeedsConfig::default())),
        )
    }

    /// Answers one request with `body` and returns the request line it saw.
    async fn answer_once(body: &'static str) -> (u16, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.expect("read");
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.expect("write");
            let request = String::from_utf8_lossy(&buf[..n]);
            request.lines().next().unwrap_or("").to_string()
        });
        (port, seen)
    }

    async fn call(port: u16) -> (StatusCode, String) {
        let response = cross_verify_latest(State(state_with_port(port)))
            .await
            .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("body");
        (status, String::from_utf8(body.to_vec()).expect("utf8"))
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: serializes the shared debug-read permits across tests; each tokio::test is its own current-thread runtime.
    async fn test_regression_cross_verify_latest_reads_the_saved_daily_row() {
        let _guard = super::super::tests::env_guard();
        let (port, seen) = answer_once(
            r#"{"columns":[{"name":"trading_date_ist"},{"name":"outcome"},{"name":"cells_diverged"},{"name":"minutes_compared"}],"dataset":[["2026-12-23T00:00:00.000000Z","diverged",412,81000]]}"#,
        )
        .await;
        let (status, body) = call(port).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(v["date"], "2026-12-23");
        assert_eq!(v["outcome"], "diverged");
        assert_eq!(v["differences"], 412);
        assert_eq!(v["check"]["minutes_compared"], 81_000);
        let line = seen.await.expect("mock");
        assert!(line.contains("dhan_live_crossverify_daily"), "{line}");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // APPROVED: as above.
    async fn test_cross_verify_latest_tells_no_run_from_an_unreadable_database() {
        let _guard = super::super::tests::env_guard();
        let (port, _seen) =
            answer_once(r#"{"columns":[{"name":"trading_date_ist"}],"dataset":[]}"#).await;
        assert_eq!(call(port).await.0, StatusCode::NOT_FOUND);
        let (port, _seen) =
            answer_once(r#"{"error":"table does not exist [table=x]","position":0}"#).await;
        assert_eq!(call(port).await.0, StatusCode::NOT_FOUND);
        let (port, _seen) = answer_once(r#"{"error":"out of memory","position":0}"#).await;
        assert_eq!(call(port).await.0, StatusCode::SERVICE_UNAVAILABLE);
        // Nothing listens on port 1.
        assert_eq!(call(1).await.0, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn test_newest_check_body_keeps_a_missing_count_null() {
        let columns = vec!["outcome".to_string()];
        assert_eq!(newest_check_body(&columns, &[]), None);
        let body = newest_check_body(&columns, &[vec![json!("clean")]]).expect("a row");
        let v: Value = serde_json::from_str(&body).expect("json");
        assert!(v["date"].is_null() && v["differences"].is_null());
        assert_eq!(v["outcome"], "clean");
    }
}
