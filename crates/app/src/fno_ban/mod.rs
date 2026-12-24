//! NSE's F&O ban list: may a NEW paper position be opened in this contract?
//!
//! A stock in the F&O ban period takes no new futures or options position;
//! open positions may only be reduced. This module answers that question for
//! one contract ([`BanGate::refuses`]) and runs the daily job that loads the
//! list ([`job`]). Paper trading only: it never sees a real order.
//!
//! # The answer
//!
//! | Contract | Answer |
//! |---|---|
//! | not a futures or options contract (cash shares, an index) | allowed |
//! | index futures or option (NIFTY, BANKNIFTY, ...) | allowed, list or no list |
//! | stock contract, stock on today's list | [`BanRefusal::Listed`] |
//! | stock contract, stock not on today's valid list | allowed |
//! | stock contract, no valid list for that day | [`BanRefusal::ListUnknown`] |
//! | futures or options contract today's file does not hold | [`BanRefusal::ContractUnknown`] |
//!
//! The callers ask only for entries. An exit (buying back a sold option
//! included) never reaches the gate, so it can never be refused here.
//!
//! # Both legs get the same answer
//!
//! A new list takes effect for orders decided on candles that end at or after
//! the next whole minute ([`next_minute`], never less than 5 s away); until
//! then the earlier answer stands. So two legs decided on the same candle end always read the same
//! list, in the chain and again in the order runtime. Two legs in DIFFERENT
//! stocks can still differ (one listed, one not): an intent carries no
//! "belongs to that other leg" mark, so nothing here can know they are a pair.
//!
//! # Cost
//!
//! Nothing per tick. Per ENTRY order: one flag load while the switch is off;
//! while on, one table load, one hash probe and one array read, O(1), no lock,
//! no allocation. Building a table is O(contracts), about 100,000 rows, a few
//! times a day on the job's own task.
//!
//! # Honest limits
//!
//! - The list is per trade date and stands all day; NSE's own page is the
//!   authority on whether a position opened and closed the same day is
//!   allowed. This gate refuses every new position in a listed stock.
//! - The offline replay leaves the switch off, so it does not reproduce a
//!   live ban refusal.
//! - After a restart while a list is held on disk the list applies at once.

pub mod job;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arc_swap::ArcSwapOption;
use tickvault_common::fno_ban_list::normalise_symbol;
use tickvault_common::types::ExchangeSegment;

use crate::dhan_contract_universe::ContractRow;

/// Seconds per day and per minute.
const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_MINUTE: i64 = 60;
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// Counter: new paper entries refused, by `reason` and `gate` (`chain`,
/// `runtime`, `resend`). Local `/metrics` only.
pub const ENTRIES_BLOCKED_COUNTER: &str = "tv_fno_ban_entries_blocked_total";

/// Why a new entry is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BanRefusal {
    /// The stock is on the day's list.
    Listed,
    /// There is no valid list for the day, so no stock counts as clear.
    ListUnknown,
    /// The contract is not in the day's contract file, so its stock is not
    /// known.
    ContractUnknown,
}

impl BanRefusal {
    /// Every refusal (metric seeding).
    pub const ALL: [Self; 3] = [Self::Listed, Self::ListUnknown, Self::ContractUnknown];

    /// The reason on the chain's Reject row. `fno_ban` is brutex's own name
    /// for the first one.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Listed => "fno_ban",
            Self::ListUnknown => "fno_ban_unknown",
            Self::ContractUnknown => "fno_ban_contract_unknown",
        }
    }

    /// The reason on the order runtime's Reject row. The `refused:` prefix
    /// makes the daily report count it as a runtime reject.
    #[must_use]
    pub const fn runtime_reason(self) -> &'static str {
        match self {
            Self::Listed => "refused:fno_ban",
            Self::ListUnknown => "refused:fno_ban_unknown",
            Self::ContractUnknown => "refused:fno_ban_contract_unknown",
        }
    }
}

/// What a contract is a contract on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    /// An index: never on the list.
    Index,
    /// The stock at this position of the answers.
    Stock(u32),
    /// Two live rows of the day's file disagree about it.
    Unclear,
}

/// One answer per stock (`true` = banned), or `None` while not known.
type Answers = Option<Vec<bool>>;

