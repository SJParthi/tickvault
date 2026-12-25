//! The morning's names check: did every index list arrive whole, and which
//! stocks on them could not be matched to a Dhan instrument.
//!
//! # Why
//!
//! The daily build judges fractions. A list of 300 names where 750 were
//! yesterday parses, joins and reads green, and the day then records half the
//! companies. A stock that fails to match is a count in the log and a string
//! inside a large file. This module compares each list with the last good one
//! and says every unmatched stock by name, with the reason, once a day.
//!
//! # What it writes
//!
//! `data/instrument-cache/coverage-names-<YYYY-MM-DD>.json`: one line per
//! index list (today's count, the last good count, the verdict) and one per
//! name with a problem. The evening coverage report prints both. Kept
//! [`KEEP_DAYS`] days, which is also how far back "last good" looks.
//!
//! # The short-list rule
//!
//! A list that lost MORE than a quarter of its names is short
//! ([`lost_more_than_a_quarter`], exact integer arithmetic, growth is never a
//! problem). That is the bound brutex publishes for the same question
//! (`crates/pull/src/universe.rs`, `admits_replacement`). Two differences:
//! brutex compares with the previous list, this compares with the LARGEST
//! count of the last week, so a second cut file does not become the new
//! normal; and a real reduction is therefore reported for up to a week.
//!
//! By default this only reports. With `[dhan_universe]
//! short_spot_list_uses_last_good` on, a short or missing Nifty Total Market
//! list is topped up with the members of the last good day, so the spot
//! recording does not shrink. It only ever adds names.
//!
//! A second build of the same day (after a restart) can get a worse copy of a
//! list than the first one did. The day then keeps the verdict of the first,
//! and a cut or missing spot list gets the names of this morning's own spot
//! file back, whatever the switch says ([`keep_this_mornings`]).
//!
//! # Reasons a name is listed
//!
//! | reason | meaning |
//! |---|---|
//! | `no_isin` | the list row carries no ISIN |
//! | `isin_typo` | the ISIN fails its own check digit (ISO 6166) and no instrument has it |
//! | `isin_on_two_rows` | the Dhan file lists the ISIN on two instruments, so neither is used |
//! | `other_series` | Dhan lists the stock, but in another series (named), not `EQ` |
//! | `not_in_dhan_file` | no NSE equity row has this ISIN |
//! | `symbol_differs` | matched by ISIN, but the two files call it by different symbols (a rename). The match is KEPT |
//! | `fno_not_in_spot_list` | a stock with derivatives that the spot list leaves out |
//! | `fno_has_no_equity_row` | a stock with derivatives and no `EQ` row, so its options cannot be priced |
//!
//! # Cost
//!
//! Once per morning build, on the build's own task: O(list rows + Dhan rows),
//! a few hash probes and one short string compare each, one small file read
//! per kept day. Nothing per tick.
//!
//! # Honest limits
//!
//! - The first day has no earlier file, so no list can be judged that day
//!   (`no_history`), and no name can be called new.
//! - A list that loses less than a quarter, or names swapped one for one, is
//!   not caught here. Joined/left history is a separate piece of work.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use chrono::NaiveDate;
use tracing::{error, info, warn};

use tickvault_common::constants::INDEX_CONSTITUENCY_SLUGS;
use tickvault_common::error_code::ErrorCode;
use tickvault_core::instrument::master_csv::{
    Constituent, InstrumentClass, JoinOutcome, MasterRow, UnresolvedReason,
};

use crate::contract_coverage::{dated_files, dated_path, read_bounded, sweep_dated, write_atomic};
use crate::dhan_universe::{MAPPING_DIR, NTM_INDEX_NAME, equity_ticker, ntm_spot_artifact_path};

const FILE_PREFIX: &str = "coverage-names-";
const FILE_SUFFIX: &str = ".json";

/// Days a file is kept, and how far back the last good count looks.
pub const KEEP_DAYS: i64 = 7;

