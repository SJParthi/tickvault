//! Rows for an outage the boot could not finish writing in one go.
//!
//! - [`missed_session_gap_row`]: the server died inside a session and came
//!   back after that session closed (the same evening, the next morning or
//!   after a weekend). The mid-session boot row does not cover that case, so
//!   the worst outages used to leave no row.
//! - [`rewrite_at_first_price`]: the mid-session boot row is written at once,
//!   ending at the boot, and written again with the real end when the first
//!   live message arrives. Both writes share the start, so the second
//!   replaces the first.
//! - [`day_has_no_row`]: whether a day still needs its price-count row, for a
//!   process that started after the daily check.
//!
//! Honest limits: only the session the server died in gets a row, so a later
//! session that passed entirely while it was off has none. The first message
//! is looked for once a second, and only after the first write: a write that
//! had to be retried (about a minute at most) can end the row that much late.

use std::path::Path;
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::IST_UTC_OFFSET_NANOS;
use tickvault_common::feed::Feed;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::ws_event_types::{WS_EVENT_NO_DHAN_CODE, WsType};
use tickvault_core::websocket::pool_budget::{DhanEndpointType, slot_owner};
use tickvault_core::websocket::pool_supervisor::snapshot_frame_activity;
use tickvault_storage::audit_spill::AuditSpillTable;
use tickvault_storage::feed_gap_audit_persistence::FeedGapRow;
use tickvault_storage::off_worker::off_worker;
use tracing::warn;

use super::{
    NANOS_PER_DAY, NANOS_PER_SEC, PROCESS_DOWN_CONNECTION_INDEX, PROCESS_DOWN_REASON,
    TICK_CONSERVATION_MAX_READS, TICK_CONSERVATION_READ_SPACING_SECS, ist_date_of, read_count,
    run_one_check, session_window_nanos, write_down_row,
};

/// Shortest cut at the END of a session worth a row. The feed can go quiet
/// for a few seconds before the close on a day that stopped normally.
pub const MISSED_SESSION_MIN_GAP_SECS: i64 = 60;

/// How often the first live message is looked for.
const FIRST_PRICE_POLL_SECS: u64 = 1;

/// The whole-process downtime row from `start` to `end` (IST nanos). Pure.
pub(super) const fn process_down_row(start: i64, end: i64) -> FeedGapRow {
    FeedGapRow {
        gap_start_ist_nanos: start,
        gap_end_ist_nanos: end,
        feed: Feed::Dhan,
        ws_type: WsType::MainFeed,
        connection_index: PROCESS_DOWN_CONNECTION_INDEX,
        reason: PROCESS_DOWN_REASON,
        dhan_code: WS_EVENT_NO_DHAN_CODE,
        instruments_held: 0,
        attempts: 0,
        open_at_shutdown: false,
        silent_secs: None,
    }
}

/// The row for the rest of the session the previous process died in, when
/// this process started only after that session closed. `session` is the
/// session of the PREVIOUS receipt's day (`(open, close)`, nanos of day). A
/// receipt from before the open starts the gap at the open. `None` when the
/// previous process saw the session through, or the session is still running
/// (the mid-session boot row covers that). Pure, O(1).
#[must_use]
pub fn missed_session_gap_row(
    previous_receipt_utc_nanos: Option<i64>,
    now_utc_nanos: i64,
    session: Option<(i64, i64)>,
) -> Option<FeedGapRow> {
    let (open, close) = session?;
    let previous = previous_receipt_utc_nanos?.saturating_add(IST_UTC_OFFSET_NANOS);
    let day_start = previous.saturating_sub(previous.rem_euclid(NANOS_PER_DAY));
    let start = previous.max(day_start.saturating_add(open));
    let end = day_start.saturating_add(close);
    let session_over = now_utc_nanos.saturating_add(IST_UTC_OFFSET_NANOS) >= end;
    let long_enough =
        end.saturating_sub(start) >= MISSED_SESSION_MIN_GAP_SECS.saturating_mul(NANOS_PER_SEC);
    (session_over && long_enough).then(|| process_down_row(start, end))
}

/// Writes [`missed_session_gap_row`], and for an earlier day with no
/// price-count row, one marked `partial`. The same day's price-count row is
/// left to the daily loop. Cold, once per boot.
pub(super) async fn write_missed_session(
    questdb: &QuestDbConfig,
    calendar: &TradingCalendar,
    previous_receipt_utc_nanos: Option<i64>,
    process_start_ist_nanos: i64,
    now_utc_nanos: &impl Fn() -> i64,
) {
    let now = now_utc_nanos();
    let day = previous_receipt_utc_nanos
        .and_then(|p| ist_date_of(p.saturating_add(IST_UTC_OFFSET_NANOS)));
    let session = day.and_then(|d| session_window_nanos(calendar, d));
    let Some(row) = missed_session_gap_row(previous_receipt_utc_nanos, now, session) else {
        return;
    };
    write_down_row(questdb, &row).await;
    let Some(day) = day else { return };
    if ist_date_of(now.saturating_add(IST_UTC_OFFSET_NANOS)) != Some(day)
        && day_has_no_row(questdb, day).await
    {
        run_one_check(
            questdb,
            day,
            row.gap_start_ist_nanos,
            process_start_ist_nanos,
            now_utc_nanos,
        )
        .await;
    }
}

