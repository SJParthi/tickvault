//! Wave-32 extreme boundary & permutation tests for `tickvault-trading`.
//!
//! Covers all 10 Wave-32 verified fixes in `crates/trading/`:
//! 1. `[CAND-1]` `AggregatorCell::force_seal` resets `chain_broken[ord]` and
//!    `MultiTfAggregator::force_seal_all` resets all per-slot replay/gap/taint bits.
//! 2. `[CAND-2]` `observe_session_extremes_widened` & `adopt_exchange_day_extremes`
//!    reject inverted `day_high < day_low` frames before mutating marks or timestamps.
//! 3. `[OMS-1]` Cancel-safe RAII `HalfOpenProbeGuard` (`check_guard` & methods).
//! 4. `[OMS-2]` `next_readiness_probe_wait_secs_with_muhurat` boundary permutations.
//! 5. `[BRUTEX-1]` Unchanged re-poll short-circuit in `loader::load` (preserves live
//!    intraday state) and cold-start `SwapRefused` engine disarm in `apply_with_engine`.
//! 6. `[RISK-1]` Monotonic `last_exchange_timestamp`, decoupled backwards-jump check,
//!    and `TickGapTracker::reset()` clearing `refused_instruments`.
//! 7. `[OMS-3]` Sub-lot partial fill pricing anchored at the booked-lot boundary.
//! 8. `[OMS-4]` `reconcile_orders_with_active_aliases` `traded_price` fallback on
//!    non-finite or `<= 0.0` `average_traded_price`.
//! 9. `[BRUTEX-2]` `parse_recipe` timeframe count/empty/duplicate & fixed-instrument
//!    duplicate validation.
//! 10. `[INMEM-1]` `SpotBarStore::record_day_block` unsorted/duplicate fast-path guards.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use secrecy::SecretString;
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_NSE_FNO, OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
    ORDER_READINESS_PREMARKET_TRIGGER_SECS_OF_DAY_IST, SECONDS_PER_DAY,
    TICK_GAP_ALERT_THRESHOLD_SECS, TICK_GAP_ERROR_THRESHOLD_SECS, TICK_GAP_MIN_TICKS_BEFORE_ACTIVE,
    TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::feed::Feed;
use tickvault_common::order_types::{
    OrderStatus, OrderType, OrderUpdate, OrderValidity, ProductType, TransactionType,
};
use tickvault_common::tick_types::ParsedTick;
use tickvault_common::types::ExchangeSegment;

use tickvault_trading::brutex_host::audit::{AuditKind, CollectAlerts};
use tickvault_trading::brutex_host::engine::{
    BarInput, IntentSink, ReferenceDouble, StrategyEngine, TickInput,
};
use tickvault_trading::brutex_host::fixture::FIXTURE_COMMIT;
use tickvault_trading::brutex_host::loader::{LoadContext, load};
use tickvault_trading::brutex_host::manifest::{MANIFEST_NAME, manifest_json_for};
use tickvault_trading::brutex_host::recipe::{
    CHECK_CANDLES, CHECK_SIGNALS, CHECK_VALUES, ParamSnapshot, RECIPE_FILE, Recipe, parse_recipe,
};
use tickvault_trading::brutex_host::swap::apply_with_engine;
use tickvault_trading::brutex_host::{InstrumentKey, Refusal};
use tickvault_trading::candles::aggregator_cell::{AggregatorCell, FeedStrategy, TickPrices};
use tickvault_trading::candles::multi_tf_aggregator::MultiTfAggregator;
use tickvault_trading::candles::tf_index::TfIndex;
use tickvault_trading::in_mem::spot_bar_store::{RamBar, SlotKey, SpotBarStore};
use tickvault_trading::oms::api_client::OrderApiClient;
use tickvault_trading::oms::circuit_breaker::{CircuitState, OrderCircuitBreaker};
use tickvault_trading::oms::engine::{OrderManagementSystem, TokenProvider};
use tickvault_trading::oms::order_readiness::{
    next_readiness_probe_wait_secs, next_readiness_probe_wait_secs_with_muhurat,
};
use tickvault_trading::oms::rate_limiter::OrderRateLimiter;
use tickvault_trading::oms::reconciliation::{
    reconcile_orders, reconcile_orders_with_active_aliases,
};
use tickvault_trading::oms::types::{DhanOrderResponse, ManagedOrder, OmsError, PlaceOrderRequest};
use tickvault_trading::risk::tick_gap_tracker::{
    BackwardsJumpResult, TickGapResult, TickGapTracker,
};

const DAY1: u32 = 20_100 * 86_400;
const DAY2: u32 = 20_101 * 86_400;
const OPEN_SECS: u32 = 33_300; // 09:15:00 IST

fn make_tick(sid: u64, seg: u8, ts: u32, ltp: f32, vol: u32) -> ParsedTick {
    ParsedTick {
        security_id: sid,
        exchange_segment_code: seg,
        last_traded_price: ltp,
        exchange_timestamp: ts,
        volume: vol,
        ..ParsedTick::default()
    }
}

// ===========================================================================
// 1. [CAND-1] AggregatorCell::force_seal + MultiTfAggregator::force_seal_all
// ===========================================================================