/// Largest names file read.
const READ_CAP_BYTES: u64 = 8 * 1024 * 1024;

/// Largest earlier spot list read for a top-up.
const SPOT_LIST_READ_CAP_BYTES: u64 = 16 * 1024 * 1024;

/// Most names logged by one build. Every name is in the file.
const NAMES_LOGGED: usize = 100;

/// Dhan's own test symbols (`011NSETEST`, ...) sit among the real derivatives
/// in its file; see `dhan_universe::fno_underlying_mappings`.
const VENDOR_TEST_MARK: &str = "NSETEST";

/// How one index list arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListState {
    /// Within a quarter of the last good count, or larger.
    Ok,
    /// Lost more than a quarter of the last good count.
    Short,
    /// Not downloaded, refused or empty.
    Missing,
    /// Arrived, and no earlier count is on file to compare with.
    NoHistory,
}

impl ListState {
    /// The stored and printed label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Short => "short",
            Self::Missing => "missing",
            Self::NoHistory => "no_history",
        }
    }
}

/// One index list on one day.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ListVerdict {
    /// The list's display name.
    pub name: String,
    /// Names received today.
    pub count: usize,
    /// The largest count of the last [`KEEP_DAYS`] days, 0 when none.
    pub last_good: usize,
    /// The judgement.
    pub state: ListState,
}

/// One stock with a problem.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NameIssue {
    /// The symbol the list (or the derivatives) uses.
    pub symbol: String,
    /// Its ISIN, empty when it has none.
    pub isin: String,
    /// Why it is listed (see the module table).
    pub reason: String,
    /// The other symbol, the other series, or empty.
    pub detail: String,
    /// How many index lists carry it.
    pub lists: usize,
    /// It is the underlying of stock derivatives.
    pub fno: bool,
    /// It had no such problem on the previous day on file; `None` when there
    /// is no such day.
    pub new_today: Option<bool>,
}

impl NameIssue {
    /// Worth the owner's eye: a stock with derivatives, or a name that was
    /// fine the day before.
    #[must_use]
    pub fn needs_attention(&self) -> bool {
        self.fno || self.new_today == Some(true)
    }
}

impl NamesRecord {
    /// How the list the stocks are taken from arrived, `None` when it is not
    /// judged here or was filled again from an earlier day. Another index's
    /// list being cut leaves no stock out of the recording.
    #[must_use]
    pub fn spot_list_as_used(&self) -> Option<ListState> {
        let list = self.lists.iter().find(|l| l.name == NTM_INDEX_NAME)?;
        (!self.spot_topped_up).then_some(list.state)
    }
}

/// One morning's file.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NamesRecord {
    /// `YYYY-MM-DD`.
    pub date_ist: String,
    /// Every index list.
    pub lists: Vec<ListVerdict>,
    /// Members of the last good day, or of this morning's own first build,
    /// were added to the spot list, so what the build matched is not the list
    /// that arrived.
    #[serde(default)]
    pub spot_topped_up: bool,
    /// The names were compared (the build got as far as the match).
    pub names_checked: bool,
    /// Every name with a problem.
    pub issues: Vec<NameIssue>,
}

/// Whether going from `before` names to `now` loses more than a quarter of
/// them. No earlier count, or growth, is never a loss. Pure, exact.
#[must_use]
pub const fn lost_more_than_a_quarter(before: usize, now: usize) -> bool {
    // `lost * 4 > before` without the multiply, so no count can overflow it.
    before.saturating_sub(now) > before / 4
}

/// Judges every expected list. `counts` holds today's names per list (an
/// absent list is `missing`), `last_good` the largest recent count. Pure,
/// O(lists), in the order of `expected`.
#[must_use]
pub fn judge_lists<'a>(
    expected: impl Iterator<Item = &'a str>,
    counts: &BTreeMap<String, usize>,
    last_good: &BTreeMap<String, usize>,
) -> Vec<ListVerdict> {
    expected
        .map(|name| {
            let count = counts.get(name).copied().unwrap_or(0);
            let before = last_good.get(name).copied().unwrap_or(0);
            let state = if count == 0 {
                ListState::Missing
            } else if before == 0 {
                ListState::NoHistory
            } else if lost_more_than_a_quarter(before, count) {
                ListState::Short
            } else {
                ListState::Ok
            };
            ListVerdict {
                name: name.to_owned(),
                count,
                last_good: before,
                state,
            }
        })
        .collect()
}

