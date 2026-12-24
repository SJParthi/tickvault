//! Reads one past day of one-minute candles back from the cold bucket, for
//! the strategy warm-up. READ ONLY: one listing per day and one GetObject per
//! stored copy.
//!
//! The archive keeps each day of `candles_1m` at
//! `questdb-partitions/candles_1m/<day>.csv.gz`. A day archived twice has a
//! second copy beside it (`.sha-<hash>.csv.gz`). That is normal when the day
//! was moved off a full disk during the session: the same rows, written in
//! another order. So every copy is read and the wanted rows are compared;
//! nothing in the listing says which copy is right, so a day whose copies
//! really differ is refused, never guessed.
//!
//! Cold, before the market opens. O(bytes of the day) to download, unzip and
//! read; only the wanted instruments' rows are kept in memory. Never call it
//! from a runtime worker: the unzip and parse are blocking.

use std::collections::HashSet;
use std::hash::BuildHasher;
use std::io::{BufRead, Read};
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use tickvault_common::types::ExchangeSegment;

use crate::partition_archive::{ARCHIVE_S3_PREFIX, canonical_archive_key};
use crate::raw_frame_fetch::reserve_new_file;
use crate::s3_cold::S3Cold;

/// The table the history comes from. Not named `*_TABLE`: this module owns no
/// table (candle retention comes from `emitted_candle_table_names`), and the
/// retention guard reads such a name as a new table with no decision.
pub const HISTORY_SOURCE: &str = "candles_1m";
/// Largest zipped day downloaded (measured days are 63 to 66 MB).
const MAX_ZIPPED_DAY_BYTES: u64 = 512 * 1024 * 1024;
/// Largest unzipped day read.
const MAX_UNZIPPED_DAY_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Most stored copies of one day that are read and compared.
const MAX_DAY_COPIES: usize = 4;
/// Longest CSV line accepted.
const MAX_LINE_BYTES: u64 = 64 * 1024;
/// The columns read, in the order [`parse_row`] takes them.
const COLUMNS: [&str; 10] = [
    "ts",
    "security_id",
    "segment",
    "feed",
    "open",
    "high",
    "low",
    "close",
    "volume",
    CONTRACT_COLUMN,
];
/// The contract's stored name. A day archived before candles had one is read
/// with no name ([`HistoryRow::contract`] = 0).
const CONTRACT_COLUMN: &str = "contract";

/// One stored one-minute candle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HistoryRow {
    /// Candle open, IST epoch seconds.
    pub open_ist_secs: i64,
    pub security_id: u64,
    /// Dhan segment code.
    pub segment: u8,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    /// Magnitude: the stored sign is the candle's direction.
    pub volume: u64,
    /// [`contract_tag`] of the stored contract name; 0 = none stored. An
    /// option's id can belong to another contract on an earlier day.
    pub contract: u64,
}

