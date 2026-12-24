//! Audit L3 (2026-10-26) regression tests for `multi_tf_aggregator`.
//!
//! Kept out of the main file so its size pin does not move.

use super::tests::{DAY, tick};
use super::*;

/// 09:15:00 IST on `DAY`.
const OPEN: u32 = DAY + 33_300;
/// NSE_FNO: the segment that carries open interest.
const SEG_FNO: u8 = 2;

fn fno_tick(ts: u32, price: f32, cum: u32, oi: u32, buy: u32, sell: u32) -> ParsedTick {
    let mut t = tick(68_407, SEG_FNO, ts, price, cum);
    t.open_interest = oi;
    t.total_buy_quantity = buy;
    t.total_sell_quantity = sell;
    t
}

// Regression: 2026-10-26 — a packet the aggregator called stale (day
// cumulative below the last accepted one) but stamped at the same trade second
// was taken as the newest by the fold, so the bar's close, close time, OI and
// book totals moved to the older reading (measured live 2026-09-11, security
// 68407). It may widen high/low; nothing else.
#[test]
fn test_regression_stale_packet_never_moves_close_oi_or_book_totals() {
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let sink = |_: Feed, _: u64, _: u8, _: TfIndex, _: LiveCandleState| {};
    let _ = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(OPEN, 100.0, 10_000, 500, 10, 11),
        None,
        sink,
    );
    let _ = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(OPEN + 1, 101.0, 20_000, 600, 20, 21),
        None,
        sink,
    );
    let volume_before = agg
        .snapshot(Feed::Dhan, 68_407, SEG_FNO, TfIndex::M1)
        .expect("open 1-minute bar")
        .volume;
    // Same trade second, LOWER cumulative: stale.
    let _ = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(OPEN + 1, 105.0, 19_000, 550, 15, 16),
        None,
        sink,
    );
    let bar = agg
        .snapshot(Feed::Dhan, 68_407, SEG_FNO, TfIndex::M1)
        .expect("open 1-minute bar");
    assert_eq!(bar.close, 101.0, "a stale packet never moves the close");
    assert_eq!(bar.close_ts_ist_secs, OPEN + 1);
    assert_eq!(bar.oi, 600, "a stale packet never moves OI");
    assert_eq!(bar.total_buy_qty, 20, "nor the buy total");
    assert_eq!(bar.total_sell_qty, 21, "nor the sell total");
    assert_eq!(bar.high, 105.0, "it may widen the high");
    assert_eq!(bar.volume, volume_before, "and never moves volume");
}

// Regression: 2026-10-26 — the same rule on a SEALED bar: a stale packet that
// traded inside the sealed bucket, at or after its close time, amended the
// sealed close (`fold_late_hlc`).
#[test]
fn test_regression_stale_packet_never_moves_a_sealed_close() {
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut amended: Vec<LiveCandleState> = Vec::new();
    let _ = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(OPEN, 100.0, 10_000, 500, 10, 11),
        None,
        |_, _, _, _, _| {},
    );
    let _ = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(OPEN + 30, 101.0, 20_000, 600, 20, 21),
        None,
        |_, _, _, _, _| {},
    );
    // Opens 09:16 and seals 09:15.
    let _ = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(OPEN + 60, 102.0, 30_000, 700, 30, 31),
        None,
        |_, _, _, _, _| {},
    );
    // Stale (cumulative below 30,000), traded inside the sealed 09:15 bar
    // AFTER its close time.
    let _ = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(OPEN + 45, 110.0, 25_000, 650, 25, 26),
        None,
        |_, _, _, tf, st| {
            if tf == TfIndex::M1 {
                amended.push(st);
            }
        },
    );
    let bar = amended
        .last()
        .copied()
        .expect("the stale packet still amends the sealed bar's range");
    assert_eq!(bar.bucket_start_ist_secs, OPEN);
    assert_eq!(bar.high, 110.0, "it may widen the high");
    assert_eq!(
        bar.close, 101.0,
        "a stale packet never moves a sealed close"
    );
    assert_eq!(bar.close_ts_ist_secs, OPEN + 30);
}

