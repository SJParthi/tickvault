//! Wave 47 (`W47-6`) exhaustive extreme-permutation integration test suite for
//! Choice B MCX Commodities (`20` major `FUTCOM` + `10` major `OPTFUT` Tier-4),
//! US DST (`23:30 IST`) vs US Standard (`23:55 IST`) session clocks, Black-76
//! Greeks (`b = 0`), per-segment close sealing (`15:49:05` spares live MCX),
//! cross-midnight `00:05..00:35 D+1` session attribution, Quote 71 `00:35 IST`
//! weekday stop classification (`Sat 00:35` vs `Mon 00:35`), wrap-aware
//! `drain_hold`, Layer-1/Layer-2 fail-closed expiry scope, and
//! `ContractClockBook` isolation.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Weekday};
use figment::Figment;
use figment::providers::{Format, Toml};
use proptest::prelude::*;
use tickvault_app::contract_clock_book::{
    ClockUnknown, ContractClockBook, EntryRefusal, clock_of_row, is_contract_segment,
};
use tickvault_app::contract_clock_check::{
    ClockVerdict, LATE_TRADE_GRACE_SECS, LastTrade, judge_last_trades,
};
use tickvault_app::contract_facts::build_contract_facts;
use tickvault_app::contract_underlying_map::{contract_label, future_label};
use tickvault_app::daily_archive_boot::archive_session_day as app_archive_session_day;
use tickvault_app::dhan_contract_universe::{
    ContractRow, ContractSelection, MAX_EXPIRIES_PER_FUTURE_UNDERLYING, commodity_option_segment,
    contract_rows_from_master, contract_verdict_reasons, derivative_segment, future_labels_from,
    future_segment, mcx_active_futcom_ids, mcx_front_month_futcom_ids, option_labels_from,
    select_contract_universe, stock_options_are_pending,
};
use tickvault_app::dhan_feed_stack::close_seal::{
    ClosePlan, LONGEST_BUCKET_SECS, MCX_CLOSE_SEAL_MARGIN_SECS, mcx_close_seal_cutoff,
    mcx_close_seal_fire_secs_of_day_ist, segment_eligible_for_nse_close_seal,
};
use tickvault_app::dhan_feed_stack::mid_session_exit::is_mid_session_exit_for_segment_at;
use tickvault_app::drain_hold::{
    DRAIN_HOLD_CEILING_SECS_IST, DRAIN_HOLD_DONE_POLLS, DRAIN_HOLD_REFRESH_SECS,
    DRAIN_HOLD_START_SECS_IST, DRAIN_HOLD_TTL_SECS, DayWork, HoldAction, HoldState,
    hold_until_unix, hold_value, in_hold_window, stop_follows_tonights_hold,
};
use tickvault_app::evening_drain::restart_blocked_by_mcx_session;
use tickvault_app::expiry_scope_check::{
    CandleContractRow, ExpiryScopeInputs, ExpiryScopeVerdict, build_expiry_index,
    check_selected_expiries, classify_candle_contracts, classify_expiry_scope,
    enforce_subscribe_expiry_scope, expiry_scope_sql,
};
use tickvault_app::option_chain::greeks::{
    GreeksInput, SPOT_BELONGS_SECS, black76_greeks, black76_implied_volatility, black76_price,
    greeks_of, spot_had_stopped_for_segment,
};
use tickvault_app::option_chain::layout::{McxContractsDay, build_layout_with_mcx};
use tickvault_app::option_chain::tap::holds_options;
use tickvault_app::shutdown_class::{
    HOLIDAY_GATE_STOP_WINDOW_END_SECS_OF_DAY_IST, HOLIDAY_GATE_STOP_WINDOW_START_SECS_OF_DAY_IST,
    SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST, SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST,
    SCHEDULED_STOP_WINDOW_LEAD_SECS, SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST,
    SCHEDULED_STOP_WINDOW_TRAIL_SECS, classify_shutdown, classify_shutdown_with_deploy_marker,
    scheduled_stop_session_is_weekday,
};
use tickvault_app::spot_price_store::{RecordOutcome, SpotPriceStore};
use tickvault_common::config::ApplicationConfig;
use tickvault_common::constants::{
    ARRIVAL_GRACE_TAIL_SECS, CAS_WINDOW_OPEN_SECS_OF_DAY_IST, CSV_EXCHANGE_BSE, CSV_EXCHANGE_MCX,
    CSV_EXCHANGE_NSE, CSV_INSTRUMENT_FUTCOM, CSV_INSTRUMENT_FUTIDX, CSV_INSTRUMENT_FUTSTK,
    CSV_INSTRUMENT_OPTFUT, CSV_INSTRUMENT_OPTIDX, CSV_INSTRUMENT_OPTSTK, CSV_SEGMENT_COMMODITY,
    CSV_SEGMENT_DERIVATIVE, CSV_SEGMENT_EQUITY, CSV_SEGMENT_INDEX, EXCHANGE_SEGMENT_BSE_EQ,
    EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_IDX_I, EXCHANGE_SEGMENT_MCX_COMM,
    EXCHANGE_SEGMENT_NSE_EQ, EXCHANGE_SEGMENT_NSE_FNO, IST_UTC_OFFSET_SECONDS,
    MAX_TOTAL_SUBSCRIPTIONS, MCX_ARRIVAL_GRACE_SECS, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
    MCX_CLOSE_WINTER_SECS_OF_DAY_IST, MCX_MAJOR_FUTURE_UNDERLYINGS, MCX_MAJOR_OPTION_UNDERLYINGS,
    MCX_OPEN_SECS_OF_DAY_IST, SCHEDULED_DAILY_STOP_SESSION_SECS_IST, SECONDS_PER_DAY,
    STOCK_OPTION_ATM_STRIKES_EACH_SIDE, TICK_PERSIST_END_SECS_OF_DAY_IST,
    TICK_PERSIST_START_SECS_OF_DAY_IST, is_mcx_major_future_underlying,
    is_mcx_major_option_underlying,
};
use tickvault_common::contract_clock::{CloseRefusal, SessionKind, ist_midnight_secs};
use tickvault_common::market_hours::{
    is_trading_session_with_calendar, is_within_mcx_session_with_calendar,
};
use tickvault_common::moneyness::OptionLeg as ChainOptionLeg;
use tickvault_common::option_chain::greeks::PriceFrom;
use tickvault_common::option_chain::{ChainRow, Unknown, blank_row};
use tickvault_common::session_window::{
    WindowVerdict, archive_session_day, check_persist_window_for_segment, is_mcx_us_dst_summer,
    mcx_close_secs_of_day_ist, mcx_persist_end_secs_of_day_ist,
    nanos_in_session_window_for_segment, segment_persist_end_secs_of_day_ist,
    session_secs_since_trading_day_midnight,
};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::{
    InstrumentClass, MasterRow, OptionLeg as MasterOptionLeg,
};
use tickvault_core::notification::events::ShutdownClass;
use tickvault_core::pipeline::tick_gap_detector::{
    DetectorConfig, LIVE_ATTACH_WARMUP_MILLIS, LIVE_FNO_CADENCE_FLOOR_MILLIS,
    segment_session_end_secs_ist,
};
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;
use tickvault_storage::partition_archive::daily_export::{
    ARRIVAL_SETTLE_SECS, arrival_open_from, export_session_day_for_clock,
    mcx_arrival_close_session_secs, mcx_export_open_session_secs,
};
use tickvault_trading::candles::TfIndex;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY_I64: i64 = 86_400;
const PAISE_PER_RUPEE: f64 = 100.0;
const DAYS_PER_YEAR: f64 = 365.0;
const YEAR_SECS: f64 = DAYS_PER_YEAR * 86_400.0;
const POINTS_PER_UNIT: f64 = 100.0;

const NSE_BSE_SEGMENTS: [u8; 5] = [
    EXCHANGE_SEGMENT_IDX_I,
    EXCHANGE_SEGMENT_NSE_EQ,
    EXCHANGE_SEGMENT_NSE_FNO,
    EXCHANGE_SEGMENT_BSE_EQ,
    EXCHANGE_SEGMENT_BSE_FNO,
];

const UNAUTHORIZED_MCX_UNDERLYINGS: [&str; 5] =
    ["CARDAMOM", "COTTON", "MENTHAOIL", "RUBBER", "GOLDMINI"];

const FUTURES_ONLY_MCX_UNDERLYINGS: [&str; 10] = [
    "ALUMINI",
    "ALUMINIUM",
    "GOLDGUINEA",
    "GOLDPETAL",
    "GOLDTEN",
    "LEAD",
    "LEADMINI",
    "NATGASLITE",
    "SILVERMIC",
    "ZINCMINI",
];

fn ymd(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day)
        .unwrap_or_else(|| panic!("invalid date {year}-{month:02}-{day:02}"))
}

fn ist_epoch_secs(date: NaiveDate, hh: u32, mm: u32, ss: u32) -> i64 {
    let time = NaiveTime::from_hms_opt(hh, mm, ss)
        .unwrap_or_else(|| panic!("invalid time {hh:02}:{mm:02}:{ss:02}"));
    NaiveDateTime::new(date, time).and_utc().timestamp()
}

fn ist_epoch_nanos(date: NaiveDate, hh: u32, mm: u32, ss: u32, sub_nanos: i64) -> i64 {
    ist_epoch_secs(date, hh, mm, ss) * NANOS_PER_SEC + sub_nanos
}

fn ist_to_utc_secs(date: NaiveDate, hh: u32, mm: u32, ss: u32) -> i64 {
    ist_epoch_secs(date, hh, mm, ss) - i64::from(IST_UTC_OFFSET_SECONDS)
}

fn ist_day_and_start_u32(date: NaiveDate) -> (i64, u32) {
    let secs = ist_epoch_secs(date, 0, 0, 0);
    let day = secs / SECS_PER_DAY_I64;
    let start = u32::try_from(secs).expect("IST midnight fits u32");
    (day, start)
}

fn sub(security_id: u64, segment: ExchangeSegment) -> SubscribeInstrument {
    SubscribeInstrument {
        security_id,
        segment,
    }
}

fn master_spot(
    security_id: u64,
    exch_id: &str,
    segment: &str,
    class: InstrumentClass,
    symbol: &str,
) -> MasterRow {
    MasterRow {
        security_id,
        isin: String::new(),
        symbol_name: symbol.to_owned(),
        exch_id: exch_id.to_owned(),
        segment: segment.to_owned(),
        series: String::new(),
        class,
        expiry_ymd: 0,
        strike_paise: 0,
        option_leg: MasterOptionLeg::None,
        underlying_symbol: symbol.to_owned(),
        lot_size: 1,
    }
}

fn master_future(
    security_id: u64,
    exch_id: &str,
    segment: &str,
    class: InstrumentClass,
    underlying: &str,
    expiry_ymd: u32,
) -> MasterRow {
    MasterRow {
        security_id,
        isin: String::new(),
        symbol_name: String::new(),
        exch_id: exch_id.to_owned(),
        segment: segment.to_owned(),
        series: String::new(),
        class,
        expiry_ymd,
        strike_paise: 0,
        option_leg: MasterOptionLeg::None,
        underlying_symbol: underlying.to_owned(),
        lot_size: 100,
    }
}

fn master_option(
    security_id: u64,
    exch_id: &str,
    segment: &str,
    class: InstrumentClass,
    underlying: &str,
    expiry_ymd: u32,
    strike_rupees: i64,
    option_leg: MasterOptionLeg,
) -> MasterRow {
    MasterRow {
        security_id,
        isin: String::new(),
        symbol_name: String::new(),
        exch_id: exch_id.to_owned(),
        segment: segment.to_owned(),
        series: String::new(),
        class,
        expiry_ymd,
        strike_paise: strike_rupees * 100,
        option_leg,
        underlying_symbol: underlying.to_owned(),
        lot_size: 100,
    }
}

fn contract_future(
    id: u64,
    exch: &str,
    class: &str,
    underlying: &str,
    expiry_ymd: u32,
    lot: u32,
) -> ContractRow {
    ContractRow {
        i: id,
        x: exch.to_owned(),
        c: class.to_owned(),
        e: expiry_ymd,
        s: 0,
        l: String::new(),
        u: underlying.to_owned(),
        z: lot,
    }
}

fn contract_option(
    id: u64,
    exch: &str,
    class: &str,
    underlying: &str,
    expiry_ymd: u32,
    strike_paise: i64,
    leg: &str,
    lot: u32,
) -> ContractRow {
    ContractRow {
        i: id,
        x: exch.to_owned(),
        c: class.to_owned(),
        e: expiry_ymd,
        s: strike_paise,
        l: leg.to_owned(),
        u: underlying.to_owned(),
        z: lot,
    }
}

fn base_calendar() -> TradingCalendar {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
    let config: ApplicationConfig = Figment::new()
        .merge(Toml::file(path))
        .extract()
        .expect("config/base.toml must parse");
    TradingCalendar::from_config(&config.trading).expect("trading calendar builds")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("canonicalize repo root")
}

fn mcx_chain_row(
    security_id: u64,
    segment: u8,
    strike_paise: i64,
    leg: ChainOptionLeg,
    spot_paise: i64,
    premium_paise: i64,
    at_ist_secs: i64,
) -> ChainRow {
    ChainRow {
        segment,
        last_paise: Some(premium_paise),
        last_trade_ist_secs: Some(at_ist_secs),
        updated_ist_ns: Some(at_ist_secs * NANOS_PER_SEC),
        spot_then_paise: Some(spot_paise),
        ..blank_row(security_id, strike_paise, leg)
    }
}

// ---------------------------------------------------------------------------
// 1. Choice B US DST vs US Standard Session Windows & NSE/BSE Strict Isolation
// ---------------------------------------------------------------------------

