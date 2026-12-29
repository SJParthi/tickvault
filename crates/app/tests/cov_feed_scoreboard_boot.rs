//! Coverage for `tickvault_app::feed_scoreboard_boot` — the two QuestDB
//! orchestrations (`run_feed_scoreboard`, `reconcile_process_death_episodes`,
//! plus `day_already_scored_complete`) and the pure helpers' rarely taken
//! branches.
//!
//! The orchestrations talk to QuestDB over HTTP only (`/exec` reads and DDL,
//! ILP-over-HTTP `/write` for rows, `/settings` for the ILP protocol probe),
//! so each test starts a tiny fake QuestDB on `127.0.0.1:0` in its own OS
//! thread and answers by SQL shape. Nothing leaves the machine:
//! `TV_ENVIRONMENT` is set to an invalid name, so the deploy-sha SSM read
//! fails closed before it builds an AWS client.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use tickvault_app::feed_scoreboard_boot::{
    ExistingDailyCoverage, FeedDayNumbers, JsonlCodeEvent, WsAuditEventLite,
    collect_correlation_evidence, day_already_scored_complete, fold_episode_readback_rows,
    fold_existing_coverage_keep_better, parse_existing_daily_coverage, parse_existing_daily_lag,
    parse_existing_episode_partiality, parse_prom_counter_sum, parse_ws_events,
    reconcile_process_death_episodes, run_feed_scoreboard, scan_errors_jsonl_for_correlation,
    synthesize_process_death_episodes,
};
use tickvault_common::config::QuestDbConfig;
use tickvault_common::feed_blame::{BlameClass, EPISODE_KIND_PROCESS_DEATH};
use tickvault_storage::feed_episode_audit_persistence::FeedEpisodeAuditRow;
use tickvault_storage::feed_scoreboard_persistence::CoverageSource;

// ---------------------------------------------------------------------------
// Process setup
// ---------------------------------------------------------------------------

fn setup_env() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        use tickvault_common::config::TradingConfig;
        use tickvault_common::trading_calendar::TradingCalendar;
        let cfg: TradingConfig = serde_json::from_value(serde_json::json!({
            "market_open_time": "09:15:00", "market_close_time": "15:40:00",
            "order_cutoff_time": "15:14:00", "data_collection_start": "09:00:00",
            "data_collection_end": "16:00:00", "timezone": "Asia/Kolkata",
            "max_orders_per_second": 10,
            "nse_holidays": [
                {"date": "2024-12-25", "name": "Christmas"},
                {"date": "2026-12-25", "name": "Christmas"}
            ],
            "muhurat_trading_dates": [
                {"date": "2026-11-08", "name": "Diwali", "session_start_ist": "14:05", "session_end_ist": "15:40"},
                {"date": "2026-11-22", "name": "Sunday evening", "session_start_ist": "18:00", "session_end_ist": "19:00"},
                {"date": "2026-11-11", "name": "Test evening", "session_start_ist": "18:00", "session_end_ist": "19:00"},
                {"date": "2026-11-15", "name": "Unpublished hours", "session_start_ist": "", "session_end_ist": ""}
            ]
        }))
        .unwrap();
        let calendar = TradingCalendar::from_config(&cfg).unwrap();
        assert!(
            tickvault_common::market_hours::set_market_calendar_for_session(std::sync::Arc::new(
                calendar
            ))
        );
        let existing = std::env::var("NO_PROXY").unwrap_or_default();
        let no_proxy = if existing.is_empty() {
            "127.0.0.1,localhost".to_string()
        } else {
            format!("127.0.0.1,localhost,{existing}")
        };
        // SAFETY: set once, before any HTTP client in this binary is built.
        unsafe {
            // Invalid characters: `resolve_environment` refuses it, so the
            // deploy-sha read returns None without touching AWS.
            std::env::set_var("TV_ENVIRONMENT", "not a valid env!");
            std::env::set_var("NO_PROXY", &no_proxy);
            std::env::set_var("no_proxy", &no_proxy);
        }
        // A socket-drop row waiting under the working directory leaves the day
        // open, so another test binary's spill files must not be seen here.
        let cwd = std::env::temp_dir().join(format!("tv-cov-scoreboard-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).expect("temp cwd");
        std::env::set_current_dir(&cwd).expect("enter temp cwd");
    });
}

// ---------------------------------------------------------------------------
// The fake QuestDB
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Seen {
    path: String,
    sql: Option<String>,
    body: String,
}

/// Canned answers, chosen by request shape.
#[derive(Clone)]
struct Responses {
    ws: (u16, String),
    boot: (u16, String),
    partiality: (u16, String),
    episode_day: (u16, String),
    daily: (u16, String),
    dhan_ticks: (u16, String),
    dhan_quotes: (u16, String),
    /// The applied position of `ticks` and `tick_quotes`.
    tick_tables_wal: (u16, String),
    /// Whether `feed_episode_audit` is applied.
    episodes_applied: (u16, String),
    /// Whether `ws_event_audit` is applied.
    ws_events_applied: (u16, String),
    /// Whether the archive receipts are applied.
    receipts_applied: (u16, String),
    /// Whether the day has an archive receipt, the receipts, and the
    /// partitions still on the box.
    archived: (u16, String),
    receipts: (u16, String),
    partitions: (u16, String),
    dhan_instruments: (u16, String),
    dhan_minutes: (u16, String),
    other_ticks: (u16, String),
    other_instruments: (u16, String),
    other_minutes: (u16, String),
    metrics: (u16, String),
    write_status: u16,
    default: (u16, String),
}

fn ok(body: &str) -> (u16, String) {
    (200, body.to_string())
}

fn status(code: u16) -> (u16, String) {
    (code, "{\"error\":\"nope\"}".to_string())
}

const EMPTY: &str = "{\"dataset\":[]}";

impl Responses {
    fn all(answer: (u16, String), write_status: u16) -> Self {
        Self {
            ws: answer.clone(),
            boot: answer.clone(),
            partiality: answer.clone(),
            episode_day: answer.clone(),
            daily: answer.clone(),
            dhan_ticks: answer.clone(),
            dhan_quotes: answer.clone(),
            tick_tables_wal: answer.clone(),
            episodes_applied: answer.clone(),
            ws_events_applied: answer.clone(),
            receipts_applied: answer.clone(),
            archived: answer.clone(),
            receipts: answer.clone(),
            partitions: answer.clone(),
            dhan_instruments: answer.clone(),
            dhan_minutes: answer.clone(),
            other_ticks: answer.clone(),
            other_instruments: answer.clone(),
            other_minutes: answer.clone(),
            metrics: answer.clone(),
            write_status,
            default: answer,
        }
    }

    fn pick(&self, path: &str, sql: Option<&str>) -> (u16, String) {
        if path.starts_with("/settings") {
            return (404, String::new());
        }
        if path.starts_with("/write") {
            return (self.write_status, String::new());
        }
        if path.starts_with("/metrics") {
            return self.metrics.clone();
        }
        let Some(sql) = sql else {
            return self.default.clone();
        };
        let dhan = sql.contains("feed = 'dhan'");
        if sql.contains("from wal_tables()") {
            if sql.contains("'feed_episode_audit'") {
                self.episodes_applied.clone()
            } else if sql.contains("'ws_event_audit'") {
                self.ws_events_applied.clone()
            } else if sql.contains("'partition_archive_audit'") {
                self.receipts_applied.clone()
            } else {
                self.tick_tables_wal.clone()
            }
        } else if sql.contains("from partition_archive_audit") {
            if sql.starts_with("select count()") {
                self.archived.clone()
            } else {
                self.receipts.clone()
            }
        } else if sql.contains("from table_partitions(") {
            self.partitions.clone()
        } else if sql.contains("from ws_event_audit") {
            self.ws.clone()
        } else if sql.contains("detector = 'boot_reconciled'") {
            self.boot.clone()
        } else if sql.contains("run_partial") && sql.contains("from feed_episode_audit") {
            self.partiality.clone()
        } else if sql.contains("from feed_episode_audit") {
            self.episode_day.clone()
        } else if sql.contains("from feed_scoreboard_daily") {
            self.daily.clone()
        } else if sql.starts_with("select count() from ticks") {
            if dhan {
                self.dhan_ticks.clone()
            } else {
                self.other_ticks.clone()
            }
        } else if sql.starts_with("select count() from tick_quotes") {
            if dhan {
                self.dhan_quotes.clone()
            } else {
                self.other_ticks.clone()
            }
        } else if sql.starts_with("select count() from (select distinct") {
            if dhan {
                self.dhan_instruments.clone()
            } else {
                self.other_instruments.clone()
            }
        } else if sql.contains("date_trunc('minute', ts) from ticks") {
            if dhan {
                self.dhan_minutes.clone()
            } else {
                self.other_minutes.clone()
            }
        } else {
            self.default.clone()
        }
    }
}

