//! NSE's daily F&O contract file, and which of our contracts it covers.
//!
//! `NSE_FO_contract_DDMMYYYY.csv.gz` of one session holds the NEXT session's
//! lowest price, highest price and price step of every contract (brutex
//! `f7.rs` and its test `v34i_f7_opr_file_is_next_session_and_columns`: the
//! session of 2026-11-11 reads the file of 09112026). Columns are found by
//! name. Prices and strikes are paise; the expiry is seconds from 1980-01-01.
//!
//! Where this differs from brutex's `parse_contract_file`: every option row
//! that cannot be used is counted, a file with too many of them is refused,
//! and a contract listed twice with different prices is dropped.
//!
//! Pure. O(rows), once a day, off the price path.

use std::collections::{BTreeSet, HashMap};

use chrono::{Days, NaiveDate};
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::brutex_host::price_limits::ContractBand;

use super::Key;
use crate::dhan_contract_universe::ContractRow;

/// Unusable option rows a whole file may carry: one in a thousand, the
/// tolerance the instrument master already uses.
const BAD_ROWS_ONE_IN: usize = 1_000;
/// Names kept for the log.
const NAMED: usize = 10;
const SECS_PER_DAY: i64 = 86_400;

/// `(expiry YYYYMMDD, strike paise, is a call)`.
type Leg = (u32, i64, bool);

/// The option rows of one file.
#[derive(Debug, Default)]
pub struct NseBandFile {
    /// Exchange symbol, then leg. `None` = listed twice with different prices.
    by_symbol: HashMap<String, HashMap<Leg, Option<ContractBand>>>,
    /// Option rows read.
    pub options: usize,
    /// Option rows that could not be used.
    pub skipped: usize,
}

/// The file name NSE gives the session of `day`.
#[must_use]
pub fn nse_file_name(day: NaiveDate) -> String {
    format!("NSE_FO_contract_{}.csv.gz", day.format("%d%m%Y"))
}

/// `YYYYMMDD` of an instant in NSE's 1980 clock. `None` outside the years a
/// contract can have.
fn expiry_ymd(secs: i64) -> Option<u32> {
    let days = u64::try_from(secs.div_euclid(SECS_PER_DAY)).ok()?;
    let date = NaiveDate::from_ymd_opt(1980, 1, 1)?.checked_add_days(Days::new(days))?;
    let ymd: u32 = date.format("%Y%m%d").to_string().parse().ok()?;
    (20_000_101..=29_991_231).contains(&ymd).then_some(ymd)
}

/// Reads the option rows.
///
/// # Errors
/// A column is missing, there is no option row, or more than one in
/// [`BAD_ROWS_ONE_IN`] of them cannot be used (a cut-short or changed file).
pub fn parse_nse_contract_file(text: &str) -> Result<NseBandFile, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    let header: Vec<&str> = lines
        .next()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .collect();
    let col = |name: &str| {
        header
            .iter()
            .position(|h| *h == name)
            .ok_or_else(|| format!("no column {name}: not NSE's contract file"))
    };
    let (symbol, expiry, strike) = (col("TckrSymb")?, col("XpryDt")?, col("StrkPric")?);
    let (side, low, high) = (col("OptnTp")?, col("MinPric")?, col("MaxPric")?);
    let step = col("BidIntrvl")?;

    let mut file = NseBandFile::default();
    let mut fields: Vec<&str> = Vec::with_capacity(header.len());
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        fields.clear();
        fields.extend(line.split(',').map(str::trim));
        if fields.len() != header.len() {
            // Which kind of row it was cannot be told, so it counts against
            // the file.
            file.options += 1;
            file.skipped += 1;
            continue;
        }
        let is_call = match fields[side] {
            "CE" => true,
            "PE" => false,
            _ => continue,
        };
        file.options += 1;
        let number = |i: usize| fields[i].parse::<i64>().ok();
        let (lo, hi) = (number(low), number(high));
        if lo.is_some() && lo == hi {
            // Zero width: it expired on the file's own day (brutex f7.rs), so
            // the next session never asks for it.
            continue;
        }
        let band = lo
            .zip(hi)
            .zip(number(step))
            .and_then(|((lo, hi), step)| ContractBand::checked(lo, hi, step));
        let leg = number(expiry)
            .and_then(expiry_ymd)
            .zip(number(strike).filter(|s| *s > 0))
            .filter(|_| !fields[symbol].is_empty())
            .map(|(expiry, strike)| (expiry, strike, is_call));
        let Some((leg, band)) = leg.zip(band) else {
            file.skipped += 1;
            continue;
        };
        let legs = match file.by_symbol.get_mut(fields[symbol]) {
            Some(legs) => legs,
            None => file.by_symbol.entry(fields[symbol].to_owned()).or_default(),
        };
        legs.entry(leg)
            .and_modify(|held| {
                if *held != Some(band) {
                    *held = None;
                }
            })
            .or_insert(Some(band));
    }
    if file.options == 0 {
        return Err("no option row".to_owned());
    }
    if file.skipped > file.options / BAD_ROWS_ONE_IN {
        return Err(format!(
            "{} of {} option rows cannot be used",
            file.skipped, file.options
        ));
    }
    Ok(file)
}

