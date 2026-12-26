//! Wave 43 Lane 6 (`W43-6`) mutant-killing integration tests for `tickvault-trading`.
//!
//! Targets live missed mutants from post-Wave-42 mutation run `51837892681`
//! (shards 3–7) across:
//! - `crates/trading/src/safety_state.rs`: `validate_state_semantics` charge-row
//!   validation (7 mutants on lines 315, 321, 322, 323).
//! - `crates/trading/src/brutex_host/live_candles.rs`: `LiveCandleBook::fold`
//!   Muhurat `session_open_sod > 0` branch (line 713).
//! - `crates/trading/src/candles/aggregator_cell.rs`:
//!   `load_candle_session_open_for_day` (4 mutants on line 2312).
//! - `crates/trading/src/charges/ledger.rs`: `ChargeLedger::restore` &
//!   `restore_row` (6 mutants on lines 363, 384, 385, 386).
//! - `crates/trading/src/charges/rates.rs`: `check_cards` overflow break guard
//!   (3 mutants on line 266).
//! - `crates/trading/src/oms/api_client.rs`: `record_dh_error_metric` &
//!   `check_rate_limit_with_body` DH-904 check (2 mutants on lines 84, 1634).
//! - `crates/trading/src/oms/engine.rs`: `extract_fill_delta` wire-segment
//!   mismatch warning (line 1827).
//! - `crates/trading/src/oms/engine/validation.rs`:
//!   `validate_super_leg_modify_against_state` (`Target`/`StopLoss` leg modify
//!   mutants are covered here; `ModifySuperOrderLeg::Entry` mutants are killed
//!   by direct unit tests in `oms/engine/validation.rs`).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use chrono::NaiveDate;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use tickvault_common::charges_config::{ChargeRateCardConfig, ChargesConfig};
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{EXCHANGE_SEGMENT_NSE_FNO, IST_UTC_OFFSET_SECONDS};
use tickvault_common::feed::Feed;
use tickvault_common::market_hours::set_market_calendar_for_session;
use tickvault_common::order_types::{
    OrderType, OrderUpdate, OrderValidity, ProductType, TransactionType,
};
use tickvault_common::tick_types::ParsedTick;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;

use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::live_candles::{ClosedBars, LiveCandleBook, TradeVolume};
use tickvault_trading::brutex_host::session_grid::SessionSpan;
use tickvault_trading::candles::TfIndex;
use tickvault_trading::candles::aggregator_cell::FeedStrategy;
use tickvault_trading::candles::multi_tf_aggregator::MultiTfAggregator;
use tickvault_trading::charges::bill::DayTotals;
use tickvault_trading::charges::ledger::{ChargeLedger, ChargeSnapshot, ChargeSnapshotRow};
use tickvault_trading::charges::rates::{MAX_RATE_CARDS, OptionRates, check_cards};
use tickvault_trading::oms::api_client::OrderApiClient;
use tickvault_trading::oms::engine::{OrderManagementSystem, TokenProvider};
use tickvault_trading::oms::rate_limiter::OrderRateLimiter;
use tickvault_trading::oms::types::{
    ModifySuperOrderLeg, OmsError, PlaceOrderRequest, PlaceSuperOrderRequest,
};
use tickvault_trading::safety_state::{
    OmsSafetySnapshot, RiskSafetySnapshot, SAFETY_STATE_SCHEMA_VERSION, SafetyLoadOutcome,
    TradingSafetyState, load_safety_state,
};

struct StubTokenProvider;

impl TokenProvider for StubTokenProvider {
    fn get_access_token(&self) -> Result<secrecy::SecretString, OmsError> {
        Ok(secrecy::SecretString::from("test-placeholder"))
    }
}

fn make_dry_run_oms() -> OrderManagementSystem {
    let api_client = OrderApiClient::new(
        reqwest::Client::new(),
        "http://127.0.0.1:1".to_owned(),
        "100".to_owned(),
    );
    OrderManagementSystem::new(
        api_client,
        OrderRateLimiter::new(u32::MAX),
        Box::new(StubTokenProvider),
        "100".to_owned(),
    )
}

fn sane_option_rates() -> OptionRates {
    OptionRates {
        version: 2_026_010_101,
        brokerage_paise_per_order: 2_000,
        exchange_ppb: 35_030,
        sebi_ppb: 1_000,
        stt_sell_ppb: 100_000,
        stamp_buy_ppb: 3_000,
        gst_bps: 1_800,
    }
}

fn frame_safety_state(state: &TradingSafetyState) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let json = serde_json::to_string(state).expect("serialize safety state");
    let digest = Sha256::digest(json.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push(HEX[usize::from(byte >> 4)] as char);
        hex.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    format!("TVSAFETY1 {hex}\n{json}\n").into_bytes()
}

