//! Coverage tests for `tf_consistency_boot`: the async orchestrator
//! (`run_tf_consistency` → private `run_tf_pass` / `http_get_text`) driven
//! against a canned QuestDB `/exec` + ILP `/write` server on 127.0.0.1, plus
//! a few pure-fn edge arms.
//!
//! Every scenario uses a PAST trading date, so the readiness wait returns at
//! once with no floor (it only waits when the date is today).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use chrono::NaiveDate;
use serde_json::{Value, json};
use tickvault_app::tf_consistency_boot::{
    CandleRow, TF_VERIFY_DISCOVERY_ROW_LIMIT, TF_VERIFY_MAX_AUDIT_ROWS_PER_RUN,
    TF_VERIFY_MAX_RESPONSE_BYTES, TF_VERIFY_TF_UNION_ROW_LIMIT, TfConsistencySummaryData,
    bucket_grid, compare_tf, ist_day_start_nanos, judge_candles, parse_tf_union_dataset,
    previous_trading_day, recompute_window, run_tf_consistency, summary_event, tf_verify_targets,
};
use tickvault_app::tf_consistency_readiness::{TfNotReady, TfReadiness};
use tickvault_app::tf_consistency_retry::check_previous_session;
use tickvault_common::config::{QuestDbConfig, TradingConfig};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::tf_consistency_audit_persistence::FindingCategory;
use tickvault_trading::candles::TfIndex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

// ---------------------------------------------------------------------------
// Canned HTTP server
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Resp {
    status: u16,
    body: Vec<u8>,
    /// Send no Content-Length at all; the body ends at connection close.
    omit_len: bool,
}

impl Resp {
    fn json(v: &Value) -> Self {
        Self {
            status: 200,
            body: v.to_string().into_bytes(),
            omit_len: false,
        }
    }
    fn raw(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.as_bytes().to_vec(),
            omit_len: false,
        }
    }
}

type Handler = Arc<dyn Fn(&str, &str) -> Resp + Send + Sync>;

struct Mock {
    port: u16,
    log: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    fn requests(&self) -> Vec<String> {
        self.log.lock().expect("log lock").clone()
    }
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

async fn serve_one(mut s: TcpStream, handler: Handler, log: Arc<Mutex<Vec<String>>>) {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = vec![0u8; 64 * 1024];
    let header_end = loop {
        let Ok(n) = s.read(&mut tmp).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(p) = find_subslice(&buf, b"\r\n\r\n") {
            break p + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|l| {
            let lower = l.to_ascii_lowercase();
            lower
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let Ok(n) = s.read(&mut tmp).await else {
            return;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let target = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let url = reqwest::Url::parse(&format!("http://mock{target}")).expect("request target");
    let path = url.path().to_string();
    let query = url
        .query_pairs()
        .find(|(k, _)| k == "query")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();
    log.lock()
        .expect("log lock")
        .push(format!("{path} {query}"));
    let resp = handler(&path, &query);
    let mut out = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", resp.status);
    if !resp.omit_len {
        out.push_str(&format!("Content-Length: {}\r\n", resp.body.len()));
    }
    out.push_str("\r\n");
    let _ = s.write_all(out.as_bytes()).await;
    let _ = s.write_all(&resp.body).await;
    let _ = s.flush().await;
    let _ = s.shutdown().await;
}

async fn spawn_mock(handler: Handler) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = Arc::clone(&log);
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(serve_one(s, Arc::clone(&handler), Arc::clone(&log2)));
        }
    });
    Mock { port, log }
}

/// Keeps a second, inert `tracing` dispatcher registered for the whole test
/// process. While a scoped subscriber is the only registered dispatcher,
/// tracing-core caches a callsite as `never` when a thread with no
/// subscriber reaches it first, and the scoped subscriber then misses the
/// line. Call before installing the scoped subscriber.
fn keep_callsite_interest_shared() {
    static ANCHOR: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    ANCHOR.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
}

fn init_tracing() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_writer(std::io::sink)
            .with_max_level(tracing::Level::TRACE)
            .try_init();
    });
}

/// Keeps every request to the mock on loopback: appends `127.0.0.1` and
/// `localhost` to `NO_PROXY` / `no_proxy` once, before any HTTP client in this
/// binary exists (the session's agent proxy would otherwise be asked to
/// reach 127.0.0.1).
fn no_proxy_for_loopback() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let existing = std::env::var("NO_PROXY").unwrap_or_default();
        let no_proxy = if existing.is_empty() {
            "127.0.0.1,localhost".to_string()
        } else {
            format!("127.0.0.1,localhost,{existing}")
        };
        // SAFETY: set once, before any HTTP client in this binary is built.
        unsafe {
            std::env::set_var("NO_PROXY", &no_proxy);
            std::env::set_var("no_proxy", &no_proxy);
        }
    });
}

fn qcfg(port: u16) -> QuestDbConfig {
    no_proxy_for_loopback();
    init_tracing();
    QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port: port,
        pg_port: 1,
        ilp_port: 1,
    }
}

// ---------------------------------------------------------------------------
// Scenario routing
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Scenario {
    discovery: Option<Resp>,
    count: Option<Resp>,
    one_m: HashMap<i64, Resp>,
    union: HashMap<i64, Resp>,
    /// Per `(security_id, segment)` answers, consulted before the per-id
    /// maps: two instruments sharing an id in different segments.
    one_m_seg: HashMap<(i64, String), Resp>,
    union_seg: HashMap<(i64, String), Resp>,
    write_status: Option<u16>,
}

