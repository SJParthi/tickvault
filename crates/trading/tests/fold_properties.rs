//! Random-input attack on the per-minute candle fold.
//!
//! This is the other half of the operator's stated requirement — "each and
//! every one minute of high low tracking capturing" — and it is the surface a
//! 2026-08-25 permutation sweep already found a real defect in: the OPEN
//! bucket had no out-of-order guard on `close` while the SEALED path did, so
//! a reordered packet inside a still-open bucket overwrote `close` with an
//! EARLIER price. On the daily bar that window is the whole session, so any
//! reordered packet could rewrite the day's close.
//!
//! That defect was found by permuting inputs, which is exactly what a
//! property test does systematically rather than by hand. The central claim
//! here is therefore PERMUTATION INVARIANCE: within one bucket, the recorded
//! high and low must not depend on the order packets happened to arrive in.
//! Ticks reach us over a network that makes no ordering promise, and Dhan
//! publishes no sequence number, so arrival order is genuinely arbitrary.
//!
//! `close` is deliberately NOT permutation-invariant — it is defined by the
//! exchange timestamp, with last-write-wins inside one second — so it is
//! asserted against that definition instead.

use proptest::prelude::*;

use tickvault_common::feed::Feed;
use tickvault_common::price_precision::f32_to_f64_clean;
use tickvault_common::tick_types::ParsedTick;
use tickvault_trading::candles::aggregator_cell::{FeedStrategy, tick_price_is_sane};
use tickvault_trading::candles::live_candle_state::LiveCandleState;
use tickvault_trading::candles::multi_tf_aggregator::MultiTfAggregator;
use tickvault_trading::candles::tf_index::TfIndex;

/// One 1-minute bucket, so every generated tick folds into the same bar.
/// The aggregator gates on `exchange_timestamp % 86_400`, so this must be an
/// EPOCH second whose IST seconds-of-day lands in session, NOT a bare
/// seconds-of-day value. Using 33_300 directly put every tick in January 1970,
/// which the session gate refused — so the whole file reported "no bucket"
/// rather than testing the fold. The offsets keep the run inside one minute.
const BUCKET_BASE: u32 = 1_756_000_000 - (1_756_000_000 % 86_400) + 33_300;

fn tick(price: f32, ts_offset: u32, volume: u32, oi: u32, day_open: f32) -> ParsedTick {
    ParsedTick {
        security_id: 13,
        exchange_segment_code: 0,
        last_traded_price: price,
        exchange_timestamp: BUCKET_BASE + ts_offset,
        volume,
        open_interest: oi,
        day_open,
        ..ParsedTick::default()
    }
}

/// Prices including the corrupt shapes the parsers are proven to emit, plus
/// the subnormal that is finite, positive and in range yet still widens to
/// zero — the case `tick_price_is_sane` exists for.
/// A listed price: a whole number of paise from 0.05 to 89,999.99.
///
/// Built from an integer, not from an `f32` range: proptest 1.11's `f32`
/// range sampler can trip its own internal assertion
/// (`float_samplers.rs:466`, `self.low - result < self.intervals.step`) on
/// some seeds, which failed CI on an unrelated change (2026-10-03). An
/// exchange price is a paise multiple anyway, so nothing is lost.
fn listed_price() -> impl Strategy<Value = f32> {
    (5u32..9_000_000).prop_map(|paise| {
        // APPROVED: exact — every value below 2^24 is representable in f32.
        #[allow(clippy::cast_precision_loss)]
        let paise = paise as f32;
        paise / 100.0
    })
}

fn price() -> impl Strategy<Value = f32> {
    prop_oneof![
        70 => listed_price(),
        4 => Just(0.0f32),
        3 => Just(f32::NAN),
        3 => Just(f32::INFINITY),
        3 => Just(-1.0f32),
        3 => Just(f32::MIN_POSITIVE),
        3 => Just(f32::MAX),
    ]
}

