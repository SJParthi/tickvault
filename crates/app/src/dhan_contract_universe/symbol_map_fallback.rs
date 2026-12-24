//! Which `symbol -> (security_id, segment)` map the contract attach prices
//! stocks with when today's mapping artifact does not read.
//!
//! The mapping is the one daily file that needs niftyindices: its build is
//! refused when too many index lists fail or too many constituents do not
//! join. Until 2026-12-24 the attach had no other source, so such a morning
//! left it with no stock ids, no at-the-money price and no stock option all
//! day, although the contract file was on disk.
//!
//! In order:
//!
//! 1. today's mapping (the normal day, unchanged);
//! 2. today's F&O underlying list. Same instrument master as the contract
//!    file, and it holds every NSE_EQ underlying a stock option names, so its
//!    ids are today's own;
//! 3. the newest earlier day whose mapping or F&O list reads. NSE_EQ and index
//!    ids are stable from day to day (only derivative ids are re-issued), the
//!    assumption `dhan_live_universe` already subscribes on. It is still an
//!    assumption, so on this step alone a price outside the range of strikes
//!    today's contract file lists for that stock is refused: that stock gets
//!    no options rather than options around another instrument's price;
//! 4. nothing: the old outcome, still an error and still counted.
//!
//! Cold path: once per attach attempt. The normal day pays nothing new.

use std::collections::HashMap;
use std::sync::Arc;

use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::candle_contract_labels::{CandleContractLabels, candle_contract_labels};
use tickvault_storage::off_worker::off_worker;

use super::{
    CONTRACT_UNIVERSE_FAILED_COUNTER, ContractRow, parse_symbol_map, read_symbol_map_on_this_thread,
};
use crate::dhan_live_universe::earlier_ist_dates;
use crate::dhan_universe::{
    ARTIFACT_RETENTION_DAYS, fno_underlying_artifact_path, mapping_artifact_path,
};

/// `symbol -> (security_id, segment code)`, shared.
type SymbolMap = Arc<HashMap<String, (u64, u8)>>;

/// Where the attach's symbol map came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SymbolMapSource {
    /// Today's mapping artifact: the normal day.
    TodayMapping,
    /// Today's F&O underlying list.
    TodayFnoList,
    /// An earlier IST day's file (`YYYY-MM-DD`).
    EarlierDay(String),
    /// Nothing on disk reads.
    Unavailable,
}

/// The map to price stocks with today, and where it came from. Logs every
/// answer but the normal one. O(rows of the file read), at most
/// `2 * (1 + ARTIFACT_RETENTION_DAYS)` file probes, off the shared worker.
pub(super) fn resolve_symbol_map(date_ist: &str) -> (SymbolMap, SymbolMapSource) {
    let (map, source, today_err) =
        off_worker(|| choose(date_ist, read_symbol_map_on_this_thread, read_fno_list));
    let path = mapping_artifact_path(date_ist);
    let err = today_err.unwrap_or_default();
    match &source {
        SymbolMapSource::TodayMapping => {}
        SymbolMapSource::TodayFnoList => tracing::warn!(
            code = ErrorCode::WsGapConnectionState.code_str(),
            source = "symbol_map_from_today_fno_list",
            err,
            path = %path.display(),
            entries = map.len(),
            "contract universe: today's mapping does not read — pricing stocks from today's \
             F&O underlying list instead. Same instrument master, so every stock option can \
             still be selected."
        ),
        SymbolMapSource::EarlierDay(day) => tracing::warn!(
            code = ErrorCode::WsGapConnectionState.code_str(),
            source = "symbol_map_from_earlier_day",
            err,
            path = %path.display(),
            earlier_day = %day,
            entries = map.len(),
            "contract universe: neither today's mapping nor today's F&O underlying list reads \
             — pricing stocks from an earlier day's file. A stock new to F&O today, or priced \
             outside its own listed strikes, gets no options."
        ),
        SymbolMapSource::Unavailable => {
            tracing::error!(
                code = ErrorCode::WsGapConnectionState.code_str(),
                err,
                path = %path.display(),
                "contract universe: the symbol map is unreadable and no other list on disk \
                 can stand in, so at-the-money cannot be located for any stock. Index chains \
                 are unaffected."
            );
            // Counted here because an empty map would otherwise classify only
            // as `no_ladders`, which reads as "no stock priced yet" — a normal
            // pre-open state — rather than "the map itself is broken".
            metrics::counter!(CONTRACT_UNIVERSE_FAILED_COUNTER, "reason" => "symbol_map_unreadable")
                .increment(1);
        }
    }
    (map, source)
}

