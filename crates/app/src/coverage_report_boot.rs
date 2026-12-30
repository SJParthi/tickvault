//! The daily coverage report's task: once each trading day after the close it
//! reads what [`crate::coverage_report`] needs, writes the page and the
//! table, and logs one line.
//!
//! | Step | Bound |
//! |---|---|
//! | wait until [`REPORT_SECS_OF_DAY_IST`] | a process started later runs at once, unless that day already has a whole report; one that cannot read the candles keeps the report already there |
//! | wait for the day's candles to be sealed, saved and readable | [`READINESS_WAIT_SECS`], the same three barriers the expiry check waits for |
//! | three QuestDB reads | [`READ_ATTEMPTS`] tries each, [`QUERY_TIMEOUT_SECS`] a try, at most [`MAX_KEYS`] rows |
//! | compare | O(contract file + instruments), on a blocking thread |
//! | write the page, then the rows | [`WRITE_ATTEMPTS`] tries, [`WRITE_SPACING_SECS`] apart |
//!
//! The whole run is cut at [`RUN_MAX_SECS`], before the scheduled stop window.
//! It runs on its own task, never on the frame drain, and sends nothing to any
//! broker.
//!
//! Output: `data/coverage-reports/coverage-<date>.txt` (and
//! `coverage-latest.txt`, which the API serves at `/api/debug/coverage`) and
//! one run of rows in `instrument_coverage_daily`.
//!
//! A Muhurat date has no report: its session hours are not the ones judged
//! here, and an evening session has not begun when this runs.
//!
//! Delivery is the page, the table, the log and the local `/metrics` only.
//! There is no Telegram page, alarm, metric filter or EMF name.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;
use tracing::{error, info, warn};

use tickvault_common::config::{ApplicationConfig, DhanUniverseConfig, QuestDbConfig};
use tickvault_common::constants::{
    IST_UTC_OFFSET_NANOS, MARKET_OPEN_IST_NANOS, TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::feed_aux_persistence::FEED_AUX_PACKETS_TABLE;
use tickvault_storage::ilp_overflow::{count_given_up_rows, register_given_up_rows};
use tickvault_storage::instrument_coverage_persistence::{
    COVERAGE_REPORT_LATEST_PATH, INSTRUMENT_COVERAGE_TABLE, InstrumentCoverageRow,
    ensure_instrument_coverage_table, write_instrument_coverage_rows,
};
use tickvault_storage::raw_only::{RawOnlyTable, kept_since};
use tickvault_storage::tick_quotes_persistence::TICK_QUOTES_TABLE;
use tickvault_trading::candles::tf_index::TfIndex;

use crate::contract_coverage::{CoverageKey, dated_path, sweep_dated, write_atomic};
use crate::coverage_report::{
    CoverageInputs, CoverageReport, CoverageVerdict, SpotName, build_coverage_with_policy,
    render_page, table_rows,
};
use crate::expiry_scope_check::{readiness_reason, ymd_of};

const NANOS_PER_SEC: i64 = 1_000_000_000;
const NANOS_PER_DAY: i64 = 86_400 * NANOS_PER_SEC;

/// IST second of the day the preliminary NSE/BSE coverage report starts:
/// eleven minutes after NSE capture ends, a minute behind the expiry check,
/// so the two do not read at once.
pub const REPORT_SECS_OF_DAY_IST: u32 = TICK_PERSIST_END_SECS_OF_DAY_IST + 660;

/// Delay after MCX Choice B persist end (`23:34` summer / `23:59` winter IST)
/// before running the authoritative post-MCX coverage report (`23:39` summer /
/// `00:04 D+1` winter session-secs; Wave 47, RT3-H5).
const POST_MCX_REPORT_DELAY_SECS: u32 = 300;

/// Longest one run may take.
pub const RUN_MAX_SECS: u64 = 1_500;

const _: () = assert!(
    REPORT_SECS_OF_DAY_IST as u64 + RUN_MAX_SECS
        < (tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST
            - crate::shutdown_class::SCHEDULED_STOP_WINDOW_LEAD_SECS) as u64,
    "the report must end before the scheduled stop window opens"
);

const _: () = assert!(
    (tickvault_common::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        + tickvault_common::constants::MCX_ARRIVAL_GRACE_SECS
        + POST_MCX_REPORT_DELAY_SECS) as u64
        + RUN_MAX_SECS
        < (tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST
            - crate::shutdown_class::SCHEDULED_STOP_WINDOW_LEAD_SECS) as u64,
    "the winter post-MCX report must end before the Choice B stop window opens"
);

/// Longest wait for the day's candles to be final and saved.
pub const READINESS_WAIT_SECS: u64 = 300;

/// Timeout of one read.
const QUERY_TIMEOUT_SECS: u64 = 60;

/// Tries of one read.
const READ_ATTEMPTS: u32 = 2;

/// Seconds between two tries of a read.
const READ_SPACING_SECS: u64 = 30;

/// Most instruments one read takes. The feed carries at most 25,000, so more
/// is not a normal day and is treated as unreadable.
const MAX_KEYS: usize = 100_000;

/// The packet read counts only when its first row is before this IST hour:
/// under disk pressure the oldest hours leave the box first, and without them
/// "nothing stored" would prove nothing.
const PACKETS_REACH_BACK_HOUR: u32 = 10;

/// A `tick_quotes` read counts only when its last row is in this IST hour or
/// later: the table takes rows until the close, so an earlier last row means
/// QuestDB has not applied the day yet and "nothing stored" proves nothing.
const QUOTES_REACH_CLOSE_HOUR: u32 = 15;

/// Minimum `tick_quotes` max IST hour for Pass-2 post-MCX coverage audits on
/// regular trading days (`23:xx IST`, matching MCX's `23:30`/`23:55` close),
/// so `15:xx`-stalled quotes cannot falsely pass Pass 2.
pub const MCX_QUOTES_REACH_CLOSE_HOUR: u32 = 23;

/// Minimum `tick_quotes` max IST hour required to consider stored quotes whole
/// for Pass 1 (`15`) vs Pass 2 post-MCX (`23`). Pure, O(1).
#[must_use]
pub const fn quotes_reach_close_hour_for_pass(is_post_mcx: bool) -> u32 {
    if is_post_mcx {
        MCX_QUOTES_REACH_CLOSE_HOUR
    } else {
        QUOTES_REACH_CLOSE_HOUR
    }
}

/// Where a packet that opened no candle is stored, and whether that table
/// must also reach the close to count as whole.
///
/// Both are needed. A contract whose last trade was on an earlier day lands in
/// `feed_aux_packets`; one that has never traded at all (no price, no trade
/// time) lands in `tick_quotes`, and reading only the first would call every
/// such strike silent. `feed_aux_packets` skips exact repeats, so a normal day
/// can have no late row there and it is not asked for one.
const PACKET_TABLES: [(&str, bool); 2] =
    [(FEED_AUX_PACKETS_TABLE, false), (TICK_QUOTES_TABLE, true)];

/// `segment_code_to_str`'s label for a byte that is no segment.
const UNDECODED_SEGMENT: &str = "UNKNOWN";

/// Tries of the table write.
const WRITE_ATTEMPTS: u32 = 3;

/// Seconds between two tries of the table write.
const WRITE_SPACING_SECS: u64 = 60;

/// Days a page is kept on the box. The table is the long record.
const PAGE_KEEP_DAYS: i64 = 30;

const PAGE_PREFIX: &str = "coverage-";
const PAGE_SUFFIX: &str = ".txt";

/// Day marker: an authoritative post-MCX report that had every read has been
/// written (never written by the preliminary `15:56` pass so `15:56..23:55`
/// MCX outages are never masked by an early `Clean` marker; Wave 47, RT3-H5).
const MARKER_TASK: &str = "coverage-report";

/// Day marker: a post-MCX report of the day, whole or not, has been saved.
const POST_MCX_MARKER_TASK: &str = "coverage-report-post-mcx";

/// Day marker: a report of the day, whole or not, is on the page and in the
/// table. The evening WAL restart waits for it
/// (`evening_drain::coverage_settled`).
pub(crate) const SAVED_MARKER_TASK: &str = "coverage-rows";

/// Counter: reports by verdict.
pub const RUNS_COUNTER: &str = "tv_coverage_report_runs_total";

/// Gauge: instruments wanted and not recorded in the latest report, by `kind`.
/// Absent until a report ran and `-1` when that side could not be counted, so
/// it never reads "nothing missed" for something nobody looked at.
pub const MISSED_GAUGE: &str = "tv_coverage_report_missed_instruments";

/// Today's instruments that have a 1-minute candle. Pure.
fn candles_sql(day: NaiveDate) -> String {
    format!(
        "select distinct security_id, segment from {} where ts in '{day}' and feed = '{}' limit {}",
        TfIndex::M1.table_name(),
        Feed::Dhan.as_str(),
        MAX_KEYS + 1
    )
}

/// Today's instruments with a stored packet in `table`, with the first and the
/// last one's time. A market-status or disconnect packet is not proof that an
/// instrument was delivered, nor is the previous close an index gets as the
/// answer to its subscribe; only `feed_aux_packets` holds those. Pure.
fn packets_sql(table: &str, day: NaiveDate) -> String {
    let only_instruments = if table == FEED_AUX_PACKETS_TABLE {
        " and kind != 'market_status' and kind != 'disconnect' and kind != 'prev_close'"
    } else {
        ""
    };
    format!(
        "select security_id, segment, min(ts), max(ts) from {table} \
         where ts in '{day}' and feed = '{}'{only_instruments} \
         group by security_id, segment limit {}",
        Feed::Dhan.as_str(),
        MAX_KEYS + 1
    )
}

/// One answer: the instruments, the earliest hour in the third column and the
/// latest in the fourth, when there are any.
#[derive(Debug, PartialEq, Eq)]
struct Keys {
    keys: HashSet<CoverageKey>,
    first_hour: Option<u32>,
    last_hour: Option<u32>,
}

/// The IST hour of a stored timestamp (`2026-12-24T09:00:01.000000Z`; the
/// stored clock is IST). Pure.
fn hour_of(cell: Option<&serde_json::Value>) -> Option<u32> {
    cell?.as_str()?.get(11..13)?.parse::<u32>().ok()
}

/// Reads `(security_id, segment[, first, last])` rows. Pure, O(rows).
///
/// A row under our own `UNKNOWN` segment label (a packet whose segment byte
/// did not decode) can be no wanted instrument and is passed over.
///
/// # Errors
/// The body is not a QuestDB answer, holds more than [`MAX_KEYS`] rows, or a
/// row names no known instrument. A row that cannot be read fails the whole
/// answer: dropping it would report that instrument as missing.
fn parse_keys(body: &str) -> Result<Keys, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| "answer is not JSON".to_owned())?;
    let rows = value
        .get("dataset")
        .and_then(|d| d.as_array())
        .ok_or_else(|| "answer has no rows field".to_owned())?;
    if rows.len() > MAX_KEYS {
        return Err(format!("more than {MAX_KEYS} instruments"));
    }
    let mut out = Keys {
        keys: HashSet::with_capacity(rows.len()),
        first_hour: None,
        last_hour: None,
    };
    for row in rows {
        if row.get(1).and_then(serde_json::Value::as_str) == Some(UNDECODED_SEGMENT) {
            continue;
        }
        let id = row.get(0).and_then(serde_json::Value::as_u64);
        let segment = row
            .get(1)
            .and_then(|s| s.as_str())
            .and_then(tickvault_common::segment::segment_str_to_code);
        let (Some(id), Some(segment)) = (id, segment) else {
            return Err("a row names no known instrument".to_owned());
        };
        out.keys.insert((id, segment));
        if let Some(hour) = hour_of(row.get(2)) {
            out.first_hour = Some(out.first_hour.map_or(hour, |held| held.min(hour)));
        }
        // `None` sorts below every hour, so this keeps the latest one.
        out.last_hour = out.last_hour.max(hour_of(row.get(3)));
    }
    Ok(out)
}

