//! The daily job: find the two mornings, compare them, save, publish.
//!
//! One background task ([`spawn`]), off the price path and apart from the
//! instrument build, so nothing here can delay the live feed. On a session
//! day it looks every [`POLL_SECS`] at the files below and works again only
//! when one of them changed; the work itself runs on a blocking thread.
//!
//! | File in `data/instrument-cache/` | Used for |
//! |---|---|
//! | `dhan-contracts-<date>.json` of today and of the last session | contracts |
//! | `dhan-fno-underlyings-<date>.json`, `dhan-nse-mapping-<date>.json`, same two days | shares |
//! | `corporate_actions.ref`, put there by hand | known ex-dates |
//! | `overnight-cleared-<date>.txt`, written by hand, one name a line | names a person cleared |
//!
//! The last SESSION's files are used, never a weekend's: a file downloaded on
//! a Sunday may already hold Monday's changes, and comparing with it would
//! show nothing. The same goes for the hour: the instrument build runs again
//! at every restart, the planned evening ones included, and writes over the
//! day's files with whatever the vendor serves by then. So each day's files
//! are kept as last written BEFORE 15:30 IST of that day, as hard links in
//! `overnight-morning/` (no second copy unless the original is rewritten), and
//! only those are ever compared. A day whose only file was written later has
//! none. When the last session's file is missing the newest older one
//! (at most a week back) is used and the record says so. With none, or with a
//! file that is not whole, the day is `not_compared` and every name counts as
//! unchecked.
//!
//! Just after the open the price check asks our own `ticks` table two
//! questions about the F&O shares: our last price of the last session, and
//! the previous close and open the broker sends today. A previous close that
//! is not our last price means the broker rescaled it; a far-off open means a
//! jump nothing else explains.
//!
//! The result is `dhan-overnight-<date>.json`, written whole or not at all,
//! copied to the cold bucket with the contract files by the snapshot pass
//! after each instrument build (a record that changed since gets a second,
//! content-named copy at the next pass), and swept locally only after that
//! copy is verified. Changes are logged at `warn!`; nothing here pages.
//!
//! The file also holds the prices the check read, and a restart the same day
//! goes on with them: the ticks behind them may have left the box by then.
//!
//! Cost: a few dozen file stats a look; on a change, O(contracts) for two
//! files of about 136,000 rows. The two queries are bounded in time window,
//! ids and rows, and run once a day.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta, Timelike};
use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::overnight_changes::{
    Change, ChangeKind, ComingExDate, MAX_OVERNIGHT_RECORD_BYTES, NameChange,
    OVERNIGHT_RECORD_SCHEMA, OvernightCheckConfig, OvernightRecord, OvernightState, SideState,
    overnight_record_file_name, parse_overnight_record,
};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::corporate_actions::{
    ActionKind, ActionList, MAX_ACTION_FILE_BYTES, parse_action_list,
};
use tracing::{info, warn};

use super::compare::{Share, comparable, compare, compare_shares, digest, is_test_name, normalise};
use super::{OvernightGate, OvernightTable, Verdicts, build_table};
use crate::dhan_contract_universe::ContractRow;

/// How often the job looks on a session day, and on any other day.
pub const POLL_SECS: u64 = 30;
const IDLE_POLL_SECS: u64 = 600;
/// 09:10 IST: a day still not compared is reported from here on.
const DEADLINE_SECS_OF_DAY_IST: u32 = 9 * 3_600 + 10 * 60;
/// How far back an older file is looked for: how long they are kept here.
const LOOK_BACK_DAYS: i64 = crate::dhan_universe::ARTIFACT_RETENTION_DAYS;
/// Longer files are not ours (a contract file is about 12 MB).
const MAX_INPUT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_CLEARED_BYTES: u64 = 64 * 1024;
/// The hand-placed list of corporate actions.
const ACTION_FILE: &str = "corporate_actions.ref";
/// Where each day's files are kept as they were before that day's close.
const KEPT_DIR: &str = "overnight-morning";
/// 15:30 IST: a day's file written from here on may hold the next session's
/// contracts. (That the vendor never serves them earlier is assumed.)
const KEPT_BEFORE_SECS_OF_DAY_IST: u32 = 15 * 3_600 + 30 * 60;
/// An ex-date list read longer ago than this may miss new events.
const ACTION_LIST_MAX_AGE_DAYS: i64 = 8;
/// How many sessions ahead ex-dates are shown.
const COMING_SESSIONS: usize = 3;
/// So many changed names, and at least this share of all, is market-wide.
const MARKET_WIDE_MIN_NAMES: usize = 10;
const MARKET_WIDE_ONE_IN: usize = 5;
/// Names written to one log line.
const LOGGED_NAMES: usize = 40;

/// 09:15 IST.
const OPEN_SECS: u32 = 33_300;
/// How long after the open the price check first asks, and the window of
/// today's rows it reads.
const PRICE_CHECK_AFTER_OPEN_SECS: u32 = 60;
const PRICE_WINDOW_SECS: u32 = 15 * 60;
/// The end of an ordinary session, where our last price is looked for:
/// 14:30 to 16:00 IST.
const LAST_PRICE_FROM_SECS: u32 = 52_200;
const LAST_PRICE_TO_SECS: u32 = 57_600;
const PRICE_RETRY_SECS: i64 = 60;
const PRICE_ATTEMPTS: u32 = 10;
const PRICE_QUERY_TIMEOUT_SECS: u64 = 20;
/// Shares asked about in one query (the F&O list is about 220).
const MAX_PRICE_IDS: usize = 500;

