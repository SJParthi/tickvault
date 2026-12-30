//! Canonical index/F&O enrichment and full-universe filtering before pagination.
//! Reads existing daily artifacts and captured ticks only. No subscription,
//! broker request, strategy activation or database write.
//!
//! Plan PR MV (2026-11-06): the route builds ONE movers universe (one QuestDB
//! query over the union of today's F&O list and index-membership list, plus
//! both lists) and answers every filter from it with the shared pure
//! [`select`]; the universe is cached for 2 s, so a sort, page or filter
//! change inside that window reads no file and runs no query. After the close
//! a second bounded query gives each stock its official closing price
//! (`official_close`). The app
//! publishes the same universe for the operator Lambda
//! ([`build_live_universe`]). The per-filter path this replaced is kept as the
//! test oracle (`oracle` module) and a property test proves the two equal.
//!
//! Complexity: cold path. Per build O(list rows) to read the lists and one
//! bounded query. A cached-universe request still scans the input. Ranking
//! takes O(m + p log p) comparisons for m matches and a page of p ≤ 20 rows.
use super::fno_stocks::{self, FnoStocksInputs, FnoUnderlyings, QueryFailure, TickRow};
use crate::response_cache::cached_json_response;
use crate::state::SharedAppState;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_NSE_EQ, INDEX_CONSTITUENCY_SLUGS, IST_UTC_OFFSET_SECONDS_I64,
};
#[cfg(test)]
use tickvault_common::operator_movers_universe::select;
use tickvault_common::operator_movers_universe::{
    ListedStock, MAX_DAILY_MAPPING_BYTES, MAX_MTF_HISTORY_INTERVALS, MAX_UNIVERSE_PRICE_ROWS,
    MoversUniverse, MtfTerms, PriceRow, StockIndices, UNIVERSE_DEFAULT_WINDOW_SECS,
    UNIVERSE_FORMAT_VERSION, UniverseMembership, UniversePrices, ist_date_of_epoch, select_json,
    snapshot_deadline,
};
use tickvault_common::operator_movers_wire::{BridgeError, MAX_SOURCE_BYTES, MAX_SOURCE_ROWS};
use tickvault_common::operator_stock_movers_wire::{
    Filter, MAX_INDEX_NAME_BYTES, MAX_INDEX_NAMES, Reply,
};

/// Existing writer path, pinned against app::dhan_universe by an integration test.
pub const INDEX_MAPPING_PREFIX: &str = "dhan-nse-mapping-";
const MAX_MAPPING_ROWS: usize = 32_768;
const CACHE_TTL_SECONDS: u64 = 2;
const QUERY_TIMEOUT_SECONDS: u64 = 3;
const CACHE_TTL: Duration = Duration::from_secs(CACHE_TTL_SECONDS);
/// How long the price rows of a SETTLED closed read (a chosen past minute, or
/// the day after its close) are reused (2026-12-24). That read covers the
/// session from 09:15, up to a whole day of `ticks` (19,902,119 rows on
/// 2026-12-23), and with the 2 s slot alone every sort, page and filter click
/// ran it again. Same bound as the publisher's `CLOSED_REUSE_MAX_SECS`. The
/// day's stock lists are reused with the rows, for as long.
const SETTLED_REUSE_TTL_SECONDS: u64 = 60;
pub(super) const SETTLED_REUSE_TTL: Duration = Duration::from_secs(SETTLED_REUSE_TTL_SECONDS);
/// A closed window is settled once it ended this long ago, so rows still being
/// applied by the database are not frozen out of a first look.
pub(super) const SETTLED_AFTER_SECS: i64 = 300;
const QUERY_TIMEOUT: Duration = Duration::from_secs(QUERY_TIMEOUT_SECONDS);
/// Body bound of the union query: two lists' worth of rows.
const UNIVERSE_SOURCE_BYTES: usize = 2 * MAX_SOURCE_BYTES;

/// One cached universe: built at, the `as_of` it was built for (`None` =
/// live), the universe, its reply deadline and the session state it saw.
type CachedUniverse = (Instant, Option<String>, Arc<MoversUniverse>, i64, bool);

#[derive(Default)]
pub(crate) struct MoversCache {
    slot: tokio::sync::Mutex<Option<CachedUniverse>>,
}
struct MappingArtifact {
    trading_date_ist: String,
    resolved: usize,
    unresolved: usize,
    mappings: Vec<MappingEntry>,
    mtf: MappingMtfFields,
}

/// Preserve optional MTF field occurrences until conflicts have been checked.
/// Ordinary quote and index memberships survive a malformed auxiliary receipt.
#[derive(Default)]
struct MappingMtfFields {
    mtf_leverage_by_security_id: Option<serde_json::Value>,
    mtf_observed_at_epoch_secs: Option<serde_json::Value>,
    mtf_source_modified_at_epoch_secs: Option<serde_json::Value>,
    mtf_history: Option<serde_json::Value>,
    // The outer option records an occurrence, including a legacy explicit null.
    mtf_last_refresh_epoch_secs: Option<Option<i64>>,
    mtf_latest_source_modified_at_epoch_secs: Option<Option<i64>>,
    ambiguous: bool,
}

impl<'de> Deserialize<'de> for MappingArtifact {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;
        impl<'de> serde::de::Visitor<'de> for FieldsVisitor {
            type Value = MappingArtifact;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("dated stock mapping with optional broker receipt")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::Error;
                use tickvault_common::mtf_receipt_json::{MtfHistory, MtfLeverage, MtfScalar};

                let (mut date, mut resolved, mut unresolved, mut mappings) =
                    (None, None, None, None);
                let mut mtf = MappingMtfFields::default();
                while let Some(key) = map.next_key::<String>()? {
                    let (slot, value) = match key.as_str() {
                        "trading_date_ist" => {
                            read_required(&mut map, &mut date, "trading_date_ist")?;
                            continue;
                        }
                        "resolved" => {
                            read_required(&mut map, &mut resolved, "resolved")?;
                            continue;
                        }
                        "unresolved" => {
                            read_required(&mut map, &mut unresolved, "unresolved")?;
                            continue;
                        }
                        "mappings" => {
                            read_required(&mut map, &mut mappings, "mappings")?;
                            continue;
                        }
                        "mtf_leverage_by_security_id" => (
                            &mut mtf.mtf_leverage_by_security_id,
                            map.next_value::<MtfLeverage>()?.0,
                        ),
                        "mtf_history" => (&mut mtf.mtf_history, map.next_value::<MtfHistory>()?.0),
                        "mtf_observed_at_epoch_secs" => (
                            &mut mtf.mtf_observed_at_epoch_secs,
                            map.next_value::<MtfScalar>()?.0,
                        ),
                        "mtf_source_modified_at_epoch_secs" => (
                            &mut mtf.mtf_source_modified_at_epoch_secs,
                            map.next_value::<MtfScalar>()?.0,
                        ),
                        "mtf_last_refresh_epoch_secs"
                        | "mtf_latest_source_modified_at_epoch_secs" => {
                            let stamp = map.next_value::<Option<MtfScalar>>()?;
                            let seconds = stamp.as_ref().and_then(|s| s.0.as_i64());
                            let slot = if key == "mtf_last_refresh_epoch_secs" {
                                &mut mtf.mtf_last_refresh_epoch_secs
                            } else {
                                &mut mtf.mtf_latest_source_modified_at_epoch_secs
                            };
                            mtf.ambiguous |= slot.replace(seconds).is_some()
                                || (stamp.is_some() && seconds.is_none());
                            continue;
                        }
                        _ => {
                            // A historical interval's end never belongs to a current receipt.
                            mtf.ambiguous |= key == "mtf_valid_before_epoch_secs";
                            map.next_value::<serde::de::IgnoredAny>()?;
                            continue;
                        }
                    };
                    mtf.ambiguous |= slot.replace(value).is_some();
                }
                Ok(MappingArtifact {
                    trading_date_ist: date
                        .ok_or_else(|| A::Error::missing_field("trading_date_ist"))?,
                    resolved: resolved.ok_or_else(|| A::Error::missing_field("resolved"))?,
                    unresolved: unresolved.ok_or_else(|| A::Error::missing_field("unresolved"))?,
                    mappings: mappings.ok_or_else(|| A::Error::missing_field("mappings"))?,
                    mtf,
                })
            }
        }
        de.deserialize_map(FieldsVisitor)
    }
}

fn read_required<'de, A: serde::de::MapAccess<'de>, T: Deserialize<'de>>(
    map: &mut A,
    slot: &mut Option<T>,
    field: &'static str,
) -> Result<(), A::Error> {
    if slot.is_some() {
        return Err(serde::de::Error::duplicate_field(field));
    }
    *slot = Some(map.next_value()?);
    Ok(())
}

/// A previously verified set of terms is usable from observation until the
/// next refresh first superseded it, even when that refresh found no terms.
#[derive(Debug)]
struct HistoricalMtfTerms {
    terms: MtfTerms,
    valid_before_epoch_secs: i64,
}

