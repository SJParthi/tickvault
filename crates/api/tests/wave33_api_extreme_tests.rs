//! Wave-33 Lane 5 extreme tests for `tickvault-api` (`listener.rs` & `middleware.rs`).
//!
//! Covers:
//! - Attacker 6 M8 (`crates/api/src/listener.rs`): bare-LF (`\n\n`) and mixed
//!   (`\n\r\n`) header terminators matching `hyper 1.8.1`, leading bare-LF
//!   flood rejection, and pipelined `GET`+`POST` / `GET`+`GET`+`POST` JSON body
//!   leading whitespace without false leading-CRLF flood errors or premature
//!   idle timeouts.
//! - 2026-12-24: 10,000 different ids on the quote endpoint (cache bound, right
//!   answers, and 429 past the burst through the full router).
//! - Attacker 8 M7 (`crates/api/src/middleware.rs`): rejecting duplicate
//!   `Authorization` headers across all permutations with `401 Unauthorized`.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode};
use axum::routing::get;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tower::ServiceExt;

use tickvault_api::handlers::quote::get_quote;
use tickvault_api::listener::HeaderTimeoutStream;
use tickvault_api::middleware::{ApiAuthConfig, require_bearer_auth};
use tickvault_api::public_guard::PUBLIC_API_BURST;
use tickvault_api::response_cache::QUOTE_CACHE_MAX_ENTRIES;
use tickvault_api::state::{SharedAppState, SystemHealthStatus};
use tickvault_common::config::{DhanConfig, InstrumentConfig, QuestDbConfig};

async fn ok_handler() -> &'static str {
    "ok"
}

