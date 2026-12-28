//! Out-of-band timestamp, Muhurat open override, and Wave 47 Choice B MCX
//! aggregation tests extracted from `multi_tf_aggregator.rs` so it stays
//! below its `source_size_ratchet_guard` pin (same pattern as
//! `multi_tf_aggregator_day_gate_tests.rs`).

use super::tests::{CANDLE_OPEN, SEG_IDX, tick};
use super::*;

/// The whole point: a real price with an unusable trade time must still
/// reach the writer. `folded()` false means "not in a candle"; the drain
/// reads `out_of_band_timestamp` to know the ROW is still safe to write.
#[test]
fn an_out_of_band_stamp_with_a_receipt_is_candle_only_not_a_hard_refusal() {
    let mut agg = MultiTfAggregator::with_capacity(FeedStrategy::REFOLD, 4);

    // Below the 2020 floor, but a real price and a real receipt.
    let mut t = tick(13, SEG_IDX, 1_000_000_000, 100.0, 10);
    t.received_at_nanos = (i64::from(CANDLE_OPEN) - 19_800) * 1_000_000_000;

    let stats = agg.consume_tick(Feed::Dhan, &t, None, ignore_seal);

    assert!(
        stats.out_of_band_timestamp,
        "an out-of-band stamp WITH a receipt must be the candle-only class"
    );
    assert!(
        !stats.refused_timestamp,
        "it must NOT be the hard refusal — that is what threw the row away"
    );
    assert!(
        !stats.folded(),
        "it is still not folded: an out-of-band second cannot be bucketed"
    );
}

/// The other half, and the reason the split is on the receipt rather than
/// on the timestamp alone: with NO receipt there is no safe stamp, so the
/// writer would put the row in a 1970 or year-2106 partition that
/// retention and archival can never reach. That stays a hard refusal.
#[test]
fn an_out_of_band_stamp_without_a_receipt_stays_a_hard_refusal() {
    let mut agg = MultiTfAggregator::with_capacity(FeedStrategy::REFOLD, 4);

    let t = tick(13, SEG_IDX, 1_000_000_000, 100.0, 10);
    assert_eq!(t.received_at_nanos, 0, "fixture models the WAL-replay path");

    let stats = agg.consume_tick(Feed::Dhan, &t, None, ignore_seal);

    assert!(
        stats.refused_timestamp,
        "no receipt means no safe stamp — the row must NOT be written"
    );
    assert!(!stats.out_of_band_timestamp);
}

/// Non-vacuity. A normal in-band tick must be unaffected by either arm —
/// without this the two tests above would pass on a fold that refused
/// everything.
#[test]
fn an_in_band_stamp_is_untouched_by_the_split() {
    let mut agg = MultiTfAggregator::with_capacity(FeedStrategy::REFOLD, 4);

    let mut t = tick(13, SEG_IDX, CANDLE_OPEN + 960, 100.0, 10);
    t.received_at_nanos = (i64::from(CANDLE_OPEN) + 962 - 19_800) * 1_000_000_000;

    let stats = agg.consume_tick(Feed::Dhan, &t, None, ignore_seal);

    assert!(!stats.out_of_band_timestamp);
    assert!(!stats.refused_timestamp);
    assert!(stats.folded(), "an ordinary tick must still fold");
}

#[test]
fn last_ltp_is_none_before_any_accepted_tick_and_some_after() {
    // The two states a caller must be able to tell apart. `0.0` is a LIVE
    // sentinel on this feed -- Ticker-mode packets and pre-open instruments
    // both carry it -- so "no price yet" cannot be signalled as a zero.
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    assert_eq!(
        agg.last_ltp(Feed::Dhan, 77, 2),
        None,
        "an instrument with no slot has no price"
    );

    let t = tick(77, 2, CANDLE_OPEN + 960, 101.25, 500);
    let _ = agg.consume_tick(Feed::Dhan, &t, None, ignore_seal);

    let got = agg
        .last_ltp(Feed::Dhan, 77, 2)
        .expect("an accepted tick leaves a price");
    assert!(
        (got - 101.25).abs() < 1e-6,
        "expected the accepted price, got {got}"
    );
}

#[test]
fn last_ltp_keys_on_the_composite_so_a_segment_collision_cannot_answer() {
    // I-P1-11: Dhan reuses the same numeric id across segments. Keyed on the
    // bare id, an index would answer with a same-numbered option's price.
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let t = tick(27, 2, CANDLE_OPEN + 960, 55.5, 100);
    let _ = agg.consume_tick(Feed::Dhan, &t, None, ignore_seal);
    assert!(agg.last_ltp(Feed::Dhan, 27, 2).is_some());
    assert_eq!(
        agg.last_ltp(Feed::Dhan, 27, 0),
        None,
        "id 27 on IDX_I is a DIFFERENT instrument"
    );
}

#[test]
fn consume_tick_price_is_corrupt_exact_boundaries() {
    let mut agg = MultiTfAggregator::with_capacity(FeedStrategy::REFOLD, 4);
    let receipt = (i64::from(CANDLE_OPEN) + 962 - 19_800) * 1_000_000_000;

    let mut at_max = tick(13, SEG_IDX, 0, MAX_PLAUSIBLE_LTP, 0);
    at_max.received_at_nanos = receipt;
    let s_max = agg.consume_tick(Feed::Dhan, &at_max, None, ignore_seal);
    assert!(
        !s_max.refused_price && s_max.untraded_timestamp,
        "exact MAX_PLAUSIBLE_LTP must be accepted as untraded, not refused"
    );

    let mut above_max = tick(13, SEG_IDX, 0, MAX_PLAUSIBLE_LTP * 2.0, 0);
    above_max.received_at_nanos = receipt;
    let s_above = agg.consume_tick(Feed::Dhan, &above_max, None, ignore_seal);
    assert!(
        s_above.refused_price && !s_above.untraded_timestamp,
        "price strictly above MAX_PLAUSIBLE_LTP must be refused"
    );

    let mut at_zero = tick(13, SEG_IDX, 0, 0.0, 0);
    at_zero.received_at_nanos = receipt;
    let s_zero = agg.consume_tick(Feed::Dhan, &at_zero, None, ignore_seal);
    assert!(
        !s_zero.refused_price && s_zero.untraded_timestamp,
        "zero price on ts=0 tick must be accepted as untraded"
    );

    let mut below_zero = tick(13, SEG_IDX, 0, -0.01, 0);
    below_zero.received_at_nanos = receipt;
    let s_neg = agg.consume_tick(Feed::Dhan, &below_zero, None, ignore_seal);
    assert!(
        s_neg.refused_price && !s_neg.untraded_timestamp,
        "negative price on ts=0 tick must be refused"
    );
}

