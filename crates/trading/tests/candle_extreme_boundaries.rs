//! Wave-29 extreme boundary tests for candle aggregation (`AggregatorCell` and
//! `MultiTfAggregator`).
//!
//! Clears financial boundary gaps for:
//! - `aggregator_cell.rs`: `tick_price_is_sane`, `last_sealed_snapshot`,
//!   `consume_tick_with_prices`, `force_seal`, `catch_up_seal`
//! - `multi_tf_aggregator.rs`: `untraded_proof_holds`, `slot_capacity`,
//!   `slots_exhausted_total`, `clear_slots_for_new_day`, `catch_up_seal_slots`,
//!   `set_catch_up_margin_secs`

use tickvault_common::constants::{
    EXCHANGE_SEGMENT_IDX_I, EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_EQ,
    EXCHANGE_SEGMENT_NSE_FNO, MAX_PLAUSIBLE_LTP,
};
use tickvault_common::feed::Feed;
use tickvault_common::tick_types::ParsedTick;
use tickvault_trading::candles::aggregator_cell::{
    AggregatorCell, ConsumeOutcome, FeedStrategy, TickPrices, tick_price_is_sane,
};
use tickvault_trading::candles::multi_tf_aggregator::{
    AGGREGATOR_MAX_SLOTS, MultiTfAggregator, UNTRADED_PROOF_MAX_AGE_SECS,
    UNTRADED_PROOF_MAX_SKEW_SECS, untraded_proof_holds,
};
use tickvault_trading::candles::tf_index::TfIndex;

/// Arbitrary IST trading day cleanly inside `[MIN_PLAUSIBLE_EXCHANGE_TS_SECS, MAX_PLAUSIBLE_EXCHANGE_TS_SECS]`.
const DAY: u32 = 20_000 * 86_400;
/// 09:15:00 IST in seconds-of-day.
const OPEN_SECS: u32 = 33_300;
/// 09:15:00 IST on `DAY`.
const OPEN: u32 = DAY + OPEN_SECS;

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

#[test]
fn test_tick_price_is_sane_boundary_zero_nan_subnormal_and_max_ltp() {
    for bad in [
        0.0_f32,
        -0.0_f32,
        -1.0_f32,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::from_bits(1),
        f32::MIN_POSITIVE,
        f32::from_bits(MAX_PLAUSIBLE_LTP.to_bits() + 1),
        f32::MAX,
    ] {
        assert!(
            !tick_price_is_sane(&make_tick(1, EXCHANGE_SEGMENT_IDX_I, OPEN, bad, 1)),
            "price {bad:?} must be rejected by tick_price_is_sane"
        );
    }

    for good in [0.05_f32, 1.0, 25_000.0, MAX_PLAUSIBLE_LTP] {
        assert!(
            tick_price_is_sane(&make_tick(1, EXCHANGE_SEGMENT_IDX_I, OPEN, good, 1)),
            "price {good:?} must be accepted by tick_price_is_sane"
        );
    }
}

#[test]
fn test_last_sealed_snapshot_boundary_empty_sealed_and_force_cleared() {
    let mut cell = AggregatorCell::empty();
    assert!(cell.last_sealed_snapshot(TfIndex::M1).is_none());

    // Open minute 0, then roll into minute 1 to populate last_sealed.
    let t0 = make_tick(1, EXCHANGE_SEGMENT_IDX_I, OPEN, 100.0, 10);
    let _ = cell.consume_tick_with_prices(
        TfIndex::M1,
        &t0,
        TickPrices::from_tick(&t0),
        0,
        FeedStrategy::REFOLD,
        10,
    );
    assert!(cell.last_sealed_snapshot(TfIndex::M1).is_none());

    let t1 = make_tick(1, EXCHANGE_SEGMENT_IDX_I, OPEN + 60, 105.0, 20);
    let _ = cell.consume_tick_with_prices(
        TfIndex::M1,
        &t1,
        TickPrices::from_tick(&t1),
        10,
        FeedStrategy::REFOLD,
        20,
    );
    let snap = cell
        .last_sealed_snapshot(TfIndex::M1)
        .expect("boundary roll must populate last_sealed_snapshot");
    assert_eq!(snap.bucket_start_ist_secs, OPEN);
    assert!((snap.close - 100.0).abs() < 1e-6);

    // Day-boundary force_seal clears last_sealed so yesterday cannot be amended.
    let _ = cell.force_seal(TfIndex::M1);
    assert!(cell.last_sealed_snapshot(TfIndex::M1).is_none());
}

