//! Wave 53 (PR 1 — Quote 73, 2026-12-30) hardening integration & property test
//! suite for reversible NIFTY/BANKNIFTY pause flags, all-expiries index options,
//! zero-tick LEAP silence exemption, GIFTNIFTY handling, and MCX-pause scheduler
//! parity.
//!
//! Covers all six Quote 73 verification pillars:
//! 1. Contract selector (`select_contract_universe_with_policy`): 18 NIFTY + 6
//!    BANKNIFTY expiries, core NIFTY/BANKNIFTY futures only, zero paused tiers,
//!    stub & expiry rollover, exact `far_expiry_option_keys` partition,
//!    `BackupRankEntry` nearest-over-LEAP priority, capacity binding, instant
//!    single-flag un-pause parity, all-on byte parity, TOML config parity, and
//!    order/capacity/partition proptests.
//! 2. Expiry scope check Layer 1 & Layer 2 (`enforce_subscribe_expiry_scope_with_policy`,
//!    `check_selected_expiries_with_policy`, `build_expiry_index_with_policy`,
//!    `classify_candle_contracts_with_policy`): all 24 index expiries pass,
//!    stubs and expired rows still fail, every paused tier fails closed, and
//!    default policy still rejects non-nearest index expiries.
//! 3. Zero-tick 2028–2031 LEAP `TickGapDetector` & `topup_slots` wiring: LEAP
//!    marked via `mark_far_expiry` keeps raw `NeverTicked` verdict while
//!    setting `alarm_sparse = true` and `counts_toward_alarm() == false`,
//!    nearest-expiry options still alarm, preservation across
//!    `forget_replayed_ticks` / `reset_session_keep_seeded`, clear on
//!    `reset_session`, and production wiring pins.
//! 4. Live spot universe (`dhan_live_universe`) & CAS (`cas.rs` +
//!    `pool_supervisor/cas.rs`): `IDX_I`-only master stays `MasterSourced`
//!    (never `FellBackToIndices`), keeps all 121 indices including `GIFTNIFTY`
//!    (5024) and BSE `SENSEX` (51), and CAS excludes `GIFTNIFTY` (5024) and
//!    `NSE_EQ` when `!cas_include_nse_equities()`.
//! 5. Coverage report (`build_coverage_with_policy`) & cross-verify
//!    (`dhan_live_crossverify_boot`): Quote 73 paused day with 121 `IDX_I` spots
//!    (including quiet `GIFTNIFTY` 5024) + NIFTY/BANKNIFTY futures + 24 option
//!    expiries produces `CoverageVerdict::Clean`, missing NIFTY/BANKNIFTY still
//!    triggers `Short`, cross-verify skips `GIFTNIFTY` cleanly while preserving
//!    core indices, and REST errors (`RateLimited` / `Http5xx`) are never excused.
//! 6. MCX-pause end-to-end scheduler parity (serialized via `GLOBAL_FLAG_LOCK`
//!    and an RAII `Drop` restoration guard): `market_hours`, `drain_hold`,
//!    `tick_spill_replay`, `daily_export`, `brutex_export_boot`,
//!    `coverage_report_boot`, `expiry_scope_check`, `tf_consistency_boot`,
//!    `tf_consistency_retry`, `tick_conservation`, `contract_coverage`,
//!    `order_runtime`, `deferred_depth_pass`, `raw_frame_upload`,
//!    `disk_pressure`, `feed_scoreboard_boot`, `ws_connection_rollup`,
//!    `ingest_shed`, and `speed_health.rs` wiring pin.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use chrono::NaiveDate;
use figment::Figment;
use figment::providers::{Format, Toml};
use proptest::prelude::*;
use tickvault_app::brutex_export_boot::candle_final_target_secs_on;
use tickvault_app::contract_coverage::{
    ContractDayRecord, ContractEntry, CoverageKey, SentState, inside_session_day_at,
};
use tickvault_app::contract_underlying_map::{contract_label, future_label};
use tickvault_app::coverage_names::NamesRecord;
use tickvault_app::coverage_report::{
    CoverageInputs, CoverageVerdict, SpotName, build_coverage_with_policy,
};
use tickvault_app::coverage_report_boot::should_run_post_mcx_coverage_report;
use tickvault_app::dhan_contract_universe::{
    ContractRow, contract_rows_from_master, contract_verdict_reasons, select_contract_universe,
    select_contract_universe_with_policy, selection_policy_from_config, stock_options_are_pending,
};
use tickvault_app::dhan_feed_stack::cas::{
    build_cas_cohort, build_cas_cohort_prioritized, cas_include_nse_equities,
    set_cas_include_nse_equities,
};
use tickvault_app::dhan_feed_stack::deferred_depth_pass::in_after_close_window_for_mcx;
use tickvault_app::dhan_live_crossverify_boot::{
    crossverify_targets_with_skipped, run_is_complete, targets_from_day_record,
};
use tickvault_app::dhan_live_universe::{
    MasterEntry, TodaysUniverseSource, UniverseSource, parse_mapping_artifact,
    read_todays_live_universe, resolve_live_universe, select_live_universe,
};
use tickvault_app::dhan_universe::ntm_spot_artifact_path;
use tickvault_app::drain_hold::uses_early_ssm_write_window;
use tickvault_app::expiry_scope_check::{
    CandleContractRow, ExpiryScopeInputs, ExpiryScopeVerdict, build_expiry_index_with_policy,
    check_selected_expiries_with_policy, classify_candle_contracts_with_policy,
    classify_expiry_scope, enforce_subscribe_expiry_scope_with_policy, installed_universe_policy,
    set_installed_universe_policy, should_run_post_mcx_expiry_scope_check,
};
use tickvault_app::feed_scoreboard_boot::is_in_market_hours_secs;
use tickvault_app::order_runtime::{daily_reset_secs_for_date, mark_channel_close_is_mid_session};
use tickvault_app::tf_consistency_boot::{decide_mcx_tf_verify_plan, exclude_mcx_from_pass};
use tickvault_app::tf_consistency_retry::other_day_fits_on;
use tickvault_app::tick_conservation::{
    TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST, conservation_check_secs_for_day, session_window_nanos,
};
use tickvault_app::ws_connection_rollup::open_outage_end_micros;
use tickvault_app::xverify_day_record::{SpotDayRecord, UniverseBasis};
use tickvault_common::config::{DhanUniverseConfig, TradingConfig, UniverseSelectionPolicy};
use tickvault_common::constants::{
    BSE_SENSEX_INDEX_SECURITY_ID, CSV_EXCHANGE_BSE, CSV_EXCHANGE_MCX, CSV_EXCHANGE_NSE,
    CSV_SEGMENT_COMMODITY, CSV_SEGMENT_DERIVATIVE, EXCHANGE_SEGMENT_IDX_I, EXCHANGE_SEGMENT_NSE_EQ,
    GIFTNIFTY_INDEX_SECURITY_ID, IST_UTC_OFFSET_SECONDS, MAX_DAILY_UNIVERSE_SIZE,
    MCX_ARRIVAL_GRACE_SECS, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
    TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::ingest_shed::seconds_left_in_capture_window_on;
use tickvault_common::market_hours::{
    SessionDayInfo, effective_fallback_persist_end_secs_ist, effective_session_close_secs_ist,
    effective_session_persist_end_secs_ist, has_mcx_evening_session_on, mcx_subscription_enabled,
    set_mcx_subscription_enabled, set_nse_equities_subscription_enabled,
};
use tickvault_common::source_scan::{production_code_only, strip_rust_comments};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::{
    InstrumentClass, MasterRow, OptionLeg as MasterOptionLeg,
};
use tickvault_core::pipeline::tick_gap_detector::{
    DetectorConfig, LIVE_ATTACH_WARMUP_MILLIS, SilenceReport, SilenceVerdict, TickGapDetector,
};
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;
use tickvault_storage::disk_pressure::regular_session_gate_on;
use tickvault_storage::ltt_correction::date_ist_day;
use tickvault_storage::partition_archive::daily_export::{
    EXPORT_OPEN_SECS_IST, export_open_secs_on,
};
use tickvault_storage::raw_frame_upload::upload_window_open_on;
use tickvault_storage::tick_spill_replay::{depth_replay_held_on, tick_replay_window_on};

const SECS_PER_DAY: i64 = 86_400;
const NANOS_PER_SEC: i64 = 1_000_000_000;
const MICROS_PER_SEC: i64 = 1_000_000;

/// Process-wide lock serializing every test that mutates any global atomic
/// switch (`MCX_SUBSCRIPTION_ENABLED`, `NSE_EQUITIES_SUBSCRIPTION_ENABLED`,
/// `CAS_INCLUDE_NSE_EQUITIES`, `INSTALLED_UNIVERSE_POLICY`).
static GLOBAL_FLAG_LOCK: Mutex<()> = Mutex::new(());

/// RAII guard restoring all global atomic policy switches to their Wave 52
/// defaults even if a test panics.
struct GlobalFlagGuard {
    _lock: MutexGuard<'static, ()>,
}

impl GlobalFlagGuard {
    fn acquire() -> Self {
        let lock = GLOBAL_FLAG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self { _lock: lock }
    }
}

impl Drop for GlobalFlagGuard {
    fn drop(&mut self) {
        set_mcx_subscription_enabled(true);
        set_nse_equities_subscription_enabled(true);
        set_cas_include_nse_equities(true);
        set_installed_universe_policy(UniverseSelectionPolicy::default());
    }
}

/// RAII guard removing a temporary test artifact file on drop (even on panic).
struct TempArtifactGuard {
    path: PathBuf,
}

impl TempArtifactGuard {
    fn write(path: PathBuf, contents: &str) -> Self {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir for temp artifact");
        }
        std::fs::write(&path, contents).expect("write temp artifact");
        Self { path }
    }
}

impl Drop for TempArtifactGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

const fn quote73_policy() -> UniverseSelectionPolicy {
    UniverseSelectionPolicy {
        subscribe_nse_equities: false,
        subscribe_other_index_futures: false,
        subscribe_stock_futures: false,
        subscribe_stock_options: false,
        subscribe_sensex_options: false,
        subscribe_mcx: false,
        index_options_all_expiries: true,
    }
}

/// 18 realistic NIFTY expiries spanning weekly, monthly, quarterly, and
/// 2028–2031 semi-annual LEAPs (all >= 2026-12-30).
const NIFTY_18_EXPIRIES: [u32; 18] = [
    20_261_231, 20_270_107, 20_270_114, 20_270_121, 20_270_128, 20_270_225, 20_270_325, 20_270_624,
    20_270_930, 20_271_230, 20_280_629, 20_281_228, 20_290_628, 20_291_227, 20_300_627, 20_301_226,
    20_310_626, 20_311_225,
];

/// 6 realistic BANKNIFTY expiries spanning monthly & quarterly maturities
/// (all >= 2026-12-30).
const BANKNIFTY_6_EXPIRIES: [u32; 6] = [
    20_261_231, 20_270_128, 20_270_225, 20_270_325, 20_270_624, 20_270_930,
];

const TODAY_YMD: u32 = 20_261_230;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("wave53_quote73_hardening_tests: cannot canonicalize repo root")
}

fn prod_source_no_comments(rel: &str) -> String {
    let raw = std::fs::read_to_string(repo_root().join(rel))
        .unwrap_or_else(|e| panic!("failed to read {rel}: {e}"));
    strip_rust_comments(&production_code_only(&raw))
}

fn d(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
}

const fn hms(h: u32, m: u32, s: u32) -> u32 {
    h * 3_600 + m * 60 + s
}

fn ist_utc_secs(date: NaiveDate, sod: u32) -> i64 {
    date_ist_day(date) * SECS_PER_DAY + i64::from(sod) - i64::from(IST_UTC_OFFSET_SECONDS)
}

fn sub(security_id: u64, segment: ExchangeSegment) -> SubscribeInstrument {
    SubscribeInstrument {
        security_id,
        segment,
    }
}

const fn key_of(inst: SubscribeInstrument) -> (u64, ExchangeSegment) {
    (inst.security_id, inst.segment)
}

fn key_set(items: &[SubscribeInstrument]) -> HashSet<(u64, ExchangeSegment)> {
    items.iter().copied().map(key_of).collect()
}

fn make_calendar() -> TradingCalendar {
    let trading = TradingConfig {
        market_open_time: "09:15".to_owned(),
        market_close_time: "15:30".to_owned(),
        order_cutoff_time: "15:25".to_owned(),
        data_collection_start: "09:00".to_owned(),
        data_collection_end: "15:45".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![],
        nse_mock_trading_dates: vec![],
    };
    TradingCalendar::from_config(&trading).expect("valid trading calendar")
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
        lot_size: 25,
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
        lot_size: 25,
    }
}

#[allow(clippy::too_many_arguments)]
fn push_option_chain(
    rows: &mut Vec<MasterRow>,
    next_id: &mut u64,
    exch_id: &str,
    segment: &str,
    class: InstrumentClass,
    underlying: &str,
    expiry_ymd: u32,
    strikes_rupees: &[i64],
) -> Vec<SubscribeInstrument> {
    let seg_enum = match exch_id {
        CSV_EXCHANGE_BSE => ExchangeSegment::BseFno,
        CSV_EXCHANGE_MCX => ExchangeSegment::McxComm,
        _ => ExchangeSegment::NseFno,
    };
    let mut out = Vec::with_capacity(strikes_rupees.len() * 2);
    for &strike in strikes_rupees {
        for leg in [MasterOptionLeg::Call, MasterOptionLeg::Put] {
            let id = *next_id;
            *next_id += 1;
            rows.push(master_option(
                id, exch_id, segment, class, underlying, expiry_ymd, strike, leg,
            ));
            out.push(sub(id, seg_enum));
        }
    }
    out
}