/// Whether `isin` is well formed with a right check digit (ISO 6166: twelve
/// characters, two letters first, letters read as 10 to 35, then the mod-10
/// double-add-double sum). Case is not forgiven: callers upper-case first.
/// Pure, a fixed twelve characters.
#[must_use]
pub fn isin_check_digit_ok(isin: &str) -> bool {
    let bytes = isin.as_bytes();
    if bytes.len() != 12 || !bytes.iter().take(2).all(u8::is_ascii_uppercase) {
        return false;
    }
    let Some((check, body)) = bytes.split_last() else {
        return false;
    };
    if !check.is_ascii_digit() {
        return false;
    }
    let mut sum = 0_u32;
    // The digit next to the check digit is doubled, then every other one.
    let mut double = true;
    let mut add = |digit: u32| {
        let value = if double { digit * 2 } else { digit };
        sum += value / 10 + value % 10;
        double = !double;
    };
    for byte in body.iter().rev() {
        match byte {
            b'0'..=b'9' => add(u32::from(byte - b'0')),
            b'A'..=b'Z' => {
                let value = u32::from(byte - b'A') + 10;
                add(value % 10);
                add(value / 10);
            }
            _ => return false,
        }
    }
    (10 - sum % 10) % 10 == u32::from(check - b'0')
}

/// What the Dhan file says about stocks, borrowed from its rows.
#[derive(Default)]
struct MasterView<'a> {
    /// ISIN of an `EQ` row → its ticker.
    eq_ticker: HashMap<&'a str, &'a str>,
    /// ISIN of an NSE equity row in another series → that series.
    other_series: HashMap<&'a str, &'a str>,
    /// Ticker → (id, ISIN) of its `EQ` row.
    eq_by_ticker: HashMap<&'a str, (u64, &'a str)>,
    /// Underlyings of NSE stock derivatives, vendor test names left out.
    fno: HashSet<&'a str>,
}

/// One pass over the Dhan rows, O(rows).
fn view_master(master: &[MasterRow]) -> MasterView<'_> {
    let mut view = MasterView::default();
    for row in master.iter().filter(|r| r.exch_id == "NSE") {
        if matches!(
            row.class,
            InstrumentClass::StockFuture | InstrumentClass::StockOption
        ) {
            let name = row.underlying_symbol.as_str();
            if !name.is_empty() && !name.contains(VENDOR_TEST_MARK) {
                view.fno.insert(name);
            }
            continue;
        }
        if row.segment != "E" {
            continue;
        }
        let isin = row.isin.as_str();
        if row.is_nse_cash_equity() {
            let ticker = equity_ticker(row);
            view.eq_by_ticker
                .entry(ticker)
                .or_insert((row.security_id, isin));
            if !isin.is_empty() {
                view.eq_ticker.entry(isin).or_insert(ticker);
            }
        } else if !isin.is_empty() {
            view.other_series.entry(isin).or_insert(row.series.as_str());
        }
    }
    view
}