#[test]
fn test_consume_tick_with_prices_boundary_open_seal_and_late_refold() {
    let mut cell = AggregatorCell::empty();

    // First tick opens M1 bucket.
    let t0 = make_tick(1, EXCHANGE_SEGMENT_IDX_I, OPEN, 100.0, 5);
    let o0 = cell.consume_tick_with_prices(
        TfIndex::M1,
        &t0,
        TickPrices::from_tick(&t0),
        0,
        FeedStrategy::REFOLD,
        5,
    );
    assert!(matches!(o0, ConsumeOutcome::Updated));

    // Tick at exact next bucket start (OPEN + 60) seals OPEN bucket.
    let t1 = make_tick(1, EXCHANGE_SEGMENT_IDX_I, OPEN + 60, 102.0, 15);
    let o1 = cell.consume_tick_with_prices(
        TfIndex::M1,
        &t1,
        TickPrices::from_tick(&t1),
        5,
        FeedStrategy::REFOLD,
        15,
    );
    match o1 {
        ConsumeOutcome::Sealed { sealed_state } => {
            assert_eq!(sealed_state.bucket_start_ist_secs, OPEN);
            assert!((sealed_state.open - 100.0).abs() < 1e-6);
            assert!((sealed_state.close - 100.0).abs() < 1e-6);
        }
        other => panic!("expected Sealed on bucket roll, got {other:?}"),
    }

    // 1-bucket-late tick under REFOLD amends H/L/C of just-sealed bucket.
    let late = make_tick(1, EXCHANGE_SEGMENT_IDX_I, OPEN + 59, 108.0, 15);
    let o_late = cell.consume_tick_with_prices(
        TfIndex::M1,
        &late,
        TickPrices::from_tick(&late),
        5,
        FeedStrategy::REFOLD,
        15,
    );
    assert!(
        !matches!(o_late, ConsumeOutcome::Updated),
        "1-bucket-late tick under REFOLD must not fold into current bucket"
    );
}

#[test]
fn test_force_seal_boundary_empty_open_and_clears_last_sealed() {
    let mut cell = AggregatorCell::empty();
    // Uninitialised slot returns None.
    assert!(cell.force_seal(TfIndex::M1).is_none());

    // Open a bucket, then force_seal drains and returns it; second call returns None.
    let t0 = make_tick(1, EXCHANGE_SEGMENT_IDX_I, OPEN, 250.0, 10);
    let _ = cell.consume_tick_with_prices(
        TfIndex::M1,
        &t0,
        TickPrices::from_tick(&t0),
        0,
        FeedStrategy::REFOLD,
        10,
    );
    let sealed = cell
        .force_seal(TfIndex::M1)
        .expect("open bucket must be returned by force_seal");
    assert_eq!(sealed.bucket_start_ist_secs, OPEN);
    assert!((sealed.close - 250.0).abs() < 1e-6);
    assert!(cell.force_seal(TfIndex::M1).is_none());
    assert!(cell.last_sealed_snapshot(TfIndex::M1).is_none());
}