fn parse_mtf_terms(
    date: &str,
    observed: Option<i64>,
    modified: Option<i64>,
    entries: Option<&serde_json::Value>,
) -> Option<MtfTerms> {
    let observed = observed?;
    let modified = modified?;
    if modified > observed
        || [observed, modified]
            .into_iter()
            .any(|t| ist_date_of_epoch(t).as_deref() != Some(date))
    {
        return None;
    }
    let entries = entries?.as_object()?;
    if entries.is_empty() || entries.len() > MAX_MAPPING_ROWS {
        return None;
    }
    let leverage_by_security_id = entries
        .iter()
        .filter_map(|(key, value)| {
            let id: u64 = key.parse().ok()?;
            let n = value.as_f64()?;
            (id > 0 && id.to_string() == *key && (n == 0.0 || (n.is_finite() && n >= 1.0)))
                .then_some((id, n))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    (!leverage_by_security_id.is_empty()).then_some(MtfTerms {
        observed_at_epoch_secs: observed,
        leverage_by_security_id,
    })
}

impl MappingMtfFields {
    fn mtf_versions(&self, date: &str) -> Option<(Option<MtfTerms>, Vec<HistoricalMtfTerms>)> {
        if self.ambiguous {
            return None;
        }
        let observed = self
            .mtf_observed_at_epoch_secs
            .as_ref()
            .and_then(serde_json::Value::as_i64);
        let published = self
            .mtf_source_modified_at_epoch_secs
            .as_ref()
            .and_then(serde_json::Value::as_i64);
        let current = parse_mtf_terms(
            date,
            observed,
            published,
            self.mtf_leverage_by_security_id.as_ref(),
        );
        let mut prior_publication = None;
        let mut history = Vec::<HistoricalMtfTerms>::new();
        if let Some(value) = &self.mtf_history {
            let versions = value.as_array()?;
            if versions.len() > MAX_MTF_HISTORY_INTERVALS {
                return None;
            }
            for v in versions {
                let publication = v.get("mtf_source_modified_at_epoch_secs")?.as_i64()?;
                if prior_publication.is_some_and(|previous| publication < previous) {
                    return None;
                }
                prior_publication = Some(publication);
                let terms = parse_mtf_terms(
                    date,
                    v.get("mtf_observed_at_epoch_secs")
                        .and_then(serde_json::Value::as_i64),
                    Some(publication),
                    v.get("mtf_leverage_by_security_id"),
                )?;
                let until = v.get("mtf_valid_before_epoch_secs")?.as_i64()?;
                if until <= terms.observed_at_epoch_secs
                    || ist_date_of_epoch(until).as_deref() != Some(date)
                    || history
                        .last()
                        .is_some_and(|h| h.valid_before_epoch_secs > terms.observed_at_epoch_secs)
                {
                    return None;
                }
                history.push(HistoricalMtfTerms {
                    terms,
                    valid_before_epoch_secs: until,
                });
            }
        }
        // Historical cutoffs remain independently provable after a refresh with
        // missing terms, unless its declared observation overlaps their interval.
        if history
            .last()
            .is_some_and(|last| observed.is_some_and(|t| t < last.valid_before_epoch_secs))
            || (current.is_some()
                && published
                    .zip(prior_publication)
                    .is_some_and(|(new, old)| new < old))
        {
            return None;
        }
        if let Some(refresh) = self.mtf_last_refresh_epoch_secs.flatten() {
            // An unknown refresh is only an ordering witness. The marker itself
            // never starts an interval or supplies any security's leverage.
            if ist_date_of_epoch(refresh).as_deref() != Some(date)
                || current
                    .as_ref()
                    .is_some_and(|t| refresh < t.observed_at_epoch_secs)
                || history
                    .last()
                    .is_some_and(|h| refresh < h.valid_before_epoch_secs)
            {
                return None;
            }
        }
        // This watermark only constrains a receipt. It cannot supply missing terms.
        if let Some(watermark) = self.mtf_latest_source_modified_at_epoch_secs.flatten() {
            let refresh = self.mtf_last_refresh_epoch_secs.flatten()?;
            let verified = if current.is_some() {
                published
            } else {
                prior_publication
            };
            if ist_date_of_epoch(watermark).as_deref() != Some(date)
                || watermark > refresh
                || verified.is_some_and(|stamp| watermark < stamp)
            {
                return None;
            }
        }
        Some((current, history))
    }
}
#[derive(Deserialize)]
struct MappingEntry {
    index_name: String,
    symbol: String,
    security_id: u64,
    exchange_segment: u8,
}
#[derive(Debug)]
pub(super) struct Memberships {
    mtf: Option<MtfTerms>,
    mtf_history: Vec<HistoricalMtfTerms>,
    names: HashMap<(u64, u8), String>,
    indices: Vec<String>,
    by_stock: HashMap<(u64, u8), Vec<usize>>,
    partial: bool,
}
impl Memberships {
    fn mtf_at(&self, cutoff: i64) -> Option<&MtfTerms> {
        if let Some(current) = &self.mtf
            && current.observed_at_epoch_secs <= cutoff
        {
            return Some(current);
        }
        let next = self
            .mtf_history
            .partition_point(|item| item.valid_before_epoch_secs <= cutoff);
        let prior = self.mtf_history.get(next)?;
        (prior.terms.observed_at_epoch_secs <= cutoff).then_some(&prior.terms)
    }
}

/// Reads the day's index list, or says why it is refused.
fn parse_memberships(bytes: &[u8], date: &str) -> Result<Memberships, &'static str> {
    if bytes.len() > MAX_DAILY_MAPPING_BYTES {
        return Err("the file is too large");
    }
    let artifact: MappingArtifact =
        serde_json::from_slice(bytes).map_err(|_| "it does not parse")?;
    if artifact.trading_date_ist != date || artifact.mappings.len() > MAX_MAPPING_ROWS {
        return Err("another day's file, or too many rows");
    }
    let (mtf, mtf_history) = artifact.mtf.mtf_versions(date).unwrap_or_default();
    let equity_rows: Vec<_> = artifact
        .mappings
        .into_iter()
        .filter(|r| r.exchange_segment == EXCHANGE_SEGMENT_NSE_EQ)
        .collect();
    if equity_rows.len() != artifact.resolved || equity_rows.is_empty() {
        return Err("the row count is not the one the file states");
    }
    let mut names = HashMap::with_capacity(MAX_SOURCE_ROWS);
    let mut labels = BTreeSet::new();
    let mut pairs = HashSet::with_capacity(equity_rows.len());
    for row in &equity_rows {
        if row.security_id == 0
            || row.symbol.is_empty()
            || row.symbol.len() > 128
            || row.symbol.chars().any(char::is_control)
            || row.index_name.is_empty()
            || row.index_name.len() > MAX_INDEX_NAME_BYTES
            || row.index_name.chars().any(char::is_control)
            || !pairs.insert((row.security_id, row.index_name.as_str()))
        {
            return Err("a row with a bad id or name, or the same row twice");
        }
        let key = (row.security_id, row.exchange_segment);
        if names
            .insert(key, row.symbol.clone())
            .is_some_and(|held| held != row.symbol)
        {
            return Err("one stock under two names");
        }
        labels.insert(row.index_name.clone());
    }
    if names.len() > MAX_SOURCE_ROWS || labels.len() > MAX_INDEX_NAMES {
        return Err("too many stocks or indices");
    }
    let indices: Vec<String> = labels.into_iter().collect();
    let mut by_stock: HashMap<_, Vec<usize>> = HashMap::with_capacity(names.len());
    for row in equity_rows {
        let index = indices
            .binary_search(&row.index_name)
            .map_err(|_| "an index with no name")?;
        by_stock
            .entry((row.security_id, row.exchange_segment))
            .or_default()
            .push(index);
    }
    for row in by_stock.values_mut() {
        row.sort_unstable();
    }
    let partial = artifact.unresolved > 0
        || INDEX_CONSTITUENCY_SLUGS
            .iter()
            .any(|(name, _)| indices.binary_search_by(|s| s.as_str().cmp(name)).is_err());
    Ok(Memberships {
        mtf,
        mtf_history,
        names,
        indices,
        by_stock,
        partial,
    })
}

/// The two most recent membership files by path and observed metadata
/// (today's and one chosen other date), never a stale version of either.
static MEMBERSHIP_CACHE: fno_stocks::FileCache<Memberships> = fno_stocks::FileCache::new();
/// The last few files refused, so each is warned about once and not every poll.
static MEMBERSHIP_REFUSED: std::sync::Mutex<Vec<RefusedFile>> = std::sync::Mutex::new(Vec::new());
type RefusedFile = (std::path::PathBuf, u64, std::time::SystemTime);
const REFUSED_FILES_KEPT: usize = 8;

/// Warns the first time this version of a file is refused; `true` when it did.
/// While a file is refused every view that needs the index list is empty.
fn warn_refused_once(file: RefusedFile, reason: &str) -> bool {
    let mut seen = MEMBERSHIP_REFUSED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if seen.contains(&file) {
        return false;
    }
    tracing::warn!(
        path = %file.0.display(),
        reason,
        "the day's index list was refused: the Stocks pages that need it stay empty until it is \
         written again"
    );
    if seen.len() >= REFUSED_FILES_KEPT {
        seen.remove(0);
    }
    seen.push(file);
    true
}

pub(super) fn load_memberships(dir: &Path, date: &str) -> Option<Arc<Memberships>> {
    let path = dir.join(format!("{INDEX_MAPPING_PREFIX}{date}.json"));
    let mut file = super::debug::open_regular_nofollow(&path).ok()?;
    let metadata = file.metadata().ok()?;
    let modified = metadata.modified().ok()?;
    let refused = |reason| warn_refused_once((path.clone(), metadata.len(), modified), reason);
    if metadata.len() > MAX_DAILY_MAPPING_BYTES as u64 {
        refused("the file is too large");
        return None;
    }
    if let Some(data) = MEMBERSHIP_CACHE.get(&path, metadata.len(), modified) {
        return Some(data);
    }
    let bytes = super::debug::read_regular_file_capped(&mut file, MAX_DAILY_MAPPING_BYTES).ok()?;
    let data = match parse_memberships(&bytes, date) {
        Ok(data) => Arc::new(data),
        Err(reason) => {
            refused(reason);
            return None;
        }
    };
    MEMBERSHIP_CACHE.put(&path, metadata.len(), modified, Arc::clone(&data));
    Some(data)
}
fn cache_current(deadline: i64, captured_open: bool, now: i64, current_open: bool) -> bool {
    now < deadline && captured_open == current_open
}

/// When and what one universe build reads (the clock half of the old
/// per-filter `compute` + `compute_for_list`).
struct ReadPlan {
    /// UTC epoch seconds of the observation.
    observed: i64,
    /// Session open AND a live read.
    open: bool,
    /// The read instant: now, or the chosen minute (never after now).
    at: chrono::NaiveDateTime,
    /// `(start, end, closed)` of the query window; `None` before the day's
    /// 09:15 on a closed read (nothing is queried).
    window: Option<(chrono::NaiveDateTime, chrono::NaiveDateTime, bool)>,
    /// Actual price observations only, for securities in this date's F&O list.
    /// Membership does not certify the exchange's separate per-security CAS flag.
    auction_window: Option<(chrono::NaiveDateTime, chrono::NaiveDateTime)>,
}

/// NSE CM CAS FAQ v3 (Oct 23, §§72,81), revised FAQ effective Dec 7
/// (Nov 9, §§12,17). Collection does not produce continuous trades. Preserve
/// the last rolling window before collection and keep actual match times.
pub(super) fn cash_auction_window(
    at: chrono::NaiveDateTime,
    start: chrono::NaiveDateTime,
    end: chrono::NaiveDateTime,
    closed: bool,
) -> Option<(chrono::NaiveDateTime, chrono::NaiveDateTime)> {
    use chrono::{Duration, NaiveDate, NaiveTime};
    use tickvault_common::constants::{CAS_WINDOW_OPEN_SECS_OF_DAY_IST, MARKET_CLOSE_IST_NANOS};
    let launch = NaiveDate::from_ymd_opt(2026, 8, 3)?;
    let revision = NaiveDate::from_ymd_opt(2026, 12, 7)?;
    let date = at.date();
    if date < launch {
        return None;
    }
    let day = date.and_time(NaiveTime::MIN);
    if closed {
        // Non-F&O cash closes at 15:40; F&O-eligible cash extends through the
        // revised SEBI CAS 2.0 session close (MARKET_CLOSE_IST_NANOS = 15:45).
        let later_end = at.min(day + Duration::nanoseconds(MARKET_CLOSE_IST_NANOS));
        return (date >= revision && end < later_end).then_some((start, later_end));
    }
    let end_of_session = if date < revision {
        Duration::minutes(15 * 60 + 40)
    } else {
        Duration::nanoseconds(MARKET_CLOSE_IST_NANOS)
    };
    if at >= day + end_of_session {
        return None;
    }
    let collection = if date < revision {
        Duration::minutes(15 * 60 + 15)
    } else {
        Duration::seconds(i64::from(CAS_WINDOW_OPEN_SECS_OF_DAY_IST))
    };
    let previous_window = fno_stocks::window_start(day + collection);
    (previous_window < start).then_some((previous_window, end))
}

fn plan_read(
    now_ist: chrono::NaiveDateTime,
    market_open: bool,
    read_at_ist: Option<chrono::NaiveDateTime>,
) -> ReadPlan {
    let observed = now_ist.and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64;
    let read_at = read_at_ist.map(|at| at.min(now_ist));
    let open = market_open && read_at.is_none();
    let at = read_at.unwrap_or_else(|| {
        if open {
            now_ist
        } else {
            fno_stocks::closed_read_anchor(now_ist)
        }
    });
    let window = if open {
        Some((
            fno_stocks::window_start(now_ist),
            now_ist + chrono::Duration::seconds(fno_stocks::FNO_STOCKS_FUTURE_SKEW_SECS),
            false,
        ))
    } else {
        fno_stocks::closed_session_window(at).map(|(start, end)| (start, end, true))
    };
    let auction_window =
        window.and_then(|(start, end, closed)| cash_auction_window(at, start, end, closed));
    ReadPlan {
        observed,
        open,
        at,
        window,
        auction_window,
    }
}

/// Security ids of the union of both lists, ascending (all `NSE_EQ`). O(n log n).
fn union_ids(fno: Option<&FnoUnderlyings>, membership: Option<&Memberships>) -> Vec<u64> {
    let mut ids: Vec<u64> = fno
        .map(|f| f.sorted_ids())
        .unwrap_or_default()
        .into_iter()
        .chain(
            membership
                .into_iter()
                .flat_map(|m| m.names.keys().map(|(id, _)| *id)),
        )
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// What the union query gave.
enum Fetched {
    /// Closed and before 09:15: nothing is read.
    BeforeSession,
    /// Neither list exists: no query (no filter can reach the prices).
    NoQuery,
    Rows(Vec<TickRow>),
    Failed(QueryFailure),
}

fn sorted_listed(names: &HashMap<(u64, u8), String>) -> Vec<ListedStock> {
    let mut list: Vec<ListedStock> = names
        .iter()
        .map(|((security_id, segment_code), name)| ListedStock {
            security_id: *security_id,
            segment_code: *segment_code,
            name: name.clone(),
        })
        .collect();
    list.sort_unstable_by_key(|s| (s.security_id, s.segment_code));
    list
}

/// Pure: the universe from a read plan, the two lists and what the query
/// gave. Keeps only rows the per-filter path accepted (finite positive last
/// price, inside the window), in database order. O(rows + list rows log).
fn assemble_universe(
    plan: &ReadPlan,
    fno: Option<&FnoUnderlyings>,
    membership: Option<&Memberships>,
    fetched: Fetched,
) -> MoversUniverse {
    let auction_window = plan
        .auction_window
        .filter(|_| fno.is_some_and(|f| !f.is_empty()));
    let prices = match (fetched, plan.window) {
        (Fetched::BeforeSession, _) | (Fetched::Rows(_), None) => UniversePrices::BeforeSession,
        (Fetched::NoQuery, _) => UniversePrices::Rows { rows: Vec::new() },
        (Fetched::Failed(QueryFailure::Unreachable), _) => UniversePrices::Unreachable,
        (Fetched::Failed(QueryFailure::Refused), _) => UniversePrices::QueryFailed,
        (Fetched::Rows(rows), Some((start, end, _))) => UniversePrices::Rows {
            rows: rows
                .into_iter()
                .filter(|r| {
                    if !r.ltp.is_finite() || r.ltp <= 0.0 {
                        return false;
                    }
                    (start <= r.ts && r.ts <= end)
                        || auction_window.is_some_and(|(lower, upper)| {
                            lower <= r.ts
                                && r.ts <= upper
                                && fno.is_some_and(|f| {
                                    f.names.contains_key(&(r.security_id, r.segment_code))
                                })
                        })
                })
                .map(|r| PriceRow {
                    security_id: r.security_id,
                    segment_code: r.segment_code,
                    ltp: r.ltp,
                    prev_close: r.close.filter(|p| p.is_finite() && *p > 0.0),
                    session_open: r.session_open.filter(|p| p.is_finite() && *p > 0.0),
                    session_high: r.session_high.filter(|p| p.is_finite() && *p > 0.0),
                    session_low: r.session_low.filter(|p| p.is_finite() && *p > 0.0),
                    volume: r.volume,
                    ts_ist_secs: r.ts.and_utc().timestamp(),
                })
                .collect(),
        },
    };
    let window_secs = match (plan.window, auction_window) {
        (Some((_, _, closed)), Some((start, end))) => ((if closed { end } else { plan.at })
            - start)
            .num_seconds()
            .clamp(1, fno_stocks::FNO_STOCKS_MAX_WINDOW_SECS),
        (Some((start, end, true)), None) => (end - start)
            .num_seconds()
            .clamp(1, fno_stocks::FNO_STOCKS_MAX_WINDOW_SECS),
        _ => UNIVERSE_DEFAULT_WINDOW_SECS,
    };
    MoversUniverse {
        format_version: UNIVERSE_FORMAT_VERSION,
        trading_date_ist: plan.at.format("%Y-%m-%d").to_string(),
        observed_at_epoch_secs: plan.observed,
        read_at_ist_secs: plan.at.and_utc().timestamp(),
        market_open: plan.open,
        window_secs,
        prices,
        fno: fno.map(|f| sorted_listed(&f.names)),
        membership: membership.map(|m| {
            let mut by_stock: Vec<StockIndices> = m
                .by_stock
                .iter()
                .map(|((security_id, segment_code), indices)| StockIndices {
                    security_id: *security_id,
                    segment_code: *segment_code,
                    indices: indices.clone(),
                })
                .collect();
            by_stock.sort_unstable_by_key(|s| (s.security_id, s.segment_code));
            UniverseMembership {
                mtf: m
                    .mtf_at(plan.at.and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64)
                    .map(|terms| MtfTerms {
                        observed_at_epoch_secs: terms.observed_at_epoch_secs,
                        leverage_by_security_id: m
                            .names
                            .keys()
                            .chain(fno.into_iter().flat_map(|f| f.names.keys()))
                            .filter_map(|(id, _)| {
                                terms.leverage_by_security_id.get(id).map(|n| (*id, *n))
                            })
                            .collect(),
                    }),
                names: sorted_listed(&m.names),
                indices: m.indices.clone(),
                by_stock,
                partial: m.partial,
            }
        }),
    }
}

/// Reads the day's lists and runs ONE query over their union. Never panics;
/// every failure is carried as a price state. A union over
/// [`MAX_UNIVERSE_PRICE_ROWS`] ids reads `query_failed` (Limitation: the
/// per-filter path could still serve the smaller list then).
async fn build_universe(inputs: FnoStocksInputs<'_>) -> MoversUniverse {
    let plan = plan_read(inputs.now_ist, inputs.market_open, inputs.read_at_ist);
    let date = plan.at.format("%Y-%m-%d").to_string();
    // File reads and JSON parsing are blocking work: on the blocking pool,
    // never a runtime worker (plan PR MV review). A failed hand-off reads as
    // both lists unavailable, which the reply reports as such.
    let dir = inputs.artifact_dir.to_path_buf();
    let day = date.clone();
    let (fno, membership) = crate::response_cache::run_blocking_bounded(move || {
        (
            fno_stocks::load_fno_underlyings(&fno_stocks::fno_underlying_artifact_path(
                &dir, &date,
            )),
            load_memberships(&dir, &date),
        )
    })
    .await
    .unwrap_or((None, None));
    let ids = union_ids(fno.as_deref(), membership.as_deref());
    let fetched = match plan.window {
        None => Fetched::BeforeSession,
        Some(_) if ids.is_empty() => Fetched::NoQuery,
        Some(_) if ids.len() > MAX_UNIVERSE_PRICE_ROWS => Fetched::Failed(QueryFailure::Refused),
        Some((start, window_end, closed)) => {
            let bound = ids.len().max(fno_stocks::FNO_STOCKS_MAX_ROWS);
            let eligible = plan
                .auction_window
                .and(fno.as_ref())
                .map(|f| f.sorted_ids());
            let auction = plan
                .auction_window
                .zip(eligible.as_deref())
                .map(|((lower, upper), ids)| (ids, lower, upper));
            let sql =
                fno_stocks::build_equity_stocks_sql(&ids, start, window_end, bound + 1, auction);
            let timeout = if closed {
                inputs.timeout.max(Duration::from_secs(
                    fno_stocks::FNO_STOCKS_CLOSED_QUERY_TIMEOUT_SECS,
                ))
            } else {
                inputs.timeout
            };
            match fno_stocks::query_fno_rows(
                inputs.client,
                inputs.base_url,
                &sql,
                timeout,
                bound,
                UNIVERSE_SOURCE_BYTES,
            )
            .await
            {
                Ok(mut rows) => {
                    if closed {
                        super::official_close::apply(
                            inputs.client,
                            inputs.base_url,
                            plan.at,
                            &mut rows,
                        )
                        .await;
                    }
                    // A split shows no fall against a close nobody rescaled.
                    let rescaled =
                        super::overnight_view::not_comparable(inputs.artifact_dir, &day).await;
                    super::overnight_view::drop_previous_closes(&mut rows, &rescaled);
                    Fetched::Rows(rows)
                }
                Err(failure) => Fetched::Failed(failure),
            }
        }
    };
    assemble_universe(&plan, fno.as_deref(), membership.as_deref(), fetched)
}

/// One clock reading: the session state and the IST time of the SAME instant
/// (plan PR MV review: reading them separately could straddle 09:00 or
/// 15:40 and build an "open" universe for a closed minute). O(1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveClock {
    pub market_open: bool,
    pub now_ist: chrono::NaiveDateTime,
    /// UTC epoch seconds of the same instant.
    pub now_epoch: i64,
}

impl LiveClock {
    /// The clock at one UTC instant.
    #[must_use]
    pub fn at(now: chrono::DateTime<chrono::Utc>) -> Self {
        let now_epoch = now.timestamp();
        Self {
            market_open: tickvault_common::market_hours::is_trading_session_at(now_epoch),
            now_ist: (now + chrono::Duration::seconds(IST_UTC_OFFSET_SECONDS_I64)).naive_utc(),
            now_epoch,
        }
    }

    /// The clock now (one `Utc::now()` read).
    #[must_use]
    pub fn now() -> Self {
        Self::at(chrono::Utc::now())
    }
}

/// What makes a stored-session (closed) live read the same read as an
/// earlier one: its IST date and its window end. Two reads with the same key
/// query the same rows, so the publisher may reuse the first one's price rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedReadKey {
    pub date_ist: String,
    pub window_end_ist_secs: i64,
}

/// The reuse key of a live read at this clock: `Some` only for a closed read
/// that queries (after the day's 09:15), `None` for an open read (its window
/// moves every second) or a read that queries nothing. O(1).
#[must_use]
pub fn closed_read_key(clock: LiveClock) -> Option<ClosedReadKey> {
    closed_read_key_at(clock, None)
}

/// [`closed_read_key`] for a chosen minute as well.
fn closed_read_key_at(
    clock: LiveClock,
    read_at_ist: Option<chrono::NaiveDateTime>,
) -> Option<ClosedReadKey> {
    let plan = plan_read(clock.now_ist, clock.market_open, read_at_ist);
    match plan.window {
        Some((_, end, true)) if !plan.open => Some(ClosedReadKey {
            date_ist: plan.at.format("%Y-%m-%d").to_string(),
            window_end_ist_secs: plan
                .auction_window
                .map_or(end, |(_, upper)| upper)
                .and_utc()
                .timestamp(),
        }),
        _ => None,
    }
}

/// An earlier closed universe re-stamped as observed at this clock: the same
/// price rows and lists, the observation and read instants of `clock`
/// (exactly what a fresh build at `clock` with the same rows would carry).
/// `None` unless `clock` is a closed read with the universe's key. O(n) copy.
#[must_use]
pub fn restamped(
    universe: &MoversUniverse,
    key: &ClosedReadKey,
    clock: LiveClock,
) -> Option<MoversUniverse> {
    restamped_at(universe, key, clock, None)
}

fn restamped_at(
    universe: &MoversUniverse,
    key: &ClosedReadKey,
    clock: LiveClock,
    read_at_ist: Option<chrono::NaiveDateTime>,
) -> Option<MoversUniverse> {
    if closed_read_key_at(clock, read_at_ist).as_ref() != Some(key)
        || universe.market_open
        || universe.trading_date_ist != key.date_ist
    {
        return None;
    }
    let plan = plan_read(clock.now_ist, clock.market_open, read_at_ist);
    let mut out = universe.clone();
    out.observed_at_epoch_secs = plan.observed;
    out.read_at_ist_secs = plan.at.and_utc().timestamp();
    Some(out)
}

/// The held universe re-stamped for this read, when the read's window is
/// closed, ended at least [`SETTLED_AFTER_SECS`] ago, and had already ended
/// when the held rows were read, so a fresh query would read the same rows.
/// `None` for an open read, a failed query, or another minute or day. The
/// caller checks the `as_of` text and the age. O(n) copy, no database query.
fn settled_reuse(
    held: &MoversUniverse,
    clock: LiveClock,
    read_at_ist: Option<chrono::NaiveDateTime>,
) -> Option<MoversUniverse> {
    if !matches!(held.prices, UniversePrices::Rows { .. }) {
        return None;
    }
    if read_at_ist
        .is_some_and(|at| at.min(clock.now_ist).and_utc().timestamp() != held.read_at_ist_secs)
    {
        return None;
    }
    let key = closed_read_key_at(clock, read_at_ist)?;
    let settled_from = key.window_end_ist_secs.saturating_add(SETTLED_AFTER_SECS);
    if clock.now_ist.and_utc().timestamp() < settled_from
        || held.read_at_ist_secs < key.window_end_ist_secs
    {
        return None;
    }
    restamped_at(held, &key, clock, read_at_ist)
}

/// The live universe (today's lists, at `clock`) for the app's publisher,
/// read with this API state's QuestDB client. Cold path: two small file reads
/// (cached by metadata, on the blocking pool) and one bounded query.
// TEST-EXEMPT: thin wrapper over build_universe (driven by every route test below); needs a live QuestDB
pub async fn build_live_universe(state: &SharedAppState, clock: LiveClock) -> MoversUniverse {
    build_live_universe_in(
        state,
        clock,
        Path::new(fno_stocks::FNO_UNDERLYING_ARTIFACT_DIR),
    )
    .await
}

/// Build from the dated membership and F&O artifacts in the specified directory.
pub async fn build_live_universe_in(
    state: &SharedAppState,
    clock: LiveClock,
    artifact_dir: &Path,
) -> MoversUniverse {
    let cfg = state.questdb_config();
    let base_url = format!("http://{}:{}", cfg.host, cfg.http_port);
    build_universe(FnoStocksInputs {
        client: state.questdb_http_client(),
        base_url: &base_url,
        artifact_dir,
        market_open: clock.market_open,
        now_ist: clock.now_ist,
        read_at_ist: None,
        timeout: QUERY_TIMEOUT,
    })
    .await
}

/// Same bearer gate and shared limiter as /api/fno-stocks. One bounded slot
/// holds at most one universe (keyed on `as_of`); every filter is selected
/// from it, so sort, page and filter changes inside 2 s hit the cache (inside
/// `SETTLED_REUSE_TTL` for a settled closed read, see `settled_reuse`).
/// Concurrent builds return typed Busy.
// TEST-EXEMPT: exercised by the async authenticated route and cache tests below.
pub async fn get_stock_movers(
    State(state): State<SharedAppState>,
    Query(filter): Query<Filter>,
) -> Response {
    get_stock_movers_at(&state, filter, LiveClock::now(), LiveClock::now).await
}