/// The choice behind [`resolve_symbol_map`], with both readers injected. The
/// last value is why today's mapping did not read.
fn choose(
    date_ist: &str,
    mut read_mapping: impl FnMut(&str) -> Result<SymbolMap, String>,
    mut read_fno: impl FnMut(&str) -> Result<SymbolMap, String>,
) -> (SymbolMap, SymbolMapSource, Option<String>) {
    let err = match read_mapping(date_ist) {
        Ok(map) => return (map, SymbolMapSource::TodayMapping, None),
        Err(err) => err,
    };
    if let Some(map) = read_fno(date_ist).ok().filter(names_a_stock) {
        return (map, SymbolMapSource::TodayFnoList, Some(err));
    }
    for day in earlier_ist_dates(date_ist, ARTIFACT_RETENTION_DAYS) {
        let found = read_mapping(&day)
            .ok()
            .filter(names_a_stock)
            .or_else(|| read_fno(&day).ok().filter(names_a_stock));
        if let Some(map) = found {
            return (map, SymbolMapSource::EarlierDay(day), Some(err));
        }
    }
    (Arc::default(), SymbolMapSource::Unavailable, Some(err))
}

/// Whether a map can price at least one stock; a file of indices alone cannot
/// stand in for the mapping.
fn names_a_stock(map: &SymbolMap) -> bool {
    let nse_eq = ExchangeSegment::NseEquity.binary_code();
    map.values().any(|&(id, seg)| id > 0 && seg == nse_eq)
}

/// Reads one day's F&O underlying list. The file has the mapping's shape.
fn read_fno_list(date_ist: &str) -> Result<SymbolMap, String> {
    let body = std::fs::read_to_string(fno_underlying_artifact_path(date_ist))
        .map_err(|e| e.to_string())?;
    parse_symbol_map(&body).map(Arc::new)
}

/// On an earlier day's map only, removes the price of every stock that trades
/// outside the strikes today's contract file lists for it. O(contract rows).
pub(super) fn refuse_unproven_prices(
    source: &SymbolMapSource,
    spot: &mut HashMap<String, i64>,
    contracts: &[ContractRow],
) {
    if !matches!(source, SymbolMapSource::EarlierDay(_)) {
        return;
    }
    let refused = drop_prices_outside_strikes(spot, contracts);
    if !refused.is_empty() {
        tracing::warn!(
            code = ErrorCode::WsGapConnectionState.code_str(),
            source = "symbol_map_earlier_day_price_refused",
            refused = refused.len(),
            stocks = ?refused.iter().take(20).collect::<Vec<_>>(),
            "contract universe: these stocks trade outside every strike today's contract file \
             lists for them, so the earlier day's id is not trusted — no options for them"
        );
    }
}

/// Removes, and returns sorted, the stocks priced below their lowest or above
/// their highest listed strike.
fn drop_prices_outside_strikes(
    spot: &mut HashMap<String, i64>,
    contracts: &[ContractRow],
) -> Vec<String> {
    let mut strikes: HashMap<&str, (i64, i64)> = HashMap::new();
    for row in contracts.iter().filter(|r| r.c == "OPTSTK" && r.s > 0) {
        let range = strikes.entry(row.u.as_str()).or_insert((row.s, row.s));
        range.0 = range.0.min(row.s);
        range.1 = range.1.max(row.s);
    }
    let mut refused = Vec::new();
    for (stock, (low, high)) in strikes {
        if spot.get(stock).is_some_and(|p| *p < low || *p > high) {
            spot.remove(stock);
            refused.push(stock.to_owned());
        }
    }
    refused.sort_unstable();
    refused
}

