//! What the option traded at on its last day, from our own stored 1-second
//! candles: the lowest and highest price from the candle the day's first paper
//! fill of that contract was decided on to the end of the day.
//!
//! brutex starts the window at the trip's own entry. The book does not keep
//! that instant, so the window starts at the contract's FIRST paper fill of
//! the day: never later than brutex's, so never a kinder price. A fill row is
//! stamped when its fill window (up to a minute) is over, after the shares
//! were bought, so the end of the candle the order was decided on is taken
//! when it is earlier. With no fill row the window starts at the open. No
//! candle at all in the window is "awaiting",
//! where brutex books 5 paise: our position was opened by a trade, so an
//! empty answer means missing data.
//!
//! Three bounded reads per waiting position, after hours, never on the price
//! path. The candle read is O(all instruments' candles in the window) in the
//! database, because `security_id` is not indexed there.

use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::wal_suspension_watcher::fetch_wal_tables;
use tickvault_trading::brutex_host::worst_fill::rupees_to_paise;

use crate::live_fill_report::recheck::ts_text;
use crate::live_fill_report::rows::parse_ts_nanos;
use crate::live_fill_report::wal_settled;

/// Limit of one database read, seconds.
const READ_TIMEOUT_SECS: u64 = 10;
/// The open of the session the window falls back to, seconds of the day.
const SESSION_OPEN_SECS: i64 = 9 * 3_600 + 15 * 60;
const DAY_SECS: i64 = 86_400;
const NANOS_PER_SEC: i64 = 1_000_000_000;
/// The database answered and holds no price of the contract in the window: it
/// never traded there, or its candles have already left the database.
pub(crate) const NO_STORED_PRICE: &str = "no_stored_price_of_the_option";

fn day_start_secs(day: NaiveDate) -> i64 {
    day.and_time(chrono::NaiveTime::MIN).and_utc().timestamp()
}

/// The first paper fill of the contract on `day`: when it was booked, and the
/// end of the candle it was decided on (the first second it could fill in).
fn first_fill_sql(day: NaiveDate, security_id: u64, segment: ExchangeSegment) -> String {
    format!(
        "SELECT min(ts), min(candle_end) FROM live_order_events WHERE ts IN '{day}' AND event = 'fill' \
         AND security_id = {security_id} AND segment = '{}' AND feed = 'dhan'",
        segment.as_str()
    )
}

/// The lowest and highest price from `from_secs` (IST) to the end of `day`.
fn range_sql(day: NaiveDate, from_secs: i64, security_id: u64, segment: ExchangeSegment) -> String {
    format!(
        "SELECT min(low), max(high) FROM candles_1s WHERE ts >= '{}' AND ts < '{}' \
         AND security_id = {security_id} AND segment = '{}' AND feed = 'dhan'",
        ts_text(from_secs),
        ts_text(day_start_secs(day).saturating_add(DAY_SECS)),
        segment.as_str()
    )
}

/// The single row of an aggregate answer.
fn only_row(body: &str) -> Result<Vec<serde_json::Value>, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| "answer_not_json".to_owned())?;
    value
        .get("dataset")
        .and_then(|d| d.as_array())
        .and_then(|rows| rows.first())
        .and_then(|row| row.as_array())
        .cloned()
        .ok_or_else(|| "answer_has_no_row".to_owned())
}

/// Where the window starts: the earlier of the first fill's two instants,
/// never before the open; the open when there is no fill row.
fn window_start(day: NaiveDate, first_fill: &[serde_json::Value]) -> i64 {
    let open = day_start_secs(day).saturating_add(SESSION_OPEN_SECS);
    first_fill
        .iter()
        .filter_map(parse_ts_nanos)
        .min()
        .map_or(open, |ns| ns.div_euclid(NANOS_PER_SEC).max(open))
}

/// `(lowest, highest)` in paise.
fn range_of(row: &[serde_json::Value]) -> Result<(i64, i64), String> {
    let paise = |i: usize| {
        row.get(i)
            .and_then(serde_json::Value::as_f64)
            .and_then(|p| rupees_to_paise(p).ok())
    };
    match (paise(0), paise(1)) {
        (Some(low), Some(high)) => Ok((low, high)),
        _ => Err(NO_STORED_PRICE.to_owned()),
    }
}

