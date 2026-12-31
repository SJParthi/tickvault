//! The restore drill: can a saved day be read back? (24 Dec 2026)
//!
//! A backup nobody has opened is a hope. Once a month one old sealed day is
//! taken from the cold bucket: every file of its order-record seal
//! ([`super::order_records`]), plus one `candles_1m` and one `ticks` file its
//! daily export manifest names. Each file is
//!
//! 1. downloaded and compared with the recorded length, SHA-256 and row count
//!    (an order file also with the rows QuestDB still holds for that day), and
//! 2. only when the caller asks (`load`, off by default), its first
//!    [`SAMPLE_ROWS`] rows are inserted into a scratch table made from the
//!    live table's columns, read back out and compared field by field. The
//!    scratch table is dropped afterwards, whatever happened.
//!
//! Step 2 is what shows that the saved text still fits the types and columns
//! the database has now: a column that has left the live table since, or a
//! value a type refuses, fails the drill instead of a real recovery.
//!
//! ## Which copy counts
//!
//! For an order day: the files the highest-numbered `seal-<n>.json` names.
//! For market data: the file the manifest behind `_daily/<day>/DONE` names; for
//! a partition listed more than once, the latest `copied_at_ist`. Never a file
//! found by listing a folder.
//!
//! ## Honest limits
//!
//! * A sample, not the whole day: an order file of up to [`SAMPLE_ROWS`] rows
//!   is loaded whole, `ticks` and `candles_1m` are not. Nothing in this
//!   repository loads a full market day back.
//! * The compare is with the text QuestDB prints for the row it stored; two
//!   values QuestDB prints alike (a NULL and an empty text, if it does) count
//!   as equal.
//! * Only tables whose columns are texts, whole numbers, decimals, booleans or
//!   timestamps can be loaded; an array column (`market_depth_book`) is
//!   refused by name.
//!
//! ## The real thing
//!
//! [`OrderRecords::restore_order_day`] uses the same steps to put a lost day's
//! order rows back into their real tables, only for a day the operator named.
//!
//! ## Cost
//!
//! O(bytes of the files), offline, once a month after the close, one file on
//! disk at a time and at most [`SAMPLE_MAX_BYTES`] of it in memory.

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::NaiveDate;
use serde::Deserialize;

use super::daily_export::{done_key, export_order_by, export_space_ok};
use super::order_records::{ORDER_RECORD_TABLES, OrderRecords, SealedTable};
use super::{
    ArchiveOutcome, CsvRecordCounter, PARTITION_ARCHIVE_AUDIT_TABLE, PartitionArchiveAuditRow,
    now_ist_nanos, partition_range_bounds, remove_temp_file,
};
use crate::disk_health_watcher::{DiskHealthOutcome, probe_disk_free_bytes};
use crate::off_worker::off_worker;
use crate::s3_cold::{Sha256Writer, hex_encode};

/// Rows of a file the drill loads and compares.
const SAMPLE_ROWS: usize = 2_000;

/// Most sample text held in memory.
const SAMPLE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// How much of a file is kept in memory: the header and at most `rows`
/// records, at most `bytes` of text.
#[derive(Debug, Clone, Copy)]
struct Keep {
    rows: usize,
    bytes: usize,
}

/// A drill's sample.
const KEEP_SAMPLE: Keep = Keep {
    rows: SAMPLE_ROWS,
    bytes: SAMPLE_MAX_BYTES,
};

/// A whole order file, for [`OrderRecords::restore_order_day`]. A larger one
/// is refused there, never restored in part.
const KEEP_ORDER_FILE: Keep = Keep {
    rows: 100_000,
    bytes: 64 * 1024 * 1024,
};

/// Largest single file the drill downloads.
const DRILL_MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;

/// Largest manifest or DONE marker read.
const MANIFEST_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// The market-data tables of the drill (one file each).
const DRILL_MARKET_TABLES: [&str; 2] = ["candles_1m", "ticks"];

/// Scratch tables are named this plus the real table's name. Only the drill
/// creates or drops a table with this prefix.
const SCRATCH_PREFIX: &str = "restore_drill_";

/// The name the drill's own summary row carries in `partition_archive_audit`.
const DRILL_SUMMARY_NAME: &str = "restore_drill";

/// Longest `INSERT` sent, in bytes before URL encoding (which at most triples
/// it), so the request line stays inside QuestDB's default 64 KB header.
const INSERT_MAX_BYTES: usize = 16_000;

/// How often and how many times the loaded rows are counted while QuestDB
/// applies them.
const APPLY_POLL_SECS: u64 = 1;
const APPLY_MAX_POLLS: u32 = 60;

/// Bound on reading the loaded rows back out.
const READ_BACK_TIMEOUT_SECS: u64 = 120;

/// One file the drill opens.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DrillFile {
    table: String,
    /// The `YYYY-MM-DD` or `YYYY-MM-DDTHH` partition it holds.
    partition: String,
    order_by: String,
    key: String,
    rows: u64,
    gzip_bytes: u64,
    sha256_hex: String,
    /// Whether QuestDB's own rows of the partition must still agree.
    compare_with_database: bool,
}

/// What the drill found for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrillFileResult {
    pub table: String,
    pub key: String,
    pub rows_expected: u64,
    /// Rows read out of the downloaded file; 0 when it could not be read.
    pub rows_found: u64,
    /// Rows loaded into a scratch table and compared equal; `None` when the
    /// load was not asked for or did not finish.
    pub rows_loaded: Option<u64>,
    /// Why the file failed; `None` = it passed.
    pub problem: Option<String>,
}

/// One drill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrillReport {
    pub day: NaiveDate,
    /// Every file passed and at least one of them held a row.
    pub passed: bool,
    pub seconds: u64,
    pub files: Vec<DrillFileResult>,
}

/// One CSV field: an unquoted empty field is NULL, a quoted empty one is an
/// empty text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CsvCell {
    Null,
    Text(String),
}