// ---------------------------------------------------------------------------
// Item 10 (Attacker 6 M8): listener.rs bare-LF & pipelined GET+POST
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_bare_lf_header_terminator_single_split_mixed_and_leading_flood() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let permits = Arc::new(Semaphore::new(4));

    // 1. Single-read bare-LF `\n\n` disarms header deadline.
    let mut client1 = TcpStream::connect(addr).await.expect("connect1");
    let (server1, _) = listener.accept().await.expect("accept1");
    let p1 = Arc::clone(&permits).acquire_owned().await.expect("p1");
    let mut wrapped1 = HeaderTimeoutStream::new(server1, p1, Duration::from_millis(30));
    client1
        .write_all(b"GET /health HTTP/1.1\nHost: localhost\n\n")
        .await
        .expect("send bare-lf");
    let mut buf = [0u8; 128];
    let n = wrapped1.read(&mut buf).await.expect("read bare-lf");
    assert!(n > 0);
    assert!(
        wrapped1.headers_received(),
        "bare-LF \\n\\n terminator after request line must mark headers received"
    );
    // Sleeping past header_timeout must NOT cause TimedOut on a POST-style follow-up read
    // because the header deadline was disarmed.
    tokio::time::sleep(Duration::from_millis(60)).await;
    client1.write_all(b"ping").await.expect("send followup");
    let mut got = [0u8; 4];
    wrapped1
        .read_exact(&mut got)
        .await
        .expect("disarmed stream must not time out after bare-LF headers");
    assert_eq!(&got, b"ping");
    drop(wrapped1);

    // 2. Split bare-LF (`...\n` then `\n`) across two TCP reads disarms cleanly.
    let mut client2 = TcpStream::connect(addr).await.expect("connect2");
    let (server2, _) = listener.accept().await.expect("accept2");
    let p2 = Arc::clone(&permits).acquire_owned().await.expect("p2");
    let mut wrapped2 = HeaderTimeoutStream::new(server2, p2, Duration::from_millis(200));
    client2
        .write_all(b"GET /split HTTP/1.1\nHost: localhost\n")
        .await
        .expect("send part1");
    let _ = wrapped2.read(&mut buf).await.expect("read part1");
    assert!(!wrapped2.headers_received());
    client2.write_all(b"\n").await.expect("send final lf");
    let _ = wrapped2.read(&mut buf).await.expect("read part2");
    assert!(
        wrapped2.headers_received(),
        "split \\n + \\n must complete bare-LF header terminator"
    );
    drop(wrapped2);

    // 3. Mixed `\n\r\n` terminator disarms cleanly.
    let mut client3 = TcpStream::connect(addr).await.expect("connect3");
    let (server3, _) = listener.accept().await.expect("accept3");
    let p3 = Arc::clone(&permits).acquire_owned().await.expect("p3");
    let mut wrapped3 = HeaderTimeoutStream::new(server3, p3, Duration::from_millis(200));
    client3
        .write_all(b"GET /mixed HTTP/1.1\nHost: localhost\n\r\n")
        .await
        .expect("send mixed");
    let _ = wrapped3.read(&mut buf).await.expect("read mixed");
    assert!(
        wrapped3.headers_received(),
        "mixed \\n\\r\\n must mark headers received"
    );
    drop(wrapped3);

    // 4. Leading bare-LF `\n\n` alone (no request line) MUST NOT disarm,
    //    and > 8 leading `\n` bytes MUST still be rejected with InvalidData.
    let mut client4 = TcpStream::connect(addr).await.expect("connect4");
    let (server4, _) = listener.accept().await.expect("accept4");
    let p4 = Arc::clone(&permits).acquire_owned().await.expect("p4");
    let mut wrapped4 = HeaderTimeoutStream::new(server4, p4, Duration::from_millis(40));
    client4.write_all(b"\n\n").await.expect("send leading lf");
    let _ = wrapped4.read(&mut buf).await.expect("read leading lf");
    assert!(
        !wrapped4.headers_received(),
        "leading \\n\\n without request line must NOT disarm header deadline"
    );
    client4
        .write_all(b"\n\n\n\n\n\n\n")
        .await
        .expect("send lf flood");
    let err = wrapped4
        .read(&mut buf)
        .await
        .expect_err("leading LF flood > 8 bytes must fail with InvalidData");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn test_pipelined_get_then_post_json_body_whitespace_not_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let mut client = TcpStream::connect(addr).await.expect("connect");
    let (server, _) = listener.accept().await.expect("accept");
    let permits = Arc::new(Semaphore::new(1));
    let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
    // header_timeout = 25ms => idle_timeout = 150ms.
    let mut wrapped = HeaderTimeoutStream::new(server, permit, Duration::from_millis(25));

    // Client pipelines GET /1 + POST /2 headers in one write; POST /2 body arrives later.
    let pipelined_headers = b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n\
POST /api/order HTTP/1.1\r\nHost: localhost\r\nContent-Length: 24\r\n\r\n";
    client
        .write_all(pipelined_headers)
        .await
        .expect("send pipelined headers");
    let mut req_buf = vec![0u8; pipelined_headers.len()];
    wrapped
        .read_exact(&mut req_buf)
        .await
        .expect("read pipelined headers");
    assert!(wrapped.headers_received());

    // Server writes and flushes Response 1 (`200 OK` for GET /health).
    let resp1 = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    wrapped.write_all(resp1).await.expect("write resp1");
    wrapped.flush().await.expect("flush resp1");
    let mut got_resp1 = vec![0u8; resp1.len()];
    client
        .read_exact(&mut got_resp1)
        .await
        .expect("client read resp1");

    // Client delays slightly, then sends pretty-printed JSON POST body starting
    // with 12 leading `\n` bytes (> MAX_LEADING_CRLF_BYTES = 8!).
    // Must NOT fail with InvalidData or TimedOut!
    tokio::time::sleep(Duration::from_millis(40)).await;
    let json_body = b"\n\n\n\n\n\n\n\n\n\n\n\n{\"ok\":true}\n";
    assert_eq!(json_body.len(), 24);
    client.write_all(json_body).await.expect("send json body");
    let mut got_body = vec![0u8; json_body.len()];
    wrapped.read_exact(&mut got_body).await.expect(
        "pipelined POST JSON body whitespace must not be misclassified as leading CRLF flood",
    );
    assert_eq!(got_body, json_body);

    // Server writes and flushes Response 2 (`200 OK` for POST /api/order).
    wrapped.write_all(resp1).await.expect("write resp2");
    wrapped.flush().await.expect("flush resp2");
    let mut got_resp2 = vec![0u8; resp1.len()];
    client
        .read_exact(&mut got_resp2)
        .await
        .expect("client read resp2");

    // After BOTH pipelined responses flushed, keep-alive idle MUST re-arm for
    // Request 3: a stalled partial Request 3 must time out.
    client
        .write_all(b"GET /stall ")
        .await
        .expect("partial req3");
    let mut scratch = [0u8; 64];
    let _ = wrapped.read(&mut scratch).await.expect("read partial req3");
    let err = wrapped
        .read(&mut scratch)
        .await
        .expect_err("stalled Request 3 after pipelined pair must time out");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}