fn sid_in(q: &str) -> Option<i64> {
    let rest = &q[q.find("security_id = ")? + "security_id = ".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn seg_in(q: &str) -> Option<String> {
    let rest = &q[q.find("segment = '")? + "segment = '".len()..];
    Some(rest.chars().take_while(|c| *c != '\'').collect())
}

fn handler_for(sc: Scenario) -> Handler {
    Arc::new(move |path: &str, q: &str| {
        if path.starts_with("/write") {
            return Resp::raw(sc.write_status.unwrap_or(204), "");
        }
        if q.starts_with("SELECT DISTINCT security_id, segment") {
            return sc
                .discovery
                .clone()
                .unwrap_or_else(|| Resp::json(&json!({"dataset": []})));
        }
        if q.starts_with("SELECT count(*)") {
            return sc
                .count
                .clone()
                .unwrap_or_else(|| Resp::json(&json!({"dataset": [[0]]})));
        }
        if let Some(sid) = sid_in(q) {
            let key = seg_in(q).map(|seg| (sid, seg));
            let by_seg = if q.starts_with("SELECT * FROM (") {
                &sc.union_seg
            } else {
                &sc.one_m_seg
            };
            if let Some(resp) = key.as_ref().and_then(|k| by_seg.get(k)) {
                return resp.clone();
            }
            if q.starts_with("SELECT * FROM (") {
                return sc
                    .union
                    .get(&sid)
                    .cloned()
                    .unwrap_or_else(|| Resp::json(&json!({"dataset": []})));
            }
            return sc
                .one_m
                .get(&sid)
                .cloned()
                .unwrap_or_else(|| Resp::json(&json!({"dataset": []})));
        }
        // DDL (CREATE / ALTER) and anything else.
        Resp::raw(200, "{\"ddl\":\"OK\"}")
    })
}

// ---------------------------------------------------------------------------
// Data builders
// ---------------------------------------------------------------------------

/// A past Monday (a trading day; never today).
fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2025, 6, 2).expect("date")
}

fn ds() -> i64 {
    ist_day_start_nanos(day())
}

fn row(sod: i64, price: f64, volume: i64) -> CandleRow {
    CandleRow {
        ts_nanos: ds() + sod * 1_000_000_000,
        open: price,
        high: price + 0.5,
        low: price - 0.5,
        close: price + 0.25,
        volume,
        tick_count: 3,
    }
}

/// Every minute 09:15..15:45 (390 rows) with a varying price.
fn full_day_1m() -> Vec<CandleRow> {
    (0..390)
        .map(|m| row(33_300 + m * 60, 100.0 + ((m % 7) as f64) * 0.25, 10 + m))
        .collect()
}

/// The stored higher-TF rows a correct fold would write for `rows_1m`.
fn tf_rows_for(rows_1m: &[CandleRow]) -> Vec<(&'static str, CandleRow)> {
    let mut out = Vec::new();
    for tf in tf_verify_targets() {
        for w in bucket_grid(tf.seconds_per_bucket()) {
            let start = i64::from(w.start_secs_of_day);
            let end = i64::from(w.end_effective_secs_of_day);
            let members: Vec<CandleRow> = rows_1m
                .iter()
                .copied()
                .filter(|r| {
                    let sod = (r.ts_nanos - ds()) / 1_000_000_000;
                    sod >= start && sod < end
                })
                .collect();
            if let Ok(Some(rec)) = recompute_window(&members) {
                out.push((
                    tf.display_name(),
                    CandleRow {
                        ts_nanos: ds() + start * 1_000_000_000,
                        open: rec.open,
                        high: rec.high,
                        low: rec.low,
                        close: rec.close,
                        volume: rec.volume,
                        tick_count: rec.tick_count,
                    },
                ));
            }
        }
    }
    out
}

fn one_m_json(rows: &[CandleRow]) -> Resp {
    let ds: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!([
                r.ts_nanos,
                r.open,
                r.high,
                r.low,
                r.close,
                r.volume,
                r.tick_count
            ])
        })
        .collect();
    Resp::json(&json!({ "dataset": ds }))
}

fn union_json(rows: &[(&str, CandleRow)]) -> Resp {
    let ds: Vec<Value> = rows
        .iter()
        .map(|(l, r)| {
            json!([
                l,
                r.ts_nanos,
                r.open,
                r.high,
                r.low,
                r.close,
                r.volume,
                r.tick_count
            ])
        })
        .collect();
    Resp::json(&json!({ "dataset": ds }))
}

fn discovery(pairs: &[(i64, &str)]) -> Resp {
    let ds: Vec<Value> = pairs.iter().map(|(s, g)| json!([s, g])).collect();
    Resp::json(&json!({ "dataset": ds }))
}

async fn run(sc: Scenario) -> (TfConsistencySummaryData, Mock) {
    let mock = spawn_mock(handler_for(sc)).await;
    let summary = run_tf_consistency(&qcfg(mock.port), day()).await;
    (summary, mock)
}

#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("captured log lock")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn run_with_captured_log(sc: Scenario) -> (TfConsistencySummaryData, Mock, String) {
    use tracing::instrument::WithSubscriber as _;
    let captured = CapturedLog::default();
    let writer = captured.clone();
    keep_callsite_interest_shared();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || writer.clone())
        .finish();
    let (summary, mock) = run(sc).with_subscriber(subscriber).await;
    let log = String::from_utf8(captured.0.lock().expect("captured log lock").clone())
        .expect("fixture tracing is UTF-8");
    (summary, mock, log)
}

