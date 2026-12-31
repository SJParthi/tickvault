//! Live Board JSON snapshot — `GET /api/board/data`.
//!
//! The single aggregation endpoint the `/board` operator webpage polls every
//! ~3 seconds. Cold-path only, strictly read-only, best-effort with HONEST
//! nulls: any source that cannot be read (QuestDB down, no groww status
//! files, non-Linux host) degrades to `null` / an empty list — a number is
//! NEVER fabricated.
//!
//! Public-route posture mirrors the existing `GET /api/feeds/health` read
//! (operator 2026-06-23 "public read, authed toggle"): the payload carries
//! only numbers, fixed labels, and short sanitized ascii tags. The raw error
//! log surface is deliberately NOT duplicated here — the `/board` page
//! client-fetches the EXISTING bearer-gated `/api/debug/logs/jsonl/latest`
//! (2026-07-04 security trim respected).
//!
//! Sources aggregated:
//! - status: boot epoch (`SystemHealthStatus::boot_epoch_secs`), build sha
//!   (`tickvault_common::build_info`), trading-session flag, `/proc` RSS.
//! - feeds: the existing [`super::feeds::get_feeds_health`] response, reused
//!   verbatim (no forked verdict logic).
//! - db: sealed 1m candles via QuestDB HTTP `/exec` with a
//!   bounded timeout (reuses `super::stats::query_count`).
//!
//! (The `connections` + `race` sections were removed 2026-07-17 — dashboard
//! tidy: their producers, the Groww sidecar `groww-status.json` files and
//! the shadow-parity `parity-<date>.tsv`, were deleted with the live feeds
//! (Groww 2026-07-15; the §35 shadow client with it), so both fields could
//! only ever serve permanent empty/null values.)

use axum::Json;
use axum::extract::State;
use serde::Serialize;

use crate::state::SharedAppState;

/// "System status" strip values.
#[derive(Debug, Serialize)]
pub struct BoardStatus {
    /// Seconds since boot; `null` until the boot epoch is stamped.
    pub uptime_secs: Option<u64>,
    /// Short (7-char) build git sha from `build_info`.
    pub build_sha_short: &'static str,
    /// Trading session open right now (weekend + NSE-holiday aware).
    pub market_open: bool,
    /// Process resident memory in bytes from `/proc/self/status`; `null` on
    /// hosts without procfs (macOS dev). CPU% is deliberately OMITTED — no
    /// cheap dependency-free source exists, and we never fake a number.
    pub mem_rss_bytes: Option<u64>,
}

/// QuestDB persistence counters for the "vault" panel.
#[derive(Debug, Serialize)]
pub struct BoardDb {
    /// True when QuestDB answered the probe this poll.
    pub reachable: bool,
    /// 1m candles sealed since IST midnight; `null` on query failure.
    pub candles_1m_today: Option<u64>,
    /// Cross-fill rows recorded since IST midnight (`cross_fill_audit`);
    /// `null` when the table is absent or unreadable (never fabricated as 0).
    pub cross_fill_today: Option<u64>,
    /// Empty list when `cross_fill_today` is known (`Some`), `null` when the
    /// table is absent or unreadable — keeps `/board`'s cross-fill tile honest
    /// without adding any client JS.
    pub cross_fill_events: Option<Vec<String>>,
    // `ticks_today` tile RETIRED 2026-07-19 (BATCH-5): the `ticks` writer was
    // deleted 2026-07-17 (dead live-WS sweep), so `ticks` receives no new
    // rows — the count would be a permanently-stale/zero "live ticks captured
    // today" number, i.e. a false-OK. Retired rather than repointed at another
    // table (repointing a "ticks" label at candles would be a different lie).
}

/// The full `GET /api/board/data` payload.
#[derive(Debug, Serialize)]
pub struct BoardDataResponse {
    pub status: BoardStatus,
    /// The existing `/api/feeds/health` payload, embedded verbatim.
    pub feeds: super::feeds::FeedsHealthResponse,
    pub db: BoardDb,
}