/// Full multi-tier synthetic master containing:
/// - 18 NIFTY option expiries (6 strikes × CE+PE = 216 legs)
/// - 6 BANKNIFTY option expiries (6 strikes × CE+PE = 72 legs)
/// - 3 NIFTY + 3 BANKNIFTY futures (6 core index futures)
/// - 3 FINNIFTY + 3 MIDCPNIFTY + 3 NIFTYNXT50 + 3 BSE SENSEX futures (12 other index futures)
/// - 3 RELIANCE + 3 TCS stock futures (6 stock futures)
/// - RELIANCE + TCS stock options (6 strikes each = 24 stock options)
/// - BSE SENSEX nearest weekly options (6 strikes = 12 legs)
/// - MCX GOLD + CRUDEOIL futures (6 legs) and options (6 strikes each = 24 legs)
struct MultiTierFixture {
    rows: Vec<MasterRow>,
    spots: HashMap<String, i64>,
    nifty_opt_by_exp: Vec<(u32, Vec<SubscribeInstrument>)>,
    banknifty_opt_by_exp: Vec<(u32, Vec<SubscribeInstrument>)>,
    core_index_futs: Vec<SubscribeInstrument>,
    other_index_futs: Vec<SubscribeInstrument>,
    stock_futs: Vec<SubscribeInstrument>,
    stock_opts: Vec<SubscribeInstrument>,
    sensex_opts: Vec<SubscribeInstrument>,
    mcx_futs: Vec<SubscribeInstrument>,
    mcx_opts: Vec<SubscribeInstrument>,
}

fn build_full_multi_tier_fixture() -> MultiTierFixture {
    let mut rows = Vec::new();
    let mut next_id = 100_000_u64;

    let nifty_strikes = [24_800, 24_900, 25_000, 25_100, 25_200, 25_300];
    let bnf_strikes = [51_700, 51_800, 51_900, 52_000, 52_100, 52_200];

    let mut nifty_opt_by_exp = Vec::new();
    for &exp in &NIFTY_18_EXPIRIES {
        let keys = push_option_chain(
            &mut rows,
            &mut next_id,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexOption,
            "NIFTY",
            exp,
            &nifty_strikes,
        );
        nifty_opt_by_exp.push((exp, keys));
    }

    let mut banknifty_opt_by_exp = Vec::new();
    for &exp in &BANKNIFTY_6_EXPIRIES {
        let keys = push_option_chain(
            &mut rows,
            &mut next_id,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::IndexOption,
            "BANKNIFTY",
            exp,
            &bnf_strikes,
        );
        banknifty_opt_by_exp.push((exp, keys));
    }

    let fut_expiries = [20_261_231_u32, 20_270_128, 20_270_225];
    let mut core_index_futs = Vec::new();
    for u in ["NIFTY", "BANKNIFTY"] {
        for &exp in &fut_expiries {
            let id = next_id;
            next_id += 1;
            rows.push(master_future(
                id,
                CSV_EXCHANGE_NSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::IndexFuture,
                u,
                exp,
            ));
            core_index_futs.push(sub(id, ExchangeSegment::NseFno));
        }
    }

    let mut other_index_futs = Vec::new();
    for (exch, seg_enum, u) in [
        (CSV_EXCHANGE_NSE, ExchangeSegment::NseFno, "FINNIFTY"),
        (CSV_EXCHANGE_NSE, ExchangeSegment::NseFno, "MIDCPNIFTY"),
        (CSV_EXCHANGE_NSE, ExchangeSegment::NseFno, "NIFTYNXT50"),
        (CSV_EXCHANGE_BSE, ExchangeSegment::BseFno, "SENSEX"),
    ] {
        for &exp in &fut_expiries {
            let id = next_id;
            next_id += 1;
            rows.push(master_future(
                id,
                exch,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::IndexFuture,
                u,
                exp,
            ));
            other_index_futs.push(sub(id, seg_enum));
        }
    }

    let mut stock_futs = Vec::new();
    for u in ["RELIANCE", "TCS"] {
        for &exp in &fut_expiries {
            let id = next_id;
            next_id += 1;
            rows.push(master_future(
                id,
                CSV_EXCHANGE_NSE,
                CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::StockFuture,
                u,
                exp,
            ));
            stock_futs.push(sub(id, ExchangeSegment::NseFno));
        }
    }

    let mut stock_opts = Vec::new();
    for (u, strikes) in [
        ("RELIANCE", [1_280, 1_290, 1_300, 1_310, 1_320, 1_330]),
        ("TCS", [4_080, 4_090, 4_100, 4_110, 4_120, 4_130]),
    ] {
        stock_opts.extend(push_option_chain(
            &mut rows,
            &mut next_id,
            CSV_EXCHANGE_NSE,
            CSV_SEGMENT_DERIVATIVE,
            InstrumentClass::StockOption,
            u,
            20_270_128,
            &strikes,
        ));
    }

    let sensex_opts = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_BSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "SENSEX",
        20_270_101,
        &[78_800, 78_900, 79_000, 79_100, 79_200, 79_300],
    );

    let mut mcx_futs = Vec::new();
    for u in ["GOLD", "CRUDEOIL"] {
        for &exp in &fut_expiries {
            let id = next_id;
            next_id += 1;
            rows.push(master_future(
                id,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                InstrumentClass::CommodityFuture,
                u,
                exp,
            ));
            mcx_futs.push(sub(id, ExchangeSegment::McxComm));
        }
    }

    let mut mcx_opts = Vec::new();
    for (u, strikes) in [
        ("GOLD", [75_800, 75_900, 76_000, 76_100, 76_200, 76_300]),
        ("CRUDEOIL", [5_800, 5_900, 6_000, 6_100, 6_200, 6_300]),
    ] {
        mcx_opts.extend(push_option_chain(
            &mut rows,
            &mut next_id,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            InstrumentClass::CommodityOption,
            u,
            20_270_128,
            &strikes,
        ));
    }

    let spots = HashMap::from([
        ("NIFTY".to_owned(), 25_000 * 100),
        ("BANKNIFTY".to_owned(), 52_000 * 100),
        ("SENSEX".to_owned(), 79_000 * 100),
        ("RELIANCE".to_owned(), 1_300 * 100),
        ("TCS".to_owned(), 4_100 * 100),
        ("GOLD".to_owned(), 76_000 * 100),
        ("CRUDEOIL".to_owned(), 6_000 * 100),
    ]);

    MultiTierFixture {
        rows,
        spots,
        nifty_opt_by_exp,
        banknifty_opt_by_exp,
        core_index_futs,
        other_index_futs,
        stock_futs,
        stock_opts,
        sensex_opts,
        mcx_futs,
        mcx_opts,
    }
}

fn verdict_of(
    detector: &TickGapDetector,
    key: (u64, ExchangeSegment),
    now_millis: u64,
) -> Option<SilenceReport> {
    let mut found = None;
    detector.scan_silence(now_millis, |report| {
        if report.key == key {
            found = Some(report);
        }
    });
    found
}

fn candle_row_for_contract(row: &ContractRow) -> CandleContractRow {
    let segment = match row.x.as_str() {
        CSV_EXCHANGE_BSE => "BSE_FNO",
        CSV_EXCHANGE_MCX => "MCX_COMM",
        _ => "NSE_FNO",
    };
    let label = if row.l.is_empty() {
        future_label(&row.u, row.e)
    } else {
        contract_label(&row.u, row.e, row.s, &row.l)
    };
    CandleContractRow {
        security_id: i64::try_from(row.i).expect("security_id fits i64"),
        segment: segment.to_owned(),
        contract: Some(label),
    }
}

// ============================================================================
// PILLAR 1: SELECTOR (`select_contract_universe_with_policy`)
// ============================================================================

#[test]
fn test_select_contract_universe_with_policy_quote73_all_24_expiries_and_pauses() {
    let fx = build_full_multi_tier_fixture();
    let sel = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        quote73_policy(),
    );

    let expected_nifty_legs = NIFTY_18_EXPIRIES.len() * 12;
    let expected_bnf_legs = BANKNIFTY_6_EXPIRIES.len() * 12;
    assert_eq!(sel.index_futures, 6, "only NIFTY & BANKNIFTY futures");
    assert_eq!(
        sel.index_options,
        expected_nifty_legs + expected_bnf_legs,
        "all 18 NIFTY + 6 BANKNIFTY expiries admitted"
    );
    assert_eq!(sel.stock_futures, 0);
    assert_eq!(sel.stock_options, 0);
    assert_eq!(sel.commodity_futures, 0);
    assert_eq!(sel.commodity_options, 0);
    assert_eq!(
        sel.instruments.len(),
        6 + expected_nifty_legs + expected_bnf_legs
    );

    // Every single selected instrument must be NSE_FNO; zero BSE_FNO or MCX_COMM.
    assert!(
        sel.instruments
            .iter()
            .all(|i| i.segment == ExchangeSegment::NseFno),
        "paused BSE_FNO / MCX_COMM leaked into selection"
    );

    let chosen = key_set(&sel.instruments);
    for &k in &fx.core_index_futs {
        assert!(
            chosen.contains(&key_of(k)),
            "missing core index future {k:?}"
        );
    }
    for (_, keys) in fx
        .nifty_opt_by_exp
        .iter()
        .chain(fx.banknifty_opt_by_exp.iter())
    {
        for &k in keys {
            assert!(chosen.contains(&key_of(k)), "missing index option {k:?}");
        }
    }
    for &paused in fx
        .other_index_futs
        .iter()
        .chain(fx.stock_futs.iter())
        .chain(fx.stock_opts.iter())
        .chain(fx.sensex_opts.iter())
        .chain(fx.mcx_futs.iter())
        .chain(fx.mcx_opts.iter())
    {
        assert!(
            !chosen.contains(&key_of(paused)),
            "paused instrument {paused:?} must NOT be selected"
        );
    }

    // Zero false alarms on paused cohorts.
    assert!(
        sel.missing_index_chains.is_empty(),
        "paused SENSEX must not fire missing_index_chains: {:?}",
        sel.missing_index_chains
    );
    assert_eq!(sel.bse_index_underlyings_without_spot, 0);
    assert_eq!(sel.stock_option_underlyings, 0);
    assert!(!stock_options_are_pending(&sel));
    assert!(
        contract_verdict_reasons(&sel).is_empty(),
        "no false no_ladders / missing_index_chain verdict: {:?}",
        contract_verdict_reasons(&sel)
    );

    // Permutation invariance: reversing master rows yields identical output.
    let mut reversed = fx.rows.clone();
    reversed.reverse();
    let sel_rev = select_contract_universe_with_policy(
        &reversed,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        quote73_policy(),
    );
    assert_eq!(sel, sel_rev, "selector must be row-order invariant");
}

#[test]
fn test_w53_quote73_selector_skips_stubs_and_rolls_expired_expiries() {
    let mut rows = Vec::new();
    let mut next_id = 200_000_u64;

    // NIFTY: 1 expired, 1 stub (2 legs), expiry ON today (nearest), mid stub (3 legs), 2 future expiries.
    let expired_nifty = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_261_229,
        &[24_900, 25_000],
    );
    let stub_early_nifty = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_261_230,
        &[25_000], // only 2 legs (< 4) — actually put on 20261231 so today has real chain!
    );
    rows.truncate(rows.len() - stub_early_nifty.len());
    // Put stub on 20261231 (2 legs), real expiry on 20261230 (today, 4 legs), mid stub on 20270105 (3 legs),
    // real exp1 on 20270107 (4 legs), real exp2 on 20270114 (4 legs).
    let nifty_today = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_261_230,
        &[24_900, 25_000],
    );
    let nifty_stub_1 = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_261_231,
        &[25_000],
    );
    // 3-leg stub (CE+PE at 25_000 plus CE at 25_100 = 3 < 4)
    let mut nifty_stub_2 = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_270_105,
        &[25_000],
    );
    let id_3rd = next_id;
    next_id += 1;
    rows.push(master_option(
        id_3rd,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_270_105,
        25_100,
        MasterOptionLeg::Call,
    ));
    nifty_stub_2.push(sub(id_3rd, ExchangeSegment::NseFno));

    let nifty_exp1 = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_270_107,
        &[24_900, 25_000],
    );
    let nifty_exp2 = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_270_114,
        &[24_900, 25_000],
    );

    // BANKNIFTY: 1 stub (2 legs) + 2 real expiries.
    let bnf_stub = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "BANKNIFTY",
        20_261_230,
        &[52_000],
    );
    let bnf_exp0 = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "BANKNIFTY",
        20_270_107,
        &[51_900, 52_000],
    );
    let bnf_exp1 = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "BANKNIFTY",
        20_270_128,
        &[51_900, 52_000],
    );

    let sel_day0 = select_contract_universe_with_policy(
        &rows,
        &HashMap::new(),
        20_261_230,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        quote73_policy(),
    );
    assert_eq!(sel_day0.expiries_skipped_as_stubs, 3);
    assert_eq!(sel_day0.index_options, 5 * 4);
    let chosen0 = key_set(&sel_day0.instruments);
    let far0 = key_set(&sel_day0.far_expiry_option_keys);
    for &k in expired_nifty
        .iter()
        .chain(nifty_stub_1.iter())
        .chain(nifty_stub_2.iter())
        .chain(bnf_stub.iter())
    {
        assert!(!chosen0.contains(&key_of(k)), "expired/stub {k:?} leaked");
    }
    for &k in nifty_today.iter().chain(bnf_exp0.iter()) {
        assert!(chosen0.contains(&key_of(k)), "nearest expiry {k:?} missing");
        assert!(
            !far0.contains(&key_of(k)),
            "nearest expiry {k:?} must NOT be marked far"
        );
    }
    for &k in nifty_exp1
        .iter()
        .chain(nifty_exp2.iter())
        .chain(bnf_exp1.iter())
    {
        assert!(chosen0.contains(&key_of(k)), "far expiry {k:?} missing");
        assert!(
            far0.contains(&key_of(k)),
            "far expiry {k:?} must be in far_keys"
        );
    }

    // Rollover T+1 (`2026-12-31`): `nifty_today` expires automatically; `nifty_exp1`
    // promotes to nearest and drops out of `far_expiry_option_keys`!
    let sel_day1 = select_contract_universe_with_policy(
        &rows,
        &HashMap::new(),
        20_261_231,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        quote73_policy(),
    );
    let chosen1 = key_set(&sel_day1.instruments);
    let far1 = key_set(&sel_day1.far_expiry_option_keys);
    for &k in &nifty_today {
        assert!(
            !chosen1.contains(&key_of(k)),
            "expired day-0 leg must roll off"
        );
    }
    for &k in &nifty_exp1 {
        assert!(chosen1.contains(&key_of(k)));
        assert!(
            !far1.contains(&key_of(k)),
            "promoted nearest expiry {k:?} must leave far_expiry_option_keys"
        );
    }
    for &k in &nifty_exp2 {
        assert!(
            far1.contains(&key_of(k)),
            "remaining far expiry {k:?} stays far"
        );
    }
}

