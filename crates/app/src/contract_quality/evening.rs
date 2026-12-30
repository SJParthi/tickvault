//! When the day is marked, and the reading and writing around it.
//!
//! One task, off the price path. It wakes once a minute and marks at most one
//! day per wake: today once the day's candles are saved, or the last session
//! day when that was missed. A day is written only when every input was ready;
//! until then nothing is written, because a half-read day would look like
//! holes. A marked day leaves a marker file and is not marked again.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::config::{ApplicationConfig, QuestDbConfig};
use tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::candle_contract_labels::{CandleContractLabels, candle_contract_labels};
use tickvault_storage::contract_quality_persistence::{
    CONTRACT_QUALITY_DAILY_TABLE, CONTRACT_QUALITY_ROWS_PER_FLUSH, ContractQualityWriter,
    ensure_contract_quality_tables,
};
use tickvault_storage::feed_gap_audit_persistence::FEED_GAP_AUDIT_TABLE;
use tickvault_storage::ilp_overflow::{count_given_up_rows, register_given_up_rows};
use tickvault_trading::candles::tf_index::TfIndex;
use tracing::{error, info, warn};

use super::gate::QualityGate;
use super::grade::Session;
use super::live::name_keys;
use super::report::{
    CANDLE_READ_MINUTES, CandleCells, CandleDays, DayInputs, DayRows, GapCells, MAX_CANDLE_ROWS,
    MAX_GAP_ROWS, MAX_MARK_ROWS, MarkCells, build_day, candles_sql, gaps_sql, marks_for_gate,
    marks_sql, parse_rows,
};
use super::socket_log::{SOCKET_LOG_DIR, read_socket_log};
use crate::shutdown_class::{
    SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST, SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST,
    SCHEDULED_STOP_WINDOW_LEAD_SECS, SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST,
};
use crate::trade_safety::ist_day_of_ist_nanos;

/// The day's marker task.
pub const MARKER_TASK: &str = "contract-quality";

/// Seconds between two looks.
const TICK_SECS: u64 = 60;

/// Today is marked from 17 minutes after the last tick is accepted: the last
/// 1-minute bars seal about four minutes after it, and the evening's other
/// readers go first.
pub const MARK_FROM_SECS_OF_DAY: u32 = TICK_PERSIST_END_SECS_OF_DAY_IST + 1_020;

/// Longest one run may take, readiness wait included.
pub const RUN_BUDGET_SECS: u32 = 900;

/// The last session day is caught up only while the run ends by here, before
/// the sockets are dialled for the open.
const MORNING_END_SECS_OF_DAY: u32 = 8 * 3_600 + 50 * 60;

/// Longest wait for the day's candles to be saved.
const READY_WAIT_SECS: u64 = 300;

/// Seconds between two looks at whether the database has saved them.
const READY_POLL_SECS: u64 = 10;

/// The write stops this long before the budget ends.
const WRITE_MARGIN_SECS: u64 = 30;

/// Runs of one day in one process.
const MAX_ATTEMPTS: u8 = 3;

const QUERY_TIMEOUT_SECS: u64 = 60;

const NANOS_PER_SEC: i64 = 1_000_000_000;

// Quote 73 (2026-12-30): pin against the active scheduled daily stop
// (`SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST = 16:30 IST = 59_400`, lead 300 s ->
// stop window opens at `16:25 IST = 59_100`). `MARK_FROM_SECS_OF_DAY` stays
// pinned at `16:02 IST` (`57_720`), so a full `RUN_BUDGET_SECS` (900 s) run
// started at `16:02` finishes by `16:17` (`58_620 < 59_100`), leaving an
// 8-minute launch window (`[16:02:00..=16:09:59]`) strictly clear of `16:25`.
const _: () = assert!(
    MARK_FROM_SECS_OF_DAY + RUN_BUDGET_SECS
        < SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST - SCHEDULED_STOP_WINDOW_LEAD_SECS,
    "one run fits before the scheduled stop"
);

