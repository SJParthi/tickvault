//! Coverage for `tickvault_app::ws_audit_consumer`: the two spawn paths that
//! own the `ws_event_audit` / `feed_gap_audit` consumers, driven end to end
//! against a tiny in-process HTTP server on 127.0.0.1 that stands in for
//! QuestDB's `/exec` (DDL) and `/write` (ILP over HTTP) endpoints.
//!
//! Every test asserts what actually reached the stub: the DDL statements the
//! consumer issued at start, and the ILP lines (table name, symbols, the
//! `open_at_shutdown` flag) each lifecycle event produced. No real QuestDB,
//! no network beyond loopback.

use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use tickvault_app::ws_audit_consumer::{
    spawn_live_feed_lifecycle_audit, spawn_ws_event_audit_consumer,
    spawn_ws_event_audit_consumer_with_retry_secs,
};
use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::ws_event_types::{
    WS_EVENT_NO_DHAN_CODE, WsAuditInstrument, WsEventAuditRow, WsEventKind, WsSubscriptionDetail,
    WsType,
};
use tickvault_core::websocket::pool_budget::DhanEndpointType;
use tickvault_core::websocket::pool_supervisor::WsLifecycleEvent;
use tickvault_storage::audit_spill::{AuditSpillTable, drain_audit_spill_dir};
use tickvault_storage::tick_spill_replay::list_spill_files;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

/// Keeps every HTTP client in this binary off the session's outbound proxy:
/// the stub lives on loopback, and a proxy in between would answer instead
/// of it. Called first by every test that talks HTTP, before any client is
/// built; `Once` makes every other caller wait until the variables are set.
///
/// It also moves this process into a fresh temporary folder: rows the database
/// does not take go to `data/spill/audit/`, relative to the working directory,
/// and must not land in the repository, where another test counts them.
fn bypass_proxy_for_loopback() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for key in ["NO_PROXY", "no_proxy"] {
            let current = std::env::var(key).unwrap_or_default();
            let joined = if current.trim().is_empty() {
                "127.0.0.1,localhost".to_owned()
            } else {
                format!("{current},127.0.0.1,localhost")
            };
            // SAFETY: Rust 2024 marks env mutation unsafe. This runs once,
            // inside `Once`, before any test in this binary builds a client;
            // every HTTP test calls it first, so no reader races the write.
            unsafe {
                std::env::set_var(key, joined);
            }
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("tv-cov-ws-audit-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp cwd");
        std::env::set_current_dir(&dir).expect("enter temp cwd");
    });
}

/// Serializes tests that read or clean the shared process-wide
/// `data/spill/audit/ws_event_audit/` directory so cleanup at test boundaries
/// can never delete another concurrent test's spill files.
async fn spill_dir_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

/// One request the stub received.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    body: String,
}

/// How the stub answers an ILP `POST /write`.
#[derive(Debug, Clone, Copy)]
enum WriteMode {
    /// 204 No Content — QuestDB's success answer.
    Accept,
    /// 400 Bad Request — a non-retriable ILP refusal.
    Refuse,
    /// The FIRST write is held until the test releases its [`StallGate`],
    /// then every write is accepted at once: a database that stalls and
    /// recovers.
    StallFirst,
}

/// The hold on the first write of a [`WriteMode::StallFirst`] stub. Owned by
/// one test, so no other test's stub can take or release it.
#[derive(Default)]
struct StallGate {
    /// Set by the stub once it has taken the first write.
    taken: std::sync::atomic::AtomicBool,
    /// Released by the test; `notify_one` keeps a permit, so a release that
    /// lands before the stub waits is not lost.
    release: Notify,
}

