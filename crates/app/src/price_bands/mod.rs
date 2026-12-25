//! The exchange's price rules on every PAPER order (`[price_bands]`).
//!
//! | Check | Switch | A new position | An exit |
//! |---|---|---|---|
//! | the contract's daily low and high | `check_daily_band` | limit kept inside it; refused when it is not known, has moved, or the price sits at it | limit kept inside it when that still fills; otherwise sent as without the check |
//! | distance from the last 30 s of trades | `check_recent_trades` | refused when too far | pulled back when that still fills; otherwise sent, and the row says the exchange would reject it |
//! | the stock near a band step, or under surveillance | `check_stock_move` | refused | not asked |
//!
//! All OFF by default. An exit is never refused by any of them: whatever
//! would be priced without a check is priced with it
//! (`paper::tests::proptest_an_exit_is_always_priced`).
//!
//! # Files
//!
//! - [`nse_file`]: NSE's contract file of the previous session, put in
//!   `data/price-bands/` by hand. NOTHING DOWNLOADS IT: the no-REST rule
//!   needs a dated owner line first.
//! - [`stock_watch`]: the surveillance marks of the Dhan master the morning
//!   download already reads.
//! - [`job`]: loads both once a day and logs what is missing.
//! - [`paper`]: what the paper chain calls once per order and once per closed
//!   second.
//!
//! # Limits
//!
//! - NSE options only. A cash share, a BSE option or a future has no row in
//!   the table, so with `check_daily_band` on a new position in one is refused.
//! - A process started during the day has not seen the day's earlier prints, so
//!   it cannot know that a band was widened before it started.
//! - The stock check does not know whether the exchange has already moved the
//!   band, or that a band widened upwards may have pulled its lower side up:
//!   it counts the same steps both ways from the previous close. That close is
//!   the vendor's `day_close`; whether it is adjusted on a split or dividend
//!   day is not known here.
//! - Only the paper chain's orders are checked. The older close path
//!   (`exit_execution`) sends MARKET orders and is not touched.
//!
//! # Cost
//!
//! Per tick: one load while the stock check is off; with it on, one hash probe
//! on a stock's own ticks, and one insert per stock per day. Everything else
//! is per order or per closed second, O(1), except the daily load, O(rows).

pub mod job;
pub mod nse_file;
pub mod paper;
pub mod stock_watch;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use arc_swap::ArcSwapOption;
use tickvault_common::price_bands_config::PriceBandsConfig;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::ltt_correction::ist_day_date;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::price_limits::{
    ContractBand, RecentTradesRule, StockStepRule, near_stock_step,
};

use crate::contract_underlying_map::ContractOwner;
use crate::option_rank::OptionFamily;
use crate::spot_price_store::{SpotPriceStore, rupees_to_paise};

/// The only unique instrument key: id and segment.
pub type Key = (u64, ExchangeSegment);

/// Each NSE cash equity of the day's master, and whether it is marked.
pub type StockMarks = HashMap<Key, bool, ahash::RandomState>;

/// Where NSE's file is put and the surveillance list is kept.
pub const DATA_DIR: &str = "data/price-bands";

/// The table of one trading day.
#[derive(Debug, Default)]
pub struct DayLimits {
    /// IST day number the table is for.
    pub day: i64,
    /// `None` when the day's file was not there or was refused.
    pub bands: Option<HashMap<Key, ContractBand, ahash::RandomState>>,
    /// Every stock of the day's list, `true` = under surveillance; `None` when
    /// the list was not there.
    pub watched: Option<StockMarks>,
}

