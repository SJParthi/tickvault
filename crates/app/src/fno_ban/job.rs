//! The daily F&O ban list job: load, check, match, save, publish.
//!
//! One background task ([`spawn`]), off the price path and separate from the
//! morning instrument build, so nothing here can delay the live feed. On a
//! session day (a trading day or a Muhurat date) it looks every
//! [`POLL_SECS`]:
//!
//! 1. A file `fo_secban_DDMMYYYY.csv` put into `data/instrument-cache/` by
//!    hand is read. Works with the download off.
//! 2. With `[fno_ban] fetch = true`, the same file name is downloaded from
//!    `base_url`: every minute at first, the wait doubling to
//!    [`FETCH_RETRY_CAP_SECS`] while it fails, then once an hour in case NSE
//!    corrects it.
//! 3. A file counts only when its own date is today and its rows are complete
//!    (`tickvault_common::fno_ban_list::parse_ban_csv`). A refused file never
//!    replaces a valid list already held.
//! 4. Banned names are matched to the stocks of today's contract file, the
//!    table is swapped as one whole ([`super::BanGate::publish`]), and the
//!    day's record `fno-ban-list-<date>.json` is written (temp file, fsync,
//!    rename) with every valid file seen, word for word. That record is copied
//!    to the cold bucket under `instrument-snapshots/<date>/` by the first
//!    daily snapshot pass after that day (never while it still changes, so the
//!    first copy is the final one) and is swept locally only after that copy
//!    is verified.
//!
//! A restart reads the record back and checks its last file again, so it does
//! not wait for NSE. At [`DEADLINE_SECS_OF_DAY_IST`] a list that is still not
//! usable is logged once per state at `warn!` (log only, no page) and shown on
//! the dashboard and the morning page, with the last usable list beside it
//! marked OLD (`tickvault_common::fno_ban_records`); the recovery is logged at
//! `info!`.
//!
//! Cost per look: one small file read, one cached contract-file handle, and
//! only on a change O(contracts) to rebuild. Cold.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDate, NaiveDateTime, Timelike};
use tickvault_common::config::FnoBanConfig;
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::fno_ban_list::{
    BanDayRecord, BanDayState, BanFileVersion, BannedStock, FNO_BAN_RECORD_SCHEMA,
    MAX_BAN_FILE_BYTES, ban_file_name, ban_record_file_name, parse_ban_csv,
};
use tickvault_common::fno_ban_records::read_day_record;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_core::instrument::master_download::{
    build_hardened_csv_client, fetch_csv_hardened, nse_user_agent,
};
use tickvault_storage::off_worker::off_worker;
use tracing::{info, warn};

use super::{BanGate, BuildReport, ListsInForce, NameMatch, build_table, next_minute};
use crate::dhan_contract_universe::ContractRow;

/// How often the job looks on a session day, and on any other day.
pub const POLL_SECS: u64 = 30;
const IDLE_POLL_SECS: u64 = 600;
/// First wait after a failed download, doubling to the cap.
const FETCH_RETRY_BASE_SECS: i64 = 60;
const FETCH_RETRY_CAP_SECS: i64 = 600;
/// Wait after a good download, in case NSE publishes a corrected file.
const FETCH_RECHECK_SECS: i64 = 3_600;
/// 09:10 IST: a list still not usable is reported from here on.
pub const DEADLINE_SECS_OF_DAY_IST: u32 = 9 * 3_600 + 10 * 60;
/// Room for a new list's table to be built and swapped before it applies, so
/// no two orders on one candle can read different tables.
const APPLY_MARGIN_SECS: i64 = 5;
/// Valid files kept per day, each new text of each origin: the first one, the
/// newest of each origin and the newest others.
const MAX_VERSIONS: usize = 16;

/// Gauge: 1 while today's list is usable, else 0. Local `/metrics` only.
const USABLE_GAUGE: &str = "tv_fno_ban_list_usable";
/// Gauge: stocks on today's list. Local `/metrics` only.
const STOCKS_GAUGE: &str = "tv_fno_ban_stocks";

const ORIGIN_DOWNLOAD: &str = "download";
const ORIGIN_LOCAL: &str = "local_file";
const TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

/// One accepted list.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Accepted {
    text: String,
    banned: Vec<String>,
}

/// The state of one day.
#[derive(Debug)]
struct BanDay {
    date: NaiveDate,
    /// IST day number and `YYYYMMDD` of `date`.
    day: i64,
    ymd: u32,
    now: Option<Accepted>,
    before: Option<Accepted>,
    from_ist_secs: i64,
    versions: Vec<BanFileVersion>,
    /// The newest text of each origin, so an unchanged file is not taken for a
    /// new one.
    last_local: Option<String>,
    last_download: Option<String>,
    /// Why the newest file was refused, until one is accepted.
    last_bad: Option<String>,
    /// Why the newest download failed, until one succeeds.
    fetch_error: Option<String>,
    next_fetch_secs: i64,
    fetch_failures: u32,
    contracts: Option<Arc<Vec<ContractRow>>>,
    /// Set by a new list or new contracts: the table must be rebuilt.
    dirty: bool,
    report: BuildReport,
    /// The record as last written.
    written: Option<BanDayRecord>,
    /// The last save failed and was logged.
    save_failing: bool,
    /// The state and count last logged as ready.
    logged_ready: Option<(BanDayState, usize)>,
    warned: Option<BanDayState>,
}

