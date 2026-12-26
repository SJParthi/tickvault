//! What one lot costs in full: the premium, every fee line of buying it and
//! selling it again, the gap between buyer and seller, and how far the price
//! must move to cover the fees.
//!
//! The fees are [`day_bill`]'s, the same sums the paper books use; nothing is
//! priced twice. Shown only: no order reads it.
//!
//! O(1): a few bills of a fixed number of products, at most
//! [`MAX_COVER_STEPS`] of them. Cold, per line shown.

use super::bill::{ChargeBill, DayTotals, day_bill};
use super::rates::OptionRates;

/// Most tries at the covering price. The fees grow by under a rupee for each
/// rupee of price, so a few settle it; a card that never settles gives no
/// answer.
const MAX_COVER_STEPS: usize = 64;

/// One lot bought at a price and sold again at the same price, paise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LotCost {
    pub units: i64,
    pub price_paise: i64,
    /// What the buyer pays for the lot, before fees.
    pub premium_paise: i64,
    /// Every fee line of both orders together.
    pub fees: ChargeBill,
    /// The smallest rise of the price, a unit, at which selling pays back
    /// every fee. The higher price is itself taxed, and that is counted.
    pub cover_move_paise: i64,
}

fn round_trip(rates: &OptionRates, units: i64, buy: i64, sell: i64) -> Option<ChargeBill> {
    let totals = DayTotals::default()
        .with_fill(true, units, units.checked_mul(buy)?, true)?
        .with_fill(false, units, units.checked_mul(sell)?, true)?;
    day_bill(rates, &totals)
}

/// The full cost of one lot of `units` at `price_paise`, as two executed
/// orders. `None` when the lot or the price is not positive, or a sum does
/// not fit: never a cost of zero.
// FINANCIAL-TEST-EXEMPT: test_one_lot_cost_boundaries, test_one_lot_cost_of_the_requirements_example and the cover proptest below.
#[must_use]
pub fn one_lot_cost(rates: &OptionRates, units: i64, price_paise: i64) -> Option<LotCost> {
    let fees = round_trip(rates, units, price_paise, price_paise)?;
    let mut step = 0;
    let mut owed = fees.total_paise();
    let mut cover = None;
    for _ in 0..MAX_COVER_STEPS {
        // The fees never fall as the price rises, so the first price that
        // covers the fees of the one before it is the smallest.
        if units <= 0 || owed < 0 {
            return None;
        }
        let units_128 = i128::from(units);
        let need_128 = i128::from(owed)
            .checked_add(units_128 - 1)?
            .div_euclid(units_128);
        let need = i64::try_from(need_128).ok()?;
        if need <= step {
            cover = Some(step);
            break;
        }
        step = need;
        owed = round_trip(rates, units, price_paise, price_paise.checked_add(step)?)?.total_paise();
    }
    Some(LotCost {
        units,
        price_paise,
        premium_paise: units.checked_mul(price_paise)?,
        fees,
        cover_move_paise: cover?,
    })
}

/// What the gap between the best buyer and the best seller takes from one
/// lot bought and sold at once. `None` when either price is missing or not
/// positive, or the buyer's is above the seller's. O(1).
#[must_use]
pub fn gap_cost_paise(units: i64, bid_paise: Option<i64>, ask_paise: Option<i64>) -> Option<i64> {
    let (bid, ask) = (bid_paise?, ask_paise?);
    if units <= 0 || bid <= 0 || ask < bid {
        return None;
    }
    (ask - bid).checked_mul(units)
}

#[cfg(test)]
mod tests {
    use super::super::rates::test_support::nse_card;
    use super::*;
    use proptest::prelude::*;

    /// 65 units at Rs 100: Rs 6,500 paid, Rs 62.66 of fees, and the price
    /// must rise 97 paise to cover them.
    #[test]
    fn test_one_lot_cost_of_the_requirements_example() {
        let c = one_lot_cost(&nse_card().rates, 65, 10_000).expect("a cost");
        assert_eq!(c.premium_paise, 650_000);
        assert_eq!(c.fees.total_paise(), 6_266);
        assert_eq!(c.fees.brokerage_paise, 4_000);
        assert_eq!(c.fees.stt_paise, 1_000);
        assert_eq!(c.cover_move_paise, 97);
    }

    #[test]
    fn test_one_lot_cost_boundaries() {
        let r = nse_card().rates;
        for (units, price) in [
            (0, 10_000),
            (65, 0),
            (-65, 10_000),
            (65, -1),
            (i64::MAX, 2),
            (2, i64::MAX),
        ] {
            assert_eq!(one_lot_cost(&r, units, price), None, "{units} @ {price}");
        }
        // The smallest price there is: brokerage and its GST remain.
        let c = one_lot_cost(&r, 1, 1).expect("a cost");
        assert_eq!(c.fees.total_paise(), 4_720);
        assert!(c.cover_move_paise >= 4_720);
    }

    #[test]
    fn test_gap_cost_paise_needs_both_sides_in_order() {
        assert_eq!(gap_cost_paise(65, Some(9_950), Some(10_050)), Some(6_500));
        assert_eq!(gap_cost_paise(65, Some(10_000), Some(10_000)), Some(0));
        assert_eq!(gap_cost_paise(65, None, Some(10_000)), None);
        assert_eq!(gap_cost_paise(65, Some(10_000), None), None);
        assert_eq!(gap_cost_paise(65, Some(10_001), Some(10_000)), None);
        assert_eq!(gap_cost_paise(65, Some(0), Some(10_000)), None);
        assert_eq!(gap_cost_paise(0, Some(1), Some(2)), None);
        assert_eq!(gap_cost_paise(i64::MAX, Some(1), Some(3)), None);
    }

    proptest! {
        /// Selling at the covering price loses nothing, and one paisa less
        /// loses something.
        #[test]
        fn proptest_cover_move_is_the_smallest_that_pays_the_fees(
            units in 1i64..20_000, price in 1i64..5_000_000,
        ) {
            let r = nse_card().rates;
            let c = one_lot_cost(&r, units, price).expect("a cost");
            let left = |step: i64| {
                let fees = round_trip(&r, units, price, price + step).expect("bill").total_paise();
                step * units - fees
            };
            prop_assert!(left(c.cover_move_paise) >= 0);
            prop_assert!(left(c.cover_move_paise - 1) < 0);
        }

        #[test]
        fn proptest_one_lot_cost_never_panics(units in any::<i64>(), price in any::<i64>()) {
            if let Some(c) = one_lot_cost(&nse_card().rates, units, price) {
                prop_assert!(c.fees.total_paise() > 0 && c.cover_move_paise > 0);
            }
        }
    }
}
