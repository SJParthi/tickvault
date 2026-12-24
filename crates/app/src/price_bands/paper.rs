//! What the live PAPER chain asks, once per order: the limit price with the
//! exchange's rules applied ([`PaperPriceLimits::price`]).
//!
//! With every switch off it is exactly the plain marketable limit and keeps
//! nothing. With one on, each closed second of trades costs one or two array
//! writes ([`PaperPriceLimits::on_second`]).
//!
//! Memory, only while its switch is on: 16 bytes a contract for the day's
//! range, about 1.5 KB a contract for the recent trades (about 39 MB at the
//! 25,000 contract ceiling), sized once when the chain is built.

use tickvault_common::types::ExchangeSegment;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::engine::Side;
use tickvault_trading::brutex_host::order_price::{LimitPrice, marketable_limit};
use tickvault_trading::brutex_host::price_limits::{
    BandState, DayRange, RecentTrades, RecentTradesCheck, RecentTradesRule, band_state, locked_for,
};
use tickvault_trading::brutex_host::worst_fill::SecondBar;

use super::{
    PriceBandGate, REASON_BAND_MOVED, REASON_BAND_UNKNOWN, REASON_PRICE_AT_BAND, REASON_TOO_FAR,
    REASON_TRADES_RULE_MISSING,
};
use crate::contract_underlying_map::global_contract_underlying_map;

/// The reason used before this module existed: no limit price can fill.
pub const REASON_LIMIT_REFUSED: &str = "limit_price_refused";

/// One order asking for its limit price.
#[derive(Debug, Clone, Copy)]
pub struct LimitAsk {
    pub key: InstrumentKey,
    /// The contract's index in the chain's universe.
    pub key_index: u32,
    pub side: Side,
    /// It closes a position: never refused by a price rule.
    pub exit: bool,
    pub last_paise: i64,
    /// Our own distance from the last price, basis points.
    pub band_bps: u32,
    /// The price step the chain was set up with.
    pub tick_paise: i64,
    pub qty: u64,
    /// The first second after the decision candle.
    pub at_sec: i64,
}

/// The limit to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PricedLimit {
    pub limit: LimitPrice,
    /// The price step it sits on: the exchange file's when that is used.
    pub tick_paise: i64,
    /// What the checks saw, for the order's row. `None` with all of them off.
    pub note: Option<String>,
}

/// Words joined by `;` for the row.
#[derive(Default)]
struct Note(String);

impl Note {
    fn add(&mut self, word: &str) {
        if !self.0.is_empty() {
            self.0.push(';');
        }
        self.0.push_str(word);
    }

    fn done(self) -> Option<String> {
        (!self.0.is_empty()).then_some(self.0)
    }
}

/// See the module docs. Owned by the paper chain.
#[derive(Debug)]
pub struct PaperPriceLimits {
    gate: &'static PriceBandGate,
    keys: usize,
    day: i64,
    recent_rule: Option<RecentTradesRule>,
    /// Per contract; empty while the band check is off.
    ranges: Vec<DayRange>,
    /// Per contract; empty while the recent-trades check is off.
    recent: Vec<RecentTrades>,
}

impl PaperPriceLimits {
    // O(1) EXEMPT: begin — cold: built once with the chain, reset once a day.
    /// Sizes what the switches need. `day` is the IST day number.
    #[must_use]
    pub fn new(gate: &'static PriceBandGate, keys: usize, day: i64) -> Self {
        let mut limits = Self {
            gate,
            keys,
            day,
            recent_rule: None,
            ranges: Vec::new(),
            recent: Vec::new(),
        };
        limits.new_day(day);
        limits
    }

    /// A new trading day: yesterday's prints are forgotten. O(contracts).
    pub fn new_day(&mut self, day: i64) {
        self.day = day;
        self.ranges.clear();
        self.recent.clear();
        if self.gate.checks_daily_band() {
            self.ranges.resize(self.keys, DayRange::EMPTY);
        }
        if self.gate.checks_recent_trades() {
            self.recent.resize(self.keys, RecentTrades::empty());
            self.recent_rule = self.gate.recent_trades_rule(day);
        }
    }
    // O(1) EXEMPT: end