#[test]
fn test_wave27_muhurat_effective_candle_session_open_override() {
    // Regular trading day: returns CANDLE_SESSION_OPEN_SECS_OF_DAY_IST (09:15 IST).
    assert_eq!(
        effective_candle_session_open_secs_with(CANDLE_OPEN + 60, None, None, false),
        CANDLE_SESSION_OPEN_SECS_OF_DAY_IST
    );
    // Holiday with afternoon Muhurat window (13:45-14:45 IST) -> own_session_start overrides 09:15.
    let afternoon_start = 13 * 3600 + 45 * 60;
    assert_eq!(
        effective_candle_session_open_secs_with(
            CANDLE_OPEN + 60,
            Some(afternoon_start),
            Some(afternoon_start),
            false,
        ),
        afternoon_start
    );
    // Trading day that ALSO has an evening Muhurat session (own_session_start = None):
    // morning session keeps 09:15 (mid-session suppression active); evening uses 18:00.
    let evening_start = tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST;
    let evening_ts = (CANDLE_OPEN / SECS_PER_DAY) * SECS_PER_DAY + evening_start;
    assert_eq!(
        effective_candle_session_open_secs_with(CANDLE_OPEN + 60, None, Some(evening_start), false,),
        CANDLE_SESSION_OPEN_SECS_OF_DAY_IST
    );
    assert_eq!(
        effective_candle_session_open_secs_with(evening_ts, None, Some(evening_start), false),
        evening_start
    );
    // Legacy evening Muhurat flag overrides evening timestamps without altering morning boots.
    assert_eq!(
        effective_candle_session_open_secs_with(evening_ts, None, None, true),
        evening_start
    );
    assert_eq!(
        effective_candle_session_open_secs_with(CANDLE_OPEN + 60, None, None, true),
        CANDLE_SESSION_OPEN_SECS_OF_DAY_IST
    );
}

#[test]
fn test_seed_watermark_at_least_is_monotonic_and_refuses_prior_trading_day() {
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    assert_eq!(agg.watermark_secs(), 0);

    // Seeding raises watermark monotonically.
    agg.seed_watermark_at_least(CANDLE_OPEN + 120);
    assert_eq!(agg.watermark_secs(), CANDLE_OPEN + 120);

    // Lower seed must NOT regress the watermark.
    agg.seed_watermark_at_least(CANDLE_OPEN);
    assert_eq!(agg.watermark_secs(), CANDLE_OPEN + 120);

    // Higher seed advances the watermark.
    agg.seed_watermark_at_least(CANDLE_OPEN + 600);
    assert_eq!(agg.watermark_secs(), CANDLE_OPEN + 600);

    // A tick from the previous IST day is refused as stale_trading_day.
    let prev_day_ts = CANDLE_OPEN - SECS_PER_DAY;
    let stale_tick = tick(13, SEG_IDX, prev_day_ts, 100.0, 10);
    let stats = agg.consume_tick(Feed::Dhan, &stale_tick, None, ignore_seal);
    assert!(
        stats.stale_trading_day,
        "seeded watermark must refuse prior-day ticks as stale_trading_day"
    );
}

fn wave47_ist_day_base(year: i32, month: u32, day: u32) -> u32 {
    let ts = chrono::NaiveDate::from_ymd_opt(year, month, day)
        .expect("valid date")
        .and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc()
        .timestamp();
    u32::try_from(ts).expect("ist day fits u32")
}

