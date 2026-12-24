//! Where the warm-up's candles come from, its report file and its light.
//!
//! Each past session is read from this box's `candles_1m`. When the box no
//! longer has any row of that day (it keeps about two weeks), the day's
//! archived copy is read from the cold bucket. Both are our own candles; no
//! broker is asked. A database that does not answer is asked again until
//! 09:00; any other error refuses the whole load (`warm_start`).
//!
//! Cold: runs once on the `tv-live-fill` thread before its first tick, and
//! ends by 09:00. Per session: one query per [`IDS_PER_QUERY`] instruments
//! (`security_id` is not indexed, so QuestDB scans the day's rows each time),
//! or one download of about 65 MB per stored copy. Not measured.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::config::ApplicationConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::market_hours::{
    SessionDayInfo, covered_calendar_session_day, installed_order_day,
};
use tickvault_common::special_days::DayKind;
use tickvault_storage::candle_history_fetch::{
    HISTORY_SOURCE, HistoryRow, contract_tag, fetch_history_day, segment_code_of,
};
use tickvault_storage::held_days::HeldDays;
use tickvault_storage::s3_cold::S3Cold;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::engine::StrategyEngine;
use tracing::{info, warn};

use super::chain::LiveFillChain;
use super::timing::{SESSION_CLOSE_SOD, SESSION_OPEN_SOD};
use super::wall_ist_ns;
use super::warm_start::{DayRows, DayStatus, HistorySource, WarmReport};
use crate::live_fill_report::recheck::ts_text;
use crate::live_fill_report::rows::{json_i64, parse_ts_nanos};

/// Gauges: instruments whose light is green, and instruments in all. Both 0
/// while no light is required. Local `/metrics` only.
pub const WARM_READY_GAUGE: &str = "tv_live_fill_warm_ready";
pub const WARM_TOTAL_GAUGE: &str = "tv_live_fill_warm_total";
/// Where each load's report is written.
const REPORT_DIR: &str = "data/strategy-warmup";
/// Where an archived day is downloaded to and removed from.
const STAGING_DIR: &str = "data/strategy-warmup/staging";
/// Instruments asked for in one query (keeps the request URL short).
const IDS_PER_QUERY: usize = 500;
/// Most rows one id can have in a session: 375 minutes in up to 8 segments.
const ROWS_PER_ID: usize = 375 * 8;
const QUERY_TIMEOUT_SECS: u64 = 60;
/// Waits before each retry of a failed query, seconds (the database may still
/// be starting at 08:30). A database that is not answering is asked again
/// after the last wait, over and over, until the caller's budget ends at 09:00.
const RETRY_WAITS_SECS: [u64; 4] = [2, 4, 8, 16];
/// How often such a wait looks whether the process is stopping.
const STOP_CHECK_MS: u64 = 200;
/// 09:14:00 IST: the ready count is logged once.
const LIGHT_CHECK_SECS_OF_DAY: i64 = 9 * 3_600 + 14 * 60;
const SECS_PER_DAY: i64 = 86_400;
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// Sets both gauges. Two stores.
pub fn publish_light(ready: u32, total: u32) {
    metrics::gauge!(WARM_READY_GAUGE).set(f64::from(ready));
    metrics::gauge!(WARM_TOTAL_GAUGE).set(f64::from(total));
}

/// The chain thread's once-a-second look at the light.
#[derive(Debug, Default)]
pub struct WarmLight {
    logged_day: Option<i64>,
}

impl WarmLight {
    /// Whether the 09:14 line is due now: once a day, from 09:14 to the
    /// strategy close. O(1).
    fn line_due(&mut self, wall_ist_ns: i64) -> bool {
        let secs = wall_ist_ns.div_euclid(NANOS_PER_SEC);
        let day = secs.div_euclid(SECS_PER_DAY);
        if !(LIGHT_CHECK_SECS_OF_DAY..SESSION_CLOSE_SOD).contains(&secs.rem_euclid(SECS_PER_DAY))
            || self.logged_day == Some(day)
        {
            return false;
        }
        self.logged_day = Some(day);
        true
    }

    /// Publishes `ready of total` and logs it once at 09:14 (log only, no
    /// page). Nothing while no light is required. O(1).
    pub fn tick(&mut self, counts: Option<(u32, u32)>, wall_ist_ns: i64) {
        let Some((ready, total)) = counts else {
            return;
        };
        publish_light(ready, total);
        if !self.line_due(wall_ist_ns) {
            return;
        }
        if ready == total {
            info!(ready, total, "strategy warm-up: every instrument is ready");
        } else {
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_not_warm",
                ready,
                total,
                "strategy warm-up: some instruments are not ready; they take no new entry \
                 until they are (paper only, exits still pass)"
            );
        }
    }
}

