//! The compare itself: this session's contract file against the last one's,
//! and this session's share list against the last one's. Pure: rows in,
//! findings out.
//!
//! # What counts as a change
//!
//! Only contracts whose expiry is still ahead on both days are compared, one
//! expiry at a time, so an expiry that simply ended is not a change and an
//! event that touched only some expiries is still seen.
//!
//! | Seen | Finding |
//! |---|---|
//! | lot moved, strikes moved by the inverse ratio | `split_like` |
//! | lot kept, contracts with the SAME id moved by one amount | `strikes_shifted` |
//! | half or more (at least 8) of the strikes gone, lot kept | `strikes_changed` |
//! | strikes and lot moved, not by one ratio | `strikes_and_lot` |
//! | only the lot moved | `lot_revision` |
//! | same contracts, new ids | `reissued` |
//! | an unexpired id now names another contract | `id_reused` |
//! | a whole expiry gone, or carried over to another date | `expiry_gone`, `expiry_moved` |
//! | new strikes listed, a few dropped | counted, never flagged |
//!
//! The ratio rule is brutex's (`pull::gdfl_lineage::detect`): each old strike
//! is looked for at `strike x old lot / new lot`, within 2 per mille, and an
//! event needs more such pairs than contracts that kept their text.
//!
//! # Where this differs from brutex, and what it cannot see
//!
//! brutex reads traded history and proves a strike shift by the open interest
//! that carries over. A contract file has no open interest, so a shift is
//! proved here only when contracts kept their id; with new ids the finding is
//! `strikes_changed` with no amount. The cause is never claimed: `split_like`
//! is a shape. A relabelling of fewer than half the strikes under new ids
//! reads as strikes added and dropped, and only its counts are kept.
//!
//! Cost: O(contracts), about 136,000 rows a side, a few times a morning on a
//! blocking thread. Nothing here is on the price path.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use tickvault_common::overnight_changes::{Change, ChangeKind};
use tickvault_common::types::ExchangeSegment;

use crate::dhan_contract_universe::ContractRow;

/// The fewest strikes that must vanish before a relabelling is called one
/// (brutex's own bar for a name break).
const MIN_GONE: usize = 8;
/// How far a strike may sit from where the lot ratio puts it (brutex's).
const STRIKE_TOLERANCE_PER_MILLE: i64 = 2;
/// The strike grid, paise.
const STRIKE_GRID_PAISE: i64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Leg {
    Call,
    Put,
    Future,
}

/// What a contract is, without its id and lot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Terms {
    expiry: u32,
    leg: Leg,
    strike: i64,
}

/// One name on one exchange: its contracts, `terms → (id, lot)`.
#[derive(Debug, Default)]
struct Book {
    legs: BTreeMap<Terms, (u64, u32)>,
    /// Rows that repeat an id or a contract of this name.
    repeated: usize,
}

/// One contract file, ready to compare.
#[derive(Debug, Default)]
pub struct Digest {
    /// `(segment, name)`, each with its place in `books`.
    names: BTreeMap<(u8, String), usize>,
    books: Vec<Book>,
    /// Composite key `(id, segment)`, I-P1-11: who the id belongs to.
    ids: HashMap<(u64, u8), (usize, Terms), ahash::RandomState>,
    /// Contracts held.
    pub contracts: usize,
    /// Rows without a usable name, side or exchange.
    pub unusable: usize,
}

/// A stock's name, spelled one way.
#[must_use]
pub fn normalise(name: &str) -> String {
    name.trim().to_ascii_uppercase()
}

/// NSE's dummy names (`011NSETEST`): listed with contracts, never traded.
#[must_use]
pub fn is_test_name(name: &str) -> bool {
    name.trim_end().ends_with("NSETEST")
}

/// The derivatives segment of an exchange word.
#[must_use]
pub fn segment_of(exchange: &str) -> Option<ExchangeSegment> {
    match exchange {
        "NSE" => Some(ExchangeSegment::NseFno),
        "BSE" => Some(ExchangeSegment::BseFno),
        _ => None,
    }
}

