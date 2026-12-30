//! When the daily timeframe check tries again (2026-12-24).
//!
//! The check used to run once. With the database down at 16:00 IST it ended
//! `blind` and its Telegram asked the owner to run it again by hand. Now an
//! answer that vouches for nothing (`blind`) or not for everything
//! (`degraded`) is tried again every [`TF_VERIFY_RETRY_SECS`], as long as a
//! whole attempt still ends before the 16:30 stop, and only the last answer
//! is sent. A session day whose check never finished is looked at again at
//! the next start, or after that day's own check.
//!
//! Cold: a few runs a day at most, on the check's own task.

use chrono::{NaiveDate, Timelike};
use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::{
    IST_UTC_OFFSET_SECONDS_I64, SCHEDULED_DAILY_STOP_SESSION_SECS_IST,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_core::notification::NotificationService;
use tracing::{error, info, warn};

use crate::shutdown_class::{
    SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST, SCHEDULED_STOP_WINDOW_LEAD_SECS,
    SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST,
};
use crate::tf_consistency_boot::{
    TF_CONSISTENCY_MARKER_TASK, TF_VERIFY_HTTP_TIMEOUT_SECS, TF_VERIFY_RUN_BUDGET_SECS,
    TF_VERIFY_TRIGGER_SECS_OF_DAY_IST, deterministic_run_ts_nanos, http_get_text,
    ist_day_start_nanos, previous_trading_day, run_tf_consistency, summary_event,
};
use crate::tf_consistency_readiness::{
    TF_VERIFY_FIRST_SWEEP_WAIT_SECS, read_tables, settled_without_a_sweep,
};

/// Pause between two attempts of one day's check.
pub const TF_VERIFY_RETRY_SECS: u32 = 300;

/// Attempts at one day's check before its answer is final.
pub const TF_VERIFY_MAX_ATTEMPTS: u32 = 4;

/// The shortest read worth starting: the whole check of 23 December took
/// about four minutes.
const MIN_READ_SECS: u32 = 240;

/// An afternoon attempt ends by here (16:24 IST), a minute before the
/// 16:25–16:45 IST scheduled stop window (Quote 73).
const EARLY_STOP_END_BY_SECS_OF_DAY: u32 = SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST - 60;

/// Session-extended stop cutoff (24:29 IST = 88,140 s), a minute before the
/// next-morning 00:30 IST Choice B stop window (Quote 71).
const END_BY_SESSION_SECS: u32 =
    SCHEDULED_DAILY_STOP_SESSION_SECS_IST - SCHEDULED_STOP_WINDOW_LEAD_SECS - 60;

/// The longest an attempt waits before it reads, plus the shortest read.
const ATTEMPT_SECS: u32 = TF_VERIFY_FIRST_SWEEP_WAIT_SECS as u32 + MIN_READ_SECS;

/// 09:00:00 IST: another day's check never reads during a session.
const SESSION_START_SECS_OF_DAY: u32 = 32_400;

const _: () = assert!(
    TF_VERIFY_TRIGGER_SECS_OF_DAY_IST + TF_VERIFY_RETRY_SECS + ATTEMPT_SECS < END_BY_SESSION_SECS,
    "at least one retry must fit between the trigger and the stop"
);

/// Today's date and the second of the day, both IST.
#[must_use]
pub fn ist_now() -> (NaiveDate, u32) {
    let now =
        chrono::Utc::now().naive_utc() + chrono::TimeDelta::seconds(IST_UTC_OFFSET_SECONDS_I64);
    (now.date(), now.time().num_seconds_from_midnight())
}

/// Seconds until the next attempt, or `None` when `status` is the day's final
/// answer: it judged everything it read, the attempts are used up, or the
/// next one would not end before the stop. Pure, O(1).
#[must_use]
pub fn next_attempt_in_secs(status: &str, attempts_done: u32, now_secs_of_day: u32) -> Option<u32> {
    if !matches!(status, "blind" | "degraded") || attempts_done >= TF_VERIFY_MAX_ATTEMPTS {
        return None;
    }
    let start = now_secs_of_day.saturating_add(TF_VERIFY_RETRY_SECS);
    let end = start.saturating_add(ATTEMPT_SECS);
    let fits = end <= EARLY_STOP_END_BY_SECS_OF_DAY
        || (now_secs_of_day >= SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST
            && end <= END_BY_SESSION_SECS);
    fits.then_some(TF_VERIFY_RETRY_SECS)
}

/// How long a read starting at `now_secs_of_day` may take: the usual budget,
/// cut so it ends before the stop. A read too late for even the shortest one
/// keeps the usual budget, as before. Pure, O(1).
#[must_use]
pub fn read_budget_secs(now_secs_of_day: u32) -> u64 {
    let deadline = if now_secs_of_day < SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST {
        EARLY_STOP_END_BY_SECS_OF_DAY
    } else {
        END_BY_SESSION_SECS
    };
    let left = deadline.saturating_sub(now_secs_of_day);
    if left < MIN_READ_SECS {
        return TF_VERIFY_RUN_BUDGET_SECS;
    }
    TF_VERIFY_RUN_BUDGET_SECS.min(u64::from(left))
}

/// Whether a whole check of another day started at `now_secs_of_day` stays
/// out of the session and clear of the stop. Pure, O(1).
#[must_use]
pub fn other_day_fits(now_secs_of_day: u32) -> bool {
    let end = u64::from(now_secs_of_day) + TF_VERIFY_RUN_BUDGET_SECS + 60;
    let clear_of_stop = end <= u64::from(EARLY_STOP_END_BY_SECS_OF_DAY)
        || (now_secs_of_day >= SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST
            && end <= u64::from(END_BY_SESSION_SECS));
    let clear_of_session = end <= u64::from(SESSION_START_SECS_OF_DAY)
        || now_secs_of_day >= TF_VERIFY_TRIGGER_SECS_OF_DAY_IST;
    clear_of_stop && clear_of_session
}

/// Weekend `FullDay` (e.g. Union Budget Saturday) afternoon cutoff
/// (`16:44:00 IST` = `60_240` s), one minute clear of the `16:45 IST` stop.
const BUDGET_SAT_END_BY_SECS_OF_DAY: u32 = 16 * 3_600 + 44 * 60;

/// Date- and calendar-aware version of [`other_day_fits`]: keeps another day's
/// check clear of live sessions (including MCX Choice B evening weekdays until
/// `23:34` summer / `23:59` winter, Budget Saturday `16:45` box stop, and
/// Muhurat / custom `own_session` windows) and the `16:25..16:45` stop window
/// (Quote 73). Pure, O(1).
#[must_use]
pub fn other_day_fits_on(
    calendar: &TradingCalendar,
    date: NaiveDate,
    now_secs_of_day: u32,
) -> bool {
    let end = u64::from(now_secs_of_day) + TF_VERIFY_RUN_BUDGET_SECS + 60;
    let clear_of_stop = end <= u64::from(EARLY_STOP_END_BY_SECS_OF_DAY)
        || (now_secs_of_day >= SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST
            && end <= u64::from(END_BY_SESSION_SECS));
    let trading = calendar.is_trading_day(date);
    let is_muhurat = calendar.is_muhurat_trading_day(date);
    let own_session = calendar.own_session_secs(date);

    if trading && !tickvault_common::market_hours::is_weekend_date(date) && own_session.is_none() {
        let mcx_end = tickvault_common::market_hours::effective_session_persist_end_secs_ist(date);
        let muhurat_end = if is_muhurat {
            calendar
                .muhurat_session_secs(date)
                .map_or(86_400, |(_, e)| e)
        } else {
            0
        };
        let combined_end = mcx_end.max(muhurat_end);
        let clear_of_session =
            end <= u64::from(SESSION_START_SECS_OF_DAY) || now_secs_of_day >= combined_end;
        return clear_of_stop && clear_of_session;
    }

    if tickvault_common::market_hours::is_weekend_full_day_on(
        date,
        trading,
        is_muhurat,
        own_session.is_some(),
    ) {
        let morning_ok = clear_of_stop && end <= u64::from(SESSION_START_SECS_OF_DAY);
        let afternoon_ok = now_secs_of_day >= TF_VERIFY_TRIGGER_SECS_OF_DAY_IST
            && end <= u64::from(BUDGET_SAT_END_BY_SECS_OF_DAY);
        return morning_ok || afternoon_ok;
    }

    if let Some((open, close)) = own_session {
        let clear_of_session = end <= u64::from(open) || now_secs_of_day >= close;
        return clear_of_stop && clear_of_session;
    }

    if is_muhurat {
        let (open, close) = calendar.muhurat_session_secs(date).unwrap_or((
            tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
            tickvault_common::constants::MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
        ));
        let clear_of_session = end <= u64::from(open) || now_secs_of_day >= close;
        return clear_of_stop && clear_of_session;
    }

    clear_of_stop
}

/// Reads the answer the check of `date` saved about itself. Pure.
#[must_use]
pub fn select_run_status_sql(date: NaiveDate) -> String {
    let ts_micros = deterministic_run_ts_nanos(ist_day_start_nanos(date)) / 1_000;
    format!(
        "SELECT run_status FROM tf_consistency_audit WHERE ts = {ts_micros} \
         AND feed = 'dhan' AND category = 'run_summary' LIMIT 1"
    )
}

/// The saved answer in a [`select_run_status_sql`] reply; `Ok(None)` when the
/// day has no row, `Err` when the reply is not a result. Pure.
///
/// # Errors
/// A body that is not JSON or carries no `dataset`.
pub fn parse_run_status(body: &str) -> Result<Option<String>, String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let rows = v
        .get("dataset")
        .and_then(serde_json::Value::as_array)
        .ok_or("no dataset")?;
    Ok(rows
        .first()
        .and_then(|row| row.get(0))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned))
}