#[test]
fn test_wave47_choice_b_dst_transitions_2026_to_2028_and_nse_bse_isolation() {
    // Compile-time invariants (Clippy `-D warnings` clean).
    const { assert!(EXCHANGE_SEGMENT_MCX_COMM == 5) };
    const { assert!(TICK_PERSIST_START_SECS_OF_DAY_IST == 32_400) };
    const { assert!(TICK_PERSIST_END_SECS_OF_DAY_IST == 56_700) };
    const { assert!(MCX_OPEN_SECS_OF_DAY_IST == 32_400) };
    const { assert!(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST == 84_600) };
    const { assert!(MCX_CLOSE_WINTER_SECS_OF_DAY_IST == 86_100) };
    const { assert!(MCX_ARRIVAL_GRACE_SECS == 240) };
    const { assert!(MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS == 86_340) };
    const { assert!(MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS < SECONDS_PER_DAY) };
    const { assert!(SCHEDULED_DAILY_STOP_SESSION_SECS_IST == 88_500) };
    const { assert!(MCX_MAJOR_FUTURE_UNDERLYINGS.len() == 20) };
    const { assert!(MCX_MAJOR_OPTION_UNDERLYINGS.len() == 10) };
    const { assert!(MAX_EXPIRIES_PER_FUTURE_UNDERLYING == 6) };

    // Exact US DST transitions across 2026, 2027, and leap year 2028.
    let dst_transitions = [
        // 2026: 2nd Sunday of Mar = Mar 8; 1st Sunday of Nov = Nov 1
        (ymd(2026, 3, 7), false),
        (ymd(2026, 3, 8), true),
        (ymd(2026, 7, 15), true),
        (ymd(2026, 10, 31), true),
        (ymd(2026, 11, 1), false),
        (ymd(2026, 12, 16), false),
        // 2027: 2nd Sunday of Mar = Mar 14; 1st Sunday of Nov = Nov 7
        (ymd(2027, 3, 13), false),
        (ymd(2027, 3, 14), true),
        (ymd(2027, 11, 6), true),
        (ymd(2027, 11, 7), false),
        // 2028 (leap year): Feb 29 winter; 2nd Sun Mar = Mar 12; 1st Sun Nov = Nov 5
        (ymd(2028, 2, 28), false),
        (ymd(2028, 2, 29), false),
        (ymd(2028, 3, 11), false),
        (ymd(2028, 3, 12), true),
        (ymd(2028, 11, 4), true),
        (ymd(2028, 11, 5), false),
    ];

    for (date, expected_summer) in dst_transitions {
        assert_eq!(
            is_mcx_us_dst_summer(date),
            expected_summer,
            "US DST mismatch on {date}"
        );
        let expected_close = if expected_summer {
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST
        } else {
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        };
        let expected_persist_end = expected_close + MCX_ARRIVAL_GRACE_SECS;
        assert_eq!(mcx_close_secs_of_day_ist(date), expected_close);
        assert_eq!(mcx_persist_end_secs_of_day_ist(date), expected_persist_end);
        assert!(expected_persist_end < SECONDS_PER_DAY);
        assert_eq!(
            segment_persist_end_secs_of_day_ist(EXCHANGE_SEGMENT_MCX_COMM, date),
            expected_persist_end
        );

        let before_open = ist_epoch_nanos(date, 8, 59, 59, NANOS_PER_SEC - 1);
        let at_open = ist_epoch_nanos(date, 9, 0, 0, 0);
        let nse_last = ist_epoch_nanos(date, 15, 44, 59, NANOS_PER_SEC - 1);
        let nse_end = ist_epoch_nanos(date, 15, 45, 0, 0);
        let summer_last = ist_epoch_nanos(date, 23, 33, 59, NANOS_PER_SEC - 1);
        let summer_end = ist_epoch_nanos(date, 23, 34, 0, 0);
        let winter_last = ist_epoch_nanos(date, 23, 58, 59, NANOS_PER_SEC - 1);
        let winter_end = ist_epoch_nanos(date, 23, 59, 0, 0);

        // MCX Choice B exact boundaries.
        assert!(!nanos_in_session_window_for_segment(
            before_open,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert_eq!(
            check_persist_window_for_segment(before_open, at_open, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::TsOutOfWindow
        );
        assert!(nanos_in_session_window_for_segment(
            at_open,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert_eq!(
            check_persist_window_for_segment(at_open, at_open, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::InWindow
        );
        assert!(nanos_in_session_window_for_segment(
            nse_end,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(nanos_in_session_window_for_segment(
            summer_last,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert_eq!(
            nanos_in_session_window_for_segment(summer_end, EXCHANGE_SEGMENT_MCX_COMM),
            !expected_summer,
            "23:34:00 IST on {date} must be refused in summer and accepted in winter"
        );
        assert_eq!(
            nanos_in_session_window_for_segment(winter_last, EXCHANGE_SEGMENT_MCX_COMM),
            !expected_summer,
            "23:58:59.999999999 IST on {date} must be refused in summer and accepted in winter"
        );
        assert!(!nanos_in_session_window_for_segment(
            winter_end,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        let winter_end_verdict =
            check_persist_window_for_segment(winter_end, winter_end, EXCHANGE_SEGMENT_MCX_COMM);
        assert_eq!(winter_end_verdict, WindowVerdict::TsOutOfWindow);
        assert!(winter_end_verdict.is_refusal());

        // NSE/BSE segments remain strictly locked to [09:00, 15:45) on BOTH summer & winter days.
        for seg in NSE_BSE_SEGMENTS {
            assert_eq!(
                segment_persist_end_secs_of_day_ist(seg, date),
                TICK_PERSIST_END_SECS_OF_DAY_IST
            );
            assert!(!nanos_in_session_window_for_segment(before_open, seg));
            assert!(nanos_in_session_window_for_segment(at_open, seg));
            assert!(nanos_in_session_window_for_segment(nse_last, seg));
            assert!(
                !nanos_in_session_window_for_segment(nse_end, seg),
                "segment {seg} must strictly refuse 15:45:00 IST on {date}"
            );
            let nse_verdict = check_persist_window_for_segment(nse_end, nse_end, seg);
            assert_eq!(nse_verdict, WindowVerdict::TsOutOfWindow);
            assert!(nse_verdict.is_refusal());
            assert!(!nanos_in_session_window_for_segment(summer_last, seg));
            assert!(!nanos_in_session_window_for_segment(winter_last, seg));
        }
    }

    // Negative, zero (1970-01-01 00:00:00 IST), and extreme i64::MAX (2262-04-11 23:47:16 IST,
    // past both 15:45 NSE and 23:34 summer MCX close) stamps must strictly fail closed on all segments.
    let valid_rx = ist_epoch_nanos(ymd(2026, 12, 16), 12, 0, 0, 0);
    for bad_ts in [
        0_i64,
        -1_i64,
        -NANOS_PER_SEC,
        i64::MIN + 1,
        i64::MIN,
        i64::MAX,
    ] {
        for seg in [
            EXCHANGE_SEGMENT_IDX_I,
            EXCHANGE_SEGMENT_NSE_EQ,
            EXCHANGE_SEGMENT_NSE_FNO,
            EXCHANGE_SEGMENT_BSE_EQ,
            EXCHANGE_SEGMENT_BSE_FNO,
            EXCHANGE_SEGMENT_MCX_COMM,
        ] {
            assert!(
                !nanos_in_session_window_for_segment(bad_ts, seg),
                "bad stamp {bad_ts} must fail closed on segment {seg}"
            );
            let v = check_persist_window_for_segment(bad_ts, valid_rx, seg);
            assert_eq!(v, WindowVerdict::TsOutOfWindow);
            assert!(v.is_refusal());
        }
    }
}

#[test]
fn test_wave47_mcx_late_arrival_receipt_zero_tick_loss_and_market_hours() {
    // Winter: 23:58:59 MCX tick arriving at 00:01:00 D+1 (inside 23:59 + 240s = 00:03 D+1
    // grace tail, RT1-#4a) -> InWindow; arriving at 00:05:00 D+1 -> ReceivedAtOutOfWindow
    // (is_refusal == false, zero tick loss).
    let winter_d = ymd(2026, 12, 16);
    let winter_d1 = ymd(2026, 12, 17);
    let ts_235859 = ist_epoch_nanos(winter_d, 23, 58, 59, 500_000_000);
    let rx_d1_0001 = ist_epoch_nanos(winter_d1, 0, 1, 0, 0);
    assert_eq!(
        check_persist_window_for_segment(ts_235859, rx_d1_0001, EXCHANGE_SEGMENT_MCX_COMM),
        WindowVerdict::InWindow,
        "00:01:00 D+1 lies inside winter 240s arrival grace tail (through 00:03:00 D+1)"
    );
    let rx_d1_0005 = ist_epoch_nanos(winter_d1, 0, 5, 0, 0);
    let verdict_late =
        check_persist_window_for_segment(ts_235859, rx_d1_0005, EXCHANGE_SEGMENT_MCX_COMM);
    assert_eq!(verdict_late, WindowVerdict::ReceivedAtOutOfWindow);
    assert!(
        !verdict_late.is_refusal(),
        "late arrival past midnight must NEVER drop a valid in-window MCX tick"
    );
    assert!(verdict_late.is_noteworthy());
    assert_eq!(verdict_late.reason(), "received_at_out_of_window");

    // Same-day arrival within ARRIVAL_GRACE_TAIL_SECS (23:59:59) -> InWindow.
    let rx_same_day = ist_epoch_nanos(winter_d, 23, 59, 59, 0);
    assert_eq!(
        check_persist_window_for_segment(ts_235859, rx_same_day, EXCHANGE_SEGMENT_MCX_COMM),
        WindowVerdict::InWindow
    );

    // Summer: 23:33:59 arriving at 23:37:59 (inside 23:34 + 240s) -> InWindow;
    // arriving at 23:38:00 or D+1 00:01:00 -> ReceivedAtOutOfWindow (not refusal!).
    let summer_d = ymd(2026, 7, 15);
    let summer_d1 = ymd(2026, 7, 16);
    let ts_233359 = ist_epoch_nanos(summer_d, 23, 33, 59, 0);
    let rx_grace_ok = ist_epoch_nanos(summer_d, 23, 37, 59, 0);
    let rx_grace_end = ist_epoch_nanos(summer_d, 23, 38, 0, 0);
    let rx_summer_d1 = ist_epoch_nanos(summer_d1, 0, 1, 0, 0);
    assert_eq!(
        check_persist_window_for_segment(ts_233359, rx_grace_ok, EXCHANGE_SEGMENT_MCX_COMM),
        WindowVerdict::InWindow
    );
    for late_rx in [rx_grace_end, rx_summer_d1, -1_i64, i64::MIN, i64::MAX] {
        let v = check_persist_window_for_segment(ts_233359, late_rx, EXCHANGE_SEGMENT_MCX_COMM);
        assert_eq!(v, WindowVerdict::ReceivedAtOutOfWindow);
        assert!(
            !v.is_refusal(),
            "bad/late receipt {late_rx} must never drop"
        );
    }

    // `market_hours`: summer vs winter MCX session vs NSE session, weekends, and overflow stamps.
    let cal = base_calendar();
    // Wednesday 2026-07-15 (summer US DST): MCX [09:00, 23:30), NSE [09:00, 15:45).
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_to_utc_secs(summer_d, 23, 29, 59),
        false
    ));
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_to_utc_secs(summer_d, 23, 30, 0),
        false
    ));
    assert!(!is_trading_session_with_calendar(
        Some(&cal),
        ist_to_utc_secs(summer_d, 15, 45, 0),
        false
    ));
    // Wednesday 2026-12-16 (winter US Standard): MCX [09:00, 23:55), NSE [09:00, 15:45).
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_to_utc_secs(winter_d, 23, 30, 0),
        false
    ));
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_to_utc_secs(winter_d, 23, 54, 59),
        false
    ));
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_to_utc_secs(winter_d, 23, 55, 0),
        false
    ));
    assert!(!is_trading_session_with_calendar(
        Some(&cal),
        ist_to_utc_secs(winter_d, 23, 30, 0),
        false
    ));
    // Real 2026 weekday NSE holidays (config/base.toml: summer Gandhi Jayanti & winter Christmas),
    // weekends, and overflow UTC stamps all fail closed.
    for holiday in [ymd(2026, 10, 2), ymd(2026, 12, 25)] {
        for (hh, mm) in [(12, 0), (21, 0)] {
            assert!(!is_within_mcx_session_with_calendar(
                Some(&cal),
                ist_to_utc_secs(holiday, hh, mm, 0),
                false
            ));
            assert!(!is_trading_session_with_calendar(
                Some(&cal),
                ist_to_utc_secs(holiday, hh, mm, 0),
                false
            ));
        }
    }
    let sat = ymd(2026, 7, 18);
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_to_utc_secs(sat, 12, 0, 0),
        false
    ));
    for bad_utc in [i64::MIN, i64::MAX, i64::MAX - 10_000] {
        assert!(!is_within_mcx_session_with_calendar(
            Some(&cal),
            bad_utc,
            false
        ));
        assert!(!is_trading_session_with_calendar(
            Some(&cal),
            bad_utc,
            false
        ));
    }
}

