//! The exchange's price rules an order must respect, as pure integer checks:
//!
//! 1. **Daily band**: each option contract has a lowest and a highest legal
//!    price for the day ([`ContractBand`]). A limit outside it is rejected,
//!    and a price locked at it cannot be traded.
//! 2. **Recent trades** (NSE's limit price protection): a buy limit far above,
//!    or a sell limit far below, the average of the last 30 seconds of trades
//!    is rejected ([`RecentTrades::check`]).
//! 3. **Stock band steps**: an F&O stock is slowed down when its price reaches
//!    a step away from the previous close ([`near_stock_step`]).
//!
//! The numbers of 2 and 3 are never in this file: they come from config and
//! an empty config answers "not known".
//!
//! # Where the rules come from, and where this differs from brutex
//!
//! brutex, branch `cloud/spikefade-v34int-20261116` (7a5428d3):
//! `crates/spikefade/src/f7.rs` (the band file) and
//! `pinned/common-fill-v26/src/tape.rs` (`lpp_check`, `known_band`). Read for
//! behaviour, not copied. [`RecentTrades::check`] gives the same three answers
//! on the same trades: a buy is judged on the lowest average the exchange could
//! have used, a sell on the highest. Differences:
//!
//! - brutex keeps clipping on the side a print has not passed; here one print
//!   outside the band makes the whole band unknown. For futures NSE moves the
//!   opposite side too when it widens a band (summaries of NSE/FAOP/63405);
//!   whether it does so for options was not confirmed, so nothing is assumed.
//! - brutex removes the volume of a second whose every print sits at the band.
//!   Here the clipped limit does it: the fill model adds one tick against us,
//!   so a second that touched the band prices past the limit and fills
//!   nothing. That is a little stricter (a second that traded at the band and
//!   below it also fills nothing).
//! - The stock-option limits during a stock's cooling-off (NSE/FAOP/64995) are
//!   not modelled in either.
//!
//! Everything is O(1) or one pass over [`RECENT_TRADED_SECONDS`] slots, per
//! order or per closed second, never per tick. No allocation.

use super::engine::Side;
use super::worst_fill::{BPS_DENOMINATOR, MAX_PRICE_PAISE};

/// NSE averages the last 30 seconds of trades (brutex `tape.rs` `lpp_check`).
pub const AVERAGE_WINDOW_SECS: i64 = 30;
/// Older than 15 minutes 30 seconds there is no usable average (same source).
pub const AVERAGE_STALE_SECS: i64 = 15 * 60 + 30;
/// Traded seconds kept per contract. The check reads at most 61: 30 before the
/// newest second that is 30 s old, that second, and the 30 after it.
pub const RECENT_TRADED_SECONDS: usize = 64;

/// One contract's legal prices for one day. Only built when they make sense.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContractBand {
    lower_paise: i64,
    upper_paise: i64,
    tick_paise: i64,
}

impl ContractBand {
    /// `None` when a value is not a price, the band is empty, or the tick does
    /// not fit inside the band. O(1).
    #[must_use]
    pub const fn checked(lower_paise: i64, upper_paise: i64, tick_paise: i64) -> Option<Self> {
        if lower_paise <= 0
            || upper_paise <= lower_paise
            || upper_paise > MAX_PRICE_PAISE
            || tick_paise <= 0
            || tick_paise > upper_paise - lower_paise
        {
            return None;
        }
        Some(Self {
            lower_paise,
            upper_paise,
            tick_paise,
        })
    }

    /// `(lowest, highest)`, for [`super::order_price::marketable_limit`]. O(1).
    #[must_use]
    pub const fn limits(&self) -> (i64, i64) {
        (self.lower_paise, self.upper_paise)
    }

    /// The contract's price step. O(1).
    #[must_use]
    pub const fn tick_paise(&self) -> i64 {
        self.tick_paise
    }

    /// Whether `paise` is a legal price. O(1).
    #[must_use]
    pub const fn holds(&self, paise: i64) -> bool {
        paise >= self.lower_paise && paise <= self.upper_paise
    }
}

/// The lowest and highest price a contract printed today, as far as we saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayRange {
    low_paise: i64,
    high_paise: i64,
}

impl DayRange {
    /// Nothing printed yet.
    pub const EMPTY: Self = Self {
        low_paise: i64::MAX,
        high_paise: i64::MIN,
    };

