//! Wave 49 cross-module regression tests for `tickvault-common`.
//!
//! Covers:
//! - Winter/year-boundary `Dec 31 -> Jan 1` MCX Choice B session windows,
//!   midnight spillover, archive session day rollover, and summer DST mutant boundaries.
//! - `FlowDay::total_of` public API parity with `line_of` across multi-minute
//!   sessions, year-boundary day rollover, missing contracts, and invalid keys.
//! - Cross-module calendar/special-days/expiry-shift/market-halt/owner-control/
//!   movers-wire/ingest-shed invariants.

use std::sync::Arc;

use chrono::{NaiveDate, Weekday};
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_EQ, EXCHANGE_SEGMENT_NSE_FNO,
    SCHEDULED_DAILY_STOP_SESSION_SECS_IST,
};
use tickvault_common::expiry_days::{ExpiryShift, expiry_shift, trading_day_on_or_before};
use tickvault_common::ingest_shed::{ShedLevel, decide_shed_level_with_runway, runway_sessions};
use tickvault_common::market_halt::{
    HaltDay, HaltRuleConfig, HaltRules, HaltSource, HaltState, HaltSwitch, MarketHaltConfig,
};
use tickvault_common::moneyness::{Moneyness, OptionLeg};
use tickvault_common::operator_movers_universe::{
    ListedStock, MoversUniverse, PriceRow, UNIVERSE_DEFAULT_WINDOW_SECS, UNIVERSE_FORMAT_VERSION,
    UNIVERSE_IST_OFFSET_SECS, UNIVERSE_NSE_EQ_SEGMENT_CODE, UniversePrices, ist_date_of_epoch,
    select,
};
use tickvault_common::operator_movers_wire::{BridgeError, SELECTION_LIMIT, SourceStatus};
use tickvault_common::operator_stock_movers_wire::{
    FILTERED_PROTOCOL_VERSION, Filter, MembershipStatus, MoversCategory, MtfCoverage, Outcome,
    Reply, Snapshot,
};
use tickvault_common::option_chain::flow::day::{FlowDay, MAX_KEPT};
use tickvault_common::option_chain::flow::{FlowMinute, FlowTotal};
use tickvault_common::option_chain::{ChainRow, ChainSnapshot, OpenInterest, Unknown};
use tickvault_common::owner_control::{LoadedDoc, read_doc};
use tickvault_common::session_window::{
    WindowVerdict, archive_session_day, check_persist_window_for_segment,
    nanos_in_session_window_for_segment, session_secs_since_trading_day_midnight,
};
use tickvault_common::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};
use tickvault_common::trading_calendar::TradingCalendar;

fn ist_secs(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
    NaiveDate::from_ymd_opt(y, m, d)
        .expect("valid date")
        .and_hms_opt(hh, mm, ss)
        .expect("valid hms")
        .and_utc()
        .timestamp()
}

fn ist_nanos(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
    ist_secs(y, m, d, hh, mm, ss) * 1_000_000_000
}

fn make_chain_row(
    security_id: u64,
    segment: u8,
    last_paise: i64,
    buyer: u32,
    seller: u32,
    not_known: u32,
) -> ChainRow {
    ChainRow {
        security_id,
        segment,
        contract: Arc::from("NIFTY-31Dec2026-24500-CE"),
        leg: OptionLeg::Ce,
        strike_paise: 2_450_000,
        expiry_ymd: 20_261_231,
        lot: Some(75),
        lot_in_doubt: false,
        watched: true,
        last_paise: Some(last_paise),
        last_trade_ist_secs: None,
        bid_paise: None,
        ask_paise: None,
        open_interest: OpenInterest::NotHeard,
        open_interest_change: Err(Unknown::NotWorkedOut),
        day_volume: None,
        updated_ist_ns: None,
        spot_then_paise: None,
        class: Moneyness::Atm,
        steps_from_money: Some(0),
        steps_above_money: Some(0),
        differs_from_grid: false,
        greeks: Err(Unknown::NotWorkedOut),
        flow: Ok(FlowMinute {
            buyer,
            seller,
            not_known,
        }),
    }
}

fn base_trading_config() -> TradingConfig {
    TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "15:30:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![],
        nse_mock_trading_dates: vec![],
    }
}

