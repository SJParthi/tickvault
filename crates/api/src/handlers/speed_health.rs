//! Speed and health snapshot — `GET /api/debug/speed-health` (owner,
//! 2026-10-30: *"always ensure saving into db, auditing, logging, tracking,
//! capturing, debugging, finding, searching, monitoring, dashboard
//! visualising"*).
//!
//! The `/dashboard` page polls this endpoint and paints whatever it returns.
//! Every source label, number and operational budget verdict originates HERE
//! in Rust. The page additionally withdraws colours for legacy/expired response
//! envelopes; it does not infer strict proof from an operational colour.
//! Its script is size-capped by the browser-surface guard. No tile names a
//! library, a file path or a metric name: the labels are plain English.
//!
//! # Sources, all already stored or already measured
//!
//! | Section | Source |
//! |---|---|
//! | How fast each step runs | the process's own step-latency counters (`hot_path_telemetry::stage_snapshot`), read in memory: the API runs inside the same process as the feed |
//! | Database catch-up queue, feed sockets delivering data now | read in process: the WAL watcher's last apply-lag and stopped-table reading (`ingest_shed::wal_apply_lag_max`, `wal_suspended_tables`), used only while under 150 s old, and each socket's last-frame stamp (`pool_supervisor::snapshot_frame_activity`, the feed's own "delivered in the last 10 s" evidence) |
//! | Worst step in the last 75 s, bytes kept on disk until confirmed, reconnects, candle overflow | the app's own metrics page (`[observability]` address), read once per refresh |
//! | Ticks per minute | QuestDB `ticks` and `tick_quotes`, the last 15 full minutes |
//! | Daily tick counts | QuestDB `tick_conservation_audit`, the last 14 days |
//! | Raw message copy, reading messages, candle saver, options chosen this morning | the same metrics page, plus the last good disk sync read in process (`wal_sync_health`) |
//! | Daily checks | QuestDB `dhan_live_crossverify_daily`, `tf_consistency_audit`, `expiry_scope_audit` and `feed_scoreboard_daily`, the last 14 days, one row each; the long-candle check's clean days from its "passed" marker files |
//! | Connection gaps closed today | QuestDB `feed_gap_audit`, since IST midnight (a gap is written when it closes) |
//! | Per-minute speed record | QuestDB `hot_path_latency_minute` when that table exists; "not yet available" when it does not |
//!
//! # Honesty rules
//!
//! * A source that cannot be read shows a GREY tile that says so. A number is
//!   never invented and a missing source never reads green.
//! * Step latencies come from a power-of-two histogram, so a percentile is the
//!   upper edge of its bucket: the true value is at most that, and above half
//!   of it. The verdict uses that: RED only when even half the bound is over
//!   the step's budget (certainly over), AMBER when the bound is over but half
//!   is not (possibly over).
//! * Those colours are operational STALL budgets, not the strict below-one-
//!   microsecond target. Lifetime samples have neither last-sample stamps nor
//!   dated observation intervals here, so strict/session proof stays UNKNOWN.
//!   The first bucket includes 1,024 nanoseconds and cannot prove below 1,000.
//! * The in-memory step figures cover the time since the app started; the
//!   "worst in the last 75 s" figure is a separate window, not the lifetime max.
//! * Ticks are judged only between 09:15 and 15:45, and "no trade in the last
//!   minute" is red only while the database is caught up: rows QuestDB has not
//!   applied yet are not readable, so a backlog reads amber, not "lost".
//! * Figures that cannot say whether something is wrong right now carry no
//!   verdict (grey): closed connection gaps (an open gap has no row yet), the
//!   candle overflow bytes (they include files already written back), and the
//!   per-minute speed record (shown as stored, column names included).
//!
//! # Cost
//!
//! Cold path only. One refresh is at most ten QuestDB queries (each bounded
//! by [`SPEED_HEALTH_QUERY_TIMEOUT_SECS`] and by a time window on the
//! designated timestamp) and one read of the metrics page (bounded by
//! [`METRICS_SCRAPE_TIMEOUT_SECS`] and [`METRICS_SCRAPE_MAX_BYTES`]), run
//! concurrently; the body is cached for 5 s in a single slot
//! ([`crate::state::SharedAppState::speed_health_cache`]). A miss takes a
//! single-flight lock and re-checks the cache, so concurrent misses (several
//! tabs, or a pass slower than the 5 s TTL while the database is slow) run one
//! pass, not one each; the worst pass is about 6 s (the per-minute table's
//! columns probe and rows read run one after the other, 3 s each; everything
//! else runs beside them at 3 s or less), so a request waiting on the lock
//! waits at most about that long before it reads the fresh cache. Reading the metrics page is
//! **O(lines)** in one pass; reading the step counters is O(7 steps × 28
//! buckets). Neither runs on the feed path. The route is bearer-gated with the
//! other `/api/debug/*` reads.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::Value;

use tickvault_storage::hot_path_telemetry::{
    ALL_STAGES, QuantileBound, STAGE_BUCKETS, Stage, stage_quantiles, stage_snapshot,
};

mod pipeline;

// The debug route for the price check against Dhan reads the same row.
pub(crate) mod daily_checks;

use crate::state::SharedAppState;
use tickvault_core::websocket::pool_supervisor::{
    SIBLING_FUTURE_SKEW_MS, SIBLING_LIVE_EVIDENCE_SECS, snapshot_frame_activity,
};

/// Per-request timeout for each QuestDB query this endpoint runs.
const SPEED_HEALTH_QUERY_TIMEOUT_SECS: u64 = 3;

/// Per-request timeout for reading the app's own metrics page.
const METRICS_SCRAPE_TIMEOUT_SECS: u64 = 2;

/// Largest metrics page this endpoint reads. A bigger page is not parsed and
/// every figure from it shows "not available" (never a partial read).
const METRICS_SCRAPE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Response contract with separate operational/strict scopes and capture time.
const SPEED_HEALTH_EVIDENCE_VERSION: u8 = 1;

/// The owner's strict eligible in-memory stage target, distinct from stalls.
const STRICT_TICK_TARGET_NANOS: u64 = 1_000;

/// Full minutes of tick counts shown.
const TICK_WINDOW_MINUTES: i64 = 15;

/// Days of daily tick-accounting checks read back.
const CONSERVATION_LOOKBACK_DAYS: i64 = 14;

/// Daily tick-accounting checks shown.
const CONSERVATION_ROWS: usize = 5;

/// The per-minute step-latency table another change adds. Read when it exists.
const MINUTE_TABLE: &str = "hot_path_latency_minute";

/// Rows of the per-minute table shown (newest first).
const MINUTE_TABLE_ROWS: usize = 20;

/// How far back the per-minute table is read. 24 h covers both an IST-stored
/// and a UTC-stored designated timestamp, since the window starts from the
/// IST wall clock, which is ahead of UTC.
const MINUTE_TABLE_LOOKBACK_HOURS: i64 = 24;

/// Longest text shown from one stored cell.
const CELL_MAX_CHARS: usize = 64;

/// QuestDB apply backlog at or under this many transactions is idle (the
/// same-day drain's "idle level", operator Quote 31).
const APPLY_LAG_GREEN_MAX: u64 = 10;

/// Above this many transactions the evening write-back pauses (operator
/// Quote 31), so the dashboard reads it as red.
const APPLY_LAG_AMBER_MAX: u64 = 500;

/// The WAL watcher's reading counts as current for two and a half of its
/// polls. It keeps its last reading through up to four failed polls before it
/// withdraws it, so an older reading is shown as unknown, never as current.
const APPLY_LAG_FRESH_MAX_SECS: u64 =
    tickvault_storage::wal_suspension_watcher::WAL_SUSPENSION_POLL_INTERVAL_SECS * 5 / 2;

/// Bytes the frame log keeps on disk because the database has not confirmed
/// them; from this much the tile is red. A dashboard colour choice, about 7%
/// of the 150 GB root disk; nothing pages on it.
const PINNED_BYTES_RED_MIN: f64 = 10.0 * 1024.0 * 1024.0 * 1024.0;

/// Reconnects since the app started up to this many read amber; more read red.
const RECONNECTS_AMBER_MAX: f64 = 5.0;

/// One minute in seconds.
const SECS_PER_MINUTE: i64 = 60;

/// One day in seconds.
const SECS_PER_DAY: i64 = 86_400;

/// One hour in seconds.
const SECS_PER_HOUR: i64 = 3_600;

/// Nanoseconds per second.
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// Nanoseconds per millisecond.
const NANOS_PER_MILLI: i64 = 1_000_000;

/// Start of continuous trading verdicts, 09:15 IST, as seconds of the IST day
/// (pinned to `MARKET_OPEN_IST_NANOS`). MCX contracts are dialed during the
/// 09:08–09:12 boot sequence, so live verdicts start at 09:15 IST rather than
/// 09:00 IST to avoid false-red/amber alerts on healthy trading mornings.
const CONTINUOUS_TRADING_OPEN_SECS_OF_DAY_IST: u32 = 33_300;

const _: () = assert!(
    (CONTINUOUS_TRADING_OPEN_SECS_OF_DAY_IST as i64) * NANOS_PER_SEC
        == tickvault_common::constants::MARKET_OPEN_IST_NANOS
);

/// End of continuous trading, 15:45 IST, as seconds of the IST day: since
/// 2026-12-08 stock F&O and non-expiring index F&O trade continuously to the
/// end of capture (scope lock section 2026-12-08). The figures judged with it
/// are totals over every instrument, so an expiring index option or a cash
/// stock stopping earlier cannot turn them red.
const CONTINUOUS_TRADING_CLOSE_SECS_OF_DAY_IST: i64 =
    tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST as i64;

/// End of cash and expiring-index trading, 15:30 IST, as seconds of the IST
/// day. Until here every main-feed socket carries ticks every second; after
/// it one that holds only cash or expiring contracts may fall quiet, so "not
/// every socket is delivering" is judged only up to this time.
const EVERY_SOCKET_DUE_UNTIL_SECS_OF_DAY_IST: i64 = 55_800;

/// A newest daily tick check older than this many days reads amber: a
/// weekend plus a holiday is three days, so four usually means a check went
/// missing. Two holidays around one weekend (five days) also turn it amber;
/// the page says so. Counting trading days instead needs the session calendar,
/// which this crate does not read; amber is the loud side of that trade.
const CONSERVATION_STALE_DAYS: i64 = 4;

/// Metric names read from the metrics page. Where the producing module exports
/// the name as a constant, that constant is used so a rename cannot drift.
const STAGE_MAX_75S_METRIC: &str = "tv_hot_path_stage_max_ns_75s";
const SEAL_SPILL_BYTES_METRIC: &str = "tv_seal_spill_bytes";
const SEAL_SPILL_WRITE_ERRORS_METRIC: &str = "tv_seal_spill_write_errors_total";

// ---------------------------------------------------------------------------
// Response shape
// ---------------------------------------------------------------------------

/// A tile's colour. `Grey` means "no verdict": the source could not be read,
/// has nothing yet, or the market is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Light {
    Green,
    Amber,
    Red,
    Grey,
}

/// One labelled number on the page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Tile {
    /// What the number is, in plain English.
    pub label: String,
    /// The number, already formatted with its unit.
    pub value: String,
    /// The verdict colour.
    pub status: Light,
    /// One short line of context (may be empty).
    pub detail: String,
}

impl Tile {
    fn new(label: impl Into<String>, value: impl Into<String>, status: Light) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            status,
            detail: String::new(),
        }
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
}

/// A titled group of tiles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Section {
    pub title: &'static str,
    /// One plain-English line under the title (may be empty).
    pub note: String,
    pub tiles: Vec<Tile>,
}

/// The full `GET /api/debug/speed-health` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpeedHealthResponse {
    pub evidence_version: u8,
    /// Response capture time only: NOT the newest sample or a proof interval.
    /// Cached responses retain this timestamp so a client can expire them.
    pub captured_at_unix_ms: i64,
    /// Trading session open right now (weekend and NSE-holiday aware).
    pub market_open: bool,
    pub sections: Vec<Section>,
}

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

/// Bounded wait time (seconds) to acquire [`SharedAppState::speed_health_refresh`]
/// before returning a cached fallback or `503 Service Unavailable`, preventing
/// unbounded FIFO waiter queues under slow QuestDB.
const SPEED_HEALTH_LOCK_TIMEOUT_SECS: u64 = SPEED_HEALTH_QUERY_TIMEOUT_SECS;

/// `GET /api/debug/speed-health` — the speed and health snapshot. Always 200;
/// every unreadable source degrades to a grey tile. The body is cached for
/// 5 s in one slot, so a cache hit runs no query and no metrics read.
pub async fn speed_health(State(state): State<SharedAppState>) -> Response {
    if let Some(body) = state.speed_health_cache().get() {
        crate::api_metrics::inc_cache_hit(crate::api_metrics::CacheHitEndpoint::SpeedHealth);
        return crate::response_cache::cached_json_response(body, "hit");
    }
    // Single flight: one pass at a time, bounded so slow QuestDB never builds
    // an unbounded FIFO waiter queue.
    let Ok(_flight) = tokio::time::timeout(
        std::time::Duration::from_secs(SPEED_HEALTH_LOCK_TIMEOUT_SECS),
        state.speed_health_refresh().lock(),
    )
    .await
    else {
        if let Some(body) = state.speed_health_cache().get() {
            crate::api_metrics::inc_cache_hit(crate::api_metrics::CacheHitEndpoint::SpeedHealth);
            return crate::response_cache::cached_json_response(body, "hit");
        }
        return crate::response_cache::single_flight_busy_response();
    };
    if let Some(body) = state.speed_health_cache().get() {
        crate::api_metrics::inc_cache_hit(crate::api_metrics::CacheHitEndpoint::SpeedHealth);
        return crate::response_cache::cached_json_response(body, "hit");
    }
    let snapshot = compute_speed_health(&state).await;
    match serde_json::to_string(&snapshot) {
        Ok(body) => {
            state.speed_health_cache().put(body.clone());
            crate::response_cache::cached_json_response(body, "miss")
        }
        // Practically unreachable (plain strings and enums); never cache a
        // body that did not serialize.
        Err(_) => Json(snapshot).into_response(),
    }
}

/// Runs every read concurrently and assembles the sections.
pub(crate) async fn compute_speed_health(state: &SharedAppState) -> SpeedHealthResponse {
    let nse_open = tickvault_common::market_hours::is_trading_session_now();
    let mcx_open = tickvault_common::market_hours::is_mcx_session_now();
    let market_open = nse_open || mcx_open;
    let ist_now = ist_now_secs();
    let cfg = state.questdb_config();
    let base_url = format!("http://{}:{}", cfg.host, cfg.http_port);
    // The shared pooled client; every request below sets its own timeout.
    let client = state.questdb_http_client();

    let ticks_sql = ticks_per_minute_sql(TickTable::Trades, ist_now);
    let quotes_sql = ticks_per_minute_sql(TickTable::RepeatQuotes, ist_now);
    let conservation = conservation_sql(ist_now);
    let gaps = feed_gaps_sql(ist_now);
    let (ticks, quotes, conservation, gaps, minute_table, exporter, daily) = tokio::join!(
        query_rows(client, &base_url, &ticks_sql),
        query_rows(client, &base_url, &quotes_sql),
        query_rows(client, &base_url, &conservation),
        query_rows(client, &base_url, &gaps),
        read_minute_table(client, &base_url, ist_now),
        fetch_exporter_readings(client, state.metrics_scrape_url()),
        daily_checks::read_daily_checks(client, &base_url, ist_now),
    );
    let stages = ALL_STAGES.map(|stage| {
        let snap = stage_snapshot(stage);
        StageFigures {
            stage,
            count: snap.count,
            sum_nanos: snap.sum_nanos,
            over_budget: snap.over_budget,
            buckets: snap.buckets,
        }
    });

    let (apply_lag, suspended_tables) = fresh_wal_reading(
        tickvault_common::ingest_shed::wal_apply_lag_max(),
        tickvault_common::ingest_shed::wal_suspended_tables(),
        tickvault_common::ingest_shed::wal_apply_lag_published_at_unix_secs(),
        chrono::Utc::now().timestamp(),
    );
    let health = state.health_status();
    let sockets_delivering = health.websocket_reported().then(|| {
        // The stamps are on the frame log's receipt clock; read now on it too.
        let now_ms =
            tickvault_storage::ws_frame_spill::receipt_nanos_from(std::time::Instant::now())
                / NANOS_PER_MILLI;
        sockets_delivering(&snapshot_frame_activity(), now_ms)
    });

    let (sup_day, cas_abort_disconnect_code) =
        tickvault_core::websocket::pool_supervisor::cas::cas_abort_state();
    let mut cas = tickvault_storage::cas_persistence::cas_live_snapshot();
    if sup_day != 0 {
        cas.breaker_804_day_ist = cas.breaker_804_day_ist.max(sup_day);
    }

    build_sections(&Inputs {
        captured_at_unix_ms: chrono::Utc::now().timestamp_millis(),
        market_open,
        ist_now,
        apply_lag,
        suspended_tables,
        sockets_delivering,
        connection_tasks: health
            .websocket_reported()
            .then(|| health.websocket_connections()),
        stages,
        exporter,
        ticks,
        quotes,
        late_quotes_in_raw_only: late_quotes_in_raw_only(
            tickvault_storage::raw_only::start_day(
                tickvault_storage::raw_only::RawOnlyTable::TickQuotes,
            ),
            ist_now,
        ),
        conservation,
        gaps,
        minute_table,
        last_log_sync: tickvault_storage::wal_sync_health::last_good_wal_sync_unix_secs(),
        daily,
        cas,
        cas_abort_disconnect_code,
        cas_overlay_live_len: tickvault_core::websocket::pool_supervisor::cas::cas_overlay_live_len(
        ),
        cas_live_write_gate_armed: tickvault_storage::ilp_table_gate::live_write_gate_armed(),
        cas_table_keyed: tickvault_storage::ilp_table_gate::EnsuredTables::current()
            .contains(tickvault_storage::ilp_table_gate::GatedTable::CasSnapshots),
        cas_table_unkeyable: tickvault_storage::ilp_table_gate::table_unkeyable(
            tickvault_storage::ilp_table_gate::GatedTable::CasSnapshots,
        ),
    })
}

// ---------------------------------------------------------------------------
// Pure assembly (everything below is testable without a database)
// ---------------------------------------------------------------------------

/// One step's in-memory counters, copied out so assembly is a pure function.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StageFigures {
    pub stage: Stage,
    pub count: u64,
    pub sum_nanos: u64,
    pub over_budget: u64,
    pub buckets: [u64; STAGE_BUCKETS],
}

/// Everything the sections are built from.
pub(crate) struct Inputs {
    pub captured_at_unix_ms: i64,
    pub market_open: bool,
    pub ist_now: i64,
    /// The database apply backlog the WAL watcher last read, in process;
    /// `None` when unknown or not fresh (see [`fresh_wal_reading`]).
    pub apply_lag: Option<u64>,
    /// Tables the database has stopped applying at the same reading; `None`
    /// when unknown or not fresh.
    pub suspended_tables: Option<u64>,
    /// Feed sockets whose last frame arrived in the last 10 s; `None` until
    /// the feed reports.
    pub sockets_delivering: Option<u64>,
    /// Feed connection tasks running (a task stays counted through its own
    /// reconnects, so this is not "connected"); `None` until the feed reports.
    pub connection_tasks: Option<u64>,
    pub stages: [StageFigures; ALL_STAGES.len()],
    pub exporter: Option<ExporterReadings>,
    pub ticks: QueryOutcome,
    pub quotes: QueryOutcome,
    /// Today's late quotes are kept in the raw recording only, so an empty
    /// table is right (owner Quote 68 step 5).
    pub late_quotes_in_raw_only: bool,
    pub conservation: QueryOutcome,
    pub gaps: QueryOutcome,
    pub minute_table: QueryOutcome,
    /// Unix seconds of the last good disk sync of the raw message log.
    pub last_log_sync: Option<i64>,
    pub daily: daily_checks::DailyChecks,
    pub cas: tickvault_storage::cas_persistence::CasLiveSnapshot,
    pub cas_abort_disconnect_code: u16,
    pub cas_overlay_live_len: u64,
    pub cas_live_write_gate_armed: bool,
    pub cas_table_keyed: bool,
    pub cas_table_unkeyable: bool,
}

/// Builds every section, in page order.
pub(crate) fn build_sections(inputs: &Inputs) -> SpeedHealthResponse {
    let exporter = inputs.exporter.as_ref();
    let sections = vec![
        speed_section(&inputs.stages, exporter),
        ticks_section(inputs),
        conservation_section(&inputs.conservation, inputs.ist_now),
        daily_checks::daily_checks_section(&inputs.daily, inputs.ist_now),
        backlog_section(inputs),
        connections_section(inputs),
        pipeline::options_section(exporter, inputs.ist_now),
        pipeline::reading_section(exporter),
        pipeline::message_log_section(
            exporter,
            inputs.last_log_sync,
            inputs.captured_at_unix_ms / 1_000,
            inputs.market_open && in_any_live_session(inputs.ist_now),
        ),
        pipeline::candle_saver_section(exporter, inputs.ist_now, inputs.market_open),
        overflow_section(exporter),
        minute_table_section(&inputs.minute_table),
        cas_section(
            &inputs.cas,
            inputs.captured_at_unix_ms / 1_000,
            inputs.cas_abort_disconnect_code,
            inputs.cas_overlay_live_len,
            inputs.cas_live_write_gate_armed,
            inputs.cas_table_keyed,
            inputs.cas_table_unkeyable,
        ),
        strict_target_section(&inputs.stages),
    ];
    SpeedHealthResponse {
        evidence_version: SPEED_HEALTH_EVIDENCE_VERSION,
        captured_at_unix_ms: inputs.captured_at_unix_ms,
        market_open: inputs.market_open,
        sections,
    }
}