/// A contract name as one number, so a candle row stays small; 0 = no name.
/// Compare tags made in this process only. O(name).
#[must_use]
pub fn contract_tag(name: &str) -> u64 {
    use std::hash::Hasher;
    if name.is_empty() {
        return 0;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    h.write(name.as_bytes());
    h.finish().max(1)
}

/// The segment code of a stored segment name. O(1) (at most 9 compares).
#[must_use]
pub fn segment_code_of(name: &str) -> Option<u8> {
    (0..=8u8).find(|c| ExchangeSegment::from_byte(*c).is_some_and(|s| s.as_str() == name))
}

/// The stored copies of `day`, the main one first, from the bucket listing of
/// its prefix. Pure. O(keys).
///
/// # Errors
/// The main copy is missing, a file is not a copy of the whole day, or there
/// are more than [`MAX_DAY_COPIES`].
fn day_copies(day: NaiveDate, keys: &[(String, u64)]) -> Result<Vec<String>> {
    let canonical = canonical_archive_key(HISTORY_SOURCE, &day.format("%Y-%m-%d").to_string());
    let second = format!("{}.sha-", canonical.trim_end_matches(".csv.gz"));
    if !keys.iter().any(|(k, _)| *k == canonical) {
        bail!("{day} has no archived copy of {HISTORY_SOURCE}");
    }
    let mut copies = vec![canonical];
    for (key, _) in keys {
        if !key.ends_with(".csv.gz") || *key == copies[0] {
            continue;
        }
        if !key.starts_with(&second) {
            bail!("{key} is not a copy of the whole day {day}");
        }
        copies.push(key.clone());
    }
    if copies.len() > MAX_DAY_COPIES {
        bail!(
            "{day} has {} archived copies of {HISTORY_SOURCE}, more than {MAX_DAY_COPIES}",
            copies.len()
        );
    }
    Ok(copies)
}

/// `rows` of one more stored copy of `day`, in time order, when they equal the
/// rows of the copies before it. The order inside a copy says nothing.
/// O(rows log rows).
///
/// # Errors
/// A row differs, is missing or is extra.
fn agree_with(
    day: NaiveDate,
    before: Option<Vec<HistoryRow>>,
    mut rows: Vec<HistoryRow>,
) -> Result<Vec<HistoryRow>> {
    rows.sort_by_key(|r| (r.open_ist_secs, r.security_id, r.segment));
    if before.is_some_and(|b| b != rows) {
        bail!(
            "the archived copies of {HISTORY_SOURCE} for {day} hold different rows: not \
             guessing which is right"
        );
    }
    Ok(rows)
}

/// Splits one CSV record into the first cells of `fields` and returns how many
/// it has; the strings are reused from record to record. Quotes follow RFC
/// 4180. `None` when a quote is left open, which also catches a line break
/// inside a field. O(line).
fn split_record(line: &str, fields: &mut Vec<String>) -> Option<usize> {
    let mut at = 0usize;
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    if fields.is_empty() {
        fields.push(String::new());
    }
    fields[0].clear();
    while let Some(c) = chars.next() {
        let kept = match (quoted, c) {
            (true, '"') if chars.peek() == Some(&'"') => {
                let _second_quote = chars.next();
                c
            }
            (_, '"') => {
                quoted = !quoted;
                continue;
            }
            (false, ',') => {
                at += 1;
                match fields.get_mut(at) {
                    Some(f) => f.clear(),
                    None => fields.push(String::new()),
                }
                continue;
            }
            (_, other) => other,
        };
        fields[at].push(kept);
    }
    (!quoted).then_some(at + 1)
}

fn number(text: &str, name: &str) -> Result<f64> {
    text.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .with_context(|| format!("{name} is {text:?}, not a number"))
}

/// One wanted record to a candle. `cols` are the positions of [`COLUMNS`].
fn parse_row(
    fields: &[String],
    cols: &[usize; 10],
    security_id: u64,
    segment: u8,
) -> Result<HistoryRow> {
    let cell = |i: usize| fields.get(cols[i]).map_or("", String::as_str);
    let ts = chrono::DateTime::parse_from_rfc3339(cell(0))
        .with_context(|| format!("ts {:?}", cell(0)))?;
    Ok(HistoryRow {
        open_ist_secs: ts.timestamp(),
        security_id,
        segment,
        open: number(cell(4), "open")?,
        high: number(cell(5), "high")?,
        low: number(cell(6), "low")?,
        close: number(cell(7), "close")?,
        volume: cell(8)
            .parse::<i64>()
            .with_context(|| format!("volume {:?}", cell(8)))?
            .unsigned_abs(),
        contract: contract_tag(cell(9)),
    })
}

/// Reads the candles of `wanted` (`(security_id, segment code)`) from a day's
/// CSV. Rows of other instruments or feeds are skipped; a wanted row that
/// cannot be read refuses the whole day. O(bytes).
///
/// # Errors
/// A read failed, a column is missing, or a wanted row is malformed.
pub fn read_history_csv<R: BufRead, S: BuildHasher>(
    mut input: R,
    wanted: &HashSet<(u64, u8), S>,
) -> Result<Vec<HistoryRow>> {
    let mut line = String::new();
    let mut fields: Vec<String> = Vec::new();
    let mut at: Option<([usize; 10], usize)> = None;
    let mut out = Vec::new();
    let mut n: u64 = 0;
    loop {
        line.clear();
        let got = input
            .by_ref()
            .take(MAX_LINE_BYTES)
            .read_line(&mut line)
            .context("read candle csv")?;
        if got == 0 {
            break;
        }
        n = n.saturating_add(1);
        if !line.ends_with('\n') && line.len() as u64 >= MAX_LINE_BYTES {
            bail!("candle csv line {n} is longer than {MAX_LINE_BYTES} bytes");
        }
        let text = line.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            continue;
        }
        let Some(count) = split_record(text, &mut fields) else {
            bail!("candle csv line {n} has an open quote");
        };
        let Some((cols, width)) = at else {
            let mut cols = [0usize; 10];
            for (slot, name) in cols.iter_mut().zip(COLUMNS) {
                *slot = fields
                    .iter()
                    .position(|f| f == name)
                    // Past every field, so it reads as no name.
                    .or((name == CONTRACT_COLUMN).then_some(usize::MAX))
                    .with_context(|| format!("candle csv has no {name} column"))?;
            }
            at = Some((cols, count));
            continue;
        };
        if count != width {
            bail!("candle csv line {n} has {count} fields, the header has {width}");
        }
        let cell = |i: usize| fields.get(cols[i]).map_or("", String::as_str);
        if cell(3) != "dhan" {
            continue;
        }
        let (Ok(security_id), Some(segment)) = (cell(1).parse::<u64>(), segment_code_of(cell(2)))
        else {
            continue;
        };
        if !wanted.contains(&(security_id, segment)) {
            continue;
        }
        let row = parse_row(&fields, &cols, security_id, segment)
            .with_context(|| format!("candle csv line {n}, instrument {security_id}"))?;
        out.push(row);
    }
    if at.is_none() {
        bail!("candle csv is empty");
    }
    Ok(out)
}