    /// One closed second. O(1): two compares.
    #[inline]
    pub fn widen(&mut self, high_paise: i64, low_paise: i64) {
        self.high_paise = self.high_paise.max(high_paise);
        self.low_paise = self.low_paise.min(low_paise);
    }

    const fn is_empty(&self) -> bool {
        self.high_paise < self.low_paise
    }
}

/// What is known about a contract's band now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandState {
    /// No row for the contract today.
    Unknown,
    /// The morning band still explains every price seen.
    Holds(ContractBand),
    /// It traded outside the morning band: the exchange changed it and the new
    /// one is not known.
    Moved(ContractBand),
}

/// Compares the morning band with the day's prints and the last price. O(1).
#[must_use]
pub const fn band_state(
    band: Option<ContractBand>,
    range: &DayRange,
    last_paise: i64,
) -> BandState {
    let Some(band) = band else {
        return BandState::Unknown;
    };
    let seen_ok = range.is_empty() || (band.holds(range.low_paise) && band.holds(range.high_paise));
    if seen_ok && band.holds(last_paise) {
        BandState::Holds(band)
    } else {
        BandState::Moved(band)
    }
}

/// Whether the last price leaves no room to fill `side`: one tick against us
/// is already past the band. O(1).
#[must_use]
pub const fn locked_for(band: &ContractBand, side: Side, last_paise: i64) -> bool {
    match side {
        Side::Buy => last_paise > band.upper_paise - band.tick_paise,
        Side::Sell => last_paise < band.lower_paise + band.tick_paise,
    }
}

/// How far a limit may sit from the recent average. Built from config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecentTradesRule {
    /// Up to this average, a fixed distance applies.
    low_average_paise: i64,
    low_distance_paise: i64,
    /// Above it, this share of the average.
    distance_bps: u32,
}

impl RecentTradesRule {
    /// `None` when a number is missing (zero) or makes no sense. O(1).
    #[must_use]
    pub const fn checked(
        low_average_paise: i64,
        low_distance_paise: i64,
        distance_bps: u32,
    ) -> Option<Self> {
        if low_average_paise <= 0
            || low_average_paise > MAX_PRICE_PAISE
            || low_distance_paise <= 0
            || low_distance_paise > MAX_PRICE_PAISE
            || distance_bps == 0
            || distance_bps >= BPS_DENOMINATOR
        {
            return None;
        }
        Some(Self {
            low_average_paise,
            low_distance_paise,
            distance_bps,
        })
    }

    /// The furthest legal limit for `side` at average `r`: whole paise, on the
    /// legal side. O(1).
    fn furthest(&self, side: Side, r: i64) -> i64 {
        if r <= self.low_average_paise {
            return match side {
                Side::Buy => r.saturating_add(self.low_distance_paise),
                Side::Sell => r.saturating_sub(self.low_distance_paise),
            };
        }
        let den = i128::from(BPS_DENOMINATOR);
        let bps = i128::from(self.distance_bps);
        let raw = match side {
            Side::Buy => i128::from(r) * (den + bps) / den,
            Side::Sell => (i128::from(r) * (den - bps) + den - 1) / den,
        };
        i64::try_from(raw).unwrap_or(i64::MAX)
    }
}

/// The answer of [`RecentTrades::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecentTradesCheck {
    Allowed,
    /// The exchange would reject it; `furthest_paise` is the furthest limit it
    /// would take.
    TooFar {
        furthest_paise: i64,
    },
    /// No trade to judge it by.
    Unknown,
}

#[derive(Debug, Clone, Copy)]
struct TradedSecond {
    sec: i64,
    high_paise: i64,
    low_paise: i64,
}

/// The last [`RECENT_TRADED_SECONDS`] seconds of one contract that HAD trades
/// (not clock seconds: a quiet option may have traded minutes ago). Fixed
/// size, about 1.5 KB.
#[derive(Debug, Clone)]
pub struct RecentTrades {
    ring: [TradedSecond; RECENT_TRADED_SECONDS],
    /// The next slot to write.
    next: usize,
}

impl RecentTrades {
    const NO_SECOND: i64 = i64::MIN;

