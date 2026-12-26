//! The dated price list: raw config cards checked into [`RateCard`]s, and the
//! one that covers a day. Unknown always refuses, never guesses.

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use tickvault_common::charges_config::{ChargeRateCardConfig, ChargesConfig};
use tickvault_common::types::ExchangeSegment;

// O(1) EXEMPT: begin: the cards are checked once at start, at most MAX_RATE_CARDS of them (two entries for a card of an unreadable segment); `resolve` scans them for a contract with no charge row yet (its first fill, or a refused one). Per fill, never per tick or mark.

/// Most cards read from config: bounds the scan in [`resolve`].
pub const MAX_RATE_CARDS: usize = 32;
/// A rate above this (10% of premium) is a typing mistake, not a fee.
const MAX_RATE_PAISE_PER_CRORE: i64 = 100_000_000;
/// Above Rs 1,000 an order is a typing mistake.
const MAX_BROKERAGE_PAISE: i64 = 100_000;
/// 100% in basis points.
const MAX_GST_BPS: i64 = 10_000;
/// Earliest legal rate-card year (Unix epoch start; avoids negative/ancient dates).
const MIN_RATE_CARD_YEAR: i32 = 1970;
/// Latest legal 4-digit YYYY rate-card year (keeps YYYYMMDD*100+rev lossless).
const MAX_RATE_CARD_YEAR: i32 = 9999;

/// Why a fill has no charge. Always counted, never read as zero cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargeRefusal {
    /// No card starts on or before the day for this segment.
    NoRate,
    /// The newest card is past its `valid_until`.
    RateExpired,
    /// The card has a rate nobody has confirmed yet.
    RateUnverified,
    /// Not a known option contract (a future, or a name we do not hold).
    NotAKnownOption,
    /// A segment with no price list at all (shares, currency, commodity).
    UnsupportedSegment,
    /// The fill's quantity or value is not a positive, sane number.
    BadFill,
    /// The sums left the 64-bit range.
    Overflow,
    /// An earlier fill of this contract today has no charge (refused, or lost
    /// in a restart), so the contract's day can no longer be added up.
    EarlierFillUnknown,
}

impl ChargeRefusal {
    /// Stable name, for logs and the metric label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoRate => "no_rate",
            Self::RateExpired => "rate_expired",
            Self::RateUnverified => "rate_unverified",
            Self::NotAKnownOption => "not_a_known_option",
            Self::UnsupportedSegment => "unsupported_segment",
            Self::BadFill => "bad_fill",
            Self::Overflow => "overflow",
            Self::EarlierFillUnknown => "earlier_fill_unknown",
        }
    }
}

/// One option price list. Rates are paise per crore rupees of premium, which
/// is the same number as parts per billion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionRates {
    /// `YYYYMMDD` of `effective_from`, then two digits of `revision`.
    pub version: i64,
    pub brokerage_paise_per_order: i64,
    pub exchange_ppb: i64,
    pub sebi_ppb: i64,
    pub stt_sell_ppb: i64,
    pub stamp_buy_ppb: i64,
    pub gst_bps: i64,
}

impl OptionRates {
    /// Whether every fee rate sits within its legal `[0, MAX_*]` bound. O(1).
    #[must_use]
    pub const fn is_sane(&self) -> bool {
        self.brokerage_paise_per_order >= 0
            && self.brokerage_paise_per_order <= MAX_BROKERAGE_PAISE
            && self.exchange_ppb >= 0
            && self.exchange_ppb <= MAX_RATE_PAISE_PER_CRORE
            && self.sebi_ppb >= 0
            && self.sebi_ppb <= MAX_RATE_PAISE_PER_CRORE
            && self.stt_sell_ppb >= 0
            && self.stt_sell_ppb <= MAX_RATE_PAISE_PER_CRORE
            && self.stamp_buy_ppb >= 0
            && self.stamp_buy_ppb <= MAX_RATE_PAISE_PER_CRORE
            && self.gst_bps >= 0
            && self.gst_bps <= MAX_GST_BPS
    }
}