/// The status of a day from the calendar's answer and the hold list. Pure.
fn day_status_of(info: Option<SessionDayInfo>, held: bool) -> DayStatus {
    match info {
        None => DayStatus::Unknown,
        Some(i) if !i.trading && i.muhurat_end_secs.is_none() => DayStatus::Closed,
        Some(_) if held => DayStatus::Held,
        Some(i) if i.trading && i.muhurat_end_secs.is_none() => DayStatus::Regular,
        Some(_) => DayStatus::Special,
    }
}

/// [`day_status_of`], where a trading day the exchange cut short (it never
/// stands as "yesterday") is no regular session: it lacks minutes for every
/// instrument. Pure.
fn session_status_of(info: Option<SessionDayInfo>, held: bool, kind: Option<DayKind>) -> DayStatus {
    match day_status_of(info, held) {
        DayStatus::Regular if kind == Some(DayKind::CutShort) => DayStatus::Special,
        status => status,
    }
}

fn date_of(ist_day: i64) -> Option<NaiveDate> {
    chrono::DateTime::from_timestamp(ist_day.checked_mul(SECS_PER_DAY)?, 0).map(|d| d.date_naive())
}

/// The query for one session of `ids`, and its row cap (one row more is asked
/// for, so a cut answer shows). Pure.
fn candles_sql(ist_day: i64, ids: &[u64]) -> (String, usize) {
    let midnight = ist_day.saturating_mul(SECS_PER_DAY);
    let cap = ids.len().saturating_mul(ROWS_PER_ID);
    let list = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    (
        format!(
            "SELECT ts, security_id, segment, open, high, low, close, volume, contract \
             FROM {HISTORY_SOURCE} WHERE ts >= '{}' AND ts < '{}' AND feed = 'dhan' \
             AND security_id IN ({list}) LIMIT {}",
            ts_text(midnight.saturating_add(SESSION_OPEN_SOD)),
            ts_text(midnight.saturating_add(SESSION_CLOSE_SOD)),
            cap.saturating_add(1)
        ),
        cap,
    )
}

/// The wanted candles of a [`candles_sql`] answer. O(rows).
///
/// # Errors
/// Not JSON, more rows than `cap`, or a wanted row with an unreadable cell.
fn parse_candles(
    body: &str,
    cap: usize,
    wanted: &HashSet<(u64, u8)>,
) -> Result<Vec<HistoryRow>, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| "response is not valid JSON".to_owned())?;
    let dataset = value
        .get("dataset")
        .and_then(|d| d.as_array())
        .ok_or_else(|| "response has no `dataset` array".to_owned())?;
    if dataset.len() > cap {
        return Err(format!("more than {cap} candles in one answer"));
    }
    let mut out = Vec::with_capacity(dataset.len());
    for raw in dataset {
        let cell = |i: usize| raw.get(i).unwrap_or(&serde_json::Value::Null);
        let id = json_i64(cell(1)).and_then(|v| u64::try_from(v).ok());
        let segment = cell(2).as_str().and_then(segment_code_of);
        let (Some(security_id), Some(segment)) = (id, segment) else {
            return Err("a candle without an instrument".to_owned());
        };
        if !wanted.contains(&(security_id, segment)) {
            continue;
        }
        let price = |i: usize| cell(i).as_f64();
        let (Some(ts), Some(open), Some(high), Some(low), Some(close), Some(volume)) = (
            parse_ts_nanos(cell(0)),
            price(3),
            price(4),
            price(5),
            price(6),
            json_i64(cell(7)),
        ) else {
            return Err(format!("an unreadable candle of instrument {security_id}"));
        };
        out.push(HistoryRow {
            open_ist_secs: ts.div_euclid(NANOS_PER_SEC),
            security_id,
            segment,
            open,
            high,
            low,
            close,
            volume: volume.unsigned_abs(),
            contract: contract_tag(cell(8).as_str().unwrap_or("")),
        });
    }
    Ok(out)
}

/// Why a query gave no body.
#[derive(Debug, Clone, PartialEq, Eq)]
struct QueryError {
    text: String,
    /// The database is not answering (no connection, a timeout, a 5xx): the
    /// same question can still be answered later. Any other refusal is about
    /// the question itself.
    not_answering: bool,
}