#[test]
fn test_wave47_mcx_0900_bar_and_nse_0915_isolation() {
    let day = wave47_ist_day_base(2026, 6, 15);
    let mcx_open = day + MCX_CANDLE_SESSION_OPEN_SECS_OF_DAY_IST; // 09:00:00 IST
    let nse_open = day + CANDLE_SESSION_OPEN_SECS_OF_DAY_IST; // 09:15:00 IST
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);

    // Pre-open 08:59:59 is refused for MCX.
    let pre = tick(
        400_001,
        EXCHANGE_SEGMENT_MCX_COMM,
        mcx_open - 1,
        75_000.0,
        1,
    );
    assert!(
        agg.consume_tick(Feed::Dhan, &pre, None, ignore_seal)
            .out_of_session
    );

    // 09:00:00 is refused for NSE (09:15 open untouched), accepted for MCX.
    let nse_early = tick(2_885, EXCHANGE_SEGMENT_NSE_EQ, mcx_open, 2_500.0, 10);
    assert!(
        agg.consume_tick(Feed::Dhan, &nse_early, None, ignore_seal)
            .out_of_session,
        "NSE must still reject 09:00:00 IST"
    );

    let mcx_0900 = tick(400_001, EXCHANGE_SEGMENT_MCX_COMM, mcx_open, 75_010.0, 10);
    assert!(
        !agg.consume_tick(Feed::Dhan, &mcx_0900, None, ignore_seal)
            .out_of_session,
        "MCX must fold 09:00:00 IST"
    );
    assert_eq!(
        agg.snapshot(Feed::Dhan, 400_001, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::M1)
            .expect("mcx m1 open")
            .bucket_start_ist_secs,
        mcx_open
    );
    assert_eq!(
        agg.snapshot(Feed::Dhan, 400_001, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::M60)
            .expect("mcx m60 open")
            .bucket_start_ist_secs,
        mcx_open
    );

    // 09:01:00 seals the 09:00 M1 bar; 10:00:00 seals the 09:00 M60 bar.
    let mut sealed = Vec::new();
    let mcx_0901 = tick(
        400_001,
        EXCHANGE_SEGMENT_MCX_COMM,
        mcx_open + 60,
        75_020.0,
        20,
    );
    let _ = agg.consume_tick(Feed::Dhan, &mcx_0901, None, |_, _, _, tf, st| {
        sealed.push((tf, st.bucket_start_ist_secs));
    });
    assert!(
        sealed
            .iter()
            .any(|&(tf, start)| tf == TfIndex::M1 && start == mcx_open),
        "MCX 09:00 M1 bar must seal at 09:01"
    );

    let nse_0915 = tick(2_885, EXCHANGE_SEGMENT_NSE_EQ, nse_open, 2_510.0, 50);
    assert!(
        !agg.consume_tick(Feed::Dhan, &nse_0915, None, ignore_seal)
            .out_of_session
    );
    assert_eq!(
        agg.snapshot(Feed::Dhan, 2_885, EXCHANGE_SEGMENT_NSE_EQ, TfIndex::M60)
            .expect("nse m60 open")
            .bucket_start_ist_secs,
        nse_open,
        "NSE M60 must stay anchored at 09:15 IST"
    );

    sealed.clear();
    let mcx_1000 = tick(
        400_001,
        EXCHANGE_SEGMENT_MCX_COMM,
        mcx_open + 3_600,
        75_050.0,
        40,
    );
    let _ = agg.consume_tick(Feed::Dhan, &mcx_1000, None, |_, _, _, tf, st| {
        sealed.push((tf, st.bucket_start_ist_secs));
    });
    assert!(
        sealed
            .iter()
            .any(|&(tf, start)| tf == TfIndex::M60 && start == mcx_open),
        "MCX 09:00 M60 bar must seal at 10:00"
    );
}

#[test]
fn test_wave47_mcx_1530_continuity_and_nse_close_isolation() {
    let day = wave47_ist_day_base(2026, 6, 15);
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let t_1500 = day + 15 * 3_600;
    let t_1529 = day + 15 * 3_600 + 29 * 60;
    let t_1530 = day + 15 * 3_600 + 30 * 60;
    let t_1545 = day + MARKET_CLOSE_SECS_OF_DAY_IST; // 15:45:00 IST
    let t_1600 = day + 16 * 3_600;

    // MCX folds continuously through 15:00 -> 15:29 -> 15:30 -> 15:45 -> 16:00.
    for (ts, price, vol) in [
        (t_1529 + 30, 6_500.0, 100),
        (t_1530 + 5, 6_510.0, 150),
        (t_1545, 6_520.0, 200),
    ] {
        let t = tick(400_002, EXCHANGE_SEGMENT_MCX_COMM, ts, price, vol);
        assert!(
            !agg.consume_tick(Feed::Dhan, &t, None, ignore_seal)
                .out_of_session,
            "MCX must remain open across {ts}"
        );
    }
    assert_eq!(
        agg.snapshot(Feed::Dhan, 400_002, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::M60)
            .expect("mcx m60 open")
            .bucket_start_ist_secs,
        t_1500,
        "MCX 15:00 M60 bar must stay open across 15:30 and 15:45"
    );

    let mut sealed = Vec::new();
    let mcx_1600 = tick(400_002, EXCHANGE_SEGMENT_MCX_COMM, t_1600, 6_530.0, 250);
    let _ = agg.consume_tick(Feed::Dhan, &mcx_1600, None, |_, _, _, tf, st| {
        sealed.push((tf, st.bucket_start_ist_secs));
    });
    assert!(
        sealed
            .iter()
            .any(|&(tf, start)| tf == TfIndex::M60 && start == t_1500),
        "MCX 15:00 M60 bar must seal cleanly at 16:00"
    );

    // NSE still stops at 15:45:00 IST (15:44:59 admitted, 15:45:00 refused).
    let mut nse_agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let nse_ok = tick(2_885, EXCHANGE_SEGMENT_NSE_EQ, t_1545 - 1, 2_500.0, 10);
    let nse_closed = tick(2_885, EXCHANGE_SEGMENT_NSE_EQ, t_1545, 2_500.0, 10);
    assert!(
        !nse_agg
            .consume_tick(Feed::Dhan, &nse_ok, None, ignore_seal)
            .out_of_session
    );
    assert!(
        nse_agg
            .consume_tick(Feed::Dhan, &nse_closed, None, ignore_seal)
            .out_of_session,
        "NSE must still close at 15:45:00 IST"
    );
}

#[test]
fn test_wave47_mcx_2330_summer_close() {
    use tickvault_common::constants::{
        MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
    };
    let day = wave47_ist_day_base(2026, 6, 15); // US DST summer -> 23:30 IST
    let close = day + MCX_CLOSE_SUMMER_SECS_OF_DAY_IST;
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);

    let last_ok = tick(400_003, EXCHANGE_SEGMENT_MCX_COMM, close - 1, 80_100.0, 500);
    assert!(
        !agg.consume_tick(Feed::Dhan, &last_ok, None, ignore_seal)
            .out_of_session,
        "MCX summer 23:29:59 IST must fold"
    );
    assert_eq!(
        agg.snapshot(Feed::Dhan, 400_003, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::M1)
            .expect("23:29 m1 open")
            .bucket_start_ist_secs,
        close - 60
    );

    let at_close = tick(400_003, EXCHANGE_SEGMENT_MCX_COMM, close, 80_110.0, 510);
    assert!(
        agg.consume_tick(Feed::Dhan, &at_close, None, ignore_seal)
            .out_of_session,
        "MCX summer 23:30:00 IST must be refused as out_of_session"
    );
    let winter_tail = tick(
        400_003,
        EXCHANGE_SEGMENT_MCX_COMM,
        day + MCX_CLOSE_WINTER_SECS_OF_DAY_IST - 1,
        80_120.0,
        520,
    );
    assert!(
        agg.consume_tick(Feed::Dhan, &winter_tail, None, ignore_seal)
            .out_of_session,
        "MCX summer 23:54:59 IST must be refused as out_of_session"
    );
}