/// Closing auction (CAS) status read purely from in-process atomics (zero SQL,
/// zero locks, zero banned internal tokens). Grey when idle or disabled so
/// all-down and outside-window checks never emit false green.
#[allow(clippy::too_many_arguments)] // APPROVED: pure testable view builder for /dashboard CAS tile
pub(crate) fn cas_section(
    cas: &tickvault_storage::cas_persistence::CasLiveSnapshot,
    now_utc_secs: i64,
    abort_disconnect_code: u16,
    supervisor_overlay_live_len: u64,
    live_write_gate_armed: bool,
    cas_table_keyed: bool,
    cas_table_unkeyable: bool,
) -> Section {
    const CAS_STALL_WARN_SECS: i64 = 60;
    const CAS_INFLIGHT_SLACK: u64 = 500;
    let total = cas.total_packets();
    let window_packets = total.saturating_sub(cas.window_start_packets);
    let unsaved = cas.unsaved_rows();
    let total_dropped = cas.total_rows_dropped();
    let disk_backlog_files = cas.dlq_on_disk_files.saturating_add(cas.held_spill_files);
    let disk_backlog_bytes = cas.dlq_on_disk_bytes.saturating_add(cas.held_spill_bytes);
    let table_setup_pending =
        cas.enabled && live_write_gate_armed && !cas_table_keyed && !cas_table_unkeyable;
    let overlay_dropped_mid_window =
        cas.window_active && cas.overlay_subscribed > 0 && supervisor_overlay_live_len == 0;
    let breaker_tripped = cas.breaker_804_day_ist != 0
        && (cas.session_day_ist == 0 || cas.breaker_804_day_ist == cas.session_day_ist);
    let today_audit_anomaly = cas.last_audit_day_ist != 0
        && (cas.session_day_ist == 0 || cas.last_audit_day_ist == cas.session_day_ist)
        && !cas.last_audit_verdict.is_empty()
        && cas.last_audit_verdict != "ok";
    let state_tile = if !cas.enabled {
        Tile::new("Closing auction state", "off", Light::Grey)
            .with_detail("closing auction feed is disabled in configuration")
    } else if breaker_tripped {
        match abort_disconnect_code {
            tickvault_common::constants::DATA_API_NOT_SUBSCRIBED => {
                Tile::new("Closing auction state", "paused by data plan", Light::Amber)
                    .with_detail("broker reported no active data plan during closing auction")
            }
            tickvault_common::constants::DATA_API_EXCEEDED_ACTIVE_CONNECTIONS => Tile::new(
                "Closing auction state",
                "paused by connection limit",
                Light::Amber,
            )
            .with_detail("broker connection cap paused closing auction overlay"),
            _ => Tile::new(
                "Closing auction state",
                "paused by safety limit",
                Light::Amber,
            )
            .with_detail("socket limit protection stepped aside; continuous feed stays active"),
        }
    } else if cas_table_unkeyable {
        Tile::new("Closing auction state", "table not ready", Light::Amber).with_detail(
            "closing auction table could not be prepared; snapshots are held safely on disk",
        )
    } else if table_setup_pending {
        Tile::new("Closing auction state", "table setup pending", Light::Amber).with_detail(
            "closing auction table setup is retrying in background; snapshots are held safely on disk",
        )
    } else if overlay_dropped_mid_window {
        Tile::new("Closing auction state", "overlay dropped", Light::Amber).with_detail(
            "socket reconnected without re-applying closing auction overlay; continuous feed stays active",
        )
    } else if cas.window_active {
        if window_packets == 0 {
            Tile::new("Closing auction state", "awaiting packets", Light::Amber).with_detail(
                format!(
                    "{} instruments subscribed for 15:30 to 15:40 · 0 packets received in this window yet",
                    group_digits(supervisor_overlay_live_len.max(cas.overlay_subscribed))
                ),
            )
        } else {
            let age_secs =
                if cas.last_packet_utc_secs > 0 && now_utc_secs >= cas.last_packet_utc_secs {
                    Some(now_utc_secs - cas.last_packet_utc_secs)
                } else {
                    None
                };
            let live_subs = supervisor_overlay_live_len.max(cas.overlay_subscribed);
            let (value, light, detail) = match age_secs {
                Some(age) if age > CAS_STALL_WARN_SECS => (
                    "capturing (quiet)",
                    Light::Amber,
                    format!(
                        "{} instruments subscribed for 15:30 to 15:40 · {} in this window · last packet {}s ago",
                        group_digits(live_subs),
                        group_digits(window_packets),
                        age
                    ),
                ),
                Some(age) => (
                    "capturing",
                    Light::Green,
                    format!(
                        "{} instruments subscribed for 15:30 to 15:40 · {} in this window · last packet {}s ago",
                        group_digits(live_subs),
                        group_digits(window_packets),
                        age
                    ),
                ),
                None => (
                    "capturing (age unknown)",
                    Light::Amber,
                    format!(
                        "{} instruments subscribed for 15:30 to 15:40 · {} in this window · last packet age unavailable",
                        group_digits(live_subs),
                        group_digits(window_packets)
                    ),
                ),
            };
            Tile::new("Closing auction state", value, light).with_detail(detail)
        }
    } else if today_audit_anomaly {
        Tile::new(
            "Closing auction state",
            cas.last_audit_verdict,
            Light::Amber,
        )
        .with_detail(format!(
            "latest closing auction session audit reported '{}'; inspect /api/debug/cas",
            cas.last_audit_verdict
        ))
    } else {
        let mut standby_detail =
            "activates automatically during the 15:30 to 15:40 closing auction".to_string();
        if cas.cohort_universe_len > 0 {
            standby_detail.push_str(&format!(
                " · {} eligible instruments ready",
                group_digits(cas.cohort_universe_len)
            ));
        }
        Tile::new("Closing auction state", "standby", Light::Grey).with_detail(standby_detail)
    };
    let packets_tile = if total > 0 {
        let persistence_shortfall = if cas.window_active {
            unsaved > CAS_INFLIGHT_SLACK
        } else {
            unsaved > 0
        };
        let needs_attention = total_dropped > 0
            || cas.rows_encode_failed > 0
            || cas.non_finite_aux_fields > 0
            || cas.dlq_rescued > 0
            || cas.dlq_corrupt_files > 0
            || cas.rows_spilled > 0
            || cas.rows_wal_deferred > 0
            || disk_backlog_files > 0
            || cas_table_unkeyable
            || table_setup_pending
            || overlay_dropped_mid_window
            || breaker_tripped
            || today_audit_anomaly
            || (cas.window_active && window_packets == 0)
            || persistence_shortfall;
        let mut detail = format!(
            "this window {} · stocks {} · index values {} · index names {} · market-order flags {} · saved {}",
            group_digits(window_packets),
            group_digits(cas.stock_packets),
            group_digits(cas.index_id_packets),
            group_digits(cas.index_name_packets),
            group_digits(cas.ato_market_order_packets),
            group_digits(cas.rows_encoded),
        );
        if cas.rows_spilled > 0 {
            detail.push_str(&format!(
                " · queued for replay {}",
                group_digits(cas.rows_spilled)
            ));
        }
        if cas.rows_wal_deferred > 0 {
            detail.push_str(&format!(
                " · deferred to replay log {}",
                group_digits(cas.rows_wal_deferred)
            ));
        }
        if cas.dlq_rescued > 0 {
            detail.push_str(&format!(
                " · rescued to fallback {} (replayed {})",
                group_digits(cas.dlq_rescued),
                group_digits(cas.dlq_replayed)
            ));
        }
        if disk_backlog_files > 0 {
            detail.push_str(&format!(
                " · {} file(s) waiting on disk ({})",
                group_digits(disk_backlog_files),
                human_bytes(disk_backlog_bytes as f64)
            ));
        }
        if cas.dlq_corrupt_files > 0 {
            detail.push_str(&format!(
                " · {} quarantined fallback file(s) ({})",
                group_digits(cas.dlq_corrupt_files),
                human_bytes(cas.dlq_corrupt_bytes as f64)
            ));
        }
        if total_dropped > 0 {
            detail.push_str(&format!(
                " · dropped {} invalid",
                group_digits(total_dropped)
            ));
        }
        if cas.rows_encode_failed > 0 {
            detail.push_str(&format!(
                " · {} encode errors",
                group_digits(cas.rows_encode_failed)
            ));
        }
        if cas.non_finite_aux_fields > 0 {
            detail.push_str(&format!(
                " · {} non-finite book/ref fields",
                group_digits(cas.non_finite_aux_fields)
            ));
        }
        if today_audit_anomaly {
            detail.push_str(&format!(" · audit verdict {}", cas.last_audit_verdict));
        }
        if persistence_shortfall {
            detail.push_str(&format!(" · {} unsaved", group_digits(unsaved)));
        }
        Tile::new(
            "Closing auction packets",
            group_digits(total),
            if needs_attention {
                Light::Amber
            } else {
                Light::Green
            },
        )
        .with_detail(detail)
    } else if disk_backlog_files > 0
        || cas.dlq_corrupt_files > 0
        || cas.rows_encode_failed > 0
        || cas.non_finite_aux_fields > 0
        || today_audit_anomaly
        || total_dropped > 0
        || cas.rows_spilled > 0
        || cas.rows_wal_deferred > 0
        || cas.dlq_rescued > 0
    {
        let mut detail = "0 live snapshots since start-up".to_string();
        if disk_backlog_files > 0 {
            detail.push_str(&format!(
                " · {} file(s) waiting on disk ({}) for automatic replay",
                group_digits(disk_backlog_files),
                human_bytes(disk_backlog_bytes as f64)
            ));
        }
        if cas.dlq_corrupt_files > 0 {
            detail.push_str(&format!(
                " · {} quarantined fallback file(s) ({})",
                group_digits(cas.dlq_corrupt_files),
                human_bytes(cas.dlq_corrupt_bytes as f64)
            ));
        }
        if cas.rows_spilled > 0 {
            detail.push_str(&format!(
                " · queued for replay {}",
                group_digits(cas.rows_spilled)
            ));
        }
        if cas.rows_wal_deferred > 0 {
            detail.push_str(&format!(
                " · deferred to replay log {}",
                group_digits(cas.rows_wal_deferred)
            ));
        }
        if cas.dlq_rescued > 0 {
            detail.push_str(&format!(
                " · rescued to fallback {} (replayed {})",
                group_digits(cas.dlq_rescued),
                group_digits(cas.dlq_replayed)
            ));
        }
        if total_dropped > 0 {
            detail.push_str(&format!(
                " · dropped {} invalid",
                group_digits(total_dropped)
            ));
        }
        if cas.rows_encode_failed > 0 {
            detail.push_str(&format!(
                " · {} encode errors",
                group_digits(cas.rows_encode_failed)
            ));
        }
        if cas.non_finite_aux_fields > 0 {
            detail.push_str(&format!(
                " · {} non-finite book/ref fields",
                group_digits(cas.non_finite_aux_fields)
            ));
        }
        if today_audit_anomaly {
            detail.push_str(&format!(" · audit verdict {}", cas.last_audit_verdict));
        }
        Tile::new("Closing auction packets", "0", Light::Amber).with_detail(detail)
    } else if cas.window_active {
        Tile::new("Closing auction packets", "0", Light::Amber)
            .with_detail("0 closing auction packets received during active window")
    } else {
        Tile::new("Closing auction packets", "0", Light::Grey)
            .with_detail("no closing auction snapshots captured since start-up")
    };
    Section {
        title: "Closing auction (CAS)",
        note: "Indicative closing auction snapshots stored in a dedicated table, kept separate from executed trades and candles."
            .to_string(),
        tiles: vec![state_tile, packets_tile],
    }
}

/// Plain-English name of each step.
pub(crate) const fn stage_label(stage: Stage) -> &'static str {
    match stage {
        Stage::SocketToWal => "Receiving a frame and handing it off",
        Stage::RingDwell => "Receipt to taking a frame for processing",
        Stage::MainRuntimeLag => "Main engine timer wake-up (diagnostic)",
        Stage::ReaderRuntimeLag => "Socket reader timer wake-up (diagnostic)",
        Stage::DrainMainFrame => "Processing one main-feed frame",
        Stage::ReceiptToFold => "Receipt to finishing one live main-feed frame",
        Stage::MetricsUpkeep => "Metrics housekeeping run (diagnostic)",
        Stage::DrainMainTick => "Processing one main-feed tick (average within its frame)",
        Stage::DrainFramePost => "Work after a frame (hand-offs and upkeep)",
        // 2026-11-16: one per non-frame arm of the frame drain; a queued
        // frame waits for the whole arm.
        Stage::DrainArmFlush => "Feed processor: 500 ms hand-off run (diagnostic)",
        Stage::DrainArmCatchup => "Feed processor: 5 s candle sweep start (diagnostic)",
        Stage::DrainArmSeed => "Feed processor: new-contract intake (diagnostic)",
        Stage::DrainArmSilence => "Feed processor: 30 s silent-contract check (diagnostic)",
        Stage::DrainArmIdle => "Feed processor: one idle-time step (diagnostic)",
        // 2026-11-17: a sampled part of the frame stage, never added to it.
        Stage::DrainInlineDepth => {
            "Order-book part of one Full tick, about 1 in 64 sampled (diagnostic)"
        }
    }
}

/// Operational stall verdict only, never a strict one-microsecond verdict.
pub(crate) fn stage_light(p99: Option<QuantileBound>, budget_nanos: u64) -> Light {
    match p99 {
        None => Light::Grey,
        Some(QuantileBound::Overflow) => Light::Red,
        // The true value is in (bound/2, bound]: certainly over when even
        // half the bound is over the budget, possibly over when only the
        // bound is.
        Some(QuantileBound::AtMost(bound)) if bound / 2 >= budget_nanos => Light::Red,
        Some(QuantileBound::AtMost(bound)) if bound > budget_nanos => Light::Amber,
        Some(QuantileBound::AtMost(_)) => Light::Green,
    }
}

fn bound_text(bound: QuantileBound) -> String {
    match bound {
        QuantileBound::AtMost(n) => format!("at most {}", human_nanos(n)),
        QuantileBound::Overflow => "over 68 s".to_string(),
    }
}

fn speed_section(
    stages: &[StageFigures; ALL_STAGES.len()],
    exporter: Option<&ExporterReadings>,
) -> Section {
    let tiles = stages
        .iter()
        .map(|fig| {
            let label = stage_label(fig.stage);
            let budget = fig.stage.stall_budget_nanos();
            if !stage_samples_valid(fig) {
                return Tile::new(label, "UNKNOWN — no consistent samples", Light::Grey)
                    .with_detail(format!(
                        "operational stall budget {} nanoseconds",
                        group_digits(budget)
                    ));
            }
            let Some(q) = stage_quantiles(&fig.buckets) else {
                return Tile::new(label, "no samples yet", Light::Grey).with_detail(format!(
                    "operational stall budget {} nanoseconds",
                    group_digits(budget)
                ));
            };
            let mean = fig.sum_nanos.checked_div(fig.count).unwrap_or(0);
            let worst_75s = exporter
                .and_then(|e| e.stage_max_75s[fig.stage as usize])
                .map_or_else(
                    || "published 75-second maximum unavailable".to_string(),
                    |n| {
                        format!(
                            "published 75-second maximum {}; freshness unknown",
                            human_nanos(n)
                        )
                    },
                );
            Tile::new(
                label,
                format!("99% {}", bound_text(q.p99)),
                stage_light(Some(q.p99), budget),
            )
            .with_detail(format!(
                "half {} · average {} · stall budget {} · {} of {} over the stall budget · {}",
                bound_text(q.p50),
                human_nanos(mean),
                human_nanos(budget),
                group_digits(fig.over_budget),
                group_digits(fig.count),
                worst_75s,
            ))
        })
        .collect();
    Section {
        title: "Operational stall budgets — since process start",
        note: "These colours compare p99 bucket bounds with broad stall budgets, not \
               the strict one-microsecond target. Runtime delays, metrics upkeep and the feed processor's timer and idle runs are diagnostics. \
               Ring dwell starts before the write-ahead log handoff and overlaps receive time. \
               Receipt-to-fold overlaps earlier frame stages, and later frames' ring dwell \
               and receipt-to-fold include the time an earlier frame spent in work after a \
               frame (drain_frame_post); durations must not be added. \
               The sampled order-book part of a Full tick (drain_inline_depth) is \
               already inside the frame and tick stages. \
               The published 75-second maximum has no publication timestamp here. \
               Neither window is a session verdict."
            .to_string(),
        tiles,
    }
}

/// A relaxed snapshot must at least have a nonempty, consistent denominator.
fn stage_samples_valid(fig: &StageFigures) -> bool {
    fig.count > 0
        && fig
            .buckets
            .iter()
            .try_fold(0u64, |sum, n| sum.checked_add(*n))
            == Some(fig.count)
}

/// The current producers cannot establish a fresh, dated strict-target result.
/// Expose the observed populations without inventing sample timestamps, interval
/// boundaries, a request date, or whole-session coverage. No strict PASS path is
/// enabled by a small lifetime bucket, a 75-second max, or a capacity verdict.
fn strict_target_section(stages: &[StageFigures; ALL_STAGES.len()]) -> Section {
    let tiles = stages.iter().filter_map(|fig| {
        let unit = match fig.stage {
            Stage::SocketToWal => "received frame, all endpoints; includes refused handoffs. An accepted frame enters the writer's memory queue. A frame can survive a process crash once the writer flushes it to the operating system.",
            Stage::RingDwell => "live-drained frame, all endpoints. From receipt before the write-ahead log handoff to the drain after dequeue and reservation release. Includes reader work before enqueue. Ring-refused frames have no sample.",
            Stage::DrainMainFrame => "main-feed frame; decode/fold/append combined",
            Stage::ReceiptToFold => "live main-feed frame; overlaps earlier stages; ring-refused frames excluded",
            Stage::DrainMainTick => "main-feed tick; the frame's decode/fold/append time over its ticks (per-tick average within each frame)",
            Stage::DrainFramePost => "received frame, all endpoints; the frame arm's work after the fold (size-trigger and depth hand-offs, upkeep), plus a depth frame's own handling; not in this frame's other stages; later frames' ring_dwell and receipt_to_fold include the wait it causes; do not add them",
            Stage::MainRuntimeLag | Stage::ReaderRuntimeLag | Stage::MetricsUpkeep => return None,
            // 2026-11-16: a drain arm is not a per-tick step; diagnostic only.
            Stage::DrainArmFlush
            | Stage::DrainArmCatchup
            | Stage::DrainArmSeed
            | Stage::DrainArmSilence
            | Stage::DrainArmIdle => return None,
            // 2026-11-17: a sampled sub-step already inside the frame stage;
            // diagnostic only, never a strict verdict on its own.
            Stage::DrainInlineDepth => return None,
        };
        let (bound, recorded_failure) = if stage_samples_valid(fig) {
            match stage_quantiles(&fig.buckets).map(|q| q.p99) {
                Some(QuantileBound::AtMost(n)) if n / 2 >= STRICT_TICK_TARGET_NANOS => (
                    format!("recorded lifetime p99 FAIL: above {} and at most {} nanoseconds", group_digits(n / 2), group_digits(n)), true,
                ),
                Some(QuantileBound::AtMost(n)) => (
                    format!("recorded lifetime p99 UNKNOWN: upper bound {} nanoseconds straddles the strict target", group_digits(n)), false,
                ),
                Some(QuantileBound::Overflow) => ("recorded lifetime p99 FAIL: exceeds the histogram range".to_string(), true),
                None => ("p99 unavailable".to_string(), false),
            }
        } else {
            ("p99 unavailable: zero or inconsistent samples".to_string(), false)
        };
        let (value, status) = if recorded_failure {
            ("LIFETIME FAIL · session UNKNOWN", Light::Red)
        } else {
            ("UNKNOWN", Light::Grey)
        };
        Some(Tile::new(stage_label(fig.stage), value, status).with_detail(format!(
            "{} samples · unit: {unit} · window: since process start (exact interval unavailable) · last sample: unknown · session result UNKNOWN · {bound}",
            group_digits(fig.count),
        )))
    }).collect();
    Section {
        title: "Strict target evidence — session UNKNOWN",
        note: format!(
            "Target: p99 below {} nanoseconds. The first bucket includes 1,024 nanoseconds. \
             Sample freshness and dated interval/session coverage are unavailable. \
             These lifetime frame observations are not Monday proof or every-stage proof.",
            group_digits(STRICT_TICK_TARGET_NANOS),
        ),
        tiles,
    }
}

/// Which tick table a per-minute count reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TickTable {
    /// `ticks`: packets that carried a new trade.
    Trades,
    /// `tick_quotes`: packets whose trade time was older than their arrival.
    RepeatQuotes,
}

impl TickTable {
    const fn table_name(self) -> &'static str {
        match self {
            Self::Trades => "ticks",
            Self::RepeatQuotes => "tick_quotes",
        }
    }
}

/// `SELECT ts, count()` per minute over the last [`TICK_WINDOW_MINUTES`] FULL
/// minutes. Both tables store IST wall time in `ts`, so the window is built
/// from the IST clock. The minute still filling is excluded.
pub(crate) fn ticks_per_minute_sql(table: TickTable, ist_now: i64) -> String {
    let (start, end) = tick_window(ist_now);
    format!(
        "SELECT ts, count() FROM {} WHERE ts >= '{}' AND ts < '{}' SAMPLE BY 1m ALIGN TO CALENDAR",
        table.table_name(),
        ist_literal(start),
        ist_literal(end),
    )
}

/// `[start, end)` of the tick window, in IST epoch seconds; `end` is the start
/// of the current minute.
pub(crate) fn tick_window(ist_now: i64) -> (i64, i64) {
    let end = ist_now.div_euclid(SECS_PER_MINUTE) * SECS_PER_MINUTE;
    (end - TICK_WINDOW_MINUTES * SECS_PER_MINUTE, end)
}

/// The newest daily tick-accounting rows of the last
/// [`CONSERVATION_LOOKBACK_DAYS`] days.
pub(crate) fn conservation_sql(ist_now: i64) -> String {
    format!(
        "SELECT trading_date_ist, feed, verdict, reason, accepted_rows, db_tick_rows, \
         not_landed_rows, shortfall, ts, count_reads FROM tick_conservation_audit WHERE ts >= '{}' \
         ORDER BY ts DESC LIMIT {CONSERVATION_ROWS}",
        ist_literal(ist_now - CONSERVATION_LOOKBACK_DAYS * SECS_PER_DAY),
    )
}

/// Connection gaps since the active session day's IST midnight: how many and
/// how long in total, the quiet time before each hang-up included. Uses
/// [`tickvault_common::session_window::archive_session_day`] so the
/// `00:00–00:35` IST post-MCX closeout still reads the ending trading day.
pub(crate) fn feed_gaps_sql(ist_now: i64) -> String {
    let literal = chrono::DateTime::from_timestamp(ist_now, 0).map_or_else(
        || ist_literal(ist_now.div_euclid(SECS_PER_DAY) * SECS_PER_DAY),
        |dt| {
            let ist_sod = u32::try_from(ist_now.rem_euclid(SECS_PER_DAY)).unwrap_or(0);
            let session_day =
                tickvault_common::session_window::archive_session_day(dt.date_naive(), ist_sod);
            format!("{}T00:00:00.000000Z", session_day.format("%Y-%m-%d"))
        },
    );
    format!(
        "SELECT count(), sum(down_secs + coalesce(silent_secs, 0)) FROM feed_gap_audit \
         WHERE ts >= '{literal}'"
    )
}

/// Lists the per-minute table's columns; errors with "does not exist" when the
/// table has not been created yet.
pub(crate) fn minute_table_columns_sql() -> String {
    format!("SELECT \"column\", designated FROM table_columns('{MINUTE_TABLE}')")
}

/// The newest rows of the per-minute table inside its lookback window,
/// filtered on its designated timestamp column.
pub(crate) fn minute_table_rows_sql(designated: &str, ist_now: i64) -> String {
    format!(
        "SELECT * FROM {MINUTE_TABLE} WHERE {designated} >= '{}' ORDER BY {designated} DESC \
         LIMIT {MINUTE_TABLE_ROWS}",
        ist_literal(ist_now - MINUTE_TABLE_LOOKBACK_HOURS * SECS_PER_HOUR),
    )
}

/// True for a plain column name (letters, digits, underscore), so a name
/// read back from the database can be put into a query safely.
pub(crate) fn is_plain_identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= CELL_MAX_CHARS
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Per-minute counts for the tick window, oldest first; a minute with no row
/// is 0. `None` when the rows cannot be read.
pub(crate) fn minute_counts(outcome: &QueryOutcome, ist_now: i64) -> Option<Vec<u64>> {
    let QueryOutcome::Rows { rows, .. } = outcome else {
        return None;
    };
    let (start, _) = tick_window(ist_now);
    let mut counts = vec![0u64; usize::try_from(TICK_WINDOW_MINUTES).unwrap_or(0)];
    for row in rows {
        let ts = row.first().and_then(Value::as_str).and_then(parse_ts_secs);
        let count = row.get(1).and_then(Value::as_u64);
        if let (Some(ts), Some(count)) = (ts, count) {
            let minute = (ts - start).div_euclid(SECS_PER_MINUTE);
            if let Some(slot) = usize::try_from(minute).ok().and_then(|i| counts.get_mut(i)) {
                *slot = slot.saturating_add(count);
            }
        }
    }
    Some(counts)
}

/// Start of IST day `ist_now` falls in, plus `secs_of_day`.
fn ist_day_at(ist_now: i64, secs_of_day: i64) -> i64 {
    ist_now.div_euclid(SECS_PER_DAY) * SECS_PER_DAY + secs_of_day
}

/// True when `ist_secs` falls inside `[start, end)` (IST seconds of day) on
/// its IST calendar day.
fn in_ist_window(ist_secs: i64, start: u32, end: u32) -> bool {
    let open = ist_day_at(ist_secs, i64::from(start));
    let close = ist_day_at(ist_secs, i64::from(end));
    (open..close).contains(&ist_secs)
}

/// Resolves `(own_session, extra_session)` in IST seconds of day for
/// `ist_secs`:
/// - When the calendar says the day has its own replacement session
///   (`own_session_on_ist_day` / `TradingCalendar::own_session_secs` is
///   `Some`), returns `(Some(active_window), None)` so ordinary 09:15..15:45
///   hours are replaced (honoring drill breaks via `special_window_in_force`).
/// - When `own_session` is `None` (regular trading day, full weekend day, or
///   no calendar), returns `(None, special)` so ordinary hours stay active
///   OR'd with any extra evening/special Muhurat window on that day.
fn muhurat_session_for_ist_secs_with_calendar(
    ist_secs: i64,
    calendar: Option<&tickvault_common::trading_calendar::TradingCalendar>,
) -> (Option<(u32, u32)>, Option<(u32, u32)>) {
    let Some(date) = chrono::DateTime::from_timestamp(ist_secs, 0).map(|dt| dt.date_naive()) else {
        return (None, None);
    };
    let Ok(sod) = u32::try_from(ist_secs.rem_euclid(SECS_PER_DAY)) else {
        return (None, None);
    };
    let (own, special) = match calendar {
        Some(cal) => (
            cal.own_session_secs(date),
            cal.special_window_in_force(date, sod)
                .or_else(|| cal.muhurat_session_secs(date)),
        ),
        None => (
            u32::try_from(ist_secs.div_euclid(SECS_PER_DAY))
                .ok()
                .and_then(tickvault_common::market_hours::own_session_on_ist_day),
            tickvault_common::market_hours::installed_special_window_in_force(date, sod)
                .or_else(|| tickvault_common::market_hours::installed_muhurat_session_secs(date)),
        ),
    };
    if let Some((own_start, own_end)) = own {
        (Some(special.unwrap_or((own_start, own_end))), None)
    } else {
        (None, special)
    }
}

/// Active Muhurat or special session schedule `(own_session, extra_session)`
/// in IST seconds of day for `ist_secs`, from the installed calendar.
fn muhurat_session_for_ist_secs(ist_secs: i64) -> (Option<(u32, u32)>, Option<(u32, u32)>) {
    muhurat_session_for_ist_secs_with_calendar(ist_secs, None)
}

/// Pure Muhurat-aware core of [`in_continuous_trading`]. When `own_session` is
/// `Some((start, end))` (IST seconds of day, end exclusive), judges against
/// that replacement window instead of ordinary 09:15..15:45 hours. When
/// `own_session` is `None` (a regular trading day), keeps ordinary 09:15..15:45
/// hours AND ORs them with any `extra_muhurat` evening/special session window.
// TEST-EXEMPT: tested by test_wave42_regular_trading_day_with_evening_muhurat_keeps_both_windows
pub(crate) fn in_continuous_trading_with_muhurat(
    minute_start: i64,
    own_session: Option<(u32, u32)>,
    extra_muhurat: Option<(u32, u32)>,
) -> bool {
    if let Some((start, end)) = own_session {
        return in_ist_window(minute_start, start, end);
    }
    let open = ist_day_at(
        minute_start,
        tickvault_common::constants::MARKET_OPEN_IST_NANOS / NANOS_PER_SEC,
    );
    let close = ist_day_at(minute_start, CONTINUOUS_TRADING_CLOSE_SECS_OF_DAY_IST);
    (open..close).contains(&minute_start)
        || extra_muhurat.is_some_and(|(start, end)| in_ist_window(minute_start, start, end))
}

/// True for a minute that starts inside continuous trading: 09:15 to 15:45 on
/// regular days (OR any extra evening Muhurat session on that day), or the
/// configured own Muhurat/special session window when it replaces ordinary
/// hours. Outside it (the pre-open, after the close) trades are not expected
/// every minute, so no verdict is given.
pub(crate) fn in_continuous_trading(minute_start: i64) -> bool {
    let (own, extra) = muhurat_session_for_ist_secs(minute_start);
    in_continuous_trading_with_muhurat(minute_start, own, extra)
}