/// One GET, bounded by [`QUERY_TIMEOUT_SECS`].
async fn get_body(exec_url: &str, sql: &str) -> Result<String, QueryError> {
    let fail = |text: String, not_answering: bool| QueryError {
        text,
        not_answering,
    };
    let client = tickvault_storage::http_client::shared_probe_client()
        .map_err(|e| fail(format!("client build: {e}"), false))?;
    let resp = client
        .get(exec_url)
        .timeout(Duration::from_secs(QUERY_TIMEOUT_SECS))
        .query(&[("query", sql)])
        .send()
        .await
        .map_err(|e| fail(format!("request: {e}"), true))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(fail(format!("status {status}"), status.is_server_error()));
    }
    resp.text()
        .await
        .map_err(|e| fail(format!("body: {e}"), true))
}

/// The wait before the next try after `tries` earlier failures of this kind,
/// `None` to give up. O(1).
fn retry_wait(tries: usize, not_answering: bool) -> Option<Duration> {
    let last = RETRY_WAITS_SECS.len() - 1;
    let i = if not_answering {
        tries.min(last)
    } else {
        tries
    };
    RETRY_WAITS_SECS.get(i).map(|s| Duration::from_secs(*s))
}

/// Waits `wait`, in short steps; `false` as soon as the process stops, so a
/// long wait here never outlives the runtime whose timer it uses.
async fn wait_unless_stopping(wait: Duration, stopping: &impl Fn() -> bool) -> bool {
    let end = tokio::time::Instant::now() + wait;
    while !stopping() {
        let left = end.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        tokio::time::sleep(left.min(Duration::from_millis(STOP_CHECK_MS))).await;
    }
    false
}

/// The body of one query, asked again by [`retry_wait`]. With no answer it
/// ends only when `stopping`: the caller bounds it.
///
/// # Errors
/// The database refused the question every time, or the process is stopping.
async fn body_with_retries<F: Future<Output = Result<String, QueryError>>>(
    mut ask: impl FnMut() -> F,
    stopping: impl Fn() -> bool,
) -> Result<String, String> {
    // Counted apart: a database just back may refuse its first questions.
    let (mut silent, mut refused) = (0usize, 0usize);
    loop {
        let e = match ask().await {
            Ok(body) => return Ok(body),
            Err(e) => e,
        };
        let tries = if e.not_answering {
            &mut silent
        } else {
            &mut refused
        };
        let Some(wait) = retry_wait(*tries, e.not_answering) else {
            return Err(e.text);
        };
        *tries = tries.saturating_add(1);
        if e.not_answering && *tries == RETRY_WAITS_SECS.len() {
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_warm_up_database_waiting",
                error = %e.text,
                "strategy warm-up: the database is not answering; it is asked again until 09:00"
            );
        }
        if !wait_unless_stopping(wait, &stopping).await {
            return Err(format!("{} (the process is stopping)", e.text));
        }
    }
}

/// The stored candles: this box's database, then the cold bucket.
pub struct StoredCandles {
    handle: tokio::runtime::Handle,
    exec_url: String,
    archive_bucket: String,
    s3: Option<S3Cold>,
}

impl StoredCandles {
    async fn read(&mut self, ist_day: i64, keys: &[InstrumentKey]) -> Result<DayRows, String> {
        let wanted: HashSet<(u64, u8)> = keys
            .iter()
            .map(|k| (k.security_id, k.exchange_segment))
            .collect();
        let mut ids: Vec<u64> = keys.iter().map(|k| k.security_id).collect();
        ids.sort_unstable();
        ids.dedup();
        let mut rows = Vec::new();
        for part in ids.chunks(IDS_PER_QUERY) {
            let (sql, cap) = candles_sql(ist_day, part);
            let stopping = || super::CHAIN_STOP.load(Ordering::Acquire);
            let body = body_with_retries(|| get_body(&self.exec_url, &sql), stopping)
                .await
                .map_err(|e| format!("database: {e}"))?;
            rows.extend(parse_candles(&body, cap, &wanted).map_err(|e| format!("database: {e}"))?);
        }
        if !rows.is_empty() {
            return Ok(DayRows {
                rows,
                source: "database",
            });
        }
        let date = date_of(ist_day).ok_or_else(|| "not a date".to_owned())?;
        if self.s3.is_none() {
            self.s3 = S3Cold::load(&self.archive_bucket).await;
        }
        let Some(s3) = &self.s3 else {
            return Err("no candle on this box, and no archive bucket is set".to_owned());
        };
        let rows = fetch_history_day(s3, date, &wanted, Path::new(STAGING_DIR))
            .await
            .map_err(|e| format!("archive: {e:#}"))?;
        Ok(DayRows {
            rows,
            source: "archive",
        })
    }
}

