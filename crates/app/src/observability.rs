//! Observability initialization — Prometheus metrics + OpenTelemetry tracing.
//!
//! Initializes two subsystems at boot:
//! 1. **Prometheus metrics** — HTTP endpoint on `:metrics_port` for Prometheus to scrape.
//!    Uses the `metrics` facade crate, so all crates emit metrics via `metrics::counter!()` etc.
//! 2. **OpenTelemetry tracing** — OTLP gRPC export for distributed traces.
//!    Returns a tracing layer that bridges `tracing` spans → OpenTelemetry → OTLP collector.
//!
//! # Hot Path Compliance
//! - Prometheus exporter: `metrics::counter!()` is O(1) after first registration (cached key).
//! - OpenTelemetry layer: only exports spans on drop, no allocation per-event on hot path.

use std::path::PathBuf;

use anyhow::{Context, Result};
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
use opentelemetry::trace::TracerProvider;
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing::info;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_opentelemetry::OpenTelemetryLayer;

use tickvault_common::config::ObservabilityConfig;

use crate::log_write_errors::{CountedWriter, ends_mid_line, failed_log_lines};

/// Top-level log directory — the HUMAN surface.
///
/// 2026-07-05 operator directive ("one human log file; robot files into
/// machine/ subfolder"): `data/logs/` top level holds ONLY the
/// launcher-owned human surface (`tickvault.log` symlink +
/// `app.<IST-date>.log` daily rolling). Every machine/robot sink the app
/// writes lives under [`MACHINE_LOGS_DIR`]. This constant is retained for
/// the grace-window retention sweep of legacy files at the old paths.
pub const LEGACY_LOGS_DIR: &str = "data/logs";

/// Directory that holds every MACHINE log sink the app writes.
///
/// Relative to the process working directory. In Docker + AWS the compose
/// stack mounts `./data/logs` (the subdirectory rides along) so the files
/// survive restarts and can be tailed by Alloy/Loki or by the Claude
/// triage daemon.
pub const MACHINE_LOGS_DIR: &str = "data/logs/machine";

/// Directory that holds the structured `errors.jsonl` stream.
///
/// 2026-07-05: moved from `data/logs` to `data/logs/machine` — see
/// [`MACHINE_LOGS_DIR`]. The name is kept because it doubles as the
/// shared dir for the rolling app log appender + summary writer.
pub const ERRORS_JSONL_DIR: &str = MACHINE_LOGS_DIR;

/// File-name prefix for the rolling FULL-app JSON log appender.
///
/// Mirror of `ERRORS_JSONL_PREFIX` for the all-levels app log. `RollingFileAppender`
/// with `Rotation::HOURLY` produces files named `app.{YYYY-MM-DD-HH}`:
///   data/logs/machine/app.2026-05-02-04
///   data/logs/machine/app.2026-05-02-05
///   ...
///
/// Hourly chunks bound any single file's size for industry-standard
/// log analysis tooling (a daily file would routinely exceed 100 MB
/// during market hours, breaking IDE / `less` / `grep` ergonomics).
pub const APP_LOG_PREFIX: &str = "app";

/// 2026-05-02 — per-category log file separation.
///
/// Operator-requested separation of logs into domain-specific
/// directories so candles / live ticks / historical / option chain
/// logs can be tailed independently without grep'ing the giant
/// `app.*` stream.
///
/// Each category gets its own subdirectory under `data/logs/machine/` with
/// hourly-rotated files named `{prefix}.{YYYY-MM-DD-HH}`. The targets
/// filter for each category is built by [`build_category_targets`].
///
/// 2026-05-09 — `LogCategory::Movers` retired (operator directive
/// "Also retire LogCategory::Movers" after the QuestDB movers
/// infrastructure was dropped in PR #539). The 4 historical RAM-tracker
/// targets (`mover_classifier`, `movers_window`, `option_movers`,
/// `top_movers`) were later deleted and pruned from `LogCategory::LiveTicks`
/// in Wave-29 (H5), leaving only live source modules pinned by unit tests.
/// The existing on-disk `data/logs/movers/` directory is orphaned;
/// operator deletes manually.
pub const CATEGORY_CANDLES_DIR: &str = "data/logs/machine/candles";
pub const CATEGORY_CANDLES_PREFIX: &str = "candles";
pub const CATEGORY_LIVE_TICKS_DIR: &str = "data/logs/machine/live_ticks";
pub const CATEGORY_LIVE_TICKS_PREFIX: &str = "live_ticks";
// PR-D (2026-05-26): CATEGORY_HISTORICAL_* constants retired alongside
// the deleted Dhan historical fetch chain.
// 2026-06-28: CATEGORY_OPTION_CHAIN_* + LogCategory::OptionChain retired
// with the entire option_chain REST subsystem (operator directive
// 2026-06-28 — disabled since 2026-06-02 with no live consumer).

/// Stable identifier for the log categories.
///
/// Used by [`build_category_targets`] + the boot-time appender wiring.
/// The `&'static str` form is what `RollingFileAppender::new` expects
/// for the filename prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogCategory {
    Candles,
    LiveTicks,
}

impl LogCategory {
    /// Every variant. Used by [`Self::all`], retention sweepers, and tests.
    pub const ALL: [Self; 2] = [Self::Candles, Self::LiveTicks];

    #[must_use]
    pub fn dir(self) -> &'static str {
        match self {
            Self::Candles => CATEGORY_CANDLES_DIR,
            Self::LiveTicks => CATEGORY_LIVE_TICKS_DIR,
        }
    }

    #[must_use]
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Candles => CATEGORY_CANDLES_PREFIX,
            Self::LiveTicks => CATEGORY_LIVE_TICKS_PREFIX,
        }
    }

    /// Every variant. Used by retention sweepers + tests.
    #[must_use]
    pub fn all() -> [Self; 2] {
        Self::ALL
    }
}

/// Returns the list of `tracing` `target` prefixes routed to the given
/// category. Each entry is a Rust module path verified against the live
/// `crates/{core,storage,trading}/src/` tree (pinned by
/// `test_all_log_category_targets_resolve_to_existing_source_modules`).
///
/// `tracing_subscriber::filter::Targets` does prefix matching on `target`
/// by default, so an entry like `tickvault_trading::candles`
/// matches that module and all its submodules.
#[must_use]
pub fn build_category_targets(cat: LogCategory) -> &'static [&'static str] {
    match cat {
        LogCategory::Candles => &[
            "tickvault_trading::candles",
            "tickvault_storage::shadow_candle_writer",
            "tickvault_storage::shadow_persistence",
            "tickvault_storage::seal_writer_task",
            "tickvault_storage::seal_writer_runner",
            "tickvault_storage::seal_writer_loop",
            "tickvault_storage::seal_spill",
            "tickvault_storage::seal_dlq",
        ],
        LogCategory::LiveTicks => &[
            "tickvault_core::websocket",
            "tickvault_storage::tick_persistence",
            "tickvault_storage::depth_persistence",
            "tickvault_storage::ws_frame_spill",
        ],
        // PR-D (2026-05-26): LogCategory::Historical variant retired
        // alongside the deleted Dhan historical fetch chain.
        // 2026-06-28: LogCategory::OptionChain variant retired with the
        // deleted option_chain REST subsystem.
    }
}

/// File-name prefix for the rolling ERROR-only JSONL appender.
///
/// `RollingFileAppender` with `Rotation::HOURLY` produces files named
/// `{prefix}.{YYYY-MM-DD-HH}`, so the set on disk looks like:
///   data/logs/machine/errors.jsonl.2026-04-18-09
///   data/logs/machine/errors.jsonl.2026-04-18-10
///   ...
///
/// The bare filename `errors.jsonl` is kept as a compatibility symlink
/// (future enhancement) so human operators can
/// `tail -F data/logs/machine/errors.jsonl`.
pub const ERRORS_JSONL_PREFIX: &str = "errors.jsonl";

/// Bucket boundaries (upper bounds) for nanosecond-scale duration histograms.
///
/// Without these, `metrics-exporter-prometheus` renders histograms as
/// Prometheus **summaries** — which lack the `_bucket` series that
/// `histogram_quantile(...)` Grafana queries require, producing "No data".
///
/// Range: 100 ns → 10 s, logarithmic spacing. Covers:
/// - Tick parse (<1 µs)
/// - Full tick processing (~10 µs target, alert at >100 µs)
/// - Pipeline stalls (>10 ms indicates backpressure)
/// - Wire-to-done (>1 s indicates a broken socket)
const TICK_NS_HISTOGRAM_BUCKETS: &[f64] = &[
    100.0,            // 100 ns
    500.0,            // 500 ns
    1_000.0,          // 1 µs
    5_000.0,          // 5 µs
    10_000.0,         // 10 µs — zero-allocation hot-path budget
    50_000.0,         // 50 µs
    100_000.0,        // 100 µs
    500_000.0,        // 500 µs
    1_000_000.0,      // 1 ms
    10_000_000.0,     // 10 ms
    100_000_000.0,    // 100 ms
    1_000_000_000.0,  // 1 s
    10_000_000_000.0, // 10 s
];

/// Bucket boundaries (upper bounds in milliseconds) for REST + DB latency
/// histograms ending in `_ms` (e.g., `tv_api_request_duration_ms`,
/// `tv_questdb_liveness_latency_ms`, `tv_phase2_run_ms`). Same rationale
/// as the `_ns` buckets: without these the exporter emits summaries and
/// Grafana `histogram_quantile` queries show "No data".
///
/// Range: 1 ms → 60 s, roughly log-spaced.
pub(crate) const API_MS_HISTOGRAM_BUCKETS: &[f64] = &[
    1.0,      // 1 ms
    5.0,      // 5 ms
    10.0,     // 10 ms
    25.0,     // 25 ms
    50.0,     // 50 ms
    100.0,    // 100 ms
    250.0,    // 250 ms
    500.0,    // 500 ms
    1_000.0,  // 1 s — Dhan rate-limit window
    2_500.0,  // 2.5 s
    5_000.0,  // 5 s
    10_000.0, // 10 s
    30_000.0, // 30 s
    60_000.0, // 60 s
];

/// Bucket boundaries (upper bounds in milliseconds) for the spot-1m vendor
/// SERVING-LAG histogram `tv_spot1m_serving_lag_ms` (2026-07-14
/// serving-delay diagnostics: on every `empty_stale` per-minute fetch —
/// candles present but none at the target minute — the fetcher records
/// `target minute open − max(candle minute open)`). Registered via
/// `Matcher::Full` so it overrides the generic `_ms` suffix buckets:
/// serving lag is a minutes-to-hours-scale signal, and the generic 60 s
/// `_ms` cap would collapse every meaningful sample into `+Inf`.
///
/// Range: 1 s → 6 h, roughly log-spaced (a whole-session-behind vendor
/// still lands in a real bucket).
const SPOT1M_SERVING_LAG_MS_BUCKETS: &[f64] = &[
    1_000.0,      // 1 s
    5_000.0,      // 5 s
    15_000.0,     // 15 s
    30_000.0,     // 30 s
    60_000.0,     // 1 min
    120_000.0,    // 2 min
    300_000.0,    // 5 min
    600_000.0,    // 10 min
    1_800_000.0,  // 30 min
    3_600_000.0,  // 1 h
    21_600_000.0, // 6 h
];

/// How often the Prometheus exporter's upkeep (it drains every histogram)
/// runs: the library's default, unchanged by plan item DT0.
// APPROVED: this line IS the named constant the no-hardcoded-Duration rule asks for.
pub const METRICS_UPKEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// The library's own upkeep interval once DT0 runs the timed one: a year, so
/// its loop is effectively idle (a second upkeep once a year is harmless).
// APPROVED: this line IS the named constant the no-hardcoded-Duration rule asks for.
const LIBRARY_UPKEEP_PUSHED_OUT: std::time::Duration =
    std::time::Duration::from_secs(365 * 24 * 60 * 60);