/// Owns an in-process QuestDB HTTP stub thread. Dropping it signals the accept
/// loop to exit, aborts open connection tasks, and joins the OS thread so tests
/// never leak stub threads across the binary under TSan.
struct StubServer {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
    gate: Arc<StallGate>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for StubServer {
    fn drop(&mut self) {
        // Release any held stall gate first so a connection task blocked on
        // `gate.release.notified()` cannot delay teardown.
        self.gate.release.notify_waiters();
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Decodes a chunked HTTP body (enough for the questdb/reqwest clients).
fn decode_chunked(raw: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = find_subslice(&raw[pos..], b"\r\n")? + pos;
        let size_text = std::str::from_utf8(&raw[pos..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        pos = line_end + 2;
        if size == 0 {
            // trailing CRLF after the last chunk
            let end = find_subslice(&raw[pos..], b"\r\n")? + pos + 2;
            return Some((out, end));
        }
        if raw.len() < pos + size + 2 {
            return None;
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size + 2;
    }
}

/// QuestDB's `/settings` answer, enough for the ILP client's protocol probe.
const SETTINGS_BODY: &str = r#"{"config":{"release.type":"OSS","release.version":"9.3.5","line.proto.support.versions":[1,2],"ilp.proto.transports":["tcp","http"],"cairo.max.file.name.length":127},"preferences.version":0,"preferences":{}}"#;

/// Starts the stub on its OWN OS thread and runtime, so the consumers'
/// blocking ILP calls (the sender's `/settings` probe runs synchronously on
/// a runtime worker) can never starve it. Returns a [`StubServer`] whose drop
/// cleanly stops and joins the stub thread.
async fn start_stub(mode: WriteMode) -> StubServer {
    start_stub_gated(mode, Arc::new(StallGate::default())).await
}

/// [`start_stub`] with the test holding the [`StallGate`] for a
/// [`WriteMode::StallFirst`] stub.
async fn start_stub_gated(mode: WriteMode, gate: Arc<StallGate>) -> StubServer {
    bypass_proxy_for_loopback();
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let thread_gate = Arc::clone(&gate);
    let (port_tx, port_rx) = std::sync::mpsc::channel::<u16>();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("stub runtime");
        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stub");
            let port = listener.local_addr().expect("addr").port();
            port_tx.send(port).expect("report port");
            serve(listener, mode, log, thread_gate, shutdown_rx).await;
        });
    });
    let port = port_rx.recv().expect("stub port");
    StubServer {
        port,
        seen,
        gate,
        shutdown: Some(shutdown_tx),
        thread: Some(thread),
    }
}

async fn serve(
    listener: TcpListener,
    mode: WriteMode,
    log: Arc<Mutex<Vec<Seen>>>,
    gate: Arc<StallGate>,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
) {
    let mut conns = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let Ok((mut sock, _)) = accepted else {
                    break;
                };
                let log = Arc::clone(&log);
                let gate = Arc::clone(&gate);
                conns.spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 8192];
                    loop {
                        // Parse as many complete requests as the buffer holds.
                        while let Some(head_end) = find_subslice(&buf, b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                            let mut lines = head.lines();
                            let request_line = lines.next().unwrap_or_default().to_owned();
                            let mut parts = request_line.split_whitespace();
                            let method = parts.next().unwrap_or_default().to_owned();
                            let target = parts.next().unwrap_or_default().to_owned();
                            let mut content_length = 0usize;
                            let mut chunked = false;
                            for line in lines {
                                let lower = line.to_ascii_lowercase();
                                if let Some(v) = lower.strip_prefix("content-length:") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                                if lower.starts_with("transfer-encoding:") && lower.contains("chunked")
                                {
                                    chunked = true;
                                }
                            }
                            let body_start = head_end + 4;
                            let (body, consumed) = if chunked {
                                match decode_chunked(&buf[body_start..]) {
                                    Some((b, used)) => (b, body_start + used),
                                    None => break,
                                }
                            } else {
                                if buf.len() < body_start + content_length {
                                    break;
                                }
                                (
                                    buf[body_start..body_start + content_length].to_vec(),
                                    body_start + content_length,
                                )
                            };
                            buf.drain(..consumed);
                            let is_write = method == "POST";
                            log.lock().expect("log").push(Seen {
                                method: method.clone(),
                                target: target.clone(),
                                body: String::from_utf8_lossy(&body).to_string(),
                            });
                            if is_write
                                && matches!(mode, WriteMode::StallFirst)
                                && !gate.taken.swap(true, std::sync::atomic::Ordering::SeqCst)
                            {
                                gate.release.notified().await;
                            }
                            let response = if is_write {
                                match mode {
                                    WriteMode::Accept | WriteMode::StallFirst => {
                                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n"
                                            .to_owned()
                                    }
                                    WriteMode::Refuse => {
                                        let b = r#"{"code":"invalid","message":"refused by stub","line":1,"errorId":"stub-1"}"#;
                                        format!(
                                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}",
                                            b.len()
                                        )
                                    }
                                }
                            } else {
                                let b = if target.starts_with("/settings") {
                                    SETTINGS_BODY
                                } else {
                                    r#"{"ddl":"OK"}"#
                                };
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}",
                                    b.len()
                                )
                            };
                            if sock.write_all(response.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                });
            }
        }
    }
    conns.abort_all();
    while conns.join_next().await.is_some() {}
}