fn ist_secs(at: NaiveDateTime) -> i64 {
    at.and_utc().timestamp()
}

fn ymd_of(date: NaiveDate) -> u32 {
    use chrono::Datelike;
    u32::try_from(date.year())
        .unwrap_or(0)
        .saturating_mul(10_000)
        .saturating_add(date.month() * 100 + date.day())
}

/// Reads at most `cap` bytes of `path`, plus one so that a longer file is seen
/// as longer; `None` when missing or unreadable.
fn read_capped(path: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

impl BanDay {
    fn new(date: NaiveDate) -> Self {
        Self {
            date,
            day: tickvault_storage::ltt_correction::date_ist_day(date),
            ymd: ymd_of(date),
            now: None,
            before: None,
            from_ist_secs: 0,
            versions: Vec::new(),
            last_local: None,
            last_download: None,
            last_bad: None,
            fetch_error: None,
            next_fetch_secs: 0,
            fetch_failures: 0,
            contracts: None,
            dirty: true,
            report: BuildReport::default(),
            written: None,
            save_failing: false,
            logged_ready: None,
            warned: None,
        }
    }

    /// The day as this box last knew it: the saved record's last file is
    /// checked again (its stored name list is never trusted) and applies at
    /// once, since this process has decided nothing yet. A missing, damaged or
    /// refused record starts the day empty.
    fn open(dir: &Path, date: NaiveDate) -> Self {
        let mut d = Self::new(date);
        let Some(record) = read_day_record(dir, date) else {
            return d;
        };
        if let Some(v) = record.versions.last()
            && let Ok(banned) = parse_ban_csv(&v.raw_text, date)
        {
            d.now = Some(Accepted {
                text: v.raw_text.clone(),
                banned,
            });
            let newest = |origin: &str| {
                record
                    .versions
                    .iter()
                    .rev()
                    .find(|v| v.origin == origin)
                    .map(|v| v.raw_text.clone())
            };
            d.last_local = newest(ORIGIN_LOCAL);
            d.last_download = newest(ORIGIN_DOWNLOAD);
            d.versions = record.versions;
        }
        d
    }

    /// Takes a file's text. A valid one that differs from the list in force
    /// replaces it from the next whole minute; a refused one only leaves its
    /// reason.
    fn accept(&mut self, text: String, origin: &'static str, now: NaiveDateTime) {
        let last = if origin == ORIGIN_LOCAL {
            &mut self.last_local
        } else {
            &mut self.last_download
        };
        if last.as_deref() == Some(text.as_str()) {
            return;
        }
        *last = Some(text.clone());
        let banned = match parse_ban_csv(&text, self.date) {
            Ok(b) => b,
            Err(e) => {
                self.last_bad = Some(format!("{e} ({origin})"));
                return;
            }
        };
        self.last_bad = None;
        if self.versions.len() >= MAX_VERSIONS {
            // Not the first file, and not the newest of an origin: `open`
            // reads those to know an unchanged file.
            let drop_at = (1..self.versions.len())
                .find(|&i| {
                    let (older, newer) = self.versions.split_at(i + 1);
                    older
                        .last()
                        .is_some_and(|o| newer.iter().any(|n| n.origin == o.origin))
                })
                .unwrap_or(1);
            self.versions.remove(drop_at);
        }
        let version = BanFileVersion {
            source_file: ban_file_name(self.date),
            origin: origin.to_owned(),
            first_seen_ist: now.format(TIME_FORMAT).to_string(),
            raw_text: text.clone(),
        };
        // The other origin already gave this list: nothing changes, but the
        // record keeps that this origin gave it too, just before the entry in
        // force, which stays the last one. Without that a restart took the
        // unchanged file for a new one and put it back over a list corrected
        // since (2026-12-24).
        if self.now.as_ref().is_some_and(|a| a.text == text) {
            let before_last = self.versions.len().saturating_sub(1);
            self.versions.insert(before_last, version);
            return;
        }
        self.versions.push(version);
        let at = ist_secs(now);
        let replaced = self.now.replace(Accepted { text, banned });
        // A list that had not taken effect yet was never used: the answer in
        // force stays the one before it.
        if at >= self.from_ist_secs {
            self.before = replaced;
        }
        self.from_ist_secs = next_minute(at.saturating_add(APPLY_MARGIN_SECS));
        self.dirty = true;
    }

    fn fetch_due(&self, now: NaiveDateTime) -> bool {
        ist_secs(now) >= self.next_fetch_secs
    }

    /// Books a finished download and when to try again.
    fn note_fetch(&mut self, got: Result<String, String>, now: NaiveDateTime) {
        let wait = match got {
            Ok(text) => {
                self.fetch_error = None;
                // `last_bad` may be the hand-placed file's: this text alone.
                let good = parse_ban_csv(&text, self.date).is_ok();
                self.accept(text, ORIGIN_DOWNLOAD, now);
                if good {
                    self.fetch_failures = 0;
                    FETCH_RECHECK_SECS
                } else {
                    self.next_retry()
                }
            }
            Err(e) => {
                self.fetch_error = Some(format!("the download failed: {e}"));
                self.next_retry()
            }
        };
        self.next_fetch_secs = ist_secs(now).saturating_add(wait);
    }

    fn next_retry(&mut self) -> i64 {
        let wait = FETCH_RETRY_BASE_SECS << self.fetch_failures.min(4);
        self.fetch_failures = self.fetch_failures.saturating_add(1);
        wait.min(FETCH_RETRY_CAP_SECS)
    }

    fn set_contracts(&mut self, rows: Option<Arc<Vec<ContractRow>>>) {
        let Some(rows) = rows else { return };
        if self
            .contracts
            .as_ref()
            .is_none_or(|c| !Arc::ptr_eq(c, &rows))
        {
            self.contracts = Some(rows);
            self.dirty = true;
        }
    }

    /// Rebuilds and publishes the table when something changed. Nothing is
    /// published without today's contracts: the gate then refuses every
    /// futures and options entry as unknown. O(contracts).
    fn rebuild(&mut self, aliases: &BTreeMap<String, String>, gate: &BanGate) {
        let Some(rows) = self.contracts.as_ref().filter(|_| self.dirty) else {
            return;
        };
        let lists = ListsInForce {
            now: self.now.as_ref().map(|a| a.banned.as_slice()),
            before: self.before.as_ref().map(|a| a.banned.as_slice()),
            from_ist_secs: self.from_ist_secs,
        };
        let (table, report) = build_table(self.day, self.ymd, rows, lists, aliases);
        gate.publish(Arc::new(table));
        self.report = report;
        self.dirty = false;
    }

    /// The day's state and, when it is not usable, why.
    fn state(&self, now: NaiveDateTime, fetch: bool) -> (BanDayState, String) {
        if self.now.is_none() {
            let why = self
                .last_bad
                .clone()
                .or_else(|| self.fetch_error.clone())
                .unwrap_or_else(|| {
                    if fetch {
                        "no file yet".to_owned()
                    } else {
                        "no file yet, and the download is switched off".to_owned()
                    }
                });
            let state = if self.last_bad.is_some() {
                BanDayState::Bad
            } else if now.time().num_seconds_from_midnight() < DEADLINE_SECS_OF_DAY_IST {
                BanDayState::Waiting
            } else {
                BanDayState::Missing
            };
            return (state, why);
        }
        match &self.report.names {
            None => (
                BanDayState::NoContracts,
                "today's contract file is not ready".to_owned(),
            ),
            Some(n) if !n.unknown.is_empty() => (
                BanDayState::UnknownNames,
                "a banned name is not in today's contract file".to_owned(),
            ),
            Some(n) if n.found.is_empty() => (BanDayState::Nil, String::new()),
            Some(_) => (BanDayState::Listed, String::new()),
        }
    }

    fn record(
        &self,
        now: NaiveDateTime,
        cfg: &FnoBanConfig,
        ids: impl Fn(&str) -> Option<(u64, u8)>,
    ) -> BanDayRecord {
        let (state, detail) = self.state(now, cfg.fetch);
        let NameMatch { found, unknown } = self.report.names.clone().unwrap_or_default();
        BanDayRecord {
            schema: FNO_BAN_RECORD_SCHEMA,
            trade_date: self.date.format("%Y-%m-%d").to_string(),
            state,
            detail,
            blocks_entries: cfg.block_new_entries,
            banned: found
                .into_iter()
                .map(|symbol| {
                    let id = ids(&symbol);
                    BannedStock {
                        security_id: id.map(|i| i.0),
                        exchange_segment: id.map(|i| i.1),
                        symbol,
                    }
                })
                .collect(),
            unknown_names: unknown,
            updated_ist: now.format(TIME_FORMAT).to_string(),
            versions: self.versions.clone(),
        }
    }

    /// Writes the record when anything but its time changed. A failed write is
    /// tried again at the next look.
    fn save(&mut self, dir: &Path, record: BanDayRecord) {
        let same = self.written.as_ref().is_some_and(|w| {
            let mut w = w.clone();
            w.updated_ist.clone_from(&record.updated_ist);
            w == record
        });
        if same {
            return;
        }
        match write_record(dir, self.date, &record) {
            Ok(()) => {
                self.written = Some(record);
                self.save_failing = false;
            }
            // Logged once per run of failures, not at every look.
            Err(e) if !self.save_failing => {
                self.save_failing = true;
                // APPROVED: tried again every 30 s; the list in memory stands, and no market data is lost.
                warn!(
                    code = ErrorCode::OrderReady01GateRefused.code_str(),
                    source = "fno_ban_record_not_saved",
                    error = %e,
                    "F&O ban list: today's record could not be saved; tried again at each look"
                );
            }
            Err(_) => {}
        }
    }

    /// Logs each change into or out of a usable list, once.
    fn log_state(&mut self, record: &BanDayRecord, now: NaiveDateTime) {
        let state = record.state;
        let usable = state.is_usable();
        metrics::gauge!(USABLE_GAUGE).set(if usable { 1.0 } else { 0.0 });
        let stocks = u32::try_from(record.banned.len()).unwrap_or(u32::MAX);
        metrics::gauge!(STOCKS_GAUGE).set(f64::from(stocks));
        let ready = Some((state, record.banned.len()));
        if usable && (self.logged_ready != ready || self.warned.is_some()) {
            self.logged_ready = ready;
            let names: Vec<&str> = record.banned.iter().map(|b| b.symbol.as_str()).collect();
            info!(
                date = %record.trade_date,
                stocks = names.len(),
                names = %names.join(","),
                late = self.warned.is_some(),
                blocks_entries = record.blocks_entries,
                "F&O ban list ready"
            );
            self.warned = None;
        }
        let due = now.time().num_seconds_from_midnight() >= DEADLINE_SECS_OF_DAY_IST;
        if !usable && due && self.warned != Some(state) {
            self.warned = Some(state);
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "fno_ban_list_not_usable",
                date = %record.trade_date,
                state = ?state,
                detail = %record.detail,
                unknown_names = %record.unknown_names.join(","),
                blocks_entries = record.blocks_entries,
                "F&O ban list not usable: no stock counts as clear for a new practice trade \
                 until it is (index options and exits are not affected)"
            );
        }
    }
}