/// Why a new position is refused.
pub const REASON_BAND_UNKNOWN: &str = "price_band_unknown";
pub const REASON_BAND_MOVED: &str = "price_band_moved";
pub const REASON_PRICE_AT_BAND: &str = "price_at_band";
pub const REASON_TOO_FAR: &str = "limit_too_far_from_trades";
pub const REASON_TRADES_RULE_MISSING: &str = "recent_trades_rule_missing";
pub const REASON_STOCK_UNKNOWN: &str = "stock_of_option_unknown";
pub const REASON_WATCH_LIST_MISSING: &str = "stock_watch_list_missing";
pub const REASON_STOCK_WATCHED: &str = "stock_under_surveillance";
pub const REASON_STOCK_NOT_LISTED: &str = "stock_not_in_watch_list";
pub const REASON_STEP_RULE_MISSING: &str = "stock_step_rule_missing";
pub const REASON_STOCK_PRICE_UNKNOWN: &str = "stock_move_unknown";
pub const REASON_STOCK_NEAR_STEP: &str = "stock_near_price_band";

#[derive(Debug, Clone, Copy)]
struct StockClose {
    day: i64,
    paise: i64,
}

/// Initial hash map capacity for daily equity previous closes (covers NSE EQ universe).
const INITIAL_CLOSES_CAPACITY: usize = 4_096;
/// Hard ceiling on entries held in `PriceBandGate::closes` to bound heap memory.
const MAX_CLOSES: usize = tickvault_common::constants::MAX_DAILY_UNIVERSE_SIZE;

/// The switches and what the checks read. One per process
/// ([`default_gate`]); everything is lock-free to read.
#[derive(Debug)]
pub struct PriceBandGate {
    /// Set once at boot; unset reads as all off.
    config: OnceLock<PriceBandsConfig>,
    day: ArcSwapOption<DayLimits>,
    spot: ArcSwapOption<SpotPriceStore>,
    closes: papaya::HashMap<Key, StockClose, ahash::RandomState>,
}

impl Default for PriceBandGate {
    fn default() -> Self {
        Self {
            config: OnceLock::new(),
            day: ArcSwapOption::empty(),
            spot: ArcSwapOption::empty(),
            closes: papaya::HashMap::with_capacity_and_hasher(
                INITIAL_CLOSES_CAPACITY,
                ahash::RandomState::default(),
            ),
        }
    }
}

impl PriceBandGate {
    /// Sets the switches; the first call wins. Before the paper chain starts.
    pub fn configure(&self, config: &PriceBandsConfig) {
        let _first = self.config.set(config.clone());
    }

    fn on(&self, which: impl Fn(&PriceBandsConfig) -> bool) -> bool {
        self.config.get().is_some_and(which)
    }

    #[must_use]
    pub fn checks_daily_band(&self) -> bool {
        self.on(|c| c.check_daily_band)
    }

    #[must_use]
    pub fn checks_recent_trades(&self) -> bool {
        self.on(|c| c.check_recent_trades)
    }

    #[must_use]
    pub fn checks_stock_move(&self) -> bool {
        self.on(|c| c.check_stock_move)
    }

    /// The recent-trades numbers in force on an IST day. O(dated rows); the
    /// chain asks once a day.
    #[must_use]
    pub fn recent_trades_rule(&self, day: i64) -> Option<RecentTradesRule> {
        let row = self
            .config
            .get()?
            .recent_trades_rule_on(ist_day_date(day)?)?;
        RecentTradesRule::checked(
            i64::from(row.low_price_rupees) * 100,
            i64::from(row.low_price_distance_rupees) * 100,
            row.distance_percent.checked_mul(100)?,
        )
    }

    /// Makes a day's table the one in force, clearing stale prior-day entries
    /// from `closes` on IST day rollover.
    pub fn publish_day(&self, limits: DayLimits) {
        let new_day = limits.day;
        let prev_day = self.day.swap(Some(Arc::new(limits))).map(|prev| prev.day);
        if prev_day.is_some_and(|prev| prev != new_day) {
            self.closes.pin().retain(|_, close| close.day >= new_day);
        }
    }

    /// The band of one contract on `day`. One load, one probe.
    #[must_use]
    pub fn band_of(&self, day: i64, key: InstrumentKey) -> Option<ContractBand> {
        let held = self.day.load();
        let limits = held.as_deref().filter(|l| l.day == day)?;
        let segment = ExchangeSegment::from_byte(key.exchange_segment)?;
        limits
            .bands
            .as_ref()?
            .get(&(key.security_id, segment))
            .copied()
    }