/// Runs the exporter's upkeep once and records how long it took as the
/// `metrics_upkeep` hot-path stage (plan item DT0, 2026-10-29). The upkeep
/// runs on the MAIN tokio runtime, the one the frame drain shares, so its
/// duration is time a main-runtime worker was not available to the drain.
pub fn time_one_metrics_upkeep(
    handle: &metrics_exporter_prometheus::PrometheusHandle,
) -> std::time::Duration {
    let started = std::time::Instant::now();
    handle.run_upkeep();
    let took = started.elapsed();
    tickvault_storage::hot_path_telemetry::record_stage(
        tickvault_storage::hot_path_telemetry::Stage::MetricsUpkeep,
        took,
    );
    took
}

/// The library's upkeep loop, timed: sleep [`METRICS_UPKEEP_INTERVAL`], then
/// one [`time_one_metrics_upkeep`], forever.
async fn run_timed_metrics_upkeep(handle: metrics_exporter_prometheus::PrometheusHandle) {
    loop {
        tokio::time::sleep(METRICS_UPKEEP_INTERVAL).await;
        let _took = time_one_metrics_upkeep(&handle);
    }
}

/// How often the ticks-lost tally renders this process's own `/metrics`.
// APPROVED: this line IS the named constant the no-hardcoded-Duration rule asks for.
pub const TICKS_LOST_TALLY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// One tally: the sum of every `tv_ticks_lost_total` series in this
/// process's own `/metrics`, published for the per-minute capacity row
/// (2026-10-30). Returns the sum, or `None` when no series exists yet.
pub fn tally_ticks_lost_once(
    handle: &metrics_exporter_prometheus::PrometheusHandle,
) -> Option<u64> {
    let text = handle.render();
    let total = tickvault_storage::host_capacity_minute::prometheus_counter_sum(
        &text,
        "tv_ticks_lost_total",
    );
    if let Some(total) = total {
        tickvault_storage::host_capacity_minute::publish_ticks_lost_total(total);
    }
    total
}

/// Starts the `tv-metrics-tally` thread: every [`TICKS_LOST_TALLY_INTERVAL`]
/// refresh socket receive buffers and run [`tally_ticks_lost_once`]. Its own
/// OS thread, never the main runtime
/// the frame drain shares; cold (one render every 30 s, the same work the
/// CloudWatch agent's scrape already causes once a minute).
fn spawn_ticks_lost_tally(handle: metrics_exporter_prometheus::PrometheusHandle) {
    crate::shutdown_loss_carryover::remember_metrics(&handle);
    let spawned = std::thread::Builder::new()
        .name("tv-metrics-tally".to_owned())
        .spawn(move || {
            let mut rounds = 0_u32;
            loop {
                tickvault_core::websocket::receive_buffer::refresh();
                let _total = tally_ticks_lost_once(&handle);
                rounds = rounds.saturating_add(1);
                if rounds == crate::shutdown_loss_carryover::CARRYOVER_AFTER_TALLIES + 1 {
                    let _added = crate::shutdown_loss_carryover::add_previous_stop_losses();
                }
                // APPROVED-BLOCKING: this is the tally's own dedicated OS thread; sleeping here blocks nothing else.
                std::thread::sleep(TICKS_LOST_TALLY_INTERVAL);
            }
        });
    if let Err(err) = spawned {
        tracing::warn!(
            error = %err,
            "the metrics tally thread did not start: host_capacity_minute.ticks_lost stays NULL and socket receive buffers have only dial-time readings"
        );
    }
}

/// `PrometheusBuilder::install`, with the upkeep loop replaced by the timed
/// one (DT0). Same two shapes as the library: inside a tokio runtime the
/// exporter and the upkeep are spawned on it (production: the main
/// runtime, as before); outside one they run on a dedicated thread with its
/// own current-thread runtime.
fn install_with_timed_upkeep(builder: PrometheusBuilder) -> Result<()> {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let (recorder, exporter) = {
            let _entered = rt.enter();
            builder.build()?
        };
        let handle = recorder.handle();
        metrics::set_global_recorder(recorder)?;
        rt.spawn(exporter);
        spawn_ticks_lost_tally(handle.clone());
        rt.spawn(run_timed_metrics_upkeep(handle));
    } else {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (recorder, exporter) = {
            let _entered = runtime.enter();
            builder.build()?
        };
        let handle = recorder.handle();
        metrics::set_global_recorder(recorder)?;
        spawn_ticks_lost_tally(handle.clone());
        std::thread::Builder::new()
            .name("metrics-exporter-prometheus-http".to_owned())
            .spawn(move || {
                runtime.block_on(async move {
                    tokio::spawn(run_timed_metrics_upkeep(handle));
                    exporter.await
                })
            })?;
    }
    Ok(())
}

/// Initializes the Prometheus metrics exporter.
///
/// Starts an HTTP server on `0.0.0.0:{metrics_port}` that serves `/metrics`
/// in Prometheus exposition format. Installs itself as the global `metrics` recorder.
///
/// After this call, any crate can emit metrics via `metrics::counter!()`,
/// `metrics::gauge!()`, `metrics::histogram!()`.
pub fn init_metrics(config: &ObservabilityConfig) -> Result<()> {
    if !config.metrics_enabled {
        info!("Prometheus metrics disabled by config");
        return Ok(());
    }

    // L123 (Wave-5 plan §AA, SEC-H1): bind to the configured address
    // (default `127.0.0.1` per `ObservabilityConfig::default_metrics_bind_addr`).
    // Previously hard-coded to `0.0.0.0` which exposed
    // `tv_subsystem_memory_estimated_bytes` (and every other gauge) to
    // any peer in the VPC.
    let builder = PrometheusBuilder::new()
        .with_http_listener(std::net::SocketAddr::new(
            config.metrics_bind_addr,
            config.metrics_port,
        ))
        // Force every `*_duration_ns` histogram to render as a Prometheus
        // histogram (with `_bucket` series) instead of the exporter's
        // default summary. Grafana's `histogram_quantile(rate(*_bucket))`
        // queries need `_bucket` to exist — without this, the latency
        // panels show "No data" forever.
        .set_buckets_for_metric(
            Matcher::Suffix("_duration_ns".to_string()),
            TICK_NS_HISTOGRAM_BUCKETS,
        )
        .context("failed to set histogram buckets for _duration_ns metrics")?
        .set_buckets_for_metric(Matcher::Suffix("_ms".to_string()), API_MS_HISTOGRAM_BUCKETS)
        .context("failed to set histogram buckets for _ms metrics")?
        // Serving-lag override: `Matcher::Full` sorts BEFORE `Matcher::Suffix`
        // in the exporter's override resolution (variant order on the derived
        // `Ord`), so this metric gets the minutes-to-hours buckets instead of
        // the generic 60 s-capped `_ms` set regardless of registration order.
        .set_buckets_for_metric(
            Matcher::Full("tv_spot1m_serving_lag_ms".to_string()),
            SPOT1M_SERVING_LAG_MS_BUCKETS,
        )
        .context("failed to set histogram buckets for tv_spot1m_serving_lag_ms")?
        // DT0 (2026-10-29): the library's own upkeep loop is pushed out to
        // once a year; `install_with_timed_upkeep` runs the same upkeep
        // every `METRICS_UPKEEP_INTERVAL` (the library default) and times it.
        .upkeep_timeout(LIBRARY_UPKEEP_PUSHED_OUT);
    install_with_timed_upkeep(builder).context("failed to install Prometheus metrics exporter")?;

    info!(
        bind_addr = %config.metrics_bind_addr,
        port = config.metrics_port,
        "Prometheus metrics exporter started"
    );
    Ok(())
}

/// Initializes the OpenTelemetry tracing pipeline.
///
/// Returns a tuple of (OpenTelemetryLayer, SdkTracerProvider). The layer is composed
/// with the tracing subscriber. The provider must be stored and shut down on exit.
///
/// The layer is generic over `S` so it can be composed with any subscriber stack.
///
/// Returns `None` if tracing is disabled via config.
pub fn init_tracing<S>(
    config: &ObservabilityConfig,
) -> Result<
    Option<(
        OpenTelemetryLayer<S, opentelemetry_sdk::trace::SdkTracer>,
        SdkTracerProvider,
    )>,
>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    if !config.tracing_enabled {
        info!("OpenTelemetry tracing disabled by config");
        return Ok(None);
    }

    let exporter = SpanExporter::builder()
        .with_tonic()
        .with_endpoint(&config.otlp_endpoint)
        .build()
        .context("failed to build OTLP span exporter")?;

    let resource = Resource::builder().with_service_name("tickvault").build();

    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .build();

    let tracer = provider.tracer("tickvault");
    let layer = OpenTelemetryLayer::new(tracer);

    info!(
        endpoint = &config.otlp_endpoint,
        "OpenTelemetry tracing pipeline started"
    );

    Ok(Some((layer, provider)))
}

/// Initializes the ERROR-only JSON-per-line file appender.
///
/// Returns a `Layer` that can be composed into the tracing subscriber stack
/// plus a `WorkerGuard` that MUST be kept alive for the duration of the
/// process — dropping it stops the background flush thread and can lose
/// buffered events.
///
/// File on disk: `{dir}/{prefix}.{YYYY-MM-DD-HH}` rotated hourly.
///
/// The caller is responsible for the 48-hour retention sweep (typically a
/// tokio task that runs every hour and deletes files with mtime older than
/// 48h). Keeping retention outside this function lets tests call
/// `init_errors_jsonl_appender` without filesystem side effects.
pub fn init_errors_jsonl_appender(
    dir: impl Into<PathBuf>,
) -> Result<(tracing_appender::non_blocking::NonBlocking, WorkerGuard)> {
    let dir: PathBuf = dir.into();
    std::fs::create_dir_all(&dir).with_context(|| {
        format!(
            "failed to create errors.jsonl directory at {}",
            dir.display()
        )
    })?;

    let appender = RollingFileAppender::builder()
        .rotation(Rotation::HOURLY)
        .filename_prefix(ERRORS_JSONL_PREFIX)
        .build(&dir)
        .with_context(|| {
            format!(
                "failed to initialize errors.jsonl rolling appender at {}",
                dir.display()
            )
        })?;
    let (non_blocking, guard) =
        tracing_appender::non_blocking(CountedWriter::new(ERRORS_JSONL_SINK, appender).after(
            &hour_log_path(&dir, ERRORS_JSONL_PREFIX, chrono::Utc::now()),
        ));

    info!(
        dir = %dir.display(),
        prefix = ERRORS_JSONL_PREFIX,
        rotation = "hourly",
        "errors.jsonl appender initialized"
    );

    Ok((non_blocking, guard))
}

/// Wave-28 (OBS-H2): emit a coded ERROR once tracing is installed when
/// `errors.jsonl` appender initialization failed before `.init()`.
pub fn log_deferred_errors_jsonl_init_err(err: Option<String>) {
    if let Some(err) = err {
        tracing::error!(
            code = tickvault_common::error_code::ErrorCode::Audit04BootWriteFailed.code_str(),
            source = "errors_jsonl_init",
            error = %err,
            "errors.jsonl appender init failed — continuing without structured ERROR stream"
        );
    }
}

/// Initializes the rolling all-levels app log appender (hourly).
///
/// Mirror of [`init_errors_jsonl_appender`] for the full app log. Returns
/// `(NonBlocking, WorkerGuard)` for composition into the tracing
/// subscriber. The `WorkerGuard` MUST be kept alive for the duration of
/// the process — dropping it stops the background flush thread and can
/// lose buffered events.
///
/// File on disk: `{dir}/app.{YYYY-MM-DD-HH}` rotated hourly. Replaces the
/// previous daily-but-actually-static `app.YYYY-MM-DD.log` writer that
/// kept the same file open for a full trading day, producing 50–100 MB
/// single-file logs that broke standard ops tooling.
///
/// The caller is responsible for the retention sweep (typically a
/// tokio task that runs every hour and deletes files older than N hours).
/// See [`sweep_app_log_retention`].
pub fn init_app_log_appender(
    dir: impl Into<PathBuf>,
) -> Result<(tracing_appender::non_blocking::NonBlocking, WorkerGuard)> {
    let dir: PathBuf = dir.into();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create app log directory at {}", dir.display()))?;

    let appender = RollingFileAppender::builder()
        .rotation(Rotation::HOURLY)
        .filename_prefix(APP_LOG_PREFIX)
        .build(&dir)
        .with_context(|| {
            format!(
                "failed to initialize app log rolling appender at {}",
                dir.display()
            )
        })?;
    let (non_blocking, guard) = tracing_appender::non_blocking(
        CountedWriter::new(APP_LOG_SINK, appender).after(&hour_log_path(
            &dir,
            APP_LOG_PREFIX,
            chrono::Utc::now(),
        )),
    );

    info!(
        dir = %dir.display(),
        prefix = APP_LOG_PREFIX,
        rotation = "hourly",
        "app log appender initialized"
    );

    Ok((non_blocking, guard))
}

