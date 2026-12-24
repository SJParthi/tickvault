//! `[freeze_limits]`: the exchange freeze quantity on the PAPER order path.
//!
//! No freeze number is a default here or anywhere in the code: the numbers
//! come only from the operator's files in `freeze_files_dir`. The two values
//! that do have defaults are our own choices, not exchange rules.

use anyhow::{Result, bail};
use serde::Deserialize;

/// The highest `exit_reserve_orders`: half of the broker's 250 orders a
/// minute, so entries always keep at least half.
const EXIT_RESERVE_MAX: u32 = 125;

/// `[freeze_limits]`. An absent section reads OFF.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FreezeLimitsConfig {
    /// Master switch. Default OFF: paper orders are neither checked nor cut.
    #[serde(default)]
    pub enabled: bool,
    /// Folder of the operator's files: NSE's `qtyfreeze.csv` saved as
    /// `qtyfreeze-YYYY-MM-DD.csv` (its first session), and any
    /// `dated-*.tsv` table of changes.
    #[serde(default = "default_freeze_files_dir")]
    pub freeze_files_dir: String,
    /// Days after the newest limit's date before the files are reported old
    /// (they are still used). Range 1..=366.
    #[serde(default = "default_freeze_max_age_days")]
    pub freeze_max_age_days: u32,
    /// Orders of the minute, hour and day limits a new paper entry may not
    /// take, kept for exits and cancels. Range 0..=125.
    #[serde(default = "default_exit_reserve_orders")]
    pub exit_reserve_orders: u32,
}

fn default_freeze_files_dir() -> String {
    "data/freeze-limits".to_owned()
}
const fn default_freeze_max_age_days() -> u32 {
    35
}
const fn default_exit_reserve_orders() -> u32 {
    25
}

impl Default for FreezeLimitsConfig {
    /// Matches the serde field defaults.
    fn default() -> Self {
        Self {
            enabled: false,
            freeze_files_dir: default_freeze_files_dir(),
            freeze_max_age_days: default_freeze_max_age_days(),
            exit_reserve_orders: default_exit_reserve_orders(),
        }
    }
}

impl FreezeLimitsConfig {
    /// Bounds check at boot, on or off. O(1).
    ///
    /// # Errors
    /// The first field out of range, named.
    pub fn validate(&self) -> Result<()> {
        if self.freeze_files_dir.trim().is_empty() {
            bail!("freeze_limits.freeze_files_dir must not be empty");
        }
        if !(1..=366).contains(&self.freeze_max_age_days) {
            bail!(
                "freeze_limits.freeze_max_age_days ({}) must be in [1, 366]",
                self.freeze_max_age_days
            );
        }
        if self.exit_reserve_orders > EXIT_RESERVE_MAX {
            bail!(
                "freeze_limits.exit_reserve_orders ({}) must be in [0, {EXIT_RESERVE_MAX}]",
                self.exit_reserve_orders
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_freeze_limits_default_is_off_and_matches_an_empty_section() {
        let empty: FreezeLimitsConfig = toml::from_str("").expect("empty section");
        assert_eq!(empty, FreezeLimitsConfig::default());
        assert!(!empty.enabled);
        empty.validate().expect("defaults are valid");
    }

    #[test]
    fn test_validate_names_each_field_out_of_range() {
        let ok = FreezeLimitsConfig::default();
        for (cfg, name) in [
            (
                FreezeLimitsConfig {
                    freeze_files_dir: "  ".to_owned(),
                    ..ok.clone()
                },
                "freeze_files_dir",
            ),
            (
                FreezeLimitsConfig {
                    freeze_max_age_days: 0,
                    ..ok.clone()
                },
                "freeze_max_age_days",
            ),
            (
                FreezeLimitsConfig {
                    freeze_max_age_days: 367,
                    ..ok.clone()
                },
                "freeze_max_age_days",
            ),
            (
                FreezeLimitsConfig {
                    exit_reserve_orders: EXIT_RESERVE_MAX + 1,
                    ..ok
                },
                "exit_reserve_orders",
            ),
        ] {
            let err = cfg.validate().expect_err(name).to_string();
            assert!(err.contains(name), "{err}");
        }
    }

    /// The shipped file keeps the switch off, and every key in it is read.
    #[test]
    fn test_base_toml_ships_freeze_limits_off() {
        #[derive(Deserialize)]
        struct Whole {
            freeze_limits: FreezeLimitsConfig,
        }
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        let text = std::fs::read_to_string(path).expect("base.toml");
        let whole: Whole = toml::from_str(&text).expect("[freeze_limits] is there");
        assert_eq!(whole.freeze_limits, FreezeLimitsConfig::default());
    }
}
