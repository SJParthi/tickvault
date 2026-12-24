//! Did this name change overnight? The answer an order asks for.
//!
//! A split, a relabelled strike list or a new lot size can make this
//! morning's contract a different thing from last night's under the same name
//! or the same id. The daily job ([`job`]) compares the two mornings
//! ([`compare`]); this module holds what it found in a table one read wide.
//! Paper trading only: it never sees a real order.
//!
//! | Asked about | Answer |
//! |---|---|
//! | an index value (not tradable) | allowed |
//! | a contract or share whose name is unchanged, or cleared by a person | allowed |
//! | one whose name changed | [`OvernightRefusal::Changed`] |
//! | one not in today's files, or on a day that was not compared | [`OvernightRefusal::Unchecked`] |
//!
//! Callers ask only for entries. An exit never reaches the gate.
//!
//! A finding is about the NAME: a changed SAIL refuses SAIL shares and every
//! SAIL contract on both exchanges.
//!
//! # Cost
//!
//! Nothing per tick. Per ENTRY order: one flag load while the switch is off;
//! while on, one table load, one hash probe and one array read. O(1), no lock,
//! no allocation. Building a table is O(contracts + shares), on the job's
//! blocking thread.
//!
//! # Honest limits
//!
//! - An order already held when a finding arrives (the price check, just after
//!   the open) is not taken back; it was decided at most the fill window
//!   (60 s by default) earlier.
//! - The offline replay leaves the switch off, so it does not reproduce a live
//!   refusal.

pub mod compare;
pub mod job;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arc_swap::ArcSwapOption;
use tickvault_common::types::ExchangeSegment;

use crate::dhan_contract_universe::ContractRow;
use compare::{Share, is_test_name, normalise, segment_of};

const SECS_PER_DAY: i64 = 86_400;

/// Counter: new paper entries refused, by `reason`. Local `/metrics` only.
pub const ENTRIES_BLOCKED_COUNTER: &str = "tv_overnight_entries_blocked_total";

/// Why a new entry is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OvernightRefusal {
    /// The name is not what it was at the last session.
    Changed,
    /// Nobody can say whether it is: no comparison, or not in today's files.
    Unchecked,
}

impl OvernightRefusal {
    /// Every refusal (metric seeding).
    pub const ALL: [Self; 2] = [Self::Changed, Self::Unchecked];

    /// The reason on the Reject row.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Changed => "overnight_change",
            Self::Unchecked => "overnight_unchecked",
        }
    }
}

/// One name's standing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Clear,
    Changed,
    Unchecked,
}

/// One day's answers. Immutable; swapped as a whole.
#[derive(Debug, Default)]
pub struct OvernightTable {
    /// IST day number (IST seconds / 86,400).
    day: i64,
    /// Composite key `(security_id, segment)`, I-P1-11.
    keys: HashMap<(u64, ExchangeSegment), u32, ahash::RandomState>,
    names: Vec<Standing>,
}

impl OvernightTable {
    fn verdict(&self, key: (u64, ExchangeSegment)) -> Option<OvernightRefusal> {
        let standing = self
            .keys
            .get(&key)
            .and_then(|&i| self.names.get(i as usize).copied());
        match standing {
            Some(Standing::Clear) => None,
            Some(Standing::Changed) => Some(OvernightRefusal::Changed),
            Some(Standing::Unchecked) | None => Some(OvernightRefusal::Unchecked),
        }
    }
}

/// The names a table is built from.
#[derive(Debug, Clone, Copy)]
pub struct Verdicts<'a> {
    /// The two sessions were compared. `false`: only cleared names pass.
    pub compared: bool,
    pub changed: &'a BTreeSet<String>,
    /// Shares the last session's list did not hold.
    pub first_seen: &'a BTreeSet<u64>,
    /// Names a person looked at.
    pub cleared: &'a BTreeSet<String>,
}

