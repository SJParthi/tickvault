//! Wave 50 public-API mutant-killing integration tests for `tickvault-common`.
//!
//! Covers live missed mutants from `scratch/w50_mutants/all_missed.txt` across:
//! - Config serde defaults & validator boundaries (`config.rs`, `overnight_changes.rs`,
//!   `charges_config.rs`, `trade_diary_config.rs`, `constants.rs`, `fno_ban_list.rs`).
//! - Filtered movers wire (`operator_stock_movers_wire.rs`: `Filter::from_hex`,
//!   `Snapshot::valid`, `MAX_BROWSER_SECURITY_ID`) and universe selection
//!   (`operator_movers_universe.rs`: `snapshot_deadline`, `select` price_view & MTF).
//! - Sanitization (`sanitize.rs`: `sanitize_ilp_symbol`, `sanitize_ilp_string`,
//!   `sanitize_audit_string`, `redact_jwt_like`, `ilp_symbol_is_clean`) and
//!   price precision (`price_precision.rs`).
//! - Session windows (`session_window.rs`), market hours (`market_hours.rs`),
//!   special days (`special_days.rs`), and trading calendar (`trading_calendar.rs`).
//! - Market halt state machine & rules (`market_halt.rs`).
//! - Moneyness, option-chain PCR & `ChainRow::age_secs` (`moneyness.rs`,
//!   `option_chain/pcr.rs`, `option_chain/mod.rs`).
//! - F&O ban list CSV parser, expiry settlement fee cards, freeze limits,
//!   price bands, feed health, feed blame, ingest shed, and WS event sentinels.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use chrono::{Datelike, Days, NaiveDate, Utc, Weekday};
use figment::Figment;
use figment::providers::{Format, Toml};

use tickvault_common::charges_config::ChargesConfig;
use tickvault_common::config::{
    ApplicationConfig, DhanUniverseConfig, ExitOrdersConfig, LiveFillConfig,
    LiveFillExitWatchConfig, MemoryWatchdogConfig, MuhuratTradingEntry, NseHolidayEntry,
    PartitionRetentionConfig, TradingConfig, TruedataConfig,
};
use tickvault_common::constants::{
    ARRIVAL_GRACE_TAIL_SECS, CAS_ATO_PRICE_SENTINEL, EXCHANGE_SEGMENT_MCX_COMM,
    IST_UTC_OFFSET_SECONDS_I64, MUHURAT_PERSIST_END_SECS_OF_DAY_IST, WS_WAL_ARCHIVE_MAX_BYTES,
    WS_WAL_ARCHIVE_PRUNE_INTERVAL_SECS,
};
use tickvault_common::expiry_settlement_config::{ExitFeeCard, ExpirySettlementConfig};
use tickvault_common::feed::Feed;
use tickvault_common::feed_blame::{
    BlameClass, EPISODE_KIND_STALL_RESTART, EpisodeEvidence, STALL_SOURCE_NEVER_STREAMED,
    classify_episode,
};
use tickvault_common::feed_health::{
    FEED_STALE_TICK_SECS, FeedHealthInput, FeedHealthVerdict, evaluate_feed_health,
};
use tickvault_common::fno_ban_list::{
    BanListError, MAX_BAN_FILE_BYTES, MAX_BAN_RECORD_BYTES, parse_ban_csv,
};
use tickvault_common::freeze_limits_config::FreezeLimitsConfig;
use tickvault_common::ingest_shed::{
    SESSION_BURN_BYTES_DEFAULT, ShedLevel, ShedSignalState, decide_shed_level_all_signals_tracked,
};
use tickvault_common::market_halt::{
    HALT_CONFIRM_QUIET_SECS, HaltInputs, HaltMachine, HaltRuleConfig, HaltRules, HaltState,
    IndexReading, MarketHaltConfig, SUSPECT_CLEAR_SECS, move_bps,
};
use tickvault_common::market_hours::{
    SessionDayInfo, installed_calendar_session_day, secs_until_next_trading_session_open_ist,
    set_market_calendar_for_session, set_test_force_in_market_hours,
};
use tickvault_common::moneyness::{
    MAX_PLAUSIBLE_PRICE_RUPEES, Moneyness, OptionLeg, atm_strike_paise, classify_moneyness_paise,
    observed_finest_step_paise, price_to_paise_guarded,
};
use tickvault_common::operator_movers_universe::{
    ListedStock, MoversUniverse, MtfTerms, PriceRow, UNIVERSE_DEFAULT_WINDOW_SECS,
    UNIVERSE_FORMAT_VERSION, UNIVERSE_IST_OFFSET_SECS, UNIVERSE_NSE_EQ_SEGMENT_CODE,
    UniverseMembership, UniversePrices, select, snapshot_deadline,
};
use tickvault_common::operator_movers_wire::{
    MAX_SOURCE_ROWS, SELECTION_LIMIT, SourceStatus, Stock,
};
use tickvault_common::operator_stock_movers_wire::{
    Filter, MAX_BROWSER_SECURITY_ID, MAX_FILTER_HEX_BYTES, MAX_INDEX_NAMES, MemberStock,
    MembershipStatus, MoversCategory, MtfCoverage, Outcome, Snapshot, SortColumn,
};
use tickvault_common::option_chain::pcr::Pcr;
use tickvault_common::option_chain::{ChainRow, OpenInterest, Unknown};
use tickvault_common::overnight_changes::{MAX_OVERNIGHT_RECORD_BYTES, OvernightCheckConfig};
use tickvault_common::price_bands_config::{PriceBandsConfig, RecentTradesRuleConfig};
use tickvault_common::price_precision::{f32_to_f64_clean, format_pct_2_decimals, round_to_2dp};
use tickvault_common::sanitize::{
    ILP_SYMBOL_MAX_BYTES, ilp_symbol_is_clean, redact_jwt_like, sanitize_audit_string,
    sanitize_ilp_string, sanitize_ilp_symbol,
};
use tickvault_common::session_window::{
    bucket_holds_muhurat_open, nanos_in_any_open_window_with_arrival_grace,
    nanos_in_session_window_for_segment, row_is_in_an_open_window,
};
use tickvault_common::special_days::{
    SpecialDayEntry, SpecialDayKind, SpecialDays, SpecialSessionsConfig,
};
use tickvault_common::trade_diary_config::TradeDiaryConfig;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::ws_event_types::WS_EVENT_NO_DHAN_CODE;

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

fn base_trading_config() -> TradingConfig {
    TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "15:45:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: Vec::new(),
        muhurat_trading_dates: Vec::new(),
        nse_mock_trading_dates: Vec::new(),
    }
}

fn hex_encode_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn valid_member_stock(
    security_id: u64,
    name: &str,
    indices: Vec<usize>,
    fno: Option<bool>,
    mtf_leverage: Option<f64>,
) -> MemberStock {
    MemberStock {
        price: Stock {
            security_id,
            segment: "NSE_EQ".to_owned(),
            name: name.to_owned(),
            ltp: 105.0,
            prev_close: Some(100.0),
            change: Some(5.0),
            change_pct: Some(5.0),
            volume: Some(1_000),
            value_cr: None,
            last_trade_ist: "10:00:00".to_owned(),
        },
        mtf_leverage,
        company_name: Some("Example Corp".to_owned()),
        volume_text: Some("1000".to_owned()),
        indices,
        fno,
    }
}

fn valid_base_snapshot() -> Snapshot {
    Snapshot {
        filter: Filter::default(),
        mtf_coverage: None,
        status: SourceStatus::Live,
        market_open: true,
        as_of_ist: Some("10:00:00".to_owned()),
        data_age_secs: Some(5),
        universe_total: 1,
        universe_available: true,
        stocks_priced: 1,
        matching_total: 1,
        selection_limit: SELECTION_LIMIT,
        window_secs: 900,
        value_basis: "basis".to_owned(),
        index_names: vec!["NIFTY 50".to_owned(), "NIFTY NEXT 50".to_owned()],
        membership_status: MembershipStatus::Available,
        fno_list_available: true,
        rows: vec![valid_member_stock(1, "RELIANCE", vec![0], Some(true), None)],
    }
}

