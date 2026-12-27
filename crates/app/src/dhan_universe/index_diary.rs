//! The index diary's decisions: which company joined or left which NSE index,
//! by comparing one day's lists with the last good ones. Pure; the disk,
//! bucket and database half is `index_diary_run`.
//!
//! What it refuses to guess:
//! * a list that did not arrive says nothing about its members;
//! * a list that lost more members than it plausibly can (see
//!   [`MAX_NET_LOSS_DIVISOR`]) is held, and believed only when a later day
//!   brings the same members again;
//! * the same ISIN under a new ticker is a rename, and the same ticker under a
//!   new ISIN is an ISIN change: neither is a departure.
//!
//! A stock that was on a list but matched no instrument is still a member.
//!
//! Complexity: O(rows log rows) over about 4,600 rows, once a day, off the
//! price path.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::JoinOutcome;
use tickvault_storage::index_constituency_persistence::{
    IndexExpiryScope, ListedBy, ListedUnmatched,
};
use tickvault_storage::index_membership_changes_persistence::{
    LIST_ROW_MEMBER_KEY, MembershipChange,
};

/// A list may lose, net of joiners, one member or a tenth of its members in one
/// day before it is held. Our own plausibility limit, not an exchange rule: a
/// real larger cut is recorded one day later, under the day it first showed.
const MAX_NET_LOSS_DIVISOR: usize = 10;

/// Version of the saved state's shape.
const STATE_VERSION: u32 = 1;

use super::BSE_INDEX_ROW_NAME;

/// `index_name` the mapping file gives the NSE indices themselves; not a list.
const INDEX_ROW_NAME: &str = "NSE_INDEX";

/// One company on one list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Member {
    pub(super) isin: String,
    pub(super) symbol: String,
    /// `None` when the stock matched no instrument that day.
    pub(super) security_id: Option<u64>,
}

/// One list, keyed by [`member_key`].
pub(super) type Members = BTreeMap<String, Member>;
/// Every list that arrived on one day, by index name. Never holds an empty one.
pub(super) type Lists = BTreeMap<String, Members>;

/// The last believed list of one index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct IndexBaseline {
    /// The day of that list.
    pub(super) date: String,
    pub(super) members: Members,
    /// A shorter list seen since, waiting for a second day to confirm it.
    pub(super) held: Option<HeldList>,
}

/// A list too short to believe on its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HeldList {
    pub(super) first_seen: String,
    pub(super) keys: BTreeSet<String>,
}

/// Everything the diary remembers between days.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DiaryState {
    version: u32,
    /// The newest day read so far.
    pub(super) last_date: String,
    pub(super) indices: BTreeMap<String, IndexBaseline>,
}

impl DiaryState {
    /// A diary with no day in it yet.
    pub(super) fn empty() -> Self {
        Self {
            version: STATE_VERSION,
            last_date: String::new(),
            indices: BTreeMap::new(),
        }
    }

    /// Reads a saved state, refusing an unknown version.
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, String> {
        let state: Self = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if state.version != STATE_VERSION {
            return Err(format!("unknown version {}", state.version));
        }
        Ok(state)
    }
}

/// What to do with one index's list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ListVerdict {
    /// First list ever read for this index.
    Start,
    /// This day (or a later one) is already in the diary.
    AlreadyRecorded,
    /// Believe it. `effective` is the day the list first looked like this.
    Accept { effective: String },
    /// Too short to believe yet.
    Hold { first_seen: String },
}

/// One line of the diary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DiaryEntry {
    /// The day it happened, `YYYY-MM-DD`.
    pub(super) date: String,
    pub(super) index_name: String,
    pub(super) member_key: String,
    pub(super) change: MembershipChange,
    pub(super) member: Member,
    pub(super) other_isin: String,
    pub(super) other_symbol: String,
    /// The day it was compared with; empty when there was none.
    pub(super) compared_with: String,
}

/// The result of reading one day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DayOutcome {
    pub(super) entries: Vec<DiaryEntry>,
    pub(super) state: DiaryState,
    pub(super) missing: Vec<String>,
    pub(super) held: Vec<String>,
}

/// Who a member is: its ISIN, or its ticker when the list gave no ISIN.
pub(super) fn member_key(isin: &str, symbol: &str) -> String {
    if isin.is_empty() {
        format!("SYMBOL:{symbol}")
    } else {
        isin.to_owned()
    }
}

