//! `[contract_quality]`: the daily mark and holes list per instrument, and the
//! paper-entry gate that reads them.
//!
//! The report only reads candles and writes its own two tables, so it is on by
//! default. The gate changes what a paper order does, so it is off by default.
//! No value here is an exchange rule; the two numbers are the owner's choices
//! and start at the strictest reading.

use anyhow::{Result, bail};
use serde::Deserialize;

/// `[contract_quality]`. An absent section reads: report on, gate off.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ContractQualityConfig {
    /// Grade every instrument once per session day, after the close.
    #[serde(default = "default_true")]
    pub report_enabled: bool,
    /// Refuse a NEW paper entry in an instrument that is not on a live socket
    /// now, or whose last session was graded BAD. Exits are never asked.
    #[serde(default)]
    pub gate_enabled: bool,
    /// With the gate on: also refuse an instrument with no grade, or graded
    /// UNKNOWN (thin contracts often are). `false` lets those through.
    #[serde(default = "default_true")]
    pub gate_blocks_unknown: bool,
    /// With the gate on: the share of the strategy's instruments, in percent,
    /// that must be on a live socket before any new entry. Range 1..=100.
    #[serde(default = "default_min_needed_live_pct")]
    pub min_needed_live_pct: u32,
    /// Log a strategy instrument that has sent nothing for this many seconds
    /// in the session. Log only. Range 30..=3600.
    #[serde(default = "default_needed_quiet_secs")]
    pub needed_quiet_secs: u32,
}

const fn default_true() -> bool {
    true
}
const fn default_min_needed_live_pct() -> u32 {
    100
}
const fn default_needed_quiet_secs() -> u32 {
    300
}

impl Default for ContractQualityConfig {
    /// Matches the serde field defaults.
    fn default() -> Self {
        Self {
            report_enabled: true,
            gate_enabled: false,
            gate_blocks_unknown: true,
            min_needed_live_pct: default_min_needed_live_pct(),
            needed_quiet_secs: default_needed_quiet_secs(),
        }
    }
}

impl ContractQualityConfig {
    /// Bounds check at boot, on or off. O(1).
    ///
    /// # Errors
    /// The first field out of range, named.
    pub fn validate(&self) -> Result<()> {
        if !(1..=100).contains(&self.min_needed_live_pct) {
            bail!(
                "contract_quality.min_needed_live_pct ({}) must be in [1, 100]",
                self.min_needed_live_pct
            );
        }
        if !(30..=3_600).contains(&self.needed_quiet_secs) {
            bail!(
                "contract_quality.needed_quiet_secs ({}) must be in [30, 3600]",
                self.needed_quiet_secs
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_contract_quality_config_absent_section_leaves_the_gate_off() {
        let c: ContractQualityConfig = serde_json::from_str("{}").expect("defaults");
        assert_eq!(c, ContractQualityConfig::default());
        assert!(c.report_enabled && !c.gate_enabled && c.gate_blocks_unknown);
        assert_eq!(c.min_needed_live_pct, 100);
    }

    #[test]
    fn test_contract_quality_config_validate_names_the_field() {
        assert!(ContractQualityConfig::default().validate().is_ok());
        for (pct, quiet, field) in [
            (0, 300, "min_needed_live_pct"),
            (101, 300, "min_needed_live_pct"),
            (50, 29, "needed_quiet_secs"),
            (50, 3_601, "needed_quiet_secs"),
        ] {
            let c = ContractQualityConfig {
                min_needed_live_pct: pct,
                needed_quiet_secs: quiet,
                ..ContractQualityConfig::default()
            };
            let err = c.validate().expect_err("out of range").to_string();
            assert!(err.contains(field), "{err}");
        }
    }

    #[test]
    fn test_base_toml_contract_quality_gate_ships_off() {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        #[derive(Deserialize)]
        struct Wrapper {
            contract_quality: ContractQualityConfig,
        }
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        let w: Wrapper = Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("base.toml has [contract_quality]");
        assert!(!w.contract_quality.gate_enabled);
        assert!(w.contract_quality.validate().is_ok());
    }
}