/// One packet read as evidence, or why it is not whole. An empty answer is not
/// whole either: every normal day has thousands of rows. Pure.
fn whole_packets(keys: Keys, reach_close: bool) -> Result<HashSet<CoverageKey>, String> {
    whole_packets_with_close_hour(keys, reach_close, QUOTES_REACH_CLOSE_HOUR)
}

/// Like [`whole_packets`] with an explicit minimum close hour (`15` for Pass-1
/// NSE, `23` for Pass-2 post-MCX so `15:xx`-stalled quotes cannot falsely pass
/// Pass 2). Pure.
fn whole_packets_with_close_hour(
    keys: Keys,
    reach_close: bool,
    min_close_hour: u32,
) -> Result<HashSet<CoverageKey>, String> {
    match (keys.first_hour, keys.last_hour) {
        (None, _) => Err("no stored packets".to_owned()),
        (Some(first), _) if first >= PACKETS_REACH_BACK_HOUR => {
            Err(format!("stored packets only go back to {first}:00"))
        }
        (Some(_), last) if reach_close && last.is_none_or(|h| h < min_close_hour) => {
            Err("stored packets do not reach the close yet".to_owned())
        }
        (Some(_), _) => Ok(keys.keys),
    }
}

/// Whether the database leaves out rows of `table` that day, kept in the raw
/// recording only (owner Quote 68 step 5). The few rows still stored could
/// reach from morning to close and read as a whole day. A record that cannot
/// be read counts as yes. One small file read, cold.
fn rows_left_out(table: &str, day: NaiveDate) -> bool {
    RawOnlyTable::from_name(table).is_some_and(|t| {
        let kept = tickvault_storage::off_worker::off_worker(|| kept_since(t, day));
        !matches!(kept, Ok(None))
    })
}