#[test]
fn test_wave49_winter_year_boundary_dec31_to_jan1_mcx_session_window_and_rollover() {
    // Across ordinary and leap year boundaries (Dec 31 -> Jan 1), US DST is in winter:
    // MCX persist window is [09:00, 23:59) IST and arrival grace spills into Jan 1 [00:00, 00:03).
    for (year, next_year) in [(2026, 2027), (2027, 2028), (2028, 2029)] {
        let dec31_last_in = ist_nanos(year, 12, 31, 23, 58, 59);
        let dec31_first_out = ist_nanos(year, 12, 31, 23, 59, 0);
        let jan1_spill_in = ist_nanos(next_year, 1, 1, 0, 2, 59);
        let jan1_spill_out = ist_nanos(next_year, 1, 1, 0, 3, 0);
        let jan1_open = ist_nanos(next_year, 1, 1, 9, 0, 0);

        assert!(nanos_in_session_window_for_segment(
            dec31_last_in,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(!nanos_in_session_window_for_segment(
            dec31_first_out,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(!nanos_in_session_window_for_segment(
            jan1_spill_in,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(nanos_in_session_window_for_segment(
            jan1_open,
            EXCHANGE_SEGMENT_MCX_COMM
        ));

        // Year-boundary winter spillover: Dec 31 23:58:59 tick received at Jan 1 00:02:59 is InWindow;
        // at Jan 1 00:03:00 is ReceivedAtOutOfWindow; Dec 31 23:59:00 tick is TsOutOfWindow.
        assert_eq!(
            check_persist_window_for_segment(
                dec31_last_in,
                jan1_spill_in,
                EXCHANGE_SEGMENT_MCX_COMM
            ),
            WindowVerdict::InWindow
        );
        assert_eq!(
            check_persist_window_for_segment(
                dec31_last_in,
                jan1_spill_out,
                EXCHANGE_SEGMENT_MCX_COMM
            ),
            WindowVerdict::ReceivedAtOutOfWindow
        );
        assert_eq!(
            check_persist_window_for_segment(
                dec31_first_out,
                jan1_spill_in,
                EXCHANGE_SEGMENT_MCX_COMM
            ),
            WindowVerdict::TsOutOfWindow
        );

        // Archive session day maps Jan 1 00:35 IST back to Dec 31, and 08:00 IST to Jan 1.
        let dec31 = NaiveDate::from_ymd_opt(year, 12, 31).expect("dec31");
        let jan1 = NaiveDate::from_ymd_opt(next_year, 1, 1).expect("jan1");
        assert_eq!(archive_session_day(jan1, 35 * 60), dec31);
        assert_eq!(archive_session_day(jan1, 8 * 3_600 - 1), dec31);
        assert_eq!(archive_session_day(jan1, 8 * 3_600), jan1);
        assert_eq!(
            session_secs_since_trading_day_midnight(35 * 60),
            SCHEDULED_DAILY_STOP_SESSION_SECS_IST
        );
        assert_eq!(
            session_secs_since_trading_day_midnight(8 * 3_600),
            8 * 3_600
        );
    }

    // Summer DST dates: [09:00, 23:34) IST with zero midnight spillover.
    for (month, day, next_day) in [(6, 16, 17), (7, 15, 16)] {
        let ts_in = ist_nanos(2026, month, day, 23, 33, 59);
        let ts_out = ist_nanos(2026, month, day, 23, 34, 0);
        let next_midnight_rx = ist_nanos(2026, month, next_day, 0, 0, 1);

        assert!(nanos_in_session_window_for_segment(
            ts_in,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(!nanos_in_session_window_for_segment(
            ts_out,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert_eq!(
            check_persist_window_for_segment(ts_in, next_midnight_rx, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::ReceivedAtOutOfWindow
        );
    }

    // Non-MCX segment keeps regular [09:00, 15:45) even on Dec 31.
    assert!(nanos_in_session_window_for_segment(
        ist_nanos(2026, 12, 31, 15, 44, 59),
        EXCHANGE_SEGMENT_NSE_EQ
    ));
    assert!(!nanos_in_session_window_for_segment(
        ist_nanos(2026, 12, 31, 15, 45, 0),
        EXCHANGE_SEGMENT_NSE_EQ
    ));
}

#[test]
fn test_wave49_flow_day_total_of_matches_line_of_across_year_boundary_and_invalid_keys() {
    let snap = |minute_ist_secs: i64, rows: Vec<ChainRow>| ChainSnapshot {
        minute_ist_secs,
        built_ist_ns: 0,
        since_ist_ns: None,
        packets_missed: 0,
        unplaced: 0,
        old_after_secs: 5,
        groups: Vec::new(),
        rows,
    };

    let dec31_m1 = ist_secs(2026, 12, 31, 15, 28, 0);
    let dec31_m2 = ist_secs(2026, 12, 31, 15, 29, 0);
    let jan1_m1 = ist_secs(2027, 1, 1, 9, 15, 0);

    let day = FlowDay::default()
        .with(
            &snap(
                dec31_m1,
                vec![
                    make_chain_row(42, EXCHANGE_SEGMENT_NSE_FNO, 12_500, 150, 75, 25),
                    make_chain_row(99, EXCHANGE_SEGMENT_NSE_FNO, 8_000, 10, 0, 5),
                ],
            ),
            MAX_KEPT,
        )
        .with(
            &snap(
                dec31_m2,
                vec![make_chain_row(
                    42,
                    EXCHANGE_SEGMENT_NSE_FNO,
                    12_600,
                    50,
                    125,
                    15,
                )],
            ),
            MAX_KEPT,
        );

    let mut from_line = FlowTotal::default();
    for pt in day.line_of(42, EXCHANGE_SEGMENT_NSE_FNO) {
        from_line.add(pt.flow);
    }
    assert_eq!(day.total_of(42, EXCHANGE_SEGMENT_NSE_FNO), from_line);
    assert_eq!(
        day.total_of(42, EXCHANGE_SEGMENT_NSE_FNO),
        FlowTotal {
            buyer: 200,
            seller: 200,
            not_known: 40,
        }
    );
    assert_eq!(
        day.total_of(99, EXCHANGE_SEGMENT_NSE_FNO),
        FlowTotal {
            buyer: 10,
            seller: 0,
            not_known: 5,
        }
    );
    assert_eq!(
        day.total_of(0, EXCHANGE_SEGMENT_NSE_FNO),
        FlowTotal::default()
    );
    assert_eq!(
        day.total_of(1_u64 << 56, EXCHANGE_SEGMENT_NSE_FNO),
        FlowTotal::default()
    );
    assert_eq!(
        day.total_of(u64::MAX, EXCHANGE_SEGMENT_NSE_FNO),
        FlowTotal::default()
    );

    // Year rollover to Jan 1 resets Dec 31 totals cleanly.
    let next_day = day.with(
        &snap(
            jan1_m1,
            vec![make_chain_row(
                42,
                EXCHANGE_SEGMENT_NSE_FNO,
                13_000,
                7,
                3,
                1,
            )],
        ),
        MAX_KEPT,
    );
    assert_eq!(
        next_day.total_of(42, EXCHANGE_SEGMENT_NSE_FNO),
        FlowTotal {
            buyer: 7,
            seller: 3,
            not_known: 1,
        }
    );
    assert_eq!(
        next_day.total_of(99, EXCHANGE_SEGMENT_NSE_FNO),
        FlowTotal::default()
    );
}

#[test]
fn test_wave49_cross_module_calendar_halt_owner_control_wire_and_shed_regressions() {
    // 1. TradingCalendar + SpecialDays + ExpiryDays cross-module invariants.
    let mut cfg = base_trading_config();
    cfg.nse_holidays.push(NseHolidayEntry {
        date: "2026-01-01".to_owned(),
        name: "New Year".to_owned(),
    });
    cfg.muhurat_trading_dates.push(MuhuratTradingEntry {
        date: "2026-01-01".to_owned(),
        name: "Invalid Weekday FullDay".to_owned(),
        session_start_ist: "09:15".to_owned(),
        session_end_ist: "15:30".to_owned(),
    });
    let cal = TradingCalendar::from_config(&cfg).expect("calendar");
    let jan1 = NaiveDate::from_ymd_opt(2026, 1, 1).expect("jan1");
    assert_eq!(trading_day_on_or_before(&cal, jan1), None);
    assert_eq!(
        expiry_shift(&cal, jan1, Weekday::Thu),
        ExpiryShift::Unexplained
    );
    let special = SpecialSessionsConfig {
        order_rules_enabled: false,
        days: vec![SpecialDayEntry {
            date: "2026-01-01".to_owned(),
            kind: SpecialDayKind::FullDay,
            circular: "NSE/W49/CROSS".to_owned(),
            break_start_ist: String::new(),
            break_end_ist: String::new(),
        }],
        strategy_rules: vec![],
    };
    assert!(cal.with_special_days(&special).is_err());

    // 2. MarketHalt out-of-range rule + Closed silence check pause.
    let bad_halt_cfg = MarketHaltConfig {
        enabled: true,
        guard_paper_orders: true,
        pause_silence_checks: true,
        warn_percent: 8,
        rules_source: "NSE".to_owned(),
        rules_checked_on: "2026-12-28".to_owned(),
        rules: vec![HaltRuleConfig {
            move_percent: 51,
            from_ist: "09:15".to_owned(),
            until_ist: "15:30".to_owned(),
            halt_minutes: 0,
            auction_minutes: 0,
            rest_of_day: true,
            trading_goes_on: false,
        }],
    };
    assert!(HaltRules::from_config(&bad_halt_cfg).is_err());

    let now = ist_secs(2026, 12, 28, 11, 0, 0);
    let sw = HaltSwitch::new();
    sw.set_effects(true, true);
    let mut closed = HaltDay::new(now.div_euclid(86_400));
    closed.state = HaltState::Closed;
    closed.source = HaltSource::Rule;
    sw.publish(&closed, now);
    assert!(sw.pauses_silence_checks(now));

    // 3. OwnerControl directory rejection.
    let tmp_dir = std::env::temp_dir();
    assert!(matches!(read_doc(&tmp_dir), LoadedDoc::Unreadable(_)));

    // 4. MoversUniverse + StockMoversWire validation regressions.
    let observed = 1_793_252_730_i64;
    let overflow_u = MoversUniverse {
        format_version: UNIVERSE_FORMAT_VERSION,
        trading_date_ist: ist_date_of_epoch(observed).expect("date"),
        observed_at_epoch_secs: i64::MAX,
        read_at_ist_secs: observed + UNIVERSE_IST_OFFSET_SECS,
        market_open: true,
        window_secs: UNIVERSE_DEFAULT_WINDOW_SECS,
        prices: UniversePrices::Rows {
            rows: vec![PriceRow {
                security_id: 1,
                segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                ltp: 105.0,
                prev_close: Some(100.0),
                session_open: None,
                session_high: None,
                session_low: None,
                volume: Some(100),
                ts_ist_secs: observed + UNIVERSE_IST_OFFSET_SECS - 5,
            }],
        },
        fno: Some(vec![ListedStock {
            security_id: 1,
            segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
            name: "S1".to_owned(),
        }]),
        membership: None,
    };
    assert_eq!(
        select(&overflow_u, &Filter::default()).outcome,
        Outcome::Error {
            code: BridgeError::InvalidResponse
        }
    );

    let bad_as_of_filter = Filter {
        category: Some(MoversCategory::Mtf),
        as_of: Some("2026-02-30T11:15".to_owned()),
        ..Filter::default()
    };
    let bad_reply = Reply {
        version: FILTERED_PROTOCOL_VERSION,
        captured_at_epoch_secs: observed,
        valid_until_epoch_secs: observed + 30,
        outcome: Outcome::Snapshot {
            snapshot: Box::new(Snapshot {
                filter: bad_as_of_filter.clone(),
                mtf_coverage: Some(MtfCoverage {
                    selected: 1,
                    assessed: 1,
                    eligible: 1,
                    observed_at_epoch_secs: observed - 10,
                }),
                status: SourceStatus::NoData,
                market_open: true,
                as_of_ist: None,
                data_age_secs: None,
                universe_total: 1,
                universe_available: true,
                stocks_priced: 0,
                matching_total: 0,
                selection_limit: SELECTION_LIMIT,
                window_secs: 60,
                value_basis: "estimate".to_owned(),
                index_names: vec![],
                membership_status: MembershipStatus::Unavailable,
                fno_list_available: true,
                rows: vec![],
            }),
        },
    };
    assert!(!bad_reply.valid_at(observed + 1, &bad_as_of_filter));

    // 5. IngestShed runway None arm delegation.
    assert_eq!(runway_sessions(1_000, 0), None);
    assert_eq!(
        decide_shed_level_with_runway(ShedLevel::None, 0.50, 1_000, 0, false),
        ShedLevel::None
    );
}
