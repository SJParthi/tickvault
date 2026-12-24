//! `tv-raw-rebuild-check`: rebuilds one recorded IST day (or hour) of
//! `market_depth_book`, `tick_quotes` or `ticks` from the raw write-ahead-log
//! copy and compares it with the stored table, row by row and column by
//! column (owner Quote 68 step 5).
//!
//! ```text
//! raw-frames/<D>/ws-frames-*.wal.gz ──the live drain's own walk──▶ rebuilt rows ─┐
//! raw-frames/<D>/copy-decisions-*   ──which copy live kept────────┘             ▼
//! questdb-partitions/<table>/<D>T*.csv.gz ─────────────────────▶ stored rows ─▶ compare
//! instrument-snapshots/<D>/         ──the day's contract names
//! ```
//!
//! The two tables may stop being stored a second time only once this check
//! has shown, day after day, that the recording rebuilds them exactly. So it
//! never passes on missing input: anything it could not read is reported as
//! incomplete, not as equal.
//!
//! # Usage
//!
//! ```text
//! tv-raw-rebuild-check --day 2026-12-28 --table tick_quotes --work <new dir> \
//!     --bucket tv-prod-cold [--hour 10] [--config config/base.toml]
//! tv-raw-rebuild-check ... --from-dir <folder laid out like the bucket>
//! tv-raw-rebuild-check ... --raw-only --export-csv <new dir>
//! ```
//!
//! `--raw-only` is for a day from the table's start in `[raw_only_tables]`
//! on: QuestDB holds only the rows the recording could not vouch for, so a
//! rebuilt row with no stored one is expected, and a stored row no packet
//! makes joins the rebuilt ones. Its last line starts `REBUILT`, never
//! `EQUAL`: it proves nothing about a table still stored. `--export-csv`
//! writes the day's rows, both kinds, as hour files with the columns and order of
//! the archived partitions (`export`): this is how the rows come back.
//!
//! Exit codes: 0 every row equal in every column; 3 at least one difference;
//! 2 bad input, or the comparison is incomplete (a damaged segment, a missing
//! stored hour, a hole in the copy decisions, ...); 4 the tool failed.
//!
//! # What it needs, and what it costs
//!
//! Read access (List and Get) to the bucket; about one segment, one stored
//! hour and its second copy on disk at a time in `--work`, which must be new
//! or empty and is where the report is written. A whole day downloads the
//! day's raw segments and the table's partitions (tens of gigabytes for the
//! book), so prefer `--hour` for a first look. O(frames + rows); memory holds
//! about thirty seconds of rows and the day's copy decisions.
//!
//! # Safety
//!
//! Offline and read-only: no broker, no database, no bucket write or delete,
//! and no page (`crates/app/tests/raw_rebuild_isolation_guard.rs`). The fold's
//! sealed candles are thrown away and the run fails if any spill file appears
//! in its work folder.
//!
//! # Honest limits
//!
//! - A day is judged only from [`FIRST_DAY`] on, and only once it is over.
//! - A packet of a twice-subscribed contract with no recorded verdict is
//!   rebuilt from BOTH copies, so a gap in the decisions shows as
//!   `RAW_NOT_STORED`, never as a pass. With `--raw-only` nothing is stored to
//!   show it: a hole or a cut file still reads INCOMPLETE, but one process's
//!   decisions file missing from the bucket altogether is not noticed, and its
//!   packets are in the export twice.
//! - Contract names come from the day's instrument files as the snapshot pass
//!   first stored them; a same-day edit of a file shows as `NAME_DIFF`.
//! - Rows the after-close pass writes for a frame the drain shed are
//!   compared like any other. It leaves out the copy the drain dropped; a
//!   packet with no verdict is written from both copies there and rebuilt from
//!   both here.
//! - A raw segment that is missing altogether is noticed by the packets the
//!   drain says it kept and neither side holds, so only for a time in which
//!   the backup contracts were subscribed (not before the morning's attach
//!   has finished).
//! - A frame recorded with no receipt time cannot be rebuilt: such
//!   frames are counted and make the comparison incomplete.

pub mod compare;
pub mod export;
pub mod input;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, bail, ensure};
use chrono::NaiveDate;
use tickvault_common::config::ApplicationConfig;
use tickvault_common::constants::{IST_UTC_OFFSET_NANOS, IST_UTC_OFFSET_SECONDS_I64};
use tickvault_storage::copy_decisions::{CopyVerdict, DayDecisions, ist_day_of_seq};
use tickvault_storage::s3_cold::S3Cold;
use tickvault_storage::ws_frame_spill::{
    PACKET_INDEX_BITS, ReplayedFrame, WAL_RECEIPT_UNKNOWN_NANOS, frame_feeds_the_candle_fold,
};

