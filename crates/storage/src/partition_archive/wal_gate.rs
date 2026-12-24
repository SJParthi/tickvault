//! The write-ahead gate of the exact path: a partition is exported and dropped
//! only while its table has applied everything written to it. Cold.

use super::*;

/// Longest the pre-drop gate waits for a table that is only BEHIND to catch
/// up (2026-12-24). The candle tables commit about once a second while the
/// market is open, so one probe can land in the few milliseconds between a
/// commit and its apply: on 2026-12-24 a 145 s export of `candles_1s`
/// (461 MB gzipped) was thrown away because the table was ONE transaction
/// behind at that instant, and the partition was exported again after the
/// close. Only the wait is new: the drop still needs one probe that reads
/// `writerTxn == sequencerTxn`, and the recounts after it still run.
pub(super) const PRE_DROP_WAL_WAIT: Duration = Duration::from_secs(PRE_DROP_WAL_WAIT_SECS);
const PRE_DROP_WAL_WAIT_SECS: u64 = 10;

/// Pause between two pre-drop probes while the table is behind: about 40
/// small `wal_tables()` reads per partition at most.
pub(super) const PRE_DROP_WAL_POLL: Duration = Duration::from_millis(PRE_DROP_WAL_POLL_MILLIS);
const PRE_DROP_WAL_POLL_MILLIS: u64 = 250;

impl PartitionArchiver {
    /// Per-partition WAL-applied gate (2026-10-02). Probes `wal_tables()`
    /// fresh and returns `true` ONLY when `table` is not suspended and its
    /// `writerTxn == sequencerTxn`. Anything else — lagging, suspended,
    /// absent from the probe, txn columns missing, or the probe itself
    /// failing — returns `false` after counting
    /// `tv_partition_archive_skipped_total{reason="wal_not_applied"}` and
    /// logging once; the caller keeps the partition and skips the table for
    /// the rest of the run.
    ///
    /// `stage` is `"pre_export"` or `"pre_drop"` (bounded metric label).
    ///
    /// `pre_drop` alone waits up to `pre_drop_wal_wait` while the table is
    /// only BEHIND, probing again every [`PRE_DROP_WAL_POLL`]: the export is
    /// already paid for, and a refusal throws it away. Every other answer is
    /// final at once, as before.
    pub(super) async fn wal_applied_gate(
        &self,
        table: &str,
        partition: &str,
        stage: &'static str,
    ) -> bool {
        let wait = if stage == "pre_drop" {
            self.pre_drop_wal_wait
        } else {
            Duration::ZERO
        };
        let began = std::time::Instant::now();
        let verdict = loop {
            let rows = match self.fetch_wal_tables().await {
                Ok(rows) => rows,
                Err(err) => {
                    metrics::counter!(
                        "tv_partition_archive_skipped_total",
                        "reason" => "wal_not_applied",
                        "cause" => "probe_failed",
                        "stage" => stage
                    )
                    .increment(1);
                    error!(
                        ?err,
                        code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                        table,
                        partition,
                        stage,
                        "partition archive: wal_tables() could not be read, so the table's \
                         WAL cannot be proven applied — partition KEPT and the table skipped \
                         this run (fail-closed; the next run retries)"
                    );
                    return false;
                }
            };
            // Wave-28 (DB-C2 + Reviewer 2): if `partition_archive_audit` turned
            // WAL-suspended mid-run, refuse DROP PARTITION so Step 4's verified
            // receipt cannot silently land in a suspended audit WAL.
            if wal_apply_verdict(&rows, PARTITION_ARCHIVE_AUDIT_TABLE) == WalApplyVerdict::Suspended
            {
                metrics::counter!(
                    "tv_partition_archive_skipped_total",
                    "reason" => "wal_not_applied",
                    "cause" => "audit_suspended",
                    "stage" => stage
                )
                .increment(1);
                error!(
                    code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                    table,
                    audit_table = PARTITION_ARCHIVE_AUDIT_TABLE,
                    partition,
                    stage,
                    "partition archive: partition_archive_audit WAL is SUSPENDED mid-run — \
                     partition KEPT so verified receipt cannot vanish in a suspended WAL"
                );
                return false;
            }
            let verdict = wal_apply_verdict(&rows, table);
            if !matches!(verdict, WalApplyVerdict::Lagging { .. }) || began.elapsed() >= wait {
                break verdict;
            }
            tokio::time::sleep(PRE_DROP_WAL_POLL).await;
        };
        if verdict == WalApplyVerdict::Applied {
            return true;
        }
        metrics::counter!(
            "tv_partition_archive_skipped_total",
            "reason" => "wal_not_applied",
            "cause" => verdict.as_str(),
            "stage" => stage
        )
        .increment(1);
        match verdict {
            WalApplyVerdict::Lagging {
                writer_txn,
                sequencer_txn,
            } => {
                // Expected and self-clearing (a writer is busy, or the
                // after-close passes are still applying) — warn, not error.
                warn!(
                    code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                    table,
                    partition,
                    stage,
                    writer_txn,
                    sequencer_txn,
                    "partition archive: table WAL is BEHIND (acknowledged rows not yet \
                     applied would be invisible to the export and recount) — partition \
                     KEPT and the table skipped this run; the next run retries"
                );
            }
            WalApplyVerdict::Suspended => {
                warn!(
                    code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                    table,
                    partition,
                    stage,
                    "partition archive: table became WAL-SUSPENDED during the run — \
                     partition KEPT and the table skipped (see WAL-SUSPEND-01)"
                );
            }
            WalApplyVerdict::NotReported
            | WalApplyVerdict::TxnUnreadable
            | WalApplyVerdict::Applied => {
                // A table missing from wal_tables(), or a row with no txn
                // columns, will not clear on its own — it needs a person.
                error!(
                    code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                    table,
                    partition,
                    stage,
                    cause = verdict.as_str(),
                    "partition archive: wal_tables() does not let the table's WAL be \
                     proven applied — partition KEPT and the table skipped this run \
                     (fail-closed)"
                );
            }
        }
        false
    }
}