#[test]
fn test_catch_up_seal_boundary_empty_before_exact_and_u32_max() {
    let mut cell = AggregatorCell::empty();
    // Empty slot never seals even at u32::MAX.
    assert!(cell.catch_up_seal(TfIndex::M1, 0).is_none());
    assert!(cell.catch_up_seal(TfIndex::M1, u32::MAX).is_none());

    let t0 = make_tick(1, EXCHANGE_SEGMENT_IDX_I, OPEN, 300.0, 10);
    let _ = cell.consume_tick_with_prices(
        TfIndex::M1,
        &t0,
        TickPrices::from_tick(&t0),
        0,
        FeedStrategy::REFOLD,
        10,
    );
    // One second before bucket end (OPEN + 59) must NOT seal.
    assert!(cell.catch_up_seal(TfIndex::M1, OPEN + 59).is_none());
    // Exact bucket end (OPEN + 60) seals cleanly.
    let sealed = cell
        .catch_up_seal(TfIndex::M1, OPEN + 60)
        .expect("exact bucket end cutoff must seal");
    assert_eq!(sealed.bucket_start_ist_secs, OPEN);
    // Already drained: subsequent u32::MAX call returns None.
    assert!(cell.catch_up_seal(TfIndex::M1, u32::MAX).is_none());
}

#[test]
fn test_untraded_proof_holds_boundary_zero_skew_age_and_segments() {
    // proof == 0 or cross-day proof never holds.
    assert!(!untraded_proof_holds(0, OPEN, EXCHANGE_SEGMENT_NSE_FNO));
    assert!(!untraded_proof_holds(
        OPEN - 86_400,
        OPEN,
        EXCHANGE_SEGMENT_NSE_FNO
    ));

    // Trade slightly before proof: inclusive skew boundary UNTRADED_PROOF_MAX_SKEW_SECS.
    let proof = OPEN + 10;
    assert!(untraded_proof_holds(
        proof,
        proof - UNTRADED_PROOF_MAX_SKEW_SECS,
        EXCHANGE_SEGMENT_NSE_FNO
    ));
    assert!(!untraded_proof_holds(
        proof,
        proof - UNTRADED_PROOF_MAX_SKEW_SECS - 1,
        EXCHANGE_SEGMENT_NSE_FNO
    ));

    // Trade after proof: inclusive age boundary UNTRADED_PROOF_MAX_AGE_SECS.
    assert!(untraded_proof_holds(
        proof,
        proof + UNTRADED_PROOF_MAX_AGE_SECS,
        EXCHANGE_SEGMENT_NSE_FNO
    ));
    assert!(!untraded_proof_holds(
        proof,
        proof + UNTRADED_PROOF_MAX_AGE_SECS + 1,
        EXCHANGE_SEGMENT_NSE_FNO
    ));

    // Pre-open proof (09:05 IST) extends to 09:15 open for NSE_FNO, but NOT
    // for MCX_COMM (which opens at 09:00) or pre-match NSE_EQ.
    let pre_open_proof = DAY + 32_700; // 09:05:00 IST
    assert!(untraded_proof_holds(
        pre_open_proof,
        OPEN + 30,
        EXCHANGE_SEGMENT_NSE_FNO
    ));
    assert!(!untraded_proof_holds(
        pre_open_proof,
        OPEN + 30,
        EXCHANGE_SEGMENT_MCX_COMM
    ));
    assert!(!untraded_proof_holds(
        pre_open_proof,
        OPEN + 30,
        EXCHANGE_SEGMENT_NSE_EQ
    ));
}

#[test]
fn test_slot_capacity_boundary_zero_and_clamped_max_slots() {
    let empty = MultiTfAggregator::with_capacity(FeedStrategy::DEFAULT, 0);
    assert_eq!(empty.slot_capacity(), 0);

    let clamped = MultiTfAggregator::with_capacity(FeedStrategy::DEFAULT, usize::MAX);
    assert!(
        clamped.slot_capacity() >= AGGREGATOR_MAX_SLOTS,
        "with_capacity(usize::MAX) must clamp to AGGREGATOR_MAX_SLOTS, got {}",
        clamped.slot_capacity()
    );
}