struct FakeQuestDb {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeQuestDb {
    fn start(responses: Responses) -> Self {
        Self::start_with_hook(responses, None)
    }

    /// `on_write` fires (from the server thread) on every `/write` request.
    fn start_with_hook(responses: Responses, on_write: Option<Arc<tokio::sync::Notify>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake QuestDB");
        let port = listener.local_addr().expect("addr").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen);
        let responses = Arc::new(responses);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let r = Arc::clone(&responses);
                let s = Arc::clone(&seen_srv);
                let hook = on_write.clone();
                std::thread::spawn(move || serve_one(stream, &r, &s, hook.as_deref()));
            }
        });
        Self { port, seen }
    }

    fn questdb(&self) -> QuestDbConfig {
        QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: self.port,
            pg_port: 1,
            ilp_port: 1,
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("seen").clone()
    }

    fn writes(&self) -> Vec<String> {
        self.seen()
            .into_iter()
            .filter(|s| s.path.starts_with("/write"))
            .map(|s| s.body)
            .collect()
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_chunked(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(eol) = find(raw, b"\r\n") {
        let size_line = std::str::from_utf8(&raw[..eol]).unwrap_or("0");
        let size = usize::from_str_radix(size_line.split(';').next().unwrap_or("0").trim(), 16)
            .unwrap_or(0);
        raw = &raw[eol + 2..];
        if size == 0 || raw.len() < size {
            break;
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[(size + 2).min(raw.len())..];
    }
    out
}

fn serve_one(
    mut stream: TcpStream,
    responses: &Responses,
    seen: &Mutex<Vec<Seen>>,
    on_write: Option<&tokio::sync::Notify>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 16 * 1024];
    let head_end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut rest = buf[head_end + 4..].to_vec();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let target = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_string();
    let mut content_length = 0_usize;
    let mut chunked = false;
    let mut expect_continue = false;
    for line in lines {
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0);
        } else if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
            chunked = true;
        } else if lower.starts_with("expect:") && lower.contains("100-continue") {
            expect_continue = true;
        }
    }
    if expect_continue {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    let body = if chunked {
        while find(&rest, b"0\r\n\r\n").is_none() {
            match stream.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => rest.extend_from_slice(&tmp[..n]),
            }
        }
        decode_chunked(&rest)
    } else {
        while rest.len() < content_length {
            match stream.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => rest.extend_from_slice(&tmp[..n]),
            }
        }
        rest
    };
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };
    let sql = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("query="))
        .map(percent_decode);
    let (code, payload) = responses.pick(&path, sql.as_deref());
    seen.lock().expect("seen").push(Seen {
        path: path.clone(),
        sql,
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    if path.starts_with("/write")
        && let Some(n) = on_write
    {
        n.notify_one();
    }
    let reason = match code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    };
    let response = if code == 204 {
        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string()
    } else {
        format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        )
    };
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// A port that never answers: the listener stays bound for the life of the
/// test process (so a parallel test can never be handed the same port) and
/// closes every accepted connection before reading a byte. The production
/// reads see a transport error, the same branch a refused connection takes
/// (`send()` returns `Err`, which every caller here maps to "unreadable").
fn dead_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in l.incoming() {
            drop(stream);
        }
    });
    port
}

/// A shared byte buffer a test tracing subscriber writes into.
#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl LogBuf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("log buffer")).into_owned()
    }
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