/// Whether a run started at `secs` ends clear of the session and of the
/// scheduled stop. Pure.
#[must_use]
pub fn may_start_run(secs: u32, session_day_today: bool) -> bool {
    let end = secs.saturating_add(RUN_BUDGET_SECS);
    let clear_of_stop = end < SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST
        || secs >= SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST;
    let clear_of_session =
        !session_day_today || end <= MORNING_END_SECS_OF_DAY || secs >= MARK_FROM_SECS_OF_DAY;
    clear_of_stop && clear_of_session
}

/// The session judged for `date`: custom replacing `own_session_secs` first,
/// else 09:15 to 15:30 on a trading day, the published hours on a Muhurat
/// date, `None` on any other day. Pure.
#[must_use]
pub fn session_of(calendar: &TradingCalendar, date: NaiveDate) -> Option<Session> {
    if let Some((open, close)) = calendar.own_session_secs(date) {
        return Session::new(open, close);
    }
    if calendar.is_trading_day(date) {
        let secs = |s: i64| u32::try_from(s).ok();
        return Session::new(
            secs(crate::live_fill::timing::SESSION_OPEN_SOD)?,
            secs(crate::live_fill::timing::SESSION_CLOSE_SOD)?,
        );
    }
    let (open, close) = calendar.muhurat_session_secs(date)?;
    Session::new(open, close)
}

/// Session-extended IST second of day from which `date` may be graded
/// (relative to `date`'s midnight; may exceed `86_400` on winter MCX
/// weekdays where `23:59 + 10m = 86_940` = `00:09 D+1`). Pure, O(1).
#[must_use]
pub fn mark_from_session_secs(calendar: &TradingCalendar, date: NaiveDate) -> u32 {
    if tickvault_common::market_hours::has_mcx_evening_session_on(
        date,
        calendar.is_trading_day(date),
        calendar.is_muhurat_trading_day(date),
        calendar.own_session_secs(date).is_some(),
    ) {
        return tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(date)
            .saturating_add(600);
    }
    let session_mark = session_of(calendar, date)
        .map_or(MARK_FROM_SECS_OF_DAY, |s| s.close().saturating_add(1_020));
    let muhurat_mark = calendar
        .muhurat_session_secs(date)
        .map_or(MARK_FROM_SECS_OF_DAY, |(_, end)| end.saturating_add(1_020));
    MARK_FROM_SECS_OF_DAY.max(session_mark).max(muhurat_mark)
}

/// The last session day before `date`, looking back at most two weeks. Pure.
#[must_use]
pub fn session_day_before(calendar: &TradingCalendar, date: NaiveDate) -> Option<NaiveDate> {
    std::iter::successors(date.pred_opt(), |d| d.pred_opt())
        .take(14)
        .find(|d| calendar.is_session_day(*d))
}

/// The days a look may mark, in order: today once its session is over, then
/// the last session day. None while a session of today runs or is about to: an
/// evening one can open after the regular close. Pure.
#[must_use]
pub fn days_to_look_at(calendar: &TradingCalendar, today: NaiveDate, secs: u32) -> Vec<NaiveDate> {
    let session = session_of(calendar, today);
    if session.is_some_and(|s| {
        secs.saturating_add(RUN_BUDGET_SECS) > s.open() && secs < s.close().saturating_add(1_020)
    }) {
        return Vec::new();
    }
    let over = session.is_some_and(|session| {
        // An evening session ends later than the regular one.
        secs >= MARK_FROM_SECS_OF_DAY.max(session.close().saturating_add(1_020))
    });
    over.then_some(today)
        .into_iter()
        .chain(session_day_before(calendar, today))
        .collect()
}