/// A checked card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateCard {
    pub segment: ExchangeSegment,
    pub effective_from: NaiveDate,
    pub valid_until: NaiveDate,
    pub last_checked: NaiveDate,
    /// Something on the card is not confirmed: it refuses to price.
    pub unverified: bool,
    pub rates: OptionRates,
}

fn date(name: &str, s: &str) -> Result<NaiveDate, String> {
    let parsed = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| format!("{name} `{s}` is not YYYY-MM-DD"))?;
    let year = parsed.year();
    if !(MIN_RATE_CARD_YEAR..=MAX_RATE_CARD_YEAR).contains(&year) {
        return Err(format!(
            "{name} `{s}` year ({year}) must be in [{MIN_RATE_CARD_YEAR}, {MAX_RATE_CARD_YEAR}]"
        ));
    }
    Ok(parsed)
}

fn within(name: &str, v: i64, max: i64) -> Result<i64, String> {
    if (0..=max).contains(&v) {
        Ok(v)
    } else {
        Err(format!("{name} ({v}) must be in [0, {max}]"))
    }
}

fn segment_of(name: &str) -> Option<ExchangeSegment> {
    match name {
        "NSE_FNO" => Some(ExchangeSegment::NseFno),
        "BSE_FNO" => Some(ExchangeSegment::BseFno),
        _ => None,
    }
}

/// The segments a card that cannot be used may have been written for: its own;
/// none when it names a segment that has no option charges; both when its name
/// is no segment at all (a typing mistake).
fn segments_a_bad_card_covers(name: &str) -> &'static [ExchangeSegment] {
    match name {
        "NSE_FNO" => &[ExchangeSegment::NseFno],
        "BSE_FNO" => &[ExchangeSegment::BseFno],
        "IDX_I" | "NSE_EQ" | "BSE_EQ" | "NSE_CURRENCY" | "BSE_CURRENCY" | "MCX_COMM" => &[],
        _ => &[ExchangeSegment::NseFno, ExchangeSegment::BseFno],
    }
}

/// [`OptionRates::version`] of a card.
fn version_of(effective_from: NaiveDate, revision: u32) -> Option<i64> {
    let year = effective_from.year();
    if !(MIN_RATE_CARD_YEAR..=MAX_RATE_CARD_YEAR).contains(&year) || revision > 99 {
        return None;
    }
    let day = i64::from(year)
        .checked_mul(10_000)?
        .checked_add(i64::from(effective_from.month()) * 100)?
        .checked_add(i64::from(effective_from.day()))?;
    day.checked_mul(100)?.checked_add(i64::from(revision))
}

/// The stand-in, in `segment`, for a card that cannot be used: it covers the
/// days the card was written for (every day, when its first day cannot be
/// read) and only refuses, so an older card never prices them. O(1).
fn refusing_card(c: &ChargeRateCardConfig, segment: ExchangeSegment) -> RateCard {
    let (effective_from, version) = date("effective_from", &c.effective_from)
        .ok()
        .and_then(|from| Some((from, version_of(from, c.revision.min(99))?)))
        .unwrap_or((NaiveDate::MIN, i64::MAX));
    RateCard {
        segment,
        effective_from,
        valid_until: NaiveDate::MAX,
        last_checked: effective_from,
        unverified: true,
        rates: OptionRates {
            version,
            brokerage_paise_per_order: 0,
            exchange_ppb: 0,
            sebi_ppb: 0,
            stt_sell_ppb: 0,
            stamp_buy_ppb: 0,
            gst_bps: 0,
        },
    }
}

