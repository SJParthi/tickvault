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

use tickvault_common::constants::{
    CAS_WINDOW_OPEN_SECS_OF_DAY_IST, EXCHANGE_SEGMENT_MCX_COMM, MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
};
use tickvault_common::moneyness::OptionLeg;
use tickvault_common::option_chain::greeks::{Greeks, PriceFrom};
use tickvault_common::option_chain::{ChainRow, Known, Unknown};
use tickvault_common::session_window::mcx_close_secs_of_day_ist;
use tickvault_storage::ltt_correction::ist_day_date;
use tracing::warn;

use crate::brutex_tools::{OptionGreeks, OptionQuote, known_answer_mismatches, option_greeks};

const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;
const PAISE_PER_RUPEE: f64 = 100.0;
const MAX_PRICE_PAISE: i64 = 1_000_000_000;
const DAYS_PER_YEAR: f64 = 365.0;
const YEAR_SECS: f64 = DAYS_PER_YEAR * 86_400.0;
const POINTS_PER_UNIT: f64 = 100.0;
const MAX_EXPIRY_DAYS: i64 = 36_500;
const BLACK76_MIN_VOL: f64 = 1.0e-6;
const BLACK76_MAX_VOL: f64 = 20.0;
const BLACK76_VOL_TOL: f64 = 1.0e-9;
const BLACK76_MAX_ITERS: usize = 75;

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
    let last_trading = at
        .saturating_sub(at.rem_euclid(SECS_PER_DAY))
        .saturating_add(i64::from(CAS_WINDOW_OPEN_SECS_OF_DAY_IST));
    at.min(last_trading).saturating_sub(traded) > SPOT_BELONGS_SECS
}

/// Segment-aware [`spot_had_stopped`]: `MCX_COMM` underlying front-month
/// futures trade through `mcx_close_secs_of_day_ist(date)` (`23:30` summer /
/// `23:55` winter IST), whereas NSE shares and indices stop at `15:30 IST`.
/// O(1).
#[must_use]
pub fn spot_had_stopped_for_segment(segment: u8, at: i64, traded: i64) -> bool {
    if segment != EXCHANGE_SEGMENT_MCX_COMM {
        return spot_had_stopped(at, traded);
    }
    let day = at.div_euclid(SECS_PER_DAY);
    let close_sod =
        ist_day_date(day).map_or(MCX_CLOSE_WINTER_SECS_OF_DAY_IST, mcx_close_secs_of_day_ist);
    let last_trading = at
        .saturating_sub(at.rem_euclid(SECS_PER_DAY))
        .saturating_add(i64::from(close_sod));
    at.min(last_trading).saturating_sub(traded) > SPOT_BELONGS_SECS
}

/// Error function `erf(x)` for `|x| <= 0.46875` via W. J. Cody's (1969)
/// rational Chebyshev approximation (shared with [`erfc_cody`] and exact ATM
/// Black-76 pricing so `2 * N(d1) - 1` never cancels at tiny `sigma * sqrt(T)`).
#[inline]
fn erf_small(x: f64) -> f64 {
    const A: [f64; 3] = [
        3.161_123_743_870_565_6e00,
        1.138_641_541_510_501_6e02,
        3.774_852_376_853_02e02,
    ];
    const A3: f64 = 3.209_377_589_138_469_5e03;
    const A4: f64 = 1.857_777_061_846_031_5e-1;
    const B: [f64; 3] = [
        2.360_129_095_234_412e01,
        2.440_246_379_344_441_7e02,
        1.282_616_526_077_372_3e03,
    ];
    const B3: f64 = 2.844_236_833_439_171e03;

    let y = x.abs();
    let ysq = if y > 1.11e-16 { y * y } else { 0.0 };
    let mut xnum = A4 * ysq;
    let mut xden = ysq;
    for (&ai, &bi) in A.iter().zip(B.iter()) {
        xnum = (xnum + ai) * ysq;
        xden = (xden + bi) * ysq;
    }
    x * (xnum + A3) / (xden + B3)
}