/// Choice B session-day-aware version of [`days_to_look_at`]: resolves the
/// logical session day using the `07:30:00 IST` rollover cutoff and waits
/// until [`mark_from_session_secs`] (`23:44` summer / `00:09 D+1` winter on
/// weekday MCX sessions, `16:02` on weekend `FullDay` sessions such as Union
/// Budget Saturday). Pure, O(1).
#[must_use]
pub fn days_to_look_at_session(
    calendar: &TradingCalendar,
    date_ist: NaiveDate,
    secs_of_day: u32,
) -> Vec<NaiveDate> {
    let session_day =
        tickvault_common::session_window::archive_session_day_0730(date_ist, secs_of_day);
    let session_secs =
        tickvault_common::session_window::session_secs_since_midnight_0730(secs_of_day);
    let session = session_of(calendar, session_day);
    let mark_from = mark_from_session_secs(calendar, session_day);
    let is_mcx_evening = tickvault_common::market_hours::has_mcx_evening_session_on(
        session_day,
        calendar.is_trading_day(session_day),
        calendar.is_muhurat_trading_day(session_day),
        calendar.own_session_secs(session_day).is_some(),
    );
    if let Some(s) = session {
        let block_open = if is_mcx_evening {
            s.open()
                .min(tickvault_common::constants::MCX_OPEN_SECS_OF_DAY_IST)
        } else {
            s.open()
        };
        if session_secs.saturating_add(RUN_BUDGET_SECS) > block_open && session_secs < mark_from {
            return Vec::new();
        }
    }
    let over = session.is_some() && session_secs >= mark_from;
    over.then_some(session_day)
        .into_iter()
        .chain(session_day_before(calendar, session_day))
        .collect()
}

fn day_start_ist_nanos(date: NaiveDate) -> i64 {
    date.signed_duration_since(NaiveDate::default())
        .num_days()
        .saturating_mul(86_400 * NANOS_PER_SEC)
}

/// How one run ended.
#[derive(Debug)]
enum RunEnd {
    /// Written; how many marks.
    Written(usize),
    /// Not ready or a read failed; nothing written.
    Later(String),
    /// The day's `rows` were built and the database did not take them all.
    Unsaved { why: String, rows: usize },
}

/// Pre-registers `tv_contract_quality_instruments` at `0.0` for every grade so
/// Prometheus scrapes see every label from boot before the first evening mark.
pub(super) fn register_grade_gauges() {
    for grade in ["ok", "usable", "bad", "unknown"] {
        metrics::gauge!("tv_contract_quality_instruments", "grade" => grade).set(0.0);
    }
}

/// Puts the day's lost-rows series and per-grade instrument gauges on the wire
/// at zero, once at boot.
pub(super) fn register_unsaved_rows() {
    register_given_up_rows(CONTRACT_QUALITY_DAILY_TABLE);
    register_grade_gauges();
}

