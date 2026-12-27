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
use tracing::{debug, error, warn};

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

/// Receipts dropped because encoding failed or QuestDB permanently rejected the
/// individual row (HTTP 4xx). Local `/metrics` only.
const RECEIPT_POISON_DROPPED_COUNTER: &str = "tv_raw_frame_receipt_poison_dropped_total";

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

/// True when an ILP flush error looks like a transient server-side 5xx or 429
/// outage rather than a permanent per-row 4xx rejection.
fn is_likely_transient_server_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("429")
        || lower.contains("internal server error")
        || lower.contains("service unavailable")
        || lower.contains("gateway timeout")
        || lower.contains("too many requests")
        || lower.contains("disk full")
        || lower.contains("temporarily unavailable")
}

/// True when a `ServerFlushError` carries an explicit QuestDB 4xx / row-level
/// rejection message so even a single-row batch can drop its poison pill
/// instead of wedging the queue forever.
fn is_explicit_4xx_row_rejection(msg: &str) -> bool {
    if is_likely_transient_server_error(msg) {
        return false;
    }
    let lower = msg.to_ascii_lowercase();
    lower.contains("line:")
        || lower.contains("code: invalid")
        || lower.contains("invalid")
        || lower.contains("could not parse")
        || lower.contains("malformed")
        || lower.contains("bad row")
        || lower.contains("bad line")
        || lower.contains("cannot cast")
        || lower.contains("400")
        || lower.contains("422")
        || lower.contains("poison")
}

/// True when `err` wraps a `questdb::Error` with `ErrorCode::ServerFlushError`
/// and does not look like a transient 5xx / 429 response.
fn is_candidate_row_rejection(err: &anyhow::Error) -> bool {
    err.downcast_ref::<questdb::Error>().is_some_and(|e| {
        e.code() == questdb::ErrorCode::ServerFlushError
            && !is_likely_transient_server_error(e.msg())
    })
}

fn log_and_count_poison_row(
    row: &PartitionArchiveAuditRow,
    stage: &'static str,
    err: &anyhow::Error,
) {
    metrics::counter!(RECEIPT_POISON_DROPPED_COUNTER).increment(1);
    error!(
        code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
        source = "raw_frame_receipt_poison",
        stage,
        partition_name = %row.partition_name,
        outcome = row.outcome.as_str(),
        error = %format!("{err:#}"),
        "raw safe-log receipt row dropped as poison pill so remaining receipts are not blocked; \
         S3 marker and object remain ground truth"
    );
}

/// Writes one batch; rows go back to `waiting` on transient errors or WAL
/// suspicion, while unencodable or server-rejected poison rows are isolated,
/// logged, counted, and dropped so they cannot deadlock the queue. Returns how
/// many rows landed.
fn write_batch(
    waiting: &Mutex<Waiting>,
    writer: &mut PartitionArchiveAuditWriter,
) -> anyhow::Result<usize> {
    write_batch_with_watermark(
        waiting,
        writer,
        crate::wal_applied_watermark::applied_watermark(),
    )
}

fn write_batch_with_watermark(
    waiting: &Mutex<Waiting>,
    writer: &mut PartitionArchiveAuditWriter,
    wm: &crate::wal_applied_watermark::AppliedWatermark,
) -> anyhow::Result<usize> {
    if wm.is_sink_suspect() {
        anyhow::bail!("raw_frame_receipt: QuestDB WAL sink is suspect — keeping receipts queued");
    }
    let batch = waiting
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take_batch();
    if batch.is_empty() {
        return Ok(0);
    }

    // Encode rows individually: PartitionArchiveAuditWriter::append_row rewinds
    // its buffer marker on error, so skipping a single poison row leaves the
    // rest of the batch intact.
    let mut accepted = Vec::with_capacity(batch.len());
    for row in batch {
        match writer.append_row(&row) {
            Ok(()) => accepted.push(row),
            Err(err) => log_and_count_poison_row(&row, "encode", &err),
        }
    }
    if accepted.is_empty() {
        return Ok(0);
    }

    let pre_episode = wm.suspect_episode_count();
    if wm.is_sink_suspect() {
        writer.discard_pending();
        waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put_back(accepted);
        anyhow::bail!(
            "raw_frame_receipt: QuestDB WAL sink became suspect before flush — requeued receipts"
        );
    }

    match writer.flush() {
        Ok(()) => {
            if wm.is_sink_suspect() || wm.suspect_episode_count() != pre_episode {
                waiting
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .put_back(accepted);
                anyhow::bail!(
                    "raw_frame_receipt: QuestDB WAL sink became suspect during flush — \
                     requeued receipts for idempotent retry"
                );
            }
            Ok(accepted.len())
        }
        Err(err) => {
            writer.discard_pending();
            if !is_candidate_row_rejection(&err) {
                waiting
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .put_back(accepted);
                return Err(err);
            }
            isolate_rejected_batch(waiting, writer, wm, accepted, err)
        }
    }
}