proptest! {
    #[test]
    fn proptest_wave47_choice_b_session_window_and_zero_loss_invariants(
        day_offset in 0_i64..1096,
        ts_sod in 0_u32..86_400,
        rx_delta in -3_600_i64..7_200,
    ) {
        let base = ymd(2026, 1, 1);
        let date = base
            .checked_add_days(chrono::Days::new(u64::try_from(day_offset).expect("non-negative")))
            .expect("valid date in 2026..2028");
        let ts_secs = ist_epoch_secs(date, 0, 0, 0) + i64::from(ts_sod);
        let ts_ns = ts_secs * NANOS_PER_SEC;
        let rx_ns = (ts_secs + rx_delta) * NANOS_PER_SEC;

        let mcx_end = mcx_persist_end_secs_of_day_ist(date);
        prop_assert!(mcx_end < SECONDS_PER_DAY, "date={} mcx_end={}", date, mcx_end);
        let expected_mcx = (MCX_OPEN_SECS_OF_DAY_IST..mcx_end).contains(&ts_sod);
        prop_assert_eq!(
            nanos_in_session_window_for_segment(ts_ns, EXCHANGE_SEGMENT_MCX_COMM),
            expected_mcx,
            "date={} ts_sod={} mcx_end={}",
            date,
            ts_sod,
            mcx_end
        );

        let verdict = check_persist_window_for_segment(ts_ns, rx_ns, EXCHANGE_SEGMENT_MCX_COMM);
        if expected_mcx {
            prop_assert!(
                !verdict.is_refusal(),
                "in-window MCX ts refused: date={} ts_sod={} rx_delta={} verdict={:?}",
                date,
                ts_sod,
                rx_delta,
                verdict
            );
            let rx_end = i64::from(mcx_end) + i64::from(ARRIVAL_GRACE_TAIL_SECS);
            let rx_on_session_day = i64::from(ts_sod) + rx_delta;
            let expected_in_window =
                (i64::from(MCX_OPEN_SECS_OF_DAY_IST)..rx_end).contains(&rx_on_session_day);
            prop_assert_eq!(
                verdict == WindowVerdict::InWindow,
                expected_in_window,
                "date={} ts_sod={} rx_delta={}",
                date,
                ts_sod,
                rx_delta
            );
        } else {
            prop_assert_eq!(
                verdict,
                WindowVerdict::TsOutOfWindow,
                "date={} ts_sod={}",
                date,
                ts_sod
            );
            prop_assert!(verdict.is_refusal());
        }

        // NSE/BSE segments never accept >= 15:45:00 IST.
        let expected_nse =
            (TICK_PERSIST_START_SECS_OF_DAY_IST..TICK_PERSIST_END_SECS_OF_DAY_IST).contains(&ts_sod);
        for seg in NSE_BSE_SEGMENTS {
            prop_assert_eq!(
                nanos_in_session_window_for_segment(ts_ns, seg),
                expected_nse,
                "seg={} date={} ts_sod={}",
                seg,
                date,
                ts_sod
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 2. All 20 Major MCX Futures + All 10 Major MCX Options Tier-4 Selection,
//    Fail-Closed Rejection, Saturation, Cold Boot & Composite Key Isolation
// ---------------------------------------------------------------------------

#[test]
fn test_wave47_full_synthetic_master_all_20_mcx_futures_and_10_mcx_options_fail_closed() {
    const TODAY: u32 = 2026_1215;
    const EXPIRED: u32 = 2026_1210;
    const EXP_1: u32 = 2026_1229;
    const EXP_2: u32 = 2027_0128;
    const EXP_3: u32 = 2027_0225;
    const EXP_4: u32 = 2027_0325;
    const EXP_5: u32 = 2027_0429;
    const EXP_6: u32 = 2027_0527;
    const EXP_7: u32 = 2027_0624;

    // Direct segment-mapping fail-closed checks.
    assert_eq!(derivative_segment(CSV_EXCHANGE_MCX), None);
    for sym in MCX_MAJOR_FUTURE_UNDERLYINGS {
        assert!(is_mcx_major_future_underlying(sym));
        assert_eq!(
            future_segment(InstrumentClass::CommodityFuture, CSV_EXCHANGE_MCX, sym),
            Some(ExchangeSegment::McxComm)
        );
    }
    for sym in MCX_MAJOR_OPTION_UNDERLYINGS {
        assert!(is_mcx_major_option_underlying(sym));
        assert_eq!(
            commodity_option_segment(InstrumentClass::CommodityOption, CSV_EXCHANGE_MCX, sym),
            Some(ExchangeSegment::McxComm)
        );
    }
    for sym in FUTURES_ONLY_MCX_UNDERLYINGS {
        assert!(is_mcx_major_future_underlying(sym));
        assert!(!is_mcx_major_option_underlying(sym));
        assert_eq!(
            commodity_option_segment(InstrumentClass::CommodityOption, CSV_EXCHANGE_MCX, sym),
            None
        );
    }
    for bad in UNAUTHORIZED_MCX_UNDERLYINGS {
        assert_eq!(
            future_segment(InstrumentClass::CommodityFuture, CSV_EXCHANGE_MCX, bad),
            None
        );
        assert_eq!(
            commodity_option_segment(InstrumentClass::CommodityOption, CSV_EXCHANGE_MCX, bad),
            None
        );
    }

    let mut rows: Vec<MasterRow> = Vec::with_capacity(6_000);
    let mut spots: HashMap<String, i64> = HashMap::new();
    let mut next_id: u64 = 10_000;

    // Non-derivative spots (NSE indices, NSE equities, BSE SENSEX spot): skipped cleanly.
    rows.push(master_spot(
        13,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_INDEX,
        InstrumentClass::Index,
        "NIFTY",
    ));
    rows.push(master_spot(
        25,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_INDEX,
        InstrumentClass::Index,
        "BANKNIFTY",
    ));
    rows.push(master_spot(
        51,
        CSV_EXCHANGE_BSE,
        CSV_SEGMENT_INDEX,
        InstrumentClass::Index,
        "SENSEX",
    ));
    for (idx, stock) in (0_u64..).zip(["RELIANCE", "HDFCBANK", "TCS", "BAJAJ-AUTO"]) {
        rows.push(master_spot(
            1_000 + idx,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_EQUITY,
            InstrumentClass::Equity,
            stock,
        ));
    }

    // NSE index futures (4 * 3 = 12) + BSE SENSEX futures (1 * 3 = 3) -> 15 index futures.
    for idx_name in ["NIFTY", "BANKNIFTY", "FINNIFTY", "MIDCPNIFTY"] {
        for exp in [EXP_1, EXP_2, EXP_3] {
            rows.push(master_future(
                next_id,
                CSV_EXCHANGE_NSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::IndexFuture,
                idx_name,
                exp,
            ));
            next_id += 1;
        }
    }
    for exp in [EXP_1, EXP_2, EXP_3] {
        rows.push(master_future(
            next_id,
            CSV_EXCHANGE_BSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexFuture,
            "SENSEX",
            exp,
        ));
        next_id += 1;
    }

    // NSE stock futures (4 * 3 = 12).
    for stock in ["RELIANCE", "HDFCBANK", "TCS", "BAJAJ-AUTO"] {
        for exp in [EXP_1, EXP_2, EXP_3] {
            rows.push(master_future(
                next_id,
                CSV_EXCHANGE_NSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::StockFuture,
                stock,
                exp,
            ));
            next_id += 1;
        }
    }

    // NSE index options: NIFTY + BANKNIFTY, current + next expiry, 10 strikes each -> 40 current legs.
    for idx_name in ["NIFTY", "BANKNIFTY"] {
        for exp in [EXP_1, EXP_2] {
            for k in 0..10_i64 {
                for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                    rows.push(master_option(
                        next_id,
                        CSV_EXCHANGE_NSE,
                        CSV_SEGMENT_DERIVATIVE,
                        InstrumentClass::IndexOption,
                        idx_name,
                        exp,
                        24_000 + k * 50,
                        leg,
                    ));
                    next_id += 1;
                }
            }
        }
    }

    // NSE stock options: 4 stocks, current + next expiry, 60 strikes each -> 4 * 51 * 2 = 408 legs.
    for stock in ["RELIANCE", "HDFCBANK", "TCS", "BAJAJ-AUTO"] {
        spots.insert(stock.to_owned(), 200_000); // Rs 2,000.00
        for exp in [EXP_1, EXP_2] {
            for k in 0..60_i64 {
                let strike = 1_700 + k * 10;
                for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                    rows.push(master_option(
                        next_id,
                        CSV_EXCHANGE_NSE,
                        CSV_SEGMENT_DERIVATIVE,
                        InstrumentClass::StockOption,
                        stock,
                        exp,
                        strike,
                        leg,
                    ));
                    next_id += 1;
                }
            }
        }
    }

    // ALL 20 Major MCX Futures: 19 with 3 active expiries + GOLD with 7 active expiries
    // (7th expiry capped by MAX_EXPIRIES_PER_FUTURE_UNDERLYING = 6), plus 20 expired rows.
    let mut expected_mcx_fut_ids: Vec<u64> = Vec::new();
    let mut gold_7th_expiry_id = 0_u64;
    let mut expired_mcx_ids: Vec<u64> = Vec::new();
    for &sym in &MCX_MAJOR_FUTURE_UNDERLYINGS {
        let expired_id = next_id;
        next_id += 1;
        expired_mcx_ids.push(expired_id);
        rows.push(master_future(
            expired_id,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityFuture,
            sym,
            EXPIRED,
        ));

        let expiries: &[u32] = if sym == "GOLD" {
            &[EXP_1, EXP_2, EXP_3, EXP_4, EXP_5, EXP_6, EXP_7]
        } else {
            &[EXP_1, EXP_2, EXP_3]
        };
        for &exp in expiries {
            let id = next_id;
            next_id += 1;
            rows.push(master_future(
                id,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                InstrumentClass::CommodityFuture,
                sym,
                exp,
            ));
            if sym == "GOLD" && exp == EXP_7 {
                gold_7th_expiry_id = id;
            } else {
                expected_mcx_fut_ids.push(id);
            }
        }
    }
    expected_mcx_fut_ids.sort_unstable();
    assert_eq!(
        expected_mcx_fut_ids.len(),
        19 * 3 + MAX_EXPIRIES_PER_FUTURE_UNDERLYING
    );

    // ALL 10 Major MCX Option Chains: current + next expiry, 60 strikes each (CE + PE = 120 legs),
    // plus 10 expired MCX options. ATM ±25 = 51 strikes * 2 = 102 legs per underlying -> 1,020 total.
    let mut next_expiry_mcx_opt_ids: HashSet<u64> = HashSet::new();
    let mut current_expiry_mcx_opt_ids: HashSet<u64> = HashSet::new();
    for &sym in &MCX_MAJOR_OPTION_UNDERLYINGS {
        spots.insert(sym.to_owned(), 600_000); // Rs 6,000.00 (centred at strike index 30 of 0..60)
        let exp_opt_id = next_id;
        next_id += 1;
        expired_mcx_ids.push(exp_opt_id);
        rows.push(master_option(
            exp_opt_id,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityOption,
            sym,
            EXPIRED,
            6_000,
            MasterOptionLeg::Call,
        ));

        for exp in [EXP_1, EXP_2] {
            for k in 0..60_i64 {
                let strike = 3_000 + k * 100; // k = 30 -> 6,000 exact ATM
                for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                    let id = next_id;
                    next_id += 1;
                    rows.push(master_option(
                        id,
                        CSV_EXCHANGE_MCX,
                        CSV_SEGMENT_COMMODITY,
                        InstrumentClass::CommodityOption,
                        sym,
                        exp,
                        strike,
                        leg,
                    ));
                    if exp == EXP_1 {
                        current_expiry_mcx_opt_ids.insert(id);
                    } else {
                        next_expiry_mcx_opt_ids.insert(id);
                    }
                }
            }
        }
    }

    // Hostile unauthorized, futures-only-as-option, wrong-segment "D", and malformed MCX rows.
    let mut forbidden_ids: HashSet<u64> = HashSet::new();
    for bad in UNAUTHORIZED_MCX_UNDERLYINGS {
        let fut_id = next_id;
        next_id += 1;
        forbidden_ids.insert(fut_id);
        rows.push(master_future(
            fut_id,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityFuture,
            bad,
            EXP_1,
        ));
        let opt_id = next_id;
        next_id += 1;
        forbidden_ids.insert(opt_id);
        rows.push(master_option(
            opt_id,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityOption,
            bad,
            EXP_1,
            6_000,
            MasterOptionLeg::Call,
        ));
    }
    for fut_only in FUTURES_ONLY_MCX_UNDERLYINGS {
        let opt_id = next_id;
        next_id += 1;
        forbidden_ids.insert(opt_id);
        rows.push(master_option(
            opt_id,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityOption,
            fut_only,
            EXP_1,
            6_000,
            MasterOptionLeg::Put,
        ));
    }
    // Wrong CSV segment "D" instead of "M" on authorized MCX symbols -> strictly refused.
    let wrong_seg_fut = next_id;
    next_id += 1;
    forbidden_ids.insert(wrong_seg_fut);
    rows.push(master_future(
        wrong_seg_fut,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::CommodityFuture,
        "GOLD",
        EXP_1,
    ));
    let wrong_seg_opt = next_id;
    next_id += 1;
    forbidden_ids.insert(wrong_seg_opt);
    rows.push(master_option(
        wrong_seg_opt,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::CommodityOption,
        "CRUDEOIL",
        EXP_1,
        6_000,
        MasterOptionLeg::Call,
    ));
    // Unauthorized BSE options (BANKEX OPTIDX, SENSEX50 OPTIDX, BSE OPTSTK) -> strictly refused.
    for (cls, sym, strike) in [
        (InstrumentClass::IndexOption, "BANKEX", 55_000_i64),
        (InstrumentClass::IndexOption, "SENSEX50", 25_000_i64),
        (InstrumentClass::StockOption, "RELIANCE", 1_400_i64),
    ] {
        let bse_opt_id = next_id;
        next_id += 1;
        forbidden_ids.insert(bse_opt_id);
        rows.push(master_option(
            bse_opt_id,
            CSV_EXCHANGE_BSE,
            CSV_SEGMENT_DERIVATIVE,
            cls,
            sym,
            EXP_1,
            strike,
            MasterOptionLeg::Call,
        ));
    }
    // Control chars, zero id, zero expiry, invalid strike/leg.
    rows.push(master_future(
        next_id,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_COMMODITY,
        InstrumentClass::CommodityFuture,
        "GOLD\n",
        EXP_1,
    ));
    next_id += 1;
    rows.push(master_option(
        next_id,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_COMMODITY,
        InstrumentClass::CommodityOption,
        "CRUDEOIL\0",
        EXP_1,
        6_000,
        MasterOptionLeg::Call,
    ));
    next_id += 1;
    rows.push(master_future(
        0,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_COMMODITY,
        InstrumentClass::CommodityFuture,
        "GOLD",
        EXP_1,
    ));
    rows.push(master_option(
        0,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_COMMODITY,
        InstrumentClass::CommodityOption,
        "GOLD",
        EXP_1,
        6_000,
        MasterOptionLeg::Call,
    ));
    rows.push(master_future(
        next_id,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_COMMODITY,
        InstrumentClass::CommodityFuture,
        "SILVER",
        0,
    ));
    next_id += 1;
    rows.push(master_option(
        next_id,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_COMMODITY,
        InstrumentClass::CommodityOption,
        "SILVER",
        0,
        6_000,
        MasterOptionLeg::Put,
    ));
    next_id += 1;
    rows.push(master_option(
        next_id,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_COMMODITY,
        InstrumentClass::CommodityOption,
        "CRUDEOIL",
        EXP_1,
        0,
        MasterOptionLeg::Call,
    ));
    next_id += 1;
    rows.push(master_option(
        next_id,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_COMMODITY,
        InstrumentClass::CommodityOption,
        "CRUDEOIL",
        EXP_1,
        6_000,
        MasterOptionLeg::None,
    ));

    let sel = select_contract_universe(&rows, &spots, TODAY, MAX_TOTAL_SUBSCRIPTIONS);
    assert!(sel.instruments.len() <= MAX_TOTAL_SUBSCRIPTIONS);
    assert_eq!(sel.index_futures, 15);
    assert_eq!(sel.stock_futures, 12);
    assert_eq!(sel.commodity_futures, 63);
    assert_eq!(sel.index_options, 40);
    assert_eq!(sel.stock_options, 408);
    assert_eq!(sel.commodity_options, 1_020);
    assert_eq!(sel.atm_window_used, STOCK_OPTION_ATM_STRIKES_EACH_SIDE);
    assert_eq!(sel.atm_window_reason, "applied");
    assert_eq!(
        sel.commodity_atm_window_used,
        STOCK_OPTION_ATM_STRIKES_EACH_SIDE
    );
    assert_eq!(sel.commodity_atm_window_reason, "applied");
    assert_eq!(sel.commodity_option_underlyings, 10);
    assert_eq!(sel.commodity_underlyings_without_spot, 0);
    assert_eq!(sel.dropped_for_capacity, 1, "GOLD 7th expiry dropped");
    assert_eq!(sel.refused_expired, 30, "20 MCX futures + 10 MCX options");
    assert_eq!(sel.refused_unknown_segment, 25);
    assert_eq!(sel.refused_no_underlying, 2);
    assert_eq!(sel.refused_zero_id, 2);
    assert_eq!(sel.refused_no_expiry, 2);
    assert_eq!(sel.refused_no_strike, 2);
    assert_eq!(sel.mcx_futcom_security_ids, expected_mcx_fut_ids);
    assert_eq!(sel.instruments.len(), 15 + 12 + 63 + 40 + 408 + 1_020);

    let selected_set: HashSet<(u64, ExchangeSegment)> = sel
        .instruments
        .iter()
        .map(|i| (i.security_id, i.segment))
        .collect();
    assert!(!selected_set.contains(&(gold_7th_expiry_id, ExchangeSegment::McxComm)));
    for &id in &expired_mcx_ids {
        assert!(!selected_set.contains(&(id, ExchangeSegment::McxComm)));
    }
    for &id in &next_expiry_mcx_opt_ids {
        assert!(
            !selected_set.contains(&(id, ExchangeSegment::McxComm)),
            "next-month MCX OPTFUT {id} must never be selected"
        );
    }
    for &id in &forbidden_ids {
        assert!(!selected_set.contains(&(id, ExchangeSegment::McxComm)));
        assert!(!selected_set.contains(&(id, ExchangeSegment::BseFno)));
        assert!(!selected_set.contains(&(id, ExchangeSegment::NseFno)));
    }
    let mcx_opts_picked = sel
        .instruments
        .iter()
        .filter(|i| {
            i.segment == ExchangeSegment::McxComm
                && current_expiry_mcx_opt_ids.contains(&i.security_id)
        })
        .count();
    assert_eq!(mcx_opts_picked, 1_020);

    // Order independence: reversing the master rows produces an identical selection.
    let mut reversed = rows.clone();
    reversed.reverse();
    let sel_rev = select_contract_universe(&reversed, &spots, TODAY, MAX_TOTAL_SUBSCRIPTIONS);
    assert_eq!(sel_rev.instruments, sel.instruments);
    assert_eq!(sel_rev.commodity_futures, sel.commodity_futures);
    assert_eq!(sel_rev.commodity_options, sel.commodity_options);
    assert_eq!(sel_rev.mcx_futcom_security_ids, sel.mcx_futcom_security_ids);

    // Front-month & active FUTCOM helpers cover all 20 majors and exclude live OPTFUT collisions.
    let clean_rows: Vec<MasterRow> = rows
        .into_iter()
        .filter(|r| !(r.exch_id == CSV_EXCHANGE_MCX && r.segment == CSV_SEGMENT_DERIVATIVE))
        .collect();
    let mut artifact = contract_rows_from_master(&clean_rows);
    let front_map = mcx_front_month_futcom_ids(&artifact, TODAY);
    assert_eq!(front_map.len(), 20);
    for sym in MCX_MAJOR_FUTURE_UNDERLYINGS {
        assert!(
            front_map.contains_key(sym),
            "missing front-month FUTCOM for {sym}"
        );
    }
    let active_futs = mcx_active_futcom_ids(&artifact, TODAY);
    assert_eq!(
        active_futs.len(),
        64,
        "63 + GOLD 7th expiry = 64 active FUTCOMs"
    );

    // If a live OPTFUT collides with a FUTCOM security_id, both helpers exclude it fail-closed.
    let gold_front_id = front_map["GOLD"];
    artifact.push(contract_option(
        gold_front_id,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_OPTFUT,
        "GOLD",
        EXP_1,
        7_500_000,
        "CE",
        100,
    ));
    let front_after = mcx_front_month_futcom_ids(&artifact, TODAY);
    assert_ne!(front_after["GOLD"], gold_front_id);
    assert!(!mcx_active_futcom_ids(&artifact, TODAY).contains(&gold_front_id));
}

#[test]
fn test_wave47_capacity_saturation_shrinks_tier4_mcx_optfut_first_preserving_nse_and_futures() {
    const TODAY: u32 = 2026_1215;
    const EXP_1: u32 = 2026_1229;
    const EXP_2: u32 = 2027_0128;
    const EXP_3: u32 = 2027_0225;

    let mut rows: Vec<MasterRow> = Vec::with_capacity(26_000);
    let mut spots: HashMap<String, i64> = HashMap::with_capacity(240);
    let mut next_id: u64 = 1;

    let mut idx_fut_keys: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    let mut stk_fut_keys: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    let mut mcx_fut_keys: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    let mut idx_opt_keys: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    let mut stk_opt_keys: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    let mut mcx_opt_keys: HashSet<(u64, ExchangeSegment)> = HashSet::new();

    // Tier 0: 4 NSE index futures * 3 + 1 BSE SENSEX * 3 = 15.
    for idx_name in ["NIFTY", "BANKNIFTY", "FINNIFTY", "MIDCPNIFTY"] {
        for exp in [EXP_1, EXP_2, EXP_3] {
            rows.push(master_future(
                next_id,
                CSV_EXCHANGE_NSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::IndexFuture,
                idx_name,
                exp,
            ));
            idx_fut_keys.insert((next_id, ExchangeSegment::NseFno));
            next_id += 1;
        }
    }
    for exp in [EXP_1, EXP_2, EXP_3] {
        rows.push(master_future(
            next_id,
            CSV_EXCHANGE_BSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexFuture,
            "SENSEX",
            exp,
        ));
        idx_fut_keys.insert((next_id, ExchangeSegment::BseFno));
        next_id += 1;
    }

    // Tier 1a: 70 NSE stock futures * 3 = 210.
    for s in 0..70_u32 {
        let sym = format!("FUTSTK{s:03}");
        for exp in [EXP_1, EXP_2, EXP_3] {
            rows.push(master_future(
                next_id,
                CSV_EXCHANGE_NSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::StockFuture,
                &sym,
                exp,
            ));
            stk_fut_keys.insert((next_id, ExchangeSegment::NseFno));
            next_id += 1;
        }
    }

    // Tier 1b: All 20 MCX major futures * 3 = 60.
    for sym in MCX_MAJOR_FUTURE_UNDERLYINGS {
        for exp in [EXP_1, EXP_2, EXP_3] {
            rows.push(master_future(
                next_id,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                InstrumentClass::CommodityFuture,
                sym,
                exp,
            ));
            mcx_fut_keys.insert((next_id, ExchangeSegment::McxComm));
            next_id += 1;
        }
    }

    // Tier 2: NIFTY (250 strikes * 2 = 500) + BANKNIFTY (250 strikes * 2 = 500) = 1,000.
    for idx_name in ["NIFTY", "BANKNIFTY"] {
        for k in 0..250_i64 {
            for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                rows.push(master_option(
                    next_id,
                    CSV_EXCHANGE_NSE,
                    CSV_SEGMENT_DERIVATIVE,
                    InstrumentClass::IndexOption,
                    idx_name,
                    EXP_1,
                    20_000 + k * 50,
                    leg,
                ));
                idx_opt_keys.insert((next_id, ExchangeSegment::NseFno));
                next_id += 1;
            }
        }
    }

    // Tier 3: 220 NSE stock option chains * 51 strikes * 2 = 22,440 legs.
    for s in 0..220_u32 {
        let sym = format!("OPTSTK{s:03}");
        spots.insert(sym.clone(), 100_000); // Rs 1,000.00 -> strike index 25 of 0..51
        for k in 0..51_i64 {
            for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                rows.push(master_option(
                    next_id,
                    CSV_EXCHANGE_NSE,
                    CSV_SEGMENT_DERIVATIVE,
                    InstrumentClass::StockOption,
                    &sym,
                    EXP_1,
                    750 + k * 10,
                    leg,
                ));
                stk_opt_keys.insert((next_id, ExchangeSegment::NseFno));
                next_id += 1;
            }
        }
    }

    // Tier 4: All 10 MCX major option chains * 60 strikes * 2 = 1,200 listed (1,020 at ±25).
    for sym in MCX_MAJOR_OPTION_UNDERLYINGS {
        spots.insert(sym.to_owned(), 600_000);
        for k in 0..60_i64 {
            for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                rows.push(master_option(
                    next_id,
                    CSV_EXCHANGE_MCX,
                    CSV_SEGMENT_COMMODITY,
                    InstrumentClass::CommodityOption,
                    sym,
                    EXP_1,
                    3_000 + k * 100,
                    leg,
                ));
                mcx_opt_keys.insert((next_id, ExchangeSegment::McxComm));
                next_id += 1;
            }
        }
    }

    // Tiers 0..3 subtotal: 15 + 210 + 60 + 1,000 + 22,440 = 23,725.
    const SUBTOTAL_TIERS_0_TO_3: usize = 23_725;

    // 1. Full 25,000 cap: everything fits (24,745 <= 25,000).
    let sel_full = select_contract_universe(&rows, &spots, TODAY, MAX_TOTAL_SUBSCRIPTIONS);
    assert_eq!(sel_full.instruments.len(), SUBTOTAL_TIERS_0_TO_3 + 1_020);
    assert!(sel_full.instruments.len() <= MAX_TOTAL_SUBSCRIPTIONS);
    assert_eq!(sel_full.atm_window_used, 25);
    assert_eq!(sel_full.commodity_atm_window_used, 25);
    assert_eq!(sel_full.commodity_options, 1_020);
    assert_eq!(sel_full.dropped_for_capacity, 0);

    // Verify strict priority tier ordering in `sel_full.instruments`:
    // Tier 0 (idx fut) < Tier 1 (stk fut, mcx fut) < Tier 2 (idx opt) < Tier 3 (stk opt) < Tier 4 (mcx opt).
    let tier_of = |inst: &SubscribeInstrument| -> u8 {
        let key = (inst.security_id, inst.segment);
        if idx_fut_keys.contains(&key) {
            0
        } else if stk_fut_keys.contains(&key) || mcx_fut_keys.contains(&key) {
            1
        } else if idx_opt_keys.contains(&key) {
            2
        } else if stk_opt_keys.contains(&key) {
            3
        } else if mcx_opt_keys.contains(&key) {
            4
        } else {
            panic!("unexpected instrument {inst:?}");
        }
    };
    let tiers: Vec<u8> = sel_full.instruments.iter().map(tier_of).collect();
    assert!(
        tiers.windows(2).all(|w| w[0] <= w[1]),
        "instruments must be strictly non-decreasing in priority tier"
    );

    // 2. Tight cap (24,100 -> 375 slots left for Tier 4): MCX OPTFUT shrinks to ±8 (340 legs)
    //    while 100% of NSE ±25 stock options, index options, and ALL NSE/BSE/MCX futures survive!
    let sel_shrink = select_contract_universe(&rows, &spots, TODAY, 24_100);
    assert!(sel_shrink.instruments.len() <= 24_100);
    assert_eq!(sel_shrink.index_futures, 15);
    assert_eq!(sel_shrink.stock_futures, 210);
    assert_eq!(sel_shrink.commodity_futures, 60);
    assert_eq!(sel_shrink.index_options, 1_000);
    assert_eq!(sel_shrink.stock_options, 22_440);
    assert_eq!(sel_shrink.atm_window_used, 25);
    assert_eq!(sel_shrink.atm_window_reason, "applied");
    assert_eq!(sel_shrink.commodity_atm_window_used, 8);
    assert_eq!(sel_shrink.commodity_atm_window_reason, "applied");
    assert_eq!(sel_shrink.commodity_options, 340);

    // 3. Exact ATM-only cap for Tier 4 (23,745 -> 20 slots left): commodity_atm_window_used == 0 ("applied").
    let sel_atm_only = select_contract_universe(&rows, &spots, TODAY, SUBTOTAL_TIERS_0_TO_3 + 20);
    assert_eq!(sel_atm_only.stock_options, 22_440);
    assert_eq!(sel_atm_only.atm_window_used, 25);
    assert_eq!(sel_atm_only.commodity_atm_window_used, 0);
    assert_eq!(sel_atm_only.commodity_atm_window_reason, "applied");
    assert_eq!(sel_atm_only.commodity_options, 20);

    // 4. Below Tier 4 ATM minimum (23,735 -> 10 slots left): Tier 4 yields to "no_room" (0 legs),
    //    preserving 100% of NSE ±25 stock options, index options, and ALL futures!
    let sel_mcx_no_room =
        select_contract_universe(&rows, &spots, TODAY, SUBTOTAL_TIERS_0_TO_3 + 10);
    assert_eq!(sel_mcx_no_room.index_futures, 15);
    assert_eq!(sel_mcx_no_room.stock_futures, 210);
    assert_eq!(sel_mcx_no_room.commodity_futures, 60);
    assert_eq!(sel_mcx_no_room.index_options, 1_000);
    assert_eq!(sel_mcx_no_room.stock_options, 22_440);
    assert_eq!(sel_mcx_no_room.atm_window_used, 25);
    assert_eq!(sel_mcx_no_room.commodity_atm_window_used, 0);
    assert_eq!(sel_mcx_no_room.commodity_atm_window_reason, "no_room");
    assert_eq!(sel_mcx_no_room.commodity_options, 0);

    // 5a. Below Tier 3 full ±25 with only 10 slots left after Tier 3 ±24 (22,855 = 1,285 + 21,560 + 10):
    //     Tier 3 shrinks to ±24 (21,560), Tier 4 yields to "no_room" (0 legs), and 100% of Tier 0/1
    //     futures (NSE + BSE SENSEX + all 20 MCX) and Tier 2 index options survive!
    let sel_deep_no_room = select_contract_universe(&rows, &spots, TODAY, 22_855);
    assert!(sel_deep_no_room.instruments.len() <= 22_855);
    assert_eq!(sel_deep_no_room.index_futures, 15);
    assert_eq!(sel_deep_no_room.stock_futures, 210);
    assert_eq!(sel_deep_no_room.commodity_futures, 60);
    assert_eq!(sel_deep_no_room.index_options, 1_000);
    assert_eq!(sel_deep_no_room.atm_window_used, 24);
    assert_eq!(sel_deep_no_room.stock_options, 220 * 49 * 2);
    assert_eq!(sel_deep_no_room.commodity_atm_window_used, 0);
    assert_eq!(sel_deep_no_room.commodity_options, 0);
    assert_eq!(sel_deep_no_room.commodity_atm_window_reason, "no_room");

    // 5b. Below Tier 3 full ±25 with 155 leftover slots after Tier 3 ±24 (23,000 = 1,285 + 21,560 + 155):
    //     Tier 3 takes ±24 and Tier 4 opportunistically reclaims the leftover 155 slots at ±3 (140 legs).
    let sel_deep_reclaim = select_contract_universe(&rows, &spots, TODAY, 23_000);
    assert_eq!(sel_deep_reclaim.instruments.len(), 1_285 + 21_560 + 140);
    assert!(sel_deep_reclaim.instruments.len() <= 23_000);
    assert_eq!(sel_deep_reclaim.index_futures, 15);
    assert_eq!(sel_deep_reclaim.stock_futures, 210);
    assert_eq!(sel_deep_reclaim.commodity_futures, 60);
    assert_eq!(sel_deep_reclaim.index_options, 1_000);
    assert_eq!(sel_deep_reclaim.atm_window_used, 24);
    assert_eq!(sel_deep_reclaim.stock_options, 220 * 49 * 2);
    assert_eq!(sel_deep_reclaim.commodity_atm_window_used, 3);
    assert_eq!(sel_deep_reclaim.commodity_options, 140);
    assert_eq!(sel_deep_reclaim.commodity_atm_window_reason, "applied");
}