fn base_safety_state(rows: Vec<ChargeSnapshotRow>) -> TradingSafetyState {
    // Deserialize via JSON so #[serde(default)] fields (e.g. booked_baselines)
    // remain forward-compatible across parallel lanes.
    let oms: OmsSafetySnapshot = serde_json::from_value(serde_json::json!({
        "order_budget": {
            "minute": { "used": 0, "window_start_secs": 0 },
            "hour": { "used": 0, "window_start_secs": 0 },
            "day": { "used": 0, "window_start_secs": 0 },
        },
        "paper_order_counter": 0,
        "halt": null,
        "active_orders": [],
    }))
    .expect("deserialize default OmsSafetySnapshot");
    TradingSafetyState {
        schema_version: SAFETY_STATE_SCHEMA_VERSION,
        ist_day_ordinal: 20_800,
        reset_epoch: 0,
        saved_at_epoch_secs: 1_798_000_000,
        risk: RiskSafetySnapshot {
            total_realized_pnl: 0.0,
            halted: false,
            halt_reason: None,
            positions: Vec::new(),
            charges: ChargeSnapshot {
                refused: 0,
                rows,
                unknown: Vec::new(),
                ledger_unknown: false,
            },
        },
        oms,
    }
}

#[test]
fn test_wave43_safety_state_charge_row_semantic_validation_kills() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("tv-wave43-safety-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");

    let check = |label: &str, row: ChargeSnapshotRow| -> SafetyLoadOutcome {
        let p = dir.join(format!("{label}.json"));
        let state = base_safety_state(vec![row]);
        std::fs::write(&p, frame_safety_state(&state)).expect("write framed state");
        load_safety_state(&p)
    };

    // 1. Valid flat row (exit_paise == 0, buy == sell): kills `!rates.is_sane()`,
    //    `!totals.is_sane()`, `exit_paise < 0 -> ==`, and `exit_paise < 0 -> <=`.
    let valid_flat = ChargeSnapshotRow {
        security_id: 50_001,
        segment: ExchangeSegment::NseFno,
        rates: sane_option_rates(),
        totals: DayTotals {
            buy_units: 50,
            sell_units: 50,
            buy_value_paise: 500_000,
            sell_value_paise: 510_000,
            orders: 2,
        },
        exit_paise: 0,
    };
    assert!(
        matches!(
            check("valid_flat", valid_flat),
            SafetyLoadOutcome::Loaded(_)
        ),
        "valid flat charge row with exit_paise == 0 must load cleanly"
    );

    // 2. Valid open row (exit_paise > 0, buy != sell): kills `exit_paise < 0 -> >`
    //    and line 323 `&& -> ||`.
    let valid_open = ChargeSnapshotRow {
        security_id: 50_002,
        segment: ExchangeSegment::NseFno,
        rates: sane_option_rates(),
        totals: DayTotals {
            buy_units: 50,
            sell_units: 0,
            buy_value_paise: 500_000,
            sell_value_paise: 0,
            orders: 1,
        },
        exit_paise: 2_500,
    };
    assert!(
        matches!(
            check("valid_open", valid_open),
            SafetyLoadOutcome::Loaded(_)
        ),
        "valid open charge row with exit_paise > 0 must load cleanly"
    );

    // 3. Invalid negative exit_paise with sane totals & open position:
    //    kills line 322 `|| -> &&`.
    let neg_exit = ChargeSnapshotRow {
        security_id: 50_003,
        segment: ExchangeSegment::NseFno,
        rates: sane_option_rates(),
        totals: DayTotals {
            buy_units: 50,
            sell_units: 0,
            buy_value_paise: 500_000,
            sell_value_paise: 0,
            orders: 1,
        },
        exit_paise: -1,
    };
    assert!(
        matches!(
            check("neg_exit", neg_exit),
            SafetyLoadOutcome::Corrupt { .. }
        ),
        "negative exit_paise must fail closed as Corrupt"
    );

    // 4. Belt-and-suspenders: invalid rates, invalid totals, flat with non-zero exit_paise.
    let mut bad_rates = sane_option_rates();
    bad_rates.brokerage_paise_per_order = -1;
    let invalid_rates = ChargeSnapshotRow {
        security_id: 50_004,
        segment: ExchangeSegment::NseFno,
        rates: bad_rates,
        totals: DayTotals {
            buy_units: 50,
            sell_units: 50,
            buy_value_paise: 500_000,
            sell_value_paise: 500_000,
            orders: 2,
        },
        exit_paise: 0,
    };
    assert!(matches!(
        check("invalid_rates", invalid_rates),
        SafetyLoadOutcome::Corrupt { .. }
    ));

    let flat_nonzero_exit = ChargeSnapshotRow {
        security_id: 50_005,
        segment: ExchangeSegment::NseFno,
        rates: sane_option_rates(),
        totals: DayTotals {
            buy_units: 50,
            sell_units: 50,
            buy_value_paise: 500_000,
            sell_value_paise: 500_000,
            orders: 2,
        },
        exit_paise: 100,
    };
    assert!(matches!(
        check("flat_nonzero_exit", flat_nonzero_exit),
        SafetyLoadOutcome::Corrupt { .. }
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_wave43_live_candles_muhurat_session_open_sod_kill() {
    // Kills `live_candles.rs:713:57`: `if self.session_open_sod > 0` -> `<`.
    // 1s frames always use `SessionSpan::WHOLE_DAY` (`open_sod == 0`), so they
    // fall back to `default_open_sod` from `self.session_open_sod`. On a Muhurat
    // 18:15-19:15 session (`open_sod = 65_700`), the first tick at 18:15:00 MUST
    // credit `first_session_delta` (500), not `delta` (0).
    let key = InstrumentKey {
        security_id: 51_000,
        exchange_segment: EXCHANGE_SEGMENT_NSE_FNO,
    };
    let muhurat_open_sod: i64 = 18 * 3600 + 15 * 60; // 65_700
    let muhurat_close_sod: i64 = 19 * 3600 + 15 * 60; // 69_300
    let span = SessionSpan::new(muhurat_open_sod, muhurat_close_sod).expect("valid Muhurat span");
    let mut book = LiveCandleBook::configure_in_session(&[key], &[1, 60], span)
        .expect("configure Muhurat LiveCandleBook");
    let mut out = ClosedBars::with_capacity(16);

    let day_base: i64 = 20_765 * 86_400; // 2026-11-08 IST midnight
    let t_open = u32::try_from(day_base + muhurat_open_sod).expect("u32 secs");
    let receipt_ns = i64::from(t_open) * 1_000_000_000;
    let vol = TradeVolume {
        delta: 0,
        first_session_delta: 500,
        stale: false,
        restart: false,
    };
    book.on_trade(key, t_open, receipt_ns, 125.0, vol, &mut out);
    book.on_clock((day_base + muhurat_open_sod + 60) * 1_000_000_000, &mut out);

    let bar_1s = out
        .bars()
        .iter()
        .find(|b| b.frame_secs == 1)
        .expect("1s bar closed at 18:15:00");
    assert_eq!(
        bar_1s.volume, 500,
        "1s Muhurat opening bar must credit first_session_delta via self.session_open_sod > 0"
    );
}

#[test]
fn test_wave43_aggregator_cell_load_candle_session_open_for_day_kills() {
    // Kills all 4 mutants in `aggregator_cell.rs:2312` (`load_candle_session_open_for_day`):
    // - return (None, None)
    // - return (None, Some(0))
    // - return (None, Some(1))
    // - `i64::from(ist_day) * 86_400` -> `+ 86_400`
    //
    // Install a 2026 calendar with Sunday Muhurat on 2026-11-08 (18:15-19:15 IST).
    // Boot capture at 17:00 IST is BEFORE the 18:15 Muhurat open (NOT mid-session),
    // whereas any mutant falls back to 09:00 or 0/1 (making 17:00 look mid-session
    // and suppressing the 18:15 1m bar!).
    let cfg = TradingConfig {
        market_open_time: "09:15:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-01-26".to_owned(),
            name: "Republic Day".to_owned(),
        }],
        muhurat_trading_dates: vec![MuhuratTradingEntry {
            date: "2026-11-08".to_owned(),
            name: "Diwali Muhurat".to_owned(),
            session_start_ist: "18:15".to_owned(),
            session_end_ist: "19:15".to_owned(),
        }],
        nse_mock_trading_dates: Vec::new(),
    };
    let cal = Arc::new(TradingCalendar::from_config(&cfg).expect("valid calendar"));
    assert!(
        set_market_calendar_for_session(cal),
        "test calendar must install cleanly"
    );

    let muhurat_date = NaiveDate::from_ymd_opt(2026, 11, 8).expect("2026-11-08");
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch");
    let ist_day = u32::try_from(muhurat_date.signed_duration_since(epoch).num_days())
        .expect("positive ist_day");
    let day_base = ist_day * 86_400;

    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    // Live capture started at 17:00 IST — pre-open for 18:15 Muhurat, mid-session for 09:00.
    agg.set_live_capture_start(day_base + 17 * 3600);

    let make_tick = |ist_sod: u32, ltp: f32, vol: u32| -> ParsedTick {
        let ist_secs = day_base + ist_sod;
        let utc_secs = i64::from(ist_secs) - i64::from(IST_UTC_OFFSET_SECONDS);
        ParsedTick {
            security_id: 52_001,
            exchange_segment_code: EXCHANGE_SEGMENT_NSE_FNO,
            last_traded_price: ltp,
            last_trade_quantity: 50,
            exchange_timestamp: ist_secs,
            received_at_nanos: utc_secs * 1_000_000_000,
            volume: vol,
            ..Default::default()
        }
    };

    let mut sealed_m1 = Vec::new();
    let tick1 = make_tick(18 * 3600 + 15 * 60 + 10, 100.0, 50);
    let tick2 = make_tick(18 * 3600 + 16 * 60 + 10, 101.0, 100);
    agg.consume_tick(Feed::Dhan, &tick1, None, |_, _, _, tf, bar| {
        if tf == TfIndex::M1 {
            sealed_m1.push(bar);
        }
    });
    agg.consume_tick(Feed::Dhan, &tick2, None, |_, _, _, tf, bar| {
        if tf == TfIndex::M1 {
            sealed_m1.push(bar);
        }
    });

    assert_eq!(
        sealed_m1.len(),
        1,
        "18:15 Muhurat 1m bar must seal when capture started at 17:00 (kills load_candle_session_open_for_day mutants)"
    );
}

