//! What changed overnight: the day's saved record and its settings.
//!
//! Some mornings a share or its option contracts are not the same thing they
//! were at the last close: a split makes one share five, a lot size is
//! revised, a strike list is relabelled. The app's `overnight_changes` job
//! compares this morning's files with the last session's and writes one
//! [`OvernightRecord`] per session day beside them. This module holds the
//! record's shape, so the job that writes it and the page that reads it
//! cannot drift apart.
//!
//! Dates are IST days written `YYYY-MM-DD`; expiries are `YYYYMMDD` numbers;
//! strikes are paise. Nothing here is on the price path.

use serde::{Deserialize, Serialize};

/// The record's file name is this, the date, then `.json`.
pub const OVERNIGHT_RECORD_PREFIX: &str = "dhan-overnight-";
/// The record's format.
pub const OVERNIGHT_RECORD_SCHEMA: u32 = 1;
/// A longer file is not a record. A morning on which every contract changed
/// is about 220 names with a few expiries each, under 1 MiB.
pub const MAX_OVERNIGHT_RECORD_BYTES: u64 = 8 * 1024 * 1024;

/// `dhan-overnight-<date>.json`.
#[must_use]
pub fn overnight_record_file_name(date_ist: &str) -> String {
    format!("{OVERNIGHT_RECORD_PREFIX}{date_ist}.json")
}

/// `[overnight_check]` in the config. Absent section: everything off.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OvernightCheckConfig {
    /// Run the daily compare and save its record. Reads files only.
    #[serde(default)]
    pub enabled: bool,
    /// Also compare each F&O stock's previous close as the broker sends it
    /// with our own last saved price: two bounded reads of `ticks`, once a
    /// day just after the open.
    #[serde(default)]
    pub price_check: bool,
    /// Refuse NEW paper entries in a name that changed, or that could not be
    /// checked. Changes what a paper order does, so default off. An exit is
    /// never refused.
    #[serde(default)]
    pub block_new_entries: bool,
    /// How far the broker's previous close may sit from our own last saved
    /// price, basis points. Our own choice, not an exchange rule.
    #[serde(default = "default_basis_limit_bps")]
    pub price_basis_limit_bps: u32,
    /// How far the first price may sit from the broker's previous close, basis
    /// points, before it counts as an unexplained jump. Our own choice too.
    #[serde(default = "default_jump_limit_bps")]
    pub price_jump_limit_bps: u32,
}

const fn default_basis_limit_bps() -> u32 {
    300
}

const fn default_jump_limit_bps() -> u32 {
    1_000
}

impl Default for OvernightCheckConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            price_check: false,
            block_new_entries: false,
            price_basis_limit_bps: default_basis_limit_bps(),
            price_jump_limit_bps: default_jump_limit_bps(),
        }
    }
}

impl OvernightCheckConfig {
    /// Whether the daily job must run: blocking can never be on with nothing
    /// doing the check. O(1).
    #[must_use]
    pub const fn job_needed(&self) -> bool {
        self.enabled || self.price_check || self.block_new_entries
    }
}

/// One way a name differs from the last session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// The lot moved by one ratio and the strikes by its inverse: the shape of
    /// a split, a bonus or a consolidation.
    SplitLike,
    /// The lot stayed and every strike moved by one amount, proved by contracts
    /// that kept their id: the shape of a dividend or demerger adjustment.
    StrikesShifted,
    /// The strikes were relabelled in some other way, or with new ids so the
    /// amount cannot be proved.
    StrikesChanged,
    /// Strikes and lot both changed, but not by one ratio.
    StrikesAndLot,
    /// Only the lot changed.
    LotRevision,
    /// A lot size is missing on one of the two days.
    LotUnknown,
    /// Some contracts of one expiry changed their lot and others did not.
    MixedLots,
    /// The same contracts came back under new ids.
    Reissued,
    /// An id of a contract that had not expired now names another contract.
    IdReused,
    /// Today's file names one id, or one contract, twice.
    DuplicateContract,
    /// Every contract of an expiry still ahead has vanished.
    ExpiryGone,
    /// The contracts of an expiry now carry another expiry date.
    ExpiryMoved,
    /// The same contracts, or the same share, under a new name.
    Renamed,
    /// The share's ISIN changed (usual for a face-value split).
    IsinChanged,
    /// The same share (ISIN) under a new id.
    ShareIdChanged,
    /// No contract of this name in the last session's file.
    FirstSeen,
    /// Every contract of this name is gone. Nothing is left to trade.
    ContractsGone,
    /// The corporate-action list has an ex-date for it today.
    ExDate,
    /// The broker's previous close is not our last saved price.
    PriceBasis,
    /// The first price is far from the previous close and nothing explains it.
    PriceJump,
}