/// Gauge: names changed today. Local `/metrics` only.
const CHANGED_GAUGE: &str = "tv_overnight_names_changed";
/// Gauge: 1 while today was compared, else 0. Local `/metrics` only.
const COMPARED_GAUGE: &str = "tv_overnight_compared";

const DATE_FORMAT: &str = "%Y-%m-%d";
const TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

/// What the price check read for one share.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
struct PriceLine {
    id: u64,
    /// Our own last price of the last session.
    ours: Option<f64>,
    /// The previous close the broker sends today.
    close: Option<f64>,
    /// Today's opening price.
    open: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
enum Prices {
    Off,
    Pending,
    Missing,
    Ready(Vec<PriceLine>),
}

impl Prices {
    const fn state(&self) -> SideState {
        match self {
            Self::Off => SideState::Off,
            Self::Pending => SideState::Pending,
            Self::Missing => SideState::Missing,
            Self::Ready(_) => SideState::Ready,
        }
    }
}

/// Everything one evaluation reads.
struct Inputs<'a> {
    /// The hand-written files.
    dir: &'a Path,
    /// The contract and share files, as kept before each day's close.
    kept: &'a Path,
    date: NaiveDate,
    is_session: &'a dyn Fn(NaiveDate) -> bool,
    cfg: &'a OvernightCheckConfig,
    prices: &'a Prices,
    now: NaiveDateTime,
}

fn text(date: NaiveDate) -> String {
    date.format(DATE_FORMAT).to_string()
}

fn ymd(date: NaiveDate) -> u32 {
    u32::try_from(date.year())
        .unwrap_or(0)
        .saturating_mul(10_000)
        .saturating_add(date.month() * 100 + date.day())
}

/// The file names are spelled by their writers; only the folder is ours.
fn in_dir(dir: &Path, written_as: &Path) -> PathBuf {
    written_as
        .file_name()
        .map_or_else(|| dir.to_path_buf(), |n| dir.join(n))
}

fn contracts_path(dir: &Path, date: NaiveDate) -> PathBuf {
    in_dir(
        dir,
        &crate::dhan_contract_universe::contract_artifact_path(&text(date)),
    )
}

/// The F&O share list, then the wider one.
fn share_paths(dir: &Path, date: NaiveDate) -> [PathBuf; 2] {
    let d = text(date);
    [
        in_dir(dir, &crate::dhan_universe::fno_underlying_artifact_path(&d)),
        in_dir(dir, &crate::dhan_universe::mapping_artifact_path(&d)),
    ]
}

fn cleared_path(dir: &Path, date: NaiveDate) -> PathBuf {
    dir.join(format!("overnight-cleared-{}.txt", text(date)))
}

/// Reads a file of at most `cap` bytes; `None` when missing, unreadable or
/// longer.
fn read_capped(path: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= cap).then_some(bytes)
}

fn read_contracts(dir: &Path, date: NaiveDate) -> Option<Vec<ContractRow>> {
    serde_json::from_slice(&read_capped(&contracts_path(dir, date), MAX_INPUT_BYTES)?).ok()
}

#[derive(serde::Deserialize)]
struct ShareFile {
    mappings: Vec<ShareRow>,
}

#[derive(serde::Deserialize)]
struct ShareRow {
    symbol: String,
    #[serde(default)]
    isin: String,
    security_id: u64,
    exchange_segment: u8,
}

/// The NSE shares of a list, one row per id (the wider list repeats a share
/// once per index it belongs to). NSE's dummy names (`011NSETEST`, circular
/// CMTR67144) are left out: they never trade.
fn read_shares(path: &Path) -> Option<Vec<Share>> {
    let file: ShareFile = serde_json::from_slice(&read_capped(path, MAX_INPUT_BYTES)?).ok()?;
    let mut by_id: BTreeMap<u64, Share> = BTreeMap::new();
    for m in file.mappings {
        if m.exchange_segment == ExchangeSegment::NseEquity.binary_code()
            && m.security_id != 0
            && !is_test_name(&m.symbol)
        {
            by_id.entry(m.security_id).or_insert_with(|| Share {
                id: m.security_id,
                symbol: normalise(&m.symbol),
                isin: normalise(&m.isin),
            });
        }
    }
    Some(by_id.into_values().collect())
}

fn read_cleared(dir: &Path, date: NaiveDate) -> BTreeSet<String> {
    let bytes = read_capped(&cleared_path(dir, date), MAX_CLEARED_BYTES).unwrap_or_default();
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(|l| normalise(l.split('#').next().unwrap_or_default()))
        .filter(|l| !l.is_empty())
        .collect()
}

/// The session days before `date`, newest first, as far back as files are kept.
fn earlier_sessions(date: NaiveDate, is_session: &dyn Fn(NaiveDate) -> bool) -> Vec<NaiveDate> {
    (1..=LOOK_BACK_DAYS)
        .filter_map(|n| date.checked_sub_signed(TimeDelta::days(n)))
        .filter(|d| is_session(*d))
        .collect()
}

/// The last of the `COMING_SESSIONS` sessions after `date`.
fn coming_until(date: NaiveDate, is_session: &dyn Fn(NaiveDate) -> bool) -> NaiveDate {
    (1..=14)
        .filter_map(|n| date.checked_add_signed(TimeDelta::days(n)))
        .filter(|d| is_session(*d))
        .take(COMING_SESSIONS)
        .last()
        .unwrap_or(date)
}

fn usable(v: Option<f64>) -> Option<f64> {
    v.filter(|p| p.is_finite() && *p > 0.0)
}