fn cfg_for(port: u16) -> QuestDbConfig {
    QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: port,
        pg_port: port,
        ilp_port: port,
    }
}

fn writes_containing(seen: &Arc<Mutex<Vec<Seen>>>, needle: &str) -> Vec<String> {
    seen.lock()
        .expect("log")
        .iter()
        .filter(|s| s.method == "POST")
        .flat_map(|s| s.body.lines().map(str::to_owned).collect::<Vec<String>>())
        .filter(|l| l.contains(needle))
        .collect()
}

/// The `ws_event_audit` rows waiting on disk that contain `needle`.
fn rows_on_disk(needle: &str) -> Vec<String> {
    list_spill_files(&AuditSpillTable::WsEventAudit.default_dir())
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .flat_map(|body| body.lines().map(str::to_owned).collect::<Vec<String>>())
        .filter(|l| l.contains(needle))
        .collect()
}

/// Polls until `pred` holds or `deadline` passes.
async fn wait_until(deadline: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < deadline {
        if pred() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    pred()
}

fn audit_row(kind: WsEventKind, index: i64) -> WsEventAuditRow {
    WsEventAuditRow {
        event_ts_ist_nanos: 1_790_000_000_000_000_000,
        trading_date_ist_nanos: 1_789_948_800_000_000_000,
        feed: tickvault_common::feed::Feed::Dhan,
        ws_type: WsType::MainFeed,
        connection_index: index,
        pool_size: 5,
        event_kind: kind,
        source: "test_source".to_owned(),
        reason: "test_reason".to_owned(),
        dhan_code: WS_EVENT_NO_DHAN_CODE,
        down_secs: 0,
        attempts: 0,
        market_hours: true,
        subscription: WsSubscriptionDetail::NONE,
    }
}

fn lifecycle(
    endpoint: DhanEndpointType,
    index: u8,
    kind: WsEventKind,
    reason: &'static str,
    dhan_code: Option<u16>,
) -> WsLifecycleEvent {
    WsLifecycleEvent {
        endpoint,
        connection_index: index,
        kind,
        reason,
        dhan_code,
        instruments_held: 42,
    }
}

// ---------------------------------------------------------------------------
// Process-wide observers: the consumers log and count on runtime worker
// threads, which a thread-scoped subscriber misses. Every test that reads
// them filters to its own marker, because other tests in this binary log and
// count into the same buffer and recorder.
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct GlobalCapture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for GlobalCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("capture").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for GlobalCapture {
    type Writer = GlobalCapture;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl GlobalCapture {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("capture")).to_string()
    }

    /// The captured lines that contain every one of `needles`.
    fn lines_with(&self, needles: &[&str]) -> Vec<String> {
        self.text()
            .lines()
            .filter(|l| needles.iter().all(|n| l.contains(n)))
            .map(str::to_owned)
            .collect()
    }
}

/// A process-wide log buffer and metrics recorder.
fn global_observers() -> &'static (GlobalCapture, metrics_exporter_prometheus::PrometheusHandle) {
    static OBS: std::sync::OnceLock<(
        GlobalCapture,
        metrics_exporter_prometheus::PrometheusHandle,
    )> = std::sync::OnceLock::new();
    OBS.get_or_init(|| {
        let cap = GlobalCapture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(cap.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("one global subscriber");
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::set_global_recorder(recorder).expect("one global recorder");
        (cap, handle)
    })
}

/// The value of the rendered series whose line starts with `prefix`
/// (name plus `{labels}` exactly as rendered), 0 when absent.
fn series(handle: &metrics_exporter_prometheus::PrometheusHandle, prefix: &str) -> f64 {
    handle
        .render()
        .lines()
        .find_map(|l| l.strip_prefix(prefix))
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(0.0)
}

fn dropped_rows(handle: &metrics_exporter_prometheus::PrometheusHandle) -> f64 {
    series(
        handle,
        "tv_ws_event_audit_dropped_total{reason=\"live_feed_forward\"} ",
    )
}

