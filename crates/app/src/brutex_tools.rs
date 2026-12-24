//! brutex's own Greeks and strike-ladder code, behind one small boundary.
//!
//! Owner, 2026-12-24 ("Yes to all three"): tickvault uses brutex's own code,
//! read-only and locked to one tested commit, so both sides always give the
//! same answer. The limits are in
//! `.claude/rules/project/brutex-strategy-host-2026-10-29.md` §3.1.
//!
//! # What crosses the boundary
//!
//! The `greeks` crate works in rupees, years and natural units. tickvault
//! keeps money in integer paise and speaks the units an Indian option screen
//! prints. This module converts both ways, and **no brutex type appears in
//! its public surface**: it is the only file allowed to name the dependency
//! (`crates/common/tests/brutex_pin_guard.rs`).
//!
//! # What uses it
//!
//! - The option chain (`option_chain::greeks`): [`option_greeks`] for every
//!   option once a minute, to show and save. It runs the known answers first
//!   and gives no Greeks on a machine that gets one wrong.
//! - [`start_known_answer_check`], once at boot, and only when
//!   `[brutex_tools] enabled = true` (it ships `false`).
//!
//! Nothing here runs per tick, and nothing that places a paper order calls it.
//!
//! # Cost
//!
//! [`strike_steps`] and the closed-form Greeks are a fixed number of
//! operations. Finding the implied volatility is a root search, **not O(1)**:
//! brutex bounds it at 75 model evaluations at the pinned commit.
//!
//! # Limits
//!
//! * European exercise, no dividend yield. NSE index and stock options are
//!   European; a stock that pays a dividend before expiry is priced as if it
//!   did not.
//! * One year is 365 calendar days. brutex measured that against a captured
//!   Dhan chain and calls the exact day count unverified.
//! * The last few bits can differ between machines, because `exp` and `ln`
//!   do. Never compare these numbers bit for bit across machines.
//! * Lot sizes and the F&O ban list are NOT here: brutex keeps them in crates
//!   this build cannot use. `docs/architecture/brutex-shared-tools.md` says
//!   what has to change there.

use std::fmt;

use brutex_greeks::{Contract, GreeksError, Moneyness as Rung, OptionKind, Position};
use tickvault_common::config::BrutexToolsConfig;
use tickvault_common::moneyness::{Moneyness, OptionLeg};
use tracing::{info, warn};

/// Paise in a rupee.
const PAISE_PER_RUPEE: f64 = 100.0;

/// The highest price accepted, in paise: one crore rupees, the same ceiling
/// as `tickvault_common::moneyness::MAX_PLAUSIBLE_PRICE_RUPEES`.
const MAX_PRICE_PAISE: i64 = 1_000_000_000;

/// Calendar days in a year, for the time to expiry and the daily theta.
const DAYS_PER_YEAR: f64 = 365.0;

/// Seconds in that year.
const YEAR_SECS: f64 = DAYS_PER_YEAR * 86_400.0;

/// Percentage points in 1.00 of volatility or of interest rate.
const POINTS_PER_UNIT: f64 = 100.0;

/// How far a known answer may be off, relative to the answer.
const KNOWN_ANSWER_TOLERANCE: f64 = 1.0e-9;

/// One option as the market shows it. Money is integer paise.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OptionQuote {
    /// Price of the underlying, paise.
    pub spot_paise: i64,
    /// Strike, paise.
    pub strike_paise: i64,
    /// Price of the option, paise.
    pub premium_paise: i64,
    /// Seconds left until expiry.
    pub secs_to_expiry: i64,
    /// Yearly interest rate, CONTINUOUSLY compounded, as a decimal: `0.10` is
    /// 10%. A bank's simple or once-a-year rate `r` goes in as `ln(1 + r)`.
    pub yearly_rate: f64,
    /// Call or put.
    pub leg: OptionLeg,
}