#[test]
fn test_w53_quote73_far_expiry_option_keys_exact_partition_and_default_policy_empty() {
    let fx = build_full_multi_tier_fixture();
    let sel_q73 = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        quote73_policy(),
    );

    let mut expected_far: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    for (_, keys) in fx.nifty_opt_by_exp.iter().skip(1) {
        expected_far.extend(keys.iter().copied().map(key_of));
    }
    for (_, keys) in fx.banknifty_opt_by_exp.iter().skip(1) {
        expected_far.extend(keys.iter().copied().map(key_of));
    }
    let actual_far = key_set(&sel_q73.far_expiry_option_keys);
    assert_eq!(
        sel_q73.far_expiry_option_keys.len(),
        actual_far.len(),
        "far_expiry_option_keys must contain no duplicates"
    );
    assert_eq!(
        actual_far, expected_far,
        "far_expiry_option_keys must be exact expiries 1..17 NIFTY U 1..5 BANKNIFTY"
    );

    // Zero nearest-expiry legs and zero futures in `far_expiry_option_keys`.
    for &k in fx.nifty_opt_by_exp[0]
        .1
        .iter()
        .chain(fx.banknifty_opt_by_exp[0].1.iter())
        .chain(fx.core_index_futs.iter())
    {
        assert!(!actual_far.contains(&key_of(k)));
    }

    // Default policy (`index_options_all_expiries = false`) keeps only nearest and empty far keys.
    let sel_default = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        UniverseSelectionPolicy::default(),
    );
    assert!(sel_default.far_expiry_option_keys.is_empty());
    assert_eq!(
        sel_default.index_options,
        fx.nifty_opt_by_exp[0].1.len() + fx.banknifty_opt_by_exp[0].1.len() + fx.sensex_opts.len()
    );
}

#[test]
fn test_w53_quote73_backup_rank_nearest_expiry_always_outranks_atm_2031_leap() {
    let mut rows = Vec::new();
    let mut next_id = 300_000_u64;

    // Nearest weekly NIFTY has deep wings (20_000 / 30_000 => 200,000 ppm from median 25_000).
    let nifty_near = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_261_231,
        &[20_000, 25_000, 30_000],
    );
    // 2031 NIFTY LEAP has exact median ATM strike (25_000 => distance_ppm == 0!).
    let nifty_leap_2031 = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_311_225,
        &[24_000, 25_000, 26_000],
    );

    // Nearest BANKNIFTY has deep wings (45_000 / 59_000), 2029 LEAP has exact ATM (52_000).
    let bnf_near = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "BANKNIFTY",
        20_261_231,
        &[45_000, 52_000, 59_000],
    );
    let bnf_leap_2029 = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "BANKNIFTY",
        20_291_227,
        &[51_000, 52_000, 53_000],
    );

    let sel = select_contract_universe_with_policy(
        &rows,
        &HashMap::new(),
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        quote73_policy(),
    );

    let near_set: HashSet<(u64, ExchangeSegment)> = nifty_near
        .iter()
        .chain(bnf_near.iter())
        .copied()
        .map(key_of)
        .collect();
    let leap_set: HashSet<(u64, ExchangeSegment)> = nifty_leap_2031
        .iter()
        .chain(bnf_leap_2029.iter())
        .copied()
        .map(key_of)
        .collect();
    assert_eq!(sel.backup_rank.len(), near_set.len() + leap_set.len());

    let max_near_pos = sel
        .backup_rank
        .iter()
        .enumerate()
        .filter(|(_, k)| near_set.contains(&key_of(**k)))
        .map(|(idx, _)| idx)
        .max()
        .expect("nearest legs present in backup_rank");
    let min_leap_pos = sel
        .backup_rank
        .iter()
        .enumerate()
        .filter(|(_, k)| leap_set.contains(&key_of(**k)))
        .map(|(idx, _)| idx)
        .min()
        .expect("LEAP legs present in backup_rank");

    assert!(
        max_near_pos < min_leap_pos,
        "EVERY nearest-expiry leg (even 200k-ppm wings) must outrank exact-ATM 2031 LEAPs \
         (max_near_pos={max_near_pos}, min_leap_pos={min_leap_pos})"
    );
    // Exact-ATM 2031 LEAPs (indices 2..4 of nifty_leap_2031) must still precede their own wings.
    let leap_atm_pos = sel
        .backup_rank
        .iter()
        .position(|k| *k == nifty_leap_2031[2])
        .expect("leap ATM present");
    let leap_wing_pos = sel
        .backup_rank
        .iter()
        .position(|k| *k == nifty_leap_2031[0])
        .expect("leap wing present");
    assert!(leap_atm_pos < leap_wing_pos);
}

#[test]
fn test_w53_quote73_capacity_binding_keeps_nearest_expiries_deterministically() {
    let fx = build_full_multi_tier_fixture();
    // 6 core futures + 3 full NIFTY expiries (36 legs) + half of 4th NIFTY expiry (6 legs) = 48.
    let tight_cap = 6 + 3 * 12 + 6;
    let sel = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        tight_cap,
        true,
        quote73_policy(),
    );

    assert_eq!(sel.instruments.len(), tight_cap);
    assert_eq!(sel.index_futures, 6);
    assert_eq!(sel.index_options, tight_cap - 6);
    assert!(sel.dropped_for_capacity > 0);

    let chosen = key_set(&sel.instruments);
    // All 6 core futures survive.
    for &k in &fx.core_index_futs {
        assert!(chosen.contains(&key_of(k)));
    }
    // Expiries 0, 1, 2 of NIFTY survive completely ahead of expiries 4..17.
    for (_, keys) in fx.nifty_opt_by_exp.iter().take(3) {
        for &k in keys {
            assert!(
                chosen.contains(&key_of(k)),
                "nearest NIFTY expiry leg dropped"
            );
        }
    }
    // Within boundary expiry 3 (`strikes = [24800, 24900, 25000, 25100, 25200, 25300]`,
    // median index 3 -> 25100), median-centered strikes survive ahead of far wing 24800.
    let boundary_keys = &fx.nifty_opt_by_exp[3].1;
    let survived_boundary = boundary_keys
        .iter()
        .filter(|k| chosen.contains(&key_of(**k)))
        .count();
    assert_eq!(survived_boundary, 6);
    assert!(
        chosen.contains(&key_of(boundary_keys[6])) && chosen.contains(&key_of(boundary_keys[7])),
        "median strike (25100) CE+PE must survive boundary trim"
    );
    assert!(
        !chosen.contains(&key_of(boundary_keys[0])) && !chosen.contains(&key_of(boundary_keys[1])),
        "farthest wing (24800) must give way first under capacity trim"
    );
    // Far LEAP expiries (4..17) take zero slots when capacity already bound at expiry 3.
    for (_, keys) in fx.nifty_opt_by_exp.iter().skip(4) {
        for &k in keys {
            assert!(!chosen.contains(&key_of(k)));
        }
    }
}

#[test]
fn test_w53_quote73_instant_single_flag_unpause_and_all_on_byte_parity() {
    let fx = build_full_multi_tier_fixture();
    let base_paused = UniverseSelectionPolicy {
        subscribe_nse_equities: false,
        subscribe_other_index_futures: false,
        subscribe_stock_futures: false,
        subscribe_stock_options: false,
        subscribe_sensex_options: false,
        subscribe_mcx: false,
        index_options_all_expiries: false,
    };

    // 1) Flip `subscribe_mcx = true` ONLY -> MCX futures + options return; others stay 0.
    let p_mcx = UniverseSelectionPolicy {
        subscribe_mcx: true,
        ..base_paused
    };
    let s_mcx = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        p_mcx,
    );
    assert_eq!(s_mcx.commodity_futures, fx.mcx_futs.len());
    assert_eq!(s_mcx.commodity_options, fx.mcx_opts.len());
    assert_eq!(s_mcx.index_futures, 6);
    assert_eq!(s_mcx.stock_futures, 0);
    assert_eq!(s_mcx.stock_options, 0);
    assert!(
        s_mcx
            .instruments
            .iter()
            .all(|i| i.segment != ExchangeSegment::BseFno)
    );

    // 2) Flip `subscribe_sensex_options = true` ONLY -> BSE SENSEX OPTIDX returns; others stay 0.
    let p_sensex = UniverseSelectionPolicy {
        subscribe_sensex_options: true,
        ..base_paused
    };
    let s_sensex = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        p_sensex,
    );
    let sensex_set = key_set(&s_sensex.instruments);
    for &k in &fx.sensex_opts {
        assert!(sensex_set.contains(&key_of(k)));
    }
    assert_eq!(s_sensex.index_futures, 6);
    assert_eq!(s_sensex.stock_futures, 0);
    assert_eq!(s_sensex.stock_options, 0);
    assert_eq!(s_sensex.commodity_futures, 0);
    assert_eq!(s_sensex.commodity_options, 0);

    // 3) Flip `subscribe_stock_futures = true` ONLY -> FUTSTK returns; others stay 0.
    let p_sfut = UniverseSelectionPolicy {
        subscribe_stock_futures: true,
        ..base_paused
    };
    let s_sfut = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        p_sfut,
    );
    assert_eq!(s_sfut.stock_futures, fx.stock_futs.len());
    assert_eq!(s_sfut.stock_options, 0);
    assert_eq!(s_sfut.index_futures, 6);
    assert_eq!(s_sfut.commodity_futures, 0);

    // 4) Flip `subscribe_stock_options = true` ONLY -> OPTSTK returns; others stay 0.
    let p_sopt = UniverseSelectionPolicy {
        subscribe_stock_options: true,
        ..base_paused
    };
    let s_sopt = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        p_sopt,
    );
    assert_eq!(s_sopt.stock_options, fx.stock_opts.len());
    assert_eq!(s_sopt.stock_futures, 0);
    assert_eq!(s_sopt.index_futures, 6);
    assert_eq!(s_sopt.commodity_futures, 0);

    // 5) Flip `subscribe_other_index_futures = true` ONLY -> FINNIFTY/MIDCPNIFTY/NIFTYNXT50/SENSEX futs return.
    let p_ofut = UniverseSelectionPolicy {
        subscribe_other_index_futures: true,
        ..base_paused
    };
    let s_ofut = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        p_ofut,
    );
    assert_eq!(
        s_ofut.index_futures,
        fx.core_index_futs.len() + fx.other_index_futs.len()
    );
    assert_eq!(s_ofut.stock_futures, 0);
    assert_eq!(s_ofut.stock_options, 0);
    assert_eq!(s_ofut.commodity_futures, 0);
    for &k in &fx.sensex_opts {
        assert!(!s_ofut.instruments.contains(&k));
    }

    // 6) All-on default policy matches legacy `select_contract_universe(...)` byte-for-byte!
    let legacy = select_contract_universe(&fx.rows, &fx.spots, TODAY_YMD, MAX_DAILY_UNIVERSE_SIZE);
    let policy_default = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        UniverseSelectionPolicy::default(),
    );
    assert_eq!(
        policy_default, legacy,
        "all-on default policy must match legacy select_contract_universe byte-for-byte"
    );
}

#[test]
fn test_selection_policy_from_config_toml_parity() {
    let base_path = repo_root().join("config/base.toml");
    let prod_path = repo_root().join("config/production.toml");

    let base_cfg: DhanUniverseConfig = Figment::new()
        .merge(Toml::file(&base_path))
        .extract_inner("dhan_universe")
        .expect("config/base.toml [dhan_universe] deserializes");
    let base_policy = selection_policy_from_config(&base_cfg);
    assert!(
        base_policy.is_default(),
        "config/base.toml must preserve Wave 52 default policy: {base_policy:?}"
    );
    assert_eq!(base_policy, UniverseSelectionPolicy::default());

    let prod_cfg: DhanUniverseConfig = Figment::new()
        .merge(Toml::file(&base_path))
        .merge(Toml::file(&prod_path))
        .extract_inner("dhan_universe")
        .expect("layered base.toml + production.toml [dhan_universe] deserializes");
    let prod_policy = selection_policy_from_config(&prod_cfg);
    assert_eq!(
        prod_policy,
        quote73_policy(),
        "config/production.toml must match Quote 73 policy"
    );
    assert!(
        !prod_cfg.cas_feed_enabled,
        "config/production.toml must pause cas_feed_enabled while NSE equities are paused"
    );
}

#[test]
fn test_w53_quote73_missing_nifty_or_banknifty_chain_still_triggers_verdict_reason() {
    let fx = build_full_multi_tier_fixture();
    let without_banknifty: Vec<MasterRow> = fx
        .rows
        .iter()
        .filter(|r| {
            !(r.class == InstrumentClass::IndexOption && r.underlying_symbol == "BANKNIFTY")
        })
        .cloned()
        .collect();

    let sel = select_contract_universe_with_policy(
        &without_banknifty,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        quote73_policy(),
    );
    assert_eq!(sel.missing_index_chains, vec!["BANKNIFTY"]);
    assert!(
        contract_verdict_reasons(&sel).contains(&"missing_index_chain"),
        "dropping BANKNIFTY must still fire missing_index_chain under Quote 73"
    );
}