fn padded_empty_discovery(len: usize, omit_len: bool) -> Resp {
    let mut response = discovery(&[]);
    assert!(len >= response.body.len());
    response.body.resize(len, b' ');
    response.omit_len = omit_len;
    // Padding changes only the size, so disabling a cap would accept this
    // discovery result rather than fail on malformed JSON or a short body.
    assert_eq!(
        serde_json::from_slice::<Value>(&response.body).expect("valid fixture"),
        json!({"dataset": []})
    );
    response
}

/// A port that never answers: the listener stays bound for the life of the
/// test process (so a parallel test can never be handed the same port) and
/// closes every accepted connection before reading a byte. The pass sees a
/// transport error on `send`, the same `questdb_unreachable` branch a
/// refused connection takes.
fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in l.incoming() {
            drop(stream);
        }
    });
    port
}

/// The 5m bar for 09:15 of `full_day_1m`, computed by hand from minutes
/// 0..=4: prices 100.00, 100.25, 100.50, 100.75, 101.00 (each row's
/// open = price, high = price + 0.5, low = price - 0.5, close = price +
/// 0.25, volume 10 + m, 3 ticks). Open = first open 100.00; high = 101.00 +
/// 0.5; low = 100.00 - 0.5; close = last close 101.00 + 0.25; volume =
/// 10 + 11 + 12 + 13 + 14; ticks = 5 x 3.
fn hand_5m_0915() -> CandleRow {
    CandleRow {
        ts_nanos: ds() + 33_300 * 1_000_000_000,
        open: 100.00,
        high: 101.50,
        low: 99.50,
        close: 101.25,
        volume: 60,
        tick_count: 15,
    }
}

/// The 15m bar for 09:15 of `full_day_1m`, by hand from minutes 0..=14:
/// prices cycle 100.00..101.50 in 0.25 steps (m % 7), so the highest price
/// is 101.50 (m = 6, 13) and the lowest 100.00; minute 14 is m % 7 = 0.
/// Open 100.00; high 101.50 + 0.5; low 100.00 - 0.5; close 100.00 + 0.25;
/// volume = 10 + 11 + ... + 24 = 255; ticks = 15 x 3.
fn hand_15m_0915() -> CandleRow {
    CandleRow {
        ts_nanos: ds() + 33_300 * 1_000_000_000,
        open: 100.00,
        high: 102.00,
        low: 99.50,
        close: 100.25,
        volume: 255,
        tick_count: 45,
    }
}

fn tf_label(secs: u32) -> &'static str {
    TfIndex::ALL
        .into_iter()
        .find(|t| t.seconds_per_bucket() == secs)
        .expect("frame")
        .display_name()
}

