//! Wave 48 Lane E comprehensive regression & edge-case tests:
//! 1. C1 — MCX `OPTFUT` starvation (`pool_room_with_mcx_headroom`,
//!    `place_late_contracts_in_order`, `has_usable_free_slots`, `should_chase_mcx`)
//! 2. C2 + H1 + M1 + local `/metrics` + `partition_point` (`dhan_contract_universe`)
//! 3. H1 — `SCHED_FIFO` priority inversion (`subscribe_reconcile` non-blocking
//!    `try_*` + lock-free `ArcSwapOption` `assignments_if_moved`) & daily `15:31 IST`
//!    false `RISK-GAP-03` page elimination (`silence_sweep`)
//! 4. C1 (App) — MCX Muhurat / special-day `close_seal` & `mid_session_exit` +
//!    MCX evening `Cause::NoCandles` gate (`feed_time_page`)
//! 5. H2, H3, M1, M2 — O(1) `option_chain` (`McxContractsCache`, single-probe
//!    `McxContractsDay`, `ContractFactsDay`, `DayHistory`, `ChainKeeper`),
//!    `PrevCloseStore`, `frame_ring_spin`
//! 6. H4 — Hardened Black-76 (`black76_price`, `black76_implied_volatility`,
//!    `black76_greeks`)

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::NaiveDate;
use tickvault_app::contract_facts::build_contract_facts;
use tickvault_app::dhan_contract_universe::{
    ContractRow, mcx_front_month_futcom_ids, mcx_paired_futcom_id, record_contract_spot_coverage,
    select_contract_universe, select_contract_universe_with_nse_reserve,
};
use tickvault_app::dhan_feed_stack::close_seal::{ClosePlan, mcx_close_seal_cutoff};
use tickvault_app::dhan_feed_stack::feed_time_page::{Cause, FeedTimeEpisode, feed_time_gates};
use tickvault_app::dhan_feed_stack::frame_ring_spin::publish_stats;
use tickvault_app::dhan_feed_stack::mid_session_exit::is_mid_session_exit_for_segment_at;
use tickvault_app::dhan_feed_stack::silence_sweep::{
    PagerAction, SilenceDone, SilencePager, mcx_quiet_cap_millis,
};
use tickvault_app::dhan_feed_stack::topup_slots::{
    LateAttempt, PendingTopUp, has_usable_free_slots, place_late_contracts_in_order,
    pool_room_with_mcx_headroom, should_chase_mcx, should_skip_nse_depth_after_close,
};
use tickvault_app::dhan_feed_stack::{
    MAX_CONTRACTS_PER_LATE_UNDERLYING, SilentInstrument, WORST_SILENT_NAMED,
};
use tickvault_app::option_chain::greeks::{
    black76_greeks, black76_implied_volatility, black76_price,
};
use tickvault_app::option_chain::history::DayHistory;
use tickvault_app::option_chain::keeper::ChainKeeper;
use tickvault_app::option_chain::layout::{
    MCX_ABSENT_BACKOFF_SECS, McxContractsCache, McxContractsDay, build_layout_with_mcx,
};
use tickvault_app::option_chain::tap::{ChainPacket, PacketKind};
use tickvault_app::prev_close_store::{MAX_TRACKED_INSTRUMENTS, PrevCloseStore, RecordOutcome};
use tickvault_app::subscribe_reconcile::{SubscribeReconcile, TryChunk};
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    CSV_EXCHANGE_MCX, CSV_INSTRUMENT_FUTCOM, CSV_INSTRUMENT_OPTFUT, EXCHANGE_SEGMENT_MCX_COMM,
    EXCHANGE_SEGMENT_NSE_FNO, STOCK_OPTION_ATM_STRIKES_EACH_SIDE,
};
use tickvault_common::contract_clock::DerivativeKind;
use tickvault_common::moneyness::OptionLeg;
use tickvault_common::option_chain::pcr::Pcr;
use tickvault_common::option_chain::{ChainGroup, Unknown};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::{
    InstrumentClass, MasterRow, OptionLeg as UniverseOptionLeg,
};
use tickvault_core::websocket::frame_ring::FrameRingSpinStats;
use tickvault_core::websocket::pool_supervisor::{LiveSubscriptionCommand, SubscribeInstrument};
use tickvault_trading::brutex_host::contract_sheet::ContractLookup;
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// Shared test helpers
// ---------------------------------------------------------------------------

fn test_calendar() -> TradingCalendar {
    let entry = |date: &str, start: &str, end: &str| MuhuratTradingEntry {
        date: date.to_string(),
        name: "Diwali".to_string(),
        session_start_ist: start.to_string(),
        session_end_ist: end.to_string(),
    };
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2025-10-21".to_string(),
            name: "Diwali".to_string(),
        }],
        muhurat_trading_dates: vec![
            entry("2026-11-08", "18:00", "19:00"),
            entry("2025-10-21", "", ""),
            entry("2026-11-29", "14:05", "15:40"),
            entry("2026-12-05", "13:45", "14:45"),
        ],
        nse_mock_trading_dates: vec![],
    };
    TradingCalendar::from_config(&cfg).expect("valid calendar")
}

fn install_test_calendar() {
    let _ =
        tickvault_common::market_hours::set_market_calendar_for_session(Arc::new(test_calendar()));
}

fn ist_secs(y: i32, mo: u32, d: u32, h: u32, m: u32, s: u32) -> i64 {
    NaiveDate::from_ymd_opt(y, mo, d)
        .and_then(|day| day.and_hms_opt(h, m, s))
        .expect("valid IST date/time")
        .and_utc()
        .timestamp()
}

fn ist_day_of(y: i32, mo: u32, d: u32) -> i64 {
    ist_secs(y, mo, d, 0, 0, 0).div_euclid(86_400)
}

fn inst(id: u64, segment: ExchangeSegment) -> SubscribeInstrument {
    SubscribeInstrument {
        security_id: id,
        segment,
    }
}

fn contract_row(
    id: u64,
    exch: &str,
    class: &str,
    expiry: u32,
    strike: i64,
    leg: &str,
    underlying: &str,
    lot: u32,
) -> ContractRow {
    ContractRow {
        i: id,
        x: exch.to_string(),
        c: class.to_string(),
        e: expiry,
        s: strike,
        l: leg.to_string(),
        u: underlying.to_string(),
        z: lot,
    }
}

fn master_row(
    id: u64,
    class: InstrumentClass,
    exch: &str,
    segment: &str,
    underlying: &str,
    expiry_ymd: u32,
    strike_paise: i64,
    option_leg: UniverseOptionLeg,
) -> MasterRow {
    MasterRow {
        security_id: id,
        isin: String::new(),
        symbol_name: underlying.to_string(),
        exch_id: exch.to_string(),
        segment: segment.to_string(),
        series: String::new(),
        class,
        expiry_ymd,
        strike_paise,
        option_leg,
        underlying_symbol: underlying.to_string(),
        lot_size: 100,
    }
}

fn chain_group(
    name: &str,
    expiry_ymd: u32,
    puts: Option<u64>,
    newest_ist_ns: Option<i64>,
) -> ChainGroup {
    let pcr = match puts {
        Some(p) => Pcr {
            call_open_interest: 100,
            put_open_interest: p,
            call_volume: 100,
            put_volume: p,
            calls_listed: 1,
            puts_listed: 1,
            calls: 1,
            calls_heard: 1,
            puts: 1,
            puts_heard: 1,
            calls_volume_known: 1,
            puts_volume_known: 1,
            newest_ist_ns,
            ..Pcr::default()
        },
        None => Pcr::default(),
    };
    ChainGroup {
        underlying: Arc::from(name),
        underlying_key: Some((13, 0)),
        option_segment: EXCHANGE_SEGMENT_NSE_FNO,
        kind: DerivativeKind::Index,
        expiry_ymd,
        ends_ist_secs: Err(Unknown::NoClosingTime),
        spot_paise: Some(2_400_000),
        spot_trade_ist_secs: None,
        at_the_money_paise: Err(Unknown::NoSpot),
        strikes_listed: 1,
        contracts_listed: 2,
        contracts_watched: 2,
        pcr,
        history: Arc::from([]),
        rows: 0..0,
    }
}

// ---------------------------------------------------------------------------
// Group 1 (C1): MCX OPTFUT starvation & top-up slot reservation
// ---------------------------------------------------------------------------

#[test]
fn test_pool_room_with_mcx_headroom_preserves_mcx_and_caps_spot_overflow() {
    // No unpriced MCX underlyings or no spot spare -> pool_room untouched.
    assert_eq!(
        pool_room_with_mcx_headroom(20_000, 4_000, 20_000, 500, 0),
        20_000
    );
    assert_eq!(
        pool_room_with_mcx_headroom(20_000, 0, 20_000, 500, 10),
        20_000
    );

    // Morning boot with 10 unpriced MCX option underlyings and 4,000 idle
    // Socket 0 slots: shifts 10 * MAX_CONTRACTS_PER_LATE_UNDERLYING pure-NSE
    // contracts onto Socket 0, preserving exact MCX headroom on Sockets 1..4.
    let expected_headroom = 10 * MAX_CONTRACTS_PER_LATE_UNDERLYING;
    let effective = pool_room_with_mcx_headroom(20_000, 4_000, 20_000, 500, 10);
    assert_eq!(effective, 20_000 - expected_headroom);
    assert!(20_000 - effective <= 4_000);

    // Overflow cap clamp: when total_contracts = 23_500 and spot_spare = 4_000,
    // overflow must NEVER exceed spot_spare (min pool = 19_500, leaving 500
    // pool slots for late MCX instead of dropping contracts).
    let clamped = pool_room_with_mcx_headroom(20_000, 4_000, 23_500, 500, 10);
    assert_eq!(clamped, 19_500);
    assert_eq!(23_500 - clamped, 4_000);

    // RT1 #4 regression: already-priced MCX contracts (`mcx_contracts = 1_800`)
    // must NEVER be dropped when `pool_room - mcx_late_headroom < mcx_contracts`
    // (`2_000 - 10 * 102 = 980 < 1_800`) and `total_contracts - spot_spare < mcx_contracts`.
    let mcx_floor = pool_room_with_mcx_headroom(2_000, 4_000, 2_500, 1_800, 10);
    assert_eq!(
        mcx_floor, 1_800,
        "pool_room_with_mcx_headroom must keep >= mcx_contracts so priced MCX contracts are never dropped"
    );
    // And if `mcx_contracts > pool_room`, still capped cleanly at `pool_room`.
    assert_eq!(
        pool_room_with_mcx_headroom(2_000, 4_000, 6_000, 2_500, 10),
        2_000
    );

    // Extreme saturation: total_contracts >= pool_room + spot_spare never exceeds pool_room.
    assert_eq!(
        pool_room_with_mcx_headroom(20_000, 4_000, 25_000, 500, 10),
        20_000
    );
}

