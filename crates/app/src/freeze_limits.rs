//! The exchange freeze quantity on the PAPER order path
//! (`[freeze_limits]`, OFF by default): reads the operator's freeze files once
//! a day, installs the day's limits on the order runtime's OMS, refuses a new
//! entry no single order may carry, and cuts a bigger exit into whole lots.
//!
//! The rules and the file formats are pure code in
//! `tickvault_trading::oms::freeze`; this module is the files, the clock and
//! the wording of a refusal.
//!
//! # Where the numbers come from
//!
//! Only from files the operator puts in `freeze_files_dir`. Nothing is
//! downloaded: the exit-order lockout rule keeps freeze quantities as operator
//! input, and an automatic fetch needs a dated owner decision first. A file
//! that is broken, or holds under 80% of the rows of the file before it, is
//! skipped and named in the log, and the last good one is used.
//!
//! # Unknown never guesses
//!
//! Until the day's limits are loaded, and for any contract with no limit, a
//! new F&O entry is refused (`refused:freeze_limit_unknown`). An exit always
//! goes out: cut when the limit is known, as one order when it is not.
//!
//! # Complexity
//!
//! The load is O(files + rows + contracts), once a day on the blocking pool.
//! Per paper order: one hash probe, O(1), and O(pieces) for a cut exit. The
//! 1 s tick is O(1). Nothing runs per market tick.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Datelike, NaiveDate};
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::freeze_limits_config::FreezeLimitsConfig;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::oms::freeze::{
    BuildReport, ContractRef, FreezeBook, FreezeTable, entry_refusal, parse_dated_table,
    parse_qtyfreeze_csv,
};
use tickvault_trading::oms::{OmsError, OrderManagementSystem, PlaceOrderRequest};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::dhan_contract_universe::ContractRow;
use crate::live_fill::chain::PaperExecution;

const SECS_PER_DAY: i64 = 86_400;
/// Seconds between load attempts until one succeeds.
const LOAD_RETRY_SECS: i64 = 60;
/// 09:00 IST: a day with no limits is reported from here on, once. Earlier the
/// day's contract list may simply not be written yet.
const REPORT_FROM_SECS_OF_DAY_IST: i64 = 9 * 3_600;
/// A limit that differs from the one this many days ago is reported.
const CHANGE_LOOKBACK_DAYS: u64 = 7;
/// Newest files of each kind read.
const FILES_PER_KIND_MAX: usize = 10;
/// A bigger file is not a freeze file.
const FILE_BYTES_MAX: u64 = 4 * 1024 * 1024;
/// A `qtyfreeze` file with under this share of the rows of the one before it
/// is read as cut short.
const MIN_ROWS_PERCENT: usize = 80;
const CSV_PREFIX: &str = "qtyfreeze-";
const CSV_SUFFIX: &str = ".csv";
const TABLE_PREFIX: &str = "dated-";
const TABLE_SUFFIX: &str = ".tsv";

/// What one load used and found.
#[derive(Debug, Default)]
struct LoadReport {
    used: Vec<String>,
    /// `name: why` for every file not used.
    skipped: Vec<String>,
    /// `newest_daily` is missing or more than `freeze_max_age_days` back.
    stale: bool,
    newest: NaiveDate,
    /// The newest `qtyfreeze` file used. Only it lists every symbol: a dated
    /// table holds changes, so a fresh row there says nothing about the rest.
    newest_daily: Option<NaiveDate>,
    changed: Vec<String>,
    conflicts: usize,
    build: BuildReport,
}

type LoadResult = Result<(FreezeBook, LoadReport), String>;

/// Loads the day's limits off the runtime and installs them. Owned by the
/// order runtime; does nothing at all while the switch is off.
pub(crate) struct FreezeLoader {
    /// `None` while the feature is off.
    cfg: Option<FreezeLimitsConfig>,
    day: NaiveDate,
    loaded: bool,
    failure_logged: bool,
    next_try_utc_secs: i64,
    job: Option<JoinHandle<(NaiveDate, LoadResult)>>,
}

impl FreezeLoader {
    /// Reads the switch. When on, installs an empty book at once, so no entry
    /// can go out before the first load.
    pub(crate) fn start(
        cfg: &FreezeLimitsConfig,
        oms: &mut OrderManagementSystem,
        now_utc_secs: i64,
    ) -> Self {
        let (day, _) = ist_clock(now_utc_secs);
        if cfg.enabled {
            oms.set_freeze_book(Arc::new(FreezeBook::empty(day)));
        }
        Self {
            cfg: cfg.enabled.then(|| cfg.clone()),
            day,
            loaded: false,
            failure_logged: false,
            next_try_utc_secs: i64::MIN,
            job: None,
        }
    }