use crate::dhan_feed_stack::raw_rows::{RawRowSource, install_discarded_seals};
use compare::{
    CheckedTable, Comparer, Difference, Findings, LeftOut, Row, row_of_book, row_of_tick,
};
use export::{EXPORT_WINDOW_MICROS, Exporter};
use input::{
    Source, StoredReader, fetch_instrument_files, list_segments, read_decisions, read_segment,
    segments_in_span,
};

/// The first day this check judges: the feed's trade-time rule, the session
/// times and both tables' layouts are unchanged since.
pub const FIRST_DAY: (i32, u32, u32) = (2026, 12, 9);

/// Exit: every row equal.
pub const EXIT_EQUAL: i32 = 0;
/// Exit: bad arguments, or the comparison is incomplete.
pub const EXIT_INCOMPLETE: i32 = 2;
/// Exit: at least one row differs.
pub const EXIT_DIFFERENT: i32 = 3;
/// Exit: the tool itself failed.
pub const EXIT_FAILED: i32 = 4;

/// Frames received this close to the span are read too: a row's timestamp can
/// sit a couple of seconds from its receipt.
const EDGE_NANOS: i64 = 60 * 1_000_000_000;
const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;
const MICROS_PER_HOUR: i64 = 3_600 * 1_000_000;
/// The export writes this often, in microseconds of the day.
const EXPORT_STEP_MICROS: i64 = 5 * 1_000_000;
const DEFAULT_CONFIG_PATH: &str = "config/base.toml";

/// The parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckArgs {
    pub day: NaiveDate,
    /// One hour of the day, or the whole day.
    pub hour: Option<u32>,
    pub table: CheckedTable,
    pub work: PathBuf,
    /// A local folder laid out like the bucket, instead of the bucket.
    pub from_dir: Option<PathBuf>,
    pub bucket: String,
    pub config: PathBuf,
    /// The table was not stored a second time that day.
    pub raw_only: bool,
    /// Where the day's rows are written as files (needs `raw_only`).
    pub export_csv: Option<PathBuf>,
}

/// Parses the flags after the program name. `today` is the IST date.
///
/// # Errors
/// An unknown flag, a missing or bad value, or a day that cannot be judged.
pub fn parse_args(args: &[String], today: NaiveDate) -> Result<CheckArgs> {
    let (mut day, mut hour, mut table, mut work, mut from_dir) = (None, None, None, None, None);
    let mut bucket = String::new();
    let mut config = PathBuf::from(DEFAULT_CONFIG_PATH);
    let (mut raw_only, mut export_csv) = (false, None);
    let mut rest = args.iter().skip(1);
    while let Some(flag) = rest.next() {
        if flag == "--raw-only" {
            raw_only = true;
            continue;
        }
        let value = rest
            .next()
            .filter(|v| !v.is_empty())
            .with_context(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--day" => {
                day = Some(
                    NaiveDate::parse_from_str(value, "%Y-%m-%d")
                        .with_context(|| format!("--day needs YYYY-MM-DD, got {value:?}"))?,
                );
            }
            "--hour" => {
                let h: u32 = value
                    .parse()
                    .with_context(|| format!("--hour needs 0 to 23, got {value:?}"))?;
                ensure!(h < 24, "--hour needs 0 to 23, got {h}");
                hour = Some(h);
            }
            "--table" => {
                table = Some(CheckedTable::from_name(value).with_context(|| {
                    format!("--table needs market_depth_book, tick_quotes or ticks, got {value:?}")
                })?);
            }
            "--work" => work = Some(PathBuf::from(value)),
            "--from-dir" => from_dir = Some(PathBuf::from(value)),
            "--bucket" => bucket = value.clone(),
            "--config" => config = PathBuf::from(value),
            "--export-csv" => export_csv = Some(PathBuf::from(value)),
            other => bail!("unknown flag {other}"),
        }
    }
    let day = day.context("--day is required")?;
    let first = NaiveDate::from_ymd_opt(FIRST_DAY.0, FIRST_DAY.1, FIRST_DAY.2)
        .context("the first day is a date")?;
    ensure!(
        day >= first,
        "{day} is before {first}, the first day judged"
    );
    ensure!(day < today, "{day} is not over yet");
    ensure!(
        from_dir.is_some() || !bucket.is_empty(),
        "give --bucket <name> or --from-dir <folder>"
    );
    ensure!(
        raw_only || export_csv.is_none(),
        "--export-csv needs --raw-only: a day whose table is stored has its partition files"
    );
    Ok(CheckArgs {
        day,
        hour,
        table: table.context("--table is required")?,
        work: work.context("--work is required")?,
        from_dir,
        bucket,
        config,
        raw_only,
        export_csv,
    })
}