/// Every stock with a problem, once each, sorted by symbol then reason.
/// `spot_list` is the index list the live spot set is built from; a stock with
/// derivatives that it leaves out is listed only when the list arrived at all
/// (a missing list is its own finding). `previous` is the last earlier day
/// whose names were checked. Pure, O(Dhan rows + list rows).
#[must_use]
pub fn name_issues(
    master: &[MasterRow],
    outcome: &JoinOutcome,
    spot_list: &str,
    previous: Option<&NamesRecord>,
) -> Vec<NameIssue> {
    let view = view_master(master);
    // (symbol, reason) → issue. A stock on twelve lists is one line.
    let mut found: BTreeMap<(String, &'static str), NameIssue> = BTreeMap::new();
    let mut add = |symbol: &str, isin: &str, reason: &'static str, detail: &str, lists: usize| {
        let issue = found
            .entry((symbol.to_owned(), reason))
            .or_insert_with(|| NameIssue {
                symbol: symbol.to_owned(),
                isin: isin.to_owned(),
                reason: reason.to_owned(),
                detail: detail.to_owned(),
                lists: 0,
                fno: view.fno.contains(symbol) || view.fno.contains(detail),
                new_today: None,
            });
        issue.lists = issue.lists.saturating_add(lists);
    };
    for miss in &outcome.unresolved {
        let isin = miss.isin.as_str();
        let (reason, detail) = match &miss.reason {
            UnresolvedReason::NoIsin => ("no_isin", ""),
            UnresolvedReason::AmbiguousIsin => ("isin_on_two_rows", ""),
            UnresolvedReason::SymbolMismatch { master, .. } => ("symbol_differs", master.as_str()),
            UnresolvedReason::IsinNotInMaster => match view.other_series.get(isin) {
                Some(series) => ("other_series", *series),
                None if isin_check_digit_ok(isin) => ("not_in_dhan_file", ""),
                None => ("isin_typo", ""),
            },
        };
        add(&miss.symbol, isin, reason, detail, 1);
    }
    // APPROVED: single-segment context, only NSE_EQ rows of the spot list reach this set.
    let mut spot_ids: HashSet<u64> = HashSet::new();
    for hit in &outcome.resolved {
        if hit.index_name == spot_list {
            spot_ids.insert(hit.security_id);
        }
        if let Some(ticker) = view.eq_ticker.get(hit.isin.as_str())
            && *ticker != hit.symbol
        {
            add(&hit.symbol, &hit.isin, "symbol_differs", ticker, 1);
        }
    }
    for name in &view.fno {
        match view.eq_by_ticker.get(name) {
            None => add(name, "", "fno_has_no_equity_row", "", 0),
            Some((id, isin)) if !spot_ids.is_empty() && !spot_ids.contains(id) => {
                add(name, isin, "fno_not_in_spot_list", spot_list, 0);
            }
            Some(_) => {}
        }
    }
    let known: Option<HashSet<(&str, &str)>> = previous.map(|p| {
        p.issues
            .iter()
            .map(|i| (i.symbol.as_str(), i.reason.as_str()))
            .collect()
    });
    found
        .into_values()
        .map(|mut issue| {
            issue.new_today = known
                .as_ref()
                .map(|k| !k.contains(&(issue.symbol.as_str(), issue.reason.as_str())));
            issue
        })
        .collect()
}

/// The members of `list` in an earlier day's spot file that today's rows do
/// not carry, as list rows. Matched on ISIN; a member with none is left out.
/// Pure, O(members + rows).
fn members_to_add(earlier: &[SpotMember], list: &str, today: &[Constituent]) -> Vec<Constituent> {
    let have: HashSet<String> = today
        .iter()
        .filter(|c| c.index_name == list)
        .map(|c| c.isin.trim().to_uppercase())
        .collect();
    earlier
        .iter()
        .filter(|m| m.index_name == list && !m.isin.is_empty() && !have.contains(&m.isin))
        .map(|m| Constituent {
            index_name: list.to_owned(),
            symbol: m.symbol.clone(),
            isin: m.isin.clone(),
        })
        .collect()
}

/// One row of an earlier `dhan-ntm-spot-<date>.json`.
#[derive(serde::Deserialize)]
struct SpotMember {
    index_name: String,
    symbol: String,
    isin: String,
}

#[derive(serde::Deserialize)]
struct SpotFile {
    mappings: Vec<SpotMember>,
}

