//! Gap rows for lines that were already down when the previous process died.
//!
//! The live gap tracker lives in memory. A line that dropped at 10:00 and was
//! still down when the whole app died at 10:20 left its drop row in
//! `ws_event_audit` and nothing in `feed_gap_audit`: the boot writes only the
//! time the APP was off. At boot this pairs that day's saved drops and
//! come-backs and writes one row per drop left open, ending at the last
//! message saved before the death (the boot's own row carries on from there).
//!
//! A drop that already has a gap row is left alone: a normal stop writes its
//! own row with the same start, and a second write would replace its end. When
//! either table cannot be read after a few tries, nothing is written and one
//! line says so.
//!
//! Honest limit: a drop whose own row never reached the database (written in
//! the last seconds before the death) is not seen.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde_json::Value;
use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::IST_UTC_OFFSET_NANOS;
use tickvault_common::feed::Feed;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::ws_event_types::{WS_EVENT_NO_DHAN_CODE, WsType};
use tickvault_storage::feed_gap_audit_persistence::FeedGapRow;
use tracing::warn;

use super::{
    NANOS_PER_DAY, TICK_CONSERVATION_MAX_READS, ist_date_of, read_query, session_window_nanos,
    write_down_row,
};

/// Pause between two tries of one read.
const OPEN_GAP_READ_SPACING_SECS: u64 = 30;

/// `feed_gap_audit.reason` of a line that was down when the process died.
pub const OPEN_AT_CRASH_REASON: &str = "open_at_crash";

/// The pools the live gap tracker covers. The order line keeps its own rows.
const PRICE_POOLS: [WsType; 3] = [WsType::MainFeed, WsType::Depth20, WsType::Depth200];

/// One line: its pool's position in [`PRICE_POOLS`] and its slot.
type Line = (usize, i64);

fn events_sql(from_micros: i64, to_micros: i64) -> String {
    format!(
        "select (ts / 1) as ts_micros, ws_type, connection_index, event_kind, reason, dhan_code \
         from ws_event_audit where ts >= {from_micros} and ts < {to_micros} \
         and feed = '{}' and {} order by ts",
        Feed::Dhan.as_str(),
        crate::ws_audit_consumer::held_set::NOT_A_CONTRACT_ROW_SQL
    )
}

fn written_gaps_sql(from_micros: i64, to_micros: i64) -> String {
    format!(
        "select (ts / 1) as ts_micros, ws_type, connection_index \
         from feed_gap_audit where ts >= {from_micros} and ts < {to_micros} \
         and feed = '{}'",
        Feed::Dhan.as_str()
    )
}

fn dataset(body: &str) -> Option<Vec<Vec<Value>>> {
    let mut reply: Value = serde_json::from_str(body).ok()?;
    serde_json::from_value(reply.get_mut("dataset")?.take()).ok()
}

/// `(start micros, line)` of a row whose first three columns are the time, the
/// pool and the slot; `None` for another pool.
fn line_of(row: &[Value]) -> Option<(i64, Line)> {
    let pool = row.get(1)?.as_str()?;
    let pool = PRICE_POOLS.iter().position(|p| p.as_str() == pool)?;
    Some((row.first()?.as_i64()?, (pool, row.get(2)?.as_i64()?)))
}

/// The gap rows still owed: drops with no later come-back and no row of their
/// own, from the FIRST drop to `end_ist_nanos`. A drop at or after that end is
/// covered whole by the process row. `None` when a reply is unreadable. Pure,
/// O(rows log lines).
fn open_gap_rows(events: &str, written_gaps: &str, end_ist_nanos: i64) -> Option<Vec<FeedGapRow>> {
    let written: BTreeSet<(i64, Line)> = dataset(written_gaps)?
        .iter()
        .filter_map(|row| line_of(row))
        .collect();
    let mut open: BTreeMap<Line, (i64, i64)> = BTreeMap::new();
    for row in dataset(events)? {
        let Some((ts_micros, line)) = line_of(&row) else {
            continue;
        };
        let text = |column: usize| row.get(column).and_then(Value::as_str).unwrap_or("");
        match text(3) {
            "connected" | "reconnected" => {
                open.remove(&line);
            }
            // The close every line makes at a normal stop is not a drop.
            "disconnected" | "disconnected_off_hours" | "outage_continued"
                if text(4) != "shutdown" =>
            {
                let code = row
                    .get(5)
                    .and_then(Value::as_i64)
                    .unwrap_or(WS_EVENT_NO_DHAN_CODE);
                open.entry(line).or_insert((ts_micros, code));
            }
            _ => {}
        }
    }
    Some(
        open.into_iter()
            .filter(|(line, (ts_micros, _))| !written.contains(&(*ts_micros, *line)))
            .filter_map(|((pool, connection_index), (ts_micros, dhan_code))| {
                let row = FeedGapRow {
                    gap_start_ist_nanos: ts_micros.saturating_mul(1_000),
                    gap_end_ist_nanos: end_ist_nanos,
                    feed: Feed::Dhan,
                    ws_type: *PRICE_POOLS.get(pool)?,
                    connection_index,
                    reason: OPEN_AT_CRASH_REASON,
                    dhan_code,
                    // Not known after the death.
                    instruments_held: 0,
                    attempts: 0,
                    // Ended by the process, not by a come-back.
                    open_at_shutdown: true,
                    silent_secs: None,
                };
                (row.down_secs() > 0).then_some(row)
            })
            .collect(),
    )
}

