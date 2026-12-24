//! Our fees against brutex's `costs` crate, line by line.
//!
//! The expected lines are copied by value from brutex commit
//! `4bbd37df547b38f47a14d8e1b970df85540a395f`, `crates/costs/src/trip.rs`,
//! the first four worked examples (`COSTS_VERIFIED` section 5). `costs` cannot
//! be a dependency: it needs Rust 1.97 and this workspace is on 1.95. When the
//! pin moves, copy them again.
//!
//! # What is the same
//!
//! Every RATE: brokerage Rs 20 an order, exchange charge with the
//! investor-protection fee Rs 3,553 (NSE) and Rs 3,250 (BSE) a crore, SEBI
//! Rs 10 a crore, transaction tax 0.15% of premium sold, stamp duty 0.003% of
//! premium bought, GST 18% on brokerage, exchange charge and SEBI fee. Inside
//! the NSE exchange line brutex splits Rs 3,503 + Rs 50 for the
//! investor-protection fund and our notes (NSE circular FA73061) say
//! Rs 3,552.99 + Rs 0.01; the sum, all that is ever charged, is the same.
//!
//! # What differs: only the rounding, and brutex is cheaper by a paisa at most
//!
//! | Line | brutex `costs` | here |
//! |---|---|---|
//! | exchange, investor fund, SEBI | each order rounded UP to the paisa | the day's turnover, nearest paisa |
//! | transaction tax, stamp duty | rounded UP to the rupee | nearest rupee |
//! | GST | down to the paisa, then UP to the rupee | nearest paisa |
//!
//! That first step down is the one way brutex can be the cheaper one: when the
//! GST is a whole number of rupees and at least half a paisa, by one paisa.
//!
//! brutex rounds against the trade on purpose, for its backtests. Ours is the
//! rounding of Dhan's own calculator (`bill.rs`,
//! `test_day_bill_matches_the_captured_calculator_lines`), so ours is kept
//! for the paper books.

use proptest::prelude::*;

use super::bill::{ChargeBill, DayTotals, day_bill};
use super::rates::test_support::nse_card;
use super::rates::{OptionRates, RateCard, check_card};

/// The investor-protection fund's part of the exchange line, paise a crore.
/// brutex rounds it apart (Rs 50 on NSE, zero on BSE, which it marks as not
/// confirmed).
const NSE_FUND_PPB: i64 = 5_000;
const BSE_FUND_PPB: i64 = 0;

/// The BSE card of `config/base.toml` as numbers. Production refuses it while
/// its `unverified` note stands; the sums can still be compared.
fn bse_card() -> RateCard {
    let mut c = super::rates::test_support::nse_config();
    c.segment = "BSE_FNO".to_owned();
    c.exchange_paise_per_crore = 325_000;
    check_card(&c).expect("good card")
}

/// The fee lines with brutex's rounding on OUR rates.
fn brutex_rounding(r: &OptionRates, fund_ppb: i64, buy: i64, sell: i64) -> [i64; 7] {
    const PPB: i128 = 1_000_000_000;
    let up = |n: i128, d: i128| (n + d - 1).div_euclid(d);
    let levy = |value: i64, ppb: i64| up(i128::from(value) * i128::from(ppb), PPB);
    let both = |ppb: i64| levy(buy, ppb) + levy(sell, ppb);
    let to_rupee = |paise: i128| up(paise, 100) * 100;
    let tax =
        |value: i64, ppb: i64| to_rupee((i128::from(value) * i128::from(ppb)).div_euclid(PPB));
    let brokerage = i128::from(r.brokerage_paise_per_order) * 2;
    let exchange = both(r.exchange_ppb - fund_ppb);
    let sebi = both(r.sebi_ppb);
    let fund = both(fund_ppb);
    let base = brokerage + exchange + sebi + fund;
    let gst = to_rupee((base * i128::from(r.gst_bps)).div_euclid(10_000));
    [
        brokerage,
        tax(sell, r.stt_sell_ppb),
        exchange,
        sebi,
        fund,
        tax(buy, r.stamp_buy_ppb),
        gst,
    ]
    .map(|line| i64::try_from(line).expect("fits"))
}

fn ours(r: &OptionRates, units: i64, buy: i64, sell: i64) -> ChargeBill {
    let day = DayTotals::default()
        .with_fill(true, units, buy, true)
        .and_then(|t| t.with_fill(false, units, sell, true))
        .expect("totals");
    day_bill(r, &day).expect("bill")
}

