//! One saved row per check and session day.
//!
//! The row holds the morning's answer: looks up to 09:20 IST replace it, later
//! ones only change the page. A small marker file says that a day was saved:
//! a program started after 09:20 then saves nothing, and one started before
//! that saves only what it does know, so a restart never writes "not known"
//! over an answer. With no marker a late start saves its first quarter of an
//! hour. A database that does not answer is asked again every minute.

use std::sync::Arc;

use chrono::NaiveDate;
use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::premarket::{LineState, MorningCheck};
use tickvault_storage::ilp_overflow::{count_given_up_rows, register_given_up_rows};
use tickvault_storage::premarket_checks_persistence::{
    PREMARKET_CHECKS_TABLE, PremarketCheckRow, append_premarket_checks,
    ensure_premarket_checks_table,
};
use tracing::{error, info, warn};

use super::SECS_PER_DAY;
use crate::daily_task_marker::{daily_marker_exists, try_write_daily_marker};

const MARKER_TASK: &str = "premarket_check";
const NANOS_PER_SEC: i64 = 1_000_000_000;

const fn state_word(state: LineState) -> &'static str {
    match state {
        LineState::Good => "ok",
        LineState::NeedsLook => "look",
        LineState::NotKnown => "not_known",
    }
}

/// The rows of one look, without the "not known" ones when `known_only`. A
/// subject answered twice keeps both rows, the second as `<title> 2`: the
/// title is in the key.
fn rows_of(check: &MorningCheck, known_only: bool) -> Vec<PremarketCheckRow> {
    let day_start_ist_nanos =
        (check.at_ist_secs - check.at_ist_secs.rem_euclid(SECS_PER_DAY)) * NANOS_PER_SEC;
    check
        .lines
        .iter()
        .enumerate()
        .filter(|(_, l)| !known_only || l.state != LineState::NotKnown)
        .map(|(i, l)| {
            let nth = check.lines[..i]
                .iter()
                .filter(|earlier| earlier.title == l.title)
                .count();
            PremarketCheckRow {
                day_start_ist_nanos,
                check_name: if nth == 0 {
                    l.title.to_owned()
                } else {
                    format!("{} {}", l.title, nth + 1)
                },
                feed: "dhan",
                state: state_word(l.state),
                answer: l.text.clone(),
                details: l.details.join("; "),
                checked_at_ist_nanos: check.at_ist_secs * NANOS_PER_SEC,
            }
        })
        .collect()
}

/// Shows the rows given up on as zero from the start.
pub(super) fn register_unsaved_rows() {
    register_given_up_rows(PREMARKET_CHECKS_TABLE);
}

/// The look to save, and whether it is.
#[derive(Debug, Default)]
pub(super) struct Saver {
    held: Option<Arc<MorningCheck>>,
    saved: bool,
    failure_said: bool,
    /// An earlier process of the day saved its answers.
    saved_before: bool,
    /// The day's rows stay as that process left them.
    closed: bool,
}

impl Saver {
    /// Takes a session day's look. `busy`: whether this look still counts for
    /// the saved rows. `still_expecting_open`: whether today's regular or
    /// Muhurat open window is still ahead or in progress, keeping saving open
    /// across restarts. `saved_before`: whether an earlier process of `day`
    /// saved its morning.
    pub(super) fn hold(
        &mut self,
        check: &Arc<MorningCheck>,
        busy: bool,
        still_expecting_open: bool,
        saved_before: impl FnOnce(NaiveDate) -> bool,
    ) {
        match self.held.as_ref().filter(|h| h.day == check.day) {
            None => {
                // A new day: a morning still not saved is given up here.
                if let Some(lost) = self.due() {
                    let rows = rows_of(&lost, self.saved_before).len();
                    count_given_up_rows(PREMARKET_CHECKS_TABLE, rows);
                }
                let saved_before = saved_before(check.day);
                let closed = saved_before && !still_expecting_open;
                *self = Self {
                    held: Some(Arc::clone(check)),
                    saved: closed,
                    failure_said: false,
                    saved_before,
                    closed,
                };
            }
            Some(held) if busy && !self.closed && held.lines != check.lines => {
                self.held = Some(Arc::clone(check));
                self.saved = false;
            }
            Some(_) => {}
        }
    }

    /// The look still to be written.
    fn due(&self) -> Option<Arc<MorningCheck>> {
        self.held.clone().filter(|_| !self.saved)
    }

