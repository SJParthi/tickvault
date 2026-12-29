//! Wave 46 (`W46-6`) dedicated extreme-permutation integration test suite for
//! ALL NSE index/stock futures (Option 2 `expiry_ymd >= today_ymd`), BSE SENSEX
//! spot (`51`, `IDX_I`), and BSE SENSEX index futures (`BSE_FNO`, wire code `8`).
//!
//! Covers cross-lane invariants across `dhan_contract_universe`,
//! `contract_underlying_map`, `expiry_scope_check`, `contract_clock_book`,
//! `contract_clock_check`, `dhan_live_universe`, `dhan_feed_stack::cas`,
//! `option_chain::{layout, keeper}`, `contract_facts`, and
//! `tickvault_core::pipeline::tick_gap_detector`.

use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use figment::Figment;
use figment::providers::{Format, Toml};
use tickvault_app::contract_clock_book::{ClockUnknown, ContractClockBook, clock_of_row};
use tickvault_app::contract_clock_check::{
    ClockVerdict, LATE_TRADE_GRACE_SECS, LastTrade, judge_last_trades,
};
use tickvault_app::contract_facts::build_contract_facts;
use tickvault_app::contract_underlying_map::{
    MAX_CONTRACT_LABEL_BYTES, contract_label, future_label, row_contract_label,
};
use tickvault_app::dhan_contract_universe::{
    BSE_FUTURE_INDEX_UNDERLYINGS, ContractRow, MAX_EXPIRIES_PER_FUTURE_UNDERLYING,
    contract_rows_from_master, derivative_segment, future_segment, select_contract_universe,
};
use tickvault_app::dhan_feed_stack::cas::{
    BSE_ONLY_INDEX_IDS, CAS_RESERVED_SLOTS, build_cas_cohort, build_cas_cohort_prioritized,
};
use tickvault_app::dhan_live_universe::{
    BSE_INDEX_SEED_NAMES, MasterEntry, UniverseSource, parse_mapping_artifact, seed_names_for,
    select_live_universe,
};
use tickvault_app::expiry_scope_check::{
    CandleContractRow, ExpiryScopeInputs, ExpiryScopeVerdict, ParsedFutureLabel,
    build_expiry_index, check_selected_expiries, classify_candle_contracts, classify_expiry_scope,
    enforce_subscribe_expiry_scope, parse_contract_label, parse_future_label,
};
use tickvault_app::option_chain::keeper::ChainKeeper;
use tickvault_app::option_chain::layout::build_layout;
use tickvault_app::option_chain::tap::{ChainPacket, PacketKind};
use tickvault_common::config::ApplicationConfig;
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_IDX_I, EXCHANGE_SEGMENT_NSE_EQ,
    EXCHANGE_SEGMENT_NSE_FNO, SPOT_1M_REST_INDICES,
};
use tickvault_common::contract_clock::{
    CloseRefusal, DerivativeKind, SessionKind, ist_midnight_secs,
};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::{InstrumentClass, MasterRow, OptionLeg};
use tickvault_core::pipeline::tick_gap_detector::{
    DetectorConfig, LIVE_ATTACH_WARMUP_MILLIS, LIVE_FNO_CADENCE_FLOOR_MILLIS, SilenceReport,
    SilenceVerdict, TickGapDetector, TickObservation,
};
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;

const SECS_PER_DAY: i64 = 86_400;
const NANOS_PER_SEC: i64 = 1_000_000_000;
const H15_30: i64 = 15 * 3_600 + 30 * 60;
const H15_45: i64 = 15 * 3_600 + 45 * 60;

fn sub(security_id: u64, segment: ExchangeSegment) -> SubscribeInstrument {
    SubscribeInstrument {
        security_id,
        segment,
    }
}

fn master_future(
    security_id: u64,
    exch_id: &str,
    class: InstrumentClass,
    underlying: &str,
    expiry_ymd: u32,
) -> MasterRow {
    MasterRow {
        security_id,
        isin: String::new(),
        symbol_name: String::new(),
        exch_id: exch_id.to_owned(),
        segment: "D".to_owned(),
        series: String::new(),
        class,
        expiry_ymd,
        strike_paise: 0,
        option_leg: OptionLeg::None,
        underlying_symbol: underlying.to_owned(),
        lot_size: 25,
    }
}

