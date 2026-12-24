//! One option contract's day, priced line by line. Whole paise and `i128`
//! products: no float, no silent wrap. Pure, O(1), no allocation.

use serde::{Deserialize, Serialize};

use super::rates::OptionRates;

/// Parts per billion: paise per crore rupees over this is the fraction.
const PPB: i128 = 1_000_000_000;
/// Basis points in one.
const BPS: i128 = 10_000;
const PAISE_PER_RUPEE: i128 = 100;

/// One contract's executed orders today, as running totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayTotals {
    pub buy_units: i64,
    pub sell_units: i64,
    pub buy_value_paise: i64,
    pub sell_value_paise: i64,
    /// Executed orders, each paying the broker's fee once.
    pub orders: i64,
}

impl DayTotals {
    /// The totals with one more fill. `new_order` is false for a later part
    /// of an order that already paid its fee. `None` when a quantity or value
    /// is not positive or a sum leaves `i64`. O(1).
    #[must_use]
    pub fn with_fill(
        self,
        buy: bool,
        units: i64,
        value_paise: i64,
        new_order: bool,
    ) -> Option<Self> {
        if units <= 0 || value_paise <= 0 {
            return None;
        }
        let mut t = self;
        if buy {
            t.buy_units = t.buy_units.checked_add(units)?;
            t.buy_value_paise = t.buy_value_paise.checked_add(value_paise)?;
        } else {
            t.sell_units = t.sell_units.checked_add(units)?;
            t.sell_value_paise = t.sell_value_paise.checked_add(value_paise)?;
        }
        t.orders = t.orders.checked_add(i64::from(new_order))?;
        Some(t)
    }

    /// Whether every field is a count or a value, never negative. O(1).
    #[must_use]
    pub const fn is_sane(&self) -> bool {
        self.buy_units >= 0
            && self.sell_units >= 0
            && self.buy_value_paise >= 0
            && self.sell_value_paise >= 0
            && self.orders >= 0
    }
}

/// A bill, line by line, paise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChargeBill {
    pub brokerage_paise: i64,
    pub exchange_paise: i64,
    pub sebi_paise: i64,
    pub stt_paise: i64,
    pub stamp_paise: i64,
    pub gst_paise: i64,
}

impl ChargeBill {
    /// The sum of the lines (saturating; [`day_bill`] already refused a bill
    /// that does not fit). O(1).
    #[must_use]
    pub const fn total_paise(&self) -> i64 {
        self.brokerage_paise
            .saturating_add(self.exchange_paise)
            .saturating_add(self.sebi_paise)
            .saturating_add(self.stt_paise)
            .saturating_add(self.stamp_paise)
            .saturating_add(self.gst_paise)
    }

    /// Line by line, this bill less an `earlier` one of the same contract and
    /// day: what the fills between them cost. Every line only grows as fills
    /// are added, so none is negative. O(1).
    #[must_use]
    pub const fn since(&self, earlier: &Self) -> Self {
        Self {
            brokerage_paise: self.brokerage_paise.saturating_sub(earlier.brokerage_paise),
            exchange_paise: self.exchange_paise.saturating_sub(earlier.exchange_paise),
            sebi_paise: self.sebi_paise.saturating_sub(earlier.sebi_paise),
            stt_paise: self.stt_paise.saturating_sub(earlier.stt_paise),
            stamp_paise: self.stamp_paise.saturating_sub(earlier.stamp_paise),
            gst_paise: self.gst_paise.saturating_sub(earlier.gst_paise),
        }
    }
}

/// `n / d` rounded half up, for `n >= 0`.
const fn half_up(n: i128, d: i128) -> i128 {
    (2 * n + d) / (2 * d)
}

