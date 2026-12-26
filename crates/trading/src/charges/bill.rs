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

/// `n / d` rounded half up, for `n >= 0` and `d > 0`. `None` on overflow or
/// invalid input.
const fn half_up(n: i128, d: i128) -> Option<i128> {
    if n < 0 || d <= 0 {
        return None;
    }
    let Some(two_n) = n.checked_mul(2) else {
        return None;
    };
    let Some(num) = two_n.checked_add(d) else {
        return None;
    };
    let Some(den) = d.checked_mul(2) else {
        return None;
    };
    Some(num / den)
}

/// The whole day's bill for one contract. Exchange and SEBI fees on turnover,
/// each to the paisa; STT on the premium sold and stamp duty on the premium
/// bought, each to the paisa and then once to the rupee; GST on brokerage +
/// exchange + SEBI fee, to the paisa. `None` when rates or totals are out of
/// range, negative, or any intermediate/total sum overflows. O(1).
#[must_use]
pub fn day_bill(rates: &OptionRates, t: &DayTotals) -> Option<ChargeBill> {
    if !t.is_sane() || !rates.is_sane() {
        return None;
    }
    let buy = i128::from(t.buy_value_paise);
    let sell = i128::from(t.sell_value_paise);
    let turnover = buy.checked_add(sell)?;
    let part = |value: i128, ppb: i64| -> Option<i128> {
        half_up(value.checked_mul(i128::from(ppb))?, PPB)
    };
    let to_rupee = |paise: i128| -> Option<i128> {
        half_up(paise, PAISE_PER_RUPEE)?.checked_mul(PAISE_PER_RUPEE)
    };
    let brokerage =
        i128::from(rates.brokerage_paise_per_order).checked_mul(i128::from(t.orders))?;
    let exchange = part(turnover, rates.exchange_ppb)?;
    let sebi = part(turnover, rates.sebi_ppb)?;
    let stt = to_rupee(part(sell, rates.stt_sell_ppb)?)?;
    let stamp = to_rupee(part(buy, rates.stamp_buy_ppb)?)?;
    let gst_base = brokerage.checked_add(exchange)?.checked_add(sebi)?;
    let gst = half_up(gst_base.checked_mul(i128::from(rates.gst_bps))?, BPS)?;
    let total = brokerage
        .checked_add(exchange)?
        .checked_add(sebi)?
        .checked_add(stt)?
        .checked_add(stamp)?
        .checked_add(gst)?;
    // The whole bill must fit, not only each line.
    i64::try_from(total).ok()?;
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
    if !t.is_sane() || !rates.is_sane() {
        return None;
    }
    let open = t.buy_units.checked_sub(t.sell_units)?;
    if open == 0 {
        return Some(0);
    }
    let (value, units) = price;
    if value <= 0 || units <= 0 {
        return None;
    }
    let n = i128::from(open.checked_abs()?).checked_mul(i128::from(value))?;
    let exit_value = i64::try_from(half_up(n, i128::from(units))?).ok()?.max(1);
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

    #[test]
    fn test_wave42_option_rates_validation_and_overflow_safety() {
        use crate::charges::ledger::{ChargeLedger, ChargeSnapshot, ChargeSnapshotRow};
        use crate::charges::rates::test_support::nse_config;
        use crate::charges::rates::{ChargeRefusal, MAX_RATE_CARDS, check_cards, resolve};
        use crate::safety_state::{
            SAFETY_STATE_SCHEMA_VERSION, TradingSafetyState, validate_state_semantics,
        };
        use chrono::NaiveDate;
        use tickvault_common::charges_config::ChargesConfig;
        use tickvault_common::types::ExchangeSegment;

        const MAX_BROKERAGE_PAISE: i64 = 100_000;
        const MAX_RATE_PPB: i64 = 100_000_000;
        const MAX_GST_BPS: i64 = 10_000;

        // 1. Direct boundary checks on all 6 OptionRates fields in OptionRates::is_sane().
        let base = OptionRates {
            version: 2_026_040_101,
            brokerage_paise_per_order: 0,
            exchange_ppb: 0,
            sebi_ppb: 0,
            stt_sell_ppb: 0,
            stamp_buy_ppb: 0,
            gst_bps: 0,
        };
        assert!(base.is_sane());
        let max_valid = OptionRates {
            version: 2_026_040_101,
            brokerage_paise_per_order: MAX_BROKERAGE_PAISE,
            exchange_ppb: MAX_RATE_PPB,
            sebi_ppb: MAX_RATE_PPB,
            stt_sell_ppb: MAX_RATE_PPB,
            stamp_buy_ppb: MAX_RATE_PPB,
            gst_bps: MAX_GST_BPS,
        };
        assert!(max_valid.is_sane());

        let invalid_rates = [
            OptionRates {
                brokerage_paise_per_order: -1,
                ..base
            },
            OptionRates {
                brokerage_paise_per_order: MAX_BROKERAGE_PAISE + 1,
                ..base
            },
            OptionRates {
                exchange_ppb: -1,
                ..base
            },
            OptionRates {
                exchange_ppb: MAX_RATE_PPB + 1,
                ..base
            },
            OptionRates {
                sebi_ppb: -1,
                ..base
            },
            OptionRates {
                sebi_ppb: MAX_RATE_PPB + 1,
                ..base
            },
            OptionRates {
                stt_sell_ppb: -1,
                ..base
            },
            OptionRates {
                stt_sell_ppb: MAX_RATE_PPB + 1,
                ..base
            },
            OptionRates {
                stamp_buy_ppb: -1,
                ..base
            },
            OptionRates {
                stamp_buy_ppb: MAX_RATE_PPB + 1,
                ..base
            },
            OptionRates {
                gst_bps: -1,
                ..base
            },
            OptionRates {
                gst_bps: MAX_GST_BPS + 1,
                ..base
            },
            OptionRates {
                version: 1,
                brokerage_paise_per_order: i64::MAX,
                exchange_ppb: i64::MAX,
                sebi_ppb: i64::MAX,
                stt_sell_ppb: i64::MAX,
                stamp_buy_ppb: i64::MAX,
                gst_bps: i64::MAX,
            },
        ];
        let small_totals = DayTotals {
            buy_units: 75,
            sell_units: 0,
            buy_value_paise: 100_000,
            sell_value_paise: 0,
            orders: 1,
        };
        for bad in &invalid_rates {
            assert!(!bad.is_sane(), "must reject insane rates: {bad:?}");
            assert_eq!(day_bill(bad, &small_totals), None);
            assert_eq!(exit_estimate_paise(bad, &small_totals, (100_000, 75)), None);
        }

        // 2. Checked arithmetic inside half_up/day_bill never panics on extreme totals.
        let extreme_totals = DayTotals {
            buy_units: 2,
            sell_units: 1,
            buy_value_paise: i64::MAX - 1,
            sell_value_paise: i64::MAX - 1,
            orders: i64::MAX - 1,
        };
        assert_eq!(day_bill(&max_valid, &extreme_totals), None);
        assert_eq!(
            exit_estimate_paise(&max_valid, &extreme_totals, (i64::MAX - 1, 1)),
            None
        );

        // 3. ChargeLedger::restore rejects insane rates AND flat rows with exit_paise > 0.
        let mut ledger = ChargeLedger::new(vec![nse_card()], true);
        let bad_rate_snap = ChargeSnapshot {
            refused: 0,
            rows: vec![ChargeSnapshotRow {
                security_id: 5001,
                segment: ExchangeSegment::NseFno,
                rates: invalid_rates[0],
                totals: small_totals,
                exit_paise: 100,
            }],
            unknown: vec![],
            ledger_unknown: false,
        };
        assert!(
            !ledger.restore(&bad_rate_snap, []),
            "insane rates row must fail restore"
        );
        assert!(ledger.is_unknown(5001, ExchangeSegment::NseFno));
        assert!(ledger.refused() >= 1);

        let flat_nonzero_exit = ChargeSnapshot {
            refused: 0,
            rows: vec![ChargeSnapshotRow {
                security_id: 5001,
                segment: ExchangeSegment::NseFno,
                rates: nse_card().rates,
                totals: DayTotals {
                    buy_units: 75,
                    sell_units: 75,
                    buy_value_paise: 100_000,
                    sell_value_paise: 105_000,
                    orders: 2,
                },
                exit_paise: 2_500,
            }],
            unknown: vec![],
            ledger_unknown: false,
        };
        assert!(
            !ledger.restore(&flat_nonzero_exit, []),
            "flat row with non-zero exit_paise must be rejected on restore"
        );
        assert!(ledger.is_unknown(5001, ExchangeSegment::NseFno));

        // 4. validate_state_semantics rejects both corrupt charge snapshots.
        let risk_base = crate::risk::RiskEngine::new(2.0, 100, 1_000_000.0).snapshot_safety_state();
        let oms_base = crate::safety_state::OmsSafetySnapshot {
            order_budget: crate::oms::rate_limiter::OrderBudget::new().snapshot(),
            paper_order_counter: 0,
            halt: None,
            active_orders: vec![],
            order_no_aliases: vec![],
            multi_slice_correlations: vec![],
            booked_baselines: Vec::new(),
        };
        let mut state = TradingSafetyState {
            schema_version: SAFETY_STATE_SCHEMA_VERSION,
            ist_day_ordinal: 20_800,
            reset_epoch: 20_799,
            saved_at_epoch_secs: 1_796_200_000,
            risk: risk_base,
            oms: oms_base,
        };
        state.risk.charges = bad_rate_snap;
        assert!(validate_state_semantics(&state).is_err());
        state.risk.charges = flat_nonzero_exit;
        assert!(validate_state_semantics(&state).is_err());

        // 5. check_cards with > MAX_RATE_CARDS inserts refusing stand-in cards covering
        // dropped segments from earliest effective_from (not silently dropping card #33+).
        let mut cards = Vec::with_capacity(MAX_RATE_CARDS + 2);
        for i in 0..MAX_RATE_CARDS {
            let day = NaiveDate::from_ymd_opt(2025, 1, 1)
                .expect("date")
                .checked_add_days(chrono::Days::new(i as u64))
                .expect("date");
            let mut c = nse_config();
            c.effective_from = day.format("%Y-%m-%d").to_string();
            c.valid_until = "2026-12-31".to_owned();
            c.revision = 1;
            cards.push(c);
        }
        // Card #33 (dropped) is a newer BSE_FNO card effective 2026-06-01.
        let mut bse_dropped = nse_config();
        bse_dropped.segment = "BSE_FNO".to_owned();
        bse_dropped.effective_from = "2026-06-01".to_owned();
        bse_dropped.valid_until = "2026-12-31".to_owned();
        cards.push(bse_dropped);
        // Card #34 (dropped) is a newer NSE_FNO fee update effective 2026-04-01.
        let mut nse_dropped = nse_config();
        nse_dropped.effective_from = "2026-04-01".to_owned();
        nse_dropped.valid_until = "2026-12-31".to_owned();
        cards.push(nse_dropped);

        let (resolved_cards, problems) = check_cards(&ChargesConfig {
            rate_cards: cards,
            ..ChargesConfig::default()
        });
        assert!(
            problems.iter().any(|p| p.contains("only the first")),
            "overflow must be reported: {problems:?}"
        );
        // BSE_FNO on/after 2026-06-01 must be refused via unverified stand-in card.
        assert_eq!(
            resolve(
                &resolved_cards,
                ExchangeSegment::BseFno,
                NaiveDate::from_ymd_opt(2026, 6, 1).expect("date"),
            ),
            Err(ChargeRefusal::RateUnverified),
            "dropped BSE_FNO segment must be refused on/after earliest dropped effective_from"
        );
        // NSE_FNO on/after 2026-04-01 must ALSO be refused by the higher-version stand-in card
        // rather than silently serving stale card #32 from 2025!
        assert_eq!(
            resolve(
                &resolved_cards,
                ExchangeSegment::NseFno,
                NaiveDate::from_ymd_opt(2026, 4, 1).expect("date"),
            ),
            Err(ChargeRefusal::RateUnverified),
            "dropped NSE_FNO update must refuse instead of serving stale earlier card"
        );
        // Earlier NSE_FNO dates strictly before 2026-04-01 remain covered by kept cards.
        assert!(
            resolve(
                &resolved_cards,
                ExchangeSegment::NseFno,
                NaiveDate::from_ymd_opt(2026, 3, 31).expect("date"),
            )
            .is_ok()
        );
    }
}