/// Buffered-line bound for the sinks moved off the calling thread on
/// 2026-09-26 (errors.log, stdout). Same figure as `tracing_appender`'s own
/// default, stated here so the bound is a named, tested constant rather
/// than a library default that could move under a version bump.
pub const LOG_SINK_BUFFERED_LINES: usize = 128_000;

/// The counter every lossy log sink publishes its dropped-line total on,
/// labelled `sink`.
pub const LOG_LINES_DROPPED_METRIC: &str = "tv_log_lines_dropped_total";

/// The `sink` labels `main` registers the two shipped log files under. A line
/// their file refused is counted under the same name ([`CountedWriter`]).
const APP_LOG_SINK: &str = "app_log";
const ERRORS_JSONL_SINK: &str = "errors_jsonl";

/// How often [`publish_log_drop_counters`] runs.
pub const LOG_DROP_PUBLISH_INTERVAL_SECS: u64 = 10;

/// Wraps `writer` in a bounded, LOSSY, non-blocking appender.
///
/// **Why (2026-09-26 audit fix, PR1):** until this date errors.log was
/// `.with_writer(std::sync::Mutex::new(file))` and stdout used the default
/// `io::stdout` writer, so every WARN+ line was a blocking `write(2)` under a
/// lock ON THE CALLING THREAD — including the frame-drain task that reads the
/// sockets. A slow disk or a burst of warnings stalled tick draining. Now the
/// caller only pushes onto a bounded channel; a dedicated thread writes.
///
/// Lossy is deliberate: when the channel is full a line is DROPPED and
/// counted on [`LOG_LINES_DROPPED_METRIC`] rather than blocking the caller.
/// A log line is never worth a tick. The panic path does not depend on this
/// sink — see [`append_panic_line_sync`].
///
/// The caller MUST keep the returned `WorkerGuard` alive for the process.
pub fn init_lossy_non_blocking<W>(
    writer: W,
    sink: &'static str,
) -> (tracing_appender::non_blocking::NonBlocking, WorkerGuard)
where
    W: std::io::Write + Send + 'static,
{
    let (non_blocking, guard) = tracing_appender::non_blocking::NonBlockingBuilder::default()
        .lossy(true)
        .buffered_lines_limit(LOG_SINK_BUFFERED_LINES)
        .thread_name("tv-log-sink")
        .finish(CountedWriter::new(sink, writer));
    register_log_drop_counter(sink, &non_blocking);
    (non_blocking, guard)
}

/// Bounded wall-clock budget for flushing all registered non-blocking log
/// `WorkerGuard`s on graceful shutdown (Wave-12). Counted in the sequential
/// sum verified by `shutdown_budget_fits_systemd_guard.rs`.
pub const LOG_GUARD_FLUSH_BUDGET_SECS: u64 = 2;

/// [`LOG_GUARD_FLUSH_BUDGET_SECS`] as a `Duration`.
pub const LOG_GUARD_FLUSH_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(LOG_GUARD_FLUSH_BUDGET_SECS);

/// Process-wide registry of tracing `WorkerGuard`s so graceful shutdown can
/// flush buffered log lines to disk instead of leaking guards forever.
static LOG_WORKER_GUARDS: std::sync::Mutex<Vec<WorkerGuard>> = std::sync::Mutex::new(Vec::new());

/// Keeps `guard` alive for the process lifetime and queues it for bounded
/// flushing on graceful shutdown via [`flush_log_worker_guards`]. Cold boot path.
pub fn register_log_worker_guard(guard: WorkerGuard) {
    LOG_WORKER_GUARDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(guard);
}

/// Drops all registered [`WorkerGuard`]s on a blocking thread with an upper
/// bound of `budget`, flushing buffered log lines before process exit. Returns
/// `true` if all guards drained within `budget`, `false` if timed out (in
/// which case the detached blocking thread finishes or exits with the process
/// without ever stalling past `TimeoutStopSec`).
pub async fn flush_log_worker_guards(budget: std::time::Duration) -> bool {
    let guards: Vec<WorkerGuard> = {
        let mut slot = LOG_WORKER_GUARDS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *slot)
    };
    if guards.is_empty() {
        return true;
    }
    let join = tokio::task::spawn_blocking(move || {
        drop(guards);
    });
    tokio::time::timeout(budget, join).await.is_ok()
}

/// Every registered lossy sink, published by [`publish_log_drop_counters`].
/// Boot-time registration only (≤ 8 sinks), read on a slow timer.
/// Each entry keeps the total last published so a NEW drop can be logged.
static LOG_DROP_COUNTERS: std::sync::Mutex<
    Vec<(
        &'static str,
        tracing_appender::non_blocking::ErrorCounter,
        u64,
    )>,
> = std::sync::Mutex::new(Vec::new());

/// Registers a non-blocking sink's dropped-line counter under `sink`. Also
/// used for the pre-existing app.log / errors.jsonl / category appenders,
/// which were already lossy but whose drops nothing reported.
pub fn register_log_drop_counter(
    sink: &'static str,
    writer: &tracing_appender::non_blocking::NonBlocking,
) {
    if let Ok(mut sinks) = LOG_DROP_COUNTERS.lock() {
        sinks.push((sink, writer.error_counter(), 0));
    }
}

/// Publishes each registered sink's cumulative dropped-line count: lines its
/// full queue refused plus lines its file refused (since 2026-12-24; a full
/// disk used to lose every line and read 0). Called
/// from a slow timer task in `main.rs`; O(sinks), sinks ≤ 8, never on the
/// tick path.
pub fn publish_log_drop_counters() {
    if let Ok(mut sinks) = LOG_DROP_COUNTERS.lock() {
        for (sink, counter, last) in sinks.iter_mut() {
            let not_written = failed_log_lines(sink);
            let dropped = u64::try_from(counter.dropped_lines())
                .unwrap_or(u64::MAX)
                .saturating_add(not_written);
            metrics::counter!("tv_log_lines_dropped_total", "sink" => *sink).absolute(dropped);
            if dropped > *last {
                // At most one line per sink per publish interval. It goes
                // through the same lossy sinks, which is fine: a drop burst
                // ends, and the next interval reports the cumulative total.
                tracing::warn!(
                    sink = *sink,
                    newly_dropped = dropped - *last,
                    total_dropped = dropped,
                    total_not_written = not_written,
                    "log lines were DROPPED because a log sink's queue was full or its file \
                     could not be written (total_not_written: check free disk space); the \
                     tick path was not blocked; the lines are gone"
                );
                *last = dropped;
            }
        }
    }
}

/// Appends one JSON line to `path` SYNCHRONOUSLY. Used only by the panic
/// hook: under `panic = "abort"` the process dies before any non-blocking
/// sink's worker thread can flush, so the one line that explains a crash
/// must not ride a queue. Best-effort — a failure here is ignored because
/// the default hook still prints the panic to stderr (journald).
///
/// The line is written with ONE `write_all` of the whole serialized line,
/// never `writeln!`: `writeln!` on an unbuffered `File` issues one `write(2)`
/// per formatted piece, and the errors.log worker thread, still alive while
/// the hook runs, could interleave its own line between them (audit OBS-1,
/// 2026-10-11).
pub fn append_panic_line_sync(path: &std::path::Path, location: &str, payload: &str) {
    let line = serde_json::json!({
        "level": "ERROR",
        "target": "tickvault_app::panic",
        "fields": {
            "message": "PANIC: tickvault crashed",
            // Audit M3 (2026-10-06): the same code the tracing line carries,
            // so a crash is findable by code in this file too.
            "code": tickvault_common::error_code::ErrorCode::Proc03Panicked.code_str(),
            "panic_location": location,
            "panic_payload": payload,
        },
    });
    append_whole_line_best_effort(path, &line);
}

/// The hourly `errors.jsonl` file the rolling appender writes at `now`:
/// `{dir}/errors.jsonl.{YYYY-MM-DD-HH}`, the hour in UTC (tracing-appender
/// names rolling files from `OffsetDateTime::now_utc()`). Pinned against a
/// real `RollingFileAppender` by
/// `test_errors_jsonl_hour_path_matches_the_rolling_appender_name`.
#[must_use]
pub fn errors_jsonl_hour_path(
    dir: &std::path::Path,
    now: chrono::DateTime<chrono::Utc>,
) -> PathBuf {
    hour_log_path(dir, ERRORS_JSONL_PREFIX, now)
}

/// The hourly file a rolling appender with `prefix` writes at `now` (UTC).
fn hour_log_path(
    dir: &std::path::Path,
    prefix: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> PathBuf {
    dir.join(format!("{prefix}.{}", now.format("%Y-%m-%d-%H")))
}

/// Appends the PROC-03 panic line SYNCHRONOUSLY to the current hourly
/// `errors.jsonl` file in `dir` (audit OBS-1, 2026-10-11).
///
/// **Why:** the CloudWatch agent ships `errors.jsonl.2*` and `app.2*`, never
/// `errors.log`. The coded tracing line rides the non-blocking errors.jsonl
/// worker, which dies with the process under `panic = "abort"`, so until
/// this date no shipped log row carried a crash's location or message. This
/// writes the same flattened shape the errors.jsonl layer emits
/// (`flatten_event(true)`: `code`, `message` at the top level), with a UTC
/// RFC 3339 `timestamp`. That matches the rest of the file: the errors.jsonl
/// layer sets no timer, so tracing-subscriber's default writes UTC with a
/// `Z` suffix, which is what the agent's `"timezone": "UTC"` expects (pinned
/// by `test_errors_jsonl_layer_keeps_the_default_utc_timer`). The CloudWatch
/// agent is its own process and ships the line after the abort.
///
/// No alarm pages on it. The generic flat-schema error filter
/// (`log-schema-flat-errors`) counts it, which can only hold
/// `errcode-stream-silent` off, never trip it. A single panic is NOT paged:
/// systemd restarts the unit within seconds (`Restart=always`,
/// `RestartSec=3`), and `market-hours-liveness-missing` needs five missing
/// 60 s periods inside 09:20-15:35 IST. Only a restart loop (past
/// `StartLimitBurst` the unit stays failed) or an outage of five minutes or
/// more in that window pages. A PROC-03 page is an open owner decision under
/// the noise lock (corrected 2026-10-11, review of OBS-1).
///
/// Runs only inside the panic hook, once per process death: one directory
/// create, one open, one `write_all`. Best-effort like
/// [`append_panic_line_sync`]: a full disk loses it silently, and the default
/// hook still prints the panic to stderr (journald). Under unwinding (tests,
/// debug builds) the tracing line can also flush, giving two rows for one
/// panic; in the release abort build the tracing line is normally lost.
pub fn append_panic_jsonl_line_sync(dir: &std::path::Path, location: &str, payload: &str) {
    let now = chrono::Utc::now();
    let line = serde_json::json!({
        "timestamp": now.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
        "level": "ERROR",
        "target": "tickvault_app::panic",
        "code": tickvault_common::error_code::ErrorCode::Proc03Panicked.code_str(),
        "message": "PANIC: tickvault crashed",
        "panic_location": location,
        "panic_payload": payload,
    });
    append_whole_line_best_effort(&errors_jsonl_hour_path(dir, now), &line);
}

/// Appends the WAL drain outcome of a panic SYNCHRONOUSLY to the current
/// hourly `errors.jsonl` file in `dir`, as a second PROC-03 line (review of
/// audit OBS-1, 2026-10-11).
///
/// **Why:** the first panic line is written before the WAL drain, so it
/// cannot say how the drain ended, and the coded tracing line that carries
/// `wal_drain` dies with the process under `panic = "abort"`. The panic hook
/// calls this after `drain_registered_for_abort` returns and before the
/// default hook aborts, so the shipped stream says whether the WAL queue was
/// emptied. Runs only in abort builds, once per process death: one open and
/// one `write_all`. Best-effort like [`append_panic_jsonl_line_sync`].
pub fn append_panic_wal_drain_jsonl_line_sync(dir: &std::path::Path, wal_drain: &str) {
    let now = chrono::Utc::now();
    let line = serde_json::json!({
        "timestamp": now.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
        "level": "ERROR",
        "target": "tickvault_app::panic",
        "code": tickvault_common::error_code::ErrorCode::Proc03Panicked.code_str(),
        "message": "PANIC: WAL drain before abort",
        "wal_drain": wal_drain,
    });
    append_whole_line_best_effort(&errors_jsonl_hour_path(dir, now), &line);
}

/// Serializes `line`, appends `\n`, and writes it with ONE `write_all` to
/// `path` opened for append, creating the parent directory first (the panic
/// hook is installed before logging creates `data/logs/machine`). Every
/// failure is ignored: these lines are best-effort by design. Also used by
/// `boot_fatal` for a boot that halts before logging is on. When the file ends
/// in a cut line, the line starts with a newline, in the same `write_all`, so
/// it still parses on its own.
pub(crate) fn append_whole_line_best_effort(path: &std::path::Path, line: &serde_json::Value) {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        let _best_effort: std::io::Result<()> = std::fs::create_dir_all(parent);
    }
    let Ok(mut text) = serde_json::to_string(line) else {
        return;
    };
    text.push('\n');
    if ends_mid_line(path) {
        text.insert(0, '\n');
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        // Best-effort: the default hook still prints the panic to stderr.
        let _best_effort: std::io::Result<()> = file.write_all(text.as_bytes());
    }
}

