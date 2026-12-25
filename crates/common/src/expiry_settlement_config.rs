//! `[expiry_settlement]` — what a paper option still held on its last day
//! paid: the exchange's final settlement prices (typed in, each with its
//! source) and the dated fees of leaving that way.
//!
//! Every lookup refuses by name instead of guessing: a price nobody has typed
//! in, two different prices for one index and day, a price with no source, a
//! fee card that is missing, out of date, incomplete or marked unverified.
//!
//! Cold: read only while a leftover position waits, O(rows typed in).

use chrono::{Datelike as _, NaiveDate};
use serde::Deserialize;

/// The `[expiry_settlement]` section. Absent ⇒ off.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ExpirySettlementConfig {
    /// Keep and settle paper options still held on their expiry day. It only
    /// records; it never places, changes or stops an order.
    #[serde(default)]
    pub enabled: bool,
    /// The exchange's final settlement prices, one row per index and expiry.
    #[serde(default)]
    pub final_prices: Vec<FinalPriceRow>,
    /// The fees of the last step, one dated card per exchange segment.
    #[serde(default)]
    pub exit_fee_cards: Vec<ExitFeeCard>,
}

/// One final settlement price, as the exchange published it. This is the
/// price the exchange SETTLES the contract at, which is not always the
/// index's official close.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct FinalPriceRow {
    /// Underlying as Dhan's contract file names it (`NIFTY`, `BANKNIFTY`).
    #[serde(default)]
    pub index: String,
    /// The expiry day, `YYYY-MM-DD`.
    #[serde(default)]
    pub expiry: String,
    /// The final settlement price in paise.
    #[serde(default)]
    pub price_paise: i64,
    /// Where it was read: the exchange's own https address.
    #[serde(default)]
    pub source: String,
}

/// The dated fees of the last step of an option position. Rates are paise per
/// crore rupees of value (0.15% = 1_500_000). A line left out refuses the
/// card; it never reads as zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ExitFeeCard {
    /// `NSE_FNO` or `BSE_FNO`.
    #[serde(default)]
    pub segment: String,
    /// First day the card holds, `YYYY-MM-DD`.
    #[serde(default)]
    pub effective_from: String,
    /// Last day it may be used without a re-check, `YYYY-MM-DD`.
    #[serde(default)]
    pub valid_until: String,
    /// Brokerage of one executed order, and of one expired contract, paise.
    #[serde(default)]
    pub brokerage_paise_per_order: Option<i64>,
    /// Exchange charge on premium sold.
    #[serde(default)]
    pub exchange_paise_per_crore: Option<i64>,
    /// SEBI fee, on premium sold and on the value of an exercised contract.
    #[serde(default)]
    pub sebi_paise_per_crore: Option<i64>,
    /// Transaction tax on premium sold.
    #[serde(default)]
    pub stt_sell_paise_per_crore: Option<i64>,
    /// Transaction tax on the intrinsic value of an exercised option.
    #[serde(default)]
    pub stt_exercise_paise_per_crore: Option<i64>,
    /// GST on brokerage, exchange charge and SEBI fee, basis points.
    #[serde(default)]
    pub gst_bps: Option<i64>,
    /// What is not confirmed yet. Not empty ⇒ the card is refused.
    #[serde(default)]
    pub unverified: String,
    /// Where each line was read.
    #[serde(default)]
    pub sources: Vec<String>,
}

/// The rates of a card that passed every check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitFeeRates {
    /// Brokerage of one order or one expired contract, paise.
    pub brokerage_paise: i64,
    /// Exchange charge, paise per crore.
    pub exchange: i64,
    /// SEBI fee, paise per crore.
    pub sebi: i64,
    /// Transaction tax on premium sold, paise per crore.
    pub stt_sell: i64,
    /// Transaction tax on an exercise, paise per crore.
    pub stt_exercise: i64,
    /// GST, basis points.
    pub gst_bps: i64,
}

/// Paise in one crore rupees: a per-crore rate at or above this is over 100%.
const PAISE_PER_CRORE: i64 = 1_000_000_000;
/// 100% in basis points.
const FULL_BPS: i64 = 10_000;

/// `YYYY-MM-DD` as `YYYYMMDD`, the form the contract file uses. `None` for
/// anything else. Zero-alloc O(1).
#[must_use]
pub fn parse_day_ymd(text: &str) -> Option<u32> {
    if text.len() != 10 {
        return None;
    }
    let day = NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
    let year = u32::try_from(day.year()).ok()?;
    year.checked_mul(10_000)?
        .checked_add(day.month().checked_mul(100)?)?
        .checked_add(day.day())
}