#[test]
fn test_wave32_cand1_day1_counter_restart_and_force_seal_never_zero_day2_opening_volume() {
    // Part A: AggregatorCell direct test across M1..M60.
    let mut cell = AggregatorCell::empty();
    let t1 = make_tick(
        49_081,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY1 + OPEN_SECS,
        100.0,
        500,
    );
    for tf in TfIndex::ALL {
        let _ = cell.consume_tick(tf, &t1, 0, FeedStrategy::DEFAULT, 500);
    }
    // Simulate a Day-1 vendor counter restart (`rebase_open_buckets` sets `chain_broken = [true; TF_COUNT]`).
    cell.rebase_open_buckets(50);

    // Day-boundary force_seal across every timeframe must clear `chain_broken[ord]`.
    for tf in TfIndex::ALL {
        let _ = cell.force_seal(tf);
    }

    // Day-2 opening tick + second tick in the same opening bucket:
    // If `chain_broken` leaked from Day-1, Day-2's opening bucket baseline would be
    // forced to `cum_volume` instead of `baseline`, zeroing Day-2 opening volume!
    let d2_t1 = make_tick(
        49_081,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY2 + OPEN_SECS,
        101.0,
        200,
    );
    let d2_t2 = make_tick(
        49_081,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY2 + OPEN_SECS + 10,
        102.0,
        550,
    );
    for tf in [
        TfIndex::M1,
        TfIndex::M3,
        TfIndex::M5,
        TfIndex::M10,
        TfIndex::M15,
        TfIndex::M30,
        TfIndex::M60,
    ] {
        let _ = cell.consume_tick(tf, &d2_t1, 0, FeedStrategy::DEFAULT, 200);
        let _ = cell.consume_tick(tf, &d2_t2, 200, FeedStrategy::DEFAULT, 550);
        let snap = cell.snapshot(tf);
        assert_eq!(
            snap.volume, 550,
            "Day-2 opening volume on {tf:?} must equal full 550 (not zeroed by Day-1 chain_broken)"
        );
    }

    // Part B: MultiTfAggregator end-to-end across Day-1 replay gap + taint + counter restart
    // -> force_seal_all -> Day-2 live session.
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    agg.set_replay_mode(true);
    let r1 = make_tick(
        49_081,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY1 + OPEN_SECS,
        100.0,
        1_000,
    );
    let _ = agg.consume_tick(Feed::Dhan, &r1, None, |_, _, _, _, _| {});
    agg.mark_replay_gap();
    let r2 = make_tick(
        49_081,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY1 + OPEN_SECS + 120,
        101.0,
        2_000,
    );
    let _ = agg.consume_tick(Feed::Dhan, &r2, None, |_, _, _, _, _| {});
    let _ = agg.finish_replay(true, |_, _, _, _, _| {});

    // Trigger Day-1 counter restart after handover, then flush day boundary.
    let restart = make_tick(
        49_081,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY1 + OPEN_SECS + 180,
        102.0,
        50,
    );
    let _ = agg.consume_tick(Feed::Dhan, &restart, None, |_, _, _, _, _| {});
    let _ = agg.force_seal_all(|_, _, _, _, _| {});

    // Day-2 live ticks: opening bar + closing roll on M1..M60 MUST NOT be suppressed by
    // stale Day-1 replay taint/gap bits and MUST carry exact non-zero Day-2 volume!
    let mut d2_sealed: Vec<(TfIndex, u32, u64)> = Vec::new();
    let d2_a = make_tick(
        49_081,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY2 + OPEN_SECS,
        200.0,
        300,
    );
    let d2_b = make_tick(
        49_081,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY2 + OPEN_SECS + 20,
        205.0,
        900,
    );
    let d2_roll = make_tick(
        49_081,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY2 + OPEN_SECS + 3_600,
        210.0,
        1_200,
    );
    let _ = agg.consume_tick(Feed::Dhan, &d2_a, None, |_, _, _, tf, s| {
        d2_sealed.push((tf, s.bucket_start_ist_secs, s.volume));
    });
    let _ = agg.consume_tick(Feed::Dhan, &d2_b, None, |_, _, _, tf, s| {
        d2_sealed.push((tf, s.bucket_start_ist_secs, s.volume));
    });
    let _ = agg.consume_tick(Feed::Dhan, &d2_roll, None, |_, _, _, tf, s| {
        d2_sealed.push((tf, s.bucket_start_ist_secs, s.volume));
    });

    for tf in [
        TfIndex::M1,
        TfIndex::M5,
        TfIndex::M15,
        TfIndex::M30,
        TfIndex::M60,
    ] {
        let found = d2_sealed
            .iter()
            .find(|(t, bs, _)| *t == tf && *bs == DAY2 + OPEN_SECS);
        let (_, _, vol) = found.unwrap_or_else(|| {
            panic!("Day-2 opening bar on {tf:?} was unexpectedly suppressed: {d2_sealed:?}")
        });
        assert_eq!(
            *vol, 900,
            "Day-2 opening volume on {tf:?} must equal 900 (not zeroed or dropped)"
        );
    }
}

// ===========================================================================
// 2. [CAND-2] Inverted session extremes (day_high < day_low)
// ===========================================================================

#[test]
fn test_wave32_cand2_inverted_session_extremes_never_poison_marks_ts_or_opening_bar() {
    let mut cell = AggregatorCell::empty();

    // Case 1: Fresh cell receives inverted frame (day_high=80 < day_low=120).
    let mut inv1 = make_tick(
        101,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY1 + OPEN_SECS + 5,
        100.0,
        10,
    );
    inv1.day_high = 80.0;
    inv1.day_low = 120.0;
    let d1 = cell.observe_session_extremes(&inv1, DAY1 + OPEN_SECS + 5);
    assert!(d1.is_empty());

    // Opening bucket must NOT adopt inverted day_high=80 or day_low=120!
    let _ = cell.consume_tick(TfIndex::M1, &inv1, 0, FeedStrategy::DEFAULT, 10);
    let snap = cell.snapshot(TfIndex::M1);
    assert_eq!(
        snap.high, 100.0,
        "inverted day_high must not alter bar high"
    );
    assert_eq!(snap.low, 100.0, "inverted day_low must not alter bar low");

    // Case 2: Valid frame in minute 2 (non-opening bucket) seeds marks.
    let mut valid1 = make_tick(
        101,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY1 + OPEN_SECS + 65,
        101.0,
        20,
    );
    valid1.day_high = 105.0;
    valid1.day_low = 95.0;
    let d2 = cell.observe_session_extremes(&valid1, DAY1 + OPEN_SECS + 65);
    assert!(
        d2.is_empty(),
        "first valid observation establishes baseline with no spurious delta from prior inverted frame"
    );
    let _ = cell.consume_tick_with_extremes(
        TfIndex::M1,
        &valid1,
        TickPrices::from_tick(&valid1),
        10,
        FeedStrategy::DEFAULT,
        20,
        d2,
        None,
        DAY1 + OPEN_SECS + 65,
        false,
    );

    // Case 3: Seeded cell receives inverted frame stamped in minute 3 (OPEN+130) whose
    // day_high=130 EXCEEDS prior high=105 while day_high < day_low=140.
    // Must be rejected BEFORE mutating marks OR moving last_observed_ts into minute 3!
    let mut inv2 = make_tick(
        101,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY1 + OPEN_SECS + 130,
        102.0,
        30,
    );
    inv2.day_high = 130.0;
    inv2.day_low = 140.0;
    let d3 = cell.observe_session_extremes(&inv2, DAY1 + OPEN_SECS + 130);
    assert!(
        d3.is_empty(),
        "seeded cell must reject inverted day_high=130 < day_low=140"
    );

    // Case 4: Valid widening still in minute 2 (OPEN+75) MUST see same-bucket attribution
    // (proving inv2 did NOT move last_observed_ts into minute 3) AND widen to 108.0/94.0
    // (proving inv2 did NOT move last_seen_day_high to 130.0)!
    let mut valid2 = make_tick(
        101,
        EXCHANGE_SEGMENT_NSE_FNO,
        DAY1 + OPEN_SECS + 75,
        104.0,
        40,
    );
    valid2.day_high = 108.0;
    valid2.day_low = 94.0;
    let d4 = cell.observe_session_extremes(&valid2, DAY1 + OPEN_SECS + 75);
    assert_eq!(d4.new_high, Some(108.0));
    assert_eq!(d4.new_low, Some(94.0));
    let _ = cell.consume_tick_with_extremes(
        TfIndex::M1,
        &valid2,
        TickPrices::from_tick(&valid2),
        20,
        FeedStrategy::DEFAULT,
        40,
        d4,
        None,
        DAY1 + OPEN_SECS + 75,
        false,
    );
    let m2_snap = cell.snapshot(TfIndex::M1);
    assert_eq!(
        m2_snap.high, 108.0,
        "same-bucket attribution must succeed because inv2 did not poison last_observed_ts"
    );
    assert_eq!(
        m2_snap.low, 94.0,
        "same-bucket low attribution must succeed after rejected inverted frame"
    );
}