fn leg_of(row: &ContractRow) -> Option<Leg> {
    match (row.c.as_str(), row.l.as_str()) {
        ("OPTIDX" | "OPTSTK", "CE") => Some(Leg::Call),
        ("OPTIDX" | "OPTSTK", "PE") => Some(Leg::Put),
        ("FUTIDX" | "FUTSTK", _) => Some(Leg::Future),
        _ => None,
    }
}

/// Reads one contract file, keeping only contracts that expire on or after
/// `from_ymd`: the vendor may give an expired contract's id to a new one, and
/// an expiry that ended overnight is not a change. O(rows).
#[must_use]
pub fn digest(rows: &[ContractRow], from_ymd: u32) -> Digest {
    let mut d = Digest::default();
    for r in rows {
        if r.e < from_ymd || is_test_name(&r.u) {
            continue;
        }
        let name = normalise(&r.u);
        let (Some(segment), Some(leg)) = (segment_of(&r.x), leg_of(r)) else {
            d.unusable += 1;
            continue;
        };
        if name.is_empty() || r.i == 0 {
            d.unusable += 1;
            continue;
        }
        let segment = segment.binary_code();
        let terms = Terms {
            expiry: r.e,
            leg,
            strike: if leg == Leg::Future { 0 } else { r.s },
        };
        let next = d.books.len();
        let at = *d.names.entry((segment, name)).or_insert(next);
        if at == next {
            d.books.push(Book::default());
        }
        let owner = d.ids.insert((r.i, segment), (at, terms));
        let held = d.books[at].legs.insert(terms, (r.i, r.z));
        match (owner, held) {
            (None, None) => d.contracts += 1,
            // The very same row twice says nothing new.
            (Some(o), Some(h)) if o == (at, terms) && h == (r.i, r.z) => {}
            (owner, _) => {
                d.books[at].repeated += 1;
                if let Some((other, _)) = owner.filter(|(o, _)| *o != at) {
                    d.books[other].repeated += 1;
                }
            }
        }
    }
    d
}

/// Whether two digests may be compared at all: a cut or empty vendor file
/// must read as "not checked", never as thousands of vanished contracts.
///
/// # Errors
///
/// Says why not.
pub fn comparable(before: &Digest, today: &Digest) -> Result<(), String> {
    let (b, t) = (before.contracts, today.contracts);
    if b == 0 || t == 0 {
        return Err(format!(
            "no usable contracts in {} file",
            if t == 0 {
                "today's"
            } else {
                "the last session's"
            }
        ));
    }
    if b.saturating_mul(2) < t || t.saturating_mul(2) < b {
        return Err(format!(
            "the two files hold {b} and {t} contracts: one of them is not whole"
        ));
    }
    Ok(())
}

/// What the contract compare found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Findings {
    /// Per name, whatever the exchange.
    pub names: BTreeMap<String, Vec<Change>>,
    pub names_compared: usize,
    pub strikes_added: usize,
    pub strikes_dropped: usize,
}

impl Findings {
    fn add(&mut self, name: &str, change: Change) {
        self.names.entry(name.to_owned()).or_default().push(change);
    }
}

/// Compares two contract files. O(contracts).
#[must_use]
pub fn compare(before: &Digest, today: &Digest) -> Findings {
    let mut out = Findings::default();
    let renames = renames(before, today);
    let taken: HashSet<usize> = renames.values().copied().collect();
    for ((segment, name), &now_at) in &today.names {
        let now = &today.books[now_at];
        if now.repeated > 0 {
            let mut c = Change::new(ChangeKind::DuplicateContract);
            c.contracts = now.repeated;
            out.add(name, c);
        }
        let old_at = before
            .names
            .get(&(*segment, name.clone()))
            .copied()
            .or_else(|| renames.get(&now_at).copied());
        let Some(old_at) = old_at else {
            let mut c = Change::new(ChangeKind::FirstSeen);
            c.contracts = now.legs.len();
            out.add(name, c);
            continue;
        };
        if renames.contains_key(&now_at) {
            let mut c = Change::new(ChangeKind::Renamed);
            c.contracts = now.legs.len();
            c.detail = format!("was {}", name_at(before, old_at));
            out.add(name, c);
        }
        out.names_compared += 1;
        let me = Me {
            at: now_at,
            segment: *segment,
            name,
        };
        compare_name(&before.books[old_at], now, today, me, &mut out);
    }
    for ((segment, name), &at) in &before.names {
        if !today.names.contains_key(&(*segment, name.clone())) && !taken.contains(&at) {
            let mut c = Change::new(ChangeKind::ContractsGone);
            c.contracts = before.books[at].legs.len();
            out.add(name, c);
        }
    }
    out
}