/// Builds the day's table. A contract that expired before `day_ymd` is
/// skipped (the vendor can reuse its id). O(rows + shares).
#[must_use]
pub fn build_table(
    day: i64,
    day_ymd: u32,
    rows: &[ContractRow],
    shares: &[Share],
    v: Verdicts<'_>,
) -> OvernightTable {
    let mut t = OvernightTable {
        day,
        ..OvernightTable::default()
    };
    let mut places: BTreeMap<(String, bool), u32> = BTreeMap::new();
    // `unseen` keeps a first-seen share apart from its (compared) contracts.
    let mut place = |t: &mut OvernightTable, name: String, unseen: bool| -> u32 {
        if let Some(&at) = places.get(&(name.clone(), unseen)) {
            return at;
        }
        let standing = if v.cleared.contains(&name) {
            Standing::Clear
        } else if v.changed.contains(&name) {
            Standing::Changed
        } else if !v.compared || unseen {
            Standing::Unchecked
        } else {
            Standing::Clear
        };
        let at = u32::try_from(t.names.len()).unwrap_or(u32::MAX);
        t.names.push(standing);
        places.insert((name, unseen), at);
        at
    };
    let mut twice: Vec<(u64, ExchangeSegment)> = Vec::new();
    for r in rows {
        let Some(segment) = segment_of(&r.x) else {
            continue;
        };
        if r.e < day_ymd || r.i == 0 || is_test_name(&r.u) {
            continue;
        }
        let at = place(&mut t, normalise(&r.u), false);
        // One id under two names: neither can be trusted.
        if t.keys.insert((r.i, segment), at).is_some_and(|b| b != at) {
            twice.push((r.i, segment));
        }
    }
    for s in shares {
        let at = place(&mut t, s.symbol.clone(), v.first_seen.contains(&s.id));
        t.keys.insert((s.id, ExchangeSegment::NseEquity), at);
    }
    for key in twice {
        t.keys.remove(&key);
    }
    t
}

/// The shared gate. Off until [`OvernightGate::set_blocking`].
#[derive(Debug, Default)]
pub struct OvernightGate {
    blocking: AtomicBool,
    table: ArcSwapOption<OvernightTable>,
}

impl OvernightGate {
    /// A gate that refuses nothing.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            blocking: AtomicBool::new(false),
            table: ArcSwapOption::const_empty(),
        }
    }

    /// Turns refusing on or off (`[overnight_check] block_new_entries`), once
    /// at boot, before anything can decide an order.
    pub fn set_blocking(&self, on: bool) {
        self.blocking.store(on, Ordering::Release);
    }

    /// Swaps in the day's table as one whole.
    pub fn publish(&self, table: Arc<OvernightTable>) {
        self.table.store(Some(table));
    }

    /// Why a NEW position in this instrument, decided at `ist_secs` (IST epoch
    /// seconds), is refused; `None` = allowed. Callers must not ask for an
    /// exit. O(1), no allocation, no lock.
    #[inline]
    #[must_use]
    pub fn refuses(
        &self,
        ist_secs: i64,
        security_id: u64,
        segment: ExchangeSegment,
    ) -> Option<OvernightRefusal> {
        if !self.blocking.load(Ordering::Acquire) || segment == ExchangeSegment::IdxI {
            return None;
        }
        match self.table.load().as_deref() {
            Some(t) if t.day == ist_secs.div_euclid(SECS_PER_DAY) => {
                t.verdict((security_id, segment))
            }
            // Nothing for that day (yesterday's table after midnight
            // included): unknown is refused, never yesterday's answer.
            _ => Some(OvernightRefusal::Unchecked),
        }
    }
}

/// The process-wide gate.
pub static GATE: OvernightGate = OvernightGate::new();

/// The gate production code uses: [`GATE`].
#[cfg(not(test))]
#[must_use]
pub(crate) fn default_gate() -> &'static OvernightGate {
    &GATE
}

/// Test build: a fresh private gate per call (leaked, a few bytes each), so
/// one test's findings can never refuse another test's entries.
#[cfg(test)]
#[must_use]
pub(crate) fn default_gate() -> &'static OvernightGate {
    Box::leak(Box::new(OvernightGate::new()))
}

