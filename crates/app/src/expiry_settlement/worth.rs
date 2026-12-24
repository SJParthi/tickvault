//! What a leftover option was worth on its last day. Pure whole-paise
//! arithmetic, O(1), no I/O.
//!
//! The rule is brutex's published one for a leftover (its plan s4.2 (3), crate
//! S15): the option is worth its intrinsic value against the exchange's final
//! number, or the worst price it traded at since the position was opened,
//! whichever leaves LESS after fees; a tie is the intrinsic value.
//!
//! Where this differs from brutex:
//! - brutex bills the whole trade at once (and at the dearer of that day's and
//!   today's rates). Here only the last step is billed; the entry's fees
//!   belong to the entry's own fill. Totals can differ by a paisa of rounding.
//! - brutex's index tool leaves GST off the SEBI fee; its newer cost library
//!   and this one put GST on it.
//! - brutex does not price a sold option. Its value is worked out here with
//!   the signs turned round, and its fees are named unknown.

use serde::{Deserialize, Serialize};
use tickvault_common::expiry_settlement_config::ExitFeeRates;

/// Paise in one crore rupees.
const PAISE_PER_CRORE: i128 = 1_000_000_000;
/// 100% in basis points.
const FULL_BPS: i128 = 10_000;

/// Which of the two readings was booked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Basis {
    /// Paid out at its intrinsic value.
    Intrinsic,
    /// The worst price it traded at since the position was opened.
    WorstTraded,
}

impl Basis {
    /// The word used in stored rows.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Intrinsic => "intrinsic",
            Self::WorstTraded => "worst_traded",
        }
    }
}

/// The option and what is held of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HeldOption {
    pub(crate) call: bool,
    pub(crate) strike_paise: i64,
    /// Shares held: above zero bought, below zero sold.
    pub(crate) net_shares: i64,
    /// Paid (or taken) for those shares at the entry, paise.
    pub(crate) entry_value_paise: i64,
}

/// The prices of the last day, paise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LastDayPrices {
    /// The exchange's final settlement price of the index.
    pub(crate) final_price: i64,
    /// Lowest price the option traded at since the entry.
    pub(crate) lowest_traded: i64,
    /// Highest price the option traded at since the entry.
    pub(crate) highest_traded: i64,
}

/// The booked result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Worth {
    pub(crate) basis: Basis,
    /// Booked price of one share, paise.
    pub(crate) unit_paise: i64,
    pub(crate) final_price_paise: i64,
    pub(crate) intrinsic_paise: i64,
    pub(crate) worst_traded_paise: i64,
    /// Profit or loss before the fees of this last step.
    pub(crate) gross_paise: i64,
    /// Fees of this last step; `None` = not known.
    pub(crate) fees_paise: Option<i64>,
    /// `gross_paise` less the fees; `None` when they are not known.
    pub(crate) net_paise: Option<i64>,
    /// Why the fees are not known; empty when they are.
    pub(crate) fees_note: String,
}

/// How the shares left the book, for the fees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastStep {
    /// Sold in the market for this much premium.
    Sold { premium: i64 },
    /// Expired: its intrinsic value, and the index value behind it. Both 0
    /// when it expired worthless.
    Expired { intrinsic: i64, notional: i64 },
}

/// What one share is worth at `final_price`: a call the index above the
/// strike, a put the strike above the index, never below zero.
///
/// # Errors
/// The difference does not fit.
pub(crate) fn intrinsic_value(
    call: bool,
    strike_paise: i64,
    final_price: i64,
) -> Result<i64, &'static str> {
    let above = if call {
        final_price.checked_sub(strike_paise)
    } else {
        strike_paise.checked_sub(final_price)
    };
    above.map(|v| v.max(0)).ok_or("value_out_of_range")
}

/// `n / d` rounded half up, for `n >= 0`, `d > 0`.
const fn half_up(n: i128, d: i128) -> i128 {
    (2 * n + d) / (2 * d)
}