/// Whether a price-count row of `day` waits in `dir` for the database: it was
/// journalled while the database was down and lands later. Cold: the folder
/// is empty on a healthy evening.
fn receipt_waiting(dir: &Path, day: NaiveDate) -> bool {
    let Some(midnight) = day.and_hms_opt(0, 0, 0) else {
        return false;
    };
    let secs = midnight.and_utc().timestamp();
    // Either unit the row writer may use.
    let micros = format!("trading_date_ist={secs}000000t");
    let nanos = format!("trading_date_ist={secs}000000000n");
    std::fs::read_dir(dir).is_ok_and(|files| {
        files.flatten().any(|file| {
            std::fs::read_to_string(file.path())
                .is_ok_and(|text| text.contains(&micros) || text.contains(&nanos))
        })
    })
}

/// `true` only when the database answered that `day` has no price-count row
/// and none waits on disk. An unreadable answer is retried, then read as
/// "leave it alone".
pub(super) async fn day_has_no_row(questdb: &QuestDbConfig, day: NaiveDate) -> bool {
    let waiting = AuditSpillTable::TickConservationAudit.default_dir();
    if off_worker(|| receipt_waiting(&waiting, day)) {
        return false;
    }
    let sql = format!(
        "select count() from tick_conservation_audit \
         where trading_date_ist = '{day}T00:00:00.000000Z' and feed = '{}'",
        Feed::Dhan.as_str()
    );
    for attempt in 1..=TICK_CONSERVATION_MAX_READS {
        if let Some(rows) = read_count(&sql, questdb).await {
            return rows == 0;
        }
        if attempt < TICK_CONSERVATION_MAX_READS {
            tokio::time::sleep(Duration::from_secs(TICK_CONSERVATION_READ_SPACING_SECS)).await;
        }
    }
    warn!(
        %day,
        "tick conservation: could not tell whether this day already has a price-count row; \
         none was added"
    );
    false
}

/// The main-feed line heard longest ago, UTC epoch millis, `None` before any
/// line of this process was heard. Each slot keeps its LATEST message, so this
/// is the first message only for a caller that polls from the start. O(32),
/// no allocation.
pub(super) fn first_main_feed_message_ms() -> Option<i64> {
    snapshot_frame_activity()
        .into_iter()
        .enumerate()
        .filter(|&(slot, ms)| {
            ms > 0
                && u8::try_from(slot)
                    .ok()
                    .and_then(slot_owner)
                    .is_some_and(|(_, endpoint)| endpoint == DhanEndpointType::MainFeed)
        })
        .map(|(_, ms)| ms)
        .min()
}

/// `row` ending when messages came back, or at the session close when they
/// did not come back before it. `None` while neither has happened. Pure.
fn row_with_real_end(
    row: &FeedGapRow,
    first_message_utc_ms: Option<i64>,
    now_ist_nanos: i64,
    close_ist_nanos: i64,
) -> Option<FeedGapRow> {
    let back = first_message_utc_ms.map(|ms| {
        ms.saturating_mul(1_000_000)
            .saturating_add(IST_UTC_OFFSET_NANOS)
    });
    let end = match back {
        Some(at) => at.min(close_ist_nanos),
        None if now_ist_nanos >= close_ist_nanos => close_ist_nanos,
        None => return None,
    };
    Some(FeedGapRow {
        gap_end_ist_nanos: end.max(row.gap_end_ist_nanos),
        ..*row
    })
}

