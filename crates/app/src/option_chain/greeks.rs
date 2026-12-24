//! The volatility and Greeks of one contract, by brutex's own code
//! (`option_greeks` of `crates/app/src/brutex_tools.rs`).
//!
//! The keeper calls [`greeks_of`] once a minute for every contract that sent
//! something today, near the money or not, on the `tv-option-chain` thread.
//!
//! # What goes in
//!
//! Everything belongs to one moment: when the contract's newest packet came.
//!
//! | Input | What it is |
//! |---|---|
//! | Price | The last trade when it is at most [`TRADE_BELONGS_SECS`] older than that packet, else halfway between buyer and seller, else nothing |
//! | Spot | The share's or index's price when that packet was read, never the spot of now |
//! | Time left | From that packet to the moment the contract stops trading, in seconds; a year is 365 days |
//! | Interest | `[greeks] risk_free_rate`, a once-a-year rate from 0 to [`HIGHEST_YEARLY_RATE`], turned into the continuous rate brutex takes: `ln(1 + rate)` |
//! | Dividend | None |
//!
//! # Cost
//!
//! Finding a volatility is a search, **not O(1)**; brutex stops it at 75 tries
//! of its formula. Measured 2026-12-24 on the x86 development machine, one
//! core, 22,048 contracts of a whole-market shape: 69 to 102 ms a picture (3.1
//! to 4.6 microseconds a contract, 99 in 100 under 10). About two in three
//! needed the full 75. So a picture is under a quarter of a second even if
//! all of them do, once a minute, and one slice of 512 contracts holds the
//! core for about 2 to 5 ms. Not measured on the production server, where
//! this thread takes the background core with every other app thread
//! (`TICKVAULT_BACKGROUND_CORE=0`) and the frame drain has the other one.
//!
//! # Limits
//!
//! - The spot is used, not the future, with one interest rate for all. A real
//!   future is usually priced below 10% a year, so a call's volatility comes
//!   out lower than its put's, and some deep calls trade below what the
//!   formula allows and get no answer ("the price does not fit this strike").
//! - When the share's or index's price stops for more than
//!   [`SPOT_BELONGS_SECS`] while its own market is open (its feed is down, or
//!   nobody trades it), its options get no numbers. Shares and indices stop at
//!   15:30 and their options trade to 15:45: in those minutes the last price
//!   there was is used, and the group's `spot_trade_ist_secs` says when it was.
//!   In a Muhurat evening a stopped price is not noticed.
//! - Far in the money, one tick of the price is worth many points of
//!   volatility, so the volatility there is rough.
//! - An option of another exchange has no recorded closing time, so it has no
//!   Greeks.

use std::sync::OnceLock;

use tickvault_common::constants::CAS_WINDOW_OPEN_SECS_OF_DAY_IST;
use tickvault_common::option_chain::greeks::{Greeks, PriceFrom};
use tickvault_common::option_chain::{ChainRow, Known, Unknown};
use tracing::warn;

use crate::brutex_tools::{OptionQuote, known_answer_mismatches, option_greeks};

const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;

/// The highest yearly interest rate believed: 0.5 is 50%. `10` typed for 10%
/// gives no Greeks instead of wrong ones.
pub const HIGHEST_YEARLY_RATE: f64 = 0.5;

/// A share's or index's price older than this, counted back from the
/// contract's newest packet, is not the price of that moment.
pub const SPOT_BELONGS_SECS: i64 = 60;

/// A last trade older than this, counted back from the contract's newest
/// packet, does not belong with that packet's spot.
pub const TRADE_BELONGS_SECS: i64 = 5;

/// Two ticks. A gap between buyer and seller up to this is never too wide,
/// however cheap the option.
const NARROW_GAP_PAISE: i64 = 10;