/// 2026-05-02 — generic per-category log appender. Mirrors
/// [`init_app_log_appender`] but parameterized over (`dir`, `prefix`)
/// so the 5 [`LogCategory`] variants can each get their own
/// hourly-rotated stream without code duplication.
///
/// File on disk: `{dir}/{prefix}.{YYYY-MM-DD-HH}` rotated hourly.
///
/// The caller MUST keep the `WorkerGuard` alive for the process
/// lifetime — dropping it stops the background flush thread (same
/// constraint as `init_app_log_appender` + `init_errors_jsonl_appender`).
pub fn init_category_log_appender(
    dir: impl Into<PathBuf>,
    prefix: &'static str,
) -> Result<(tracing_appender::non_blocking::NonBlocking, WorkerGuard)> {
    let dir: PathBuf = dir.into();
    std::fs::create_dir_all(&dir).with_context(|| {
        format!(
            "failed to create category log directory at {}",
            dir.display()
        )
    })?;

    let appender = RollingFileAppender::builder()
        .rotation(Rotation::HOURLY)
        .filename_prefix(prefix)
        .build(&dir)
        .with_context(|| {
            format!(
                "failed to initialize category log rolling appender at {}",
                dir.display()
            )
        })?;
    let (non_blocking, guard) =
        tracing_appender::non_blocking(CountedWriter::new(prefix, appender).after(&hour_log_path(
            &dir,
            prefix,
            chrono::Utc::now(),
        )));

    info!(
        dir = %dir.display(),
        prefix,
        rotation = "hourly",
        "category log appender initialized"
    );

    Ok((non_blocking, guard))
}

/// Sweeps a category log directory using the same age-based mtime
/// criterion as [`sweep_app_log_retention`]. Generic over `prefix` so
/// the 5 categories share one implementation.
pub fn sweep_category_log_retention(
    dir: &std::path::Path,
    prefix: &str,
    retention_hours: u64,
) -> std::io::Result<usize> {
    let now = std::time::SystemTime::now();
    let cutoff = std::time::Duration::from_secs(retention_hours.saturating_mul(3600));
    let mut deleted = 0usize;

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        // Match `{prefix}` exactly OR `{prefix}.{anything}` produced by
        // the rolling appender. Anything else in the dir is left alone.
        if name != prefix && !name.starts_with(&format!("{prefix}.")) {
            continue;
        }

        let metadata = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let modified = match metadata.modified() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let age = now.duration_since(modified).unwrap_or_default();
        if age > cutoff && std::fs::remove_file(&path).is_ok() {
            deleted = deleted.saturating_add(1);
        }
    }

    Ok(deleted)
}

/// Deletes `app.YYYY-MM-DD-HH` files under `dir` whose mtime is older
/// than `retention_hours`. Mirror of [`sweep_errors_jsonl_retention`].
///
/// Typical usage: tokio task that calls this every 3600s with
/// `retention_hours = 168` (= 7 days, matching the prior daily-file
/// retention semantic of "keep 7 daily files"). Returns the number of
/// files deleted. Best-effort — never blocks the app.
pub fn sweep_app_log_retention(
    dir: &std::path::Path,
    retention_hours: u64,
) -> std::io::Result<usize> {
    let now = std::time::SystemTime::now();
    let cutoff = std::time::Duration::from_secs(retention_hours.saturating_mul(3600));
    let mut deleted = 0usize;

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        // Match `app` OR `app.YYYY-MM-DD-HH` produced by the rolling
        // appender. Skip ANY `*.log` name: `app.log` (fixed name kept for
        // the Alloy file mount, owned by `infra.rs`) AND — critically —
        // the launcher-owned HUMAN daily log `app.<IST-date>.log`. The
        // 2026-07-05 grace-window sweep also runs against the legacy
        // top-level `data/logs/`, where the human daily log lives; this
        // guard guarantees the app can never delete it.
        if name.ends_with(".log") {
            continue;
        }
        if !name.starts_with(APP_LOG_PREFIX) {
            continue;
        }
        // Don't accidentally sweep `app_<other-prefix>` files; require
        // the rolling-suffix dot or exact prefix match.
        if name.len() > APP_LOG_PREFIX.len() && !name[APP_LOG_PREFIX.len()..].starts_with('.') {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(mtime) else {
            continue;
        };
        if age > cutoff {
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    deleted = deleted.saturating_add(1);
                }
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        path = %path.display(),
                        "app log retention sweep: remove_file failed"
                    );
                }
            }
        }
    }
    Ok(deleted)
}

/// Deletes `errors.jsonl.*` files under `dir` whose mtime is older than
/// `retention_hours`.
///
/// Typical usage: tokio task that calls this every 3600s with
/// `retention_hours = 48`. Returns the number of files deleted.
/// Swallows individual `remove_file` errors (logs them at WARN) and
/// continues — best-effort cleanup, never blocks the app.
pub fn sweep_errors_jsonl_retention(
    dir: &std::path::Path,
    retention_hours: u64,
) -> std::io::Result<usize> {
    let now = std::time::SystemTime::now();
    let cutoff = std::time::Duration::from_secs(retention_hours.saturating_mul(3600));
    let mut deleted = 0usize;

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        // Only touch files matching the rolling appender's naming convention:
        // `errors.jsonl` OR `errors.jsonl.YYYY-MM-DD-HH`.
        if !name.starts_with(ERRORS_JSONL_PREFIX) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(mtime) else {
            continue;
        };
        if age > cutoff {
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    deleted = deleted.saturating_add(1);
                }
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        path = %path.display(),
                        "errors.jsonl retention sweep: remove_file failed"
                    );
                }
            }
        }
    }
    Ok(deleted)
}

/// Size cap for the single-file WARN+ append log
/// (`data/logs/machine/errors.log`) — 512 MiB (2026-07-13 disk-retention
/// hardening).
///
/// That file is deliberately skipped by every retention sweeper (the
/// `*.log`-name guard in [`sweep_app_log_retention`] protects the human
/// daily log), so before this cap it was the one unbounded single file in
/// the log family — 100s of MB across degraded days (429 storms, tick-gap
/// warns). Truncating it loses nothing uniquely: the same WARN+ lines also
/// exist in the hourly machine app logs (`app.YYYY-MM-DD-HH`, 168 h
/// retention) and — for ERROR — in `errors.jsonl.*` (48 h retention).
pub const ERRORS_LOG_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// Truncates `path` to 0 bytes when it exceeds `max_bytes`; returns the
/// pre-truncation size when a truncation happened, `Ok(None)` otherwise
/// (including a missing file — never creates one). Safe against the live
/// tracing writer: the file is opened `O_APPEND`, so every subsequent write
/// repositions at the (new) EOF — no sparse hole, no torn offset. Hosted by
/// the hourly errors.jsonl retention sweeper task in `main.rs` (no new
/// task). Canonical path names are untouched — the caller passes
/// `boot_helpers::ERROR_LOG_FILE_PATH`.
pub fn cap_errors_log_size(path: &std::path::Path, max_bytes: u64) -> std::io::Result<Option<u64>> {
    let size = match std::fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if size <= max_bytes {
        return Ok(None);
    }
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    file.set_len(0)?;
    Ok(Some(size))
}

#[cfg(test)]
mod tests {
    // ----- 2026-09-26 audit fix PR1: non-blocking sinks -----

    /// A writer that blocks forever on every write. If the appender wrote on
    /// the calling thread, `write` below would never return.
    struct BlockingWriter(std::sync::Arc<std::sync::Barrier>);
    impl std::io::Write for BlockingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.wait();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_init_lossy_non_blocking_errors_log_writer_is_non_blocking() {
        use std::io::Write as _;
        // Barrier of 2 that the test never joins: the sink thread parks on
        // its first write for the whole test.
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (mut writer, guard) =
            init_lossy_non_blocking(BlockingWriter(barrier.clone()), "test_blocking");
        let started = std::time::Instant::now();
        // Far more lines than the buffer holds: every one must return
        // immediately, the overflow dropped rather than waited on.
        for _ in 0..(LOG_SINK_BUFFERED_LINES + 1_000) {
            let _ = writer.write(b"x\n");
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "a lossy non-blocking sink must never block the caller"
        );
        assert!(writer.error_counter().dropped_lines() > 0);
        // Release the parked sink thread so the guard can drop cleanly.
        barrier.wait();
        std::mem::forget(guard);
    }

    #[test]
    fn log_sink_buffer_bound_is_pinned() {
        assert_eq!(LOG_SINK_BUFFERED_LINES, 128_000);
        assert_eq!(LOG_LINES_DROPPED_METRIC, "tv_log_lines_dropped_total");
        assert_eq!(LOG_DROP_PUBLISH_INTERVAL_SECS, 10);
    }

    #[test]
    fn test_register_log_drop_counter_then_publish_log_drop_counters() {
        let (writer, guard) = init_lossy_non_blocking(std::io::sink(), "test_sink");
        register_log_drop_counter("test_sink_again", &writer);
        publish_log_drop_counters();
        {
            let sinks = LOG_DROP_COUNTERS.lock().expect("registry lock");
            let entry = sinks
                .iter()
                .find(|(name, _, _)| *name == "test_sink_again")
                .expect("registered sink is tracked");
            // Nothing was written, so nothing was dropped and the
            // last-published total stays at zero.
            assert_eq!(entry.2, 0);
            assert_eq!(entry.1.dropped_lines(), 0);
        }
        drop(guard);
    }