/// Every instrument with a stored packet today, from both [`PACKET_TABLES`].
/// `None` unless both reads were whole: one of them alone would call the
/// other's instruments silent.
async fn read_packets(
    questdb: &QuestDbConfig,
    day: NaiveDate,
    is_post_mcx: bool,
) -> Option<HashSet<CoverageKey>> {
    let mut all = HashSet::new();
    for (table, reach_close) in PACKET_TABLES {
        if rows_left_out(table, day) {
            warn!(
                source = "coverage_report_packets",
                %day,
                table,
                "coverage report: this table's rows are in the raw recording only, so silence \
                 is not judged"
            );
            return None;
        }
        let found = read_keys(questdb, table, &packets_sql(table, day)).await?;
        let checked = if is_post_mcx {
            whole_packets_with_close_hour(
                found,
                reach_close,
                quotes_reach_close_hour_for_pass(true),
            )
        } else {
            whole_packets(found, reach_close)
        };
        match checked {
            Ok(keys) => all.extend(keys),
            Err(why) => {
                warn!(
                    source = "coverage_report_packets",
                    %day,
                    table,
                    is_post_mcx,
                    why,
                    "coverage report: today's stored packets are not whole, so silence is not judged"
                );
                return None;
            }
        }
    }
    Some(all)
}

/// Hard cap on a single QuestDB `/exec` HTTP response body for coverage reads (32 MiB).
pub const COVERAGE_QUERY_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Hard cap on a local spot-universe mapping artifact read by `read_spot_list` (32 MiB).
pub const SPOT_LIST_MAX_BYTES: usize = 32 * 1024 * 1024;

