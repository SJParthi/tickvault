//! The official closing price on the Stocks pages (owner, 2026-12-25: "After
//! the close, show the exchange's official closing price on the Stocks pages").
//!
//! From 15:41 IST Dhan sends each stock again with its official close as the
//! last price. Those packets never reach `ticks`, so a page reading only
//! `ticks` ends the day at the last real trade while every chart ends at the
//! official price. The candle fold already puts that price in the bar of the
//! stock's last trade, so a read made after the close takes it from there: the
//! stock's last `candles_1m` row of the day.
//!
//! Display only. The trade time, the volume, the turnover estimate and
//! yesterday's close stay those of the `ticks` row; the change is worked out
//! from the new price. `/api/fno-stocks`, `/api/stock-movers` and the published
//! movers universe all pass through [`apply`].
//!
//! # Limits
//!
//! - The database marks no bar as "official": a stock whose official price has
//!   not arrived (some come only at 15:50 to 16:00) or whose bar was not
//!   rewritten shows its last trade, as its chart does. A settled answer is
//!   kept for 60 s, so a late price shows within about a minute.
//! - A failed candle read shows the last trades, with one `warn!`.
//!
//! Cost: cold path, one more bounded query per page build after the close,
//! O(stocks) to merge.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{NaiveDateTime, Timelike};
use tickvault_common::constants::{EXCHANGE_SEGMENT_NSE_EQ, MARKET_CLOSE_IST_NANOS};
use tickvault_common::operator_movers_wire::MAX_SOURCE_BYTES;
use tickvault_common::segment::{segment_code_to_str, segment_str_to_code};

use super::fno_stocks::{FNO_STOCKS_FEED, TickRow, parse_stored_ts, query_rows};

/// Short: the publisher bounds a whole build at 10 s and the `ticks` read
/// before this one may take 8. The portal's box helper waits this much longer
/// for the local API too (pinned by a test there).
pub const CLOSING_QUERY_TIMEOUT: Duration = Duration::from_millis(1_500);

/// A stock's last 1-minute bar.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LastBar {
    security_id: u64,
    segment_code: u8,
    close: f64,
    /// Start of the bar, naive IST.
    start: NaiveDateTime,
}

/// Whether a read of the day as it stood at `at` is a read after that day's
/// close: 15:45 IST, or the end of its Muhurat session (`start`, `end` in
/// seconds of the IST day) once that has begun. O(1).
fn is_after_close(at: NaiveDateTime, muhurat: Option<(u32, u32)>) -> bool {
    let secs = at.num_seconds_from_midnight();
    match muhurat {
        Some((start, end)) if secs >= start => secs >= end,
        _ => i64::from(secs) * 1_000_000_000 >= MARKET_CLOSE_IST_NANOS,
    }
}

fn minute_of(ts: NaiveDateTime) -> i64 {
    ts.and_utc().timestamp().div_euclid(60)
}

/// Each priced stock's last bar at or before `at`. The bar of its last trade
/// is wanted, so nothing before the earliest of those is read. `None` with no
/// rows. Every value is a number or a constant.
fn closing_sql(rows: &[TickRow], at: NaiveDateTime) -> Option<String> {
    let earliest = rows.iter().map(|r| r.ts).min()?;
    let ids: Vec<String> = rows.iter().map(|r| r.security_id.to_string()).collect();
    Some(format!(
        "SELECT security_id, segment, close, ts FROM candles_1m \
         WHERE segment = '{}' AND feed = '{FNO_STOCKS_FEED}' AND ts >= '{}' AND ts <= '{}' \
         AND security_id IN ({}) \
         LATEST ON ts PARTITION BY security_id, segment LIMIT {}",
        segment_code_to_str(EXCHANGE_SEGMENT_NSE_EQ),
        earliest.format("%Y-%m-%dT%H:%M:00.000000Z"),
        at.format("%Y-%m-%dT%H:%M:%S.000000Z"),
        ids.join(","),
        rows.len() + 1,
    ))
}

/// One row of [`closing_sql`]; `None` without a usable price.
fn parse_last_bar(row: &[serde_json::Value]) -> Option<LastBar> {
    Some(LastBar {
        security_id: row.first()?.as_u64()?,
        segment_code: segment_str_to_code(row.get(1)?.as_str()?)?,
        close: row.get(2)?.as_f64().filter(|p| p.is_finite() && *p > 0.0)?,
        start: parse_stored_ts(row.get(3)?)?,
    })
}

