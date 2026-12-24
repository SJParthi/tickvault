//! One database row when a raw safe-log file is copied to S3 and verified, and
//! one when the local file is deleted (2026-12-24).
//!
//! Before this the only records were small marker files and log lines, so "is
//! this file safe, and when was it removed" meant searching logs or listing
//! the bucket. The rows go to the EXISTING `partition_archive_audit` table,
//! which already holds the same receipts for table partitions:
//!
//! | column | value here |
//! |---|---|
//! | `table_name` | [`RAW_FRAME_RECEIPT_LABEL`] (`raw-frames`) |
//! | `partition_name` | the segment's file name |
//! | `outcome` | `verified` or `dropped` |
//! | `rows_archived` | messages in the file (`verified` rows; 0 when unread) |
//! | `csv_bytes` | raw size |
//! | `gzip_bytes`, `gzip_sha256`, `s3_key` | the copy |
//! | `detail` | first and last message number, first and last arrival time (IST), raw SHA-256 |
//!
//! Which file holds message number N:
//!
//! ```sql
//! SELECT partition_name, s3_key, detail FROM partition_archive_audit
//! WHERE table_name = 'raw-frames' AND outcome = 'verified' ORDER BY ts;
//! ```
//!
//! A local file is deleted only after the database has taken its messages and
//! its copy is verified, so a `dropped` row answers that question too.
//!
//! # Cost and limits
//!
//! Cold: one header walk of a segment the upload reads anyway, on the blocking
//! pool; one row per file (about 200 a day), written by its own task once a
//! minute. Nothing on the feed path. Rows wait in RAM (at most
//! [`MAX_WAITING_RECEIPTS`]) until QuestDB takes them, so a crash loses those
//! waiting; the marker files and the S3 object remain the ground truth, and no
//! copy or delete ever waits for a row.

use std::collections::VecDeque;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::IST_UTC_OFFSET_NANOS;
use tickvault_common::error_code::ErrorCode;
use tracing::{debug, warn};

use crate::partition_archive::{
    ArchiveOutcome, PartitionArchiveAuditRow, PartitionArchiveAuditWriter,
    partition_archive_audit_create_ddl, partition_archive_audit_self_heal_ddl,
};
use crate::raw_frame_upload::{RAW_FRAME_S3_PREFIX, UploadMarker};
use crate::ws_frame_spill::{WAL_RECEIPT_UNKNOWN_NANOS, plausible_receipt_nanos};

/// `table_name` of every row this module writes.
pub const RAW_FRAME_RECEIPT_LABEL: &str = RAW_FRAME_S3_PREFIX;

/// Rows held while QuestDB is away: about three weeks of files.
pub const MAX_WAITING_RECEIPTS: usize = 4_096;

/// Rows sent in one flush.
const RECEIPT_BATCH: usize = 256;

/// How often waiting rows are written.
const RECEIPT_WRITE_INTERVAL_SECS: u64 = 60;

/// Receipts refused because the queue was full. Local `/metrics` only.
pub const RECEIPT_OVERFLOW_COUNTER: &str = "tv_raw_frame_receipt_overflow_total";

const READ_BUFFER_BYTES: usize = 256 * 1024;

/// What one segment holds, read from its record headers. No CRC is checked:
/// this describes the file, the raw SHA-256 vouches for its bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SegmentContents {
    /// Whole records.
    pub messages: u64,
    /// Smallest and largest message number (`None` before the v2 format).
    pub seq_range: Option<(u64, u64)>,
    /// Earliest and latest arrival, UTC nanos (`None` before the v3 format).
    pub receipt_range: Option<(i64, i64)>,
    /// Every byte belonged to a whole record.
    pub whole: bool,
}

struct RecordHeader {
    header_bytes: u64,
    frame_len: u32,
    seq: Option<u64>,
    receipt: Option<i64>,
}

fn read_array<const N: usize>(r: &mut impl Read) -> Option<[u8; N]> {
    let mut out = [0u8; N];
    r.read_exact(&mut out).ok()?;
    Some(out)
}