#[test]
fn test_w53_paused_future_duplicates_do_not_increment_conflicting_future_duplicates() {
    let mut fx = build_full_multi_tier_fixture();
    // Inject conflicting duplicate rows on paused futures sharing identical `(security_id, segment)`:
    // 1) FINNIFTY FUTIDX (two different expiries on id 990_001)
    fx.rows.push(master_future(
        990_001,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexFuture,
        "FINNIFTY",
        20_261_231,
    ));
    fx.rows.push(master_future(
        990_001,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexFuture,
        "FINNIFTY",
        20_270_128,
    ));
    // 2) MCX GOLD FUTCOM (two different expiries on id 990_002)
    fx.rows.push(master_future(
        990_002,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_COMMODITY,
        InstrumentClass::CommodityFuture,
        "GOLD",
        20_261_231,
    ));
    fx.rows.push(master_future(
        990_002,
        CSV_EXCHANGE_MCX,
        CSV_SEGMENT_COMMODITY,
        InstrumentClass::CommodityFuture,
        "GOLD",
        20_270_128,
    ));
    // 3) NSE RELIANCE FUTSTK (two different expiries on id 990_003)
    fx.rows.push(master_future(
        990_003,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::StockFuture,
        "RELIANCE",
        20_261_231,
    ));
    fx.rows.push(master_future(
        990_003,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::StockFuture,
        "RELIANCE",
        20_270_128,
    ));

    // Under Quote 73 (all three cohorts paused), zero conflicting future duplicates counted.
    let sel_q73 = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        quote73_policy(),
    );
    assert_eq!(
        sel_q73.conflicting_future_duplicates, 0,
        "paused FINNIFTY/GOLD/RELIANCE future duplicates must not increment conflicting_future_duplicates"
    );

    // Mutant check: under default (all cohorts active), all 3 conflicting duplicates ARE detected!
    let sel_default = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        UniverseSelectionPolicy::default(),
    );
    assert_eq!(
        sel_default.conflicting_future_duplicates, 3,
        "active future duplicates must still increment conflicting_future_duplicates"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn proptest_w53_quote73_selector_invariants_order_capacity_and_far_expiry_partition(
        nifty_exp_count in 1usize..=6,
        bnf_exp_count in 1usize..=5,
        strikes_per_exp in 2usize..=6,
        capacity in 8usize..=250,
        all_expiries in any::<bool>(),
        sub_other_fut in any::<bool>(),
        sub_stock_fut in any::<bool>(),
        sub_stock_opt in any::<bool>(),
        sub_sensex_opt in any::<bool>(),
        sub_mcx in any::<bool>(),
    ) {
        let mut rows = Vec::new();
        let mut next_id = 500_000_u64;
        let mut key_meta: HashMap<(u64, ExchangeSegment), (&'static str, u32)> = HashMap::new();

        for &exp in NIFTY_18_EXPIRIES.iter().take(nifty_exp_count) {
            let strikes: Vec<i64> = (0..strikes_per_exp).map(|k| 25_000 + (k as i64) * 100).collect();
            for k in push_option_chain(
                &mut rows, &mut next_id, CSV_EXCHANGE_NSE, CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::IndexOption, "NIFTY", exp, &strikes,
            ) {
                key_meta.insert(key_of(k), ("NIFTY", exp));
            }
        }
        for &exp in BANKNIFTY_6_EXPIRIES.iter().take(bnf_exp_count) {
            let strikes: Vec<i64> = (0..strikes_per_exp).map(|k| 52_000 + (k as i64) * 100).collect();
            for k in push_option_chain(
                &mut rows, &mut next_id, CSV_EXCHANGE_NSE, CSV_SEGMENT_DERIVATIVE,
                InstrumentClass::IndexOption, "BANKNIFTY", exp, &strikes,
            ) {
                key_meta.insert(key_of(k), ("BANKNIFTY", exp));
            }
        }
        // Add one contract per pausable tier so policy flags are genuinely exercised.
        rows.push(master_future(next_id, CSV_EXCHANGE_BSE, CSV_SEGMENT_DERIVATIVE, InstrumentClass::IndexFuture, "SENSEX", 20_261_231));
        next_id += 1;
        rows.push(master_future(next_id, CSV_EXCHANGE_NSE, CSV_SEGMENT_DERIVATIVE, InstrumentClass::StockFuture, "RELIANCE", 20_261_231));
        next_id += 1;
        let _ = push_option_chain(&mut rows, &mut next_id, CSV_EXCHANGE_NSE, CSV_SEGMENT_DERIVATIVE, InstrumentClass::StockOption, "RELIANCE", 20_270_128, &[1_300, 1_310]);
        let _ = push_option_chain(&mut rows, &mut next_id, CSV_EXCHANGE_BSE, CSV_SEGMENT_DERIVATIVE, InstrumentClass::IndexOption, "SENSEX", 20_270_101, &[79_000, 79_100]);
        rows.push(master_future(next_id, CSV_EXCHANGE_MCX, CSV_SEGMENT_COMMODITY, InstrumentClass::CommodityFuture, "GOLD", 20_261_231));
        next_id += 1;
        let _ = push_option_chain(&mut rows, &mut next_id, CSV_EXCHANGE_MCX, CSV_SEGMENT_COMMODITY, InstrumentClass::CommodityOption, "GOLD", 20_270_128, &[76_000, 76_100]);

        let spots = HashMap::from([
            ("RELIANCE".to_owned(), 1_300 * 100),
            ("SENSEX".to_owned(), 79_000 * 100),
            ("GOLD".to_owned(), 76_000 * 100),
        ]);
        let policy = UniverseSelectionPolicy {
            subscribe_nse_equities: true,
            subscribe_other_index_futures: sub_other_fut,
            subscribe_stock_futures: sub_stock_fut,
            subscribe_stock_options: sub_stock_opt,
            subscribe_sensex_options: sub_sensex_opt,
            subscribe_mcx: sub_mcx,
            index_options_all_expiries: all_expiries,
        };

        let sel = select_contract_universe_with_policy(&rows, &spots, TODAY_YMD, capacity, true, policy);
        let mut reversed = rows.clone();
        reversed.reverse();
        let sel_rev = select_contract_universe_with_policy(&reversed, &spots, TODAY_YMD, capacity, true, policy);

        prop_assert_eq!(&sel, &sel_rev);
        prop_assert!(sel.instruments.len() <= capacity);

        if !sub_mcx {
            prop_assert!(sel.instruments.iter().all(|i| i.segment != ExchangeSegment::McxComm));
        }
        if !sub_sensex_opt && !sub_other_fut {
            prop_assert!(sel.instruments.iter().all(|i| i.segment != ExchangeSegment::BseFno));
        }
        if !all_expiries {
            prop_assert!(sel.far_expiry_option_keys.is_empty());
        } else {
            let chosen = key_set(&sel.instruments);
            for &k in &sel.far_expiry_option_keys {
                let kk = key_of(k);
                prop_assert!(chosen.contains(&kk));
                let (u, exp) = key_meta[&kk];
                let nearest = if u == "NIFTY" { NIFTY_18_EXPIRIES[0] } else { BANKNIFTY_6_EXPIRIES[0] };
                prop_assert!(exp > nearest, "nearest expiry must never be marked far");
            }
        }
    }
}

// ============================================================================
// PILLAR 2: EXPIRY SCOPE CHECK LAYER 1 & LAYER 2
// ============================================================================

#[test]
fn test_enforce_subscribe_expiry_scope_with_policy_admits_24_expiries_and_prunes_far_keys() {
    let mut fx = build_full_multi_tier_fixture();
    // Add a 2-leg NIFTY stub expiry (`20_270_105`) AND a paused OPTSTK RELIANCE row colliding on
    // the exact same `(995_001, NSE_FNO)` composite key, plus a paused FUTSTK RELIANCE colliding on
    // `(995_002, NSE_FNO)`. Under Quote 73, paused tiers must never shadow the refused stub's
    // `SelectorClass::IndexOption` count decrement in `selector_classes_with_policy`.
    let stub_id_opt = 995_001_u64;
    let stub_id_fut = 995_002_u64;
    fx.rows.push(master_option(
        stub_id_opt,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_270_105,
        25_000,
        MasterOptionLeg::Call,
    ));
    fx.rows.push(master_option(
        stub_id_fut,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_270_105,
        25_000,
        MasterOptionLeg::Put,
    ));
    fx.rows.push(master_option(
        stub_id_opt,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::StockOption,
        "RELIANCE",
        20_270_128,
        1_300,
        MasterOptionLeg::Call,
    ));
    fx.rows.push(master_future(
        stub_id_fut,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::StockFuture,
        "RELIANCE",
        20_270_128,
    ));

    let contracts = contract_rows_from_master(&fx.rows);
    let mut sel = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        quote73_policy(),
    );
    let expected_count = sel.instruments.len();
    let expected_index_opts = sel.index_options;
    let expected_far_count = sel.far_expiry_option_keys.len();

    // Layer 1 clean pass: admits ALL 18 NIFTY + 6 BANKNIFTY expiries + 6 futures.
    let l1 = enforce_subscribe_expiry_scope_with_policy(
        &mut sel,
        &contracts,
        TODAY_YMD,
        quote73_policy(),
    );
    assert_eq!(l1.checked, expected_count);
    assert_eq!(l1.off_expiry, 0);
    assert_eq!(l1.expired, 0);
    assert_eq!(l1.unknown, 0);
    assert!(l1.refused.is_empty());
    assert_eq!(sel.instruments.len(), expected_count);
    assert_eq!(sel.refused_off_expiry, 0);

    // Layer 2 clean pass: end-of-day candle audit admits every selected contract cleanly.
    let selected_ids: HashSet<(u64, &str)> = sel
        .instruments
        .iter()
        .map(|i| (i.security_id, CSV_EXCHANGE_NSE))
        .collect();
    let candle_rows: Vec<CandleContractRow> = contracts
        .iter()
        .filter(|r| selected_ids.contains(&(r.i, r.x.as_str())))
        .map(candle_row_for_contract)
        .collect();
    assert_eq!(candle_rows.len(), expected_count);

    let index = build_expiry_index_with_policy(&contracts, TODAY_YMD, quote73_policy());
    let (counts, sample) =
        classify_candle_contracts_with_policy(&candle_rows, &index, TODAY_YMD, quote73_policy());
    assert_eq!(counts.contracts_checked, expected_count);
    assert_eq!(counts.off_expiry, 0);
    assert_eq!(counts.expired, 0);
    assert_eq!(counts.unverifiable(), 0);
    assert!(sample.is_none());

    let (verdict, reason) = classify_expiry_scope(ExpiryScopeInputs {
        artifact_read: true,
        rows_read_ok: true,
        truncated: false,
        live_not_final: None,
        counts,
    });
    assert_eq!(verdict, ExpiryScopeVerdict::Clean, "reason={reason}");

    // Layer 1 refusal pruning & paused-tier collision class-count invariant:
    // Inject both refused far-expiry stub legs (colliding with paused OPTSTK / FUTSTK RELIANCE)
    // into `sel.instruments` and `sel.far_expiry_option_keys`.
    let stub_a = sub(stub_id_opt, ExchangeSegment::NseFno);
    let stub_b = sub(stub_id_fut, ExchangeSegment::NseFno);
    sel.instruments.push(stub_a);
    sel.instruments.push(stub_b);
    sel.far_expiry_option_keys.push(stub_a);
    sel.far_expiry_option_keys.push(stub_b);
    sel.index_options += 2;

    let l1_prune = enforce_subscribe_expiry_scope_with_policy(
        &mut sel,
        &contracts,
        TODAY_YMD,
        quote73_policy(),
    );
    assert_eq!(l1_prune.refused.len(), 2);
    assert!(l1_prune.refused.contains(&stub_a));
    assert!(l1_prune.refused.contains(&stub_b));
    assert_eq!(sel.instruments.len(), expected_count);
    assert_eq!(
        sel.far_expiry_option_keys.len(),
        expected_far_count,
        "refused far-expiry legs must be pruned from far_expiry_option_keys"
    );
    assert!(!sel.far_expiry_option_keys.contains(&stub_a));
    assert!(!sel.far_expiry_option_keys.contains(&stub_b));
    assert_eq!(
        sel.index_options, expected_index_opts,
        "paused OPTSTK/FUTSTK collisions must not corrupt index_options class-count decrement"
    );
    assert_eq!(sel.stock_options, 0);
    assert_eq!(sel.stock_futures, 0);
    assert_eq!(
        sel.index_futures + sel.index_options,
        sel.instruments.len(),
        "class counts must stay exact after Layer 1 refusal"
    );
}

#[test]
fn test_check_selected_expiries_with_policy_refuses_stubs_and_expired_under_all_expiries() {
    let mut rows = Vec::new();
    let mut next_id = 600_000_u64;
    let nifty_real = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_261_231,
        &[24_900, 25_000],
    );
    // Stub NIFTY expiry (< 4 legs)
    let nifty_stub = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_270_105,
        &[25_000],
    );
    // Expired NIFTY option
    let nifty_expired = push_option_chain(
        &mut rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_261_229,
        &[24_900, 25_000],
    );
    // Expired BANKNIFTY future
    let bnf_exp_fut_id = next_id;
    rows.push(master_future(
        bnf_exp_fut_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexFuture,
        "BANKNIFTY",
        20_261_229,
    ));
    let bnf_exp_fut = sub(bnf_exp_fut_id, ExchangeSegment::NseFno);

    let contracts = contract_rows_from_master(&rows);
    let probe = vec![nifty_real[0], nifty_stub[0], nifty_expired[0], bnf_exp_fut];
    let l1 = check_selected_expiries_with_policy(&probe, &contracts, TODAY_YMD, quote73_policy());
    assert_eq!(l1.off_expiry, 1, "stub expiry must be off_expiry in L1");
    assert_eq!(l1.expired, 2, "expired option + future must fail in L1");
    assert_eq!(l1.refused.len(), 3);
    assert!(!l1.refused.contains(&nifty_real[0]));

    let index = build_expiry_index_with_policy(&contracts, TODAY_YMD, quote73_policy());
    let candle_rows: Vec<CandleContractRow> = contracts
        .iter()
        .filter(|r| probe.iter().any(|p| p.security_id == r.i))
        .map(candle_row_for_contract)
        .collect();
    let (counts, sample) =
        classify_candle_contracts_with_policy(&candle_rows, &index, TODAY_YMD, quote73_policy());
    assert_eq!(counts.off_expiry, 1, "stub must be off_expiry in L2");
    assert_eq!(counts.expired, 2, "expired rows must count expired in L2");
    assert!(sample.is_some());
    let (verdict, reason) = classify_expiry_scope(ExpiryScopeInputs {
        artifact_read: true,
        rows_read_ok: true,
        truncated: false,
        live_not_final: None,
        counts,
    });
    assert_eq!(verdict, ExpiryScopeVerdict::Violation);
    assert_eq!(reason, "expired_and_off_expiry");
}