/// One day's contracts and ban answers. Immutable; swapped as a whole.
#[derive(Debug)]
pub struct BanTable {
    /// IST day number (IST seconds / 86,400).
    day: i64,
    /// Composite key `(security_id, segment)`, I-P1-11.
    contracts: HashMap<(u64, ExchangeSegment), Owner, ahash::RandomState>,
    /// The answers from [`Self::from_ist_secs`] on, and before it.
    now: Answers,
    before: Answers,
    from_ist_secs: i64,
}

impl BanTable {
    /// The answer for a contract decided on at `ist_secs`. O(1).
    fn verdict(&self, ist_secs: i64, key: (u64, ExchangeSegment)) -> Option<BanRefusal> {
        let stock = match self.contracts.get(&key) {
            Some(Owner::Index) => return None,
            Some(Owner::Stock(i)) => *i as usize,
            Some(Owner::Unclear) | None => return Some(BanRefusal::ContractUnknown),
        };
        let answers = if ist_secs >= self.from_ist_secs {
            &self.now
        } else {
            &self.before
        };
        match answers.as_ref().and_then(|a| a.get(stock)) {
            Some(false) => None,
            Some(true) => Some(BanRefusal::Listed),
            None => Some(BanRefusal::ListUnknown),
        }
    }
}

/// The shared gate. Off until [`BanGate::set_blocking`].
#[derive(Debug)]
pub struct BanGate {
    blocking: AtomicBool,
    table: ArcSwapOption<BanTable>,
}

impl Default for BanGate {
    fn default() -> Self {
        Self::new()
    }
}

impl BanGate {
    /// A gate that refuses nothing.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            blocking: AtomicBool::new(false),
            table: ArcSwapOption::const_empty(),
        }
    }

    /// Turns refusing on or off (`[fno_ban] block_new_entries`), once at boot
    /// before anything can decide an order.
    pub fn set_blocking(&self, on: bool) {
        self.blocking.store(on, Ordering::Release);
    }

    /// Whether the gate refuses at all.
    #[must_use]
    pub fn is_blocking(&self) -> bool {
        self.blocking.load(Ordering::Acquire)
    }

    /// Swaps in the day's table as one whole.
    pub fn publish(&self, table: Arc<BanTable>) {
        self.table.store(Some(table));
    }

    /// Why a NEW position in this contract, decided at `ist_secs` (IST epoch
    /// seconds), is refused; `None` = allowed. Callers must not ask for an
    /// exit. See the module docs for the table. O(1), no allocation, no lock.
    #[inline]
    #[must_use]
    pub fn refuses(
        &self,
        ist_secs: i64,
        security_id: u64,
        segment: ExchangeSegment,
    ) -> Option<BanRefusal> {
        if !self.is_blocking()
            || !matches!(segment, ExchangeSegment::NseFno | ExchangeSegment::BseFno)
        {
            return None;
        }
        let guard = self.table.load();
        match guard.as_deref() {
            Some(t) if t.day == ist_secs.div_euclid(SECS_PER_DAY) => {
                t.verdict(ist_secs, (security_id, segment))
            }
            // Nothing loaded for that day (yesterday's table after midnight
            // included): unknown is refused, never yesterday's answer.
            _ => Some(BanRefusal::ContractUnknown),
        }
    }
}

/// The process-wide gate.
pub static GATE: BanGate = BanGate::new();

/// The gate production code uses: [`GATE`].
#[cfg(not(test))]
#[must_use]
pub(crate) fn default_gate() -> &'static BanGate {
    &GATE
}

/// Test build: a fresh private gate per call (leaked, a few bytes each), so
/// one test's list can never refuse another test's entries.
#[cfg(test)]
#[must_use]
pub(crate) fn default_gate() -> &'static BanGate {
    Box::leak(Box::new(BanGate::new()))
}

/// Counts one refused entry. Cold: per refused order.
pub fn count_refusal(refusal: BanRefusal, gate: &'static str) {
    metrics::counter!(ENTRIES_BLOCKED_COUNTER, "reason" => refusal.as_str(), "gate" => gate)
        .increment(1);
}

/// IST epoch seconds of IST epoch nanoseconds. O(1).
#[must_use]
pub const fn ist_secs_of_nanos(ist_ns: i64) -> i64 {
    ist_ns.div_euclid(NANOS_PER_SEC)
}

