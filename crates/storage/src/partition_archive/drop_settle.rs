//! A DROP PARTITION that got no answer (2026-12-24 audit, id 79).
//!
//! The DROP is one HTTP request with a 30 s client timeout. When the request
//! ends without an HTTP answer, QuestDB may still run the statement: the
//! caller used to release the archive quiesce lock at once, so a waiting
//! replay could post rows into the partition and have the late DROP remove
//! them. [`PartitionArchiver::settle_unanswered_drop`] now runs before the
//! caller lets go of the lock: it waits until QuestDB lists no such DROP and
//! the table applied everything it had committed by then, then looks whether
//! the partition is still there. A DROP still running at half the budget is
//! cancelled.
//!
//! Bounded at [`DROP_SETTLE_BUDGET_SECS`], cold, at most a few statements per
//! poll, only after a DROP with no answer. **Honest limits:** past the budget
//! the lock is released as before, with a coded warning; a statement QuestDB
//! received but does not list in `query_activity()` yet cannot be seen; on a
//! day-path partition the archiver holds no lock, so the wait only settles
//! what is recorded.

use std::time::Duration;

use tracing::{info, warn};

use tickvault_common::error_code::ErrorCode;

use super::PartitionArchiver;
use super::snapshot_gate::{WalSnapshotVerdict, snapshot_target, wal_snapshot_verdict};
use crate::contract_name_repair::{cancel_query_sql, parse_query_ids};

/// Longest wait for a DROP that got no answer to end, seconds.
const DROP_SETTLE_BUDGET_SECS: u64 = 60;
/// Seconds between two looks, and the cut-off of each request.
const DROP_SETTLE_POLL_SECS: u64 = 2;

/// How long and how often the wait looks.
#[derive(Debug, Clone, Copy)]
pub(super) struct DropSettleTiming {
    pub(super) budget: Duration,
    pub(super) poll: Duration,
}

/// The production timing.
pub(super) const DROP_SETTLE: DropSettleTiming = DropSettleTiming {
    budget: Duration::from_secs(DROP_SETTLE_BUDGET_SECS),
    poll: Duration::from_secs(DROP_SETTLE_POLL_SECS),
};

/// What became of a DROP that got no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DropSettle {
    /// The partition is gone: QuestDB ran the DROP.
    Dropped,
    /// No DROP is running, the table is applied, and the partition is still
    /// there: it never ran.
    NotRun,
    /// Neither could be shown inside the budget.
    Unsettled,
}

/// Whether a failed DROP request may still have reached QuestDB: the HTTP
/// client gave up without an answer, on a connection it had opened. An HTTP
/// error status (QuestDB refused it) or a refused connection (it was never
/// sent) is `false`. Pure, O(1).
pub(super) fn drop_got_no_answer(err: &anyhow::Error) -> bool {
    err.downcast_ref::<reqwest::Error>()
        .is_some_and(|e| !e.is_connect() && !e.is_builder())
}

/// The ids of the partition DROPs QuestDB is running on `table`. Only the
/// archiver sends them, one at a time.
fn drop_activity_sql(table: &str) -> String {
    format!(
        "SELECT query_id FROM query_activity() \
         WHERE query LIKE 'ALTER TABLE {table} DROP PARTITION%'"
    )
}

impl PartitionArchiver {
    /// The answer to one statement within `limit`; `None` when there is none
    /// or its status is an error.
    async fn exec_text(&self, sql: &str, limit: Duration) -> Option<String> {
        let response = self
            .ddl_client
            .get(&self.exec_url)
            .query(&[("query", sql)])
            .timeout(limit)
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        super::read_body_capped(response).await.ok()
    }