    /// One call per second: starts a load when one is due, installs a finished
    /// one, and drops yesterday's limits at IST midnight. Never waits for the
    /// files. O(1).
    pub(crate) async fn tick(
        &mut self,
        oms: &mut OrderManagementSystem,
        calendar: &TradingCalendar,
        now_utc_secs: i64,
    ) {
        if self.cfg.is_none() {
            return;
        }
        let (today, secs_of_day) = ist_clock(now_utc_secs);
        if today != self.day {
            self.day = today;
            self.loaded = false;
            self.failure_logged = false;
            self.next_try_utc_secs = i64::MIN;
            oms.set_freeze_book(Arc::new(FreezeBook::empty(today)));
        }
        if self.job.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(job) = self.job.take()
        {
            match job.await {
                // Started before midnight: today's load starts below.
                Ok((day, _)) if day != today => {}
                Ok((_, Ok((book, report)))) => {
                    log_loaded(book.day(), &report);
                    oms.set_freeze_book(Arc::new(book));
                    self.loaded = true;
                }
                Ok((_, Err(why))) => self.note_failure(&why, secs_of_day, calendar),
                Err(err) => self.note_failure(&err.to_string(), secs_of_day, calendar),
            }
        }
        if !self.loaded
            && self.job.is_none()
            && now_utc_secs >= self.next_try_utc_secs
            && let Some(cfg) = self.cfg.as_ref()
        {
            self.next_try_utc_secs = now_utc_secs.saturating_add(LOAD_RETRY_SECS);
            let dir = PathBuf::from(&cfg.freeze_files_dir);
            let max_age_days = cfg.freeze_max_age_days;
            self.job = Some(tokio::task::spawn_blocking(move || {
                (today, load_day(&dir, today, max_age_days))
            }));
        }
    }

    /// Reports a session day with no limits once, from 09:00 IST on. A
    /// weekend or holiday has no contract list and no order, so it is silent.
    fn note_failure(&mut self, why: &str, secs_of_day: i64, calendar: &TradingCalendar) {
        if self.failure_logged
            || secs_of_day < REPORT_FROM_SECS_OF_DAY_IST
            || !calendar.is_session_day(self.day)
        {
            return;
        }
        self.failure_logged = true;
        error!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "freeze_limits_not_loaded",
            day = %self.day,
            why,
            "ORDER-READY-01: today's exchange freeze limits could not be loaded; new F&O paper \
             entries are refused until they are, exits still go out (tried again every minute)"
        );
    }
}

/// The IST date and second of day at `now_utc_secs`. O(1).
fn ist_clock(now_utc_secs: i64) -> (NaiveDate, i64) {
    let ist = now_utc_secs.saturating_add(IST_UTC_OFFSET_SECONDS_I64);
    let day = chrono::DateTime::from_timestamp(ist, 0)
        .map(|t| t.date_naive())
        .unwrap_or_default();
    (day, ist.rem_euclid(SECS_PER_DAY))
}

/// The first session named in `qtyfreeze-YYYY-MM-DD.csv`.
fn csv_day(name: &str) -> Option<NaiveDate> {
    let date = name.strip_prefix(CSV_PREFIX)?.strip_suffix(CSV_SUFFIX)?;
    NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
}

fn is_dated_table(name: &str) -> bool {
    name.starts_with(TABLE_PREFIX) && name.ends_with(TABLE_SUFFIX)
}

/// Reads the folder and the day's contract list and builds the day's book.
/// Blocking; O(files + rows + contracts).
fn load_day(dir: &Path, today: NaiveDate, max_age_days: u32) -> LoadResult {
    let (files, skipped) = read_files(dir)?;
    let contracts = crate::dhan_contract_universe::read_contract_artifact(&today.to_string())
        .map_err(|e| format!("the day's contract list: {e:#}"))?;
    assemble(&files, skipped, &contracts, today, max_age_days)
}

