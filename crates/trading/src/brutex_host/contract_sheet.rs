//! The contract sheet: what one contract id IS (strike, call or put, expiry,
//! lot, days left), and the checks a new entry on it must pass.
//!
//! Three readers share the one [`ContractFacts`] row: the strategy engine
//! ([`super::engine::StrategyEngine::load_contracts`]), the paper order arm
//! ([`check_entry`]) and the order records. The rows are built once a day from
//! Dhan's own contract file by the app crate (`contract_facts`).
//!
//! # brutex's published behaviour matched here, and where this differs
//!
//! - Days left: sessions from the trade day (exclusive) to the expiry
//!   (inclusive), 0 on the expiry day; buckets 0, 1, 2, 3-4, 5+; the dial is
//!   `all|0|1|2|3-4|5+` and applies to INDEX options only (stock options have
//!   their own expiry rule). Difference: a calendar that does not reach the
//!   expiry answers "unknown" here, and unknown is refused, never counted
//!   short.
//! - A STOCK option is refused on its own expiry day; an index option trades.
//! - Whole lots: a quantity that is not a multiple of the lot is refused.
//!
//! Everything here is pure and O(1): cold, once per paper order, never per
//! tick.

// O(1) EXEMPT: begin — cold path: built once a day off the drain, read once per paper order, never per tick.
use std::sync::Arc;

use chrono::NaiveDate;
use tickvault_common::types::OptionType;

use super::InstrumentKey;

/// What kind of contract this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ContractKind {
    IndexOption,
    StockOption,
    IndexFuture,
    StockFuture,
    CommodityFuture,
    CommodityOption,
}

impl ContractKind {
    /// The kind of an instrument class as Dhan's file spells it; `None` for
    /// anything that is not a contract. O(1).
    #[must_use]
    pub fn from_master_class(class: &str) -> Option<Self> {
        match class {
            "OPTIDX" => Some(Self::IndexOption),
            "OPTSTK" => Some(Self::StockOption),
            "FUTIDX" => Some(Self::IndexFuture),
            "FUTSTK" => Some(Self::StockFuture),
            "FUTCOM" => Some(Self::CommodityFuture),
            "OPTFUT" => Some(Self::CommodityOption),
            _ => None,
        }
    }

    /// Whether this is an option.
    #[must_use]
    pub const fn is_option(self) -> bool {
        matches!(
            self,
            Self::IndexOption | Self::StockOption | Self::CommodityOption
        )
    }
}

/// One contract, as the day's contract file describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractFacts {
    pub key: InstrumentKey,
    /// The underlying's name exactly as the file spells it.
    pub underlying: Arc<str>,
    pub kind: ContractKind,
    /// Call or put; `None` for a future.
    pub option: Option<OptionType>,
    pub expiry: NaiveDate,
    /// Strike in paise; 0 for a future.
    pub strike_paise: i64,
    /// Units in one lot; 0 when the file did not say.
    pub lot_size: u32,
    /// Trading sessions left: 0 on the expiry day. `None` when the holiday
    /// calendar does not reach the expiry, so the count is not known.
    pub sessions_to_expiry: Option<u16>,
    /// The last expiry the file lists for this underlying in its calendar
    /// month.
    pub monthly: bool,
    /// The last after-close check found this lot does not fit the volumes
    /// that really traded.
    pub lot_suspect: bool,
}

/// The allowed days-left bucket, as brutex's `--dte` dial names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaysLeftFilter {
    All,
    ExpiryDay,
    One,
    Two,
    ThreeOrFour,
    FiveOrMore,
}

impl DaysLeftFilter {
    /// Reads `all`, `0`, `1`, `2`, `3-4` or `5+`; `None` for anything else
    /// (never a guess). O(1).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "all" => Some(Self::All),
            "0" => Some(Self::ExpiryDay),
            "1" => Some(Self::One),
            "2" => Some(Self::Two),
            "3-4" => Some(Self::ThreeOrFour),
            "5+" => Some(Self::FiveOrMore),
            _ => None,
        }
    }

    /// Whether a contract with `sessions` sessions left passes. O(1).
    #[must_use]
    pub const fn allows(self, sessions: u16) -> bool {
        match self {
            Self::All => true,
            Self::ExpiryDay => sessions == 0,
            Self::One => sessions == 1,
            Self::Two => sessions == 2,
            Self::ThreeOrFour => matches!(sessions, 3 | 4),
            Self::FiveOrMore => sessions >= 5,
        }
    }
}