fn write_record(dir: &Path, date: NaiveDate, record: &BanDayRecord) -> anyhow::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(ban_record_file_name(date));
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(record)?)?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// The day's inputs from disk, as one look sees them.
struct Look<'a> {
    dir: &'a Path,
    now: NaiveDateTime,
    contracts: Option<Arc<Vec<ContractRow>>>,
    ids: &'a dyn Fn(&str) -> Option<(u64, u8)>,
}

/// One look: the hand-placed file, the contracts, the table, the record, the
/// log. Blocking file work; the caller runs it off the shared worker.
fn look(day: &mut BanDay, cfg: &FnoBanConfig, gate: &BanGate, at: Look<'_>) {
    let local = at.dir.join(ban_file_name(day.date));
    let cap = u64::try_from(MAX_BAN_FILE_BYTES).unwrap_or(u64::MAX);
    if let Some(bytes) = read_capped(&local, cap) {
        // Too long, or not text, is not a list: the check then refuses it.
        let text = String::from_utf8_lossy(&bytes).into_owned();
        day.accept(text, ORIGIN_LOCAL, at.now);
    }
    day.set_contracts(at.contracts);
    day.rebuild(&cfg.aliases, gate);
    let record = day.record(at.now, cfg, at.ids);
    day.log_state(&record, at.now);
    day.save(at.dir, record);
}

