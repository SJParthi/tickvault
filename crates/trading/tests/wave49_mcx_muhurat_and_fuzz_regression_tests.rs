//! Wave 49 isolated integration tests (`tickvault-trading`):
//! - Isolated OS process for `tickvault_common::muhurat::init_muhurat_session(true)`
//!   so the process-wide `OnceLock` never pollutes other test binaries.
//! - Kills surviving mutant L2578 (`delete ! in effective_candle_session_open_secs_for_segment`):
//!   `tickvault_common::muhurat::current() && !trading_day` on `EXCHANGE_SEGMENT_MCX_COMM`
//!   with a real `TradingCalendar` that has NO `muhurat_trading_dates` installed:
//!   - Subcase A: regular trading weekday (`2026-06-15` Mon, `trading_day == true`) ->
//!     MCX stays continuous from `09:00` (`17:50` boot withholds partial opening bars;
//!     clean `08:55` boot opens 18:00 M1 at LTP, not `day_open`).
//!   - Subcase B: non-trading weekend (`2026-06-14` Sun, `trading_day == false`) ->
//!     MCX falls back to `18:00` Muhurat open (`17:50` boot withholds 0 bars and
//!     18:00 M1 adopts `day_open`).

use std::collections::BTreeMap;
use std::sync::{Arc, Once};

use tickvault_common::config::TradingConfig;
use tickvault_common::constants::EXCHANGE_SEGMENT_MCX_COMM;
use tickvault_common::feed::Feed;
use tickvault_common::market_hours::set_market_calendar_for_session;
use tickvault_common::tick_types::ParsedTick;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_trading::candles::aggregator_cell::{
    FeedStrategy, invalidate_candle_session_open_cache,
};
use tickvault_trading::candles::multi_tf_aggregator::{ConsumeStats, MultiTfAggregator};
use tickvault_trading::candles::{LiveCandleState, TfIndex};

const IST_OFFSET_SECS: i64 = 19_800;
const REGULAR_WEEKDAY: &str = "2026-06-15"; // Monday, trading_day == true
const NON_TRADING_WEEKEND: &str = "2026-06-14"; // Sunday, trading_day == false

static INIT_ISOLATED_MUHURAT_ENV: Once = Once::new();

fn install_muhurat_flag_without_calendar_dates() {
    INIT_ISOLATED_MUHURAT_ENV.call_once(|| {
        tickvault_common::muhurat::init_muhurat_session(true);
        let trading = TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        };
        let calendar =
            TradingCalendar::from_config(&trading).expect("valid empty-muhurat calendar");
        let _first = set_market_calendar_for_session(Arc::new(calendar));
        invalidate_candle_session_open_cache();
    });
    assert!(
        tickvault_common::muhurat::current(),
        "isolated binary must have muhurat_session == true"
    );
}

fn ist_secs(date: &str, h: u32, m: u32, s: u32) -> u32 {
    let ts = date
        .parse::<chrono::NaiveDate>()
        .ok()
        .and_then(|d| d.and_hms_opt(h, m, s))
        .map(|dt| dt.and_utc().timestamp())
        .expect("valid IST timestamp");
    u32::try_from(ts).expect("fits u32")
}

fn make_mcx_tick(
    security_id: u64,
    traded: u32,
    received: u32,
    ltp: f32,
    day_open: f32,
    day_close: f32,
    volume: u32,
) -> ParsedTick {
    ParsedTick {
        security_id,
        exchange_segment_code: EXCHANGE_SEGMENT_MCX_COMM,
        last_traded_price: ltp,
        exchange_timestamp: traded,
        received_at_nanos: (i64::from(received) - IST_OFFSET_SECS) * 1_000_000_000,
        volume,
        day_open,
        day_high: ltp.max(day_open),
        day_low: ltp.min(day_open),
        day_close,
        ..ParsedTick::default()
    }
}

type Bars = BTreeMap<(usize, u32), LiveCandleState>;

fn feed_tick(agg: &mut MultiTfAggregator, tick: &ParsedTick, bars: &mut Bars) -> ConsumeStats {
    agg.consume_tick(Feed::Dhan, tick, None, |_, _, _, tf, bar| {
        bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
    })
}