/// One record header: `magic(4) type(1) [seq(8)] [receipt(8)] [endpoint(1)]
/// len(4)`, by format version.
fn read_header(r: &mut impl Read) -> Option<RecordHeader> {
    let head: [u8; 5] = read_array(r)?;
    let version = match &head[..4] {
        b"TVW1" => 1,
        b"TVW2" => 2,
        b"TVW3" => 3,
        b"TVW4" => 4,
        _ => return None,
    };
    let mut header_bytes = 9;
    let mut seq = None;
    let mut receipt = None;
    if version >= 2 {
        seq = Some(u64::from_le_bytes(read_array(r)?));
        header_bytes += 8;
    }
    if version >= 3 {
        let at = plausible_receipt_nanos(i64::from_le_bytes(read_array(r)?));
        receipt = (at != WAL_RECEIPT_UNKNOWN_NANOS).then_some(at);
        header_bytes += 8;
    }
    if version >= 4 {
        let _endpoint: [u8; 1] = read_array(r)?;
        header_bytes += 1;
    }
    Some(RecordHeader {
        header_bytes,
        frame_len: u32::from_le_bytes(read_array(r)?),
        seq,
        receipt,
    })
}

const RECORD_CRC_BYTES: u64 = 4;

fn widen<T: Ord + Copy>(range: &mut Option<(T, T)>, v: T) {
    *range = Some(range.map_or((v, v), |(lo, hi)| (lo.min(v), hi.max(v))));
}

/// Walks one segment's record headers, up to the first damaged one. `None`
/// when the file cannot be opened. O(records), cold.
#[must_use]
pub fn read_segment_contents(path: &Path) -> Option<SegmentContents> {
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut r = BufReader::with_capacity(READ_BUFFER_BYTES, file);
    let mut out = SegmentContents::default();
    let mut offset = 0u64;
    while offset < len {
        let Some(h) = read_header(&mut r) else { break };
        let skip = u64::from(h.frame_len) + RECORD_CRC_BYTES;
        let end = offset + h.header_bytes + skip;
        if end > len {
            break;
        }
        let Ok(skip) = i64::try_from(skip) else { break };
        if r.seek_relative(skip).is_err() {
            break;
        }
        offset = end;
        out.messages += 1;
        if let Some(seq) = h.seq {
            widen(&mut out.seq_range, seq);
        }
        if let Some(receipt) = h.receipt {
            widen(&mut out.receipt_range, receipt);
        }
    }
    out.whole = offset == len;
    Some(out)
}

fn ist_text(utc_nanos: i64) -> String {
    chrono::DateTime::from_timestamp_nanos(utc_nanos.saturating_add(IST_UTC_OFFSET_NANOS))
        .format("%Y-%m-%dT%H:%M:%S%.3f")
        .to_string()
}

fn detail_text(marker: &UploadMarker, contents: Option<&SegmentContents>) -> String {
    let mut out = String::new();
    let seqs = contents
        .and_then(|c| c.seq_range)
        .or(marker.first_frame_seq.map(|s| (s, 0)));
    match seqs {
        Some((first, 0)) => out.push_str(&format!("first_seq={first} ")),
        Some((first, last)) => out.push_str(&format!("first_seq={first} last_seq={last} ")),
        None => {}
    }
    if let Some((first, last)) = contents.and_then(|c| c.receipt_range) {
        out.push_str(&format!(
            "first_ist={} last_ist={} ",
            ist_text(first),
            ist_text(last)
        ));
    }
    if contents.is_some_and(|c| !c.whole) {
        out.push_str("damaged_tail=true ");
    }
    out.push_str(&format!("raw_sha256={}", marker.raw_sha256));
    out
}

fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn receipt_row(
    segment_name: &str,
    marker: &UploadMarker,
    outcome: ArchiveOutcome,
    contents: Option<&SegmentContents>,
    ts_ist_nanos: i64,
) -> PartitionArchiveAuditRow {
    PartitionArchiveAuditRow {
        ts_ist_nanos,
        table_name: RAW_FRAME_RECEIPT_LABEL.to_string(),
        partition_name: segment_name.to_string(),
        outcome,
        rows_archived: contents.map_or(0, |c| to_i64(c.messages)),
        csv_bytes: to_i64(marker.raw_len),
        gzip_bytes: to_i64(marker.gzip_len),
        gzip_sha256: marker.gzip_sha256.clone(),
        s3_key: marker.key.clone(),
        detail: detail_text(marker, contents),
    }
}

