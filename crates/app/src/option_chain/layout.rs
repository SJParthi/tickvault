//! Which contracts the chain holds today, and in what order.
//!
//! Every strike today's contract file lists for each underlying and expiry we
//! listen to, lowest strike first, the call before the put. The strikes are
//! the exchange's own list, never a computed gap, so shares with uneven gaps
//! work like an index. Nothing is fixed per name.
//!
//! Built off the price path when the day's file or the set of subscribed
//! contracts changes, a few times a day: O(contracts in the file), about
//! 120,000 today, plus a sort of each group.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;
use chrono::NaiveDate;
use tickvault_common::constants::{
    CSV_EXCHANGE_MCX, CSV_INSTRUMENT_FUTCOM, CSV_INSTRUMENT_OPTFUT, EXCHANGE_SEGMENT_BSE_FNO,
    EXCHANGE_SEGMENT_MCX_COMM, is_mcx_major_future_underlying, is_mcx_major_option_underlying,
};
use tickvault_common::contract_clock::DerivativeKind;
use tickvault_common::expiry_days::date_of_ymd;
use tickvault_common::moneyness::OptionLeg;
use tickvault_common::types::OptionType;
use tickvault_trading::brutex_host::contract_sheet::{ContractFacts, ContractKind, ContractLookup};
use tickvault_trading::brutex_host::strike_rule::{ListedLeg, StrikeLadder};

use super::ContractKey;
use super::tap::holds_options;
use crate::contract_facts::ContractFactsDay;
use crate::contract_underlying_map::contract_label;
use crate::dhan_contract_universe::{
    ContractRow, mcx_front_month_futcom_ids, mcx_live_futcom_expiries, mcx_paired_futcom_id,
};
use crate::expiry_scope_check::ymd_of;

/// Backoff between disk `stat()` checks when today's contract artifact is
/// absent, eliminating the 100 ms stat storm before morning download lands
/// (Wave 48 H2).
pub const MCX_ABSENT_BACKOFF_SECS: u64 = 15;

/// File identity for [`McxContractsCache`] invalidation: `(byte_len, modified_unix_nanos)`.
pub type ArtifactStamp = (u64, i128);

/// One listed contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutRow {
    pub key: ContractKey,
    /// The name its candles carry.
    pub contract: Arc<str>,
    pub leg: OptionLeg,
    pub strike_paise: i64,
    /// Its strike's place on the group's list, 0 at the lowest.
    pub rung: Option<u32>,
    pub lot: Option<u32>,
    pub lot_in_doubt: bool,
    pub watched: bool,
}

/// One underlying and expiry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutGroup {
    pub underlying: Arc<str>,
    pub underlying_key: Option<ContractKey>,
    pub option_segment: u8,
    pub kind: DerivativeKind,
    pub expiry_ymd: u32,
    /// `None` with fewer than two strikes: "at the money" cannot be judged.
    pub ladder: Option<StrikeLadder>,
    pub strikes: u32,
    pub watched: u32,
    pub rows: Range<usize>,
}

/// The chain's shape for one day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub day: NaiveDate,
    pub groups: Vec<LayoutGroup>,
    pub rows: Vec<LayoutRow>,
    /// Subscribed option ids the file does not name, or names twice.
    pub unplaced: u32,
}

/// One listed MCX `OPTFUT` contract from the day's contract artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McxOptionFact {
    pub security_id: u64,
    pub underlying: Arc<str>,
    pub leg: OptionLeg,
    pub expiry_ymd: u32,
    pub strike_paise: i64,
    pub lot_size: u32,
}

/// Single-probe hot-path classification for an `EXCHANGE_SEGMENT_MCX_COMM`
/// packet (Wave 48 H2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum McxPacketKind {
    Future,
    Option { owner_key: Option<ContractKey> },
    UnknownOrAmbiguous,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum McxEntry {
    Option {
        fact: McxOptionFact,
        owner_key: Option<ContractKey>,
    },
    Future,
    Ambiguous,
}

/// MCX commodity derivative lookup for one IST day, built from today's
/// `ContractRow` artifact (`dhan_contract_universe::read_contract_artifact`).
///
/// Collapsed into a single `ahash` table (`HashMap<u64, McxEntry, ahash::RandomState>`)
/// with each MCX `OPTFUT` option's expiry-paired `FUTCOM` owner key
/// (`fut_expiry_ymd >= opt_expiry_ymd`, falling back to earliest live `FUTCOM`
/// only when none matches) pre-resolved once at load time so hot-path packet
/// routing requires ONE `ahash` probe (Wave 48 H2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McxContractsDay {
    pub day: Option<NaiveDate>,
    // APPROVED: single-segment context — strictly EXCHANGE_SEGMENT_MCX_COMM (5) only.
    entries: HashMap<u64, McxEntry, ahash::RandomState>,
    front_month_owners: HashMap<Arc<str>, ContractKey, ahash::RandomState>,
}