/// Captures this thread's log lines (the `#[tokio::test]` runtime is
/// current-thread, so every task the test drives logs here).
fn capture_logs() -> (LogBuf, tracing::subscriber::DefaultGuard) {
    keep_callsite_interest_shared();
    let buf = LogBuf::default();
    let writer = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (buf, guard)
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// A fixed IST day number (2024-10-04): far outside the errors.jsonl
/// evidence horizon, so every run's evidence is partial.
const DAY: u64 = 20_000;

fn ts_micros(secs_of_day: i64) -> i64 {
    (i64::try_from(DAY).expect("day") * 86_400 + secs_of_day) * 1_000_000
}

fn ts_nanos(secs_of_day: i64) -> i64 {
    ts_micros(secs_of_day) * 1_000
}

fn hms(h: i64, m: i64) -> i64 {
    h * 3_600 + m * 60
}

#[allow(clippy::too_many_arguments)]
fn ws_row(
    secs: i64,
    feed: &str,
    ws_type: &str,
    conn: i64,
    kind: &str,
    source: &str,
    code: i64,
    market_hours: bool,
) -> serde_json::Value {
    serde_json::json!([
        ts_micros(secs),
        feed,
        ws_type,
        conn,
        kind,
        source,
        code,
        0,
        market_hours
    ])
}

fn dataset(rows: Vec<serde_json::Value>) -> String {
    serde_json::json!({ "dataset": rows }).to_string()
}

fn boot_row(secs: i64, conn: i64) -> FeedEpisodeAuditRow {
    FeedEpisodeAuditRow {
        ts_ist_nanos: ts_nanos(secs),
        trading_date_ist_nanos: ts_nanos(0),
        feed: "dhan".to_string(),
        ws_type: "main_feed".to_string(),
        connection_index: conn,
        episode_kind: EPISODE_KIND_PROCESS_DEATH,
        blame: BlameClass::Ours,
        blame_reason: "process_restart",
        source: "boot_reconciled".to_string(),
        dhan_code: -1,
        detector: "boot_reconciled",
        down_secs: 0,
        market_hours: true,
        evidence: "test".to_string(),
        run_partial: false,
    }
}

/// The rich, fully answering day: disconnects (one shadowed by an
/// evidence-backed existing row), an off-hours drop, a reconnect, an
/// order-update drop, malformed rows, a boot-reconciled restart, ticks and
/// minutes for Dhan, a silent second feed, and an existing daily row that is
/// `degraded` with a measured lag and registry coverage.
fn rich_responses(dropped_metric: u64) -> Responses {
    let disc_secs = hms(10, 0);
    let ws = dataset(vec![
        ws_row(
            hms(8, 34),
            "dhan",
            "main_feed",
            0,
            "connected",
            "boot",
            -1,
            false,
        ),
        ws_row(
            disc_secs,
            "dhan",
            "main_feed",
            0,
            "disconnected",
            "x",
            805,
            true,
        ),
        ws_row(
            hms(10, 1),
            "dhan",
            "main_feed",
            0,
            "reconnected",
            "x",
            -1,
            true,
        ),
        ws_row(
            hms(11, 0),
            "dhan",
            "main_feed",
            1,
            "disconnected",
            "y",
            807,
            true,
        ),
        // Earlier Dhan writers labelled the subscribe acknowledgement "connected"
        // even when it closed a measured gap on that slot (Nov 27 live audit).
        serde_json::json!([
            ts_micros(hms(11, 0)) + 1_359_101,
            "dhan",
            "main_feed",
            1,
            "connected",
            "main_feed",
            -1,
            1,
            true,
            0
        ]),
        ws_row(
            hms(16, 0),
            "dhan",
            "main_feed",
            0,
            "disconnected_off_hours",
            "z",
            -1,
            false,
        ),
        ws_row(
            hms(12, 0),
            "dhan",
            "order_update",
            0,
            "disconnected",
            "o",
            -1,
            true,
        ),
        serde_json::json!(["not-a-ts", "dhan"]),
        serde_json::json!([
            "not-a-ts",
            "dhan",
            "main_feed",
            0,
            "connected",
            "",
            0,
            0,
            false
        ]),
    ]);
    let partiality = dataset(vec![
        serde_json::json!([
            "dhan",
            "main_feed",
            0,
            "disconnect",
            ts_micros(disc_secs),
            false,
            "ours",
            true
        ]),
        serde_json::json!([
            "dhan",
            "main_feed",
            "bad-conn",
            "disconnect",
            1,
            false,
            "x",
            true
        ]),
    ]);
    let boot = dataset(vec![
        // The same key as the in-memory boot row below: deduped.
        serde_json::json!([
            "dhan",
            "process_death",
            "ours",
            true,
            "main_feed",
            2,
            ts_micros(hms(13, 0))
        ]),
        // An earlier boot's restart, read back and folded.
        serde_json::json!([
            "dhan",
            "process_death",
            "ours",
            true,
            "main_feed",
            3,
            ts_micros(hms(12, 30))
        ]),
        serde_json::json!(["short"]),
    ]);
    let daily = dataset(vec![
        serde_json::json!([
            "dhan",
            "degraded",
            10,
            20,
            30,
            100,
            -1,
            -1,
            5,
            1,
            300,
            "in_memory"
        ]),
        serde_json::json!([
            "truedata",
            "feed_off",
            -1,
            -1,
            -1,
            -1,
            -1,
            -1,
            -1,
            -1,
            -1,
            "sql_backfill"
        ]),
        serde_json::json!([5]),
    ]);
    let minutes = dataset(vec![
        serde_json::json!(["2024-10-04T09:15:00.000000Z"]),
        serde_json::json!(["2024-10-04T09:16:00.000000Z"]),
        serde_json::json!(["2024-10-04T15:29:00.000000Z"]),
    ]);
    Responses {
        ws: ok(&ws),
        boot: ok(&boot),
        partiality: ok(&partiality),
        episode_day: ok(EMPTY),
        daily: ok(&daily),
        dhan_ticks: ok("{\"dataset\":[[1234]]}"),
        dhan_quotes: ok("{\"dataset\":[[0]]}"),
        tick_tables_wal: ok(&tick_tables_wal(7)),
        episodes_applied: ok("{\"dataset\":[[1]]}"),
        ws_events_applied: ok("{\"dataset\":[[1]]}"),
        receipts_applied: ok("{\"dataset\":[[1]]}"),
        archived: ok("{\"dataset\":[[0]]}"),
        receipts: ok(EMPTY),
        partitions: ok(EMPTY),
        dhan_instruments: ok("{\"dataset\":[[50]]}"),
        dhan_minutes: ok(&minutes),
        other_ticks: ok("{\"dataset\":[[0]]}"),
        other_instruments: ok("{\"dataset\":[[0]]}"),
        other_minutes: ok(EMPTY),
        metrics: ok(&format!(
            "# TYPE tv_ws_event_audit_dropped_total counter\n\
             tv_ws_event_audit_dropped_total{{reason=\"subscription_change\"}} {dropped_metric}\n\
             tv_ws_event_audit_dropped_total{{reason=\"live_feed_lifecycle\"}} 0\n\
             tv_ws_event_audit_dropped_total{{reason=\"live_feed_forward\"}} 0\n\
             tv_ws_event_audit_dropped_total{{reason=\"full\"}} 0\n\
             tv_ws_event_audit_dropped_total{{reason=\"closed\"}} 0\n\
             tv_ws_event_audit_write_errors_total{{stage=\"append\"}} 0\n\
             tv_ws_event_audit_write_errors_total{{stage=\"flush\"}} 0\n"
        )),
        write_status: 204,
        default: ok(EMPTY),
    }
}

/// `wal_tables()` for the two tick tables: `ticks` applied through 7 of
/// `ticks_sequencer` transactions, `tick_quotes` fully applied.
fn tick_tables_wal(ticks_sequencer: i64) -> String {
    serde_json::json!({
        "columns": [
            {"name": "name", "type": "STRING"},
            {"name": "suspended", "type": "BOOLEAN"},
            {"name": "writerTxn", "type": "LONG"},
            {"name": "sequencerTxn", "type": "LONG"}
        ],
        "dataset": [
            ["ticks", false, 7, ticks_sequencer],
            ["tick_quotes", false, 9, 9]
        ],
        "count": 2
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// run_feed_scoreboard
// ---------------------------------------------------------------------------

/// The day's figure was `ticks` alone, about half of what was stored since
/// repeat quotes got their own table (2026-12-24).
#[tokio::test]
async fn test_regression_scoreboard_counts_both_tick_tables() {
    setup_env();
    let mut r = rich_responses(0);
    r.dhan_quotes = ok("{\"dataset\":[[66]]}");
    let server = FakeQuestDb::start(r);
    let summary = run_feed_scoreboard(
        &server.questdb(),
        server.port,
        DAY,
        "2024-10-04".to_string(),
        false,
        false,
        false,
        0,
        &[],
        None,
    )
    .await
    .expect("measured");
    assert_eq!(summary.dhan.ticks, 1234 + 66);
    assert!(
        server
            .seen()
            .iter()
            .filter_map(|s| s.sql.as_deref())
            .any(|sql| sql.contains("from ticks")
                && sql.contains("union")
                && sql.contains("from tick_quotes")),
        "the distinct instruments cover both tables"
    );
}

/// 2026-12-24: hours of `tick_quotes` copied to the cold bucket and dropped
/// here are in the day's count, a stored larger count is never lowered, and
/// receipts that cannot be read leave the day partial.
#[tokio::test]
async fn test_regression_scoreboard_counts_rows_dropped_after_archive() {
    setup_env();
    let mut moved = rich_responses(0);
    moved.daily = ok(EMPTY);
    moved.archived = ok("{\"dataset\":[[1]]}");
    moved.receipts = ok(&dataset(vec![
        serde_json::json!(["tick_quotes", "2024-10-04T09", "verified", 700]),
        serde_json::json!(["tick_quotes", "2024-10-04T09", "dropped", 700]),
        serde_json::json!(["tick_quotes", "2024-10-04T10", "verified", 50]),
    ]));
    moved.partitions = ok(&dataset(vec![serde_json::json!(["2024-10-04T10"])]));
    let mut unread = moved.clone();
    unread.receipts_applied = ok("{\"dataset\":[[0]]}");
    let mut stored = unread.clone();
    stored.daily = ok(&dataset(vec![serde_json::json!([
        "dhan",
        "partial",
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        "sql_backfill",
        9_000
    ])]));
    for (responses, ticks, partial) in [
        (moved, 1234 + 700, false),
        (unread, 1234, true),
        (stored, 9_000, true),
    ] {
        let server = FakeQuestDb::start(responses);
        let summary = run_feed_scoreboard(
            &server.questdb(),
            server.port,
            DAY,
            "2024-10-04".to_string(),
            false,
            false,
            false,
            0,
            &[],
            None,
        )
        .await
        .expect("measured");
        assert_eq!(summary.dhan.ticks, ticks);
        assert_eq!(summary.partial_coverage, partial, "{ticks}");
    }
}

/// 2026-12-24: a socket-drop row QuestDB has not applied yet is missing from a
/// valid answer, so neither daily table may call the day measured.
#[tokio::test]
async fn test_regression_scoreboard_never_completes_over_a_lagging_event_table() {
    setup_env();
    let mut r = rich_responses(0);
    r.daily = ok(EMPTY);
    r.ws_events_applied = ok("{\"dataset\":[[0]]}");
    let server = FakeQuestDb::start(r);
    let questdb = server.questdb();
    let run = run_feed_scoreboard(
        &questdb,
        server.port,
        DAY,
        "2024-10-04".to_string(),
        false,
        false,
        true,
        0,
        &[],
        Some((true, false)),
    );
    // Before 16:20 IST the attempt is retried after five minutes; after it,
    // the row is written as partial. The five looks take about eight seconds.
    tokio::select! {
        summary = run => assert!(summary.expect("measured").partial_coverage),
        () = tokio::time::sleep(Duration::from_secs(12)) => {}
    }
    let writes = server.writes().join("\n");
    assert!(!writes.contains("outcome=complete"), "{writes}");
    assert!(!writes.contains("episodes_complete=t"), "{writes}");
}

/// Today's counts read from a lagging table were written as a complete day,
/// which the evening restart then never corrected (2026-12-24). Depending on
/// the wall clock this attempt is either retried (nothing written yet) or the
/// last one before 16:20 IST (written as partial); never complete.
#[tokio::test]
async fn test_regression_scoreboard_never_completes_over_a_lagging_tick_table() {
    setup_env();
    let mut r = rich_responses(0);
    r.daily = ok(EMPTY);
    r.tick_tables_wal = ok(&tick_tables_wal(8));
    let server = FakeQuestDb::start(r);
    let questdb = server.questdb();
    let run = run_feed_scoreboard(
        &questdb,
        server.port,
        DAY,
        "2024-10-04".to_string(),
        false,
        false,
        true,
        0,
        &[],
        Some((true, false)),
    );
    let retried = async {
        // A retry leaves no daily row behind and sleeps five minutes.
        while !server.seen().iter().any(|s| {
            s.sql
                .as_deref()
                .is_some_and(|q| q.contains("'tick_quotes'"))
        }) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    };
    tokio::select! {
        summary = run => {
            assert!(summary.expect("measured").partial_coverage);
        }
        () = retried => {}
    }
    let writes = server.writes().join("\n");
    assert!(!writes.contains("outcome=complete"), "{writes}");
}

#[tokio::test]
async fn test_feed_scoreboard_run_rich_day_keeps_degraded_lag_coverage_and_feed_off() {
    setup_env();
    let server = FakeQuestDb::start(rich_responses(0));
    let boot_rows = vec![boot_row(hms(13, 0), 2), {
        // A row for another day: filtered out of this day's fold.
        let mut r = boot_row(hms(13, 0), 4);
        r.ts_ist_nanos += 86_400 * 1_000_000_000;
        r
    }];
    let summary = run_feed_scoreboard(
        &server.questdb(),
        server.port,
        DAY,
        "2024-10-04".to_string(),
        true,
        true,
        true,
        1,
        &boot_rows,
        Some((true, true)),
    )
    .await
    .expect("a day with answers is measured");

    let d = summary.dhan;
    assert_eq!(summary.trading_date_ist, "2024-10-04");
    assert_eq!(d.ticks, 1234);
    assert_eq!(d.instruments, 50);
    assert_eq!(d.streaming_minutes, 3);
    assert_eq!(summary.session_minutes, 375);
    assert_eq!(
        d.reconnects, 2,
        "explicit and historical market-data reconnects"
    );
    // 10:00 (kept existing verdict) + 11:00 on main_feed; the order-update
    // drop is not a headline disconnect.
    assert_eq!(d.disconnects_market, 2);
    assert_eq!(d.disconnects_off_hours, 1);
    // This boot's row (in memory) + an earlier boot's read-back row; the
    // duplicate read-back of this boot's row is not double-counted.
    assert_eq!(d.restarts, 2);
    // Lag: this process measured nothing, so the existing row's
    // distribution is kept.
    assert_eq!(
        (d.lag_p50_ms, d.lag_p99_ms, d.lag_max_ms, d.lag_samples),
        (10, 20, 30, 100)
    );
    // Coverage: the existing registry-derived columns outrank SQL.
    assert_eq!(d.mapped_instruments, 5);
    assert_eq!(d.unmapped_instruments, 1);
    assert_eq!(d.covered_instrument_minutes, 300);
    assert_eq!(d.coverage_source, CoverageSource::InMemory);
    // The existing 'degraded' verdict is never erased by a rerun.
    assert!(summary.degraded);
    assert!(summary.early_run);
    assert!(summary.restart_partial);
    assert!(!summary.partial_coverage, "every source answered");
    assert!(!summary.dhan_feed_off);

    let writes = server.writes().join("\n");
    assert!(writes.contains("feed_scoreboard_daily"), "{writes}");
    assert!(writes.contains("outcome=degraded"), "{writes}");
    // The second feed measured no ticks and was already 'feed_off'.
    assert!(writes.contains("outcome=feed_off"), "{writes}");
    assert!(writes.contains("feed_episode_audit"), "{writes}");
    // The suppressed 10:00 row is not rewritten; the 11:00 one is.
    assert!(writes.contains("dhan_code=807i"), "{writes}");
    assert!(!writes.contains("dhan_code=805i"), "{writes}");
}

#[test]
fn test_scoreboard_trigger_for_date_uses_the_final_dated_session() {
    use tickvault_app::feed_scoreboard_boot::{
        ScoreboardStart, decide_scoreboard_start, scoreboard_trigger_for_date,
    };
    setup_env();
    let regular = 15 * 3600 + 50 * 60;
    let at = |date: &str| {
        scoreboard_trigger_for_date(
            chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
            regular,
        )
    };
    assert_eq!(at("2026-11-26"), Some(regular));
    assert_eq!(at("2026-11-08"), Some(15 * 3600 + 45 * 60)); // Official Sunday session (14:05-15:40 + 5m)
    let evening = at("2026-11-11").unwrap();
    assert_eq!(evening, 19 * 3600 + 5 * 60);
    assert_eq!(
        decide_scoreboard_start(regular, true, false, evening),
        ScoreboardStart::SleepThenRun(u64::from(evening - regular))
    );
    assert_eq!(at("2026-11-15"), None); // session announced, hours missing
    assert_eq!(at("2026-12-25"), None); // published regular holiday
    assert_eq!(at("2027-01-05"), None); // calendar expired
}

/// Regression (2026-12-24): a session day with no configured yearly list or
/// session hours was skipped with the same quiet line as a closed day.
#[test]
fn test_regression_log_scoreboard_skip_tells_an_unconfigured_session_day_from_a_closed_one() {
    setup_env();
    let skipped = |date: &str| {
        tickvault_app::feed_scoreboard_boot::log_scoreboard_skip(
            chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
        )
    };
    assert!(skipped("2027-01-05"), "a Tuesday, no 2027 list here");
    assert!(skipped("2026-11-15"), "session announced, hours missing");
    assert!(!skipped("2026-12-25"), "published holiday");
    assert!(!skipped("2027-01-03"), "a Sunday");
}

#[tokio::test]
async fn test_special_evening_reconnect_does_not_hide_a_measured_zero() {
    setup_env();
    let (day, label) =
        tickvault_app::feed_scoreboard_boot::parse_scoreboard_date_override("2026-11-22").unwrap();
    let epoch = i64::try_from(day).unwrap() * 86_400;
    let mut r = rich_responses(0);
    r.daily = ok(EMPTY);
    r.ws = ok(&dataset(vec![
        serde_json::json!([
            (epoch + hms(8, 30)) * 1_000_000,
            "dhan",
            "main_feed",
            0,
            "sleep_entered",
            "feed_disabled",
            -1,
            0,
            false
        ]),
        serde_json::json!([
            (epoch + hms(18, 1)) * 1_000_000,
            "dhan",
            "main_feed",
            0,
            "connected",
            "broker",
            -1,
            0,
            true
        ]),
    ]));
    r.dhan_ticks = ok(r#"{"dataset":[[0]]}"#);
    r.dhan_minutes = ok(EMPTY);
    let server = FakeQuestDb::start(r);
    let summary = run_feed_scoreboard(
        &server.questdb(),
        server.port,
        day,
        label,
        false,
        false,
        false,
        0,
        &[],
        None,
    )
    .await
    .unwrap();
    assert!(!summary.dhan_feed_off);
    assert_eq!(summary.dhan.streaming_minutes, 0);
    assert_eq!(summary.session_minutes, 60);
}

#[tokio::test]
async fn test_scoreboard_full_auction_day_persists_the_same_measured_window() {
    setup_env();
    let (day, label) =
        tickvault_app::feed_scoreboard_boot::parse_scoreboard_date_override("2026-11-26").unwrap();
    let mut r = rich_responses(0);
    let minutes = (9 * 60 + 15..15 * 60 + 40)
        .map(|minute| {
            serde_json::json!([format!(
                "2026-11-26T{:02}:{:02}:00.000000Z",
                minute / 60,
                minute % 60
            )])
        })
        .collect();
    r.dhan_minutes = ok(&dataset(minutes));
    r.daily = ok(EMPTY);
    let server = FakeQuestDb::start(r);
    let summary = run_feed_scoreboard(
        &server.questdb(),
        server.port,
        day,
        label,
        false,
        false,
        false,
        0,
        &[],
        None,
    )
    .await
    .unwrap();
    assert_eq!(summary.dhan.streaming_minutes, 385);
    assert_eq!(summary.session_minutes, 385);
    assert_eq!(summary.dhan.covered_instrument_minutes, -1);
    assert_eq!(summary.dhan.unique_win_minutes, -1);
    let writes = server.writes();
    let dhan = writes
        .iter()
        .flat_map(|write| write.lines())
        .find(|line| line.starts_with("feed_scoreboard_daily,") && line.contains("feed=dhan"))
        .unwrap();
    assert!(dhan.contains("streaming_minutes=385i"), "{dhan}");
    assert!(dhan.contains("session_minutes=385i"), "{dhan}");
    let uptime = dhan
        .split_once("uptime_pct=")
        .unwrap()
        .1
        .split([',', ' '])
        .next()
        .unwrap()
        .parse::<f64>()
        .unwrap();
    assert_eq!(uptime, 100.0);
    assert!(dhan.contains("coverage_source=sql_backfill"), "{dhan}");
}

#[tokio::test]
async fn test_covered_calendar_session_day_missing_circular_keeps_sql_coverage_unknown() {
    setup_env();
    // The fake calendar has 2024 and 2026 circulars only. 1 July
    // 2025 is a weekday in the gap.
    let (day, label) =
        tickvault_app::feed_scoreboard_boot::parse_scoreboard_date_override("2025-07-01").unwrap();
    let server = FakeQuestDb::start(rich_responses(0));
    let summary = run_feed_scoreboard(
        &server.questdb(),
        server.port,
        day,
        label,
        false,
        false,
        false,
        0,
        &[],
        None,
    )
    .await
    .unwrap();
    assert!(summary.partial_coverage);
    assert_eq!(summary.session_minutes, -1);
    assert_eq!(summary.dhan.streaming_minutes, -1);
}

#[tokio::test]
async fn test_feed_scoreboard_run_audit_drops_mark_day_degraded_and_backfill_infers_feed_off() {
    setup_env();
    let mut r = rich_responses(3);
    r.daily = ok(EMPTY);
    let server = FakeQuestDb::start(r);
    let summary = run_feed_scoreboard(
        &server.questdb(),
        server.port,
        DAY,
        "2024-10-04".to_string(),
        false,
        false,
        true,
        0,
        &[],
        None,
    )
    .await
    .expect("measured");
    assert!(summary.degraded, "3 dropped audit rows degrade the day");
    assert!(!summary.early_run);
    // No existing row to keep: the lag stays unmeasured.
    assert_eq!(summary.dhan.lag_samples, -1);
    assert_eq!(summary.dhan.coverage_source, CoverageSource::SqlBackfill);
    let writes = server.writes().join("\n");
    assert!(writes.contains("outcome=degraded"), "{writes}");
    // With no runtime flags the silent second feed is inferred off.
    assert!(writes.contains("outcome=feed_off"), "{writes}");
}

#[tokio::test]
async fn test_feed_scoreboard_run_every_source_down_returns_err() {
    setup_env();
    let server = FakeQuestDb::start(Responses::all(status(500), 400));
    let err = run_feed_scoreboard(
        &server.questdb(),
        server.port,
        DAY,
        "2024-10-04".to_string(),
        false,
        false,
        false,
        0,
        &[],
        Some((true, false)),
    )
    .await
    .expect_err("nothing measured");
    assert!(err.contains("every data source was unreachable"), "{err}");
    // The daily rows were still attempted (and refused), and the Dhan row
    // carries the honest verdict: partial (no source answered, so coverage
    // is incomplete; a past day is never same-day, so not degraded), with
    // the -1 "unmeasured" sentinel, never a complete day of zeros.
    let writes = server.writes().join("\n");
    let dhan_row = writes
        .lines()
        .find(|l| l.contains("feed=dhan"))
        .unwrap_or_else(|| panic!("a Dhan daily row was written: {writes}"));
    assert!(dhan_row.contains("outcome=partial"), "{dhan_row}");
    assert!(dhan_row.contains("partial_coverage=t"), "{dhan_row}");
    assert!(dhan_row.contains("ticks_captured=-1i"), "{dhan_row}");
    assert!(!writes.contains("outcome=complete"), "{writes}");
}

#[tokio::test]
async fn test_feed_scoreboard_run_garbage_bodies_returns_err() {
    setup_env();
    let server = FakeQuestDb::start(Responses::all(ok("not json at all"), 204));
    let err = run_feed_scoreboard(
        &server.questdb(),
        server.port,
        DAY,
        "2024-10-04".to_string(),
        false,
        false,
        false,
        0,
        &[],
        None,
    )
    .await
    .expect_err("nothing parsable");
    assert!(err.contains("nothing measured"), "{err}");
    let asked: HashSet<String> = server
        .seen()
        .into_iter()
        .filter_map(|s| s.sql)
        .filter(|s| s.contains("from feed_episode_audit"))
        .collect();
    assert!(
        asked.iter().any(|s| s.contains("run_partial")),
        "partial evidence reads the existing rows first: {asked:?}"
    );
}

#[tokio::test]
async fn test_feed_scoreboard_run_ws_read_failed_falls_back_to_episode_readback() {
    setup_env();
    let mut r = Responses::all(ok(EMPTY), 204);
    r.ws = status(500);
    r.partiality = status(500);
    r.daily = status(500);
    r.episode_day = ok(&dataset(vec![
        serde_json::json!([
            "dhan",
            "disconnect",
            "broker",
            true,
            "main_feed",
            0,
            ts_micros(hms(10, 0))
        ]),
        serde_json::json!([
            "dhan",
            "disconnect",
            "broker",
            true,
            "order_update",
            0,
            ts_micros(hms(10, 0))
        ]),
    ]));
    r.dhan_ticks = ok("{\"dataset\":[[10]]}");
    r.dhan_quotes = ok("{\"dataset\":[[0]]}");
    r.dhan_instruments = ok("{\"dataset\":[[2]]}");
    let server = FakeQuestDb::start(r);
    let summary = run_feed_scoreboard(
        &server.questdb(),
        server.port,
        DAY,
        "2024-10-04".to_string(),
        false,
        false,
        false,
        0,
        &[],
        Some((true, true)),
    )
    .await
    .expect("the fallback read-back answered");
    assert!(summary.partial_coverage, "the ws read failed");
    assert_eq!(summary.dhan.ticks, 10);
    assert_eq!(summary.dhan.disconnects_market, 1, "order-update excluded");
    assert_eq!(
        summary.dhan.reconnects, -1,
        "reconnects are unmeasured when the ws read failed"
    );
    assert_eq!(summary.dhan.streaming_minutes, 0);
}

#[tokio::test]
async fn test_feed_scoreboard_run_unreadable_readbacks_mark_partial() {
    setup_env();
    let mut r = rich_responses(0);
    r.boot = ok("garbage");
    r.partiality = ok("garbage");
    r.daily = ok("garbage");
    r.dhan_minutes = status(500);
    r.write_status = 400;
    let server = FakeQuestDb::start(r);
    let summary = run_feed_scoreboard(
        &server.questdb(),
        server.port,
        DAY,
        "2024-10-04".to_string(),
        false,
        false,
        false,
        0,
        &[],
        Some((true, false)),
    )
    .await
    .expect("ticks and ws events answered");
    assert!(summary.partial_coverage);
    assert!(!summary.degraded, "no existing degraded row was readable");
    // Without the keep-better read the 10:00 row is classified afresh.
    assert_eq!(summary.dhan.disconnects_market, 2);
    assert_eq!(summary.dhan.streaming_minutes, -1);

    // Boot read-back answers 500: same partial outcome.
    let mut r = rich_responses(0);
    r.boot = status(500);
    let server = FakeQuestDb::start(r);
    let summary = run_feed_scoreboard(
        &server.questdb(),
        server.port,
        DAY,
        "2024-10-04".to_string(),
        false,
        false,
        false,
        0,
        &[],
        Some((true, false)),
    )
    .await
    .expect("measured");
    assert!(summary.partial_coverage);
    assert_eq!(summary.dhan.restarts, 0, "no boot rows were readable");
}

// ---------------------------------------------------------------------------
// day_already_scored_complete
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_feed_scoreboard_day_already_scored_complete_all_shapes() {
    setup_env();
    let complete = FakeQuestDb::start(Responses::all(
        ok(&dataset(vec![
            serde_json::json!(["dhan", "complete"]),
            serde_json::json!(["truedata", "feed_off"]),
        ])),
        204,
    ));
    assert!(day_already_scored_complete(&complete.questdb(), DAY).await);

    let partial = FakeQuestDb::start(Responses::all(
        ok(&dataset(vec![
            serde_json::json!(["dhan", "partial"]),
            serde_json::json!(["truedata", "feed_off"]),
        ])),
        204,
    ));
    assert!(!day_already_scored_complete(&partial.questdb(), DAY).await);

    let garbage = FakeQuestDb::start(Responses::all(ok("nope"), 204));
    assert!(!day_already_scored_complete(&garbage.questdb(), DAY).await);

    let down = FakeQuestDb::start(Responses::all(status(500), 204));
    assert!(!day_already_scored_complete(&down.questdb(), DAY).await);

    let dead = QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port: dead_port(),
        pg_port: 1,
        ilp_port: 1,
    };
    assert!(!day_already_scored_complete(&dead, DAY).await);
}

// ---------------------------------------------------------------------------
// reconcile_process_death_episodes
// ---------------------------------------------------------------------------

fn reconcile_ws(connect_secs: i64) -> String {
    dataset(vec![
        ws_row(
            hms(8, 34),
            "dhan",
            "main_feed",
            0,
            "connected",
            "boot",
            -1,
            false,
        ),
        ws_row(
            connect_secs,
            "dhan",
            "main_feed",
            0,
            "connected",
            "boot",
            -1,
            false,
        ),
    ])
}

#[tokio::test]
async fn test_feed_scoreboard_reconcile_in_market_death_is_synthesized_and_flushed() {
    setup_env();
    let mut r = Responses::all(ok(EMPTY), 204);
    r.ws = ok(&reconcile_ws(hms(11, 5)));
    let server = FakeQuestDb::start(r);
    let rows =
        reconcile_process_death_episodes(&server.questdb(), DAY, ts_nanos(0), ts_nanos(hms(11, 0)))
            .await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.ts_ist_nanos, ts_nanos(hms(11, 5)));
    assert_eq!(row.trading_date_ist_nanos, ts_nanos(0));
    assert_eq!(row.feed, "dhan");
    assert_eq!(row.episode_kind, EPISODE_KIND_PROCESS_DEATH);
    assert_eq!(row.blame, BlameClass::Ours);
    assert_eq!(row.blame_reason, "process_restart");
    assert_eq!(row.detector, "boot_reconciled");
    assert_eq!(row.down_secs, 0);
    assert!(row.market_hours);
    assert!(!row.run_partial);
    assert!(row.evidence.contains("upper bound"), "{}", row.evidence);
    assert!(!row.evidence.contains("post-close"));
    let writes = server.writes();
    assert_eq!(writes.len(), 1);
    assert!(writes[0].contains("feed_episode_audit"), "{}", writes[0]);
}

/// 2026-12-24: a later boot finds an earlier boot's crash again. It is still
/// counted, but the row that boot stored with its own evidence is kept; one
/// that never reached the table is written now.
#[tokio::test]
async fn test_regression_reconcile_never_rewrites_a_death_an_earlier_boot_stored() {
    setup_env();
    let row = |secs: i64, kind: &str| ws_row(secs, "dhan", "main_feed", 0, kind, "boot", -1, false);
    let stored = dataset(vec![serde_json::json!([
        "dhan",
        "process_death",
        "ours",
        true,
        "main_feed",
        0,
        ts_micros(hms(11, 5))
    ])]);
    for (boot_rows, lines) in [(stored, 1), (EMPTY.to_string(), 2)] {
        let mut r = Responses::all(ok(EMPTY), 204);
        r.boot = ok(&boot_rows);
        r.ws = ok(&dataset(vec![
            row(hms(8, 34), "connected"),
            row(hms(11, 4), "dial_started"),
            row(hms(11, 5), "connected"),
            row(hms(13, 1), "dial_started"),
            row(hms(13, 2), "connected"),
        ]));
        let server = FakeQuestDb::start(r);
        let found = reconcile_process_death_episodes(
            &server.questdb(),
            DAY,
            ts_nanos(0),
            ts_nanos(hms(13, 0)),
        )
        .await;
        let at: Vec<i64> = found.iter().map(|r| r.ts_ist_nanos).collect();
        assert_eq!(at, [ts_nanos(hms(11, 5)), ts_nanos(hms(13, 2))]);
        let writes = server.writes().join("\n");
        assert_eq!(
            writes.matches("episode_kind=process_death").count(),
            lines,
            "{writes}"
        );
    }
}

#[tokio::test]
async fn test_feed_scoreboard_reconcile_post_close_with_hole_before_close_is_real_death() {
    setup_env();
    let mut r = Responses::all(ok(EMPTY), 204);
    r.ws = ok(&reconcile_ws(hms(23, 35)));
    r.dhan_minutes = ok(&dataset(vec![serde_json::json!([
        "2024-10-04T14:00:00.000000Z"
    ])]));
    let server = FakeQuestDb::start(r);
    let rows = reconcile_process_death_episodes(
        &server.questdb(),
        DAY,
        ts_nanos(0),
        ts_nanos(hms(23, 32)),
    )
    .await;
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].market_hours,
        "a 14:00 last minute is a hole before the close"
    );
    assert_eq!(rows[0].blame_reason, "process_restart");
    assert!(!rows[0].evidence.contains("post-close"));
}

#[tokio::test]
async fn test_feed_scoreboard_reconcile_post_close_minutes_unreadable_keeps_carve_out() {
    setup_env();
    for minutes in [status(500), ok("garbage")] {
        let mut r = Responses::all(ok(EMPTY), 204);
        r.ws = ok(&reconcile_ws(hms(23, 35)));
        r.dhan_minutes = minutes;
        let server = FakeQuestDb::start(r);
        let rows = reconcile_process_death_episodes(
            &server.questdb(),
            DAY,
            ts_nanos(0),
            ts_nanos(hms(23, 32)),
        )
        .await;
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].market_hours);
        assert_eq!(rows[0].blame_reason, "post_close_restart");
        assert!(
            rows[0].evidence.contains("post-close"),
            "{}",
            rows[0].evidence
        );
    }

    // A feed that streamed through the Choice B summer close (23:30 IST,
    // carve-out floor 23:28 IST) keeps the carve-out too.
    let mut r = Responses::all(ok(EMPTY), 204);
    r.ws = ok(&reconcile_ws(hms(23, 35)));
    r.dhan_minutes = ok(&dataset(vec![serde_json::json!([
        "2024-10-04T23:29:00.000000Z"
    ])]));
    let server = FakeQuestDb::start(r);
    let rows = reconcile_process_death_episodes(
        &server.questdb(),
        DAY,
        ts_nanos(0),
        ts_nanos(hms(23, 32)),
    )
    .await;
    assert_eq!(rows[0].blame_reason, "post_close_restart");
}

