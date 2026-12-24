//! What every contract id IS, once a day from Dhan's own contract file:
//! underlying, call or put, strike, expiry, lot, trading sessions left and
//! weekly or monthly.
//!
//! The file is the one the morning download already writes
//! (`dhan_contract_universe::write_contract_artifact`); nothing new is
//! fetched. Options AND futures of every listed contract are read, not only
//! the subscribed ones.
//!
//! | Reader | What it takes | Switch |
//! |---|---|---|
//! | profit rows (`order_leg_pnl`) | underlying, expiry, strike, side through `leg_identity::publish_leg_identities` (contract attach) | none (labels only) |
//! | order rows (`live_order_events`) | expiry, weekly or monthly, sessions left, strike, side through [`event_contract`] | none (labels only) |
//! | a new paper entry | the checks and the expiry date through [`paper_order_expiry`] | `[contract_facts] entry_checks`, off |
//! | the strategy | the whole row (`contract_facts_boot::hand_over_contract_sheet`) | needs an approved engine |
//!
//! # Not knowing
//!
//! An id on two different live contracts is ambiguous and answers nothing. An
//! expiry past the holiday calendar has no session count. A contract with no
//! lot keeps lot 0, which refuses. Nothing is guessed.
//!
//! # Where this differs from brutex
//!
//! "Monthly" is the last expiry of its calendar month among the contracts in
//! TODAY's Dhan file; brutex reads the exchange's file of the previous
//! session. Muhurat dates count as sessions on both sides; any other special
//! session counts here only once the calendar carries it.
//!
//! # Complexity
//!
//! Building is O(rows) plus one session count per distinct expiry (at most
//! the days the calendar covers), once a day on a blocking thread. Every read
//! is one lock-free load and one hash probe, O(1), per paper order or per
//! stored row, never per tick.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use arc_swap::ArcSwapOption;
use chrono::NaiveDate;
use tickvault_common::contract_facts_config::ContractFactsConfig;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::{ExchangeSegment, OptionType};
use tickvault_storage::live_order_events_persistence::{LiveOrderContract, LiveOrderEvent};
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::contract_sheet::{
    ContractFacts, ContractKind, ContractLookup, DaysLeftFilter, EntryCheck, EntryRefusal,
    check_entry,
};

use crate::dhan_contract_universe::{ContractRow, MIN_LEGS_FOR_A_REAL_EXPIRY};
use crate::expiry_scope_check::{artifact_option_segment, ymd_of};
use crate::live_fill::chain::PaperExecution;
use crate::lot_trade_check::SuspectLot;
use crate::trade_safety::{ist_day_now, ist_day_of_ist_nanos};

/// Counter: new paper entries refused by the contract checks (local
/// `/metrics` only).
pub const ENTRY_REFUSED_COUNTER: &str = "tv_contract_facts_entry_refused_total";

/// A moved expiry is paired with a new date at most this many days away.
const MOVED_EXPIRY_MAX_DAYS: i64 = 7;

/// `(security_id, segment code)`.
type Key = (u64, u8);

/// The table of one trading day.
#[derive(Debug, Clone)]
pub struct ContractFactsDay {
    /// The IST date the file and every session count are for.
    pub day: NaiveDate,
    by_key: HashMap<Key, ContractFacts>,
    ambiguous: HashSet<Key>,
    /// Rows that name no usable contract (no id, no expiry, an option with no
    /// strike or side, an unknown exchange).
    pub unusable: usize,
}

impl ContractFactsDay {
    /// What the day's file says about one id. O(1).
    #[must_use]
    pub fn lookup(&self, security_id: u64, segment: u8) -> ContractLookup<'_> {
        let key = (security_id, segment);
        if self.ambiguous.contains(&key) {
            return ContractLookup::Ambiguous;
        }
        self.by_key
            .get(&key)
            .map_or(ContractLookup::Unknown, ContractLookup::Known)
    }

    /// Contracts in the table, ambiguous ids included.
    #[must_use]
    pub fn contracts(&self) -> usize {
        self.by_key.len()
    }

    /// Ids listed on two different live contracts.
    #[must_use]
    pub fn ambiguous_ids(&self) -> usize {
        self.ambiguous.len()
    }

    /// Contracts whose lot size the file did not give.
    #[must_use]
    pub fn without_lot(&self) -> usize {
        self.by_key.values().filter(|f| f.lot_size == 0).count()
    }
}