#[test]
fn test_wave47_mcx_2355_winter_close() {
    use tickvault_common::constants::{
        MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
    };
    let day = wave47_ist_day_base(2026, 12, 15); // US DST winter -> 23:55 IST
    let summer_close = day + MCX_CLOSE_SUMMER_SECS_OF_DAY_IST;
    let winter_close = day + MCX_CLOSE_WINTER_SECS_OF_DAY_IST;
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);

    let t_2329 = tick(
        400_004,
        EXCHANGE_SEGMENT_MCX_COMM,
        summer_close - 1,
        90_000.0,
        600,
    );
    assert!(
        !agg.consume_tick(Feed::Dhan, &t_2329, None, ignore_seal)
            .out_of_session
    );

    let mut sealed = Vec::new();
    let t_2330 = tick(
        400_004,
        EXCHANGE_SEGMENT_MCX_COMM,
        summer_close,
        90_010.0,
        620,
    );
    let stats_2330 = agg.consume_tick(Feed::Dhan, &t_2330, None, |_, _, _, tf, st| {
        sealed.push((tf, st.bucket_start_ist_secs));
    });
    assert!(
        !stats_2330.out_of_session,
        "MCX winter 23:30:00 IST must still fold"
    );
    assert!(
        sealed
            .iter()
            .any(|&(tf, start)| tf == TfIndex::M1 && start == summer_close - 60),
        "MCX winter 23:30:00 must seal the 23:29 M1 bar"
    );

    let last_ok = tick(
        400_004,
        EXCHANGE_SEGMENT_MCX_COMM,
        winter_close - 1,
        90_050.0,
        650,
    );
    assert!(
        !agg.consume_tick(Feed::Dhan, &last_ok, None, ignore_seal)
            .out_of_session,
        "MCX winter 23:54:59 IST must fold"
    );
    assert_eq!(
        agg.snapshot(Feed::Dhan, 400_004, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::M1)
            .expect("23:54 m1 open")
            .bucket_start_ist_secs,
        winter_close - 60
    );

    let at_close = tick(
        400_004,
        EXCHANGE_SEGMENT_MCX_COMM,
        winter_close,
        90_060.0,
        660,
    );
    assert!(
        agg.consume_tick(Feed::Dhan, &at_close, None, ignore_seal)
            .out_of_session,
        "MCX winter 23:55:00 IST must be refused as out_of_session"
    );
}

#[test]
fn test_catch_up_seal_slots_for_segments() {
    let day = wave47_ist_day_base(2026, 12, 15);
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let nse_ts = day + 15 * 3_600 + 29 * 60 + 30;
    let bse_ts = day + 15 * 3_600 + 29 * 60 + 30;
    let mcx_ts = day + 16 * 3_600 + 40 * 60 + 10;

    let nse = tick(500_001, EXCHANGE_SEGMENT_NSE_FNO, nse_ts, 24_500.0, 100);
    let bse = tick(500_002, EXCHANGE_SEGMENT_BSE_FNO, bse_ts, 80_500.0, 200);
    let mcx = tick(500_003, EXCHANGE_SEGMENT_MCX_COMM, mcx_ts, 75_100.0, 300);
    assert!(
        agg.consume_tick(Feed::Dhan, &nse, None, ignore_seal)
            .folded()
    );
    assert!(
        agg.consume_tick(Feed::Dhan, &bse, None, ignore_seal)
            .folded()
    );
    assert!(
        agg.consume_tick(Feed::Dhan, &mcx, None, ignore_seal)
            .folded()
    );

    // 16:45 NSE/BSE catch-up with cutoff_mcx = 0 seals NSE/BSE and SPARES live MCX.
    let cutoff_1645 = day + 16 * 3_600 + 45 * 60;
    let mut sealed_segs = Vec::new();
    let (emitted, next) =
        agg.catch_up_seal_slots_for_segments(cutoff_1645, 0, 0, usize::MAX, |_, _, seg, _, _| {
            sealed_segs.push(seg);
        });
    assert_eq!(next, agg.len());
    assert!(emitted > 0);
    assert!(sealed_segs.contains(&EXCHANGE_SEGMENT_NSE_FNO));
    assert!(sealed_segs.contains(&EXCHANGE_SEGMENT_BSE_FNO));
    assert!(
        !sealed_segs.contains(&EXCHANGE_SEGMENT_MCX_COMM),
        "cutoff_mcx = 0 must spare all live MCX slots"
    );
    assert!(
        agg.snapshot(Feed::Dhan, 500_003, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::M1)
            .is_some(),
        "MCX M1 bar must remain open after 16:45 NSE/BSE catch-up"
    );
    assert!(
        agg.snapshot(Feed::Dhan, 500_003, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::M60)
            .is_some(),
        "MCX M60 bar must remain open after 16:45 NSE/BSE catch-up"
    );

    // Post-MCX catch-up with cutoff_non_mcx = 0 and cutoff_mcx = 24:00 seals MCX cleanly.
    let mut mcx_sealed = Vec::new();
    let (mcx_emitted, next2) =
        agg.catch_up_seal_slots_for_segments(0, day + 86_400, 0, usize::MAX, |_, _, seg, _, _| {
            mcx_sealed.push(seg);
        });
    assert_eq!(next2, agg.len());
    assert!(mcx_emitted > 0);
    assert!(
        mcx_sealed
            .iter()
            .all(|&seg| seg == EXCHANGE_SEGMENT_MCX_COMM)
    );
    assert_eq!(
        agg.force_seal_for_segments(false, true, ignore_seal),
        0,
        "MCX bars must all be sealed after cutoff_mcx = 24:00"
    );
}