async fn read_response_body_capped(
    mut answer: reqwest::Response,
    max_bytes: usize,
) -> Result<String, String> {
    if answer
        .content_length()
        .is_some_and(|n| n > max_bytes as u64)
    {
        return Err(format!("body exceeds {max_bytes}-byte cap"));
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = answer.chunk().await.map_err(|e| format!("body: {e}"))? {
        if !crate::rest_candle_fold::accumulate_capped(&mut body, &chunk, max_bytes) {
            return Err(format!("body exceeds {max_bytes}-byte cap"));
        }
    }
    String::from_utf8(body).map_err(|e| format!("body utf-8: {e}"))
}

async fn query(questdb: &QuestDbConfig, sql: &str) -> Result<String, String> {
    let client = tickvault_storage::http_client::build_probe_client(QUERY_TIMEOUT_SECS)
        .map_err(|e| format!("client: {e}"))?;
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let read = async {
        let answer = client
            .get(&url)
            .query(&[("query", sql)])
            .send()
            .await
            .map_err(|e| format!("request: {e}"))?;
        if !answer.status().is_success() {
            return Err(format!("status {}", answer.status()));
        }
        read_response_body_capped(answer, COVERAGE_QUERY_MAX_BODY_BYTES).await
    };
    tokio::time::timeout(Duration::from_secs(QUERY_TIMEOUT_SECS), read)
        .await
        .unwrap_or_else(|_| Err("timeout".to_owned()))
}

/// One read with its tries. `None` after the last failure, which is logged.
async fn read_keys(questdb: &QuestDbConfig, what: &'static str, sql: &str) -> Option<Keys> {
    let mut attempt = 1;
    loop {
        let why = match query(questdb, sql).await {
            Ok(body) => match tokio::task::spawn_blocking(move || parse_keys(&body)).await {
                Ok(Ok(keys)) => return Some(keys),
                Ok(Err(why)) => why,
                Err(err) => format!("parse task: {err}"),
            },
            Err(why) => why,
        };
        if attempt >= READ_ATTEMPTS {
            warn!(
                source = "coverage_report_read",
                what, why, "coverage report: a read failed, so that part is not judged"
            );
            return None;
        }
        attempt += 1;
        tokio::time::sleep(Duration::from_secs(READ_SPACING_SECS)).await;
    }
}

/// The file the live spot set was built from, in the order the live lane
/// prefers them. Empty when the set does not come from a file. Pure.
fn spot_list_paths(cfg: &DhanUniverseConfig, date: &str) -> Vec<PathBuf> {
    if !cfg.live_subscription_from_master {
        return Vec::new();
    }
    let mut paths = Vec::with_capacity(3);
    if cfg.spot_universe_ntm_only {
        paths.push(crate::dhan_universe::ntm_spot_artifact_path(date));
    }
    if cfg.spot_universe_fno_underlyings_only {
        paths.push(crate::dhan_universe::fno_underlying_artifact_path(date));
    }
    paths.push(crate::dhan_universe::mapping_artifact_path(date));
    paths
}

/// Reads a regular file without following symlinks or blocking on FIFOs,
/// failing closed when the file exceeds `max_bytes`.
fn read_regular_file_nofollow_capped(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    use std::io::Read;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds size cap",
        ));
    }
    String::from_utf8(buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// The first of `paths` that reads as a list with something in it. Blocking.
fn read_spot_list(paths: &[PathBuf]) -> Option<Vec<SpotName>> {
    paths.iter().find_map(|path| {
        let body = read_regular_file_nofollow_capped(path, SPOT_LIST_MAX_BYTES).ok()?;
        let rows = crate::dhan_live_universe::parse_mapping_artifact(&body).ok()?;
        (!rows.is_empty()).then(|| {
            rows.into_iter()
                .map(|row| SpotName {
                    key: (row.security_id, row.exchange_segment_code),
                    symbol: row.symbol,
                })
                .collect()
        })
    })
}

/// The spot instruments subscribed on `day`, or `None` when that record is
/// missing or known to be short. Blocking.
fn read_spot_subscribed(day: NaiveDate) -> Option<HashMap<CoverageKey, u32>> {
    if crate::xverify_day_record::record_write_failed_for(day) {
        return None;
    }
    let record = crate::xverify_day_record::read_spot_day_record(day)
        .ok()
        .flatten()
        .filter(crate::xverify_day_record::SpotDayRecord::coverage_known)?;
    Some(
        record
            .instruments()
            .into_iter()
            .map(|(i, first)| ((i.security_id, i.segment.binary_code()), first))
            .collect(),
    )
}

/// Reads every local file, compares, and shapes the output. Blocking.
fn compare(
    cfg: &DhanUniverseConfig,
    day: NaiveDate,
    candles: Option<&HashSet<CoverageKey>>,
    packets: Option<&HashSet<CoverageKey>>,
    checked_at_ist_nanos: i64,
) -> (CoverageReport, String, Vec<InstrumentCoverageRow>) {
    let date = day.to_string();
    let contracts = crate::dhan_contract_universe::read_contract_artifact(&date).ok();
    let record = crate::contract_coverage::read_contract_day_record(day)
        .ok()
        .flatten();
    let policy = crate::dhan_contract_universe::selection_policy_from_config(cfg);
    let spot_wanted = read_spot_list(&spot_list_paths(cfg, &date)).map(|mut list| {
        if !policy.subscribe_nse_equities {
            list.retain(|s| s.key.1 == tickvault_common::constants::EXCHANGE_SEGMENT_IDX_I);
        }
        list
    });
    let fno_spots = if policy.subscribe_nse_equities {
        read_spot_list(&[crate::dhan_universe::fno_underlying_artifact_path(&date)])
    } else {
        None
    };
    let spot_subscribed = read_spot_subscribed(day);
    let names = crate::coverage_names::read_names_record(day).ok().flatten();
    let report = build_coverage_with_policy(
        &CoverageInputs {
            day,
            today_ymd: ymd_of(day),
            open_secs: u32::try_from(MARKET_OPEN_IST_NANOS / NANOS_PER_SEC).unwrap_or(0),
            contracts: contracts.as_ref().map(|rows| rows.as_slice()),
            record: record.as_ref(),
            spot_wanted: spot_wanted.as_deref(),
            fno_spots: fno_spots.as_deref(),
            spot_subscribed: spot_subscribed.as_ref(),
            candles,
            packets,
            names: names.as_ref(),
        },
        policy,
    );
    let page = render_page(&report, names.as_ref());
    let rows = table_rows(&report, names.as_ref(), checked_at_ist_nanos);
    (report, page, rows)
}

/// Writes the day's page and the latest page. Blocking.
fn write_page(day: NaiveDate, page: &str) -> std::io::Result<()> {
    let latest = Path::new(COVERAGE_REPORT_LATEST_PATH);
    let base = latest.parent().unwrap_or_else(|| Path::new("."));
    let dated = dated_path(base, PAGE_PREFIX, day, PAGE_SUFFIX);
    write_atomic(&dated, page.as_bytes())?;
    write_atomic(latest, page.as_bytes())?;
    sweep_dated(base, PAGE_PREFIX, PAGE_SUFFIX, day, PAGE_KEEP_DAYS);
    Ok(())
}

/// Seconds until today's preliminary report, 0 when its time has passed. Pure.
#[must_use]
pub const fn secs_until_report(now_secs_of_day_ist: u32) -> u64 {
    REPORT_SECS_OF_DAY_IST.saturating_sub(now_secs_of_day_ist) as u64
}

/// Session-extended IST second when the authoritative post-MCX Choice B
/// coverage report runs for regular trading day `day` (Wave 47, RT3-H5):
/// `mcx_persist_end_secs_of_day_ist(day) + POST_MCX_REPORT_DELAY_SECS`
/// (`23:39` = `85_140` summer / `00:04 D+1` = `86_640` winter), ensuring
/// `15:56..23:55` MCX outages are audited rather than masked by an early
/// `15:56` `Clean` marker. Pure, O(1).
#[must_use]
pub fn post_mcx_report_session_secs(day: NaiveDate) -> u32 {
    tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(day)
        .saturating_add(POST_MCX_REPORT_DELAY_SECS)
}

/// Resolves `(session_day, session_secs)` for coverage scheduling using the
/// Choice B rollover (`00:00..07:30 D+1` belongs to trading day `D` with
/// session-extended seconds `>= 86_400`, Wave 47, RT3-H5). Pure, O(1).
#[must_use]
pub fn coverage_session_day_and_secs(
    date_ist: NaiveDate,
    secs_of_day_ist: u32,
) -> (NaiveDate, u32) {
    if secs_of_day_ist >= crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST {
        return (date_ist, secs_of_day_ist);
    }
    let session_day =
        tickvault_common::session_window::archive_session_day(date_ist, secs_of_day_ist);
    if session_day == date_ist {
        return (date_ist, secs_of_day_ist);
    }
    (
        session_day,
        tickvault_common::session_window::session_secs_since_trading_day_midnight(secs_of_day_ist),
    )
}

/// Seconds to wait from `session_secs` (since `day`'s IST midnight, past
/// `86_400` after midnight) until [`post_mcx_report_session_secs`]. Returns
/// `0` once due. Pure, O(1).
#[must_use]
pub fn secs_until_post_mcx_report(day: NaiveDate, session_secs: u32) -> u64 {
    u64::from(post_mcx_report_session_secs(day).saturating_sub(session_secs))
}

/// Seconds until the next session day starts (`session_day + 1` at `07:30 IST`,
/// i.e. `ARCHIVE_WINDOW_END_SECS_IST`), or `0` when already past. Prevents
/// post-midnight winter completions (`00:04 D+1`) from skipping `D+1` or
/// busy-looping on `D` between `00:05` and `07:30 D+1` (Wave 47, RT3-H5).
/// Pure, O(1).
#[must_use]
pub fn secs_until_next_session_day(session_day: NaiveDate, now_ist_nanos: i64) -> u64 {
    let Some(next_day) = session_day.succ_opt() else {
        return 0;
    };
    let next_start_secs = next_day
        .and_hms_opt(0, 0, 0)
        .map_or(0, |dt| dt.and_utc().timestamp())
        .saturating_add(i64::from(
            crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST,
        ));
    let wake_ist_nanos = next_start_secs.saturating_mul(NANOS_PER_SEC);
    let left = wake_ist_nanos.saturating_sub(now_ist_nanos);
    if left <= 0 {
        0
    } else {
        (left as u64).div_ceil(NANOS_PER_SEC as u64)
    }
}

fn day_midnight_ist_nanos(day: NaiveDate) -> i64 {
    day.and_hms_opt(0, 0, 0).map_or(0, |dt| {
        dt.and_utc().timestamp().saturating_mul(NANOS_PER_SEC)
    })
}

/// Registers the run counter, missed-instrument gauges, and given-up-rows
/// counter at 0 at boot.
pub fn pre_register_coverage_report_metrics() {
    for verdict in [
        CoverageVerdict::Clean,
        CoverageVerdict::Short,
        CoverageVerdict::Partial,
    ] {
        metrics::counter!(RUNS_COUNTER, "verdict" => verdict.as_str()).increment(0);
    }
    for kind in ["option", "spot"] {
        metrics::gauge!(MISSED_GAUGE, "kind" => kind).set(0.0);
    }
    register_given_up_rows(INSTRUMENT_COVERAGE_TABLE);
}

/// The wall clock, UTC epoch nanos.
fn wall_now_utc_nanos() -> i64 {
    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
}

/// Starts the daily report on its own task when the Dhan feed is on.
// TEST-EXEMPT: tokio::spawn wrapper; the loop runs end to end on a fixed clock in tests/cov_coverage_report_spawn.rs.
pub fn spawn_coverage_report(config: &ApplicationConfig, calendar: &Arc<TradingCalendar>) {
    if !config.feeds.dhan_enabled {
        return;
    }
    let _task = spawn_coverage_report_with_clock(
        config.questdb.clone(),
        config.dhan_universe.clone(),
        Arc::clone(calendar),
        wall_now_utc_nanos,
    );
}

/// Whether `day` is a regular full NSE trading day eligible for the coverage
/// report: excludes non-trading weekends, holidays, and any Muhurat session
/// (including a weekday Muhurat date even if not listed in `nse_holidays`).
/// Pure, O(1).
#[must_use]
pub fn should_run_coverage_report_on_day(calendar: &TradingCalendar, day: NaiveDate) -> bool {
    calendar.is_trading_day(day) && !calendar.is_muhurat_trading_day(day)
}

/// Whether `day` also runs the Pass-2 post-MCX coverage report (`23:39`
/// summer / `00:04 D+1` winter IST): weekday regular trading days only.
/// Weekend `SpecialDayKind::FullDay` sessions (e.g., Union Budget Saturday,
/// when US COMEX/NYMEX is closed) skip Pass 2 and let Pass 1 write
/// `MARKER_TASK` when `saved && every_read`. Pure, O(1).
#[must_use]
pub fn should_run_post_mcx_coverage_report(calendar: &TradingCalendar, day: NaiveDate) -> bool {
    use chrono::Datelike;
    tickvault_common::market_hours::mcx_subscription_enabled()
        && calendar.is_trading_day(day)
        && !calendar.is_muhurat_trading_day(day)
        && !matches!(day.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun)
}

/// Which coverage-report pass is executing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReportPass {
    /// Preliminary `15:56` pass on a weekday MCX day: checks NSE readiness and
    /// quotes (`hour >= 15`), writes `SAVED_MARKER_TASK` only, and never
    /// writes `MARKER_TASK` so `15:56..23:55` MCX outages are never masked.
    Preliminary,
    /// Authoritative post-MCX pass (`23:39` summer / `00:04 D+1` winter):
    /// checks MCX readiness and quotes (`hour >= 23`), and writes
    /// `POST_MCX_MARKER_TASK` plus `MARKER_TASK` when `saved && every_read`.
    PostMcx,
    /// Sole authoritative `15:56` pass on a weekend `SpecialDayKind::FullDay`
    /// (e.g., Union Budget Saturday): checks NSE readiness and quotes
    /// (`hour >= 15`), skips Pass 2, and writes `MARKER_TASK` directly when
    /// `saved && every_read`.
    SinglePass,
}