/// Waits for the first live message (at the latest, the session close) and
/// writes `row` again with that end. Returns at once with no row to extend.
/// Its own wait on the daily task, never the feed path.
pub(super) async fn rewrite_at_first_price(
    questdb: &QuestDbConfig,
    row: Option<FeedGapRow>,
    calendar: &TradingCalendar,
    first_message_utc_ms: impl Fn() -> Option<i64>,
    now_utc_nanos: &impl Fn() -> i64,
) {
    let Some(row) = row else { return };
    let day_start = row.trading_date_ist_nanos();
    let Some((_, close)) =
        ist_date_of(day_start).and_then(|day| session_window_nanos(calendar, day))
    else {
        return;
    };
    let close = day_start.saturating_add(close);
    loop {
        tokio::time::sleep(Duration::from_secs(FIRST_PRICE_POLL_SECS)).await;
        let now_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
        if let Some(ended) = row_with_real_end(&row, first_message_utc_ms(), now_ist, close) {
            write_down_row(questdb, &ended).await;
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-10 (a Tuesday) 00:00 IST, IST epoch nanos.
    const DAY: i64 = 1_794_268_800 * NANOS_PER_SEC;
    const SESSION: Option<(i64, i64)> = Some((33_300 * NANOS_PER_SEC, 56_700 * NANOS_PER_SEC));

    fn at(secs_of_day: i64) -> i64 {
        DAY + secs_of_day * NANOS_PER_SEC
    }
    fn utc(ist_nanos: i64) -> i64 {
        ist_nanos - IST_UTC_OFFSET_NANOS
    }

    /// Death at 14:00: back at 16:00, the next morning or after a weekend, the
    /// row runs from 14:00 to that day's 15:45 close.
    #[test]
    fn test_missed_session_gap_row_covers_a_return_after_the_close() {
        assert_eq!(
            ist_date_of(DAY),
            NaiveDate::from_ymd_opt(2026, 11, 10),
            "the fixture day"
        );
        let died = Some(utc(at(14 * 3_600)));
        for back in [
            at(16 * 3_600),
            at(8 * 3_600 + 1_800) + NANOS_PER_DAY,
            at(8 * 3_600 + 1_800) + 6 * NANOS_PER_DAY,
        ] {
            let row = missed_session_gap_row(died, utc(back), SESSION).expect("row");
            assert_eq!(row.gap_start_ist_nanos, at(14 * 3_600));
            assert_eq!(row.gap_end_ist_nanos, at(56_700));
            assert_eq!(row.down_secs(), 6_300);
            assert_eq!(row.reason, "process_down");
            assert_eq!(row.connection_index, -1);
        }
        let early =
            missed_session_gap_row(Some(utc(at(9 * 3_600 + 60))), utc(at(16 * 3_600)), SESSION);
        assert_eq!(
            early.map(|r| r.gap_start_ist_nanos),
            Some(at(33_300)),
            "a death before the open starts at the open"
        );
    }

    #[test]
    fn test_missed_session_gap_row_is_none_for_a_normal_stop_or_a_running_session() {
        let evening = utc(at(16 * 3_600));
        // Saw the close, or went quiet in its last seconds.
        for last in [at(56_700), at(56_700 - 59), at(16 * 3_600)] {
            assert_eq!(
                missed_session_gap_row(Some(utc(last)), evening, SESSION),
                None
            );
        }
        assert!(
            missed_session_gap_row(Some(utc(at(56_700 - 60))), evening, SESSION).is_some(),
            "the 60 s edge counts"
        );
        // Still in session: the mid-session boot row covers it.
        let died = Some(utc(at(14 * 3_600)));
        assert_eq!(
            missed_session_gap_row(died, utc(at(15 * 3_600)), SESSION),
            None
        );
        assert_eq!(missed_session_gap_row(died, evening, None), None, "holiday");
        assert_eq!(missed_session_gap_row(None, evening, SESSION), None);
    }

    /// A slow start: the boot wrote 14:00 to 14:30, prices came at 14:33.
    #[test]
    fn test_rewrite_at_first_price_ends_the_row_when_messages_come_back() {
        let row = process_down_row(at(14 * 3_600), at(14 * 3_600 + 1_800));
        let close = at(56_700);
        let ms = |ist: i64| Some(utc(ist) / 1_000_000);
        assert_eq!(row_with_real_end(&row, None, at(52_300), close), None);
        let ended = row_with_real_end(&row, ms(at(52_380)), at(52_381), close).expect("ended");
        assert_eq!(ended.gap_start_ist_nanos, row.gap_start_ist_nanos);
        assert_eq!(ended.down_secs(), 1_980, "33 minutes, not 30");
        // Never came back: the row ends at the close, not at the boot.
        let never = row_with_real_end(&row, None, close, close).expect("ended");
        assert_eq!(never.gap_end_ist_nanos, close);
        // A stamp from before the first write never shortens the row.
        let early = row_with_real_end(&row, ms(at(14 * 3_600)), at(52_381), close).expect("row");
        assert_eq!(early.gap_end_ist_nanos, row.gap_end_ist_nanos);
    }

    /// A full row that only waits for the database must not be shadowed by a
    /// later partial one.
    #[test]
    fn test_receipt_waiting_finds_only_the_row_of_that_day() {
        let dir = std::env::temp_dir().join(format!("tv-receipt-waiting-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let day = NaiveDate::from_ymd_opt(2026, 11, 10).expect("day");
        assert!(!receipt_waiting(&dir, day), "nothing waits");
        for (name, unit) in [("a.ilp", "000000t"), ("b.ilp", "000000000n")] {
            let row = format!(
                "tick_conservation_audit,feed=dhan trading_date_ist={}{unit},accepted_rows=1i 1",
                DAY / NANOS_PER_SEC
            );
            let file = dir.join(name);
            std::fs::write(&file, row).expect("write");
            assert!(receipt_waiting(&dir, day), "{name}");
            assert!(!receipt_waiting(&dir, day.succ_opt().expect("next")));
            std::fs::remove_file(&file).expect("remove");
        }
        assert!(!receipt_waiting(&dir.join("absent"), day));
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn test_first_main_feed_message_ms_is_a_past_instant_or_none() {
        // Other tests in this binary may drive sockets, so only the shape is
        // fixed here: never a zero or negative stamp.
        assert!(first_main_feed_message_ms().is_none_or(|ms| ms > 0));
    }
}
