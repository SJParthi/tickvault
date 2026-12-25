//! Candles on a special market day (owner, 2026-12-25, scope lock row 15):
//! "On short or special trading days, candles and practice trades follow that
//! day's own closing time".
//!
//! Its own process, because the trading calendar can be installed only once.
//! Every number is made up; the shape of the official-close packet (last price
//! and `close` field both the official price) is the one measured on 22 to 24
//! December 2026.

use std::collections::BTreeMap;
use std::sync::Arc;

use tickvault_common::config::{MuhuratTradingEntry, TradingConfig};
use tickvault_common::constants::EXCHANGE_SEGMENT_NSE_EQ;
use tickvault_common::feed::Feed;
use tickvault_common::market_hours::{own_session_on_ist_day, set_market_calendar_for_session};
use tickvault_common::tick_types::ParsedTick;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_trading::candles::aggregator_cell::{FeedStrategy, close_field_is_todays};
use tickvault_trading::candles::multi_tf_aggregator::{ConsumeStats, MultiTfAggregator};
use tickvault_trading::candles::{LiveCandleState, TF_COUNT, TfIndex};

const IST_OFFSET_SECS: i64 = 19_800;
const YESTERDAY: f32 = 100.0;
const OFFICIAL: f32 = 103.0;

/// A Saturday, 13:45 to 14:45.
const SHORT: &str = "2026-06-06";
/// A Sunday, 18:00 to 19:00.
const EVENING: &str = "2026-06-07";
/// A Saturday, 09:00 to 12:30.
const MORNING: &str = "2026-06-13";
/// A Sunday, 14:05 to 15:40: ends at the ordinary time, so nothing changes.
const LATE_AFTERNOON: &str = "2026-06-14";
/// A Wednesday with an evening session on top of its ordinary day.
const WEEKDAY_EVENING: &str = "2026-06-17";
const ORDINARY: &str = "2026-06-18";
/// A Friday the exchange shortened beforehand, 09:15 to 13:00.
const SHORT_WEEKDAY: &str = "2026-06-19";

fn install_calendar() {
    let session = |date: &str, start: &str, end: &str| MuhuratTradingEntry {
        date: date.to_owned(),
        name: "special".to_owned(),
        session_start_ist: start.to_owned(),
        session_end_ist: end.to_owned(),
    };
    let config = TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![
            session(SHORT, "13:45", "14:45"),
            session(EVENING, "18:00", "19:00"),
            session(MORNING, "09:00", "12:30"),
            session(LATE_AFTERNOON, "14:05", "15:40"),
            session(WEEKDAY_EVENING, "18:00", "19:00"),
            session(SHORT_WEEKDAY, "09:15", "13:00"),
        ],
        nse_mock_trading_dates: vec![],
    };
    let calendar = TradingCalendar::from_config(&config).expect("calendar");
    let _first = set_market_calendar_for_session(Arc::new(calendar));
}

/// IST epoch seconds of `date` at `h:m:s` IST.
fn at(date: &str, h: u32, m: u32, s: u32) -> u32 {
    let secs = date
        .parse::<chrono::NaiveDate>()
        .ok()
        .and_then(|d| d.and_hms_opt(h, m, s))
        .map(|t| t.and_utc().timestamp())
        .expect("a time");
    u32::try_from(secs).expect("fits")
}

fn packet(traded: u32, received: u32, price: f32, volume: u32, close: f32) -> ParsedTick {
    ParsedTick {
        security_id: 335,
        exchange_segment_code: EXCHANGE_SEGMENT_NSE_EQ,
        last_traded_price: price,
        exchange_timestamp: traded,
        received_at_nanos: (i64::from(received) - IST_OFFSET_SECS) * 1_000_000_000,
        volume,
        day_open: 101.0,
        day_close: close,
        day_high: 102.0,
        day_low: 101.0,
        ..ParsedTick::default()
    }
}

/// Timeframe ordinal and bucket start to the last copy of the bar written.
type Bars = BTreeMap<(usize, u32), LiveCandleState>;

fn feed(agg: &mut MultiTfAggregator, t: &ParsedTick, bars: &mut Bars) -> ConsumeStats {
    agg.consume_tick(Feed::Dhan, t, None, |_, _, _, tf, bar| {
        bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
    })
}

/// Whether a trade at `h:m:s` of `date`, received a second later, is folded.
fn folds(date: &str, (h, m, s): (u32, u32, u32)) -> bool {
    let secs = at(date, h, m, s);
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let t = packet(secs, secs + 1, 101.0, 10, YESTERDAY);
    let stats = feed(&mut agg, &t, &mut Bars::new());
    assert_ne!(stats.folded(), stats.out_of_session, "{date} {h}:{m}:{s}");
    stats.folded()
}