/// Whether `price` sits more than `limit_bps` away from `from`.
fn far(price: f64, from: f64, limit_bps: u32) -> bool {
    (price - from).abs() * 10_000.0 > from * f64::from(limit_bps)
}

/// What the prices of one share say; `None` when a price is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PriceVerdict {
    /// The broker's previous close is not our last price.
    rescaled: bool,
    /// The open is far from the broker's previous close.
    jumped: bool,
}

fn judge(l: &PriceLine, cfg: &OvernightCheckConfig) -> Option<PriceVerdict> {
    let (ours, close, open) = (usable(l.ours)?, usable(l.close)?, usable(l.open)?);
    Some(PriceVerdict {
        rescaled: far(close, ours, cfg.price_basis_limit_bps),
        jumped: far(open, close, cfg.price_jump_limit_bps),
    })
}

/// The changes of every name, gathered from all sources.
type Changes = BTreeMap<String, Vec<Change>>;

fn merge(into: &mut Changes, from: Changes) {
    for (name, changes) in from {
        let held = into.entry(name).or_default();
        for c in changes {
            // The two share lists usually say the same thing twice.
            if !held.contains(&c) {
                held.push(c);
            }
        }
    }
}

/// The ex-date list's part: events in force today, events coming up.
struct ExDates {
    state: SideState,
    detail: Option<String>,
    today: Changes,
    coming: Vec<ComingExDate>,
}

fn ex_dates(
    at: &Inputs<'_>,
    last_session: NaiveDate,
    shares: &[Share],
    names: &BTreeSet<String>,
) -> ExDates {
    let mut out = ExDates {
        state: SideState::Missing,
        detail: None,
        today: Changes::new(),
        coming: Vec::new(),
    };
    let Some(bytes) = read_capped(&at.dir.join(ACTION_FILE), MAX_ACTION_FILE_BYTES) else {
        return out;
    };
    let list: ActionList = match parse_action_list(&bytes) {
        Ok(l) => l,
        Err(e) => {
            out.state = SideState::Refused;
            out.detail = Some(format!("the ex-date list was refused: {e}"));
            return out;
        }
    };
    let age = at.date.signed_duration_since(list.fetched).num_days();
    out.state = if (0..=ACTION_LIST_MAX_AGE_DAYS).contains(&age) {
        SideState::Ready
    } else {
        SideState::Stale
    };
    let by_isin: HashMap<&str, &str> = shares
        .iter()
        .filter(|s| !s.isin.is_empty())
        .map(|s| (s.isin.as_str(), s.symbol.as_str()))
        .collect();
    let until = coming_until(at.date, at.is_session);
    for a in &list.rows {
        // An ex-date on a day with no session applies at the next one.
        if a.ex_date <= last_session || a.ex_date > until {
            continue;
        }
        let listed = normalise(&a.symbol);
        let by_id = || {
            a.isin
                .as_deref()
                .and_then(|i| by_isin.get(i))
                .map(|s| (*s).to_owned())
        };
        let Some(symbol) = names.contains(&listed).then_some(listed).or_else(by_id) else {
            continue;
        };
        out.coming.push(ComingExDate {
            symbol: symbol.clone(),
            ex_date: text(a.ex_date),
            kind: a.kind.as_str().to_owned(),
        });
        // An ordinary dividend moves the price a little and leaves the
        // contracts alone; when the exchange does relabel the strikes for one,
        // the contract compare sees it.
        if a.ex_date <= at.date && a.kind != ActionKind::Dividend {
            let mut c = Change::new(ChangeKind::ExDate);
            c.detail = format!("{} {}:{} on {}", a.kind.as_str(), a.num, a.den, a.ex_date);
            out.today.entry(symbol).or_default().push(c);
        }
    }
    out.coming
        .sort_by(|a, b| (&a.ex_date, &a.symbol).cmp(&(&b.ex_date, &b.symbol)));
    out
}

fn empty_record(at: &Inputs<'_>, state: OvernightState, detail: &str) -> OvernightRecord {
    OvernightRecord {
        schema: OVERNIGHT_RECORD_SCHEMA,
        trade_date: text(at.date),
        state,
        detail: detail.to_owned(),
        compared_with: None,
        contracts_before: 0,
        contracts_today: 0,
        names_compared: 0,
        strikes_added: 0,
        strikes_dropped: 0,
        unusable_rows: 0,
        market_wide: false,
        names: Vec::new(),
        ex_date_list: SideState::Pending,
        coming_ex_dates: Vec::new(),
        price_check: at.prices.state(),
        prices_unknown: 0,
        not_comparable: Vec::new(),
        blocks_entries: at.cfg.block_new_entries,
        updated_ist: at.now.format(TIME_FORMAT).to_string(),
    }
}