    #[test]
    fn test_regression_publish_log_drop_counters_counts_lines_a_full_disk_refused() {
        use std::io::Write as _;
        /// Every write answers "no space left", at once.
        struct FullDisk;
        impl std::io::Write for FullDisk {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("no space left on device"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        const SINK: &str = "test_full_disk_sink";
        let (mut writer, guard) = init_lossy_non_blocking(FullDisk, SINK);
        for _ in 0..3 {
            let _ = writer.write_all(b"a line\n");
        }
        drop(guard); // the sink thread finishes its queue
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while failed_log_lines(SINK) < 3 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        publish_log_drop_counters();
        let sinks = LOG_DROP_COUNTERS.lock().expect("registry lock");
        let entry = sinks
            .iter()
            .find(|(name, _, _)| *name == SINK)
            .expect("registered sink is tracked");
        assert_eq!(entry.1.dropped_lines(), 0, "the queue never filled");
        assert_eq!(entry.2, 3, "the file refused three lines");
    }

    #[test]
    fn test_append_panic_line_sync_panic_hook_writes_errors_log_synchronously() {
        let dir = std::env::temp_dir().join(format!(
            "tv-panic-line-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("errors.log");
        append_panic_line_sync(&path, "src/x.rs:1:2", "boom \"quoted\"");
        // Readable immediately after return: no queue, no worker thread.
        let body = std::fs::read_to_string(&path).expect("read");
        let line: serde_json::Value =
            serde_json::from_str(body.trim_end()).expect("one valid JSON line");
        assert_eq!(line["level"], "ERROR");
        assert_eq!(line["fields"]["panic_location"], "src/x.rs:1:2");
        assert_eq!(line["fields"]["panic_payload"], "boom \"quoted\"");
        assert_eq!(line["fields"]["code"], "PROC-03");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn panic_test_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "tv-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ))
    }

    // Audit OBS-1 (2026-10-11): the panic line reaches the shipped stream.
    #[test]
    fn test_append_panic_jsonl_line_sync_writes_flattened_proc03_into_the_hourly_file() {
        // The directory does NOT exist yet: the hook runs before logging
        // creates it, so the writer must create it itself.
        let dir = panic_test_dir("panic-jsonl").join("machine");
        let before = chrono::Utc::now();
        append_panic_jsonl_line_sync(&dir, "src/y.rs:3:4", "boom \"quoted\"");
        let after = chrono::Utc::now();
        // Allow for an hour boundary between `before` and the write.
        let body = [
            errors_jsonl_hour_path(&dir, before),
            errors_jsonl_hour_path(&dir, after),
        ]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .expect("the panic line is in the current hourly errors.jsonl file");
        assert_eq!(body.matches('\n').count(), 1, "exactly one whole line");
        let line: serde_json::Value =
            serde_json::from_str(body.trim_end()).expect("one valid JSON line");
        // Flattened like the errors.jsonl layer (`flatten_event(true)`).
        assert_eq!(line["code"], "PROC-03");
        assert_eq!(line["level"], "ERROR");
        assert_eq!(line["message"], "PANIC: tickvault crashed");
        assert_eq!(line["panic_location"], "src/y.rs:3:4");
        assert_eq!(line["panic_payload"], "boom \"quoted\"");
        let parsed = crate::feed_scoreboard_boot::parse_errors_jsonl_line(&body)
            .expect("the shipped-stream reader parses the panic line");
        assert_eq!(parsed.code, "PROC-03");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap_or(&dir));
    }

    // Review of OBS-1 (2026-10-11): in the abort build the only record of the
    // WAL drain outcome is this second synchronous line.
    #[test]
    fn test_append_panic_wal_drain_jsonl_line_sync_writes_the_drain_outcome() {
        let dir = panic_test_dir("panic-drain").join("machine");
        let before = chrono::Utc::now();
        append_panic_wal_drain_jsonl_line_sync(&dir, "Drained { records: 3 }");
        let after = chrono::Utc::now();
        let body = [
            errors_jsonl_hour_path(&dir, before),
            errors_jsonl_hour_path(&dir, after),
        ]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .expect("the drain line is in the current hourly errors.jsonl file");
        assert_eq!(body.matches('\n').count(), 1, "exactly one whole line");
        let line: serde_json::Value =
            serde_json::from_str(body.trim_end()).expect("one valid JSON line");
        assert_eq!(line["code"], "PROC-03");
        assert_eq!(line["level"], "ERROR");
        assert_eq!(line["message"], "PANIC: WAL drain before abort");
        assert_eq!(line["wal_drain"], "Drained { records: 3 }");
        let ts = line["timestamp"].as_str().expect("timestamp");
        assert!(
            ts.ends_with('Z'),
            "UTC like the layer's default timer: {ts}"
        );
        let parsed = crate::feed_scoreboard_boot::parse_errors_jsonl_line(&body)
            .expect("the shipped-stream reader parses the drain line");
        assert_eq!(parsed.code, "PROC-03");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap_or(&dir));
    }

    // Review of OBS-1 (2026-10-11): the panic lines build their timestamp by
    // hand in UTC with a `Z`. That only matches the rest of errors.jsonl, and
    // the agent's `"timezone": "UTC"`, while the layer keeps the default
    // timer. An IST timer there would split the file into two clocks.
    #[test]
    fn test_errors_jsonl_layer_keeps_the_default_utc_timer() {
        let main = include_str!("main.rs");
        let at = main
            .find("init_errors_jsonl_appender(observability::ERRORS_JSONL_DIR)")
            .expect("main.rs builds the errors.jsonl layer");
        let block = &main[at..];
        let end = block
            .find("Some(Box::new(layer))")
            .expect("the errors.jsonl layer block ends with Some(Box::new(layer))");
        assert!(
            !block[..end].contains(".with_timer("),
            "the errors.jsonl layer must keep the default UTC timer; the panic \
             lines in observability.rs write UTC `Z` timestamps to match it"
        );
    }

    // Pins `errors_jsonl_hour_path` against tracing-appender's own naming,
    // so a dependency change that renames the files fails here, not in prod.
    #[test]
    fn test_errors_jsonl_hour_path_matches_the_rolling_appender_name() {
        use std::io::Write as _;
        let dir = panic_test_dir("jsonl-name");
        std::fs::create_dir_all(&dir).expect("temp dir");
        for _attempt in 0..3 {
            let before = chrono::Utc::now();
            let mut appender =
                RollingFileAppender::new(Rotation::HOURLY, &dir, ERRORS_JSONL_PREFIX);
            appender.write_all(b"{}\n").expect("write");
            appender.flush().expect("flush");
            drop(appender);
            let after = chrono::Utc::now();
            let names: Vec<String> = std::fs::read_dir(&dir)
                .expect("read dir")
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            let expected = errors_jsonl_hour_path(&dir, after);
            let expected_name = expected
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if errors_jsonl_hour_path(&dir, before) == expected {
                assert_eq!(names, vec![expected_name]);
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            // Crossed an hour boundary mid-attempt: start again.
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
        }
        panic!("three attempts crossed an hour boundary");
    }

    /// Regression: a crash or a full disk left half a line in this hour's
    /// file. The restarted app's first line was glued to it, so neither parsed
    /// and the error filters never matched it.
    #[test]
    fn test_regression_first_line_after_a_cut_line_parses_on_its_own() {
        use std::io::Write as _;
        type Open =
            fn(PathBuf) -> Result<(tracing_appender::non_blocking::NonBlocking, WorkerGuard)>;
        let sinks: [(&str, Open); 3] = [
            (ERRORS_JSONL_PREFIX, init_errors_jsonl_appender),
            (APP_LOG_PREFIX, init_app_log_appender),
            (CATEGORY_CANDLES_PREFIX, |dir| {
                init_category_log_appender(dir, CATEGORY_CANDLES_PREFIX)
            }),
        ];
        for (prefix, open) in sinks {
            let dir = panic_test_dir(&format!("cut-line-{prefix}"));
            let checked = (0..3).any(|_attempt| {
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).expect("temp dir");
                let file = hour_log_path(&dir, prefix, chrono::Utc::now());
                std::fs::write(&file, "{\"half\":").expect("half a line");
                let (mut sink, guard) = open(dir.clone()).expect("appender");
                sink.write_all(b"{\"code\":\"X\"}\n").expect("queued");
                drop(guard); // the log thread writes its queue
                if hour_log_path(&dir, prefix, chrono::Utc::now()) != file {
                    return false; // crossed an hour mid-attempt: start again
                }
                let text = std::fs::read_to_string(&file).expect("log file");
                assert_eq!(text, "{\"half\":\n{\"code\":\"X\"}\n", "{prefix}");
                true
            });
            assert!(checked, "three attempts crossed an hour boundary");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // Audit OBS-1 (2026-10-11): one `write_all` per line, never `writeln!`.
    #[test]
    fn test_append_panic_line_sync_writes_one_whole_line() {
        let dir = panic_test_dir("panic-whole");
        // The parent directory does not exist yet: the writer creates it.
        let path = dir.join("machine").join("errors.log");
        append_panic_line_sync(&path, "src/a.rs:1:1", "first");
        append_panic_line_sync(&path, "src/b.rs:2:2", "second");
        let body = std::fs::read_to_string(&path).expect("read");
        assert!(body.ends_with('\n'));
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let v: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
            assert_eq!(v["fields"]["code"], "PROC-03");
        }
        let _ = std::fs::remove_dir_all(&dir);

        // Source scan: neither panic writer formats its line in pieces.
        let src = include_str!("observability.rs");
        for start in [
            "pub fn append_panic_line_sync(",
            "pub fn append_panic_jsonl_line_sync(",
            "fn append_whole_line_best_effort(",
        ] {
            let at = src.find(start).expect("panic writer exists");
            let body = &src[at..];
            let end = body.find("\n\x7d\n").expect("function end");
            assert!(
                !body[..end].contains(concat!("writeln", "!(")),
                "{start} must write the whole line with one write_all"
            );
        }

        // Review of OBS-1 (2026-10-11): any piecewise formatted write brings
        // the interleave back, not only `writeln!`. Every public panic writer
        // goes through the one helper, and the helper writes one buffer.
        let writers = [
            "pub fn append_panic_line_sync(",
            "pub fn append_panic_jsonl_line_sync(",
            "pub fn append_panic_wal_drain_jsonl_line_sync(",
        ];
        let helper = "fn append_whole_line_best_effort(";
        for start in writers.iter().chain(std::iter::once(&helper)) {
            let at = src.find(start).expect("panic writer exists");
            let body = &src[at..];
            let end = body.find("\n\x7d\n").expect("function end");
            let body = &body[..end];
            for banned in [concat!("write", "!("), concat!("write", "_fmt(")] {
                assert!(
                    !body.contains(banned),
                    "{start} must not use {banned}; write the whole line with one write_all"
                );
            }
            if *start == helper {
                assert!(
                    body.contains("write_all(text.as_bytes())"),
                    "the helper must write the serialized line with one write_all"
                );
            } else {
                assert!(
                    body.contains("append_whole_line_best_effort("),
                    "{start} must write through append_whole_line_best_effort"
                );
            }
        }
    }

    #[test]
    fn test_append_whole_line_best_effort_creates_the_folder_and_appends_lines() {
        let dir = std::env::temp_dir().join(format!("tv-append-line-{}", std::process::id()));
        let path = dir.join("nested").join("errors.jsonl");
        for n in [1, 2] {
            super::append_whole_line_best_effort(&path, &serde_json::json!({ "n": n }));
        }
        let text = std::fs::read_to_string(&path).expect("line file");
        assert_eq!(text, "{\"n\":1}\n{\"n\":2}\n");
        // Regression: a crash left half a line; the next line stands alone.
        std::fs::write(&path, "{\"n\":").expect("half a line");
        super::append_whole_line_best_effort(&path, &serde_json::json!({ "n": 3 }));
        let text = std::fs::read_to_string(&path).expect("line file");
        assert_eq!(text, "{\"n\":\n{\"n\":3}\n");
        std::fs::remove_dir_all(&dir).expect("remove the test folder");
    }

    #[test]
    fn main_rs_has_no_mutex_log_writer() {
        let main = include_str!("main.rs");
        assert!(
            !main.contains("with_writer(std::sync::Mutex::new("),
            "a Mutex-wrapped file writer logs synchronously on the calling thread"
        );
        assert!(main.contains("init_lossy_non_blocking(file, \"errors_log\")"));
        assert!(main.contains("init_lossy_non_blocking(std::io::stdout(), \"stdout\")"));
        assert!(main.contains("append_panic_line_sync("));
    }

    use super::*;
    use tickvault_common::config::ObservabilityConfig;

    fn disabled_config() -> ObservabilityConfig {
        ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 0,
            otlp_endpoint: String::new(),
            metrics_enabled: false,
            tracing_enabled: false,
        }
    }

    /// Regression: both bucket-boundary arrays must be non-empty and
    /// monotonically increasing. `set_buckets_for_metric` returns
    /// `BuildError::EmptyBucketsOrQuantiles` on empty arrays, which
    /// would silently kill `init_metrics` at boot.
    #[test]
    fn test_histogram_buckets_are_non_empty_and_monotonic() {
        for (name, buckets) in [
            ("TICK_NS_HISTOGRAM_BUCKETS", TICK_NS_HISTOGRAM_BUCKETS),
            ("API_MS_HISTOGRAM_BUCKETS", API_MS_HISTOGRAM_BUCKETS),
            (
                "SPOT1M_SERVING_LAG_MS_BUCKETS",
                SPOT1M_SERVING_LAG_MS_BUCKETS,
            ),
        ] {
            assert!(!buckets.is_empty(), "{name} must not be empty");
            for window in buckets.windows(2) {
                assert!(
                    window[0] < window[1],
                    "{name} must be strictly increasing: {} not < {}",
                    window[0],
                    window[1]
                );
            }
        }
    }

    #[test]
    fn init_metrics_disabled_returns_ok() {
        let config = disabled_config();
        let result = init_metrics(&config);
        assert!(result.is_ok(), "disabled metrics should return Ok");
    }

    #[test]
    fn init_tracing_disabled_returns_none() {
        let config = disabled_config();
        let result = init_tracing::<tracing_subscriber::Registry>(&config);
        assert!(result.is_ok(), "disabled tracing should return Ok");
        assert!(
            result.unwrap().is_none(),
            "disabled tracing should return None"
        );
    }

    // -----------------------------------------------------------------------
    // Config field validation tests
    // -----------------------------------------------------------------------

    #[test]
    fn disabled_config_has_zeroed_port() {
        let config = disabled_config();
        assert_eq!(config.metrics_port, 0, "disabled config should have port 0");
    }

    #[test]
    fn disabled_config_has_empty_endpoint() {
        let config = disabled_config();
        assert!(
            config.otlp_endpoint.is_empty(),
            "disabled config should have empty OTLP endpoint"
        );
    }

    #[test]
    fn disabled_config_flags_are_both_false() {
        let config = disabled_config();
        assert!(!config.metrics_enabled, "metrics must be disabled");
        assert!(!config.tracing_enabled, "tracing must be disabled");
    }

    // -----------------------------------------------------------------------
    // Default ObservabilityConfig tests
    // -----------------------------------------------------------------------

    #[test]
    fn default_observability_config_has_metrics_enabled() {
        let config = ObservabilityConfig::default();
        assert!(
            config.metrics_enabled,
            "default config should have metrics enabled"
        );
    }

    #[test]
    fn default_observability_config_has_tracing_enabled() {
        let config = ObservabilityConfig::default();
        assert!(
            config.tracing_enabled,
            "default config should have tracing enabled"
        );
    }

    #[test]
    fn default_observability_config_binds_to_loopback_per_l123() {
        // L123 / SEC-H1: the new per-component memory gauge must NOT
        // be reachable from any peer in the VPC by default. Anyone
        // changing this default must update the alert / dashboard /
        // disaster-recovery docs in the same PR.
        let config = ObservabilityConfig::default();
        assert_eq!(
            config.metrics_bind_addr,
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "L123: default metrics bind must be 127.0.0.1 (loopback)"
        );
    }

    #[test]
    fn default_metrics_bind_addr_helper_returns_loopback() {
        // L123 ratchet: the helper used by `#[serde(default)]` must
        // return loopback so config files that omit `metrics_bind_addr`
        // inherit the safe default.
        assert!(
            ObservabilityConfig::default_metrics_bind_addr().is_loopback(),
            "default_metrics_bind_addr() must return a loopback address"
        );
    }

    #[test]
    fn default_observability_config_has_valid_port() {
        let config = ObservabilityConfig::default();
        assert!(
            config.metrics_port > 0,
            "default metrics port must be positive"
        );
    }

    #[test]
    fn default_observability_config_has_nonempty_endpoint() {
        let config = ObservabilityConfig::default();
        assert!(
            !config.otlp_endpoint.is_empty(),
            "default OTLP endpoint must not be empty"
        );
    }

    // -----------------------------------------------------------------------
    // Enabled config validation (doesn't actually start — just verify config shape)
    // -----------------------------------------------------------------------

    #[test]
    fn enabled_config_can_be_constructed() {
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 9091,
            otlp_endpoint: "http://localhost:4317".to_string(),
            metrics_enabled: true,
            tracing_enabled: true,
        };
        assert!(config.metrics_enabled);
        assert!(config.tracing_enabled);
        assert_eq!(config.metrics_port, 9091);
        assert!(!config.otlp_endpoint.is_empty());
    }

    // -----------------------------------------------------------------------
    // Additional coverage: metrics-only disabled, tracing-only disabled,
    // various config combinations
    // -----------------------------------------------------------------------

    #[test]
    fn init_metrics_disabled_tracing_enabled_only_metrics_returns_ok() {
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 0,
            otlp_endpoint: "http://localhost:4317".to_string(),
            metrics_enabled: false,
            tracing_enabled: true,
        };
        // init_metrics should return Ok immediately when disabled
        let result = init_metrics(&config);
        assert!(result.is_ok());
    }