/// What the day's contract file says about an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContractLookup<'a> {
    Known(&'a ContractFacts),
    /// The file lists the id on two different live contracts.
    Ambiguous,
    /// The file does not list the id.
    Unknown,
    /// Today's file has not been read yet.
    FactsMissing,
}

/// Why a new entry was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryRefusal {
    FactsMissing,
    Unknown,
    Ambiguous,
    Expired,
    StockOptionExpiryDay,
    LotUnknown,
    LotMismatch,
    NotWholeLots,
    LotSuspect,
    FilterUnreadable,
    DaysLeftUnknown,
    DaysLeftOutside,
}

impl EntryRefusal {
    /// Every variant, so its counter can be registered at 0.
    pub const ALL: [Self; 12] = [
        Self::FactsMissing,
        Self::Unknown,
        Self::Ambiguous,
        Self::Expired,
        Self::StockOptionExpiryDay,
        Self::LotUnknown,
        Self::LotMismatch,
        Self::NotWholeLots,
        Self::LotSuspect,
        Self::FilterUnreadable,
        Self::DaysLeftUnknown,
        Self::DaysLeftOutside,
    ];

    /// The reason text on the refused order's row. Stable.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FactsMissing => "contract_facts_missing",
            Self::Unknown => "contract_unknown",
            Self::Ambiguous => "contract_ambiguous",
            Self::Expired => "contract_expired",
            Self::StockOptionExpiryDay => "stock_option_expiry_day",
            Self::LotUnknown => "lot_unknown",
            Self::LotMismatch => "lot_mismatch",
            Self::NotWholeLots => "not_whole_lots",
            Self::LotSuspect => "lot_not_what_trades",
            Self::FilterUnreadable => "days_left_filter_unreadable",
            Self::DaysLeftUnknown => "days_left_unknown",
            Self::DaysLeftOutside => "days_left_outside",
        }
    }
}

/// A new entry, as the order carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryCheck {
    /// Units ordered.
    pub qty: i64,
    /// The lot the order was sized with.
    pub lot_size: u32,
    pub today: NaiveDate,
    /// `None` when the configured text could not be read.
    pub filter: Option<DaysLeftFilter>,
}