// ===========================================================================
// 3. [OMS-1] Cancel-safe HalfOpenProbeGuard public API permutations
// ===========================================================================

#[test]
fn test_wave32_oms1_half_open_probe_guard_api_and_state_transitions() {
    let cb = OrderCircuitBreaker::new();

    // Closed: check_guard returns disarmed guard; record_success/failure/release_probe/disarm work.
    let g_closed = cb.check_guard().expect("closed admits");
    assert!(!g_closed.is_armed());
    g_closed.release_probe();
    assert_eq!(cb.state(), CircuitState::Closed);

    let mut g_disarm = cb.check_guard().expect("closed admits 2");
    g_disarm.disarm();
    assert!(!g_disarm.is_armed());
    drop(g_disarm);

    let g_ok = cb.check_guard().expect("closed admits 3");
    g_ok.record_success();
    assert_eq!(cb.failure_count(), 0);

    // Trip the breaker open via guard.record_failure().
    for _ in 0..OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
        let g = cb.check_guard().expect("closed until threshold");
        g.record_failure();
    }
    assert_eq!(cb.state(), CircuitState::Open);
    assert!(matches!(
        cb.check_guard(),
        Err(OmsError::CircuitBreakerOpen)
    ));

    // Manual reset returns to Closed and re-admits guards.
    cb.reset();
    assert_eq!(cb.state(), CircuitState::Closed);
    let g_post = cb.check_guard().expect("closed after reset");
    assert!(!g_post.is_armed());
    drop(g_post);
}

// ===========================================================================
// 4. [OMS-2] Muhurat-aware readiness probe schedule permutations
// ===========================================================================

#[test]
fn test_wave32_oms2_next_readiness_probe_wait_secs_with_muhurat_extreme_permutations() {
    let trigger = ORDER_READINESS_PREMARKET_TRIGGER_SECS_OF_DAY_IST; // 31_500 (08:45)
    let close = TICK_PERSIST_END_SECS_OF_DAY_IST; // 56_400 (15:40)

    // 1. None delegates identically to next_readiness_probe_wait_secs across all boundary points.
    for t in [
        0,
        1,
        trigger - 1,
        trigger,
        trigger + 1,
        43_200,
        close - 1,
        close,
        close + 1,
        64_800,
        SECONDS_PER_DAY - 1,
        SECONDS_PER_DAY,
        u32::MAX,
    ] {
        assert_eq!(
            next_readiness_probe_wait_secs_with_muhurat(t, None),
            next_readiness_probe_wait_secs(t),
            "None must match legacy helper at t={t}"
        );
    }

    // 2. Evening Muhurat [18:00, 19:30) -> probe window [17:30, 19:30) = [63_000, 70_200).
    let evening = Some((64_800, 70_200));
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(0, evening),
        u64::from(trigger)
    );
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(trigger, evening),
        0
    );
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(close - 1, evening),
        0
    );
    // Immediately after regular close -> wakes at 17:30 (63_000), NOT tomorrow 08:45!
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(close, evening),
        u64::from(63_000 - close)
    );
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(62_999, evening),
        1
    );
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(63_000, evening),
        0
    );
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(64_800, evening),
        0
    );
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(70_199, evening),
        0
    );
    // At Muhurat close -> sleeps overnight to tomorrow's 08:45.
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(70_200, evening),
        u64::from(SECONDS_PER_DAY - 70_200) + u64::from(trigger)
    );

    // 3. Afternoon Muhurat overlapping regular hours [13:45, 14:45): no extra evening wake.
    let afternoon = Some((49_500, 53_100));
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(close, afternoon),
        next_readiness_probe_wait_secs(close)
    );

    // 4. Close-straddling Muhurat [15:30, 16:30): stays active seamlessly through 16:29:59.
    let straddle = Some((55_800, 59_400));
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(close, straddle),
        0
    );
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(59_399, straddle),
        0
    );
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(59_400, straddle),
        u64::from(SECONDS_PER_DAY - 59_400) + u64::from(trigger)
    );

    // 5. Early-morning Muhurat [07:00, 08:00) -> probe window [06:30, 08:00) = [23_400, 28_800).
    let early = Some((25_200, 28_800));
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(21_600, early),
        1_800
    );
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(23_400, early),
        0
    );
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(28_800, early),
        u64::from(trigger - 28_800)
    );

    // 6. Midnight-adjacent Muhurat [00:10, 01:00) tests saturating_sub(1800) -> 0 without underflow.
    let midnight = Some((600, 3_600));
    assert_eq!(next_readiness_probe_wait_secs_with_muhurat(0, midnight), 0);
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(3_599, midnight),
        0
    );
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(3_600, midnight),
        u64::from(trigger - 3_600)
    );

    // 7. Degenerate / inverted / clamped windows never panic or produce bogus 0s.
    for bad in [
        Some((64_800, 64_800)),
        Some((70_000, 64_800)),
        Some((SECONDS_PER_DAY, SECONDS_PER_DAY + 100)),
    ] {
        assert_eq!(
            next_readiness_probe_wait_secs_with_muhurat(65_000, bad),
            next_readiness_probe_wait_secs(65_000)
        );
    }
    // `end > SECONDS_PER_DAY` clamps to SECONDS_PER_DAY so `u32::MAX` still sleeps to tomorrow.
    assert_eq!(
        next_readiness_probe_wait_secs_with_muhurat(u32::MAX, Some((64_800, u32::MAX))),
        u64::from(trigger)
    );
}

// ===========================================================================
// 5. [BRUTEX-1] Unchanged re-poll preserves intraday state & cold SwapRefused
// ===========================================================================

fn write_signed_folder(dir: &Path, files: &[(&str, String)]) {
    std::fs::create_dir_all(dir).expect("create dir");
    for (name, body) in files {
        std::fs::write(dir.join(name), body.as_bytes()).expect("write file");
    }
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, body)| (*name, body.as_bytes()))
        .collect();
    let manifest = manifest_json_for(&refs);
    std::fs::write(dir.join(MANIFEST_NAME), manifest).expect("write manifest");
}

fn make_brutex_temp_root(tag: &str) -> std::path::PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "tickvault_wave32_brutex_{tag}_{}_{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("mkdir");
    p
}