/// Reads the day the previous process died on and writes the rows owed.
/// Bounded by the socket count. Cold, once per boot.
pub(super) async fn write_open_socket_gaps(
    questdb: &QuestDbConfig,
    calendar: &TradingCalendar,
    previous_receipt_utc_nanos: Option<i64>,
    process_start_ist_nanos: i64,
) {
    let Some(previous) = previous_receipt_utc_nanos else {
        return;
    };
    let last_message = previous.saturating_add(IST_UTC_OFFSET_NANOS);
    let day_start = last_message.saturating_sub(last_message.rem_euclid(NANOS_PER_DAY));
    let Some((_, close)) =
        ist_date_of(day_start).and_then(|day| session_window_nanos(calendar, day))
    else {
        return;
    };
    let from = day_start / 1_000;
    // Only what an earlier process wrote.
    let to = process_start_ist_nanos.min(day_start.saturating_add(NANOS_PER_DAY)) / 1_000;
    let end = last_message.min(day_start.saturating_add(close));
    let events = read_with_retry(&events_sql(from, to), questdb).await;
    let written = read_with_retry(&written_gaps_sql(from, to), questdb).await;
    let rows = events
        .zip(written)
        .and_then(|(events, written)| open_gap_rows(&events, &written, end));
    let Some(rows) = rows else {
        warn!(
            "feed_gap_audit: could not tell which lines were already down when the previous \
             process died; no row was added for them"
        );
        return;
    };
    for row in rows {
        write_down_row(questdb, &row).await;
    }
}

/// [`read_query`], tried again while the database is still starting.
async fn read_with_retry(sql: &str, questdb: &QuestDbConfig) -> Option<String> {
    for attempt in 1..=TICK_CONSERVATION_MAX_READS {
        if let Some(body) = read_query(sql, questdb).await {
            return Some(body);
        }
        if attempt < TICK_CONSERVATION_MAX_READS {
            tokio::time::sleep(Duration::from_secs(OPEN_GAP_READ_SPACING_SECS)).await;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::super::NANOS_PER_SEC;
    use super::*;

    const MICROS: i64 = 1_000_000;

    fn body(rows: Value) -> String {
        serde_json::json!({ "dataset": rows }).to_string()
    }

    fn end(secs: i64) -> i64 {
        secs * NANOS_PER_SEC
    }

    #[test]
    fn test_open_gap_rows_writes_the_first_drop_of_a_line_that_never_came_back() {
        let events = body(serde_json::json!([
            [10 * MICROS, "main_feed", 1, "disconnected", "eof", 800],
            [12 * MICROS, "main_feed", 1, "outage_continued", "eof", -1],
            [11 * MICROS, "main_feed", 2, "disconnected", "eof", -1],
            [13 * MICROS, "main_feed", 2, "reconnected", "subscribed", -1],
            [14 * MICROS, "order_update", 0, "disconnected", "eof", -1],
        ]));
        let rows = open_gap_rows(&events, &body(serde_json::json!([])), end(70)).expect("rows");
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = rows[0];
        assert_eq!(row.gap_start_ist_nanos, end(10));
        assert_eq!(row.down_secs(), 60);
        assert_eq!((row.connection_index, row.dhan_code), (1, 800));
        assert_eq!(row.ws_type, WsType::MainFeed);
        assert_eq!(row.reason, OPEN_AT_CRASH_REASON);
        assert!(row.open_at_shutdown);
    }

    /// A normal stop already wrote the row with this start; writing it again
    /// would replace its real end.
    #[test]
    fn test_open_gap_rows_never_touches_a_gap_that_has_its_row() {
        let events = body(serde_json::json!([
            [10 * MICROS, "main_feed", 1, "disconnected", "eof", -1],
            [
                40 * MICROS,
                "main_feed",
                1,
                "outage_continued",
                "shutdown",
                -1
            ],
            // Only the normal stop's own close.
            [40 * MICROS, "main_feed", 3, "disconnected", "shutdown", -1],
        ]));
        let written = body(serde_json::json!([[10 * MICROS, "main_feed", 1]]));
        assert_eq!(open_gap_rows(&events, &written, end(70)), Some(Vec::new()));
        // The same slot number in another pool is another line.
        let other_pool = body(serde_json::json!([[10 * MICROS, "depth_20", 1]]));
        assert_eq!(
            open_gap_rows(&events, &other_pool, end(70)).map(|r| r.len()),
            Some(1)
        );
    }

    #[test]
    fn test_open_gap_rows_writes_nothing_past_the_last_message_or_on_a_bad_reply() {
        let events = body(serde_json::json!([[
            70 * MICROS,
            "main_feed",
            1,
            "disconnected",
            "eof",
            -1
        ]]));
        let none = body(serde_json::json!([]));
        assert_eq!(open_gap_rows(&events, &none, end(70)), Some(Vec::new()));
        assert_eq!(open_gap_rows(&events, "not json", end(90)), None);
        assert_eq!(open_gap_rows(r#"{"ddl":"OK"}"#, &none, end(90)), None);
    }

    #[test]
    fn test_write_open_socket_gaps_sql_reads_one_bounded_day() {
        assert_eq!(
            events_sql(1, 2),
            "select (ts / 1) as ts_micros, ws_type, connection_index, event_kind, reason, \
             dhan_code from ws_event_audit where ts >= 1 and ts < 2 and feed = 'dhan' \
             and event_kind not in ('contract_subscribed', 'contract_unsubscribed') order by ts"
        );
        assert!(written_gaps_sql(1, 2).contains("from feed_gap_audit where ts >= 1 and ts < 2"));
    }
}