/// The Greeks of one option, in the units an option screen prints.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OptionGreeks {
    /// Implied volatility as a decimal: `0.12` is 12%.
    pub implied_volatility: f64,
    /// Premium change per rupee of the underlying.
    pub delta: f64,
    /// Delta change per rupee of the underlying.
    pub gamma: f64,
    /// Premium change, rupees, per one percentage point of volatility.
    pub vega_per_vol_point: f64,
    /// Premium change, rupees, per calendar day.
    pub theta_per_day: f64,
    /// Premium change, rupees, per one percentage point of interest rate.
    pub rho_per_rate_point: f64,
}

/// Where a strike sits, counted in strike steps from the at-the-money strike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrikeSteps {
    /// Steps above (positive) or below (negative) the at-the-money strike.
    /// The sign is about the strike, not about call or put.
    pub steps_above_money: i32,
    /// In, at or out of the money for this leg. Never `Unknown`.
    pub class: Moneyness,
}

/// Why no answer was given. A wrong input is refused, never guessed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrutexToolError {
    /// A price or strike below one paisa or above one crore rupees.
    PriceOutOfRange {
        /// Which input.
        field: &'static str,
        /// What it was, paise.
        paise: i64,
    },
    /// brutex's code refused, in its own words.
    Refused {
        /// Its reason.
        reason: String,
    },
}

impl fmt::Display for BrutexToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PriceOutOfRange { field, paise } => write!(
                f,
                "{field} of {paise} paise is outside 1..={MAX_PRICE_PAISE}"
            ),
            Self::Refused { reason } => f.write_str(reason),
        }
    }
}

impl std::error::Error for BrutexToolError {}

fn refused(error: GreeksError) -> BrutexToolError {
    BrutexToolError::Refused {
        reason: error.to_string(),
    }
}

const fn option_kind(leg: OptionLeg) -> OptionKind {
    match leg {
        OptionLeg::Ce => OptionKind::Call,
        OptionLeg::Pe => OptionKind::Put,
    }
}

/// Paise as an `f64`, still in paise. Exact: the range is far below 2^53.
fn paise_f64(paise: i64, field: &'static str) -> Result<f64, BrutexToolError> {
    if (1..=MAX_PRICE_PAISE).contains(&paise) {
        Ok(paise as f64)
    } else {
        Err(BrutexToolError::PriceOutOfRange { field, paise })
    }
}

/// Solves the implied volatility of `quote` with brutex's code and returns the
/// Greeks at that volatility.
///
/// # Errors
///
/// [`BrutexToolError::PriceOutOfRange`] for a price or strike outside the
/// accepted range, and [`BrutexToolError::Refused`] for anything brutex
/// refuses: an expired contract, a premium no volatility can produce, or a
/// premium that does not pin a volatility down.
pub fn option_greeks(quote: &OptionQuote) -> Result<OptionGreeks, BrutexToolError> {
    let contract = Contract {
        spot: paise_f64(quote.spot_paise, "spot")? / PAISE_PER_RUPEE,
        strike: paise_f64(quote.strike_paise, "strike")? / PAISE_PER_RUPEE,
        years_to_expiry: quote.secs_to_expiry as f64 / YEAR_SECS,
        rate: quote.yearly_rate,
        carry: 0.0,
    };
    let premium = paise_f64(quote.premium_paise, "premium")? / PAISE_PER_RUPEE;
    let kind = option_kind(quote.leg);
    let solved = contract
        .implied_volatility(premium, kind)
        .map_err(refused)?;
    let natural = contract.greeks(solved.volatility, kind).map_err(refused)?;
    Ok(OptionGreeks {
        implied_volatility: solved.volatility,
        delta: natural.delta,
        gamma: natural.gamma,
        vega_per_vol_point: natural.vega / POINTS_PER_UNIT,
        theta_per_day: natural.theta / DAYS_PER_YEAR,
        rho_per_rate_point: natural.rho / POINTS_PER_UNIT,
    })
}