/// Stand-in refusing card covering all days on or after `effective_from` for a
/// segment whose newer card(s) exceeded [`MAX_RATE_CARDS`]. Uses `i64::MAX`
/// version so no earlier card can silently price those days with stale rates.
const fn overflow_refusing_card(segment: ExchangeSegment, effective_from: NaiveDate) -> RateCard {
    RateCard {
        segment,
        effective_from,
        valid_until: NaiveDate::MAX,
        last_checked: effective_from,
        unverified: true,
        rates: OptionRates {
            version: i64::MAX,
            brokerage_paise_per_order: 0,
            exchange_ppb: 0,
            sebi_ppb: 0,
            stt_sell_ppb: 0,
            stamp_buy_ppb: 0,
            gst_bps: 0,
        },
    }
}

/// Checks one raw card. O(1).
///
/// # Errors
/// The first field that is wrong, named.
pub fn check_card(c: &ChargeRateCardConfig) -> Result<RateCard, String> {
    let segment = segment_of(&c.segment)
        .ok_or_else(|| format!("segment `{}` has no option charges", c.segment))?;
    let effective_from = date("effective_from", &c.effective_from)?;
    let valid_until = date("valid_until", &c.valid_until)?;
    let last_checked = date("last_checked", &c.last_checked)?;
    if valid_until < effective_from {
        return Err("valid_until is before effective_from".to_owned());
    }
    if c.revision > 99 {
        return Err(format!("revision ({}) must be at most 99", c.revision));
    }
    if c.sources.iter().all(|s| s.trim().is_empty()) {
        return Err("sources is empty: a rate needs the page it came from".to_owned());
    }
    let version = version_of(effective_from, c.revision)
        .ok_or_else(|| "effective_from is out of range".to_owned())?;
    let max = MAX_RATE_PAISE_PER_CRORE;
    Ok(RateCard {
        segment,
        effective_from,
        valid_until,
        last_checked,
        unverified: !c.unverified.trim().is_empty(),
        rates: OptionRates {
            version,
            brokerage_paise_per_order: within(
                "brokerage_paise_per_order",
                c.brokerage_paise_per_order,
                MAX_BROKERAGE_PAISE,
            )?,
            exchange_ppb: within("exchange_paise_per_crore", c.exchange_paise_per_crore, max)?,
            sebi_ppb: within("sebi_paise_per_crore", c.sebi_paise_per_crore, max)?,
            stt_sell_ppb: within("stt_sell_paise_per_crore", c.stt_sell_paise_per_crore, max)?,
            stamp_buy_ppb: within(
                "stamp_buy_paise_per_crore",
                c.stamp_buy_paise_per_crore,
                max,
            )?,
            gst_bps: within("gst_bps", c.gst_bps, MAX_GST_BPS)?,
        },
    })
}