impl ChangeKind {
    /// Whether a new paper entry in the name must wait for a person. A name
    /// with nothing left to trade has nothing to refuse.
    #[must_use]
    pub const fn blocks(self) -> bool {
        !matches!(self, Self::ContractsGone)
    }

    /// Whether it means one share today may not be one share yesterday, so a
    /// change against an unadjusted previous close means nothing. A plain
    /// price jump is NOT in here: it may be a real crash and must stay visible.
    #[must_use]
    pub const fn rescales_price(self) -> bool {
        matches!(
            self,
            Self::SplitLike
                | Self::StrikesShifted
                | Self::StrikesChanged
                | Self::StrikesAndLot
                | Self::IsinChanged
                | Self::ExDate
        )
    }
}

/// One change of one name, with one contract as the example.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub kind: ChangeKind,
    /// The expiry it was seen in; `None` for the share or the whole name.
    pub expiry: Option<u32>,
    /// How many contracts show it (0 when it is not about contracts).
    pub contracts: usize,
    pub old_lot: Option<u32>,
    pub new_lot: Option<u32>,
    pub old_strike_paise: Option<i64>,
    pub new_strike_paise: Option<i64>,
    /// The rest in words: an old name, an ISIN, a ratio.
    pub detail: String,
}

impl Change {
    /// A change with only its kind. The caller fills in the rest.
    #[must_use]
    pub const fn new(kind: ChangeKind) -> Self {
        Self {
            kind,
            expiry: None,
            contracts: 0,
            old_lot: None,
            new_lot: None,
            old_strike_paise: None,
            new_strike_paise: None,
            detail: String::new(),
        }
    }
}

/// Everything that changed for one name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameChange {
    /// The name as today's contract file spells it.
    pub symbol: String,
    pub changes: Vec<Change>,
    /// A person looked and cleared it for new entries.
    pub cleared: bool,
}

/// Where the day's check stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OvernightState {
    /// Today's contract file is not here yet.
    Waiting,
    /// The two days could not be compared: every name counts as unchecked.
    NotCompared,
    /// Compared; nothing changed.
    Clean,
    /// Compared; see the names.
    Changed,
}

/// Where a side source stands (the corporate-action list, the price check).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideState {
    /// Switched off.
    Off,
    /// Not done yet.
    Pending,
    /// No file, or no answer. Nothing can be said from it.
    Missing,
    /// The file was refused as damaged or in another format.
    Refused,
    /// Read, but older than a week: new events may be missing from it.
    Stale,
    /// Read and usable.
    Ready,
}

/// One coming ex-date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComingExDate {
    pub symbol: String,
    pub ex_date: String,
    /// The list's own word, or `unclassed` when it is only measured.
    pub kind: String,
}

/// The day's record, written beside the contract files it compares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OvernightRecord {
    pub schema: u32,
    pub trade_date: String,
    pub state: OvernightState,
    /// Why it was not compared, or what to know about the comparison.
    pub detail: String,
    /// The session whose files were compared; `None` when none was.
    pub compared_with: Option<String>,
    pub contracts_before: usize,
    pub contracts_today: usize,
    pub names_compared: usize,
    /// Ordinary daily traffic, counted and never flagged.
    pub strikes_added: usize,
    pub strikes_dropped: usize,
    /// Rows without a usable name, side or exchange.
    pub unusable_rows: usize,
    /// So many names changed at once that one bad vendor file, or one
    /// exchange-wide revision, is more likely than many company events.
    pub market_wide: bool,
    pub names: Vec<NameChange>,
    pub ex_date_list: SideState,
    pub coming_ex_dates: Vec<ComingExDate>,
    pub price_check: SideState,
    /// Stocks the price check could not judge.
    pub prices_unknown: usize,
    /// Shares whose change against the previous close must not be shown, as
    /// `(security_id, exchange segment code)`.
    pub not_comparable: Vec<(u64, u8)>,
    pub blocks_entries: bool,
    pub updated_ist: String,
}

