//! Wave 52 (`W52-5`) comprehensive end-to-end integration test suite for
//! BSE SENSEX `BSE_FNO` nearest-weekly ATM ±25 CE/PE index options
//! (owner authorization: Quote 72, 2026-12-29).
//!
//! Covers cross-lane invariants & extreme edge cases across:
//! 1. 25,000 MainFeed cap dynamic Tier-4 MCX `OPTFUT` shrink (`14 -> 11`) with
//!    exact 102 SENSEX contracts (51 strikes × CE+PE) on nearest weekly expiry
//!    ONLY, zero Tier 0/1/2/3 eviction, tight Tier 2b nearest-ATM survival,
//!    and reversed-master determinism.
//! 2. Cold-boot `09:00–09:14 IST` unpriced SENSEX slot reservation (`102` slots
//!    held ahead of Tier-4 MCX so MCX shrinks `14 -> 11` pre-open), zero-eviction
//!    `09:15 IST` warm attach when SENSEX spot prints, and evening MCX restart
//!    release (`reserve_unpriced_nse = false` -> MCX expands back to `14`).
//! 3. Strict fail-closed exclusions (`BANKEX`, `SENSEX50`, BSE `OPTSTK`, BSE
//!    `SENSEX` `OPTSTK`, BSE `NIFTY` `OPTIDX`, BSE `EQ`, lowercase/control chars,
//!    far-weekly SENSEX, thin `< 4`-leg stubs) + expiry-day retention & T+1
//!    rollover across `dhan_contract_universe`, `expiry_scope_check` (Layer 1 &
//!    Layer 2), `contract_clock_book`, `contract_clock_check`,
//!    `contract_underlying_map`, `leg_identity`, and `option_chain::layout`.
//! 4. Composite key (`I-P1-11`) isolation across `NSE_FNO` NIFTY options,
//!    `BSE_FNO` SENSEX options, `BSE_FNO` SENSEX futures, and `MCX_COMM`
//!    options, plus full option-chain parity: `layout`, `keeper::ends_of`,
//!    Black-Scholes Greeks & spot-staleness clamp, PCR, `YesterdayOpenInterest`
//!    and `same_contracts_for_segments`, `history::saved::is_saved_for_segment`,
//!    `yesterday::options_close_ist_secs_for_segment`, `save::group_window_open`,
//!    and `dhan_feed_stack.rs` late-top-up / chase / retry wiring.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use tickvault_app::contract_clock_book::{ClockUnknown, ContractClockBook, clock_of_row};
use tickvault_app::contract_clock_check::{ClockVerdict, LATE_TRADE_GRACE_SECS, judge_last_trades};
use tickvault_app::contract_facts::build_contract_facts;
use tickvault_app::contract_underlying_map::{
    LegRefusal, contract_label, labels_from_artifact, legs_from_artifact,
};
use tickvault_app::dhan_contract_universe::{
    BSE_OPTION_INDEX_UNDERLYINGS, ContractRow, FULL_CHAIN_INDEX_UNDERLYINGS,
    SENSEX_OPTION_ATM_STRIKES_EACH_SIDE, authorized_equity_index_option_segment,
    contract_rows_from_master, contract_verdict_reasons, derivative_segment, future_labels_from,
    option_labels_from, select_contract_universe, select_contract_universe_with_nse_reserve,
};
use tickvault_app::expiry_scope_check::{
    CandleContractRow, ExpiryScopeInputs, ExpiryScopeVerdict, build_expiry_index,
    check_selected_expiries, classify_candle_contracts, classify_expiry_scope,
    enforce_subscribe_expiry_scope,
};
use tickvault_app::leg_identity::{publish_leg_identities, shared_leg_identity_index};
use tickvault_app::option_chain::greeks::{
    GreeksInput, SPOT_BELONGS_SECS, greeks_of, spot_had_stopped_for_segment,
};
use tickvault_app::option_chain::history::saved::{is_saved, is_saved_for_segment};
use tickvault_app::option_chain::keeper::{ChainKeeper, Moment, Spot};
use tickvault_app::option_chain::layout::{McxContractsDay, build_layout, build_layout_with_mcx};
use tickvault_app::option_chain::tap::{ChainPacket, PacketKind, holds_options};
use tickvault_app::option_chain::yesterday::{
    Cells, YesterdayOpenInterest, options_close_ist_secs_for_segment, same_contracts_for_segments,
};
use tickvault_app::option_rank::OptionFamily;
use tickvault_app::spot_price_store::{RecordOutcome, SpotPriceStore};
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    BSE_SENSEX_INDEX_SECURITY_ID, CAS_WINDOW_OPEN_SECS_OF_DAY_IST, CSV_EXCHANGE_BSE,
    CSV_EXCHANGE_MCX, CSV_EXCHANGE_NSE, CSV_INSTRUMENT_FUTIDX, CSV_INSTRUMENT_OPTIDX,
    CSV_INSTRUMENT_OPTSTK, CSV_SEGMENT_COMMODITY, CSV_SEGMENT_DERIVATIVE, CSV_SEGMENT_EQUITY,
    EXCHANGE_SEGMENT_BSE_EQ, EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_IDX_I,
    EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_EQ, EXCHANGE_SEGMENT_NSE_FNO,
    IST_UTC_OFFSET_SECONDS, MAX_DAILY_UNIVERSE_SIZE, MCX_MAJOR_FUTURE_UNDERLYINGS,
    MCX_MAJOR_OPTION_UNDERLYINGS, STOCK_OPTION_ATM_STRIKES_EACH_SIDE,
};
use tickvault_common::contract_clock::{
    CloseRefusal, DerivativeKind, SessionKind, ist_midnight_secs,
};
use tickvault_common::option_chain::Unknown;
use tickvault_common::option_chain::greeks::PriceFrom;
use tickvault_common::source_scan::{production_code_only, strip_rust_comments};
use tickvault_common::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::{ExchangeSegment, OptionType};
use tickvault_core::instrument::master_csv::{
    InstrumentClass, MasterRow, OptionLeg as MasterOptionLeg,
};
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;
use tickvault_storage::ltt_correction::date_ist_day;

const SECS_PER_DAY: i64 = 86_400;
const NANOS_PER_SEC: i64 = 1_000_000_000;
const MICROS_PER_SEC: i64 = 1_000_000;
const H15_30: i64 = 15 * 3_600 + 30 * 60;
const H15_45: i64 = 15 * 3_600 + 45 * 60;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("wave52_sensex_options_tests: cannot canonicalize repo root")
}

fn d(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
}

const fn hms(h: u32, m: u32, s: u32) -> u32 {
    h * 3_600 + m * 60 + s
}

fn ist_day_start_secs(date: NaiveDate) -> i64 {
    date_ist_day(date) * SECS_PER_DAY
}

fn ist_micros(date: NaiveDate, sod: u32) -> i64 {
    (ist_day_start_secs(date) + i64::from(sod)) * MICROS_PER_SEC
}

fn sub(security_id: u64, segment: ExchangeSegment) -> SubscribeInstrument {
    SubscribeInstrument {
        security_id,
        segment,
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
        lot_size: 20,
    }
}

#[allow(clippy::too_many_arguments)]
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
        lot_size: 20,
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

#[allow(clippy::too_many_arguments)]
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

fn contract_option_chain(
    first_id: u64,
    exch: &str,
    class: &str,
    underlying: &str,
    expiry_ymd: u32,
    strikes_paise: &[i64],
    lot: u32,
) -> Vec<ContractRow> {
    let mut rows = Vec::with_capacity(strikes_paise.len() * 2);
    let mut id = first_id;
    for &strike in strikes_paise {
        rows.push(contract_option(
            id, exch, class, underlying, expiry_ymd, strike, "CE", lot,
        ));
        id += 1;
        rows.push(contract_option(
            id, exch, class, underlying, expiry_ymd, strike, "PE", lot,
        ));
        id += 1;
    }
    rows
}

fn full_packet(
    security_id: u64,
    segment: u8,
    at_ist_secs: i64,
    last: f32,
    bid: f32,
    ask: f32,
    day_volume: u32,
    open_interest: u32,
) -> ChainPacket {
    ChainPacket {
        security_id,
        received_ist_ns: at_ist_secs * NANOS_PER_SEC,
        last,
        bid,
        ask,
        bid_qty: 200,
        ask_qty: 200,
        trade_ist_secs: u32::try_from(at_ist_secs).expect("IST epoch secs fit u32"),
        day_volume,
        open_interest,
        loss_seq: 0,
        last_qty: 40,
        segment,
        kind: PacketKind::Full,
    }
}

fn wave52_calendar() -> TradingCalendar {
    let trading = TradingConfig {
        market_open_time: "09:15:00".to_owned(),
        market_close_time: "15:45:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "15:45:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-12-25".to_owned(),
            name: "Christmas".to_owned(),
        }],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Diwali Muhurat".to_owned(),
                session_start_ist: "18:00".to_owned(),
                session_end_ist: "19:15".to_owned(),
            },
            MuhuratTradingEntry {
                date: "2027-02-06".to_owned(),
                name: "Union Budget Saturday".to_owned(),
                session_start_ist: "09:00".to_owned(),
                session_end_ist: "15:45".to_owned(),
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let special = SpecialSessionsConfig {
        order_rules_enabled: false,
        days: vec![SpecialDayEntry {
            date: "2027-02-06".to_owned(),
            kind: SpecialDayKind::FullDay,
            circular: "NSE/FAOP/BUDGET-2027".to_owned(),
            break_start_ist: String::new(),
            break_end_ist: String::new(),
        }],
        strategy_rules: vec![],
    };
    TradingCalendar::from_config(&trading)
        .expect("wave52 base calendar builds")
        .with_special_days(&special)
        .expect("wave52 special days build")
}

/// Realistic 25,000-slot synthetic master matching production geometry:
/// - Tier 0: 4 NSE idx futures × 3 (12) + 1 BSE SENSEX future × 3 (3) = 15
/// - Tier 1a: 230 NSE stock futures × 3 = 690
/// - Tier 1b: 20 MCX major futures × 3 = 60
/// - Tier 2a: NIFTY full current expiry (300 × 2 = 600) + BANKNIFTY (250 × 2 = 500) = 1,100
/// - Tier 3: 221 NSE stocks × 51 strikes × 2 = 22,542 (ATM ±25)
///
/// Subtotal without SENSEX or MCX options = 24,407 -> 593 free slots under 25,000:
/// - Without SENSEX: 10 MCX OPTFUT underlyings pick window 14 (10 × 29 × 2 = 580 <= 593 < 620).
/// - With SENSEX (102 legs): remaining = 491 -> MCX shrinks cleanly from 14 -> 11
///   (10 × 23 × 2 = 460 <= 491 < 500), total = 24,969 <= 25,000!
struct Synthetic25kUniverse {
    base_rows: Vec<MasterRow>,
    sensex_nearest_rows: Vec<MasterRow>,
    sensex_next_rows: Vec<MasterRow>,
    base_spots: HashMap<String, i64>,
    tier0_keys: HashSet<(u64, ExchangeSegment)>,
    tier1_keys: HashSet<(u64, ExchangeSegment)>,
    tier2_nse_keys: HashSet<(u64, ExchangeSegment)>,
    sensex_nearest_strike_by_id: HashMap<u64, i64>,
    sensex_next_ids: HashSet<u64>,
    tier3_keys: HashSet<(u64, ExchangeSegment)>,
    tier4_mcx_keys: HashSet<(u64, ExchangeSegment)>,
}