#[tokio::test]
async fn test_pipelined_three_requests_and_partial_pipelined_header_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let permits = Arc::new(Semaphore::new(2));

    // 1. Pipelined GET + GET + POST (bare-LF!) in one burst, followed by CRLF-heavy POST body.
    let mut client1 = TcpStream::connect(addr).await.expect("connect1");
    let (server1, _) = listener.accept().await.expect("accept1");
    let p1 = Arc::clone(&permits).acquire_owned().await.expect("p1");
    let mut wrapped1 = HeaderTimeoutStream::new(server1, p1, Duration::from_millis(25));

    let burst = b"GET /a HTTP/1.1\nHost: h\n\nGET /b HTTP/1.1\r\nHost: h\r\n\r\nPOST /c HTTP/1.1\r\nHost: h\r\nContent-Length: 16\r\n\r\n";
    client1.write_all(burst).await.expect("send 3-req burst");
    let mut got_burst = vec![0u8; burst.len()];
    wrapped1
        .read_exact(&mut got_burst)
        .await
        .expect("read burst");

    let ok_resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    for _ in 0..2 {
        wrapped1.write_all(ok_resp).await.expect("write resp");
        wrapped1.flush().await.expect("flush resp");
        let mut rbuf = vec![0u8; ok_resp.len()];
        client1.read_exact(&mut rbuf).await.expect("client read");
    }

    let post_body = b"\r\n\r\n\r\n\r\n\r\n{\"x\":1}";
    client1.write_all(post_body).await.expect("send body");
    let mut got_body = vec![0u8; post_body.len()];
    wrapped1
        .read_exact(&mut got_body)
        .await
        .expect("3rd pipelined POST body must pass cleanly");
    assert_eq!(got_body, post_body);
    drop(wrapped1);

    // 2. Pipelined GET + PARTIAL POST header: after Response 1 flushes, partial
    //    header state transfers to the idle deadline so a stalled client times out.
    let mut client2 = TcpStream::connect(addr).await.expect("connect2");
    let (server2, _) = listener.accept().await.expect("accept2");
    let p2 = Arc::clone(&permits).acquire_owned().await.expect("p2");
    let mut wrapped2 = HeaderTimeoutStream::new(server2, p2, Duration::from_millis(20));

    let partial = b"GET /1 HTTP/1.1\r\nHost: h\r\n\r\nPOST /2 HTTP/1.1\r\nHost: h";
    client2.write_all(partial).await.expect("send partial");
    let mut got_p = vec![0u8; partial.len()];
    wrapped2.read_exact(&mut got_p).await.expect("read partial");
    wrapped2.write_all(ok_resp).await.expect("write resp1");
    wrapped2.flush().await.expect("flush resp1");
    let mut rbuf = vec![0u8; ok_resp.len()];
    client2.read_exact(&mut rbuf).await.expect("read resp1");

    // Client never finishes POST /2 headers -> must time out!
    let mut scratch = [0u8; 32];
    let err = wrapped2
        .read(&mut scratch)
        .await
        .expect_err("stalled partial pipelined Request 2 must time out");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}