/// Places a strike on the ladder with brutex's code: how many steps from the
/// at-the-money strike, and in, at or out of the money for `leg`.
///
/// The at-the-money strike is the caller's
/// (`tickvault_common::moneyness::atm_strike_paise`). The count is a ratio, so
/// the three values go across in paise, with no conversion to round.
///
/// # Errors
///
/// [`BrutexToolError::PriceOutOfRange`] for a value outside the accepted
/// range, and [`BrutexToolError::Refused`] for a strike between two rungs or
/// more than a million rungs away.
pub fn strike_steps(
    strike_paise: i64,
    atm_paise: i64,
    step_paise: i64,
    leg: OptionLeg,
) -> Result<StrikeSteps, BrutexToolError> {
    let rung = Rung::from_ladder(
        paise_f64(strike_paise, "strike")?,
        paise_f64(atm_paise, "at-the-money strike")?,
        paise_f64(step_paise, "strike step")?,
        option_kind(leg),
    )
    .map_err(refused)?;
    Ok(StrikeSteps {
        steps_above_money: rung.steps,
        class: match rung.position {
            Position::AtTheMoney => Moneyness::Atm,
            Position::InTheMoney => Moneyness::Itm,
            Position::OutOfTheMoney => Moneyness::Otm,
        },
    })
}

/// A quote and the Greeks it must give.
struct KnownGreeks {
    quote: OptionQuote,
    want: OptionGreeks,
}

/// A strike and the place it must get.
struct KnownRung {
    strike_paise: i64,
    atm_paise: i64,
    step_paise: i64,
    leg: OptionLeg,
    want: StrikeSteps,
}

/// Worked out without brutex's code: Black-Scholes in 60-digit decimal
/// arithmetic, the volatility by 170 halvings, rounded to the nearest `f64`.
static KNOWN_GREEKS: [KnownGreeks; 6] = [
    KnownGreeks {
        quote: OptionQuote {
            spot_paise: 2_453_640,
            strike_paise: 2_455_000,
            premium_paise: 15_000,
            secs_to_expiry: 604_800,
            yearly_rate: 0.10,
            leg: OptionLeg::Ce,
        },
        want: OptionGreeks {
            implied_volatility: 0.09789394742441611,
            delta: 0.5427516705607931,
            gamma: 0.0011924427090774783,
            vega_per_vol_point: 13.477837792687456,
            theta_per_day: -13.0317211528964,
            rho_per_rate_point: 2.5252110856667094,
        },
    },
    KnownGreeks {
        quote: OptionQuote {
            spot_paise: 2_453_640,
            strike_paise: 2_455_000,
            premium_paise: 12_000,
            secs_to_expiry: 604_800,
            yearly_rate: 0.10,
            leg: OptionLeg::Pe,
        },
        want: OptionGreeks {
            implied_volatility: 0.10044378816330735,
            delta: -0.4581912831730124,
            gamma: 0.0011624650153371809,
            vega_per_vol_point: 13.481239886293158,
            theta_per_day: -6.559214849406283,
            rho_per_rate_point: -2.1790836220034002,
        },
    },
    KnownGreeks {
        quote: OptionQuote {
            spot_paise: 2_453_640,
            strike_paise: 2_500_000,
            premium_paise: 2_500,
            secs_to_expiry: 172_800,
            yearly_rate: 0.10,
            leg: OptionLeg::Ce,
        },
        want: OptionGreeks {
            implied_volatility: 0.21530412964729242,
            delta: 0.12879258334077331,
            gamma: 0.0005374808467122746,
            vega_per_vol_point: 3.8174571405332554,
            theta_per_day: -21.40679042206024,
            rho_per_rate_point: 0.17178664887027675,
        },
    },
    KnownGreeks {
        quote: OptionQuote {
            spot_paise: 5_210_000,
            strike_paise: 5_100_000,
            premium_paise: 30_000,
            secs_to_expiry: 1_728_000,
            yearly_rate: 0.065,
            leg: OptionLeg::Pe,
        },
        want: OptionGreeks {
            implied_volatility: 0.1620489051819888,
            delta: -0.24970573863757795,
            gamma: 0.00016069337221280344,
            vega_per_vol_point: 38.73081570768125,
            theta_per_day: -13.32050068121477,
            rho_per_rate_point: -7.292969305763184,
        },
    },
    KnownGreeks {
        quote: OptionQuote {
            spot_paise: 142_055,
            strike_paise: 140_000,
            premium_paise: 5_205,
            secs_to_expiry: 2_332_800,
            yearly_rate: 0.065,
            leg: OptionLeg::Ce,
        },
        want: OptionGreeks {
            implied_volatility: 0.24126187308896502,
            delta: 0.628603015133326,
            gamma: 0.004055511604061214,
            vega_per_vol_point: 1.4605562660342548,
            theta_per_day: -0.8023006034614322,
            rho_per_rate_point: 0.6220445028763409,
        },
    },
    KnownGreeks {
        quote: OptionQuote {
            spot_paise: 2_453_640,
            strike_paise: 2_400_000,
            premium_paise: 70_000,
            secs_to_expiry: 432_000,
            yearly_rate: 0.0,
            leg: OptionLeg::Ce,
        },
        want: OptionGreeks {
            implied_volatility: 0.32821164418085486,
            delta: 0.723949811946612,
            gamma: 0.0003546748440845704,
            vega_per_vol_point: 9.600264468848952,
            theta_per_day: -31.50918585891956,
            rho_per_rate_point: 2.3374139953214867,
        },
    },
];

