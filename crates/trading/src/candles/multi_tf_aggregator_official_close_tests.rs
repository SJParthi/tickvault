//! Every candle size of a cash stock ends at the exchange's official close
//! (owner, 2026-12-24: "Official closing price"). The numbers are
//! BALKRISIND's own of 2026-12-23: previous close 2,335.4, last trade 2,311.0
//! at 15:29:53 with day volume 82,869, official close 2,319.4.

use std::collections::BTreeMap;

use super::*;
use crate::candles::aggregator_cell::close_field_is_todays;
use crate::candles::tf_index::IST_UTC_OFFSET_SECS;
use tickvault_common::constants::EXCHANGE_SEGMENT_IDX_I;

/// 2026-12-23 00:00 IST, as an IST epoch second.
const DAY: u32 = 1_797_984_000;
const PREV_CLOSE: f32 = 2_335.4;
const LAST_TRADE: f32 = 2_311.0;
const OFFICIAL: f32 = 2_319.4;
const DAY_VOLUME: u32 = 82_869;

/// Timeframe ordinal and bucket start to the last copy of the bar written.
type Bars = BTreeMap<(usize, u32), LiveCandleState>;

const fn at(h: u32, m: u32, s: u32) -> u32 {
    DAY + h * 3_600 + m * 60 + s
}

fn packet(traded: u32, received: u32, ltp: f32, volume: u32, close: f32) -> ParsedTick {
    ParsedTick {
        security_id: 335,
        exchange_segment_code: EXCHANGE_SEGMENT_NSE_EQ,
        last_traded_price: ltp,
        exchange_timestamp: traded,
        received_at_nanos: (i64::from(received) - IST_UTC_OFFSET_SECS) * 1_000_000_000,
        volume,
        day_open: 2_322.0,
        day_close: close,
        day_high: 2_334.9,
        day_low: 2_304.9,
        ..ParsedTick::default()
    }
}

/// Form 1: under the last trade's own second and day volume.
fn after_close(price: f32) -> ParsedTick {
    packet(at(15, 29, 53), at(15, 50, 0), price, DAY_VOLUME, price)
}

/// Form 2: on a trade of the post-close session.
fn post_close(price: f32) -> ParsedTick {
    packet(
        at(15, 54, 44),
        at(15, 57, 39),
        price,
        DAY_VOLUME + 500,
        price,
    )
}

fn feed(agg: &mut MultiTfAggregator, t: &ParsedTick, bars: &mut Bars) -> ConsumeStats {
    agg.consume_tick(Feed::Dhan, t, None, |_, _, _, tf, bar| {
        bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
    })
}

fn sweep(agg: &mut MultiTfAggregator, cutoff: u32, bars: &mut Bars) {
    agg.catch_up_seal_all(cutoff, |_, _, _, tf, bar| {
        bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
    });
}

/// The day's last four real trades.
fn trades(agg: &mut MultiTfAggregator, segment: u8, bars: &mut Bars) {
    for (traded, ltp, volume) in [
        (at(15, 27, 50), 2_318.4, 82_000),
        (at(15, 28, 30), 2_318.4, 82_598),
        (at(15, 29, 2), 2_320.0, 82_700),
        (at(15, 29, 53), LAST_TRADE, DAY_VOLUME),
    ] {
        let mut t = packet(traded, traded + 1, ltp, volume, PREV_CLOSE);
        t.exchange_segment_code = segment;
        assert!(feed(agg, &t, bars).folded());
    }
}

/// The live end of the day: the trades, a sweep to `sealed_to`, `extra`, then
/// the evening's seals.
fn live_day(sealed_to: u32, extra: &[ParsedTick]) -> Bars {
    let mut bars = Bars::new();
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    trades(&mut agg, EXCHANGE_SEGMENT_NSE_EQ, &mut bars);
    sweep(&mut agg, sealed_to, &mut bars);
    for t in extra {
        feed(&mut agg, t, &mut bars);
    }
    sweep(&mut agg, at(16, 45, 0), &mut bars);
    bars
}

/// Nothing sealed yet, the short bars sealed, everything sealed.
const SEALED_TO: [u32; 3] = [0, at(15, 30, 0), at(16, 45, 0)];