    /// The price store the drain writes.
    pub fn set_spot_prices(&self, store: &Arc<SpotPriceStore>) {
        self.spot.store(Some(Arc::clone(store)));
    }

    /// A stock's previous close, from its own tick. Called per tick on stocks
    /// and indices: one load while the check is off; one probe when it is on;
    /// an insert only for a stock's first tick of the day, bounded by
    /// [`MAX_CLOSES`].
    #[inline]
    pub fn note_stock_close(
        &self,
        security_id: u64,
        segment: ExchangeSegment,
        close_rupees: f64,
        day: i64,
    ) {
        if segment != ExchangeSegment::NseEquity || !self.checks_stock_move() {
            return;
        }
        let key = (security_id, segment);
        let closes = self.closes.pin();
        match closes.get(&key) {
            Some(c) if c.day == day => return,
            Some(_) => {}
            None if closes.len() >= MAX_CLOSES => return,
            None => {}
        }
        if let Some(paise) = rupees_to_paise(close_rupees) {
            closes.insert(key, StockClose { day, paise });
        }
    }

    /// Why a new position in `key` must wait for its stock, or `None`. An
    /// index option has no stock to ask about. O(1): a few probes, per order.
    #[must_use]
    pub fn stock_refusal(
        &self,
        day: i64,
        key: InstrumentKey,
        owner: Option<ContractOwner>,
    ) -> Option<&'static str> {
        let segment = ExchangeSegment::from_byte(key.exchange_segment);
        let stock: Key = match (segment, owner) {
            (Some(ExchangeSegment::NseEquity), _) => (key.security_id, ExchangeSegment::NseEquity),
            (_, Some(o)) if o.family == OptionFamily::Index => return None,
            (_, Some(o)) => (o.underlying_id, ExchangeSegment::NseEquity),
            (_, None) => return Some(REASON_STOCK_UNKNOWN),
        };
        let held = self.day.load();
        let Some(watched) = held
            .as_deref()
            .filter(|l| l.day == day)
            .and_then(|l| l.watched.as_ref())
        else {
            return Some(REASON_WATCH_LIST_MISSING);
        };
        match watched.get(&stock) {
            Some(false) => {}
            Some(true) => return Some(REASON_STOCK_WATCHED),
            // For example moved to another series overnight: not known.
            None => return Some(REASON_STOCK_NOT_LISTED),
        }
        let rule = self
            .config
            .get()
            .and_then(|c| StockStepRule::checked(&c.stock_band_steps_bps, c.stock_near_step_bps));
        let Some(rule) = rule else {
            return Some(REASON_STEP_RULE_MISSING);
        };
        let last = self
            .spot
            .load()
            .as_deref()
            .filter(|s| s.trading_day() == day)
            .and_then(|s| s.latest_paise(stock.0, stock.1));
        let close = self
            .closes
            .pin()
            .get(&stock)
            .filter(|c| c.day == day)
            .map(|c| c.paise);
        match last
            .zip(close)
            .and_then(|(last, close)| near_stock_step(&rule, last, close))
        {
            None => Some(REASON_STOCK_PRICE_UNKNOWN),
            Some(true) => Some(REASON_STOCK_NEAR_STEP),
            Some(false) => None,
        }
    }
}

#[cfg(not(test))]
static GATE: std::sync::LazyLock<PriceBandGate> = std::sync::LazyLock::new(PriceBandGate::default);

/// The gate production code reads.
#[cfg(not(test))]
#[must_use]
pub(crate) fn default_gate() -> &'static PriceBandGate {
    &GATE
}

/// Test build: every caller gets its own, so one test's switches never reach
/// another test's orders.
#[cfg(test)]
#[must_use]
pub(crate) fn default_gate() -> &'static PriceBandGate {
    Box::leak(Box::new(PriceBandGate::default()))
}