/// Checks every card: the ones [`resolve`] reads, and one sentence for each
/// problem. A bad card stays in as one that only refuses: left out, an older
/// card still in date would price its days with the old rates. Two cards of
/// one segment starting on one day need different revisions; when they differ
/// neither is used. Cards past [`MAX_RATE_CARDS`] insert per-segment refusing
/// stand-in cards from their earliest `effective_from` (or `NaiveDate::MIN`) so
/// newer rate revisions are never silently dropped. Cold, O(cards^2) over at
/// most [`MAX_RATE_CARDS`].
#[must_use]
pub fn check_cards(cfg: &ChargesConfig) -> (Vec<RateCard>, Vec<String>) {
    let mut good: Vec<RateCard> = Vec::new();
    let mut problems = Vec::new();
    for (i, raw) in cfg.rate_cards.iter().enumerate() {
        if i >= MAX_RATE_CARDS {
            problems.push(format!("only the first {MAX_RATE_CARDS} cards are read"));
            let mut nse_earliest: Option<NaiveDate> = None;
            let mut bse_earliest: Option<NaiveDate> = None;
            for dropped in &cfg.rate_cards[MAX_RATE_CARDS..] {
                let from =
                    date("effective_from", &dropped.effective_from).unwrap_or(NaiveDate::MIN);
                for &seg in segments_a_bad_card_covers(&dropped.segment) {
                    let slot = match seg {
                        ExchangeSegment::NseFno => &mut nse_earliest,
                        ExchangeSegment::BseFno => &mut bse_earliest,
                        _ => continue,
                    };
                    *slot = Some(slot.map_or(from, |cur| cur.min(from)));
                }
                if nse_earliest == Some(NaiveDate::MIN) && bse_earliest == Some(NaiveDate::MIN) {
                    break;
                }
            }
            if let Some(from) = nse_earliest {
                good.push(overflow_refusing_card(ExchangeSegment::NseFno, from));
            }
            if let Some(from) = bse_earliest {
                good.push(overflow_refusing_card(ExchangeSegment::BseFno, from));
            }
            break;
        }
        match check_card(raw) {
            Ok(card) => {
                let twin = good
                    .iter_mut()
                    .find(|g| g.segment == card.segment && g.rates.version == card.rates.version);
                let Some(twin) = twin else {
                    good.push(card);
                    continue;
                };
                // Nobody can say which of the two is meant.
                twin.unverified |= *twin != card;
                problems.push(format!(
                    "card {i}: a second {} card for {} with the same revision",
                    raw.segment, raw.effective_from
                ));
            }
            Err(why) => {
                problems.push(format!("card {i}: {why}"));
                for &segment in segments_a_bad_card_covers(&raw.segment) {
                    good.push(refusing_card(raw, segment));
                }
            }
        }
    }
    (good, problems)
}

/// The rates for an option of `segment` traded on `day`: the newest card that
/// has started. It never falls back to an older card. O(cards), at most two
/// entries for each of [`MAX_RATE_CARDS`]: at start, and on a fill of a
/// contract with no charge row yet.
///
/// # Errors
/// No card, an expired one, or one with an unconfirmed rate.
pub fn resolve(
    cards: &[RateCard],
    segment: ExchangeSegment,
    day: NaiveDate,
) -> Result<OptionRates, ChargeRefusal> {
    if !matches!(segment, ExchangeSegment::NseFno | ExchangeSegment::BseFno) {
        return Err(ChargeRefusal::UnsupportedSegment);
    }
    let card = cards
        .iter()
        .filter(|c| c.segment == segment && c.effective_from <= day)
        .max_by_key(|c| c.rates.version)
        .ok_or(ChargeRefusal::NoRate)?;
    if day > card.valid_until {
        return Err(ChargeRefusal::RateExpired);
    }
    if card.unverified {
        return Err(ChargeRefusal::RateUnverified);
    }
    Ok(card.rates)
}

/// What a person must look at this morning: a segment whose rates refuse
/// today, or were last checked more than `stale_after_days` ago (a check date
/// in the future counts as old). One sentence each. Cold, once per start.
#[must_use]
pub fn rate_warnings(cards: &[RateCard], stale_after_days: u32, today: NaiveDate) -> Vec<String> {
    let mut out = Vec::new();
    for segment in [ExchangeSegment::NseFno, ExchangeSegment::BseFno] {
        let name = segment.as_str();
        match resolve(cards, segment, today) {
            Err(why) => out.push(format!("{name}: no charge today ({})", why.as_str())),
            Ok(rates) => {
                let checked = cards
                    .iter()
                    .find(|c| c.segment == segment && c.rates.version == rates.version)
                    .map(|c| c.last_checked);
                let age = checked.map(|d| (today - d).num_days());
                if !age.is_some_and(|a| (0..=i64::from(stale_after_days)).contains(&a)) {
                    out.push(format!(
                        "{name}: rates last checked {} (over {stale_after_days} days ago)",
                        checked.map_or_else(|| "never".to_owned(), |d| d.to_string())
                    ));
                }
            }
        }
    }
    out
}

