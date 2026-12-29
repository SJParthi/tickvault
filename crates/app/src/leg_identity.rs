//! Reverse identity index for one FNO option leg — the vendor-neutral types
//! the leg-P&L persister needs to label a row.
//!
//! These lived in the (now deleted) Groww cadence executor because that
//! module happened to be the first publisher. Nothing here is vendor
//! specific: the index is keyed by the same `(exchange_token, segment_code)`
//! pair the mark tap emits, whichever broker fills it.

use std::sync::{Arc, LazyLock};

use chrono::NaiveDate;

use tickvault_core::instrument::master_csv::InstrumentClass;

use crate::dhan_contract_universe::{ContractRow, authorized_equity_index_option_segment};

/// Reverse identity for one FNO option leg — everything the leg-P&L
/// persister needs to label a row, keyed by the SAME
/// `(exchange_token, segment_code)` pair the mark tap emits.
/// `underlying` is one shared name per underlying, not one per contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionLegIdentity {
    pub underlying: Arc<str>,
    pub expiry: NaiveDate,
    pub strike_paise: i64,
    pub option_type: tickvault_common::types::OptionType,
}

/// Reverse index `(exchange_token, segment_code) -> identity` for the
/// leg-P&L consumer. O(1) lookup per persisted row.
pub type LegIdentityIndex = std::collections::HashMap<(u64, u8), OptionLegIdentity>;

/// Day-stamped shared handle for the leg identity index. A publisher STOREs
/// a fresh `(day, index)` once per daily master download; the leg-P&L boot
/// consumer LOADs lock-free per row. `None` (pre-publish) means the consumer
/// persists identity sentinels (counted) — later rows self-heal once today's
/// index lands.
pub type SharedLegIdentityIndex =
    std::sync::Arc<arc_swap::ArcSwapOption<(NaiveDate, LegIdentityIndex)>>;

/// Fresh, empty shared leg-identity handle. Created once at boot (main.rs)
/// and cloned into the publisher and the leg-P&L consumer.
#[must_use]
pub fn new_shared_leg_identity_index() -> SharedLegIdentityIndex {
    std::sync::Arc::new(arc_swap::ArcSwapOption::empty())
}

/// The process's one index: the contract attach fills it, the leg-P&L
/// consumer reads it. Until 2026-12-24 main created an index nothing ever
/// filled, so every profit line said `unresolved`.
static SHARED: LazyLock<SharedLegIdentityIndex> = LazyLock::new(new_shared_leg_identity_index);

/// A handle on the process's index.
#[must_use]
pub fn shared_leg_identity_index() -> SharedLegIdentityIndex {
    Arc::clone(&SHARED)
}

/// `YYYYMMDD` to a date.
fn date_of_ymd(ymd: u32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(
        i32::try_from(ymd / 10_000).ok()?,
        ymd / 100 % 100,
        ymd % 100,
    )
}

/// Every option contract of `rows` by `(security_id, segment code)`. A row
/// with no id, side, expiry or known exchange is left out, never guessed.
/// `rows` must hold one row per id (`expiry_scope_check::preferred_option_rows`),
/// so a reused id is named as the contract that is subscribed. O(rows).
fn leg_identities_from(rows: &[ContractRow]) -> LegIdentityIndex {
    let mut names: std::collections::HashSet<Arc<str>> = std::collections::HashSet::new();
    let mut out = LegIdentityIndex::with_capacity(rows.len());
    for row in rows {
        let option_type = match row.l.as_str() {
            "CE" => tickvault_common::types::OptionType::Call,
            "PE" => tickvault_common::types::OptionType::Put,
            _ => continue,
        };
        let class = InstrumentClass::from_master_field(&row.c);
        let (Some(segment), Some(expiry)) = (
            authorized_equity_index_option_segment(class, &row.x, &row.u),
            date_of_ymd(row.e),
        ) else {
            continue;
        };
        let trimmed_u = row.u.trim();
        if row.i == 0 || trimmed_u.is_empty() {
            continue;
        }
        let underlying = match names.get(trimmed_u) {
            Some(name) => Arc::clone(name),
            None => {
                let name: Arc<str> = Arc::from(trimmed_u);
                names.insert(Arc::clone(&name));
                name
            }
        };
        out.insert(
            (row.i, segment.binary_code()),
            OptionLegIdentity {
                underlying,
                expiry,
                strike_paise: row.s,
                option_type,
            },
        );
    }
    out
}

/// Publishes the day's option names for the leg-P&L rows, replacing the
/// table before. Returns how many were published: 0 when nobody reads the
/// index (leg-P&L capture off), `today_ymd` is not a date, or `rows` names no
/// contract (the table before is then kept). O(rows), once per contract
/// attach, cold.
pub fn publish_leg_identities(rows: &[ContractRow], today_ymd: u32) -> usize {
    if Arc::strong_count(&SHARED) < 2 {
        return 0;
    }
    publish_into(&SHARED, rows, today_ymd)
}