impl McxContractsDay {
    /// Builds today's MCX contract lookup from raw daily artifact rows. Cold,
    /// O(rows).
    #[must_use]
    pub fn from_rows(rows: &[ContractRow], today: NaiveDate) -> Self {
        let today_ymd = ymd_of(today);
        let futcom_expiries = mcx_live_futcom_expiries(rows, today_ymd);
        let front_month_owners: HashMap<Arc<str>, ContractKey, ahash::RandomState> =
            mcx_front_month_futcom_ids(rows, today_ymd)
                .into_iter()
                .map(|(underlying, fut_id)| {
                    (
                        Arc::from(underlying.as_str()),
                        (fut_id, EXCHANGE_SEGMENT_MCX_COMM),
                    )
                })
                .collect();

        let mut names: HashMap<&str, Arc<str>, ahash::RandomState> =
            HashMap::with_hasher(ahash::RandomState::new());
        // APPROVED: single-segment context — strictly EXCHANGE_SEGMENT_MCX_COMM (5) only.
        let mut options: HashMap<u64, McxOptionFact, ahash::RandomState> =
            HashMap::with_hasher(ahash::RandomState::new());
        // APPROVED: single-segment context — strictly EXCHANGE_SEGMENT_MCX_COMM (5) only.
        let mut futures_seen: HashMap<u64, bool, ahash::RandomState> =
            HashMap::with_hasher(ahash::RandomState::new());
        // APPROVED: single-segment context — strictly EXCHANGE_SEGMENT_MCX_COMM (5) only.
        let mut live_unauthorized: HashSet<u64, ahash::RandomState> =
            HashSet::with_hasher(ahash::RandomState::new());
        // APPROVED: single-segment context — strictly EXCHANGE_SEGMENT_MCX_COMM (5) only.
        let mut ambiguous: HashSet<u64, ahash::RandomState> =
            HashSet::with_hasher(ahash::RandomState::new());

        for row in rows {
            if row.i == 0 || row.x != CSV_EXCHANGE_MCX {
                continue;
            }
            if date_of_ymd(row.e).is_none() {
                continue;
            }
            let id = row.i;
            let trimmed = row.u.trim();
            let is_live = row.e >= today_ymd;
            match row.c.as_str() {
                CSV_INSTRUMENT_OPTFUT => {
                    if !is_mcx_major_option_underlying(trimmed)
                        || row.u.chars().any(char::is_control)
                        || row.s <= 0
                    {
                        if is_live {
                            live_unauthorized.insert(id);
                        }
                        continue;
                    }
                    let leg = match row.l.as_str() {
                        "CE" => OptionLeg::Ce,
                        "PE" => OptionLeg::Pe,
                        _ => continue,
                    };
                    let underlying =
                        Arc::clone(names.entry(trimmed).or_insert_with(|| Arc::from(trimmed)));
                    let fact = McxOptionFact {
                        security_id: id,
                        underlying,
                        leg,
                        expiry_ymd: row.e,
                        strike_paise: row.s,
                        lot_size: row.z,
                    };
                    match options.entry(id) {
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert(fact);
                        }
                        std::collections::hash_map::Entry::Occupied(mut slot) => {
                            let held = slot.get();
                            match (held.expiry_ymd >= today_ymd, fact.expiry_ymd >= today_ymd) {
                                (true, true) => {
                                    if *held != fact {
                                        ambiguous.insert(id);
                                    }
                                }
                                (true, false) => {}
                                (false, true) => {
                                    slot.insert(fact);
                                    ambiguous.remove(&id);
                                }
                                (false, false) => {
                                    if fact.expiry_ymd > held.expiry_ymd {
                                        slot.insert(fact);
                                    }
                                }
                            }
                        }
                    }
                }
                CSV_INSTRUMENT_FUTCOM => {
                    if is_mcx_major_future_underlying(trimmed)
                        && !row.u.chars().any(char::is_control)
                    {
                        futures_seen
                            .entry(id)
                            .and_modify(|live| *live |= is_live)
                            .or_insert(is_live);
                    } else if is_live {
                        live_unauthorized.insert(id);
                    }
                }
                _ => {}
            }
        }

        // APPROVED: single-segment context — strictly EXCHANGE_SEGMENT_MCX_COMM (5) only.
        let mut futures: HashSet<u64, ahash::RandomState> =
            HashSet::with_capacity_and_hasher(futures_seen.len(), ahash::RandomState::new());
        for (fut_id, fut_live) in futures_seen {
            if let Some(opt) = options.get(&fut_id) {
                let opt_live = opt.expiry_ymd >= today_ymd;
                match (opt_live, fut_live) {
                    (true, true) | (false, false) => {
                        ambiguous.insert(fut_id);
                    }
                    (true, false) => {}
                    (false, true) => {
                        options.remove(&fut_id);
                        futures.insert(fut_id);
                    }
                }
            } else {
                futures.insert(fut_id);
            }
        }

        for id in live_unauthorized {
            if options.get(&id).is_some_and(|o| o.expiry_ymd >= today_ymd) || futures.contains(&id)
            {
                ambiguous.insert(id);
            }
        }

        let cap = options
            .len()
            .saturating_add(futures.len())
            .saturating_add(ambiguous.len());
        // APPROVED: single-segment context — strictly EXCHANGE_SEGMENT_MCX_COMM (5) only.
        let mut entries: HashMap<u64, McxEntry, ahash::RandomState> =
            HashMap::with_capacity_and_hasher(cap, ahash::RandomState::new());
        for (id, fact) in options {
            if ambiguous.contains(&id) {
                entries.insert(id, McxEntry::Ambiguous);
            } else {
                let owner_key = futcom_expiries
                    .get(fact.underlying.as_ref())
                    .and_then(|expiries| mcx_paired_futcom_id(expiries, Some(fact.expiry_ymd)))
                    .map(|fut_id| (fut_id, EXCHANGE_SEGMENT_MCX_COMM));
                entries.insert(id, McxEntry::Option { fact, owner_key });
            }
        }
        for id in futures {
            if ambiguous.contains(&id) {
                entries.insert(id, McxEntry::Ambiguous);
            } else {
                entries.entry(id).or_insert(McxEntry::Future);
            }
        }
        for id in ambiguous {
            entries.insert(id, McxEntry::Ambiguous);
        }

