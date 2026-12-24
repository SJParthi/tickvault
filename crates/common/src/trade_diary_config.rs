//! `[trade_diary]`: the strategies' trade diary (2026-12-24).
//!
//! It only writes down what the paper chain already did. It never places,
//! changes, delays or refuses an order, whatever it is set to.

use serde::Deserialize;

/// Most candle rows a day `bar_rows_per_day_max` may allow.
pub const TRADE_DIARY_BAR_ROWS_CEILING: u32 = 5_000_000;

/// The `[trade_diary]` section. An absent section is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct TradeDiaryConfig {
    /// One row per opened and finished paper trade, one per strategy a day,
    /// and one on a day no strategy ran (`strategy_trades`).
    #[serde(default)]
    pub enabled: bool,
    /// What a strategy saw on each finished candle (`strategy_bar_values`).
    /// Needs `enabled`.
    #[serde(default)]
    pub save_bar_values: bool,
    /// Candle rows saved in one day at most; the rest of the day's candles are
    /// skipped and one line says so. Range 1..=5,000,000.
    #[serde(default = "default_bar_rows_per_day_max")]
    pub bar_rows_per_day_max: u32,
}

const fn default_bar_rows_per_day_max() -> u32 {
    500_000
}

impl Default for TradeDiaryConfig {
    /// The same as an empty `[trade_diary]` section.
    fn default() -> Self {
        Self {
            enabled: false,
            save_bar_values: false,
            bar_rows_per_day_max: default_bar_rows_per_day_max(),
        }
    }
}

impl TradeDiaryConfig {
    /// Checks the ranges above.
    ///
    /// # Errors
    /// A daily row limit outside its range.
    pub fn validate(&self) -> anyhow::Result<()> {
        if !(1..=TRADE_DIARY_BAR_ROWS_CEILING).contains(&self.bar_rows_per_day_max) {
            anyhow::bail!(
                "trade_diary.bar_rows_per_day_max ({}) must be in [1, {TRADE_DIARY_BAR_ROWS_CEILING}]",
                self.bar_rows_per_day_max
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_and_default_off() {
        let d = TradeDiaryConfig::default();
        assert!(!d.enabled && !d.save_bar_values);
        assert!(d.validate().is_ok());
        for bad in [0, TRADE_DIARY_BAR_ROWS_CEILING + 1] {
            let c = TradeDiaryConfig {
                bar_rows_per_day_max: bad,
                ..d
            };
            assert!(c.validate().is_err(), "{bad}");
        }
    }
}