/// Ends the field being read.
fn end_field(field: &mut Vec<u8>, quoted: &mut bool) -> Result<CsvCell> {
    let bytes = std::mem::take(field);
    let was_quoted = std::mem::take(quoted);
    if bytes.is_empty() && !was_quoted {
        return Ok(CsvCell::Null);
    }
    let text = String::from_utf8(bytes).context("a CSV field is not UTF-8")?;
    Ok(CsvCell::Text(text))
}

/// Parses CSV as QuestDB `/exp` writes it: fields with a comma, quote or line
/// break are quoted, a quote inside is doubled. O(bytes).
fn parse_records(bytes: &[u8]) -> Result<Vec<Vec<CsvCell>>> {
    let mut out = Vec::new();
    let mut row = Vec::new();
    let mut field: Vec<u8> = Vec::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        if in_quotes {
            if b != b'"' {
                field.push(b);
            } else if bytes.get(i) == Some(&b'"') {
                field.push(b'"');
                i += 1;
            } else {
                in_quotes = false;
            }
            continue;
        }
        match b {
            b'"' if field.is_empty() && !quoted => {
                quoted = true;
                in_quotes = true;
            }
            b'"' => anyhow::bail!("a stray quote in a CSV field"),
            b',' => row.push(end_field(&mut field, &mut quoted)?),
            b'\n' => {
                row.push(end_field(&mut field, &mut quoted)?);
                out.push(std::mem::take(&mut row));
            }
            b'\r' => {}
            other => field.push(other),
        }
    }
    anyhow::ensure!(!in_quotes, "the CSV ends inside a quoted field");
    if quoted || !field.is_empty() || !row.is_empty() {
        row.push(end_field(&mut field, &mut quoted)?);
        out.push(row);
    }
    Ok(out)
}

/// Keeps the header and the first `keep.rows` records of a CSV stream, cut at
/// a record end.
struct HeadSample {
    keep: Keep,
    bytes: Vec<u8>,
    in_quotes: bool,
    records: usize,
    last_record_end: usize,
    full: bool,
}

impl HeadSample {
    fn new(keep: Keep) -> Self {
        Self {
            keep,
            bytes: Vec::new(),
            in_quotes: false,
            records: 0,
            last_record_end: 0,
            full: false,
        }
    }

    /// Feeds one chunk. O(chunk), nothing once full.
    fn push(&mut self, chunk: &[u8]) {
        for &b in chunk {
            if self.full {
                return;
            }
            self.bytes.push(b);
            match b {
                b'"' => self.in_quotes = !self.in_quotes,
                b'\n' if !self.in_quotes => {
                    self.records += 1;
                    self.last_record_end = self.bytes.len();
                }
                _ => {}
            }
            self.full = self.records > self.keep.rows || self.bytes.len() >= self.keep.bytes;
        }
    }

    /// The whole records kept.
    fn finish(mut self) -> Vec<u8> {
        if self.full {
            self.bytes.truncate(self.last_record_end);
        }
        self.bytes
    }
}

/// A downloaded file that matched its record.
#[derive(Debug)]
struct OpenedFile {
    rows: u64,
    header: Vec<String>,
    sample: Vec<Vec<CsvCell>>,
}

/// Splits parsed records into a header of plain column names and the rows,
/// every row as wide as the header.
fn header_and_rows(mut records: Vec<Vec<CsvCell>>) -> Result<(Vec<String>, Vec<Vec<CsvCell>>)> {
    anyhow::ensure!(!records.is_empty(), "the file has no header");
    let rows = records.split_off(1);
    let mut header = Vec::new();
    for cell in records.pop().unwrap_or_default() {
        match cell {
            CsvCell::Text(name)
                if !name.is_empty()
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
            {
                header.push(name);
            }
            other => anyhow::bail!("not a column name: {other:?}"),
        }
    }
    anyhow::ensure!(
        rows.iter().all(|r| r.len() == header.len()),
        "a row is not as wide as the header"
    );
    Ok((header, rows))
}

/// Checks a downloaded file against its record and reads its sample. Two
/// passes over the file. Blocking, O(bytes).
fn open_file(path: &Path, want: &DrillFile, keep: Keep) -> Result<OpenedFile> {
    let mut raw = std::fs::File::open(path).context("open the downloaded file")?;
    let mut hashing = Sha256Writer::new(std::io::sink());
    let len = std::io::copy(&mut raw, &mut hashing).context("hash the downloaded file")?;
    hashing.flush().context("hash the downloaded file")?;
    let (_, digest) = hashing.finish();
    anyhow::ensure!(
        len == want.gzip_bytes && hex_encode(&digest) == want.sha256_hex,
        "the bytes are not the ones recorded ({len} bytes read, {} recorded)",
        want.gzip_bytes
    );
    let packed = std::fs::File::open(path).context("open the downloaded file")?;
    let mut decoder = flate2::read::GzDecoder::new(std::io::BufReader::new(packed));
    let mut counter = CsvRecordCounter::default();
    let mut sample = HeadSample::new(keep);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = decoder.read(&mut buf).context("unpack the file")?;
        if n == 0 {
            break;
        }
        counter.update(&buf[..n]);
        sample.push(&buf[..n]);
    }
    let rows = counter
        .records()
        .checked_sub(1)
        .context("the file is empty")?;
    anyhow::ensure!(
        rows == want.rows,
        "the file holds {rows} rows, {} are recorded",
        want.rows
    );
    let (header, sample) = header_and_rows(parse_records(&sample.finish())?)?;
    Ok(OpenedFile {
        rows,
        header,
        sample,
    })
}