        Self {
            day: Some(today),
            entries,
            front_month_owners,
        }
    }

    /// Single-probe hot-path classification for an `EXCHANGE_SEGMENT_MCX_COMM`
    /// packet. One `ahash` probe, O(1).
    #[must_use]
    pub(super) fn classify_packet(&self, security_id: u64) -> McxPacketKind {
        match self.entries.get(&security_id) {
            Some(McxEntry::Future) => McxPacketKind::Future,
            Some(McxEntry::Option { owner_key, .. }) => McxPacketKind::Option {
                owner_key: *owner_key,
            },
            Some(McxEntry::Ambiguous) | None => McxPacketKind::UnknownOrAmbiguous,
        }
    }

    /// Unambiguous authorized MCX `OPTFUT` contract for `security_id`.
    /// Single `ahash` probe, O(1).
    #[must_use]
    pub fn option_of(&self, security_id: u64) -> Option<&McxOptionFact> {
        match self.entries.get(&security_id) {
            Some(McxEntry::Option { fact, .. }) => Some(fact),
            _ => None,
        }
    }

    /// Whether `security_id` on `MCX_COMM` is a known authorized `FUTCOM`
    /// future (and not ambiguous). Single `ahash` probe, O(1).
    #[must_use]
    pub fn is_known_future(&self, security_id: u64) -> bool {
        matches!(self.entries.get(&security_id), Some(McxEntry::Future))
    }

    /// Paired front-month `FUTCOM` composite key `(futcom_id, EXCHANGE_SEGMENT_MCX_COMM)`
    /// for an authorized MCX underlying. O(1).
    #[must_use]
    // WIRING-EXEMPT: queried by unit/integration tests and kept for underlying-level parity alongside owner_of_option.
    // TEST-EXEMPT: covered by test_from_rows_maps_mcx_front_month_futcom_and_rejects_unauthorized_and_ambiguous.
    pub fn front_month_owner(&self, underlying: &str) -> Option<ContractKey> {
        self.front_month_owners.get(underlying).copied()
    }

    /// Pre-resolved expiry-paired `FUTCOM` owner key (`fut_expiry >= opt_expiry`)
    /// for an MCX `OPTFUT` security id. Single `ahash` probe, O(1).
    #[must_use]
    pub fn owner_of_option(&self, security_id: u64) -> Option<ContractKey> {
        match self.entries.get(&security_id) {
            Some(McxEntry::Option { owner_key, .. }) => *owner_key,
            _ => None,
        }
    }

    /// Canonical candle label (`UNDERLYING-DDMonYYYY-STRIKE-CE/PE`) for an
    /// authorized MCX `OPTFUT` security id. O(1).
    #[must_use]
    pub(super) fn contract_name(&self, security_id: u64) -> Option<String> {
        let opt = self.option_of(security_id)?;
        Some(contract_label(
            &opt.underlying,
            opt.expiry_ymd,
            opt.strike_paise,
            opt.leg.as_str(),
        ))
    }

    fn known_options(&self) -> impl Iterator<Item = &McxOptionFact> {
        self.entries.values().filter_map(|entry| match entry {
            McxEntry::Option { fact, .. } => Some(fact),
            McxEntry::Future | McxEntry::Ambiguous => None,
        })
    }
}

#[derive(Debug)]
enum McxCacheSlot {
    Loaded {
        day: NaiveDate,
        stamp: ArtifactStamp,
        table: Arc<McxContractsDay>,
    },
    Absent {
        day: NaiveDate,
        retry_after: Instant,
    },
}

/// Process-wide lock-free cache for `Arc<McxContractsDay>` keyed by
/// `(NaiveDate, ArtifactStamp)` with absent-artifact backoff (Wave 48 H2).
#[derive(Debug, Default)]
pub struct McxContractsCache {
    slot: ArcSwapOption<McxCacheSlot>,
}

impl McxContractsCache {
    /// Returns a cached `Arc<McxContractsDay>` for `day` when `stat_fn` returns
    /// the same `ArtifactStamp`, backs off for [`MCX_ABSENT_BACKOFF_SECS`] when
    /// the artifact is absent (avoiding the 100 ms disk-stat storm), and
    /// rebuilds via `read_fn` only when the day or artifact stamp changes.
    /// If a valid same-day `Loaded` entry already exists and `read_fn`
    /// transiently fails (e.g. mid-write), preserves and returns the last-good
    /// table instead of overwriting it with an `Absent` backoff slot.
    #[must_use]
    pub fn get_or_load_with(
        &self,
        day: NaiveDate,
        now: Instant,
        stat_fn: impl FnOnce() -> Option<ArtifactStamp>,
        read_fn: impl FnOnce() -> Option<Arc<Vec<ContractRow>>>,
    ) -> Option<Arc<McxContractsDay>> {
        let guard = self.slot.load();
        if let Some(McxCacheSlot::Absent {
            day: cached_day,
            retry_after,
        }) = guard.as_deref()
            && *cached_day == day
            && now < *retry_after
        {
            return None;
        }
        let Some(stamp) = stat_fn() else {
            let retry_after = now + Duration::from_secs(MCX_ABSENT_BACKOFF_SECS);
            self.slot
                .store(Some(Arc::new(McxCacheSlot::Absent { day, retry_after })));
            return None;
        };
        if let Some(McxCacheSlot::Loaded {
            day: cached_day,
            stamp: cached_stamp,
            table,
        }) = guard.as_deref()
            && *cached_day == day
            && *cached_stamp == stamp
        {
            return Some(Arc::clone(table));
        }
        let Some(rows) = read_fn() else {
            if let Some(McxCacheSlot::Loaded {
                day: cached_day,
                table,
                ..
            }) = guard.as_deref()
                && *cached_day == day
            {
                return Some(Arc::clone(table));
            }
            let retry_after = now + Duration::from_secs(MCX_ABSENT_BACKOFF_SECS);
            self.slot
                .store(Some(Arc::new(McxCacheSlot::Absent { day, retry_after })));
            return None;
        };
        let table = Arc::new(McxContractsDay::from_rows(&rows, day));
        self.slot.store(Some(Arc::new(McxCacheSlot::Loaded {
            day,
            stamp,
            table: Arc::clone(&table),
        })));
        Some(table)
    }
}

static GLOBAL_MCX_CACHE: LazyLock<McxContractsCache> = LazyLock::new(McxContractsCache::default);

fn file_stamp(path: &std::path::Path) -> Option<ArtifactStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let nanos = i128::try_from(modified).ok()?;
    Some((meta.len(), nanos))
}