/// 15:24:50 IST. At 15:25:00 the 1, 5 and 10 minute frames roll; the 3, 15, 30
/// and 60 minute ones stay open.
const BEFORE_ROLL: u32 = DAY + 55_490;

// Regression: 2026-12-24 (page of 2026-12-21, security 20551) — a stale packet
// that OPENED a bar set its close, OI and book totals, while the longer bars
// already open refused the same packet, so the timeframes disagreed.
#[test]
fn test_regression_a_bar_opened_by_a_stale_packet_closes_where_every_frame_closes() {
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut last: std::collections::HashMap<TfIndex, LiveCandleState> =
        std::collections::HashMap::new();
    let _ = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(BEFORE_ROLL, 1_340.0, 20_000, 600, 20, 21),
        None,
        |_, _, _, _, _| {},
    );
    // A later trade second, a LOWER cumulative.
    let stale = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(BEFORE_ROLL + 20, 1_342.5, 19_900, 550, 15, 16),
        None,
        |_, _, _, _, _| {},
    );
    assert!(stale.stale_packet, "control: the packet is stale");
    let open = agg
        .snapshot(Feed::Dhan, 68_407, SEG_FNO, TfIndex::M1)
        .expect("the stale packet opened the 15:25 minute");
    assert_eq!(open.oi, 0, "it supplies no OI");
    assert_eq!((open.total_buy_qty, open.total_sell_qty), (0, 0));
    // No real trade follows: every frame's last bar closes at 1,340.
    agg.force_seal_all(|_, _, _, tf, st| {
        last.insert(tf, st);
    });
    assert_eq!(last.len(), TF_COUNT, "every frame sealed a bar");
    for (tf, bar) in &last {
        assert_eq!(bar.close, 1_340.0, "{tf:?}: {bar:?}");
        assert_eq!(bar.high, 1_342.5, "{tf:?}: the print stays in the range");
        assert!(bar.low <= bar.open && bar.open <= bar.high, "{tf:?}");
        assert!(bar.low <= bar.close && bar.close <= bar.high, "{tf:?}");
    }
}

// The same bar when a real trade does follow: the trade takes the close and
// the readings, and nothing is carried into the range.
#[test]
fn test_the_first_accepted_packet_takes_over_a_bar_a_stale_one_opened() {
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut sealed: Vec<LiveCandleState> = Vec::new();
    for t in [
        fno_tick(BEFORE_ROLL, 1_340.0, 20_000, 600, 20, 21),
        fno_tick(BEFORE_ROLL + 20, 1_342.5, 19_900, 550, 15, 16),
        // Traded EARLIER in the same minute than the stale packet.
        fno_tick(BEFORE_ROLL + 15, 1_345.0, 20_100, 700, 30, 31),
        // Rolls the minute.
        fno_tick(BEFORE_ROLL + 70, 1_346.0, 20_200, 700, 30, 31),
    ] {
        let _ = agg.consume_tick(Feed::Dhan, &t, None, |_, _, _, tf, st| {
            if tf == TfIndex::M1 {
                sealed.push(st);
            }
        });
    }
    let bar = sealed.last().copied().expect("the 15:25 minute sealed");
    assert_eq!(bar.bucket_start_ist_secs, BEFORE_ROLL + 10);
    assert_eq!(bar.close, 1_345.0);
    assert_eq!(bar.oi, 700);
    assert_eq!((bar.total_buy_qty, bar.total_sell_qty), (30, 31));
    assert_eq!(
        (bar.low, bar.high),
        (1_342.5, 1_345.0),
        "1,340 traded in the minute before and is not in this one"
    );
    assert_eq!(bar.volume, 100);
}

