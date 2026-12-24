//! Random tests of the three pieces that would pick depth contracts the next
//! time the depth sockets are switched on: the morning seed
//! (`apply_depth_seed`), the fixed 20-level day set (`build_static_depth20`,
//! `not_yet_held`, `assign_by_room`) and the 200-level morning pick
//! (`stock_option_boot_set`).
//!
//! A passing run means no counterexample was found among the cases tried.

use std::collections::{HashMap, HashSet};

use proptest::collection::vec;
use proptest::prelude::*;

use tickvault_app::depth_rebalance::{MoverRow, stock_option_boot_set};
use tickvault_app::depth_seed::{DepthSeed, SeedContract, apply_depth_seed, leg_code};
use tickvault_app::depth20_static::{assign_by_room, build_static_depth20, not_yet_held};
use tickvault_app::dhan_contract_universe::ContractRow;
use tickvault_app::dhan_depth_universe::{
    DEPTH_20_MAX_INSTRUMENTS, DEPTH_200_TOTAL_SOCKETS, DepthCandidate, DepthSelection,
};
use tickvault_common::types::ExchangeSegment;
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;

type Key = (u64, ExchangeSegment);

fn key(i: &SubscribeInstrument) -> Key {
    (i.security_id, i.segment)
}

fn keys(list: &[SubscribeInstrument]) -> Vec<Key> {
    list.iter().map(key).collect()
}

fn unique(list: &[SubscribeInstrument]) -> bool {
    list.iter().map(key).collect::<HashSet<_>>().len() == list.len()
}

fn fno(security_id: u64) -> SubscribeInstrument {
    SubscribeInstrument {
        security_id,
        segment: ExchangeSegment::NseFno,
    }
}

/// Few ids and two segments, so the same number in both is common (I-P1-11).
fn any_instruments(max: usize) -> impl Strategy<Value = Vec<SubscribeInstrument>> {
    vec(
        (
            1_u64..40,
            prop_oneof![
                Just(ExchangeSegment::NseEquity),
                Just(ExchangeSegment::NseFno)
            ],
        )
            .prop_map(|(security_id, segment)| SubscribeInstrument {
                security_id,
                segment,
            }),
        0..max,
    )
}

// ---------------------------------------------------------------------------
// The morning seed
// ---------------------------------------------------------------------------

const TODAY: u32 = 20_260_908;

/// A day's contract file: few ids, so BSE and NSE rows, index and stock
/// options, futures and expired contracts often share one, in any order.
fn any_rows() -> impl Strategy<Value = Vec<ContractRow>> {
    vec(
        (
            1_u64..30,
            prop_oneof![4 => Just("NSE"), 2 => Just("BSE")],
            prop_oneof![5 => Just("OPTSTK"), 1 => Just("OPTIDX"), 1 => Just("FUTSTK")],
            prop_oneof![1 => Just(20_260_907_u32), 1 => Just(TODAY), 4 => Just(20_260_925_u32)],
            prop_oneof![Just(100_000_i64), Just(105_000_i64)],
            prop_oneof![3 => Just("CE"), 3 => Just("PE"), 1 => Just("")],
        )
            .prop_map(|(i, x, c, e, s, l)| ContractRow {
                i,
                x: x.to_owned(),
                c: c.to_owned(),
                e,
                s,
                l: l.to_owned(),
                u: "RELIANCE".to_owned(),
                z: 250,
            }),
        0..60,
    )
}

/// Seed rows: some stamped with an identity, some with none, some on another
/// segment.
fn any_seed(max: usize) -> impl Strategy<Value = Vec<SeedContract>> {
    vec(
        (
            1_u64..35,
            prop_oneof![6 => Just(ExchangeSegment::NseFno), 1 => Just(ExchangeSegment::BseFno)],
            prop_oneof![
                2 => Just((0_u32, 0_i64, 0_u8)),
                3 => Just((20_260_925_u32, 100_000_i64, leg_code("CE"))),
                1 => Just((TODAY, 105_000_i64, leg_code("PE"))),
            ],
        )
            .prop_map(|(i, segment, (e, s, l))| SeedContract {
                i,
                g: segment.binary_code(),
                e,
                s,
                l,
            }),
        0..max,
    )
}

/// The row that names an NSE contract today: the first NSE row with the id.
fn nse_row(rows: &[ContractRow], id: u64) -> Option<&ContractRow> {
    rows.iter().find(|r| r.i == id && r.x == "NSE")
}

/// Whether one seed row should be dialled, written from the rule and not from
/// the code: NSE, a live stock-option leg, and the same contract as yesterday
/// when yesterday's identity is known.
fn should_dial(rows: &[ContractRow], seed: &SeedContract) -> bool {
    nse_row(rows, seed.i).is_some_and(|r| {
        seed.g == ExchangeSegment::NseFno.binary_code()
            && r.c == "OPTSTK"
            && (r.l == "CE" || r.l == "PE")
            && r.e >= TODAY
            && (seed.e == 0 || (seed.e, seed.s, seed.l) == (r.e, r.s, leg_code(&r.l)))
    })
}