fn write_valid_fixed_version(root: &Path, strategy: &str, version: u32) {
    let recipe_json = format!(
        r#"{{"schema":"tickvault-strategy-recipe/1","name":"{strategy}","version":{version},"status":"approved","approved_by":"Parthiban","approved_at_ist":"2026-10-29T18:00:00+05:30","brutex_commit":"{FIXTURE_COMMIT}","dynamic":false,"instruments":[{{"security_id":13,"exchange_segment":0}}],"timeframes":["1m"],"settings":{{}},"backtest":{{"trades":1}},"sanity_limits":{{"max_param_change_fraction":0.5}}}}"#
    );
    // 3 bars for ReferenceDouble: 100 -> 105 (entry/buy) -> 102 (exit/sell).
    let candles = "ts_ist,security_id,exchange_segment,timeframe,open,high,low,close,volume\n\
         2026-10-27T09:15:00,13,0,1m,100.0,101.0,99.0,100.0,1000\n\
         2026-10-27T09:16:00,13,0,1m,105.0,106.0,104.0,105.0,1000\n\
         2026-10-27T09:17:00,13,0,1m,102.0,103.0,101.0,102.0,1000\n"
        .to_owned();
    let values = "ts_ist,security_id,exchange_segment,timeframe,close,prev_close\n\
                  2026-10-27T09:15:00,13,0,1m,100.0,0.0\n\
                  2026-10-27T09:16:00,13,0,1m,105.0,100.0\n\
                  2026-10-27T09:17:00,13,0,1m,102.0,105.0\n"
        .to_owned();
    let signals =
        "ts_ist,security_id,exchange_segment,timeframe,signal,side,qty_lots,entry_price,stop_loss,target\n\
         2026-10-27T09:15:00,13,0,1m,none,,0,0,0,0\n\
         2026-10-27T09:16:00,13,0,1m,entry,buy,1,0,104.0,107.0\n\
         2026-10-27T09:17:00,13,0,1m,exit,sell,1,0,101.0,104.0\n"
            .to_owned();
    write_signed_folder(
        &root.join(format!("v{version}")),
        &[
            (RECIPE_FILE, recipe_json),
            (CHECK_CANDLES, candles),
            (CHECK_VALUES, values),
            (CHECK_SIGNALS, signals),
        ],
    );
}

#[test]
fn test_wave32_brutex1_unchanged_repoll_preserves_intraday_state_and_cold_swap_refused_resets() {
    struct SpyEngine {
        inner: ReferenceDouble,
        configure_calls: usize,
        bar_calls: usize,
        reset_calls: usize,
        intraday_watermark: f64,
    }
    impl StrategyEngine for SpyEngine {
        fn configure(
            &mut self,
            recipe: &Recipe,
            params: Option<&ParamSnapshot>,
            universe: &[InstrumentKey],
        ) -> Result<(), Refusal> {
            self.configure_calls += 1;
            self.intraday_watermark = 0.0; // Simulates intraday state wipe on reconfigure!
            self.inner.configure(recipe, params, universe)
        }
        fn on_tick(&mut self, tick: &TickInput, out: &mut IntentSink) {
            self.inner.on_tick(tick, out);
        }
        fn on_bar(&mut self, bar: &BarInput, out: &mut IntentSink) {
            self.bar_calls += 1;
            self.intraday_watermark = self.intraday_watermark.max(bar.close);
            self.inner.on_bar(bar, out);
        }
        fn value_columns(&self) -> &[String] {
            self.inner.value_columns()
        }
        fn bar_values(&self, key: InstrumentKey, timeframe: u8, out: &mut [f64]) -> bool {
            self.inner.bar_values(key, timeframe, out)
        }
        fn reset(&mut self) {
            self.reset_calls += 1;
            self.intraday_watermark = 0.0;
            self.inner.reset();
        }
    }

    let strategy = "alpha_wave32";
    let base = make_brutex_temp_root("cand");
    let root = base.join(strategy);
    write_valid_fixed_version(&root, strategy, 1);

    let known = |k: InstrumentKey| k.security_id == 13 && k.exchange_segment == 0;
    let ctx = LoadContext {
        built_commit: FIXTURE_COMMIT,
        trading_day: "2026-10-30",
        at_ist: "2026-10-30T08:40:00+05:30",
        is_known: &known,
    };

    // Part A: Cold-start SwapRefused (`current == None`, mid-session 10:00 IST) MUST reset/disarm engine!
    let mut cold_engine = SpyEngine {
        inner: ReferenceDouble::new(),
        configure_calls: 0,
        bar_calls: 0,
        reset_calls: 0,
        intraday_watermark: 0.0,
    };
    let mut alerts = CollectAlerts::default();
    let cold_out = load(&root, &ctx, &mut cold_engine, None, &mut alerts);
    assert!(cold_out.changed);
    let (live_cold, ev_cold) = apply_with_engine(
        cold_out,
        None,
        &mut cold_engine,
        true,
        10 * 3600,
        "2026-10-30T10:00:00+05:30",
    );
    assert!(live_cold.is_none(), "cold mid-session swap must be refused");
    assert_eq!(ev_cold.last().map(|e| e.kind), Some(AuditKind::SwapRefused));
    assert_eq!(
        cold_engine.reset_calls, 1,
        "cold-start SwapRefused must call engine.reset() to disarm refused candidate"
    );
    // Feeding bars to the disarmed ReferenceDouble must emit ZERO intents and expose no bar_values.
    let key = InstrumentKey {
        security_id: 13,
        exchange_segment: 0,
    };
    let mut sink = IntentSink::with_capacity(4);
    for (ts, close) in [(1_761_801_000, 100.0), (1_761_801_060, 120.0)] {
        cold_engine.on_bar(
            &BarInput {
                key,
                timeframe: 0,
                open_ist_secs: ts,
                open: close,
                high: close,
                low: close,
                close,
                volume: 10,
            },
            &mut sink,
        );
    }
    assert!(
        sink.intents().is_empty(),
        "disarmed engine after cold SwapRefused must emit ZERO intents"
    );
    let mut vals = [0.0_f64; 2];
    assert!(!cold_engine.bar_values(key, 0, &mut vals));

    // Part B: Pre-open load -> live intraday bars accumulate state -> unchanged mid-session re-poll
    // MUST NOT touch `engine` (0 configure calls, 0 replay bar calls, intraday state preserved!).
    let mut live_engine = SpyEngine {
        inner: ReferenceDouble::new(),
        configure_calls: 0,
        bar_calls: 0,
        reset_calls: 0,
        intraday_watermark: 0.0,
    };
    let out1 = load(&root, &ctx, &mut live_engine, None, &mut alerts);
    let (live1, ev1) = apply_with_engine(
        out1,
        None,
        &mut live_engine,
        true,
        8 * 3600,
        "2026-10-30T08:00:00+05:30",
    );
    let active = live1.expect("pre-open v1 swapped live");
    assert_eq!(ev1.last().map(|e| e.kind), Some(AuditKind::Swapped));

    // Feed live intraday bar so engine holds intraday state (close=555.5).
    live_engine.on_bar(
        &BarInput {
            key,
            timeframe: 0,
            open_ist_secs: 1_761_805_000,
            open: 550.0,
            high: 560.0,
            low: 545.0,
            close: 555.5,
            volume: 100,
        },
        &mut sink,
    );
    assert_eq!(live_engine.intraday_watermark, 555.5);

    let cfg_before = live_engine.configure_calls;
    let bars_before = live_engine.bar_calls;
    let resets_before = live_engine.reset_calls;

    // Re-poll unchanged folder mid-session: MUST short-circuit before touching engine!
    let repoll = load(&root, &ctx, &mut live_engine, Some(&active), &mut alerts);
    assert!(
        !repoll.changed,
        "unchanged re-poll must report changed=false"
    );
    assert_eq!(repoll.live.as_ref(), Some(&active));
    assert_eq!(
        live_engine.configure_calls, cfg_before,
        "unchanged re-poll must NEVER call engine.configure"
    );
    assert_eq!(
        live_engine.bar_calls, bars_before,
        "unchanged re-poll must NEVER replay bars into live engine"
    );
    assert_eq!(live_engine.reset_calls, resets_before);
    assert_eq!(
        live_engine.intraday_watermark, 555.5,
        "live intraday strategy state must survive unchanged re-poll intact"
    );
    assert!(live_engine.bar_values(key, 0, &mut vals));
    assert_eq!(vals[0], 555.5);

    let _ = std::fs::remove_dir_all(&base);
}