/// What one run found.
#[derive(Debug, Default)]
pub struct Outcome {
    pub findings: Findings,
    /// Why the comparison does not cover everything it should.
    pub incomplete: Vec<String>,
    pub segments: u64,
    pub frames: u64,
    pub partitions: usize,
    pub decisions: usize,
    /// Rows and files the export wrote.
    pub exported: (u64, u64),
}

impl Outcome {
    /// The exit code: incomplete beats different, because a difference on
    /// partial input says nothing about the rest.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        if !self.incomplete.is_empty() {
            EXIT_INCOMPLETE
        } else if self.findings.differences() > 0 {
            EXIT_DIFFERENT
        } else {
            EXIT_EQUAL
        }
    }

    /// The report, for a person. The last line is the one Quote 68's proof
    /// record quotes (a whole-day run's only: an hour run's line names its hour).
    #[must_use]
    pub fn render(&self, args: &CheckArgs) -> String {
        let f = &self.findings;
        let mut lines = vec![
            format!(
                "{} {}{}",
                args.table.name(),
                args.day,
                args.hour.map_or(String::new(), |h| format!(" hour {h:02}"))
            ),
            format!(
                "read {} segments, {} frames, {} stored partitions, {} copy decisions",
                self.segments, self.frames, self.partitions, self.decisions
            ),
        ];
        if args.raw_only {
            lines.push(format!(
                "kept in the raw recording only: {} rows rebuilt with no stored row, {} stored \
                 rows the recording does not make; exported {} rows in {} files",
                f.only_raw, f.only_stored, self.exported.0, self.exported.1
            ));
        }
        lines.extend(self.incomplete.iter().map(|w| format!("INCOMPLETE: {w}")));
        lines.extend(
            Difference::ALL
                .into_iter()
                .map(|d| format!("{} = {}", d.label(), f.count(d))),
        );
        let columns: Vec<String> = f.columns.iter().map(|(c, n)| format!("{c}={n}")).collect();
        if !columns.is_empty() {
            lines.push(format!("differing columns: {}", columns.join(", ")));
        }
        for d in Difference::ALL {
            lines.extend(f.samples(d).iter().map(|s| format!("{}: {s}", d.label())));
        }
        let verdict = match self.exit_code() {
            // Never the word the proof record quotes.
            EXIT_EQUAL if args.raw_only => "REBUILT",
            EXIT_EQUAL => "EQUAL",
            EXIT_DIFFERENT => "DIFFERENT",
            _ => "INCOMPLETE",
        };
        // An hour run says so on this line, so it can never be read as the
        // proof of a whole day.
        let hour = args.hour.map_or(String::new(), |h| format!(" hour={h:02}"));
        lines.push(format!(
            "{verdict} table={} day={}{hour} rebuilt={} stored={} equal={} differences={}",
            args.table.name(),
            args.day,
            f.raw_rows,
            f.stored_rows,
            f.equal,
            f.differences()
        ));
        lines.join("\n") + "\n"
    }
}

/// `[from, to)` of the checked span in IST microseconds.
fn span_micros(day: NaiveDate, hour: Option<u32>) -> Result<(i64, i64)> {
    let start = day
        .and_hms_opt(0, 0, 0)
        .context("midnight")?
        .and_utc()
        .timestamp_micros();
    Ok(match hour {
        Some(h) => {
            let from = start + i64::from(h) * MICROS_PER_HOUR;
            (from, from + MICROS_PER_HOUR)
        }
        None => (start, start + 24 * MICROS_PER_HOUR),
    })
}

/// Which copy decision applies to one rebuilt row, `None` to compare it.
fn left_out(seq: i64, no_receipt: bool, decisions: &DayDecisions) -> Option<LeftOut> {
    if no_receipt {
        return Some(LeftOut::NoReceipt);
    }
    let dropped = u64::try_from(seq).is_ok_and(|s| decisions.verdict(s) == CopyVerdict::Dropped);
    dropped.then_some(LeftOut::Dropped)
}