/// Isolates permanent 4xx poison rows one-by-one after a batch `ServerFlushError`.
/// A row is only dropped when either (a) another row in the same pass succeeded
/// on QuestDB (proving QuestDB is healthy and this row is rejected) or (b) the
/// server error explicitly names a 4xx / parse / invalid-row rejection. If all
/// rows fail with an ambiguous server error or a transport/WAL fault interrupts
/// isolation, unconfirmed rows are returned to `waiting`.
fn isolate_rejected_batch(
    waiting: &Mutex<Waiting>,
    writer: &mut PartitionArchiveAuditWriter,
    wm: &crate::wal_applied_watermark::AppliedWatermark,
    accepted: Vec<PartitionArchiveAuditRow>,
    batch_err: anyhow::Error,
) -> anyhow::Result<usize> {
    let mut landed = 0usize;
    let mut rejected: Vec<(PartitionArchiveAuditRow, anyhow::Error)> = Vec::new();
    let mut requeue: Vec<PartitionArchiveAuditRow> = Vec::new();
    let mut interrupted_err: Option<anyhow::Error> = None;

    let mut iter = accepted.into_iter();
    while let Some(row) = iter.next() {
        if wm.is_sink_suspect() {
            requeue.push(row);
            requeue.extend(iter);
            interrupted_err = Some(anyhow::anyhow!(
                "raw_frame_receipt: QuestDB WAL sink became suspect during row isolation"
            ));
            break;
        }
        if let Err(enc_err) = writer.append_row(&row) {
            log_and_count_poison_row(&row, "encode_retry", &enc_err);
            continue;
        }
        let pre_episode = wm.suspect_episode_count();
        match writer.flush() {
            Ok(()) => {
                if wm.is_sink_suspect() || wm.suspect_episode_count() != pre_episode {
                    requeue.push(row);
                    requeue.extend(iter);
                    interrupted_err = Some(anyhow::anyhow!(
                        "raw_frame_receipt: QuestDB WAL sink became suspect during single-row flush"
                    ));
                    break;
                }
                landed += 1;
            }
            Err(row_err) => {
                writer.discard_pending();
                if is_candidate_row_rejection(&row_err) {
                    rejected.push((row, row_err));
                } else {
                    requeue.push(row);
                    requeue.extend(iter);
                    interrupted_err = Some(row_err);
                    break;
                }
            }
        }
    }

    let mut dropped_any = false;
    let mut unconfirmed_requeue = Vec::new();
    for (row, row_err) in rejected {
        let explicit = row_err
            .downcast_ref::<questdb::Error>()
            .is_some_and(|e| is_explicit_4xx_row_rejection(e.msg()));
        if landed > 0 || explicit {
            log_and_count_poison_row(&row, "server_4xx", &row_err);
            dropped_any = true;
        } else {
            unconfirmed_requeue.push(row);
        }
    }
    unconfirmed_requeue.extend(requeue);

    if !unconfirmed_requeue.is_empty() {
        waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put_back(unconfirmed_requeue);
    }

    if let Some(err) = interrupted_err {
        return Err(err);
    }
    if landed > 0 || dropped_any {
        Ok(landed)
    } else {
        Err(batch_err)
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
    metrics::counter!(RECEIPT_POISON_DROPPED_COUNTER).increment(0);
    let questdb = questdb.clone();
    drop(tokio::spawn(async move {
        let mut ensured = false;
        let mut failing = false;
        let mut writer = PartitionArchiveAuditWriter::new(&questdb);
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
                write_batch(&WAITING, &mut writer)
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

    #[test]
    fn test_wave42_raw_frame_receipt_skips_poison_pill_row() {
        use std::io::{Read as _, Write as _};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::wal_applied_watermark::AppliedWatermark;

        // Stub ILP-HTTP server: rejects any request body containing "poison.wal"
        // with HTTP 400 (simulating a single server-rejected poison pill in a batch),
        // returns HTTP 500 when body contains "boom500.wal", and accepts everything
        // else with HTTP 204.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let req_count = Arc::new(AtomicUsize::new(0));
        let landed_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let req_srv = Arc::clone(&req_count);
        let landed_srv = Arc::clone(&landed_bodies);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end: Option<usize> = None;
                let mut content_len: usize = 0;
                loop {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && raw.len() >= end + content_len
                    {
                        break;
                    }
                }
                if raw.is_empty() {
                    continue;
                }
                req_srv.fetch_add(1, Ordering::SeqCst);
                let text = String::from_utf8_lossy(&raw).into_owned();
                let boom_body = r#"{"error":"boom"}"#;
                let bad_body = r#"{"code":"invalid","message":"bad row","line":1}"#;
                let resp = if text.contains("boom500.wal") {
                    format!(
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{boom_body}",
                        boom_body.len()
                    )
                } else if text.contains("poison.wal") {
                    format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bad_body}",
                        bad_body.len()
                    )
                } else {
                    landed_srv
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(text);
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned()
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: port,
            pg_port: 1,
            ilp_port: 1,
        };
        let mut writer = PartitionArchiveAuditWriter::new(&cfg);
        let wm = AppliedWatermark::new_for_tests();

        // 1. Encode poison pill (invalid negative timestamp) is skipped while valid
        //    neighbors in the same batch succeed.
        let waiting = Mutex::new(Waiting::new());
        {
            let mut q = waiting.lock().expect("lock");
            assert!(q.push(receipt_row(
                "good_encode_1.wal",
                &marker(),
                ArchiveOutcome::Verified,
                None,
                1,
            )));
            assert!(q.push(receipt_row(
                "bad_ts.wal",
                &marker(),
                ArchiveOutcome::Verified,
                None,
                -1, // TimestampNanos(-1) fails ILP encode
            )));
            assert!(q.push(receipt_row(
                "good_encode_2.wal",
                &marker(),
                ArchiveOutcome::Dropped,
                None,
                2,
            )));
        }
        let landed = write_batch_with_watermark(&waiting, &mut writer, &wm)
            .expect("encode poison row skipped, good rows land");
        assert_eq!(landed, 2);
        assert!(waiting.lock().expect("lock").rows.is_empty());

        // 2. Server HTTP 400 batch rejection isolates rows individually: drops
        //    only `poison.wal` while `good_4xx_a.wal` and `good_4xx_b.wal` land!
        {
            let mut q = waiting.lock().expect("lock");
            assert!(q.push(receipt_row(
                "good_4xx_a.wal",
                &marker(),
                ArchiveOutcome::Verified,
                None,
                10,
            )));
            assert!(q.push(receipt_row(
                "poison.wal",
                &marker(),
                ArchiveOutcome::Verified,
                None,
                11,
            )));
            assert!(q.push(receipt_row(
                "good_4xx_b.wal",
                &marker(),
                ArchiveOutcome::Dropped,
                None,
                12,
            )));
        }
        let landed = write_batch_with_watermark(&waiting, &mut writer, &wm)
            .expect("4xx poison row isolated and dropped");
        assert_eq!(landed, 2);
        assert!(
            waiting.lock().expect("lock").rows.is_empty(),
            "queue must drain past the 4xx poison pill instead of deadlocking"
        );
        let all_landed = landed_bodies.lock().expect("landed").join("\n");
        assert!(all_landed.contains("good_4xx_a.wal"));
        assert!(all_landed.contains("good_4xx_b.wal"));
        assert!(!all_landed.contains("poison.wal"));

        // 3. Transient HTTP 500 keeps all rows in the queue in order.
        {
            let mut q = waiting.lock().expect("lock");
            assert!(q.push(receipt_row(
                "boom500.wal",
                &marker(),
                ArchiveOutcome::Verified,
                None,
                20,
            )));
        }
        assert!(write_batch_with_watermark(&waiting, &mut writer, &wm).is_err());
        assert_eq!(
            waiting.lock().expect("lock").rows.len(),
            1,
            "HTTP 500 must retain rows for retry"
        );

        // 4. WAL sink suspect blocks flush before sending any HTTP request.
        wm.note_questdb_probe(false);
        let before_reqs = req_count.load(Ordering::SeqCst);
        assert!(write_batch_with_watermark(&waiting, &mut writer, &wm).is_err());
        assert_eq!(
            req_count.load(Ordering::SeqCst),
            before_reqs,
            "suspect WAL must skip HTTP POST completely"
        );
        assert_eq!(waiting.lock().expect("lock").rows.len(), 1);
    }

    #[test]
    fn test_wave45_read_segment_contents_tvw1_to_tvw4_and_truncation() {
        let dir = std::env::temp_dir().join(format!(
            "tv-w45-raw-receipt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir dir");

        // Build one valid record for each magic version: TVW1, TVW2, TVW3, TVW4.
        let mut buf = Vec::new();
        // TVW1: magic(4) + type(1) + len(4) + payload(2) + crc(4)
        buf.extend_from_slice(b"TVW1");
        buf.push(1);
        buf.extend_from_slice(&2_u32.to_le_bytes());
        buf.extend_from_slice(b"ab");
        buf.extend_from_slice(&0_u32.to_le_bytes());
        // TVW2: magic(4) + type(1) + seq(8) + len(4) + payload(1) + crc(4)
        buf.extend_from_slice(b"TVW2");
        buf.push(1);
        buf.extend_from_slice(&10_u64.to_le_bytes());
        buf.extend_from_slice(&1_u32.to_le_bytes());
        buf.push(b'c');
        buf.extend_from_slice(&0_u32.to_le_bytes());
        // TVW3: magic(4) + type(1) + seq(8) + receipt(8) + len(4) + payload(1) + crc(4)
        let ts_ok: i64 = 1_793_298_660_000_000_000;
        buf.extend_from_slice(b"TVW3");
        buf.push(1);
        buf.extend_from_slice(&20_u64.to_le_bytes());
        buf.extend_from_slice(&ts_ok.to_le_bytes());
        buf.extend_from_slice(&1_u32.to_le_bytes());
        buf.push(b'd');
        buf.extend_from_slice(&0_u32.to_le_bytes());
        // TVW4: magic(4) + type(1) + seq(8) + receipt(8) + endpoint(1) + len(4) + payload(1) + crc(4)
        buf.extend_from_slice(b"TVW4");
        buf.push(1);
        buf.extend_from_slice(&30_u64.to_le_bytes());
        buf.extend_from_slice(&(ts_ok + 1_000).to_le_bytes());
        buf.push(0);
        buf.extend_from_slice(&1_u32.to_le_bytes());
        buf.push(b'e');
        buf.extend_from_slice(&0_u32.to_le_bytes());

        let ok_path = dir.join("all_versions.wal");
        std::fs::write(&ok_path, &buf).expect("write wal");
        let parsed = read_segment_contents(&ok_path).expect("parse all versions");
        assert!(parsed.whole);
        assert_eq!(parsed.messages, 4);
        assert_eq!(parsed.seq_range, Some((10, 30)));
        assert_eq!(parsed.receipt_range, Some((ts_ok, ts_ok + 1_000)));

        // Truncated trailing TVW4 record sets whole = false while preserving intact prefix.
        let mut trunc = buf.clone();
        trunc.extend_from_slice(b"TVW4\x01");
        trunc.extend_from_slice(&40_u64.to_le_bytes());
        trunc.extend_from_slice(&ts_ok.to_le_bytes());
        trunc.push(0);
        trunc.extend_from_slice(&500_u32.to_le_bytes());
        let trunc_path = dir.join("trunc.wal");
        std::fs::write(&trunc_path, &trunc).expect("write trunc");
        let parsed_trunc = read_segment_contents(&trunc_path).expect("parse trunc");
        assert!(!parsed_trunc.whole);
        assert_eq!(parsed_trunc.messages, 4);

        // Missing file returns None.
        assert!(read_segment_contents(&dir.join("missing.wal")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_wave45_ensure_table_and_flush_isolated_rows_edge_branches() {
        use std::io::{Read as _, Write as _};

        // 1. ensure_table returns true when every DDL GET returns 200 OK.
        let expected_ddls = 1 + partition_archive_audit_self_heal_ddl().len();
        let ok_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ok");
        let ok_port = ok_listener.local_addr().expect("addr").port();
        let ok_srv = std::thread::spawn(move || {
            for _ in 0..expected_ddls {
                let Ok((mut stream, _)) = ok_listener.accept() else {
                    break;
                };
                let mut req = [0u8; 4096];
                let _ = stream.read(&mut req);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            }
        });
        let ok_cfg = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: ok_port,
            pg_port: 1,
            ilp_port: 1,
        };
        assert!(ensure_table(&ok_cfg).await);
        let _ = ok_srv.join();

        // 2. ensure_table returns false on HTTP 500 error.
        let err_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind err");
        let err_port = err_listener.local_addr().expect("addr").port();
        let err_srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = err_listener.accept() {
                let mut req = [0u8; 4096];
                let _ = stream.read(&mut req);
                let _ = stream.write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail",
                );
            }
        });
        let err_cfg = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: err_port,
            pg_port: 1,
            ilp_port: 1,
        };
        assert!(!ensure_table(&err_cfg).await);
        let _ = err_srv.join();

        // 3. isolate_rejected_batch: when WAL becomes suspect before flushing, all rows are
        //    requeued cleanly and Err is returned.
        let waiting = Mutex::new(Waiting::new());
        let wm = crate::wal_applied_watermark::AppliedWatermark::new_for_tests();
        wm.note_questdb_probe(false);
        let dummy_cfg = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let mut writer = PartitionArchiveAuditWriter::new(&dummy_cfg);
        let rows = vec![
            receipt_row("iso_a.wal", &marker(), ArchiveOutcome::Verified, None, 1),
            receipt_row("iso_b.wal", &marker(), ArchiveOutcome::Dropped, None, 2),
        ];
        let res = isolate_rejected_batch(
            &waiting,
            &mut writer,
            &wm,
            rows,
            anyhow::anyhow!("batch 400"),
        );
        assert!(res.is_err());
        assert_eq!(waiting.lock().expect("lock").rows.len(), 2);

        // 4. isolate_rejected_batch: when WAL is healthy but single-row flush hits a
        //    connection-refused (non-4xx) error, remaining rows are requeued.
        let waiting2 = Mutex::new(Waiting::new());
        let wm2 = crate::wal_applied_watermark::AppliedWatermark::new_for_tests();
        let dead = std::net::TcpListener::bind("127.0.0.1:0").expect("bind dead");
        let dead_port = dead.local_addr().expect("addr").port();
        drop(dead);
        let dead_cfg = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: dead_port,
            pg_port: 1,
            ilp_port: 1,
        };
        let mut dead_writer = PartitionArchiveAuditWriter::new(&dead_cfg);
        let rows2 = vec![
            receipt_row("iso_c.wal", &marker(), ArchiveOutcome::Verified, None, 3),
            receipt_row("iso_d.wal", &marker(), ArchiveOutcome::Verified, None, 4),
        ];
        let res2 = isolate_rejected_batch(
            &waiting2,
            &mut dead_writer,
            &wm2,
            rows2,
            anyhow::anyhow!("batch 400"),
        );
        assert!(res2.is_err());
        assert_eq!(waiting2.lock().expect("lock").rows.len(), 2);
    }
}
