//! The stocks Dhan's daily master marks as under exchange surveillance
//! (`ASM_GSM_FLAG`: `N` no, `R` removed, `Y` yes;
//! `docs/dhan-ref/09-instrument-master.md`), saved the moment the master is
//! downloaded, because the master itself is not kept.
//!
//! One small file, overwritten each morning. Nothing new is downloaded. The
//! same pass answers an open question once a day: whether the master carries
//! `UPPER_LIMIT` and `LOWER_LIMIT` (Dhan's docs list them for its US file
//! only). They are reported, never used.
//!
//! O(rows) once a day.

use std::path::Path;

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::split_csv_line;
use tracing::{info, warn};

use super::{DATA_DIR, StockMarks};

const WATCH_FILE: &str = "stock-watch.json";

/// The saved answer of one day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StockWatchList {
    /// IST date, `YYYY-MM-DD`.
    pub date: String,
    /// NSE cash ids marked `Y`, or with a mark we do not know.
    pub security_ids: Vec<u64>,
    /// NSE cash ids marked `N` or `R`. A stock in neither list is not known.
    pub clear_ids: Vec<u64>,
    /// How many of those had a mark we do not know (blank included).
    pub unreadable: usize,
    /// NSE cash equities read.
    pub stocks: usize,
    /// The master's header names both price limits.
    pub has_limit_columns: bool,
}

/// Reads the marks out of the master's text.
///
/// # Errors
/// A needed column is missing, or there is no NSE cash equity.
pub fn stock_watch_from_master(csv: &str, date: &str) -> Result<StockWatchList, String> {
    let csv = csv.strip_prefix('\u{feff}').unwrap_or(csv);
    let mut lines = csv.lines();
    let mut fields: Vec<String> = Vec::new();
    split_csv_line(lines.next().unwrap_or(""), &mut fields);
    let header: Vec<String> = fields.iter().map(|f| f.trim().to_uppercase()).collect();
    let find = |name: &str| header.iter().position(|h| h == name);
    let col = |name: &str| find(name).ok_or_else(|| format!("no column {name}"));
    let (exchange, segment, series) = (col("EXCH_ID")?, col("SEGMENT")?, col("SERIES")?);
    let (id, mark) = (col("SECURITY_ID")?, col("ASM_GSM_FLAG")?);
    let mut out = StockWatchList {
        date: date.to_owned(),
        security_ids: Vec::new(),
        clear_ids: Vec::new(),
        unreadable: 0,
        stocks: 0,
        has_limit_columns: find("UPPER_LIMIT").is_some() && find("LOWER_LIMIT").is_some(),
    };
    for line in lines {
        // Only NSE lines are split: most of the file is another exchange.
        if !line.contains("NSE") {
            continue;
        }
        split_csv_line(line.trim_end_matches('\r'), &mut fields);
        let at = |i: usize| fields.get(i).map_or("", |f| f.trim());
        if at(exchange) != "NSE" || at(segment) != "E" || at(series) != "EQ" {
            continue;
        }
        let Ok(security_id) = at(id).parse::<u64>() else {
            continue;
        };
        out.stocks += 1;
        match at(mark) {
            "N" | "R" => out.clear_ids.push(security_id),
            "Y" => out.security_ids.push(security_id),
            _ => {
                out.unreadable += 1;
                out.security_ids.push(security_id);
            }
        }
    }
    if out.stocks == 0 {
        return Err("no NSE cash equity".to_owned());
    }
    Ok(out)
}

fn write_list(dir: &Path, list: &StockWatchList) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(WATCH_FILE);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(list)?)?;
    std::fs::rename(&tmp, &path).context("rename")
}

/// Called with the master's text right after its download. A failure costs
/// this list only, never the download: the stock check then refuses entries.
pub fn save_stock_watch(date: &str, master_csv: &str) {
    let saved = stock_watch_from_master(master_csv, date)
        .map_err(anyhow::Error::msg)
        .and_then(|list| write_list(Path::new(DATA_DIR), &list).map(|()| list));
    match saved {
        Ok(list) => info!(
            date,
            stocks = list.stocks,
            marked = list.security_ids.len(),
            unreadable = list.unreadable,
            has_limit_columns = list.has_limit_columns,
            "price bands: surveillance marks of the day saved"
        ),
        Err(e) => {
            // APPROVED: a small daily list, not market data; without it the stock check refuses new positions (it never guesses)
            warn!(
                date,
                error = %e,
                "price bands: surveillance marks could not be saved"
            );
        }
    }
}