// ===========================================================================
// 6. [RISK-1] TickGapTracker monotonicity, backwards separation, reset()
// ===========================================================================

#[test]
fn test_wave32_risk1_tick_gap_tracker_interleaved_backwards_monotonic_and_reset() {
    let mut tracker = TickGapTracker::new(16);
    let base: u32 = 1_700_000_000;

    // Warm up calling detect_timestamp_backwards_jump BEFORE record_tick (real pipeline order).
    for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
        let ts = base + i;
        let bj = tracker.detect_timestamp_backwards_jump(5001, 2, ts);
        if i == 0 {
            assert_eq!(bj, BackwardsJumpResult::FirstSeen);
        } else {
            assert_eq!(bj, BackwardsJumpResult::Normal);
        }
        assert_eq!(tracker.record_tick(5001, 2, ts), TickGapResult::Ok);
    }

    // Warning-level forward gap after detect_timestamp_backwards_jump must NOT be blinded!
    let warn_ts = base + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ALERT_THRESHOLD_SECS;
    assert_eq!(
        tracker.detect_timestamp_backwards_jump(5001, 2, warn_ts),
        BackwardsJumpResult::Normal
    );
    assert_eq!(
        tracker.record_tick(5001, 2, warn_ts),
        TickGapResult::Warning {
            gap_secs: TICK_GAP_ALERT_THRESHOLD_SECS
        }
    );

    // Error-level forward gap after detect_timestamp_backwards_jump must NOT be blinded!
    let err_ts = warn_ts + TICK_GAP_ERROR_THRESHOLD_SECS;
    assert_eq!(
        tracker.detect_timestamp_backwards_jump(5001, 2, err_ts),
        BackwardsJumpResult::Normal
    );
    assert_eq!(
        tracker.record_tick(5001, 2, err_ts),
        TickGapResult::Error {
            gap_secs: TICK_GAP_ERROR_THRESHOLD_SECS
        }
    );

    // Out-of-order backwards tick far in the past: must NOT regress last_exchange_timestamp
    // (otherwise the next live tick err_ts + 1 would falsely fire a giant forward gap!).
    let stale_ts = err_ts - TICK_GAP_ERROR_THRESHOLD_SECS - 20;
    assert_eq!(
        tracker.detect_timestamp_backwards_jump(5001, 2, stale_ts),
        BackwardsJumpResult::Backwards {
            delta_secs: TICK_GAP_ERROR_THRESHOLD_SECS + 20,
            last_seen: err_ts,
        }
    );
    assert_eq!(tracker.record_tick(5001, 2, stale_ts), TickGapResult::Ok);

    // Next live tick +1s from err_ts must be Ok (NOT a false Error gap from stale_ts!).
    assert_eq!(tracker.record_tick(5001, 2, err_ts + 1), TickGapResult::Ok);

    // Verify reset clears all counters including refused_instruments.
    tracker.reset();
    assert_eq!(tracker.tracked_securities(), 0);
    assert_eq!(tracker.total_warnings(), 0);
    assert_eq!(tracker.total_errors(), 0);
    assert_eq!(tracker.refused_instruments(), 0);
}

// ===========================================================================
// 7. [OMS-3] Sub-lot partial fill pricing from booked-lot boundary
// ===========================================================================

struct DummyTokenProvider;
impl TokenProvider for DummyTokenProvider {
    fn get_access_token(&self) -> Result<SecretString, OmsError> {
        Ok(SecretString::from("dummy".to_owned()))
    }
}

fn make_dry_oms_for_test() -> OrderManagementSystem {
    let api = OrderApiClient::new(
        reqwest::Client::new(),
        "http://127.0.0.1:1".to_owned(),
        "CLIENT1".to_owned(),
    );
    OrderManagementSystem::new(
        api,
        OrderRateLimiter::new(100),
        Box::new(DummyTokenProvider),
        "CLIENT1".to_owned(),
    )
}

#[tokio::test]
async fn test_wave32_oms3_sublot_partial_fill_booked_lot_boundary_buy_and_sell() {
    let mut oms = make_dry_oms_for_test();

    for (txn, expected_sign) in [
        (TransactionType::Buy, 1_i32),
        (TransactionType::Sell, -1_i32),
    ] {
        let oid = oms
            .place_order(PlaceOrderRequest {
                security_id: 49_081,
                exchange_segment: ExchangeSegment::NseFno,
                transaction_type: txn,
                order_type: OrderType::Limit,
                product_type: ProductType::Intraday,
                validity: OrderValidity::Day,
                quantity: 150,
                price: 100.0,
                trigger_price: 0.0,
                lot_size: 75,
                expiry_date: None,
            })
            .await
            .expect("dry place");

        let mk_upd = |qty: i64, avg: f64, status: &str| {
            let mut u: OrderUpdate = serde_json::from_str("{}").expect("default OrderUpdate");
            u.order_no = oid.clone();
            u.status = status.to_owned();
            u.traded_qty = qty;
            u.avg_traded_price = avg;
            u.exchange = "NSE".to_owned();
            u.segment = "D".to_owned();
            u
        };

        // 1. Sub-lot fill 20 @ 100.0 -> 0 whole lots booked.
        assert!(
            oms.handle_order_update(&mk_upd(20, 100.0, "PART_TRADED"))
                .unwrap()
                .is_none()
        );
        // 2. Sub-lot fill 50 @ 112.0 (20@100 + 30@120 = 5600/50 = 112.0) -> still 0 lots.
        assert!(
            oms.handle_order_update(&mk_upd(50, 112.0, "PART_TRADED"))
                .unwrap()
                .is_none()
        );
        // 3. Complete lot 1: 75 @ 120.0 (50@112 + 25@136 = 9000/75 = 120.0) -> 1 whole lot!
        //    Must book 1 lot @ 120.0 (booked-lot boundary = 0), NOT 136.0!
        let f1 = oms
            .handle_order_update(&mk_upd(75, 120.0, "PART_TRADED"))
            .unwrap()
            .expect("lot 1 completion emits FillEvent");
        assert_eq!(f1.fill_lots, expected_sign);
        assert!(
            (f1.avg_price - 120.0).abs() < 1e-9,
            "lot 1 completion must price at 120.0 (got {})",
            f1.avg_price
        );

        // 4. Whole-lot fill for lot 2: 75@120 -> 150@135 (lot 2 traded @ 150.0).
        let f2 = oms
            .handle_order_update(&mk_upd(150, 135.0, "TRADED"))
            .unwrap()
            .expect("lot 2 completion emits FillEvent");
        assert_eq!(f2.fill_lots, expected_sign);
        assert!(
            (f2.avg_price - 150.0).abs() < 1e-9,
            "lot 2 incremental VWAP must be 150.0 (got {})",
            f2.avg_price
        );
    }
}