    /// One closed second of a contract's trades. O(1), no allocation.
    #[inline]
    pub fn on_second(&mut self, key_index: u32, bar: &SecondBar) {
        let i = key_index as usize;
        if let Some(range) = self.ranges.get_mut(i) {
            range.widen(bar.high_paise, bar.low_paise);
        }
        if let Some(recent) = self.recent.get_mut(i) {
            recent.push_second(bar.sec, bar.high_paise, bar.low_paise);
        }
    }

    /// The limit price of one order, or why a new position is refused. O(1)
    /// plus one pass over the contract's recent seconds; allocates only the
    /// row's note.
    ///
    /// # Errors
    /// A reason for the order's row. An exit gets one only when no limit can
    /// be built without any check either.
    pub fn price(&self, ask: &LimitAsk) -> Result<PricedLimit, &'static str> {
        let band = self
            .ranges
            .get(ask.key_index as usize)
            .map(|range| band_state(self.gate.band_of(self.day, ask.key), range, ask.last_paise));
        let mut note = Note::default();
        let (mut limit, tick_paise) = if ask.exit {
            exit_limit(ask, band, &mut note)?
        } else {
            self.entry_allowed(ask)?;
            entry_limit(ask, band)?
        };
        if let Some(b) = band.and_then(|b| match b {
            BandState::Holds(b) | BandState::Moved(b) => Some(b),
            BandState::Unknown => None,
        }) {
            let (low, high) = b.limits();
            note.add(&format!("band_paise={low}..{high}"));
        }
        self.apply_recent_trades(ask, tick_paise, &mut limit, &mut note)?;
        Ok(PricedLimit {
            limit,
            tick_paise,
            note: note.done(),
        })
    }

    /// The stock check, for a new position only.
    fn entry_allowed(&self, ask: &LimitAsk) -> Result<(), &'static str> {
        if !self.gate.checks_stock_move() {
            return Ok(());
        }
        let owner = ExchangeSegment::from_byte(ask.key.exchange_segment)
            .and_then(|s| global_contract_underlying_map().owner_of(ask.key.security_id, s));
        self.gate
            .stock_refusal(self.day, ask.key, owner)
            .map_or(Ok(()), Err)
    }

    fn apply_recent_trades(
        &self,
        ask: &LimitAsk,
        tick_paise: i64,
        limit: &mut LimitPrice,
        note: &mut Note,
    ) -> Result<(), &'static str> {
        let Some(recent) = self.recent.get(ask.key_index as usize) else {
            return Ok(());
        };
        if ExchangeSegment::from_byte(ask.key.exchange_segment) != Some(ExchangeSegment::NseFno) {
            // The rule is NSE's, for its derivatives.
            note.add("recent_trades=not_nse_fno");
            return Ok(());
        }
        let Some(rule) = self.recent_rule else {
            if ask.exit {
                note.add(REASON_TRADES_RULE_MISSING);
                return Ok(());
            }
            return Err(REASON_TRADES_RULE_MISSING);
        };
        match recent.check(&rule, ask.side, limit.price_paise, ask.at_sec) {
            RecentTradesCheck::Allowed => {}
            RecentTradesCheck::Unknown => note.add("recent_trades=unknown"),
            RecentTradesCheck::TooFar { .. } if !ask.exit => return Err(REASON_TOO_FAR),
            RecentTradesCheck::TooFar { furthest_paise } => {
                let over = furthest_paise.rem_euclid(tick_paise);
                let on_step = match ask.side {
                    Side::Buy => furthest_paise - over,
                    Side::Sell if over == 0 => furthest_paise,
                    Side::Sell => furthest_paise + (tick_paise - over),
                };
                let still_fills = match ask.side {
                    Side::Buy => on_step >= ask.last_paise,
                    Side::Sell => on_step <= ask.last_paise,
                };
                if still_fills {
                    limit.price_paise = on_step;
                    note.add("recent_trades=pulled_back");
                } else {
                    // Sent anyway: an exit is never held back here. A real
                    // exchange would reject this price.
                    note.add("recent_trades=would_be_rejected");
                }
            }
        }
        Ok(())
    }
}

