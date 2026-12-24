//! `[contract_facts]`: what every order may know about its contract, and
//! whether a paper entry is checked against it.

use serde::Deserialize;

/// `[contract_facts]`. An absent section leaves both switches off; the
/// contract table itself is always read from the day's file (it only labels
/// records).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ContractFactsConfig {
    /// Check every NEW paper entry of the live chain against today's contract
    /// file (listed, not expired, right lot, whole lots, days left) and put
    /// its expiry on the order. Changes what a paper order does, so OFF by
    /// default. Exits are never checked.
    #[serde(default)]
    pub entry_checks: bool,
    /// The days left an INDEX option entry may have: `all`, `0`, `1`, `2`,
    /// `3-4` or `5+` (brutex's own dial names). Any other text refuses every
    /// index-option entry while `entry_checks` is on; it never stops the
    /// boot.
    #[serde(default = "default_sessions_to_expiry")]
    pub sessions_to_expiry: String,
    /// After the close, compare each lot size with the volumes that really
    /// traded that day (read-only; one log line).
    #[serde(default)]
    pub lot_trade_check: bool,
}

fn default_sessions_to_expiry() -> String {
    "all".to_owned()
}

impl Default for ContractFactsConfig {
    fn default() -> Self {
        Self {
            entry_checks: false,
            sessions_to_expiry: default_sessions_to_expiry(),
            lot_trade_check: false,
        }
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
        contract_facts: ContractFactsConfig,
    }

    #[test]
    fn test_an_absent_or_empty_section_checks_nothing() {
        for text in ["[other]\nx = 1\n", "[contract_facts]\n"] {
            let w: Wrapper = Figment::new()
                .merge(Toml::string(text))
                .extract()
                .expect("defaults");
            assert_eq!(w.contract_facts, ContractFactsConfig::default(), "{text}");
        }
        let d = ContractFactsConfig::default();
        assert!(!d.entry_checks && !d.lot_trade_check);
        assert_eq!(d.sessions_to_expiry, "all");
    }

    /// The shipped file keeps the entry checks off: they change what a paper
    /// order does.
    #[test]
    fn test_base_toml_ships_the_entry_checks_off() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        let w: Wrapper = Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("base.toml");
        assert!(!w.contract_facts.entry_checks);
        assert_eq!(w.contract_facts.sessions_to_expiry, "all");
    }
}