impl HistorySource for StoredCandles {
    fn read_day(
        &mut self,
        ist_day: i64,
        keys: &[InstrumentKey],
        budget: Duration,
    ) -> Result<DayRows, String> {
        let handle = self.handle.clone();
        // This is the chain's own thread, not a runtime worker.
        handle.block_on(async {
            tokio::time::timeout(budget, self.read(ist_day, keys))
                .await
                .unwrap_or_else(|_| Err("not read by 09:00".to_owned()))
        })
    }
}

/// Writes `report` to a new file `warmup-<day>-<HHMMSS>.json` in `dir`
/// (temporary file, sync, rename). Returns its path. O(instruments), cold.
///
/// # Errors
/// The folder or the file could not be written.
pub fn write_report(dir: &Path, report: &WarmReport, now_ist_ns: i64) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let sod = now_ist_ns
        .div_euclid(NANOS_PER_SEC)
        .rem_euclid(SECS_PER_DAY);
    let name = format!(
        "warmup-{}-{:02}{:02}{:02}.json",
        report.trading_day,
        sod / 3_600,
        sod / 60 % 60,
        sod % 60
    );
    let path = dir.join(&name);
    let tmp = dir.join(format!("{name}.tmp"));
    let body = serde_json::to_vec_pretty(report).map_err(std::io::Error::other)?;
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&body)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// The morning load, ready to run on the chain's thread.
pub struct WarmJob {
    source: StoredCandles,
    held: HeldDays,
}