#[test]
fn test_wave50_group1_config_serde_defaults() {
    let live_fill: LiveFillConfig = toml::from_str("").expect("LiveFillConfig empty TOML");
    assert_eq!(live_fill.band_bps, 1_000);
    assert_eq!(live_fill.participation_bps, 2_500);
    assert_eq!(live_fill.tap_capacity, 65_536);
    assert_eq!(live_fill.wait_ms, 1_000);
    assert_eq!(live_fill.open_wait_ms, 1_000);
    assert_eq!(live_fill.max_fill_seconds, 60);
    assert_eq!(live_fill.event_channel_capacity, 4_096);
    assert_eq!(live_fill.option_entry_max_quiet_secs, 5);
    assert_eq!(live_fill.option_entry_steady_secs, 10);

    let mem: MemoryWatchdogConfig = toml::from_str("").expect("MemoryWatchdogConfig empty TOML");
    assert_eq!(mem.trim_pct, 70);
    assert_eq!(mem.shed_pct, 80);
    assert_eq!(mem.critical_pct, 90);
    assert_eq!(mem.hysteresis_pct, 5);
    assert_eq!(mem, MemoryWatchdogConfig::default());

    let td: TruedataConfig = toml::from_str("").expect("TruedataConfig empty TOML");
    assert_eq!(td.host, "");
    assert_eq!(td.port, 8086);
    assert_eq!(
        td.segments,
        vec!["nse-eq".to_owned(), "nse-fo".to_owned(), "in".to_owned()]
    );
    assert_eq!(td.mode, "tick");
    assert!(td.bidask);
    assert_eq!(td.max_symbols, 0);
    assert!(!td.use_tcp_fallback);

    let dhan_u: DhanUniverseConfig = toml::from_str("").expect("DhanUniverseConfig empty TOML");
    assert_eq!(dhan_u.target_secs_of_day_ist, 28_800);
    assert_eq!(dhan_u.retry_backoff_cap_secs, 300);
    assert_eq!(dhan_u.backup_top_n, 1_000);
    assert_eq!(dhan_u.depth200_silent_swap_resubscribe_secs, 90);

    let ret: PartitionRetentionConfig =
        toml::from_str("").expect("PartitionRetentionConfig empty TOML");
    assert_eq!(ret.depth_hot_hours, 0);
    assert_eq!(
        ret.ingest_shed_session_burn_bytes,
        SESSION_BURN_BYTES_DEFAULT
    );
    assert_eq!(ret.ingest_shed_session_burn_bytes, 0);
    assert_eq!(ret.retention_days, 90);
    assert_eq!(ret.market_data_hot_days, 15);
    assert_eq!(ret.depth_hot_days, 3);
    assert_eq!(ret.intraday_hot_days, 2);
    assert_eq!(ret.max_partitions_per_run, 200);
    assert_eq!(ret.pressure_high_water_pct, 75);
    assert_eq!(ret.pressure_low_water_pct, 60);
    assert_eq!(ret.pressure_hot_days, 2);
    assert_eq!(ret.pressure_min_interval_secs, 900);
    assert_eq!(ret.pressure_max_passes, 4);
}

#[test]
fn test_wave50_group2_config_validator_boundaries() {
    // 1. LiveFillExitWatchConfig::validate exact `window_secs == max_fill_seconds`.
    let watch_exact = LiveFillExitWatchConfig {
        enabled: true,
        window_secs: 60,
        ..LiveFillExitWatchConfig::default()
    };
    assert!(watch_exact.validate(60).is_ok());
    let watch_over = LiveFillExitWatchConfig {
        enabled: true,
        window_secs: 61,
        ..LiveFillExitWatchConfig::default()
    };
    assert!(watch_over.validate(60).is_err());

    // 2. MemoryWatchdogConfig::validate: hysteresis 10 valid vs 11 invalid, plus equal rungs
    //    must fail at the strict-ordering check (not only at the gap check).
    let mem_h10 = MemoryWatchdogConfig {
        trim_pct: 50,
        shed_pct: 70,
        critical_pct: 90,
        hysteresis_pct: 10,
        ..MemoryWatchdogConfig::default()
    };
    assert!(mem_h10.validate().is_ok());
    let mem_h11 = MemoryWatchdogConfig {
        hysteresis_pct: 11,
        ..mem_h10
    };
    assert!(mem_h11.validate().is_err());

    let eq_trim_shed = MemoryWatchdogConfig {
        trim_pct: 70,
        shed_pct: 70,
        critical_pct: 90,
        hysteresis_pct: 5,
        ..MemoryWatchdogConfig::default()
    };
    let err_ts = eq_trim_shed
        .validate()
        .expect_err("trim_pct == shed_pct must fail");
    assert!(
        err_ts.to_string().contains("must rise strictly"),
        "equal trim/shed must fail strict-order check, got: {err_ts}"
    );

    let eq_shed_crit = MemoryWatchdogConfig {
        trim_pct: 70,
        shed_pct: 90,
        critical_pct: 90,
        hysteresis_pct: 5,
        ..MemoryWatchdogConfig::default()
    };
    let err_sc = eq_shed_crit
        .validate()
        .expect_err("shed_pct == critical_pct must fail");
    assert!(
        err_sc.to_string().contains("must rise strictly"),
        "equal shed/critical must fail strict-order check, got: {err_sc}"
    );

    // 3. ExitOrdersConfig::validate_with_today: exact `default_freeze_limit_qty == 1` valid.
    let today = NaiveDate::from_ymd_opt(2026, 7, 14).expect("date");
    let exit_one = ExitOrdersConfig {
        enabled: true,
        default_freeze_limit_qty: 1,
        freeze_limits_reviewed_on: "2026-07-01".to_owned(),
        ..ExitOrdersConfig::default()
    };
    assert!(exit_one.validate_with_today(today).is_ok());
    let exit_zero = ExitOrdersConfig {
        default_freeze_limit_qty: 0,
        ..exit_one
    };
    assert!(exit_zero.validate_with_today(today).is_err());

    // 4. ApplicationConfig::switches_without_effect: freeze_limits.enabled && !order_runtime.enabled.
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
    let base: ApplicationConfig = Figment::new()
        .merge(Toml::file(dir.join("base.toml")))
        .extract()
        .expect("base.toml loads");
    let pair = ("freeze_limits.enabled", "order_runtime.enabled");

    let mut both_off = base.clone();
    both_off.freeze_limits.enabled = false;
    both_off.order_runtime.enabled = false;
    assert!(!both_off.switches_without_effect().contains(&pair));

    let mut both_on = base.clone();
    both_on.freeze_limits.enabled = true;
    both_on.order_runtime.enabled = true;
    assert!(!both_on.switches_without_effect().contains(&pair));

    let mut freeze_only = base;
    freeze_only.freeze_limits.enabled = true;
    freeze_only.order_runtime.enabled = false;
    assert!(freeze_only.switches_without_effect().contains(&pair));
}

#[test]
fn test_wave50_group3_constants_and_small_config_defaults() {
    assert_eq!(CAS_ATO_PRICE_SENTINEL.to_bits(), (-0.01_f32).to_bits());
    const {
        assert!(CAS_ATO_PRICE_SENTINEL < 0.0);
    }
    assert_eq!(WS_WAL_ARCHIVE_MAX_BYTES, 53_687_091_200_u64);
    assert_eq!(WS_WAL_ARCHIVE_PRUNE_INTERVAL_SECS, 21_600_u64);
    assert_eq!(MAX_OVERNIGHT_RECORD_BYTES, 8_388_608_u64);
    assert_eq!(MAX_BAN_RECORD_BYTES, 2_097_152_u64);
    assert_eq!(WS_EVENT_NO_DHAN_CODE, -1_i64);
    assert_eq!(MAX_BROWSER_SECURITY_ID, 9_007_199_254_740_991_u64);

    let overnight: OvernightCheckConfig =
        toml::from_str("").expect("OvernightCheckConfig empty TOML");
    assert_eq!(overnight.price_basis_limit_bps, 300);
    assert_eq!(overnight.price_jump_limit_bps, 1_000);
    assert_eq!(overnight, OvernightCheckConfig::default());

    let charges: ChargesConfig = toml::from_str("").expect("ChargesConfig empty TOML");
    assert_eq!(charges.stale_after_days, 30);
    assert_eq!(charges, ChargesConfig::default());

    let diary: TradeDiaryConfig = toml::from_str("").expect("TradeDiaryConfig empty TOML");
    assert_eq!(diary.bar_rows_per_day_max, 500_000);
    assert_eq!(diary, TradeDiaryConfig::default());
}