fn master_option(
    security_id: u64,
    exch_id: &str,
    class: InstrumentClass,
    underlying: &str,
    expiry_ymd: u32,
    strike_rupees: i64,
    option_leg: OptionLeg,
) -> MasterRow {
    MasterRow {
        security_id,
        isin: String::new(),
        symbol_name: String::new(),
        exch_id: exch_id.to_owned(),
        segment: "D".to_owned(),
        series: String::new(),
        class,
        expiry_ymd,
        strike_paise: strike_rupees * 100,
        option_leg,
        underlying_symbol: underlying.to_owned(),
        lot_size: 75,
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

fn base_calendar() -> TradingCalendar {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
    let config: ApplicationConfig = Figment::new()
        .merge(Toml::file(path))
        .extract()
        .expect("config/base.toml must parse");
    TradingCalendar::from_config(&config.trading).expect("trading calendar builds")
}

fn full_chain_packet(
    security_id: u64,
    segment: u8,
    at_ist_secs: i64,
    last: f32,
    day_volume: u32,
) -> ChainPacket {
    ChainPacket {
        security_id,
        received_ist_ns: at_ist_secs * NANOS_PER_SEC,
        last,
        bid: last - 0.5,
        ask: last + 0.5,
        bid_qty: 100,
        ask_qty: 100,
        trade_ist_secs: u32::try_from(at_ist_secs).expect("IST epoch secs fit u32"),
        day_volume,
        open_interest: 1_000,
        loss_seq: 0,
        last_qty: 50,
        segment,
        kind: PacketKind::Full,
    }
}

// ---------------------------------------------------------------------------
// 1. Option 2 Expiry-Day Retention & T+1 Rollover
// ---------------------------------------------------------------------------

#[test]
fn test_wave46_option2_expiry_day_kept_and_next_morning_dropped() {
    const EXP_TODAY: u32 = 2026_1231;
    const EXP_NEXT: u32 = 2027_0128;
    const EXP_FAR: u32 = 2027_0225;
    const EXP_NEW_FAR: u32 = 2027_0325;
    const DAY_T: u32 = 2026_1231;
    const DAY_T1: u32 = 2027_0101;

    let nse_indices = ["NIFTY", "BANKNIFTY", "MIDCPNIFTY", "FINNIFTY"];
    let nse_stocks = ["RELIANCE", "HDFCBANK", "BAJAJ-AUTO"];

    let mut rows_day_t: Vec<MasterRow> = Vec::new();
    let mut expiring_today_keys: Vec<SubscribeInstrument> = Vec::new();
    let mut next_and_far_keys: Vec<SubscribeInstrument> = Vec::new();
    let mut next_id: u64 = 10_000;

    for underlying in nse_indices {
        for expiry in [EXP_TODAY, EXP_NEXT, EXP_FAR] {
            let id = next_id;
            next_id += 1;
            rows_day_t.push(master_future(
                id,
                "NSE",
                InstrumentClass::IndexFuture,
                underlying,
                expiry,
            ));
            let inst = sub(id, ExchangeSegment::NseFno);
            if expiry == EXP_TODAY {
                expiring_today_keys.push(inst);
            } else {
                next_and_far_keys.push(inst);
            }
        }
    }

    for underlying in nse_stocks {
        for expiry in [EXP_TODAY, EXP_NEXT, EXP_FAR] {
            let id = next_id;
            next_id += 1;
            rows_day_t.push(master_future(
                id,
                "NSE",
                InstrumentClass::StockFuture,
                underlying,
                expiry,
            ));
            let inst = sub(id, ExchangeSegment::NseFno);
            if expiry == EXP_TODAY {
                expiring_today_keys.push(inst);
            } else {
                next_and_far_keys.push(inst);
            }
        }
    }

    // BSE SENSEX index futures on BSE_FNO (wire byte 8): today, next, far.
    let mut sensex_today_id = 0_u64;
    for expiry in [EXP_TODAY, EXP_NEXT, EXP_FAR] {
        let id = next_id;
        next_id += 1;
        rows_day_t.push(master_future(
            id,
            "BSE",
            InstrumentClass::IndexFuture,
            "SENSEX",
            expiry,
        ));
        let inst = sub(id, ExchangeSegment::BseFno);
        if expiry == EXP_TODAY {
            sensex_today_id = id;
            expiring_today_keys.push(inst);
        } else {
            next_and_far_keys.push(inst);
        }
    }

    // Day T == EXP_TODAY: futures need zero spot prices; all 8 expiring-today
    // futures STAY SUBSCRIBED alongside next and far expiries.
    let empty_spots: HashMap<String, i64> = HashMap::new();
    let mut sel_t = select_contract_universe(&rows_day_t, &empty_spots, DAY_T, 25_000);
    assert_eq!(sel_t.index_futures, 15, "4 NSE idx * 3 + 1 SENSEX * 3 = 15");
    assert_eq!(sel_t.stock_futures, 9, "3 NSE stocks * 3 = 9");
    assert_eq!(sel_t.instruments.len(), 24);
    assert_eq!(sel_t.refused_expired, 0);
    assert_eq!(sel_t.dropped_for_capacity, 0);
    assert_eq!(expiring_today_keys.len(), 8);
    assert_eq!(next_and_far_keys.len(), 16);

    for inst in &expiring_today_keys {
        assert!(
            sel_t.instruments.contains(inst),
            "Option 2 must retain expiring-today future {inst:?} through 15:30 IST close"
        );
    }
    for inst in &next_and_far_keys {
        assert!(
            sel_t.instruments.contains(inst),
            "next/far future {inst:?} must stay subscribed alongside expiring-today contract"
        );
    }
    assert!(
        sel_t
            .instruments
            .contains(&sub(sensex_today_id, ExchangeSegment::BseFno))
    );

    // ContractRow artifact round-trip produces byte-identical selection and
    // passes Layer-1 subscribe expiry-scope enforcement cleanly.
    let artifact_t = contract_rows_from_master(&rows_day_t);
    let roundtrip_rows: Vec<MasterRow> =
        artifact_t.iter().map(ContractRow::to_master_row).collect();
    let sel_t_roundtrip = select_contract_universe(&roundtrip_rows, &empty_spots, DAY_T, 25_000);
    assert_eq!(sel_t_roundtrip, sel_t);
    let scope_t = enforce_subscribe_expiry_scope(&mut sel_t, &artifact_t, DAY_T);
    assert!(
        scope_t.refused.is_empty(),
        "Day T Option 2 selection must pass Layer-1 scope check: {scope_t:?}"
    );
    assert_eq!(sel_t.instruments.len(), 24);

    // Contrast with 2026-12-24 stock-option rule: on EXP_TODAY, RELIANCE FUTSTK
    // keeps EXP_TODAY + EXP_NEXT + EXP_FAR while RELIANCE OPTSTK rolls to EXP_NEXT.
    let mut rows_with_opt = rows_day_t.clone();
    let opt_today_ids = [80_001_u64, 80_002, 80_003, 80_004];
    let opt_next_ids = [80_101_u64, 80_102, 80_103, 80_104];
    for (idx, strike) in [1_300_i64, 1_320].into_iter().enumerate() {
        rows_with_opt.push(master_option(
            opt_today_ids[idx * 2],
            "NSE",
            InstrumentClass::StockOption,
            "RELIANCE",
            EXP_TODAY,
            strike,
            OptionLeg::Call,
        ));
        rows_with_opt.push(master_option(
            opt_today_ids[idx * 2 + 1],
            "NSE",
            InstrumentClass::StockOption,
            "RELIANCE",
            EXP_TODAY,
            strike,
            OptionLeg::Put,
        ));
        rows_with_opt.push(master_option(
            opt_next_ids[idx * 2],
            "NSE",
            InstrumentClass::StockOption,
            "RELIANCE",
            EXP_NEXT,
            strike,
            OptionLeg::Call,
        ));
        rows_with_opt.push(master_option(
            opt_next_ids[idx * 2 + 1],
            "NSE",
            InstrumentClass::StockOption,
            "RELIANCE",
            EXP_NEXT,
            strike,
            OptionLeg::Put,
        ));
    }
    let spots = HashMap::from([("RELIANCE".to_owned(), 130_000_i64)]);
    let sel_mixed = select_contract_universe(&rows_with_opt, &spots, DAY_T, 25_000);
    assert_eq!(sel_mixed.index_futures, 15);
    assert_eq!(sel_mixed.stock_futures, 9);
    assert_eq!(sel_mixed.stock_options, 4);
    for id in opt_today_ids {
        assert!(
            !sel_mixed
                .instruments
                .contains(&sub(id, ExchangeSegment::NseFno)),
            "stock options still roll off expiry day per 2026-12-24 lock"
        );
    }
    for id in opt_next_ids {
        assert!(
            sel_mixed
                .instruments
                .contains(&sub(id, ExchangeSegment::NseFno)),
            "stock options select next expiry on expiry day"
        );
    }

    // Day T + 1 (20270101): EXP_TODAY (20261231) is REFUSED as expired, while
    // EXP_NEXT, EXP_FAR, and newly listed EXP_NEW_FAR (20270325) are subscribed.
    let mut rows_day_t1 = rows_day_t;
    let mut new_far_keys: Vec<SubscribeInstrument> = Vec::new();
    for underlying in nse_indices {
        let id = next_id;
        next_id += 1;
        rows_day_t1.push(master_future(
            id,
            "NSE",
            InstrumentClass::IndexFuture,
            underlying,
            EXP_NEW_FAR,
        ));
        new_far_keys.push(sub(id, ExchangeSegment::NseFno));
    }
    for underlying in nse_stocks {
        let id = next_id;
        next_id += 1;
        rows_day_t1.push(master_future(
            id,
            "NSE",
            InstrumentClass::StockFuture,
            underlying,
            EXP_NEW_FAR,
        ));
        new_far_keys.push(sub(id, ExchangeSegment::NseFno));
    }
    let sensex_new_far_id = next_id;
    rows_day_t1.push(master_future(
        sensex_new_far_id,
        "BSE",
        InstrumentClass::IndexFuture,
        "SENSEX",
        EXP_NEW_FAR,
    ));
    new_far_keys.push(sub(sensex_new_far_id, ExchangeSegment::BseFno));

    let mut sel_t1 = select_contract_universe(&rows_day_t1, &empty_spots, DAY_T1, 25_000);
    assert_eq!(
        sel_t1.refused_expired, 8,
        "all 8 contracts expiring 20261231 must be refused on 20270101"
    );
    assert_eq!(sel_t1.index_futures, 15);
    assert_eq!(sel_t1.stock_futures, 9);
    assert_eq!(sel_t1.instruments.len(), 24);

    for expired in &expiring_today_keys {
        assert!(
            !sel_t1.instruments.contains(expired),
            "expired future {expired:?} must be dropped on T+1 morning"
        );
    }
    for live in next_and_far_keys.iter().chain(&new_far_keys) {
        assert!(
            sel_t1.instruments.contains(live),
            "live/newly-listed future {live:?} must be subscribed on T+1 morning"
        );
    }
    let artifact_t1 = contract_rows_from_master(&rows_day_t1);
    let scope_t1 = enforce_subscribe_expiry_scope(&mut sel_t1, &artifact_t1, DAY_T1);
    assert!(
        scope_t1.refused.is_empty(),
        "Day T+1 selection must pass Layer-1 scope check cleanly: {scope_t1:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. Strict BSE Scope Isolation, Dummy/Corrupt Refusal & Composite Key (51)
// ---------------------------------------------------------------------------

#[test]
fn test_wave46_strict_bse_and_dummy_refusal_and_composite_key_isolation() {
    const TODAY: u32 = 2026_1227;
    const EXPIRY: u32 = 2027_0128;

    // Static segment and whitelist invariants.
    assert_eq!(BSE_FUTURE_INDEX_UNDERLYINGS, ["SENSEX"]);
    assert_eq!(ExchangeSegment::IdxI.binary_code(), EXCHANGE_SEGMENT_IDX_I);
    assert_eq!(
        ExchangeSegment::NseFno.binary_code(),
        EXCHANGE_SEGMENT_NSE_FNO
    );
    assert_eq!(
        ExchangeSegment::BseFno.binary_code(),
        EXCHANGE_SEGMENT_BSE_FNO
    );
    assert_eq!(ExchangeSegment::BseFno.binary_code(), 8);

    // `derivative_segment` stays strictly NSE-only for options.
    assert_eq!(derivative_segment("NSE"), Some(ExchangeSegment::NseFno));
    assert_eq!(derivative_segment("BSE"), None);
    assert_eq!(derivative_segment("MCX"), None);
    assert_eq!(derivative_segment(""), None);

    // `future_segment` direct truth table.
    assert_eq!(
        future_segment(InstrumentClass::IndexFuture, "BSE", "SENSEX"),
        Some(ExchangeSegment::BseFno)
    );
    assert_eq!(
        future_segment(InstrumentClass::IndexFuture, "BSE", "  SENSEX  "),
        Some(ExchangeSegment::BseFno)
    );
    assert_eq!(
        future_segment(InstrumentClass::IndexFuture, "NSE", "NIFTY"),
        Some(ExchangeSegment::NseFno)
    );
    assert_eq!(
        future_segment(InstrumentClass::StockFuture, "NSE", "RELIANCE"),
        Some(ExchangeSegment::NseFno)
    );
    for (class, exch, underlying) in [
        (InstrumentClass::IndexFuture, "BSE", "BANKEX"),
        (InstrumentClass::IndexFuture, "BSE", "SENSEX50"),
        (InstrumentClass::IndexFuture, "BSE", "SNSX50"),
        (InstrumentClass::IndexFuture, "BSE", "sensex"),
        (InstrumentClass::IndexFuture, "BSE", "SENSEX NEXT 50"),
        (InstrumentClass::StockFuture, "BSE", "RELIANCE"),
        (InstrumentClass::StockFuture, "BSE", "SENSEX"),
        (InstrumentClass::IndexOption, "BSE", "SENSEX"),
        (InstrumentClass::StockOption, "BSE", "RELIANCE"),
        (InstrumentClass::IndexOption, "NSE", "NIFTY"),
        (InstrumentClass::StockOption, "NSE", "RELIANCE"),
        (InstrumentClass::IndexFuture, "MCX", "MCXBULLDEX"),
        (InstrumentClass::StockFuture, "MCX", "CRUDEOIL"),
        (InstrumentClass::StockFuture, "NSE", "011NSETEST"),
        (InstrumentClass::IndexFuture, "NSE", "011NSETEST"),
        (InstrumentClass::StockFuture, "NSE", ""),
        (InstrumentClass::StockFuture, "NSE", "   "),
        (InstrumentClass::Equity, "NSE", "RELIANCE"),
        (InstrumentClass::Other, "NSE", "USDINR"),
    ] {
        assert_eq!(
            future_segment(class, exch, underlying),
            None,
            "future_segment must strictly refuse ({class:?}, {exch:?}, {underlying:?})"
        );
    }

    // Full hostile master matrix alongside two colliding `security_id = 51`
    // futures (one NSE_FNO, one BSE_FNO SENSEX).
    let rows = vec![
        // Authorized pair sharing security_id = 51 across NSE_FNO and BSE_FNO.
        master_future(51, "NSE", InstrumentClass::IndexFuture, "NIFTY", EXPIRY),
        master_future(51, "BSE", InstrumentClass::IndexFuture, "SENSEX", EXPIRY),
        // Exact duplicate of BSE SENSEX (51, BseFno) -> deduped, must not touch NSE (51, NseFno).
        master_future(51, "BSE", InstrumentClass::IndexFuture, "SENSEX", EXPIRY),
        // Strictly refused BSE & MCX contracts (10 rows -> refused_unknown_segment).
        master_future(101, "BSE", InstrumentClass::IndexFuture, "BANKEX", EXPIRY),
        master_future(102, "BSE", InstrumentClass::IndexFuture, "SENSEX50", EXPIRY),
        master_future(103, "BSE", InstrumentClass::IndexFuture, "SNSX50", EXPIRY),
        master_future(104, "BSE", InstrumentClass::StockFuture, "RELIANCE", EXPIRY),
        master_future(105, "BSE", InstrumentClass::StockFuture, "SENSEX", EXPIRY),
        master_option(
            106,
            "BSE",
            InstrumentClass::IndexOption,
            "BANKEX",
            EXPIRY,
            55_000,
            OptionLeg::Call,
        ),
        master_option(
            115,
            "BSE",
            InstrumentClass::IndexOption,
            "SENSEX50",
            EXPIRY,
            25_000,
            OptionLeg::Put,
        ),
        master_option(
            107,
            "BSE",
            InstrumentClass::StockOption,
            "RELIANCE",
            EXPIRY,
            1_300,
            OptionLeg::Put,
        ),
        master_future(
            108,
            "MCX",
            InstrumentClass::IndexFuture,
            "MCXBULLDEX",
            EXPIRY,
        ),
        master_future(109, "MCX", InstrumentClass::StockFuture, "CRUDEOIL", EXPIRY),
        // Vendor dummy symbol (skipped cleanly, never admitted).
        master_future(
            110,
            "NSE",
            InstrumentClass::StockFuture,
            "011NSETEST",
            EXPIRY,
        ),
        master_future(
            111,
            "NSE",
            InstrumentClass::IndexFuture,
            "011NSETEST",
            EXPIRY,
        ),
        // Zero security_id sentinel (2 rows -> refused_zero_id).
        master_future(0, "NSE", InstrumentClass::IndexFuture, "NIFTY", EXPIRY),
        master_future(0, "BSE", InstrumentClass::IndexFuture, "SENSEX", EXPIRY),
        // Zero expiry_ymd (1 row -> refused_no_expiry).
        master_future(112, "NSE", InstrumentClass::StockFuture, "RELIANCE", 0),
        // Empty & whitespace underlyings (2 rows -> refused_no_underlying).
        master_future(113, "NSE", InstrumentClass::StockFuture, "", EXPIRY),
        master_future(114, "BSE", InstrumentClass::IndexFuture, "   \t ", EXPIRY),
    ];

    let spots = HashMap::from([("RELIANCE".to_owned(), 130_000_i64)]);
    let sel = select_contract_universe(&rows, &spots, TODAY, 25_000);
    assert_eq!(sel.index_futures, 2);
    assert_eq!(sel.stock_futures, 0);
    assert_eq!(sel.index_options, 0);
    assert_eq!(sel.stock_options, 0);
    assert_eq!(sel.refused_unknown_segment, 10);
    assert_eq!(sel.refused_zero_id, 2);
    assert_eq!(sel.refused_no_expiry, 1);
    assert_eq!(sel.refused_no_underlying, 2);
    assert_eq!(sel.deduped, 1);
    assert_eq!(
        sel.instruments,
        vec![
            sub(51, ExchangeSegment::NseFno),
            sub(51, ExchangeSegment::BseFno),
        ],
        "only authorized (51, NseFno) and (51, BseFno) survive"
    );

    // Composite-key 3-way isolation: security_id == 51 simultaneously on IdxI
    // (SENSEX spot), NseFno (NSE NIFTY future), and BseFno (BSE SENSEX future).
    let seeds: Vec<SubscribeInstrument> = SPOT_1M_REST_INDICES
        .iter()
        .map(|&(id, _)| sub(id, ExchangeSegment::IdxI))
        .collect();
    let spot_master = [
        MasterEntry {
            security_id: 13,
            exchange_segment_code: EXCHANGE_SEGMENT_IDX_I,
            symbol: "NIFTY".to_owned(),
        },
        MasterEntry {
            security_id: 25,
            exchange_segment_code: EXCHANGE_SEGMENT_IDX_I,
            symbol: "BANKNIFTY".to_owned(),
        },
        MasterEntry {
            security_id: 21,
            exchange_segment_code: EXCHANGE_SEGMENT_IDX_I,
            symbol: "INDIA VIX".to_owned(),
        },
        MasterEntry {
            security_id: 51,
            exchange_segment_code: EXCHANGE_SEGMENT_IDX_I,
            symbol: "SENSEX".to_owned(),
        },
    ];
    let live_spots = select_live_universe(&seeds, Some(&spot_master), 25_000);
    assert!(
        live_spots
            .instruments
            .contains(&sub(51, ExchangeSegment::IdxI))
    );

    let mut combined: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    for inst in live_spots
        .instruments
        .iter()
        .chain(sel.instruments.iter())
        .filter(|i| i.security_id == 51)
    {
        assert!(
            combined.insert((inst.security_id, inst.segment)),
            "duplicate composite key {inst:?}"
        );
    }
    assert_eq!(
        combined.len(),
        3,
        "security_id 51 distinct across 3 segments"
    );
    assert!(combined.contains(&(51, ExchangeSegment::IdxI)));
    assert!(combined.contains(&(51, ExchangeSegment::NseFno)));
    assert!(combined.contains(&(51, ExchangeSegment::BseFno)));
}

// ---------------------------------------------------------------------------
// 3. Priority-Tiered split_at(20_000) Ordering & Determinism
// ---------------------------------------------------------------------------

#[test]
fn test_wave46_tiered_sort_places_bse_sensex_futures_ahead_of_options_and_overflow() {
    const TODAY: u32 = 2026_1227;
    const EXPIRIES: [u32; 3] = [2026_1231, 2027_0128, 2027_0225];
    const SPLIT_AT_POOL_ROOM: usize = 20_000;

    let mut rows: Vec<MasterRow> = Vec::with_capacity(22_000);
    let mut spots: HashMap<String, i64> = HashMap::with_capacity(200);
    let mut expected_idx_fut: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    let mut expected_stk_fut: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    let mut expected_idx_opt: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    let mut expected_stk_opt: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    let mut next_id: u64 = 1;

    // Feed rows in WORST-CASE reverse-priority order:
    // Tier 3 stock options first -> Tier 2 index options -> Tier 1 stock futures
    // -> Tier 0 NSE index futures -> Tier 0 BSE SENSEX futures LAST with huge IDs.
    for stock_idx in 0..200_u32 {
        let sym = format!("STK{stock_idx:03}");
        spots.insert(sym.clone(), 100_000_i64);
        for k in 0..51_i64 {
            let strike = 750 + k * 10;
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                let id = next_id;
                next_id += 1;
                rows.push(master_option(
                    id,
                    "NSE",
                    InstrumentClass::StockOption,
                    &sym,
                    EXPIRIES[0],
                    strike,
                    leg,
                ));
                expected_stk_opt.insert((id, ExchangeSegment::NseFno));
            }
        }
    }

    for idx_name in ["NIFTY", "BANKNIFTY"] {
        for k in 0..50_i64 {
            let strike = 24_000 + k * 50;
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                let id = next_id;
                next_id += 1;
                rows.push(master_option(
                    id,
                    "NSE",
                    InstrumentClass::IndexOption,
                    idx_name,
                    EXPIRIES[0],
                    strike,
                    leg,
                ));
                expected_idx_opt.insert((id, ExchangeSegment::NseFno));
            }
        }
    }

    for stock_idx in 0..200_u32 {
        let sym = format!("STK{stock_idx:03}");
        for expiry in EXPIRIES {
            let id = next_id;
            next_id += 1;
            rows.push(master_future(
                id,
                "NSE",
                InstrumentClass::StockFuture,
                &sym,
                expiry,
            ));
            expected_stk_fut.insert((id, ExchangeSegment::NseFno));
        }
    }

    for idx_name in ["NIFTY", "BANKNIFTY", "FINNIFTY", "MIDCPNIFTY"] {
        for expiry in EXPIRIES {
            let id = next_id;
            next_id += 1;
            rows.push(master_future(
                id,
                "NSE",
                InstrumentClass::IndexFuture,
                idx_name,
                expiry,
            ));
            expected_idx_fut.insert((id, ExchangeSegment::NseFno));
        }
    }

    // BSE SENSEX futures carry both larger wire byte (8 > 2) AND large IDs.
    let mut bse_sensex_futs: Vec<SubscribeInstrument> = Vec::new();
    for (offset, expiry) in EXPIRIES.into_iter().enumerate() {
        let id = 999_001 + offset as u64;
        rows.push(master_future(
            id,
            "BSE",
            InstrumentClass::IndexFuture,
            "SENSEX",
            expiry,
        ));
        let inst = sub(id, ExchangeSegment::BseFno);
        expected_idx_fut.insert((id, ExchangeSegment::BseFno));
        bse_sensex_futs.push(inst);
    }

    let sel = select_contract_universe(&rows, &spots, TODAY, 24_000);
    assert_eq!(sel.index_futures, 15);
    assert_eq!(sel.stock_futures, 600);
    assert_eq!(sel.index_options, 200);
    assert_eq!(sel.stock_options, 20_400);
    assert_eq!(sel.instruments.len(), 21_215);
    assert!(sel.instruments.len() > SPLIT_AT_POOL_ROOM);
    assert_eq!(sel.dropped_for_capacity, 0);

    // Exact tier partition at the head of `selection.instruments`:
    // [0..15] Tier 0 index futures (12 NSE + 3 BSE SENSEX),
    // [15..615] Tier 1 stock futures,
    // [615..815] Tier 2 index options,
    // [815..21_215] Tier 3 stock options.
    let tier0 = &sel.instruments[0..15];
    let tier1 = &sel.instruments[15..615];
    let tier2 = &sel.instruments[615..815];
    let tier3 = &sel.instruments[815..];

    assert!(
        tier0
            .iter()
            .all(|i| expected_idx_fut.contains(&(i.security_id, i.segment))),
        "Tier 0 slice must contain ONLY index futures (NSE + BSE SENSEX)"
    );
    for sensex in &bse_sensex_futs {
        assert!(
            tier0.contains(sensex),
            "BSE SENSEX future {sensex:?} must sit inside Tier 0 head slice [0..15]"
        );
    }
    assert!(
        tier1
            .iter()
            .all(|i| expected_stk_fut.contains(&(i.security_id, i.segment))),
        "Tier 1 slice [15..615] must contain ONLY stock futures"
    );
    assert!(
        tier2
            .iter()
            .all(|i| expected_idx_opt.contains(&(i.security_id, i.segment))),
        "Tier 2 slice [615..815] must contain ONLY index options"
    );
    assert!(
        tier3
            .iter()
            .all(|i| expected_stk_opt.contains(&(i.security_id, i.segment))),
        "Tier 3 slice [815..] must contain ONLY stock options"
    );

    // Simulate MainFeed `split_at(20_000)`: ALL futures (including BSE SENSEX)
    // and ALL index options stay in pool_contracts; Socket 0 overflow holds
    // ONLY Tier 3 stock options.
    let (pool_contracts, overflow) = sel.instruments.split_at(SPLIT_AT_POOL_ROOM);
    assert_eq!(pool_contracts.len(), SPLIT_AT_POOL_ROOM);
    assert_eq!(overflow.len(), 1_215);
    let pool_keys: HashSet<(u64, ExchangeSegment)> = pool_contracts
        .iter()
        .map(|i| (i.security_id, i.segment))
        .collect();
    for fut in expected_idx_fut.iter().chain(&expected_stk_fut) {
        assert!(
            pool_keys.contains(fut),
            "future {fut:?} must NEVER spill into Socket 0 overflow past split_at(20_000)"
        );
    }
    assert!(
        overflow.iter().all(|i| {
            i.segment != ExchangeSegment::BseFno
                && expected_stk_opt.contains(&(i.security_id, i.segment))
        }),
        "overflow past split_at(20_000) must contain zero BSE_FNO and zero futures"
    );

    // Master row-order invariance: reversing all 21,215 rows produces byte-identical output.
    let mut reversed = rows.clone();
    reversed.reverse();
    let sel_rev = select_contract_universe(&reversed, &spots, TODAY, 24_000);
    assert_eq!(
        sel_rev.instruments, sel.instruments,
        "reversing master rows must produce byte-identical instruments ordering"
    );
    assert_eq!(sel_rev, sel);

    // Capacity pressure: at capacity = 1_000, ALL 615 futures (including BSE
    // SENSEX) and ALL 200 index options stay intact while ONLY Tier 3 shrinks.
    let tight = select_contract_universe(&rows, &spots, TODAY, 1_000);
    assert_eq!(tight.index_futures, 15);
    assert_eq!(tight.stock_futures, 600);
    assert_eq!(tight.index_options, 200);
    assert!(tight.instruments.len() <= 1_000);
    for sensex in &bse_sensex_futs {
        assert!(
            tight.instruments.contains(sensex),
            "BSE SENSEX future {sensex:?} must survive tight capacity ahead of stock options"
        );
    }
    assert_eq!(tight.atm_window_used, 0);
    assert_eq!(tight.atm_window_reason, "no_room");
}

// ---------------------------------------------------------------------------
// 4. Corrupt-Master Future Expiry Flood Cap
// ---------------------------------------------------------------------------

#[test]
fn test_wave46_corrupt_master_future_expiry_flood_capped_at_max() {
    const TODAY: u32 = 2026_1227;
    assert_eq!(MAX_EXPIRIES_PER_FUTURE_UNDERLYING, 6);

    // 20 synthetic future expiries spanning 20 months, fed in scrambled/descending
    // order to verify the selector keeps the 6 NEAREST expiries, not file-first.
    let expiries_asc: Vec<u32> = (0..20_u32)
        .map(|offset| {
            let total_months = 2026 * 12 + 11 + offset; // starts 2026-12-28 (> TODAY)
            let year = total_months / 12;
            let month = (total_months % 12) + 1;
            year * 10_000 + month * 100 + 28
        })
        .collect();
    let mut expiries_scrambled = expiries_asc.clone();
    expiries_scrambled.reverse();

    // Single-underlying flood (NIFTY FUTIDX) beside NIFTY OPTIDX + RELIANCE OPTSTK.
    let mut single_rows: Vec<MasterRow> = Vec::new();
    for (idx, &exp) in expiries_scrambled.iter().enumerate() {
        // Assign deterministic IDs tied to ascending expiry rank so we can prove
        // which exact 6 expiries survived.
        let asc_rank = 19 - idx;
        single_rows.push(master_future(
            1_000 + asc_rank as u64,
            "NSE",
            InstrumentClass::IndexFuture,
            "NIFTY",
            exp,
        ));
    }
    // Duplicate of nearest expiry inside the first 6 -> counts as deduped, not excess expiry.
    single_rows.push(master_future(
        1_000,
        "NSE",
        InstrumentClass::IndexFuture,
        "NIFTY",
        expiries_asc[0],
    ));
    // Real option chains that MUST NOT be starved by the corrupt future flood.
    for (k, strike) in [24_000_i64, 24_050].into_iter().enumerate() {
        single_rows.push(master_option(
            50_000 + k as u64 * 2,
            "NSE",
            InstrumentClass::IndexOption,
            "NIFTY",
            expiries_asc[0],
            strike,
            OptionLeg::Call,
        ));
        single_rows.push(master_option(
            50_001 + k as u64 * 2,
            "NSE",
            InstrumentClass::IndexOption,
            "NIFTY",
            expiries_asc[0],
            strike,
            OptionLeg::Put,
        ));
    }
    for (k, strike) in [1_300_i64, 1_320].into_iter().enumerate() {
        single_rows.push(master_option(
            60_000 + k as u64 * 2,
            "NSE",
            InstrumentClass::StockOption,
            "RELIANCE",
            expiries_asc[1],
            strike,
            OptionLeg::Call,
        ));
        single_rows.push(master_option(
            60_001 + k as u64 * 2,
            "NSE",
            InstrumentClass::StockOption,
            "RELIANCE",
            expiries_asc[1],
            strike,
            OptionLeg::Put,
        ));
    }

    let spots = HashMap::from([("RELIANCE".to_owned(), 130_000_i64)]);
    let sel_single = select_contract_universe(&single_rows, &spots, TODAY, 25_000);
    assert_eq!(sel_single.index_futures, MAX_EXPIRIES_PER_FUTURE_UNDERLYING);
    assert_eq!(
        sel_single.dropped_for_capacity, 14,
        "remaining 14 far synthetic expiries must be counted in dropped_for_capacity"
    );
    assert_eq!(sel_single.deduped, 1);
    assert_eq!(sel_single.index_options, 4, "index option chain unstarved");
    assert_eq!(sel_single.stock_options, 4, "stock option chain unstarved");
    for rank in 0..6_u64 {
        assert!(
            sel_single
                .instruments
                .contains(&sub(1_000 + rank, ExchangeSegment::NseFno)),
            "nearest expiry rank {rank} must be kept"
        );
    }
    for rank in 6..20_u64 {
        assert!(
            !sel_single
                .instruments
                .contains(&sub(1_000 + rank, ExchangeSegment::NseFno)),
            "far flood expiry rank {rank} must be capped out"
        );
    }

    // Independent per-(segment, underlying) cap across NSE FUTIDX, BSE SENSEX
    // FUTIDX, and NSE RELIANCE FUTSTK simultaneously (3 * 20 = 60 rows -> 18 kept, 42 dropped).
    let mut multi_rows: Vec<MasterRow> = Vec::new();
    for (idx, &exp) in expiries_scrambled.iter().enumerate() {
        let rank = (19 - idx) as u64;
        multi_rows.push(master_future(
            2_000 + rank,
            "NSE",
            InstrumentClass::IndexFuture,
            "NIFTY",
            exp,
        ));
        multi_rows.push(master_future(
            3_000 + rank,
            "BSE",
            InstrumentClass::IndexFuture,
            "SENSEX",
            exp,
        ));
        multi_rows.push(master_future(
            4_000 + rank,
            "NSE",
            InstrumentClass::StockFuture,
            "RELIANCE",
            exp,
        ));
    }
    let sel_multi = select_contract_universe(&multi_rows, &HashMap::new(), TODAY, 25_000);
    assert_eq!(
        sel_multi.index_futures,
        MAX_EXPIRIES_PER_FUTURE_UNDERLYING * 2
    );
    assert_eq!(sel_multi.stock_futures, MAX_EXPIRIES_PER_FUTURE_UNDERLYING);
    assert_eq!(sel_multi.dropped_for_capacity, 14 * 3);
    for rank in 0..6_u64 {
        assert!(
            sel_multi
                .instruments
                .contains(&sub(3_000 + rank, ExchangeSegment::BseFno))
        );
    }
    assert!(
        !sel_multi
            .instruments
            .contains(&sub(3_006, ExchangeSegment::BseFno))
    );
}

// ---------------------------------------------------------------------------
// 5. Future Label Round-Trip, UTF-8 Truncation & Option-Parser Isolation
// ---------------------------------------------------------------------------

#[test]
fn test_wave46_future_label_roundtrip_and_option_parser_isolation() {
    assert_eq!(future_label("SENSEX", 2026_1231), "SENSEX-31Dec2026-FUT");
    assert_eq!(
        future_label("BAJAJ-AUTO", 2027_0128),
        "BAJAJ-AUTO-28Jan2027-FUT"
    );
    assert_eq!(future_label("  NIFTY  ", 2027_0205), "NIFTY-05Feb2027-FUT");
    assert_eq!(
        future_label("M&M-FIN-X", 2028_0229),
        "M&M-FIN-X-29Feb2028-FUT"
    );
    assert_eq!(future_label("NIFTY", 0), "NIFTY-0-FUT");
    assert_eq!(future_label("NIFTY", 2026_1345), "NIFTY-20261345-FUT");

    // `row_contract_label` dispatches futures to `future_label` and options to `contract_label`.
    let sensex_row = contract_future(51, "BSE", "FUTIDX", "SENSEX", 2026_1231, 20);
    let bajaj_row = contract_future(52, "NSE", "FUTSTK", "BAJAJ-AUTO", 2027_0128, 125);
    let nifty_opt = contract_option(53, "NSE", "OPTIDX", "NIFTY", 2026_1231, 2_450_000, "CE", 75);
    let idea_opt = contract_option(54, "NSE", "OPTSTK", "IDEA", 2027_0128, 1_250, "PE", 10_000);
    assert_eq!(row_contract_label(&sensex_row), "SENSEX-31Dec2026-FUT");
    assert_eq!(row_contract_label(&bajaj_row), "BAJAJ-AUTO-28Jan2027-FUT");
    assert_eq!(row_contract_label(&nifty_opt), "NIFTY-31Dec2026-24500-CE");
    assert_eq!(row_contract_label(&idea_opt), "IDEA-28Jan2027-12.50-PE");
    assert_eq!(
        row_contract_label(&nifty_opt),
        contract_label("NIFTY", 2026_1231, 2_450_000, "CE")
    );

    // Parse round-trip across all 12 calendar months, hyphenated names, and leap day.
    for month in 1_u32..=12 {
        let ymd = 2027 * 10_000 + month * 100 + 15;
        for underlying in ["SENSEX", "NIFTY", "BAJAJ-AUTO", "M&M-FIN-X"] {
            let rendered = future_label(underlying, ymd);
            assert_eq!(
                parse_future_label(&rendered),
                Some(ParsedFutureLabel {
                    underlying,
                    expiry_ymd: ymd,
                }),
                "parse_future_label must round-trip {rendered}"
            );
            // Critical `order_charges.rs::names_an_option` invariant:
            // `parse_contract_label` MUST return `None` for every future label!
            assert_eq!(
                parse_contract_label(&rendered),
                None,
                "option parser must NEVER accept future label {rendered}"
            );
        }
    }
    assert_eq!(
        parse_future_label("SENSEX-31Dec2026-FUT"),
        Some(ParsedFutureLabel {
            underlying: "SENSEX",
            expiry_ymd: 2026_1231,
        })
    );
    assert_eq!(
        parse_future_label("M&M-FIN-X-29Feb2028-FUT"),
        Some(ParsedFutureLabel {
            underlying: "M&M-FIN-X",
            expiry_ymd: 2028_0229,
        })
    );
    assert_eq!(parse_contract_label("SENSEX-31Dec2026-FUT"), None);
    assert_eq!(parse_contract_label("BAJAJ-AUTO-28Jan2027-FUT"), None);

    // Symmetric isolation: option labels parse with `parse_contract_label` and
    // are strictly rejected by `parse_future_label`.
    for opt_lbl in [
        "NIFTY-31Dec2026-24500-CE",
        "BAJAJ-AUTO-28Jan2027-9000-PE",
        "IDEA-28Jan2027-12.50-PE",
    ] {
        assert!(parse_contract_label(opt_lbl).is_some(), "{opt_lbl}");
        assert_eq!(parse_future_label(opt_lbl), None, "{opt_lbl}");
    }

    // Malformed future strings are rejected cleanly.
    for bad in [
        "",
        "SENSEX",
        "SENSEX-31Dec2026",
        "-31Dec2026-FUT",
        " -31Dec2026-FUT",
        "SENSEX-31Dec2026-fut",
        "SENSEX-31Dec2026-CE",
        "SENSEX-31Nov2026-FUT",
        "SENSEX-29Feb2027-FUT",
        "SENSEX-0-FUT",
        "SENSEX-3Dec2026-FUT",
    ] {
        assert_eq!(parse_future_label(bad), None, "must reject {bad:?}");
    }

    // Over-long >64B ASCII and multi-byte UTF-8 underlyings truncate safely at
    // char boundaries with visible `~cut` marker and are rejected by both parsers.
    let long_ascii = "A".repeat(120);
    let cut_ascii = future_label(&long_ascii, 2026_1231);
    assert!(cut_ascii.len() <= MAX_CONTRACT_LABEL_BYTES);
    assert!(cut_ascii.ends_with("~cut"));
    assert_eq!(cut_ascii, future_label(&long_ascii, 2026_1231));
    assert_eq!(parse_future_label(&cut_ascii), None);
    assert_eq!(parse_contract_label(&cut_ascii), None);

    for pad in 0..6_usize {
        for unit in ["\u{20b9}", "\u{1f600}"] {
            let underlying = format!("{}{}", "X".repeat(pad), unit.repeat(40));
            let rendered = future_label(&underlying, 2026_1231);
            assert!(
                rendered.len() <= MAX_CONTRACT_LABEL_BYTES,
                "pad={pad}: {} B > {MAX_CONTRACT_LABEL_BYTES}",
                rendered.len()
            );
            assert!(rendered.ends_with("~cut"), "pad={pad}: {rendered}");
            let kept = &rendered[..rendered.len() - "~cut".len()];
            let uncapped = format!("{underlying}-31Dec2026-FUT");
            assert!(uncapped.starts_with(kept), "pad={pad} prefix mismatch");
            assert!(
                uncapped.is_char_boundary(kept.len()),
                "pad={pad} split UTF-8 codepoint"
            );
            assert_eq!(parse_future_label(&rendered), None);
            assert_eq!(parse_contract_label(&rendered), None);
        }
    }
}

// ---------------------------------------------------------------------------
// 6. Expiry Scope (Layer 1 & Layer 2) + Contract Clock BSE SENSEX vs BANKEX
// ---------------------------------------------------------------------------

#[test]
fn test_wave46_expiry_scope_and_contract_clock_accept_sensex_and_reject_bankex() {
    const TODAY: u32 = 2026_1231;
    const EXPIRED: u32 = 2026_1224;
    const NEXT: u32 = 2027_0128;
    const FAR: u32 = 2027_0225;

    let nifty_fut_today = contract_future(20_001, "NSE", "FUTIDX", "NIFTY", TODAY, 75);
    let nifty_fut_next = contract_future(20_002, "NSE", "FUTIDX", "NIFTY", NEXT, 75);
    let rel_fut_today = contract_future(20_003, "NSE", "FUTSTK", "RELIANCE", TODAY, 500);
    let rel_fut_far = contract_future(20_004, "NSE", "FUTSTK", "RELIANCE", FAR, 500);
    let sensex_fut_today = contract_future(30_001, "BSE", "FUTIDX", "SENSEX", TODAY, 20);
    let sensex_fut_next = contract_future(30_002, "BSE", "FUTIDX", "SENSEX", NEXT, 20);
    let sensex_fut_far = contract_future(30_003, "BSE", "FUTIDX", "SENSEX", FAR, 20);
    let expired_nse_fut = contract_future(20_099, "NSE", "FUTIDX", "NIFTY", EXPIRED, 75);
    let expired_sensex_fut = contract_future(30_099, "BSE", "FUTIDX", "SENSEX", EXPIRED, 20);
    let bankex_fut = contract_future(30_100, "BSE", "FUTIDX", "BANKEX", NEXT, 30);
    let sensex50_fut = contract_future(30_101, "BSE", "FUTIDX", "SENSEX50", NEXT, 25);
    let bse_stk_fut = contract_future(30_102, "BSE", "FUTSTK", "RELIANCE", NEXT, 500);
    let dummy_fut = contract_future(20_100, "NSE", "FUTSTK", "011NSETEST", NEXT, 1);

    let mut contracts = vec![
        nifty_fut_today.clone(),
        nifty_fut_next.clone(),
        rel_fut_today.clone(),
        rel_fut_far.clone(),
        sensex_fut_today.clone(),
        sensex_fut_next.clone(),
        sensex_fut_far.clone(),
        expired_nse_fut.clone(),
        expired_sensex_fut.clone(),
        bankex_fut.clone(),
        sensex50_fut.clone(),
        bse_stk_fut.clone(),
        dummy_fut.clone(),
    ];
    contracts.extend(contract_option_chain(
        40_001,
        "NSE",
        "OPTIDX",
        "NIFTY",
        TODAY,
        &[2_400_000, 2_405_000],
        75,
    ));
    // Realistic 8-leg (4-strike CE/PE) BSE SENSEX OPTIDX nearest-weekly chain on TODAY
    // (Wave 52 Quote 72: NOW authorized on BSE_FNO) plus a far-weekly SENSEX OPTIDX
    // chain on NEXT (refused as off_expiry in Layer 1 & Layer 2), alongside full 8-leg
    // unauthorized BSE BANKEX OPTIDX, SENSEX50 OPTIDX, and BSE RELIANCE OPTSTK rows.
    let sensex_opt_chain = contract_option_chain(
        30_200,
        "BSE",
        "OPTIDX",
        "SENSEX",
        TODAY,
        &[7_900_000, 7_950_000, 8_000_000, 8_050_000],
        20,
    );
    assert_eq!(sensex_opt_chain.len(), 8);
    let sensex_opt = sensex_opt_chain[0].clone();
    contracts.extend(sensex_opt_chain);

    let sensex_opt_far_chain = contract_option_chain(
        30_220,
        "BSE",
        "OPTIDX",
        "SENSEX",
        NEXT,
        &[7_900_000, 7_950_000, 8_000_000, 8_050_000],
        20,
    );
    assert_eq!(sensex_opt_far_chain.len(), 8);
    let sensex_opt_far = sensex_opt_far_chain[0].clone();
    contracts.extend(sensex_opt_far_chain);

    let bankex_opt_chain = contract_option_chain(
        30_300,
        "BSE",
        "OPTIDX",
        "BANKEX",
        TODAY,
        &[5_400_000, 5_450_000, 5_500_000, 5_550_000],
        30,
    );
    assert_eq!(bankex_opt_chain.len(), 8);
    let bankex_opt = bankex_opt_chain[0].clone();
    contracts.extend(bankex_opt_chain);

    let sensex50_opt_chain = contract_option_chain(
        30_320,
        "BSE",
        "OPTIDX",
        "SENSEX50",
        TODAY,
        &[2_450_000, 2_500_000, 2_550_000, 2_600_000],
        25,
    );
    assert_eq!(sensex50_opt_chain.len(), 8);
    let sensex50_opt = sensex50_opt_chain[0].clone();
    contracts.extend(sensex50_opt_chain);

    let bse_stk_opt = contract_option(
        30_340, "BSE", "OPTSTK", "RELIANCE", TODAY, 140_000, "CE", 500,
    );
    contracts.push(bse_stk_opt.clone());

    // Layer 1: selector output (including BSE SENSEX nearest-weekly OPTIDX) passes
    // `enforce_subscribe_expiry_scope` cleanly.
    let master_rows: Vec<MasterRow> = contracts.iter().map(ContractRow::to_master_row).collect();
    let spots = HashMap::from([("SENSEX".to_owned(), 8_000_000_i64)]);
    let mut selection = select_contract_universe(&master_rows, &spots, TODAY, 25_000);
    assert_eq!(selection.index_futures, 5);
    assert_eq!(selection.stock_futures, 2);
    assert_eq!(
        selection.index_options, 12,
        "4 NIFTY + 8 BSE SENSEX nearest-weekly"
    );
    let clean_report = enforce_subscribe_expiry_scope(&mut selection, &contracts, TODAY);
    assert!(clean_report.refused.is_empty(), "{clean_report:?}");
    assert_eq!(clean_report.expired, 0);
    assert_eq!(clean_report.off_expiry, 0);
    assert_eq!(clean_report.unknown, 0);
    assert_eq!(selection.refused_off_expiry, 0);
    assert_eq!(selection.instruments.len(), 19);

    // Layer 1 refusal: inject expired futures + unauthorized BSE BANKEX future +
    // unauthorized BSE BANKEX OPTIDX (CE & PE from full 8-leg real chain) +
    // unauthorized BSE SENSEX50 OPTIDX + unauthorized BSE RELIANCE OPTSTK +
    // NSETEST dummy + far-weekly BSE SENSEX OPTIDX -> all 9 refused.
    let injected = [
        sub(20_099, ExchangeSegment::NseFno),
        sub(30_099, ExchangeSegment::BseFno),
        sub(30_100, ExchangeSegment::BseFno),
        sub(30_300, ExchangeSegment::BseFno),
        sub(30_301, ExchangeSegment::BseFno),
        sub(30_320, ExchangeSegment::BseFno),
        sub(30_340, ExchangeSegment::BseFno),
        sub(20_100, ExchangeSegment::NseFno),
        sub(30_220, ExchangeSegment::BseFno),
    ];
    selection.instruments.extend_from_slice(&injected);
    let enforce_report = enforce_subscribe_expiry_scope(&mut selection, &contracts, TODAY);
    assert_eq!(enforce_report.expired, 2, "expired NSE + expired SENSEX");
    assert_eq!(
        enforce_report.unknown, 6,
        "unauthorized BANKEX fut, BANKEX OPTIDX CE & PE, SENSEX50 OPTIDX, BSE OPTSTK, and NSETEST"
    );
    assert_eq!(
        enforce_report.off_expiry, 1,
        "far-weekly BSE SENSEX OPTIDX on NEXT must be refused as off_expiry"
    );
    assert_eq!(enforce_report.refused.len(), 9);
    assert_eq!(selection.refused_off_expiry, 9);
    assert_eq!(selection.instruments.len(), 19);
    for bad in &injected {
        assert!(
            !selection.instruments.contains(bad),
            "Layer 1 must strip refused instrument {bad:?}"
        );
    }
    for good in [
        sub(20_001, ExchangeSegment::NseFno),
        sub(20_002, ExchangeSegment::NseFno),
        sub(20_003, ExchangeSegment::NseFno),
        sub(20_004, ExchangeSegment::NseFno),
        sub(30_001, ExchangeSegment::BseFno),
        sub(30_002, ExchangeSegment::BseFno),
        sub(30_003, ExchangeSegment::BseFno),
        sub(30_200, ExchangeSegment::BseFno),
        sub(30_201, ExchangeSegment::BseFno),
    ] {
        assert!(
            selection.instruments.contains(&good),
            "active future or nearest-weekly SENSEX option {good:?} must survive Layer-1 enforcement"
        );
    }

    // Ambiguous duplicate composite key (two live futures with differing expiry)
    // fails closed in `check_selected_expiries`.
    let ambig_rows = [
        contract_future(77_001, "BSE", "FUTIDX", "SENSEX", TODAY, 20),
        contract_future(77_001, "BSE", "FUTIDX", "SENSEX", NEXT, 20),
    ];
    let ambig_report =
        check_selected_expiries(&[sub(77_001, ExchangeSegment::BseFno)], &ambig_rows, TODAY);
    assert_eq!(ambig_report.unknown, 1);
    assert_eq!(ambig_report.refused.len(), 1);

    // Layer 2: `build_expiry_index` + `classify_candle_contracts` + `classify_expiry_scope`.
    let index = build_expiry_index(&contracts, TODAY, None);
    let clean_candles = [
        CandleContractRow {
            security_id: 20_001,
            segment: "NSE_FNO".to_owned(),
            contract: Some("NIFTY-31Dec2026-FUT".to_owned()),
        },
        CandleContractRow {
            security_id: 20_004,
            segment: "NSE_FNO".to_owned(),
            contract: Some("RELIANCE-25Feb2027-FUT".to_owned()),
        },
        CandleContractRow {
            security_id: 30_001,
            segment: "BSE_FNO".to_owned(),
            contract: Some("SENSEX-31Dec2026-FUT".to_owned()),
        },
        CandleContractRow {
            security_id: 30_003,
            segment: "BSE_FNO".to_owned(),
            contract: Some("SENSEX-25Feb2027-FUT".to_owned()),
        },
        CandleContractRow {
            security_id: 30_200,
            segment: "BSE_FNO".to_owned(),
            contract: Some("SENSEX-31Dec2026-79000-CE".to_owned()),
        },
        CandleContractRow {
            security_id: 40_001,
            segment: "NSE_FNO".to_owned(),
            contract: Some("NIFTY-31Dec2026-24000-CE".to_owned()),
        },
    ];
    let (counts_clean, offender_clean) = classify_candle_contracts(&clean_candles, &index, TODAY);
    assert_eq!(offender_clean, None);
    assert_eq!(counts_clean.contracts_checked, 6);
    assert_eq!(counts_clean.violations(), 0);
    assert_eq!(counts_clean.unverifiable(), 0);
    assert_eq!(counts_clean.label_mismatch, 0);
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

    // Layer 2: expired SENSEX future -> Violation; far-weekly SENSEX OPTIDX -> Violation (off_expiry);
    // unauthorized BANKEX / SENSEX50 / BSE OPTSTK -> Partial.
    let expired_candle = [CandleContractRow {
        security_id: 30_099,
        segment: "BSE_FNO".to_owned(),
        contract: Some("SENSEX-24Dec2026-FUT".to_owned()),
    }];
    let (counts_exp, offender_exp) = classify_candle_contracts(&expired_candle, &index, TODAY);
    assert_eq!(counts_exp.expired, 1);
    assert_eq!(offender_exp.as_deref(), Some("SENSEX-24Dec2026-FUT"));
    assert_eq!(
        classify_expiry_scope(ExpiryScopeInputs {
            artifact_read: true,
            rows_read_ok: true,
            truncated: false,
            live_not_final: None,
            counts: counts_exp,
        }),
        (ExpiryScopeVerdict::Violation, "expired")
    );

    let far_sensex_opt_candle = [CandleContractRow {
        security_id: 30_220,
        segment: "BSE_FNO".to_owned(),
        contract: Some("SENSEX-28Jan2027-79000-CE".to_owned()),
    }];
    let (counts_far_opt, offender_far_opt) =
        classify_candle_contracts(&far_sensex_opt_candle, &index, TODAY);
    assert_eq!(counts_far_opt.off_expiry, 1);
    assert_eq!(
        offender_far_opt.as_deref(),
        Some("SENSEX-28Jan2027-79000-CE")
    );
    assert_eq!(
        classify_expiry_scope(ExpiryScopeInputs {
            artifact_read: true,
            rows_read_ok: true,
            truncated: false,
            live_not_final: None,
            counts: counts_far_opt,
        }),
        (ExpiryScopeVerdict::Violation, "off_expiry")
    );

    for (sec_id, label) in [
        (30_100_i64, "BANKEX-28Jan2027-FUT"),
        (30_300, "BANKEX-31Dec2026-54000-CE"),
        (30_320, "SENSEX50-31Dec2026-24500-CE"),
        (30_340, "RELIANCE-31Dec2026-1400-CE"),
    ] {
        let bad_candle = [CandleContractRow {
            security_id: sec_id,
            segment: "BSE_FNO".to_owned(),
            contract: Some(label.to_owned()),
        }];
        let (counts_bad, _) = classify_candle_contracts(&bad_candle, &index, TODAY);
        assert_eq!(
            counts_bad.contracts_checked, 0,
            "unauthorized BSE contract must never be checked as valid: {label}"
        );
        assert_eq!(
            counts_bad.unverifiable(),
            1,
            "unauthorized BSE contract must stay unverifiable: {label} ({counts_bad:?})"
        );
        assert_eq!(
            classify_expiry_scope(ExpiryScopeInputs {
                artifact_read: true,
                rows_read_ok: true,
                truncated: false,
                live_not_final: None,
                counts: counts_bad,
            }),
            (ExpiryScopeVerdict::Partial, "no_rows")
        );
    }

    let mixed_sensex_and_bankex = [
        CandleContractRow {
            security_id: 30_001,
            segment: "BSE_FNO".to_owned(),
            contract: Some("SENSEX-31Dec2026-FUT".to_owned()),
        },
        CandleContractRow {
            security_id: 30_300,
            segment: "BSE_FNO".to_owned(),
            contract: Some("BANKEX-31Dec2026-54000-CE".to_owned()),
        },
    ];
    let (counts_mixed, _) = classify_candle_contracts(&mixed_sensex_and_bankex, &index, TODAY);
    assert_eq!(counts_mixed.contracts_checked, 1);
    assert_eq!(counts_mixed.unverifiable(), 1);
    assert_eq!(counts_mixed.unknown_underlying, 1);
    assert_eq!(
        classify_expiry_scope(ExpiryScopeInputs {
            artifact_read: true,
            rows_read_ok: true,
            truncated: false,
            live_not_final: None,
            counts: counts_mixed,
        }),
        (ExpiryScopeVerdict::Partial, "unverifiable_rows")
    );

    // Contract Clock: BSE SENSEX FUTIDX and OPTIDX get 15:30 IST close on expiry
    // day (and 15:45 IST on non-expiry day); BSE BANKEX, SENSEX50, BSE FUTSTK,
    // and BSE OPTSTK all return `Err(CloseRefusal::VenueNotCovered)`.
    let midnight = ist_midnight_secs(TODAY).expect("valid IST date");
    let day_num = midnight.div_euclid(SECS_PER_DAY);

    let clock_sensex_exp =
        clock_of_row(&sensex_fut_today, TODAY, SessionKind::Regular).expect("SENSEX FUTIDX clock");
    assert_eq!(clock_sensex_exp.kind, DerivativeKind::Index);
    assert!(clock_sensex_exp.expires_today);
    assert_eq!(clock_sensex_exp.close_today_ist_secs - midnight, H15_30);

    let clock_sensex_next =
        clock_of_row(&sensex_fut_next, TODAY, SessionKind::Regular).expect("later SENSEX clock");
    assert_eq!(clock_sensex_next.kind, DerivativeKind::Index);
    assert!(!clock_sensex_next.expires_today);
    assert_eq!(clock_sensex_next.close_today_ist_secs - midnight, H15_45);

    let clock_sensex_opt_exp =
        clock_of_row(&sensex_opt, TODAY, SessionKind::Regular).expect("SENSEX OPTIDX expiry clock");
    assert_eq!(clock_sensex_opt_exp.kind, DerivativeKind::Index);
    assert!(clock_sensex_opt_exp.expires_today);
    assert_eq!(clock_sensex_opt_exp.close_today_ist_secs - midnight, H15_30);

    let clock_sensex_opt_next = clock_of_row(&sensex_opt_far, TODAY, SessionKind::Regular)
        .expect("SENSEX OPTIDX non-expiry clock");
    assert_eq!(clock_sensex_opt_next.kind, DerivativeKind::Index);
    assert!(!clock_sensex_opt_next.expires_today);
    assert_eq!(
        clock_sensex_opt_next.close_today_ist_secs - midnight,
        H15_45
    );

    for refused_row in [
        &bankex_fut,
        &sensex50_fut,
        &bse_stk_fut,
        &bankex_opt,
        &sensex50_opt,
        &bse_stk_opt,
    ] {
        assert_eq!(
            clock_of_row(refused_row, TODAY, SessionKind::Regular),
            Err(CloseRefusal::VenueNotCovered),
            "must refuse venue for {:?}",
            (&refused_row.x, &refused_row.c, &refused_row.u)
        );
    }
    assert_eq!(
        clock_of_row(&expired_sensex_fut, TODAY, SessionKind::Regular),
        Err(CloseRefusal::Expired)
    );

    // `ContractClockBook` publishes and serves BSE SENSEX FUTIDX and OPTIDX
    // alongside NSE while keeping BANKEX, SENSEX50, and BSE OPTSTK refused.
    let book = ContractClockBook::new();
    assert!(book.publish(&contracts, TODAY, SessionKind::Regular));
    assert_eq!(
        book.clock((30_001, ExchangeSegment::BseFno), day_num),
        Ok(clock_sensex_exp)
    );
    assert_eq!(
        book.clock((30_002, ExchangeSegment::BseFno), day_num),
        Ok(clock_sensex_next)
    );
    assert_eq!(
        book.clock((30_200, ExchangeSegment::BseFno), day_num),
        Ok(clock_sensex_opt_exp)
    );
    assert_eq!(
        book.clock((30_220, ExchangeSegment::BseFno), day_num),
        Ok(clock_sensex_opt_next)
    );
    for refused_id in [30_100, 30_300, 30_320, 30_340] {
        assert_eq!(
            book.clock((refused_id, ExchangeSegment::BseFno), day_num),
            Err(ClockUnknown::Refused(CloseRefusal::VenueNotCovered)),
            "ContractClockBook must refuse unauthorized BSE id {refused_id}"
        );
    }

    // `judge_last_trades`: expiring BSE SENSEX FUTIDX & OPTIDX trading up to
    // 15:30 IST alongside later contracts yields `ClockVerdict::Clean`; past
    // grace yields `LateTrades`; BANKEX / SENSEX50 / BSE OPTSTK yields `NotJudged`.
    let row_refs: Vec<&ContractRow> = contracts.iter().collect();
    let clean_trades: Vec<LastTrade> = vec![
        ((30_001, ExchangeSegment::BseFno), midnight + H15_30 - 1),
        ((30_002, ExchangeSegment::BseFno), midnight + H15_45 - 1),
        ((30_200, ExchangeSegment::BseFno), midnight + H15_30 - 1),
        ((30_220, ExchangeSegment::BseFno), midnight + H15_45 - 1),
        ((20_001, ExchangeSegment::NseFno), midnight + H15_30 - 2),
        ((20_003, ExchangeSegment::NseFno), midnight + H15_45 - 2),
    ];
    let verdict_clean = judge_last_trades(&row_refs, &clean_trades, TODAY, SessionKind::Regular);
    assert_eq!(verdict_clean.verdict, ClockVerdict::Clean);
    assert_eq!(verdict_clean.late_contracts, 0);
    assert_eq!(verdict_clean.unknown_contracts, 0);

    let late_sensex: Vec<LastTrade> = vec![
        (
            (30_001, ExchangeSegment::BseFno),
            midnight + H15_30 + LATE_TRADE_GRACE_SECS + 1,
        ),
        (
            (30_200, ExchangeSegment::BseFno),
            midnight + H15_30 + LATE_TRADE_GRACE_SECS + 1,
        ),
    ];
    let verdict_late = judge_last_trades(&row_refs, &late_sensex, TODAY, SessionKind::Regular);
    assert_eq!(verdict_late.verdict, ClockVerdict::LateTrades);
    assert_eq!(verdict_late.late_contracts, 2);

    let refused_bse_trades: Vec<LastTrade> = vec![
        ((30_100, ExchangeSegment::BseFno), midnight + H15_30 - 1),
        ((30_300, ExchangeSegment::BseFno), midnight + H15_30 - 1),
        ((30_320, ExchangeSegment::BseFno), midnight + H15_30 - 1),
        ((30_340, ExchangeSegment::BseFno), midnight + H15_30 - 1),
    ];
    let verdict_refused =
        judge_last_trades(&row_refs, &refused_bse_trades, TODAY, SessionKind::Regular);
    assert_eq!(verdict_refused.verdict, ClockVerdict::NotJudged);
    assert_eq!(verdict_refused.unknown_contracts, 4);
}

// ---------------------------------------------------------------------------
// 7. SENSEX Spot (51), CAS Exclusion, Option-Chain Zero-`unplaced` & Gap Detector
// ---------------------------------------------------------------------------

#[test]
fn test_wave46_sensex_spot_cas_exclusion_chain_isolation_and_gap_detector() {
    // 7a. SENSEX Spot (`51`, `IdxI`) in `select_live_universe`:
    //     - Present in Wave 46 mapping artifact JSON -> kept, `seeds_missing_from_master` empty.
    //     - Absent in stale pre-Wave-46 master -> D8 fallback retains `51` and reports it!
    let expected_empty_bse_seeds: [&str; 0] = [];
    assert_eq!(
        BSE_INDEX_SEED_NAMES, expected_empty_bse_seeds,
        "Wave 46 authorizes SENSEX (51) so BSE_INDEX_SEED_NAMES must be empty"
    );
    let seeds: Vec<SubscribeInstrument> = SPOT_1M_REST_INDICES
        .iter()
        .map(|&(id, _)| sub(id, ExchangeSegment::IdxI))
        .collect();
    assert!(seeds.contains(&sub(51, ExchangeSegment::IdxI)));

    let wave46_mapping_json = r#"{
        "mappings": [
            {"index_name":"NSE_INDEX","symbol":"NIFTY","security_id":13,"exchange_segment":0},
            {"index_name":"NSE_INDEX","symbol":"BANKNIFTY","security_id":25,"exchange_segment":0},
            {"index_name":"NSE_INDEX","symbol":"INDIA VIX","security_id":21,"exchange_segment":0},
            {"index_name":"BSE_INDEX","symbol":"SENSEX","security_id":51,"exchange_segment":0},
            {"index_name":"Nifty Total Market","symbol":"RELIANCE","security_id":2885,"exchange_segment":1},
            {"index_name":"Nifty Total Market","symbol":"TCS","security_id":11536,"exchange_segment":1}
        ]
    }"#;
    let parsed_entries =
        parse_mapping_artifact(wave46_mapping_json).expect("valid mapping artifact");
    let sel_with_sensex = select_live_universe(&seeds, Some(&parsed_entries), 25_000);
    assert_eq!(sel_with_sensex.source, UniverseSource::MasterSourced);
    assert!(
        sel_with_sensex
            .instruments
            .contains(&sub(51, ExchangeSegment::IdxI)),
        "SENSEX spot (51, IdxI) must be subscribed when present in master"
    );
    assert!(
        sel_with_sensex.seeds_missing_from_master.is_empty(),
        "zero missing seeds when master carries SENSEX"
    );

    let stale_pre_wave46_master = [
        MasterEntry {
            security_id: 13,
            exchange_segment_code: EXCHANGE_SEGMENT_IDX_I,
            symbol: "NIFTY".to_owned(),
        },
        MasterEntry {
            security_id: 25,
            exchange_segment_code: EXCHANGE_SEGMENT_IDX_I,
            symbol: "BANKNIFTY".to_owned(),
        },
        MasterEntry {
            security_id: 21,
            exchange_segment_code: EXCHANGE_SEGMENT_IDX_I,
            symbol: "INDIA VIX".to_owned(),
        },
        MasterEntry {
            security_id: 2885,
            exchange_segment_code: EXCHANGE_SEGMENT_NSE_EQ,
            symbol: "RELIANCE".to_owned(),
        },
        MasterEntry {
            security_id: 11_536,
            exchange_segment_code: EXCHANGE_SEGMENT_NSE_EQ,
            symbol: "TCS".to_owned(),
        },
    ];
    let sel_stale = select_live_universe(&seeds, Some(&stale_pre_wave46_master), 25_000);
    assert_eq!(sel_stale.source, UniverseSource::MasterSourced);
    assert!(
        sel_stale
            .instruments
            .contains(&sub(51, ExchangeSegment::IdxI)),
        "D8 fallback must retain SENSEX (51, IdxI) when absent from stale master"
    );
    assert_eq!(sel_stale.seeds_missing_from_master, vec![51]);
    assert_eq!(
        seed_names_for(&sel_stale.seeds_missing_from_master),
        vec!["SENSEX"]
    );

    // 7b. CAS Exclusion: `(51, IdxI)` SENSEX NEVER enters Socket-0 NSE CAS cohort,
    //     while NIFTY (13), BANKNIFTY (25), NSE_EQ F&O stocks, and composite-distinct
    //     `(51, NseEquity)` ARE included.
    assert_eq!(BSE_ONLY_INDEX_IDS, [51]);
    let sensex_spot = sub(51, ExchangeSegment::IdxI);
    let main_feed = vec![
        sensex_spot,
        sub(13, ExchangeSegment::IdxI),
        sub(21, ExchangeSegment::IdxI),
        sub(25, ExchangeSegment::IdxI),
        sub(27, ExchangeSegment::IdxI),
        sub(442, ExchangeSegment::IdxI),
        sub(51, ExchangeSegment::NseEquity),
        sub(2_885, ExchangeSegment::NseEquity),
        sub(11_536, ExchangeSegment::NseEquity),
        sub(70_001, ExchangeSegment::NseFno),
        sub(80_001, ExchangeSegment::BseFno),
    ];
    let fno_stocks = vec![
        sub(2_885, ExchangeSegment::NseEquity),
        sub(11_536, ExchangeSegment::NseEquity),
    ];

    let cas_sel = build_cas_cohort_prioritized(&main_feed, &fno_stocks, CAS_RESERVED_SLOTS);
    assert!(
        !cas_sel.instruments.contains(&sensex_spot),
        "BSE SENSEX (51, IdxI) must NEVER enter NSE CAS cohort"
    );
    assert!(
        !cas_sel
            .instruments
            .iter()
            .any(|i| matches!(i.segment, ExchangeSegment::NseFno | ExchangeSegment::BseFno)),
        "F&O futures must NEVER enter CAS cohort"
    );
    assert!(
        cas_sel
            .instruments
            .contains(&sub(13, ExchangeSegment::IdxI))
    );
    assert!(
        cas_sel
            .instruments
            .contains(&sub(25, ExchangeSegment::IdxI))
    );
    assert!(
        cas_sel
            .instruments
            .contains(&sub(2_885, ExchangeSegment::NseEquity))
    );
    assert!(
        cas_sel
            .instruments
            .contains(&sub(11_536, ExchangeSegment::NseEquity))
    );
    assert!(
        cas_sel
            .instruments
            .contains(&sub(51, ExchangeSegment::NseEquity)),
        "composite identity: (51, NSE_EQ) is not BSE SENSEX (51, IDX_I)"
    );
    assert_eq!(cas_sel.universe_eligible, 8);
    assert_eq!(cas_sel.fno_included, 2);
    assert_eq!(cas_sel.truncated, 0);

    // Even under tight slot budget and basic `build_cas_cohort`, SENSEX stays excluded.
    let cas_tight = build_cas_cohort_prioritized(&main_feed, &fno_stocks, 5);
    assert!(!cas_tight.instruments.contains(&sensex_spot));
    assert_eq!(cas_tight.instruments.len(), 5);
    assert_eq!(cas_tight.truncated, 3);
    assert!(!build_cas_cohort(&main_feed).contains(&sensex_spot));

    // 7c. Option-Chain Zero-`unplaced` & `ChainKeeper::prune_known_non_options`:
    //     Known NSE/BSE futures in `watched` never inflate `layout.unplaced`,
    //     never create option groups, and early-boot future packets are pruned.
    let today_date = NaiveDate::from_ymd_opt(2026, 12, 31).expect("valid date");
    const EXPIRY_YMD: u32 = 2026_1231;
    let mut fact_rows = contract_option_chain(
        1_001,
        "NSE",
        "OPTIDX",
        "NIFTY",
        EXPIRY_YMD,
        &[2_400_000, 2_405_000],
        75,
    );
    fact_rows.push(contract_future(
        50_001, "NSE", "FUTIDX", "NIFTY", EXPIRY_YMD, 75,
    ));
    fact_rows.push(contract_future(
        50_002, "NSE", "FUTSTK", "RELIANCE", EXPIRY_YMD, 500,
    ));
    fact_rows.push(contract_future(
        60_001, "BSE", "FUTIDX", "SENSEX", EXPIRY_YMD, 20,
    ));
    let facts = build_contract_facts(&fact_rows, today_date, &base_calendar(), &[]);

    let watched_clean = [
        (1_001_u64, EXCHANGE_SEGMENT_NSE_FNO),
        (50_001, EXCHANGE_SEGMENT_NSE_FNO),
        (50_002, EXCHANGE_SEGMENT_NSE_FNO),
        (60_001, EXCHANGE_SEGMENT_BSE_FNO),
        (51, EXCHANGE_SEGMENT_IDX_I),
    ];
    let layout_clean = build_layout(&facts, &watched_clean, |k| {
        (k == (1_001, EXCHANGE_SEGMENT_NSE_FNO)).then_some((13, EXCHANGE_SEGMENT_IDX_I))
    });
    assert_eq!(
        layout_clean.unplaced, 0,
        "NSE and BSE futures in watched must produce zero unplaced"
    );
    assert_eq!(layout_clean.groups.len(), 1);
    assert_eq!(&*layout_clean.groups[0].underlying, "NIFTY");
    assert_eq!(layout_clean.rows.len(), 4);

    // Genuinely unknown derivative IDs on NSE_FNO and BSE_FNO still count as `unplaced`.
    let mut watched_with_unknowns = watched_clean.to_vec();
    watched_with_unknowns.push((999_999, EXCHANGE_SEGMENT_NSE_FNO));
    watched_with_unknowns.push((999_998, EXCHANGE_SEGMENT_BSE_FNO));
    let layout_unknown = build_layout(&facts, &watched_with_unknowns, |_| None);
    assert_eq!(layout_unknown.unplaced, 2);

    // `ChainKeeper` prunes early-boot NSE + BSE SENSEX futures while keeping
    // known options and unlisted keys intact.
    let midnight = ist_midnight_secs(EXPIRY_YMD).expect("valid IST midnight");
    let day_num = midnight.div_euclid(SECS_PER_DAY);
    let ten_am = midnight + 10 * 3_600;
    let mut keeper = ChainKeeper::new(0.06, 5);
    keeper.roll_to(day_num);
    for pkt in [
        full_chain_packet(1_001, EXCHANGE_SEGMENT_NSE_FNO, ten_am, 120.0, 750),
        full_chain_packet(50_001, EXCHANGE_SEGMENT_NSE_FNO, ten_am, 24_100.0, 150),
        full_chain_packet(50_002, EXCHANGE_SEGMENT_NSE_FNO, ten_am, 1_310.0, 500),
        full_chain_packet(60_001, EXCHANGE_SEGMENT_BSE_FNO, ten_am, 79_800.0, 40),
        full_chain_packet(999_999, EXCHANGE_SEGMENT_NSE_FNO, ten_am, 55.0, 100),
    ] {
        keeper.on_packet(&pkt, Some(2_400_000));
    }
    keeper.prune_known_non_options(&facts);
    assert!(keeper.reading((1_001, EXCHANGE_SEGMENT_NSE_FNO)).is_some());
    assert!(
        keeper
            .reading((999_999, EXCHANGE_SEGMENT_NSE_FNO))
            .is_some()
    );
    assert!(keeper.reading((50_001, EXCHANGE_SEGMENT_NSE_FNO)).is_none());
    assert!(keeper.reading((50_002, EXCHANGE_SEGMENT_NSE_FNO)).is_none());
    assert!(keeper.reading((60_001, EXCHANGE_SEGMENT_BSE_FNO)).is_none());

    // 7d. `TickGapDetector` & `DetectorConfig::live_lane()`:
    //     `BseFno` receives both `fno_cadence_floor_millis` and `attach_warmup_millis`
    //     symmetrically with `NseFno`, while `IdxI` (SENSEX spot `51`) and
    //     `NseEquity` remain un-floored and un-warmed.
    let cfg = DetectorConfig::live_lane();
    assert_eq!(cfg.fno_cadence_floor_millis, LIVE_FNO_CADENCE_FLOOR_MILLIS);
    assert_eq!(cfg.attach_warmup_millis, LIVE_ATTACH_WARMUP_MILLIS);
    assert_eq!(
        cfg.judged_cadence_millis(ExchangeSegment::BseFno, 5_000),
        LIVE_FNO_CADENCE_FLOOR_MILLIS
    );
    assert_eq!(
        cfg.judged_cadence_millis(ExchangeSegment::NseFno, 5_000),
        LIVE_FNO_CADENCE_FLOOR_MILLIS
    );
    assert_eq!(
        cfg.judged_cadence_millis(ExchangeSegment::BseFno, 90_000),
        90_000
    );
    assert_eq!(
        cfg.judged_cadence_millis(ExchangeSegment::IdxI, 5_000),
        5_000
    );
    assert_eq!(
        cfg.judged_cadence_millis(ExchangeSegment::NseEquity, 5_000),
        5_000
    );

    let seed_ms = 10_000_u64;
    assert!(cfg.in_attach_warmup(
        ExchangeSegment::BseFno,
        Some(seed_ms),
        seed_ms + LIVE_ATTACH_WARMUP_MILLIS - 1
    ));
    assert!(!cfg.in_attach_warmup(
        ExchangeSegment::BseFno,
        Some(seed_ms),
        seed_ms + LIVE_ATTACH_WARMUP_MILLIS
    ));
    assert!(cfg.in_attach_warmup(
        ExchangeSegment::NseFno,
        Some(seed_ms),
        seed_ms + LIVE_ATTACH_WARMUP_MILLIS - 1
    ));
    assert!(!cfg.in_attach_warmup(ExchangeSegment::IdxI, Some(seed_ms), seed_ms));
    assert!(!cfg.in_attach_warmup(ExchangeSegment::NseEquity, Some(seed_ms), seed_ms));

    // End-to-end `TickGapDetector` silence scan proving:
    // - SENSEX spot (51, IdxI) never-ticked counts immediately (zero warmup).
    // - Never-ticked BSE SENSEX future (88_001, BseFno) is warmed during warmup
    //   and counts toward alarm once warmup elapses.
    // - Sparse ticked BSE SENSEX future (88_002, BseFno) is `alarm_sparse`
    //   after cadence flooring and never false-pages RISK-GAP-03.
    let mut detector = TickGapDetector::with_capacity(16, cfg);
    let sensex_spot_key = (51_u64, ExchangeSegment::IdxI);
    let sensex_dead_fut_key = (88_001_u64, ExchangeSegment::BseFno);
    let sensex_sparse_fut_key = (88_002_u64, ExchangeSegment::BseFno);
    assert!(detector.seed(sensex_spot_key, seed_ms));
    assert!(detector.seed(sensex_dead_fut_key, seed_ms));
    assert!(detector.seed(sensex_sparse_fut_key, seed_ms));

    for step in 0..=10_u64 {
        let obs = TickObservation {
            key: sensex_sparse_fut_key,
            ltt_epoch_secs: 1_798_700_000 + u32::try_from(step).expect("fits u32"),
            volume: u32::try_from((step + 1) * 20).expect("fits u32"),
            open_interest: 500,
            recv_monotonic_millis: seed_ms + step * 1_000,
        };
        assert!(!detector.observe(obs).was_refused());
    }

    let mut during_warmup: Vec<SilenceReport> = Vec::new();
    detector.scan_silence(seed_ms + 300_000, |r| during_warmup.push(r));
    let spot_mid = during_warmup
        .iter()
        .find(|r| r.key == sensex_spot_key)
        .expect("SENSEX spot report");
    let dead_fut_mid = during_warmup
        .iter()
        .find(|r| r.key == sensex_dead_fut_key)
        .expect("dead BSE SENSEX future report");
    let sparse_fut_mid = during_warmup
        .iter()
        .find(|r| r.key == sensex_sparse_fut_key)
        .expect("ticked BSE SENSEX future report");

    assert_eq!(spot_mid.verdict, SilenceVerdict::NeverTicked);
    assert!(!spot_mid.warming_up);
    assert!(spot_mid.counts_toward_alarm());

    assert_eq!(dead_fut_mid.verdict, SilenceVerdict::NeverTicked);
    assert!(dead_fut_mid.warming_up);
    assert!(!dead_fut_mid.counts_toward_alarm());

    assert_eq!(sparse_fut_mid.verdict, SilenceVerdict::Live);
    assert!(sparse_fut_mid.warming_up);
    assert!(sparse_fut_mid.alarm_sparse);
    assert!(!sparse_fut_mid.counts_toward_alarm());

    let mut after_warmup: Vec<SilenceReport> = Vec::new();
    detector.scan_silence(seed_ms + LIVE_ATTACH_WARMUP_MILLIS + 120_000, |r| {
        after_warmup.push(r);
    });
    let dead_fut_after = after_warmup
        .iter()
        .find(|r| r.key == sensex_dead_fut_key)
        .expect("dead BSE SENSEX future after warmup");
    let sparse_fut_after = after_warmup
        .iter()
        .find(|r| r.key == sensex_sparse_fut_key)
        .expect("ticked BSE SENSEX future after warmup");

    assert_eq!(dead_fut_after.verdict, SilenceVerdict::NeverTicked);
    assert!(!dead_fut_after.warming_up);
    assert!(dead_fut_after.counts_toward_alarm());
    assert_eq!(sparse_fut_after.verdict, SilenceVerdict::Exceeded);
    assert!(!sparse_fut_after.warming_up);
    assert!(sparse_fut_after.alarm_sparse);
    assert!(!sparse_fut_after.counts_toward_alarm());
}