/// The whole day's bill for one contract. Exchange and SEBI fees on turnover,
/// each to the paisa; STT on the premium sold and stamp duty on the premium
/// bought, each to the paisa and then once to the rupee; GST on brokerage +
/// exchange + SEBI fee, to the paisa. `None` when a total is negative or a
/// line does not fit `i64`. O(1).
#[must_use]
pub fn day_bill(rates: &OptionRates, t: &DayTotals) -> Option<ChargeBill> {
    if !t.is_sane() {
        return None;
    }
    let buy = i128::from(t.buy_value_paise);
    let sell = i128::from(t.sell_value_paise);
    let part = |value: i128, ppb: i64| half_up(value * i128::from(ppb), PPB);
    let to_rupee = |paise: i128| half_up(paise, PAISE_PER_RUPEE) * PAISE_PER_RUPEE;
    let brokerage = i128::from(rates.brokerage_paise_per_order) * i128::from(t.orders);
    let exchange = part(buy + sell, rates.exchange_ppb);
    let sebi = part(buy + sell, rates.sebi_ppb);
    let stt = to_rupee(part(sell, rates.stt_sell_ppb));
    let stamp = to_rupee(part(buy, rates.stamp_buy_ppb));
    let gst = half_up(
        (brokerage + exchange + sebi) * i128::from(rates.gst_bps),
        BPS,
    );
    // The whole bill must fit, not only each line.
    i64::try_from(brokerage + exchange + sebi + stt + stamp + gst).ok()?;
    Some(ChargeBill {
        brokerage_paise: i64::try_from(brokerage).ok()?,
        exchange_paise: i64::try_from(exchange).ok()?,
        sebi_paise: i64::try_from(sebi).ok()?,
        stt_paise: i64::try_from(stt).ok()?,
        stamp_paise: i64::try_from(stamp).ok()?,
        gst_paise: i64::try_from(gst).ok()?,
    })
}

/// What closing the open units now, as one order at `price` (value over
/// units, paise), would add to the day's bill. `Some(0)` when flat. O(1).
#[must_use]
pub fn exit_estimate_paise(rates: &OptionRates, t: &DayTotals, price: (i64, i64)) -> Option<i64> {
    let open = t.buy_units.checked_sub(t.sell_units)?;
    if open == 0 {
        return Some(0);
    }
    let (value, units) = price;
    if value <= 0 || units <= 0 {
        return None;
    }
    let n = i128::from(open.checked_abs()?).checked_mul(i128::from(value))?;
    let exit_value = i64::try_from(half_up(n, i128::from(units))).ok()?.max(1);
    let closed = t.with_fill(open < 0, open.checked_abs()?, exit_value, true)?;
    let after = day_bill(rates, &closed)?;
    Some(after.since(&day_bill(rates, t)?).total_paise())
}

#[cfg(test)]
mod tests {
    use super::super::rates::test_support::nse_card;
    use super::*;
    use proptest::prelude::*;

    fn round_trip(units: i64, buy_paise: i64, sell_paise: i64) -> ChargeBill {
        let t = DayTotals::default()
            .with_fill(true, units, units * buy_paise, true)
            .and_then(|t| t.with_fill(false, units, units * sell_paise, true))
            .expect("totals");
        day_bill(&nse_card().rates, &t).expect("bill")
    }

    /// Lines Dhan's web calculator showed (captured 16 Oct 2026, listed in
    /// brutex's `crates/costs/tests/dhan_calculator.rs`): units, buy, sell,
    /// then brokerage, exchange, SEBI, STT, stamp, GST. GST may be a few
    /// paise more here: the page leaves the SEBI fee out of its base.
    #[test]
    fn test_day_bill_matches_the_captured_calculator_lines() {
        let cases: [(i64, i64, i64, [i64; 6]); 9] = [
            (65, 10_000, 12_000, [4_000, 508, 1, 1_200, 0, 811]),
            (130, 4_250, 5_525, [4_000, 451, 1, 1_100, 0, 801]),
            (65, 120_500, 123_650, [4_000, 5_639, 16, 12_100, 200, 1_735]),
            (30, 52_000, 61_045, [4_000, 1_205, 3, 2_700, 0, 937]),
            (90, 48_000, 41_015, [4_000, 2_846, 8, 5_500, 100, 1_232]),
            (500, 2_450, 3_120, [4_000, 990, 3, 2_300, 0, 898]),
            (1_000, 685, 410, [4_000, 389, 1, 600, 0, 790]),
            (1_500, 35, 20, [4_000, 29, 0, 0, 0, 725]),
            (650, 15, 5, [4_000, 5, 0, 0, 0, 721]),
        ];
        for (units, buy, sell, page) in cases {
            let b = round_trip(units, buy, sell);
            assert_eq!(
                [
                    b.brokerage_paise,
                    b.exchange_paise,
                    b.sebi_paise,
                    b.stt_paise,
                    b.stamp_paise
                ],
                page[..5],
                "{units} @ {buy}->{sell}"
            );
            assert!((0..=4).contains(&(b.gst_paise - page[5])), "gst {b:?}");
        }
    }