#[test]
fn test_wave50_group4_and_5_movers_wire_filter_hex_and_snapshot_valid() {
    // Group 5: Filter::from_hex exact max len, +2 bytes, odd len, empty.
    let mut exact_json = b"{}".to_vec();
    exact_json.resize(MAX_FILTER_HEX_BYTES / 2, b' ');
    let exact_hex = hex_encode_lower(&exact_json);
    assert_eq!(exact_hex.len(), MAX_FILTER_HEX_BYTES);
    assert_eq!(Filter::from_hex(&exact_hex), Some(Filter::default()));

    let mut over_json = b"{}".to_vec();
    over_json.resize(MAX_FILTER_HEX_BYTES / 2 + 1, b' ');
    let over_hex = hex_encode_lower(&over_json);
    assert_eq!(over_hex.len(), MAX_FILTER_HEX_BYTES + 2);
    assert_eq!(Filter::from_hex(&over_hex), None);
    assert_eq!(Filter::from_hex("7b7"), None);
    assert_eq!(Filter::from_hex(""), None);

    // Group 4: Snapshot::valid single-invariant flips + exact boundaries.
    let base = valid_base_snapshot();
    assert!(base.valid());

    // Invalid filter.
    let mut s = base.clone();
    s.filter.sort_by = Some(SortColumn::Ltp);
    s.filter.sort_order = None;
    assert!(!s.valid());

    // Wrong selection_limit.
    let mut s = base.clone();
    s.selection_limit = SELECTION_LIMIT + 1;
    assert!(!s.valid());

    // universe_total == MAX_SOURCE_ROWS valid vs +1 invalid.
    let mut s = base.clone();
    s.status = SourceStatus::NoData;
    s.stocks_priced = 0;
    s.matching_total = 0;
    s.rows.clear();
    s.universe_total = MAX_SOURCE_ROWS;
    assert!(s.valid());
    s.universe_total = MAX_SOURCE_ROWS + 1;
    assert!(!s.valid());

    // !universe_available && universe_total != 0.
    let mut s = base.clone();
    s.status = SourceStatus::NoData;
    s.stocks_priced = 0;
    s.matching_total = 0;
    s.rows.clear();
    s.universe_available = false;
    s.universe_total = 1;
    assert!(!s.valid());

    // stocks_priced > universe_total.
    let mut s = base.clone();
    s.stocks_priced = 2;
    assert!(!s.valid());

    // matching_total > stocks_priced.
    let mut s = base.clone();
    s.matching_total = 2;
    assert!(!s.valid());

    // rows.len() mismatch.
    let mut s = base.clone();
    s.rows.clear();
    assert!(!s.valid());

    // index_names exact MAX_INDEX_NAMES valid vs +1 invalid, plus duplicate & empty label.
    let mut s = base.clone();
    s.index_names = (0..MAX_INDEX_NAMES).map(|i| format!("IDX{i:02}")).collect();
    assert!(s.valid());
    s.index_names.push(format!("IDX{MAX_INDEX_NAMES:02}"));
    assert!(!s.valid());

    let mut s = base.clone();
    s.index_names = vec!["NIFTY 50".to_owned(), "NIFTY 50".to_owned()];
    assert!(!s.valid());

    let mut s = base.clone();
    s.index_names = vec![String::new()];
    s.rows[0].indices.clear();
    assert!(!s.valid());

    // window_secs boundaries: 0 invalid, 1 & 86_400 valid, 86_401 invalid.
    let mut s = base.clone();
    s.window_secs = 0;
    assert!(!s.valid());
    s.window_secs = 1;
    assert!(s.valid());
    s.window_secs = 86_400;
    assert!(s.valid());
    s.window_secs = 86_401;
    assert!(!s.valid());

    // value_basis exact 256 valid vs 257 invalid.
    let mut s = base.clone();
    s.value_basis = "v".repeat(256);
    assert!(s.valid());
    s.value_basis = "v".repeat(257);
    assert!(!s.valid());

    // as_of_ist & data_age_secs boundaries (use Stale so line 399 is isolated from Live's age check).
    let mut s = base.clone();
    s.as_of_ist = Some("2026-11-03T15:29".to_owned());
    assert!(s.valid());
    s.as_of_ist = Some("2026-11-03T15:290".to_owned());
    assert!(!s.valid());
    s.as_of_ist = Some(String::new());
    assert!(!s.valid());

    let mut s = base.clone();
    s.status = SourceStatus::Stale;
    s.data_age_secs = Some(600);
    assert!(s.valid());
    s.data_age_secs = Some(-1);
    assert!(!s.valid());
    s.data_age_secs = None;
    assert!(!s.valid());
    s.data_age_secs = Some(600);
    s.as_of_ist = None;
    assert!(!s.valid());

    // Stale requires market_open && stocks_priced > 0.
    let mut s = base.clone();
    s.status = SourceStatus::Stale;
    s.market_open = false;
    assert!(!s.valid());
    let mut s = base.clone();
    s.status = SourceStatus::Stale;
    s.stocks_priced = 0;
    s.matching_total = 0;
    s.rows.clear();
    assert!(!s.valid());

    // Live exact data_age_secs == 60 valid vs 61 invalid, and stocks_priced == 0 invalid.
    let mut s = base.clone();
    s.data_age_secs = Some(60);
    assert!(s.valid());
    s.data_age_secs = Some(61);
    assert!(!s.valid());
    let mut s = base.clone();
    s.stocks_priced = 0;
    s.matching_total = 0;
    s.rows.clear();
    assert!(!s.valid());

    // Unavailable membership with non-empty index_names invalid.
    let mut s = base.clone();
    s.membership_status = MembershipStatus::Unavailable;
    assert!(!s.valid());

    // MTF coverage invariants.
    let mut mtf_ok = base.clone();
    mtf_ok.filter.category = Some(MoversCategory::Mtf);
    mtf_ok.mtf_coverage = Some(MtfCoverage {
        selected: 1,
        assessed: 1,
        eligible: 1,
        observed_at_epoch_secs: 1,
    });
    mtf_ok.rows[0].mtf_leverage = Some(4.0);
    assert!(mtf_ok.valid());

    // Non-MTF filter with mtf_coverage Some invalid.
    let mut s = mtf_ok.clone();
    s.filter.category = None;
    s.rows[0].mtf_leverage = None;
    assert!(!s.valid());

    // observed_at_epoch_secs == 0 invalid (`>`, not `>=`).
    let mut s = mtf_ok.clone();
    s.mtf_coverage = Some(MtfCoverage {
        selected: 1,
        assessed: 1,
        eligible: 1,
        observed_at_epoch_secs: 0,
    });
    assert!(!s.valid());

    // MTF coverage Some with universe_available == false invalid.
    let mut s = mtf_ok.clone();
    s.status = SourceStatus::NoData;
    s.universe_available = false;
    s.universe_total = 0;
    s.stocks_priced = 0;
    s.matching_total = 0;
    s.rows.clear();
    s.mtf_coverage = Some(MtfCoverage {
        selected: 0,
        assessed: 0,
        eligible: 0,
        observed_at_epoch_secs: 1,
    });
    assert!(!s.valid());

    // MTF coverage None requires !universe_available && universe_total == 0.
    let mut s = mtf_ok.clone();
    s.status = SourceStatus::NoData;
    s.mtf_coverage = None;
    s.universe_available = true;
    s.universe_total = 0;
    s.stocks_priced = 0;
    s.matching_total = 0;
    s.rows.clear();
    assert!(!s.valid());

    // NoMtfList valid ONLY when category == Mtf && mtf_coverage.is_none().
    let mut no_mtf = s;
    no_mtf.status = SourceStatus::NoMtfList;
    no_mtf.universe_available = false;
    assert!(no_mtf.valid());
    let mut no_mtf_non = no_mtf.clone();
    no_mtf_non.filter.category = None;
    assert!(!no_mtf_non.valid());

    // Row duplicate index kills `w[0] < w[1]` -> `<=`.
    let mut s = base.clone();
    s.rows[0].indices = vec![0, 1];
    assert!(s.valid());
    s.rows[0].indices = vec![0, 0];
    assert!(!s.valid());
}

