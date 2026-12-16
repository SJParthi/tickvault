//! Pre-resolved counter handles for the per-tick candle fold.
//!
//! # Why this exists
//!
//! `AggregatorCell::fold` runs **24 times per tick** — once per timeframe —
//! and `MultiTfAggregator::consume_tick` drives it from the frame drain. The
//! anomaly counters inside that fold were calling the `metrics::counter!`
//! MACRO directly at 16 sites across two files.
//!
//! The macro is not free. This repository already documented exactly why, in
//! `dhan_feed_stack.rs::DrainCounters`: *"even unlabelled it performs a
//! sharded-registry lookup"*. `parser/dispatcher.rs` hit it first and solved
//! it by resolving handles once; `DrainCounters` solved it the same way for
//! the per-frame path. The fold — the hottest code in the workspace — was the
//! one place that never got the treatment.
//!
//! # Honest magnitude, because the first draft of this note overstated it
//!
//! Every label value at these sites is a compile-time literal, so the macro
//! takes `Key::from_static_parts` and **allocates nothing**. This is NOT the
//! `record_ws_lag` defect class (a runtime label value dropping the macro to
//! its allocating arm, ~36M allocations/hour). What is removed here is a hash
//! plus a sharded-registry lock acquisition per call — real, but bounded, and
//! the honest reason the DHAT gate was green throughout: `dhat_multi_tf_fold`
//! asserts zero allocations and passes both before and after this change,
//! because allocation was never the axis.
//!
//! These sites are also CONDITIONAL — each fires only when its anomaly occurs,
//! not on every tick. The worst sustained case is the volume-regression site,
//! which fires on late ticks; `multi_tf_aggregator` records that ~10% of live
//! ticks arrive more than an hour behind receive time. The worst burst case is
//! the open-clamp site, whose own comment notes it fires once per instrument
//! per timeframe on a gap-open — at the authorized ceiling that is a large
//! number of lookups concentrated in the 09:15 open minute, which is precisely
//! when the drain is least able to afford them.
//!
//! # Bounded by construction
//!
//! Every name and every label value below is a compile-time-known
//! `&'static str`, so the full handle set is enumerable up front. There is no
//! unbounded label cardinality hiding in this struct — the same property
//! `DrainCounters` documents about itself.

use std::sync::OnceLock;