#[test]
fn test_wave47_cold_boot_no_mcx_spot_then_front_month_futcom_spot_attaches_optfut() {
    const TODAY: u32 = 2026_1215;
    const EXP_1: u32 = 2026_1229;
    const EXP_2: u32 = 2027_0128;

    let mut rows: Vec<MasterRow> = Vec::new();
    let mut next_id: u64 = 50_000;

    // NSE + BSE index options (NIFTY, BANKNIFTY, SENSEX so missing_index_chains is empty)
    // + 2 NSE stock option chains.
    for idx_name in ["NIFTY", "BANKNIFTY"] {
        for k in 0..4_i64 {
            for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                rows.push(master_option(
                    next_id,
                    CSV_EXCHANGE_NSE,
                    CSV_SEGMENT_DERIVATIVE,
                    InstrumentClass::IndexOption,
                    idx_name,
                    EXP_1,
                    24_000 + k * 50,
                    leg,
                ));
                next_id += 1;
            }
        }
    }
    for k in 0..4_i64 {
        for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
            rows.push(master_option(
                next_id,
                CSV_EXCHANGE_BSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::IndexOption,
                "SENSEX",
                EXP_1,
                79_900 + k * 100,
                leg,
            ));
            next_id += 1;
        }
    }
    for stock in ["RELIANCE", "TCS"] {
        for k in 0..60_i64 {
            for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                rows.push(master_option(
                    next_id,
                    CSV_EXCHANGE_NSE,
                    CSV_SEGMENT_DERIVATIVE,
                    InstrumentClass::StockOption,
                    stock,
                    EXP_1,
                    1_700 + k * 10,
                    leg,
                ));
                next_id += 1;
            }
        }
    }

    // All 20 MCX futures (front + next month) and all 10 MCX option chains (60 strikes).
    for sym in MCX_MAJOR_FUTURE_UNDERLYINGS {
        for exp in [EXP_1, EXP_2] {
            rows.push(master_future(
                next_id,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                InstrumentClass::CommodityFuture,
                sym,
                exp,
            ));
            next_id += 1;
        }
    }
    for sym in MCX_MAJOR_OPTION_UNDERLYINGS {
        for k in 0..60_i64 {
            for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                rows.push(master_option(
                    next_id,
                    CSV_EXCHANGE_MCX,
                    CSV_SEGMENT_COMMODITY,
                    InstrumentClass::CommodityOption,
                    sym,
                    EXP_1,
                    3_000 + k * 100,
                    leg,
                ));
                next_id += 1;
            }
        }
    }

    let artifact = contract_rows_from_master(&rows);
    let front_ids = mcx_front_month_futcom_ids(&artifact, TODAY);
    assert_eq!(front_ids.len(), 20);

    // Phase 1: Cold boot — NSE stocks and BSE SENSEX have spot, MCX futures have NOT ticked yet.
    let mut spots = HashMap::from([
        ("RELIANCE".to_owned(), 200_000_i64),
        ("TCS".to_owned(), 200_000_i64),
        ("SENSEX".to_owned(), 8_000_000_i64),
    ]);
    let cold = select_contract_universe(&rows, &spots, TODAY, MAX_TOTAL_SUBSCRIPTIONS);
    assert_eq!(
        cold.commodity_futures, 40,
        "all 20 MCX FUTCOMs stay subscribed"
    );
    assert_eq!(cold.mcx_futcom_security_ids.len(), 40);
    assert_eq!(cold.commodity_option_underlyings, 10);
    assert_eq!(cold.commodity_underlyings_without_spot, 10);
    assert_eq!(cold.commodity_options, 0);
    assert_eq!(cold.commodity_atm_window_used, 0);
    assert_eq!(cold.commodity_atm_window_reason, "no_ladders");
    // NSE stock option quorum and failure verdict are 100% UNAFFECTED by cold MCX boot!
    assert_eq!(cold.stock_option_underlyings, 2);
    assert_eq!(cold.underlyings_without_spot, 0);
    assert!(!stock_options_are_pending(&cold));
    assert_eq!(cold.stock_options, 2 * 51 * 2);
    assert_eq!(cold.atm_window_used, 25);
    assert!(contract_verdict_reasons(&cold).is_empty());

    // Phase 2: 4 of 10 front-month MCX FUTCOM ticks arrive in SpotPriceStore.
    let day = ymd(2026, 12, 15);
    let (ist_day, day_start) = ist_day_and_start_u32(day);
    let exch_secs = day_start + 9 * 3_600 + 5;
    let recv_utc_ns = (i64::from(exch_secs) - i64::from(IST_UTC_OFFSET_SECONDS)) * NANOS_PER_SEC;
    let store = SpotPriceStore::for_trading_day(ist_day);
    for &sym in &MCX_MAJOR_OPTION_UNDERLYINGS[..4] {
        let fut_id = front_ids[sym];
        assert_eq!(
            store.record(
                fut_id,
                ExchangeSegment::McxComm,
                6_000.0,
                exch_secs,
                recv_utc_ns
            ),
            RecordOutcome::Stored
        );
    }
    let snap_partial = store.snapshot_prices();
    for sym in MCX_MAJOR_OPTION_UNDERLYINGS {
        let fut_id = front_ids[sym];
        if let Some(&paise) = snap_partial.get(&(fut_id, EXCHANGE_SEGMENT_MCX_COMM)) {
            spots.insert(sym.to_owned(), paise);
        }
    }
    let partial = select_contract_universe(&rows, &spots, TODAY, MAX_TOTAL_SUBSCRIPTIONS);
    assert_eq!(partial.commodity_futures, 40);
    assert_eq!(partial.commodity_options, 4 * 51 * 2);
    assert_eq!(partial.commodity_atm_window_used, 25);
    assert_eq!(partial.commodity_atm_window_reason, "applied");
    assert_eq!(partial.commodity_underlyings_without_spot, 6);

    // Phase 3: Remaining 6 front-month MCX FUTCOM ticks arrive -> full 10 chains attach ATM ±25.
    for &sym in &MCX_MAJOR_OPTION_UNDERLYINGS[4..] {
        let fut_id = front_ids[sym];
        assert_eq!(
            store.record(
                fut_id,
                ExchangeSegment::McxComm,
                6_000.0,
                exch_secs + 1,
                recv_utc_ns
            ),
            RecordOutcome::Stored
        );
    }
    let snap_full = store.snapshot_prices();
    for &sym in &MCX_MAJOR_OPTION_UNDERLYINGS {
        let fut_id = front_ids[sym];
        let paise = snap_full[&(fut_id, EXCHANGE_SEGMENT_MCX_COMM)];
        spots.insert(sym.to_owned(), paise);
    }
    let mut warm = select_contract_universe(&rows, &spots, TODAY, MAX_TOTAL_SUBSCRIPTIONS);
    assert_eq!(warm.commodity_futures, 40);
    assert_eq!(warm.commodity_options, 1_020);
    assert_eq!(warm.commodity_atm_window_used, 25);
    assert_eq!(warm.commodity_atm_window_reason, "applied");
    assert_eq!(warm.commodity_underlyings_without_spot, 0);
    let scope = enforce_subscribe_expiry_scope(&mut warm, &artifact, TODAY);
    assert!(
        scope.refused.is_empty(),
        "warm MCX selection must pass Layer-1 scope check: {scope:?}"
    );
}

#[test]
fn test_wave47_composite_key_isolation_identical_security_id_across_nse_fno_bse_fno_and_mcx_comm() {
    const TODAY: u32 = 2026_1215;
    const EXPIRY: u32 = 2026_1229;
    const SHARED_FUT_ID: u64 = 55_555;
    const SHARED_OPT_ID: u64 = 55_556;

    // 1. Selector keeps identical security_ids distinct across NSE_FNO, BSE_FNO, and MCX_COMM.
    let rows = vec![
        master_future(
            SHARED_FUT_ID,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexFuture,
            "NIFTY",
            EXPIRY,
        ),
        master_future(
            SHARED_FUT_ID,
            CSV_EXCHANGE_BSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexFuture,
            "SENSEX",
            EXPIRY,
        ),
        master_future(
            SHARED_FUT_ID,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityFuture,
            "CRUDEOIL",
            EXPIRY,
        ),
        // Same option security_id across NIFTY (NSE_FNO) and CRUDEOIL (MCX_COMM), 2 strikes * 2 legs.
        master_option(
            SHARED_OPT_ID,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexOption,
            "NIFTY",
            EXPIRY,
            24_500,
            MasterOptionLeg::Call,
        ),
        master_option(
            SHARED_OPT_ID + 1,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexOption,
            "NIFTY",
            EXPIRY,
            24_500,
            MasterOptionLeg::Put,
        ),
        master_option(
            SHARED_OPT_ID + 2,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexOption,
            "NIFTY",
            EXPIRY,
            24_550,
            MasterOptionLeg::Call,
        ),
        master_option(
            SHARED_OPT_ID + 3,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexOption,
            "NIFTY",
            EXPIRY,
            24_550,
            MasterOptionLeg::Put,
        ),
        master_option(
            SHARED_OPT_ID,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityOption,
            "CRUDEOIL",
            EXPIRY,
            6_000,
            MasterOptionLeg::Call,
        ),
        master_option(
            SHARED_OPT_ID + 1,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityOption,
            "CRUDEOIL",
            EXPIRY,
            6_000,
            MasterOptionLeg::Put,
        ),
        master_option(
            SHARED_OPT_ID + 2,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityOption,
            "CRUDEOIL",
            EXPIRY,
            6_050,
            MasterOptionLeg::Call,
        ),
        master_option(
            SHARED_OPT_ID + 3,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityOption,
            "CRUDEOIL",
            EXPIRY,
            6_050,
            MasterOptionLeg::Put,
        ),
    ];
    let spots = HashMap::from([("CRUDEOIL".to_owned(), 600_000_i64)]);
    let sel = select_contract_universe(&rows, &spots, TODAY, MAX_TOTAL_SUBSCRIPTIONS);
    assert_eq!(sel.deduped, 0);
    assert_eq!(sel.index_futures, 2);
    assert_eq!(sel.commodity_futures, 1);
    assert_eq!(sel.index_options, 4);
    assert_eq!(sel.commodity_options, 4);
    assert!(
        sel.instruments
            .contains(&sub(SHARED_FUT_ID, ExchangeSegment::NseFno))
    );
    assert!(
        sel.instruments
            .contains(&sub(SHARED_FUT_ID, ExchangeSegment::BseFno))
    );
    assert!(
        sel.instruments
            .contains(&sub(SHARED_FUT_ID, ExchangeSegment::McxComm))
    );
    assert!(
        sel.instruments
            .contains(&sub(SHARED_OPT_ID, ExchangeSegment::NseFno))
    );
    assert!(
        sel.instruments
            .contains(&sub(SHARED_OPT_ID, ExchangeSegment::McxComm))
    );

    // 2. Candle label maps keep identical security_ids strictly distinct per segment.
    let artifact = contract_rows_from_master(&rows);
    let fut_labels = future_labels_from(&artifact, TODAY);
    let opt_labels = option_labels_from(&artifact, TODAY);
    let shared_fut_i64 = i64::try_from(SHARED_FUT_ID).expect("fits i64");
    let shared_opt_i64 = i64::try_from(SHARED_OPT_ID).expect("fits i64");
    assert_eq!(
        fut_labels.get(&(shared_fut_i64, "NSE_FNO")).map(|s| &**s),
        Some("NIFTY-29Dec2026-FUT")
    );
    assert_eq!(
        fut_labels.get(&(shared_fut_i64, "BSE_FNO")).map(|s| &**s),
        Some("SENSEX-29Dec2026-FUT")
    );
    assert_eq!(
        fut_labels.get(&(shared_fut_i64, "MCX_COMM")).map(|s| &**s),
        Some("CRUDEOIL-29Dec2026-FUT")
    );
    assert_eq!(
        opt_labels.get(&(shared_opt_i64, "NSE_FNO")).map(|s| &**s),
        Some("NIFTY-29Dec2026-24500-CE")
    );
    assert_eq!(
        opt_labels.get(&(shared_opt_i64, "MCX_COMM")).map(|s| &**s),
        Some("CRUDEOIL-29Dec2026-6000-CE")
    );

    // 3. ContractClockBook keeps distinct NSE (15:45), BSE SENSEX (15:45), and MCX (23:55 winter)
    //    clocks under identical security_ids.
    let book = ContractClockBook::new();
    assert!(book.publish(&artifact, TODAY, SessionKind::Regular));
    let mid = ist_midnight_secs(TODAY).expect("valid midnight");
    let day_num = mid.div_euclid(SECS_PER_DAY_I64);
    let nse_clk = book
        .clock((SHARED_FUT_ID, ExchangeSegment::NseFno), day_num)
        .expect("NSE clock");
    let bse_clk = book
        .clock((SHARED_FUT_ID, ExchangeSegment::BseFno), day_num)
        .expect("BSE SENSEX clock");
    let mcx_clk = book
        .clock((SHARED_FUT_ID, ExchangeSegment::McxComm), day_num)
        .expect("MCX clock");
    assert_eq!(nse_clk.close_today_ist_secs, mid + 15 * 3_600 + 45 * 60);
    assert_eq!(bse_clk.close_today_ist_secs, mid + 15 * 3_600 + 45 * 60);
    assert_eq!(mcx_clk.close_today_ist_secs, mid + 23 * 3_600 + 55 * 60);

    // 4. SpotPriceStore isolates identical security_id across segments.
    let (ist_day, day_start) = ist_day_and_start_u32(ymd(2026, 12, 15));
    let exch = day_start + 10 * 3_600;
    let rx_utc = (i64::from(exch) - i64::from(IST_UTC_OFFSET_SECONDS)) * NANOS_PER_SEC;
    let store = SpotPriceStore::for_trading_day(ist_day);
    assert_eq!(
        store.record(
            SHARED_FUT_ID,
            ExchangeSegment::NseEquity,
            1_300.0,
            exch,
            rx_utc
        ),
        RecordOutcome::Stored
    );
    assert_eq!(
        store.record(
            SHARED_FUT_ID,
            ExchangeSegment::McxComm,
            6_125.5,
            exch,
            rx_utc
        ),
        RecordOutcome::Stored
    );
    assert_eq!(
        store.latest_paise(SHARED_FUT_ID, ExchangeSegment::NseEquity),
        Some(130_000)
    );
    assert_eq!(
        store.latest_paise(SHARED_FUT_ID, ExchangeSegment::McxComm),
        Some(612_550)
    );

    // 5. Option chain layout isolates identical option security_id across NSE_FNO, BSE_FNO (SENSEX),
    //    and MCX_COMM, assigns MCX front-month FUTCOM owner, ignores futures with unplaced == 0,
    //    and refuses unauthorized BSE options (BANKEX).
    const { assert!(holds_options(EXCHANGE_SEGMENT_NSE_FNO)) };
    const { assert!(holds_options(EXCHANGE_SEGMENT_MCX_COMM)) };
    const { assert!(holds_options(EXCHANGE_SEGMENT_BSE_FNO)) };
    const { assert!(!holds_options(EXCHANGE_SEGMENT_BSE_EQ)) };

    let today_date = ymd(2026, 12, 15);
    let mut facts_rows = artifact.clone();
    facts_rows.push(contract_option(
        SHARED_OPT_ID,
        CSV_EXCHANGE_BSE,
        CSV_INSTRUMENT_OPTIDX,
        "SENSEX",
        EXPIRY,
        8_000_000,
        "CE",
        20,
    ));
    facts_rows.push(contract_option(
        77_001,
        CSV_EXCHANGE_BSE,
        CSV_INSTRUMENT_OPTIDX,
        "BANKEX",
        EXPIRY,
        5_500_000,
        "CE",
        30,
    ));
    let facts = build_contract_facts(&facts_rows, today_date, &base_calendar(), &[]);
    let mcx_day = McxContractsDay::from_rows(&artifact, today_date);
    let watched = [
        (SHARED_OPT_ID, EXCHANGE_SEGMENT_NSE_FNO),
        (SHARED_OPT_ID, EXCHANGE_SEGMENT_BSE_FNO), // authorized BSE SENSEX option
        (SHARED_OPT_ID, EXCHANGE_SEGMENT_MCX_COMM),
        (SHARED_FUT_ID, EXCHANGE_SEGMENT_MCX_COMM), // known MCX FUTCOM -> never unplaced
        (SHARED_FUT_ID, EXCHANGE_SEGMENT_BSE_FNO),  // known BSE SENSEX future -> never unplaced
        (77_001, EXCHANGE_SEGMENT_BSE_FNO),         // unauthorized BSE BANKEX option -> refused
    ];
    let layout = build_layout_with_mcx(&facts, Some(&mcx_day), &watched, |k| {
        if k.1 == EXCHANGE_SEGMENT_BSE_FNO {
            Some((51, EXCHANGE_SEGMENT_IDX_I))
        } else {
            Some((13, EXCHANGE_SEGMENT_IDX_I))
        }
    });
    assert_eq!(layout.unplaced, 0);
    assert_eq!(layout.groups.len(), 3);
    let nse_g = layout
        .groups
        .iter()
        .find(|g| g.option_segment == EXCHANGE_SEGMENT_NSE_FNO)
        .expect("NSE NIFTY group");
    let bse_g = layout
        .groups
        .iter()
        .find(|g| g.option_segment == EXCHANGE_SEGMENT_BSE_FNO)
        .expect("BSE SENSEX group");
    let mcx_g = layout
        .groups
        .iter()
        .find(|g| g.option_segment == EXCHANGE_SEGMENT_MCX_COMM)
        .expect("MCX CRUDEOIL group");
    assert_eq!(&*nse_g.underlying, "NIFTY");
    assert_eq!(nse_g.underlying_key, Some((13, EXCHANGE_SEGMENT_IDX_I)));
    assert_eq!(&*bse_g.underlying, "SENSEX");
    assert_eq!(bse_g.underlying_key, Some((51, EXCHANGE_SEGMENT_IDX_I)));
    assert_eq!(&*mcx_g.underlying, "CRUDEOIL");
    assert_eq!(
        mcx_g.underlying_key,
        Some((SHARED_FUT_ID, EXCHANGE_SEGMENT_MCX_COMM))
    );
    assert!(
        layout.groups.iter().all(|g| &*g.underlying != "BANKEX"),
        "unauthorized BSE BANKEX option must never enter layout groups"
    );
}

// ---------------------------------------------------------------------------
// 3. Black-76 Greeks Mathematical Invariants & MCX vs NSE Divergence
// ---------------------------------------------------------------------------