// ===========================================================================
// 8. [OMS-4] Reconciliation traded_price fallback matrix
// ===========================================================================

fn make_managed(id: &str, status: OrderStatus, qty: i64, avg: f64) -> ManagedOrder {
    ManagedOrder {
        order_id: id.to_owned(),
        correlation_id: format!("corr-{id}"),
        security_id: 49_081,
        exchange_segment: ExchangeSegment::NseFno,
        transaction_type: TransactionType::Buy,
        order_type: OrderType::Limit,
        product_type: ProductType::Intraday,
        validity: OrderValidity::Day,
        quantity: 50,
        price: 100.0,
        trigger_price: 0.0,
        status,
        traded_qty: qty,
        avg_traded_price: avg,
        lot_size: 25,
        created_at_us: 0,
        updated_at_us: 0,
        needs_reconciliation: false,
        modification_count: 0,
    }
}

fn make_dhan_resp(
    id: &str,
    status: &str,
    qty: i64,
    avg: f64,
    traded_price: f64,
) -> DhanOrderResponse {
    let mut r: DhanOrderResponse = serde_json::from_str("{}").expect("default DhanOrderResponse");
    r.order_id = id.to_owned();
    r.order_status = status.to_owned();
    r.filled_qty = qty;
    r.traded_quantity = qty;
    r.average_traded_price = avg;
    r.traded_price = traded_price;
    r
}

#[test]
fn test_wave32_oms4_reconcile_orders_traded_price_fallback_and_nonfinite_matrix() {
    // 1. average_traded_price is 0.0 / negative / NaN / +Inf / -Inf, traded_price = 142.75:
    //    reconciliation MUST fall back to 142.75!
    for bad_avg in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut oms = HashMap::new();
        oms.insert(
            "O1".to_owned(),
            make_managed("O1", OrderStatus::Pending, 0, 0.0),
        );
        let dhan = vec![make_dhan_resp("O1", "TRADED", 50, bad_avg, 142.75)];
        let (report, updates) = reconcile_orders(&oms, &dhan);
        assert_eq!(report.mismatches_found, 1);
        assert_eq!(updates.len(), 1);
        assert!(
            (updates[0].avg_traded_price - 142.75).abs() < 1e-9,
            "bad_avg={bad_avg:?} must fall back to traded_price 142.75, got {}",
            updates[0].avg_traded_price
        );

        // And when OMS ALREADY has 142.75 & Traded, fallback prevents spurious mismatch!
        let mut oms_match = HashMap::new();
        oms_match.insert(
            "O1".to_owned(),
            make_managed("O1", OrderStatus::Traded, 50, 142.75),
        );
        let aliases: HashMap<String, String> = HashMap::new();
        let (rep2, upd2) =
            reconcile_orders_with_active_aliases(&oms_match, std::iter::empty(), &aliases, &dhan);
        assert_eq!(rep2.mismatches_found, 0);
        assert!(
            upd2.is_empty(),
            "bad_avg={bad_avg:?} with matching traded_price=142.75 must emit zero spurious updates"
        );
    }

    // 2. Both average_traded_price=NaN and traded_price=0.0 -> keeps NaN so mismatch surfaces!
    let mut oms_nan = HashMap::new();
    oms_nan.insert(
        "O2".to_owned(),
        make_managed("O2", OrderStatus::Traded, 50, 100.0),
    );
    let dhan_nan = vec![make_dhan_resp("O2", "TRADED", 50, f64::NAN, 0.0)];
    let (_, updates_nan) = reconcile_orders(&oms_nan, &dhan_nan);
    assert_eq!(updates_nan.len(), 1);
    assert!(updates_nan[0].avg_traded_price.is_nan());

    // 3. Pending order with average_traded_price=0.0 and traded_price=NaN stays 0.0 (no poison).
    let mut oms_zero = HashMap::new();
    oms_zero.insert(
        "O3".to_owned(),
        make_managed("O3", OrderStatus::Pending, 0, 0.0),
    );
    let dhan_zero = vec![make_dhan_resp("O3", "PENDING", 0, 0.0, f64::NAN)];
    let (_, updates_zero) = reconcile_orders(&oms_zero, &dhan_zero);
    assert!(updates_zero.is_empty());
}

// ===========================================================================
// 9. [BRUTEX-2] parse_recipe timeframe & fixed-instrument duplicate validation
// ===========================================================================

fn build_recipe_bytes(dynamic: bool, instruments: &str, timeframes: &[String]) -> Vec<u8> {
    let tfs_json = serde_json::to_string(timeframes).expect("serialize tfs");
    format!(
        r#"{{"schema":"tickvault-strategy-recipe/1","name":"s","version":1,"status":"approved","approved_by":"Parthiban","approved_at_ist":"2026-10-29T18:00:00+05:30","brutex_commit":"{FIXTURE_COMMIT}","dynamic":{dynamic},"instruments":{instruments},"timeframes":{tfs_json},"settings":{{}},"backtest":{{}},"sanity_limits":{{"max_param_change_fraction":0.5}}}}"#
    )
    .into_bytes()
}

#[test]
fn test_wave32_brutex2_parse_recipe_rejects_empty_dup_excess_timeframes_and_dup_fixed_instruments()
{
    let one_inst = r#"[{"security_id":13,"exchange_segment":0}]"#;

    // 1. Empty or whitespace-only timeframe entries rejected.
    for bad_tfs in [
        vec!["".to_owned()],
        vec!["1m".to_owned(), "".to_owned()],
        vec!["1m".to_owned(), "   \t ".to_owned()],
    ] {
        let bytes = build_recipe_bytes(false, one_inst, &bad_tfs);
        assert!(
            matches!(
                parse_recipe(&bytes, 1, FIXTURE_COMMIT),
                Err(Refusal::BadRecipe(_))
            ),
            "empty/whitespace timeframe {bad_tfs:?} must be rejected"
        );
    }

    // 2. Duplicate timeframes rejected.
    let dup_tfs = vec!["1m".to_owned(), "5m".to_owned(), "1m".to_owned()];
    assert!(matches!(
        parse_recipe(
            &build_recipe_bytes(false, one_inst, &dup_tfs),
            1,
            FIXTURE_COMMIT
        ),
        Err(Refusal::BadRecipe(_))
    ));

    // 3. Exact u8::MAX (255) unique timeframes accepted; 256 rejected.
    let max_tfs: Vec<String> = (0..usize::from(u8::MAX))
        .map(|i| format!("tf{i}"))
        .collect();
    let parsed_max = parse_recipe(
        &build_recipe_bytes(false, one_inst, &max_tfs),
        1,
        FIXTURE_COMMIT,
    )
    .expect("255 unique timeframes must be accepted");
    assert_eq!(parsed_max.timeframes.len(), usize::from(u8::MAX));

    let over_tfs: Vec<String> = (0..=usize::from(u8::MAX))
        .map(|i| format!("tf{i}"))
        .collect();
    assert!(matches!(
        parse_recipe(
            &build_recipe_bytes(false, one_inst, &over_tfs),
            1,
            FIXTURE_COMMIT
        ),
        Err(Refusal::BadRecipe(_))
    ));

    // 4. Duplicate InstrumentKey on fixed (!dynamic) recipe rejected.
    let dup_inst =
        r#"[{"security_id":13,"exchange_segment":0},{"security_id":13,"exchange_segment":0}]"#;
    assert!(matches!(
        parse_recipe(
            &build_recipe_bytes(false, dup_inst, &["1m".to_owned()]),
            1,
            FIXTURE_COMMIT
        ),
        Err(Refusal::BadRecipe(_))
    ));

    // 5. Same security_id on DIFFERENT exchange_segment is distinct and accepted!
    let distinct_seg =
        r#"[{"security_id":27,"exchange_segment":0},{"security_id":27,"exchange_segment":1}]"#;
    let parsed_distinct = parse_recipe(
        &build_recipe_bytes(false, distinct_seg, &["1m".to_owned()]),
        1,
        FIXTURE_COMMIT,
    )
    .expect("same security_id across distinct segments must be accepted");
    assert_eq!(parsed_distinct.instruments.len(), 2);
}