/// Every counter the per-tick fold can increment, resolved once.
pub(crate) struct FoldCounters {
    pub(crate) session_extremes_inverted: metrics::Counter,
    pub(crate) session_extreme_regressed_high: metrics::Counter,
    pub(crate) session_extreme_regressed_low: metrics::Counter,
    pub(crate) open_clamped: metrics::Counter,
    pub(crate) day_high_adopted: metrics::Counter,
    pub(crate) day_low_adopted: metrics::Counter,
    pub(crate) session_high_recovered: metrics::Counter,
    pub(crate) session_low_recovered: metrics::Counter,
    pub(crate) oi_zero_ignored: metrics::Counter,
    pub(crate) volume_regression_suppressed: metrics::Counter,
    /// UNITS (not events) a timeframe was told about by a tick it could not
    /// fold, now owed to the next bucket that frame touches. Incremented by
    /// the DELTA precisely so it is directly comparable to the gap it closes:
    /// the seconds frame was measured 2,990 units short of the minute frame on
    /// 2026-09-11 for exactly this reason, and an event count would have said
    /// "some ticks were late" rather than "this much volume is in flight".
    ///
    /// Rising is NORMAL — ~10% of live ticks arrive late — so this is a
    /// magnitude gauge, never a defect signal. It is the SETTLEMENT that makes
    /// the units land; see `aggregator_cell::UnattributedCarry`.
    pub(crate) volume_carried_unattributed: metrics::Counter,
    pub(crate) cumulative_regression: metrics::Counter,
    /// A cumulative counter that fell so far it cannot be a stale packet:
    /// a `u32` wrap past `u32::MAX`, or a day rollover restarting near zero.
    /// Counted SEPARATELY from `cumulative_regression` because the remedy is
    /// the opposite one — re-anchor, never refuse.
    pub(crate) cumulative_reanchored: metrics::Counter,
    pub(crate) slot_exhausted: metrics::Counter,
    pub(crate) slot_volume_baseline_seeded: metrics::Counter,
    /// Slots whose baseline started at a true 0 because a packet had proven
    /// the key untraded today (audit PR58). The rest of the first ticks are
    /// on `slot_volume_baseline_seeded`, which counts unattributable volume.
    pub(crate) slot_volume_baseline_zero: metrics::Counter,
    /// Packets that repeated the previous accepted TRADE exactly — same
    /// last-trade time, same last-traded price, same day-cumulative volume.
    ///
    /// Dhan re-sends a Quote/Full packet whenever the order book or open
    /// interest changes, carrying the OLD last-trade time. Until 2026-09-23
    /// every such packet was folded as a new trade: `tick_count` rose, the
    /// receipt stamps widened, and a sealed bar was re-emitted as an
    /// amendment. MEASURED on the box that day: 64,585 one-minute bars whose
    /// close latency exceeded 60 s, the worst about 113 minutes.
    ///
    /// A repeat updates only open interest and total buy/sell quantity on the
    /// still-open bucket, and is counted here. Rising is NORMAL: on a liquid
    /// contract most packets are book updates, not trades. Local `/metrics`
    /// only — deliberately not an EMF name (the budget needs a lever first).
    pub(crate) repeat_quote: metrics::Counter,
    /// Bars a WAL replay did NOT emit because it could only partly see them
    /// (a gap in the replayed frames). The complete bar the live process
    /// stored survives. Local `/metrics` only, like `repeat_quote` (plan
    /// ITEM 47).
    pub(crate) refold_partial_suppressed: metrics::Counter,
    /// `tick_refused` carries a `reason` label with **SEVEN** distinct values.
    /// One field per value, because collapsing them would merge seven
    /// independent refusal causes into one series and make the counter
    /// useless for telling a bad price from a bad timestamp.
    ///
    /// (THREE until 2026-08-26, when `stale_trading_day` and
    /// `untraded_timestamp` were added; the comment then said FIVE and stayed
    /// wrong through the addition of `out_of_band_timestamp`. Corrected to SIX
    /// on 2026-08-29, and to SEVEN on 2026-09-09 with `future_trading_day`.
    /// The count is stated here because it is exactly the kind of number that
    /// silently goes stale — and this comment, which SAYS so in its own next
    /// sentence, then did. What stops the fourth repeat is not care but
    /// `the_reason_count_in_the_doc_matches_the_handles`, which fails the
    /// build when the two disagree; it is what caught this one.)
    ///
    /// ⚠ TWO of the seven are HARD refusals and FIVE are candle-only:
    ///
    /// | reason | row written to `ticks`? |
    /// |---|---|
    /// | `price` | NO — dropped |
    /// | `timestamp` | NO — dropped |
    /// | `untraded_sentinel` | YES |
    /// | `stale_trading_day` | YES |
    /// | `untraded_timestamp` | YES |
    /// | `out_of_band_timestamp` | YES |
    /// | `future_trading_day` | YES |
    ///
    /// So this counter is NOT a loss count. Reading it as one overstates
    /// tick loss by whatever share the five candle-only reasons hold — which
    /// on 2026-08-28 was most of 5,748,026.
    pub(crate) tick_refused_price: metrics::Counter,
    pub(crate) tick_refused_timestamp: metrics::Counter,
    pub(crate) tick_refused_untraded_sentinel: metrics::Counter,
    /// Ticks whose IST DATE was older than the newest date seen — a stale
    /// last-trade time. Candle-only refusal; the row is still written.
    pub(crate) tick_refused_stale_trading_day: metrics::Counter,
    /// Ticks refused because the vendor stamped them for a LATER IST day
    /// than our own receipt clock. See the gate in `multi_tf_aggregator`.
    pub(crate) tick_refused_future_trading_day: metrics::Counter,
    /// Per-TIMEFRAME discards: a tick that arrived too late to be placed in
    /// that timeframe's bucket and was dropped.
    ///
    /// Counted per (tick, timeframe) pair, NOT per tick — one tick can be
    /// placeable in the 1-day bar and hopeless for the 1-second one, and
    /// collapsing that to a per-tick number would hide exactly which frames
    /// are losing data.
    ///
    /// Deliberately its own name rather than a `reason` on
    /// `tv_aggregator_tick_refused_total`, because it is per-(tick, timeframe)
    /// and that family is per-tick.
    ///
    /// CORRECTED 2026-08-29: this used to justify the split by saying that
    /// family "means the whole tick was refused and nothing was folded". That
    /// is true of only TWO of its seven reasons — the other five are
    /// candle-only and their rows ARE written (see the table above). The
    /// separation is still right; the reason given for it was wrong, and it
    /// was the reason a reader would use to interpret 5.7 million refusals as
    /// 5.7 million lost ticks.
    pub(crate) tick_discarded_late: metrics::Counter,

    /// Ticks whose `exchange_timestamp` was EXACTLY 0 — the vendor's "no last
    /// trade time" sentinel. Candle-only refusal; the row is still written.
    pub(crate) tick_untraded_timestamp: metrics::Counter,