#[test]
fn test_wave47_black76_put_call_parity_iv_round_trip_and_finite_difference_greeks() {
    let cases = [
        // (F, K, T_years, r_cont, vol)
        (6_000.0_f64, 6_000.0_f64, 30.0 / DAYS_PER_YEAR, 0.065, 0.35), // ATM CRUDEOIL
        (75_000.0, 72_000.0, 15.0 / DAYS_PER_YEAR, 0.07, 0.18),        // ITM call GOLD
        (75_000.0, 79_000.0, 45.0 / DAYS_PER_YEAR, 0.07, 0.22),        // OTM call GOLD
        (95_000.0, 95_000.0, 7.0 / DAYS_PER_YEAR, 0.0, 0.28),          // r=0 ATM SILVER
        (220.0, 260.0, 10.0 / DAYS_PER_YEAR, 0.06, 0.60),              // OTM NATURALGAS
        (850.0, 800.0, 20.0 / DAYS_PER_YEAR, 0.08, 0.30),              // ITM COPPER
        (280.0, 280.0, 1.0 / DAYS_PER_YEAR, 0.065, 0.40),              // 1 DTE ZINC
        (6_000.0, 3_500.0, 60.0 / DAYS_PER_YEAR, 0.07, 0.30),          // Deep ITM
        (6_000.0, 9_500.0, 60.0 / DAYS_PER_YEAR, 0.07, 0.30),          // Deep OTM
        (6_000.0, 6_000.0, 180.0 / DAYS_PER_YEAR, 0.10, 0.85),         // Long dated high vol
    ];

    for (f, k, t, r, vol) in cases {
        let call = black76_price(f, k, t, r, vol, ChainOptionLeg::Ce).expect("call price");
        let put = black76_price(f, k, t, r, vol, ChainOptionLeg::Pe).expect("put price");
        let disc = (-r * t).exp();

        // Put-call parity: C - P == e^{-rT}(F - K).
        let parity_err = ((call - put) - disc * (f - k)).abs();
        assert!(
            parity_err <= 1.0e-9 * f.max(k),
            "put-call parity violated: F={f} K={k} T={t} err={parity_err}"
        );
        if (f - k).abs() <= 1.0e-12 {
            assert!((call - put).abs() <= 1.0e-11, "ATM C={call} != P={put}");
        }

        let g_call = black76_greeks(f, k, t, r, vol, ChainOptionLeg::Ce).expect("call greeks");
        let g_put = black76_greeks(f, k, t, r, vol, ChainOptionLeg::Pe).expect("put greeks");

        // Analytical parity relations.
        assert!(((g_call.delta - g_put.delta) - disc).abs() <= 1.0e-12);
        assert!((g_call.gamma - g_put.gamma).abs() <= 1.0e-12);
        assert!((g_call.vega_per_vol_point - g_put.vega_per_vol_point).abs() <= 1.0e-12);
        // Black-76 rho is strictly negative for BOTH call and put when price > 0.
        if call > 1.0e-6 {
            assert!(g_call.rho_per_rate_point < 0.0);
        }
        if put > 1.0e-6 {
            assert!(g_put.rho_per_rate_point < 0.0);
        }

        // IV round-trip and central finite-difference verification for all 5 Greeks.
        for (leg, price, g) in [
            (ChainOptionLeg::Ce, call, g_call),
            (ChainOptionLeg::Pe, put, g_put),
        ] {
            if g.vega_per_vol_point > 1.0e-4 {
                let iv = black76_implied_volatility(f, k, price, t, r, leg).expect("iv");
                assert!(
                    (iv - vol).abs() <= 1.0e-7,
                    "IV round-trip drift: leg={leg:?} F={f} K={k} vol={vol} got={iv}"
                );
            }

            let hf = f * 1.0e-5;
            let p_up = black76_price(f + hf, k, t, r, vol, leg).expect("f+");
            let p_dn = black76_price(f - hf, k, t, r, vol, leg).expect("f-");
            let fd_delta = (p_up - p_dn) / (2.0 * hf);
            let fd_gamma = (p_up - 2.0 * price + p_dn) / (hf * hf);

            let hs = 1.0e-5;
            let fd_vega = (black76_price(f, k, t, r, vol + hs, leg).expect("v+")
                - black76_price(f, k, t, r, vol - hs, leg).expect("v-"))
                / (2.0 * hs)
                / POINTS_PER_UNIT;

            let ht = (t * 1.0e-5).min(1.0e-6);
            let fd_theta = -(black76_price(f, k, t + ht, r, vol, leg).expect("t+")
                - black76_price(f, k, t - ht, r, vol, leg).expect("t-"))
                / (2.0 * ht)
                / DAYS_PER_YEAR;

            let hr = 1.0e-5;
            let fd_rho = if r >= hr {
                (black76_price(f, k, t, r + hr, vol, leg).expect("r+")
                    - black76_price(f, k, t, r - hr, vol, leg).expect("r-"))
                    / (2.0 * hr)
                    / POINTS_PER_UNIT
            } else {
                (black76_price(f, k, t, r + hr, vol, leg).expect("r+") - price)
                    / hr
                    / POINTS_PER_UNIT
            };

            assert!(
                (g.delta - fd_delta).abs() <= 1.0e-6,
                "delta {leg:?} F={f} K={k}"
            );
            assert!(
                (g.gamma - fd_gamma).abs() <= 1.0e-6,
                "gamma {leg:?} F={f} K={k}"
            );
            assert!(
                (g.vega_per_vol_point - fd_vega).abs() <= 1.0e-6,
                "vega {leg:?} F={f} K={k}"
            );
            assert!(
                (g.theta_per_day - fd_theta).abs() <= 1.0e-4,
                "theta {leg:?} F={f} K={k}"
            );
            assert!(
                (g.rho_per_rate_point - fd_rho).abs() <= 1.0e-5,
                "rho {leg:?} F={f} K={k}"
            );
        }
    }
}

#[test]
fn test_wave47_black76_extreme_invalid_inputs_return_none_without_panic() {
    // Invalid (F, K, T, r) tuples must return None across price, Greeks, and IV solver.
    let invalid_fktr = [
        (0.0, 6_000.0, 0.1, 0.06),
        (-0.0, 6_000.0, 0.1, 0.06),
        (-100.0, 6_000.0, 0.1, 0.06),
        (6_000.0, 0.0, 0.1, 0.06),
        (6_000.0, -50.0, 0.1, 0.06),
        (6_000.0, 6_000.0, 0.0, 0.06),
        (6_000.0, 6_000.0, -1.0, 0.06),
        (6_000.0, 6_000.0, 0.1, -0.01),
        (f64::NAN, 6_000.0, 0.1, 0.06),
        (6_000.0, f64::NAN, 0.1, 0.06),
        (6_000.0, 6_000.0, f64::NAN, 0.06),
        (6_000.0, 6_000.0, 0.1, f64::NAN),
        (f64::INFINITY, 6_000.0, 0.1, 0.06),
        (6_000.0, f64::INFINITY, 0.1, 0.06),
        (6_000.0, 6_000.0, f64::INFINITY, 0.06),
        (6_000.0, 6_000.0, 0.1, f64::INFINITY),
        (f64::NEG_INFINITY, 6_000.0, 0.1, 0.06),
        (6_000.0, 6_000.0, f64::NEG_INFINITY, 0.06),
    ];

    for (f, k, t, r) in invalid_fktr {
        for leg in [ChainOptionLeg::Ce, ChainOptionLeg::Pe] {
            assert_eq!(black76_price(f, k, t, r, 0.3, leg), None);
            assert_eq!(black76_greeks(f, k, t, r, 0.3, leg), None);
            assert_eq!(black76_implied_volatility(f, k, 100.0, t, r, leg), None);
        }
    }

    // Invalid volatilities must return None across price and Greeks.
    let invalid_vols = [0.0, -0.0, -0.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY];
    for vol in invalid_vols {
        for leg in [ChainOptionLeg::Ce, ChainOptionLeg::Pe] {
            assert_eq!(black76_price(6_000.0, 6_000.0, 0.1, 0.06, vol, leg), None);
            assert_eq!(black76_greeks(6_000.0, 6_000.0, 0.1, 0.06, vol, leg), None);
        }
    }

    // Arbitrage bound and invalid premium checks for IV solver.
    let t = 30.0 / DAYS_PER_YEAR;
    let r = 0.07;
    let disc = (-r * t).exp();
    for bad_prem in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(
            black76_implied_volatility(6_000.0, 6_000.0, bad_prem, t, r, ChainOptionLeg::Ce),
            None
        );
        assert_eq!(
            black76_implied_volatility(6_000.0, 6_000.0, bad_prem, t, r, ChainOptionLeg::Pe),
            None
        );
    }
    // Call <= discounted intrinsic or >= discounted F -> None.
    assert_eq!(
        black76_implied_volatility(6_200.0, 6_000.0, disc * 200.0, t, r, ChainOptionLeg::Ce),
        None
    );
    assert_eq!(
        black76_implied_volatility(6_200.0, 6_000.0, disc * 6_200.0, t, r, ChainOptionLeg::Ce),
        None
    );
    // Put <= discounted intrinsic or >= discounted K -> None.
    assert_eq!(
        black76_implied_volatility(6_000.0, 6_200.0, disc * 200.0, t, r, ChainOptionLeg::Pe),
        None
    );
    assert_eq!(
        black76_implied_volatility(6_000.0, 6_200.0, disc * 6_200.0, t, r, ChainOptionLeg::Pe),
        None
    );
}

#[test]
fn test_wave47_greeks_of_mcx_black76_vs_nse_black_scholes_divergence_and_spot_staleness() {
    let winter_date = ymd(2026, 12, 16);
    let evening_secs = ist_epoch_secs(winter_date, 22, 0, 0);
    const SECS_TO_EXPIRY_I32: i32 = 20 * 86_400;
    let secs_to_expiry = i64::from(SECS_TO_EXPIRY_I32);
    let yearly_rate: f64 = 0.08;
    let cont_rate = yearly_rate.ln_1p();
    let years = f64::from(SECS_TO_EXPIRY_I32) / YEAR_SECS;
    let f_rupees = 6_000.0;
    let k_rupees = 6_000.0;
    let vol = 0.30;

    let price = black76_price(
        f_rupees,
        k_rupees,
        years,
        cont_rate,
        vol,
        ChainOptionLeg::Ce,
    )
    .expect("Black-76 ATM price");
    let prem_paise = (price * PAISE_PER_RUPEE).round() as i64;

    let mcx_input = GreeksInput {
        now_ist_ns: evening_secs * NANOS_PER_SEC,
        ends_ist_secs: Ok(evening_secs + secs_to_expiry),
        yearly_rate,
        spot_traded_ist_secs: Some(evening_secs - 10),
    };
    let mcx_call = mcx_chain_row(
        90_001,
        EXCHANGE_SEGMENT_MCX_COMM,
        600_000,
        ChainOptionLeg::Ce,
        600_000,
        prem_paise,
        evening_secs,
    );
    let mcx_put = mcx_chain_row(
        90_002,
        EXCHANGE_SEGMENT_MCX_COMM,
        600_000,
        ChainOptionLeg::Pe,
        600_000,
        prem_paise,
        evening_secs,
    );

    let g_mcx_call = greeks_of(&mcx_call, &mcx_input).expect("MCX Black-76 call");
    let g_mcx_put = greeks_of(&mcx_put, &mcx_input).expect("MCX Black-76 put");
    assert_eq!(g_mcx_call.price_from, PriceFrom::Trade);
    assert_eq!(g_mcx_put.price_from, PriceFrom::Trade);
    // MCX Black-76 (b = 0): BOTH call and put rho are strictly negative, and ATM IV matches.
    assert!(
        g_mcx_call.rho_per_rate_point < 0.0,
        "MCX Black-76 call rho must be negative: {}",
        g_mcx_call.rho_per_rate_point
    );
    assert!(
        g_mcx_put.rho_per_rate_point < 0.0,
        "MCX Black-76 put rho must be negative: {}",
        g_mcx_put.rho_per_rate_point
    );
    assert!((g_mcx_call.implied_volatility - vol).abs() <= 5.0e-4);
    assert!((g_mcx_call.implied_volatility - g_mcx_put.implied_volatility).abs() <= 1.0e-9);

    // NSE Black-Scholes (b = r > 0) at identical inputs: call rho is strictly POSITIVE and IV diverges!
    let daytime_secs = ist_epoch_secs(winter_date, 14, 0, 0);
    let nse_input = GreeksInput {
        now_ist_ns: daytime_secs * NANOS_PER_SEC,
        ends_ist_secs: Ok(daytime_secs + secs_to_expiry),
        yearly_rate,
        spot_traded_ist_secs: Some(daytime_secs - 10),
    };
    let nse_call = mcx_chain_row(
        90_003,
        EXCHANGE_SEGMENT_NSE_FNO,
        600_000,
        ChainOptionLeg::Ce,
        600_000,
        prem_paise,
        daytime_secs,
    );
    let nse_put = mcx_chain_row(
        90_004,
        EXCHANGE_SEGMENT_NSE_FNO,
        600_000,
        ChainOptionLeg::Pe,
        600_000,
        prem_paise,
        daytime_secs,
    );
    let g_nse_call = greeks_of(&nse_call, &nse_input).expect("NSE Black-Scholes call");
    let g_nse_put = greeks_of(&nse_put, &nse_input).expect("NSE Black-Scholes put");
    assert!(
        g_nse_call.rho_per_rate_point > 0.0,
        "NSE Black-Scholes call rho must be positive: {}",
        g_nse_call.rho_per_rate_point
    );
    assert!(g_nse_put.rho_per_rate_point < 0.0);
    assert!(
        (g_nse_call.implied_volatility - g_mcx_call.implied_volatility).abs() > 1.0e-3,
        "NSE (b=r) and MCX (b=0) must diverge in implied volatility"
    );

    // Spot staleness for MCX clamps at 23:30 summer / 23:55 winter, while NSE clamps at 15:30.
    let stale_mcx_input = GreeksInput {
        spot_traded_ist_secs: Some(evening_secs - SPOT_BELONGS_SECS - 1),
        ..mcx_input
    };
    assert_eq!(
        greeks_of(&mcx_call, &stale_mcx_input),
        Err(Unknown::SpotStopped)
    );
    let summer_mid = ist_epoch_secs(ymd(2026, 7, 15), 0, 0, 0);
    let summer_close = summer_mid + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST);
    assert!(!spot_had_stopped_for_segment(
        EXCHANGE_SEGMENT_MCX_COMM,
        summer_close + 120,
        summer_close - SPOT_BELONGS_SECS
    ));
    assert!(spot_had_stopped_for_segment(
        EXCHANGE_SEGMENT_MCX_COMM,
        summer_close + 120,
        summer_close - SPOT_BELONGS_SECS - 1
    ));
    let nse_close = summer_mid + i64::from(CAS_WINDOW_OPEN_SECS_OF_DAY_IST);
    assert!(!spot_had_stopped_for_segment(
        EXCHANGE_SEGMENT_NSE_FNO,
        summer_close,
        nse_close - SPOT_BELONGS_SECS
    ));
    assert!(spot_had_stopped_for_segment(
        EXCHANGE_SEGMENT_NSE_FNO,
        summer_close,
        nse_close - SPOT_BELONGS_SECS - 1
    ));
}

