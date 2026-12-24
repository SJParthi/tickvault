//! `[charges]` — the fee price list for paper orders (feature item 31,
//! 2026-12-24).
//!
//! Every rate is DATA with a source and a last-checked date, never a Rust
//! constant: a rate change is a config edit. This module only holds the raw
//! section; `tickvault_trading::charges::rates` checks each card and refuses
//! a bad one by name.

use serde::Deserialize;

/// `[charges]`. An absent section is OFF.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChargesConfig {
    /// Work out, store and show the charges of every paper order. Reporting
    /// only: it never changes what an order does.
    #[serde(default)]
    pub enabled: bool,
    /// Make the daily loss stop (and `tv_daily_pnl`) read profit AFTER
    /// charges, and refuse a new entry once a charge could not be worked out.
    /// This changes a risk rule, so it stays OFF until the owner says yes.
    #[serde(default)]
    pub net_loss_stop: bool,
    /// Days after a card's `last_checked` before the boot says it is old.
    #[serde(default = "default_stale_after_days")]
    pub stale_after_days: u32,
    /// The dated price list.
    #[serde(default)]
    pub rate_cards: Vec<ChargeRateCardConfig>,
}

const fn default_stale_after_days() -> u32 {
    30
}

impl Default for ChargesConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            net_loss_stop: false,
            stale_after_days: default_stale_after_days(),
            rate_cards: Vec::new(),
        }
    }
}

/// One dated card: options of one exchange segment. Rates are paise per
/// crore rupees of premium (0.15% = Rs 15,000 a crore = 1,500,000). Every
/// field is required, so a half-filled card fails to load rather than pricing
/// a line at zero.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChargeRateCardConfig {
    /// `NSE_FNO` or `BSE_FNO`.
    pub segment: String,
    /// First trading day the card covers, `YYYY-MM-DD`.
    pub effective_from: String,
    /// Last day the card may be used without a person confirming it again.
    pub valid_until: String,
    /// The day a person (or a cited reading) last checked the rates.
    pub last_checked: String,
    /// Raised when a card with the same `effective_from` is corrected.
    pub revision: u32,
    /// Broker fee for each executed order, paise.
    pub brokerage_paise_per_order: i64,
    /// Exchange transaction charge with investor-protection fee, both sides.
    pub exchange_paise_per_crore: i64,
    /// SEBI turnover fee, both sides.
    pub sebi_paise_per_crore: i64,
    /// Securities transaction tax, sell side.
    pub stt_sell_paise_per_crore: i64,
    /// Stamp duty, buy side.
    pub stamp_buy_paise_per_crore: i64,
    /// GST on brokerage + exchange charge + SEBI fee, basis points.
    pub gst_bps: i64,
    /// What is still unconfirmed, in words. Not empty = the card refuses to
    /// price until a person confirms it and clears this.
    pub unverified: String,
    /// Where each rate was read.
    pub sources: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use figment::Figment;
    use figment::providers::{Format, Toml};

    #[derive(Deserialize)]
    struct Root {
        #[serde(default)]
        charges: ChargesConfig,
    }

    fn load(toml: &str) -> Result<ChargesConfig, Box<figment::Error>> {
        Figment::new()
            .merge(Toml::string(toml))
            .extract::<Root>()
            .map(|r| r.charges)
            .map_err(Box::new)
    }

    #[test]
    fn test_absent_and_empty_sections_are_off() {
        for toml in ["", "[charges]\n"] {
            let c = load(toml).expect("loads");
            assert_eq!(c, ChargesConfig::default());
            assert!(!c.enabled && !c.net_loss_stop && c.rate_cards.is_empty());
        }
    }

    #[test]
    fn test_a_card_missing_a_rate_is_refused_not_priced_at_zero() {
        let toml = "[[charges.rate_cards]]\nsegment = \"NSE_FNO\"\n";
        assert!(load(toml).is_err());
    }

    #[test]
    fn test_base_toml_reports_charges_and_leaves_the_loss_stop_alone() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/base.toml");
        let c = Figment::new()
            .merge(Toml::file(base))
            .extract::<Root>()
            .expect("base.toml loads")
            .charges;
        assert!(c.enabled);
        assert!(!c.net_loss_stop, "the loss stop needs the owner's yes");
        assert!(c.rate_cards.iter().any(|r| r.segment == "NSE_FNO"));
        assert!(c.rate_cards.iter().all(|r| !r.sources.is_empty()));
    }
}