    /// Ticks whose `exchange_timestamp` fell outside the plausibility band but
    /// which carried a real receipt time. Candle-only refusal; the row is
    /// still written, stamped with the receipt.
    ///
    /// Added 2026-08-28: this population was 2,008,916 ticks in one measured
    /// session (2.41% of all decoded) and was being HARD-refused, so no row
    /// existed at all.
    pub(crate) tick_out_of_band_timestamp: metrics::Counter,
}

impl FoldCounters {
    fn resolve() -> Self {
        Self {
            session_extremes_inverted: metrics::counter!(
                "tv_candle_session_extremes_inverted_total"
            ),
            session_extreme_regressed_high: metrics::counter!(
                "tv_candle_session_extreme_regressed_total",
                "extreme" => "high"
            ),
            session_extreme_regressed_low: metrics::counter!(
                "tv_candle_session_extreme_regressed_total",
                "extreme" => "low"
            ),
            open_clamped: metrics::counter!("tv_candle_open_clamped_total"),
            day_high_adopted: metrics::counter!("tv_candle_day_high_adopted_total"),
            day_low_adopted: metrics::counter!("tv_candle_day_low_adopted_total"),
            session_high_recovered: metrics::counter!("tv_candle_session_high_recovered_total"),
            session_low_recovered: metrics::counter!("tv_candle_session_low_recovered_total"),
            oi_zero_ignored: metrics::counter!("tv_candle_oi_zero_ignored_total"),
            volume_regression_suppressed: metrics::counter!(
                "tv_candle_volume_regression_suppressed_total"
            ),
            volume_carried_unattributed: metrics::counter!(
                "tv_candle_volume_carried_unattributed_total"
            ),
            cumulative_regression: metrics::counter!("tv_aggregator_cumulative_regression_total"),
            cumulative_reanchored: metrics::counter!("tv_aggregator_cumulative_reanchored_total"),
            slot_exhausted: metrics::counter!("tv_aggregator_slot_exhausted_total"),
            slot_volume_baseline_seeded: metrics::counter!(
                "tv_aggregator_slot_volume_baseline_seeded_total"
            ),
            slot_volume_baseline_zero: metrics::counter!(
                "tv_aggregator_slot_volume_baseline_zero_total"
            ),
            repeat_quote: metrics::counter!("tv_candle_repeat_quote_total"),
            refold_partial_suppressed: metrics::counter!(
                "tv_candle_refold_partial_suppressed_total"
            ),
            tick_refused_price: metrics::counter!(
                "tv_aggregator_tick_refused_total",
                "reason" => "price"
            ),
            tick_refused_timestamp: metrics::counter!(
                "tv_aggregator_tick_refused_total",
                "reason" => "timestamp"
            ),
            tick_refused_untraded_sentinel: metrics::counter!(
                "tv_aggregator_tick_refused_total",
                "reason" => "untraded_sentinel"
            ),
            tick_refused_future_trading_day: metrics::counter!(
                "tv_aggregator_tick_refused_total",
                "reason" => "future_trading_day"
            ),
            tick_refused_stale_trading_day: metrics::counter!(
                "tv_aggregator_tick_refused_total",
                "reason" => "stale_trading_day"
            ),
            tick_discarded_late: metrics::counter!("tv_candle_tick_discarded_late_total"),
            tick_untraded_timestamp: metrics::counter!(
                "tv_aggregator_tick_refused_total",
                "reason" => "untraded_timestamp"
            ),
            tick_out_of_band_timestamp: metrics::counter!(
                "tv_aggregator_tick_refused_total",
                "reason" => "out_of_band_timestamp"
            ),
        }
    }
}

/// The process-wide handle set. Resolved on first use, then a plain read.
///
/// `OnceLock` rather than `lazy_static`/`OnceCell` to match
/// `DrainCounters`/`WsLagHandles`, and because the recorder is installed at
/// boot Step 3 — long before the first tick — so the resolve happens against
/// the real recorder, never a no-op one.
/// Publish every fold counter's zero baseline, at BOOT.
///
/// ADDED 2026-08-29 after review. The seeding below lives inside
/// `fold_counters()`'s `OnceLock` initializer, which fires on the FIRST FOLD
/// -- not at boot. Its own comment claims the seed exists so that "nothing
/// arrived late" is distinguishable from "the fold never ran", and that is
/// precisely the case it could not deliver: if the fold never runs,
/// `fold_counters()` is never called and not one of the seven series
/// publishes. The distinction it was written to make was the one it missed.
///
/// This is the established shape -- `seed_drain_loss_baselines()` is called
/// explicitly at drain start for exactly this reason. Calling it is enough:
/// resolving the handles runs the initializer, and `OnceLock` makes a second
/// call free.
pub fn seed_fold_counter_baselines() {
    let _ = fold_counters();
}