/// A new position: the band must be known, hold, and leave room to fill.
fn entry_limit(ask: &LimitAsk, band: Option<BandState>) -> Result<(LimitPrice, i64), &'static str> {
    let (tick, circuit) = match band {
        None => (ask.tick_paise, None),
        Some(BandState::Unknown) => return Err(REASON_BAND_UNKNOWN),
        Some(BandState::Moved(_)) => return Err(REASON_BAND_MOVED),
        Some(BandState::Holds(b)) if locked_for(&b, ask.side, ask.last_paise) => {
            return Err(REASON_PRICE_AT_BAND);
        }
        Some(BandState::Holds(b)) => (b.tick_paise(), Some(b.limits())),
    };
    plain_limit(ask, tick, circuit)
        .map(|l| (l, tick))
        .ok_or(REASON_LIMIT_REFUSED)
}

/// An exit: the strictest limit that can still fill, down to the one it would
/// get with no check at all.
fn exit_limit(
    ask: &LimitAsk,
    band: Option<BandState>,
    note: &mut Note,
) -> Result<(LimitPrice, i64), &'static str> {
    if let Some(state) = band {
        match state {
            BandState::Unknown => note.add(REASON_BAND_UNKNOWN),
            BandState::Moved(b) => {
                note.add(REASON_BAND_MOVED);
                if let Some(l) = plain_limit(ask, b.tick_paise(), None) {
                    return Ok((l, b.tick_paise()));
                }
            }
            BandState::Holds(b) => {
                if locked_for(&b, ask.side, ask.last_paise) {
                    note.add(REASON_PRICE_AT_BAND);
                }
                if let Some(l) = plain_limit(ask, b.tick_paise(), Some(b.limits())) {
                    return Ok((l, b.tick_paise()));
                }
                note.add("price_band_not_used");
            }
        }
    }
    plain_limit(ask, ask.tick_paise, None)
        .map(|l| (l, ask.tick_paise))
        .ok_or(REASON_LIMIT_REFUSED)
}