/// The 09:15 bar's baseline is YESTERDAY's close, so a stale packet that opens
/// it (a new day with no day-close seal before it) keeps its own price: the
/// bar never closes at yesterday's.
#[test]
fn test_a_stale_opened_first_bar_never_closes_at_yesterdays_close() {
    const NEXT_DAY_OPEN: u32 = OPEN + 86_400;
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let _ = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(OPEN + 600, 900.0, 5_000, 0, 0, 0),
        None,
        |_, _, _, _, _| {},
    );
    let mut first = fno_tick(NEXT_DAY_OPEN + 5, 1_000.0, 100, 0, 0, 0);
    first.day_close = 900.0;
    let stats = agg.consume_tick(Feed::Dhan, &first, None, |_, _, _, _, _| {});
    assert!(stats.stale_packet, "control: below yesterday's cumulative");
    let mut closes = Vec::new();
    agg.force_seal_all(|_, _, _, tf, st| {
        if tf != TfIndex::S1 {
            assert_eq!(st.bucket_start_ist_secs, NEXT_DAY_OPEN, "{tf:?}");
            closes.push(st.close);
        }
    });
    assert_eq!(closes, vec![1_000.0; TF_COUNT - 1]);
}

// Regression: 2026-12-24 — a counter that fell by less than 2^31 and stayed
// low left every later packet stale: volume 0 and a frozen close all day.
#[test]
fn test_regression_a_counter_that_stays_low_is_re_anchored() {
    let limit = u32::from(crate::candles::low_counter::LOW_COUNTER_RUN_LIMIT);
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let t0 = OPEN + 600;
    let mut push = |ts: u32, price: f32, cum: u32| {
        agg.consume_tick(
            Feed::Dhan,
            &fno_tick(ts, price, cum, 500, 10, 11),
            None,
            |_, _, _, _, _| {},
        )
    };
    let _ = push(t0, 100.0, 5_000_000);
    // One corrupt high reading, accepted.
    let _ = push(t0 + 1, 100.0, 900_000_000);
    let mut re_anchored = 0;
    for i in 0..limit {
        // Each second twice, as a book update re-sends the trade.
        for _ in 0..2 {
            let s = push(t0 + 2 + i, 101.0, 5_000_100 + i * 100);
            re_anchored += u32::from(s.cumulative_restarted);
        }
    }
    assert_eq!(re_anchored, 1, "once, at the limit");
    // A later minute: its trades count again and move the close.
    let cum = 5_000_100 + limit * 100;
    let _ = push(t0 + 120, 102.0, cum);
    let s = push(t0 + 121, 103.0, cum + 200);
    assert!(!s.stale_packet);
    let bar = agg
        .snapshot(Feed::Dhan, 68_407, SEG_FNO, TfIndex::M1)
        .expect("open 1-minute bar");
    assert_eq!(bar.close, 103.0);
    assert_eq!(
        bar.volume, 200,
        "the opening trade only re-bases the frame, as after any restart"
    );
}

/// The running total the app's 30 s read-out logs counts the bars a start
/// during the session holds back, live as well as at the hand-over.
#[test]
fn test_withheld_bars_total_counts_bars_held_back_live() {
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    agg.set_live_capture_start(OPEN + 600);
    assert_eq!(agg.withheld_bars_total(), 0);
    let mut counted = 0;
    for (i, ts) in [OPEN + 610, OPEN + 700, OPEN + 760].into_iter().enumerate() {
        let i = u32::try_from(i).expect("three ticks");
        let mut t = fno_tick(ts, 100.0, 1_000 + i * 10, 0, 0, 0);
        t.received_at_nanos = (i64::from(ts) - 19_800) * 1_000_000_000;
        let s = agg.consume_tick(Feed::Dhan, &t, None, |_, _, _, _, _| {});
        counted += u64::from(s.replay_partial_suppressed);
    }
    assert!(counted > 0, "the minute already running is held back");
    assert_eq!(agg.withheld_bars_total(), counted);
}