/// Open interest, INCLUDING the absent sentinel at a real rate.
///
/// **Added 2026-08-26 after this suite caught a defect essentially by luck.**
/// The OI properties are entirely about `0` — the ABSENT sentinel a
/// Ticker-mode packet carries — and the generator drew OI from `0..5_000`,
/// so the sentinel appeared about once in five thousand ticks. CI hit it;
/// 60,000 local cases did not. A property whose subject the generator almost
/// never produces is a coin flip, not a test.
///
/// The weighting mirrors `price()` above, which already names the shapes that
/// matter instead of trusting a uniform range to find them.
fn open_interest() -> impl Strategy<Value = u32> {
    prop_oneof![
        // The absent sentinel: EVERY Ticker-mode packet carries it, and every
        // equity carries it always. Common in the feed, so common here.
        3 => Just(0u32),
        7 => 1u32..5_000,
    ]
}

/// A scenario's ticks, sharing ONE day-open.
///
/// `day_open` is a per-DAY constant for an instrument, not a per-tick value,
/// and generating it per tick was a harness error with real consequences: the
/// aggregator arms the day's FIRST bucket from `tick.day_open` (the operator's
/// 09:15 equilibrium open, `armed_for_day_open`), so a per-tick day-open makes
/// the bar depend on WHICH tick arrived first — and the permutation claim
/// below stops being a statement about the fold at all.
///
/// `0.0` is generated too: it is the documented absent sentinel, and it is
/// what every Ticker-mode instrument carries.
fn ticks() -> impl Strategy<Value = Vec<ParsedTick>> {
    (
        prop_oneof![3 => listed_price(), 1 => Just(0.0f32)],
        prop::collection::vec((price(), 0u32..59, 0u32..100_000, open_interest()), 1..24),
    )
        .prop_map(|(day_open, raw)| {
            raw.into_iter()
                .map(|(p, off, v, oi)| tick(p, off, v, oi, day_open))
                .collect()
        })
}

/// Folds a whole list through the REAL caller and returns the 1-minute slot.
///
/// Deliberately `MultiTfAggregator` and not `AggregatorCell` directly. The
/// cell's own doc says it plainly — *"The caller is responsible for
/// `tick_price_is_sane`; this function assumes a sane price so the check is
/// paid once per tick, not 21 times"* — so a harness that calls the cell
/// bypasses the gate and then reports the fold as accepting NaN. The first
/// version of this file did exactly that and produced six simultaneous
/// failures, which is the shape of a wrong harness rather than six defects.
///
/// Driving the aggregator tests the gate and the fold as the composition that
/// actually runs, which is also the only arrangement in which "an insane
/// price never reaches the bar" is a real claim.
fn fold_all(ts: &[ParsedTick]) -> Option<LiveCandleState> {
    let mut agg = MultiTfAggregator::new(FeedStrategy::default());
    for t in ts {
        agg.consume_tick(Feed::Dhan, t, Some(u64::from(t.volume)), |_, _, _, _, _| {});
    }
    agg.snapshot(Feed::Dhan, 13, 0, TfIndex::M1)
}

/// The same ticks with each day cumulative raised to the running maximum, so
/// none is STALE (audit L3, 2026-10-26).
///
/// A stale packet (a cumulative below one already accepted) never moves the
/// close or OI, so the two properties about which packet OWNS the close and
/// the OI only hold over packets that are not stale. The arrival order and
/// the timestamps are untouched; the stale rule is pinned by
/// `test_regression_stale_packet_never_moves_close_oi_or_book_totals`.
fn without_stale_packets(ts: &[ParsedTick]) -> Vec<ParsedTick> {
    let mut high_water = 0u32;
    ts.iter()
        .map(|t| {
            high_water = high_water.max(t.volume);
            ParsedTick {
                volume: high_water,
                ..*t
            }
        })
        .collect()
}

/// The prices that should actually reach the fold.
fn sane_prices(ts: &[ParsedTick]) -> Vec<f64> {
    ts.iter()
        .filter(|t| tick_price_is_sane(t))
        .map(|t| f32_to_f64_clean(t.last_traded_price))
        .collect()
}