#[test]
fn test_place_late_contracts_in_order_prioritizes_mcx_and_spills_nse_to_spot() {
    let (live_tx, mut live_rx) = mpsc::channel::<LiveSubscriptionCommand>(8);
    let (spot_tx, mut spot_rx) = mpsc::channel::<LiveSubscriptionCommand>(8);
    let mut live = vec![(live_tx, 2usize)];
    let mut spot = (spot_tx, 5usize);
    let mut sent: HashSet<(u64, u8)> = HashSet::new();
    let mut pending: Vec<PendingTopUp> = Vec::new();

    // Offer NSE FIRST, MCX SECOND in the raw selection: stable partition must
    // still route MCX onto `live` (2 slots) and spill NSE onto `spot` (5 slots).
    let selection = vec![
        inst(101, ExchangeSegment::NseFno),
        inst(102, ExchangeSegment::NseFno),
        inst(201, ExchangeSegment::McxComm),
        inst(202, ExchangeSegment::McxComm),
    ];
    let at = LateAttempt {
        attempts: 1,
        budget: 100,
        unopened_room: 0,
        loss_word: 0,
    };
    let placed = place_late_contracts_in_order(
        &selection,
        &mut sent,
        &mut pending,
        &mut live,
        Some(&mut spot),
        &at,
        None,
        |_, _, _| 0,
    );
    assert_eq!(placed.placed.len(), 4);
    assert_eq!(placed.owed, 0);
    assert_eq!(live[0].1, 0, "live contract pool socket consumed by MCX");
    assert_eq!(
        spot.1, 3,
        "spot socket consumed only by the 2 NSE contracts"
    );

    let live_cmd = live_rx.try_recv().expect("live socket received MCX");
    match live_cmd {
        LiveSubscriptionCommand::Extend { more, .. } => {
            assert_eq!(more.len(), 2);
            assert!(more.iter().all(|i| i.segment == ExchangeSegment::McxComm));
        }
        other => panic!("unexpected live command: {other:?}"),
    }
    let spot_cmd = spot_rx.try_recv().expect("spot socket received NSE");
    match spot_cmd {
        LiveSubscriptionCommand::Extend { more, .. } => {
            assert_eq!(more.len(), 2);
            assert!(more.iter().all(|i| i.segment == ExchangeSegment::NseFno));
        }
        other => panic!("unexpected spot command: {other:?}"),
    }

    // Now test unplaced MCX when contract pool is full (0 room) and Socket 0
    // still has 100 free slots: MCX must stay unplaced (never spill onto Socket 0).
    let more_mcx = vec![
        inst(301, ExchangeSegment::McxComm),
        inst(302, ExchangeSegment::McxComm),
    ];
    let mut empty_live = vec![(live[0].0.clone(), 0usize)];
    let mut big_spot = (spot.0.clone(), 100usize);
    let mut sent2 = HashSet::new();
    let mut pending2 = Vec::new();
    let res = place_late_contracts_in_order(
        &more_mcx,
        &mut sent2,
        &mut pending2,
        &mut empty_live,
        Some(&mut big_spot),
        &at,
        None,
        |_, _, _| 0,
    );
    assert_eq!(res.placed.len(), 0);
    assert_eq!(res.owed, 2);
    assert_eq!(big_spot.1, 100, "Socket 0 must remain strictly NSE-only");
    assert!(spot_rx.try_recv().is_err());
}

#[test]
fn test_has_usable_free_slots_ignores_spot_socket_for_mcx_only_owed() {
    let (pool_tx, _pool_rx) = mpsc::channel::<LiveSubscriptionCommand>(4);
    let (spot_tx, _spot_rx) = mpsc::channel::<LiveSubscriptionCommand>(4);
    let mcx_only = vec![inst(501, ExchangeSegment::McxComm)];
    let mixed = vec![
        inst(501, ExchangeSegment::McxComm),
        inst(601, ExchangeSegment::NseFno),
    ];
    let sent = HashSet::new();
    let spot_slot = (spot_tx.clone(), 1_000usize);

    // Pool full (`main_feed_connections_used = 5`, live room = 0), Socket 0 unused with 1,000 spare.
    let live_full = vec![(pool_tx.clone(), 0usize)];
    assert!(
        !has_usable_free_slots(&mcx_only, &sent, &live_full, Some(&spot_slot), false, 5),
        "MCX-only owed must not count NSE-only Socket 0 spare room"
    );
    assert!(
        has_usable_free_slots(&mixed, &sent, &live_full, Some(&spot_slot), false, 5),
        "mixed owed with an NSE contract may use Socket 0 spare room"
    );

    // Same check after Socket 0 overflow pushed Socket 0's leftover room into `live_topups`.
    let live_with_used_spot = vec![(pool_tx.clone(), 0usize), (spot_tx.clone(), 800usize)];
    assert!(
        !has_usable_free_slots(
            &mcx_only,
            &sent,
            &live_with_used_spot,
            Some(&spot_slot),
            true,
            5
        ),
        "used Socket 0 inside live_topups must still not count for MCX-only owed"
    );
    assert!(
        has_usable_free_slots(
            &mixed,
            &sent,
            &live_with_used_spot,
            Some(&spot_slot),
            true,
            5
        ),
        "used Socket 0 inside live_topups counts when non-MCX contract is owed"
    );

    // When a real contract-pool socket has room, MCX-only owed sees free slots.
    let live_with_pool_room = vec![(pool_tx, 10usize)];
    assert!(has_usable_free_slots(
        &mcx_only,
        &sent,
        &live_with_pool_room,
        Some(&spot_slot),
        false,
        5
    ));
}

#[test]
fn test_should_chase_mcx_decoupled_from_nse_cutoff() {
    let mcx_summer_close = 23 * 3_600 + 30 * 60; // 23:30 IST
    // Past NSE 09:30 cutoff (10:00, 14:00, 19:00, 23:00 IST): still chases MCX!
    assert!(should_chase_mcx(2, 10 * 3_600, mcx_summer_close));
    assert!(should_chase_mcx(1, 14 * 3_600, mcx_summer_close));
    assert!(should_chase_mcx(1, 19 * 3_600, mcx_summer_close));
    assert!(should_chase_mcx(1, 23 * 3_600, mcx_summer_close));
    // Zero missing commodity underlyings -> false.
    assert!(!should_chase_mcx(0, 19 * 3_600, mcx_summer_close));
    // At/past last attempt before MCX close (23:29:50 + 60s poll >= 23:30:00) -> false.
    assert!(!should_chase_mcx(
        1,
        mcx_summer_close - 10,
        mcx_summer_close
    ));
    assert!(!should_chase_mcx(1, mcx_summer_close, mcx_summer_close));
}

#[test]
fn test_should_skip_nse_depth_after_close_evening_and_special() {
    let nse_hard_stop = 15 * 3_600 + 45 * 60;
    assert!(!should_skip_nse_depth_after_close(nse_hard_stop - 1, false));
    assert!(should_skip_nse_depth_after_close(nse_hard_stop, false));
    assert!(should_skip_nse_depth_after_close(20 * 3_600, false));
    // Special session (Muhurat evening) never skips depth via NSE regular close.
    assert!(!should_skip_nse_depth_after_close(
        18 * 3_600 + 30 * 60,
        true
    ));
}

// ---------------------------------------------------------------------------
// Group 2 (C2 + H1 + M1 + local /metrics + partition_point): dhan_contract_universe
// ---------------------------------------------------------------------------

#[test]
fn test_select_contract_universe_with_nse_reserve_evening_unblocks_mcx() {
    const TODAY: u32 = 20_260_820;
    let mut rows = Vec::new();
    // 10 unpriced NSE stocks with 4 strikes (8 legs) each -> reserve = 80 slots.
    let mut next_id = 1_000u64;
    for s in 0..10 {
        let sym = format!("STOCK{s}");
        for strike in [10_000i64, 10_500, 11_000, 11_500] {
            for leg in [UniverseOptionLeg::Call, UniverseOptionLeg::Put] {
                rows.push(master_row(
                    next_id,
                    InstrumentClass::StockOption,
                    "NSE",
                    "D",
                    &sym,
                    20_260_827,
                    strike,
                    leg,
                ));
                next_id += 1;
            }
        }
    }
    // 1 MCX GOLD FUTCOM + 4 strikes (8 legs) of GOLD OPTFUT.
    rows.push(master_row(
        80_001,
        InstrumentClass::CommodityFuture,
        "MCX",
        "M",
        "GOLD",
        20_260_905,
        0,
        UniverseOptionLeg::None,
    ));
    for strike in [7_000_000i64, 7_100_000, 7_200_000, 7_300_000] {
        for leg in [UniverseOptionLeg::Call, UniverseOptionLeg::Put] {
            rows.push(master_row(
                next_id,
                InstrumentClass::CommodityOption,
                "MCX",
                "M",
                "GOLD",
                20_260_826,
                strike,
                leg,
            ));
            next_id += 1;
        }
    }
    let mut spots = HashMap::new();
    spots.insert("GOLD".to_string(), 7_150_000);

    // Capacity = 50: 1 FUTCOM leaves 49 slots < 80 NSE reserve.
    // During NSE hours (`reserve_unpriced_nse = true`), MCX options get starved (`no_room`).
    let daytime = select_contract_universe(&rows, &spots, TODAY, 50);
    assert_eq!(daytime.commodity_futures, 1);
    assert_eq!(daytime.commodity_options, 0);
    assert_eq!(daytime.commodity_atm_window_reason, "no_room");

    // On an evening restart after 15:45 IST (`reserve_unpriced_nse = false`),
    // unpriced NSE stock reserve is 0 -> all 8 GOLD OPTFUT legs attach cleanly!
    let evening = select_contract_universe_with_nse_reserve(&rows, &spots, TODAY, 50, false);
    assert_eq!(evening.commodity_futures, 1);
    assert_eq!(evening.commodity_options, 8);
    assert_eq!(evening.commodity_atm_window_reason, "applied");
}