async fn download(
    client: &reqwest::Client,
    base_url: &str,
    date: NaiveDate,
) -> Result<String, String> {
    let url = format!("{}/{}", base_url.trim_end_matches('/'), ban_file_name(date));
    fetch_csv_hardened(client, &url, Some(nse_user_agent()))
        .await
        .map_err(|e| e.to_string())
}

fn ist_now() -> NaiveDateTime {
    (chrono::Utc::now() + chrono::TimeDelta::seconds(IST_UTC_OFFSET_SECONDS_I64)).naive_utc()
}

/// Sets both F&O ban gauges to `0.0` (used at boot, on non-session days, and
/// at IST midnight rollover).
// TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_trade_diary_shutdown_drain_and_metrics_preregistration
pub(crate) fn reset_gauges() {
    metrics::gauge!(USABLE_GAUGE).set(0.0);
    metrics::gauge!(STOCKS_GAUGE).set(0.0);
}

async fn run(cfg: FnoBanConfig, calendar: Arc<TradingCalendar>, gate: &'static BanGate) {
    let dir = PathBuf::from(crate::dhan_universe::MAPPING_DIR);
    let client = if cfg.fetch {
        build_hardened_csv_client()
            .inspect_err(|e| {
                warn!(
                    code = ErrorCode::OrderReady01GateRefused.code_str(),
                    source = "fno_ban_no_client",
                    error = %e,
                    "F&O ban list: the download client could not be built; only a file placed \
                     by hand is read"
                );
            })
            .ok()
    } else {
        None
    };
    let mut day: Option<BanDay> = None;
    loop {
        let now = ist_now();
        let date = now.date();
        if !calendar.is_session_day(date) {
            day = None;
            reset_gauges();
            tokio::time::sleep(Duration::from_secs(IDLE_POLL_SECS)).await;
            continue;
        }
        if day.as_ref().is_none_or(|d| d.date != date) {
            reset_gauges();
            day = Some(off_worker(|| BanDay::open(&dir, date)));
        }
        if let Some(d) = day.as_mut() {
            if let Some(c) = client.as_ref().filter(|_| d.fetch_due(now)) {
                let got = download(c, &cfg.base_url, date).await;
                d.note_fetch(got, ist_now());
            }
            off_worker(|| {
                let text = date.format("%Y-%m-%d").to_string();
                let ids = crate::dhan_contract_universe::read_symbol_map(&text).ok();
                let at = Look {
                    dir: &dir,
                    now: ist_now(),
                    contracts: crate::dhan_contract_universe::read_contract_artifact(&text).ok(),
                    ids: &|name| ids.as_ref().and_then(|m| m.get(name).copied()),
                };
                look(d, &cfg, gate, at);
            });
        }
        tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
    }
}

