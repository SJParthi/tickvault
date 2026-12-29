//! Properties of the selector that picks the ~24,000 contracts the main feed
//! subscribes.
//!
//! # Why this surface
//!
//! `select_contract_universe` is the operator's 2026-08-15 and 2026-08-21
//! scope in code: NIFTY and BANKNIFTY full current-expiry chains, every
//! futures expiry, and stock options at the money plus or minus twenty-five
//! on each side. Roughly twenty-two thousand of the ~24,600 subscribed
//! instruments come out of the stock-option window alone, and the whole set
//! has to fit five connections at five thousand each — `plan_pool` refuses
//! the WHOLE pool when it does not, so an overshoot here costs the session
//! its main feed rather than costing the excess.
//!
//! It is also a function whose reporting has already been wrong in the
//! dangerous direction: it printed `atm_window = 25` beside
//! `stock_options = 0`, a number describing a window applied to nothing.
//!
//! # The honest limit
//!
//! A passing run means no counterexample was found among the cases tried. The
//! input space is infinite; these widen the search rather than closing it.

use proptest::prelude::*;
use std::collections::{BTreeSet, HashMap};

use tickvault_app::dhan_contract_universe::{
    BSE_OPTION_INDEX_UNDERLYINGS, FULL_CHAIN_INDEX_UNDERLYINGS, MAX_EXPIRIES_PER_FUTURE_UNDERLYING,
    authorized_equity_index_option_segment, contract_verdict_reasons, future_segment,
    select_contract_universe,
};
use tickvault_common::constants::STOCK_OPTION_ATM_STRIKES_EACH_SIDE;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::{InstrumentClass, MasterRow, OptionLeg};

/// Two NSE full-chain index underlyings and three NSE stocks that take the
/// ATM window.
const UNDERLYINGS: [&str; 5] = ["NIFTY", "BANKNIFTY", "RELIANCE", "TCS", "INFY"];

/// All authorized index-option underlyings across NSE (`NIFTY`, `BANKNIFTY`)
/// and BSE (`SENSEX`, Wave 52 Quote 72).
const ALL_INDEX_OPTION_UNDERLYINGS: [&str; 3] = ["NIFTY", "BANKNIFTY", "SENSEX"];

/// Full underlying pool for `master()` and `spots()`: NSE indices, BSE SENSEX,
/// and three NSE stocks.
const ALL_UNDERLYINGS: [&str; 6] = ["NIFTY", "BANKNIFTY", "SENSEX", "RELIANCE", "TCS", "INFY"];

/// 26 August 2026, packed `YYYYMMDD` — the master's own encoding, where
/// numeric and calendar order coincide.
#[expect(
    clippy::inconsistent_digit_grouping,
    reason = "YYYY_MM_DD reads as a date"
)]
const TODAY: u32 = 2026_08_26;

fn base_paise(u: &str) -> i64 {
    match u {
        "NIFTY" => 2_440_000,
        "BANKNIFTY" => 5_750_000,
        "SENSEX" => 8_000_000,
        "RELIANCE" => 140_000,
        "TCS" => 310_000,
        _ => 150_000,
    }
}

/// A master built the way the real one is shaped: several expiries per
/// underlying, a ladder of strikes on each, both legs, plus futures, across
/// NSE and BSE SENSEX.
fn master() -> impl Strategy<Value = Vec<MasterRow>> {
    (
        prop::collection::vec(0_usize..ALL_UNDERLYINGS.len(), 1..=ALL_UNDERLYINGS.len()),
        1_usize..40,
        prop::collection::vec(0_u32..3, 1..4),
    )
        .prop_map(|(picked, strikes_each_side, expiry_offsets)| {
            let mut rows = Vec::new();
            let mut id = 1_u64;
            let mut seen: BTreeSet<usize> = BTreeSet::new();
            for u in picked {
                if !seen.insert(u) {
                    continue;
                }
                let underlying = ALL_UNDERLYINGS[u];
                let base = base_paise(underlying);
                let is_bse = BSE_OPTION_INDEX_UNDERLYINGS.contains(&underlying);
                let exch = if is_bse { "BSE" } else { "NSE" };
                let is_index = ALL_INDEX_OPTION_UNDERLYINGS.contains(&underlying);
                for off in &expiry_offsets {
                    // Expiries within the same month, so YYYYMMDD ordering is
                    // plain integer ordering and the nearest is unambiguous.
                    let expiry = TODAY + off;
                    let step = base / 100;
                    for k in -(strikes_each_side as i64)..=(strikes_each_side as i64) {
                        let strike = base + k * step.max(1);
                        for leg in [OptionLeg::Call, OptionLeg::Put] {
                            rows.push(row_on_exch(
                                id,
                                exch,
                                if is_index {
                                    InstrumentClass::IndexOption
                                } else {
                                    InstrumentClass::StockOption
                                },
                                underlying,
                                expiry,
                                strike,
                                leg,
                            ));
                            id += 1;
                        }
                    }
                    rows.push(row_on_exch(
                        id,
                        exch,
                        if is_index {
                            InstrumentClass::IndexFuture
                        } else {
                            InstrumentClass::StockFuture
                        },
                        underlying,
                        expiry,
                        0,
                        OptionLeg::None,
                    ));
                    id += 1;
                }
            }
            rows
        })
}

/// Spot prices for a subset of the underlyings, so the no-price path — the
/// pre-open shape, and the mid-session unreachable-source shape — is a normal
/// generated case rather than an afterthought.
fn spots() -> impl Strategy<Value = HashMap<String, i64>> {
    prop::collection::vec(
        (0_usize..ALL_UNDERLYINGS.len(), 0_u8..3),
        0..=ALL_UNDERLYINGS.len(),
    )
    .prop_map(|picks| {
        let mut out = HashMap::new();
        for (u, kind) in picks {
            let underlying = ALL_UNDERLYINGS[u];
            let price = match kind {
                // A real price, a zero, and a negative: the last two must be
                // refused rather than used to centre a window.
                0 => base_paise(underlying),
                1 => 0,
                _ => -1,
            };
            out.insert(underlying.to_owned(), price);
        }
        out
    })
}