#[test]
fn test_mcx_live_futcom_expiries_and_mcx_paired_futcom_id_expiry_pairing() {
    // Today = 2026-04-02. GOLD April FUTCOM (20260405) is still live, while
    // GOLD's current live OPTFUT is May (20260526), which settles into the June
    // FUTCOM (20260605) — NOT the expiring April FUTCOM!
    let today = 20_260_402;
    let rows = vec![
        contract_row(
            1001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_405,
            0,
            "",
            "GOLD",
            100,
        ),
        contract_row(
            1002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_605,
            0,
            "",
            "GOLD",
            100,
        ),
        contract_row(
            1003,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_805,
            0,
            "",
            "GOLD",
            100,
        ),
        // Real 4-leg May GOLD OPTFUT chain (20260526).
        contract_row(
            2001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_526,
            7_000_000,
            "CE",
            "GOLD",
            100,
        ),
        contract_row(
            2002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_526,
            7_000_000,
            "PE",
            "GOLD",
            100,
        ),
        contract_row(
            2003,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_526,
            7_100_000,
            "CE",
            "GOLD",
            100,
        ),
        contract_row(
            2004,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_526,
            7_100_000,
            "PE",
            "GOLD",
            100,
        ),
        // FUTCOM-only underlying (no OPTFUT): falls back to earliest live FUTCOM.
        contract_row(
            3001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_430,
            0,
            "",
            "ALUMINIUM",
            5000,
        ),
        contract_row(
            3002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_531,
            0,
            "",
            "ALUMINIUM",
            5000,
        ),
    ];

    let paired = mcx_front_month_futcom_ids(&rows, today);
    assert_eq!(
        paired.get("GOLD").copied(),
        Some(1002),
        "GOLD May OPTFUT (20260526) must pair with June FUTCOM (20260605), not expiring April (20260405)"
    );
    assert_eq!(
        paired.get("ALUMINIUM").copied(),
        Some(3001),
        "FUTCOM-only underlying falls back to earliest live FUTCOM"
    );

    // Direct boundary tests on `mcx_paired_futcom_id`.
    let futcoms = [(20_260_405, 1001), (20_260_605, 1002), (20_260_805, 1003)];
    assert_eq!(mcx_paired_futcom_id(&futcoms, Some(20_260_405)), Some(1001));
    assert_eq!(mcx_paired_futcom_id(&futcoms, Some(20_260_526)), Some(1002));
    assert_eq!(mcx_paired_futcom_id(&futcoms, Some(20_260_925)), Some(1001));
    assert_eq!(mcx_paired_futcom_id(&futcoms, None), Some(1001));
    assert_eq!(mcx_paired_futcom_id(&[], Some(20_260_526)), None);
}

#[test]
fn test_option_trimming_dedup_before_listed_expiries_and_ladder_window_fit() {
    const TODAY: u32 = 20_260_820;
    let mut rows = vec![
        // Earlier expiry with 3 unique IDs + 1 duplicate ID: must be rejected as a
        // <4-leg stub by deduplicated `listed_expiries`, advancing to 20260924!
        master_row(
            1,
            InstrumentClass::StockOption,
            "NSE",
            "D",
            "  RELIANCE  ",
            20_260_827,
            100_000,
            UniverseOptionLeg::Call,
        ),
        master_row(
            2,
            InstrumentClass::StockOption,
            "NSE",
            "D",
            "  RELIANCE  ",
            20_260_827,
            100_000,
            UniverseOptionLeg::Put,
        ),
        master_row(
            3,
            InstrumentClass::StockOption,
            "NSE",
            "D",
            "  RELIANCE  ",
            20_260_827,
            101_000,
            UniverseOptionLeg::Call,
        ),
        master_row(
            1,
            InstrumentClass::StockOption,
            "NSE",
            "D",
            "  RELIANCE  ",
            20_260_827,
            101_000,
            UniverseOptionLeg::Put,
        ),
    ];
    // Real expiry (20260924) with 6 strikes (12 unique legs) + 4 duplicate rows.
    let mut next_id = 100u64;
    for k in 0..6 {
        let strike = 100_000 + k * 1_000;
        rows.push(master_row(
            next_id,
            InstrumentClass::StockOption,
            "NSE",
            "D",
            " RELIANCE ",
            20_260_924,
            strike,
            UniverseOptionLeg::Call,
        ));
        rows.push(master_row(
            next_id + 1,
            InstrumentClass::StockOption,
            "NSE",
            "D",
            " RELIANCE ",
            20_260_924,
            strike,
            UniverseOptionLeg::Put,
        ));
        next_id += 2;
    }
    // Add 4 duplicate rows of id 100 so naive counting would think there are 16 legs.
    for _ in 0..4 {
        rows.push(master_row(
            100,
            InstrumentClass::StockOption,
            "NSE",
            "D",
            " RELIANCE ",
            20_260_924,
            100_000,
            UniverseOptionLeg::Call,
        ));
    }
    let mut spots = HashMap::new();
    spots.insert("RELIANCE".to_string(), 102_000);

    // Capacity = 12: fits all 12 unique legs at full window 25 ONLY because
    // build_ladder_for_expiry deduplicated the 4 duplicate rows before sizing!
    let sel = select_contract_universe(&rows, &spots, TODAY, 12);
    assert_eq!(sel.stock_options, 12);
    assert_eq!(sel.deduped, 4);
    assert_eq!(sel.atm_window_used, STOCK_OPTION_ATM_STRIKES_EACH_SIDE);
    assert_eq!(sel.atm_window_reason, "applied");

    // Tight capacity = 6 (3 strikes * 2 legs -> ATM ± 1 = window 1).
    let shrunk = select_contract_universe(&rows, &spots, TODAY, 6);
    assert_eq!(shrunk.atm_window_used, 1);
    assert_eq!(shrunk.stock_options, 6);

    // Capacity = 2 (ATM strike only -> window 0).
    let atm_only = select_contract_universe(&rows, &spots, TODAY, 2);
    assert_eq!(atm_only.atm_window_used, 0);
    assert_eq!(atm_only.stock_options, 2);

    // Capacity = 1 (not even ATM fits -> None / no_room).
    let no_room = select_contract_universe(&rows, &spots, TODAY, 1);
    assert_eq!(no_room.atm_window_reason, "no_room");
    assert_eq!(no_room.stock_options, 0);
}

#[test]
fn test_record_contract_spot_coverage_emits_mcx_local_gauges() {
    let rows = vec![
        master_row(
            80_001,
            InstrumentClass::CommodityFuture,
            "MCX",
            "M",
            "GOLD",
            20_260_905,
            0,
            UniverseOptionLeg::None,
        ),
        master_row(
            81_001,
            InstrumentClass::CommodityOption,
            "MCX",
            "M",
            "GOLD",
            20_260_826,
            7_000_000,
            UniverseOptionLeg::Call,
        ),
        master_row(
            81_002,
            InstrumentClass::CommodityOption,
            "MCX",
            "M",
            "GOLD",
            20_260_826,
            7_000_000,
            UniverseOptionLeg::Put,
        ),
        master_row(
            81_003,
            InstrumentClass::CommodityOption,
            "MCX",
            "M",
            "GOLD",
            20_260_826,
            7_100_000,
            UniverseOptionLeg::Call,
        ),
        master_row(
            81_004,
            InstrumentClass::CommodityOption,
            "MCX",
            "M",
            "GOLD",
            20_260_826,
            7_100_000,
            UniverseOptionLeg::Put,
        ),
        master_row(
            82_001,
            InstrumentClass::CommodityOption,
            "MCX",
            "M",
            "SILVER",
            20_260_826,
            9_000_000,
            UniverseOptionLeg::Call,
        ),
        master_row(
            82_002,
            InstrumentClass::CommodityOption,
            "MCX",
            "M",
            "SILVER",
            20_260_826,
            9_000_000,
            UniverseOptionLeg::Put,
        ),
        master_row(
            82_003,
            InstrumentClass::CommodityOption,
            "MCX",
            "M",
            "SILVER",
            20_260_826,
            9_100_000,
            UniverseOptionLeg::Call,
        ),
        master_row(
            82_004,
            InstrumentClass::CommodityOption,
            "MCX",
            "M",
            "SILVER",
            20_260_826,
            9_100_000,
            UniverseOptionLeg::Put,
        ),
    ];
    let mut spots = HashMap::new();
    spots.insert("GOLD".to_string(), 7_050_000);
    let sel = select_contract_universe(&rows, &spots, 20_260_820, 100);
    assert_eq!(sel.commodity_futures, 1);
    assert_eq!(sel.commodity_options, 4);
    assert_eq!(sel.commodity_underlyings_without_spot, 1);
    record_contract_spot_coverage(&sel);
}

// ---------------------------------------------------------------------------
// Group 3 (H1): Non-blocking SubscribeReconcile + 15:31 IST SilencePager fix
// ---------------------------------------------------------------------------

#[test]
fn test_try_begin_chunked_at_and_try_chunk_never_block_when_contended() {
    let (book, _rx) = SubscribeReconcile::new(false);
    let (tx, _sock_rx) = mpsc::channel::<LiveSubscriptionCommand>(4);
    book.record_subscribed(&tx, &[inst(1, ExchangeSegment::NseFno)]);

    // Hold the mutex via `sweep()` on the SAME thread: any blocking call would
    // deadlock immediately. Every `try_*` call must return WouldBlock/None/false.
    let sweep = book.sweep();
    assert_eq!(book.try_begin_chunked_at(Instant::now()), None);
    assert!(matches!(book.try_chunk(), TryChunk::WouldBlock));
    assert_eq!(book.try_finish_chunked_at(10 * 3_600, 20_594), None);
    assert!(!book.try_abandon_chunked());
    drop(sweep);

    // Once released, non-blocking lifecycle runs end-to-end cleanly.
    assert_eq!(book.try_begin_chunked_at(Instant::now()), Some(true));
    assert_eq!(book.try_begin_chunked_at(Instant::now()), Some(false));
    {
        let chunk = book.try_chunk();
        assert!(matches!(chunk, TryChunk::Ready(_)));
    }
    let summary = book.try_finish_chunked_at(10 * 3_600, 20_594);
    assert!(summary.is_some());
    assert!(matches!(book.try_chunk(), TryChunk::NoPending));
    assert!(book.try_abandon_chunked());
}