/// The bars of the real trades, the last one of every size ended at the
/// official close by a packet received at `received`.
fn ended_at_official(received: u32) -> Bars {
    let mut bars = live_day(0, &[]);
    for tf in TfIndex::ALL {
        let ord = tf.as_ordinal();
        let (_, bar) = bars
            .range_mut((ord, 0)..=(ord, u32::MAX))
            .next_back()
            .expect("every size has a bar");
        assert_eq!(bar.close, 2_311.0, "{tf:?}: the last real trade");
        bar.close = 2_319.4;
        // Widened only when the official close lies outside the traded range.
        bar.high = bar.high.max(2_319.4);
        bar.low = bar.low.min(2_319.4);
        // One more packet, so the amended copy outranks the sealed one in the
        // spill replay. Volume, trade time and yesterday's close stay.
        bar.tick_count += 1;
        bar.last_receipt_ist_nanos = i64::from(received) * 1_000_000_000;
        bar.stamp_seal_percentages();
        assert_eq!(bar.close_pct_from_prev_day, -0.69, "{tf:?}: not 0.0");
    }
    bars
}

#[test]
fn test_regression_official_close_ends_the_last_candle_of_every_size() {
    // Eight copies, then the post-close trade: only the first changes a bar.
    let mut copies = vec![after_close(OFFICIAL); 8];
    copies.push(post_close(OFFICIAL));
    let want = ended_at_official(at(15, 50, 0));
    for sealed_to in SEALED_TO {
        assert_eq!(live_day(sealed_to, &copies), want, "sealed to {sealed_to}");
    }
}

#[test]
fn test_regression_official_close_on_a_post_close_trade_ends_the_last_candle() {
    // The form that alone gave 13, 10 and 5 stocks their official price on the
    // three measured days. The 500 post-close shares are in no bar.
    let want = ended_at_official(at(15, 57, 39));
    for sealed_to in SEALED_TO {
        assert_eq!(
            live_day(sealed_to, &[post_close(OFFICIAL); 3]),
            want,
            "sealed to {sealed_to}"
        );
    }
}

#[test]
fn test_official_close_equal_to_the_last_trade_changes_nothing() {
    // The percent columns too: before 2026-12-24 the open bars sealed at 0.0.
    let want = live_day(0, &[]);
    for sealed_to in SEALED_TO {
        for form in [after_close, post_close] {
            assert_eq!(live_day(sealed_to, &[form(LAST_TRADE)]), want);
        }
    }
}

#[test]
fn test_post_close_official_close_still_reads_out_of_session() {
    let mut bars = Bars::new();
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    trades(&mut agg, EXCHANGE_SEGMENT_NSE_EQ, &mut bars);
    sweep(&mut agg, at(16, 45, 0), &mut bars);
    let first = feed(&mut agg, &post_close(OFFICIAL), &mut bars);
    assert!(first.out_of_session && !first.folded() && !first.advanced);
    assert_eq!(usize::from(first.amended_count), TF_COUNT);
    let copy = feed(&mut agg, &post_close(OFFICIAL), &mut bars);
    assert!(copy.out_of_session);
    assert_eq!((copy.amended_count, copy.sealed_count), (0, 0));
}

#[test]
fn test_official_close_replay_never_writes_another_bar_than_live() {
    let minute = (TfIndex::M1.as_ordinal(), at(15, 29, 0));
    let replay = |extra: &[ParsedTick]| {
        let mut bars = Bars::new();
        let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
        agg.set_replay_mode(true);
        trades(&mut agg, EXCHANGE_SEGMENT_NSE_EQ, &mut bars);
        for t in extra {
            feed(&mut agg, t, &mut bars);
        }
        agg.finish_replay(false, |_, _, _, tf, bar| {
            bars.insert((tf.as_ordinal(), bar.bucket_start_ist_secs), bar);
        });
        sweep(&mut agg, at(16, 45, 0), &mut bars);
        bars
    };
    // Without the packet a replay does write the last minute, at the last
    // trade; with it, it writes live's bar or withholds it, never that one.
    assert_eq!(replay(&[]).get(&minute).map(|b| b.close), Some(2_311.0));
    for extra in [
        vec![after_close(OFFICIAL); 3],
        vec![post_close(OFFICIAL); 3],
        vec![after_close(OFFICIAL), post_close(OFFICIAL)],
    ] {
        let live = live_day(at(15, 30, 0), &extra);
        let replayed = replay(&extra);
        assert!(!replayed.is_empty());
        for (key, bar) in &replayed {
            assert_eq!(Some(bar), live.get(key), "{key:?}");
        }
    }
}