/// Reads the files, compares, and builds the day's record and table. `None`
/// for the table only while today's contract file is not here. Blocking file
/// work and O(contracts): never on a runtime worker.
fn evaluate(at: &Inputs<'_>) -> (OvernightRecord, Option<OvernightTable>) {
    let Some(rows) = read_contracts(at.kept, at.date) else {
        let r = empty_record(
            at,
            OvernightState::Waiting,
            "no contract file of today written before 15:30 IST yet",
        );
        return (r, None);
    };
    let today_ymd = ymd(at.date);
    let today = digest(&rows, today_ymd);
    let sessions = earlier_sessions(at.date, at.is_session);
    let last_session = sessions
        .first()
        .copied()
        .unwrap_or_else(|| at.date - TimeDelta::days(1));
    let base = sessions.iter().enumerate().find_map(|(back, d)| {
        read_contracts(at.kept, *d).map(|r| (back, *d, digest(&r, today_ymd)))
    });

    let mut notes: Vec<String> = Vec::new();
    let mut r = empty_record(at, OvernightState::NotCompared, "");
    r.contracts_today = today.contracts;
    r.unusable_rows = today.unusable;
    let mut changes = Changes::new();
    let mut compared = false;
    match &base {
        None => notes.push(format!(
            "no contract file of an earlier session in the last {LOOK_BACK_DAYS} days"
        )),
        Some((back, date, before)) => {
            r.compared_with = Some(text(*date));
            r.contracts_before = before.contracts;
            if *back > 0 {
                notes.push(format!(
                    "the last session's file is missing, damaged or was written after its close; \
                     compared with {}, {} sessions back, so a change may be older than last night",
                    text(*date),
                    back + 1
                ));
            }
            // A file filled from an earlier day holds that day's rows: finding
            // no change in it would be finding nothing.
            let file_len = stamp(&contracts_path(at.kept, at.date)).map_or(0, |s| s.0);
            let filled =
                crate::dhan_universe::completed_contracts_note(at.kept, &text(at.date), file_len);
            let whole = match filled {
                Some(note) => Err(format!(
                    "today's contract file was filled from {} ({}), so it cannot show what \
                     changed overnight",
                    note.from_day, note.why
                )),
                None => comparable(before, &today),
            };
            match whole {
                Ok(()) => {
                    let f = compare(before, &today);
                    r.names_compared = f.names_compared;
                    r.strikes_added = f.strikes_added;
                    r.strikes_dropped = f.strikes_dropped;
                    changes = f.names;
                    compared = true;
                }
                Err(why) => notes.push(why),
            }
        }
    }

    // Shares: each list against the same list of the session compared above.
    let now_lists = share_paths(at.kept, at.date).map(|p| read_shares(&p));
    let old_lists = base.as_ref().map_or([None, None], |(_, d, _)| {
        share_paths(at.kept, *d).map(|p| read_shares(&p))
    });
    let known: BTreeSet<u64> = old_lists.iter().flatten().flatten().map(|s| s.id).collect();
    let mut lists_compared = 0_usize;
    for (old, new) in old_lists.iter().zip(&now_lists) {
        if let (Some(old), Some(new)) = (old, new) {
            merge(&mut changes, compare_shares(old, new).names);
            lists_compared += 1;
        }
    }
    if lists_compared < 2 {
        notes
            .push("a share list is missing, so names and ISINs were not fully compared".to_owned());
    }
    let mut shares: BTreeMap<u64, Share> = BTreeMap::new();
    for s in now_lists.iter().flatten().flatten() {
        shares.entry(s.id).or_insert_with(|| s.clone());
    }
    let shares: Vec<Share> = shares.into_values().collect();
    let first_seen: BTreeSet<u64> = shares
        .iter()
        .map(|s| s.id)
        .filter(|id| !known.contains(id))
        .collect();

    let names: BTreeSet<String> = rows
        .iter()
        .map(|c| normalise(&c.u))
        .chain(shares.iter().map(|s| s.symbol.clone()))
        .collect();
    let ex = ex_dates(at, last_session, &shares, &names);
    r.ex_date_list = ex.state;
    r.coming_ex_dates = ex.coming;
    notes.extend(ex.detail);
    merge(&mut changes, ex.today);

    apply_prices(at, &shares, &mut changes, &mut r);

    let changed: BTreeSet<String> = changes
        .iter()
        .filter(|(_, c)| c.iter().any(|c| c.kind.blocks()))
        .map(|(n, _)| n.clone())
        .collect();
    let cleared = read_cleared(at.dir, at.date);
    let table = build_table(
        tickvault_storage::ltt_correction::date_ist_day(at.date),
        today_ymd,
        &rows,
        &shares,
        Verdicts {
            compared,
            changed: &changed,
            first_seen: &first_seen,
            cleared: &cleared,
        },
    );
    r.market_wide = compared
        && changed.len() >= MARKET_WIDE_MIN_NAMES
        && changed.len() * MARKET_WIDE_ONE_IN >= r.names_compared;
    if compared {
        r.state = if changes.is_empty() {
            OvernightState::Clean
        } else {
            OvernightState::Changed
        };
    }
    r.names = changes
        .into_iter()
        .map(|(symbol, changes)| NameChange {
            cleared: cleared.contains(&symbol),
            symbol,
            changes,
        })
        .collect();
    r.detail = notes.join("; ");
    (r, Some(table))
}

/// Adds what the prices say, and decides whose change % must not be shown.
fn apply_prices(at: &Inputs<'_>, shares: &[Share], changes: &mut Changes, r: &mut OvernightRecord) {
    // APPROVED: single-segment context — every share here is an NSE_EQ row (read_shares keeps no other).
    let mut verdicts: HashMap<u64, PriceVerdict> = HashMap::new();
    if let Prices::Ready(lines) = at.prices {
        // APPROVED: single-segment context — every share here is an NSE_EQ row (read_shares keeps no other).
        let by_id: HashMap<u64, &Share> = shares.iter().map(|s| (s.id, s)).collect();
        for l in lines {
            let Some(v) = judge(l, at.cfg) else {
                r.prices_unknown += 1;
                continue;
            };
            verdicts.insert(l.id, v);
            let Some(s) = by_id.get(&l.id) else { continue };
            let explained = changes
                .get(&s.symbol)
                .is_some_and(|c| c.iter().any(|c| c.kind.rescales_price()));
            let say = |v: Option<f64>| v.map_or_else(|| "?".to_owned(), |p| format!("{p:.2}"));
            if v.rescaled {
                let mut c = Change::new(ChangeKind::PriceBasis);
                c.detail = format!("our last {}, broker's close {}", say(l.ours), say(l.close));
                changes.entry(s.symbol.clone()).or_default().push(c);
            }
            // With an unadjusted close a known split explains the jump.
            if v.jumped && (v.rescaled || !explained) {
                let mut c = Change::new(ChangeKind::PriceJump);
                c.detail = format!("broker's close {}, open {}", say(l.close), say(l.open));
                changes.entry(s.symbol.clone()).or_default().push(c);
            }
        }
    }
    r.not_comparable = shares
        .iter()
        .filter(|s| {
            changes
                .get(&s.symbol)
                .is_some_and(|c| c.iter().any(|c| c.kind.rescales_price()))
        })
        // The broker already rescaled the close and the open agrees with it:
        // the change is a true one.
        .filter(|s| verdicts.get(&s.id).is_none_or(|v| !v.rescaled || v.jumped))
        .map(|s| (s.id, ExchangeSegment::NseEquity.binary_code()))
        .collect();
}