/// `YYYYMMDD` as a date; `None` for 0 or anything not a date. O(1).
fn date_of_ymd(ymd: u32) -> Option<NaiveDate> {
    let year = i32::try_from(ymd / 10_000).ok().filter(|y| *y >= 2000)?;
    NaiveDate::from_ymd_opt(year, ymd / 100 % 100, ymd % 100)
}

/// The usable part of a file row.
struct Shape {
    segment: u8,
    kind: ContractKind,
    option: Option<OptionType>,
    expiry: NaiveDate,
}

fn shape_of(row: &ContractRow) -> Option<Shape> {
    if row.i == 0 || row.u.trim().is_empty() {
        return None;
    }
    let segment = artifact_option_segment(&row.x)?.binary_code();
    let kind = ContractKind::from_master_class(&row.c)?;
    let expiry = date_of_ymd(row.e)?;
    let option = if kind.is_option() {
        if row.s <= 0 {
            return None;
        }
        Some(match row.l.as_str() {
            "CE" => OptionType::Call,
            "PE" => OptionType::Put,
            _ => return None,
        })
    } else {
        None
    };
    Some(Shape {
        segment,
        kind,
        option,
        expiry,
    })
}

/// Trading sessions from `today` (exclusive) to `expiry` (inclusive), 0 on or
/// after the expiry day. Muhurat dates count. `None` when the holiday
/// calendar ends before the expiry: a weekday past its last listed year is
/// not known to be a session. O(days), at most what the calendar covers.
#[must_use]
pub fn sessions_left(
    calendar: &TradingCalendar,
    today: NaiveDate,
    expiry: NaiveDate,
) -> Option<u16> {
    if expiry <= today {
        return Some(0);
    }
    if calendar.coverage_end_date()? < expiry {
        return None;
    }
    let count = today
        .iter_days()
        .skip(1)
        .take_while(|d| *d <= expiry)
        .filter(|d| calendar.is_session_day(*d))
        .count();
    u16::try_from(count).ok()
}

/// Builds the day's table. Two passes over the rows, O(rows), cold.
///
/// One id on several rows: a live contract wins over an expired one (Dhan
/// reuses ids), two DIFFERENT live contracts make the id ambiguous, and of
/// two expired ones the later is kept so the answer is "expired", not
/// "unknown".
#[must_use]
pub fn build_contract_facts(
    rows: &[ContractRow],
    today: NaiveDate,
    calendar: &TradingCalendar,
    suspects: &[SuspectLot],
) -> ContractFactsDay {
    let today_ymd = ymd_of(today);
    // The last live expiry of each calendar month, per underlying and kind.
    let mut month_last: HashMap<(u8, ContractKind, &str, u32), u32> = HashMap::new();
    for row in rows {
        if row.e >= today_ymd
            && let Some(s) = shape_of(row)
        {
            let last = month_last
                .entry((s.segment, s.kind, row.u.as_str(), row.e / 100))
                .or_insert(row.e);
            *last = (*last).max(row.e);
        }
    }
    let suspects: HashSet<(u8, &str, u32, u32)> = suspects
        .iter()
        .map(|s| (s.segment, s.underlying.as_str(), s.expiry_ymd, s.lot_size))
        .collect();
    let mut names: HashMap<&str, Arc<str>> = HashMap::new();
    let mut sessions: HashMap<NaiveDate, Option<u16>> = HashMap::new();
    let mut out = ContractFactsDay {
        day: today,
        by_key: HashMap::with_capacity(rows.len()),
        ambiguous: HashSet::new(),
        unusable: 0,
    };
    for row in rows {
        let Some(s) = shape_of(row) else {
            out.unusable += 1;
            continue;
        };
        let name = row.u.as_str();
        let facts = ContractFacts {
            key: InstrumentKey {
                security_id: row.i,
                exchange_segment: s.segment,
            },
            underlying: Arc::clone(names.entry(name).or_insert_with(|| Arc::from(name))),
            kind: s.kind,
            option: s.option,
            expiry: s.expiry,
            strike_paise: if s.option.is_some() { row.s } else { 0 },
            lot_size: row.z,
            sessions_to_expiry: *sessions
                .entry(s.expiry)
                .or_insert_with(|| sessions_left(calendar, today, s.expiry)),
            monthly: month_last.get(&(s.segment, s.kind, name, row.e / 100)) == Some(&row.e),
            lot_suspect: suspects.contains(&(s.segment, name, row.e, row.z)),
        };
        keep(&mut out, facts, today);
    }
    out
}