#[test]
fn test_wave50_group6_operator_movers_universe_public_paths() {
    // 1. snapshot_deadline at exact 09:00:00 IST (03:30:00 UTC) must advance +60s (`>`, not `>=`).
    let at_0900_utc = NaiveDate::from_ymd_opt(2026, 11, 3)
        .expect("date")
        .and_hms_opt(3, 30, 0)
        .expect("hms")
        .and_utc()
        .timestamp();
    assert_eq!(snapshot_deadline(at_0900_utc), Some(at_0900_utc + 60));
    assert_eq!(snapshot_deadline(at_0900_utc - 30), Some(at_0900_utc));

    // 2. price_view via select(): non-positive/NaN ltp skipped, non-positive/Inf prev_close cleared.
    let observed = NaiveDate::from_ymd_opt(2026, 11, 3)
        .expect("date")
        .and_hms_opt(5, 45, 30)
        .expect("hms")
        .and_utc()
        .timestamp();
    let read_at_ist = observed + UNIVERSE_IST_OFFSET_SECS;
    let listed = |id: u64, name: &str| ListedStock {
        security_id: id,
        segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
        name: name.to_owned(),
    };
    let fno_list = vec![
        listed(1, "S1"),
        listed(2, "S2"),
        listed(3, "S3"),
        listed(4, "S4"),
        listed(5, "S5"),
    ];
    let universe = MoversUniverse {
        format_version: UNIVERSE_FORMAT_VERSION,
        trading_date_ist: "2026-11-03".to_owned(),
        observed_at_epoch_secs: observed,
        read_at_ist_secs: read_at_ist,
        market_open: true,
        window_secs: UNIVERSE_DEFAULT_WINDOW_SECS,
        prices: UniversePrices::Rows {
            rows: vec![
                PriceRow {
                    security_id: 1,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    ltp: 100.0,
                    prev_close: Some(0.0),
                    session_open: None,
                    session_high: None,
                    session_low: None,
                    volume: Some(10),
                    ts_ist_secs: read_at_ist - 5,
                },
                PriceRow {
                    security_id: 2,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    ltp: 100.0,
                    prev_close: Some(-50.0),
                    session_open: None,
                    session_high: None,
                    session_low: None,
                    volume: Some(10),
                    ts_ist_secs: read_at_ist - 5,
                },
                PriceRow {
                    security_id: 3,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    ltp: 100.0,
                    prev_close: Some(f64::INFINITY),
                    session_open: None,
                    session_high: None,
                    session_low: None,
                    volume: Some(10),
                    ts_ist_secs: read_at_ist - 5,
                },
                PriceRow {
                    security_id: 4,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    ltp: 0.0,
                    prev_close: Some(100.0),
                    session_open: None,
                    session_high: None,
                    session_low: None,
                    volume: Some(10),
                    ts_ist_secs: read_at_ist - 5,
                },
                PriceRow {
                    security_id: 5,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    ltp: f64::NAN,
                    prev_close: Some(100.0),
                    session_open: None,
                    session_high: None,
                    session_low: None,
                    volume: Some(10),
                    ts_ist_secs: read_at_ist - 5,
                },
            ],
        },
        fno: Some(fno_list),
        membership: None,
    };
    let reply = select(&universe, &Filter::default());
    match reply.outcome {
        Outcome::Snapshot { snapshot } => {
            assert_eq!(snapshot.stocks_priced, 3);
            assert_eq!(snapshot.rows.len(), 3);
            assert!(snapshot.rows.iter().all(|r| r.price.prev_close.is_none()));
        }
        other => panic!("expected Snapshot, got {other:?}"),
    }

    // 3. ExtremeOpenings range check: either open outside [low, high] OR ltp outside [low, high].
    let eo_universe = MoversUniverse {
        format_version: UNIVERSE_FORMAT_VERSION,
        trading_date_ist: "2026-11-03".to_owned(),
        observed_at_epoch_secs: observed,
        read_at_ist_secs: read_at_ist,
        market_open: true,
        window_secs: UNIVERSE_DEFAULT_WINDOW_SECS,
        prices: UniversePrices::Rows {
            rows: vec![
                // open outside [low, high], ltp inside -> skipped.
                PriceRow {
                    security_id: 10,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    ltp: 105.0,
                    prev_close: Some(100.0),
                    session_open: Some(95.0),
                    session_high: Some(110.0),
                    session_low: Some(100.0),
                    volume: Some(10),
                    ts_ist_secs: read_at_ist - 5,
                },
                // open inside [low, high], ltp outside -> skipped.
                PriceRow {
                    security_id: 11,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    ltp: 115.0,
                    prev_close: Some(100.0),
                    session_open: Some(100.0),
                    session_high: Some(110.0),
                    session_low: Some(100.0),
                    volume: Some(10),
                    ts_ist_secs: read_at_ist - 5,
                },
                // both inside, open == low -> qualifies.
                PriceRow {
                    security_id: 12,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    ltp: 105.0,
                    prev_close: Some(100.0),
                    session_open: Some(100.0),
                    session_high: Some(110.0),
                    session_low: Some(100.0),
                    volume: Some(10),
                    ts_ist_secs: read_at_ist - 5,
                },
            ],
        },
        fno: Some(vec![listed(10, "E1"), listed(11, "E2"), listed(12, "E3")]),
        membership: None,
    };
    let eo_filter = Filter {
        category: Some(MoversCategory::ExtremeOpenings),
        ..Filter::default()
    };
    match select(&eo_universe, &eo_filter).outcome {
        Outcome::Snapshot { snapshot } => {
            assert_eq!(snapshot.stocks_priced, 1);
            assert_eq!(snapshot.rows.len(), 1);
            assert_eq!(snapshot.rows[0].price.security_id, 12);
        }
        other => panic!("expected ExtremeOpenings Snapshot, got {other:?}"),
    }

    // 4. MTF leverage `n == 0.0 || (n.is_finite() && n >= 1.0)`: 0.0 counts as assessed, 4.0 as eligible.
    let mut leverage = BTreeMap::new();
    leverage.insert(1_u64, 0.0_f64);
    leverage.insert(2_u64, 4.0_f64);
    let mtf_universe = MoversUniverse {
        format_version: UNIVERSE_FORMAT_VERSION,
        trading_date_ist: "2026-11-03".to_owned(),
        observed_at_epoch_secs: observed,
        read_at_ist_secs: read_at_ist,
        market_open: true,
        window_secs: UNIVERSE_DEFAULT_WINDOW_SECS,
        prices: UniversePrices::Rows {
            rows: vec![
                PriceRow {
                    security_id: 1,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    ltp: 105.0,
                    prev_close: Some(100.0),
                    session_open: None,
                    session_high: None,
                    session_low: None,
                    volume: Some(100),
                    ts_ist_secs: read_at_ist - 5,
                },
                PriceRow {
                    security_id: 2,
                    segment_code: UNIVERSE_NSE_EQ_SEGMENT_CODE,
                    ltp: 105.0,
                    prev_close: Some(100.0),
                    session_open: None,
                    session_high: None,
                    session_low: None,
                    volume: Some(100),
                    ts_ist_secs: read_at_ist - 5,
                },
            ],
        },
        fno: Some(vec![listed(1, "NO_MTF"), listed(2, "YES_MTF")]),
        membership: Some(UniverseMembership {
            mtf: Some(MtfTerms {
                observed_at_epoch_secs: observed - 10,
                leverage_by_security_id: leverage,
            }),
            names: vec![listed(1, "NO_MTF"), listed(2, "YES_MTF")],
            indices: Vec::new(),
            by_stock: Vec::new(),
            partial: false,
        }),
    };
    let mtf_filter = Filter {
        category: Some(MoversCategory::Mtf),
        ..Filter::default()
    };
    match select(&mtf_universe, &mtf_filter).outcome {
        Outcome::Snapshot { snapshot } => {
            assert_eq!(
                snapshot.mtf_coverage,
                Some(MtfCoverage {
                    selected: 2,
                    assessed: 2,
                    eligible: 1,
                    observed_at_epoch_secs: observed - 10,
                })
            );
            assert_eq!(snapshot.rows.len(), 1);
            assert_eq!(snapshot.rows[0].price.security_id, 2);
        }
        other => panic!("expected MTF Snapshot, got {other:?}"),
    }
}