#[test]
fn test_force_seal_for_segments() {
    let day = wave47_ist_day_base(2026, 12, 15);
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let nse_ts = day + 15 * 3_600 + 29 * 60 + 30;
    let bse_ts = day + 15 * 3_600 + 29 * 60 + 30;
    let mcx_ts1 = day + 16 * 3_600 + 40 * 60 + 10;
    let mcx_ts2 = day + 16 * 3_600 + 40 * 60 + 20;
    let mcx_ts3 = day + 16 * 3_600 + 40 * 60 + 40;

    let nse = tick(500_101, EXCHANGE_SEGMENT_NSE_FNO, nse_ts, 24_500.0, 100);
    let bse = tick(500_102, EXCHANGE_SEGMENT_BSE_FNO, bse_ts, 80_500.0, 200);
    let mcx1 = tick(500_103, EXCHANGE_SEGMENT_MCX_COMM, mcx_ts1, 75_100.0, 500);
    let mcx2 = tick(500_103, EXCHANGE_SEGMENT_MCX_COMM, mcx_ts2, 75_120.0, 550);
    assert!(
        agg.consume_tick(Feed::Dhan, &nse, None, ignore_seal)
            .folded()
    );
    assert!(
        agg.consume_tick(Feed::Dhan, &bse, None, ignore_seal)
            .folded()
    );
    assert!(
        agg.consume_tick(Feed::Dhan, &mcx1, None, ignore_seal)
            .folded()
    );
    assert!(
        agg.consume_tick(Feed::Dhan, &mcx2, None, ignore_seal)
            .folded()
    );

    // No-op when both flags are false.
    assert_eq!(agg.force_seal_for_segments(false, false, ignore_seal), 0);

    // Seal NSE/BSE only (16:45 close) — MCX open bars AND volume baseline survive intact.
    let mut non_mcx_segs = Vec::new();
    let n_non_mcx = agg.force_seal_for_segments(true, false, |_, _, seg, _, _| {
        non_mcx_segs.push(seg);
    });
    assert!(n_non_mcx > 0);
    assert!(non_mcx_segs.contains(&EXCHANGE_SEGMENT_NSE_FNO));
    assert!(non_mcx_segs.contains(&EXCHANGE_SEGMENT_BSE_FNO));
    assert!(!non_mcx_segs.contains(&EXCHANGE_SEGMENT_MCX_COMM));
    assert_eq!(
        agg.force_seal_for_segments(true, false, ignore_seal),
        0,
        "all non-MCX bars must already be sealed"
    );
    assert_eq!(
        agg.snapshot(Feed::Dhan, 500_103, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::M1)
            .expect("mcx m1 still open")
            .volume,
        50
    );

    // Next MCX tick continues the spared open bar with exact cumulative delta (+50 -> 100).
    let mcx3 = tick(500_103, EXCHANGE_SEGMENT_MCX_COMM, mcx_ts3, 75_140.0, 600);
    assert!(
        agg.consume_tick(Feed::Dhan, &mcx3, None, ignore_seal)
            .folded()
    );
    let mut mcx_m1_vol = None;
    let mut mcx_segs = Vec::new();
    let n_mcx = agg.force_seal_for_segments(false, true, |_, _, seg, tf, st| {
        mcx_segs.push(seg);
        if tf == TfIndex::M1 {
            mcx_m1_vol = Some(st.volume);
        }
    });
    assert!(n_mcx > 0);
    assert!(mcx_segs.iter().all(|&seg| seg == EXCHANGE_SEGMENT_MCX_COMM));
    assert_eq!(mcx_m1_vol, Some(100));
    assert_eq!(
        agg.force_seal_for_segments(false, true, ignore_seal),
        0,
        "all MCX bars must now be sealed"
    );
}

#[test]
fn test_wave47_mcx_0900_opening_volume_preserved_after_0855_connect_snapshot() {
    let day = wave47_ist_day_base(2026, 12, 15);
    let mcx_open = day + MCX_CANDLE_SESSION_OPEN_SECS_OF_DAY_IST; // 09:00:00 IST
    let snap_0855 = mcx_open - 300; // 08:55:00 IST

    let live_seg = |seg: u8, ts: u32, price: f32, cum: u32, receipt_ist: u32| -> ParsedTick {
        let mut t = tick(500_200, seg, ts, price, cum);
        t.received_at_nanos = (i64::from(receipt_ist) - 19_800) * 1_000_000_000;
        t
    };
    let push = |agg: &mut MultiTfAggregator, t: &ParsedTick| -> ConsumeStats {
        agg.consume_tick(Feed::Dhan, t, None, ignore_seal)
    };

    assert!(
        untraded_proof_holds(snap_0855, mcx_open + 1, EXCHANGE_SEGMENT_MCX_COMM),
        "08:55 MCX connect snapshot must extend to 09:00 open for a 09:00:01 first trade"
    );
    assert!(
        !untraded_proof_holds(
            snap_0855,
            mcx_open + UNTRADED_PROOF_MAX_AGE_SECS + 1,
            EXCHANGE_SEGMENT_MCX_COMM
        ),
        "MCX proof past max age from 09:00 open must expire"
    );

    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    // 08:55 connect snapshot carrying yesterday's trade records an untraded proof.
    let mut stale_snap = live_seg(
        EXCHANGE_SEGMENT_MCX_COMM,
        mcx_open - 86_400 + 3_600,
        75_000.0,
        9_000,
        snap_0855,
    );
    stale_snap.security_id = 500_201;
    assert!(push(&mut agg, &stale_snap).stale_trading_day);

    // First MCX trade at 09:00:01 IST preserves its full 250-unit opening volume across TFs.
    let mut first_open = live_seg(
        EXCHANGE_SEGMENT_MCX_COMM,
        mcx_open + 1,
        75_025.0,
        250,
        mcx_open + 1,
    );
    first_open.security_id = 500_201;
    first_open.last_trade_quantity = 250;
    let stats = push(&mut agg, &first_open);
    assert!(stats.folded());
    assert_eq!(
        agg.snapshot(Feed::Dhan, 500_201, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::S1)
            .expect("mcx s1 open")
            .volume,
        250
    );
    assert_eq!(
        agg.snapshot(Feed::Dhan, 500_201, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::M1)
            .expect("mcx m1 open")
            .volume,
        250
    );

    // Even without an untraded proof (e.g. first seen trade at 09:00:05 after an earlier
    // missed 09:00:01 print), first_session_bucket_baseline returns Some(0) so the 09:00 M1
    // bar preserves the full 400-unit cumulative opening volume.
    let mut direct_open = live_seg(
        EXCHANGE_SEGMENT_MCX_COMM,
        mcx_open + 5,
        75_040.0,
        400,
        mcx_open + 5,
    );
    direct_open.security_id = 500_202;
    direct_open.last_trade_quantity = 100;
    assert!(push(&mut agg, &direct_open).folded());
    assert_eq!(
        agg.snapshot(Feed::Dhan, 500_202, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::M1)
            .expect("mcx m1 opening bucket")
            .volume,
        400
    );
}