/// The newest files of each kind as `(name, text)`, and why others were left
/// out. A name that is neither kind is ignored.
fn read_files(dir: &Path) -> Result<(Vec<(String, String)>, Vec<String>), String> {
    let at = |e: std::io::Error| format!("{}: {e}", dir.display());
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(at)? {
        names.push(
            entry
                .map_err(at)?
                .file_name()
                .to_string_lossy()
                .into_owned(),
        );
    }
    // Dated names, so the end of the sorted list is the newest.
    names.sort_unstable();
    let newest = |keep: fn(&str) -> bool| {
        let kind: Vec<&String> = names.iter().filter(|n| keep(n)).collect();
        let from = kind.len().saturating_sub(FILES_PER_KIND_MAX);
        kind[from..].to_vec()
    };
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for name in newest(|n| csv_day(n).is_some())
        .into_iter()
        .chain(newest(is_dated_table))
    {
        let path = dir.join(name);
        let read = std::fs::metadata(&path).and_then(|m| {
            if m.len() > FILE_BYTES_MAX {
                return Err(std::io::Error::other("too big for a freeze file"));
            }
            std::fs::read_to_string(&path)
        });
        match read {
            Ok(text) => files.push((name.clone(), text)),
            Err(e) => skipped.push(format!("{name}: {e}")),
        }
    }
    Ok((files, skipped))
}

/// The pure half of the load: file texts and contracts in, the book out.
fn assemble(
    files: &[(String, String)],
    skipped: Vec<String>,
    contracts: &[ContractRow],
    today: NaiveDate,
    max_age_days: u32,
) -> LoadResult {
    let mut report = LoadReport {
        skipped,
        ..LoadReport::default()
    };
    let mut rows = Vec::new();
    let mut dailies: Vec<(NaiveDate, &str, &str)> = Vec::new();
    for (name, text) in files {
        if let Some(day) = csv_day(name) {
            dailies.push((day, name.as_str(), text.as_str()));
            continue;
        }
        match parse_dated_table(text) {
            Ok(r) => {
                rows.extend(r);
                report.used.push(name.clone());
            }
            Err(why) => report.skipped.push(format!("{name}: {why}")),
        }
    }
    dailies.sort_unstable();
    let mut rows_before = 0_usize;
    for (day, name, text) in dailies {
        match parse_qtyfreeze_csv(text, day) {
            Ok(r) if r.len() * 100 < rows_before * MIN_ROWS_PERCENT => {
                report.skipped.push(format!(
                    "{name}: {} rows, the file before had {rows_before}",
                    r.len()
                ))
            }
            Ok(r) => {
                rows_before = r.len();
                rows.extend(r);
                report.used.push(name.to_owned());
                if day <= today {
                    report.newest_daily = Some(day);
                }
            }
            Err(why) => report.skipped.push(format!("{name}: {why}")),
        }
    }
    if rows.is_empty() {
        return Err(format!(
            "no usable freeze file ({})",
            report.skipped.join("; ")
        ));
    }
    let table = FreezeTable::from_rows(rows);
    report.newest = table
        .newest_from(today)
        .ok_or("every limit on file starts after today")?;
    report.stale = report
        .newest_daily
        .is_none_or(|day| (today - day).num_days() > i64::from(max_age_days));
    if report.newest_daily.is_none() {
        report.skipped.push(format!(
            "no usable {CSV_PREFIX}<date>{CSV_SUFFIX}: the {TABLE_PREFIX} files list only changes"
        ));
    }
    report.conflicts = table.conflicts();
    if let Some(earlier) = today.checked_sub_days(chrono::Days::new(CHANGE_LOOKBACK_DAYS)) {
        report.changed = table.changes_between(earlier, today);
    }
    let today_ymd =
        u32::try_from(today.year()).unwrap_or(0) * 10_000 + today.month() * 100 + today.day();
    let (book, build) = FreezeBook::build(
        &table,
        today,
        contracts
            .iter()
            .filter(|c| c.e >= today_ymd)
            .filter_map(|c| {
                Some(ContractRef {
                    security_id: c.i,
                    segment: match c.x.as_str() {
                        "NSE" => ExchangeSegment::NseFno,
                        "BSE" => ExchangeSegment::BseFno,
                        _ => return None,
                    },
                    symbol: &c.u,
                    lot_size: c.z,
                })
            }),
    );
    if build.contracts == 0 {
        return Err("the day's contract list holds no live F&O contract".to_owned());
    }
    report.build = build;
    Ok((book, report))
}

