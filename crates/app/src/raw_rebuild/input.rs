//! Where the raw rebuild check reads its two sides from (owner Quote 68 step
//! 5): the cold bucket (List and Get only) or a local folder holding the same
//! keys as files. Nothing here writes to, or deletes from, the bucket.

use std::collections::{BTreeMap, VecDeque};
use std::io::BufRead;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use tickvault_storage::copy_decisions::{
    COPY_DECISIONS_FILE_SUFFIX, DayDecisions, decode, is_decisions_key,
};
use tickvault_storage::raw_frame_fetch::{
    DayListing, day_prefix, fetch_object, gunzip_to, list_prefix, open_gz, plan_day_listing,
    reserve_new_file, segment_name_of_key,
};
use tickvault_storage::s3_cold::S3Cold;
use tickvault_storage::ws_frame_spill::{
    SegmentRead, WalEndpoint, read_segment_frames_matching, segment_name_nanos,
};

use super::compare::{CheckedTable, Row, StoredColumns};

/// The instrument artifacts a day's contract names come from.
const SNAPSHOT_PREFIX: &str = "instrument-snapshots";
/// Where the archived tables live.
const PARTITION_PREFIX: &str = "questdb-partitions";

const MICROS_PER_HOUR: i64 = 3_600 * 1_000_000;

/// The recorded day, in the bucket or in a folder laid out like it.
pub enum Source {
    Bucket {
        s3: S3Cold,
        runtime: tokio::runtime::Runtime,
    },
    Folder(PathBuf),
}

impl Source {
    /// Every key and size under `prefix`, sorted. O(keys log keys).
    ///
    /// # Errors
    /// The listing failed.
    pub fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        let mut keys = match self {
            Self::Bucket { s3, runtime } => runtime.block_on(list_prefix(s3, prefix))?,
            Self::Folder(root) => list_folder(root, prefix)?,
        };
        keys.sort();
        Ok(keys)
    }

    /// Copies one object to a new local file. O(bytes).
    ///
    /// # Errors
    /// The file exists, or the object could not be read.
    pub fn fetch(&self, key: &str, to: &Path) -> Result<()> {
        match self {
            Self::Bucket { s3, runtime } => {
                runtime.block_on(fetch_object(s3, key, to))?;
            }
            Self::Folder(root) => {
                reserve_new_file(to)?;
                std::fs::copy(root.join(key), to).with_context(|| format!("copy {key}"))?;
            }
        }
        Ok(())
    }
}

/// Files of `root` whose relative path starts with `prefix`, one or two
/// folders deep as the bucket's keys are. O(files).
fn list_folder(root: &Path, prefix: &str) -> Result<Vec<(String, u64)>> {
    let (folder, name_start) = prefix.rsplit_once('/').unwrap_or(("", prefix));
    let dir = root.join(folder);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("list {}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        let meta = entry.metadata()?;
        let file = entry.file_name();
        let Some(name) = file.to_str().filter(|n| n.starts_with(name_start)) else {
            continue;
        };
        if meta.is_file() {
            out.push((format!("{folder}/{name}"), meta.len()));
        }
    }
    Ok(out)
}

/// A name for a scratch file: the key's own file name.
fn scratch(work: &Path, key: &str) -> Result<PathBuf> {
    let name = key.rsplit('/').next().filter(|n| !n.is_empty());
    Ok(work.join(name.with_context(|| format!("{key:?} has no file name"))?))
}

/// The day's raw segments. A second, different copy of a segment (`.sha-`)
/// is left in the listing for the caller to report.
///
/// # Errors
/// A listing failed.
// TEST-EXEMPT: two listings and plan_day_listing (tested); driven by the end-to-end check tests.
pub fn list_segments(source: &Source, day: chrono::NaiveDate) -> Result<DayListing> {
    let prefix = |d: chrono::NaiveDate| day_prefix(&d.format("%Y-%m-%d").to_string());
    let previous = day.pred_opt().context("no previous date")?;
    Ok(plan_day_listing(
        &source.list(&prefix(day)?)?,
        &source.list(&prefix(previous)?)?,
    ))
}

/// The segments that can hold a frame received in `[from, to)` (UTC nanos): a
/// segment runs from the instant in its name to the next one's. The bound is
/// widened by `slack` nanos for frames written out of order. O(segments).
#[must_use]
pub fn segments_in_span(keys: &[(String, u64)], span: (i64, i64), slack: i64) -> Vec<String> {
    let started = |key: &str| {
        segment_name_of_key(key)
            .and_then(segment_name_nanos)
            .and_then(|n| i64::try_from(n).ok())
    };
    let (from, to) = (span.0.saturating_sub(slack), span.1.saturating_add(slack));
    keys.iter()
        .enumerate()
        .filter(|(i, (key, _))| {
            let begins = started(key).unwrap_or(i64::MIN);
            let ends = keys
                .get(i + 1)
                .and_then(|(next, _)| started(next))
                .unwrap_or(i64::MAX);
            begins < to && ends >= from
        })
        .map(|(_, (key, _))| key.clone())
        .collect()
}