/// The first whole minute strictly after `ist_secs`: when a list accepted at
/// that instant takes effect. O(1).
#[must_use]
pub const fn next_minute(ist_secs: i64) -> i64 {
    (ist_secs.div_euclid(SECS_PER_MINUTE) + 1) * SECS_PER_MINUTE
}

/// The banned names of one list, matched to today's stock names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NameMatch {
    /// Stock names as the contract file spells them, sorted.
    pub found: Vec<String>,
    /// List names with no such stock today, in list order.
    pub unknown: Vec<String>,
}

/// What building a table found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildReport {
    /// Contracts held, and how many of them are stock contracts.
    pub contracts: usize,
    pub stock_contracts: usize,
    /// Distinct stocks.
    pub stocks: usize,
    /// Ids two live rows disagree about.
    pub unclear: usize,
    /// The list in force, matched by name (`None` = no list).
    pub names: Option<NameMatch>,
}

/// One accepted list and when it applies.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListsInForce<'a> {
    pub now: Option<&'a [String]>,
    pub before: Option<&'a [String]>,
    pub from_ist_secs: i64,
}

/// The exchanges read, NSE first: its spelling is the one the list uses.
const EXCHANGES: [(&str, ExchangeSegment); 2] = [
    ("NSE", ExchangeSegment::NseFno),
    ("BSE", ExchangeSegment::BseFno),
];

/// Matches `banned` to `stocks` by exact normalised name, or through an alias
/// the config names. A name with no match is `unknown`: it may be a stock
/// spelled differently, so it is never dropped in silence. O(banned).
#[must_use]
pub fn match_names(
    banned: &[String],
    stocks: &HashMap<String, u32>,
    aliases: &BTreeMap<String, String>,
) -> NameMatch {
    let mut out = NameMatch::default();
    for raw in banned {
        let name = normalise_symbol(raw);
        let name = aliases
            .iter()
            .find(|(from, _)| normalise_symbol(from) == name)
            .map_or(name, |(_, to)| normalise_symbol(to));
        if stocks.contains_key(&name) {
            out.found.push(name);
        } else {
            out.unknown.push(normalise_symbol(raw));
        }
    }
    out.found.sort_unstable();
    out.found.dedup();
    out
}

fn answers(names: &NameMatch, stocks: &HashMap<String, u32>) -> Answers {
    // One unrecognised name and no stock can be called clear: the banned one
    // may be any of them under another spelling.
    if !names.unknown.is_empty() {
        return None;
    }
    let mut v = vec![false; stocks.len()];
    for n in &names.found {
        if let Some(slot) = stocks.get(n).and_then(|&i| v.get_mut(i as usize)) {
            *slot = true;
        }
    }
    Some(v)
}