/// Complementary error function `erfc(x)` via W. J. Cody's (1969) rational
/// Chebyshev approximation (Math. Comp. 23(107), 631-637; ~1e-15 accuracy).
/// Pure, O(1), no external crate dependency.
fn erfc_cody(x: f64) -> f64 {
    if !x.is_finite() {
        return if x.is_nan() {
            f64::NAN
        } else if x.is_sign_positive() {
            0.0
        } else {
            2.0
        };
    }
    let y = x.abs();
    if y <= 0.46875 {
        1.0 - erf_small(x)
    } else if y <= 4.0 {
        const C: [f64; 7] = [
            5.641_884_969_886_701e-1,
            8.883_149_794_388_376e00,
            6.611_919_063_714_163e01,
            2.986_351_381_974_001e02,
            8.819_522_212_417_69e02,
            1.712_047_612_634_070_6e03,
            2.051_078_377_826_071_5e03,
        ];
        const C7: f64 = 1.230_339_354_797_997_3e03;
        const C8: f64 = 2.153_115_354_744_038_5e-8;
        const D: [f64; 7] = [
            1.574_492_611_070_983_5e01,
            1.176_939_508_913_125e02,
            5.371_811_018_620_099e02,
            1.621_389_574_566_690_2e03,
            3.290_799_235_733_459_6e03,
            4.362_619_090_143_247e03,
            3.439_367_674_143_721_6e03,
        ];
        const D7: f64 = 1.230_339_354_803_749_4e03;

        let mut xnum = C8 * y;
        let mut xden = y;
        for (&ci, &di) in C.iter().zip(D.iter()) {
            xnum = (xnum + ci) * y;
            xden = (xden + di) * y;
        }
        let ysq = (y * 16.0).floor() / 16.0;
        let del = (y - ysq) * (y + ysq);
        let res = (-ysq * ysq).exp() * (-del).exp() * ((xnum + C7) / (xden + D7));
        if x < 0.0 { 2.0 - res } else { res }
    } else if y >= 26.543 {
        if x < 0.0 { 2.0 } else { 0.0 }
    } else {
        const P: [f64; 4] = [
            3.053_266_349_612_323_4e-1,
            3.603_448_999_498_044_4e-1,
            1.257_817_261_112_292_5e-1,
            1.608_378_514_874_228e-2,
        ];
        const P4: f64 = 6.587_491_615_298_378e-4;
        const P5: f64 = 1.631_538_713_730_209_8e-2;
        const Q: [f64; 4] = [
            2.568_520_192_289_822e00,
            1.872_952_849_923_460_5e00,
            5.279_051_029_514_284e-1,
            6.051_834_131_244_132e-2,
        ];
        const Q4: f64 = 2.335_204_976_268_692e-3;
        const INV_SQRT_PI: f64 = 0.564_189_583_547_756_3;

        let ysq = 1.0 / (y * y);
        let mut xnum = P5 * ysq;
        let mut xden = ysq;
        for (&pi, &qi) in P.iter().zip(Q.iter()) {
            xnum = (xnum + pi) * ysq;
            xden = (xden + qi) * ysq;
        }
        let ratio = ysq * (xnum + P4) / (xden + Q4);
        let tail = (INV_SQRT_PI - ratio) / y;
        let ysq = (y * 16.0).floor() / 16.0;
        let del = (y - ysq) * (y + ysq);
        let res = (-ysq * ysq).exp() * (-del).exp() * tail;
        if x < 0.0 { 2.0 - res } else { res }
    }
}

#[inline]
fn norm_cdf(x: f64) -> f64 {
    0.5 * erfc_cody(-x * std::f64::consts::FRAC_1_SQRT_2)
}

#[inline]
fn norm_pdf(x: f64) -> f64 {
    (-0.5 * x * x).exp() / std::f64::consts::TAU.sqrt()
}

fn black76_inputs_valid(
    futures_price: f64,
    strike: f64,
    years_to_expiry: f64,
    continuous_rate: f64,
    volatility: f64,
) -> bool {
    futures_price.is_finite()
        && strike.is_finite()
        && years_to_expiry.is_finite()
        && continuous_rate.is_finite()
        && volatility.is_finite()
        && futures_price > 0.0
        && strike > 0.0
        && years_to_expiry > 0.0
        && continuous_rate >= 0.0
        && volatility > 0.0
}

/// Overflow-free Black-76 `(d1, d2)` via
/// `(futures_price.ln() - strike.ln()) / sigma_sqrt_t ± 0.5 * sigma_sqrt_t`,
/// avoiding `futures_price / strike` and `volatility * volatility` overflow
/// on extreme ratios or volatilities (Wave 48 H4).
#[inline]
fn black76_d1_d2(futures_price: f64, strike: f64, sigma_sqrt_t: f64) -> Option<(f64, f64)> {
    let base = (futures_price.ln() - strike.ln()) / sigma_sqrt_t;
    let half = 0.5 * sigma_sqrt_t;
    let d1 = base + half;
    let d2 = base - half;
    (d1.is_finite() && d2.is_finite()).then_some((d1, d2))
}

/// Shared discounted Black-76 time value (`premium - intrinsic`) computed via
/// the OTM leg (or exact `erf_small` at `F == K`) so deep-ITM options never
/// suffer `N(d1) = N(d2) = 1` cancellation for `d2 > 8.3` (Wave 48 H4).
#[inline]
fn black76_time_value_from_d1_d2(
    futures_price: f64,
    strike: f64,
    disc: f64,
    sigma_sqrt_t: f64,
    d1: f64,
    d2: f64,
) -> Option<f64> {
    let undiscounted = if futures_price == strike {
        let z = 0.5 * sigma_sqrt_t * std::f64::consts::FRAC_1_SQRT_2;
        let erf_z = if z <= 0.46875 {
            erf_small(z)
        } else {
            1.0 - erfc_cody(z)
        };
        futures_price * erf_z
    } else if futures_price > strike {
        // Call is ITM, Put is OTM: evaluate OTM put (`-d2, -d1 < 0` in the
        // deep-ITM tail where Cody's `erfc` retains full precision down to 1e-308).
        strike * norm_cdf(-d2) - futures_price * norm_cdf(-d1)
    } else {
        // Put is ITM, Call is OTM: evaluate OTM call directly.
        futures_price * norm_cdf(d1) - strike * norm_cdf(d2)
    };
    let tv = disc * undiscounted;
    tv.is_finite().then_some(tv.max(0.0))
}

#[inline]
fn black76_intrinsic(futures_price: f64, strike: f64, disc: f64, leg: OptionLeg) -> f64 {
    match leg {
        OptionLeg::Ce => disc * (futures_price - strike).max(0.0),
        OptionLeg::Pe => disc * (strike - futures_price).max(0.0),
    }
}

