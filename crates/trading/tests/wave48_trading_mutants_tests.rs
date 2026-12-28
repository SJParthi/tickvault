//! Wave 48 Lane C (`tickvault-trading`) integration tests:
//! - Audit C1 end-to-end with a real installed `TradingCalendar`:
//!   (a) MCX Muhurat evening boot (`17:45` for `18:15-19:15`) does NOT mark
//!   capture mid-session and preserves opening bars across all timeframes;
//!   (b) MCX special-day 2-part drill break (`09:15-12:30`, break `10:00-11:30`)
//!   rejects break/pre-open/post-close ticks while folding Part 1 and Part 2;
//!   (c) Special morning `09:00-12:30` enforces `09:00` floor for MCX vs `09:15`
//!   floor for NSE;
//!   (d) Regular weekday MCX `[09:00, 23:30)` summer and `[09:00, 23:55)` winter
//!   stay completely intact.
//! - Surviving mutant kills from Wave 45 + Wave 47:
//!   - `aggregator_cell.rs` (`days_first_session_bucket_start*` `% -> /` near midnight)
//!   - `oms/engine.rs` (`validate_order_fields` L4334 `> -> >=`, `validate_modify_fields`
//!     L4370 `> -> >=` and `> -> ==`)
//!   - `oms/exit_rules.rs` (`validate_super_order_request` L170 `> -> >=`,
//!     `validate_forever_oco` L375 `> -> >=`)

use std::collections::BTreeMap;
use std::sync::{Arc, Once};

use secrecy::SecretString;
use tickvault_common::config::{MuhuratTradingEntry, TradingConfig};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_EQ, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
    MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
};
use tickvault_common::feed::Feed;
use tickvault_common::market_hours::{
    own_session_break_on_ist_day, own_session_on_ist_day, set_market_calendar_for_session,
};
use tickvault_common::order_types::{OrderType, OrderValidity, ProductType, TransactionType};
use tickvault_common::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};
use tickvault_common::tick_types::ParsedTick;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::candles::aggregator_cell::{
    FeedStrategy, close_field_is_todays, invalidate_candle_session_open_cache,
};
use tickvault_trading::candles::multi_tf_aggregator::{ConsumeStats, MultiTfAggregator};
use tickvault_trading::candles::{LiveCandleState, TfIndex};
use tickvault_trading::oms::api_client::OrderApiClient;
use tickvault_trading::oms::engine::{OrderManagementSystem, TokenProvider};
use tickvault_trading::oms::exit_rules::{validate_forever_oco, validate_super_order_request};
use tickvault_trading::oms::rate_limiter::OrderRateLimiter;
use tickvault_trading::oms::types::{
    ModifyOrderRequest, OcoSecondLeg, OmsError, PlaceForeverOcoRequest, PlaceOrderRequest,
    PlaceSuperOrderRequest,
};
use tickvault_trading::risk::RiskEngine;

const IST_OFFSET_SECS: i64 = 19_800;
const MCX_MUHURAT: &str = "2026-10-18"; // Sunday 18:15..19:15
const MCX_DRILL_2PART: &str = "2026-10-24"; // Saturday 09:15..12:30, break 10:00..11:30
const MCX_MORNING: &str = "2026-10-25"; // Sunday 09:00..12:30
const DUAL_WEEKDAY_MUHURAT: &str = "2026-10-21"; // Wednesday regular + 18:15..19:15 Muhurat
const LATE_NIGHT_SPECIAL: &str = "2026-11-01"; // Sunday 23:15..23:55 (next day ordinary Mon)
const SUMMER_WEEKDAY: &str = "2026-06-15"; // Monday summer regular (23:30 MCX close)
const WINTER_WEEKDAY: &str = "2026-12-15"; // Tuesday winter regular (23:55 MCX close)

static INSTALL_CAL: Once = Once::new();