/// One field as a SQL literal for a column of QuestDB type `ty`. A type or a
/// value this function does not know is an error, never a guess. Pure.
fn sql_literal(ty: &str, cell: &CsvCell) -> Result<String> {
    let CsvCell::Text(text) = cell else {
        return Ok("NULL".to_string());
    };
    match ty {
        "SYMBOL" | "STRING" | "VARCHAR" => Ok(format!("'{}'", text.replace('\'', "''"))),
        "TIMESTAMP" => {
            anyhow::ensure!(
                !text.is_empty()
                    && text
                        .bytes()
                        .all(|b| b.is_ascii_digit() || b"-:.TZ".contains(&b)),
                "not a timestamp: {text:?}"
            );
            Ok(format!("'{text}'"))
        }
        "LONG" | "INT" | "SHORT" | "BYTE" => {
            let n: i64 = text
                .parse()
                .with_context(|| format!("not a whole number: {text:?}"))?;
            Ok(n.to_string())
        }
        "DOUBLE" | "FLOAT" => {
            let n: f64 = text
                .parse()
                .with_context(|| format!("not a decimal: {text:?}"))?;
            anyhow::ensure!(n.is_finite(), "not a finite decimal: {text:?}");
            Ok(text.clone())
        }
        "BOOLEAN" => match text.as_str() {
            "true" | "false" => Ok(text.clone()),
            _ => anyhow::bail!("not a boolean: {text:?}"),
        },
        other => anyhow::bail!("a {other} column cannot be loaded by the drill"),
    }
}

/// `"a","b"`: the header as quoted column names. Pure.
fn quoted_columns(header: &[String]) -> String {
    header
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(",")
}

/// `INSERT` statements that carry `rows` into `scratch`, each at most
/// [`INSERT_MAX_BYTES`]. `types` is each header column's QuestDB type. A row
/// too long for one statement is an error. O(bytes).
fn insert_statements(
    scratch: &str,
    header: &[String],
    types: &[String],
    rows: &[Vec<CsvCell>],
) -> Result<Vec<String>> {
    let head = format!("INSERT INTO {scratch} ({}) VALUES ", quoted_columns(header));
    let mut out = Vec::new();
    let mut sql = head.clone();
    for row in rows {
        let values = row
            .iter()
            .zip(types)
            .map(|(cell, ty)| sql_literal(ty, cell))
            .collect::<Result<Vec<_>>>()?
            .join(",");
        anyhow::ensure!(
            head.len() + values.len() + 3 <= INSERT_MAX_BYTES,
            "a row of {} bytes is too long to load",
            values.len()
        );
        if sql.len() + values.len() + 3 > INSERT_MAX_BYTES {
            out.push(std::mem::replace(&mut sql, head.clone()));
        }
        if sql.len() > head.len() {
            sql.push(',');
        }
        sql.push('(');
        sql.push_str(&values);
        sql.push(')');
    }
    if sql.len() > head.len() {
        out.push(sql);
    }
    Ok(out)
}

/// The `dataset` rows of a QuestDB `/exec` answer.
fn dataset(json: &str) -> Result<Vec<serde_json::Value>> {
    let parsed: serde_json::Value =
        serde_json::from_str(json).context("QuestDB answered no JSON")?;
    parsed
        .get("dataset")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .context("QuestDB answered no dataset")
}

/// The QuestDB type of each `header` column, from a `table_columns()` answer
/// of `[name, type]` rows. A saved column the live table no longer has is an
/// error naming it. O(columns squared), at most a few dozen.
fn column_types(json: &str, header: &[String]) -> Result<Vec<String>> {
    let rows = dataset(json)?;
    header
        .iter()
        .map(|name| {
            rows.iter()
                .find(|r| r.get(0).and_then(serde_json::Value::as_str) == Some(name.as_str()))
                .and_then(|r| r.get(1).and_then(serde_json::Value::as_str))
                .map(str::to_ascii_uppercase)
                .with_context(|| format!("the saved column {name} is not in the live table"))
        })
        .collect()
}

/// The parts of a daily export manifest the drill reads.
#[derive(Deserialize)]
struct ManifestView {
    tables: Vec<ManifestTableView>,
}

#[derive(Deserialize)]
struct ManifestTableView {
    table: String,
    partitions: Vec<ManifestPartitionView>,
}

#[derive(Deserialize, Clone)]
struct ManifestPartitionView {
    partition: String,
    key: String,
    rows: u64,
    gzip_bytes: u64,
    sha256_hex: String,
    #[serde(default)]
    copied_at_ist: Option<String>,
}

#[derive(Deserialize)]
struct DoneView {
    manifest_key: String,
    manifest_sha256_hex: String,
}

/// The one file of `table` a drill opens: the smallest partition with rows,
/// and of a partition listed more than once its latest copy. Pure, O(files).
fn market_file(view: &ManifestView, table: &str) -> Result<DrillFile> {
    let order_by = export_order_by(table).context("not an exported table")?;
    let parts = view
        .tables
        .iter()
        .find(|t| t.table == table)
        .map(|t| t.partitions.as_slice())
        .unwrap_or_default();
    let newest = |p: &&ManifestPartitionView| {
        !parts
            .iter()
            .any(|q| q.partition == p.partition && q.copied_at_ist > p.copied_at_ist)
    };
    let part = parts
        .iter()
        .filter(newest)
        .filter(|p| p.rows > 0)
        .min_by_key(|p| p.gzip_bytes)
        .with_context(|| format!("the manifest names no {table} file with rows"))?;
    Ok(DrillFile {
        table: table.to_string(),
        partition: part.partition.clone(),
        order_by: order_by.to_string(),
        key: part.key.clone(),
        rows: part.rows,
        gzip_bytes: part.gzip_bytes,
        sha256_hex: part.sha256_hex.clone(),
        compare_with_database: false,
    })
}

