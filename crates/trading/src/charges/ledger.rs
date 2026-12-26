//! The running charge books: one row per contract traded today, plus the two
//! totals the loss check reads. A fill's own charge is how much the
//! contract's day bill grew, so fills always add up to the day exactly
//! (STT and stamp duty are rounded once a day, never once a fill).
//!
//! # Complexity
//!
//! [`ChargeLedger::add`]: one scan of the price list (at most two entries for
//! each of `MAX_RATE_CARDS`) on a contract's first fill, a few hash probes
//! and fixed integer sums. Never per tick. Totals and
//! [`ChargeLedger::contract_paise`]: O(1), also read on price marks.
//! SPACE: one row (or one unknown mark) per contract traded today, bounded like
//! the risk engine's positions; [`ChargeLedger::reset_daily`] empties it.
//! [`ChargeLedger::snapshot`] and [`ChargeLedger::restore`]: O(rows), cold.

use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use tickvault_common::types::ExchangeSegment;

use super::bill::{ChargeBill, DayTotals, day_bill, exit_estimate_paise};
use super::rates::{ChargeRefusal, OptionRates, RateCard, resolve};

const PAISE_PER_RUPEE: f64 = 100.0;
/// Rows held before the books grow.
const OPEN_ROWS_AT_START: usize = 64;
/// Hard O(1) space cap on tracked contracts in `rows` and `unknown`.
pub(crate) const MAX_TRACKED_CONTRACTS: usize = 4096;

/// One booked fill, as the ledger needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChargedFill {
    pub security_id: u64,
    pub segment: ExchangeSegment,
    /// The contract is known to be an option (CE or PE).
    pub known_option: bool,
    pub buy: bool,
    pub units: i64,
    pub value_paise: i64,
    /// First fill of its order: the broker's fee is charged once an order.
    pub new_order: bool,
    /// IST trading day.
    pub day: NaiveDate,
}

/// What one fill cost, and where its contract stands after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillCharge {
    /// This fill's lines.
    pub bill: ChargeBill,
    /// The contract's charges so far today, paise.
    pub day_paise: i64,
    /// What closing the rest now would add, paise (0 when flat).
    pub exit_estimate_paise: i64,
    /// The price list used ([`OptionRates::version`]).
    pub rate_version: i64,
}

/// Why a fill carries no charge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillOutcome {
    Charged(FillCharge),
    /// An index paper fill (the morning self-test): nobody can trade an
    /// index, so there is no fee and nothing is unknown.
    NotTradable,
    /// A real cost we could not work out. Counted; never read as zero.
    Refused(ChargeRefusal),
}

#[derive(Debug, Clone, Copy)]
struct Row {
    rates: OptionRates,
    totals: DayTotals,
    bill: ChargeBill,
    exit_paise: i64,
}

/// One contract in the crash-safe checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChargeSnapshotRow {
    pub security_id: u64,
    pub segment: ExchangeSegment,
    pub rates: OptionRates,
    pub totals: DayTotals,
    pub exit_paise: i64,
}

/// The charge books in the crash-safe checkpoint. Empty in a file written
/// before this existed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChargeSnapshot {
    #[serde(default)]
    pub refused: u32,
    #[serde(default)]
    pub rows: Vec<ChargeSnapshotRow>,
    /// Contracts with a fill today that has no charge.
    #[serde(default)]
    pub unknown: Vec<(u64, ExchangeSegment)>,
    /// Latched fail-closed when `unknown` overflowed [`MAX_TRACKED_CONTRACTS`].
    #[serde(default)]
    pub ledger_unknown: bool,
}

/// Today's charges.
#[derive(Debug, Clone)]
pub struct ChargeLedger {
    cards: Vec<RateCard>,
    net_loss_stop: bool,
    rows: HashMap<(u64, ExchangeSegment), Row>,
    /// Contracts whose day cannot be added up: one of today's fills has no
    /// charge. They stay unknown until the daily reset.
    unknown: HashSet<(u64, ExchangeSegment)>,
    /// Latched fail-closed when `unknown` hits [`MAX_TRACKED_CONTRACTS`] so
    /// refused fills never grow `unknown` unboundedly.
    ledger_unknown: bool,
    booked_paise: i64,
    exit_paise: i64,
    refused: u32,
    last: Option<FillOutcome>,
}