#[tokio::test]
async fn test_feed_scoreboard_reconcile_clean_boot_returns_no_rows() {
    setup_env();
    // Pre-boot: connected then disconnected (down when the process died).
    let mut r = Responses::all(ok(EMPTY), 204);
    r.ws = ok(&dataset(vec![
        ws_row(
            hms(8, 34),
            "dhan",
            "main_feed",
            0,
            "connected",
            "",
            -1,
            false,
        ),
        ws_row(
            hms(9, 0),
            "dhan",
            "main_feed",
            0,
            "disconnected",
            "",
            -1,
            true,
        ),
        ws_row(
            hms(11, 5),
            "dhan",
            "main_feed",
            0,
            "connected",
            "",
            -1,
            false,
        ),
    ]));
    let server = FakeQuestDb::start(r);
    let rows =
        reconcile_process_death_episodes(&server.questdb(), DAY, ts_nanos(0), ts_nanos(hms(11, 0)))
            .await;
    assert!(rows.is_empty());
    assert!(server.writes().is_empty(), "nothing to persist");
}

#[tokio::test(start_paused = true)]
async fn test_feed_scoreboard_reconcile_every_poll_fails_returns_no_rows() {
    setup_env();
    let dead = QuestDbConfig {
        host: "127.0.0.1".to_string(),
        http_port: dead_port(),
        pg_port: 1,
        ilp_port: 1,
    };
    let (logs, _guard) = capture_logs();
    let rows =
        reconcile_process_death_episodes(&dead, DAY, ts_nanos(0), ts_nanos(hms(11, 0))).await;
    assert!(rows.is_empty());
    // An empty result alone reads like a clean boot; what tells them apart
    // is the coded SCOREBOARD-01 line naming the failed read.
    let text = logs.text();
    let line = text
        .lines()
        .find(|l| l.contains("reconcile_ws_events_read"))
        .unwrap_or_else(|| panic!("the failed-read error is logged: {text}"));
    assert!(line.contains("ERROR"), "{line}");
    assert!(line.contains("SCOREBOARD-01"), "{line}");
    assert!(line.contains("every poll attempt failed"), "{line}");
    assert!(
        !text.contains("clean boot"),
        "a blind reconcile must never report a clean boot: {text}"
    );
}