fn install_wave48_calendar() {
    INSTALL_CAL.call_once(|| {
        let entry = |date: &str, start: &str, end: &str| MuhuratTradingEntry {
            date: date.to_owned(),
            name: "wave48-session".to_owned(),
            session_start_ist: start.to_owned(),
            session_end_ist: end.to_owned(),
        };
        let trading = TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![
                entry(MCX_MUHURAT, "18:15", "19:15"),
                entry(MCX_DRILL_2PART, "09:15", "12:30"),
                entry(MCX_MORNING, "09:00", "12:30"),
                entry(DUAL_WEEKDAY_MUHURAT, "18:15", "19:15"),
                entry(LATE_NIGHT_SPECIAL, "23:15", "23:55"),
            ],
            nse_mock_trading_dates: vec![],
        };
        let special = SpecialSessionsConfig {
            days: vec![SpecialDayEntry {
                date: MCX_DRILL_2PART.to_owned(),
                kind: SpecialDayKind::Drill,
                circular: "MCX/WAVE48/2026".to_owned(),
                break_start_ist: "10:00".to_owned(),
                break_end_ist: "11:30".to_owned(),
            }],
            ..SpecialSessionsConfig::default()
        };
        let calendar = TradingCalendar::from_config(&trading)
            .and_then(|c| c.with_special_days(&special))
            .expect("wave48 calendar");
        let _first = set_market_calendar_for_session(Arc::new(calendar));
        invalidate_candle_session_open_cache();
    });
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