/// Length and change time of a file, or `None` when it is not there.
type Stamp = Option<(u64, SystemTime)>;

fn stamp(path: &Path) -> Stamp {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// `secs` of the IST day `date` as a file time.
fn ist_instant(date: NaiveDate, secs: u32) -> SystemTime {
    let utc = tickvault_storage::ltt_correction::date_ist_day(date) * super::SECS_PER_DAY
        + i64::from(secs)
        - IST_UTC_OFFSET_SECONDS_I64;
    UNIX_EPOCH + Duration::from_secs(u64::try_from(utc).unwrap_or(0))
}

/// Until when a day's file still describes that day: 15:30 IST, or the end of
/// a special session that ends later. The box starts an hour before an evening
/// Muhurat session, so a file of that day is never written before 15:30.
const fn kept_before_secs(special: Option<(u32, u32)>) -> u32 {
    match special {
        Some((_, end)) if end > KEPT_BEFORE_SECS_OF_DAY_IST => end,
        _ => KEPT_BEFORE_SECS_OF_DAY_IST,
    }
}

/// Keeps one file of `date` under the same name in `kept`, unless it was
/// written after that day's close or is kept already. The writers replace
/// their file by a rename, so a link still names the old bytes afterwards.
fn keep_file(from: &Path, kept: &Path, date: NaiveDate) -> std::io::Result<()> {
    let special = tickvault_common::market_hours::installed_muhurat_session_secs(date);
    let limit = ist_instant(date, kept_before_secs(special));
    let to = in_dir(kept, from);
    match stamp(from) {
        Some(now) if now.1 < limit && stamp(&to) != Some(now) => {}
        _ => return Ok(()),
    }
    std::fs::create_dir_all(kept)?;
    let tmp = to.with_extension("json.tmp");
    // A leftover of a look that died.
    if stamp(&tmp).is_some() {
        std::fs::remove_file(&tmp)?;
    }
    std::fs::hard_link(from, &tmp)?;
    // Replaced between the look and the link, after the close.
    if stamp(&tmp).is_none_or(|s| s.1 >= limit) {
        return std::fs::remove_file(&tmp);
    }
    std::fs::rename(&tmp, &to)
}

/// Keeps the files of `dates`, and drops kept links older than the look back.
/// Dropping a link never touches the file it was made from. Returns the first
/// failure; every file is still tried.
fn keep_morning_files(dir: &Path, kept: &Path, dates: &[NaiveDate]) -> std::io::Result<()> {
    let mut result = Ok(());
    for &date in dates {
        let [fno, all] = share_paths(dir, date);
        // The note goes with the contract file it is about: an evening build
        // writes over both.
        let note = crate::dhan_universe::completed_note_path(dir, &text(date));
        for from in [contracts_path(dir, date), note, fno, all] {
            result = result.and(keep_file(&from, kept, date));
        }
    }
    let oldest = dates
        .iter()
        .max()
        .and_then(|d| d.checked_sub_signed(TimeDelta::days(LOOK_BACK_DAYS)))
        .map(text);
    if let (Some(oldest), Ok(entries)) = (oldest, std::fs::read_dir(kept)) {
        for e in entries.flatten() {
            let name = e.file_name();
            let old = name
                .to_str()
                .and_then(crate::dhan_universe::sweepable_artifact_date)
                .is_some_and(|d| d < oldest.as_str());
            if old {
                result = result.and(std::fs::remove_file(e.path()));
            }
        }
    }
    result
}

/// The state of one day.
#[derive(Debug)]
struct Day {
    date: NaiveDate,
    prices: Prices,
    price_tries: u32,
    next_price_at: NaiveDateTime,
    /// The files and prices as last worked on; `None` before the first look.
    seen: Option<(Vec<Stamp>, Prices)>,
    record: Option<OvernightRecord>,
    saved: bool,
    warned_keep: bool,
    warned_save: bool,
    warned_late: bool,
}

impl Day {
    fn new(date: NaiveDate, cfg: &OvernightCheckConfig) -> Self {
        Self {
            date,
            prices: if cfg.price_check {
                Prices::Pending
            } else {
                Prices::Off
            },
            price_tries: 0,
            next_price_at: NaiveDateTime::MIN,
            seen: None,
            record: None,
            saved: false,
            warned_keep: false,
            warned_save: false,
            warned_late: false,
        }
    }

    /// A day this run of the app has not seen yet: goes on with the prices an
    /// earlier run saved, so its price findings and the shares whose change %
    /// must not be shown outlast a restart. Blocking.
    fn open(date: NaiveDate, dir: &Path, cfg: &OvernightCheckConfig) -> Self {
        let mut day = Self::new(date, cfg);
        if cfg.price_check
            && let Some(lines) = saved_prices(dir, date)
        {
            day.prices = Prices::Ready(lines);
        }
        day
    }

    /// One look. The compare runs again only when a file or the prices
    /// changed; a record that could not be saved is tried again each look.
    fn look(
        &mut self,
        dir: &Path,
        is_session: &dyn Fn(NaiveDate) -> bool,
        cfg: &OvernightCheckConfig,
        gate: &OvernightGate,
        now: NaiveDateTime,
    ) {
        let mut dates = vec![self.date];
        dates.extend(earlier_sessions(self.date, is_session));
        let kept = dir.join(KEPT_DIR);
        if let Err(e) = keep_morning_files(dir, &kept, &dates)
            && !self.warned_keep
        {
            self.warned_keep = true;
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "overnight_morning_file_not_kept",
                error = %e,
                "overnight check: a day's contract or share file could not be kept aside, so a \
                 day may read as not compared; tried again at every look"
            );
        }
        let mut paths = vec![dir.join(ACTION_FILE), cleared_path(dir, self.date)];
        for d in dates {
            paths.push(contracts_path(&kept, d));
            paths.push(crate::dhan_universe::completed_note_path(&kept, &text(d)));
            paths.extend(share_paths(&kept, d));
        }
        let seen = (
            paths.iter().map(|p| stamp(p)).collect::<Vec<_>>(),
            self.prices.clone(),
        );
        if self.seen.as_ref() != Some(&seen) {
            let (record, table) = evaluate(&Inputs {
                dir,
                kept: &kept,
                date: self.date,
                is_session,
                cfg,
                prices: &self.prices,
                now,
            });
            if let Some(t) = table {
                gate.publish(Arc::new(t));
            }
            self.report(&record);
            self.record = Some(record);
            self.saved = false;
            self.seen = Some(seen);
        }
        self.save(dir);
        self.warn_if_late(now);
    }

    /// Saves the record unless it is on disk already; a failure is said once.
    fn save(&mut self, dir: &Path) {
        let Some(record) = self.record.as_ref().filter(|_| !self.saved) else {
            return;
        };
        // The prices this record was built from.
        let prices: &[PriceLine] = match &self.seen {
            Some((_, Prices::Ready(lines))) => lines,
            _ => &[],
        };
        match write_record(dir, record, prices) {
            Ok(()) => {
                self.saved = true;
                self.warned_save = false;
            }
            Err(e) if !self.warned_save => {
                self.warned_save = true;
                // APPROVED: not lost; the record stays in memory and is saved again at the next look.
                warn!(
                    code = ErrorCode::OrderReady01GateRefused.code_str(),
                    source = "overnight_record_not_saved",
                    error = %e,
                    "overnight check: today's record could not be saved; tried again at every look"
                );
            }
            Err(_) => {}
        }
    }

    /// Logs a finding once: again only when the state or the names change.
    fn report(&self, r: &OvernightRecord) {
        let compared = matches!(r.state, OvernightState::Clean | OvernightState::Changed);
        metrics::gauge!(COMPARED_GAUGE).set(if compared { 1.0 } else { 0.0 });
        let changed = u32::try_from(r.names.len()).unwrap_or(u32::MAX);
        metrics::gauge!(CHANGED_GAUGE).set(f64::from(changed));
        let same = self
            .record
            .as_ref()
            .is_some_and(|w| w.state == r.state && w.names == r.names);
        if same || !compared {
            return;
        }
        if r.names.is_empty() {
            info!(
                date = %r.trade_date,
                compared_with = r.compared_with.as_deref().unwrap_or("-"),
                names = r.names_compared,
                contracts = r.contracts_today,
                detail = %r.detail,
                "overnight check: no name changed since the last session"
            );
            return;
        }
        let names: Vec<String> = r
            .names
            .iter()
            .take(LOGGED_NAMES)
            .map(|n| {
                let kinds: BTreeSet<ChangeKind> = n.changes.iter().map(|c| c.kind).collect();
                format!("{} {kinds:?}", n.symbol)
            })
            .collect();
        let names = names.join(", ");
        warn!(
            source = "overnight_names_changed",
            date = %r.trade_date,
            compared_with = r.compared_with.as_deref().unwrap_or("-"),
            changed,
            market_wide = r.market_wide,
            blocks_entries = r.blocks_entries,
            detail = %r.detail,
            names = %names,
            "overnight check: names changed since the last session (the day's record holds all \
             of them)"
        );
    }

    /// From 09:10 IST a day still not compared is said once.
    fn warn_if_late(&mut self, now: NaiveDateTime) {
        let Some(r) = &self.record else { return };
        let open = matches!(
            r.state,
            OvernightState::Waiting | OvernightState::NotCompared
        );
        if !open
            || self.warned_late
            || now.time().num_seconds_from_midnight() < DEADLINE_SECS_OF_DAY_IST
        {
            return;
        }
        self.warned_late = true;
        warn!(
            code = ErrorCode::OrderReady01GateRefused.code_str(),
            source = "overnight_check_not_done",
            date = %r.trade_date,
            state = ?r.state,
            blocks_entries = r.blocks_entries,
            detail = %r.detail,
            "overnight check: today could not be compared with the last session, so no name \
             counts as unchanged"
        );
    }
}