/// Every flush is refused: the rows are retried three times and still
/// returned (the deaths happened), never reported as persisted. The 60 s
/// gaps between retries run on a clock paused once the first refusal lands.
#[tokio::test]
async fn test_feed_scoreboard_reconcile_flush_refused_retries_and_still_returns_rows() {
    setup_env();
    let mut r = Responses::all(ok(EMPTY), 400);
    r.ws = ok(&reconcile_ws(hms(11, 5)));
    let first_write = Arc::new(tokio::sync::Notify::new());
    let server = FakeQuestDb::start_with_hook(r, Some(Arc::clone(&first_write)));
    let pauser = tokio::spawn(async move {
        first_write.notified().await;
        tokio::time::pause();
    });
    let rows =
        reconcile_process_death_episodes(&server.questdb(), DAY, ts_nanos(0), ts_nanos(hms(11, 0)))
            .await;
    pauser.await.expect("pauser task");
    assert_eq!(rows.len(), 1, "the death is returned even unpersisted");
    assert_eq!(server.writes().len(), 3, "three flush attempts");
}

// ---------------------------------------------------------------------------
// Pure helpers: rarely taken branches
// ---------------------------------------------------------------------------

fn numbers(source: CoverageSource, covered: i64) -> FeedDayNumbers {
    FeedDayNumbers {
        ticks: 1,
        instruments: 1,
        streaming_minutes: 1,
        unique_win_minutes: -1,
        both_minutes: -1,
        lag_p50_ms: -1,
        lag_p99_ms: -1,
        lag_max_ms: -1,
        lag_samples: -1,
        disconnects_market: 0,
        disconnects_off_hours: 0,
        reconnects: 0,
        stalls: 0,
        blame_broker: 0,
        blame_ours: 0,
        blame_indeterminate: 0,
        restarts: 0,
        mapped_instruments: 9,
        unmapped_instruments: 9,
        covered_instrument_minutes: covered,
        coverage_source: source,
    }
}