/// Black-76 option price for options on futures (cost-of-carry `b = 0`), in
/// rupees, using overflow-free `(d1, d2)` and put-call parity (`intrinsic +
/// otm_time_value`) to eliminate deep-ITM cancellation (`d2 > 8.3`).
/// Returns `None` on non-positive, non-finite, or overflowing inputs. Pure, O(1).
#[must_use]
pub fn black76_price(
    futures_price: f64,
    strike: f64,
    years_to_expiry: f64,
    continuous_rate: f64,
    volatility: f64,
    leg: OptionLeg,
) -> Option<f64> {
    if !black76_inputs_valid(
        futures_price,
        strike,
        years_to_expiry,
        continuous_rate,
        volatility,
    ) {
        return None;
    }
    let sqrt_t = years_to_expiry.sqrt();
    let sigma_sqrt_t = volatility * sqrt_t;
    if !sigma_sqrt_t.is_finite() || sigma_sqrt_t <= 0.0 {
        return None;
    }
    let disc = (-continuous_rate * years_to_expiry).exp();
    if !disc.is_finite() || disc <= 0.0 {
        return None;
    }
    let (d1, d2) = black76_d1_d2(futures_price, strike, sigma_sqrt_t)?;
    let tv = black76_time_value_from_d1_d2(futures_price, strike, disc, sigma_sqrt_t, d1, d2)?;
    let price = black76_intrinsic(futures_price, strike, disc, leg) + tv;
    price.is_finite().then_some(price.max(0.0))
}

/// Black-76 implied volatility solver for options on futures (`b = 0`), solving
/// directly against `time_value = premium - intrinsic` via `rtsafe` safeguarded
/// Newton-Raphson with step-halving bisection over `[1e-6, 20.0]` (bounded at
/// 75 iterations) and tolerance scaled purely relative to `time_value`
/// (Wave 48 H4). Returns `None` when the quoted premium violates no-arbitrage
/// bounds or inputs are invalid. Pure.
#[must_use]
pub fn black76_implied_volatility(
    futures_price: f64,
    strike: f64,
    premium: f64,
    years_to_expiry: f64,
    continuous_rate: f64,
    leg: OptionLeg,
) -> Option<f64> {
    if !futures_price.is_finite()
        || !strike.is_finite()
        || !premium.is_finite()
        || !years_to_expiry.is_finite()
        || !continuous_rate.is_finite()
        || futures_price <= 0.0
        || strike <= 0.0
        || premium <= 0.0
        || years_to_expiry <= 0.0
        || continuous_rate < 0.0
    {
        return None;
    }
    let disc = (-continuous_rate * years_to_expiry).exp();
    if !disc.is_finite() || disc <= 0.0 {
        return None;
    }
    let intrinsic = black76_intrinsic(futures_price, strike, disc, leg);
    let upper = match leg {
        OptionLeg::Ce => disc * futures_price,
        OptionLeg::Pe => disc * strike,
    };
    let time_value = premium - intrinsic;
    let max_time_value = disc * futures_price.min(strike);
    if !(time_value.is_finite()
        && time_value > 0.0
        && premium < upper
        && time_value < max_time_value)
    {
        return None;
    }

    let sqrt_t = years_to_expiry.sqrt();
    if !sqrt_t.is_finite() || sqrt_t <= 0.0 {
        return None;
    }
    let eval_tv = |vol: f64| -> Option<(f64, f64)> {
        let sigma_sqrt_t = vol * sqrt_t;
        if !sigma_sqrt_t.is_finite() || sigma_sqrt_t <= 0.0 {
            return None;
        }
        let (d1, d2) = black76_d1_d2(futures_price, strike, sigma_sqrt_t)?;
        let tv = black76_time_value_from_d1_d2(futures_price, strike, disc, sigma_sqrt_t, d1, d2)?;
        Some((tv, d1))
    };

    let mut lo = BLACK76_MIN_VOL;
    let mut hi = BLACK76_MAX_VOL;
    let (tv_lo, _) = eval_tv(lo)?;
    let (tv_hi, _) = eval_tv(hi)?;
    if time_value <= tv_lo || time_value >= tv_hi {
        return None;
    }

    // Purely relative tolerance on `time_value = premium - intrinsic` (no
    // absolute 1e-12/1e-7 floor that falsely converged tiny premiums to 0.05).
    let price_tol = 1.0e-12 * time_value;
    let approx = ((std::f64::consts::TAU / years_to_expiry).sqrt()
        * (time_value / (disc * futures_price.min(strike))))
    .clamp(0.05, 3.0);
    let mut sigma = if approx.is_finite() && approx > lo && approx < hi {
        approx
    } else {
        0.5 * (lo + hi)
    };
    let mut dx_old = hi - lo;
    let mut dx = dx_old;

    for _ in 0..BLACK76_MAX_ITERS {
        let (tv, d1) = eval_tv(sigma)?;
        let diff = tv - time_value;
        if diff < 0.0 {
            lo = sigma;
        } else {
            hi = sigma;
        }
        let vol_tol = BLACK76_VOL_TOL * sigma.max(BLACK76_MIN_VOL);
        if diff.abs() <= price_tol || (hi - lo) <= vol_tol {
            return sigma.is_finite().then_some(sigma);
        }
        let vega = disc * futures_price * norm_pdf(d1) * sqrt_t;
        // Press et al. `rtsafe`: bisect whenever Newton jumps outside `(lo, hi)`
        // or fails to halve the prior step size (`|2 * diff| > |dx_old * vega|`),
        // or when vega is non-positive / non-finite.
        let prod = ((sigma - hi) * vega - diff) * ((sigma - lo) * vega - diff);
        let use_bisect = !vega.is_finite()
            || vega <= 0.0
            || (!prod.is_finite() || prod >= 0.0)
            || (!diff.is_finite()
                || !(2.0 * diff).is_finite()
                || !(dx_old * vega).is_finite()
                || (2.0 * diff).abs() > (dx_old * vega).abs());
        if use_bisect {
            dx_old = dx;
            dx = 0.5 * (hi - lo);
            sigma = lo + dx;
            if sigma == lo || sigma == hi {
                return sigma.is_finite().then_some(sigma);
            }
        } else {
            dx_old = dx;
            dx = diff / vega;
            let prev = sigma;
            sigma -= dx;
            if !(sigma > lo && sigma < hi) {
                dx = 0.5 * (hi - lo);
                sigma = lo + dx;
            }
            if sigma == prev {
                return sigma.is_finite().then_some(sigma);
            }
        }
    }

    let mid = 0.5 * (lo + hi);
    let (tv_mid, _) = eval_tv(mid)?;
    ((tv_mid - time_value).abs() <= 1.0e-5 * time_value && mid.is_finite()).then_some(mid)
}