fn check_seeded_pool(
    rows: &[ContractRow],
    seed: &[SeedContract],
    applied: usize,
    dialled: &[SubscribeInstrument],
    dial: &[SubscribeInstrument],
    budget: usize,
) -> Result<(), TestCaseError> {
    let mut want: Vec<Key> = Vec::new();
    for row in seed.iter().filter(|s| should_dial(rows, s)) {
        let k = key(&fno(row.i));
        if !want.contains(&k) {
            want.push(k);
        }
    }
    want.truncate(budget);
    prop_assert_eq!(applied, want.len());
    prop_assert!(dialled.len() <= budget, "over the budget");
    if want.is_empty() {
        prop_assert_eq!(keys(dialled), keys(dial), "no seed: the dial stands");
        return Ok(());
    }
    prop_assert!(unique(dialled), "a contract is dialled twice");
    let (seeded, rest) = dialled.split_at(want.len());
    prop_assert_eq!(keys(seeded), want, "seed first");
    // Whatever follows the seed is the dial's own choice.
    let dial: HashSet<Key> = dial.iter().map(key).collect();
    prop_assert!(rest.iter().all(|i| dial.contains(&key(i))));
    Ok(())
}

// ---------------------------------------------------------------------------
// The 200-level morning pick
// ---------------------------------------------------------------------------

const NAMES: [&str; 8] = ["A", "B", "C", "D", "E", "F", "G", "NIFTY"];

/// (company, strike step, leg, expiry, spot, is an index option, id is good)
type RawCandidate = (usize, i64, bool, i64, f64, bool, bool);

fn any_candidates() -> impl Strategy<Value = Vec<DepthCandidate>> {
    let raw = (
        0..NAMES.len(),
        0_i64..4,
        any::<bool>(),
        prop_oneof![4 => Just(1_i64), 1 => Just(2_i64)],
        prop_oneof![5 => Just(1_010.0_f64), 1 => Just(1_060.0), 1 => Just(f64::NAN)],
        prop_oneof![5 => Just(false), 1 => Just(true)],
        prop_oneof![9 => Just(true), 1 => Just(false)],
    );
    vec(raw, 0..80).prop_map(|list: Vec<RawCandidate>| {
        list.into_iter()
            .enumerate()
            .map(
                |(n, (name, step, call, expiry_micros, spot, is_index_option, good))| {
                    // One id is one contract; a bad id is zero.
                    let id = i64::try_from(n).expect("small") + 1_000;
                    DepthCandidate {
                        underlying: NAMES[name].to_owned(),
                        contract_security_id: if good { id } else { 0 },
                        expiry_micros,
                        strike: 1_000.0 + 20.0 * step as f64,
                        spot,
                        leg: if call { "CE" } else { "PE" }.to_owned(),
                        is_index_option,
                    }
                },
            )
            .collect()
    })
}

fn any_movers() -> impl Strategy<Value = Vec<MoverRow>> {
    vec(
        (
            1_u64..50,
            0..NAMES.len() + 1,
            prop_oneof![4 => -20.0_f64..20.0, 1 => Just(0.0), 1 => Just(f64::NAN)],
        )
            .prop_map(|(security_id, name, pct_change)| MoverRow {
                security_id,
                segment: ExchangeSegment::NseEquity,
                symbol: NAMES.get(name).copied().unwrap_or("NOT_FNO").to_owned(),
                pct_change,
            }),
        0..30,
    )
}