#[test]
fn test_classify_candle_contracts_with_policy_fail_closed_refuses_all_paused_tiers_under_quote73() {
    let fx = build_full_multi_tier_fixture();
    let contracts = contract_rows_from_master(&fx.rows);

    let active_nifty = fx.nifty_opt_by_exp[0].1[0];
    let active_bnf_fut = fx.core_index_futs[3];
    // One representative from EVERY paused tier:
    // OPTSTK, FUTSTK, BSE SENSEX OPTIDX, BSE SENSEX FUTIDX, MCX FUTCOM, MCX OPTFUT, FINNIFTY FUTIDX.
    let paused_samples = [
        ("OPTSTK RELIANCE", fx.stock_opts[0]),
        ("FUTSTK RELIANCE", fx.stock_futs[0]),
        ("BSE SENSEX OPTIDX", fx.sensex_opts[0]),
        ("BSE SENSEX FUTIDX", fx.other_index_futs[9]),
        ("MCX GOLD FUTCOM", fx.mcx_futs[0]),
        ("MCX GOLD OPTFUT", fx.mcx_opts[0]),
        ("NSE FINNIFTY FUTIDX", fx.other_index_futs[0]),
    ];

    let mut probe = vec![active_nifty, active_bnf_fut];
    probe.extend(paused_samples.iter().map(|(_, k)| *k));

    let l1 = check_selected_expiries_with_policy(&probe, &contracts, TODAY_YMD, quote73_policy());
    assert_eq!(
        l1.refused.len(),
        paused_samples.len(),
        "every paused tier contract must be fail-closed refused in L1: {l1:?}"
    );
    assert_eq!(l1.unknown, paused_samples.len());
    assert!(!l1.refused.contains(&active_nifty));
    assert!(!l1.refused.contains(&active_bnf_fut));
    for (label, k) in paused_samples {
        assert!(
            l1.refused.contains(&k),
            "paused {label} was NOT refused in L1"
        );
    }

    // Layer 2: every single paused contract must fail closed (never Clean!).
    let index = build_expiry_index_with_policy(&contracts, TODAY_YMD, quote73_policy());
    for (label, k) in paused_samples {
        let exch = match k.segment {
            ExchangeSegment::BseFno => CSV_EXCHANGE_BSE,
            ExchangeSegment::McxComm => CSV_EXCHANGE_MCX,
            _ => CSV_EXCHANGE_NSE,
        };
        let row = contracts
            .iter()
            .find(|r| r.i == k.security_id && r.x == exch)
            .unwrap_or_else(|| panic!("missing contract row for {label}"));
        let candle_rows = vec![candle_row_for_contract(row)];
        let (counts, _) = classify_candle_contracts_with_policy(
            &candle_rows,
            &index,
            TODAY_YMD,
            quote73_policy(),
        );
        assert!(
            counts.unverifiable() > 0 || counts.off_expiry > 0,
            "paused {label} must not pass L2 cleanly: {counts:?}"
        );
        let (verdict, _) = classify_expiry_scope(ExpiryScopeInputs {
            artifact_read: true,
            rows_read_ok: true,
            truncated: false,
            live_not_final: None,
            counts,
        });
        assert_ne!(
            verdict,
            ExpiryScopeVerdict::Clean,
            "paused {label} must NEVER classify as Clean in L2"
        );
    }
}

#[test]
fn test_build_expiry_index_with_policy_default_refuses_non_nearest_nifty_and_banknifty() {
    let fx = build_full_multi_tier_fixture();
    let contracts = contract_rows_from_master(&fx.rows);
    let default_policy = UniverseSelectionPolicy::default();

    let nifty_near = fx.nifty_opt_by_exp[0].1[0];
    let nifty_next = fx.nifty_opt_by_exp[1].1[0];
    let nifty_2031 = fx.nifty_opt_by_exp[17].1[0];
    let bnf_near = fx.banknifty_opt_by_exp[0].1[0];
    let bnf_next = fx.banknifty_opt_by_exp[1].1[0];

    let probe = vec![nifty_near, nifty_next, nifty_2031, bnf_near, bnf_next];
    let l1 = check_selected_expiries_with_policy(&probe, &contracts, TODAY_YMD, default_policy);
    assert_eq!(l1.off_expiry, 3);
    assert_eq!(l1.refused.len(), 3);
    assert!(!l1.refused.contains(&nifty_near));
    assert!(!l1.refused.contains(&bnf_near));
    assert!(l1.refused.contains(&nifty_next));
    assert!(l1.refused.contains(&nifty_2031));
    assert!(l1.refused.contains(&bnf_next));

    let index = build_expiry_index_with_policy(&contracts, TODAY_YMD, default_policy);
    let candle_rows: Vec<CandleContractRow> = contracts
        .iter()
        .filter(|r| probe.iter().any(|p| p.security_id == r.i))
        .map(candle_row_for_contract)
        .collect();
    let (counts, _) =
        classify_candle_contracts_with_policy(&candle_rows, &index, TODAY_YMD, default_policy);
    assert_eq!(counts.off_expiry, 3);
    let (verdict, reason) = classify_expiry_scope(ExpiryScopeInputs {
        artifact_read: true,
        rows_read_ok: true,
        truncated: false,
        live_not_final: None,
        counts,
    });
    assert_eq!(verdict, ExpiryScopeVerdict::Violation);
    assert_eq!(reason, "off_expiry");
}

#[test]
fn test_is_admitted_option_expiry_by_name_multi_expiry_stub_paused_and_ambiguous() {
    let mut fx = build_full_multi_tier_fixture();
    // Add a 2-leg stub expiry for NIFTY (< 4 legs) -> must NOT be admitted.
    let mut next_id = 980_000_u64;
    let _ = push_option_chain(
        &mut fx.rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::IndexOption,
        "NIFTY",
        20_270_105,
        &[25_000],
    );
    let contracts = contract_rows_from_master(&fx.rows);
    let index = build_expiry_index_with_policy(&contracts, TODAY_YMD, quote73_policy());

    // All 18 NIFTY & 6 BANKNIFTY real expiries admitted (`Some(true)`).
    for &exp in &NIFTY_18_EXPIRIES {
        assert_eq!(
            index.is_admitted_option_expiry_by_name(ExchangeSegment::NseFno, "NIFTY", exp),
            Some(true),
            "NIFTY real expiry {exp} must be admitted"
        );
    }
    for &exp in &BANKNIFTY_6_EXPIRIES {
        assert_eq!(
            index.is_admitted_option_expiry_by_name(ExchangeSegment::NseFno, "BANKNIFTY", exp),
            Some(true),
            "BANKNIFTY real expiry {exp} must be admitted"
        );
    }
    // Stub (< 4 legs) and unlisted future dates rejected (`Some(false)`).
    assert_eq!(
        index.is_admitted_option_expiry_by_name(ExchangeSegment::NseFno, "NIFTY", 20_270_105),
        Some(false)
    );
    assert_eq!(
        index.is_admitted_option_expiry_by_name(ExchangeSegment::NseFno, "NIFTY", 20_270_401),
        Some(false)
    );
    // Paused SENSEX (`BseFno`), `OPTSTK` (`RELIANCE`, `NseFno`), and MCX `GOLD` (`McxComm`) -> `None`.
    assert_eq!(
        index.is_admitted_option_expiry_by_name(ExchangeSegment::BseFno, "SENSEX", 20_270_101),
        None
    );
    assert_eq!(
        index.is_admitted_option_expiry_by_name(ExchangeSegment::NseFno, "RELIANCE", 20_270_128),
        None
    );
    assert_eq!(
        index.is_admitted_option_expiry_by_name(ExchangeSegment::McxComm, "GOLD", 20_270_128),
        None
    );

    // Ambiguous bucket collision: an `OPTSTK` bucket sharing `"NIFTY"` on `NseFno` alongside
    // `OPTIDX` `"NIFTY"` under `subscribe_stock_options = true, index_options_all_expiries = true`
    // must fail closed (`None`), never `Some(true)`.
    let _ = push_option_chain(
        &mut fx.rows,
        &mut next_id,
        CSV_EXCHANGE_NSE,
        CSV_SEGMENT_DERIVATIVE,
        InstrumentClass::StockOption,
        "NIFTY",
        20_270_128,
        &[24_900, 25_000],
    );
    let contracts_ambig = contract_rows_from_master(&fx.rows);
    let ambig_policy = UniverseSelectionPolicy {
        subscribe_stock_options: true,
        ..quote73_policy()
    };
    let index_ambig = build_expiry_index_with_policy(&contracts_ambig, TODAY_YMD, ambig_policy);
    assert_eq!(
        index_ambig.is_admitted_option_expiry_by_name(
            ExchangeSegment::NseFno,
            "NIFTY",
            NIFTY_18_EXPIRIES[0],
        ),
        None,
        "ambiguous OPTIDX/OPTSTK bucket collision on NIFTY must fail closed (None)"
    );
}

#[test]
fn test_set_installed_universe_policy_round_trip_serialized() {
    let _guard = GlobalFlagGuard::acquire();

    set_installed_universe_policy(quote73_policy());
    assert_eq!(installed_universe_policy(), quote73_policy());

    // Exercise every single bit independently to catch bitmask collision bugs.
    let single_bits = [
        UniverseSelectionPolicy {
            subscribe_nse_equities: true,
            ..quote73_policy()
        },
        UniverseSelectionPolicy {
            subscribe_other_index_futures: true,
            ..quote73_policy()
        },
        UniverseSelectionPolicy {
            subscribe_stock_futures: true,
            ..quote73_policy()
        },
        UniverseSelectionPolicy {
            subscribe_stock_options: true,
            ..quote73_policy()
        },
        UniverseSelectionPolicy {
            subscribe_sensex_options: true,
            ..quote73_policy()
        },
        UniverseSelectionPolicy {
            subscribe_mcx: true,
            ..quote73_policy()
        },
        UniverseSelectionPolicy {
            index_options_all_expiries: false,
            ..quote73_policy()
        },
        UniverseSelectionPolicy::default(),
    ];
    for p in single_bits {
        set_installed_universe_policy(p);
        assert_eq!(installed_universe_policy(), p);
    }
}

// ============================================================================
// PILLAR 3: ZERO-TICK 2028–2031 LEAP `TickGapDetector` & `topup_slots`
// ============================================================================

#[test]
fn test_w53_tick_gap_detector_zero_tick_2031_leap_exempt_while_nearest_option_alarms() {
    const NEAR_NIFTY: (u64, ExchangeSegment) = (700_001, ExchangeSegment::NseFno);
    const NEAR_BNF: (u64, ExchangeSegment) = (700_002, ExchangeSegment::NseFno);
    const LEAP_NIFTY_2031: (u64, ExchangeSegment) = (700_003, ExchangeSegment::NseFno);
    const LEAP_BNF_2029: (u64, ExchangeSegment) = (700_004, ExchangeSegment::NseFno);

    let mut detector = TickGapDetector::with_capacity(8, DetectorConfig::live_lane());
    let attach = 1_000_u64;
    assert!(detector.seed(NEAR_NIFTY, attach));
    assert!(detector.seed(NEAR_BNF, attach));
    assert!(detector.seed(LEAP_NIFTY_2031, attach));
    assert!(detector.seed(LEAP_BNF_2029, attach));

    detector.mark_far_expiry(LEAP_NIFTY_2031);
    detector.mark_far_expiry(LEAP_BNF_2029);

    // During warmup, none alarm.
    let during_warmup = attach + LIVE_ATTACH_WARMUP_MILLIS - 1;
    let near_warm = verdict_of(&detector, NEAR_NIFTY, during_warmup).expect("tracked");
    assert!(near_warm.warming_up);
    assert!(!near_warm.counts_toward_alarm());

    // Past warmup (10 min+) with ZERO ticks:
    let past_warmup = attach + LIVE_ATTACH_WARMUP_MILLIS + 1;
    for near_key in [NEAR_NIFTY, NEAR_BNF] {
        let rep = verdict_of(&detector, near_key, past_warmup).expect("near tracked");
        assert_eq!(rep.verdict, SilenceVerdict::NeverTicked);
        assert!(!rep.warming_up);
        assert!(!rep.alarm_sparse);
        assert!(
            rep.counts_toward_alarm(),
            "nearest option {near_key:?} outage MUST still trigger RISK-GAP-03"
        );
    }

    for leap_key in [LEAP_NIFTY_2031, LEAP_BNF_2029] {
        let rep = verdict_of(&detector, leap_key, past_warmup).expect("leap tracked");
        assert_eq!(
            rep.verdict,
            SilenceVerdict::NeverTicked,
            "raw NeverTicked verdict preserved for class rollup"
        );
        assert!(!rep.warming_up);
        assert!(!rep.sparse);
        assert!(rep.alarm_sparse);
        assert!(
            !rep.counts_toward_alarm(),
            "zero-tick far LEAP {leap_key:?} must NOT fire RISK-GAP-03"
        );
    }
}

