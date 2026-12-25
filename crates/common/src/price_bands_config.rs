//! `[price_bands]` — the exchange's price rules on paper orders.
//!
//! Three separate checks, each OFF by default because each changes what a
//! paper order does. None ever stops an exit. A check that is on but has no
//! numbers (or no file) refuses NEW entries by name; nothing is guessed. A bad
//! value never stops the boot: it reads as "not filled".

use chrono::NaiveDate;
use serde::Deserialize;

/// See the module docs.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct PriceBandsConfig {
    /// Each morning, read NSE's contract file if it is in `data/price-bands/`
    /// and log which contracts have a band. Read-only.
    #[serde(default)]
    pub report: bool,
    /// Keep every paper limit inside the contract's daily band, on its own
    /// price step.
    #[serde(default)]
    pub check_daily_band: bool,
    /// Judge every paper limit against the last 30 seconds of trades, with
    /// [`Self::recent_trades_rules`].
    #[serde(default)]
    pub check_recent_trades: bool,
    /// No new option position while its stock is near a band step or on the
    /// surveillance list.
    #[serde(default)]
    pub check_stock_move: bool,
    /// Dated numbers for `check_recent_trades`, oldest first.
    #[serde(default)]
    pub recent_trades_rules: Vec<RecentTradesRuleConfig>,
    /// The stock steps in order, basis points (100 = 1%): the first from the
    /// previous close, each next one added to it; the last one repeats. Empty =
    /// not filled.
    #[serde(default)]
    pub stock_band_steps_bps: Vec<u32>,
    /// How close to a step counts as near it. 0 = not filled.
    #[serde(default)]
    pub stock_near_step_bps: u32,
}

/// One dated row of the recent-trades rule.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RecentTradesRuleConfig {
    /// First day it applies, `YYYY-MM-DD`.
    pub from: String,
    /// Up to this average price (rupees) a fixed distance applies.
    pub low_price_rupees: u32,
    /// That fixed distance, rupees.
    pub low_price_distance_rupees: u32,
    /// The distance above it, percent of the average.
    pub distance_percent: u32,
}

impl PriceBandsConfig {
    /// Whether the morning job must run: the report, or any check that needs
    /// what it loads. O(1).
    #[must_use]
    pub const fn job_needed(&self) -> bool {
        self.report || self.check_daily_band || self.check_stock_move
    }

    /// The recent-trades row in force on `day`: the latest one that has
    /// started. `None` when there is none, when ANY row's date cannot be
    /// read (a misspelt newer row must not leave an old one in force), or when
    /// two rows carry the same `from` date (ambiguous rule order).
    /// O(rows), once a day.
    #[must_use]
    pub fn recent_trades_rule_on(&self, day: NaiveDate) -> Option<&RecentTradesRuleConfig> {
        let mut best: Option<(NaiveDate, &RecentTradesRuleConfig)> = None;
        let mut seen = std::collections::HashSet::with_capacity(self.recent_trades_rules.len());
        for row in &self.recent_trades_rules {
            let from = NaiveDate::parse_from_str(row.from.trim(), "%Y-%m-%d").ok()?;
            if !seen.insert(from) {
                return None;
            }
            if from <= day && best.is_none_or(|(b, _)| from > b) {
                best = Some((from, row));
            }
        }
        best.map(|(_, row)| row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use figment::Figment;
    use figment::providers::{Format, Toml};

    #[derive(Deserialize)]
    struct Wrapper {
        #[serde(default)]
        price_bands: PriceBandsConfig,
    }

    fn load(toml: &str) -> PriceBandsConfig {
        Figment::new()
            .merge(Toml::string(toml))
            .extract::<Wrapper>()
            .expect("toml")
            .price_bands
    }

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").expect("day")
    }

    #[test]
    fn test_price_bands_config_absent_and_empty_are_all_off() {
        for c in [load(""), load("[price_bands]\n")] {
            assert_eq!(c, PriceBandsConfig::default());
            assert!(!c.check_daily_band && !c.check_recent_trades && !c.check_stock_move);
            assert!(!c.job_needed());
        }
    }

    #[test]
    fn test_job_needed_when_something_must_be_loaded() {
        assert!(load("[price_bands]\nreport = true").job_needed());
        assert!(load("[price_bands]\ncheck_daily_band = true").job_needed());
        assert!(load("[price_bands]\ncheck_stock_move = true").job_needed());
        assert!(!load("[price_bands]\ncheck_recent_trades = true").job_needed());
        assert_eq!(
            load("[price_bands]\nstock_band_steps_bps = [1000, 500]").stock_band_steps_bps,
            [1_000, 500]
        );
    }

    #[test]
    fn test_recent_trades_rule_on_picks_the_row_in_force() {
        let row = |from: &str, pct: u32| RecentTradesRuleConfig {
            from: from.to_owned(),
            low_price_rupees: 50,
            low_price_distance_rupees: 20,
            distance_percent: pct,
        };
        let c = PriceBandsConfig {
            recent_trades_rules: vec![row("2023-03-31", 40), row("2027-01-01", 30)],
            ..PriceBandsConfig::default()
        };
        let pct = |d| c.recent_trades_rule_on(day(d)).map(|r| r.distance_percent);
        assert_eq!(pct("2023-03-30"), None);
        assert_eq!(pct("2026-12-31"), Some(40));
        assert_eq!(pct("2027-01-01"), Some(30));
        let bad = PriceBandsConfig {
            recent_trades_rules: vec![row("2023-03-31", 40), row("2027-13-01", 30)],
            ..PriceBandsConfig::default()
        };
        assert_eq!(bad.recent_trades_rule_on(day("2026-12-31")), None);
        // Duplicate `from` dates (active or future) are rejected fail-closed.
        let dup_active = PriceBandsConfig {
            recent_trades_rules: vec![row("2023-03-31", 40), row("2023-03-31", 25)],
            ..PriceBandsConfig::default()
        };
        assert_eq!(dup_active.recent_trades_rule_on(day("2026-12-31")), None);
        let dup_future = PriceBandsConfig {
            recent_trades_rules: vec![
                row("2023-03-31", 40),
                row("2027-01-01", 30),
                row(" 2027-01-01 ", 20),
            ],
            ..PriceBandsConfig::default()
        };
        assert_eq!(dup_future.recent_trades_rule_on(day("2026-12-31")), None);
        assert_eq!(
            PriceBandsConfig::default().recent_trades_rule_on(day("2026-12-31")),
            None
        );
    }

    /// The tracked config reports only, and holds brutex's published numbers.
    #[test]
    fn test_base_toml_price_bands_checks_ship_off() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        let c = Figment::new()
            .merge(Toml::file(path))
            .extract::<Wrapper>()
            .expect("base.toml")
            .price_bands;
        assert!(c.report);
        assert!(!c.check_daily_band && !c.check_recent_trades && !c.check_stock_move);
        let r = c
            .recent_trades_rule_on(day("2026-12-24"))
            .expect("a dated row");
        assert_eq!(
            (
                r.low_price_rupees,
                r.low_price_distance_rupees,
                r.distance_percent
            ),
            (50, 20, 40)
        );
        assert!(
            c.stock_band_steps_bps.is_empty() && c.stock_near_step_bps == 0,
            "not filled until read from NSE's circular"
        );
    }
}
