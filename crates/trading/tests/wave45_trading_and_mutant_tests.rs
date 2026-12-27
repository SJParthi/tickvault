//! Wave 45 Lane W45-3 integration tests covering:
//! - Killed survived trading mutants (CI run `52008236391`): OMS validation/reconcile/verify,
//!   `RiskEngine::check_entry_price_freshness`, `RiskEngine::unpriced_open_position_count`,
//!   and `safety_state::validate_state_semantics` exact position-count boundaries.
//! - P1 OMS pre-submission validation hardening (`<= MAX_PLAUSIBLE_MARK_PRICE`, `-0.0` rejection,
//!   `lot_size` multiple parity, and `validate_forever_oco` MARKET `price == 0.0`).
//! - P1/P2 `MultiTfAggregator` 2-part drill break rejection, dual-session weekday Muhurat,
//!   and special-session first-bar `day_open` adoption (`is_days_first_session_bucket`).

use std::collections::BTreeMap;
use std::sync::Arc;

use secrecy::SecretString;
use sha2::{Digest, Sha256};
use tickvault_common::config::{MuhuratTradingEntry, TradingConfig};
use tickvault_common::constants::EXCHANGE_SEGMENT_NSE_EQ;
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
    FeedStrategy, invalidate_candle_session_open_cache,
};
use tickvault_trading::candles::multi_tf_aggregator::{ConsumeStats, MultiTfAggregator};
use tickvault_trading::candles::{LiveCandleState, TfIndex};
use tickvault_trading::oms::api_client::OrderApiClient;
use tickvault_trading::oms::engine::{OrderManagementSystem, TokenProvider};
use tickvault_trading::oms::exit_rules::{validate_forever_oco, validate_super_order_request};
use tickvault_trading::oms::rate_limiter::{
    OrderBudgetSnapshot, OrderRateLimiter, TierWindowSnapshot,
};
use tickvault_trading::oms::types::{
    ModifyOrderRequest, OcoSecondLeg, OmsError, PlaceForeverOcoRequest, PlaceOrderRequest,
    PlaceSuperOrderRequest,
};
use tickvault_trading::risk::types::{RiskBreach, RiskCheck};
use tickvault_trading::risk::{PositionInfo, RiskEngine};
use tickvault_trading::safety_state::{
    OmsSafetySnapshot, PositionSnapshotEntry, RiskSafetySnapshot, SAFETY_STATE_SCHEMA_VERSION,
    SafetyLoadOutcome, TradingSafetyState, load_safety_state,
};

const IST_OFFSET_SECS: i64 = 19_800;
const DRILL_2PART: &str = "2026-06-20"; // Saturday 09:15..12:30, break 10:00..11:30
const SPECIAL_AFTERNOON: &str = "2026-06-14"; // Sunday 14:05..15:40
const EVENING_MUHURAT: &str = "2026-06-07"; // Sunday 18:00..19:00
const DUAL_WEEKDAY: &str = "2026-06-17"; // Wednesday regular + 17:00..18:00 Muhurat

struct DummyTokenProvider;