/// Checks every index list of the build for `date` against the last good day,
/// reports the short and missing ones by name, and saves the verdicts. With
/// `top_up` on, a short or missing spot list also gets the last good day's
/// members back. Called once per build attempt, before the lists are matched.
pub(crate) fn check_lists(date: &str, constituents: &mut Vec<Constituent>, top_up: bool) {
    tickvault_storage::off_worker::off_worker(|| {
        check_lists_in(Path::new(MAPPING_DIR), date, constituents, top_up);
    });
}

/// How many different names each list carries, by ISIN, or by symbol when a row
/// has none. A row sent twice counts once: a doubled file would otherwise raise
/// the last good count and make the next week's normal lists read short, and a
/// cut file sent twice would read whole. O(rows).
fn names_per_list(rows: &[Constituent]) -> BTreeMap<String, usize> {
    let mut seen: HashSet<(&str, String)> = HashSet::with_capacity(rows.len());
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for row in rows {
        let isin = row.isin.trim();
        let name = if isin.is_empty() {
            row.symbol.trim()
        } else {
            isin
        };
        if seen.insert((row.index_name.as_str(), name.to_uppercase())) {
            *counts.entry(row.index_name.clone()).or_insert(0) += 1;
        }
    }
    counts
}

fn check_lists_in(base: &Path, date: &str, constituents: &mut Vec<Constituent>, top_up: bool) {
    let Ok(day) = date.parse::<NaiveDate>() else {
        return;
    };
    let counts = names_per_list(constituents);
    let mut last_good: BTreeMap<String, usize> = BTreeMap::new();
    let mut last_good_spot: Option<(usize, NaiveDate)> = None;
    for (earlier_day, record) in earlier_records(base, day) {
        for list in &record.lists {
            let held = last_good.entry(list.name.clone()).or_insert(0);
            *held = (*held).max(list.count);
            if list.name == NTM_INDEX_NAME
                && list.count > 0
                && last_good_spot.is_none_or(|(count, _)| list.count >= count)
            {
                last_good_spot = Some((list.count, earlier_day));
            }
        }
    }
    let expected = INDEX_CONSTITUENCY_SLUGS.iter().map(|(name, _)| *name);
    let mut lists = judge_lists(expected, &counts, &last_good);
    let mut record = read_in(base, day).ok().flatten().unwrap_or_default();
    let refilled = keep_this_mornings(base, date, &record.lists, &mut lists, constituents);
    for list in &lists {
        match list.state {
            ListState::Short => error!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                source = "index_list_short",
                date,
                list = %list.name,
                names = list.count,
                last_good = list.last_good,
                spot_list = list.name == NTM_INDEX_NAME,
                "an index list lost more than a quarter of its names. If it is the spot list, \
                 the stocks it dropped are not recorded today"
            ),
            ListState::Missing => warn!(
                source = "index_list_missing",
                date,
                list = %list.name,
                last_good = list.last_good,
                "an index list did not arrive"
            ),
            ListState::Ok | ListState::NoHistory => {}
        }
    }
    let spot_is_cut = lists.iter().any(|l| {
        l.name == NTM_INDEX_NAME && matches!(l.state, ListState::Short | ListState::Missing)
    });
    let topped_up =
        spot_is_cut && top_up && top_up_spot_list(base, date, last_good_spot, constituents);
    record.date_ist = day.to_string();
    record.lists = lists;
    record.spot_topped_up = refilled || topped_up;
    save_in(base, day, &record);
}