/// Bounded wait time (seconds) to acquire [`SharedAppState::board_refresh`]
/// before returning a cached fallback or `503 Service Unavailable`, preventing
/// unbounded FIFO waiter queues under slow QuestDB.
const BOARD_REFRESH_LOCK_TIMEOUT_SECS: u64 = 3;

/// `GET /api/board/data` — the Live Board snapshot. Best-effort everywhere:
/// every failing source degrades to `null`/empty, the endpoint always
/// answers 200 with whatever is truthfully known.
///
/// 2026-07-09 follow-up (closes the #1458 HIGH residual): the computed 200
/// body is TTL-cached (2s, single slot in [`SharedAppState`]) and the route
/// rides the shared `crate::public_guard` rate limiter (route_layer, before
/// this handler). Wave-43 hardening: cache misses are single-flighted via
/// [`SharedAppState::board_refresh`] so concurrent burst requests execute O(1)
/// QuestDB passes instead of O(burst) without cross-instance lock contention.
/// A cache HIT performs zero QuestDB round-trips and zero file I/O; the
/// always-200 honest-nulls contract is unchanged (a DB-down null body is
/// deliberately cached too). The /board page polls every ~3s > the 2s TTL, so
/// a single legit tab still sees fresh data on every poll.
// TEST-EXEMPT: covered by #[tokio::test] test_board_data_cache_hit_skips_recompute (the pub-fn-test-guard greps #[test] files only, not #[tokio::test]).
pub async fn board_data(State(state): State<SharedAppState>) -> axum::response::Response {
    use axum::response::IntoResponse;

    if let Some(body) = state.board_cache().get() {
        crate::api_metrics::inc_cache_hit(crate::api_metrics::CacheHitEndpoint::Board);
        return crate::response_cache::cached_json_response(body, "hit");
    }

    // Single flight: one pass at a time per SharedAppState, bounded so slow
    // QuestDB never builds an unbounded FIFO waiter queue.
    let Ok(_flight) = tokio::time::timeout(
        std::time::Duration::from_secs(BOARD_REFRESH_LOCK_TIMEOUT_SECS),
        state.board_refresh().lock(),
    )
    .await
    else {
        if let Some(body) = state.board_cache().get() {
            crate::api_metrics::inc_cache_hit(crate::api_metrics::CacheHitEndpoint::Board);
            return crate::response_cache::cached_json_response(body, "hit");
        }
        return crate::response_cache::single_flight_busy_response();
    };
    if let Some(body) = state.board_cache().get() {
        crate::api_metrics::inc_cache_hit(crate::api_metrics::CacheHitEndpoint::Board);
        return crate::response_cache::cached_json_response(body, "hit");
    }

    let snapshot = compute_board_data(&state).await;
    match serde_json::to_string(&snapshot) {
        Ok(body) => {
            state.board_cache().put(body.clone());
            crate::response_cache::cached_json_response(body, "miss")
        }
        // Practically unreachable (plain structs of numbers/strings) — fall
        // through to the uncached Json path rather than 500 on a cache
        // problem; never cache a body we could not serialize.
        Err(_) => Json(snapshot).into_response(),
    }
}