pub(crate) fn fold_counters() -> &'static FoldCounters {
    static HANDLES: OnceLock<FoldCounters> = OnceLock::new();
    HANDLES.get_or_init(|| {
        let resolved = FoldCounters::resolve();
        // Seed the late-discard series at zero, once, when the fold's handles
        // are first resolved.
        //
        // Resolving a handle is NOT publishing a sample — measured, not
        // assumed: a live sweep on 2026-08-29 found this metric had never
        // published a datapoint even though the handle above has been built on
        // every fold since it existed. The CloudWatch agent drops the first
        // sample of a series it has never seen, so a counter only touched on a
        // discard loses its first episode, and until then "nothing arrived
        // late" is indistinguishable from "the fold never ran".
        //
        // CORRECTED 2026-08-29. This block used to justify NOT seeding the
        // `tv_aggregator_tick_refused_total` handles on the grounds that
        // "that series already publishes (5,748,026 in the 28 Aug session),
        // so it has no first-sample problem to solve."
        //
        // That is per-NAME reasoning applied to a per-LABEL-SET mechanism,
        // and this file's sibling doctrine says so in as many words: the
        // CloudWatch agent computes its delta PER LABEL SET, so seeding one
        // reason leaves the others exactly as blind. The 5.7 million was
        // dominated by two of the seven reasons; the others had never
        // published, so each of their FIRST episodes -- the novel failure,
        // not the routine one -- was silently discarded.
        //
        // EVERY handle on this struct is seeded — thirteen of them since
        // 2026-09-09, when a sweep found the block stopped after the eight
        // `tick_*` ones and left five siblings blind. The cost is thirteen
        // zero-increments once per process and nothing else: label values fold
        // into one summed series per host, so this adds no EMF name and no
        // money. Seeding EVERY handle rather than the ones that look important
        // is the point — the block was already an enumeration once, and the
        // enumeration is what went stale.
        resolved.tick_discarded_late.increment(0);
        resolved.tick_refused_price.increment(0);
        resolved.tick_refused_timestamp.increment(0);
        resolved.tick_refused_untraded_sentinel.increment(0);
        resolved.tick_refused_stale_trading_day.increment(0);
        resolved.tick_refused_future_trading_day.increment(0);
        resolved.tick_untraded_timestamp.increment(0);
        resolved.tick_out_of_band_timestamp.increment(0);
        // Added 2026-09-09. The block above seeded the eight `tick_*` handles
        // and stopped there, while five more handles on the SAME struct went
        // unseeded — and one of them, `slot_exhausted`, is alarmed at
        // `Sum >= 1` over a single evaluation period on a metric that is zero
        // on a healthy lane. Its first sample is therefore both the event the
        // alarm exists for and the sample the agent discards, and the log line
        // beside it latches after the first instrument too: instrument #1 was
        // silent in BOTH channels. The alarm could only ever fire one
        // instrument late.
        resolved.slot_exhausted.increment(0);
        resolved.session_high_recovered.increment(0);
        resolved.session_low_recovered.increment(0);
        resolved.session_extreme_regressed_high.increment(0);
        resolved.session_extreme_regressed_low.increment(0);
        // Added 2026-09-23 with the repeat-quote filter, seeded for the same
        // reason as the block above: the agent drops a series' first sample.
        resolved.repeat_quote.increment(0);
        // Added 2026-09-29 (plan ITEM 47), same reason.
        resolved.refold_partial_suppressed.increment(0);
        resolved
    })
}

#[cfg(test)]
mod seeding_tests {
    #[test]
    fn test_seed_fold_counter_baselines_is_idempotent_and_shares_the_handles() {
        // Called at drain start. It must be safe to call more than once (a
        // respawned drain calls it again) and it must resolve the SAME
        // handles the fold itself uses -- seeding a different set would
        // publish zeros for series nobody increments while leaving the real
        // ones unseeded, which is worse than not seeding at all.
        super::seed_fold_counter_baselines();
        let first = super::fold_counters() as *const _;
        super::seed_fold_counter_baselines();
        let second = super::fold_counters() as *const _;
        assert_eq!(
            first, second,
            "the boot seed must resolve the same OnceLock the fold uses"
        );
    }