#[test]
fn test_wave43_charge_ledger_restore_and_rates_overflow_kills() {
    // 1. ChargeLedger::restore line 363 (`snap.refused > 0` -> `>= 0`):
    //    Non-empty `unknown` with `refused == 0` must return false.
    let mut ledger = ChargeLedger::new(Vec::new(), false);
    let snap_unknown = ChargeSnapshot {
        refused: 0,
        rows: Vec::new(),
        unknown: vec![(99_001, ExchangeSegment::NseFno)],
        ledger_unknown: false,
    };
    assert!(
        !ledger.restore(&snap_unknown, std::iter::empty()),
        "unknown entry with refused == 0 must return false (kills > -> >= on line 363)"
    );

    // 2. ChargeLedger::restore_row lines 384, 385, 386:
    //    a) Invalid rates + valid totals + exit_paise == 0 -> must return false (kills line 384 || -> &&).
    let mut bad_rates = sane_option_rates();
    bad_rates.brokerage_paise_per_order = -5;
    let snap_bad_rates = ChargeSnapshot {
        refused: 0,
        rows: vec![ChargeSnapshotRow {
            security_id: 99_002,
            segment: ExchangeSegment::NseFno,
            rates: bad_rates,
            totals: DayTotals {
                buy_units: 50,
                sell_units: 50,
                buy_value_paise: 500_000,
                sell_value_paise: 500_000,
                orders: 2,
            },
            exit_paise: 0,
        }],
        unknown: Vec::new(),
        ledger_unknown: false,
    };
    assert!(
        !ledger.restore(&snap_bad_rates, std::iter::empty()),
        "insane rates alone must fail restore_row (kills line 384 || -> &&)"
    );

    //    b) Valid rates + invalid totals + exit_paise == 0 -> must return false (kills line 385 || -> &&).
    let snap_bad_totals = ChargeSnapshot {
        refused: 0,
        rows: vec![ChargeSnapshotRow {
            security_id: 99_003,
            segment: ExchangeSegment::NseFno,
            rates: sane_option_rates(),
            totals: DayTotals {
                buy_units: -1,
                sell_units: 0,
                buy_value_paise: 0,
                sell_value_paise: 0,
                orders: 1,
            },
            exit_paise: 0,
        }],
        unknown: Vec::new(),
        ledger_unknown: false,
    };
    assert!(
        !ledger.restore(&snap_bad_totals, std::iter::empty()),
        "insane totals alone must fail restore_row (kills line 385 || -> &&)"
    );

    //    c) Valid rates + valid totals + open position + exit_paise == -1 -> must return false (kills line 386 || -> &&).
    let snap_neg_exit = ChargeSnapshot {
        refused: 0,
        rows: vec![ChargeSnapshotRow {
            security_id: 99_004,
            segment: ExchangeSegment::NseFno,
            rates: sane_option_rates(),
            totals: DayTotals {
                buy_units: 50,
                sell_units: 0,
                buy_value_paise: 500_000,
                sell_value_paise: 0,
                orders: 1,
            },
            exit_paise: -1,
        }],
        unknown: Vec::new(),
        ledger_unknown: false,
    };
    assert!(
        !ledger.restore(&snap_neg_exit, std::iter::empty()),
        "negative exit_paise alone must fail restore_row (kills line 386 || -> &&)"
    );

    //    d) Valid rates + valid totals + flat position + exit_paise == 0 -> must return true
    //       (kills line 386 `< -> ==` and `< -> <=`).
    let snap_valid_flat = ChargeSnapshot {
        refused: 0,
        rows: vec![ChargeSnapshotRow {
            security_id: 99_005,
            segment: ExchangeSegment::NseFno,
            rates: sane_option_rates(),
            totals: DayTotals {
                buy_units: 50,
                sell_units: 50,
                buy_value_paise: 500_000,
                sell_value_paise: 510_000,
                orders: 2,
            },
            exit_paise: 0,
        }],
        unknown: Vec::new(),
        ledger_unknown: false,
    };
    assert!(
        ledger.restore(&snap_valid_flat, std::iter::empty()),
        "valid flat row with exit_paise == 0 must restore cleanly (kills line 386 < -> ==/<=)"
    );

    //    e) MAX_TRACKED_CONTRACTS + 1 distinct valid rows -> must return false and cap
    //       retained rows at MAX_TRACKED_CONTRACTS (kills `self.rows.len() >= MAX_TRACKED_CONTRACTS`
    //       `|| -> &&` and `>= -> >` in `ChargeLedger::restore_row`).
    const MAX_TRACKED_CONTRACTS: usize = 4096;
    let make_valid_flat_row = |security_id: u64| ChargeSnapshotRow {
        security_id,
        segment: ExchangeSegment::NseFno,
        rates: sane_option_rates(),
        totals: DayTotals {
            buy_units: 50,
            sell_units: 50,
            buy_value_paise: 500_000,
            sell_value_paise: 510_000,
            orders: 2,
        },
        exit_paise: 0,
    };
    let snap_at_cap = ChargeSnapshot {
        refused: 0,
        rows: (0..MAX_TRACKED_CONTRACTS)
            .map(|i| make_valid_flat_row(100_000 + u64::try_from(i).expect("u64")))
            .collect(),
        unknown: Vec::new(),
        ledger_unknown: false,
    };
    assert!(
        ledger.restore(&snap_at_cap, std::iter::empty()),
        "exactly MAX_TRACKED_CONTRACTS valid rows must restore cleanly"
    );
    assert_eq!(ledger.snapshot().rows.len(), MAX_TRACKED_CONTRACTS);

    let snap_over_cap = ChargeSnapshot {
        refused: 0,
        rows: (0..=MAX_TRACKED_CONTRACTS)
            .map(|i| make_valid_flat_row(200_000 + u64::try_from(i).expect("u64")))
            .collect(),
        unknown: Vec::new(),
        ledger_unknown: false,
    };
    assert!(
        !ledger.restore(&snap_over_cap, std::iter::empty()),
        "MAX_TRACKED_CONTRACTS + 1 valid rows must fail closed (kills `self.rows.len() >= MAX_TRACKED_CONTRACTS` || -> &&)"
    );
    assert_eq!(
        ledger.snapshot().rows.len(),
        MAX_TRACKED_CONTRACTS,
        "restore must cap retained rows at MAX_TRACKED_CONTRACTS"
    );

    // 3. charges::rates::check_cards line 266 (`nse_earliest == Some(MIN) && bse_earliest == Some(MIN)`):
    let make_card = |seg: &str, eff: &str, rev: u32| ChargeRateCardConfig {
        segment: seg.to_owned(),
        effective_from: eff.to_owned(),
        valid_until: "2027-12-31".to_owned(),
        last_checked: "2026-12-26".to_owned(),
        revision: rev,
        brokerage_paise_per_order: 2_000,
        exchange_paise_per_crore: 35_030,
        sebi_paise_per_crore: 1_000,
        stt_sell_paise_per_crore: 100_000,
        stamp_buy_paise_per_crore: 3_000,
        gst_bps: 1_800,
        unverified: String::new(),
        sources: vec!["NSE circular".to_owned()],
    };

    // Case A: overflow[0] is NSE_FNO with invalid date (-> MIN), overflow[1] is BSE_FNO with valid date.
    // Kills `&& -> ||` and second `== -> !=` (either would break early and drop BSE refusing card).
    let mut cards_a: Vec<ChargeRateCardConfig> = (0..MAX_RATE_CARDS)
        .map(|i| make_card("NSE_FNO", "2026-01-01", u32::try_from(i + 1).expect("u32")))
        .collect();
    cards_a.push(make_card("NSE_FNO", "not-a-date", 90));
    cards_a.push(make_card("BSE_FNO", "2026-06-01", 91));
    let (good_a, probs_a) = check_cards(&ChargesConfig {
        enabled: true,
        net_loss_stop: false,
        stale_after_days: 90,
        rate_cards: cards_a,
    });
    assert!(!probs_a.is_empty());
    assert!(
        good_a
            .iter()
            .any(|c| c.segment == ExchangeSegment::BseFno && c.unverified),
        "overflow[1] BSE_FNO refusing card must not be skipped when only NSE hit NaiveDate::MIN"
    );

    // Case B: overflow[0] is BSE_FNO with invalid date (-> MIN), overflow[1] is NSE_FNO with valid date.
    // Kills first `== -> !=` (which would break early and drop NSE refusing card).
    let mut cards_b: Vec<ChargeRateCardConfig> = (0..MAX_RATE_CARDS)
        .map(|i| make_card("BSE_FNO", "2026-01-01", u32::try_from(i + 1).expect("u32")))
        .collect();
    cards_b.push(make_card("BSE_FNO", "not-a-date", 90));
    cards_b.push(make_card("NSE_FNO", "2026-06-01", 91));
    let (good_b, probs_b) = check_cards(&ChargesConfig {
        enabled: true,
        net_loss_stop: false,
        stale_after_days: 90,
        rate_cards: cards_b,
    });
    assert!(!probs_b.is_empty());
    assert!(
        good_b
            .iter()
            .any(|c| c.segment == ExchangeSegment::NseFno && c.unverified),
        "overflow[1] NSE_FNO refusing card must not be skipped when only BSE hit NaiveDate::MIN"
    );
}