/// Runs the full board aggregation (feeds + files + 3 QuestDB queries).
/// Extracted from the handler so the cache wrapper stays thin and the
/// existing null-contract test exercises the computation directly.
// TEST-EXEMPT: covered by #[tokio::test] test_compute_board_data_all_sources_down_returns_nulls_not_panics (the pub-fn-test-guard greps #[test] files only, not #[tokio::test]).
pub(crate) async fn compute_board_data(state: &SharedAppState) -> BoardDataResponse {
    let state = state.clone();
    // Feeds: reuse the existing health aggregation verbatim.
    let feeds = super::feeds::get_feeds_health(State(state.clone())).await.0;
    let market_open = feeds.market_open;

    // Uptime from the boot-epoch stamp (0 = not stamped yet → null).
    let boot = state.health_status().boot_epoch_secs();
    let now_secs = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0);
    let uptime_secs = (boot > 0 && now_secs >= boot).then(|| now_secs - boot);

    // QuestDB counts — three bounded queries, concurrently (max one timeout).
    let cfg = state.questdb_config();
    let base_url = format!("http://{}:{}", cfg.host, cfg.http_port);
    // The shared pooled client; `query_count` sets the per-request timeout.
    let client = state.questdb_http_client();
    let midnight = ist_today_midnight_literal();
    // `ticks_today` tile retired 2026-07-19 (BATCH-5) — the ticks writer is
    // gone, so no ticks query is issued anymore.
    let candles_sql = format!("SELECT count() FROM candles_1m WHERE ts >= '{midnight}'");
    let cross_fill_sql = format!("SELECT count() FROM cross_fill_audit WHERE ts >= '{midnight}'");
    let (probe, candles_1m_today, cross_fill_today) = tokio::join!(
        super::stats::query_count(client, &base_url, "SHOW TABLES"),
        super::stats::query_count(client, &base_url, &candles_sql),
        super::stats::query_count(client, &base_url, &cross_fill_sql),
    );
    let cross_fill_events = cross_fill_today.map(|_| Vec::new());

    BoardDataResponse {
        status: BoardStatus {
            uptime_secs,
            build_sha_short: tickvault_common::build_info::build_git_sha_short(),
            market_open,
            // Sweep S5: the procfs read runs off the shared worker.
            mem_rss_bytes: tickvault_storage::off_worker::off_worker(read_proc_rss_bytes),
        },
        feeds,
        db: BoardDb {
            reachable: probe.is_some(),
            candles_1m_today,
            cross_fill_today,
            cross_fill_events,
        },
    }
}

/// Resident memory of this process in bytes; `None` on hosts without procfs.
fn read_proc_rss_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_vmrss_kib(&text).map(|kib| kib.saturating_mul(1024))
}

/// Extracts the `VmRSS:  NNNN kB` value (kibibytes) from `/proc/self/status`.
fn parse_vmrss_kib(status_text: &str) -> Option<u64> {
    status_text.lines().find_map(|line| {
        let rest = line.strip_prefix("VmRSS:")?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    })
}

/// Session day's IST midnight as a QuestDB timestamp literal for `utc_now`.
/// Uses [`tickvault_common::session_window::archive_session_day`] so the
/// `00:00–00:35` IST post-MCX closeout (and pre-08:00 rollover) keeps reading
/// the ending session day instead of zeroing out board counters at midnight.
fn ist_session_midnight_literal_at(utc_now: chrono::DateTime<chrono::Utc>) -> String {
    use chrono::Timelike;
    let ist_now =
        utc_now + chrono::Duration::nanoseconds(tickvault_common::constants::IST_UTC_OFFSET_NANOS);
    let session_day = tickvault_common::session_window::archive_session_day(
        ist_now.date_naive(),
        ist_now.num_seconds_from_midnight(),
    );
    format!("{}T00:00:00.000000Z", session_day.format("%Y-%m-%d"))
}

