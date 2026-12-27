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
use std::sync::Arc;

use chrono::NaiveDate;
use tickvault_common::contract_clock::DerivativeKind;
use tickvault_common::moneyness::OptionLeg;
use tickvault_common::types::OptionType;
use tickvault_trading::brutex_host::contract_sheet::{ContractFacts, ContractKind, ContractLookup};
use tickvault_trading::brutex_host::strike_rule::{ListedLeg, StrikeLadder};

use super::ContractKey;
use super::tap::holds_options;
use crate::contract_facts::ContractFactsDay;
use crate::contract_underlying_map::contract_label;
use crate::expiry_scope_check::ymd_of;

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

const fn kind_of(kind: ContractKind) -> DerivativeKind {
    match kind {
        ContractKind::IndexOption | ContractKind::IndexFuture => DerivativeKind::Index,
        ContractKind::StockOption | ContractKind::StockFuture => DerivativeKind::Stock,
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
        .filter(|key| holds_options(key.1))
        .collect();
    let mut owners: HashMap<GroupId<'_>, Option<ContractKey>> = HashMap::new();
    let mut unplaced = 0;
    for key in &watched {
        match facts.lookup(key.0, key.1) {
            ContractLookup::Known(f) if f.option.is_some() => {
                let held = owners.entry(group_id(f)).or_default();
                if held.is_none() {
                    *held = owner(*key);
                }
            }
            // Known futures share NSE_FNO / BSE_FNO with options; they belong
            // outside the option chain and are never "unplaced".
            ContractLookup::Known(_) => {}
            _ => unplaced += 1,
        }
    }
    let mut listed: HashMap<GroupId<'_>, Vec<(&ContractFacts, OptionLeg)>> =
        HashMap::with_capacity(owners.len());
    for f in facts.known_contracts() {
        if let Some(leg) = leg_of(f)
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
}