/// Our contracts with their bands.
#[derive(Debug, Default)]
pub struct MatchedBands {
    pub bands: HashMap<Key, ContractBand, ahash::RandomState>,
    /// Live NSE option contracts in Dhan's file of the day.
    pub wanted: usize,
    /// The first few with no usable band, and the underlyings they belong to.
    pub missing: Vec<String>,
    pub missing_underlyings: BTreeSet<String>,
}

/// Gives each live NSE option of Dhan's contract file its band, by underlying,
/// expiry, strike and side. Dhan can list one id on two contracts: when their
/// bands differ, the id gets none. O(rows).
#[must_use]
pub fn match_bands(file: &NseBandFile, rows: &[ContractRow], today_ymd: u32) -> MatchedBands {
    let mut out = MatchedBands::default();
    let mut unclear: Vec<Key> = Vec::new();
    for row in rows {
        let is_call = match row.l.as_str() {
            "CE" => true,
            "PE" => false,
            _ => continue,
        };
        if row.x != "NSE" || !matches!(row.c.as_str(), "OPTIDX" | "OPTSTK") || row.e < today_ymd {
            continue;
        }
        out.wanted += 1;
        let key: Key = (row.i, ExchangeSegment::NseFno);
        let band = file
            .by_symbol
            .get(row.u.trim())
            .and_then(|legs| legs.get(&(row.e, row.s, is_call)))
            .copied()
            .flatten();
        let Some(band) = band else {
            unclear.push(key);
            if out.missing.len() < NAMED {
                out.missing
                    .push(format!("{} {} {} {}", row.u, row.e, row.s, row.l));
            }
            if !out.missing_underlyings.contains(row.u.as_str()) {
                out.missing_underlyings.insert(row.u.clone());
            }
            continue;
        };
        if out.bands.insert(key, band).is_some_and(|old| old != band) {
            unclear.push(key);
        }
    }
    for key in &unclear {
        out.bands.remove(key);
    }
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use proptest::prelude::*;

    /// 2026-12-29 in NSE's clock, at 14:30 like the file's own stamps
    /// (1478701800 is 2026-11-09, brutex tests34i).
    const EXP: i64 = 1_478_701_800 + 50 * SECS_PER_DAY;

    pub(in crate::price_bands) fn contract(
        id: u64,
        under: &str,
        strike: i64,
        leg: &str,
    ) -> ContractRow {
        ContractRow {
            i: id,
            x: "NSE".to_owned(),
            c: "OPTSTK".to_owned(),
            e: 20_261_229,
            s: strike,
            l: leg.to_owned(),
            u: under.to_owned(),
            z: 500,
        }
    }

    pub(in crate::price_bands) fn file_text(
        rows: &[(&str, i64, &str, &str, &str, &str)],
    ) -> String {
        let mut t = String::from(
            "FinInstrmId,TckrSymb,XpryDt,StrkPric,OptnTp,MinPric,MaxPric,BidIntrvl,Rmks\n",
        );
        for (sym, strike, leg, lo, hi, tick) in rows {
            t.push_str(&format!("1,{sym},{EXP},{strike},{leg},{lo},{hi},{tick},\n"));
        }
        t
    }

    #[test]
    fn test_nse_file_name_is_the_exchange_name() {
        let d = NaiveDate::from_ymd_opt(2026, 11, 9).expect("day");
        assert_eq!(nse_file_name(d), "NSE_FO_contract_09112026.csv.gz");
    }

    #[test]
    fn test_expiry_ymd_reads_the_1980_clock() {
        assert_eq!(expiry_ymd(1_478_701_800), Some(20_261_109));
        assert_eq!(expiry_ymd(EXP), Some(20_261_229));
        for bad in [-1, 0, i64::MIN, i64::MAX] {
            assert_eq!(expiry_ymd(bad), None);
        }
    }

    #[test]
    fn test_parse_nse_contract_file_and_match_bands() {
        let text = file_text(&[
            ("RELIANCE", 130_000, "CE", "5", "2500", "5"),
            ("RELIANCE", 130_000, "PE", "1000", "9000", "5"),
            ("RELIANCE", 0, "XX", "100000", "160000", "10"),
            ("OLDCO", 100, "CE", "50", "50", "5"),
        ]);
        let f = parse_nse_contract_file(&text).expect("parses");
        assert_eq!((f.options, f.skipped), (3, 0), "a future is not an option");
        let mut rows = vec![
            contract(1, "RELIANCE", 130_000, "CE"),
            contract(2, "RELIANCE", 130_000, "PE"),
            contract(3, "RELIANCE", 131_000, "PE"),
            contract(4, "OLDCO", 100, "CE"),
        ];
        let mut other = contract(5, "RELIANCE", 130_000, "CE");
        other.x = "BSE".to_owned();
        rows.push(other);
        let mut gone = contract(6, "RELIANCE", 130_000, "CE");
        gone.e = 20_261_124;
        rows.push(gone);
        let m = match_bands(&f, &rows, 20_261_224);
        assert_eq!(m.wanted, 4);
        assert_eq!(m.bands.len(), 2);
        let band = m.bands[&(2, ExchangeSegment::NseFno)];
        assert_eq!((band.limits(), band.tick_paise()), ((1_000, 9_000), 5));
        assert_eq!(m.missing.len(), 2);
        assert!(m.missing_underlyings.contains("RELIANCE"));
    }

    #[test]
    fn test_match_bands_drops_an_id_on_two_contracts() {
        let f = parse_nse_contract_file(&file_text(&[
            ("A", 100, "CE", "5", "500", "5"),
            ("B", 100, "CE", "5", "900", "5"),
            ("C", 100, "CE", "5", "500", "5"),
        ]))
        .expect("parses");
        let two = |a: &str, b: &str| {
            let rows = [contract(7, a, 100, "CE"), contract(7, b, 100, "CE")];
            match_bands(&f, &rows, 1).bands.len()
        };
        assert_eq!(two("A", "B"), 0, "different bands: neither is used");
        assert_eq!(two("A", "C"), 1, "the same band either way");
        assert_eq!(two("A", "ZZ"), 0, "one of the two is unknown");
        assert_eq!(two("ZZ", "A"), 0, "whatever the order");
    }

    #[test]
    fn test_parse_nse_contract_file_refuses_wrong_and_damaged_files() {
        assert!(parse_nse_contract_file("").is_err());
        assert!(parse_nse_contract_file("<html>blocked</html>").is_err());
        let ok = ("A", 100, "CE", "5", "500", "5");
        assert!(parse_nse_contract_file(&file_text(&[])).is_err(), "no rows");
        for bad in [
            ("A", 100, "CE", "x", "500", "5"),
            ("A", 100, "CE", "0", "500", "5"),
            ("A", 100, "CE", "600", "500", "5"),
            ("A", 100, "CE", "5", "500", "0"),
            ("A", 0, "CE", "5", "500", "5"),
            ("", 100, "CE", "5", "500", "5"),
        ] {
            assert!(
                parse_nse_contract_file(&file_text(&[ok, bad])).is_err(),
                "{bad:?}: half the file"
            );
            let mut many = vec![ok; 1_500];
            many.push(bad);
            let f = parse_nse_contract_file(&file_text(&many)).expect("one bad row in 1,500");
            assert_eq!(f.skipped, 1);
        }
        let cut = format!("{}1,A,14787", file_text(&[ok]));
        assert!(parse_nse_contract_file(&cut).is_err(), "cut mid-row");
    }

    #[test]
    fn test_parse_nse_contract_file_same_contract_twice() {
        let row = |hi| ("A", 100, "CE", "5", hi, "5");
        let count = |a, b| {
            let f = parse_nse_contract_file(&file_text(&[row(a), row(b)])).expect("parses");
            match_bands(&f, &[contract(1, "A", 100, "CE")], 1)
                .bands
                .len()
        };
        assert_eq!(count("500", "500"), 1);
        assert_eq!(count("500", "505"), 0);
    }

    proptest! {
        #[test]
        fn proptest_parse_nse_contract_file_never_panics(text in "[ -~\n,]{0,400}") {
            let _ = parse_nse_contract_file(&text);
            let _ = parse_nse_contract_file(&(file_text(&[]) + &text));
        }
    }
}