/// Downloads `day`'s one-minute candles and keeps the wanted instruments. One
/// listing, then every stored copy one after the other ([`fetch_copy`]).
/// O(bytes); blocks while it unzips.
///
/// # Errors
/// No copy, copies whose wanted rows differ, a failed download, or an
/// unreadable file.
// TEST-EXEMPT: AWS SDK calls; the copy choice (`day_copies`), the comparison (`agree_with`) and the read (`read_history_csv`) are unit-tested.
pub async fn fetch_history_day<S: BuildHasher>(
    s3: &S3Cold,
    day: NaiveDate,
    wanted: &HashSet<(u64, u8), S>,
    staging: &Path,
) -> Result<Vec<HistoryRow>> {
    let name = day.format("%Y-%m-%d").to_string();
    let keys = s3
        .list_keys(&format!("{ARCHIVE_S3_PREFIX}/{HISTORY_SOURCE}/{name}"))
        .await?;
    let mut agreed = None;
    for key in day_copies(day, &keys)? {
        let rows = fetch_copy(s3, &key, &name, wanted, staging).await?;
        agreed = Some(agree_with(day, agreed, rows)?);
    }
    Ok(agreed.unwrap_or_default())
}

/// Downloads one stored copy, reads the wanted rows and removes the file. One
/// GetObject (length and, when stored, SHA-256 checked by [`S3Cold`]).
async fn fetch_copy<S: BuildHasher>(
    s3: &S3Cold,
    key: &str,
    name: &str,
    wanted: &HashSet<(u64, u8), S>,
    staging: &Path,
) -> Result<Vec<HistoryRow>> {
    std::fs::create_dir_all(staging).with_context(|| format!("create {}", staging.display()))?;
    // The clock is in the name too: a file a killed process left behind must
    // not refuse a later process that got the same id.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let gz = staging.join(format!(
        "{HISTORY_SOURCE}-{name}-{}-{stamp}.csv.gz",
        std::process::id()
    ));
    reserve_new_file(&gz)?;
    let guard = RemoveOnDrop(&gz);
    s3.get_to_path_capped(key, &gz, MAX_ZIPPED_DAY_BYTES)
        .await?;
    let file = std::fs::File::open(&gz).with_context(|| format!("open {}", gz.display()))?;
    let capped = flate2::read::MultiGzDecoder::new(std::io::BufReader::new(file))
        .take(MAX_UNZIPPED_DAY_BYTES);
    let mut reader = std::io::BufReader::with_capacity(1 << 20, capped);
    let rows = read_history_csv(&mut reader, wanted)?;
    if reader.get_ref().limit() == 0 {
        bail!("{key} unzips to more than {MAX_UNZIPPED_DAY_BYTES} bytes");
    }
    drop(guard);
    Ok(rows)
}

