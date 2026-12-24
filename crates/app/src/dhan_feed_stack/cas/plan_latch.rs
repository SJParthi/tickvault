//! Stops asking for the closing auction after Dhan refused it (scope lock
//! "2026-12-25", row 9).
//!
//! An 806 that answers the 15:30 request means the auction's plan is not
//! active. The socket redials once with its normal instruments
//! (`pool_supervisor::cas`), and the day is kept in one small file. While that
//! file is there no later day asks again. The owner confirms the plan by
//! having the file removed; nothing else clears it.
//!
//! A file that cannot be read counts as there, and a refusal that could not be
//! saved is held in memory until it can: asking again costs one more refused
//! request on the socket that carries the index and stock prices.
//!
//! Honest limit: a process killed between the 806 and the write (normally
//! milliseconds) keeps nothing, so the next one may ask once more.
//!
//! Cold: one file read a day at the window's start, one write per refusal.

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_core::websocket::pool_supervisor::cas::cas_plan_refusal_signalled;
use tickvault_storage::off_worker::off_worker;
use tracing::{error, warn};

use super::coverage::OverlayCoverage;
use super::{
    CasCohortSelection, CasSessionDelta, live_cas_universe, persist_daily_cas_audit_with_verdict,
};
use crate::contract_coverage::{read_bounded, write_atomic};

/// The latch. Its presence is what counts; its one line names the day.
pub(super) const CAS_PLAN_LATCH_PATH: &str = "data/state/cas-plan-refused.latch";

const LINE_PREFIX: &str = "refused_session_day=";
const LATCH_READ_CAP_BYTES: u64 = 4_096;

/// Pause between two tries to save a refusal.
const SAVE_RETRY_PAUSE_SECS: u64 = 60;
const SAVE_RETRY_PAUSE: Duration = Duration::from_secs(SAVE_RETRY_PAUSE_SECS);

/// `(verdict, reason)` of a day that was not asked for.
const NOT_ASKED: (&str, &str) = ("subscribe_failed", "plan_refused_not_asked");

/// Refusal the disk does not hold yet (0 = none).
static UNSAVED_DAY: AtomicU32 = AtomicU32::new(0);

/// Saves every refusal the socket reports. Never returns.
pub(super) async fn keep_refusals_on_disk() {
    loop {
        let day = cas_plan_refusal_signalled().await;
        save(Path::new(CAS_PLAN_LATCH_PATH), day, SAVE_RETRY_PAUSE).await;
    }
}

/// Writes the latch, trying again after `pause` until it is on disk.
async fn save(path: &Path, day: u32, pause: Duration) {
    UNSAVED_DAY.store(day, Ordering::Release);
    let line = format!("{LINE_PREFIX}{day}\n");
    let mut reported = false;
    while let Err(err) = off_worker(|| write_atomic(path, line.as_bytes())) {
        if !reported {
            reported = true;
            error!(
                code = ErrorCode::CasCapture01Anomaly.code_str(),
                severity = ErrorCode::CasCapture01Anomaly.severity().as_str(),
                stage = "plan_refused_latch_not_saved",
                refused_session_day = day,
                latch = %path.display(),
                error = %err,
                "CAS-CAPTURE-01: Dhan refused the closing auction (806) and the note that stops \
                 later days from asking could not be saved; trying again every minute"
            );
        }
        tokio::time::sleep(pause).await;
    }
    UNSAVED_DAY.store(0, Ordering::Release);
    warn!(
        code = ErrorCode::CasCapture01Anomaly.code_str(),
        stage = "plan_refused_latched",
        refused_session_day = day,
        latch = %path.display(),
        "CAS-CAPTURE-01: Dhan refused the closing auction (806, plan not active). It is not asked \
         for again until the owner confirms the plan; removing the latch file is the confirmation"
    );
}

/// The session day of a refusal the owner has not cleared (0 when the file
/// does not say), or `None` when the auction may be asked for.
pub(super) fn standing(path: &Path) -> Option<u32> {
    let unsaved = UNSAVED_DAY.load(Ordering::Acquire);
    if unsaved != 0 {
        return Some(unsaved);
    }
    match off_worker(|| read_bounded(path, LATCH_READ_CAP_BYTES)) {
        Ok(None) => None,
        Ok(Some(bytes)) => Some(day_in(&bytes)),
        Err(_) => Some(0),
    }
}