/// A process started after the last trade cannot vouch for the finished bar:
/// it writes nothing and the stored candle keeps its last real trade.
#[test]
fn test_official_close_after_a_late_restart_writes_no_candle() {
    let resent = packet(
        at(15, 29, 53),
        at(15, 45, 5),
        LAST_TRADE,
        DAY_VOLUME,
        PREV_CLOSE,
    );
    for form in [after_close, post_close] {
        // No frame log to replay, with and without a re-sent last trade.
        for first in [None, Some(resent)] {
            let mut bars = Bars::new();
            let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
            agg.set_live_capture_start(at(15, 45, 0));
            for t in first.iter().chain([&form(OFFICIAL)]) {
                feed(&mut agg, t, &mut bars);
            }
            sweep(&mut agg, at(16, 45, 0), &mut bars);
            assert_eq!(bars, Bars::new());
        }
        // The trades replayed from the frame log, then the packet live.
        let mut replayed = Bars::new();
        let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
        agg.set_replay_mode(true);
        trades(&mut agg, EXCHANGE_SEGMENT_NSE_EQ, &mut replayed);
        agg.set_live_capture_start(at(15, 33, 0));
        agg.finish_replay(false, ignore_seal);
        let mut bars = Bars::new();
        feed(&mut agg, &form(OFFICIAL), &mut bars);
        sweep(&mut agg, at(16, 45, 0), &mut bars);
        assert_eq!(bars, Bars::new());
    }
}

#[test]
fn test_official_close_of_a_stock_with_no_trade_today_makes_no_candle() {
    // Form 1 carries the day of the last trade: refused as another day.
    let mut bars = Bars::new();
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let mut old = after_close(OFFICIAL);
    old.exchange_timestamp -= SECS_PER_DAY;
    assert!(feed(&mut agg, &old, &mut bars).stale_trading_day);
    // Traded only in the post-close session today: no candle.
    let s = feed(&mut agg, &post_close(OFFICIAL), &mut bars);
    assert!(s.out_of_session);
    sweep(&mut agg, at(16, 45, 0), &mut bars);
    assert_eq!(bars, Bars::new());

    // The same stock with bars of the day before: they stay as they were.
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    let yesterday = packet(
        at(15, 29, 53) - SECS_PER_DAY,
        at(15, 29, 54) - SECS_PER_DAY,
        LAST_TRADE,
        DAY_VOLUME,
        PREV_CLOSE,
    );
    feed(&mut agg, &yesterday, &mut Bars::new());
    sweep(&mut agg, at(16, 45, 0) - SECS_PER_DAY, &mut Bars::new());
    let s = feed(&mut agg, &post_close(OFFICIAL), &mut bars);
    assert_eq!((s.out_of_session, s.amended_count), (true, 0));
    assert_eq!(bars, Bars::new());
}

#[test]
fn test_official_close_rule_never_touches_an_option_or_an_index() {
    for segment in [
        EXCHANGE_SEGMENT_IDX_I,
        EXCHANGE_SEGMENT_NSE_FNO,
        EXCHANGE_SEGMENT_BSE_FNO,
    ] {
        let mut t = post_close(OFFICIAL);
        t.exchange_segment_code = segment;
        let run = |extra: &[ParsedTick]| {
            let mut bars = Bars::new();
            let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
            trades(&mut agg, segment, &mut bars);
            for t in extra {
                assert_eq!(feed(&mut agg, t, &mut bars).amended_count, 0);
            }
            sweep(&mut agg, at(16, 45, 0), &mut bars);
            bars
        };
        assert_eq!(run(&[t]), run(&[]), "segment {segment}");
    }
}