/// What a contract's group knows and the contract does not.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GreeksInput {
    /// Now, IST epoch nanoseconds.
    pub now_ist_ns: i64,
    /// When the contracts stop trading for good, IST epoch seconds.
    pub ends_ist_secs: Known<i64>,
    /// `[greeks] risk_free_rate`, once a year, as a decimal. brutex takes the
    /// continuous rate: `ln(1 + yearly_rate)`.
    pub yearly_rate: f64,
    /// When the share or index last traded, seen as the picture is made, so
    /// never earlier than it was at the packet.
    pub spot_traded_ist_secs: Option<i64>,
}

/// Whether a spot last traded at `traded` was already old at `at` (both IST
/// epoch seconds). From 15:30 no share or index trades, so its age is counted
/// to 15:30. O(1).
#[must_use]
pub fn spot_had_stopped(at: i64, traded: i64) -> bool {
    let last_trading =
        at.saturating_sub(at.rem_euclid(SECS_PER_DAY)) + i64::from(CAS_WINDOW_OPEN_SECS_OF_DAY_IST);
    at.min(last_trading).saturating_sub(traded) > SPOT_BELONGS_SECS
}

/// The price a contract is judged by, paise, or why there is none to trust.
/// Halfway drops half a paisa.
///
/// Halfway needs a buyer and a seller who are not past each other, and a gap
/// no wider than the buyer's own price: past that, halfway says nothing. O(1).
pub fn price_to_use(row: &ChainRow) -> Known<(i64, PriceFrom)> {
    let at = row
        .updated_ist_ns
        .ok_or(Unknown::NoPacketYet)?
        .div_euclid(NANOS_PER_SEC);
    if let (Some(last), Some(traded)) = (row.last_paise, row.last_trade_ist_secs)
        && at.saturating_sub(traded) <= TRADE_BELONGS_SECS
    {
        return Ok((last, PriceFrom::Trade));
    }
    let (Some(bid), Some(ask)) = (row.bid_paise, row.ask_paise) else {
        return Err(Unknown::NoUsablePrice);
    };
    match ask.checked_sub(bid) {
        Some(gap) if bid > 0 && (0..=bid.max(NARROW_GAP_PAISE)).contains(&gap) => {
            Ok((bid + gap / 2, PriceFrom::Middle))
        }
        _ => Err(Unknown::SidesTooFarApart),
    }
}

/// Whether brutex's code gives its known answers on this machine. Worked out
/// once; a wrong answer means no Greeks at all, said once.
fn calculator_is_right() -> bool {
    static RIGHT: OnceLock<bool> = OnceLock::new();
    *RIGHT.get_or_init(|| {
        let wrong = known_answer_mismatches();
        if let Some(first) = wrong.first() {
            warn!(
                source = "option_chain_calculator_wrong",
                wrong = wrong.len(),
                first = %first,
                "option chain: brutex's calculator gave a wrong known answer on this machine; \
                 no volatility or Greeks are shown or saved"
            );
        }
        wrong.is_empty()
    })
}