/// Arms the gate and starts the daily job when any `[fno_ban]` switch is on.
/// Returns whether it started. Called once, before the paper chain boots, so
/// no order can be decided ahead of the switch.
// TEST-EXEMPT: tokio::spawn glue over the tested parts (test_look_, test_accept_, test_open_, test_note_fetch_, test_download_); its place before the chain boot is pinned by crates/app/tests/fno_ban_wiring_guard.rs.
pub fn spawn(cfg: &FnoBanConfig, calendar: Arc<TradingCalendar>) -> bool {
    let gate = super::default_gate();
    gate.set_blocking(cfg.block_new_entries);
    reset_gauges();
    for r in super::BanRefusal::ALL {
        for g in ["chain", "runtime", "resend"] {
            metrics::counter!(super::ENTRIES_BLOCKED_COUNTER, "reason" => r.as_str(), "gate" => g)
                .increment(0);
        }
    }
    if !cfg.job_needed() {
        info!("F&O ban list: off ([fno_ban] all switches false)");
        return false;
    }
    info!(
        fetch = cfg.fetch,
        blocks_entries = cfg.block_new_entries,
        "F&O ban list: daily job started"
    );
    drop(tokio::spawn(run(cfg.clone(), calendar, gate)));
    true
}

#[cfg(test)]
mod tests {
    use super::super::BanRefusal;
    use super::super::tests::{DAY, DAY_START, YMD, row, rows};
    use super::*;
    use tickvault_common::fno_ban_list::parse_ban_record;
    use tickvault_common::types::ExchangeSegment;