/// Reads one segment's main-feed frames and removes the local copies. O(bytes).
///
/// # Errors
/// The segment could not be fetched, unzipped or read.
pub fn read_segment(source: &Source, key: &str, work: &Path) -> Result<SegmentRead> {
    let name = segment_name_of_key(key).with_context(|| format!("{key:?} is not a segment"))?;
    let (gz, wal) = (scratch(work, key)?, work.join(name));
    source.fetch(key, &gz)?;
    let unzipped = gunzip_to(&gz, &wal);
    std::fs::remove_file(&gz).with_context(|| format!("remove {}", gz.display()))?;
    unzipped?;
    let read = read_segment_frames_matching(&wal, &|_, ep| ep == WalEndpoint::MainFeed);
    std::fs::remove_file(&wal).with_context(|| format!("remove {}", wal.display()))?;
    read
}

/// Every copy-decisions file of the day, joined. O(verdicts).
///
/// A file is copied to the bucket while its process may still add to it, and
/// again once it is whole. The files only grow, so a copy that is the start of
/// another copy of the same file says nothing the longer one does not, and one
/// cut inside a block must not read as a damaged day.
///
/// # Errors
/// A file could not be fetched or is not one.
pub fn read_decisions(
    source: &Source,
    day: chrono::NaiveDate,
    work: &Path,
) -> Result<DayDecisions> {
    let mut whole: BTreeMap<String, (String, Vec<u8>)> = BTreeMap::new();
    let mut out = DayDecisions::default();
    let prefix = day_prefix(&day.format("%Y-%m-%d").to_string())?;
    for (key, _) in source.list(&prefix)? {
        if !is_decisions_key(&key) {
            continue;
        }
        let gz = scratch(work, &key)?;
        source.fetch(&key, &gz)?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut open_gz(&gz)?, &mut bytes)
            .with_context(|| format!("unzip {key}"))?;
        std::fs::remove_file(&gz).with_context(|| format!("remove {}", gz.display()))?;
        let file = key
            .split_once(COPY_DECISIONS_FILE_SUFFIX)
            .map_or(key.as_str(), |(file, _)| file)
            .to_owned();
        let Some((held_key, held)) = whole.get_mut(&file) else {
            whole.insert(file, (key, bytes));
            continue;
        };
        if held.starts_with(&bytes) {
            continue;
        }
        if !bytes.starts_with(held) {
            // Two different files under one name: both are read.
            out.add(&decode(held).with_context(|| held_key.clone())?);
        }
        (*held_key, *held) = (key, bytes);
    }
    for (key, bytes) in whole.values() {
        out.add(&decode(bytes).with_context(|| key.clone())?);
    }
    Ok(out)
}

/// Puts the day's instrument files where the app's own readers look for them,
/// under `work/data/instrument-cache/`. Returns how many. O(files).
///
/// # Errors
/// A file could not be fetched or unzipped.
pub fn fetch_instrument_files(
    source: &Source,
    day: chrono::NaiveDate,
    work: &Path,
) -> Result<usize> {
    let cache = work.join(crate::main_feed_backup::BACKUP_SET_DIR);
    std::fs::create_dir_all(&cache)?;
    let mut found = 0;
    for (key, _) in source.list(&format!("{SNAPSHOT_PREFIX}/{}/", day.format("%Y-%m-%d")))? {
        // A `.sha-` second copy is a later edit of a file of the same name.
        let Some(name) = key
            .rsplit('/')
            .next()
            .and_then(|n| n.strip_suffix(".gz"))
            .filter(|n| !n.contains(".sha-"))
        else {
            continue;
        };
        let gz = scratch(work, &key)?;
        source.fetch(&key, &gz)?;
        gunzip_to(&gz, &cache.join(name))?;
        std::fs::remove_file(&gz).with_context(|| format!("remove {}", gz.display()))?;
        found += 1;
    }
    Ok(found)
}

/// One stored partition: its copies, and the span its name covers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Partition {
    keys: Vec<String>,
    /// `[from, to)` in IST microseconds.
    span: (i64, i64),
}

/// `[from, to)` in IST microseconds of a partition name (`2026-12-28T10` or
/// `2026-12-28`). Pure.
fn partition_span(name: &str) -> Option<(i64, i64)> {
    let (day, hour) = match name.split_once('T') {
        Some((day, hour)) => (day, Some(hour.parse::<i64>().ok()?)),
        None => (name, None),
    };
    let start = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(0, 0, 0)?
        .and_utc()
        .timestamp_micros();
    match hour {
        Some(h) if (0..24).contains(&h) => {
            let from = start + h * MICROS_PER_HOUR;
            Some((from, from + MICROS_PER_HOUR))
        }
        Some(_) => None,
        None => Some((start, start + 24 * MICROS_PER_HOUR)),
    }
}