proptest! {
    /// Never an expired, non-NSE or non-stock-option contract, never twice,
    /// never over the budget; and a good contract is never lost to another
    /// row that shares its number.
    #[test]
    fn proptest_apply_depth_seed_dials_exactly_the_live_nse_stock_options(
        rows in any_rows(),
        seed_200 in any_seed(12),
        seed_20 in any_seed(80),
        dial_200 in vec((25_u64..40).prop_map(fno), 0..=DEPTH_200_TOTAL_SOCKETS),
        dial_20 in vec((20_u64..90).prop_map(fno), 0..60),
    ) {
        let seed = DepthSeed {
            date_ist: "2026-09-07".to_owned(),
            depth_200: seed_200,
            depth_20: seed_20,
        };
        let mut selection = DepthSelection {
            depth_200: dial_200.clone(),
            depth_20: dial_20.clone(),
            ..DepthSelection::default()
        };
        let applied = apply_depth_seed(&mut selection, &seed, &rows, TODAY);
        check_seeded_pool(
            &rows, &seed.depth_200, applied.depth_200.applied,
            &selection.depth_200, &dial_200, DEPTH_200_TOTAL_SOCKETS,
        )?;
        check_seeded_pool(
            &rows, &seed.depth_20, applied.depth_20.applied,
            &selection.depth_20, &dial_20, DEPTH_20_MAX_INSTRUMENTS,
        )?;
    }

    /// Spots first in their own order, then index legs, each once, up to the
    /// budget and no further.
    #[test]
    fn proptest_build_static_depth20_is_spots_first_unique_and_capped(
        spots in any_instruments(60),
        index in any_instruments(40),
        budget in 0_usize..90,
    ) {
        let set = build_static_depth20(&spots, &index, budget);
        prop_assert!(unique(&set));
        let mut want: Vec<Key> = Vec::new();
        for k in keys(&spots).into_iter().chain(keys(&index)) {
            if !want.contains(&k) {
                want.push(k);
            }
        }
        want.truncate(budget);
        prop_assert_eq!(keys(&set), want);
    }

    /// Exactly the wanted ones no connection holds, in the wanted order.
    #[test]
    fn proptest_not_yet_held_splits_wanted_and_loses_none(
        wanted in any_instruments(60),
        held in any_instruments(60),
    ) {
        let held: HashSet<Key> = held.iter().map(key).collect();
        let left = not_yet_held(&wanted, &held);
        prop_assert!(left.iter().all(|i| !held.contains(&key(i))));
        let already = wanted.iter().filter(|i| held.contains(&key(i))).count();
        prop_assert_eq!(left.len() + already, wanted.len());
        let mut rest = wanted.iter();
        prop_assert!(left.iter().all(|i| rest.any(|w| w == i)), "order changed");
    }

    /// No socket past its room, nothing lost, nothing twice: the chunks joined
    /// with the unplaced tail are the input.
    #[test]
    fn proptest_assign_by_room_never_overfills_and_accounts_for_every_item(
        rooms in vec(prop_oneof![1 => Just(0_usize), 4 => 0_usize..60], 0..7),
        items in any_instruments(260),
    ) {
        let (chunks, unplaced) = assign_by_room(&rooms, &items);
        let mut sockets = HashSet::new();
        for (socket, chunk) in &chunks {
            prop_assert!(sockets.insert(*socket), "one chunk a socket");
            prop_assert!(!chunk.is_empty() && chunk.len() <= rooms[*socket]);
        }
        let placed: Vec<SubscribeInstrument> =
            chunks.iter().flat_map(|(_, c)| c.iter().copied()).collect();
        prop_assert_eq!(placed.len() + unplaced, items.len());
        prop_assert_eq!(&placed[..], &items[..placed.len()]);
        // Nothing waits while a socket has room.
        prop_assert_eq!(placed.len(), items.len().min(rooms.iter().sum()));
    }

    /// Only stock options, one per company, never over the budget, and a new
    /// pick is never a contract, or a company, that already has a socket.
    #[test]
    fn proptest_stock_option_boot_set_picks_one_free_stock_option_per_company(
        candidates in any_candidates(),
        movers in any_movers(),
        budget in 0_usize..7,
        held_picks in vec(any::<prop::sample::Index>(), 0..4),
        ghost in any::<bool>(),
    ) {
        let stock: HashMap<u64, &DepthCandidate> = candidates
            .iter()
            .filter(|c| !c.is_index_option && c.contract_security_id > 0)
            .map(|c| (c.contract_security_id.unsigned_abs(), c))
            .collect();
        let mut held: HashSet<u64> = HashSet::new();
        if !candidates.is_empty() {
            for pick in held_picks.iter().take(budget) {
                let id = pick.get(&candidates).contract_security_id.unsigned_abs();
                if stock.contains_key(&id) {
                    held.insert(id);
                }
            }
        }
        // A held contract today's file no longer names still fills a socket.
        if ghost && held.len() < budget {
            held.insert(999_999);
        }
        let held_keys: HashSet<(u64, u8)> = held
            .iter()
            .map(|id| (*id, ExchangeSegment::NseFno.binary_code()))
            .collect();

        let set = stock_option_boot_set(&movers, &candidates, budget, &held_keys);
        prop_assert!(unique(&set));
        prop_assert!(set.iter().all(|i| i.segment == ExchangeSegment::NseFno
            && stock.contains_key(&i.security_id)));
        let (kept, new): (Vec<&SubscribeInstrument>, Vec<&SubscribeInstrument>) =
            set.iter().partition(|i| held.contains(&i.security_id));
        prop_assert!(new.len() + held.len() <= budget, "over the budget");
        let named = held.iter().filter(|id| stock.contains_key(*id)).count();
        prop_assert_eq!(kept.len(), if budget == 0 { 0 } else { named });
        let mut companies: HashSet<&str> = kept
            .iter()
            .map(|i| stock[&i.security_id].underlying.as_str())
            .collect();
        for pick in new {
            let company = stock[&pick.security_id].underlying.as_str();
            prop_assert!(companies.insert(company), "{} has two sockets", company);
        }
    }
}
