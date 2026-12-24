//! Saves one row per timeframe-consistency run (2026-12-24): the answer, how
//! many candles were compared and how many findings there were, so a day with
//! no finding rows can be told apart from a day nobody checked. Cold: once a
//! day, on the blocking pool.

use std::time::Duration;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_storage::tf_consistency_audit_persistence::{
    TfConsistencyAuditWriter, TfConsistencyRunRow,
};
use tracing::error;

/// Attempts at the run row before it is given up on.
const RUN_ROW_MAX_ATTEMPTS: u32 = 3;

/// Pause between two attempts, in seconds.
const RUN_ROW_RETRY_SECS: u64 = 1;

/// Writes `row`, trying [`RUN_ROW_MAX_ATTEMPTS`] times. Returns whether
/// QuestDB acknowledged it; a give-up is one coded line and one count on the
/// existing `tv_tf_verify_query_failures_total`. Never fails the run.
pub async fn persist_run_row(questdb: &QuestDbConfig, row: TfConsistencyRunRow) -> bool {
    let mut last_error = String::new();
    for attempt in 1..=RUN_ROW_MAX_ATTEMPTS {
        if attempt > 1 {
            tokio::time::sleep(Duration::from_secs(RUN_ROW_RETRY_SECS)).await;
        }
        let config = questdb.clone();
        let written = tokio::task::spawn_blocking(move || {
            TfConsistencyAuditWriter::new(&config).write_run_row(&row)
        })
        .await;
        match written {
            Ok(Ok(())) => return true,
            Ok(Err(err)) => last_error = format!("{err:#}"),
            Err(err) => last_error = err.to_string(),
        }
    }
    metrics::counter!("tv_tf_verify_query_failures_total", "stage" => "run_row_failed")
        .increment(1);
    error!(
        code = ErrorCode::TfVerify02RunDegraded.code_str(),
        stage = "run_row_failed",
        status = row.status,
        buckets_compared = row.buckets_compared,
        findings = row.findings,
        attempts = RUN_ROW_MAX_ATTEMPTS,
        error = %last_error,
        "TF-VERIFY-02: the run finished but its own row was not saved; the table \
         cannot say this day was checked (rerun is DEDUP-idempotent)"
    );
    false
}