// ===========================================================================
// 10. [INMEM-1] SpotBarStore::record_day_block unsorted/duplicate fast-path guard
// ===========================================================================

fn bar(ts: u32, close: f64) -> RamBar {
    RamBar {
        bucket_start_ist_secs: ts,
        open: close,
        high: close + 1.0,
        low: close - 1.0,
        close,
        volume: 100,
    }
}

#[test]
fn test_wave32_inmem1_spot_bar_store_record_day_block_unsorted_and_duplicate_permutations() {
    let store = SpotBarStore::new(1); // D1 capacity = 1, H1/M60 = 7, M15 = 26, etc.
    let key = SlotKey {
        feed: Feed::Dhan,
        security_id: 13,
        exchange_segment_code: 0,
    };

    // Case 1: Empty ring receives unsorted + duplicate block on M60 (capacity = 7 for 1 day).
    // If empty-ring fast path ran without checking ascending order, bars would stay unsorted/duplicated
    // and break `bar_at` binary search!
    let unsorted_empty = [
        bar(400, 10.0),
        bar(200, 20.0),
        bar(200, 25.0), // duplicate ts=200 (latest 25.0 must win)
        bar(300, 30.0),
        bar(100, 40.0),
    ];
    let _ = store.record_day_block(key, TfIndex::M60, &unsorted_empty);
    let got = store.latest_n(key, TfIndex::M60, 10);
    let ts_list: Vec<u32> = got.iter().map(|b| b.bucket_start_ist_secs).collect();
    // `latest_n` returns bars newest-first (descending); internal ring is ascending.
    assert_eq!(ts_list, vec![400, 300, 200, 100]);
    assert_eq!(store.bar_at(key, TfIndex::M60, 200).unwrap().close, 25.0);
    for ts in [100, 200, 300, 400] {
        assert!(
            store.bar_at(key, TfIndex::M60, ts).is_some(),
            "binary search bar_at({ts}) must succeed after unsorted empty-ring block"
        );
    }

    // Case 2: Non-empty ring receives unsorted block whose LAST element (50) < front (100),
    // which previously triggered the `all_older_than_front` prepend fast path even though
    // element 0 was 500 > front (100)!
    let trap_block = [bar(500, 50.0), bar(60, 60.0), bar(60, 65.0), bar(50, 55.0)];
    let _ = store.record_day_block(key, TfIndex::M60, &trap_block);
    let got2 = store.latest_n(key, TfIndex::M60, 10);
    let ts_list2: Vec<u32> = got2.iter().map(|b| b.bucket_start_ist_secs).collect();
    assert!(
        ts_list2.windows(2).all(|w| w[0] > w[1]),
        "latest_n must remain strictly descending (internal ring ascending) after trap block: {ts_list2:?}"
    );
    assert_eq!(ts_list2, vec![500, 400, 300, 200, 100, 60, 50]);
    assert_eq!(store.bar_at(key, TfIndex::M60, 60).unwrap().close, 65.0);
    assert_eq!(store.bar_at(key, TfIndex::M60, 500).unwrap().close, 50.0);

    // Case 3: Duplicate-only block on older-than-front still deduplicates and keeps strict order.
    let key2 = SlotKey {
        feed: Feed::Dhan,
        security_id: 99,
        exchange_segment_code: 1,
    };
    let _ = store.record_day_block(key2, TfIndex::M60, &[bar(1_000, 1.0), bar(1_100, 2.0)]);
    let _ = store.record_day_block(key2, TfIndex::M60, &[bar(900, 3.0), bar(900, 4.0)]);
    let got3 = store.latest_n(key2, TfIndex::M60, 10);
    assert_eq!(
        got3.iter()
            .map(|b| (b.bucket_start_ist_secs, b.close))
            .collect::<Vec<_>>(),
        vec![(1_100, 2.0), (1_000, 1.0), (900, 4.0)]
    );

    // Case 4: Over-capacity reversed block on empty ring keeps the 7 newest bars (evicts oldest).
    let key3 = SlotKey {
        feed: Feed::Dhan,
        security_id: 100,
        exchange_segment_code: 1,
    };
    let reversed_10: Vec<RamBar> = (1..=10_u32)
        .rev()
        .map(|i| bar(i * 100, f64::from(i)))
        .collect();
    let _ = store.record_day_block(key3, TfIndex::M60, &reversed_10);
    let got4 = store.latest_n(key3, TfIndex::M60, 20);
    let ts4: Vec<u32> = got4.iter().map(|b| b.bucket_start_ist_secs).collect();
    assert_eq!(ts4, vec![1000, 900, 800, 700, 600, 500, 400]);
    for ts in [400, 500, 600, 700, 800, 900, 1000] {
        assert!(store.bar_at(key3, TfIndex::M60, ts).is_some());
    }
    assert!(store.bar_at(key3, TfIndex::M60, 300).is_none());
}

#[test]
fn test_fill_is_worse_than_model_boundary_equal_and_extremes() {
    use tickvault_trading::brutex_host::engine::Side;
    use tickvault_trading::brutex_host::worst_fill::{MAX_PRICE_PAISE, fill_is_worse_than_model};

    // Equal prices are NOT worse for either side.
    assert!(!fill_is_worse_than_model(Side::Buy, 10_000, 10_000));
    assert!(!fill_is_worse_than_model(Side::Sell, 10_000, 10_000));
    assert!(!fill_is_worse_than_model(Side::Buy, 0, 0));
    assert!(!fill_is_worse_than_model(Side::Sell, 0, 0));

    // Buy: strictly higher actual price is worse; lower is better.
    assert!(fill_is_worse_than_model(Side::Buy, 10_001, 10_000));
    assert!(!fill_is_worse_than_model(Side::Buy, 9_999, 10_000));
    assert!(fill_is_worse_than_model(
        Side::Buy,
        MAX_PRICE_PAISE,
        MAX_PRICE_PAISE - 1
    ));
    assert!(fill_is_worse_than_model(Side::Buy, i64::MAX, i64::MIN));

    // Sell: strictly lower actual price is worse; higher is better.
    assert!(fill_is_worse_than_model(Side::Sell, 9_999, 10_000));
    assert!(!fill_is_worse_than_model(Side::Sell, 10_001, 10_000));
    assert!(fill_is_worse_than_model(
        Side::Sell,
        MAX_PRICE_PAISE - 1,
        MAX_PRICE_PAISE
    ));
    assert!(fill_is_worse_than_model(Side::Sell, i64::MIN, i64::MAX));
}