    const FNO: ExchangeSegment = ExchangeSegment::NseFno;

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 24).expect("date")
    }

    fn at(h: u32, m: u32, s: u32) -> NaiveDateTime {
        date().and_hms_opt(h, m, s).expect("time")
    }

    fn list(names: &[&str]) -> String {
        let mut t = "Securities in Ban For Trade Date 24-DEC-2026:\n".to_owned();
        for (i, n) in names.iter().enumerate() {
            t.push_str(&format!("{},{n}\n", i + 1));
        }
        t
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tv-fno-ban-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        // Left from an earlier run of this process id: start clean.
        for f in std::fs::read_dir(&dir).expect("list").flatten() {
            std::fs::remove_file(f.path()).expect("clean");
        }
        dir
    }

    fn blocking_cfg() -> FnoBanConfig {
        FnoBanConfig {
            block_new_entries: true,
            ..FnoBanConfig::default()
        }
    }

    fn gate() -> &'static BanGate {
        let g = super::super::default_gate();
        g.set_blocking(true);
        g
    }

    fn see(
        day: &mut BanDay,
        dir: &Path,
        now: NaiveDateTime,
        rows: Option<&Arc<Vec<ContractRow>>>,
        g: &BanGate,
    ) -> BanDayRecord {
        let ids = |n: &str| (n == "SAIL").then_some((2963, 1));
        let look_at = Look {
            dir,
            now,
            contracts: rows.cloned(),
            ids: &ids,
        };
        look(day, &blocking_cfg(), g, look_at);
        let bytes = std::fs::read(dir.join(ban_record_file_name(date()))).expect("record");
        parse_ban_record(&bytes, date()).expect("record parses")
    }

    #[test]
    fn test_day_numbers_agree_with_the_gates() {
        let d = BanDay::new(date());
        assert_eq!((d.day, d.ymd), (DAY, YMD));
        assert_eq!(ist_secs(at(0, 0, 0)), DAY_START);
    }

    #[test]
    fn test_look_a_hand_placed_file_is_checked_matched_saved_and_enforced() {
        let dir = temp_dir("local");
        let contracts = Arc::new(rows());
        let g = gate();
        let mut d = BanDay::open(&dir, date());
        // Nothing yet: waiting, and no stock counts as clear.
        let r = see(&mut d, &dir, at(8, 40, 0), Some(&contracts), g);
        assert_eq!(r.state, BanDayState::Waiting);
        let t = ist_secs(at(9, 30, 0));
        assert_eq!(g.refuses(t, 4, FNO), Some(BanRefusal::ListUnknown));
        assert_eq!(g.refuses(t, 1, FNO), None);
        // The file arrives.
        std::fs::write(dir.join(ban_file_name(date())), list(&["SAIL"])).expect("write");
        let r = see(&mut d, &dir, at(8, 41, 0), Some(&contracts), g);
        assert_eq!(r.state, BanDayState::Listed);
        assert_eq!(r.banned.len(), 1);
        assert_eq!(r.banned[0].security_id, Some(2963));
        assert!(r.blocks_entries);
        assert_eq!(r.versions.len(), 1);
        assert_eq!(r.versions[0].raw_text, list(&["SAIL"]));
        assert_eq!(g.refuses(t, 2, FNO), Some(BanRefusal::Listed));
        assert_eq!(g.refuses(t, 4, FNO), None);
        // The same file again changes nothing, the record's time included.
        let again = see(&mut d, &dir, at(8, 42, 0), Some(&contracts), g);
        assert_eq!(again, r);
    }

    #[test]
    fn test_look_reports_missing_only_from_the_deadline_and_recovers() {
        let dir = temp_dir("deadline");
        let contracts = Arc::new(rows());
        let g = gate();
        let mut d = BanDay::open(&dir, date());
        see(&mut d, &dir, at(9, 9, 59), Some(&contracts), g);
        assert_eq!(d.warned, None);
        let r = see(&mut d, &dir, at(9, 10, 0), Some(&contracts), g);
        assert_eq!(r.state, BanDayState::Missing);
        assert_eq!(d.warned, Some(BanDayState::Missing));
        std::fs::write(dir.join(ban_file_name(date())), list(&["GNFC"])).expect("write");
        let r = see(&mut d, &dir, at(10, 0, 7), Some(&contracts), g);
        assert_eq!(r.state, BanDayState::Listed);
        assert_eq!(d.warned, None);
        // Late list: candles ending inside this minute keep the old answer.
        assert_eq!(
            g.refuses(ist_secs(at(10, 0, 59)), 2, FNO),
            Some(BanRefusal::ListUnknown)
        );
        assert_eq!(g.refuses(ist_secs(at(10, 1, 0)), 2, FNO), None);
    }

    #[test]
    fn test_look_without_contracts_is_not_usable() {
        let dir = temp_dir("nocontracts");
        let g = gate();
        let mut d = BanDay::open(&dir, date());
        std::fs::write(dir.join(ban_file_name(date())), list(&["SAIL"])).expect("write");
        let r = see(&mut d, &dir, at(8, 31, 0), None, g);
        assert_eq!(r.state, BanDayState::NoContracts);
        assert_eq!(
            g.refuses(ist_secs(at(9, 30, 0)), 2, FNO),
            Some(BanRefusal::ContractUnknown)
        );
        let contracts = Arc::new(rows());
        let r = see(&mut d, &dir, at(8, 32, 0), Some(&contracts), g);
        assert_eq!(r.state, BanDayState::Listed);
    }

    #[test]
    fn test_look_an_unknown_name_is_named_and_new_contracts_clear_it() {
        let dir = temp_dir("names");
        let contracts = Arc::new(rows());
        let g = gate();
        let mut d = BanDay::open(&dir, date());
        std::fs::write(dir.join(ban_file_name(date())), list(&["SAIL", "LTM"])).expect("write");
        let r = see(&mut d, &dir, at(8, 31, 0), Some(&contracts), g);
        assert_eq!(r.state, BanDayState::UnknownNames);
        assert_eq!(r.unknown_names, vec!["LTM".to_owned()]);
        let mut more = rows();
        more.push(row(6, "OPTSTK", "LTM", 20_261_229));
        let more = Arc::new(more);
        let r = see(&mut d, &dir, at(8, 32, 0), Some(&more), g);
        assert_eq!((r.state, r.banned.len()), (BanDayState::Listed, 2));
    }

    #[test]
    fn test_accept_keeps_a_valid_list_over_a_bad_file_and_every_valid_version() {
        let mut d = BanDay::new(date());
        d.accept(
            "<html>blocked</html>".to_owned(),
            ORIGIN_DOWNLOAD,
            at(8, 31, 0),
        );
        assert_eq!(d.state(at(8, 31, 0), true).0, BanDayState::Bad);
        d.accept(list(&["SAIL"]), ORIGIN_DOWNLOAD, at(8, 32, 0));
        assert_eq!(d.last_bad, None);
        d.accept(
            "<html>blocked</html>".to_owned(),
            ORIGIN_DOWNLOAD,
            at(9, 32, 0),
        );
        assert_eq!(d.now.as_ref().map(|a| a.banned.len()), Some(1));
        d.accept(list(&["SAIL", "GNFC"]), ORIGIN_DOWNLOAD, at(10, 32, 0));
        assert_eq!(d.versions.len(), 2, "the corrected file joins the first");
        assert_eq!(d.before.as_ref().map(|a| a.banned.len()), Some(1));
        assert_eq!(d.from_ist_secs, ist_secs(at(10, 33, 0)));
        // Corrected again inside the same minute: the 10:32 list never took
        // effect, so until 10:33 the answer stays the first list's.
        d.accept(list(&["GNFC"]), ORIGIN_DOWNLOAD, at(10, 32, 30));
        assert_eq!(
            d.before.as_ref().map(|a| a.text.clone()),
            Some(list(&["SAIL"]))
        );
        // Too close to the minute to be swapped in safely: the one after.
        d.accept(list(&["M&M"]), ORIGIN_DOWNLOAD, at(10, 40, 57));
        assert_eq!(d.from_ist_secs, ist_secs(at(10, 42, 0)));
        assert_eq!(
            d.before.as_ref().map(|a| a.text.clone()),
            Some(list(&["GNFC"]))
        );
        for i in 0..40 {
            d.accept(list(&[&format!("S{i}")]), ORIGIN_DOWNLOAD, at(11, 0, 0));
        }
        assert_eq!(d.versions.len(), MAX_VERSIONS);
        assert_eq!(d.versions[0].raw_text, list(&["SAIL"]), "the first is kept");
        assert_eq!(d.versions[MAX_VERSIONS - 1].raw_text, list(&["S39"]));
    }

    #[test]
    fn test_open_after_a_restart_uses_the_saved_list_at_once() {
        let dir = temp_dir("restart");
        let contracts = Arc::new(rows());
        let g = gate();
        let mut d = BanDay::open(&dir, date());
        d.note_fetch(Ok(list(&["SAIL"])), at(8, 31, 0));
        see(&mut d, &dir, at(8, 31, 0), Some(&contracts), g);
        // A new process, mid-session, with no file and no network.
        let g2 = gate();
        let mut d2 = BanDay::open(&dir, date());
        let r = see(&mut d2, &dir, at(11, 0, 5), Some(&contracts), g2);
        assert_eq!((r.state, r.versions.len()), (BanDayState::Listed, 1));
        assert_eq!(
            g2.refuses(ist_secs(at(11, 0, 6)), 2, FNO),
            Some(BanRefusal::Listed)
        );
        // Another day's or a damaged record is not used.
        let next = date().succ_opt().expect("next");
        assert!(BanDay::open(&dir, next).now.is_none());
        std::fs::write(dir.join(ban_record_file_name(date())), b"{").expect("write");
        assert!(BanDay::open(&dir, date()).now.is_none());
    }

    /// Regression (2026-12-24): a file with the text the other origin had
    /// already given was not in the record, so after a restart it was taken
    /// for a new one and replaced the list corrected since.
    #[test]
    fn test_regression_open_never_puts_an_old_file_back_over_a_corrected_list() {
        let (a, b) = (list(&["SAIL"]), list(&["SAIL", "GNFC"]));
        let contracts = Arc::new(rows());
        // The download corrected, the hand-placed file unchanged.
        let dir = temp_dir("corrected");
        let mut d = BanDay::open(&dir, date());
        d.note_fetch(Ok(a.clone()), at(8, 31, 0));
        std::fs::write(dir.join(ban_file_name(date())), &a).expect("write");
        see(&mut d, &dir, at(8, 32, 0), Some(&contracts), gate());
        assert_eq!(d.now.as_ref().map(|n| n.text.clone()), Some(a.clone()));
        let origins: Vec<&str> = d.versions.iter().map(|v| v.origin.as_str()).collect();
        assert_eq!(origins, [ORIGIN_LOCAL, ORIGIN_DOWNLOAD], "in force last");
        d.note_fetch(Ok(b.clone()), at(9, 32, 0));
        see(&mut d, &dir, at(9, 32, 0), Some(&contracts), gate());
        let mut d = BanDay::open(&dir, date());
        let r = see(&mut d, &dir, at(11, 0, 0), Some(&contracts), gate());
        assert_eq!(d.now.as_ref().map(|n| n.text.clone()), Some(b.clone()));
        assert_eq!(r.banned.len(), 2);
        // The other way round: the hand-placed file corrected, the download
        // unchanged.
        let dir = temp_dir("corrected-local");
        let mut d = BanDay::open(&dir, date());
        std::fs::write(dir.join(ban_file_name(date())), &a).expect("write");
        see(&mut d, &dir, at(8, 31, 0), Some(&contracts), gate());
        d.note_fetch(Ok(a.clone()), at(8, 32, 0));
        std::fs::write(dir.join(ban_file_name(date())), &b).expect("write");
        see(&mut d, &dir, at(9, 0, 0), Some(&contracts), gate());
        let mut d = BanDay::open(&dir, date());
        d.note_fetch(Ok(a), at(11, 0, 0));
        see(&mut d, &dir, at(11, 0, 0), Some(&contracts), gate());
        assert_eq!(d.now.as_ref().map(|n| n.text.clone()), Some(b));
    }

    /// A long day of corrections pushes out neither the first file nor what
    /// the other origin gave last.
    #[test]
    fn test_accept_keeps_the_newest_file_of_each_origin_when_the_record_is_full() {
        let mut d = BanDay::new(date());
        d.accept(list(&["SAIL"]), ORIGIN_DOWNLOAD, at(8, 31, 0));
        d.accept(list(&["GNFC"]), ORIGIN_LOCAL, at(8, 32, 0));
        for i in 0..40 {
            d.accept(list(&[&format!("S{i}")]), ORIGIN_DOWNLOAD, at(9, 0, 0));
        }
        let kept: Vec<&str> = d.versions.iter().map(|v| v.raw_text.as_str()).collect();
        assert_eq!(kept.len(), MAX_VERSIONS);
        assert_eq!(kept[..2], [list(&["SAIL"]), list(&["GNFC"])]);
        assert_eq!(kept[MAX_VERSIONS - 1], list(&["S39"]));
    }

    #[test]
    fn test_note_fetch_backs_off_then_rechecks_hourly() {
        let mut d = BanDay::new(date());
        let t0 = at(8, 31, 0);
        assert!(d.fetch_due(t0));
        let mut waits = Vec::new();
        for _ in 0..7 {
            d.note_fetch(Err("HTTP 404".to_owned()), t0);
            waits.push(d.next_fetch_secs - ist_secs(t0));
        }
        assert_eq!(waits, vec![60, 120, 240, 480, 600, 600, 600]);
        let (state, why) = d.state(t0, true);
        assert_eq!(state, BanDayState::Waiting, "a failed download is no file");
        assert!(why.contains("404"), "{why}");
        d.note_fetch(Ok(list(&["SAIL"])), t0);
        assert_eq!(d.next_fetch_secs - ist_secs(t0), FETCH_RECHECK_SECS);
        assert!(!d.fetch_due(t0));
        // A later failure does not take the valid list away.
        d.note_fetch(Err("timeout".to_owned()), at(9, 40, 0));
        assert!(d.now.is_some() && d.last_bad.is_none());
    }

    /// The wait after a download is about that download, never about a file put
    /// on the server by hand.
    #[test]
    fn test_note_fetch_does_not_mix_up_the_hand_placed_file() {
        let wait = |d: &BanDay, t| d.next_fetch_secs - ist_secs(t);
        let mut d = BanDay::new(date());
        d.note_fetch(Ok(list(&["SAIL"])), at(8, 31, 0));
        d.accept("not a list".to_owned(), ORIGIN_LOCAL, at(8, 31, 0));
        assert!(d.last_bad.is_some());
        d.note_fetch(Ok(list(&["SAIL"])), at(9, 31, 0));
        assert_eq!(wait(&d, at(9, 31, 0)), FETCH_RECHECK_SECS);
        // The other way round: a bad download stays one, whatever else is good.
        let mut d = BanDay::new(date());
        d.note_fetch(Ok("not a list".to_owned()), at(8, 31, 0));
        d.accept(list(&["SAIL"]), ORIGIN_LOCAL, at(8, 31, 0));
        assert!(d.last_bad.is_none());
        d.note_fetch(Ok("not a list".to_owned()), at(8, 32, 0));
        assert_eq!(wait(&d, at(8, 32, 0)), 2 * FETCH_RETRY_BASE_SECS);
    }

    #[test]
    fn test_read_capped_shows_a_longer_file_as_longer() {
        let dir = temp_dir("capped");
        let p = dir.join("f");
        assert_eq!(read_capped(&p, 4), None);
        std::fs::write(&p, b"123456").expect("write");
        assert_eq!(read_capped(&p, 4).map(|b| b.len()), Some(5));
        // So an over-long hand-placed file is refused, not read as absent.
        let mut d = BanDay::new(date());
        let long = "x".repeat(MAX_BAN_FILE_BYTES + 1);
        d.accept(long, ORIGIN_LOCAL, at(8, 31, 0));
        assert_eq!(d.state(at(8, 31, 0), false).0, BanDayState::Bad);
    }

    #[tokio::test]
    async fn test_download_reads_the_dated_file_name() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}/ban/", listener.local_addr().expect("addr"));
        let body = list(&["SAIL"]);
        let reply = body.clone();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 4_096];
            let n = s.read(&mut buf).await.expect("read");
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            s.write_all(head.as_bytes()).await.expect("write");
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        // The production client is https only; a plain one stands in here.
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let got = download(&client, &base, date()).await;
        assert_eq!(got, Ok(body));
        let request = server.await.expect("server");
        assert!(
            request.starts_with("GET /ban/fo_secban_24122026.csv "),
            "{request}"
        );
    }
}