#[test]
fn test_w53_tick_gap_detector_far_expiry_survives_replay_forget_and_clears_on_full_reset() {
    const LEAP: (u64, ExchangeSegment) = (710_001, ExchangeSegment::NseFno);
    const UNSEEDED: (u64, ExchangeSegment) = (710_999, ExchangeSegment::NseFno);

    let mut detector = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
    // Calling `mark_far_expiry` on an unseeded key is a safe O(1) no-op.
    detector.mark_far_expiry(UNSEEDED);
    assert!(verdict_of(&detector, UNSEEDED, 5_000).is_none());

    let t0 = 10_000_u64;
    assert!(detector.seed(LEAP, t0));
    detector.mark_far_expiry(LEAP);

    // `forget_replayed_ticks` preserves `far_expiry_option`.
    let t1 = t0 + 100_000;
    detector.forget_replayed_ticks(t1);
    let r1 = verdict_of(&detector, LEAP, t1 + LIVE_ATTACH_WARMUP_MILLIS + 1).expect("tracked");
    assert_eq!(r1.verdict, SilenceVerdict::NeverTicked);
    assert!(r1.alarm_sparse);
    assert!(!r1.counts_toward_alarm());

    // `reset_session_keep_seeded` also preserves `far_expiry_option`.
    let t2 = t1 + 100_000;
    detector.reset_session_keep_seeded(t2);
    let r2 = verdict_of(&detector, LEAP, t2 + LIVE_ATTACH_WARMUP_MILLIS + 1).expect("tracked");
    assert_eq!(r2.verdict, SilenceVerdict::NeverTicked);
    assert!(r2.alarm_sparse);
    assert!(!r2.counts_toward_alarm());

    // Full `reset_session` clears all slots including `far_expiry_option`.
    detector.reset_session();
    assert!(detector.seed(LEAP, t2));
    let r3 = verdict_of(&detector, LEAP, t2 + LIVE_ATTACH_WARMUP_MILLIS + 1).expect("re-seeded");
    assert!(!r3.alarm_sparse);
    assert!(r3.counts_toward_alarm());
}

#[test]
fn test_w53_topup_slots_and_feed_stack_far_expiry_detector_wiring_pin() {
    let topup = prod_source_no_comments("crates/app/src/dhan_feed_stack/topup_slots.rs");
    assert!(
        topup.contains("fn set_far_expiry_option_keys(")
            && topup.contains("fn is_far_expiry_option_key("),
        "topup_slots.rs must define set_far_expiry_option_keys & is_far_expiry_option_key"
    );

    let selector_src = prod_source_no_comments("crates/app/src/dhan_contract_universe.rs");
    assert!(
        selector_src.contains("topup_slots::set_far_expiry_option_keys(")
            && selector_src.contains("far_expiry_option_keys"),
        "dhan_contract_universe.rs must publish selection.far_expiry_option_keys into topup_slots"
    );

    let scope_src = prod_source_no_comments("crates/app/src/expiry_scope_check.rs");
    assert!(
        scope_src.contains("far_expiry_option_keys"),
        "expiry_scope_check.rs must prune refused keys from far_expiry_option_keys"
    );

    let stack = prod_source_no_comments("crates/app/src/dhan_feed_stack.rs");
    let mark_calls = stack.matches("self.detector.mark_far_expiry(").count();
    assert!(
        mark_calls >= 2,
        "dhan_feed_stack.rs must call self.detector.mark_far_expiry on both boot seed and live attach (found {mark_calls})"
    );
    assert!(
        stack.contains("is_far_expiry_option_key("),
        "dhan_feed_stack.rs must gate mark_far_expiry with is_far_expiry_option_key"
    );
}

// ============================================================================
// PILLAR 4: LIVE SPOT UNIVERSE (`dhan_live_universe`) & CAS
// ============================================================================