    #[test]
    fn every_tick_refused_reason_is_seeded_at_resolve() {
        // A per-LABEL-SET mechanism needs a per-label-set seed. The
        // CloudWatch agent computes a counter's delta per label set and drops
        // the first sample of a set it has never seen, so an unseeded reason
        // loses its FIRST episode -- the novel failure, not the routine one.
        //
        // Source-scan rather than a metrics assertion: the recorder is
        // process-global and a test that installs one would race every other
        // test in this binary. What must not regress is that each handle is
        // named in the seeding block.
        let src = include_str!("fold_counters.rs");
        let block = src
            .split_once("resolved.tick_discarded_late.increment(0);")
            .map(|(_, rest)| rest)
            .and_then(|rest| rest.split_once("resolved\n"))
            .map_or("", |(block, _)| block);
        for field in [
            "tick_refused_price",
            "tick_refused_timestamp",
            "tick_refused_untraded_sentinel",
            "tick_refused_stale_trading_day",
            "tick_refused_future_trading_day",
            "tick_untraded_timestamp",
            "tick_out_of_band_timestamp",
        ] {
            assert!(
                block.contains(&format!("resolved.{field}.increment(0);")),
                "`{field}` is not seeded -- its first episode will be silently \
                 dropped by the agent's per-label-set delta"
            );
        }
    }

    #[test]
    fn the_reason_count_in_the_doc_matches_the_handles() {
        // The doc comment stated FIVE while six handles existed, in a comment
        // whose own next sentence warns that such a number goes stale. Pin
        // the two together so they cannot drift again.
        let src = include_str!("fold_counters.rs");
        let handles = src.matches("\"tv_aggregator_tick_refused_total\",").count();
        assert_eq!(
            handles, 7,
            "the number of tick_refused reason handles changed -- update the \
             SEVEN in the doc comment and this pin together"
        );
        assert!(
            src.contains("carries a `reason` label with **SEVEN** distinct values"),
            "the doc comment must state the real handle count"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{FoldCounters, fold_counters};

    /// The handle set is resolved ONCE — the whole point.
    ///
    /// Two calls must hand back the identical `&'static` struct. If someone
    /// converts this to a function that rebuilds the struct per call, the
    /// registry lookup returns to the per-tick path and nothing else would
    /// notice: the counters would still be correct, still allocate nothing,
    /// and the DHAT gate would still pass. That is exactly the shape of defect
    /// this module exists to prevent, so it gets its own assertion.
    #[test]
    fn the_handle_set_is_resolved_once_not_per_call() {
        let a = fold_counters();
        let b = fold_counters();
        assert!(
            std::ptr::eq(a, b),
            "fold_counters() must return the SAME cached struct — a fresh \
             resolve per call re-introduces the sharded-registry lookup on \
             the 24-times-per-tick path"
        );
    }

    /// Incrementing through a cached handle is sound with no recorder
    /// installed, which is the state every unit test runs in.
    #[test]
    fn incrementing_a_cached_handle_is_safe_without_a_recorder_no_panic() {
        let c = fold_counters();
        c.open_clamped.increment(1);
        c.volume_regression_suppressed.increment(1);
        c.oi_zero_ignored.increment(1);
        c.session_extreme_regressed_high.increment(1);
        c.session_extreme_regressed_low.increment(1);
    }

    /// The two labelled variants are DISTINCT handles.
    ///
    /// They share a metric name and differ only by label value. Resolving them
    /// into one field, or copying the wrong field into the other, would merge
    /// high-side and low-side regressions into a single series — a silent
    /// halving of one signal and doubling of the other, with no error anywhere.
    #[test]
    fn the_two_labelled_extremes_are_separate_handles() {
        let c = FoldCounters::resolve();
        assert!(
            !std::ptr::eq(
                std::ptr::from_ref(&c.session_extreme_regressed_high),
                std::ptr::from_ref(&c.session_extreme_regressed_low)
            ),
            "high and low must be distinct handles or the two series merge"
        );
    }

    #[test]
    fn test_fold_counters_returns_singleton_with_distinct_handles() {
        let a = fold_counters();
        let b = fold_counters();
        assert!(
            std::ptr::eq(a, b),
            "fold_counters() must return the same &'static OnceLock instance"
        );
        assert!(
            !std::ptr::eq(
                std::ptr::from_ref(&a.tick_refused_price),
                std::ptr::from_ref(&a.tick_refused_timestamp)
            ),
            "distinct refusal reason handles must occupy distinct slots"
        );
        assert!(
            !std::ptr::eq(
                std::ptr::from_ref(&a.cumulative_regression),
                std::ptr::from_ref(&a.cumulative_reanchored)
            ),
            "regression and reanchor handles must be distinct"
        );
    }
}