/// Rows waiting for QuestDB, oldest first, bounded.
struct Waiting {
    rows: VecDeque<PartitionArchiveAuditRow>,
}

impl Waiting {
    const fn new() -> Self {
        Self {
            rows: VecDeque::new(),
        }
    }

    /// `false` when the queue is full and the row was refused.
    fn push(&mut self, row: PartitionArchiveAuditRow) -> bool {
        if self.rows.len() >= MAX_WAITING_RECEIPTS {
            return false;
        }
        self.rows.push_back(row);
        true
    }

    fn take_batch(&mut self) -> Vec<PartitionArchiveAuditRow> {
        let n = self.rows.len().min(RECEIPT_BATCH);
        self.rows.drain(..n).collect()
    }

    /// Puts a batch that did not land back at the front, in order.
    fn put_back(&mut self, batch: Vec<PartitionArchiveAuditRow>) {
        for row in batch.into_iter().rev() {
            self.rows.push_front(row);
        }
    }
}

static WAITING: Mutex<Waiting> = Mutex::new(Waiting::new());

fn queue(row: PartitionArchiveAuditRow) {
    let kept = WAITING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(row);
    if !kept {
        metrics::counter!(RECEIPT_OVERFLOW_COUNTER).increment(1);
    }
}

fn now_ist_nanos() -> i64 {
    chrono::Utc::now()
        .timestamp_nanos_opt()
        .unwrap_or(0)
        .saturating_add(IST_UTC_OFFSET_NANOS)
}

/// Queues the receipt of one verified copy.
pub(crate) fn note_copied(
    segment_name: &str,
    marker: &UploadMarker,
    contents: Option<&SegmentContents>,
) {
    queue(receipt_row(
        segment_name,
        marker,
        ArchiveOutcome::Verified,
        contents,
        now_ist_nanos(),
    ));
}

/// Queues the receipt of one local file removed after its copy was verified.
pub(crate) fn note_removed(segment_name: &str, marker: &UploadMarker) {
    queue(receipt_row(
        segment_name,
        marker,
        ArchiveOutcome::Dropped,
        None,
        now_ist_nanos(),
    ));
}

/// Takes the waiting rows of one segment out of the queue, outcomes only.
#[cfg(test)]
// TEST-EXEMPT: test support only; it empties the queue the tests read.
pub(crate) fn take_waiting_for_test(segment_name: &str) -> Vec<ArchiveOutcome> {
    let mut waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut taken = Vec::new();
    waiting.rows.retain(|r| {
        let other = r.partition_name != segment_name;
        if !other {
            taken.push(r.outcome);
        }
        other
    });
    taken
}

/// Writes one batch; the rows go back to `waiting` when QuestDB does not
/// acknowledge them. Returns how many landed.
fn write_batch(
    waiting: &Mutex<Waiting>,
    writer: &mut PartitionArchiveAuditWriter,
) -> anyhow::Result<usize> {
    let batch = waiting
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take_batch();
    let appended: anyhow::Result<()> = batch.iter().try_for_each(|row| writer.append_row(row));
    match appended.and_then(|()| writer.flush()) {
        Ok(()) => Ok(batch.len()),
        Err(err) => {
            writer.discard_pending();
            waiting
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .put_back(batch);
            Err(err)
        }
    }
}

/// Creates the audit table with its DEDUP key if the archiver has not yet, so
/// a row never makes QuestDB invent the table. `true` when every statement was
/// accepted.
async fn ensure_table(questdb: &QuestDbConfig) -> bool {
    let Ok(client) = crate::http_client::shared_probe_client() else {
        return false;
    };
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let mut statements = vec![partition_archive_audit_create_ddl()];
    statements.extend(partition_archive_audit_self_heal_ddl());
    for ddl in statements {
        let sent = client
            .get(&url)
            .query(&[("query", ddl.as_str())])
            .send()
            .await;
        if !sent.is_ok_and(|r| r.status().is_success()) {
            return false;
        }
    }
    true
}

static WRITER_SPAWNED: AtomicBool = AtomicBool::new(false);