#[tokio::test]
async fn test_get_with_body_headers_or_junk_bytes_cannot_bypass_keepalive_idle_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let permits = Arc::new(Semaphore::new(4));
    let ok_resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

    // 1. Exact Reviewer 4 #4 exploit: body-bearing GET with `Content-Length: 3`
    //    and `a\n\n` body must NEVER increment `pipelined_complete` or disarm
    //    the keep-alive idle timeout.
    let exploit: &[u8] = b"GET /health HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\n\r\na\n\n";
    let mut client1 = TcpStream::connect(addr).await.expect("connect1");
    let (server1, _) = listener.accept().await.expect("accept1");
    let p1 = Arc::clone(&permits).acquire_owned().await.expect("p1");
    // header_timeout = 20ms => idle_timeout = 120ms.
    let mut wrapped1 = HeaderTimeoutStream::new(server1, p1, Duration::from_millis(20));
    client1.write_all(exploit).await.expect("send exploit");
    let mut req_buf = vec![0u8; exploit.len()];
    wrapped1
        .read_exact(&mut req_buf)
        .await
        .expect("read exploit");
    assert!(wrapped1.headers_received());
    wrapped1.write_all(ok_resp).await.expect("write resp1");
    wrapped1.flush().await.expect("flush resp1");
    let mut rbuf = vec![0u8; ok_resp.len()];
    client1.read_exact(&mut rbuf).await.expect("read resp1");
    let mut scratch = [0u8; 32];
    let err1 = wrapped1
        .read(&mut scratch)
        .await
        .expect_err("GET with Content-Length: 3 + a\\n\\n must STILL time out on idle");
    assert_eq!(err1.kind(), io::ErrorKind::TimedOut);
    drop(wrapped1);

    // 2. Variant: `Transfer-Encoding: chunked` on GET must also suppress pipeline scanning.
    let te_exploit: &[u8] =
        b"GET /health HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
    let mut client2 = TcpStream::connect(addr).await.expect("connect2");
    let (server2, _) = listener.accept().await.expect("accept2");
    let p2 = Arc::clone(&permits).acquire_owned().await.expect("p2");
    let mut wrapped2 = HeaderTimeoutStream::new(server2, p2, Duration::from_millis(20));
    client2
        .write_all(te_exploit)
        .await
        .expect("send te exploit");
    let mut te_buf = vec![0u8; te_exploit.len()];
    wrapped2
        .read_exact(&mut te_buf)
        .await
        .expect("read te exploit");
    wrapped2.write_all(ok_resp).await.expect("write resp2");
    wrapped2.flush().await.expect("flush resp2");
    client2.read_exact(&mut rbuf).await.expect("read resp2");
    let err2 = wrapped2
        .read(&mut scratch)
        .await
        .expect_err("GET with Transfer-Encoding must STILL time out on idle");
    assert_eq!(err2.kind(), io::ErrorKind::TimedOut);
    drop(wrapped2);

    // 3. Variant: non-HTTP junk bytes `a\n\n` after bodyless GET must not count as
    //    a pipelined request because `a\n\n` is not a known HTTP method token.
    let junk: &[u8] = b"GET /health HTTP/1.1\r\nHost: x\r\n\r\na\n\n";
    let mut client3 = TcpStream::connect(addr).await.expect("connect3");
    let (server3, _) = listener.accept().await.expect("accept3");
    let p3 = Arc::clone(&permits).acquire_owned().await.expect("p3");
    let mut wrapped3 = HeaderTimeoutStream::new(server3, p3, Duration::from_millis(20));
    client3.write_all(junk).await.expect("send junk");
    let mut junk_buf = vec![0u8; junk.len()];
    wrapped3.read_exact(&mut junk_buf).await.expect("read junk");
    wrapped3.write_all(ok_resp).await.expect("write resp3");
    wrapped3.flush().await.expect("flush resp3");
    client3.read_exact(&mut rbuf).await.expect("read resp3");
    let err3 = wrapped3
        .read(&mut scratch)
        .await
        .expect_err("non-HTTP trailing bytes after bodyless GET must STILL time out on idle");
    assert_eq!(err3.kind(), io::ErrorKind::TimedOut);
    drop(wrapped3);

    // 4. Variant: pipelined GET + body-bearing GET (`Content-Length: 17`) whose body
    //    looks like a 3rd HTTP request must STILL time out after the 2nd response.
    let nested: &[u8] = b"GET /1 HTTP/1.1\r\nHost: x\r\n\r\n\
GET /2 HTTP/1.1\r\nHost: x\r\nContent-Length: 17\r\n\r\nGET /3 HTTP/1.1\n\n";
    let mut client4 = TcpStream::connect(addr).await.expect("connect4");
    let (server4, _) = listener.accept().await.expect("accept4");
    let p4 = Arc::clone(&permits).acquire_owned().await.expect("p4");
    let mut wrapped4 = HeaderTimeoutStream::new(server4, p4, Duration::from_millis(20));
    client4.write_all(nested).await.expect("send nested");
    let mut nested_buf = vec![0u8; nested.len()];
    wrapped4
        .read_exact(&mut nested_buf)
        .await
        .expect("read nested");
    for _ in 0..2 {
        wrapped4
            .write_all(ok_resp)
            .await
            .expect("write nested resp");
        wrapped4.flush().await.expect("flush nested resp");
        client4
            .read_exact(&mut rbuf)
            .await
            .expect("read nested resp");
    }
    let err4 = wrapped4
        .read(&mut scratch)
        .await
        .expect_err("pipelined body-bearing GET must not fabricate a 3rd pipelined request");
    assert_eq!(err4.kind(), io::ErrorKind::TimedOut);
}