#[test]
fn test_feed_scoreboard_fold_existing_coverage_better_new_source_wins() {
    let existing = ExistingDailyCoverage {
        unique_win_minutes: 1,
        both_minutes: 1,
        mapped_instruments: 1,
        unmapped_instruments: 1,
        covered_instrument_minutes: 1,
        coverage_source: "sql_backfill".to_string(),
    };
    let mut n = numbers(CoverageSource::InMemory, 5);
    assert!(!fold_existing_coverage_keep_better(&mut n, Some(&existing)));
    assert_eq!(
        n.mapped_instruments, 9,
        "the better source keeps its values"
    );
    // Equal rank, this run measured zero, the existing row measured some:
    // the existing 'mixed' row folds forward.
    let mixed = ExistingDailyCoverage {
        coverage_source: "mixed".to_string(),
        covered_instrument_minutes: 40,
        ..existing
    };
    let mut z = numbers(CoverageSource::Mixed, 0);
    assert!(fold_existing_coverage_keep_better(&mut z, Some(&mixed)));
    assert_eq!(z.covered_instrument_minutes, 40);
    assert_eq!(z.coverage_source, CoverageSource::Mixed);
}

#[test]
fn test_feed_scoreboard_parsers_skip_malformed_rows() {
    // Daily lag/coverage: a non-array row and a row whose feed is not a
    // string are skipped; a short row reads sentinels.
    let body = dataset(vec![
        serde_json::json!(5),
        serde_json::json!([7, "x"]),
        serde_json::json!(["dhan", "complete"]),
    ]);
    let lag = parse_existing_daily_lag(&body).expect("parsable");
    assert_eq!(lag.len(), 1);
    assert_eq!(lag["dhan"].samples, -1);
    let cov = parse_existing_daily_coverage(&body).expect("parsable");
    assert_eq!(cov.len(), 1);
    assert_eq!(cov["dhan"].coverage_source, "");
    assert!(parse_existing_daily_lag("nope").is_none());
    assert!(parse_existing_daily_coverage("{\"dataset\":7}").is_none());

    // ws events: a row with a non-integer ts is skipped.
    let ws = dataset(vec![
        serde_json::json!(["x", "dhan", "main_feed", 0, "connected", "", 0, 0, false]),
        serde_json::json!([1, "dhan", "main_feed", 0, "connected", "", 0, 0, false]),
    ]);
    let rows = parse_ws_events(&ws).expect("parsable");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].ts_ist_nanos, 1_000);

    // Episode read-back: a short row is skipped, a non-market-data row is
    // not folded.
    let mut tallies = BTreeMap::new();
    let back = dataset(vec![
        serde_json::json!(["dhan", "disconnect"]),
        serde_json::json!(["dhan", "disconnect", "broker", true, "order_update"]),
        serde_json::json!(["dhan", "disconnect", "broker", true, "main_feed"]),
    ]);
    assert_eq!(
        fold_episode_readback_rows(&mut tallies, &back, &HashSet::new()),
        Some(1)
    );
    assert_eq!(tallies["dhan"].disconnects_market, 1);

    // Partiality: a row with a non-integer connection index is skipped.
    let part = dataset(vec![
        serde_json::json!([
            "dhan",
            "main_feed",
            "x",
            "disconnect",
            1,
            false,
            "ours",
            true
        ]),
        serde_json::json!(["dhan", "main_feed", 0, "disconnect", 1, "?", "ours", true]),
    ]);
    let map: HashMap<_, _> = parse_existing_episode_partiality(&part).expect("parsable");
    assert_eq!(map.len(), 1);
    let only = map.values().next().expect("one row");
    assert!(only.run_partial, "a non-bool run_partial reads as partial");
}