/// Files one row under its id (the rule in [`build_contract_facts`]). O(1).
fn keep(out: &mut ContractFactsDay, facts: ContractFacts, today: NaiveDate) {
    use std::collections::hash_map::Entry;
    let key = (facts.key.security_id, facts.key.exchange_segment);
    match out.by_key.entry(key) {
        Entry::Vacant(slot) => {
            slot.insert(facts);
        }
        Entry::Occupied(mut slot) => {
            let held = slot.get();
            match (held.expiry >= today, facts.expiry >= today) {
                (true, true) => {
                    if *held != facts {
                        out.ambiguous.insert(key);
                    }
                }
                (true, false) => {}
                (false, true) => {
                    slot.insert(facts);
                }
                (false, false) => {
                    if facts.expiry > held.expiry {
                        slot.insert(facts);
                    }
                }
            }
        }
    }
}

/// One expiry that was in the last file, has not passed, and is gone today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedExpiry {
    pub underlying: String,
    pub was: NaiveDate,
    /// The nearest expiry new in today's file, at most a week away; `None`
    /// when nothing took its place.
    pub now: Option<NaiveDate>,
}

/// Live option expiries carrying a real chain (at least
/// [`MIN_LEGS_FOR_A_REAL_EXPIRY`] legs), per segment, kind and underlying.
fn real_expiries(
    rows: &[ContractRow],
    today_ymd: u32,
) -> BTreeMap<(u8, ContractKind, &str), BTreeSet<NaiveDate>> {
    let mut legs: HashMap<(u8, ContractKind, &str, NaiveDate), usize> = HashMap::new();
    for row in rows {
        if row.e >= today_ymd
            && let Some(s) = shape_of(row)
            && s.option.is_some()
        {
            *legs
                .entry((s.segment, s.kind, row.u.as_str(), s.expiry))
                .or_insert(0) += 1;
        }
    }
    let mut out: BTreeMap<_, BTreeSet<NaiveDate>> = BTreeMap::new();
    for ((segment, kind, name, expiry), n) in legs {
        if n >= MIN_LEGS_FOR_A_REAL_EXPIRY {
            out.entry((segment, kind, name)).or_default().insert(expiry);
        }
    }
    out
}

/// Expiries the exchange moved since the last file: listed then, still ahead
/// of `today`, and gone now. Compares dates, not ids, so it does not matter
/// whether Dhan keeps a contract's id when its date moves. An underlying that
/// left the file altogether is not reported (it did not move). O(rows).
#[must_use]
pub fn moved_expiries(
    last_file: &[ContractRow],
    todays_file: &[ContractRow],
    today: NaiveDate,
) -> Vec<MovedExpiry> {
    let today_ymd = ymd_of(today);
    let before = real_expiries(last_file, today_ymd);
    let now = real_expiries(todays_file, today_ymd);
    let mut out = Vec::new();
    for (key, old) in &before {
        let Some(current) = now.get(key) else {
            continue;
        };
        for &was in old.difference(current) {
            let replacement = current
                .difference(old)
                .copied()
                .min_by_key(|d| (*d - was).num_days().abs())
                .filter(|d| (*d - was).num_days().abs() <= MOVED_EXPIRY_MAX_DAYS);
            out.push(MovedExpiry {
                underlying: key.2.to_owned(),
                was,
                now: replacement,
            });
        }
    }
    out
}

/// Today's table, `None` until the morning file is read.
static TODAY: ArcSwapOption<ContractFactsDay> = ArcSwapOption::const_empty();

/// Publishes a day's table. One pointer swap.
pub fn publish_contract_facts(day: Arc<ContractFactsDay>) {
    TODAY.store(Some(day));
}