impl ReportPass {
    const fn is_post_mcx(self) -> bool {
        matches!(self, Self::PostMcx)
    }

    const fn writes_day_marker(self) -> bool {
        matches!(self, Self::PostMcx | Self::SinglePass)
    }
}

/// Which daily markers one coverage-report pass should write. Pure, O(1).
const fn coverage_markers_due(
    pass: ReportPass,
    saved: bool,
    every_read: bool,
) -> [(&'static str, bool); 3] {
    [
        (SAVED_MARKER_TASK, saved),
        (POST_MCX_MARKER_TASK, pass.is_post_mcx() && saved),
        (MARKER_TASK, pass.writes_day_marker() && saved && every_read),
    ]
}

/// [`spawn_coverage_report`] with the clock passed in, so a test can fix the
/// day.
// TEST-EXEMPT: tokio::spawn wrapper; driven on a fixed clock by tests/cov_coverage_report_spawn.rs.
pub fn spawn_coverage_report_with_clock<C>(
    questdb: QuestDbConfig,
    universe: DhanUniverseConfig,
    calendar: Arc<TradingCalendar>,
    now_utc_nanos: C,
) -> tokio::task::JoinHandle<()>
where
    C: Fn() -> i64 + Send + Sync + 'static,
{
    pre_register_coverage_report_metrics();
    tokio::spawn(async move {
        loop {
            let now_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
            let now_date = chrono::DateTime::from_timestamp(now_ist.div_euclid(NANOS_PER_SEC), 0)
                .map(|at| at.date_naive());
            let now_secs =
                u32::try_from(now_ist.rem_euclid(NANOS_PER_DAY) / NANOS_PER_SEC).unwrap_or(0);
            let session = now_date.map(|d| coverage_session_day_and_secs(d, now_secs));
            let day = session
                .map(|(d, _)| d)
                .filter(|d| should_run_coverage_report_on_day(&calendar, *d));
            if let (Some(day), Some((_, session_secs))) = (day, session) {
                let marker_done = tokio::task::spawn_blocking(move || {
                    crate::daily_task_marker::daily_marker_exists(MARKER_TASK, day)
                })
                .await
                .unwrap_or(false);
                if !marker_done {
                    let day_ist = day_midnight_ist_nanos(day);
                    let run_post_mcx = should_run_post_mcx_coverage_report(&calendar, day);
                    // Pass 1 (preliminary on weekday MCX days; sole authoritative
                    // pass on weekend FullDay sessions where MCX has no evening):
                    // runs at 15:56 IST.
                    if !run_post_mcx || session_secs < post_mcx_report_session_secs(day) {
                        let wait = secs_until_report(session_secs);
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                        let pass = if run_post_mcx {
                            ReportPass::Preliminary
                        } else {
                            ReportPass::SinglePass
                        };
                        run_one_bounded(&questdb, &universe, day, day_ist, &now_utc_nanos, pass)
                            .await;
                    }
                    // Pass 2 (authoritative post-MCX): weekday regular trading
                    // days only (`23:39` summer / `00:04 D+1` winter session-secs).
                    if run_post_mcx {
                        let cur_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
                        let cur_elapsed = u32::try_from(
                            cur_ist
                                .saturating_sub(day_ist)
                                .max(0)
                                .div_euclid(NANOS_PER_SEC),
                        )
                        .unwrap_or(u32::MAX);
                        let post_wait = secs_until_post_mcx_report(day, cur_elapsed);
                        tokio::time::sleep(Duration::from_secs(post_wait)).await;
                        run_one_bounded(
                            &questdb,
                            &universe,
                            day,
                            day_ist,
                            &now_utc_nanos,
                            ReportPass::PostMcx,
                        )
                        .await;
                    }
                }
            }
            let after = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
            let sleep = session.map_or(60, |(session_day, _)| {
                secs_until_next_session_day(session_day, after)
            });
            tokio::time::sleep(Duration::from_secs(sleep)).await;
        }
    })
}

async fn run_one_bounded(
    questdb: &QuestDbConfig,
    universe: &DhanUniverseConfig,
    day: NaiveDate,
    day_ist_nanos: i64,
    now_utc_nanos: &(impl Fn() -> i64 + Sync),
    pass: ReportPass,
) {
    let run = run_one(questdb, universe, day, day_ist_nanos, now_utc_nanos, pass);
    if tokio::time::timeout(Duration::from_secs(RUN_MAX_SECS), run)
        .await
        .is_err()
    {
        error!(
            code = ErrorCode::WsGapSubscriptionBatching.code_str(),
            source = "coverage_report_timeout",
            %day,
            is_post_mcx = pass.is_post_mcx(),
            limit_secs = RUN_MAX_SECS,
            "today's coverage report did not finish in time"
        );
    }
}

async fn run_one(
    questdb: &QuestDbConfig,
    universe: &DhanUniverseConfig,
    day: NaiveDate,
    day_ist_nanos: i64,
    now_utc_nanos: &(impl Fn() -> i64 + Sync),
    pass: ReportPass,
) {
    let is_post_mcx = pass.is_post_mcx();
    let now_unix_secs = || now_utc_nanos().div_euclid(NANOS_PER_SEC);
    let readiness = crate::dhan_live_crossverify_boot::live_side_readiness_with_clock_for_pass(
        &format!("http://{}:{}/exec", questdb.host, questdb.http_port),
        day,
        day_ist_nanos.saturating_sub(day_ist_nanos.rem_euclid(NANOS_PER_DAY)),
        tokio::time::Instant::now() + Duration::from_secs(READINESS_WAIT_SECS),
        &now_unix_secs,
        is_post_mcx,
    )
    .await;
    // Candles that are not all saved cannot show that one is missing.
    let candles = match readiness_reason(readiness) {
        None => read_keys(questdb, "candles", &candles_sql(day))
            .await
            .filter(|found| !found.keys.is_empty())
            .map(|found| found.keys),
        Some(reason) => {
            warn!(
                source = "coverage_report_candles",
                %day,
                is_post_mcx,
                reason,
                "coverage report: today's candles are not all saved yet, so silence is not judged"
            );
            None
        }
    };
    // An app restarted after the close cannot show that the day's candles are
    // all saved. Its report would say less than the one already there, and
    // would take its place as the newest. For the authoritative post-MCX pass,
    // check POST_MCX_MARKER_TASK so an earlier 15:56 SAVED_MARKER_TASK never
    // prevents the post-MCX audit from running.
    if candles.is_none() {
        let keep_marker = if is_post_mcx {
            POST_MCX_MARKER_TASK
        } else {
            SAVED_MARKER_TASK
        };
        let saved_marker = tokio::task::spawn_blocking(move || {
            crate::daily_task_marker::daily_marker_exists(keep_marker, day)
        })
        .await
        .unwrap_or(false);
        if saved_marker {
            info!(
                source = "coverage_report_kept",
                %day,
                is_post_mcx,
                "coverage report: today already has one and this start cannot say more, so it is kept"
            );
            return;
        }
    }
    let packets = read_packets(questdb, day, is_post_mcx).await;
    let every_read = candles.is_some() && packets.is_some();
    let checked_at = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
    let cfg = universe.clone();
    let compared = tokio::task::spawn_blocking(move || {
        let out = compare(&cfg, day, candles.as_ref(), packets.as_ref(), checked_at);
        let page = write_page(day, &out.1);
        (out.0, page, out.2)
    })
    .await;
    let (report, page, rows) = match compared {
        Ok(done) => done,
        Err(err) => {
            error!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                source = "coverage_report_compare",
                %day,
                ?err,
                "today's coverage report could not be built"
            );
            return;
        }
    };
    announce(&report, page.as_ref().err());
    let saved = save_rows(questdb, day, rows).await && page.is_ok();
    if saved {
        crate::daily_task_marker::settle_before_mark(
            crate::daily_task_marker::ROWS_ON_DISK_LAG,
            None,
        )
        .await;
    }
    for (task, due) in coverage_markers_due(pass, saved, every_read) {
        if due {
            match tokio::task::spawn_blocking(move || {
                crate::daily_task_marker::try_write_daily_marker(task, day)
            })
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    // Only costs a second run if the app restarts tonight.
                    warn!(source = "coverage_report_marker", %day, task, %err, "day marker not written");
                }
                Err(err) => {
                    warn!(source = "coverage_report_marker", %day, task, %err, "day marker task failed");
                }
            }
        }
    }
}