/// The drill's view of one sealed order file. The table name goes into SQL, so
/// it must be one of [`ORDER_RECORD_TABLES`], whatever the seal says; the sort
/// key is taken from there too. Pure.
fn sealed_file(day: &str, sealed: &SealedTable) -> std::result::Result<DrillFile, String> {
    let (table, order_by) = ORDER_RECORD_TABLES
        .into_iter()
        .find(|(name, _)| *name == sealed.table)
        .ok_or_else(|| "the seal names a table that is no order table".to_string())?;
    Ok(DrillFile {
        table: table.to_string(),
        partition: day.to_string(),
        order_by: order_by.to_string(),
        key: sealed.key.clone(),
        rows: sealed.rows,
        gzip_bytes: sealed.gzip_bytes,
        sha256_hex: sealed.sha256_hex.clone(),
        compare_with_database: true,
    })
}

/// The verdict of a drill: nothing failed, and something was really read.
/// Pure, O(files).
fn drill_passed(files: &[DrillFileResult]) -> bool {
    files.iter().all(|f| f.problem.is_none()) && files.iter().any(|f| f.rows_found > 0)
}

/// The IST date in the first cell of a single-row timestamp answer
/// (`SELECT ts ... ORDER BY ts DESC LIMIT 1` or `max(ts)`). `Ok(None)` when
/// there is no row.
fn first_cell_date(json: &str) -> Result<Option<NaiveDate>> {
    let rows = dataset(json)?;
    match rows.first().and_then(|r| r.get(0)) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(ts)) => {
            let day = ts.get(..10).context("a timestamp too short")?;
            NaiveDate::parse_from_str(day, "%Y-%m-%d")
                .map(Some)
                .with_context(|| format!("not a timestamp: {ts:?}"))
        }
        Some(other) => anyhow::bail!("not a timestamp: {other}"),
    }
}

impl OrderRecords {
    /// The IST date of the last drill that passed; with `load`, of the last
    /// one that also loaded the rows into scratch tables.
    ///
    /// # Errors
    /// QuestDB could not be asked.
    pub async fn last_drill_pass(&self, load: bool) -> Result<Option<NaiveDate>> {
        let loaded = if load {
            " AND detail LIKE 'load=true%'"
        } else {
            ""
        };
        let body = self
            .exec(&format!(
                "SELECT ts FROM {PARTITION_ARCHIVE_AUDIT_TABLE} \
                 WHERE table_name = '{DRILL_SUMMARY_NAME}' AND outcome = '{}'{loaded} \
                 ORDER BY ts DESC LIMIT 1",
                ArchiveOutcome::RestoreDrillPassed.as_str()
            ))
            .await?;
        first_cell_date(&body)
    }