impl ExpirySettlementConfig {
    /// The final settlement price typed in for `index` expiring on
    /// `expiry_ymd` (`YYYYMMDD`), paise.
    ///
    /// # Errors
    /// Why there is none that can be used.
    pub fn final_price(&self, index: &str, expiry_ymd: u32) -> Result<i64, &'static str> {
        let mut found: Option<i64> = None;
        for row in &self.final_prices {
            if row.index.trim() != index || parse_day_ymd(&row.expiry) != Some(expiry_ymd) {
                continue;
            }
            if row.price_paise <= 0 {
                return Err("final_price_not_positive");
            }
            if !row.source.starts_with("https://") {
                return Err("final_price_no_source");
            }
            if found.is_some_and(|p| p != row.price_paise) {
                return Err("final_price_conflict");
            }
            found = Some(row.price_paise);
        }
        found.ok_or("final_price_missing")
    }

    /// The fee rates in force for `segment` on `day_ymd` (`YYYYMMDD`): the
    /// card with the newest first day not after it.
    ///
    /// # Errors
    /// Why no card can be used.
    pub fn exit_fee_rates(
        &self,
        segment: &str,
        day_ymd: u32,
    ) -> Result<ExitFeeRates, &'static str> {
        // A card whose segment cannot be read may be the newest of this one.
        if self
            .exit_fee_cards
            .iter()
            .any(|c| !matches!(c.segment.as_str(), "NSE_FNO" | "BSE_FNO"))
        {
            return Err("fee_card_bad_segment");
        }
        let mut newest: Option<(u32, &ExitFeeCard)> = None;
        let mut twice = false;
        for card in self.exit_fee_cards.iter().filter(|c| c.segment == segment) {
            let from = parse_day_ymd(&card.effective_from).ok_or("fee_card_bad_date")?;
            if from > day_ymd {
                continue;
            }
            match newest {
                Some((held, _)) if held > from => {}
                Some((held, _)) if held == from => twice = true,
                _ => {
                    newest = Some((from, card));
                    twice = false;
                }
            }
        }
        let (_, card) = newest.ok_or("fee_card_missing")?;
        if twice {
            return Err("fee_card_twice");
        }
        card.checked_rates(day_ymd)
    }
}