fn build_25k_universe(
    exp_weekly_near: u32,
    exp_weekly_far: u32,
    exp_month_2: u32,
    exp_month_3: u32,
) -> Synthetic25kUniverse {
    let mut base_rows: Vec<MasterRow> = Vec::with_capacity(28_000);
    let mut base_spots: HashMap<String, i64> = HashMap::with_capacity(260);
    let mut next_id: u64 = 1;

    let mut tier0_keys = HashSet::new();
    let mut tier1_keys = HashSet::new();
    let mut tier2_nse_keys = HashSet::new();
    let mut tier3_keys = HashSet::new();
    let mut tier4_mcx_keys = HashSet::new();

    // Tier 0: 4 NSE index futures × 3 + BSE SENSEX × 3 = 15.
    for idx_name in ["NIFTY", "BANKNIFTY", "FINNIFTY", "MIDCPNIFTY"] {
        for exp in [exp_weekly_near, exp_month_2, exp_month_3] {
            base_rows.push(master_future(
                next_id,
                CSV_EXCHANGE_NSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::IndexFuture,
                idx_name,
                exp,
            ));
            tier0_keys.insert((next_id, ExchangeSegment::NseFno));
            next_id += 1;
        }
    }
    for exp in [exp_weekly_near, exp_month_2, exp_month_3] {
        base_rows.push(master_future(
            next_id,
            CSV_EXCHANGE_BSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexFuture,
            "SENSEX",
            exp,
        ));
        tier0_keys.insert((next_id, ExchangeSegment::BseFno));
        next_id += 1;
    }

    // Tier 1a: 230 NSE stock futures × 3 = 690.
    for s in 0..230_u32 {
        let sym = format!("FUTSTK{s:03}");
        for exp in [exp_weekly_near, exp_month_2, exp_month_3] {
            base_rows.push(master_future(
                next_id,
                CSV_EXCHANGE_NSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::StockFuture,
                &sym,
                exp,
            ));
            tier1_keys.insert((next_id, ExchangeSegment::NseFno));
            next_id += 1;
        }
    }

    // Tier 1b: All 20 MCX major futures × 3 = 60.
    for sym in MCX_MAJOR_FUTURE_UNDERLYINGS {
        for exp in [exp_weekly_near, exp_month_2, exp_month_3] {
            base_rows.push(master_future(
                next_id,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                InstrumentClass::CommodityFuture,
                sym,
                exp,
            ));
            tier1_keys.insert((next_id, ExchangeSegment::McxComm));
            next_id += 1;
        }
    }

    // Tier 2a: NIFTY (300 strikes × 2 = 600) + BANKNIFTY (250 strikes × 2 = 500) = 1,100.
    for (idx_name, strikes) in [("NIFTY", 300_i64), ("BANKNIFTY", 250_i64)] {
        for k in 0..strikes {
            for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                base_rows.push(master_option(
                    next_id,
                    CSV_EXCHANGE_NSE,
                    CSV_SEGMENT_DERIVATIVE,
                    InstrumentClass::IndexOption,
                    idx_name,
                    exp_weekly_near,
                    20_000 + k * 50,
                    leg,
                ));
                tier2_nse_keys.insert((next_id, ExchangeSegment::NseFno));
                next_id += 1;
            }
        }
    }

    // Tier 3: 221 NSE stocks × 51 strikes × 2 = 22,542 legs (ATM ±25).
    for s in 0..221_u32 {
        let sym = format!("OPTSTK{s:03}");
        base_spots.insert(sym.clone(), 100_000); // Rs 1,000.00 -> strike index 25
        for k in 0..51_i64 {
            for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                base_rows.push(master_option(
                    next_id,
                    CSV_EXCHANGE_NSE,
                    CSV_SEGMENT_DERIVATIVE,
                    InstrumentClass::StockOption,
                    &sym,
                    exp_weekly_near,
                    750 + k * 10,
                    leg,
                ));
                tier3_keys.insert((next_id, ExchangeSegment::NseFno));
                next_id += 1;
            }
        }
    }

    // Tier 4: All 10 MCX major option chains × 61 strikes × 2 = 1,220 listed (centered at 6,000).
    for sym in MCX_MAJOR_OPTION_UNDERLYINGS {
        base_spots.insert(sym.to_owned(), 600_000); // Rs 6,000.00 -> k = 30
        for k in 0..61_i64 {
            for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                base_rows.push(master_option(
                    next_id,
                    CSV_EXCHANGE_MCX,
                    CSV_SEGMENT_COMMODITY,
                    InstrumentClass::CommodityOption,
                    sym,
                    exp_weekly_near,
                    3_000 + k * 100,
                    leg,
                ));
                tier4_mcx_keys.insert((next_id, ExchangeSegment::McxComm));
                next_id += 1;
            }
        }
    }

    // Tier 2b: BSE SENSEX nearest-weekly (71 strikes × 2 = 142 listed, ATM 80,000 ±25 = 102)
    // plus next-weekly (71 strikes × 2 = 142 listed, MUST NEVER be selected).
    let mut sensex_nearest_rows = Vec::with_capacity(142);
    let mut sensex_nearest_strike_by_id = HashMap::with_capacity(142);
    for step in -35_i64..=35 {
        let strike_rupees = 80_000 + step * 100;
        for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
            sensex_nearest_rows.push(master_option(
                next_id,
                CSV_EXCHANGE_BSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::IndexOption,
                "SENSEX",
                exp_weekly_near,
                strike_rupees,
                leg,
            ));
            sensex_nearest_strike_by_id.insert(next_id, strike_rupees * 100);
            next_id += 1;
        }
    }
    let mut sensex_next_rows = Vec::with_capacity(142);
    let mut sensex_next_ids = HashSet::with_capacity(142);
    for step in -35_i64..=35 {
        let strike_rupees = 80_000 + step * 100;
        for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
            sensex_next_rows.push(master_option(
                next_id,
                CSV_EXCHANGE_BSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::IndexOption,
                "SENSEX",
                exp_weekly_far,
                strike_rupees,
                leg,
            ));
            sensex_next_ids.insert(next_id);
            next_id += 1;
        }
    }

    Synthetic25kUniverse {
        base_rows,
        sensex_nearest_rows,
        sensex_next_rows,
        base_spots,
        tier0_keys,
        tier1_keys,
        tier2_nse_keys,
        sensex_nearest_strike_by_id,
        sensex_next_ids,
        tier3_keys,
        tier4_mcx_keys,
    }
}

// ---------------------------------------------------------------------------
// 1. 25,000 Cap Dynamic MCX Shrink (`14 -> 11`) & Exact 102 SENSEX Legs
// ---------------------------------------------------------------------------

