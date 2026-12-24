//! `[option_chain]`: the live option chain and the morning check.
//!
//! Both only read and show. Neither places, sizes, changes or stops an order,
//! so both ship ON in `config/base.toml`.

use anyhow::{Result, bail};
use serde::Deserialize;

/// `[option_chain]`. An absent section reads: everything off.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OptionChainConfig {
    /// Keep the newest price, bid, ask, open interest and volume of every
    /// option on a socket, and publish the whole chain once a minute.
    #[serde(default)]
    pub enabled: bool,
    /// A price older than this many seconds is marked old. Range 1..=600.
    #[serde(default = "default_old_after_secs")]
    pub old_after_secs: u32,
    /// Collect the morning check's lines each day.
    #[serde(default)]
    pub morning_lines: bool,
}

const fn default_old_after_secs() -> u32 {
    5
}

impl Default for OptionChainConfig {
    /// Matches the serde field defaults.
    fn default() -> Self {
        Self {
            enabled: false,
            old_after_secs: default_old_after_secs(),
            morning_lines: false,
        }
    }
}

impl OptionChainConfig {
    /// Bounds check at boot, on or off. O(1).
    ///
    /// # Errors
    /// The field out of range, named.
    pub fn validate(&self) -> Result<()> {
        if !(1..=600).contains(&self.old_after_secs) {
            bail!(
                "option_chain.old_after_secs ({}) must be in [1, 600]",
                self.old_after_secs
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_an_empty_section_is_the_default_and_off() {
        let read: OptionChainConfig = toml::from_str("").expect("empty section");
        assert_eq!(read, OptionChainConfig::default());
        assert!(!read.enabled && !read.morning_lines);
        assert_eq!(read.old_after_secs, 5);
    }

    #[test]
    fn test_validate_bounds() {
        for (secs, ok) in [(0, false), (1, true), (600, true), (601, false)] {
            let cfg = OptionChainConfig {
                old_after_secs: secs,
                ..OptionChainConfig::default()
            };
            assert_eq!(cfg.validate().is_ok(), ok, "{secs}");
        }
    }
}
