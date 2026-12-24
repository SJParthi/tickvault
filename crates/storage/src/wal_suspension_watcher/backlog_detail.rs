//! The slowest table's name and the resume attempts, for the per-minute host
//! row (2026-12-24).
//!
//! `host_capacity_minute` stored only the largest apply lag, so the history
//! could not say WHICH table was slow or when the app tried to resume one. The
//! watcher publishes both here once a minute; the `tv-telemetry` thread reads
//! them when it closes a minute.
//!
//! Limit: a minute row is written to QuestDB, so while QuestDB itself is down
//! the log is still the only record.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use super::WalTableRow;

/// Longest table name kept. Every table in this product is shorter; a longer
/// one is cut at a character boundary.
const TABLE_LABEL_BYTES: usize = 64;

/// A table name held inline, so the minute row stays `Copy` and the telemetry
/// thread allocates nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TableLabel {
    bytes: [u8; TABLE_LABEL_BYTES],
    len: u8,
}

impl TableLabel {
    /// `name`, cut to [`TABLE_LABEL_BYTES`] at a character boundary.
    #[must_use]
    pub fn new(name: &str) -> Self {
        let mut end = name.len().min(TABLE_LABEL_BYTES);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        let mut bytes = [0u8; TABLE_LABEL_BYTES];
        bytes[..end].copy_from_slice(&name.as_bytes()[..end]);
        Self {
            bytes,
            // At most TABLE_LABEL_BYTES (64), so this never saturates.
            len: u8::try_from(end).unwrap_or(u8::MAX),
        }
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..usize::from(self.len))
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
    }
}

impl std::fmt::Debug for TableLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

static SLOWEST_TABLE: Mutex<Option<TableLabel>> = Mutex::new(None);
static RESUME_ATTEMPTS: ResumeAttempts = ResumeAttempts(AtomicU64::new(0));

/// `RESUME WAL` statements sent since the last minute row took the count.
struct ResumeAttempts(AtomicU64);

impl ResumeAttempts {
    fn note(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn take(&self) -> u64 {
        self.0.swap(0, Ordering::Relaxed)
    }
}

/// The table with the largest apply lag in `rows`; `None` when every table is
/// caught up. The first one wins a tie. O(tables).
#[must_use]
pub fn slowest_table(rows: &[WalTableRow]) -> Option<TableLabel> {
    let mut worst: Option<(i64, &str)> = None;
    for row in rows {
        if let (Some(seq), Some(writer)) = (row.sequencer_txn, row.writer_txn) {
            let lag = seq.saturating_sub(writer);
            if lag > worst.map_or(0, |(w, _)| w) {
                worst = Some((lag, &row.name));
            }
        }
    }
    worst.map(|(_, name)| TableLabel::new(name))
}

/// Publishes the slowest table of one poll; `None` when no table waits or the
/// poll could not tell.
pub fn publish_slowest_table(table: Option<TableLabel>) {
    *SLOWEST_TABLE.lock().unwrap_or_else(PoisonError::into_inner) = table;
}

/// The last published slowest table.
#[must_use]
pub fn published_slowest_table() -> Option<TableLabel> {
    *SLOWEST_TABLE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Counts one `RESUME WAL` that may have reached QuestDB, whatever it
/// answered. One that never left (no connection) is not counted.
pub fn note_resume_attempt() {
    RESUME_ATTEMPTS.note();
}

/// The attempts counted since the last call. One reader: the minute row.
pub fn take_resume_attempts() -> u64 {
    RESUME_ATTEMPTS.take()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, seq: Option<i64>, writer: Option<i64>) -> WalTableRow {
        WalTableRow {
            name: name.to_string(),
            suspended: false,
            writer_txn: writer,
            sequencer_txn: seq,
            error_tag: None,
            error_message: None,
        }
    }

    #[test]
    fn test_slowest_table_names_the_largest_lag_and_nothing_when_level() {
        let rows = [
            row("ticks", Some(10), Some(9)),
            row("market_depth_book", Some(900), Some(100)),
            row("candles_1m", None, Some(1)),
        ];
        assert_eq!(
            slowest_table(&rows).map(|t| t.as_str().to_string()),
            Some("market_depth_book".to_string())
        );
        assert_eq!(slowest_table(&[row("ticks", Some(9), Some(9))]), None);
        assert_eq!(slowest_table(&[]), None);
    }

    #[test]
    fn test_table_label_new_and_as_str_round_trip_and_cut_on_a_boundary() {
        assert_eq!(TableLabel::new("ticks").as_str(), "ticks");
        assert_eq!(TableLabel::new("").as_str(), "");
        let long = format!("{}é", "a".repeat(TABLE_LABEL_BYTES - 1));
        assert_eq!(
            TableLabel::new(&long).as_str(),
            "a".repeat(TABLE_LABEL_BYTES - 1)
        );
        assert_eq!(format!("{:?}", TableLabel::new("ticks")), "\"ticks\"");
    }

    /// The counter behind `note_resume_attempt` and `take_resume_attempts`,
    /// on its own instance: other tests move the process-wide one.
    #[test]
    fn test_note_resume_attempt_and_take_resume_attempts_count_once_each() {
        let attempts = ResumeAttempts(AtomicU64::new(0));
        assert_eq!(attempts.take(), 0);
        attempts.note();
        attempts.note();
        assert_eq!(attempts.take(), 2);
        assert_eq!(attempts.take(), 0, "taken once");
    }

    /// One test owns this global, so no other test races it.
    #[test]
    fn test_publish_slowest_table_and_published_slowest_table_round_trip() {
        publish_slowest_table(Some(TableLabel::new("ticks")));
        assert_eq!(
            published_slowest_table().map(|t| t.as_str().to_string()),
            Some("ticks".to_string())
        );
        publish_slowest_table(None);
        assert_eq!(published_slowest_table(), None);
    }
}
