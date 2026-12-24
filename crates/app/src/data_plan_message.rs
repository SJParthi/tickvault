//! One phone message a day while the Dhan data plan has 14 days or less left
//! (noise lock §2.25, owner 2026-12-24 "Yes to all three").
//!
//! `tickvault_core::auth::data_plan_validity` reads the plan's end date from
//! every Dhan profile answer (the boot check and the 15-minute in-session
//! check) and hands each readable one here. The first reading of an IST day
//! at 14 days or less, or past the end, sends one
//! [`NotificationEvent::DataPlanEnding`].
//!
//! At most one a day, restarts included: the day's marker in
//! [`DAILY_MARKER_DIR`] is written BEFORE the message goes out, and a day
//! whose marker cannot be read or written sends nothing. That is logged once
//! a day and tried again at the next profile answer.
//!
//! Honest limits: a day with no readable profile answer sends nothing; a stop
//! or a refused send right after the marker loses that day's message, the
//! next day sends its own; deleting the marker re-arms the day after a
//! restart. The marker is on this server's disk: a second server started the
//! same day would send its own (only the instance-lock holder gets here).
//! High (3 days or less) has no SMS copy, unlike other High messages: two
//! messages a day is a §2.25 REJECT.
//!
//! Cold path: a few times an hour, O(1) and one small file read until the
//! day's message is out.

use std::path::Path;
use std::sync::Arc;

use chrono::NaiveDate;
use tokio::sync::watch;
use tracing::{error, warn};

use tickvault_common::error_code::ErrorCode;
use tickvault_core::auth::data_plan_validity::{
    DATA_PLAN_WARN_DAYS, DataPlanReading, subscribe_data_plan_readings,
};
use tickvault_core::notification::{NotificationEvent, NotificationService};

use crate::daily_task_marker::{
    DAILY_MARKER_DIR, DAILY_MARKER_SWEEP_DAYS, MarkerDurability, MarkerState, marker_state_in,
    write_marker_in,
};

/// Daily-marker task name.
const MARKER_TASK: &str = "data-plan-ending";

/// What this process already did, so a settled day costs no file read.
#[derive(Debug, Default)]
struct DayLatch {
    /// The IST day whose message is out (sent by this or an earlier process).
    said: Option<NaiveDate>,
    /// The IST day a marker failure was last logged on.
    failure_logged: Option<NaiveDate>,
}

/// Starts the task that sends the message. Runs for the process's life.
pub fn spawn_data_plan_message(notifier: Arc<NotificationService>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run(
        subscribe_data_plan_readings(),
        Path::new(DAILY_MARKER_DIR),
        crate::rest_candle_fold::today_ist,
        move |event| notifier.notify(event),
    ))
}

/// Judges the reading already held, then every new one. Ends when the sender
/// is gone (never in the app: it is a process-wide static).
async fn run(
    mut readings: watch::Receiver<Option<DataPlanReading>>,
    marker_dir: &Path,
    today: impl Fn() -> NaiveDate,
    send: impl Fn(NotificationEvent),
) {
    let mut latch = DayLatch::default();
    loop {
        let reading = *readings.borrow_and_update();
        if let Some(event) =
            reading.and_then(|reading| message_due(reading, today(), marker_dir, &mut latch))
        {
            send(event);
        }
        if readings.changed().await.is_err() {
            return;
        }
    }
}

/// The message to send now, `None` when there is none. A reading taken on
/// another IST day is never judged: the day's own reading decides.
fn message_due(
    reading: DataPlanReading,
    today: NaiveDate,
    marker_dir: &Path,
    latch: &mut DayLatch,
) -> Option<NotificationEvent> {
    let days_left = reading.days_left();
    if reading.read_on != today || days_left > DATA_PLAN_WARN_DAYS || latch.said == Some(today) {
        return None;
    }
    if !claim_day(today, marker_dir, latch) {
        return None;
    }
    Some(NotificationEvent::DataPlanEnding {
        ends_on: reading.ends_on,
        days_left,
    })
}