/// Clock-injected implementation of [`get_stock_movers`]. Production passes
/// [`LiveClock::now`] before and after selection so any read straddling a
/// session transition or reply deadline returns typed `Busy`; deterministic
/// tests supply fixed clocks without relying on wall-clock `Utc::now()`.
pub(crate) async fn get_stock_movers_at(
    state: &SharedAppState,
    filter: Filter,
    clock: LiveClock,
    after_clock: impl FnOnce() -> LiveClock,
) -> Response {
    if !filter.valid() {
        return (axum::http::StatusCode::BAD_REQUEST, "Invalid movers filter").into_response();
    }
    // A chosen minute must be a real calendar minute (the wire checks only
    // its shape).
    let read_at_ist = match filter.as_of.as_deref() {
        None => None,
        Some(text) => match chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M") {
            Ok(at) => Some(at),
            Err(_) => {
                return (axum::http::StatusCode::BAD_REQUEST, "Invalid movers filter")
                    .into_response();
            }
        },
    };
    let market_open = clock.market_open;
    let now = clock.now_epoch;
    let Ok(mut slot) = state.stock_movers_cache().slot.try_lock() else {
        return axum::Json(Reply::error(BridgeError::Busy, now)).into_response();
    };
    let cached = slot
        .as_ref()
        .filter(|(stored, as_of, _, deadline, captured_open)| {
            *as_of == filter.as_of
                && stored.elapsed() < CACHE_TTL
                && cache_current(*deadline, *captured_open, now, market_open)
        })
        .map(|(_, _, universe, _, _)| Arc::clone(universe))
        .or_else(|| {
            let (stored, as_of, held, _, _) = slot.as_ref()?;
            if *as_of != filter.as_of || stored.elapsed() >= SETTLED_REUSE_TTL {
                return None;
            }
            settled_reuse(held, clock, read_at_ist).map(Arc::new)
        });
    let (universe, cache_label) = if let Some(universe) = cached {
        (universe, "hit")
    } else {
        let cfg = state.questdb_config();
        let base_url = format!("http://{}:{}", cfg.host, cfg.http_port);
        let universe = Arc::new(
            build_universe(FnoStocksInputs {
                client: state.questdb_http_client(),
                base_url: &base_url,
                artifact_dir: Path::new(fno_stocks::FNO_UNDERLYING_ARTIFACT_DIR),
                market_open,
                now_ist: clock.now_ist,
                read_at_ist,
                timeout: QUERY_TIMEOUT,
            })
            .await,
        );
        if let Some(deadline) = snapshot_deadline(universe.observed_at_epoch_secs) {
            *slot = Some((
                Instant::now(),
                filter.as_of.clone(),
                Arc::clone(&universe),
                deadline,
                market_open,
            ));
        }
        (universe, "miss")
    };
    drop(slot);
    let after = after_clock();
    let json_body = select_json(&universe, &filter).and_then(|(reply, body)| {
        if market_open != after.market_open || !reply.valid_at(after.now_epoch, &filter) {
            serde_json::to_string(&Reply::error(BridgeError::Busy, after.now_epoch))
        } else {
            Ok(body)
        }
    });
    match json_body {
        Ok(body) => cached_json_response(body, cache_label),
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Movers unavailable",
        )
            .into_response(),
    }
}

/// Test-only: one filter's reply through the production path (build the
/// universe, then select). Every route-level test below drives this.
#[cfg(test)]
async fn compute(inputs: FnoStocksInputs<'_>, filter: Filter) -> Reply {
    select(&build_universe(inputs).await, &filter)
}

/// The per-filter path this module ran until 2026-11-06 (plan PR MV), kept
/// verbatim in logic as the oracle `select` is proven equal to. The only
/// change: the price query is an injected closure, so it runs synchronously
/// in a property test.
#[cfg(test)]
mod oracle {
    use super::fno_stocks::FnoStocksResponse;
    use super::*;
    use tickvault_common::operator_movers_universe::ACTUAL_VALUE_UNAVAILABLE;
    use tickvault_common::operator_movers_wire::{
        MAX_WIRE_BYTES, SELECTION_LIMIT, SourceStatus, Stock,
    };
    use tickvault_common::operator_stock_movers_wire::{
        Direction, FILTERED_PROTOCOL_VERSION, MemberStock, MembershipStatus, Outcome, Snapshot,
    };

    pub(super) fn stock(row: fno_stocks::FnoStockRow) -> Stock {
        Stock {
            security_id: row.security_id,
            segment: row.segment.into(),
            name: row.name,
            ltp: row.ltp,
            prev_close: row.prev_close,
            change: row.change,
            change_pct: row.change_pct,
            volume: row.volume.filter(|volume| *volume > 0),
            value_cr: None,
            last_trade_ist: row.last_trade_ist,
        }
    }

    pub(super) fn finish(
        prices: FnoStocksResponse,
        filter: Filter,
        membership: Option<&Memberships>,
        fno: Option<&FnoUnderlyings>,
    ) -> Reply {
        let status =
            serde_json::from_value::<SourceStatus>(serde_json::Value::String(prices.status.into()));
        let Ok(status) = status else {
            return Reply::error(BridgeError::InvalidResponse, prices.observed_at_epoch_secs);
        };
        let index_names = membership.map_or_else(Vec::new, |m| m.indices.clone());
        let membership_status = match membership {
            None => MembershipStatus::Unavailable,
            Some(m) if m.partial => MembershipStatus::Partial,
            Some(_) => MembershipStatus::Available,
        };
        let mut ids = HashSet::with_capacity(prices.stocks.len());
        let mut selected = Vec::with_capacity(prices.stocks.len());
        for price in prices.stocks.into_iter().map(stock) {
            if !price.valid() || !ids.insert(price.security_id) {
                return Reply::error(BridgeError::InvalidResponse, prices.observed_at_epoch_secs);
            }
            if !filter.matches_price(&price) {
                continue;
            }
            let key = (price.security_id, EXCHANGE_SEGMENT_NSE_EQ);
            let indices = membership
                .and_then(|m| m.by_stock.get(&key))
                .cloned()
                .unwrap_or_default();
            let eligible = fno.map(|f| f.name_of(key.0, key.1).is_some());
            let volume_text = price.volume.map(|volume| volume.to_string());
            selected.push(MemberStock {
                mtf_leverage: None,
                price,
                company_name: None,
                volume_text,
                indices,
                fno: eligible,
            });
        }
        if filter.sort_by.is_some() {
            selected.sort_unstable_by(|left, right| filter.compare_rows(left, right));
        } else if filter.direction == Direction::Losers {
            selected.reverse();
        }
        let matching_total = selected.len();
        let rows = selected
            .into_iter()
            .skip(filter.offset)
            .take(SELECTION_LIMIT)
            .collect();
        let snapshot = Snapshot {
            mtf_coverage: None,
            filter: filter.clone(),
            status,
            market_open: prices.market_open,
            as_of_ist: prices.as_of_ist,
            data_age_secs: prices.data_age_secs,
            universe_available: (if filter.fno_only {
                fno.is_some()
            } else {
                membership.is_some()
            }) && filter.index.as_ref().is_none_or(|name| {
                membership.is_some_and(|m| m.indices.binary_search(name).is_ok())
            }),
            universe_total: prices.fno_stocks_total,
            stocks_priced: prices.stocks_priced,
            matching_total,
            selection_limit: SELECTION_LIMIT,
            window_secs: prices.window_secs,
            value_basis: ACTUAL_VALUE_UNAVAILABLE.into(),
            index_names,
            membership_status,
            fno_list_available: fno.is_some(),
            rows,
        };
        let Some(valid_until_epoch_secs) = snapshot_deadline(prices.observed_at_epoch_secs) else {
            return Reply::error(BridgeError::InvalidResponse, prices.observed_at_epoch_secs);
        };
        let reply = Reply {
            valid_until_epoch_secs,
            version: FILTERED_PROTOCOL_VERSION,
            captured_at_epoch_secs: prices.observed_at_epoch_secs,
            outcome: Outcome::Snapshot {
                snapshot: Box::new(snapshot),
            },
        };
        let Outcome::Snapshot { snapshot } = &reply.outcome else {
            return Reply::error(BridgeError::InvalidResponse, prices.observed_at_epoch_secs);
        };
        if !snapshot.valid() {
            return Reply::error(BridgeError::InvalidResponse, prices.observed_at_epoch_secs);
        }
        if serde_json::to_vec(&reply).map_or(true, |bytes| bytes.len() > MAX_WIRE_BYTES) {
            return Reply::error(BridgeError::ResponseTooLarge, prices.observed_at_epoch_secs);
        }
        reply
    }

    /// Per-filter reference calculation, including the dated cash-auction read
    /// window. The reference selects each security's interval independently.
    fn compute_for_list(
        now_ist: chrono::NaiveDateTime,
        market_open: bool,
        read_at_ist: Option<chrono::NaiveDateTime>,
        list: &FnoUnderlyings,
        fno: Option<&FnoUnderlyings>,
        query: &dyn Fn(&[u64]) -> Result<Vec<TickRow>, QueryFailure>,
    ) -> FnoStocksResponse {
        let observed_at_epoch_secs = now_ist.and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64;
        let total = list.len();
        let read_at = read_at_ist.map(|at| at.min(now_ist));
        let open = market_open && read_at.is_none();
        let at = read_at.unwrap_or_else(|| {
            if open {
                now_ist
            } else {
                fno_stocks::closed_read_anchor(now_ist)
            }
        });
        let closed_window = if open {
            None
        } else {
            match fno_stocks::closed_session_window(at) {
                Some(window) => Some(window),
                None => {
                    return FnoStocksResponse::empty(
                        "closed",
                        false,
                        total,
                        observed_at_epoch_secs,
                    );
                }
            }
        };
        let (start, end) = closed_window.unwrap_or((
            fno_stocks::window_start(now_ist),
            now_ist + chrono::Duration::seconds(fno_stocks::FNO_STOCKS_FUTURE_SKEW_SECS),
        ));
        let rows = match query(&list.sorted_ids()) {
            Ok(rows) => rows,
            Err(QueryFailure::Unreachable) => {
                return FnoStocksResponse::empty(
                    "unreachable",
                    open,
                    total,
                    observed_at_epoch_secs,
                );
            }
            Err(QueryFailure::Refused) => {
                return FnoStocksResponse::empty(
                    "query_failed",
                    open,
                    total,
                    observed_at_epoch_secs,
                );
            }
        };
        let auction = fno
            .filter(|f| !f.is_empty())
            .and_then(|_| cash_auction_window(at, start, end, !open));
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|r| {
                let bounds = if fno
                    .and_then(|f| f.name_of(r.security_id, r.segment_code))
                    .is_some()
                {
                    auction.unwrap_or((start, end))
                } else {
                    (start, end)
                };
                r.ltp.is_finite() && r.ltp > 0.0 && (bounds.0..=bounds.1).contains(&r.ts)
            })
            .collect();
        let newest = rows
            .iter()
            .filter(|r| list.name_of(r.security_id, r.segment_code).is_some())
            .map(|r| r.ts)
            .max();
        let stocks = fno_stocks::build_rows(list, rows);
        let Some(newest) = newest.filter(|_| !stocks.is_empty()) else {
            let status = if open { "no_data" } else { "closed" };
            return FnoStocksResponse::empty(status, open, total, observed_at_epoch_secs);
        };
        let age = (at.and_utc().timestamp() - newest.and_utc().timestamp()).max(0);
        let measured_window = match auction {
            Some((s, e)) => Some((s, if open { at } else { e })),
            None => closed_window,
        };
        let window_secs = measured_window.map_or(fno_stocks::FNO_STOCKS_WINDOW_SECS, |(s, e)| {
            (e - s)
                .num_seconds()
                .clamp(1, fno_stocks::FNO_STOCKS_MAX_WINDOW_SECS)
        });
        let mut response = FnoStocksResponse::empty("closed", open, total, observed_at_epoch_secs);
        response.status = if !open {
            "closed"
        } else if age <= fno_stocks::FNO_STOCKS_LIVE_MAX_AGE_SECS {
            "live"
        } else {
            "stale"
        };
        response.as_of_ist = Some(newest.format("%H:%M:%S").to_string());
        response.data_age_secs = Some(age);
        response.stocks_priced = stocks.len();
        response.window_secs = window_secs;
        response.stocks = stocks;
        response
    }

    /// The old per-filter `compute`, with the lists and the query injected.
    pub(super) fn reply(
        now_ist: chrono::NaiveDateTime,
        market_open: bool,
        read_at_ist: Option<chrono::NaiveDateTime>,
        fno: Option<&FnoUnderlyings>,
        membership: Option<&Memberships>,
        filter: Filter,
        query: &dyn Fn(&[u64]) -> Result<Vec<TickRow>, QueryFailure>,
    ) -> Reply {
        let now = now_ist.and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64;
        let open = market_open && read_at_ist.is_none();
        let finish_empty = |status| {
            finish(
                FnoStocksResponse::empty(status, open, 0, now),
                filter.clone(),
                membership,
                fno,
            )
        };
        if filter.fno_only && fno.is_none() {
            return finish_empty(if open { "no_fno_list" } else { "closed" });
        }
        if (!filter.fno_only || filter.index.is_some()) && membership.is_none() {
            return finish_empty(if open { "no_index_list" } else { "closed" });
        }
        let names = if filter.fno_only {
            fno.map(|f| &f.names)
        } else {
            membership.map(|m| &m.names)
        };
        let Some(names) = names else {
            return finish_empty(if open { "no_index_list" } else { "closed" });
        };
        let selected_index = filter
            .index
            .as_ref()
            .and_then(|name| membership?.indices.binary_search(name).ok());
        if filter.index.is_some() && selected_index.is_none() {
            return finish_empty(if open { "no_index_list" } else { "closed" });
        }
        let names: HashMap<_, _> = names
            .iter()
            .filter(|(key, _)| {
                selected_index.is_none_or(|index| {
                    membership
                        .and_then(|m| m.by_stock.get(key))
                        .is_some_and(|indices| indices.binary_search(&index).is_ok())
                })
            })
            .map(|(key, name)| (*key, name.clone()))
            .collect();
        if names.len() > MAX_SOURCE_ROWS {
            return Reply::error(BridgeError::ResponseTooLarge, now);
        }
        if names.is_empty() {
            return finish_empty(if open { "no_data" } else { "closed" });
        }
        let list = FnoUnderlyings { names };
        let prices = compute_for_list(now_ist, market_open, read_at_ist, &list, fno, query);
        finish(prices, filter, membership, fno)
    }
}