/// Checks the previous session day when its own check never reached an answer
/// (no pass file, and no saved `pass` or `mismatch`). Returns `false` when
/// that day still needs a check and this was not the moment for it. The usual
/// Telegram is sent only when this check reached an answer. The last argument
/// is [`ist_now`].
pub async fn check_previous_session(
    questdb: &QuestDbConfig,
    calendar: &TradingCalendar,
    notifier: &std::sync::Arc<NotificationService>,
    (today, now): (NaiveDate, u32),
) -> bool {
    let Some(date) = previous_trading_day(calendar, today) else {
        return true;
    };
    if crate::daily_task_marker::daily_marker_exists(TF_CONSISTENCY_MARKER_TASK, date) {
        return true;
    }
    if !other_day_fits_on(calendar, today, now) {
        info!(%date, "tf_consistency: the previous session day waits until after today's check");
        return false;
    }
    let exec_url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(TF_VERIFY_HTTP_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return false;
    };
    tickvault_storage::tf_consistency_audit_persistence::ensure_tf_consistency_audit_table(questdb)
        .await;
    let saved = match http_get_text(&client, &exec_url, &select_run_status_sql(date)).await {
        Ok(body) => parse_run_status(&body),
        Err((reason, _)) => Err(reason),
    };
    match saved {
        Ok(Some(status)) if matches!(status.as_str(), "pass" | "mismatch") => return true,
        Ok(_) => {}
        Err(reason) => {
            warn!(%date, %reason, "tf_consistency: the previous day's answer could not be read");
            return false;
        }
    }
    if !settled_without_a_sweep(&client, &exec_url, date, &read_tables()).await {
        info!(%date, "tf_consistency: the previous session day still has candles on their way in");
        return false;
    }
    let summary = run_tf_consistency(questdb, date).await;
    let status = summary.status_label.clone();
    warn!(%date, %status, "tf_consistency: the previous session day had no finished check; checked now");
    if matches!(status.as_str(), "pass" | "mismatch") {
        notifier.notify(summary_event(summary));
    }
    if status == "pass"
        && let Err(err) =
            crate::daily_task_marker::try_write_daily_marker(TF_CONSISTENCY_MARKER_TASK, date)
    {
        error!(
            code = ErrorCode::TfVerify02RunDegraded.code_str(),
            stage = "previous_day_marker",
            %date,
            ?err,
            "TF-VERIFY-02: the previous day's pass file could not be saved — the next start \
             reads its saved answer instead"
        );
    }
    matches!(status.as_str(), "pass" | "mismatch" | "no_data")
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn hm(h: u32, m: u32) -> u32 {
        h * 3600 + m * 60
    }

    #[test]
    fn test_next_attempt_in_secs_retries_only_an_answer_that_vouches_for_nothing() {
        for status in ["blind", "degraded"] {
            assert_eq!(next_attempt_in_secs(status, 1, hm(16, 0)), Some(300));
        }
        for status in ["pass", "mismatch", "no_data"] {
            assert_eq!(next_attempt_in_secs(status, 1, hm(16, 0)), None, "{status}");
        }
        assert_eq!(
            next_attempt_in_secs("blind", TF_VERIFY_MAX_ATTEMPTS, hm(16, 0)),
            None
        );
    }

    /// Every attempt that is started ends before the stop window (16:25-16:45 IST
    /// under Quote 73), and a post-stop evening start keeps its retries.
    #[test]
    fn test_next_attempt_in_secs_never_runs_into_the_stop() {
        for now in 0..SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST {
            if let Some(wait) = next_attempt_in_secs("blind", 1, now) {
                let start = now + wait;
                let read_starts = start + TF_VERIFY_FIRST_SWEEP_WAIT_SECS as u32;
                let end = u64::from(read_starts) + read_budget_secs(read_starts);
                assert!(
                    end < u64::from(SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST),
                    "{now}"
                );
            }
        }
        assert_eq!(next_attempt_in_secs("blind", 1, hm(16, 10)), Some(300));
        assert_eq!(next_attempt_in_secs("blind", 1, hm(16, 11)), None);
        assert_eq!(next_attempt_in_secs("blind", 1, hm(16, 30)), None);
        assert_eq!(next_attempt_in_secs("blind", 1, hm(16, 45)), Some(300));
        assert_eq!(next_attempt_in_secs("blind", 1, hm(18, 0)), Some(300));
        assert_eq!(next_attempt_in_secs("blind", 1, hm(23, 58)), Some(300));
    }

    #[test]
    fn test_read_budget_secs_ends_before_the_stop() {
        assert_eq!(read_budget_secs(hm(15, 50)), TF_VERIFY_RUN_BUDGET_SECS);
        assert_eq!(read_budget_secs(hm(16, 14)), 600);
        assert_eq!(read_budget_secs(hm(16, 21)), TF_VERIFY_RUN_BUDGET_SECS);
        assert_eq!(read_budget_secs(hm(19, 0)), TF_VERIFY_RUN_BUDGET_SECS);
    }

    #[test]
    fn test_other_day_fits_keeps_out_of_the_session_and_the_stop() {
        for (at, fits) in [
            (hm(0, 15), true),
            (hm(0, 30), true),
            (hm(0, 50), true),
            (hm(8, 31), true),
            (hm(8, 45), false),
            (hm(11, 0), false),
            (hm(15, 44), false),
            (hm(15, 55), true),
            (hm(16, 8), true),
            (hm(16, 15), false),
            (hm(16, 30), false),
            (hm(16, 45), true),
            (hm(23, 55), true),
        ] {
            assert_eq!(other_day_fits(at), fits, "{at}");
        }
    }

    #[test]
    fn test_ist_now_is_a_second_of_the_day() {
        let (_, now) = ist_now();
        assert!(now < 86_400);
    }

    #[test]
    fn test_select_run_status_sql_and_parse_run_status() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 23).expect("date");
        let sql = select_run_status_sql(day);
        let micros = (ist_day_start_nanos(day) / 1_000_000_000
            + i64::from(TF_VERIFY_TRIGGER_SECS_OF_DAY_IST))
            * 1_000_000;
        assert!(sql.contains(&format!("ts = {micros} ")), "{sql}");
        assert!(sql.contains("category = 'run_summary'"));
        assert_eq!(
            parse_run_status(r#"{"dataset":[["blind"]]}"#),
            Ok(Some("blind".to_string()))
        );
        assert_eq!(parse_run_status(r#"{"dataset":[]}"#), Ok(None));
        assert!(parse_run_status(r#"{"error":"table"}"#).is_err());
        assert!(parse_run_status("nope").is_err());
    }
}