#[test]
fn test_wave50_group9_and_10_sanitize_public_and_price_precision() {
    // Group 9: sanitize_ilp_symbol exact max len borrows zero-copy (`>`, not `>=`).
    let exact = "A".repeat(ILP_SYMBOL_MAX_BYTES);
    assert!(matches!(sanitize_ilp_symbol(&exact), Cow::Borrowed(_)));
    let over = "A".repeat(ILP_SYMBOL_MAX_BYTES + 1);
    let trimmed = sanitize_ilp_symbol(&over);
    assert!(matches!(trimmed, Cow::Owned(_)));
    assert_eq!(trimmed.len(), ILP_SYMBOL_MAX_BYTES);
    let dirty_exact = format!(",{exact}");
    assert_eq!(sanitize_ilp_symbol(&dirty_exact).as_ref(), exact);
    let multibyte = format!("{}\u{00e9}", "A".repeat(ILP_SYMBOL_MAX_BYTES - 1));
    assert_eq!(
        sanitize_ilp_symbol(&multibyte).len(),
        ILP_SYMBOL_MAX_BYTES - 1
    );

    // sanitize_ilp_string strips DEL (0x7f) and C1 (0x80..=0x9f).
    assert_eq!(sanitize_ilp_string("A\x7fB\u{0080}C\u{009f}D"), "ABCD");

    // sanitize_audit_string preserves single hyphen and drops double hyphen.
    assert_eq!(sanitize_audit_string("NIFTY-50"), "NIFTY-50");
    assert_eq!(sanitize_audit_string("a--b"), "ab");

    // redact_jwt_like: `_` and `-` stay in JWT alphabet; spaces stop short runs.
    assert_eq!(
        redact_jwt_like("eyJabc_defghijklmnopqrstuv ok"),
        "[REDACTED-JWT] ok"
    );
    assert_eq!(
        redact_jwt_like("eyJabc-defghijklmnopqrstuv ok"),
        "[REDACTED-JWT] ok"
    );
    assert_eq!(
        redact_jwt_like("eyJshort and plenty of prose after it"),
        "eyJshort and plenty of prose after it"
    );

    // ilp_symbol_is_clean exact 0x20 valid vs 0x1f, 0x00, 0x7f, `,`, `=` invalid.
    assert!(ilp_symbol_is_clean("NIFTY 50"));
    assert!(!ilp_symbol_is_clean("A\x1fB"));
    assert!(!ilp_symbol_is_clean("A\x00B"));
    assert!(!ilp_symbol_is_clean("A\x7fB"));
    assert!(!ilp_symbol_is_clean("A,B"));
    assert!(!ilp_symbol_is_clean("A=B"));

    // Group 10: price_precision boundaries.
    assert_eq!(f32_to_f64_clean(0.0_f32).to_bits(), 0.0_f64.to_bits());
    assert_eq!(f32_to_f64_clean(-0.0_f32).to_bits(), (-0.0_f64).to_bits());
    assert!((f32_to_f64_clean(1.234_f32) - 1.234_f64).abs() < 1e-12);
    assert!((f32_to_f64_clean(131_072.0_f32) - 131_072.0_f64).abs() < 1e-12);
    assert!((f32_to_f64_clean(16_777_216.0_f32) - 16_777_216.0_f64).abs() < 1e-12);
    assert!(f32_to_f64_clean(f32::NAN).is_nan());
    assert!(f32_to_f64_clean(f32::INFINITY).is_infinite());

    let above_safe_exact = ((1_u64 << 50) as f64) + 0.25;
    assert!((round_to_2dp(above_safe_exact) - above_safe_exact).abs() < 1e-12);
    assert!((round_to_2dp(45_035_996_273_704.126) - 45_035_996_273_704.13).abs() < 1e-12);
    assert_eq!(round_to_2dp(-0.0).to_bits(), 0.0_f64.to_bits());
    assert!(round_to_2dp(f64::NAN).is_nan());
    assert!(round_to_2dp(f64::INFINITY).is_infinite());

    assert_eq!(format_pct_2_decimals(0.0), "0.00%");
    assert_eq!(format_pct_2_decimals(-0.0), "0.00%");
    assert_eq!(format_pct_2_decimals(0.004), "0.00%");
    assert_eq!(format_pct_2_decimals(-0.004), "0.00%");
    assert_eq!(format_pct_2_decimals(0.006), "+0.01%");
    assert_eq!(format_pct_2_decimals(-0.006), "-0.01%");
}

#[test]
fn test_wave50_group11_and_12_installed_calendar_session_window_and_market_hours() {
    // Install ONE process-wide calendar in this integration test binary covering:
    // - today & tomorrow (if weekdays) closed -> deterministic `secs_until_next_trading_session_open_ist() > 0`
    // - 1970-01-01 Muhurat 00:00..01:00 -> `row_is_in_an_open_window(0) == true` (kills `< -> <=`)
    // - 2025-10-19 (Sunday) Muhurat with no published times -> `bucket_holds_muhurat_open` fallback & `installed_calendar_session_day`.
    let now_ist_secs = Utc::now().timestamp() + IST_UTC_OFFSET_SECONDS_I64;
    let today_ist = chrono::DateTime::from_timestamp(now_ist_secs, 0)
        .expect("valid IST timestamp")
        .date_naive();
    let tomorrow_ist = today_ist
        .checked_add_days(Days::new(1))
        .expect("tomorrow date");

    let mut cfg = base_trading_config();
    for (idx, day) in [today_ist, tomorrow_ist].into_iter().enumerate() {
        if !matches!(day.weekday(), Weekday::Sat | Weekday::Sun) {
            cfg.nse_holidays.push(NseHolidayEntry {
                date: day.format("%Y-%m-%d").to_string(),
                name: format!("Wave50 Closed Day {idx}"),
            });
        }
    }
    cfg.muhurat_trading_dates = vec![
        MuhuratTradingEntry {
            date: "1970-01-01".to_owned(),
            name: "Epoch Muhurat".to_owned(),
            session_start_ist: "00:00".to_owned(),
            session_end_ist: "01:00".to_owned(),
        },
        MuhuratTradingEntry {
            date: "2025-10-19".to_owned(),
            name: "No-Times Sunday Muhurat".to_owned(),
            session_start_ist: String::new(),
            session_end_ist: String::new(),
        },
    ];
    let cal = TradingCalendar::from_config(&cfg).expect("valid synthetic calendar");
    assert!(set_market_calendar_for_session(Arc::new(cal)));

    // 1. Kills `session_window.rs:335`: exact `ist_nanos == 0` is open via 1970-01-01 00:00..01:00.
    assert!(row_is_in_an_open_window(0));
    assert!(!row_is_in_an_open_window(-1));

    // 2. Kills `session_window.rs:274`: Muhurat date with no published times uses 18:00 default open.
    assert!(bucket_holds_muhurat_open(
        ist_nanos(2025, 10, 19, 17, 55, 0),
        600
    ));
    assert!(!bucket_holds_muhurat_open(
        ist_nanos(2025, 10, 20, 17, 55, 0),
        600
    ));

    // 3. Kills `market_hours.rs:283`: `installed_calendar_session_day` returns `Some(...)`.
    assert_eq!(
        installed_calendar_session_day(NaiveDate::from_ymd_opt(2025, 10, 19).expect("date")),
        Some(SessionDayInfo {
            trading: false,
            muhurat_end_secs: Some(86_400),
        })
    );
    assert_eq!(
        installed_calendar_session_day(NaiveDate::from_ymd_opt(2025, 10, 20).expect("date")),
        Some(SessionDayInfo {
            trading: true,
            muhurat_end_secs: None,
        })
    );

    // 4. Kills `market_hours.rs:865`: with calendar installed and today closed,
    //    `TEST_FORCE_IN_MARKET_HOURS = true` must NOT shortcut to 0 (`&&`, not `||`).
    struct ResetForceIn;
    impl Drop for ResetForceIn {
        fn drop(&mut self) {
            set_test_force_in_market_hours(false);
        }
    }
    let _reset = ResetForceIn;
    set_test_force_in_market_hours(true);
    assert!(
        secs_until_next_trading_session_open_ist() > 0,
        "installed calendar with today closed must return > 0 even when force_in is true"
    );
    drop(_reset);

    // 5. Kills `session_window.rs:479`: exact `MUHURAT_PERSIST_END + ARRIVAL_GRACE_TAIL_SECS` boundary.
    let end_with_grace_secs =
        i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST) + i64::from(ARRIVAL_GRACE_TAIL_SECS);
    let day_base_secs = ist_secs(2026, 11, 8, 0, 0, 0);
    assert!(nanos_in_any_open_window_with_arrival_grace(
        (day_base_secs + end_with_grace_secs - 1) * 1_000_000_000,
        true,
    ));
    assert!(!nanos_in_any_open_window_with_arrival_grace(
        (day_base_secs + end_with_grace_secs) * 1_000_000_000,
        true,
    ));

    // 6. Kills `session_window.rs:679` (`total_secs / day_secs` -> `*`):
    //    summer 23:45 IST is closed on MCX (23:34 persist end), winter 23:45 IST is open (23:59).
    assert!(!nanos_in_session_window_for_segment(
        ist_nanos(2026, 7, 1, 23, 45, 0),
        EXCHANGE_SEGMENT_MCX_COMM,
    ));
    assert!(nanos_in_session_window_for_segment(
        ist_nanos(2026, 1, 15, 23, 45, 0),
        EXCHANGE_SEGMENT_MCX_COMM,
    ));
}

