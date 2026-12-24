//! The rebuilt rows as files (owner Quote 68 step 5): `--raw-only
//! --export-csv <folder>` gives a table's rows back for a day QuestDB does not
//! hold.
//!
//! One `<folder>/<table>/<YYYY-MM-DDTHH>.csv.gz` per hour that has rows, with
//! the columns, the column order and the row order (the table's DEDUP key) of
//! the partition files under `questdb-partitions/<table>/`, so a reader of
//! those files reads these. Rows wait in a sorted buffer of about a minute of
//! the day, because the recording is in arrival order and the files are not.
//! O(rows log window).

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::raw_frame_fetch::NewGzFile;

use super::compare::{Cell, CheckedTable, Kind, MATCH_WINDOW_MICROS, Row};

/// How far behind the newest receipt a row is still waited for. Longer than
/// the comparison holds a stored row, whose timestamp is at most a couple of
/// seconds from the receipt.
pub const EXPORT_WINDOW_MICROS: i64 = 3 * MATCH_WINDOW_MICROS;

const MICROS_PER_HOUR: i64 = 3_600 * 1_000_000;

const TICK_HEADER: [&str; 21] = [
    "received_at",
    "ts",
    "contract",
    "feed",
    "segment",
    "security_id",
    "ltp",
    "open",
    "high",
    "low",
    "close",
    "volume",
    "oi",
    "oi_day_high",
    "oi_day_low",
    "avg_price",
    "last_trade_qty",
    "total_buy_qty",
    "total_sell_qty",
    "payload_hash",
    "capture_seq",
];
const BOOK_HEADER: [&str; 12] = [
    "feed",
    "contract",
    "segment",
    "depth_kind",
    "side",
    "security_id",
    "levels",
    "price",
    "quantity",
    "orders",
    "capture_seq",
    "ts",
];

/// The table's columns in the order its partition files have them. Pure.
fn header(table: CheckedTable) -> Vec<&'static str> {
    match table {
        CheckedTable::MarketDepthBook => BOOK_HEADER.to_vec(),
        CheckedTable::Ticks => TICK_HEADER.to_vec(),
        CheckedTable::TickQuotes => {
            let mut out = TICK_HEADER.to_vec();
            out.push("exchange_timestamp");
            out
        }
    }
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

/// An IST instant as the partition files write it.
fn time(micros: i64) -> Result<String> {
    let at = chrono::DateTime::from_timestamp_micros(micros)
        .with_context(|| format!("{micros} is not a time"))?;
    Ok(quoted(&at.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()))
}

fn cell_text(cell: &Cell, kind: Kind) -> Result<String> {
    Ok(match cell {
        Cell::Blank => String::new(),
        Cell::Num(bits) => format!("{:?}", f64::from_bits(*bits)),
        Cell::Int(micros) if kind == Kind::Time => time(*micros)?,
        Cell::Int(v) => v.to_string(),
        Cell::Text(t) => quoted(t),
        Cell::Array(slots) => {
            let slots: Vec<String> = slots
                .iter()
                .map(|bits| f64::from_bits(*bits))
                .map(|v| {
                    if v.is_nan() {
                        "null".to_owned()
                    } else {
                        format!("{v:?}")
                    }
                })
                .collect();
            quoted(&format!("[{}]", slots.join(",")))
        }
    })
}

fn segment_name(row: &Row) -> Result<&'static str> {
    ExchangeSegment::from_byte(row.key.segment)
        .map(|s| s.as_str())
        .with_context(|| format!("segment code {} has no name", row.key.segment))
}

/// One row as its partition file writes it, without the line end. O(line).
///
/// # Errors
/// A time or a segment code nothing can name.
pub fn line_of(table: CheckedTable, row: &Row) -> Result<String> {
    let mut out = String::new();
    for (i, name) in header(table).into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let text = match name {
            "ts" => time(row.key.ts_micros)?,
            "feed" => quoted("dhan"),
            "contract" => row.contract.as_deref().map(quoted).unwrap_or_default(),
            "segment" => quoted(segment_name(row)?),
            "security_id" => row.key.security_id.to_string(),
            "capture_seq" => row.key.capture_seq.to_string(),
            "side" => quoted(if row.key.side == b'b' { "bid" } else { "ask" }),
            name => {
                let (at, kind) = table
                    .columns()
                    .iter()
                    .enumerate()
                    .find(|(_, (n, _))| *n == name)
                    .map(|(at, (_, kind))| (at, *kind))
                    .with_context(|| format!("no value for column {name}"))?;
                let cell = row.cells.get(at).context("a row with a missing value")?;
                cell_text(cell, kind)?
            }
        };
        out.push_str(&text);
    }
    Ok(out)
}