// ---------------------------------------------------------------------------
// Orchestrator scenarios
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_unreachable_questdb_reads_blind_and_degraded() {
    let s = run_tf_consistency(&qcfg(free_port()), day()).await;
    assert_eq!(s.dhan_date_ist, "2025-06-02");
    assert_eq!(s.status_label, "blind");
    assert!(s.degraded, "unreachable reads must degrade");
    assert_eq!(s.instruments, 0);
    assert_eq!(s.buckets_compared, 0);
    assert!(!s.truncated);
    assert!(s.top_detail.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_discovery_and_count_http_500_reads_blind() {
    let sc = Scenario {
        discovery: Some(Resp::raw(500, "boom")),
        count: Some(Resp::raw(500, "boom")),
        ..Scenario::default()
    };
    let (s, mock) = run(sc).await;
    assert_eq!(s.status_label, "blind");
    assert!(s.degraded);
    assert_eq!(s.instruments, 0);
    let reqs = mock.requests();
    assert!(
        reqs.iter()
            .any(|r| r.contains("SELECT count(*) FROM ticks")),
        "empty discovery must ask the source table: {reqs:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_discovery_malformed_json_reads_blind_degraded() {
    let sc = Scenario {
        discovery: Some(Resp::raw(200, "not json at all")),
        count: Some(Resp::json(&json!({"dataset": [[0]]}))),
        ..Scenario::default()
    };
    let (s, _mock) = run(sc).await;
    assert_eq!(s.status_label, "blind");
    assert!(s.degraded);
    assert_eq!(s.instruments, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_empty_discovery_and_empty_source_reads_no_data() {
    let sc = Scenario {
        discovery: Some(discovery(&[])),
        count: Some(Resp::json(&json!({"dataset": [[0]]}))),
        ..Scenario::default()
    };
    let (s, mock) = run(sc).await;
    assert_eq!(s.status_label, "no_data");
    assert!(!s.degraded);
    assert_eq!(s.instruments, 0);
    // The ensure DDL ran against the same server.
    assert!(mock.requests().iter().any(|r| r.contains("ALTER TABLE")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_empty_discovery_with_source_rows_reads_blind() {
    let sc = Scenario {
        discovery: Some(discovery(&[])),
        count: Some(Resp::json(&json!({"dataset": [[42]]}))),
        ..Scenario::default()
    };
    let (s, _mock) = run(sc).await;
    assert_eq!(
        s.status_label, "blind",
        "ticks without candles is the dead-fold class"
    );
    assert!(!s.degraded, "the count read itself succeeded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_empty_discovery_count_malformed_degrades() {
    let sc = Scenario {
        discovery: Some(discovery(&[])),
        count: Some(Resp::json(&json!({"dataset": []}))),
        ..Scenario::default()
    };
    let (s, _mock) = run(sc).await;
    assert_eq!(s.status_label, "blind");
    assert!(
        s.degraded,
        "an unparseable count is a failed read, never zero"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_discovery_declared_oversize_is_refused() {
    for len in [
        TF_VERIFY_MAX_RESPONSE_BYTES,
        TF_VERIFY_MAX_RESPONSE_BYTES + 1,
    ] {
        let sc = Scenario {
            discovery: Some(padded_empty_discovery(len, false)),
            count: Some(Resp::json(&json!({"dataset": [[0]]}))),
            ..Scenario::default()
        };
        let (s, _mock, log) = run_with_captured_log(sc).await;
        if len == TF_VERIFY_MAX_RESPONSE_BYTES {
            assert_eq!(
                s.status_label, "no_data",
                "the exact cap is accepted: {log}"
            );
            assert!(!s.degraded);
        } else {
            assert_eq!(s.status_label, "blind");
            assert!(s.degraded);
            // A verdict alone would also pass if the header gate were removed
            // and the post-read cap rejected the body. Pin the earlier reason.
            assert!(
                log.contains(&format!("declared content-length {len} bytes exceeds")),
                "the declared-length gate must reject before the body cap: {log}"
            );
            assert!(!log.contains("response body"));
        }
        assert_eq!(s.instruments, 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_discovery_streamed_oversize_body_is_refused() {
    for len in [
        TF_VERIFY_MAX_RESPONSE_BYTES,
        TF_VERIFY_MAX_RESPONSE_BYTES + 1,
    ] {
        let sc = Scenario {
            discovery: Some(padded_empty_discovery(len, true)),
            count: Some(Resp::json(&json!({"dataset": [[0]]}))),
            ..Scenario::default()
        };
        let (s, _mock, log) = run_with_captured_log(sc).await;
        if len == TF_VERIFY_MAX_RESPONSE_BYTES {
            assert_eq!(
                s.status_label, "no_data",
                "the exact cap is accepted: {log}"
            );
            assert!(!s.degraded);
        } else {
            assert_eq!(s.status_label, "blind");
            assert!(s.degraded);
            assert!(
                log.contains(&format!("response body {len} bytes exceeds")),
                "the streamed body must hit the actual size gate: {log}"
            );
            assert!(!log.contains("declared content-length"));
        }
        assert_eq!(s.instruments, 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_consistent_instrument_reads_pass() {
    let rows = full_day_1m();
    let mut tf = tf_rows_for(&rows);
    // The 09:15 5m and 15m stored rows are the HAND-computed literals, not
    // the fixture's own recompute, so a bug shared by `recompute_window` /
    // `bucket_grid` and this fixture cannot make the pass read clean.
    for (secs, literal) in [(300, hand_5m_0915()), (900, hand_15m_0915())] {
        let label = tf_label(secs);
        let slot = tf
            .iter_mut()
            .find(|(l, r)| *l == label && r.ts_nanos == literal.ts_nanos)
            .expect("a 09:15 row of that frame");
        slot.1 = literal;
    }
    let mut sc = Scenario {
        discovery: Some(discovery(&[(5001, "IDX_I")])),
        ..Scenario::default()
    };
    sc.one_m.insert(5001, one_m_json(&rows));
    sc.union.insert(5001, union_json(&tf));
    let (s, mock) = run(sc).await;
    assert_eq!(s.status_label, "pass", "summary: {s:?}");
    assert_eq!(s.instruments, 1);
    assert_eq!(s.buckets_compared, tf.len() as u64);
    assert_eq!(s.mismatches, 0);
    assert_eq!(s.missing_tf_rows, 0);
    assert_eq!(s.duplicates, 0);
    assert!(!s.degraded);
    assert!(s.top_detail.is_empty());
    let reqs = mock.requests();
    assert_eq!(
        reqs.iter().filter(|r| r.starts_with("/write")).count(),
        1,
        "a clean pass writes no finding, only the run's own row: {reqs:?}"
    );
    assert!(reqs.iter().any(|r| r.contains("FROM candles_1m")));
}

#[test]
fn test_tf_consistency_boot_recompute_window_matches_hand_computed_5m_and_15m_bars() {
    let rows = full_day_1m();
    for (minutes, literal) in [(5_usize, hand_5m_0915()), (15, hand_15m_0915())] {
        let rec = recompute_window(&rows[..minutes])
            .expect("no overflow")
            .expect("members present");
        assert_eq!(rec.open, literal.open, "{minutes}m open");
        assert_eq!(rec.high, literal.high, "{minutes}m high");
        assert_eq!(rec.low, literal.low, "{minutes}m low");
        assert_eq!(rec.close, literal.close, "{minutes}m close");
        assert_eq!(rec.volume, literal.volume, "{minutes}m volume");
        assert_eq!(rec.tick_count, literal.tick_count, "{minutes}m ticks");
    }
    // The grid's first 5m and 15m windows are exactly those minutes.
    let w5 = bucket_grid(300)[0];
    assert_eq!(
        (w5.start_secs_of_day, w5.end_effective_secs_of_day),
        (33_300, 33_600)
    );
    let w15 = bucket_grid(900)[0];
    assert_eq!(
        (w15.start_secs_of_day, w15.end_effective_secs_of_day),
        (33_300, 34_200)
    );
}

/// I-P1-11: the same `security_id` 27 in `IDX_I` and `NSE_EQ` is two
/// instruments. Each is queried with its own segment and judged on its own
/// rows: the index is clean, the equity has one wrong 5m close, and the
/// finding names the equity alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_same_id_in_two_segments_is_two_instruments() {
    let rows = full_day_1m();
    let clean_tf = tf_rows_for(&rows);
    let mut bad_tf = clean_tf.clone();
    let m5 = tf_label(300);
    let idx = bad_tf.iter().position(|(l, _)| *l == m5).expect("a 5m row");
    bad_tf[idx].1.close += 1.0;
    let mut sc = Scenario {
        discovery: Some(discovery(&[(27, "IDX_I"), (27, "NSE_EQ")])),
        write_status: Some(204),
        ..Scenario::default()
    };
    for (seg, tf) in [("IDX_I", &clean_tf), ("NSE_EQ", &bad_tf)] {
        sc.one_m_seg
            .insert((27, seg.to_string()), one_m_json(&rows));
        sc.union_seg.insert((27, seg.to_string()), union_json(tf));
    }
    let (s, mock) = run(sc).await;
    assert_eq!(s.instruments, 2, "summary: {s:?}");
    assert_eq!(s.buckets_compared, 2 * clean_tf.len() as u64);
    assert_eq!(s.mismatches, 1, "summary: {s:?}");
    assert_eq!(s.status_label, "mismatch");
    assert!(
        s.top_detail.iter().any(|d| d.contains("NSE_EQ id 27")),
        "{:?}",
        s.top_detail
    );
    assert!(
        !s.top_detail.iter().any(|d| d.contains("IDX_I id 27")),
        "the clean index must not inherit the equity's finding: {:?}",
        s.top_detail
    );
    let reqs = mock.requests();
    for seg in ["IDX_I", "NSE_EQ"] {
        let key = format!("security_id = 27 AND segment = '{seg}'");
        let per_seg: Vec<&String> = reqs.iter().filter(|r| r.contains(&key)).collect();
        assert!(
            per_seg.iter().any(|r| r.contains("FROM candles_1m"))
                && per_seg
                    .iter()
                    .any(|r| r.starts_with("/exec SELECT * FROM (")),
            "both reads for {seg}: {reqs:?}"
        );
    }
}

/// Builds the mismatch fixture: a changed 5m close, an off-grid 15m row and a
/// duplicated 1m minute.
fn mismatch_scenario(sid: i64, write_status: u16) -> Scenario {
    let mut rows = full_day_1m();
    let dup = rows[0];
    rows.insert(1, dup);
    let clean: Vec<CandleRow> = full_day_1m();
    let mut tf = tf_rows_for(&clean);
    let m5 = TfIndex::ALL
        .into_iter()
        .find(|t| t.seconds_per_bucket() == 300)
        .expect("5m frame")
        .display_name();
    let idx = tf.iter().position(|(l, _)| *l == m5).expect("a 5m row");
    tf[idx].1.close += 1.0;
    let m15 = TfIndex::ALL
        .into_iter()
        .find(|t| t.seconds_per_bucket() == 900)
        .expect("15m frame")
        .display_name();
    tf.push((m15, row(33_300 + 60, 100.0, 1)));
    let mut sc = Scenario {
        discovery: Some(discovery(&[(sid, "IDX_I")])),
        write_status: Some(write_status),
        ..Scenario::default()
    };
    sc.one_m.insert(sid, one_m_json(&rows));
    sc.union.insert(sid, union_json(&tf));
    sc
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_mismatch_offgrid_duplicate_persists_findings() {
    let (s, mock) = run(mismatch_scenario(5002, 204)).await;
    assert_eq!(s.status_label, "mismatch", "summary: {s:?}");
    assert!(s.mismatches >= 1);
    assert_eq!(s.off_grid, 1);
    assert_eq!(s.duplicates, 1);
    assert!(!s.degraded, "the audit flush succeeded");
    assert!(!s.top_detail.is_empty());
    assert!(s.top_detail.iter().any(|d| d.contains("5002")));
    assert!(
        mock.requests().iter().any(|r| r.starts_with("/write")),
        "findings must be flushed to the audit table"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_audit_flush_rejected_degrades_the_run() {
    let (s, mock) = run(mismatch_scenario(5003, 500)).await;
    assert_eq!(s.status_label, "mismatch");
    assert!(s.degraded, "a refused audit flush must degrade the run");
    assert_eq!(
        mock.requests()
            .iter()
            .filter(|r| r.starts_with("/write"))
            .count(),
        4,
        "the findings once, then the run's own row three times"
    );
}

/// 2026-12-24: the run's own row lands on a healthy database, and an outage
/// gives up after its bounded attempts without failing the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_persist_run_row_lands_once_and_gives_up_bounded() {
    use tickvault_app::tf_consistency_run_row::persist_run_row;
    use tickvault_storage::tf_consistency_audit_persistence::TfConsistencyRunRow;
    let row = TfConsistencyRunRow {
        run_ts_ist_nanos: ds() + 56_400 * 1_000_000_000,
        trading_date_ist_nanos: ds(),
        feed: "dhan",
        status: "pass",
        instruments: 1,
        buckets_compared: 10,
        findings: 0,
    };
    for (write_status, landed, writes) in [(204, true, 1), (500, false, 3)] {
        let sc = Scenario {
            write_status: Some(write_status),
            ..Scenario::default()
        };
        let mock = spawn_mock(handler_for(sc)).await;
        assert_eq!(persist_run_row(&qcfg(mock.port), row).await, landed);
        assert_eq!(mock.requests().len(), writes, "status {write_status}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_per_instrument_failure_matrix_reads_degraded() {
    let good = full_day_1m();
    let good_tf = tf_rows_for(&good);
    let mut sc = Scenario::default();
    let mut pairs: Vec<(i64, &str)> = Vec::new();

    // 6001: poisoned segment (never queried).
    pairs.push((6001, "x' OR '1'='1"));
    // 6002..=6007: out-of-session 1m row -> data-derived exclusion (6 > the
    // 5-sample cap).
    for sid in 6002..=6007 {
        pairs.push((sid, "IDX_I"));
        let mut rows = good.clone();
        rows.insert(0, row(30_000, 100.0, 1));
        sc.one_m.insert(sid, one_m_json(&rows));
    }
    // 6010: 1m truncated (501 in-session rows: duplicates allowed).
    pairs.push((6010, "IDX_I"));
    let mut trunc = good.clone();
    while trunc.len() < 501 {
        trunc.push(good[0]);
    }
    trunc.sort_by_key(|r| r.ts_nanos);
    sc.one_m.insert(6010, one_m_json(&trunc));
    // 6011: 1m HTTP 500.
    pairs.push((6011, "IDX_I"));
    sc.one_m.insert(6011, Resp::raw(500, "x"));
    // 6012: 1m malformed.
    pairs.push((6012, "IDX_I"));
    sc.one_m.insert(6012, Resp::raw(200, "{"));
    // 6013: union truncated.
    pairs.push((6013, "IDX_I"));
    sc.one_m.insert(6013, one_m_json(&good));
    let mut big_union = good_tf.clone();
    while big_union.len() <= TF_VERIFY_TF_UNION_ROW_LIMIT {
        big_union.push(good_tf[0]);
    }
    sc.union.insert(6013, union_json(&big_union));
    // 6014: union HTTP 500.
    pairs.push((6014, "IDX_I"));
    sc.one_m.insert(6014, one_m_json(&good));
    sc.union.insert(6014, Resp::raw(503, "x"));
    // 6015: union malformed.
    pairs.push((6015, "IDX_I"));
    sc.one_m.insert(6015, one_m_json(&good));
    sc.union.insert(6015, Resp::raw(200, "[]"));
    // 6016: volume overflow in the first window of every frame.
    pairs.push((6016, "IDX_I"));
    sc.one_m.insert(
        6016,
        one_m_json(&[row(33_300, 100.0, i64::MAX), row(33_360, 100.0, i64::MAX)]),
    );
    // 6017: clean.
    pairs.push((6017, "IDX_I"));
    sc.one_m.insert(6017, one_m_json(&good));
    sc.union.insert(6017, union_json(&good_tf));

    sc.discovery = Some(discovery(&pairs));
    let (s, mock) = run(sc).await;
    // Examined: 6010..=6017 (8). Excluded: 6001 (bad segment), 6002..=6007.
    assert_eq!(s.instruments, 8, "summary: {s:?}");
    assert_eq!(s.buckets_compared, good_tf.len() as u64);
    assert!(s.degraded);
    assert_eq!(s.status_label, "degraded");
    assert_eq!(s.mismatches, 0);
    let reqs = mock.requests();
    assert!(
        !reqs.iter().any(|r| r.contains("OR '1'='1")),
        "a poisoned segment must never reach a follow-up query"
    );
    for excluded in 6002..=6007 {
        assert!(
            !reqs.iter().any(|r| r.starts_with("/exec SELECT * FROM (")
                && r.contains(&format!("security_id = {excluded} "))),
            "an out-of-session instrument is never compared ({excluded})"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_audit_row_cap_truncates_and_counts_all() {
    // 40 instruments with full 1m days and NO higher-TF rows: every window is
    // a missing row, ~291 per instrument, past the 10,000-row audit cap.
    let good = full_day_1m();
    let per_sid = tf_rows_for(&good).len() as u64;
    let mut sc = Scenario::default();
    let mut pairs = Vec::new();
    for sid in 8001..8041 {
        pairs.push((sid, "IDX_I"));
        sc.one_m.insert(sid, one_m_json(&good));
    }
    sc.discovery = Some(discovery(&pairs));
    let (s, mock) = run(sc).await;
    assert_eq!(s.instruments, 40);
    assert_eq!(s.missing_tf_rows, 40 * per_sid);
    assert!(40 * per_sid > TF_VERIFY_MAX_AUDIT_ROWS_PER_RUN as u64);
    assert!(s.truncated, "past the audit cap the run reads truncated");
    assert_eq!(s.status_label, "blind", "zero buckets compared: {s:?}");
    assert!(s.top_detail.len() <= 10);
    assert!(mock.requests().iter().any(|r| r.starts_with("/write")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_tf_consistency_boot_run_always_on_instrument_is_excluded() {
    let idx_code =
        tickvault_common::segment::segment_str_to_code("IDX_I").expect("IDX_I is a segment");
    let mut set = HashSet::new();
    set.insert((7001_u64, idx_code));
    tickvault_common::always_on::init_always_on_segments(set);
    let mut sc = Scenario {
        discovery: Some(discovery(&[(7001, "IDX_I")])),
        ..Scenario::default()
    };
    sc.one_m.insert(7001, one_m_json(&full_day_1m()));
    let (s, mock) = run(sc).await;
    assert_eq!(s.instruments, 0);
    assert_eq!(s.buckets_compared, 0);
    assert_eq!(s.status_label, "blind", "rows seen, nothing compared");
    assert!(
        !mock
            .requests()
            .iter()
            .any(|r| r.contains("security_id = 7001 ")),
        "an always-on instrument is never queried"
    );
}

#[tokio::test(start_paused = true)]
async fn test_tf_consistency_boot_run_discovery_truncation_tripwire_reads_degraded() {
    // LIMIT+1 rows, every segment poisoned so no follow-up query runs; the
    // politeness sleeps advance on the paused clock.
    let rows: Vec<Value> = (0..=TF_VERIFY_DISCOVERY_ROW_LIMIT as i64)
        .map(|i| json!([i + 1, "BAD"]))
        .collect();
    let sc = Scenario {
        discovery: Some(Resp::json(&json!({ "dataset": rows }))),
        ..Scenario::default()
    };
    let (s, mock) = run(sc).await;
    assert!(s.degraded);
    assert_eq!(s.instruments, 0);
    assert_eq!(s.status_label, "blind");
    assert!(
        !mock.requests().iter().any(|r| r.contains("security_id = ")),
        "no follow-up query for refused segments"
    );
}

// ---------------------------------------------------------------------------
// Pure-fn edge arms
// ---------------------------------------------------------------------------

#[test]
fn test_tf_consistency_boot_previous_trading_day_seven_closed_days_is_none() {
    // Mon 2025-06-02 .. Fri 2025-06-06 holidays; looking back from Mon
    // 2025-06-09 crosses Sun, Sat and the five holidays: seven closed days.
    let holidays: Vec<Value> = (2..=6)
        .map(|d| json!({"date": format!("2025-06-0{d}"), "name": "test"}))
        .collect();
    let cfg: TradingConfig = serde_json::from_value(json!({
        "market_open_time": "09:15:00",
        "market_close_time": "15:30:00",
        "order_cutoff_time": "15:29:00",
        "data_collection_start": "09:00:00",
        "data_collection_end": "16:00:00",
        "timezone": "Asia/Kolkata",
        "max_orders_per_second": 10,
        "nse_holidays": holidays,
    }))
    .expect("trading config");
    let cal = TradingCalendar::from_config(&cfg).expect("calendar");
    let from = NaiveDate::from_ymd_opt(2025, 6, 9).expect("date");
    assert_eq!(previous_trading_day(&cal, from), None);
    // One day later the lookback reaches Mon 2025-06-09 itself.
    let from2 = NaiveDate::from_ymd_opt(2025, 6, 10).expect("date");
    assert_eq!(previous_trading_day(&cal, from2), Some(from));
}

#[test]
fn test_tf_consistency_boot_parse_tf_union_non_string_label_row_is_skipped() {
    let label = tf_verify_targets()[0].display_name();
    let body = json!({"dataset": [
        [7, 1, 1.0, 1.0, 1.0, 1.0, 1, 1],
        [label, 1_000, 1.0, 2.0, 0.5, 1.5, 10, 2],
        "not a row"
    ]})
    .to_string();
    let (rows, truncated) = parse_tf_union_dataset(&body, 10).expect("parse");
    assert!(!truncated);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.ts_nanos, 1_000);
    assert_eq!(rows[0].1.volume, 10);
}

#[test]
fn test_tf_consistency_boot_compare_tf_skips_pre_session_1m_rows() {
    // A 1m row at 09:00 sits before every window: the cursor walks past it
    // and it lands in no bucket.
    let tf = tf_verify_targets()[0];
    let pre = row(32_400, 50.0, 999);
    let first = row(33_300, 100.0, 10);
    let (findings, counts) = compare_tf(tf, &[pre, first], &[], ds(), None);
    let missing: Vec<_> = findings
        .iter()
        .filter(|f| f.category == FindingCategory::MissingTfRow)
        .collect();
    assert_eq!(missing.len(), 1, "only the 09:15 window has a member");
    assert_eq!(missing[0].bucket_secs_of_day, 33_300);
    assert_eq!(
        missing[0].recomputed_volume, 10,
        "the 09:00 row is not counted"
    );
    assert_eq!(missing[0].one_m_rows, 1);
    assert_eq!(counts.buckets_compared, 0);
}

// ---------------------------------------------------------------------------
// 2026-12-24: candles still on their way in, a price correction between the
// two reads, and a session day whose check never finished
// ---------------------------------------------------------------------------

/// The wait gave up with candles still on their way in: an absent longer row,
/// or a day whose tail is on neither side, is no finding and no pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_judge_candles_never_judges_rows_that_are_still_arriving() {
    let rows = full_day_1m();
    let all = tf_rows_for(&rows);
    let mut one_absent = all.clone();
    one_absent.pop();
    let cut = ds() + 54_000 * 1_000_000_000; // 15:00
    let head_1m: Vec<CandleRow> = rows.iter().copied().filter(|r| r.ts_nanos < cut).collect();
    let head_tf = tf_rows_for(&head_1m);
    for (one_m, tf) in [(&rows, &one_absent), (&head_1m, &head_tf)] {
        for reason in [
            TfNotReady::SealsPending,
            TfNotReady::SealSpillStaged,
            TfNotReady::NotApplied,
            TfNotReady::NoSweep,
        ] {
            let mut sc = Scenario {
                discovery: Some(discovery(&[(5010, "NSE_EQ")])),
                ..Scenario::default()
            };
            sc.one_m.insert(5010, one_m_json(one_m));
            sc.union.insert(5010, union_json(tf));
            let mock = spawn_mock(handler_for(sc)).await;
            let config = qcfg(mock.port);
            let readiness = TfReadiness {
                sealed_through_secs_of_day: None,
                verdict: Err(reason),
            };
            let s = judge_candles(&config, &reqwest::Client::new(), day(), readiness).await;
            assert_eq!(s.status_label, "degraded", "{reason:?}: {s:?}");
            assert_eq!(s.missing_tf_rows + s.no_coverage + s.mismatches, 0);
            assert!(s.degraded && s.buckets_compared > 0);
            assert!(s.top_detail.is_empty());
        }
    }
}

/// No row at all while the day's candles wait on disk is not an empty day; a
/// feed that was off still is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_judge_candles_with_every_candle_still_on_disk_is_blind() {
    for (reason, status) in [
        (TfNotReady::SealSpillStaged, "blind"),
        (TfNotReady::NoSweep, "no_data"),
    ] {
        let mock = spawn_mock(handler_for(Scenario::default())).await;
        let config = qcfg(mock.port);
        let readiness = TfReadiness {
            sealed_through_secs_of_day: None,
            verdict: Err(reason),
        };
        let s = judge_candles(&config, &reqwest::Client::new(), day(), readiness).await;
        assert_eq!(s.status_label, status, "{reason:?}: {s:?}");
    }
}

/// The answer reaches the Telegram event unchanged.
#[test]
fn test_summary_event_carries_the_answer() {
    let event = summary_event(TfConsistencySummaryData {
        dhan_date_ist: "2025-06-02".to_string(),
        instruments: 3,
        buckets_compared: 40,
        mismatches: 1,
        missing_tf_rows: 2,
        no_coverage: 0,
        off_grid: 0,
        duplicates: 0,
        degraded: false,
        truncated: false,
        status_label: "mismatch".to_string(),
        top_detail: Vec::new(),
    });
    let text = event.to_message();
    assert!(
        text.contains("Value differences: 1 | Missing candles: 2"),
        "{text}"
    );
}

/// An official closing price rewrites the last bars between the 1-minute read
/// and the longer one: the second read of the contract agrees, so the day
/// passes. A difference that stays is still a finding.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_a_price_correction_between_two_reads_is_no_finding() {
    let before = full_day_1m();
    let mut after = before.clone();
    let last = after.len() - 1;
    after[last].close += 3.0;
    after[last].high += 3.0;
    let corrected_tf = tf_rows_for(&after);
    for (second_1m, status) in [(&after, "pass"), (&before, "mismatch")] {
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut first = Scenario {
            discovery: Some(discovery(&[(5011, "NSE_EQ")])),
            ..Scenario::default()
        };
        first.union.insert(5011, union_json(&corrected_tf));
        let mut second = first.clone();
        first.one_m.insert(5011, one_m_json(&before));
        second.one_m.insert(5011, one_m_json(second_1m));
        let (first, second) = (handler_for(first), handler_for(second));
        let seen = Arc::clone(&reads);
        let mock = spawn_mock(Arc::new(move |path: &str, q: &str| {
            let is_1m = q.contains("FROM candles_1m") && q.contains("security_id = 5011");
            if is_1m && seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return first(path, q);
            }
            second(path, q)
        }))
        .await;
        let s = run_tf_consistency(&qcfg(mock.port), day()).await;
        assert_eq!(s.status_label, status, "{s:?}");
        assert_eq!(s.buckets_compared, corrected_tf.len() as u64);
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}

fn no_holiday_calendar() -> TradingCalendar {
    let cfg: TradingConfig = serde_json::from_value(json!({
        "market_open_time": "09:15:00",
        "market_close_time": "15:30:00",
        "order_cutoff_time": "15:29:00",
        "data_collection_start": "09:00:00",
        "data_collection_end": "16:00:00",
        "timezone": "Asia/Kolkata",
        "max_orders_per_second": 10,
        "nse_holidays": [],
    }))
    .expect("trading config");
    TradingCalendar::from_config(&cfg).expect("calendar")
}

/// The previous day is not judged while its candles are still going into the
/// tables: the check waits for its second chance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_check_previous_session_waits_until_settled_without_a_sweep() {
    let mock = spawn_mock(Arc::new(|_: &str, q: &str| {
        if q.contains("wal_tables()") {
            return Resp::json(&json!({
                "columns": [{"name": "name"}, {"name": "suspended"}],
                "dataset": [["candles_1m", true]]
            }));
        }
        Resp::json(&json!({ "dataset": [] }))
    }))
    .await;
    let config = qcfg(mock.port);
    let notifier = tickvault_core::notification::NotificationService::disabled();
    let today = day().succ_opt().expect("next day");
    let done =
        check_previous_session(&config, &no_holiday_calendar(), &notifier, (today, 30_660)).await;
    assert!(!done);
    let asked = mock.requests();
    assert!(asked.iter().any(|r| r.contains("wal_tables()")));
    assert!(!asked.iter().any(|r| r.contains("SELECT DISTINCT")));
}

/// Monday 2025-06-02 is the previous session day of Tuesday 2025-06-03.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_check_previous_session_checks_a_day_with_no_answer_once() {
    let calendar = no_holiday_calendar();
    let notifier = tickvault_core::notification::NotificationService::disabled();
    let today = day().succ_opt().expect("next day");
    let (morning, midday) = (30_660, 43_200);
    // (saved answer, second of the day, done, was the day read)
    for (saved, now, done, read) in [
        (Some("blind"), morning, true, true),
        (None, morning, true, true),
        (Some("pass"), morning, true, false),
        (Some("mismatch"), morning, true, false),
        (Some("blind"), midday, false, false),
    ] {
        // A repeating difference, so the check ends `mismatch` and writes no
        // pass file.
        let inner = handler_for(mismatch_scenario(5012, 204));
        let mock = spawn_mock(Arc::new(move |path: &str, q: &str| {
            if q.starts_with("SELECT run_status") {
                let rows: Vec<Value> = saved.iter().map(|s| json!([s])).collect();
                return Resp::json(&json!({ "dataset": rows }));
            }
            if q.contains("wal_tables()") {
                return Resp::json(&json!({
                    "columns": [{"name": "name"}, {"name": "suspended"}],
                    "dataset": []
                }));
            }
            inner(path, q)
        }))
        .await;
        let config = qcfg(mock.port);
        let answered = check_previous_session(&config, &calendar, &notifier, (today, now)).await;
        assert_eq!(answered, done, "{saved:?} at {now}");
        let asked = mock.requests();
        assert_eq!(
            asked
                .iter()
                .any(|r| r.contains("SELECT DISTINCT security_id")),
            read,
            "{saved:?} at {now}: {asked:?}"
        );
    }
}