    /// Writes what is due, if anything.
    pub(super) async fn save_due(&mut self, questdb: &QuestDbConfig) {
        let Some(check) = self.due() else {
            return;
        };
        let rows = rows_of(&check, self.saved_before);
        let done = match ensure_premarket_checks_table(questdb).await {
            Ok(()) => append_premarket_checks(questdb, &rows).await,
            Err(e) => Err(e),
        };
        match done {
            Ok(()) => {
                self.saved = true;
                info!(day = %check.day, rows = rows.len(), "morning check: saved");
                note_saved(check.day).await;
            }
            // Once a day: the next minute tries again.
            Err(e) if !self.failure_said => {
                self.failure_said = true;
                error!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    source = "premarket_checks",
                    day = %check.day,
                    error = %format!("{e:#}"),
                    "morning check: today's answers could not be saved; tried again every \
                     minute, and the page still shows them"
                );
            }
            Err(_) => {}
        }
    }
}

/// Whether an earlier process of `day` saved its morning. Offloaded from
/// async workers via `off_worker`.
pub(super) fn saved_before(day: NaiveDate) -> bool {
    tickvault_storage::off_worker::off_worker(|| daily_marker_exists(MARKER_TASK, day))
}

async fn note_saved(day: NaiveDate) {
    let written = tokio::task::spawn_blocking(move || try_write_daily_marker(MARKER_TASK, day))
        .await
        .map_err(std::io::Error::other)
        .and_then(|r| r);
    if let Err(e) = written {
        warn!(
            error = %e,
            "morning check: no marker for today; a restart after 09:20 replaces the morning's rows"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::{BUSY_UNTIL_SECS_OF_DAY, line, still_expecting_open};
    use super::*;

    const DAY: i64 = 20_811;

    fn look(h: i64, m: i64, text: &str) -> Arc<MorningCheck> {
        Arc::new(MorningCheck {
            day: tickvault_storage::ltt_correction::ist_day_date(DAY).expect("a day"),
            at_ist_secs: DAY * SECS_PER_DAY + h * 3_600 + m * 60,
            lines: vec![line("Ban list", LineState::Good, text)],
        })
    }

    fn regular_open(check: &MorningCheck) -> bool {
        check.at_ist_secs.rem_euclid(SECS_PER_DAY) < BUSY_UNTIL_SECS_OF_DAY
    }

    #[test]
    fn test_rows_of_keep_one_key_per_line_and_the_day_as_time() {
        let mut check = (*look(9, 5, "No name.")).clone();
        let mut second = line("Ban list", LineState::NeedsLook, "x");
        second.details = vec!["SAIL".to_owned(), "M&M".to_owned()];
        check.lines.push(second);
        check
            .lines
            .push(MorningCheck::clone(&check).lines[0].clone());
        let rows = rows_of(&check, false);
        let names: Vec<&str> = rows.iter().map(|r| r.check_name.as_str()).collect();
        assert_eq!(names, ["Ban list", "Ban list 2", "Ban list 3"]);
        assert_eq!(rows[0].day_start_ist_nanos, DAY * 86_400 * NANOS_PER_SEC);
        assert_eq!(
            rows[0].checked_at_ist_nanos - rows[0].day_start_ist_nanos,
            32_700 * NANOS_PER_SEC
        );
        assert_eq!((rows[0].state, rows[1].state), ("ok", "look"));
        assert_eq!(rows[1].details, "SAIL; M&M");
        assert_eq!(state_word(LineState::NotKnown), "not_known");
        // After a restart the unknown one is left out and the names stay.
        check.lines[0].state = LineState::NotKnown;
        let names: Vec<String> = rows_of(&check, true)
            .into_iter()
            .map(|r| r.check_name)
            .collect();
        assert_eq!(names, ["Ban list 2", "Ban list 3"]);
    }

    #[test]
    fn test_saver_keeps_the_mornings_answer() {
        let mut s = Saver::default();
        assert!(s.due().is_none());
        let l1 = look(8, 50, "a");
        s.hold(&l1, true, regular_open(&l1), |_| false);
        assert_eq!(s.due(), Some(look(8, 50, "a")));
        assert!(!s.saved_before);
        // Not saved yet, and the answer moved on.
        let l2 = look(9, 10, "b");
        s.hold(&l2, true, regular_open(&l2), |_| panic!("asked once a day"));
        assert_eq!(s.due(), Some(look(9, 10, "b")));
        s.saved = true;
        // The same answer again is not written again; a new one is.
        let l3 = look(9, 11, "b");
        s.hold(&l3, true, regular_open(&l3), |_| false);
        assert!(s.due().is_none());
        let l4 = look(9, 12, "c");
        s.hold(&l4, true, regular_open(&l4), |_| false);
        assert_eq!(s.due(), Some(look(9, 12, "c")));
        // Later the morning's stays, saved or not.
        let l5 = look(10, 20, "d");
        s.hold(&l5, false, regular_open(&l5), |_| false);
        assert_eq!(s.due(), Some(look(9, 12, "c")));
    }

    #[test]
    fn test_saver_after_a_restart_leaves_what_the_morning_saved() {
        // Late, and the morning was saved: never written.
        let mut s = Saver::default();
        let l1 = look(11, 0, "late");
        s.hold(&l1, true, regular_open(&l1), |_| true);
        assert!(s.due().is_none());
        let l2 = look(11, 1, "later");
        s.hold(&l2, true, regular_open(&l2), |_| true);
        assert!(s.due().is_none());
        // Late, and nothing was saved: the first quarter of an hour counts.
        let mut s = Saver::default();
        s.hold(&l1, true, regular_open(&l1), |_| false);
        s.hold(&l2, true, regular_open(&l2), |_| false);
        assert_eq!(s.due(), Some(look(11, 1, "later")));
        // Before 09:20 and saved: only what is known is written over it.
        let mut s = Saver::default();
        let l3 = look(9, 17, "again");
        s.hold(&l3, true, regular_open(&l3), |_| true);
        assert!(s.due().is_some() && s.saved_before);
        // Muhurat day: a restart after 09:20 but before Muhurat open keeps saving open!
        let muhurat_date = NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        let m = super::super::tests::morning(muhurat_date);
        let (open_secs, _) = m
            .calendar
            .muhurat_session_secs(muhurat_date)
            .expect("muhurat");
        let mid = tickvault_storage::ltt_correction::date_ist_day(muhurat_date) * SECS_PER_DAY;
        assert!(still_expecting_open(
            &m.calendar,
            muhurat_date,
            mid + i64::from(open_secs) + 60
        ));
        assert!(!still_expecting_open(
            &m.calendar,
            muhurat_date,
            mid + i64::from(open_secs) + super::super::SPECIAL_BUSY_SECS
        ));
        let mut sm = Saver::default();
        let m_check = Arc::new(MorningCheck {
            day: muhurat_date,
            at_ist_secs: mid + i64::from(open_secs) + 60,
            lines: vec![line("Prices arriving", LineState::Good, "Arriving.")],
        });
        sm.hold(
            &m_check,
            true,
            still_expecting_open(&m.calendar, muhurat_date, m_check.at_ist_secs),
            |_| true,
        );
        assert_eq!(
            sm.due(),
            Some(m_check),
            "Muhurat restart before open end must remain open for saving"
        );
    }

    /// Tried until the next day comes; then the row is gone and is counted.
    #[test]
    fn test_register_unsaved_rows_and_an_unsaved_morning_is_counted_at_the_next_day() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let shows = |rows: usize| {
            let line = format!("tv_daily_rows_given_up_total{{table=\"premarket_checks\"}} {rows}");
            handle.render().lines().any(|l| l == line)
        };
        let later = |days: i64| {
            let mut check = (*look(9, 0, "a")).clone();
            check.at_ist_secs += days * SECS_PER_DAY;
            check.day = tickvault_storage::ltt_correction::ist_day_date(DAY + days).expect("a day");
            Arc::new(check)
        };
        metrics::with_local_recorder(&recorder, || {
            register_unsaved_rows();
            let mut s = Saver::default();
            let d0 = later(0);
            s.hold(&d0, true, regular_open(&d0), |_| false);
            s.saved = true;
            let d1 = later(1);
            s.hold(&d1, true, regular_open(&d1), |_| false);
            assert!(shows(0), "the first day was saved");
            let d2 = later(2);
            s.hold(&d2, true, regular_open(&d2), |_| false);
            assert!(shows(1), "the second was not");
        });
    }

    #[tokio::test]
    async fn test_save_due_with_no_database_keeps_the_look() {
        let mut s = Saver::default();
        let l = look(9, 0, "a");
        s.hold(&l, true, regular_open(&l), |_| false);
        let nobody = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        s.save_due(&nobody).await;
        assert!(s.failure_said);
        assert_eq!(s.due(), Some(look(9, 0, "a")));
    }
}
