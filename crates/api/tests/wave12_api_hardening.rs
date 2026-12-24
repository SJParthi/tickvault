//! Wave-12 API Slowloris, connection-cap, concurrency/load-shed, timeout, and
//! body-limit hardening integration tests.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::{get, post};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tower::ServiceExt;

use tickvault_api::listener::{
    HEADER_READ_TIMEOUT, HardenedTcpListener, HeaderTimeoutStream, MAX_CONCURRENT_CONNECTIONS,
};
use tickvault_api::{
    MAX_INFLIGHT_REQUESTS, MAX_REQUEST_BODY_BYTES, REQUEST_TIMEOUT, handle_api_middleware_error,
};

#[test]
fn test_api_hardening_constants_are_bounded_for_production() {
    assert_eq!(MAX_CONCURRENT_CONNECTIONS, 256);
    assert_eq!(HEADER_READ_TIMEOUT, Duration::from_secs(10));
    assert_eq!(MAX_INFLIGHT_REQUESTS, 128);
    assert_eq!(REQUEST_TIMEOUT, Duration::from_secs(30));
    assert_eq!(MAX_REQUEST_BODY_BYTES, 64 * 1024);
}

/// The in-flight limit is per route, as `MAX_INFLIGHT_REQUESTS` documents: a
/// full route sheds with 503 while another route still answers. Built with the
/// same layer order as `build_router`, at a limit of 1.
#[tokio::test]
async fn test_inflight_limit_counts_each_route_separately() {
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (entered_in, release_in) = (Arc::clone(&entered), Arc::clone(&release));
    let app: Router = Router::new()
        .route(
            "/slow",
            get(move || {
                let (entered, release) = (Arc::clone(&entered_in), Arc::clone(&release_in));
                async move {
                    entered.add_permits(1);
                    let _permit = release.acquire().await.expect("release stays open");
                    "slow"
                }
            }),
        )
        .route("/other", get(|| async { "other" }))
        .layer(
            tower::ServiceBuilder::new()
                .layer(axum::error_handling::HandleErrorLayer::new(
                    handle_api_middleware_error,
                ))
                .layer(tower::load_shed::LoadShedLayer::new())
                .layer(tower::limit::ConcurrencyLimitLayer::new(1)),
        )
        // As `build_router` does. Without it axum builds the layers again for
        // every request, and no request would ever be counted.
        .with_state(());
    let request = |path: &str| {
        Request::builder()
            .uri(path)
            .body(Body::empty())
            .expect("request")
    };

    let first = tokio::spawn(app.clone().oneshot(request("/slow")));
    let _ = entered.acquire().await.expect("the slow route is running");

    let same_route = app.clone().oneshot(request("/slow")).await.expect("reply");
    assert_eq!(same_route.status(), StatusCode::SERVICE_UNAVAILABLE);
    let other_route = app.clone().oneshot(request("/other")).await.expect("reply");
    assert_eq!(other_route.status(), StatusCode::OK);

    release.add_permits(1);
    let first = first.await.expect("join").expect("reply");
    assert_eq!(first.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_handle_api_middleware_error_maps_timeout_overloaded_and_internal() {
    // Trigger a genuine tower::timeout::error::Elapsed.
    let slow_svc = tower::service_fn(|_req: ()| async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        Ok::<(), std::convert::Infallible>(())
    });
    let timed = tower::timeout::Timeout::new(slow_svc, Duration::from_millis(10));
    let elapsed_err: tower::BoxError = timed.oneshot(()).await.expect_err("must time out");
    assert_eq!(
        handle_api_middleware_error(elapsed_err).await,
        (StatusCode::REQUEST_TIMEOUT, "request timed out")
    );

    // Trigger a genuine tower::load_shed::error::Overloaded.
    let overloaded_err: tower::BoxError = Box::new(tower::load_shed::error::Overloaded::new());
    assert_eq!(
        handle_api_middleware_error(overloaded_err).await,
        (StatusCode::SERVICE_UNAVAILABLE, "server overloaded")
    );

    // Fallback for any other BoxError -> 500.
    let other_err: tower::BoxError = Box::new(std::io::Error::other("unexpected"));
    assert_eq!(
        handle_api_middleware_error(other_err).await,
        (StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    );
}

#[tokio::test]
async fn test_with_limits_active_connections_and_headers_received_on_slowloris_and_valid_http() {
    use axum::serve::Listener as _;

    // 1. Verify HeaderTimeoutStream transitions headers_received false -> true
    //    on `\r\n\r\n`, forwards write/flush/shutdown, and rejects trickle Slowloris.
    let raw_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = raw_listener.local_addr().expect("addr");

    let mut client = TcpStream::connect(addr).await.expect("connect");
    let (server_tcp, _peer) = raw_listener.accept().await.expect("accept");
    let sem = Arc::new(Semaphore::new(2));
    let permit = Arc::clone(&sem).acquire_owned().await.expect("permit");
    let mut wrapped = HeaderTimeoutStream::new(server_tcp, permit, Duration::from_millis(120));
    assert!(!wrapped.headers_received());

    // Trickle partial header without `\r\n\r\n` -> must time out on second read!
    client
        .write_all(b"GET /health HTTP/1.1\r\n")
        .await
        .expect("write partial");
    let mut buf = [0u8; 64];
    let n = wrapped.read(&mut buf).await.expect("read partial");
    assert!(n > 0);
    assert!(!wrapped.headers_received());
    let timeout_err = wrapped
        .read(&mut buf)
        .await
        .expect_err("trickle Slowloris without CRLFCRLF must time out");
    assert_eq!(timeout_err.kind(), std::io::ErrorKind::TimedOut);
    drop(wrapped);
    drop(client);
    assert_eq!(sem.available_permits(), 2, "permit returned on Drop");

    // Complete header arrives before deadline -> headers_received() == true & write works.
    let mut client2 = TcpStream::connect(addr).await.expect("connect2");
    let (server_tcp2, _) = raw_listener.accept().await.expect("accept2");
    let permit2 = Arc::clone(&sem).acquire_owned().await.expect("permit2");
    let mut wrapped2 = HeaderTimeoutStream::new(server_tcp2, permit2, Duration::from_secs(2));
    client2
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("write full header");
    let mut rbuf = [0u8; 128];
    let _ = wrapped2.read(&mut rbuf).await.expect("read full header");
    assert!(wrapped2.headers_received());
    wrapped2
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
        .await
        .expect("write response");
    wrapped2.flush().await.expect("flush");
    wrapped2.shutdown().await.expect("shutdown");
    let mut resp = Vec::new();
    client2.read_to_end(&mut resp).await.expect("read resp");
    assert!(String::from_utf8_lossy(&resp).ends_with("ok"));
    drop(wrapped2);

    // Wave-26: idle keep-alive socket after request #1 must time out and release its permit.
    let mut ka_client = TcpStream::connect(addr).await.expect("connect ka");
    let (ka_server, _) = raw_listener.accept().await.expect("accept ka");
    let ka_permit = Arc::clone(&sem).acquire_owned().await.expect("permit ka");
    let mut ka_wrapped = HeaderTimeoutStream::new(ka_server, ka_permit, Duration::from_millis(30));
    ka_client
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("write req1");
    let _ = ka_wrapped.read(&mut rbuf).await.expect("read req1");
    assert!(ka_wrapped.headers_received());
    ka_wrapped
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
        .await
        .expect("write resp1");
    ka_wrapped.flush().await.expect("flush resp1");
    let ka_err = ka_wrapped
        .read(&mut rbuf)
        .await
        .expect_err("idle keep-alive socket must time out and reclaim permit");
    assert_eq!(ka_err.kind(), std::io::ErrorKind::TimedOut);
    drop(ka_wrapped);
    drop(ka_client);
    assert_eq!(sem.available_permits(), 2);

    // 2. Verify HardenedTcpListener::with_limits enforces connection cap and serves axum.
    let tcp_cap = TcpListener::bind("127.0.0.1:0").await.expect("bind cap");
    let mut hardened = HardenedTcpListener::with_limits(tcp_cap, 1, Duration::from_millis(80));
    let cap_addr = hardened.local_addr().expect("local_addr");
    assert_eq!(hardened.active_connections(), 0);

    let _c1 = TcpStream::connect(cap_addr).await.expect("connect c1");
    let (accepted_stream, _) = hardened.accept().await;
    assert_eq!(hardened.active_connections(), 1);
    drop(accepted_stream);
    assert_eq!(hardened.active_connections(), 0);

    // 3. Verify HardenedTcpListener::new integrates cleanly with axum::serve.
    let app = Router::new()
        .route("/ping", get(|| async { "pong" }))
        .route("/echo", post(|body: String| async move { body }))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES));
    let serve_tcp = TcpListener::bind("127.0.0.1:0").await.expect("bind serve");
    let serve_addr = serve_tcp.local_addr().expect("serve addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(HardenedTcpListener::new(serve_tcp), app).await;
    });

    let mut http_client = TcpStream::connect(serve_addr).await.expect("connect serve");
    http_client
        .write_all(b"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write ping");
    let mut body = Vec::new();
    http_client.read_to_end(&mut body).await.expect("read ping");
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("200 OK") && text.ends_with("pong"), "{text}");

    // Oversized body (> 64 KiB) is rejected with 413 Payload Too Large.
    let oversized_router = Router::new()
        .route("/echo", post(|body: String| async move { body }))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES));
    let big = vec![b'a'; MAX_REQUEST_BODY_BYTES + 1];
    let resp = oversized_router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/echo")
                .body(Body::from(big))
                .expect("req"),
        )
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    server.abort();
}