#[test]
fn test_try_chunk_returns_would_block_under_contention() {
    let (book, _rx) = SubscribeReconcile::new(false);
    assert_eq!(book.try_begin_chunked_at(Instant::now()), Some(true));
    let held_chunk = match book.try_chunk() {
        TryChunk::Ready(c) => c,
        other => panic!("expected Ready, got {other:?}"),
    };
    // While chunk guard holds the mutex, a second try_chunk returns WouldBlock.
    assert!(matches!(book.try_chunk(), TryChunk::WouldBlock));
    drop(held_chunk);
    // Dropping the chunk restores pending so the next try_chunk succeeds.
    assert!(matches!(book.try_chunk(), TryChunk::Ready(_)));
}

#[test]
fn test_try_finish_chunked_at_returns_none_under_contention_and_finishes_later() {
    let (book, _rx) = SubscribeReconcile::new(false);
    assert_eq!(book.try_begin_chunked_at(Instant::now()), Some(true));
    let held_chunk = match book.try_chunk() {
        TryChunk::Ready(c) => c,
        other => panic!("expected Ready, got {other:?}"),
    };
    assert_eq!(book.try_finish_chunked_at(11 * 3_600, 20_594), None);
    drop(held_chunk);
    // Pending sweep remained intact across WouldBlock and finishes now.
    assert!(book.try_finish_chunked_at(11 * 3_600, 20_594).is_some());
}

#[test]
fn test_try_abandon_chunked_non_blocking_and_assignments_if_moved_cached() {
    let (book, _rx) = SubscribeReconcile::new(false);
    let (tx, sock_rx) = mpsc::channel::<LiveSubscriptionCommand>(4);
    book.record_subscribed(
        &tx,
        &[
            inst(10, ExchangeSegment::NseFno),
            inst(20, ExchangeSegment::McxComm),
        ],
    );
    book.note_wire_slot(&tx, 2);

    // First read builds and caches Arc<[SocketAssignment]>.
    let (ep1, a1) = book.assignments_if_moved(None).expect("first snapshot");
    assert_eq!(a1.len(), 2);
    // Same epoch -> lock-free None.
    assert!(book.assignments_if_moved(Some(ep1)).is_none());
    // Re-reading with None returns the exact same cached Arc lock-free!
    let (ep2, a2) = book.assignments_if_moved(None).expect("cached snapshot");
    assert_eq!(ep1, ep2);
    assert!(Arc::ptr_eq(&a1, &a2));

    // Closing the socket invalidates the cache without needing an epoch bump.
    drop(sock_rx);
    let (_, a3) = book
        .assignments_if_moved(None)
        .expect("rebuilt after close");
    assert_eq!(a3.len(), 0);

    assert_eq!(book.try_begin_chunked_at(Instant::now()), Some(true));
    assert!(book.try_abandon_chunked());
    assert!(matches!(book.try_chunk(), TryChunk::NoPending));
}

#[test]
fn test_silence_pager_judge_eliminates_1531_false_risk_gap_03_page() {
    let day1 = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer weekday");
    let day2 = NaiveDate::from_ymd_opt(2026, 7, 16).expect("next weekday");
    let make_done = |date_ist: NaiveDate,
                     gate_secs: u64,
                     now_secs: u64,
                     silent: u64,
                     never: u64,
                     tracked: u64,
                     mcx_silent: u64,
                     mcx_never: u64,
                     mcx_tracked: u64| SilenceDone {
        silent,
        never,
        named: 0,
        worst: [SilentInstrument::EMPTY; WORST_SILENT_NAMED],
        now_millis: now_secs * 1_000,
        gate_secs,
        page_allowed_today: true,
        tracked,
        mcx_silent,
        mcx_never,
        mcx_named: 0,
        mcx_worst: [SilentInstrument::EMPTY; WORST_SILENT_NAMED],
        mcx_tracked,
        date_ist,
    };

    let mut pager = SilencePager::default();
    let base_secs = 1_784_000_000u64;

    // 1. Regular session (10:00 IST): 5 never-ticked (2 of them MCX) pages ONCE.
    let reg = make_done(day1, 10 * 3_600, base_secs, 5, 5, 1_000, 2, 2, 100);
    assert_eq!(pager.judge(&reg), PagerAction::Counting);
    assert_eq!(pager.judge(&reg), PagerAction::Paged);

    // 2. Flip across 15:30 IST into MCX-only evening (15:30:30 and 15:31:00 IST)
    //    with the same 2 never-ticked far-OTM MCX contracts: MUST NOT false-page!
    let eve1 = make_done(
        day1,
        15 * 3_600 + 30 * 60 + 30,
        base_secs + 19_830,
        1_000,
        5,
        1_000,
        2,
        2,
        100,
    );
    let eve2 = make_done(
        day1,
        15 * 3_600 + 31 * 60,
        base_secs + 19_860,
        1_000,
        5,
        1_000,
        2,
        2,
        100,
    );
    assert_eq!(pager.judge(&eve1), PagerAction::Cleared);
    assert_eq!(pager.judge(&eve2), PagerAction::Cleared);

    // 3. Additional never-ticked MCX contracts at 16:00 IST log growth, do NOT page.
    let eve_grew = make_done(
        day1,
        16 * 3_600,
        base_secs + 21_600,
        1_000,
        7,
        1_000,
        4,
        4,
        100,
    );
    assert_eq!(pager.judge(&eve_grew), PagerAction::Cleared);

    // 4. Genuine evening went-quiet outage (20 silent, 4 never -> 16 went-quiet >= floor)
    //    past the 1800s cooldown STILL PAGES cleanly!
    let eve_outage = make_done(
        day1,
        18 * 3_600,
        base_secs + 28_800,
        1_000,
        7,
        1_000,
        20,
        4,
        100,
    );
    assert_eq!(pager.judge(&eve_outage), PagerAction::Counting);
    assert_eq!(pager.judge(&eve_outage), PagerAction::Paged);

    // 5. IST day roll resets latches so a genuine never-ticked failure on day2 pages.
    let day2_eve = make_done(
        day2,
        16 * 3_600,
        base_secs + 108_000,
        10,
        2,
        1_000,
        2,
        2,
        100,
    );
    assert_eq!(pager.judge(&day2_eve), PagerAction::Counting);
    assert_eq!(pager.judge(&day2_eve), PagerAction::Paged);

    // 6. Morning MCX-only page (09:05) -> 09:16 regular hours:
    //    MCX-only never-ticked does NOT double-page, while NSE never-ticked DOES page.
    let mut morning_pager = SilencePager::default();
    let mcx_morn = make_done(day1, 9 * 3_600 + 5 * 60, base_secs, 3, 3, 1_000, 3, 3, 100);
    assert_eq!(morning_pager.judge(&mcx_morn), PagerAction::Counting);
    assert_eq!(morning_pager.judge(&mcx_morn), PagerAction::Paged);
    let reg_only_mcx_never = make_done(
        day1,
        9 * 3_600 + 16 * 60,
        base_secs + 2_500,
        3,
        3,
        1_000,
        3,
        3,
        100,
    );
    assert_eq!(
        morning_pager.judge(&reg_only_mcx_never),
        PagerAction::Cleared
    );
    let reg_nse_never = make_done(
        day1,
        9 * 3_600 + 17 * 60,
        base_secs + 2_560,
        50,
        50,
        1_000,
        3,
        3,
        100,
    );
    assert_eq!(morning_pager.judge(&reg_nse_never), PagerAction::Counting);
    assert_eq!(morning_pager.judge(&reg_nse_never), PagerAction::Paged);

    // 7. OutOfSession (03:00 IST) clears latches completely.
    let mut clean_pager = SilencePager::default();
    let ok = make_done(day1, 10 * 3_600, base_secs, 0, 0, 1_000, 0, 0, 100);
    assert_eq!(clean_pager.judge(&ok), PagerAction::Cleared);
    let night = make_done(day1, 3 * 3_600, base_secs, 0, 0, 1_000, 0, 0, 100);
    assert_eq!(clean_pager.judge(&night), PagerAction::OutOfSession);
    assert_eq!(clean_pager, SilencePager::default());
}

#[test]
fn test_mcx_quiet_cap_millis_honors_muhurat_special_window() {
    let muhurat_day = NaiveDate::from_ymd_opt(2026, 11, 8).expect("muhurat date");
    let special = Some((18 * 3_600, 19 * 3_600 + 15 * 60));
    // Inside Muhurat (18:20 IST on a non-trading holiday): cap = 20 minutes (NOT None and NOT 9h20m).
    assert_eq!(
        mcx_quiet_cap_millis(18 * 3_600 + 20 * 60, muhurat_day, false, special),
        Some(20 * 60 * 1_000)
    );
    // Outside Muhurat on non-trading holiday -> None.
    assert_eq!(
        mcx_quiet_cap_millis(17 * 3_600, muhurat_day, false, None),
        None
    );
    // Regular summer trading day at 17:00 IST -> 8 hours since 09:00 MCX open.
    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer weekday");
    assert_eq!(
        mcx_quiet_cap_millis(17 * 3_600, summer, true, None),
        Some(8 * 3_600 * 1_000)
    );
}

// ---------------------------------------------------------------------------
// Group 4 (C1 App): Muhurat close_seal, mid_session_exit, and feed_time_page
// ---------------------------------------------------------------------------