proptest! {
    #[test]
    fn proptest_wave47_black76_parity_iv_and_negative_rho(
        f in 100.0_f64..100_000.0,
        moneyness in 0.85_f64..1.15,
        days in 1.0_f64..180.0,
        r in 0.001_f64..0.15,
        vol in 0.10_f64..1.50,
    ) {
        let k = f * moneyness;
        let t = days / DAYS_PER_YEAR;
        let disc = (-r * t).exp();

        let call = black76_price(f, k, t, r, vol, ChainOptionLeg::Ce).expect("call");
        let put = black76_price(f, k, t, r, vol, ChainOptionLeg::Pe).expect("put");
        let parity_err = ((call - put) - disc * (f - k)).abs();
        prop_assert!(
            parity_err <= 1.0e-8 * f.max(k),
            "parity failed: f={} k={} t={} err={}",
            f,
            k,
            t,
            parity_err
        );

        let gc = black76_greeks(f, k, t, r, vol, ChainOptionLeg::Ce).expect("call greeks");
        let gp = black76_greeks(f, k, t, r, vol, ChainOptionLeg::Pe).expect("put greeks");
        prop_assert!(
            ((gc.delta - gp.delta) - disc).abs() <= 1.0e-10,
            "delta parity failed: f={} k={}",
            f,
            k
        );
        prop_assert!((gc.gamma - gp.gamma).abs() <= 1.0e-10, "gamma mismatch: f={} k={}", f, k);
        prop_assert!(
            (gc.vega_per_vol_point - gp.vega_per_vol_point).abs() <= 1.0e-10,
            "vega mismatch: f={} k={}",
            f,
            k
        );
        if call > 1.0e-5 {
            prop_assert!(gc.rho_per_rate_point < 0.0, "call rho={} f={} k={}", gc.rho_per_rate_point, f, k);
        }
        if put > 1.0e-5 {
            prop_assert!(gp.rho_per_rate_point < 0.0, "put rho={} f={} k={}", gp.rho_per_rate_point, f, k);
        }

        if gc.vega_per_vol_point > 1.0e-4 * f {
            let iv_c = black76_implied_volatility(f, k, call, t, r, ChainOptionLeg::Ce)
                .expect("call iv");
            let iv_p = black76_implied_volatility(f, k, put, t, r, ChainOptionLeg::Pe)
                .expect("put iv");
            prop_assert!(
                (iv_c - vol).abs() <= 1.0e-5,
                "call iv={} vol={} f={} k={}",
                iv_c,
                vol,
                f,
                k
            );
            prop_assert!(
                (iv_p - vol).abs() <= 1.0e-5,
                "put iv={} vol={} f={} k={}",
                iv_p,
                vol,
                f,
                k
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Per-Segment Close Seal (`15:49:05` Spares Live MCX!) & Cross-Midnight
//    `00:05..00:35 D+1` Session Attribution
// ---------------------------------------------------------------------------

#[test]
fn test_wave47_per_segment_close_seal_spares_mcx_at_154905_and_seals_at_choice_b_close() {
    const { assert!(LONGEST_BUCKET_SECS == 3_600) };
    const {
        assert!(
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS + MCX_CLOSE_SEAL_MARGIN_SECS
                < SECONDS_PER_DAY
        );
    };
    const {
        assert!(!segment_eligible_for_nse_close_seal(
            EXCHANGE_SEGMENT_MCX_COMM
        ))
    };
    const { assert!(segment_eligible_for_nse_close_seal(EXCHANGE_SEGMENT_IDX_I)) };
    const { assert!(segment_eligible_for_nse_close_seal(EXCHANGE_SEGMENT_NSE_EQ)) };
    const {
        assert!(segment_eligible_for_nse_close_seal(
            EXCHANGE_SEGMENT_NSE_FNO
        ))
    };
    const { assert!(segment_eligible_for_nse_close_seal(EXCHANGE_SEGMENT_BSE_EQ)) };
    const {
        assert!(segment_eligible_for_nse_close_seal(
            EXCHANGE_SEGMENT_BSE_FNO
        ))
    };

    let test_days = [
        (ymd(2026, 3, 7), false),
        (ymd(2026, 3, 8), true),
        (ymd(2026, 7, 15), true),
        (ymd(2026, 10, 31), true),
        (ymd(2026, 11, 1), false),
        (ymd(2026, 12, 16), false),
        (ymd(2028, 3, 12), true),
        (ymd(2028, 11, 5), false),
    ];

    for (date, is_summer) in test_days {
        let (ist_day, day_start) = ist_day_and_start_u32(date);
        let at = |h: u32, m: u32, s: u32| day_start + h * 3_600 + m * 60 + s;
        let plan = ClosePlan::build(ist_day, true, None);

        // At 15:49:05 IST: EVERY NSE/BSE segment seals (cutoff = 16:45 > 0),
        // while EXCHANGE_SEGMENT_MCX_COMM MUST return 0 (spared!).
        for seg in NSE_BSE_SEGMENTS {
            let cutoff = plan.cutoff_for_segment(at(15, 49, 5), at(15, 44, 0), seg);
            assert_eq!(
                cutoff,
                at(16, 45, 0),
                "segment {seg} must seal at 15:49:05 on {date}"
            );
            assert!(cutoff > 0);
        }
        for mid_evening_wall in [at(15, 49, 5), at(16, 30, 0), at(20, 0, 0), at(23, 30, 0)] {
            assert_eq!(
                plan.cutoff_for_segment(mid_evening_wall, at(15, 44, 0), EXCHANGE_SEGMENT_MCX_COMM),
                0,
                "MCX must be SPARED at wall={mid_evening_wall} on {date}"
            );
        }

        // Exact Choice B MCX close seal fire time (< 86_400): 23:34:05 summer / 23:59:05 winter.
        let fire_sod = mcx_close_seal_fire_secs_of_day_ist(date);
        let expected_fire = if is_summer {
            23 * 3_600 + 34 * 60 + 5
        } else {
            23 * 3_600 + 59 * 60 + 5
        };
        assert_eq!(fire_sod, expected_fire, "MCX fire time mismatch on {date}");
        assert!(fire_sod < SECONDS_PER_DAY);

        assert_eq!(
            plan.cutoff_for_segment(
                day_start + fire_sod - 1,
                at(23, 0, 0),
                EXCHANGE_SEGMENT_MCX_COMM
            ),
            0
        );
        assert_eq!(
            plan.cutoff_for_segment(
                day_start + fire_sod,
                at(23, 0, 0),
                EXCHANGE_SEGMENT_MCX_COMM
            ),
            day_start + SECONDS_PER_DAY
        );
        // Without a trade folded today (watermark before 09:00), MCX close seal returns 0.
        assert_eq!(
            mcx_close_seal_cutoff(day_start + fire_sod, at(8, 59, 59), ist_day),
            0
        );
        // Wall on next calendar day returns 0 for yesterday's plan.
        assert_eq!(
            mcx_close_seal_cutoff(day_start + SECONDS_PER_DAY + 60, at(23, 0, 0), ist_day),
            0
        );

        // Mid-session exit withhold predicate: at 16:30 IST NSE/BSE force-seals (false) while MCX withholds (true).
        let at_1630 = ist_epoch_secs(date, 16, 30, 0);
        for seg in NSE_BSE_SEGMENTS {
            assert!(!is_mid_session_exit_for_segment_at(at_1630, seg));
        }
        assert!(is_mid_session_exit_for_segment_at(
            at_1630,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        let persist_end = mcx_persist_end_secs_of_day_ist(date);
        let mid_secs = ist_epoch_secs(date, 0, 0, 0);
        assert!(is_mid_session_exit_for_segment_at(
            mid_secs + i64::from(persist_end - 1),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(!is_mid_session_exit_for_segment_at(
            mid_secs + i64::from(persist_end),
            EXCHANGE_SEGMENT_MCX_COMM
        ));

        // Evening WAL drain restart block protects live MCX on trading weekdays
        // and clears before 00:35 stop; weekends never block manual drains (Wave 48 C2).
        let is_weekday = chrono::Datelike::weekday(&date).number_from_monday() <= 5;
        if is_weekday {
            assert!(restart_blocked_by_mcx_session(date, 16 * 3_600 + 30 * 60));
            if is_summer {
                assert!(restart_blocked_by_mcx_session(
                    date,
                    23 * 3_600 + 38 * 60 + 59
                ));
                assert!(!restart_blocked_by_mcx_session(date, 23 * 3_600 + 39 * 60));
            } else {
                let next_date = date.succ_opt().expect("next date");
                assert!(restart_blocked_by_mcx_session(date, 23 * 3_600 + 55 * 60));
                assert!(restart_blocked_by_mcx_session(next_date, 3 * 60 + 59));
                assert!(!restart_blocked_by_mcx_session(next_date, 4 * 60));
                assert!(!restart_blocked_by_mcx_session(next_date, 35 * 60));
            }
        } else {
            assert!(!restart_blocked_by_mcx_session(date, 16 * 3_600 + 30 * 60));
            assert!(!restart_blocked_by_mcx_session(date, 23 * 3_600 + 55 * 60));
        }
    }

    // Candle timeframe grid isolation: MCX anchors on 09:00 IST while NSE/BSE stays on 09:15 IST.
    let (_, day_start) = ist_day_and_start_u32(ymd(2026, 12, 16));
    for tf in TfIndex::ALL {
        assert_eq!(
            tf.bucket_start_for_segment(
                day_start + MCX_OPEN_SECS_OF_DAY_IST,
                EXCHANGE_SEGMENT_MCX_COMM
            ),
            day_start + MCX_OPEN_SECS_OF_DAY_IST
        );
        assert_eq!(
            tf.bucket_start_for_segment(day_start + 15 * 3_600 + 30 * 60, EXCHANGE_SEGMENT_NSE_FNO),
            tf.bucket_start(day_start + 15 * 3_600 + 30 * 60)
        );
    }
    assert_eq!(
        TfIndex::M60
            .bucket_start_for_segment(day_start + 15 * 3_600 + 30 * 60, EXCHANGE_SEGMENT_MCX_COMM),
        day_start + 15 * 3_600
    );
    assert_eq!(
        TfIndex::M60
            .bucket_start_for_segment(day_start + 15 * 3_600 + 30 * 60, EXCHANGE_SEGMENT_NSE_FNO),
        day_start + 15 * 3_600 + 15 * 60
    );
}

#[test]
fn test_wave47_cross_midnight_session_attribution_month_end_year_end_and_leap_day() {
    // Every rollover pair: (trading day D, next calendar day D+1, label).
    let rollover_pairs = [
        // Standard Tue..Sat after Mon..Fri trading nights
        (ymd(2026, 12, 28), ymd(2026, 12, 29), "Mon->Tue"),
        (ymd(2026, 12, 29), ymd(2026, 12, 30), "Tue->Wed"),
        (ymd(2026, 12, 30), ymd(2026, 12, 31), "Wed->Thu"),
        // Year-end rollover: Dec 31 -> Jan 1 00:15 IST attributes to Dec 31!
        (ymd(2026, 12, 31), ymd(2027, 1, 1), "Dec31->Jan1"),
        // Fri -> Sat rollover (Sat 00:35 IST belongs to Friday)
        (ymd(2027, 1, 1), ymd(2027, 1, 2), "Fri->Sat"),
        // Month-end rollover: Mar 31 -> Apr 1
        (ymd(2026, 3, 31), ymd(2026, 4, 1), "Mar31->Apr1"),
        // Non-leap Feb 28 -> Mar 1
        (ymd(2026, 2, 28), ymd(2026, 3, 1), "NonLeap Feb28->Mar1"),
        // Leap year Feb 28 -> Feb 29 and Feb 29 -> Mar 1
        (ymd(2028, 2, 28), ymd(2028, 2, 29), "Leap Feb28->Feb29"),
        (ymd(2028, 2, 29), ymd(2028, 3, 1), "Leap Feb29->Mar1"),
    ];

    for (day_d, day_d1, label) in rollover_pairs {
        for (wall_sod, expected_session_secs) in [
            (0_u32, 86_400_u32),                              // 00:00:00
            (5 * 60, 86_700),                                 // 00:05:00
            (15 * 60, 87_300),                                // 00:15:00
            (20 * 60, 87_600),                                // 00:20:00
            (35 * 60, SCHEDULED_DAILY_STOP_SESSION_SECS_IST), // 00:35:00 -> 88_500
            (7 * 3_600 + 29 * 60 + 59, 113_399),              // 07:29:59
        ] {
            assert_eq!(
                archive_session_day(day_d1, wall_sod),
                day_d,
                "{label} common archive_session_day at {wall_sod}"
            );
            assert_eq!(
                session_secs_since_trading_day_midnight(wall_sod),
                expected_session_secs,
                "{label} session_secs at {wall_sod}"
            );
            assert_eq!(
                app_archive_session_day(day_d1, wall_sod),
                (day_d, expected_session_secs),
                "{label} app daily_archive_boot at {wall_sod}"
            );
            assert_eq!(
                export_session_day_for_clock(day_d1, wall_sod),
                (day_d, expected_session_secs),
                "{label} storage daily_export at {wall_sod}"
            );
        }

        // At 00:05 D+1, ALL 24 hours of trading day D are closed for arrival-time export.
        assert_eq!(arrival_open_from(day_d, day_d1, 5 * 60), None);
        // At 07:30:00 D+1, app/storage archive windows roll over to D+1 while common's
        // 08:00 session-rollover cutoff still attributes 07:59:59 to D.
        let at_0730 = 7 * 3_600 + 30 * 60;
        assert_eq!(app_archive_session_day(day_d1, at_0730), (day_d1, at_0730));
        assert_eq!(
            export_session_day_for_clock(day_d1, at_0730),
            (day_d1, at_0730)
        );
        assert_eq!(archive_session_day(day_d1, 7 * 3_600 + 59 * 60 + 59), day_d);
        // At 08:00:00 D+1, all three session-attribution functions switch to D+1.
        assert_eq!(archive_session_day(day_d1, 8 * 3_600), day_d1);
        assert_eq!(
            session_secs_since_trading_day_midnight(8 * 3_600),
            8 * 3_600
        );
        assert_eq!(
            app_archive_session_day(day_d1, 8 * 3_600),
            (day_d1, 8 * 3_600)
        );
        assert_eq!(
            export_session_day_for_clock(day_d1, 8 * 3_600),
            (day_d1, 8 * 3_600)
        );
    }

    // Export open and arrival close session seconds settle strictly before 00:05 D+1 (86_700)
    // and 00:35 D+1 (88_500).
    let summer_open = mcx_export_open_session_secs(ymd(2026, 7, 15));
    let winter_open = mcx_export_open_session_secs(ymd(2026, 12, 16));
    let arrival_close = mcx_arrival_close_session_secs();
    assert_eq!(
        summer_open,
        MCX_CLOSE_SUMMER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS + ARRIVAL_SETTLE_SECS
    );
    assert_eq!(
        winter_open,
        MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS + ARRIVAL_SETTLE_SECS
    );
    assert_eq!(arrival_close, SECONDS_PER_DAY + ARRIVAL_SETTLE_SECS);
    assert!(summer_open < winter_open);
    assert!(winter_open < 86_700);
    assert!(arrival_close < 86_700);
    const { assert!(86_700 < SCHEDULED_DAILY_STOP_SESSION_SECS_IST) };

    // Underflow safety at NaiveDate::MIN.
    assert_eq!(archive_session_day(NaiveDate::MIN, 60), NaiveDate::MIN);
    assert_eq!(
        export_session_day_for_clock(NaiveDate::MIN, 60),
        (NaiveDate::MIN, 60)
    );
}

// ---------------------------------------------------------------------------
// 5. Quote 73 `16:30 IST` Stop Window (preserving Quote 71 `00:35 IST`
//    session constant & Midnight Weekday Sat vs Mon helper), & Wrap-Aware
//    `drain_hold`
// ---------------------------------------------------------------------------

#[test]
fn test_wave47_quote71_0035_stop_window_and_sat_vs_mon_midnight_weekday() {
    // Quote 73 PR 2 (2026-12-30): scheduled stop restored to 16:30 IST (59_400 s,
    // quiet window [16:25, 16:45) IST = [59_100, 60_300)), while the Quote 71
    // Choice B extended session constant (`SCHEDULED_DAILY_STOP_SESSION_SECS_IST == 88_500`)
    // and midnight weekday helper stay intact for instant MCX un-pause.
    const { assert!(SCHEDULED_DAILY_STOP_SESSION_SECS_IST == 88_500) };
    const { assert!(SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST == 59_400) };
    const { assert!(SCHEDULED_STOP_WINDOW_LEAD_SECS == 300) };
    const { assert!(SCHEDULED_STOP_WINDOW_TRAIL_SECS == 900) };
    const { assert!(SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST == 59_100) };
    const { assert!(SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST == 60_300) };

    // Full 7-day calendar week 2026-07-06 (Mon) .. 2026-07-12 (Sun) + prior Sat 2026-07-04.
    let week_cases = [
        // (IST date, weekday, expected_1630_weekday, expected_0035_session_weekday, is_trading_day)
        (ymd(2026, 7, 4), Weekday::Sat, false, true, false),
        (ymd(2026, 7, 5), Weekday::Sun, false, false, false),
        (ymd(2026, 7, 6), Weekday::Mon, true, false, true),
        (ymd(2026, 7, 7), Weekday::Tue, true, true, true),
        (ymd(2026, 7, 8), Weekday::Wed, true, true, true),
        (ymd(2026, 7, 9), Weekday::Thu, true, true, true),
        (ymd(2026, 7, 10), Weekday::Fri, true, true, true),
        // Year-end & leap-year boundaries
        (ymd(2027, 1, 2), Weekday::Sat, false, true, false),
        (ymd(2027, 1, 4), Weekday::Mon, true, false, true),
        (ymd(2028, 3, 1), Weekday::Wed, true, true, true),
        (ymd(2028, 3, 4), Weekday::Sat, false, true, false),
        (ymd(2028, 3, 6), Weekday::Mon, true, false, true),
    ];

    for (date, expected_wd, expected_1630_weekday, expected_0035_weekday, is_trading_day) in
        week_cases
    {
        assert_eq!(date.weekday(), expected_wd);
        // Active Quote 73 quiet window [16:25, 16:45) IST: Mon-Fri -> ScheduledStop, Sat/Sun -> ExternalStop.
        for sod in [
            SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST,
            SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST,
            SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST - 1,
        ] {
            let is_wd = scheduled_stop_session_is_weekday(date, sod);
            assert_eq!(
                is_wd, expected_1630_weekday,
                "date={date} ({expected_wd}) sod={sod}"
            );
            let class = classify_shutdown("sigterm", true, sod, is_wd, is_trading_day);
            let expected_class = if expected_1630_weekday {
                ShutdownClass::ScheduledStop
            } else {
                ShutdownClass::ExternalStop
            };
            assert_eq!(
                class, expected_class,
                "date={date} ({expected_wd}) sod={sod} is_wd={is_wd}"
            );
        }

        // Just outside [16:25, 16:45) -> ALWAYS ExternalStop, even on Mon..Fri!
        for outside_sod in [
            SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST - 1,
            SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST,
        ] {
            let is_wd = scheduled_stop_session_is_weekday(date, outside_sod);
            assert_eq!(
                classify_shutdown("sigterm", true, outside_sod, is_wd, is_trading_day),
                ShutdownClass::ExternalStop
            );
        }

        // Midnight weekday attribution helper stays preserved for Choice B (Tue..Sat 00:35 -> weekday),
        // while 00:35 IST itself is now loud ExternalStop under Quote 73!
        let midnight_sod = 35 * 60;
        let is_0035_wd = scheduled_stop_session_is_weekday(date, midnight_sod);
        assert_eq!(
            is_0035_wd, expected_0035_weekday,
            "date={date} ({expected_wd}) 00:35 session weekday helper"
        );
        assert_eq!(
            classify_shutdown("sigterm", true, midnight_sod, is_0035_wd, is_trading_day),
            ShutdownClass::ExternalStop,
            "00:35 IST SIGTERM must now be loud ExternalStop under Quote 73 (16:30 stop)"
        );
    }

    // Fresh deploy marker still quiets an intentional deploy restart outside [16:25, 16:45).
    let wed = ymd(2026, 7, 8);
    for outside_sod in [35 * 60, 16 * 3_600 + 20 * 60, 17 * 3_600] {
        let is_wd = scheduled_stop_session_is_weekday(wed, outside_sod);
        assert_eq!(
            classify_shutdown("sigterm", true, outside_sod, is_wd, true),
            ShutdownClass::ExternalStop,
        );
        assert_eq!(
            classify_shutdown_with_deploy_marker(
                "sigterm",
                true,
                outside_sod,
                is_wd,
                true,
                true,
                None
            ),
            ShutdownClass::PlannedDeployRestart
        );
    }

    // Holiday-gate morning window [08:25, 09:10) on non-trading day stays ScheduledStop;
    // ctrl_c and local SIGTERM stay OperatorStop; unknown signal fails loud.
    assert_eq!(
        classify_shutdown(
            "sigterm",
            true,
            HOLIDAY_GATE_STOP_WINDOW_START_SECS_OF_DAY_IST,
            true,
            false
        ),
        ShutdownClass::ScheduledStop
    );
    assert_eq!(
        classify_shutdown(
            "sigterm",
            true,
            HOLIDAY_GATE_STOP_WINDOW_END_SECS_OF_DAY_IST,
            true,
            false
        ),
        ShutdownClass::ExternalStop
    );
    assert_eq!(
        classify_shutdown(
            "ctrl_c",
            true,
            SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST,
            true,
            true
        ),
        ShutdownClass::OperatorStop
    );
    assert_eq!(
        classify_shutdown(
            "sigterm",
            false,
            SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST,
            true,
            true
        ),
        ShutdownClass::OperatorStop
    );
    assert_eq!(
        classify_shutdown(
            "sighup",
            true,
            SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST,
            true,
            true
        ),
        ShutdownClass::ExternalStop
    );
}

#[test]
fn test_wave47_wrap_aware_drain_hold_window_and_cross_crate_lockstep() {
    const { assert!(DRAIN_HOLD_START_SECS_IST == TICK_PERSIST_END_SECS_OF_DAY_IST as u64) };
    const { assert!(DRAIN_HOLD_CEILING_SECS_IST == 7 * 3_600 + 30 * 60) };
    const { assert!(DRAIN_HOLD_CEILING_SECS_IST < DRAIN_HOLD_START_SECS_IST) };
    // Quote 73: scheduled stop window starts at 16:25 IST (59_100 s), strictly after
    // DRAIN_HOLD_START_SECS_IST (15:45 IST = 56_700 s) so a drain hold written after
    // NSE close protects the 16:30 stop.
    const {
        assert!((SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST as u64) > DRAIN_HOLD_START_SECS_IST);
    };

    // Exhaustive second-by-second boundary & minute-by-minute 24h sweep of `in_hold_window`
    // and `hold_until_unix` across midnight IST.
    let now_unix = 1_800_000_000_i64;
    for minute in 0..1_440_u64 {
        let sod = minute * 60;
        let expected_in_hold =
            !(DRAIN_HOLD_CEILING_SECS_IST..DRAIN_HOLD_START_SECS_IST).contains(&sod);
        assert_eq!(in_hold_window(sod), expected_in_hold, "minute={minute}");
        let until = hold_until_unix(now_unix, sod);
        assert!(until >= now_unix);
        assert!(until - now_unix <= DRAIN_HOLD_TTL_SECS);
        if sod < DRAIN_HOLD_CEILING_SECS_IST {
            let remaining = i64::try_from(DRAIN_HOLD_CEILING_SECS_IST - sod).expect("fits i64");
            assert_eq!(until - now_unix, remaining.min(DRAIN_HOLD_TTL_SECS));
        }
    }
    // Exact boundary instants.
    assert!(!in_hold_window(DRAIN_HOLD_START_SECS_IST - 1));
    assert!(in_hold_window(DRAIN_HOLD_START_SECS_IST));
    assert!(in_hold_window(23 * 3_600 + 59 * 60 + 59));
    assert!(in_hold_window(0));
    assert!(in_hold_window(30 * 60)); // 00:30 IST
    assert!(in_hold_window(35 * 60)); // 00:35 IST
    assert!(in_hold_window(DRAIN_HOLD_CEILING_SECS_IST - 1)); // 07:29:59
    assert!(!in_hold_window(DRAIN_HOLD_CEILING_SECS_IST)); // 07:30:00
    assert!(!in_hold_window(7 * 3_600 + 40 * 60)); // 07:40:00
    assert_eq!(
        hold_until_unix(now_unix, DRAIN_HOLD_CEILING_SECS_IST - 1),
        now_unix + 1
    );
    assert_eq!(
        hold_until_unix(now_unix, 23 * 3_600 + 55 * 60),
        now_unix + DRAIN_HOLD_TTL_SECS
    );

    // Without a hold written in this process, `stop_follows_tonights_hold` stays fail-loud (`false`)
    // across all 24 hours.
    for sod in [
        0_u32,
        29 * 60 + 59,
        30 * 60,
        35 * 60,
        3_600,
        7 * 3_600 + 35 * 60,
        7 * 3_600 + 40 * 60,
        16 * 3_600 + 30 * 60,
        23 * 3_600 + 55 * 60,
    ] {
        assert!(!stop_follows_tonights_hold(sod));
    }

    // HoldState lifecycle across 15:45..07:30 IST: holds while work left, refreshes, releases cleanly.
    let mut state = HoldState::default();
    let busy = DayWork {
        apply_lag: Some(500),
        seal_staged: Some(0),
        suspended: Some(0),
        ..DayWork::default()
    };
    let done = DayWork {
        deferred_retryable_left: Some(0),
        seal_staged: Some(0),
        apply_lag: Some(0),
        suspended: Some(0),
        ..DayWork::default()
    };
    assert!(!busy.is_done());
    assert!(done.is_done());
    assert_eq!(state.step(busy.is_done(), now_unix), HoldAction::Hold);
    assert_eq!(state.step(busy.is_done(), now_unix + 60), HoldAction::None);
    assert_eq!(
        state.step(busy.is_done(), now_unix + DRAIN_HOLD_REFRESH_SECS),
        HoldAction::Hold
    );
    // Consecutive done polls required before release.
    for i in 1..DRAIN_HOLD_DONE_POLLS {
        assert_eq!(
            state.step(
                done.is_done(),
                now_unix + DRAIN_HOLD_REFRESH_SECS + i64::from(i) * 60
            ),
            HoldAction::None
        );
    }
    assert_eq!(
        state.step(
            done.is_done(),
            now_unix + DRAIN_HOLD_REFRESH_SECS + i64::from(DRAIN_HOLD_DONE_POLLS) * 60
        ),
        HoldAction::Release
    );
    let released_json: serde_json::Value =
        serde_json::from_str(&hold_value(false, now_unix + 600, now_unix, "done"))
            .expect("valid hold JSON");
    assert_eq!(released_json["state"], "released");
    assert_eq!(released_json["until_unix"], 0);

    // Cross-crate wrap-aware lockstep pins:
    // 1. App `drain_hold.rs`: wrap-aware branch never inverts across midnight.
    let root = repo_root();
    let app_dh =
        std::fs::read_to_string(root.join("crates/app/src/drain_hold.rs")).expect("app drain_hold");
    let app_dh_prod = app_dh.split("#[cfg(test)]").next().unwrap_or(&app_dh);
    assert!(
        app_dh_prod.contains("if HELD_STOP_EARLIEST_SECS_IST <= held_stop_end"),
        "app drain_hold::stop_follows_tonights_hold must stay wrap-aware"
    );
    assert!(
        app_dh_prod.contains(
            "crate::evening_drain::restart_blocked_by_mcx_session(\n                    today,"
        ),
        "supervisor must pass wall-clock `today` (not `day`) to restart_blocked_by_mcx_session"
    );
    assert!(
        !app_dh_prod.contains("restart_blocked_by_mcx_session(day"),
        "must never pass pre-decremented `day` to restart_blocked_by_mcx_session"
    );
    assert!(app_dh_prod.contains("progress.pause();"));
    assert!(
        app_dh_prod.contains("stall_releases_hold_with_mcx(observed_stalled, &work, mcx_blocked)")
    );
    assert!(app_dh_prod.contains("if !in_ssm_write_window(secs_ist, is_muhurat_day) {"));
    // 2. Lambda `drain_hold.rs`: wrap-aware branch stays intact.
    let lambda_dh = std::fs::read_to_string(root.join("crates/aws-lambdas/src/drain_hold.rs"))
        .expect("lambda drain_hold");
    assert!(
        lambda_dh.contains("if HOLD_IGNORED_FROM_IST_SECS <= earliest")
            && lambda_dh.contains("!(earliest..HOLD_IGNORED_FROM_IST_SECS).contains(&tod)"),
        "lambda drain_hold::hold_ignored_at_with_earliest must stay wrap-aware across midnight IST"
    );
    // 3. Lambda `start_watchdog.rs` and `hard_stop_guard.rs` stay locked to Quote 73:
    //    11:00 UTC (16:30 IST), $27/mo standing cap (Jan 2027+), and $80/mo December 2026.
    let watchdog = std::fs::read_to_string(root.join("crates/aws-lambdas/src/start_watchdog.rs"))
        .expect("start_watchdog");
    assert!(watchdog.contains("pub const STOP_TRIGGER_UTC_HOUR: u32 = 11;"));
    assert!(watchdog.contains("pub const STOP_TRIGGER_UTC_MINUTE: u32 = 0;"));
    assert!(watchdog.contains("pub const OPERATING_CLOSE_IST_MINUTES: u32 = 16 * 60 + 30;"));
    let guard = std::fs::read_to_string(root.join("crates/aws-lambdas/src/hard_stop_guard.rs"))
        .expect("hard_stop_guard");
    assert!(guard.contains("pub const STANDING_BUDGET_KILL_USD: f64 = 27.0;"));
    assert!(guard.contains("pub const DECEMBER_2026_KILL_USD: f64 = 80.0;"));
}

proptest! {
    #[test]
    fn proptest_wave47_wrap_aware_drain_hold_and_shutdown_midnight_invariants(
        day_offset in 0_i64..1096,
        sod in 0_u32..86_400,
    ) {
        let base = ymd(2026, 1, 1);
        let date = base
            .checked_add_days(chrono::Days::new(u64::try_from(day_offset).expect("non-negative")))
            .expect("valid date");
        let sod_u64 = u64::from(sod);

        // Wrap-aware `in_hold_window` never inverts: daytime [07:30, 15:45) is always false,
        // evening/night [15:45, 24:00) U [00:00, 07:30) is always true.
        let expected_hold =
            !(DRAIN_HOLD_CEILING_SECS_IST..DRAIN_HOLD_START_SECS_IST).contains(&sod_u64);
        prop_assert_eq!(in_hold_window(sod_u64), expected_hold, "sod={}", sod);

        // `hold_until_unix` never exceeds TTL and never crosses 07:30 ceiling before 07:30.
        let now_unix = 1_800_000_000_i64;
        let until = hold_until_unix(now_unix, sod_u64);
        prop_assert!(until >= now_unix && until - now_unix <= DRAIN_HOLD_TTL_SECS, "sod={}", sod);
        if sod_u64 < DRAIN_HOLD_CEILING_SECS_IST {
            let delta = u64::try_from(until - now_unix).expect("non-negative");
            prop_assert!(
                sod_u64 + delta <= DRAIN_HOLD_CEILING_SECS_IST,
                "hold crossed 07:30 ceiling: sod={} delta={}",
                sod,
                delta
            );
        }

        // Midnight weekday attribution: < 08:00 IST belongs to previous calendar day (Tue..Sat -> true, Sun..Mon -> false).
        let expected_weekday = if sod < 8 * 3_600 {
            !matches!(date.weekday(), Weekday::Sun | Weekday::Mon)
        } else {
            !matches!(date.weekday(), Weekday::Sat | Weekday::Sun)
        };
        prop_assert_eq!(
            scheduled_stop_session_is_weekday(date, sod),
            expected_weekday,
            "date={} wd={:?} sod={}",
            date,
            date.weekday(),
            sod
        );
    }
}

// ---------------------------------------------------------------------------
// 6. Layer-1 + Layer-2 Fail-Closed Expiry Scope & Contract Clock Book
// ---------------------------------------------------------------------------

#[test]
fn test_wave47_layer1_and_layer2_expiry_scope_all_20_futures_10_options_and_hostile_refusals() {
    const TODAY: u32 = 2026_1215;
    const EXPIRED: u32 = 2026_1210;
    const STUB_EXP: u32 = 2026_1222;
    const EXP_1: u32 = 2026_1229;
    const EXP_2: u32 = 2027_0128;
    const EXP_3: u32 = 2027_0225;
    const EXP_4: u32 = 2027_0325;
    const EXP_5: u32 = 2027_0429;
    const EXP_6: u32 = 2027_0527;
    const EXP_7: u32 = 2027_0624;

    // SQL query includes MCX_COMM alongside NSE_FNO and BSE_FNO.
    let sql = expiry_scope_sql(ymd(2026, 12, 15));
    assert!(
        sql.contains("'MCX_COMM'"),
        "expiry_scope_sql missing MCX_COMM: {sql}"
    );
    assert!(sql.contains("'NSE_FNO'"));
    assert!(sql.contains("'BSE_FNO'"));

    let mut contracts: Vec<ContractRow> = Vec::new();
    let mut valid_selected: Vec<SubscribeInstrument> = Vec::new();
    let mut valid_candles: Vec<CandleContractRow> = Vec::new();
    let mut next_id: u64 = 100_000;

    // NSE index + stock futures + BSE SENSEX future.
    for (exch, class, seg, seg_name, sym) in [
        (
            CSV_EXCHANGE_NSE,
            CSV_INSTRUMENT_FUTIDX,
            ExchangeSegment::NseFno,
            "NSE_FNO",
            "NIFTY",
        ),
        (
            CSV_EXCHANGE_NSE,
            CSV_INSTRUMENT_FUTSTK,
            ExchangeSegment::NseFno,
            "NSE_FNO",
            "RELIANCE",
        ),
        (
            CSV_EXCHANGE_BSE,
            CSV_INSTRUMENT_FUTIDX,
            ExchangeSegment::BseFno,
            "BSE_FNO",
            "SENSEX",
        ),
    ] {
        let id = next_id;
        next_id += 1;
        contracts.push(contract_future(id, exch, class, sym, EXP_1, 50));
        valid_selected.push(sub(id, seg));
        valid_candles.push(CandleContractRow {
            security_id: i64::try_from(id).expect("fits i64"),
            segment: seg_name.to_owned(),
            contract: Some(future_label(sym, EXP_1)),
        });
    }

    // All 20 Major MCX Futures: 6 active expiries admitted; GOLD also gets a 7th active expiry and an expired contract.
    let mut gold_7th_id = 0_u64;
    let mut gold_expired_id = 0_u64;
    for sym in MCX_MAJOR_FUTURE_UNDERLYINGS {
        for exp in [EXP_1, EXP_2, EXP_3, EXP_4, EXP_5, EXP_6] {
            let id = next_id;
            next_id += 1;
            contracts.push(contract_future(
                id,
                CSV_EXCHANGE_MCX,
                CSV_INSTRUMENT_FUTCOM,
                sym,
                exp,
                100,
            ));
            valid_selected.push(sub(id, ExchangeSegment::McxComm));
            valid_candles.push(CandleContractRow {
                security_id: i64::try_from(id).expect("fits i64"),
                segment: "MCX_COMM".to_owned(),
                contract: Some(future_label(sym, exp)),
            });
        }
        if sym == "GOLD" {
            gold_7th_id = next_id;
            next_id += 1;
            contracts.push(contract_future(
                gold_7th_id,
                CSV_EXCHANGE_MCX,
                CSV_INSTRUMENT_FUTCOM,
                "GOLD",
                EXP_7,
                100,
            ));
            gold_expired_id = next_id;
            next_id += 1;
            contracts.push(contract_future(
                gold_expired_id,
                CSV_EXCHANGE_MCX,
                CSV_INSTRUMENT_FUTCOM,
                "GOLD",
                EXPIRED,
                100,
            ));
        }
    }

    // All 10 Major MCX Options: 2-leg stub (skipped), real current expiry (4 legs), next-month expiry (4 legs), expired leg.
    let mut crude_next_opt_id = 0_u64;
    let mut crude_expired_opt_id = 0_u64;
    for sym in MCX_MAJOR_OPTION_UNDERLYINGS {
        // Thin 2-leg stub (< MIN_LEGS_FOR_A_REAL_EXPIRY = 4) must be skipped for current expiry.
        for leg in ["CE", "PE"] {
            contracts.push(contract_option(
                next_id,
                CSV_EXCHANGE_MCX,
                CSV_INSTRUMENT_OPTFUT,
                sym,
                STUB_EXP,
                600_000,
                leg,
                100,
            ));
            next_id += 1;
        }
        // Current real expiry (4 legs).
        for strike in [600_000_i64, 610_000] {
            for leg in ["CE", "PE"] {
                let id = next_id;
                next_id += 1;
                contracts.push(contract_option(
                    id,
                    CSV_EXCHANGE_MCX,
                    CSV_INSTRUMENT_OPTFUT,
                    sym,
                    EXP_1,
                    strike,
                    leg,
                    100,
                ));
                valid_selected.push(sub(id, ExchangeSegment::McxComm));
                valid_candles.push(CandleContractRow {
                    security_id: i64::try_from(id).expect("fits i64"),
                    segment: "MCX_COMM".to_owned(),
                    contract: Some(contract_label(sym, EXP_1, strike, leg)),
                });
            }
        }
        // Next-month expiry (4 legs).
        for strike in [600_000_i64, 610_000] {
            for leg in ["CE", "PE"] {
                let id = next_id;
                next_id += 1;
                contracts.push(contract_option(
                    id,
                    CSV_EXCHANGE_MCX,
                    CSV_INSTRUMENT_OPTFUT,
                    sym,
                    EXP_2,
                    strike,
                    leg,
                    100,
                ));
                if sym == "CRUDEOIL" && crude_next_opt_id == 0 {
                    crude_next_opt_id = id;
                }
            }
        }
        if sym == "CRUDEOIL" {
            crude_expired_opt_id = next_id;
            next_id += 1;
            contracts.push(contract_option(
                crude_expired_opt_id,
                CSV_EXCHANGE_MCX,
                CSV_INSTRUMENT_OPTFUT,
                "CRUDEOIL",
                EXPIRED,
                600_000,
                "CE",
                100,
            ));
        }
    }

    // Hostile contracts in the artifact:
    // - Unauthorized MCX FUTCOM + OPTFUT (CARDAMOM, GOLDMINI)
    let cardamom_fut_id = next_id;
    next_id += 1;
    contracts.push(contract_future(
        cardamom_fut_id,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_FUTCOM,
        "CARDAMOM",
        EXP_1,
        100,
    ));
    let cardamom_opt_id = next_id;
    next_id += 1;
    for leg in ["CE", "PE"] {
        for strike in [100_000_i64, 110_000] {
            contracts.push(contract_option(
                next_id,
                CSV_EXCHANGE_MCX,
                CSV_INSTRUMENT_OPTFUT,
                "CARDAMOM",
                EXP_1,
                strike,
                leg,
                100,
            ));
            next_id += 1;
        }
    }
    contracts.push(contract_option(
        cardamom_opt_id,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_OPTFUT,
        "CARDAMOM",
        EXP_1,
        100_000,
        "CE",
        100,
    ));

    // - ALL 10 futures-only MCX majors listed as OPTFUT
    let mut fut_only_opt_ids: Vec<u64> = Vec::with_capacity(FUTURES_ONLY_MCX_UNDERLYINGS.len());
    for sym in FUTURES_ONLY_MCX_UNDERLYINGS {
        let first = next_id;
        fut_only_opt_ids.push(first);
        for strike in [25_000_i64, 26_000] {
            for leg in ["CE", "PE"] {
                contracts.push(contract_option(
                    next_id,
                    CSV_EXCHANGE_MCX,
                    CSV_INSTRUMENT_OPTFUT,
                    sym,
                    EXP_1,
                    strike,
                    leg,
                    100,
                ));
                next_id += 1;
            }
        }
    }

    // - Unauthorized BSE options (4-leg BANKEX OPTIDX chain, RELIANCE OPTSTK)
    let bse_optidx_id = next_id;
    for strike in [5_500_000_i64, 5_550_000] {
        for leg in ["CE", "PE"] {
            contracts.push(contract_option(
                next_id,
                CSV_EXCHANGE_BSE,
                CSV_INSTRUMENT_OPTIDX,
                "BANKEX",
                EXP_1,
                strike,
                leg,
                30,
            ));
            next_id += 1;
        }
    }
    let bse_optstk_id = next_id;
    next_id += 1;
    contracts.push(contract_option(
        bse_optstk_id,
        CSV_EXCHANGE_BSE,
        CSV_INSTRUMENT_OPTSTK,
        "RELIANCE",
        EXP_1,
        130_000,
        "PE",
        500,
    ));

    // - Ambiguous live cross-class collision on MCX (live FUTCOM + live OPTFUT sharing an ID).
    let ambig_mcx_id = next_id;
    contracts.push(contract_future(
        ambig_mcx_id,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_FUTCOM,
        "GOLD",
        EXP_1,
        100,
    ));
    contracts.push(contract_option(
        ambig_mcx_id,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_OPTFUT,
        "GOLD",
        EXP_1,
        7_500_000,
        "CE",
        100,
    ));

    // --- Layer 1: valid selection passes with ZERO refusals ---
    let clean_l1 = check_selected_expiries(&valid_selected, &contracts, TODAY);
    assert!(
        clean_l1.refused.is_empty(),
        "valid selection failed L1: {clean_l1:?}"
    );
    assert_eq!(clean_l1.checked, valid_selected.len());

    // Expiry-day check (TODAY == EXP_1): MCX OPTFUT stays current on expiry day!
    let expiry_day_l1 = check_selected_expiries(&valid_selected, &contracts, EXP_1);
    assert!(
        expiry_day_l1.refused.is_empty(),
        "MCX OPTFUT and futures must pass L1 on their own expiry day: {expiry_day_l1:?}"
    );

    // --- Layer 1: every hostile class is strictly refused fail-closed ---
    let mut hostile_selected: Vec<SubscribeInstrument> = vec![
        sub(cardamom_fut_id, ExchangeSegment::McxComm),
        sub(cardamom_opt_id, ExchangeSegment::McxComm),
        sub(gold_7th_id, ExchangeSegment::McxComm),
        sub(crude_next_opt_id, ExchangeSegment::McxComm),
        sub(gold_expired_id, ExchangeSegment::McxComm),
        sub(crude_expired_opt_id, ExchangeSegment::McxComm),
        sub(bse_optidx_id, ExchangeSegment::BseFno),
        sub(bse_optstk_id, ExchangeSegment::BseFno),
        sub(ambig_mcx_id, ExchangeSegment::McxComm),
    ];
    for &id in &fut_only_opt_ids {
        hostile_selected.push(sub(id, ExchangeSegment::McxComm));
    }

    let hostile_l1 = check_selected_expiries(&hostile_selected, &contracts, TODAY);
    assert_eq!(
        hostile_l1.refused.len(),
        hostile_selected.len(),
        "EVERY hostile contract must be refused by Layer 1: {hostile_l1:?}"
    );
    assert_eq!(
        hostile_l1.expired, 2,
        "expired GOLD future + expired CRUDEOIL option"
    );
    assert_eq!(
        hostile_l1.off_expiry, 2,
        "7th GOLD future + next-month CRUDEOIL option"
    );
    assert_eq!(
        hostile_l1.unknown, 15,
        "2 CARDAMOM + 10 futures-only MCX OPTFUT + 2 unauthorized BSE options + 1 ambiguous MCX"
    );

    // `enforce_subscribe_expiry_scope` strips every hostile contract from a mixed selection.
    let mut mixed_sel = ContractSelection {
        instruments: valid_selected
            .iter()
            .copied()
            .chain(hostile_selected.iter().copied())
            .collect(),
        commodity_futures: 120 + 2,
        commodity_options: 40 + 1,
        ..Default::default()
    };
    let enforced = enforce_subscribe_expiry_scope(&mut mixed_sel, &contracts, TODAY);
    assert_eq!(enforced.refused.len(), hostile_selected.len());
    assert_eq!(mixed_sel.refused_off_expiry, hostile_selected.len());
    assert_eq!(mixed_sel.instruments.len(), valid_selected.len());
    assert_eq!(mixed_sel.commodity_options, 40);

    // --- Layer 2: full valid MCX + NSE + BSE SENSEX candles classify as Clean ---
    let index = build_expiry_index(&contracts, TODAY, None);
    let (counts_clean, sample_clean) = classify_candle_contracts(&valid_candles, &index, TODAY);
    assert_eq!(sample_clean, None);
    assert_eq!(counts_clean.contracts_checked, valid_candles.len());
    assert_eq!(counts_clean.violations(), 0);
    assert_eq!(counts_clean.unverifiable(), 0);
    assert_eq!(
        classify_expiry_scope(ExpiryScopeInputs {
            artifact_read: true,
            rows_read_ok: true,
            truncated: false,
            live_not_final: None,
            counts: counts_clean,
        }),
        (ExpiryScopeVerdict::Clean, "all_current_expiry")
    );

    // Row-order independence in Layer 2.
    let mut rev_candles = valid_candles.clone();
    rev_candles.reverse();
    let (counts_rev, sample_rev) = classify_candle_contracts(&rev_candles, &index, TODAY);
    assert_eq!(counts_rev, counts_clean);
    assert_eq!(sample_rev, sample_clean);

    // --- Layer 2: every hostile stored candle fails closed (NEVER Clean!) ---
    let l2_hostile_cases: Vec<(&str, CandleContractRow, ExpiryScopeVerdict)> = vec![
        (
            "unauthorized MCX FUTCOM even with forged GOLD label",
            CandleContractRow {
                security_id: i64::try_from(cardamom_fut_id).expect("fits i64"),
                segment: "MCX_COMM".to_owned(),
                contract: Some(future_label("GOLD", EXP_1)),
            },
            ExpiryScopeVerdict::Partial,
        ),
        (
            "unauthorized MCX OPTFUT (CARDAMOM)",
            CandleContractRow {
                security_id: i64::try_from(cardamom_opt_id).expect("fits i64"),
                segment: "MCX_COMM".to_owned(),
                contract: Some(contract_label("CARDAMOM", EXP_1, 100_000, "CE")),
            },
            ExpiryScopeVerdict::Partial,
        ),
        (
            "futures-only MCX as OPTFUT (ALUMINI)",
            CandleContractRow {
                security_id: i64::try_from(fut_only_opt_ids[0]).expect("fits i64"),
                segment: "MCX_COMM".to_owned(),
                contract: Some(contract_label(
                    FUTURES_ONLY_MCX_UNDERLYINGS[0],
                    EXP_1,
                    25_000,
                    "CE",
                )),
            },
            ExpiryScopeVerdict::Partial,
        ),
        (
            "7th active MCX future expiry",
            CandleContractRow {
                security_id: i64::try_from(gold_7th_id).expect("fits i64"),
                segment: "MCX_COMM".to_owned(),
                contract: Some(future_label("GOLD", EXP_7)),
            },
            ExpiryScopeVerdict::Violation,
        ),
        (
            "next-month MCX OPTFUT",
            CandleContractRow {
                security_id: i64::try_from(crude_next_opt_id).expect("fits i64"),
                segment: "MCX_COMM".to_owned(),
                contract: Some(contract_label("CRUDEOIL", EXP_2, 600_000, "CE")),
            },
            ExpiryScopeVerdict::Violation,
        ),
        (
            "expired MCX FUTCOM",
            CandleContractRow {
                security_id: i64::try_from(gold_expired_id).expect("fits i64"),
                segment: "MCX_COMM".to_owned(),
                contract: Some(future_label("GOLD", EXPIRED)),
            },
            ExpiryScopeVerdict::Violation,
        ),
        (
            "expired MCX OPTFUT",
            CandleContractRow {
                security_id: i64::try_from(crude_expired_opt_id).expect("fits i64"),
                segment: "MCX_COMM".to_owned(),
                contract: Some(contract_label("CRUDEOIL", EXPIRED, 600_000, "CE")),
            },
            ExpiryScopeVerdict::Violation,
        ),
        (
            "unauthorized BSE option (BANKEX -> unverifiable)",
            CandleContractRow {
                security_id: i64::try_from(bse_optidx_id).expect("fits i64"),
                segment: "BSE_FNO".to_owned(),
                contract: Some(contract_label("BANKEX", EXP_1, 5_500_000, "CE")),
            },
            ExpiryScopeVerdict::Partial,
        ),
        (
            "ambiguous live MCX FUTCOM+OPTFUT collision",
            CandleContractRow {
                security_id: i64::try_from(ambig_mcx_id).expect("fits i64"),
                segment: "MCX_COMM".to_owned(),
                contract: Some(future_label("GOLD", EXP_1)),
            },
            ExpiryScopeVerdict::Partial,
        ),
    ];

    let mut probe = valid_candles;
    for (label, bad_row, expected_verdict) in l2_hostile_cases {
        probe.push(bad_row);
        let (counts, _) = classify_candle_contracts(&probe, &index, TODAY);
        probe.pop();
        let (verdict, reason) = classify_expiry_scope(ExpiryScopeInputs {
            artifact_read: true,
            rows_read_ok: true,
            truncated: false,
            live_not_final: None,
            counts,
        });
        assert_eq!(
            verdict, expected_verdict,
            "Layer-2 failed for `{label}`: got ({verdict:?}, {reason:?}), counts={counts:?}"
        );
        assert_ne!(
            verdict,
            ExpiryScopeVerdict::Clean,
            "`{label}` must NEVER read Clean"
        );
    }
}

#[test]
fn test_wave47_contract_clock_book_mcx_summer_winter_nse_preserved_and_order_independent_ambiguity()
{
    const { assert!(is_contract_segment(ExchangeSegment::McxComm)) };
    const { assert!(is_contract_segment(ExchangeSegment::NseFno)) };
    const { assert!(is_contract_segment(ExchangeSegment::BseFno)) };
    const { assert!(!is_contract_segment(ExchangeSegment::IdxI)) };
    const { assert!(!is_contract_segment(ExchangeSegment::NseEquity)) };

    // Summer day (2026-07-15) with expiry in winter (2026-11-26) -> cross-DST close_today vs expiry_close!
    const SUMMER_DAY: u32 = 2026_0715;
    const WINTER_EXP: u32 = 2026_1126;
    // Winter day (2026-12-16) with expiry in summer (2027-03-25) -> cross-DST!
    const WINTER_DAY: u32 = 2026_1216;
    const SUMMER_EXP: u32 = 2027_0325;

    let summer_mid = ist_midnight_secs(SUMMER_DAY).expect("summer midnight");
    let summer_day_num = summer_mid.div_euclid(SECS_PER_DAY_I64);
    let winter_exp_mid = ist_midnight_secs(WINTER_EXP).expect("winter exp midnight");

    let winter_mid = ist_midnight_secs(WINTER_DAY).expect("winter midnight");
    let winter_day_num = winter_mid.div_euclid(SECS_PER_DAY_I64);
    let summer_exp_mid = ist_midnight_secs(SUMMER_EXP).expect("summer exp midnight");

    // 1. All 20 MCX futures and all 10 MCX options resolve 23:30 summer / 23:55 winter + cross-DST expiry.
    let mut summer_rows: Vec<ContractRow> = Vec::new();
    let mut winter_rows: Vec<ContractRow> = Vec::new();
    let mut next_id: u64 = 200_000;
    let mut mcx_keys: Vec<(u64, ExchangeSegment)> = Vec::new();

    for sym in MCX_MAJOR_FUTURE_UNDERLYINGS {
        let id = next_id;
        next_id += 1;
        summer_rows.push(contract_future(
            id,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            sym,
            WINTER_EXP,
            100,
        ));
        winter_rows.push(contract_future(
            id,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            sym,
            SUMMER_EXP,
            100,
        ));
        mcx_keys.push((id, ExchangeSegment::McxComm));
    }
    for sym in MCX_MAJOR_OPTION_UNDERLYINGS {
        let id = next_id;
        next_id += 1;
        summer_rows.push(contract_option(
            id,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            sym,
            WINTER_EXP,
            600_000,
            "CE",
            100,
        ));
        winter_rows.push(contract_option(
            id,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            sym,
            SUMMER_EXP,
            600_000,
            "CE",
            100,
        ));
        mcx_keys.push((id, ExchangeSegment::McxComm));
    }

    // NSE expiring index (15:30) + NSE non-expiring stock (15:45) + BSE SENSEX expiring future (15:30)
    // + BSE SENSEX non-expiring option (15:45) + unauthorized BSE BANKEX option (VenueNotCovered).
    let nse_expiring_idx_id = 300_001_u64;
    let nse_stock_id = 300_002_u64;
    let bse_sensex_id = 300_003_u64;
    let unauth_mcx_id = 300_004_u64;
    let fut_only_mcx_opt_id = 300_005_u64;
    let bse_opt_id = 300_006_u64;
    let bse_sensex_opt_id = 300_007_u64;

    winter_rows.extend([
        contract_option(
            nse_expiring_idx_id,
            CSV_EXCHANGE_NSE,
            CSV_INSTRUMENT_OPTIDX,
            "NIFTY",
            WINTER_DAY,
            2_450_000,
            "CE",
            75,
        ),
        contract_option(
            nse_stock_id,
            CSV_EXCHANGE_NSE,
            CSV_INSTRUMENT_OPTSTK,
            "RELIANCE",
            SUMMER_EXP,
            130_000,
            "PE",
            500,
        ),
        contract_future(
            bse_sensex_id,
            CSV_EXCHANGE_BSE,
            CSV_INSTRUMENT_FUTIDX,
            "SENSEX",
            WINTER_DAY,
            20,
        ),
        contract_future(
            unauth_mcx_id,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            "CARDAMOM",
            SUMMER_EXP,
            100,
        ),
        contract_option(
            fut_only_mcx_opt_id,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            "ALUMINIUM",
            SUMMER_EXP,
            25_000,
            "CE",
            5_000,
        ),
        contract_option(
            bse_opt_id,
            CSV_EXCHANGE_BSE,
            CSV_INSTRUMENT_OPTIDX,
            "BANKEX",
            SUMMER_EXP,
            5_500_000,
            "CE",
            30,
        ),
        contract_option(
            bse_sensex_opt_id,
            CSV_EXCHANGE_BSE,
            CSV_INSTRUMENT_OPTIDX,
            "SENSEX",
            SUMMER_EXP,
            8_000_000,
            "CE",
            20,
        ),
    ]);

    let summer_book = ContractClockBook::new();
    assert!(summer_book.publish(&summer_rows, SUMMER_DAY, SessionKind::Regular));
    for &key in &mcx_keys {
        let clk = summer_book
            .clock(key, summer_day_num)
            .expect("summer MCX clock");
        assert_eq!(
            clk.close_today_ist_secs,
            summer_mid + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
            "summer MCX must close at 23:30 IST"
        );
        assert_eq!(
            clk.expiry_close_ist_secs,
            winter_exp_mid + i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
            "winter expiry must resolve 23:55 IST even when queried in summer"
        );
    }
    // Entry gate at summer 23:30 boundary.
    let sample_mcx = mcx_keys[0];
    assert_eq!(
        summer_book.entry_refusal(
            sample_mcx,
            summer_day_num,
            summer_mid + 23 * 3_600 + 29 * 60,
            summer_mid + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST)
        ),
        None
    );
    assert!(matches!(
        summer_book.entry_refusal(
            sample_mcx,
            summer_day_num,
            summer_mid + 23 * 3_600 + 29 * 60,
            summer_mid + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST) + 1
        ),
        Some(EntryRefusal::Closing(_))
    ));

    let winter_book = ContractClockBook::new();
    assert!(winter_book.publish(&winter_rows, WINTER_DAY, SessionKind::Regular));
    for &key in &mcx_keys {
        let clk = winter_book
            .clock(key, winter_day_num)
            .expect("winter MCX clock");
        assert_eq!(
            clk.close_today_ist_secs,
            winter_mid + i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
            "winter MCX must close at 23:55 IST"
        );
        assert_eq!(
            clk.expiry_close_ist_secs,
            summer_exp_mid + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
            "summer expiry must resolve 23:30 IST even when queried in winter"
        );
    }
    // NSE 15:30 expiring index & 15:45 regular stock & BSE SENSEX preserved cleanly.
    assert_eq!(
        winter_book
            .clock(
                (nse_expiring_idx_id, ExchangeSegment::NseFno),
                winter_day_num
            )
            .expect("NSE expiring idx")
            .close_today_ist_secs,
        winter_mid + 15 * 3_600 + 30 * 60
    );
    assert_eq!(
        winter_book
            .clock((nse_stock_id, ExchangeSegment::NseFno), winter_day_num)
            .expect("NSE stock")
            .close_today_ist_secs,
        winter_mid + 15 * 3_600 + 45 * 60
    );
    assert_eq!(
        winter_book
            .clock((bse_sensex_id, ExchangeSegment::BseFno), winter_day_num)
            .expect("BSE SENSEX expiring")
            .close_today_ist_secs,
        winter_mid + 15 * 3_600 + 30 * 60
    );
    assert_eq!(
        winter_book
            .clock((bse_sensex_opt_id, ExchangeSegment::BseFno), winter_day_num)
            .expect("BSE SENSEX non-expiring option")
            .close_today_ist_secs,
        winter_mid + 15 * 3_600 + 45 * 60
    );
    // Unauthorized MCX, futures-only MCX option, and unauthorized BSE option fail closed with VenueNotCovered.
    for (id, seg) in [
        (unauth_mcx_id, ExchangeSegment::McxComm),
        (fut_only_mcx_opt_id, ExchangeSegment::McxComm),
        (bse_opt_id, ExchangeSegment::BseFno),
    ] {
        assert_eq!(
            winter_book.clock((id, seg), winter_day_num),
            Err(ClockUnknown::Refused(CloseRefusal::VenueNotCovered))
        );
    }
    // Special/Unknown session & expired MCX fail closed via clock_of_row.
    let sample_mcx_row = &winter_rows[0];
    assert_eq!(
        clock_of_row(sample_mcx_row, WINTER_DAY, SessionKind::Special),
        Err(CloseRefusal::SpecialSession)
    );
    assert_eq!(
        clock_of_row(sample_mcx_row, WINTER_DAY, SessionKind::Unknown),
        Err(CloseRefusal::CalendarUnknown)
    );
    let expired_gold = contract_future(
        399_999,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_FUTCOM,
        "GOLD",
        2026_1210,
        100,
    );
    assert_eq!(
        clock_of_row(&expired_gold, WINTER_DAY, SessionKind::Regular),
        Err(CloseRefusal::Expired)
    );

    // 2. Order-independent live-vs-live ambiguity and expired-vs-live precedence on MCX.
    let key_ambig = (400_001_u64, ExchangeSegment::McxComm);
    let live_gold_1 = contract_future(
        400_001,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_FUTCOM,
        "GOLD",
        2027_0128,
        100,
    );
    let live_gold_2 = contract_future(
        400_001,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_FUTCOM,
        "GOLD",
        2027_0225,
        100,
    );
    let live_gold_opt = contract_option(
        400_001,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_OPTFUT,
        "GOLD",
        2027_0128,
        7_500_000,
        "CE",
        100,
    );
    let live_cardamom = contract_future(
        400_001,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_FUTCOM,
        "CARDAMOM",
        2027_0128,
        100,
    );
    let expired_cardamom = contract_future(
        400_001,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_FUTCOM,
        "CARDAMOM",
        2026_1210,
        100,
    );
    let expired_gold_same_id = contract_future(
        400_001,
        CSV_EXCHANGE_MCX,
        CSV_INSTRUMENT_FUTCOM,
        "GOLD",
        2026_1210,
        100,
    );

    // All 6 permutations of [live_1, live_2, expired] + live FUTCOM/OPTFUT + live authorized/unauthorized -> Ambiguous!
    let ambig_orders = [
        vec![live_gold_1.clone(), live_gold_2.clone()],
        vec![live_gold_2.clone(), live_gold_1.clone()],
        vec![
            expired_gold_same_id.clone(),
            live_gold_1.clone(),
            live_gold_2.clone(),
        ],
        vec![
            live_gold_1.clone(),
            expired_gold_same_id.clone(),
            live_gold_2.clone(),
        ],
        vec![
            live_gold_1.clone(),
            live_gold_2.clone(),
            expired_gold_same_id.clone(),
        ],
        vec![
            live_gold_2.clone(),
            live_gold_1.clone(),
            expired_gold_same_id.clone(),
        ],
        vec![live_gold_1.clone(), live_gold_opt.clone()],
        vec![live_gold_opt.clone(), live_gold_1.clone()],
        vec![live_gold_1.clone(), live_cardamom.clone()],
        vec![live_cardamom.clone(), live_gold_1.clone()],
    ];
    for perm in &ambig_orders {
        let b = ContractClockBook::new();
        assert!(b.publish(perm, WINTER_DAY, SessionKind::Regular));
        assert_eq!(
            b.clock(key_ambig, winter_day_num),
            Err(ClockUnknown::Ambiguous),
            "live-vs-live MCX collision must be order-independently Ambiguous"
        );
    }

    // Expired unauthorized or expired authorized row never poisons a live authorized MCX row in either order.
    let expected_gold_clk =
        clock_of_row(&live_gold_1, WINTER_DAY, SessionKind::Regular).expect("live gold clock");
    for perm in [
        vec![expired_cardamom.clone(), live_gold_1.clone()],
        vec![live_gold_1.clone(), expired_cardamom],
        vec![expired_gold_same_id.clone(), live_gold_1.clone()],
        vec![live_gold_1, expired_gold_same_id],
    ] {
        let b = ContractClockBook::new();
        assert!(b.publish(&perm, WINTER_DAY, SessionKind::Regular));
        assert_eq!(b.clock(key_ambig, winter_day_num), Ok(expected_gold_clk));
    }

    // 3. `contract_clock_check::judge_last_trades` isolates MCX from NSE and checks summer vs winter closes.
    let summer_refs: Vec<&ContractRow> = summer_rows.iter().collect();
    let summer_clean_trades: Vec<LastTrade> = vec![(
        sample_mcx,
        summer_mid + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST) - 1,
    )];
    let summer_rep = judge_last_trades(
        &summer_refs,
        &summer_clean_trades,
        SUMMER_DAY,
        SessionKind::Regular,
    );
    assert_eq!(summer_rep.verdict, ClockVerdict::Clean);
    assert_eq!(
        summer_rep.mcx_group,
        Some((
            summer_mid + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST) - 1,
            summer_mid + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
        ))
    );
    let summer_late_trades: Vec<LastTrade> = vec![(
        sample_mcx,
        summer_mid + i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST) + LATE_TRADE_GRACE_SECS + 1,
    )];
    assert_eq!(
        judge_last_trades(
            &summer_refs,
            &summer_late_trades,
            SUMMER_DAY,
            SessionKind::Regular
        )
        .verdict,
        ClockVerdict::LateTrades
    );

    let winter_refs: Vec<&ContractRow> = winter_rows.iter().collect();
    let winter_clean_trades: Vec<LastTrade> = vec![
        (
            (nse_expiring_idx_id, ExchangeSegment::NseFno),
            winter_mid + 15 * 3_600 + 30 * 60 - 1,
        ),
        (
            (nse_stock_id, ExchangeSegment::NseFno),
            winter_mid + 15 * 3_600 + 45 * 60 - 1,
        ),
        (
            sample_mcx,
            winter_mid + i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST) - 1,
        ),
    ];
    let winter_rep = judge_last_trades(
        &winter_refs,
        &winter_clean_trades,
        WINTER_DAY,
        SessionKind::Regular,
    );
    assert_eq!(winter_rep.verdict, ClockVerdict::Clean);
    assert_eq!(
        winter_rep.mcx_group,
        Some((
            winter_mid + i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST) - 1,
            winter_mid + i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
        ))
    );
    let ambig_refs: Vec<&ContractRow> = ambig_orders[0].iter().collect();
    let ambig_rep = judge_last_trades(
        &ambig_refs,
        &[(key_ambig, winter_mid + 23 * 3_600 + 50 * 60)],
        WINTER_DAY,
        SessionKind::Regular,
    );
    assert_eq!(ambig_rep.verdict, ClockVerdict::NotJudged);
    assert_eq!(ambig_rep.unknown_contracts, 1);

    // 4. TickGapDetector Choice B segment session end & live-lane cadence floor / attach warmup.
    assert_eq!(
        segment_session_end_secs_ist(ExchangeSegment::McxComm, ymd(2026, 7, 15)),
        MCX_CLOSE_SUMMER_SECS_OF_DAY_IST
    );
    assert_eq!(
        segment_session_end_secs_ist(ExchangeSegment::McxComm, ymd(2026, 12, 16)),
        MCX_CLOSE_WINTER_SECS_OF_DAY_IST
    );
    assert_eq!(
        segment_session_end_secs_ist(ExchangeSegment::NseFno, ymd(2026, 12, 16)),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
    let cfg = DetectorConfig::live_lane();
    assert_eq!(
        cfg.judged_cadence_millis(ExchangeSegment::McxComm, 5_000),
        LIVE_FNO_CADENCE_FLOOR_MILLIS
    );
    assert!(cfg.in_attach_warmup(
        ExchangeSegment::McxComm,
        Some(10_000),
        10_000 + LIVE_ATTACH_WARMUP_MILLIS - 1
    ));
    assert!(!cfg.in_attach_warmup(
        ExchangeSegment::McxComm,
        Some(10_000),
        10_000 + LIVE_ATTACH_WARMUP_MILLIS
    ));
}