/// Gives each row the price its last bar ends at. A bar older than the row's
/// own trade is not the day's last one: that row keeps its trade. A row with
/// no usable price stays refused. The day's high and low widen to hold the new
/// price, as the candle's do. O(rows + bars).
fn overlay(rows: &mut [TickRow], bars: &[LastBar]) {
    let bars: HashMap<(u64, u8), &LastBar> = bars
        .iter()
        .map(|b| ((b.security_id, b.segment_code), b))
        .collect();
    for r in rows {
        let Some(bar) = bars.get(&(r.security_id, r.segment_code)) else {
            continue;
        };
        if !r.ltp.is_finite() || r.ltp <= 0.0 || minute_of(bar.start) < minute_of(r.ts) {
            continue;
        }
        r.ltp = bar.close;
        // A 0 means "not reported", as in the views that read these.
        let reported = |p: &f64| *p > 0.0;
        r.session_high = r.session_high.filter(reported).map(|p| p.max(bar.close));
        r.session_low = r.session_low.filter(reported).map(|p| p.min(bar.close));
    }
}

/// Puts the official closing prices on `rows`, the day's last trades as read
/// for `at`. Before that day's close it does nothing and queries nothing.
pub(super) async fn apply(
    client: &reqwest::Client,
    base_url: &str,
    at: NaiveDateTime,
    rows: &mut [TickRow],
) {
    let muhurat = tickvault_common::market_hours::installed_muhurat_session_secs(at.date());
    if !is_after_close(at, muhurat) {
        return;
    }
    let Some(sql) = closing_sql(rows, at) else {
        return;
    };
    match query_rows(
        client,
        base_url,
        &sql,
        CLOSING_QUERY_TIMEOUT,
        rows.len(),
        MAX_SOURCE_BYTES,
        parse_last_bar,
    )
    .await
    {
        Ok(bars) => overlay(rows, &bars),
        Err(why) => {
            tracing::warn!(
                ?why,
                "Stocks page: closing prices not read, last trades shown"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fno_stocks::{
        FnoStocksInputs, FnoStocksResponse, FnoUnderlyings, compute_for_list,
        fno_underlying_artifact_path,
    };
    use super::super::stock_movers::{LiveClock, build_live_universe_in};
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tickvault_common::operator_movers_universe::UniversePrices;

    /// Traded last at 15:29:53 at 1,450.50; yesterday closed at 1,400.
    const TRADE: &str = r#"{"dataset":[[2885,"NSE_EQ",1450.5,1400.0,1200000,1430.25,"2026-12-24T15:29:53.000000Z",1410.0,1460.0,1405.0]]}"#;
    /// The same stock's last bar ends at the official 1,446.20.
    const BAR: &str = r#"{"dataset":[[2885,"NSE_EQ",1446.2,"2026-12-24T15:29:00.000000Z"]]}"#;
    const EVENING: &str = "2026-12-24 18:00:00";

    fn at(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").expect("valid time")
    }

    fn row(ltp: f64, ts: &str) -> TickRow {
        TickRow {
            security_id: 2885,
            segment_code: EXCHANGE_SEGMENT_NSE_EQ,
            ltp,
            close: Some(1_400.0),
            session_open: Some(1_410.0),
            session_high: Some(1_460.0),
            session_low: Some(1_405.0),
            volume: Some(1_200_000),
            avg_price: Some(1_430.25),
            ts: at(ts),
        }
    }

    fn bar(close: f64, start: &str) -> LastBar {
        LastBar {
            security_id: 2885,
            segment_code: EXCHANGE_SEGMENT_NSE_EQ,
            close,
            start: at(start),
        }
    }

    /// A database that answers `ticks` queries with [`TRADE`] and `candles_1m`
    /// queries with `candles`, and how many candle queries came.
    async fn database(candles: &'static str) -> (u16, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0_u8; 16_384];
                let read = stream.read(&mut buf).await.unwrap_or(0);
                let asks_candles = String::from_utf8_lossy(&buf[..read]).contains("candles_1m");
                let body = if asks_candles {
                    seen.fetch_add(1, Ordering::SeqCst);
                    candles
                } else {
                    TRADE
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (port, count)
    }

    async fn page(port: u16, open: bool, now: &str, chosen: Option<&str>) -> FnoStocksResponse {
        let list = FnoUnderlyings::from_names(HashMap::from([(
            (2885, EXCHANGE_SEGMENT_NSE_EQ),
            "RELIANCE".to_string(),
        )]));
        compute_for_list(
            FnoStocksInputs {
                client: &reqwest::Client::new(),
                base_url: &format!("http://127.0.0.1:{port}"),
                artifact_dir: std::path::Path::new("/nonexistent-tv-official-close"),
                market_open: open,
                now_ist: at(now),
                read_at_ist: chosen.map(at),
                timeout: Duration::from_secs(2),
            },
            Some(Arc::new(list)),
        )
        .await
    }

    /// Regression (night audit fault 109): in the evening the page showed the
    /// last trade while every chart ended at the official closing price.
    #[tokio::test]
    async fn test_regression_apply_shows_the_official_close_after_the_close() {
        let (port, _) = database(BAR).await;
        let r = page(port, false, EVENING, None).await;
        assert_eq!(r.status, "closed");
        let s = &r.stocks[0];
        assert_eq!(s.ltp, 1_446.2);
        assert_eq!(s.prev_close, Some(1_400.0));
        assert!((s.change.expect("change") - 46.2).abs() < 1e-9);
        assert!((s.change_pct.expect("percent") - 3.3).abs() < 1e-9);
        // Everything else is still the last trade's.
        assert_eq!(s.volume, Some(1_200_000));
        assert_eq!(s.last_trade_ist, "15:29:53");
        assert_eq!(r.as_of_ist.as_deref(), Some("15:29:53"));
    }

    /// The movers page and the copy published for the portal: one build.
    #[tokio::test]
    async fn test_regression_movers_universe_shows_the_official_close() {
        let (port, _) = database(BAR).await;
        let dir = std::env::temp_dir().join(format!("tv-official-close-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            fno_underlying_artifact_path(&dir, "2026-12-24"),
            r#"{"count":1,"mappings":[{"index_name":"FNO_UNDERLYING","symbol":"RELIANCE","security_id":2885,"exchange_segment":1}]}"#,
        )
        .expect("write");
        let now_ist = at(EVENING);
        let clock = LiveClock {
            market_open: false,
            now_ist,
            now_epoch: now_ist.and_utc().timestamp() - 19_800,
        };
        let state = super::super::fno_stocks::tests::mock_state(port);
        let universe = build_live_universe_in(&state, clock, &dir).await;
        std::fs::remove_dir_all(&dir).expect("clean");
        let UniversePrices::Rows { rows } = universe.prices else {
            panic!("no prices");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].ltp, 1_446.2);
        assert_eq!(rows[0].prev_close, Some(1_400.0));
        assert_eq!(
            rows[0].ts_ist_secs,
            at("2026-12-24 15:29:53").and_utc().timestamp()
        );
    }

    #[tokio::test]
    async fn test_apply_leaves_a_read_before_the_close_alone() {
        let (port, candle_reads) = database(BAR).await;
        // Live, and a minute chosen in the evening from before the close.
        let live = page(port, true, "2026-12-24 15:29:58", None).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.stocks[0].ltp, 1_450.5);
        let chosen = page(port, false, EVENING, Some("2026-12-24 15:44:00")).await;
        assert_eq!(chosen.stocks[0].ltp, 1_450.5);
        assert_eq!(candle_reads.load(Ordering::SeqCst), 0);
        // A chosen minute from after it is the closed day.
        let chosen = page(port, false, EVENING, Some("2026-12-24 15:45:00")).await;
        assert_eq!(chosen.stocks[0].ltp, 1_446.2);
        assert_eq!(candle_reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_apply_keeps_the_last_trades_when_the_candle_read_is_refused() {
        for answer in [r#"{"error":"table does not exist"}"#, r#"{"dataset":[]}"#] {
            let (port, candle_reads) = database(answer).await;
            let r = page(port, false, EVENING, None).await;
            assert_eq!(r.status, "closed");
            assert_eq!(r.stocks[0].ltp, 1_450.5, "{answer}");
            assert_eq!(candle_reads.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn test_is_after_close_follows_1545_or_the_muhurat_end() {
        let after =
            |time: &str, muhurat| is_after_close(at(&format!("2026-12-24 {time}")), muhurat);
        assert!(!after("15:44:59", None));
        assert!(after("15:45:00", None));
        let evening = Some((18 * 3_600, 19 * 3_600));
        assert!(after("17:00:00", evening), "the day session has ended");
        assert!(!after("18:00:00", evening));
        assert!(!after("18:59:59", evening));
        assert!(after("19:00:00", evening));
        let midday = Some((49_500, 53_100));
        assert!(!after("14:44:59", midday));
        assert!(after("14:45:00", midday));
    }

    #[test]
    fn test_closing_sql_is_bounded_keyed_and_constant() {
        assert_eq!(closing_sql(&[], at(EVENING)), None);
        let mut early = row(10.0, "2026-12-24 14:03:27");
        early.security_id = 1_594;
        let sql = closing_sql(&[row(1_450.5, "2026-12-24 15:29:53"), early], at(EVENING));
        assert_eq!(
            sql.as_deref(),
            Some(
                "SELECT security_id, segment, close, ts FROM candles_1m \
                 WHERE segment = 'NSE_EQ' AND feed = 'dhan' \
                 AND ts >= '2026-12-24T14:03:00.000000Z' AND ts <= '2026-12-24T18:00:00.000000Z' \
                 AND security_id IN (2885,1594) \
                 LATEST ON ts PARTITION BY security_id, segment LIMIT 3"
            )
        );
    }

    #[test]
    fn test_parse_last_bar_refuses_an_unusable_row() {
        let parse = |v: serde_json::Value| parse_last_bar(v.as_array().expect("array"));
        let ts = "2026-12-24T15:29:00.000000Z";
        assert_eq!(
            parse(serde_json::json!([2885, "NSE_EQ", 1_446.2, ts])),
            Some(bar(1_446.2, "2026-12-24 15:29:00"))
        );
        for bad in [
            serde_json::json!([2885, "NSE_EQ", null, ts]),
            serde_json::json!([2885, "NSE_EQ", 0.0, ts]),
            serde_json::json!([2885, "NSE_EQ", -1.0, ts]),
            serde_json::json!([2885, "NOPE", 1_446.2, ts]),
            serde_json::json!([2885, "NSE_EQ", 1_446.2]),
        ] {
            assert_eq!(parse(bad.clone()), None, "{bad}");
        }
    }

    #[test]
    fn test_overlay_takes_only_the_bar_that_ends_the_stocks_day() {
        let trade = row(1_450.5, "2026-12-24 15:29:53");
        let after = |trade: &TickRow, bar: LastBar| {
            let mut rows = [trade.clone()];
            overlay(&mut rows, &[bar]);
            let [out] = rows;
            out
        };
        // The bar of the last trade was not written: an older one is not the close.
        let older = after(&trade, bar(1_446.2, "2026-12-24 15:28:00"));
        assert_eq!(older, trade);
        // The same id on another segment is another instrument.
        let mut index = bar(1_446.2, "2026-12-24 15:29:00");
        index.segment_code = 0;
        assert_eq!(after(&trade, index), trade);
        // A row the page refuses stays refused.
        let broken = row(0.0, "2026-12-24 15:29:53");
        assert_eq!(after(&broken, bar(1_446.2, "2026-12-24 15:29:00")), broken);
        // Inside the day's range only the price moves.
        let inside = after(&trade, bar(1_446.2, "2026-12-24 15:29:00"));
        let mut expected = trade.clone();
        expected.ltp = 1_446.2;
        assert_eq!(inside, expected);
        // Outside it the range follows, or the opening-range view drops the stock.
        let above = after(&trade, bar(1_461.0, "2026-12-24 15:39:00"));
        assert_eq!((above.ltp, above.session_high), (1_461.0, Some(1_461.0)));
        let below = after(&trade, bar(1_404.0, "2026-12-24 15:29:00"));
        assert_eq!((below.ltp, below.session_low), (1_404.0, Some(1_404.0)));
        let mut unreported = trade.clone();
        (unreported.session_high, unreported.session_low) = (Some(0.0), None);
        let out = after(&unreported, bar(1_446.2, "2026-12-24 15:29:00"));
        assert_eq!((out.session_high, out.session_low), (None, None));
    }
}