fn publish_into(index: &SharedLegIdentityIndex, rows: &[ContractRow], today_ymd: u32) -> usize {
    let Some(day) = date_of_ymd(today_ymd) else {
        return 0;
    };
    let map = leg_identities_from(rows);
    let published = map.len();
    if published > 0 {
        index.store(Some(Arc::new((day, map))));
    }
    published
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_shared_leg_identity_index_starts_empty() {
        // Pre-publish the consumer must see None so it persists a counted
        // sentinel rather than a wrong label.
        let idx = new_shared_leg_identity_index();
        assert!(idx.load().is_none(), "a fresh handle must be un-published");
    }

    #[test]
    fn test_leg_identity_index_lookup_round_trips() {
        let day = NaiveDate::from_ymd_opt(2026, 8, 21).expect("valid date");
        let mut map = LegIdentityIndex::new();
        map.insert(
            (12_345_u64, 2_u8),
            OptionLegIdentity {
                underlying: "NIFTY".into(),
                expiry: day,
                strike_paise: 2_500_000,
                option_type: tickvault_common::types::OptionType::Call,
            },
        );
        let found = map.get(&(12_345_u64, 2_u8)).cloned().expect("present");
        assert_eq!(&*found.underlying, "NIFTY");
        assert_eq!(found.strike_paise, 2_500_000);
        assert!(
            !map.contains_key(&(12_345_u64, 8_u8)),
            "segment is part of the key"
        );
    }

    fn row(i: u64, l: &str, u: &str) -> ContractRow {
        ContractRow {
            i,
            x: "NSE".to_string(),
            c: "OPTSTK".to_string(),
            e: 20_261_229,
            s: 100_000,
            l: l.to_string(),
            u: u.to_string(),
            z: 250,
        }
    }

    #[test]
    fn test_publish_leg_identities_names_every_option_and_keeps_the_old_table_on_an_empty_file() {
        let idx = new_shared_leg_identity_index();
        let mut bse_sensex = row(4, "CE", "SENSEX");
        bse_sensex.x = "BSE".to_string();
        bse_sensex.c = "OPTIDX".to_string();
        let mut bse_bankex = row(6, "CE", "BANKEX");
        bse_bankex.x = "BSE".to_string();
        bse_bankex.c = "OPTIDX".to_string();
        let mut bse_sensex50 = row(7, "CE", "SENSEX50");
        bse_sensex50.x = "BSE".to_string();
        bse_sensex50.c = "OPTIDX".to_string();
        let mut bse_optstk = row(8, "CE", "SENSEX");
        bse_optstk.x = "BSE".to_string();
        let mut bad_expiry = row(5, "CE", "SBIN");
        bad_expiry.e = 20_261_399;
        let rows = [
            row(1, "CE", "SBIN"),
            row(2, "PE", "SBIN"),
            row(3, "", "SBIN"),
            row(0, "CE", "SBIN"),
            bse_sensex,
            bse_bankex,
            bse_sensex50,
            bse_optstk,
            bad_expiry,
        ];
        assert_eq!(publish_into(&idx, &rows, 20_261_224), 3);
        let held = idx.load_full().expect("published");
        assert_eq!(Some(held.0), NaiveDate::from_ymd_opt(2026, 12, 24));
        let ce = held.1.get(&(1, 2)).expect("the call");
        let pe = held.1.get(&(2, 2)).expect("the put");
        let sensex = held.1.get(&(4, 8)).expect("BSE SENSEX OPTIDX");
        assert_eq!(&*ce.underlying, "SBIN");
        assert_eq!(&*sensex.underlying, "SENSEX");
        assert_eq!(sensex.option_type.as_str(), "CE");
        for refused_id in [6_u64, 7, 8] {
            assert!(
                !held.1.contains_key(&(refused_id, 8)),
                "unauthorized BSE row {refused_id} must be refused"
            );
        }
        assert_eq!(Some(ce.expiry), NaiveDate::from_ymd_opt(2026, 12, 29));
        assert_eq!(ce.strike_paise, 100_000);
        assert_eq!(
            (ce.option_type.as_str(), pe.option_type.as_str()),
            ("CE", "PE")
        );
        assert!(
            Arc::ptr_eq(&ce.underlying, &pe.underlying),
            "one shared name"
        );
        assert_eq!(publish_into(&idx, &[], 20_261_225), 0);
        assert!(idx.load().is_some(), "an empty file wipes nothing");
        assert_eq!(publish_into(&idx, &rows, 0), 0, "not a date");
    }

    #[test]
    fn test_shared_leg_identity_index_is_the_one_publish_leg_identities_fills() {
        let reader = shared_leg_identity_index();
        assert_eq!(
            publish_leg_identities(&[row(9, "CE", "TCS")], 20_261_224),
            1
        );
        let held = reader.load_full().expect("published");
        assert_eq!(held.1.get(&(9, 2)).map(|l| &*l.underlying), Some("TCS"));
    }
}