impl TokenProvider for DummyTokenProvider {
    fn get_access_token(&self) -> Result<SecretString, OmsError> {
        Ok(SecretString::from("wave45-dummy-token".to_owned()))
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

fn empty_budget_snap() -> OrderBudgetSnapshot {
    OrderBudgetSnapshot {
        minute: TierWindowSnapshot {
            used: 0,
            window_start_secs: 1_750_000_000,
        },
        hour: TierWindowSnapshot {
            used: 0,
            window_start_secs: 1_750_000_000,
        },
        day: TierWindowSnapshot {
            used: 0,
            window_start_secs: 1_750_000_000,
        },
    }
}

fn write_framed_state(path: &std::path::Path, state: &TradingSafetyState) {
    let payload = serde_json::to_string(state).expect("json");
    let digest = Sha256::digest(payload.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    let framed = format!("TVSAFETY1 {hex}\n{payload}\n");
    std::fs::write(path, framed.as_bytes()).expect("write framed state");
}

fn install_wave45_calendar() {
    let entry = |date: &str, start: &str, end: &str| MuhuratTradingEntry {
        date: date.to_owned(),
        name: "wave45-session".to_owned(),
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
            entry(DRILL_2PART, "09:15", "12:30"),
            entry(SPECIAL_AFTERNOON, "14:05", "15:40"),
            entry(EVENING_MUHURAT, "18:00", "19:00"),
            entry(DUAL_WEEKDAY, "17:00", "18:00"),
        ],
        nse_mock_trading_dates: vec![],
    };
    let special = SpecialSessionsConfig {
        days: vec![SpecialDayEntry {
            date: DRILL_2PART.to_owned(),
            kind: SpecialDayKind::Drill,
            circular: "NSE/WAVE45/2026".to_owned(),
            break_start_ist: "10:00".to_owned(),
            break_end_ist: "11:30".to_owned(),
        }],
        ..SpecialSessionsConfig::default()
    };
    let calendar = TradingCalendar::from_config(&trading)
        .and_then(|c| c.with_special_days(&special))
        .expect("wave45 calendar");
    let _first = set_market_calendar_for_session(Arc::new(calendar));
    invalidate_candle_session_open_cache();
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
    traded: u32,
    received: u32,
    ltp: f32,
    day_open: f32,
    day_high: f32,
    day_low: f32,
    day_close: f32,
    volume: u32,
) -> ParsedTick {
    ParsedTick {
        security_id: 335,
        exchange_segment_code: EXCHANGE_SEGMENT_NSE_EQ,
        last_traded_price: ltp,
        exchange_timestamp: traded,
        received_at_nanos: (i64::from(received) - IST_OFFSET_SECS) * 1_000_000_000,
        volume,
        day_open,
        day_high,
        day_low,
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

#[tokio::test]
async fn test_wave45_trading_survived_mutant_kills_oms_risk_and_safety_state() {
    // 1. OMS pre-submission validation hardening (price cap, -0.0, lot_size parity, MARKET forever).
    let mut oms = make_dry_oms();
    let max_price = RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;
    let valid_req = PlaceOrderRequest {
        security_id: 49_081,
        exchange_segment: ExchangeSegment::NseFno,
        transaction_type: TransactionType::Buy,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        validity: OrderValidity::Day,
        quantity: 50,
        price: 120.0,
        trigger_price: 0.0,
        lot_size: 25,
        expiry_date: None,
    };
    let placed_id = oms
        .place_order(valid_req.clone())
        .await
        .expect("valid lot-multiple limit order");

    // Non-multiple lot_size, astronomical price 1e300, and -0.0 trigger must be rejected.
    let mut bad_lot = valid_req.clone();
    bad_lot.quantity = 30;
    assert!(matches!(
        oms.place_order(bad_lot).await,
        Err(OmsError::RiskRejected { .. })
    ));

    let mut huge_price = valid_req.clone();
    huge_price.price = 1e300;
    assert!(matches!(
        oms.place_order(huge_price).await,
        Err(OmsError::RiskRejected { .. })
    ));

    let mut neg_zero_trig = valid_req.clone();
    neg_zero_trig.trigger_price = -0.0;
    assert!(matches!(
        oms.place_order(neg_zero_trig).await,
        Err(OmsError::RiskRejected { .. })
    ));

    // modify_order rejects -0.0 trigger and > MAX_PLAUSIBLE_MARK_PRICE.
    assert!(matches!(
        oms.modify_order(
            &placed_id,
            ModifyOrderRequest {
                order_type: OrderType::Limit,
                quantity: 50,
                price: 120.0,
                trigger_price: -0.0,
                disclosed_quantity: 0,
                validity: OrderValidity::Day,
            }
        )
        .await,
        Err(OmsError::RiskRejected { .. })
    ));
    assert!(matches!(
        oms.modify_order(
            &placed_id,
            ModifyOrderRequest {
                order_type: OrderType::Limit,
                quantity: 50,
                price: max_price + 1.0,
                trigger_price: 0.0,
                disclosed_quantity: 0,
                validity: OrderValidity::Day,
            }
        )
        .await,
        Err(OmsError::RiskRejected { .. })
    ));

    // validate_super_order_request rejects 1e300; validate_forever_oco enforces MARKET price == +0.0.
    assert!(matches!(
        validate_super_order_request(&PlaceSuperOrderRequest {
            security_id: 49_081,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            quantity: 75,
            price: 100.0,
            target_price: 1e300,
            stop_loss_price: 95.0,
            trailing_jump: 0.0,
            lot_size: 75,
            expiry_date: None,
        }),
        Err(OmsError::RiskRejected { .. })
    ));
    let mut mkt_forever = PlaceForeverOcoRequest {
        security_id: 1333,
        transaction_type: TransactionType::Sell,
        product_type: ProductType::Cnc,
        order_type: OrderType::Market,
        validity: OrderValidity::Day,
        quantity: 5,
        price: 0.0,
        trigger_price: 1427.0,
        oco_leg: Some(OcoSecondLeg {
            price: 0.0,
            trigger_price: 1419.0,
            quantity: 5,
        }),
        expiry_date: None,
    };
    assert!(validate_forever_oco(&mkt_forever).is_ok());
    mkt_forever.price = 1428.0;
    assert!(matches!(
        validate_forever_oco(&mkt_forever),
        Err(OmsError::RiskRejected { .. })
    ));
    mkt_forever.price = -0.0;
    assert!(matches!(
        validate_forever_oco(&mkt_forever),
        Err(OmsError::RiskRejected { .. })
    ));

    // 2. RiskEngine::check_entry_price_freshness & unpriced_open_position_count mutant kills.
    let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
    let seg = ExchangeSegment::NseFno;
    let sec_long = 50_100;
    let sec_short = 50_101;
    risk.record_fill_in_segment(sec_long, seg, 2, 100.0, 75);
    risk.record_fill_in_segment(sec_short, seg, -2, 100.0, 75);

    // Partial & full exits approved with missing price; zero/grow/smaller-abs reversal rejected.
    assert_eq!(
        risk.check_entry_price_freshness(sec_long, seg, -1, None, 5),
        RiskCheck::Approved
    );
    assert_eq!(
        risk.check_entry_price_freshness(sec_long, seg, -2, None, 5),
        RiskCheck::Approved
    );
    for lots in [0, 1, -3] {
        assert!(matches!(
            risk.check_entry_price_freshness(sec_long, seg, lots, None, 5),
            RiskCheck::Rejected {
                breach: RiskBreach::HeldPriceStale,
                ..
            }
        ));
    }
    assert_eq!(
        risk.check_entry_price_freshness(sec_short, seg, 1, None, 5),
        RiskCheck::Approved
    );
    assert_eq!(
        risk.check_entry_price_freshness(sec_short, seg, 2, None, 5),
        RiskCheck::Approved
    );
    for lots in [0, -1, 3] {
        assert!(matches!(
            risk.check_entry_price_freshness(sec_short, seg, lots, None, 5),
            RiskCheck::Rejected {
                breach: RiskBreach::HeldPriceStale,
                ..
            }
        ));
    }

    // unpriced_open_position_count starts at 2, stays 2 when invalid prices are ignored,
    // and drops to 0 once plausible prices (including exact MAX_PLAUSIBLE_MARK_PRICE) arrive.
    assert_eq!(risk.unpriced_open_position_count(), 2);
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, max_price + 1.0] {
        risk.update_market_price_in_segment(sec_long, seg, bad);
    }
    assert_eq!(risk.unpriced_open_position_count(), 2);
    risk.update_market_price_in_segment(sec_long, seg, max_price);
    assert_eq!(risk.unpriced_open_position_count(), 1);
    risk.update_market_price_in_segment(sec_short, seg, 100.0);
    assert_eq!(risk.unpriced_open_position_count(), 0);

    // 3. safety_state::validate_state_semantics exact MAX_TRACKED_POSITIONS boundary (kills L371 > vs >=).
    let dir = std::env::temp_dir().join(format!(
        "tv-wave45-safety-boundary-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    let max_pos = RiskEngine::MAX_TRACKED_POSITIONS;
    let mut positions: Vec<PositionSnapshotEntry> = (0..max_pos)
        .map(|i| PositionSnapshotEntry {
            security_id: (i as u64).saturating_add(1),
            exchange_segment: seg,
            info: PositionInfo {
                net_lots: 0,
                avg_entry_price: 0.0,
                realized_pnl: 0.0,
                lot_size: 25,
            },
            mark_price: None,
        })
        .collect();
    let make_state = |positions: Vec<PositionSnapshotEntry>| TradingSafetyState {
        schema_version: SAFETY_STATE_SCHEMA_VERSION,
        ist_day_ordinal: 20_800,
        reset_epoch: 20_799,
        saved_at_epoch_secs: 1_796_200_000,
        risk: RiskSafetySnapshot {
            total_realized_pnl: 0.0,
            halted: false,
            halt_reason: None,
            positions,
            charges: Default::default(),
        },
        oms: OmsSafetySnapshot {
            order_budget: empty_budget_snap(),
            paper_order_counter: 1,
            halt: None,
            active_orders: vec![],
            order_no_aliases: vec![],
            multi_slice_correlations: vec![],
            booked_baselines: vec![],
        },
    };

    let exact_path = dir.join("exact-max.state.json");
    write_framed_state(&exact_path, &make_state(positions.clone()));
    match load_safety_state(&exact_path) {
        SafetyLoadOutcome::Loaded(restored) => {
            assert_eq!(restored.risk.positions.len(), max_pos);
        }
        other => panic!("exact MAX_TRACKED_POSITIONS unhalted state must load, got {other:?}"),
    }

    positions.push(PositionSnapshotEntry {
        security_id: (max_pos as u64).saturating_add(1),
        exchange_segment: seg,
        info: PositionInfo {
            net_lots: 0,
            avg_entry_price: 0.0,
            realized_pnl: 0.0,
            lot_size: 25,
        },
        mark_price: None,
    });
    let over_path = dir.join("over-max.state.json");
    write_framed_state(&over_path, &make_state(positions));
    assert!(
        matches!(
            load_safety_state(&over_path),
            SafetyLoadOutcome::Corrupt { .. }
        ),
        "MAX_TRACKED_POSITIONS + 1 unhalted state must be rejected as Corrupt"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_wave45_multi_tf_aggregator_two_part_drill_break_and_special_first_bar() {
    install_wave45_calendar();

    let day_num = |date: &str| ist_secs(date, 0, 0, 0) / 86_400;
    assert_eq!(
        own_session_on_ist_day(day_num(DRILL_2PART)),
        Some((33_300, 45_000))
    );
    assert_eq!(
        own_session_break_on_ist_day(day_num(DRILL_2PART)),
        Some((36_000, 41_400)),
        "2-part drill day must expose break [10:00, 11:30) in O(1) cache"
    );
    assert_eq!(
        own_session_break_on_ist_day(day_num(SPECIAL_AFTERNOON)),
        None
    );

    // 1. 2-part drill break prints are rejected as out_of_session; Part 1 and Part 2 fold cleanly.
    let folds = |date: &str, (h, m, s): (u32, u32, u32)| -> bool {
        let ts = ist_secs(date, h, m, s);
        let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
        let t = make_tick(ts, ts + 1, 102.0, 100.5, 103.0, 100.0, 99.0, 10);
        let stats = feed_tick(&mut agg, &t, &mut Bars::new());
        assert_ne!(stats.folded(), stats.out_of_session, "{date} {h}:{m}:{s}");
        stats.folded()
    };
    for (date, time, want) in [
        (DRILL_2PART, (9, 14, 59), false),
        (DRILL_2PART, (9, 15, 0), true),
        (DRILL_2PART, (9, 59, 59), true),
        // Break window [10:00, 11:30): MUST NOT fold into candles!
        (DRILL_2PART, (10, 0, 0), false),
        (DRILL_2PART, (10, 45, 0), false),
        (DRILL_2PART, (11, 29, 59), false),
        // Part 2 [11:30, 12:30): folds cleanly.
        (DRILL_2PART, (11, 30, 0), true),
        (DRILL_2PART, (12, 29, 59), true),
        (DRILL_2PART, (12, 30, 0), false),
        // Dual-session weekday (regular + 17:00..18:00 Muhurat).
        (DUAL_WEEKDAY, (10, 0, 0), true),
        (DUAL_WEEKDAY, (16, 15, 0), false),
        (DUAL_WEEKDAY, (17, 0, 5), true),
        (DUAL_WEEKDAY, (17, 59, 59), true),
        (DUAL_WEEKDAY, (18, 0, 0), false),
    ] {
        assert_eq!(folds(date, time), want, "{date} {time:?}");
    }

    // 2. Special-session first bar adopts official day_open on EVERY timeframe (M1..M60).
    for (date, (oh, om, os), seal_at, day_open, ltp) in [
        (
            SPECIAL_AFTERNOON,
            (14, 5, 0),
            (15, 50, 0),
            100.5_f32,
            102.0_f32,
        ),
        (
            EVENING_MUHURAT,
            (18, 0, 0),
            (19, 15, 0),
            200.0_f32,
            205.0_f32,
        ),
    ] {
        let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
        let mut bars = Bars::new();
        let ts = ist_secs(date, oh, om, os);
        let tick = make_tick(
            ts,
            ts + 1,
            ltp,
            day_open,
            ltp + 1.0,
            day_open - 1.0,
            99.0,
            50,
        );
        assert!(feed_tick(&mut agg, &tick, &mut bars).folded());
        agg.catch_up_seal_all(
            ist_secs(date, seal_at.0, seal_at.1, seal_at.2),
            |_, _, _, tf, bar| {
                bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
            },
        );
        for tf in TfIndex::ALL {
            let ord = tf.as_ordinal();
            let first_bar = bars
                .range((ord, 0)..=(ord, u32::MAX))
                .next()
                .map(|(_, b)| b)
                .expect("opening bar sealed");
            assert_eq!(
                first_bar.open,
                f64::from(day_open),
                "{date} {tf:?} opening bar must adopt day_open ({day_open}), not LTP ({ltp})"
            );
            assert!(first_bar.low <= first_bar.open && first_bar.open <= first_bar.high);
        }
    }
}

#[test]
fn test_wave45_dual_session_weekday_evening_first_bar_m30_and_m60() {
    install_wave45_calendar();

    // Dual-session weekday (2026-06-17: regular 09:15..15:30 + evening Muhurat 17:00..18:00).
    // On an evening boot, M30 ([16:45, 17:15)) and M60 ([16:15, 17:15)) start before the 16:55
    // Muhurat gate, yet MUST still recognize the evening opening bucket and adopt day_open.
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut bars = Bars::new();
    let evening_ts = ist_secs(DUAL_WEEKDAY, 17, 0, 0);
    let day_open = 300.0_f32;
    let ltp = 305.0_f32;
    let tick = make_tick(
        evening_ts,
        evening_ts + 1,
        ltp,
        day_open,
        306.0,
        299.0,
        298.0,
        40,
    );
    assert!(feed_tick(&mut agg, &tick, &mut bars).folded());
    agg.catch_up_seal_all(ist_secs(DUAL_WEEKDAY, 18, 15, 0), |_, _, _, tf, bar| {
        bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
    });

    for tf in TfIndex::ALL {
        let ord = tf.as_ordinal();
        let first_bar = bars
            .range((ord, 0)..=(ord, u32::MAX))
            .next()
            .map(|(_, b)| b)
            .expect("evening Muhurat opening bar sealed");
        assert_eq!(
            first_bar.open,
            f64::from(day_open),
            "DUAL_WEEKDAY {tf:?} evening opening bar must adopt day_open ({day_open}), not LTP ({ltp})"
        );
        assert!(first_bar.low <= first_bar.open && first_bar.open <= first_bar.high);
    }

    let m30_bar = bars
        .get(&(TfIndex::M30.as_ordinal(), ist_secs(DUAL_WEEKDAY, 16, 45, 0)))
        .expect("M30 16:45 bucket sealed");
    assert_eq!(m30_bar.open, f64::from(day_open));
    let m60_bar = bars
        .get(&(TfIndex::M60.as_ordinal(), ist_secs(DUAL_WEEKDAY, 16, 15, 0)))
        .expect("M60 16:15 bucket sealed");
    assert_eq!(m60_bar.open, f64::from(day_open));

    // Mid-regular-session restart (including the final 15:15..16:15 M60 bar) must NOT
    // falsely claim first-session status and must keep opening at LTP.
    for (h, m, s, seal_h, seal_m) in [(14, 0, 10, 15, 20), (15, 20, 0, 16, 20)] {
        let mut mid_agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
        let mut mid_bars = Bars::new();
        let ts = ist_secs(DUAL_WEEKDAY, h, m, s);
        let mid_tick = make_tick(ts, ts + 1, ltp, day_open, 306.0, 299.0, 298.0, 40);
        assert!(feed_tick(&mut mid_agg, &mid_tick, &mut mid_bars).folded());
        mid_agg.catch_up_seal_all(
            ist_secs(DUAL_WEEKDAY, seal_h, seal_m, 0),
            |_, _, _, tf, bar| {
                mid_bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
            },
        );
        for tf in [TfIndex::M30, TfIndex::M60] {
            let ord = tf.as_ordinal();
            let bar = mid_bars
                .range((ord, 0)..=(ord, u32::MAX))
                .next()
                .map(|(_, b)| b)
                .expect("mid-session bar sealed");
            assert_eq!(
                bar.open,
                f64::from(ltp),
                "DUAL_WEEKDAY {h}:{m} {tf:?} mid-session bar must open at LTP ({ltp}), not day_open"
            );
        }
    }
}