/// One line and the local metrics for the day.
fn announce(report: &CoverageReport, page_error: Option<&std::io::Error>) {
    metrics::counter!(RUNS_COUNTER, "verdict" => report.verdict.as_str()).increment(1);
    for (kind, counts, read) in [
        ("option", &report.options, report.options_read()),
        ("spot", &report.spots, report.spots_read()),
    ] {
        let missed = if read { counts.missed() as f64 } else { -1.0 };
        metrics::gauge!(MISSED_GAUGE, "kind" => kind).set(missed);
    }
    if let Some(err) = page_error {
        error!(
            code = ErrorCode::WsGapSubscriptionBatching.code_str(),
            source = "coverage_report_page",
            day = %report.day,
            %err,
            "today's coverage page could not be written"
        );
    }
    let gaps = report.gaps.join(",");
    match report.verdict {
        CoverageVerdict::Short => error!(
            code = ErrorCode::WsGapSubscriptionBatching.code_str(),
            source = "coverage_report",
            day = %report.day,
            options_wanted = report.options.chosen,
            options_missed = report.options.missed(),
            options_late = report.options.late,
            spots_wanted = report.spots.chosen,
            spots_missed = report.spots.missed(),
            spots_late = report.spots.late,
            underlyings_without_options = %report.without_options.join(","),
            fno_stocks_not_recorded = %report.fno_without_spot.join(","),
            gaps,
            "today's recording is SHORT; every name is in data/coverage-reports and in \
             instrument_coverage_daily"
        ),
        CoverageVerdict::Partial => warn!(
            source = "coverage_report",
            day = %report.day,
            options_wanted = report.options.chosen,
            spots_wanted = report.spots.chosen,
            gaps,
            "today's coverage report found nothing missing but could not check everything"
        ),
        CoverageVerdict::Clean => info!(
            source = "coverage_report",
            day = %report.day,
            options = report.options.chosen,
            spots = report.spots.chosen,
            "today's coverage report found nothing missing"
        ),
    }
}

/// Ensures the table and writes the run, up to [`WRITE_ATTEMPTS`] times under
/// the same instant, so a repeat lands on what an earlier try wrote.
async fn save_rows(
    questdb: &QuestDbConfig,
    day: NaiveDate,
    rows: Vec<InstrumentCoverageRow>,
) -> bool {
    let rows = Arc::new(rows);
    for attempt in 1..=WRITE_ATTEMPTS {
        let why = if ensure_instrument_coverage_table(questdb).await {
            let (config, batch) = (questdb.clone(), Arc::clone(&rows));
            match tokio::task::spawn_blocking(move || {
                write_instrument_coverage_rows(&config, &batch)
            })
            .await
            {
                Ok(Ok(written)) => {
                    info!(%day, written, "coverage report: rows saved");
                    return true;
                }
                Ok(Err(err)) => format!("{err:#}"),
                Err(err) => format!("write task: {err}"),
            }
        } else {
            "the table is not ready".to_owned()
        };
        if attempt == WRITE_ATTEMPTS {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                stage = "instrument_coverage_write",
                %day,
                rows = rows.len(),
                why,
                "today's coverage rows were not saved; the page on the box has the names"
            );
            count_given_up_rows(INSTRUMENT_COVERAGE_TABLE, rows.len());
            return false;
        }
        tokio::time::sleep(Duration::from_secs(WRITE_SPACING_SECS)).await;
    }
    false
}

#[cfg(test)]
#[path = "coverage_report_boot_tests.rs"]
mod tests;