/// The Greeks of `row`, worked out from its own price and the spot of that same
/// moment (`row.spot_then_paise`), or why there are none. See the module docs
/// for the inputs and the cost.
pub fn greeks_of(row: &ChainRow, input: &GreeksInput) -> Known<Greeks> {
    let ends = input.ends_ist_secs?;
    if !(0.0..=HIGHEST_YEARLY_RATE).contains(&input.yearly_rate) || !calculator_is_right() {
        return Err(Unknown::NotWorkedOut);
    }
    let at = row.updated_ist_ns.ok_or(Unknown::NoPacketYet)?;
    let at = at.div_euclid(NANOS_PER_SEC);
    let (price_paise, price_from) = price_to_use(row)?;
    if input
        .spot_traded_ist_secs
        .is_some_and(|traded| spot_had_stopped(at, traded))
    {
        return Err(Unknown::SpotStopped);
    }
    let spot_paise = row.spot_then_paise.ok_or(Unknown::NoSpot)?;
    let secs_to_expiry = ends.saturating_sub(at);
    if secs_to_expiry <= 0 {
        return Err(Unknown::Expired);
    }
    let g = option_greeks(&OptionQuote {
        spot_paise,
        strike_paise: row.strike_paise,
        premium_paise: price_paise,
        secs_to_expiry,
        yearly_rate: input.yearly_rate.ln_1p(),
        leg: row.leg,
    })
    // Time and spot are good here, so what is left is a price no volatility
    // can make, or one that every volatility makes.
    .map_err(|_| Unknown::PriceImpossible)?;
    Ok(Greeks {
        implied_volatility: g.implied_volatility,
        delta: g.delta,
        gamma: g.gamma,
        vega_per_vol_point: g.vega_per_vol_point,
        theta_per_day: g.theta_per_day,
        rho_per_rate_point: g.rho_per_rate_point,
        price_paise,
        price_from,
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use tickvault_common::moneyness::{Moneyness, OptionLeg};
    use tickvault_common::option_chain::blank_row;

    use super::*;
    use crate::brutex_tools::strike_steps;

    /// 24 Dec 2026 10:00:00 IST, IST epoch seconds.
    const AT: i64 = 1_798_106_400;

    fn near(got: f64, want: f64, within: f64) -> bool {
        (got - want).abs() <= within
    }

    /// A contract that traded at `price` in the second its newest packet came.
    fn traded(strike: i64, leg: OptionLeg, spot: i64, price: i64) -> ChainRow {
        ChainRow {
            last_paise: Some(price),
            last_trade_ist_secs: Some(AT),
            updated_ist_ns: Some(AT * NANOS_PER_SEC),
            spot_then_paise: Some(spot),
            ..blank_row(1, strike, leg)
        }
    }

    fn ending_in(secs: i64, yearly_rate: f64) -> GreeksInput {
        GreeksInput {
            now_ist_ns: AT * NANOS_PER_SEC,
            ends_ist_secs: Ok(AT + secs),
            yearly_rate,
            spot_traded_ist_secs: Some(AT),
        }
    }

    /// brutex's anchor: one strike of a real Dhan option chain, both sides
    /// (`crates/greeks/tests/vendor_anchor.rs` at the pinned commit). Dhan
    /// published volatility, delta, gamma, theta and vega; brutex's fit of them
    /// gives the spot, strike, time and rate used here, and the price is the
    /// formula's own, rounded to a paisa.
    #[test]
    fn test_greeks_of_gives_what_dhan_published_for_brutexs_anchor() {
        struct Side {
            row: ChainRow,
            continuous_rate: f64,
            /// Volatility, delta, gamma, theta a day, vega a point.
            dhan: [f64; 5],
        }
        for side in [
            Side {
                row: traded(2_585_828, OptionLeg::Ce, 2_585_119, 13_419),
                continuous_rate: 0.094_619_123_420_128_57,
                dhan: [
                    0.097_891_937_982_808_68,
                    0.53871,
                    0.00132,
                    -15.1539,
                    12.2025,
                ],
            },
            Side {
                row: traded(2_579_172, OptionLeg::Pe, 2_578_101, 13_261),
                continuous_rate: 0.104_617_688_644_139_48,
                dhan: [
                    0.119_393_372_519_849_34,
                    -0.46732,
                    0.00109,
                    -10.61131,
                    12.18593,
                ],
            },
        ] {
            // brutex's fit: 5.158 calendar days.
            let input = ending_in(445_682, side.continuous_rate.exp_m1());
            let g = greeks_of(&side.row, &input).expect("a normal quote");
            let got = [
                g.implied_volatility,
                g.delta,
                g.gamma,
                g.theta_per_day,
                g.vega_per_vol_point,
            ];
            for ((got, want), within) in got
                .into_iter()
                .zip(side.dhan)
                .zip([1e-5, 1e-4, 1e-5, 5e-3, 5e-3])
            {
                assert!(
                    near(got, want, within),
                    "{:?}: got {got}, Dhan {want}",
                    side.row.leg
                );
            }
            // Dhan prints no rho; brutex does. A call gains with the rate.
            assert_eq!(g.rho_per_rate_point > 0.0, side.row.leg == OptionLeg::Ce);
            assert_eq!(g.price_from, PriceFrom::Trade);
            assert_eq!(Some(g.price_paise), side.row.last_paise);
        }
    }

    /// The rate goes in once a year and is used as `ln(1 + rate)`: the answer is
    /// brutex's own at that rate, bit for bit.
    #[test]
    fn test_greeks_of_is_brutexs_answer_at_the_continuous_rate() {
        let row = traded(2_455_000, OptionLeg::Ce, 2_453_640, 15_000);
        let quote = OptionQuote {
            spot_paise: 2_453_640,
            strike_paise: 2_455_000,
            premium_paise: 15_000,
            secs_to_expiry: 604_800,
            yearly_rate: 0.10_f64.ln_1p(),
            leg: OptionLeg::Ce,
        };
        let want = option_greeks(&quote).expect("a normal quote");
        let got = greeks_of(&row, &ending_in(604_800, 0.10)).expect("a normal quote");
        assert_eq!(
            got.implied_volatility.to_bits(),
            want.implied_volatility.to_bits()
        );
        assert_eq!(got.theta_per_day.to_bits(), want.theta_per_day.to_bits());
        let simple = option_greeks(&OptionQuote {
            yearly_rate: 0.10,
            ..quote
        })
        .expect("a normal quote");
        assert!(!near(
            got.implied_volatility,
            simple.implied_volatility,
            1e-6
        ));
    }

    /// The time left is counted from the contract's own packet, not from now.
    #[test]
    fn test_greeks_of_uses_the_time_and_spot_of_the_packet() {
        let mut row = traded(2_455_000, OptionLeg::Ce, 2_453_640, 1_500);
        let fresh = greeks_of(&row, &ending_in(3_600, 0.10));
        let late = GreeksInput {
            now_ist_ns: (AT + 3_000) * NANOS_PER_SEC,
            ..ending_in(3_600, 0.10)
        };
        assert_eq!(greeks_of(&row, &late), fresh, "now does not move it");
        row.updated_ist_ns = Some((AT + 4) * NANOS_PER_SEC);
        assert_ne!(greeks_of(&row, &late), fresh, "its own packet does");
    }

    #[test]
    fn test_greeks_of_says_why_there_is_no_answer() {
        let row = traded(2_455_000, OptionLeg::Ce, 2_453_640, 15_000);
        let input = ending_in(604_800, 0.10);
        assert!(greeks_of(&row, &input).is_ok());
        for why in [Unknown::Expired, Unknown::NoClosingTime] {
            let unknown_end = GreeksInput {
                ends_ist_secs: Err(why),
                ..input
            };
            assert_eq!(greeks_of(&row, &unknown_end), Err(why));
        }
        let with = |change: fn(&mut ChainRow)| {
            let mut r = row.clone();
            change(&mut r);
            greeks_of(&r, &input)
        };
        assert_eq!(with(|r| r.updated_ist_ns = None), Err(Unknown::NoPacketYet));
        assert_eq!(with(|r| r.last_paise = None), Err(Unknown::NoUsablePrice));
        assert_eq!(with(|r| r.spot_then_paise = None), Err(Unknown::NoSpot));
        // Below what the strike is worth at once, and above the index itself.
        assert_eq!(
            with(|r| r.strike_paise = 2_000_000),
            Err(Unknown::PriceImpossible)
        );
        assert_eq!(
            with(|r| r.last_paise = Some(2_500_000)),
            Err(Unknown::PriceImpossible)
        );
        // The last second counts, the closing second does not.
        assert!(
            greeks_of(
                &traded(2_455_000, OptionLeg::Pe, 2_453_640, 1_400),
                &ending_in(1, 0.0)
            )
            .is_ok()
        );
        assert_eq!(greeks_of(&row, &ending_in(0, 0.10)), Err(Unknown::Expired));
        assert_eq!(greeks_of(&row, &ending_in(-1, 0.10)), Err(Unknown::Expired));
        // Halfway is no price either when the two sides are far apart.
        assert_eq!(
            with(|r| (r.last_paise, r.bid_paise, r.ask_paise) = (None, Some(100), Some(900))),
            Err(Unknown::SidesTooFarApart)
        );
        // A rate that is not one is refused, not guessed: 10 is not 10%.
        for rate in [-0.01, 0.51, 10.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                greeks_of(&row, &ending_in(604_800, rate)),
                Err(Unknown::NotWorkedOut),
                "{rate}"
            );
        }
        for rate in [0.0, HIGHEST_YEARLY_RATE] {
            assert_ne!(
                greeks_of(&row, &ending_in(604_800, rate)),
                Err(Unknown::NotWorkedOut),
                "{rate}"
            );
        }
    }

    /// The share's feed is down and its options go on: no numbers.
    #[test]
    fn test_greeks_of_refuses_a_spot_that_had_stopped() {
        let row = traded(2_455_000, OptionLeg::Ce, 2_453_640, 15_000);
        let with_spot_at = |at: Option<i64>| {
            greeks_of(
                &row,
                &GreeksInput {
                    spot_traded_ist_secs: at,
                    ..ending_in(604_800, 0.10)
                },
            )
        };
        assert!(with_spot_at(Some(AT - SPOT_BELONGS_SECS)).is_ok());
        assert_eq!(
            with_spot_at(Some(AT - SPOT_BELONGS_SECS - 1)),
            Err(Unknown::SpotStopped)
        );
        // Stopped then and now: that is the reason, not "no price yet".
        let unpaired = ChainRow {
            spot_then_paise: None,
            ..row.clone()
        };
        let input = |at| GreeksInput {
            spot_traded_ist_secs: Some(at),
            ..ending_in(604_800, 0.10)
        };
        assert_eq!(
            greeks_of(&unpaired, &input(AT - SPOT_BELONGS_SECS - 1)),
            Err(Unknown::SpotStopped)
        );
        assert_eq!(
            greeks_of(&unpaired, &input(AT + 40)),
            Err(Unknown::NoSpot),
            "it had stopped, and trades again"
        );
        // It traded again after the packet, or nobody can say when.
        assert!(with_spot_at(Some(AT + 40)).is_ok());
        assert!(with_spot_at(None).is_ok());
    }

    #[test]
    fn test_spot_had_stopped_counts_to_the_end_of_share_trading() {
        // AT is 10:00:00; share trading ends at 15:30:00.
        let end = AT + 5 * 3_600 + 1_800;
        assert_eq!(end.rem_euclid(SECS_PER_DAY), 55_800);
        // Options trade on to 15:45 on the last price there was.
        for later in [0, 60, 899, 3_600] {
            assert!(!spot_had_stopped(end + later, end - 1), "{later}");
            assert!(!spot_had_stopped(end + later, end - SPOT_BELONGS_SECS));
            // It had stopped before the end.
            assert!(spot_had_stopped(end + later, end - SPOT_BELONGS_SECS - 1));
        }
        // Yesterday's price in the morning, and a clock at the edge of time.
        assert!(spot_had_stopped(AT, AT - SECS_PER_DAY));
        assert!(!spot_had_stopped(AT, i64::MAX));
        assert!(spot_had_stopped(AT, i64::MIN));
    }

    #[test]
    fn test_price_to_use_takes_a_trade_of_the_same_moment_else_halfway() {
        let mut row = ChainRow {
            bid_paise: Some(9_900),
            ask_paise: Some(10_000),
            ..traded(2_455_000, OptionLeg::Ce, 2_453_640, 15_000)
        };
        let mut at = |traded: i64| {
            row.last_trade_ist_secs = Some(traded);
            price_to_use(&row)
        };
        let trade = Ok((15_000, PriceFrom::Trade));
        let middle = Ok((9_950, PriceFrom::Middle));
        assert_eq!(at(AT), trade);
        assert_eq!(at(AT - TRADE_BELONGS_SECS), trade);
        assert_eq!(at(AT - TRADE_BELONGS_SECS - 1), middle);
        assert_eq!(
            at(AT + 1),
            trade,
            "a clock a second apart is the same moment"
        );
        row.last_paise = None;
        assert_eq!(price_to_use(&row), middle, "never traded today");
        row.updated_ist_ns = None;
        assert_eq!(price_to_use(&row), Err(Unknown::NoPacketYet));
    }

    #[test]
    fn test_price_to_use_refuses_a_book_halfway_says_nothing_about() {
        let of = |bid: Option<i64>, ask: Option<i64>| {
            let row = ChainRow {
                last_paise: None,
                bid_paise: bid,
                ask_paise: ask,
                ..traded(2_455_000, OptionLeg::Ce, 2_453_640, 1)
            };
            price_to_use(&row).map(|(paise, _)| paise)
        };
        let far = Err(Unknown::SidesTooFarApart);
        let gone = Err(Unknown::NoUsablePrice);
        // One tick apart, 5 and 10 paise: the half paisa is dropped.
        assert_eq!(of(Some(5), Some(10)), Ok(7));
        // Two ticks are always narrow; three on a 5 paise option are not.
        assert_eq!(of(Some(5), Some(15)), Ok(10));
        assert_eq!(of(Some(5), Some(20)), far);
        // As wide as the buyer's price, and one paisa more.
        assert_eq!(of(Some(10_000), Some(20_000)), Ok(15_000));
        assert_eq!(of(Some(10_000), Some(20_001)), far);
        assert_eq!(of(Some(10_000), Some(10_000)), Ok(10_000));
        // Buyer above seller, one side gone, nothing, nonsense.
        assert_eq!(of(Some(10_005), Some(10_000)), far);
        assert_eq!(of(None, Some(10_000)), gone);
        assert_eq!(of(Some(10_000), None), gone);
        assert_eq!(of(None, None), gone);
        assert_eq!(of(Some(0), Some(5)), far);
        assert_eq!(of(Some(i64::MIN), Some(i64::MAX)), far);
    }

    /// The keeper counts steps along the listed strikes. Where the strikes are a
    /// plain grid, brutex's own `Moneyness::from_ladder` says the same thing for
    /// every strike, both legs.
    #[test]
    fn test_every_strikes_steps_are_brutexs_own_on_an_even_list() {
        use super::super::fixture::{NIFTY_IDS, chain, facts, packet, ten, today, watched};
        use super::super::keeper::{ChainKeeper, Moment, Spot};
        use super::super::layout::build_layout;
        use tickvault_common::contract_clock::SessionKind;

        let strikes: Vec<i64> = (0..=120).map(|i| 2_250_000 + i * 5_000).collect();
        let ids: Vec<u64> = (NIFTY_IDS..).take(strikes.len() * 2).collect();
        let table = facts(&chain("OPTIDX", "NIFTY", 20_261_229, &strikes, NIFTY_IDS));
        let mut k = ChainKeeper::new(0.10, 5);
        k.roll_to(tickvault_storage::ltt_correction::date_ist_day(today()));
        k.set_layout(build_layout(&table, &watched(&ids), |_| Some((13, 0))));
        for id in &ids {
            k.on_packet(&packet(*id, ten(), 150.0, 650), Some(2_453_640));
        }
        let moment = Moment {
            now_ist_ns: (ten() + 62) * NANOS_PER_SEC,
            minute_ist_secs: ten(),
            session: SessionKind::Regular,
            packets_missed: 0,
        };
        for (spot, atm) in [
            (2_453_640, 2_455_000),
            // Halfway goes to the higher strike.
            (2_452_500, 2_455_000),
            (2_452_499, 2_450_000),
        ] {
            let spot = Some(Spot {
                paise: spot,
                trade_ist_secs: ten(),
            });
            let s = k.picture(&moment, |_| spot, None, || {}).expect("a chain");
            assert_eq!(s.rows.len(), 242);
            let (mut answered, mut classes) = (0, [0; 3]);
            for row in &s.rows {
                let brutex =
                    strike_steps(row.strike_paise, atm, 5_000, row.leg).expect("on the grid");
                assert_eq!(row.steps_above_money, Some(brutex.steps_above_money));
                assert_eq!(row.class, brutex.class, "{}", row.contract);
                match row.class {
                    Moneyness::Itm => classes[0] += 1,
                    Moneyness::Atm => classes[1] += 1,
                    Moneyness::Otm => classes[2] += 1,
                    Moneyness::Unknown => panic!("{row:?}"),
                }
                // Every contract is asked, however far from the money.
                match row.greeks {
                    Ok(_) => answered += 1,
                    Err(why) => assert_eq!(why, Unknown::PriceImpossible, "{}", row.contract),
                }
            }
            assert_eq!(classes[1], 2, "one strike, its call and its put");
            assert_eq!(classes[0] + classes[1] + classes[2], 242);
            // Rs.150 fits every strike out of the money.
            assert!(answered >= classes[2], "{answered} of {classes:?}");
        }
        // The keeper says when the spot last traded: one that had stopped gives
        // no contract any numbers.
        let stopped = Some(Spot {
            paise: 2_453_640,
            trade_ist_secs: ten() - SPOT_BELONGS_SECS - 1,
        });
        let s = k
            .picture(&moment, |_| stopped, None, || {})
            .expect("a chain");
        assert!(s.rows.iter().all(|r| r.greeks == Err(Unknown::SpotStopped)));
    }

    /// The normal distribution by its power series; good for the few standard
    /// deviations used here.
    fn cdf(x: f64) -> f64 {
        let (mut term, mut sum) = (x, x);
        for n in 1..200 {
            term *= x * x / f64::from(2 * n + 1);
            sum += term;
        }
        0.5 + sum * (-x * x / 2.0).exp() / std::f64::consts::TAU.sqrt()
    }

    /// Black-Scholes written out again, without brutex's code: price, delta, and
    /// vega per volatility point.
    fn by_hand(s: f64, k: f64, years: f64, rate: f64, vol: f64, leg: OptionLeg) -> (f64, f64, f64) {
        let spread = vol * years.sqrt();
        let d1 = ((s / k).ln() + (rate + vol * vol / 2.0) * years) / spread;
        let owed = k * (-rate * years).exp();
        let vega = s * (-d1 * d1 / 2.0).exp() / std::f64::consts::TAU.sqrt() * years.sqrt() / 100.0;
        let call = s * cdf(d1) - owed * cdf(d1 - spread);
        match leg {
            OptionLeg::Ce => (call, cdf(d1), vega),
            OptionLeg::Pe => (call - s + owed, cdf(d1) - 1.0, vega),
        }
    }

    proptest! {
        /// A price made by the formula written out here comes back as the volatility
        /// it was made with, for any spot, strike, time and leg that pins one.
        #[test]
        fn proptest_greeks_of_finds_the_volatility_a_price_was_made_with(
            spot in 5_000_i64..9_000_000,
            percent_away in -8_i64..=8,
            secs in 3_600_i64..5_000_000,
            vol in 0.08_f64..1.5,
            call in any::<bool>(),
        ) {
            let leg = if call { OptionLeg::Ce } else { OptionLeg::Pe };
            let strike = spot + spot * percent_away / 100;
            let years = secs as f64 / (365.0 * 86_400.0);
            let (price, delta, vega_per_point) = by_hand(
                spot as f64 / 100.0, strike as f64 / 100.0, years, 0.10_f64.ln_1p(), vol, leg,
            );
            let paise = (price * 100.0).round();
            // Half a paisa must be a small part of what one volatility point moves.
            prop_assume!(paise >= 1.0 && vega_per_point > 0.05);
            let row = traded(strike, leg, spot, paise as i64);
            let g = greeks_of(&row, &ending_in(secs, 0.10)).expect("a price the formula made");
            prop_assert!(near(g.implied_volatility, vol, 0.0011), "{} for {vol}", g.implied_volatility);
            prop_assert!(near(g.delta, delta, 0.01), "{} for {}", g.delta, delta);
        }

        /// Any row gives finite numbers or a reason.
        #[test]
        fn proptest_greeks_of_never_gives_a_number_that_is_not_one(
            strike in any::<i64>(),
            prices in prop::array::uniform4(prop::option::of(-5_i64..3_000_000)),
            traded in prop::option::of(AT - 20..AT + 20),
            updated in prop::option::of(any::<i64>()),
            ends in any::<i64>(),
            yearly_rate in prop_oneof![0.0..=0.5_f64, any::<f64>()],
            spot_traded_ist_secs in prop::option::of(any::<i64>()),
        ) {
            let [last_paise, bid_paise, ask_paise, spot_then_paise] = prices;
            let row = ChainRow {
                last_paise,
                last_trade_ist_secs: traded,
                bid_paise,
                ask_paise,
                spot_then_paise,
                updated_ist_ns: updated,
                ..blank_row(1, strike, OptionLeg::Pe)
            };
            let input = GreeksInput { now_ist_ns: 0, ends_ist_secs: Ok(ends), yearly_rate, spot_traded_ist_secs };
            if let Ok(g) = greeks_of(&row, &input) {
                for v in [
                    g.implied_volatility, g.delta, g.gamma,
                    g.vega_per_vol_point, g.theta_per_day, g.rho_per_rate_point,
                ] {
                    prop_assert!(v.is_finite());
                }
                prop_assert!(g.implied_volatility > 0.0 && g.price_paise > 0);
            }
        }
    }

    /// Run by hand: `cargo test --release -p tickvault-app --lib -- --ignored
    /// greeks_cost_of_the_whole_chain --nocapture`. Not a gate: it is wall clock.
    #[test]
    #[ignore = "a wall-clock measurement, run by hand"]
    #[allow(clippy::print_stdout)] // APPROVED: #[ignore]d measurement harness run with --nocapture; the printed figures are its only output.
    fn greeks_cost_of_the_whole_chain() {
        // 212 underlyings, 52 strikes each, both legs, spots from Rs.120 up.
        let mut rows = Vec::new();
        for u in 0..212 {
            let spot = (12_000.0 * 1.032_f64.powi(u)) as i64;
            for k in -26..26 {
                for leg in [OptionLeg::Ce, OptionLeg::Pe] {
                    let strike = spot + spot / 100 * k;
                    let worth = match leg {
                        OptionLeg::Ce => spot - strike,
                        OptionLeg::Pe => strike - spot,
                    };
                    rows.push(traded(strike, leg, spot, worth.max(0) + spot / 90 + 5));
                }
            }
        }
        for days in [0.2, 5.2, 33.0] {
            let input = ending_in((days * 86_400.0) as i64, 0.10);
            let from = std::time::Instant::now();
            let known = rows.iter().filter(|r| greeks_of(r, &input).is_ok()).count();
            assert!(known > rows.len() / 4, "{known}");
            println!(
                "{days} days left: {} contracts, {known} answered, {:?}",
                rows.len(),
                from.elapsed()
            );
        }
    }
}