/// Removes the downloaded file however the read ends (a timeout that drops
/// the future included).
struct RemoveOnDrop<'a>(&'a Path);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(self.0) {
            tracing::warn!(error = %e, path = %self.0.display(), "history download not removed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const HEADER: &str = "\"ts\",\"open_latency\",\"feed\",\"segment\",\"security_id\",\"contract\",\"open\",\"high\",\"low\",\"close\",\"volume\"\r\n";

    fn wanted() -> HashSet<(u64, u8)> {
        HashSet::from([(2885, 1), (13, 0)])
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 24).unwrap()
    }

    #[test]
    fn test_segment_code_of_round_trips_every_segment() {
        for c in 0..=8u8 {
            if let Some(s) = ExchangeSegment::from_byte(c) {
                assert_eq!(segment_code_of(s.as_str()), Some(c));
            }
        }
        assert_eq!(segment_code_of("NSE"), None);
    }

    #[test]
    fn test_day_copies_lists_every_copy_and_refuses_what_is_not_one() {
        let key = |tail: &str| {
            (
                format!("questdb-partitions/candles_1m/2026-11-24{tail}"),
                1u64,
            )
        };
        let (main, second) = (key(".csv.gz"), key(".sha-ab.csv.gz"));
        assert_eq!(
            day_copies(day(), &[main.clone(), key(".txt")]).unwrap(),
            std::slice::from_ref(&main.0)
        );
        assert_eq!(
            day_copies(day(), &[second.clone(), main.clone()]).unwrap(),
            [main.0.clone(), second.0.clone()],
            "the main copy first"
        );
        assert!(day_copies(day(), &[]).is_err());
        assert!(day_copies(day(), &[second]).is_err(), "no main copy");
        assert!(day_copies(day(), &[main.clone(), key("T10.csv.gz")]).is_err());
        let mut many = vec![main];
        many.extend((0..MAX_DAY_COPIES).map(|n| key(&format!(".sha-{n}.csv.gz"))));
        assert!(day_copies(day(), &many).is_err());
    }

    /// Regression (2026-12-24): a day moved off a full disk in the session has
    /// a second copy with the same rows in another order. It was refused, which
    /// refused the whole warm-up; only a row that really differs does so now.
    #[test]
    fn test_regression_two_copies_of_the_same_rows_are_one_day() {
        let a = "\"2026-11-24T09:15:00.000000Z\",,\"dhan\",\"NSE_EQ\",2885,,10,11,9,10,5\r\n";
        let b = "\"2026-11-24T09:15:00.000000Z\",,\"dhan\",\"IDX_I\",13,,20,21,19,20,0\r\n";
        let c = "\"2026-11-24T09:16:00.000000Z\",,\"dhan\",\"NSE_EQ\",2885,,10,12,9,11,-7\r\n";
        let copy = |lines: &[&str]| {
            read_history_csv(format!("{HEADER}{}", lines.concat()).as_bytes(), &wanted()).unwrap()
        };
        let main = agree_with(day(), None, copy(&[b, a, c])).unwrap();
        assert_eq!(main.len(), 3);
        let both = agree_with(day(), Some(main.clone()), copy(&[c, a, b])).unwrap();
        assert_eq!(both, main, "the same rows, sorted");
        let changed = c.replace(",12,", ",13,");
        for other in [
            copy(&[b, a, changed.as_str()]),
            copy(&[b, a]),
            copy(&[b, a, c, c]),
        ] {
            assert!(agree_with(day(), Some(main.clone()), other).is_err());
        }
    }