/// Active session day's IST midnight as a QuestDB timestamp literal.
fn ist_today_midnight_literal() -> String {
    ist_session_midnight_literal_at(chrono::Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_board_uses_the_shared_client_and_builds_none() {
        // 2026-10-02: the board handler sent each miss on a freshly built
        // client. Production must use the shared pooled one.
        let source = include_str!("board.rs");
        let production = source
            .split_once("\n#[cfg(test)]\nmod tests")
            .map_or(source, |(before, _)| before);
        let builder_free: String = production
            .split("\n#[cfg(test)]\n")
            .enumerate()
            .map(|(i, part)| {
                if i == 0 {
                    part
                } else {
                    part.split_once("\n\u{7d}\n").map_or("", |(_, rest)| rest)
                }
            })
            .collect();
        assert!(
            !builder_free.contains("Client::builder"),
            "the board handler must not build an HTTP client in production"
        );
        assert!(
            production.contains("state.questdb_http_client()"),
            "the board handler must use the shared QuestDB client"
        );
    }
    use crate::feed_state::FeedRuntimeState;
    use std::sync::Arc;
    use tickvault_common::config::{DhanConfig, FeedsConfig, InstrumentConfig, QuestDbConfig};

    fn test_state() -> SharedAppState {
        let health = Arc::new(crate::state::SystemHealthStatus::new());
        SharedAppState::new_with_feed_runtime(
            QuestDbConfig {
                host: "127.0.0.1".to_string(),
                // A port nothing listens on → connection refused fast, so the
                // "QuestDB down" path is exercised without a real server.
                http_port: 1,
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
            health,
            Arc::new(FeedRuntimeState::from_config(&FeedsConfig::default())),
        )
    }

    /// Like [`test_state`] but pointing QuestDB at a specific mock port.
    fn test_state_with_port(http_port: u16) -> SharedAppState {
        let health = Arc::new(crate::state::SystemHealthStatus::new());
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
            health,
            Arc::new(FeedRuntimeState::from_config(&FeedsConfig::default())),
        )
    }

    /// Multi-request mock QuestDB serving one canned response per connection,
    /// then EXHAUSTING (further connections are refused) — the same
    /// mock-exhaustion proof pattern as the stats/quote cache tests (#1458).
    async fn start_multi_mock_server(responses: Vec<&'static str>) -> u16 {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind should succeed");
        let port = listener.local_addr().expect("local_addr").port();

        tokio::spawn(async move {
            for body in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        port
    }

    /// 2026-07-09 follow-up: a second `board_data` call inside the 2s TTL
    /// must be a cache HIT — byte-identical body with ZERO QuestDB
    /// round-trips and zero recompute. The mock serves EXACTLY the 3
    /// responses of the first pass; an uncached second pass would hit the
    /// exhausted server and produce the differing reachable=false/null body.
    #[tokio::test]
    async fn test_board_data_cache_hit_skips_recompute() {
        let port = start_multi_mock_server(vec![
            r#"{"dataset":[["ticks"],["candles_1m"]]}"#,
            r#"{"dataset":[[123456]]}"#,
            r#"{"dataset":[[7890]]}"#,
        ])
        .await;
        let state = test_state_with_port(port);

        let first = board_data(State(state.clone())).await;
        assert_eq!(first.status(), axum::http::StatusCode::OK);
        assert_eq!(
            first
                .headers()
                .get(crate::response_cache::CACHE_MARKER_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("miss"),
            "first call must be a cache miss"
        );
        let first_body = axum::body::to_bytes(first.into_body(), 256 * 1024)
            .await
            .expect("first body readable");
        assert!(
            String::from_utf8_lossy(&first_body).contains("\"reachable\":true"),
            "first (computed) body must reflect the mocked reachable QuestDB"
        );

        // Mock exhausted — only the cache can reproduce this body.
        let second = board_data(State(state)).await;
        assert_eq!(second.status(), axum::http::StatusCode::OK);
        assert_eq!(
            second
                .headers()
                .get(crate::response_cache::CACHE_MARKER_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("hit"),
            "second call inside the TTL must be a cache hit"
        );
        let second_body = axum::body::to_bytes(second.into_body(), 256 * 1024)
            .await
            .expect("second body readable");
        assert_eq!(
            first_body, second_body,
            "cache hit must return the byte-identical body without recompute"
        );
    }

    /// Every source down must degrade to honest nulls, never a panic and
    /// never a fabricated zero. `test_state` points QuestDB at port 1, so
    /// every probe is refused immediately.
    ///
    /// Restored 2026-08-21: this test was deleted alongside the cross-fill
    /// tile, but its subject is the always-200-honest-nulls contract, which
    /// has nothing to do with cross-fill. Its `TEST-EXEMPT` reference on
    /// `compute_board_data` had been left pointing at a test that no longer
    /// existed — a coverage claim with nothing behind it.
    #[tokio::test]
    async fn test_compute_board_data_all_sources_down_returns_nulls_not_panics() {
        let state = test_state();
        let body = compute_board_data(&state).await;
        assert!(
            !body.db.reachable,
            "a refused QuestDB connection must report unreachable"
        );
        assert!(
            body.db.candles_1m_today.is_none(),
            "a failed count query must be null, never a fabricated 0"
        );
        assert!(
            body.db.cross_fill_today.is_none(),
            "a failed cross_fill query must be null, never a fabricated 0"
        );
        assert!(body.db.cross_fill_events.is_none());
        // The endpoint still answers with whatever IS known.
        assert!(!body.status.build_sha_short.is_empty());
    }

    #[tokio::test]
    async fn test_compute_board_data_cross_fill_today_handles_present_and_absent_table() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn start_query_routing_mock(cross_fill_body: &'static str) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind should succeed");
            let port = listener.local_addr().expect("local_addr").port();
            tokio::spawn(async move {
                for _ in 0..3 {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.contains("cross_fill_audit") {
                        cross_fill_body
                    } else if req.contains("candles_1m") {
                        r#"{"dataset":[[42]]}"#
                    } else {
                        r#"{"dataset":[["ticks"],["candles_1m"]]}"#
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });
            port
        }

        // Absent `cross_fill_audit` table -> honest None (never 0), while reachable & candles stay populated.
        let port_absent = start_query_routing_mock(
            r#"{"error":"table does not exist [table=cross_fill_audit]"}"#,
        )
        .await;
        let absent = compute_board_data(&test_state_with_port(port_absent)).await;
        assert!(absent.db.reachable);
        assert_eq!(absent.db.candles_1m_today, Some(42));
        assert_eq!(absent.db.cross_fill_today, None);
        assert_eq!(absent.db.cross_fill_events, None);

        // Present `cross_fill_audit` table -> populated count + empty events list.
        let port_ok = start_query_routing_mock(r#"{"dataset":[[3]]}"#).await;
        let ok = compute_board_data(&test_state_with_port(port_ok)).await;
        assert!(ok.db.reachable);
        assert_eq!(ok.db.candles_1m_today, Some(42));
        assert_eq!(ok.db.cross_fill_today, Some(3));
        assert_eq!(ok.db.cross_fill_events, Some(Vec::new()));
    }

    // (parity/scan_connections/parse_status_json test suites deleted
    // 2026-07-17 with their subject fns — dashboard tidy.)

    #[test]
    fn test_parse_vmrss_kib_extracts_value() {
        let text = "Name:\ttickvault\nVmPeak:\t  999 kB\nVmRSS:\t  123456 kB\n";
        assert_eq!(parse_vmrss_kib(text), Some(123_456));
        assert!(parse_vmrss_kib("Name:\tx\n").is_none());
    }

    #[test]
    fn test_ist_today_midnight_literal_shape() {
        let lit = ist_today_midnight_literal();
        assert_eq!(lit.len(), "2026-07-05T00:00:00.000000Z".len());
        assert!(lit.ends_with("T00:00:00.000000Z"));
        // Date prefix stays strict YYYY-MM-DD (is_valid_iso_date deleted
        // 2026-07-17 with the parity reader — inline shape check kept).
        let bytes = &lit.as_bytes()[..10];
        assert!(bytes.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        }));
    }

    #[test]
    fn test_wave48_board_ist_session_midnight_uses_archive_session_day() {
        use chrono::TimeZone;
        // 2026-12-29 00:15 IST (= 2026-12-28 18:45 UTC): post-MCX closeout keeps 2026-12-28.
        let closeout = chrono::Utc
            .with_ymd_and_hms(2026, 12, 28, 18, 45, 0)
            .unwrap();
        assert_eq!(
            ist_session_midnight_literal_at(closeout),
            "2026-12-28T00:00:00.000000Z"
        );
        // 2026-12-29 07:59:59 IST (= 2026-12-29 02:29:59 UTC): still 2026-12-28.
        let before_roll = chrono::Utc
            .with_ymd_and_hms(2026, 12, 29, 2, 29, 59)
            .unwrap();
        assert_eq!(
            ist_session_midnight_literal_at(before_roll),
            "2026-12-28T00:00:00.000000Z"
        );
        // 2026-12-29 08:00:00 IST (= 2026-12-29 02:30:00 UTC): flips to 2026-12-29.
        let at_roll = chrono::Utc
            .with_ymd_and_hms(2026, 12, 29, 2, 30, 0)
            .unwrap();
        assert_eq!(
            ist_session_midnight_literal_at(at_roll),
            "2026-12-29T00:00:00.000000Z"
        );
    }

    #[test]
    fn test_now_ist_nanos_is_ahead_of_utc() {
        // The pub(crate) IST-nanos helper (reused from feeds) must sit the
        // IST offset ahead of raw UTC nanos.
        let utc = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let ist = crate::handlers::feeds::now_ist_nanos();
        let delta = ist - utc;
        let offset = tickvault_common::constants::IST_UTC_OFFSET_NANOS;
        assert!(
            (delta - offset).abs() < 2_000_000_000,
            "IST nanos ~offset ahead of UTC (delta={delta})"
        );
    }

    #[tokio::test]
    async fn test_wave43_board_data_single_flight_deduplicates_concurrent_misses() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let queries = Arc::new(AtomicUsize::new(0));
        let queries_srv = Arc::clone(&queries);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                queries_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                let body = if req.contains("cross_fill_audit") {
                    r#"{"dataset":[[5]]}"#
                } else if req.contains("candles_1m") {
                    r#"{"dataset":[[99]]}"#
                } else {
                    r#"{"dataset":[["ticks"],["candles_1m"]]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let state = test_state_with_port(port);
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let st = state.clone();
            tasks.spawn(async move { board_data(State(st)).await });
        }
        let mut misses = 0usize;
        let mut cache_hits = 0usize;
        while let Some(res) = tasks.join_next().await {
            let resp = res.expect("task join");
            assert_eq!(resp.status(), axum::http::StatusCode::OK);
            match resp
                .headers()
                .get(crate::response_cache::CACHE_MARKER_HEADER)
                .and_then(|v| v.to_str().ok())
            {
                Some("miss") => misses += 1,
                Some("hit") => cache_hits += 1,
                other => panic!("unexpected cache header: {other:?}"),
            }
            let bytes = axum::body::to_bytes(resp.into_body(), 256 * 1024)
                .await
                .expect("body");
            assert!(String::from_utf8_lossy(&bytes).contains("\"candles_1m_today\":99"));
        }
        assert_eq!(misses, 1, "exactly one caller must run the QuestDB pass");
        assert_eq!(cache_hits, 7, "all waiting callers must hit the warm cache");
        assert_eq!(
            queries.load(Ordering::SeqCst),
            3,
            "single-flight must issue exactly 1 pass (3 queries) for an 8-request burst"
        );
    }

    #[tokio::test]
    async fn test_board_refresh_is_isolated_per_app_state() {
        let port = start_multi_mock_server(vec![
            r#"{"dataset":[["ticks"],["candles_1m"]]}"#,
            r#"{"dataset":[[7]]}"#,
            r#"{"dataset":[[1]]}"#,
        ])
        .await;
        let state_a = test_state();
        let state_b = test_state_with_port(port);

        // Holding state_a's single-flight lock must NOT block state_b.
        let _held = state_a.board_refresh().lock().await;
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            board_data(State(state_b)),
        )
        .await
        .expect("distinct SharedAppState must not block on another instance's board_refresh");
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave58_board_data_lock_timeout_returns_503_and_cached_fallback() {
        let state = test_state();
        let _held = state.board_refresh().lock().await;

        // 1. Lock held past BOARD_REFRESH_LOCK_TIMEOUT_SECS with empty cache -> 503.
        let busy = board_data(State(state.clone())).await;
        assert_eq!(busy.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            busy.headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );

        // 2. Cache populated while waiter is parked -> timeout serves warm cached fallback.
        let mut waiting = Box::pin(board_data(State(state.clone())));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut waiting)
                .await
                .is_err(),
            "waiter should park on held board_refresh lock"
        );
        state
            .board_cache()
            .put(r#"{"cached_fallback":true}"#.to_string());
        let fallback = waiting.await;
        assert_eq!(fallback.status(), axum::http::StatusCode::OK);
        assert_eq!(
            fallback
                .headers()
                .get(crate::response_cache::CACHE_MARKER_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("hit")
        );
    }
}