#[cfg(test)]
mod wave45_tests {
    use super::*;
    use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};

    #[test]
    fn test_wave45_coverage_report_weekday_muhurat_skip_parity() {
        let regular_wed = NaiveDate::from_ymd_opt(2026, 11, 11).expect("wed");
        let weekday_muhurat = NaiveDate::from_ymd_opt(2026, 11, 12).expect("thu");
        let holiday_fri = NaiveDate::from_ymd_opt(2026, 11, 13).expect("fri");
        let sunday = NaiveDate::from_ymd_opt(2026, 11, 8).expect("sun");
        let calendar = TradingCalendar::from_config(&TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: holiday_fri.to_string(),
                name: "Holiday".to_owned(),
            }],
            muhurat_trading_dates: vec![MuhuratTradingEntry {
                date: weekday_muhurat.to_string(),
                name: "Weekday Muhurat".to_owned(),
                ..Default::default()
            }],
            nse_mock_trading_dates: Vec::new(),
        })
        .expect("calendar");

        // Weekday Muhurat is NOT in nse_holidays, so is_trading_day is true,
        // yet coverage report MUST skip it for Muhurat parity.
        assert!(calendar.is_trading_day(weekday_muhurat));
        assert!(calendar.is_muhurat_trading_day(weekday_muhurat));
        assert!(!should_run_coverage_report_on_day(
            &calendar,
            weekday_muhurat
        ));
        assert!(should_run_coverage_report_on_day(&calendar, regular_wed));
        assert!(!should_run_coverage_report_on_day(&calendar, holiday_fri));
        assert!(!should_run_coverage_report_on_day(&calendar, sunday));
    }

    #[test]
    fn test_should_run_coverage_report_on_day_handles_weekends_and_muhurat() {
        let saturday = NaiveDate::from_ymd_opt(2026, 11, 7).expect("sat");
        let sunday = NaiveDate::from_ymd_opt(2026, 11, 8).expect("sun");
        let regular_mon = NaiveDate::from_ymd_opt(2026, 11, 9).expect("mon");
        let holiday_tue = NaiveDate::from_ymd_opt(2026, 11, 10).expect("tue");
        let muhurat_wed = NaiveDate::from_ymd_opt(2026, 11, 11).expect("wed");
        let calendar = TradingCalendar::from_config(&TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: holiday_tue.to_string(),
                name: "Holiday".to_owned(),
            }],
            muhurat_trading_dates: vec![MuhuratTradingEntry {
                date: muhurat_wed.to_string(),
                name: "Muhurat".to_owned(),
                ..Default::default()
            }],
            nse_mock_trading_dates: Vec::new(),
        })
        .expect("calendar");

        assert!(!should_run_coverage_report_on_day(&calendar, saturday));
        assert!(!should_run_coverage_report_on_day(&calendar, sunday));
        assert!(should_run_coverage_report_on_day(&calendar, regular_mon));
        assert!(!should_run_coverage_report_on_day(&calendar, holiday_tue));
        assert!(!should_run_coverage_report_on_day(&calendar, muhurat_wed));
    }

    #[test]
    fn test_wave45_read_spot_list_enforces_nofollow_and_cap() {
        assert_eq!(SPOT_LIST_MAX_BYTES, 32 * 1024 * 1024);
        let dir = std::env::temp_dir().join(format!(
            "tv-w45-cov-spot-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");

        let real = dir.join("real.json");
        let payload =
            r#"{"mappings":[{"security_id":2885,"exchange_segment":1,"symbol":"RELIANCE"}]}"#;
        std::fs::write(&real, payload).expect("write real");

        // Capped reader accepts exact cap and rejects cap - 1.
        let ok = read_regular_file_nofollow_capped(&real, payload.len()).expect("exact cap");
        assert_eq!(ok, payload);
        let too_big = read_regular_file_nofollow_capped(&real, payload.len() - 1);
        assert!(too_big.is_err(), "file over cap must fail closed");

        // Rejects directory (not a regular file).
        assert!(read_regular_file_nofollow_capped(&dir, 1024).is_err());

        #[cfg(unix)]
        {
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&real, &link).expect("symlink");
            assert!(
                read_regular_file_nofollow_capped(&link, SPOT_LIST_MAX_BYTES).is_err(),
                "O_NOFOLLOW must refuse symlinks"
            );
            assert!(
                read_spot_list(std::slice::from_ref(&link)).is_none(),
                "read_spot_list must ignore symlinked spot list"
            );
            let fallback = read_spot_list(&[link, real.clone()]).expect("falls back to real");
            assert_eq!(fallback.len(), 1);
            assert_eq!(fallback[0].key, (2_885, 1));
        }

        let _cleanup = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_wave45_coverage_query_enforces_32mib_streaming_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        assert_eq!(COVERAGE_QUERY_MAX_BODY_BYTES, 32 * 1024 * 1024);
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");

        for send_content_length in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let port = listener.local_addr().expect("addr").port();
            tokio::spawn(async move {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut req = [0u8; 1024];
                    if sock.read(&mut req).await.is_ok() {
                        let body = vec![b'a'; 129];
                        let hdr = if send_content_length {
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                        } else {
                            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_owned()
                        };
                        if sock.write_all(hdr.as_bytes()).await.is_ok() {
                            let _ignored = sock.write_all(&body).await;
                        }
                    }
                }
            });
            let resp = client
                .get(format!("http://127.0.0.1:{port}/exec"))
                .send()
                .await
                .expect("response");
            let err = read_response_body_capped(resp, 128)
                .await
                .expect_err("body over cap must fail closed");
            assert!(
                err.contains("exceeds 128-byte cap"),
                "send_content_length={send_content_length}: {err}"
            );
        }

        // Exact-cap body succeeds.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req = [0u8; 1024];
                if sock.read(&mut req).await.is_ok() {
                    let body = br#"{"dataset":[]}"#;
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    if sock.write_all(hdr.as_bytes()).await.is_ok() {
                        let _ignored = sock.write_all(body).await;
                    }
                }
            }
        });
        let resp = client
            .get(format!("http://127.0.0.1:{port}/exec"))
            .send()
            .await
            .expect("response");
        let body = read_response_body_capped(resp, 14)
            .await
            .expect("exact-cap body must succeed");
        assert_eq!(body, r#"{"dataset":[]}"#);
    }
}

#[cfg(test)]
mod wave47_rt3_tests {
    use super::*;

    #[test]
    fn test_post_mcx_report_session_secs_summer_and_winter() {
        let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        // Summer: 23:34 + 5m = 23:39 (85_140). Winter: 23:59 + 5m = 00:04 D+1 (86_640).
        assert_eq!(post_mcx_report_session_secs(summer), 23 * 3_600 + 39 * 60);
        assert_eq!(post_mcx_report_session_secs(winter), 86_400 + 4 * 60);
    }

    #[test]
    fn test_coverage_session_day_and_secs_cross_midnight_rollover() {
        let mon = NaiveDate::from_ymd_opt(2026, 12, 28).expect("mon");
        let tue = NaiveDate::from_ymd_opt(2026, 12, 29).expect("tue");
        // Before 07:30 D+1 rolls back to trading day D with session-extended secs.
        assert_eq!(coverage_session_day_and_secs(tue, 4 * 60), (mon, 86_640));
        assert_eq!(
            coverage_session_day_and_secs(tue, 7 * 3_600 + 29 * 60 + 59),
            (mon, 86_400 + 7 * 3_600 + 29 * 60 + 59)
        );
        // At 07:30 D+1 starts session day D+1.
        assert_eq!(
            coverage_session_day_and_secs(tue, 7 * 3_600 + 30 * 60),
            (tue, 7 * 3_600 + 30 * 60)
        );
        assert_eq!(
            coverage_session_day_and_secs(mon, 15 * 3_600 + 56 * 60),
            (mon, 15 * 3_600 + 56 * 60)
        );
    }

    #[test]
    fn test_secs_until_post_mcx_report_waits_for_mcx_close() {
        let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        assert_eq!(
            secs_until_post_mcx_report(summer, 23 * 3_600 + 34 * 60),
            300
        );
        assert_eq!(secs_until_post_mcx_report(summer, 23 * 3_600 + 39 * 60), 0);
        assert_eq!(secs_until_post_mcx_report(winter, 86_400), 240);
        assert_eq!(secs_until_post_mcx_report(winter, 86_400 + 4 * 60), 0);
        assert_eq!(secs_until_post_mcx_report(winter, 86_400 + 10 * 60), 0);
    }