#[test]
fn test_wave49_mcx_muhurat_fallback_gates_on_not_trading_day_kills_l2578_mutant() {
    install_muhurat_flag_without_calendar_dates();

    // -------------------------------------------------------------------------
    // Subcase A: regular trading weekday (2026-06-15 Mon, `trading_day == true`)
    // With `muhurat::current() == true` and NO `muhurat_trading_dates`:
    //   `!trading_day == false` => MCX session open MUST remain 09:00 IST.
    // -------------------------------------------------------------------------
    // (A1) Evening boot at 17:50 IST is MID-SESSION relative to 09:00 open ->
    //      tick at 18:00:05 MUST withhold partial opening bars.
    let mut weekday_late = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut weekday_late_bars = Bars::new();
    weekday_late.set_live_capture_start(ist_secs(REGULAR_WEEKDAY, 17, 50, 0));
    let ts_mon_1800 = ist_secs(REGULAR_WEEKDAY, 18, 0, 5);
    let mon_eve_tick = make_mcx_tick(
        600_001,
        ts_mon_1800,
        ts_mon_1800 + 1,
        75_500.0,
        74_000.0,
        73_900.0,
        800,
    );
    assert!(feed_tick(&mut weekday_late, &mon_eve_tick, &mut weekday_late_bars).folded());
    weekday_late.catch_up_seal_all(ist_secs(REGULAR_WEEKDAY, 19, 25, 0), |_, _, _, tf, bar| {
        weekday_late_bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
    });
    assert!(
        weekday_late.withheld_bars_total() > 0,
        "regular trading weekday 17:50 boot must be mid-session for MCX (open_sod = 09:00, kills ! deletion)"
    );

    // (A2) Clean pre-open boot at 08:55 IST: 18:00 M1 bar MUST open at LTP (75_500.0),
    //      NOT adopt the 09:00 day_open (74_000.0).
    let mut weekday_clean = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut weekday_clean_bars = Bars::new();
    weekday_clean.set_live_capture_start(ist_secs(REGULAR_WEEKDAY, 8, 55, 0));
    let ts_mon_0900 = ist_secs(REGULAR_WEEKDAY, 9, 0, 5);
    let mon_morn_tick = make_mcx_tick(
        600_002,
        ts_mon_0900,
        ts_mon_0900 + 1,
        74_100.0,
        74_000.0,
        73_900.0,
        100,
    );
    assert!(feed_tick(&mut weekday_clean, &mon_morn_tick, &mut weekday_clean_bars).folded());
    let mon_eve_tick2 = make_mcx_tick(
        600_002,
        ts_mon_1800,
        ts_mon_1800 + 1,
        75_500.0,
        74_000.0,
        73_900.0,
        800,
    );
    assert!(feed_tick(&mut weekday_clean, &mon_eve_tick2, &mut weekday_clean_bars).folded());
    weekday_clean.force_seal_all(|_, _, _, tf, bar| {
        weekday_clean_bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
    });
    let mon_m1_1800 = weekday_clean_bars
        .get(&(
            TfIndex::M1.as_ordinal(),
            ist_secs(REGULAR_WEEKDAY, 18, 0, 0),
        ))
        .expect("18:00 MCX M1 bar on Monday must seal");
    assert!(
        (mon_m1_1800.open - 75_500.0).abs() < 1e-6,
        "Monday 18:00 MCX M1 bar must open at LTP 75500.0, not day_open 74000.0, got {}",
        mon_m1_1800.open
    );

    // -------------------------------------------------------------------------
    // Subcase B: non-trading weekend (2026-06-14 Sun, `trading_day == false`)
    // With `muhurat::current() == true` and NO `muhurat_trading_dates`:
    //   `!trading_day == true` => MCX session open falls back to 18:00 IST.
    //   17:50 boot is BEFORE 17:55 dial window -> withholds 0 bars and 18:00 M1
    //   adopts `day_open` (75_050.0).
    // -------------------------------------------------------------------------
    let mut weekend_agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut weekend_bars = Bars::new();
    weekend_agg.set_live_capture_start(ist_secs(NON_TRADING_WEEKEND, 17, 50, 0));
    let ts_sun_1800 = ist_secs(NON_TRADING_WEEKEND, 18, 0, 5);
    let sun_open_tick = make_mcx_tick(
        600_003,
        ts_sun_1800,
        ts_sun_1800 + 1,
        75_500.0,
        75_050.0,
        74_900.0,
        250,
    );
    assert!(feed_tick(&mut weekend_agg, &sun_open_tick, &mut weekend_bars).folded());
    let ts_sun_1801 = ist_secs(NON_TRADING_WEEKEND, 18, 1, 5);
    let sun_next_tick = make_mcx_tick(
        600_003,
        ts_sun_1801,
        ts_sun_1801 + 1,
        75_520.0,
        75_050.0,
        74_900.0,
        300,
    );
    assert!(feed_tick(&mut weekend_agg, &sun_next_tick, &mut weekend_bars).folded());
    weekend_agg.catch_up_seal_all(
        ist_secs(NON_TRADING_WEEKEND, 19, 25, 0),
        |_, _, _, tf, bar| {
            weekend_bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
        },
    );
    assert_eq!(
        weekend_agg.withheld_bars_total(),
        0,
        "non-trading Sunday 17:50 boot with muhurat_flag must withhold ZERO opening bars (open_sod = 18:00, kills ! deletion)"
    );
    let sun_m1_1800 = weekend_bars
        .get(&(
            TfIndex::M1.as_ordinal(),
            ist_secs(NON_TRADING_WEEKEND, 18, 0, 0),
        ))
        .expect("18:00 MCX M1 bar on non-trading Sunday must seal");
    assert!(
        (sun_m1_1800.open - 75_050.0).abs() < 1e-6,
        "Sunday 18:00 MCX M1 bar must adopt day_open 75050.0, got {}",
        sun_m1_1800.open
    );
    assert!(
        sun_m1_1800.volume >= 250,
        "Sunday 18:00 MCX M1 bar must preserve opening volume >= 250, got {}",
        sun_m1_1800.volume
    );
}