fn name_at(d: &Digest, at: usize) -> &str {
    d.names
        .iter()
        .find(|(_, i)| **i == at)
        .map_or("?", |((_, n), _)| n.as_str())
}

/// Names of today that are a name of the last session under a new word: more
/// than half of the old contracts carry their id over, terms unchanged.
/// `today's place → last session's place`. O(contracts of vanished names).
fn renames(before: &Digest, today: &Digest) -> HashMap<usize, usize> {
    let mut out = HashMap::new();
    for ((segment, name), &old_at) in &before.names {
        if today.names.contains_key(&(*segment, name.clone())) {
            continue;
        }
        let legs = &before.books[old_at].legs;
        let mut votes: BTreeMap<usize, usize> = BTreeMap::new();
        for (terms, (id, _)) in legs {
            if let Some((at, now)) = today.ids.get(&(*id, *segment))
                && now == terms
            {
                *votes.entry(*at).or_default() += 1;
            }
        }
        if let Some((&at, &n)) = votes.iter().max_by_key(|(_, n)| **n)
            && n * 2 > legs.len()
        {
            out.insert(at, old_at);
        }
    }
    out
}

/// One contract of one expiry.
#[derive(Debug, Clone, Copy)]
struct Row {
    leg: Leg,
    strike: i64,
    id: u64,
    lot: u32,
}

fn by_expiry(book: &Book) -> BTreeMap<u32, Vec<Row>> {
    let mut out: BTreeMap<u32, Vec<Row>> = BTreeMap::new();
    for (t, &(id, lot)) in &book.legs {
        out.entry(t.expiry).or_default().push(Row {
            leg: t.leg,
            strike: t.strike,
            id,
            lot,
        });
    }
    out
}

/// The lot of an expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lot {
    One(u32),
    Mixed,
    Unknown,
}

fn lot_of(rows: &[Row]) -> Lot {
    let mut lots = rows.iter().map(|r| r.lot);
    let first = lots.next().unwrap_or(0);
    if rows.iter().any(|r| r.lot == 0) {
        Lot::Unknown
    } else if lots.any(|l| l != first) {
        Lot::Mixed
    } else {
        Lot::One(first)
    }
}

/// The name being compared, as today's file knows it.
#[derive(Debug, Clone, Copy)]
struct Me<'a> {
    at: usize,
    segment: u8,
    name: &'a str,
}

fn compare_name(before: &Book, now: &Book, today: &Digest, me: Me<'_>, out: &mut Findings) {
    let after = by_expiry(now);
    for (expiry, old) in by_expiry(before) {
        // Where every old id went: `None` when it is not in today's file.
        let went = |r: &Row| today.ids.get(&(r.id, me.segment)).copied();
        if let Some(new) = after.get(&expiry) {
            let e = Expiry {
                expiry,
                now_at: me.at,
                old: &old,
                new,
            };
            e.compare(went, me.name, out);
            continue;
        }
        // The whole expiry is gone: carried over to another date, or ended early.
        let mut to: BTreeMap<u32, usize> = BTreeMap::new();
        for r in &old {
            if let Some((at, t)) = went(r)
                && at == me.at
                && (t.leg, t.strike) == (r.leg, r.strike)
            {
                *to.entry(t.expiry).or_default() += 1;
            }
        }
        let moved = to.iter().max_by_key(|(_, n)| **n);
        let mut c = match moved {
            Some((date, n)) if n * 2 > old.len() => {
                let mut c = Change::new(ChangeKind::ExpiryMoved);
                c.detail = format!("now {date}");
                c
            }
            _ => Change::new(ChangeKind::ExpiryGone),
        };
        c.expiry = Some(expiry);
        c.contracts = old.len();
        out.add(me.name, c);
    }
}

/// One expiry both days hold.
struct Expiry<'a> {
    expiry: u32,
    now_at: usize,
    old: &'a [Row],
    new: &'a [Row],
}