#[test]
fn test_feed_scoreboard_parse_prom_counter_sum_skips_bad_lines() {
    let body = "\
# HELP x\n\
lonely_token\n\
tv_x_total notanumber\n\
tv_x_total -3\n\
tv_x_total NaN\n\
tv_x_total{a=\"b\"} 4\n\
tv_x_total_other 9\n\
tv_x_total 2.0\n";
    assert_eq!(parse_prom_counter_sum(body, "tv_x_total"), Some(6));
    assert_eq!(parse_prom_counter_sum("lonely\n", "tv_x_total"), None);
    assert_eq!(
        parse_prom_counter_sum("tv_x_total -1\n", "tv_x_total"),
        None
    );
}

#[test]
fn test_feed_scoreboard_collect_correlation_evidence_every_code_arm() {
    let ts = ts_nanos(hms(10, 0));
    let ev = |code: &str, reason: Option<&str>, stage: Option<&str>| JsonlCodeEvent {
        code: code.to_string(),
        reason: reason.map(str::to_string),
        stage: stage.map(str::to_string),
        ts_ist_nanos: ts,
    };
    let events = vec![
        ev("WS-GAP-09", Some("bare_dhan_reset"), None),
        ev("WS-GAP-09", Some("in_window_429_ride_out"), None),
        ev("WS-GAP-09", Some("something_else"), None),
        ev("WS-GAP-09", None, None),
        ev("PROC-01", None, None),
        ev("RESOURCE-02", None, None),
        ev("RESILIENCE-01", None, Some("ssm_transport")),
        ev("UNRELATED-01", None, None),
        JsonlCodeEvent {
            ts_ist_nanos: ts_nanos(0) - 1,
            ..ev("RESILIENCE-03", None, None)
        },
    ];
    let c = collect_correlation_evidence(&events, DAY, true);
    assert_eq!(c.ws_gap9_bare_ts_nanos, vec![ts]);
    assert_eq!(c.ws_gap9_429_ts_nanos, vec![ts]);
    assert_eq!(c.resource_ts_nanos, vec![ts, ts]);
    assert!(
        !c.resilience_same_day,
        "an SSM-reachability stage and an out-of-day line are not peer evidence"
    );
    assert!(c.scan_complete);
}

#[test]
fn test_feed_scoreboard_scan_errors_jsonl_skips_foreign_bare_blank_and_unopenable_files() {
    use std::os::unix::ffi::OsStrExt;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "tv-cov-scoreboard-jsonl-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("claim a fresh temp dir");
    // 10:00 IST on DAY = 04:30 UTC.
    let line = serde_json::json!({
        "code": "PROC-01",
        "timestamp": "2024-10-04T04:30:00Z",
    })
    .to_string();
    std::fs::write(
        dir.join("errors.jsonl.2024-10-04-04"),
        format!("\n   \n{line}\nnot json\n"),
    )
    .expect("hourly file");
    // The bare compat name is skipped (would double-count).
    std::fs::write(dir.join("errors.jsonl"), format!("{line}\n")).expect("bare file");
    // A foreign file is ignored.
    std::fs::write(dir.join("app.log"), format!("{line}\n")).expect("foreign file");
    // A file name that is not UTF-8 is ignored.
    std::fs::write(
        dir.join(std::ffi::OsStr::from_bytes(b"errors\xff.jsonl")),
        "x",
    )
    .expect("non-utf8 name");

    let c = scan_errors_jsonl_for_correlation(&dir, DAY);
    assert!(c.scan_complete);
    assert_eq!(c.resource_ts_nanos, vec![ts_nanos(hms(10, 0))]);

    // A dangling symlink with an hourly name cannot be opened: incomplete.
    std::os::unix::fs::symlink(
        dir.join("missing-target"),
        dir.join("errors.jsonl.dangling"),
    )
    .expect("symlink");
    let c = scan_errors_jsonl_for_correlation(&dir, DAY);
    assert!(
        !c.scan_complete,
        "an unopenable file makes the scan partial"
    );
    assert_eq!(c.resource_ts_nanos.len(), 1);

    std::fs::remove_dir_all(&dir).expect("cleanup");
    let gone = scan_errors_jsonl_for_correlation(&dir, DAY);
    assert!(!gone.scan_complete, "a missing folder is never complete");
}

#[test]
fn test_feed_scoreboard_synthesize_out_of_order_rows_pick_last_pre_and_earliest_post() {
    let boot = ts_nanos(hms(11, 0));
    let row = |secs: i64, kind: &str| WsAuditEventLite {
        ts_ist_nanos: ts_nanos(secs),
        feed: "dhan".to_string(),
        ws_type: "main_feed".to_string(),
        connection_index: 0,
        event_kind: kind.to_string(),
        source: String::new(),
        dhan_code: -1,
        down_secs: 0,
        market_hours: true,
        reason: String::new(),
    };
    // Rows arrive out of order: the LAST pre-boot row (10:00 connected) wins
    // over the earlier 09:30 disconnect read after it, and the EARLIEST
    // post-boot up row (11:05) wins over 11:20.
    let rows = vec![
        row(hms(10, 0), "connected"),
        row(hms(9, 30), "disconnected"),
        row(hms(11, 20), "reconnected"),
        row(hms(11, 5), "connected"),
        row(hms(11, 10), "connected"),
    ];
    let deaths = synthesize_process_death_episodes(&rows, boot);
    assert_eq!(deaths.len(), 1);
    assert_eq!(deaths[0].ts_ist_nanos, ts_nanos(hms(11, 5)));
    assert_eq!(deaths[0].gap_upper_bound_secs, hms(11, 5) - hms(10, 0));
    assert!(deaths[0].market_hours);
    assert!(!deaths[0].post_close_restart);
}