async fn read_row(exec_url: &str, sql: &str) -> Result<Vec<serde_json::Value>, String> {
    let client = tickvault_storage::http_client::shared_probe_client()
        .map_err(|_| "database_client".to_owned())?;
    let limit = Duration::from_secs(READ_TIMEOUT_SECS);
    let read = async {
        let answer = client
            .get(exec_url)
            .timeout(limit)
            .query(&[("query", sql)])
            .send()
            .await
            .map_err(|_| "database_not_answering".to_owned())?;
        if !answer.status().is_success() {
            return Err(format!("database_status_{}", answer.status().as_u16()));
        }
        answer
            .text()
            .await
            .map_err(|_| "database_not_answering".to_owned())
    };
    let body = tokio::time::timeout(limit, read)
        .await
        .map_err(|_| "database_timeout".to_owned())??;
    only_row(&body)
}

/// The `(lowest, highest)` price of the contract on `day`, paise.
///
/// # Errors
/// Why it is not known yet, in one word: the caller waits and tries again.
pub(crate) async fn read_traded_range(
    exec_url: &str,
    day: NaiveDate,
    security_id: u64,
    segment: ExchangeSegment,
) -> Result<(i64, i64), String> {
    let client = tickvault_storage::http_client::shared_probe_client()
        .map_err(|_| "database_client".to_owned())?;
    let tables = tokio::time::timeout(
        Duration::from_secs(READ_TIMEOUT_SECS),
        fetch_wal_tables(client, exec_url),
    )
    .await
    .map_err(|_| "database_timeout".to_owned())?
    .map_err(|_| "database_not_answering".to_owned())?;
    if !wal_settled(&tables) {
        return Err("database_still_catching_up".to_owned());
    }
    let first_fill = read_row(exec_url, &first_fill_sql(day, security_id, segment)).await?;
    let from = window_start(day, &first_fill);
    let range = read_row(exec_url, &range_sql(day, from, security_id, segment)).await?;
    range_of(&range)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 29).expect("date")
    }

    #[test]
    fn test_read_traded_range_queries_name_the_contract_the_day_and_the_feed() {
        let fill = first_fill_sql(day(), 41, ExchangeSegment::NseFno);
        assert!(fill.contains("ts IN '2026-12-29' AND event = 'fill'"));
        let from = window_start(day(), &[serde_json::json!("2026-12-29T10:00:05.500000Z")]);
        let range = range_sql(day(), from, 41, ExchangeSegment::NseFno);
        assert!(
            range.contains("ts >= '2026-12-29T10:00:05.000000Z'"),
            "{range}"
        );
        assert!(
            range.contains("ts < '2026-12-30T00:00:00.000000Z'"),
            "{range}"
        );
        for sql in [fill, range] {
            assert!(sql.contains("security_id = 41 AND segment = 'NSE_FNO' AND feed = 'dhan'"));
        }
        // No fill row: from the open, never from later.
        let open = window_start(day(), &[serde_json::Value::Null]);
        assert_eq!(ts_text(open), "2026-12-29T09:15:00.000000Z");
        assert_eq!(window_start(day(), &[]), open);
    }

    /// The Fill row is written once the order's fill window is over, up to a
    /// minute after the shares were bought: a low inside that minute counts.
    #[test]
    fn test_regression_window_start_includes_the_minute_the_shares_were_bought_in() {
        let sql = first_fill_sql(day(), 41, ExchangeSegment::NseFno);
        assert!(sql.contains("min(ts), min(candle_end)"), "{sql}");
        let booked = serde_json::json!("2026-12-29T10:01:01.200000Z");
        let candle_end = serde_json::json!("2026-12-29T10:00:00.000000Z");
        let from = window_start(day(), &[booked.clone(), candle_end]);
        assert_eq!(ts_text(from), "2026-12-29T10:00:00.000000Z");
        // No candle on the row: the booking instant, as before.
        let from = window_start(day(), &[booked.clone(), serde_json::Value::Null]);
        assert_eq!(ts_text(from), "2026-12-29T10:01:01.000000Z");
        // A nonsense candle time never reaches back before the open.
        let from = window_start(day(), &[booked, serde_json::json!("1970-01-01T00:00:00Z")]);
        assert_eq!(ts_text(from), "2026-12-29T09:15:00.000000Z");
    }

    #[test]
    fn test_range_of_an_empty_window_is_not_a_price() {
        let row = only_row(r#"{"dataset": [[0.05, 136.25]]}"#).expect("row");
        assert_eq!(range_of(&row), Ok((5, 13_625)));
        for body in [
            r#"{"dataset": [[null, null]]}"#,
            r#"{"dataset": [[0.0, 1.0]]}"#,
            r#"{"dataset": [[1.0]]}"#,
        ] {
            assert!(range_of(&only_row(body).expect("row")).is_err(), "{body}");
        }
        for body in ["", "{}", r#"{"dataset": []}"#] {
            assert!(only_row(body).is_err(), "{body:?}");
        }
    }
}