static KNOWN_RUNGS: [KnownRung; 5] = [
    KnownRung {
        strike_paise: 2_455_000,
        atm_paise: 2_455_000,
        step_paise: 5_000,
        leg: OptionLeg::Ce,
        want: StrikeSteps {
            steps_above_money: 0,
            class: Moneyness::Atm,
        },
    },
    KnownRung {
        strike_paise: 2_465_000,
        atm_paise: 2_455_000,
        step_paise: 5_000,
        leg: OptionLeg::Ce,
        want: StrikeSteps {
            steps_above_money: 2,
            class: Moneyness::Otm,
        },
    },
    KnownRung {
        strike_paise: 2_465_000,
        atm_paise: 2_455_000,
        step_paise: 5_000,
        leg: OptionLeg::Pe,
        want: StrikeSteps {
            steps_above_money: 2,
            class: Moneyness::Itm,
        },
    },
    KnownRung {
        strike_paise: 5_180_000,
        atm_paise: 5_210_000,
        step_paise: 10_000,
        leg: OptionLeg::Pe,
        want: StrikeSteps {
            steps_above_money: -3,
            class: Moneyness::Otm,
        },
    },
    // A cheap stock with a Rs.2.50 step.
    KnownRung {
        strike_paise: 10_750,
        atm_paise: 11_000,
        step_paise: 250,
        leg: OptionLeg::Ce,
        want: StrikeSteps {
            steps_above_money: -1,
            class: Moneyness::Itm,
        },
    },
];

/// Whether `got` is `want` within [`KNOWN_ANSWER_TOLERANCE`]. NaN never is.
fn is_close(got: f64, want: f64) -> bool {
    (got - want).abs() <= want.abs() * KNOWN_ANSWER_TOLERANCE
}

fn same_greeks(got: &OptionGreeks, want: &OptionGreeks) -> bool {
    is_close(got.implied_volatility, want.implied_volatility)
        && is_close(got.delta, want.delta)
        && is_close(got.gamma, want.gamma)
        && is_close(got.vega_per_vol_point, want.vega_per_vol_point)
        && is_close(got.theta_per_day, want.theta_per_day)
        && is_close(got.rho_per_rate_point, want.rho_per_rate_point)
}