/// The DEDUP key in its own order, less the constant feed. Text parts sort as
/// QuestDB sorts a symbol. The side is `ask` before `bid`.
type SortKey = (i64, i64, &'static str, Box<str>, u8, i64);

fn sort_key(table: CheckedTable, row: &Row) -> Result<SortKey> {
    let kind: Box<str> = match (table, row.cells.first()) {
        (CheckedTable::MarketDepthBook, Some(Cell::Text(kind))) => kind.clone(),
        _ => "".into(),
    };
    Ok((
        row.key.ts_micros,
        row.key.security_id,
        segment_name(row)?,
        kind,
        row.key.side,
        row.key.capture_seq,
    ))
}

/// Writes rows given in roughly time order as sorted hour files.
pub struct Exporter {
    table: CheckedTable,
    dir: PathBuf,
    waiting: BTreeMap<SortKey, String>,
    /// Rows older than this are already written.
    written_to: i64,
    /// The open hour and its file.
    open: Option<(i64, NewGzFile)>,
    pub rows: u64,
    pub files: u64,
    /// Rows that came after their place in the file was written: they are NOT
    /// in it, and the export is incomplete.
    pub late: u64,
}

impl Exporter {
    /// An export into `<dir>/<table>/`, which must not exist yet.
    ///
    /// # Errors
    /// The folder exists or cannot be created.
    pub fn new(table: CheckedTable, dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let dir = dir.join(table.name());
        std::fs::create_dir(&dir)
            .with_context(|| format!("create {} (refused if it already exists)", dir.display()))?;
        Ok(Self {
            table,
            dir,
            waiting: BTreeMap::new(),
            written_to: i64::MIN,
            open: None,
            rows: 0,
            files: 0,
            late: 0,
        })
    }

    /// Takes one row. O(log window).
    ///
    /// # Errors
    /// See [`line_of`].
    pub fn add(&mut self, row: &Row) -> Result<()> {
        if row.key.ts_micros < self.written_to {
            self.late += 1;
            return Ok(());
        }
        let line = line_of(self.table, row)?;
        self.waiting.insert(sort_key(self.table, row)?, line);
        Ok(())
    }

    /// Writes every waiting row stamped before `to`. O(rows written).
    ///
    /// # Errors
    /// A file could not be written.
    pub fn write_before(&mut self, to: i64) -> Result<()> {
        if to <= self.written_to {
            return Ok(());
        }
        self.written_to = to;
        while let Some(entry) = self.waiting.first_entry() {
            let ts = entry.key().0;
            if ts >= to {
                break;
            }
            let line = entry.remove();
            let hour = ts.div_euclid(MICROS_PER_HOUR);
            if self.open.as_ref().is_none_or(|(open, _)| *open != hour) {
                self.close()?;
                self.open = Some((hour, self.start_hour(hour)?));
                self.files += 1;
            }
            if let Some((_, file)) = self.open.as_mut() {
                file.write_all(line.as_bytes())?;
                file.write_all(b"\r\n")?;
                self.rows += 1;
            }
        }
        Ok(())
    }

    fn start_hour(&self, hour: i64) -> Result<NewGzFile> {
        let at = chrono::DateTime::from_timestamp_micros(hour * MICROS_PER_HOUR)
            .context("an hour out of range")?;
        let name = format!("{}.csv.gz", at.format("%Y-%m-%dT%H"));
        let mut file = NewGzFile::create(&self.dir.join(name))?;
        let columns: Vec<String> = header(self.table).into_iter().map(quoted).collect();
        file.write_all(columns.join(",").as_bytes())?;
        file.write_all(b"\r\n")?;
        Ok(file)
    }

    fn close(&mut self) -> Result<()> {
        match self.open.take() {
            Some((_, file)) => file.finish().context("finish an hour file"),
            None => Ok(()),
        }
    }

    /// Writes what is left and closes the last file.
    ///
    /// # Errors
    /// A file could not be written.
    pub fn finish(&mut self) -> Result<()> {
        self.write_before(i64::MAX)?;
        ensure!(self.waiting.is_empty(), "rows were left unwritten");
        self.close()
    }
}

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;