/// Checks a NEW ENTRY against the day's contract file and returns the expiry
/// to put on the order. Never call it for an exit: an exit must always go
/// out. O(1).
///
/// # Errors
/// The first reason the entry is refused. Not knowing is a reason.
// FINANCIAL-TEST-EXEMPT: boundary, property and per-reason tests are in this file's test module (check_entry_*).
pub fn check_entry(lookup: ContractLookup<'_>, e: &EntryCheck) -> Result<NaiveDate, EntryRefusal> {
    let facts = match lookup {
        ContractLookup::Known(f) => f,
        ContractLookup::Ambiguous => return Err(EntryRefusal::Ambiguous),
        ContractLookup::Unknown => return Err(EntryRefusal::Unknown),
        ContractLookup::FactsMissing => return Err(EntryRefusal::FactsMissing),
    };
    if facts.expiry < e.today {
        return Err(EntryRefusal::Expired);
    }
    if facts.kind == ContractKind::StockOption && facts.expiry == e.today {
        return Err(EntryRefusal::StockOptionExpiryDay);
    }
    if facts.lot_size == 0 {
        return Err(EntryRefusal::LotUnknown);
    }
    if facts.lot_size != e.lot_size {
        return Err(EntryRefusal::LotMismatch);
    }
    if e.qty <= 0 || e.qty % i64::from(facts.lot_size) != 0 {
        return Err(EntryRefusal::NotWholeLots);
    }
    if facts.lot_suspect {
        return Err(EntryRefusal::LotSuspect);
    }
    // The dial is for index options only, as brutex applies it.
    if facts.kind == ContractKind::IndexOption {
        let filter = e.filter.ok_or(EntryRefusal::FilterUnreadable)?;
        if filter != DaysLeftFilter::All {
            let left = facts
                .sessions_to_expiry
                .ok_or(EntryRefusal::DaysLeftUnknown)?;
            if !filter.allows(left) {
                return Err(EntryRefusal::DaysLeftOutside);
            }
        }
    }
    Ok(facts.expiry)
}
// O(1) EXEMPT: end

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, d).expect("valid date")
    }

    fn facts(kind: ContractKind, expiry: NaiveDate) -> ContractFacts {
        ContractFacts {
            key: InstrumentKey {
                security_id: 42,
                exchange_segment: 2,
            },
            underlying: Arc::from("NIFTY"),
            kind,
            option: kind.is_option().then_some(OptionType::Call),
            expiry,
            strike_paise: 2_600_000,
            lot_size: 65,
            sessions_to_expiry: Some(1),
            monthly: false,
            lot_suspect: false,
        }
    }

    fn entry(qty: i64) -> EntryCheck {
        EntryCheck {
            qty,
            lot_size: 65,
            today: day(28),
            filter: Some(DaysLeftFilter::All),
        }
    }

    #[test]
    fn test_from_master_class_and_is_option() {
        for (text, kind, option) in [
            ("OPTIDX", ContractKind::IndexOption, true),
            ("OPTSTK", ContractKind::StockOption, true),
            ("FUTIDX", ContractKind::IndexFuture, false),
            ("FUTSTK", ContractKind::StockFuture, false),
            ("FUTCOM", ContractKind::CommodityFuture, false),
            ("OPTFUT", ContractKind::CommodityOption, true),
        ] {
            assert_eq!(ContractKind::from_master_class(text), Some(kind));
            assert_eq!(kind.is_option(), option);
        }
        assert_eq!(ContractKind::from_master_class("EQUITY"), None);
        assert_eq!(ContractKind::from_master_class(""), None);
    }

    /// The buckets are brutex's: 0, 1, 2, 3-4, 5+, and every count is in
    /// exactly one of them.
    #[test]
    fn test_days_left_filter_parse_and_allows_match_the_published_buckets() {
        let names = ["0", "1", "2", "3-4", "5+"];
        for (sessions, bucket) in [(0, 0), (1, 1), (2, 2), (3, 3), (4, 3), (5, 4), (400, 4)] {
            for (i, name) in names.iter().enumerate() {
                let f = DaysLeftFilter::parse(name).expect("a published name");
                assert_eq!(f.allows(sessions), i == bucket, "{name} with {sessions}");
            }
            assert!(DaysLeftFilter::All.allows(sessions));
        }
        assert_eq!(DaysLeftFilter::parse(" all "), Some(DaysLeftFilter::All));
        for bad in ["", "ALL", "3", "4", "5", "-1", "0-1"] {
            assert_eq!(DaysLeftFilter::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn check_entry_returns_the_expiry_of_a_good_entry() {
        let f = facts(ContractKind::IndexOption, day(29));
        assert_eq!(
            check_entry(ContractLookup::Known(&f), &entry(130)),
            Ok(day(29))
        );
        // An index option trades on its own expiry day.
        let f = facts(ContractKind::IndexOption, day(28));
        assert_eq!(
            check_entry(ContractLookup::Known(&f), &entry(65)),
            Ok(day(28))
        );
    }

    #[test]
    fn check_entry_refuses_each_reason_on_its_own() {
        for (lookup, want) in [
            (ContractLookup::FactsMissing, EntryRefusal::FactsMissing),
            (ContractLookup::Unknown, EntryRefusal::Unknown),
            (ContractLookup::Ambiguous, EntryRefusal::Ambiguous),
        ] {
            assert_eq!(check_entry(lookup, &entry(65)), Err(want));
        }
        let known = |f: &ContractFacts, e: &EntryCheck| check_entry(ContractLookup::Known(f), e);
        let expired = facts(ContractKind::IndexOption, day(27));
        assert_eq!(known(&expired, &entry(65)), Err(EntryRefusal::Expired));
        let stock = facts(ContractKind::StockOption, day(28));
        assert_eq!(
            known(&stock, &entry(65)),
            Err(EntryRefusal::StockOptionExpiryDay)
        );
        let good = facts(ContractKind::IndexOption, day(29));
        let mut no_lot = good.clone();
        no_lot.lot_size = 0;
        assert_eq!(known(&no_lot, &entry(65)), Err(EntryRefusal::LotUnknown));
        let mut old_lot = entry(75);
        old_lot.lot_size = 75;
        assert_eq!(known(&good, &old_lot), Err(EntryRefusal::LotMismatch));
        for qty in [0, -65, 64, 66, 1_800] {
            assert_eq!(
                known(&good, &entry(qty)),
                Err(EntryRefusal::NotWholeLots),
                "{qty}"
            );
        }
        let mut suspect = good.clone();
        suspect.lot_suspect = true;
        assert_eq!(known(&suspect, &entry(65)), Err(EntryRefusal::LotSuspect));
        let mut filtered = entry(65);
        filtered.filter = None;
        assert_eq!(known(&good, &filtered), Err(EntryRefusal::FilterUnreadable));
        filtered.filter = Some(DaysLeftFilter::ExpiryDay);
        assert_eq!(known(&good, &filtered), Err(EntryRefusal::DaysLeftOutside));
        let mut unknown_days = good;
        unknown_days.sessions_to_expiry = None;
        assert_eq!(
            known(&unknown_days, &filtered),
            Err(EntryRefusal::DaysLeftUnknown)
        );
        // With no filter an unknown count refuses nothing.
        assert!(known(&unknown_days, &entry(65)).is_ok());
    }

    /// The days-left dial is an index-option dial: a stock option, a future,
    /// a commodity contract and an unreadable dial text do not meet it.
    #[test]
    fn check_entry_applies_the_days_left_filter_to_index_options_only() {
        let mut e = entry(65);
        for filter in [None, Some(DaysLeftFilter::FiveOrMore)] {
            e.filter = filter;
            for kind in [
                ContractKind::StockOption,
                ContractKind::IndexFuture,
                ContractKind::StockFuture,
                ContractKind::CommodityFuture,
                ContractKind::CommodityOption,
            ] {
                let f = facts(kind, day(29));
                assert_eq!(check_entry(ContractLookup::Known(&f), &e), Ok(day(29)));
            }
        }
    }

    #[test]
    fn test_entry_refusal_as_str_is_distinct() {
        let all: std::collections::BTreeSet<&str> =
            EntryRefusal::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(all.len(), EntryRefusal::ALL.len());
    }

    proptest! {
        /// Whatever the inputs, an accepted entry is live, in whole lots of
        /// the file's own lot, and never a stock option on its last day.
        #[test]
        fn proptest_check_entry_never_accepts_a_wrong_contract(
            expiry in 1u32..=31,
            today in 1u32..=31,
            file_lot in 0u32..200,
            order_lot in 0u32..200,
            qty in -500i64..5_000,
            kind in 0usize..6,
            sessions in proptest::option::of(0u16..9),
            suspect in any::<bool>(),
        ) {
            let kind = [
                ContractKind::IndexOption,
                ContractKind::StockOption,
                ContractKind::IndexFuture,
                ContractKind::StockFuture,
                ContractKind::CommodityFuture,
                ContractKind::CommodityOption,
            ][kind];
            let mut f = facts(kind, day(expiry));
            f.lot_size = file_lot;
            f.sessions_to_expiry = sessions;
            f.lot_suspect = suspect;
            let e = EntryCheck {
                qty,
                lot_size: order_lot,
                today: day(today),
                filter: Some(DaysLeftFilter::Two),
            };
            if let Ok(got) = check_entry(ContractLookup::Known(&f), &e) {
                prop_assert_eq!(got, f.expiry);
                prop_assert!(f.expiry >= e.today);
                prop_assert!(file_lot > 0 && file_lot == order_lot && !suspect);
                prop_assert!(qty > 0 && qty % i64::from(file_lot) == 0);
                prop_assert!(kind != ContractKind::StockOption || expiry != today);
                prop_assert!(kind != ContractKind::IndexOption || sessions == Some(2));
            }
        }
    }
}