impl Expiry<'_> {
    fn compare(
        &self,
        went: impl Fn(&Row) -> Option<(usize, Terms)>,
        name: &str,
        out: &mut Findings,
    ) {
        let change = |kind: ChangeKind, contracts: usize| {
            let mut c = Change::new(kind);
            c.expiry = Some(self.expiry);
            c.contracts = contracts;
            c
        };
        let new_by_text: HashMap<(Leg, i64), &Row> =
            self.new.iter().map(|r| ((r.leg, r.strike), r)).collect();
        let (mut same, mut reissued, mut reused, mut gone) = (0_usize, 0_usize, 0_usize, 0_usize);
        let mut lots_moved = 0_usize;
        let mut moved: Vec<(i64, i64)> = Vec::new();
        for r in self.old {
            match new_by_text.get(&(r.leg, r.strike)) {
                Some(n) => {
                    if r.leg != Leg::Future {
                        same += 1;
                    }
                    reissued += usize::from(n.id != r.id);
                    lots_moved += usize::from(n.lot != r.lot);
                }
                None => gone += usize::from(r.leg != Leg::Future),
            }
            if let Some((at, t)) = went(r) {
                let still_mine = at == self.now_at && (t.expiry, t.leg) == (self.expiry, r.leg);
                if !still_mine {
                    reused += 1;
                } else if t.strike != r.strike {
                    moved.push((r.strike, t.strike));
                }
            }
        }
        let options = self.old.iter().filter(|r| r.leg != Leg::Future).count();
        let new_options = self.new.iter().filter(|r| r.leg != Leg::Future).count();
        out.strikes_added += new_options.saturating_sub(same);
        out.strikes_dropped += gone;

        let (lot_old, lot_new) = (lot_of(self.old), lot_of(self.new));
        let lots = match (lot_old, lot_new) {
            (Lot::One(a), Lot::One(b)) if a != b => Some((a, b)),
            _ => None,
        };
        let relabelled = !moved.is_empty() || (gone >= MIN_GONE && gone * 2 >= options);
        let paired = lots.map_or(0, |(a, b)| self.paired_by_ratio(a, b));
        let strike_kind = if lots.is_some() && paired > same && paired * 2 >= options {
            Some(ChangeKind::SplitLike)
        } else if relabelled && lots.is_some() {
            Some(ChangeKind::StrikesAndLot)
        } else if relabelled && one_shift(&moved) && moved.len() * 2 >= options {
            Some(ChangeKind::StrikesShifted)
        } else if relabelled {
            Some(ChangeKind::StrikesChanged)
        } else {
            None
        };
        if let Some(kind) = strike_kind {
            let mut c = change(kind, options);
            if let Some((a, b)) = lots {
                c.old_lot = Some(a);
                c.new_lot = Some(b);
            }
            if let Some((a, b)) = moved.first() {
                c.old_strike_paise = Some(*a);
                c.new_strike_paise = Some(*b);
            }
            out.add(name, c);
        } else {
            if let Some((a, b)) = lots {
                let mut c = change(ChangeKind::LotRevision, self.new.len());
                c.old_lot = Some(a);
                c.new_lot = Some(b);
                out.add(name, c);
            }
            if reissued > 0 {
                out.add(name, change(ChangeKind::Reissued, reissued));
            }
        }
        if reused > 0 {
            out.add(name, change(ChangeKind::IdReused, reused));
        }
        if lot_new == Lot::Unknown || lot_old == Lot::Unknown {
            out.add(name, change(ChangeKind::LotUnknown, self.new.len()));
        } else if lots.is_none() && lots_moved > 0 {
            out.add(name, change(ChangeKind::MixedLots, lots_moved));
        }
    }

    /// How many old strikes have exactly one new strike where the lot ratio
    /// puts them. O(old x log new).
    fn paired_by_ratio(&self, lot_old: u32, lot_new: u32) -> usize {
        let mut ladders: BTreeMap<Leg, Vec<i64>> = BTreeMap::new();
        for r in self.new.iter().filter(|r| r.leg != Leg::Future) {
            ladders.entry(r.leg).or_default().push(r.strike);
        }
        for l in ladders.values_mut() {
            l.sort_unstable();
        }
        self.old
            .iter()
            .filter(|r| r.leg != Leg::Future)
            .filter(|r| {
                let want = r
                    .strike
                    .saturating_mul(i64::from(lot_old))
                    .checked_div(i64::from(lot_new));
                want.zip(ladders.get(&r.leg))
                    .is_some_and(|(want, ladder)| one_near(ladder, want))
            })
            .count()
    }
}