fn day_in(bytes: &[u8]) -> u32 {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| text.trim().strip_prefix(LINE_PREFIX)?.parse().ok())
        .unwrap_or(0)
}

/// Says so and writes the receipt of a session day the latch kept from asking.
pub(super) async fn note_day_not_asked(
    questdb: &QuestDbConfig,
    today: NaiveDate,
    refused_session_day: u32,
) {
    let day = today.format("%Y-%m-%d").to_string();
    warn!(
        code = ErrorCode::CasCapture01Anomaly.code_str(),
        stage = "plan_refused_not_asked",
        session_date = %day,
        refused_session_day,
        latch = CAS_PLAN_LATCH_PATH,
        "CAS-CAPTURE-01: the closing auction was not asked for today: Dhan refused it (806) and \
         the owner has not confirmed the plan since"
    );
    let not_asked = CasCohortSelection {
        instruments: Vec::new(),
        universe_eligible: live_cas_universe().len(),
        fno_included: 0,
        truncated: 0,
    };
    let _ = persist_daily_cas_audit_with_verdict(
        questdb,
        (today, &day),
        &not_asked,
        0,
        (false, 0),
        CasSessionDelta::default(),
        Some(NOT_ASKED),
        OverlayCoverage::default(),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test, because every step reads the process-wide unsaved day.
    #[tokio::test(start_paused = true)]
    async fn test_regression_a_refused_auction_stays_latched_until_the_file_is_removed() {
        const DAY: u32 = 2027_0108;
        let dir = std::env::temp_dir().join(format!("tv-cas-plan-latch-{}", std::process::id()));
        let _old = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let folder = dir.join("state");
        let path = folder.join("cas-plan-refused.latch");
        let pause = Duration::from_secs(1);
        assert_eq!(standing(&path), None, "never refused");

        // A file where the folder should be: the write cannot land.
        std::fs::write(&folder, b"x").expect("blocker");
        tokio::select! {
            biased;
            () = save(&path, DAY, pause) => panic!("nothing was written"),
            () = tokio::time::sleep(pause * 5) => {}
        }
        assert_eq!(standing(&path), Some(DAY), "held in memory");

        std::fs::remove_file(&folder).expect("unblocked");
        save(&path, DAY, pause).await;
        assert_eq!(UNSAVED_DAY.load(Ordering::Acquire), 0);
        assert_eq!(standing(&path), Some(DAY), "a later process reads it");

        std::fs::write(&path, b"").expect("damaged");
        assert_eq!(standing(&path), Some(0), "a damaged latch still holds");
        std::fs::remove_file(&path).expect("the owner confirmed");
        assert_eq!(standing(&path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The scheduler runs on the wall clock, so its wiring is pinned by
    /// source: a standing latch ends the pass before anything is asked.
    #[test]
    fn test_the_scheduler_asks_nothing_while_the_latch_stands() {
        let src = include_str!("../cas.rs");
        let production = src.split("\n#[cfg(test)]\nmod tests").next().expect("code");
        let (spawner, body) = production
            .split_once("async fn run_cas_scheduler(")
            .expect("the scheduler");
        assert!(spawner.contains("() = plan_latch::keep_refusals_on_disk() => {}"));
        let (before_latch, after) = body
            .split_once("plan_latch::standing(Path::new(plan_latch::CAS_PLAN_LATCH_PATH))")
            .expect("the latch is read");
        assert!(before_latch.contains("if now_sod < sched.subscribe_sod {"));
        assert!(!before_latch.contains("LiveSubscriptionCommand::CasSubscribe {"));
        let (branch, rest) = after.split_once("            continue;\n").expect("ends");
        assert!(branch.contains("plan_latch::note_day_not_asked("));
        assert!(branch.contains("completed_session_day_ist = sched.session_day_ist;"));
        assert!(rest.contains("LiveSubscriptionCommand::CasSubscribe {"));
    }
}