fn make_tick(
    security_id: u64,
    segment_code: u8,
    traded: u32,
    received: u32,
    ltp: f32,
    day_open: f32,
    day_close: f32,
    volume: u32,
) -> ParsedTick {
    ParsedTick {
        security_id,
        exchange_segment_code: segment_code,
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

struct DummyTokenProvider;

impl TokenProvider for DummyTokenProvider {
    fn get_access_token(&self) -> Result<SecretString, OmsError> {
        Ok(SecretString::from("wave48-dummy-token".to_owned()))
    }
}

fn make_dry_oms() -> OrderManagementSystem {
    let http = reqwest::Client::new();
    let api_client = OrderApiClient::new(http, "http://127.0.0.1:9".to_owned(), "100".to_owned());
    OrderManagementSystem::new(
        api_client,
        OrderRateLimiter::new(100),
        Box::new(DummyTokenProvider),
        "100".to_owned(),
    )
}

#[test]
fn test_wave48_mcx_muhurat_evening_boot_drill_break_and_regular_weekday_e2e() {
    install_wave48_calendar();

    let day_num = |date: &str| ist_secs(date, 0, 0, 0) / 86_400;
    assert_eq!(
        own_session_on_ist_day(day_num(MCX_MUHURAT)),
        Some((18 * 3_600 + 15 * 60, 19 * 3_600 + 15 * 60))
    );
    assert_eq!(
        own_session_on_ist_day(day_num(MCX_DRILL_2PART)),
        Some((9 * 3_600 + 15 * 60, 12 * 3_600 + 30 * 60))
    );
    assert_eq!(
        own_session_break_on_ist_day(day_num(MCX_DRILL_2PART)),
        Some((10 * 3_600, 11 * 3_600 + 30 * 60))
    );

    // (a) MCX Muhurat evening boot (17:45 IST for 18:15-19:15 IST):
    // must NOT mark capture mid-session and MUST preserve every opening bar (M1..M60, S1).
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut bars = Bars::new();
    agg.set_live_capture_start(ist_secs(MCX_MUHURAT, 17, 45, 0));

    // Pre-open MCX ticks (10:00 and 18:14:59) MUST be refused as out_of_session on Muhurat day.
    for (h, m, s) in [(10, 0, 0), (18, 14, 59)] {
        let ts = ist_secs(MCX_MUHURAT, h, m, s);
        let pre = make_tick(
            500_001,
            EXCHANGE_SEGMENT_MCX_COMM,
            ts,
            ts + 1,
            75_000.0,
            75_000.0,
            74_900.0,
            10,
        );
        assert!(
            feed_tick(&mut agg, &pre, &mut bars).out_of_session,
            "MCX Muhurat pre-open {h}:{m}:{s} must be refused"
        );
    }

    // First MCX Muhurat print at 18:15:00 with day_open = 75_050.0, ltp = 75_100.0, vol = 250.
    let open_ts = ist_secs(MCX_MUHURAT, 18, 15, 0);
    let open_tick = make_tick(
        500_001,
        EXCHANGE_SEGMENT_MCX_COMM,
        open_ts,
        open_ts + 1,
        75_100.0,
        75_050.0,
        74_900.0,
        250,
    );
    let open_stats = feed_tick(&mut agg, &open_tick, &mut bars);
    assert!(open_stats.folded() && !open_stats.out_of_session);
    assert_eq!(open_stats.replay_partial_suppressed, 0);

    // Second tick at 18:16:05 seals opening S1/M1; catch-up after 19:15 seals all remaining TFs.
    let next_ts = ist_secs(MCX_MUHURAT, 18, 16, 5);
    let next_tick = make_tick(
        500_001,
        EXCHANGE_SEGMENT_MCX_COMM,
        next_ts,
        next_ts + 1,
        75_120.0,
        75_050.0,
        74_900.0,
        300,
    );
    assert!(feed_tick(&mut agg, &next_tick, &mut bars).folded());

    // Post-close MCX Muhurat ticks (19:15:00 and 22:00:00) MUST be refused as out_of_session.
    for (h, m, s) in [(19, 15, 0), (22, 0, 0)] {
        let ts = ist_secs(MCX_MUHURAT, h, m, s);
        let post = make_tick(
            500_001,
            EXCHANGE_SEGMENT_MCX_COMM,
            ts,
            ts + 1,
            75_130.0,
            75_050.0,
            74_900.0,
            310,
        );
        assert!(
            feed_tick(&mut agg, &post, &mut bars).out_of_session,
            "MCX Muhurat post-close {h}:{m}:{s} must be refused"
        );
    }

    agg.catch_up_seal_all(ist_secs(MCX_MUHURAT, 19, 25, 0), |_, _, _, tf, bar| {
        bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
    });
    assert_eq!(
        agg.withheld_bars_total(),
        0,
        "17:45 IST boot for 18:15-19:15 MCX Muhurat must withhold ZERO opening bars"
    );
    for tf in TfIndex::ALL {
        let ord = tf.as_ordinal();
        let first_bar = bars
            .range((ord, 0)..=(ord, u32::MAX))
            .next()
            .map(|(_, b)| b)
            .expect("every timeframe must emit its opening MCX Muhurat bar");
        assert!(
            (first_bar.open - 75_050.0).abs() < 1e-6,
            "{tf:?} opening MCX Muhurat bar must adopt day_open 75050.0, got {}",
            first_bar.open
        );
        assert!(
            first_bar.volume >= 250,
            "{tf:?} opening MCX Muhurat bar must preserve full 250 opening volume, got {}",
            first_bar.volume
        );
    }

    // Negative control: genuine LATE boot at 18:20 on MCX Muhurat IS marked mid-session
    // and suppresses its partial opening bar.
    let mut late_agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut late_bars = Bars::new();
    late_agg.set_live_capture_start(ist_secs(MCX_MUHURAT, 18, 20, 0));
    let t_1820 = ist_secs(MCX_MUHURAT, 18, 20, 5);
    let late_tick = make_tick(
        500_002,
        EXCHANGE_SEGMENT_MCX_COMM,
        t_1820,
        t_1820 + 1,
        75_150.0,
        75_050.0,
        74_900.0,
        500,
    );
    assert!(feed_tick(&mut late_agg, &late_tick, &mut late_bars).folded());
    late_agg.catch_up_seal_all(ist_secs(MCX_MUHURAT, 19, 25, 0), |_, _, _, tf, bar| {
        late_bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
    });
    assert!(
        late_agg.withheld_bars_total() > 0,
        "late 18:20 boot during 18:15-19:15 MCX Muhurat must suppress partial opening bars"
    );

    // (b) MCX 2-part drill break (09:15-12:30, break 10:00-11:30) and special morning (09:00-12:30).
    let folds = |date: &str, seg: u8, (h, m, s): (u32, u32, u32)| -> bool {
        let ts = ist_secs(date, h, m, s);
        let mut a = MultiTfAggregator::new(FeedStrategy::DEFAULT);
        let t = make_tick(500_010, seg, ts, ts + 1, 75_000.0, 75_000.0, 74_900.0, 50);
        let st = feed_tick(&mut a, &t, &mut Bars::new());
        assert_ne!(
            st.folded(),
            st.out_of_session,
            "{date} seg={seg} {h}:{m}:{s}"
        );
        st.folded()
    };
    for (date, seg, time, want) in [
        // 2-part drill on MCX
        (
            MCX_DRILL_2PART,
            EXCHANGE_SEGMENT_MCX_COMM,
            (9, 14, 59),
            false,
        ),
        (MCX_DRILL_2PART, EXCHANGE_SEGMENT_MCX_COMM, (9, 15, 0), true),
        (
            MCX_DRILL_2PART,
            EXCHANGE_SEGMENT_MCX_COMM,
            (9, 59, 59),
            true,
        ),
        (
            MCX_DRILL_2PART,
            EXCHANGE_SEGMENT_MCX_COMM,
            (10, 0, 0),
            false,
        ),
        (
            MCX_DRILL_2PART,
            EXCHANGE_SEGMENT_MCX_COMM,
            (10, 45, 0),
            false,
        ),
        (
            MCX_DRILL_2PART,
            EXCHANGE_SEGMENT_MCX_COMM,
            (11, 29, 59),
            false,
        ),
        (
            MCX_DRILL_2PART,
            EXCHANGE_SEGMENT_MCX_COMM,
            (11, 30, 0),
            true,
        ),
        (
            MCX_DRILL_2PART,
            EXCHANGE_SEGMENT_MCX_COMM,
            (12, 29, 59),
            true,
        ),
        (
            MCX_DRILL_2PART,
            EXCHANGE_SEGMENT_MCX_COMM,
            (12, 30, 0),
            false,
        ),
        // Special morning 09:00-12:30: MCX admits 09:00 floor, NSE stays 09:15 floor.
        (MCX_MORNING, EXCHANGE_SEGMENT_MCX_COMM, (8, 59, 59), false),
        (MCX_MORNING, EXCHANGE_SEGMENT_MCX_COMM, (9, 0, 0), true),
        (MCX_MORNING, EXCHANGE_SEGMENT_MCX_COMM, (12, 29, 59), true),
        (MCX_MORNING, EXCHANGE_SEGMENT_MCX_COMM, (12, 30, 0), false),
        (MCX_MORNING, EXCHANGE_SEGMENT_NSE_EQ, (9, 14, 59), false),
        (MCX_MORNING, EXCHANGE_SEGMENT_NSE_EQ, (9, 15, 0), true),
        // Regular summer weekday MCX [09:00, 23:30) intact.
        (
            SUMMER_WEEKDAY,
            EXCHANGE_SEGMENT_MCX_COMM,
            (8, 59, 59),
            false,
        ),
        (SUMMER_WEEKDAY, EXCHANGE_SEGMENT_MCX_COMM, (9, 0, 0), true),
        (SUMMER_WEEKDAY, EXCHANGE_SEGMENT_MCX_COMM, (16, 0, 0), true),
        (
            SUMMER_WEEKDAY,
            EXCHANGE_SEGMENT_MCX_COMM,
            (23, 29, 59),
            true,
        ),
        (
            SUMMER_WEEKDAY,
            EXCHANGE_SEGMENT_MCX_COMM,
            (23, 30, 0),
            false,
        ),
        // Regular winter weekday MCX [09:00, 23:55) intact.
        (
            WINTER_WEEKDAY,
            EXCHANGE_SEGMENT_MCX_COMM,
            (8, 59, 59),
            false,
        ),
        (WINTER_WEEKDAY, EXCHANGE_SEGMENT_MCX_COMM, (9, 0, 0), true),
        (WINTER_WEEKDAY, EXCHANGE_SEGMENT_MCX_COMM, (23, 30, 0), true),
        (
            WINTER_WEEKDAY,
            EXCHANGE_SEGMENT_MCX_COMM,
            (23, 54, 59),
            true,
        ),
        (
            WINTER_WEEKDAY,
            EXCHANGE_SEGMENT_MCX_COMM,
            (23, 55, 0),
            false,
        ),
        // Dual-session weekday keeps full MCX hours intact.
        (
            DUAL_WEEKDAY_MUHURAT,
            EXCHANGE_SEGMENT_MCX_COMM,
            (9, 0, 0),
            true,
        ),
        (
            DUAL_WEEKDAY_MUHURAT,
            EXCHANGE_SEGMENT_MCX_COMM,
            (18, 15, 0),
            true,
        ),
        (
            DUAL_WEEKDAY_MUHURAT,
            EXCHANGE_SEGMENT_MCX_COMM,
            (23, 29, 59),
            true,
        ),
    ] {
        assert_eq!(folds(date, seg, time), want, "{date} seg={seg} {time:?}");
    }
    assert_eq!(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, 23 * 3_600 + 30 * 60);
    assert_eq!(MCX_CLOSE_WINTER_SECS_OF_DAY_IST, 23 * 3_600 + 55 * 60);
}

#[test]
fn test_wave48_days_first_session_bucket_midnight_clamp_kills_mod_div_mutant() {
    install_wave48_calendar();

    // Sunday 2026-11-01 has special session 23:15..23:55; Monday 2026-11-02 is ordinary (09:15).
    // M60 bucket starting at 23:15 has bucket_start + 3599 = 00:14:59 on Monday (crosses midnight!).
    // With correct `day_start = bucket_start - (bucket_start % 86_400)`, probe clamps to Sunday
    // 23:59:59, resolving open_sod = 23:15 so M60 adopts day_open (150.0).
    // Under `% -> /` mutation, probe spills into Monday 00:14:59 (open_sod = 09:15) and M60
    // wrongly opens at LTP (155.0).
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut bars = Bars::new();
    let ts = ist_secs(LATE_NIGHT_SPECIAL, 23, 15, 5);
    let tick = make_tick(
        500_099,
        EXCHANGE_SEGMENT_NSE_EQ,
        ts,
        ts + 1,
        155.0,
        150.0,
        149.0,
        40,
    );
    assert!(feed_tick(&mut agg, &tick, &mut bars).folded());
    agg.force_seal_all(|_, _, _, tf, bar| {
        bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
    });
    let m60_start = ist_secs(LATE_NIGHT_SPECIAL, 23, 15, 0);
    let m60_bar = bars
        .get(&(TfIndex::M60.as_ordinal(), m60_start))
        .expect("23:15 M60 bar must seal");
    assert!(
        (m60_bar.open - 150.0).abs() < 1e-6,
        "23:15 M60 first-session bar must clamp probe to same IST day and adopt day_open=150.0, got {}",
        m60_bar.open
    );
}

#[tokio::test]
async fn test_wave48_oms_engine_and_exit_rules_mutant_kills() {
    let mut oms = make_dry_oms();
    let max_price = RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;

    // 1. Kill oms/engine.rs:4334 (> -> >= in validate_order_fields)
    // Exact trigger_price == MAX_PLAUSIBLE_MARK_PRICE on LIMIT order MUST succeed;
    // trigger_price == MAX_PLAUSIBLE_MARK_PRICE + 1.0 MUST be rejected.
    let base_req = PlaceOrderRequest {
        security_id: 49_081,
        exchange_segment: ExchangeSegment::NseFno,
        transaction_type: TransactionType::Buy,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        validity: OrderValidity::Day,
        quantity: 50,
        price: 120.0,
        trigger_price: max_price,
        lot_size: 25,
        expiry_date: None,
    };
    let placed_id = oms
        .place_order(base_req.clone())
        .await
        .expect("place_order with trigger_price == MAX_PLAUSIBLE_MARK_PRICE must succeed");

    let mut over_trig = base_req;
    over_trig.trigger_price = max_price + 1.0;
    assert!(
        matches!(
            oms.place_order(over_trig).await,
            Err(OmsError::RiskRejected { .. })
        ),
        "place_order with trigger_price > MAX_PLAUSIBLE_MARK_PRICE must be rejected"
    );

    // 2. Kill oms/engine.rs:4370 (> -> >= and > -> == in validate_modify_fields)
    // On a LIMIT modify, validate_priced_order does not check trigger_price, so L4370 alone
    // enforces <= MAX_PLAUSIBLE_MARK_PRICE.
    oms.modify_order(
        &placed_id,
        ModifyOrderRequest {
            order_type: OrderType::Limit,
            quantity: 50,
            price: 120.0,
            trigger_price: max_price,
            disclosed_quantity: 0,
            validity: OrderValidity::Day,
        },
    )
    .await
    .expect("modify_order with trigger_price == MAX_PLAUSIBLE_MARK_PRICE must succeed");

    assert!(
        matches!(
            oms.modify_order(
                &placed_id,
                ModifyOrderRequest {
                    order_type: OrderType::Limit,
                    quantity: 50,
                    price: 120.0,
                    trigger_price: max_price + 1.0,
                    disclosed_quantity: 0,
                    validity: OrderValidity::Day,
                },
            )
            .await,
            Err(OmsError::RiskRejected { .. })
        ),
        "modify_order with LIMIT trigger_price > MAX_PLAUSIBLE_MARK_PRICE must be rejected (kills > -> ==)"
    );

    // 3. Kill oms/exit_rules.rs:170 (> -> >= in validate_super_order_request)
    let exact_super = PlaceSuperOrderRequest {
        security_id: 49_081,
        transaction_type: TransactionType::Buy,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        quantity: 75,
        price: max_price,
        target_price: max_price,
        stop_loss_price: max_price,
        trailing_jump: 0.0,
        lot_size: 75,
        expiry_date: None,
    };
    assert!(
        validate_super_order_request(&exact_super).is_ok(),
        "validate_super_order_request at exact MAX_PLAUSIBLE_MARK_PRICE must succeed"
    );
    let mut over_super = exact_super;
    over_super.target_price = max_price + 1.0;
    assert!(matches!(
        validate_super_order_request(&over_super),
        Err(OmsError::RiskRejected { .. })
    ));

    // 4. Kill oms/exit_rules.rs:375 (> -> >= on leg.trigger_price > 0.0 in validate_forever_oco)
    let mut forever_req = PlaceForeverOcoRequest {
        security_id: 1_333,
        transaction_type: TransactionType::Sell,
        product_type: ProductType::Cnc,
        order_type: OrderType::Limit,
        validity: OrderValidity::Day,
        quantity: 5,
        price: max_price,
        trigger_price: max_price,
        oco_leg: Some(OcoSecondLeg {
            price: max_price,
            trigger_price: max_price,
            quantity: 5,
        }),
        expiry_date: None,
    };
    assert!(
        validate_forever_oco(&forever_req).is_ok(),
        "validate_forever_oco at exact MAX_PLAUSIBLE_MARK_PRICE must succeed"
    );
    forever_req.oco_leg = Some(OcoSecondLeg {
        price: 100.0,
        trigger_price: 0.0,
        quantity: 5,
    });
    assert!(
        matches!(
            validate_forever_oco(&forever_req),
            Err(OmsError::RiskRejected { .. })
        ),
        "validate_forever_oco must reject OCO second leg trigger_price == 0.0 (kills > -> >=)"
    );
}

#[test]
fn test_wave48_mcx_dual_weekday_muhurat_stays_continuous_and_own_session_close_field() {
    install_wave48_calendar();

    // 1. RT1 #5 / RT2 #8: On a regular trading weekday that ALSO hosts an evening
    // Muhurat (DUAL_WEEKDAY_MUHURAT = 2026-10-21 Wed, 18:15..19:15), MCX runs
    // continuously from 09:00 IST — it MUST NOT reset its session open to 18:15.
    // (a) An 18:00 IST boot is MID-SESSION for MCX (withholds partial opening bars).
    let mut mcx_late = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut mcx_late_bars = Bars::new();
    mcx_late.set_live_capture_start(ist_secs(DUAL_WEEKDAY_MUHURAT, 18, 0, 0));
    let ts_1815 = ist_secs(DUAL_WEEKDAY_MUHURAT, 18, 15, 5);
    let mcx_eve_tick = make_tick(
        500_201,
        EXCHANGE_SEGMENT_MCX_COMM,
        ts_1815,
        ts_1815 + 1,
        75_500.0,
        74_000.0,
        73_900.0,
        800,
    );
    assert!(feed_tick(&mut mcx_late, &mcx_eve_tick, &mut mcx_late_bars).folded());
    mcx_late.catch_up_seal_all(
        ist_secs(DUAL_WEEKDAY_MUHURAT, 19, 25, 0),
        |_, _, _, tf, bar| {
            mcx_late_bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
        },
    );
    assert!(
        mcx_late.withheld_bars_total() > 0,
        "18:00 boot on dual-session regular weekday must still be mid-session for MCX"
    );

    // (b) Under a clean 08:55 boot, the 18:15 MCX M1 bar MUST open at LTP (75_500.0),
    // NOT overwrite its open with the 09:00 day_open (74_000.0).
    let mut mcx_clean = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut mcx_clean_bars = Bars::new();
    mcx_clean.set_live_capture_start(ist_secs(DUAL_WEEKDAY_MUHURAT, 8, 55, 0));
    let ts_0900 = ist_secs(DUAL_WEEKDAY_MUHURAT, 9, 0, 5);
    let mcx_morn_tick = make_tick(
        500_202,
        EXCHANGE_SEGMENT_MCX_COMM,
        ts_0900,
        ts_0900 + 1,
        74_100.0,
        74_000.0,
        73_900.0,
        100,
    );
    assert!(feed_tick(&mut mcx_clean, &mcx_morn_tick, &mut mcx_clean_bars).folded());
    let mcx_eve_tick2 = make_tick(
        500_202,
        EXCHANGE_SEGMENT_MCX_COMM,
        ts_1815,
        ts_1815 + 1,
        75_500.0,
        74_000.0,
        73_900.0,
        800,
    );
    assert!(feed_tick(&mut mcx_clean, &mcx_eve_tick2, &mut mcx_clean_bars).folded());
    mcx_clean.force_seal_all(|_, _, _, tf, bar| {
        mcx_clean_bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
    });
    let m1_1815 = mcx_clean_bars
        .get(&(
            TfIndex::M1.as_ordinal(),
            ist_secs(DUAL_WEEKDAY_MUHURAT, 18, 15, 0),
        ))
        .expect("18:15 MCX M1 bar must seal");
    assert!(
        (m1_1815.open - 75_500.0).abs() < 1e-6,
        "MCX 18:15 M1 bar on dual-session weekday must open at LTP 75500.0, not 09:00 day_open 74000.0, got {}",
        m1_1815.open
    );

    // (c) Contrast: NSE on DUAL_WEEKDAY_MUHURAT DOES start a separate 18:15 evening session,
    // so an 18:00 boot withholds 0 bars and the 18:15 M1 bar adopts day_open (24_500.0).
    let mut nse_eve = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut nse_eve_bars = Bars::new();
    nse_eve.set_live_capture_start(ist_secs(DUAL_WEEKDAY_MUHURAT, 18, 0, 0));
    let nse_eve_tick = make_tick(
        500_203,
        EXCHANGE_SEGMENT_NSE_EQ,
        ts_1815,
        ts_1815 + 1,
        24_600.0,
        24_500.0,
        24_400.0,
        50,
    );
    assert!(feed_tick(&mut nse_eve, &nse_eve_tick, &mut nse_eve_bars).folded());
    nse_eve.catch_up_seal_all(
        ist_secs(DUAL_WEEKDAY_MUHURAT, 19, 25, 0),
        |_, _, _, tf, bar| {
            nse_eve_bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
        },
    );
    assert_eq!(nse_eve.withheld_bars_total(), 0);
    let nse_m1_1815 = nse_eve_bars
        .get(&(
            TfIndex::M1.as_ordinal(),
            ist_secs(DUAL_WEEKDAY_MUHURAT, 18, 15, 0),
        ))
        .expect("18:15 NSE M1 bar must seal");
    assert!(
        (nse_m1_1815.open - 24_500.0).abs() < 1e-6,
        "NSE 18:15 Muhurat bar must adopt day_open 24500.0, got {}",
        nse_m1_1815.open
    );

    // 2. RT1 #5 / RT2 #8: `close_field_is_todays` for MCX MUST check `own_session_on_ist_day`
    // first so official-close packets arriving at/after a special/Muhurat/drill close return true
    // instead of overwriting prev_day_close.
    let mcx_close_pkt = |date: &str, h: u32, m: u32, s: u32| {
        let ts = ist_secs(date, h, m, s);
        make_tick(
            500_210,
            EXCHANGE_SEGMENT_MCX_COMM,
            ts,
            ts,
            75_250.0,
            75_000.0,
            75_250.0,
            900,
        )
    };
    // MCX Muhurat (2026-10-18, 18:15..19:15):
    assert!(!close_field_is_todays(&mcx_close_pkt(
        MCX_MUHURAT,
        19,
        14,
        59
    )));
    assert!(close_field_is_todays(&mcx_close_pkt(
        MCX_MUHURAT,
        19,
        15,
        0
    )));
    assert!(close_field_is_todays(&mcx_close_pkt(
        MCX_MUHURAT,
        19,
        20,
        0
    )));
    // MCX 2-part drill (2026-10-24, 09:15..12:30):
    assert!(!close_field_is_todays(&mcx_close_pkt(
        MCX_DRILL_2PART,
        12,
        29,
        59
    )));
    assert!(close_field_is_todays(&mcx_close_pkt(
        MCX_DRILL_2PART,
        12,
        30,
        0
    )));
    // Dual-session regular summer weekday (2026-10-21): stays false at 19:15, flips true at 23:30.
    assert!(!close_field_is_todays(&mcx_close_pkt(
        DUAL_WEEKDAY_MUHURAT,
        19,
        15,
        0
    )));
    assert!(!close_field_is_todays(&mcx_close_pkt(
        DUAL_WEEKDAY_MUHURAT,
        23,
        29,
        59
    )));
    assert!(close_field_is_todays(&mcx_close_pkt(
        DUAL_WEEKDAY_MUHURAT,
        23,
        30,
        0
    )));
    // Regular summer & winter weekdays remain unchanged.
    assert!(!close_field_is_todays(&mcx_close_pkt(
        SUMMER_WEEKDAY,
        23,
        29,
        59
    )));
    assert!(close_field_is_todays(&mcx_close_pkt(
        SUMMER_WEEKDAY,
        23,
        30,
        0
    )));
    assert!(!close_field_is_todays(&mcx_close_pkt(
        WINTER_WEEKDAY,
        23,
        54,
        59
    )));
    assert!(close_field_is_todays(&mcx_close_pkt(
        WINTER_WEEKDAY,
        23,
        55,
        0
    )));

    // Wave 49 L2312 Case B (LHS true, RHS false — double-kills `&& -> ||`):
    // LATE_NIGHT_SPECIAL (2026-11-01, winter MCX 23:55 close) has an installed
    // `own_session` (23:15..23:55), so a tick from 2026-11-01 23:50:00 arriving
    // at 2026-11-02 00:00:15 has `ts_day + 1 == rx_day` (LHS true) and
    // `own_session_on_ist_day(ts_day).is_none()` == false (RHS false) -> MUST
    // return false (not fall into regular winter spillover).
    let late_special_day = ist_secs(LATE_NIGHT_SPECIAL, 0, 0, 0) / 86_400;
    assert_eq!(
        tickvault_common::session_window::mcx_close_secs_for_ist_day(late_special_day),
        MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
        "2026-11-01 must be winter MCX close (23:55 IST)"
    );
    assert!(
        own_session_on_ist_day(late_special_day).is_some(),
        "LATE_NIGHT_SPECIAL must have an installed own_session"
    );
    let post_midnight_own_session = make_tick(
        500_211,
        EXCHANGE_SEGMENT_MCX_COMM,
        ist_secs(LATE_NIGHT_SPECIAL, 23, 50, 0),
        ist_secs("2026-11-02", 0, 0, 15),
        75_250.0,
        75_000.0,
        75_250.0,
        900,
    );
    assert!(
        !close_field_is_todays(&post_midnight_own_session),
        "post-midnight MCX tick from a winter own-session day must return false (kills && -> ||)"
    );
}
