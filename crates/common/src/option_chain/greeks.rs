//! The volatility and Greeks of one contract, as a row carries them.
//!
//! They are worked out in `crates/app/src/option_chain/greeks.rs`, by brutex's
//! own code (`crates/app/src/brutex_tools.rs`).

/// Which price the volatility was worked out from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceFrom {
    /// The last trade.
    Trade,
    /// Halfway between the best buyer and seller.
    Middle,
}

impl PriceFrom {
    /// The fixed label for a stored row.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trade => "trade",
            Self::Middle => "middle",
        }
    }
}

/// Our own calculation, in the units an option screen prints. It belongs to
/// the moment of the row's newest packet: that packet's price, the share's or
/// index's price then, and the time left then.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Greeks {
    /// `0.12` is 12%.
    pub implied_volatility: f64,
    pub delta: f64,
    pub gamma: f64,
    /// Rupees per one percentage point of volatility.
    pub vega_per_vol_point: f64,
    /// Rupees per calendar day.
    pub theta_per_day: f64,
    /// Rupees per one percentage point of interest rate.
    pub rho_per_rate_point: f64,
    /// The price it was worked out from, paise.
    pub price_paise: i64,
    pub price_from: PriceFrom,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_price_from_as_str() {
        assert_eq!(PriceFrom::Trade.as_str(), "trade");
        assert_eq!(PriceFrom::Middle.as_str(), "middle");
    }
}