/// The frames that hold a packet the drain kept and that neither side has
/// shown yet. Empty at the end, or a part of the recording is missing.
struct Awaited {
    // APPROVED: keyed on a frame's sequence, which is unique, not on an instrument.
    frames: std::collections::HashSet<u64, ahash::RandomState>,
}

impl Awaited {
    /// The kept packets received in `[from, to)` (UTC nanos). O(verdicts).
    fn new(decisions: &DayDecisions, (from, to): (i64, i64)) -> Self {
        let frames = decisions
            .kept_seqs()
            .filter(|s| i64::try_from(*s).is_ok_and(|s| (from..to).contains(&s)))
            .map(|s| s >> PACKET_INDEX_BITS)
            .collect();
        Self { frames }
    }

    /// A recorded frame, or any packet of it. O(1).
    fn seen(&mut self, seq: u64) {
        self.frames.remove(&(seq >> PACKET_INDEX_BITS));
    }

    /// A stored row: its packet is not missing, whatever the recording holds.
    fn stored(&mut self, row: &Row) {
        if let Ok(seq) = u64::try_from(row.key.capture_seq) {
            self.seen(seq);
        }
    }
}

/// Rebuilds the span from `source` and compares it with the stored rows. The
/// process-wide pieces (contract names, session calendar, sealed-candle
/// queue) are the caller's.
///
/// # Errors
/// An input could not be read. Input that is missing or damaged is not an
/// error: it is named in [`Outcome::incomplete`].
pub fn check(source: &Source, args: &CheckArgs, work: &Path) -> Result<Outcome> {
    let mut out = Outcome::default();
    let span = span_micros(args.day, args.hour)?;
    let utc = |micros: i64| {
        micros
            .saturating_mul(1_000)
            .saturating_sub(IST_UTC_OFFSET_NANOS)
    };
    let receipts = (utc(span.0), utc(span.1));
    let day_start = span_micros(args.day, None)?.0;
    let day_receipts = (utc(day_start), utc(day_start).saturating_add(NANOS_PER_DAY));
    let day_number = day_start.div_euclid(24 * MICROS_PER_HOUR);

    let decisions = read_decisions(source, args.day, work)?;
    out.decisions = decisions.len();
    if decisions.files == 0 {
        out.incomplete
            .push("no copy-decisions file for the day".to_owned());
    }
    if !decisions.holes.is_empty() || decisions.torn_files > 0 {
        out.incomplete.push(format!(
            "the copy decisions have {} holes and {} cut files",
            decisions.holes.len(),
            decisions.torn_files
        ));
    }
    let listing = list_segments(source, args.day)?;
    if listing.day_segments == 0 {
        out.incomplete.push("no raw segment of the day".to_owned());
    }
    if !listing.sidecars.is_empty() {
        out.incomplete.push(format!(
            "{} raw segments have a second, different copy",
            listing.sidecars.len()
        ));
    }
    let mut stored = StoredReader::new(source, args.table, args.day, span, work)?;
    out.partitions = stored.partitions();
    if out.partitions == 0 && !args.raw_only {
        out.incomplete.push("no stored partition".to_owned());
    }

    let mut comparer = Comparer::new(args.table, span);
    if args.raw_only {
        comparer = comparer.raw_only();
    }
    let mut export = args
        .export_csv
        .as_deref()
        .map(|dir| Exporter::new(args.table, dir))
        .transpose()?;
    let mut export_failed = None;
    let mut next_export = i64::MIN;
    let day_start_secs = u32::try_from(day_start.div_euclid(1_000_000))
        .context("the day does not fit the fold's clock")?;
    let mut raw = RawRowSource::new(day_start_secs);
    let mut awaited = Awaited::new(&decisions, receipts);
    let mut uncovered = 0_u64;
    let mut no_receipt_frames = 0_u64;
    for key in segments_in_span(&listing.keys, receipts, EDGE_NANOS) {
        let read = read_segment(source, &key, work)?;
        out.segments += 1;
        if read.damaged || read.trailing_gap || read.stopped_early {
            out.incomplete
                .push(format!("{key} has an unreadable stretch"));
        }
        for frame in read.frames {
            if !frame_feeds_the_candle_fold(frame.ws_type, frame.endpoint) {
                continue;
            }
            awaited.seen(frame.frame_seq);
            if frame.after_gap {
                out.incomplete
                    .push(format!("{key} was read past damaged bytes"));
            }
            let no_receipt = frame.received_at_nanos == WAL_RECEIPT_UNKNOWN_NANOS;
            let received = if no_receipt {
                if ist_day_of_seq(frame.frame_seq) != day_number {
                    continue;
                }
                i64::try_from(frame.frame_seq).unwrap_or(i64::MAX)
            } else {
                frame.received_at_nanos
            };
            if received < day_receipts.0
                || received >= day_receipts.1
                || received < receipts.0.saturating_sub(EDGE_NANOS)
                || received >= receipts.1.saturating_add(EDGE_NANOS)
            {
                continue;
            }
            out.frames += 1;
            no_receipt_frames += u64::from(no_receipt);
            let clock = received
                .saturating_add(IST_UTC_OFFSET_NANOS)
                .div_euclid(1_000);
            let until = comparer.advance(clock);
            stored.read_until(source, until, &mut |copy, row| {
                awaited.stored(&row);
                comparer.stored(copy, row);
            })?;
            rebuild_frame(&mut raw, frame, args.table, &mut |seq, row| match left_out(
                seq, no_receipt, &decisions,
            ) {
                Some(why) => comparer.leave_out(seq, why),
                None => match row {
                    None => comparer.leave_out(seq, LeftOut::OtherTable),
                    Some(row) if !comparer.in_span(row.key.ts_micros) => {}
                    Some(row) if args.raw_only || stored.covers(row.key.ts_micros) => {
                        comparer.rebuilt(&row);
                        if let Some(e) = export.as_mut()
                            && let Err(err) = e.add(&row)
                        {
                            export_failed.get_or_insert(err);
                        }
                    }
                    Some(_) => uncovered += 1,
                },
            });
            if let Some(err) = export_failed.take() {
                return Err(err);
            }
            if let Some(e) = export.as_mut()
                && clock >= next_export
            {
                next_export = clock.saturating_add(EXPORT_STEP_MICROS);
                for row in comparer.take_kept() {
                    e.add(&row)?;
                }
                // A stored row still waiting may yet join the files.
                let oldest = comparer.oldest_waiting().unwrap_or(i64::MAX);
                e.write_before(clock.saturating_sub(EXPORT_WINDOW_MICROS).min(oldest))?;
            }
        }
    }
    stored.read_until(source, i64::MAX, &mut |copy, row| {
        awaited.stored(&row);
        comparer.stored(copy, row);
    })?;
    comparer.finish();
    if let Some(mut e) = export {
        for row in comparer.take_kept() {
            e.add(&row)?;
        }
        e.finish()?;
        out.exported = (e.rows, e.files);
        if e.late > 0 {
            out.incomplete.push(format!(
                "{} rows came too late for their place in the exported files and are not in them",
                e.late
            ));
        }
    }
    if no_receipt_frames > 0 {
        out.incomplete.push(format!(
            "{no_receipt_frames} frames were recorded with no receipt time, so their rows cannot \
             be rebuilt"
        ));
    }
    if !awaited.frames.is_empty() {
        out.incomplete.push(format!(
            "{} frames with a packet the drain kept are neither recorded nor stored: a raw \
             segment is missing",
            awaited.frames.len()
        ));
    }
    if uncovered > 0 {
        out.incomplete.push(format!(
            "{uncovered} rebuilt rows fall in hours with no stored file"
        ));
    }
    out.findings = comparer.findings;
    if out.findings.raw_rows == 0 {
        out.incomplete
            .push("the recording rebuilt no row".to_owned());
    }
    Ok(out)
}