/// `true` when this call wrote the day's marker, so the caller may send.
fn claim_day(today: NaiveDate, marker_dir: &Path, latch: &mut DayLatch) -> bool {
    let failure = match marker_state_in(marker_dir, MARKER_TASK, today) {
        MarkerState::Present => {
            latch.said = Some(today);
            return false;
        }
        MarkerState::Unreadable => "the marker file cannot be read".to_string(),
        MarkerState::Absent => {
            match write_marker_in(marker_dir, MARKER_TASK, today, DAILY_MARKER_SWEEP_DAYS) {
                Ok(durability) => {
                    if durability == MarkerDurability::RenamedNotDirSynced {
                        warn!(
                            code = ErrorCode::Data806NotSubscribed.code_str(),
                            source = "data_plan_message_marker_not_synced",
                            "DATA-806: the data-plan message marker is written but its folder \
                             was not synced; a power cut today could repeat the message"
                        );
                    }
                    latch.said = Some(today);
                    return true;
                }
                Err(err) => err.to_string(),
            }
        }
    };
    if latch.failure_logged != Some(today) {
        latch.failure_logged = Some(today);
        error!(
            code = ErrorCode::Data806NotSubscribed.code_str(),
            source = "data_plan_message_not_sent",
            error = %failure,
            "DATA-806: the Dhan data plan is near its end and today's phone message was held \
             back, because its once-a-day marker failed; tried again at the next profile check"
        );
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daily_task_marker::test_marker_exists_in;
    use std::cell::RefCell;
    use std::path::PathBuf;

    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Self(
                std::env::temp_dir()
                    .join(format!("tv_data_plan_message_{}_{n}", std::process::id())),
            )
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn day(month: u32, date: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, month, date).unwrap()
    }

    /// A reading taken on `read_on` of a plan that ends on 31 Dec 2026.
    fn reading(read_on: NaiveDate) -> DataPlanReading {
        DataPlanReading {
            read_on,
            ends_on: day(12, 31),
        }
    }

    /// `days_left` of the message due, `None` when none is due.
    fn due(
        reading: DataPlanReading,
        today: NaiveDate,
        dir: &TmpDir,
        latch: &mut DayLatch,
    ) -> Option<i64> {
        message_due(reading, today, &dir.0, latch).map(|event| match event {
            NotificationEvent::DataPlanEnding { days_left, .. } => days_left,
            _ => i64::MIN,
        })
    }

    #[test]
    fn test_message_due_at_each_days_left() {
        for (days_left, expected) in [
            (15, None),
            (14, Some(14)),
            (4, Some(4)),
            (3, Some(3)),
            (1, Some(1)),
            (0, Some(0)),
            (-5, Some(-5)),
        ] {
            let dir = TmpDir::new();
            let today = day(12, 31) - chrono::TimeDelta::days(days_left);
            let mut latch = DayLatch::default();
            assert_eq!(
                due(reading(today), today, &dir, &mut latch),
                expected,
                "{days_left} days left"
            );
            assert_eq!(
                test_marker_exists_in(&dir.0, MARKER_TASK, today),
                expected.is_some(),
                "{days_left}: a day with no message leaves no marker"
            );
        }
    }

    #[test]
    fn test_message_due_once_a_day_across_a_restart() {
        let dir = TmpDir::new();
        let today = day(12, 24);
        let mut latch = DayLatch::default();
        assert_eq!(due(reading(today), today, &dir, &mut latch), Some(7));
        assert_eq!(due(reading(today), today, &dir, &mut latch), None);
        // A restart starts with an empty latch; the marker on disk decides.
        let mut restarted = DayLatch::default();
        assert_eq!(due(reading(today), today, &dir, &mut restarted), None);
        assert_eq!(restarted.said, Some(today));
        // Nor does another end date read later the same day.
        let changed = DataPlanReading {
            read_on: today,
            ends_on: day(12, 28),
        };
        assert_eq!(due(changed, today, &dir, &mut restarted), None);
    }

    #[test]
    fn test_message_due_again_after_midnight_from_a_new_reading_only() {
        let dir = TmpDir::new();
        let (before, after) = (day(12, 24), day(12, 25));
        let mut latch = DayLatch::default();
        assert_eq!(due(reading(before), before, &dir, &mut latch), Some(7));
        // Yesterday's reading judged after midnight says nothing.
        assert_eq!(due(reading(before), after, &dir, &mut latch), None);
        assert!(!test_marker_exists_in(&dir.0, MARKER_TASK, after));
        assert_eq!(due(reading(after), after, &dir, &mut latch), Some(6));
        // A clock stepped back to the day before does not repeat it.
        assert_eq!(due(reading(before), before, &dir, &mut latch), None);
    }

    #[test]
    fn test_claim_day_sends_nothing_when_the_marker_cannot_be_kept() {
        let today = day(12, 24);
        // The marker folder is a file: nothing can be read or written there.
        let dir = TmpDir::new();
        std::fs::write(&dir.0, b"x").unwrap();
        let mut latch = DayLatch::default();
        assert!(!claim_day(today, &dir.0, &mut latch));
        assert_eq!(latch.said, None);
        assert_eq!(latch.failure_logged, Some(today));
        // The folder is back: the next profile answer sends the day's message.
        std::fs::remove_file(&dir.0).unwrap();
        assert_eq!(due(reading(today), today, &dir, &mut latch), Some(7));
    }

    #[test]
    fn test_claim_day_sends_nothing_over_a_damaged_marker() {
        let today = day(12, 24);
        let dir = TmpDir::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.0.join(format!("{MARKER_TASK}-{today}.marker")), b"torn").unwrap();
        let mut latch = DayLatch::default();
        assert_eq!(due(reading(today), today, &dir, &mut latch), None);
        assert_eq!(latch.said, None);
    }

    /// Lets the joined loop run, whichever future `join!` polls first.
    async fn settle() {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }

    /// The loop end to end: a reading held before it started, readings that
    /// repeat, no reading at all, and midnight.
    #[tokio::test]
    async fn test_run_sends_one_message_per_day_of_readings() {
        let dir = TmpDir::new();
        let now = RefCell::new(day(12, 27));
        let sent = RefCell::new(Vec::new());
        // Nothing readable yet: an unreadable date never reaches the channel.
        let (readings, receiver) = watch::channel(None);
        let task = run(
            receiver,
            &dir.0,
            || *now.borrow(),
            |event| {
                sent.borrow_mut()
                    .push((event.severity(), event.to_message()));
            },
        );
        let drive = async {
            settle().await;
            assert!(sent.borrow().is_empty(), "no reading, no message");
            for (today, expected) in [
                (day(12, 27), 1),
                (day(12, 27), 1),
                (day(12, 28), 2),
                (day(12, 28), 2),
            ] {
                *now.borrow_mut() = today;
                readings.send_replace(Some(reading(today)));
                settle().await;
                assert_eq!(sent.borrow().len(), expected, "{today}");
            }
            drop(readings);
        };
        tokio::join!(task, drive);
        let sent = sent.into_inner();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, tickvault_core::notification::Severity::Medium);
        assert!(sent[0].1.contains("ends in 4 days"), "{}", sent[0].1);
        assert_eq!(sent[1].0, tickvault_core::notification::Severity::High);
        assert!(sent[1].1.contains("ends in 3 days"), "{}", sent[1].1);
    }

    #[tokio::test]
    async fn test_run_judges_the_reading_taken_before_it_started() {
        let dir = TmpDir::new();
        let today = day(12, 31);
        let sent = RefCell::new(0_u32);
        let (readings, receiver) = watch::channel(Some(reading(today)));
        drop(readings);
        run(receiver, &dir.0, || today, |_| *sent.borrow_mut() += 1).await;
        assert_eq!(sent.into_inner(), 1);
    }

    #[tokio::test]
    async fn test_spawn_data_plan_message_keeps_running() {
        let task = spawn_data_plan_message(NotificationService::disabled());
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        task.abort();
    }
}