    /// Waits, at most `timing.budget` plus a few polls, until the DROP of
    /// `table`'s `partition` that got no answer has ended one way or the
    /// other (see the module docs). Cold.
    pub(super) async fn settle_unanswered_drop(
        &self,
        table: &str,
        partition: &str,
        timing: DropSettleTiming,
    ) -> DropSettle {
        let started = tokio::time::Instant::now();
        let mut cancelled = false;
        // The WAL position to reach, read once no DROP was running.
        let mut target: Option<i64> = None;
        let settled = loop {
            let running = self
                .exec_text(&drop_activity_sql(table), timing.poll)
                .await
                .and_then(|body| parse_query_ids(&body));
            match running {
                Some(ids) if ids.is_empty() => {
                    if let Some(settled) = self
                        .drop_ended(table, partition, timing.poll, &mut target)
                        .await
                    {
                        break settled;
                    }
                }
                Some(ids) => {
                    target = None;
                    if !cancelled && started.elapsed() >= timing.budget / 2 {
                        cancelled = true;
                        for id in ids {
                            let _ = self.exec_text(&cancel_query_sql(id), timing.poll).await;
                        }
                    }
                }
                None => target = None,
            }
            if started.elapsed() >= timing.budget {
                break DropSettle::Unsettled;
            }
            tokio::time::sleep(timing.poll).await;
        };
        let waited_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if settled == DropSettle::Unsettled {
            warn!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                table,
                partition,
                waited_ms,
                "partition archive: a partition drop got no answer and could not be shown to \
                 have run or stopped in time; the archive lock is released, and rows a replay \
                 posts into this partition before a late drop runs would go with it (they stay \
                 in the raw frame log)"
            );
        } else {
            info!(
                table,
                partition,
                waited_ms,
                outcome = ?settled,
                "partition archive: a partition drop that got no answer has ended"
            );
        }
        settled
    }

    /// With no DROP running: `Some` once `table` applied everything it had
    /// committed when none was running, by whether `partition` is still
    /// listed. `None` when that cannot be shown yet.
    async fn drop_ended(
        &self,
        table: &str,
        partition: &str,
        limit: Duration,
        target: &mut Option<i64>,
    ) -> Option<DropSettle> {
        let rows = tokio::time::timeout(limit, self.fetch_wal_tables())
            .await
            .ok()?
            .ok()?;
        let wanted = match *target {
            Some(txn) => txn,
            None => snapshot_target(&rows, table).ok()?,
        };
        *target = Some(wanted);
        if !matches!(
            wal_snapshot_verdict(&rows, table, wanted),
            WalSnapshotVerdict::Reached { .. }
        ) {
            return None;
        }
        let listed = self.partition_sizes_within(table, Some(limit)).await.ok()?;
        Some(if listed.iter().any(|(name, _)| name == partition) {
            DropSettle::NotRun
        } else {
            DropSettle::Dropped
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    #[test]
    fn test_drop_activity_sql_matches_the_drop_statement() {
        let sql = drop_activity_sql("ticks");
        let drop = super::super::build_drop_sql("ticks", "2026-04-01T09");
        let pattern = sql
            .split("LIKE '")
            .nth(1)
            .and_then(|r| r.split("%'").next())
            .expect("pattern");
        assert!(drop.starts_with(pattern), "{drop} / {pattern}");
        assert!(!sql.starts_with(pattern), "never matches itself");
    }

    #[tokio::test]
    async fn test_drop_got_no_answer_only_after_the_request_was_sent() {
        // QuestDB answered and refused it.
        assert!(!drop_got_no_answer(&anyhow::anyhow!("returned 500")));
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(300))
            .build()
            .expect("client");
        // Nothing listens: never sent.
        let refused = client
            .get("http://127.0.0.1:1/exec")
            .send()
            .await
            .context("DROP PARTITION request failed")
            .expect_err("refused");
        assert!(!drop_got_no_answer(&refused), "{refused:#}");
        // Accepted, never answered.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let silent = client
            .get(format!("http://{addr}/exec"))
            .send()
            .await
            .context("DROP PARTITION request failed")
            .expect_err("no answer");
        assert!(drop_got_no_answer(&silent), "{silent:#}");
    }
}