/// Reads a record back. `None` unless it is this format and this date.
#[must_use]
pub fn parse_overnight_record(bytes: &[u8], date_ist: &str) -> Option<OvernightRecord> {
    let r: OvernightRecord = serde_json::from_slice(bytes).ok()?;
    (r.schema == OVERNIGHT_RECORD_SCHEMA && r.trade_date == date_ist).then_some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> OvernightRecord {
        OvernightRecord {
            schema: OVERNIGHT_RECORD_SCHEMA,
            trade_date: "2026-12-24".to_owned(),
            state: OvernightState::Changed,
            detail: String::new(),
            compared_with: Some("2026-12-23".to_owned()),
            contracts_before: 10,
            contracts_today: 11,
            names_compared: 2,
            strikes_added: 1,
            strikes_dropped: 0,
            unusable_rows: 0,
            market_wide: false,
            names: vec![NameChange {
                symbol: "SAIL".to_owned(),
                changes: vec![Change::new(ChangeKind::SplitLike)],
                cleared: false,
            }],
            ex_date_list: SideState::Missing,
            coming_ex_dates: Vec::new(),
            price_check: SideState::Pending,
            prices_unknown: 0,
            not_comparable: vec![(2963, 1)],
            blocks_entries: false,
            updated_ist: "2026-12-24 08:35:00".to_owned(),
        }
    }

    #[test]
    fn test_parse_overnight_record_takes_only_this_format_and_this_date() {
        let r = record();
        let bytes = serde_json::to_vec(&r).expect("json");
        assert_eq!(parse_overnight_record(&bytes, "2026-12-24"), Some(r));
        assert_eq!(parse_overnight_record(&bytes, "2026-12-23"), None);
        assert_eq!(parse_overnight_record(b"{", "2026-12-24"), None);
        let mut other = record();
        other.schema = 2;
        let bytes = serde_json::to_vec(&other).expect("json");
        assert_eq!(parse_overnight_record(&bytes, "2026-12-24"), None);
    }

    #[test]
    fn test_overnight_record_file_name_carries_the_date() {
        assert_eq!(
            overnight_record_file_name("2026-12-24"),
            "dhan-overnight-2026-12-24.json"
        );
    }

    /// An absent section leaves everything off, and any one switch starts the
    /// job, so blocking can never run with nothing doing the check.
    #[test]
    fn test_overnight_check_config_defaults_off_and_job_needed() {
        let d: OvernightCheckConfig = serde_json::from_str("{}").expect("defaults");
        assert_eq!(d, OvernightCheckConfig::default());
        assert!(!d.enabled && !d.price_check && !d.block_new_entries && !d.job_needed());
        for on in ["enabled", "price_check", "block_new_entries"] {
            let c: OvernightCheckConfig =
                serde_json::from_str(&format!("{{\"{on}\":true}}")).expect("one switch");
            assert!(c.job_needed(), "{on}");
        }
    }

    /// The tracked config checks and shows; it blocks nothing.
    #[test]
    fn test_base_toml_overnight_check_does_not_block_entries() {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        #[derive(Deserialize)]
        struct Wrapper {
            overnight_check: OvernightCheckConfig,
        }
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        let w: Wrapper = Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("base.toml has [overnight_check]");
        assert!(w.overnight_check.enabled);
        assert!(!w.overnight_check.block_new_entries, "blocking ships off");
    }

    /// A real crash must stay on the screen: a jump alone never hides the
    /// change %, and only a name with nothing left to trade does not block.
    #[test]
    fn test_blocks_and_rescales_price_by_kind() {
        assert!(!ChangeKind::PriceJump.rescales_price());
        assert!(!ChangeKind::PriceBasis.rescales_price());
        assert!(!ChangeKind::LotRevision.rescales_price());
        assert!(ChangeKind::SplitLike.rescales_price());
        assert!(ChangeKind::ExDate.rescales_price());
        assert!(!ChangeKind::ContractsGone.blocks());
        assert!(ChangeKind::PriceJump.blocks() && ChangeKind::FirstSeen.blocks());
    }
}