// ---------------------------------------------------------------------------
// Minimal metrics recorder + poll wrapper for `oms/api_client.rs` mutant kills
// ---------------------------------------------------------------------------

struct CountingCounter(Arc<AtomicU64>);

impl metrics::CounterFn for CountingCounter {
    fn increment(&self, value: u64) {
        self.0.fetch_add(value, Ordering::SeqCst);
    }

    fn absolute(&self, value: u64) {
        self.0.store(value, Ordering::SeqCst);
    }
}

struct DhErrorCounterRecorder {
    dh_error_hits: Arc<AtomicU64>,
}

impl metrics::Recorder for DhErrorCounterRecorder {
    fn describe_counter(
        &self,
        _key: metrics::KeyName,
        _unit: Option<metrics::Unit>,
        _description: metrics::SharedString,
    ) {
    }
    fn describe_gauge(
        &self,
        _key: metrics::KeyName,
        _unit: Option<metrics::Unit>,
        _description: metrics::SharedString,
    ) {
    }
    fn describe_histogram(
        &self,
        _key: metrics::KeyName,
        _unit: Option<metrics::Unit>,
        _description: metrics::SharedString,
    ) {
    }
    fn register_counter(
        &self,
        key: &metrics::Key,
        _metadata: &metrics::Metadata<'_>,
    ) -> metrics::Counter {
        if key.name() == "tv_dhan_error_total" {
            metrics::Counter::from_arc(Arc::new(CountingCounter(Arc::clone(&self.dh_error_hits))))
        } else {
            metrics::Counter::noop()
        }
    }
    fn register_gauge(
        &self,
        _key: &metrics::Key,
        _metadata: &metrics::Metadata<'_>,
    ) -> metrics::Gauge {
        metrics::Gauge::noop()
    }
    fn register_histogram(
        &self,
        _key: &metrics::Key,
        _metadata: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        metrics::Histogram::noop()
    }
}