    /// Nothing traded yet.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            ring: [TradedSecond {
                sec: Self::NO_SECOND,
                high_paise: 0,
                low_paise: 0,
            }; RECENT_TRADED_SECONDS],
            next: 0,
        }
    }

    /// Adds one closed second. Refuses invalid timestamps or prices so a bad
    /// print cannot poison the recent-trades range. O(1): one slot.
    #[inline]
    pub fn push_second(&mut self, sec: i64, high_paise: i64, low_paise: i64) {
        if sec == Self::NO_SECOND
            || low_paise <= 0
            || high_paise < low_paise
            || high_paise > MAX_PRICE_PAISE
        {
            return;
        }
        self.ring[self.next] = TradedSecond {
            sec,
            high_paise,
            low_paise,
        };
        self.next = (self.next + 1) % RECENT_TRADED_SECONDS;
    }

    // O(1) EXEMPT: begin — a fixed ring of 64 slots, read twice per ORDER.
    /// Would the exchange take `limit_paise` for `side`, sent at `at_sec`?
    ///
    /// The exchange compares it with an average of the last 30 seconds that
    /// only the exchange knows. That average lies between the lowest and the
    /// highest print from 30 s before the newest trade that is at least 30 s
    /// old up to now; a buy is judged on the lowest, a sell on the highest.
    /// Two passes over [`RECENT_TRADED_SECONDS`] slots, no allocation.
    #[must_use]
    pub fn check(
        &self,
        rule: &RecentTradesRule,
        side: Side,
        limit_paise: i64,
        at_sec: i64,
    ) -> RecentTradesCheck {
        let settled = at_sec.saturating_sub(AVERAGE_WINDOW_SECS);
        let newest = self
            .ring
            .iter()
            .map(|t| t.sec)
            .filter(|s| *s != Self::NO_SECOND && *s <= settled)
            .max();
        let Some(newest) = newest else {
            return RecentTradesCheck::Unknown;
        };
        if newest < at_sec.saturating_sub(AVERAGE_STALE_SECS) {
            return RecentTradesCheck::Unknown;
        }
        let from = newest.saturating_sub(AVERAGE_WINDOW_SECS);
        let mut range = DayRange::EMPTY;
        for t in self
            .ring
            .iter()
            .filter(|t| t.sec != Self::NO_SECOND && t.sec >= from && t.sec < at_sec)
        {
            range.widen(t.high_paise, t.low_paise);
        }
        if range.is_empty() {
            return RecentTradesCheck::Unknown;
        }
        let average = match side {
            Side::Buy => range.low_paise,
            Side::Sell => range.high_paise,
        };
        let furthest_paise = rule.furthest(side, average);
        let too_far = match side {
            Side::Buy => limit_paise > furthest_paise,
            Side::Sell => limit_paise < furthest_paise,
        };
        if too_far {
            RecentTradesCheck::TooFar { furthest_paise }
        } else {
            RecentTradesCheck::Allowed
        }
    }
    // O(1) EXEMPT: end
}

/// The most stock steps a rule may list.
pub const STOCK_STEPS_MAX: usize = 8;

/// The steps at which the exchange slows an F&O stock down. Built from config.
///
/// The steps are not equal: a summary of NSE/FAOP/63405 says two of 5%, two of
/// 3%, then 2% each, after the first band (the circular itself could not be
/// opened when this was written). So the rule is a list, and its last step
/// repeats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StockStepRule {
    steps_bps: [u32; STOCK_STEPS_MAX],
    len: usize,
    near_bps: u32,
}

impl StockStepRule {
    /// `steps_bps[0]` is the first step's distance from the previous close;
    /// each later one is added to the step before it. `None` when the list is
    /// empty or too long, a step is zero or above 100%, or the "near" distance
    /// is zero or would cover a whole step. O([`STOCK_STEPS_MAX`]).
    #[must_use]
    pub fn checked(steps_bps: &[u32], near_bps: u32) -> Option<Self> {
        let mut kept = [0; STOCK_STEPS_MAX];
        let len = steps_bps.len();
        if len == 0 || near_bps == 0 {
            return None;
        }
        kept.get_mut(..len)?.copy_from_slice(steps_bps);
        steps_bps
            .iter()
            .all(|s| *s > near_bps && *s <= BPS_DENOMINATOR)
            .then_some(Self {
                steps_bps: kept,
                len,
                near_bps,
            })
    }
}