// ---------------------------------------------------------------------------
// Item 10 (Attacker 8 M7): middleware.rs duplicate Authorization header defense
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_duplicate_authorization_headers_rejected_across_all_permutations() {
    let secret = "wave33-super-secret-bearer-token-value-123456";
    let config = ApiAuthConfig::new(secret.to_string());
    let app = Router::new()
        .route("/protected", get(ok_handler))
        .layer(axum::middleware::from_fn_with_state(
            config.clone(),
            require_bearer_auth,
        ))
        .with_state(config);

    // 1. Control: single valid Bearer token -> 200 OK.
    let req_ok = Request::builder()
        .uri("/protected")
        .header(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {secret}"),
        )
        .body(Body::empty())
        .expect("req_ok");
    let resp_ok = app.clone().oneshot(req_ok).await.expect("resp_ok");
    assert_eq!(resp_ok.status(), StatusCode::OK);

    // 2. Duplicate valid + valid -> MUST reject with 401 Unauthorized.
    let mut req_dup_valid = Request::builder()
        .uri("/protected")
        .body(Body::empty())
        .expect("req_dup_valid");
    let valid_val = HeaderValue::from_str(&format!("Bearer {secret}")).expect("hv");
    req_dup_valid
        .headers_mut()
        .append(axum::http::header::AUTHORIZATION, valid_val.clone());
    req_dup_valid
        .headers_mut()
        .append(axum::http::header::AUTHORIZATION, valid_val.clone());
    let resp = app.clone().oneshot(req_dup_valid).await.expect("resp");
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "duplicate valid+valid Authorization headers must return 401"
    );

    // 3. Duplicate valid + invalid -> MUST reject with 401 Unauthorized.
    let mut req_valid_invalid = Request::builder()
        .uri("/protected")
        .body(Body::empty())
        .expect("req");
    let wrong_val = HeaderValue::from_static("Bearer wrong-token-value-1234567890");
    req_valid_invalid
        .headers_mut()
        .append(axum::http::header::AUTHORIZATION, valid_val.clone());
    req_valid_invalid
        .headers_mut()
        .append(axum::http::header::AUTHORIZATION, wrong_val.clone());
    let resp = app.clone().oneshot(req_valid_invalid).await.expect("resp");
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "duplicate valid+invalid Authorization headers must return 401"
    );

    // 4. Duplicate invalid + valid -> MUST reject with 401 Unauthorized.
    let mut req_invalid_valid = Request::builder()
        .uri("/protected")
        .body(Body::empty())
        .expect("req");
    req_invalid_valid
        .headers_mut()
        .append(axum::http::header::AUTHORIZATION, wrong_val.clone());
    req_invalid_valid
        .headers_mut()
        .append(axum::http::header::AUTHORIZATION, valid_val.clone());
    let resp = app.clone().oneshot(req_invalid_valid).await.expect("resp");
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "duplicate invalid+valid Authorization headers must return 401"
    );

    // 5. Three Authorization headers -> MUST reject with 401 Unauthorized.
    let mut req_triple = Request::builder()
        .uri("/protected")
        .body(Body::empty())
        .expect("req");
    for _ in 0..3 {
        req_triple
            .headers_mut()
            .append(axum::http::header::AUTHORIZATION, valid_val.clone());
    }
    let resp = app.clone().oneshot(req_triple).await.expect("resp");
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "triple Authorization headers must return 401"
    );

    // 6. Auth disabled passes through even with duplicate headers.
    let disabled = ApiAuthConfig::disabled();
    let open_app = Router::new()
        .route("/open", get(ok_handler))
        .layer(axum::middleware::from_fn_with_state(
            disabled.clone(),
            require_bearer_auth,
        ))
        .with_state(disabled);
    let mut req_open = Request::builder()
        .uri("/open")
        .body(Body::empty())
        .expect("req_open");
    req_open
        .headers_mut()
        .append(axum::http::header::AUTHORIZATION, valid_val.clone());
    req_open
        .headers_mut()
        .append(axum::http::header::AUTHORIZATION, wrong_val);
    let resp_open = open_app.oneshot(req_open).await.expect("resp_open");
    assert_eq!(resp_open.status(), StatusCode::OK);
}