impl ChargeLedger {
    /// Empty books over checked `cards`. `net_loss_stop` lets the risk engine
    /// judge the daily loss after charges.
    #[must_use]
    pub fn new(cards: Vec<RateCard>, net_loss_stop: bool) -> Self {
        Self {
            cards,
            net_loss_stop,
            rows: HashMap::with_capacity(OPEN_ROWS_AT_START),
            unknown: HashSet::new(),
            ledger_unknown: false,
            booked_paise: 0,
            exit_paise: 0,
            refused: 0,
            last: None,
        }
    }

    /// Records `key` in `unknown` up to [`MAX_TRACKED_CONTRACTS`], latching
    /// `ledger_unknown` fail-closed if the cap is reached so memory stays O(1).
    /// Returns `true` if `key` was newly marked unknown.
    fn mark_unknown(&mut self, key: (u64, ExchangeSegment)) -> bool {
        // O(1) EXEMPT: one HashSet probe, not a list scan; once per refused fill.
        if self.unknown.contains(&key) {
            return false;
        }
        if self.unknown.len() >= MAX_TRACKED_CONTRACTS {
            self.ledger_unknown = true;
            return true;
        }
        self.unknown.insert(key)
    }

    /// Books one fill. All or nothing: a refused fill is counted, changes no
    /// total, and makes its contract unknown for the day: a later fill cannot
    /// be priced beside a missing one (a wrong exit side, a fee of an order
    /// whose first part was never booked). What was booked before it, with
    /// its exit estimate, stays in the totals. O(1) (see the module docs).
    pub fn add(&mut self, fill: &ChargedFill) -> FillOutcome {
        let outcome = if fill.segment == ExchangeSegment::IdxI {
            FillOutcome::NotTradable
        } else {
            match self.try_add(fill) {
                Ok(charge) => FillOutcome::Charged(charge),
                Err(why) => {
                    self.refused = self.refused.saturating_add(1);
                    self.mark_unknown((fill.security_id, fill.segment));
                    FillOutcome::Refused(why)
                }
            }
        };
        self.last = Some(outcome);
        outcome
    }

    fn try_add(&mut self, fill: &ChargedFill) -> Result<FillCharge, ChargeRefusal> {
        let key = (fill.security_id, fill.segment);
        // The price list first: a share's reason is its segment. Always re-check
        // `known_option` and `fill.day` against the cards even when a row already
        // exists so a fill on an expired/unverified/out-of-range day or with
        // `known_option == false` can never silently reuse an earlier day's rates.
        let resolved_rates = resolve(&self.cards, fill.segment, fill.day);
        if resolved_rates != Err(ChargeRefusal::UnsupportedSegment) && !fill.known_option {
            return Err(ChargeRefusal::NotAKnownOption);
        }
        let rates = resolved_rates?;
        let before = match self.rows.get(&key) {
            Some(row) => {
                if row.rates != rates {
                    return Err(ChargeRefusal::NoRate);
                }
                *row
            }
            None => {
                if self.rows.len() >= MAX_TRACKED_CONTRACTS {
                    return Err(ChargeRefusal::Overflow);
                }
                Row {
                    rates,
                    totals: DayTotals::default(),
                    bill: ChargeBill::default(),
                    exit_paise: 0,
                }
            }
        };
        if fill.units <= 0 || fill.value_paise <= 0 {
            return Err(ChargeRefusal::BadFill);
        }
        // O(1) EXEMPT: one HashSet probe, not a list scan; once per fill.
        if self.ledger_unknown || self.unknown.contains(&key) {
            return Err(ChargeRefusal::EarlierFillUnknown);
        }
        let totals = before
            .totals
            .with_fill(fill.buy, fill.units, fill.value_paise, fill.new_order)
            .ok_or(ChargeRefusal::Overflow)?;
        let bill = day_bill(&before.rates, &totals).ok_or(ChargeRefusal::Overflow)?;
        let exit_paise =
            exit_estimate_paise(&before.rates, &totals, (fill.value_paise, fill.units))
                .ok_or(ChargeRefusal::Overflow)?;
        let own = bill.since(&before.bill);
        let booked = self
            .booked_paise
            .checked_add(own.total_paise())
            .ok_or(ChargeRefusal::Overflow)?;
        let exits = self
            .exit_paise
            .checked_sub(before.exit_paise)
            .and_then(|e| e.checked_add(exit_paise))
            .ok_or(ChargeRefusal::Overflow)?;
        self.booked_paise = booked;
        self.exit_paise = exits;
        self.rows.insert(
            key,
            Row {
                rates: before.rates,
                totals,
                bill,
                exit_paise,
            },
        );
        Ok(FillCharge {
            bill: own,
            day_paise: bill.total_paise(),
            exit_estimate_paise: exit_paise,
            rate_version: before.rates.version,
        })
    }