#[test]
fn test_official_close_ends_the_last_candle_of_a_muhurat_evening() {
    let mut bars = Bars::new();
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    agg.set_muhurat_session(true);
    let trade = packet(at(18, 10, 0), at(18, 10, 1), LAST_TRADE, 500, PREV_CLOSE);
    assert!(feed(&mut agg, &trade, &mut bars).folded());
    let close = packet(at(18, 10, 0), at(19, 41, 0), OFFICIAL, 500, OFFICIAL);
    feed(&mut agg, &close, &mut bars);
    sweep(&mut agg, at(20, 30, 0), &mut bars);
    assert_eq!(bars.len(), TF_COUNT);
    for (key, bar) in &bars {
        let got = (bar.close, bar.prev_day_close);
        assert_eq!(got, (2_319.4, 2_335.4), "{key:?}");
    }
}

#[test]
fn test_is_post_close_official_matches_nothing_else() {
    let base = post_close(OFFICIAL);
    assert!(official_close::is_post_close_official(&base));
    let mut bse = base;
    bse.exchange_segment_code = EXCHANGE_SEGMENT_BSE_EQ;
    assert!(official_close::is_post_close_official(&bse));

    let mut other_price = base;
    other_price.last_traded_price = 2_318.0;
    let mut unstamped = base;
    unstamped.received_at_nanos = 0;
    // A stock at yesterday's close before the auction ends.
    let early = packet(at(15, 39, 0), at(15, 39, 59), PREV_CLOSE, 10, PREV_CLOSE);
    for t in [other_price, unstamped, early] {
        assert!(!official_close::is_post_close_official(&t));
    }
}

/// An index has no closing trade, but its `close` field flips the same way at
/// 15:41 while it still ticks to 15:45; every later bar sealed at 0.0 %.
#[test]
fn test_regression_index_bars_after_the_close_flip_keep_their_percentage() {
    let mut bars = Bars::new();
    let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
    for s in at(15, 40, 50)..at(15, 45, 0) {
        let close = if s < at(15, 41, 13) {
            22_300.0
        } else {
            22_502.2
        };
        let mut t = packet(s, s, 22_502.2, 0, close);
        t.exchange_segment_code = EXCHANGE_SEGMENT_IDX_I;
        assert!(feed(&mut agg, &t, &mut bars).folded());
    }
    sweep(&mut agg, at(16, 45, 0), &mut bars);
    assert!(bars.contains_key(&(TfIndex::M1.as_ordinal(), at(15, 44, 0))));
    for (key, bar) in &bars {
        assert_eq!(bar.prev_day_close, 22_300.0, "{key:?}");
        assert_eq!(bar.close_pct_from_prev_day, 0.91, "{key:?}");
    }
}

#[test]
fn test_close_field_is_todays_only_once_the_auction_is_over() {
    assert!(close_field_is_todays(&after_close(OFFICIAL)));
    let auction = packet(at(15, 38, 0), at(15, 39, 59), PREV_CLOSE, 1, PREV_CLOSE);
    assert!(!close_field_is_todays(&auction));
    let close_of = |memo: &mut WidenMemo, received: u32, ltp: f32, close: f32| {
        let t = packet(at(15, 29, 0), received, ltp, 1, close);
        TickPrices::from_tick_memo(&t, f64::from(ltp), memo).day_close
    };
    let mut memo = WidenMemo::new();
    assert_eq!(close_of(&mut memo, at(15, 29, 58), 105.0, 100.0), 100.0);
    // A trade at yesterday's price in the auction: the same value.
    assert_eq!(close_of(&mut memo, at(15, 38, 0), 100.0, 100.0), 100.0);
    assert_eq!(close_of(&mut memo, at(15, 40, 0), 110.0, 110.0), 100.0);
    assert_eq!(close_of(&mut memo, at(15, 50, 0), 110.0, 110.0), 100.0);
    // Before 15:40 IST, or with no receipt stamp, the field is taken as sent.
    assert_eq!(close_of(&mut memo, at(15, 39, 59), 110.0, 110.0), 110.0);
    let mut unstamped = after_close(120.0);
    unstamped.received_at_nanos = 0;
    let taken = TickPrices::from_tick_memo(&unstamped, 120.0, &mut memo);
    assert_eq!(taken.day_close, 120.0);
    // Nothing held yet: taken as sent, as before 2026-12-24.
    let mut empty = WidenMemo::new();
    assert_eq!(close_of(&mut empty, at(15, 41, 0), 110.0, 110.0), 110.0);
}