#[test]
fn test_wave50_group13_special_days_boundaries() {
    // Saturday 2026-02-07 FullDay: exact 09:15-15:30 valid; 09:16-15:30 & 09:15-15:29 invalid.
    let full_day_entry = SpecialSessionsConfig {
        days: vec![SpecialDayEntry {
            date: "2026-02-07".to_owned(),
            kind: SpecialDayKind::FullDay,
            circular: "NSE/CIR/2026".to_owned(),
            break_start_ist: String::new(),
            break_end_ist: String::new(),
        }],
        ..SpecialSessionsConfig::default()
    };
    let build_sat = |start: &str, end: &str| {
        let mut cfg = base_trading_config();
        cfg.muhurat_trading_dates.push(MuhuratTradingEntry {
            date: "2026-02-07".to_owned(),
            name: "Budget Saturday".to_owned(),
            session_start_ist: start.to_owned(),
            session_end_ist: end.to_owned(),
        });
        let cal = TradingCalendar::from_config(&cfg).expect("calendar");
        SpecialDays::build(&cal, &full_day_entry)
    };
    assert!(build_sat("09:15", "15:30").is_ok());
    assert!(build_sat("09:16", "15:30").is_err());
    assert!(build_sat("09:15", "15:29").is_err());

    // parse_break exact equality ("11:00", "11:00") rejected (`<`, not `<=`).
    let mut drill_cfg = base_trading_config();
    drill_cfg.muhurat_trading_dates.push(MuhuratTradingEntry {
        date: "2026-02-07".to_owned(),
        name: "DR Drill".to_owned(),
        session_start_ist: "09:15".to_owned(),
        session_end_ist: "15:30".to_owned(),
    });
    let drill_cal = TradingCalendar::from_config(&drill_cfg).expect("drill calendar");
    let zero_break = SpecialSessionsConfig {
        days: vec![SpecialDayEntry {
            date: "2026-02-07".to_owned(),
            kind: SpecialDayKind::Drill,
            circular: "NSE/DR/2026".to_owned(),
            break_start_ist: "11:00".to_owned(),
            break_end_ist: "11:00".to_owned(),
        }],
        ..SpecialSessionsConfig::default()
    };
    assert!(SpecialDays::build(&drill_cal, &zero_break).is_err());
    let valid_break = SpecialSessionsConfig {
        days: vec![SpecialDayEntry {
            date: "2026-02-07".to_owned(),
            kind: SpecialDayKind::Drill,
            circular: "NSE/DR/2026".to_owned(),
            break_start_ist: "11:00".to_owned(),
            break_end_ist: "11:30".to_owned(),
        }],
        ..SpecialSessionsConfig::default()
    };
    assert!(SpecialDays::build(&drill_cal, &valid_break).is_ok());

    // own_session_secs on a trading weekday (Wed 2026-05-13): end must lie strictly in (09:15, 15:30).
    let wed = NaiveDate::from_ymd_opt(2026, 5, 13).expect("date");
    let cal_with_wed_session = |start: &str, end: &str| {
        let mut cfg = base_trading_config();
        cfg.muhurat_trading_dates.push(MuhuratTradingEntry {
            date: "2026-05-13".to_owned(),
            name: "Shortened".to_owned(),
            session_start_ist: start.to_owned(),
            session_end_ist: end.to_owned(),
        });
        TradingCalendar::from_config(&cfg).expect("calendar")
    };
    assert_eq!(
        cal_with_wed_session("09:00", "09:15").own_session_secs(wed),
        None
    );
    assert_eq!(
        cal_with_wed_session("09:15", "15:30").own_session_secs(wed),
        None
    );
    assert_eq!(
        cal_with_wed_session("09:15", "15:29").own_session_secs(wed),
        Some((33_300, 55_740))
    );
}

#[test]
fn test_wave50_group14_market_halt_public_mutants() {
    // 1. default_warn_percent serde default is 8 (not 1).
    let mh_cfg: MarketHaltConfig = toml::from_str("").expect("MarketHaltConfig empty TOML");
    assert_eq!(mh_cfg.warn_percent, 8);

    // 2. HaltRules::from_config exact boundaries: halt_minutes 375 vs 376, auction_minutes 60 vs 61.
    let single_rule_cfg =
        |move_percent: u32, halt_minutes: u32, auction_minutes: u32| MarketHaltConfig {
            enabled: true,
            guard_paper_orders: true,
            pause_silence_checks: true,
            warn_percent: 8,
            rules_source: "NSE-test".to_owned(),
            rules_checked_on: "2026-12-28".to_owned(),
            rules: vec![HaltRuleConfig {
                move_percent,
                from_ist: "09:15".to_owned(),
                until_ist: "15:30".to_owned(),
                halt_minutes,
                auction_minutes,
                rest_of_day: false,
                trading_goes_on: false,
            }],
        };
    assert!(HaltRules::from_config(&single_rule_cfg(10, 375, 60)).is_ok());
    assert!(HaltRules::from_config(&single_rule_cfg(0, 45, 15)).is_err());
    assert!(HaltRules::from_config(&single_rule_cfg(10, 376, 15)).is_err());
    assert!(HaltRules::from_config(&single_rule_cfg(10, 45, 61)).is_err());

    // 3. move_bps overflow saturation (`bps < 0` -> i64::MIN, else i64::MAX).
    assert_eq!(move_bps(i64::MIN, 1), i64::MIN);
    assert_eq!(move_bps(i64::MAX, 1), i64::MAX);

    // 4. All HaltState::label() values.
    assert_eq!(HaltState::Unknown.label(), "unknown");
    assert_eq!(HaltState::Open.label(), "open");
    assert_eq!(HaltState::NearHalt.label(), "near_halt");
    assert_eq!(HaltState::Suspected.label(), "suspected");
    assert_eq!(HaltState::Halted.label(), "halted");
    assert_eq!(HaltState::Reopening.label(), "reopening");
    assert_eq!(HaltState::Closed.label(), "closed");

    let rules = HaltRules::from_config(&MarketHaltConfig {
        enabled: true,
        guard_paper_orders: true,
        pause_silence_checks: true,
        warn_percent: 8,
        rules_source: "NSE-test".to_owned(),
        rules_checked_on: "2026-12-28".to_owned(),
        rules: vec![
            HaltRuleConfig {
                move_percent: 10,
                from_ist: "09:15".to_owned(),
                until_ist: "15:30".to_owned(),
                halt_minutes: 45,
                auction_minutes: 15,
                rest_of_day: false,
                trading_goes_on: false,
            },
            HaltRuleConfig {
                move_percent: 20,
                from_ist: "09:15".to_owned(),
                until_ist: "15:30".to_owned(),
                halt_minutes: 0,
                auction_minutes: 0,
                rest_of_day: true,
                trading_goes_on: false,
            },
        ],
    })
    .expect("valid rules");

    let t0 = ist_secs(2026, 12, 28, 10, 0, 0);
    let idx = |price: i64| {
        [
            Some(IndexReading {
                price_paise: price,
                close_paise: 100_000,
            }),
            None,
        ]
    };

    // 5. Watch crossing escalation 10% -> 20% kills `c.percent >= r.percent` -> `true`.
    let mut esc = HaltMachine::new(Some(rules.clone()), 8, None);
    esc.step(
        &HaltInputs {
            now: t0,
            indices: idx(89_500), // -10.5%
            last_stock_trade: t0,
            last_option_trade: t0,
        },
        None,
    );
    assert_eq!(esc.day().state, HaltState::Suspected);
    esc.step(
        &HaltInputs {
            now: t0 + 2,
            indices: idx(79_500), // -20.5%
            last_stock_trade: t0,
            last_option_trade: t0,
        },
        None,
    );
    assert_eq!(esc.day().crossing.expect("crossing").percent, 20);
    esc.step(
        &HaltInputs {
            now: t0 + 2 + HALT_CONFIRM_QUIET_SECS,
            indices: idx(79_500),
            last_stock_trade: t0,
            last_option_trade: t0,
        },
        None,
    );
    assert_eq!(esc.day().state, HaltState::Closed);

    // 6. First-step quiet crossing (`started == Some(t0)` and `c.at == t0`) kills `s > c.at` -> `>=`.
    let mut first_quiet = HaltMachine::new(Some(rules.clone()), 8, None);
    first_quiet.step(
        &HaltInputs {
            now: t0,
            indices: idx(89_500),
            last_stock_trade: 0,
            last_option_trade: 0,
        },
        None,
    );
    assert_eq!(first_quiet.day().state, HaltState::Suspected);
    first_quiet.step(
        &HaltInputs {
            now: t0 + HALT_CONFIRM_QUIET_SECS,
            indices: idx(89_500),
            last_stock_trade: 0,
            last_option_trade: 0,
        },
        None,
    );
    assert_eq!(first_quiet.day().state, HaltState::Halted);

    // 7. SUSPECT_CLEAR_SECS exact boundary (`trading_for(now) < SUSPECT_CLEAR_SECS`).
    let mut clear_m = HaltMachine::new(Some(rules.clone()), 8, None);
    clear_m.step(
        &HaltInputs {
            now: t0,
            indices: idx(89_500),
            last_stock_trade: 0,
            last_option_trade: 0,
        },
        None,
    );
    assert_eq!(clear_m.day().state, HaltState::Suspected);
    clear_m.step(
        &HaltInputs {
            now: t0 + 1,
            indices: idx(99_000),
            last_stock_trade: 0,
            last_option_trade: 0,
        },
        None,
    );
    clear_m.step(
        &HaltInputs {
            now: t0 + 2,
            indices: idx(99_000),
            last_stock_trade: t0 + 2,
            last_option_trade: t0 + 2,
        },
        None,
    );
    // At t0 + 2 + SUSPECT_CLEAR_SECS - 1: back_since elapsed == 10, trading_for == 9 < 10 -> stays Suspected.
    let t_almost = t0 + 2 + SUSPECT_CLEAR_SECS - 1;
    clear_m.step(
        &HaltInputs {
            now: t_almost,
            indices: idx(99_000),
            last_stock_trade: t_almost,
            last_option_trade: t_almost,
        },
        None,
    );
    assert_eq!(clear_m.day().state, HaltState::Suspected);
    // At t0 + 2 + SUSPECT_CLEAR_SECS: trading_for == 10 == SUSPECT_CLEAR_SECS -> clears to Open.
    let t_clear = t0 + 2 + SUSPECT_CLEAR_SECS;
    clear_m.step(
        &HaltInputs {
            now: t_clear,
            indices: idx(99_000),
            last_stock_trade: t_clear,
            last_option_trade: t_clear,
        },
        None,
    );
    assert_eq!(clear_m.day().state, HaltState::Open);

    // 8. NearHalt hysteresis (`state == HaltState::NearHalt` vs `!=`):
    //    warn_percent = 8 => enter at 800 bps, stay above 700 bps.
    let mut hyst = HaltMachine::new(Some(rules), 8, None);
    hyst.step(
        &HaltInputs {
            now: t0,
            indices: idx(92_500), // -750 bps (between 700 and 800)
            last_stock_trade: t0,
            last_option_trade: t0,
        },
        None,
    );
    assert_eq!(hyst.day().state, HaltState::Open);
    hyst.step(
        &HaltInputs {
            now: t0 + 1,
            indices: idx(91_500), // -850 bps
            last_stock_trade: t0 + 1,
            last_option_trade: t0 + 1,
        },
        None,
    );
    assert_eq!(hyst.day().state, HaltState::NearHalt);
    hyst.step(
        &HaltInputs {
            now: t0 + 2,
            indices: idx(92_500), // -750 bps: stays NearHalt via 100 bps hysteresis
            last_stock_trade: t0 + 2,
            last_option_trade: t0 + 2,
        },
        None,
    );
    assert_eq!(hyst.day().state, HaltState::NearHalt);
    hyst.step(
        &HaltInputs {
            now: t0 + 3,
            indices: idx(93_500), // -650 bps: drops back to Open
            last_stock_trade: t0 + 3,
            last_option_trade: t0 + 3,
        },
        None,
    );
    assert_eq!(hyst.day().state, HaltState::Open);
}

