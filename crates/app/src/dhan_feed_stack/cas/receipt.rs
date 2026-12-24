//! The closing-auction receipt of a day this process did not see end.
//!
//! The day's `cas_session_audit` row is written after the window, by the
//! process that captured it. One that died in the window, or in the few
//! minutes it waits for its rows, wrote none, and one started after the
//! window had nothing to write: the day stayed without a row and nothing said
//! so (audit 2026-12-24). A start past the window now looks for the row and
//! writes one that says it was missing.
//!
//! Honest limits: only the day the process starts on is looked at, so a server
//! that stays off past midnight still leaves none; and the late row knows only
//! how many auction rows the table holds, not what the dead process counted.

use std::future::Future;
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_storage::audit_spill::AuditSpillTable;
use tracing::error;

use super::coverage::{DB_RECOUNT_PAUSE, OverlayCoverage};
use super::{
    CasCohortSelection, CasSessionDelta, persist_daily_cas_audit_with_verdict,
    wait_for_cas_shutdown,
};
use crate::tick_conservation::day_row_missing;

/// `(verdict, reason)` of a receipt written because none was there.
const NO_RECEIPT_AT_RESTART: (&str, &str) = ("partial", "no_receipt_at_restart");

/// More looks before a row counts as missing: one the dead process had just
/// sent may not be applied yet.
const RECEIPT_RECOUNTS: u32 = 2;

/// Looks for `today`'s receipt and writes one when there is none. `true` when
/// the day is settled, `false` when nobody could tell (the caller asks again).
/// Cold: at most once per pass of the scheduler's sleep after the window.
pub(super) async fn settle_after_restart(questdb: &QuestDbConfig, today: NaiveDate) -> bool {
    settle_day_receipt(
        DB_RECOUNT_PAUSE,
        wait_for_cas_shutdown(),
        move || day_row_missing(questdb, AuditSpillTable::CasSessionAudit, today),
        || write_missing_receipt(questdb, today),
    )
    .await
}

/// [`settle_after_restart`] with its reads and its write injected. Only the
/// looking stops for a shutdown; a write once begun has its own limit.
async fn settle_day_receipt<S, M, MF, W, WF>(
    pause: Duration,
    shutdown: S,
    row_missing: M,
    write: W,
) -> bool
where
    S: Future<Output = ()>,
    M: FnMut() -> MF,
    MF: Future<Output = Option<bool>>,
    W: FnOnce() -> WF,
    WF: Future<Output = ()>,
{
    let missing = tokio::select! {
        biased;
        () = shutdown => None,
        missing = missing_on_every_look(pause, row_missing) => missing,
    };
    if missing == Some(true) {
        write().await;
    }
    missing.is_some()
}

/// `Some(true)` only when every look was answered and none found the row. A
/// look nobody answered ends it with `None`, whatever the ones before said.
async fn missing_on_every_look<M, MF>(pause: Duration, mut row_missing: M) -> Option<bool>
where
    M: FnMut() -> MF,
    MF: Future<Output = Option<bool>>,
{
    for look in 0..=RECEIPT_RECOUNTS {
        if look > 0 {
            tokio::time::sleep(pause).await;
        }
        if !row_missing().await? {
            return Some(false);
        }
    }
    Some(true)
}

async fn write_missing_receipt(questdb: &QuestDbConfig, today: NaiveDate) {
    let day = today.format("%Y-%m-%d").to_string();
    error!(
        code = ErrorCode::CasCapture01Anomaly.code_str(),
        severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
        stage = "cas_receipt_missing_at_restart",
        session_date = %day,
        "CAS-CAPTURE-01: the process started after the closing auction and the day has no \
         receipt; writing one that says so"
    );
    let unknown = CasCohortSelection {
        instruments: Vec::new(),
        universe_eligible: 0,
        fno_included: 0,
        truncated: 0,
    };
    let _ = persist_daily_cas_audit_with_verdict(
        questdb,
        (today, &day),
        &unknown,
        0,
        (false, 0),
        CasSessionDelta::default(),
        Some(NO_RECEIPT_AT_RESTART),
        OverlayCoverage::default(),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::future::{pending, ready};

    /// Runs the check over scripted answers; returns (settled, looks, writes).
    async fn run(script: &[Option<bool>], shutdown: bool) -> (bool, u32, u32) {
        let left = RefCell::new(script.iter().copied());
        let looks = Cell::new(0);
        let writes = Cell::new(0);
        let stop = async move {
            if !shutdown {
                pending::<()>().await;
            }
        };
        let settled = settle_day_receipt(
            Duration::ZERO,
            stop,
            || {
                looks.set(looks.get() + 1);
                ready(left.borrow_mut().next().flatten())
            },
            || {
                writes.set(writes.get() + 1);
                ready(())
            },
        )
        .await;
        (settled, looks.get(), writes.get())
    }

    /// Regression: a start at 15:42 on a day with no receipt wrote none.
    #[tokio::test]
    async fn test_regression_settle_day_receipt_writes_exactly_one_when_none_is_there() {
        assert_eq!(run(&[Some(true); 9], false).await, (true, 3, 1));
        assert_eq!(run(&[Some(false)], false).await, (true, 1, 0), "one exists");
        assert_eq!(
            run(&[Some(true), Some(false)], false).await,
            (true, 2, 0),
            "one landed while we looked"
        );
        assert_eq!(run(&[None], false).await, (false, 1, 0), "ask again");
        assert_eq!(
            run(&[Some(true), None], false).await,
            (false, 2, 0),
            "a later look nobody answered is not a missing row"
        );
        assert_eq!(run(&[Some(true); 9], true).await, (false, 0, 0), "stopping");
    }
}