#[test]
fn test_w53_live_universe_idx_i_only_stays_master_sourced_and_keeps_all_indices_and_bse_sensex() {
    // Build a realistic mapping artifact JSON with 121 IDX_I spots (NIFTY 13, BANKNIFTY 25,
    // INDIA VIX 21, GIFTNIFTY 5024, BSE SENSEX 51 tagged BSE_INDEX, + 116 sectoral NSE indices)
    // and 40 NSE_EQ stocks.
    let mut rows_json = Vec::new();
    for (id, sym, idx_name) in [
        (13_u64, "NIFTY", "NSE_INDEX"),
        (25, "BANKNIFTY", "NSE_INDEX"),
        (21, "INDIA VIX", "NSE_INDEX"),
        (GIFTNIFTY_INDEX_SECURITY_ID, "GIFTNIFTY", "NSE_INDEX"),
        (BSE_SENSEX_INDEX_SECURITY_ID, "SENSEX", "BSE_INDEX"),
    ] {
        rows_json.push(format!(
            r#"{{"security_id":{id},"exchange_segment":{},"symbol":"{sym}","index_name":"{idx_name}"}}"#,
            EXCHANGE_SEGMENT_IDX_I
        ));
    }
    for i in 0..116_u64 {
        let id = 6_000 + i;
        rows_json.push(format!(
            r#"{{"security_id":{id},"exchange_segment":{},"symbol":"NSE_SECTOR_{i}","index_name":"NSE_INDEX"}}"#,
            EXCHANGE_SEGMENT_IDX_I
        ));
    }
    for i in 0..40_u64 {
        let id = 80_000 + i;
        rows_json.push(format!(
            r#"{{"security_id":{id},"exchange_segment":{},"symbol":"EQ_{i}","index_name":"Nifty Total Market"}}"#,
            EXCHANGE_SEGMENT_NSE_EQ
        ));
    }
    let body = format!(r#"{{"mappings":[{}]}}"#, rows_json.join(","));

    let parsed_entries = parse_mapping_artifact(&body).expect("valid mapping artifact");

    // Filter out NSE_EQ (mirroring `!cfg.subscribe_nse_equities`).
    let idx_only: Vec<MasterEntry> = parsed_entries
        .into_iter()
        .filter(|e| {
            ExchangeSegment::from_byte(e.exchange_segment_code) == Some(ExchangeSegment::IdxI)
        })
        .collect();
    assert_eq!(idx_only.len(), 121);

    let hardcoded_seeds = [
        sub(13, ExchangeSegment::IdxI),
        sub(25, ExchangeSegment::IdxI),
        sub(21, ExchangeSegment::IdxI),
        sub(BSE_SENSEX_INDEX_SECURITY_ID, ExchangeSegment::IdxI),
    ];
    let sel = select_live_universe(&hardcoded_seeds, Some(&idx_only), MAX_DAILY_UNIVERSE_SIZE);

    assert_eq!(
        sel.source,
        UniverseSource::MasterSourced,
        "IDX_I-only master must stay MasterSourced (never FellBackToIndices!)"
    );
    assert_eq!(
        sel.bse_index_ids,
        vec![BSE_SENSEX_INDEX_SECURITY_ID],
        "bse_index_ids must preserve BSE SENSEX (51)"
    );
    assert_eq!(sel.instruments.len(), 121);
    assert!(
        sel.instruments
            .iter()
            .all(|i| i.segment == ExchangeSegment::IdxI),
        "zero NSE_EQ must survive when subscribe_nse_equities = false"
    );
    for required in [
        13_u64,
        25,
        21,
        GIFTNIFTY_INDEX_SECURITY_ID,
        BSE_SENSEX_INDEX_SECURITY_ID,
        6_000,
        6_115,
    ] {
        assert!(
            sel.instruments
                .contains(&sub(required, ExchangeSegment::IdxI)),
            "missing IDX_I id {required}"
        );
    }

    // Production code pin verifying `dhan_live_universe.rs` applies `!subscribe_nse_equities`
    // in both `read_todays_live_universe` and `resolve_live_universe`.
    let live_src = prod_source_no_comments("crates/app/src/dhan_live_universe.rs");
    assert!(
        live_src.contains("subscribe_nse_equities"),
        "dhan_live_universe.rs must wire subscribe_nse_equities filter"
    );
}

#[test]
fn test_w53_read_todays_live_universe_and_resolve_filter_nse_equities_and_keep_idx_i() {
    let _guard = GlobalFlagGuard::acquire();
    let date_ist = "2099-12-30";

    let mut rows_json = Vec::new();
    for (id, sym, idx_name) in [
        (13_u64, "NIFTY", "NSE_INDEX"),
        (25, "BANKNIFTY", "NSE_INDEX"),
        (21, "INDIA VIX", "NSE_INDEX"),
        (GIFTNIFTY_INDEX_SECURITY_ID, "GIFTNIFTY", "NSE_INDEX"),
        (BSE_SENSEX_INDEX_SECURITY_ID, "SENSEX", "BSE_INDEX"),
    ] {
        rows_json.push(format!(
            r#"{{"security_id":{id},"exchange_segment":{},"symbol":"{sym}","index_name":"{idx_name}"}}"#,
            EXCHANGE_SEGMENT_IDX_I
        ));
    }
    for i in 0..10_u64 {
        let id = 6_200 + i;
        rows_json.push(format!(
            r#"{{"security_id":{id},"exchange_segment":{},"symbol":"NSE_SECTOR_{i}","index_name":"NSE_INDEX"}}"#,
            EXCHANGE_SEGMENT_IDX_I
        ));
    }
    for i in 0..25_u64 {
        let id = 81_000 + i;
        rows_json.push(format!(
            r#"{{"security_id":{id},"exchange_segment":{},"symbol":"EQ_{i}","index_name":"Nifty Total Market"}}"#,
            EXCHANGE_SEGMENT_NSE_EQ
        ));
    }
    let body = format!(r#"{{"mappings":[{}]}}"#, rows_json.join(","));
    let _artifact = TempArtifactGuard::write(ntm_spot_artifact_path(date_ist), &body);

    let mut cfg: DhanUniverseConfig = Figment::new()
        .merge(Toml::file(repo_root().join("config/base.toml")))
        .extract_inner("dhan_universe")
        .expect("base.toml [dhan_universe]");
    cfg.live_subscription_from_master = true;
    cfg.spot_universe_ntm_only = true;
    cfg.subscribe_nse_equities = false;

    let seeds = vec![
        sub(13, ExchangeSegment::IdxI),
        sub(25, ExchangeSegment::IdxI),
        sub(21, ExchangeSegment::IdxI),
        sub(BSE_SENSEX_INDEX_SECURITY_ID, ExchangeSegment::IdxI),
    ];

    // 1) `read_todays_live_universe` with `subscribe_nse_equities = false`:
    //    drops all 25 NSE_EQ stocks, keeps all 15 IDX_I spots (incl. INDIA VIX, GIFTNIFTY, SENSEX).
    let source_paused = TodaysUniverseSource {
        cfg: cfg.clone(),
        index_universe: seeds.clone(),
        capacity: MAX_DAILY_UNIVERSE_SIZE,
    };
    let (sel_paused, kind_paused) =
        read_todays_live_universe(&source_paused, date_ist).expect("today's NTM artifact read");
    assert_eq!(kind_paused, "ntm");
    assert_eq!(sel_paused.source, UniverseSource::MasterSourced);
    assert_eq!(sel_paused.instruments.len(), 15);
    assert!(
        sel_paused
            .instruments
            .iter()
            .all(|i| i.segment == ExchangeSegment::IdxI),
        "read_todays_live_universe must drop all NSE_EQ when subscribe_nse_equities = false"
    );
    assert_eq!(sel_paused.bse_index_ids, vec![BSE_SENSEX_INDEX_SECURITY_ID]);
    for required in [
        13_u64,
        25,
        21,
        GIFTNIFTY_INDEX_SECURITY_ID,
        BSE_SENSEX_INDEX_SECURITY_ID,
    ] {
        assert!(
            sel_paused
                .instruments
                .contains(&sub(required, ExchangeSegment::IdxI))
        );
    }

    // 2) `resolve_live_universe` with `subscribe_nse_equities = false` matches identically.
    let resolved_paused = resolve_live_universe(
        &cfg,
        seeds.clone(),
        date_ist,
        MAX_DAILY_UNIVERSE_SIZE,
        false,
    );
    assert_eq!(resolved_paused.len(), 15);
    assert!(
        resolved_paused
            .iter()
            .all(|i| i.segment == ExchangeSegment::IdxI)
    );
    for required in [
        13_u64,
        25,
        21,
        GIFTNIFTY_INDEX_SECURITY_ID,
        BSE_SENSEX_INDEX_SECURITY_ID,
    ] {
        assert!(resolved_paused.contains(&sub(required, ExchangeSegment::IdxI)));
    }

    // 3) Flipping `subscribe_nse_equities = true` immediately restores all 25 NSE_EQ stocks.
    cfg.subscribe_nse_equities = true;
    let source_on = TodaysUniverseSource {
        cfg: cfg.clone(),
        index_universe: seeds.clone(),
        capacity: MAX_DAILY_UNIVERSE_SIZE,
    };
    let (sel_on, _) =
        read_todays_live_universe(&source_on, date_ist).expect("today's NTM artifact with eq on");
    assert_eq!(sel_on.instruments.len(), 15 + 25);
    assert_eq!(
        sel_on
            .instruments
            .iter()
            .filter(|i| i.segment == ExchangeSegment::NseEquity)
            .count(),
        25
    );
    let resolved_on = resolve_live_universe(&cfg, seeds, date_ist, MAX_DAILY_UNIVERSE_SIZE, false);
    assert_eq!(resolved_on.len(), 15 + 25);
}

#[test]
fn test_w53_cas_cohort_excludes_giftnifty_and_respects_nse_equities_flag() {
    let _guard = GlobalFlagGuard::acquire();

    let main_feed = vec![
        sub(13, ExchangeSegment::IdxI),
        sub(25, ExchangeSegment::IdxI),
        sub(21, ExchangeSegment::IdxI),
        sub(GIFTNIFTY_INDEX_SECURITY_ID, ExchangeSegment::IdxI),
        sub(BSE_SENSEX_INDEX_SECURITY_ID, ExchangeSegment::IdxI),
        sub(2_885, ExchangeSegment::NseEquity),
        // Composite-key twin: same numeric ID 5024 on NSE_EQ (NOT GIFTNIFTY index).
        sub(GIFTNIFTY_INDEX_SECURITY_ID, ExchangeSegment::NseEquity),
    ];

    // Equities enabled: exclude GIFTNIFTY (5024, IdxI) & BSE SENSEX (51, IdxI); keep NSE_EQ twin!
    set_cas_include_nse_equities(true);
    assert!(cas_include_nse_equities());
    let cohort_eq_on = build_cas_cohort(&main_feed);
    let prio_eq_on = build_cas_cohort_prioritized(&main_feed, &[], 500).instruments;
    for cohort in [&cohort_eq_on, &prio_eq_on] {
        assert!(!cohort.contains(&sub(GIFTNIFTY_INDEX_SECURITY_ID, ExchangeSegment::IdxI)));
        assert!(!cohort.contains(&sub(BSE_SENSEX_INDEX_SECURITY_ID, ExchangeSegment::IdxI)));
        assert!(cohort.contains(&sub(13, ExchangeSegment::IdxI)));
        assert!(cohort.contains(&sub(25, ExchangeSegment::IdxI)));
        assert!(cohort.contains(&sub(21, ExchangeSegment::IdxI)));
        assert!(cohort.contains(&sub(2_885, ExchangeSegment::NseEquity)));
        assert!(
            cohort.contains(&sub(
                GIFTNIFTY_INDEX_SECURITY_ID,
                ExchangeSegment::NseEquity
            )),
            "composite-key (5024, NSE_EQ) must NOT be misclassified as GIFTNIFTY IDX_I"
        );
    }

    // Equities paused (`!cas_include_nse_equities()`): exclude ALL NSE_EQ plus GIFTNIFTY & SENSEX.
    set_cas_include_nse_equities(false);
    assert!(!cas_include_nse_equities());
    let cohort_eq_off = build_cas_cohort(&main_feed);
    let prio_eq_off = build_cas_cohort_prioritized(&main_feed, &[], 500).instruments;
    for cohort in [&cohort_eq_off, &prio_eq_off] {
        assert_eq!(
            cohort.len(),
            3,
            "only NSE IDX_I 13/25/21 remain: {cohort:?}"
        );
        assert!(cohort.iter().all(|i| i.segment == ExchangeSegment::IdxI));
        assert!(!cohort.contains(&sub(GIFTNIFTY_INDEX_SECURITY_ID, ExchangeSegment::IdxI)));
        assert!(!cohort.contains(&sub(BSE_SENSEX_INDEX_SECURITY_ID, ExchangeSegment::IdxI)));
    }
}

#[test]
fn test_w53_pool_supervisor_cas_dedup_giftnifty_strip_wiring_pin() {
    let cas_src = prod_source_no_comments("crates/core/src/websocket/pool_supervisor/cas.rs");
    assert!(
        cas_src.contains("GIFTNIFTY_INDEX_SECURITY_ID"),
        "pool_supervisor/cas.rs must strip GIFTNIFTY_INDEX_SECURITY_ID in dedup_cas_instruments"
    );
    assert!(
        cas_src.contains("BSE_ONLY_INDEX_IDS"),
        "pool_supervisor/cas.rs must retain BSE_ONLY_INDEX_IDS strip"
    );
}

// ============================================================================
// PILLAR 5: COVERAGE REPORT & CROSS-VERIFY
// ============================================================================

#[test]
fn test_w53_coverage_report_quote73_paused_day_121_spots_and_24_expiries_is_clean() {
    let day = d(2026, 12, 30);
    let fx = build_full_multi_tier_fixture();
    let contracts = contract_rows_from_master(&fx.rows);

    // Build 121 IDX_I spots (NIFTY 13, BANKNIFTY 25, INDIA VIX 21, BSE SENSEX 51,
    // silent GIFTNIFTY 5024 with NO candle, + 116 sectoral NSE indices with candles).
    let mut spot_wanted = vec![
        SpotName {
            key: (13, EXCHANGE_SEGMENT_IDX_I),
            symbol: "NIFTY".to_owned(),
        },
        SpotName {
            key: (25, EXCHANGE_SEGMENT_IDX_I),
            symbol: "BANKNIFTY".to_owned(),
        },
        SpotName {
            key: (21, EXCHANGE_SEGMENT_IDX_I),
            symbol: "INDIA VIX".to_owned(),
        },
        SpotName {
            key: (BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I),
            symbol: "SENSEX".to_owned(),
        },
        SpotName {
            key: (GIFTNIFTY_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I),
            symbol: "GIFTNIFTY".to_owned(),
        },
    ];
    for i in 0..116_u64 {
        spot_wanted.push(SpotName {
            key: (6_000 + i, EXCHANGE_SEGMENT_IDX_I),
            symbol: format!("NSE_SECTOR_{i}"),
        });
    }
    assert_eq!(spot_wanted.len(), 121);

    let mut spot_subscribed: HashMap<CoverageKey, u32> = HashMap::new();
    let mut candles: HashSet<CoverageKey> = HashSet::new();
    for s in &spot_wanted {
        spot_subscribed.insert(s.key, hms(9, 0, 0));
        // Deliberately OMIT GIFTNIFTY (5024) from candles to prove quiet GIFTNIFTY stays Clean!
        if s.key.0 != GIFTNIFTY_INDEX_SECURITY_ID {
            candles.insert(s.key);
        }
    }

    // Select active Quote 73 contracts (6 core futures + all 24 NIFTY/BANKNIFTY option expiries).
    let sel = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        quote73_policy(),
    );
    let mut rec = ContractDayRecord::new(day);
    rec.finished = true;
    for inst in &sel.instruments {
        let key = (inst.security_id, inst.segment.binary_code());
        rec.insert(
            key,
            ContractEntry {
                state: SentState::Sent,
                first_secs: Some(hms(9, 5, 0)),
            },
        );
        candles.insert(key);
    }

    let names = NamesRecord {
        date_ist: "2026-12-30".to_owned(),
        names_checked: true,
        ..NamesRecord::default()
    };
    let inputs = CoverageInputs {
        day,
        today_ymd: TODAY_YMD,
        open_secs: hms(9, 15, 0),
        contracts: Some(&contracts),
        record: Some(&rec),
        spot_wanted: Some(&spot_wanted),
        fno_spots: None,
        spot_subscribed: Some(&spot_subscribed),
        candles: Some(&candles),
        packets: Some(&candles),
        names: Some(&names),
    };

    let clean = build_coverage_with_policy(&inputs, quote73_policy());
    assert_eq!(clean.verdict, CoverageVerdict::Clean, "{clean:?}");
    assert!(clean.gaps.is_empty(), "unexpected gaps: {:?}", clean.gaps);
    assert!(clean.without_options.is_empty());
    assert!(clean.without_futures.is_empty());
    assert!(clean.spot_names.is_empty());

    // Mutant check: the exact same paused-day inputs MUST flag Short under default policy.
    let default_rep = build_coverage_with_policy(&inputs, UniverseSelectionPolicy::default());
    assert_eq!(default_rep.verdict, CoverageVerdict::Short);
    assert!(default_rep.gaps.contains(&"no_fno_stock_list"));
    assert!(default_rep.without_options.contains(&"SENSEX".to_owned()));
    assert!(default_rep.without_options.contains(&"GOLD".to_owned()));
    assert!(default_rep.without_options.contains(&"RELIANCE".to_owned()));
}

#[test]
fn test_w53_coverage_report_quote73_still_catches_real_missing_nifty_or_banknifty() {
    let day = d(2026, 12, 30);
    let fx = build_full_multi_tier_fixture();
    let contracts = contract_rows_from_master(&fx.rows);
    let sel = select_contract_universe_with_policy(
        &fx.rows,
        &fx.spots,
        TODAY_YMD,
        MAX_DAILY_UNIVERSE_SIZE,
        true,
        quote73_policy(),
    );

    let spot_wanted = vec![
        SpotName {
            key: (13, EXCHANGE_SEGMENT_IDX_I),
            symbol: "NIFTY".to_owned(),
        },
        SpotName {
            key: (21, EXCHANGE_SEGMENT_IDX_I),
            symbol: "INDIA VIX".to_owned(),
        },
        SpotName {
            key: (GIFTNIFTY_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I),
            symbol: "GIFTNIFTY".to_owned(),
        },
    ];
    let spot_subscribed: HashMap<CoverageKey, u32> =
        spot_wanted.iter().map(|s| (s.key, hms(9, 0, 0))).collect();
    let mut rec = ContractDayRecord::new(day);
    rec.finished = true;
    let mut candles: HashSet<CoverageKey> = HashSet::new();
    candles.insert((13, EXCHANGE_SEGMENT_IDX_I));
    // Deliberately drop INDIA VIX (21) candle -> real missing active spot MUST report Short!
    for inst in &sel.instruments {
        let key = (inst.security_id, inst.segment.binary_code());
        rec.insert(
            key,
            ContractEntry {
                state: SentState::Sent,
                first_secs: Some(hms(9, 5, 0)),
            },
        );
        candles.insert(key);
    }

    let names = NamesRecord {
        date_ist: "2026-12-30".to_owned(),
        names_checked: true,
        ..NamesRecord::default()
    };
    let inputs_missing_vix = CoverageInputs {
        day,
        today_ymd: TODAY_YMD,
        open_secs: hms(9, 15, 0),
        contracts: Some(&contracts),
        record: Some(&rec),
        spot_wanted: Some(&spot_wanted),
        fno_spots: None,
        spot_subscribed: Some(&spot_subscribed),
        candles: Some(&candles),
        packets: Some(&candles),
        names: Some(&names),
    };
    let rep_vix = build_coverage_with_policy(&inputs_missing_vix, quote73_policy());
    assert_eq!(rep_vix.verdict, CoverageVerdict::Short);
    assert!(
        rep_vix.spot_names.iter().any(|n| n.name == "INDIA VIX"),
        "missing active INDIA VIX spot must still fail under Quote 73: {:?}",
        rep_vix.spot_names
    );

    // Restore INDIA VIX: now subscribed GIFTNIFTY (0 daytime candles) passes Clean!
    candles.insert((21, EXCHANGE_SEGMENT_IDX_I));
    let inputs_subscribed_gift = CoverageInputs {
        day,
        today_ymd: TODAY_YMD,
        open_secs: hms(9, 15, 0),
        contracts: Some(&contracts),
        record: Some(&rec),
        spot_wanted: Some(&spot_wanted),
        fno_spots: None,
        spot_subscribed: Some(&spot_subscribed),
        candles: Some(&candles),
        packets: Some(&candles),
        names: Some(&names),
    };
    let rep_subscribed_gift = build_coverage_with_policy(&inputs_subscribed_gift, quote73_policy());
    assert_eq!(
        rep_subscribed_gift.verdict,
        CoverageVerdict::Clean,
        "subscribed GIFTNIFTY with 0 NSE daytime candles must pass Clean: {rep_subscribed_gift:?}"
    );

    // Unsubscribed GIFTNIFTY (in spot_wanted, absent from spot_subscribed) MUST fail Short!
    let mut sub_without_gift = spot_subscribed.clone();
    sub_without_gift.remove(&(GIFTNIFTY_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I));
    let inputs_unsubscribed_gift = CoverageInputs {
        spot_subscribed: Some(&sub_without_gift),
        ..inputs_subscribed_gift
    };
    let rep_unsubscribed_gift =
        build_coverage_with_policy(&inputs_unsubscribed_gift, quote73_policy());
    assert_eq!(
        rep_unsubscribed_gift.verdict,
        CoverageVerdict::Short,
        "unsubscribed GIFTNIFTY must fail coverage (Short)"
    );
    assert!(
        rep_unsubscribed_gift
            .spot_names
            .iter()
            .any(|n| n.name == "GIFTNIFTY"),
        "unsubscribed GIFTNIFTY must be named in spot_names: {:?}",
        rep_unsubscribed_gift.spot_names
    );

    // Drop ALL BANKNIFTY futures from record + candles -> must report Short!
    let mut rec_no_bnf_fut = ContractDayRecord::new(day);
    rec_no_bnf_fut.finished = true;
    let bnf_fut_set: HashSet<u64> = fx.core_index_futs[3..6]
        .iter()
        .map(|i| i.security_id)
        .collect();
    for inst in &sel.instruments {
        if bnf_fut_set.contains(&inst.security_id) {
            candles.remove(&(inst.security_id, inst.segment.binary_code()));
            continue;
        }
        rec_no_bnf_fut.insert(
            (inst.security_id, inst.segment.binary_code()),
            ContractEntry {
                state: SentState::Sent,
                first_secs: Some(hms(9, 5, 0)),
            },
        );
    }
    let inputs_no_bnf_fut = CoverageInputs {
        day,
        today_ymd: TODAY_YMD,
        open_secs: hms(9, 15, 0),
        contracts: Some(&contracts),
        record: Some(&rec_no_bnf_fut),
        spot_wanted: Some(&spot_wanted),
        fno_spots: None,
        spot_subscribed: Some(&spot_subscribed),
        candles: Some(&candles),
        packets: Some(&candles),
        names: Some(&names),
    };
    let rep_bnf = build_coverage_with_policy(&inputs_no_bnf_fut, quote73_policy());
    assert_eq!(rep_bnf.verdict, CoverageVerdict::Short);
    assert!(
        rep_bnf.without_futures.contains(&"BANKNIFTY".to_owned()),
        "missing BANKNIFTY future must report Short under Quote 73: {:?}",
        rep_bnf.without_futures
    );
}

#[test]
fn test_w53_crossverify_targets_skip_giftnifty_and_keep_core_indices() {
    let day = d(2026, 12, 30);
    let boot_set = vec![
        sub(13, ExchangeSegment::IdxI),
        sub(25, ExchangeSegment::IdxI),
        sub(21, ExchangeSegment::IdxI),
        sub(BSE_SENSEX_INDEX_SECURITY_ID, ExchangeSegment::IdxI),
        sub(GIFTNIFTY_INDEX_SECURITY_ID, ExchangeSegment::IdxI),
        sub(6_001, ExchangeSegment::IdxI),
        // Composite-key twin: (5024, NSE_EQ) is an equity, NOT GIFTNIFTY IDX_I!
        sub(GIFTNIFTY_INDEX_SECURITY_ID, ExchangeSegment::NseEquity),
    ];

    let (targets_boot, skipped_boot) = crossverify_targets_with_skipped(&boot_set);
    assert_eq!(skipped_boot, 1, "only (5024, IDX_I) GIFTNIFTY skipped");
    assert_eq!(targets_boot.len(), 6);
    assert!(!targets_boot.iter().any(|t| t.security_id
        == i64::try_from(GIFTNIFTY_INDEX_SECURITY_ID).unwrap()
        && t.segment == "IDX_I"));
    for required_idx in [13_i64, 25, 21, 51, 6_001] {
        assert!(
            targets_boot
                .iter()
                .any(|t| t.security_id == required_idx && t.segment == "IDX_I"),
            "core index {required_idx} must remain in crossverify targets"
        );
    }
    assert!(
        targets_boot
            .iter()
            .any(|t| t.security_id == 5_024 && t.segment == "NSE_EQ"),
        "composite-key (5024, NSE_EQ) must NOT be skipped"
    );

    // Day-record path must apply the exact same GIFTNIFTY skip.
    let mut record = SpotDayRecord::new(day);
    let _ = record.merge(&boot_set, hms(9, 0, 0), UniverseBasis::MasterList);
    let (targets_rec, skipped_rec, _) = targets_from_day_record(Some(&record), &boot_set);
    assert_eq!(skipped_rec, 1);
    assert_eq!(targets_rec.len(), 6);
    assert!(
        !targets_rec
            .iter()
            .any(|t| t.security_id == 5_024 && t.segment == "IDX_I")
    );
    for required_idx in [13_i64, 25, 21, 51, 6_001] {
        assert!(
            targets_rec
                .iter()
                .any(|t| t.security_id == required_idx && t.segment == "IDX_I")
        );
    }
}

#[test]
fn test_w53_crossverify_completeness_threshold_and_never_excuses_rest_errors() {
    // Exact 5% (`MAX_MARKER_REST_FAILURE_PERCENT`) boundary verification.
    assert!(run_is_complete(false, false, 0, 120));
    assert!(run_is_complete(false, false, 5, 100));
    assert!(!run_is_complete(false, false, 6, 100));
    assert!(!run_is_complete(false, false, 1, 19));
    assert!(!run_is_complete(true, false, 0, 100));
    assert!(!run_is_complete(false, true, 0, 100));

    // Production-code wiring pin proving cross-subtraction is impossible:
    // 1) `dhan_live_crossverify.rs` tracks exact per-target `rest_no_candles_without_live`
    //    ONLY when the target's failure kind is `NoCandles` AND the exact `(security_id, segment)`
    //    had zero live bars.
    let xv_core = prod_source_no_comments("crates/app/src/dhan_live_crossverify.rs");
    assert!(
        xv_core.contains("pub rest_no_candles_without_live: usize"),
        "RunReport must expose rest_no_candles_without_live"
    );
    let inc_idx = xv_core
        .find("rest_no_candles_without_live = rest_no_candles_without_live.saturating_add(1)")
        .expect("per-target rest_no_candles_without_live increment must exist");
    let inc_ctx = &xv_core[inc_idx.saturating_sub(350)..(inc_idx + 120).min(xv_core.len())];
    assert!(inc_ctx.contains("XverifyFetchFailureKind::NoCandles"));
    assert!(inc_ctx.contains("our_minutes.contains_key"));
    assert!(inc_ctx.contains("b.security_id == target.security_id"));

    // 2) `dhan_live_crossverify_boot.rs::effective_completeness_counts` deducts
    //    `report.rest_no_candles_without_live` (NEVER `empty_both` cross-subtraction,
    //    NEVER `RateLimited`/`Http5xx`, and refuses `effective_targets == 0`), wired
    //    with `nse_equities_subscription_enabled()` at the call site.
    let xv_boot = prod_source_no_comments("crates/app/src/dhan_live_crossverify_boot.rs");
    assert!(
        xv_boot.contains("nse_equities_subscription_enabled()"),
        "dhan_live_crossverify_boot.rs must wire nse_equities_subscription_enabled()"
    );
    let fn_start = xv_boot
        .find("fn effective_completeness_counts(")
        .expect("effective_completeness_counts must exist");
    let fn_body = &xv_boot[fn_start..(fn_start + 1_100).min(xv_boot.len())];
    assert!(fn_body.contains("nse_equities_enabled"));
    assert!(fn_body.contains("report.comparison.is_vacuous()"));
    assert!(fn_body.contains(r#"t.segment == "IDX_I""#));
    assert!(fn_body.contains("rest_no_candles_without_live"));
    assert!(fn_body.contains("effective_targets == 0"));
    assert!(
        !fn_body.contains("empty_both"),
        "effective_completeness_counts must not use cross-target empty_both subtraction"
    );
    assert!(
        !fn_body.contains("RateLimited") && !fn_body.contains("Http5xx"),
        "effective_completeness_counts must NEVER excuse RateLimited or Http5xx!"
    );
}

// ============================================================================
// PILLAR 6: MCX-PAUSE END-TO-END SCHEDULER PARITY (SERIALIZED + RAII RESTORE)
// ============================================================================

#[test]
fn test_w53_mcx_pause_market_hours_drain_hold_replay_export_and_brutex_parity() {
    let _guard = GlobalFlagGuard::acquire();
    let cal = make_calendar();
    let summer = d(2026, 7, 15); // Wednesday, US DST -> MCX 23:30 / 23:34
    let winter = d(2026, 12, 16); // Wednesday, US standard -> MCX 23:55 / 23:59
    let trading = SessionDayInfo {
        trading: true,
        muhurat_end_secs: None,
    };

    // 1) MCX PAUSED (`subscribe_mcx = false`) -> NSE-only 15:45 / 15:50 / 16:15!
    set_mcx_subscription_enabled(false);
    assert!(!mcx_subscription_enabled());
    assert_eq!(
        effective_fallback_persist_end_secs_ist(),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );

    for day in [summer, winter] {
        assert_eq!(
            effective_session_persist_end_secs_ist(day),
            TICK_PERSIST_END_SECS_OF_DAY_IST
        );
        assert_eq!(
            effective_session_close_secs_ist(day),
            TICK_PERSIST_END_SECS_OF_DAY_IST
        );
        assert!(!has_mcx_evening_session_on(day, true, false, false));
        assert!(
            uses_early_ssm_write_window(day),
            "drain_hold must switch to early 16:30 SSM stop window when MCX paused"
        );
        // Hold window releases right at 15:45:00 IST instead of 23:34/23:59.
        assert!(tick_replay_window_on(Some(&cal), day, hms(15, 44, 59)));
        assert!(!tick_replay_window_on(Some(&cal), day, hms(15, 45, 0)));
        assert!(!depth_replay_held_on(Some(&cal), day, hms(15, 45, 0)));

        // Daily export opens at NSE 15:50 (`EXPORT_OPEN_SECS_IST`), brutex final at 16:15.
        assert_eq!(
            export_open_secs_on(day, trading),
            Some(EXPORT_OPEN_SECS_IST)
        );
        assert_eq!(
            candle_final_target_secs_on(day, trading),
            Some(hms(16, 15, 0))
        );
    }

    // 2) MCX RESTORED (`subscribe_mcx = true`) -> Choice B 23:30/23:34 & 23:55/23:59!
    set_mcx_subscription_enabled(true);
    assert!(mcx_subscription_enabled());
    assert_eq!(
        effective_fallback_persist_end_secs_ist(),
        MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS
    );

    for (day, close_secs, persist_secs) in [
        (
            summer,
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS,
        ),
        (
            winter,
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS,
        ),
    ] {
        assert_eq!(effective_session_close_secs_ist(day), close_secs);
        assert_eq!(effective_session_persist_end_secs_ist(day), persist_secs);
        assert!(has_mcx_evening_session_on(day, true, false, false));
        assert!(!uses_early_ssm_write_window(day));
        assert!(tick_replay_window_on(Some(&cal), day, hms(16, 0, 0)));
        assert!(depth_replay_held_on(Some(&cal), day, hms(16, 0, 0)));
        assert!(!tick_replay_window_on(Some(&cal), day, persist_secs));
        assert!(
            export_open_secs_on(day, trading).expect("open") > EXPORT_OPEN_SECS_IST,
            "Choice B export must wait past MCX close"
        );
        assert_eq!(candle_final_target_secs_on(day, trading), Some(86_400));
    }
}

#[test]
fn test_w53_mcx_pause_audit_and_verification_schedulers_parity() {
    let _guard = GlobalFlagGuard::acquire();
    let cal = make_calendar();
    let summer = d(2026, 7, 15);
    let winter = d(2026, 12, 16);

    // 1) MCX PAUSED: no post-MCX coverage / expiry-scope / TF verify passes; NSE 15:45/15:50 windows.
    set_mcx_subscription_enabled(false);
    for day in [summer, winter] {
        assert!(!should_run_post_mcx_coverage_report(&cal, day));
        assert!(!should_run_post_mcx_expiry_scope_check(&cal, day));
        assert!(decide_mcx_tf_verify_plan(day, hms(23, 50, 0), &cal).is_empty());
        assert!(!exclude_mcx_from_pass(day, day, hms(16, 0, 0)));
        assert_eq!(
            conservation_check_secs_for_day(&cal, day),
            TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST
        );
        let (_, end_ns) = session_window_nanos(&cal, day).expect("trading day window");
        assert_eq!(
            end_ns,
            i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST) * NANOS_PER_SEC
        );
        assert!(!inside_session_day_at(day, hms(15, 45, 0)));
    }

    // 2) MCX RESTORED: post-MCX audits and verification passes activate immediately.
    set_mcx_subscription_enabled(true);
    for (day, close_secs) in [
        (summer, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
        (winter, MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
    ] {
        assert!(should_run_post_mcx_coverage_report(&cal, day));
        assert!(should_run_post_mcx_expiry_scope_check(&cal, day));
        assert!(!decide_mcx_tf_verify_plan(day, hms(23, 50, 0), &cal).is_empty());
        assert!(exclude_mcx_from_pass(day, day, hms(16, 0, 0)));
        assert!(
            conservation_check_secs_for_day(&cal, day) > TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST
        );
        let (_, end_ns) = session_window_nanos(&cal, day).expect("trading day window");
        assert_eq!(end_ns, i64::from(close_secs) * NANOS_PER_SEC);
        assert!(inside_session_day_at(day, hms(16, 0, 0)));
    }
}

#[test]
fn test_w53_mcx_pause_runtime_storage_health_and_shed_parity() {
    let _guard = GlobalFlagGuard::acquire();
    let cal = make_calendar();
    let summer = d(2026, 7, 15);
    let winter = d(2026, 12, 16);
    let nse_daily_reset = hms(16, 0, 0);

    // 1) MCX PAUSED -> every runtime / storage / health / shed gate honors NSE-only 15:45/15:50/16:00.
    set_mcx_subscription_enabled(false);
    assert!(!is_in_market_hours_secs(hms(16, 0, 0)));
    assert!(is_in_market_hours_secs(hms(15, 29, 0)));

    for day in [summer, winter] {
        let ist_16_00_utc = ist_utc_secs(day, hms(16, 0, 0));
        assert!(!mark_channel_close_is_mid_session(ist_16_00_utc));
        assert_eq!(daily_reset_secs_for_date(&cal, day), nse_daily_reset);
        assert!(in_after_close_window_for_mcx(day, hms(16, 0, 0)));
        assert!(upload_window_open_on(Some(&cal), ist_16_00_utc));
        assert_eq!(
            regular_session_gate_on(day).1,
            TICK_PERSIST_END_SECS_OF_DAY_IST
        );
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), day, hms(16, 0, 0)),
            None
        );
        assert!(
            other_day_fits_on(&cal, day, hms(16, 0, 0)),
            "TF retry for other day must fit after 15:45 when MCX paused"
        );

        let day_start_us = date_ist_day(day) * SECS_PER_DAY * MICROS_PER_SEC;
        let evening_us = day_start_us + i64::from(hms(20, 0, 0)) * MICROS_PER_SEC;
        assert_eq!(
            open_outage_end_micros(day_start_us, evening_us),
            day_start_us + i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST) * MICROS_PER_SEC
        );
    }

    // 2) MCX RESTORED -> every gate switches back to Choice B 23:30/23:34 & 23:55/23:59 immediately.
    set_mcx_subscription_enabled(true);
    assert!(is_in_market_hours_secs(hms(16, 0, 0)));

    for (day, close_secs, persist_secs) in [
        (
            summer,
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS,
        ),
        (
            winter,
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS,
        ),
    ] {
        let ist_16_00_utc = ist_utc_secs(day, hms(16, 0, 0));
        assert!(mark_channel_close_is_mid_session(ist_16_00_utc));
        assert_eq!(
            daily_reset_secs_for_date(&cal, day),
            (persist_secs + 60).min(86_400)
        );
        assert!(!in_after_close_window_for_mcx(day, hms(16, 0, 0)));
        assert!(!upload_window_open_on(Some(&cal), ist_16_00_utc));
        assert_eq!(regular_session_gate_on(day).1, persist_secs);
        assert!(
            seconds_left_in_capture_window_on(Some(&cal), day, hms(16, 0, 0))
                .is_some_and(|rem| rem > 0)
        );
        assert!(!other_day_fits_on(&cal, day, hms(16, 0, 0)));

        let day_start_us = date_ist_day(day) * SECS_PER_DAY * MICROS_PER_SEC;
        let past_close_us = day_start_us + i64::from(hms(23, 59, 59)) * MICROS_PER_SEC;
        assert_eq!(
            open_outage_end_micros(day_start_us, past_close_us),
            day_start_us + i64::from(close_secs) * MICROS_PER_SEC
        );
    }
}

#[test]
fn test_w53_speed_health_and_order_reconcile_mcx_pause_wiring_pin() {
    let speed = prod_source_no_comments("crates/api/src/handlers/speed_health.rs");
    let mcx_idx = speed
        .find("fn in_mcx_session_with_own(")
        .expect("in_mcx_session_with_own must exist");
    let mcx_body = &speed[mcx_idx..(mcx_idx + 400).min(speed.len())];
    assert!(
        mcx_body.contains("tickvault_common::market_hours::mcx_subscription_enabled()"),
        "speed_health.rs must gate MCX session check on mcx_subscription_enabled()"
    );

    let order_rt = prod_source_no_comments("crates/app/src/order_runtime.rs");
    let rec_idx = order_rt
        .find("fn reconcile_window_ok_for_session(")
        .expect("reconcile_window_ok_for_session must exist");
    let rec_body = &order_rt[rec_idx..(rec_idx + 800).min(order_rt.len())];
    assert!(
        rec_body.contains("mcx_subscription_enabled()"),
        "order_runtime.rs reconcile_window_ok_for_session must check mcx_subscription_enabled()"
    );
}