/// One stored copy being read.
struct StoredCopy {
    path: PathBuf,
    lines: Box<dyn BufRead + Send>,
    columns: StoredColumns,
    /// The next row, already read.
    head: Option<Row>,
}

impl StoredCopy {
    fn open(table: CheckedTable, path: PathBuf) -> Result<Self> {
        let mut lines = open_gz(&path)?;
        let mut header = String::new();
        lines.read_line(&mut header).context("read the header")?;
        let columns = StoredColumns::from_header(table, header.trim_end())?;
        let mut copy = Self {
            path,
            lines,
            columns,
            head: None,
        };
        copy.head = copy.read()?;
        Ok(copy)
    }

    fn read(&mut self) -> Result<Option<Row>> {
        let mut line = String::new();
        if self.lines.read_line(&mut line).context("read a row")? == 0 {
            return Ok(None);
        }
        self.columns
            .parse(line.trim_end_matches(['\r', '\n']))
            .map(Some)
    }

    /// Hands out the held row and reads the next one, which must not be
    /// older: the whole comparison rests on time order.
    fn take(&mut self) -> Result<Option<Row>> {
        let next = self.read()?;
        let taken = std::mem::replace(&mut self.head, next);
        if let (Some(a), Some(b)) = (&taken, &self.head)
            && b.key.ts_micros < a.key.ts_micros
        {
            bail!(
                "{} is not in time order at {}",
                self.path.display(),
                b.key.capture_seq
            );
        }
        Ok(taken)
    }
}

/// The stored rows of a span, in time order, one partition at a time.
pub struct StoredReader {
    table: CheckedTable,
    work: PathBuf,
    waiting: VecDeque<Partition>,
    open: Vec<StoredCopy>,
    /// Spans a stored file exists for.
    covered: Vec<(i64, i64)>,
}

impl StoredReader {
    /// Lists the stored copies whose partition overlaps `span`. O(keys).
    ///
    /// # Errors
    /// The listing failed.
    pub fn new(
        source: &Source,
        table: CheckedTable,
        day: chrono::NaiveDate,
        span: (i64, i64),
        work: &Path,
    ) -> Result<Self> {
        let prefix = format!(
            "{PARTITION_PREFIX}/{}/{}",
            table.name(),
            day.format("%Y-%m-%d")
        );
        let mut partitions: BTreeMap<(i64, i64), Vec<String>> = BTreeMap::new();
        for (key, _) in source.list(&prefix)? {
            let Some(name) = key
                .rsplit('/')
                .next()
                .and_then(|n| n.strip_suffix(".csv.gz"))
                .and_then(|n| n.split('.').next())
            else {
                continue;
            };
            let Some(part) = partition_span(name) else {
                bail!("{key:?} has no partition name this check knows");
            };
            if part.0 < span.1 && part.1 > span.0 {
                partitions.entry(part).or_default().push(key);
            }
        }
        Ok(Self {
            table,
            work: work.to_path_buf(),
            covered: partitions.keys().copied().collect(),
            waiting: partitions
                .into_iter()
                .map(|(span, keys)| Partition { keys, span })
                .collect(),
            open: Vec::new(),
        })
    }

    /// Whether a stored file covers this instant. O(partitions).
    #[must_use]
    pub fn covers(&self, ts_micros: i64) -> bool {
        self.covered
            .iter()
            .any(|(from, to)| (*from..*to).contains(&ts_micros))
    }

    /// Partitions the span has a stored file for.
    #[must_use]
    pub fn partitions(&self) -> usize {
        self.covered.len()
    }

    /// Hands out every row stamped at or before `until`, with the number of
    /// the copy it came from. O(rows).
    ///
    /// # Errors
    /// A copy could not be fetched, does not parse, or is out of order.
    // TEST-EXEMPT: driven by the stored-reader test and the end-to-end check tests.
    pub fn read_until(
        &mut self,
        source: &Source,
        until: i64,
        give: &mut dyn FnMut(usize, Row),
    ) -> Result<()> {
        loop {
            for (i, copy) in self.open.iter_mut().enumerate() {
                while copy.head.as_ref().is_some_and(|r| r.key.ts_micros <= until) {
                    if let Some(row) = copy.take()? {
                        give(i, row);
                    }
                }
            }
            if self.open.iter().any(|c| c.head.is_some()) {
                return Ok(());
            }
            for done in self.open.drain(..) {
                std::fs::remove_file(&done.path)
                    .with_context(|| format!("remove {}", done.path.display()))?;
            }
            if self.waiting.front().is_none_or(|p| p.span.0 > until) {
                return Ok(());
            }
            let Some(next) = self.waiting.pop_front() else {
                return Ok(());
            };
            for key in &next.keys {
                let path = scratch(&self.work, key)?;
                source.fetch(key, &path)?;
                self.open
                    .push(StoredCopy::open(self.table, path).with_context(|| key.clone())?);
            }
        }
    }
}

#[cfg(test)]
#[path = "input_tests.rs"]
pub(super) mod tests;