/// The drain's price store, handed over once per lane start.
pub fn share_spot_prices(store: &Arc<SpotPriceStore>) {
    default_gate().set_spot_prices(store);
}

/// The drain's price store, for a reader that only shows prices (the option
/// chain). `None` until the live lane starts. One load.
#[must_use]
pub(crate) fn shared_spot_prices() -> Option<Arc<SpotPriceStore>> {
    default_gate().spot.load_full()
}

/// See [`PriceBandGate::note_stock_close`]. The test build has no shared gate,
/// so there it does nothing.
#[inline]
pub fn share_stock_close(
    security_id: u64,
    segment: ExchangeSegment,
    close_rupees: f64,
    trading_day: i64,
) {
    #[cfg(not(test))]
    GATE.note_stock_close(security_id, segment, close_rupees, trading_day);
    #[cfg(test)]
    let _ = (security_id, segment, close_rupees, trading_day);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::price_bands_config::RecentTradesRuleConfig;

    /// 2026-12-24.
    pub(super) const DAY: i64 = 20_811;
    const STOCK: u64 = 2_885;
    pub(super) const OPTION: InstrumentKey = InstrumentKey {
        security_id: 50_001,
        exchange_segment: 2,
    };

    pub(super) fn all_on() -> PriceBandsConfig {
        PriceBandsConfig {
            check_daily_band: true,
            check_recent_trades: true,
            check_stock_move: true,
            recent_trades_rules: vec![RecentTradesRuleConfig {
                from: "2023-03-31".to_owned(),
                low_price_rupees: 50,
                low_price_distance_rupees: 20,
                distance_percent: 40,
            }],
            // Example numbers, not a claim about the exchange.
            stock_band_steps_bps: vec![1_000, 500],
            stock_near_step_bps: 100,
            ..PriceBandsConfig::default()
        }
    }

    pub(super) fn gate(config: &PriceBandsConfig) -> &'static PriceBandGate {
        let g = default_gate();
        g.configure(config);
        g
    }

    /// `OPTION`'s band for [`DAY`], and a list that clears [`STOCK`].
    pub(super) fn day_with(day: i64, band: Option<(i64, i64, i64)>) -> DayLimits {
        let mut bands = HashMap::default();
        if let Some((lo, hi, tick)) = band {
            bands.insert(
                (OPTION.security_id, ExchangeSegment::NseFno),
                ContractBand::checked(lo, hi, tick).expect("band"),
            );
        }
        DayLimits {
            day,
            bands: Some(bands),
            watched: Some(marks(false)),
        }
    }

    fn marks(watched: bool) -> StockMarks {
        std::iter::once(((STOCK, ExchangeSegment::NseEquity), watched)).collect()
    }

    fn owner(family: OptionFamily) -> Option<ContractOwner> {
        Some(ContractOwner {
            underlying_id: STOCK,
            family,
            lot_size: 500,
        })
    }

    fn spot(day: i64, price: f32) -> Arc<SpotPriceStore> {
        let s = SpotPriceStore::for_trading_day(day);
        let secs = u32::try_from(day * 86_400 + 36_000).expect("fits");
        s.record(STOCK, ExchangeSegment::NseEquity, price, secs, 0);
        Arc::new(s)
    }

    #[test]
    fn test_default_gate_is_private_per_call_under_test() {
        let (a, b) = (gate(&all_on()), default_gate());
        assert!(a.checks_daily_band() && !b.checks_daily_band());
    }

    #[test]
    fn test_day_number_is_the_date_the_tests_say() {
        assert_eq!(
            ist_day_date(DAY).map(|d| d.to_string()).as_deref(),
            Some("2026-12-24")
        );
    }

    #[test]
    fn test_configure_sets_checks_daily_band_checks_recent_trades_checks_stock_move_once() {
        let g = default_gate();
        assert!(!g.checks_daily_band() && !g.checks_recent_trades() && !g.checks_stock_move());
        assert_eq!(g.recent_trades_rule(DAY), None);
        g.configure(&all_on());
        g.configure(&PriceBandsConfig::default());
        assert!(g.checks_daily_band() && g.checks_recent_trades() && g.checks_stock_move());
    }

    #[test]
    fn test_recent_trades_rule_from_config_or_none() {
        let want = RecentTradesRule::checked(5_000, 2_000, 4_000);
        assert_eq!(gate(&all_on()).recent_trades_rule(DAY), want);
        assert_eq!(
            gate(&all_on()).recent_trades_rule(0),
            None,
            "before it began"
        );
        let mut zero = all_on();
        zero.recent_trades_rules[0].distance_percent = 0;
        assert_eq!(gate(&zero).recent_trades_rule(DAY), None);
        zero.recent_trades_rules[0].distance_percent = u32::MAX;
        assert_eq!(gate(&zero).recent_trades_rule(DAY), None);
    }

    #[test]
    fn test_band_of_and_publish_day_only_answer_for_their_day() {
        let g = gate(&all_on());
        assert_eq!(g.band_of(DAY, OPTION), None);
        g.publish_day(day_with(DAY, Some((500, 9_000, 5))));
        assert!(g.band_of(DAY, OPTION).is_some());
        assert_eq!(g.band_of(DAY + 1, OPTION), None, "yesterday's table");
        for (id, segment) in [(50_001, 1), (50_002, 2), (50_001, 200)] {
            let key = InstrumentKey {
                security_id: id,
                exchange_segment: segment,
            };
            assert_eq!(g.band_of(DAY, key), None);
        }
        g.publish_day(DayLimits {
            day: DAY,
            ..DayLimits::default()
        });
        assert_eq!(g.band_of(DAY, OPTION), None, "no file");
    }

    #[test]
    fn test_stock_refusal_names_each_reason_after_set_spot_prices() {
        let g = gate(&all_on());
        let stock = |g: &PriceBandGate| g.stock_refusal(DAY, OPTION, owner(OptionFamily::Stock));
        assert_eq!(
            g.stock_refusal(DAY, OPTION, None),
            Some(REASON_STOCK_UNKNOWN)
        );
        assert_eq!(
            g.stock_refusal(DAY, OPTION, owner(OptionFamily::Index)),
            None
        );
        assert_eq!(stock(g), Some(REASON_WATCH_LIST_MISSING));
        g.publish_day(day_with(DAY, None));
        assert_eq!(stock(g), Some(REASON_STOCK_PRICE_UNKNOWN));
        g.note_stock_close(STOCK, ExchangeSegment::NseEquity, 1_000.0, DAY);
        assert_eq!(stock(g), Some(REASON_STOCK_PRICE_UNKNOWN), "no price yet");
        g.set_spot_prices(&spot(DAY, 1_050.0));
        assert_eq!(stock(g), None);
        for near in [1_095.0, 1_100.0, 905.0, 1_145.0] {
            g.set_spot_prices(&spot(DAY, near));
            assert_eq!(stock(g), Some(REASON_STOCK_NEAR_STEP), "{near}");
        }
        g.set_spot_prices(&spot(DAY - 1, 1_050.0));
        assert_eq!(stock(g), Some(REASON_STOCK_PRICE_UNKNOWN), "yesterday's");
        g.set_spot_prices(&spot(DAY, 1_050.0));
        let mut marked = day_with(DAY, None);
        marked.watched = Some(marks(true));
        g.publish_day(marked);
        assert_eq!(stock(g), Some(REASON_STOCK_WATCHED));
        g.publish_day(DayLimits {
            watched: Some(StockMarks::default()),
            ..day_with(DAY, None)
        });
        assert_eq!(stock(g), Some(REASON_STOCK_NOT_LISTED), "not in the list");
        g.publish_day(DayLimits {
            watched: Some(marks(true)),
            ..day_with(DAY, None)
        });
        // A share itself is its own stock.
        let share = InstrumentKey {
            security_id: STOCK,
            exchange_segment: 1,
        };
        assert_eq!(
            g.stock_refusal(DAY, share, None),
            Some(REASON_STOCK_WATCHED)
        );

        let mut unfilled = all_on();
        unfilled.stock_band_steps_bps.clear();
        let g = gate(&unfilled);
        g.publish_day(day_with(DAY, None));
        assert_eq!(stock(g), Some(REASON_STEP_RULE_MISSING));
    }

    #[test]
    fn test_note_stock_close_keeps_the_first_close_of_each_day() {
        let g = gate(&all_on());
        let held = || {
            g.closes
                .pin()
                .get(&(STOCK, ExchangeSegment::NseEquity))
                .map(|c| (c.day, c.paise))
        };
        g.note_stock_close(STOCK, ExchangeSegment::IdxI, 5.0, DAY);
        g.note_stock_close(STOCK, ExchangeSegment::NseEquity, f64::NAN, DAY);
        assert_eq!(held(), None);
        g.note_stock_close(STOCK, ExchangeSegment::NseEquity, 1_000.5, DAY);
        g.note_stock_close(STOCK, ExchangeSegment::NseEquity, 7.0, DAY);
        assert_eq!(held(), Some((DAY, 100_050)));
        g.note_stock_close(STOCK, ExchangeSegment::NseEquity, 990.0, DAY + 1);
        assert_eq!(held(), Some((DAY + 1, 99_000)));
        let off = default_gate();
        off.note_stock_close(STOCK, ExchangeSegment::NseEquity, 1.0, DAY);
        assert_eq!(off.closes.pin().len(), 0);
    }

    /// The drain's calls are pinned by `tests/price_bands_wiring_guard.rs`.
    #[test]
    fn test_share_spot_prices_and_share_stock_close_never_panic_under_test() {
        // Each test caller has its own gate, so nothing is shared here.
        assert!(shared_spot_prices().is_none());
        share_stock_close(1, ExchangeSegment::NseEquity, 1.0, DAY);
        share_spot_prices(&spot(DAY, 1.0));
    }

    #[test]
    fn test_wave42_price_band_closes_cap_and_day_rollover_clear() {
        let g = gate(&all_on());
        g.publish_day(DayLimits {
            day: DAY,
            bands: None,
            watched: None,
        });
        g.note_stock_close(101, ExchangeSegment::NseEquity, 500.0, DAY);
        g.note_stock_close(102, ExchangeSegment::NseEquity, 600.0, DAY + 1);
        assert_eq!(g.closes.pin().len(), 2);

        // Day rollover evicts stale prior-day closes while retaining new-day closes.
        g.publish_day(DayLimits {
            day: DAY + 1,
            bands: None,
            watched: None,
        });
        assert_eq!(g.closes.pin().len(), 1);
        assert!(
            g.closes
                .pin()
                .get(&(101, ExchangeSegment::NseEquity))
                .is_none()
        );
        assert_eq!(
            g.closes
                .pin()
                .get(&(102, ExchangeSegment::NseEquity))
                .map(|c| c.paise),
            Some(60_000)
        );

        // Enforce MAX_CLOSES cap: filling to MAX_CLOSES rejects additional distinct keys
        // while allowing updates to existing keys on a new day.
        for id in 1_000u64..(1_000u64 + MAX_CLOSES as u64 + 10) {
            g.note_stock_close(id, ExchangeSegment::NseEquity, 100.0, DAY + 1);
        }
        assert_eq!(g.closes.pin().len(), MAX_CLOSES);
        g.note_stock_close(1_000, ExchangeSegment::NseEquity, 123.45, DAY + 2);
        assert_eq!(
            g.closes
                .pin()
                .get(&(1_000, ExchangeSegment::NseEquity))
                .map(|c| (c.day, c.paise)),
            Some((DAY + 2, 12_345))
        );
    }
}