    /// What came of the fill just booked. The caller owns the books on one
    /// task and reads it before booking another. O(1).
    #[must_use]
    pub const fn last_outcome(&self) -> Option<FillOutcome> {
        self.last
    }

    /// The charge of the fill just booked, paise; `None` when it was refused
    /// or not tradable. O(1).
    #[must_use]
    pub const fn last_fill_paise(&self) -> Option<i64> {
        match self.last {
            Some(FillOutcome::Charged(c)) => Some(c.bill.total_paise()),
            _ => None,
        }
    }

    /// Charges booked today, paise. O(1).
    #[must_use]
    pub const fn booked_paise(&self) -> i64 {
        self.booked_paise
    }

    /// What closing every open contract now would add, at each one's last
    /// fill price, paise. O(1).
    #[must_use]
    pub const fn exit_estimate_total_paise(&self) -> i64 {
        self.exit_paise
    }

    /// Whether a fill of this contract today has no charge. O(1).
    #[must_use]
    pub fn is_unknown(&self, security_id: u64, segment: ExchangeSegment) -> bool {
        // O(1) EXEMPT: one HashSet probe, not a list scan; per profit row (a fill, or a price mark of a held option).
        self.ledger_unknown || self.unknown.contains(&(security_id, segment))
    }

    /// One contract's (charges today, exit estimate), paise. `None` when it
    /// was not traded or one of its fills has no charge. O(1).
    #[must_use]
    pub fn contract_paise(&self, security_id: u64, segment: ExchangeSegment) -> Option<(i64, i64)> {
        if self.is_unknown(security_id, segment) {
            return None;
        }
        self.rows
            .get(&(security_id, segment))
            .map(|r| (r.bill.total_paise(), r.exit_paise))
    }

    /// Fills today whose charge could not be worked out. O(1).
    #[must_use]
    pub const fn refused(&self) -> u32 {
        self.refused
    }

    /// Whether the loss stop reads profit after charges. O(1).
    #[must_use]
    pub const fn net_loss_stop(&self) -> bool {
        self.net_loss_stop
    }

    /// Booked plus exit charges, rupees. O(1).
    #[must_use]
    // APPROVED: a rupee display and loss-check figure; exact below 2^53 paise.
    #[allow(clippy::cast_precision_loss)]
    pub fn deduction_rupees(&self) -> f64 {
        self.booked_paise.saturating_add(self.exit_paise) as f64 / PAISE_PER_RUPEE
    }

    /// Empties the books for the next trading day.
    pub fn reset_daily(&mut self) {
        self.rows.clear();
        self.unknown.clear();
        self.ledger_unknown = false;
        self.booked_paise = 0;
        self.exit_paise = 0;
        self.refused = 0;
        self.last = None;
    }