fn plain_limit(ask: &LimitAsk, tick: i64, circuit: Option<(i64, i64)>) -> Option<LimitPrice> {
    marketable_limit(
        ask.side,
        ask.last_paise,
        ask.band_bps,
        tick,
        ask.qty,
        None,
        circuit,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{DAY, OPTION, all_on, day_with, gate};
    use super::super::{DayLimits, default_gate};
    use super::*;
    use proptest::prelude::*;
    use tickvault_common::price_bands_config::PriceBandsConfig;
    use tickvault_trading::brutex_host::order_price::LimitBound;

    const T: i64 = DAY * 86_400 + 36_000;

    fn band_only() -> PriceBandsConfig {
        PriceBandsConfig {
            check_daily_band: true,
            ..PriceBandsConfig::default()
        }
    }

    fn trades_only() -> PriceBandsConfig {
        PriceBandsConfig {
            check_daily_band: false,
            check_stock_move: false,
            ..all_on()
        }
    }

    fn with(config: &PriceBandsConfig, day: DayLimits) -> PaperPriceLimits {
        let g = gate(config);
        g.publish_day(day);
        PaperPriceLimits::new(g, 2, DAY)
    }

    fn ask(side: Side, exit: bool, last_paise: i64) -> LimitAsk {
        LimitAsk {
            key: OPTION,
            key_index: 1,
            side,
            exit,
            last_paise,
            band_bps: 1_000,
            tick_paise: 5,
            qty: 500,
            at_sec: T,
        }
    }

    fn sec(sec: i64, high: i64, low: i64) -> SecondBar {
        SecondBar {
            sec,
            high_paise: high,
            low_paise: low,
            volume: 1,
        }
    }

    #[test]
    fn test_all_switches_off_is_the_plain_limit_and_keeps_nothing() {
        let mut p = PaperPriceLimits::new(default_gate(), 25_000, DAY);
        p.on_second(1, &sec(T - 40, 1, 1));
        assert_eq!((p.ranges.capacity(), p.recent.capacity()), (0, 0));
        for (side, exit) in [(Side::Buy, false), (Side::Sell, true)] {
            let a = ask(side, exit, 10_003);
            let got = p.price(&a).expect("priced");
            assert_eq!(Some(got.limit), plain_limit(&a, 5, None));
            assert_eq!((got.tick_paise, got.note), (5, None));
        }
        let mut bad = ask(Side::Buy, false, 10_000);
        bad.last_paise = 0;
        assert_eq!(p.price(&bad), Err(REASON_LIMIT_REFUSED));
    }

    #[test]
    fn test_price_keeps_an_entry_inside_the_band_on_its_own_step() {
        let p = with(&band_only(), day_with(DAY, Some((9_501, 10_521, 10))));
        let buy = p.price(&ask(Side::Buy, false, 10_000)).expect("priced");
        assert_eq!(buy.limit.price_paise, 10_520, "10% would be 11,000");
        assert_eq!(buy.limit.bound, LimitBound::Circuit);
        assert_eq!(buy.tick_paise, 10);
        assert_eq!(buy.note.as_deref(), Some("band_paise=9501..10521"));
        let sell = p.price(&ask(Side::Sell, false, 10_000)).expect("priced");
        assert_eq!(sell.limit.price_paise, 9_510);
    }

    #[test]
    fn test_price_refuses_an_entry_with_no_moved_or_reached_band_on_second_and_new_day() {
        let mut p = with(&band_only(), day_with(DAY, None));
        assert_eq!(
            p.price(&ask(Side::Buy, false, 100)),
            Err(REASON_BAND_UNKNOWN)
        );
        p.gate.publish_day(day_with(DAY, Some((9_500, 10_500, 5))));
        assert!(
            p.price(&ask(Side::Buy, false, 10_000)).is_ok(),
            "arrived late"
        );
        assert_eq!(
            p.price(&ask(Side::Buy, false, 10_500)),
            Err(REASON_PRICE_AT_BAND)
        );
        assert_eq!(
            p.price(&ask(Side::Sell, false, 9_500)),
            Err(REASON_PRICE_AT_BAND)
        );
        assert_eq!(
            p.price(&ask(Side::Buy, false, 10_505)),
            Err(REASON_BAND_MOVED)
        );
        p.on_second(1, &sec(T - 100, 10_600, 10_600));
        assert_eq!(
            p.price(&ask(Side::Buy, false, 10_000)),
            Err(REASON_BAND_MOVED),
            "it traded past the band earlier today"
        );
        p.new_day(DAY + 1);
        p.gate
            .publish_day(day_with(DAY + 1, Some((9_500, 10_500, 5))));
        assert!(p.price(&ask(Side::Buy, false, 10_000)).is_ok(), "a new day");
    }

    #[test]
    fn test_price_sends_every_exit_and_names_what_it_saw() {
        let exit = |p: &PaperPriceLimits, side, last| {
            let got = p.price(&ask(side, true, last)).expect("an exit is priced");
            (got.limit.price_paise, got.note.unwrap_or_default())
        };
        let mut p = with(&band_only(), day_with(DAY, None));
        assert_eq!(
            exit(&p, Side::Sell, 10_000),
            (9_000, REASON_BAND_UNKNOWN.to_owned())
        );
        p.gate.publish_day(day_with(DAY, Some((9_500, 10_500, 5))));
        assert_eq!(
            exit(&p, Side::Sell, 10_000),
            (9_500, "band_paise=9500..10500".to_owned())
        );
        let (limit, note) = exit(&p, Side::Buy, 10_500);
        assert_eq!(limit, 10_500, "never above the highest legal price");
        assert!(note.starts_with(REASON_PRICE_AT_BAND), "{note}");
        let (limit, note) = exit(&p, Side::Buy, 11_000);
        assert_eq!(limit, 12_100, "past the band: priced as without it");
        assert!(note.starts_with(REASON_BAND_MOVED), "{note}");
        p.on_second(1, &sec(T - 9, 9_000, 9_000));
        assert!(
            exit(&p, Side::Sell, 10_000)
                .1
                .starts_with(REASON_BAND_MOVED)
        );
    }

    #[test]
    fn test_price_recent_trades_refuses_entries_and_pulls_exits_back() {
        let mut p = with(&trades_only(), DayLimits::default());
        let unknown = p.price(&ask(Side::Buy, false, 10_000)).expect("priced");
        assert_eq!(unknown.note.as_deref(), Some("recent_trades=unknown"));
        // Rs 80 half a minute ago: a buy above Rs 112 is rejected.
        p.on_second(1, &sec(T - 31, 8_000, 8_000));
        assert_eq!(
            p.price(&ask(Side::Buy, false, 10_000)).map(|l| l.note),
            Ok(None)
        );
        assert_eq!(p.price(&ask(Side::Buy, false, 11_000)), Err(REASON_TOO_FAR));
        let pulled = p.price(&ask(Side::Buy, true, 11_000)).expect("sent");
        assert_eq!(pulled.limit.price_paise, 11_200);
        assert_eq!(pulled.note.as_deref(), Some("recent_trades=pulled_back"));
        let anyway = p.price(&ask(Side::Buy, true, 12_000)).expect("sent");
        assert_eq!(anyway.limit.price_paise, 13_200);
        assert_eq!(
            anyway.note.as_deref(),
            Some("recent_trades=would_be_rejected")
        );
        // A fall: a sell below Rs 48 is rejected while the average is Rs 80.
        let sell = p.price(&ask(Side::Sell, true, 5_000)).expect("sent");
        assert_eq!(sell.limit.price_paise, 4_800);
    }

    #[test]
    fn test_price_recent_trades_without_numbers_and_off_nse() {
        let mut empty = trades_only();
        empty.recent_trades_rules.clear();
        let p = with(&empty, DayLimits::default());
        assert_eq!(
            p.price(&ask(Side::Buy, false, 10_000)),
            Err(REASON_TRADES_RULE_MISSING)
        );
        assert!(p.price(&ask(Side::Buy, true, 10_000)).is_ok());
        let p = with(&trades_only(), DayLimits::default());
        let mut bse = ask(Side::Buy, false, 10_000);
        bse.key.exchange_segment = ExchangeSegment::BseFno.binary_code();
        assert_eq!(
            p.price(&bse).expect("priced").note.as_deref(),
            Some("recent_trades=not_nse_fno")
        );
    }

    #[test]
    fn test_price_stock_check_asks_entries_only() {
        let p = with(&all_on(), day_with(DAY, Some((5, 90_000, 5))));
        // No test publishes OPTION's owner, so its stock is not known.
        assert_eq!(
            p.price(&ask(Side::Buy, false, 10_000)),
            Err(super::super::REASON_STOCK_UNKNOWN)
        );
        assert!(p.price(&ask(Side::Sell, true, 10_000)).is_ok());
    }

    fn any_side() -> impl Strategy<Value = Side> {
        prop_oneof![Just(Side::Buy), Just(Side::Sell)]
    }

    proptest! {
        /// Whatever the band, the prints, the step and the time: an exit that
        /// has a price without the checks has one with them, it can fill at the
        /// last price, and it is never further out than without them.
        #[test]
        fn proptest_an_exit_is_always_priced(
            side in any_side(),
            last in 1i64..200_000,
            lo in 1i64..200_000,
            wide in 1i64..200_000,
            tick in 1i64..60,
            prints in prop::collection::vec((0i64..2_000, 1i64..200_000), 0..12),
            has_band in any::<bool>(),
        ) {
            let band = has_band.then_some((lo, lo + wide.max(tick), tick));
            let mut p = with(&all_on(), day_with(DAY, band));
            let mut secs: Vec<_> = prints;
            secs.sort_unstable();
            secs.dedup_by_key(|s| s.0);
            for (back, price) in secs.iter().rev() {
                p.on_second(1, &sec(T - 1 - back, *price, *price));
            }
            let a = ask(side, true, last);
            let plain = plain_limit(&a, a.tick_paise, None);
            let got = p.price(&a);
            if plain.is_some() {
                prop_assert!(got.is_ok());
            }
            if let Ok(got) = got {
                let at = got.limit.price_paise;
                prop_assert_eq!(at % got.tick_paise, 0);
                match side {
                    Side::Buy => {
                        prop_assert!(at >= last);
                        prop_assert!(at <= last * 11 / 10);
                    }
                    Side::Sell => {
                        prop_assert!(at <= last && at > 0);
                        prop_assert!(at * 10 >= last * 9);
                    }
                }
            }
        }

        /// An accepted entry is always a legal price.
        #[test]
        fn proptest_an_accepted_entry_is_inside_the_band(
            side in any_side(),
            last in 1i64..200_000,
            lo in 1i64..200_000,
            wide in 1i64..200_000,
            tick in 1i64..60,
        ) {
            let hi = lo + wide.max(tick);
            let p = with(&band_only(), day_with(DAY, Some((lo, hi, tick))));
            if let Ok(got) = p.price(&ask(side, false, last)) {
                prop_assert!((lo..=hi).contains(&got.limit.price_paise));
                prop_assert_eq!(got.limit.price_paise % tick, 0);
                prop_assert!((lo..=hi).contains(&last));
            }
        }
    }
}