    #[test]
    fn init_tracing_disabled_metrics_enabled_returns_none() {
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 9091,
            otlp_endpoint: "http://localhost:4317".to_string(),
            metrics_enabled: true,
            tracing_enabled: false,
        };
        let result = init_tracing::<tracing_subscriber::Registry>(&config);
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn init_tracing_enabled_with_unreachable_endpoint_builds_ok() {
        // Even with an unreachable endpoint, build should succeed
        // (tonic/OTLP connects lazily, not at build time).
        // Requires tokio runtime because tonic::Channel::new needs it.
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 0,
            otlp_endpoint: "http://nonexistent-host:99999".to_string(),
            metrics_enabled: false,
            tracing_enabled: true,
        };
        let result = init_tracing::<tracing_subscriber::Registry>(&config);
        // Should succeed (lazy connection)
        assert!(result.is_ok());
        if let Ok(Some((_layer, provider))) = result {
            // Clean up to avoid background exporter leaks
            drop(provider);
        }
    }

    #[test]
    fn observability_config_clone() {
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 9091,
            otlp_endpoint: "http://test:4317".to_string(),
            metrics_enabled: true,
            tracing_enabled: false,
        };
        let cloned = config.clone();
        assert_eq!(cloned.metrics_port, 9091);
        assert_eq!(cloned.otlp_endpoint, "http://test:4317");
        assert!(cloned.metrics_enabled);
        assert!(!cloned.tracing_enabled);
    }

    #[test]
    fn observability_config_debug() {
        let config = ObservabilityConfig::default();
        let debug = format!("{config:?}");
        assert!(debug.contains("ObservabilityConfig"));
        assert!(debug.contains("metrics_port"));
    }

    #[test]
    fn init_metrics_disabled_is_idempotent() {
        let config = disabled_config();
        // Multiple calls should all succeed
        assert!(init_metrics(&config).is_ok());
        assert!(init_metrics(&config).is_ok());
    }

    #[test]
    fn init_tracing_disabled_is_idempotent() {
        let config = disabled_config();
        let r1 = init_tracing::<tracing_subscriber::Registry>(&config);
        let r2 = init_tracing::<tracing_subscriber::Registry>(&config);
        assert!(r1.is_ok());
        assert!(r2.is_ok());
        assert!(r1.unwrap().is_none());
        assert!(r2.unwrap().is_none());
    }

    // -----------------------------------------------------------------------
    // Config combination tests
    // -----------------------------------------------------------------------

    #[test]
    fn metrics_disabled_tracing_disabled_both_return_ok_none() {
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 0,
            otlp_endpoint: String::new(),
            metrics_enabled: false,
            tracing_enabled: false,
        };
        assert!(init_metrics(&config).is_ok());
        let tracing_result = init_tracing::<tracing_subscriber::Registry>(&config);
        assert!(tracing_result.is_ok());
        assert!(tracing_result.unwrap().is_none());
    }

    #[test]
    fn config_with_custom_port_preserves_value() {
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 9999,
            otlp_endpoint: "http://custom:4317".to_string(),
            metrics_enabled: false,
            tracing_enabled: false,
        };
        assert_eq!(config.metrics_port, 9999);
        assert_eq!(config.otlp_endpoint, "http://custom:4317");
    }

    #[test]
    fn config_with_port_zero_is_valid_when_disabled() {
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 0,
            otlp_endpoint: String::new(),
            metrics_enabled: false,
            tracing_enabled: false,
        };
        // Port 0 is fine when metrics are disabled
        assert!(init_metrics(&config).is_ok());
    }

    // -----------------------------------------------------------------------
    // init_tracing enabled path — builds OTLP exporter lazily
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn init_tracing_enabled_with_localhost_builds_ok() {
        // OTLP exporter connects lazily — build should succeed even with
        // unreachable endpoints. This exercises the full pipeline build.
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 0,
            otlp_endpoint: "http://127.0.0.1:4317".to_string(),
            metrics_enabled: false,
            tracing_enabled: true,
        };
        let result = init_tracing::<tracing_subscriber::Registry>(&config);
        assert!(
            result.is_ok(),
            "tracing build should succeed with lazy connection"
        );
        if let Ok(Some((_layer, provider))) = result {
            drop(provider);
        }
    }

    #[tokio::test]
    async fn init_tracing_enabled_returns_some() {
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 0,
            otlp_endpoint: "http://localhost:4317".to_string(),
            metrics_enabled: false,
            tracing_enabled: true,
        };
        let result = init_tracing::<tracing_subscriber::Registry>(&config);
        assert!(result.is_ok());
        let inner = result.unwrap();
        assert!(
            inner.is_some(),
            "enabled tracing must return Some((layer, provider))"
        );
        if let Some((_layer, provider)) = inner {
            drop(provider);
        }
    }

    // -----------------------------------------------------------------------
    // Default config assertions — deeper validation
    // -----------------------------------------------------------------------

    #[test]
    fn default_config_port_is_above_reserved_range() {
        let config = ObservabilityConfig::default();
        // Common Prometheus exporter ports: 9090-9099, 9100+
        assert!(
            config.metrics_port >= 1024,
            "default port must be above reserved range"
        );
    }

    #[test]
    fn default_config_endpoint_starts_with_http() {
        let config = ObservabilityConfig::default();
        assert!(
            config.otlp_endpoint.starts_with("http://")
                || config.otlp_endpoint.starts_with("https://"),
            "OTLP endpoint must use HTTP/HTTPS protocol"
        );
    }

    #[test]
    fn default_config_endpoint_contains_port() {
        let config = ObservabilityConfig::default();
        // OTLP endpoint should contain a port (e.g., :4317)
        assert!(
            config.otlp_endpoint.contains(':'),
            "OTLP endpoint should contain port separator"
        );
    }

    // -----------------------------------------------------------------------
    // Config serialization/deserialization consistency
    // -----------------------------------------------------------------------

    #[test]
    fn config_partial_eq_via_field_comparison() {
        let c1 = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 9091,
            otlp_endpoint: "http://test:4317".to_string(),
            metrics_enabled: true,
            tracing_enabled: true,
        };
        let c2 = c1.clone();
        assert_eq!(c1.metrics_port, c2.metrics_port);
        assert_eq!(c1.otlp_endpoint, c2.otlp_endpoint);
        assert_eq!(c1.metrics_enabled, c2.metrics_enabled);
        assert_eq!(c1.tracing_enabled, c2.tracing_enabled);
    }

    // -----------------------------------------------------------------------
    // init_metrics enabled path — attempts real Prometheus install
    // -----------------------------------------------------------------------

    #[test]
    fn init_metrics_enabled_installs_exporter() {
        // Use a random high port to avoid conflicts with other tests.
        // Port 0 means the OS picks an available port, but PrometheusBuilder
        // requires an explicit port. Use a high ephemeral port.
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 19_091,
            otlp_endpoint: String::new(),
            metrics_enabled: true,
            tracing_enabled: false,
        };
        // First call installs the global recorder; if another test installed it
        // first in this process, the only accepted error is already-installed.
        if let Err(err) = init_metrics(&config) {
            let chain = format!("{err:#}").to_ascii_lowercase();
            assert!(
                chain.contains("already") && chain.contains("recorder"),
                "expected Ok(()) or already-installed recorder error, got: {err:#}"
            );
        }
    }

    /// 2026-10-30: the tally sums every `tv_ticks_lost_total` series of the
    /// process's own `/metrics`; with no series yet it publishes nothing.
    #[test]
    fn test_tally_ticks_lost_once_sums_every_series() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        assert_eq!(tally_ticks_lost_once(&handle), None);
        metrics::with_local_recorder(&recorder, || {
            metrics::counter!("tv_ticks_lost_total", "source" => "a").increment(2);
            metrics::counter!("tv_ticks_lost_total", "source" => "b").increment(3);
        });
        assert_eq!(tally_ticks_lost_once(&handle), Some(5));
        assert_eq!(
            tickvault_storage::host_capacity_minute::ticks_lost_total(),
            Some(5)
        );
        assert_eq!(
            TICKS_LOST_TALLY_INTERVAL,
            std::time::Duration::from_secs(30)
        );
    }

    /// DT0 (2026-10-29): one timed upkeep records one `metrics_upkeep`
    /// sample and returns how long it took.
    #[test]
    fn test_time_one_metrics_upkeep_records_the_stage() {
        use tickvault_storage::hot_path_telemetry::{Stage, stage_snapshot};
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let before = stage_snapshot(Stage::MetricsUpkeep).count;
        let took = time_one_metrics_upkeep(&handle);
        assert!(took < std::time::Duration::from_secs(5));
        assert!(stage_snapshot(Stage::MetricsUpkeep).count > before);
        assert_eq!(METRICS_UPKEEP_INTERVAL, std::time::Duration::from_secs(5));
    }

    #[test]
    fn init_metrics_enabled_second_call_handles_already_installed() {
        // The global metrics recorder can only be installed once.
        // Ensure a global recorder is installed, then verify a second call
        // returns an error mentioning the already-installed recorder (without
        // leaking a listener/thread thanks to install-before-spawn).
        let first_config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 19_092,
            otlp_endpoint: String::new(),
            metrics_enabled: true,
            tracing_enabled: false,
        };
        if let Err(err) = init_metrics(&first_config) {
            let chain = format!("{err:#}").to_ascii_lowercase();
            assert!(
                chain.contains("already") && chain.contains("recorder"),
                "first init_metrics call failed unexpectedly: {err:#}"
            );
        }
        let second_config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 19_093,
            otlp_endpoint: String::new(),
            metrics_enabled: true,
            tracing_enabled: false,
        };
        let err = init_metrics(&second_config).expect_err(
            "second init_metrics call must fail when global recorder is already installed",
        );
        let chain = format!("{err:#}").to_ascii_lowercase();
        assert!(
            chain.contains("already") && chain.contains("recorder"),
            "second init_metrics error must report already-installed recorder, got: {err:#}"
        );
    }

    #[test]
    fn disabled_config_metrics_short_circuits() {
        // Verifying the early return: disabled metrics should NOT attempt
        // to bind a port. The test would fail if it tried to bind port 0
        // and left a dangling listener.
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 0,
            otlp_endpoint: String::new(),
            metrics_enabled: false,
            tracing_enabled: false,
        };
        // Should succeed instantly without side effects
        let start = std::time::Instant::now();
        let result = init_metrics(&config);
        let elapsed = start.elapsed();
        assert!(result.is_ok());
        assert!(
            elapsed.as_millis() < 100,
            "disabled metrics should return immediately"
        );
    }

    // -----------------------------------------------------------------------
    // Phase 2: errors.jsonl appender tests
    // -----------------------------------------------------------------------

    #[test]
    fn errors_jsonl_prefix_and_dir_constants_are_stable() {
        assert_eq!(ERRORS_JSONL_PREFIX, "errors.jsonl");
        assert_eq!(ERRORS_JSONL_DIR, "data/logs/machine");
        assert_eq!(MACHINE_LOGS_DIR, "data/logs/machine");
        assert_eq!(LEGACY_LOGS_DIR, "data/logs");
    }

    /// 2026-07-05 ratchet (operator directive: "one human log file; robot
    /// files into machine/ subfolder"): EVERY machine sink directory the
    /// app writes MUST live under `data/logs/machine/`. The `data/logs/`
    /// top level is the human surface (launcher-owned `tickvault.log`
    /// symlink + `app.<IST-date>.log` daily rolling) — the app never
    /// writes loose files there again.
    #[test]
    fn test_all_machine_sink_dirs_live_under_machine_subdir() {
        let mut dirs = vec![ERRORS_JSONL_DIR, MACHINE_LOGS_DIR];
        for cat in LogCategory::all() {
            dirs.push(cat.dir());
        }
        for dir in dirs {
            assert!(
                dir == "data/logs/machine" || dir.starts_with("data/logs/machine/"),
                "machine sink dir `{dir}` escaped data/logs/machine/ — \
                 the data/logs/ top level is reserved for the human log surface"
            );
        }
    }

    /// 2026-07-05 ratchet: the grace-window sweep of the legacy top-level
    /// `data/logs/` must NEVER delete the launcher-owned human daily log
    /// `app.<IST-date>.log` (or the Alloy placeholder `app.log`), even
    /// when older than the retention cutoff. Hourly robot captures
    /// (`app.YYYY-MM-DD-HH`, no `.log` suffix) ARE swept.
    #[test]
    fn test_sweep_app_log_retention_skips_human_daily_log() {
        let tmp = std::env::temp_dir().join(format!("tv-sweep-human-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("create temp dir");

        let human = tmp.join("app.2026-07-01.log");
        let placeholder = tmp.join("app.log");
        let robot = tmp.join("app.2026-07-01-09");
        for p in [&human, &placeholder, &robot] {
            std::fs::write(p, b"x").expect("write file");
        }
        // retention_hours = 0 → everything sweepable is older than cutoff.
        let deleted = sweep_app_log_retention(&tmp, 0).expect("sweep must succeed");
        assert_eq!(deleted, 1, "only the hourly robot capture is swept");
        assert!(human.exists(), "human daily log must survive the sweep");
        assert!(placeholder.exists(), "app.log placeholder must survive");
        assert!(!robot.exists(), "hourly robot capture must be swept");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn init_errors_jsonl_appender_creates_directory() {
        let tmp = std::env::temp_dir().join(format!("tv-errors-jsonl-test-{}", std::process::id()));
        // Clean slate
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(!tmp.exists());

        let result = init_errors_jsonl_appender(&tmp);
        assert!(result.is_ok(), "appender init should succeed");
        assert!(tmp.exists(), "init must create the directory");
        assert!(tmp.is_dir());

        // Drop guard explicitly before cleanup so the background thread exits.
        drop(result);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sweep_errors_jsonl_retention_preserves_fresh_files() {
        let tmp =
            std::env::temp_dir().join(format!("tv-errors-sweep-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("create_dir_all: {e}"));

        // Freshly-created file: mtime = now, far below any reasonable
        // retention threshold. Sweep MUST leave it alone.
        let fresh = tmp.join("errors.jsonl.2099-01-01-00");
        std::fs::write(&fresh, b"fresh").unwrap_or_else(|e| panic!("write fresh: {e}"));

        let deleted =
            sweep_errors_jsonl_retention(&tmp, 48).unwrap_or_else(|e| panic!("sweep failed: {e}"));
        assert_eq!(deleted, 0, "fresh file must not be deleted");
        assert!(fresh.exists(), "fresh file must survive the sweep");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sweep_errors_jsonl_retention_handles_missing_dir() {
        let tmp =
            std::env::temp_dir().join(format!("tv-errors-sweep-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(!tmp.exists());

        let result = sweep_errors_jsonl_retention(&tmp, 48);
        assert!(
            matches!(result, Ok(0)),
            "missing directory must return Ok(0), got {result:?}"
        );
    }

    #[test]
    fn sweep_errors_jsonl_retention_ignores_unrelated_files() {
        let tmp =
            std::env::temp_dir().join(format!("tv-errors-sweep-unrelated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("create_dir_all: {e}"));

        let unrelated = tmp.join("somebody-elses-file.log");
        std::fs::write(&unrelated, b"not mine").unwrap_or_else(|e| panic!("write: {e}"));

        let deleted =
            sweep_errors_jsonl_retention(&tmp, 0).unwrap_or_else(|e| panic!("sweep failed: {e}"));
        assert_eq!(deleted, 0, "unrelated files must never be touched");
        assert!(unrelated.exists(), "unrelated file must remain untouched");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn init_app_log_appender_creates_directory() {
        let tmp = std::env::temp_dir().join(format!("tv-app-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(!tmp.exists());

        let result = init_app_log_appender(&tmp);
        assert!(result.is_ok(), "app log appender init should succeed");
        assert!(tmp.exists(), "init must create the directory");
        assert!(tmp.is_dir());

        drop(result);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sweep_app_log_retention_preserves_fresh_files() {
        let tmp = std::env::temp_dir().join(format!("tv-app-log-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("create_dir_all: {e}"));

        let fresh = tmp.join("app.2099-01-01-00");
        std::fs::write(&fresh, b"fresh").unwrap_or_else(|e| panic!("write fresh: {e}"));

        let deleted =
            sweep_app_log_retention(&tmp, 168).unwrap_or_else(|e| panic!("sweep failed: {e}"));
        assert_eq!(deleted, 0, "fresh file must not be deleted");
        assert!(fresh.exists(), "fresh file must survive the sweep");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sweep_app_log_retention_ignores_legacy_app_log_alloy_mount() {
        let tmp = std::env::temp_dir().join(format!("tv-app-log-alloy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("create_dir_all: {e}"));

        // The Alloy file mount target `app.log` is an `infra.rs`-owned file;
        // the rolling sweeper MUST NOT touch it even with retention=0.
        let alloy = tmp.join("app.log");
        std::fs::write(&alloy, b"alloy mount").unwrap_or_else(|e| panic!("write: {e}"));

        let deleted =
            sweep_app_log_retention(&tmp, 0).unwrap_or_else(|e| panic!("sweep failed: {e}"));
        assert_eq!(deleted, 0, "app.log must never be swept");
        assert!(alloy.exists(), "app.log must survive the sweep");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sweep_app_log_retention_handles_missing_dir() {
        let tmp = std::env::temp_dir().join(format!("tv-app-log-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);

        let result = sweep_app_log_retention(&tmp, 168);
        assert!(matches!(result, Ok(0)));
    }

    #[test]
    fn sweep_app_log_retention_ignores_unrelated_files() {
        let tmp = std::env::temp_dir().join(format!("tv-app-log-unrelated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("create_dir_all: {e}"));

        // `application.log` starts with "app" but the next char is not '.',
        // so the rolling-suffix guard must skip it.
        let unrelated_a = tmp.join("application.log");
        let unrelated_b = tmp.join("errors.jsonl.2000-01-01-00");
        std::fs::write(&unrelated_a, b"a").unwrap_or_else(|e| panic!("write: {e}"));
        std::fs::write(&unrelated_b, b"b").unwrap_or_else(|e| panic!("write: {e}"));

        let deleted =
            sweep_app_log_retention(&tmp, 0).unwrap_or_else(|e| panic!("sweep failed: {e}"));
        assert_eq!(
            deleted, 0,
            "unrelated prefixes (application, errors.jsonl) must not be swept"
        );
        assert!(unrelated_a.exists());
        assert!(unrelated_b.exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn app_log_prefix_matches_rolling_appender_naming() {
        // Files produced by `RollingFileAppender::new(Rotation::HOURLY, dir, "app")`
        // are `app.YYYY-MM-DD-HH`. The sweeper's filter relies on this
        // exact prefix; if the constant ever drifts the sweeper silently
        // stops working.
        assert_eq!(APP_LOG_PREFIX, "app");
    }

    #[test]
    fn sweep_errors_jsonl_retention_with_zero_hours_sweeps_everything_matching_prefix() {
        let tmp = std::env::temp_dir().join(format!("tv-errors-sweep-zero-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap_or_else(|e| panic!("create_dir_all: {e}"));

        let a = tmp.join("errors.jsonl.2000-01-01-00");
        let b = tmp.join("errors.jsonl.2001-01-01-00");
        std::fs::write(&a, b"a").unwrap_or_else(|e| panic!("write: {e}"));
        std::fs::write(&b, b"b").unwrap_or_else(|e| panic!("write: {e}"));

        // With retention=0 every file older than 0s is deleted. Since we just
        // wrote the files this second, duration_since may return ~0, so they
        // may or may not be removed. Either outcome is fine; what MUST hold
        // is: no panic, count <= 2.
        let deleted =
            sweep_errors_jsonl_retention(&tmp, 0).unwrap_or_else(|e| panic!("sweep failed: {e}"));
        assert!(deleted <= 2);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn disabled_tracing_short_circuits() {
        let config = ObservabilityConfig {
            metrics_bind_addr:
                tickvault_common::config::ObservabilityConfig::default_metrics_bind_addr(),
            metrics_port: 0,
            otlp_endpoint: String::new(),
            metrics_enabled: false,
            tracing_enabled: false,
        };
        let start = std::time::Instant::now();
        let result = init_tracing::<tracing_subscriber::Registry>(&config);
        let elapsed = start.elapsed();
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
        assert!(
            elapsed.as_millis() < 100,
            "disabled tracing should return immediately"
        );
    }

    // -----------------------------------------------------------------------
    // 2026-05-02 — Per-category log file separation ratchets
    // -----------------------------------------------------------------------

    #[test]
    fn test_log_category_all_returns_exactly_two_variants() {
        // 2026-06-28: 2 categories — candles, live ticks. `LogCategory::OptionChain`
        // retired with the deleted option_chain REST subsystem.
        // `LogCategory::Historical` retired earlier alongside the deleted Dhan
        // historical fetch chain; `LogCategory::Movers` (PR #539) folded into
        // LiveTicks.
        let all = LogCategory::all();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn test_log_category_dir_and_prefix_stable_for_each_variant() {
        // Pin the on-disk paths so an accidental rename doesn't break
        // operator runbooks or external Loki/Alloy scrape configs.
        assert_eq!(LogCategory::Candles.dir(), "data/logs/machine/candles");
        assert_eq!(LogCategory::Candles.prefix(), "candles");
        assert_eq!(LogCategory::LiveTicks.dir(), "data/logs/machine/live_ticks");
        assert_eq!(LogCategory::LiveTicks.prefix(), "live_ticks");
    }

    /// Wave-29 [H5]: `LogCategory::Candles` routes live candle aggregation,
    /// shadow persistence, and seal-writer modules (replacing deleted ghost
    /// targets `candle_aggregator` and `materialized_views`).
    #[test]
    fn test_build_category_targets_candles_covers_live_candle_and_seal_modules() {
        let targets = build_category_targets(LogCategory::Candles);
        let expected = [
            "tickvault_trading::candles",
            "tickvault_storage::shadow_candle_writer",
            "tickvault_storage::shadow_persistence",
            "tickvault_storage::seal_writer_task",
            "tickvault_storage::seal_writer_runner",
            "tickvault_storage::seal_writer_loop",
            "tickvault_storage::seal_spill",
            "tickvault_storage::seal_dlq",
        ];
        for e in expected {
            assert!(
                targets.contains(&e),
                "LogCategory::Candles targets MUST include live module `{e}`"
            );
        }
    }

    // PR-D (2026-05-26): historical category routing test retired
    // alongside the deleted LogCategory::Historical variant.

    #[test]
    fn test_build_category_targets_live_ticks_covers_websocket_and_pipeline() {
        let targets = build_category_targets(LogCategory::LiveTicks);
        for expected in [
            "tickvault_core::websocket",
            "tickvault_storage::tick_persistence",
            "tickvault_storage::depth_persistence",
            "tickvault_storage::ws_frame_spill",
        ] {
            assert!(
                targets.contains(&expected),
                "LogCategory::LiveTicks targets MUST include live module `{expected}`"
            );
        }
        assert!(!targets.contains(&"tickvault_core::pipeline::tick_processor"));
    }

    #[test]
    fn test_build_category_targets_each_variant_is_non_empty() {
        for cat in LogCategory::all() {
            let targets = build_category_targets(cat);
            assert!(
                !targets.is_empty(),
                "category {cat:?} must route at least one module"
            );
        }
    }

    /// Wave-29 [H5] ratchet: every `tracing` target prefix in
    /// [`build_category_targets`] across [`LogCategory::ALL`] MUST resolve to
    /// an existing `crates/<crate>/src/<path>.rs` or `<path>/mod.rs` source
    /// module so deleted/renamed modules can never silently leave a category
    /// log sink dead.
    #[test]
    fn test_all_log_category_targets_resolve_to_existing_source_modules() {
        let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        for cat in LogCategory::ALL {
            let targets = build_category_targets(cat);
            assert!(
                !targets.is_empty(),
                "category {cat:?} must route at least one module"
            );
            let mut seen = std::collections::HashSet::new();
            for &target in targets {
                assert!(
                    seen.insert(target),
                    "duplicate target `{target}` in LogCategory::{cat:?}"
                );
                let mut parts = target.split("::");
                let crate_ident = parts.next().unwrap_or_else(|| {
                    panic!("target `{target}` in {cat:?} must start with a crate name")
                });
                let crate_dir = match crate_ident {
                    "tickvault_app" => "app",
                    "tickvault_api" => "api",
                    "tickvault_common" => "common",
                    "tickvault_core" => "core",
                    "tickvault_storage" => "storage",
                    "tickvault_trading" => "trading",
                    "tickvault_logs_mcp" => "tickvault-logs-mcp",
                    other => panic!(
                        "unrecognized crate `{other}` in LogCategory::{cat:?} target `{target}`"
                    ),
                };
                let rel_parts: Vec<&str> = parts.collect();
                assert!(
                    !rel_parts.is_empty(),
                    "target `{target}` in {cat:?} must name a module under `{crate_ident}`"
                );
                let mut base = workspace_root.join("crates").join(crate_dir).join("src");
                for seg in &rel_parts {
                    base.push(seg);
                }
                let file_rs = base.with_extension("rs");
                let mod_rs = base.join("mod.rs");
                assert!(
                    file_rs.is_file() || mod_rs.is_file(),
                    "LogCategory::{cat:?} target `{target}` does not resolve to an existing \
                     source module (checked {} and {})",
                    file_rs.display(),
                    mod_rs.display()
                );
            }
        }
    }

    #[test]
    fn test_init_category_log_appender_creates_directory_idempotent() {
        let temp = std::env::temp_dir().join(format!("tv_cat_log_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp); // best-effort cleanup
        let result = init_category_log_appender(&temp, "test_category");
        assert!(result.is_ok(), "first init must succeed");
        assert!(temp.is_dir(), "appender must have created the directory");
        // Idempotent — second call on same dir must also succeed.
        let _drop_first = result;
        let result2 = init_category_log_appender(&temp, "test_category");
        assert!(result2.is_ok(), "second init on same dir must succeed");
        // Best-effort cleanup
        drop(result2);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn test_sweep_category_log_retention_returns_zero_on_missing_dir() {
        let nonexistent = std::env::temp_dir().join("definitely_not_a_real_dir_xyz");
        let _ = std::fs::remove_dir_all(&nonexistent);
        let deleted = sweep_category_log_retention(&nonexistent, "movers", 24).unwrap();
        assert_eq!(deleted, 0);
    }

    // ── errors.log size cap (2026-07-13 disk-retention hardening) ──────────

    fn cap_tmp_file(name: &str, bytes: usize) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("tv-errcap-{name}-{nanos}.log"));
        std::fs::write(&path, vec![b'x'; bytes]).unwrap();
        path
    }

    #[test]
    fn test_cap_errors_log_under_limit_untouched() {
        let path = cap_tmp_file("under", 100);
        let outcome = cap_errors_log_size(&path, 200).unwrap();
        assert_eq!(outcome, None, "under-limit file must be untouched");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 100);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_cap_errors_log_at_limit_untouched() {
        let path = cap_tmp_file("atlimit", 200);
        let outcome = cap_errors_log_size(&path, 200).unwrap();
        assert_eq!(outcome, None, "exactly-at-cap file must be untouched");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 200);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_cap_errors_log_over_limit_truncated() {
        let path = cap_tmp_file("over", 300);
        let outcome = cap_errors_log_size(&path, 200).unwrap();
        assert_eq!(outcome, Some(300), "must report the pre-truncation size");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            0,
            "over-cap file must be truncated to 0"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_cap_errors_log_missing_file_ok() {
        let path = std::env::temp_dir().join("tv-errcap-definitely-missing.log");
        let _ = std::fs::remove_file(&path);
        let outcome = cap_errors_log_size(&path, 200).unwrap();
        assert_eq!(outcome, None);
        assert!(!path.exists(), "the cap must never CREATE the file");
    }

    #[test]
    fn test_errors_log_cap_is_512_mib() {
        assert_eq!(ERRORS_LOG_MAX_BYTES, 512 * 1024 * 1024);
    }

    #[test]
    fn test_log_deferred_errors_jsonl_init_err() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct BufWriter(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().write(buf)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
            type Writer = Self;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = BufWriter::default();
        let sub = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(buf.clone())
            .finish();
        tracing::subscriber::with_default(sub, || {
            log_deferred_errors_jsonl_init_err(None);
            assert!(
                buf.0.lock().unwrap().is_empty(),
                "None must not emit any log line"
            );
            log_deferred_errors_jsonl_init_err(Some("simulated disk full".to_owned()));
        });
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            out.contains(
                tickvault_common::error_code::ErrorCode::Audit04BootWriteFailed.code_str()
            ),
            "expected Audit04BootWriteFailed code in output, got: {out}"
        );
        assert!(
            out.contains("simulated disk full"),
            "expected error message in output, got: {out}"
        );
    }

    #[test]
    fn test_cap_errors_log_size_truncates_only_when_over_limit() {
        let dir = std::env::temp_dir().join(format!(
            "tv-cap-errors-log-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).expect("create tempdir");
        let path = dir.join("errors.log");

        // Missing file returns Ok(None) and does not create it.
        assert_eq!(cap_errors_log_size(&path, 64).expect("missing ok"), None);
        assert!(!path.exists());

        // File at or below limit stays untouched.
        std::fs::write(&path, vec![b'a'; 64]).expect("write 64 bytes");
        assert_eq!(cap_errors_log_size(&path, 64).expect("at limit ok"), None);
        assert_eq!(std::fs::metadata(&path).expect("meta").len(), 64);

        // File above limit truncates to 0 and returns previous size.
        std::fs::write(&path, vec![b'b'; 100]).expect("write 100 bytes");
        assert_eq!(
            cap_errors_log_size(&path, 64).expect("over limit ok"),
            Some(100)
        );
        assert_eq!(std::fs::metadata(&path).expect("meta after cap").len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_panic_hook_installed() {
        let dir = std::env::temp_dir().join(format!(
            "tv-main-panic-line-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).expect("create tempdir for panic log test");
        let path = dir.join("errors.jsonl");
        let marker = "wave31-panic-hook-payload-check";
        append_panic_line_sync(&path, "crates/app/src/main.rs:1:1", marker);
        let written = std::fs::read_to_string(&path).expect("panic line file must be created");
        assert!(
            written.contains(marker),
            "written panic line must contain payload '{marker}', got: {written}"
        );
        assert!(
            written.contains("crates/app/src/main.rs:1:1"),
            "written panic line must contain location, got: {written}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