    /// Runs one drill on `day` and records it. `load` also loads a sample of
    /// each file into a scratch table (created and dropped here).
    /// `floor_for_total` is the free space the volume must keep.
    ///
    /// # Errors
    /// The day has no readable seal, or the caller's window closed first. A
    /// file that fails is not an error: it is in the report.
    pub async fn run_restore_drill(
        &mut self,
        day: NaiveDate,
        load: bool,
        floor_for_total: &(dyn Fn(u64) -> u64 + Send + Sync),
        keep_going: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<DrillReport> {
        let began = Instant::now();
        let (_, seal) = self
            .latest_seal(day)
            .await?
            .with_context(|| format!("{day} has no seal"))?;
        let mut wanted: Vec<std::result::Result<DrillFile, (String, String)>> = seal
            .tables
            .iter()
            .map(|t| sealed_file(&seal.day, t).map_err(|problem| (t.table.clone(), problem)))
            .collect();
        let manifest = self.market_manifest(day).await;
        for table in DRILL_MARKET_TABLES {
            let file = match &manifest {
                Ok(view) => market_file(view, table).map_err(|err| format!("{err:#}")),
                Err(err) => Err(format!("{err:#}")),
            };
            wanted.push(file.map_err(|problem| (table.to_string(), problem)));
        }
        let mut files = Vec::new();
        for want in wanted {
            anyhow::ensure!(keep_going(), "the window closed before the drill ended");
            files.push(match want {
                Ok(file) => self.drill_file(&file, load, floor_for_total).await,
                Err((table, problem)) => DrillFileResult {
                    table,
                    key: String::new(),
                    rows_expected: 0,
                    rows_found: 0,
                    rows_loaded: None,
                    problem: Some(problem),
                },
            });
        }
        let report = DrillReport {
            day,
            passed: drill_passed(&files),
            seconds: began.elapsed().as_secs(),
            files,
        };
        self.record_drill(&report, load).await;
        Ok(report)
    }

    /// One audit row per file, then the summary row
    /// ([`Self::last_drill_pass`] reads only that one).
    async fn record_drill(&mut self, report: &DrillReport, load: bool) {
        let ts = now_ist_nanos();
        let row = |name: &str, passed: bool, rows: u64, key: &str, detail: String| {
            PartitionArchiveAuditRow {
                ts_ist_nanos: ts,
                table_name: name.to_string(),
                partition_name: report.day.format("%Y-%m-%d").to_string(),
                outcome: if passed {
                    ArchiveOutcome::RestoreDrillPassed
                } else {
                    ArchiveOutcome::RestoreDrillFailed
                },
                rows_archived: i64::try_from(rows).unwrap_or(i64::MAX),
                csv_bytes: 0,
                gzip_bytes: 0,
                gzip_sha256: String::new(),
                s3_key: key.to_string(),
                detail,
            }
        };
        let mut rows: Vec<PartitionArchiveAuditRow> = report
            .files
            .iter()
            .map(|f| {
                row(
                    &f.table,
                    f.problem.is_none(),
                    f.rows_found,
                    &f.key,
                    format!(
                        "expected={} loaded={} {}",
                        f.rows_expected,
                        f.rows_loaded
                            .map_or_else(|| "no".to_string(), |n| n.to_string()),
                        f.problem.as_deref().unwrap_or("ok")
                    ),
                )
            })
            .collect();
        let read: u64 = report.files.iter().map(|f| f.rows_found).sum();
        rows.push(row(
            DRILL_SUMMARY_NAME,
            report.passed,
            read,
            "",
            format!("load={load} seconds={}", report.seconds),
        ));
        self.record(&rows).await;
    }

    /// The manifest behind `day`'s DONE marker, its SHA-256 checked.
    async fn market_manifest(&self, day: NaiveDate) -> Result<ManifestView> {
        let done = self
            .get_bytes(&done_key(day), MANIFEST_MAX_BYTES)
            .await
            .context("the day has no readable DONE marker of the daily export")?;
        let done: DoneView = serde_json::from_slice(&done).context("the DONE marker")?;
        let body = self
            .get_bytes(&done.manifest_key, MANIFEST_MAX_BYTES)
            .await?;
        let mut hashing = Sha256Writer::new(std::io::sink());
        hashing.write_all(&body).context("hash the manifest")?;
        let (_, digest) = hashing.finish();
        anyhow::ensure!(
            hex_encode(&digest) == done.manifest_sha256_hex,
            "{} is not the manifest its DONE marker names",
            done.manifest_key
        );
        serde_json::from_slice(&body).context("the manifest")
    }

    /// Checks one file; every failure ends in the result, never an error.
    async fn drill_file(
        &self,
        file: &DrillFile,
        load: bool,
        floor_for_total: &(dyn Fn(u64) -> u64 + Send + Sync),
    ) -> DrillFileResult {
        let mut result = DrillFileResult {
            table: file.table.clone(),
            key: file.key.clone(),
            rows_expected: file.rows,
            rows_found: 0,
            rows_loaded: None,
            problem: None,
        };
        let opened = match self.fetch(file, KEEP_SAMPLE, floor_for_total).await {
            Ok(opened) => opened,
            Err(err) => {
                result.problem = Some(format!("{err:#}"));
                return result;
            }
        };
        result.rows_found = opened.rows;
        if file.compare_with_database {
            result.problem = self.database_disagrees(file).await;
        }
        if load && result.problem.is_none() && !opened.sample.is_empty() {
            match self.load_and_compare(file, &opened).await {
                Ok(rows) => result.rows_loaded = Some(rows),
                Err(err) => result.problem = Some(format!("load: {err:#}")),
            }
        }
        result
    }

    /// Downloads and opens one file, then removes the download.
    async fn fetch(
        &self,
        file: &DrillFile,
        keep: Keep,
        floor_for_total: &(dyn Fn(u64) -> u64 + Send + Sync),
    ) -> Result<OpenedFile> {
        let probe = off_worker(|| {
            let folder = self.archiver.temp_dir.as_path();
            let at = if std::fs::create_dir_all(folder).is_ok() {
                folder
            } else {
                Path::new(".")
            };
            match probe_disk_free_bytes(at) {
                DiskHealthOutcome::Ok {
                    free_bytes,
                    total_bytes,
                } => Some((free_bytes, total_bytes)),
                DiskHealthOutcome::ProbeFailed { .. } => None,
            }
        });
        anyhow::ensure!(
            export_space_ok(probe, file.gzip_bytes, floor_for_total),
            "not enough free disk to download it"
        );
        let path = self.temp_path("drill");
        self.archiver
            .cold
            .get_to_path_capped(&file.key, &path, DRILL_MAX_FILE_BYTES)
            .await?;
        let opened = off_worker(|| open_file(&path, file, keep));
        remove_temp_file(&path);
        opened
    }

    /// Why QuestDB's own rows of the partition do not match the saved file;
    /// `None` when they do, or when QuestDB no longer holds the partition
    /// (it counts no row: archived after 90 days, or a new box).
    async fn database_disagrees(&self, file: &DrillFile) -> Option<String> {
        let (start, end) = partition_range_bounds(&file.partition)?;
        match self.archiver.recount_rows(&file.table, &start, &end).await {
            None => Some("QuestDB could not count its own rows".to_string()),
            Some(t) if t.rows == 0 || t.rows == file.rows => None,
            // A row that came after the seal, not a bad file.
            Some(t) if t.rows > file.rows => Some(format!(
                "QuestDB holds {} rows of that day, MORE than the {} in the saved file: the \
                 file reads back well but is old. List the day in restore_order_days to have \
                 it sealed again",
                t.rows, file.rows
            )),
            Some(t) => Some(format!(
                "QuestDB holds {} rows of that day, the saved file {}",
                t.rows, file.rows
            )),
        }
    }

    /// Loads the sample into a scratch table, reads it back and compares.
    /// The scratch table is dropped before and after, also on a failure.
    async fn load_and_compare(&self, file: &DrillFile, opened: &OpenedFile) -> Result<u64> {
        let scratch = format!("{SCRATCH_PREFIX}{}", file.table);
        let drop_sql = format!("DROP TABLE IF EXISTS {scratch}");
        self.exec(&drop_sql).await?;
        let compared = self.load_into(&scratch, file, opened).await;
        let dropped = self.exec(&drop_sql).await;
        let rows = compared?;
        dropped.context("the scratch table was not dropped")?;
        Ok(rows)
    }

    /// Creates, fills, reads back and compares `scratch`.
    async fn load_into(&self, scratch: &str, file: &DrillFile, opened: &OpenedFile) -> Result<u64> {
        let (table, order_by) = (&file.table, &file.order_by);
        self.exec(&format!(
            "CREATE TABLE {scratch} AS (SELECT * FROM {table} WHERE ts < '1970-01-01T00:00:00.000000Z') \
             TIMESTAMP(ts) PARTITION BY DAY WAL DEDUP UPSERT KEYS({order_by})"
        ))
        .await?;
        self.insert_rows(scratch, opened).await?;
        let want = u64::try_from(opened.sample.len()).unwrap_or(u64::MAX);
        let mut seen = 0;
        for poll in 0..APPLY_MAX_POLLS {
            if poll > 0 {
                tokio::time::sleep(Duration::from_secs(APPLY_POLL_SECS)).await;
            }
            seen = self.count_all(scratch).await?;
            if seen >= want {
                break;
            }
        }
        anyhow::ensure!(seen == want, "{want} rows sent, {seen} stored");
        let path = self.temp_path("drill-back");
        let sql = format!(
            "SELECT {} FROM {scratch} ORDER BY {order_by}",
            quoted_columns(&opened.header)
        );
        let deadline = Instant::now() + Duration::from_secs(READ_BACK_TIMEOUT_SECS);
        let exported = self
            .archiver
            .export_requests_csv(&[sql], Some(deadline), path)
            .await?;
        let text = off_worker(|| read_gzip(&exported.path));
        remove_temp_file(&exported.path);
        let (header, mut back) = header_and_rows(parse_records(&text?)?)?;
        anyhow::ensure!(header == opened.header, "the columns came back different");
        // An archive file made under disk pressure is not sorted: compare the
        // rows as a set.
        let mut sent = opened.sample.clone();
        sent.sort_unstable();
        back.sort_unstable();
        if let Some(i) = (0..sent.len()).find(|&i| back.get(i) != Some(&sent[i])) {
            anyhow::bail!(
                "row {i} came back different: saved {:?}, read {:?}",
                sent[i],
                back.get(i)
            );
        }
        Ok(want)
    }

    /// Inserts the rows kept in memory into `table`, typed by its own columns.
    async fn insert_rows(&self, table: &str, opened: &OpenedFile) -> Result<()> {
        let columns = self
            .exec(&format!(
                "SELECT \"column\", \"type\" FROM table_columns('{table}')"
            ))
            .await?;
        let types = column_types(&columns, &opened.header)?;
        for sql in insert_statements(table, &opened.header, &types, &opened.sample)? {
            self.exec(&sql).await?;
        }
        Ok(())
    }

    /// Puts the order rows of a sealed day back into QuestDB after a lost
    /// disk: every file of the day's current seal, whole, into its real
    /// table. Only ever called for a day the operator named
    /// (`[partition_retention] restore_order_days`). Safe to repeat: the
    /// tables' DEDUP keys make a second insert of a row the same row. A row
    /// QuestDB already holds under the same key takes the saved values.
    /// Returns the rows sent; the caller's next [`Self::seal_day`] proves
    /// them (same count and SHA-256 as the seal). O(rows).
    ///
    /// # Errors
    /// The day has no seal, a file does not match its record or is larger
    /// than [`KEEP_ORDER_FILE`], or QuestDB refused a row. Rows already sent
    /// stay.
    pub async fn restore_order_day(
        &self,
        day: NaiveDate,
        floor_for_total: &(dyn Fn(u64) -> u64 + Send + Sync),
    ) -> Result<u64> {
        let (_, seal) = self
            .latest_seal(day)
            .await?
            .with_context(|| format!("{day} has no seal"))?;
        // Every file is opened and checked before the first row is sent.
        let mut ready = Vec::new();
        for sealed in seal.tables.iter().filter(|t| t.rows > 0) {
            let file = sealed_file(&seal.day, sealed).map_err(anyhow::Error::msg)?;
            let opened = self
                .fetch(&file, KEEP_ORDER_FILE, floor_for_total)
                .await
                .with_context(|| file.key.clone())?;
            let kept = u64::try_from(opened.sample.len()).unwrap_or(u64::MAX);
            anyhow::ensure!(
                kept == file.rows,
                "{}: {} rows are too many to restore this way",
                file.table,
                file.rows
            );
            ready.push((file, opened));
        }
        let mut sent: u64 = 0;
        for (file, opened) in &ready {
            let pre_wal = self.archiver.fetch_wal_tables().await.with_context(|| {
                format!("{}: wal_tables() unreadable before restore", file.table)
            })?;
            let pre_verdict = super::wal_apply_verdict(&pre_wal, &file.table);
            anyhow::ensure!(
                !matches!(
                    pre_verdict,
                    super::WalApplyVerdict::Suspended | super::WalApplyVerdict::TxnUnreadable
                ),
                "{}: WAL is not healthy before restore ({})",
                file.table,
                pre_verdict.as_str()
            );
            self.insert_rows(&file.table, opened)
                .await
                .with_context(|| file.table.clone())?;
            let mut applied = false;
            for poll in 0..APPLY_MAX_POLLS {
                if poll > 0 {
                    tokio::time::sleep(Duration::from_secs(APPLY_POLL_SECS)).await;
                }
                let post_wal = self.archiver.fetch_wal_tables().await.with_context(|| {
                    format!("{}: wal_tables() unreadable after restore", file.table)
                })?;
                match super::wal_apply_verdict(&post_wal, &file.table) {
                    super::WalApplyVerdict::Applied => {
                        applied = true;
                        break;
                    }
                    super::WalApplyVerdict::Lagging { .. } => {}
                    other => anyhow::bail!(
                        "{}: WAL did not apply restored rows ({})",
                        file.table,
                        other.as_str()
                    ),
                }
            }
            anyhow::ensure!(
                applied,
                "{}: WAL did not finish applying restored rows within {}s",
                file.table,
                u64::from(APPLY_MAX_POLLS) * APPLY_POLL_SECS
            );
            sent = sent.saturating_add(file.rows);
        }
        Ok(sent)
    }

    /// `count()` of a whole scratch table.
    async fn count_all(&self, scratch: &str) -> Result<u64> {
        let body = self.exec(&format!("SELECT count() FROM {scratch}")).await?;
        dataset(&body)?
            .first()
            .and_then(|r| r.get(0))
            .and_then(serde_json::Value::as_u64)
            .context("QuestDB answered no count")
    }
}

/// The whole text of a small gzip file. Blocking, O(bytes).
fn read_gzip(path: &Path) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path).context("open the rows read back")?;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(std::io::BufReader::new(file))
        .read_to_end(&mut out)
        .context("unpack the rows read back")?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn text(s: &str) -> CsvCell {
        CsvCell::Text(s.to_string())
    }

    fn part(partition: &str, key: &str, bytes: u64, at: Option<&str>) -> ManifestPartitionView {
        ManifestPartitionView {
            partition: partition.to_string(),
            key: key.to_string(),
            rows: 5,
            gzip_bytes: bytes,
            sha256_hex: "a".to_string(),
            copied_at_ist: at.map(ToString::to_string),
        }
    }

    fn view(parts: Vec<ManifestPartitionView>) -> ManifestView {
        ManifestView {
            tables: vec![ManifestTableView {
                table: "ticks".to_string(),
                partitions: parts,
            }],
        }
    }

    #[test]
    fn parse_records_tells_null_from_an_empty_text() {
        let rows =
            parse_records(b"\"a\",\"b\",\"c\"\r\n,\"\",\"x, \"\"y\"\"\nz\"\r\n1,2,").expect("csv");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1], vec![CsvCell::Null, text(""), text("x, \"y\"\nz")]);
        assert_eq!(rows[2], vec![text("1"), text("2"), CsvCell::Null]);
        assert!(parse_records(b"").expect("empty").is_empty());
        assert!(parse_records(b"a\"b\n").is_err(), "stray quote");
        assert!(parse_records(b"\"open").is_err(), "cut inside a field");
        assert!(parse_records(b"\"\xff\"\n").is_err(), "not UTF-8");
    }

    #[test]
    fn header_and_rows_refuses_what_is_not_a_table() {
        assert!(header_and_rows(Vec::new()).is_err());
        assert!(header_and_rows(vec![vec![CsvCell::Null]]).is_err());
        assert!(header_and_rows(vec![vec![text("a\"; DROP")]]).is_err());
        assert!(header_and_rows(vec![vec![text("a")], vec![text("1"), text("2")]]).is_err());
        let (h, r) = header_and_rows(vec![vec![text("ts")], vec![text("1")]]).expect("ok");
        assert_eq!((h.len(), r.len()), (1, 1));
    }

    #[test]
    fn head_sample_stops_at_a_record_end() {
        let mut s = HeadSample::new(KEEP_SAMPLE);
        s.push(b"h\n");
        for _ in 0..SAMPLE_ROWS + 50 {
            s.push(b"\"a\nb\"\n");
        }
        let rows = parse_records(&s.finish()).expect("whole records");
        assert_eq!(rows.len(), SAMPLE_ROWS + 1, "header and the sample");
        let mut short = HeadSample::new(KEEP_SAMPLE);
        short.push(b"h\n1");
        assert_eq!(short.finish(), b"h\n1", "the last record may end the file");
    }

    #[test]
    fn sql_literal_knows_every_order_type_and_refuses_the_rest() {
        assert_eq!(sql_literal("LONG", &CsvCell::Null).expect("null"), "NULL");
        assert_eq!(sql_literal("SYMBOL", &text("o'x")).expect("s"), "'o''x'");
        assert_eq!(sql_literal("LONG", &text("-7")).expect("l"), "-7");
        assert_eq!(sql_literal("DOUBLE", &text("1.5E-7")).expect("d"), "1.5E-7");
        assert_eq!(sql_literal("BOOLEAN", &text("true")).expect("b"), "true");
        assert_eq!(
            sql_literal("TIMESTAMP", &text("2026-12-24T09:15:00.000000Z")).expect("t"),
            "'2026-12-24T09:15:00.000000Z'"
        );
        for (ty, bad) in [
            ("LONG", "1.5"),
            ("LONG", "1); DROP TABLE x"),
            ("DOUBLE", "NaN"),
            ("DOUBLE", "inf"),
            ("DOUBLE", ""),
            ("BOOLEAN", "yes"),
            ("TIMESTAMP", "now()"),
            ("TIMESTAMP", ""),
            ("DOUBLE[][]", "[]"),
        ] {
            assert!(sql_literal(ty, &text(bad)).is_err(), "{ty} {bad}");
        }
    }

    #[test]
    fn insert_statements_stay_under_the_request_limit() {
        let header = vec!["ts".to_string(), "note".to_string()];
        let types = vec!["TIMESTAMP".to_string(), "STRING".to_string()];
        let rows: Vec<Vec<CsvCell>> = (0..100)
            .map(|_| vec![text("2026-12-24"), text(&"x".repeat(1_000))])
            .collect();
        let sqls = insert_statements("restore_drill_t", &header, &types, &rows).expect("sql");
        assert!(sqls.len() > 1);
        assert!(sqls.iter().all(|s| s.len() <= INSERT_MAX_BYTES));
        let sent: usize = sqls
            .iter()
            .map(|s| s.matches("('2026-12-24'").count())
            .sum();
        assert_eq!(sent, 100, "every row once");
        assert!(sqls[0].starts_with("INSERT INTO restore_drill_t (\"ts\",\"note\") VALUES ("));
        assert!(
            insert_statements("t", &header, &types, &[])
                .expect("none")
                .is_empty()
        );
        let huge = vec![vec![
            text("2026-12-24"),
            text(&"x".repeat(INSERT_MAX_BYTES)),
        ]];
        assert!(insert_statements("t", &header, &types, &huge).is_err());
    }

    #[test]
    fn a_saved_column_missing_from_the_live_table_fails_by_name() {
        let json = r#"{"dataset":[["ts","TIMESTAMP"],["added_later","LONG"],["qty","long"]]}"#;
        let header = vec!["ts".to_string(), "qty".to_string()];
        assert_eq!(
            column_types(json, &header).expect("types"),
            vec!["TIMESTAMP", "LONG"]
        );
        let gone = vec!["ts".to_string(), "old".to_string()];
        let err = column_types(json, &gone).expect_err("gone").to_string();
        assert!(err.contains("old"), "{err}");
    }

    #[test]
    fn market_file_takes_the_latest_copy_of_the_smallest_partition() {
        let v = view(vec![
            part("2026-12-01T09", "big", 900, Some("2026-12-01T16:00:00")),
            part("2026-12-01T15", "old", 10, Some("2026-12-01T16:00:00")),
            part("2026-12-01T15", "new", 20, Some("2026-12-02T09:00:00")),
        ]);
        assert_eq!(market_file(&v, "ticks").expect("file").key, "new");
        assert!(market_file(&v, "candles_1m").is_err(), "not in it");
        assert!(market_file(&v, "order_audit").is_err(), "not exported");
        let mut empty = part("2026-12-01T09", "k", 1, None);
        empty.rows = 0;
        assert!(market_file(&view(vec![empty]), "ticks").is_err());
    }

    #[test]
    fn sealed_file_takes_only_known_table_names_into_sql() {
        let mut t = SealedTable {
            table: "order_audit".to_string(),
            order_by: "ts); DROP TABLE order_audit; --".to_string(),
            key: "k".to_string(),
            rows: 1,
            gzip_bytes: 1,
            sha256_hex: "a".to_string(),
        };
        let file = sealed_file("2026-12-24", &t).expect("known");
        assert!(file.order_by.starts_with("ts, "), "{}", file.order_by);
        t.table = "x; DROP TABLE order_audit".to_string();
        assert!(sealed_file("2026-12-24", &t).is_err());
    }

    #[test]
    fn a_drill_that_read_nothing_does_not_pass() {
        let mut f = DrillFileResult {
            table: "order_audit".to_string(),
            key: "k".to_string(),
            rows_expected: 0,
            rows_found: 0,
            rows_loaded: None,
            problem: None,
        };
        assert!(!drill_passed(&[]));
        assert!(!drill_passed(std::slice::from_ref(&f)), "no row anywhere");
        f.rows_found = 3;
        assert!(drill_passed(std::slice::from_ref(&f)));
        let mut bad = f.clone();
        bad.problem = Some("x".to_string());
        assert!(!drill_passed(&[f, bad]));
    }

    #[test]
    fn first_cell_date_reads_a_max_ts_answer() {
        let ask = |cell: &str| first_cell_date(&format!("{{\"dataset\":[[{cell}]]}}"));
        assert_eq!(
            ask("\"2026-12-24T16:05:00.000000Z\"").expect("date"),
            NaiveDate::from_ymd_opt(2026, 12, 24)
        );
        assert_eq!(ask("null").expect("null"), None);
        assert_eq!(first_cell_date("{\"dataset\":[]}").expect("no row"), None);
        assert!(ask("5").is_err());
        assert!(ask("\"soon\"").is_err());
        assert!(first_cell_date("{}").is_err());
    }

    #[test]
    fn open_file_refuses_other_bytes_and_other_counts() {
        use flate2::{Compression, write::GzEncoder};
        let mut enc = GzEncoder::new(Sha256Writer::new(Vec::new()), Compression::default());
        let csv = b"\"ts\",\"qty\"\r\n\"t1\",1\r\n\"t2\",\r\n";
        std::io::Write::write_all(&mut enc, csv).expect("gz");
        let (packed, digest) = enc.finish().expect("finish").finish();
        let path = std::env::temp_dir().join(format!("tv-drill-open-{}", std::process::id()));
        std::fs::write(&path, &packed).expect("write");
        let good = DrillFile {
            table: "order_audit".to_string(),
            partition: "2026-12-24".to_string(),
            order_by: "ts".to_string(),
            key: "k".to_string(),
            rows: 2,
            gzip_bytes: u64::try_from(packed.len()).expect("len"),
            sha256_hex: hex_encode(&digest),
            compare_with_database: true,
        };
        let opened = open_file(&path, &good, KEEP_SAMPLE).expect("opens");
        assert_eq!(opened.rows, 2);
        assert_eq!(opened.header, vec!["ts", "qty"]);
        assert_eq!(opened.sample[1], vec![text("t2"), CsvCell::Null]);
        let mut other = good.clone();
        other.rows = 3;
        assert!(
            open_file(&path, &other, KEEP_SAMPLE).is_err(),
            "another row count"
        );
        let mut other = good.clone();
        other.sha256_hex = "00".to_string();
        assert!(
            open_file(&path, &other, KEEP_SAMPLE).is_err(),
            "other bytes"
        );
        std::fs::write(&path, &packed[..packed.len() - 9]).expect("cut");
        assert!(open_file(&path, &good, KEEP_SAMPLE).is_err(), "a cut file");
        std::fs::remove_file(&path).expect("clean");
    }

    proptest! {
        /// Whatever text an order row holds, it survives the CSV the export
        /// writes and is never able to end its SQL literal.
        #[test]
        fn proptest_any_text_survives_csv_and_sql(cells in proptest::collection::vec(".{0,40}", 1..6)) {
            // `\r` outside quotes is a line ending; QuestDB quotes every text.
            let line = cells
                .iter()
                .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(",");
            let rows = parse_records(format!("{line}\r\n").as_bytes()).expect("csv");
            let want: Vec<CsvCell> = cells.iter().map(|c| text(c)).collect();
            prop_assert_eq!(&rows, &vec![want]);
            for c in &cells {
                let lit = sql_literal("STRING", &text(c)).expect("literal");
                let inner = &lit[1..lit.len() - 1];
                prop_assert!(!inner.replace("''", "").contains('\''));
                prop_assert_eq!(&inner.replace("''", "'"), c);
            }
        }

        /// Cutting a file anywhere never yields rows of the wrong width as
        /// good rows, and never panics.
        #[test]
        fn proptest_parse_records_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..200)) {
            if let Ok(rows) = parse_records(&bytes) {
                let _ = header_and_rows(rows);
            }
        }
    }
}