// ---------------------------------------------------------------------------
// 2026-12-24: many different ids on `GET /api/quote/{security_id}`
// ---------------------------------------------------------------------------

/// Different ids asked for: about five times the quote cache's cap.
const QUOTE_FLOOD_IDS: u64 = 10_000;
/// Requests in flight at once.
const QUOTE_FLOOD_IN_FLIGHT: u64 = 100;

/// The price the fake database holds for an id; every seventh id has none.
fn fake_ltp(security_id: u64) -> Option<f64> {
    let whole = u32::try_from(security_id).expect("a small test id");
    (!security_id.is_multiple_of(7)).then_some(f64::from(whole) + 0.25)
}

/// A loopback database answering the latest-tick query for the id it names.
async fn start_quote_database() -> u16 {
    async fn exec(uri: axum::http::Uri) -> String {
        let id: u64 = uri
            .query()
            .unwrap_or("")
            .split_once("security_id+%3D+")
            .or_else(|| uri.query().unwrap_or("").split_once("security_id%20%3D%20"))
            .map(|(_, rest)| rest.chars().take_while(char::is_ascii_digit).collect())
            .and_then(|digits: String| digits.parse().ok())
            .expect("the query names a security_id");
        let rows = fake_ltp(id).map_or_else(Vec::new, |ltp| {
            vec![serde_json::json!([
                id,
                "dhan",
                "NSE_FNO",
                ltp,
                75,
                100,
                0,
                null,
                null,
                null,
                null,
                "2026-12-24T09:20:00.000000Z"
            ])]
        });
        serde_json::json!({ "dataset": rows }).to_string()
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind db");
    let port = listener.local_addr().expect("db addr").port();
    let app: Router = Router::new().route("/exec", get(exec));
    tokio::spawn(async move {
        let _stopped = axum::serve(listener, app).await;
    });
    port
}

fn quote_state(http_port: u16) -> SharedAppState {
    SharedAppState::new(
        QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port,
            pg_port: 8812,
            ilp_port: 9009,
        },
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

/// Asks for one id; returns the status and the body.
async fn ask_quote(app: Router, security_id: u64) -> (StatusCode, serde_json::Value) {
    let reply = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/quote/{security_id}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("reply");
    let status = reply.status();
    let body = axum::body::to_bytes(reply.into_body(), 64 * 1024)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
    )
}

/// 10,000 different ids against the handler, with no rate limit in front: the
/// cache fills to its cap and never past it, and every answer is that id's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_ten_thousand_quote_ids_keep_the_cache_bounded_and_every_answer_right() {
    let state = quote_state(start_quote_database().await);
    let app: Router = Router::new()
        .route("/api/quote/{security_id}", get(get_quote))
        .with_state(state.clone());
    let (mut first, mut most_held) = (1, 0);
    while first <= QUOTE_FLOOD_IDS {
        let last = (first + QUOTE_FLOOD_IN_FLIGHT - 1).min(QUOTE_FLOOD_IDS);
        let asked: Vec<_> = (first..=last)
            .map(|id| (id, tokio::spawn(ask_quote(app.clone(), id))))
            .collect();
        for (id, reply) in asked {
            let (status, body) = reply.await.expect("join");
            match fake_ltp(id) {
                Some(ltp) => {
                    assert_eq!(status, StatusCode::OK, "id {id}: {body}");
                    assert_eq!(body["security_id"], id);
                    assert_eq!(body["last_traded_price"], ltp, "id {id}");
                }
                None => assert_eq!(status, StatusCode::NOT_FOUND, "id {id}: {body}"),
            }
        }
        let held = state.quote_cache().len();
        assert!(
            held <= QUOTE_CACHE_MAX_ENTRIES,
            "{held} cached after {last}"
        );
        most_held = most_held.max(held);
        first = last + 1;
    }
    // Below the cap nothing is evicted, so the batch before it is held whole.
    let one_batch = usize::try_from(QUOTE_FLOOD_IN_FLIGHT).expect("small");
    assert!(
        most_held + one_batch >= QUOTE_CACHE_MAX_ENTRIES,
        "the flood reached the cap: at most {most_held} held"
    );
}

/// Through the full router the rate limit is what a flood meets: past the
/// burst every other id is refused with 429 and never reaches the cache.
#[tokio::test]
async fn test_a_quote_flood_through_the_full_router_is_refused_past_the_burst() {
    let state = quote_state(start_quote_database().await);
    let router = tickvault_api::build_router(state.clone(), &[], true);
    let started = std::time::Instant::now();
    let (mut answered, mut refused) = (0_usize, 0_usize);
    for id in 1..=500 {
        match ask_quote(router.clone(), id).await.0 {
            StatusCode::OK | StatusCode::NOT_FOUND => answered += 1,
            StatusCode::TOO_MANY_REQUESTS => refused += 1,
            other => panic!("id {id}: {other}"),
        }
    }
    // The burst, plus what the limiter gives back while the loop runs.
    let burst = usize::try_from(PUBLIC_API_BURST).expect("small");
    let refill = usize::try_from(started.elapsed().as_secs() + 1).expect("small") * burst;
    assert!(answered >= burst, "{answered} answered");
    assert!(answered <= burst + refill, "{answered} answered");
    assert!(refused > 0, "no request was refused");
    assert_eq!(answered + refused, 500);
    assert!(state.quote_cache().len() <= answered);
}