#[test]
fn test_close_seal_cutoff_for_segment_honors_muhurat_special_sessions_for_mcx() {
    install_test_calendar();

    // 1. Weekend Muhurat-only plan (2026-11-08, no regular_nse session, window 18:00..19:15):
    //    MCX seals 245s after Muhurat end (19:19:05), NOT at 23:34:05!
    let muhurat_day = ist_day_of(2026, 11, 8);
    let plan = ClosePlan::build(muhurat_day, false, Some((18 * 3_600, 19 * 3_600 + 15 * 60)));
    let wm = u32::try_from(ist_secs(2026, 11, 8, 18, 55, 0)).expect("u32");
    let mid_muhurat = u32::try_from(ist_secs(2026, 11, 8, 19, 10, 0)).expect("u32");
    let before_seal = u32::try_from(ist_secs(2026, 11, 8, 19, 19, 4)).expect("u32");
    let at_seal = u32::try_from(ist_secs(2026, 11, 8, 19, 19, 5)).expect("u32");
    assert_eq!(
        plan.cutoff_for_segment(mid_muhurat, wm, EXCHANGE_SEGMENT_MCX_COMM),
        0
    );
    assert_eq!(
        plan.cutoff_for_segment(before_seal, wm, EXCHANGE_SEGMENT_MCX_COMM),
        0
    );
    assert!(
        plan.cutoff_for_segment(at_seal, wm, EXCHANGE_SEGMENT_MCX_COMM) > 0,
        "weekend Muhurat MCX bars must seal at 19:19:05"
    );

    // 1b. RT1 #2 regression: dual-session regular trading weekday containing BOTH
    //     regular_nse (09:00..15:45) AND evening Muhurat (18:00..19:15) MUST keep
    //     MCX continuous through 23:34:05 (summer) / 23:59:05 (winter), returning 0 at 19:20!
    let summer_day = ist_day_of(2026, 7, 15);
    let summer_dual = ClosePlan::build(summer_day, true, Some((18 * 3_600, 19 * 3_600 + 15 * 60)));
    let s_wm = u32::try_from(ist_secs(2026, 7, 15, 18, 55, 0)).expect("u32");
    assert_eq!(
        summer_dual.cutoff_for_segment(
            u32::try_from(ist_secs(2026, 7, 15, 19, 20, 0)).expect("u32"),
            s_wm,
            EXCHANGE_SEGMENT_MCX_COMM
        ),
        0,
        "dual-session summer weekday must NOT force-seal MCX at 19:20"
    );
    assert!(
        summer_dual.cutoff_for_segment(
            u32::try_from(ist_secs(2026, 7, 15, 23, 34, 5)).expect("u32"),
            s_wm,
            EXCHANGE_SEGMENT_MCX_COMM
        ) > 0,
        "dual-session summer weekday seals MCX at 23:34:05"
    );

    let winter_day = ist_day_of(2026, 12, 16);
    let winter_dual = ClosePlan::build(winter_day, true, Some((18 * 3_600, 19 * 3_600 + 15 * 60)));
    let w_wm = u32::try_from(ist_secs(2026, 12, 16, 18, 55, 0)).expect("u32");
    assert_eq!(
        winter_dual.cutoff_for_segment(
            u32::try_from(ist_secs(2026, 12, 16, 19, 20, 0)).expect("u32"),
            w_wm,
            EXCHANGE_SEGMENT_MCX_COMM
        ),
        0,
        "dual-session winter weekday must NOT force-seal MCX at 19:20"
    );
    assert_eq!(
        winter_dual.cutoff_for_segment(
            u32::try_from(ist_secs(2026, 12, 16, 23, 34, 5)).expect("u32"),
            w_wm,
            EXCHANGE_SEGMENT_MCX_COMM
        ),
        0,
        "dual-session winter weekday must NOT seal MCX at summer 23:34:05"
    );
    assert!(
        winter_dual.cutoff_for_segment(
            u32::try_from(ist_secs(2026, 12, 16, 23, 59, 5)).expect("u32"),
            w_wm,
            EXCHANGE_SEGMENT_MCX_COMM
        ) > 0,
        "dual-session winter weekday seals MCX at 23:59:05"
    );

    // 2. Direct `mcx_close_seal_cutoff` checks `own_session_on_ist_day` first
    //    (daytime Muhurat 2026-11-29 14:05..15:40).
    let daytime_muhurat_day = ist_day_of(2026, 11, 29);
    let wm_day = u32::try_from(ist_secs(2026, 11, 29, 15, 0, 0)).expect("u32");
    let after_day_muhurat = u32::try_from(ist_secs(2026, 11, 29, 15, 45, 0)).expect("u32");
    assert!(
        mcx_close_seal_cutoff(after_day_muhurat, wm_day, daytime_muhurat_day) > 0,
        "daytime Muhurat MCX bars must seal via own_session_on_ist_day"
    );

    // 3. Regular summer trading day (2026-07-15): MCX must NOT seal at 15:49:05,
    //    seals only at 23:34:05 IST.
    let reg_day = ist_day_of(2026, 7, 15);
    let reg_plan = ClosePlan::build(reg_day, true, None);
    let wm_reg = u32::try_from(ist_secs(2026, 7, 15, 15, 20, 0)).expect("u32");
    let at_nse_close = u32::try_from(ist_secs(2026, 7, 15, 15, 49, 5)).expect("u32");
    let at_mcx_close = u32::try_from(ist_secs(2026, 7, 15, 23, 34, 5)).expect("u32");
    assert_eq!(
        reg_plan.cutoff_for_segment(at_nse_close, wm_reg, EXCHANGE_SEGMENT_MCX_COMM),
        0
    );
    assert!(reg_plan.cutoff_for_segment(at_mcx_close, wm_reg, EXCHANGE_SEGMENT_MCX_COMM) > 0);
}