/// Pure core of [`in_mcx_session_with_own`] taking `mcx_enabled` explicitly so
/// unit tests exercise both MCX-enabled and MCX-paused paths without racing on
/// the process-wide atomic.
fn in_mcx_session_with_own_flag(
    ist_secs: i64,
    own_session: Option<(u32, u32)>,
    mcx_enabled: bool,
) -> bool {
    if !mcx_enabled || own_session.is_some() {
        return false;
    }
    let Some(date) = chrono::DateTime::from_timestamp(ist_secs, 0).map(|dt| dt.date_naive()) else {
        return false;
    };
    if matches!(
        chrono::Datelike::weekday(&date),
        chrono::Weekday::Sat | chrono::Weekday::Sun
    ) {
        return false;
    }
    let close = tickvault_common::session_window::mcx_close_secs_of_day_ist(date);
    in_ist_window(ist_secs, CONTINUOUS_TRADING_OPEN_SECS_OF_DAY_IST, close)
}

/// Pure Muhurat-aware core of [`in_mcx_session`]. When `own_session` is `Some`
/// (e.g., Sunday Diwali Muhurat replacement session) or `date` is a weekend
/// (e.g., Union Budget Saturday `SpecialDayKind::FullDay`, when US COMEX/NYMEX
/// is closed so MCX does not run past 15:45 IST), ordinary weekday MCX hours do
/// not apply; otherwise returns `true` across
/// `[CONTINUOUS_TRADING_OPEN_SECS_OF_DAY_IST, mcx_close_secs_of_day_ist(date))`
/// (`09:15–23:30` US-DST summer / `09:15–23:55` winter IST).
pub(crate) fn in_mcx_session_with_own(ist_secs: i64, own_session: Option<(u32, u32)>) -> bool {
    in_mcx_session_with_own_flag(
        ist_secs,
        own_session,
        tickvault_common::market_hours::mcx_subscription_enabled(),
    )
}

/// True inside weekday MCX continuous commodity trading verdicts (`09:15`
/// through `mcx_close_secs_of_day_ist(date)`) unless a replacement own session
/// applies.
pub(crate) fn in_mcx_session(ist_secs: i64) -> bool {
    let (own, _) = muhurat_session_for_ist_secs(ist_secs);
    in_mcx_session_with_own(ist_secs, own)
}

/// True while either NSE/BSE continuous trading OR MCX commodity trading is live.
pub(crate) fn in_any_live_session(ist_secs: i64) -> bool {
    in_continuous_trading(ist_secs) || in_mcx_session(ist_secs)
}

/// Pure Muhurat-aware core of [`every_socket_due`]. When `own_session` is
/// `Some((start, end))`, every main-feed socket is expected across that
/// replacement window; on regular days (`own_session == None`), 09:15 to 15:30
/// IST OR any `extra_muhurat` evening/special session window.
// TEST-EXEMPT: tested by test_wave42_regular_trading_day_with_evening_muhurat_keeps_both_windows
pub(crate) fn every_socket_due_with_muhurat(
    ist_now: i64,
    own_session: Option<(u32, u32)>,
    extra_muhurat: Option<(u32, u32)>,
) -> bool {
    if let Some((start, end)) = own_session {
        return in_ist_window(ist_now, start, end);
    }
    let in_regular = in_continuous_trading_with_muhurat(ist_now, None, None)
        && ist_now < ist_day_at(ist_now, EVERY_SOCKET_DUE_UNTIL_SECS_OF_DAY_IST);
    in_regular || extra_muhurat.is_some_and(|(start, end)| in_ist_window(ist_now, start, end))
}

/// True while every main-feed socket should be delivering: 09:15 to 15:30 on
/// regular days (OR any extra evening Muhurat session), or the configured own
/// Muhurat/special session window.
pub(crate) fn every_socket_due(ist_now: i64) -> bool {
    let (own, extra) = muhurat_session_for_ist_secs(ist_now);
    every_socket_due_with_muhurat(ist_now, own, extra)
}

/// The verdict on the trade counts. Grey when the counts are unreadable, the
/// market is closed, or the last full minute is outside live NSE/MCX trading.
/// Red when the last full minute holds no trade while the database is caught
/// up (so the rows would be readable); amber when it holds none while the
/// database is behind or its backlog is unknown, or when an earlier minute of
/// live trading holds none; else green.
pub(crate) fn ticks_light(
    market_open: bool,
    counts: Option<&[u64]>,
    ist_now: i64,
    database_caught_up: bool,
) -> Light {
    let Some(counts) = counts else {
        return Light::Grey;
    };
    let (start, end) = tick_window(ist_now);
    if !market_open || !in_any_live_session(end - SECS_PER_MINUTE) {
        return Light::Grey;
    }
    if counts.last().copied().unwrap_or(0) == 0 {
        return if database_caught_up {
            Light::Red
        } else {
            Light::Amber
        };
    }
    let quiet_in_session = counts.iter().enumerate().any(|(i, n)| {
        let minute_start = start + i64::try_from(i).unwrap_or(0) * SECS_PER_MINUTE;
        *n == 0 && in_any_live_session(minute_start)
    });
    if quiet_in_session {
        Light::Amber
    } else {
        Light::Green
    }
}

/// Whether late quotes are left out of the database today: `start` is the
/// first IST day they are, `None` while they are stored. Uses the `07:30 IST`
/// session-day rollover so `00:00:00..07:29:59 D+1` stays on session day `D`.
/// Pure.
#[must_use]
pub fn late_quotes_in_raw_only(start: Option<chrono::NaiveDate>, ist_now: i64) -> bool {
    use chrono::Timelike;
    let today = chrono::DateTime::from_timestamp(ist_now, 0).map(|dt| {
        tickvault_common::session_window::archive_session_day_0730(
            dt.date_naive(),
            dt.num_seconds_from_midnight(),
        )
    });
    start.is_some_and(|from| today.is_some_and(|day| from <= day))
}

fn ticks_section(inputs: &Inputs) -> Section {
    let trades = minute_counts(&inputs.ticks, inputs.ist_now);
    let quotes = minute_counts(&inputs.quotes, inputs.ist_now);
    let light = ticks_light(
        inputs.market_open,
        trades.as_deref(),
        inputs.ist_now,
        database_caught_up(inputs),
    );
    let mut tiles = Vec::with_capacity(3);
    match trades.as_deref() {
        Some(counts) => {
            let last = counts.last().copied().unwrap_or(0);
            let total: u64 = counts.iter().sum();
            let quiet = counts.iter().filter(|n| **n == 0).count();
            let average = total / u64::try_from(counts.len().max(1)).unwrap_or(1);
            tiles.push(Tile::new(
                "Trades readable in the database, last full minute",
                group_digits(last),
                light,
            ));
            tiles.push(
                Tile::new(
                    "Trades readable in the database, 15-minute average per minute",
                    group_digits(average),
                    light,
                )
                .with_detail(format!(
                    "{} in 15 minutes · {quiet} minute(s) with none",
                    group_digits(total)
                )),
            );
        }
        None => tiles.push(
            Tile::new(
                "Trades readable in the database",
                "could not read",
                Light::Grey,
            )
            .with_detail(outcome_reason(&inputs.ticks)),
        ),
    }
    match quotes.as_deref() {
        counts if inputs.late_quotes_in_raw_only => tiles.push(
            Tile::new(
                "Late quotes, last full minute",
                "kept in the raw recording",
                Light::Grey,
            )
            .with_detail(format!(
                "not written to the database a second time; the few the recording could not \
                 vouch for are stored here ({} in the last 15 minutes)",
                counts.map_or_else(
                    || "could not read how many".to_owned(),
                    |c| group_digits(c.iter().sum())
                )
            )),
        ),
        Some(counts) => tiles.push(
            Tile::new(
                "Late quotes readable in the database, last full minute",
                group_digits(counts.last().copied().unwrap_or(0)),
                Light::Grey,
            )
            .with_detail("packets whose trade was older than their arrival; no verdict"),
        ),
        None => tiles.push(
            Tile::new(
                "Late quotes readable in the database",
                "could not read",
                Light::Grey,
            )
            .with_detail(outcome_reason(&inputs.quotes)),
        ),
    }
    let note = "The last 15 full minutes, judged during live trading (09:15 to 23:30/23:55 IST). \
                Red: no trade in the last minute while the database is caught up. Amber: none \
                while the database is behind, or some earlier minute had none. Grey: no verdict.";
    Section {
        title: "Ticks saved per minute",
        note: note.to_string(),
        tiles,
    }
}

/// Historical writers stored covered shortfalls as `match`; the audit reason
/// and the two row counts distinguish those records from exact count parity.
fn conservation_result(
    verdict: &str,
    reason: &str,
    accepted: Option<i64>,
    database: Option<i64>,
    shortfall: Option<i64>,
) -> (&'static str, Light) {
    match (verdict, reason) {
        ("match" | "unverified", "within_counted_losses") => {
            ("database shortfall still unverified", Light::Amber)
        }
        ("match", "exact" | "exact_with_archive")
            if accepted.is_some_and(|n| n > 0) && accepted == database && shortfall == Some(0) =>
        {
            ("row counts agree", Light::Green)
        }
        ("unverified", "archived_partition") => {
            ("archive verified, full count unknown", Light::Amber)
        }
        ("unverified", "archive_coverage_unknown") => ("archive status unknown", Light::Amber),
        ("unverified", "destination_wal_unverified") => {
            ("database write progress unconfirmed", Light::Amber)
        }
        ("unverified", "admissions_changed") => {
            ("new writes arrived during the count", Light::Amber)
        }
        ("match" | "unverified", _) => ("count agreement unverified", Light::Amber),
        ("partial", _) => ("partial session counts", Light::Amber),
        ("mismatch", "extra_db_rows") => ("more live rows than accepted writes", Light::Red),
        ("mismatch", "unexplained_shortfall") => {
            ("fewer live rows than accepted writes", Light::Red)
        }
        ("mismatch", _) => ("row counts differ", Light::Red),
        _ => ("unknown result", Light::Grey),
    }
}

/// How old the newest daily tick check is. Green within
/// [`CONSERVATION_STALE_DAYS`] days, amber older (a check went missing, so the
/// older green rows below it say nothing about the last trading days), amber
/// on a future trading day, and grey when its day cannot be read. `rows`
/// come newest first.
pub(crate) fn conservation_freshness_tile(
    columns: &[String],
    rows: &[Vec<Value>],
    ist_now: i64,
) -> Tile {
    const LABEL: &str = "Newest daily tick check";
    let newest = rows
        .first()
        .and_then(|row| column_value(columns, row, "trading_date_ist"))
        .and_then(Value::as_str)
        .and_then(parse_ts_secs);
    match newest {
        None => Tile::new(LABEL, "unknown day", Light::Grey),
        Some(day) => {
            let age_days = ist_now.div_euclid(SECS_PER_DAY) - day.div_euclid(SECS_PER_DAY);
            let value = match age_days {
                ..0 => {
                    return Tile::new(LABEL, "future trading date", Light::Amber)
                        .with_detail("check the recorded trading date and the system clock");
                }
                0 => "today".to_string(),
                1 => "1 day ago".to_string(),
                d => format!("{d} days ago"),
            };
            if age_days <= CONSERVATION_STALE_DAYS {
                Tile::new(LABEL, value, Light::Green)
            } else {
                Tile::new(LABEL, value, Light::Amber).with_detail(
                    "a daily check may be missing; a long holiday stretch can also do this",
                )
            }
        }
    }
}

/// Resolves `(trading_date_ist, feed)` column indices once so [`superseded`]
/// runs in O(at) with zero `String` allocations.
fn conservation_key_columns(columns: &[String]) -> Option<(usize, usize)> {
    let date_col = columns.iter().position(|c| c == "trading_date_ist")?;
    let feed_col = columns.iter().position(|c| c == "feed")?;
    Some((date_col, feed_col))
}

/// Whether a row before `rows[at]` (newest first) is about the same day and
/// feed: a day the database could not answer for is counted again the same
/// evening, and only its newest row is shown. O(at) with zero allocations,
/// borrowing `&str` cells via pre-resolved column indices.
fn superseded(key_cols: Option<(usize, usize)>, rows: &[Vec<Value>], at: usize) -> bool {
    fn row_key(row: &[Value], date_col: usize, feed_col: usize) -> Option<(&str, &str)> {
        Some((row.get(date_col)?.as_str()?, row.get(feed_col)?.as_str()?))
    }
    let Some((date_col, feed_col)) = key_cols else {
        return false;
    };
    let Some(own) = rows
        .get(at)
        .and_then(|row| row_key(row, date_col, feed_col))
    else {
        return false;
    };
    rows[..at]
        .iter()
        .any(|row| row_key(row, date_col, feed_col) == Some(own))
}

fn conservation_section(outcome: &QueryOutcome, ist_now: i64) -> Section {
    let tiles = match outcome {
        QueryOutcome::Rows { columns, rows } if !rows.is_empty() => {
            let key_cols = conservation_key_columns(columns);
            std::iter::once(conservation_freshness_tile(columns, rows, ist_now))
                .chain(rows.iter().enumerate()
                    .filter(|(at, _)| !superseded(key_cols, rows, *at))
                    .map(|(_, row)| {
                    let cell = |name: &str| column_value(columns, row, name);
                    let verdict = cell("verdict").and_then(Value::as_str).unwrap_or("");
                    let day = cell("trading_date_ist")
                        .and_then(Value::as_str)
                        .map_or("unknown day", |d| d.get(..10).unwrap_or(d));
                    let feed = cell("feed").and_then(Value::as_str).unwrap_or("unknown");
                    let reason = cell("reason").and_then(Value::as_str).unwrap_or("unknown");
                    let count = |name| cell(name).and_then(Value::as_i64).filter(|n| *n >= 0);
                    let accepted = count("accepted_rows");
                    let database = count("db_tick_rows");
                    // The writer uses zero as a placeholder for an unreadable count.
                    let shortfall = database.and_then(|_| cell("shortfall")?.as_i64());
                    let (value, status) = conservation_result(verdict, reason, accepted, database, shortfall);
                    // This table stores IST wall time in its designated timestamp.
                    let checked = cell("ts")
                        .and_then(Value::as_str)
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map_or_else(|| "unknown".to_string(), |ts| ts.format("%Y-%m-%d %H:%M:%S%.6f IST").to_string());
                    let number = |value: Option<i64>| value.map_or_else(|| "unknown".to_string(), format_signed);
                    Tile::new(format!("{day} · {}", short_text(feed)), value, status)
                        .with_detail(format!(
                            "accepted writes {} · rows in live trade and quote tables {} · spill, failure or deferral counter {} · difference {} · reason {} · checked {} · count reads {}",
                            number(accepted),
                            number(database),
                            number(count("not_landed_rows")),
                            number(shortfall),
                            short_text(&reason.replace('_', " ")),
                            checked,
                            number(count("count_reads")),
                        ))
                }))
                .collect()
        }
        QueryOutcome::Rows { .. } => vec![
            Tile::new("Daily tick check", "no check in 14 days", Light::Grey)
                .with_detail("the check runs after MCX close on trading days"),
        ],
        other => vec![
            Tile::new("Daily tick check", "could not read", Light::Grey)
                .with_detail(outcome_reason(other)),
        ],
    };
    Section {
        title: "Daily tick counts",
        note: "The daily check compares writes accepted by the buffer with rows visible in the live trade and quote tables. Rows already moved to the archive are added to that figure when the archive's own record can be read; when it cannot, the day stays unverified. Replaying one key can produce two accepted writes and one row. Checking individual ticks requires comparing capture keys."
            .to_string(),
        tiles,
    }
}

/// The verdict on the database's catch-up queue.
pub(crate) fn apply_lag_light(lag: u64) -> Light {
    if lag <= APPLY_LAG_GREEN_MAX {
        Light::Green
    } else if lag <= APPLY_LAG_AMBER_MAX {
        Light::Amber
    } else {
        Light::Red
    }
}

/// The verdict on bytes the frame log keeps until the database confirms them.
/// Zero is GREY, not green: the figure is measured only at start-up and after
/// each catch-up, and it does not count what a session adds in between (a
/// shed minute, a database stall), so zero cannot say nothing is kept now.
pub(crate) fn pinned_bytes_light(bytes: f64) -> Light {
    if bytes <= 0.0 {
        Light::Grey
    } else if bytes < PINNED_BYTES_RED_MIN {
        Light::Amber
    } else {
        Light::Red
    }
}

const NOT_REPORTED: &str = "not reported yet";
const COUNTERS_UNREADABLE: &str = "the app's own counters could not be read";

fn unavailable_tile(label: &str) -> Tile {
    Tile::new(label, "not available", Light::Grey).with_detail(COUNTERS_UNREADABLE)
}

/// True when the database's apply backlog is known and at its idle level, so
/// rows written a minute ago are readable now.
pub(crate) fn database_caught_up(inputs: &Inputs) -> bool {
    inputs
        .apply_lag
        .is_some_and(|lag| lag <= APPLY_LAG_GREEN_MAX)
        && inputs.suspended_tables == Some(0)
        && !database_not_answering(inputs)
}

/// The watcher's apply lag and suspended-table count, only while its reading
/// is fresh: both `None` when there is no stamp or the stamp is older than
/// [`APPLY_LAG_FRESH_MAX_SECS`]. A missing/nonpositive stamp or a clock step
/// that places it ahead of `now_unix` is unknown, never fresh. O(1).
pub(crate) fn fresh_wal_reading(
    apply_lag: Option<u64>,
    suspended_tables: Option<u64>,
    published_at_unix: Option<i64>,
    now_unix: i64,
) -> (Option<u64>, Option<u64>) {
    let fresh = published_at_unix.is_some_and(|at| {
        at > 0
            && now_unix
                .checked_sub(at)
                .and_then(|age| u64::try_from(age).ok())
                .is_some_and(|age| age <= APPLY_LAG_FRESH_MAX_SECS)
    });
    if fresh {
        (apply_lag, suspended_tables)
    } else {
        (None, None)
    }
}

/// True when every database read in this pass got no answer.
pub(crate) fn database_not_answering(inputs: &Inputs) -> bool {
    [
        &inputs.ticks,
        &inputs.quotes,
        &inputs.conservation,
        &inputs.gaps,
    ]
    .iter()
    .all(|o| **o == QueryOutcome::Unreachable)
}

/// The catch-up queue tile: read in process from the WAL watcher's last poll.
/// Grey when that reading is unknown or the database is not answering now,
/// so a reading taken before an outage is never shown green during it.
pub(crate) fn apply_lag_tile(inputs: &Inputs) -> Tile {
    const LABEL: &str = "Database catch-up queue";
    if database_not_answering(inputs) {
        return Tile::new(LABEL, "not known", Light::Grey)
            .with_detail("the database is not answering");
    }
    match (inputs.apply_lag, inputs.suspended_tables) {
        // A stopped table never applies, whatever the lag reads.
        (_, Some(n)) if n > 0 => Tile::new(
            LABEL,
            format!("{} table(s) stopped", group_digits(n)),
            Light::Red,
        )
        .with_detail("the database stopped saving to these tables"),
        (Some(lag), Some(0)) => Tile::new(
            LABEL,
            format!("{} transactions", group_digits(lag)),
            apply_lag_light(lag),
        )
        .with_detail("green up to 10, red above 500"),
        _ => Tile::new(LABEL, "not known", Light::Grey)
            .with_detail("no fresh reading from the database check"),
    }
}

fn backlog_section(inputs: &Inputs) -> Section {
    const PINNED: &str = "Kept on disk until the database confirms";
    let pinned = match inputs.exporter.as_ref() {
        None => unavailable_tile(PINNED),
        Some(e) => match e.pinned_bytes {
            Some(bytes) => Tile::new(PINNED, human_bytes(bytes), pinned_bytes_light(bytes))
                .with_detail(match e.pinned_segments {
                    Some(n) => format!(
                        "{} file(s); measured at start-up and after each catch-up, \
                         so zero has no verdict",
                        group_digits(as_count(n))
                    ),
                    None => "measured at start-up and after each catch-up, so zero has \
                             no verdict"
                        .to_string(),
                }),
            None => Tile::new(PINNED, NOT_REPORTED, Light::Grey),
        },
    };
    Section {
        title: "Backlog waiting to be saved",
        note: "Data received but not yet confirmed by the database. Zero is best.".to_string(),
        tiles: vec![
            apply_lag_tile(inputs),
            pinned,
            candle_save_delay_tile(inputs.exporter.as_ref()),
        ],
    }
}

/// How soon after they ended candles reached the database, since the app
/// started. No verdict: a quiet contract waits about four minutes on purpose,
/// in case a late price comes.
fn candle_save_delay_tile(exporter: Option<&ExporterReadings>) -> Tile {
    const LABEL: &str = "Candles saved within 5 minutes of ending";
    let Some(e) = exporter else {
        return unavailable_tile(LABEL);
    };
    let (Some(on_time), Some(late)) = (e.candles_saved_on_time, e.candles_saved_late) else {
        return Tile::new(LABEL, NOT_REPORTED, Light::Grey);
    };
    Tile::new(LABEL, group_digits(as_count(on_time)), Light::Grey).with_detail(format!(
        "{} took longer; a quiet contract waits about 4 minutes on purpose",
        group_digits(as_count(late))
    ))
}

/// The verdict on reconnects since the app started.
pub(crate) fn reconnects_light(reconnects: f64) -> Light {
    if reconnects <= 0.0 {
        Light::Green
    } else if reconnects <= RECONNECTS_AMBER_MAX {
        Light::Amber
    } else {
        Light::Red
    }
}

/// Sockets whose last frame is at most [`SIBLING_LIVE_EVIDENCE_SECS`] old (and
/// no more than [`SIBLING_FUTURE_SKEW_MS`] ahead), from the read tasks' own
/// per-socket stamps: the same "delivered in the last 10 s" evidence the
/// feed's silence checks use. A connection task in backoff delivers nothing,
/// so it is not counted. O(32 slots), no allocation.
pub(crate) fn sockets_delivering(stamps: &[i64], now_ms: i64) -> u64 {
    let window_ms = i64::try_from(SIBLING_LIVE_EVIDENCE_SECS.saturating_mul(1_000)).unwrap_or(0);
    let mut count = 0_u64;
    for stamp in stamps {
        if *stamp <= 0 {
            continue;
        }
        let age = now_ms.saturating_sub(*stamp);
        if age >= -SIBLING_FUTURE_SKEW_MS && age <= window_ms {
            count = count.saturating_add(1);
        }
    }
    count
}

/// The live socket tile: sockets that delivered data in the last 10 s. Judged
/// during live trading sessions (NSE/BSE 09:15–15:45 or weekday MCX
/// 09:15–23:30/23:55 on a session day): grey outside it or before the feed
/// reports, red when none delivered. Amber when fewer delivered than connection
/// tasks are running while `every_due` (until 15:30, when every main-feed
/// socket carries ticks every second); else green.
///
/// Honest limit: a task that exited for good leaves the running count, so a
/// permanently lost socket is not seen here (its own page covers it).
pub(crate) fn sockets_now_tile(
    judged: bool,
    every_due: bool,
    delivering: Option<u64>,
    connection_tasks: Option<u64>,
) -> Tile {
    const LABEL: &str = "Feed sockets delivering data now";
    let tasks = connection_tasks.map_or_else(String::new, |n| {
        format!("; {} connection task(s) running", group_digits(n))
    });
    match delivering {
        None => Tile::new(LABEL, NOT_REPORTED, Light::Grey),
        Some(n) if !judged => Tile::new(LABEL, group_digits(n), Light::Grey).with_detail(format!(
            "judged only during live sessions (09:15 to 23:30/23:55 IST){tasks}"
        )),
        Some(0) => Tile::new(LABEL, "0", Light::Red)
            .with_detail(format!("no socket delivered data in the last 10 s{tasks}")),
        Some(n) if every_due && connection_tasks.is_some_and(|running| n < running) => {
            Tile::new(LABEL, group_digits(n), Light::Amber).with_detail(format!(
                "not every socket delivered in the last 10 s{tasks}"
            ))
        }
        Some(n) => Tile::new(LABEL, group_digits(n), Light::Green)
            .with_detail(format!("delivered in the last 10 s{tasks}")),
    }
}

fn connections_section(inputs: &Inputs) -> Section {
    const RECONNECTS: &str = "Socket reconnects since the app started";
    const GAPS: &str = "Connection gaps closed today";
    let mut tiles = Vec::with_capacity(3);
    tiles.push(sockets_now_tile(
        inputs.market_open && in_any_live_session(inputs.ist_now),
        every_socket_due(inputs.ist_now),
        inputs.sockets_delivering,
        inputs.connection_tasks,
    ));
    tiles.push(match inputs.exporter.as_ref() {
        None => unavailable_tile(RECONNECTS),
        Some(e) => match e.reconnects {
            Some(n) => Tile::new(RECONNECTS, group_digits(as_count(n)), reconnects_light(n)),
            // Absent also when the feed never dialled, so no verdict.
            None => Tile::new(RECONNECTS, NOT_REPORTED, Light::Grey),
        },
    });
    tiles.push(match &inputs.gaps {
        QueryOutcome::Rows { rows, .. } => {
            let first = rows.first();
            let count = first
                .and_then(|r| r.first())
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let down = first
                .and_then(|r| r.get(1))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            // A gap is written when it closes, so 0 here says nothing about a
            // socket that is down right now: no verdict on 0.
            Tile::new(
                GAPS,
                group_digits(count),
                if count == 0 {
                    Light::Grey
                } else {
                    Light::Amber
                },
            )
            .with_detail(format!(
                "{} down in total; a gap still open is not counted",
                human_secs(down)
            ))
        }
        other => Tile::new(GAPS, "could not read", Light::Grey).with_detail(outcome_reason(other)),
    });
    Section {
        title: "Connections",
        note: "Each gap is a socket that dropped and came back.".to_string(),
        tiles,
    }
}