impl ExitFeeCard {
    fn checked_rates(&self, day_ymd: u32) -> Result<ExitFeeRates, &'static str> {
        if parse_day_ymd(&self.valid_until).ok_or("fee_card_bad_date")? < day_ymd {
            return Err("fee_card_expired");
        }
        if !self.unverified.trim().is_empty() {
            return Err("fee_card_unverified");
        }
        if self.sources.iter().all(|s| s.trim().is_empty()) {
            return Err("fee_card_no_source");
        }
        let within = |rate: Option<i64>, top: i64| -> Result<i64, &'static str> {
            let rate = rate.ok_or("fee_card_incomplete")?;
            if (0..=top).contains(&rate) {
                Ok(rate)
            } else {
                Err("fee_card_bad_rate")
            }
        };
        Ok(ExitFeeRates {
            brokerage_paise: within(self.brokerage_paise_per_order, PAISE_PER_CRORE)?,
            exchange: within(self.exchange_paise_per_crore, PAISE_PER_CRORE)?,
            sebi: within(self.sebi_paise_per_crore, PAISE_PER_CRORE)?,
            stt_sell: within(self.stt_sell_paise_per_crore, PAISE_PER_CRORE)?,
            stt_exercise: within(self.stt_exercise_paise_per_crore, PAISE_PER_CRORE)?,
            gst_bps: within(self.gst_bps, FULL_BPS)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn price(index: &str, expiry: &str, price_paise: i64) -> FinalPriceRow {
        FinalPriceRow {
            index: index.to_owned(),
            expiry: expiry.to_owned(),
            price_paise,
            source: "https://nsearchives.nseindia.com/x".to_owned(),
        }
    }

    fn card(from: &str, until: &str) -> ExitFeeCard {
        ExitFeeCard {
            segment: "NSE_FNO".to_owned(),
            effective_from: from.to_owned(),
            valid_until: until.to_owned(),
            brokerage_paise_per_order: Some(2_000),
            exchange_paise_per_crore: Some(355_300),
            sebi_paise_per_crore: Some(1_000),
            stt_sell_paise_per_crore: Some(1_500_000),
            stt_exercise_paise_per_crore: Some(1_500_000),
            gst_bps: Some(1_800),
            unverified: String::new(),
            sources: vec!["page".to_owned()],
        }
    }

    #[test]
    fn test_parse_day_ymd_takes_only_a_full_real_date() {
        assert_eq!(parse_day_ymd("2026-12-29"), Some(20_261_229));
        for bad in ["", "2026-12-9", "2026-02-30", "29-12-2026", "2026-12-29 "] {
            assert_eq!(parse_day_ymd(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn test_final_price_refuses_everything_but_one_sourced_price() {
        let with = |rows: Vec<FinalPriceRow>| ExpirySettlementConfig {
            final_prices: rows,
            ..Default::default()
        };
        let day = 20_261_229;
        let good = price("NIFTY", "2026-12-29", 2_613_625);
        assert_eq!(
            with(vec![good.clone()]).final_price("NIFTY", day),
            Ok(2_613_625)
        );
        // The same row typed twice is still one price.
        assert_eq!(
            with(vec![good.clone(), good.clone()]).final_price("NIFTY", day),
            Ok(2_613_625)
        );
        let missing = Err("final_price_missing");
        assert_eq!(with(vec![]).final_price("NIFTY", day), missing);
        assert_eq!(
            with(vec![good.clone()]).final_price("BANKNIFTY", day),
            missing
        );
        assert_eq!(
            with(vec![good.clone()]).final_price("NIFTY", 20_261_222),
            missing
        );
        assert_eq!(
            with(vec![good.clone(), price("NIFTY", "2026-12-29", 2_613_600)])
                .final_price("NIFTY", day),
            Err("final_price_conflict")
        );
        assert_eq!(
            with(vec![price("NIFTY", "2026-12-29", 0)]).final_price("NIFTY", day),
            Err("final_price_not_positive")
        );
        let unsourced = FinalPriceRow {
            source: "a friend".to_owned(),
            ..good
        };
        assert_eq!(
            with(vec![unsourced]).final_price("NIFTY", day),
            Err("final_price_no_source")
        );
    }

    #[test]
    fn test_exit_fee_rates_uses_the_newest_card_and_refuses_the_rest() {
        let with = |cards: Vec<ExitFeeCard>| ExpirySettlementConfig {
            exit_fee_cards: cards,
            ..Default::default()
        };
        let old = card("2025-04-01", "2026-03-31");
        let new = ExitFeeCard {
            stt_exercise_paise_per_crore: Some(1_600_000),
            ..card("2026-04-01", "2027-03-31")
        };
        let both = with(vec![new.clone(), old.clone()]);
        let rates = both.exit_fee_rates("NSE_FNO", 20_261_229).expect("rates");
        assert_eq!(rates.stt_exercise, 1_600_000);
        assert_eq!(rates.brokerage_paise, 2_000);
        assert_eq!(
            both.exit_fee_rates("NSE_FNO", 20_260_331)
                .expect("old day")
                .stt_exercise,
            1_500_000
        );
        let refused = |c: ExitFeeCard| with(vec![c]).exit_fee_rates("NSE_FNO", 20_261_229);
        assert_eq!(
            both.exit_fee_rates("BSE_FNO", 20_261_229),
            Err("fee_card_missing")
        );
        assert_eq!(refused(old.clone()), Err("fee_card_expired"));
        assert_eq!(
            with(vec![new.clone(), new.clone()]).exit_fee_rates("NSE_FNO", 20_261_229),
            Err("fee_card_twice")
        );
        // A mistyped segment on the newer card: never the older card's rates.
        let unnamed = ExitFeeCard {
            segment: "NSE-FNO".to_owned(),
            ..card("2026-12-01", "2027-03-31")
        };
        assert_eq!(
            with(vec![new.clone(), unnamed]).exit_fee_rates("NSE_FNO", 20_261_229),
            Err("fee_card_bad_segment")
        );
        let edit = |f: fn(&mut ExitFeeCard)| {
            let mut c = new.clone();
            f(&mut c);
            refused(c)
        };
        assert_eq!(edit(|c| c.effective_from.clear()), Err("fee_card_bad_date"));
        assert_eq!(
            edit(|c| c.unverified = "SEBI fee".to_owned()),
            Err("fee_card_unverified")
        );
        assert_eq!(edit(|c| c.sources.clear()), Err("fee_card_no_source"));
        assert_eq!(edit(|c| c.gst_bps = None), Err("fee_card_incomplete"));
        assert_eq!(edit(|c| c.gst_bps = Some(10_001)), Err("fee_card_bad_rate"));
        assert_eq!(
            edit(|c| c.exchange_paise_per_crore = Some(-1)),
            Err("fee_card_bad_rate")
        );
    }

    #[test]
    fn test_an_absent_section_is_off_and_knows_nothing() {
        let d: ExpirySettlementConfig = serde_json::from_str("{}").expect("defaults");
        assert_eq!(d, ExpirySettlementConfig::default());
        assert!(!d.enabled);
        assert_eq!(
            d.final_price("NIFTY", 20_261_229),
            Err("final_price_missing")
        );
    }

    /// The tracked file parses, and its fee card stays refused until the
    /// owner confirms the two open lines.
    #[test]
    fn test_base_toml_ships_no_price_and_an_unconfirmed_fee_card() {
        #[derive(Deserialize)]
        struct Wrapper {
            expiry_settlement: ExpirySettlementConfig,
        }
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        let text = std::fs::read_to_string(path).expect("base.toml");
        let w: Wrapper = toml::from_str(&text).expect("[expiry_settlement]");
        let mut cfg = w.expiry_settlement;
        for row in &cfg.final_prices {
            let day = parse_day_ymd(&row.expiry).expect("a real expiry date");
            assert!(cfg.final_price(row.index.trim(), day).is_ok(), "{row:?}");
        }
        let verdict = cfg.exit_fee_rates("NSE_FNO", 20_261_229);
        if cfg.exit_fee_cards.iter().any(|c| !c.unverified.is_empty()) {
            assert_eq!(verdict, Err("fee_card_unverified"));
        }
        // Apart from that note the card is complete.
        for card in &mut cfg.exit_fee_cards {
            card.unverified.clear();
        }
        assert!(cfg.exit_fee_rates("NSE_FNO", 20_261_229).is_ok());
    }
}