/// The published table if it is for `day`; yesterday's never answers for
/// today. One lock-free load, O(1).
#[must_use]
pub fn contract_facts_on(day: NaiveDate) -> Option<Arc<ContractFactsDay>> {
    TODAY.load_full().filter(|d| d.day == day)
}

/// The contract columns of one order row, from the table of the row's own
/// day; `None` for a spot instrument or anything the table does not answer.
/// O(1).
#[must_use]
pub fn event_contract(e: &LiveOrderEvent) -> Option<LiveOrderContract> {
    let day =
        tickvault_storage::ltt_correction::ist_day_date(ist_day_of_ist_nanos(e.ts_ist_nanos))?;
    event_contract_in(contract_facts_on(day).as_deref()?, e)
}

fn event_contract_in(day: &ContractFactsDay, e: &LiveOrderEvent) -> Option<LiveOrderContract> {
    let id = u64::try_from(e.security_id).ok()?;
    match day.lookup(id, e.segment.binary_code()) {
        ContractLookup::Known(f) => {
            // Past its last day neither "days left" nor "monthly" is known:
            // 0 sessions would read as "expiry day".
            let live = f.expiry >= day.day;
            Some(LiveOrderContract {
                expiry: f.expiry,
                monthly: live.then_some(f.monthly),
                sessions_to_expiry: f.sessions_to_expiry.filter(|_| live),
                strike_paise: f.option.is_some().then_some(f.strike_paise),
                option_type: f.option,
            })
        }
        _ => None,
    }
}

/// Registers the refusal counter at 0 for every reason. Cold, once at boot.
pub fn register_metrics() {
    for r in EntryRefusal::ALL {
        metrics::counter!(ENTRY_REFUSED_COUNTER, "reason" => r.as_str()).increment(0);
    }
}

/// The expiry to put on a paper order, or why a NEW ENTRY is refused.
///
/// With `[contract_facts] entry_checks` off this answers `Ok(None)` for every
/// order, which is what the arm sent before. An exit is never refused: it
/// carries its expiry when the contract is known and still alive, and no date
/// otherwise, so the order engine's expired-contract check cannot stop it.
/// One lock-free load and one hash probe, per paper order.
///
/// # Errors
/// The reason text of the refusal (entries only).
pub fn paper_order_expiry(
    cfg: &ContractFactsConfig,
    x: &PaperExecution,
) -> Result<Option<NaiveDate>, &'static str> {
    if !cfg.entry_checks {
        return Ok(None);
    }
    let today = tickvault_storage::ltt_correction::ist_day_date(ist_day_now());
    let table = today.and_then(contract_facts_on);
    let answer = match today {
        Some(today) => paper_order_expiry_on(cfg, x, table.as_deref(), today),
        // No calendar date means nothing can be checked.
        None if x.exit || !is_contract(x.segment) => Ok(None),
        None => Err(EntryRefusal::FactsMissing),
    };
    answer.map_err(|r| {
        metrics::counter!(ENTRY_REFUSED_COUNTER, "reason" => r.as_str()).increment(1);
        r.as_str()
    })
}

/// Whether the segment trades contracts (anything but an index or a share).
const fn is_contract(segment: ExchangeSegment) -> bool {
    !matches!(
        segment,
        ExchangeSegment::IdxI | ExchangeSegment::NseEquity | ExchangeSegment::BseEquity
    )
}

fn paper_order_expiry_on(
    cfg: &ContractFactsConfig,
    x: &PaperExecution,
    table: Option<&ContractFactsDay>,
    today: NaiveDate,
) -> Result<Option<NaiveDate>, EntryRefusal> {
    if !is_contract(x.segment) {
        return Ok(None);
    }
    let lookup = table.map_or(ContractLookup::FactsMissing, |t| {
        t.lookup(x.security_id, x.segment.binary_code())
    });
    if x.exit {
        return Ok(match lookup {
            ContractLookup::Known(f) if f.expiry >= today => Some(f.expiry),
            _ => None,
        });
    }
    let entry = EntryCheck {
        qty: x.qty,
        lot_size: x.lot_size,
        today,
        filter: DaysLeftFilter::parse(&cfg.sessions_to_expiry),
    };
    check_entry(lookup, &entry).map(Some)
}

#[cfg(test)]
#[path = "contract_facts_tests.rs"]
pub(crate) mod tests;