struct WithRecorder<F, R> {
    fut: Pin<Box<F>>,
    recorder: R,
}

impl<F: Future, R: metrics::Recorder + Unpin> Future for WithRecorder<F, R> {
    type Output = F::Output;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        metrics::with_local_recorder(&this.recorder, || this.fut.as_mut().poll(cx))
    }
}

async fn spawn_one_shot_http(status_line: &'static str, body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf).await;
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    format!("http://{addr}")
}

#[tokio::test(flavor = "current_thread")]
async fn test_wave43_oms_api_client_429_dh904_metric_kills() {
    // 1. HTTP 429 with DH-904 body MUST emit tv_dhan_error_total (kills line 84
    //    `replace record_dh_error_metric with ()` AND line 1634 `== -> !=`).
    let url_904 = spawn_one_shot_http(
        "429 Too Many Requests",
        r#"{"errorType":"Rate_Limit","errorCode":"DH-904","errorMessage":"Too many requests"}"#,
    )
    .await;
    let client_904 = OrderApiClient::new(reqwest::Client::new(), url_904, "100".to_owned());
    let hits_904 = Arc::new(AtomicU64::new(0));
    let res_904 = WithRecorder {
        fut: Box::pin(client_904.get_all_orders("test-placeholder")),
        recorder: DhErrorCounterRecorder {
            dh_error_hits: Arc::clone(&hits_904),
        },
    }
    .await;
    assert!(
        matches!(res_904, Err(OmsError::DhanRateLimited)),
        "DH-904 429 must map to DhanRateLimited, got: {res_904:?}"
    );
    assert_eq!(
        hits_904.load(Ordering::SeqCst),
        1,
        "DH-904 429 must emit tv_dhan_error_total once (kills line 84 & line 1634)"
    );

    // 2. HTTP 429 with empty body (Http429NoCode) MUST NOT emit tv_dhan_error_total
    //    (kills line 1634 `class == Dh904` -> `!=`).
    let url_empty = spawn_one_shot_http("429 Too Many Requests", "").await;
    let client_empty = OrderApiClient::new(reqwest::Client::new(), url_empty, "100".to_owned());
    let hits_empty = Arc::new(AtomicU64::new(0));
    let res_empty = WithRecorder {
        fut: Box::pin(client_empty.get_all_orders("test-placeholder")),
        recorder: DhErrorCounterRecorder {
            dh_error_hits: Arc::clone(&hits_empty),
        },
    }
    .await;
    assert!(
        matches!(res_empty, Err(OmsError::DhanRateLimited)),
        "bare 429 must map to DhanRateLimited, got: {res_empty:?}"
    );
    assert_eq!(
        hits_empty.load(Ordering::SeqCst),
        0,
        "bare Http429NoCode 429 must NOT emit tv_dhan_error_total (kills line 1634 == -> !=)"
    );
}