#[test]
fn test_wave50_group17_moneyness_pcr_and_chain_row() {
    // 1. Pcr::by_open_interest_change kills both `||` -> `&&` on calls_heard & puts_heard.
    let full = Pcr {
        call_open_interest_change: 100,
        put_open_interest_change: 100,
        calls: 10,
        calls_heard: 10,
        puts: 10,
        puts_heard: 10,
        calls_change_known: 10,
        puts_change_known: 10,
        ..Pcr::default()
    };
    assert!((full.by_open_interest_change().expect("valid ratio") - 1.0).abs() < 1e-12);

    let low_calls = Pcr {
        calls_heard: 1,
        calls_change_known: 1,
        ..full
    };
    assert_eq!(low_calls.by_open_interest_change(), None);

    let low_puts = Pcr {
        puts_heard: 1,
        puts_change_known: 1,
        ..full
    };
    assert_eq!(low_puts.by_open_interest_change(), None);

    // 2. Moneyness boundary checks.
    assert_eq!(price_to_paise_guarded(f64::NAN), None);
    assert_eq!(price_to_paise_guarded(f64::INFINITY), None);
    assert_eq!(price_to_paise_guarded(0.0), None);
    assert_eq!(price_to_paise_guarded(-1.0), None);
    assert!(price_to_paise_guarded(MAX_PLAUSIBLE_PRICE_RUPEES).is_some());
    assert_eq!(
        price_to_paise_guarded(MAX_PLAUSIBLE_PRICE_RUPEES + 1.0),
        None
    );
    assert_eq!(atm_strike_paise(1, 2), Some(2));
    assert_eq!(atm_strike_paise(24, 50), None);
    assert_eq!(atm_strike_paise(25, 50), Some(50));
    assert_eq!(
        classify_moneyness_paise("CE", 2_450_000, 2_450_000, 2_455_000),
        Moneyness::Atm
    );
    assert_eq!(
        classify_moneyness_paise("CE", 2_445_000, 2_450_000, 2_450_000),
        Moneyness::Itm
    );
    assert_eq!(
        classify_moneyness_paise("CE", 2_455_000, 2_450_000, 2_450_000),
        Moneyness::Otm
    );
    assert_eq!(observed_finest_step_paise(&[100, 150, 200, 250]), Some(50));

    // 3. ChainRow::age_secs exact `now == updated_ist_ns` boundary.
    let at = 1_798_103_700_000_000_000_i64;
    let row = ChainRow {
        security_id: 1,
        segment: 2,
        contract: Arc::from("NIFTY-31Dec2026-24500-CE"),
        leg: OptionLeg::Ce,
        strike_paise: 2_450_000,
        expiry_ymd: 20_261_231,
        lot: Some(75),
        lot_in_doubt: false,
        watched: true,
        last_paise: Some(10_000),
        last_trade_ist_secs: None,
        bid_paise: None,
        ask_paise: None,
        open_interest: OpenInterest::NotHeard,
        open_interest_change: Err(Unknown::NotWorkedOut),
        day_volume: None,
        updated_ist_ns: Some(at),
        spot_then_paise: None,
        class: Moneyness::Atm,
        steps_from_money: Some(0),
        steps_above_money: Some(0),
        differs_from_grid: false,
        greeks: Err(Unknown::NotWorkedOut),
        flow: Err(Unknown::NotWorkedOut),
    };
    assert_eq!(row.age_secs(at), Some(0));
    assert_eq!(row.age_secs(at - 1), Some(0));
    assert_eq!(row.age_secs(at + 999_999_999), Some(0));
    assert_eq!(row.age_secs(at + 1_000_000_000), Some(1));
}