#[test]
fn test_wave47_mcx_winter_midnight_arrival_grace_folds_into_day_d() {
    let day = wave47_ist_day_base(2026, 12, 15); // winter -> 23:55:00 IST close
    let winter_close = day + tickvault_common::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST;
    let t_235459 = winter_close - 1; // 23:54:59 D
    let rx_000005_d1 = day + 86_400 + 5; // 00:00:05 D+1 (306 s lag <= 480 s grace)
    let rx_past_grace_d1 = t_235459 + MCX_ARRIVAL_GRACE_SECS + ARRIVAL_GRACE_TAIL_SECS + 1;

    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let live_seg = |seg: u8, ts: u32, price: f32, cum: u32, receipt_ist: u32| -> ParsedTick {
        let mut t = tick(500_300, seg, ts, price, cum);
        t.received_at_nanos = (i64::from(receipt_ist) - 19_800) * 1_000_000_000;
        t
    };
    let push = |agg: &mut MultiTfAggregator, t: &ParsedTick| -> ConsumeStats {
        agg.consume_tick(Feed::Dhan, t, None, ignore_seal)
    };
    let mut mcx_late = live_seg(
        EXCHANGE_SEGMENT_MCX_COMM,
        t_235459,
        90_100.0,
        700,
        rx_000005_d1,
    );
    mcx_late.security_id = 500_301;
    let stats = push(&mut agg, &mcx_late);
    assert!(
        !stats.stale_trading_day && !stats.out_of_session && stats.folded(),
        "winter MCX 23:54:59 D arriving at 00:00:05 D+1 must fold cleanly into day D"
    );
    assert_eq!(
        agg.snapshot(Feed::Dhan, 500_301, EXCHANGE_SEGMENT_MCX_COMM, TfIndex::M1)
            .expect("day D 23:54 m1 bar")
            .bucket_start_ist_secs,
        winter_close - 60
    );

    // Past the bounded grace -> still refused as stale_trading_day.
    let mut mcx_too_late = live_seg(
        EXCHANGE_SEGMENT_MCX_COMM,
        t_235459,
        90_110.0,
        710,
        rx_past_grace_d1,
    );
    mcx_too_late.security_id = 500_302;
    assert!(push(&mut agg, &mcx_too_late).stale_trading_day);

    // Non-MCX segments are NOT exempted across midnight.
    let mut nse_cross = live_seg(
        EXCHANGE_SEGMENT_NSE_FNO,
        t_235459,
        24_500.0,
        100,
        rx_000005_d1,
    );
    nse_cross.security_id = 500_303;
    assert!(push(&mut agg, &nse_cross).stale_trading_day);

    // Earlier-day MCX snapshot (15:29 D) arriving at 00:00:05 D+1 is far past grace -> refused.
    let mut mcx_old = live_seg(
        EXCHANGE_SEGMENT_MCX_COMM,
        day + 15 * 3_600 + 29 * 60,
        90_000.0,
        100,
        rx_000005_d1,
    );
    mcx_old.security_id = 500_304;
    assert!(push(&mut agg, &mcx_old).stale_trading_day);
}

#[test]
fn test_catch_up_seal_slots_for_segments_boundary_and_zero_cutoff() {
    let day = wave47_ist_day_base(2026, 12, 15);
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    // Empty aggregator: zero/max cutoffs and out-of-range start_slot are no-ops.
    assert_eq!(
        agg.catch_up_seal_slots_for_segments(0, 0, 0, usize::MAX, ignore_seal),
        (0, 0)
    );
    assert_eq!(
        agg.catch_up_seal_slots_for_segments(u32::MAX, u32::MAX, 10, 0, ignore_seal),
        (0, 0)
    );

    let mcx_ts = day + 16 * 3_600 + 40 * 60 + 10; // M1 bucket [16:40:00, 16:41:00)
    let mcx = tick(500_401, EXCHANGE_SEGMENT_MCX_COMM, mcx_ts, 75_100.0, 100);
    assert!(
        agg.consume_tick(Feed::Dhan, &mcx, None, ignore_seal)
            .folded()
    );
    // Zero cutoffs emit nothing and advance cursor cleanly across all slots.
    assert_eq!(
        agg.catch_up_seal_slots_for_segments(0, 0, 0, usize::MAX, ignore_seal),
        (0, agg.len())
    );
    // Exact boundary: bucket_end - 1 keeps M1 open; bucket_end seals M1.
    let m1_end = day + 16 * 3_600 + 41 * 60;
    let mut emitted_tfs = Vec::new();
    let (before_cnt, _) =
        agg.catch_up_seal_slots_for_segments(0, m1_end - 1, 0, usize::MAX, |_, _, _, tf, _| {
            emitted_tfs.push(tf)
        });
    assert!(!emitted_tfs.contains(&TfIndex::M1));
    let _ = before_cnt;
    emitted_tfs.clear();
    let (at_cnt, next) =
        agg.catch_up_seal_slots_for_segments(0, m1_end, 0, usize::MAX, |_, _, _, tf, _| {
            emitted_tfs.push(tf);
        });
    assert_eq!(next, agg.len());
    assert!(at_cnt > 0 && emitted_tfs.contains(&TfIndex::M1));
    // u32::MAX cutoff seals all remaining higher timeframes cleanly without overflow.
    let (tail_cnt, tail_next) =
        agg.catch_up_seal_slots_for_segments(u32::MAX, u32::MAX, 0, usize::MAX, ignore_seal);
    assert_eq!(tail_next, agg.len());
    assert!(tail_cnt > 0);
    assert_eq!(agg.force_seal_all(ignore_seal), 0);
}

