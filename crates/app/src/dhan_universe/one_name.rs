//! One name per stock in the day's index lists.
//!
//! Members are matched to the master by ISIN and each NSE list's own symbol is
//! kept. Around a ticker change one list can still carry the old symbol beside
//! another's new one, and the Stocks pages refuse a file that names one stock
//! twice (they went blank for the day). The master's ticker settles it.

use std::collections::HashMap;

use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::{MasterRow, ResolvedConstituent};

/// `(security_id, segment)` to the one name its rows get.
pub(super) type OneName = HashMap<(u64, ExchangeSegment), String>;

/// The stocks whose lists disagree on the symbol, or leave it blank, each with
/// the name to write: the master's ticker, else the first symbol given, else
/// the ISIN. Empty on an ordinary day. O(resolved), plus one pass over the
/// master when something disagrees; once per build, cold.
pub(super) fn names_that_disagree(
    resolved: &[ResolvedConstituent],
    master: &[MasterRow],
) -> OneName {
    let mut first: HashMap<(u64, ExchangeSegment), &str> = HashMap::new();
    let mut out = OneName::new();
    for row in resolved {
        let key = (row.security_id, row.exchange_segment);
        let held = *first.entry(key).or_insert(row.symbol.as_str());
        if held.is_empty() || held != row.symbol {
            out.entry(key).or_default();
        }
    }
    if out.is_empty() {
        return out;
    }
    // Only NSE cash-equity rows are joined, so the id alone finds the row.
    for row in master.iter().filter(|r| r.is_nse_cash_equity()) {
        if let Some(name) = out.get_mut(&(row.security_id, ExchangeSegment::NseEquity))
            && name.is_empty()
        {
            name.push_str(super::equity_ticker(row));
        }
    }
    for row in resolved {
        if let Some(name) = out.get_mut(&(row.security_id, row.exchange_segment))
            && name.is_empty()
        {
            name.push_str(&row.symbol);
        }
    }
    for row in resolved {
        let Some(name) = out.get_mut(&(row.security_id, row.exchange_segment)) else {
            continue;
        };
        if name.is_empty() {
            name.push_str(&row.isin);
        }
        if *name != row.symbol {
            tracing::warn!(
                security_id = row.security_id,
                list = %row.index_name,
                listed = %row.symbol,
                written = %name,
                "an index list names this stock differently from the others or not at all; one \
                 name is written for it"
            );
        }
    }
    out
}

/// The name to write for one member row. O(1).
pub(super) fn name_of<'a>(names: &'a OneName, row: &'a ResolvedConstituent) -> &'a str {
    names
        .get(&(row.security_id, row.exchange_segment))
        .map_or(row.symbol.as_str(), String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dhan_universe::{mapping_artifact_in, write_broad_mapping};
    use tickvault_core::instrument::master_csv::{
        Constituent, MIN_PLAUSIBLE_MASTER_ROWS, build_isin_index, join_constituents,
        parse_master_csv,
    };

    fn member(list: &str, symbol: &str, n: u64) -> Constituent {
        Constituent {
            index_name: list.to_owned(),
            symbol: symbol.to_owned(),
            isin: format!("INE{n:09}"),
        }
    }

    /// A master whose row `n` is id `n`, ticker `T<n>`.
    fn master() -> Vec<MasterRow> {
        let mut csv = String::from(
            "SECURITY_ID,ISIN,SYMBOL_NAME,EXCH_ID,SEGMENT,SERIES,INSTRUMENT,UNDERLYING_SYMBOL",
        );
        for n in 1..=MIN_PLAUSIBLE_MASTER_ROWS {
            csv.push_str(&format!("\n{n},INE{n:09},COMPANY {n},NSE,E,EQ,EQUITY,T{n}"));
        }
        parse_master_csv(&csv).expect("master")
    }

    /// Regression (2026-12-24): one stock under its old ticker in one NSE list
    /// and its new one in another, or blank in one, made the Stocks pages
    /// refuse the whole file.
    #[test]
    fn test_regression_the_mapping_names_every_stock_once() {
        let master = master();
        let index = build_isin_index(&master);
        let outcome = join_constituents(
            &[
                member("NIFTY 50", "OLDNAME", 1),
                member("NIFTY 500", "T1", 1),
                member("NIFTY 50", "", 2),
                member("NIFTY 500", "T2", 2),
                member("NIFTY 50", "LISTED3", 3),
                member("NIFTY 500", "LISTED3", 3),
            ],
            &index,
        );
        assert_eq!(outcome.resolved.len(), 6);
        let dir = std::env::temp_dir().join(format!("tv-one-name-{}", std::process::id()));
        let date = "2026-12-24";
        let now = chrono::Utc::now();
        drop(
            write_broad_mapping(&dir, date, &master, &index, &outcome, now, None).expect("written"),
        );
        let body = std::fs::read(mapping_artifact_in(&dir, date)).expect("read");
        let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
        let names: Vec<(u64, &str)> = json["mappings"]
            .as_array()
            .expect("mappings")
            .iter()
            .map(|m| {
                (
                    m["security_id"].as_u64().expect("id"),
                    m["symbol"].as_str().expect("symbol"),
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                (1, "T1"),
                (1, "T1"),
                (2, "T2"),
                (2, "T2"),
                // Its lists agree, so their name stays.
                (3, "LISTED3"),
                (3, "LISTED3"),
            ]
        );
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn test_names_that_disagree_without_a_master_row_use_a_list_name_then_the_isin() {
        let row = |list: &str, symbol: &str, id| ResolvedConstituent {
            index_name: list.to_owned(),
            symbol: symbol.to_owned(),
            isin: format!("ISIN{id}"),
            security_id: id,
            exchange_segment: ExchangeSegment::NseEquity,
            via_isin: true,
        };
        let rows = [
            row("A", "", 7),
            row("B", "SEVEN", 7),
            row("A", "", 8),
            row("A", "NINE", 9),
        ];
        let names = names_that_disagree(&rows, &[]);
        let named: Vec<&str> = rows.iter().map(|r| name_of(&names, r)).collect();
        assert_eq!(named, ["SEVEN", "SEVEN", "ISIN8", "NINE"]);
        assert_eq!(names.len(), 2, "a stock whose lists agree is left alone");
    }
}