#[test]
fn test_wave50_group18_fno_ban_settlement_freeze_bands_health_blame() {
    // 1. fno_ban_list: parse_trade_date `||` -> `&&`, clean `||` -> `&&`, parse_ban_csv exact MAX_BAN_FILE_BYTES.
    let expected_day = NaiveDate::from_ymd_opt(2026, 5, 15).expect("date");
    assert_eq!(
        parse_ban_csv(
            "Securities in Ban For Trade Date 15-MAY-2026-EXTRA:\nNIL\n",
            expected_day
        ),
        Err(BanListError::NoTradeDate)
    );
    assert_eq!(
        parse_ban_csv(
            "Securities in Ban For Trade Date 15-MAY-26:\nNIL\n",
            expected_day
        ),
        Err(BanListError::NoTradeDate)
    );
    assert_eq!(
        parse_ban_csv(
            "   Securities in Ban For Trade Date 15-MAY-2026:\n  1 , \"RELIANCE\" \n",
            expected_day
        ),
        Ok(vec!["RELIANCE".to_owned()])
    );
    let mut exact_csv = "Securities in Ban For Trade Date 15-MAY-2026:\nNIL\n".to_owned();
    exact_csv.push_str(&" ".repeat(MAX_BAN_FILE_BYTES - exact_csv.len()));
    assert_eq!(exact_csv.len(), MAX_BAN_FILE_BYTES);
    assert_eq!(parse_ban_csv(&exact_csv, expected_day), Ok(Vec::new()));
    let mut over_csv = exact_csv;
    over_csv.push(' ');
    assert_eq!(
        parse_ban_csv(&over_csv, expected_day),
        Err(BanListError::TooLarge(MAX_BAN_FILE_BYTES + 1))
    );

    // 2. ExpirySettlementConfig::exit_fee_rates: exact `effective_from == day_ymd` and
    //    ascending cards kill `>` -> `>=` and `held == from` -> `true`.
    let mk_card = |from: &str, brokerage: i64| ExitFeeCard {
        segment: "NSE_FNO".to_owned(),
        effective_from: from.to_owned(),
        valid_until: "2026-12-31".to_owned(),
        brokerage_paise_per_order: Some(brokerage),
        exchange_paise_per_crore: Some(350_000),
        sebi_paise_per_crore: Some(1_000),
        stt_sell_paise_per_crore: Some(1_000_000),
        stt_exercise_paise_per_crore: Some(1_250_000),
        gst_bps: Some(1_800),
        unverified: String::new(),
        sources: vec!["NSE circular".to_owned()],
    };
    let settle_cfg = ExpirySettlementConfig {
        enabled: true,
        final_prices: Vec::new(),
        exit_fee_cards: vec![mk_card("2026-01-01", 1_000), mk_card("2026-04-01", 2_000)],
    };
    let on_start = settle_cfg
        .exit_fee_rates("NSE_FNO", 20_260_401)
        .expect("effective_from == day_ymd must match");
    assert_eq!(on_start.brokerage_paise, 2_000);
    let after_start = settle_cfg
        .exit_fee_rates("NSE_FNO", 20_260_501)
        .expect("newer ascending card must supersede older card");
    assert_eq!(after_start.brokerage_paise, 2_000);

    // 3. FreezeLimitsConfig::validate: exact `exit_reserve_orders == 125` valid vs 126 invalid.
    let fl_ok = FreezeLimitsConfig {
        exit_reserve_orders: 125,
        ..FreezeLimitsConfig::default()
    };
    assert!(fl_ok.validate().is_ok());
    let fl_bad = FreezeLimitsConfig {
        exit_reserve_orders: 126,
        ..fl_ok
    };
    assert!(fl_bad.validate().is_err());

    // 4. PriceBandsConfig::recent_trades_rule_on: ascending dates pick newest; duplicate returns None.
    let pb = PriceBandsConfig {
        recent_trades_rules: vec![
            RecentTradesRuleConfig {
                from: "2026-01-01".to_owned(),
                low_price_rupees: 50,
                low_price_distance_rupees: 20,
                distance_percent: 40,
            },
            RecentTradesRuleConfig {
                from: "2026-04-01".to_owned(),
                low_price_rupees: 50,
                low_price_distance_rupees: 15,
                distance_percent: 30,
            },
        ],
        ..PriceBandsConfig::default()
    };
    let picked = pb
        .recent_trades_rule_on(NaiveDate::from_ymd_opt(2026, 4, 1).expect("date"))
        .expect("rule in force");
    assert_eq!(picked.distance_percent, 30);

    // 5. feed_health::evaluate_feed_health exact `FEED_STALE_TICK_SECS` boundary (`>`, not `>=`).
    let healthy_edge = FeedHealthInput {
        enabled: true,
        lane_running: true,
        connected: true,
        last_tick_age_secs: Some(FEED_STALE_TICK_SECS),
        ticks_total: 100,
        candles_total: 10,
        drops_total: 0,
        market_open: true,
        auth_rejected: false,
        instrumented: true,
        subscribed_stocks: 10,
        subscribed_indices: 2,
        decoded_emitted: 100,
        decoded_dropped: 0,
    };
    assert_eq!(
        evaluate_feed_health(Feed::Dhan, healthy_edge).verdict,
        FeedHealthVerdict::Ok
    );
    let stale_edge = FeedHealthInput {
        last_tick_age_secs: Some(FEED_STALE_TICK_SECS + 1),
        ..healthy_edge
    };
    assert_eq!(
        evaluate_feed_health(Feed::Dhan, stale_edge).verdict,
        FeedHealthVerdict::Down
    );

    // 6. feed_blame::classify_episode: STALL_SOURCE_NEVER_STREAMED under EPISODE_KIND_STALL_RESTART
    //    kills `delete match arm STALL_SOURCE_NEVER_STREAMED`.
    let mut ev = EpisodeEvidence::bare(
        EPISODE_KIND_STALL_RESTART,
        "groww",
        STALL_SOURCE_NEVER_STREAMED,
        -1,
    );
    ev.stall_reason = STALL_SOURCE_NEVER_STREAMED;
    assert_eq!(
        classify_episode(&ev),
        (BlameClass::Broker, "never_streamed")
    );
}

#[test]
fn test_wave50_group19_ingest_shed_and_trading_calendar_today() {
    // 1. decide_shed_level_all_signals_tracked: `else if session_burn_bytes == 0` vs `!=`.
    let mut state = ShedSignalState {
        by_runway: ShedLevel::AllDepth,
        ..ShedSignalState::default()
    };
    // Blind reading (free_bytes: None) with non-zero burn must HOLD existing runway level.
    let (lvl_hold, _, _) = decide_shed_level_all_signals_tracked(
        &mut state,
        0.50,
        None,
        100_000_000_000,
        false,
        None,
        1_000,
        40_000,
        0,
    );
    assert_eq!(state.by_runway, ShedLevel::AllDepth);
    assert_eq!(lvl_hold, ShedLevel::AllDepth);

    // Disabling the runway knob (`session_burn_bytes == 0`) must CLEAR `state.by_runway`.
    let (lvl_clear, _, _) = decide_shed_level_all_signals_tracked(
        &mut state, 0.50, None, 0, false, None, 1_000, 40_000, 0,
    );
    assert_eq!(state.by_runway, ShedLevel::None);
    assert_eq!(lvl_clear, ShedLevel::None);

    // 2. TradingCalendar::is_trading_day_today / is_muhurat_trading_today / is_mock_trading_today
    //    pinned deterministically across today & tomorrow (midnight-safe).
    let now_ist_secs = Utc::now().timestamp() + IST_UTC_OFFSET_SECONDS_I64;
    let today_ist = chrono::DateTime::from_timestamp(now_ist_secs, 0)
        .expect("valid IST timestamp")
        .date_naive();
    let tomorrow_ist = today_ist
        .checked_add_days(Days::new(1))
        .expect("tomorrow date");

    let mut closed_cfg = base_trading_config();
    for (idx, day) in [today_ist, tomorrow_ist].into_iter().enumerate() {
        if !matches!(day.weekday(), Weekday::Sat | Weekday::Sun) {
            closed_cfg.nse_holidays.push(NseHolidayEntry {
                date: day.format("%Y-%m-%d").to_string(),
                name: format!("Closed Today {idx}"),
            });
        }
    }
    let closed_cal = TradingCalendar::from_config(&closed_cfg).expect("closed calendar");
    assert!(!closed_cal.is_trading_day_today());
    assert!(!closed_cal.is_muhurat_trading_today());
    assert!(!closed_cal.is_mock_trading_today());

    let mut muhurat_cfg = base_trading_config();
    for (idx, day) in [today_ist, tomorrow_ist].into_iter().enumerate() {
        muhurat_cfg.muhurat_trading_dates.push(MuhuratTradingEntry {
            date: day.format("%Y-%m-%d").to_string(),
            name: format!("Muhurat Today {idx}"),
            session_start_ist: "18:00".to_owned(),
            session_end_ist: "19:00".to_owned(),
        });
    }
    let muhurat_cal = TradingCalendar::from_config(&muhurat_cfg).expect("muhurat calendar");
    assert!(muhurat_cal.is_muhurat_trading_today());
}