/// Adds the stock tickers today's contract file uses that today's mapping
/// does not know, from today's F&O underlying list (2026-12-24 audit).
///
/// The mapping names a stock as niftyindices prints it; the option rows name
/// it as Dhan's master does. After a ticker change the two can differ for a
/// day or more: the join by ISIN still succeeds, the stock itself ticks, and
/// every one of its options was silently left out for want of a price. The
/// F&O list is keyed on the master's own ticker, so it has the right id.
///
/// Only names the mapping lacks are added; none is replaced. On an ordinary
/// day nothing is missing, so no file is read and the map is returned as it
/// came. A stand-in map (no mapping today) is left alone. O(contract rows),
/// off the shared worker, once per attach attempt.
pub(super) fn add_master_tickers(
    source: &SymbolMapSource,
    symbols: SymbolMap,
    contracts: &[ContractRow],
    date_ist: &str,
) -> SymbolMap {
    if *source != SymbolMapSource::TodayMapping {
        return symbols;
    }
    let found = off_worker(|| {
        let missing = unknown_stock_tickers(&symbols, contracts);
        if missing.is_empty() {
            return Vec::new();
        }
        // No list on disk: these stocks stay without options, and the
        // `without_spot` count of the attach line shows it, as before.
        let Ok(fno) = read_fno_list(date_ist) else {
            return Vec::new();
        };
        missing
            .into_iter()
            .filter_map(|ticker| fno.get(ticker).map(|key| (ticker.to_owned(), *key)))
            .collect::<Vec<_>>()
    });
    if found.is_empty() {
        return symbols;
    }
    tracing::warn!(
        code = ErrorCode::WsGapConnectionState.code_str(),
        source = "symbol_map_ticker_added",
        added = found.len(),
        stocks = ?found.iter().take(20).map(|(t, _)| t).collect::<Vec<_>>(),
        "contract universe: these F&O stocks have a different ticker in Dhan's master than on \
         the NSE index lists (a renamed company, usually) — priced by Dhan's ticker, so their \
         options are selected as usual"
    );
    let mut merged = (*symbols).clone();
    merged.extend(found);
    Arc::new(merged)
}

/// The spot instrument of each stock option's underlying, exactly as the
/// contract attach of `date_ist` finds it: the map of [`resolve_symbol_map`]
/// with Dhan's own tickers added. For a reader that must name the same stocks
/// the attach subscribes. Cold: two or three cached file reads and one pass
/// over the contract rows.
pub(crate) fn attached_stock_symbols(date_ist: &str, contracts: &[ContractRow]) -> SymbolMap {
    let (mapped, source) = resolve_symbol_map(date_ist);
    add_master_tickers(&source, mapped, contracts, date_ist)
}

/// The underlyings of today's NSE stock options that `symbols` has no entry
/// for, sorted and distinct. O(contract rows).
fn unknown_stock_tickers<'a>(
    symbols: &HashMap<String, (u64, u8)>,
    contracts: &'a [ContractRow],
) -> std::collections::BTreeSet<&'a str> {
    contracts
        .iter()
        .filter(|r| r.c == "OPTSTK" && r.x == "NSE" && !r.u.is_empty())
        .map(|r| r.u.as_str())
        .filter(|ticker| !symbols.contains_key(*ticker))
        .collect()
}

/// The spot and index names already published, to keep when the map is a
/// stand-in: the F&O list names about 200 stocks, and the attach REPLACES the
/// whole table, so the other spots would lose the names the boot gave them.
/// Empty on a normal day. O(names held).
pub(super) fn carried_spot_labels(source: &SymbolMapSource) -> CandleContractLabels {
    if *source == SymbolMapSource::TodayMapping {
        return CandleContractLabels::default();
    }
    off_worker(|| spot_names_only(&candle_contract_labels()))
}