#[cfg(test)]
mod tests {
    use super::oracle::finish;
    use super::*;
    use fno_stocks::FnoStocksResponse;
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::SystemTime;
    use tickvault_common::operator_movers_universe::ACTUAL_VALUE_UNAVAILABLE;
    use tickvault_common::operator_movers_wire::{MAX_WIRE_BYTES, SourceStatus};
    use tickvault_common::operator_stock_movers_wire::{
        Direction, MembershipStatus, Outcome, Snapshot,
    };
    use tickvault_common::operator_stock_movers_wire::{SortColumn, SortOrder};
    const DATE: &str = "2026-10-30";
    fn at(text: &str) -> chrono::NaiveDateTime {
        chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap()
    }
    fn mapping(count: usize) -> serde_json::Value {
        let mut mappings = Vec::new();
        for id in 1..=count {
            mappings.push(json!({"index_name":"Nifty 50","symbol":format!("STOCK{id:03}"),"security_id":id,"exchange_segment":1}));
        }
        for id in [2, 4, 6] {
            if id <= count {
                mappings.push(json!({"index_name":"Nifty Bank","symbol":format!("STOCK{id:03}"),"security_id":id,"exchange_segment":1}));
            }
        }
        json!({"trading_date_ist":DATE,"resolved":mappings.len(),"unresolved":0,"mappings":mappings})
    }
    struct Fixture(PathBuf);
    impl Fixture {
        fn new(count: usize) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "tv-index-movers-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(
                dir.join(format!("{INDEX_MAPPING_PREFIX}{DATE}.json")),
                serde_json::to_vec(&mapping(count)).unwrap(),
            )
            .unwrap();
            let rows:Vec<_>=(1..=count).filter(|id|id%2==0).map(|id|json!({"index_name":"FNO_UNDERLYING","symbol":format!("STOCK{id:03}"),"security_id":id,"exchange_segment":1})).collect();
            std::fs::write(
                fno_stocks::fno_underlying_artifact_path(&dir, DATE),
                serde_json::to_vec(&json!({"count":rows.len(),"mappings":rows})).unwrap(),
            )
            .unwrap();
            Self(dir)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    async fn http(status: &str, body: String) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let status = status.to_owned();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 16384];
            let read = stream.read(&mut request).await.unwrap();
            assert!(read > 0);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        format!("http://{address}")
    }
    fn prices(count: usize, time: &str) -> String {
        json!({"dataset":(1..=count).map(|id|json!([id,"NSE_EQ",100.0+id as f64,100.0,1000,101.0,time])).collect::<Vec<_>>()}).to_string()
    }
    async fn run(dir: &Path, url: &str, open: bool, filter: Filter) -> Reply {
        compute(
            FnoStocksInputs {
                client: &reqwest::Client::builder().no_proxy().build().unwrap(),
                base_url: url,
                artifact_dir: dir,
                market_open: open,
                now_ist: at("2026-10-30 11:15:30"),
                read_at_ist: filter
                    .as_of
                    .as_deref()
                    .map(|t| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M").unwrap()),
                timeout: Duration::from_millis(300),
            },
            filter,
        )
        .await
    }
    fn snapshot(reply: Reply) -> Snapshot {
        match reply.outcome {
            Outcome::Snapshot { snapshot } => *snapshot,
            other => panic!("expected snapshot, got {other:?}"),
        }
    }

    #[test]
    fn auction_windows_follow_the_effective_date_and_preserve_historical_cutoffs() {
        for (clock, live, chosen, extra) in [
            ("2026-07-31 15:34:00", true, None, None),
            ("2026-08-03 15:14:59", true, None, None),
            ("2026-11-25 15:15:00", true, None, None),
            (
                "2026-11-25 15:30:00",
                true,
                None,
                Some(("15:00:00", "15:30:05")),
            ),
            (
                "2026-11-25 15:34:59",
                true,
                None,
                Some(("15:00:00", "15:35:04")),
            ),
            (
                "2026-11-25 15:39:59",
                true,
                None,
                Some(("15:00:00", "15:40:04")),
            ),
            ("2026-11-25 15:41:00", false, None, None),
            ("2026-11-25 17:00:00", false, Some("15:34:00"), None),
            ("2026-12-07 15:29:59", true, None, None),
            (
                "2026-12-07 15:34:00",
                true,
                None,
                Some(("15:15:00", "15:34:05")),
            ),
            (
                "2026-12-07 15:41:00",
                false,
                None,
                Some(("09:15:00", "15:41:00")),
            ),
            ("2026-12-07 17:00:00", false, Some("15:39:00"), None),
            (
                "2026-12-07 17:00:00",
                false,
                Some("15:42:00"),
                Some(("09:15:00", "15:42:00")),
            ),
            (
                "2026-12-07 17:00:00",
                false,
                None,
                Some(("09:15:00", "15:45:00")),
            ),
        ] {
            let day = &clock[..10];
            let p = plan_read(at(clock), live, chosen.map(|t| at(&format!("{day} {t}"))));
            assert_eq!(
                p.auction_window,
                extra.map(|(a, b)| (at(&format!("{day} {a}")), at(&format!("{day} {b}")))),
                "{clock} {chosen:?}"
            );
        }
    }

    #[test]
    fn auction_closed_reuse_key_keeps_moving_until_the_revised_match_ends() {
        let key = |at| closed_read_key(clock(at, false)).unwrap();
        assert_ne!(key("2026-12-07 15:41:00"), key("2026-12-07 15:42:00"));
        assert_ne!(key("2026-12-07 15:44:59"), key("2026-12-07 15:45:00"));
        assert_eq!(key("2026-12-07 15:45:00"), key("2026-12-07 18:00:00"));
        assert_eq!(key("2026-11-25 15:40:00"), key("2026-11-25 18:00:00"));
        assert!(
            plan_read(at("2026-11-25 18:00:00"), true, None)
                .auction_window
                .is_none()
        );
        assert!(
            plan_read(at("2026-12-07 15:45:00"), true, None)
                .auction_window
                .is_none()
        );
    }

    #[test]
    fn auction_sql_and_reader_keep_only_real_dated_fno_prices_inside_each_window() {
        let fno = FnoUnderlyings {
            names: [
                ((2, EXCHANGE_SEGMENT_NSE_EQ), "STOCK002".into()),
                ((4, EXCHANGE_SEGMENT_NSE_EQ), "STOCK004".into()),
            ]
            .into(),
        };
        for (date, now, live, cutoff, old_fno_stamp, non_fno_stamp, outside, expected_window) in [
            (
                "2026-11-25",
                "15:30:00",
                true,
                None,
                "15:14:59",
                "15:14:59",
                "14:59:59.999999",
                1800,
            ),
            (
                "2026-11-25",
                "15:34:00",
                true,
                None,
                "15:14:59",
                "15:14:59",
                "14:59:59.999999",
                2040,
            ),
            (
                "2026-12-07",
                "17:00:00",
                false,
                Some("15:42:00"),
                "15:41:59",
                "15:41:59",
                "15:42:00.000001",
                23220,
            ),
        ] {
            let at_time = |clock: &str| {
                chrono::NaiveDateTime::parse_from_str(
                    &format!("{date} {clock}"),
                    "%Y-%m-%d %H:%M:%S%.f",
                )
                .unwrap()
            };
            let plan = plan_read(at_time(now), live, cutoff.map(at_time));
            let mut artifact = mapping(4);
            artifact["trading_date_ist"] = json!(date);
            let membership =
                parse_memberships(&serde_json::to_vec(&artifact).unwrap(), date).unwrap();
            let ids = union_ids(Some(&fno), Some(&membership));
            let (start, end, _) = plan.window.unwrap();
            let (lower, upper) = plan.auction_window.unwrap();
            let sql = fno_stocks::build_equity_stocks_sql(
                &ids,
                start,
                end,
                1001,
                Some((&fno.sorted_ids(), lower, upper)),
            );
            assert!(
                sql.contains("OR security_id IN (2,4)") && sql.contains("security_id IN (1,2,3,4)"),
                "unexpected auction filter for {date} at {now}: {sql}"
            );
            let sample = |id, ts| TickRow {
                security_id: id,
                segment_code: EXCHANGE_SEGMENT_NSE_EQ,
                ltp: 102.0,
                close: Some(100.0),
                volume: Some(15),
                avg_price: Some(101.0),
                session_open: Some(100.0),
                session_high: Some(102.0),
                session_low: Some(100.0),
                ts: at_time(ts),
            };
            let rows = vec![
                sample(2, old_fno_stamp),
                sample(1, non_fno_stamp),
                sample(4, outside),
                sample(3, "15:29:59"),
            ];
            let u = assemble_universe(
                &plan,
                Some(&fno),
                Some(&membership),
                Fetched::Rows(rows.clone()),
            );
            let age = (plan.at - at_time(old_fno_stamp)).num_seconds();
            let s = snapshot(select(&u, &Filter::default()));
            assert_eq!(s.rows.len(), 1);
            assert_eq!(
                (
                    s.rows[0].price.security_id,
                    s.rows[0].price.last_trade_ist.as_str()
                ),
                (2, old_fno_stamp)
            );
            assert_eq!(
                s.status,
                if live {
                    SourceStatus::Stale
                } else {
                    SourceStatus::Closed
                }
            );
            assert_eq!(s.data_age_secs, Some(age));
            assert_eq!(s.window_secs, expected_window);
            let all = snapshot(select(
                &u,
                &Filter {
                    fno_only: false,
                    ..Filter::default()
                },
            ));
            assert_eq!((all.universe_total, all.stocks_priced), (4, 2));
            let no_list = assemble_universe(&plan, None, Some(&membership), Fetched::Rows(rows));
            let all = snapshot(select(
                &no_list,
                &Filter {
                    fno_only: false,
                    ..Filter::default()
                },
            ));
            assert_eq!(all.stocks_priced, 1);
        }
    }

    #[test]
    fn test_raw_mtf_field_occurrences_preserve_only_provable_stock_terms() {
        let now = at("2026-10-30 10:00:00").and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64;
        let mut base = serde_json::to_string(&mapping(3)).unwrap();
        let object_end = base.pop().expect("serialized mapping object");
        let parse = |optional: &str| {
            let raw = format!("{base},{optional}{object_end}");
            let result = parse_memberships(raw.as_bytes(), DATE).expect("ordinary stock mappings");
            assert_eq!(result.names.len(), 3);
            result
        };
        let current = |map: &str| {
            format!(
                r#""mtf_observed_at_epoch_secs":{now},"mtf_source_modified_at_epoch_secs":{now},"mtf_leverage_by_security_id":{map}"#
            )
        };
        for ambiguous in [
            r#""1":0,"1":2"#,
            r#""1":2,"1":0"#,
            r#""1":2,"1":2"#,
            r#""1":0,"\u0031":2"#,
            r#""01":0,"1":2"#,
        ] {
            let map = format!(r#"{{{ambiguous},"2":1,"3":0}}"#);
            let valid = parse(&current(&map));
            let terms = &valid.mtf_at(now).unwrap().leverage_by_security_id;
            assert_eq!(terms.keys().copied().collect::<Vec<_>>(), [2, 3]);
            assert_eq!((terms[&2], terms[&3]), (1.0, 0.0));
            let end = now + 1;
            let historical = parse(&format!(
                r#""mtf_history":[{{{},"mtf_valid_before_epoch_secs":{end}}}]"#,
                current(&map)
            ));
            assert_eq!(
                historical.mtf_at(now).unwrap().leverage_by_security_id,
                *terms
            );
            assert!(historical.mtf_at(end).is_none());
        }
        let ordinary = current(r#"{"1":2}"#);
        for marker in [
            "mtf_last_refresh_epoch_secs",
            "mtf_latest_source_modified_at_epoch_secs",
        ] {
            let legacy = format!(r#"{ordinary},"{marker}":null"#);
            assert_eq!(
                parse(&legacy).mtf_at(now).unwrap().leverage_by_security_id[&1],
                2.0
            );
            for malformed in [r#""unknown""#, "false", "{}", "[]", "1.25"] {
                assert!(
                    parse(&format!(r#"{ordinary},"{marker}":{malformed}"#))
                        .mtf_at(now)
                        .is_none()
                );
            }
            let repeated = format!(r#"{legacy},"{marker}":null"#);
            assert!(parse(&repeated).mtf_at(now).is_none());
        }
        let cap = now + 1;
        for inconsistent in [
            format!(r#"{ordinary},"mtf_observed_at_epoch_secs":{now}"#),
            format!(r#"{ordinary},"mtf_leverage_by_security_id":{{"1":3}}"#),
            format!(r#"{ordinary},"mtf_valid_before_epoch_secs":{now}"#),
            format!(r#"{ordinary},"mtf_history":[],"mtf_history":[]"#),
            format!(
                r#"{ordinary},"mtf_last_refresh_epoch_secs":{now},"mtf_latest_source_modified_at_epoch_secs":{cap}"#
            ),
            format!(r#"{ordinary},"mtf_latest_source_modified_at_epoch_secs":{now}"#),
            format!(
                r#""mtf_history":[{{{ordinary},"mtf_source_modified_at_epoch_secs":{now},"mtf_valid_before_epoch_secs":{cap}}}]"#
            ),
            format!(
                r#""mtf_history":[{{{ordinary},"mtf_valid_before_epoch_secs":{now},"mtf_valid_before_epoch_secs":{cap}}}]"#
            ),
        ] {
            assert!(parse(&inconsistent).mtf_at(now).is_none(), "{inconsistent}");
        }
        let extension = format!(r#"{ordinary},"extra":{{"flag":true,"flag":false}},"extra":0"#);
        assert_eq!(
            parse(&extension)
                .mtf_at(now)
                .unwrap()
                .leverage_by_security_id[&1],
            2.0
        );
    }

    #[test]
    fn test_raw_mtf_entry_limit_counts_occurrences_even_for_repeated_keys() {
        let now = at("2026-10-30 10:00:00").and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64;
        let mut ordinary = serde_json::to_string(&mapping(1)).unwrap();
        let object_end = ordinary.pop().expect("serialized mapping object");
        let entries = (1..=MAX_MAPPING_ROWS)
            .map(|id| format!(r#""{id}":1"#))
            .collect::<Vec<_>>()
            .join(",");
        for (tail, expected_known) in [("", true), (r#","1":0"#, false)] {
            let raw = format!(
                r#"{ordinary},"mtf_observed_at_epoch_secs":{now},"mtf_source_modified_at_epoch_secs":{now},"mtf_leverage_by_security_id":{{{entries}{tail}}}{object_end}"#
            );
            let memberships = parse_memberships(raw.as_bytes(), DATE).unwrap();
            assert_eq!(memberships.names.len(), 1);
            assert_eq!(memberships.mtf_at(now).is_some(), expected_known);
        }
    }

    #[tokio::test]
    async fn mtf_history_uses_the_selected_instant_after_same_day_replacement() {
        use tickvault_common::operator_stock_movers_wire::MoversCategory;
        let fixture = Fixture::new(2);
        let path = fixture.0.join(format!("{INDEX_MAPPING_PREFIX}{DATE}.json"));
        let open = at("2026-10-30 09:30:00").and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64;
        let hour = 3_600;
        let terms = |observed: i64, multiple: f64| {
            json!({
                "mtf_observed_at_epoch_secs": observed,
                "mtf_source_modified_at_epoch_secs": observed - 1,
                "mtf_leverage_by_security_id": {"1": 0, "2": multiple}
            })
        };
        let mut disk = mapping(2);
        let first = terms(open, 1.0);
        disk.as_object_mut()
            .unwrap()
            .extend(first.as_object().unwrap().clone());
        std::fs::write(&path, serde_json::to_vec(&disk).unwrap()).unwrap();
        let previous_file = load_memberships(&fixture.0, DATE).unwrap();
        assert!(previous_file.mtf_at(open).is_some());

        let mut interval = first;
        interval["mtf_valid_before_epoch_secs"] = json!(open + hour / 2);
        disk["mtf_history"] = json!([interval]);
        disk.as_object_mut()
            .unwrap()
            .extend(terms(open + hour, 3.75).as_object().unwrap().clone());
        // The real reader keys its parsed cache on the replaced artifact's metadata.
        let staged = path.with_extension("tmp");
        std::fs::write(&staged, serde_json::to_vec(&disk).unwrap()).unwrap();
        std::fs::rename(&staged, &path).unwrap();
        let replaced = load_memberships(&fixture.0, DATE).unwrap();
        assert!(!Arc::ptr_eq(&previous_file, &replaced));

        for (minute, expected) in [
            ("09:29", None),
            ("09:30", Some(1.0)),
            ("09:59", Some(1.0)),
            ("10:00", None),
            ("10:29", None),
            ("10:30", Some(3.75)),
        ] {
            let filter = Filter {
                category: Some(MoversCategory::Mtf),
                fno_only: false,
                as_of: Some(format!("{DATE}T{minute}")),
                ..Filter::default()
            };
            let url = http("200 OK", prices(2, "2026-10-30T09:20:00Z")).await;
            let result = snapshot(run(&fixture.0, &url, false, filter).await);
            match expected {
                Some(leverage) => {
                    assert_eq!(result.rows.len(), 1, "{minute}");
                    assert_eq!(result.rows[0].mtf_leverage, Some(leverage), "{minute}");
                }
                None => {
                    assert_eq!(result.status, SourceStatus::NoMtfList, "{minute}");
                    assert!(result.rows.is_empty());
                }
            }
        }

        // An unknown refresh omitted all active terms, but the saved interval still
        // answers requests before it closed. A gap never inherits earlier leverage.
        for key in [
            "mtf_observed_at_epoch_secs",
            "mtf_source_modified_at_epoch_secs",
            "mtf_leverage_by_security_id",
        ] {
            disk.as_object_mut().unwrap().remove(key);
        }
        let frozen = parse_memberships(&serde_json::to_vec(&disk).unwrap(), DATE).unwrap();
        assert_eq!(
            frozen.mtf_at(open).unwrap().leverage_by_security_id[&2],
            1.0
        );
        assert!(frozen.mtf_at(open + hour / 2).is_none());
        assert!(frozen.mtf_at(open + hour).is_none());
    }

    #[test]
    fn mtf_history_refuses_malformed_overlapping_and_wrong_day_proofs_without_losing_indices() {
        let begin = at("2026-10-30 09:30:00").and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64;
        let interval = |observed, end| {
            json!({
                "mtf_observed_at_epoch_secs": observed,
                "mtf_source_modified_at_epoch_secs": begin - 60,
                "mtf_valid_before_epoch_secs": end,
                "mtf_leverage_by_security_id":{"2":2.5}
            })
        };
        let first = interval(begin, begin + 60);
        let second = interval(begin + 60, begin + 120);
        let mut disk = mapping(2);
        disk["mtf_history"] = json!([first, second]);
        disk["mtf_observed_at_epoch_secs"] = json!(begin + 120);
        disk["mtf_source_modified_at_epoch_secs"] = json!(begin);
        disk["mtf_leverage_by_security_id"] = json!({"2": 4.0});
        let valid = parse_memberships(&serde_json::to_vec(&disk).unwrap(), DATE).unwrap();
        assert_eq!(
            valid.mtf_at(begin + 59).unwrap().observed_at_epoch_secs,
            begin
        );
        assert_eq!(
            valid.mtf_at(begin + 60).unwrap().observed_at_epoch_secs,
            begin + 60
        );
        assert_eq!(
            valid.mtf_at(begin + 120).unwrap().leverage_by_security_id[&2],
            4.0
        );

        let mut rolled_back = second.clone();
        rolled_back["mtf_source_modified_at_epoch_secs"] = json!(begin - 61);
        let mut partial = disk.clone();
        partial
            .as_object_mut()
            .unwrap()
            .remove("mtf_source_modified_at_epoch_secs");
        let parsed = parse_memberships(&serde_json::to_vec(&partial).unwrap(), DATE).unwrap();
        assert!(parsed.mtf_at(begin + 119).is_some() && parsed.mtf_at(begin + 120).is_none());
        partial["mtf_observed_at_epoch_secs"] = json!(begin + 119);
        let overlap = parse_memberships(&serde_json::to_vec(&partial).unwrap(), DATE).unwrap();
        assert!(overlap.mtf_at(begin + 119).is_none());
        let mut rollback = disk.clone();
        rollback["mtf_source_modified_at_epoch_secs"] = json!(begin - 61);
        let rollback = parse_memberships(&serde_json::to_vec(&rollback).unwrap(), DATE).unwrap();
        assert!(rollback.mtf_at(begin).is_none() && rollback.mtf_at(begin + 120).is_none());
        assert_eq!(rollback.names.len(), 2);
        for refresh in [json!("unknown"), json!(begin - 86_400), json!(begin + 119)] {
            disk["mtf_last_refresh_epoch_secs"] = refresh;
            let m = parse_memberships(&serde_json::to_vec(&disk).unwrap(), DATE).unwrap();
            assert!(m.mtf_at(begin).is_none() && m.mtf_at(begin + 120).is_none());
            assert_eq!(m.names.len(), 2);
        }
        disk["mtf_last_refresh_epoch_secs"] = json!(begin + 120);
        for bad in [
            json!("bad"),
            json!([first, first]),
            json!([first, rolled_back]),
            json!([second, first]),
            json!([interval(begin, begin)]),
            json!([interval(begin, begin + 86_400)]),
            json!([interval(begin - 86_400, begin)]),
            json!([interval(begin, begin + 121)]),
            json!([interval(begin, begin + 61), second]),
            json!([{"mtf_valid_before_epoch_secs":begin + 1}]),
            json!(vec![serde_json::Value::Null; MAX_MTF_HISTORY_INTERVALS + 1]),
        ] {
            disk["mtf_history"] = bad;
            let parsed = parse_memberships(&serde_json::to_vec(&disk).unwrap(), DATE).unwrap();
            assert!(parsed.mtf_at(begin).is_none() && parsed.mtf_at(begin + 120).is_none());
            assert_eq!(parsed.names.len(), 2);
        }
    }

    #[tokio::test]
    async fn mtf_reader_proves_eligibility_at_or_before_the_selected_ist_minute() {
        use tickvault_common::operator_stock_movers_wire::MoversCategory;
        let f = Fixture::new(6);
        let observed = at("2026-10-30 10:00:00").and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64;
        let mut artifact = mapping(6);
        artifact["mtf_observed_at_epoch_secs"] = json!(observed);
        artifact["mtf_source_modified_at_epoch_secs"] = json!(observed - 1800);
        artifact["mtf_leverage_by_security_id"] =
            json!({"2":1.0,"4":2.75,"6":0.0,"1":0.1,"3":"unexpected","05":4.0});
        std::fs::write(
            f.0.join(format!("{INDEX_MAPPING_PREFIX}{DATE}.json")),
            serde_json::to_vec(&artifact).unwrap(),
        )
        .unwrap();
        for (as_of, known) in [("09:59", false), ("10:00", true)] {
            let filter = Filter {
                category: Some(MoversCategory::Mtf),
                fno_only: false,
                as_of: Some(format!("{DATE}T{as_of}")),
                ..Filter::default()
            };
            let url = http("200 OK", prices(6, "2026-10-30T09:58:30Z")).await;
            let reply = run(&f.0, &url, true, filter.clone()).await;
            assert!(reply.valid_at(reply.captured_at_epoch_secs, &filter));
            let s = snapshot(reply);
            assert_eq!(s.universe_available, known);
            if known {
                let c = s.mtf_coverage.unwrap();
                assert_eq!((c.selected, c.assessed, c.eligible), (6, 3, 2));
                assert_eq!(
                    s.rows
                        .iter()
                        .map(|r| (r.price.security_id, r.mtf_leverage))
                        .collect::<Vec<_>>(),
                    [(4, Some(2.75)), (2, Some(1.0))]
                );
            } else {
                assert_eq!(s.status, SourceStatus::NoMtfList);
                assert!(s.rows.is_empty() && s.mtf_coverage.is_none());
            }
        }
    }

    #[test]
    fn mtf_mapping_is_optional_bounded_and_compact_at_full_master_cardinality() {
        use tickvault_common::operator_movers_universe::MAX_UNIVERSE_BYTES;
        let now = at("2026-10-30 10:00:00");
        let observed = now.and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64;
        let mut artifact = mapping(MAX_SOURCE_ROWS);
        let terms: std::collections::BTreeMap<_, _> = (1..=10_102)
            .map(|id| (id, if id <= 1_924 { 2.55 } else { 0.0 }))
            .collect();
        artifact["mtf_observed_at_epoch_secs"] = json!(observed);
        artifact["mtf_source_modified_at_epoch_secs"] = json!(observed - 1800);
        artifact["mtf_leverage_by_security_id"] = json!(terms);
        let bytes = serde_json::to_vec(&artifact).unwrap();
        assert!(bytes.len() < MAX_DAILY_MAPPING_BYTES);
        assert!(parse_memberships(&bytes[..bytes.len() - 1], DATE).is_err());
        let m = parse_memberships(&bytes, DATE).unwrap();
        assert_eq!(
            m.mtf.as_ref().unwrap().leverage_by_security_id.len(),
            10_102
        );
        let fno = FnoUnderlyings {
            names: [((2_000, EXCHANGE_SEGMENT_NSE_EQ), "FNO-ONLY".into())].into(),
        };
        let prices = union_ids(Some(&fno), Some(&m))
            .into_iter()
            .map(|security_id| TickRow {
                security_id,
                segment_code: EXCHANGE_SEGMENT_NSE_EQ,
                ltp: 101.23,
                close: Some(100.0),
                session_open: Some(99.95),
                session_high: Some(110.25),
                session_low: Some(90.55),
                volume: Some(2_345_678),
                avg_price: Some(101.01),
                ts: now,
            })
            .collect();
        let u = assemble_universe(
            &plan_read(now, true, None),
            Some(&fno),
            Some(&m),
            Fetched::Rows(prices),
        );
        assert!(u.valid());
        let t = u.membership.as_ref().unwrap().mtf.as_ref().unwrap();
        assert_eq!(t.leverage_by_security_id.len(), MAX_SOURCE_ROWS + 1);
        assert_eq!(t.leverage_by_security_id.get(&2_000), Some(&0.0));
        let published = serde_json::to_vec(&u).unwrap();
        assert!(
            published.len() < MAX_UNIVERSE_BYTES,
            "1,001 MTF terms and OHLC quotes occupied {} bytes (limit {MAX_UNIVERSE_BYTES})",
            published.len()
        );
        for (key, invalid) in [
            ("mtf_observed_at_epoch_secs", serde_json::Value::Null),
            ("mtf_observed_at_epoch_secs", json!(observed - 86_400)),
            ("mtf_observed_at_epoch_secs", json!("yesterday")),
            ("mtf_source_modified_at_epoch_secs", serde_json::Value::Null),
            ("mtf_source_modified_at_epoch_secs", json!(observed + 1)),
            (
                "mtf_source_modified_at_epoch_secs",
                json!(observed - 86_400),
            ),
        ] {
            let mut invalid_artifact = artifact.clone();
            invalid_artifact[key] = invalid;
            let m =
                parse_memberships(&serde_json::to_vec(&invalid_artifact).unwrap(), DATE).unwrap();
            assert!(m.mtf.is_none());
            assert_eq!(m.names.len(), MAX_SOURCE_ROWS);
        }
    }

    #[tokio::test]
    async fn test_historical_extreme_opening_uses_the_day_range_at_the_selected_cutoff() {
        use tickvault_common::operator_stock_movers_wire::MoversCategory;
        let f = Fixture::new(6);
        let rows = json!({"dataset": [
            [2,"NSE_EQ",90.0,100.0,1,120.0,"2026-10-30T10:00:00Z",100.0,100.0,89.0],
            [4,"NSE_EQ",130.0,100.0,1,120.0,"2026-10-30T10:00:00Z",0.0,131.0,100.0],
            [6,"NSE_EQ",130.0,100.0,1,120.0,"2026-10-30T10:00:00.001Z",135.0,135.0,100.0],
        ]});
        let url = http("200 OK", rows.to_string()).await;
        let filter = Filter {
            category: Some(MoversCategory::ExtremeOpenings),
            direction: Direction::Losers,
            as_of: Some("2026-10-30T10:00".into()),
            ..Filter::default()
        };
        let answer = snapshot(run(&f.0, &url, true, filter).await);
        assert_eq!((answer.stocks_priced, answer.matching_total), (1, 1));
        let row = &answer.rows[0].price;
        assert_eq!(
            (row.security_id, row.ltp, row.change, row.change_pct),
            (2, 90.0, Some(-10.0), Some(-10.0))
        );
    }

    #[tokio::test]
    async fn test_historical_stocks_cutoff_keeps_exact_boundary_and_refuses_later_fractions() {
        let f = Fixture::new(4);
        let rows = json!({"dataset": [
            [2,"NSE_EQ",120.0,100.0,1,120.0,"2026-10-30T10:00:00.000000Z"],
            [4,"NSE_EQ",140.0,100.0,1,140.0,"2026-10-30T10:00:00.000001Z"],
        ]});
        let url = http("200 OK", rows.to_string()).await;
        let filter = Filter {
            as_of: Some("2026-10-30T10:00".into()),
            ..Filter::default()
        };
        let answer = snapshot(run(&f.0, &url, true, filter).await);
        let ids: Vec<_> = answer
            .rows
            .iter()
            .map(|row| row.price.security_id)
            .collect();
        assert_eq!(ids, [2]);
        assert_eq!(answer.stocks_priced, 1);
        assert_eq!(answer.as_of_ist.as_deref(), Some("10:00:00"));
        assert_eq!(answer.status, SourceStatus::Closed);
    }

    #[tokio::test]
    async fn stocks_columns_preserve_captured_values_without_relabeling_turnover_estimate() {
        let fixture = Fixture::new(6);
        let data = json!({"dataset":[
            [2,"NSE_EQ",110.0,100.0,123456,108.0,"2026-10-30T11:15:10Z"],
            [4,"NSE_EQ",90.0,null,null,null,"2026-10-30T11:15:10Z"],
            [6,"NSE_EQ",100.0,100.0,0,100.0,"2026-10-30T11:15:10Z"]
        ]})
        .to_string();
        let url = http("200 OK", data).await;
        let result = snapshot(run(&fixture.0, &url, true, Filter::default()).await);
        assert_eq!(result.value_basis, ACTUAL_VALUE_UNAVAILABLE);
        assert_eq!(result.rows.len(), 3);
        let known = &result.rows[0];
        assert_eq!(known.price.name, "STOCK002");
        assert_eq!(known.price.ltp, 110.0);
        assert_eq!(known.price.prev_close, Some(100.0));
        assert_eq!(known.price.change, Some(10.0));
        assert_eq!(known.price.change_pct, Some(10.0));
        assert_eq!(known.price.volume, Some(123456));
        assert_eq!(known.volume_text.as_deref(), Some("123456"));
        assert!(known.price.value_cr.is_none());
        assert!(known.company_name.is_none());
        let missing_row = result
            .rows
            .iter()
            .find(|row| row.price.security_id == 4)
            .unwrap();
        let missing = &missing_row.price;
        assert!(
            missing.prev_close.is_none()
                && missing.change.is_none()
                && missing.change_pct.is_none()
        );
        assert!(missing.volume.is_none() && missing.value_cr.is_none());
        assert!(missing_row.volume_text.is_none());
        let zero = result
            .rows
            .iter()
            .find(|row| row.price.security_id == 6)
            .unwrap();
        assert!(zero.price.volume.is_none() && zero.volume_text.is_none());
        assert_eq!(
            zero.price.change,
            Some(0.0),
            "a real zero change remains known"
        );
    }

    #[tokio::test]
    async fn explicit_column_sort_runs_before_paging_the_full_eligible_universe() {
        let fixture = Fixture::new(80);
        for (column, order, offset, first, last) in [
            (SortColumn::Name, SortOrder::Asc, 0, 1, 20),
            (SortColumn::Ltp, SortOrder::Asc, 20, 21, 40),
            (SortColumn::Change, SortOrder::Desc, 0, 80, 61),
            (SortColumn::ChangePct, SortOrder::Asc, 0, 1, 20),
            (SortColumn::Volume, SortOrder::Desc, 0, 1, 20),
            // Actual value is unavailable for every row, so stable identity
            // ordering applies rather than sorting an unlabelled estimate.
            (SortColumn::ValueCr, SortOrder::Desc, 20, 21, 40),
        ] {
            let data = json!({"dataset":(1..=80).map(|id|json!([
                id,"NSE_EQ",100.0+id as f64,100.0,10000-id,100.0,
                "2026-10-30T11:15:10Z"
            ])).collect::<Vec<_>>()})
            .to_string();
            let url = http("200 OK", data).await;
            let filter = Filter {
                fno_only: false,
                sort_by: Some(column),
                sort_order: Some(order),
                offset,
                ..Filter::default()
            };
            let result = snapshot(run(&fixture.0, &url, true, filter.clone()).await);
            assert_eq!(result.filter, filter);
            assert_eq!(
                (
                    result.universe_total,
                    result.stocks_priced,
                    result.matching_total,
                    result.rows.len()
                ),
                (80, 80, 80, 20)
            );
            assert_eq!(
                result.rows.first().unwrap().price.security_id,
                first,
                "{column:?}"
            );
            assert_eq!(
                result.rows.last().unwrap().price.security_id,
                last,
                "{column:?}"
            );
            assert!(result.valid());
        }
    }

    #[tokio::test]
    async fn sorted_missing_fields_stay_last_and_equal_values_keep_page_identity() {
        let fixture = Fixture::new(80);
        for order in [SortOrder::Asc, SortOrder::Desc] {
            let data = json!({"dataset":(1..=80).rev().map(|id|json!([
                id,"NSE_EQ",100.0+id as f64,100.0,
                if id > 40 {None} else {Some(7)},100.0,"2026-10-30T11:15:10Z"
            ])).collect::<Vec<_>>()})
            .to_string();
            let url = http("200 OK", data).await;
            let result = snapshot(
                run(
                    &fixture.0,
                    &url,
                    true,
                    Filter {
                        fno_only: false,
                        sort_by: Some(SortColumn::Volume),
                        sort_order: Some(order),
                        offset: 20,
                        ..Filter::default()
                    },
                )
                .await,
            );
            assert_eq!(
                result
                    .rows
                    .iter()
                    .map(|r| r.price.security_id)
                    .collect::<Vec<_>>(),
                (21..=40).collect::<Vec<_>>()
            );
            assert!(result.rows.iter().all(|r| r.price.volume == Some(7)));
        }
    }

    #[tokio::test]
    async fn sort_filter_errors_are_rejected_by_router_before_capture() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use secrecy::SecretString;
        use tower::ServiceExt;
        let state = fno_stocks::tests::mock_state(1);
        // Holding the capture slot would yield Busy if validation reached the
        // query path. Each bad sort must instead fail with HTTP 400 first.
        let _held = state.stock_movers_cache().slot.lock().await;
        let router = crate::build_router_with_auth(
            state.clone(),
            &[],
            crate::middleware::ApiAuthConfig::from_token(SecretString::from(
                "mover-secret".to_owned(),
            )),
            false,
        );
        for query in [
            "sort_by=volume",
            "sort_order=asc",
            "sort_by=turnover&sort_order=desc",
            "sort_by=volume&sort_order=sideways",
            "sort_by=volume&sort_order=asc&offset=1000",
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/stock-movers?{query}"))
                        .header("authorization", "Bearer mover-secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        }
    }

    #[tokio::test]
    async fn api_cache_never_serves_a_differently_sorted_snapshot() {
        // Plan PR MV: the cache holds the universe, not a body, so each sort
        // is selected afresh from it and echoes its own filter.
        let state = fno_stocks::tests::mock_state(1);
        let clk = LiveClock::at(utc_of("2026-10-30 11:15:30"));
        let universe = cached_universe_at(clk);
        seed_cache_at(&state, None, Arc::clone(&universe), clk).await;
        let filter = Filter {
            sort_by: Some(SortColumn::Volume),
            sort_order: Some(SortOrder::Desc),
            ..Filter::default()
        };
        let changed = Filter {
            sort_order: Some(SortOrder::Asc),
            ..filter.clone()
        };
        for f in [filter, changed] {
            let hit = get_stock_movers_at(&state, f.clone(), clk, || clk).await;
            assert_eq!(hit.headers()["x-tv-cache"], "hit");
            let reply = reply_of(hit).await;
            assert_eq!(reply, select(&universe, &f));
            assert_eq!(snapshot(reply).filter, f);
        }
    }

    #[test]
    fn membership_parser_checks_date_counts_identity_and_bounds() {
        let value = mapping(8);
        let good = parse_memberships(&serde_json::to_vec(&value).unwrap(), DATE).unwrap();
        assert_eq!(good.names.len(), 8);
        assert_eq!(good.by_stock[&(2, 1)].len(), 2);
        assert!(good.partial);
        for (pointer, bad) in [
            ("/trading_date_ist", json!("2026-10-29")),
            ("/resolved", json!(999)),
            ("/mappings/0/security_id", json!(0)),
            ("/mappings/0/symbol", json!("\n")),
            (
                "/mappings/0/index_name",
                json!("x".repeat(MAX_INDEX_NAME_BYTES + 1)),
            ),
            ("/mappings/0/exchange_segment", json!(0)),
        ] {
            let mut changed = value.clone();
            *changed.pointer_mut(pointer).unwrap() = bad;
            assert!(
                parse_memberships(&serde_json::to_vec(&changed).unwrap(), DATE).is_err(),
                "{pointer}"
            );
        }
        let mut duplicate = value.clone();
        let row = duplicate["mappings"][0].clone();
        duplicate["mappings"].as_array_mut().unwrap().push(row);
        duplicate["resolved"] = json!(12);
        assert!(parse_memberships(&serde_json::to_vec(&duplicate).unwrap(), DATE).is_err());
        let mut conflict = value;
        conflict["mappings"][8]["symbol"] = json!("WRONG");
        assert!(parse_memberships(&serde_json::to_vec(&conflict).unwrap(), DATE).is_err());
        assert!(parse_memberships(&vec![b' '; MAX_DAILY_MAPPING_BYTES + 1], DATE).is_err());
    }

    /// Regression (2026-12-24): a refused file emptied most Stocks views with
    /// no log line at all.
    #[test]
    fn test_regression_a_refused_index_list_is_named_once_per_version() {
        let mut conflict = mapping(8);
        conflict["mappings"][8]["symbol"] = json!("WRONG");
        let bytes = serde_json::to_vec(&conflict).unwrap();
        assert_eq!(
            parse_memberships(&bytes, DATE).unwrap_err(),
            "one stock under two names"
        );
        let dir = std::env::temp_dir().join(format!("tv-refused-list-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{INDEX_MAPPING_PREFIX}{DATE}.json"));
        std::fs::write(&path, &bytes).unwrap();
        assert!(load_memberships(&dir, DATE).is_none());
        let meta = std::fs::metadata(&path).unwrap();
        let version = |len| (path.clone(), len, meta.modified().unwrap());
        assert!(
            !warn_refused_once(version(meta.len()), "again"),
            "the load above already said it"
        );
        assert!(warn_refused_once(version(meta.len() + 1), "a new version"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn index_and_fno_filter_the_universe_before_top_page() {
        let f = Fixture::new(80);
        let url = http("200 OK", prices(80, "2026-10-30T11:15:10.000000Z")).await;
        let s = snapshot(
            run(
                &f.0,
                &url,
                true,
                Filter {
                    index: Some("Nifty Bank".into()),
                    ..Filter::default()
                },
            )
            .await,
        );
        assert_eq!(
            (s.universe_total, s.stocks_priced, s.matching_total),
            (3, 3, 3)
        );
        assert_eq!(
            s.rows
                .iter()
                .map(|s| s.price.security_id)
                .collect::<Vec<_>>(),
            [6, 4, 2]
        );
        assert!(
            s.rows
                .iter()
                .all(|r| r.fno == Some(true) && r.indices.len() == 2)
        );
    }
    #[tokio::test]
    async fn search_finds_a_stock_outside_the_unfiltered_top_twenty() {
        let f = Fixture::new(80);
        let url = http("200 OK", prices(80, "2026-10-30T11:15:10.000000Z")).await;
        let s = snapshot(
            run(
                &f.0,
                &url,
                true,
                Filter {
                    fno_only: false,
                    search: "stock002".into(),
                    ..Filter::default()
                },
            )
            .await,
        );
        assert_eq!(
            (s.universe_total, s.stocks_priced, s.matching_total),
            (80, 80, 1)
        );
        assert_eq!(s.rows[0].price.security_id, 2);
    }
    #[tokio::test]
    async fn all_equities_include_non_fno_and_pagination_preserves_totals() {
        let f = Fixture::new(80);
        let url = http("200 OK", prices(80, "2026-10-30T11:15:10.000000Z")).await;
        let s = snapshot(
            run(
                &f.0,
                &url,
                true,
                Filter {
                    fno_only: false,
                    offset: 20,
                    ..Filter::default()
                },
            )
            .await,
        );
        assert_eq!(
            (
                s.universe_total,
                s.stocks_priced,
                s.matching_total,
                s.rows.len()
            ),
            (80, 80, 80, 20)
        );
        assert_eq!(s.rows[0].price.security_id, 60);
        assert!(s.rows.iter().any(|r| r.fno == Some(false)));
    }
    #[tokio::test]
    async fn missing_fno_is_unknown_for_all_but_refused_for_fno_only() {
        let f = Fixture::new(8);
        std::fs::remove_file(fno_stocks::fno_underlying_artifact_path(&f.0, DATE)).unwrap();
        let s = snapshot(run(&f.0, "http://127.0.0.1:1", true, Filter::default()).await);
        assert_eq!(s.status, SourceStatus::NoFnoList);
        assert!(s.rows.is_empty());
        let url = http("200 OK", prices(8, "2026-10-30T11:15:10.000000Z")).await;
        let s = snapshot(
            run(
                &f.0,
                &url,
                true,
                Filter {
                    fno_only: false,
                    ..Filter::default()
                },
            )
            .await,
        );
        assert!(!s.fno_list_available);
        assert!(s.rows.iter().all(|r| r.fno.is_none()));
    }
    #[tokio::test]
    async fn missing_membership_never_guesses_an_index_or_uses_yesterday() {
        let f = Fixture::new(8);
        let path = f.0.join(format!("{INDEX_MAPPING_PREFIX}{DATE}.json"));
        std::fs::rename(
            &path,
            f.0.join(format!("{INDEX_MAPPING_PREFIX}2026-10-29.json")),
        )
        .unwrap();
        for filter in [
            Filter {
                fno_only: false,
                ..Filter::default()
            },
            Filter {
                index: Some("Nifty Bank".into()),
                ..Filter::default()
            },
        ] {
            let s = snapshot(run(&f.0, "http://127.0.0.1:1", true, filter).await);
            assert_eq!(s.status, SourceStatus::NoIndexList);
            assert_eq!(s.membership_status, MembershipStatus::Unavailable);
            assert!(s.rows.is_empty());
        }
        let url = http("200 OK", prices(8, "2026-10-30T11:15:10.000000Z")).await;
        let s = snapshot(run(&f.0, &url, true, Filter::default()).await);
        assert_eq!(s.rows.len(), 4);
        assert!(s.rows.iter().all(|r| r.indices.is_empty()));
        assert_eq!(s.membership_status, MembershipStatus::Unavailable);
    }
    #[tokio::test]
    async fn closed_stale_partial_empty_and_query_failure_remain_distinct() {
        let f = Fixture::new(8);
        // After the close the stored session prices show (owner 2026-11-03).
        let url = http("200 OK", prices(8, "2026-10-30T11:15:10.000000Z")).await;
        let closed = snapshot(run(&f.0, &url, false, Filter::default()).await);
        assert_eq!(closed.status, SourceStatus::Closed);
        assert!(!closed.market_open);
        assert!(!closed.rows.is_empty());
        assert!(closed.universe_available);
        assert_eq!(closed.universe_total, 4);
        let failed_closed =
            snapshot(run(&f.0, "http://127.0.0.1:1", false, Filter::default()).await);
        assert_eq!(failed_closed.status, SourceStatus::Unreachable);
        assert!(failed_closed.rows.is_empty());
        let url = http("200 OK", prices(2, "2026-10-30T11:10:00.000000Z")).await;
        let stale = snapshot(run(&f.0, &url, true, Filter::default()).await);
        assert_eq!(stale.status, SourceStatus::Stale);
        assert_eq!((stale.universe_total, stale.stocks_priced), (4, 1));
        assert_eq!(stale.membership_status, MembershipStatus::Partial);
        let url = http("200 OK", json!({"dataset":[]}).to_string()).await;
        assert_eq!(
            snapshot(run(&f.0, &url, true, Filter::default()).await).status,
            SourceStatus::NoData
        );
        let url = http(
            "400 Bad Request",
            json!({"error":"private detail"}).to_string(),
        )
        .await;
        let failed = run(&f.0, &url, true, Filter::default()).await;
        assert!(
            !serde_json::to_string(&failed)
                .unwrap()
                .contains("private detail")
        );
        assert_eq!(snapshot(failed).status, SourceStatus::QueryFailed);
        assert_eq!(
            snapshot(run(&f.0, "http://127.0.0.1:1", true, Filter::default()).await).status,
            SourceStatus::Unreachable
        );
    }
    #[tokio::test]
    async fn chosen_minute_reads_the_stored_session_even_while_the_market_is_open() {
        // Owner 2026-11-03: pick any stored date and time on the movers page.
        let f = Fixture::new(8);
        let url = http("200 OK", prices(8, "2026-10-30T09:59:10.000000Z")).await;
        let filter = Filter {
            as_of: Some("2026-10-30T10:00".into()),
            ..Filter::default()
        };
        let s = snapshot(run(&f.0, &url, true, filter.clone()).await);
        assert_eq!(s.status, SourceStatus::Closed);
        assert!(!s.market_open);
        assert!(!s.rows.is_empty());
        assert_eq!(s.filter, filter);
        assert_eq!(s.as_of_ist.as_deref(), Some("09:59:10"));
        assert_eq!(s.data_age_secs, Some(50));
        // Before that day's 09:15 nothing traded: an empty `closed`, no query.
        let early = Filter {
            as_of: Some("2026-10-30T09:00".into()),
            ..Filter::default()
        };
        let s = snapshot(run(&f.0, "http://127.0.0.1:1", true, early).await);
        assert_eq!(s.status, SourceStatus::Closed);
        assert!(s.rows.is_empty());
    }
    #[tokio::test]
    async fn direction_and_missing_close_are_filtered_before_pagination() {
        let f = Fixture::new(8);
        let data=json!({"dataset":[[2,"NSE_EQ",90.0,100.0,1,90.0,"2026-10-30T11:15:10Z"],[4,"NSE_EQ",80.0,100.0,1,80.0,"2026-10-30T11:15:10Z"],[6,"NSE_EQ",100.0,null,1,100.0,"2026-10-30T11:15:10Z"],[8,"NSE_EQ",100.0,100.0,1,100.0,"2026-10-30T11:15:10Z"]]}).to_string();
        let url = http("200 OK", data.clone()).await;
        let s = snapshot(
            run(
                &f.0,
                &url,
                true,
                Filter {
                    direction: Direction::Losers,
                    ..Filter::default()
                },
            )
            .await,
        );
        assert_eq!(
            s.rows
                .iter()
                .map(|r| r.price.security_id)
                .collect::<Vec<_>>(),
            [4, 2]
        );
        let url = http("200 OK", data).await;
        let s = snapshot(run(&f.0, &url, true, Filter::default()).await);
        assert_eq!(s.matching_total, 4);
        assert_eq!(s.rows.last().unwrap().price.change_pct, None);
        assert!(s.rows.iter().any(|r| r.price.change_pct == Some(0.0)));
    }
    #[tokio::test]
    async fn another_segment_cannot_supply_a_price_or_membership() {
        let f = Fixture::new(8);
        let data=json!({"dataset":[[2,"IDX_I",50000.0,40000.0,1,1.0,"2026-10-30T11:15:10Z"],[4,"NSE_EQ",110.0,100.0,1,1.0,"2026-10-30T11:15:10Z"]]}).to_string();
        let url = http("200 OK", data).await;
        let s = snapshot(run(&f.0, &url, true, Filter::default()).await);
        assert_eq!(s.rows.len(), 1);
        assert_eq!(s.rows[0].price.security_id, 4);
        assert_eq!(s.rows[0].price.segment, "NSE_EQ");
    }
    #[tokio::test]
    async fn new_route_preserves_bearer_auth_and_validates_filter() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use secrecy::SecretString;
        use tower::ServiceExt;
        let state = fno_stocks::tests::mock_state(1);
        let auth = crate::middleware::ApiAuthConfig::from_token(SecretString::from(
            "mover-secret".to_owned(),
        ));
        let router = crate::build_router_with_auth(state, &[], auth, false);
        let request = |path, token: bool| {
            let mut r = Request::builder().uri(path);
            if token {
                r = r.header("authorization", "Bearer mover-secret");
            }
            r.body(Body::empty()).unwrap()
        };
        assert_eq!(
            router
                .clone()
                .oneshot(request("/api/stock-movers", false))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            router
                .clone()
                .oneshot(request("/api/stock-movers?offset=1", true))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            router
                .oneshot(request("/api/stock-movers?command=evil", true))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    #[tokio::test]
    async fn api_cache_answers_every_live_filter_from_one_universe_and_retains_original_clock() {
        let state = fno_stocks::tests::mock_state(1);
        let clk = LiveClock::at(utc_of("2026-10-30 11:15:30"));
        let observed_clk = LiveClock::at(utc_of("2026-10-30 11:15:20"));
        let observed = observed_clk.now_epoch;
        let mut universe = cached_universe_at(observed_clk);
        Arc::make_mut(&mut universe)
            .membership
            .as_mut()
            .unwrap()
            .mtf = Some(MtfTerms {
            observed_at_epoch_secs: observed,
            leverage_by_security_id: [(1, 1.0)].into(),
        });
        seed_cache_at(&state, None, universe, observed_clk).await;
        for f in [
            Filter::default(),
            Filter {
                category: Some(tickvault_common::operator_stock_movers_wire::MoversCategory::Mtf),
                ..Filter::default()
            },
            Filter {
                fno_only: false,
                ..Filter::default()
            },
        ] {
            let response = get_stock_movers_at(&state, f.clone(), clk, || clk).await;
            assert_eq!(response.headers()["x-tv-cache"], "hit", "{f:?}");
            let reply = reply_of(response).await;
            assert_eq!(
                reply.captured_at_epoch_secs, observed,
                "original clock kept"
            );
            let answer = snapshot(reply);
            if f.category.is_some() {
                assert_eq!(answer.mtf_coverage.unwrap().eligible, 1);
            }
            assert_eq!(answer.filter, f);
        }
        // A chosen minute is a different universe: never served from the live one.
        let response = get_stock_movers_at(
            &state,
            Filter {
                as_of: Some("2026-11-03T15:29".into()),
                ..Filter::default()
            },
            clk,
            || clk,
        )
        .await;
        assert_eq!(response.headers()["x-tv-cache"], "miss");
    }
    #[tokio::test]
    async fn test_build_live_universe_never_panics_and_builds_a_valid_universe() {
        // No lists in the test working directory and no QuestDB: the build
        // still returns a well-formed universe (no query, no lists).
        let state = fno_stocks::tests::mock_state(1);
        let clock = LiveClock::now();
        let universe = build_live_universe(&state, clock).await;
        assert!(universe.valid(), "{universe:?}");
        assert_eq!(universe.market_open, clock.market_open);
        assert_eq!(universe.observed_at_epoch_secs, clock.now_epoch);
        let expected_at = if clock.market_open {
            clock.now_ist
        } else {
            fno_stocks::closed_read_anchor(clock.now_ist)
        };
        assert_eq!(universe.read_at_ist_secs, expected_at.and_utc().timestamp());
        assert_eq!(
            universe.trading_date_ist,
            expected_at.format("%Y-%m-%d").to_string()
        );
        assert!(universe.fno.is_none() && universe.membership.is_none());
    }
    #[tokio::test]
    async fn test_wave55_build_live_universe_all_24h_regimes_and_year_rollover() {
        let state = fno_stocks::tests::mock_state(1);
        let cases = [
            // Pre-07:30 closed weekday reads anchor to prev_day 23:59:59 IST.
            (
                "2026-10-30 00:00:00",
                false,
                "2026-10-29",
                "2026-10-29 23:59:59",
            ),
            (
                "2026-10-30 06:35:20",
                false,
                "2026-10-29",
                "2026-10-29 23:59:59",
            ),
            (
                "2026-10-30 07:29:59",
                false,
                "2026-10-29",
                "2026-10-29 23:59:59",
            ),
            // 07:30:00 and later stay on the new calendar day.
            (
                "2026-10-30 07:30:00",
                false,
                "2026-10-30",
                "2026-10-30 07:30:00",
            ),
            (
                "2026-10-30 08:30:00",
                false,
                "2026-10-30",
                "2026-10-30 08:30:00",
            ),
            // Regular open session (Friday).
            (
                "2026-10-30 11:15:30",
                true,
                "2026-10-30",
                "2026-10-30 11:15:30",
            ),
            // Post-close evening through midnight.
            (
                "2026-10-30 16:00:00",
                false,
                "2026-10-30",
                "2026-10-30 16:00:00",
            ),
            (
                "2026-10-30 23:59:59",
                false,
                "2026-10-30",
                "2026-10-30 23:59:59",
            ),
            // Weekend (Saturday): pre-07:30 anchors to Friday; daytime stays closed on Saturday.
            (
                "2026-10-31 06:35:20",
                false,
                "2026-10-30",
                "2026-10-30 23:59:59",
            ),
            (
                "2026-10-31 11:15:30",
                false,
                "2026-10-31",
                "2026-10-31 11:15:30",
            ),
            // Year rollover: 2026-12-31 23:59:59 -> 2027-01-01 00:00:00 / 07:29:59 / 07:30:00 IST.
            (
                "2026-12-31 23:59:59",
                false,
                "2026-12-31",
                "2026-12-31 23:59:59",
            ),
            (
                "2027-01-01 00:00:00",
                false,
                "2026-12-31",
                "2026-12-31 23:59:59",
            ),
            (
                "2027-01-01 07:29:59",
                false,
                "2026-12-31",
                "2026-12-31 23:59:59",
            ),
            (
                "2027-01-01 07:30:00",
                false,
                "2027-01-01",
                "2027-01-01 07:30:00",
            ),
        ];
        for (ist_text, expected_open, expected_date, expected_read_at) in cases {
            let clk = LiveClock::at(utc_of(ist_text));
            assert_eq!(clk.market_open, expected_open, "{ist_text}");
            let universe = build_live_universe(&state, clk).await;
            assert!(universe.valid(), "{ist_text}: {universe:?}");
            assert_eq!(universe.market_open, expected_open, "{ist_text}");
            assert_eq!(universe.observed_at_epoch_secs, clk.now_epoch, "{ist_text}");
            assert_eq!(universe.trading_date_ist, expected_date, "{ist_text}");
            assert_eq!(
                universe.read_at_ist_secs,
                at(expected_read_at).and_utc().timestamp(),
                "{ist_text}"
            );
            assert_eq!(universe.usable_at(clk.now_epoch), Ok(()), "{ist_text}");
        }
    }
    #[tokio::test]
    async fn test_wave55_get_stock_movers_at_is_deterministic_across_boundaries() {
        let state = fno_stocks::tests::mock_state(1);
        // Seed at 07:29:59 IST: valid at 07:29:59, expired at 07:30:00 (returns Busy on straddle).
        let before = LiveClock::at(utc_of("2026-10-30 07:29:59"));
        let at_rollover = LiveClock::at(utc_of("2026-10-30 07:30:00"));
        let universe = cached_universe_at(before);
        seed_cache_at(&state, None, Arc::clone(&universe), before).await;

        let ok_resp = get_stock_movers_at(&state, Filter::default(), before, || before).await;
        assert_eq!(ok_resp.headers()["x-tv-cache"], "hit");
        assert_eq!(
            reply_of(ok_resp).await,
            select(&universe, &Filter::default())
        );

        let straddle_resp =
            get_stock_movers_at(&state, Filter::default(), before, || at_rollover).await;
        assert_eq!(straddle_resp.headers()["x-tv-cache"], "hit");
        assert_eq!(
            reply_of(straddle_resp).await.outcome,
            Outcome::Error {
                code: BridgeError::Busy
            }
        );
    }
    #[tokio::test]
    async fn test_build_live_universe_in_reads_only_the_supplied_artifact_directory() {
        let now_ist = at("2026-10-30 08:00:00");
        let clock = LiveClock {
            now_ist,
            market_open: false,
            now_epoch: now_ist.and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64,
        };
        let state = fno_stocks::tests::mock_state(1);
        for count in [1, 3] {
            let fixture = Fixture::new(count);
            let u = build_live_universe_in(&state, clock, &fixture.0).await;
            assert!(u.valid());
            assert_eq!(u.membership.unwrap().names.len(), count);
        }
    }
    fn cached_universe_at(clock: LiveClock) -> Arc<MoversUniverse> {
        let listed = ListedStock {
            security_id: 1,
            segment_code: EXCHANGE_SEGMENT_NSE_EQ,
            name: "STOCK001".into(),
        };
        let anchor = if clock.market_open {
            clock.now_ist
        } else {
            fno_stocks::closed_read_anchor(clock.now_ist)
        };
        Arc::new(MoversUniverse {
            format_version: UNIVERSE_FORMAT_VERSION,
            trading_date_ist: anchor.format("%Y-%m-%d").to_string(),
            observed_at_epoch_secs: clock.now_epoch,
            read_at_ist_secs: anchor.and_utc().timestamp(),
            market_open: clock.market_open,
            window_secs: UNIVERSE_DEFAULT_WINDOW_SECS,
            prices: UniversePrices::Rows { rows: Vec::new() },
            fno: Some(vec![listed.clone()]),
            membership: Some(UniverseMembership {
                mtf: None,
                names: vec![listed],
                indices: vec!["Nifty 50".into()],
                by_stock: vec![StockIndices {
                    security_id: 1,
                    segment_code: EXCHANGE_SEGMENT_NSE_EQ,
                    indices: vec![0],
                }],
                partial: false,
            }),
        })
    }
    async fn seed_cache_at(
        state: &SharedAppState,
        as_of: Option<String>,
        universe: Arc<MoversUniverse>,
        clock: LiveClock,
    ) {
        let deadline =
            snapshot_deadline(universe.observed_at_epoch_secs).unwrap_or(clock.now_epoch + 60);
        *state.stock_movers_cache().slot.lock().await =
            Some((Instant::now(), as_of, universe, deadline, clock.market_open));
    }
    async fn reply_of(response: Response) -> Reply {
        let bytes = axum::body::to_bytes(response.into_body(), MAX_WIRE_BYTES)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }
    #[tokio::test]
    async fn invalid_or_future_newest_rows_cannot_refresh_old_valid_prices() {
        let f = Fixture::new(8);
        let data=json!({"dataset":[[2,"NSE_EQ",110.0,100.0,1,1.0,"2026-10-30T11:10:00Z"],[4,"NSE_EQ",0.0,100.0,1,1.0,"2026-10-30T11:15:30Z"],[6,"NSE_EQ",110.0,100.0,1,1.0,"2026-10-30T11:16:00Z"]]}).to_string();
        let url = http("200 OK", data).await;
        let s = snapshot(run(&f.0, &url, true, Filter::default()).await);
        assert_eq!(s.status, SourceStatus::Stale);
        assert_eq!(s.data_age_secs, Some(330));
        assert_eq!(s.rows.len(), 1);
        assert_eq!(s.rows[0].price.security_id, 2);
    }
    #[tokio::test]
    async fn unknown_index_does_not_fall_back_to_unfiltered_prices() {
        let f = Fixture::new(8);
        let s = snapshot(
            run(
                &f.0,
                "http://127.0.0.1:1",
                true,
                Filter {
                    index: Some("Not a real index".into()),
                    ..Filter::default()
                },
            )
            .await,
        );
        assert_eq!(s.status, SourceStatus::NoIndexList);
        assert!(!s.universe_available);
        assert!(s.rows.is_empty());
    }
    #[tokio::test]
    async fn duplicate_price_identity_and_over_cap_database_body_are_refused() {
        let f = Fixture::new(8);
        let row = json!([2, "NSE_EQ", 110.0, 100.0, 1, 1.0, "2026-10-30T11:15:10Z"]);
        let url = http("200 OK", json!({"dataset":[row.clone(),row]}).to_string()).await;
        assert!(matches!(
            run(&f.0, &url, true, Filter::default()).await.outcome,
            Outcome::Error {
                code: BridgeError::InvalidResponse
            }
        ));
        let url = http(
            "200 OK",
            " ".repeat(tickvault_common::operator_movers_wire::MAX_SOURCE_BYTES + 1),
        )
        .await;
        assert_eq!(
            snapshot(run(&f.0, &url, true, Filter::default()).await).status,
            SourceStatus::QueryFailed
        );
    }
    #[test]
    fn worst_case_escaped_membership_never_raises_the_ssm_byte_cap() {
        let mut prices = FnoStocksResponse::empty("live", true, 20, 1_800_000_000);
        prices.as_of_ist = Some("10:15:00".into());
        prices.data_age_secs = Some(2);
        prices.stocks_priced = 20;
        prices.stocks = (1..=20)
            .map(|id| fno_stocks::FnoStockRow {
                security_id: id,
                segment: "NSE_EQ",
                name: "\\".repeat(128),
                ltp: 100.0,
                prev_close: Some(100.0),
                change: Some(1.0),
                change_pct: Some(1.0),
                volume: Some(1),
                value_cr: Some(0.1),
                last_trade_ist: "10:15:00".into(),
            })
            .collect();
        let indices: Vec<_> = (0..MAX_INDEX_NAMES)
            .map(|n| format!("{n:02}{}", "\\".repeat(MAX_INDEX_NAME_BYTES - 2)))
            .collect();
        let membership = Memberships {
            mtf: None,
            mtf_history: Vec::new(),
            names: HashMap::new(),
            indices,
            by_stock: (1..=20)
                .map(|id| ((id, 1), (0..MAX_INDEX_NAMES).collect()))
                .collect(),
            partial: false,
        };
        let reply = finish(
            prices,
            Filter {
                fno_only: false,
                ..Filter::default()
            },
            Some(&membership),
            None,
        );
        assert_eq!(
            reply.outcome,
            Outcome::Error {
                code: BridgeError::ResponseTooLarge
            }
        );
        assert!(serde_json::to_vec(&reply).unwrap().len() < MAX_WIRE_BYTES);
    }
    #[tokio::test]
    async fn concurrent_api_request_returns_busy_without_an_unbounded_wait_queue() {
        let state = fno_stocks::tests::mock_state(1);
        let held = state.stock_movers_cache().slot.lock().await;
        let response = tokio::time::timeout(
            Duration::from_millis(50),
            get_stock_movers(State(state.clone()), Query(Filter::default())),
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), 1000)
            .await
            .unwrap();
        let reply: Reply = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            reply.outcome,
            Outcome::Error {
                code: BridgeError::Busy
            }
        );
        drop(held);
    }
    #[test]
    fn cache_deadline_stops_at_open_close_and_ist_day_boundaries() {
        let epoch = |text| at(text).and_utc().timestamp() - IST_UTC_OFFSET_SECONDS_I64;
        for (observed, expiry) in [
            ("2026-10-30 07:29:59", "2026-10-30 07:30:00"),
            ("2026-10-30 08:59:59", "2026-10-30 09:00:00"),
            ("2026-10-30 15:44:59", "2026-10-30 15:45:00"),
            ("2026-10-30 23:59:59", "2026-10-31 00:00:00"),
            ("2026-10-30 10:00:00", "2026-10-30 10:01:00"),
        ] {
            let deadline = snapshot_deadline(epoch(observed)).unwrap();
            assert_eq!(deadline, epoch(expiry));
            assert!(cache_current(deadline, true, deadline - 1, true));
            assert!(!cache_current(deadline, true, deadline, true));
            assert!(!cache_current(deadline, true, deadline - 1, false));
            assert!(!cache_current(deadline, false, deadline - 1, true));
        }
        assert!(snapshot_deadline(i64::MAX).is_none());
    }

    #[tokio::test]
    async fn query_accepts_full_thousand_and_refuses_an_overflow_probe_row() {
        let f = Fixture::new(1000);
        let url = http("200 OK", prices(1000, "2026-10-30T11:15:10Z")).await;
        let s = snapshot(
            run(
                &f.0,
                &url,
                true,
                Filter {
                    fno_only: false,
                    search: "STOCK001".into(),
                    ..Filter::default()
                },
            )
            .await,
        );
        assert_eq!(
            (s.universe_total, s.stocks_priced, s.matching_total),
            (1000, 1000, 1)
        );
        assert_eq!(s.rows[0].price.security_id, 1);
        let url = http("200 OK", prices(1001, "2026-10-30T11:15:10Z")).await;
        let s = snapshot(
            run(
                &f.0,
                &url,
                true,
                Filter {
                    fno_only: false,
                    ..Filter::default()
                },
            )
            .await,
        );
        assert_eq!(s.status, SourceStatus::QueryFailed);
        assert!(s.rows.is_empty());
    }
    #[test]
    fn fno_metadata_cache_rereads_replacement_and_refuses_deleted_or_torn_list() {
        let f = Fixture::new(8);
        let path = fno_stocks::fno_underlying_artifact_path(&f.0, DATE);
        assert_eq!(fno_stocks::load_fno_underlyings(&path).unwrap().len(), 4);
        std::fs::write(&path,br#"{"count":1,"mappings":[{"index_name":"FNO_UNDERLYING","symbol":"NEW","security_id":100,"exchange_segment":1}]}"#).unwrap();
        assert_eq!(
            fno_stocks::load_fno_underlyings(&path)
                .unwrap()
                .name_of(100, 1),
            Some("NEW")
        );
        std::fs::write(&path, br#"{"count":5,"mappings":[]}"#).unwrap();
        assert!(fno_stocks::load_fno_underlyings(&path).is_none());
        std::fs::remove_file(path).unwrap();
        assert!(
            fno_stocks::load_fno_underlyings(&fno_stocks::fno_underlying_artifact_path(&f.0, DATE))
                .is_none()
        );
    }
    #[tokio::test]
    async fn test_require_configured_bearer_auth_refuses_disabled_or_empty_auth_even_during_paper_boot()
     {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use secrecy::SecretString;
        use tower::ServiceExt;
        let mut forced = crate::middleware::ApiAuthConfig::disabled();
        forced.enabled = true;
        for auth in [
            crate::middleware::ApiAuthConfig::disabled(),
            crate::middleware::ApiAuthConfig::from_token(SecretString::from(String::new())),
            forced,
        ] {
            let router =
                crate::build_router_with_auth(fno_stocks::tests::mock_state(1), &[], auth, true);
            for path in ["/api/fno-stocks", "/api/stock-movers"] {
                for token in [None, Some("Bearer "), Some("Bearer arbitrary")] {
                    let mut request = Request::builder().uri(path);
                    if let Some(token) = token {
                        request = request.header("authorization", token);
                    }
                    assert_eq!(
                        router
                            .clone()
                            .oneshot(request.body(Body::empty()).unwrap())
                            .await
                            .unwrap()
                            .status(),
                        StatusCode::SERVICE_UNAVAILABLE,
                        "{path} {token:?}"
                    );
                }
            }
        }
    }
    #[tokio::test]
    async fn test_require_configured_bearer_auth_distinguishes_missing_wrong_and_correct_tokens() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use secrecy::SecretString;
        use tower::ServiceExt;
        let state = fno_stocks::tests::mock_state(1);
        state.fno_stocks_cache().put("{}".into());
        let clk = LiveClock::now();
        seed_cache_at(&state, None, cached_universe_at(clk), clk).await;
        let auth = crate::middleware::ApiAuthConfig::from_token(SecretString::from(
            "configured-test-token".to_owned(),
        ));
        let router = crate::build_router_with_auth(state, &[], auth, true);
        for path in ["/api/fno-stocks", "/api/stock-movers"] {
            for (token, status) in [
                (None, StatusCode::UNAUTHORIZED),
                (Some("Bearer wrong"), StatusCode::UNAUTHORIZED),
                (Some("Bearer configured-test-token"), StatusCode::OK),
            ] {
                let mut request = Request::builder().uri(path);
                if let Some(token) = token {
                    request = request.header("authorization", token);
                }
                assert_eq!(
                    router
                        .clone()
                        .oneshot(request.body(Body::empty()).unwrap())
                        .await
                        .unwrap()
                        .status(),
                    status,
                    "{path}"
                );
            }
        }
    }

    // ------------------------------------------- plan PR MV review fixes
    /// UTC instant of an IST wall time.
    fn utc_of(ist_text: &str) -> chrono::DateTime<chrono::Utc> {
        (at(ist_text) - chrono::Duration::seconds(IST_UTC_OFFSET_SECONDS_I64)).and_utc()
    }

    #[test]
    fn test_universe_constants_equal_the_fno_stocks_constants() {
        use tickvault_common::operator_movers_universe::UNIVERSE_LIVE_MAX_AGE_SECS;
        assert_eq!(
            UNIVERSE_LIVE_MAX_AGE_SECS,
            fno_stocks::FNO_STOCKS_LIVE_MAX_AGE_SECS
        );
        assert_eq!(
            UNIVERSE_DEFAULT_WINDOW_SECS,
            fno_stocks::FNO_STOCKS_WINDOW_SECS
        );
    }

    #[test]
    fn test_live_clock_takes_session_state_and_time_from_one_instant() {
        // Fri 2026-10-30 15:44:59 and 15:45:00 IST.
        let before = LiveClock::at(utc_of("2026-10-30 15:44:59"));
        let after = LiveClock::at(utc_of("2026-10-30 15:45:00"));
        assert_eq!(before.now_ist, at("2026-10-30 15:44:59"));
        assert_eq!(after.now_ist, at("2026-10-30 15:45:00"));
        assert_eq!(after.now_epoch, utc_of("2026-10-30 15:45:00").timestamp());
        assert!(!after.market_open, "15:45 is closed");
        assert_eq!(
            before.market_open,
            tickvault_common::market_hours::is_trading_session_at(before.now_epoch)
        );
        // Saturday: never open.
        assert!(!LiveClock::at(utc_of("2026-10-31 11:00:00")).market_open);
        let now = LiveClock::now();
        assert!((now.now_epoch - chrono::Utc::now().timestamp()).abs() <= 1);
    }

    fn clock(ist_text: &str, market_open: bool) -> LiveClock {
        let at_utc = utc_of(ist_text);
        LiveClock {
            market_open,
            now_ist: at(ist_text),
            now_epoch: at_utc.timestamp(),
        }
    }

    #[test]
    fn test_closed_read_key_names_the_date_and_window_end_of_a_closed_read_only() {
        assert_eq!(closed_read_key(clock("2026-10-30 11:00:00", true)), None);
        assert_eq!(
            closed_read_key(clock("2026-10-30 09:10:00", false)),
            None,
            "before 09:15 nothing is queried"
        );
        let evening = closed_read_key(clock("2026-10-30 16:05:00", false)).unwrap();
        assert_eq!(evening.date_ist, DATE);
        assert_eq!(
            evening.window_end_ist_secs,
            at("2026-10-30 15:40:00").and_utc().timestamp()
        );
        assert_eq!(
            closed_read_key(clock("2026-10-30 22:30:00", false)),
            Some(evening.clone()),
            "the same read all evening"
        );
        assert_ne!(
            closed_read_key(clock("2026-10-31 16:05:00", false)),
            Some(evening),
            "a new date is a new read"
        );
        // A closed day inside the session hours: the window end moves.
        assert_ne!(
            closed_read_key(clock("2026-10-31 11:00:00", false)),
            closed_read_key(clock("2026-10-31 11:00:05", false))
        );
    }

    #[test]
    fn test_restamped_moves_only_the_observation_and_only_for_the_same_closed_read() {
        let first = clock("2026-10-30 16:05:00", false);
        let key = closed_read_key(first).unwrap();
        let plan = plan_read(first.now_ist, false, None);
        let fetched = Fetched::Rows(vec![TickRow {
            security_id: 2,
            segment_code: EXCHANGE_SEGMENT_NSE_EQ,
            ltp: 110.0,
            close: Some(100.0),
            session_open: None,
            session_high: None,
            session_low: None,
            volume: Some(5),
            avg_price: None,
            ts: at("2026-10-30 15:29:00"),
        }]);
        let built = assemble_universe(&plan, None, None, fetched);
        let later = clock("2026-10-30 18:00:00", false);
        let again = restamped(&built, &key, later).unwrap();
        let fresh_plan = plan_read(later.now_ist, false, None);
        assert_eq!(again.observed_at_epoch_secs, fresh_plan.observed);
        assert_eq!(again.observed_at_epoch_secs, later.now_epoch);
        assert_eq!(
            again.read_at_ist_secs,
            at("2026-10-30 18:00:00").and_utc().timestamp()
        );
        let mut expected = built.clone();
        expected.observed_at_epoch_secs = again.observed_at_epoch_secs;
        expected.read_at_ist_secs = again.read_at_ist_secs;
        assert_eq!(again, expected, "rows, lists and window unchanged");
        assert!(again.valid());
        assert!(restamped(&built, &key, clock("2026-10-31 16:05:00", false)).is_none());
        assert!(restamped(&built, &key, clock("2026-10-30 16:05:00", true)).is_none());
        let mut open = built.clone();
        open.market_open = true;
        assert!(restamped(&open, &key, later).is_none());
    }

    /// Regression (2026-12-24): a chosen past minute kept only the 2 s slot,
    /// so each click re-read the session from 09:15.
    #[test]
    fn test_regression_settled_reuse_serves_a_past_minute_without_a_query() {
        let chosen = at("2026-10-30 15:29:00");
        let first = clock("2026-10-30 18:00:00", false);
        let rows = || {
            Fetched::Rows(vec![TickRow {
                security_id: 2,
                segment_code: EXCHANGE_SEGMENT_NSE_EQ,
                ltp: 110.0,
                close: Some(100.0),
                session_open: None,
                session_high: None,
                session_low: None,
                volume: Some(5),
                avg_price: None,
                ts: at("2026-10-30 15:28:00"),
            }])
        };
        let build = |c: LiveClock, read_at, fetched| {
            assemble_universe(
                &plan_read(c.now_ist, c.market_open, read_at),
                None,
                None,
                fetched,
            )
        };
        let held = build(first, Some(chosen), rows());
        let later = clock("2026-10-30 18:00:40", false);
        // Exactly what a fresh query at `later` with the same rows gives.
        assert_eq!(
            settled_reuse(&held, later, Some(chosen)),
            Some(build(later, Some(chosen), rows()))
        );
        // The live view after the close is the same kind of read.
        let evening = build(first, None, rows());
        assert_eq!(
            settled_reuse(&evening, later, None),
            Some(build(later, None, rows()))
        );
        // Another minute or another day is another window.
        for other in ["2026-10-30 11:00:00", "2026-10-29 15:29:00"] {
            assert_eq!(settled_reuse(&held, later, Some(at(other))), None);
        }
        // An open session, an unsettled minute, and a failed read never reuse.
        let open = clock("2026-10-30 11:00:00", true);
        assert_eq!(settled_reuse(&build(open, None, rows()), open, None), None);
        let recent = clock("2026-10-30 15:33:59", true);
        let just_read = build(recent, Some(chosen), rows());
        assert_eq!(settled_reuse(&just_read, recent, Some(chosen)), None);
        let settled = clock("2026-10-30 15:34:00", true);
        assert!(settled_reuse(&just_read, settled, Some(chosen)).is_some());
        let failed = build(
            first,
            Some(chosen),
            Fetched::Failed(QueryFailure::Unreachable),
        );
        assert_eq!(settled_reuse(&failed, later, Some(chosen)), None);
    }

    /// The route itself reuses a settled minute past the 2 s slot and re-reads
    /// it after the 60 s bound (2026-12-24).
    #[tokio::test]
    async fn test_regression_route_reuses_a_settled_minute_for_a_bounded_time() {
        let read_at_ist = at("2026-11-03 15:29:00");
        let read_at = read_at_ist.and_utc().timestamp();
        let clk = LiveClock::at(utc_of("2026-11-03 18:00:00"));
        let held_clk = LiveClock {
            market_open: false,
            now_ist: read_at_ist,
            now_epoch: read_at - IST_UTC_OFFSET_SECONDS_I64,
        };
        for (age_secs, label) in [
            (CACHE_TTL_SECONDS + 1, "hit"),
            (SETTLED_REUSE_TTL_SECONDS + 1, "miss"),
        ] {
            let Some(stored) = Instant::now().checked_sub(Duration::from_secs(age_secs)) else {
                continue; // a host up for less than a minute cannot hold this age
            };
            let state = fno_stocks::tests::mock_state(1);
            let held = cached_universe_at(held_clk);
            let as_of = Some("2026-11-03T15:29".to_owned());
            // A passed reply deadline: only the settled path can answer.
            *state.stock_movers_cache().slot.lock().await =
                Some((stored, as_of.clone(), held, 0, false));
            let filter = Filter {
                as_of,
                ..Filter::default()
            };
            let response = get_stock_movers_at(&state, filter, clk, || clk).await;
            assert_eq!(response.headers()["x-tv-cache"], label, "{age_secs} s old");
            assert_eq!(
                reply_of(response).await.captured_at_epoch_secs,
                clk.now_epoch,
                "the reply carries this request's clock"
            );
        }
    }

    #[test]
    fn test_file_cache_keeps_today_and_one_other_date() {
        let cache: fno_stocks::FileCache<u32> = fno_stocks::FileCache::new();
        let t = SystemTime::UNIX_EPOCH;
        let today = Path::new("/x/today.json");
        let other = Path::new("/x/other.json");
        let third = Path::new("/x/third.json");
        assert!(cache.get(today, 1, t).is_none());
        cache.put(today, 1, t, Arc::new(1));
        cache.put(other, 1, t, Arc::new(2));
        assert_eq!(
            cache.get(today, 1, t).as_deref(),
            Some(&1),
            "today survives"
        );
        assert_eq!(cache.get(other, 1, t).as_deref(), Some(&2));
        assert!(cache.get(today, 2, t).is_none(), "a changed file is a miss");
        cache.put(today, 2, t, Arc::new(3));
        assert_eq!(cache.get(today, 2, t).as_deref(), Some(&3));
        assert_eq!(cache.get(other, 1, t).as_deref(), Some(&2));
        // A third path evicts the least recently used one (today, here).
        cache.put(third, 1, t, Arc::new(4));
        assert!(cache.get(today, 2, t).is_none());
        assert_eq!(cache.get(other, 1, t).as_deref(), Some(&2));
        assert_eq!(cache.get(third, 1, t).as_deref(), Some(&4));
    }

    #[test]
    fn test_wave51_plan_read_and_settled_reuse_across_midnight() {
        let dec31_start = at("2026-12-31 09:15:00");
        let dec31_end = at("2026-12-31 15:40:00");
        let dec31_cas_end = at("2026-12-31 15:45:00");

        // Live closed reads at 23:55:00 Dec 31 and 00:00:00..07:29:59 Jan 1 all plan
        // the exact same Dec 31 closed window and closed_read_key.
        let key_2355 = closed_read_key(clock("2026-12-31 23:55:00", false)).expect("23:55 key");
        assert_eq!(key_2355.date_ist, "2026-12-31");
        assert_eq!(
            key_2355.window_end_ist_secs,
            dec31_cas_end.and_utc().timestamp()
        );
        for ts in [
            "2027-01-01 00:00:00",
            "2027-01-01 00:20:00",
            "2027-01-01 07:29:59",
        ] {
            let plan = plan_read(at(ts), false, None);
            assert!(!plan.open, "{ts}");
            assert_eq!(plan.at, at("2026-12-31 23:59:59"), "{ts}");
            assert_eq!(plan.window, Some((dec31_start, dec31_end, true)), "{ts}");
            assert_eq!(
                plan.auction_window,
                Some((dec31_start, dec31_cas_end)),
                "{ts}"
            );
            assert_eq!(
                closed_read_key(clock(ts, false)),
                Some(key_2355.clone()),
                "{ts}"
            );
        }

        // At 07:30:00 Jan 1, live closed read transitions cleanly to BeforeSession on 2027-01-01.
        let plan_0730 = plan_read(at("2027-01-01 07:30:00"), false, None);
        assert_eq!(plan_0730.at, at("2027-01-01 07:30:00"));
        assert_eq!(plan_0730.window, None);
        assert_eq!(plan_0730.auction_window, None);
        assert_eq!(closed_read_key(clock("2027-01-01 07:30:00", false)), None);

        // Explicit historical read_at_ist = Some(2027-01-01 00:20:00) is NOT rolled back.
        let explicit = plan_read(
            at("2027-01-01 00:25:00"),
            false,
            Some(at("2027-01-01 00:20:00")),
        );
        assert_eq!(explicit.at, at("2027-01-01 00:20:00"));
        assert_eq!(explicit.window, None);

        // Live open read is never anchored backward.
        let open_plan = plan_read(at("2027-01-01 00:20:00"), true, None);
        assert!(open_plan.open);
        assert_eq!(open_plan.at, at("2027-01-01 00:20:00"));

        // settled_reuse hits cleanly across 23:55:00 -> 00:00:00 -> 00:20:00 -> 07:29:59
        // and rejects at 07:30:00 or explicit historical Jan 1 read_at_ist.
        let first = clock("2026-12-31 23:55:00", false);
        let held = assemble_universe(
            &plan_read(first.now_ist, false, None),
            None,
            None,
            Fetched::Rows(vec![TickRow {
                security_id: 2,
                segment_code: EXCHANGE_SEGMENT_NSE_EQ,
                ltp: 110.0,
                close: Some(100.0),
                session_open: None,
                session_high: None,
                session_low: None,
                volume: Some(5),
                avg_price: None,
                ts: at("2026-12-31 15:42:00"),
            }]),
        );
        for ts in [
            "2027-01-01 00:00:00",
            "2027-01-01 00:20:00",
            "2027-01-01 07:29:59",
        ] {
            let later = clock(ts, false);
            let reused = settled_reuse(&held, later, None)
                .expect("settled_reuse must hit across midnight before 07:30");
            assert_eq!(reused.trading_date_ist, "2026-12-31", "{ts}");
            assert_eq!(reused.observed_at_epoch_secs, later.now_epoch, "{ts}");
            assert_eq!(
                reused.read_at_ist_secs,
                at("2026-12-31 23:59:59").and_utc().timestamp(),
                "{ts}"
            );
            assert_eq!(reused.prices, held.prices, "{ts}");
        }
        assert!(settled_reuse(&held, clock("2027-01-01 07:30:00", false), None).is_none());
        assert!(
            settled_reuse(
                &held,
                clock("2027-01-01 00:25:00", false),
                Some(at("2027-01-01 00:20:00")),
            )
            .is_none()
        );
    }
}

/// Plan PR MV identity proof: for random lists, memberships, database rows,
/// clocks, query outcomes and filters, `select` over the universe equals the
/// reply the per-filter path (`oracle`) produced from the same inputs, and a
/// JSON round trip of the universe changes nothing.
#[cfg(test)]
mod select_equivalence {
    use super::*;
    use proptest::prelude::*;
    use tickvault_common::operator_stock_movers_wire::{Direction, Outcome, SortColumn, SortOrder};

    const INDEX_LABELS: [&str; 3] = ["Nifty 50", "Nifty Bank", "Nifty IT"];

    fn clock(hour: u32, minute: u32, second: u32, millis: u32) -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 10, 30)
            .unwrap()
            .and_hms_milli_opt(hour, minute, second, millis)
            .unwrap()
    }
    fn name_for(id: u64, kind: u8) -> String {
        match (kind, id % 6) {
            (1, 0 | 3) => "DUP".into(),
            (2, 0) => String::new(),
            (2, 5) => "L".repeat(130),
            _ => format!("STOCK{id:02}"),
        }
    }
    fn fno_list(mask: u32, kind: u8) -> FnoUnderlyings {
        FnoUnderlyings {
            names: (1..=24u64)
                .filter(|id| mask & (1 << id) != 0)
                .map(|id| ((id, EXCHANGE_SEGMENT_NSE_EQ), name_for(id, kind)))
                .collect(),
        }
    }
    fn memberships(
        mask: u32,
        labels: u8,
        per_stock: &[u8],
        partial: bool,
        kind: u8,
    ) -> Memberships {
        let indices: Vec<String> = INDEX_LABELS
            .iter()
            .enumerate()
            .filter(|(i, _)| labels & (1 << i) != 0)
            .map(|(_, s)| (*s).to_string())
            .collect();
        let ids: Vec<u64> = (1..=24u64).filter(|id| mask & (1 << id) != 0).collect();
        let names = ids
            .iter()
            .map(|id| ((*id, EXCHANGE_SEGMENT_NSE_EQ), name_for(*id, kind)))
            .collect();
        let by_stock = ids
            .iter()
            .map(|id| {
                let bits = per_stock[(*id as usize) % per_stock.len()];
                let positions: Vec<usize> = (0..indices.len())
                    .filter(|i| bits & (1 << i) != 0)
                    .collect();
                ((*id, EXCHANGE_SEGMENT_NSE_EQ), positions)
            })
            .collect();
        Memberships {
            mtf: None,
            mtf_history: Vec::new(),
            names,
            indices,
            by_stock,
            partial,
        }
    }
    fn tick_row(
        id: u64,
        seg: u8,
        ltp: u8,
        close: u8,
        volume: u8,
        offset: i64,
        base: chrono::NaiveDateTime,
    ) -> TickRow {
        let ltp = match ltp {
            0 => 0.0,
            1 => -5.0,
            2 => f64::NAN,
            3 => f64::INFINITY,
            // Few distinct prices, so equal change % (tie-breaks) is common.
            n => 97.5 + f64::from(n % 4) * 2.5,
        };
        let close = match close {
            0 => None,
            1 => Some(0.0),
            2 => Some(f64::NAN),
            3 => Some(-1.0),
            _ => Some(100.0),
        };
        let volume = match volume {
            0 => None,
            1 => Some(0),
            2 => Some(u64::MAX),
            _ => Some(1_000 + id),
        };
        let base = base.with_nanosecond(0).unwrap();
        TickRow {
            security_id: id,
            segment_code: if seg == 0 { 0 } else { EXCHANGE_SEGMENT_NSE_EQ },
            ltp,
            close,
            session_open: None,
            session_high: None,
            session_low: None,
            volume,
            avg_price: Some(101.0),
            ts: base + chrono::Duration::seconds(offset),
        }
    }
    use chrono::Timelike as _;

    /// Both paths for one input; returns (new, old).
    #[allow(clippy::too_many_arguments)] // APPROVED: test oracle harness, one call site per input shape
    fn both(
        now: chrono::NaiveDateTime,
        open: bool,
        read_at: Option<chrono::NaiveDateTime>,
        fno: Option<&FnoUnderlyings>,
        membership: Option<&Memberships>,
        db: &[TickRow],
        failure: Option<QueryFailure>,
        filter: &Filter,
    ) -> (Reply, Reply, MoversUniverse) {
        let query = |ids: &[u64]| -> Result<Vec<TickRow>, QueryFailure> {
            match failure {
                Some(f) => Err(f),
                None => Ok(db
                    .iter()
                    .filter(|r| ids.binary_search(&r.security_id).is_ok())
                    .cloned()
                    .collect()),
            }
        };
        let old = oracle::reply(now, open, read_at, fno, membership, filter.clone(), &query);
        let plan = plan_read(now, open, read_at);
        let ids = union_ids(fno, membership);
        let fetched = match plan.window {
            None => Fetched::BeforeSession,
            Some(_) if ids.is_empty() => Fetched::NoQuery,
            Some(_) => match query(&ids) {
                Ok(rows) => Fetched::Rows(rows),
                Err(f) => Fetched::Failed(f),
            },
        };
        let universe = assemble_universe(&plan, fno, membership, fetched);
        (select(&universe, filter), old, universe)
    }

    fn filter_from(
        fno_only: bool,
        index: u8,
        search: u8,
        direction: u8,
        offset: u8,
        sort: Option<(u8, bool)>,
    ) -> Filter {
        Filter {
            fno_only,
            index: match index {
                0 => None,
                1 => Some("Zzz unknown".into()),
                n => Some(INDEX_LABELS[usize::from(n - 2)].into()),
            },
            search: ["", "STOCK1", "stock0", "DUP", "q"][usize::from(search)].into(),
            category: None,
            direction: [Direction::All, Direction::Gainers, Direction::Losers]
                [usize::from(direction)],
            offset: usize::from(offset) * 20,
            sort_by: sort.map(|(c, _)| {
                [
                    SortColumn::Name,
                    SortColumn::Ltp,
                    SortColumn::Change,
                    SortColumn::ChangePct,
                    SortColumn::ValueCr,
                    SortColumn::Volume,
                ][usize::from(c)]
            }),
            sort_order: sort.map(|(_, asc)| if asc { SortOrder::Asc } else { SortOrder::Desc }),
            as_of: None,
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]
        #[test]
        fn proptest_select_equals_the_per_filter_path(
            clock_kind in 0u8..12,
            open in any::<bool>(),
            read_kind in 0u8..8,
            fno_mask in proptest::option::weighted(0.9, any::<u32>()),
            mem_mask in proptest::option::weighted(0.9, any::<u32>()),
            labels in 0u8..8,
            per_stock in proptest::collection::vec(any::<u8>(), 1..6),
            partial in any::<bool>(),
            name_kind in 0u8..3,
            rows in proptest::collection::vec(
                (1u64..=26, 0u8..4, 0u8..16, 0u8..8, 0u8..4, -950i64..=10),
                0..60,
            ),
            failure_kind in 0u8..12,
            allow_duplicates in 0u8..8,
            fno_only in any::<bool>(),
            index in 0u8..10,
            search in 0u8..10,
            direction in 0u8..6,
            offset in 0u8..4,
            sort in proptest::option::weighted(0.4, (0u8..6, any::<bool>())),
        ) {
            let now = [
                clock(0, 20, 0, 0),
                clock(7, 29, 59, 0),
                clock(8, 0, 0, 0),
                clock(9, 10, 0, 0),
                clock(9, 20, 0, 400),
                clock(11, 15, 30, 700),
                clock(15, 35, 0, 0),
                clock(16, 0, 0, 0),
            ][usize::from(match clock_kind {
                0..=4 => clock_kind,
                5..=8 => 5,
                9 | 10 => 6,
                _ => 7,
            })];
            let read_at = [
                None,
                Some(clock(9, 10, 0, 0)),
                Some(clock(11, 0, 0, 0)),
                Some(clock(15, 29, 0, 0)),
                Some(clock(23, 59, 0, 0)),
            ][usize::from(read_kind.saturating_sub(3))];
            let fno = fno_mask.map(|m| fno_list(m, name_kind));
            let membership = mem_mask.map(|m| memberships(m, labels, &per_stock, partial, name_kind));
            let base = read_at.map_or(now, |r| r.min(now));
            // One row per (id, segment), as `LATEST ON` returns, except in one
            // case in eight, which keeps duplicates (the refusal path).
            let mut seen = std::collections::HashSet::new();
            let db: Vec<TickRow> = rows
                .iter()
                .filter(|(id, seg, ..)| allow_duplicates == 0 || seen.insert((*id, *seg == 0)))
                .map(|(id, seg, ltp, close, vol, off)| tick_row(*id, *seg, *ltp, *close, *vol, *off, base))
                .collect();
            let failure = match failure_kind {
                10 => Some(QueryFailure::Unreachable),
                11 => Some(QueryFailure::Refused),
                _ => None,
            };
            // Weighted toward the informative cases: no index and no search
            // six times in ten, so most cases select priced rows.
            let code = |kind: u8| kind.saturating_sub(5);
            let direction = direction.saturating_sub(3);
            let offset = u8::from(offset == 3);
            let filter = filter_from(fno_only, code(index), code(search), direction, offset, sort);
            prop_assume!(filter.valid());
            let (new, old, universe) = both(now, open, read_at, fno.as_ref(), membership.as_ref(), &db, failure, &filter);
            prop_assert_eq!(&new, &old);
            prop_assert!(universe.valid());
            let text = serde_json::to_string(&universe).unwrap();
            let back: MoversUniverse = serde_json::from_str(&text).unwrap();
            prop_assert_eq!(&select(&back, &filter), &new);
        }
    }

    #[test]
    fn test_select_equals_the_per_filter_path_on_named_edge_cases() {
        let now = clock(11, 15, 30, 700);
        let fno = fno_list(0b1111_0000, 0);
        let membership = memberships(0b1111_1110, 0b011, &[1, 2, 3], false, 0);
        let db: Vec<TickRow> = (1..=8)
            .map(|id| tick_row(id, 1, 6, 4, 3, -5, now))
            .chain([tick_row(3, 1, 7, 4, 3, -5, now)]) // duplicate identity
            .collect();
        let cases: Vec<(bool, Option<&FnoUnderlyings>, Option<&Memberships>, Filter)> = vec![
            // fno_only with no F&O list
            (true, None, Some(&membership), Filter::default()),
            // index filter naming an index absent today
            (
                true,
                Some(&fno),
                Some(&membership),
                filter_from(false, 4, 0, 0, 0, None),
            ),
            // empty membership list
            (true, Some(&fno), None, filter_from(false, 0, 0, 0, 0, None)),
            // offset past the end
            (
                true,
                Some(&fno),
                Some(&membership),
                filter_from(true, 0, 0, 0, 1, Some((1, true))),
            ),
            // duplicate security id among all equities
            (
                true,
                Some(&fno),
                Some(&membership),
                filter_from(false, 0, 0, 0, 0, None),
            ),
            // market closed (reads the ended session)
            (
                false,
                Some(&fno),
                Some(&membership),
                filter_from(true, 2, 0, 2, 0, None),
            ),
        ];
        for (open, fno, membership, filter) in cases {
            let (new, old, _) = both(now, open, None, fno, membership, &db, None, &filter);
            assert_eq!(new, old, "{filter:?}");
        }
        // Equal change % everywhere: the name breaks the tie, in both paths.
        let tied: Vec<TickRow> = (1..=8)
            .map(|id| tick_row(id, 1, 6, 4, 3, -5, now))
            .collect();
        let all = filter_from(false, 0, 0, 0, 0, None);
        let (new, old, _) = both(
            now,
            true,
            None,
            Some(&fno),
            Some(&membership),
            &tied,
            None,
            &all,
        );
        assert_eq!(new, old);
        let Outcome::Snapshot { snapshot } = &new.outcome else {
            panic!("expected a snapshot, got {new:?}");
        };
        let names: Vec<&str> = snapshot
            .rows
            .iter()
            .map(|r| r.price.name.as_str())
            .collect();
        assert_eq!(names.first(), Some(&"STOCK01"), "{names:?}");
        // Before 09:15 on a closed read: no query, closed for every filter.
        let early = clock(9, 10, 0, 0);
        let (new, old, universe) = both(
            early,
            false,
            None,
            Some(&fno),
            Some(&membership),
            &db,
            None,
            &Filter::default(),
        );
        assert_eq!(new, old);
        assert_eq!(universe.prices, UniversePrices::BeforeSession);
    }

    #[test]
    fn test_mapping_artifact_refuses_a_repeated_or_missing_field() {
        let whole = r#"{"trading_date_ist":"2026-12-24","resolved":1,"unresolved":0,"mappings":[],
            "mtf_last_refresh_epoch_secs":5,"mtf_latest_source_modified_at_epoch_secs":4,
            "mtf_observed_at_epoch_secs":5,"mtf_source_modified_at_epoch_secs":4,
            "mtf_history":[],"mtf_leverage_by_security_id":{"1":4.0},"note":"x"}"#;
        let read = |text: &str| serde_json::from_str::<MappingArtifact>(text);
        let good = read(whole).expect("whole");
        assert_eq!(good.trading_date_ist, "2026-12-24");
        assert!(!good.mtf.ambiguous);
        for (field, again) in [
            ("trading_date_ist", r#""2026-12-24""#),
            ("resolved", "1"),
            ("unresolved", "0"),
            ("mappings", "[]"),
        ] {
            let twice = whole.replacen('{', &format!("{{\"{field}\":{again},"), 1);
            let err = read(&twice).err().expect("twice").to_string();
            assert!(err.contains("duplicate field"), "{field}: {err}");
            let without = whole.replacen(&format!("\"{field}\""), "\"other\"", 1);
            let err = read(&without).err().expect("missing").to_string();
            assert!(err.contains("missing field"), "{field}: {err}");
        }
        let err = read("[]").err().expect("not a map").to_string();
        assert!(err.contains("dated stock mapping"), "{err}");
    }

    #[tokio::test]
    async fn test_wave49_stock_movers_mtf_bounds_refused_eviction_oversize_and_bad_as_of() {
        // 1. L220: parse_mtf_terms rejects empty entries map.
        let date = "2026-12-24";
        let day_epoch = 1_798_103_700i64; // 2026-12-24 09:15 IST -> same IST date
        assert!(
            parse_mtf_terms(
                date,
                Some(day_epoch),
                Some(day_epoch),
                Some(&serde_json::json!({}))
            )
            .is_none()
        );

        // 2. L261: mtf_versions rejects mtf_history exceeding MAX_MTF_HISTORY_INTERVALS.
        let oversized_history = MappingMtfFields {
            mtf_history: Some(serde_json::Value::Array(vec![
                serde_json::json!({});
                MAX_MTF_HISTORY_INTERVALS + 1
            ])),
            ..Default::default()
        };
        assert!(oversized_history.mtf_versions(date).is_none());

        // 3. L410: parse_memberships rejects > MAX_INDEX_NAMES distinct index labels.
        let count = MAX_INDEX_NAMES + 1;
        let mappings: Vec<serde_json::Value> = (0..count)
            .map(|i| {
                serde_json::json!({
                    "index_name": format!("IDX-{i}"),
                    "symbol": "STOCK1",
                    "security_id": 1001,
                    "exchange_segment": EXCHANGE_SEGMENT_NSE_EQ,
                })
            })
            .collect();
        let artifact_bytes = serde_json::to_vec(&serde_json::json!({
            "trading_date_ist": date,
            "resolved": count,
            "unresolved": 0,
            "mappings": mappings,
        }))
        .expect("serialize artifact");
        assert_eq!(
            parse_memberships(&artifact_bytes, date).unwrap_err(),
            "too many stocks or indices"
        );

        // 4. L458-466: warn_refused_once warns once per version and evicts oldest
        //    entries once REFUSED_FILES_KEPT is reached.
        let now_sys = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mk_refused = |i: usize| {
            (
                std::path::PathBuf::from(format!(
                    "/tmp/wave49-refused-{}-{i}.json",
                    std::process::id()
                )),
                64u64 + i as u64,
                now_sys,
            )
        };
        assert!(warn_refused_once(mk_refused(0), "bad-0"));
        assert!(!warn_refused_once(mk_refused(0), "bad-0"));
        for i in 1..=(REFUSED_FILES_KEPT + 1) {
            assert!(warn_refused_once(mk_refused(i), "bad-evict"));
        }
        // Entry 0 was evicted after REFUSED_FILES_KEPT newer files pushed through.
        assert!(warn_refused_once(mk_refused(0), "bad-0-reappear"));

        // 5. L477-478: load_memberships refuses an oversized file (> MAX_DAILY_MAPPING_BYTES).
        let dir = std::env::temp_dir().join(format!("tv-w49-oversize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let file_path = dir.join(format!("{INDEX_MAPPING_PREFIX}{date}.json"));
        let f = std::fs::File::create(&file_path).expect("create oversized file");
        f.set_len((MAX_DAILY_MAPPING_BYTES + 1) as u64)
            .expect("set sparse length");
        drop(f);
        assert!(load_memberships(&dir, date).is_none());
        let _ = std::fs::remove_dir_all(&dir);

        // 6. L983-984: get_stock_movers returns 400 Bad Request when as_of has valid
        //    wire shape (`YYYY-MM-DDTHH:MM`) but is not a real calendar date (Feb 30).
        let state = fno_stocks::tests::mock_state(1);
        let resp = get_stock_movers(
            State(state),
            Query(Filter {
                as_of: Some("2026-02-30T10:00".to_owned()),
                ..Filter::default()
            }),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
    }
}