/// Returns the cached [`McxContractsDay`] for `day` from the process-wide
/// `ArcSwapOption` cache, keyed by `(day, artifact_stamp)` with
/// [`MCX_ABSENT_BACKOFF_SECS`]-second backoff when absent (Wave 48 H2).
#[must_use]
// TEST-EXEMPT: thin I/O wrapper over McxContractsCache::get_or_load_with (tested directly in wave48_mcx_hotpath_and_greeks_tests).
pub fn cached_mcx_contracts_on(day: NaiveDate) -> Option<Arc<McxContractsDay>> {
    let date_str = day.to_string();
    let path = crate::dhan_contract_universe::contract_artifact_path(&date_str);
    GLOBAL_MCX_CACHE.get_or_load_with(
        day,
        Instant::now(),
        || file_stamp(&path),
        || crate::dhan_contract_universe::read_contract_artifact(&date_str).ok(),
    )
}

const fn is_derivative_watch_segment(segment: u8) -> bool {
    holds_options(segment)
}

/// Whether a known [`ContractFacts`] entry is admitted into the option chain.
///
/// - `NSE_FNO` and `MCX_COMM`: any option contract (`f.option.is_some()`).
/// - `BSE_FNO`: strictly SENSEX index options (`ContractKind::IndexOption` with
///   `f.underlying.trim() == "SENSEX"`), explicitly refusing `BANKEX`,
///   `SENSEX50`, all BSE `StockOption`s, and BSE futures even if ever present
///   in `watched`.
/// - All other segments: refused.
pub(super) fn is_admitted_option_fact(f: &ContractFacts) -> bool {
    if f.option.is_none() || !holds_options(f.key.exchange_segment) {
        return false;
    }
    if f.key.exchange_segment == EXCHANGE_SEGMENT_BSE_FNO {
        return f.kind == ContractKind::IndexOption && f.underlying.trim() == "SENSEX";
    }
    true
}

const fn kind_of(kind: ContractKind) -> DerivativeKind {
    match kind {
        ContractKind::IndexOption | ContractKind::IndexFuture => DerivativeKind::Index,
        ContractKind::StockOption
        | ContractKind::StockFuture
        | ContractKind::CommodityOption
        | ContractKind::CommodityFuture => DerivativeKind::Stock,
    }
}

/// `(a share?, underlying, expiry, segment)`: which group a contract is in.
type GroupId<'a> = (bool, &'a str, u32, u8);

fn group_id(f: &ContractFacts) -> GroupId<'_> {
    (
        kind_of(f.kind) == DerivativeKind::Stock,
        &f.underlying,
        ymd_of(f.expiry),
        f.key.exchange_segment,
    )
}