    /// The books for the crash-safe checkpoint. O(rows), cold.
    #[must_use]
    pub fn snapshot(&self) -> ChargeSnapshot {
        // O(1) EXEMPT: begin: O(contracts traded today), once per saved snapshot, never per tick.
        ChargeSnapshot {
            refused: self.refused,
            rows: self
                .rows
                .iter()
                .map(|(&(security_id, segment), r)| ChargeSnapshotRow {
                    security_id,
                    segment,
                    rates: r.rates,
                    totals: r.totals,
                    exit_paise: r.exit_paise,
                })
                .collect(),
            unknown: self.unknown.iter().copied().collect(),
            ledger_unknown: self.ledger_unknown,
        }
        // O(1) EXEMPT: end
    }

    /// Takes back a checkpoint of the same trading day. `traded` is every
    /// tradable contract the risk engine came back with: one the checkpoint
    /// has no charges for, or a row that does not add up, is marked unknown
    /// and counted as refused, never read as zero. Returns whether everything
    /// came back. O(rows + traded), cold.
    pub fn restore(
        &mut self,
        snap: &ChargeSnapshot,
        traded: impl IntoIterator<Item = (u64, ExchangeSegment)>,
    ) -> bool {
        self.reset_daily();
        self.refused = snap.refused;
        self.ledger_unknown = snap.ledger_unknown;
        for &key in &snap.unknown {
            self.mark_unknown(key);
        }
        let overflowed_unknown = !snap.ledger_unknown && self.ledger_unknown;
        let had_uncounted_unknown =
            (self.ledger_unknown || !snap.unknown.is_empty()) && snap.refused == 0;
        let mut newly_degraded = overflowed_unknown || had_uncounted_unknown;
        let mut whole = !self.ledger_unknown && !had_uncounted_unknown;
        for r in &snap.rows {
            if self.restore_row(r).is_none() {
                self.mark_unknown((r.security_id, r.segment));
                whole = false;
                newly_degraded = true;
            }
        }
        for key in traded {
            if !self.rows.contains_key(&key) && self.mark_unknown(key) {
                whole = false;
                newly_degraded = true;
            }
        }
        if newly_degraded {
            self.refused = self.refused.saturating_add(1);
        }
        whole
    }