/// The entries of `held` on a spot segment (the three `spot_labels_from`
/// names). A derivative id is never carried.
fn spot_names_only(held: &CandleContractLabels) -> CandleContractLabels {
    held.iter()
        .filter(|((_, segment), _)| matches!(*segment, "IDX_I" | "NSE_EQ" | "BSE_EQ"))
        .map(|(key, name)| (*key, Arc::clone(name)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{read_symbol_map, select_contract_universe, spot_paise_by_symbol};
    use super::*;
    use tickvault_core::instrument::master_csv::{InstrumentClass, MasterRow, OptionLeg};

    const TODAY: &str = "2026-12-24";

    fn map(rows: &[(&str, u64, u8)]) -> SymbolMap {
        Arc::new(
            rows.iter()
                .map(|(s, id, seg)| ((*s).to_owned(), (*id, *seg)))
                .collect(),
        )
    }

    fn missing(_: &str) -> Result<SymbolMap, String> {
        Err("missing".to_owned())
    }

    fn option(id: u64, underlying: &str, strike_paise: i64, leg: &str) -> ContractRow {
        ContractRow {
            i: id,
            x: "NSE".to_owned(),
            c: "OPTSTK".to_owned(),
            e: 20_970_530,
            s: strike_paise,
            l: leg.to_owned(),
            u: underlying.to_owned(),
            z: 250,
        }
    }

    fn ladder(first_id: u64, underlying: &str) -> Vec<ContractRow> {
        (0..11_u64)
            .flat_map(|n| {
                let strike = 100_000 + 2_000 * i64::try_from(n).unwrap();
                [
                    option(first_id + 2 * n, underlying, strike, "CE"),
                    option(first_id + 2 * n + 1, underlying, strike, "PE"),
                ]
            })
            .collect()
    }

    /// The reported fault, on the real files: niftyindices fails, so today's
    /// mapping is never written, but the rider already wrote the F&O
    /// underlying list from the instrument master. Before the fix the attach
    /// read only the mapping and selected no stock option.
    #[test]
    fn test_write_fno_underlying_set_keeps_stock_options_without_a_mapping() {
        // No other test uses this date or the week before it.
        let date = "2097-05-14";
        let equity = MasterRow {
            security_id: 2885,
            isin: "INE002A01018".to_owned(),
            symbol_name: "RELIANCE INDUSTRIES LTD".to_owned(),
            exch_id: "NSE".to_owned(),
            segment: "E".to_owned(),
            series: "EQ".to_owned(),
            class: InstrumentClass::Equity,
            expiry_ymd: 0,
            strike_paise: 0,
            option_leg: OptionLeg::None,
            underlying_symbol: "RELIANCE".to_owned(),
            lot_size: 1,
        };
        let contracts = ladder(50_000, "RELIANCE");
        let options: Vec<MasterRow> = contracts.iter().map(ContractRow::to_master_row).collect();
        let mut master = vec![equity];
        master.extend(options.iter().cloned());
        crate::dhan_universe::write_fno_underlying_set(date, &master);

        assert!(
            read_symbol_map(date).is_err(),
            "the mapping itself must be missing"
        );
        let (symbols, source) = resolve_symbol_map(date);
        let _ = std::fs::remove_file(fno_underlying_artifact_path(date));

        assert_eq!(source, SymbolMapSource::TodayFnoList);
        let prices = HashMap::from([((2885_u64, 1_u8), 110_000_i64)]);
        let spot = spot_paise_by_symbol(&symbols, &prices);
        let selection = select_contract_universe(&options, &spot, 20_970_514, 5_000);
        assert!(selection.stock_options > 0, "{selection:?}");
        assert_eq!(selection.underlyings_without_spot, 0);
    }

    /// Regression (2026-12-24 audit): a renamed F&O company. The option rows
    /// carry the new ticker, the mapping still carries the one niftyindices
    /// prints, so the stock had no price and none of its options were
    /// selected. The master's own F&O list knows the new ticker.
    #[test]
    fn test_add_master_tickers_prices_a_renamed_stock_by_dhans_ticker() {
        // No other test uses this date or the week before it.
        let date = "2097-06-18";
        let path = fno_underlying_artifact_path(date);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"count":1,"mappings":[{"index_name":"F","symbol":"NEWNAME","isin":"I",
                "security_id":2885,"exchange_segment":1}]}"#,
        )
        .unwrap();
        let mut contracts = ladder(50_000, "NEWNAME");
        contracts.extend(ladder(60_000, "SBIN"));
        let mapping = map(&[("OLDNAME", 2885, 1), ("SBIN", 3045, 1)]);

        assert_eq!(
            unknown_stock_tickers(&mapping, &contracts),
            std::collections::BTreeSet::from(["NEWNAME"])
        );
        let today = SymbolMapSource::TodayMapping;
        let got = add_master_tickers(&today, Arc::clone(&mapping), &contracts, date);
        let stand_in = add_master_tickers(
            &SymbolMapSource::TodayFnoList,
            Arc::clone(&mapping),
            &contracts,
            date,
        );
        let ordinary = ladder(60_000, "SBIN");
        let same = add_master_tickers(&today, Arc::clone(&mapping), &ordinary, date);
        let _ = std::fs::remove_file(&path);
        let no_list = add_master_tickers(&today, Arc::clone(&mapping), &contracts, date);

        assert_eq!(got.get("NEWNAME"), Some(&(2885, 1)));
        assert_eq!(got.get("OLDNAME"), Some(&(2885, 1)), "nothing is replaced");
        assert_eq!(got.get("SBIN"), Some(&(3045, 1)));
        assert!(Arc::ptr_eq(&stand_in, &mapping));
        assert!(
            Arc::ptr_eq(&same, &mapping),
            "an ordinary day changes nothing"
        );
        assert!(Arc::ptr_eq(&no_list, &mapping));

        let prices = HashMap::from([((2885_u64, 1_u8), 110_000_i64)]);
        let rows: Vec<MasterRow> = ladder(50_000, "NEWNAME")
            .iter()
            .map(ContractRow::to_master_row)
            .collect();
        let before = select_contract_universe(
            &rows,
            &spot_paise_by_symbol(&mapping, &prices),
            20_970_514,
            5_000,
        );
        let after = select_contract_universe(
            &rows,
            &spot_paise_by_symbol(&got, &prices),
            20_970_514,
            5_000,
        );
        assert_eq!(before.stock_options, 0, "the reported fault");
        assert!(after.stock_options > 0, "{after:?}");
    }

    /// A reader that asks which spot each stock option belongs to gets the
    /// attach's own answer, here from the F&O list because the mapping never
    /// came; with no file at all it gets no name.
    #[test]
    fn test_attached_stock_symbols_is_the_map_the_attach_uses() {
        // No other test uses this date or the week before it.
        let date = "2097-10-22";
        let contracts = ladder(50_000, "SBIN");
        assert!(attached_stock_symbols(date, &contracts).is_empty());
        let path = fno_underlying_artifact_path(date);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"count":1,"mappings":[{"index_name":"F","symbol":"SBIN","isin":"I",
                "security_id":3045,"exchange_segment":1}]}"#,
        )
        .unwrap();
        let got = attached_stock_symbols(date, &contracts);
        let (attach, source) = resolve_symbol_map(date);
        let _ = std::fs::remove_file(&path);
        assert_eq!(source, SymbolMapSource::TodayFnoList);
        assert_eq!(got, attach);
        assert_eq!(got.get("SBIN"), Some(&(3045, 1)));
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn choose_uses_todays_mapping_whenever_it_reads() {
        let (got, source, err) = choose(
            TODAY,
            |_| Ok(map(&[("SBIN", 3045, 1)])),
            |_| panic!("the F&O list must not be read on a normal day"),
        );
        assert_eq!(source, SymbolMapSource::TodayMapping);
        assert_eq!(got.get("SBIN"), Some(&(3045, 1)));
        assert!(err.is_none());
    }

    #[test]
    fn choose_prefers_todays_fno_list_to_an_earlier_mapping() {
        let (got, source, err) = choose(
            TODAY,
            |d| {
                if d == TODAY {
                    missing(d)
                } else {
                    Ok(map(&[("SBIN", 1, 1)]))
                }
            },
            |_| Ok(map(&[("SBIN", 3045, 1)])),
        );
        assert_eq!(source, SymbolMapSource::TodayFnoList);
        assert_eq!(got.get("SBIN"), Some(&(3045, 1)));
        assert_eq!(err.as_deref(), Some("missing"));
    }

    #[test]
    fn choose_takes_the_newest_earlier_day_that_names_a_stock() {
        // 23 Dec holds indices only and 22 Dec has the F&O list alone (its own
        // bad niftyindices morning); 21 Dec is complete but older.
        let (got, source, _) = choose(
            TODAY,
            |d| match d {
                "2026-12-23" => Ok(map(&[("NIFTY", 13, 0)])),
                "2026-12-21" => Ok(map(&[("SBIN", 1, 1)])),
                _ => missing(d),
            },
            |d| match d {
                TODAY => Ok(map(&[("NIFTY", 13, 0)])),
                "2026-12-22" => Ok(map(&[("SBIN", 3045, 1)])),
                _ => missing(d),
            },
        );
        assert_eq!(source, SymbolMapSource::EarlierDay("2026-12-22".to_owned()));
        assert_eq!(got.get("SBIN"), Some(&(3045, 1)));
    }

    #[test]
    fn choose_reports_unavailable_past_the_kept_days() {
        let (got, source, err) = choose(
            TODAY,
            |d| {
                if d == "2026-12-16" {
                    Ok(map(&[("SBIN", 3045, 1)]))
                } else {
                    missing(d)
                }
            },
            missing,
        );
        assert_eq!(source, SymbolMapSource::Unavailable);
        assert!(got.is_empty());
        assert!(err.is_some());
    }

    /// An earlier day's id that now belongs to something else must never
    /// centre a stock's options: its price is outside the stock's strikes.
    #[test]
    fn test_refuse_unproven_prices_only_judges_an_earlier_days_map() {
        let mut contracts = ladder(50_000, "RELIANCE");
        contracts.extend(ladder(60_000, "SBIN"));
        let spot = HashMap::from([
            ("RELIANCE".to_owned(), 110_000_i64),
            ("SBIN".to_owned(), 2_500_000_i64),
            ("NIFTY".to_owned(), 2_600_000_i64),
        ]);

        let mut today = spot.clone();
        refuse_unproven_prices(&SymbolMapSource::TodayFnoList, &mut today, &contracts);
        assert_eq!(today, spot, "today's own ids are never second-guessed");

        let mut earlier = spot.clone();
        let day = SymbolMapSource::EarlierDay("2026-12-23".to_owned());
        refuse_unproven_prices(&day, &mut earlier, &contracts);
        assert!(!earlier.contains_key("SBIN"));
        assert_eq!(earlier.get("RELIANCE"), Some(&110_000));
        assert_eq!(earlier.get("NIFTY"), Some(&2_600_000), "not a stock option");
    }

    #[test]
    fn drop_prices_outside_strikes_keeps_a_price_on_the_edge_strike() {
        let contracts = ladder(50_000, "RELIANCE");
        for (price, kept) in [
            (99_999, false),
            (100_000, true),
            (120_000, true),
            (120_001, false),
        ] {
            let mut spot = HashMap::from([("RELIANCE".to_owned(), price)]);
            let refused = drop_prices_outside_strikes(&mut spot, &contracts);
            assert_eq!(spot.contains_key("RELIANCE"), kept, "{price}");
            assert_eq!(refused.is_empty(), kept, "{price}");
        }
    }

    #[test]
    fn carried_spot_labels_keeps_spot_names_and_no_derivative() {
        assert!(carried_spot_labels(&SymbolMapSource::TodayMapping).is_empty());
        let held: CandleContractLabels = [
            ((13_i64, "IDX_I"), Arc::<str>::from("NIFTY")),
            ((2885, "NSE_EQ"), Arc::<str>::from("RELIANCE")),
            (
                (50_000, "NSE_FNO"),
                Arc::<str>::from("RELIANCE-30May2097-1000-CE"),
            ),
        ]
        .into_iter()
        .collect();
        let kept = spot_names_only(&held);
        assert_eq!(kept.len(), 2);
        assert!(!kept.contains_key(&(50_000, "NSE_FNO")));
    }
}