/// The stocks of `date` and whether each is marked, or `None` when that day's
/// list is not there. An id in both lists reads as marked.
#[must_use]
pub fn read_stock_watch(dir: &Path, date: &str) -> Option<StockMarks> {
    let body = std::fs::read(dir.join(WATCH_FILE)).ok()?;
    let list: StockWatchList = serde_json::from_slice(&body).ok()?;
    (list.date == date).then(|| {
        let clear = list.clear_ids.into_iter().map(|id| (id, false));
        let marked = list.security_ids.into_iter().map(|id| (id, true));
        clear
            .chain(marked)
            .map(|(id, m)| ((id, ExchangeSegment::NseEquity), m))
            .collect()
    })
}

/// `(length, modified)` of the list, to see a new one. One `stat`.
pub(super) fn watch_stamp(dir: &Path) -> Option<super::job::FileStamp> {
    super::job::stamp_of(&dir.join(WATCH_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "EXCH_ID,SEGMENT,SECURITY_ID,SYMBOL_NAME,SERIES,ASM_GSM_FLAG";

    #[test]
    fn test_stock_watch_from_master_keeps_marked_and_unreadable() {
        let csv = format!(
            "{HEAD}\r\nNSE,E,1,\"A, LTD\",EQ,N\r\nNSE,E,2,B,EQ,Y\r\nNSE,E,3,C,EQ,\r\n\
             NSE,E,4,D,EQ,R\r\nNSE,E,5,E,BE,Y\r\nBSE,E,6,NSE HOLD,EQ,Y\r\nNSE,D,7,F,,Y\r\n"
        );
        let l = stock_watch_from_master(&csv, "2026-12-24").expect("reads");
        assert_eq!(l.security_ids, [2, 3]);
        assert_eq!(l.clear_ids, [1, 4], "BE series is in neither list");
        assert_eq!((l.stocks, l.unreadable), (4, 1));
        assert!(!l.has_limit_columns);
        let wide = format!("{HEAD},UPPER_LIMIT,LOWER_LIMIT\nNSE,E,1,A,EQ,N,1,1\n");
        assert!(
            stock_watch_from_master(&wide, "d")
                .expect("reads")
                .has_limit_columns
        );
    }

    #[test]
    fn test_stock_watch_from_master_refuses_a_file_it_cannot_read() {
        assert!(stock_watch_from_master("", "d").is_err());
        assert!(stock_watch_from_master(HEAD, "d").is_err(), "no stock");
        let no_mark = "EXCH_ID,SEGMENT,SECURITY_ID,SERIES\nNSE,E,1,EQ\n";
        assert!(stock_watch_from_master(no_mark, "d").is_err());
    }

    #[test]
    fn test_read_stock_watch_only_answers_for_its_own_day() {
        let dir = std::env::temp_dir().join(format!("tv-stock-watch-{}", std::process::id()));
        assert_eq!(read_stock_watch(&dir, "2026-12-24"), None);
        let list = StockWatchList {
            date: "2026-12-24".to_owned(),
            security_ids: vec![2],
            clear_ids: vec![2, 7],
            unreadable: 0,
            stocks: 4,
            has_limit_columns: false,
        };
        write_list(&dir, &list).expect("writes");
        assert_eq!(
            read_stock_watch(&dir, "2026-12-24"),
            Some(StockMarks::from_iter([
                ((2, ExchangeSegment::NseEquity), true),
                ((7, ExchangeSegment::NseEquity), false),
            ]))
        );
        assert_eq!(read_stock_watch(&dir, "2026-12-26"), None);
        assert!(watch_stamp(&dir).is_some());
        std::fs::write(dir.join(WATCH_FILE), b"{").expect("write");
        assert_eq!(read_stock_watch(&dir, "2026-12-24"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