    #[test]
    fn test_secs_until_next_session_day_wakes_at_0730_next_day() {
        let mon = NaiveDate::from_ymd_opt(2026, 12, 28).expect("mon");
        let tue = NaiveDate::from_ymd_opt(2026, 12, 29).expect("tue");
        let ist_nanos = |d: NaiveDate, h: u32, m: u32, s: u32| -> i64 {
            d.and_hms_opt(h, m, s)
                .expect("time")
                .and_utc()
                .timestamp()
                .saturating_mul(NANOS_PER_SEC)
        };
        // Completing winter Monday at 00:06 Tuesday wakes at 07:30 Tuesday (7h 24m) — never skips Tuesday!
        assert_eq!(
            secs_until_next_session_day(mon, ist_nanos(tue, 0, 6, 0)),
            7 * 3_600 + 24 * 60
        );
        // Completing summer Monday at 23:40 Monday wakes at 07:30 Tuesday (7h 50m).
        assert_eq!(
            secs_until_next_session_day(mon, ist_nanos(mon, 23, 40, 0)),
            7 * 3_600 + 50 * 60
        );
        // Already past 07:30 Tuesday returns 0 immediately.
        assert_eq!(
            secs_until_next_session_day(mon, ist_nanos(tue, 7, 30, 0)),
            0
        );
        assert_eq!(secs_until_next_session_day(mon, ist_nanos(tue, 8, 0, 0)), 0);
    }

    #[test]
    fn test_whole_packets_with_close_hour_requires_hour_23_for_post_mcx_pass2() {
        assert_eq!(quotes_reach_close_hour_for_pass(false), 15);
        assert_eq!(
            quotes_reach_close_hour_for_pass(true),
            MCX_QUOTES_REACH_CLOSE_HOUR
        );
        assert_eq!(MCX_QUOTES_REACH_CLOSE_HOUR, 23);

        let keys_at = |last_hour| Keys {
            keys: [(1_u64, 2_u8)].into(),
            first_hour: Some(9),
            last_hour,
        };
        // Pass 1 (NSE): 15:xx quotes count as whole; 14:xx does not.
        assert!(
            whole_packets_with_close_hour(
                keys_at(Some(15)),
                true,
                quotes_reach_close_hour_for_pass(false)
            )
            .is_ok()
        );
        assert!(
            whole_packets_with_close_hour(
                keys_at(Some(14)),
                true,
                quotes_reach_close_hour_for_pass(false)
            )
            .is_err()
        );
        // Pass 2 (post-MCX): 15:xx-stalled or 22:xx quotes MUST FAIL; 23:xx passes.
        assert!(
            whole_packets_with_close_hour(
                keys_at(Some(15)),
                true,
                quotes_reach_close_hour_for_pass(true)
            )
            .is_err(),
            "15:xx-stalled tick_quotes must not pass Pass-2 post-MCX check"
        );
        assert!(
            whole_packets_with_close_hour(
                keys_at(Some(22)),
                true,
                quotes_reach_close_hour_for_pass(true)
            )
            .is_err(),
            "22:xx-stalled tick_quotes must not pass Pass-2 post-MCX check"
        );
        assert!(
            whole_packets_with_close_hour(
                keys_at(Some(23)),
                true,
                quotes_reach_close_hour_for_pass(true)
            )
            .is_ok()
        );
        // feed_aux_packets (reach_close = false) stays unaffected by close hour.
        assert!(
            whole_packets_with_close_hour(
                keys_at(Some(9)),
                false,
                quotes_reach_close_hour_for_pass(true)
            )
            .is_ok()
        );
    }

    #[test]
    fn test_should_run_post_mcx_coverage_report_skips_weekend_full_day_and_writes_day_marker_on_pass1()
     {
        use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };

        let regular_fri = NaiveDate::from_ymd_opt(2026, 1, 30).expect("fri");
        let budget_sat = NaiveDate::from_ymd_opt(2026, 1, 31).expect("sat");
        let regular_sun = NaiveDate::from_ymd_opt(2026, 2, 1).expect("sun");
        let holiday_mon = NaiveDate::from_ymd_opt(2026, 1, 26).expect("holiday");
        let muhurat_thu = NaiveDate::from_ymd_opt(2026, 11, 12).expect("muhurat");

        let trading = TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: holiday_mon.to_string(),
                name: "Republic Day".to_owned(),
            }],
            muhurat_trading_dates: vec![
                MuhuratTradingEntry {
                    date: budget_sat.to_string(),
                    name: "Union Budget Saturday".to_owned(),
                    session_start_ist: "09:15".to_owned(),
                    session_end_ist: "15:30".to_owned(),
                },
                MuhuratTradingEntry {
                    date: muhurat_thu.to_string(),
                    name: "Muhurat".to_owned(),
                    ..Default::default()
                },
            ],
            nse_mock_trading_dates: Vec::new(),
        };
        let special = SpecialSessionsConfig {
            days: vec![SpecialDayEntry {
                date: budget_sat.to_string(),
                kind: SpecialDayKind::FullDay,
                circular: "NSE/BUDGET".to_owned(),
                break_start_ist: String::new(),
                break_end_ist: String::new(),
            }],
            ..SpecialSessionsConfig::default()
        };
        let cal = TradingCalendar::from_config(&trading)
            .expect("base calendar")
            .with_special_days(&special)
            .expect("special sessions");

        // Pass 1 runs on both regular weekday and Budget Saturday FullDay.
        assert!(should_run_coverage_report_on_day(&cal, regular_fri));
        assert!(should_run_coverage_report_on_day(&cal, budget_sat));
        // Pass 2 post-MCX runs ONLY on weekday regular days, never weekend FullDay.
        assert!(should_run_post_mcx_coverage_report(&cal, regular_fri));
        assert!(!should_run_post_mcx_coverage_report(&cal, budget_sat));
        assert!(!should_run_post_mcx_coverage_report(&cal, regular_sun));
        assert!(!should_run_post_mcx_coverage_report(&cal, holiday_mon));
        assert!(!should_run_post_mcx_coverage_report(&cal, muhurat_thu));

        // Marker matrix:
        // - Weekday Pass 1 (Preliminary): writes SAVED only, never MARKER_TASK.
        assert_eq!(
            coverage_markers_due(ReportPass::Preliminary, true, true),
            [
                (SAVED_MARKER_TASK, true),
                (POST_MCX_MARKER_TASK, false),
                (MARKER_TASK, false),
            ]
        );
        // - Weekday Pass 2 (PostMcx): writes all three when saved && every_read.
        assert_eq!(
            coverage_markers_due(ReportPass::PostMcx, true, true),
            [
                (SAVED_MARKER_TASK, true),
                (POST_MCX_MARKER_TASK, true),
                (MARKER_TASK, true),
            ]
        );
        // - Weekend FullDay Pass 1 (SinglePass): writes MARKER_TASK when saved && every_read,
        //   never POST_MCX_MARKER_TASK, and withholds MARKER_TASK if !every_read.
        assert_eq!(
            coverage_markers_due(ReportPass::SinglePass, true, true),
            [
                (SAVED_MARKER_TASK, true),
                (POST_MCX_MARKER_TASK, false),
                (MARKER_TASK, true),
            ]
        );
        assert_eq!(
            coverage_markers_due(ReportPass::SinglePass, true, false),
            [
                (SAVED_MARKER_TASK, true),
                (POST_MCX_MARKER_TASK, false),
                (MARKER_TASK, false),
            ]
        );
    }
}