/// Builds the day's table from today's contract file and the lists in force.
/// `day` is the IST day number, `day_ymd` the same day as `YYYYMMDD`: a row
/// that expired earlier is skipped (the vendor can reuse its id). O(rows +
/// banned), two passes over the rows, cold, off the price path.
#[must_use]
pub fn build_table(
    day: i64,
    day_ymd: u32,
    rows: &[ContractRow],
    lists: ListsInForce<'_>,
    aliases: &BTreeMap<String, String>,
) -> (BanTable, BuildReport) {
    let mut contracts: HashMap<(u64, ExchangeSegment), Owner, ahash::RandomState> =
        HashMap::with_capacity_and_hasher(rows.len(), ahash::RandomState::new());
    let mut stocks: HashMap<String, u32> = HashMap::new();
    let mut unclear: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    let mut report = BuildReport::default();
    let live = EXCHANGES.iter().flat_map(|&(exchange, segment)| {
        rows.iter()
            .filter(move |r| r.x == exchange && r.e >= day_ymd && r.i != 0)
            .map(move |r| (segment, r))
    });
    for (segment, r) in live {
        let name = normalise_symbol(&r.u);
        let owner = match r.c.as_str() {
            "OPTIDX" | "FUTIDX" => Owner::Index,
            // NSE's list vouches only for names NSE uses. A BSE contract whose
            // stock NSE does not list under that name is not known, and its
            // spelling never counts as "found".
            "OPTSTK" | "FUTSTK" if segment == ExchangeSegment::BseFno => stocks
                .get(&name)
                .map_or(Owner::Unclear, |&i| Owner::Stock(i)),
            "OPTSTK" | "FUTSTK" if !name.is_empty() => {
                let next = u32::try_from(stocks.len()).unwrap_or(u32::MAX);
                Owner::Stock(*stocks.entry(name).or_insert(next))
            }
            "OPTSTK" | "FUTSTK" => Owner::Unclear,
            _ => continue,
        };
        let key = (r.i, segment);
        if let Some(earlier) = contracts.insert(key, owner)
            && earlier != owner
        {
            contracts.insert(key, Owner::Unclear);
            unclear.insert(key);
        }
    }
    report.contracts = contracts.len();
    report.stock_contracts = contracts
        .values()
        .filter(|o| matches!(o, Owner::Stock(_)))
        .count();
    report.stocks = stocks.len();
    report.unclear = unclear.len();
    report.names = lists.now.map(|l| match_names(l, &stocks, aliases));
    let now = report.names.as_ref().and_then(|n| answers(n, &stocks));
    let before = lists
        .before
        .and_then(|l| answers(&match_names(l, &stocks, aliases), &stocks));
    let table = BanTable {
        day,
        contracts,
        now,
        before,
        from_ist_secs: lists.from_ist_secs,
    };
    (table, report)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proptest::prelude::*;

    /// IST midnight of 2026-12-24 as IST epoch seconds.
    pub(crate) const DAY_START: i64 = 1_798_070_400;
    pub(crate) const DAY: i64 = DAY_START / SECS_PER_DAY;
    pub(crate) const YMD: u32 = 20_261_224;
    const FNO: ExchangeSegment = ExchangeSegment::NseFno;

    pub(crate) fn row(id: u64, class: &str, under: &str, expiry: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: "NSE".to_owned(),
            c: class.to_owned(),
            e: expiry,
            s: 100_000,
            l: "CE".to_owned(),
            u: under.to_owned(),
            z: 50,
        }
    }

    /// NIFTY option 1, SAIL option 2 and future 3, M&M option 4, GNFC option 5.
    pub(crate) fn rows() -> Vec<ContractRow> {
        vec![
            row(1, "OPTIDX", "NIFTY", 20_261_229),
            row(2, "OPTSTK", "SAIL", 20_261_229),
            row(3, "FUTSTK", "SAIL", 20_261_229),
            row(4, "OPTSTK", "M&M", 20_261_229),
            row(5, "OPTSTK", "GNFC", 20_261_229),
        ]
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A blocking gate holding `banned` (or no list) from the day's start.
    pub(crate) fn gate_with(rows: &[ContractRow], banned: Option<&[&str]>) -> &'static BanGate {
        let list = banned.map(names);
        let lists = ListsInForce {
            now: list.as_deref(),
            before: None,
            from_ist_secs: 0,
        };
        let (table, _) = build_table(DAY, YMD, rows, lists, &BTreeMap::new());
        let gate = default_gate();
        gate.set_blocking(true);
        gate.publish(Arc::new(table));
        gate
    }

    #[test]
    fn test_day_constant_is_the_day_named() {
        assert_eq!(DAY_START % SECS_PER_DAY, 0);
        assert_eq!(
            tickvault_storage::ltt_correction::ist_day_date(DAY).map(|d| d.to_string()),
            Some("2026-12-24".to_owned())
        );
    }

    #[test]
    fn test_refuses_listed_stock_and_never_an_index() {
        let g = gate_with(&rows(), Some(&["SAIL"]));
        let t = DAY_START + 36_000;
        assert_eq!(g.refuses(t, 1, FNO), None, "NIFTY option");
        assert_eq!(g.refuses(t, 2, FNO), Some(BanRefusal::Listed));
        assert_eq!(g.refuses(t, 3, FNO), Some(BanRefusal::Listed), "future");
        assert_eq!(g.refuses(t, 4, FNO), None);
        assert_eq!(g.refuses(t, 99, FNO), Some(BanRefusal::ContractUnknown));
        // The cash share and the index itself are not on an F&O list, even
        // with the same id (I-P1-11).
        for seg in [ExchangeSegment::NseEquity, ExchangeSegment::IdxI] {
            assert_eq!(g.refuses(t, 2, seg), None);
        }
    }

    #[test]
    fn test_refuses_unknown_list_for_stocks_only() {
        let g = gate_with(&rows(), None);
        let t = DAY_START + 36_000;
        assert_eq!(g.refuses(t, 2, FNO), Some(BanRefusal::ListUnknown));
        assert_eq!(g.refuses(t, 1, FNO), None, "an index needs no list");
        // A NIL list is a real answer: nobody is banned.
        let nil = gate_with(&rows(), Some(&[]));
        assert_eq!(nil.refuses(t, 2, FNO), None);
    }

    #[test]
    fn test_set_blocking_is_blocking_off_refuses_nothing_and_empty_refuses_when_on() {
        let g = default_gate();
        let t = DAY_START + 36_000;
        assert!(!g.is_blocking());
        assert_eq!(g.refuses(t, 2, FNO), None);
        g.set_blocking(true);
        assert_eq!(g.refuses(t, 2, FNO), Some(BanRefusal::ContractUnknown));
        assert_eq!(g.refuses(t, 2, ExchangeSegment::NseEquity), None);
    }

    #[test]
    fn test_refuses_never_uses_another_days_list() {
        let g = gate_with(&rows(), Some(&[]));
        for t in [DAY_START - 1, DAY_START + SECS_PER_DAY] {
            assert_eq!(g.refuses(t, 2, FNO), Some(BanRefusal::ContractUnknown));
        }
        assert_eq!(g.refuses(DAY_START + SECS_PER_DAY - 1, 2, FNO), None);
    }

    #[test]
    fn test_publish_mid_day_list_applies_from_the_next_minute() {
        let ten = DAY_START + 36_000;
        assert_eq!(next_minute(ten), ten + 60);
        assert_eq!(next_minute(ten + 59), ten + 60);
        let (old, new) = (names(&[]), names(&["SAIL"]));
        let lists = ListsInForce {
            now: Some(&new),
            before: Some(&old),
            from_ist_secs: next_minute(ten + 7),
        };
        let (table, _) = build_table(DAY, YMD, &rows(), lists, &BTreeMap::new());
        let g = default_gate();
        g.set_blocking(true);
        g.publish(Arc::new(table));
        assert_eq!(g.refuses(ten + 59, 2, FNO), None);
        assert_eq!(g.refuses(ten + 60, 2, FNO), Some(BanRefusal::Listed));
    }

    #[test]
    fn test_match_names_exact_alias_and_unknown() {
        let stocks: HashMap<String, u32> = [("M&M".to_owned(), 0), ("LTM".to_owned(), 1)].into();
        let none = BTreeMap::new();
        let m = match_names(&names(&["m&m", "MM", "LTIM"]), &stocks, &none);
        assert_eq!(m.found, names(&["M&M"]));
        assert_eq!(m.unknown, names(&["MM", "LTIM"]), "never guessed");
        let alias = BTreeMap::from([("ltim".to_owned(), "LTM".to_owned())]);
        let m = match_names(&names(&["LTIM"]), &stocks, &alias);
        assert_eq!((m.found.len(), m.unknown.len()), (1, 0));
        // An alias to a stock that is not there is still unknown.
        let bad = BTreeMap::from([("LTIM".to_owned(), "GONE".to_owned())]);
        assert_eq!(
            match_names(&names(&["LTIM"]), &stocks, &bad).unknown,
            names(&["LTIM"])
        );
    }

    #[test]
    fn test_build_table_one_unknown_name_leaves_no_stock_clear() {
        let g = gate_with(&rows(), Some(&["SAIL", "RENAMED"]));
        let t = DAY_START + 36_000;
        for id in [2, 3, 4, 5] {
            assert_eq!(g.refuses(t, id, FNO), Some(BanRefusal::ListUnknown));
        }
        assert_eq!(g.refuses(t, 1, FNO), None);
    }

    #[test]
    fn test_build_table_skips_expired_rows_and_marks_a_reused_id() {
        let mut r = rows();
        // Id 4 was SAIL's in an expired contract: today it is M&M's.
        r.insert(0, row(4, "OPTSTK", "SAIL", 20_261_223));
        let (_, rep) = build_table(DAY, YMD, &r, ListsInForce::default(), &BTreeMap::new());
        assert_eq!((rep.contracts, rep.stocks, rep.unclear), (5, 3, 0));
        assert_eq!(rep.stock_contracts, 4);
        assert_eq!(rep.names, None);
        // Two LIVE rows disagree: nothing is guessed for that id, in either
        // order, and a third row does not make it clear again.
        r.push(row(5, "OPTSTK", "SAIL", 20_261_229));
        r.push(row(5, "OPTSTK", "SAIL", 20_261_229));
        let g = gate_with(&r, Some(&[]));
        assert_eq!(
            g.refuses(DAY_START, 5, FNO),
            Some(BanRefusal::ContractUnknown)
        );
        assert_eq!(g.refuses(DAY_START, 4, FNO), None);
    }

    /// NSE's list is read against NSE's names only: a BSE spelling neither
    /// makes a banned name "found" nor lets its own contracts count as clear.
    #[test]
    fn test_build_table_bse_names_never_vouch_for_the_nse_list() {
        const BFO: ExchangeSegment = ExchangeSegment::BseFno;
        let bse = |id: u64, class: &str, under: &str| {
            let mut r = row(id, class, under, 20_261_229);
            r.x = "BSE".to_owned();
            r
        };
        let mut r = rows();
        // First in the file, so the order of the rows cannot decide it.
        r.insert(0, bse(2, "OPTSTK", "SAIL"));
        r.insert(0, bse(7, "OPTSTK", "MM"));
        r.push(bse(8, "OPTIDX", "SENSEX"));
        let t = DAY_START + 36_000;
        let g = gate_with(&r, Some(&["SAIL"]));
        assert_eq!(g.refuses(t, 2, BFO), Some(BanRefusal::Listed));
        assert_eq!(g.refuses(t, 7, BFO), Some(BanRefusal::ContractUnknown));
        assert_eq!(g.refuses(t, 8, BFO), None);
        assert_eq!(g.refuses(t, 4, FNO), None);
        let g = gate_with(&r, Some(&["MM"]));
        assert_eq!(g.refuses(t, 4, FNO), Some(BanRefusal::ListUnknown));
    }

    #[test]
    fn test_next_minute_is_the_first_whole_minute_after() {
        assert_eq!(next_minute(0), 60);
        assert_eq!(next_minute(59), 60);
        assert_eq!(next_minute(60), 120);
        assert_eq!(next_minute(-1), 0);
    }

    #[test]
    fn test_runtime_reason_is_as_str_with_the_runtime_prefix() {
        for r in BanRefusal::ALL {
            assert_eq!(r.runtime_reason(), format!("refused:{}", r.as_str()));
        }
    }

    #[test]
    fn test_ist_secs_of_nanos_rounds_down_and_count_refusal_takes_every_reason() {
        assert_eq!(ist_secs_of_nanos(1_999_999_999), 1);
        assert_eq!(ist_secs_of_nanos(-1), -1);
        for r in BanRefusal::ALL {
            count_refusal(r, "chain");
        }
    }

    proptest! {
        /// Any list over any stocks: an index is never refused, a listed
        /// stock always is, an unlisted one only when a name is unknown.
        #[test]
        fn proptest_refuses_matches_the_list(
            owners in proptest::collection::vec(0u8..6, 1..60),
            banned in proptest::collection::btree_set(0u8..8, 0..6),
            secs in 0i64..SECS_PER_DAY,
        ) {
            // Owner 0 is an index; 1..6 are stocks; banned 6 and 7 are names
            // no contract carries.
            let rows: Vec<ContractRow> = owners.iter().enumerate().map(|(i, o)| {
                let class = if *o == 0 { "OPTIDX" } else { "OPTSTK" };
                row(i as u64 + 1, class, &format!("S{o}"), YMD)
            }).collect();
            let list: Vec<String> = banned.iter().filter(|b| **b != 0).map(|b| format!("S{b}")).collect();
            let list: Vec<&str> = list.iter().map(String::as_str).collect();
            let g = gate_with(&rows, Some(&list));
            let unknown = list.iter().any(|n| !owners.iter().any(|o| *o != 0 && format!("S{o}") == *n));
            for (i, o) in owners.iter().enumerate() {
                let got = g.refuses(DAY_START + secs, i as u64 + 1, FNO);
                let want = if *o == 0 {
                    None
                } else if unknown {
                    Some(BanRefusal::ListUnknown)
                } else if banned.contains(o) {
                    Some(BanRefusal::Listed)
                } else {
                    None
                };
                prop_assert_eq!(got, want);
            }
        }
    }
}