#[test]
fn test_refused_slots_boundary_zero_and_cap_saturation() {
    use tickvault_trading::in_mem::tick_ram_arena::{
        AppendRefusal, ArenaKey, MAX_TICK_ARENA_SLOTS, TickRamArena, TickSample,
    };

    let sample = TickSample {
        exchange_timestamp: 1_780_000_000,
        last_traded_price: 100.0,
        last_trade_quantity: 1,
        volume: 10,
        open_interest: 0,
        total_buy_quantity: 5,
        total_sell_quantity: 5,
    };

    // Zero capacity refuses as ArenaFull without consuming slots or incrementing refused_slots.
    let mut zero_arena = TickRamArena::with_capacity(0);
    assert_eq!(zero_arena.refused_slots(), 0);
    assert_eq!(
        zero_arena.append((1, ExchangeSegment::NseFno), sample),
        Err(AppendRefusal::ArenaFull)
    );
    assert_eq!(zero_arena.refused_slots(), 0);
    assert_eq!(zero_arena.refused_full(), 1);

    // Fill all MAX_TICK_ARENA_SLOTS distinct keys, then verify the next distinct key
    // trips SlotsExhausted and increments refused_slots while existing keys still append.
    let mut arena = TickRamArena::with_capacity(MAX_TICK_ARENA_SLOTS + 4);
    for id in 0..MAX_TICK_ARENA_SLOTS as u64 {
        assert!(arena.append((id, ExchangeSegment::NseFno), sample).is_ok());
    }
    assert_eq!(arena.refused_slots(), 0);

    let overflow_key: ArenaKey = (MAX_TICK_ARENA_SLOTS as u64 + 1, ExchangeSegment::NseFno);
    assert_eq!(
        arena.append(overflow_key, sample),
        Err(AppendRefusal::SlotsExhausted)
    );
    assert_eq!(
        arena.append(overflow_key, sample),
        Err(AppendRefusal::SlotsExhausted)
    );
    assert_eq!(arena.refused_slots(), 2);

    // Existing slot continues to append cleanly without incrementing refused_slots.
    assert!(arena.append((0, ExchangeSegment::NseFno), sample).is_ok());
    assert_eq!(arena.refused_slots(), 2);
}

#[tokio::test]
async fn test_wave32_oms3_multilot_sublot_fill_conserves_exact_notional_ws_and_verify() {
    // Hostile Review #2 exact counterexample (lot_size = 50):
    //   Update 1: 50 @ 100.0 -> Lot 1 booked at 100.0 (notional 5,000)
    //   Update 2: 80 @ 137.5 (+30 @ 200.0) -> sub-lot carry, no FillEvent
    //   Update 3: 100 @ 150.0 (+20 @ 200.0) -> Lot 2 MUST book at 200.0 (not 162.5!)
    let mut oms = make_dry_oms_for_test();
    let oid = oms
        .place_order(PlaceOrderRequest {
            security_id: 49_081,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 100,
            price: 100.0,
            trigger_price: 0.0,
            lot_size: 50,
            expiry_date: None,
        })
        .await
        .expect("dry place 1");

    let upd = |qty: i64, avg: f64, st: &str| {
        let mut u: OrderUpdate = serde_json::from_str("{}").expect("default OrderUpdate");
        u.order_no = oid.clone();
        u.status = st.to_owned();
        u.traded_qty = qty;
        u.avg_traded_price = avg;
        u.exchange = "NSE".to_owned();
        u.segment = "D".to_owned();
        u
    };

    let f1 = oms
        .handle_order_update(&upd(50, 100.0, "PART_TRADED"))
        .expect("update 1")
        .expect("Lot 1 fill emitted");
    assert_eq!(f1.fill_lots, 1);
    assert!((f1.avg_price - 100.0).abs() < 1e-6, "got {}", f1.avg_price);

    let f2 = oms
        .handle_order_update(&upd(80, 137.5, "PART_TRADED"))
        .expect("update 2");
    assert!(f2.is_none(), "sub-lot carry 50 -> 80 must not emit a lot");

    let f3 = oms
        .handle_order_update(&upd(100, 150.0, "TRADED"))
        .expect("update 3")
        .expect("Lot 2 fill emitted");
    assert_eq!(f3.fill_lots, 1);
    assert!(
        (f3.avg_price - 200.0).abs() < 1e-6,
        "Lot 2 price must be exact 200.0, got {}",
        f3.avg_price
    );

    // Multi-lot non-aligned sequence (0 -> 80@137.5 -> 120@158.333333... -> 150@166.666666...):
    // total booked notional across all 3 emitted lots MUST equal 150 * 166.666666... = 25,000.00!
    let oid2 = oms
        .place_order(PlaceOrderRequest {
            security_id: 49_082,
            exchange_segment: ExchangeSegment::NseFno,
            transaction_type: TransactionType::Buy,
            order_type: OrderType::Limit,
            product_type: ProductType::Intraday,
            validity: OrderValidity::Day,
            quantity: 150,
            price: 100.0,
            trigger_price: 0.0,
            lot_size: 50,
            expiry_date: None,
        })
        .await
        .expect("dry place 2");

    let upd2 = |qty: i64, avg: f64, st: &str| {
        let mut u: OrderUpdate = serde_json::from_str("{}").expect("default OrderUpdate");
        u.order_no = oid2.clone();
        u.status = st.to_owned();
        u.traded_qty = qty;
        u.avg_traded_price = avg;
        u.exchange = "NSE".to_owned();
        u.segment = "D".to_owned();
        u
    };

    let mut total_notional = 0.0_f64;
    let mut total_lots = 0_i32;
    for (qty, avg, st) in [
        (80, 11_000.0 / 80.0, "PART_TRADED"),
        (120, 19_000.0 / 120.0, "PART_TRADED"),
        (150, 25_000.0 / 150.0, "TRADED"),
    ] {
        if let Some(fill) = oms
            .handle_order_update(&upd2(qty, avg, st))
            .expect("multi-lot fill")
        {
            total_lots += fill.fill_lots;
            total_notional += f64::from(fill.fill_lots) * 50.0 * fill.avg_price;
        }
    }
    assert_eq!(total_lots, 3);
    assert!(
        (total_notional - 25_000.0).abs() < 1e-4,
        "total booked notional across carried sub-lots must conserve 25,000.0, got {total_notional}"
    );
}