#[test]
fn test_slots_exhausted_total_boundary_zero_on_fresh_aggregator() {
    let agg = MultiTfAggregator::with_capacity(FeedStrategy::DEFAULT, 4);
    assert_eq!(agg.slots_exhausted_total(), 0);
}

#[test]
fn test_clear_slots_for_new_day_boundary_empty_and_populated() {
    let mut agg = MultiTfAggregator::with_capacity(FeedStrategy::DEFAULT, 4);
    // Clearing an empty aggregator is an idempotent no-op.
    agg.clear_slots_for_new_day();
    assert!(agg.is_empty());

    let t = make_tick(13, EXCHANGE_SEGMENT_IDX_I, OPEN, 24_000.0, 1);
    let _ = agg.consume_tick(Feed::Dhan, &t, None, |_, _, _, _, _| {});
    assert_eq!(agg.len(), 1);

    agg.clear_slots_for_new_day();
    assert_eq!(agg.len(), 0);
    assert!(agg.is_empty());
}

#[test]
fn test_catch_up_seal_slots_boundary_empty_out_of_range_and_chunked() {
    let mut agg = MultiTfAggregator::with_capacity(FeedStrategy::DEFAULT, 4);
    // Empty table: any offset / max_slots returns (0, 0).
    assert_eq!(
        agg.catch_up_seal_slots(OPEN + 120, 0, 0, |_, _, _, _, _| {}),
        (0, 0)
    );
    assert_eq!(
        agg.catch_up_seal_slots(OPEN + 120, usize::MAX, usize::MAX, |_, _, _, _, _| {}),
        (0, 0)
    );

    // Populate 2 slots at OPEN; advance cutoff past M1 end (OPEN + 60).
    let t1 = make_tick(13, EXCHANGE_SEGMENT_IDX_I, OPEN, 100.0, 1);
    let t2 = make_tick(25, EXCHANGE_SEGMENT_IDX_I, OPEN, 200.0, 1);
    let _ = agg.consume_tick(Feed::Dhan, &t1, None, |_, _, _, _, _| {});
    let _ = agg.consume_tick(Feed::Dhan, &t2, None, |_, _, _, _, _| {});

    // Zero max_slots scans nothing and emits nothing.
    let mut sealed_count = 0usize;
    let (emitted0, next0) = agg.catch_up_seal_slots(OPEN + 60, 0, 0, |_, _, _, _, _| {
        sealed_count += 1;
    });
    assert_eq!((emitted0, next0, sealed_count), (0, 0, 0));

    // Chunked sweep: 1 slot at a time across both slots.
    let (emitted1, next1) = agg.catch_up_seal_slots(OPEN + 60, 0, 1, |_, _, _, _, _| {
        sealed_count += 1;
    });
    assert!(emitted1 >= 1 && next1 == 1);
    let (emitted2, next2) = agg.catch_up_seal_slots(OPEN + 60, next1, 1, |_, _, _, _, _| {
        sealed_count += 1;
    });
    assert!(emitted2 >= 1 && next2 == 2);
    assert_eq!(sealed_count, emitted1 + emitted2);

    // Start past len is a safe no-op returning (0, len).
    assert_eq!(
        agg.catch_up_seal_slots(u32::MAX, usize::MAX, 10, |_, _, _, _, _| {}),
        (0, 2)
    );
}

#[test]
fn test_set_catch_up_margin_secs_boundary_zero_and_u32_max() {
    let mut agg = MultiTfAggregator::with_capacity(FeedStrategy::DEFAULT, 2);
    agg.set_catch_up_margin_secs(0);
    agg.set_catch_up_margin_secs(u32::MAX);
    // Aggregator still folds cleanly after extreme catch-up margin values.
    let t = make_tick(13, EXCHANGE_SEGMENT_IDX_I, OPEN, 100.0, 1);
    let stats = agg.consume_tick(Feed::Dhan, &t, None, |_, _, _, _, _| {});
    assert!(stats.folded());
}