    fn restore_row(&mut self, r: &ChargeSnapshotRow) -> Option<()> {
        let key = (r.security_id, r.segment);
        if self.rows.len() >= MAX_TRACKED_CONTRACTS
            || r.exit_paise < 0
            || (r.totals.buy_units == r.totals.sell_units && r.exit_paise != 0)
            || self.rows.contains_key(&key)
        {
            return None;
        }
        let bill = day_bill(&r.rates, &r.totals)?;
        let booked = self.booked_paise.checked_add(bill.total_paise())?;
        let exits = self.exit_paise.checked_add(r.exit_paise)?;
        self.booked_paise = booked;
        self.exit_paise = exits;
        self.rows.insert(
            key,
            Row {
                rates: r.rates,
                totals: r.totals,
                bill,
                exit_paise: r.exit_paise,
            },
        );
        Some(())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::super::rates::test_support::{day, nse_card};
    use super::*;

    pub(crate) fn ledger(net_loss_stop: bool) -> ChargeLedger {
        ChargeLedger::new(vec![nse_card()], net_loss_stop)
    }

    pub(crate) fn fill(sid: u64, buy: bool, units: i64, price_paise: i64) -> ChargedFill {
        ChargedFill {
            security_id: sid,
            segment: ExchangeSegment::NseFno,
            known_option: true,
            buy,
            units,
            value_paise: units * price_paise,
            new_order: true,
            day: day("2026-12-24"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{fill, ledger};
    use super::*;
    use proptest::prelude::*;

    fn charged(o: FillOutcome) -> FillCharge {
        match o {
            FillOutcome::Charged(c) => c,
            other => panic!("not charged: {other:?}"),
        }
    }

    #[test]
    fn test_add_moves_booked_paise_exit_estimate_total_paise_contract_paise_and_deduction_rupees() {
        let mut l = ledger(false);
        let open = charged(l.add(&fill(7, true, 65, 10_000)));
        assert_eq!(open.rate_version, 2_026_040_101);
        assert_eq!(open.day_paise + open.exit_estimate_paise, 6_266);
        assert_eq!(l.last_fill_paise(), Some(open.bill.total_paise()));
        assert_eq!(l.exit_estimate_total_paise(), open.exit_estimate_paise);
        assert!((l.deduction_rupees() - 62.66).abs() < 1e-9);
        let close = charged(l.add(&fill(7, false, 65, 10_000)));
        assert_eq!(close.bill.total_paise(), open.exit_estimate_paise);
        assert_eq!(l.booked_paise(), 6_266);
        assert_eq!(l.exit_estimate_total_paise(), 0);
        assert_eq!(
            l.contract_paise(7, ExchangeSegment::NseFno),
            Some((6_266, 0))
        );
        assert_eq!(l.contract_paise(7, ExchangeSegment::BseFno), None);
        assert!((l.deduction_rupees() - 62.66).abs() < 1e-9);
    }

    #[test]
    fn test_parts_of_one_order_pay_the_fee_once_and_separate_orders_each() {
        let mut parts = ledger(false);
        let mut last = fill(7, true, 25, 10_000);
        parts.add(&last);
        last.new_order = false;
        parts.add(&last);
        let mut orders = ledger(false);
        orders.add(&fill(7, true, 25, 10_000));
        orders.add(&fill(7, true, 25, 10_000));
        // One extra Rs 20 and its 18% GST.
        assert_eq!(orders.booked_paise() - parts.booked_paise(), 2_360);
    }

    /// Selling first pays STT on the opening order.
    #[test]
    fn test_sold_first_pays_stt_on_the_opening_order() {
        let mut l = ledger(false);
        let open = charged(l.add(&fill(7, false, 65, 10_000)));
        assert_eq!(open.bill.stt_paise, 1_000);
        let close = charged(l.add(&fill(7, true, 65, 10_000)));
        assert_eq!(close.bill.stt_paise, 0);
    }

    #[test]
    fn test_refused_fills_move_only_last_outcome_and_last_fill_paise_until_reset_daily() {
        let mut l = ledger(true);
        assert!(l.net_loss_stop());
        let refuse = |l: &mut ChargeLedger, f: &ChargedFill| match l.add(f) {
            FillOutcome::Refused(why) => why,
            other => panic!("not refused: {other:?}"),
        };
        let good = fill(7, true, 65, 10_000);
        let mut f = good;
        f.security_id = 6;
        f.known_option = false;
        assert_eq!(refuse(&mut l, &f), ChargeRefusal::NotAKnownOption);
        f = good;
        f.segment = ExchangeSegment::BseFno;
        assert_eq!(refuse(&mut l, &f), ChargeRefusal::NoRate);
        f = good;
        f.segment = ExchangeSegment::NseEquity;
        f.known_option = false;
        assert_eq!(refuse(&mut l, &f), ChargeRefusal::UnsupportedSegment);
        f = good;
        f.security_id = 5;
        f.value_paise = 0;
        assert_eq!(refuse(&mut l, &f), ChargeRefusal::BadFill);
        f = good;
        f.value_paise = i64::MAX;
        charged(l.add(&f));
        assert_eq!(refuse(&mut l, &f), ChargeRefusal::Overflow);
        assert_eq!(l.last_fill_paise(), None);
        assert_eq!(
            l.last_outcome(),
            Some(FillOutcome::Refused(ChargeRefusal::Overflow))
        );
        // An index (the self-test) is neither charged nor unknown.
        let mut idx = good;
        idx.segment = ExchangeSegment::IdxI;
        let before = (l.refused(), l.booked_paise());
        assert_eq!(l.add(&idx), FillOutcome::NotTradable);
        assert_eq!((l.refused(), l.booked_paise()), before);
        l.reset_daily();
        assert_eq!((l.refused(), l.booked_paise()), (0, 0));
        assert_eq!(l.deduction_rupees(), 0.0);
    }

    /// One fill without a charge makes its contract unknown for the day: a
    /// later good fill is not priced beside a hole, the totals keep what was
    /// known, and other contracts are untouched.
    #[test]
    fn test_is_unknown_keeps_a_contract_unknown_after_one_refused_fill() {
        let nse = ExchangeSegment::NseFno;
        let mut l = ledger(false);
        charged(l.add(&fill(7, true, 65, 10_000)));
        let known = (l.booked_paise(), l.exit_estimate_total_paise());
        let mut bad = fill(7, true, 65, 10_000);
        bad.value_paise = 0;
        l.add(&bad);
        assert!(l.is_unknown(7, nse) && !l.is_unknown(7, ExchangeSegment::BseFno));
        assert_eq!(l.contract_paise(7, nse), None);
        assert_eq!(
            l.add(&fill(7, false, 130, 10_000)),
            FillOutcome::Refused(ChargeRefusal::EarlierFillUnknown)
        );
        assert_eq!((l.booked_paise(), l.exit_estimate_total_paise()), known);
        charged(l.add(&fill(8, true, 65, 10_000)));
        // The mark survives a restart and ends with the day.
        let mut r = ledger(false);
        assert!(r.restore(&l.snapshot(), [(7, nse), (8, nse)]));
        assert!(r.is_unknown(7, nse) && !r.is_unknown(8, nse));
        assert_eq!(r.refused(), l.refused());
        r.reset_daily();
        charged(r.add(&fill(7, true, 65, 10_000)));
    }

    /// The same number in two segments is two contracts (I-P1-11).
    #[test]
    fn test_same_id_in_two_segments_never_share_a_row() {
        let nse = super::super::rates::test_support::nse_card();
        let mut bse = nse;
        bse.segment = ExchangeSegment::BseFno;
        let mut l = ChargeLedger::new(vec![nse, bse], false);
        l.add(&fill(7, true, 65, 10_000));
        let mut other = fill(7, false, 65, 10_000);
        other.segment = ExchangeSegment::BseFno;
        l.add(&other);
        // Neither closed the other: both still owe an exit.
        for segment in [ExchangeSegment::NseFno, ExchangeSegment::BseFno] {
            assert!(
                l.contract_paise(7, segment)
                    .is_some_and(|(_, exit)| exit > 0)
            );
        }
    }

    #[test]
    fn test_snapshot_and_restore_bring_back_the_books_or_say_unknown() {
        let mut l = ledger(false);
        l.add(&fill(7, true, 65, 10_000));
        l.add(&fill(8, false, 30, 52_000));
        let snap = l.snapshot();
        let json = serde_json::to_string(&snap).expect("json");
        let back: ChargeSnapshot = serde_json::from_str(&json).expect("json");
        assert_eq!(back, snap);
        let both = [7, 8].map(|sid| (sid, ExchangeSegment::NseFno));
        let mut r = ledger(false);
        assert!(r.restore(&back, both));
        assert_eq!(r.booked_paise(), l.booked_paise());
        assert_eq!(r.exit_estimate_total_paise(), l.exit_estimate_total_paise());
        assert_eq!(r.refused(), 0);
        // Both books price the next fill the same.
        let next = fill(7, false, 65, 11_000);
        assert_eq!(r.add(&next), l.add(&next));
        // Positions with no charges, one position missing, a repeated row, a
        // negative total.
        assert!(!r.restore(&ChargeSnapshot::default(), both));
        assert_eq!(r.refused(), 1);
        assert!(r.restore(&ChargeSnapshot::default(), []));
        assert_eq!(r.refused(), 0);
        let mut one = snap.clone();
        one.rows.retain(|row| row.security_id == 7);
        assert!(!r.restore(&one, both));
        assert_eq!(r.refused(), 1);
        assert!(r.is_unknown(8, ExchangeSegment::NseFno));
        let mut twice = snap.clone();
        twice.rows.push(twice.rows[0]);
        assert!(!r.restore(&twice, both));
        let mut bad = snap;
        bad.rows[0].totals.orders = -1;
        assert!(!r.restore(&bad, both));
        assert_eq!(r.refused(), 1);
    }

    #[test]
    fn test_a_checkpoint_without_charges_still_reads() {
        let s: ChargeSnapshot = serde_json::from_str("{}").expect("reads");
        assert_eq!(s, ChargeSnapshot::default());
    }

    proptest! {
        /// Any stream of fills over a few contracts: the running totals equal
        /// a fresh sum over the rows, a restore changes nothing, and a flat
        /// contract owes no exit.
        #[test]
        fn proptest_totals_equal_the_sum_of_the_contracts(
            fills in proptest::collection::vec(
                (0u64..4, any::<bool>(), 1i64..5_000, 1i64..500_000, any::<bool>()), 1..60)
        ) {
            let mut l = ledger(false);
            let mut shares = 0i64;
            for (sid, buy, units, price, new_order) in fills {
                let mut f = fill(sid, buy, units, price);
                f.new_order = new_order;
                let outcome = l.add(&f);
                prop_assert_eq!(l.last_outcome(), Some(outcome));
                let share = charged(outcome).bill.total_paise();
                prop_assert_eq!(l.last_fill_paise(), Some(share));
                shares += share;
            }
            prop_assert_eq!(shares, l.booked_paise());
            let (mut booked, mut exits) = (0i64, 0i64);
            for r in l.rows.values() {
                booked += r.bill.total_paise();
                exits += r.exit_paise;
                prop_assert!(r.totals.buy_units != r.totals.sell_units || r.exit_paise == 0);
            }
            prop_assert_eq!((booked, exits), (l.booked_paise(), l.exit_estimate_total_paise()));
            let mut r = ledger(false);
            prop_assert!(r.restore(&l.snapshot(), l.rows.keys().copied()));
            prop_assert_eq!(r.booked_paise(), booked);
            prop_assert_eq!(r.exit_estimate_total_paise(), exits);
        }
    }

    #[test]
    fn test_wave42_charge_ledger_bounded_capacity_and_unknown_latch() {
        // 1. rows cap: up to MAX_TRACKED_CONTRACTS distinct contracts are tracked;
        // existing contracts still update, while new contracts refuse with Overflow.
        let mut l = ledger(true);
        for sid in 0..MAX_TRACKED_CONTRACTS as u64 {
            let outcome = l.add(&fill(sid, true, 75, 100_000));
            assert!(
                matches!(outcome, FillOutcome::Charged(_)),
                "contract {sid} within cap must charge"
            );
        }
        assert_eq!(l.rows.len(), MAX_TRACKED_CONTRACTS);
        assert!(!l.ledger_unknown);

        // Existing contract exit still books cleanly at cap.
        assert!(matches!(
            l.add(&fill(0, false, 75, 105_000)),
            FillOutcome::Charged(_)
        ));
        assert_eq!(l.rows.len(), MAX_TRACKED_CONTRACTS);

        // New contract past cap refuses with Overflow without growing rows.
        assert_eq!(
            l.add(&fill(MAX_TRACKED_CONTRACTS as u64, true, 75, 100_000)),
            FillOutcome::Refused(ChargeRefusal::Overflow)
        );
        assert_eq!(l.rows.len(), MAX_TRACKED_CONTRACTS);
        assert_eq!(l.unknown.len(), 1);
        assert!(!l.ledger_unknown);

        // 2. unknown cap + fail-closed ledger_unknown latch:
        // refusing MAX_TRACKED_CONTRACTS + 25 distinct contracts never grows unknown past cap.
        for sid in (MAX_TRACKED_CONTRACTS as u64 + 1)..(2 * MAX_TRACKED_CONTRACTS as u64 + 25) {
            assert_eq!(
                l.add(&fill(sid, true, 75, 100_000)),
                FillOutcome::Refused(ChargeRefusal::Overflow)
            );
        }
        assert_eq!(
            l.unknown.len(),
            MAX_TRACKED_CONTRACTS,
            "unknown set must stay strictly bounded at MAX_TRACKED_CONTRACTS"
        );
        assert!(
            l.ledger_unknown,
            "overflowing unknown cap must latch ledger_unknown fail-closed"
        );
        assert!(l.is_unknown(0, ExchangeSegment::NseFno));
        assert!(l.is_unknown(999_999, ExchangeSegment::NseFno));
        assert_eq!(l.contract_paise(0, ExchangeSegment::NseFno), None);
        assert_eq!(
            l.add(&fill(0, true, 75, 100_000)),
            FillOutcome::Refused(ChargeRefusal::EarlierFillUnknown)
        );

        // reset_daily clears both maps and unlatches ledger_unknown.
        l.reset_daily();
        assert!(!l.ledger_unknown);
        assert!(l.rows.is_empty());
        assert!(l.unknown.is_empty());
        assert!(!l.is_unknown(0, ExchangeSegment::NseFno));
        assert!(matches!(
            l.add(&fill(0, true, 75, 100_000)),
            FillOutcome::Charged(_)
        ));

        // 3. restore with > MAX_TRACKED_CONTRACTS unknown entries stays bounded & latches.
        let hostile_snap = ChargeSnapshot {
            refused: 1,
            rows: vec![],
            unknown: (0..(MAX_TRACKED_CONTRACTS as u64 + 10))
                .map(|sid| (sid, ExchangeSegment::NseFno))
                .collect(),
            ledger_unknown: false,
        };
        let mut r = ledger(true);
        assert!(!r.restore(&hostile_snap, []));
        assert_eq!(r.unknown.len(), MAX_TRACKED_CONTRACTS);
        assert!(r.ledger_unknown);
    }

    #[test]
    fn test_wave42_snapshot_json_roundtrip_preserves_ledger_unknown_latch() {
        let mut l = ledger(true);
        for sid in 0..MAX_TRACKED_CONTRACTS as u64 {
            assert!(l.mark_unknown((sid, ExchangeSegment::NseFno)));
        }
        assert_eq!(l.unknown.len(), MAX_TRACKED_CONTRACTS);
        assert!(!l.ledger_unknown);

        // 4097th contract overflows the unknown cap and latches ledger_unknown fail-closed.
        let overflow_sid = MAX_TRACKED_CONTRACTS as u64;
        assert!(l.mark_unknown((overflow_sid, ExchangeSegment::NseFno)));
        assert_eq!(l.unknown.len(), MAX_TRACKED_CONTRACTS);
        assert!(l.ledger_unknown);

        let snap = l.snapshot();
        assert_eq!(snap.unknown.len(), MAX_TRACKED_CONTRACTS);
        assert!(snap.ledger_unknown);

        let json = serde_json::to_string(&snap).expect("serialize ChargeSnapshot");
        let decoded: ChargeSnapshot =
            serde_json::from_str(&json).expect("deserialize ChargeSnapshot");
        assert_eq!(decoded, snap);
        assert!(decoded.ledger_unknown);

        // Restore into a fresh ledger must keep ledger_unknown latched true even though
        // decoded.unknown.len() == MAX_TRACKED_CONTRACTS (does not itself overflow mark_unknown).
        let mut restored = ledger(true);
        assert!(
            !restored.restore(&decoded, []),
            "restore of overflow-latched ledger must report incomplete"
        );
        assert_eq!(restored.unknown.len(), MAX_TRACKED_CONTRACTS);
        assert!(
            restored.ledger_unknown,
            "ledger_unknown latch must survive snapshot -> JSON -> restore across restart"
        );
        assert!(restored.is_unknown(overflow_sid, ExchangeSegment::NseFno));
        assert!(restored.is_unknown(999_999, ExchangeSegment::NseFno));
        assert_eq!(
            restored.add(&fill(overflow_sid, true, 75, 100_000)),
            FillOutcome::Refused(ChargeRefusal::EarlierFillUnknown)
        );
    }
}