/// Counts one refused entry. Cold: per refused order.
pub fn count_refusal(refusal: OvernightRefusal) {
    metrics::counter!(ENTRIES_BLOCKED_COUNTER, "reason" => refusal.as_str()).increment(1);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proptest::prelude::*;

    /// IST midnight of 2026-12-24 as IST epoch seconds.
    pub(crate) const DAY_START: i64 = 1_798_070_400;
    const DAY: i64 = DAY_START / SECS_PER_DAY;
    const YMD: u32 = 20_261_224;
    const FNO: ExchangeSegment = ExchangeSegment::NseFno;
    const EQ: ExchangeSegment = ExchangeSegment::NseEquity;

    fn row(id: u64, exchange: &str, name: &str, expiry: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: exchange.to_owned(),
            c: "OPTSTK".to_owned(),
            e: expiry,
            s: 10_000,
            l: "CE".to_owned(),
            u: name.to_owned(),
            z: 1,
        }
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    /// A blocking gate over: 1 = NIFTY, 2 = SAIL, 3 = NTPC contracts; shares
    /// 102 = SAIL, 103 = NTPC, 104 = NEWCO (first seen).
    pub(crate) fn gate_with(
        changed: &[&str],
        cleared: &[&str],
        compared: bool,
    ) -> &'static OvernightGate {
        let rows = [
            row(1, "NSE", "NIFTY", YMD),
            row(2, "NSE", "SAIL", YMD),
            row(2, "BSE", "SAIL", YMD),
            row(3, "NSE", " ntpc", YMD),
            row(9, "NSE", "NTPC", YMD - 1),
        ];
        let share = |id: u64, s: &str| Share {
            id,
            symbol: s.to_owned(),
            isin: String::new(),
        };
        let shares = [share(102, "SAIL"), share(103, "NTPC"), share(104, "NEWCO")];
        let v = Verdicts {
            compared,
            changed: &set(changed),
            first_seen: &BTreeSet::from([104]),
            cleared: &set(cleared),
        };
        let g = default_gate();
        g.set_blocking(true);
        g.publish(Arc::new(build_table(DAY, YMD, &rows, &shares, v)));
        g
    }

    #[test]
    fn test_refuses_a_changed_name_everywhere_and_nothing_else() {
        let g = gate_with(&["SAIL"], &[], true);
        let at = DAY_START + 34_000;
        let changed = Some(OvernightRefusal::Changed);
        assert_eq!(g.refuses(at, 2, FNO), changed);
        assert_eq!(g.refuses(at, 2, ExchangeSegment::BseFno), changed);
        assert_eq!(g.refuses(at, 102, EQ), changed);
        assert_eq!(g.refuses(at, 1, FNO), None);
        assert_eq!(g.refuses(at, 3, FNO), None);
        assert_eq!(g.refuses(at, 103, EQ), None);
        // Not in today's files, expired, first seen: unchecked.
        for (id, s) in [
            (9, FNO),
            (77, FNO),
            (104, EQ),
            (3, ExchangeSegment::McxComm),
        ] {
            assert_eq!(
                g.refuses(at, id, s),
                Some(OvernightRefusal::Unchecked),
                "{id}"
            );
        }
        assert_eq!(g.refuses(at, 13, ExchangeSegment::IdxI), None);
    }

    #[test]
    fn test_set_blocking_off_refuses_nothing_and_a_day_without_a_table_refuses_all() {
        let g = gate_with(&["SAIL"], &[], true);
        g.set_blocking(false);
        assert_eq!(g.refuses(DAY_START, 2, FNO), None);
        g.set_blocking(true);
        // Midnight on either side of the day.
        for t in [DAY_START - 1, DAY_START + SECS_PER_DAY] {
            assert_eq!(g.refuses(t, 3, FNO), Some(OvernightRefusal::Unchecked));
        }
        let empty = default_gate();
        empty.set_blocking(true);
        assert_eq!(
            empty.refuses(DAY_START, 3, FNO),
            Some(OvernightRefusal::Unchecked)
        );
    }

    #[test]
    fn test_build_table_not_compared_passes_only_cleared_names() {
        let g = gate_with(&["SAIL"], &["SAIL", "NEWCO"], false);
        let at = DAY_START + 1;
        assert_eq!(g.refuses(at, 2, FNO), None);
        assert_eq!(g.refuses(at, 102, EQ), None);
        assert_eq!(g.refuses(at, 104, EQ), None);
        assert_eq!(g.refuses(at, 1, FNO), Some(OvernightRefusal::Unchecked));
    }

    #[test]
    fn test_build_table_an_id_under_two_names_is_unchecked() {
        let rows = [row(5, "NSE", "A", YMD), row(5, "NSE", "B", YMD)];
        let none = BTreeSet::new();
        let v = Verdicts {
            compared: true,
            changed: &none,
            first_seen: &BTreeSet::new(),
            cleared: &none,
        };
        let t = build_table(DAY, YMD, &rows, &[], v);
        assert_eq!(t.verdict((5, FNO)), Some(OvernightRefusal::Unchecked));
    }

    #[test]
    fn test_publish_and_count_refusal_reasons_are_distinct() {
        let g = gate_with(&[], &[], true);
        assert_eq!(g.refuses(DAY_START, 2, FNO), None);
        g.publish(Arc::new(OvernightTable::default()));
        assert_eq!(
            g.refuses(DAY_START, 2, FNO),
            Some(OvernightRefusal::Unchecked)
        );
        let [a, b] = OvernightRefusal::ALL;
        assert_ne!(a.as_str(), b.as_str());
        count_refusal(a);
    }

    proptest! {
        /// Whatever the time, id and segment, the gate answers; an index value
        /// is never refused and an unknown id never allowed.
        #[test]
        fn proptest_refuses_unknown_is_never_allowed(t in any::<i64>(), id in 200_u64.., code in 0_u8..9) {
            let g = gate_with(&["SAIL"], &[], true);
            if let Some(s) = ExchangeSegment::from_byte(code) {
                let got = g.refuses(t, id, s);
                prop_assert_eq!(got.is_none(), s == ExchangeSegment::IdxI);
            }
        }
    }
}