    #[test]
    fn test_read_history_csv_keeps_wanted_rows_and_volume_magnitude() {
        let csv = format!(
            "{HEADER}\
             \"2026-11-24T09:15:00.000000Z\",\"1s, 2ms\",\"dhan\",\"NSE_EQ\",2885,\"RELI\"\"X\",10.5,11.0,10.0,10.75,-900\r\n\
             \"2026-11-24T09:15:00.000000Z\",,\"dhan\",\"NSE_FNO\",2885,,1,1,1,1,1\r\n\
             \"2026-11-24T09:15:00.000000Z\",,\"groww\",\"NSE_EQ\",2885,,1,1,1,1,1\r\n\
             \"2026-11-24T09:16:00.000000Z\",,\"dhan\",\"IDX_I\",13,,26000.0,26001.0,25999.0,26000.5,0"
        );
        let rows = read_history_csv(csv.as_bytes(), &wanted()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].security_id, rows[0].segment), (2885, 1));
        assert_eq!(rows[0].volume, 900);
        assert_eq!(rows[0].contract, contract_tag("RELI\"X"));
        assert_eq!(rows[1].contract, 0, "no name stored");
        assert_eq!(rows[0].open_ist_secs.rem_euclid(86_400), 33_300);
        assert_eq!((rows[1].security_id, rows[1].segment), (13, 0));
        assert_eq!(rows[1].open_ist_secs - rows[0].open_ist_secs, 60);
    }

    #[test]
    fn test_contract_tag_tells_names_apart_and_a_day_without_the_column_has_none() {
        let a = contract_tag("NIFTY-25Nov2026-24500-CE");
        assert_eq!(a, contract_tag("NIFTY-25Nov2026-24500-CE"));
        assert_ne!(a, contract_tag("NIFTY-25Nov2026-24500-PE"));
        assert!(a != 0 && contract_tag("") == 0);
        let old = "ts,security_id,segment,feed,open,high,low,close,volume\n\
                   2026-11-24T09:15:00.000000Z,2885,NSE_EQ,dhan,10,11,9,10,1\n";
        let rows = read_history_csv(old.as_bytes(), &wanted()).unwrap();
        assert_eq!((rows.len(), rows[0].contract), (1, 0));
    }

    #[test]
    fn test_read_history_csv_refuses_damage() {
        let row = "\"2026-11-24T09:15:00.000000Z\",,\"dhan\",\"NSE_EQ\",2885,,10,11,9,10,1\r\n";
        assert!(read_history_csv(format!("{HEADER}{row}").as_bytes(), &wanted()).is_ok());
        for bad in [
            String::new(),
            "ts,open\r\n".to_owned(),
            // Cut in the middle of a row.
            format!("{HEADER}{}", &row[..60]),
            format!("{HEADER}{}", row.replace(",11,", ",,")),
            format!("{HEADER}{}", row.replace(",11,", ",NaN,")),
            format!("{HEADER}{}", row.replace("2026-11-24T09", "yesterday")),
            format!("{HEADER}\"open quote,{row}"),
        ] {
            assert!(
                read_history_csv(bad.as_bytes(), &wanted()).is_err(),
                "{bad}"
            );
        }
    }

    proptest! {
        /// Any bytes: a value or an error, never a panic.
        #[test]
        fn proptest_read_history_csv_never_panics(body in proptest::collection::vec(any::<u8>(), 0..400)) {
            let mut all = HEADER.as_bytes().to_vec();
            all.extend(body);
            let _any = read_history_csv(all.as_slice(), &wanted());
        }

        /// Quoting any field and splitting it gives the field back.
        #[test]
        fn proptest_split_record_round_trips(cells in proptest::collection::vec("[ -~]{0,12}", 1..8)) {
            let line = cells
                .iter()
                .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(",");
            let mut out = Vec::new();
            // A longer record before it leaves nothing behind.
            prop_assert_eq!(split_record("a,b,c,d,e,f,g,h,i,j", &mut out), Some(10));
            prop_assert_eq!(split_record(&line, &mut out), Some(cells.len()));
            prop_assert_eq!(&out[..cells.len()], cells.as_slice());
        }
    }
}