#[test]
fn test_wave52_25k_cap_dynamic_mcx_shrink_14_to_11_with_exact_102_sensex_legs() {
    const TODAY: u32 = 2026_1215;
    const EXP_WEEKLY_NEAR: u32 = 2026_1217;
    const EXP_WEEKLY_FAR: u32 = 2026_1224;
    const EXP_MONTH_2: u32 = 2027_0128;
    const EXP_MONTH_3: u32 = 2027_0225;

    assert_eq!(BSE_OPTION_INDEX_UNDERLYINGS, ["SENSEX"]);
    assert_eq!(FULL_CHAIN_INDEX_UNDERLYINGS, ["NIFTY", "BANKNIFTY"]);
    assert_eq!(
        SENSEX_OPTION_ATM_STRIKES_EACH_SIDE,
        STOCK_OPTION_ATM_STRIKES_EACH_SIDE
    );
    assert_eq!(SENSEX_OPTION_ATM_STRIKES_EACH_SIDE, 25);

    let u = build_25k_universe(EXP_WEEKLY_NEAR, EXP_WEEKLY_FAR, EXP_MONTH_2, EXP_MONTH_3);

    // Baseline WITHOUT SENSEX options: 24,407 Tiers 0..3 -> 593 left -> MCX picks window 14 (580).
    let baseline =
        select_contract_universe(&u.base_rows, &u.base_spots, TODAY, MAX_DAILY_UNIVERSE_SIZE);
    assert_eq!(baseline.index_futures, 15);
    assert_eq!(baseline.stock_futures, 690);
    assert_eq!(baseline.commodity_futures, 60);
    assert_eq!(baseline.index_options, 1_100);
    assert_eq!(baseline.stock_options, 22_542);
    assert_eq!(baseline.atm_window_used, 25);
    assert_eq!(baseline.commodity_atm_window_used, 14);
    assert_eq!(baseline.commodity_options, 580);
    assert_eq!(baseline.missing_index_chains, vec!["SENSEX"]);
    assert!(contract_verdict_reasons(&baseline).contains(&"missing_index_chain"));

    // Wave 52 WITH SENSEX nearest-weekly + far-weekly chains and live SENSEX spot Rs 80,000:
    let mut full_rows = u.base_rows.clone();
    full_rows.extend(u.sensex_nearest_rows.iter().cloned());
    full_rows.extend(u.sensex_next_rows.iter().cloned());
    let mut full_spots = u.base_spots.clone();
    full_spots.insert("SENSEX".to_owned(), 8_000_000);

    let mut sel = select_contract_universe(&full_rows, &full_spots, TODAY, MAX_DAILY_UNIVERSE_SIZE);
    assert!(sel.instruments.len() <= MAX_DAILY_UNIVERSE_SIZE);
    assert_eq!(sel.instruments.len(), 24_407 + 102 + 460);
    // Zero Tier 0/1/2a/3 evictions.
    assert_eq!(sel.index_futures, 15);
    assert_eq!(sel.stock_futures, 690);
    assert_eq!(sel.commodity_futures, 60);
    assert_eq!(sel.index_options, 1_100 + 102);
    assert_eq!(sel.stock_options, 22_542);
    assert_eq!(sel.atm_window_used, 25);
    assert_eq!(sel.atm_window_reason, "applied");
    assert_eq!(sel.bse_index_underlyings_without_spot, 0);
    assert!(sel.missing_index_chains.is_empty());
    assert!(contract_verdict_reasons(&sel).is_empty());
    // Tier-4 MCX OPTFUT automatically shrinks from 14 -> 11 (freeing 120 >= 102 slots).
    assert_eq!(
        sel.commodity_atm_window_used, 11,
        "adding 102 SENSEX legs must shrink Tier-4 MCX from 14 -> 11"
    );
    assert_eq!(sel.commodity_atm_window_reason, "applied");
    assert_eq!(sel.commodity_options, 460);

    // Exact 102 SENSEX option legs on BSE_FNO (51 strikes spanning 77,500..=82,500 × CE+PE),
    // zero far-weekly SENSEX legs, zero Tier 0/1/2a/3 losses.
    let selected_set: HashSet<(u64, ExchangeSegment)> = sel
        .instruments
        .iter()
        .map(|i| (i.security_id, i.segment))
        .collect();
    for key in u
        .tier0_keys
        .iter()
        .chain(&u.tier1_keys)
        .chain(&u.tier2_nse_keys)
        .chain(&u.tier3_keys)
    {
        assert!(
            selected_set.contains(key),
            "Tier 0/1/2a/3 instrument {key:?} must never be evicted by SENSEX"
        );
    }
    let selected_sensex_opt_ids: Vec<u64> = sel
        .instruments
        .iter()
        .filter(|i| {
            i.segment == ExchangeSegment::BseFno
                && u.sensex_nearest_strike_by_id.contains_key(&i.security_id)
        })
        .map(|i| i.security_id)
        .collect();
    assert_eq!(selected_sensex_opt_ids.len(), 102);
    let selected_strikes: HashSet<i64> = selected_sensex_opt_ids
        .iter()
        .map(|id| u.sensex_nearest_strike_by_id[id])
        .collect();
    assert_eq!(selected_strikes.len(), 51);
    assert_eq!(selected_strikes.iter().copied().min(), Some(7_750_000));
    assert_eq!(selected_strikes.iter().copied().max(), Some(8_250_000));
    for &far_id in &u.sensex_next_ids {
        assert!(
            !selected_set.contains(&(far_id, ExchangeSegment::BseFno)),
            "far-weekly SENSEX leg {far_id} must NEVER be selected"
        );
    }

    // Strict priority tier ordering: 0 < 1 < 2 (NSE + BSE SENSEX) < 3 < 4.
    let tier_of = |inst: &SubscribeInstrument| -> u8 {
        let key = (inst.security_id, inst.segment);
        if u.tier0_keys.contains(&key) {
            0
        } else if u.tier1_keys.contains(&key) {
            1
        } else if u.tier2_nse_keys.contains(&key)
            || (inst.segment == ExchangeSegment::BseFno
                && u.sensex_nearest_strike_by_id
                    .contains_key(&inst.security_id))
        {
            2
        } else if u.tier3_keys.contains(&key) {
            3
        } else if u.tier4_mcx_keys.contains(&key) {
            4
        } else {
            panic!("unexpected instrument {inst:?}");
        }
    };
    let tiers: Vec<u8> = sel.instruments.iter().map(tier_of).collect();
    assert!(
        tiers.windows(2).all(|w| w[0] <= w[1]),
        "selection must remain strictly non-decreasing in priority tier"
    );

    // Master row-order independence: reversing produces byte-identical output.
    let mut reversed = full_rows.clone();
    reversed.reverse();
    let sel_rev = select_contract_universe(&reversed, &full_spots, TODAY, MAX_DAILY_UNIVERSE_SIZE);
    assert_eq!(sel_rev, sel);

    // Layer-1 expiry-scope enforcement passes cleanly with zero refusals.
    let artifact = contract_rows_from_master(&full_rows);
    let l1 = enforce_subscribe_expiry_scope(&mut sel, &artifact, TODAY);
    assert!(
        l1.refused.is_empty(),
        "Layer-1 refused valid selection: {l1:?}"
    );

    // Tight capacity binding INSIDE Tier 2b (only 20 slots past Tier 0/1/2a = 1,865 + 20 = 1,885):
    // nearest-ATM SENSEX strikes survive deterministically (10 strikes × 2 = 20 closest to 80,000),
    // Tier 3 and Tier 4 yield cleanly to "no_room".
    let cap_mid_tier2b = 15 + 690 + 60 + 1_100 + 20;
    let tight = select_contract_universe(&full_rows, &full_spots, TODAY, cap_mid_tier2b);
    let tight_rev = select_contract_universe(&reversed, &full_spots, TODAY, cap_mid_tier2b);
    assert_eq!(
        tight, tight_rev,
        "mid-Tier-2b truncation must be order-independent"
    );
    assert_eq!(tight.instruments.len(), cap_mid_tier2b);
    assert_eq!(tight.index_options, 1_100 + 20);
    assert_eq!(tight.stock_options, 0);
    assert_eq!(tight.atm_window_reason, "no_room");
    assert_eq!(tight.commodity_options, 0);
    assert_eq!(tight.commodity_atm_window_reason, "no_room");
    let tight_sensex_strikes: HashSet<i64> = tight
        .instruments
        .iter()
        .filter(|i| {
            i.segment == ExchangeSegment::BseFno
                && u.sensex_nearest_strike_by_id.contains_key(&i.security_id)
        })
        .map(|i| u.sensex_nearest_strike_by_id[&i.security_id])
        .collect();
    assert!(
        tight_sensex_strikes.contains(&8_000_000),
        "ATM 80,000 must survive"
    );
    assert!(
        tight_sensex_strikes
            .iter()
            .all(|&s| (s - 8_000_000).abs() <= 50_000),
        "only strikes nearest ATM may survive tight Tier-2b cap: {tight_sensex_strikes:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. Cold-Boot 09:00–09:14 Reservation, 09:15 Warm Top-Up & Evening Release
// ---------------------------------------------------------------------------

#[test]
fn test_wave52_cold_boot_0908_sensex_reserve_late_topup_0915_and_evening_mcx_release() {
    const TODAY: u32 = 2026_1215;
    const EXP_WEEKLY_NEAR: u32 = 2026_1217;
    const EXP_WEEKLY_FAR: u32 = 2026_1224;
    const EXP_MONTH_2: u32 = 2027_0128;
    const EXP_MONTH_3: u32 = 2027_0225;

    let u = build_25k_universe(EXP_WEEKLY_NEAR, EXP_WEEKLY_FAR, EXP_MONTH_2, EXP_MONTH_3);
    let mut rows = u.base_rows;
    rows.extend(u.sensex_nearest_rows);
    rows.extend(u.sensex_next_rows);

    // Phase 1 — 09:08 IST cold boot: SENSEX spot has NOT printed yet (`reserve_unpriced_nse = true`).
    // Unpriced SENSEX holds 102 slots ahead of Tier-4 MCX so MCX shrinks 14 -> 11 ahead of open!
    let cold = select_contract_universe(&rows, &u.base_spots, TODAY, MAX_DAILY_UNIVERSE_SIZE);
    assert_eq!(cold.bse_index_underlyings_without_spot, 1);
    assert!(
        !cold.missing_index_chains.contains(&"SENSEX"),
        "unpriced SENSEX with real expiry must NEVER trip missing_index_chains"
    );
    assert!(contract_verdict_reasons(&cold).is_empty());
    assert_eq!(
        cold.index_options, 1_100,
        "NIFTY + BANKNIFTY only until SENSEX prints"
    );
    assert_eq!(cold.stock_options, 22_542);
    assert_eq!(cold.commodity_atm_window_used, 11);
    assert_eq!(cold.commodity_options, 460);
    assert_eq!(cold.instruments.len(), 24_407 + 460);
    assert!(
        MAX_DAILY_UNIVERSE_SIZE - cold.instruments.len() >= 102,
        "reserved headroom must cover all 102 SENSEX legs at 09:15"
    );

    // Non-positive SENSEX spots (0 and -100) behave identically to absent spot.
    for bad_spot in [0_i64, -100_i64] {
        let mut s = u.base_spots.clone();
        s.insert("SENSEX".to_owned(), bad_spot);
        let res = select_contract_universe(&rows, &s, TODAY, MAX_DAILY_UNIVERSE_SIZE);
        assert_eq!(res.bse_index_underlyings_without_spot, 1);
        assert_eq!(res.index_options, 1_100);
        assert_eq!(res.commodity_atm_window_used, 11);
        assert_eq!(res.commodity_options, 460);
    }

    // Phase 2 — 09:15 IST warm attach: SENSEX spot (51, IdxI) prints Rs 80,000 in SpotPriceStore.
    let trading_day = d(2026, 12, 15);
    let ist_day = date_ist_day(trading_day);
    let exch_secs =
        u32::try_from(ist_day_start_secs(trading_day) + 9 * 3_600 + 15 * 60 + 2).expect("fits u32");
    let recv_utc_ns = (i64::from(exch_secs) - i64::from(IST_UTC_OFFSET_SECONDS)) * NANOS_PER_SEC;
    let store = SpotPriceStore::for_trading_day(ist_day);
    assert_eq!(
        store.record(
            BSE_SENSEX_INDEX_SECURITY_ID,
            ExchangeSegment::IdxI,
            80_000.0,
            exch_secs,
            recv_utc_ns,
        ),
        RecordOutcome::Stored
    );
    let snap = store.snapshot_prices();
    let sensex_paise = snap[&(BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I)];
    assert_eq!(sensex_paise, 8_000_000);

    let mut warm_spots = u.base_spots.clone();
    warm_spots.insert("SENSEX".to_owned(), sensex_paise);
    let warm = select_contract_universe(&rows, &warm_spots, TODAY, MAX_DAILY_UNIVERSE_SIZE);
    assert_eq!(warm.bse_index_underlyings_without_spot, 0);
    assert_eq!(warm.index_options, 1_100 + 102);
    assert_eq!(warm.stock_options, 22_542);
    assert_eq!(warm.commodity_atm_window_used, 11);
    assert_eq!(warm.commodity_options, 460);
    assert_eq!(warm.instruments.len(), 24_407 + 102 + 460);
    assert!(warm.instruments.len() <= MAX_DAILY_UNIVERSE_SIZE);

    // Zero eviction proof: every single cold-boot contract survives into warm,
    // and the exact delta is the 102 BSE SENSEX nearest-weekly legs!
    let cold_set: HashSet<(u64, ExchangeSegment)> = cold
        .instruments
        .iter()
        .map(|i| (i.security_id, i.segment))
        .collect();
    let warm_set: HashSet<(u64, ExchangeSegment)> = warm
        .instruments
        .iter()
        .map(|i| (i.security_id, i.segment))
        .collect();
    assert!(
        cold_set.is_subset(&warm_set),
        "09:15 SENSEX attach must evict ZERO MCX/stock/future instruments from 09:08 cold boot"
    );
    let added: Vec<(u64, ExchangeSegment)> = warm_set.difference(&cold_set).copied().collect();
    assert_eq!(added.len(), 102);
    assert!(added.iter().all(|(id, seg)| {
        *seg == ExchangeSegment::BseFno && u.sensex_nearest_strike_by_id.contains_key(id)
    }));

    // Phase 3 — Evening MCX restart (`reserve_unpriced_nse = false`): no unpriced SENSEX
    // reserve is held, so Tier-4 MCX expands right back to window 14 (580 legs)!
    let evening = select_contract_universe_with_nse_reserve(
        &rows,
        &u.base_spots,
        TODAY,
        MAX_DAILY_UNIVERSE_SIZE,
        false,
    );
    assert_eq!(evening.bse_index_underlyings_without_spot, 1);
    assert_eq!(evening.index_options, 1_100);
    assert_eq!(evening.commodity_atm_window_used, 14);
    assert_eq!(evening.commodity_options, 580);
    assert_eq!(evening.instruments.len(), 24_407 + 580);
}

// ---------------------------------------------------------------------------
// 3. Strict Fail-Closed Exclusions, Expiry-Day Retention, T+1 Rollover & Stubs
// ---------------------------------------------------------------------------

#[test]
fn test_wave52_strict_fail_closed_exclusions_expiry_rollover_and_stub_skipping() {
    const DAY_BEFORE: u32 = 2026_1216;
    const EXP_STUB: u32 = 2026_1216; // thin 2-leg stub (< 4 legs) -> skipped!
    const EXP_WEEK_1: u32 = 2026_1217; // nearest real weekly expiry
    const EXP_WEEK_2: u32 = 2026_1224; // far weekly expiry
    const DAY_T1: u32 = 2026_1218; // morning after EXP_WEEK_1 -> rolls to EXP_WEEK_2

    // Direct segment-gate truth table.
    assert_eq!(
        derivative_segment(CSV_EXCHANGE_NSE),
        Some(ExchangeSegment::NseFno)
    );
    assert_eq!(derivative_segment(CSV_EXCHANGE_BSE), None);
    assert_eq!(
        authorized_equity_index_option_segment(
            InstrumentClass::IndexOption,
            CSV_EXCHANGE_BSE,
            "SENSEX"
        ),
        Some(ExchangeSegment::BseFno)
    );
    assert_eq!(
        authorized_equity_index_option_segment(
            InstrumentClass::IndexOption,
            CSV_EXCHANGE_BSE,
            "  SENSEX  "
        ),
        Some(ExchangeSegment::BseFno)
    );
    for (cls, exch, sym) in [
        (InstrumentClass::IndexOption, CSV_EXCHANGE_BSE, "BANKEX"),
        (InstrumentClass::IndexOption, CSV_EXCHANGE_BSE, "SENSEX50"),
        (InstrumentClass::IndexOption, CSV_EXCHANGE_BSE, "SNSX50"),
        (InstrumentClass::IndexOption, CSV_EXCHANGE_BSE, "NIFTY"),
        (InstrumentClass::IndexOption, CSV_EXCHANGE_BSE, "sensex"),
        (InstrumentClass::IndexOption, CSV_EXCHANGE_BSE, "SENSEX\n"),
        (InstrumentClass::IndexOption, CSV_EXCHANGE_BSE, "   "),
        (InstrumentClass::StockOption, CSV_EXCHANGE_BSE, "RELIANCE"),
        (InstrumentClass::StockOption, CSV_EXCHANGE_BSE, "SENSEX"),
        (InstrumentClass::Equity, CSV_EXCHANGE_BSE, "RELIANCE"),
        (InstrumentClass::IndexFuture, CSV_EXCHANGE_BSE, "SENSEX"),
        (
            InstrumentClass::CommodityOption,
            CSV_EXCHANGE_MCX,
            "CRUDEOIL",
        ),
    ] {
        assert_eq!(
            authorized_equity_index_option_segment(cls, exch, sym),
            None,
            "must strictly refuse ({cls:?}, {exch:?}, {sym:?})"
        );
    }

    // Build full artifact with:
    // - 2-leg thin SENSEX stub on EXP_STUB (must be skipped in favor of EXP_WEEK_1)
    // - 8-leg SENSEX real chain on EXP_WEEK_1 (nearest weekly)
    // - 8-leg SENSEX real chain on EXP_WEEK_2 (far weekly)
    // - Full 8-leg unauthorized BSE chains: BANKEX OPTIDX, SENSEX50 OPTIDX,
    //   BSE RELIANCE OPTSTK, BSE SENSEX OPTSTK, BSE NIFTY OPTIDX
    // - BSE Equity row (skipped cleanly as non-derivative)
    // - NSE NIFTY & BANKNIFTY 4-leg chains on EXP_WEEK_1 + EXP_WEEK_2
    let mut contracts: Vec<ContractRow> = Vec::new();
    contracts.extend(contract_option_chain(
        10_000,
        CSV_EXCHANGE_NSE,
        CSV_INSTRUMENT_OPTIDX,
        "NIFTY",
        EXP_WEEK_1,
        &[2_400_000, 2_405_000],
        75,
    ));
    contracts.extend(contract_option_chain(
        10_100,
        CSV_EXCHANGE_NSE,
        CSV_INSTRUMENT_OPTIDX,
        "BANKNIFTY",
        EXP_WEEK_1,
        &[5_200_000, 5_210_000],
        30,
    ));
    // Thin 2-leg SENSEX stub on EXP_STUB (< MIN_LEGS_FOR_A_REAL_EXPIRY = 4).
    contracts.extend(contract_option_chain(
        20_000,
        CSV_EXCHANGE_BSE,
        CSV_INSTRUMENT_OPTIDX,
        "SENSEX",
        EXP_STUB,
        &[8_000_000],
        20,
    ));
    // Real 8-leg SENSEX chains on EXP_WEEK_1 and EXP_WEEK_2.
    let sensex_w1 = contract_option_chain(
        20_100,
        CSV_EXCHANGE_BSE,
        CSV_INSTRUMENT_OPTIDX,
        "SENSEX",
        EXP_WEEK_1,
        &[7_980_000, 7_990_000, 8_000_000, 8_010_000],
        20,
    );
    let sensex_w2 = contract_option_chain(
        20_200,
        CSV_EXCHANGE_BSE,
        CSV_INSTRUMENT_OPTIDX,
        "SENSEX",
        EXP_WEEK_2,
        &[7_980_000, 7_990_000, 8_000_000, 8_010_000],
        20,
    );
    contracts.extend(sensex_w1.clone());
    contracts.extend(sensex_w2.clone());

    // Hostile unauthorized BSE option chains (each 8 full legs >= 4!).
    let bankex_chain = contract_option_chain(
        30_100,
        CSV_EXCHANGE_BSE,
        CSV_INSTRUMENT_OPTIDX,
        "BANKEX",
        EXP_WEEK_1,
        &[5_480_000, 5_490_000, 5_500_000, 5_510_000],
        30,
    );
    let sensex50_chain = contract_option_chain(
        30_200,
        CSV_EXCHANGE_BSE,
        CSV_INSTRUMENT_OPTIDX,
        "SENSEX50",
        EXP_WEEK_1,
        &[2_480_000, 2_490_000, 2_500_000, 2_510_000],
        25,
    );
    let bse_optstk_chain = contract_option_chain(
        30_300,
        CSV_EXCHANGE_BSE,
        CSV_INSTRUMENT_OPTSTK,
        "RELIANCE",
        EXP_WEEK_1,
        &[138_000, 139_000, 140_000, 141_000],
        500,
    );
    let bse_sensex_optstk = contract_option(
        30_400,
        CSV_EXCHANGE_BSE,
        CSV_INSTRUMENT_OPTSTK,
        "SENSEX",
        EXP_WEEK_1,
        8_000_000,
        "CE",
        20,
    );
    let bse_nifty_optidx = contract_option(
        30_401,
        CSV_EXCHANGE_BSE,
        CSV_INSTRUMENT_OPTIDX,
        "NIFTY",
        EXP_WEEK_1,
        2_400_000,
        "CE",
        75,
    );
    contracts.extend(bankex_chain.clone());
    contracts.extend(sensex50_chain.clone());
    contracts.extend(bse_optstk_chain.clone());
    contracts.push(bse_sensex_optstk.clone());
    contracts.push(bse_nifty_optidx.clone());

    let mut master_rows: Vec<MasterRow> =
        contracts.iter().map(ContractRow::to_master_row).collect();
    // Add BSE EQ row (must never be selected as a derivative).
    master_rows.push(MasterRow {
        security_id: 30_500,
        isin: "INE002A01018".to_owned(),
        symbol_name: "RELIANCE".to_owned(),
        exch_id: CSV_EXCHANGE_BSE.to_owned(),
        segment: CSV_SEGMENT_EQUITY.to_owned(),
        series: "A".to_owned(),
        class: InstrumentClass::Equity,
        expiry_ymd: 0,
        strike_paise: 0,
        option_leg: MasterOptionLeg::None,
        underlying_symbol: "RELIANCE".to_owned(),
        lot_size: 1,
    });

    let spots = HashMap::from([
        ("SENSEX".to_owned(), 8_000_000_i64),
        ("BANKEX".to_owned(), 5_500_000),
        ("SENSEX50".to_owned(), 2_500_000),
        ("RELIANCE".to_owned(), 140_000),
    ]);

    // (a) Day before expiry (2026-12-16): thin 2-leg stub on EXP_STUB is skipped,
    //     EXP_WEEK_1 (8 legs) is selected, EXP_WEEK_2 and all unauthorized BSE rows refused.
    let sel_before = select_contract_universe(&master_rows, &spots, DAY_BEFORE, 25_000);
    assert_eq!(sel_before.expiries_skipped_as_stubs, 1);
    assert_eq!(sel_before.index_options, 4 + 4 + 8);
    assert_eq!(sel_before.refused_unknown_segment, 8 + 8 + 8 + 1 + 1);
    for row in &sensex_w1 {
        assert!(
            sel_before
                .instruments
                .contains(&sub(row.i, ExchangeSegment::BseFno))
        );
    }
    for bad_id in [
        20_000, 20_200, 30_100, 30_200, 30_300, 30_400, 30_401, 30_500,
    ] {
        assert!(
            !sel_before
                .instruments
                .iter()
                .any(|i| i.security_id == bad_id)
        );
    }

    // (b) Expiry day itself (today == EXP_WEEK_1): SENSEX stays LIVE on expiry day!
    let mut sel_exp_day = select_contract_universe(&master_rows, &spots, EXP_WEEK_1, 25_000);
    assert_eq!(sel_exp_day.index_options, 4 + 4 + 8);
    for row in &sensex_w1 {
        assert!(
            sel_exp_day
                .instruments
                .contains(&sub(row.i, ExchangeSegment::BseFno))
        );
    }
    let l1_exp_day = enforce_subscribe_expiry_scope(&mut sel_exp_day, &contracts, EXP_WEEK_1);
    assert!(l1_exp_day.refused.is_empty(), "{l1_exp_day:?}");

    // (c) T+1 morning (2026-12-18): EXP_WEEK_1 is refused as expired, SENSEX rolls to EXP_WEEK_2!
    let mut sel_t1 = select_contract_universe(&master_rows, &spots, DAY_T1, 25_000);
    assert_eq!(
        sel_t1.index_options, 8,
        "rolled to EXP_WEEK_2 SENSEX (8 legs)"
    );
    for row in &sensex_w1 {
        assert!(
            !sel_t1
                .instruments
                .contains(&sub(row.i, ExchangeSegment::BseFno))
        );
    }
    for row in &sensex_w2 {
        assert!(
            sel_t1
                .instruments
                .contains(&sub(row.i, ExchangeSegment::BseFno))
        );
    }
    let l1_t1 = enforce_subscribe_expiry_scope(&mut sel_t1, &contracts, DAY_T1);
    assert!(l1_t1.refused.is_empty(), "{l1_t1:?}");

    // (d) Layer 1 & Layer 2 expiry_scope_check on EXP_WEEK_1:
    //     - Unauthorized BSE options -> L1 `unknown`, L2 `Partial`.
    //     - Far-weekly SENSEX (EXP_WEEK_2) -> L1 `off_expiry`, L2 `Violation` (`off_expiry`).
    //     - Expired stub (EXP_STUB < EXP_WEEK_1) -> L1 `expired`, L2 `Violation` (`expired`).
    let hostile_l1 = check_selected_expiries(
        &[
            sub(30_100, ExchangeSegment::BseFno), // BANKEX OPTIDX
            sub(30_200, ExchangeSegment::BseFno), // SENSEX50 OPTIDX
            sub(30_300, ExchangeSegment::BseFno), // BSE RELIANCE OPTSTK
            sub(30_400, ExchangeSegment::BseFno), // BSE SENSEX OPTSTK
            sub(30_401, ExchangeSegment::BseFno), // BSE NIFTY OPTIDX
            sub(20_200, ExchangeSegment::BseFno), // far-weekly SENSEX OPTIDX
            sub(20_000, ExchangeSegment::BseFno), // expired SENSEX stub
        ],
        &contracts,
        EXP_WEEK_1,
    );
    assert_eq!(hostile_l1.unknown, 5);
    assert_eq!(hostile_l1.off_expiry, 1);
    assert_eq!(hostile_l1.expired, 1);
    assert_eq!(hostile_l1.refused.len(), 7);

    let l2_index = build_expiry_index(&contracts, EXP_WEEK_1, None);
    let (c_ok, off_ok) = classify_candle_contracts(
        &[CandleContractRow {
            security_id: 20_100,
            segment: "BSE_FNO".to_owned(),
            contract: Some(contract_label("SENSEX", EXP_WEEK_1, 7_980_000, "CE")),
        }],
        &l2_index,
        EXP_WEEK_1,
    );
    assert_eq!(off_ok, None);
    assert_eq!(
        classify_expiry_scope(ExpiryScopeInputs {
            artifact_read: true,
            rows_read_ok: true,
            truncated: false,
            live_not_final: None,
            counts: c_ok,
        }),
        (ExpiryScopeVerdict::Clean, "all_current_expiry")
    );
    let (c_far, _) = classify_candle_contracts(
        &[CandleContractRow {
            security_id: 20_200,
            segment: "BSE_FNO".to_owned(),
            contract: Some(contract_label("SENSEX", EXP_WEEK_2, 7_980_000, "CE")),
        }],
        &l2_index,
        EXP_WEEK_1,
    );
    assert_eq!(
        classify_expiry_scope(ExpiryScopeInputs {
            artifact_read: true,
            rows_read_ok: true,
            truncated: false,
            live_not_final: None,
            counts: c_far,
        }),
        (ExpiryScopeVerdict::Violation, "off_expiry")
    );
    for (id, u_name, strike) in [
        (30_100_i64, "BANKEX", 5_480_000_i64),
        (30_200, "SENSEX50", 2_480_000),
        (30_300, "RELIANCE", 138_000),
        (30_400, "SENSEX", 8_000_000),
        (30_401, "NIFTY", 2_400_000),
    ] {
        let (c_bad, _) = classify_candle_contracts(
            &[CandleContractRow {
                security_id: id,
                segment: "BSE_FNO".to_owned(),
                contract: Some(contract_label(u_name, EXP_WEEK_1, strike, "CE")),
            }],
            &l2_index,
            EXP_WEEK_1,
        );
        assert_eq!(
            c_bad.contracts_checked, 0,
            "unauthorized BSE id {id} must not be judged valid"
        );
        assert_eq!(
            c_bad.unverifiable(),
            1,
            "unauthorized BSE id {id} must be unverifiable: {c_bad:?}"
        );
        assert_eq!(
            classify_expiry_scope(ExpiryScopeInputs {
                artifact_read: true,
                rows_read_ok: true,
                truncated: false,
                live_not_final: None,
                counts: c_bad,
            }),
            (ExpiryScopeVerdict::Partial, "no_rows")
        );
    }

    // (e) contract_clock_book & contract_clock_check:
    let mid_exp = ist_midnight_secs(EXP_WEEK_1).expect("valid midnight");
    let day_num = mid_exp.div_euclid(SECS_PER_DAY);
    let clk_exp = clock_of_row(&sensex_w1[0], EXP_WEEK_1, SessionKind::Regular)
        .expect("SENSEX OPTIDX expiry day");
    assert_eq!(clk_exp.kind, DerivativeKind::Index);
    assert!(clk_exp.expires_today);
    assert_eq!(clk_exp.close_today_ist_secs - mid_exp, H15_30);

    let clk_non_exp = clock_of_row(&sensex_w2[0], EXP_WEEK_1, SessionKind::Regular)
        .expect("SENSEX OPTIDX non-expiry day");
    assert_eq!(clk_non_exp.kind, DerivativeKind::Index);
    assert!(!clk_non_exp.expires_today);
    assert_eq!(clk_non_exp.close_today_ist_secs - mid_exp, H15_45);

    for bad_row in [
        &bankex_chain[0],
        &sensex50_chain[0],
        &bse_optstk_chain[0],
        &bse_sensex_optstk,
        &bse_nifty_optidx,
    ] {
        assert_eq!(
            clock_of_row(bad_row, EXP_WEEK_1, SessionKind::Regular),
            Err(CloseRefusal::VenueNotCovered)
        );
    }
    let book = ContractClockBook::new();
    assert!(book.publish(&contracts, EXP_WEEK_1, SessionKind::Regular));
    assert_eq!(
        book.clock((20_100, ExchangeSegment::BseFno), day_num),
        Ok(clk_exp)
    );
    assert_eq!(
        book.clock((20_200, ExchangeSegment::BseFno), day_num),
        Ok(clk_non_exp)
    );
    for bad_id in [30_100, 30_200, 30_300, 30_400, 30_401] {
        assert_eq!(
            book.clock((bad_id, ExchangeSegment::BseFno), day_num),
            Err(ClockUnknown::Refused(CloseRefusal::VenueNotCovered))
        );
    }
    let row_refs: Vec<&ContractRow> = contracts.iter().collect();
    assert_eq!(
        judge_last_trades(
            &row_refs,
            &[
                ((20_100, ExchangeSegment::BseFno), mid_exp + H15_30 - 1),
                ((20_200, ExchangeSegment::BseFno), mid_exp + H15_45 - 1),
            ],
            EXP_WEEK_1,
            SessionKind::Regular,
        )
        .verdict,
        ClockVerdict::Clean
    );
    assert_eq!(
        judge_last_trades(
            &row_refs,
            &[(
                (20_100, ExchangeSegment::BseFno),
                mid_exp + H15_30 + LATE_TRADE_GRACE_SECS + 1
            )],
            EXP_WEEK_1,
            SessionKind::Regular,
        )
        .verdict,
        ClockVerdict::LateTrades
    );
    let unauth_judge = judge_last_trades(
        &row_refs,
        &[
            ((30_100, ExchangeSegment::BseFno), mid_exp + H15_30 - 1),
            ((30_200, ExchangeSegment::BseFno), mid_exp + H15_30 - 1),
            ((30_300, ExchangeSegment::BseFno), mid_exp + H15_30 - 1),
        ],
        EXP_WEEK_1,
        SessionKind::Regular,
    );
    assert_eq!(unauth_judge.verdict, ClockVerdict::NotJudged);
    assert_eq!(unauth_judge.unknown_contracts, 3);

    // (f) contract_underlying_map: legs_from_artifact & labels_from_artifact.
    let symbols: HashMap<String, (u64, u8)> = HashMap::from([
        ("NIFTY".to_owned(), (13, EXCHANGE_SEGMENT_IDX_I)),
        ("BANKNIFTY".to_owned(), (25, EXCHANGE_SEGMENT_IDX_I)),
        (
            "SENSEX".to_owned(),
            (BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I),
        ),
        ("BANKEX".to_owned(), (69, EXCHANGE_SEGMENT_IDX_I)),
        ("SENSEX50".to_owned(), (70, EXCHANGE_SEGMENT_IDX_I)),
        ("RELIANCE".to_owned(), (2_885, EXCHANGE_SEGMENT_NSE_EQ)),
    ]);
    let probe_rows = vec![
        sensex_w1[0].clone(),
        bankex_chain[0].clone(),
        sensex50_chain[0].clone(),
        bse_optstk_chain[0].clone(),
        bse_sensex_optstk.clone(),
        bse_nifty_optidx.clone(),
    ];
    let (legs, refusals) = legs_from_artifact(&probe_rows, &symbols);
    assert_eq!(legs.len(), 1);
    assert_eq!(legs[0].contract_security_id, 20_100);
    assert_eq!(
        legs[0].underlying_security_id,
        i64::try_from(BSE_SENSEX_INDEX_SECURITY_ID).expect("fits i64")
    );
    assert_eq!(legs[0].contract_segment, ExchangeSegment::BseFno);
    assert_eq!(legs[0].family, OptionFamily::Index);
    assert_eq!(
        refusals,
        vec![
            (30_100, LegRefusal::UnsupportedSegment),
            (30_200, LegRefusal::UnsupportedSegment),
            (30_300, LegRefusal::UnsupportedSegment),
            (30_400, LegRefusal::UnsupportedSegment),
            (30_401, LegRefusal::UnsupportedSegment),
        ]
    );
    let labels = labels_from_artifact(&probe_rows);
    assert_eq!(labels.len(), 1);
    assert_eq!(
        labels
            .get(&(20_100, ExchangeSegment::BseFno))
            .map(AsRef::as_ref),
        Some("SENSEX-17Dec2026-79800-CE")
    );

    // (g) leg_identity::publish_leg_identities admits SENSEX OPTIDX and refuses BANKEX/SENSEX50/OPTSTK.
    let reader = shared_leg_identity_index();
    let published = publish_leg_identities(&probe_rows, EXP_WEEK_1);
    assert_eq!(published, 1);
    let guard = reader.load();
    let (day, map) = &**guard.as_ref().expect("published leg identities");
    assert_eq!(*day, d(2026, 12, 17));
    let sensex_ident = map
        .get(&(20_100, EXCHANGE_SEGMENT_BSE_FNO))
        .expect("SENSEX OPTIDX published");
    assert_eq!(&*sensex_ident.underlying, "SENSEX");
    assert_eq!(sensex_ident.strike_paise, 7_980_000);
    assert_eq!(sensex_ident.option_type, OptionType::Call);
    for bad_id in [30_100, 30_200, 30_300, 30_400, 30_401] {
        assert!(!map.contains_key(&(bad_id, EXCHANGE_SEGMENT_BSE_FNO)));
    }

    // (h) option_chain::layout refuses BANKEX, SENSEX50, BSE OPTSTK, and BSE NIFTY without inflating unplaced.
    let cal = wave52_calendar();
    let facts = build_contract_facts(&contracts, d(2026, 12, 17), &cal, &[]);
    let watched = [
        (20_100_u64, EXCHANGE_SEGMENT_BSE_FNO),
        (30_100, EXCHANGE_SEGMENT_BSE_FNO),
        (30_200, EXCHANGE_SEGMENT_BSE_FNO),
        (30_300, EXCHANGE_SEGMENT_BSE_FNO),
        (30_400, EXCHANGE_SEGMENT_BSE_FNO),
        (30_401, EXCHANGE_SEGMENT_BSE_FNO),
    ];
    let layout = build_layout(&facts, &watched, |_| {
        Some((BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I))
    });
    assert_eq!(layout.unplaced, 0);
    assert_eq!(layout.groups.len(), 1);
    assert_eq!(&*layout.groups[0].underlying, "SENSEX");
    assert_eq!(layout.groups[0].option_segment, EXCHANGE_SEGMENT_BSE_FNO);
    assert_eq!(layout.groups[0].kind, DerivativeKind::Index);
    assert_eq!(layout.groups[0].expiry_ymd, EXP_WEEK_1);
    assert_eq!(layout.rows.len(), 8);
}

// ---------------------------------------------------------------------------
// 4. Composite Key Isolation (I-P1-11) & Option Chain / PCR / Greeks / OI Parity
// ---------------------------------------------------------------------------

#[test]
fn test_wave52_composite_key_isolation_chain_pcr_greeks_and_yesterday_oi_parity() {
    const TODAY_YMD: u32 = 2026_1215;
    const EXPIRY_YMD: u32 = 2026_1224;
    const SHARED_CE_ATM: u64 = 77_700;
    const SHARED_PE_ATM: u64 = 77_701;
    const SHARED_CE_OTM: u64 = 77_702;
    const SHARED_PE_OTM: u64 = 77_703;
    const SHARED_FUT_ID: u64 = 77_710;

    let today_date = d(2026, 12, 15);
    let cal = wave52_calendar();

    // Verify holds_options truth table.
    const { assert!(holds_options(EXCHANGE_SEGMENT_NSE_FNO)) };
    const { assert!(holds_options(EXCHANGE_SEGMENT_BSE_FNO)) };
    const { assert!(holds_options(EXCHANGE_SEGMENT_MCX_COMM)) };
    const { assert!(!holds_options(EXCHANGE_SEGMENT_IDX_I)) };
    const { assert!(!holds_options(EXCHANGE_SEGMENT_NSE_EQ)) };
    const { assert!(!holds_options(EXCHANGE_SEGMENT_BSE_EQ)) };

    // Build rows with IDENTICAL numeric security_ids (77_700..77_703) across
    // NSE_FNO (NIFTY), BSE_FNO (SENSEX), and MCX_COMM (CRUDEOIL), plus futures
    // sharing 77_710 across NSE_FNO, BSE_FNO, and MCX_COMM.
    let mut master_rows = vec![
        master_future(
            SHARED_FUT_ID,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexFuture,
            "NIFTY",
            EXPIRY_YMD,
        ),
        master_future(
            SHARED_FUT_ID,
            CSV_EXCHANGE_BSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexFuture,
            "SENSEX",
            EXPIRY_YMD,
        ),
        master_future(
            SHARED_FUT_ID,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityFuture,
            "CRUDEOIL",
            EXPIRY_YMD,
        ),
    ];
    for (strike_idx, (ce_id, pe_id)) in [
        (SHARED_CE_ATM, SHARED_PE_ATM),
        (SHARED_CE_OTM, SHARED_PE_OTM),
    ]
    .into_iter()
    .enumerate()
    {
        let step = i64::try_from(strike_idx).expect("fits i64");
        // NSE NIFTY OPTIDX
        master_rows.push(master_option(
            ce_id,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexOption,
            "NIFTY",
            EXPIRY_YMD,
            24_500 + step * 50,
            MasterOptionLeg::Call,
        ));
        master_rows.push(master_option(
            pe_id,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexOption,
            "NIFTY",
            EXPIRY_YMD,
            24_500 + step * 50,
            MasterOptionLeg::Put,
        ));
        // BSE SENSEX OPTIDX — IDENTICAL security_ids!
        master_rows.push(master_option(
            ce_id,
            CSV_EXCHANGE_BSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexOption,
            "SENSEX",
            EXPIRY_YMD,
            80_000 + step * 100,
            MasterOptionLeg::Call,
        ));
        master_rows.push(master_option(
            pe_id,
            CSV_EXCHANGE_BSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexOption,
            "SENSEX",
            EXPIRY_YMD,
            80_000 + step * 100,
            MasterOptionLeg::Put,
        ));
        // MCX CRUDEOIL OPTFUT — IDENTICAL security_ids!
        master_rows.push(master_option(
            ce_id,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityOption,
            "CRUDEOIL",
            EXPIRY_YMD,
            6_000 + step * 50,
            MasterOptionLeg::Call,
        ));
        master_rows.push(master_option(
            pe_id,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityOption,
            "CRUDEOIL",
            EXPIRY_YMD,
            6_000 + step * 50,
            MasterOptionLeg::Put,
        ));
    }

    let spots = HashMap::from([
        ("SENSEX".to_owned(), 8_000_000_i64),
        ("CRUDEOIL".to_owned(), 600_000_i64),
    ]);
    let sel = select_contract_universe(&master_rows, &spots, TODAY_YMD, MAX_DAILY_UNIVERSE_SIZE);
    assert_eq!(
        sel.deduped, 0,
        "composite keys across segments must never collide"
    );
    assert_eq!(sel.index_futures, 2);
    assert_eq!(sel.commodity_futures, 1);
    assert_eq!(sel.index_options, 8, "4 NIFTY + 4 BSE SENSEX");
    assert_eq!(sel.commodity_options, 4);
    for seg in [
        ExchangeSegment::NseFno,
        ExchangeSegment::BseFno,
        ExchangeSegment::McxComm,
    ] {
        assert!(sel.instruments.contains(&sub(SHARED_CE_ATM, seg)));
        assert!(sel.instruments.contains(&sub(SHARED_FUT_ID, seg)));
    }

    // Labels keep all 3 segments strictly isolated under the identical numeric IDs.
    let artifact = contract_rows_from_master(&master_rows);
    let olabels = option_labels_from(&artifact, TODAY_YMD);
    let flabels = future_labels_from(&artifact, TODAY_YMD);
    let ce_i64 = i64::try_from(SHARED_CE_ATM).expect("fits i64");
    let fut_i64 = i64::try_from(SHARED_FUT_ID).expect("fits i64");
    assert_eq!(
        olabels.get(&(ce_i64, "NSE_FNO")).map(|s| &**s),
        Some("NIFTY-24Dec2026-24500-CE")
    );
    assert_eq!(
        olabels.get(&(ce_i64, "BSE_FNO")).map(|s| &**s),
        Some("SENSEX-24Dec2026-80000-CE")
    );
    assert_eq!(
        olabels.get(&(ce_i64, "MCX_COMM")).map(|s| &**s),
        Some("CRUDEOIL-24Dec2026-6000-CE")
    );
    assert_eq!(
        flabels.get(&(fut_i64, "NSE_FNO")).map(|s| &**s),
        Some("NIFTY-24Dec2026-FUT")
    );
    assert_eq!(
        flabels.get(&(fut_i64, "BSE_FNO")).map(|s| &**s),
        Some("SENSEX-24Dec2026-FUT")
    );
    assert_eq!(
        flabels.get(&(fut_i64, "MCX_COMM")).map(|s| &**s),
        Some("CRUDEOIL-24Dec2026-FUT")
    );

    // Cross-segment NIFTY OPTIDX vs BSE SENSEX FUTIDX sharing bare ID 77_700 never collide in facts or layout.
    let cross_fut_rows = vec![
        contract_option(
            SHARED_CE_ATM,
            CSV_EXCHANGE_NSE,
            CSV_INSTRUMENT_OPTIDX,
            "NIFTY",
            EXPIRY_YMD,
            2_450_000,
            "CE",
            75,
        ),
        contract_future(
            SHARED_CE_ATM,
            CSV_EXCHANGE_BSE,
            CSV_INSTRUMENT_FUTIDX,
            "SENSEX",
            EXPIRY_YMD,
            20,
        ),
    ];
    let cross_facts = build_contract_facts(&cross_fut_rows, today_date, &cal, &[]);
    let cross_layout = build_layout(
        &cross_facts,
        &[
            (SHARED_CE_ATM, EXCHANGE_SEGMENT_NSE_FNO),
            (SHARED_CE_ATM, EXCHANGE_SEGMENT_BSE_FNO),
        ],
        |_| Some((13, EXCHANGE_SEGMENT_IDX_I)),
    );
    assert_eq!(cross_layout.unplaced, 0);
    assert_eq!(cross_layout.groups.len(), 1);
    assert_eq!(&*cross_layout.groups[0].underlying, "NIFTY");
    let day_num = date_ist_day(today_date);
    let ten_am = ist_day_start_secs(today_date) + 10 * 3_600;
    let mut cross_keeper = ChainKeeper::new(0.06, 5);
    cross_keeper.roll_to(day_num);
    cross_keeper.on_packet(
        &full_packet(
            SHARED_CE_ATM,
            EXCHANGE_SEGMENT_NSE_FNO,
            ten_am,
            220.0,
            219.0,
            221.0,
            1_000,
            5_000,
        ),
        Some(2_450_000),
    );
    cross_keeper.on_packet(
        &full_packet(
            SHARED_CE_ATM,
            EXCHANGE_SEGMENT_BSE_FNO,
            ten_am,
            80_100.0,
            80_090.0,
            80_110.0,
            200,
            1_000,
        ),
        Some(8_000_000),
    );
    cross_keeper.prune_known_non_options(&cross_facts);
    assert!(
        cross_keeper
            .reading((SHARED_CE_ATM, EXCHANGE_SEGMENT_NSE_FNO))
            .is_some(),
        "NSE option sharing bare ID with BSE future must survive pruning"
    );
    assert!(
        cross_keeper
            .reading((SHARED_CE_ATM, EXCHANGE_SEGMENT_BSE_FNO))
            .is_none(),
        "BSE future sharing bare ID with NSE option must be pruned"
    );

    // Full 3-segment option chain layout + ChainKeeper picture (PCR, Greeks, ends_of, Yesterday OI).
    let facts = build_contract_facts(&artifact, today_date, &cal, &[]);
    let mcx_day = McxContractsDay::from_rows(&artifact, today_date);
    let watched = [
        (SHARED_CE_ATM, EXCHANGE_SEGMENT_NSE_FNO),
        (SHARED_PE_ATM, EXCHANGE_SEGMENT_NSE_FNO),
        (SHARED_CE_OTM, EXCHANGE_SEGMENT_NSE_FNO),
        (SHARED_PE_OTM, EXCHANGE_SEGMENT_NSE_FNO),
        (SHARED_CE_ATM, EXCHANGE_SEGMENT_BSE_FNO),
        (SHARED_PE_ATM, EXCHANGE_SEGMENT_BSE_FNO),
        (SHARED_CE_OTM, EXCHANGE_SEGMENT_BSE_FNO),
        (SHARED_PE_OTM, EXCHANGE_SEGMENT_BSE_FNO),
        (SHARED_CE_ATM, EXCHANGE_SEGMENT_MCX_COMM),
        (SHARED_PE_ATM, EXCHANGE_SEGMENT_MCX_COMM),
        (SHARED_FUT_ID, EXCHANGE_SEGMENT_BSE_FNO),
        (SHARED_FUT_ID, EXCHANGE_SEGMENT_MCX_COMM),
    ];
    let layout = build_layout_with_mcx(&facts, Some(&mcx_day), &watched, |k| match k.1 {
        EXCHANGE_SEGMENT_NSE_FNO => Some((13, EXCHANGE_SEGMENT_IDX_I)),
        EXCHANGE_SEGMENT_BSE_FNO => Some((BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I)),
        _ => None,
    });
    assert_eq!(layout.unplaced, 0);
    assert_eq!(layout.groups.len(), 3);

    // Yesterday OI parsing via `same_contracts_for_segments`: identical numeric IDs
    // on NSE_FNO and BSE_FNO remain strictly isolated!
    let prev_day = d(2026, 12, 14);
    let prev_nse_close =
        options_close_ist_secs_for_segment(&cal, prev_day, EXCHANGE_SEGMENT_NSE_FNO)
            .expect("NSE close");
    let prev_bse_close =
        options_close_ist_secs_for_segment(&cal, prev_day, EXCHANGE_SEGMENT_BSE_FNO)
            .expect("BSE close");
    assert_eq!(prev_bse_close, prev_nse_close);
    assert_eq!(
        options_close_ist_secs_for_segment(&cal, prev_day, EXCHANGE_SEGMENT_BSE_EQ),
        None
    );
    let prev_mcx_close =
        options_close_ist_secs_for_segment(&cal, prev_day, EXCHANGE_SEGMENT_MCX_COMM);

    let y_rows: Vec<Cells> = vec![
        (
            ce_i64,
            "NSE_FNO".to_owned(),
            Some("NIFTY-24Dec2026-24500-CE".to_owned()),
            4_000,
            ist_micros(prev_day, hms(15, 44, 0)),
        ),
        (
            ce_i64,
            "BSE_FNO".to_owned(),
            Some("SENSEX-24Dec2026-80000-CE".to_owned()),
            1_500,
            ist_micros(prev_day, hms(15, 44, 0)),
        ),
        (
            i64::try_from(SHARED_PE_ATM).expect("fits i64"),
            "BSE_FNO".to_owned(),
            Some("SENSEX-24Dec2026-80000-PE".to_owned()),
            2_500,
            ist_micros(prev_day, hms(15, 44, 0)),
        ),
    ];
    let y_shares =
        same_contracts_for_segments(&y_rows, prev_nse_close, prev_mcx_close, |k| match k {
            (SHARED_CE_ATM, EXCHANGE_SEGMENT_NSE_FNO) => {
                Some("NIFTY-24Dec2026-24500-CE".to_owned())
            }
            (SHARED_CE_ATM, EXCHANGE_SEGMENT_BSE_FNO) => {
                Some("SENSEX-24Dec2026-80000-CE".to_owned())
            }
            (SHARED_PE_ATM, EXCHANGE_SEGMENT_BSE_FNO) => {
                Some("SENSEX-24Dec2026-80000-PE".to_owned())
            }
            _ => None,
        })
        .expect("both NSE_FNO and BSE_FNO yesterday bars accepted");
    assert_eq!(
        y_shares.get(&(SHARED_CE_ATM, EXCHANGE_SEGMENT_NSE_FNO)),
        Some(&4_000)
    );
    assert_eq!(
        y_shares.get(&(SHARED_CE_ATM, EXCHANGE_SEGMENT_BSE_FNO)),
        Some(&1_500)
    );
    assert_eq!(
        y_shares.get(&(SHARED_PE_ATM, EXCHANGE_SEGMENT_BSE_FNO)),
        Some(&2_500)
    );

    // Truncated BSE_FNO bar (> 5m before 15:45 close) is rejected cleanly.
    let truncated_bse: Vec<Cells> = vec![(
        ce_i64,
        "BSE_FNO".to_owned(),
        Some("SENSEX-24Dec2026-80000-CE".to_owned()),
        1_500,
        ist_micros(prev_day, hms(15, 39, 0)),
    )];
    assert!(
        same_contracts_for_segments(&truncated_bse, prev_nse_close, prev_mcx_close, |_| {
            Some("SENSEX-24Dec2026-80000-CE".to_owned())
        })
        .is_err()
    );

    // Feed live packets into ChainKeeper and build snapshot.
    let mut keeper = ChainKeeper::new(0.065, 5);
    keeper.roll_to(day_num);
    keeper.set_layout(layout);
    let at_1030 = ist_day_start_secs(today_date) + 10 * 3_600 + 30 * 60;
    keeper.on_packet(
        &full_packet(
            SHARED_CE_ATM,
            EXCHANGE_SEGMENT_NSE_FNO,
            at_1030 + 10,
            260.0,
            259.0,
            261.0,
            12_000,
            5_500,
        ),
        Some(2_450_000),
    );
    keeper.on_packet(
        &full_packet(
            SHARED_PE_ATM,
            EXCHANGE_SEGMENT_NSE_FNO,
            at_1030 + 10,
            210.0,
            209.0,
            211.0,
            10_000,
            6_000,
        ),
        Some(2_450_000),
    );
    keeper.on_packet(
        &full_packet(
            SHARED_CE_ATM,
            EXCHANGE_SEGMENT_BSE_FNO,
            at_1030 + 10,
            850.0,
            848.0,
            852.0,
            4_000,
            2_200,
        ),
        Some(8_000_000),
    );
    keeper.on_packet(
        &full_packet(
            SHARED_PE_ATM,
            EXCHANGE_SEGMENT_BSE_FNO,
            at_1030 + 10,
            720.0,
            718.0,
            722.0,
            6_000,
            3_300,
        ),
        Some(8_000_000),
    );
    // BSE SENSEX future packet arriving early -> pruned by prune_known_non_options without touching SENSEX options!
    keeper.on_packet(
        &full_packet(
            SHARED_FUT_ID,
            EXCHANGE_SEGMENT_BSE_FNO,
            at_1030 + 10,
            80_250.0,
            80_240.0,
            80_260.0,
            500,
            900,
        ),
        Some(8_000_000),
    );
    keeper.prune_known_non_options(&facts);
    assert!(
        keeper
            .reading((SHARED_FUT_ID, EXCHANGE_SEGMENT_BSE_FNO))
            .is_none()
    );
    assert!(
        keeper
            .reading((SHARED_CE_ATM, EXCHANGE_SEGMENT_BSE_FNO))
            .is_some()
    );

    let y_oi = YesterdayOpenInterest {
        day: today_date,
        shares: y_shares,
    };
    let moment = Moment {
        now_ist_ns: (at_1030 + 62) * NANOS_PER_SEC,
        minute_ist_secs: at_1030,
        session: SessionKind::Regular,
        packets_missed: 0,
    };
    let snap = keeper
        .picture(
            &moment,
            |k| match k {
                (13, EXCHANGE_SEGMENT_IDX_I) => Some(Spot {
                    paise: 2_450_000,
                    trade_ist_secs: at_1030 + 5,
                }),
                (id, EXCHANGE_SEGMENT_IDX_I) if id == BSE_SENSEX_INDEX_SECURITY_ID => Some(Spot {
                    paise: 8_000_000,
                    trade_ist_secs: at_1030 + 5,
                }),
                _ => None,
            },
            Some(&y_oi),
            || {},
        )
        .expect("snapshot builds");

    let nse_g = snap
        .groups
        .iter()
        .find(|g| g.option_segment == EXCHANGE_SEGMENT_NSE_FNO)
        .expect("NIFTY group");
    let bse_g = snap
        .groups
        .iter()
        .find(|g| g.option_segment == EXCHANGE_SEGMENT_BSE_FNO)
        .expect("SENSEX group");
    assert_eq!(&*bse_g.underlying, "SENSEX");
    assert_eq!(bse_g.spot_paise, Some(8_000_000));
    assert_eq!(bse_g.at_the_money_paise, Ok(8_000_000));
    // keeper::ends_of parity: BSE_FNO matches NSE_FNO expiry close (15:30 IST on expiry day).
    let expected_end = ist_midnight_secs(EXPIRY_YMD).expect("exp mid") + H15_30;
    assert_eq!(nse_g.ends_ist_secs, Ok(expected_end));
    assert_eq!(bse_g.ends_ist_secs, Ok(expected_end));
    // PCR & OI change parity on BSE SENSEX.
    assert_eq!(bse_g.pcr.calls_heard, 1);
    assert_eq!(bse_g.pcr.puts_heard, 1);
    assert_eq!(bse_g.pcr.call_open_interest_change, 2_200 - 1_500);
    assert_eq!(bse_g.pcr.put_open_interest_change, 3_300 - 2_500);
    assert_eq!(nse_g.pcr.call_open_interest_change, 5_500 - 4_000);

    // Black-Scholes Greeks parity: BSE_FNO SENSEX ATM call gets finite IV, PriceFrom::Trade,
    // and strictly POSITIVE call rho (proving Black-Scholes, NOT Black-76!).
    let bse_ce_row = snap
        .rows_of(bse_g)
        .iter()
        .find(|r| r.security_id == SHARED_CE_ATM)
        .expect("SENSEX ATM CE row");
    assert_eq!(bse_ce_row.open_interest_change, Ok(700));
    let bse_ce_greeks = bse_ce_row
        .greeks
        .expect("SENSEX ATM CE Black-Scholes Greeks");
    assert_eq!(bse_ce_greeks.price_from, PriceFrom::Trade);
    assert!(bse_ce_greeks.implied_volatility > 0.0 && bse_ce_greeks.implied_volatility.is_finite());
    assert!(
        bse_ce_greeks.rho_per_rate_point > 0.0,
        "BSE SENSEX must use Black-Scholes (positive call rho), got {}",
        bse_ce_greeks.rho_per_rate_point
    );

    // Identical inputs on NSE_FNO vs BSE_FNO produce byte-identical Greeks!
    let mut nse_clone = bse_ce_row.clone();
    nse_clone.segment = EXCHANGE_SEGMENT_NSE_FNO;
    let g_input = GreeksInput {
        now_ist_ns: moment.now_ist_ns,
        ends_ist_secs: Ok(expected_end),
        yearly_rate: 0.065,
        spot_traded_ist_secs: Some(at_1030 + 5),
    };
    assert_eq!(
        greeks_of(bse_ce_row, &g_input),
        greeks_of(&nse_clone, &g_input),
        "BSE_FNO and NSE_FNO must produce identical Black-Scholes Greeks on identical inputs"
    );

    // Spot staleness clamp: BSE_FNO clamps at 15:30 IST identically to NSE_FNO (not MCX 23:55).
    let nse_close = ist_day_start_secs(today_date) + i64::from(CAS_WINDOW_OPEN_SECS_OF_DAY_IST);
    assert!(!spot_had_stopped_for_segment(
        EXCHANGE_SEGMENT_BSE_FNO,
        nse_close + 600,
        nse_close - SPOT_BELONGS_SECS
    ));
    assert!(spot_had_stopped_for_segment(
        EXCHANGE_SEGMENT_BSE_FNO,
        nse_close + 600,
        nse_close - SPOT_BELONGS_SECS - 1
    ));

    // Special session on expiry day yields NoClosingTime on BSE_FNO (matching NSE_FNO).
    let exp_day_num = date_ist_day(d(2026, 12, 24));
    let mut sp_keeper = ChainKeeper::new(0.065, 5);
    sp_keeper.roll_to(exp_day_num);
    let exp_facts = build_contract_facts(&artifact, d(2026, 12, 24), &cal, &[]);
    let exp_layout = build_layout(
        &exp_facts,
        &[(SHARED_CE_ATM, EXCHANGE_SEGMENT_BSE_FNO)],
        |_| Some((BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I)),
    );
    sp_keeper.set_layout(exp_layout);
    let sp_snap = sp_keeper
        .picture(
            &Moment {
                now_ist_ns: (ist_day_start_secs(d(2026, 12, 24)) + 10 * 3_600) * NANOS_PER_SEC,
                minute_ist_secs: ist_day_start_secs(d(2026, 12, 24)) + 10 * 3_600,
                session: SessionKind::Special,
                packets_missed: 0,
            },
            |_| None,
            None,
            || {},
        )
        .expect("special snapshot");
    assert_eq!(sp_snap.groups[0].ends_ist_secs, Err(Unknown::NoClosingTime));

    // history::saved::is_saved_for_segment & yesterday::options_close_ist_secs_for_segment parity:
    // Exact parity between BSE_FNO and NSE_FNO across weekdays, Budget Saturday, Muhurat, holidays.
    let at = |date: NaiveDate, h: u32, m: u32| ist_day_start_secs(date) + i64::from(hms(h, m, 0));
    for date in [
        d(2026, 12, 15), // regular winter weekday
        d(2026, 7, 15),  // regular summer weekday
        d(2027, 2, 6),   // Union Budget Saturday FullDay
        d(2026, 11, 8),  // Diwali Muhurat Sunday
        d(2026, 12, 25), // Christmas holiday
    ] {
        assert_eq!(
            options_close_ist_secs_for_segment(&cal, date, EXCHANGE_SEGMENT_BSE_FNO),
            options_close_ist_secs_for_segment(&cal, date, EXCHANGE_SEGMENT_NSE_FNO),
            "close parity mismatch on {date}"
        );
        assert_eq!(
            options_close_ist_secs_for_segment(&cal, date, EXCHANGE_SEGMENT_BSE_EQ),
            None
        );
        for (h, m) in [
            (9, 14),
            (9, 15),
            (12, 0),
            (15, 44),
            (15, 45),
            (18, 30),
            (19, 15),
            (22, 0),
        ] {
            let ts = at(date, h, m);
            let nse_saved = is_saved(&cal, ts);
            assert_eq!(
                is_saved_for_segment(&cal, EXCHANGE_SEGMENT_BSE_FNO, ts),
                nse_saved,
                "is_saved_for_segment(BSE_FNO) diverged from NSE on {date} {h:02}:{m:02}"
            );
            assert_eq!(
                is_saved_for_segment(&cal, EXCHANGE_SEGMENT_NSE_FNO, ts),
                nse_saved
            );
            assert!(
                !is_saved_for_segment(&cal, EXCHANGE_SEGMENT_BSE_EQ, ts),
                "BSE_EQ must never be saved on {date} {h:02}:{m:02}"
            );
        }
    }

    // Source-scan parity pins for private `save::group_window_open` and `yesterday::newest_open_interest_sql`.
    let save_src = std::fs::read_to_string(repo_root().join("crates/app/src/option_chain/save.rs"))
        .expect("read save.rs");
    let save_prod = strip_rust_comments(&production_code_only(&save_src));
    assert!(
        save_prod.contains("EXCHANGE_SEGMENT_NSE_FNO | EXCHANGE_SEGMENT_BSE_FNO"),
        "save::group_window_open must match EXCHANGE_SEGMENT_NSE_FNO | EXCHANGE_SEGMENT_BSE_FNO"
    );
    let yesterday_src =
        std::fs::read_to_string(repo_root().join("crates/app/src/option_chain/yesterday.rs"))
            .expect("read yesterday.rs");
    let yesterday_prod = strip_rust_comments(&production_code_only(&yesterday_src));
    assert!(
        yesterday_prod.contains("'BSE_FNO'"),
        "yesterday.rs SQL must query 'BSE_FNO' alongside 'NSE_FNO' and 'MCX_COMM'"
    );
}

// ---------------------------------------------------------------------------
// 5. `dhan_feed_stack.rs` Late Top-Up, Chase & Retry Wiring Pin
// ---------------------------------------------------------------------------

#[test]
fn test_wave52_dhan_feed_stack_late_topup_and_chase_wiring_pin() {
    let raw = std::fs::read_to_string(repo_root().join("crates/app/src/dhan_feed_stack.rs"))
        .expect("read dhan_feed_stack.rs");
    let prod = strip_rust_comments(&production_code_only(&raw));

    // 1. `dial_bse_index_without_spot` initialized and captured at contract dial.
    assert!(
        prod.contains("let mut dial_bse_index_without_spot: Option<usize> = None;"),
        "dhan_feed_stack.rs must declare `dial_bse_index_without_spot`"
    );
    assert!(
        prod.contains("dial_bse_index_without_spot =")
            && prod.contains("Some(contracts.bse_index_underlyings_without_spot)"),
        "dhan_feed_stack.rs must record `contracts.bse_index_underlyings_without_spot` at contract dial"
    );

    // 2. `newly_priced` counts newly-priced BSE index underlyings (SENSEX at 09:15).
    let newly_idx = prod
        .find("let newly_priced =")
        .expect("`let newly_priced =` in dhan_feed_stack.rs");
    let newly_stmt = &prod[newly_idx..newly_idx + prod[newly_idx..].find(';').expect("stmt end")];
    assert!(
        newly_stmt.contains("dial_bse_index_without_spot")
            && newly_stmt.contains("contracts.bse_index_underlyings_without_spot"),
        "`newly_priced` must include `dial_bse_index_without_spot - contracts.bse_index_underlyings_without_spot`; got: {newly_stmt}"
    );

    // 3. `chasing` stays active while BSE SENSEX awaits its first 09:15 spot print.
    let chasing_idx = prod
        .find("let chasing =")
        .expect("`let chasing =` in dhan_feed_stack.rs");
    let chasing_stmt =
        &prod[chasing_idx..chasing_idx + prod[chasing_idx..].find(';').expect("stmt end")];
    assert!(
        chasing_stmt.contains("contracts.bse_index_underlyings_without_spot > 0"),
        "`chasing` must keep the late top-up loop alive while `contracts.bse_index_underlyings_without_spot > 0`; got: {chasing_stmt}"
    );

    // 4. `attach_retry_secs` polls fast while `bse_index_underlyings_without_spot > 0`.
    let retry_idx = prod
        .find("attach_retry_secs(")
        .expect("`attach_retry_secs(` call in dhan_feed_stack.rs");
    let retry_stmt = &prod[retry_idx..retry_idx + prod[retry_idx..].find(';').expect("stmt end")];
    assert!(
        retry_stmt.contains("contracts.bse_index_underlyings_without_spot"),
        "`attach_retry_secs` must include `contracts.bse_index_underlyings_without_spot`; got: {retry_stmt}"
    );
}

// ---------------------------------------------------------------------------
// 6. Red-Team Regression & Edge-Case Coverage (Defects #1–#3 + Edge Cases)
// ---------------------------------------------------------------------------

#[test]
fn test_wave52_stub_only_sensex_chain_flags_missing_and_reserves_zero_for_mcx() {
    const TODAY: u32 = 2026_1215;
    const EXP_WEEKLY_NEAR: u32 = 2026_1217;
    const EXP_WEEKLY_FAR: u32 = 2026_1224;
    const EXP_MONTH_2: u32 = 2027_0128;
    const EXP_MONTH_3: u32 = 2027_0225;

    let u = build_25k_universe(EXP_WEEKLY_NEAR, EXP_WEEKLY_FAR, EXP_MONTH_2, EXP_MONTH_3);
    // Replace full SENSEX chains with a 2-leg stub ONLY (< MIN_LEGS_FOR_A_REAL_EXPIRY = 4).
    let mut rows = u.base_rows;
    rows.push(master_option(
        900_001,
        CSV_EXCHANGE_BSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "SENSEX",
        EXP_WEEKLY_NEAR,
        80_000,
        MasterOptionLeg::Call,
    ));
    rows.push(master_option(
        900_002,
        CSV_EXCHANGE_BSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "SENSEX",
        EXP_WEEKLY_NEAR,
        80_000,
        MasterOptionLeg::Put,
    ));

    // Priced stub-only SENSEX: flagged in `missing_index_chains`, 0 SENSEX legs selected.
    let mut priced_spots = u.base_spots.clone();
    priced_spots.insert("SENSEX".to_owned(), 8_000_000);
    let priced = select_contract_universe(&rows, &priced_spots, TODAY, MAX_DAILY_UNIVERSE_SIZE);
    assert!(
        priced.missing_index_chains.contains(&"SENSEX"),
        "stub-only SENSEX (< 4 legs) must flag missing_index_chains when priced"
    );
    assert!(contract_verdict_reasons(&priced).contains(&"missing_index_chain"));
    assert_eq!(priced.bse_index_underlyings_without_spot, 0);
    assert_eq!(priced.index_options, 1_100, "only NIFTY + BANKNIFTY");
    assert_eq!(priced.expiries_skipped_as_stubs, 1);

    // Unpriced stub-only SENSEX: `unpriced_sensex_opt_reserve == 0`, so MCX keeps full window 14!
    let unpriced = select_contract_universe(&rows, &u.base_spots, TODAY, MAX_DAILY_UNIVERSE_SIZE);
    assert!(
        unpriced.missing_index_chains.contains(&"SENSEX"),
        "stub-only SENSEX (< 4 legs) must flag missing_index_chains when unpriced"
    );
    assert_eq!(unpriced.bse_index_underlyings_without_spot, 0);
    assert_eq!(
        unpriced.commodity_atm_window_used, 14,
        "stub-only SENSEX must reserve 0 slots so MCX stays at 14 strikes"
    );
    assert_eq!(unpriced.commodity_options, 580);
}

#[test]
fn test_wave52_tier2b_sensex_option_colliding_with_tier0_sensex_future_is_deduped() {
    const TODAY: u32 = 2026_1215;
    const EXP_NEAR: u32 = 2026_1217;
    const SHARED_ID: u64 = 42_000;

    let mut rows = vec![
        // Tier-0 BSE SENSEX future claiming (SHARED_ID, BseFno).
        master_future(
            SHARED_ID,
            CSV_EXCHANGE_BSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexFuture,
            "SENSEX",
            EXP_NEAR,
        ),
    ];
    // Real 4-leg BSE SENSEX option chain whose first CE leg collides on (SHARED_ID, BseFno).
    let sensex_legs = [
        (SHARED_ID, 80_000, MasterOptionLeg::Call),
        (SHARED_ID + 1, 80_000, MasterOptionLeg::Put),
        (SHARED_ID + 2, 80_100, MasterOptionLeg::Call),
        (SHARED_ID + 3, 80_100, MasterOptionLeg::Put),
    ];
    for (id, strike, leg) in sensex_legs {
        rows.push(master_option(
            id,
            CSV_EXCHANGE_BSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexOption,
            "SENSEX",
            EXP_NEAR,
            strike,
            leg,
        ));
    }

    let spots = HashMap::from([("SENSEX".to_owned(), 8_000_000)]);
    let sel = select_contract_universe(&rows, &spots, TODAY, MAX_DAILY_UNIVERSE_SIZE);
    assert_eq!(sel.index_futures, 1, "Tier-0 SENSEX future wins shared key");
    assert_eq!(
        sel.index_options, 3,
        "remaining 3 non-colliding SENSEX option legs survive"
    );
    assert!(
        sel.deduped >= 1,
        "Tier-2b SENSEX option colliding with Tier-0 future must increment deduped; got {}",
        sel.deduped
    );
    assert_eq!(
        sel.instruments.len(),
        sel.index_futures + sel.index_options,
        "selection total must equal surviving class counts"
    );
    assert_eq!(
        sel.instruments
            .iter()
            .filter(|i| i.security_id == SHARED_ID && i.segment == ExchangeSegment::BseFno)
            .count(),
        1,
        "composite key (SHARED_ID, BseFno) must appear exactly once"
    );
}

#[test]
fn test_wave52_tight_tier3_daytime_dial_preserves_102_slots_for_unpriced_sensex() {
    const TODAY: u32 = 2026_1215;
    const EXP_NEAR: u32 = 2026_1217;

    let mut rows = Vec::new();
    let mut spots = HashMap::new();
    let mut id = 10_000_u64;

    // Tier 2a: NIFTY (4 legs) + BANKNIFTY (4 legs) = 8 legs.
    for idx in ["NIFTY", "BANKNIFTY"] {
        for strike in [24_000_i64, 24_050] {
            for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                rows.push(master_option(
                    id,
                    CSV_EXCHANGE_NSE,
                    CSV_SEGMENT_DERIVATIVE,
                    InstrumentClass::IndexOption,
                    idx,
                    EXP_NEAR,
                    strike,
                    leg,
                ));
                id += 1;
            }
        }
    }

    // Tier 2b: BSE SENSEX nearest weekly (71 strikes × 2 = 142 listed -> ATM ±25 = 102 legs).
    for step in -35_i64..=35 {
        for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
            rows.push(master_option(
                id,
                CSV_EXCHANGE_BSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::IndexOption,
                "SENSEX",
                EXP_NEAR,
                80_000 + step * 100,
                leg,
            ));
            id += 1;
        }
    }

    // Tier 3: 10 priced NSE stocks × 51 strikes × 2 = 1,020 legs full ask.
    for s in 0..10_u32 {
        let sym = format!("TIGHTSTK{s:02}");
        spots.insert(sym.clone(), 100_000);
        for k in 0..51_i64 {
            for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
                rows.push(master_option(
                    id,
                    CSV_EXCHANGE_NSE,
                    CSV_SEGMENT_DERIVATIVE,
                    InstrumentClass::StockOption,
                    &sym,
                    EXP_NEAR,
                    750 + k * 10,
                    leg,
                ));
                id += 1;
            }
        }
    }

    // Tight capacity = 8 (Tier 2a) + 102 (SENSEX reserve) + 220 (exact Tier-3 window 5: 10 × 11 × 2).
    // Without Defect #2 fix, Tier 3 would consume 322 slots (window 7 -> 300) and leave only 22 for SENSEX!
    let tight_cap = 8 + 102 + 220;
    let cold = select_contract_universe(&rows, &spots, TODAY, tight_cap);
    assert_eq!(cold.bse_index_underlyings_without_spot, 1);
    assert!(cold.missing_index_chains.is_empty());
    assert_eq!(cold.index_options, 8);
    assert_eq!(
        cold.atm_window_used, 5,
        "Tier 3 must shrink to leave 102 slots reserved for unpriced Tier-2b SENSEX"
    );
    assert_eq!(cold.stock_options, 220);
    assert_eq!(
        tight_cap - cold.instruments.len(),
        102,
        "all 102 SENSEX slots must remain unallocated by Tier 3 on a tight daytime dial"
    );

    // Warm boot when SENSEX spot prints: all 102 SENSEX legs land cleanly with ZERO Tier-3 shift!
    let mut warm_spots = spots.clone();
    warm_spots.insert("SENSEX".to_owned(), 8_000_000);
    let warm = select_contract_universe(&rows, &warm_spots, TODAY, tight_cap);
    assert_eq!(warm.bse_index_underlyings_without_spot, 0);
    assert_eq!(warm.index_options, 8 + 102);
    assert_eq!(warm.atm_window_used, 5);
    assert_eq!(warm.stock_options, 220);
    assert_eq!(warm.instruments.len(), tight_cap);

    // Post-close evening restart (`reserve_unpriced_nse = false`): releases the 102 reserve.
    let evening = select_contract_universe_with_nse_reserve(&rows, &spots, TODAY, tight_cap, false);
    assert_eq!(evening.bse_index_underlyings_without_spot, 1);
    assert_eq!(evening.atm_window_used, 7);
    assert_eq!(evening.stock_options, 300);

    // Defect #3 pin: padded exch_id (" BSE ", " NSE ") is strictly rejected.
    assert_eq!(
        authorized_equity_index_option_segment(InstrumentClass::IndexOption, " BSE ", "SENSEX"),
        None
    );
    assert_eq!(
        authorized_equity_index_option_segment(InstrumentClass::IndexOption, " NSE ", "NIFTY"),
        None
    );
    assert_eq!(
        authorized_equity_index_option_segment(InstrumentClass::StockOption, " NSE ", "RELIANCE"),
        None
    );
}