#[test]
fn test_wave48_mcx_muhurat_evening_boot_drill_break_and_regular_intact() {
    use tickvault_common::constants::{
        MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
    };

    // (a) MCX Muhurat evening boot (17:45 for 18:15-19:15): must NOT mark capture mid-session.
    let muhurat_day = wave47_ist_day_base(2026, 10, 18);
    let muhurat_1815: u32 = 18 * 3_600 + 15 * 60;
    let boot_1745 = muhurat_day + 17 * 3_600 + 45 * 60;
    let first_tick_1815 = muhurat_day + muhurat_1815 + 1;
    let resolved_open = resolve_session_open_secs_for_segment(
        first_tick_1815,
        EXCHANGE_SEGMENT_MCX_COMM,
        Some(muhurat_1815),
        Some(muhurat_1815),
        false,
    );
    assert_eq!(resolved_open, muhurat_1815);
    assert!(
        !capture_is_mid_session_for_open(boot_1745, first_tick_1815, resolved_open),
        "17:45 IST evening boot for 18:15-19:15 MCX Muhurat must NOT be mid-session"
    );
    // Exact dial window boundary: 18:10:00 (open - 300s) is not mid-session; 18:10:01 & 18:20 are.
    let dial_edge = muhurat_day + muhurat_1815 - PRE_OPEN_DIAL_WINDOW_SECS;
    assert!(!capture_is_mid_session_for_open(
        dial_edge,
        first_tick_1815,
        resolved_open
    ));
    assert!(capture_is_mid_session_for_open(
        dial_edge + 1,
        first_tick_1815,
        resolved_open
    ));
    assert!(capture_is_mid_session_for_open(
        muhurat_day + 18 * 3_600 + 20 * 60,
        first_tick_1815,
        resolved_open
    ));
    assert!(!capture_is_mid_session_for_open(
        0,
        first_tick_1815,
        resolved_open
    ));
    assert!(!capture_is_mid_session_for_open(
        muhurat_day - 60,
        first_tick_1815,
        resolved_open
    ));

    // (b) MCX special-day drill break (09:15-12:30 with break 10:00-11:30) and Muhurat window.
    let drill_own = (9 * 3_600 + 15 * 60, 12 * 3_600 + 30 * 60);
    let drill_pause = Some((10 * 3_600, 11 * 3_600 + 30 * 60));
    for (sod, want_out) in [
        (9 * 3_600 + 14 * 60 + 59, true),   // pre-open refused
        (9 * 3_600 + 15 * 60, false),       // Part 1 start admitted
        (9 * 3_600 + 59 * 60 + 59, false),  // Part 1 end admitted
        (10 * 3_600, true),                 // drill break start refused
        (10 * 3_600 + 45 * 60, true),       // drill break middle refused
        (11 * 3_600 + 29 * 60 + 59, true),  // drill break end-1 refused
        (11 * 3_600 + 30 * 60, false),      // Part 2 start admitted
        (12 * 3_600 + 29 * 60 + 59, false), // Part 2 end-1 admitted
        (12 * 3_600 + 30 * 60, true),       // post-close refused
    ] {
        assert_eq!(
            out_of_own_session(sod, EXCHANGE_SEGMENT_MCX_COMM, drill_own, drill_pause),
            want_out,
            "MCX drill break sod={sod}"
        );
    }
    // Special morning session starting at 09:00: MCX honors 09:00 floor while NSE keeps 09:15 floor.
    let morning_own = (9 * 3_600, 12 * 3_600 + 30 * 60);
    assert!(out_of_own_session(
        9 * 3_600 - 1,
        EXCHANGE_SEGMENT_MCX_COMM,
        morning_own,
        None
    ));
    assert!(!out_of_own_session(
        9 * 3_600,
        EXCHANGE_SEGMENT_MCX_COMM,
        morning_own,
        None
    ));
    assert!(out_of_own_session(
        9 * 3_600 + 14 * 60 + 59,
        EXCHANGE_SEGMENT_NSE_EQ,
        morning_own,
        None
    ));
    assert!(!out_of_own_session(
        9 * 3_600 + 15 * 60,
        EXCHANGE_SEGMENT_NSE_EQ,
        morning_own,
        None
    ));
    // Muhurat evening window (18:15-19:15): pre-open/post-close MCX ticks refused.
    let muhurat_own = (muhurat_1815, 19 * 3_600 + 15 * 60);
    assert!(out_of_own_session(
        10 * 3_600,
        EXCHANGE_SEGMENT_MCX_COMM,
        muhurat_own,
        None
    ));
    assert!(!out_of_own_session(
        muhurat_1815,
        EXCHANGE_SEGMENT_MCX_COMM,
        muhurat_own,
        None
    ));
    assert!(out_of_own_session(
        19 * 3_600 + 15 * 60,
        EXCHANGE_SEGMENT_MCX_COMM,
        muhurat_own,
        None
    ));

    // (c) Regular weekday MCX [09:00, 23:30) summer and [09:00, 23:55) winter stay completely intact,
    // and pre-open 08:30 boot preserves opening bars while 09:05 boot marks mid-session.
    for (year, month, day_num, close_sod) in [
        (2026, 6, 15, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
        (2026, 12, 15, MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
    ] {
        let day = wave47_ist_day_base(year, month, day_num);
        let open = day + MCX_CANDLE_SESSION_OPEN_SECS_OF_DAY_IST;
        let close = day + close_sod;
        assert!(!capture_is_mid_session(
            open - 1_800,
            open + 1,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(capture_is_mid_session(
            open + 300,
            open + 301,
            EXCHANGE_SEGMENT_MCX_COMM
        ));

        let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
        agg.set_live_capture_start(open - 1_800); // 08:30 IST boot
        let mk = |ts: u32, px: f32, vol: u32| {
            let mut t = tick(500_901, EXCHANGE_SEGMENT_MCX_COMM, ts, px, vol);
            t.received_at_nanos = (i64::from(ts) - 19_800) * 1_000_000_000;
            t
        };
        assert!(
            agg.consume_tick(Feed::Dhan, &mk(open - 1, 75_000.0, 1), None, ignore_seal)
                .out_of_session
        );
        let mut sealed_open_m1 = None;
        assert!(
            agg.consume_tick(Feed::Dhan, &mk(open + 1, 75_010.0, 200), None, ignore_seal)
                .folded()
        );
        let _ = agg.consume_tick(
            Feed::Dhan,
            &mk(open + 61, 75_020.0, 260),
            None,
            |_, _, _, tf, st| {
                if tf == TfIndex::M1 && st.bucket_start_ist_secs == open {
                    sealed_open_m1 = Some(st);
                }
            },
        );
        let bar = sealed_open_m1.expect("pre-open boot must preserve regular MCX 09:00 M1 bar");
        assert_eq!(bar.volume, 200);
        assert_eq!(agg.withheld_bars_total(), 0);
        assert!(
            agg.consume_tick(Feed::Dhan, &mk(close - 1, 75_100.0, 300), None, ignore_seal)
                .folded()
        );
        assert!(
            agg.consume_tick(Feed::Dhan, &mk(close, 75_110.0, 310), None, ignore_seal)
                .out_of_session
        );
    }
}

#[test]
fn test_wave48_replay_held_bar_release_timing_per_timeframe() {
    let day = wave47_ist_day_base(2026, 6, 15);
    let base = day + CANDLE_SESSION_OPEN_SECS_OF_DAY_IST; // 09:15:00 IST
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    agg.set_replay_mode(true);

    let mk = |ts: u32, px: f32, vol: u32| {
        let mut t = tick(600_001, EXCHANGE_SEGMENT_NSE_EQ, ts, px, vol);
        t.received_at_nanos = (i64::from(ts) - 19_800) * 1_000_000_000;
        t
    };

    // Minute 0 (09:15:10) seeds the slot (partial); minute 1 (09:16:10) suppresses partial
    // M1[09:15] and opens complete M1[09:16]; minute 2 (09:17:10) seals complete M1[09:16]
    // and holds it in `slot.replay_held` while M3/M5/M15/M30/M60 are still open (not held).
    let mut emitted_m1: Vec<(u32, f64)> = Vec::new();
    let push_m1 =
        |agg: &mut MultiTfAggregator, t: &ParsedTick, out: &mut Vec<(u32, f64)>| -> ConsumeStats {
            agg.consume_tick(Feed::Dhan, t, None, |_, _, _, tf, st| {
                if tf == TfIndex::M1 {
                    out.push((st.bucket_start_ist_secs, st.high));
                }
            })
        };
    assert!(push_m1(&mut agg, &mk(base + 10, 100.0, 10), &mut emitted_m1).folded());
    assert!(push_m1(&mut agg, &mk(base + 70, 101.0, 20), &mut emitted_m1).folded());
    assert!(push_m1(&mut agg, &mk(base + 130, 102.0, 30), &mut emitted_m1).folded());
    assert!(
        emitted_m1.is_empty(),
        "complete M1[09:16] must stay held until M1[09:17] itself seals"
    );

    // An in-bucket tick on M1[09:17] (09:17:20) seals S1 (not M1): M1[09:16] MUST stay held
    // (kills && -> || on any_held && would_seal_for_segment and exercises per-tf held isolation).
    assert!(push_m1(&mut agg, &mk(base + 140, 103.0, 40), &mut emitted_m1).folded());
    assert!(
        emitted_m1.is_empty(),
        "in-bucket M1[09:17] tick must NOT prematurely release held M1[09:16]"
    );

    // A late tick belonging to M1[09:16] (09:16:40, high=109.0) amends the held bar before release.
    let _ = push_m1(&mut agg, &mk(base + 100, 109.0, 40), &mut emitted_m1);
    assert!(emitted_m1.is_empty());

    // Minute 3 (09:18:10) seals M1[09:17] -> releases held M1[09:16] with amended high=109.0!
    let stats = push_m1(&mut agg, &mk(base + 190, 104.0, 50), &mut emitted_m1);
    assert!(stats.sealed_count >= 1);
    assert_eq!(emitted_m1.len(), 1);
    assert_eq!(emitted_m1[0].0, base + 60);
    assert!((emitted_m1[0].1 - 109.0).abs() < 1e-6);

    // finish_replay releases the remaining held M1[09:17].
    let _ = agg.finish_replay(false, |_, _, _, tf, st| {
        if tf == TfIndex::M1 {
            emitted_m1.push((st.bucket_start_ist_secs, st.high));
        }
    });
    assert!(emitted_m1.iter().any(|&(start, _)| start == base + 120));
}
