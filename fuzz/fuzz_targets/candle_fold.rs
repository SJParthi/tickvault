//! Fuzz target: the candle fold, from random ticks to every sealed bar.
//!
//! `crates/trading/tests/fold_properties.rs` folds ticks into ONE minute. This
//! target lets the fuzzer walk a whole session, across every timeframe, and
//! compares each bar with one rebuilt here from the tick list.
//!
//! Input: 9 bytes a tick (price bits, 0 to 255 seconds since the last tick, a
//! 32-bit day volume). The first byte says how one-in-four ticks use the raw
//! price bits, so NaN, infinities, negatives and denormals reach the fold; the
//! other ticks get a listed price.
//!
//! Asserted, with ticks in time order and the day volume never falling:
//!
//! 1. a bar exists for exactly the buckets a usable price landed in, once each;
//! 2. its open is the first usable price, its high and low the largest and
//!    smallest, its close a price of its latest second, its tick count the
//!    number of counted trades — exact repeat quotes (identical
//!    `(exchange_timestamp, volume, widened_price)` with unchanged session
//!    extremes) refresh the quote without incrementing `tick_count`;
//! 3. the volumes of one timeframe's bars add up to what traded since the first
//!    usable tick, plus that tick's own day volume when it lies in the
//!    session's first bar (which is the only bar that can hold all of it).

#![no_main]

use std::collections::BTreeMap;

use libfuzzer_sys::fuzz_target;
use tickvault_common::feed::Feed;
use tickvault_common::price_precision::f32_to_f64_clean;
use tickvault_common::tick_types::ParsedTick;
use tickvault_trading::candles::aggregator_cell::{FeedStrategy, tick_price_is_sane};
use tickvault_trading::candles::live_candle_state::LiveCandleState;
use tickvault_trading::candles::multi_tf_aggregator::MultiTfAggregator;
use tickvault_trading::candles::tf_index::TfIndex;

/// 09:15:00 IST on a weekday, on the feed's IST clock, and the session length
/// kept clear of the close.
const OPEN: u32 = 1_756_000_000 - (1_756_000_000 % 86_400) + 33_300;
const SESSION_SECS: u32 = 22_000;
const SECURITY_ID: u64 = 52_175;
const SEGMENT_NSE_FNO: u8 = 2;

fn ticks(data: &[u8]) -> Vec<ParsedTick> {
    let Some((&salt, rest)) = data.split_first() else {
        return Vec::new();
    };
    let (mut at, mut volume) = (OPEN, 0u32);
    let mut out = Vec::new();
    for (i, raw) in rest.chunks_exact(9).enumerate() {
        let bits = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let price = if (i + usize::from(salt)) % 4 == 0 {
            f32::from_bits(bits)
        } else {
            (5 + bits % 9_000_000) as f32 / 100.0
        };
        at += u32::from(raw[4]);
        if at >= OPEN + SESSION_SECS {
            break;
        }
        volume = volume.max(u32::from_le_bytes([raw[5], raw[6], raw[7], raw[8]]));
        out.push(ParsedTick {
            security_id: SECURITY_ID,
            exchange_segment_code: SEGMENT_NSE_FNO,
            last_traded_price: price,
            exchange_timestamp: at,
            volume,
            ..ParsedTick::default()
        });
    }
    out
}

fuzz_target!(|data: &[u8]| {
    let ticks = ticks(data);
    let mut fold = MultiTfAggregator::new(FeedStrategy::default());
    let mut bars: Vec<(TfIndex, LiveCandleState)> = Vec::new();
    let mut prev_trade: Option<(u32, u32, u64)> = None;
    let mut usable: Vec<&ParsedTick> = Vec::with_capacity(ticks.len());
    for tick in &ticks {
        let stats = fold.consume_tick(
            Feed::Dhan,
            tick,
            Some(u64::from(tick.volume)),
            |_, _, _, tf, bar| bars.push((tf, bar)),
        );
        let sane = tick_price_is_sane(tick);
        assert_eq!(
            stats.folded(),
            sane,
            "folded() must match tick_price_is_sane"
        );
        let key = sane.then(|| {
            (
                tick.exchange_timestamp,
                tick.volume,
                f32_to_f64_clean(tick.last_traded_price).to_bits(),
            )
        });
        let expected_repeat = key.is_some() && prev_trade == key;
        assert_eq!(
            stats.repeat_quote, expected_repeat,
            "repeat_quote mismatch for tick {tick:?}"
        );
        if let Some(k) = key
            && !expected_repeat
        {
            prev_trade = Some(k);
            usable.push(tick);
        }
    }
    fold.force_seal_all(|_, _, _, tf, bar| bars.push((tf, bar)));
    for tf in TfIndex::ALL {
        let mut expected: BTreeMap<u32, Vec<&ParsedTick>> = BTreeMap::new();
        for tick in &usable {
            let since_open = tick.exchange_timestamp - OPEN;
            let bucket = tick.exchange_timestamp - since_open % tf.seconds_per_bucket();
            expected.entry(bucket).or_default().push(tick);
        }
        let got: Vec<&LiveCandleState> = bars
            .iter()
            .filter(|(t, _)| *t == tf)
            .map(|(_, bar)| bar)
            .collect();
        let starts: Vec<u32> = got.iter().map(|b| b.bucket_start_ist_secs).collect();
        assert_eq!(
            starts,
            expected.keys().copied().collect::<Vec<_>>(),
            "{tf:?}"
        );
        for (bar, folded) in got.iter().zip(expected.values()) {
            let prices: Vec<f64> = folded
                .iter()
                .map(|t| f32_to_f64_clean(t.last_traded_price))
                .collect();
            let last = folded[folded.len() - 1].exchange_timestamp;
            assert_eq!(bar.open, prices[0], "{tf:?} open");
            assert_eq!(bar.high, prices.iter().copied().fold(f64::MIN, f64::max));
            assert_eq!(bar.low, prices.iter().copied().fold(f64::MAX, f64::min));
            assert!(
                folded
                    .iter()
                    .zip(&prices)
                    .any(|(t, p)| t.exchange_timestamp == last && *p == bar.close),
                "{tf:?} close {} is no price of second {last}",
                bar.close
            );
            assert_eq!(bar.tick_count as usize, folded.len(), "{tf:?} ticks");
        }
        if let (Some(first), Some(last)) = (usable.first(), usable.last()) {
            let in_first_bar = first.exchange_timestamp - OPEN < tf.seconds_per_bucket();
            let before = if in_first_bar { 0 } else { first.volume };
            assert_eq!(
                got.iter().map(|b| b.volume).sum::<u64>(),
                u64::from(last.volume - before),
                "{tf:?} volume"
            );
        }
    }
});