    /// The requirement's own example: 65 units bought and sold at Rs 100 with
    /// no price change still cost about Rs 62.6.
    #[test]
    fn test_day_bill_total_paise_of_a_flat_trade_is_a_loss() {
        assert_eq!(round_trip(65, 10_000, 10_000).total_paise(), 6_266);
    }

    #[test]
    fn test_with_fill_and_is_sane_refuse_zero_negative_and_overflow() {
        let t = DayTotals::default();
        assert_eq!(t.with_fill(true, 0, 1, true), None);
        assert_eq!(t.with_fill(true, 1, 0, true), None);
        assert_eq!(t.with_fill(false, -1, 5, true), None);
        let full = t.with_fill(true, i64::MAX, i64::MAX, true).expect("fits");
        assert_eq!(full.with_fill(true, 1, 1, true), None);
        assert!(full.is_sane());
        let bad = DayTotals {
            orders: -1,
            ..DayTotals::default()
        };
        assert!(!bad.is_sane());
        assert_eq!(day_bill(&nse_card().rates, &bad), None);
    }

    #[test]
    fn test_exit_estimate_paise_flat_long_short_and_bad_price() {
        let r = nse_card().rates;
        let long = DayTotals::default()
            .with_fill(true, 65, 650_000, true)
            .expect("t");
        let whole = round_trip(65, 10_000, 10_000).total_paise();
        let booked = day_bill(&r, &long).expect("bill").total_paise();
        assert_eq!(
            exit_estimate_paise(&r, &long, (650_000, 65)),
            Some(whole - booked)
        );
        let short = DayTotals::default()
            .with_fill(false, 65, 650_000, true)
            .expect("t");
        let booked = day_bill(&r, &short).expect("bill").total_paise();
        assert_eq!(
            exit_estimate_paise(&r, &short, (650_000, 65)),
            Some(whole - booked)
        );
        assert_eq!(exit_estimate_paise(&r, &long, (0, 65)), None);
        assert_eq!(
            exit_estimate_paise(&r, &DayTotals::default(), (0, 0)),
            Some(0)
        );
    }

    proptest! {
        /// Any mix of buys, sells, parts and prices, either side first: every
        /// fill's share is never negative, line by line, and the shares add
        /// up to the day's bill exactly.
        #[test]
        fn proptest_fill_shares_since_sum_to_the_day_bill(
            fills in proptest::collection::vec(
                (any::<bool>(), 1i64..2_000_000, 1i64..2_000_000_000, any::<bool>()), 1..40)
        ) {
            let r = nse_card().rates;
            let mut t = DayTotals::default();
            let mut before = ChargeBill::default();
            let mut sum = 0i64;
            for (buy, units, value, new_order) in fills {
                t = t.with_fill(buy, units, value, new_order).expect("fits");
                let now = day_bill(&r, &t).expect("fits");
                let share = now.since(&before);
                for line in [share.brokerage_paise, share.exchange_paise, share.sebi_paise,
                             share.stt_paise, share.stamp_paise, share.gst_paise] {
                    prop_assert!(line >= 0);
                }
                sum += share.total_paise();
                before = now;
                let exit = exit_estimate_paise(&r, &t, (value, units)).expect("fits");
                prop_assert!(exit >= 0);
            }
            prop_assert_eq!(sum, before.total_paise());
        }

        /// Any numbers at all: a bill or a refusal, never a panic or a wrap.
        #[test]
        fn proptest_day_bill_never_wraps(
            bu in any::<i64>(), su in any::<i64>(), bv in any::<i64>(),
            sv in any::<i64>(), orders in any::<i64>(), v in any::<i64>(), u in any::<i64>(),
        ) {
            let r = nse_card().rates;
            let t = DayTotals {
                buy_units: bu, sell_units: su, buy_value_paise: bv,
                sell_value_paise: sv, orders,
            };
            if let Some(b) = day_bill(&r, &t) {
                prop_assert!(b.total_paise() >= 0 && b.total_paise() < i64::MAX);
            }
            let _ = exit_estimate_paise(&r, &t, (v, u));
        }
    }
}