fn overflow_section(exporter: Option<&ExporterReadings>) -> Section {
    let tiles = match exporter {
        None => vec![
            unavailable_tile("Candle overflow files on disk"),
            unavailable_tile("Candle files set aside"),
            unavailable_tile("Overflow write errors"),
        ],
        Some(e) => vec![
            match e.seal_spill_bytes {
                // The figure includes files already written back (kept for a
                // while) and set-aside files, so it carries no verdict.
                Some(bytes) => Tile::new(
                    "Candle overflow files on disk",
                    human_bytes(bytes),
                    Light::Grey,
                )
                .with_detail("includes files already written back; no verdict"),
                None => Tile::new("Candle overflow files on disk", NOT_REPORTED, Light::Grey),
            },
            match e.seal_refused_files {
                Some(n) => Tile::new(
                    "Candle files set aside",
                    group_digits(as_count(n)),
                    if n <= 0.0 { Light::Green } else { Light::Red },
                )
                .with_detail("kept for review; the database refused them"),
                None => Tile::new("Candle files set aside", NOT_REPORTED, Light::Grey),
            },
            match e.seal_write_errors {
                Some(n) => Tile::new(
                    "Overflow write errors",
                    group_digits(as_count(n)),
                    if n <= 0.0 { Light::Green } else { Light::Red },
                ),
                None => Tile::new("Overflow write errors", NOT_REPORTED, Light::Grey),
            },
        ],
    };
    Section {
        title: "Candle overflow files",
        note: "Candles the database could not take at once are written to disk and saved later."
            .to_string(),
        tiles,
    }
}

fn minute_table_section(outcome: &QueryOutcome) -> Section {
    let tiles = match outcome {
        QueryOutcome::Missing => vec![
            Tile::new("Per-minute speed record", "not yet available", Light::Grey)
                .with_detail("the table that keeps it has not been created yet"),
        ],
        QueryOutcome::Rows { rows, .. } if rows.is_empty() => vec![Tile::new(
            "Per-minute speed record",
            "no rows in 24 hours",
            Light::Grey,
        )],
        QueryOutcome::Rows { columns, rows } => rows
            .iter()
            .map(|row| {
                let (label, value) = describe_row(columns, row);
                Tile::new(label, value, Light::Grey)
            })
            .collect(),
        other => vec![
            Tile::new("Per-minute speed record", "could not read", Light::Grey)
                .with_detail(outcome_reason(other)),
        ],
    };
    Section {
        title: "Per-minute speed record",
        note: "Newest 20 rows within 24 hours, shown as stored (no verdict). This is \
               not a requested-date session grid, completeness check, or Monday proof."
            .to_string(),
        tiles,
    }
}

/// One stored row as a tile: text and time cells form the label, numbers the
/// value (`name number`). Every cell is shortened to [`CELL_MAX_CHARS`].
pub(crate) fn describe_row(columns: &[String], row: &[Value]) -> (String, String) {
    let mut label: Vec<String> = Vec::new();
    let mut value: Vec<String> = Vec::new();
    for (name, cell) in columns.iter().zip(row.iter()) {
        match cell {
            Value::String(s) => label.push(short_text(s)),
            Value::Number(n) => value.push(format!(
                "{} {}",
                short_text(name),
                short_text(&n.to_string())
            )),
            Value::Bool(b) => value.push(format!("{} {b}", short_text(name))),
            _ => {}
        }
    }
    let label = if label.is_empty() {
        "row".to_string()
    } else {
        label.join(" · ")
    };
    let value = if value.is_empty() {
        "no numbers".to_string()
    } else {
        value.join(", ")
    };
    (label, value)
}

// ---------------------------------------------------------------------------
// QuestDB reads
// ---------------------------------------------------------------------------

/// What a query returned.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum QueryOutcome {
    /// The column names and rows.
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    /// The table does not exist (yet).
    Missing,
    /// The database answered with an error other than a missing table.
    Refused,
    /// No answer (down, timed out, or not JSON).
    Unreachable,
}

/// A short plain-English reason for a non-row outcome.
pub(crate) fn outcome_reason(outcome: &QueryOutcome) -> &'static str {
    match outcome {
        QueryOutcome::Rows { .. } => "",
        QueryOutcome::Missing => "the table does not exist yet",
        QueryOutcome::Refused => "the database refused the query",
        QueryOutcome::Unreachable => "the database did not answer",
    }
}

/// Classifies a QuestDB `/exec` JSON body.
pub(crate) fn classify_exec_body(body: &Value) -> QueryOutcome {
    if let Some(error) = body.get("error").and_then(Value::as_str) {
        return if error.contains("does not exist") {
            QueryOutcome::Missing
        } else {
            QueryOutcome::Refused
        };
    }
    let columns = body.get("columns").and_then(Value::as_array).map(|cols| {
        cols.iter()
            .map(|c| {
                c.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            })
            .collect::<Vec<_>>()
    });
    let rows = body.get("dataset").and_then(Value::as_array).map(|rows| {
        rows.iter()
            .map(|r| r.as_array().cloned().unwrap_or_default())
            .collect::<Vec<_>>()
    });
    match (columns, rows) {
        (Some(columns), Some(rows)) => QueryOutcome::Rows { columns, rows },
        _ => QueryOutcome::Unreachable,
    }
}

/// Bounded cap for QuestDB HTTP 400 error JSON bodies (64 KiB, well below the
/// 4 MiB dataset cap).
const QUESTDB_ERROR_BODY_MAX_BYTES: usize = 64 * 1024;

/// Runs one read-only query with its own timeout.
///
/// Only HTTP `200 OK` (up to 4 MiB dataset cap) and HTTP `400 Bad Request`
/// (up to 64 KiB error JSON cap for missing-table vs refused classification)
/// are buffered; unexpected statuses (5xx, 401, 403, 429, 3xx, etc.) fail
/// closed immediately as [`QueryOutcome::Unreachable`] without reading body.
pub(crate) async fn query_rows(
    client: &reqwest::Client,
    base_url: &str,
    sql: &str,
) -> QueryOutcome {
    let resp = match client
        .get(format!("{base_url}/exec"))
        .query(&[("query", sql)])
        .timeout(std::time::Duration::from_secs(
            SPEED_HEALTH_QUERY_TIMEOUT_SECS,
        ))
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            tracing::warn!(
                base_url,
                ?err,
                "speed_health QuestDB /exec query failed; degrading tile to grey"
            );
            return QueryOutcome::Unreachable;
        }
    };
    let status = resp.status();
    if status == reqwest::StatusCode::BAD_REQUEST {
        return match crate::response_cache::read_json_capped(resp, QUESTDB_ERROR_BODY_MAX_BYTES)
            .await
        {
            Some(body) => match body.get("error").and_then(Value::as_str) {
                Some(error) if error.contains("does not exist") => QueryOutcome::Missing,
                Some(_) => QueryOutcome::Refused,
                None => QueryOutcome::Unreachable,
            },
            None => {
                tracing::warn!(
                    base_url,
                    "speed_health QuestDB /exec 400 error JSON decode failed or exceeded 64 KiB cap; degrading tile to grey"
                );
                QueryOutcome::Unreachable
            }
        };
    }
    if status != reqwest::StatusCode::OK {
        tracing::warn!(
            base_url,
            %status,
            "speed_health QuestDB /exec returned unexpected HTTP status; degrading tile to grey"
        );
        return QueryOutcome::Unreachable;
    }
    match crate::response_cache::read_json_capped(
        resp,
        crate::response_cache::MAX_QUESTDB_EXEC_JSON_BYTES,
    )
    .await
    {
        Some(body) => classify_exec_body(&body),
        None => {
            tracing::warn!(
                base_url,
                "speed_health QuestDB /exec response JSON decode failed or exceeded 4 MiB cap; degrading tile to grey"
            );
            QueryOutcome::Unreachable
        }
    }
}

/// The designated timestamp column of the per-minute table, from its
/// `table_columns` rows; `None` when there is none or its name is not plain.
pub(crate) fn designated_column(outcome: &QueryOutcome) -> Option<String> {
    let QueryOutcome::Rows { columns, rows } = outcome else {
        return None;
    };
    rows.iter().find_map(|row| {
        let name = column_value(columns, row, "column")?.as_str()?;
        let designated = column_value(columns, row, "designated")?.as_bool()?;
        (designated && is_plain_identifier(name)).then(|| name.to_string())
    })
}

/// Reads the per-minute table: its columns first (which also says whether it
/// exists), then its newest rows inside the lookback window.
async fn read_minute_table(client: &reqwest::Client, base_url: &str, ist_now: i64) -> QueryOutcome {
    let columns = query_rows(client, base_url, &minute_table_columns_sql()).await;
    match &columns {
        QueryOutcome::Rows { .. } => match designated_column(&columns) {
            Some(ts) => query_rows(client, base_url, &minute_table_rows_sql(&ts, ist_now)).await,
            // A table with no designated timestamp cannot be read in a
            // bounded window, so it is not read at all.
            None => QueryOutcome::Refused,
        },
        _ => columns,
    }
}

// ---------------------------------------------------------------------------
// The app's own metrics page
// ---------------------------------------------------------------------------

/// Payload threshold above which UTF-8 validation and Prometheus text parsing
/// offload from Tokio async workers onto `tokio::task::spawn_blocking` (16 KiB).
const METRICS_SPAWN_BLOCKING_THRESHOLD_BYTES: usize = 16 * 1024;

/// The metrics-page address for `[observability] metrics_bind_addr` and
/// `metrics_port`. A wildcard bind address is read on the matching loopback
/// address; an IPv6 address is bracketed.
#[must_use]
pub fn metrics_scrape_url_for(bind: IpAddr, port: u16) -> String {
    let host = match bind {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        other => other,
    };
    match host {
        IpAddr::V4(v4) => format!("http://{v4}:{port}/metrics"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}/metrics"),
    }
}

/// Reads the raw metrics page bytes, or `None` when no address is set, it does
/// not answer, its `Content-Length` header exceeds [`METRICS_SCRAPE_MAX_BYTES`],
/// or the streamed body exceeds [`METRICS_SCRAPE_MAX_BYTES`].
async fn fetch_metrics_bytes(client: &reqwest::Client, url: Option<&str>) -> Option<Vec<u8>> {
    let url = url?;
    let mut resp = match client
        .get(url)
        .timeout(std::time::Duration::from_secs(METRICS_SCRAPE_TIMEOUT_SECS))
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            tracing::warn!(
                url,
                ?err,
                "speed_health metrics scrape HTTP request failed; degrading exporter tiles to grey"
            );
            return None;
        }
    };
    if !resp.status().is_success() {
        tracing::warn!(
            url,
            status = %resp.status(),
            "speed_health metrics scrape returned non-2xx; degrading exporter tiles to grey"
        );
        return None;
    }
    if resp
        .content_length()
        .is_some_and(|n| n > METRICS_SCRAPE_MAX_BYTES as u64)
    {
        tracing::warn!(
            url,
            content_length = resp.content_length(),
            max_bytes = METRICS_SCRAPE_MAX_BYTES,
            "speed_health metrics scrape Content-Length exceeded byte cap; degrading exporter tiles to grey"
        );
        return None;
    }
    let mut body: Vec<u8> = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > METRICS_SCRAPE_MAX_BYTES {
                    tracing::warn!(
                        url,
                        max_bytes = METRICS_SCRAPE_MAX_BYTES,
                        "speed_health metrics scrape exceeded byte cap; degrading exporter tiles to grey"
                    );
                    return None;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => {
                tracing::warn!(
                    url,
                    ?err,
                    "speed_health metrics scrape body read failed; degrading exporter tiles to grey"
                );
                return None;
            }
        }
    }
    Some(body)
}

/// Runs a blocking metrics parse task bounded by `timeout`, logging a warning
/// on either timeout or `JoinError` before degrading to `None`.
async fn run_blocking_metrics_task<T, F>(
    url_label: &str,
    timeout: std::time::Duration,
    task: F,
) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> Option<T> + Send + 'static,
{
    match tokio::time::timeout(timeout, tokio::task::spawn_blocking(task)).await {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => {
            tracing::warn!(
                url = %url_label,
                ?err,
                "speed_health metrics scrape parse task failed; degrading exporter tiles to grey"
            );
            None
        }
        Err(_) => {
            tracing::warn!(
                url = %url_label,
                timeout_secs = METRICS_SCRAPE_TIMEOUT_SECS,
                "speed_health metrics scrape parse task timed out; degrading exporter tiles to grey"
            );
            None
        }
    }
}

/// Fetches the metrics page and parses it into [`ExporterReadings`], offloading
/// UTF-8 validation and Prometheus text parsing onto `spawn_blocking` whenever
/// the body exceeds [`METRICS_SPAWN_BLOCKING_THRESHOLD_BYTES`] (16 KiB).
async fn fetch_exporter_readings(
    client: &reqwest::Client,
    url: Option<&str>,
) -> Option<ExporterReadings> {
    let body = fetch_metrics_bytes(client, url).await?;
    let url_label = url.unwrap_or("").to_owned();
    if body.len() > METRICS_SPAWN_BLOCKING_THRESHOLD_BYTES {
        let task_url = url_label.clone();
        run_blocking_metrics_task(
            &url_label,
            std::time::Duration::from_secs(METRICS_SCRAPE_TIMEOUT_SECS),
            move || match String::from_utf8(body) {
                Ok(text) => Some(parse_metrics_text(&text)),
                Err(err) => {
                    tracing::warn!(
                        url = %task_url,
                        ?err,
                        "speed_health metrics scrape body was not valid UTF-8; degrading exporter tiles to grey"
                    );
                    None
                }
            },
        )
        .await
    } else {
        match String::from_utf8(body) {
            Ok(text) => Some(parse_metrics_text(&text)),
            Err(err) => {
                tracing::warn!(
                    url = %url_label,
                    ?err,
                    "speed_health metrics scrape body was not valid UTF-8; degrading exporter tiles to grey"
                );
                None
            }
        }
    }
}

/// Reads the metrics page as UTF-8 text, or `None` when no address is set, it
/// does not answer, or it is larger than [`METRICS_SCRAPE_MAX_BYTES`].
#[cfg(test)]
async fn fetch_metrics_text(client: &reqwest::Client, url: Option<&str>) -> Option<String> {
    let body = fetch_metrics_bytes(client, url).await?;
    let url_label = url.unwrap_or("").to_owned();
    if body.len() > METRICS_SPAWN_BLOCKING_THRESHOLD_BYTES {
        let task_url = url_label.clone();
        run_blocking_metrics_task(
            &url_label,
            std::time::Duration::from_secs(METRICS_SCRAPE_TIMEOUT_SECS),
            move || match String::from_utf8(body) {
                Ok(text) => Some(text),
                Err(err) => {
                    tracing::warn!(
                        url = %task_url,
                        ?err,
                        "speed_health metrics scrape body was not valid UTF-8; degrading exporter tiles to grey"
                    );
                    None
                }
            },
        )
        .await
    } else {
        match String::from_utf8(body) {
            Ok(text) => Some(text),
            Err(err) => {
                tracing::warn!(
                    url = %url_label,
                    ?err,
                    "speed_health metrics scrape body was not valid UTF-8; degrading exporter tiles to grey"
                );
                None
            }
        }
    }
}

/// The figures read from the metrics page. `None` = the series is not on the
/// page (never reported in this process).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ExporterReadings {
    /// Worst sample per step in the last 75 s, nanoseconds, by step index.
    pub stage_max_75s: [Option<u64>; ALL_STAGES.len()],
    pub pinned_bytes: Option<f64>,
    pub pinned_segments: Option<f64>,
    /// Sum over every label set.
    pub reconnects: Option<f64>,
    pub seal_spill_bytes: Option<f64>,
    pub seal_refused_files: Option<f64>,
    /// Sum over every label set.
    pub seal_write_errors: Option<f64>,
    /// Candles the database took within five minutes of their end, and later.
    pub candles_saved_on_time: Option<f64>,
    pub candles_saved_late: Option<f64>,
    /// The message log, message reading, candle saver and options figures.
    pub pipeline: pipeline::PipelineReadings,
}

fn add(slot: &mut Option<f64>, value: f64) {
    *slot = Some(slot.unwrap_or(0.0) + value);
}

fn max_into(slot: &mut Option<f64>, value: f64) {
    *slot = Some(slot.map_or(value, |old| old.max(value)));
}

/// Reads the wanted series from the metrics text in ONE pass, O(lines).
/// Comment lines, unknown series and non-finite values are skipped.
pub(crate) fn parse_metrics_text(text: &str) -> ExporterReadings {
    use tickvault_core::websocket::pool_supervisor::RECONNECT_METRIC;
    use tickvault_storage::candle_save_delay::CANDLE_SAVE_DELAY_COUNTER;
    use tickvault_storage::seal_spill::SEAL_SPILL_REFUSED_FILES_GAUGE;
    use tickvault_storage::wal_unapplied_ranges::{
        WAL_UNAPPLIED_PINNED_BYTES_GAUGE, WAL_UNAPPLIED_PINNED_SEGMENTS_GAUGE,
    };

    let mut out = ExporterReadings::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((series, raw_value)) = line.rsplit_once(char::is_whitespace) else {
            continue;
        };
        let Ok(value) = raw_value.trim().parse::<f64>() else {
            continue;
        };
        if !value.is_finite() {
            continue;
        }
        let series = series.trim();
        let (name, labels) = match series.split_once('{') {
            Some((name, rest)) => (name, rest.trim_end_matches('}')),
            None => (series, ""),
        };
        match name {
            STAGE_MAX_75S_METRIC => {
                let stage = label_value(labels, "stage");
                if let Some(i) = ALL_STAGES.iter().position(|s| Some(s.as_str()) == stage) {
                    // A finite, non-negative gauge in nanoseconds; the cast
                    // saturates and a negative reads 0.
                    out.stage_max_75s[i] = Some(as_count(value));
                }
            }
            n if n == WAL_UNAPPLIED_PINNED_BYTES_GAUGE => max_into(&mut out.pinned_bytes, value),
            n if n == WAL_UNAPPLIED_PINNED_SEGMENTS_GAUGE => {
                max_into(&mut out.pinned_segments, value);
            }
            n if n == RECONNECT_METRIC => add(&mut out.reconnects, value),
            SEAL_SPILL_BYTES_METRIC => add(&mut out.seal_spill_bytes, value),
            n if n == SEAL_SPILL_REFUSED_FILES_GAUGE => add(&mut out.seal_refused_files, value),
            SEAL_SPILL_WRITE_ERRORS_METRIC => add(&mut out.seal_write_errors, value),
            CANDLE_SAVE_DELAY_COUNTER => match label_value(labels, "within") {
                Some("5s" | "1m" | "5m") => add(&mut out.candles_saved_on_time, value),
                Some(_) => add(&mut out.candles_saved_late, value),
                None => {}
            },
            _ => out.pipeline.take(name, labels, value),
        }
    }
    out
}

/// The value of one `key="value"` label, or `None`.
pub(crate) fn label_value<'a>(labels: &'a str, key: &str) -> Option<&'a str> {
    labels.split(',').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k.trim() == key).then(|| v.trim().trim_matches('"'))
    })
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

fn column_value<'a>(columns: &[String], row: &'a [Value], name: &str) -> Option<&'a Value> {
    let i = columns.iter().position(|c| c == name)?;
    row.get(i)
}

/// IST wall clock now, as epoch seconds (the convention the tables use).
pub(crate) fn ist_now_secs() -> i64 {
    chrono::Utc::now().timestamp() + tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64
}

/// An IST epoch second as a QuestDB timestamp literal.
pub(crate) fn ist_literal(ist_secs: i64) -> String {
    chrono::DateTime::from_timestamp(ist_secs, 0).map_or_else(
        || "1970-01-01T00:00:00.000000Z".to_string(),
        |t| t.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
    )
}

/// Parses a QuestDB timestamp string (`2026-10-30T09:15:00.000000Z`) to
/// epoch seconds.
pub(crate) fn parse_ts_secs(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.timestamp())
}

/// A finite non-negative float as a whole count (saturating; negative → 0).
fn as_count(value: f64) -> u64 {
    if value.is_finite() && value > 0.0 {
        // Float-to-int `as` saturates: a finite, positive gauge reading; precision past 2^53 is irrelevant here.
        // APPROVED: saturating display-only cast of a finite positive gauge.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = value.round() as u64;
        n
    } else {
        0
    }
}

/// Nanoseconds in the largest unit that keeps the number readable.
pub(crate) fn human_nanos(nanos: u64) -> String {
    // APPROVED: display-only float conversion of a duration.
    #[allow(clippy::cast_precision_loss)]
    let n = nanos as f64;
    if nanos < 1_000 {
        format!("{nanos} ns")
    } else if nanos < 1_000_000 {
        format!("{:.1} µs", n / 1e3)
    } else if nanos < 1_000_000_000 {
        format!("{:.1} ms", n / 1e6)
    } else {
        format!("{:.1} s", n / 1e9)
    }
}

/// Bytes in KB / MB / GB (binary units, labelled plainly).
pub(crate) fn human_bytes(bytes: f64) -> String {
    const KIB: f64 = 1024.0;
    if !bytes.is_finite() || bytes <= 0.0 {
        "0 bytes".to_string()
    } else if bytes < KIB {
        format!("{} bytes", as_count(bytes))
    } else if bytes < KIB * KIB {
        format!("{:.1} KB", bytes / KIB)
    } else if bytes < KIB * KIB * KIB {
        format!("{:.1} MB", bytes / (KIB * KIB))
    } else {
        format!("{:.1} GB", bytes / (KIB * KIB * KIB))
    }
}