/// Adds one row to its list. The first row wins on a repeat; a row that names
/// nobody is dropped.
fn add_member(lists: &mut Lists, index_name: &str, member: Member) {
    if index_name.is_empty() || (member.isin.is_empty() && member.symbol.is_empty()) {
        return;
    }
    lists
        .entry(index_name.to_owned())
        .or_default()
        .entry(member_key(&member.isin, &member.symbol))
        .or_insert(member);
}

/// The lists of a finished join, matched and unmatched rows alike.
pub(super) fn lists_from_outcome(outcome: &JoinOutcome) -> Lists {
    let mut lists = Lists::new();
    for r in &outcome.resolved {
        let member = Member {
            isin: r.isin.clone(),
            symbol: r.symbol.clone(),
            security_id: Some(r.security_id),
        };
        add_member(&mut lists, &r.index_name, member);
    }
    for u in &outcome.unresolved {
        let member = Member {
            isin: u.isin.clone(),
            symbol: u.symbol.clone(),
            security_id: None,
        };
        add_member(&mut lists, &u.index_name, member);
    }
    lists
}

/// The parts of `dhan-nse-mapping-<date>.json` the diary reads.
#[derive(Deserialize)]
struct MappingFile {
    trading_date_ist: String,
    unresolved: usize,
    unresolved_detail: Vec<String>,
    mappings: Vec<MappingRow>,
}

#[derive(Deserialize)]
struct MappingRow {
    index_name: String,
    symbol: String,
    isin: String,
    security_id: u64,
    exchange_segment: u8,
}

/// The lists in one day's mapping file. `known` are the index names this app
/// asks for.
///
/// Refuses the whole file on any part it cannot read: a listed stock dropped
/// here would be written down as having left.
pub(super) fn parse_mapping_file(
    bytes: &[u8],
    date: &str,
    known: &[&str],
) -> Result<Lists, String> {
    let file: MappingFile = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if file.trading_date_ist != date {
        return Err(format!(
            "the file says {}, its name says {date}",
            file.trading_date_ist
        ));
    }
    if file.unresolved != file.unresolved_detail.len() {
        return Err(format!(
            "{} unmatched stocks but {} are named",
            file.unresolved,
            file.unresolved_detail.len()
        ));
    }
    let mut names: BTreeSet<&str> = known.iter().copied().collect();
    let mut lists = Lists::new();
    for row in &file.mappings {
        if row.index_name == INDEX_ROW_NAME || row.index_name == BSE_INDEX_ROW_NAME {
            if row.exchange_segment != ExchangeSegment::IdxI.binary_code() {
                return Err(format!(
                    "{} on {} is in segment {}, not IDX_I",
                    row.symbol, row.index_name, row.exchange_segment
                ));
            }
            continue;
        }
        if row.exchange_segment != ExchangeSegment::NseEquity.binary_code() {
            return Err(format!(
                "{} on {} is in segment {}, not NSE equity",
                row.symbol, row.index_name, row.exchange_segment
            ));
        }
        names.insert(&row.index_name);
        let member = Member {
            isin: row.isin.clone(),
            symbol: row.symbol.clone(),
            security_id: Some(row.security_id),
        };
        add_member(&mut lists, &row.index_name, member);
    }
    for detail in &file.unresolved_detail {
        let (index_name, member) = parse_unmatched(detail, &names)
            .ok_or_else(|| format!("cannot read the unmatched stock {detail:?}"))?;
        add_member(&mut lists, index_name, member);
    }
    if lists.is_empty() {
        return Err("no list in the file".to_owned());
    }
    Ok(lists)
}