impl WarmJob {
    /// `None` unless `[live_fill] require_warm_history` is on. Off a tokio
    /// runtime it is `None` too: the light then stays red, so no entry is
    /// taken.
    #[must_use]
    // TEST-EXEMPT: copies config fields behind one switch; the switch's shipped value is pinned by `test_both_switches_ship_off`.
    pub fn from_config(config: &ApplicationConfig) -> Option<Self> {
        if !config.live_fill.require_warm_history {
            return None;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_warm_up_no_runtime",
                "strategy warm-up cannot run here; no new entry is taken"
            );
            return None;
        };
        Some(Self {
            source: StoredCandles {
                handle,
                exec_url: format!(
                    "http://{}:{}/exec",
                    config.questdb.host, config.questdb.http_port
                ),
                archive_bucket: config.partition_retention.archive_bucket.clone(),
                s3: None,
            },
            held: HeldDays::from_config(&config.partition_retention),
        })
    }

    /// Runs the load, logs its result and writes its report. Blocks the
    /// calling thread until it ends (09:00 at the latest, plus the last
    /// blocking read).
    // TEST-EXEMPT: glue over the wall clock, the database and the bucket; `warm_up`, `day_status_of`, `parse_candles`, `write_report` are tested.
    pub fn run<E: StrategyEngine>(mut self, chain: &mut LiveFillChain<E>) {
        let held = self.held;
        let status = |day: i64| {
            date_of(day).map_or(DayStatus::Unknown, |d| {
                let kind = installed_order_day(d).map(|o| o.kind);
                session_status_of(covered_calendar_session_day(d), held.is_held(d), kind)
            })
        };
        let report = chain.warm_up(&mut self.source, &status, &mut wall_ist_ns);
        if let Some(why) = &report.refused {
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_warm_up_refused",
                reason = %why,
                sessions_needed = report.sessions_needed,
                "strategy warm-up refused: the strategy takes no new entry today (paper \
                 only, exits still pass)"
            );
        } else {
            info!(
                ready = report.instruments_ready,
                total = report.instruments_total,
                sessions = report.days.len(),
                orders_discarded = report.orders_discarded,
                took_ms = report.took_ms,
                "strategy warm-up ended"
            );
        }
        match write_report(Path::new(REPORT_DIR), &report, wall_ist_ns()) {
            Ok(path) => info!(path = %path.display(), "strategy warm-up report written"),
            Err(e) => warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "live_fill_warm_up_report",
                error = %e,
                "strategy warm-up report not written"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_fill::warm_start::day_text;

    const DAY: i64 = 20_416; // 2025-11-24

    #[test]
    fn test_day_status_of_names_every_kind_of_day() {
        let info = |trading, muhurat_end_secs| {
            Some(SessionDayInfo {
                trading,
                muhurat_end_secs,
            })
        };
        assert_eq!(day_status_of(None, false), DayStatus::Unknown);
        assert_eq!(day_status_of(info(false, None), false), DayStatus::Closed);
        assert_eq!(day_status_of(info(false, None), true), DayStatus::Closed);
        assert_eq!(day_status_of(info(true, None), false), DayStatus::Regular);
        assert_eq!(day_status_of(info(true, None), true), DayStatus::Held);
        assert_eq!(
            day_status_of(info(false, Some(56_400)), false),
            DayStatus::Special
        );
        assert_eq!(
            day_status_of(info(true, Some(56_400)), false),
            DayStatus::Special
        );
        assert_eq!(
            day_status_of(info(false, Some(56_400)), true),
            DayStatus::Held
        );
    }

    /// Regression: a day marked `cut_short` was a full session here, so its
    /// missing afternoon kept every instrument red for the whole window.
    #[test]
    fn test_regression_a_cut_short_day_is_not_a_regular_session() {
        let trading = Some(SessionDayInfo {
            trading: true,
            muhurat_end_secs: None,
        });
        let status = |kind| session_status_of(trading, false, kind);
        assert_eq!(status(Some(DayKind::CutShort)), DayStatus::Special);
        for whole in [Some(DayKind::Regular), Some(DayKind::FullDay), None] {
            assert_eq!(status(whole), DayStatus::Regular);
        }
        let cut = Some(DayKind::CutShort);
        assert_eq!(session_status_of(trading, true, cut), DayStatus::Held);
        assert_eq!(session_status_of(None, false, cut), DayStatus::Unknown);
    }

    /// Regression: after about 30 s without a database the load gave up for
    /// the day. No answer is asked again until the budget ends; a refused
    /// question still ends the read after the same four tries.
    #[tokio::test(start_paused = true)]
    async fn test_regression_body_with_retries_waits_for_a_database_that_is_down() {
        let failing = |n: usize, not_answering: bool| {
            let mut asked = 0usize;
            move || {
                asked += 1;
                let answer = if asked <= n {
                    Err(QueryError {
                        text: "down".to_owned(),
                        not_answering,
                    })
                } else {
                    Ok(format!("answer {asked}"))
                };
                async move { answer }
            }
        };
        let start = tokio::time::Instant::now();
        let got = body_with_retries(failing(40, true), || false).await;
        assert_eq!(got, Ok("answer 41".to_owned()));
        let waited = start.elapsed().as_secs();
        assert_eq!(waited, 2 + 4 + 8 + 37 * 16);
        let got = body_with_retries(failing(5, false), || false).await;
        assert_eq!(got, Err("down".to_owned()));
        let got = body_with_retries(failing(4, false), || false).await;
        assert_eq!(got, Ok("answer 5".to_owned()));
        // Back after ten failures and refusing once: asked again all the same.
        let mut asked = 0usize;
        let back = || {
            asked += 1;
            let answer = match asked {
                12 => Ok("rows".to_owned()),
                n => Err(QueryError {
                    text: "no".to_owned(),
                    not_answering: n <= 10,
                }),
            };
            async move { answer }
        };
        let got = body_with_retries(back, || false).await;
        assert_eq!(got, Ok("rows".to_owned()));
        // The caller's budget ends it.
        let never = body_with_retries(failing(usize::MAX, true), || false);
        let bound = Duration::from_secs(1_800);
        assert!(tokio::time::timeout(bound, never).await.is_err());
        // So does a stop, inside one wait.
        let start = tokio::time::Instant::now();
        let stop = || start.elapsed() >= Duration::from_secs(20);
        let got = body_with_retries(failing(usize::MAX, true), stop).await;
        assert!(got.is_err_and(|e| e.contains("stopping")));
        assert!(start.elapsed() < Duration::from_secs(21));
    }

    /// Nothing listens there: no connection counts as "not answering".
    #[tokio::test]
    async fn test_get_body_reads_no_connection_as_not_answering() {
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = gone.local_addr().unwrap();
        drop(gone);
        let e = get_body(&format!("http://{addr}/exec"), "SELECT 1")
            .await
            .unwrap_err();
        assert!(e.not_answering, "{e:?}");
    }

    #[test]
    fn test_candles_sql_asks_one_session_and_one_row_over_the_cap() {
        let (sql, cap) = candles_sql(DAY, &[13, 2885]);
        assert_eq!(cap, 2 * ROWS_PER_ID);
        let day = day_text(DAY);
        assert!(
            sql.contains(&format!("ts >= '{day}T09:15:00.000000Z'")),
            "{sql}"
        );
        assert!(
            sql.contains(&format!("ts < '{day}T15:30:00.000000Z'")),
            "{sql}"
        );
        assert!(sql.contains("security_id IN (13,2885)"), "{sql}");
        assert!(sql.contains("volume, contract FROM"), "{sql}");
        assert!(sql.ends_with(&format!("LIMIT {}", cap + 1)), "{sql}");
    }

    #[test]
    fn test_parse_candles_keeps_wanted_rows_and_refuses_damage() {
        let wanted = HashSet::from([(2885, 1)]);
        let good =
            r#"["2025-11-24T09:15:00.000000Z",2885,"NSE_EQ",10.0,11.0,9.0,10.5,-7]"#.to_owned();
        let other = good.replace("NSE_EQ", "NSE_FNO");
        let body = |rows: &[&str]| format!("{{\"dataset\":[{}]}}", rows.join(","));
        let got = parse_candles(&body(&[&good, &other]), 10, &wanted).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].volume, got[0].segment), (7, 1));
        assert_eq!(got[0].contract, 0, "no name stored");
        let named = good.replace("-7]", "-7,\"NIFTY-25Nov2025-24500-CE\"]");
        let got = parse_candles(&body(&[&named]), 10, &wanted).unwrap();
        assert_eq!(got[0].contract, contract_tag("NIFTY-25Nov2025-24500-CE"));
        assert_eq!(got[0].open_ist_secs, DAY * 86_400 + 33_300);
        // Exactly the cap is whole; one more was cut.
        assert!(parse_candles(&body(&[&good, &other]), 2, &wanted).is_ok());
        assert!(parse_candles(&body(&[&good, &other]), 1, &wanted).is_err());
        assert!(parse_candles("oops", 9, &wanted).is_err());
        assert!(parse_candles("{\"error\":\"x\"}", 9, &wanted).is_err());
        assert!(parse_candles(&body(&[&good.replace("9.0", "null")]), 9, &wanted).is_err());
        assert!(parse_candles(&body(&[&good.replace("NSE_EQ", "??")]), 9, &wanted).is_err());
    }

    #[test]
    fn test_warm_light_tick_logs_once_a_day_from_0914_and_publish_light() {
        let at = |day: i64, sod: i64| (day * 86_400 + sod) * NANOS_PER_SEC;
        let mut l = WarmLight::default();
        assert!(!l.line_due(at(DAY, LIGHT_CHECK_SECS_OF_DAY - 1)));
        assert!(l.line_due(at(DAY, LIGHT_CHECK_SECS_OF_DAY)));
        assert!(!l.line_due(at(DAY, LIGHT_CHECK_SECS_OF_DAY + 60)));
        assert!(!l.line_due(at(DAY + 1, SESSION_CLOSE_SOD)));
        assert!(l.line_due(at(DAY + 2, 40_000)), "a late start still logs");
        // No light required: nothing is noted.
        let mut l = WarmLight::default();
        l.tick(None, at(DAY, 40_000));
        assert!(l.logged_day.is_none());
        l.tick(Some((1, 2)), at(DAY, 40_000));
        assert_eq!(l.logged_day, Some(DAY));
        publish_light(0, 0);
    }

    #[test]
    fn test_write_report_makes_one_readable_file() {
        let dir = std::env::temp_dir().join(format!("tv-warm-report-{}", std::process::id()));
        let report = WarmReport {
            trading_day: "2025-11-24".to_owned(),
            strategy: "toy".to_owned(),
            version: 1,
            refused: Some("why".to_owned()),
            sessions_needed: 3,
            took_ms: 1,
            orders_discarded: 0,
            instruments_total: 0,
            instruments_ready: 0,
            days: Vec::new(),
            instruments: Vec::new(),
        };
        let path = write_report(&dir, &report, (DAY * 86_400 + 31_507) * NANOS_PER_SEC).unwrap();
        assert!(path.ends_with("warmup-2025-11-24-084507.json"), "{path:?}");
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["refused"], "why");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_both_switches_ship_off() {
        let base = include_str!("../../../../config/base.toml");
        assert!(base.contains("\nrequire_warm_history = false\n"));
        assert!(base.contains("\nrefuse_dirty_indicator_state = false\n"));
        let d = tickvault_common::config::LiveFillConfig::default();
        assert!(!d.require_warm_history && !d.refuse_dirty_indicator_state);
    }
}
