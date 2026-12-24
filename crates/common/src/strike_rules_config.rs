//! `[strike_rules]`: paper orders that name their contract by a rule ("CE
//! ATM") instead of by its id.

use serde::Deserialize;

/// `[strike_rules]`. An absent section switches everything off. A limit of 0
/// means "not set" and refuses what needs it; nothing here stops the boot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct StrikeRulesConfig {
    /// Turn a rule into the listed contract it names, for the live paper
    /// chain. Changes what a paper order does, so OFF by default. While off,
    /// an entry named by a rule is refused; an exit never needs this.
    #[serde(default)]
    pub enabled: bool,
    /// Oldest price of the index or share, last trade of the contract, or
    /// quote a pick may use, seconds. 0 refuses every rule.
    #[serde(default)]
    pub max_price_age_secs: u32,
    /// Widest bid-ask gap a premium rule may choose from, basis points of the
    /// ask. 0 refuses every premium rule.
    #[serde(default)]
    pub max_spread_bps: u32,
    /// Each morning compare the strike lists with the last ones and with the
    /// fixed gaps (read-only; log lines only).
    #[serde(default)]
    pub daily_check: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use figment::Figment;
    use figment::providers::{Format, Toml};

    #[derive(Deserialize)]
    struct Wrapper {
        #[serde(default)]
        strike_rules: StrikeRulesConfig,
    }

    #[test]
    fn test_an_absent_or_empty_section_is_off_with_no_limits() {
        for text in ["[other]\nx = 1\n", "[strike_rules]\n"] {
            let w: Wrapper = Figment::new()
                .merge(Toml::string(text))
                .extract()
                .expect("defaults");
            assert_eq!(w.strike_rules, StrikeRulesConfig::default(), "{text}");
        }
        let d = StrikeRulesConfig::default();
        assert!(!d.enabled && !d.daily_check);
        assert_eq!((d.max_price_age_secs, d.max_spread_bps), (0, 0));
    }

    /// The shipped file keeps the rules off (they change what a paper order
    /// does) and leaves the undecided spread limit unset.
    #[test]
    fn test_base_toml_ships_the_rules_off() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        let w: Wrapper = Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("base.toml");
        assert!(!w.strike_rules.enabled);
        assert_eq!(w.strike_rules.max_spread_bps, 0);
        assert!(w.strike_rules.daily_check);
    }
}