#[test]
fn test_mid_session_exit_for_segment_honors_muhurat_vs_regular_mcx() {
    install_test_calendar();

    // 1. Evening Muhurat (2026-11-08, 18:00..19:00 -> own_session 17:45..19:15):
    //    18:30 IST is mid-session (true), 19:45 IST scheduled stop force-seals (false)!
    assert!(is_mid_session_exit_for_segment_at(
        ist_secs(2026, 11, 8, 18, 30, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(
        !is_mid_session_exit_for_segment_at(
            ist_secs(2026, 11, 8, 19, 45, 0),
            EXCHANGE_SEGMENT_MCX_COMM
        ),
        "scheduled post-Muhurat stop must force-seal MCX bars, not discard them"
    );

    // 2. Unpublished-time Muhurat holiday (2025-10-21, default 18:00..19:30):
    assert!(is_mid_session_exit_for_segment_at(
        ist_secs(2025, 10, 21, 18, 45, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(!is_mid_session_exit_for_segment_at(
        ist_secs(2025, 10, 21, 19, 45, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));

    // 3. Regular summer weekday (2026-07-15): 16:30 is mid-session, 23:35 force-seals.
    assert!(is_mid_session_exit_for_segment_at(
        ist_secs(2026, 7, 15, 16, 30, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(!is_mid_session_exit_for_segment_at(
        ist_secs(2026, 7, 15, 23, 35, 0),
        EXCHANGE_SEGMENT_MCX_COMM
    ));
}

#[test]
fn test_feed_time_gates_keeps_no_candles_active_through_mcx_close() {
    let summer = Some(NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer"));
    let winter = Some(NaiveDate::from_ymd_opt(2026, 12, 15).expect("winter"));

    // 18:00 IST with MCX tracked: Cause A off, Cause B on!
    assert_eq!(
        feed_time_gates(summer, 18 * 3_600, None, true, true),
        (false, true)
    );
    // 18:00 IST without MCX tracked: both off.
    assert_eq!(
        feed_time_gates(summer, 18 * 3_600, None, true, false),
        (false, false)
    );
    // 23:35 IST summer (past 23:30 close): both off; winter (before 23:55 close): Cause B on!
    assert_eq!(
        feed_time_gates(summer, 23 * 3_600 + 35 * 60, None, true, true),
        (false, false)
    );
    assert_eq!(
        feed_time_gates(winter, 23 * 3_600 + 35 * 60, None, true, true),
        (false, true)
    );
    // 10:00 IST regular NSE session: both on.
    assert_eq!(
        feed_time_gates(summer, 10 * 3_600, None, true, true),
        (true, true)
    );
}

#[test]
fn test_scan_with_gates_fires_no_candles_in_mcx_evening_without_cause_a() {
    let mut ep = FeedTimeEpisode::new(20_594, [false, false]);
    let mut fired_b = false;
    let mut fired_a = false;
    // 20 consecutive evening scans with frames arriving, zero seals, and 100% bad index ticks:
    // Cause B (`NoCandles`) MUST fire; Cause A (`PricesOutsideSession`) MUST NOT fire.
    for i in 1u64..=25 {
        let out = ep.scan_with_gates(
            20_594,
            false,
            true,
            [false, false],
            (i * 50, i * 50, i * 100, 0),
        );
        if out[0] == Some(Cause::PricesOutsideSession) {
            fired_a = true;
        }
        if out[1] == Some(Cause::NoCandles) {
            fired_b = true;
        }
    }
    assert!(!fired_a, "Cause A must remain gated to NSE hours");
    assert!(
        fired_b,
        "Cause B must fire during MCX evening when candles stop sealing"
    );
}

// ---------------------------------------------------------------------------
// Group 5 (H2, H3, M1, M2): O(1) option_chain, contract_facts, prev_close_store, frame_ring_spin
// ---------------------------------------------------------------------------

#[test]
fn test_get_or_load_with_caches_by_stamp_and_backs_off_when_absent() {
    let cache = McxContractsCache::default();
    let day = NaiveDate::from_ymd_opt(2026, 4, 2).expect("day");
    let next_day = NaiveDate::from_ymd_opt(2026, 4, 3).expect("next day");
    let t0 = Instant::now();
    let stats = AtomicUsize::new(0);
    let reads = AtomicUsize::new(0);

    // 1. Artifact absent at t0 -> 1 stat, then suppressed for MCX_ABSENT_BACKOFF_SECS.
    assert!(
        cache
            .get_or_load_with(
                day,
                t0,
                || {
                    stats.fetch_add(1, Ordering::Relaxed);
                    None
                },
                || {
                    reads.fetch_add(1, Ordering::Relaxed);
                    None
                },
            )
            .is_none()
    );
    assert_eq!(stats.load(Ordering::Relaxed), 1);

    // 100 ms passes inside the backoff window perform ZERO disk stats!
    for ms in [100u64, 500, 5_000, 14_900] {
        assert!(
            cache
                .get_or_load_with(
                    day,
                    t0 + Duration::from_millis(ms),
                    || {
                        stats.fetch_add(1, Ordering::Relaxed);
                        None
                    },
                    || {
                        reads.fetch_add(1, Ordering::Relaxed);
                        None
                    },
                )
                .is_none()
        );
    }
    assert_eq!(
        stats.load(Ordering::Relaxed),
        1,
        "absent backoff must prevent 100ms stat storm"
    );

    // 2. After backoff expires, artifact lands and builds ONCE.
    let sample_rows = Arc::new(vec![
        contract_row(
            1002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_605,
            0,
            "",
            "GOLD",
            100,
        ),
        contract_row(
            2001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_526,
            7_000_000,
            "CE",
            "GOLD",
            100,
        ),
    ]);
    let t1 = t0 + Duration::from_secs(MCX_ABSENT_BACKOFF_SECS);
    let first = cache
        .get_or_load_with(
            day,
            t1,
            || {
                stats.fetch_add(1, Ordering::Relaxed);
                Some((1024, 1_000_000))
            },
            || {
                reads.fetch_add(1, Ordering::Relaxed);
                Some(Arc::clone(&sample_rows))
            },
        )
        .expect("loaded");
    assert_eq!(reads.load(Ordering::Relaxed), 1);

    // 3. Same (day, stamp) returns Arc::ptr_eq cached table with ZERO rebuild!
    let second = cache
        .get_or_load_with(
            day,
            t1 + Duration::from_secs(1),
            || {
                stats.fetch_add(1, Ordering::Relaxed);
                Some((1024, 1_000_000))
            },
            || {
                reads.fetch_add(1, Ordering::Relaxed);
                Some(Arc::clone(&sample_rows))
            },
        )
        .expect("cache hit");
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(reads.load(Ordering::Relaxed), 1);

    // 4. Changed stamp rebuilds cleanly.
    let third = cache
        .get_or_load_with(
            day,
            t1 + Duration::from_secs(2),
            || Some((2048, 2_000_000)),
            || {
                reads.fetch_add(1, Ordering::Relaxed);
                Some(Arc::clone(&sample_rows))
            },
        )
        .expect("rebuilt");
    assert!(!Arc::ptr_eq(&first, &third));
    assert_eq!(reads.load(Ordering::Relaxed), 2);

    // 5. Day roll bypasses prior day's cache immediately.
    let next = cache
        .get_or_load_with(
            next_day,
            t1 + Duration::from_secs(3),
            || Some((2048, 2_000_000)),
            || {
                reads.fetch_add(1, Ordering::Relaxed);
                Some(Arc::clone(&sample_rows))
            },
        )
        .expect("new day loaded");
    assert_eq!(next.day, Some(next_day));
    assert_eq!(reads.load(Ordering::Relaxed), 3);
}

#[test]
fn test_option_of_and_is_known_future_and_owner_of_option_single_probe() {
    let today = NaiveDate::from_ymd_opt(2026, 4, 2).expect("today");
    let rows = vec![
        contract_row(
            1001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_405,
            0,
            "",
            "GOLD",
            100,
        ),
        contract_row(
            1002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_605,
            0,
            "",
            "GOLD",
            100,
        ),
        contract_row(
            2001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_526,
            7_000_000,
            "CE",
            "GOLD",
            100,
        ),
        contract_row(
            2002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_526,
            7_000_000,
            "PE",
            "GOLD",
            100,
        ),
        // Live cross-class collision -> Ambiguous.
        contract_row(
            9999,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_605,
            0,
            "",
            "GOLD",
            100,
        ),
        contract_row(
            9999,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_526,
            7_000_000,
            "CE",
            "GOLD",
            100,
        ),
    ];
    let mcx = McxContractsDay::from_rows(&rows, today);
    assert!(mcx.option_of(2001).is_some());
    assert!(mcx.is_known_future(1001));
    assert!(mcx.is_known_future(1002));
    assert!(!mcx.is_known_future(2001));
    assert!(!mcx.is_known_future(9999));
    assert!(mcx.option_of(9999).is_none());
    // May OPTFUT (20260526) pairs with June FUTCOM (1002), NOT expiring April (1001).
    assert_eq!(
        mcx.owner_of_option(2001),
        Some((1002, EXCHANGE_SEGMENT_MCX_COMM))
    );

    // `build_layout_with_mcx` also wires the expiry-paired FUTCOM key onto the group.
    let cal = test_calendar();
    let facts = build_contract_facts(&rows, today, &cal, &[]);
    let watched = [
        (2001, EXCHANGE_SEGMENT_MCX_COMM),
        (2002, EXCHANGE_SEGMENT_MCX_COMM),
        (1001, EXCHANGE_SEGMENT_MCX_COMM),
    ];
    let layout = build_layout_with_mcx(&facts, Some(&mcx), &watched, |_| None);
    assert_eq!(layout.unplaced, 0);
    assert_eq!(layout.groups.len(), 1);
    assert_eq!(
        layout.groups[0].underlying_key,
        Some((1002, EXCHANGE_SEGMENT_MCX_COMM))
    );
}

#[test]
fn test_is_known_future_distinguishes_mcx_futures_and_ambiguous() {
    let today = NaiveDate::from_ymd_opt(2026, 4, 2).expect("today");
    let rows = vec![
        contract_row(
            5001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_430,
            0,
            "",
            "COPPER",
            2500,
        ),
        contract_row(
            5002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_430,
            0,
            "",
            "CARDAMOM",
            100,
        ),
    ];
    let mcx = McxContractsDay::from_rows(&rows, today);
    assert!(mcx.is_known_future(5001));
    assert!(!mcx.is_known_future(5002));
    assert!(!mcx.is_known_future(5999));
}

#[test]
fn test_owner_of_option_pairs_fut_expiry_gte_opt_expiry() {
    let today = NaiveDate::from_ymd_opt(2026, 4, 2).expect("today");
    let rows = vec![
        contract_row(
            1001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_405,
            0,
            "",
            "SILVER",
            30,
        ),
        contract_row(
            1002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_705,
            0,
            "",
            "SILVER",
            30,
        ),
        contract_row(
            2001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_405,
            9_000_000,
            "CE",
            "SILVER",
            30,
        ),
        contract_row(
            2002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_625,
            9_000_000,
            "CE",
            "SILVER",
            30,
        ),
        // Beyond all live FUTCOMs -> falls back to earliest live FUTCOM (1001).
        contract_row(
            2003,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_925,
            9_000_000,
            "CE",
            "SILVER",
            30,
        ),
    ];
    let mcx = McxContractsDay::from_rows(&rows, today);
    assert_eq!(
        mcx.owner_of_option(2001),
        Some((1001, EXCHANGE_SEGMENT_MCX_COMM))
    );
    assert_eq!(
        mcx.owner_of_option(2002),
        Some((1002, EXCHANGE_SEGMENT_MCX_COMM))
    );
    assert_eq!(
        mcx.owner_of_option(2003),
        Some((1001, EXCHANGE_SEGMENT_MCX_COMM))
    );
}

#[test]
fn test_contract_facts_day_single_ahash_lookup_and_ambiguity() {
    let today = NaiveDate::from_ymd_opt(2026, 8, 20).expect("today");
    let cal = test_calendar();
    let rows = vec![
        // Expired row overridden by live row sharing id 10.
        contract_row(
            10, "NSE", "OPTIDX", 20_260_813, 2_400_000, "CE", "NIFTY", 75,
        ),
        contract_row(
            10, "NSE", "OPTIDX", 20_260_827, 2_450_000, "CE", "NIFTY", 75,
        ),
        // Two distinct live rows sharing id 20 -> Ambiguous.
        contract_row(20, "NSE", "OPTIDX", 20_260_827, 2_400_000, "CE", "NIFTY", 0),
        contract_row(
            20, "NSE", "OPTIDX", 20_260_827, 2_410_000, "PE", "NIFTY", 75,
        ),
        // Live zero-lot row.
        contract_row(30, "NSE", "FUTIDX", 20_260_827, 0, "", "NIFTY", 0),
    ];
    let day = build_contract_facts(&rows, today, &cal, &[]);
    assert_eq!(day.contracts(), 3);
    assert_eq!(day.ambiguous_ids(), 1);
    assert_eq!(day.without_lot(), 2);
    assert!(matches!(
        day.lookup(10, EXCHANGE_SEGMENT_NSE_FNO),
        ContractLookup::Known(f) if f.strike_paise == 2_450_000
    ));
    assert!(matches!(
        day.lookup(20, EXCHANGE_SEGMENT_NSE_FNO),
        ContractLookup::Ambiguous
    ));
    assert!(matches!(
        day.lookup(99, EXCHANGE_SEGMENT_NSE_FNO),
        ContractLookup::Unknown
    ));
    assert_eq!(day.known_contracts().count(), 2);
}

#[test]
fn test_day_history_coalesces_quiet_gaps_and_reuses_arc_snapshot() {
    let mut history = DayHistory::default();
    let active = chain_group("NIFTY", 20_261_229, Some(120), Some(i64::MAX));
    let quiet = chain_group("NIFTY", 20_261_229, None, None);

    let s1 = history.note_minute(600, &active);
    assert_eq!(s1.len(), 1);
    // Identical same-minute call reuses the exact cached Arc (zero copy).
    let s1_repeat = history.note_minute(600, &active);
    assert!(Arc::ptr_eq(&s1, &s1_repeat));
    // Clock-back call reuses the exact cached Arc.
    let s1_back = history.note_minute(540, &active);
    assert!(Arc::ptr_eq(&s1, &s1_back));

    // First quiet minute appends ONE gap point.
    let first_gap = history.note_minute(660, &quiet);
    assert_eq!(first_gap.len(), 2);
    assert_eq!(first_gap[1].by_open_interest, None);

    // 505 consecutive quiet evening minutes coalesce and return Arc::ptr_eq!
    for m in 1i64..=505 {
        let next = history.note_minute(660 + m * 60, &quiet);
        assert!(
            Arc::ptr_eq(&first_gap, &next),
            "consecutive quiet minute {m} must reuse cached Arc<[DayPoint]>"
        );
        assert_eq!(next.len(), 2);
    }

    // Active minute after quiet stretch appends normally.
    let resumed = history.note_minute(660 + 506 * 60, &active);
    assert_eq!(resumed.len(), 3);
    assert_eq!(resumed[2].by_open_interest, Some(1.2));
}

#[test]
fn test_prev_close_store_single_probe_update_at_capacity_and_cached_counters() {
    let mut store = PrevCloseStore::new();
    assert_eq!(
        store.record(1, ExchangeSegment::NseEquity, 0.0),
        RecordOutcome::RejectedValue
    );
    assert_eq!(
        store.record(1, ExchangeSegment::NseEquity, f64::NAN),
        RecordOutcome::RejectedValue
    );
    for id in 1..=u64::try_from(MAX_TRACKED_INSTRUMENTS).expect("fits") {
        assert_eq!(
            store.record(id, ExchangeSegment::NseEquity, 100.0),
            RecordOutcome::Stored
        );
    }
    assert_eq!(store.tracked(), MAX_TRACKED_INSTRUMENTS);
    // Single-probe update of an existing key at ceiling still succeeds.
    assert_eq!(
        store.record(42, ExchangeSegment::NseEquity, 250.5),
        RecordOutcome::Stored
    );
    assert_eq!(store.get(42, ExchangeSegment::NseEquity), Some(250.5));
    // New key past ceiling is refused.
    assert_eq!(
        store.record(999_999, ExchangeSegment::NseEquity, 123.0),
        RecordOutcome::RefusedAtCapacity
    );
    assert_eq!(store.refused_at_capacity(), 1);
    assert_eq!(store.rejected_values(), 2);
}

#[test]
fn test_publish_stats_uses_cached_counters_repeatedly() {
    let stats = FrameRingSpinStats {
        hits: 10,
        misses: 2,
        spin_nanos: 4_500,
    };
    publish_stats(stats);
    publish_stats(FrameRingSpinStats {
        hits: 25,
        misses: 5,
        spin_nanos: 12_000,
    });
    assert_eq!(stats.hits, 10);
}

#[test]
fn test_keeper_on_packet_single_probe_updates_existing_and_ignores_other_day() {
    let day = 20_594i64;
    let mut keeper = ChainKeeper::new(0.07, 60);
    keeper.roll_to(day);
    let trade_secs = u32::try_from(day * 86_400 + 36_000).expect("u32");
    let ts1 = i64::from(trade_secs) * 1_000_000_000;
    let ts2 = ts1 + 1_000_000_000;
    let p1 = ChainPacket {
        security_id: 777,
        received_ist_ns: ts1,
        last: 100.0,
        bid: 99.5,
        ask: 100.5,
        bid_qty: 10,
        ask_qty: 10,
        trade_ist_secs: trade_secs,
        day_volume: 500,
        open_interest: 1_000,
        loss_seq: 1,
        last_qty: 50,
        segment: EXCHANGE_SEGMENT_NSE_FNO,
        kind: PacketKind::Full,
    };
    let p2 = ChainPacket {
        last: 105.0,
        trade_ist_secs: trade_secs + 1,
        day_volume: 650,
        received_ist_ns: ts2,
        loss_seq: 2,
        ..p1
    };
    keeper.on_packet(&p1, Some(2_400_000));
    keeper.on_packet(&p2, Some(2_400_500));
    let r = keeper
        .reading((777, EXCHANGE_SEGMENT_NSE_FNO))
        .expect("reading stored");
    assert_eq!(r.last_paise, Some(10_500));
    assert_eq!(r.day_volume, Some(650));

    // Packet from another IST day must be ignored.
    let other_day = ChainPacket {
        security_id: 888,
        received_ist_ns: ((day + 1) * 86_400 + 36_000) * 1_000_000_000,
        ..p1
    };
    keeper.on_packet(&other_day, None);
    assert!(keeper.reading((888, EXCHANGE_SEGMENT_NSE_FNO)).is_none());
}

// ---------------------------------------------------------------------------
// Group 6 (H4): Hardened Black-76 pricing, IV solver & Greeks
// ---------------------------------------------------------------------------

#[test]
fn test_black76_overflow_free_d1_d2_extreme_ratios_and_vols() {
    // Extreme F/K where naive `F / K` overflows to +inf.
    let ce = black76_price(1.0e300, 1.0e-20, 0.25, 0.05, 0.30, OptionLeg::Ce)
        .expect("overflow-free call price");
    assert!(ce.is_finite() && ce > 0.0);
    let pe = black76_price(1.0e300, 1.0e-20, 0.25, 0.05, 0.30, OptionLeg::Pe)
        .expect("overflow-free put price");
    assert!(pe.is_finite() && pe >= 0.0);

    // Extreme volatility where naive `vol * vol` overflows to +inf, paired with tiny T.
    let extreme_vol_price = black76_price(100.0, 100.0, 1.0e-300, 0.0, 1.0e200, OptionLeg::Ce)
        .expect("overflow-free high-vol price");
    assert!(extreme_vol_price.is_finite());
    assert!((extreme_vol_price - 100.0).abs() < 1e-12);
    let extreme_vol_greeks = black76_greeks(100.0, 100.0, 1.0e-300, 0.0, 1.0e200, OptionLeg::Ce)
        .expect("overflow-free high-vol greeks");
    assert!(extreme_vol_greeks.delta.is_finite());
    assert!(extreme_vol_greeks.theta_per_day.is_finite());
}

#[test]
fn test_black76_put_call_parity_eliminates_deep_itm_cancellation() {
    // Deep ITM with d2 > 8.3: F = 1000, K = 500, T = 0.02, vol = 0.50 ->
    // sigma_sqrt_t = 0.07071, ln(2)/0.07071 = 9.80 -> d2 ≈ 9.76 > 8.3!
    // Naive `F*N(d1) - K*N(d2)` collapsed time value to 0.0; put-call parity
    // evaluates the OTM put (`N(-9.76)`) and preserves exact parity!
    let f: f64 = 1_000.0;
    let k: f64 = 500.0;
    let t: f64 = 0.02;
    let r: f64 = 0.06;
    let vol: f64 = 0.50;
    let disc = (-r * t).exp();
    let ce = black76_price(f, k, t, r, vol, OptionLeg::Ce).expect("ce");
    let pe = black76_price(f, k, t, r, vol, OptionLeg::Pe).expect("pe");
    assert!(
        pe > 0.0,
        "OTM put has strictly positive tail time value at d2=9.76"
    );
    let parity_err = ((ce - pe) - disc * (f - k)).abs();
    assert!(
        parity_err <= 1.0e-12 * f,
        "put-call parity violated: err={parity_err}"
    );

    // Moderate deep-ITM where time value (~1e-7) is representable above intrinsic:
    // IV round-trips accurately for BOTH Call and Put!
    let t2 = 0.05;
    let vol2 = 0.40;
    let ce2 = black76_price(1_000.0, 600.0, t2, r, vol2, OptionLeg::Ce).expect("ce2");
    let pe2 = black76_price(1_000.0, 600.0, t2, r, vol2, OptionLeg::Pe).expect("pe2");
    let iv_ce2 =
        black76_implied_volatility(1_000.0, 600.0, ce2, t2, r, OptionLeg::Ce).expect("iv ce2");
    let iv_pe2 =
        black76_implied_volatility(1_000.0, 600.0, pe2, t2, r, OptionLeg::Pe).expect("iv pe2");
    assert!((iv_ce2 - vol2).abs() < 1.0e-6, "deep ITM call IV={iv_ce2}");
    assert!((iv_pe2 - vol2).abs() < 1.0e-9, "OTM put IV={iv_pe2}");

    // Exact ATM (`F == K`) at tiny `vol = 1e-5, T = 1e-4` uses `erf_small` cleanly.
    let atm_vol = 1.0e-5;
    let atm_t = 1.0e-4;
    let atm_p = black76_price(100.0, 100.0, atm_t, 0.0, atm_vol, OptionLeg::Ce).expect("atm");
    assert!(atm_p > 0.0);
    let atm_iv =
        black76_implied_volatility(100.0, 100.0, atm_p, atm_t, 0.0, OptionLeg::Ce).expect("atm iv");
    assert!(
        (atm_iv - atm_vol).abs() / atm_vol < 1.0e-9,
        "ATM tiny-vol IV round-trip failed: got {atm_iv} vs {atm_vol}"
    );
}

#[test]
fn test_black76_iv_relative_time_value_tol_tiny_premium_no_false_005() {
    // Deep OTM call with tiny premium ~1e-10 (below the old 1e-7 absolute floor
    // that falsely converged to the 0.05 initial guess!).
    let f = 1_000.0;
    let k = 2_500.0;
    let t = 0.1;
    let r = 0.05;
    let true_vol = 0.45;
    let premium = black76_price(f, k, t, r, true_vol, OptionLeg::Ce).expect("tiny premium");
    assert!(premium > 0.0 && premium < 1.0e-7, "premium={premium:e}");
    let solved = black76_implied_volatility(f, k, premium, t, r, OptionLeg::Ce)
        .expect("must solve tiny premium");
    assert!(
        (solved - true_vol).abs() / true_vol < 1.0e-6,
        "tiny premium must recover {true_vol}, NOT falsely converge to 0.05 (got {solved})"
    );

    // Even tinier wing (<1e-9) at true_vol = 0.80.
    let true_vol2 = 0.80;
    let premium2 = black76_price(1_000.0, 6_000.0, 0.1, 0.05, true_vol2, OptionLeg::Ce)
        .expect("very tiny premium");
    assert!(premium2 > 0.0 && premium2 < 1.0e-9, "premium2={premium2:e}");
    let solved2 = black76_implied_volatility(1_000.0, 6_000.0, premium2, 0.1, 0.05, OptionLeg::Ce)
        .expect("must solve sub-1e-9 premium");
    assert!(
        (solved2 - true_vol2).abs() / true_vol2 < 1.0e-5,
        "got {solved2} vs {true_vol2}"
    );
}

#[test]
fn test_black76_iv_rtsafe_step_halving_converges_across_full_grid() {
    let f = 7_500.0;
    let r = 0.065;
    let strikes = [5_500.0, 6_500.0, 7_500.0, 8_500.0, 9_500.0];
    let vols = [0.02, 0.10, 0.25, 0.80, 2.5, 10.0];
    let maturities = [1.0 / 365.0, 0.05, 0.5];

    let mut checked = 0usize;
    for &k in &strikes {
        for &vol in &vols {
            for &t in &maturities {
                for leg in [OptionLeg::Ce, OptionLeg::Pe] {
                    let price = black76_price(f, k, t, r, vol, leg).expect("price");
                    let disc = (-r * t).exp();
                    let intrinsic = match leg {
                        OptionLeg::Ce => disc * (f - k).max(0.0),
                        OptionLeg::Pe => disc * (k - f).max(0.0),
                    };
                    let tv = price - intrinsic;
                    // Only invert when f64 preserves strictly positive time value above intrinsic.
                    if tv <= 1.0e-11 * price.max(1.0) {
                        continue;
                    }
                    let iv =
                        black76_implied_volatility(f, k, price, t, r, leg).unwrap_or_else(|| {
                            panic!("IV failed for k={k} vol={vol} t={t} leg={leg:?} tv={tv:e}")
                        });
                    let rel_err = (iv - vol).abs() / vol;
                    assert!(
                        rel_err < 1.0e-5,
                        "k={k} vol={vol} t={t} leg={leg:?}: got iv={iv} (rel_err={rel_err:e})"
                    );
                    let g = black76_greeks(f, k, t, r, iv, leg).expect("greeks");
                    match leg {
                        OptionLeg::Ce => assert!(g.delta >= 0.0 && g.delta <= disc + 1e-12),
                        OptionLeg::Pe => assert!(g.delta <= 0.0 && g.delta >= -disc - 1e-12),
                    }
                    assert!(g.gamma >= 0.0);
                    assert!(g.vega_per_vol_point >= 0.0);
                    assert!(g.rho_per_rate_point <= 1e-12);
                    checked += 1;
                }
            }
        }
    }
    assert!(
        checked > 100,
        "expected broad grid coverage, checked={checked}"
    );
}

// ---------------------------------------------------------------------------
// Group 7 (Wave 48 RT1 & RT2 regressions): DayHistory, McxContractsCache,
// place_late_contracts_in_order, and LiveIngest::ltt_observe MCX admission
// ---------------------------------------------------------------------------

#[test]
fn test_day_history_same_minute_active_replaced_by_gap_rebuilds_snapshot() {
    let mut history = DayHistory::default();
    let quiet = chain_group("NIFTY", 20_261_229, None, None);
    let active = chain_group("NIFTY", 20_261_229, Some(120), Some(i64::MAX));

    // Minute 600: gap -> [(600, None)].
    let s1 = history.note_minute(600, &quiet);
    assert_eq!(s1.len(), 1);
    assert_eq!(s1[0].by_open_interest, None);

    // Minute 660: active -> [(600, None), (660, Some(1.2))].
    let s2 = history.note_minute(660, &active);
    assert_eq!(s2.len(), 2);
    assert_eq!(s2[1].by_open_interest, Some(1.2));

    // RT1 #3 regression: same minute 660 replaced with a gap pops (660, Some(1.2))
    // and coalesces into the prior gap (600, None); snapshot MUST be rebuilt to
    // len 1 instead of returning stale len 2 holding Some(1.2)!
    let s3 = history.note_minute(660, &quiet);
    assert_eq!(
        s3.len(),
        1,
        "snapshot must rebuild after popping same-minute active point into prior gap"
    );
    assert_eq!(s3[0].minute_ist_secs, 600);
    assert_eq!(s3[0].by_open_interest, None);
    assert_eq!(s3[0].by_volume, None);
    assert!(!Arc::ptr_eq(&s2, &s3));

    // Subsequent quiet minute 720 still coalesces in O(1) reusing s3.
    let s4 = history.note_minute(720, &quiet);
    assert!(Arc::ptr_eq(&s3, &s4));
}

#[test]
fn test_mcx_contracts_cache_preserves_last_good_loaded_on_transient_read_failure() {
    let cache = McxContractsCache::default();
    let day = NaiveDate::from_ymd_opt(2026, 4, 2).expect("day");
    let next_day = NaiveDate::from_ymd_opt(2026, 4, 3).expect("next day");
    let t0 = Instant::now();
    let rows_v1 = Arc::new(vec![
        contract_row(
            1002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_605,
            0,
            "",
            "GOLD",
            100,
        ),
        contract_row(
            2001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_526,
            7_000_000,
            "CE",
            "GOLD",
            100,
        ),
    ]);
    let rows_v2 = Arc::new(vec![
        contract_row(
            1002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_FUTCOM,
            20_260_605,
            0,
            "",
            "GOLD",
            100,
        ),
        contract_row(
            2001,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_526,
            7_000_000,
            "CE",
            "GOLD",
            100,
        ),
        contract_row(
            2002,
            CSV_EXCHANGE_MCX,
            CSV_INSTRUMENT_OPTFUT,
            20_260_526,
            7_000_000,
            "PE",
            "GOLD",
            100,
        ),
    ]);

    let loaded = cache
        .get_or_load_with(
            day,
            t0,
            || Some((1_024, 1_000_000)),
            || Some(Arc::clone(&rows_v1)),
        )
        .expect("initial load");

    // RT1 #8 regression: stamp changes mid-write and `read_fn()` transiently fails
    // -> must preserve and return `loaded` instead of overwriting with 15s Absent!
    let preserved = cache
        .get_or_load_with(
            day,
            t0 + Duration::from_millis(100),
            || Some((1_500, 2_000_000)),
            || None,
        )
        .expect("last-good same-day table must be preserved on transient read failure");
    assert!(Arc::ptr_eq(&loaded, &preserved));

    // Immediately afterwards (inside 15s!), once write finishes, reload succeeds
    // without waiting out the 15s absent backoff.
    let reloaded = cache
        .get_or_load_with(
            day,
            t0 + Duration::from_millis(200),
            || Some((2_048, 3_000_000)),
            || Some(Arc::clone(&rows_v2)),
        )
        .expect("reloaded immediately without 15s absent backoff");
    assert!(!Arc::ptr_eq(&loaded, &reloaded));
    assert!(reloaded.option_of(2002).is_some());

    // On a NEW day, transient read failure must NOT return yesterday's table.
    assert!(
        cache
            .get_or_load_with(
                next_day,
                t0 + Duration::from_secs(1),
                || Some((2_048, 4_000_000)),
                || None,
            )
            .is_none(),
        "day roll must not serve yesterday's table when today's read fails"
    );
}

#[test]
fn test_place_late_contracts_transient_dial_failure_with_unopened_room_does_not_count_no_slot() {
    use tickvault_app::dhan_feed_stack::TOPUP_REFUSED_COUNTER;

    let run = |unopened_room: usize| -> String {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            metrics::counter!(TOPUP_REFUSED_COUNTER, "reason" => "no_slot").increment(0);
            let (live_tx, _live_rx) = mpsc::channel::<LiveSubscriptionCommand>(4);
            let (spot_tx, _spot_rx) = mpsc::channel::<LiveSubscriptionCommand>(4);
            let mut live = vec![(live_tx, 0usize)];
            let mut spot = (spot_tx, 100usize);
            let mut sent = HashSet::new();
            let mut pending: Vec<PendingTopUp> = Vec::new();
            let selection = vec![inst(901, ExchangeSegment::McxComm)];
            let at = LateAttempt {
                attempts: 1,
                budget: 50,
                unopened_room,
                loss_word: 0,
            };
            let placed = place_late_contracts_in_order(
                &selection,
                &mut sent,
                &mut pending,
                &mut live,
                Some(&mut spot),
                &at,
                None,
                |_, _, _| 0,
            );
            assert_eq!(placed.owed, 1);
        });
        handle.render()
    };

    let transient_dial = run(5_000);
    let zero_line = format!("{TOPUP_REFUSED_COUNTER}{{reason=\"no_slot\"}} 0");
    assert!(
        transient_dial.lines().any(|l| l == zero_line),
        "RT1 #7: transient dial failure with unopened_room > 0 must not count no_slot:\n{transient_dial}"
    );

    let truly_full = run(0);
    let one_line = format!("{TOPUP_REFUSED_COUNTER}{{reason=\"no_slot\"}} 1");
    assert!(
        truly_full.lines().any(|l| l == one_line),
        "RT1 #7: true pool exhaustion (unopened_room == 0) must count no_slot:\n{truly_full}"
    );
}

#[test]
fn test_live_ingest_ltt_observe_admits_mcx_comm_segment_ticks() {
    use tickvault_app::dhan_feed_stack::{LiveIngest, counters, drain_main_feed_frame};
    use tickvault_common::config::LttUtcAutocorrect;
    use tickvault_common::feed::Feed;
    use tickvault_core::websocket::pool_budget::DhanEndpointType;
    use tickvault_core::websocket::pool_supervisor::CapturedFrame;
    use tickvault_storage::tick_persistence::TickWriter;

    // 2026-11-20 18:00:00 IST as UTC epoch seconds (inside live MCX evening session).
    let utc_secs: i64 = 1_795_152_600 + 7 * 3_600;
    let receipt_nanos = utc_secs * 1_000_000_000;
    let raw = u32::try_from(utc_secs).expect("u32");
    let mut pkt = vec![0u8; 16];
    pkt[0] = 2; // Ticker packet
    pkt[1..3].copy_from_slice(&16u16.to_le_bytes());
    pkt[3] = EXCHANGE_SEGMENT_MCX_COMM;
    pkt[4..8].copy_from_slice(&91_001u32.to_le_bytes());
    pkt[8..12].copy_from_slice(&75_000.0f32.to_le_bytes());
    pkt[12..16].copy_from_slice(&raw.to_le_bytes());

    let frame = CapturedFrame {
        seq: 1,
        endpoint: DhanEndpointType::MainFeed,
        connection_index: 1,
        received_at: Instant::now(),
        received_at_nanos: receipt_nanos,
        wal_backed: true,
        bytes: pkt.into(),
    };

    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8)
        .with_ltt_correction(LttUtcAutocorrect::Act, None);
    let c = counters();
    let _ = drain_main_feed_frame(&mut ingest, &frame, receipt_nanos, 1_000, c);
    assert_eq!(
        ingest.ltt_controller().counts().votes,
        1,
        "RT2 #2: live WAL-stamped MCX_COMM ticks must reach LttController::observe"
    );
}