/// Black-76 analytical Greeks for options on futures (`b = 0`) in Indian
/// option-screen units (`vega_per_vol_point`, `theta_per_day`,
/// `rho_per_rate_point`), matching [`OptionGreeks`]. Pure, O(1).
#[must_use]
pub fn black76_greeks(
    futures_price: f64,
    strike: f64,
    years_to_expiry: f64,
    continuous_rate: f64,
    volatility: f64,
    leg: OptionLeg,
) -> Option<OptionGreeks> {
    if !black76_inputs_valid(
        futures_price,
        strike,
        years_to_expiry,
        continuous_rate,
        volatility,
    ) {
        return None;
    }
    let sqrt_t = years_to_expiry.sqrt();
    let sigma_sqrt_t = volatility * sqrt_t;
    if !sigma_sqrt_t.is_finite() || sigma_sqrt_t <= 0.0 {
        return None;
    }
    let disc = (-continuous_rate * years_to_expiry).exp();
    if !disc.is_finite() || disc <= 0.0 {
        return None;
    }
    let (d1, d2) = black76_d1_d2(futures_price, strike, sigma_sqrt_t)?;
    let tv = black76_time_value_from_d1_d2(futures_price, strike, disc, sigma_sqrt_t, d1, d2)?;
    let price = (black76_intrinsic(futures_price, strike, disc, leg) + tv).max(0.0);
    let pdf_d1 = norm_pdf(d1);
    let delta = match leg {
        OptionLeg::Ce => disc * norm_cdf(d1),
        OptionLeg::Pe => -disc * norm_cdf(-d1),
    };
    let gamma = disc * pdf_d1 / (futures_price * sigma_sqrt_t);
    let vega_per_vol_point = disc * futures_price * pdf_d1 * sqrt_t / POINTS_PER_UNIT;
    let time_decay = if pdf_d1 == 0.0 {
        0.0
    } else {
        -disc * futures_price * pdf_d1 * volatility / (2.0 * sqrt_t)
    };
    let theta_per_day = (time_decay + continuous_rate * price) / DAYS_PER_YEAR;
    let rho_per_rate_point = (-years_to_expiry * price) / POINTS_PER_UNIT;
    let out = OptionGreeks {
        implied_volatility: volatility,
        delta,
        gamma,
        vega_per_vol_point,
        theta_per_day,
        rho_per_rate_point,
    };
    [
        out.implied_volatility,
        out.delta,
        out.gamma,
        out.vega_per_vol_point,
        out.theta_per_day,
        out.rho_per_rate_point,
    ]
    .into_iter()
    .all(f64::is_finite)
    .then_some(out)
}

fn paise_to_rupees(paise: i64) -> Option<f64> {
    if !(1..=MAX_PRICE_PAISE).contains(&paise) {
        return None;
    }
    i32::try_from(paise)
        .ok()
        .map(|p| f64::from(p) / PAISE_PER_RUPEE)
}

fn secs_to_years(secs: i64) -> Option<f64> {
    if secs <= 0 {
        return None;
    }
    let days = secs.div_euclid(SECS_PER_DAY);
    if days > MAX_EXPIRY_DAYS {
        return None;
    }
    let rem = secs.rem_euclid(SECS_PER_DAY);
    let total_secs =
        f64::from(i32::try_from(days).ok()?) * 86_400.0 + f64::from(i32::try_from(rem).ok()?);
    Some(total_secs / YEAR_SECS)
}