/// Folds one frame and gives each row it makes for the checked table, or
/// `None` in its place for a row of the other tick table.
fn rebuild_frame(
    raw: &mut RawRowSource,
    frame: ReplayedFrame,
    table: CheckedTable,
    give: &mut dyn FnMut(i64, Option<compare::Row>),
) {
    let recorded = (
        frame.frame_seq,
        frame.received_at_nanos,
        frame.endpoint,
        bytes::Bytes::from(frame.frame),
    );
    let _outcome = match table {
        CheckedTable::MarketDepthBook => raw.frame(recorded, &mut |_| {}, &mut |b| {
            give(b.capture_seq, Some(row_of_book(&b)));
        }),
        CheckedTable::TickQuotes | CheckedTable::Ticks => raw.frame(
            recorded,
            &mut |t| {
                let row = (t.table == table.name()).then(|| row_of_tick(&t));
                give(t.row.capture_seq, row);
            },
            &mut |_| {},
        ),
    };
}

/// Any file the run left where a live process would spill rows.
fn spilled_files(work: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut folders = vec![work.join("data/spill"), work.join("data/dlq")];
    while let Some(dir) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for path in entries.flatten().map(|e| e.path()) {
            if path.is_dir() {
                folders.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}

fn load_config(path: &Path) -> Result<ApplicationConfig> {
    use figment::providers::{Format, Toml};
    figment::Figment::new()
        .merge(Toml::file(path))
        .extract()
        .with_context(|| format!("config {}", path.display()))
}

/// Refuses a day the market did not open: its few rows (a weekend mock
/// session, a test boot) prove nothing about a full day.
fn ensure_session_day(
    calendar: &tickvault_common::trading_calendar::TradingCalendar,
    day: NaiveDate,
) -> Result<()> {
    ensure!(
        calendar.is_session_day(day),
        "{day} is not a session day: a holiday or a weekend proves nothing"
    );
    Ok(())
}

/// Runs the check in a fresh work folder.
fn run(args: &CheckArgs) -> Result<i32> {
    let absolute =
        |p: &Path| std::path::absolute(p).with_context(|| format!("resolve {}", p.display()));
    let config = load_config(&absolute(&args.config)?)?;
    let calendar =
        tickvault_common::trading_calendar::TradingCalendar::from_config(&config.trading)?;
    ensure_session_day(&calendar, args.day)?;
    // Resolved before the current folder changes, like every other path.
    let args = &CheckArgs {
        export_csv: args.export_csv.as_deref().map(absolute).transpose()?,
        ..args.clone()
    };
    let from_dir = args.from_dir.as_deref().map(absolute).transpose()?;
    let work = absolute(&args.work)?;
    std::fs::create_dir_all(&work).with_context(|| format!("create {}", work.display()))?;
    ensure!(
        std::fs::read_dir(&work)?.next().is_none(),
        "{} is not empty: give a new folder, never an app folder",
        work.display()
    );
    // The app's readers and its spill writer use paths relative to the
    // current folder: from here on that is the empty work folder.
    std::env::set_current_dir(&work)?;
    ensure!(
        tickvault_common::market_hours::set_market_calendar_for_session(Arc::new(calendar)),
        "a trading calendar was already installed"
    );
    ensure!(
        install_discarded_seals(),
        "a sealed-candle queue was already installed"
    );
    let source = match from_dir {
        Some(dir) => Source::Folder(dir),
        None => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()?;
            let s3 = runtime
                .block_on(S3Cold::load(&args.bucket))
                .context("no bucket resolved")?;
            Source::Bucket { s3, runtime }
        }
    };
    let files = fetch_instrument_files(&source, args.day, &work)?;
    ensure!(files > 0, "no instrument file for {}", args.day);
    let names = crate::dhan_contract_universe::contract_names_for_day_strict(
        &args.day.format("%Y-%m-%d").to_string(),
    )?;
    tickvault_storage::candle_contract_labels::publish_candle_contract_labels(names);

    let mut outcome = check(&source, args, &work)?;
    let spilled = spilled_files(&work);
    if !spilled.is_empty() {
        outcome.incomplete.push(format!(
            "the rebuild spilled {} files instead of keeping their rows",
            spilled.len()
        ));
    }
    let report = outcome.render(args);
    std::fs::write(work.join("report.txt"), &report)?;
    say(&mut std::io::stdout().lock(), &report);
    Ok(outcome.exit_code())
}

fn say(to: &mut dyn std::io::Write, text: &str) {
    let _closed_pipe = to.write_all(text.as_bytes());
}

/// Today's IST date.
fn today_ist() -> NaiveDate {
    (chrono::Utc::now() + chrono::Duration::seconds(IST_UTC_OFFSET_SECONDS_I64)).date_naive()
}

/// Runs the tool. `args[0]` is the program name. Returns the exit code.
// TEST-EXEMPT: parse_args and check are tested; run installs process-wide state and changes the current folder, which no test process can do.
pub fn run_cli(args: &[String]) -> i32 {
    let fail = |code: i32, err: &anyhow::Error| {
        say(
            &mut std::io::stderr().lock(),
            &format!("tv-raw-rebuild-check: {err:#}\n"),
        );
        code
    };
    match parse_args(args, today_ist()) {
        Err(err) => fail(EXIT_INCOMPLETE, &err),
        Ok(parsed) => run(&parsed).unwrap_or_else(|err| fail(EXIT_FAILED, &err)),
    }
}

#[cfg(test)]
#[path = "raw_rebuild_tests.rs"]
mod tests;