fn leg_of(f: &ContractFacts) -> Option<OptionLeg> {
    f.option.map(|o| match o {
        OptionType::Call => OptionLeg::Ce,
        OptionType::Put => OptionLeg::Pe,
    })
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Builds the day's shape from its contract file, what we listen to, and who
/// owns each contract. Pure. See the module docs for the cost.
#[must_use]
pub fn build_layout(
    facts: &ContractFactsDay,
    watched: &[ContractKey],
    owner: impl Fn(ContractKey) -> Option<ContractKey>,
) -> Layout {
    let watched: HashSet<ContractKey> = watched
        .iter()
        .copied()
        .filter(|key| is_derivative_watch_segment(key.1))
        .collect();
    let mut owners: HashMap<GroupId<'_>, Option<ContractKey>> = HashMap::new();
    let mut unplaced = 0;
    for key in &watched {
        match facts.lookup(key.0, key.1) {
            ContractLookup::Known(f) if is_admitted_option_fact(f) => {
                let held = owners.entry(group_id(f)).or_default();
                if held.is_none() {
                    let candidate = owner(*key);
                    *held = if key.1 == EXCHANGE_SEGMENT_MCX_COMM {
                        candidate.filter(|o| o.1 == EXCHANGE_SEGMENT_MCX_COMM)
                    } else {
                        candidate
                    };
                }
            }
            // Known futures (NSE/BSE/MCX) and refused BSE options (BANKEX,
            // SENSEX50, BSE StockOption) belong outside the option chain and
            // are never "unplaced".
            ContractLookup::Known(_) => {}
            _ => unplaced += 1,
        }
    }
    let mut listed: HashMap<GroupId<'_>, Vec<(&ContractFacts, OptionLeg)>> =
        HashMap::with_capacity(owners.len());
    for f in facts.known_contracts() {
        if is_admitted_option_fact(f)
            && let Some(leg) = leg_of(f)
            && owners.contains_key(&group_id(f))
        {
            listed.entry(group_id(f)).or_default().push((f, leg));
        }
    }
    let mut ids: Vec<GroupId<'_>> = listed.keys().copied().collect();
    // Indices first, then by name and expiry.
    ids.sort_unstable();
    let mut layout = Layout {
        day: facts.day,
        groups: Vec::with_capacity(ids.len()),
        rows: Vec::with_capacity(listed.values().map(Vec::len).sum()),
        unplaced,
    };
    for id in ids {
        let Some(mut legs) = listed.remove(&id) else {
            continue;
        };
        legs.sort_unstable_by_key(|(f, leg)| {
            (f.strike_paise, *leg == OptionLeg::Pe, f.key.security_id)
        });
        let (is_stock, underlying, expiry_ymd, option_segment) = id;
        let ladder = StrikeLadder::new(
            underlying,
            option_segment,
            expiry_ymd,
            legs.iter().map(|(f, leg)| ListedLeg {
                strike_paise: f.strike_paise,
                leg: *leg,
                security_id: Some(f.key.security_id),
            }),
        );
        let rungs: HashMap<i64, u32> = ladder
            .iter()
            .flat_map(StrikeLadder::strikes)
            .zip(0u32..)
            .collect();
        let from = layout.rows.len();
        layout.rows.extend(legs.iter().map(|(f, leg)| {
            let key = (f.key.security_id, f.key.exchange_segment);
            LayoutRow {
                key,
                contract: Arc::from(contract_label(
                    underlying,
                    expiry_ymd,
                    f.strike_paise,
                    leg.as_str(),
                )),
                leg: *leg,
                strike_paise: f.strike_paise,
                rung: rungs.get(&f.strike_paise).copied(),
                lot: (f.lot_size > 0).then_some(f.lot_size),
                lot_in_doubt: f.lot_suspect,
                watched: watched.contains(&key),
            }
        }));
        let rows = layout.rows.get(from..).unwrap_or(&[]);
        let strikes: HashSet<i64> = rows.iter().map(|r| r.strike_paise).collect();
        layout.groups.push(LayoutGroup {
            underlying: Arc::from(underlying),
            underlying_key: owners.get(&id).copied().flatten(),
            option_segment,
            kind: if is_stock {
                DerivativeKind::Stock
            } else {
                DerivativeKind::Index
            },
            expiry_ymd,
            strikes: count(strikes.len()),
            watched: count(rows.iter().filter(|r| r.watched).count()),
            ladder,
            rows: from..layout.rows.len(),
        });
    }
    layout
}

/// Builds the day's option-chain shape across NSE F&O (`facts`) and MCX
/// commodities (`mcx`), keeping strict composite `(security_id, segment)`
/// isolation and resolving MCX `OPTFUT` owners to their front-month `FUTCOM`
/// key `(futcom_id, EXCHANGE_SEGMENT_MCX_COMM)`. Pure, cold.
#[must_use]
pub fn build_layout_with_mcx(
    facts: &ContractFactsDay,
    mcx: Option<&McxContractsDay>,
    watched: &[ContractKey],
    owner: impl Fn(ContractKey) -> Option<ContractKey>,
) -> Layout {
    let Some(mcx_day) = mcx else {
        return build_layout(facts, watched, owner);
    };
    let mut non_mcx: Vec<ContractKey> = Vec::with_capacity(watched.len());
    let mut mcx_watched: HashSet<ContractKey> = HashSet::new();
    for &key in watched {
        if key.1 == EXCHANGE_SEGMENT_MCX_COMM {
            mcx_watched.insert(key);
        } else {
            non_mcx.push(key);
        }
    }
    let mut layout = build_layout(facts, &non_mcx, &owner);
    if mcx_watched.is_empty() {
        return layout;
    }

    type McxGroupId<'a> = (&'a str, u32);
    let mut mcx_owners: HashMap<McxGroupId<'_>, Option<ContractKey>> = HashMap::new();
    for &key in &mcx_watched {
        if let Some(opt) = mcx_day.option_of(key.0) {
            let held = mcx_owners
                .entry((opt.underlying.as_ref(), opt.expiry_ymd))
                .or_default();
            if held.is_none() {
                *held = owner(key)
                    .filter(|o| o.1 == EXCHANGE_SEGMENT_MCX_COMM)
                    .or_else(|| mcx_day.owner_of_option(key.0));
            }
        } else if mcx_day.is_known_future(key.0) {
            // Known MCX FUTCOM shares segment 5 with OPTFUT and is never unplaced.
        } else {
            layout.unplaced = layout.unplaced.saturating_add(1);
        }
    }

    let mut listed: HashMap<McxGroupId<'_>, Vec<&McxOptionFact>> =
        HashMap::with_capacity(mcx_owners.len());
    for opt in mcx_day.known_options() {
        let gid = (opt.underlying.as_ref(), opt.expiry_ymd);
        if mcx_owners.contains_key(&gid) {
            listed.entry(gid).or_default().push(opt);
        }
    }
    let mut ids: Vec<McxGroupId<'_>> = listed.keys().copied().collect();
    ids.sort_unstable();

    for id in ids {
        let Some(mut legs) = listed.remove(&id) else {
            continue;
        };
        legs.sort_unstable_by_key(|opt| {
            (opt.strike_paise, opt.leg == OptionLeg::Pe, opt.security_id)
        });
        let (underlying, expiry_ymd) = id;
        let ladder = StrikeLadder::new(
            underlying,
            EXCHANGE_SEGMENT_MCX_COMM,
            expiry_ymd,
            legs.iter().map(|opt| ListedLeg {
                strike_paise: opt.strike_paise,
                leg: opt.leg,
                security_id: Some(opt.security_id),
            }),
        );
        let rungs: HashMap<i64, u32> = ladder
            .iter()
            .flat_map(StrikeLadder::strikes)
            .zip(0u32..)
            .collect();
        let from = layout.rows.len();
        layout.rows.extend(legs.iter().map(|opt| {
            let key = (opt.security_id, EXCHANGE_SEGMENT_MCX_COMM);
            LayoutRow {
                key,
                contract: Arc::from(contract_label(
                    underlying,
                    expiry_ymd,
                    opt.strike_paise,
                    opt.leg.as_str(),
                )),
                leg: opt.leg,
                strike_paise: opt.strike_paise,
                rung: rungs.get(&opt.strike_paise).copied(),
                lot: (opt.lot_size > 0).then_some(opt.lot_size),
                lot_in_doubt: false,
                watched: mcx_watched.contains(&key),
            }
        }));
        let rows = layout.rows.get(from..).unwrap_or(&[]);
        let strikes: HashSet<i64> = rows.iter().map(|r| r.strike_paise).collect();
        layout.groups.push(LayoutGroup {
            underlying: Arc::from(underlying),
            underlying_key: mcx_owners.get(&id).copied().flatten(),
            option_segment: EXCHANGE_SEGMENT_MCX_COMM,
            kind: DerivativeKind::Stock,
            expiry_ymd,
            strikes: count(strikes.len()),
            watched: count(rows.iter().filter(|r| r.watched).count()),
            ladder,
            rows: from..layout.rows.len(),
        });
    }
    layout
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{NIFTY_IDS, chain, facts, today, watched};
    use super::*;

    const EXPIRY: u32 = 20_261_229;

    fn owner(key: ContractKey) -> Option<ContractKey> {
        Some(if key.0 < 1_000 { (13, 0) } else { (2_885, 1) })
    }

    #[test]
    fn test_build_layout_takes_every_listed_strike_of_a_watched_group() {
        let mut rows = chain(
            "OPTSTK",
            "RELIANCE",
            EXPIRY,
            &[130_000, 128_000, 131_000],
            1_001,
        );
        rows.extend(chain(
            "OPTIDX",
            "NIFTY",
            EXPIRY,
            &[2_400_000, 2_405_000],
            NIFTY_IDS,
        ));
        // Another expiry and another share: nobody listens to them.
        rows.extend(chain("OPTIDX", "NIFTY", 20_270_105, &[2_400_000], 500));
        rows.extend(chain("OPTSTK", "TCS", EXPIRY, &[400_000], 2_001));
        // One contract of each group is enough to bring in the whole group.
        let l = build_layout(&facts(&rows), &watched(&[NIFTY_IDS, 1_001, 99_999]), owner);
        assert_eq!(l.day, today());
        assert_eq!(l.unplaced, 1, "an id the file does not name");
        let shape: Vec<(&str, u32, u32, usize)> = l
            .groups
            .iter()
            .map(|g| (&*g.underlying, g.strikes, g.watched, g.rows.len()))
            .collect();
        assert_eq!(shape, [("NIFTY", 2, 1, 4), ("RELIANCE", 3, 1, 6)]);
        assert_eq!(l.groups[0].underlying_key, Some((13, 0)));
        assert_eq!(l.groups[1].underlying_key, Some((2_885, 1)));
        assert_eq!(l.groups[1].kind, DerivativeKind::Stock);

        let share = &l.rows[l.groups[1].rows.clone()];
        let order: Vec<(i64, OptionLeg, Option<u32>, bool)> = share
            .iter()
            .map(|r| (r.strike_paise, r.leg, r.rung, r.watched))
            .collect();
        assert_eq!(
            order,
            [
                (128_000, OptionLeg::Ce, Some(0), false),
                (128_000, OptionLeg::Pe, Some(0), false),
                (130_000, OptionLeg::Ce, Some(1), true),
                (130_000, OptionLeg::Pe, Some(1), false),
                (131_000, OptionLeg::Ce, Some(2), false),
                (131_000, OptionLeg::Pe, Some(2), false),
            ]
        );
        assert_eq!(&*share[2].contract, "RELIANCE-29Dec2026-1300-CE");
        assert_eq!(share[2].lot, Some(65));
    }

    #[test]
    fn test_build_layout_with_nothing_watched_is_empty() {
        let rows = chain(
            "OPTIDX",
            "NIFTY",
            EXPIRY,
            &[2_400_000, 2_405_000],
            NIFTY_IDS,
        );
        // An index and a share are not options and are not "unplaced".
        let l = build_layout(&facts(&rows), &[(13, 0), (2_885, 1)], owner);
        assert!(l.groups.is_empty() && l.rows.is_empty());
        assert_eq!(l.unplaced, 0);
    }

    #[test]
    fn test_build_layout_one_strike_no_lot_and_no_owner_are_said_not_guessed() {
        let mut rows = chain("OPTSTK", "TCS", EXPIRY, &[400_000], 2_001);
        for r in &mut rows {
            r.z = 0;
        }
        let l = build_layout(&facts(&rows), &watched(&[2_001]), |_| None);
        assert_eq!(l.groups[0].underlying_key, None);
        assert!(l.groups[0].ladder.is_none());
        assert_eq!((l.rows[0].rung, l.rows[0].lot), (None, None));
    }

    #[test]
    fn test_build_layout_skips_known_nse_and_bse_futures_without_unplaced() {
        use tickvault_common::constants::{EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_NSE_FNO};

        use crate::dhan_contract_universe::ContractRow;

        let future_row =
            |id: u64, exchange: &str, class: &str, underlying: &str, lot: u32| ContractRow {
                i: id,
                x: exchange.into(),
                c: class.into(),
                e: EXPIRY,
                s: 0,
                l: String::new(),
                u: underlying.into(),
                z: lot,
            };

        let mut rows = vec![
            future_row(50_001, "NSE", "FUTIDX", "NIFTY", 75),
            future_row(50_002, "NSE", "FUTSTK", "RELIANCE", 500),
            future_row(60_001, "BSE", "FUTIDX", "SENSEX", 20),
        ];
        let table = facts(&rows);
        let watched_futures = [
            (50_001, EXCHANGE_SEGMENT_NSE_FNO),
            (50_002, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
        ];
        let l = build_layout(&table, &watched_futures, owner);
        assert_eq!(l.unplaced, 0);
        assert!(l.groups.is_empty());
        assert!(l.rows.is_empty());

        // An unlisted derivative key on NSE_FNO or BSE_FNO still counts as unplaced.
        for unlisted in [
            (99_999, EXCHANGE_SEGMENT_NSE_FNO),
            (99_998, EXCHANGE_SEGMENT_BSE_FNO),
        ] {
            let mut mixed = watched_futures.to_vec();
            mixed.push(unlisted);
            let l = build_layout(&table, &mixed, owner);
            assert_eq!(l.unplaced, 1, "unlisted key {unlisted:?} must be unplaced");
            assert!(l.groups.is_empty());
            assert!(l.rows.is_empty());
        }

        // Futures alongside a watched option chain leave `unplaced == 0` and
        // add zero future rows or groups to the option chain.
        rows.extend(chain(
            "OPTIDX",
            "NIFTY",
            EXPIRY,
            &[2_400_000, 2_405_000],
            NIFTY_IDS,
        ));
        let combined = facts(&rows);
        let mut mixed = watched_futures.to_vec();
        mixed.push((NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO));
        let l = build_layout(&combined, &mixed, owner);
        assert_eq!(l.unplaced, 0);
        assert_eq!(l.groups.len(), 1);
        assert_eq!(&*l.groups[0].underlying, "NIFTY");
        assert_eq!(l.rows.len(), 4);
    }

    fn mcx_fut(id: u64, underlying: &str, expiry: u32, lot: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: CSV_EXCHANGE_MCX.into(),
            c: CSV_INSTRUMENT_FUTCOM.into(),
            e: expiry,
            s: 0,
            l: String::new(),
            u: underlying.into(),
            z: lot,
        }
    }

    fn mcx_opt(
        id: u64,
        underlying: &str,
        expiry: u32,
        strike_paise: i64,
        leg: &str,
        lot: u32,
    ) -> ContractRow {
        ContractRow {
            i: id,
            x: CSV_EXCHANGE_MCX.into(),
            c: CSV_INSTRUMENT_OPTFUT.into(),
            e: expiry,
            s: strike_paise,
            l: leg.into(),
            u: underlying.into(),
            z: lot,
        }
    }

    #[test]
    fn test_from_rows_maps_mcx_front_month_futcom_and_rejects_unauthorized_and_ambiguous() {
        let expired = 20_261_220;
        let front = 20_261_229;
        let far = 20_270_128;
        let rows = vec![
            // Expired front candidate must be skipped; live front beats far month.
            mcx_fut(80_000, "CRUDEOIL", expired, 100),
            mcx_fut(80_002, "CRUDEOIL", far, 100),
            mcx_fut(80_001, "CRUDEOIL", front, 100),
            // Futures-only authorized MCX underlying: known future, NOT an option.
            mcx_fut(80_010, "ALUMINIUM", front, 5_000),
            mcx_opt(80_011, "ALUMINIUM", front, 25_000, "CE", 5_000),
            // Unauthorized MCX commodity: refused as both future and option.
            mcx_fut(80_020, "CARDAMOM", front, 100),
            mcx_opt(80_021, "CARDAMOM", front, 100_000, "CE", 100),
            // Authorized CRUDEOIL OPTFUT strikes.
            mcx_opt(81_001, "CRUDEOIL", front, 600_000, "CE", 100),
            mcx_opt(81_002, "CRUDEOIL", front, 600_000, "PE", 100),
            // Live cross-class collision on id 89_000 -> ambiguous (refused).
            mcx_fut(89_000, "GOLD", front, 100),
            mcx_opt(89_000, "GOLD", front, 7_500_000, "CE", 100),
        ];

        let mcx = McxContractsDay::from_rows(&rows, today());
        assert_eq!(mcx.day, Some(today()));
        assert_eq!(
            mcx.front_month_owner("CRUDEOIL"),
            Some((80_001, EXCHANGE_SEGMENT_MCX_COMM))
        );
        assert_eq!(
            mcx.owner_of_option(81_001),
            Some((80_001, EXCHANGE_SEGMENT_MCX_COMM))
        );
        assert_eq!(
            mcx.contract_name(81_001).as_deref(),
            Some("CRUDEOIL-29Dec2026-6000-CE")
        );
        assert!(mcx.is_known_future(80_001));
        assert!(mcx.is_known_future(80_010));
        assert!(!mcx.is_known_future(80_020));
        assert!(mcx.option_of(80_011).is_none());
        assert!(mcx.option_of(80_021).is_none());
        assert!(mcx.option_of(89_000).is_none());
        assert!(!mcx.is_known_future(89_000));
    }

    #[test]
    fn test_build_layout_with_mcx_admits_mcx_optfut_refuses_bse_options_and_isolates_composite_keys()
     {
        use tickvault_common::constants::EXCHANGE_SEGMENT_NSE_FNO;

        // Share security_id = NIFTY_IDS across NSE_FNO, BSE_FNO, and MCX_COMM to prove
        // 3-way composite key isolation.
        let mut nse_bse_rows = chain(
            "OPTIDX",
            "NIFTY",
            EXPIRY,
            &[2_400_000, 2_405_000],
            NIFTY_IDS,
        );
        // BSE SENSEX OPTIDX IS admitted as its own (SENSEX, BSE_FNO) group, even when
        // sharing numeric security_ids with NSE NIFTY and MCX CRUDEOIL.
        for (id, strike, leg) in [
            (NIFTY_IDS, 8_000_000, "CE"),
            (NIFTY_IDS + 1, 8_000_000, "PE"),
            (NIFTY_IDS + 2, 8_010_000, "CE"),
            (NIFTY_IDS + 3, 8_010_000, "PE"),
        ] {
            nse_bse_rows.push(ContractRow {
                i: id,
                x: "BSE".into(),
                c: "OPTIDX".into(),
                e: EXPIRY,
                s: strike,
                l: leg.into(),
                u: "SENSEX".into(),
                z: 20,
            });
        }
        // BSE SENSEX FUTIDX must still be ignored (not added to groups, not unplaced).
        nse_bse_rows.push(ContractRow {
            i: 60_001,
            x: "BSE".into(),
            c: "FUTIDX".into(),
            e: EXPIRY,
            s: 0,
            l: String::new(),
            u: "SENSEX".into(),
            z: 20,
        });
        // BSE BANKEX OPTIDX, BSE SENSEX50 OPTIDX, and ALL BSE OPTSTK (even if named
        // "SENSEX") MUST be strictly refused from the option chain.
        for (id, class, underlying, strike, lot) in [
            (70_001, "OPTIDX", "BANKEX", 6_000_000, 30),
            (70_002, "OPTIDX", "SENSEX50", 2_500_000, 25),
            (70_003, "OPTSTK", "RELIANCE", 130_000, 500),
            (70_004, "OPTSTK", "SENSEX", 8_000_000, 20),
        ] {
            nse_bse_rows.push(ContractRow {
                i: id,
                x: "BSE".into(),
                c: class.into(),
                e: EXPIRY,
                s: strike,
                l: "CE".into(),
                u: underlying.into(),
                z: lot,
            });
        }
        let table = facts(&nse_bse_rows);

        let mcx_rows = vec![
            mcx_fut(90_001, "CRUDEOIL", EXPIRY, 100),
            mcx_fut(90_002, "CRUDEOIL", 20_270_128, 100),
            mcx_opt(NIFTY_IDS, "CRUDEOIL", EXPIRY, 600_000, "CE", 100),
            mcx_opt(NIFTY_IDS + 1, "CRUDEOIL", EXPIRY, 600_000, "PE", 100),
            mcx_opt(NIFTY_IDS + 2, "CRUDEOIL", EXPIRY, 605_000, "CE", 100),
            mcx_opt(NIFTY_IDS + 3, "CRUDEOIL", EXPIRY, 605_000, "PE", 100),
        ];
        let mcx = McxContractsDay::from_rows(&mcx_rows, today());

        let watched_keys = [
            (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
            (NIFTY_IDS, EXCHANGE_SEGMENT_BSE_FNO), // BSE SENSEX OPTIDX -> admitted
            (NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM),
            (90_001, EXCHANGE_SEGMENT_MCX_COMM), // known MCX FUTCOM -> ignored, not unplaced
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),  // known BSE FUTIDX -> ignored, not unplaced
            (70_001, EXCHANGE_SEGMENT_BSE_FNO),  // BSE BANKEX OPTIDX -> strictly refused
            (70_002, EXCHANGE_SEGMENT_BSE_FNO),  // BSE SENSEX50 OPTIDX -> strictly refused
            (70_003, EXCHANGE_SEGMENT_BSE_FNO),  // BSE RELIANCE OPTSTK -> strictly refused
            (70_004, EXCHANGE_SEGMENT_BSE_FNO),  // BSE SENSEX OPTSTK -> strictly refused
        ];
        let resolve_owner = |k: ContractKey| {
            if k.1 == EXCHANGE_SEGMENT_BSE_FNO {
                Some((51, 0))
            } else {
                // Deliberately returns NSE index `(13, 0)` for MCX too: MCX must
                // reject the non-MCX owner and resolve to `(90_001, MCX_COMM)`.
                Some((13, 0))
            }
        };
        let l = build_layout_with_mcx(&table, Some(&mcx), &watched_keys, resolve_owner);
        assert_eq!(l.unplaced, 0);
        assert_eq!(l.groups.len(), 3);

        let nse_group = l
            .groups
            .iter()
            .find(|g| g.option_segment == EXCHANGE_SEGMENT_NSE_FNO)
            .expect("NSE NIFTY group");
        assert_eq!(&*nse_group.underlying, "NIFTY");
        assert_eq!(nse_group.underlying_key, Some((13, 0)));
        assert_eq!(nse_group.kind, DerivativeKind::Index);
        assert_eq!(nse_group.rows.len(), 4);

        let bse_group = l
            .groups
            .iter()
            .find(|g| g.option_segment == EXCHANGE_SEGMENT_BSE_FNO)
            .expect("BSE SENSEX group");
        assert_eq!(&*bse_group.underlying, "SENSEX");
        assert_eq!(bse_group.underlying_key, Some((51, 0)));
        assert_eq!(bse_group.kind, DerivativeKind::Index);
        assert_eq!(bse_group.rows.len(), 4);
        assert_eq!(bse_group.strikes, 2);
        assert_eq!(bse_group.watched, 1);
        let bse_rows = &l.rows[bse_group.rows.clone()];
        assert_eq!(bse_rows[0].key, (NIFTY_IDS, EXCHANGE_SEGMENT_BSE_FNO));
        assert!(bse_rows[0].watched);
        assert_eq!(&*bse_rows[0].contract, "SENSEX-29Dec2026-80000-CE");
        let nse_rows = &l.rows[nse_group.rows.clone()];
        assert_eq!(nse_rows[0].key, (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO));
        assert_eq!(&*nse_rows[0].contract, "NIFTY-29Dec2026-24000-CE");

        let mcx_group = l
            .groups
            .iter()
            .find(|g| g.option_segment == EXCHANGE_SEGMENT_MCX_COMM)
            .expect("MCX CRUDEOIL group");
        assert_eq!(&*mcx_group.underlying, "CRUDEOIL");
        assert_eq!(
            mcx_group.underlying_key,
            Some((90_001, EXCHANGE_SEGMENT_MCX_COMM))
        );
        assert_eq!(mcx_group.rows.len(), 4);
        assert_eq!(mcx_group.strikes, 2);
        assert_eq!(mcx_group.watched, 1);

        // No BANKEX, SENSEX50, or BSE StockOption group/row may ever appear.
        assert_eq!(
            l.groups
                .iter()
                .filter(|g| g.option_segment == EXCHANGE_SEGMENT_BSE_FNO)
                .count(),
            1
        );
        assert!(
            l.groups
                .iter()
                .all(|g| !matches!(&*g.underlying, "BANKEX" | "SENSEX50" | "RELIANCE"))
        );
        assert!(
            l.rows
                .iter()
                .all(|r| ![70_001, 70_002, 70_003, 70_004].contains(&r.key.0))
        );

        // Unlisted MCX and BSE keys still count as unplaced.
        let mut with_unknown = watched_keys.to_vec();
        with_unknown.push((999_999, EXCHANGE_SEGMENT_MCX_COMM));
        with_unknown.push((999_998, EXCHANGE_SEGMENT_BSE_FNO));
        let l2 = build_layout_with_mcx(&table, Some(&mcx), &with_unknown, resolve_owner);
        assert_eq!(l2.unplaced, 2);
    }

    #[test]
    fn test_kind_of_maps_commodity_derivatives_to_stock() {
        assert_eq!(kind_of(ContractKind::IndexOption), DerivativeKind::Index);
        assert_eq!(kind_of(ContractKind::IndexFuture), DerivativeKind::Index);
        assert_eq!(kind_of(ContractKind::StockOption), DerivativeKind::Stock);
        assert_eq!(kind_of(ContractKind::StockFuture), DerivativeKind::Stock);
        assert_eq!(
            kind_of(ContractKind::CommodityOption),
            DerivativeKind::Stock
        );
        assert_eq!(
            kind_of(ContractKind::CommodityFuture),
            DerivativeKind::Stock
        );
    }
}