/// Runs every known answer through brutex's code on this machine and returns
/// one line per wrong answer; empty means all matched.
#[must_use]
pub fn known_answer_mismatches() -> Vec<String> {
    let greeks = KNOWN_GREEKS.iter().filter_map(|known| {
        let got = option_greeks(&known.quote);
        let matched = got.as_ref().is_ok_and(|g| same_greeks(g, &known.want));
        (!matched).then(|| format!("{:?}: want {:?}, got {got:?}", known.quote, known.want))
    });
    let rungs = KNOWN_RUNGS.iter().filter_map(|known| {
        let got = strike_steps(
            known.strike_paise,
            known.atm_paise,
            known.step_paise,
            known.leg,
        );
        (got.as_ref() != Ok(&known.want)).then(|| {
            format!(
                "strike {} at {} step {} {:?}: want {:?}, got {got:?}",
                known.strike_paise, known.atm_paise, known.step_paise, known.leg, known.want
            )
        })
    });
    greeks.chain(rungs).collect()
}

/// At boot, when `[brutex_tools] enabled = true`: checks brutex's code against
/// the known answers on this machine and logs the result. Returns how many
/// were wrong, or `None` while the switch is off, when nothing runs.
///
/// A wrong answer is a `warn!`, not a page: nothing trades on these numbers.
pub fn start_known_answer_check(config: &BrutexToolsConfig) -> Option<usize> {
    if !config.enabled {
        return None;
    }
    let mismatches = known_answer_mismatches();
    for detail in &mismatches {
        warn!(
            source = "brutex_known_answer_mismatch",
            detail = %detail,
            "brutex tools gave a wrong known answer on this machine; do not use them"
        );
    }
    info!(
        checked = KNOWN_GREEKS.len() + KNOWN_RUNGS.len(),
        wrong = mismatches.len(),
        "brutex tools known-answer check finished"
    );
    Some(mismatches.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use tickvault_common::moneyness::{atm_strike_paise, classify_moneyness_paise};

    fn quote() -> OptionQuote {
        KNOWN_GREEKS[0].quote
    }

    #[test]
    fn test_known_answer_mismatches_is_empty_at_the_pinned_commit() {
        assert_eq!(known_answer_mismatches(), Vec::<String>::new());
    }

    #[test]
    fn test_option_greeks_units_are_the_ones_a_screen_prints() {
        // A week-to-expiry NIFTY at-the-money call: a daily theta of tens of
        // rupees and a vega per volatility point of tens of rupees. Natural
        // units would read thousands for both.
        let got = option_greeks(&quote()).expect("a normal quote");
        assert!((-40.0..0.0).contains(&got.theta_per_day), "{got:?}");
        assert!((0.0..40.0).contains(&got.vega_per_vol_point), "{got:?}");
        assert!((0.4..0.6).contains(&got.delta), "{got:?}");
    }

    #[test]
    fn test_option_greeks_refuses_what_it_cannot_answer() {
        for (field, bad) in [
            (
                "spot",
                OptionQuote {
                    spot_paise: 0,
                    ..quote()
                },
            ),
            (
                "strike",
                OptionQuote {
                    strike_paise: -1,
                    ..quote()
                },
            ),
            (
                "premium",
                OptionQuote {
                    premium_paise: MAX_PRICE_PAISE + 1,
                    ..quote()
                },
            ),
        ] {
            assert!(
                matches!(
                    option_greeks(&bad),
                    Err(BrutexToolError::PriceOutOfRange { field: f, .. }) if f == field
                ),
                "{bad:?}"
            );
        }
        for bad in [
            // Expired.
            OptionQuote {
                secs_to_expiry: 0,
                ..quote()
            },
            OptionQuote {
                yearly_rate: f64::NAN,
                ..quote()
            },
            // Below intrinsic value: strike Rs.20,000, spot Rs.24,536.40.
            OptionQuote {
                strike_paise: 2_000_000,
                ..quote()
            },
            // Above the spot itself.
            OptionQuote {
                premium_paise: 2_500_000,
                ..quote()
            },
        ] {
            let got = option_greeks(&bad);
            let Err(BrutexToolError::Refused { reason }) = &got else {
                panic!("{bad:?} gave {got:?}");
            };
            assert!(!reason.is_empty());
        }
    }

    #[test]
    fn test_strike_steps_refuses_an_off_grid_or_impossible_strike() {
        assert!(matches!(
            strike_steps(2_457_500, 2_455_000, 5_000, OptionLeg::Ce),
            Err(BrutexToolError::Refused { .. })
        ));
        for (strike, atm, step, field) in [
            (0, 2_455_000, 5_000, "strike"),
            (2_455_000, 0, 5_000, "at-the-money strike"),
            (2_455_000, 2_455_000, 0, "strike step"),
        ] {
            let got = strike_steps(strike, atm, step, OptionLeg::Pe);
            assert_eq!(
                got,
                Err(BrutexToolError::PriceOutOfRange { field, paise: 0 })
            );
        }
        let shown = strike_steps(0, 1, 1, OptionLeg::Ce)
            .expect_err("zero strike")
            .to_string();
        assert_eq!(shown, "strike of 0 paise is outside 1..=1000000000");
    }

    #[test]
    fn test_same_greeks_catches_a_change_in_any_field() {
        let want = KNOWN_GREEKS[0].want;
        assert!(same_greeks(&want, &want));
        let nudge: [fn(&mut OptionGreeks) -> &mut f64; 6] = [
            |g| &mut g.implied_volatility,
            |g| &mut g.delta,
            |g| &mut g.gamma,
            |g| &mut g.vega_per_vol_point,
            |g| &mut g.theta_per_day,
            |g| &mut g.rho_per_rate_point,
        ];
        for field in nudge {
            let mut got = want;
            *field(&mut got) *= 1.0 + 1.0e-8;
            assert!(!same_greeks(&got, &want), "{got:?}");
            *field(&mut got) = f64::NAN;
            assert!(!same_greeks(&got, &want), "{got:?}");
        }
    }

    #[test]
    fn test_start_known_answer_check_runs_only_when_switched_on() {
        assert_eq!(
            start_known_answer_check(&BrutexToolsConfig { enabled: false }),
            None
        );
        assert_eq!(
            start_known_answer_check(&BrutexToolsConfig { enabled: true }),
            Some(0)
        );
    }

    proptest! {
        /// On the strike grid brutex's label and tickvault's own are the same.
        #[test]
        fn proptest_strike_steps_agrees_with_our_own_classifier(
            spot in 10_000_i64..=100_000_000,
            step in prop::sample::select(vec![100_i64, 250, 500, 1_000, 5_000, 10_000]),
            rung in -40_i64..=40,
            leg in prop::sample::select(vec![OptionLeg::Ce, OptionLeg::Pe]),
        ) {
            let atm = atm_strike_paise(spot, step).expect("spot above half a step");
            let strike = atm + rung * step;
            prop_assume!(strike >= 1);
            let got = strike_steps(strike, atm, step, leg).expect("on the grid");
            prop_assert_eq!(i64::from(got.steps_above_money), rung);
            prop_assert_eq!(
                got.class,
                classify_moneyness_paise(leg.as_str(), strike, spot, atm)
            );
        }

        /// Any input gets finite numbers or a refusal, never a NaN.
        #[test]
        fn proptest_option_greeks_is_finite_or_refused(
            spot_paise in -10_i64..=1_100_000_000,
            strike_paise in -10_i64..=1_100_000_000,
            premium_paise in -10_i64..=1_100_000_000,
            secs_to_expiry in -10_i64..=100_000_000,
            yearly_rate in -0.5_f64..=0.5,
            leg in prop::sample::select(vec![OptionLeg::Ce, OptionLeg::Pe]),
        ) {
            let quote = OptionQuote {
                spot_paise,
                strike_paise,
                premium_paise,
                secs_to_expiry,
                yearly_rate,
                leg,
            };
            if let Ok(g) = option_greeks(&quote) {
                prop_assert!(g.implied_volatility > 0.0);
                for value in [
                    g.implied_volatility,
                    g.delta,
                    g.gamma,
                    g.vega_per_vol_point,
                    g.theta_per_day,
                    g.rho_per_rate_point,
                ] {
                    prop_assert!(value.is_finite(), "{:?} from {:?}", g, quote);
                }
            }
        }
    }
}