/// Whether a stock sits just below, or exactly at, its next band step. Either
/// direction. `None` when a price is missing or not a price. O(1): at most
/// [`STOCK_STEPS_MAX`] additions.
#[must_use]
pub fn near_stock_step(
    rule: &StockStepRule,
    last_paise: i64,
    prev_close_paise: i64,
) -> Option<bool> {
    if last_paise <= 0
        || last_paise > MAX_PRICE_PAISE
        || prev_close_paise <= 0
        || prev_close_paise > MAX_PRICE_PAISE
    {
        return None;
    }
    // Compared as `move x 10,000` against `step x close`, so nothing is
    // rounded.
    let close = i128::from(prev_close_paise);
    let moved = (i128::from(last_paise) - close).abs() * i128::from(BPS_DENOMINATOR);
    let near = i128::from(rule.near_bps) * close;
    let (mut at, mut step) = (0_i128, 0_i128);
    for bps in rule.steps_bps.iter().take(rule.len) {
        step = i128::from(*bps) * close;
        at += step;
        if moved <= at {
            return Some(at - moved <= near);
        }
    }
    // Past the listed steps the last one repeats. `checked` allows no empty
    // list and no zero step, so `step` is above zero here.
    let into = (moved - at).checked_rem_euclid(step)?;
    Some(into == 0 || step - into <= near)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// brutex's published numbers: Rs 20 up to Rs 50, 40% above.
    fn rule() -> RecentTradesRule {
        RecentTradesRule::checked(5_000, 2_000, 4_000).expect("rule")
    }

    fn band(lo: i64, hi: i64) -> ContractBand {
        ContractBand::checked(lo, hi, 5).expect("band")
    }

    #[test]
    fn test_contract_band_checked_limits_tick_paise_and_holds() {
        let b = ContractBand::checked(135_650, 251_520, 5).expect("a real NIFTY row");
        assert_eq!(b.limits(), (135_650, 251_520));
        assert_eq!(b.tick_paise(), 5);
        assert!(b.holds(135_650) && b.holds(251_520));
        assert!(!b.holds(135_649) && !b.holds(251_521));
        for bad in [
            (0, 100, 5),
            (-5, 100, 5),
            (100, 100, 5),
            (100, 90, 5),
            (100, 104, 5),
            (5, 100, 0),
            (5, 100, -1),
            (5, MAX_PRICE_PAISE + 1, 5),
        ] {
            assert_eq!(ContractBand::checked(bad.0, bad.1, bad.2), None, "{bad:?}");
        }
    }

    #[test]
    fn test_band_state_unknown_holds_moved_and_day_range_widen() {
        let b = band(1_000, 2_000);
        let mut r = DayRange::EMPTY;
        assert_eq!(band_state(None, &r, 1_500), BandState::Unknown);
        assert_eq!(band_state(Some(b), &r, 1_500), BandState::Holds(b));
        assert_eq!(band_state(Some(b), &r, 2_005), BandState::Moved(b));
        r.widen(2_000, 1_000);
        assert_eq!(band_state(Some(b), &r, 1_500), BandState::Holds(b));
        r.widen(2_005, 1_400);
        assert_eq!(
            band_state(Some(b), &r, 1_500),
            BandState::Moved(b),
            "one print past the band is remembered after the price comes back"
        );
    }

    #[test]
    fn test_locked_for_is_the_last_tick_on_our_side_only() {
        let b = band(1_000, 2_000);
        assert!(locked_for(&b, Side::Buy, 2_000));
        assert!(!locked_for(&b, Side::Buy, 1_995));
        assert!(!locked_for(&b, Side::Buy, 1_000));
        assert!(locked_for(&b, Side::Sell, 1_000));
        assert!(!locked_for(&b, Side::Sell, 1_005));
        assert!(!locked_for(&b, Side::Sell, 2_000));
    }

    #[test]
    fn test_recent_trades_rule_checked_refuses_an_unfilled_rule() {
        for bad in [
            (0, 0, 0),
            (0, 2_000, 4_000),
            (5_000, 0, 4_000),
            (5_000, 2_000, 0),
            (5_000, 2_000, 10_000),
        ] {
            assert_eq!(RecentTradesRule::checked(bad.0, bad.1, bad.2), None);
        }
    }

    /// The cases of brutex's own test `v34i_f7_lpp_ref_bounds_for_buy`:
    /// prints of Rs 100 forty seconds ago and Rs 200 thirty-five seconds ago.
    #[test]
    fn test_recent_trades_empty_push_second_and_check_match_brutex() {
        let t = 36_000;
        let mut r = RecentTrades::empty();
        assert_eq!(
            r.check(&rule(), Side::Buy, 100, t),
            RecentTradesCheck::Unknown
        );
        r.push_second(t - 40, 10_000, 10_000);
        r.push_second(t - 35, 20_000, 20_000);
        assert_eq!(
            r.check(&rule(), Side::Buy, 15_000, t),
            RecentTradesCheck::TooFar {
                furthest_paise: 14_000
            }
        );
        assert_eq!(
            r.check(&rule(), Side::Buy, 14_000, t),
            RecentTradesCheck::Allowed
        );
        assert_eq!(
            r.check(&rule(), Side::Sell, 11_000, t),
            RecentTradesCheck::TooFar {
                furthest_paise: 12_000
            }
        );
        assert_eq!(
            r.check(&rule(), Side::Sell, 13_000, t),
            RecentTradesCheck::Allowed
        );
        assert_eq!(
            r.check(&rule(), Side::Buy, 15_000, t + 20 * 60),
            RecentTradesCheck::Unknown
        );
    }

    #[test]
    fn test_recent_trades_low_price_uses_rupees_and_edges_of_the_window() {
        let t = 36_000;
        let mut r = RecentTrades::empty();
        r.push_second(t - 29, 5_000, 5_000);
        assert_eq!(
            r.check(&rule(), Side::Buy, 7_000, t),
            RecentTradesCheck::Unknown,
            "a trade 29 s old is not settled"
        );
        assert_eq!(
            r.check(&rule(), Side::Buy, 7_000, t + 1),
            RecentTradesCheck::Allowed
        );
        assert_eq!(
            r.check(&rule(), Side::Buy, 7_001, t + 1),
            RecentTradesCheck::TooFar {
                furthest_paise: 7_000
            }
        );
        // 15 min 30 s after the only trade it still answers; a second later not.
        assert_ne!(
            r.check(&rule(), Side::Buy, 1, t - 29 + AVERAGE_STALE_SECS),
            RecentTradesCheck::Unknown
        );
        assert_eq!(
            r.check(&rule(), Side::Buy, 1, t - 28 + AVERAGE_STALE_SECS),
            RecentTradesCheck::Unknown
        );
        // Rs 20 below Rs 15 is under zero: every sell limit is allowed.
        let mut low = RecentTrades::empty();
        low.push_second(t - 30, 1_500, 1_500);
        assert_eq!(
            low.check(&rule(), Side::Sell, 5, t),
            RecentTradesCheck::Allowed
        );
    }

    #[test]
    fn test_stock_step_rule_checked_and_near_stock_step_edges() {
        let long = [500; STOCK_STEPS_MAX + 1];
        assert_eq!(StockStepRule::checked(&[], 50), None);
        for (steps, near) in [
            (&[0, 500][..], 50),
            (&[1_000, 0][..], 50),
            (&[1_000, 500][..], 0),
            (&[1_000, 500][..], 500),
            (&[1_000, 500, 40][..], 50),
            (&[20_000][..], 50),
            (&long[..], 50),
        ] {
            assert_eq!(StockStepRule::checked(steps, near), None, "{steps:?}");
        }
        assert!(StockStepRule::checked(&long[1..], 50).is_some());
        // Example numbers, not a claim about the exchange.
        let r = StockStepRule::checked(&[1_000, 500, 300], 100).expect("rule");
        let near = |last| near_stock_step(&r, last, 100_000);
        for (last, want) in [
            (100_000, false),
            (108_999, false),
            (109_000, true),
            (110_000, true), // exactly at the step
            (110_001, false),
            (113_999, false),
            (114_000, true), // the second step is 15%
            (115_000, true),
            (116_999, false),
            (117_000, true), // the third is 18%
            (118_000, true),
            (119_999, false),
            (120_000, true), // and the last one repeats: 21%, 24%
            (121_000, true),
            (121_001, false),
            (123_000, true),
            (91_000, true), // falling counts the same
            (91_001, false),
        ] {
            assert_eq!(near(last), Some(want), "{last}");
        }
        for (last, close) in [(0, 1), (1, 0), (-1, 1), (MAX_PRICE_PAISE + 1, 1)] {
            assert_eq!(near_stock_step(&r, last, close), None);
        }
    }

    proptest! {
        /// Against a plain model over the whole trade list: keeping only 64
        /// traded seconds never changes an answer.
        #[test]
        fn proptest_recent_trades_check_equals_the_full_list_model(
            gaps in prop::collection::vec((1i64..40, 5i64..60_000, 0i64..500), 0..200),
            wait in 0i64..1_200,
            limit in 1i64..100_000,
            buy in any::<bool>(),
        ) {
            let side = if buy { Side::Buy } else { Side::Sell };
            let mut sec = 33_300;
            let mut ring = RecentTrades::empty();
            let mut all = Vec::new();
            for (gap, low, wide) in gaps {
                sec += gap;
                ring.push_second(sec, low + wide, low);
                all.push((sec, low + wide, low));
            }
            // An order goes out after the last closed second.
            let at = sec + 1 + wait;
            let p = all.iter().map(|t| t.0).filter(|s| *s <= at - 30).max();
            let want = match p {
                Some(p) if p >= at - AVERAGE_STALE_SECS => {
                    let w = all.iter().filter(|t| t.0 >= p - 30 && t.0 < at);
                    if buy {
                        let r = w.map(|t| t.2).min().expect("p itself");
                        if r <= 5_000 { limit <= r + 2_000 } else { limit * 10 <= r * 14 }
                    } else {
                        let r = w.map(|t| t.1).max().expect("p itself");
                        if r <= 5_000 { limit >= r - 2_000 } else { limit * 10 >= r * 6 }
                    }
                }
                _ => {
                    prop_assert_eq!(ring.check(&rule(), side, limit, at), RecentTradesCheck::Unknown);
                    return Ok(());
                }
            };
            let got = ring.check(&rule(), side, limit, at);
            prop_assert_eq!(got == RecentTradesCheck::Allowed, want);
            if let RecentTradesCheck::TooFar { furthest_paise } = got {
                prop_assert_eq!(
                    ring.check(&rule(), side, furthest_paise, at),
                    RecentTradesCheck::Allowed,
                    "the furthest limit is itself legal"
                );
            }
        }

        /// No input overflows, and up and down moves are judged alike.
        #[test]
        fn proptest_near_stock_step_never_panics_and_is_symmetric(
            close in 1i64..=MAX_PRICE_PAISE / 2,
            part in 0i64..1_000,
        ) {
            let r = StockStepRule::checked(&[1_000, 500, 300], 100).expect("rule");
            let d = close / 1_000 * part;
            prop_assume!(close - d > 0);
            prop_assert_eq!(
                near_stock_step(&r, close + d, close),
                near_stock_step(&r, close - d, close)
            );
        }

        #[test]
        fn proptest_locked_for_and_band_state_survive_any_i64(
            lo in any::<i64>(), hi in any::<i64>(), tick in any::<i64>(), last in any::<i64>(),
        ) {
            if let Some(b) = ContractBand::checked(lo, hi, tick) {
                let _ = locked_for(&b, Side::Buy, last);
                let _ = locked_for(&b, Side::Sell, last);
                let holds = band_state(Some(b), &DayRange::EMPTY, last) == BandState::Holds(b);
                prop_assert_eq!(holds, b.holds(last));
            }
        }
    }

    #[test]
    fn test_wave42_recent_trades_push_second_rejects_invalid_inputs() {
        let mut ring = RecentTrades::empty();
        // Invalid pushes must be ignored and leave the ring Unknown.
        ring.push_second(RecentTrades::NO_SECOND, 10_000, 9_900);
        ring.push_second(100, 10_000, 0);
        ring.push_second(101, 10_000, -5);
        ring.push_second(102, 9_900, 10_000);
        ring.push_second(103, MAX_PRICE_PAISE + 1, 10_000);
        assert_eq!(
            ring.check(&rule(), Side::Buy, 10_000, 135),
            RecentTradesCheck::Unknown,
            "invalid push_second entries must never pollute the window"
        );

        // Valid push works immediately afterward once 30s settled.
        ring.push_second(104, 10_000, 10_000);
        assert_eq!(
            ring.check(&rule(), Side::Buy, 10_000, 135),
            RecentTradesCheck::Allowed
        );
    }
}