/// The `open` the day's FIRST bar is armed with.
///
/// `armed_for_day_open` makes the first bucket of the day open at the
/// exchange-published `tick.day_open` — the operator's 09:15 equilibrium
/// price — rather than at the first tick's LTP. So that value is part of the
/// bar's range and the extremes must widen to include it.
///
/// This is the operator's own rule implemented inside the fold, and omitting
/// it from the expectation was the harness error that made this file's first
/// version report a defect that did not exist: one tick at 0.05 produced a
/// high of 81995.2, which is the day-open, correctly.
fn armed_open(ts: &[ParsedTick]) -> Option<f64> {
    let first = ts.iter().find(|t| tick_price_is_sane(t))?;
    let day_open = f32_to_f64_clean(first.day_open);
    Some(if day_open > 0.0 {
        day_open
    } else {
        f32_to_f64_clean(first.last_traded_price)
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// THE CENTRAL CLAIM. Arrival order must not change the recorded high or
    /// low. Ticks cross a network with no ordering promise and Dhan publishes
    /// no sequence number, so any dependence on order is a silent, unrepeatable
    /// error in the extremes the operator asked to capture.
    #[test]
    fn the_high_and_low_do_not_depend_on_arrival_order(
        ts in ticks(),
        seed in 0usize..1000,
    ) {
        let forward = fold_all(&ts);
        let mut shuffled = ts.clone();
        // A deterministic rotation-plus-reverse: no RNG, reproducible from the
        // shrunk input alone, and it reaches every cyclic order.
        let n = shuffled.len();
        shuffled.rotate_left(seed % n.max(1));
        if seed % 2 == 0 {
            shuffled.reverse();
        }
        let other = fold_all(&shuffled);

        let (Some(forward), Some(other)) = (forward, other) else {
            prop_assert!(forward.is_none() && other.is_none(), "one order opened a bucket and the other did not");
            return Ok(());
        };
        prop_assert_eq!(
            forward.high, other.high,
            "high moved with arrival order: {} vs {}", forward.high, other.high
        );
        prop_assert_eq!(
            forward.low, other.low,
            "low moved with arrival order: {} vs {}", forward.low, other.low
        );
    }

    /// The high IS the maximum sane price folded, and the low the minimum.
    /// Anything less is a lost extreme; anything more is invented.
    #[test]
    fn the_high_is_the_max_and_the_low_is_the_min_of_what_was_folded(ts in ticks()) {
        let got = fold_all(&ts);
        let sane = sane_prices(&ts);
        if sane.is_empty() {
            prop_assert!(got.is_none(), "a bucket opened with no sane price");
            return Ok(());
        }
        let Some(got) = got else {
            prop_assert!(false, "no bucket despite {} sane prices", sane.len());
            return Ok(());
        };
        // The day-armed open is part of the range — see `armed_open`.
        let mut want = sane.clone();
        if let Some(o) = armed_open(&ts) {
            want.push(o);
        }
        let want_high = want.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let want_low = want.iter().copied().fold(f64::INFINITY, f64::min);
        prop_assert_eq!(got.high, want_high, "high {} want {}", got.high, want_high);
        prop_assert_eq!(got.low, want_low, "low {} want {}", got.low, want_low);
    }

    /// The range contains the open and the close, which every consumer of a
    /// candle assumes and no consumer re-checks.
    #[test]
    fn the_bar_is_internally_consistent(ts in ticks()) {
        let Some(got) = fold_all(&ts) else { return Ok(()); };
        prop_assert!(got.low <= got.high, "low {} > high {}", got.low, got.high);
        prop_assert!(got.low <= got.close && got.close <= got.high,
            "close {} outside [{}, {}]", got.close, got.low, got.high);
        prop_assert!(got.low <= got.open && got.open <= got.high,
            "open {} outside [{}, {}]", got.open, got.low, got.high);
    }

    /// An insane price contributes NOTHING. NaN reaching `high` would make
    /// every later comparison false and freeze the extreme for the session —
    /// the absorbing-NaN class this repository was bitten by elsewhere.
    ///
    /// Exact repeat quotes — identical `(exchange_timestamp, volume,
    /// widened_price)` against the last non-stale accepted trade with
    /// unchanged session extremes — refresh quote fields without incrementing
    /// `tick_count`, so the expected count excludes them (Fuzz Issue #2420).
    #[test]
    fn an_insane_price_never_reaches_the_bar(ts in ticks()) {
        let mut agg = MultiTfAggregator::new(FeedStrategy::default());
        let mut prev_non_stale: Option<(u32, u32, u64)> = None;
        let mut expected_counted: usize = 0;
        for t in &ts {
            let stats = agg.consume_tick(
                Feed::Dhan,
                t,
                Some(u64::from(t.volume)),
                |_, _, _, _, _| {},
            );
            let sane = tick_price_is_sane(t);
            prop_assert_eq!(stats.folded(), sane, "folded() disagreed with tick_price_is_sane");
            let key = sane.then(|| {
                (
                    t.exchange_timestamp,
                    t.volume,
                    f32_to_f64_clean(t.last_traded_price).to_bits(),
                )
            });
            let expected_repeat = key.is_some() && prev_non_stale == key;
            prop_assert_eq!(
                stats.repeat_quote, expected_repeat,
                "repeat_quote mismatch for tick {:?}", t
            );
            if let Some(k) = key
                && !expected_repeat
            {
                expected_counted += 1;
                let is_stale = prev_non_stale.is_some_and(|(_, prev_vol, _)| k.1 < prev_vol);
                if !is_stale {
                    prev_non_stale = Some(k);
                }
            }
        }
        let Some(got) = agg.snapshot(Feed::Dhan, 13, 0, TfIndex::M1) else {
            prop_assert_eq!(expected_counted, 0, "no bucket despite counted sane ticks");
            return Ok(());
        };
        for v in [got.open, got.high, got.low, got.close] {
            prop_assert!(v.is_finite() && v > 0.0, "a bar field is {}", v);
        }
        prop_assert_eq!(
            got.tick_count as usize,
            expected_counted,
            "tick_count counts something other than the counted non-repeat ticks"
        );
    }

    /// The close is the price of the LATEST exchange timestamp, last-write-wins
    /// within one second. This is the half that is deliberately NOT
    /// order-invariant, and the 2026-08-25 defect was exactly its absence on
    /// the open-bucket path.
    #[test]
    fn the_close_belongs_to_the_latest_timestamp(ts in ticks()) {
        let ts = without_stale_packets(&ts);
        let Some(got) = fold_all(&ts) else { return Ok(()); };
        let sane: Vec<&ParsedTick> = ts.iter().filter(|t| tick_price_is_sane(t)).collect();
        if sane.is_empty() {
            return Ok(());
        }
        let latest = sane.iter().map(|t| t.exchange_timestamp).max().unwrap_or(0);
        prop_assert_eq!(got.close_ts_ist_secs, latest);
        // The close must be SOME tick carrying that timestamp.
        let candidates: Vec<f64> = sane
            .iter()
            .filter(|t| t.exchange_timestamp == latest)
            .map(|t| f32_to_f64_clean(t.last_traded_price))
            .collect();
        prop_assert!(
            candidates.contains(&got.close),
            "close {} is not any price at the latest timestamp {:?}",
            got.close, candidates
        );
    }

    /// Volume within a bucket only ever widens. A stale packet carries a
    /// smaller day-cumulative, and letting it drag the bar down moves volume
    /// BETWEEN buckets rather than leaving it where it traded.
    #[test]
    fn bucket_volume_never_regresses(ts in ticks()) {
        let mut agg = MultiTfAggregator::new(FeedStrategy::default());
        let mut last = 0u64;
        for t in &ts {
            agg.consume_tick(Feed::Dhan, t, Some(u64::from(t.volume)), |_, _, _, _, _| {});
            let Some(now) = agg.snapshot(Feed::Dhan, 13, 0, TfIndex::M1).map(|s| s.volume) else { continue; };
            prop_assert!(now >= last, "volume fell {} -> {}", last, now);
            last = now;
        }
    }

    /// Open interest: last NON-ZERO wins. Zero is the absent sentinel — a
    /// Ticker packet has no OI field and an equity never has one — so a newer
    /// blank packet must not erase a real reading from earlier in the bucket.
    #[test]
    fn a_blank_open_interest_never_erases_a_real_one(ts in ticks()) {
        let ts = without_stale_packets(&ts);
        let Some(got) = fold_all(&ts) else { return Ok(()); };
        let any_real_oi = ts
            .iter()
            .any(|t| tick_price_is_sane(t) && t.open_interest != 0);
        if any_real_oi {
            prop_assert_ne!(got.oi, 0, "a real open interest was erased by a blank one");
        }
    }

    /// Folding the same ticks twice gives the same bar. A fold that depended
    /// on process state would make a replayed session disagree with the live
    /// one, which is what the cross-verification compares.
    #[test]
    fn folding_the_same_ticks_twice_gives_the_same_bar(ts in ticks()) {
        let (Some(a), Some(b)) = (fold_all(&ts), fold_all(&ts)) else { return Ok(()); };
        prop_assert_eq!(a.open, b.open);
        prop_assert_eq!(a.high, b.high);
        prop_assert_eq!(a.low, b.low);
        prop_assert_eq!(a.close, b.close);
        prop_assert_eq!(a.volume, b.volume);
        prop_assert_eq!(a.tick_count, b.tick_count);
    }

    /// It never panics, on any interleaving of any of these shapes.
    #[test]
    fn it_never_panics(ts in ticks()) {
        let _ = fold_all(&ts);
    }
}

// ---------------------------------------------------------------------------
// R6 (2026-10-01): the OPEN is ordered by trade time, the mirror of the close.
// ---------------------------------------------------------------------------

/// 10:00:00 IST of the same day as [`BUCKET_BASE`]. NOT the day's first
/// session bucket, so the official-open arm can never reach it.
///
/// Needed because at [`BUCKET_BASE`] (09:15) every scenario with a usable
/// shared `day_open` opens PINNED at that official open, and the trade-ordered
/// arm the open properties are about would run only in the `day_open = 0`
/// quarter of cases. Half the cases here run at 10:00, where it always runs.
const TEN_AM_BASE: u32 = BUCKET_BASE + 2_700;

fn tick_based(
    base: u32,
    price: f32,
    ts_offset: u32,
    volume: u32,
    oi: u32,
    day_open: f32,
) -> ParsedTick {
    let mut t = tick(price, ts_offset, volume, oi, day_open);
    t.exchange_timestamp = base + ts_offset;
    t
}

/// A shared `day_open` that is the absent sentinel half the time.
fn shared_day_open() -> impl Strategy<Value = f32> {
    prop_oneof![1 => listed_price(), 1 => Just(0.0f32)]
}

/// One bucket's ticks at 09:15 or 10:00 (even odds), offsets free to repeat,
/// so the same-second tie rule is exercised too.
fn open_ticks() -> impl Strategy<Value = Vec<ParsedTick>> {
    (
        prop_oneof![Just(BUCKET_BASE), Just(TEN_AM_BASE)],
        shared_day_open(),
        prop::collection::vec((price(), 0u32..59, 0u32..100_000, open_interest()), 1..24),
    )
        .prop_map(|(base, day_open, raw)| {
            raw.into_iter()
                .map(|(p, off, v, oi)| tick_based(base, p, off, v, oi, day_open))
                .collect()
        })
}

/// As [`open_ticks`], but every tick carries a DISTINCT exchange second, so
/// the earliest trade is unique and the open cannot depend on arrival order.
fn open_ticks_distinct_seconds() -> impl Strategy<Value = Vec<ParsedTick>> {
    (1usize..24)
        .prop_flat_map(|n| {
            (
                prop_oneof![Just(BUCKET_BASE), Just(TEN_AM_BASE)],
                shared_day_open(),
                prop::collection::vec((price(), 0u32..100_000, open_interest()), n),
                prop::sample::subsequence((0u32..59).collect::<Vec<u32>>(), n).prop_shuffle(),
            )
        })
        .prop_map(|(base, day_open, raw, offsets)| {
            raw.into_iter()
                .zip(offsets)
                .map(|((p, v, oi), off)| tick_based(base, p, off, v, oi, day_open))
                .collect()
        })
}

/// `Some(official open)` when the bar must open pinned at the exchange's day
/// open: the 09:15 bucket, with the shared `day_open` usable.
fn pinned_open(ts: &[ParsedTick]) -> Option<f64> {
    let first = ts.iter().find(|t| tick_price_is_sane(t))?;
    if first.exchange_timestamp - (first.exchange_timestamp % 60) != BUCKET_BASE {
        return None;
    }
    let day_open = f32_to_f64_clean(first.day_open);
    (day_open > 0.0).then_some(day_open)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// The open belongs to the EARLIEST trade, exactly as the close belongs
    /// to the latest — unless it is the official day open, which is pinned.
    ///
    /// Within one second the FIRST arrival keeps the open (the guard is
    /// strictly earlier), the mirror of the close's last-write-wins.
    #[test]
    fn the_open_belongs_to_the_earliest_timestamp(ts in open_ticks()) {
        let Some(got) = fold_all(&ts) else { return Ok(()); };
        if let Some(official) = pinned_open(&ts) {
            prop_assert_eq!(got.open, official, "the official open is pinned");
            prop_assert_eq!(got.open_ts_ist_secs, 0);
            return Ok(());
        }
        let sane: Vec<&ParsedTick> = ts.iter().filter(|t| tick_price_is_sane(t)).collect();
        let Some(earliest) = sane.iter().map(|t| t.exchange_timestamp).min() else {
            prop_assert!(false, "a bucket opened with no sane price");
            return Ok(());
        };
        prop_assert_eq!(got.open_ts_ist_secs, earliest);
        // The FIRST sane arrival carrying that second.
        let want = sane
            .iter()
            .find(|t| t.exchange_timestamp == earliest)
            .map(|t| f32_to_f64_clean(t.last_traded_price));
        prop_assert_eq!(Some(got.open), want, "open is not the first arrival at the earliest second");
    }

    /// With distinct exchange seconds, the open does not depend on arrival
    /// order at all — the same rotate-plus-reverse permutation as the
    /// high/low claim above.
    #[test]
    fn the_open_does_not_depend_on_arrival_order_when_timestamps_are_distinct(
        ts in open_ticks_distinct_seconds(),
        seed in 0usize..1000,
    ) {
        let forward = fold_all(&ts);
        let mut shuffled = ts.clone();
        let n = shuffled.len();
        shuffled.rotate_left(seed % n.max(1));
        if seed % 2 == 0 {
            shuffled.reverse();
        }
        let other = fold_all(&shuffled);
        let (Some(forward), Some(other)) = (forward, other) else {
            prop_assert!(forward.is_none() && other.is_none(), "one order opened a bucket and the other did not");
            return Ok(());
        };
        prop_assert_eq!(
            forward.open.to_bits(), other.open.to_bits(),
            "open moved with arrival order: {} vs {}", forward.open, other.open
        );
        prop_assert_eq!(forward.open_ts_ist_secs, other.open_ts_ist_secs);
    }
}

/// Regression test pinning Fuzz Issue #2420's exact 29-byte `candle_fold` crash
/// input: Tick 0 and Tick 1 trade at the same second and cumulative volume with
/// different prices (`!repeat_quote`), while Tick 2 repeats Tick 1's exact
/// `(exchange_timestamp, volume, widened_price)` (`repeat_quote == true`), so
/// every timeframe bar must have `tick_count == 2`, exact OHLC, and exact volume.
#[test]
fn test_fuzz_issue_2420_repeat_quote_crash_input_regression() {
    const CRASH_INPUT: [u8; 29] = [
        104, 11, 0, 211, 61, 103, 170, 216, 30, 104, 3, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 241,
        216, 30, 0, 255,
    ];
    const OPEN: u32 = 1_756_000_000 - (1_756_000_000 % 86_400) + 33_300;
    const SESSION_SECS: u32 = 22_000;
    const SECURITY_ID: u64 = 52_175;
    const SEGMENT_NSE_FNO: u8 = 2;

    // Decode using the exact wire layout of `fuzz/fuzz_targets/candle_fold.rs`.
    let (&salt, rest) = CRASH_INPUT.split_first().expect("non-empty crash input");
    let (mut at, mut volume) = (OPEN, 0u32);
    let mut decoded = Vec::new();
    for (i, raw) in rest.chunks_exact(9).enumerate() {
        let bits = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let price = if (i + usize::from(salt)) % 4 == 0 {
            f32::from_bits(bits)
        } else {
            // APPROVED: exact — `5 + bits % 9_000_000` is below 2^24.
            #[allow(clippy::cast_precision_loss)]
            let paise = (5 + bits % 9_000_000) as f32;
            paise / 100.0
        };
        at += u32::from(raw[4]);
        if at >= OPEN + SESSION_SECS {
            break;
        }
        volume = volume.max(u32::from_le_bytes([raw[5], raw[6], raw[7], raw[8]]));
        decoded.push(ParsedTick {
            security_id: SECURITY_ID,
            exchange_segment_code: SEGMENT_NSE_FNO,
            last_traded_price: price,
            exchange_timestamp: at,
            volume,
            ..ParsedTick::default()
        });
    }
    assert_eq!(decoded.len(), 3, "29-byte crash input decodes to 3 ticks");
    assert_eq!(decoded[0].exchange_timestamp, OPEN + 103);
    assert_eq!(decoded[1].exchange_timestamp, OPEN + 103);
    assert_eq!(decoded[2].exchange_timestamp, OPEN + 103);
    let expected_cum_vol = u32::from_le_bytes([170, 216, 30, 104]);
    assert_eq!(decoded[0].volume, expected_cum_vol);
    assert_eq!(decoded[1].volume, expected_cum_vol);
    assert_eq!(decoded[2].volume, expected_cum_vol);

    let p0 = f32_to_f64_clean(decoded[0].last_traded_price);
    let p1 = f32_to_f64_clean(decoded[1].last_traded_price);
    let p2 = f32_to_f64_clean(decoded[2].last_traded_price);
    assert_ne!(p0.to_bits(), p1.to_bits());
    assert_eq!(p1.to_bits(), p2.to_bits());

    let mut fold = MultiTfAggregator::new(FeedStrategy::default());
    let mut bars: Vec<(TfIndex, LiveCandleState)> = Vec::new();
    let mut prev_trade: Option<(u32, u32, u64)> = None;
    let mut counted = Vec::new();
    for (idx, tick) in decoded.iter().enumerate() {
        let stats = fold.consume_tick(
            Feed::Dhan,
            tick,
            Some(u64::from(tick.volume)),
            |_, _, _, tf, bar| bars.push((tf, bar)),
        );
        assert!(stats.folded(), "tick {idx} must fold");
        let key = (
            tick.exchange_timestamp,
            tick.volume,
            f32_to_f64_clean(tick.last_traded_price).to_bits(),
        );
        let expected_repeat = prev_trade == Some(key);
        assert_eq!(
            stats.repeat_quote, expected_repeat,
            "tick {idx} repeat_quote mismatch"
        );
        if idx < 2 {
            assert!(!stats.repeat_quote, "tick {idx} must NOT be a repeat quote");
            prev_trade = Some(key);
            counted.push(tick);
        } else {
            assert!(
                stats.repeat_quote,
                "tick 2 MUST be suppressed as repeat quote"
            );
        }
    }
    assert_eq!(counted.len(), 2);
    fold.force_seal_all(|_, _, _, tf, bar| bars.push((tf, bar)));

    for tf in TfIndex::ALL {
        let tf_bars: Vec<&LiveCandleState> = bars
            .iter()
            .filter(|(t, _)| *t == tf)
            .map(|(_, b)| b)
            .collect();
        assert_eq!(tf_bars.len(), 1, "{tf:?} must seal exactly one bar");
        let bar = tf_bars[0];
        let expected_bucket = (OPEN + 103) - (103 % tf.seconds_per_bucket());
        assert_eq!(bar.bucket_start_ist_secs, expected_bucket, "{tf:?} bucket");
        assert_eq!(
            bar.tick_count, 2,
            "{tf:?} tick_count must exclude repeat quote"
        );
        assert_eq!(bar.open.to_bits(), p0.to_bits(), "{tf:?} open");
        assert_eq!(bar.high.to_bits(), p0.max(p1).to_bits(), "{tf:?} high");
        assert_eq!(bar.low.to_bits(), p0.min(p1).to_bits(), "{tf:?} low");
        assert_eq!(bar.close.to_bits(), p1.to_bits(), "{tf:?} close");
        let in_first_bar = 103 < tf.seconds_per_bucket();
        let expected_volume = if in_first_bar {
            u64::from(expected_cum_vol)
        } else {
            0
        };
        assert_eq!(bar.volume, expected_volume, "{tf:?} volume");
    }
}