/// Puts back what an earlier build of the same day (`earlier`, its verdicts)
/// already had: a list that arrived whole then and lost more than a quarter of
/// its names since keeps its first verdict. The spot list keeps it only when
/// this morning's spot file fills the hole; `true` when it did. O(lists +
/// spot list), cold.
fn keep_this_mornings(
    base: &Path,
    date: &str,
    earlier: &[ListVerdict],
    lists: &mut [ListVerdict],
    constituents: &mut Vec<Constituent>,
) -> bool {
    let mut refilled = false;
    for list in lists {
        let Some(first) = earlier.iter().find(|e| {
            e.name == list.name
                && matches!(e.state, ListState::Ok | ListState::NoHistory)
                && lost_more_than_a_quarter(e.count, list.count)
        }) else {
            continue;
        };
        if list.name == NTM_INDEX_NAME {
            let members = spot_members(base, date)
                .map(|held| members_to_add(&held, NTM_INDEX_NAME, constituents))
                .unwrap_or_default();
            if lost_more_than_a_quarter(first.count, list.count.saturating_add(members.len())) {
                continue;
            }
            constituents.extend(members);
            refilled = true;
        }
        warn!(
            source = "index_list_kept_from_first_build",
            date,
            list = %list.name,
            names = list.count,
            first_build = first.count,
            "an index list came back cut or not at all, and an earlier build today had it whole: \
             the day keeps that verdict, and the spot list its names"
        );
        list.clone_from(first);
    }
    refilled
}

/// The rows of the spot file of `date`, `None` when it does not read.
fn spot_members(base: &Path, date: &str) -> Option<Vec<SpotMember>> {
    let bytes = read_bounded(&spot_path(base, date), SPOT_LIST_READ_CAP_BYTES)
        .ok()
        .flatten()?;
    let file: SpotFile = serde_json::from_slice(&bytes).ok()?;
    Some(file.mappings)
}

/// Where the spot file of `date` is under `base`.
fn spot_path(base: &Path, date: &str) -> std::path::PathBuf {
    base.join(ntm_spot_artifact_path(date).file_name().unwrap_or_default())
}

/// Adds the last good day's members back to the spot list; `false` when none
/// was added.
fn top_up_spot_list(
    base: &Path,
    date: &str,
    last_good: Option<(usize, NaiveDate)>,
    constituents: &mut Vec<Constituent>,
) -> bool {
    let Some((_, day)) = last_good else {
        warn!(
            source = "spot_list_top_up_no_history",
            date, "the spot list is cut and no earlier list is on file, so nothing was added"
        );
        return false;
    };
    let members = spot_members(base, &day.to_string())
        .map(|held| members_to_add(&held, NTM_INDEX_NAME, constituents));
    match members {
        Some(members) => {
            info!(
                date,
                from_day = %day,
                added = members.len(),
                "the spot list was cut: the missing members of the last good list were added back"
            );
            let added = !members.is_empty();
            constituents.extend(members);
            added
        }
        None => {
            error!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                source = "spot_list_top_up_unreadable",
                date,
                path = %spot_path(base, &day.to_string()).display(),
                "the spot list is cut and the last good list cannot be read, so nothing was added"
            );
            false
        }
    }
}

/// Names every stock that did not match cleanly in the build for `date`, once
/// a day each, and saves them. Called once per build attempt, right after the
/// lists are matched.
pub(crate) fn check_names(date: &str, master: &[MasterRow], outcome: &JoinOutcome) {
    tickvault_storage::off_worker::off_worker(|| {
        check_names_in(Path::new(MAPPING_DIR), date, master, outcome);
    });
}

fn check_names_in(base: &Path, date: &str, master: &[MasterRow], outcome: &JoinOutcome) {
    let Ok(day) = date.parse::<NaiveDate>() else {
        return;
    };
    let previous = earlier_records(base, day)
        .into_iter()
        .rev()
        .map(|(_, record)| record)
        .find(|record| record.names_checked);
    let issues = name_issues(master, outcome, NTM_INDEX_NAME, previous.as_ref());
    let mut record = read_in(base, day).ok().flatten().unwrap_or_default();
    log_new_names(date, &issues, &record.issues);
    record.date_ist = day.to_string();
    record.names_checked = true;
    record.issues = issues;
    save_in(base, day, &record);
}