/// brutex less ours, line by line: exchange with the fund, SEBI, tax, stamp,
/// GST. Brokerage is asserted equal.
fn difference(b: &[i64; 7], o: &ChargeBill) -> [i64; 5] {
    assert_eq!(b[0], o.brokerage_paise, "brokerage");
    [
        b[2] + b[4] - o.exchange_paise,
        b[3] - o.sebi_paise,
        b[1] - o.stt_paise,
        b[5] - o.stamp_paise,
        b[6] - o.gst_paise,
    ]
}

struct Golden {
    name: &'static str,
    bse: bool,
    units: i64,
    /// Buy and sell value, paise, with brutex's one-tick-worse fills.
    buy: i64,
    sell: i64,
    /// brokerage, tax, exchange, SEBI, fund, stamp, GST.
    lines: [i64; 7],
    total: i64,
    /// Our total for the same two values.
    our_total: i64,
}

const GOLDEN: [Golden; 4] = [
    Golden {
        name: "1: NIFTY, 1 lot of 65, 100 to 120",
        bse: false,
        units: 65,
        buy: 650_325,
        sell: 779_675,
        lines: [4_000, 1_200, 502, 2, 8, 100, 900],
        total: 6_712,
        our_total: 6_521,
    },
    Golden {
        name: "2: NIFTY, 5 lots, 100 to 120",
        bse: false,
        units: 325,
        buy: 3_251_625,
        sell: 3_898_375,
        lines: [4_000, 5_900, 2_506, 8, 37, 100, 1_200],
        total: 13_751,
        our_total: 13_625,
    },
    Golden {
        name: "3: BANKNIFTY, 1 lot of 30, 50 to 60",
        bse: false,
        units: 30,
        buy: 150_150,
        sell: 179_850,
        lines: [4_000, 300, 117, 2, 2, 100, 800],
        total: 5_321,
        our_total: 5_158,
    },
    Golden {
        name: "4: SENSEX, 1 lot of 20, 80 to 100",
        bse: true,
        units: 20,
        buy: 160_100,
        sell: 199_900,
        lines: [4_000, 300, 118, 2, 0, 100, 800],
        total: 5_320,
        our_total: 5_158,
    },
];

#[test]
fn test_our_rates_with_brutex_rounding_give_brutex_lines_to_the_paisa() {
    for g in &GOLDEN {
        let (card, fund) = if g.bse {
            (bse_card(), BSE_FUND_PPB)
        } else {
            (nse_card(), NSE_FUND_PPB)
        };
        let lines = brutex_rounding(&card.rates, fund, g.buy, g.sell);
        assert_eq!(lines, g.lines, "{}", g.name);
        assert_eq!(lines.iter().sum::<i64>(), g.total, "{}", g.name);
        let o = ours(&card.rates, g.units, g.buy, g.sell);
        assert_eq!(o.total_paise(), g.our_total, "{}", g.name);
        assert_eq!(
            difference(&lines, &o).iter().sum::<i64>(),
            g.total - g.our_total,
            "{}: nothing but these lines differs",
            g.name
        );
    }
}

/// GST of Rs 873 and a bit over half a paisa: brutex drops the bit, we round it
/// up, and every other line is exact on both sides.
#[test]
fn test_regression_brutex_gst_can_be_one_paisa_under_ours() {
    let r = nse_card().rates;
    let (buy, sell) = (10_000_000, 1_340_000_000);
    let lines = brutex_rounding(&r, NSE_FUND_PPB, buy, sell);
    assert_eq!(
        difference(&lines, &ours(&r, 1, buy, sell)),
        [0, 0, 0, 0, -1]
    );
}

proptest! {
    /// On any trade brutex is cheaper by a paisa of GST at most, and dearer
    /// by no more than its rounding can add: 4 paise of exchange fees, 2 of
    /// SEBI, and a rupee each of tax, stamp and GST (the GST on those paise
    /// included).
    #[test]
    fn proptest_brutex_differs_by_its_rounding_and_no_more(
        buy in 1i64..100_000_000_000, sell in 1i64..100_000_000_000,
    ) {
        let r = nse_card().rates;
        let gap = difference(&brutex_rounding(&r, NSE_FUND_PPB, buy, sell), &ours(&r, 1, buy, sell));
        for (line, bounds) in gap.into_iter().zip([0..=4, 0..=2, 0..=100, 0..=100, -1..=100]) {
            prop_assert!(bounds.contains(&line), "{:?}", gap);
        }
    }
}