// O(1) EXEMPT: end

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// The NSE option card of `config/base.toml`.
    pub(crate) fn nse_config() -> ChargeRateCardConfig {
        ChargeRateCardConfig {
            segment: "NSE_FNO".to_owned(),
            effective_from: "2026-04-01".to_owned(),
            valid_until: "2027-03-31".to_owned(),
            last_checked: "2026-10-16".to_owned(),
            revision: 1,
            brokerage_paise_per_order: 2_000,
            exchange_paise_per_crore: 355_300,
            sebi_paise_per_crore: 1_000,
            stt_sell_paise_per_crore: 1_500_000,
            stamp_buy_paise_per_crore: 30_000,
            gst_bps: 1_800,
            unverified: String::new(),
            sources: vec!["test".to_owned()],
        }
    }

    pub(crate) fn nse_card() -> RateCard {
        check_card(&nse_config()).expect("good card")
    }

    pub(crate) fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").expect("date")
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{day, nse_card, nse_config};
    use super::*;

    #[test]
    fn test_check_card_names_the_first_bad_field() {
        assert_eq!(nse_card().rates.version, 2_026_040_101);
        let bad = |f: fn(&mut ChargeRateCardConfig)| {
            let mut c = nse_config();
            f(&mut c);
            check_card(&c).expect_err("refused")
        };
        assert!(bad(|c| c.segment = "NSE_EQ".into()).contains("segment"));
        assert!(bad(|c| c.effective_from = "1 April".into()).contains("effective_from"));
        assert!(bad(|c| c.valid_until = "2026-02-30".into()).contains("valid_until"));
        assert!(bad(|c| c.valid_until = "2026-03-31".into()).contains("before"));
        assert!(bad(|c| c.stt_sell_paise_per_crore = -1).contains("stt_sell"));
        assert!(bad(|c| c.exchange_paise_per_crore = i64::MAX).contains("exchange"));
        assert!(bad(|c| c.gst_bps = 10_001).contains("gst_bps"));
        assert!(bad(|c| c.brokerage_paise_per_order = 100_001).contains("brokerage"));
        assert!(bad(|c| c.revision = 100).contains("revision"));
        assert!(bad(|c| c.sources = vec![" ".into()]).contains("sources"));
    }

    #[test]
    fn test_check_cards_keeps_the_good_and_names_the_rest() {
        let mut twin = nse_config();
        twin.stt_sell_paise_per_crore = 1;
        let mut bad = nse_config();
        bad.gst_bps = -1;
        let cfg = ChargesConfig {
            rate_cards: vec![nse_config(), twin, bad],
            ..ChargesConfig::default()
        };
        let (_, problems) = check_cards(&cfg);
        assert_eq!(problems.len(), 2);
        // The same card typed twice is still one card.
        let cfg = ChargesConfig {
            rate_cards: vec![nse_config(), nse_config()],
            ..ChargesConfig::default()
        };
        let (good, problems) = check_cards(&cfg);
        assert_eq!((good, problems.len()), (vec![nse_card()], 1));
        let many = ChargesConfig {
            rate_cards: vec![nse_config(); MAX_RATE_CARDS + 5],
            ..ChargesConfig::default()
        };
        assert_eq!(check_cards(&many).1.len(), MAX_RATE_CARDS);
    }

    /// A newer card with a typing mistake, or two different cards under one
    /// revision, refuse the days they cover: the older card, still in date,
    /// never prices them with yesterday's rates.
    #[test]
    fn test_regression_a_bad_newer_card_refuses_its_days_not_the_old_rates() {
        let nse = ExchangeSegment::NseFno;
        let on = |cards: Vec<ChargeRateCardConfig>, d: &str| {
            let cfg = ChargesConfig {
                rate_cards: cards,
                ..ChargesConfig::default()
            };
            let (cards, problems) = check_cards(&cfg);
            assert_eq!(problems.len(), 1);
            resolve(&cards, nse, day(d)).map(|r| r.version)
        };
        let refused = Err(ChargeRefusal::RateUnverified);
        let mut typo = nse_config();
        typo.effective_from = "2026-12-01".into();
        typo.stt_sell_paise_per_crore = 15_000_000_000;
        let both = vec![nse_config(), typo.clone()];
        assert_eq!(on(both.clone(), "2026-12-24"), refused);
        assert_eq!(on(both, "2026-11-30"), Ok(2_026_040_101));
        // A first day nobody can read may be any day.
        typo.effective_from = "1 December".into();
        assert_eq!(on(vec![typo, nse_config()], "2026-11-30"), refused);
        // The rate was corrected and the revision was not raised.
        let mut twin = nse_config();
        twin.stt_sell_paise_per_crore = 2_000_000;
        assert_eq!(on(vec![nse_config(), twin], "2026-12-24"), refused);
        // A card of no option segment says nothing about this one.
        let mut shares = nse_config();
        shares.segment = "NSE_EQ".into();
        assert_eq!(
            on(vec![nse_config(), shares], "2026-12-24"),
            Ok(2_026_040_101)
        );
        // A segment name nobody can read may be this one, from its first day.
        let mut unnamed = nse_config();
        unnamed.effective_from = "2026-12-01".into();
        unnamed.segment = "NSE-FNO".into();
        let both = vec![nse_config(), unnamed];
        assert_eq!(on(both.clone(), "2026-12-24"), refused);
        assert_eq!(on(both, "2026-11-30"), Ok(2_026_040_101));
    }

    #[test]
    fn test_resolve_picks_the_newest_started_card_and_never_falls_back() {
        let nse = ExchangeSegment::NseFno;
        let old = nse_card();
        let mut next = nse_config();
        next.effective_from = "2026-12-01".into();
        next.stt_sell_paise_per_crore = 2_000_000;
        let mut next = check_card(&next).expect("good");
        let cards = [next, old];
        let at = |d| resolve(&cards, nse, day(d)).map(|r| r.version);
        assert_eq!(at("2026-03-31"), Err(ChargeRefusal::NoRate));
        assert_eq!(at("2026-04-01"), Ok(2_026_040_101));
        assert_eq!(at("2026-11-30"), Ok(2_026_040_101));
        assert_eq!(at("2026-12-01"), Ok(2_026_120_101));
        assert_eq!(at("2027-03-31"), Ok(2_026_120_101));
        assert_eq!(at("2027-04-01"), Err(ChargeRefusal::RateExpired));
        next.unverified = true;
        assert_eq!(
            resolve(&[next, old], nse, day("2026-12-24")),
            Err(ChargeRefusal::RateUnverified),
            "the older confirmed card must not hide the newer one"
        );
        assert_eq!(
            resolve(&cards, ExchangeSegment::BseFno, day("2026-12-24")),
            Err(ChargeRefusal::NoRate)
        );
        assert_eq!(
            resolve(&cards, ExchangeSegment::NseEquity, day("2026-12-24")),
            Err(ChargeRefusal::UnsupportedSegment)
        );
    }

    #[test]
    fn test_rate_warnings_say_old_missing_and_future_checked() {
        let cards = [nse_card()];
        let nse = |d| {
            rate_warnings(&cards, 30, day(d))
                .into_iter()
                .filter(|w| w.starts_with("NSE_FNO"))
                .count()
        };
        assert_eq!(nse("2026-10-16"), 0);
        assert_eq!(nse("2026-11-15"), 0);
        assert_eq!(nse("2026-11-16"), 1);
        assert_eq!(nse("2026-10-15"), 1, "checked in the future");
        assert_eq!(nse("2027-04-01"), 1, "expired");
        let all = rate_warnings(&cards, 30, day("2026-10-20"));
        assert_eq!(all.len(), 1);
        assert!(all[0].contains("BSE_FNO") && all[0].contains("no_rate"));
    }
}