/// Exactly one strike of a sorted ladder within the tolerance of `want`.
fn one_near(ladder: &[i64], want: i64) -> bool {
    let tolerance =
        (want.saturating_mul(STRIKE_TOLERANCE_PER_MILLE) / 1_000).max(STRIKE_GRID_PAISE);
    let from = ladder.partition_point(|&k| k < want.saturating_sub(tolerance));
    let near = ladder
        .iter()
        .skip(from)
        .take(2)
        .take_while(|&&k| k <= want.saturating_add(tolerance))
        .count();
    near == 1
}

/// Whether every pair moved by the same amount.
fn one_shift(moved: &[(i64, i64)]) -> bool {
    let mut shifts = moved.iter().map(|(a, b)| a.saturating_sub(*b));
    let Some(first) = shifts.next() else {
        return false;
    };
    shifts.all(|s| s == first)
}

/// One cash share of a day's share list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    pub id: u64,
    pub symbol: String,
    pub isin: String,
}

/// What the share compare found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShareFindings {
    pub names: BTreeMap<String, Vec<Change>>,
    /// Ids the last session's list does not hold: nothing to compare with.
    /// Common after an index review, so kept apart from the changes.
    pub first_seen: BTreeSet<u64>,
}

/// Compares two share lists by id, then ISIN, then name. An ISIN missing on
/// either day says nothing: it is never read as a changed one. O(shares).
#[must_use]
pub fn compare_shares(before: &[Share], today: &[Share]) -> ShareFindings {
    // APPROVED: single-segment context — every share here is an NSE_EQ row (read_shares keeps no other).
    let by_id: HashMap<u64, &Share> = before.iter().map(|s| (s.id, s)).collect();
    let by_isin: HashMap<&str, &Share> = before
        .iter()
        .filter(|s| !s.isin.is_empty())
        .map(|s| (s.isin.as_str(), s))
        .collect();
    let by_name: HashMap<&str, &Share> = before.iter().map(|s| (s.symbol.as_str(), s)).collect();
    let mut out = ShareFindings::default();
    for s in today {
        let unknown = |b: &Share| b.isin.is_empty() || s.isin.is_empty();
        let (kind, detail) = match by_id.get(&s.id) {
            Some(b) if b.symbol == s.symbol && (b.isin == s.isin || unknown(b)) => continue,
            Some(b) if b.isin == s.isin || unknown(b) => {
                (ChangeKind::Renamed, format!("was {}", b.symbol))
            }
            Some(b) if b.symbol == s.symbol => (
                ChangeKind::IsinChanged,
                format!("ISIN {} is now {}", b.isin, s.isin),
            ),
            Some(b) => (
                ChangeKind::IdReused,
                format!("id {} was {} ({})", s.id, b.symbol, b.isin),
            ),
            None => {
                if let Some(b) = by_isin.get(s.isin.as_str()) {
                    (
                        ChangeKind::ShareIdChanged,
                        format!("id {} is now {}", b.id, s.id),
                    )
                } else if let Some(b) = by_name.get(s.symbol.as_str()) {
                    if unknown(b) {
                        (
                            ChangeKind::ShareIdChanged,
                            format!("id {} is now {} (ISIN missing)", b.id, s.id),
                        )
                    } else {
                        (
                            ChangeKind::IsinChanged,
                            format!(
                                "ISIN {} (id {}) is now {} (id {})",
                                b.isin, b.id, s.isin, s.id
                            ),
                        )
                    }
                } else {
                    out.first_seen.insert(s.id);
                    continue;
                }
            }
        };
        let mut c = Change::new(kind);
        c.detail = detail;
        out.names.entry(s.symbol.clone()).or_default().push(c);
    }
    out
}

#[cfg(test)]
#[path = "compare_tests.rs"]
mod tests;