/// The record's file: the record itself, which is all its readers take, and
/// the prices this job needs back after a restart.
#[derive(serde::Serialize)]
struct SavedDay<'a> {
    #[serde(flatten)]
    record: &'a OvernightRecord,
    price_lines: &'a [PriceLine],
}

/// The prices of a saved record of `date` whose price check was done; `None`
/// for any other file.
fn saved_prices(dir: &Path, date: NaiveDate) -> Option<Vec<PriceLine>> {
    #[derive(serde::Deserialize)]
    struct Lines {
        #[serde(default)]
        price_lines: Vec<PriceLine>,
    }
    let date = text(date);
    let path = dir.join(overnight_record_file_name(&date));
    let bytes = read_capped(&path, MAX_OVERNIGHT_RECORD_BYTES)?;
    if parse_overnight_record(&bytes, &date)?.price_check != SideState::Ready {
        return None;
    }
    let saved: Lines = serde_json::from_slice(&bytes).ok()?;
    (!saved.price_lines.is_empty()).then_some(saved.price_lines)
}

/// Writes the record whole or not at all.
fn write_record(
    dir: &Path,
    record: &OvernightRecord,
    price_lines: &[PriceLine],
) -> anyhow::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(overnight_record_file_name(&record.trade_date));
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(&SavedDay {
        record,
        price_lines,
    })?)?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// `[from, to)` seconds of one day, for a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Window {
    date: NaiveDate,
    from: u32,
    to: u32,
}