fn mcx_black76_option_greeks(
    futures_paise: i64,
    strike_paise: i64,
    premium_paise: i64,
    secs_to_expiry: i64,
    continuous_rate: f64,
    leg: OptionLeg,
) -> Option<OptionGreeks> {
    let futures_price = paise_to_rupees(futures_paise)?;
    let strike = paise_to_rupees(strike_paise)?;
    let premium = paise_to_rupees(premium_paise)?;
    let years = secs_to_years(secs_to_expiry)?;
    let iv =
        black76_implied_volatility(futures_price, strike, premium, years, continuous_rate, leg)?;
    black76_greeks(futures_price, strike, years, continuous_rate, iv, leg)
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
/// moment (`row.spot_then_paise`), or why there are none.
///
/// `EXCHANGE_SEGMENT_MCX_COMM` options on futures (`OPTFUT`) use Black-76
/// (`b = 0`) against their front-month `FUTCOM` underlying; NSE equity and
/// index options remain on brutex's Black-Scholes (`b = r`) path unchanged.
/// See the module docs for the inputs and the cost.
pub fn greeks_of(row: &ChainRow, input: &GreeksInput) -> Known<Greeks> {
    let ends = input.ends_ist_secs?;
    let is_mcx = row.segment == EXCHANGE_SEGMENT_MCX_COMM;
    if !(0.0..=HIGHEST_YEARLY_RATE).contains(&input.yearly_rate)
        || (!is_mcx && !calculator_is_right())
    {
        return Err(Unknown::NotWorkedOut);
    }
    let at = row.updated_ist_ns.ok_or(Unknown::NoPacketYet)?;
    let at = at.div_euclid(NANOS_PER_SEC);
    let (price_paise, price_from) = price_to_use(row)?;
    if input
        .spot_traded_ist_secs
        .is_some_and(|traded| spot_had_stopped_for_segment(row.segment, at, traded))
    {
        return Err(Unknown::SpotStopped);
    }
    let spot_paise = row.spot_then_paise.ok_or(Unknown::NoSpot)?;
    let secs_to_expiry = ends.saturating_sub(at);
    if secs_to_expiry <= 0 {
        return Err(Unknown::Expired);
    }
    let g = if is_mcx {
        mcx_black76_option_greeks(
            spot_paise,
            row.strike_paise,
            price_paise,
            secs_to_expiry,
            input.yearly_rate.ln_1p(),
            row.leg,
        )
        .ok_or(Unknown::PriceImpossible)?
    } else {
        option_greeks(&OptionQuote {
            spot_paise,
            strike_paise: row.strike_paise,
            premium_paise: price_paise,
            secs_to_expiry,
            yearly_rate: input.yearly_rate.ln_1p(),
            leg: row.leg,
        })
        // Time and spot are good here, so what is left is a price no volatility
        // can make, or one that every volatility makes.
        .map_err(|_| Unknown::PriceImpossible)?
    };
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

#[cfg(test)]
mod wave47_black76_tests {
    use chrono::NaiveDate;
    use proptest::prelude::*;
    use tickvault_common::constants::{
        EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_FNO, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
        MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
    };
    use tickvault_common::moneyness::OptionLeg;
    use tickvault_common::option_chain::blank_row;
    use tickvault_storage::ltt_correction::date_ist_day;

    use super::*;

    fn ist_midnight(y: i32, m: u32, d: u32) -> i64 {
        date_ist_day(NaiveDate::from_ymd_opt(y, m, d).expect("valid date")) * SECS_PER_DAY
    }

    fn mcx_row(
        strike_paise: i64,
        leg: OptionLeg,
        fut_paise: i64,
        price_paise: i64,
        at: i64,
    ) -> ChainRow {
        ChainRow {
            segment: EXCHANGE_SEGMENT_MCX_COMM,
            last_paise: Some(price_paise),
            last_trade_ist_secs: Some(at),
            updated_ist_ns: Some(at * NANOS_PER_SEC),
            spot_then_paise: Some(fut_paise),
            ..blank_row(50_001, strike_paise, leg)
        }
    }

    #[test]
    fn test_spot_had_stopped_for_segment_mcx_summer_winter_and_nse() {
        // Winter (2026-12-24): MCX trades until 23:55 IST (86_100).
        let winter_mid = ist_midnight(2026, 12, 24);
        let winter_evening = winter_mid + 22 * 3_600; // 22:00 IST
        let winter_close = winter_mid + i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST);
        // At 22:00 IST, MCX underlying must be live within SPOT_BELONGS_SECS (not frozen at 15:30).
        assert!(!spot_had_stopped_for_segment(
            EXCHANGE_SEGMENT_MCX_COMM,
            winter_evening,
            winter_evening - SPOT_BELONGS_SECS
        ));
        assert!(spot_had_stopped_for_segment(
            EXCHANGE_SEGMENT_MCX_COMM,
            winter_evening,
            winter_evening - SPOT_BELONGS_SECS - 1
        ));
        // After 23:55 IST winter close, age clamps at 23:55.
        assert!(!spot_had_stopped_for_segment(
            EXCHANGE_SEGMENT_MCX_COMM,
            winter_close + 120,
            winter_close - SPOT_BELONGS_SECS
        ));
        assert!(spot_had_stopped_for_segment(
            EXCHANGE_SEGMENT_MCX_COMM,
            winter_close + 120,
            winter_close - SPOT_BELONGS_SECS - 1
        ));

        // Summer (2026-07-15, US DST): MCX trades until 23:30 IST (84_600).
        let summer_mid = ist_midnight(2026, 7, 15);
        let summer_close = summer_mid + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST);
        // At 23:25 IST, 23:20 traded is stale; at 23:35 IST (after 23:30 close), 23:29:10 traded is valid.
        assert!(spot_had_stopped_for_segment(
            EXCHANGE_SEGMENT_MCX_COMM,
            summer_close - 300,
            summer_close - 300 - SPOT_BELONGS_SECS - 1
        ));
        assert!(!spot_had_stopped_for_segment(
            EXCHANGE_SEGMENT_MCX_COMM,
            summer_close + 300,
            summer_close - SPOT_BELONGS_SECS
        ));
        assert!(spot_had_stopped_for_segment(
            EXCHANGE_SEGMENT_MCX_COMM,
            summer_close + 300,
            summer_close - SPOT_BELONGS_SECS - 1
        ));

        // NSE stays strictly clamped at 15:30 IST (55_800).
        let nse_close = winter_mid + i64::from(CAS_WINDOW_OPEN_SECS_OF_DAY_IST);
        assert!(!spot_had_stopped_for_segment(
            EXCHANGE_SEGMENT_NSE_FNO,
            winter_evening,
            nse_close - SPOT_BELONGS_SECS
        ));
        assert!(spot_had_stopped_for_segment(
            EXCHANGE_SEGMENT_NSE_FNO,
            winter_evening,
            nse_close - SPOT_BELONGS_SECS - 1
        ));
    }

    #[test]
    fn test_black76_price_put_call_parity_and_edge_cases() {
        for (f, k, t, r, vol) in [
            (6_000.0, 6_000.0, 30.0 / 365.0, 0.065, 0.35), // ATM CRUDEOIL
            (75_000.0, 72_000.0, 15.0 / 365.0, 0.07, 0.18), // ITM call GOLD
            (220.0, 260.0, 10.0 / 365.0, 0.06, 0.55),      // OTM call NATURALGAS
            (90_000.0, 90_000.0, 1.0 / 365.0, 0.0, 0.25),  // r = 0, short DTE SILVER
            (6_000.0, 6_000.0, 1.0 / 31_536_000.0, 0.06, 0.30), // T -> 0 (1 sec)
            (6_000.0, 3_000.0, 30.0 / 365.0, 0.06, 0.25),  // deep ITM call
            (6_000.0, 12_000.0, 30.0 / 365.0, 0.06, 0.25), // deep OTM call
        ] {
            let call = black76_price(f, k, t, r, vol, OptionLeg::Ce).expect("call");
            let put = black76_price(f, k, t, r, vol, OptionLeg::Pe).expect("put");
            let disc = (-r * t).exp();
            let parity_rhs = disc * (f - k);
            assert!(
                ((call - put) - parity_rhs).abs() <= 1.0e-9 * f.max(k),
                "Black-76 put-call parity violated: C={call}, P={put}, rhs={parity_rhs}"
            );
            // At F == K, Black-76 call and put prices are identical.
            if (f - k).abs() < 1.0e-12 {
                assert!((call - put).abs() <= 1.0e-11, "ATM C={call} != P={put}");
            }
        }

        // Near T -> 0, option converges to discounted intrinsic value.
        let tiny_t = 1.0e-7;
        let call_itm = black76_price(6_200.0, 6_000.0, tiny_t, 0.06, 0.30, OptionLeg::Ce)
            .expect("tiny T ITM call");
        let put_otm = black76_price(6_200.0, 6_000.0, tiny_t, 0.06, 0.30, OptionLeg::Pe)
            .expect("tiny T OTM put");
        assert!((call_itm - 200.0).abs() < 1.0e-3);
        assert!(put_otm < 1.0e-6);

        // Invalid inputs fail cleanly with None.
        for (f, k, t, r, v) in [
            (0.0, 6_000.0, 0.1, 0.06, 0.3),
            (-10.0, 6_000.0, 0.1, 0.06, 0.3),
            (6_000.0, 0.0, 0.1, 0.06, 0.3),
            (6_000.0, 6_000.0, 0.0, 0.06, 0.3),
            (6_000.0, 6_000.0, -0.1, 0.06, 0.3),
            (6_000.0, 6_000.0, 0.1, -0.01, 0.3),
            (6_000.0, 6_000.0, 0.1, 0.06, 0.0),
            (6_000.0, 6_000.0, 0.1, 0.06, -0.2),
            (f64::NAN, 6_000.0, 0.1, 0.06, 0.3),
            (6_000.0, f64::INFINITY, 0.1, 0.06, 0.3),
        ] {
            assert_eq!(black76_price(f, k, t, r, v, OptionLeg::Ce), None);
            assert_eq!(black76_price(f, k, t, r, v, OptionLeg::Pe), None);
        }
    }

    #[test]
    fn test_black76_implied_volatility_round_trip_and_bounds() {
        for (f, k, t, r, vol) in [
            (6_000.0, 6_000.0, 20.0 / 365.0, 0.065, 0.35),
            (75_000.0, 73_000.0, 14.0 / 365.0, 0.07, 0.16),
            (75_000.0, 77_000.0, 14.0 / 365.0, 0.07, 0.22),
            (250.0, 240.0, 3.0 / 365.0, 0.06, 0.65),
            (90_000.0, 90_000.0, 1.0 / 365.0, 0.0, 0.12),
            (6_000.0, 5_500.0, 60.0 / 365.0, 0.08, 1.25),
        ] {
            for leg in [OptionLeg::Ce, OptionLeg::Pe] {
                let p = black76_price(f, k, t, r, vol, leg).expect("price");
                let recovered = black76_implied_volatility(f, k, p, t, r, leg).expect("iv");
                assert!(
                    (recovered - vol).abs() <= 1.0e-7,
                    "{leg:?} F={f} K={k} T={t} vol={vol}: recovered={recovered}"
                );
            }
        }

        // Below intrinsic or above upper arbitrage bound -> None.
        let disc = (-0.06_f64 * (30.0 / 365.0)).exp();
        assert_eq!(
            black76_implied_volatility(
                6_200.0,
                6_000.0,
                disc * 200.0,
                30.0 / 365.0,
                0.06,
                OptionLeg::Ce
            ),
            None
        );
        assert_eq!(
            black76_implied_volatility(
                6_200.0,
                6_000.0,
                disc * 6_200.0,
                30.0 / 365.0,
                0.06,
                OptionLeg::Ce
            ),
            None
        );
        assert_eq!(
            black76_implied_volatility(
                6_000.0,
                6_200.0,
                disc * 199.0,
                30.0 / 365.0,
                0.06,
                OptionLeg::Pe
            ),
            None
        );
        assert_eq!(
            black76_implied_volatility(
                6_000.0,
                6_200.0,
                disc * 6_200.0,
                30.0 / 365.0,
                0.06,
                OptionLeg::Pe
            ),
            None
        );
        assert_eq!(
            black76_implied_volatility(6_000.0, 6_000.0, 0.0, 0.1, 0.06, OptionLeg::Ce),
            None
        );
        assert_eq!(
            black76_implied_volatility(6_000.0, 6_000.0, -5.0, 0.1, 0.06, OptionLeg::Pe),
            None
        );
        assert_eq!(
            black76_implied_volatility(6_000.0, 6_000.0, f64::NAN, 0.1, 0.06, OptionLeg::Ce),
            None
        );
    }

    #[test]
    fn test_black76_greeks_finite_differences_and_edge_cases() {
        for (f, k, t, r, vol) in [
            (
                6_000.0_f64,
                6_000.0_f64,
                30.0_f64 / 365.0,
                0.065_f64,
                0.35_f64,
            ),
            (
                75_000.0_f64,
                72_000.0_f64,
                15.0_f64 / 365.0,
                0.07_f64,
                0.18_f64,
            ),
            (220.0_f64, 250.0_f64, 10.0_f64 / 365.0, 0.06_f64, 0.55_f64),
        ] {
            let disc = (-r * t).exp();
            let g_call = black76_greeks(f, k, t, r, vol, OptionLeg::Ce).expect("call greeks");
            let g_put = black76_greeks(f, k, t, r, vol, OptionLeg::Pe).expect("put greeks");

            // Black-76 delta parity: Delta_C - Delta_P = e^{-rT}.
            assert!(((g_call.delta - g_put.delta) - disc).abs() <= 1.0e-12);
            // Gamma and Vega match between Call and Put.
            assert!((g_call.gamma - g_put.gamma).abs() <= 1.0e-12);
            assert!((g_call.vega_per_vol_point - g_put.vega_per_vol_point).abs() <= 1.0e-12);
            // Black-76 Rho is negative for both Call and Put (discounting futures payoff).
            assert!(g_call.rho_per_rate_point < 0.0);
            assert!(g_put.rho_per_rate_point < 0.0);

            for (leg, g) in [(OptionLeg::Ce, g_call), (OptionLeg::Pe, g_put)] {
                let p0 = black76_price(f, k, t, r, vol, leg).expect("p0");
                let hf = f * 1.0e-5;
                let p_up = black76_price(f + hf, k, t, r, vol, leg).expect("up");
                let p_dn = black76_price(f - hf, k, t, r, vol, leg).expect("dn");
                let fd_delta = (p_up - p_dn) / (2.0 * hf);
                let fd_gamma = (p_up - 2.0 * p0 + p_dn) / (hf * hf);

                let hs = 1.0e-5;
                let fd_vega = (black76_price(f, k, t, r, vol + hs, leg).expect("v+")
                    - black76_price(f, k, t, r, vol - hs, leg).expect("v-"))
                    / (2.0 * hs)
                    / POINTS_PER_UNIT;

                let ht = 1.0e-6;
                let fd_theta = -(black76_price(f, k, t + ht, r, vol, leg).expect("t+")
                    - black76_price(f, k, t - ht, r, vol, leg).expect("t-"))
                    / (2.0 * ht)
                    / DAYS_PER_YEAR;

                let hr = 1.0e-5;
                let fd_rho = (black76_price(f, k, t, r + hr, vol, leg).expect("r+")
                    - black76_price(f, k, t, r - hr, vol, leg).expect("r-"))
                    / (2.0 * hr)
                    / POINTS_PER_UNIT;

                assert!((g.delta - fd_delta).abs() <= 1.0e-7, "{leg:?} delta");
                assert!((g.gamma - fd_gamma).abs() <= 1.0e-7, "{leg:?} gamma");
                assert!(
                    (g.vega_per_vol_point - fd_vega).abs() <= 1.0e-7,
                    "{leg:?} vega"
                );
                assert!(
                    (g.theta_per_day - fd_theta).abs() <= 1.0e-5,
                    "{leg:?} theta"
                );
                assert!(
                    (g.rho_per_rate_point - fd_rho).abs() <= 1.0e-7,
                    "{leg:?} rho"
                );
            }
        }

        // Invalid inputs return None.
        assert_eq!(
            black76_greeks(0.0, 6_000.0, 0.1, 0.06, 0.3, OptionLeg::Ce),
            None
        );
        assert_eq!(
            black76_greeks(6_000.0, 6_000.0, 0.0, 0.06, 0.3, OptionLeg::Pe),
            None
        );
        assert_eq!(
            black76_greeks(6_000.0, 6_000.0, 0.1, 0.06, 0.0, OptionLeg::Ce),
            None
        );
    }

    #[test]
    fn test_wave47_greeks_of_mcx_uses_black76_and_leaves_nse_black_scholes_unchanged() {
        // 22:00 IST on 2026-12-24 (winter MCX session, open until 23:55 IST).
        let evening = ist_midnight(2026, 12, 24) + 22 * 3_600;
        let secs_left = 15 * SECS_PER_DAY;
        let rate: f64 = 0.07;
        let cont_r = rate.ln_1p();
        let years = secs_left as f64 / YEAR_SECS;
        let f_rupees = 6_000.0;
        let k_rupees = 6_000.0;
        let vol = 0.32;
        let premium = black76_price(f_rupees, k_rupees, years, cont_r, vol, OptionLeg::Ce)
            .expect("ATM Black-76 price");
        let prem_paise = (premium * PAISE_PER_RUPEE).round() as i64;

        let input = GreeksInput {
            now_ist_ns: evening * NANOS_PER_SEC,
            ends_ist_secs: Ok(evening + secs_left),
            yearly_rate: rate,
            spot_traded_ist_secs: Some(evening - 5),
        };
        let call_row = mcx_row(600_000, OptionLeg::Ce, 600_000, prem_paise, evening);
        let put_row = mcx_row(600_000, OptionLeg::Pe, 600_000, prem_paise, evening);
        let g_call = greeks_of(&call_row, &input).expect("MCX Black-76 call");
        let g_put = greeks_of(&put_row, &input).expect("MCX Black-76 put");

        // Under Black-76 at F == K, identical premiums give identical IV and negative rho for both legs.
        assert!((g_call.implied_volatility - vol).abs() <= 5.0e-4);
        assert!((g_put.implied_volatility - vol).abs() <= 5.0e-4);
        assert!((g_call.implied_volatility - g_put.implied_volatility).abs() <= 1.0e-9);
        assert!(g_call.rho_per_rate_point < 0.0);
        assert!(g_put.rho_per_rate_point < 0.0);

        // Under NSE Black-Scholes (`b = r > 0`) at S == K with the SAME premium, call rho > 0 and IV differs!
        let mut nse_call = call_row.clone();
        nse_call.segment = EXCHANGE_SEGMENT_NSE_FNO;
        let nse_input = GreeksInput {
            spot_traded_ist_secs: Some(ist_midnight(2026, 12, 24) + 55_790),
            ..input
        };
        let g_nse = greeks_of(&nse_call, &nse_input).expect("NSE Black-Scholes call");
        assert!(g_nse.rho_per_rate_point > 0.0);
        assert!((g_nse.implied_volatility - g_call.implied_volatility).abs() > 1.0e-3);

        // Stale MCX underlying futures spot at 22:00 IST (> 60s old) -> SpotStopped.
        let stopped_input = GreeksInput {
            spot_traded_ist_secs: Some(evening - SPOT_BELONGS_SECS - 1),
            ..input
        };
        assert_eq!(
            greeks_of(&call_row, &stopped_input),
            Err(Unknown::SpotStopped)
        );
    }

    proptest! {
        #[test]
        fn proptest_wave47_black76_greeks_of_round_trip_and_always_finite(
            fut_paise in 10_000_i64..9_000_000,
            pct_away in -8_i64..=8,
            secs in 3_600_i64..5_000_000,
            vol in 0.08_f64..1.5,
            call in any::<bool>(),
        ) {
            let leg = if call { OptionLeg::Ce } else { OptionLeg::Pe };
            let strike_paise = fut_paise + fut_paise * pct_away / 100;
            let years = secs as f64 / YEAR_SECS;
            let rate: f64 = 0.07;
            let cont_r = rate.ln_1p();
            let f = fut_paise as f64 / PAISE_PER_RUPEE;
            let k = strike_paise as f64 / PAISE_PER_RUPEE;
            let price = black76_price(f, k, years, cont_r, vol, leg).expect("price");
            let want = black76_greeks(f, k, years, cont_r, vol, leg).expect("greeks");
            let prem_paise = (price * PAISE_PER_RUPEE).round();
            prop_assume!(prem_paise >= 1.0 && want.vega_per_vol_point > 0.05);
            let at = ist_midnight(2026, 12, 24) + 21 * 3_600;
            let row = mcx_row(strike_paise, leg, fut_paise, prem_paise as i64, at);
            let input = GreeksInput {
                now_ist_ns: at * NANOS_PER_SEC,
                ends_ist_secs: Ok(at + secs),
                yearly_rate: rate,
                spot_traded_ist_secs: Some(at),
            };
            let g = greeks_of(&row, &input).expect("Black-76 round-trip");
            for v in [
                g.implied_volatility,
                g.delta,
                g.gamma,
                g.vega_per_vol_point,
                g.theta_per_day,
                g.rho_per_rate_point,
            ] {
                prop_assert!(v.is_finite());
            }
            prop_assert!((g.implied_volatility - vol).abs() <= 0.0015);
            prop_assert!((g.delta - want.delta).abs() <= 0.01);
        }
    }
}