/// The fees of the last step, paise: every line unrounded except GST, the
/// total rounded half up. A contract that expired worthless pays brokerage
/// and its GST only.
fn exit_fees(r: &ExitFeeRates, step: LastStep) -> i128 {
    // The four value lines, each in paise x PAISE_PER_CRORE.
    let line = |value: i64, rate: i64| i128::from(value.max(0)) * i128::from(rate);
    let (exchange, sebi, tax) = match step {
        LastStep::Sold { premium } => (
            line(premium, r.exchange),
            line(premium, r.sebi),
            line(premium, r.stt_sell),
        ),
        LastStep::Expired {
            intrinsic,
            notional,
        } => (0, line(notional, r.sebi), line(intrinsic, r.stt_exercise)),
    };
    let brokerage = i128::from(r.brokerage_paise) * PAISE_PER_CRORE;
    let gst = half_up(
        (brokerage + exchange + sebi) * i128::from(r.gst_bps),
        FULL_BPS * PAISE_PER_CRORE,
    );
    half_up(brokerage + exchange + sebi + tax, PAISE_PER_CRORE) + gst
}

fn fits(v: i128) -> Result<i64, &'static str> {
    i64::try_from(v).map_err(|_| "value_out_of_range")
}

/// The result of holding `held` to its last day.
///
/// # Errors
/// Why it cannot be worked out: nothing held, an unusable entry value, a
/// price that is not a price, a final price that cannot be in paise (it is
/// more than twice, or less than half, the strike of a listed option), or a
/// value out of range.
pub(crate) fn worth_at_expiry(
    held: &HeldOption,
    prices: &LastDayPrices,
    rates: Result<ExitFeeRates, &'static str>,
) -> Result<Worth, &'static str> {
    if held.net_shares == 0 {
        return Err("nothing_held");
    }
    if held.entry_value_paise <= 0 {
        return Err("entry_price_unusable");
    }
    if held.strike_paise <= 0
        || prices.final_price <= 0
        || prices.lowest_traded <= 0
        || prices.highest_traded < prices.lowest_traded
    {
        return Err("price_unusable");
    }
    let (strike, last) = (
        i128::from(held.strike_paise),
        i128::from(prices.final_price),
    );
    // Listed strikes sit around the index, so a factor of two means the price
    // was typed in rupees, for another index, or with a digit lost.
    if last > 2 * strike || strike > 2 * last {
        return Err("final_price_does_not_fit_the_strike");
    }
    let bought = held.net_shares > 0;
    let shares = i128::from(held.net_shares.unsigned_abs());
    let intrinsic = intrinsic_value(held.call, held.strike_paise, prices.final_price)?;
    let worst = if bought {
        prices.lowest_traded
    } else {
        prices.highest_traded
    };
    let value = |unit: i64| fits(i128::from(unit) * shares);
    let gross = |value: i64| {
        let made = i128::from(value) - i128::from(held.entry_value_paise);
        fits(if bought { made } else { -made })
    };
    let (paid_out, sold) = (value(intrinsic)?, value(worst)?);
    let (gross_paid, gross_sold) = (gross(paid_out)?, gross(sold)?);
    // An option that expired worthless was never exercised.
    let notional = if intrinsic > 0 {
        value(prices.final_price)?
    } else {
        0
    };
    let rates = if bought {
        rates
    } else {
        Err("sold_option_fees_not_priced")
    };
    let (fees_paid, fees_sold, fees_note) = match rates {
        Ok(r) => (
            Some(fits(exit_fees(
                &r,
                LastStep::Expired {
                    intrinsic: paid_out,
                    notional,
                },
            ))?),
            Some(fits(exit_fees(&r, LastStep::Sold { premium: sold }))?),
            "",
        ),
        Err(why) => (None, None, why),
    };
    let after = |gross: i64, fees: Option<i64>| gross.saturating_sub(fees.unwrap_or(0));
    let (basis, unit_paise, gross_paise, fees_paise) =
        if after(gross_paid, fees_paid) <= after(gross_sold, fees_sold) {
            (Basis::Intrinsic, intrinsic, gross_paid, fees_paid)
        } else {
            (Basis::WorstTraded, worst, gross_sold, fees_sold)
        };
    Ok(Worth {
        basis,
        unit_paise,
        final_price_paise: prices.final_price,
        intrinsic_paise: intrinsic,
        worst_traded_paise: worst,
        gross_paise,
        fees_paise,
        net_paise: fees_paise.map(|f| gross_paise.saturating_sub(f)),
        fees_note: fees_note.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const RATES: ExitFeeRates = ExitFeeRates {
        brokerage_paise: 2_000,
        exchange: 355_300,
        sebi: 1_000,
        stt_sell: 1_500_000,
        stt_exercise: 1_500_000,
        gst_bps: 1_800,
    };

    fn held(call: bool, strike_paise: i64, net_shares: i64, entry_value_paise: i64) -> HeldOption {
        HeldOption {
            call,
            strike_paise,
            net_shares,
            entry_value_paise,
        }
    }

    fn prices(final_price: i64, lowest_traded: i64, highest_traded: i64) -> LastDayPrices {
        LastDayPrices {
            final_price,
            lowest_traded,
            highest_traded,
        }
    }

    #[test]
    fn test_intrinsic_value_both_sides_and_one_point_either_way() {
        assert_eq!(intrinsic_value(true, 2_600_000, 2_600_100), Ok(100));
        assert_eq!(intrinsic_value(true, 2_600_000, 2_600_000), Ok(0));
        assert_eq!(intrinsic_value(true, 2_600_000, 2_599_900), Ok(0));
        assert_eq!(intrinsic_value(false, 2_600_000, 2_599_900), Ok(100));
        assert_eq!(intrinsic_value(false, 2_600_000, 2_600_100), Ok(0));
        assert_eq!(
            intrinsic_value(false, i64::MAX, -1),
            Err("value_out_of_range")
        );
    }

    /// The bill of an exercise and of an expiry with nothing in it, by hand.
    #[test]
    fn test_exit_fees_by_hand() {
        // Rs 10,000 of intrinsic value on Rs 19.5 lakh of index: 2,000 +
        // 1,500 tax + 195 SEBI = 3,695, GST 18% of 2,195 = 395.1.
        let paid = LastStep::Expired {
            intrinsic: 1_000_000,
            notional: 195_000_000,
        };
        assert_eq!(exit_fees(&RATES, paid), 3_695 + 395);
        // Worthless: Rs 20 and its GST.
        let nothing = LastStep::Expired {
            intrinsic: 0,
            notional: 0,
        };
        assert_eq!(exit_fees(&RATES, nothing), 2_360);
        // Sold for Rs 10,000: 2,000 + 355.3 + 1 + 1,500 = 3,856.3; GST 424.1.
        let sold = LastStep::Sold { premium: 1_000_000 };
        assert_eq!(exit_fees(&RATES, sold), 3_856 + 424);
    }

    #[test]
    fn test_worth_at_expiry_books_the_worse_reading() {
        // 75 shares of a 26,000 call bought at Rs 100; the index ends at
        // 26,136.25, so each share pays Rs 136.25.
        let h = held(true, 2_600_000, 75, 750_000);
        let paid = worth_at_expiry(&h, &prices(2_613_625, 14_000, 20_000), Ok(RATES)).expect("ok");
        assert_eq!(paid.basis, Basis::Intrinsic);
        assert_eq!(paid.unit_paise, 13_625);
        assert_eq!(paid.gross_paise, 13_625 * 75 - 750_000);
        assert_eq!(
            paid.net_paise,
            Some(paid.gross_paise - paid.fees_paise.expect("fees"))
        );
        // It had traded at Rs 90 meanwhile: that is worse, so that is booked.
        let sold = worth_at_expiry(&h, &prices(2_613_625, 9_000, 20_000), Ok(RATES)).expect("ok");
        assert_eq!((sold.basis, sold.unit_paise), (Basis::WorstTraded, 9_000));
        assert!(sold.net_paise < paid.net_paise);
        // In the money by the last trade, out by the exchange's number.
        let gone = worth_at_expiry(&h, &prices(2_599_995, 5, 400), Ok(RATES)).expect("ok");
        assert_eq!((gone.basis, gone.unit_paise), (Basis::Intrinsic, 0));
        assert_eq!(gone.gross_paise, -750_000);
        assert_eq!(gone.fees_paise, Some(2_360));
    }

    #[test]
    fn test_worth_at_expiry_unknown_fees_are_named_never_zero() {
        let h = held(false, 2_600_000, 75, 750_000);
        let w = worth_at_expiry(
            &h,
            &prices(2_590_000, 20_000, 20_000),
            Err("fee_card_unverified"),
        )
        .expect("ok");
        assert_eq!((w.fees_paise, w.net_paise), (None, None));
        assert_eq!(w.fees_note, "fee_card_unverified");
        assert_eq!(w.gross_paise, 10_000 * 75 - 750_000);
    }

    /// A sold option loses what the bought one gains; its worst price is the
    /// highest, and its fees are unknown even with a good card.
    #[test]
    fn test_worth_at_expiry_of_a_sold_option() {
        let h = held(true, 2_600_000, -75, 750_000);
        let w = worth_at_expiry(&h, &prices(2_613_625, 1, 13_000), Ok(RATES)).expect("ok");
        assert_eq!((w.basis, w.unit_paise), (Basis::Intrinsic, 13_625));
        assert_eq!(w.gross_paise, 750_000 - 13_625 * 75);
        assert_eq!(w.fees_note, "sold_option_fees_not_priced");
        let spike = worth_at_expiry(&h, &prices(2_613_625, 1, 90_000), Ok(RATES)).expect("ok");
        assert_eq!(
            (spike.basis, spike.unit_paise),
            (Basis::WorstTraded, 90_000)
        );
    }

    #[test]
    fn test_worth_at_expiry_refuses_what_it_cannot_know() {
        let good = held(true, 2_600_000, 75, 750_000);
        let day = prices(2_613_625, 100, 200);
        let refusal = |h: HeldOption, p: LastDayPrices| worth_at_expiry(&h, &p, Ok(RATES)).err();
        assert_eq!(refusal(good, day), None);
        assert_eq!(
            refusal(held(true, 2_600_000, 0, 1), day),
            Some("nothing_held")
        );
        assert_eq!(
            refusal(held(true, 2_600_000, 75, 0), day),
            Some("entry_price_unusable")
        );
        assert_eq!(refusal(held(true, 0, 75, 1), day), Some("price_unusable"));
        assert_eq!(
            refusal(good, prices(2_613_625, 0, 5)),
            Some("price_unusable")
        );
        assert_eq!(
            refusal(good, prices(2_613_625, 6, 5)),
            Some("price_unusable")
        );
        // Rupees typed where paise belong.
        assert_eq!(
            refusal(good, prices(26_136, 100, 200)),
            Some("final_price_does_not_fit_the_strike")
        );
        assert_eq!(
            refusal(
                held(true, i64::MAX, i64::MIN, 1),
                prices(i64::MAX, 1, i64::MAX)
            ),
            Some("value_out_of_range")
        );
    }

    proptest! {
        /// The booked result is never better than either reading, a bought
        /// option never loses more than was paid plus fees, and no input
        /// panics or overflows.
        #[test]
        fn proptest_worth_at_expiry_is_the_worse_reading(
            call in any::<bool>(),
            strike in 1i64..20_000_000,
            shares in prop_oneof![-200_000i64..0, 1i64..200_000],
            entry in 1i64..10_000_000_000,
            tenths in 5i64..20,
            low in 1i64..1_000_000,
            wider in 0i64..1_000_000,
            known in any::<bool>(),
        ) {
            let last = (strike * tenths / 10).max(1);
            let p = prices(last, low, low + wider);
            let h = held(call, strike, shares, entry);
            let rates = if known { Ok(RATES) } else { Err("fee_card_missing") };
            if let Ok(w) = worth_at_expiry(&h, &p, rates) {
                let gross_of = |unit: i64| {
                    let made = unit * shares.abs() - entry;
                    if shares > 0 { made } else { -made }
                };
                let paid = gross_of(w.intrinsic_paise);
                let sold = gross_of(w.worst_traded_paise);
                prop_assert_eq!(w.gross_paise, gross_of(w.unit_paise));
                match w.net_paise {
                    Some(net) => {
                        prop_assert!(shares > 0 && known);
                        prop_assert!(net <= paid && net <= sold);
                        prop_assert!(net < w.gross_paise);
                    }
                    None => prop_assert_eq!(w.gross_paise, paid.min(sold)),
                }
                if shares > 0 {
                    prop_assert!(w.gross_paise >= -entry);
                }
            }
        }

        /// The two sides of one contract always share the whole move.
        #[test]
        fn proptest_intrinsic_value_call_less_put_is_the_move(
            strike in 1i64..1_000_000_000,
            last in 1i64..1_000_000_000,
        ) {
            let c = intrinsic_value(true, strike, last).expect("fits");
            let p = intrinsic_value(false, strike, last).expect("fits");
            prop_assert_eq!(c - p, last - strike);
            prop_assert!(c == 0 || p == 0);
        }

        /// Any numbers at all: an answer or a refusal, never a panic.
        #[test]
        fn proptest_worth_at_expiry_never_panics(
            call in any::<bool>(),
            strike in any::<i64>(),
            shares in any::<i64>(),
            entry in any::<i64>(),
            last in any::<i64>(),
            low in any::<i64>(),
            high in any::<i64>(),
        ) {
            let _ = worth_at_expiry(&held(call, strike, shares, entry), &prices(last, low, high), Ok(RATES));
        }
    }
}