/// The newest row per share inside a window of `ticks`. Every value put into
/// it is a number, a date or a constant.
fn price_sql(columns: &str, ids: &[u64], w: Window) -> String {
    let at = |secs: u32| {
        format!(
            "{}T{:02}:{:02}:{:02}.000000Z",
            text(w.date),
            secs / 3_600,
            secs / 60 % 60,
            secs % 60
        )
    };
    let ids: Vec<String> = ids.iter().map(u64::to_string).collect();
    format!(
        "SELECT security_id, {columns} FROM ticks WHERE segment = '{}' AND feed = 'dhan' \
         AND ts >= '{}' AND ts < '{}' AND security_id IN ({}) \
         LATEST ON ts PARTITION BY security_id, segment LIMIT {MAX_PRICE_IDS}",
        ExchangeSegment::NseEquity.as_str(),
        at(w.from),
        at(w.to),
        ids.join(",")
    )
}

/// One answer's number columns by share id. The query asks NSE_EQ only.
// APPROVED: single-segment context — price_sql selects segment = 'NSE_EQ'.
type PriceColumns = HashMap<u64, Vec<Option<f64>>>;

/// Reads a QuestDB answer.
fn parse_prices(body: &[u8]) -> Result<PriceColumns, String> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let rows = v
        .get("dataset")
        .and_then(serde_json::Value::as_array)
        .ok_or("no dataset in the answer")?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            let r = r.as_array()?;
            let id = r.first()?.as_u64()?;
            Some((
                id,
                r.iter().skip(1).map(serde_json::Value::as_f64).collect(),
            ))
        })
        .collect())
}

async fn ask(url: &str, sql: &str) -> Result<PriceColumns, String> {
    let client =
        tickvault_storage::http_client::shared_probe_client().map_err(|e| e.to_string())?;
    let answer = client
        .get(url)
        .timeout(Duration::from_secs(PRICE_QUERY_TIMEOUT_SECS))
        .query(&[("query", sql)])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !answer.status().is_success() {
        return Err(format!("status {}", answer.status()));
    }
    parse_prices(&answer.bytes().await.map_err(|e| e.to_string())?)
}

/// The two questions of the price check, put together per share.
async fn fetch_prices(
    url: &str,
    ids: &[u64],
    last: Window,
    today: Window,
) -> Result<Vec<PriceLine>, String> {
    let ours = ask(url, &price_sql("ltp", ids, last)).await?;
    let now = ask(url, &price_sql("close, open", ids, today)).await?;
    let get = |m: &PriceColumns, id: u64, col: usize| {
        m.get(&id).and_then(|c| c.get(col).copied().flatten())
    };
    Ok(ids
        .iter()
        .map(|&id| PriceLine {
            id,
            ours: get(&ours, id, 0),
            close: get(&now, id, 0),
            open: get(&now, id, 1),
        })
        .collect())
}

/// When a day's session opens, seconds of the day.
fn open_secs(calendar: &TradingCalendar, date: NaiveDate) -> u32 {
    if calendar.is_trading_day(date) {
        return OPEN_SECS;
    }
    calendar
        .muhurat_session_secs(date)
        .map_or(OPEN_SECS, |(start, _)| start)
}

/// Where a past session's last price is: its Muhurat evening when it had one.
fn last_price_window(calendar: &TradingCalendar, date: NaiveDate) -> Window {
    let (from, to) = calendar
        .muhurat_session_secs(date)
        .map_or((LAST_PRICE_FROM_SECS, LAST_PRICE_TO_SECS), |(s, e)| {
            (s, e.saturating_add(PRICE_WINDOW_SECS))
        });
    Window { date, from, to }
}

/// Asks for the prices when it is time. At most [`PRICE_ATTEMPTS`] tries a
/// day; an answer for fewer than nine in ten shares is tried again until the
/// last one, which takes what there is.
async fn try_prices(
    day: &mut Day,
    dir: &Path,
    url: &str,
    calendar: &TradingCalendar,
    now: NaiveDateTime,
) {
    try_prices_with_nse_eq_enabled(
        day,
        dir,
        url,
        calendar,
        now,
        tickvault_common::market_hours::nse_equities_subscription_enabled(),
    )
    .await;
}