async fn read_answer(
    client: &reqwest::Client,
    exec_url: &str,
    sql: &str,
) -> Result<String, String> {
    let resp = client
        .get(exec_url)
        .query(&[("query", sql)])
        .send()
        .await
        .map_err(|e| format!("request: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("status {status}"));
    }
    resp.text().await.map_err(|e| format!("body: {e}"))
}

/// Waits until no down-time the database refused earlier is left in `dir`. A
/// file goes only once its rows are confirmed in the table.
async fn wait_saved_downtimes_landed(
    dir: std::path::PathBuf,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    loop {
        let look = dir.clone();
        let waiting = tokio::task::spawn_blocking(move || {
            !tickvault_storage::tick_spill_replay::list_spill_files(&look).is_empty()
        })
        .await
        .map_err(|e| format!("down-time spill listing: {e}"))?;
        if !waiting {
            return Ok(());
        }
        let next = tokio::time::Instant::now() + Duration::from_secs(READY_POLL_SECS);
        if next >= deadline {
            return Err("a down-time is still waiting on disk".to_owned());
        }
        tokio::time::sleep_until(next).await;
    }
}

/// Whether the day's candles and down-times are all in the database.
async fn wait_ready(
    client: &reqwest::Client,
    exec_url: &str,
    date: NaiveDate,
    today: bool,
    wait_for_mcx_seal: bool,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(READY_WAIT_SECS);
    if today {
        let readiness =
            if wait_for_mcx_seal && tickvault_common::market_hours::mcx_subscription_enabled() {
                crate::dhan_live_crossverify_boot::live_side_readiness_with_clock_for_pass(
                    exec_url,
                    date,
                    day_start_ist_nanos(date),
                    deadline,
                    &|| chrono::Utc::now().timestamp(),
                    true,
                )
                .await
            } else {
                crate::dhan_live_crossverify_boot::live_side_readiness(
                    exec_url,
                    date,
                    day_start_ist_nanos(date),
                    deadline,
                )
                .await
            };
        if let Some(reason) = crate::expiry_scope_check::readiness_reason(readiness) {
            return Err(reason.to_owned());
        }
    } else {
        let staged = tokio::task::spawn_blocking(move || {
            tickvault_storage::seal_spill::staged_production_spill_records_for_day(date)
        })
        .await
        .map_err(|e| format!("spill listing: {e}"))?
        .map_err(|e| format!("spill listing: {e}"))?;
        if staged.staged > 0 || staged.parked > 0 {
            return Err("candles are still waiting on disk".to_owned());
        }
    }
    // Before the snapshot below, so it covers the rows of a file that went.
    let saved = tickvault_storage::audit_spill::AuditSpillTable::FeedGapAudit.default_dir();
    wait_saved_downtimes_landed(saved, deadline).await?;
    // What was written by the first look must be readable, not what is written
    // after it.
    let tables = [TfIndex::M1.table_name(), FEED_GAP_AUDIT_TABLE];
    let mut written_by_now: Option<Vec<(String, i64)>> = None;
    loop {
        let rows = tickvault_storage::wal_suspension_watcher::fetch_wal_tables(client, exec_url)
            .await
            .map_err(|e| format!("table state: {e}"))?;
        let snapshot = written_by_now.get_or_insert_with(|| {
            crate::tf_consistency_readiness::snapshot_sequencer_txns(&tables, &rows)
        });
        if snapshot.len() < tables.len() {
            return Err("a table to read is missing".to_owned());
        }
        if crate::tf_consistency_readiness::tables_applied(snapshot, &rows) {
            return Ok(());
        }
        let next = tokio::time::Instant::now() + Duration::from_secs(READY_POLL_SECS);
        if next >= deadline {
            return Err("the database is still saving".to_owned());
        }
        tokio::time::sleep_until(next).await;
    }
}

/// Reads one day's candles, a few minutes at a time so no answer is larger
/// than a few megabytes.
async fn read_candles(
    client: &reqwest::Client,
    exec_url: &str,
    day_start: i64,
    session: Session,
) -> Result<CandleDays, String> {
    let mut candles = CandleDays::default();
    for from in (0..session.minutes()).step_by(CANDLE_READ_MINUTES) {
        let to = from
            .saturating_add(CANDLE_READ_MINUTES)
            .min(session.minutes());
        let sql = candles_sql(day_start, session, from, to);
        let body = read_answer(client, exec_url, &sql)
            .await
            .map_err(|e| format!("candles: {e}"))?;
        candles = tokio::task::spawn_blocking(move || {
            let rows: Vec<CandleCells> = parse_rows(&body, MAX_CANDLE_ROWS)?;
            candles.add(day_start, session, &rows);
            Ok::<_, String>(candles)
        })
        .await
        .map_err(|e| format!("candles: {e}"))?
        .map_err(|e| format!("candles: {e}"))?;
    }
    Ok(candles)
}

/// Writes a day's rows, holes first: the marks are what a reader looks for, so
/// they appear once everything else is there.
fn write_day(
    writer: &mut ContractQualityWriter,
    rows: &DayRows,
    deadline: std::time::Instant,
) -> anyhow::Result<()> {
    for hole in &rows.holes {
        writer.append_hole(hole)?;
        flush_from(writer, CONTRACT_QUALITY_ROWS_PER_FLUSH, deadline)?;
    }
    for mark in &rows.marks {
        writer.append_quality(mark)?;
        flush_from(writer, CONTRACT_QUALITY_ROWS_PER_FLUSH, deadline)?;
    }
    flush_from(writer, 1, deadline)
}

/// Sends what is waiting once it is at least `rows`, while there is time.
fn flush_from(
    writer: &mut ContractQualityWriter,
    rows: usize,
    deadline: std::time::Instant,
) -> anyhow::Result<()> {
    if writer.pending() < rows {
        return Ok(());
    }
    anyhow::ensure!(
        std::time::Instant::now() < deadline,
        "the write ran out of time"
    );
    writer.flush()
}

/// Marks one day (test wrapper; production calls [`run_day_with_mcx_wait`]).
#[cfg(test)]
async fn run_day(
    questdb: &QuestDbConfig,
    date: NaiveDate,
    session: Session,
    today: bool,
) -> RunEnd {
    run_day_with_mcx_wait(questdb, date, session, today, false).await
}

/// Marks one day, waiting for Choice B MCX close seal when `wait_for_mcx_seal`
/// is set.
async fn run_day_with_mcx_wait(
    questdb: &QuestDbConfig,
    date: NaiveDate,
    session: Session,
    today: bool,
    wait_for_mcx_seal: bool,
) -> RunEnd {
    let started = std::time::Instant::now();
    let deadline =
        started + Duration::from_secs(u64::from(RUN_BUDGET_SECS).saturating_sub(WRITE_MARGIN_SECS));
    let read = tokio::time::timeout(
        Duration::from_secs(u64::from(RUN_BUDGET_SECS).saturating_sub(2 * WRITE_MARGIN_SECS)),
        read_and_build(questdb, date, session, today, wait_for_mcx_seal),
    );
    let rows = match read.await {
        Ok(Ok(rows)) => rows,
        Ok(Err(why)) => return RunEnd::Later(why),
        Err(_) => return RunEnd::Later("the reads ran out of time".to_owned()),
    };
    if rows.marks.is_empty() {
        return RunEnd::Later("no instrument was subscribed and no candle is stored".to_owned());
    }
    let built = rows.marks.len().saturating_add(rows.holes.len());
    let unsaved = |why: String| RunEnd::Unsaved { why, rows: built };
    if !ensure_contract_quality_tables(questdb).await {
        return unsaved("the tables are not ready".to_owned());
    }
    let questdb = questdb.clone();
    let written = tokio::task::spawn_blocking(move || {
        let mut writer = ContractQualityWriter::new(&questdb);
        write_day(&mut writer, &rows, deadline).map(|()| rows)
    })
    .await;
    match written {
        Ok(Ok(rows)) => {
            report(date, &rows);
            RunEnd::Written(rows.marks.len())
        }
        Ok(Err(err)) => unsaved(format!("write: {err:#}")),
        Err(err) => unsaved(format!("write: {err}")),
    }
}

/// The names the instruments had on the judged day. The names in memory are
/// today's, and the vendor gives an expired contract's id to a new one, so a
/// day caught up later must read its own files: with today's names its mark
/// would be stored under, and trusted for, a contract it never was. A name
/// those files do not give stays blank. Cold, O(names) for a past day.
fn names_on_day(
    date: NaiveDate,
    today: bool,
    in_memory: impl FnOnce() -> Arc<CandleContractLabels>,
    from_files: impl FnOnce(&str) -> CandleContractLabels,
) -> Arc<CandleContractLabels> {
    if today {
        in_memory()
    } else {
        Arc::new(from_files(&date.to_string()))
    }
}

async fn read_and_build(
    questdb: &QuestDbConfig,
    date: NaiveDate,
    session: Session,
    today: bool,
    wait_for_mcx_seal: bool,
) -> Result<DayRows, String> {
    let client = tickvault_storage::http_client::build_probe_client(QUERY_TIMEOUT_SECS)
        .map_err(|e| format!("client: {e}"))?;
    let exec_url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    wait_ready(&client, &exec_url, date, today, wait_for_mcx_seal).await?;
    let day_start = day_start_ist_nanos(date);
    let gaps_body = read_answer(&client, &exec_url, &gaps_sql(day_start))
        .await
        .map_err(|e| format!("down-times: {e}"))?;
    let gaps: Vec<GapCells> =
        tokio::task::spawn_blocking(move || parse_rows(&gaps_body, MAX_GAP_ROWS))
            .await
            .map_err(|e| format!("down-times: {e}"))?
            .map_err(|e| format!("down-times: {e}"))?;
    let candles = read_candles(&client, &exec_url, day_start, session).await?;
    let built = tokio::task::spawn_blocking(move || {
        let sockets = read_socket_log(Path::new(SOCKET_LOG_DIR), date)
            .map_err(|e| format!("socket record: {e}"))?;
        let day = ist_day_of_ist_nanos(day_start);
        let quiet: HashMap<_, _> = super::quiet::live_quiet_book()
            .map(|book| book.read_day(day))
            .unwrap_or_default()
            .into_iter()
            .map(|q| (q.key, q.longest_secs))
            .collect();
        let labels = names_on_day(
            date,
            today,
            || arc_swap::Guard::into_inner(candle_contract_labels()),
            |day| crate::dhan_contract_universe::contract_names_for_day(day).labels,
        );
        Ok::<_, String>(build_day(DayInputs {
            day_start_ist_nanos: day_start,
            session,
            candles: &candles,
            gaps: &gaps,
            sockets: sockets.as_ref(),
            quiet: &quiet,
            labels: &labels,
            graded_at_ist_nanos: crate::live_fill::wall_ist_ns(),
        }))
    });
    built.await.map_err(|e| format!("judging: {e}"))?
}

/// The evening's line, and one more when the strategy's own instruments are
/// among the bad ones.
fn report(date: NaiveDate, rows: &DayRows) {
    let [ok, usable, bad, unknown] = rows.counts;
    for (grade, count) in [
        ("ok", ok),
        ("usable", usable),
        ("bad", bad),
        ("unknown", unknown),
    ] {
        metrics::gauge!("tv_contract_quality_instruments", "grade" => grade).set(count as f64);
    }
    info!(
        %date,
        instruments = rows.marks.len(),
        ok,
        usable,
        bad,
        unknown,
        holes = rows.holes.len(),
        holes_left_out = rows.holes_left_out,
        "contract quality: the day is marked"
    );
    if rows.holes_left_out > 0 {
        warn!(
            %date,
            holes_left_out = rows.holes_left_out,
            "contract quality: more blind stretches than one day may list; every mark still \
             counts all of its own"
        );
    }
    let Some(needed) = super::needs::needed_now() else {
        return;
    };
    let hurt: Vec<_> = needed
        .keys
        .iter()
        .copied()
        .filter(|k| rows.bad.binary_search(k).is_ok())
        .collect();
    if !hurt.is_empty() {
        warn!(
            %date,
            strategy = %needed.strategy,
            bad = hurt.len(),
            names = %name_keys(&hurt),
            "contract quality: instruments the strategy needs lost data that day"
        );
    }
}

/// Loads the last session's marks for today's entries. Returns whether the
/// gate has them.
async fn load_marks(
    questdb: &QuestDbConfig,
    gate: &QualityGate,
    today: NaiveDate,
    marked: NaiveDate,
    written_here: usize,
) -> Result<bool, String> {
    let client = tickvault_storage::http_client::build_probe_client(QUERY_TIMEOUT_SECS)
        .map_err(|e| format!("client: {e}"))?;
    let exec_url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let sql = marks_sql(day_start_ist_nanos(marked));
    let body = read_answer(&client, &exec_url, &sql).await?;
    let today_day = ist_day_of_ist_nanos(day_start_ist_nanos(today));
    let marks = tokio::task::spawn_blocking(move || {
        let rows: Vec<MarkCells> = parse_rows(&body, MAX_MARK_ROWS)?;
        // Rows this process wrote are not all readable at once; a part of them
        // would leave the rest unknown all day.
        if rows.is_empty() || rows.len() < written_here {
            return Ok::<_, String>(None);
        }
        Ok(Some(marks_for_gate(today_day, &rows)))
    })
    .await
    .map_err(|e| format!("marks: {e}"))??;
    let Some(marks) = marks else {
        return Ok(false);
    };
    gate.publish_marks(Arc::new(marks));
    Ok(true)
}

/// Whether the gate must read the last session's marks: it has none for today,
/// or this process wrote that session's marks after they were read
/// (`written_at_read` rows then, `written_here` now). A run cut short in an
/// earlier process leaves only part of them in the table, and the gate would
/// call the rest unknown all day. Pure.
const fn marks_to_read(has_marks: bool, written_at_read: usize, written_here: usize) -> bool {
    !has_marks || written_at_read != written_here
}

/// Runs for the life of the process.
pub(super) async fn run_evening(
    config: Arc<ApplicationConfig>,
    calendar: Arc<TradingCalendar>,
    gate: &'static QualityGate,
) {
    let mut attempts: HashMap<NaiveDate, u8> = HashMap::new();
    let mut written: HashMap<NaiveDate, usize> = HashMap::new();
    let mut said_no_marks: Option<NaiveDate> = None;
    let mut written_at_read = 0;
    loop {
        let now = crate::live_fill::wall_ist_ns();
        let secs = super::secs_of_day(now);
        let day = ist_day_of_ist_nanos(now);
        if let Some(today) = tickvault_storage::ltt_correction::ist_day_date(day) {
            if config.contract_quality.report_enabled
                && may_start_run(secs, calendar.is_session_day(today))
            {
                let session_day =
                    tickvault_common::session_window::archive_session_day_0730(today, secs);
                let candidates: Vec<NaiveDate> = days_to_look_at_session(&calendar, today, secs)
                    .into_iter()
                    .filter(|d| attempts.get(d).copied().unwrap_or(0) < MAX_ATTEMPTS)
                    .collect();
                let next_day = if candidates.is_empty() {
                    None
                } else {
                    tokio::task::spawn_blocking(move || {
                        candidates.into_iter().find(|d| {
                            !crate::daily_task_marker::daily_marker_exists(MARKER_TASK, *d)
                        })
                    })
                    .await
                    .ok()
                    .flatten()
                };
                let due = next_day.and_then(|d| session_of(&calendar, d).map(|s| (d, s)));
                if let Some((date, session)) = due {
                    let tried = attempts.entry(date).or_default();
                    *tried += 1;
                    let last = *tried >= MAX_ATTEMPTS;
                    let wait_for_mcx_seal =
                        tickvault_common::market_hours::has_mcx_evening_session_on(
                            date,
                            calendar.is_trading_day(date),
                            calendar.is_muhurat_trading_day(date),
                            calendar.own_session_secs(date).is_some(),
                        );
                    let end = run_day_with_mcx_wait(
                        &config.questdb,
                        date,
                        session,
                        date == session_day,
                        wait_for_mcx_seal,
                    )
                    .await;
                    finish_run(date, &end, last, &mut attempts);
                    if let RunEnd::Written(count) = end {
                        written.insert(date, count);
                    }
                }
            }
            let has_marks = gate.has_marks_for(day);
            let last = session_day_before(&calendar, today);
            let here = last.and_then(|d| written.get(&d).copied()).unwrap_or(0);
            if config.contract_quality.gate_enabled
                && marks_to_read(has_marks, written_at_read, here)
                && let Some(marked) = last
            {
                let loaded = load_marks(&config.questdb, gate, today, marked, here).await;
                if matches!(loaded, Ok(true)) {
                    written_at_read = here;
                    info!(%marked, "contract quality: the entry gate has the last session's marks");
                } else if !has_marks && said_no_marks != Some(today) {
                    said_no_marks = Some(today);
                    warn!(
                        %marked,
                        ?loaded,
                        blocks_unknown = config.contract_quality.gate_blocks_unknown,
                        "contract quality: the entry gate has no marks for the last session yet; \
                         until it does every instrument reads as unknown. Tried every minute"
                    );
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(TICK_SECS)).await;
    }
}

/// Leaves the day's marker, or says why the day is not marked.
fn finish_run(date: NaiveDate, end: &RunEnd, last: bool, attempts: &mut HashMap<NaiveDate, u8>) {
    match end {
        RunEnd::Written(_) => {
            // Without the marker a restart marks the day again, onto the same
            // rows; this process does not.
            attempts.insert(date, MAX_ATTEMPTS);
            if let Err(err) = tickvault_storage::off_worker::off_worker(|| {
                crate::daily_task_marker::try_write_daily_marker(MARKER_TASK, date)
            }) {
                warn!(%date, ?err, "contract quality: the day is marked but its marker is not saved");
            }
        }
        RunEnd::Later(why) | RunEnd::Unsaved { why, .. } if last => {
            // Rows never built (a read was not ready) are not lost rows: 0.
            let rows = match end {
                RunEnd::Unsaved { rows, .. } => *rows,
                _ => 0,
            };
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                stage = "contract_quality_day",
                %date,
                why,
                rows,
                "contract quality: the day could not be marked, so every instrument reads as \
                 unknown for it. The next start tries again while it is the last session day"
            );
            count_given_up_rows(CONTRACT_QUALITY_DAILY_TABLE, rows);
        }
        RunEnd::Later(why) | RunEnd::Unsaved { why, .. } => {
            warn!(%date, why, "contract quality: the day is not marked yet; it is tried again");
        }
    }
}

#[cfg(test)]
#[path = "evening_tests.rs"]
mod tests;