// ---------------------------------------------------------------------------
// Minimal tracing subscriber for `oms/engine.rs:1827` wire-segment warn kill
// ---------------------------------------------------------------------------

struct WarnMatchCounter {
    needle: &'static str,
    hits: Arc<AtomicU64>,
}

struct MessageVisitor<'a> {
    needle: &'a str,
    matched: bool,
}

impl tracing::field::Visit for MessageVisitor<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" && format!("{value:?}").contains(self.needle) {
            self.matched = true;
        }
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" && value.contains(self.needle) {
            self.matched = true;
        }
    }
}

impl tracing::Subscriber for WarnMatchCounter {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }
    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            let mut v = MessageVisitor {
                needle: self.needle,
                matched: false,
            };
            event.record(&mut v);
            if v.matched {
                self.hits.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

#[tokio::test]
async fn test_wave43_oms_extract_fill_delta_wire_segment_mismatch_warn_kill() {
    // Kills `oms/engine.rs:1827:29`: `wire_segment != order.exchange_segment` -> `==`.
    let mut oms = make_dry_run_oms();
    let order_id = oms
        .place_order(PlaceOrderRequest {
            security_id: 70_001,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 100,
            price: 120.0,
            trigger_price: 0.0,
            lot_size: 50,
            expiry_date: None,
        })
        .await
        .expect("place dry-run order");

    let hits = Arc::new(AtomicU64::new(0));
    let sub = WarnMatchCounter {
        needle: "WS fill wire segment disagrees",
        hits: Arc::clone(&hits),
    };

    // Matching segment (NSE + D == NseFno) => 0 mismatch warnings.
    let mut matching_update: OrderUpdate = serde_json::from_str("{}").expect("default update");
    matching_update.order_no = order_id.clone();
    matching_update.exchange = "NSE".to_owned();
    matching_update.segment = "D".to_owned();
    matching_update.status = "PART_TRADED".to_owned();
    matching_update.traded_qty = 50;
    matching_update.avg_traded_price = 120.0;
    let fill1 =
        tracing::subscriber::with_default(sub, || oms.handle_order_update(&matching_update))
            .expect("matching update must succeed");
    assert!(fill1.is_some(), "matching fill must emit FillEvent");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "matching wire segment must emit 0 mismatch warnings (kills != -> ==)"
    );

    // Mismatched segment (BSE + D == BseFno != NseFno) => 1 mismatch warning.
    let sub2 = WarnMatchCounter {
        needle: "WS fill wire segment disagrees",
        hits: Arc::clone(&hits),
    };
    let mut mismatch_update: OrderUpdate = serde_json::from_str("{}").expect("default update");
    mismatch_update.order_no = order_id;
    mismatch_update.exchange = "BSE".to_owned();
    mismatch_update.segment = "D".to_owned();
    mismatch_update.status = "TRADED".to_owned();
    mismatch_update.traded_qty = 100;
    mismatch_update.avg_traded_price = 121.0;
    let fill2 =
        tracing::subscriber::with_default(sub2, || oms.handle_order_update(&mismatch_update))
            .expect("mismatched update must succeed");
    assert!(fill2.is_some(), "mismatched fill must still emit FillEvent");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "mismatched wire segment must emit 1 mismatch warning (kills != -> ==)"
    );
}