async fn try_prices_with_nse_eq_enabled(
    day: &mut Day,
    dir: &Path,
    url: &str,
    calendar: &TradingCalendar,
    now: NaiveDateTime,
    nse_eq_enabled: bool,
) {
    if !nse_eq_enabled {
        if day.prices == Prices::Pending {
            day.prices = Prices::Off;
            info!(
                "overnight check: NSE_EQ subscription paused (Quote 73); skipping NSE_EQ \
                 price_check loop (contract compare is unaffected)"
            );
        }
        return;
    }
    let open = open_secs(calendar, day.date);
    let due = day.prices == Prices::Pending
        && now >= day.next_price_at
        && now.time().num_seconds_from_midnight() >= open + PRICE_CHECK_AFTER_OPEN_SECS;
    if !due {
        return;
    }
    day.price_tries += 1;
    day.next_price_at = now + TimeDelta::seconds(PRICE_RETRY_SECS);
    let last_try = day.price_tries >= PRICE_ATTEMPTS;
    let [fno, _] = share_paths(dir, day.date);
    let ids: Vec<u64> = tokio::task::spawn_blocking(move || read_shares(&fno))
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
        .iter()
        .map(|s| s.id)
        .take(MAX_PRICE_IDS)
        .collect();
    let last = earlier_sessions(day.date, &|d| calendar.is_session_day(d))
        .first()
        .copied();
    let got = match last {
        Some(last) if !ids.is_empty() => {
            let today = Window {
                date: day.date,
                from: open,
                to: open + PRICE_WINDOW_SECS,
            };
            fetch_prices(url, &ids, last_price_window(calendar, last), today).await
        }
        _ => Err("no F&O share list, or no earlier session".to_owned()),
    };
    let full = |lines: &[PriceLine]| {
        let judged = lines
            .iter()
            .filter(|l| {
                usable(l.ours)
                    .and(usable(l.close))
                    .and(usable(l.open))
                    .is_some()
            })
            .count();
        judged * 10 >= lines.len() * 9 || (last_try && judged > 0)
    };
    match got {
        Ok(lines) if full(&lines) => day.prices = Prices::Ready(lines),
        other if last_try => {
            day.prices = Prices::Missing;
            let why = other
                .err()
                .unwrap_or_else(|| "no share had all three prices".to_owned());
            warn!(
                source = "overnight_price_check_missing",
                error = %why,
                "overnight check: previous closes could not be compared with our own last prices \
                 today; the contract compare is not affected"
            );
        }
        _ => {}
    }
}

fn ist_now() -> NaiveDateTime {
    (chrono::Utc::now() + TimeDelta::seconds(IST_UTC_OFFSET_SECONDS_I64)).naive_utc()
}

/// Sets both overnight-check gauges to `0.0` (used at boot, on non-session
/// days, and at IST midnight rollover).
// TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_trade_diary_shutdown_drain_and_metrics_preregistration
pub(crate) fn reset_gauges() {
    metrics::gauge!(COMPARED_GAUGE).set(0.0);
    metrics::gauge!(CHANGED_GAUGE).set(0.0);
}

async fn run(
    cfg: OvernightCheckConfig,
    exec_url: String,
    calendar: Arc<TradingCalendar>,
    gate: &'static OvernightGate,
) {
    let dir = PathBuf::from(crate::dhan_universe::MAPPING_DIR);
    let mut held: Option<Day> = None;
    loop {
        let now = ist_now();
        let date = now.date();
        if !calendar.is_session_day(date) {
            held = None;
            reset_gauges();
            tokio::time::sleep(Duration::from_secs(IDLE_POLL_SECS)).await;
            continue;
        }
        let mut day = match held.take().filter(|d| d.date == date) {
            Some(day) => day,
            None => {
                reset_gauges();
                let (at, c) = (dir.clone(), cfg.clone());
                tokio::task::spawn_blocking(move || Day::open(date, &at, &c))
                    .await
                    .unwrap_or_else(|_| Day::new(date, &cfg))
            }
        };
        try_prices(&mut day, &dir, &exec_url, &calendar, now).await;
        let (at, c, cal) = (dir.clone(), cfg.clone(), Arc::clone(&calendar));
        // A look that died leaves nothing held: the next one starts afresh.
        held = tokio::task::spawn_blocking(move || {
            day.look(&at, &|d| cal.is_session_day(d), &c, gate, now);
            day
        })
        .await
        .ok();
        tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
    }
}

/// Arms the gate and starts the daily job when any `[overnight_check]` switch
/// is on. Returns whether it started. Called once, before the paper chain
/// boots, so no order can be decided ahead of the switch.
// TEST-EXEMPT: tokio::spawn glue over the tested parts (test_look_, test_evaluate_, test_price_); its place before the chain boot is pinned by crates/app/tests/overnight_changes_wiring_guard.rs.
pub fn spawn(
    cfg: &OvernightCheckConfig,
    questdb: &QuestDbConfig,
    calendar: Arc<TradingCalendar>,
) -> bool {
    let gate = super::default_gate();
    gate.set_blocking(cfg.block_new_entries);
    reset_gauges();
    for r in super::OvernightRefusal::ALL {
        metrics::counter!(super::ENTRIES_BLOCKED_COUNTER, "reason" => r.as_str()).increment(0);
    }
    if !cfg.job_needed() {
        info!("overnight check: off ([overnight_check] all switches false)");
        return false;
    }
    info!(
        price_check = cfg.price_check,
        blocks_entries = cfg.block_new_entries,
        "overnight check: daily job started"
    );
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    drop(tokio::spawn(run(cfg.clone(), url, calendar, gate)));
    true
}

#[cfg(test)]
#[path = "job_tests.rs"]
mod tests;