proptest! {
    /// THE CAPACITY CEILING IS NEVER EXCEEDED.
    ///
    /// `plan_pool` refuses the WHOLE main-feed pool when the set does not fit
    /// five connections, so an overshoot here does not cost the excess — it
    /// costs the session its price feed.
    #[test]
    fn the_selection_never_exceeds_the_capacity_it_was_given(
        rows in master(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let got = select_contract_universe(&rows, &spot, TODAY, capacity);
        prop_assert!(
            got.instruments.len() <= capacity,
            "{} instruments for a capacity of {capacity}",
            got.instruments.len()
        );
    }

    /// NOTHING IS INVENTED, AND NOTHING IS SUBSCRIBED TWICE.
    ///
    /// An id the master never listed is a well-formed subscribe that returns
    /// silence forever; a duplicate is what Dhan answers with 804 — Fatal,
    /// and the connection is gone for the session.
    #[test]
    fn every_instrument_is_from_the_master_and_appears_once(
        rows in master(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let offered: BTreeSet<u64> = rows.iter().map(|r| r.security_id).collect();
        let got = select_contract_universe(&rows, &spot, TODAY, capacity);
        let mut seen: BTreeSet<(u64, u8)> = BTreeSet::new();
        for inst in &got.instruments {
            prop_assert!(offered.contains(&inst.security_id), "invented {inst:?}");
            prop_assert!(
                seen.insert((inst.security_id, inst.segment as u8)),
                "{inst:?} selected twice"
            );
        }
    }

    /// CURRENT EXPIRY ONLY, FOR OPTIONS.
    ///
    /// Options take the current expiry and nothing else — the operator's rule,
    /// and the difference between a liquid book and a dead one. Futures take
    /// every expiry by the same rule, so this asks only about options.
    #[test]
    fn no_option_from_a_later_expiry_is_ever_selected(
        rows in master(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let got = select_contract_universe(&rows, &spot, TODAY, capacity);
        let chosen: BTreeSet<u64> = got.instruments.iter().map(|i| i.security_id).collect();
        for r in &rows {
            if !r.class.is_option() || !chosen.contains(&r.security_id) {
                continue;
            }
            // A stock rolls to the next expiry on its own expiry day and falls
            // back to today's only when no later one exists (owner,
            // 2026-12-24). An index keeps today's. Every expiry here carries
            // at least 6 legs, so none is a stub.
            let is_index = r.class == InstrumentClass::IndexOption;
            let nearest = rows
                .iter()
                .filter(|o| {
                    o.class.is_option()
                        && o.underlying_symbol == r.underlying_symbol
                        && o.expiry_ymd >= TODAY
                })
                .map(|o| o.expiry_ymd)
                .min_by_key(|e| (!is_index && *e == TODAY, *e));
            prop_assert_eq!(
                Some(r.expiry_ymd),
                nearest,
                "{} chose a far expiry",
                r.underlying_symbol
            );
        }
    }

    /// THE WINDOW IS NEVER WIDER THAN THE OPERATOR ASKED FOR.
    ///
    /// Twenty-five each side is a ceiling, not a target. It may shrink when
    /// the envelope is tight — that is the design — but it may never widen,
    /// because the instruments beyond it were never authorised.
    #[test]
    fn the_atm_window_never_exceeds_the_authorised_twenty_five(
        rows in master(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let got = select_contract_universe(&rows, &spot, TODAY, capacity);
        prop_assert!(got.atm_window_used <= STOCK_OPTION_ATM_STRIKES_EACH_SIDE);
    }

    /// THE REPORTED WINDOW DESCRIBES SOMETHING THAT HAPPENED.
    ///
    /// This function once printed `atm_window = 25` beside
    /// `stock_options = 0` — a number describing a window applied to nothing,
    /// which reads as a healthy selection to anyone watching the boot line.
    ///
    /// CORRECTED 2026-08-26. The first version of this property asserted that
    /// a window of ZERO always means nothing was applied, and demanded a
    /// reason of "no_room" or "no_ladders". That is what the field's own doc
    /// said, and both were wrong: `fit_atm_window` returns `Some(0)` when the
    /// at-the-money strike itself fits and nothing wider does, and the caller
    /// then subscribes BOTH LEGS of the money for every ladder. A window of 0
    /// with reason "applied" is a SUCCESS, and the doc has been corrected to
    /// say so.
    ///
    /// The claim is therefore restated in the form that is actually true, and
    /// it is STRONGER than the original: "applied" must mean stock options
    /// were taken, at ANY width including zero. The old version left the
    /// window-0 case entirely unchecked — which is the case hardest to read
    /// correctly from a boot line, and the one where a false success would go
    /// unnoticed longest.
    ///
    /// The counterexample proptest persisted for this is checked in: one
    /// stock, three strikes, one future, capacity 3 — room for the future and
    /// the ATM pair and nothing more.
    #[test]
    fn a_reported_window_is_never_a_window_applied_to_nothing(
        rows in master(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let got = select_contract_universe(&rows, &spot, TODAY, capacity);
        match got.atm_window_reason {
            "applied" => prop_assert!(
                got.stock_options > 0,
                "reason 'applied' with window {} but {} stock options — a window \
                 applied to nothing",
                got.atm_window_used,
                got.stock_options
            ),
            "no_room" | "no_ladders" => {
                prop_assert_eq!(
                    got.atm_window_used, 0,
                    "a failure reason must carry a zero width"
                );
                prop_assert_eq!(
                    got.stock_options, 0,
                    "reason {:?} but {} stock options were taken",
                    got.atm_window_reason,
                    got.stock_options
                );
            }
            other => prop_assert!(false, "unknown atm_window_reason {:?}", other),
        }
    }

    /// AN UNPRICED UNDERLYING GETS NO OPTIONS.
    ///
    /// The window is centred on spot. With no usable price there is nothing to
    /// centre on, and a window centred on a guess subscribes the wrong strikes
    /// and reads as a quiet book. Futures are unaffected — they need no spot.
    #[test]
    fn a_stock_with_no_usable_price_contributes_no_options(
        rows in master(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let got = select_contract_universe(&rows, &spot, TODAY, capacity);
        let chosen: BTreeSet<u64> = got.instruments.iter().map(|i| i.security_id).collect();
        for r in &rows {
            if r.class != InstrumentClass::StockOption || !chosen.contains(&r.security_id) {
                continue;
            }
            let priced = spot
                .get(&r.underlying_symbol)
                .copied()
                .is_some_and(|p| p > 0);
            prop_assert!(priced, "{} options chosen with no usable spot", r.underlying_symbol);
        }
    }

    /// BOTH LEGS OR NEITHER, for the stock-option window.
    ///
    /// A strike inside the window contributes its call AND its put. Half a
    /// strike is a book whose other side nobody is reading, and every
    /// cross-leg quantity computed from it is wrong rather than missing.
    #[test]
    fn a_windowed_strike_contributes_both_of_its_legs(
        rows in master(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let got = select_contract_universe(&rows, &spot, TODAY, capacity);
        let chosen: BTreeSet<u64> = got.instruments.iter().map(|i| i.security_id).collect();
        // Group the chosen stock-option rows by (underlying, expiry, strike).
        let mut by_strike: HashMap<(&str, u32, i64), (bool, bool)> = HashMap::new();
        for r in &rows {
            if r.class != InstrumentClass::StockOption || !chosen.contains(&r.security_id) {
                continue;
            }
            let slot = by_strike
                .entry((r.underlying_symbol.as_str(), r.expiry_ymd, r.strike_paise))
                .or_insert((false, false));
            match r.option_leg {
                OptionLeg::Call => slot.0 = true,
                OptionLeg::Put => slot.1 = true,
                OptionLeg::None => {}
            }
        }
        for (k, (ce, pe)) in by_strike {
            prop_assert!(ce && pe, "{k:?} selected as a half strike");
        }
    }

    /// DETERMINISTIC. The same master and the same prices select the same
    /// contracts twice.
    ///
    /// The bucketing is done with `HashMap`s, whose iteration order is not
    /// stable between runs of one process. Anything that leaks that order into
    /// the chosen set would change the subscription on identical input.
    #[test]
    fn the_same_master_selects_the_same_contracts_twice(
        rows in master(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let a = select_contract_universe(&rows, &spot, TODAY, capacity);
        let b = select_contract_universe(&rows, &spot, TODAY, capacity);
        prop_assert_eq!(
            a.instruments.iter().map(|i| (i.security_id, i.segment as u8)).collect::<Vec<_>>(),
            b.instruments.iter().map(|i| (i.security_id, i.segment as u8)).collect::<Vec<_>>()
        );
        prop_assert_eq!(a.atm_window_used, b.atm_window_used);
    }

    /// ORDER-INDEPENDENT. Reversing the master rows cannot change WHICH
    /// contracts are chosen.
    ///
    /// A master is a file, and a file's row order is not a contract. A
    /// selection that depends on it would change the subscription on a day the
    /// vendor merely re-sorted the export.
    #[test]
    fn reversing_the_master_does_not_change_the_chosen_set(
        rows in master(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let forward = select_contract_universe(&rows, &spot, TODAY, capacity);
        let reversed: Vec<MasterRow> = rows.iter().rev().cloned().collect();
        let backward = select_contract_universe(&reversed, &spot, TODAY, capacity);
        prop_assert_eq!(
            forward.instruments.iter().map(|i| (i.security_id, i.segment as u8)).collect::<BTreeSet<_>>(),
            backward.instruments.iter().map(|i| (i.security_id, i.segment as u8)).collect::<BTreeSet<_>>()
        );
    }

    /// A LOST INDEX CHAIN IS ALWAYS NAMED.
    ///
    /// Whatever else the file holds, and whatever room there is, a file
    /// without NIFTY's, BANKNIFTY's, or BSE SENSEX's options gives the reason
    /// and the name, and a file with all three gives neither.
    #[test]
    fn dropping_either_index_chain_always_gives_the_reason(
        rows in master(),
        spot in spots(),
        capacity in 0_usize..3000,
        which in 0_usize..ALL_INDEX_OPTION_UNDERLYINGS.len(),
    ) {
        let gone = ALL_INDEX_OPTION_UNDERLYINGS[which];
        let left: Vec<MasterRow> = rows
            .iter()
            .filter(|r| !(r.class == InstrumentClass::IndexOption && r.underlying_symbol == gone))
            .cloned()
            .collect();
        let got = select_contract_universe(&left, &spot, TODAY, capacity);
        prop_assert!(got.missing_index_chains.contains(&gone));
        prop_assert!(contract_verdict_reasons(&got).contains(&"missing_index_chain"));

        let as_it_came = select_contract_universe(&rows, &spot, TODAY, capacity);
        let listed = |index: &str| {
            rows.iter()
                .any(|r| r.class == InstrumentClass::IndexOption && r.underlying_symbol == index)
        };
        for index in ALL_INDEX_OPTION_UNDERLYINGS {
            prop_assert_eq!(
                as_it_came.missing_index_chains.contains(&index),
                !listed(index),
                "{}", index
            );
        }
        prop_assert_eq!(
            contract_verdict_reasons(&as_it_came).contains(&"missing_index_chain"),
            ALL_INDEX_OPTION_UNDERLYINGS.into_iter().any(|index| !listed(index))
        );
    }

    /// Never panics. A generated ladder, saturating paise arithmetic, an
    /// envelope that can be zero, and four interacting buckets.
    #[test]
    fn it_never_panics(rows in master(), spot in spots(), capacity in 0_usize..3000) {
        let _ = select_contract_universe(&rows, &spot, TODAY, capacity);
    }
}

fn row_on_exch(
    security_id: u64,
    exch_id: &str,
    class: InstrumentClass,
    underlying: &str,
    expiry_ymd: u32,
    strike_paise: i64,
    leg: OptionLeg,
) -> MasterRow {
    MasterRow {
        security_id,
        isin: String::new(),
        symbol_name: format!("{underlying}-{security_id}"),
        exch_id: exch_id.to_owned(),
        segment: "D".to_owned(),
        series: String::new(),
        class,
        expiry_ymd,
        strike_paise,
        option_leg: leg,
        underlying_symbol: underlying.to_owned(),
        lot_size: 0,
    }
}

/// Wave 46 master generator: NSE index & stock futures/options, BSE SENSEX
/// index futures (authorized on `BSE_FNO`), unauthorized BSE rows (options and
/// non-SENSEX futures), and expiries spanning before, on, and after `TODAY`.
fn master_with_futures_and_sensex() -> impl Strategy<Value = Vec<MasterRow>> {
    (
        prop::collection::vec(0_usize..UNDERLYINGS.len(), 1..6),
        1_i64..15,
        prop::collection::vec(-2_i32..=3_i32, 1..6),
        prop::collection::vec(-2_i32..=3_i32, 1..6),
    )
        .prop_map(
            |(picked, strikes_each_side, expiry_deltas, sensex_deltas)| {
                let mut rows = Vec::new();
                let mut id = 1_u64;
                let nse_deltas: BTreeSet<i32> = expiry_deltas.into_iter().collect();
                let bse_deltas: BTreeSet<i32> = sensex_deltas.into_iter().collect();

                let mut seen: BTreeSet<usize> = BTreeSet::new();
                for u in picked {
                    if !seen.insert(u) {
                        continue;
                    }
                    let underlying = UNDERLYINGS[u];
                    let base = base_paise(underlying);
                    let is_index = FULL_CHAIN_INDEX_UNDERLYINGS.contains(&underlying);
                    for &delta in &nse_deltas {
                        let expiry = TODAY.checked_add_signed(delta).unwrap_or(TODAY);
                        let step = base / 100;
                        for k in -strikes_each_side..=strikes_each_side {
                            let strike = base + k * step.max(1);
                            for leg in [OptionLeg::Call, OptionLeg::Put] {
                                rows.push(row_on_exch(
                                    id,
                                    "NSE",
                                    if is_index {
                                        InstrumentClass::IndexOption
                                    } else {
                                        InstrumentClass::StockOption
                                    },
                                    underlying,
                                    expiry,
                                    strike,
                                    leg,
                                ));
                                id += 1;
                            }
                        }
                        rows.push(row_on_exch(
                            id,
                            "NSE",
                            if is_index {
                                InstrumentClass::IndexFuture
                            } else {
                                InstrumentClass::StockFuture
                            },
                            underlying,
                            expiry,
                            0,
                            OptionLeg::None,
                        ));
                        id += 1;
                    }
                }

                for &delta in &bse_deltas {
                    let expiry = TODAY.checked_add_signed(delta).unwrap_or(TODAY);
                    // Authorized BSE SENSEX index future (`BSE_FNO`, Tier 0).
                    rows.push(row_on_exch(
                        id,
                        "BSE",
                        InstrumentClass::IndexFuture,
                        "SENSEX",
                        expiry,
                        0,
                        OptionLeg::None,
                    ));
                    id += 1;
                    // Authorized BSE SENSEX index option ladder (`BSE_FNO`, Tier 2,
                    // nearest weekly ATM ±25, 10 legs >= MIN_LEGS_FOR_A_REAL_EXPIRY).
                    for k in -2_i64..=2 {
                        for leg in [OptionLeg::Call, OptionLeg::Put] {
                            rows.push(row_on_exch(
                                id,
                                "BSE",
                                InstrumentClass::IndexOption,
                                "SENSEX",
                                expiry,
                                8_000_000 + k * 50_000,
                                leg,
                            ));
                            id += 1;
                        }
                    }
                    // Unauthorized BSE options — BANKEX, SENSEX50, and BSE OPTSTK must stay refused.
                    for (cls, sym, strike) in [
                        (InstrumentClass::IndexOption, "BANKEX", 5_500_000),
                        (InstrumentClass::IndexOption, "SENSEX50", 2_500_000),
                        (InstrumentClass::StockOption, "RELIANCE", 140_000),
                    ] {
                        for leg in [OptionLeg::Call, OptionLeg::Put] {
                            rows.push(row_on_exch(id, "BSE", cls, sym, expiry, strike, leg));
                            id += 1;
                        }
                    }
                    // Unauthorized BSE non-SENSEX futures — must stay refused.
                    for (cls, sym) in [
                        (InstrumentClass::IndexFuture, "BANKEX"),
                        (InstrumentClass::IndexFuture, "SENSEX50"),
                        (InstrumentClass::StockFuture, "RELIANCE"),
                    ] {
                        rows.push(row_on_exch(id, "BSE", cls, sym, expiry, 0, OptionLeg::None));
                        id += 1;
                    }
                }
                rows
            },
        )
}

proptest! {
    /// WAVE 46 ORDER-INDEPENDENCE: reversing the master rows produces the exact
    /// same `ContractSelection::instruments` vector (including BSE SENSEX and
    /// NSE futures) and identical per-class counts.
    #[test]
    fn futures_order_independence_reversing_master_keeps_identical_instruments(
        rows in master_with_futures_and_sensex(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let forward = select_contract_universe(&rows, &spot, TODAY, capacity);
        let reversed: Vec<MasterRow> = rows.iter().rev().cloned().collect();
        let backward = select_contract_universe(&reversed, &spot, TODAY, capacity);
        prop_assert_eq!(forward.instruments, backward.instruments);
        prop_assert_eq!(forward.index_futures, backward.index_futures);
        prop_assert_eq!(forward.stock_futures, backward.stock_futures);
        prop_assert_eq!(forward.index_options, backward.index_options);
        prop_assert_eq!(forward.stock_options, backward.stock_options);
    }

    /// WAVE 46 / WAVE 52 PRIORITY TIER INVARIANT: every `IndexFuture` (Tier 0,
    /// both `NseFno` and `BseFno` SENSEX) precedes every `StockFuture` (Tier 1),
    /// which precedes every `IndexOption` (Tier 2, NSE NIFTY/BANKNIFTY + BSE
    /// SENSEX nearest weekly), which precedes every `StockOption` (Tier 3) in
    /// `selection.instruments`, while BANKEX, SENSEX50, and BSE OPTSTK are never
    /// selected.
    #[test]
    fn priority_tier_invariant_all_futures_including_bse_sensex_precede_options(
        rows in master_with_futures_and_sensex(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let mut tier_of: HashMap<(u64, u8), u8> = HashMap::new();
        for r in &rows {
            if r.class.is_future()
                && let Some(seg) = future_segment(r.class, &r.exch_id, &r.underlying_symbol)
            {
                let tier = if r.class == InstrumentClass::IndexFuture { 0 } else { 1 };
                tier_of.insert((r.security_id, seg.binary_code()), tier);
            } else if r.class.is_option()
                && let Some(seg) = authorized_equity_index_option_segment(
                    r.class,
                    &r.exch_id,
                    &r.underlying_symbol,
                )
            {
                let tier = if r.class == InstrumentClass::IndexOption { 2 } else { 3 };
                tier_of.insert((r.security_id, seg.binary_code()), tier);
            }
        }

        let got = select_contract_universe(&rows, &spot, TODAY, capacity);
        prop_assert_eq!(
            got.instruments.len(),
            got.index_futures + got.stock_futures + got.index_options + got.stock_options
        );

        let mut prev_key: Option<(u8, u8, u64)> = None;
        let tier2_start = got.index_futures + got.stock_futures;
        let tier2_end = tier2_start + got.index_options;
        for (idx, inst) in got.instruments.iter().enumerate() {
            let tier = tier_of
                .get(&(inst.security_id, inst.segment.binary_code()))
                .copied();
            prop_assert!(tier.is_some(), "unauthorized instrument selected: {inst:?}");
            let Some(tier) = tier else {
                continue;
            };
            let key = (tier, inst.segment.binary_code(), inst.security_id);
            if let Some(prev) = prev_key {
                prop_assert!(
                    prev < key,
                    "instruments not in strict tiered order at index {idx}: prev={prev:?} next={key:?}"
                );
            }
            if inst.segment == ExchangeSegment::BseFno {
                prop_assert!(
                    tier == 0 || tier == 2,
                    "only BSE SENSEX index futures (tier 0) or SENSEX index options (tier 2) may use BseFno; got tier {tier} for {inst:?}"
                );
                if tier == 0 {
                    prop_assert!(
                        idx < got.index_futures,
                        "BSE SENSEX future at {idx} fell past index_futures ({})",
                        got.index_futures
                    );
                } else {
                    prop_assert!(
                        (tier2_start..tier2_end).contains(&idx),
                        "BSE SENSEX option at {idx} fell outside index_options ({tier2_start}..{tier2_end})"
                    );
                }
            }
            prev_key = Some(key);
        }
    }

    /// WAVE 46 OPTION 2 EXPIRY INVARIANT: `expiry_ymd >= today_ymd` futures
    /// stay live through expiry day (admitted whenever capacity fits),
    /// `expiry_ymd < today_ymd` rows are always refused, unauthorized BSE
    /// rows (BANKEX, SENSEX50, BSE OPTSTK/FUTSTK) are never selected, and
    /// `capacity` is never exceeded.
    #[test]
    fn option2_futures_expiry_invariant_admits_today_and_refuses_past_within_capacity(
        rows in master_with_futures_and_sensex(),
        spot in spots(),
        capacity in 0_usize..3000,
    ) {
        let got = select_contract_universe(&rows, &spot, TODAY, capacity);
        prop_assert!(got.instruments.len() <= capacity);

        let chosen: BTreeSet<(u64, u8)> = got
            .instruments
            .iter()
            .map(|i| (i.security_id, i.segment.binary_code()))
            .collect();
        let live_auth_futures = rows
            .iter()
            .filter(|r| {
                r.class.is_future()
                    && r.expiry_ymd >= TODAY
                    && future_segment(r.class, &r.exch_id, &r.underlying_symbol).is_some()
            })
            .count();
        let expired_count = rows.iter().filter(|r| r.expiry_ymd < TODAY).count();
        prop_assert_eq!(got.refused_expired, expired_count);

        for r in &rows {
            if r.expiry_ymd < TODAY {
                prop_assert!(
                    !chosen.contains(&(r.security_id, ExchangeSegment::NseFno.binary_code()))
                        && !chosen.contains(&(r.security_id, ExchangeSegment::BseFno.binary_code())),
                    "expired row {} (expiry {}) was selected on {TODAY}",
                    r.security_id,
                    r.expiry_ymd
                );
                continue;
            }
            if r.class.is_future() {
                match future_segment(r.class, &r.exch_id, &r.underlying_symbol) {
                    Some(seg) if capacity >= live_auth_futures => {
                        prop_assert!(
                            chosen.contains(&(r.security_id, seg.binary_code())),
                            "live authorized future {} ({} {}, expiry {}) missing with capacity {capacity} >= {live_auth_futures}",
                            r.security_id,
                            r.exch_id,
                            r.underlying_symbol,
                            r.expiry_ymd
                        );
                    }
                    Some(_) => {}
                    None => {
                        prop_assert!(
                            !chosen.contains(&(r.security_id, ExchangeSegment::NseFno.binary_code()))
                                && !chosen
                                    .contains(&(r.security_id, ExchangeSegment::BseFno.binary_code())),
                            "unauthorized future {} ({} {}) was selected",
                            r.security_id,
                            r.exch_id,
                            r.underlying_symbol
                        );
                    }
                }
            } else if r.class.is_option()
                && authorized_equity_index_option_segment(
                    r.class,
                    &r.exch_id,
                    &r.underlying_symbol,
                )
                .is_none()
            {
                prop_assert!(
                    !chosen.contains(&(r.security_id, ExchangeSegment::NseFno.binary_code()))
                        && !chosen.contains(&(r.security_id, ExchangeSegment::BseFno.binary_code())),
                    "unauthorized option {} ({} {} {:?}) was selected",
                    r.security_id,
                    r.exch_id,
                    r.underlying_symbol,
                    r.class
                );
            }
        }
    }
}

/// Ten valid ascending `YYYYMMDD` dates around `TODAY` (`2026_08_26`): 2 expired
/// dates plus 8 live dates so extreme-permutation proptests regularly exceed
/// `MAX_EXPIRIES_PER_FUTURE_UNDERLYING = 6`.
#[expect(
    clippy::inconsistent_digit_grouping,
    reason = "YYYY_MM_DD reads as a date"
)]
const EXTREME_EXPIRIES: [u32; 10] = [
    2026_08_24, // expired (-2d)
    2026_08_25, // expired (-1d)
    2026_08_26, // TODAY (live #1)
    2026_08_27, // live #2
    2026_09_24, // live #3
    2026_10_29, // live #4
    2026_11_26, // live #5
    2026_12_31, // live #6
    2027_01_28, // live #7 (exceeds MAX_EXPIRIES_PER_FUTURE_UNDERLYING)
    2027_02_25, // live #8 (exceeds MAX_EXPIRIES_PER_FUTURE_UNDERLYING)
];

/// Deterministic SplitMix64 Fisher-Yates shuffle for order-independence proofs
/// across arbitrary input row permutations. Pure, O(n), panic-free.
fn deterministic_shuffle<T>(items: &mut [T], mut seed: u64) {
    for i in (1..items.len()).rev() {
        seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let bound = u64::try_from(i + 1).unwrap_or(1);
        let j = usize::try_from(z % bound).unwrap_or(0);
        items.swap(i, j);
    }
}

/// Hostile Wave 46 master generator (RedTeam-2 L1):
/// - up to 8 live expiries + 2 expired expiries per NSE underlying and BSE SENSEX
///   (exercising `MAX_EXPIRIES_PER_FUTURE_UNDERLYING = 6`),
/// - same-class and cross-class duplicate/conflicting IDs (including reused IDs
///   shared across live/expired futures and options, and cross-segment collisions),
/// - `security_id == 0` and `expiry_ymd == 0` sentinel rows,
/// - mixed-case `NSETEST` rows (`"011NseTest"`, `"nsetest"`, `"NsEtEsT"`),
/// - control-char and whitespace-only underlyings,
/// - unauthorized BSE options (full 8-leg chain), BSE `BANKEX`/`SENSEX50`/`FUTSTK`, and MCX rows.
fn extreme_futures_and_sensex_master() -> impl Strategy<Value = Vec<MasterRow>> {
    let mask_strategy = || {
        prop_oneof![
            4 => 1_u16..1024_u16,
            1 => Just(0b11_1111_1111_u16),
        ]
    };
    (
        prop::collection::vec(0_usize..UNDERLYINGS.len(), 1..=UNDERLYINGS.len()),
        2_i64..=4_i64,
        mask_strategy(),
        mask_strategy(),
        (
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
        ),
    )
        .prop_map(
            |(
                picked,
                strikes_each_side,
                nse_mask,
                sensex_mask,
                (
                    inject_same_class_dups,
                    inject_cross_class_dups,
                    inject_zero_sentinels,
                    inject_mixed_nsetest,
                    inject_control_chars,
                ),
            )| {
                let mut rows = Vec::new();
                let mut id = 100_u64;
                let mut seen: BTreeSet<usize> = BTreeSet::new();
                let mut first_live_idx_fut: Option<(u64, &'static str, u32)> = None;
                let mut first_live_stk_fut: Option<(u64, &'static str, u32)> = None;
                let mut first_live_idx_opt: Option<(u64, &'static str, u32)> = None;
                let mut first_live_sensex_fut: Option<(u64, u32)> = None;

                for u in picked {
                    if !seen.insert(u) {
                        continue;
                    }
                    let underlying = UNDERLYINGS[u];
                    let base = base_paise(underlying);
                    let is_index = FULL_CHAIN_INDEX_UNDERLYINGS.contains(&underlying);
                    let mut opt_expiries_emitted = 0_usize;

                    for (bit, &expiry) in EXTREME_EXPIRIES.iter().enumerate() {
                        if (nse_mask & (1_u16 << bit)) == 0 {
                            continue;
                        }
                        let fut_id = id;
                        id += 1;
                        rows.push(row_on_exch(
                            fut_id,
                            "NSE",
                            if is_index {
                                InstrumentClass::IndexFuture
                            } else {
                                InstrumentClass::StockFuture
                            },
                            underlying,
                            expiry,
                            0,
                            OptionLeg::None,
                        ));
                        if expiry >= TODAY {
                            if is_index && first_live_idx_fut.is_none() {
                                first_live_idx_fut = Some((fut_id, underlying, expiry));
                            } else if !is_index && first_live_stk_fut.is_none() {
                                first_live_stk_fut = Some((fut_id, underlying, expiry));
                            }
                        }

                        // Emit option ladders on the first 4 selected expiries to keep
                        // proptest runtime fast while covering expired + multi-live chains.
                        if opt_expiries_emitted < 4 {
                            opt_expiries_emitted += 1;
                            let step = (base / 100).max(1);
                            for k in -strikes_each_side..=strikes_each_side {
                                let strike = base + k * step;
                                for leg in [OptionLeg::Call, OptionLeg::Put] {
                                    let opt_id = id;
                                    id += 1;
                                    rows.push(row_on_exch(
                                        opt_id,
                                        "NSE",
                                        if is_index {
                                            InstrumentClass::IndexOption
                                        } else {
                                            InstrumentClass::StockOption
                                        },
                                        underlying,
                                        expiry,
                                        strike,
                                        leg,
                                    ));
                                    if is_index && expiry >= TODAY && first_live_idx_opt.is_none() {
                                        first_live_idx_opt = Some((opt_id, underlying, expiry));
                                    }
                                }
                            }
                        }
                    }
                }

                // BSE SENSEX index futures (up to 8 live expiries + 2 expired) + unauthorized BSE/MCX.
                for (bit, &expiry) in EXTREME_EXPIRIES.iter().enumerate() {
                    if (sensex_mask & (1_u16 << bit)) == 0 {
                        continue;
                    }
                    let sensex_id = id;
                    id += 1;
                    rows.push(row_on_exch(
                        sensex_id,
                        "BSE",
                        InstrumentClass::IndexFuture,
                        "SENSEX",
                        expiry,
                        0,
                        OptionLeg::None,
                    ));
                    if expiry >= TODAY && first_live_sensex_fut.is_none() {
                        first_live_sensex_fut = Some((sensex_id, expiry));
                    }

                    // Unauthorized BSE non-SENSEX futures & BSE stock future.
                    for (cls, sym) in [
                        (InstrumentClass::IndexFuture, "BANKEX"),
                        (InstrumentClass::IndexFuture, "SENSEX50"),
                        (InstrumentClass::StockFuture, "RELIANCE"),
                    ] {
                        rows.push(row_on_exch(id, "BSE", cls, sym, expiry, 0, OptionLeg::None));
                        id += 1;
                    }
                }

                // Authorized 8-leg BSE SENSEX OPTIDX chain on TODAY (nearest weekly) and
                // EXTREME_EXPIRIES[3] (far weekly, must stay excluded), plus unauthorized
                // 8-leg BSE BANKEX OPTIDX, SENSEX50 OPTIDX, and BSE RELIANCE OPTSTK chains.
                for expiry in [TODAY, EXTREME_EXPIRIES[3]] {
                    for k in 0_i64..4 {
                        for leg in [OptionLeg::Call, OptionLeg::Put] {
                            rows.push(row_on_exch(
                                id,
                                "BSE",
                                InstrumentClass::IndexOption,
                                "SENSEX",
                                expiry,
                                7_900_000 + k * 50_000,
                                leg,
                            ));
                            id += 1;
                        }
                    }
                }
                for (cls, sym, base_strike) in [
                    (InstrumentClass::IndexOption, "BANKEX", 5_500_000_i64),
                    (InstrumentClass::IndexOption, "SENSEX50", 2_500_000_i64),
                    (InstrumentClass::StockOption, "RELIANCE", 140_000_i64),
                ] {
                    for k in 0_i64..4 {
                        for leg in [OptionLeg::Call, OptionLeg::Put] {
                            rows.push(row_on_exch(
                                id,
                                "BSE",
                                cls,
                                sym,
                                TODAY,
                                base_strike + k * 5_000,
                                leg,
                            ));
                            id += 1;
                        }
                    }
                }
                rows.push(row_on_exch(
                    id,
                    "MCX",
                    InstrumentClass::StockFuture,
                    "CRUDEOIL",
                    TODAY,
                    0,
                    OptionLeg::None,
                ));
                id += 1;

                // Same-class exact & conflicting future IDs + cross-segment composite collision.
                if inject_same_class_dups {
                    if let Some((fid, u, exp)) = first_live_idx_fut {
                        let other_idx = if u == "NIFTY" { "BANKNIFTY" } else { "NIFTY" };
                        rows.push(row_on_exch(
                            fid,
                            "NSE",
                            InstrumentClass::IndexFuture,
                            u,
                            exp,
                            0,
                            OptionLeg::None,
                        ));
                        rows.push(row_on_exch(
                            fid,
                            "NSE",
                            InstrumentClass::IndexFuture,
                            u,
                            EXTREME_EXPIRIES[9],
                            0,
                            OptionLeg::None,
                        ));
                        rows.push(row_on_exch(
                            fid,
                            "NSE",
                            InstrumentClass::IndexFuture,
                            other_idx,
                            exp,
                            0,
                            OptionLeg::None,
                        ));
                        rows.push(row_on_exch(
                            fid,
                            "NSE",
                            InstrumentClass::IndexFuture,
                            u,
                            EXTREME_EXPIRIES[0],
                            0,
                            OptionLeg::None,
                        ));
                    }
                    if let Some((sid, exp)) = first_live_sensex_fut {
                        rows.push(row_on_exch(
                            sid,
                            "BSE",
                            InstrumentClass::IndexFuture,
                            "SENSEX",
                            exp,
                            0,
                            OptionLeg::None,
                        ));
                        rows.push(row_on_exch(
                            sid,
                            "BSE",
                            InstrumentClass::IndexFuture,
                            "SENSEX",
                            EXTREME_EXPIRIES[9],
                            0,
                            OptionLeg::None,
                        ));
                        // Distinct composite key: same security_id on NSE_FNO vs BSE_FNO.
                        rows.push(row_on_exch(
                            sid,
                            "NSE",
                            InstrumentClass::IndexFuture,
                            "NIFTY",
                            exp,
                            0,
                            OptionLeg::None,
                        ));
                    }
                }

                // Cross-class duplicate/conflicting IDs (live/expired futures <-> options).
                if inject_cross_class_dups {
                    let cross_fut_id = id;
                    id += 1;
                    // Live Tier 0 IndexFuture + Live Tier 1 StockFuture sharing (id, NseFno).
                    rows.push(row_on_exch(
                        cross_fut_id,
                        "NSE",
                        InstrumentClass::IndexFuture,
                        "NIFTY",
                        TODAY,
                        0,
                        OptionLeg::None,
                    ));
                    rows.push(row_on_exch(
                        cross_fut_id,
                        "NSE",
                        InstrumentClass::StockFuture,
                        "RELIANCE",
                        TODAY,
                        0,
                        OptionLeg::None,
                    ));

                    // Live StockFuture sharing ID with an expired option.
                    if let Some((sfid, _, _)) = first_live_stk_fut {
                        rows.push(row_on_exch(
                            sfid,
                            "NSE",
                            InstrumentClass::StockOption,
                            "RELIANCE",
                            EXTREME_EXPIRIES[0],
                            140_000,
                            OptionLeg::Call,
                        ));
                    }

                    // Live IndexOption sharing ID with an expired future AND another live future.
                    if let Some((oid, u, exp)) = first_live_idx_opt {
                        rows.push(row_on_exch(
                            oid,
                            "NSE",
                            InstrumentClass::IndexFuture,
                            u,
                            EXTREME_EXPIRIES[0],
                            0,
                            OptionLeg::None,
                        ));
                        // Second live future colliding with live IndexOption -> Tier 0 wins.
                        rows.push(row_on_exch(
                            oid + 1,
                            "NSE",
                            InstrumentClass::IndexFuture,
                            u,
                            exp,
                            0,
                            OptionLeg::None,
                        ));
                    }
                }

                // Zero security_id and zero expiry_ymd sentinels across classes & exchanges.
                if inject_zero_sentinels {
                    for (exch, cls, u) in [
                        ("NSE", InstrumentClass::IndexFuture, "NIFTY"),
                        ("NSE", InstrumentClass::StockFuture, "RELIANCE"),
                        ("BSE", InstrumentClass::IndexFuture, "SENSEX"),
                        ("NSE", InstrumentClass::IndexOption, "NIFTY"),
                        ("NSE", InstrumentClass::StockOption, "RELIANCE"),
                    ] {
                        let strike = if cls.is_option() { 140_000 } else { 0 };
                        let leg = if cls.is_option() {
                            OptionLeg::Call
                        } else {
                            OptionLeg::None
                        };
                        rows.push(row_on_exch(0, exch, cls, u, TODAY, strike, leg));
                        rows.push(row_on_exch(id, exch, cls, u, 0, strike, leg));
                        id += 1;
                    }
                }

                // Mixed-case NSETEST vendor dummy rows (must never be admitted).
                if inject_mixed_nsetest {
                    for (cls, sym) in [
                        (InstrumentClass::StockFuture, "011NseTest"),
                        (InstrumentClass::IndexFuture, "011NseTest"),
                        (InstrumentClass::StockFuture, "nsetest"),
                        (InstrumentClass::IndexFuture, "nsetest"),
                        (InstrumentClass::StockFuture, "NsEtEsT99"),
                        (InstrumentClass::StockFuture, "011NSETEST"),
                    ] {
                        rows.push(row_on_exch(id, "NSE", cls, sym, TODAY, 0, OptionLeg::None));
                        id += 1;
                    }
                }

                // Control-char and whitespace-only underlyings.
                if inject_control_chars {
                    for (exch, cls, sym) in [
                        ("NSE", InstrumentClass::StockFuture, "\t\n\r "),
                        ("BSE", InstrumentClass::IndexFuture, "SENSEX\x1f"),
                        ("NSE", InstrumentClass::StockFuture, "REL\x00IANCE"),
                        ("NSE", InstrumentClass::IndexFuture, "NIFTY\nFAKE"),
                        ("NSE", InstrumentClass::StockFuture, "\x07BAD\x1b"),
                    ] {
                        rows.push(row_on_exch(id, exch, cls, sym, TODAY, 0, OptionLeg::None));
                        id += 1;
                    }
                }

                rows
            },
        )
}

proptest! {
    /// WAVE 46 EXTREME-PERMUTATION INVARIANT (RedTeam-2 L1):
    /// Across up to 8 live expiries per underlying, same-class/cross-class
    /// duplicate IDs, zero-ID/zero-expiry sentinels, mixed-case `NSETEST`,
    /// control-char underlyings, unauthorized BSE/MCX rows, and arbitrary
    /// shuffled input orders:
    /// (a) ZERO expired, zero-ID, zero-expiry, or case-insensitive `NSETEST`
    ///     rows are ever admitted;
    /// (b) per-`(segment, underlying)` admitted future expiries never exceed
    ///     `MAX_EXPIRIES_PER_FUTURE_UNDERLYING` (6);
    /// (c) `instruments.len() == index_futures + stock_futures + index_options + stock_options <= capacity`;
    /// (d) ordering is strictly tiered and byte-identical across reversed and
    ///     arbitrarily shuffled input rows.
    #[test]
    fn wave46_extreme_permutations_cap_refusals_tiering_and_shuffle_determinism(
        rows in extreme_futures_and_sensex_master(),
        spot in spots(),
        capacity in 0_usize..2500,
        shuffle_seed in any::<u64>(),
    ) {
        let forward = select_contract_universe(&rows, &spot, TODAY, capacity);

        // (d) Determinism across reversed AND arbitrarily shuffled input rows.
        let reversed: Vec<MasterRow> = rows.iter().rev().cloned().collect();
        let backward = select_contract_universe(&reversed, &spot, TODAY, capacity);
        let mut shuffled = rows.clone();
        deterministic_shuffle(&mut shuffled, shuffle_seed);
        let permuted = select_contract_universe(&shuffled, &spot, TODAY, capacity);

        prop_assert_eq!(&forward.instruments, &backward.instruments);
        prop_assert_eq!(forward.index_futures, backward.index_futures);
        prop_assert_eq!(forward.stock_futures, backward.stock_futures);
        prop_assert_eq!(forward.index_options, backward.index_options);
        prop_assert_eq!(forward.stock_options, backward.stock_options);

        prop_assert_eq!(&forward.instruments, &permuted.instruments);
        prop_assert_eq!(forward.index_futures, permuted.index_futures);
        prop_assert_eq!(forward.stock_futures, permuted.stock_futures);
        prop_assert_eq!(forward.index_options, permuted.index_options);
        prop_assert_eq!(forward.stock_options, permuted.stock_options);

        // (c) Capacity and exact per-class count accounting.
        prop_assert!(forward.instruments.len() <= capacity);
        prop_assert_eq!(
            forward.instruments.len(),
            forward.index_futures
                + forward.stock_futures
                + forward.index_options
                + forward.stock_options
        );

        // Precompute current index option expiry (>=4 legs) for NSE and BSE SENSEX.
        let mut idx_opt_leg_counts: HashMap<(&str, &str, u32), usize> = HashMap::new();
        for r in &rows {
            if r.security_id == 0
                || r.expiry_ymd == 0
                || r.expiry_ymd < TODAY
                || r.underlying_symbol.chars().any(char::is_control)
            {
                continue;
            }
            let trimmed = r.underlying_symbol.trim();
            if trimmed.is_empty() {
                continue;
            }
            if r.class == InstrumentClass::IndexOption
                && r.strike_paise > 0
                && r.option_leg != OptionLeg::None
                && ((r.exch_id == "NSE" && FULL_CHAIN_INDEX_UNDERLYINGS.contains(&trimmed))
                    || (r.exch_id == "BSE" && BSE_OPTION_INDEX_UNDERLYINGS.contains(&trimmed)))
            {
                *idx_opt_leg_counts
                    .entry((r.exch_id.as_str(), trimmed, r.expiry_ymd))
                    .or_insert(0) += 1;
            }
        }

        let mut nearest_idx_opt_expiry: HashMap<(&str, &str), u32> = HashMap::new();
        for ((exch, u, exp), count) in idx_opt_leg_counts {
            if count >= 4 {
                nearest_idx_opt_expiry
                    .entry((exch, u))
                    .and_modify(|cur| *cur = (*cur).min(exp))
                    .or_insert(exp);
            }
        }

        // Map every admissible (security_id, segment) to its highest-priority eligible tier
        // and winning future identity, excluding zero-ID, zero-expiry, expired, control-char,
        // case-insensitive NSETEST, and unauthorized segments. The per-bucket
        // MAX_EXPIRIES_PER_FUTURE_UNDERLYING (6) cap is verified directly on
        // `admitted_future_expiries` after cross-underlying dedup below.
        let mut min_eligible_tier: HashMap<(u64, u8), u8> = HashMap::new();
        let mut winning_future_meta: HashMap<(u64, u8), (u8, u8, &str, u32)> = HashMap::new();
        for r in &rows {
            if r.security_id == 0
                || r.expiry_ymd == 0
                || r.expiry_ymd < TODAY
                || r.underlying_symbol.chars().any(char::is_control)
            {
                continue;
            }
            let trimmed = r.underlying_symbol.trim();
            if trimmed.is_empty() {
                continue;
            }
            if r.class.is_future() {
                if trimmed.to_ascii_uppercase().contains("NSETEST") {
                    continue;
                }
                if let Some(seg) = future_segment(r.class, &r.exch_id, trimmed) {
                    let tier = if r.class == InstrumentClass::IndexFuture {
                        0
                    } else {
                        1
                    };
                    let seg_code = seg.binary_code();
                    min_eligible_tier
                        .entry((r.security_id, seg_code))
                        .and_modify(|t| *t = (*t).min(tier))
                        .or_insert(tier);
                    let meta = (tier, seg_code, trimmed, r.expiry_ymd);
                    winning_future_meta
                        .entry((r.security_id, seg_code))
                        .and_modify(|cur| *cur = (*cur).min(meta))
                        .or_insert(meta);
                }
            } else if r.class.is_option()
                && r.strike_paise > 0
                && r.option_leg != OptionLeg::None
                && let Some(seg) =
                    authorized_equity_index_option_segment(r.class, &r.exch_id, trimmed)
            {
                let seg_code = seg.binary_code();
                if r.class == InstrumentClass::IndexOption
                    && seg == ExchangeSegment::NseFno
                    && FULL_CHAIN_INDEX_UNDERLYINGS.contains(&trimmed)
                    && nearest_idx_opt_expiry.get(&("NSE", trimmed)) == Some(&r.expiry_ymd)
                {
                    min_eligible_tier
                        .entry((r.security_id, seg_code))
                        .and_modify(|t| *t = (*t).min(2))
                        .or_insert(2);
                } else if r.class == InstrumentClass::IndexOption
                    && seg == ExchangeSegment::BseFno
                    && BSE_OPTION_INDEX_UNDERLYINGS.contains(&trimmed)
                    && nearest_idx_opt_expiry.get(&("BSE", trimmed)) == Some(&r.expiry_ymd)
                    && spot.get(trimmed).copied().is_some_and(|p| p > 0)
                {
                    min_eligible_tier
                        .entry((r.security_id, seg_code))
                        .and_modify(|t| *t = (*t).min(2))
                        .or_insert(2);
                } else if r.class == InstrumentClass::StockOption
                    && seg == ExchangeSegment::NseFno
                    && spot.get(trimmed).copied().is_some_and(|p| p > 0)
                {
                    min_eligible_tier
                        .entry((r.security_id, seg_code))
                        .and_modify(|t| *t = (*t).min(3))
                        .or_insert(3);
                }
            }
        }

        // (a), (b), (d) Verify every admitted instrument: strictly admissible, no duplicates,
        // strict tiered ordering, and per-(segment, underlying) future expiry count <= 6.
        let mut seen_chosen: BTreeSet<(u64, u8)> = BTreeSet::new();
        let mut prev_key: Option<(u8, u8, u64)> = None;
        let mut admitted_future_expiries: HashMap<(u8, &str), BTreeSet<u32>> = HashMap::new();
        let tier1_end = forward.index_futures + forward.stock_futures;
        let tier2_end = tier1_end + forward.index_options;

        for (idx, inst) in forward.instruments.iter().enumerate() {
            let seg_code = inst.segment.binary_code();
            prop_assert_ne!(inst.security_id, 0, "zero security_id must never be admitted");
            prop_assert!(
                seen_chosen.insert((inst.security_id, seg_code)),
                "duplicate composite key selected: {:?}",
                inst
            );

            let slice_tier = if idx < forward.index_futures {
                0_u8
            } else if idx < tier1_end {
                1_u8
            } else if idx < tier2_end {
                2_u8
            } else {
                3_u8
            };
            let eligible_tier = min_eligible_tier
                .get(&(inst.security_id, seg_code))
                .copied();
            prop_assert_eq!(
                eligible_tier,
                Some(slice_tier),
                "instrument {:?} at index {} has unexpected/inadmissible tier (eligible={:?}, slice={})",
                inst,
                idx,
                eligible_tier,
                slice_tier
            );

            let key = (slice_tier, seg_code, inst.security_id);
            if let Some(prev) = prev_key {
                prop_assert!(
                    prev < key,
                    "instruments not in strict tiered order at index {}: prev={:?} next={:?}",
                    idx,
                    prev,
                    key
                );
            }
            prev_key = Some(key);

            if inst.segment == ExchangeSegment::BseFno {
                prop_assert!(
                    slice_tier == 0 || slice_tier == 2,
                    "only BSE SENSEX index futures (tier 0) or SENSEX index options (tier 2) may use BseFno; got tier {slice_tier} for {inst:?}"
                );
            }

            if slice_tier <= 1 {
                let meta = winning_future_meta
                    .get(&(inst.security_id, seg_code))
                    .copied();
                prop_assert!(
                    meta.is_some(),
                    "admitted future {:?} missing future metadata",
                    inst
                );
                if let Some((_, meta_seg, meta_underlying, meta_expiry)) = meta {
                    prop_assert!(
                        meta_expiry >= TODAY,
                        "expired future expiry {} admitted for {:?}",
                        meta_expiry,
                        inst
                    );
                    admitted_future_expiries
                        .entry((meta_seg, meta_underlying))
                        .or_default()
                        .insert(meta_expiry);
                }
            }
        }

        // (b) Per-(segment, underlying) admitted future expiries NEVER exceed 6.
        for ((seg_code, underlying), exps) in &admitted_future_expiries {
            prop_assert!(
                exps.len() <= MAX_EXPIRIES_PER_FUTURE_UNDERLYING,
                "segment {} underlying {:?} admitted {} future expiries > {}",
                seg_code,
                underlying,
                exps.len(),
                MAX_EXPIRIES_PER_FUTURE_UNDERLYING
            );
        }

        // (a) Explicit negative verification: every forbidden row (including
        // BSE BANKEX, SENSEX50, BSE OPTSTK/FUTSTK, and far-weekly SENSEX
        // OPTIDX) whose composite key has no admissible live twin is guaranteed
        // absent from `forward.instruments`.
        for r in &rows {
            let trimmed = r.underlying_symbol.trim();
            let is_unauth_bse_opt = r.exch_id == "BSE"
                && r.class.is_option()
                && (authorized_equity_index_option_segment(r.class, &r.exch_id, trimmed).is_none()
                    || nearest_idx_opt_expiry.get(&("BSE", trimmed)) != Some(&r.expiry_ymd));
            let is_forbidden = r.security_id == 0
                || r.expiry_ymd == 0
                || r.expiry_ymd < TODAY
                || r.underlying_symbol.chars().any(char::is_control)
                || trimmed.is_empty()
                || r.underlying_symbol.to_ascii_uppercase().contains("NSETEST")
                || is_unauth_bse_opt;
            if is_forbidden {
                for seg_code in [
                    ExchangeSegment::NseFno.binary_code(),
                    ExchangeSegment::BseFno.binary_code(),
                ] {
                    if !min_eligible_tier.contains_key(&(r.security_id, seg_code)) {
                        prop_assert!(
                            !seen_chosen.contains(&(r.security_id, seg_code)),
                            "forbidden row (id={}, exch={}, u={:?}, expiry={}) admitted on segment {}",
                            r.security_id,
                            r.exch_id,
                            r.underlying_symbol,
                            r.expiry_ymd,
                            seg_code
                        );
                    }
                }
            }
        }
    }
}