/// Reads `<index>/<symbol> (<isin>) <reason>`, the text `write_broad_mapping`
/// writes for an unmatched stock. An index name can itself hold a `/`, so it is
/// the longest known name that fits.
fn parse_unmatched<'n>(detail: &str, names: &BTreeSet<&'n str>) -> Option<(&'n str, Member)> {
    let index_name = names
        .iter()
        .copied()
        .filter(|n| {
            detail
                .strip_prefix(*n)
                .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|n| n.len())?;
    let rest = detail.strip_prefix(index_name)?.strip_prefix('/')?;
    let (symbol, rest) = rest.split_once(" (")?;
    let (isin, _reason) = rest.split_once(") ")?;
    if isin.is_empty() && symbol.is_empty() {
        return None;
    }
    let member = Member {
        isin: isin.to_owned(),
        symbol: symbol.to_owned(),
        security_id: None,
    };
    Some((index_name, member))
}

/// Gives a member the ISIN it had before when today's row has none, so a blank
/// cell does not read as a change of company.
fn keep_known_isins(base: &Members, today: Members) -> Members {
    if today.values().all(|m| !m.isin.is_empty()) {
        return today;
    }
    let known: BTreeMap<&str, &str> = base
        .values()
        .filter(|m| !m.isin.is_empty() && !m.symbol.is_empty())
        .map(|m| (m.symbol.as_str(), m.isin.as_str()))
        .collect();
    let (blank, mut out): (Members, Members) =
        today.into_iter().partition(|(_, m)| m.isin.is_empty());
    for mut member in blank.into_values() {
        if let Some(isin) = known.get(member.symbol.as_str())
            && !out.contains_key(*isin)
        {
            member.isin = (*isin).to_owned();
        }
        out.insert(member_key(&member.isin, &member.symbol), member);
    }
    out
}

/// Judges one index's list for `date`. Dates are `YYYY-MM-DD`, so text order is
/// date order.
fn judge_list(base: Option<&IndexBaseline>, today: &Members, date: &str) -> ListVerdict {
    let Some(base) = base else {
        return ListVerdict::Start;
    };
    if date <= base.date.as_str() {
        return ListVerdict::AlreadyRecorded;
    }
    let allowed = (base.members.len() / MAX_NET_LOSS_DIVISOR).max(1);
    if base.members.len().saturating_sub(today.len()) <= allowed {
        return ListVerdict::Accept {
            effective: date.to_owned(),
        };
    }
    match &base.held {
        Some(held) if held.keys.iter().eq(today.keys()) => {
            let first_seen = held.first_seen.clone();
            if first_seen.as_str() < date {
                ListVerdict::Accept {
                    effective: first_seen,
                }
            } else {
                ListVerdict::Hold { first_seen }
            }
        }
        _ => ListVerdict::Hold {
            first_seen: date.to_owned(),
        },
    }
}

/// The arrived lists that may NOT be used today to decide who left: they came
/// back too short. Used by the current-state table's expiry pass.
pub(super) fn lists_to_hold(state: &DiaryState, lists: &Lists, date: &str) -> BTreeSet<String> {
    lists
        .iter()
        .filter(|(name, members)| {
            let Some(base) = state.indices.get(*name) else {
                return false;
            };
            let today = keep_known_isins(&base.members, (*members).clone());
            matches!(
                judge_list(Some(base), &today, date),
                ListVerdict::Hold { .. }
            )
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Which rows of the current-state table today's build may mark as left: the
/// lists that arrived and are not held, less every stock that was listed but
/// matched no instrument.
pub(super) fn expiry_scope(outcome: &JoinOutcome, held: &BTreeSet<String>) -> IndexExpiryScope {
    let mut lists: BTreeSet<&str> = outcome
        .resolved
        .iter()
        .map(|r| r.index_name.as_str())
        .chain(outcome.unresolved.iter().map(|u| u.index_name.as_str()))
        .filter(|name| !held.contains(*name))
        .collect();
    // A row that names nobody could be anyone on that list.
    for u in &outcome.unresolved {
        if u.isin.is_empty() && u.symbol.is_empty() {
            lists.remove(u.index_name.as_str());
        }
    }
    let mut listed_unmatched = Vec::new();
    for u in &outcome.unresolved {
        if !lists.contains(u.index_name.as_str()) {
            continue;
        }
        for (by, value) in [(ListedBy::Isin, &u.isin), (ListedBy::Symbol, &u.symbol)] {
            if !value.is_empty() {
                listed_unmatched.push(ListedUnmatched {
                    index_name: u.index_name.clone(),
                    by,
                    value: value.clone(),
                });
            }
        }
    }
    IndexExpiryScope {
        lists: lists.into_iter().map(str::to_owned).collect(),
        listed_unmatched,
    }
}

/// What changed between two lists of one index, by member key.
fn diff_members(old: &Members, new: &Members) -> Vec<Change> {
    let mut out = Vec::new();
    for (key, now) in new {
        if let Some(before) = old.get(key)
            && before.symbol != now.symbol
            && !now.symbol.is_empty()
        {
            out.push(Change {
                key: key.clone(),
                change: MembershipChange::Renamed,
                member: now.clone(),
                other_isin: String::new(),
                other_symbol: before.symbol.clone(),
            });
        }
    }
    let mut came: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for (key, now) in new.iter().filter(|(k, _)| !old.contains_key(*k)) {
        came.entry(now.symbol.as_str()).or_default().push(key);
    }
    for (key, before) in old.iter().filter(|(k, _)| !new.contains_key(*k)) {
        let same_ticker = if before.symbol.is_empty() {
            None
        } else {
            came.get_mut(before.symbol.as_str())
                .and_then(Vec::pop)
                .and_then(|new_key| new.get_key_value(new_key))
        };
        let Some((new_key, now)) = same_ticker else {
            out.push(Change::plain(key, MembershipChange::Left, before));
            continue;
        };
        out.push(Change {
            other_isin: now.isin.clone(),
            ..Change::plain(key, MembershipChange::IsinReplaced, before)
        });
        out.push(Change {
            other_isin: before.isin.clone(),
            ..Change::plain(new_key, MembershipChange::IsinChanged, now)
        });
    }
    for key in came.into_values().flatten() {
        if let Some(now) = new.get(key) {
            out.push(Change::plain(key, MembershipChange::Joined, now));
        }
    }
    out.sort_by(|a, b| (a.change, &a.key).cmp(&(b.change, &b.key)));
    out
}

/// One change to one member.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Change {
    key: String,
    change: MembershipChange,
    member: Member,
    other_isin: String,
    other_symbol: String,
}

impl Change {
    fn plain(key: &str, change: MembershipChange, member: &Member) -> Self {
        Self {
            key: key.to_owned(),
            change,
            member: member.clone(),
            other_isin: String::new(),
            other_symbol: String::new(),
        }
    }
}

/// Reads one day into the diary. `expected` are the lists asked for that day.
///
/// Reading a day again adds nothing for a list already recorded, so a restart
/// is safe; a list that arrived only on the second build of a day is still
/// taken. Days must be given oldest first.
pub(super) fn process_day(
    state: &DiaryState,
    date: &str,
    lists: Lists,
    expected: &[&str],
) -> DayOutcome {
    let mut next = state.clone();
    let mut entries = Vec::new();
    let mut missing = Vec::new();
    let mut held = Vec::new();

    for name in expected {
        let recorded = state
            .indices
            .get(*name)
            .is_some_and(|b| b.date.as_str() >= date);
        if !lists.contains_key(*name) && !recorded {
            missing.push((*name).to_owned());
            entries.push(list_entry(state, name, date, MembershipChange::ListMissing));
        }
    }

    for (name, members) in lists {
        let base = state.indices.get(&name);
        let members = match base {
            Some(b) => keep_known_isins(&b.members, members),
            None => members,
        };
        let (day, changes) = match (judge_list(base, &members, date), base) {
            (ListVerdict::AlreadyRecorded, _) => continue,
            (ListVerdict::Hold { first_seen }, _) => {
                entries.push(list_entry(state, &name, date, MembershipChange::ListHeld));
                if let Some(b) = next.indices.get_mut(&name) {
                    b.held = Some(HeldList {
                        first_seen,
                        keys: members.keys().cloned().collect(),
                    });
                }
                held.push(name);
                continue;
            }
            (ListVerdict::Accept { effective }, Some(b)) => {
                (effective, diff_members(&b.members, &members))
            }
            (ListVerdict::Start | ListVerdict::Accept { .. }, _) => {
                let start = members
                    .iter()
                    .map(|(key, m)| Change::plain(key, MembershipChange::Start, m))
                    .collect();
                (date.to_owned(), start)
            }
        };
        let compared_with = base.map(|b| b.date.clone()).unwrap_or_default();
        entries.extend(changes.into_iter().map(|c| DiaryEntry {
            date: day.clone(),
            index_name: name.clone(),
            member_key: c.key,
            change: c.change,
            member: c.member,
            other_isin: c.other_isin,
            other_symbol: c.other_symbol,
            compared_with: compared_with.clone(),
        }));
        next.indices.insert(
            name,
            IndexBaseline {
                date: date.to_owned(),
                members,
                held: None,
            },
        );
    }

    if next.last_date.as_str() < date {
        next.last_date = date.to_owned();
    }
    DayOutcome {
        entries,
        state: next,
        missing,
        held,
    }
}

/// A line about a whole list.
fn list_entry(state: &DiaryState, name: &str, date: &str, change: MembershipChange) -> DiaryEntry {
    DiaryEntry {
        date: date.to_owned(),
        index_name: name.to_owned(),
        member_key: LIST_ROW_MEMBER_KEY.to_owned(),
        change,
        member: Member {
            isin: String::new(),
            symbol: String::new(),
            security_id: None,
        },
        other_isin: String::new(),
        other_symbol: String::new(),
        compared_with: state
            .indices
            .get(name)
            .map(|b| b.date.clone())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
#[path = "index_diary_tests.rs"]
mod tests;