#[tokio::test]
async fn same_day_socket_audit_counters_control_stored_outcome() {
    setup_env();
    let drops = "tv_ws_event_audit_dropped_total";
    let append = r#"tv_ws_event_audit_write_errors_total{stage="append"}"#;
    let flush = r#"tv_ws_event_audit_write_errors_total{stage="flush"}"#;
    // None omits the series from the scrape, matching an exporter with
    // incomplete evidence. Values are strings so malformed samples survive.
    let expected_reasons = [
        "subscription_change",
        "live_feed_lifecycle",
        "live_feed_forward",
        "full",
        "closed",
    ];
    let scrape = |d: Option<&str>, a: Option<&str>, f: Option<&str>| {
        let mut lines = Vec::new();
        if let Some(raw) = d {
            for reason in expected_reasons {
                lines.push(format!("{drops}{{reason=\"{reason}\"}} {raw}"));
            }
        }
        for (metric, value) in [(append, a), (flush, f)] {
            if let Some(raw) = value {
                lines.push(format!("{metric} {raw}"));
            }
        }
        ok(&lines.join("\n"))
    };
    let writer_zeros = format!("{append} 0\n{flush} 0");
    let zero = Some("0");
    let pos = Some("3");
    let bad = Some("NaN");
    let cases = [
        ("all zero", scrape(zero, zero, zero), true, "complete"),
        ("producer drops", scrape(pos, zero, zero), true, "degraded"),
        (
            "fractional drops",
            scrape(Some("0.5"), zero, zero),
            true,
            "partial",
        ),
        (
            "zero plus invalid",
            scrape(
                Some(&format!("0\n{drops}{{reason=\"closed\"}} NaN")),
                zero,
                zero,
            ),
            true,
            "partial",
        ),
        (
            "positive plus invalid",
            scrape(
                Some(&format!("2\n{drops}{{reason=\"closed\"}} NaN")),
                zero,
                zero,
            ),
            true,
            "degraded",
        ),
        ("HTTP 503", status(503), true, "partial"),
        ("missing drops", scrape(None, zero, zero), true, "partial"),
        ("invalid drops", scrape(bad, zero, zero), true, "partial"),
        (
            "missing writer counters",
            scrape(zero, None, None),
            true,
            "partial",
        ),
        ("missing append", scrape(zero, None, zero), true, "partial"),
        ("missing flush", scrape(zero, zero, None), true, "partial"),
        ("invalid append", scrape(zero, bad, zero), true, "partial"),
        (
            "invalid flush",
            scrape(zero, zero, Some("-1")),
            true,
            "partial",
        ),
        ("append rejected", scrape(zero, pos, zero), true, "degraded"),
        (
            "flush failed with unknown delivery",
            scrape(zero, zero, pos),
            true,
            "partial",
        ),
        (
            "append rejected with missing drops",
            scrape(None, pos, pos),
            true,
            "degraded",
        ),
        (
            "drops with missing writer counters",
            scrape(pos, None, None),
            true,
            "degraded",
        ),
        (
            "past day ignores failed scrape",
            status(503),
            false,
            "complete",
        ),
        (
            "past day ignores today's writer failures",
            scrape(zero, pos, pos),
            false,
            "complete",
        ),
    ];
    let mut cases = cases.to_vec();
    let all_zero_body = expected_reasons
        .iter()
        .map(|r| format!("{drops}{{reason=\"{r}\"}} 0"))
        .chain([writer_zeros.clone()])
        .collect::<Vec<_>>()
        .join("\n");
    for missing in expected_reasons {
        let body = expected_reasons
            .iter()
            .filter(|&&r| r != missing)
            .map(|r| format!("{drops}{{reason=\"{r}\"}} 0"))
            .collect::<Vec<_>>()
            .join("\n");
        cases.push((
            missing,
            ok(&format!("{body}\n{writer_zeros}")),
            true,
            "partial",
        ));
    }
    cases.extend([
        (
            "a failed flush saved on disk",
            ok(&format!(
                "{all_zero_body}\ntv_ws_event_audit_flush_kept_total 2"
            )),
            true,
            "partial",
        ),
        (
            "no flush was saved on disk",
            ok(&format!(
                "{all_zero_body}\ntv_ws_event_audit_flush_kept_total 0"
            )),
            true,
            "complete",
        ),
        (
            "a zero of saved flushes does not stand in for the missing flush errors",
            ok(&format!(
                "{}\ntv_ws_event_audit_flush_kept_total 0",
                all_zero_body.replace(&format!("\n{flush} 0"), "")
            )),
            true,
            "partial",
        ),
        (
            "one seed present",
            ok(&format!("{drops}{{reason=\"full\"}} 0\n{writer_zeros}")),
            true,
            "partial",
        ),
        (
            "bare zero",
            ok(&format!("{drops} 0\n{writer_zeros}")),
            true,
            "partial",
        ),
        (
            "bare positive",
            ok(&format!("{drops} 1\n{writer_zeros}")),
            true,
            "degraded",
        ),
        (
            "unknown reason zero",
            ok(&format!("{drops}{{reason=\"other\"}} 0\n{writer_zeros}")),
            true,
            "partial",
        ),
        (
            "subset with positive",
            ok(&format!("{drops}{{reason=\"full\"}} 2\n{writer_zeros}")),
            true,
            "degraded",
        ),
        (
            "unknown reason positive",
            ok(&format!("{drops}{{reason=\"new\"}} 2\n{writer_zeros}")),
            true,
            "degraded",
        ),
        (
            "zero-like noninteger",
            scrape(Some("1e-400"), zero, zero),
            true,
            "partial",
        ),
    ]);
    let mut discrepancies = Vec::new();
    for (case, metrics, same_day, expected) in cases {
        let mut r = rich_responses(0);
        r.daily = ok(EMPTY);
        r.boot = ok(EMPTY);
        r.ws = ok(EMPTY);
        r.metrics = metrics;
        let server = FakeQuestDb::start(r);
        let summary = run_feed_scoreboard(
            &server.questdb(),
            server.port,
            DAY,
            "2024-10-04".to_string(),
            false,
            false,
            same_day,
            0,
            &[],
            Some((true, false)),
        )
        .await
        .expect("measurable day");
        let writes = server.writes();
        let row = writes
            .iter()
            .flat_map(|body| body.lines())
            .find(|line| line.starts_with("feed_scoreboard_daily,") && line.contains("feed=dhan,"))
            .expect("daily Dhan audit row");
        let actual = row
            .split_once("outcome=")
            .expect("outcome tag")
            .1
            .split([',', ' '])
            .next()
            .expect("tag value");
        println!(
            "{case}: stored={actual}, expected={expected}, partial={} degraded={}",
            summary.partial_coverage, summary.degraded
        );
        if actual != expected
            || summary.partial_coverage != (expected == "partial")
            || summary.degraded != (expected == "degraded")
        {
            discrepancies.push((case, actual.to_owned(), expected));
        }
    }
    assert!(discrepancies.is_empty(), "{discrepancies:?}");
}

#[test]
fn daily_event_kind_only_promotes_legacy_dhan_pool_rows_with_gap_evidence() {
    let cases = [
        ("dhan", "main_feed", 0, 0, "connected"),
        ("dhan", "main_feed", 1, 0, "reconnected"),
        ("dhan", "main_feed", 0, 1, "reconnected"),
        ("dhan", "depth_20", 0, 2, "reconnected"),
        ("dhan", "depth_200", 2, 0, "reconnected"),
        ("dhan", "main_feed", -1, -1, "connected"),
        ("dhan", "order_update", 1, 2, "connected"),
        ("groww", "main_feed", 1, 2, "connected"),
    ];
    for (feed, pool, seconds, attempts, expected) in cases {
        let body = serde_json::json!({"dataset": [
            [0, feed, pool, 3, "connected", "subscription_ack", -1, seconds, true, attempts]
        ]});
        let rows = parse_ws_events(&body.to_string()).expect("valid daily event dataset");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].event_kind, expected,
            "{feed}/{pool} {seconds}/{attempts}"
        );
    }
}
