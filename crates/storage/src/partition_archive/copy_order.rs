//! The row order an archive export was written in, and why its bytes can
//! differ from the object already at the partition's canonical key
//! (2026-12-24 audit, ids 78 and 269).
//!
//! An export table's rows can reach S3 in two orders: the DEDUP-key order
//! (the daily export, and the archiver against an existing object outside the
//! trading-day window) and QuestDB's own row order (every other archiver
//! export). The same rows in the two orders give different bytes, so a second
//! copy is written although no row changed. The order travels on
//! [`super::ExportedCsv`] so the log line and the counters name the real
//! cause instead of always blaming late rows.
//!
//! [`UnsortedFirstCopies`] remembers the canonical objects this process wrote
//! unsorted. When the drop of such a partition is withheld, the next pass
//! exports it in the same order again and reuses the object, where it used to
//! sort and store a second full copy for good. **Honest limits:** the record
//! is in memory, so after a restart the retry sorts as before; the daily
//! export still sorts such a partition and writes its own copy (the limit
//! recorded in `daily_export`).

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The order an export's rows were written in, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExportedRowOrder {
    /// QuestDB's row order: a table outside the daily export, or an export
    /// table with nothing at its canonical key yet.
    Unsorted,
    /// The table's DEDUP key.
    DedupKey,
    /// Unsorted although an object may sit at the canonical key, because no
    /// sort runs inside the trading-day window.
    UnsortedInSession,
    /// Unsorted because the sorted export failed under disk pressure.
    UnsortedFallback,
    /// Unsorted because this process wrote the canonical object unsorted.
    UnsortedRepeat,
}

impl ExportedRowOrder {
    /// The label of a second copy's cause. O(1).
    pub(super) const fn copy_cause(self) -> &'static str {
        match self {
            Self::Unsorted | Self::DedupKey | Self::UnsortedRepeat => "rows_changed",
            Self::UnsortedInSession => "unordered_in_session",
            Self::UnsortedFallback => "unordered_fallback",
        }
    }

    /// What a different object at the canonical key most likely means, in
    /// words. O(1).
    pub(super) const fn copy_detail(self) -> &'static str {
        match self {
            Self::Unsorted | Self::UnsortedRepeat => {
                "late-arriving rows changed the partition after it was copied"
            }
            Self::DedupKey => {
                "late-arriving rows changed the partition after it was copied, or the first \
                 copy was written unsorted"
            }
            Self::UnsortedInSession => {
                "this export was not sorted (no sort runs inside the trading-day window) and \
                 the first copy may be sorted, so the bytes differ even when no row changed"
            }
            Self::UnsortedFallback => {
                "this export was not sorted (the sorted export failed under disk pressure) and \
                 the first copy may be sorted, so the bytes differ even when no row changed"
            }
        }
    }
}

/// Most partitions [`UnsortedFirstCopies`] remembers; past it a retry sorts,
/// as before. An accepted DROP forgets its partition, so only kept
/// partitions stay.
const UNSORTED_FIRST_COPIES_MAX: usize = 4_096;

/// The export-table partitions whose canonical object this process uploaded
/// unsorted and whose drop is still to come. O(log n) per call, cold (at most
/// a few times per archived partition), at most
/// [`UNSORTED_FIRST_COPIES_MAX`] entries.
pub(super) struct UnsortedFirstCopies(Mutex<BTreeSet<(String, String)>>);

impl UnsortedFirstCopies {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(BTreeSet::new()))
    }

    fn entries(&self) -> MutexGuard<'_, BTreeSet<(String, String)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remembers that `table`'s `partition` sits unsorted at its canonical
    /// key.
    pub(super) fn record(&self, table: &str, partition: &str) {
        let mut entries = self.entries();
        if entries.len() < UNSORTED_FIRST_COPIES_MAX {
            entries.insert((table.to_string(), partition.to_string()));
        }
    }

    /// Whether this process wrote `partition`'s canonical object unsorted.
    pub(super) fn contains(&self, table: &str, partition: &str) -> bool {
        self.entries()
            .contains(&(table.to_string(), partition.to_string()))
    }

    /// Forgets a dropped partition.
    pub(super) fn forget(&self, table: &str, partition: &str) {
        self.entries()
            .remove(&(table.to_string(), partition.to_string()));
    }
}

/// The same bounded set, for the partitions whose last attempt failed.
pub(super) type PartitionSet = UnsortedFirstCopies;

/// Partitions whose last archive attempt in this process failed (2026-12-24
/// audit). A capped (in-session) pass tries them last.
pub(super) static FAILED_PARTITIONS: PartitionSet = PartitionSet::new();

/// `worklist` with the partitions `failed` names moved behind the others,
/// each group in its order. O(n), cold, once per capped pass.
pub(super) fn failed_last(
    worklist: Vec<(&'static str, String)>,
    failed: impl Fn(&str, &str) -> bool,
) -> Vec<(&'static str, String)> {
    let (last, mut first): (Vec<_>, Vec<_>) = worklist
        .into_iter()
        .partition(|(table, partition)| failed(table, partition));
    first.extend(last);
    first
}

/// The process's record: every archive pass builds its own archiver.
pub(super) static UNSORTED_FIRST_COPIES: UnsortedFirstCopies = UnsortedFirstCopies::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unsorted_first_copies_record_contains_and_forget() {
        let copies = UnsortedFirstCopies::new();
        assert!(!copies.contains("ticks", "2026-04-01T09"));
        copies.record("ticks", "2026-04-01T09");
        assert!(copies.contains("ticks", "2026-04-01T09"));
        assert!(!copies.contains("ticks", "2026-04-01T10"));
        assert!(!copies.contains("tick_quotes", "2026-04-01T09"));
        copies.forget("ticks", "2026-04-01T09");
        assert!(!copies.contains("ticks", "2026-04-01T09"));
        for i in 0..UNSORTED_FIRST_COPIES_MAX + 10 {
            copies.record("ticks", &i.to_string());
        }
        assert_eq!(copies.entries().len(), UNSORTED_FIRST_COPIES_MAX);
    }

    /// Regression (2026-12-24 audit, id 269): an unsorted export never blames
    /// late rows for the second copy.
    #[test]
    fn test_copy_cause_and_copy_detail_name_the_unsorted_exports() {
        for (order, cause) in [
            (ExportedRowOrder::Unsorted, "rows_changed"),
            (ExportedRowOrder::DedupKey, "rows_changed"),
            (ExportedRowOrder::UnsortedRepeat, "rows_changed"),
            (ExportedRowOrder::UnsortedInSession, "unordered_in_session"),
            (ExportedRowOrder::UnsortedFallback, "unordered_fallback"),
        ] {
            assert_eq!(order.copy_cause(), cause);
            assert_eq!(
                order.copy_detail().contains("late-arriving rows"),
                cause == "rows_changed",
                "{order:?}"
            );
        }
    }
}