#[test]
fn test_regression_the_fold_takes_trades_only_inside_a_special_days_own_session() {
    install_calendar();
    for (date, time, want) in [
        (SHORT, (13, 44, 59), false),
        (SHORT, (13, 45, 0), true),
        (SHORT, (14, 44, 59), true),
        (SHORT, (14, 45, 0), false),
        (SHORT, (14, 58, 0), false),
        (SHORT, (18, 30, 0), false),
        (EVENING, (10, 0, 0), false),
        (EVENING, (18, 0, 0), true),
        (EVENING, (19, 0, 0), false),
        // The session starts at 09:00, candles still at 09:15.
        (MORNING, (9, 14, 59), false),
        (MORNING, (9, 15, 0), true),
        (MORNING, (12, 29, 59), true),
        (MORNING, (12, 30, 0), false),
        (SHORT_WEEKDAY, (12, 59, 59), true),
        (SHORT_WEEKDAY, (13, 0, 0), false),
        // Closed-day late-afternoon session (Sunday 14:05..15:40): owns its own window
        // (W42-1 C2: sessions on a non-trading day straddling 15:30 are not ordinary days).
        (LATE_AFTERNOON, (10, 0, 0), false),
        (LATE_AFTERNOON, (14, 5, 0), true),
        (LATE_AFTERNOON, (15, 39, 59), true),
        (LATE_AFTERNOON, (15, 40, 0), false),
        (LATE_AFTERNOON, (15, 44, 59), false),
        // Unchanged: the ordinary window, plus the evening where there is one.
        (WEEKDAY_EVENING, (10, 0, 0), true),
        (WEEKDAY_EVENING, (15, 44, 59), true),
        (WEEKDAY_EVENING, (18, 30, 0), true),
        (ORDINARY, (9, 14, 59), false),
        (ORDINARY, (14, 58, 0), true),
        (ORDINARY, (15, 44, 59), true),
        (ORDINARY, (18, 30, 0), false),
    ] {
        assert_eq!(folds(date, time), want, "{date} {time:?}");
    }
    let day = |date: &str| at(date, 0, 0, 0) / 86_400;
    assert_eq!(own_session_on_ist_day(day(SHORT)), Some((49_500, 53_100)));
    assert_eq!(
        own_session_on_ist_day(day(LATE_AFTERNOON)),
        Some((50_700, 56_400))
    );
    assert_eq!(own_session_on_ist_day(day(ORDINARY)), None);
    assert_eq!(own_session_on_ist_day(u32::MAX), None);
}

#[test]
fn test_regression_close_field_is_todays_starts_at_the_special_days_own_end() {
    install_calendar();
    let is_todays = |date: &str, h, m, close: f32| {
        let received = at(date, h, m, 0);
        close_field_is_todays(&packet(received, received, OFFICIAL, 10, close))
    };
    for (date, h, m, want) in [
        (SHORT, 14, 44, false),
        (SHORT, 14, 45, true),
        (SHORT, 14, 55, true),
        (EVENING, 18, 30, false),
        (EVENING, 19, 0, true),
        (MORNING, 12, 30, true),
        (SHORT_WEEKDAY, 13, 0, true),
        (LATE_AFTERNOON, 15, 39, false),
        (LATE_AFTERNOON, 15, 40, true),
        (WEEKDAY_EVENING, 14, 55, false),
        (WEEKDAY_EVENING, 15, 40, true),
        (ORDINARY, 14, 55, false),
        (ORDINARY, 15, 39, false),
        (ORDINARY, 15, 40, true),
    ] {
        assert_eq!(is_todays(date, h, m, OFFICIAL), want, "{date} {h}:{m}");
        assert!(!is_todays(date, h, m, YESTERDAY), "{date} {h}:{m}");
    }
    let mut unstamped = packet(at(SHORT, 14, 50, 0), 0, OFFICIAL, 10, OFFICIAL);
    unstamped.received_at_nanos = 0;
    assert!(!close_field_is_todays(&unstamped));
}

/// The whole evening of the short day: the last candle of every size holds no
/// trade after 14:45, ends at the official close that came at 14:55, and is
/// measured against yesterday's close, not against itself (0%).
#[test]
fn test_regression_the_last_candles_of_a_short_day_end_at_its_own_close() {
    install_calendar();
    for post_close in [false, true] {
        let mut bars = Bars::new();
        let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
        for (m, s, price, volume) in [(43, 10, 101.0, 100), (44, 50, 102.0, 200)] {
            let secs = at(SHORT, 14, m, s);
            let t = packet(secs, secs + 1, price, volume, YESTERDAY);
            assert!(feed(&mut agg, &t, &mut bars).folded());
        }
        let received = at(SHORT, 14, 55, 0);
        let official = if post_close {
            packet(received - 1, received, OFFICIAL, 900, OFFICIAL)
        } else {
            packet(at(SHORT, 14, 44, 50), received, OFFICIAL, 200, OFFICIAL)
        };
        feed(&mut agg, &official, &mut bars);
        // The close seal's cutoff: an hour past the end.
        agg.catch_up_seal_all(at(SHORT, 15, 45, 0), |_, _, _, tf, bar| {
            bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
        });
        for tf in TfIndex::ALL {
            let ord = tf.as_ordinal();
            let (&(_, start), last) = bars
                .range((ord, 0)..=(ord, u32::MAX))
                .next_back()
                .expect("a bar");
            let case = format!("{tf:?} post_close={post_close}");
            assert!(start < at(SHORT, 14, 45, 0), "{case}: opened after the end");
            assert_eq!(last.close, 103.0, "{case}");
            assert_eq!(last.close_pct_from_prev_day, 3.0, "{case}");
        }
        let sizes: std::collections::BTreeSet<usize> = bars.keys().map(|k| k.0).collect();
        assert_eq!(sizes.len(), TF_COUNT);
    }
}