// Regression: 2026-12-24 — the vendor's 1980-01-01 "never traded" marker with
// no price recorded no proof, so the first trade after the opening bucket was
// missing from every bar.
#[test]
fn test_regression_the_1980_marker_proves_no_trade_yet() {
    const VENDOR_NEVER_TRADED_SECS: u32 = 315_532_800;
    /// 11:00:00 IST.
    const FIRST_TRADE: u32 = DAY + 39_600;
    let received = |mut t: ParsedTick, ist_secs: u32| {
        t.received_at_nanos = (i64::from(ist_secs) - 19_800) * 1_000_000_000;
        t
    };
    let first_bar_volume = |marker_price: f32| {
        let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
        let marker = agg.consume_tick(
            Feed::Dhan,
            &received(
                fno_tick(VENDOR_NEVER_TRADED_SECS, marker_price, 0, 0, 5, 5),
                FIRST_TRADE - 10,
            ),
            None,
            |_, _, _, _, _| {},
        );
        assert!(marker.out_of_band_timestamp);
        let mut trade = received(fno_tick(FIRST_TRADE, 12.5, 75, 75, 5, 5), FIRST_TRADE);
        trade.last_trade_quantity = 75;
        let _ = agg.consume_tick(Feed::Dhan, &trade, None, |_, _, _, _, _| {});
        agg.snapshot(Feed::Dhan, 68_407, SEG_FNO, TfIndex::M1)
            .expect("the first trade opened the 11:00 minute")
            .volume
    };
    assert_eq!(first_bar_volume(0.0), 75, "the whole first trade");
    assert_eq!(
        first_bar_volume(12.0),
        0,
        "a price beside the marker contradicts it and proves nothing"
    );
}

/// 18:05:00 IST on `DAY`, inside the Muhurat window [18:00, 19:30).
const MUHURAT_TICK: u32 = DAY + 65_100;

// Regression: 2026-10-26 — the fold refused every tick at or after 15:40 IST,
// so on a Muhurat day the evening session reached `ticks` (the writers widen
// for it) and never reached a candle.
#[test]
fn test_regression_muhurat_tick_folds_into_candles_on_a_muhurat_day() {
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    agg.set_muhurat_session(true);
    let mut sealed: Vec<(TfIndex, u32)> = Vec::new();
    let first = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(MUHURAT_TICK, 100.0, 1_000, 0, 0, 0),
        None,
        |_, _, _, _, _| {},
    );
    assert!(!first.out_of_session, "a Muhurat tick is in session");
    let bar = agg
        .snapshot(Feed::Dhan, 68_407, SEG_FNO, TfIndex::M1)
        .expect("the Muhurat tick opened a 1-minute bar");
    assert_eq!(bar.bucket_start_ist_secs, MUHURAT_TICK);
    assert_eq!(bar.close, 100.0);
    // The next minute seals the 18:05 bar.
    let _ = agg.consume_tick(
        Feed::Dhan,
        &fno_tick(MUHURAT_TICK + 60, 101.0, 2_000, 0, 0, 0),
        None,
        |_, _, _, tf, st| sealed.push((tf, st.bucket_start_ist_secs)),
    );
    assert!(sealed.contains(&(TfIndex::M1, MUHURAT_TICK)), "{sealed:?}");
}

/// The same tick on an ordinary day is still refused, and a Muhurat day does
/// not open the gap between the regular close and 18:00.
#[test]
fn test_set_muhurat_session_gates_the_widening_on_the_flag_and_the_window() {
    let mut ordinary = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    ordinary.set_muhurat_session(false);
    let refused = ordinary.consume_tick(
        Feed::Dhan,
        &fno_tick(MUHURAT_TICK, 100.0, 1_000, 0, 0, 0),
        None,
        |_, _, _, _, _| {},
    );
    assert!(refused.out_of_session);

    let mut muhurat = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    muhurat.set_muhurat_session(true);
    for secs_of_day in [
        56_700_u32,                                // 15:45, regular close
        MUHURAT_PERSIST_START_SECS_OF_DAY_IST - 1, // 17:59:59
        MUHURAT_PERSIST_END_SECS_OF_DAY_IST,       // 19:30, Muhurat close
    ] {
        let s = muhurat.consume_tick(
            Feed::Dhan,
            &fno_tick(DAY + secs_of_day, 100.0, 1_000, 0, 0, 0),
            None,
            |_, _, _, _, _| {},
        );
        assert!(s.out_of_session, "{secs_of_day} is outside both windows");
    }
    let edge = muhurat.consume_tick(
        Feed::Dhan,
        &fno_tick(
            DAY + MUHURAT_PERSIST_END_SECS_OF_DAY_IST - 1,
            100.0,
            1_000,
            0,
            0,
            0,
        ),
        None,
        |_, _, _, _, _| {},
    );
    assert!(
        !edge.out_of_session,
        "19:29:59 is inside the Muhurat window"
    );
}