/// One line per name an earlier attempt today did not already log, at most
/// [`NAMES_LOGGED`], the ones that need attention first.
fn log_new_names(date: &str, issues: &[NameIssue], already: &[NameIssue]) {
    let mut fresh: Vec<&NameIssue> = issues
        .iter()
        .filter(|i| {
            !already
                .iter()
                .any(|a| a.symbol == i.symbol && a.reason == i.reason)
        })
        .collect();
    fresh.sort_by_key(|i| !i.needs_attention());
    for issue in fresh.iter().take(NAMES_LOGGED) {
        if issue.needs_attention() {
            error!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                source = "coverage_name",
                date,
                symbol = %issue.symbol,
                isin = %issue.isin,
                reason = %issue.reason,
                detail = %issue.detail,
                lists = issue.lists,
                fno = issue.fno,
                new_today = ?issue.new_today,
                "a stock with derivatives, or one that was fine yesterday, has a name problem today"
            );
        } else {
            warn!(
                source = "coverage_name",
                date,
                symbol = %issue.symbol,
                isin = %issue.isin,
                reason = %issue.reason,
                detail = %issue.detail,
                lists = issue.lists,
                "a stock on an index list has a name problem"
            );
        }
    }
    if fresh.len() > NAMES_LOGGED {
        warn!(
            source = "coverage_name",
            date,
            not_logged = fresh.len() - NAMES_LOGGED,
            "more names have a problem than are logged; all of them are in the day's names file"
        );
    }
}

/// The records of the [`KEEP_DAYS`] days before `day`, oldest first. An
/// unreadable one is skipped (it only makes the comparison weaker).
fn earlier_records(base: &Path, day: NaiveDate) -> Vec<(NaiveDate, NamesRecord)> {
    let oldest = chrono::TimeDelta::try_days(KEEP_DAYS)
        .and_then(|keep| day.checked_sub_signed(keep))
        .unwrap_or(day);
    dated_files(base, FILE_PREFIX, FILE_SUFFIX)
        .into_iter()
        .filter(|(d, _)| *d < day && *d >= oldest)
        .filter_map(|(d, _)| read_in(base, d).ok().flatten().map(|record| (d, record)))
        .collect()
}

/// The names file of `date_ist`. `Ok(None)` when the morning build never got
/// as far as writing one.
///
/// # Errors
/// The file exists and cannot be read.
pub fn read_names_record(date_ist: NaiveDate) -> std::io::Result<Option<NamesRecord>> {
    tickvault_storage::off_worker::off_worker(|| read_in(Path::new(MAPPING_DIR), date_ist))
}

/// Whether the spot list matched on `date` holds names of an earlier day
/// (`[dhan_universe] short_spot_list_uses_last_good`). Such a list says nothing
/// about who is in the index that day. `false` with no names file. Blocking.
///
/// # Errors
/// The day's names file exists and cannot be read.
pub(crate) fn spot_list_was_topped_up(base: &Path, date: &str) -> std::io::Result<bool> {
    let Ok(day) = date.parse::<NaiveDate>() else {
        return Ok(false);
    };
    Ok(read_in(base, day)?.is_some_and(|record| record.spot_topped_up))
}

fn read_in(base: &Path, day: NaiveDate) -> std::io::Result<Option<NamesRecord>> {
    let path = dated_path(base, FILE_PREFIX, day, FILE_SUFFIX);
    let Some(bytes) = read_bounded(&path, READ_CAP_BYTES)? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

fn save_in(base: &Path, day: NaiveDate, record: &NamesRecord) {
    let path = dated_path(base, FILE_PREFIX, day, FILE_SUFFIX);
    let written = serde_json::to_vec(record)
        .map_err(std::io::Error::other)
        .and_then(|bytes| write_atomic(&path, &bytes));
    match written {
        Ok(()) => sweep_dated(base, FILE_PREFIX, FILE_SUFFIX, day, KEEP_DAYS),
        Err(err) => error!(
            code = ErrorCode::WsGapSubscriptionBatching.code_str(),
            source = "coverage_names_write",
            date = %day,
            %err,
            "the morning's names file was not written, so tonight's coverage report cannot \
             list the names"
        ),
    }
}

#[cfg(test)]
#[path = "coverage_names_tests.rs"]
mod tests;