/// One line for the day, a warning when anything needs the operator.
fn log_loaded(day: NaiveDate, r: &LoadReport) {
    info!(
        %day,
        newest_limit = %r.newest,
        newest_full_file = ?r.newest_daily,
        files = ?r.used,
        contracts = r.build.contracts,
        with_limit = r.build.covered,
        changed_this_week = ?r.changed,
        "exchange freeze limits loaded (paper order path)"
    );
    if r.stale
        || !r.skipped.is_empty()
        || r.conflicts > 0
        || r.build.unknown_total > 0
        || !r.build.lot_above_freeze.is_empty()
    {
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "freeze_limits_incomplete",
            %day,
            newest_limit = %r.newest,
            newest_full_file = ?r.newest_daily,
            stale = r.stale,
            files_skipped = ?r.skipped,
            conflicting_dates = r.conflicts,
            symbols_without_limit = r.build.unknown_total,
            first_without_limit = ?r.build.unknown_symbols,
            lot_above_freeze = ?r.build.lot_above_freeze,
            "exchange freeze limits are old or incomplete; a new paper entry in a symbol \
             without a limit is refused, exits still go out"
        );
    }
}

/// What the day's freeze files hold, for the morning check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FreezeMorning {
    /// The date of the newest file that lists every symbol; without one, of
    /// the newest limit.
    pub newest_limit: NaiveDate,
    /// That file is missing or more than `freeze_max_age_days` back.
    pub stale: bool,
    pub contracts: usize,
    pub with_limit: usize,
    /// Underlyings with no limit.
    pub names_without: usize,
    /// Files not used, and names whose one lot is above their limit.
    pub problems: Vec<String>,
}

/// Reads the freeze files as the order path would, whether or not its switch
/// is on, and changes nothing. Blocking; O(files + rows + contracts).
///
/// # Errors
/// No usable freeze file, or no contract list of `today`.
pub(crate) fn freeze_morning(
    cfg: &FreezeLimitsConfig,
    today: NaiveDate,
) -> Result<FreezeMorning, String> {
    load_day(
        Path::new(&cfg.freeze_files_dir),
        today,
        cfg.freeze_max_age_days,
    )
    .map(|(_, r)| morning_of(r))
}

fn morning_of(r: LoadReport) -> FreezeMorning {
    let mut problems = r.skipped;
    problems.extend(
        r.build
            .lot_above_freeze
            .iter()
            .map(|name| format!("{name}: one lot is above the limit")),
    );
    FreezeMorning {
        newest_limit: r.newest_daily.unwrap_or(r.newest),
        stale: r.stale,
        contracts: r.build.contracts,
        with_limit: r.build.covered,
        names_without: r.build.unknown_total,
        problems,
    }
}

/// Why a NEW ENTRY may not go out, as its Reject row's reason: no single order
/// may carry it, or the orders left are kept for exits and cancels. `None`
/// while the feature is off. Callers never ask it for an exit. O(1).
pub(crate) fn entry_block(
    oms: &mut OrderManagementSystem,
    x: &PaperExecution,
    exit_reserve: u32,
) -> Option<String> {
    let limit = oms.freeze_book()?.limit(x.security_id, x.segment);
    if let Some(why) = entry_refusal(limit, x.qty, i64::from(x.lot_size)) {
        return Some(format!("refused:{why}"));
    }
    let left = oms.order_budget_left();
    (left <= exit_reserve)
        .then(|| format!("refused:orders_kept_for_exits;left={left};kept={exit_reserve}"))
}

/// Places `request` as one paper order, or as one per piece when the exchange
/// would refuse it whole. The ids, in piece order. O(pieces).
///
/// # Errors
/// As `OrderManagementSystem::place_order`; a cut order is all or nothing.
pub(crate) async fn place_in_pieces(
    oms: &mut OrderManagementSystem,
    request: PlaceOrderRequest,
) -> Result<Vec<String>, OmsError> {
    if oms.needs_pieces(&request) {
        return oms.place_paper_in_pieces(&request);
    }
    oms.place_order(request).await.map(|id| vec![id])
}

/// The part of `x` its piece number `index` (from 0) of `total` carries: its
/// own `units`, as much of the fill still to book as fits, and a note on its
/// rows (`piece=2/3;units=1755`). Every row keeps the whole order's quantity.
/// O(1) plus one clone.
pub(crate) fn piece_of(
    x: &PaperExecution,
    index: usize,
    total: usize,
    units: i64,
    fill_left: i64,
) -> PaperExecution {
    let mut piece = x.clone();
    piece.qty = units;
    piece.filled_qty = fill_left.max(0).min(units);
    let note = format!("piece={}/{total};units={units}", index + 1);
    piece.base.reason = Some(match x.base.reason.as_deref() {
        Some(r) if !r.is_empty() => format!("{r};{note}"),
        _ => note,
    });
    piece
}

#[cfg(test)]
#[path = "freeze_limits_tests.rs"]
mod tests;