/// Starts the once-a-minute writer task, once per process. Returns whether
/// this call started it.
// TEST-EXEMPT: a tokio timer loop over the tested `write_batch` and `ensure_table`.
pub fn spawn_raw_frame_receipt_writer_once(questdb: &QuestDbConfig) -> bool {
    if WRITER_SPAWNED.swap(true, Ordering::AcqRel) {
        return false;
    }
    metrics::counter!(RECEIPT_OVERFLOW_COUNTER).increment(0);
    let questdb = questdb.clone();
    drop(tokio::spawn(async move {
        let mut ensured = false;
        let mut failing = false;
        loop {
            tokio::time::sleep(Duration::from_secs(RECEIPT_WRITE_INTERVAL_SECS)).await;
            let idle = WAITING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .rows
                .is_empty();
            if idle {
                continue;
            }
            if !ensured {
                ensured = ensure_table(&questdb).await;
            }
            let written = if ensured {
                write_batch(&WAITING, &mut PartitionArchiveAuditWriter::new(&questdb))
            } else {
                Err(anyhow::anyhow!("the receipt table is not ready"))
            };
            match written {
                Ok(rows) => {
                    failing = false;
                    debug!(rows, "raw safe-log receipts written");
                }
                Err(err) => {
                    if !failing {
                        warn!(
                            code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                            source = "raw_frame_receipt",
                            error = %format!("{err:#}"),
                            "receipts of raw safe-log files are waiting for QuestDB; the \
                             copies and deletes themselves are not affected"
                        );
                    }
                    failing = true;
                }
            }
        }
    }));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker() -> UploadMarker {
        UploadMarker {
            version: 1,
            bucket: "b".to_string(),
            key: "raw-frames/2026-12-24/x.wal.gz".to_string(),
            gzip_sha256: "gz".to_string(),
            gzip_len: 10,
            raw_sha256: "raw".to_string(),
            raw_len: 100,
            raw_mtime_secs: 0,
            first_frame_seq: Some(7),
            raw_file: None,
        }
    }

    /// 2026-12-24 10:15:00 IST in UTC nanos.
    const AT: i64 = 1_798_087_500_000_000_000;

    fn v4(seq: u64, receipt: i64, frame: &[u8]) -> Vec<u8> {
        let mut out = b"TVW4\x01".to_vec();
        out.extend(seq.to_le_bytes());
        out.extend(receipt.to_le_bytes());
        out.push(1);
        out.extend(u32::try_from(frame.len()).expect("small").to_le_bytes());
        out.extend(frame);
        out.extend([0u8; 4]);
        out
    }

    fn write(
        bytes: &[u8],
    ) -> (
        crate::audit_spill::test_support::TestDir,
        std::path::PathBuf,
    ) {
        let dir = crate::audit_spill::test_support::TestDir::new();
        let path = dir.path().join("seg.wal");
        std::fs::write(&path, bytes).expect("segment");
        (dir, path)
    }

    #[test]
    fn test_read_segment_contents_counts_every_record_and_its_ranges() {
        let mut bytes = v4(30, AT + 5, b"abc");
        bytes.extend(v4(20, AT, b""));
        bytes.extend(v4(40, AT + 9, &[9u8; 500]));
        let (_dir, path) = write(&bytes);
        assert_eq!(
            read_segment_contents(&path),
            Some(SegmentContents {
                messages: 3,
                seq_range: Some((20, 40)),
                receipt_range: Some((AT, AT + 9)),
                whole: true,
            })
        );
        // Cut inside the last record: two whole ones, and it says so.
        let (_dir, path) = write(&bytes[..bytes.len() - 1]);
        let cut = read_segment_contents(&path).expect("readable");
        assert_eq!((cut.messages, cut.whole), (2, false));
        assert_eq!(cut.seq_range, Some((20, 30)));
        assert_eq!(read_segment_contents(Path::new("/nonexistent/x")), None);
    }

    /// The walk reads what the real writer writes.
    #[test]
    fn test_read_segment_contents_reads_a_real_segment() {
        use crate::ws_frame_spill::{WalEndpoint, WsFrameSpill, WsType, next_frame_seq};
        let dir = crate::audit_spill::test_support::TestDir::new();
        let mut seqs = Vec::new();
        {
            let spill = WsFrameSpill::new(dir.path()).expect("spill");
            for i in 0..5 {
                let seq = next_frame_seq();
                seqs.push(seq);
                spill.append_with_seq_at(
                    WsType::LiveFeed,
                    vec![1u8; 16 + i],
                    seq,
                    AT,
                    WalEndpoint::MainFeed,
                );
            }
            spill.shutdown(Duration::from_secs(5));
        }
        let mut messages = 0;
        let mut range: Option<(u64, u64)> = None;
        for seg in crate::ws_frame_spill::wal_segments_in(dir.path()) {
            let c = read_segment_contents(&seg).expect("readable");
            assert!(c.whole);
            messages += c.messages;
            if let Some((lo, hi)) = c.seq_range {
                widen(&mut range, lo);
                widen(&mut range, hi);
            }
        }
        assert_eq!(messages, 5);
        assert_eq!(range, Some((seqs[0], seqs[4])));
    }

    #[test]
    fn a_copy_row_names_the_file_its_range_and_its_copy() {
        let contents = SegmentContents {
            messages: 3,
            seq_range: Some((7, 9)),
            receipt_range: Some((AT, AT + 1_000_000)),
            whole: true,
        };
        let row = receipt_row(
            "x.wal",
            &marker(),
            ArchiveOutcome::Verified,
            Some(&contents),
            5,
        );
        assert_eq!(row.table_name, "raw-frames");
        assert_eq!(row.partition_name, "x.wal");
        assert_eq!(row.outcome, ArchiveOutcome::Verified);
        assert_eq!(
            (row.rows_archived, row.csv_bytes, row.gzip_bytes),
            (3, 100, 10)
        );
        assert_eq!(
            row.detail,
            "first_seq=7 last_seq=9 first_ist=2026-12-24T10:15:00.000 \
             last_ist=2026-12-24T10:15:00.001 raw_sha256=raw"
        );
        let row = receipt_row("x.wal", &marker(), ArchiveOutcome::Dropped, None, 5);
        assert_eq!(row.detail, "first_seq=7 raw_sha256=raw");
        assert_eq!(row.s3_key, marker().key);
    }

    /// A database that does not answer keeps every row, in order.
    #[test]
    fn test_write_batch_puts_rows_back_when_the_database_is_off() {
        let waiting = Mutex::new(Waiting::new());
        for i in 0..3 {
            let row = receipt_row(&format!("{i}"), &marker(), ArchiveOutcome::Dropped, None, i);
            assert!(waiting.lock().expect("lock").push(row));
        }
        let mut writer = PartitionArchiveAuditWriter::for_test();
        assert!(write_batch(&waiting, &mut writer).is_err());
        assert_eq!(writer.pending(), 0);
        let names: Vec<String> = waiting
            .lock()
            .expect("lock")
            .rows
            .iter()
            .map(|r| r.partition_name.clone())
            .collect();
        assert_eq!(names, ["0", "1", "2"]);
    }

    #[test]
    fn the_queue_is_bounded() {
        let mut waiting = Waiting::new();
        let row = receipt_row("x", &marker(), ArchiveOutcome::Dropped, None, 1);
        for _ in 0..MAX_WAITING_RECEIPTS {
            assert!(waiting.push(row.clone()));
        }
        assert!(!waiting.push(row));
        assert_eq!(waiting.take_batch().len(), RECEIPT_BATCH);
    }

    /// Another test may have started it first, so only the second call is
    /// judged.
    #[tokio::test]
    async fn test_spawn_raw_frame_receipt_writer_once_starts_one_writer() {
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let _first = spawn_raw_frame_receipt_writer_once(&cfg);
        assert!(!spawn_raw_frame_receipt_writer_once(&cfg));
    }

    #[test]
    fn test_note_copied_and_note_removed_queue_one_row_each() {
        let name = "note-test-segment.wal";
        note_copied(name, &marker(), None);
        note_removed(name, &marker());
        let mut waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
        let outcomes: Vec<ArchiveOutcome> = waiting
            .rows
            .iter()
            .filter(|r| r.partition_name == name)
            .map(|r| r.outcome)
            .collect();
        waiting.rows.retain(|r| r.partition_name != name);
        assert_eq!(
            outcomes,
            [ArchiveOutcome::Verified, ArchiveOutcome::Dropped]
        );
    }
}