fn flush_errors(handle: &metrics_exporter_prometheus::PrometheusHandle) -> f64 {
    series(
        handle,
        "tv_ws_event_audit_write_errors_total{stage=\"flush\"} ",
    )
}

fn flushes_kept(handle: &metrics_exporter_prometheus::PrometheusHandle) -> f64 {
    series(handle, "tv_ws_event_audit_flush_kept_total ")
}

// ---------------------------------------------------------------------------
// ws_event_audit consumer
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_ws_audit_consumer_spawn_ws_event_audit_consumer_rows_reach_ilp_write() {
    let _spill_guard = spill_dir_lock().await;
    bypass_proxy_for_loopback();
    let stub = start_stub(WriteMode::Accept).await;
    let (port, seen) = (stub.port, Arc::clone(&stub.seen));
    let tx = spawn_ws_event_audit_consumer(cfg_for(port));
    tx.send(audit_row(WsEventKind::Connected, 2))
        .await
        .expect("send row 1");
    tx.send(audit_row(WsEventKind::Disconnected, 3))
        .await
        .expect("send row 2");

    let landed = wait_until(Duration::from_secs(20), || {
        writes_containing(&seen, "ws_event_audit").len() >= 2
    })
    .await;
    assert!(landed, "both rows must be flushed as ILP lines: {seen:?}");

    // The DDL reached the stub BEFORE the first write: the consumer ensures
    // its table, against /exec, and only then builds the writer.
    let log = seen.lock().expect("log").clone();
    let first_ddl = log
        .iter()
        .position(|s| s.method == "GET" && s.target.starts_with("/exec"))
        .expect("the consumer must ensure its table at start");
    let first_write = log
        .iter()
        .position(|s| s.method == "POST")
        .expect("a write reached the stub");
    assert!(
        first_ddl < first_write,
        "the DDL (request #{first_ddl}) must precede the first write (request #{first_write}): {log:?}"
    );
    assert!(
        log[first_ddl].target.contains("ws_event_audit"),
        "the DDL names the table: {}",
        log[first_ddl].target
    );

    let lines = writes_containing(&seen, "ws_event_audit");
    assert!(
        lines.iter().any(|l| l.contains("ws_type=main_feed")),
        "row carries its ws_type symbol: {lines:?}"
    );
    drop(tx);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_ws_audit_consumer_spawn_ws_event_audit_consumer_refused_flush_keeps_consuming() {
    bypass_proxy_for_loopback();
    let _spill_guard = spill_dir_lock().await;
    let (cap, metrics_handle) = global_observers();
    // This test's own marker: no other test writes an order-update row or
    // uses these connection indices.
    let persisted_order_update = || {
        metrics_handle
            .render()
            .lines()
            .filter(|l| {
                l.starts_with("tv_ws_event_audit_rows_total{")
                    && l.contains("ws_type=\"order_update\"")
            })
            .count()
    };
    let flush_errors_before = flush_errors(metrics_handle);
    let kept_before = flushes_kept(metrics_handle);
    let spill_dir = AuditSpillTable::WsEventAudit.default_dir();
    // Clean up any leftover `.ilp` spill files from earlier tests before
    // starting the consumer so `list_spill_files(&spill_dir)` starts at 0
    // files (O(1) scan under 15-20x ASan/TSan slowdown; #2421/#2423/#2424).
    for path in list_spill_files(&spill_dir) {
        let _ = std::fs::remove_file(&path);
    }
    // Keep a belt-and-suspenders snapshot of any remaining pre-existing files.
    let preexisting: std::collections::HashSet<std::path::PathBuf> =
        list_spill_files(&spill_dir).into_iter().collect();
    let stub = start_stub(WriteMode::Refuse).await;
    let (port, seen) = (stub.port, Arc::clone(&stub.seen));
    let retry_secs = if std::env::var_os("TV_SKIP_PERF_ASSERTIONS").is_some() {
        15
    } else {
        5
    };
    let tx = spawn_ws_event_audit_consumer_with_retry_secs(cfg_for(port), retry_secs);
    let order_row = |kind, index| {
        let mut row = audit_row(kind, index);
        row.ws_type = WsType::OrderUpdate;
        row
    };
    for (kind, index) in [
        (WsEventKind::Connected, 9_001),
        (WsEventKind::Reconnected, 9_002),
    ] {
        tx.send(order_row(kind, index)).await.expect("send");
    }

    // Wait in RAM until the first refused write reaches our stub so we do zero
    // disk scans while the 10 startup DDL GETs and initial POST are in flight.
    let first_refused = wait_until(Duration::from_secs(20), || {
        !writes_containing(&seen, "connection_index=9001i").is_empty()
    })
    .await;
    assert!(first_refused, "first refused batch reached stub: {seen:?}");

    // 2026-12-24: a refused flush puts the rows on disk, where a crash cannot
    // lose them; they were kept in memory only. Single-pass scan over only the
    // new files created by this test (no per-line String allocation).
    let on_disk_counts = |indices: &[i64]| -> Vec<usize> {
        let mut counts = vec![0usize; indices.len()];
        let markers: Vec<String> = indices
            .iter()
            .map(|index| format!("connection_index={index}i"))
            .collect();
        for path in list_spill_files(&spill_dir) {
            if preexisting.contains(&path) {
                continue;
            }
            let Ok(body) = std::fs::read_to_string(&path) else {
                continue;
            };
            for line in body.lines() {
                for (slot, marker) in counts.iter_mut().zip(&markers) {
                    if line.contains(marker) {
                        *slot += 1;
                    }
                }
            }
        }
        counts
    };
    let on_disk = |index: i64| on_disk_counts(&[index])[0];
    let kept = wait_until(Duration::from_secs(20), || {
        on_disk_counts(&[9_001, 9_002]) == [1, 1]
    })
    .await;
    assert!(kept, "both refused rows are on disk, once each: {seen:?}");
    // A row inside the backoff wait goes to disk without another request.
    // The consumer re-anchors the backoff AFTER `spill_pending()` returns,
    // and sanitizer runs widen `retry_secs` to 15 s, so under 15-20x ASan/TSan
    // slowdown row 9_003 still arrives inside the wait window with generous
    // headroom even if 9_001 and 9_002 split across two batches.
    tx.send(order_row(WsEventKind::Connected, 9_003))
        .await
        .expect("send row 3");
    assert!(
        wait_until(Duration::from_secs(20), || on_disk(9_003) == 1).await,
        "a row that arrives during the wait is on disk too"
    );
    assert!(
        writes_containing(&seen, "connection_index=9003i").is_empty(),
        "no request before the wait is over: {seen:?}"
    );

    // The consumer keeps consuming: a row after the wait is a new request,
    // and it carries only itself (the saved rows are the drain's to put back).
    tokio::time::sleep(Duration::from_secs(retry_secs + 1)).await;
    tx.send(order_row(WsEventKind::Connected, 9_004))
        .await
        .expect("send row 4");
    assert!(
        wait_until(Duration::from_secs(20), || {
            !writes_containing(&seen, "connection_index=9004i").is_empty()
        })
        .await,
        "the database is asked again after the wait: {seen:?}"
    );
    assert!(
        wait_until(Duration::from_secs(20), || on_disk(9_004) == 1).await,
        "the refused row is on disk"
    );
    let final_counts = on_disk_counts(&[9_001, 9_002, 9_003, 9_004]);
    for (index, disk_count) in [9_001, 9_002, 9_003, 9_004].into_iter().zip(final_counts) {
        let marker = format!("connection_index={index}i");
        assert_eq!(disk_count, 1, "row {index} is saved exactly once");
        let posts = seen
            .lock()
            .expect("log")
            .iter()
            .filter(|s| s.method == "POST" && s.body.contains(&marker))
            .count();
        assert!(posts <= 1, "saved row {index} is not sent again: {posts}");
    }

    let code = ErrorCode::AuditWs01EventWriteFailed.code_str();
    let logged = wait_until(Duration::from_secs(20), || {
        !cap.lines_with(&["ws_event_audit: flush failed", code, "on local disk"])
            .is_empty()
    })
    .await;
    assert!(
        logged,
        "the refusal is logged as {code}, saying where the rows are: {:?}",
        cap.lines_with(&["ws_event_audit: flush failed"])
    );
    // ... counted as kept on disk, not on the counter that pages: both refused
    // batches are on disk (2026-12-25, noise lock §2.26 row 4) ...
    let counted = wait_until(Duration::from_secs(20), || {
        flushes_kept(metrics_handle) >= kept_before + 2.0
    })
    .await;
    assert!(
        counted,
        "both refusals are counted: before {kept_before}, now {}",
        flushes_kept(metrics_handle)
    );
    assert_eq!(
        flush_errors(metrics_handle),
        flush_errors_before,
        "a flush whose rows are on disk is not a write error"
    );
    // ... and never reported as persisted.
    assert_eq!(
        persisted_order_update(),
        0,
        "a refused row is not counted as written:\n{}",
        metrics_handle.render()
    );
    let exited_before = cap
        .lines_with(&["ws_event_audit consumer: all producers dropped"])
        .len();
    drop(tx);
    let _ = wait_until(Duration::from_secs(10), || {
        cap.lines_with(&["ws_event_audit consumer: all producers dropped"])
            .len()
            > exited_before
    })
    .await;
    for path in list_spill_files(&spill_dir) {
        if !preexisting.contains(&path) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// 2026-12-24: the record of which contract a deep socket held survives the
/// database being down AND the app stopping: the swap row is on disk when the
/// consumer is gone, and the drain lands it once the database answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_a_swap_row_survives_a_dead_database_and_an_app_stop() {
    use tickvault_common::types::ExchangeSegment;
    bypass_proxy_for_loopback();
    let _spill_guard = spill_dir_lock().await;
    const MARKER: &str = "connection_index=9101i";
    let files = || -> Vec<std::path::PathBuf> {
        list_spill_files(&AuditSpillTable::WsEventAudit.default_dir())
            .into_iter()
            .filter(|p| std::fs::read_to_string(p).is_ok_and(|body| body.contains(MARKER)))
            .collect()
    };
    // Nothing listens on port 1: the database is down.
    let tx = spawn_ws_event_audit_consumer(cfg_for(1));
    let mut row = audit_row(WsEventKind::SubscriptionSwapped, 9_101);
    row.ws_type = WsType::Depth200;
    row.subscription = WsSubscriptionDetail {
        instrument: Some(WsAuditInstrument {
            security_id: 52_175,
            segment: ExchangeSegment::NseFno,
        }),
        new_instrument: Some(WsAuditInstrument {
            security_id: 52_176,
            segment: ExchangeSegment::NseFno,
        }),
        added: Some(1),
        removed: Some(1),
        held: Some(1),
    };
    tx.send(row).await.expect("send the swap row");
    // The app stops: every producer is gone and the consumer ends.
    drop(tx);
    let saved = wait_until(Duration::from_secs(20), || files().len() == 1).await;
    assert!(saved, "the swap row is on disk after the consumer stopped");

    // The database is back. Only this test's file is drained: it is moved to
    // a folder of its own, because other tests here share the production one.
    let file = files().remove(0);
    let own = std::path::PathBuf::from("own-spill");
    std::fs::create_dir_all(&own).expect("own folder");
    std::fs::rename(&file, own.join(file.file_name().expect("name"))).expect("move");
    let stub = start_stub(WriteMode::Accept).await;
    let (live_port, seen) = (stub.port, Arc::clone(&stub.seen));
    let client = tickvault_storage::http_client::build_probe_client(5).expect("client");
    let outcome = drain_audit_spill_dir(
        &own,
        AuditSpillTable::WsEventAudit,
        &format!("http://127.0.0.1:{live_port}/write?precision=n"),
        &client,
    )
    .await;
    assert_eq!((outcome.files_replayed, outcome.rows_replayed), (1, 1));
    let lines = writes_containing(&seen, "event_kind=subscription_swapped");
    assert_eq!(lines.len(), 1, "one row, once: {lines:?}");
    for part in [
        "ws_event_audit,",
        "ws_type=depth_200",
        ",segment=NSE_FNO",
        "security_id=52175i",
        "new_security_id=52176i",
    ] {
        assert!(lines[0].contains(part), "{part} missing: {}", lines[0]);
    }
}

// ---------------------------------------------------------------------------
// live-feed lifecycle forwarder + feed_gap_audit
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_ws_audit_consumer_spawn_live_feed_lifecycle_audit_gaps_close_on_connect_and_shutdown()
{
    let _spill_guard = spill_dir_lock().await;
    bypass_proxy_for_loopback();
    let stub = start_stub(WriteMode::Accept).await;
    let (port, seen) = (stub.port, Arc::clone(&stub.seen));
    let tx = spawn_live_feed_lifecycle_audit(cfg_for(port));

    // Slot 3 (depth-20): goes dark with an 805, one failed dial, then connects.
    tx.send(lifecycle(
        DhanEndpointType::Depth20,
        3,
        WsEventKind::Disconnected,
        "pool_overflow",
        Some(805),
    ))
    .await
    .expect("send");
    tx.send(lifecycle(
        DhanEndpointType::Depth20,
        3,
        WsEventKind::DialFailed,
        "dial_failed",
        None,
    ))
    .await
    .expect("send");
    tx.send(lifecycle(
        DhanEndpointType::Depth20,
        3,
        WsEventKind::Connected,
        "connected",
        None,
    ))
    .await
    .expect("send");
    // Slot 4 (main feed): goes dark and never comes back.
    tx.send(lifecycle(
        DhanEndpointType::MainFeed,
        4,
        WsEventKind::DisconnectedOffHours,
        "idle_silence",
        None,
    ))
    .await
    .expect("send");
    // Slot 5 closes for the process stop: every open gap ends now.
    tx.send(lifecycle(
        DhanEndpointType::Depth200,
        5,
        WsEventKind::Disconnected,
        "shutdown",
        None,
    ))
    .await
    .expect("send");
    // Out-of-range slot: ignored by the gap tracker, still audited.
    tx.send(lifecycle(
        DhanEndpointType::MainFeed,
        200,
        WsEventKind::Disconnected,
        "pool_overflow",
        None,
    ))
    .await
    .expect("send");

    let gaps_landed = wait_until(Duration::from_secs(20), || {
        writes_containing(&seen, "feed_gap_audit").len() >= 2
    })
    .await;
    assert!(gaps_landed, "two gaps must be written: {seen:?}");
    let rows_landed = wait_until(Duration::from_secs(20), || {
        writes_containing(&seen, "ws_event_audit").len() >= 6
    })
    .await;
    assert!(rows_landed, "every lifecycle event is one audit row");
    assert!(
        writes_containing(&seen, "ws_event_audit")
            .iter()
            .any(|l| l.contains("connection_index=200i")),
        "the out-of-range slot is still audited"
    );

    // Dropping the last sender ends the forwarder; with no gap left open it
    // must write nothing more. Give any stray row time to land, then count.
    drop(tx);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let gaps = writes_containing(&seen, "feed_gap_audit");
    assert_eq!(gaps.len(), 2, "exactly two gaps, no more: {gaps:?}");
    // The connect-closed depth-20 gap is not open at shutdown.
    assert!(
        gaps.iter().any(|l| l.contains("ws_type=depth_20")
            && l.contains("connection_index=3i")
            && l.contains("open_at_shutdown=f")),
        "the depth-20 gap closed by its connect: {gaps:?}"
    );
    // The main-feed gap still open at the stop is closed AT the stop.
    assert!(
        gaps.iter().any(|l| l.contains("ws_type=main_feed")
            && l.contains("connection_index=4i")
            && l.contains("open_at_shutdown=t")),
        "the main-feed gap closed by the shutdown: {gaps:?}"
    );
    // No gap for the shutdown close itself (slot 5 opens nothing) ...
    assert!(
        !gaps.iter().any(|l| l.contains("ws_type=depth_200")),
        "a shutdown close opens no gap: {gaps:?}"
    );
    // ... and none for the out-of-range slot.
    assert!(
        !gaps.iter().any(|l| l.contains("connection_index=200i")),
        "slot 200 is outside the tracker and opens no gap: {gaps:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_ws_audit_consumer_spawn_live_feed_lifecycle_audit_drop_closes_open_gaps() {
    let _spill_guard = spill_dir_lock().await;
    bypass_proxy_for_loopback();
    let stub = start_stub(WriteMode::Accept).await;
    let (port, seen) = (stub.port, Arc::clone(&stub.seen));
    let tx = spawn_live_feed_lifecycle_audit(cfg_for(port));
    tx.send(lifecycle(
        DhanEndpointType::MainFeed,
        1,
        WsEventKind::Disconnected,
        "idle_silence",
        Some(800),
    ))
    .await
    .expect("send");
    // Wait for the row so the forwarder has processed the disconnect.
    assert!(
        wait_until(Duration::from_secs(20), || {
            !writes_containing(&seen, "ws_event_audit").is_empty()
        })
        .await
    );
    // Every producer is gone: the open gap is written closed, not lost.
    drop(tx);
    let closed = wait_until(Duration::from_secs(20), || {
        writes_containing(&seen, "feed_gap_audit")
            .iter()
            .any(|l| l.contains("connection_index=1i") && l.contains("open_at_shutdown=t"))
    })
    .await;
    assert!(
        closed,
        "the open gap must be closed when every socket is gone"
    );
}

// ---------------------------------------------------------------------------
// Backpressure: a stalled writer fills the row channel, and the rows it has no
// room for go to disk. No row is lost.
// ---------------------------------------------------------------------------

/// This test's connection slot: no other test uses it, so its rows and log
/// lines can be told apart from every other test's.
const STALL_TEST_SLOT: u8 = 27;
/// Well past the 1,024-row channel.
const FLOOD_ROWS: usize = 1_200;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_regression_spawn_live_feed_lifecycle_audit_stalled_writer_loses_no_row() {
    bypass_proxy_for_loopback();
    let _spill_guard = spill_dir_lock().await;
    let (cap, metrics_handle) = global_observers();
    let marker = format!("connection_index={STALL_TEST_SLOT}");
    let dropped_before = dropped_rows(metrics_handle);
    let gate = Arc::new(StallGate::default());
    let stub = start_stub_gated(WriteMode::StallFirst, Arc::clone(&gate)).await;
    let (port, seen) = (stub.port, Arc::clone(&stub.seen));
    let tx = spawn_live_feed_lifecycle_audit(cfg_for(port));

    // The first row's flush is held by the stub until this test releases it.
    tx.send(lifecycle(
        DhanEndpointType::MainFeed,
        STALL_TEST_SLOT,
        WsEventKind::DialFailed,
        "first_row",
        None,
    ))
    .await
    .expect("send");
    let held = wait_until(Duration::from_secs(20), || {
        gate.taken.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;
    assert!(held, "the first write reaches the stub and is held");

    for _ in 0..FLOOD_ROWS {
        tx.send(lifecycle(
            DhanEndpointType::MainFeed,
            STALL_TEST_SLOT,
            WsEventKind::DialFailed,
            "flood_row",
            None,
        ))
        .await
        .expect("send");
    }
    let on_disk = wait_until(Duration::from_secs(20), || {
        !rows_on_disk("flood_row").is_empty()
    })
    .await;
    assert!(on_disk, "rows past the channel bound go to disk");

    // Release the stall. Every row is now in the database or on disk; a row can
    // be in both only if its request timed out, which DEDUP makes one row.
    gate.release.notify_one();
    let rows = || {
        let mut all = writes_containing(&seen, "flood_row");
        all.extend(rows_on_disk("flood_row"));
        all.sort_unstable();
        all.dedup();
        all.len()
    };
    let landed = wait_until(Duration::from_secs(30), || rows() >= FLOOD_ROWS).await;
    assert!(landed, "every row is kept: {} of {FLOOD_ROWS}", rows());
    assert_eq!(rows(), FLOOD_ROWS);
    assert!(
        (dropped_rows(metrics_handle) - dropped_before).abs() < f64::EPSILON,
        "a row on disk is not counted as dropped"
    );
    assert!(
        cap.lines_with(&["socket-lifecycle row was DROPPED", &marker])
            .is_empty(),
        "and not reported as dropped"
    );
    assert!(
        !cap.lines_with(&["the socket audit writer is behind"])
            .is_empty(),
        "the full channel is still said"
    );
    let exited_before = cap
        .lines_with(&["ws_event_audit consumer: all producers dropped"])
        .len();
    drop(tx);
    let _ = wait_until(Duration::from_secs(10), || {
        cap.lines_with(&["ws_event_audit consumer: all producers dropped"])
            .len()
            > exited_before
    })
    .await;
    // Remove the flood spill `.ilp` files created by this test so subsequent
    // tests in this binary do not inherit 176+ unrelated files in the shared
    // `data/spill/audit/ws_event_audit/` directory (#2423/#2424).
    let spill_dir = AuditSpillTable::WsEventAudit.default_dir();
    for path in list_spill_files(&spill_dir) {
        if std::fs::read_to_string(&path)
            .is_ok_and(|body| body.contains("flood_row") || body.contains(&marker))
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}