#[tokio::test]
async fn test_wave43_oms_super_order_leg_modify_validation_kills() {
    // Kills `oms/engine/validation.rs:861:35` (`stored_entry_price > 0.0` -> `>= 0.0`)
    // and exercises BUY/SELL Target & StopLoss cross-leg bounds on dry-run super orders
    // (where target/stop legs start PENDING while entry starts CONFIRMED).
    let mut oms = make_dry_run_oms();

    // 1. BUY MARKET super order (stored_entry_price == 0.0):
    //    Target-leg modify with target > stop_loss MUST SUCCEED; mutated `>= 0.0`
    //    calls `validate_super_order_prices` with entry=0.0 and rejects!
    let buy_mkt_id = oms
        .place_super_order(
            PlaceSuperOrderRequest {
                security_id: 71_001,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Market,
                product_type: ProductType::Intraday,
                quantity: 50,
                price: 0.0,
                target_price: 120.0,
                stop_loss_price: 90.0,
                trailing_jump: 0.0,
                lot_size: 50,
                expiry_date: None,
            },
            1_800,
        )
        .await
        .expect("place BUY MARKET super order")
        .entry_order_id;

    oms.modify_super_order_leg(
        &buy_mkt_id,
        ModifySuperOrderLeg::Target {
            target_price: 130.0,
        },
    )
    .await
    .expect("BUY MARKET Target modify (entry_price == 0.0) must succeed, killing line 861 > -> >=");

    let err_buy_mkt_target_eq = oms
        .modify_super_order_leg(
            &buy_mkt_id,
            ModifySuperOrderLeg::Target { target_price: 90.0 },
        )
        .await;
    assert!(
        matches!(err_buy_mkt_target_eq, Err(OmsError::RiskRejected { .. })),
        "BUY MARKET Target modify with target <= stop_loss must reject: {err_buy_mkt_target_eq:?}"
    );

    // 2. SELL MARKET super order (stored_entry_price == 0.0):
    let sell_mkt_id = oms
        .place_super_order(
            PlaceSuperOrderRequest {
                security_id: 71_002,
                transaction_type: TransactionType::Sell,
                order_type: OrderType::Market,
                product_type: ProductType::Intraday,
                quantity: 50,
                price: 0.0,
                target_price: 80.0,
                stop_loss_price: 100.0,
                trailing_jump: 0.0,
                lot_size: 50,
                expiry_date: None,
            },
            1_800,
        )
        .await
        .expect("place SELL MARKET super order")
        .entry_order_id;

    oms.modify_super_order_leg(
        &sell_mkt_id,
        ModifySuperOrderLeg::Target { target_price: 75.0 },
    )
    .await
    .expect("SELL MARKET Target modify (entry_price == 0.0) must succeed");

    let err_sell_mkt_target_eq = oms
        .modify_super_order_leg(
            &sell_mkt_id,
            ModifySuperOrderLeg::Target {
                target_price: 100.0,
            },
        )
        .await;
    assert!(
        matches!(err_sell_mkt_target_eq, Err(OmsError::RiskRejected { .. })),
        "SELL MARKET Target modify with target >= stop_loss must reject: {err_sell_mkt_target_eq:?}"
    );

    // 3. BUY LIMIT super order (stored_entry_price > 0.0): Target & StopLoss bounds.
    let buy_limit_id = oms
        .place_super_order(
            PlaceSuperOrderRequest {
                security_id: 71_003,
                transaction_type: TransactionType::Buy,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                quantity: 50,
                price: 110.0,
                target_price: 200.0,
                stop_loss_price: 100.0,
                trailing_jump: 0.0,
                lot_size: 50,
                expiry_date: None,
            },
            1_800,
        )
        .await
        .expect("place BUY LIMIT super order")
        .entry_order_id;

    let err_buy_lim_target_low = oms
        .modify_super_order_leg(
            &buy_limit_id,
            ModifySuperOrderLeg::Target {
                target_price: 105.0,
            },
        )
        .await;
    assert!(
        matches!(err_buy_lim_target_low, Err(OmsError::RiskRejected { .. })),
        "BUY LIMIT Target modify below entry price must reject: {err_buy_lim_target_low:?}"
    );

    oms.modify_super_order_leg(
        &buy_limit_id,
        ModifySuperOrderLeg::StopLoss {
            stop_loss_price: 95.0,
            trailing_jump: 5.0,
        },
    )
    .await
    .expect("BUY LIMIT StopLoss modify with valid trailing_jump < |entry - sl| must succeed");

    let err_buy_lim_sl_trail = oms
        .modify_super_order_leg(
            &buy_limit_id,
            ModifySuperOrderLeg::StopLoss {
                stop_loss_price: 95.0,
                trailing_jump: 15.0,
            },
        )
        .await;
    assert!(
        matches!(err_buy_lim_sl_trail, Err(OmsError::RiskRejected { .. })),
        "BUY LIMIT StopLoss modify with trailing_jump >= |entry - sl| must reject: {err_buy_lim_sl_trail:?}"
    );
}