/// Whole seconds as `Xh Ym Zs`, dropping leading zero units.
pub(crate) fn human_secs(secs: i64) -> String {
    let secs = secs.max(0);
    let (h, m, s) = (
        secs / SECS_PER_HOUR,
        (secs % SECS_PER_HOUR) / SECS_PER_MINUTE,
        secs % SECS_PER_MINUTE,
    );
    if h > 0 {
        format!("{h}h {m}m {s}s")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

/// `1234567` → `1,234,567`.
pub(crate) fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn format_signed(n: i64) -> String {
    if n < 0 {
        format!("-{}", group_digits(n.unsigned_abs()))
    } else {
        group_digits(n.unsigned_abs())
    }
}

/// Shortens stored text to [`CELL_MAX_CHARS`] characters (on a character
/// boundary) so one odd cell cannot stretch the page.
pub(crate) fn short_text(text: &str) -> String {
    match text.char_indices().nth(CELL_MAX_CHARS) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed_state::FeedRuntimeState;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tickvault_common::config::{DhanConfig, FeedsConfig, InstrumentConfig, QuestDbConfig};

    /// 2026-10-30 09:30:25 IST as IST epoch seconds (IST wall time stored as
    /// if UTC, the tables' convention).
    const IST_0930_25: i64 = 1_793_352_625;

    fn rows(columns: &[&str], data: Vec<Vec<Value>>) -> QueryOutcome {
        QueryOutcome::Rows {
            columns: columns.iter().map(|c| (*c).to_string()).collect(),
            rows: data,
        }
    }

    fn empty_stage(stage: Stage) -> StageFigures {
        StageFigures {
            stage,
            count: 0,
            sum_nanos: 0,
            over_budget: 0,
            buckets: [0; STAGE_BUCKETS],
        }
    }

    fn all_down_inputs(market_open: bool) -> Inputs {
        Inputs {
            captured_at_unix_ms: 1_793_329_225_000,
            market_open,
            ist_now: IST_0930_25,
            apply_lag: None,
            suspended_tables: None,
            sockets_delivering: None,
            connection_tasks: None,
            stages: ALL_STAGES.map(empty_stage),
            exporter: None,
            ticks: QueryOutcome::Unreachable,
            quotes: QueryOutcome::Unreachable,
            late_quotes_in_raw_only: false,
            conservation: QueryOutcome::Unreachable,
            gaps: QueryOutcome::Unreachable,
            minute_table: QueryOutcome::Unreachable,
            last_log_sync: None,
            daily: daily_checks::DailyChecks::unreachable(),
            cas: tickvault_storage::cas_persistence::CasLiveSnapshot::default(),
            cas_abort_disconnect_code: 0,
            cas_overlay_live_len: 0,
            cas_live_write_gate_armed: false,
            cas_table_keyed: false,
            cas_table_unkeyable: false,
        }
    }

    /// Quote 68 step 5: once late quotes are kept in the raw recording only,
    /// the page says so instead of showing an empty table as a zero.
    #[test]
    fn test_late_quotes_kept_in_the_raw_recording_are_named_not_counted_as_zero() {
        let day = |d| chrono::NaiveDate::from_ymd_opt(2027, 1, d).expect("date");
        // 2027-01-04 10:00 IST wall time.
        let now = 1_799_056_800;
        assert!(!late_quotes_in_raw_only(None, now));
        assert!(!late_quotes_in_raw_only(Some(day(5)), now));
        assert!(late_quotes_in_raw_only(Some(day(4)), now));
        for (kept, shown) in [(false, false), (true, true)] {
            let mut inputs = all_down_inputs(true);
            inputs.late_quotes_in_raw_only = kept;
            let resp = build_sections(&inputs);
            assert_eq!(
                all_tiles(&resp)
                    .iter()
                    .any(|t| t.value == "kept in the raw recording"),
                shown
            );
        }
        // Rows the recording could not vouch for are still stored: the tile
        // says how many, and never claims the recording holds them all.
        let mut inputs = all_down_inputs(true);
        inputs.late_quotes_in_raw_only = true;
        let detail = |inputs: &Inputs| {
            let resp = build_sections(inputs);
            all_tiles(&resp)
                .into_iter()
                .find(|t| t.value == "kept in the raw recording")
                .map(|t| t.detail.clone())
                .expect("the tile's detail")
        };
        assert!(detail(&inputs).contains("could not read how many"));
        inputs.quotes = rows(&["ts", "count"], vec![]);
        assert!(detail(&inputs).contains("(0 in the last 15 minutes)"));
        assert!(!detail(&inputs).contains("holds every one"));
    }

    fn all_tiles(resp: &SpeedHealthResponse) -> Vec<&Tile> {
        resp.sections.iter().flat_map(|s| s.tiles.iter()).collect()
    }

    #[test]
    fn test_ist_literal_and_parse_ts_secs_agree_on_the_constant() {
        assert_eq!(ist_literal(IST_0930_25), "2026-10-30T09:30:25.000000Z");
        assert_eq!(
            parse_ts_secs("2026-10-30T09:30:25.000000Z"),
            Some(IST_0930_25)
        );
        assert_eq!(parse_ts_secs("not a time"), None);
    }

    #[test]
    fn test_ticks_per_minute_sql_and_tick_window_cover_the_last_15_full_minutes() {
        assert_eq!(
            ticks_per_minute_sql(TickTable::Trades, IST_0930_25),
            "SELECT ts, count() FROM ticks WHERE ts >= '2026-10-30T09:15:00.000000Z' \
             AND ts < '2026-10-30T09:30:00.000000Z' SAMPLE BY 1m ALIGN TO CALENDAR"
        );
        assert!(
            ticks_per_minute_sql(TickTable::RepeatQuotes, IST_0930_25)
                .starts_with("SELECT ts, count() FROM tick_quotes WHERE ts >= ")
        );
        // On an exact minute boundary the minute just starting is excluded.
        let (start, end) = tick_window(IST_0930_25 - 25);
        assert_eq!(end, IST_0930_25 - 25);
        assert_eq!(end - start, 15 * 60);
    }

    #[test]
    fn test_conservation_sql_and_feed_gaps_sql_are_time_bounded_and_read_only() {
        let c = conservation_sql(IST_0930_25);
        assert!(c.starts_with("SELECT trading_date_ist, feed, verdict, reason,"));
        assert!(
            c.contains("FROM tick_conservation_audit WHERE ts >= '2026-10-16T09:30:25.000000Z'")
        );
        assert!(c.ends_with("ORDER BY ts DESC LIMIT 5"));
        assert_eq!(
            feed_gaps_sql(IST_0930_25),
            "SELECT count(), sum(down_secs + coalesce(silent_secs, 0)) FROM feed_gap_audit WHERE ts >= \
             '2026-10-30T00:00:00.000000Z'"
        );
        for sql in [
            c,
            feed_gaps_sql(IST_0930_25),
            ticks_per_minute_sql(TickTable::Trades, IST_0930_25),
            minute_table_columns_sql(),
            minute_table_rows_sql("ts", IST_0930_25),
        ] {
            let upper = sql.to_ascii_uppercase();
            assert!(upper.starts_with("SELECT "), "read-only: {sql}");
            for verb in ["INSERT", "UPDATE", "DELETE", "DROP", "ALTER", "TRUNCATE"] {
                assert!(!upper.contains(verb), "{verb} in {sql}");
            }
        }
    }

    #[test]
    fn test_minute_table_columns_sql_and_minute_table_rows_sql_use_a_24h_window() {
        assert_eq!(
            minute_table_columns_sql(),
            "SELECT \"column\", designated FROM table_columns('hot_path_latency_minute')"
        );
        assert_eq!(
            minute_table_rows_sql("ts", IST_0930_25),
            "SELECT * FROM hot_path_latency_minute WHERE ts >= '2026-10-29T09:30:25.000000Z' \
             ORDER BY ts DESC LIMIT 20"
        );
    }

    #[test]
    fn test_is_plain_identifier_refuses_anything_that_could_change_a_query() {
        assert!(is_plain_identifier("ts"));
        assert!(is_plain_identifier("minute_ts_2"));
        for bad in [
            "",
            "ts; DROP TABLE x",
            "ts--",
            "a b",
            "t\"s",
            "ts'",
            &"x".repeat(65),
        ] {
            assert!(!is_plain_identifier(bad), "accepted {bad:?}");
        }
    }

    #[test]
    fn test_designated_column_reads_table_columns_and_refuses_odd_names() {
        let cols = ["column", "type", "designated"];
        let ok = rows(
            &cols,
            vec![
                vec![json_str("stage"), json_str("SYMBOL"), Value::Bool(false)],
                vec![json_str("ts"), json_str("TIMESTAMP"), Value::Bool(true)],
            ],
        );
        assert_eq!(designated_column(&ok).as_deref(), Some("ts"));
        let odd = rows(
            &cols,
            vec![vec![
                json_str("t s"),
                json_str("TIMESTAMP"),
                Value::Bool(true),
            ]],
        );
        assert_eq!(designated_column(&odd), None);
        let none = rows(
            &cols,
            vec![vec![json_str("x"), json_str("LONG"), Value::Bool(false)]],
        );
        assert_eq!(designated_column(&none), None);
        assert_eq!(designated_column(&QueryOutcome::Missing), None);
    }

    fn json_str(s: &str) -> Value {
        Value::String(s.to_string())
    }

    #[test]
    fn test_classify_exec_body_and_outcome_reason_separate_missing_refused_rows_garbage() {
        let missing = serde_json::json!({"query":"x","error":"table does not exist [table=hot_path_latency_minute]","position":14});
        assert_eq!(classify_exec_body(&missing), QueryOutcome::Missing);
        let refused = serde_json::json!({"query":"x","error":"Invalid column: foo","position":7});
        assert_eq!(classify_exec_body(&refused), QueryOutcome::Refused);
        let ok = serde_json::json!({"columns":[{"name":"ts","type":"TIMESTAMP"},{"name":"count","type":"LONG"}],"dataset":[["2026-10-30T09:15:00.000000Z",7]]});
        assert_eq!(
            classify_exec_body(&ok),
            rows(
                &["ts", "count"],
                vec![vec![
                    json_str("2026-10-30T09:15:00.000000Z"),
                    Value::from(7)
                ]]
            )
        );
        assert_eq!(
            classify_exec_body(&serde_json::json!({"hello":1})),
            QueryOutcome::Unreachable
        );
        assert_eq!(
            outcome_reason(&QueryOutcome::Missing),
            "the table does not exist yet"
        );
        assert_eq!(
            outcome_reason(&QueryOutcome::Refused),
            "the database refused the query"
        );
        assert_eq!(
            outcome_reason(&QueryOutcome::Unreachable),
            "the database did not answer"
        );
    }

    #[test]
    fn test_minute_counts_fills_quiet_minutes_with_zero_and_ignores_outside_rows() {
        let outcome = rows(
            &["ts", "count"],
            vec![
                vec![json_str("2026-10-30T09:15:00.000000Z"), Value::from(10)],
                vec![json_str("2026-10-30T09:29:00.000000Z"), Value::from(40)],
                // Outside the window (the minute still filling) and before it.
                vec![json_str("2026-10-30T09:30:00.000000Z"), Value::from(99)],
                vec![json_str("2026-10-30T09:14:00.000000Z"), Value::from(99)],
                vec![json_str("garbage"), Value::from(99)],
            ],
        );
        let counts = minute_counts(&outcome, IST_0930_25).expect("rows");
        assert_eq!(counts.len(), 15);
        assert_eq!(counts[0], 10);
        assert_eq!(counts[14], 40);
        assert_eq!(counts.iter().sum::<u64>(), 50);
        assert_eq!(minute_counts(&QueryOutcome::Unreachable, IST_0930_25), None);
    }

    #[test]
    fn test_ticks_light_red_amber_green_grey() {
        let mut full = vec![5u64; 15];
        assert_eq!(
            ticks_light(true, Some(&full), IST_0930_25, true),
            Light::Green
        );
        assert_eq!(
            ticks_light(false, Some(&full), IST_0930_25, true),
            Light::Grey
        );
        assert_eq!(ticks_light(true, None, IST_0930_25, true), Light::Grey);
        full[3] = 0;
        assert_eq!(
            ticks_light(true, Some(&full), IST_0930_25, true),
            Light::Amber
        );
        full[14] = 0;
        assert_eq!(
            ticks_light(true, Some(&full), IST_0930_25, true),
            Light::Red
        );
        // The same empty minute while the database is behind: not "lost".
        assert_eq!(
            ticks_light(true, Some(&full), IST_0930_25, false),
            Light::Amber
        );
        // At 09:20 the window starts at 09:05: quiet pre-dial minutes (09:05..09:14)
        // before 09:15 live verdicts start are not a fault.
        let at_0920 = IST_0930_25 - 10 * 60;
        let mut early = vec![0u64; 15];
        for n in early.iter_mut().skip(10) {
            *n = 3;
        }
        assert_eq!(ticks_light(true, Some(&early), at_0920, true), Light::Green);
    }

    #[test]
    fn test_ticks_light_gives_no_verdict_outside_continuous_trading() {
        let empty = vec![0u64; 15];
        // 09:01:05 (last full minute 09:00, before 09:08-09:12 contract dial),
        // 09:15:30 (last full minute 09:14), 08:45 (pre-open) and 23:31
        // (after summer MCX close 23:30 on 2026-10-30): no trade is due
        // whatever the session flag says.
        for ist in [
            IST_0930_25 - 29 * 60 - 20,
            IST_0930_25 - 14 * 60 - 55,
            IST_0930_25 - 45 * 60,
            IST_0930_25 + 14 * 3_600 + 60,
        ] {
            assert_eq!(
                ticks_light(true, Some(&empty), ist, true),
                Light::Grey,
                "at {}",
                ist_literal(ist)
            );
        }
        // 09:16:05 (first judged minute 09:15) and 19:00:25 (MCX evening after
        // NSE close on a weekday) are both judged.
        for ist in [
            IST_0930_25 - 14 * 60 - 20,
            IST_0930_25 + 9 * 3_600 + 30 * 60,
        ] {
            assert_eq!(
                ticks_light(true, Some(&empty), ist, true),
                Light::Red,
                "at {}",
                ist_literal(ist)
            );
        }
    }

    /// Stock options and non-expiring index options trade to 15:45, so a
    /// silent minute after 15:30 is a fault, not a quiet closing session.
    #[test]
    fn test_regression_ticks_light_still_judges_1530_to_1545() {
        let empty = vec![0u64; 15];
        for minutes in [0, 5, 9, 14] {
            assert_eq!(
                ticks_light(
                    true,
                    Some(&empty),
                    IST_0930_25 + 6 * 3_600 + minutes * 60,
                    true
                ),
                Light::Red,
                "15:{}",
                30 + minutes
            );
        }
    }

    #[test]
    fn test_in_continuous_trading_and_every_socket_due_edges() {
        let day = ist_day_at(IST_0930_25, 0);
        assert!(!in_continuous_trading(day + 9 * 3_600 + 14 * 60));
        assert!(in_continuous_trading(day + 9 * 3_600 + 15 * 60));
        assert!(in_continuous_trading(day + 15 * 3_600 + 29 * 60));
        assert!(in_continuous_trading(day + 15 * 3_600 + 44 * 60));
        assert!(!in_continuous_trading(day + 15 * 3_600 + 45 * 60));
        assert!(!every_socket_due(day + 9 * 3_600 + 14 * 60));
        assert!(every_socket_due(day + 9 * 3_600 + 15 * 60));
        assert!(every_socket_due(day + 15 * 3_600 + 30 * 60 - 1));
        assert!(!every_socket_due(day + 15 * 3_600 + 30 * 60));
        let close = tickvault_common::constants::MARKET_CLOSE_TIME_IST_EXCLUSIVE;
        let parsed = chrono::NaiveTime::parse_from_str(close, "%H:%M:%S").expect("time");
        assert_eq!(
            i64::from(chrono::Timelike::num_seconds_from_midnight(&parsed)),
            EVERY_SOCKET_DUE_UNTIL_SECS_OF_DAY_IST
        );
    }

    #[test]
    fn test_wave42_regular_trading_day_with_evening_muhurat_keeps_both_windows() {
        use tickvault_common::config::{MuhuratTradingEntry, TradingConfig};
        use tickvault_common::trading_calendar::TradingCalendar;

        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![
                // Sunday Muhurat (closed day -> own replacement session 18:00..19:00).
                MuhuratTradingEntry {
                    date: "2026-11-08".to_string(),
                    name: "Diwali Sunday".to_string(),
                    session_start_ist: "18:00".to_string(),
                    session_end_ist: "19:00".to_string(),
                },
                // Monday regular trading day + extra evening Muhurat session 18:00..19:00.
                MuhuratTradingEntry {
                    date: "2026-11-09".to_string(),
                    name: "Evening Muhurat on Regular Day".to_string(),
                    session_start_ist: "18:00".to_string(),
                    session_end_ist: "19:00".to_string(),
                },
            ],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&cfg).expect("calendar builds");

        let ist_ts = |y: i32, m: u32, d: u32, h: i64, min: i64| -> i64 {
            chrono::NaiveDate::from_ymd_opt(y, m, d)
                .expect("valid date")
                .and_hms_opt(0, 0, 0)
                .expect("midnight")
                .and_utc()
                .timestamp()
                + h * 3_600
                + min * 60
        };

        // Regular trading day with an evening Muhurat session:
        // own_session_secs is None, so BOTH 10:00 IST and 18:30 IST are active,
        // while 16:30 IST (between regular close and evening Muhurat) is false.
        for (h, min, want_cont, want_due) in [
            (10, 0, true, true),
            (15, 35, true, false),
            (16, 30, false, false),
            (18, 30, true, true),
            (19, 0, false, false),
        ] {
            let ts = ist_ts(2026, 11, 9, h, min);
            let (own, extra) = muhurat_session_for_ist_secs_with_calendar(ts, Some(&cal));
            assert_eq!(own, None, "regular day must not replace ordinary hours");
            assert_eq!(extra, Some((18 * 3_600, 19 * 3_600)));
            assert_eq!(
                in_continuous_trading_with_muhurat(ts, own, extra),
                want_cont,
                "regular+muhurat continuous at {h:02}:{min:02}"
            );
            assert_eq!(
                every_socket_due_with_muhurat(ts, own, extra),
                want_due,
                "regular+muhurat sockets_due at {h:02}:{min:02}"
            );
        }

        // Closed Sunday Muhurat day: own_session_secs is Some((18:00, 19:00)),
        // so 10:00 IST is false (ordinary window replaced) while 18:30 IST is true.
        for (h, min, want) in [
            (10, 0, false),
            (16, 30, false),
            (18, 30, true),
            (19, 0, false),
        ] {
            let ts = ist_ts(2026, 11, 8, h, min);
            let (own, extra) = muhurat_session_for_ist_secs_with_calendar(ts, Some(&cal));
            assert_eq!(own, Some((18 * 3_600, 19 * 3_600)));
            assert_eq!(extra, None);
            assert_eq!(
                in_continuous_trading_with_muhurat(ts, own, extra),
                want,
                "closed-day muhurat continuous at {h:02}:{min:02}"
            );
            assert_eq!(
                every_socket_due_with_muhurat(ts, own, extra),
                want,
                "closed-day muhurat sockets_due at {h:02}:{min:02}"
            );
        }
    }

    #[test]
    fn test_stage_light_honours_bucket_resolution() {
        let budget = 100_000;
        assert_eq!(stage_light(None, budget), Light::Grey);
        assert_eq!(
            stage_light(Some(QuantileBound::Overflow), budget),
            Light::Red
        );
        assert_eq!(
            stage_light(Some(QuantileBound::AtMost(65_536)), budget),
            Light::Green
        );
        assert_eq!(
            stage_light(Some(QuantileBound::AtMost(budget)), budget),
            Light::Green
        );
        // (65 µs, 131 µs]: possibly over a 100 µs budget.
        assert_eq!(
            stage_light(Some(QuantileBound::AtMost(131_072)), budget),
            Light::Amber
        );
        // (131 µs, 262 µs]: certainly over.
        assert_eq!(
            stage_light(Some(QuantileBound::AtMost(262_144)), budget),
            Light::Red
        );
    }

    #[test]
    fn test_speed_section_reads_quantiles_and_the_75s_worst() {
        let mut fig = empty_stage(Stage::SocketToWal);
        // 100 samples in bucket 3 (at most 8,192 ns), one in bucket 8.
        fig.buckets[3] = 100;
        fig.buckets[8] = 1;
        fig.count = 101;
        fig.sum_nanos = 101 * 5_000;
        fig.over_budget = 1;
        let mut stages = ALL_STAGES.map(empty_stage);
        stages[0] = fig;
        let mut exporter = ExporterReadings::default();
        exporter.stage_max_75s[0] = Some(250_000);
        let section = speed_section(&stages, Some(&exporter));
        let tile = &section.tiles[0];
        assert_eq!(tile.label, "Receiving a frame and handing it off");
        assert_eq!(tile.value, "99% at most 8.2 µs");
        assert_eq!(tile.status, Light::Green);
        assert!(tile.detail.contains("average 5.0 µs"), "{}", tile.detail);
        assert!(
            tile.detail.contains("stall budget 100.0 µs"),
            "{}",
            tile.detail
        );
        assert!(
            tile.detail.contains("1 of 101 over the stall budget"),
            "{}",
            tile.detail
        );
        assert!(
            tile.detail
                .contains("published 75-second maximum 250.0 µs; freshness unknown"),
            "{}",
            tile.detail
        );
        // A step with no samples is grey and says so.
        assert_eq!(section.tiles[1].status, Light::Grey);
        assert_eq!(section.tiles[1].value, "UNKNOWN — no consistent samples");
        assert_eq!(section.tiles.len(), ALL_STAGES.len());
    }

    #[test]
    fn test_strict_target_never_promotes_lifetime_buckets_to_session_proof() {
        let mut inputs = all_down_inputs(true);
        inputs.stages[0].count = 100;
        inputs.stages[0].buckets[0] = 100;
        // Every sample may violate 1,000 ns while fitting the 1,024 ns bucket.
        inputs.stages[0].sum_nanos = 100 * 1_001;
        let operational = speed_section(&inputs.stages, None);
        assert_eq!(operational.tiles[0].status, Light::Green);
        assert!(operational.title.contains("stall"));
        assert!(operational.note.contains("not the strict"));
        let strict = strict_target_section(&inputs.stages);
        assert!(strict.note.contains("1,024"));
        assert!(strict.note.contains("not Monday proof"));
        assert_eq!(
            strict.tiles.len(),
            6,
            "runtime timers and metrics upkeep are not frame stages; the \
             per-tick drain stage (PR DP-6) and the post-frame stage (B3) are"
        );
        let first = &strict.tiles[0];
        assert_eq!(first.status, Light::Grey);
        assert_eq!(first.value, "UNKNOWN");
        for detail in [
            "100 samples",
            "all endpoints",
            "since process start",
            "last sample: unknown",
            "1,024 nanoseconds",
        ] {
            assert!(
                first.detail.contains(detail),
                "missing {detail}: {}",
                first.detail
            );
        }
        assert!(strict.tiles[2].detail.contains("main-feed frame"));
        // A higher bucket proves a lifetime breach, not a fresh session result.
        inputs.stages[0].buckets[0] = 0;
        inputs.stages[0].buckets[1] = 100;
        let historical = strict_target_section(&inputs.stages);
        assert_eq!(historical.tiles[0].status, Light::Red);
        assert_eq!(historical.tiles[0].value, "LIFETIME FAIL · session UNKNOWN");
        assert!(historical.tiles[0].detail.contains("above 1,024"));
        assert!(
            historical.tiles[0]
                .detail
                .contains("session result UNKNOWN")
        );
        // Overflow remains visible adverse evidence with the same scope caveat.
        inputs.stages[0].buckets[1] = 0;
        inputs.stages[0].buckets[STAGE_BUCKETS - 1] = 100;
        let overflow = strict_target_section(&inputs.stages);
        assert!(
            overflow.tiles[0]
                .detail
                .contains("exceeds the histogram range")
        );
        assert_eq!(overflow.tiles[0].status, Light::Red);
        assert_eq!(overflow.tiles[0].value, "LIFETIME FAIL · session UNKNOWN");
    }

    #[test]
    fn test_zero_and_inconsistent_samples_are_unknown_even_with_a_small_bucket() {
        for count in [0, 99] {
            let mut inputs = all_down_inputs(true);
            inputs.stages[0].count = count;
            inputs.stages[0].buckets[0] = 100;
            assert_eq!(
                speed_section(&inputs.stages, None).tiles[0].status,
                Light::Grey
            );
            let strict = strict_target_section(&inputs.stages);
            assert_eq!(strict.tiles[0].value, "UNKNOWN");
            assert!(strict.tiles[0].detail.contains("zero or inconsistent"));
        }
    }

    #[test]
    fn test_current_stage_catalog_is_complete_and_diagnostics_are_separate() {
        let mut inputs = all_down_inputs(true);
        let mut exporter = String::new();
        for (index, fig) in inputs.stages.iter_mut().enumerate() {
            fig.count = 100;
            fig.buckets[0] = 100;
            fig.sum_nanos = 100 * 1_001;
            exporter.push_str(&format!(
                "tv_hot_path_stage_max_ns_75s{{stage=\"{}\"}} {}\n",
                fig.stage.as_str(),
                2_000 + index,
            ));
        }
        // Both added producer indexes must parse without dropping a value or
        // indexing the old five-slot response out of bounds.
        let readings = parse_metrics_text(&exporter);
        for (index, maximum) in readings.stage_max_75s.iter().enumerate() {
            assert_eq!(*maximum, Some(2_000 + u64::try_from(index).expect("index")));
        }
        let operational = speed_section(&inputs.stages, Some(&readings));
        assert_eq!(operational.tiles.len(), ALL_STAGES.len());
        for (tile, stage) in operational.tiles.iter().zip(ALL_STAGES) {
            assert_eq!(tile.label, stage_label(stage));
            assert!(tile.detail.contains("0 of 100 over the stall budget"));
        }
        assert!(operational.note.contains("durations must not be added"));
        let strict = strict_target_section(&inputs.stages);
        let labels: Vec<&str> = strict
            .tiles
            .iter()
            .map(|tile| tile.label.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                stage_label(Stage::SocketToWal),
                stage_label(Stage::RingDwell),
                stage_label(Stage::DrainMainFrame),
                stage_label(Stage::ReceiptToFold),
                stage_label(Stage::DrainMainTick),
                stage_label(Stage::DrainFramePost),
            ],
        );
        assert!(strict.tiles.iter().all(|tile| tile.status == Light::Grey));
        assert!(strict.tiles[0].detail.contains("includes refused handoffs"));
        assert!(strict.tiles[0].detail.contains("writer's memory queue"));
        let dwell = &strict.tiles[1].detail;
        assert!(dwell.contains("before the write-ahead log handoff"));
        assert!(dwell.contains("after dequeue and reservation release"));
        assert!(dwell.contains("Ring-refused frames have no sample"));
        assert!(strict.tiles[3].detail.contains("live main-feed frame"));
        assert!(
            strict.tiles[3]
                .detail
                .contains("ring-refused frames excluded")
        );
        // The overlapping end-to-end population can show its own recorded
        // failure; it still cannot certify a requested session or all ticks.
        let receipt = &mut inputs.stages[Stage::ReceiptToFold as usize];
        receipt.buckets[0] = 0;
        receipt.buckets[1] = 100;
        let strict = strict_target_section(&inputs.stages);
        assert_eq!(strict.tiles[3].value, "LIFETIME FAIL · session UNKNOWN");
        assert_eq!(strict.tiles[3].status, Light::Red);
    }

    /// Regression: 2026-11-13 (B3 review round 3). The drain_frame_post tile
    /// said "not in any other stage", but the time a post step holds the
    /// drain is also in every later frame's ring dwell and receipt-to-fold,
    /// so an operator adding the stages counted it twice or more. The tile
    /// and the operational note now say so.
    #[test]
    fn test_regression_b3_drain_frame_post_text_warns_of_the_ring_dwell_overlap() {
        let inputs = all_down_inputs(false);
        let strict = strict_target_section(&inputs.stages);
        let post = strict
            .tiles
            .iter()
            .find(|tile| tile.label == stage_label(Stage::DrainFramePost))
            .expect("the drain_frame_post strict tile");
        assert!(!post.detail.contains("not in any other stage"));
        assert!(post.detail.contains("ring_dwell"));
        assert!(post.detail.contains("do not add them"));
        let operational = speed_section(&inputs.stages, None);
        assert!(operational.note.contains("ring dwell"));
        assert!(operational.note.contains("drain_frame_post"));
    }

    /// 2026-11-17 (plan ITEM DT "PR 0, measure first"): the sampled inline
    /// depth stage gets an operational tile labelled as sampled and
    /// diagnostic, no strict-target tile, and the note says it is already
    /// inside the frame and tick stages.
    #[test]
    fn test_drain_inline_depth_is_a_sampled_diagnostic_tile_only() {
        let inputs = all_down_inputs(false);
        let label = stage_label(Stage::DrainInlineDepth);
        assert!(label.contains("1 in 64 sampled"));
        assert!(label.contains("(diagnostic)"));
        let operational = speed_section(&inputs.stages, None);
        assert!(operational.tiles.iter().any(|tile| tile.label == label));
        assert!(operational.note.contains("drain_inline_depth"));
        assert!(
            operational
                .note
                .contains("already inside the frame and tick stages")
        );
        let strict = strict_target_section(&inputs.stages);
        assert!(strict.tiles.iter().all(|tile| tile.label != label));
    }

    #[test]
    fn test_response_capture_contract_is_not_a_sample_timestamp() {
        let inputs = all_down_inputs(false);
        let response = build_sections(&inputs);
        let encoded = serde_json::to_value(&response).expect("plain serializable response");
        assert_eq!(encoded["evidence_version"], 1);
        assert_eq!(encoded["captured_at_unix_ms"], inputs.captured_at_unix_ms);
        let strict = response.sections.last().expect("strict section");
        assert!(strict.tiles.iter().all(|tile| tile.status == Light::Grey));
        assert!(strict.note.contains("freshness"));
        assert!(
            minute_table_section(&QueryOutcome::Missing)
                .note
                .contains("not a requested-date session grid")
        );
    }

    const METRICS_SAMPLE: &str = "\
# HELP tv_hot_path_stage_max_ns_75s worst sample
# TYPE tv_hot_path_stage_max_ns_75s gauge
tv_hot_path_stage_max_ns_75s{stage=\"socket_to_wal\"} 32768
tv_hot_path_stage_max_ns_75s{stage=\"drain_main_frame\"} 1048576
tv_hot_path_stage_max_ns_75s{stage=\"no_such_stage\"} 7
tv_questdb_wal_apply_lag_max 42
tv_wal_unapplied_pinned_bytes 1073741824
tv_wal_unapplied_pinned_segments 8
tv_dhan_ws_reconnect_total{reason=\"idle\",slot=\"0\"} 2
tv_dhan_ws_reconnect_total{reason=\"auth_rejected\",slot=\"3\"} 1
tv_seal_spill_bytes 0
tv_seal_spill_refused_files NaN
tv_seal_spill_write_errors_total{stage=\"write\"} 0
tv_seal_spill_write_errors_total{stage=\"sync\"} 0
tv_unrelated_total 999
garbage line without a number x
";

    #[test]
    fn test_parse_metrics_text_reads_wanted_series_in_one_pass() {
        let r = parse_metrics_text(METRICS_SAMPLE);
        assert_eq!(r.stage_max_75s[Stage::SocketToWal as usize], Some(32_768));
        assert_eq!(
            r.stage_max_75s[Stage::DrainMainFrame as usize],
            Some(1_048_576)
        );
        assert_eq!(r.stage_max_75s[Stage::RingDwell as usize], None);
        assert_eq!(r.pinned_bytes, Some(1_073_741_824.0));
        assert_eq!(r.pinned_segments, Some(8.0));
        assert_eq!(r.reconnects, Some(3.0), "summed over label sets");
        assert_eq!(r.seal_spill_bytes, Some(0.0));
        assert_eq!(r.seal_refused_files, None, "NaN is skipped, never shown");
        assert_eq!(r.seal_write_errors, Some(0.0));
        assert_eq!(parse_metrics_text(""), ExporterReadings::default());
    }

    #[test]
    fn test_metric_names_match_the_producers() {
        // The literals here must equal what the producers publish; the
        // exported constants are used directly where they exist.
        assert_eq!(STAGE_MAX_75S_METRIC, "tv_hot_path_stage_max_ns_75s");
        assert_eq!(SEAL_SPILL_BYTES_METRIC, "tv_seal_spill_bytes");
        assert_eq!(
            SEAL_SPILL_WRITE_ERRORS_METRIC,
            "tv_seal_spill_write_errors_total"
        );
    }

    #[test]
    fn test_label_value_finds_one_label() {
        assert_eq!(
            label_value("stage=\"ring_dwell\"", "stage"),
            Some("ring_dwell")
        );
        assert_eq!(label_value("a=\"1\",stage=\"x\"", "stage"), Some("x"));
        assert_eq!(label_value("a=\"1\"", "stage"), None);
        assert_eq!(label_value("", "stage"), None);
    }

    #[test]
    fn test_metrics_scrape_url_for_every_address_shape() {
        use std::net::{Ipv4Addr, Ipv6Addr};
        assert_eq!(
            metrics_scrape_url_for(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), 9091),
            "http://10.0.0.5:9091/metrics"
        );
        assert_eq!(
            metrics_scrape_url_for(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9091),
            format!("http://{}:9091/metrics", Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            metrics_scrape_url_for(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 9091),
            "http://[::1]:9091/metrics"
        );
        assert_eq!(
            metrics_scrape_url_for(IpAddr::V6(Ipv6Addr::LOCALHOST), 1),
            "http://[::1]:1/metrics"
        );
    }

    #[test]
    fn test_apply_lag_light_pinned_bytes_light_reconnects_light() {
        assert_eq!(apply_lag_light(0), Light::Green);
        assert_eq!(apply_lag_light(10), Light::Green);
        assert_eq!(apply_lag_light(11), Light::Amber);
        assert_eq!(apply_lag_light(500), Light::Amber);
        assert_eq!(apply_lag_light(501), Light::Red);
        assert_eq!(
            pinned_bytes_light(0.0),
            Light::Grey,
            "zero is measured only at scans"
        );
        assert_eq!(pinned_bytes_light(1.0), Light::Amber);
        assert_eq!(pinned_bytes_light(PINNED_BYTES_RED_MIN), Light::Red);
        assert_eq!(reconnects_light(0.0), Light::Green);
        assert_eq!(reconnects_light(5.0), Light::Amber);
        assert_eq!(reconnects_light(6.0), Light::Red);
    }

    #[test]
    fn test_conservation_section_maps_each_row_and_never_shows_minus_one() {
        let outcome = rows(
            &[
                "trading_date_ist",
                "feed",
                "verdict",
                "reason",
                "accepted_rows",
                "db_tick_rows",
                "not_landed_rows",
                "shortfall",
                "ts",
                "count_reads",
            ],
            vec![
                vec![
                    json_str("2026-10-29T00:00:00.000000Z"),
                    json_str("dhan"),
                    json_str("match"),
                    json_str("exact"),
                    Value::from(64_349_753),
                    Value::from(64_349_753),
                    Value::from(0),
                    Value::from(0),
                    json_str("2026-10-29T15:49:02.891119Z"),
                    Value::from(3),
                ],
                vec![
                    json_str("2026-10-28T00:00:00.000000Z"),
                    json_str("dhan"),
                    json_str("unverified"),
                    json_str("db_unreadable"),
                    Value::from(10),
                    Value::from(-1),
                    Value::from(0),
                    Value::from(-3),
                ],
            ],
        );
        let section = conservation_section(&outcome, IST_0930_25);
        assert_eq!(section.tiles.len(), 3);
        assert_eq!(section.tiles[0].label, "Newest daily tick check");
        assert_eq!(section.tiles[0].value, "1 day ago");
        assert_eq!(section.tiles[0].status, Light::Green);
        assert_eq!(section.tiles[1].label, "2026-10-29 · dhan");
        assert_eq!(section.tiles[1].value, "row counts agree");
        assert_eq!(section.tiles[1].status, Light::Green);
        assert!(
            section.tiles[1]
                .detail
                .contains("accepted writes 64,349,753")
        );
        assert!(
            section.tiles[1]
                .detail
                .contains("checked 2026-10-29 15:49:02.891119 IST · count reads 3")
        );
        assert!(
            section.tiles[2]
                .detail
                .contains("checked unknown · count reads unknown")
        );
        assert_eq!(section.tiles[2].status, Light::Amber);
        assert!(
            section.tiles[2]
                .detail
                .contains("rows in live trade and quote tables unknown")
        );
        assert!(section.tiles[2].detail.contains("difference unknown"));
        assert!(section.tiles[2].detail.contains("reason db unreadable"));

        // The same rows read eight days later: old greens, so the freshness
        // tile goes amber.
        let late = conservation_section(&outcome, IST_0930_25 + 7 * 86_400);
        assert_eq!(late.tiles[0].value, "8 days ago");
        assert_eq!(late.tiles[0].status, Light::Amber);

        let none = conservation_section(&rows(&["verdict"], vec![]), IST_0930_25);
        assert_eq!(none.tiles[0].value, "no check in 14 days");
        assert_eq!(none.tiles[0].status, Light::Grey);
        let down = conservation_section(&QueryOutcome::Unreachable, IST_0930_25);
        assert_eq!(down.tiles[0].status, Light::Grey);
    }

    #[test]
    fn test_conservation_result_renders_historical_and_current_audits_from_stored_fields() {
        let columns = [
            "verdict",
            "reason",
            "accepted_rows",
            "db_tick_rows",
            "shortfall",
        ];
        let render = |sample: Value| {
            let row = sample.as_array().expect("audit row").clone();
            let section = conservation_section(&rows(&columns, vec![row]), IST_0930_25);
            let result = &section.tiles[1];
            (result.value.clone(), result.status)
        };
        for verdict in ["match", "unverified"] {
            let row = serde_json::json!([verdict, "within_counted_losses", 100, 0, 100]);
            assert_eq!(
                render(row),
                ("database shortfall still unverified".into(), Light::Amber)
            );
        }
        // Hours moved to the cold store were added back to the count.
        assert_eq!(
            render(serde_json::json!([
                "match",
                "exact_with_archive",
                100,
                100,
                0
            ])),
            render(serde_json::json!(["match", "exact", 100, 100, 0]))
        );
        // The note said archived rows were left out of a count that has them.
        let note = conservation_section(&QueryOutcome::Missing, IST_0930_25).note;
        assert!(note.contains("moved to the archive are added"), "{note}");
        assert_eq!(
            render(serde_json::json!([
                "match",
                "exact_with_archive",
                100,
                99,
                1
            ]))
            .1,
            Light::Amber
        );
        for row in [
            serde_json::json!(["match", "exact", 100, 99, 0]),
            serde_json::json!(["match", "exact", 100, 100, 1]),
            serde_json::json!(["match", "exact", null, null, null]),
            serde_json::json!(["match", "exact", 0, 0, 0]),
            serde_json::json!(["match", null, 99, 99, 0]),
        ] {
            assert_eq!(
                render(row),
                ("count agreement unverified".into(), Light::Amber)
            );
        }
        for (row, label, status) in [
            (
                serde_json::json!(["mismatch", "unexplained_shortfall", 4, 2, 2]),
                "fewer live rows than accepted writes",
                Light::Red,
            ),
            (
                serde_json::json!(["mismatch", "extra_db_rows", 100, 101, -1]),
                "more live rows than accepted writes",
                Light::Red,
            ),
            (
                serde_json::json!(["mismatch", null, 100, null, null]),
                "row counts differ",
                Light::Red,
            ),
            (
                serde_json::json!(["partial", "process_started_mid_day", 1, 2, -1]),
                "partial session counts",
                Light::Amber,
            ),
            (
                serde_json::json!([null, null, null, null, null]),
                "unknown result",
                Light::Grey,
            ),
        ] {
            assert_eq!(render(row), (label.into(), status));
        }
    }

    /// A day counted again later in the evening shows its newest row only.
    #[test]
    fn test_conservation_section_shows_one_row_a_day() {
        let row = |day: &str, feed: &str, verdict: &str| {
            vec![json_str(day), json_str(feed), json_str(verdict)]
        };
        let outcome = rows(
            &["trading_date_ist", "feed", "verdict"],
            vec![
                row("2026-10-29T00:00:00.000000Z", "dhan", "mismatch"),
                row("2026-10-29T00:00:00.000000Z", "dhan", "unverified"),
                row("2026-10-29T00:00:00.000000Z", "other", "partial"),
                row("2026-10-28T00:00:00.000000Z", "dhan", "partial"),
            ],
        );
        let section = conservation_section(&outcome, IST_0930_25);
        let shown: Vec<_> = section.tiles[1..]
            .iter()
            .map(|t| (t.label.as_str(), t.status))
            .collect();
        assert_eq!(
            shown,
            [
                ("2026-10-29 · dhan", Light::Red),
                ("2026-10-29 · other", Light::Amber),
                ("2026-10-28 · dhan", Light::Amber),
            ]
        );
        // Rows with no readable day are all kept.
        let unknown = rows(&["verdict"], vec![vec![json_str("partial")]; 2]);
        assert_eq!(conservation_section(&unknown, IST_0930_25).tiles.len(), 3);
    }

    #[test]
    fn test_conservation_section_explains_uncertain_reads_even_when_counts_agree() {
        let columns = [
            "verdict",
            "reason",
            "accepted_rows",
            "db_tick_rows",
            "shortfall",
        ];
        for (reason, expected) in [
            ("archived_partition", "archive verified, full count unknown"),
            ("archive_coverage_unknown", "archive status unknown"),
            (
                "destination_wal_unverified",
                "database write progress unconfirmed",
            ),
            ("admissions_changed", "new writes arrived during the count"),
            ("future_reason", "count agreement unverified"),
        ] {
            let row = vec![
                json_str("unverified"),
                json_str(reason),
                12.into(),
                12.into(),
                0.into(),
            ];
            let section = conservation_section(&rows(&columns, vec![row]), IST_0930_25);
            let tile = &section.tiles[1];
            assert_eq!((tile.value.as_str(), tile.status), (expected, Light::Amber));
            assert!(
                tile.detail
                    .contains("rows in live trade and quote tables 12")
            );
            assert!(tile.detail.contains(&reason.replace('_', " ")));
        }
    }

    #[test]
    fn test_apply_lag_tile_database_caught_up_and_database_not_answering() {
        let mut inputs = all_down_inputs(true);
        // A last reading of 0 taken before the database stopped answering is
        // not shown green.
        inputs.apply_lag = Some(0);
        inputs.suspended_tables = Some(0);
        assert!(database_not_answering(&inputs));
        assert!(!database_caught_up(&inputs));
        let stale = apply_lag_tile(&inputs);
        assert_eq!(
            (stale.value.as_str(), stale.status),
            ("not known", Light::Grey)
        );
        // The database answers: the reading counts.
        inputs.gaps = rows(&["count", "sum"], vec![vec![Value::from(0), Value::Null]]);
        assert!(!database_not_answering(&inputs));
        assert!(database_caught_up(&inputs));
        let live = apply_lag_tile(&inputs);
        assert_eq!(
            (live.value.as_str(), live.status),
            ("0 transactions", Light::Green)
        );
        inputs.apply_lag = Some(11);
        assert!(!database_caught_up(&inputs));
        assert_eq!(apply_lag_tile(&inputs).status, Light::Amber);
        // A stopped table is red whatever the lag reads, and never caught up.
        inputs.apply_lag = Some(2);
        inputs.suspended_tables = Some(1);
        assert!(!database_caught_up(&inputs));
        let stopped = apply_lag_tile(&inputs);
        assert_eq!(
            (stopped.value.as_str(), stopped.status),
            ("1 table(s) stopped", Light::Red)
        );
        // An unknown suspended count is not "none": grey, not caught up.
        inputs.suspended_tables = None;
        assert!(!database_caught_up(&inputs));
        assert_eq!(apply_lag_tile(&inputs).status, Light::Grey);
        // Unknown (watcher blind) is grey, not 0.
        inputs.apply_lag = None;
        inputs.suspended_tables = Some(0);
        assert!(!database_caught_up(&inputs));
        let unknown = apply_lag_tile(&inputs);
        assert_eq!(
            (unknown.value.as_str(), unknown.status),
            ("not known", Light::Grey)
        );
    }

    #[test]
    fn test_fresh_wal_reading_withdraws_a_reading_older_than_two_and_a_half_polls() {
        let now = 1_793_352_625;
        let fresh_max = i64::try_from(APPLY_LAG_FRESH_MAX_SECS).unwrap_or(i64::MAX);
        assert_eq!(fresh_max, 150, "2.5 x the 60 s watcher poll");
        assert_eq!(
            fresh_wal_reading(Some(3), Some(0), Some(now - fresh_max), now),
            (Some(3), Some(0))
        );
        // Kept through failed polls past the window: unknown, never current.
        assert_eq!(
            fresh_wal_reading(Some(3), Some(0), Some(now - fresh_max - 1), now),
            (None, None)
        );
        // No stamp (withdrawn or never published) is unknown.
        assert_eq!(fresh_wal_reading(Some(3), Some(0), None, now), (None, None));
        // A clock step cannot turn unproven age into a fresh green reading.
        for stamp in [now + 1, now + 30, 0, -1, i64::MIN, i64::MAX] {
            assert_eq!(
                fresh_wal_reading(Some(3), Some(0), Some(stamp), now),
                (None, None),
                "unusable timestamp {stamp}",
            );
        }
        assert_eq!(
            fresh_wal_reading(Some(3), Some(0), Some(now), now),
            (Some(3), Some(0)),
        );
    }

    #[test]
    fn test_candle_save_delay_tile_adds_the_boxes_up_and_gives_no_verdict() {
        let boxes = tickvault_storage::candle_save_delay::CANDLE_SAVE_DELAY_BOXES;
        assert_eq!(boxes, ["5s", "1m", "5m", "1h", "over_1h"]);
        let text: String = boxes
            .iter()
            .zip([1_000, 200, 30, 4, 5])
            .map(|(b, n)| format!("tv_candle_save_delay_total{{within=\"{b}\"}} {n}\n"))
            .collect();
        let read = parse_metrics_text(&text);
        let tile = candle_save_delay_tile(Some(&read));
        assert_eq!((tile.value.as_str(), tile.status), ("1,230", Light::Grey));
        assert!(tile.detail.starts_with("9 took longer"), "{}", tile.detail);
        let nothing = parse_metrics_text("");
        let tile = candle_save_delay_tile(Some(&nothing));
        assert_eq!(
            (tile.value.as_str(), tile.status),
            (NOT_REPORTED, Light::Grey)
        );
        assert_eq!(candle_save_delay_tile(None).status, Light::Grey);
    }

    #[test]
    fn test_sockets_now_tile_every_case() {
        assert_eq!(
            sockets_now_tile(true, true, None, Some(5)).status,
            Light::Grey
        );
        assert_eq!(
            sockets_now_tile(false, false, Some(0), Some(5)).status,
            Light::Grey
        );
        // Five tasks running but none delivering is red: a task in backoff is
        // not a connected socket.
        let dead = sockets_now_tile(true, true, Some(0), Some(5));
        assert_eq!(dead.status, Light::Red);
        assert!(dead.detail.ends_with("; 5 connection task(s) running"));
        // Regression: one of five delivering used to read green.
        let partial = sockets_now_tile(true, true, Some(1), Some(5));
        assert_eq!(
            (partial.value.as_str(), partial.status),
            ("1", Light::Amber)
        );
        assert!(partial.detail.contains("not every socket"));
        assert_eq!(
            sockets_now_tile(true, true, Some(5), Some(5)).status,
            Light::Green
        );
        // After 15:30 a socket of cash or expiring contracts may be quiet.
        assert_eq!(
            sockets_now_tile(true, false, Some(1), Some(5)).status,
            Light::Green
        );
        let up = sockets_now_tile(true, true, Some(4), None);
        assert_eq!((up.value.as_str(), up.status), ("4", Light::Green));
        assert_eq!(up.detail, "delivered in the last 10 s");
    }

    #[test]
    fn test_sockets_delivering_counts_only_stamps_inside_the_window() {
        let now = 1_793_352_625_000_i64;
        let window = i64::try_from(SIBLING_LIVE_EVIDENCE_SECS * 1_000).unwrap_or(0);
        let stamps = [
            0,                                // never delivered
            now,                              // just now
            now - window,                     // at the edge: counted
            now - window - 1,                 // just outside: not counted
            now + SIBLING_FUTURE_SKEW_MS,     // ahead within the skew: counted
            now + SIBLING_FUTURE_SKEW_MS + 1, // too far ahead: not counted
            -7,                               // nonsense: not counted
        ];
        assert_eq!(sockets_delivering(&stamps, now), 3);
        assert_eq!(sockets_delivering(&[], now), 0);
    }

    #[test]
    fn test_connections_section_absent_counter_and_zero_closed_gaps_are_grey() {
        let mut inputs = all_down_inputs(true);
        inputs.exporter = Some(ExporterReadings::default());
        inputs.gaps = rows(&["count", "sum"], vec![vec![Value::from(0), Value::Null]]);
        let section = connections_section(&inputs);
        assert_eq!(section.tiles.len(), 3);
        for tile in &section.tiles {
            assert_eq!(
                tile.status,
                Light::Grey,
                "{} must carry no verdict",
                tile.label
            );
        }
        assert_eq!(section.tiles[1].value, NOT_REPORTED);
        assert_eq!(section.tiles[2].value, "0");
    }

    #[test]
    fn test_conservation_freshness_tile_unknown_day_and_today() {
        let cols = vec!["trading_date_ist".to_string()];
        let unknown = conservation_freshness_tile(&cols, &[vec![Value::Null]], IST_0930_25);
        assert_eq!(
            (unknown.value.as_str(), unknown.status),
            ("unknown day", Light::Grey)
        );
        let today = conservation_freshness_tile(
            &cols,
            &[vec![json_str("2026-10-30T00:00:00.000000Z")]],
            IST_0930_25,
        );
        assert_eq!(
            (today.value.as_str(), today.status),
            ("today", Light::Green)
        );
        let four = conservation_freshness_tile(
            &cols,
            &[vec![json_str("2026-10-26T00:00:00.000000Z")]],
            IST_0930_25,
        );
        assert_eq!(
            (four.value.as_str(), four.status),
            ("4 days ago", Light::Green)
        );
    }

    #[test]
    fn test_conservation_freshness_tile_flags_future_date_at_midnight() {
        let columns = vec!["trading_date_ist".to_string()];
        let rows = vec![vec![json_str("2026-10-31T00:00:00.000000Z")]];
        let midnight = parse_ts_secs("2026-10-31T00:00:00.000000Z").expect("fixture timestamp");
        let future = conservation_freshness_tile(&columns, &rows, midnight - 1);
        assert_eq!(
            (future.value.as_str(), future.status),
            ("future trading date", Light::Amber)
        );
        let today = conservation_freshness_tile(&columns, &rows, midnight);
        assert_eq!(
            (today.value.as_str(), today.status),
            ("today", Light::Green)
        );
    }

    #[test]
    fn test_every_unreadable_source_is_grey_never_green() {
        // The false-OK guard: with every source down nothing may read green.
        for market_open in [true, false] {
            let resp = build_sections(&all_down_inputs(market_open));
            assert_eq!(resp.sections.len(), 14);
            for tile in all_tiles(&resp) {
                assert_eq!(
                    tile.status,
                    Light::Grey,
                    "{} read {:?} with every source down",
                    tile.label,
                    tile.status
                );
            }
        }
    }

    #[test]
    fn test_cas_section_states_and_strict_section_order() {
        use tickvault_storage::cas_persistence::CasLiveSnapshot;
        let now_utc = 1_796_724_030_i64;
        let disabled = cas_section(
            &CasLiveSnapshot::default(),
            now_utc,
            0,
            0,
            false,
            false,
            false,
        );
        assert_eq!(disabled.title, "Closing auction (CAS)");
        assert!(disabled.tiles.iter().all(|t| t.status == Light::Grey));

        // Active with 0 packets in this window (even with Day-1 cumulative total > 0!):
        // MUST show Amber on BOTH tiles (state="awaiting packets" AND packets tile Amber).
        let awaiting = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: true,
                overlay_subscribed: 215,
                session_day_ist: 20_261_209,
                stock_packets: 500,
                rows_staged: 500,
                rows_encoded: 500,
                window_start_packets: 500,
                last_packet_utc_secs: now_utc - 86_400,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            215,
            true,
            true,
            false,
        );
        assert_eq!(awaiting.tiles[0].status, Light::Amber);
        assert_eq!(awaiting.tiles[0].value, "awaiting packets");
        assert_eq!(
            awaiting.tiles[1].status,
            Light::Amber,
            "Day-2+ active window with 0 window packets must not paint packets tile false-GREEN"
        );

        // Active with 0 total packets: both tiles Amber.
        let awaiting_fresh = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: true,
                overlay_subscribed: 215,
                session_day_ist: 20_261_209,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            215,
            true,
            true,
            false,
        );
        assert_eq!(awaiting_fresh.tiles[0].status, Light::Amber);
        assert_eq!(awaiting_fresh.tiles[0].value, "awaiting packets");
        assert_eq!(awaiting_fresh.tiles[1].status, Light::Amber);

        // Active with fresh packets (< 60s old) and 100% persisted: Green/Green.
        let active = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: true,
                overlay_subscribed: 215,
                session_day_ist: 20_261_209,
                stock_packets: 500,
                index_id_packets: 20,
                index_name_packets: 5,
                rows_staged: 525,
                rows_encoded: 525,
                last_packet_utc_secs: now_utc - 10,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            215,
            true,
            true,
            false,
        );
        assert_eq!(active.tiles[0].status, Light::Green);
        assert_eq!(active.tiles[1].status, Light::Green);

        // Active with packets > 0 but unknown age (last_packet_utc_secs == 0): Amber.
        let unknown_age = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: true,
                overlay_subscribed: 215,
                session_day_ist: 20_261_209,
                stock_packets: 10,
                rows_staged: 10,
                rows_encoded: 10,
                last_packet_utc_secs: 0,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            215,
            true,
            true,
            false,
        );
        assert_eq!(unknown_age.tiles[0].status, Light::Amber);
        assert_eq!(unknown_age.tiles[0].value, "capturing (age unknown)");

        // Active mid-window stall (> 60s since last packet): Amber "capturing (quiet)".
        let stalled = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: true,
                overlay_subscribed: 215,
                session_day_ist: 20_261_209,
                stock_packets: 10,
                rows_staged: 10,
                rows_encoded: 10,
                last_packet_utc_secs: now_utc - 120,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            215,
            true,
            true,
            false,
        );
        assert_eq!(stalled.tiles[0].status, Light::Amber);
        assert_eq!(stalled.tiles[0].value, "capturing (quiet)");

        // Unkeyable cas_snapshots table surfaces Amber "table not ready".
        let unkeyable = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: true,
                overlay_subscribed: 215,
                session_day_ist: 20_261_209,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            215,
            true,
            false,
            true,
        );
        assert_eq!(unkeyable.tiles[0].status, Light::Amber);
        assert_eq!(unkeyable.tiles[0].value, "table not ready");

        // Wave-22: Armed write gate with table not yet keyed surfaces Amber "table setup pending".
        let setup_pending = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: true,
                overlay_subscribed: 215,
                session_day_ist: 20_261_209,
                stock_packets: 10,
                rows_staged: 10,
                rows_encoded: 10,
                last_packet_utc_secs: now_utc - 5,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            215,
            true,
            false,
            false,
        );
        assert_eq!(setup_pending.tiles[0].status, Light::Amber);
        assert_eq!(setup_pending.tiles[0].value, "table setup pending");
        assert_eq!(setup_pending.tiles[1].status, Light::Amber);

        // Wave-22: Supervisor live overlay dropped to 0 mid-window while window_active=true.
        let overlay_dropped = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: true,
                overlay_subscribed: 215,
                session_day_ist: 20_261_209,
                stock_packets: 50,
                rows_staged: 50,
                rows_encoded: 50,
                last_packet_utc_secs: now_utc - 5,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            0,
            true,
            true,
            false,
        );
        assert_eq!(overlay_dropped.tiles[0].status, Light::Amber);
        assert_eq!(overlay_dropped.tiles[0].value, "overlay dropped");
        assert_eq!(overlay_dropped.tiles[1].status, Light::Amber);

        // Post-restart on-disk backlog (total == 0, dlq_on_disk_files > 0): Amber packets tile with bytes.
        let disk_backlog = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: false,
                dlq_on_disk_files: 2,
                dlq_on_disk_bytes: 4_096,
                held_spill_files: 1,
                held_spill_bytes: 1_024,
                dlq_corrupt_files: 1,
                dlq_corrupt_bytes: 512,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            0,
            true,
            true,
            false,
        );
        assert_eq!(disk_backlog.tiles[1].status, Light::Amber);
        assert!(
            disk_backlog.tiles[1]
                .detail
                .contains("3 file(s) waiting on disk"),
            "detail: {}",
            disk_backlog.tiles[1].detail
        );
        assert!(
            disk_backlog.tiles[1]
                .detail
                .contains("1 quarantined fallback file(s)"),
            "detail: {}",
            disk_backlog.tiles[1].detail
        );

        // Wave-25: cover remaining detail branches in `cas_section`:
        // (1) live packets > 0 alongside waiting disk files & quarantined fallback files;
        // (2) total == 0 with spilled, WAL-deferred, DLQ-rescued/replayed, and dropped rows.
        let live_with_disk = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: true,
                overlay_subscribed: 215,
                session_day_ist: 20_261_209,
                stock_packets: 120,
                rows_staged: 120,
                rows_encoded: 120,
                last_packet_utc_secs: now_utc - 5,
                dlq_on_disk_files: 1,
                dlq_on_disk_bytes: 2_048,
                dlq_corrupt_files: 1,
                dlq_corrupt_bytes: 512,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            215,
            true,
            true,
            false,
        );
        assert_eq!(live_with_disk.tiles[1].status, Light::Amber);
        assert!(
            live_with_disk.tiles[1]
                .detail
                .contains("1 file(s) waiting on disk"),
            "detail: {}",
            live_with_disk.tiles[1].detail
        );
        assert!(
            live_with_disk.tiles[1]
                .detail
                .contains("1 quarantined fallback file(s)"),
            "detail: {}",
            live_with_disk.tiles[1].detail
        );

        let zero_live_all_counters = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                rows_spilled: 4,
                rows_wal_deferred: 3,
                dlq_rescued: 2,
                dlq_replayed: 1,
                rows_dropped_invalid_wire: 5,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            0,
            true,
            true,
            false,
        );
        assert_eq!(zero_live_all_counters.tiles[1].status, Light::Amber);
        for needle in [
            "queued for replay 4",
            "deferred to replay log 3",
            "rescued to fallback 2 (replayed 1)",
            "dropped 5 invalid",
        ] {
            assert!(
                zero_live_all_counters.tiles[1].detail.contains(needle),
                "expected '{needle}' in detail: {}",
                zero_live_all_counters.tiles[1].detail
            );
        }

        // Wave-23: quarantined-only (0 waiting) omits "0 file(s) waiting on disk";
        // post-restart WAL refold encode_failed (total == 0) still surfaces Amber;
        // mid-window breaker_tripped turns packets_tile Amber too.
        let corrupt_only = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                dlq_corrupt_files: 1,
                dlq_corrupt_bytes: 256,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            0,
            true,
            true,
            false,
        );
        assert_eq!(corrupt_only.tiles[1].status, Light::Amber);
        assert!(
            !corrupt_only.tiles[1].detail.contains("waiting on disk"),
            "detail: {}",
            corrupt_only.tiles[1].detail
        );
        assert!(
            corrupt_only.tiles[1]
                .detail
                .contains("1 quarantined fallback file(s)")
        );

        let zero_live_encode_err = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                rows_encode_failed: 2,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            0,
            true,
            true,
            false,
        );
        assert_eq!(zero_live_encode_err.tiles[1].status, Light::Amber);
        assert!(
            zero_live_encode_err.tiles[1]
                .detail
                .contains("2 encode errors")
        );

        let aborted_mid = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: false,
                session_day_ist: 20_261_211,
                breaker_804_day_ist: 20_261_211,
                stock_packets: 50,
                rows_staged: 50,
                rows_encoded: 50,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            804,
            0,
            true,
            true,
            false,
        );
        assert_eq!(aborted_mid.tiles[0].status, Light::Amber);
        assert_eq!(aborted_mid.tiles[1].status, Light::Amber);

        // Closed window with unsaved + dropped + encode_failed + spilled + WAL-deferred + DLQ rows: Amber.
        let degraded = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                window_active: false,
                session_day_ist: 20_261_209,
                stock_packets: 100,
                rows_staged: 99,
                rows_encoded: 88,
                rows_spilled: 4,
                rows_wal_deferred: 2,
                dlq_rescued: 2,
                dlq_replayed: 1,
                rows_encode_failed: 1,
                rows_dropped_non_finite: 1,
                rows_dropped_invalid_wire: 2,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            0,
            true,
            true,
            false,
        );
        assert_eq!(degraded.tiles[1].status, Light::Amber);
        let detail = degraded.tiles[1].detail.as_str();
        assert!(detail.contains("queued for replay 4"), "detail: {detail}");
        assert!(
            detail.contains("deferred to replay log 2"),
            "detail: {detail}"
        );
        assert!(
            detail.contains("rescued to fallback 2 (replayed 1)"),
            "detail: {detail}"
        );
        assert!(detail.contains("dropped 3 invalid"), "detail: {detail}");
        assert!(detail.contains("1 encode errors"), "detail: {detail}");
        assert!(detail.contains("3 unsaved"), "detail: {detail}");

        // 804 breaker day, 806 data plan, and 805 connection cap all surface Amber.
        let paused_804 = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                session_day_ist: 20_261_209,
                breaker_804_day_ist: 20_261_209,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            0,
            true,
            true,
            false,
        );
        assert_eq!(paused_804.tiles[0].status, Light::Amber);
        assert_eq!(paused_804.tiles[0].value, "paused by safety limit");

        let paused_806 = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                session_day_ist: 20_261_209,
                breaker_804_day_ist: 20_261_209,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            tickvault_common::constants::DATA_API_NOT_SUBSCRIBED,
            0,
            true,
            true,
            false,
        );
        assert_eq!(paused_806.tiles[0].status, Light::Amber);
        assert_eq!(paused_806.tiles[0].value, "paused by data plan");

        let paused_805 = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                session_day_ist: 20_261_209,
                breaker_804_day_ist: 20_261_209,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            tickvault_common::constants::DATA_API_EXCEEDED_ACTIVE_CONNECTIONS,
            0,
            true,
            true,
            false,
        );
        assert_eq!(paused_805.tiles[0].status, Light::Amber);
        assert_eq!(paused_805.tiles[0].value, "paused by connection limit");

        // Next session day clears yesterday's 806 banner back to standby.
        let next_day = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                session_day_ist: 20_261_210,
                breaker_804_day_ist: 20_261_209,
                cohort_universe_len: 869,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            tickvault_common::constants::DATA_API_NOT_SUBSCRIBED,
            0,
            true,
            true,
            false,
        );
        assert_eq!(next_day.tiles[0].status, Light::Grey);
        assert_eq!(next_day.tiles[0].value, "standby");
        assert!(
            next_day.tiles[0]
                .detail
                .contains("869 eligible instruments ready")
        );

        // Every CAS section state must stay 100% free of banned internal tokens.
        for section in [
            &disabled,
            &awaiting,
            &awaiting_fresh,
            &active,
            &unknown_age,
            &stalled,
            &unkeyable,
            &setup_pending,
            &overlay_dropped,
            &disk_backlog,
            &degraded,
            &paused_804,
            &paused_806,
            &paused_805,
            &next_day,
        ] {
            let body = serde_json::to_string(section)
                .expect("serializes")
                .to_ascii_lowercase();
            for banned in [
                "tv_",
                "questdb",
                "prometheus",
                "tokio",
                "crates/",
                ".rs",
                "wal",
            ] {
                assert!(
                    !body.contains(banned),
                    "CAS section contains banned token {banned:?}: {body}"
                );
            }
        }
    }

    #[test]
    fn test_build_sections_full_inputs_give_every_section_a_verdict() {
        let mut inputs = all_down_inputs(true);
        inputs.exporter = Some(parse_metrics_text(METRICS_SAMPLE));
        inputs.ticks = rows(
            &["ts", "count"],
            (0..15)
                .map(|m| {
                    vec![
                        json_str(&ist_literal(IST_0930_25 - 25 - (15 - m) * 60)),
                        Value::from(1_000),
                    ]
                })
                .collect(),
        );
        inputs.quotes = rows(&["ts", "count"], vec![]);
        inputs.gaps = rows(
            &["count", "sum"],
            vec![vec![Value::from(2), Value::from(75)]],
        );
        inputs.minute_table = QueryOutcome::Missing;
        inputs.apply_lag = Some(42);
        inputs.suspended_tables = Some(0);
        inputs.sockets_delivering = Some(3);
        inputs.connection_tasks = Some(5);
        let resp = build_sections(&inputs);
        let by_label = |label: &str| {
            all_tiles(&resp)
                .into_iter()
                .find(|t| t.label == label)
                .unwrap_or_else(|| panic!("no tile {label}"))
                .clone()
        };
        let last = by_label("Trades readable in the database, last full minute");
        assert_eq!((last.value.as_str(), last.status), ("1,000", Light::Green));
        let lag = by_label("Database catch-up queue");
        assert_eq!(
            (lag.value.as_str(), lag.status),
            ("42 transactions", Light::Amber)
        );
        let pinned = by_label("Kept on disk until the database confirms");
        assert_eq!(
            (pinned.value.as_str(), pinned.status),
            ("1.0 GB", Light::Amber)
        );
        assert!(pinned.detail.starts_with("8 file(s)"));
        let reconnects = by_label("Socket reconnects since the app started");
        assert_eq!(
            (reconnects.value.as_str(), reconnects.status),
            ("3", Light::Amber)
        );
        let gaps = by_label("Connection gaps closed today");
        assert_eq!((gaps.value.as_str(), gaps.status), ("2", Light::Amber));
        assert_eq!(
            gaps.detail,
            "1m 15s down in total; a gap still open is not counted"
        );
        let sockets = by_label("Feed sockets delivering data now");
        // Three of five delivering at 09:30 is not a healthy feed.
        assert_eq!(
            (sockets.value.as_str(), sockets.status),
            ("3", Light::Amber)
        );
        let refused = by_label("Candle files set aside");
        assert_eq!(refused.status, Light::Grey, "NaN reads as not reported");
        let overflow = by_label("Candle overflow files on disk");
        assert_eq!(
            (overflow.value.as_str(), overflow.status),
            ("0 bytes", Light::Grey)
        );
        let record = by_label("Per-minute speed record");
        assert_eq!(
            (record.value.as_str(), record.status),
            ("not yet available", Light::Grey)
        );
    }

    #[test]
    fn test_no_tile_shows_a_metric_name_library_or_path() {
        let mut inputs = all_down_inputs(true);
        inputs.exporter = Some(parse_metrics_text(METRICS_SAMPLE));
        let resp = build_sections(&inputs);
        let body = serde_json::to_string(&resp)
            .expect("serializes")
            .to_ascii_lowercase();
        for banned in [
            "tv_",
            "questdb",
            "prometheus",
            "tokio",
            "crates/",
            ".rs",
            "wal",
        ] {
            assert!(!body.contains(banned), "page text contains {banned:?}");
        }
    }

    #[test]
    fn test_minute_table_section_paints_stored_rows_as_grey_tiles() {
        let outcome = rows(
            &["ts", "stage", "p99_ns", "samples"],
            vec![vec![
                json_str("2026-10-30T09:29:00.000000Z"),
                json_str("socket_to_wal"),
                Value::from(32_768),
                Value::from(60_000),
            ]],
        );
        let section = minute_table_section(&outcome);
        assert_eq!(
            section.tiles[0].label,
            "2026-10-30T09:29:00.000000Z · socket_to_wal"
        );
        assert_eq!(section.tiles[0].value, "p99_ns 32768, samples 60000");
        assert_eq!(section.tiles[0].status, Light::Grey);
        let empty = minute_table_section(&rows(&["ts"], vec![]));
        assert_eq!(empty.tiles[0].value, "no rows in 24 hours");
        let refused = minute_table_section(&QueryOutcome::Refused);
        assert_eq!(refused.tiles[0].value, "could not read");
    }

    #[test]
    fn test_describe_row_handles_bools_nulls_and_no_numbers() {
        let cols = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let (label, value) = describe_row(&cols, &[Value::Null, Value::Bool(true), json_str("x")]);
        assert_eq!(label, "x");
        assert_eq!(value, "b true");
        let (label, value) = describe_row(&cols, &[Value::Null]);
        assert_eq!((label.as_str(), value.as_str()), ("row", "no numbers"));
    }

    #[test]
    fn test_human_nanos_human_bytes_human_secs_group_digits_format_signed() {
        assert_eq!(human_nanos(999), "999 ns");
        assert_eq!(human_nanos(1_500), "1.5 µs");
        assert_eq!(human_nanos(2_500_000), "2.5 ms");
        assert_eq!(human_nanos(3_000_000_000), "3.0 s");
        assert_eq!(human_bytes(0.0), "0 bytes");
        assert_eq!(human_bytes(f64::NAN), "0 bytes");
        assert_eq!(human_bytes(512.0), "512 bytes");
        assert_eq!(human_bytes(2048.0), "2.0 KB");
        assert_eq!(human_bytes(3.0 * 1024.0 * 1024.0), "3.0 MB");
        assert_eq!(human_secs(-5), "0s");
        assert_eq!(human_secs(59), "59s");
        assert_eq!(human_secs(3_725), "1h 2m 5s");
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(1_000), "1,000");
        assert_eq!(group_digits(u64::MAX), "18,446,744,073,709,551,615");
        assert_eq!(format_signed(-1_234), "-1,234");
        assert_eq!(format_signed(i64::MIN), "-9,223,372,036,854,775,808");
        assert_eq!(as_count(-3.0), 0);
        assert_eq!(as_count(f64::INFINITY), 0);
        assert_eq!(as_count(2.6), 3);
        assert_eq!(as_count(1e30), u64::MAX);
        assert_eq!(bound_text(QuantileBound::Overflow), "over 68 s");
    }

    #[test]
    fn test_short_text_cuts_on_a_character_boundary() {
        assert_eq!(short_text("abc"), "abc");
        let long = "é".repeat(70);
        let cut = short_text(&long);
        assert_eq!(cut.chars().count(), CELL_MAX_CHARS + 1);
        assert!(cut.ends_with('…'));
    }

    // -----------------------------------------------------------------------
    // Handler, against a mock that answers by what each request asks for
    // -----------------------------------------------------------------------

    fn test_state_with_port(http_port: u16) -> SharedAppState {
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

    /// Picks the canned body for one request line. Order matters:
    /// `tick_quotes` and `tick_conservation_audit` both contain `tick`.
    fn mock_body(request_line: &str) -> (&'static str, &'static str) {
        if request_line.contains("/metrics") {
            return ("text/plain", METRICS_SAMPLE);
        }
        if request_line.contains("table_columns") {
            return (
                "application/json",
                r#"{"query":"x","error":"table does not exist [table=hot_path_latency_minute]","position":0}"#,
            );
        }
        if request_line.contains("tick_conservation_audit") {
            return (
                "application/json",
                r#"{"columns":[{"name":"trading_date_ist"},{"name":"feed"},{"name":"verdict"},{"name":"reason"},{"name":"accepted_rows"},{"name":"db_tick_rows"},{"name":"not_landed_rows"},{"name":"shortfall"}],"dataset":[["2026-10-29T00:00:00.000000Z","dhan","mismatch","unexplained_shortfall",100,90,0,10],["2026-10-28T00:00:00.000000Z","dhan","unverified","archived_partition",5,2,0,3]]}"#,
            );
        }
        if request_line.contains("dhan_live_crossverify_daily") {
            return (
                "application/json",
                r#"{"columns":[{"name":"trading_date_ist"},{"name":"outcome"},{"name":"cells_diverged"}],"dataset":[["2026-10-29T00:00:00.000000Z","diverged",77]]}"#,
            );
        }
        if request_line.contains("feed_gap_audit") {
            return (
                "application/json",
                r#"{"columns":[{"name":"count"},{"name":"sum"}],"dataset":[[0,null]]}"#,
            );
        }
        (
            "application/json",
            r#"{"columns":[{"name":"ts"},{"name":"count"}],"dataset":[]}"#,
        )
    }

    /// A mock that answers every connection by its request line and counts
    /// the connections it served.
    async fn start_routing_mock() -> (u16, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let served = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&served);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let counter = Arc::clone(&counter);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let line = request.lines().next().unwrap_or("").to_string();
                    let (content_type, body) = mock_body(&line);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                    counter.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        (port, served)
    }

    #[tokio::test]
    async fn test_handler_reads_every_source_and_a_second_call_is_a_cache_hit() {
        let (port, served) = start_routing_mock().await;
        let state = test_state_with_port(port);
        assert!(state.set_metrics_scrape_url(format!("http://127.0.0.1:{port}/metrics")));
        assert!(
            !state.set_metrics_scrape_url("http://example.invalid/metrics".to_string()),
            "the first address wins"
        );

        let first = speed_health(State(state.clone())).await;
        assert_eq!(first.status(), axum::http::StatusCode::OK);
        assert_eq!(
            first
                .headers()
                .get(crate::response_cache::CACHE_MARKER_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("miss")
        );
        let body = axum::body::to_bytes(first.into_body(), 1024 * 1024)
            .await
            .expect("body");
        let parsed: Value = serde_json::from_slice(&body).expect("json");
        let text = parsed.to_string();
        assert!(
            text.contains("fewer live rows than accepted writes"),
            "conservation row read: {text}"
        );
        assert!(text.contains("archive verified, full count unknown"));
        assert!(text.contains("rows in live trade and quote tables 2 ·"));
        assert!(text.contains("1.0 GB"), "metrics page read: {text}");
        assert!(
            text.contains("not yet available"),
            "minute table missing: {text}"
        );
        assert!(text.contains("Connection gaps closed today"), "{text}");
        assert!(text.contains("2026-10-29: differences found"), "{text}");
        // 8 queries + table_columns + the metrics page; the missing minute
        // table is never queried for rows.
        let after_first = served.load(Ordering::SeqCst);
        assert_eq!(after_first, 10);

        let second = speed_health(State(state)).await;
        assert_eq!(
            second
                .headers()
                .get(crate::response_cache::CACHE_MARKER_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("hit")
        );
        let second_body = axum::body::to_bytes(second.into_body(), 1024 * 1024)
            .await
            .expect("body");
        assert_eq!(body, second_body);
        assert_eq!(
            served.load(Ordering::SeqCst),
            after_first,
            "a hit makes no request"
        );
    }

    #[test]
    fn test_set_metrics_scrape_url_first_wins_and_speed_health_cache_and_speed_health_refresh() {
        // The single-flight lock is free when nothing computes.
        assert!(
            test_state_with_port(1)
                .speed_health_refresh()
                .try_lock()
                .is_ok()
        );
        let state = test_state_with_port(1);
        assert_eq!(state.metrics_scrape_url(), None);
        assert!(state.speed_health_cache().get().is_none());
        assert!(state.set_metrics_scrape_url("http://10.0.0.1:9091/metrics".to_string()));
        assert!(!state.set_metrics_scrape_url("http://10.0.0.2:9091/metrics".to_string()));
        assert_eq!(
            state.metrics_scrape_url(),
            Some("http://10.0.0.1:9091/metrics")
        );
        state.speed_health_cache().put("{}".to_string());
        assert_eq!(state.speed_health_cache().get().as_deref(), Some("{}"));
    }

    #[tokio::test]
    async fn test_compute_speed_health_everything_down_answers_grey_without_panicking() {
        // Port 1 refuses at once; no metrics address is set.
        let state = test_state_with_port(1);
        assert_eq!(state.metrics_scrape_url(), None);
        let resp = compute_speed_health(&state).await;
        assert_eq!(resp.sections.len(), 14);
        for tile in all_tiles(&resp) {
            // The in-memory step counters may hold samples recorded by other
            // tests in this process; every database and metrics tile is grey.
            if !resp.sections[0].tiles.iter().any(|t| t == tile) {
                assert_eq!(tile.status, Light::Grey, "{}", tile.label);
            }
        }
    }

    /// With the feed reporting its connections, the page counts the sockets that
    /// deliver; and a request that waited for a running pass takes its answer.
    #[tokio::test]
    async fn test_speed_health_counts_sockets_and_shares_one_pass() {
        let state = test_state_with_port(1);
        state.health_status().set_websocket_connections(5);
        let resp = compute_speed_health(&state).await;
        assert_eq!(resp.sections.len(), 14);

        let flight = state.speed_health_refresh().lock().await;
        let waiting = tokio::spawn(speed_health(State(state.clone())));
        // Lets the request reach the lock held here.
        tokio::task::yield_now().await;
        state.speed_health_cache().put("{}".to_string());
        drop(flight);
        let answer = waiting.await.expect("answered");
        assert_eq!(answer.headers()["x-tv-cache"], "hit");
    }

    struct HttpFixtureReply {
        status: u16,
        body: Vec<u8>,
        chunked: bool,
    }

    /// Records each complete request before answering it. Unexpected requests
    /// are recorded too, so a forbidden rows query cannot hide behind a closed
    /// listener. Dropping the fixture stops its task, including on assertion failure.
    struct HttpFixture {
        base_url: String,
        requests: Arc<std::sync::Mutex<Vec<reqwest::Url>>>,
        writes: tokio::sync::mpsc::UnboundedReceiver<std::io::Result<()>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for HttpFixture {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl HttpFixture {
        async fn start(replies: Vec<HttpFixtureReply>) -> Self {
            use tokio::io::AsyncReadExt;

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind HTTP fixture");
            let base_url = format!("http://{}", listener.local_addr().expect("fixture address"));
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded = Arc::clone(&requests);
            let origin = base_url.clone();
            let (written, writes) = tokio::sync::mpsc::unbounded_channel();
            let task = tokio::spawn(async move {
                let mut replies = replies.into_iter();
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];
                    while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                        let count = stream
                            .read(&mut buffer)
                            .await
                            .expect("read fixture request");
                        assert_ne!(count, 0, "request ended before its headers");
                        request.extend_from_slice(&buffer[..count]);
                        assert!(request.len() <= 16 * 1024, "unexpectedly large request");
                    }
                    let request = std::str::from_utf8(&request).expect("ASCII HTTP request");
                    let mut line = request
                        .lines()
                        .next()
                        .expect("request line")
                        .split_whitespace();
                    assert_eq!(line.next(), Some("GET"));
                    let target = line.next().expect("request target");
                    let url = reqwest::Url::parse(&format!("{origin}{target}"))
                        .expect("fixture request URL");
                    recorded.lock().expect("request log").push(url);
                    let reply = replies.next().unwrap_or(HttpFixtureReply {
                        status: 500,
                        body: b"unexpected request".to_vec(),
                        chunked: false,
                    });
                    written
                        .send(write_fixture_reply(&mut stream, reply).await)
                        .expect("fixture result receiver");
                }
            });
            Self {
                base_url,
                requests,
                writes,
                task,
            }
        }

        fn requests(&self) -> Vec<reqwest::Url> {
            self.requests.lock().expect("request log").clone()
        }

        async fn assert_replies_written(&mut self, count: usize) {
            for _ in 0..count {
                tokio::time::timeout(std::time::Duration::from_secs(5), self.writes.recv())
                    .await
                    .expect("fixture must finish writing its reply")
                    .expect("fixture task exited before reporting its reply")
                    .expect("fixture must write the entire reply without an I/O error");
            }
        }
    }

    async fn write_fixture_reply(
        stream: &mut tokio::net::TcpStream,
        reply: HttpFixtureReply,
    ) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;

        let framing = if reply.chunked {
            "Transfer-Encoding: chunked".to_string()
        } else {
            format!("Content-Length: {}", reply.body.len())
        };
        let header = format!(
            "HTTP/1.1 {} Fixture\r\nContent-Type: text/plain\r\n{framing}\r\nConnection: close\r\n\r\n",
            reply.status
        );
        if reply.chunked {
            stream.write_all(header.as_bytes()).await?;
            // Independent of the production limit and far smaller than it:
            // the reader has to accumulate many HTTP chunks before refusing.
            let chunks = reply.body.chunks(64 * 1024);
            let count = chunks.len();
            let mut frame = Vec::with_capacity(64 * 1024 + 32);
            for (index, chunk) in chunks.enumerate() {
                frame.clear();
                frame.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
                frame.extend_from_slice(chunk);
                frame.extend_from_slice(b"\r\n");
                if index + 1 == count {
                    // Send the final data byte and chunk terminator together,
                    // before the over-limit reader deliberately closes.
                    frame.extend_from_slice(b"0\r\n\r\n");
                }
                stream.write_all(&frame).await?;
            }
            if count == 0 {
                stream.write_all(b"0\r\n\r\n").await?;
            }
        } else {
            // A 503 reader can close after the status line, so send these
            // small fixtures' headers and body in the same write.
            let mut response = header.into_bytes();
            response.extend_from_slice(&reply.body);
            stream.write_all(&response).await?;
        }
        Ok(())
    }

    fn fixture_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("loopback HTTP client")
    }

    fn metrics_body_of_length(length: usize) -> Vec<u8> {
        let prefix = b"tv_seal_spill_bytes 42\n# ";
        let mut body = vec![b'x'; length];
        body[..prefix.len()].copy_from_slice(prefix);
        body[length - 1] = b'\n';
        body
    }

    async fn fetch_fixture_metrics(fixture: &HttpFixture) -> Option<String> {
        let client = fixture_client();
        let url = format!("{}/metrics", fixture.base_url);
        let started = tokio::time::Instant::now();
        let result = fetch_metrics_text(&client, Some(&url)).await;
        // None also means timeout: that must fail these refusal tests rather
        // than masquerade as the status or size guard being exercised.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(METRICS_SCRAPE_TIMEOUT_SECS),
            "metrics fixture exceeded the production request timeout"
        );
        result
    }

    #[tokio::test]
    async fn test_fetch_metrics_text_accepts_exactly_16_mib_without_truncation() {
        // The protocol contract, independent of METRICS_SCRAPE_MAX_BYTES.
        let expected = metrics_body_of_length(16 * 1024 * 1024);
        let mut fixture = HttpFixture::start(vec![HttpFixtureReply {
            status: 200,
            body: expected.clone(),
            chunked: true,
        }])
        .await;
        let body = fetch_fixture_metrics(&fixture)
            .await
            .expect("exactly 16 MiB is allowed");
        fixture.assert_replies_written(1).await;
        assert_eq!(body.len(), expected.len());
        assert!(
            body.as_bytes() == expected.as_slice(),
            "metrics body changed or was truncated"
        );
        let requests = fixture.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path(), "/metrics");
    }

    #[tokio::test]
    async fn test_fetch_metrics_text_refuses_chunked_16_mib_plus_one_whole() {
        let mut fixture = HttpFixture::start(vec![HttpFixtureReply {
            status: 200,
            body: metrics_body_of_length(16 * 1024 * 1024 + 1),
            chunked: true,
        }])
        .await;
        assert!(
            fetch_fixture_metrics(&fixture).await.is_none(),
            "an over-limit page must not yield its otherwise valid metrics prefix"
        );
        fixture.assert_replies_written(1).await;
        let requests = fixture.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path(), "/metrics");
    }

    #[tokio::test]
    async fn test_fetch_metrics_text_refuses_503_with_a_valid_metrics_body() {
        let mut fixture = HttpFixture::start(vec![HttpFixtureReply {
            status: 503,
            body: b"tv_seal_spill_bytes 42\n".to_vec(),
            chunked: false,
        }])
        .await;
        assert!(fetch_fixture_metrics(&fixture).await.is_none());
        fixture.assert_replies_written(1).await;
        let requests = fixture.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path(), "/metrics");
    }

    fn fixture_queries(fixture: &HttpFixture) -> Vec<String> {
        fixture
            .requests()
            .iter()
            .map(|request| {
                assert_eq!(request.path(), "/exec");
                let pairs = request.query_pairs().collect::<Vec<_>>();
                assert_eq!(pairs.len(), 1);
                assert_eq!(pairs[0].0, "query");
                pairs[0].1.to_string()
            })
            .collect()
    }

    #[tokio::test]
    async fn test_read_minute_table_without_designated_column_only_queries_columns() {
        let mut fixture = HttpFixture::start(vec![HttpFixtureReply {
            status: 200,
            body: br#"{"columns":[{"name":"column"},{"name":"designated"}],"dataset":[["observed_at",false],["stage",false]]}"#.to_vec(),
            chunked: false,
        }])
        .await;
        let outcome = read_minute_table(&fixture_client(), &fixture.base_url, IST_0930_25).await;
        fixture.assert_replies_written(1).await;
        assert_eq!(outcome, QueryOutcome::Refused);
        assert_eq!(
            fixture_queries(&fixture),
            ["SELECT \"column\", designated FROM table_columns('hot_path_latency_minute')"]
        );
    }

    #[tokio::test]
    async fn test_read_minute_table_queries_discovered_timestamp_and_returns_rows() {
        let mut fixture = HttpFixture::start(vec![
            HttpFixtureReply {
                status: 200,
                body: br#"{"columns":[{"name":"column"},{"name":"designated"}],"dataset":[["stage",false],["observed_at",true]]}"#.to_vec(),
                chunked: false,
            },
            HttpFixtureReply {
                status: 200,
                body: br#"{"columns":[{"name":"observed_at"},{"name":"stage"},{"name":"max_ns"}],"dataset":[["2026-10-30T09:29:00.000000Z","parse",900]]}"#.to_vec(),
                chunked: false,
            },
        ])
        .await;
        let outcome = read_minute_table(&fixture_client(), &fixture.base_url, IST_0930_25).await;
        fixture.assert_replies_written(2).await;
        assert_eq!(
            outcome,
            rows(
                &["observed_at", "stage", "max_ns"],
                vec![vec![
                    json_str("2026-10-30T09:29:00.000000Z"),
                    json_str("parse"),
                    Value::from(900)
                ]]
            )
        );
        assert_eq!(
            fixture_queries(&fixture),
            [
                "SELECT \"column\", designated FROM table_columns('hot_path_latency_minute')",
                "SELECT * FROM hot_path_latency_minute WHERE observed_at >= '2026-10-29T09:30:25.000000Z' ORDER BY observed_at DESC LIMIT 20",
            ]
        );
    }

    #[tokio::test]
    async fn test_wave25_speed_health_degradation_paths_return_unreachable_and_none() {
        let client = fixture_client();
        // 1) Invalid JSON body from QuestDB /exec degrades to QueryOutcome::Unreachable.
        let mut bad_json = HttpFixture::start(vec![HttpFixtureReply {
            status: 200,
            body: b"{not valid json".to_vec(),
            chunked: false,
        }])
        .await;
        assert_eq!(
            query_rows(&client, &bad_json.base_url, "SELECT 1").await,
            QueryOutcome::Unreachable
        );
        bad_json.assert_replies_written(1).await;

        // 2) Invalid UTF-8 bytes from metrics exporter degrades to None.
        let mut bad_utf8 = HttpFixture::start(vec![HttpFixtureReply {
            status: 200,
            body: vec![0xff, 0xfe, 0xfd],
            chunked: false,
        }])
        .await;
        assert!(fetch_fixture_metrics(&bad_utf8).await.is_none());
        bad_utf8.assert_replies_written(1).await;

        // 3) Unreachable loopback port degrades cleanly on both helpers.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);
        assert_eq!(
            query_rows(
                &client,
                &format!("http://127.0.0.1:{closed_port}"),
                "SELECT 1"
            )
            .await,
            QueryOutcome::Unreachable
        );
        assert!(
            fetch_metrics_text(
                &client,
                Some(&format!("http://127.0.0.1:{closed_port}/metrics"))
            )
            .await
            .is_none()
        );
    }

    #[test]
    fn test_wave26_cas_section_audit_verdict_and_non_finite_aux_fields() {
        use tickvault_storage::cas_persistence::CasLiveSnapshot;
        let now_utc = 1_797_135_300_i64;
        let today = 20_261_213_u32;

        // 1) Today's non-"ok" audit verdict degrades standby state_tile to Amber.
        let audit_anom = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                session_day_ist: today,
                last_audit_day_ist: today,
                last_audit_verdict: "db_missing",
                cohort_universe_len: 869,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            0,
            true,
            true,
            false,
        );
        assert_eq!(audit_anom.tiles[0].status, Light::Amber);
        assert_eq!(audit_anom.tiles[0].value, "db_missing");
        assert!(audit_anom.tiles[0].detail.contains("db_missing"));
        assert_eq!(audit_anom.tiles[1].status, Light::Amber);
        assert!(
            audit_anom.tiles[1]
                .detail
                .contains("audit verdict db_missing")
        );

        // 2) Today's "ok" audit verdict does NOT falsely degrade standby.
        let audit_ok = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                session_day_ist: today,
                last_audit_day_ist: today,
                last_audit_verdict: "ok",
                cohort_universe_len: 869,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            0,
            true,
            true,
            false,
        );
        assert_eq!(audit_ok.tiles[0].status, Light::Grey);

        // 3) non_finite_aux_fields > 0 and today_audit_anomaly degrade packets_tile to Amber (total > 0 AND total == 0).
        let non_finite_live = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                session_day_ist: today,
                stock_packets: 50,
                non_finite_aux_fields: 3,
                last_audit_day_ist: today,
                last_audit_verdict: "mismatch",
                last_packet_utc_secs: now_utc - 5,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            100,
            true,
            true,
            false,
        );
        assert_eq!(non_finite_live.tiles[1].status, Light::Amber);
        assert!(
            non_finite_live.tiles[1]
                .detail
                .contains("3 non-finite book/ref fields")
        );
        assert!(
            non_finite_live.tiles[1]
                .detail
                .contains("audit verdict mismatch")
        );

        let non_finite_zero = cas_section(
            &CasLiveSnapshot {
                enabled: true,
                session_day_ist: today,
                non_finite_aux_fields: 2,
                ..CasLiveSnapshot::default()
            },
            now_utc,
            0,
            100,
            true,
            true,
            false,
        );
        assert_eq!(non_finite_zero.tiles[1].status, Light::Amber);
        assert!(
            non_finite_zero.tiles[1]
                .detail
                .contains("2 non-finite book/ref fields")
        );
    }

    #[tokio::test]
    async fn test_wave44_metrics_scrape_rejects_oversized_content_length_before_reading_body_and_offloads_large_parse()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. Headers-only server declares Content-Length = METRICS_SCRAPE_MAX_BYTES + 1
        //    and NEVER sends body bytes; client must reject immediately before reading body.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind headers-only server");
        let addr = listener.local_addr().expect("addr");
        let hold_server = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
                    METRICS_SCRAPE_MAX_BYTES + 1
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                // Keep socket open longer than METRICS_SCRAPE_TIMEOUT_SECS so any attempt
                // to stream the body would block/timeout instead of returning immediately.
                tokio::time::sleep(std::time::Duration::from_secs(
                    METRICS_SCRAPE_TIMEOUT_SECS + 5,
                ))
                .await;
            }
        });

        let client = fixture_client();
        let url = format!("http://{addr}/metrics");
        let started = tokio::time::Instant::now();
        assert!(
            fetch_exporter_readings(&client, Some(&url)).await.is_none(),
            "oversized Content-Length must fail closed"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "must reject via Content-Length header immediately before reading body, elapsed={:?}",
            started.elapsed()
        );
        hold_server.abort();

        // 2. Small (<= 16 KiB) inline parse and large (> 16 KiB) spawn_blocking parse both work,
        //    and large invalid UTF-8 degrades cleanly to None.
        let small = b"tv_seal_spill_bytes 17\n".to_vec();
        assert!(small.len() <= METRICS_SPAWN_BLOCKING_THRESHOLD_BYTES);
        let large = metrics_body_of_length(METRICS_SPAWN_BLOCKING_THRESHOLD_BYTES + 4096);
        assert!(large.len() > METRICS_SPAWN_BLOCKING_THRESHOLD_BYTES);
        let mut large_bad_utf8 = vec![b'#'; METRICS_SPAWN_BLOCKING_THRESHOLD_BYTES + 128];
        large_bad_utf8[100] = 0xff;

        let mut fixture = HttpFixture::start(vec![
            HttpFixtureReply {
                status: 200,
                body: small,
                chunked: false,
            },
            HttpFixtureReply {
                status: 200,
                body: large,
                chunked: false,
            },
            HttpFixtureReply {
                status: 200,
                body: large_bad_utf8,
                chunked: false,
            },
        ])
        .await;
        let metrics_url = format!("{}/metrics", fixture.base_url);

        let r_small = fetch_exporter_readings(&client, Some(&metrics_url))
            .await
            .expect("small inline parse");
        assert_eq!(r_small.seal_spill_bytes, Some(17.0));

        let r_large = fetch_exporter_readings(&client, Some(&metrics_url))
            .await
            .expect("large off-worker parse");
        assert_eq!(r_large.seal_spill_bytes, Some(42.0));

        assert!(
            fetch_exporter_readings(&client, Some(&metrics_url))
                .await
                .is_none(),
            "large invalid UTF-8 must degrade to None"
        );
        fixture.assert_replies_written(3).await;
    }

    #[tokio::test]
    async fn test_wave44_query_rows_fails_closed_on_non_200_400_without_buffering_and_classifies_400()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let client = fixture_client();

        // 1. Unexpected non-200/non-400 statuses must fail closed immediately as Unreachable
        //    even if a hostile proxy returns `"does not exist"` or stalls after headers.
        for status in [401u16, 403, 429, 500, 502, 503] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind status mock");
            let addr = listener.local_addr().expect("addr");
            let srv = tokio::spawn(async move {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let hdr = format!(
                        "HTTP/1.1 {status} Err\r\nContent-Type: application/json\r\nContent-Length: 4194304\r\n\r\n{{\"error\":\"table does not exist\"}}"
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    // Stall remaining bytes so buffering would hang until timeout.
                    tokio::time::sleep(std::time::Duration::from_secs(
                        SPEED_HEALTH_QUERY_TIMEOUT_SECS + 5,
                    ))
                    .await;
                }
            });
            let started = tokio::time::Instant::now();
            let outcome = query_rows(&client, &format!("http://{addr}"), "SELECT 1").await;
            assert_eq!(
                outcome,
                QueryOutcome::Unreachable,
                "status {status} must fail closed as Unreachable, never Missing/Refused"
            );
            assert!(
                started.elapsed() < std::time::Duration::from_millis(500),
                "status {status} must reject without buffering body"
            );
            srv.abort();
        }

        // 2. HTTP 400 classifies `"does not exist"` -> Missing, other error -> Refused,
        //    and non-error JSON -> Unreachable (never Rows).
        let mut fixture = HttpFixture::start(vec![
            HttpFixtureReply {
                status: 400,
                body: br#"{"error":"table does not exist [table=ticks]"}"#.to_vec(),
                chunked: false,
            },
            HttpFixtureReply {
                status: 400,
                body: br#"{"error":"syntax error near SELECT"}"#.to_vec(),
                chunked: false,
            },
            HttpFixtureReply {
                status: 400,
                body: br#"{"columns":[{"name":"x"}],"dataset":[[1]]}"#.to_vec(),
                chunked: false,
            },
        ])
        .await;
        assert_eq!(
            query_rows(&client, &fixture.base_url, "SELECT 1").await,
            QueryOutcome::Missing
        );
        assert_eq!(
            query_rows(&client, &fixture.base_url, "SELECT 1").await,
            QueryOutcome::Refused
        );
        assert_eq!(
            query_rows(&client, &fixture.base_url, "SELECT 1").await,
            QueryOutcome::Unreachable
        );
        fixture.assert_replies_written(3).await;
    }

    #[tokio::test]
    async fn test_wave44_run_blocking_metrics_task_bounds_timeout_and_join_error() {
        // 1. Normal completion returns Some(value).
        let ok = run_blocking_metrics_task(
            "http://127.0.0.1:9090/metrics",
            std::time::Duration::from_secs(1),
            || Some(42usize),
        )
        .await;
        assert_eq!(ok, Some(42));

        // 2. Timeout degrades cleanly to None within the configured budget.
        let started = tokio::time::Instant::now();
        let timed_out: Option<usize> = run_blocking_metrics_task(
            "http://127.0.0.1:9090/metrics",
            std::time::Duration::from_millis(25),
            || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                Some(99)
            },
        )
        .await;
        assert!(timed_out.is_none());
        assert!(started.elapsed() < std::time::Duration::from_millis(150));

        // 3. JoinError (panic on blocking pool) degrades cleanly to None.
        let panicked: Option<usize> = run_blocking_metrics_task(
            "http://127.0.0.1:9090/metrics",
            std::time::Duration::from_secs(1),
            || panic!("simulated blocking parse panic"),
        )
        .await;
        assert!(panicked.is_none());
    }

    #[test]
    fn test_in_mcx_session_with_own_boundaries_and_weekend_exclusion() {
        // Summer US DST weekday (2026-10-30, Fri): verdicts run 09:15..23:30 IST.
        let summer_day = ist_day_at(IST_0930_25, 0);
        assert!(!in_mcx_session_with_own(summer_day + 9 * 3_600, None));
        assert!(!in_mcx_session_with_own(
            summer_day + 9 * 3_600 + 10 * 60,
            None
        ));
        assert!(!in_mcx_session_with_own(
            summer_day + 9 * 3_600 + 14 * 60,
            None
        ));
        assert!(in_mcx_session_with_own(
            summer_day + 9 * 3_600 + 15 * 60,
            None
        ));
        assert!(in_mcx_session_with_own(
            summer_day + 18 * 3_600 + 30 * 60,
            None
        ));
        assert!(in_mcx_session_with_own(
            summer_day + 23 * 3_600 + 29 * 60,
            None
        ));
        assert!(!in_mcx_session_with_own(
            summer_day + 23 * 3_600 + 30 * 60,
            None
        ));
        // Replacement own session suppresses ordinary MCX hours.
        assert!(!in_mcx_session_with_own(
            summer_day + 19 * 3_600,
            Some((18 * 3_600, 19 * 3_600 + 15 * 60))
        ));
        // Unrepresentable timestamp degrades cleanly to false.
        assert!(!in_mcx_session_with_own(i64::MAX, None));

        // Winter US standard time weekday (2026-12-15, Tue): verdicts run 09:15..23:55 IST.
        let winter_day = chrono::NaiveDate::from_ymd_opt(2026, 12, 15)
            .expect("valid date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            .timestamp();
        assert!(!in_mcx_session_with_own(
            winter_day + 9 * 3_600 + 10 * 60,
            None
        ));
        assert!(in_mcx_session_with_own(
            winter_day + 9 * 3_600 + 15 * 60,
            None
        ));
        assert!(in_mcx_session_with_own(
            winter_day + 23 * 3_600 + 54 * 60,
            None
        ));
        assert!(!in_mcx_session_with_own(
            winter_day + 23 * 3_600 + 55 * 60,
            None
        ));

        // Weekend SpecialDayKind::FullDay (e.g., Union Budget Saturday 2026-01-31
        // or Sunday 2026-02-01 with own_session = None): US COMEX/NYMEX is closed,
        // so MCX evening does NOT run.
        for (y, m, d) in [(2026, 1, 31), (2026, 2, 1)] {
            let weekend_day = chrono::NaiveDate::from_ymd_opt(y, m, d)
                .expect("valid date")
                .and_hms_opt(0, 0, 0)
                .expect("midnight")
                .and_utc()
                .timestamp();
            assert!(!in_mcx_session_with_own(weekend_day + 10 * 3_600, None));
            assert!(!in_mcx_session_with_own(
                weekend_day + 18 * 3_600 + 30 * 60,
                None
            ));
        }
    }

    #[test]
    fn test_in_mcx_session_with_own_flag_respects_mcx_enabled_switch() {
        let summer_day = ist_day_at(IST_0930_25, 0);
        let winter_day = chrono::NaiveDate::from_ymd_opt(2026, 12, 15)
            .expect("valid date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            .timestamp();

        // At 19:00 IST on a regular weekday: false when MCX is paused, true when enabled.
        for day in [summer_day, winter_day] {
            assert!(!in_mcx_session_with_own_flag(day + 19 * 3_600, None, false));
            assert!(in_mcx_session_with_own_flag(day + 19 * 3_600, None, true));
            assert!(!in_mcx_session_with_own_flag(
                day + 19 * 3_600,
                Some((18 * 3_600, 19 * 3_600 + 15 * 60)),
                true
            ));
        }
    }

    #[test]
    fn test_in_any_live_session_weekday_and_weekend_edges() {
        let summer_day = ist_day_at(IST_0930_25, 0);
        assert!(!in_any_live_session(summer_day + 9 * 3_600 + 10 * 60));
        assert!(in_any_live_session(summer_day + 9 * 3_600 + 15 * 60));
        assert!(in_any_live_session(summer_day + 20 * 3_600));
        assert!(in_any_live_session(summer_day + 23 * 3_600 + 29 * 60));
        assert!(!in_any_live_session(summer_day + 23 * 3_600 + 30 * 60));

        let winter_day = chrono::NaiveDate::from_ymd_opt(2026, 12, 15)
            .expect("valid date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            .timestamp();
        assert!(in_any_live_session(winter_day + 23 * 3_600 + 45 * 60));
        assert!(!in_any_live_session(winter_day + 23 * 3_600 + 56 * 60));

        // Budget Saturday (2026-01-31) evening 18:30 IST: neither NSE nor MCX live.
        let budget_sat = chrono::NaiveDate::from_ymd_opt(2026, 1, 31)
            .expect("valid date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            .timestamp();
        assert!(!in_any_live_session(budget_sat + 18 * 3_600 + 30 * 60));
    }

    #[test]
    fn test_wave48_mcx_session_windows_and_evening_verdicts() {
        let summer_day = ist_day_at(IST_0930_25, 0);

        // Evening MCX connections_section: Some(0) delivering is Red (not silently Grey),
        // while Some(1) of 5 tasks is Green because every_socket_due stays scoped to <= 15:30.
        let mut inputs = all_down_inputs(true);
        inputs.ist_now = summer_day + 20 * 3_600;
        inputs.sockets_delivering = Some(0);
        inputs.connection_tasks = Some(5);
        let dead = connections_section(&inputs);
        assert_eq!(dead.tiles[0].status, Light::Red);

        inputs.sockets_delivering = Some(1);
        let alive = connections_section(&inputs);
        assert_eq!(alive.tiles[0].status, Light::Green);

        // Post-MCX close (23:40 summer): not judged -> Grey with updated detail.
        inputs.ist_now = summer_day + 23 * 3_600 + 40 * 60;
        inputs.sockets_delivering = Some(0);
        let closed = connections_section(&inputs);
        assert_eq!(closed.tiles[0].status, Light::Grey);
        assert!(closed.tiles[0].detail.contains("09:15 to 23:30/23:55 IST"));

        // Conservation empty detail reflects post-MCX close schedule.
        let cons = conservation_section(&rows(&["trading_date_ist"], vec![]), inputs.ist_now);
        assert!(cons.tiles[0].detail.contains("after MCX close"));
    }

    #[test]
    fn test_wave48_feed_gaps_sql_uses_archive_session_day_across_midnight_closeout() {
        // 2026-10-31 00:15 IST still belongs to trading session day 2026-10-30.
        let after_midnight_ist = chrono::NaiveDate::from_ymd_opt(2026, 10, 31)
            .expect("valid date")
            .and_hms_opt(0, 15, 0)
            .expect("time")
            .and_utc()
            .timestamp();
        let sql = feed_gaps_sql(after_midnight_ist);
        assert!(
            sql.contains("'2026-10-30T00:00:00.000000Z'"),
            "00:15 IST closeout must query previous session day, got: {sql}"
        );

        // 08:00 IST rolls over to the new trading day.
        let morning_ist = chrono::NaiveDate::from_ymd_opt(2026, 10, 31)
            .expect("valid date")
            .and_hms_opt(8, 0, 0)
            .expect("time")
            .and_utc()
            .timestamp();
        let sql_morning = feed_gaps_sql(morning_ist);
        assert!(sql_morning.contains("'2026-10-31T00:00:00.000000Z'"));

        // Unrepresentable timestamp exercises the fallback arm cleanly.
        let fallback_sql = feed_gaps_sql(i64::MAX);
        assert!(fallback_sql.contains("FROM feed_gap_audit"));
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave58_speed_health_lock_timeout_returns_503_and_cached_fallback() {
        let state = test_state_with_port(1);
        let _held = state.speed_health_refresh().lock().await;

        // 1. Lock held past SPEED_HEALTH_LOCK_TIMEOUT_SECS with empty cache -> 503.
        let busy = speed_health(State(state.clone())).await;
        assert_eq!(busy.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            busy.headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );

        // 2. Cache populated while waiter is parked -> timeout serves warm cached fallback.
        let mut waiting = Box::pin(speed_health(State(state.clone())));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut waiting)
                .await
                .is_err(),
            "waiter should park on held speed_health_refresh lock"
        );
        state
            .speed_health_cache()
            .put(r#"{"evidence_version":1}"#.to_string());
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

    #[test]
    fn test_wave58_superseded_pre_resolved_columns_zero_alloc() {
        let cols: Vec<String> = ["verdict", "trading_date_ist", "feed"]
            .into_iter()
            .map(String::from)
            .collect();
        let key_cols = conservation_key_columns(&cols);
        assert_eq!(key_cols, Some((1, 2)));
        assert_eq!(
            conservation_key_columns(&["trading_date_ist".to_string()]),
            None
        );
        assert_eq!(conservation_key_columns(&["feed".to_string()]), None);

        let rows = vec![
            vec![json_str("match"), json_str("2026-12-30"), json_str("dhan")],
            vec![
                json_str("mismatch"),
                json_str("2026-12-30"),
                json_str("dhan"),
            ],
            vec![json_str("match"), json_str("2026-12-29"), json_str("dhan")],
            vec![json_str("match"), Value::from(12345), json_str("dhan")],
        ];
        assert!(!superseded(key_cols, &rows, 0));
        assert!(superseded(key_cols, &rows, 1));
        assert!(!superseded(key_cols, &rows, 2));
        // Non-string cell and missing columns never supersede.
        assert!(!superseded(key_cols, &rows, 3));
        assert!(!superseded(None, &rows, 1));
        assert!(!superseded(key_cols, &rows, 99));
    }
}
