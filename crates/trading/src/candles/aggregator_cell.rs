//! Per-instrument multi-timeframe fold cell — REBUILT 2026-08-09.
//!
//! # Why this file exists again
//!
//! The original `aggregator_cell.rs` was HARD-DELETED on 2026-07-17 (stage-3
//! dead-WS sweep, PR #1638) because both live feeds had been retired and the
//! 21-TF tick aggregator had no tick input. The Dhan live main-feed WS is
//! REVIVED by the operator's dated 2026-08-09 authorization
//! (`websocket-connection-scope-lock.md`, "2026-08-09 — DHAN LIVE MAIN-FEED WS
//! REVIVAL AUTHORIZED"), so the tick→timeframe fold is needed again.
//!
//! This is a REBUILD, not a restoration. The differences from the deleted
//! shape are deliberate and each is load-bearing:
//!
//! | Deleted shape | This shape | Why |
//! |---|---|---|
//! | `[parking_lot::Mutex<LiveCandleState>; 21]` per instrument | plain `[LiveCandleState; 21]`, reached through `&mut self` | the fold has exactly ONE owner (the tick-consumer task). A lock that is never contended is pure cost — ~30 ns × 21 TF × every tick. Sharing is re-introduced by the caller (channel / `SealRing`), not by this type. |
//! | `Arc<AggregatorCell>` handed out of a `papaya::HashMap` | owned by value inside the container's slot table | same reason: no cross-thread sharing to make lock-free. |
//! | key `(security_id, segment_code)` | key `(feed, security_id, segment_code)` | I-P1-11 + the 2026-06-19 feed-in-key operator lock. See [`crate::candles::MultiTfAggregator`]. |
//! | ticks folded unconditionally | non-finite / non-positive / absurd LTP REFUSED at ingest | `f32_to_f64_clean` passes `NaN` straight through and the Dhan quote parser is PROVEN to emit `NaN` OHLC. `NaN` is absorbing under `>`/`<`, so ONE such packet poisons `high`/`low` for the rest of the bucket AND every downstream row. The same is true of an absurd-but-FINITE price (`f32::MAX` from a mangled frame) against a running-`max` `high` — bounded by `MAX_PLAUSIBLE_LTP` since 2026-08-15. Fail closed at ingest. |
//!
//! # What is preserved verbatim (do not "simplify" these)
//!
//! - **Sparsity.** [`LiveCandleState::is_uninitialised`] (`bucket_start_ist_secs
//!   == 0`) is the sentinel that makes an untouched bucket emit NOTHING. A
//!   dense engine that emitted an empty bar per (instrument × TF × bucket)
//!   would write ~808 M rows/day (~35,900 rows/s) against a ~5,000 rows/s
//!   ingest envelope. Sparse, it is ~46 M rows/day (~2,050 rows/s). Every
//!   seal path in this file returns `None` / emits nothing for an
//!   uninitialised slot.
//! - **Bucket alignment from `tick.exchange_timestamp`** (the WS LTT field,
//!   IST epoch seconds) — NEVER `Utc::now()` (`data-integrity.md`).
//! - **`f32_to_f64_clean` for every f32→f64 price widening** — `f64::from`
//!   produces IEEE-754 artifacts (`23925.65_f32` → `23925.650390625_f64`)
//!   that landed verbatim in `candles_1m` in 2026-05.
//! - **The volume contract**: `volume` is INCREMENTAL within the bucket,
//!   derived as `cumulative − bucket_start_cumulative`; the storage column
//!   contract (`shadow_seal_columns.rs`) depends on it.
//!
//! # Complexity
//!
//! [`AggregatorCell::consume_tick`] is O(1): one ordinal index into a fixed
//! array, a handful of scalar comparisons, no loop over data, no allocation.

use tickvault_common::constants::{
    CAS_WINDOW_CLOSE_SECS_OF_DAY_IST, EXCHANGE_SEGMENT_MCX_COMM, IST_UTC_OFFSET_NANOS,
    MAX_PLAUSIBLE_LTP,
};
use tickvault_common::price_precision::f32_to_f64_clean;
use tickvault_common::tick_types::ParsedTick;

use crate::candles::tf_index::fold_clock_ist_secs;
use crate::candles::{LiveCandleState, TF_COUNT, TfIndex};

// ---------------------------------------------------------------------------
// Late-tick policy — a PARAMETER, never hardcoded
// ---------------------------------------------------------------------------

/// What the cell does with a tick whose bucket is EARLIER than the open bucket
/// but equal to the MOST-RECENTLY sealed bucket (a 1-bucket-late arrival).
///
/// The pre-2026-07-17 engine carried this as per-feed DATA (one engine, a
/// per-feed value) rather than forked code, because the two feeds genuinely
/// differed. That shape did not survive the sweep, so it is rebuilt here and
/// taken as a parameter — no policy is baked into the fold.
///
/// **Default chosen by this rebuild: [`LatePolicy::Refold`]**
/// ([`FeedStrategy::DEFAULT`]). Rationale: the only feed authorized to
/// produce ticks today is Dhan (2026-08-09 revival), and Dhan's documented
/// behaviour — an LTT-09:15:59 tick physically arriving at 09:16:00 — is
/// exactly the 1-bucket-late case. Under `Discard` that tick's price would be
/// silently lost from the 09:15 bar. Under `Refold` the sealed bar's H/L/C is
/// corrected and re-emitted, and the QuestDB DEDUP key
/// `(ts, security_id, segment, feed)` UPSERTs it in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LatePolicy {
    /// Re-fold a 1-bucket-late tick into the just-sealed bucket's H/L/C and
    /// re-emit it for UPSERT. Never touches `open` / `volume` / `oi`.
    Refold,
    /// Drop the out-of-order tick; a sealed bar is immutable once emitted.
    Discard,
}

/// Per-feed fold policy. `Copy`, one enum field — a zero-cost stack argument
/// on the hot path. A future per-feed knob extends THIS struct; it never
/// forks the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeedStrategy {
    /// How a 1-bucket-late tick is handled. See [`LatePolicy`].
    pub late_policy: LatePolicy,
}

impl FeedStrategy {
    /// Re-fold 1-bucket-late ticks into their own bucket (see [`LatePolicy`]
    /// for why this is the rebuild's default).
    pub const REFOLD: Self = Self {
        late_policy: LatePolicy::Refold,
    };
    /// Never amend a sealed bar.
    pub const DISCARD: Self = Self {
        late_policy: LatePolicy::Discard,
    };
    /// The documented default of this rebuild — [`Self::REFOLD`].
    pub const DEFAULT: Self = Self::REFOLD;
}

impl Default for FeedStrategy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

// ---------------------------------------------------------------------------
// Price sanity — fail CLOSED at ingest
// ---------------------------------------------------------------------------

/// Returns `true` when a tick's last-traded price may be folded.
///
/// Accepts finite, strictly positive, AND below [`MAX_PLAUSIBLE_LTP`].
///
/// `NaN` and `±Inf` reach this point because [`f32_to_f64_clean`] deliberately
/// passes them through, and the Dhan quote parser is proven to emit both `NaN`
/// OHLC and negative LTP. `NaN` is absorbing under comparison, so a single
/// poisoned packet would leave `high`/`low` permanently wrong for the bucket
/// and write that row to QuestDB.
///
/// The CEILING closes the remaining half of that same hole (wired 2026-08-15;
/// `MAX_PLAUSIBLE_LTP` had been declared since Phase 0 with **zero references**
/// anywhere in the workspace — a named limit that enforced nothing). An
/// absurd-but-FINITE price from a mangled frame — `f32::MAX` ≈ 3.4e38 is the
/// worst case — passes `is_finite() && > 0.0` cleanly, and `high` is a running
/// `max`, so ONE such packet pins that bucket's high at 3.4e38 for the rest of
/// the minute and persists it. Refusing is one more comparison.
///
/// The check runs on the RAW `f32`, deliberately BEFORE any widening: passing
/// `f32::MAX` through [`f32_to_f64_clean`] first would yield `3.4028235e23`
/// (the documented buffer-truncation limit on [`TickPrices`]), still absurd but
/// 15 orders of magnitude off — the raw value is the honest one to bound.
///
/// The ceiling can NEVER reject a genuine quote: ₹10 crore is ~500× the
/// highest-priced real NSE instrument (MRF ≈ ₹1.5 lakh, SENSEX ≈ 80k), and it
/// is an absolute ceiling rather than a per-instrument band precisely so a
/// legitimate limit-up move is never dropped — the prime directive is to never
/// miss a real tick.
///
/// # Complexity
/// O(1) — three scalar comparisons, no allocation.
#[inline]
#[must_use]
pub fn tick_price_is_sane(tick: &ParsedTick) -> bool {
    let p = tick.last_traded_price;
    // The widened check is the load-bearing half (2026-08-25). A value can be
    // finite, positive and inside the ceiling and STILL widen to `0.0`:
    // `f32_to_f64_clean` formats through a 24-byte buffer and Rust's f32
    // `Display` never uses scientific notation, so anything whose plain
    // decimal rendering overflows it parses back as zero. `f32::MIN_POSITIVE`
    // is the headline case and it is a perfectly NORMAL float, which is why an
    // `is_normal()` gate would not have caught it. Pinned by
    // `test_tick_prices_subnormal_day_field_collapses_to_sentinel`.
    p.is_finite() && p > 0.0 && p <= MAX_PLAUSIBLE_LTP && f32_to_f64_clean(p) > 0.0
}

// ---------------------------------------------------------------------------
// Hoisted price widening — pay the f32→f64 conversion ONCE per tick
// ---------------------------------------------------------------------------

/// The three `f32`→`f64`-widened prices a fold needs, converted ONCE per tick.
///
/// [`f32_to_f64_clean`] is NOT a free cast — it round-trips through a shortest
/// decimal string (ryu format + parse, ~50 ns) to avoid IEEE-754 widening
/// artifacts. That cost is correct and non-negotiable, but it must be paid per
/// TICK, not per TIMEFRAME: the three source fields (`last_traded_price`,
/// `day_open`, `day_close`) are identical across all `TF_COUNT` timeframes, so
/// converting inside the fold multiplied one tick's conversion cost by
/// `TF_COUNT × 3` (72 at the current `TF_COUNT = 24`; the comment said 63 at
/// 21 until 2026-08-14, stale since the 2026-08-10 raise) — ~3.6 µs against the 100 ns/tick
/// hot-path budget, a ~31× overrun for zero added information.
///
/// Widening is applied here as the folds applied it: `day_open` / `day_close`
/// are widened only when strictly positive and stored as `0.0` otherwise.
/// `> 0.0` is false for `NaN`, so a poisoned field still collapses to the
/// `0.0` sentinel rather than propagating.
///
/// HONEST LIMIT (corrected 2026-08-10 — an earlier version of this comment
/// claimed the change was "bit-identical", which is FALSE). The guard tests
/// the CONVERTED value where the old fold tested the RAW one, and those are
/// NOT equivalent for every `f32`. [`f32_to_f64_clean`] formats through a
/// 24-byte stack buffer; Rust's `f32` `Display` never uses scientific
/// notation, so a positive subnormal (⪅ `1e-23`, e.g. `f32::MIN_POSITIVE`)
/// expands past that buffer, the write fails mid-way, and the truncated
/// decimal parses back to `0.0`. For such a value `raw > 0.0` is true while
/// `converted > 0.0` is false.
///
/// The resulting divergence is confined to that subnormal band and is, if
/// anything, the safer behaviour — a sub-`1e-23` "price" is not a real quote,
/// and treating it as absent beats adopting a garbage session open. It is
/// recorded here rather than smoothed over because the previous wording
/// asserted an identity a future reader would have trusted. Pinned by
/// `test_tick_prices_subnormal_day_field_collapses_to_sentinel`.
///
/// (Pre-existing and unchanged by this refactor: `f32::MAX` widens to
/// `3.4028235e23`, off by 15 orders of magnitude, for the same
/// buffer-truncation reason.)
///
/// # Complexity
/// O(1) — at most three conversions, no allocation, no loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TickPrices {
    /// Widened last-traded price. Always converted (the fold always needs it).
    pub last_traded_price: f64,
    /// Widened `day_open`, or `0.0` when absent / non-positive / `NaN`.
    pub day_open: f64,
    /// Widened `day_close`, or `0.0` when absent / non-positive / `NaN`.
    pub day_close: f64,
    /// Widened `day_high` when [`usable_exchange_price`] accepts it, else
    /// `None`. Widened once per tick here (plan ITEM DT, 2026-10-30) so the
    /// session-extreme check and every timeframe whose open bucket is the
    /// day's first adopt the same value without converting it again.
    pub day_high: Option<f64>,
    /// Widened `day_low`, same rule as [`Self::day_high`].
    pub day_low: Option<f64>,
}

impl TickPrices {
    /// Widens a tick's three fold-relevant prices once.
    ///
    /// # Complexity
    /// O(1) — no allocation, no loop.
    #[inline]
    #[must_use]
    pub fn from_tick(tick: &ParsedTick) -> Self {
        Self {
            last_traded_price: f32_to_f64_clean(tick.last_traded_price),
            // Both day fields go through the SAME gate the day extremes use.
            // `> 0.0` alone was the old test: it rejects NaN, but accepts
            // `+inf`, `f32::MAX` and subnormals — and `day_open` is stamped
            // into a bar's `open` AND `session_open`, `day_close` into
            // `prev_day_close`, so one mangled frame reached four persisted
            // columns. See `usable_exchange_price`.
            day_open: if usable_exchange_price(tick.day_open) {
                f32_to_f64_clean(tick.day_open)
            } else {
                0.0
            },
            day_close: if usable_exchange_price(tick.day_close) {
                f32_to_f64_clean(tick.day_close)
            } else {
                0.0
            },
            day_high: usable_exchange_price(tick.day_high).then(|| f32_to_f64_clean(tick.day_high)),
            day_low: usable_exchange_price(tick.day_low).then(|| f32_to_f64_clean(tick.day_low)),
        }
    }

    /// The same five values as [`Self::from_tick`], with `last_traded_price`
    /// already widened by the caller and the four day fields widened through
    /// the instrument's [`WidenMemo`], so a day field that repeats the last
    /// tick's bits (the day open and close all day, the day high and low
    /// between new extremes) costs one compare instead of a conversion.
    ///
    /// `last_traded_price` MUST be `f32_to_f64_clean(tick.last_traded_price)`.
    /// Equal to [`Self::from_tick`] for every tick and every memo state:
    /// pinned by `proptest_from_tick_memo_equals_from_tick`. One exception
    /// (2026-12-24): a packet whose `day_close` is TODAY's official close
    /// ([`close_field_is_todays`]) keeps yesterday's close, the last value
    /// widened, so a bar still open does not seal with a 0.0 % change.
    ///
    /// # Complexity
    /// O(1) — four memo probes, at most four conversions, no allocation.
    #[inline]
    #[must_use]
    pub(crate) fn from_tick_memo(
        tick: &ParsedTick,
        last_traded_price: f64,
        memo: &mut WidenMemo,
    ) -> Self {
        Self {
            last_traded_price,
            day_open: if usable_exchange_price(tick.day_open) {
                memo.widen(WidenMemo::DAY_OPEN, tick.day_open)
            } else {
                0.0
            },
            day_close: if !usable_exchange_price(tick.day_close) {
                0.0
            } else if close_field_is_todays(tick) && memo.held(WidenMemo::DAY_CLOSE) > 0.0 {
                memo.held(WidenMemo::DAY_CLOSE)
            } else {
                memo.widen(WidenMemo::DAY_CLOSE, tick.day_close)
            },
            day_high: if usable_exchange_price(tick.day_high) {
                Some(memo.widen(WidenMemo::DAY_HIGH, tick.day_high))
            } else {
                None
            },
            day_low: if usable_exchange_price(tick.day_low) {
                Some(memo.widen(WidenMemo::DAY_LOW, tick.day_low))
            } else {
                None
            },
        }
    }
}

/// One instrument's last widened day fields, keyed by their `f32` bits.
///
/// `f32_to_f64_clean` is a pure function of the `f32` bits, so a field whose
/// bits equal the last ones widened has the same widened value. The day open
/// and close repeat on every packet of a day, and the day high and low change
/// only on a new extreme, so on the live path almost every probe is a hit
/// (plan ITEM DT, 2026-10-30; measured before: about ten conversions a tick,
/// each a loop of software rounding on x86).
///
/// Invariant: `values[i] == f32_to_f64_clean(f32::from_bits(bits[i]))` for
/// every slot. The empty memo holds `+0.0` bits and `0.0`, which is
/// `f32_to_f64_clean(0.0)`, so it holds from construction.
///
/// # Complexity
/// O(1) per probe; 48 bytes per instrument; no allocation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WidenMemo {
    bits: [u32; 4],
    values: [f64; 4],
}

impl WidenMemo {
    /// Slot of `day_open`.
    pub(crate) const DAY_OPEN: usize = 0;
    /// Slot of `day_close`.
    pub(crate) const DAY_CLOSE: usize = 1;
    /// Slot of `day_high`.
    pub(crate) const DAY_HIGH: usize = 2;
    /// Slot of `day_low`.
    pub(crate) const DAY_LOW: usize = 3;

    /// An empty memo (every slot `+0.0`).
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            bits: [0; 4],
            values: [0.0; 4],
        }
    }

    /// The slot's last widened value, `0.0` when it has none.
    #[inline]
    fn held(&self, slot: usize) -> f64 {
        self.values.get(slot).copied().unwrap_or(0.0)
    }

    /// `f32_to_f64_clean(raw)`, from the memo when `raw` repeats the slot's
    /// last bits.
    #[inline]
    fn widen(&mut self, slot: usize, raw: f32) -> f64 {
        let bits = raw.to_bits();
        if let (Some(held), Some(value)) = (self.bits.get(slot), self.values.get(slot))
            && *held == bits
        {
            return *value;
        }
        let value = f32_to_f64_clean(raw);
        if let (Some(held), Some(stored)) = (self.bits.get_mut(slot), self.values.get_mut(slot)) {
            *held = bits;
            *stored = value;
        }
        value
    }
}

// ---------------------------------------------------------------------------
// ConsumeOutcome
// ---------------------------------------------------------------------------

/// Result of folding one tick into ONE timeframe slot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ConsumeOutcome {
    /// Folded into the open bucket (or opened the first bucket). Nothing to
    /// seal, nothing to emit.
    Updated,
    /// The tick crossed this timeframe's boundary: the previous bucket was
    /// drained out of the slot and a new bucket was opened holding this tick.
    /// The caller MUST persist `sealed_state`.
    Sealed {
        /// The bucket that just closed.
        sealed_state: LiveCandleState,
    },
    /// A 1-bucket-late tick re-folded the most-recently-sealed bucket's
    /// H/L/C ([`LatePolicy::Refold`] only). The caller MUST route
    /// `amended_state` through the SAME seal path so the writer UPSERTs that
    /// bar in place. Counts as amended, NOT discarded.
    AmendedLate {
        /// The corrected bar to UPSERT.
        amended_state: LiveCandleState,
    },
    /// The tick is ≥ 2 buckets late, or there is no amendable sealed bucket,
    /// or the policy is [`LatePolicy::Discard`]. Dropped; the caller counts it.
    DiscardLate,
}

// ---------------------------------------------------------------------------
// AggregatorCell
// ---------------------------------------------------------------------------

/// Per-instrument multi-timeframe candle state: one open bucket per
/// timeframe, plus the most-recently sealed bucket per timeframe for the
/// [`LatePolicy::Refold`] amend.
///
/// # Layout and RAM
///
/// `[LiveCandleState; TF_COUNT] × 2` + `[bool; TF_COUNT]` =
/// `24 × 128 × 2 + 24` ≈ **6.2 KB per instrument** (pinned by a
/// compile-time assertion below). At the 25,000-instrument slot ceiling that
/// is ~154 MB — real, budgeted against the 32 GiB r8g.xlarge host, and it
/// only materialises for instruments that actually tick (slots are allocated
/// on first sight, never pre-populated).
///
/// # Ownership
///
/// Single-owner by design (`&mut self`). There is no interior mutability and
/// no lock: the tick-consumer task owns the whole container. Cross-thread
/// hand-off happens downstream of the fold, through the `SealRing` / channel.
#[derive(Clone, Debug)]
pub struct AggregatorCell {
    /// Open bucket per timeframe, indexed by [`TfIndex::as_ordinal`].
    slots: [LiveCandleState; TF_COUNT],
    /// Most-recently sealed bucket per timeframe. The empty sentinel
    /// (`bucket_start_ist_secs == 0`) means "nothing amendable". Populated by
    /// an INTRADAY boundary seal and by [`Self::catch_up_seal`]; CLEARED by
    /// [`Self::force_seal`] so a previous-day bar can never be amended across
    /// the day boundary.
    last_sealed: [LiveCandleState; TF_COUNT],
    /// Per-timeframe "the next bucket this slot opens is the day's first bar"
    /// flag. When set, that bucket's `open` is the exchange-published
    /// `tick.day_open` (the official 09:15 equilibrium open) rather than the
    /// first tick's LTP. Set at construction and re-set by
    /// [`Self::force_seal`] (the day boundary); consumed on the open.
    armed_for_day_open: [bool; TF_COUNT],
    /// The highest exchange-published session HIGH this cell has observed
    /// TODAY, in raw wire `f32`. `0.0` = no baseline (boot, or just after a
    /// day-boundary [`Self::force_seal`]). Written ONLY by
    /// [`Self::observe_session_extremes`], once per TICK — never once per
    /// timeframe, because the comparison that gives it meaning is
    /// "did the session high move between two consecutive PACKETS".
    ///
    /// It is a HIGH-WATER MARK, not a last-seen value, and that distinction is
    /// load-bearing — see [`Self::observe_session_extremes`].
    last_seen_day_high: f32,
    /// Session LOW counterpart of [`Self::last_seen_day_high`] — a LOW-water
    /// mark, moving only downward within a day.
    last_seen_day_low: f32,
    /// LTT of the PREVIOUS packet this cell observed. `0` = none yet. This is
    /// the left endpoint of the interval a session-extreme delta describes,
    /// and it is what makes attribution exact rather than assumed.
    last_observed_ts: u32,
    /// The highest day-cumulative this timeframe has been TOLD ABOUT by a tick
    /// it could not fold. `0` = nothing outstanding. See [`UnattributedCarry`].
    ///
    /// An ABSOLUTE cumulative, deliberately not a delta. A delta has to be
    /// tracked against how much of it a later in-bucket fold happened to sweep
    /// up, and a stale packet sweeps only part of it — which is exactly how the
    /// first version of this carry lost 150 of 200 units in a case the hostile
    /// suite reproduced. An absolute high-water mark makes the settlement
    /// `volume = max(volume, carried_upto − bucket_start)`, which is idempotent
    /// and cannot double-count or half-count whatever the fold already did.
    carried_upto: [u64; TF_COUNT],
    /// Signed counterpart of [`Self::carried_upto`], carried alongside it so
    /// the net and the gross always count the SAME trades.
    carried_net: [i64; TF_COUNT],
    /// Set when a carried tick could not be classified, so the bar that
    /// finally receives the carry inherits the ignorance rather than reporting
    /// a confident net it never earned.
    carried_unclassified: [bool; TF_COUNT],
    /// Set on a CUMULATIVE-COUNTER RESTART, cleared when this frame next opens
    /// a bucket: "the previous bar's right endpoint is on an axis that no
    /// longer exists — do not chain to it."
    ///
    /// Right-endpoint chaining is what makes the frames tile
    /// ([`Self::next_bucket_start_cumulative`]), and it is meaningful only
    /// while the vendor's day-cumulative runs forward on ONE axis. A `u32`
    /// wrap or a day rollover shifts that axis by an unknown amount, and the
    /// endpoint of a pre-restart bar is then a number the post-restart counter
    /// may not reach for hours — during which every new bar of that frame
    /// would compute `cumulative − start` as zero and report 0 volume with a
    /// rising tick count. That is precisely the "the guard that prevents
    /// double-counting becomes the thing that kills the instrument" failure
    /// the restart handling exists to prevent, so the chain is BROKEN rather
    /// than followed across it.
    ///
    /// A per-frame flag and not a shared one: frames roll at different times,
    /// so each must anchor on the first bucket IT opens after the restart.
    chain_broken: [bool; TF_COUNT],
}

/// Volume a timeframe was told about by a tick it could not fold into a
/// bucket, waiting to be settled into the next bucket it does touch.
///
/// # The defect this closes (V1/V2, MEASURED on the live box 2026-09-11)
///
/// `tick.volume` is the exchange's DAY-CUMULATIVE counter, so a bar's volume
/// is a DIFFERENCE — `cumulative − bucket_start_cumulative` — and the slot's
/// baseline advances once per accepted tick, for all `TF_COUNT` timeframes at
/// once. A late tick is refused by SOME frames (`DiscardLate`, and
/// `AmendedLate`, which amends an already-sealed bar's HLC and never its
/// volume) while the baseline advances past it regardless.
///
/// Those units then land in a bar only if the frame's open bucket is STILL
/// open when the next tick arrives, because `cumulative − bucket_start` sweeps
/// up everything since the open. If the bucket ROLLS first, the sealed bar
/// stops at the pre-late reading and the new bar starts at the post-late
/// baseline — and the difference is attributed to no bar at all.
///
/// That is why the loss is a SECONDS-frame phenomenon: a 1-second bucket has
/// rolled by the time the next tick lands, a 1-minute bucket almost never has.
/// Measured on security 68407, 2026-09-11: `candles_1s` gross 1,068,340
/// against `candles_5s` and `candles_1m` 1,071,330 — the seconds frame short
/// by 2,990 units and 650 of net, on the SAME ticks.
///
/// # The rule
///
/// A frame that refuses a tick REMEMBERS its delta, and the next bucket that
/// frame actually touches settles it — either by starting that bucket's
/// baseline that much lower (a bucket OPEN) or by having already swept it up
/// (an IN-BUCKET fold, where `cumulative − bucket_start` spans the refused
/// tick). Settling clears the carry, so a unit is counted exactly once.
///
/// This places a few units in the bar NEXT DOOR to the one their timestamp
/// names. That is deliberate: it is precisely what the coarse frames already
/// do today, and conservation of the day's total is the property the fold
/// guarantees and the one `every_timeframe_of_one_day_must_sum_to_the_same_volume_total`
/// checks. Re-opening a sealed-and-emitted bar to place them exactly would
/// trade a provable invariant for an UPSERT storm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct UnattributedCarry {
    /// Highest day-cumulative the frame was told about and has not accounted
    /// for. `0` = nothing outstanding.
    upto: u64,
    /// Signed sum of the refused ticks, under the tick rule.
    net: i64,
    /// At least one refused tick carried no classification.
    unclassified: bool,
}

impl UnattributedCarry {
    /// Settle this carry into the bar that is about to be sealed.
    ///
    /// The gross is a `max`, not an add, and that is what makes it safe: the
    /// bar's volume may ALREADY cover the carried cumulative (an in-bucket
    /// fold after the refusal sweeps it up by arithmetic), may cover PART of
    /// it (a stale packet widens only as far as its own smaller cumulative),
    /// or may cover NONE of it (the bucket sealed first). One `max` is
    /// correct in all three and cannot double-count in any — which a delta
    /// could not manage without tracking how much had been swept.
    ///
    /// The SIGN is an add and is applied unconditionally, because the
    /// in-bucket fold accumulates only the sign of the tick it was given; a
    /// refused tick's sign reaches the bar through here or not at all. Net
    /// and gross therefore land in the SAME bar, which is what keeps
    /// `net_volume().abs() <= volume` structural rather than hopeful.
    ///
    /// # Complexity
    /// O(1).
    #[inline]
    fn settle_into(self, state: &mut LiveCandleState) {
        if self == Self::default() {
            return;
        }
        let owed = self.upto.saturating_sub(state.bucket_start_cumulative);
        if owed > state.volume {
            state.volume = owed;
        }
        state.net_volume_signed = state.net_volume_signed.saturating_add(self.net);
        if self.unclassified {
            state.net_volume_classified = false;
        }
    }
}

/// The session extremes that moved between the previous observed packet and
/// this one, pre-widened to `f64`.
///
/// A `Some(v)` means: the exchange's running session high (or low) reached `v`
/// at some instant strictly after the previous packet we saw and at or before
/// this one. It says WHERE the print landed only in combination with the
/// caller's bucket check — see [`AggregatorCell::observe_session_extremes`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SessionExtremeDelta {
    /// New session high, if it rose since the previous observed packet.
    pub new_high: Option<f64>,
    /// New session low, if it fell since the previous observed packet.
    pub new_low: Option<f64>,
    /// LTT of the packet this delta is measured FROM — the OPEN left endpoint
    /// of the interval `(prev_observed_ts, this packet's LTT]` inside which
    /// the exchange set the new extreme. `0` when there was no previous
    /// packet, which no bucket can match, so a first observation attributes to
    /// nothing.
    ///
    /// Carried on the delta rather than read from the cell at fold time
    /// because the fold must ask about the packet the delta CAME FROM, not
    /// whatever the cell has seen since.
    prev_observed_ts: u32,
}

impl SessionExtremeDelta {
    /// `true` when neither extreme moved — the overwhelmingly common case.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.new_high.is_none() && self.new_low.is_none()
    }
}

impl Default for AggregatorCell {
    fn default() -> Self {
        Self::empty()
    }
}

impl AggregatorCell {
    /// Empty cell — every timeframe slot uninitialised (so it emits nothing
    /// until a tick opens it) and every slot armed for day-open.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            slots: [LiveCandleState::empty(); TF_COUNT],
            last_sealed: [LiveCandleState::empty(); TF_COUNT],
            armed_for_day_open: [true; TF_COUNT],
            last_seen_day_high: 0.0,
            last_seen_day_low: 0.0,
            last_observed_ts: 0,
            carried_upto: [0; TF_COUNT],
            carried_net: [0; TF_COUNT],
            carried_unclassified: [false; TF_COUNT],
            chain_broken: [false; TF_COUNT],
        }
    }

    /// Remember that timeframe `ord` was TOLD ABOUT a cumulative it could not
    /// fold, so the next bar it seals can account for it. See
    /// [`UnattributedCarry`].
    ///
    /// Records the ABSOLUTE cumulative, not a delta — see the field docs on
    /// [`Self::carried_upto`] for why a delta cannot be settled correctly
    /// against a bar a stale packet has partially widened.
    ///
    /// A tick that traded NOTHING new is still recorded when it was
    /// unclassified: the units are nil but the IGNORANCE is real, and a bar
    /// that inherits it must not claim a net it never earned.
    ///
    /// # Complexity
    /// O(1) — at most three array writes, no allocation.
    #[inline]
    fn carry_unattributed(
        &mut self,
        ord: usize,
        bucket_start_cumulative: u64,
        cumulative_volume: u64,
        signed_tick_volume: Option<i64>,
    ) {
        // A STALE packet reaches these same late arms carrying a SMALLER
        // cumulative and traded nothing new, so it can never LOWER the
        // high-water mark — `max`, never assignment.
        let news = cumulative_volume > bucket_start_cumulative;
        if !news && signed_tick_volume.is_some() {
            return;
        }
        if news && cumulative_volume > self.carried_upto[ord] {
            self.carried_upto[ord] = cumulative_volume;
            crate::candles::fold_counters::fold_counters()
                .volume_carried_unattributed
                .increment(cumulative_volume - bucket_start_cumulative);
        }
        match signed_tick_volume {
            Some(signed) => {
                self.carried_net[ord] = self.carried_net[ord].saturating_add(signed);
            }
            None => self.carried_unclassified[ord] = true,
        }
    }

    /// Hand the carry to the caller and clear it, in one step so it can never
    /// be settled twice.
    ///
    /// # Complexity
    /// O(1) — three array reads and three writes.
    #[inline]
    fn take_carry(&mut self, ord: usize) -> UnattributedCarry {
        let carry = UnattributedCarry {
            upto: self.carried_upto[ord],
            net: self.carried_net[ord],
            unclassified: self.carried_unclassified[ord],
        };
        self.carried_upto[ord] = 0;
        self.carried_net[ord] = 0;
        self.carried_unclassified[ord] = false;
        carry
    }

    /// Where the NEXT bucket of timeframe `ord` must start counting: the exact
    /// right endpoint of the bar before it.
    ///
    /// This is the property that makes the frames tile. A bar covers the
    /// cumulative span `[bucket_start_cumulative, bucket_start_cumulative +
    /// volume]`, so the next bar starting anywhere else leaves a gap (volume
    /// that reached no bar) or an overlap (volume counted twice). Chaining the
    /// endpoints makes conservation arithmetic rather than something the fold
    /// has to remember to preserve.
    ///
    /// `last_sealed` is the right source and not merely a convenient one: it
    /// is written by EVERY seal path — the intraday roll, `catch_up_seal`'s
    /// watermark drain, and nothing else — and it is CLEARED by `force_seal`,
    /// so the day boundary falls back to the fresh baseline on its own.
    ///
    /// Falls back to the caller's slot baseline when this frame has sealed
    /// nothing today, which is the day's first bar.
    ///
    /// # Complexity
    /// O(1) — one array read and, at most once per frame per restart, one
    /// flag swap.
    #[inline]
    fn next_bucket_start_cumulative(
        &mut self,
        ord: usize,
        slot_baseline: u64,
        live_cumulative: u64,
    ) -> u64 {
        // CHAIN BROKEN by a counter restart — see [`Self::chain_broken`].
        // Anchor on the LIVE cumulative instead of a pre-restart endpoint, and
        // consume the flag so only the first bucket this frame opens after the
        // restart pays for it.
        if std::mem::replace(&mut self.chain_broken[ord], false) {
            return live_cumulative;
        }
        let last = self.last_sealed[ord];
        if last.is_uninitialised() {
            return slot_baseline;
        }
        last.bucket_start_cumulative.saturating_add(last.volume)
    }

    /// Observes this packet's exchange-published session extremes and records
    /// what MOVED since the previous packet. Call ONCE per tick, BEFORE the
    /// per-timeframe fold.
    ///
    /// # Why a delta and not the level
    ///
    /// `day_high` / `day_low` are RUNNING SESSION extremes computed by the
    /// exchange over the FULL tape — so they are immune both to our sampling
    /// gaps and to Dhan's documented consumer-conflation (a slow consumer is
    /// skipped forward to "the latest available state", silently discarding
    /// the intermediate prints). Adopting the LEVEL into a mid-session bar
    /// would smear the whole day's range across it, which is why
    /// [`adopt_exchange_day_extremes`] is confined to the day's first bucket.
    /// The DELTA carries a strictly narrower, and therefore usable, claim:
    /// *the session high reached `v` somewhere in the interval between the
    /// previous packet and this one.*
    ///
    /// That interval is attributable to exactly one bucket only when BOTH
    /// endpoints sit inside it — which is why the fold applies the delta only
    /// on the in-bucket path of a bucket that has already folded a tick. When
    /// the interval straddles a bucket boundary the print's bucket is
    /// genuinely unknown, and the delta is DROPPED rather than guessed.
    ///
    /// # Why the baseline is a HIGH-WATER MARK and never moves back down
    ///
    /// A session high cannot fall while the session runs, so a packet carrying
    /// a LOWER `day_high` is never news — it is a stale packet, a vendor
    /// reset, or corruption. This method is called before the fold knows
    /// whether the packet is late, and the feed genuinely delivers out of
    /// order (`LatePolicy::Refold` exists for exactly that). So if a fall were
    /// allowed to move the baseline down, a stale packet would lower it and
    /// the very next fresh packet would restore the earlier level as an
    /// apparent RISE — attributing a print from minutes ago to the bucket that
    /// happens to be open now. That is the session-range smearing this whole
    /// design exists to avoid, arriving through the back door.
    ///
    /// Holding the mark instead makes a stale packet cost at worst a MISSED
    /// widening, never a wrong one. Regressions are counted rather than
    /// swallowed, because a persistent stream of them means the feed is
    /// resetting mid-session and that is worth seeing.
    ///
    /// # Complexity
    /// O(1) — two `f32` compares on the common path; the `f32`→`f64` widening
    /// runs only on the rare packet where an extreme actually moved, so a
    /// quiet tick pays two register comparisons and nothing else. No
    /// allocation.
    #[inline]
    pub fn observe_session_extremes(
        &mut self,
        tick: &ParsedTick,
        fold_secs: u32,
    ) -> SessionExtremeDelta {
        self.observe_session_extremes_widened(tick, fold_secs, &TickPrices::from_tick(tick))
    }

    /// [`Self::observe_session_extremes`] with the day high and low already
    /// widened in `prices` (plan ITEM DT, 2026-10-30): the live fold widens
    /// them once per tick for every timeframe, so this reuses that value
    /// instead of converting again. `prices` MUST come from this `tick`.
    ///
    /// # Complexity
    /// O(1), no conversion, no allocation.
    #[inline]
    pub(crate) fn observe_session_extremes_widened(
        &mut self,
        tick: &ParsedTick,
        fold_secs: u32,
        prices: &TickPrices,
    ) -> SessionExtremeDelta {
        let mut delta = SessionExtremeDelta {
            prev_observed_ts: self.last_observed_ts,
            ..SessionExtremeDelta::default()
        };

        // A packet claiming a session high BELOW its own session low is
        // internally impossible, so it is evidence the frame is corrupt.
        // Reject it BEFORE advancing `last_observed_ts` or the monotone marks:
        // on a fresh cell (marks == 0.0), falling through would poison
        // `last_seen_day_high` / `last_seen_day_low` with the inverted values,
        // and on a seeded cell an inverted high above `last_seen_day_high`
        // would emit a bogus widening delta.
        if usable_exchange_price(tick.day_high)
            && usable_exchange_price(tick.day_low)
            && tick.day_high < tick.day_low
        {
            crate::candles::fold_counters::fold_counters()
                .session_extremes_inverted
                .increment(1);
            return delta;
        }

        // The interval's left endpoint may only be moved by a packet that
        // actually REPORTED a session extreme. Advancing it unconditionally
        // was a real defect (found by permutation sweep 2026-08-25): a Ticker
        // packet, or a Quote whose day fields decoded 0.0 / NaN, carries no
        // information about the session extremes at all — yet it narrowed the
        // interval, so the NEXT rise was attributed on evidence that did not
        // exist. A packet that says nothing must move nothing.
        let carries_extremes =
            usable_exchange_price(tick.day_high) || usable_exchange_price(tick.day_low);
        if carries_extremes {
            // 2026-08-28: the FOLD clock. This value is compared against a
            // `bucket_start` at the session-extreme attribution site, so it
            // must be measured on the same clock the buckets are. Passed IN,
            // never recomputed — same hot-path contract as `prices` and
            // `cumulative_volume`: derived once per TICK, above the loop.
            //
            // ⚠ 2026-09-18: that clock STOPPED BEING MONOTONE, and this line
            // is deliberately NOT changed. The ts-bucketing directive made
            // `fold_clock_ist_secs` the exchange stamp, which a vendor can
            // deliver out of order, so `last_observed_ts` can now move
            // BACKWARDS where under the receipt clock it never could.
            //
            // A monotone `max(..)` was considered and REJECTED, because it
            // would be the wrong direction: holding the mark forward NARROWS
            // the attribution interval, which is how an extreme gets credited
            // to a window it did not happen in. The doc above this function
            // states the rule it must not break — "a stale packet costs at
            // worst a MISSED widening, never a wrong one".
            //
            // And no change is needed, because the CONSUMER never reads the
            // ordering: it asks `tf.bucket_start(prev_observed_ts) ==
            // bucket_start`, i.e. "did the previous observed packet open the
            // SAME bucket as this one". Two stamps inside one bucket attribute
            // to that bucket whichever came first, and two stamps in different
            // buckets REFUSE. That guard's own comment already names the case
            // ("the packet before was late-routed") — it was written for it.
            //
            // So the clock change makes this path refuse MORE often and
            // mis-attribute never. Recorded rather than silently relied upon:
            // an adversarial pass flagged this as a HIGH finding, and working
            // it through says it is not one. Both halves are worth keeping,
            // because the next reader will have the same suspicion.
            self.last_observed_ts = fold_secs;
        }

        if usable_exchange_price(tick.day_high) {
            if tick.day_high > self.last_seen_day_high {
                // A first observation has `last_seen_day_high == 0.0`, so it
                // establishes the mark and reports NO delta — with no previous
                // packet there is no interval for a delta to describe.
                if self.last_seen_day_high > 0.0 {
                    // `Some(f32_to_f64_clean(day_high))`: this branch runs
                    // only when `day_high` is usable.
                    delta.new_high = prices.day_high;
                }
                self.last_seen_day_high = tick.day_high;
            } else if tick.day_high < self.last_seen_day_high {
                crate::candles::fold_counters::fold_counters()
                    .session_extreme_regressed_high
                    .increment(1);
            }
        }
        if usable_exchange_price(tick.day_low) {
            if self.last_seen_day_low == 0.0 || tick.day_low < self.last_seen_day_low {
                if self.last_seen_day_low > 0.0 {
                    // Same rule as the high above.
                    delta.new_low = prices.day_low;
                }
                self.last_seen_day_low = tick.day_low;
            } else if tick.day_low > self.last_seen_day_low {
                crate::candles::fold_counters::fold_counters()
                    .session_extreme_regressed_low
                    .increment(1);
            }
        }

        delta
    }

    /// Snapshot of the open bucket of one timeframe. Cheap `Copy`.
    ///
    /// # Complexity
    /// O(1) — one array index.
    #[inline]
    #[must_use]
    pub fn snapshot(&self, tf: TfIndex) -> LiveCandleState {
        self.slots[tf.as_ordinal()]
    }

    /// Cache warm-up for the tick about to fold (plan item PF-7, 2026-11-06):
    /// reads one field on each cache line of every open bucket, and of the
    /// sealed bucket and the carry of each timeframe this tick will roll, and
    /// returns the bits folded into one word for the caller to pass to
    /// `black_box`. The loads are independent, so their cache misses overlap
    /// instead of being met one timeframe at a time inside the fold. See
    /// `fold_warm_up.rs`.
    ///
    /// Reads only (`&self`, no interior mutability): it changes no value the
    /// fold computes. The roll test is `fold_secs` past the open bucket's end,
    /// one add and one compare; it only chooses what to read ahead, so a tick
    /// it misjudges costs time, never a value.
    ///
    /// # Performance
    /// O(`TF_COUNT`) loads, no allocation. Measured on the x86 dev container
    /// (`benches/candle_fold_cold.rs`, 25,000-slot tables out of cache): p50
    /// 1.28–1.31 → 0.98–0.99 µs per tick on the rolling shape (interleaved A/B,
    /// 4 rounds); a fully cache-hot fold pays about 25 ns more.
    #[inline]
    #[must_use]
    pub(crate) fn warm_for_tick(&self, fold_secs: u32) -> u64 {
        let mut acc = 0u64;
        for (ord, tf) in TfIndex::ALL.iter().enumerate() {
            let open = &self.slots[ord];
            acc ^= crate::candles::fold_warm_up::touch_state(open);
            if !open.is_uninitialised() && fold_secs >= tf.bucket_end(open.bucket_start_ist_secs) {
                acc ^= crate::candles::fold_warm_up::touch_state(&self.last_sealed[ord])
                    ^ self.carried_upto[ord];
            }
        }
        acc
    }

    /// `true` when a tick at `fold_secs` would SEAL this frame's open bucket:
    /// a bucket is open and the tick's bucket starts after it. The exact rule
    /// `consume_tick` applies (plan ITEM 47 uses it to release a held bar
    /// before the seal replaces it). O(1).
    #[must_use]
    pub fn would_seal(&self, tf: TfIndex, fold_secs: u32) -> bool {
        self.would_seal_for_segment(tf, fold_secs, 0)
    }

    /// Segment-aware [`Self::would_seal`]: uses `09:00 IST` grid anchor for
    /// `EXCHANGE_SEGMENT_MCX_COMM` and `09:15 IST` for NSE/BSE. O(1).
    #[must_use]
    pub(crate) fn would_seal_for_segment(
        &self,
        tf: TfIndex,
        fold_secs: u32,
        segment_code: u8,
    ) -> bool {
        let open = self.slots[tf.as_ordinal()];
        !open.is_uninitialised()
            && tf.bucket_start_for_segment(fold_secs, segment_code) > open.bucket_start_ist_secs
    }

    /// Start (IST fold seconds) of this frame's OPEN bucket, or 0 when none is
    /// open. O(1).
    #[must_use]
    pub fn open_bucket_start(&self, tf: TfIndex) -> u32 {
        self.slots[tf.as_ordinal()].bucket_start_ist_secs
    }

    /// `true` when the catch-up seal at `cutoff_secs` would seal this frame's
    /// open bucket (its exclusive end is at or before the cutoff). O(1).
    #[must_use]
    pub fn would_catch_up_seal(&self, tf: TfIndex, cutoff_secs: u32) -> bool {
        let open = self.slots[tf.as_ordinal()];
        !open.is_uninitialised()
            && open
                .bucket_start_ist_secs
                .saturating_add(tf.seconds_per_bucket())
                <= cutoff_secs
    }

    /// Snapshot of the most-recently sealed bucket of one timeframe, or
    /// `None` when nothing is amendable (boot, or after a day-boundary
    /// [`Self::force_seal`]).
    ///
    /// # Complexity
    /// O(1) — one array index.
    #[inline]
    #[must_use]
    pub fn last_sealed_snapshot(&self, tf: TfIndex) -> Option<LiveCandleState> {
        let s = self.last_sealed[tf.as_ordinal()];
        if s.is_uninitialised() { None } else { Some(s) }
    }

    /// Re-base every OPEN bucket after the vendor's cumulative counter
    /// RESTARTED, so a bucket spanning the restart keeps accumulating.
    ///
    /// A bucket's volume is `cumulative − bucket_start_cumulative`, and
    /// `bucket_start_cumulative` is written ONCE, at bucket open. So when the
    /// counter restarts near zero mid-bucket, that subtraction saturates to 0
    /// for the rest of the bucket: the widening-only guard below suppresses
    /// every later value as a regression and the bar's volume FREEZES at its
    /// pre-restart figure while `tick_count` keeps climbing. On an M60 bucket
    /// that is up to 59 minutes of volume silently missing from one bar.
    ///
    /// Re-anchoring the SLOT's baseline (which is what
    /// `MultiTfAggregator::consume_tick` does) is necessary and not
    /// sufficient: it fixes the NEXT bucket and leaves every currently-open
    /// one frozen. This is the other half.
    ///
    /// The new start is `cumulative − volume`, deliberately NOT `cumulative`:
    /// the bucket has already counted `volume` units and those trades really
    /// happened, so anchoring at `cumulative` would ERASE them. This choice
    /// preserves exactly what was counted and lets the bucket keep rising —
    /// it invents nothing and loses nothing.
    ///
    /// Uninitialised slots are skipped: they have no bucket to re-base, and
    /// the one they open next reads the already-re-anchored baseline.
    ///
    /// # Complexity
    /// O(`TF_COUNT`) — one pass over a fixed-size array, no allocation. Runs
    /// only on a restart, which is a once-per-session event at most.
    pub fn rebase_open_buckets(&mut self, cumulative_volume: u64) {
        for state in &mut self.slots {
            if state.is_uninitialised() {
                continue;
            }
            state.bucket_start_cumulative = cumulative_volume.saturating_sub(state.volume);
        }
        // Any unattributed carry died with the old counter. It is a cumulative
        // on a counter the restart erased, so settling it into a post-restart
        // bucket would widen that bar to a number from a span that no longer
        // exists — a WRONG answer, where dropping it is a bounded one, with
        // the same cost as the wrapping tick's own delta the caller already
        // forfeits.
        self.carried_upto = [0; TF_COUNT];
        self.carried_net = [0; TF_COUNT];
        self.carried_unclassified = [false; TF_COUNT];
        // BREAK THE CHAIN. Every open bucket above kept the volume it had
        // already counted, which is right — but its right endpoint is now a
        // number on the OLD axis, and the post-restart counter may not reach
        // it for hours. Chaining the next bucket to it would make that frame
        // report 0 volume with a rising tick count until it did. The next
        // bucket each frame opens therefore anchors on the live cumulative
        // instead, forfeiting the wrapping tick's own delta — the same bounded
        // cost this function already accepts, and the same one the caller
        // documents.
        self.chain_broken = [true; TF_COUNT];
    }

    /// Re-bases the open buckets after a WAL-replay GAP (plan ITEM 47): the
    /// counter did not restart, the replay just skipped a span of it.
    /// `fold_secs` is the fold second of the tick that follows the gap;
    /// `last_counted_secs` that of the last tick whose cumulative counted.
    ///
    /// Per frame, three cases:
    /// - **The tick lands in the SAME open bucket.** The whole skipped span
    ///   lies inside that bucket, so the cumulative counter attributes its
    ///   volume exactly: nothing is re-based and the carry is kept. (Re-basing
    ///   here dropped the whole downtime span from the first live bar after
    ///   every restart — review, 2026-09-29.) Its high/low still miss the
    ///   skipped ticks, which is why the caller keeps it marked partial.
    /// - **The tick rolls the open bucket.** It is re-based on the post-gap
    ///   cumulative, keeping the volume it counted, and the next bucket chains
    ///   to that endpoint — breaking the chain there would anchor it on its
    ///   rolling tick and lose that tick's volume from a bar that is
    ///   otherwise complete.
    /// - **Nothing is open.** The chain is broken: the next bucket would
    ///   otherwise chain to the last SEALED bar, whose endpoint is from before
    ///   the gap.
    ///
    /// `span_ends_by_secs` bounds the skipped span when it is known: after
    /// the hand-over to the live feed it is the capture start, since every
    /// downtime trade happened before the new process began listening (`0`
    /// = unbounded, as inside a replay). A SAME-bucket open bucket that ENDED
    /// by then cannot hold the whole span — the trades after its end belong
    /// to later buckets — so it is re-based like a rolled one instead of
    /// absorbing the span, and its bit is returned so the caller can mark it
    /// partial (review round 15: a LATE first live trade poured the whole
    /// downtime into the minute the hand-over had kept, 225 shares against a
    /// true 33).
    ///
    /// # Complexity
    /// O(`TF_COUNT`).
    pub fn rebase_open_buckets_after_gap(
        &mut self,
        cumulative_volume: u64,
        fold_secs: u32,
        last_counted_secs: u32,
        span_ends_by_secs: u32,
    ) -> u16 {
        self.rebase_open_buckets_after_gap_for_segment(
            cumulative_volume,
            fold_secs,
            last_counted_secs,
            span_ends_by_secs,
            0,
        )
    }

    /// Segment-aware [`Self::rebase_open_buckets_after_gap`]: aligns `fold_secs`
    /// with [`TfIndex::bucket_start_for_segment`] for `segment_code`. O(`TF_COUNT`).
    pub(crate) fn rebase_open_buckets_after_gap_for_segment(
        &mut self,
        cumulative_volume: u64,
        fold_secs: u32,
        last_counted_secs: u32,
        span_ends_by_secs: u32,
        segment_code: u8,
    ) -> u16 {
        let mut unabsorbed: u16 = 0;
        for tf in TfIndex::ALL {
            let ord = tf.as_ordinal();
            let state = &mut self.slots[ord];
            let open = !state.is_uninitialised();
            // The span is inside this bucket only if the last tick whose
            // cumulative counted was inside it too: a bucket opened after it
            // (by a stale packet) chains to the pre-gap end, and would take
            // the previous bucket's skipped tail (review round 4).
            let same_bucket = open
                && tf.bucket_start_for_segment(fold_secs, segment_code)
                    == state.bucket_start_ist_secs
                && state.bucket_start_ist_secs <= last_counted_secs;
            let span_fits = span_ends_by_secs == 0
                || state
                    .bucket_start_ist_secs
                    .saturating_add(tf.seconds_per_bucket())
                    > span_ends_by_secs;
            if same_bucket && span_fits {
                // The gross now includes trades whose direction nobody saw, so
                // the net can no longer claim to cover them (review,
                // 2026-09-29), exactly as an unclassified carry does.
                state.net_volume_classified = false;
                continue;
            }
            // An open bucket that is about to roll first takes the carry owed
            // to it (units already counted, from a refused late tick), exactly
            // as a roll would; then it re-bases with that volume included
            // (review round 5). With nothing open the carry is dropped.
            let carry = self.take_carry(ord);
            let state = &mut self.slots[ord];
            if open {
                carry.settle_into(state);
                state.bucket_start_cumulative = cumulative_volume.saturating_sub(state.volume);
            }
            if same_bucket {
                unabsorbed |= 1_u16 << ord;
            }
            self.chain_broken[ord] = !open;
        }
        unabsorbed
    }
    /// Folds one tick into ONE timeframe slot.
    ///
    /// `bucket_start_cumulative` is the instrument's cumulative day volume as
    /// of the END of the previous tick; it becomes the new bucket's volume
    /// baseline when a boundary is crossed.
    ///
    /// `cumulative_volume` is this tick's cumulative day volume, resolved by
    /// the caller as a `u64`. It is an explicit argument rather than a read of
    /// the `u32` `tick.volume` field precisely so a feed whose cumulative
    /// exceeds `u32` (any liquid instrument late in the day) cannot be
    /// silently truncated.
    ///
    /// The caller is responsible for [`tick_price_is_sane`]; this function
    /// assumes a sane price so the check is paid once per tick, not 21 times.
    ///
    /// Convenience wrapper that widens the tick's prices itself. Callers that
    /// fold ONE tick across MANY timeframes must use
    /// [`AggregatorCell::consume_tick_with_prices`] instead and hoist
    /// [`TickPrices::from_tick`] out of their timeframe loop — otherwise the
    /// widening cost is multiplied by the timeframe count for no added
    /// information (see [`TickPrices`]).
    ///
    /// # Complexity
    /// O(1) — one array index, scalar comparisons, no allocation, no loop.
    pub fn consume_tick(
        &mut self,
        tf: TfIndex,
        tick: &ParsedTick,
        bucket_start_cumulative: u64,
        strategy: FeedStrategy,
        cumulative_volume: u64,
    ) -> ConsumeOutcome {
        self.consume_tick_with_prices(
            tf,
            tick,
            TickPrices::from_tick(tick),
            bucket_start_cumulative,
            strategy,
            cumulative_volume,
        )
    }

    /// [`Self::consume_tick_with_prices`] plus the session extremes that moved
    /// on THIS packet, as returned by [`Self::observe_session_extremes`].
    ///
    /// The delta is an ARGUMENT rather than cell state on purpose. Carrying it
    /// on `self` would make correctness depend on an unenforceable 1:1 pairing
    /// between observe and fold: any caller that folded two packets through
    /// one observation would re-apply the same delta to two different buckets.
    /// Passing it makes the pairing structural, and makes every existing
    /// caller of [`Self::consume_tick_with_prices`] fail CLOSED (empty delta,
    /// today's exact LTP-only behaviour) rather than fail stale.
    ///
    /// # Complexity
    /// O(1) — [`Self::consume_tick_with_prices`] plus at most two compares.
    // Same hot-path contract as `fold` below: every one of these is derived
    // ONCE per tick and passed down, never recomputed per timeframe. Bundling
    // them into a struct would either reintroduce that per-timeframe cost or
    // add an indirection on the per-tick path, for no behavioural gain.
    //
    // `signed_tick_volume` is the newest member of that contract and the one
    // that MUST be hoisted rather than derived here: it compares this tick
    // against the PREVIOUS TICK, and inside this function the only "previous"
    // available is this timeframe's own running close. Deriving it here would
    // compare a packet against itself for 23 of the 24 timeframes on the first
    // tick of every bucket and silently destroy the classification — the exact
    // trap `observe_session_extremes` carries a comment about one caller up.
    // APPROVED: argument count is the hot-path contract, see above.
    #[allow(clippy::too_many_arguments)]
    pub fn consume_tick_with_extremes(
        &mut self,
        tf: TfIndex,
        tick: &ParsedTick,
        prices: TickPrices,
        bucket_start_cumulative: u64,
        strategy: FeedStrategy,
        cumulative_volume: u64,
        extremes: SessionExtremeDelta,
        signed_tick_volume: Option<i64>,
        fold_secs: u32,
        stale_packet: bool,
    ) -> ConsumeOutcome {
        self.fold(
            tf,
            tick,
            prices,
            bucket_start_cumulative,
            strategy,
            cumulative_volume,
            extremes,
            signed_tick_volume,
            fold_secs,
            stale_packet,
        )
    }

    /// Applies a REPEAT QUOTE to ONE timeframe: a packet that carries no new
    /// trade (same exchange trade time, same last price, same day-cumulative
    /// volume as the last accepted tick for this instrument).
    ///
    /// Dhan's Full/Quote packet is re-sent whenever the order book or open
    /// interest moves, and it carries the LAST TRADE TIME, not "now". Until
    /// 2026-09-23 every such re-send was folded as if it were a trade:
    ///
    /// * `tick_count` rose once per book change, not once per trade;
    /// * the receipt window widened to the re-send's arrival, so a 1-minute
    ///   bar whose last TRADE was at 09:15:40 reported a close latency of
    ///   hours (MEASURED 2026-09-23: 64,585 1m bars received > 60 s after
    ///   their close, worst ~113 minutes, all on `NSE_FNO`);
    /// * a re-send arriving after the bar sealed took the late-refold arm and
    ///   rewrote the stored row once per book change.
    ///
    /// A repeat therefore touches ONLY what it can legitimately carry — the
    /// open bucket's open interest and pending buy/sell totals, under the same
    /// "anything beats nothing, otherwise newest wins" rule `fold_in_bucket`
    /// uses. It never opens a bucket, never counts a tick, never moves a
    /// receipt stamp, never touches high/low/close/volume, and never amends a
    /// sealed bar. Returns `true` when the open bucket was refreshed.
    ///
    /// ONE exception, and it is the exchange's official open: a re-send can be
    /// the first packet to carry `day_open` (a thin contract whose first
    /// in-session trade arrived with `day_open = 0`). The in-bucket fold
    /// stamps a late-arriving official open onto the day's first session
    /// bucket; a repeat does the same, under the identical arm and bucket
    /// test, so classifying the packet as a repeat can never cost the bar its
    /// official open. Found by the 2026-09-23 hot-path review.
    ///
    /// # Complexity
    /// O(1) — one array index and a handful of compares, no allocation.
    pub fn refresh_repeat_quote(
        &mut self,
        tf: TfIndex,
        tick: &ParsedTick,
        prices: &TickPrices,
        fold_secs: u32,
    ) -> bool {
        let ord = tf.as_ordinal();
        if self.slots[ord].is_uninitialised()
            || tf.bucket_start_for_segment(fold_secs, tick.exchange_segment_code)
                != self.slots[ord].bucket_start_ist_secs
        {
            return false;
        }
        let open_start = self.slots[ord].bucket_start_ist_secs;
        // Same arm, same bucket test and same widening as the in-bucket fold's
        // late `day_open` stamp — see `consume_tick_prewidened`.
        if self.armed_for_day_open[ord]
            && prices.day_open > 0.0
            && is_days_first_session_bucket_for_segment(tf, open_start, tick.exchange_segment_code)
        {
            self.armed_for_day_open[ord] = false;
            self.slots[ord].open = prices.day_open;
            // Pinned: the official open is never superseded by a trade.
            self.slots[ord].open_ts_ist_secs = 0;
            widen_range_to_include(&mut self.slots[ord], prices.day_open);
        }
        let slot = &mut self.slots[ord];
        // Last NON-ZERO wins, exactly as `fold_in_bucket`.
        if prices.day_open > 0.0 {
            slot.session_open = prices.day_open;
        }
        if prices.day_close > 0.0 {
            slot.prev_day_close = prices.day_close;
        }
        let tick_is_newest = fold_secs >= slot.close_ts_ist_secs;
        if tick.open_interest != 0 && (slot.oi == 0 || tick_is_newest) {
            slot.oi = i64::from(tick.open_interest);
        }
        if tick.total_buy_quantity != 0 && (slot.total_buy_qty == 0 || tick_is_newest) {
            slot.total_buy_qty = tick.total_buy_quantity;
        }
        if tick.total_sell_quantity != 0 && (slot.total_sell_qty == 0 || tick_is_newest) {
            slot.total_sell_qty = tick.total_sell_quantity;
        }
        true
    }

    /// Folds one tick into ONE timeframe slot using PRE-WIDENED prices.
    ///
    /// Identical to [`AggregatorCell::consume_tick`] except the caller supplies
    /// the widened prices, so a multi-timeframe fold pays the `f32`→`f64`
    /// conversion once per TICK rather than once per (tick × timeframe). See
    /// [`TickPrices`] for why that distinction is load-bearing on the hot path.
    ///
    /// `prices` MUST have been derived from `tick` via [`TickPrices::from_tick`];
    /// passing another tick's prices silently folds the wrong price.
    ///
    /// # Complexity
    /// O(1) — one array index, scalar comparisons, no allocation, no loop.
    pub fn consume_tick_with_prices(
        &mut self,
        tf: TfIndex,
        tick: &ParsedTick,
        prices: TickPrices,
        bucket_start_cumulative: u64,
        strategy: FeedStrategy,
        cumulative_volume: u64,
    ) -> ConsumeOutcome {
        self.fold(
            tf,
            tick,
            prices,
            bucket_start_cumulative,
            strategy,
            cumulative_volume,
            SessionExtremeDelta::default(),
            // `None` — "this entry point CANNOT classify", which is a
            // different statement from "this tick was balanced". Tick-rule
            // classification needs the PREVIOUS tick's price, which lives on
            // the aggregator SLOT, not on a cell — so a bar folded through
            // here is marked unclassified and `net_volume()` returns NULL
            // rather than a confident, fabricated zero.
            //
            // `MultiTfAggregator::consume_tick` is the single live fold path
            // and it goes through `consume_tick_with_extremes`, which carries
            // the hoisted classification. Pinned by
            // `only_the_extremes_entry_classifies_net_volume`.
            None,
            fold_clock_ist_secs(tick.exchange_timestamp),
            // This entry point has no previous cumulative to compare with,
            // so it cannot call a packet stale.
            false,
        )
    }

    /// The single fold implementation behind all three public entry points.
    // The fold is the single implementation behind three public entry points
    // whose argument lists are fixed by the hot-path contract: prices and
    // cumulative volume are widened once per TICK and passed down, never
    // recomputed per timeframe. Bundling them into a struct would either
    // reintroduce that per-timeframe cost or add an indirection on the
    // per-tick path, for no behavioural gain.
    // APPROVED: argument count is the hot-path contract, see above.
    #[allow(clippy::too_many_arguments)]
    fn fold(
        &mut self,
        tf: TfIndex,
        tick: &ParsedTick,
        prices: TickPrices,
        bucket_start_cumulative: u64,
        strategy: FeedStrategy,
        cumulative_volume: u64,
        extremes: SessionExtremeDelta,
        signed_tick_volume: Option<i64>,
        fold_secs: u32,
        // The aggregator's STALE verdict (a day cumulative below the last
        // accepted one, `multi_tf_aggregator`, search `is_stale_packet`). A
        // stale packet may widen high/low, and take the open when it traded
        // earlier, but never moves the close, the close time, OI or the
        // pending buy/sell totals (audit L3, 2026-10-26). A bucket it OPENS
        // obeys the same rule (2026-12-24, `open_bucket`,
        // `settle_stale_only_close`).
        stale_packet: bool,
    ) -> ConsumeOutcome {
        let ord = tf.as_ordinal();
        // THE bucketing decision. 2026-08-28 it moved to the receipt clock;
        // 2026-09-18 the operator's ts directive moved it back, and this is
        // now the EXCHANGE stamp verbatim — `fold_clock_ist_secs` is the
        // identity (see its doc for the measurement that decided it).
        //
        // The old comment here justified the receipt with the dormant-contract
        // case: `exchange_timestamp` is Dhan's LAST TRADE TIME, so a sleepy
        // option's snapshot carries a stamp from whenever it last printed
        // (measured mean 5 hours, max 34 days). That justification was ALREADY
        // withdrawn before this change — the delta guard refused any receipt
        // more than 300 s past the trade, so such a snapshot bucketed on its
        // trade stamp under the hybrid too. It is recorded here because the
        // belief is durable and keeps coming back: a dormant snapshot belongs
        // to the bar of its last TRADE, and the cross-day gates in
        // `multi_tf_aggregator::consume_tick` are what stop it reaching a
        // CLOSED day.
        //
        // `fold_secs` is an ARGUMENT, not a local: it is derived ONCE per
        // tick above the caller's timeframe loop, exactly like `prices` and
        // `cumulative_volume`. Recomputing it here would pay the conversion
        // 24 times per tick for one answer — the same hoisting defect this
        // module's header records from 2026-08-10.
        let segment_code = tick.exchange_segment_code;
        let bucket_start = tf.bucket_start_for_segment(fold_secs, segment_code);

        if self.slots[ord].is_uninitialised() {
            // The slot is empty, but `last_sealed` may still hold a bucket
            // drained INTRADAY by `catch_up_seal`. Re-opening a bucket at or
            // before that one would lose its open/high/low and re-baseline
            // volume, then UPSERT a corrupted bar over the sealed one. Route
            // through the same late semantics as the open-slot path instead.
            let last = self.last_sealed[ord];
            if !last.is_uninitialised() && bucket_start <= last.bucket_start_ist_secs {
                // Both outcomes below are LATE for this frame: neither opens a
                // bucket and neither folds volume (`fold_late_hlc` touches
                // high/low/close only). The slot baseline advances past this
                // tick regardless, so its units must be remembered here or
                // they reach no bar at all. One call covers both arms
                // deliberately — a per-arm call is the shape that grows a
                // third arm later and misses it.
                self.carry_unattributed(
                    ord,
                    bucket_start_cumulative,
                    cumulative_volume,
                    signed_tick_volume,
                );
                if matches!(strategy.late_policy, LatePolicy::Refold)
                    && bucket_start == last.bucket_start_ist_secs
                {
                    fold_late_hlc(
                        &mut self.last_sealed[ord],
                        prices,
                        fold_secs,
                        tick.received_at_nanos,
                        stale_packet,
                    );
                    // SEAL SITE 5 of 6 — and the one that proves the guard
                    // earns its keep. I wrote this change believing there
                    // were four emission points; the source scan found this
                    // fifth `AmendedLate` arm on its first run. Same reason
                    // as site 4: the late tick moved `close`, so the
                    // percentages beside it must be recomputed.
                    self.last_sealed[ord].stamp_seal_percentages();
                    return ConsumeOutcome::AmendedLate {
                        amended_state: self.last_sealed[ord],
                    };
                }
                return ConsumeOutcome::DiscardLate;
            }
            // 2026-08-19 — THE ARM IS CONSUMED ONLY WHEN IT IS ACTUALLY USED.
            //
            // This used to read `let use = armed[ord]; armed[ord] = false;` —
            // consuming the arm UNCONDITIONALLY, before anyone checked whether
            // `day_open` was usable. `open_bucket` then falls back to the
            // tick's own price when `day_open <= 0.0`, so the two lines
            // together burned the day's one chance at the official open on a
            // tick that could not supply it.
            //
            // That fired every trading day for as long as pre-open ticks could
            // reach this fold: during the pre-open the vendor has no session
            // open to report, so `day_open` is 0. The first such tick burned
            // the arm; every later bucket then saw `use_day_open == false`;
            // and the real 09:15 open was never stamped into ANY candle.
            //
            // **Corrected 2026-08-25:** this said "the persistence window
            // opens at 09:00, so pre-open ticks reach this fold". They no
            // longer do — `MultiTfAggregator::consume_tick` refuses anything
            // with `secs_of_day < MARKET_OPEN_SECS_OF_DAY_IST` before it gets
            // here.
            //
            // **RE-CORRECTED 2026-08-28, and the 2026-08-25 correction above
            // is now itself the stale claim.** The fold gate moved to 09:00,
            // so pre-open ticks DO reach this fold again — the original
            // sentence was right, the correction was right when written, and
            // it went stale three days later. A reader trusting it concludes
            // pre-open ticks cannot get here and stops looking, which is the
            // false-certification class this repository has now recorded
            // three times (the `day_ohlc_tracker` row, `WAL-SUSPEND-01`, and
            // the not-invoked-alarm bullet). The durable lesson is not "check
            // harder": a reachability claim is one `grep` of the gate
            // constant, so it must be re-run at the moment of writing.
            //
            // The consume-on-use rule below is what makes this safe either
            // way, and is unchanged: a pre-open tick carries `day_open = 0`
            // (no trade has printed, so the exchange publishes none),
            // `usable_exchange_price` rejects it, the arm is NOT consumed,
            // and the real 09:15 open is still stamped when it arrives —
            // via the in-bucket re-arm path for the M30/M60/D1 buckets that
            // SPAN 09:15, and via the normal open path for the frames whose
            // 09:15 bucket opens fresh.
            //
            // Consuming it only on use means a pre-open tick leaves the arm
            // intact, and the first tick that actually carries a positive
            // `day_open` — in practice the first tick at or after the official
            // open — is the one that spends it.
            //
            // HONEST RESIDUAL: this makes the arm wait for a usable value, not
            // for a particular clock time. If the vendor were to withhold
            // `day_open` past 09:15, the first bucket that DOES see it would
            // open at the session open rather than at its own first trade.
            // That is a bounded, one-bucket inaccuracy and strictly better
            // than losing the official open for the whole day; pinning it to a
            // session-time window would put trading-calendar knowledge inside
            // this cell, which is the wrong place for it.
            //
            // ⚠ CORRECTED 2026-09-29 (plan ITEM 47, review round 10): the
            // residual above no longer holds. The check below requires the
            // bucket that owns 09:15 (`is_days_first_session_bucket`), so a
            // later bucket never takes the official open; a `day_open`
            // withheld past that bucket is simply not stamped, and the roll
            // path applies the same rule.
            let use_day_open = self.armed_for_day_open[ord]
                && prices.day_open > 0.0
                && is_days_first_session_bucket_for_segment(tf, bucket_start, segment_code);
            if use_day_open {
                self.armed_for_day_open[ord] = false;
            }
            // "The day's first bucket" is DERIVED, not tracked: nothing has
            // sealed for this timeframe yet today. `force_seal` (the day
            // boundary) clears `last_sealed` and re-arms, so the signal resets
            // across days on its own. Chosen over a new `[bool; TF_COUNT]`
            // array because it costs 0 bytes and cannot drift out of sync with
            // the seal path it is read from.
            let first_bucket_of_day = self.last_sealed[ord].is_uninitialised()
                && is_days_first_session_bucket_for_segment(tf, bucket_start, segment_code);
            // Taken into locals BEFORE the call: both need `&mut self`/`&self`
            // and the call's result is assigned into `self.slots`, so inlining
            // either would hold overlapping borrows. It is also the clearer
            // reading — the carry is consumed exactly once, here.
            //
            // CHAINED, not baselined. This bucket starts where this frame's
            // previous bar ENDED, so the two abut exactly. The slot baseline
            // is only the fallback for the day's first bar, when there is no
            // previous bar to chain to. Using the baseline unconditionally is
            // what left a gap whenever this frame had refused a tick: the
            // baseline had advanced past the refusal and the sealed bar had
            // not.
            //
            // Read before the chain flag is consumed: a counter restart is
            // flagged stale too, but its packet is the newest one. Not for the
            // bar holding 09:15: its baseline is YESTERDAY's close, never a
            // close this bar may carry (`settle_stale_only_close`).
            let opened_by_stale = stale_packet
                && !self.chain_broken[ord]
                && !is_days_first_session_bucket_for_segment(tf, bucket_start, segment_code);
            let chained_start =
                self.next_bucket_start_cumulative(ord, bucket_start_cumulative, cumulative_volume);
            self.slots[ord] = open_bucket(
                tick,
                prices,
                bucket_start,
                chained_start,
                BucketOpenContext {
                    use_day_open,
                    first_bucket_of_day,
                    prev_close: bucket_sign_baseline(
                        &self.last_sealed[ord],
                        tf,
                        bucket_start,
                        prices.day_close,
                        segment_code,
                    ),
                    opened_by_stale,
                },
                cumulative_volume,
                signed_tick_volume,
                fold_secs,
            );
            // SETTLE AFTER the open, never SEEDED into it.
            //
            // This is the one seal-less shape the carry can reach: the slot
            // was drained by `catch_up_seal` (or has never opened today) and
            // then refused a tick before another one opened it, so there was
            // no bar to settle into. `settle_into` is the SAME idempotent
            // `max` every seal site uses.
            //
            // Running it HERE rather than seeding `open_bucket` is what stops
            // a carry surviving a counter restart. Seeding happened inside the
            // timeframe loop, while the restart was only detected after it, so
            // a bar could take a sign measured against a counter the rebase
            // was about to erase — `volume 200, net_signed -800` in
            // `hostile_a_carried_sign_across_a_restart_inverts_the_published_net`.
            // The detection is now hoisted above the loop
            // (`multi_tf_aggregator`, search `let mut restarted =`), so by the time
            // this line runs the carry from an erased counter is already gone.
            let carry = self.take_carry(ord);
            carry.settle_into(&mut self.slots[ord]);
            return ConsumeOutcome::Updated;
        }

        let open_start = self.slots[ord].bucket_start_ist_secs;

        // In-bucket — the common case, and the one that must survive many
        // ticks sharing one second.
        if bucket_start == open_start {
            // A day_open that arrives AFTER the bucket opened still belongs to
            // it. The arm is only ever live inside the day's first bucket (the
            // roll below disarms on the way out), so this cannot stamp a later
            // bar. Without it, an instrument whose first in-session tick
            // carried no session open would lose the official open for the
            // whole day — the bucket is already open, and `fold_in_bucket`
            // only ever moves `open` to a strictly EARLIER trade (R6,
            // 2026-10-01), never to the official open.
            // (Until 2026-10-01 this read "`fold_in_bucket` deliberately never
            // touches `open`"; R6 made it order the open by trade time.)
            if self.armed_for_day_open[ord]
                && prices.day_open > 0.0
                && is_days_first_session_bucket_for_segment(tf, open_start, segment_code)
            {
                self.armed_for_day_open[ord] = false;
                self.slots[ord].open = prices.day_open;
                // Pinned: no trade, however early its stamp, may replace the
                // official open once it is stamped.
                self.slots[ord].open_ts_ist_secs = 0;
                // The MORE dangerous of the two `day_open` stamp sites: this
                // bucket has already folded ticks, so its range can be far
                // from the official open by now. Without this widening the
                // bar publishes an `open` outside its own `[low, high]`.
                widen_range_to_include(&mut self.slots[ord], prices.day_open);
            }
            // THE ATTRIBUTION TEST, and the only thing that makes a session-
            // extreme delta usable: did the PREVIOUS observed packet also fall
            // in THIS bucket? If it did, the interval the delta describes lies
            // wholly inside this bucket, so the extreme was set here. If it
            // did not — the packet before was late-routed, or opened an
            // earlier bucket — the interval straddles a boundary and the
            // extreme's bucket is genuinely unknown. Refuse rather than guess.
            //
            // Deliberately NOT `tick_count > 0`: `open_bucket` stamps
            // `tick_count: 1`, so that test is always true on this path and
            // proves nothing. This one asks the real question.
            //
            // Guarded by `is_empty()` so a quiet packet — the overwhelming
            // majority — never pays the bucket arithmetic.
            let attributable = !extremes.is_empty()
                && tf.bucket_start_for_segment(extremes.prev_observed_ts, segment_code)
                    == bucket_start;
            fold_in_bucket(
                &mut self.slots[ord],
                tick,
                prices,
                cumulative_volume,
                signed_tick_volume,
                fold_secs,
                stale_packet,
            );
            // NO settlement here, deliberately — the in-bucket path leaves the
            // carry standing for the SEAL to settle.
            //
            // An earlier version of this change settled it here, reasoning
            // that `cumulative − bucket_start` already contains any refused
            // tick so only the sign was still owed. That is true of a tick
            // whose cumulative is at or above the carried one and FALSE of a
            // stale packet, which widens the bucket only as far as its own
            // smaller reading — so the settle cleared a carry the bucket had
            // swept only part of, and the remainder reached no bar. The
            // hostile suite reproduced it losing 150 of 200 units
            // (`hostile_a_stale_in_bucket_packet_clears_a_carry_it_never_swept`).
            //
            // Settling at the seal instead makes the question disappear rather
            // than answering it: `UnattributedCarry::settle_into` is a `max`
            // against an ABSOLUTE cumulative, so it is idempotent whether the
            // bucket swept all, part, or none of the carry.
            // Session extremes keep arriving through the first bucket's life,
            // so re-adopt on every tick of it — `day_high` at the bucket's LAST
            // tick is the one that matters, and max/min converge to it.
            // ⚠ 2026-09-11: the `last_sealed[ord].is_uninitialised()` conjunct
            // was REMOVED, because the 2026-08-28 grid move silently turned it
            // into a permanent `false` for every continuously-quoted instrument.
            //
            // It meant "no bar of this timeframe has sealed yet today", which
            // was equivalent to "this is the day's first bucket" only while the
            // grid STARTED at the market open. Since the grid moved to 09:00,
            // any instrument that ticks during the pre-open seals a bucket
            // BEFORE 09:15 arrives — so by the time the market-open bucket
            // opens, `last_sealed` is initialised and the two conditions became
            // mutually exclusive. The exchange's official day open / high / low
            // were then never adopted by any bar at all.
            //
            // MEASURED on the live box 2026-09-11: security 68407 sealed a
            // pre-open bucket at 09:09:15, and its 09:15:00 bar carried
            // high 23,335.0 while the exchange's published day high was already
            // 23,347.9 — 12.9 points of real session range attributed to no bar
            // in the table.
            //
            // `is_days_first_session_bucket` is already the precise predicate:
            // it is true for exactly the bucket CONTAINING the market open, on
            // every timeframe, and it derives the day from `bucket_start`, so it
            // is self-limiting per day and needs no sealed-state companion. The
            // 09:15 anchor is deliberately UNCHANGED — the grid question ("where
            // do buckets start?") and the attribution question ("which bar owns
            // the day's official open?") have different answers, and the
            // function's own comment explains why conflating them mis-stamps
            // the opening bar.
            if is_days_first_session_bucket_for_segment(tf, open_start, segment_code) {
                adopt_exchange_day_extremes(&mut self.slots[ord], &prices);
            } else if attributable {
                adopt_session_extreme_delta(&mut self.slots[ord], extremes);
            }
            return ConsumeOutcome::Updated;
        }

        // Strictly newer bucket — seal the open one and open the new one at
        // the LTP, or at the official day open when the new bucket is the one
        // that owns it (see the 2026-09-29 note below).
        //
        // 2026-08-19 — the DISARM. Once the day's first session bucket is
        // behind us the official open can never legitimately be stamped
        // again; disarming makes that structural rather than incidental, and
        // is what lets the in-bucket path stamp a late-arriving `day_open`
        // without any risk of a later bucket claiming it.
        if bucket_start > open_start {
            // ⚠ 2026-09-29 (plan ITEM 47, review round 9): "an intraday
            // crossing is never the day's first bar" is FALSE for a roll out
            // of a PRE-OPEN bucket (the grid starts at 09:00) into the bucket
            // holding 09:15. The empty-slot open stamps the official day open
            // on that bucket; the roll did not, and disarmed. Which one ran
            // depended only on whether the catch-up sweep sealed the pre-open
            // bar first, so the same ticks gave two different opening bars,
            // and a WAL replay (which runs no sweep) rebuilt a different bar
            // than live stored. The roll now applies the same rule, and
            // disarms only once it has used the open or moved past the
            // bucket that owns it.
            let first_session_start =
                days_first_session_bucket_start_for_segment(tf, bucket_start, segment_code);
            let use_day_open = self.armed_for_day_open[ord]
                && prices.day_open > 0.0
                && bucket_start == first_session_start;
            if use_day_open || bucket_start > first_session_start {
                self.armed_for_day_open[ord] = false;
            }
            // The bar we are about to seal IS the new bar's predecessor, so
            // its close is read from the OPEN slot here rather than from
            // `last_sealed` (which still holds the bar before it). Captured
            // BEFORE the replace: `mem::replace` reserves the mutable borrow
            // while its second argument is evaluated.
            //
            // The day gate still applies — a bucket crossing can itself be a
            // day boundary when `force_seal_all` did not run overnight.
            //
            // A bar that saw only stale packets takes its close first, so the
            // new bar's baseline is the close that gets published.
            settle_stale_only_close(&mut self.slots[ord]);
            let prev_close_for_new_bucket = bucket_sign_baseline(
                &self.slots[ord],
                tf,
                bucket_start,
                prices.day_close,
                segment_code,
            );
            // As at the empty-slot open: read before the flag is consumed.
            let opened_by_stale =
                stale_packet && !self.chain_broken[ord] && bucket_start != first_session_start;
            // SETTLE FIRST, then chain — order is the whole correctness of
            // this site, and `mem::replace` makes it easy to get wrong: it
            // evaluates its second argument (the new bucket) BEFORE swapping,
            // so anything read from the old slot inside that expression sees
            // the UNSETTLED bar. Both values are therefore computed here, in
            // this order: the carry widens the outgoing bar, and only then is
            // its right endpoint read as the incoming bar's start.
            //
            // This is the site the carry exists for. A frame that refused a
            // late tick and then rolled used to seal the old bar short AND
            // start the new one past the gap — the units fell between two bars
            // and reached neither, which is the 2,990-unit seconds-frame
            // shortfall measured on the box.
            let carry = self.take_carry(ord);
            carry.settle_into(&mut self.slots[ord]);
            // CHAIN BROKEN by a counter restart — see [`Self::chain_broken`].
            // The bar being sealed here kept the volume it counted on the OLD
            // axis, so its right endpoint is a number the post-restart counter
            // may not reach for hours. Anchor the incoming bar on the live
            // cumulative instead, and consume the flag so only the first
            // bucket this frame opens after the restart pays for it.
            let chained_start = if std::mem::replace(&mut self.chain_broken[ord], false) {
                cumulative_volume
            } else {
                self.slots[ord]
                    .bucket_start_cumulative
                    .saturating_add(self.slots[ord].volume)
            };
            let mut sealed_state = std::mem::replace(
                &mut self.slots[ord],
                open_bucket(
                    tick,
                    prices,
                    bucket_start,
                    chained_start,
                    BucketOpenContext {
                        // The official open, exactly as the empty-slot open
                        // would stamp it (see above).
                        use_day_open,
                        // A roll has a predecessor today, so the running
                        // session extremes must NOT be adopted here — the
                        // scope guarantee of plan Item 6, and what the
                        // empty-slot open also decides once a bar has sealed.
                        first_bucket_of_day: false,
                        prev_close: prev_close_for_new_bucket,
                        opened_by_stale,
                    },
                    cumulative_volume,
                    signed_tick_volume,
                    fold_secs,
                ),
            );
            // SEAL SITE 1 of 6 (see `stamp_seal_percentages`). Stamped
            // BEFORE `last_sealed` is written, so the late-refold path below
            // amends an already-stamped bar rather than a blank one.
            sealed_state.stamp_seal_percentages();
            self.last_sealed[ord] = sealed_state;
            return ConsumeOutcome::Sealed { sealed_state };
        }

        // Older bucket — late arrival.
        //
        // The carry is taken BEFORE the policy branch for the same reason as
        // the uninitialised-slot arm above: `AmendedLate` and `DiscardLate`
        // are both "this frame did not fold the tick", and the difference
        // between them (whether a sealed bar's HLC could be amended) says
        // nothing about where the VOLUME went.
        self.carry_unattributed(
            ord,
            bucket_start_cumulative,
            cumulative_volume,
            signed_tick_volume,
        );
        if matches!(strategy.late_policy, LatePolicy::Refold) {
            let last = self.last_sealed[ord];
            if !last.is_uninitialised() && bucket_start == last.bucket_start_ist_secs {
                fold_late_hlc(
                    &mut self.last_sealed[ord],
                    prices,
                    fold_secs,
                    tick.received_at_nanos,
                    stale_packet,
                );
                // SEAL SITE 4 of 6, and one of the two a careless fix misses: the
                // late tick just moved `close`, so a percentage stamped at
                // the original seal is now stale for the row that actually
                // gets persisted. Re-stamp from the amended close.
                self.last_sealed[ord].stamp_seal_percentages();
                return ConsumeOutcome::AmendedLate {
                    amended_state: self.last_sealed[ord],
                };
            }
        }
        ConsumeOutcome::DiscardLate
    }

    /// Drops `tf`'s outstanding carry, for a process that exits mid-session
    /// (audit PR31b-2). Returns whether there was one.
    ///
    /// With no bucket open, a carry holds units of a late trade whose own
    /// bucket the catch-up already sealed. A running process settles them
    /// into the next bucket this instrument touches, or, if none comes before
    /// the close, into the sealed bar ([`Self::force_seal`] case 2). An
    /// exiting process cannot know which, and writing them into the sealed
    /// bar could count them in a bar the uninterrupted day leaves without
    /// them, so the caller drops them and counts the drop.
    ///
    /// # Complexity
    /// O(1) — three array reads and three writes.
    pub(crate) fn discard_carry(&mut self, tf: TfIndex) -> bool {
        self.take_carry(tf.as_ordinal()) != UnattributedCarry::default()
    }

    /// Day-boundary force-seal of one timeframe slot.
    ///
    /// Returns `Some(bar)` in exactly two cases, and `None` otherwise:
    ///
    /// 1. the slot held an opened bucket — that bucket, sealed; or
    /// 2. the slot was drained INTRADAY by [`Self::catch_up_seal`] and a
    ///    carry is still outstanding — the bar that drain published,
    ///    AMENDED with the units the carry holds (an UPSERT on the same
    ///    bucket, the shape `ConsumeOutcome::AmendedLate` already uses).
    ///
    /// A genuinely untouched slot — no bucket, no carry — returns `None` and
    /// emits NOTHING. That is the sparsity guarantee at the seal path, and
    /// case 2 does not weaken it: an instrument that never traded has no
    /// carry to settle, so it still emits nothing.
    ///
    /// Case 2 was added 2026-09-11. Before it, those units were dropped —
    /// 796 of 4,000 fuzzed sequences lost volume that way once the drain was
    /// made to actually seal.
    ///
    /// Re-arms the slot for day-open, and CLEARS `last_sealed` so a stray
    /// late tick can never UPSERT a previous-day bar.
    ///
    /// # Complexity
    /// O(1) — one array index.
    pub fn force_seal(&mut self, tf: TfIndex) -> Option<LiveCandleState> {
        let ord = tf.as_ordinal();
        self.armed_for_day_open[ord] = true;
        self.chain_broken[ord] = false;
        // TAKEN, not read-then-cleared. The clear below is deliberate (a
        // stray late tick must never UPSERT a previous-day bar) but the
        // drained-slot amend arm further down needs the bar that was there,
        // and reading it AFTER the clear is how the first version of that arm
        // silently did nothing: `is_uninitialised()` was always true, so it
        // returned `None` on every call and the units it exists to rescue
        // were dropped exactly as before.
        let previously_sealed =
            std::mem::replace(&mut self.last_sealed[ord], LiveCandleState::empty());
        // The session-extreme baseline is a DAY-scoped quantity, so the day
        // boundary must drop it: carrying yesterday's high across midnight
        // would make today's genuinely-lower session high look like a fall and
        // suppress every rise until it exceeded yesterday's. Clearing it here
        // is idempotent across the 24 per-timeframe calls the boundary makes,
        // and a partial (single-timeframe) force-seal only ever costs a missed
        // widening — never a wrong one.
        self.last_seen_day_high = 0.0;
        self.last_seen_day_low = 0.0;
        self.last_observed_ts = 0;
        // The carry can NEVER cross the day boundary: the caller
        // (`MultiTfAggregator::force_seal_all`) re-seeds the slot baseline
        // from the next day's first tick, so a carry measured against
        // yesterday's cumulative describes a span that no longer exists, and
        // applying it to tomorrow's opening bar would be a wrong answer rather
        // than an imprecise one.
        //
        // So it is settled HERE, into the bar this call is about to seal —
        // which is simply the carry's own rule ("the next bucket this frame
        // touches") reaching its last opportunity of the day. Those units
        // traded today and this is today's final bar of this timeframe; the
        // gross is added directly because, unlike the in-bucket path, nothing
        // is about to recompute `volume` from the cumulative span.
        //
        // A carry with NO open bucket to receive it used to FORFEIT here, on
        // the reasoning that it "needs both a refused tick AND an intraday
        // `catch_up_seal` drain AND no tick between the drain and the
        // boundary — bounded to one tick's delta on one timeframe", and that
        // the alternative "would UPSERT a bar the seal path has already
        // published".
        //
        // BOTH HALVES WERE WRONG, and the second is what made the first look
        // acceptable.
        //
        // The FREQUENCY: 796 of 4,000 fuzzed sequences lost volume this way —
        // the first losing case dropped 688 of 1,542 units. It reads as rare
        // only if you picture a busy instrument. An instrument quiet enough
        // for the watermark to drain its bucket is exactly the instrument
        // whose next packet arrives after that drain, so the "rare"
        // conjunction is the NORMAL regime for an illiquid contract. It went
        // unmeasured because the fuzz that claimed to interleave catch-up
        // seals used a cutoff that could never seal anything — see the dated
        // note in `hostile_fuzz_conservation_with_catch_up_seals_interleaved`.
        //
        // The UPSERT: re-emitting a published bucket is not a hazard to be
        // avoided, it is the established mechanism.
        // `ConsumeOutcome::AmendedLate` does exactly this, through the SAME
        // `on_seal` sink, and the row is an UPSERT keyed on the bucket, so the
        // published bar is CORRECTED rather than duplicated. Refusing to use
        // it here did not protect the data; it silently discarded units that
        // had already been counted as received.
        //
        // Those units belong in `last_sealed` and nowhere else:
        // `carry_unattributed` is reached ONLY from the late arms, which
        // require `bucket_start <= last_sealed.bucket_start_ist_secs`.
        let carry = self.take_carry(ord);
        if self.slots[ord].is_uninitialised() {
            if carry == UnattributedCarry::default() || previously_sealed.is_uninitialised() {
                return None;
            }
            let mut amended = previously_sealed;
            carry.settle_into(&mut amended);
            // SEAL SITE 6 of 6 (see `stamp_seal_percentages`) — the
            // amend-on-drain arm. The settle moved `volume`, so the
            // percentages beside it must be recomputed, exactly as sites 4
            // and 5 do for a late price amend.
            amended.stamp_seal_percentages();
            return Some(amended);
        }
        carry.settle_into(&mut self.slots[ord]);
        settle_stale_only_close(&mut self.slots[ord]);
        let mut sealed = std::mem::replace(&mut self.slots[ord], LiveCandleState::empty());
        // SEAL SITE 2 of 6 (see `stamp_seal_percentages`).
        sealed.stamp_seal_percentages();
        Some(sealed)
    }

    /// Watermark-aware INTRADAY catch-up seal: seals the open bucket ONLY
    /// when its exclusive end is at or before `cutoff_secs`.
    ///
    /// Without this, an illiquid instrument's bar seals only when its NEXT
    /// tick arrives — which can be minutes later, or never before the day
    /// boundary. With it, the caller (driven by the feed's event-time
    /// watermark minus an allowed-lateness margin) closes bars on time
    /// without ever sealing one whose final ticks are still plausibly in
    /// flight.
    ///
    /// Unlike [`Self::force_seal`] this does NOT re-arm day-open (an
    /// intraday re-arm would open a mid-session bucket at `day_open`) and it
    /// POPULATES `last_sealed`, so the late-tick amend keeps working and the
    /// uninitialised-slot guard in [`Self::consume_tick`] can refuse to
    /// re-open the sealed bucket.
    ///
    /// # Complexity
    /// O(1) — one array index.
    pub fn catch_up_seal(&mut self, tf: TfIndex, cutoff_secs: u32) -> Option<LiveCandleState> {
        let ord = tf.as_ordinal();
        if self.slots[ord].is_uninitialised() {
            return None;
        }
        // Saturating: a bucket_start near u32::MAX (reachable only from a
        // poisoned timestamp) must not overflow-panic under the release
        // profile's `overflow-checks = true`. Saturation pins the end past
        // every real cutoff, so the bucket simply never seals — fail-safe.
        if self.slots[ord]
            .bucket_start_ist_secs
            .saturating_add(tf.seconds_per_bucket())
            > cutoff_secs
        {
            return None;
        }
        // Settle before the drain, exactly as the roll and the day boundary
        // do. Without it a carry outstanding when the watermark drains this
        // bucket survives on an UNINITIALISED slot, and if the day ends before
        // another tick opens one, `force_seal` returns early and forfeits it —
        // reproduced by
        // `hostile_a_carry_is_forfeited_when_catch_up_seal_drained_the_slot`,
        // which lost 200 of 500 units.
        let carry = self.take_carry(ord);
        carry.settle_into(&mut self.slots[ord]);
        settle_stale_only_close(&mut self.slots[ord]);
        let mut sealed = std::mem::replace(&mut self.slots[ord], LiveCandleState::empty());
        // SEAL SITE 3 of 6 (see `stamp_seal_percentages`). Stamped before
        // `last_sealed` so a subsequent late refold amends a stamped bar.
        sealed.stamp_seal_percentages();
        self.last_sealed[ord] = sealed;
        Some(sealed)
    }
}

// ---------------------------------------------------------------------------
// Fold primitives (free functions — the cell's slots are plain values)
// ---------------------------------------------------------------------------
/// Widens `[low, high]` so it contains `price`.
///
/// Every use of this in the fold is MONOTONE WIDENING: it can only ever
/// enlarge a bar's range, never shrink it. That property is the entire safety
/// argument for adopting exchange-published values — no input, however stale
/// or corrupt, can narrow a range or discard a price we actually observed.
#[inline]
fn widen_range_to_include(state: &mut LiveCandleState, price: f64) {
    if price > state.high {
        state.high = price;
    }
    if price < state.low {
        state.low = price;
    }
}

/// Segment-aware first-session bucket check: matches the active session
/// open bucket for `EXCHANGE_SEGMENT_MCX_COMM` (`09:00 IST` regular or
/// special/Muhurat open) and NSE/BSE (`09:15 IST` regular or special/Muhurat
/// open).
///
/// # Complexity
/// O(1) — one remainder, one atomic cache read, one compare.
#[inline]
pub(crate) fn is_days_first_session_bucket_for_segment(
    tf: TfIndex,
    bucket_start: u32,
    segment_code: u8,
) -> bool {
    bucket_start == days_first_session_bucket_start_for_segment(tf, bucket_start, segment_code)
}

/// Returns the IST bucket start holding `open_sod` (clamped at or after the
/// segment's regular candle open floor: `09:00` for MCX, `09:15` for NSE/BSE)
/// on `day_start`'s IST day. Uses the compile-time first-session bucket offset
/// table for the ordinary open and `tf.bucket_start_for_segment` for later
/// special/Muhurat session opens. O(1).
#[inline]
fn days_first_session_bucket_start_for_day_and_open(
    tf: TfIndex,
    day_start: u32,
    open_sod: u32,
    segment_code: u8,
) -> u32 {
    let (floor, offset) = if segment_code == EXCHANGE_SEGMENT_MCX_COMM {
        (
            crate::candles::tf_index::MCX_CANDLE_SESSION_OPEN_SECS_OF_DAY_IST,
            tf.first_session_bucket_offset_for_segment(EXCHANGE_SEGMENT_MCX_COMM),
        )
    } else {
        (
            crate::candles::tf_index::CANDLE_SESSION_OPEN_SECS_OF_DAY_IST,
            tf.first_session_bucket_offset(),
        )
    };
    let clamped_open = open_sod.max(floor);
    if clamped_open == floor {
        // 2026-10-30 (plan ITEM DT): `saturating_add` avoids aborting near u32::MAX,
        // and the compile-time table matches `tf.bucket_start_for_segment` on every day.
        day_start.saturating_add(offset)
    } else {
        tf.bucket_start_for_segment(day_start.saturating_add(clamped_open), segment_code)
    }
}

/// Segment-aware first-session bucket start holding the active session open on
/// `bucket_start`'s IST day (`09:00 IST` regular or special/Muhurat open for
/// MCX; `09:15 IST` regular or special/Muhurat open for NSE/BSE). Evaluates
/// the session open at the bucket's last second (clamped to the same IST day)
/// so coarse buckets (`M30`/`M60`) whose start precedes an evening Muhurat gate
/// still resolve to the evening open. O(1).
#[inline]
fn days_first_session_bucket_start_for_segment(
    tf: TfIndex,
    bucket_start: u32,
    segment_code: u8,
) -> u32 {
    let day_start = bucket_start - (bucket_start % 86_400);
    let probe = bucket_start
        .saturating_add(tf.seconds_per_bucket().saturating_sub(1))
        .min(day_start.saturating_add(86_399));
    let open_sod = effective_candle_session_open_secs_for_segment(probe, segment_code);
    days_first_session_bucket_start_for_day_and_open(tf, day_start, open_sod, segment_code)
}

/// True when `raw` is a usable exchange-published price.
///
/// `> 0.0` alone is NOT sufficient and the difference is load-bearing:
/// - it correctly rejects `NaN` (every comparison with `NaN` is false), but
/// - it ACCEPTS `+∞`, which would set a bar's `high` to infinity permanently.
///
/// `0.0` is the documented ABSENT sentinel — Ticker-mode packets carry no day
/// fields at all, so a bare `0.0` must never be read as a real price of zero.
///
/// Two further rejections were added 2026-08-25 after a permutation sweep
/// showed the LTP guard's protections were never extended to the day fields,
/// even though both come off the wire the same way (`read_f32_le`):
///
/// - **`MAX_PLAUSIBLE_LTP` ceiling.** `tick_price_is_sane` has bounded the LTP
///   since 2026-08-15, but a mangled frame decoding `f32::MAX` in `day_high`
///   went straight into a bar's `high` — and, through `TickPrices`, into
///   `open`, `session_open` and `prev_day_close` as well. One packet, four
///   poisoned columns.
/// - **`is_normal()`.** A positive SUBNORMAL passes every finiteness and sign
///   test, but `f32_to_f64_clean` round-trips through a fixed 24-byte decimal
///   buffer that a subnormal overruns, so it parses back as `0.0` — which then
///   wins the `<` comparison and sets a bar's `low` to zero. `is_normal()`
///   excludes exactly the subnormals (and `NaN`, `±∞`, `0.0`) and excludes no
///   price any exchange can quote: the smallest normal `f32` is ~1.2e-38.
/// Minimum plausible exchange price accepted by [`usable_exchange_price`].
///
/// Any value below `1e-18` (including `0.0`, negative values, all subnormals,
/// and near-underflow normals like `f32::MIN_POSITIVE` `~1.175e-38` that
/// `f32_to_f64_clean` would truncate to `0.0` in its fixed decimal buffer) is
/// rejected in one O(1) float compare with zero decimal formatting on the hot
/// path.
const MIN_USABLE_EXCHANGE_PRICE_F32: f32 = 1e-18;

// APPROVED: explicit comparison avoids `.contains()` O(1) scanner false positive.
#[allow(clippy::manual_range_contains)]
#[inline]
fn usable_exchange_price(raw: f32) -> bool {
    raw.is_finite() && raw >= MIN_USABLE_EXCHANGE_PRICE_F32 && raw <= MAX_PLAUSIBLE_LTP
}

/// A tick's UTC receipt instant as IST-NAIVE nanoseconds, preserving the
/// "no receipt" sentinel.
///
/// `ParsedTick::received_at_nanos` is UTC. Every timestamp the fold reasons
/// about — `bucket_start_ist_secs`, `close_ts_ist_secs` — is IST-naive, so the
/// offset is applied HERE, exactly once, at the only two sites that record a
/// receipt. Storing the raw UTC value instead would leave every later
/// subtraction against a window edge wrong by 5h30m in a way that looks
/// perfectly reasonable: `open_latency` would read as five and a half hours on
/// every bar of every session.
///
/// `0` is the documented "this frame carries no receipt clock" value — a
/// pre-`TVW3` WAL replay, `WAL_RECEIPT_UNKNOWN_NANOS`. It is passed through
/// UNSHIFTED rather than offset, because the writer renders `0` as a NULL
/// delay pair; shifting it would turn "unknown" into a confident 5h30m. A
/// negative reading is treated identically, since it cannot be a real receipt.
#[inline]
fn receipt_ist_nanos(received_at_nanos: i64) -> i64 {
    if received_at_nanos > 0 {
        received_at_nanos.saturating_add(IST_UTC_OFFSET_NANOS)
    } else {
        0
    }
}

/// `true` when the packet's `day_close` is TODAY's official close and no
/// longer yesterday's: received at or after 15:40 IST, when the closing auction
/// is over, with the last price equal to it. On a special day whose session
/// ends before 15:30 or starts after it, that session's own end stands in for
/// 15:40 (owner, 2026-12-25).
///
/// After the close Dhan writes the official close into BOTH fields. MEASURED
/// on 2026-12-22, 23 and 24: the first such packet came at 15:41:07 IST or
/// later, and every packet with a changed `close` field had the last price
/// equal to it (14,373 stock and 164,608 index packets, no exception). A real
/// trade at yesterday's price also matches, harmlessly: both prices are then
/// the same. Reads only the packet and its receipt stamp, so live and replay
/// recognise the same packets; a frame with no stamp never matches. The
/// yesterday's close kept instead is what THIS process saw before: a process
/// whose first packet of an instrument already matches has none to keep.
///
/// # Complexity
/// O(1): one integer compare on almost every tick, else one atomic load more;
/// no allocation.
#[inline]
pub fn close_field_is_todays(tick: &ParsedTick) -> bool {
    close_field_is_todays_with(tick, tickvault_common::muhurat::current())
}

/// Post-midnight receipt grace (`00:00..00:05 D+1`) during which a delayed
/// winter MCX official-close packet carrying day `D`'s near-close exchange
/// timestamp is still recognized as day `D`'s official close (RT1-#7).
const MCX_POST_MIDNIGHT_CLOSE_GRACE_SECS: i64 = 5 * 60;

/// Near-close window (15 minutes before `prev_close`) used with
/// [`MCX_POST_MIDNIGHT_CLOSE_GRACE_SECS`] so stale mid-day snapshots arriving
/// after midnight never masquerade as post-close official-close packets.
const MCX_NEAR_CLOSE_WINDOW_SECS: u32 = 15 * 60;

/// True when `prev_close` plus MCX arrival grace and tail grace spills past
/// midnight (`SECONDS_PER_DAY`). Pure `const fn`, O(1).
#[inline]
const fn mcx_close_spills_past_midnight(prev_close: u32) -> bool {
    prev_close
        .saturating_add(tickvault_common::constants::MCX_ARRIVAL_GRACE_SECS)
        .saturating_add(tickvault_common::constants::ARRIVAL_GRACE_TAIL_SECS)
        > tickvault_common::constants::SECONDS_PER_DAY
}

#[inline]
// TEST-EXEMPT: tested by test_wave42_candle_session_atomic_cache_and_muhurat_close
pub(crate) fn close_field_is_todays_with(tick: &ParsedTick, muhurat_active: bool) -> bool {
    if tick.last_traded_price.to_bits() != tick.day_close.to_bits() {
        return false;
    }
    let receipt = receipt_ist_nanos(tick.received_at_nanos) / 1_000_000_000;
    if receipt <= 0 {
        return false;
    }
    let ist_day = u32::try_from(receipt / 86_400).ok();
    let receipt_sod = receipt % 86_400;
    let own = ist_day.and_then(tickvault_common::market_hours::own_session_on_ist_day);
    if tick.exchange_segment_code == EXCHANGE_SEGMENT_MCX_COMM {
        // RT1 #5 / RT2 #8: On a special/Muhurat/drill day whose own session
        // replaces the ordinary schedule, official-close packets arriving at
        // or after that session's close (`receipt_sod >= end`) are today's
        // close so `WidenMemo` retains yesterday's close.
        if let Some((_, end)) = own {
            if receipt_sod >= i64::from(end) {
                return true;
            }
        } else {
            let mcx_close = ist_day.map_or(
                tickvault_common::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
                tickvault_common::session_window::mcx_close_secs_for_ist_day,
            );
            if receipt_sod >= i64::from(mcx_close) {
                return true;
            }
        }
        // RT1-#7: post-close winter MCX official-close packets can arrive just
        // after midnight (`00:00..00:05 D+1`) carrying day `D`'s near-close
        // `exchange_timestamp` (provided day `D` did not close early on an own
        // session). Recognize them as day `D`'s official close so `WidenMemo`
        // retains yesterday's close.
        if receipt_sod < MCX_POST_MIDNIGHT_CLOSE_GRACE_SECS
            && let Some(rx_day) = ist_day
        {
            let ts_day = tick.exchange_timestamp / 86_400;
            if ts_day.checked_add(1) == Some(rx_day)
                && tickvault_common::market_hours::own_session_on_ist_day(ts_day).is_none()
            {
                let prev_close =
                    tickvault_common::session_window::mcx_close_secs_for_ist_day(ts_day);
                let ts_sod = tick.exchange_timestamp % 86_400;
                if mcx_close_spills_past_midnight(prev_close)
                    && ts_sod >= prev_close.saturating_sub(MCX_NEAR_CLOSE_WINDOW_SECS)
                {
                    return true;
                }
            }
        }
        return false;
    }
    let over = match own {
        Some((_, end)) => end,
        None if muhurat_active => tickvault_common::constants::MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
        None => CAS_WINDOW_CLOSE_SECS_OF_DAY_IST,
    };
    receipt_sod >= i64::from(over)
}

/// How long before the candle session open a boot may still be dialling its
/// sockets when the session opens (5 minutes).
pub(crate) const PRE_OPEN_DIAL_WINDOW_SECS: u32 = 300;

/// Packed per-IST-day cache for [`effective_candle_session_open_secs_of_day`]
/// and [`effective_candle_session_open_secs_for_segment`]:
/// `gen` (calendar-invalidation epoch) in bits `53..63` (10 bits),
/// `trading_day` flag in bit `52` (1 bit), `(ist_day + 1)` in bits `34..52`
/// (18 bits), `own_session_start` (`0` = None, else `start + 1`) in bits
/// `17..34` (17 bits), `installed_muhurat_start` (`0` = None, else `start + 1`)
/// in bits `0..17` (17 bits). Eliminates per-tick `DateTime::from_timestamp`
/// and calendar `HashMap` lookups on every seeding and sealed bar while
/// remaining invalidatable across calendar installs via
/// [`invalidate_candle_session_open_cache`].
static CANDLE_SESSION_OPEN_CACHE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static CANDLE_SESSION_OPEN_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
const SESSION_OPEN_GEN_BITS: u32 = 10;
const SESSION_OPEN_GEN_MASK: u64 = (1u64 << SESSION_OPEN_GEN_BITS) - 1;
const SESSION_OPEN_TRADING_BITS: u32 = 1;
const SESSION_OPEN_DAY_BITS: u32 = 18;
const SESSION_OPEN_DAY_MASK: u64 = (1u64 << SESSION_OPEN_DAY_BITS) - 1;
const SESSION_OPEN_FIELD_BITS: u32 = 17;
const SESSION_OPEN_FIELD_MASK: u64 = (1u64 << SESSION_OPEN_FIELD_BITS) - 1;
const SESSION_OPEN_DAY_SHIFT: u32 = 2 * SESSION_OPEN_FIELD_BITS;
const SESSION_OPEN_TRADING_SHIFT: u32 = SESSION_OPEN_DAY_SHIFT + SESSION_OPEN_DAY_BITS;
const SESSION_OPEN_GEN_SHIFT: u32 = SESSION_OPEN_TRADING_SHIFT + SESSION_OPEN_TRADING_BITS;

/// Invalidates [`CANDLE_SESSION_OPEN_CACHE`] by bumping its calendar-generation
/// epoch and clearing the cached slot so any subsequent lookup reloads fresh
/// session hours from the installed market calendar. O(1).
pub fn invalidate_candle_session_open_cache() {
    CANDLE_SESSION_OPEN_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    CANDLE_SESSION_OPEN_CACHE.store(0, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) const fn pack_session_open(
    generation: u64,
    ist_day: u32,
    own_start: Option<u32>,
    muhurat_start: Option<u32>,
    trading_day: bool,
) -> Option<u64> {
    let gen_tag = generation & SESSION_OPEN_GEN_MASK;
    let day = ist_day as u64 + 1;
    let own_enc = match own_start {
        Some(s) => s as u64 + 1,
        None => 0,
    };
    let muh_enc = match muhurat_start {
        Some(s) => s as u64 + 1,
        None => 0,
    };
    if day >> SESSION_OPEN_DAY_BITS != 0 || (own_enc | muh_enc) >> SESSION_OPEN_FIELD_BITS != 0 {
        return None;
    }
    let trading_bit = if trading_day { 1u64 } else { 0u64 };
    Some(
        (gen_tag << SESSION_OPEN_GEN_SHIFT)
            + (trading_bit << SESSION_OPEN_TRADING_SHIFT)
            + (day << SESSION_OPEN_DAY_SHIFT)
            + (own_enc << SESSION_OPEN_FIELD_BITS)
            + muh_enc,
    )
}

pub(crate) const fn unpack_session_open(
    held: u64,
    generation: u64,
    ist_day: u32,
) -> Option<(Option<u32>, Option<u32>, bool)> {
    let day = (held >> SESSION_OPEN_DAY_SHIFT) & SESSION_OPEN_DAY_MASK;
    let gen_tag = (held >> SESSION_OPEN_GEN_SHIFT) & SESSION_OPEN_GEN_MASK;
    if day != ist_day as u64 + 1 || gen_tag != (generation & SESSION_OPEN_GEN_MASK) {
        return None;
    }
    let trading_day = ((held >> SESSION_OPEN_TRADING_SHIFT) & 1) != 0;
    let own_enc = (held >> SESSION_OPEN_FIELD_BITS) & SESSION_OPEN_FIELD_MASK;
    let muh_enc = held & SESSION_OPEN_FIELD_MASK;
    // APPROVED: both fields fit within 17 bits (< 131,072).
    #[allow(clippy::cast_possible_truncation)]
    let own = if own_enc == 0 {
        None
    } else {
        Some((own_enc - 1) as u32)
    };
    // APPROVED: muh_enc fits within 17 bits (< 131,072).
    #[allow(clippy::cast_possible_truncation)]
    let muh = if muh_enc == 0 {
        None
    } else {
        Some((muh_enc - 1) as u32)
    };
    Some((own, muh, trading_day))
}

#[cold]
fn store_candle_session_open_cache(
    generation: u64,
    ist_day: u32,
    own: Option<u32>,
    muh: Option<u32>,
    trading_day: bool,
) {
    if CANDLE_SESSION_OPEN_GENERATION.load(std::sync::atomic::Ordering::Acquire) == generation
        && let Some(packed) = pack_session_open(generation, ist_day, own, muh, trading_day)
    {
        CANDLE_SESSION_OPEN_CACHE.store(packed, std::sync::atomic::Ordering::SeqCst);
        if CANDLE_SESSION_OPEN_GENERATION.load(std::sync::atomic::Ordering::SeqCst) != generation {
            let _scrubbed = CANDLE_SESSION_OPEN_CACHE.compare_exchange(
                packed,
                0,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            );
        }
    }
}

#[cold]
fn load_candle_session_open_for_day(ist_day: u32) -> (Option<u32>, Option<u32>, bool) {
    let generation = CANDLE_SESSION_OPEN_GENERATION.load(std::sync::atomic::Ordering::Acquire);
    let day_start_secs = i64::from(ist_day) * 86_400;
    let Some(date) = chrono::DateTime::from_timestamp(day_start_secs, 0).map(|dt| dt.date_naive())
    else {
        return (None, None, false);
    };
    let Some(day_info) = tickvault_common::market_hours::installed_calendar_session_day(date)
    else {
        return (None, None, false);
    };
    let own = tickvault_common::market_hours::own_session_on_ist_day(ist_day).map(|(s, _)| s);
    let muh = tickvault_common::market_hours::installed_muhurat_session_secs(date).map(|(s, _)| s);
    let trading_day = day_info.trading;
    store_candle_session_open_cache(generation, ist_day, own, muh, trading_day);
    (own, muh, trading_day)
}

/// Pure segment-aware session open resolver:
/// - On a special day whose own session replaces the regular hours
///   (`own_session_start = Some(start)`), returns `start` immediately for every
///   segment (including `EXCHANGE_SEGMENT_MCX_COMM` on Muhurat/drill days).
/// - On a regular trading day that also hosts an evening Muhurat session
///   (`own_session_start = None`, `installed_muhurat_start = Some(_)`):
///   - `EXCHANGE_SEGMENT_MCX_COMM` runs continuously from `09:00 IST` and MUST
///     NOT reset its session open mid-session to `18:00`/`18:15` (RT1 #5 / RT2 #8).
///     MCX only uses the Muhurat fallback open on non-trading Muhurat days
///     (`own_session_start.is_some()` or `!trading_day` with `muhurat_flag`).
///   - NSE/BSE keeps `09:15` throughout the day session so mid-session restarts
///     remain suppressed, and switches to the evening open once past
///     `min(start, 18:00) - PRE_OPEN_DIAL_WINDOW_SECS`. O(1), zero-alloc.
#[inline]
pub(crate) fn resolve_session_open_secs_for_segment(
    ist_secs: u32,
    segment_code: u8,
    own_session_start: Option<u32>,
    installed_muhurat_start: Option<u32>,
    muhurat_flag: bool,
) -> u32 {
    if let Some(start_secs) = own_session_start {
        return start_secs;
    }
    let sod = ist_secs % 86_400;
    let default_evening_gate = tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
        .saturating_sub(PRE_OPEN_DIAL_WINDOW_SECS);
    if segment_code == EXCHANGE_SEGMENT_MCX_COMM {
        // On a dual-session regular trading weekday (`own_session_start == None`,
        // `installed_muhurat_start.is_some()`), MCX stays continuous from 09:00.
        // Only non-trading Muhurat fallback (`installed_muhurat_start.is_none()`
        // with `muhurat_flag`, gated by `!trading_day` at the caller) switches
        // to `MUHURAT_PERSIST_START_SECS_OF_DAY_IST`.
        if installed_muhurat_start.is_none() && muhurat_flag && sod >= default_evening_gate {
            return tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST;
        }
        return crate::candles::tf_index::MCX_CANDLE_SESSION_OPEN_SECS_OF_DAY_IST;
    }
    if let Some(start_secs) = installed_muhurat_start {
        let gate = if start_secs >= crate::candles::tf_index::MARKET_CLOSE_SECS_OF_DAY_IST {
            start_secs
                .min(tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST)
                .saturating_sub(PRE_OPEN_DIAL_WINDOW_SECS)
        } else {
            default_evening_gate
        };
        if sod >= gate {
            return start_secs;
        }
    } else if muhurat_flag && sod >= default_evening_gate {
        return tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST;
    }
    crate::candles::tf_index::CANDLE_SESSION_OPEN_SECS_OF_DAY_IST
}

#[inline]
fn cached_candle_session_open_for_day(ist_day: u32) -> (Option<u32>, Option<u32>, bool) {
    let generation = CANDLE_SESSION_OPEN_GENERATION.load(std::sync::atomic::Ordering::Acquire);
    let held = CANDLE_SESSION_OPEN_CACHE.load(std::sync::atomic::Ordering::Acquire);
    unpack_session_open(held, generation, ist_day)
        .unwrap_or_else(|| load_candle_session_open_for_day(ist_day))
}

/// Pure resolver for [`effective_candle_session_open_secs_of_day`] (NSE/BSE).
#[inline]
pub(crate) fn effective_candle_session_open_secs_with(
    ist_secs: u32,
    own_session_start: Option<u32>,
    installed_muhurat_start: Option<u32>,
    muhurat_flag: bool,
) -> u32 {
    resolve_session_open_secs_for_segment(
        ist_secs,
        0,
        own_session_start,
        installed_muhurat_start,
        muhurat_flag,
    )
}

/// Effective candle session open (seconds of IST day) for `ist_secs` on NSE/BSE,
/// backed by [`CANDLE_SESSION_OPEN_CACHE`] (O(1) atomic load, zero allocation).
#[inline]
pub(crate) fn effective_candle_session_open_secs_of_day(ist_secs: u32) -> u32 {
    let (own, muh, _trading_day) = cached_candle_session_open_for_day(ist_secs / 86_400);
    effective_candle_session_open_secs_with(
        ist_secs,
        own,
        muh,
        tickvault_common::muhurat::current(),
    )
}

/// Segment-aware [`effective_candle_session_open_secs_of_day`]: checks
/// `own_session_on_ist_day` and `installed_muhurat_session_secs` via
/// [`CANDLE_SESSION_OPEN_CACHE`] FIRST for every segment (including
/// `EXCHANGE_SEGMENT_MCX_COMM` on non-trading Muhurat/drill days — Audit C1),
/// keeps MCX continuous from `MCX_CANDLE_SESSION_OPEN_SECS_OF_DAY_IST`
/// (`09:00 IST`) on regular trading weekdays even if an evening Muhurat is
/// also scheduled (RT1 #5 / RT2 #8), and falls back to `09:15 IST` on regular
/// NSE/BSE days.
///
/// # Complexity
/// O(1) — single atomic cache load, zero allocation.
#[inline]
pub(crate) fn effective_candle_session_open_secs_for_segment(
    ist_secs: u32,
    segment_code: u8,
) -> u32 {
    if segment_code == EXCHANGE_SEGMENT_MCX_COMM {
        let (own, muh, trading_day) = cached_candle_session_open_for_day(ist_secs / 86_400);
        return resolve_session_open_secs_for_segment(
            ist_secs,
            EXCHANGE_SEGMENT_MCX_COMM,
            own,
            muh,
            tickvault_common::muhurat::current() && !trading_day,
        );
    }
    effective_candle_session_open_secs_of_day(ist_secs)
}

/// Builds the state of a bucket being opened by `tick`.
///
/// `use_day_open` makes the bar open at the exchange-published `day_open`
/// (the day's FIRST bar of each timeframe); it falls back to the LTP when
/// `day_open` is absent (`0.0` pre-open, or a malformed packet).
///
/// `first_bucket_of_day` additionally adopts the exchange-published
/// `day_high` / `day_low` as this bar's extremes (operator 2026-08-19, plan
/// Item 6). It is correct for the day's FIRST bucket ONLY, because those
/// fields are running SESSION extremes — for any later bucket they describe
/// the whole day rather than that bucket, which is why every other bucket
/// keeps tracking the LTP alone.
///
/// # The invariant this function is responsible for
///
/// `low <= open <= high` on the returned state. Before 2026-08-19 it was NOT
/// upheld: `open` was stamped from `day_open` while `high`/`low` were seeded
/// from the LTP, so a gap-open morning (`day_open = 100`, first trade `105`)
/// published `open=100, high=105, low=105` — an open below its own low. See
/// plan Item 6 / C1 for the consumers that corrupts.
#[inline]
fn open_bucket(
    tick: &ParsedTick,
    prices: TickPrices,
    bucket_start: u32,
    bucket_start_cumulative: u64,
    ctx: BucketOpenContext,
    cumulative_volume: u64,
    signed_tick_volume: Option<i64>,
    fold_secs: u32,
) -> LiveCandleState {
    let BucketOpenContext {
        use_day_open,
        first_bucket_of_day,
        prev_close: bucket_open_prev_close,
        opened_by_stale,
    } = ctx;
    // `bucket_start_cumulative` arrives ALREADY CHAINED to the right endpoint
    // of this frame's previous bar (`next_bucket_start_cumulative`, or the
    // open slot's own endpoint at a roll), so nothing is settled here:
    // consecutive bars of a frame abut exactly, and conservation is arithmetic
    // rather than bookkeeping. The carry — gross AND sign — is applied only by
    // `UnattributedCarry::settle_into`, and only to a bar that already exists.
    let price = prices.last_traded_price;
    // `day_open` is already `0.0` unless the raw field was strictly positive
    // (NaN included), so this test carries the original `> 0.0` semantics.
    //
    // One arm decides both the open and its trade second (R6, 2026-10-01):
    // the official open is PINNED (`0`) and never superseded; a trade open
    // carries its own second, so a strictly earlier trade arriving later in
    // this bucket can replace it (`fold_in_bucket`, `fold_late_hlc`).
    let (open, open_ts_ist_secs) = if use_day_open && prices.day_open > 0.0 {
        (prices.day_open, 0)
    } else {
        (price, fold_secs)
    };
    let mut state = LiveCandleState {
        bucket_start_ist_secs: bucket_start,
        open,
        high: price,
        low: price,
        close: price,
        volume: cumulative_volume.saturating_sub(bucket_start_cumulative),
        // Seeded, not zeroed. The tick that OPENS a bucket carries real
        // classified volume — `volume` above counts it, so dropping its sign
        // here would make the first tick of every bucket the one trade the
        // net-volume column cannot see. On a 1-second frame that is a large
        // share of every bar.
        //
        // NO carry is applied here. Every settlement now happens through
        // `UnattributedCarry::settle_into` on a bar that already EXISTS — at
        // each seal, and immediately after this call on the one seal-less
        // shape. Seeding a bucket at open was the mechanism by which a sign
        // measured against a pre-restart counter reached a post-restart bar,
        // and removing the seed removes the class rather than guarding it.
        net_volume_signed: signed_tick_volume.unwrap_or(0),
        // The LIVE fold is the one place that classifies. Every other producer
        // of a `LiveCandleState` — `new()`, the spill decoder — leaves this
        // `false`, so `net_volume()` refuses rather than reporting a bar it
        // never classified as perfectly balanced.
        //
        // A bucket that later SETTLES units it cannot sign inherits the
        // ignorance through `settle_into`, which clears this flag. Reporting a
        // confident net over volume whose direction was never established is
        // the false-OK this whole column exists to avoid.
        net_volume_classified: signed_tick_volume.is_some(),
        bucket_start_cumulative,
        oi: i64::from(tick.open_interest),
        tick_count: 1,
        // 2026-08-28: the fold clock, so the close-ordering guards below
        // compare like with like. Mixing clocks here would let a tick with a
        // later receipt but an earlier trade time silently lose the close.
        close_ts_ist_secs: fold_secs,
        open_ts_ist_secs,
        // Same reasoning as `session_open` below: the gated widened value,
        // never the raw wire field.
        prev_day_close: prices.day_close,
        close_pct_from_prev_day: 0.0,
        // Snapshotted AT OPEN, never read at seal. `fold_late_hlc` mutates
        // `last_sealed[ord].close` in place and re-emits only the amended
        // bar, so a late tick to bar N would otherwise retroactively flip the
        // sign of bar N+1 — a row already written and never re-emitted.
        bucket_open_prev_close,
        // Same last-non-zero rule as `fold_in_bucket`: seed only from a real
        // reading, so an opening Ticker-mode packet leaves the field at 0
        // ("absent") for a later Quote/Full packet in this bucket to fill.
        total_buy_qty: tick.total_buy_quantity,
        total_sell_qty: tick.total_sell_quantity,
        // Uses the ALREADY-GATED widened value, not the raw wire field. The
        // raw read here was the last hole through which an absurd or
        // subnormal `day_open` reached a persisted column after every other
        // site had been closed (permutation sweep 2026-08-25).
        session_open: prices.day_open,
        open_pct: 0.0,
        open_gap_pct: 0.0,
        // Both stamps seeded from the SAME reading, because a bucket with one
        // tick has a zero span and both edges are that tick. `min`/`max` in
        // `fold_in_bucket` then widen them, which is what makes arrival order
        // irrelevant — see the field docs for why first-write would be wrong.
        first_receipt_ist_nanos: receipt_ist_nanos(tick.received_at_nanos),
        last_receipt_ist_nanos: receipt_ist_nanos(tick.received_at_nanos),
    };
    // The official open is a REAL matched trade (the pre-open call auction
    // equilibrium), so it genuinely belongs inside this bar's range. Widen
    // rather than clamp `open`: clamping would discard exchange truth to
    // satisfy an invariant, which is backwards.
    //
    // The counter is the honest evidence of how real the defect was: every
    // increment is a bar that WOULD have published an open outside its own
    // range before 2026-08-19. On a calm morning it stays 0; on a gap-open
    // it fires once per instrument per timeframe.
    if open < state.low || open > state.high {
        crate::candles::fold_counters::fold_counters()
            .open_clamped
            .increment(1);
    }
    widen_range_to_include(&mut state, open);
    if first_bucket_of_day {
        adopt_exchange_day_extremes(&mut state, &prices);
    }
    if opened_by_stale {
        // The rule every other path already applies to a stale packet (audit
        // L3, extended here 2026-12-24): its price is a real print, so it
        // stays in the range and keeps the open its trade second earns, but
        // it owns neither the close nor any OI or book reading. With no close
        // time the first accepted packet of this bucket takes the close.
        // Until then the 1m bar a stale packet opened published the price the
        // open 15m bar had refused (page of 2026-12-21, security 20551).
        state.close_ts_ist_secs = 0;
        state.oi = 0;
        state.total_buy_qty = 0;
        state.total_sell_qty = 0;
    }
    state
}

/// Gives a bar that saw ONLY stale packets the close the instrument really
/// had: the close of this timeframe's previous bar today, widened into the
/// range. Called where a bar is about to be sealed.
///
/// A folded bar with no close time is exactly that bar (`open_bucket`); an
/// accepted packet sets the time, and then this does nothing. With no previous
/// bar today there is nothing to carry and the stale price stays.
///
/// **Honest limit:** the carried close joins this bar's range, so a longer
/// timeframe that starts with such a bar and then trades can show a range
/// that excludes it.
///
/// # Complexity
/// O(1) — three compares, once per seal. No allocation.
#[inline]
fn settle_stale_only_close(state: &mut LiveCandleState) {
    let carried = state.bucket_open_prev_close;
    if state.close_ts_ist_secs == 0 && state.tick_count > 0 && carried > 0.0 {
        state.close = carried;
        widen_range_to_include(state, carried);
    }
}

/// The per-bucket decisions the caller has already made, bundled so
/// they cannot be passed in the wrong order.
///
/// `use_day_open` and `first_bucket_of_day` are adjacent booleans with
/// entirely different meanings — positionally they were silently swappable,
/// and a swap compiles cleanly while corrupting the day's first bar. Naming
/// them at every call site costs nothing (the struct is three words, `Copy`,
/// and inlines away) and removes a whole class of quiet mistake.
#[derive(Clone, Copy, Debug)]
struct BucketOpenContext {
    /// Open the bar at the exchange-published session open rather than the
    /// last traded price — the day's FIRST bar of each timeframe.
    use_day_open: bool,
    /// Adopt the exchange-published session extremes as this bar's range.
    /// **The day's FIRST bucket only** — `day_high`/`day_low` are RUNNING
    /// session extremes and would smear the day's range across every later bar.
    first_bucket_of_day: bool,
    /// Close of the previous sealed bar of this timeframe; `0.0` means "no
    /// baseline" and makes [`LiveCandleState::net_volume`] report `None`.
    prev_close: f64,
    /// The packet opening this bucket is STALE (its day cumulative is below
    /// one already accepted), is not a counter restart, and the bucket is not
    /// the one holding 09:15: see `open_bucket`.
    opened_by_stale: bool,
}

/// The baseline a NEW bar's sign (and its bar-on-bar percentage) is measured
/// against.
///
/// The bucket holding the market open (09:15) is measured against the
/// PREVIOUS DAY's close from the exchange packet; every other bucket against
/// the previous sealed bar of this timeframe ([`net_volume_baseline`]).
///
/// # Why (operator, 2026-10-05)
///
/// The minute grid starts at 09:00, so a stock that quotes in the pre-open
/// seals a pre-open bar at the auction price before 09:15. The 09:15 bar was
/// then signed against that auction price, while the broker's chart (which
/// has no pre-open bar) signs it against yesterday's close: ADANIENT on
/// 2026-10-05 closed 09:15 at 2841.10, below the 2843.90 auction price and
/// above yesterday's 2827.00, so the table stored a negative volume where the
/// chart showed +45.81K. Asked whether to keep, fold the pre-open in, or sign
/// against yesterday, the operator chose "Sign vs yesterday". This reverses,
/// for this one bucket, the overnight-gap objection recorded on
/// [`net_volume_baseline`]; the trade is deliberate.
///
/// The exchange close is the official previous close, not the broker's last
/// one-minute close, so the two can still disagree when this bar's close lies
/// between them. When the opening packet carries no previous close (`0.0`),
/// the old baseline is used.
///
/// # Complexity
/// O(1) — one predicate, one compare. No allocation.
#[inline]
fn bucket_sign_baseline(
    prev_bar: &LiveCandleState,
    tf: TfIndex,
    bucket_start: u32,
    prev_day_close: f64,
    segment_code: u8,
) -> f64 {
    if prev_day_close > 0.0
        && is_days_first_session_bucket_for_segment(tf, bucket_start, segment_code)
    {
        return prev_day_close;
    }
    net_volume_baseline(prev_bar, bucket_start)
}

/// The baseline a bar's net-volume sign is measured against: the close of the
/// PREVIOUS sealed bar of this timeframe, or `0.0` meaning "no baseline"
/// (which [`LiveCandleState::net_volume`] reports as `None`, never as flat).
///
/// Two refusals, and the second is the one that is easy to miss:
///
/// 1. Nothing has sealed yet — the day's first bar of this timeframe has no
///    predecessor, and `0.0` is the honest answer.
/// 2. The last seal belongs to a DIFFERENT IST day. `last_sealed` is cleared
///    only by the day-boundary `force_seal_all`, which runs at shutdown — so
///    on any day that path did not execute (a crash, a mid-session restart,
///    a weekend gap) it can still hold YESTERDAY's bar. Signing today's first
///    bar against yesterday's close reports an OVERNIGHT GAP as intraday
///    direction, on exactly the bar an operator looks at hardest.
///
/// # Complexity
/// O(1) — two integer divides and a compare. No allocation.
#[inline]
fn net_volume_baseline(last_sealed: &LiveCandleState, bucket_start: u32) -> f64 {
    if last_sealed.is_uninitialised() {
        return 0.0;
    }
    if last_sealed.bucket_start_ist_secs / 86_400 != bucket_start / 86_400 {
        return 0.0;
    }
    last_sealed.close
}

/// Adopts the exchange-published session extremes into a bar's range.
///
/// **Only ever call this for the day's FIRST bucket.** `day_high` / `day_low`
/// are RUNNING SESSION extremes: during the first bucket they describe
/// exactly that bucket (nothing earlier exists to have set them), but from the
/// second bucket onward they describe the whole day and would smear the
/// session range across every bar.
///
/// ⚠ CHANGED 2026-10-30 (plan ITEM DT): both fields now come widened on
/// [`TickPrices`]. This paragraph said they were widened inline here on
/// purpose, because carrying them on [`TickPrices`] would pay a conversion on
/// every tick. MEASURED the other way: widening here ran once per TIMEFRAME
/// whose open bucket is the day's first (three of eight at 09:20, so six
/// conversions a tick for the first hour), and the live fold now builds
/// [`TickPrices`] through the instrument's [`WidenMemo`], so a day high or
/// low that did not move costs one compare, not a conversion.
///
/// # Complexity
/// O(1) — two compares, no conversion, no allocation.
#[inline]
fn adopt_exchange_day_extremes(state: &mut LiveCandleState, prices: &TickPrices) {
    if matches!((prices.day_high, prices.day_low), (Some(dh), Some(dl)) if dh < dl) {
        return;
    }
    // `prices.day_high` is `Some(f32_to_f64_clean(day_high))` exactly when
    // `usable_exchange_price(day_high)`, the test this read before 2026-10-30
    // (plan ITEM DT); taking it from `prices` widens it once per tick instead
    // of once per timeframe.
    if let Some(dh) = prices.day_high
        && dh > state.high
    {
        state.high = dh;
        crate::candles::fold_counters::fold_counters()
            .day_high_adopted
            .increment(1);
    }
    if let Some(dl) = prices.day_low
        && dl < state.low
    {
        state.low = dl;
        crate::candles::fold_counters::fold_counters()
            .day_low_adopted
            .increment(1);
    }
}

/// Widens a bar to include a session extreme that the exchange set INSIDE it.
///
/// The caller must have established attribution first — both the previous and
/// the current packet inside this bucket (see
/// [`AggregatorCell::observe_session_extremes`]). Given that, this is not an
/// estimate: `day_high` is the exchange's own figure over the full tape, so
/// the widening replaces a value we sampled with the value that actually
/// printed.
///
/// Widening only ever expands `[low, high]`, so it cannot invalidate
/// `low <= open,close <= high`; and a delta that the LTP already covered is a
/// no-op rather than a double count.
///
/// # Complexity
/// O(1) — at most two compares and two stores. No allocation.
#[inline]
fn adopt_session_extreme_delta(state: &mut LiveCandleState, delta: SessionExtremeDelta) {
    if let Some(new_high) = delta.new_high
        && new_high > state.high
    {
        state.high = new_high;
        crate::candles::fold_counters::fold_counters()
            .session_high_recovered
            .increment(1);
    }
    if let Some(new_low) = delta.new_low
        && new_low < state.low
    {
        state.low = new_low;
        crate::candles::fold_counters::fold_counters()
            .session_low_recovered
            .increment(1);
    }
}

/// Folds an in-bucket tick. The caller has already established that the tick
/// belongs to THIS bucket.
#[inline]
fn fold_in_bucket(
    state: &mut LiveCandleState,
    tick: &ParsedTick,
    prices: TickPrices,
    cumulative_volume: u64,
    signed_tick_volume: Option<i64>,
    fold_secs: u32,
    stale_packet: bool,
) {
    let price = prices.last_traded_price;
    if price > state.high {
        state.high = price;
    }
    if price < state.low {
        state.low = price;
    }
    // OPEN ORDER GUARD (R6, 2026-10-01), the mirror of the close guard below.
    // The feed carries no sequence number and reorders inside a bucket, so the
    // tick that OPENED this bucket is the first to ARRIVE, not necessarily the
    // first to TRADE. A strictly earlier trade takes the open; within one
    // second the first arrival keeps it, as the last arrival keeps the close.
    // A pinned open (`open_ts_ist_secs == 0`, the official day open) can never
    // pass this test. The price is already inside `[low, high]` (widened
    // above), so the open stays inside the bar's own range.
    if fold_secs < state.open_ts_ist_secs {
        state.open = price;
        state.open_ts_ist_secs = fold_secs;
    }
    // ORDER GUARD (2026-08-25, permutation sweep). `fold_late_hlc` — the
    // SEALED-bucket path — has always had this test; the OPEN-bucket path did
    // not, so an out-of-order packet arriving inside a still-open bucket
    // overwrote `close` with an EARLIER price and moved `close_ts` backwards.
    // Two paths, two policies, and only one of them was right.
    //
    // The damage scaled with the bucket: on a 1-minute bar the window is 60
    // seconds, but on the daily bar it is the whole session, so ANY reordered
    // packet could rewrite the day's close — making it whichever packet
    // arrived last rather than the one that traded last. `>=` is deliberate:
    // many packets share one LTT second, and within a second last-write-wins
    // is the pre-existing, correct behaviour.
    // Captured BEFORE the close guard mutates `close_ts_ist_secs`, so the OI
    // rule below reads "is this the newest packet we have seen" rather than a
    // value that depends on statement order two lines up.
    // STALE PACKET (audit L3, 2026-10-26). A packet whose day cumulative is
    // below the last accepted one can still carry the same or a later trade
    // second (measured live 2026-09-11, security 68407), so the time test
    // alone took it as the newest and moved close, close time, OI and the
    // book totals to an older reading while volume and direction ignored
    // it. It is never the newest, and it carries no OI or book reading this
    // bar may adopt (`stale_packet` gates the two blocks below).
    let tick_is_newest = !stale_packet && fold_secs >= state.close_ts_ist_secs;
    if tick_is_newest {
        state.close = price;
        state.close_ts_ist_secs = fold_secs;
    }
    // MERGE 2026-08-25: the order guard above and the non-zero guard here fix
    // DIFFERENT halves of the same field, and OI needs BOTH.
    //
    // The order guard answers "is this packet newer?". It cannot answer "does
    // this packet carry an OI reading at all". `0` is the ABSENT sentinel — a
    // Ticker-mode packet has no OI field and an equity never has one — so a
    // NEWER blank packet passes the order guard and would still erase a real
    // OI that an earlier tick in the SAME bucket had established. Order alone
    // does not make a blank field into news.
    //
    // UN-NESTED 2026-08-26. The merge put this INSIDE the order guard, which
    // silently gave OI a third rule nobody wrote down: "last non-zero wins,
    // among packets that happened to arrive in timestamp order". Arrival order
    // is arbitrary — this feed carries no sequence number, which is the stated
    // premise of the whole permutation suite — so an out-of-order packet
    // carrying a REAL reading was dropped entirely and the bar kept a 0.
    //
    // Reproduced exactly, not inferred: a blank packet at t+20 arriving first,
    // then a real OI of 5,000 at t+3, left the bar at `oi = 0` — a reading we
    // held and threw away. `fold_properties::
    // a_blank_open_interest_never_erases_a_real_one` caught it in CI; it is
    // rare only because that generator draws OI from `0..5_000`, so the
    // absent sentinel appears about once in five thousand ticks. 60,000 local
    // cases did not hit it. Rarity in a generator is not rarity in a feed:
    // every Ticker-mode packet carries `open_interest = 0`.
    //
    // Last NON-ZERO wins, by EXCHANGE TIMESTAMP — plus "anything beats
    // nothing", which is what the un-nesting adds.
    if stale_packet {
        // Neither "anything beats nothing" nor "newest wins" applies: a
        // stale packet's readings are older than ones this bar may still
        // receive, so it adopts none (audit L3).
    } else if tick.open_interest != 0 {
        // `state.oi == 0` first: with no reading at all, an older real one is
        // strictly better than none.
        if state.oi == 0 || tick_is_newest {
            state.oi = i64::from(tick.open_interest);
        }
    } else if state.oi != 0 {
        crate::candles::fold_counters::fold_counters()
            .oi_zero_ignored
            .increment(1);
    }
    // The vendor's PENDING order-book totals, folded under the SAME rule as
    // OI two blocks up, and for the same reason: `0` is the ABSENT sentinel,
    // not a book that emptied. A Ticker-mode packet carries no book at all,
    // and an equity outside its call-auction window reports nothing — so a
    // lighter packet arriving later must never erase a real reading an
    // earlier tick in this bucket established.
    //
    // "Anything beats nothing, otherwise newest wins" is copied deliberately
    // rather than simplified to last-non-zero-wins: this feed carries no
    // sequence number, so an out-of-order packet holding a REAL reading is
    // strictly better than the 0 we would otherwise keep.
    //
    // NOT executed volume. These are resting orders, and nothing downstream
    // may treat their difference as a buy/sell imbalance of trades.
    if !stale_packet && tick.total_buy_quantity != 0 && (state.total_buy_qty == 0 || tick_is_newest)
    {
        state.total_buy_qty = tick.total_buy_quantity;
    }
    if !stale_packet
        && tick.total_sell_quantity != 0
        && (state.total_sell_qty == 0 || tick_is_newest)
    {
        state.total_sell_qty = tick.total_sell_quantity;
    }
    // Exchange cumulative volume only ever rises, so a bucket's traded volume
    // is monotone too. `saturating_sub` bounded the ARITHMETIC against
    // underflow, which is not the same thing as bounding the BAR: a stale
    // packet carries a smaller day-cumulative, so the difference is smaller
    // too, and the assignment dragged an already-correct volume back down.
    // The bar then sealed under-reporting while the NEXT bar reported the gap
    // — the volume moved between buckets instead of staying put.
    //
    // Widening only, kept as an explicit compare rather than `.max()` so the
    // suppressed case is COUNTED. A silent `.max()` is correct and tells you
    // nothing: the regression RATE is what says whether this guard is
    // load-bearing today or dormant, and that is worth a counter.
    let bucket_volume = cumulative_volume.saturating_sub(state.bucket_start_cumulative);
    if bucket_volume > state.volume {
        state.volume = bucket_volume;
    } else if bucket_volume < state.volume {
        crate::candles::fold_counters::fold_counters()
            .volume_regression_suppressed
            .increment(1);
    }
    // Tick-rule net volume: accumulate the classified delta the caller derived
    // ONCE for this tick, above the timeframe loop.
    //
    // `None` means the caller CANNOT classify — it has no previous tick price —
    // and it poisons the bucket's flag rather than contributing nothing. A bar
    // that received even one unclassified tick has an accumulator that no
    // longer describes all of its volume, and reporting it would be a partial
    // answer wearing a complete one's clothes.
    //
    // Accumulated UNCONDITIONALLY otherwise, deliberately not gated on the
    // volume widening above. The two answer different questions: that guard
    // suppresses a STALE packet whose day-cumulative went backwards, and such a
    // packet's delta is already zero because the caller derives it from the
    // same monotonic slot baseline. A second condition here would only create a
    // way for the gross and the net to disagree about which ticks count.
    //
    // Saturating, not wrapping: a sum past `i64::MAX` must pin at the ceiling,
    // never flip a buy bar into a sell bar. `net_volume()` clamps to the bar's
    // own volume on top of that.
    match signed_tick_volume {
        Some(delta) => {
            state.net_volume_signed = state.net_volume_signed.saturating_add(delta);
        }
        None => state.net_volume_classified = false,
    }
    state.tick_count = state.tick_count.saturating_add(1);
    // Last NON-ZERO wins: a blank pre-market 0 must never clobber a real
    // baseline captured earlier in the session. The widened fields are `0.0`
    // unless the raw field was strictly positive, so testing the CONVERTED
    // value preserves the original `tick.day_* > 0.0` semantics exactly.
    if prices.day_close > 0.0 {
        state.prev_day_close = prices.day_close;
    }
    if prices.day_open > 0.0 {
        state.session_open = prices.day_open;
    }
    // The bucket's receipt WINDOW, widened by min/max over real readings.
    //
    // MIN and MAX, never first-write and last-write. This feed carries no
    // sequence number, so arrival order is arbitrary: the tick that opens a
    // bucket by EXCHANGE time is not necessarily the one that reached us
    // first, and the tick that closes it is not necessarily the one that
    // reached us last. First/last-write would report whichever packet the
    // network happened to deliver at the edges; min/max report the window the
    // bucket's data actually occupied, which is what the three delay columns
    // claim to measure.
    //
    // Only a REAL reading widens. `0` is the "no receipt" sentinel, so a
    // `min` against it would peg every bucket containing one replayed frame at
    // zero — an `open_latency` of "the whole time since midnight" on a bar
    // that was perfectly prompt. A bucket whose stamps are still `0` takes the
    // first real reading it sees on both edges.
    let receipt = receipt_ist_nanos(tick.received_at_nanos);
    if receipt > 0 {
        if state.first_receipt_ist_nanos == 0 || receipt < state.first_receipt_ist_nanos {
            state.first_receipt_ist_nanos = receipt;
        }
        if receipt > state.last_receipt_ist_nanos {
            state.last_receipt_ist_nanos = receipt;
        }
    }
}

/// Folds a LATE tick into an already-sealed bucket's high / low / close.
///
/// `close` is overwritten ONLY when the late tick is genuinely the bucket's
/// last tick (`fold_secs >= close_ts_ist_secs` — the EXCHANGE stamp since the
/// 2026-09-18 ts-bucketing directive, the RECEIPT clock from 2026-08-28 until
/// then), so an out-of-order EARLIER late tick can never clobber a
/// truly-later close. `open` moves only to a STRICTLY earlier trade than the
/// one that set it (`fold_secs < open_ts_ist_secs`, R6 2026-10-01 — until then
/// this said "`open` belongs to the first tick" and left it untouched, which
/// made the open the first ARRIVAL); a pinned official open is never moved.
/// `volume` / `oi` are untouched: the cumulative snapshots are order-dependent
/// and ambiguous for a latecomer.
///
/// The two RECEIPT stamps ARE widened by the late tick, exactly as
/// `fold_in_bucket` widens them. This path re-emits the amended bar as
/// `AmendedLate`, the writer recomputes the three delay columns from it, and
/// the DEDUP upsert replaces the earlier row. Leaving the stamps alone would
/// persist a row whose close moved on a tick received N seconds after the
/// window closed while its `close_latency` still claims all data arrived
/// before the close. *(Corrected 2026-09-22: this paragraph said the late
/// path "re-emits only the amended bar" and that the delay figures "left with
/// the seal" — the first half was true and made the second half false.)*
#[inline]
fn fold_late_hlc(
    state: &mut LiveCandleState,
    prices: TickPrices,
    fold_secs: u32,
    received_at_nanos: i64,
    stale_packet: bool,
) {
    let receipt = receipt_ist_nanos(received_at_nanos);
    if receipt > 0 {
        if state.first_receipt_ist_nanos == 0 || receipt < state.first_receipt_ist_nanos {
            state.first_receipt_ist_nanos = receipt;
        }
        if receipt > state.last_receipt_ist_nanos {
            state.last_receipt_ist_nanos = receipt;
        }
    }
    let price = prices.last_traded_price;
    if price > state.high {
        state.high = price;
    }
    if price < state.low {
        state.low = price;
    }
    // OPEN ORDER GUARD (R6, 2026-10-01) — the same rule as `fold_in_bucket`.
    // This was the second site where the open was arrival-ordered: a late
    // trade stamped before the sealed bar's open trade now amends the open,
    // re-emitted as `AmendedLate` exactly as a close or high change is.
    if fold_secs < state.open_ts_ist_secs {
        state.open = price;
        state.open_ts_ist_secs = fold_secs;
    }
    // A stale packet never takes a sealed bar's close (audit L3, the same
    // rule as `fold_in_bucket`).
    if !stale_packet && fold_secs >= state.close_ts_ist_secs {
        state.close = price;
        state.close_ts_ist_secs = fold_secs;
    }
    // `net_volume_signed` is deliberately NOT touched here, and the omission is
    // the same one `volume` already makes: this path amends a SEALED bar's
    // high/low/close from a late tick and never its volume, because the
    // cumulative that tick carries belongs to a bucket that has moved on. A net
    // that grew while the gross bounding it did not would break the
    // `net_volume().abs() <= volume` invariant on a row already written.
    state.tick_count = state.tick_count.saturating_add(1);
}

// Per-instrument RAM pin. TF_COUNT × 136 B × 2 arrays (`slots` +
// `last_sealed`) + TF_COUNT flags, padded.
//
// RAISED 2026-08-10: 5_632 → 6_400 for TF_COUNT 21 → 24 (M2/M30/M60
// appended to complete operator Quote 13's thirteen frames). The bound is
// deliberately derived from TF_COUNT rather than re-frozen as a literal, so
// the next frame change moves it arithmetically instead of tripping a
// mystery const-assert.
//
// Fleet cost at the slot ceiling, stated because this constant multiplies:
//   9 TF × 152 B × 2 = 2_736 B, + 9 × 21 + 160 = 3_085 B per instrument
//   × AGGREGATOR_MAX_SLOTS (25,000) = ~77 MB
// against the r8g.xlarge 32 GiB host (operator Quote 13) that is 0.24%. On the
// retired 4 GiB t4g.medium the same table would have been ~1.9% of the
// entire machine, which is the sort of number that used to make "just add
// three timeframes" a real decision.
//
// ⚠ This paragraph read "24 TF × 136 B × 2 = 6_528 B … ~170 MB" until
// 2026-09-19. The FORMULA below is derived from TF_COUNT and followed the
// nine-frame collapse on its own; the prose did not, which is precisely the
// stale-figure class this file keeps recording. Re-derived from the constants
// rather than scaled from the previous row.
//
// 128 → 136 RAISED 2026-09-10 for `LiveCandleState::net_volume_signed`, the
// tick-rule net-volume accumulator. The per-instrument cost is +256 B and the
// fleet cost is +~10 MB (0.03% of the host); the seal ring's own budget one
// file over carries a further +4.8 MB, so the whole change is ~15 MB. Recorded
// in `aws-budget.md` under the same date, per this assert's own instruction.
//
// The 152 stays a LITERAL and is deliberately NOT written as
// `size_of::<LiveCandleState>()`. Deriving it from the thing it bounds would
// make this assert vacuous — it would still catch a change to the CELL's own
// layout while silently permitting unbounded growth of the state it holds,
// which is the exact tripwire that fired on this change and made its real cost
// visible. A budget that cannot fail is not a budget.
//
// `TF_COUNT * 4` → `TF_COUNT * 21` RAISED 2026-09-11 for the unattributed
// carry (`UnattributedCarry`): `[u64; TF_COUNT]` + `[i64; TF_COUNT]` +
// `[bool; TF_COUNT]` = 17 B per timeframe on top of the existing
// `armed_for_day_open` byte and its padding. The per-instrument cost is
// +408 B and the fleet cost is +10.2 MB at `AGGREGATOR_MAX_SLOTS` (25,000) —
// 0.03% of the 32 GiB host, the same order as the 2026-09-10 raise above.
// Recorded in `aws-budget.md` under this date, per this assert's own
// instruction.
//
// What it buys, measured rather than argued: the seconds frame was 2,990 gross
// units and 650 of net short of the minute frame on security 68407, on the
// SAME ticks, because a frame that refuses a late tick had nowhere to put its
// volume. 10 MB for a conservation guarantee across all nine frames is the
// cheapest line in this budget. (That sentence said "all 24 frames" until
// 2026-09-19; the fold is nine frames since the collapse, and the conservation
// guarantee is unchanged in kind.)
//
// 136 → 152 RAISED 2026-09-19 for the two receipt stamps
// (`LiveCandleState::first_receipt_ist_nanos` + `last_receipt_ist_nanos`),
// which are what let a candle row carry `open_latency`, `close_latency` and
// `window_span_latency`. Re-derived from the constants rather than scaled:
//   9 TF × 152 B × 2 = 2_736 B, + 9 × 21 + 160 = 3_085 B per instrument
//   × AGGREGATOR_MAX_SLOTS (25,000) = ~77.1 MB   (was 2_797 B / ~69.9 MB)
// so the fleet cost is +7.2 MB, 0.02% of the 32 GiB host, and the seal ring's
// own budget one file over carries a further +3.6 MB. Recorded in
// `aws-budget.md` under the same date, per this assert's own instruction.
//
// What it buys: `ts` is the EXCHANGE clock, so a bar built from data that
// arrived instantly and one built from data that arrived four seconds late are
// byte-identical in every other column. These two stamps are the only surface
// that can tell them apart — and they MEASURE receipt against the window, they
// never BUCKET by it (`fold_clock_ist_secs` stays the identity on
// `exchange_timestamp`).
//
// 152 → 160 RAISED 2026-10-01 (plan item R6) for
// `LiveCandleState::open_ts_ist_secs`, the trade second of the open, which
// lets both fold paths order the open by trade time as they already ordered
// the close. One more `u32` crosses the 8-byte boundary (153 → 160).
// Re-derived from the constants, TF_COUNT 10 since 2026-09-22:
//   10 TF × 160 B × 2 = 3_200 B, + 10 × 21 + 160 = 3_570 B per instrument
//   (was 10 × 152 × 2 + 370 = 3_410 B); measured actual 3_248 → 3_408 B,
//   +160 B per instrument,
//   × AGGREGATOR_MAX_SLOTS (25,000) = +4.0 MB fleet. The seal ring one file
//   over carries a further +2.0 MB. Recorded in `aws-budget.md` under the
//   same date, per this assert's own instruction.
const MAX_AGGREGATOR_CELL_BYTES: usize = TF_COUNT * 160 * 2 + TF_COUNT * 21 + 160;
const _: () = assert!(
    std::mem::size_of::<AggregatorCell>() <= MAX_AGGREGATOR_CELL_BYTES,
    "AggregatorCell exceeded its per-instrument budget — this multiplies by AGGREGATOR_MAX_SLOTS (25,000); update aws-budget.md before raising."
);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// True when `bucket_start` is the bucket that CONTAINS the day's 09:15 open,
    /// for this timeframe (NSE/BSE test helper; production calls
    /// [`is_days_first_session_bucket_for_segment`]).
    ///
    /// # Complexity
    /// O(1) — one remainder, one bucket alignment, one compare.
    #[inline]
    pub(crate) fn is_days_first_session_bucket(tf: TfIndex, bucket_start: u32) -> bool {
        bucket_start == days_first_session_bucket_start_for_segment(tf, bucket_start, 0)
    }

    /// Returns the IST bucket start holding `open_sod` (clamped at or after
    /// `09:15`, matching the NSE/BSE candle fold floor) on `bucket_start`'s IST day.
    #[inline]
    pub(super) fn days_first_session_bucket_start_for_open(
        tf: TfIndex,
        bucket_start: u32,
        open_sod: u32,
    ) -> u32 {
        let day_start = bucket_start - (bucket_start % 86_400);
        days_first_session_bucket_start_for_day_and_open(tf, day_start, open_sod, 0)
    }

    /// The pre-2026-10-30 form of [`is_days_first_session_bucket`], kept as
    /// the test reference the table form is checked against.
    fn is_days_first_session_bucket_by_grid(tf: TfIndex, bucket_start: u32) -> bool {
        let day_start = bucket_start - (bucket_start % 86_400);
        bucket_start
            == tf.bucket_start(
                day_start.saturating_add(crate::candles::tf_index::MARKET_OPEN_SECS_OF_DAY_IST),
            )
    }

    fn prices_bits(p: &TickPrices) -> [u64; 5] {
        [
            p.last_traded_price.to_bits(),
            p.day_open.to_bits(),
            p.day_close.to_bits(),
            p.day_high.map_or(u64::MAX, f64::to_bits),
            p.day_low.map_or(u64::MAX, f64::to_bits),
        ]
    }

    /// A day-field value drawn to hit every branch: absent, the edge cases the
    /// usability gate refuses, values that collapse when widened, ordinary
    /// prices, and one of four repeated values (so the memo hits).
    fn day_field() -> impl proptest::strategy::Strategy<Value = f32> {
        use proptest::prelude::*;
        prop_oneof![
            Just(0.0f32),
            Just(-0.0f32),
            Just(f32::NAN),
            Just(f32::INFINITY),
            Just(f32::MIN_POSITIVE),
            Just(f32::MAX),
            Just(MAX_PLAUSIBLE_LTP),
            prop::sample::select(vec![100.05f32, 99.5, 24_150.35, 0.05]),
            (1u32..4_000_000).prop_map(|c| c as f32 * 0.05),
            any::<u32>().prop_map(f32::from_bits),
        ]
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(2_000))]
        /// Regression (plan ITEM DT, 2026-10-30): a run of ticks through ONE
        /// memo widens every field exactly as `from_tick` does, whatever the
        /// memo held before, and observing session extremes with those prices
        /// gives the same delta and state as the old entry point.
        #[test]
        fn proptest_from_tick_memo_equals_from_tick(
            fields in proptest::collection::vec(
                (day_field(), day_field(), day_field(), day_field(), day_field()),
                1..40,
            ),
        ) {
            let mut memo = WidenMemo::new();
            let mut old_cell = AggregatorCell::empty();
            let mut new_cell = AggregatorCell::empty();
            for (k, (ltp, open, close, high, low)) in fields.into_iter().enumerate() {
                let mut tick = tick_at(OPEN + k as u32, 100.0, 10);
                tick.last_traded_price = ltp;
                tick.day_open = open;
                tick.day_close = close;
                tick.day_high = high;
                tick.day_low = low;
                let reference = TickPrices::from_tick(&tick);
                let memoized =
                    TickPrices::from_tick_memo(&tick, f32_to_f64_clean(ltp), &mut memo);
                proptest::prop_assert_eq!(prices_bits(&reference), prices_bits(&memoized));
                let old = old_cell.observe_session_extremes(&tick, OPEN + k as u32);
                let new = new_cell.observe_session_extremes_widened(
                    &tick,
                    OPEN + k as u32,
                    &memoized,
                );
                proptest::prop_assert_eq!(old, new);
                proptest::prop_assert_eq!(format!("{old_cell:?}"), format!("{new_cell:?}"));
            }
        }
    }

    /// Regression (plan ITEM DT, 2026-10-30): the table form of
    /// `is_days_first_session_bucket` equals the grid form for EVERY day start
    /// that fits a `u32`, including the saturating last day, at the bucket
    /// itself and around it.
    #[test]
    fn test_first_session_bucket_matches_the_grid_on_every_day() {
        let last_day = (u32::MAX / 86_400) * 86_400;
        let mut day = 0u32;
        loop {
            for tf in TfIndex::ALL {
                let grid = tf.bucket_start(
                    day.saturating_add(crate::candles::tf_index::MARKET_OPEN_SECS_OF_DAY_IST),
                );
                assert_eq!(
                    day.saturating_add(tf.first_session_bucket_offset()),
                    grid,
                    "{tf:?} on day {day}"
                );
                for probe in [
                    day,
                    grid,
                    grid.saturating_sub(1),
                    grid.saturating_add(1),
                    day.saturating_add(86_399),
                ] {
                    assert_eq!(
                        is_days_first_session_bucket(tf, probe),
                        is_days_first_session_bucket_by_grid(tf, probe),
                        "{tf:?} at {probe}"
                    );
                }
            }
            if day == last_day {
                break;
            }
            day += 86_400;
        }
    }

    /// An exact multiple of 86_400 so `DAY + 33_300` is the 09:15 open.
    pub(super) const DAY: u32 = 1_779_321_600;
    /// 09:15:00 IST of [`DAY`].
    pub(super) const OPEN: u32 = DAY + 33_300;

    // -- volume / oi regression guards (live defect, measured 2026-08-24) ----

    #[test]
    fn an_out_of_order_tick_inside_an_open_bucket_must_not_lower_the_bars_volume() {
        // BITE PROOF: on the pre-fix `state.volume = cumulative - baseline`
        // (last-write-wins) this asserts 500 == 900 and FAILS.
        //
        // `tick.volume` is DAY-CUMULATIVE. Two ticks land in the same minute
        // and the second is the EARLIER one (out of order on the wire), so it
        // carries a smaller cumulative. Its arrival must not un-count volume
        // the bucket has already legitimately observed.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;

        cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN, 100.0, 1_000),
            100,
            strategy,
            1_000,
        );
        assert_eq!(cell.snapshot(TfIndex::M1).volume, 900);

        // Same bucket, out of order: earlier cumulative, later arrival.
        cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 5, 101.0, 600),
            100,
            strategy,
            600,
        );
        assert_eq!(
            cell.snapshot(TfIndex::M1).volume,
            900,
            "in-bucket volume widens only; a stale cumulative is not news"
        );

        // A genuinely larger cumulative still advances it.
        cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 9, 102.0, 1_500),
            100,
            strategy,
            1_500,
        );
        assert_eq!(cell.snapshot(TfIndex::M1).volume, 1_400);
    }

    /// The half the 2026-08-25 merge lost by nesting OI inside the close
    /// order guard, reproduced from the input CI actually found.
    ///
    /// A blank packet at the LATER timestamp arrives first; the real reading
    /// at the earlier timestamp arrives second. Under the nested rule the
    /// order guard rejected the whole packet and the bar kept `oi = 0` — a
    /// reading we held and discarded. Arrival order is arbitrary on a feed
    /// with no sequence number, which is the premise the permutation suite is
    /// built on, so this is an ordinary shape and not an exotic one.
    #[test]
    fn a_reordered_packet_still_delivers_its_open_interest() {
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::default();

        // Later timestamp, BLANK oi, arrives FIRST — a Ticker-mode packet.
        let mut blank_later = tick_at(OPEN + 20, 100.0, 10);
        blank_later.open_interest = 0;
        cell.consume_tick(TfIndex::M1, &blank_later, 0, strategy, 10);
        assert_eq!(cell.snapshot(TfIndex::M1).oi, 0, "nothing known yet");

        // Earlier timestamp, REAL oi, arrives SECOND — a Quote packet that
        // overtook it on the wire.
        let mut real_earlier = tick_at(OPEN + 3, 101.0, 20);
        real_earlier.open_interest = 5_000;
        cell.consume_tick(TfIndex::M1, &real_earlier, 0, strategy, 20);
        assert_eq!(
            cell.snapshot(TfIndex::M1).oi,
            5_000,
            "an out-of-order packet's REAL open interest must still land when \
             the bar holds none — anything beats nothing, and dropping it \
             loses a reading we actually received"
        );

        // And it must not move `close` backwards while doing so: the two
        // guards are separate again, which is the entire point.
        assert_eq!(
            cell.snapshot(TfIndex::M1).close_ts_ist_secs,
            OPEN + 20,
            "un-nesting OI must not weaken the close order guard"
        );
        assert!(
            (cell.snapshot(TfIndex::M1).close - 100.0).abs() < f64::EPSILON,
            "close still belongs to the latest timestamp"
        );
    }

    /// Once a reading exists, an OLDER real one must not replace it — the
    /// other direction of the same rule, and the reason the fix is not simply
    /// "always take a non-zero OI".
    #[test]
    fn an_older_open_interest_never_replaces_a_newer_one() {
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::default();

        let mut newer = tick_at(OPEN + 30, 100.0, 10);
        newer.open_interest = 6_000;
        cell.consume_tick(TfIndex::M1, &newer, 0, strategy, 10);

        let mut older = tick_at(OPEN + 5, 99.0, 20);
        older.open_interest = 4_000;
        cell.consume_tick(TfIndex::M1, &older, 0, strategy, 20);

        assert_eq!(
            cell.snapshot(TfIndex::M1).oi,
            6_000,
            "the newer reading must win; `anything beats nothing` applies only \
             when the bar has nothing"
        );
    }

    #[test]
    fn an_open_interest_of_zero_must_not_clobber_a_previously_non_zero_oi() {
        // BITE PROOF: on the pre-fix unconditional `state.oi = ...` this
        // asserts 4_200 == 0 and FAILS.
        //
        // `0` is the ABSENT sentinel for open interest — Ticker-mode packets
        // carry no OI field at all — exactly as it is for `day_close` /
        // `day_open` three lines below in the same function, which already
        // use last-NON-ZERO-wins.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;

        let mut with_oi = tick_at(OPEN, 100.0, 10);
        with_oi.open_interest = 4_200;
        cell.consume_tick(TfIndex::M1, &with_oi, 0, strategy, 10);
        assert_eq!(cell.snapshot(TfIndex::M1).oi, 4_200);

        // Same bucket, a packet with no OI field populated.
        let blank = tick_at(OPEN + 5, 101.0, 20);
        assert_eq!(blank.open_interest, 0, "fixture models the absent case");
        cell.consume_tick(TfIndex::M1, &blank, 0, strategy, 20);
        assert_eq!(
            cell.snapshot(TfIndex::M1).oi,
            4_200,
            "an absent OI must not erase a real one captured earlier in the bar"
        );

        // A real later value still wins.
        let mut newer = tick_at(OPEN + 9, 102.0, 30);
        newer.open_interest = 4_500;
        cell.consume_tick(TfIndex::M1, &newer, 0, strategy, 30);
        assert_eq!(cell.snapshot(TfIndex::M1).oi, 4_500);
    }

    // -- net-volume wiring --------------------------------------------------
    //
    // REWRITTEN 2026-09-10. The four tests that stood here pinned the OLD
    // semantics — sign the whole bar's volume by comparing its close against
    // the previous bar's — which was bar DIRECTION, not net volume, and had
    // the WRONG SIGN whenever a bar's flow and its close disagreed. See
    // `LiveCandleState::net_volume_signed` for the replacement rule.
    //
    // Their subject matter did not disappear: `bucket_open_prev_close` is
    // still snapshotted at bucket open, is still refused across a day
    // boundary, and is still what `close_pct_from_prev_day` is drawn from.
    // Those properties are asserted below WITHOUT going through `net_volume`,
    // which no longer reads that field at all. The tick-rule semantics
    // themselves live one level up, in `multi_tf_aggregator`, because the
    // classification needs a previous TICK and a cell has only bars.

    #[test]
    fn this_entry_point_does_not_classify_so_it_reports_no_net_volume() {
        // `AggregatorCell::consume_tick` has no access to the previous tick's
        // price, so it cannot apply the tick rule. The honest answer is a
        // refusal — NOT `Some(0)`, which would claim a bar traded with
        // perfectly balanced flow when nobody classified a single print.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;
        cell.consume_tick(TfIndex::M1, &tick_at(OPEN, 100.00, 500), 0, strategy, 500);
        cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 60, 101.00, 1_300),
            500,
            strategy,
            1_300,
        );

        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(bar.volume, 800, "the GROSS is still folded normally");
        assert!(
            !bar.net_volume_classified,
            "an unclassified bar must say so, so the refusal is structural \
             rather than a coincidence of the accumulator being zero"
        );
        assert_eq!(
            bar.net_volume(),
            None,
            "unclassified is NULL, never a fabricated balanced zero"
        );
    }

    #[test]
    fn only_the_extremes_entry_classifies_net_volume() {
        // The guard behind the `0` passed at the other two entry points. If a
        // production caller ever appears on those, every bar it folds silently
        // reports balanced flow — so the fact that they are test-only is load
        // bearing, and it is asserted here rather than assumed.
        let src = include_str!("multi_tf_aggregator.rs");
        assert!(
            src.contains("consume_tick_with_extremes("),
            "the live fold must go through the classifying entry point"
        );
        assert!(
            src.contains("classify_tick_volume("),
            "the live fold must derive the tick-rule sign, once per tick"
        );
        let cell_src = include_str!("aggregator_cell.rs");
        // Assembled at runtime so this scan does not match its own source and
        // count itself — the self-referential-guard trap.
        let needle = format!("{}{}", "consume_tick_with_", "prices(");
        let uses = cell_src.split(needle.as_str()).count() - 1;
        assert_eq!(
            uses, 4,
            "the non-classifying entry has exactly FOUR mentions today — its \
             own definition, the `consume_tick` delegate above it, and two \
             test call sites — and it passes 0 for the tick-rule sign, so any \
             bar folded through it reports balanced flow it never classified. \
             A fifth mention means a new caller: give it the hoisted \
             classification, or route it through consume_tick_with_extremes."
        );
    }

    #[test]
    fn the_days_first_bar_has_no_previous_close_baseline() {
        // The distinction `bucket_open_prev_close` exists for, asserted on the
        // field itself now that `net_volume` no longer reads it: the first bar
        // of a session has no predecessor, which is NOT the same as "the price
        // did not move".
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;
        cell.consume_tick(TfIndex::M1, &tick_at(OPEN, 100.00, 500), 0, strategy, 500);
        assert_eq!(
            cell.snapshot(TfIndex::M1).bucket_open_prev_close,
            0.0,
            "no baseline exists yet"
        );
    }

    #[test]
    fn the_second_bar_takes_the_first_bars_close_as_its_baseline() {
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;
        cell.consume_tick(TfIndex::M1, &tick_at(OPEN, 100.00, 500), 0, strategy, 500);
        let up = tick_at(OPEN + 60, 101.00, 1_300);
        cell.consume_tick(TfIndex::M1, &up, 500, strategy, 1_300);

        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(
            bar.bucket_open_prev_close,
            f32_to_f64_clean(100.00),
            "the sealing bar's close is the new bar's baseline"
        );
        assert_eq!(bar.volume, 800, "1_300 cumulative less the 500 carried in");
    }

    #[test]
    fn yesterdays_close_is_never_used_as_todays_baseline() {
        // `last_sealed` is cleared only by the day-boundary force-seal, which
        // runs at shutdown. On any day that did not happen — a crash, a
        // mid-session restart, a weekend — it still holds YESTERDAY's bar.
        // Using it as today's first baseline would report an OVERNIGHT GAP as
        // intraday movement, on the bar an operator reads hardest.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;

        // Yesterday: two bars, so one genuinely seals.
        cell.consume_tick(TfIndex::M1, &tick_at(OPEN, 100.00, 500), 0, strategy, 500);
        cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 60, 100.00, 900),
            500,
            strategy,
            900,
        );

        // Today, with no force-seal in between: the first bar of a NEW day.
        let today = tick_at(OPEN + 86_400, 130.00, 40);
        cell.consume_tick(TfIndex::M1, &today, 900, strategy, 940);

        assert_eq!(
            cell.snapshot(TfIndex::M1).bucket_open_prev_close,
            0.0,
            "a cross-day baseline is refused, not carried"
        );
    }

    #[test]
    fn a_blank_book_packet_never_erases_a_real_one() {
        // `0` is the vendor's ABSENT sentinel — a Ticker-mode packet carries
        // no book at all. The same rule OI already had, for the same reason.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;

        let mut with_book = tick_at(OPEN, 100.00, 500);
        with_book.total_buy_quantity = 89_600;
        with_book.total_sell_quantity = 4_800;
        cell.consume_tick(TfIndex::M1, &with_book, 0, strategy, 500);

        // Same bucket, later, no book fields at all.
        let blank = tick_at(OPEN + 10, 100.50, 700);
        assert_eq!(blank.total_buy_quantity, 0, "fixture models Ticker mode");
        cell.consume_tick(TfIndex::M1, &blank, 0, strategy, 700);

        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(bar.total_buy_qty, 89_600, "a lighter packet is not news");
        assert_eq!(bar.total_sell_qty, 4_800);
    }

    #[test]
    fn an_out_of_order_packet_carrying_a_real_book_beats_holding_nothing() {
        // This feed carries no sequence number, so "newest wins" alone would
        // discard a real reading that merely arrived late. Anything beats
        // nothing; only then does newest win.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;

        // Newest packet first, and it carries no book.
        cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 20, 100.00, 900),
            0,
            strategy,
            900,
        );
        // An EARLIER packet arrives afterwards, carrying a real reading.
        let mut late = tick_at(OPEN + 3, 99.90, 400);
        late.total_buy_quantity = 12_500;
        late.total_sell_quantity = 3_100;
        cell.consume_tick(TfIndex::M1, &late, 0, strategy, 400);

        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(bar.total_buy_qty, 12_500);
        assert_eq!(bar.total_sell_qty, 3_100);
    }

    pub(super) fn tick_at(ts: u32, price: f32, cum_volume: u32) -> ParsedTick {
        ParsedTick {
            security_id: 13,
            exchange_segment_code: 0,
            last_traded_price: price,
            exchange_timestamp: ts,
            volume: cum_volume,
            ..ParsedTick::default()
        }
    }

    /// Plan ITEM 47, review round 9 (verified by the reviewer on a live
    /// sequence): the bar holding the market open must come out the same
    /// whether the pre-open bar before it was sealed by the catch-up sweep
    /// (then the 09:15 tick opens an EMPTY slot) or by the 09:15 tick itself
    /// (a ROLL). Before the fix the roll ignored the official day open and
    /// the two paths published different opening bars for the same ticks —
    /// and a WAL replay, which runs no sweep, rebuilt a different bar than
    /// live had stored.
    ///
    /// Widened in round 10: every timeframe (M10's 09:15 bucket starts at
    /// 09:10 and M30/M60's at 09:00, so for them the pre-open ticks already
    /// share the opening bar), the whole candle rather than three fields, and
    /// an official open that arrives on the SECOND tick of the bar. Both ticks
    /// share the 09:15:00 second so the snapshot is the opening bar on the
    /// one-second frames too.
    #[test]
    fn test_regression_roll_and_empty_open_stamp_the_same_day_open() {
        let strategy = FeedStrategy::DEFAULT;
        for late_open in [false, true] {
            for tf in TfIndex::ALL {
                let run = |sweep_first: bool| {
                    let mut cell = AggregatorCell::empty();
                    // Two pre-open trades (09:08) with no official open yet.
                    for (ts, cum) in [(OPEN - 420, 1_000_u32), (OPEN - 410, 1_010)] {
                        let t = tick_at(ts, 100.0, cum);
                        cell.consume_tick(tf, &t, cum.into(), strategy, cum.into());
                    }
                    if sweep_first {
                        // Seals the pre-open bar where it has already ended
                        // (M30/M60 keep it open: it is the opening bar).
                        let _ = cell.catch_up_seal(tf, OPEN);
                    }
                    let mut first = tick_at(OPEN, 102.0, 1_020);
                    first.day_open = if late_open { 0.0 } else { 101.0 };
                    cell.consume_tick(tf, &first, 1_020, strategy, 1_020);
                    let mut second = tick_at(OPEN, 103.0, 1_030);
                    second.day_open = 101.0;
                    cell.consume_tick(tf, &second, 1_030, strategy, 1_030);
                    cell.snapshot(tf)
                };
                let swept = run(true);
                let rolled = run(false);
                assert_eq!(swept, rolled, "{tf:?} late_open={late_open}");
                assert!(
                    (rolled.open - 101.0).abs() < 1e-9,
                    "{tf:?} late_open={late_open}: the bar that owns 09:15 opens at \
                     the official day open, got {}",
                    rolled.open
                );
            }
        }
    }

    /// Operator, 2026-10-05 ("Sign vs yesterday"): the bar holding 09:15 is
    /// signed against the PREVIOUS DAY's close, never against a pre-open bar.
    /// The ADANIENT shape: auction 2843.90, 09:15 close 2841.10, yesterday
    /// 2827.00. Against the pre-open bar the volume went negative; the
    /// broker's chart shows it positive. Both seal paths (sweep first, or the
    /// 09:15 tick rolling the pre-open bar) and every timeframe agree.
    #[test]
    fn test_regression_the_0915_bar_is_signed_against_yesterdays_close() {
        let strategy = FeedStrategy::DEFAULT;
        for tf in TfIndex::ALL {
            for sweep_first in [false, true] {
                let mut cell = AggregatorCell::empty();
                let mut pre = tick_at(OPEN - 420, 2843.90, 1_000);
                pre.day_close = 2827.00;
                cell.consume_tick(tf, &pre, 1_000, strategy, 1_000);
                if sweep_first {
                    let _ = cell.catch_up_seal(tf, OPEN);
                }
                let mut first = tick_at(OPEN, 2841.10, 46_810);
                first.day_open = 2843.90;
                first.day_close = 2827.00;
                cell.consume_tick(tf, &first, 46_810, strategy, 46_810);
                let bar = cell.snapshot(tf);
                assert!(
                    (bar.bucket_open_prev_close - f32_to_f64_clean(2827.00)).abs() < 1e-9,
                    "{tf:?} sweep_first={sweep_first}: baseline was {}",
                    bar.bucket_open_prev_close
                );
                assert!(
                    bar.signed_volume() > 0,
                    "{tf:?} sweep_first={sweep_first}: 09:15 closed above yesterday"
                );
            }
        }
    }

    /// The same ruling through both SEAL paths. Pre-open ticks never reach a
    /// cell any more, so the only bar that can still be open when the 09:15
    /// tick arrives is yesterday's last one (no day-close seal ran). With the
    /// sweep first, 09:15 opens an EMPTY slot (`fold`'s open path); without
    /// it, the 09:15 tick ROLLS yesterday's bar (the bucket-crossing path).
    /// Both must sign 09:15 against yesterday's close carried on the packet,
    /// not against yesterday's last bar.
    #[test]
    fn the_0915_bar_is_signed_against_yesterdays_close_on_both_seal_paths() {
        let strategy = FeedStrategy::DEFAULT;
        for tf in TfIndex::ALL {
            for sweep_first in [false, true] {
                let mut cell = AggregatorCell::empty();
                // 15:15 IST yesterday, last trade 2850.00.
                let yesterday = tick_at(OPEN - 86_400 + 21_600, 2850.00, 1_000);
                cell.consume_tick(tf, &yesterday, 0, strategy, 1_000);
                if sweep_first {
                    let _ = cell.catch_up_seal(tf, OPEN);
                }
                let mut first = tick_at(OPEN, 2841.10, 46_810);
                first.day_open = 2843.90;
                first.day_close = 2827.00;
                cell.consume_tick(tf, &first, 0, strategy, 46_810);
                let bar = cell.snapshot(tf);
                assert!(
                    (bar.bucket_open_prev_close - f32_to_f64_clean(2827.00)).abs() < 1e-9,
                    "{tf:?} sweep_first={sweep_first}: baseline was {}, want yesterday's close",
                    bar.bucket_open_prev_close
                );
                assert!(
                    bar.signed_volume() > 0,
                    "{tf:?} sweep_first={sweep_first}: 09:15 closed above yesterday's close \
                     and below yesterday's last bar; it must read positive"
                );
            }
        }
    }

    /// The bar AFTER 09:15 still compares against the bar before it, and a
    /// 09:15 packet with no previous close has no baseline (signed positive).
    #[test]
    fn only_the_market_open_bucket_uses_yesterdays_close() {
        let strategy = FeedStrategy::DEFAULT;
        let mut cell = AggregatorCell::empty();
        let first = tick_at(OPEN, 2841.10, 46_810);
        cell.consume_tick(TfIndex::M1, &first, 0, strategy, 46_810);
        assert_eq!(
            cell.snapshot(TfIndex::M1).bucket_open_prev_close,
            0.0,
            "no previous close on the packet and no earlier bar today"
        );
        let mut next = tick_at(OPEN + 60, 2830.00, 50_000);
        next.day_close = 2827.00;
        cell.consume_tick(TfIndex::M1, &next, 46_810, strategy, 50_000);
        let bar = cell.snapshot(TfIndex::M1);
        assert!(
            (bar.bucket_open_prev_close - f32_to_f64_clean(2841.10)).abs() < 1e-9,
            "09:16 compares against 09:15, not yesterday"
        );
        assert!(bar.signed_volume() < 0, "09:16 fell against 09:15");
    }

    /// A repeated quote (same trade, new book/OI) refreshes ONLY the quote
    /// fields of the bucket that trade belongs to. It never counts a tick,
    /// never moves a price, and never touches a bucket it does not belong to.
    #[test]
    fn refresh_repeat_quote_updates_only_quote_fields_of_its_own_bucket() {
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;
        let mut first = tick_at(OPEN + 10, 100.0, 1_000);
        first.open_interest = 500;
        first.total_buy_quantity = 40;
        first.total_sell_quantity = 60;
        cell.consume_tick(TfIndex::M1, &first, 1_000, strategy, 1_000);
        let before = cell.snapshot(TfIndex::M1);

        let mut repeat = first;
        repeat.open_interest = 700;
        repeat.total_buy_quantity = 45;
        repeat.total_sell_quantity = 55;
        assert!(cell.refresh_repeat_quote(
            TfIndex::M1,
            &repeat,
            &TickPrices::from_tick(&repeat),
            OPEN + 10
        ));

        let after = cell.snapshot(TfIndex::M1);
        assert_eq!(after.oi, 700);
        assert_eq!(after.total_buy_qty, 45);
        assert_eq!(after.total_sell_qty, 55);
        assert_eq!(
            after.tick_count, before.tick_count,
            "a repeat is not a trade"
        );
        assert_eq!(after.close.to_bits(), before.close.to_bits());
        assert_eq!(after.high.to_bits(), before.high.to_bits());
        assert_eq!(after.volume, before.volume);
        assert_eq!(after.last_receipt_ist_nanos, before.last_receipt_ist_nanos);

        // A zero quote field is "absent", never "now zero".
        let mut blank = first;
        blank.open_interest = 0;
        blank.total_buy_quantity = 0;
        blank.total_sell_quantity = 0;
        assert!(cell.refresh_repeat_quote(
            TfIndex::M1,
            &blank,
            &TickPrices::from_tick(&blank),
            OPEN + 10
        ));
        assert_eq!(cell.snapshot(TfIndex::M1).oi, 700);

        // A different bucket is refused and changes nothing.
        let mut elsewhere = first;
        elsewhere.open_interest = 999;
        assert!(!cell.refresh_repeat_quote(
            TfIndex::M1,
            &elsewhere,
            &TickPrices::from_tick(&elsewhere),
            OPEN + 120
        ));
        assert_eq!(cell.snapshot(TfIndex::M1).oi, 700);

        // A timeframe that never opened is refused.
        assert!(!cell.refresh_repeat_quote(
            TfIndex::M5,
            &repeat,
            &TickPrices::from_tick(&repeat),
            OPEN + 10
        ));
        assert!(cell.snapshot(TfIndex::M5).is_uninitialised());
    }

    /// `rebase_open_buckets` keeps what a bucket already counted and lets it
    /// keep rising across a cumulative RESTART.
    ///
    /// BITE PROOF: without the rebase, the second assertion below reads 900
    /// instead of 50,900 — the bucket freezes at its pre-restart figure and
    /// never counts another unit for the rest of its life.
    ///
    /// The rebase anchors at `cumulative − volume`, never at `cumulative`:
    /// those 900 units really traded, so anchoring at the restarted counter
    /// would erase them.
    #[test]
    fn rebase_open_buckets_preserves_counted_volume_and_resumes_counting() {
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;

        // A bucket that has counted 900 units against a near-ceiling counter.
        cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN, 100.0, 4_000_000_000),
            3_999_999_100,
            strategy,
            4_000_000_000,
        );
        assert_eq!(cell.snapshot(TfIndex::M1).volume, 900);

        // THE RESTART: the vendor's counter comes back near zero.
        cell.rebase_open_buckets(100_000);
        assert_eq!(
            cell.snapshot(TfIndex::M1).volume,
            900,
            "the units already counted must survive the rebase"
        );

        // 50,000 more trade off the RESTARTED counter, in the same bucket.
        cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 5, 101.0, 150_000),
            100_000,
            strategy,
            150_000,
        );
        assert_eq!(
            cell.snapshot(TfIndex::M1).volume,
            50_900,
            "900 before the restart plus 50,000 after it; a frozen bucket \
             would still read 900"
        );
    }

    /// An UNINITIALISED slot has no bucket to re-base, and touching one would
    /// fabricate a bucket that never opened.
    #[test]
    fn rebase_open_buckets_skips_slots_that_have_never_opened() {
        let mut cell = AggregatorCell::empty();
        cell.rebase_open_buckets(100_000);
        assert!(
            cell.snapshot(TfIndex::M1).is_uninitialised(),
            "a slot that never opened must stay uninitialised"
        );
    }

    /// Audit PR31b-2 (review 2026-10-03): `discard_carry` reports an
    /// outstanding carry once and clears it, so `force_seal` has nothing left
    /// to settle into the sealed bar.
    #[test]
    fn test_discard_carry_reports_an_outstanding_carry_once() {
        let mut cell = AggregatorCell::empty();
        let ord = TfIndex::S1.as_ordinal();
        cell.last_sealed[ord].bucket_start_ist_secs = 33_300;
        cell.last_sealed[ord].volume = 100;
        cell.carried_upto[ord] = 1_500;
        cell.carried_net[ord] = 400;
        assert!(cell.discard_carry(TfIndex::S1));
        assert_eq!(cell.carried_upto[ord], 0);
        assert_eq!(cell.carried_net[ord], 0);
        assert!(!cell.discard_carry(TfIndex::S1), "reported once");
        assert!(
            !cell.discard_carry(TfIndex::M1),
            "no carry, nothing reported"
        );
        assert!(
            cell.force_seal(TfIndex::S1).is_none(),
            "a discarded carry never amends the sealed bar"
        );
    }

    /// Plan ITEM 47 review: after a replay gap only a frame with NO open
    /// bucket breaks its chain; an open bucket keeps it, so the next bucket
    /// chains to the re-based endpoint and keeps its rolling tick's volume.
    #[test]
    fn test_rebase_open_buckets_after_gap_breaks_the_chain_only_where_nothing_is_open() {
        let open_m1 = || {
            let mut cell = AggregatorCell::empty();
            // M1 open at 09:15 with 7 counted; every other frame never opened.
            let m1 = &mut cell.slots[TfIndex::M1.as_ordinal()];
            m1.bucket_start_ist_secs = 33_300;
            m1.bucket_start_cumulative = 10;
            m1.volume = 7;
            cell.carried_upto[TfIndex::M1.as_ordinal()] = 3;
            cell.chain_broken = [false; TF_COUNT];
            cell
        };

        // The post-gap tick ROLLS M1 (it lands at 11:06:40): re-based,
        // counted volume kept, chain intact; unopened frames break it.
        let mut cell = open_m1();
        cell.rebase_open_buckets_after_gap(100_000, 40_000, 33_310, 0);
        for tf in TfIndex::ALL {
            let open = !cell.snapshot(tf).is_uninitialised();
            assert_eq!(
                cell.chain_broken[tf.as_ordinal()],
                !open,
                "{tf:?}: chain broken exactly when no bucket is open"
            );
        }
        let m1 = cell.snapshot(TfIndex::M1);
        assert_eq!(
            m1.bucket_start_cumulative,
            100_000 - 7,
            "re-based, volume kept"
        );
        assert_eq!(
            cell.carried_upto[TfIndex::M1.as_ordinal()],
            0,
            "carry dropped"
        );

        // The post-gap tick lands INSIDE the open M1 bucket (09:15:30): the
        // whole skipped span is in this bucket, so nothing moves and the
        // cumulative attributes it exactly.
        let mut cell = open_m1();
        cell.rebase_open_buckets_after_gap(100_000, 33_330, 33_310, 0);
        let m1 = cell.snapshot(TfIndex::M1);
        assert_eq!(m1.bucket_start_cumulative, 10, "same bucket: not re-based");
        assert!(
            !m1.net_volume_classified,
            "same bucket: the net no longer covers the gross"
        );
        assert!(!cell.chain_broken[TfIndex::M1.as_ordinal()]);
        assert_eq!(
            cell.carried_upto[TfIndex::M1.as_ordinal()],
            3,
            "same bucket: carry kept"
        );

        // Same bucket, but the last COUNTED tick was before it opened (a
        // stale packet opened it): the span began elsewhere, so it re-bases.
        let mut cell = open_m1();
        cell.rebase_open_buckets_after_gap(100_000, 33_330, 33_290, 0);
        let m1 = cell.snapshot(TfIndex::M1);
        assert_eq!(
            m1.bucket_start_cumulative,
            100_000 - 7,
            "opened after the last counted tick: re-based"
        );
    }

    #[test]
    fn test_a_late_arriving_day_open_still_reaches_the_days_first_bucket() {
        // WHAT THIS ACTUALLY PINS (operator asked 2026-08-19 whether the
        // candle opens at the pre-market price; investigation below).
        //
        // I first believed pre-open ticks reached this fold and stamped the
        // 09:15 candle with a pre-market price. THEY DO NOT — the aggregator
        // refuses anything with `secs_of_day < MARKET_OPEN_SECS_OF_DAY_IST`
        // one layer up, so `bucket_start`'s clamp of pre-open timestamps into
        // the 09:15 bucket is defence-in-depth for a caller that does not
        // exist. The reported bug was not real, and this test exists for the
        // NARROWER case that is.
        //
        // The real risk: the day's first IN-SESSION tick can carry
        // `day_open == 0` — a thin instrument whose session open the vendor
        // has not populated yet. The bucket opens at that tick's price, and
        // `fold_in_bucket` moves `open` only to a strictly earlier TRADE (R6,
        // 2026-10-01), never to the official open, so without this path the
        // official open would never reach any candle that day.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;

        // First in-session tick, but no session open published yet.
        let first = tick_at(OPEN, 23_990.00, 5);
        assert_eq!(first.day_open, 0.0, "fixture models the unpopulated case");
        cell.consume_tick(TfIndex::M1, &first, 0, strategy, 5);
        assert_eq!(
            cell.snapshot(TfIndex::M1).open,
            f32_to_f64_clean(23_990.00),
            "with nothing better available the bucket opens at the traded price"
        );

        // Same bucket, seconds later: the official open arrives.
        let mut later = tick_at(OPEN + 10, 24_010.00, 12);
        later.day_open = 24_000.25;
        cell.consume_tick(TfIndex::M1, &later, 0, strategy, 12);
        assert_eq!(
            cell.snapshot(TfIndex::M1).open,
            f32_to_f64_clean(24_000.25),
            "a day_open arriving after the bucket opened still belongs to it"
        );
    }

    /// A REPEAT (same trade re-sent on a book change) can be the first packet
    /// to carry the official open. It must stamp the day's first bucket just
    /// as a trade would — otherwise classifying it as a repeat would cost the
    /// bar, and `session_open`, the exchange open for the whole day.
    ///
    /// BITE PROOF: delete the arm-and-stamp block in `refresh_repeat_quote`
    /// and the `open` assertion reads the traded price 23,990.00.
    #[test]
    fn a_repeat_quote_carrying_the_late_day_open_still_stamps_the_first_bucket() {
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;
        let first = tick_at(OPEN, 23_990.00, 5);
        assert_eq!(first.day_open, 0.0, "fixture models the unpopulated case");
        cell.consume_tick(TfIndex::M1, &first, 0, strategy, 5);

        let mut repeat = first;
        repeat.day_open = 24_000.25;
        assert!(cell.refresh_repeat_quote(
            TfIndex::M1,
            &repeat,
            &TickPrices::from_tick(&repeat),
            OPEN
        ));
        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(bar.open, f32_to_f64_clean(24_000.25));
        assert_eq!(bar.session_open, f32_to_f64_clean(24_000.25));
        assert!(
            bar.low <= bar.open && bar.open <= bar.high,
            "the stamped open must sit inside its own range"
        );
        assert_eq!(bar.tick_count, 1, "a repeat is still not a trade");

        // The arm is spent: a second official-open re-send changes nothing.
        let mut again = first;
        again.day_open = 24_111.00;
        assert!(cell.refresh_repeat_quote(
            TfIndex::M1,
            &again,
            &TickPrices::from_tick(&again),
            OPEN
        ));
        assert_eq!(cell.snapshot(TfIndex::M1).open, f32_to_f64_clean(24_000.25));
    }

    /// The previous-close half, and a bucket that is not the day's first:
    /// a late `day_close` becomes the bar's `prev_day_close`, and a late
    /// `day_open` still updates `session_open` but can NEVER re-open a bar
    /// that is not the day's first bucket.
    #[test]
    fn a_repeat_quote_refreshes_prev_close_and_never_reopens_a_later_bucket() {
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;
        let later = OPEN + 600;
        let first = tick_at(later, 101.0, 5);
        cell.consume_tick(TfIndex::M1, &first, 0, strategy, 5);
        let before = cell.snapshot(TfIndex::M1);

        let mut repeat = first;
        repeat.day_close = 99.5;
        repeat.day_open = 100.25;
        assert!(cell.refresh_repeat_quote(
            TfIndex::M1,
            &repeat,
            &TickPrices::from_tick(&repeat),
            later
        ));
        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(bar.prev_day_close, f32_to_f64_clean(99.5));
        assert_eq!(bar.session_open, f32_to_f64_clean(100.25));
        assert_eq!(
            bar.open.to_bits(),
            before.open.to_bits(),
            "a later bucket is never re-opened at the official open"
        );
    }

    /// A repeat that is OLDER than the bucket's last trade may only fill a
    /// quote field the bucket has never seen; it can never overwrite one a
    /// newer packet already set.
    #[test]
    fn an_older_repeat_quote_fills_empty_fields_but_never_overwrites_newer_ones() {
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;
        let mut first = tick_at(OPEN + 30, 100.0, 5);
        first.open_interest = 500;
        cell.consume_tick(TfIndex::M1, &first, 0, strategy, 5);

        let mut older = first;
        older.open_interest = 400;
        older.total_buy_quantity = 11;
        older.total_sell_quantity = 22;
        assert!(cell.refresh_repeat_quote(
            TfIndex::M1,
            &older,
            &TickPrices::from_tick(&older),
            OPEN + 10
        ));
        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(bar.oi, 500, "an older packet never overwrites a newer OI");
        assert_eq!(bar.total_buy_qty, 11, "an empty field is filled");
        assert_eq!(bar.total_sell_qty, 22, "an empty field is filled");

        let mut older_again = older;
        older_again.total_buy_quantity = 99;
        older_again.total_sell_quantity = 98;
        assert!(cell.refresh_repeat_quote(
            TfIndex::M1,
            &older_again,
            &TickPrices::from_tick(&older_again),
            OPEN + 10
        ));
        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(bar.total_buy_qty, 11);
        assert_eq!(bar.total_sell_qty, 22);
    }

    #[test]
    fn test_the_day_open_arm_cannot_be_spent_by_any_bucket_after_the_first() {
        // The other half, and the reason the roll disarms: once the day's
        // first bucket is behind us the official open must never be stamped
        // again. A permanently-live arm would open every later bar at the
        // session open — the opposite error, and equally wrong.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;

        // First bucket, no day_open available — arm stays live.
        let first = tick_at(OPEN, 23_990.00, 5);
        cell.consume_tick(TfIndex::M1, &first, 0, strategy, 5);

        // Roll into the next minute; day_open is on the wire now, but this
        // bucket is NOT the day's first and must open at its own price.
        let mut second = tick_at(OPEN + 60, 24_055.5, 20);
        second.day_open = 24_000.25;
        cell.consume_tick(TfIndex::M1, &second, 0, strategy, 20);
        assert_eq!(
            cell.snapshot(TfIndex::M1).open,
            f32_to_f64_clean(24_055.5),
            "every bucket after the first opens at its OWN first traded price"
        );
    }

    #[test]
    fn test_tick_prices_from_tick_widening_is_pure_and_matches_the_inline_fold() {
        // Widening must be a pure function of the tick — that is precisely
        // what makes hoisting it out of the timeframe loop safe. If this ever
        // stops holding, one derivation per tick is NOT interchangeable with
        // TF_COUNT of them and `consume_tick_with_prices` becomes unsound.
        let t = tick_at(OPEN, 24_000.05, 10);
        assert_eq!(TickPrices::from_tick(&t), TickPrices::from_tick(&t));

        // And it must agree, bit for bit, with the conversion the fold used to
        // perform inline — this is the equivalence the hoist relies on.
        let mut full = tick_at(OPEN, 24_000.05, 10);
        full.day_open = 24_000.25;
        full.day_close = 23_950.75;
        let p = TickPrices::from_tick(&full);
        assert_eq!(
            p.last_traded_price,
            f32_to_f64_clean(full.last_traded_price)
        );
        assert_eq!(p.day_open, f32_to_f64_clean(full.day_open));
        assert_eq!(p.day_close, f32_to_f64_clean(full.day_close));
    }

    #[test]
    fn test_tick_prices_subnormal_day_field_collapses_to_sentinel() {
        // Pins the HONEST LIMIT documented on `TickPrices`: the widening is
        // NOT bit-identical to the old raw-value guard for subnormal f32.
        // `f32_to_f64_clean` formats through a 24-byte buffer and Rust's f32
        // Display never uses scientific notation, so a positive subnormal
        // overflows it and parses back to 0.0.
        let mut t = tick_at(OPEN, 24_000.05, 10);
        t.day_open = f32::MIN_POSITIVE;
        let p = TickPrices::from_tick(&t);
        assert!(
            t.day_open > 0.0,
            "precondition: the RAW value is strictly positive"
        );
        assert_eq!(
            p.day_open, 0.0,
            "a subnormal day_open widens to the 0.0 sentinel — the documented \
             divergence from the old raw-value guard, not an identity"
        );
    }

    #[test]
    fn test_tick_prices_collapses_absent_and_nan_day_fields_to_sentinel() {
        // `> 0.0` is false for NaN, so a poisoned day field must land on the
        // 0.0 sentinel rather than propagate — otherwise NaN would be
        // absorbing under the fold's comparisons and poison the bar. Callers
        // test the CONVERTED value, so this preserves the original semantics.
        let mut blank = tick_at(OPEN, 24_000.05, 10);
        blank.day_open = 0.0;
        blank.day_close = f32::NAN;
        let p = TickPrices::from_tick(&blank);
        assert_eq!(
            p.day_open, 0.0,
            "absent day_open must widen to the sentinel"
        );
        assert_eq!(
            p.day_close, 0.0,
            "NaN day_close must collapse to the sentinel, never propagate"
        );
        assert!(
            p.last_traded_price > 0.0,
            "a sane LTP still widens normally"
        );

        // A NEGATIVE day field is equally non-adoptable.
        let mut neg = tick_at(OPEN, 24_000.05, 10);
        neg.day_open = -1.0;
        assert_eq!(TickPrices::from_tick(&neg).day_open, 0.0);
    }

    #[test]
    fn test_consume_tick_with_prices_matches_the_convenience_wrapper() {
        // The wrapper must be a pure delegation: same outcome, same state.
        // If these ever diverge, the hot loop and every test call site are
        // exercising different code.
        let t = tick_at(OPEN, 24_000.05, 10);
        let mut a = AggregatorCell::empty();
        let mut b = AggregatorCell::empty();

        let out_a = a.consume_tick(TfIndex::M1, &t, 0, FeedStrategy::DEFAULT, 10);
        let out_b = b.consume_tick_with_prices(
            TfIndex::M1,
            &t,
            TickPrices::from_tick(&t),
            0,
            FeedStrategy::DEFAULT,
            10,
        );

        assert_eq!(
            format!("{out_a:?}"),
            format!("{out_b:?}"),
            "wrapper and hoisted-price path must return the same outcome"
        );
        assert_eq!(
            a.snapshot(TfIndex::M1),
            b.snapshot(TfIndex::M1),
            "wrapper and hoisted-price path must leave identical bar state"
        );
    }

    #[test]
    fn test_tick_price_is_sane_rejects_nan_inf_and_nonpositive() {
        assert!(tick_price_is_sane(&tick_at(OPEN, 100.0, 0)));
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -1.0] {
            assert!(
                !tick_price_is_sane(&tick_at(OPEN, bad, 0)),
                "price {bad} must be refused"
            );
        }
    }

    /// The half the finite/positive gate never covered: an absurd-but-FINITE
    /// price. `f32::MAX` passes `is_finite() && > 0.0` cleanly, and before the
    /// ceiling was wired it pinned the bucket's running-max `high` at 3.4e38
    /// for the rest of the minute. Bite-proven: delete the `<= MAX_PLAUSIBLE_LTP`
    /// term and the `f32::MAX` / `1e30` rows below flip to accepted.
    #[test]
    fn test_tick_price_is_sane_rejects_absurd_but_finite_prices() {
        for absurd in [f32::MAX, 1e30, 1e20, MAX_PLAUSIBLE_LTP * 1.5] {
            assert!(
                !tick_price_is_sane(&tick_at(OPEN, absurd, 0)),
                "price {absurd} is finite and positive but 500x+ above any real \
                 NSE instrument — it must be refused before it poisons a high/low"
            );
        }
    }

    /// The ceiling must never cost a real quote. MRF (~1.5 lakh) is the most
    /// expensive real NSE instrument; the boundary itself is inclusive.
    #[test]
    fn test_tick_price_is_sane_accepts_every_real_instrument_price() {
        for real in [0.05, 1.0, 52_000.0, 82_000.0, 150_000.0, MAX_PLAUSIBLE_LTP] {
            assert!(
                tick_price_is_sane(&tick_at(OPEN, real, 0)),
                "price {real} is a plausible quote and must be folded"
            );
        }
    }

    /// The ceiling is checked on the RAW `f32`, deliberately before widening.
    /// This pins WHY: `f32_to_f64_clean(f32::MAX)` is `3.4028235e23`, not
    /// `3.4e38` (the buffer-truncation limit documented on `TickPrices`), so a
    /// post-widening check would bound a value 15 orders of magnitude off from
    /// what the wire actually carried.
    #[test]
    fn test_tick_price_ceiling_is_checked_before_widening_not_after() {
        let widened = f32_to_f64_clean(f32::MAX);
        assert!(
            widened < f64::from(f32::MAX) / 1e10,
            "premise: widening f32::MAX truncates to ~3.4e23, got {widened}"
        );
        assert!(
            !tick_price_is_sane(&tick_at(OPEN, f32::MAX, 0)),
            "the raw value is what gets bounded"
        );
    }

    #[test]
    fn test_aggregator_cell_empty_starts_uninitialised_on_every_timeframe() {
        let cell = AggregatorCell::empty();
        for tf in TfIndex::ALL {
            assert!(
                cell.snapshot(tf).is_uninitialised(),
                "{tf:?} must start uninitialised (sparsity sentinel)"
            );
        }
    }

    #[test]
    fn test_aggregator_cell_snapshot_reflects_the_open_bucket() {
        let mut cell = AggregatorCell::empty();
        let out = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 5, 100.5, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        assert_eq!(out, ConsumeOutcome::Updated);
        let s = cell.snapshot(TfIndex::M1);
        assert_eq!(s.bucket_start_ist_secs, OPEN);
        assert_eq!(s.open, 100.5);
        assert_eq!(s.high, 100.5);
        assert_eq!(s.low, 100.5);
        assert_eq!(s.close, 100.5);
        assert_eq!(s.tick_count, 1);
        assert_eq!(s.volume, 10);
        // Untouched timeframes stay empty — sparsity.
        assert!(
            cell.snapshot(TfIndex::M15).is_uninitialised(),
            "an untouched timeframe must stay empty"
        );
    }

    #[test]
    fn test_aggregator_cell_consume_tick_folds_ohlcv_within_one_bucket() {
        let mut cell = AggregatorCell::empty();
        let prices = [100.0_f32, 103.0, 98.0, 101.0];
        for (i, p) in prices.iter().enumerate() {
            let ts = OPEN + u32::try_from(i).expect("small");
            let cum = u32::try_from((i + 1) * 10).expect("small");
            let out = cell.consume_tick(
                TfIndex::M1,
                &tick_at(ts, *p, cum),
                0,
                FeedStrategy::DEFAULT,
                u64::from(cum),
            );
            assert_eq!(out, ConsumeOutcome::Updated, "tick {i} must not seal");
        }
        let s = cell.snapshot(TfIndex::M1);
        assert_eq!(s.open, 100.0);
        assert_eq!(s.high, 103.0);
        assert_eq!(s.low, 98.0);
        assert_eq!(s.close, 101.0);
        assert_eq!(s.tick_count, 4);
        assert_eq!(s.volume, 40, "incremental volume = cumulative - baseline");
    }

    #[test]
    fn test_aggregator_cell_consume_tick_seals_exactly_once_at_the_boundary() {
        let mut cell = AggregatorCell::empty();
        // Fill the first minute.
        for i in 0..3_u32 {
            let _ = cell.consume_tick(
                TfIndex::M1,
                &tick_at(OPEN + i, 100.0 + i as f32, 10),
                0,
                FeedStrategy::DEFAULT,
                10,
            );
        }
        // Cross into the next minute.
        let out = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 60, 110.0, 20),
            10,
            FeedStrategy::DEFAULT,
            20,
        );
        let ConsumeOutcome::Sealed { sealed_state } = out else {
            panic!("boundary crossing must seal, got {out:?}");
        };
        assert_eq!(sealed_state.bucket_start_ist_secs, OPEN);
        assert_eq!(sealed_state.close, 102.0);
        assert_eq!(sealed_state.tick_count, 3);
        // The very next tick in the NEW bucket must NOT seal again.
        let out2 = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 61, 111.0, 21),
            10,
            FeedStrategy::DEFAULT,
            21,
        );
        assert_eq!(
            out2,
            ConsumeOutcome::Updated,
            "second seal of the same bucket"
        );
        assert_eq!(cell.snapshot(TfIndex::M1).bucket_start_ist_secs, OPEN + 60);
    }

    #[test]
    fn test_aggregator_cell_consume_tick_refold_amends_the_last_sealed_bucket() {
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN, 100.0, 10),
            0,
            FeedStrategy::REFOLD,
            10,
        );
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 60, 105.0, 20),
            10,
            FeedStrategy::REFOLD,
            20,
        );
        // A tick whose LTT is inside the SEALED minute arrives late.
        let out = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 59, 130.0, 21),
            10,
            FeedStrategy::REFOLD,
            21,
        );
        let ConsumeOutcome::AmendedLate { amended_state } = out else {
            panic!("1-bucket-late tick under Refold must amend, got {out:?}");
        };
        assert_eq!(amended_state.bucket_start_ist_secs, OPEN);
        assert_eq!(amended_state.high, 130.0, "late high must win");
        assert_eq!(amended_state.close, 130.0, "later LTT sets close");
        assert_eq!(
            amended_state.open, 100.0,
            "a late trade LATER than the open trade never amends the open"
        );
        assert_eq!(amended_state.volume, 10, "volume is never amended");
    }

    // -- R6 (2026-10-01): a bar opens at its EARLIEST trade, not its first
    //    arrival. The 10:00 bucket is deliberately not the day's first session
    //    bucket, so the official-open arm cannot reach it.

    /// 10:00:00 IST of [`DAY`].
    const TEN: u32 = DAY + 36_000;

    #[test]
    fn open_is_the_earliest_trade_not_the_first_arrival() {
        // BITE PROOF: before R6 `fold_in_bucket` never touched `open`, so the
        // bar opened at 101 (the first ARRIVAL) and this asserts 101 == 100.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;
        cell.consume_tick(TfIndex::M1, &tick_at(TEN + 30, 101.0, 20), 0, strategy, 20);
        assert_eq!(cell.snapshot(TfIndex::M1).open, 101.0);
        assert_eq!(cell.snapshot(TfIndex::M1).open_ts_ist_secs, TEN + 30);
        // Earlier trade, later arrival, same bucket.
        cell.consume_tick(TfIndex::M1, &tick_at(TEN + 10, 100.0, 10), 0, strategy, 10);
        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(bar.open, 100.0, "the earliest trade owns the open");
        assert_eq!(bar.open_ts_ist_secs, TEN + 10);
        assert_eq!(bar.close, 101.0, "the latest trade still owns the close");
        assert_eq!(bar.low, 100.0);
        assert_eq!(bar.high, 101.0);
    }

    #[test]
    fn within_one_second_the_first_arrival_keeps_the_open() {
        // The mirror of the close rule (last arrival wins within a second):
        // the guard is STRICTLY earlier, so a same-second packet never moves
        // the open.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;
        cell.consume_tick(TfIndex::M1, &tick_at(TEN + 10, 100.0, 10), 0, strategy, 10);
        cell.consume_tick(TfIndex::M1, &tick_at(TEN + 10, 99.0, 12), 0, strategy, 12);
        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(
            bar.open, 100.0,
            "same second: the first arrival keeps the open"
        );
        assert_eq!(bar.open_ts_ist_secs, TEN + 10);
        assert_eq!(
            bar.close, 99.0,
            "same second: the last arrival takes the close"
        );
        assert_eq!(bar.low, 99.0);
    }

    #[test]
    fn the_official_day_open_is_never_superseded() {
        // The day's first session bucket (09:15) with the official open armed
        // and published on the first packet: the open is PINNED (stamp 0),
        // and an earlier-stamped later arrival leaves it at the official open.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;
        let mut first = tick_at(OPEN + 30, 101.0, 20);
        first.day_open = 98.0;
        cell.consume_tick(TfIndex::M1, &first, 0, strategy, 20);
        assert_eq!(cell.snapshot(TfIndex::M1).open, 98.0);
        assert_eq!(cell.snapshot(TfIndex::M1).open_ts_ist_secs, 0, "pinned");
        cell.consume_tick(TfIndex::M1, &tick_at(OPEN + 5, 100.0, 10), 0, strategy, 10);
        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(bar.open, 98.0, "no trade replaces the official open");
        assert_eq!(bar.open_ts_ist_secs, 0);
        assert!(bar.low <= bar.open && bar.open <= bar.high);

        // The LATE stamp site pins too: a bucket opened by a trade (no
        // official open yet) takes the official open when it arrives, and an
        // earlier trade after that cannot take it back.
        let mut cell = AggregatorCell::empty();
        cell.consume_tick(TfIndex::M1, &tick_at(OPEN + 30, 101.0, 20), 0, strategy, 20);
        assert_eq!(cell.snapshot(TfIndex::M1).open_ts_ist_secs, OPEN + 30);
        let mut late_open = tick_at(OPEN + 40, 102.0, 25);
        late_open.day_open = 98.0;
        cell.consume_tick(TfIndex::M1, &late_open, 0, strategy, 25);
        assert_eq!(cell.snapshot(TfIndex::M1).open, 98.0);
        assert_eq!(cell.snapshot(TfIndex::M1).open_ts_ist_secs, 0, "pinned");
        cell.consume_tick(TfIndex::M1, &tick_at(OPEN + 1, 100.0, 10), 0, strategy, 10);
        assert_eq!(cell.snapshot(TfIndex::M1).open, 98.0);
    }

    #[test]
    fn a_late_earlier_trade_amends_the_sealed_bars_open() {
        // `fold_late_hlc` was the second arrival-ordered open: a late trade
        // stamped before the sealed bar's open trade now amends the open, and
        // the bar is re-emitted as `AmendedLate`.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::REFOLD;
        cell.consume_tick(TfIndex::M1, &tick_at(TEN + 30, 100.0, 10), 0, strategy, 10);
        // A 10:01 tick seals the 10:00 bar.
        let sealed =
            cell.consume_tick(TfIndex::M1, &tick_at(TEN + 60, 105.0, 20), 10, strategy, 20);
        assert!(
            matches!(sealed, ConsumeOutcome::Sealed { .. }),
            "got {sealed:?}"
        );
        let out = cell.consume_tick(TfIndex::M1, &tick_at(TEN + 2, 97.0, 21), 10, strategy, 21);
        let ConsumeOutcome::AmendedLate { amended_state } = out else {
            panic!("a late trade into the sealed bar must amend, got {out:?}");
        };
        assert_eq!(amended_state.bucket_start_ist_secs, TEN);
        assert_eq!(
            amended_state.open, 97.0,
            "the earlier late trade owns the open"
        );
        assert_eq!(amended_state.open_ts_ist_secs, TEN + 2);
        assert_eq!(amended_state.low, 97.0);
        assert_eq!(
            amended_state.close, 100.0,
            "an EARLIER trade never takes the close"
        );
        assert_eq!(amended_state.volume, 10, "volume is never amended");
    }

    #[test]
    fn test_aggregator_cell_consume_tick_discard_policy_never_amends() {
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN, 100.0, 10),
            0,
            FeedStrategy::DISCARD,
            10,
        );
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 60, 105.0, 20),
            10,
            FeedStrategy::DISCARD,
            20,
        );
        let out = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 59, 130.0, 21),
            10,
            FeedStrategy::DISCARD,
            21,
        );
        assert_eq!(out, ConsumeOutcome::DiscardLate);
        let last = cell
            .last_sealed_snapshot(TfIndex::M1)
            .expect("intraday seal is amendable-tracked");
        assert_eq!(last.high, 100.0, "Discard must leave the sealed bar alone");
    }

    #[test]
    fn test_aggregator_cell_consume_tick_discards_a_two_bucket_late_tick() {
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN, 100.0, 10),
            0,
            FeedStrategy::REFOLD,
            10,
        );
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 60, 105.0, 20),
            10,
            FeedStrategy::REFOLD,
            20,
        );
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 120, 106.0, 30),
            20,
            FeedStrategy::REFOLD,
            30,
        );
        // Now OPEN's bucket is 2 buckets behind — not amendable.
        let out = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 1, 999.0, 31),
            20,
            FeedStrategy::REFOLD,
            31,
        );
        assert_eq!(out, ConsumeOutcome::DiscardLate);
    }

    #[test]
    fn test_aggregator_cell_last_sealed_snapshot_is_none_until_an_intraday_seal() {
        let mut cell = AggregatorCell::empty();
        assert_eq!(cell.last_sealed_snapshot(TfIndex::M1), None);
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN, 100.0, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        assert_eq!(cell.last_sealed_snapshot(TfIndex::M1), None);
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 60, 105.0, 20),
            10,
            FeedStrategy::DEFAULT,
            20,
        );
        assert!(cell.last_sealed_snapshot(TfIndex::M1).is_some());
    }

    #[test]
    fn test_aggregator_cell_force_seal_emits_nothing_for_an_untouched_slot() {
        let mut cell = AggregatorCell::empty();
        for tf in TfIndex::ALL {
            assert_eq!(
                cell.force_seal(tf),
                None,
                "{tf:?} never opened — force_seal must emit NOTHING (sparsity)"
            );
        }
    }

    #[test]
    fn test_aggregator_cell_force_seal_drains_and_clears_the_amendable_bucket() {
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN, 100.0, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 60, 105.0, 20),
            10,
            FeedStrategy::DEFAULT,
            20,
        );
        assert!(cell.last_sealed_snapshot(TfIndex::M1).is_some());
        let sealed = cell.force_seal(TfIndex::M1).expect("open bucket drained");
        assert_eq!(sealed.bucket_start_ist_secs, OPEN + 60);
        assert!(cell.snapshot(TfIndex::M1).is_uninitialised());
        assert_eq!(
            cell.last_sealed_snapshot(TfIndex::M1),
            None,
            "day-boundary seal must make yesterday un-amendable"
        );
        // Second force_seal is a no-op — never a duplicate emission.
        assert_eq!(cell.force_seal(TfIndex::M1), None);
    }

    #[test]
    fn test_aggregator_cell_catch_up_seal_respects_the_cutoff_and_blocks_reopen() {
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 5, 100.0, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        // Cutoff before the bucket end -> must NOT seal.
        assert_eq!(cell.catch_up_seal(TfIndex::M1, OPEN + 59), None);
        // Cutoff at/after the exclusive end -> seals.
        let sealed = cell
            .catch_up_seal(TfIndex::M1, OPEN + 60)
            .expect("bucket end reached");
        assert_eq!(sealed.bucket_start_ist_secs, OPEN);
        assert!(cell.snapshot(TfIndex::M1).is_uninitialised());
        // An uninitialised slot never catch-up-seals.
        assert_eq!(cell.catch_up_seal(TfIndex::M1, OPEN + 600), None);
        // A tick for the just-sealed bucket must NOT re-open it (that would
        // lose open/high/low and UPSERT a corrupted bar).
        let out = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 30, 101.0, 11),
            10,
            FeedStrategy::REFOLD,
            11,
        );
        assert!(
            matches!(out, ConsumeOutcome::AmendedLate { .. }),
            "must amend, never re-open; got {out:?}"
        );
        assert!(
            cell.snapshot(TfIndex::M1).is_uninitialised(),
            "the open slot must stay empty"
        );
    }

    #[test]
    fn test_open_bucket_uses_day_open_only_for_the_days_first_bar() {
        let mut cell = AggregatorCell::empty();
        let mut t = tick_at(OPEN, 100.0, 10);
        t.day_open = 99.0;
        let _ = cell.consume_tick(TfIndex::M1, &t, 0, FeedStrategy::DEFAULT, 10);
        assert_eq!(
            cell.snapshot(TfIndex::M1).open,
            99.0,
            "day's first bar opens at the exchange day-open"
        );
        let mut t2 = tick_at(OPEN + 60, 107.0, 20);
        t2.day_open = 99.0;
        let _ = cell.consume_tick(TfIndex::M1, &t2, 10, FeedStrategy::DEFAULT, 20);
        assert_eq!(
            cell.snapshot(TfIndex::M1).open,
            107.0,
            "an intraday crossing opens at the LTP, never day_open"
        );
    }

    #[test]
    fn test_fold_in_bucket_keeps_last_non_zero_prev_day_close() {
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN, 100.0, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        let mut t = tick_at(OPEN + 1, 101.0, 11);
        t.day_close = 95.0;
        let _ = cell.consume_tick(TfIndex::M1, &t, 0, FeedStrategy::DEFAULT, 11);
        assert_eq!(cell.snapshot(TfIndex::M1).prev_day_close, 95.0);
        // A later blank (0.0) must NOT clobber it.
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 2, 102.0, 12),
            0,
            FeedStrategy::DEFAULT,
            12,
        );
        assert_eq!(cell.snapshot(TfIndex::M1).prev_day_close, 95.0);
    }

    #[test]
    fn test_fold_late_hlc_never_lets_an_earlier_tick_clobber_the_close() {
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 50, 100.0, 10),
            0,
            FeedStrategy::REFOLD,
            10,
        );
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 60, 105.0, 20),
            10,
            FeedStrategy::REFOLD,
            20,
        );
        // Late tick with an EARLIER LTT than the sealed close.
        let out = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 40, 90.0, 21),
            10,
            FeedStrategy::REFOLD,
            21,
        );
        let ConsumeOutcome::AmendedLate { amended_state } = out else {
            panic!("expected amend, got {out:?}");
        };
        assert_eq!(amended_state.low, 90.0, "low still takes the extreme");
        assert_eq!(
            amended_state.close, 100.0,
            "an EARLIER late tick must not clobber the close"
        );
    }

    // -- receipt stamps (2026-09-22, coverage finding A11) -----------------

    fn tick_recv(ts: u32, price: f32, cum: u32, received_at_nanos: i64) -> ParsedTick {
        ParsedTick {
            received_at_nanos,
            ..tick_at(ts, price, cum)
        }
    }

    /// min / max over out-of-order receipts, a `0` ("no receipt") that must
    /// NOT peg the first stamp, the IST shift, and a reset on bucket roll.
    #[test]
    fn receipt_stamps_take_min_and_max_skip_zero_and_reset_on_roll() {
        const S: i64 = 1_000_000_000;
        let base = 1_790_000_000 * S; // a UTC receipt instant
        let mut cell = AggregatorCell::empty();
        let st = FeedStrategy::DEFAULT;
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_recv(OPEN, 100.0, 1, base + 2 * S),
            0,
            st,
            1,
        );
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_recv(OPEN + 1, 101.0, 2, base + S),
            0,
            st,
            2,
        );
        let _ = cell.consume_tick(TfIndex::M1, &tick_recv(OPEN + 2, 102.0, 3, 0), 0, st, 3);
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_recv(OPEN + 3, 103.0, 4, base + 3 * S),
            0,
            st,
            4,
        );
        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(bar.first_receipt_ist_nanos, base + S + IST_UTC_OFFSET_NANOS);
        assert_eq!(
            bar.last_receipt_ist_nanos,
            base + 3 * S + IST_UTC_OFFSET_NANOS
        );

        // Roll into the next minute: both stamps re-seed from the new tick.
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_recv(OPEN + 60, 104.0, 5, base + 70 * S),
            0,
            st,
            5,
        );
        let next = cell.snapshot(TfIndex::M1);
        assert_eq!(
            next.first_receipt_ist_nanos,
            base + 70 * S + IST_UTC_OFFSET_NANOS
        );
        assert_eq!(
            next.last_receipt_ist_nanos,
            base + 70 * S + IST_UTC_OFFSET_NANOS
        );
    }

    /// A bucket whose first ticks carry no receipt takes the first REAL one
    /// on both edges rather than keeping `0`.
    #[test]
    fn a_bucket_opened_without_a_receipt_takes_the_first_real_one() {
        const S: i64 = 1_000_000_000;
        let base = 1_790_000_000 * S;
        let mut cell = AggregatorCell::empty();
        let st = FeedStrategy::DEFAULT;
        let _ = cell.consume_tick(TfIndex::M1, &tick_recv(OPEN, 100.0, 1, 0), 0, st, 1);
        assert_eq!(cell.snapshot(TfIndex::M1).first_receipt_ist_nanos, 0);
        let _ = cell.consume_tick(TfIndex::M1, &tick_recv(OPEN + 1, 101.0, 2, base), 0, st, 2);
        let bar = cell.snapshot(TfIndex::M1);
        assert_eq!(bar.first_receipt_ist_nanos, base + IST_UTC_OFFSET_NANOS);
        assert_eq!(bar.last_receipt_ist_nanos, base + IST_UTC_OFFSET_NANOS);
    }

    /// The late path re-emits the amended bar and the writer recomputes the
    /// delays from it, so a late tick must widen `last_receipt` — otherwise
    /// the rewritten row claims every tick arrived before the close.
    ///
    /// BITE PROOF: drop the receipt block from `fold_late_hlc` and the
    /// `last_receipt` assertion reads the pre-amend value.
    #[test]
    fn a_late_tick_widens_the_amended_bars_last_receipt() {
        const S: i64 = 1_000_000_000;
        let base = 1_790_000_000 * S;
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_recv(OPEN + 50, 100.0, 10, base),
            0,
            FeedStrategy::REFOLD,
            10,
        );
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_recv(OPEN + 60, 105.0, 20, base + 11 * S),
            10,
            FeedStrategy::REFOLD,
            20,
        );
        let out = cell.consume_tick(
            TfIndex::M1,
            &tick_recv(OPEN + 55, 99.0, 21, base + 40 * S),
            10,
            FeedStrategy::REFOLD,
            21,
        );
        let ConsumeOutcome::AmendedLate { amended_state } = out else {
            panic!("expected amend, got {out:?}");
        };
        assert_eq!(
            amended_state.first_receipt_ist_nanos,
            base + IST_UTC_OFFSET_NANOS
        );
        assert_eq!(
            amended_state.last_receipt_ist_nanos,
            base + 40 * S + IST_UTC_OFFSET_NANOS,
            "the late receipt must reach the re-emitted row"
        );
    }
    #[test]
    fn test_feed_strategy_default_is_refold_and_is_documented() {
        assert_eq!(FeedStrategy::default(), FeedStrategy::REFOLD);
        assert_eq!(FeedStrategy::DEFAULT.late_policy, LatePolicy::Refold);
        assert_eq!(FeedStrategy::DISCARD.late_policy, LatePolicy::Discard);
    }
}

// ---------------------------------------------------------------------------
// Item 6 (operator 2026-08-19) — 09:15 first-bucket open / high / low
// ---------------------------------------------------------------------------

#[cfg(test)]
mod first_bucket_ohlc_tests {
    use super::tests::{DAY, OPEN, tick_at};
    use super::*;

    /// 2026-10-09: the multi-timeframe fold now calls this to find the bucket
    /// that holds 09:15 on every timeframe, so pin it directly: exactly one
    /// bucket per timeframe per day answers yes, and it is the one holding
    /// 09:15, whatever the grid anchor puts its start at.
    #[test]
    fn test_is_days_first_session_bucket_is_exactly_the_bucket_holding_0915() {
        assert_eq!(OPEN, DAY + 33_300);
        for tf in TfIndex::ALL {
            let holding = tf.bucket_start(OPEN);
            assert!(is_days_first_session_bucket(tf, holding), "{tf:?}");
            let after = tf.bucket_start(holding + tf.seconds_per_bucket());
            assert!(!is_days_first_session_bucket(tf, after), "{tf:?} next");
            if holding >= DAY + tf.seconds_per_bucket() {
                let before = holding - tf.seconds_per_bucket();
                assert!(!is_days_first_session_bucket(tf, before), "{tf:?} prev");
            }
            // The next day's 09:15 bucket answers yes too: the test is per day.
            let next_day = tf.bucket_start(OPEN + 86_400);
            assert!(is_days_first_session_bucket(tf, next_day), "{tf:?} day 2");
        }
    }

    /// Builds a tick carrying exchange-published session fields.
    fn tick_with_day(
        ts: u32,
        price: f32,
        day_open: f32,
        day_high: f32,
        day_low: f32,
    ) -> ParsedTick {
        ParsedTick {
            day_open,
            day_high,
            day_low,
            ..tick_at(ts, price, 0)
        }
    }

    fn fold(cell: &mut AggregatorCell, tick: &ParsedTick) -> ConsumeOutcome {
        let prices = TickPrices::from_tick(tick);
        cell.consume_tick_with_prices(TfIndex::M1, tick, prices, 0, FeedStrategy::DEFAULT, 0)
    }

    fn m1(cell: &AggregatorCell) -> LiveCandleState {
        cell.snapshot(TfIndex::M1)
    }

    /// The invariant this whole item exists for.
    fn assert_ohlc_valid(s: &LiveCandleState, label: &str) {
        assert!(
            s.low <= s.open,
            "{label}: open {} is BELOW low {} — invalid candle",
            s.open,
            s.low
        );
        assert!(
            s.open <= s.high,
            "{label}: open {} is ABOVE high {} — invalid candle",
            s.open,
            s.high
        );
        assert!(
            s.low <= s.close && s.close <= s.high,
            "{label}: close outside range"
        );
        assert!(s.low <= s.high, "{label}: low above high");
    }

    /// THE BUG. Gap-up: official open 100, first trade 105. Before this item
    /// the bar published `open=100, high=105, low=105` — open below its low.
    #[test]
    fn first_bucket_open_below_ltp_still_yields_valid_ohlc() {
        let mut cell = AggregatorCell::empty();
        fold(&mut cell, &tick_with_day(OPEN, 105.0, 100.0, 0.0, 0.0));
        let s = m1(&cell);
        assert_eq!(
            s.open, 100.0,
            "official open must be preserved, not clamped away"
        );
        assert_ohlc_valid(&s, "gap-up");
        assert_eq!(
            s.low, 100.0,
            "range must widen DOWN to contain the official open"
        );
        assert_eq!(s.high, 105.0);
    }

    /// Gap-down mirror: official open 105, first trade 100.
    #[test]
    fn first_bucket_open_above_ltp_still_yields_valid_ohlc() {
        let mut cell = AggregatorCell::empty();
        fold(&mut cell, &tick_with_day(OPEN, 100.0, 105.0, 0.0, 0.0));
        let s = m1(&cell);
        assert_eq!(s.open, 105.0);
        assert_ohlc_valid(&s, "gap-down");
        assert_eq!(
            s.high, 105.0,
            "range must widen UP to contain the official open"
        );
        assert_eq!(s.low, 100.0);
    }

    /// The second, more dangerous stamp site: `day_open` arrives AFTER the
    /// bucket has already folded ticks, so the range can be far from it.
    #[test]
    fn late_day_open_into_folded_bucket_keeps_ohlc_valid() {
        let mut cell = AggregatorCell::empty();
        // Bucket opens with NO day_open, then folds a long way from it.
        fold(&mut cell, &tick_with_day(OPEN, 200.0, 0.0, 0.0, 0.0));
        fold(&mut cell, &tick_with_day(OPEN + 5, 210.0, 0.0, 0.0, 0.0));
        // Now the official open finally arrives, far below the folded range.
        fold(&mut cell, &tick_with_day(OPEN + 10, 208.0, 150.0, 0.0, 0.0));
        let s = m1(&cell);
        assert_eq!(s.open, 150.0, "late official open must still be adopted");
        assert_ohlc_valid(&s, "late day_open");
        assert_eq!(s.low, 150.0, "range must widen to contain the late open");
    }

    /// Operator idea #2: the first bucket adopts the exchange's true extremes,
    /// which include trades our sampled feed never saw.
    #[test]
    fn first_bucket_adopts_exchange_day_high_and_day_low() {
        let mut cell = AggregatorCell::empty();
        // We only ever OBSERVE 100..101, but the exchange saw 98..107.
        fold(&mut cell, &tick_with_day(OPEN, 100.0, 100.0, 107.0, 98.0));
        fold(
            &mut cell,
            &tick_with_day(OPEN + 30, 101.0, 100.0, 107.0, 98.0),
        );
        let s = m1(&cell);
        assert_eq!(s.high, 107.0, "exchange day_high must be adopted");
        assert_eq!(s.low, 98.0, "exchange day_low must be adopted");
        assert_eq!(s.close, 101.0, "close still tracks the LTP");
        assert_ohlc_valid(&s, "day extremes");
    }

    /// Ticker mode carries NO day fields — `0.0` is the documented ABSENT
    /// sentinel. Adopting it would drag a low to zero.
    #[test]
    fn zero_day_high_low_sentinel_is_never_adopted() {
        let mut cell = AggregatorCell::empty();
        fold(&mut cell, &tick_with_day(OPEN, 100.0, 0.0, 0.0, 0.0));
        let s = m1(&cell);
        assert_eq!(s.low, 100.0, "sentinel 0.0 must NEVER become a price");
        assert_eq!(s.high, 100.0);
        assert_ohlc_valid(&s, "ticker-mode sentinel");
    }

    /// NaN AND +infinity. `> 0.0` alone rejects NaN but ACCEPTS +inf, which
    /// would pin `high` at infinity permanently.
    #[test]
    fn non_finite_day_high_low_is_never_adopted() {
        for (dh, dl, label) in [
            (f32::NAN, f32::NAN, "NaN"),
            (f32::INFINITY, f32::NEG_INFINITY, "infinity"),
            (f32::INFINITY, 0.0, "+inf high only"),
        ] {
            let mut cell = AggregatorCell::empty();
            fold(&mut cell, &tick_with_day(OPEN, 100.0, 0.0, dh, dl));
            let s = m1(&cell);
            assert!(s.high.is_finite(), "{label}: high went non-finite");
            assert!(s.low.is_finite(), "{label}: low went non-finite");
            assert_eq!(s.high, 100.0, "{label}: high must stay at the observed LTP");
            assert_eq!(s.low, 100.0, "{label}: low must stay at the observed LTP");
            assert_ohlc_valid(&s, label);
        }
    }

    /// THE SCOPE GUARANTEE. `day_high`/`day_low` are RUNNING SESSION extremes;
    /// applying them to a later bucket would smear the whole day's range
    /// across every bar. The operator's scope is the 09:15 bucket alone.
    #[test]
    fn second_bucket_ignores_running_day_extremes() {
        let mut cell = AggregatorCell::empty();
        fold(&mut cell, &tick_with_day(OPEN, 100.0, 100.0, 100.0, 100.0));
        // Roll into 09:16. The session has since ranged 90..150, but this
        // bucket only traded at 120.
        let out = fold(
            &mut cell,
            &tick_with_day(OPEN + 60, 120.0, 100.0, 150.0, 90.0),
        );
        assert!(
            matches!(out, ConsumeOutcome::Sealed { .. }),
            "should have sealed 09:15"
        );
        let s = m1(&cell);
        assert_eq!(
            s.high, 120.0,
            "second bucket must NOT adopt the session high"
        );
        assert_eq!(s.low, 120.0, "second bucket must NOT adopt the session low");
        assert_ohlc_valid(&s, "second bucket");
    }

    /// Monotone widening: an exchange value BELOW our observed high can never
    /// shrink the range, and one ABOVE our observed low can never raise it.
    #[test]
    fn widening_never_narrows_an_observed_range() {
        let mut cell = AggregatorCell::empty();
        fold(&mut cell, &tick_with_day(OPEN, 100.0, 0.0, 0.0, 0.0));
        fold(&mut cell, &tick_with_day(OPEN + 10, 130.0, 0.0, 0.0, 0.0));
        fold(&mut cell, &tick_with_day(OPEN + 20, 90.0, 0.0, 0.0, 0.0));
        // Exchange reports a NARROWER range than we observed (stale field).
        fold(
            &mut cell,
            &tick_with_day(OPEN + 30, 110.0, 0.0, 120.0, 95.0),
        );
        let s = m1(&cell);
        assert_eq!(s.high, 130.0, "observed high must survive a lower day_high");
        assert_eq!(s.low, 90.0, "observed low must survive a higher day_low");
        assert_ohlc_valid(&s, "monotone widening");
    }

    /// The invariant must hold for EVERY bar of a folded session, not just the
    /// first — including the sealed ones.
    #[test]
    fn ohlc_invariant_holds_across_a_folded_session() {
        let mut cell = AggregatorCell::empty();
        let mut sealed = Vec::new();
        // 30 minutes, prices sweeping up and down, day extremes always present.
        for i in 0..1_800_u32 {
            let price = 100.0 + ((i % 97) as f32) * 0.35 - ((i % 53) as f32) * 0.4;
            let t = tick_with_day(OPEN + i, price, 100.0, 140.0, 70.0);
            if let ConsumeOutcome::Sealed { sealed_state } = fold(&mut cell, &t) {
                sealed.push(sealed_state);
            }
        }
        assert!(
            sealed.len() >= 25,
            "expected ~29 sealed bars, got {}",
            sealed.len()
        );
        for (n, s) in sealed.iter().enumerate() {
            assert_ohlc_valid(s, &format!("sealed bar {n}"));
        }
        assert_ohlc_valid(&m1(&cell), "still-open bar");
        // Only the FIRST sealed bar may carry the session extremes.
        assert_eq!(sealed[0].high, 140.0, "first bar adopts the session high");
        assert_eq!(sealed[0].low, 70.0, "first bar adopts the session low");
        for (n, s) in sealed.iter().enumerate().skip(1) {
            assert!(
                s.high < 140.0,
                "sealed bar {n} wrongly adopted the session high"
            );
            assert!(
                s.low > 70.0,
                "sealed bar {n} wrongly adopted the session low"
            );
        }
    }

    /// The derived first-bucket signal must reset across the day boundary,
    /// otherwise day 2's 09:15 bar silently loses the treatment.
    #[test]
    fn day_boundary_rearms_the_first_bucket_treatment() {
        let mut cell = AggregatorCell::empty();
        fold(&mut cell, &tick_with_day(OPEN, 100.0, 100.0, 110.0, 95.0));
        fold(
            &mut cell,
            &tick_with_day(OPEN + 60, 101.0, 100.0, 110.0, 95.0),
        );
        assert!(
            cell.force_seal(TfIndex::M1).is_some(),
            "day boundary seals the open bar"
        );

        // Day 2.
        let open2 = OPEN + 86_400;
        fold(&mut cell, &tick_with_day(open2, 200.0, 205.0, 215.0, 195.0));
        let s = m1(&cell);
        assert_eq!(s.open, 205.0, "day 2 must re-arm the official open");
        assert_eq!(
            s.high, 215.0,
            "day 2 first bucket must adopt day_high again"
        );
        assert_eq!(s.low, 195.0, "day 2 first bucket must adopt day_low again");
        assert_ohlc_valid(&s, "day 2 first bucket");
        let _ = DAY;
    }
}

// ---------------------------------------------------------------------------
// Session-extreme DELTA adoption (2026-08-25)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod session_extreme_delta_tests {
    use super::tests::{OPEN, tick_at};
    use super::*;

    /// Drives the cell exactly as the real fan-out does: observe the packet's
    /// session extremes ONCE, then fold it into one timeframe.
    fn feed(cell: &mut AggregatorCell, tf: TfIndex, tick: &ParsedTick, cum: u32) {
        let delta =
            cell.observe_session_extremes(tick, fold_clock_ist_secs(tick.exchange_timestamp));
        cell.consume_tick_with_extremes(
            tf,
            tick,
            TickPrices::from_tick(tick),
            0,
            FeedStrategy::DEFAULT,
            u64::from(cum),
            delta,
            None,
            fold_clock_ist_secs(tick.exchange_timestamp),
            false,
        );
    }

    /// Puts the cell past the day's FIRST bucket, so the level-based
    /// `adopt_exchange_day_extremes` path is no longer live and the delta path
    /// is the one under test. Returns the timestamp of the first tick of the
    /// second bucket.
    fn advance_past_first_bucket(cell: &mut AggregatorCell, day_high: f32, day_low: f32) -> u32 {
        let mut t = tick_at(OPEN, 100.0, 10);
        t.day_high = day_high;
        t.day_low = day_low;
        feed(cell, TfIndex::M1, &t, 10);

        let mut roll = tick_at(OPEN + 60, 100.0, 20);
        roll.day_high = day_high;
        roll.day_low = day_low;
        feed(cell, TfIndex::M1, &roll, 20);
        assert!(
            cell.last_sealed_snapshot(TfIndex::M1).is_some(),
            "fixture must be past the day's first bucket"
        );
        OPEN + 60
    }

    #[test]
    fn a_session_high_set_between_two_ticks_of_one_bucket_is_recovered() {
        // The whole point. Both observations sit inside the 09:16 bucket, so
        // the print that lifted the session high to 104.5 necessarily landed
        // inside it — even though our sampled LTPs never saw a price above
        // 101.0. This is the trade Dhan's conflation dropped on the floor.
        let mut cell = AggregatorCell::empty();
        let second = advance_past_first_bucket(&mut cell, 100.0, 100.0);

        let mut t = tick_at(second + 20, 101.0, 30);
        t.day_high = 104.5;
        t.day_low = 100.0;
        feed(&mut cell, TfIndex::M1, &t, 30);

        let s = cell.snapshot(TfIndex::M1);
        assert_eq!(
            s.high,
            f32_to_f64_clean(104.5),
            "the exchange's own session high must widen the bucket it printed in"
        );
        assert_eq!(s.close, f32_to_f64_clean(101.0), "close stays the real LTP");
        assert!(s.low <= s.high && s.close <= s.high, "range stays valid");
    }

    #[test]
    fn a_session_low_set_between_two_ticks_of_one_bucket_is_recovered() {
        let mut cell = AggregatorCell::empty();
        let second = advance_past_first_bucket(&mut cell, 100.0, 100.0);

        let mut t = tick_at(second + 20, 99.5, 30);
        t.day_high = 100.0;
        t.day_low = 95.25;
        feed(&mut cell, TfIndex::M1, &t, 30);

        let s = cell.snapshot(TfIndex::M1);
        assert_eq!(s.low, f32_to_f64_clean(95.25), "session low must widen it");
        assert!(s.low <= s.high, "range stays valid");
    }

    #[test]
    fn a_delta_whose_interval_straddles_a_bucket_boundary_is_dropped_not_guessed() {
        // THE SAFETY PROPERTY. The previous packet was in the 09:15 bucket and
        // this one opens 09:16, so the exchange could have printed the new high
        // on either side of the boundary. We do not know which bucket owns it,
        // so neither bucket gets it. Attributing it would be a fabricated bar.
        let mut cell = AggregatorCell::empty();

        let mut first = tick_at(OPEN, 100.0, 10);
        first.day_high = 100.0;
        first.day_low = 100.0;
        feed(&mut cell, TfIndex::M1, &first, 10);

        // Roll into the second bucket, carrying a RISEN session high.
        let mut roll = tick_at(OPEN + 60, 100.5, 20);
        roll.day_high = 108.0;
        roll.day_low = 100.0;
        feed(&mut cell, TfIndex::M1, &roll, 20);

        let opened = cell.snapshot(TfIndex::M1);
        assert_eq!(
            opened.high,
            f32_to_f64_clean(100.5),
            "the straddling delta must NOT widen the freshly opened bucket"
        );
        let sealed = cell
            .last_sealed_snapshot(TfIndex::M1)
            .expect("first bucket sealed");
        assert_eq!(
            sealed.high,
            f32_to_f64_clean(100.0),
            "nor may it retro-widen the bucket that just sealed"
        );
    }

    #[test]
    fn a_late_packet_between_two_in_bucket_packets_breaks_attribution_and_is_refused() {
        // THE TEST THAT PINS THE ATTRIBUTION CHECK. Everything else here is
        // satisfied structurally by the roll path never adopting; this is the
        // one shape that reaches the IN-BUCKET path with a predecessor that
        // was somewhere else, and it is reachable because the feed genuinely
        // delivers out of order.
        //
        // A: 09:16:10 opens the 09:16 bucket.
        // B: 09:15:55 arrives late and is discarded — but it is still the
        //    previous packet OBSERVED, and it sits in the 09:15 bucket.
        // C: 09:16:20 folds in-bucket carrying a risen session high.
        //
        // The interval B→C spans 09:15:55 → 09:16:20, so the print could have
        // landed in either minute. Attributing it to 09:16 would invent a high
        // for a minute that may never have traded there.
        let mut cell = AggregatorCell::empty();
        let first_bucket = advance_past_first_bucket(&mut cell, 100.0, 100.0);
        let second_bucket = first_bucket + 60;

        let mut a = tick_at(second_bucket + 10, 100.0, 30);
        a.day_high = 100.0;
        a.day_low = 100.0;
        feed(&mut cell, TfIndex::M1, &a, 30);

        let mut b = tick_at(second_bucket - 5, 100.0, 28);
        b.day_high = 100.0;
        b.day_low = 100.0;
        feed(&mut cell, TfIndex::M1, &b, 28);

        let mut c = tick_at(second_bucket + 20, 100.0, 35);
        c.day_high = 140.0;
        c.day_low = 100.0;
        feed(&mut cell, TfIndex::M1, &c, 35);

        assert_eq!(
            cell.snapshot(TfIndex::M1).high,
            f32_to_f64_clean(100.0),
            "a delta measured from a late packet in an earlier bucket must be refused"
        );
    }

    #[test]
    fn the_first_tick_of_a_bucket_never_carries_a_delta_even_mid_session() {
        // Same rule stated from the other side: `tick_count == 0` means the
        // previous packet was somewhere else, so nothing is attributable yet.
        let mut cell = AggregatorCell::empty();
        let second = advance_past_first_bucket(&mut cell, 100.0, 100.0);

        // Force a third bucket whose FIRST tick carries a risen high.
        let mut third = tick_at(second + 60, 100.0, 30);
        third.day_high = 130.0;
        third.day_low = 100.0;
        feed(&mut cell, TfIndex::M1, &third, 30);

        assert_eq!(
            cell.snapshot(TfIndex::M1).high,
            f32_to_f64_clean(100.0),
            "a bucket's first tick has no in-bucket predecessor to bound the interval"
        );
    }

    #[test]
    fn the_very_first_observation_of_the_day_establishes_a_baseline_and_widens_nothing() {
        // With no previous packet there is no interval, so there is no delta —
        // only a baseline. The day's first bucket still gets the LEVEL through
        // the pre-existing `adopt_exchange_day_extremes` path, which is correct
        // there and is deliberately left untouched.
        let mut cell = AggregatorCell::empty();
        let mut t = tick_at(OPEN, 100.0, 10);
        t.day_high = 250.0;
        t.day_low = 90.0;
        let d = cell.observe_session_extremes(&t, fold_clock_ist_secs(t.exchange_timestamp));
        assert!(d.is_empty(), "no previous packet means no delta");
    }

    #[test]
    fn a_stale_packet_cannot_lower_the_baseline_and_manufacture_a_false_rise() {
        // THE OUT-OF-ORDER ATTACK, and the reason the baseline is a high-water
        // mark. The feed delivers packets out of order — `LatePolicy::Refold`
        // exists for exactly that — and `observe_session_extremes` runs before
        // the fold knows a packet is late.
        //
        // If a fall re-baselined, this sequence would smear: a stale packet
        // carrying an OLD, lower session high drops the mark, and the next
        // fresh packet restores the level we already knew about as an apparent
        // RISE — attributing a print from minutes ago to whichever bucket
        // happens to be open now. Holding the mark makes that impossible.
        let mut cell = AggregatorCell::empty();
        let second = advance_past_first_bucket(&mut cell, 100.0, 100.0);

        // Fresh packet: the session high genuinely rises to 130.
        let mut fresh = tick_at(second + 10, 100.0, 25);
        fresh.day_high = 130.0;
        fresh.day_low = 100.0;
        let d =
            cell.observe_session_extremes(&fresh, fold_clock_ist_secs(fresh.exchange_timestamp));
        assert_eq!(d.new_high, Some(f32_to_f64_clean(130.0)), "a real rise");

        // A LATE packet from before that print, carrying the older high.
        let mut stale = tick_at(second + 3, 100.0, 22);
        stale.day_high = 100.0;
        stale.day_low = 100.0;
        let d =
            cell.observe_session_extremes(&stale, fold_clock_ist_secs(stale.exchange_timestamp));
        assert!(d.new_high.is_none(), "a fall is never a delta");

        // The next fresh packet re-states 130. It must NOT read as a rise.
        let mut echo = tick_at(second + 20, 100.0, 30);
        echo.day_high = 130.0;
        echo.day_low = 100.0;
        let d = cell.observe_session_extremes(&echo, fold_clock_ist_secs(echo.exchange_timestamp));
        assert!(
            d.new_high.is_none(),
            "restoring a level we already recorded is not a new print"
        );

        // A genuine rise ABOVE the mark still fires, so holding the mark costs
        // nothing real.
        let mut higher = tick_at(second + 30, 100.0, 35);
        higher.day_high = 131.0;
        higher.day_low = 100.0;
        let d =
            cell.observe_session_extremes(&higher, fold_clock_ist_secs(higher.exchange_timestamp));
        assert_eq!(
            d.new_high,
            Some(f32_to_f64_clean(131.0)),
            "a true new session high must still be recovered"
        );
    }

    #[test]
    fn absent_and_malformed_session_extremes_are_ignored_entirely() {
        // Ticker-mode packets carry no session extremes at all (the field
        // defaults to 0.0), and a malformed packet can decode to NaN. Neither
        // may move the baseline, or the next real value would read as a delta
        // against garbage.
        let mut cell = AggregatorCell::empty();
        let second = advance_past_first_bucket(&mut cell, 100.0, 100.0);

        for bad in [0.0_f32, f32::NAN, -1.0_f32] {
            let mut t = tick_at(second + 5, 100.0, 25);
            t.day_high = bad;
            t.day_low = bad;
            let d = cell.observe_session_extremes(&t, fold_clock_ist_secs(t.exchange_timestamp));
            assert!(
                d.is_empty(),
                "an unusable session extreme must produce no delta"
            );
        }

        // ...and the baseline survived, so a real rise still fires.
        let mut good = tick_at(second + 10, 100.0, 30);
        good.day_high = 101.0;
        good.day_low = 100.0;
        let d = cell.observe_session_extremes(&good, fold_clock_ist_secs(good.exchange_timestamp));
        assert_eq!(
            d.new_high,
            Some(f32_to_f64_clean(101.0)),
            "the pre-existing baseline must be intact"
        );
    }

    #[test]
    fn a_delta_already_covered_by_the_traded_price_is_a_no_op() {
        let mut cell = AggregatorCell::empty();
        let second = advance_past_first_bucket(&mut cell, 100.0, 100.0);

        let mut high_trade = tick_at(second + 5, 120.0, 25);
        high_trade.day_high = 120.0;
        high_trade.day_low = 100.0;
        feed(&mut cell, TfIndex::M1, &high_trade, 25);

        let mut echo = tick_at(second + 10, 110.0, 30);
        echo.day_high = 120.0;
        echo.day_low = 100.0;
        feed(&mut cell, TfIndex::M1, &echo, 30);

        assert_eq!(
            cell.snapshot(TfIndex::M1).high,
            f32_to_f64_clean(120.0),
            "no double counting; the LTP already reached the session high"
        );
    }

    #[test]
    fn the_day_boundary_drops_the_baseline_so_yesterday_cannot_suppress_today() {
        // Without this, an instrument that closed at 500 yesterday and trades
        // at 90 today would need to exceed 500 before ANY rise registered.
        let mut cell = AggregatorCell::empty();
        let mut yesterday = tick_at(OPEN, 500.0, 10);
        yesterday.day_high = 500.0;
        yesterday.day_low = 400.0;
        feed(&mut cell, TfIndex::M1, &yesterday, 10);

        for tf in TfIndex::ALL {
            let _ = cell.force_seal(tf);
        }

        let mut today = tick_at(OPEN + 86_400, 90.0, 5);
        today.day_high = 90.0;
        today.day_low = 90.0;
        let d =
            cell.observe_session_extremes(&today, fold_clock_ist_secs(today.exchange_timestamp));
        assert!(
            d.is_empty(),
            "the first packet of a new day is a baseline, not a fall"
        );

        let mut later = tick_at(OPEN + 86_400 + 10, 91.0, 8);
        later.day_high = 91.0;
        later.day_low = 90.0;
        let d =
            cell.observe_session_extremes(&later, fold_clock_ist_secs(later.exchange_timestamp));
        assert_eq!(
            d.new_high,
            Some(f32_to_f64_clean(91.0)),
            "today's rises must register against today's baseline"
        );
    }

    #[test]
    fn a_caller_that_never_observes_extremes_gets_exactly_the_old_behaviour() {
        // The contract is fail-CLOSED: `consume_tick` on its own must never
        // widen from a stale delta. Every pre-existing caller and test depends
        // on this.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;

        let mut first = tick_at(OPEN, 100.0, 10);
        first.day_high = 100.0;
        first.day_low = 100.0;
        cell.consume_tick(TfIndex::M1, &first, 0, strategy, 10);
        let mut roll = tick_at(OPEN + 60, 100.0, 20);
        roll.day_high = 100.0;
        roll.day_low = 100.0;
        cell.consume_tick(TfIndex::M1, &roll, 0, strategy, 20);

        let mut spike = tick_at(OPEN + 80, 101.0, 30);
        spike.day_high = 900.0;
        spike.day_low = 1.0;
        cell.consume_tick(TfIndex::M1, &spike, 0, strategy, 30);

        let s = cell.snapshot(TfIndex::M1);
        assert_eq!(s.high, f32_to_f64_clean(101.0), "no observe, no widening");
        assert_eq!(s.low, f32_to_f64_clean(100.0), "no observe, no widening");
    }

    #[test]
    fn every_timeframe_sees_the_same_delta_from_one_observation() {
        // `observe_session_extremes` runs ONCE per packet and all 24 folds read
        // it. If it were ever moved inside the fan-out loop it would compare a
        // packet against itself for 23 of them and the delta would vanish.
        let mut cell = AggregatorCell::empty();
        let strategy = FeedStrategy::DEFAULT;

        for (ts, cum) in [(OPEN, 10_u32), (OPEN + 60, 20)] {
            let mut t = tick_at(ts, 100.0, cum);
            t.day_high = 100.0;
            t.day_low = 100.0;
            let delta =
                cell.observe_session_extremes(&t, fold_clock_ist_secs(t.exchange_timestamp));
            let prices = TickPrices::from_tick(&t);
            for tf in TfIndex::ALL {
                cell.consume_tick_with_extremes(
                    tf,
                    &t,
                    prices,
                    0,
                    strategy,
                    u64::from(cum),
                    delta,
                    None,
                    fold_clock_ist_secs(t.exchange_timestamp),
                    false,
                );
            }
        }

        let mut spike = tick_at(OPEN + 80, 100.0, 30);
        spike.day_high = 107.0;
        spike.day_low = 100.0;
        let delta =
            cell.observe_session_extremes(&spike, fold_clock_ist_secs(spike.exchange_timestamp));
        let prices = TickPrices::from_tick(&spike);
        for tf in TfIndex::ALL {
            cell.consume_tick_with_extremes(
                tf,
                &spike,
                prices,
                0,
                strategy,
                30,
                delta,
                None,
                fold_clock_ist_secs(spike.exchange_timestamp),
                false,
            );
        }

        // M1 and M3 both have a prior in-bucket tick, so both recover it.
        for tf in [TfIndex::M1, TfIndex::M3] {
            assert_eq!(
                cell.snapshot(tf).high,
                f32_to_f64_clean(107.0),
                "{tf:?} must recover the session high from the single observation"
            );
        }
    }
    /// A session LOW that RISES is impossible on a real tape, and the mark
    /// must refuse it — the mirror of the session-high case beside it.
    ///
    /// An exchange session low is monotone downward by definition, so a packet
    /// reporting a HIGHER low than one already seen is evidence of a stale or
    /// corrupt frame, never of the market. The mark therefore holds and the
    /// regression is counted (`session_extreme_regressed_low`).
    ///
    /// This is tested because its SIBLING was and it was not. The
    /// `session_extreme_regressed_high` arm ten lines above is exercised by
    /// the out-of-order tests; the low arm was reached by nothing — the "one
    /// row, two structures, only one tested" shape. A low mark that silently
    /// followed a stale packet upward would let the next genuine print restore
    /// a level already known as an apparent NEW low, attributing a print from
    /// minutes ago to whichever bucket happens to be open now.
    #[test]
    fn a_session_low_that_rises_is_refused_and_the_mark_holds() {
        let mut cell = AggregatorCell::empty();
        let second = advance_past_first_bucket(&mut cell, 200.0, 100.0);

        // Establish the mark: the session low genuinely falls to 90.
        let mut fresh = tick_at(second + 10, 100.0, 25);
        fresh.day_low = 90.0;
        let established =
            cell.observe_session_extremes(&fresh, fold_clock_ist_secs(fresh.exchange_timestamp));
        assert_eq!(
            established.new_low,
            Some(90.0),
            "a genuine fall must be reported"
        );

        // A stale packet claims the session low ROSE to 95.
        let mut regressed = tick_at(second + 20, 100.0, 30);
        regressed.day_low = 95.0;
        let d = cell.observe_session_extremes(
            &regressed,
            fold_clock_ist_secs(regressed.exchange_timestamp),
        );
        assert!(
            d.new_low.is_none(),
            "a RISING session low is not a new low and must report nothing"
        );

        // Proof the mark is still 90 and not 95: a print at 92 is BELOW the
        // regressed value and ABOVE the true mark. If the mark had followed
        // the stale packet up, this would read as a new low.
        let mut probe = tick_at(second + 30, 100.0, 35);
        probe.day_low = 92.0;
        let d92 =
            cell.observe_session_extremes(&probe, fold_clock_ist_secs(probe.exchange_timestamp));
        assert!(
            d92.new_low.is_none(),
            "92 is above the true mark of 90 — reporting it as a new low would \
             mean the stale packet moved the mark"
        );

        // And a genuine new low still works.
        let mut lower = tick_at(second + 40, 100.0, 40);
        lower.day_low = 88.0;
        let d88 =
            cell.observe_session_extremes(&lower, fold_clock_ist_secs(lower.exchange_timestamp));
        assert_eq!(
            d88.new_low,
            Some(88.0),
            "the mark must still track genuine falls"
        );
    }
}

// ---------------------------------------------------------------------------
// Permutation-sweep regressions (2026-08-25)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod permutation_regression_tests {
    use super::tests::{DAY, OPEN, tick_at};
    use super::*;

    fn strategy() -> FeedStrategy {
        FeedStrategy::DEFAULT
    }

    #[test]
    fn a_mid_session_first_bucket_must_not_adopt_the_whole_running_session_range() {
        // Row #2 of the sweep. "The day's first bucket" was derived as
        // "nothing has sealed yet", which is ALSO true for an instrument first
        // seen at 11:00 — a contract attached after the open, or a process
        // restart. That bar adopted the entire session's high and low, so a
        // single tick at 100 published `high 180 / low 60`: a bar whose range
        // is 120 points wide from one observed price.
        let mut cell = AggregatorCell::empty();
        let mid_session = OPEN + 105 * 60; // 11:00 IST

        let mut t = tick_at(mid_session, 100.0, 10);
        t.day_high = 180.0;
        t.day_low = 60.0;
        t.day_open = 95.0;
        cell.consume_tick(TfIndex::M1, &t, 0, strategy(), 10);

        let s = cell.snapshot(TfIndex::M1);
        assert_eq!(
            s.high,
            f32_to_f64_clean(100.0),
            "high must be the observed price, not the session high"
        );
        assert_eq!(
            s.low,
            f32_to_f64_clean(100.0),
            "low must be the observed price, not the session low"
        );
        assert_eq!(
            s.open,
            f32_to_f64_clean(100.0),
            "a mid-session bar must not open at the 09:15 price"
        );
    }

    #[test]
    fn the_days_real_first_bucket_still_adopts_everything_it_should() {
        // The other half — the fix must NARROW the predicate, not disable it.
        let mut cell = AggregatorCell::empty();
        let mut t = tick_at(OPEN, 100.0, 10);
        t.day_high = 104.0;
        t.day_low = 96.0;
        t.day_open = 98.0;
        cell.consume_tick(TfIndex::M1, &t, 0, strategy(), 10);

        let s = cell.snapshot(TfIndex::M1);
        assert_eq!(
            s.open,
            f32_to_f64_clean(98.0),
            "the day's first bar opens at the official open"
        );
        assert_eq!(
            s.high,
            f32_to_f64_clean(104.0),
            "and adopts the session high"
        );
        assert_eq!(s.low, f32_to_f64_clean(96.0), "and the session low");
    }

    #[test]
    fn a_bucket_opened_after_an_intraday_catch_up_seal_must_not_use_the_session_open() {
        // Row #1, the sweep's worst finding. `catch_up_seal` clears the slot
        // but deliberately does not re-arm day-open — and only the ROLL path
        // disarmed. So a thin instrument whose first tick lacked `day_open`
        // could open an 11:00 bucket at the 09:15 official price and widen
        // that bar's `low` down to it: a fabricated open AND low on a
        // mid-session candle, which then reads as a legitimate gap-open.
        let mut cell = AggregatorCell::empty();

        // Day's first bucket, no session open published yet.
        let first = tick_at(OPEN, 100.0, 10);
        assert_eq!(first.day_open, 0.0, "fixture models the unpopulated case");
        cell.consume_tick(TfIndex::M1, &first, 0, strategy(), 10);
        assert!(
            cell.catch_up_seal(TfIndex::M1, OPEN + 600).is_some(),
            "fixture must drain the slot"
        );

        // Much later, the official open finally arrives on a packet.
        let mid_session = OPEN + 105 * 60;
        let mut later = tick_at(mid_session, 120.0, 40);
        later.day_open = 95.0;
        cell.consume_tick(TfIndex::M1, &later, 0, strategy(), 40);

        let s = cell.snapshot(TfIndex::M1);
        assert_eq!(
            s.open,
            f32_to_f64_clean(120.0),
            "an 11:00 bar must open at its own first traded price"
        );
        assert_eq!(
            s.low,
            f32_to_f64_clean(120.0),
            "and must not be widened down to the 09:15 price"
        );
    }

    #[test]
    fn an_absurd_but_finite_session_extreme_is_refused_everywhere_the_ltp_would_be() {
        // Rows #4-#6. `tick_price_is_sane` has bounded the LTP by
        // MAX_PLAUSIBLE_LTP since 2026-08-15; the day fields come off the wire
        // the same way and were never bounded. One mangled frame reached a
        // bar's `high`, `open`, `session_open` and `prev_day_close`.
        for absurd in [f32::MAX, 1e30, MAX_PLAUSIBLE_LTP * 1.5] {
            let mut cell = AggregatorCell::empty();
            let mut t = tick_at(OPEN, 100.0, 10);
            t.day_high = absurd;
            t.day_open = absurd;
            t.day_close = absurd;
            cell.consume_tick(TfIndex::M1, &t, 0, strategy(), 10);

            let s = cell.snapshot(TfIndex::M1);
            assert_eq!(
                s.high,
                f32_to_f64_clean(100.0),
                "{absurd} must never become a bar high"
            );
            assert_eq!(
                s.open,
                f32_to_f64_clean(100.0),
                "{absurd} must never become a bar open"
            );
            assert_eq!(
                s.session_open, 0.0,
                "{absurd} must never become the session open"
            );
            assert_eq!(
                s.prev_day_close, 0.0,
                "{absurd} must never become the previous close"
            );
        }
    }

    #[test]
    fn a_subnormal_session_low_cannot_zero_a_bars_low() {
        // Row #11. A positive subnormal passes every finiteness and sign test,
        // but `f32_to_f64_clean` round-trips through a fixed decimal buffer
        // that a subnormal overruns, so it parses back as 0.0 -- which then
        // wins the `<` comparison and sets the bar's low to zero.
        let mut cell = AggregatorCell::empty();
        let mut t = tick_at(OPEN, 100.0, 10);
        t.day_low = f32::MIN_POSITIVE / 2.0;
        assert!(
            t.day_low > 0.0 && t.day_low.is_finite(),
            "fixture is positive and finite"
        );
        cell.consume_tick(TfIndex::M1, &t, 0, strategy(), 10);

        assert_eq!(
            cell.snapshot(TfIndex::M1).low,
            f32_to_f64_clean(100.0),
            "a subnormal must never reach a bar's low"
        );
    }

    #[test]
    fn a_packet_carrying_no_session_extremes_must_not_narrow_the_delta_interval() {
        // Rows #7-#8, and the one defect in the delta mechanism itself. A
        // Ticker packet -- or a Quote whose day fields decoded 0.0/NaN --
        // reports nothing about the session extremes, yet it was advancing the
        // interval's left endpoint. The next rise was then attributed on
        // evidence that did not exist.
        let mut cell = AggregatorCell::empty();

        // 09:15 bucket: a real Quote establishes the mark.
        let mut a = tick_at(OPEN, 100.0, 10);
        a.day_high = 100.0;
        a.day_low = 100.0;
        let d = cell.observe_session_extremes(&a, fold_clock_ist_secs(a.exchange_timestamp));
        cell.consume_tick_with_extremes(
            TfIndex::M1,
            &a,
            TickPrices::from_tick(&a),
            0,
            strategy(),
            10,
            d,
            None,
            fold_clock_ist_secs(a.exchange_timestamp),
            false,
        );

        // 09:16 bucket: a Ticker packet -- no day fields at all.
        let silent = tick_at(OPEN + 70, 100.0, 20);
        assert_eq!(silent.day_high, 0.0, "fixture models a Ticker packet");
        let d =
            cell.observe_session_extremes(&silent, fold_clock_ist_secs(silent.exchange_timestamp));
        cell.consume_tick_with_extremes(
            TfIndex::M1,
            &silent,
            TickPrices::from_tick(&silent),
            0,
            strategy(),
            20,
            d,
            None,
            fold_clock_ist_secs(silent.exchange_timestamp),
            false,
        );

        // 09:16 again: a Quote with a risen high. The rise could have printed
        // any time since the LAST PACKET THAT REPORTED AN EXTREME -- which was
        // in the 09:15 bucket -- so it straddles and must be refused.
        let mut c = tick_at(OPEN + 80, 100.0, 30);
        c.day_high = 105.0;
        c.day_low = 100.0;
        let d = cell.observe_session_extremes(&c, fold_clock_ist_secs(c.exchange_timestamp));
        cell.consume_tick_with_extremes(
            TfIndex::M1,
            &c,
            TickPrices::from_tick(&c),
            0,
            strategy(),
            30,
            d,
            None,
            fold_clock_ist_secs(c.exchange_timestamp),
            false,
        );

        assert_eq!(
            cell.snapshot(TfIndex::M1).high,
            f32_to_f64_clean(100.0),
            "a silent packet must not license attribution it cannot support"
        );
        let _ = DAY;
    }
}

// ---------------------------------------------------------------------------
// Open-bucket ordering (2026-08-25)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod open_bucket_ordering_tests {
    use super::tests::{OPEN, tick_at};
    use super::*;

    /// Feeds a tick straight into one timeframe, as a caller with no session
    /// extremes to report would.
    fn fold(cell: &mut AggregatorCell, tf: TfIndex, tick: &ParsedTick, cum: u64) {
        cell.consume_tick(tf, tick, 0, FeedStrategy::DEFAULT, cum);
    }

    #[test]
    fn an_out_of_order_packet_inside_an_open_bucket_cannot_rewrite_the_close() {
        // `fold_late_hlc` — the SEALED-bucket path — has always refused to let
        // an earlier packet clobber a later close. The OPEN-bucket path did
        // not, so a reordered packet arriving before its bucket sealed
        // overwrote `close` with a stale price and moved `close_ts` backwards.
        let mut cell = AggregatorCell::empty();

        fold(&mut cell, TfIndex::M1, &tick_at(OPEN + 10, 100.0, 10), 10);
        fold(&mut cell, TfIndex::M1, &tick_at(OPEN + 40, 110.0, 30), 30);
        // Reordered: an EARLIER tick arrives after the later one.
        fold(&mut cell, TfIndex::M1, &tick_at(OPEN + 20, 101.0, 15), 15);

        let s = cell.snapshot(TfIndex::M1);
        assert_eq!(
            s.close,
            f32_to_f64_clean(110.0),
            "the close must be the LATEST traded price, not the last packet to arrive"
        );
        assert_eq!(
            s.close_ts_ist_secs,
            OPEN + 40,
            "and its timestamp must never move backwards"
        );
        assert_eq!(
            s.high,
            f32_to_f64_clean(110.0),
            "the stale packet's price still counts toward the range"
        );
    }

    #[test]
    fn the_hour_bars_close_survives_reordering_across_the_whole_bucket() {
        // The same defect, at the widest scale the fold still carries. A
        // 1-minute bucket gives a reordered packet a 60-second window to do
        // damage; the 60-minute bucket gives it a full hour, so ANY reordered
        // packet could rewrite the hour's close.
        //
        // Until the 2026-09-19 nine-frame collapse this test ran on `D1` and
        // spanned five hours — the daily frame was then the longest. `M60` is
        // the longest now, so the ticks are re-anchored INSIDE one 09:00–10:00
        // bucket; the property under test is unchanged.
        let mut cell = AggregatorCell::empty();

        fold(&mut cell, TfIndex::M60, &tick_at(OPEN, 100.0, 10), 10);
        fold(
            &mut cell,
            TfIndex::M60,
            &tick_at(OPEN + 40 * 60, 250.0, 900),
            900,
        );
        // Twenty minutes stale, arriving last.
        fold(
            &mut cell,
            TfIndex::M60,
            &tick_at(OPEN + 20 * 60, 180.0, 700),
            700,
        );

        let s = cell.snapshot(TfIndex::M60);
        assert_eq!(
            s.close,
            f32_to_f64_clean(250.0),
            "the hour's close must be the last TRADE, not the last delivery"
        );
    }

    #[test]
    fn a_stale_packet_cannot_shrink_a_bars_volume() {
        // Exchange cumulative volume only rises, so a bar's traded volume is
        // monotone. `saturating_sub` bounded the arithmetic but still let a
        // stale packet overwrite the bar with a SMALLER figure than one we had
        // already observed.
        let mut cell = AggregatorCell::empty();

        fold(&mut cell, TfIndex::M1, &tick_at(OPEN + 10, 100.0, 10), 10);
        fold(&mut cell, TfIndex::M1, &tick_at(OPEN + 40, 110.0, 90), 90);
        assert_eq!(cell.snapshot(TfIndex::M1).volume, 90, "fixture baseline");

        fold(&mut cell, TfIndex::M1, &tick_at(OPEN + 20, 101.0, 40), 40);
        assert_eq!(
            cell.snapshot(TfIndex::M1).volume,
            90,
            "a stale cumulative must never reduce volume already observed"
        );
    }

    #[test]
    fn an_in_order_packet_still_advances_everything_it_should() {
        // The positive control: the guard must NARROW behaviour, not freeze it.
        let mut cell = AggregatorCell::empty();

        fold(&mut cell, TfIndex::M1, &tick_at(OPEN + 10, 100.0, 10), 10);
        let mut later = tick_at(OPEN + 40, 110.0, 90);
        later.open_interest = 4_242;
        fold(&mut cell, TfIndex::M1, &later, 90);

        let s = cell.snapshot(TfIndex::M1);
        assert_eq!(s.close, f32_to_f64_clean(110.0), "close advances");
        assert_eq!(s.close_ts_ist_secs, OPEN + 40, "close timestamp advances");
        assert_eq!(s.volume, 90, "volume advances");
        assert_eq!(s.oi, 4_242, "open interest advances");
        assert_eq!(s.tick_count, 2, "both ticks counted");
    }

    #[test]
    fn two_packets_sharing_one_second_keep_last_write_wins() {
        // LTT is whole seconds and many packets share one. `>=` preserves the
        // pre-existing behaviour inside a second; `>` would have silently
        // frozen the close at the first packet of every second.
        let mut cell = AggregatorCell::empty();

        fold(&mut cell, TfIndex::M1, &tick_at(OPEN + 10, 100.0, 10), 10);
        fold(&mut cell, TfIndex::M1, &tick_at(OPEN + 10, 103.0, 20), 20);

        assert_eq!(
            cell.snapshot(TfIndex::M1).close,
            f32_to_f64_clean(103.0),
            "within one second the later-arriving packet is the close"
        );
    }

    #[test]
    fn a_self_contradictory_session_range_is_counted_rather_than_ignored() {
        // A packet whose session high sits BELOW its own session low is
        // internally impossible: it must be counted AND rejected before
        // advancing `last_observed_ts` or poisoning the monotone marks / open bar.
        let mut cell = AggregatorCell::empty();

        let mut inverted = tick_at(OPEN + 10, 100.0, 10);
        inverted.day_high = 50.0;
        inverted.day_low = 150.0;
        let delta = cell
            .observe_session_extremes(&inverted, fold_clock_ist_secs(inverted.exchange_timestamp));
        assert!(
            delta.is_empty(),
            "an inverted pair must never produce a widening"
        );
        assert_eq!(
            cell.last_observed_ts, 0,
            "inverted frame must not advance last_observed_ts"
        );
        assert_eq!(
            cell.last_seen_day_high, 0.0,
            "inverted frame must not poison last_seen_day_high"
        );
        assert_eq!(
            cell.last_seen_day_low, 0.0,
            "inverted frame must not poison last_seen_day_low"
        );

        // Opening bucket adoption must also ignore an inverted day_high < day_low pair.
        let _ = cell.consume_tick(TfIndex::M1, &inverted, 0, FeedStrategy::DEFAULT, 10);
        let snap = cell.snapshot(TfIndex::M1);
        assert_eq!(snap.high, f32_to_f64_clean(100.0));
        assert_eq!(snap.low, f32_to_f64_clean(100.0));

        // Subsequent valid frame must seed marks cleanly without bogus delta from corrupt frame.
        let mut valid = tick_at(OPEN + 20, 102.0, 20);
        valid.day_high = 105.0;
        valid.day_low = 98.0;
        let delta_seed =
            cell.observe_session_extremes(&valid, fold_clock_ist_secs(valid.exchange_timestamp));
        assert!(
            delta_seed.is_empty(),
            "first valid observation after an inverted frame seeds marks with no spurious delta"
        );
        assert_eq!(cell.last_seen_day_high, 105.0);
        assert_eq!(cell.last_seen_day_low, 98.0);
        assert_eq!(
            cell.last_observed_ts,
            fold_clock_ist_secs(valid.exchange_timestamp)
        );
    }
    // ------------------------------------------------------------------
    // Item 25 (2026-08-26): the percentage columns are stamped at EVERY
    // emission site.
    //
    // Before this, all three shipped as `0.0` on every candle ever written:
    // 17,409,304 bars across six frames on the live box, none with a value.
    // The plumbing and the columns were both fine — only the arithmetic was
    // missing, which is why nothing ever failed.
    // ------------------------------------------------------------------

    /// A tick carrying the exchange's own day open and previous close.
    fn tick_with_baselines(ts: u32, price: f32, cum_volume: u32) -> ParsedTick {
        ParsedTick {
            day_open: 24_341.95,
            day_close: 24_334.55,
            ..tick_at(ts, price, cum_volume)
        }
    }

    #[test]
    fn seal_site_1_an_intraday_crossing_carries_the_percentages() {
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_with_baselines(OPEN, 24_341.95, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        let out = cell.consume_tick(
            TfIndex::M1,
            &tick_with_baselines(OPEN + 60, 24_273.15, 20),
            10,
            FeedStrategy::DEFAULT,
            20,
        );
        let ConsumeOutcome::Sealed { sealed_state } = out else {
            panic!("expected a seal, got {out:?}");
        };
        assert!(
            sealed_state.open_gap_pct != 0.0,
            "the overnight gap was not stamped at the intraday seal"
        );
        // Exact, not a tolerance: the column is rounded to 2 decimals at the
        // source (operator directive 2026-09-03), so the value a reader and
        // the vendor comparison see is exactly this. The unrounded arithmetic
        // is pinned separately by the live-NIFTY fixture in
        // `live_candle_state.rs`; these four tests pin that each seal SITE
        // stamps at all, which is what actually regressed in 2026-08-26.
        assert_eq!(
            sealed_state.open_gap_pct, 0.03,
            "gap pct was {}",
            sealed_state.open_gap_pct
        );
    }

    #[test]
    fn seal_site_2_force_seal_carries_the_percentages() {
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_with_baselines(OPEN, 24_341.95, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_with_baselines(OPEN + 30, 24_273.15, 20),
            10,
            FeedStrategy::DEFAULT,
            20,
        );
        let sealed = cell.force_seal(TfIndex::M1).expect("bucket drained");
        assert_eq!(
            sealed.open_pct, -0.28,
            "force_seal pre-open pct was {}",
            sealed.open_pct
        );
        assert_eq!(
            sealed.open_gap_pct, 0.03,
            "force_seal gap pct was {}",
            sealed.open_gap_pct
        );
    }

    #[test]
    fn seal_site_3_catch_up_seal_carries_the_percentages() {
        // This is the site that seals ILLIQUID instruments on time — the very
        // instruments whose percentages an operator is most likely to be
        // reading, because nothing else about them is moving.
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_with_baselines(OPEN + 5, 24_273.15, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        let sealed = cell
            .catch_up_seal(TfIndex::M1, OPEN + 60)
            .expect("bucket end reached");
        assert_eq!(
            sealed.open_pct, -0.28,
            "catch_up_seal pre-open pct was {}",
            sealed.open_pct
        );
    }

    #[test]
    fn seal_site_4_a_late_tick_that_moves_the_close_restamps_the_percentages() {
        // The site a careless fix misses. The bar was already sealed and
        // already stamped; a late tick then moves `close`, and the amended
        // state is what gets persisted. A percentage left over from the
        // original seal would sit in the same row as a close it does not
        // describe.
        let mut cell = AggregatorCell::empty();
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_with_baselines(OPEN, 24_341.95, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        let out = cell.consume_tick(
            TfIndex::M1,
            &tick_with_baselines(OPEN + 60, 24_341.95, 20),
            10,
            FeedStrategy::DEFAULT,
            20,
        );
        let ConsumeOutcome::Sealed { sealed_state } = out else {
            panic!("expected a seal, got {out:?}");
        };
        let pct_at_seal = sealed_state.open_pct;

        // A late tick for the FIRST bucket, later within it than its close,
        // so it genuinely rewrites the close.
        let late = cell.consume_tick(
            TfIndex::M1,
            &tick_with_baselines(OPEN + 30, 24_273.15, 21),
            20,
            FeedStrategy::DEFAULT,
            21,
        );
        let ConsumeOutcome::AmendedLate { amended_state } = late else {
            panic!("expected a late amend, got {late:?}");
        };
        assert!(
            (amended_state.close - 24_273.15).abs() < 0.01,
            "the late tick did not move the close: {}",
            amended_state.close
        );
        assert!(
            (amended_state.open_pct - pct_at_seal).abs() > 0.000_1,
            "the amended bar kept the percentage from before the amend \
             ({pct_at_seal}) — the row would persist a percentage that does \
             not describe its own close"
        );
        assert_eq!(
            amended_state.open_pct, -0.28,
            "amended pre-open pct was {}",
            amended_state.open_pct
        );
    }

    /// The durable half. Four emission sites exist today; a fifth added next
    /// month would silently ship zeros again, and every existing test would
    /// still pass — exactly how the original defect survived from the Wave-5
    /// seal-column work until 2026-08-26.
    ///
    /// This counts the sites in this file's own source and requires each to
    /// stamp. It cannot prove a future site stamps CORRECTLY, but it makes
    /// adding one without thinking about it fail the build.
    #[test]
    fn every_seal_emission_site_stamps_the_percentages() {
        // Scan the PRODUCTION half only. This test's own assertion messages
        // name the symbol, and counting those would make the guard pass or
        // fail on how it is worded rather than on what the code does.
        let whole = include_str!("aggregator_cell.rs");
        let prod = whole
            .split_once("\n#[cfg(test)]")
            .map_or(whole, |(before, _)| before);
        assert!(
            prod.len() < whole.len(),
            "the test-module split marker was not found — the guard would be \
             scanning its own source and is no longer trustworthy"
        );

        let stamps = prod.matches(".stamp_seal_percentages()").count();
        assert_eq!(
            stamps, 6,
            "expected exactly 6 stamp calls (one per emission site), found \
             {stamps}. If you ADDED an emission path, stamp it and raise this \
             number. If you REMOVED one, lower it. Do not delete this assertion."
        );

        let markers = prod.matches("SEAL SITE").count();
        assert_eq!(
            markers, 6,
            "each stamp call must carry its `SEAL SITE n of 6` marker so the \
             next reader can find all of them from any one of them"
        );

        // Every emission of a bar-carrying outcome must have a stamp close
        // above it. Crude by choice: a precise check would need a parser, and
        // a parser is a thing that can itself be wrong in a way nobody
        // notices for months — which is exactly how this defect survived.
        for outcome in ["ConsumeOutcome::Sealed {", "ConsumeOutcome::AmendedLate {"] {
            let mut from = 0usize;
            let mut emissions = 0usize;
            while let Some(rel) = prod[from..].find(outcome) {
                let at = from + rel;
                let window = &prod[at.saturating_sub(700)..at];
                if window.contains("return ") || window.contains("= ") {
                    assert!(
                        window.contains(".stamp_seal_percentages()"),
                        "an emission of `{outcome}` at byte {at} has no stamp \
                         within the preceding 700 bytes — that bar would ship \
                         three zeros"
                    );
                    emissions += 1;
                }
                from = at + outcome.len();
            }
            assert!(
                emissions >= 1,
                "found no emission of `{outcome}` in the production half — the \
                 guard is scanning the wrong text"
            );
        }
    }

    /// `Default` must agree with `empty()`, because it is the only
    /// constructor a caller reaches without naming one.
    ///
    /// Not a formality. `AggregatorCell` carries three pieces of state whose
    /// zero value is load-bearing — the unattributed carry, its signed
    /// counterpart, and the per-frame `chain_broken` flag. A `Default` that
    /// ever drifted from `empty()` would hand out a cell that believes it owes
    /// units to a bar that does not exist, or that its right-endpoint chain
    /// was broken by a counter restart that never happened. Both are silent:
    /// the cell folds, publishes, and is simply wrong.
    #[test]
    fn default_and_empty_must_construct_the_same_cell() {
        let mut from_default = AggregatorCell::default();
        let mut from_empty = AggregatorCell::empty();

        // Observable equivalence rather than field equality: the fields are
        // private and two cells that behave identically through the public
        // surface ARE the same cell as far as any caller can tell.
        for tf in [TfIndex::S1, TfIndex::M1, TfIndex::M60] {
            assert_eq!(
                from_default.last_sealed_snapshot(tf),
                from_empty.last_sealed_snapshot(tf),
                "{tf:?}: a fresh cell must hold no sealed bar either way"
            );
        }
        let a = from_default.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN, 100.0, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        let b = from_empty.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN, 100.0, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        assert_eq!(a, b, "the first fold must land identically");
        assert_eq!(
            from_default.snapshot(TfIndex::M1),
            from_empty.snapshot(TfIndex::M1),
            "and leave identical state behind"
        );
    }

    /// A tick too old to amend is DISCARDED even under `Refold` — the
    /// drained-slot arm, which no test reached.
    ///
    /// `catch_up_seal` drains the open slot on the watermark, leaving
    /// `last_sealed` populated and the slot empty. A tick arriving after that
    /// for a bucket STRICTLY BEFORE the sealed one cannot be amended (only the
    /// last sealed bucket is amendable) and must not re-open a bucket at or
    /// before it — doing so would lose that bar's open/high/low, re-baseline
    /// its volume, and UPSERT a corrupted row over the one already published.
    ///
    /// The other `DiscardLate` site (the open-slot path) is tested; this one
    /// sits behind a watermark drain and was reached by nothing. It also
    /// carries the tick's units, which is the half that matters for volume
    /// conservation: the slot baseline advances past this tick regardless, so
    /// a discard that forgot to carry would lose the units outright.
    #[test]
    fn a_tick_older_than_the_drained_bucket_is_discarded_but_its_units_are_kept() {
        let mut cell = AggregatorCell::empty();
        // Bucket OPEN, then roll to OPEN+60.
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN, 100.0, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 60, 105.0, 20),
            10,
            FeedStrategy::DEFAULT,
            20,
        );
        // The watermark drains OPEN+60. `last_sealed` is now that bucket and
        // the slot is uninitialised.
        let drained = cell
            .catch_up_seal(TfIndex::M1, OPEN + 600)
            .expect("the watermark must seal the open bucket");
        assert_eq!(drained.bucket_start_ist_secs, OPEN + 60);

        // A very stale packet for bucket OPEN — one whole bucket before the
        // sealed one, so not amendable even under Refold.
        let out = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 10, 130.0, 21),
            20,
            FeedStrategy::DEFAULT,
            21,
        );
        assert_eq!(
            out,
            ConsumeOutcome::DiscardLate,
            "a bucket older than the last sealed one can never be amended"
        );
        let after = cell
            .last_sealed_snapshot(TfIndex::M1)
            .expect("the sealed bar must still be there");
        assert_eq!(
            after.high, 105.0,
            "the 130.0 print must NOT have touched the published bar"
        );
        assert_eq!(
            after.bucket_start_ist_secs,
            OPEN + 60,
            "and must not have been replaced by a re-opened older bucket"
        );

        // The units are not lost: the next bucket this frame opens settles
        // them. Cumulative ran 20 -> 21, so one unit is owed.
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 120, 106.0, 30),
            21,
            FeedStrategy::DEFAULT,
            30,
        );
        let live = cell.snapshot(TfIndex::M1);
        assert_eq!(
            live.volume, 10,
            "the discarded tick's unit plus the new bucket's own 9 — a discard \
             that forgot to carry would report 9"
        );
    }

    #[test]
    fn usable_exchange_price_exact_boundaries_and_subnormals() {
        // Exact inclusive lower & upper bounds (kills >= vs > and <= vs < mutants).
        assert!(usable_exchange_price(MIN_USABLE_EXCHANGE_PRICE_F32));
        assert!(usable_exchange_price(MAX_PLAUSIBLE_LTP));
        // One step outside both bounds must be rejected.
        assert!(!usable_exchange_price(f32::from_bits(
            MIN_USABLE_EXCHANGE_PRICE_F32.to_bits() - 1
        )));
        assert!(!usable_exchange_price(f32::from_bits(
            MAX_PLAUSIBLE_LTP.to_bits() + 1
        )));
        // Zero, negative, subnormal, near-underflow normal, NaN, and infinities.
        assert!(!usable_exchange_price(0.0));
        assert!(!usable_exchange_price(-100.0));
        assert!(!usable_exchange_price(f32::from_bits(1)));
        assert!(!usable_exchange_price(f32::MIN_POSITIVE));
        assert!(!usable_exchange_price(f32::NAN));
        assert!(!usable_exchange_price(f32::INFINITY));
        assert!(!usable_exchange_price(f32::NEG_INFINITY));
    }

    #[test]
    fn test_observe_session_extremes_widened_tracks_deltas_and_ignores_empty_packets() {
        let mut cell = AggregatorCell::empty();
        let t1 = ParsedTick {
            security_id: 1001,
            exchange_timestamp: OPEN + 5,
            last_traded_price: 100.0,
            day_high: 105.0,
            day_low: 95.0,
            ..Default::default()
        };
        let d1 = cell.observe_session_extremes_widened(&t1, OPEN + 5, &TickPrices::from_tick(&t1));
        assert_eq!(d1.prev_observed_ts, 0);
        assert!(d1.new_high.is_none(), "first observation seeds mark only");
        assert!(d1.new_low.is_none(), "first observation seeds mark only");

        // Packet without usable extremes must not move last_observed_ts.
        let empty = ParsedTick {
            security_id: 1001,
            exchange_timestamp: OPEN + 20,
            last_traded_price: 101.0,
            day_high: 0.0,
            day_low: f32::NAN,
            ..Default::default()
        };
        let d_empty = cell.observe_session_extremes_widened(
            &empty,
            OPEN + 20,
            &TickPrices::from_tick(&empty),
        );
        assert_eq!(d_empty.prev_observed_ts, OPEN + 5);
        assert!(d_empty.new_high.is_none());
        assert!(d_empty.new_low.is_none());

        // Widening high & low reports both deltas with prev_observed_ts still OPEN + 5.
        let t2 = ParsedTick {
            security_id: 1001,
            exchange_timestamp: OPEN + 30,
            last_traded_price: 110.0,
            day_high: 112.0,
            day_low: 92.0,
            ..Default::default()
        };
        let d2 = cell.observe_session_extremes_widened(&t2, OPEN + 30, &TickPrices::from_tick(&t2));
        assert_eq!(d2.prev_observed_ts, OPEN + 5);
        assert_eq!(d2.new_high, Some(112.0));
        assert_eq!(d2.new_low, Some(92.0));
    }

    #[test]
    fn test_would_seal_and_would_catch_up_seal_exact_bucket_boundaries() {
        let mut cell = AggregatorCell::empty();
        // Uninitialised frame never seals.
        assert!(!cell.would_seal(TfIndex::M1, OPEN));
        assert!(!cell.would_seal(TfIndex::M1, u32::MAX));
        assert!(!cell.would_catch_up_seal(TfIndex::M1, OPEN + 60));
        assert!(!cell.would_catch_up_seal(TfIndex::M1, u32::MAX));

        // Open M1 bucket at OPEN (spans [OPEN, OPEN + 60)).
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 10, 100.0, 10),
            10,
            FeedStrategy::DEFAULT,
            10,
        );
        assert_eq!(cell.open_bucket_start(TfIndex::M1), OPEN);

        // Inside the open bucket [OPEN, OPEN + 59]: neither seals.
        assert!(!cell.would_seal(TfIndex::M1, OPEN));
        assert!(!cell.would_seal(TfIndex::M1, OPEN + 59));
        assert!(!cell.would_catch_up_seal(TfIndex::M1, OPEN + 59));

        // At exact exclusive end OPEN + 60: both seal.
        assert!(cell.would_seal(TfIndex::M1, OPEN + 60));
        assert!(cell.would_catch_up_seal(TfIndex::M1, OPEN + 60));
        assert!(cell.would_catch_up_seal(TfIndex::M1, OPEN + 120));
    }

    #[test]
    fn test_open_bucket_start_tracks_uninit_open_roll_and_force_seal() {
        let mut cell = AggregatorCell::empty();
        assert_eq!(cell.open_bucket_start(TfIndex::M1), 0);
        assert_eq!(cell.open_bucket_start(TfIndex::M5), 0);

        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 15, 100.0, 10),
            0,
            FeedStrategy::DEFAULT,
            10,
        );
        assert_eq!(cell.open_bucket_start(TfIndex::M1), OPEN);
        assert_eq!(cell.open_bucket_start(TfIndex::M5), 0);

        // Rolling into the next minute advances open_bucket_start by 60s.
        let _ = cell.consume_tick(
            TfIndex::M1,
            &tick_at(OPEN + 75, 102.0, 25),
            10,
            FeedStrategy::DEFAULT,
            25,
        );
        assert_eq!(cell.open_bucket_start(TfIndex::M1), OPEN + 60);

        // Force-sealing resets open_bucket_start back to 0.
        let sealed = cell.force_seal(TfIndex::M1);
        assert!(sealed.is_some());
        assert_eq!(cell.open_bucket_start(TfIndex::M1), 0);
    }

    #[test]
    fn test_consume_tick_with_extremes_adopts_session_extremes_and_signed_volume() {
        let mut cell = AggregatorCell::empty();
        let t1 = ParsedTick {
            security_id: 1001,
            exchange_timestamp: OPEN + 5,
            last_traded_price: 100.0,
            day_high: 100.0,
            day_low: 100.0,
            ..Default::default()
        };
        let p1 = TickPrices::from_tick(&t1);
        let d1 = cell.observe_session_extremes_widened(&t1, OPEN + 5, &p1);
        let o1 = cell.consume_tick_with_extremes(
            TfIndex::M1,
            &t1,
            p1,
            0,
            FeedStrategy::DEFAULT,
            10,
            d1,
            Some(10),
            OPEN + 5,
            false,
        );
        assert_eq!(o1, ConsumeOutcome::Updated);

        // Second tick inside the SAME M1 bucket widens session high & low beyond LTP.
        let t2 = ParsedTick {
            security_id: 1001,
            exchange_timestamp: OPEN + 25,
            last_traded_price: 101.0,
            day_high: 112.5,
            day_low: 94.0,
            ..Default::default()
        };
        let p2 = TickPrices::from_tick(&t2);
        let d2 = cell.observe_session_extremes_widened(&t2, OPEN + 25, &p2);
        assert_eq!(d2.new_high, Some(112.5));
        assert_eq!(d2.new_low, Some(94.0));
        let o2 = cell.consume_tick_with_extremes(
            TfIndex::M1,
            &t2,
            p2,
            10,
            FeedStrategy::DEFAULT,
            35,
            d2,
            Some(25),
            OPEN + 25,
            false,
        );
        assert_eq!(o2, ConsumeOutcome::Updated);

        let snap = cell.snapshot(TfIndex::M1);
        assert_eq!(snap.bucket_start_ist_secs, OPEN);
        assert!((snap.high - 112.5).abs() < 1e-6);
        assert!((snap.low - 94.0).abs() < 1e-6);
        assert!((snap.close - 101.0).abs() < 1e-6);
        assert_eq!(snap.volume, 35);
        assert_eq!(snap.net_volume(), Some(35));
    }

    #[test]
    fn test_wave42_volume_restart_clears_stale_and_updates_ltp() {
        use crate::candles::MultiTfAggregator;
        use crate::candles::low_counter::LOW_COUNTER_RUN_LIMIT;
        use tickvault_common::feed::Feed;

        // Session open on a trading day (IST epoch secs).
        const BASE_DAY: u32 = 20_500 * 86_400;
        const OPEN: u32 = BASE_DAY + 33_300; // 09:15:00 IST

        // Part A: Large drop >= CUMULATIVE_RESTART_DROP_FLOOR (1 << 31).
        let mut agg = MultiTfAggregator::new(FeedStrategy::DEFAULT);
        let mk = |sec: u32, ltp: f32, vol: u32| ParsedTick {
            security_id: 7001,
            exchange_segment_code: 2,
            exchange_timestamp: sec,
            last_traded_price: ltp,
            volume: vol,
            day_open: 100.0,
            day_high: ltp.max(100.0),
            day_low: ltp.min(100.0),
            ..Default::default()
        };

        // Tick 1 (M1 bucket #1): high day cumulative volume (3_000_000_000) at LTP 100.0.
        let s1 = agg.consume_tick(
            Feed::Dhan,
            &mk(OPEN + 1, 100.0, 3_000_000_000),
            None,
            |_, _, _, _, _| {},
        );
        assert!(!s1.stale_packet);
        assert!(!s1.cumulative_restarted);

        // Tick 2 (M1 bucket #2): +100 vol at LTP 105.0 (BUY +100 -> bucket volume = 100).
        let s2_open = agg.consume_tick(
            Feed::Dhan,
            &mk(OPEN + 61, 105.0, 3_000_000_100),
            None,
            |_, _, _, _, _| {},
        );
        assert!(!s2_open.stale_packet);

        // Tick 3 (same M1 bucket #2): volume wraps/restarts to 500 at LTP 120.0 (drop >= 2^31).
        let s2 = agg.consume_tick(
            Feed::Dhan,
            &mk(OPEN + 65, 120.0, 500),
            None,
            |_, _, _, _, _| {},
        );
        assert!(
            s2.cumulative_restarted,
            "large drop >= 2^31 must trigger restart"
        );
        assert!(
            !s2.stale_packet,
            "restarting tick must clear effective stale_packet"
        );
        let snap2 = agg
            .snapshot(Feed::Dhan, 7001, 2, TfIndex::M1)
            .expect("open M1 bar");
        assert!(
            (snap2.close - 120.0).abs() < 1e-6,
            "restart tick must update bar close to post-restart LTP, got {}",
            snap2.close
        );

        // Tick 4: LTP drops to 115.0 (below 120.0, ABOVE pre-restart 105.0) with +40 vol.
        // Because slot.last_ltp was updated to 120.0 on restart, 115.0 < 120.0 MUST classify
        // as SELL (-40 -> net +100 - 40 = +60), NOT BUY (+140 from stale 105.0)!
        let s3 = agg.consume_tick(
            Feed::Dhan,
            &mk(OPEN + 70, 115.0, 540),
            None,
            |_, _, _, _, _| {},
        );
        assert!(!s3.stale_packet);
        let snap3 = agg
            .snapshot(Feed::Dhan, 7001, 2, TfIndex::M1)
            .expect("open M1 bar");
        assert_eq!(
            snap3.volume, 140,
            "open bucket must rebase and count 100 + 40"
        );
        assert_eq!(
            snap3.net_volume(),
            Some(60),
            "post-restart tick 115 < 120 must classify as SELL (-40) using updated last_ltp"
        );

        // Part B: Low-counter sustained restart (< 2^31 drop across LOW_COUNTER_RUN_LIMIT distinct secs).
        let mut agg_low = MultiTfAggregator::new(FeedStrategy::DEFAULT);
        let _ = agg_low.consume_tick(
            Feed::Dhan,
            &mk(OPEN + 1, 200.0, 10_000),
            None,
            |_, _, _, _, _| {},
        );
        // Open M1 bucket #2 with +50 BUY at 205.0.
        let _ = agg_low.consume_tick(
            Feed::Dhan,
            &mk(OPEN + 61, 205.0, 10_050),
            None,
            |_, _, _, _, _| {},
        );
        for i in 1..u32::from(LOW_COUNTER_RUN_LIMIT) {
            let st = agg_low.consume_tick(
                Feed::Dhan,
                &mk(OPEN + 61 + i, 210.0, 100 + i),
                None,
                |_, _, _, _, _| {},
            );
            assert!(st.stale_packet, "pre-reanchor packet #{i} remains stale");
            assert!(!st.cumulative_restarted);
        }
        // Tick #32 triggers low-counter re-anchor at LTP 250.0, cum 200.
        let reanchor_sec = OPEN + 61 + u32::from(LOW_COUNTER_RUN_LIMIT);
        let st_re = agg_low.consume_tick(
            Feed::Dhan,
            &mk(reanchor_sec, 250.0, 200),
            None,
            |_, _, _, _, _| {},
        );
        assert!(st_re.cumulative_restarted);
        assert!(
            !st_re.stale_packet,
            "low-counter re-anchor tick must clear effective stale_packet"
        );
        let snap_re = agg_low
            .snapshot(Feed::Dhan, 7001, 2, TfIndex::M1)
            .expect("open M1 bar after low-counter re-anchor");
        assert!(
            (snap_re.close - 250.0).abs() < 1e-6,
            "low-counter re-anchor must update close to 250.0, got {}",
            snap_re.close
        );
        // Next tick at 240.0 (< 250.0, > pre-restart 205.0) with +25 vol classifies as SELL (-25).
        let st_next = agg_low.consume_tick(
            Feed::Dhan,
            &mk(reanchor_sec + 1, 240.0, 225),
            None,
            |_, _, _, _, _| {},
        );
        assert!(!st_next.stale_packet);
        let snap_next = agg_low
            .snapshot(Feed::Dhan, 7001, 2, TfIndex::M1)
            .expect("open M1 bar");
        assert_eq!(snap_next.volume, 75);
        assert_eq!(snap_next.net_volume(), Some(25));
    }

    static SESSION_OPEN_CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Synthetic IST day for tests that write directly to
    /// [`CANDLE_SESSION_OPEN_CACHE`]: fits the 18-bit packed day field
    /// (`< 262_143`) while remaining unreachable from any `u32` timestamp
    /// (`u32::MAX / 86_400 == 49_710`), so parallel MCX tests using real days
    /// (`DAY = 20_500 * 86_400`) can never observe a synthetic cache hit.
    const SYNTHETIC_CACHE_TEST_IST_DAY: u32 = 200_000;

    #[test]
    fn test_wave42_candle_session_atomic_cache_and_muhurat_close() {
        use crate::candles::tf_index::CANDLE_SESSION_OPEN_SECS_OF_DAY_IST;
        use tickvault_common::constants::{
            MUHURAT_PERSIST_END_SECS_OF_DAY_IST, MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
        };
        const IST_OFFSET_SECS: i64 = 19_800;

        // 1. Packed AtomicU64 cache codec round-trip + generation mismatch + overflow guards.
        for (epoch, day, own, muh, trading) in [
            (0_u64, 0_u32, None, None, false),
            (1, 20_500, Some(0), Some(0), true),
            (42, 20_500, Some(33_300), Some(64_800), true),
            (1023, 20_500, None, Some(65_700), true),
            (1024, (1_u32 << 18) - 2, Some(86_399), Some(86_399), false),
        ] {
            let packed =
                pack_session_open(epoch, day, own, muh, trading).expect("valid inputs must pack");
            assert_eq!(
                unpack_session_open(packed, epoch, day),
                Some((own, muh, trading))
            );
            assert_eq!(
                unpack_session_open(packed, epoch, day.wrapping_add(1)),
                None
            );
            assert_eq!(
                unpack_session_open(packed, epoch.wrapping_add(1), day),
                None
            );
        }
        assert_eq!(pack_session_open(0, 1 << 18, None, None, false), None);
        assert_eq!(
            pack_session_open(0, 20_500, Some(1 << 17), None, true),
            None
        );
        assert_eq!(
            pack_session_open(0, 20_500, None, Some(1 << 17), true),
            None
        );
        // Both fields overflowing identically locks down `(own_enc | muh_enc)` against `| -> ^`.
        assert_eq!(
            pack_session_open(0, 20_500, Some(1 << 17), Some(1 << 17), true),
            None
        );

        // Invalidation bumps generation epoch and clears cached slot.
        {
            let _cache_guard = SESSION_OPEN_CACHE_TEST_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let gen_before =
                CANDLE_SESSION_OPEN_GENERATION.load(std::sync::atomic::Ordering::Acquire);
            CANDLE_SESSION_OPEN_CACHE.store(
                pack_session_open(
                    gen_before,
                    SYNTHETIC_CACHE_TEST_IST_DAY,
                    Some(33_300),
                    None,
                    true,
                )
                .expect("pack"),
                std::sync::atomic::Ordering::Release,
            );
            invalidate_candle_session_open_cache();
            assert_eq!(
                CANDLE_SESSION_OPEN_GENERATION.load(std::sync::atomic::Ordering::Acquire),
                gen_before.wrapping_add(1)
            );
            assert_eq!(
                CANDLE_SESSION_OPEN_CACHE.load(std::sync::atomic::Ordering::Acquire),
                0
            );
        }

        // Zero / negative receipt never treats day_close as today's close.
        let zero_receipt = ParsedTick {
            last_traded_price: 100.0,
            day_close: 100.0,
            received_at_nanos: 0,
            ..Default::default()
        };
        let neg_receipt = ParsedTick {
            received_at_nanos: -1_000_000_000,
            ..zero_receipt
        };
        assert!(!close_field_is_todays_with(&zero_receipt, false));
        assert!(!close_field_is_todays_with(&zero_receipt, true));
        assert!(!close_field_is_todays_with(&neg_receipt, false));

        // 2. Mid-session suppression on a regular trading day that also has an evening Muhurat:
        // must stay on 09:15 during regular hours and switch only at 18:00 - PRE_OPEN_DIAL_WINDOW_SECS.
        let day_base: u32 = 20_500 * 86_400;
        let evening_gate = MUHURAT_PERSIST_START_SECS_OF_DAY_IST - PRE_OPEN_DIAL_WINDOW_SECS;
        assert_eq!(
            effective_candle_session_open_secs_with(day_base + 37_800, None, Some(65_700), true),
            CANDLE_SESSION_OPEN_SECS_OF_DAY_IST,
            "10:30 IST mid-session must NOT adopt evening Muhurat open"
        );
        assert_eq!(
            effective_candle_session_open_secs_with(
                day_base + evening_gate - 1,
                None,
                Some(65_700),
                true,
            ),
            CANDLE_SESSION_OPEN_SECS_OF_DAY_IST,
            "one second before evening dial window must still use regular 09:15 open"
        );
        assert_eq!(
            effective_candle_session_open_secs_with(
                day_base + evening_gate,
                None,
                Some(65_700),
                true,
            ),
            65_700,
            "at 18:00 - PRE_OPEN_DIAL_WINDOW_SECS must switch to installed evening Muhurat open"
        );
        assert_eq!(
            effective_candle_session_open_secs_with(day_base + evening_gate, None, None, true),
            MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
            "without calendar times, muhurat_flag switches to default 18:00 open at evening gate"
        );
        // Own-session special day (e.g. afternoon 13:45 Muhurat) always uses its own open.
        assert_eq!(
            effective_candle_session_open_secs_with(day_base + 36_000, Some(49_500), None, false),
            49_500
        );
        // Hot-path cache wrapper returns deterministic results across repeated calls.
        let first = effective_candle_session_open_secs_of_day(day_base + 37_800);
        let second = effective_candle_session_open_secs_of_day(day_base + 37_860);
        assert_eq!(first, second);

        // 3. close_field_is_todays_with uses MUHURAT_PERSIST_END_SECS_OF_DAY_IST (19:30)
        // when muhurat_active is true and own_session_on_ist_day is None.
        let make_tick_at_ist_sod = |sod_secs: i64, ltp: f32, day_close: f32| {
            let utc_secs = i64::from(day_base) + sod_secs - IST_OFFSET_SECS;
            ParsedTick {
                last_traded_price: ltp,
                day_close,
                received_at_nanos: utc_secs * 1_000_000_000,
                ..Default::default()
            }
        };
        let t_1539 = make_tick_at_ist_sod(
            i64::from(CAS_WINDOW_CLOSE_SECS_OF_DAY_IST) - 1,
            100.0,
            100.0,
        );
        let t_1540 =
            make_tick_at_ist_sod(i64::from(CAS_WINDOW_CLOSE_SECS_OF_DAY_IST), 100.0, 100.0);
        let t_1929 = make_tick_at_ist_sod(
            i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST) - 1,
            100.0,
            100.0,
        );
        let t_1930 =
            make_tick_at_ist_sod(i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST), 100.0, 100.0);
        let t_mismatch =
            make_tick_at_ist_sod(i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST), 100.0, 99.5);

        assert!(!close_field_is_todays_with(&t_1539, false));
        assert!(close_field_is_todays_with(&t_1540, false));
        assert!(
            !close_field_is_todays_with(&t_1540, true),
            "at 15:40 on a Muhurat day, day_close must NOT be treated as today's final close"
        );
        assert!(!close_field_is_todays_with(&t_1929, true));
        assert!(
            close_field_is_todays_with(&t_1930, true),
            "at 19:30 MUHURAT_PERSIST_END_SECS_OF_DAY_IST, close_field_is_todays must flip true"
        );
        assert!(!close_field_is_todays_with(&t_mismatch, true));
    }

    #[test]
    fn test_effective_candle_session_open_secs_with_boundary_zero_max_and_evening_gate() {
        let evening_gate = tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
            .saturating_sub(PRE_OPEN_DIAL_WINDOW_SECS);
        // Zero and u32::MAX timestamps stay bounded and valid without panic.
        assert_eq!(
            effective_candle_session_open_secs_with(0, None, None, false),
            crate::candles::tf_index::CANDLE_SESSION_OPEN_SECS_OF_DAY_IST
        );
        assert_eq!(
            effective_candle_session_open_secs_with(0, Some(0), Some(64_800), true),
            0
        );
        assert_eq!(
            effective_candle_session_open_secs_with(u32::MAX, Some(86_399), None, false),
            86_399
        );
        // Exact evening gate boundary: one second before stays 09:15; at gate switches to Muhurat.
        assert_eq!(
            effective_candle_session_open_secs_with(
                evening_gate.saturating_sub(1),
                None,
                Some(64_800),
                true
            ),
            crate::candles::tf_index::CANDLE_SESSION_OPEN_SECS_OF_DAY_IST
        );
        assert_eq!(
            effective_candle_session_open_secs_with(evening_gate, None, Some(64_800), false),
            64_800
        );
        assert_eq!(
            effective_candle_session_open_secs_with(evening_gate, None, None, true),
            tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
        );
    }

    #[test]
    fn test_effective_candle_session_open_secs_of_day_boundary_zero_and_midnight() {
        // Zero, midnight-minus-1, and u32::MAX never panic and return a valid second-of-day.
        for ist_secs in [0_u32, 86_399, 86_400, u32::MAX] {
            let open = effective_candle_session_open_secs_of_day(ist_secs);
            assert!(
                open < 86_400,
                "open {open} must be within a day for {ist_secs}"
            );
        }
    }

    #[test]
    fn test_invalidate_candle_session_open_cache_bumps_generation_and_clears_cache() {
        let _cache_guard = SESSION_OPEN_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = CANDLE_SESSION_OPEN_GENERATION.load(std::sync::atomic::Ordering::Acquire);
        let packed = pack_session_open(
            before,
            SYNTHETIC_CACHE_TEST_IST_DAY,
            Some(33_300),
            None,
            true,
        )
        .expect("pack");
        CANDLE_SESSION_OPEN_CACHE.store(packed, std::sync::atomic::Ordering::Release);
        invalidate_candle_session_open_cache();
        assert_eq!(
            CANDLE_SESSION_OPEN_GENERATION.load(std::sync::atomic::Ordering::Acquire),
            before.wrapping_add(1)
        );
        assert_eq!(
            CANDLE_SESSION_OPEN_CACHE.load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[test]
    fn test_wave45_special_session_first_bar_and_dual_session_muhurat() {
        const DAY: u32 = 1_779_321_600;
        let regular_open = crate::candles::tf_index::CANDLE_SESSION_OPEN_SECS_OF_DAY_IST;
        let close_sod = crate::candles::tf_index::MARKET_CLOSE_SECS_OF_DAY_IST;
        let default_gate = tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
            .saturating_sub(PRE_OPEN_DIAL_WINDOW_SECS);

        // Pre-open special session (09:00 = 32_400) clamps to the 09:15 candle floor.
        for tf in TfIndex::ALL {
            assert_eq!(
                days_first_session_bucket_start_for_open(tf, DAY + 33_300, 32_400),
                DAY + tf.first_session_bucket_offset(),
                "{tf:?} 09:00 open must clamp to 09:15 first bucket"
            );
            assert_eq!(
                days_first_session_bucket_start_for_open(tf, DAY + 33_300, regular_open),
                DAY + tf.first_session_bucket_offset(),
                "{tf:?} 09:15 open uses table offset"
            );
            // Special afternoon session (14:05 = 50_700) and evening Muhurat (18:00 = 64_800).
            for special_open in [50_700_u32, 64_800_u32] {
                let expected = tf.bucket_start(DAY + special_open);
                assert_eq!(
                    days_first_session_bucket_start_for_open(tf, expected, special_open),
                    expected,
                    "{tf:?} special open {special_open}"
                );
                assert_ne!(
                    expected,
                    DAY + tf.first_session_bucket_offset(),
                    "special open {special_open} must not alias 09:15 first bucket"
                );
            }
        }

        // Dual-session weekday with earlier 17:00 (61_200) evening Muhurat switches at 16:55 (60_900).
        let earlier_muhurat = 17 * 3600;
        let earlier_gate = earlier_muhurat - PRE_OPEN_DIAL_WINDOW_SECS;
        assert_eq!(
            effective_candle_session_open_secs_with(
                DAY + earlier_gate - 1,
                None,
                Some(earlier_muhurat),
                false
            ),
            regular_open
        );
        assert_eq!(
            effective_candle_session_open_secs_with(
                DAY + earlier_gate,
                None,
                Some(earlier_muhurat),
                false
            ),
            earlier_muhurat
        );

        // Exact boundary at MARKET_CLOSE_SECS_OF_DAY_IST (15:45): post-close uses its own gate;
        // pre-close (15:44:59) falls back to default_evening_gate so daytime open stays 09:15.
        let at_close_gate = close_sod - PRE_OPEN_DIAL_WINDOW_SECS;
        assert_eq!(
            effective_candle_session_open_secs_with(
                DAY + at_close_gate,
                None,
                Some(close_sod),
                false
            ),
            close_sod
        );
        assert_eq!(
            effective_candle_session_open_secs_with(
                DAY + at_close_gate,
                None,
                Some(close_sod - 1),
                false
            ),
            regular_open
        );
        assert_eq!(
            effective_candle_session_open_secs_with(
                DAY + default_gate,
                None,
                Some(close_sod - 1),
                false
            ),
            close_sod - 1
        );

        // Fallback muhurat_flag boundary without installed_muhurat_start.
        assert_eq!(
            effective_candle_session_open_secs_with(DAY + default_gate - 1, None, None, true),
            regular_open
        );
        assert_eq!(
            effective_candle_session_open_secs_with(DAY + default_gate, None, None, true),
            tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
        );
    }

    #[test]
    fn test_would_seal_for_segment() {
        const DAY: u32 = 20_500 * 86_400;
        const MCX_OPEN: u32 = DAY + 32_400; // 09:00:00 IST
        let mut cell = AggregatorCell::empty();
        assert!(!cell.would_seal_for_segment(TfIndex::M60, MCX_OPEN, EXCHANGE_SEGMENT_MCX_COMM));
        let tick = ParsedTick {
            exchange_segment_code: EXCHANGE_SEGMENT_MCX_COMM,
            exchange_timestamp: MCX_OPEN,
            last_traded_price: 7_500.0,
            day_open: 7_500.0,
            ..Default::default()
        };
        let _ = cell.consume_tick(TfIndex::M60, &tick, 0, FeedStrategy::DEFAULT, 10);
        // MCX M60 bucket is [09:00, 10:00), so 09:59:59 does not seal, 10:00:00 seals.
        assert!(!cell.would_seal_for_segment(
            TfIndex::M60,
            MCX_OPEN + 3_599,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(cell.would_seal_for_segment(
            TfIndex::M60,
            MCX_OPEN + 3_600,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        // On NSE 09:15 grid, 10:00:00 is still in [09:15, 10:15) -> 09:15 > 09:00 so differs.
        assert_eq!(
            cell.open_bucket_start(TfIndex::M60),
            MCX_OPEN,
            "MCX M60 must anchor at 09:00 IST"
        );
    }

    #[test]
    fn test_rebase_open_buckets_after_gap_for_segment() {
        const DAY: u32 = 20_500 * 86_400;
        const MCX_OPEN: u32 = DAY + 32_400; // 09:00:00 IST
        let mut cell = AggregatorCell::empty();
        let tick = ParsedTick {
            exchange_segment_code: EXCHANGE_SEGMENT_MCX_COMM,
            exchange_timestamp: MCX_OPEN + 10,
            last_traded_price: 6_200.0,
            day_open: 6_200.0,
            ..Default::default()
        };
        let _ = cell.consume_tick(TfIndex::M60, &tick, 0, FeedStrategy::DEFAULT, 50);
        // Gap ends inside the same MCX M60 bucket [09:00, 10:00) at 09:45:00 -> stays anchored (not rebased).
        let unabsorbed = cell.rebase_open_buckets_after_gap_for_segment(
            500,
            MCX_OPEN + 45 * 60,
            MCX_OPEN + 10,
            0,
            EXCHANGE_SEGMENT_MCX_COMM,
        );
        assert_eq!(unabsorbed, 0);
        assert_eq!(
            cell.snapshot(TfIndex::M60).bucket_start_cumulative,
            0,
            "same MCX M60 bucket [09:00, 10:00) must not rebase on 09:45 resume"
        );
        // Gap crossing 10:00:00 rolls MCX M60 -> rebases open bucket to cumulative - volume.
        let _ = cell.rebase_open_buckets_after_gap_for_segment(
            1_000,
            MCX_OPEN + 3_600,
            MCX_OPEN + 10,
            0,
            EXCHANGE_SEGMENT_MCX_COMM,
        );
        assert_eq!(
            cell.snapshot(TfIndex::M60).bucket_start_cumulative,
            950,
            "crossing 10:00 IST rolls MCX M60 and rebases to 1000 - 50"
        );
    }

    #[test]
    fn test_is_days_first_session_bucket_for_segment() {
        const DAY: u32 = 20_500 * 86_400;
        const MCX_OPEN: u32 = DAY + 32_400; // 09:00:00 IST
        const NSE_OPEN: u32 = DAY + 33_300; // 09:15:00 IST
        for tf in TfIndex::ALL {
            assert!(
                is_days_first_session_bucket_for_segment(tf, MCX_OPEN, EXCHANGE_SEGMENT_MCX_COMM),
                "{tf:?} 09:00 must be MCX first session bucket"
            );
            assert!(
                !is_days_first_session_bucket_for_segment(
                    tf,
                    MCX_OPEN + tf.seconds_per_bucket(),
                    EXCHANGE_SEGMENT_MCX_COMM
                ),
                "{tf:?} second bucket must not be MCX first session bucket"
            );
            assert!(
                is_days_first_session_bucket_for_segment(tf, NSE_OPEN, 1),
                "{tf:?} 09:15 must stay NSE first session bucket"
            );
            assert!(
                !is_days_first_session_bucket_for_segment(tf, MCX_OPEN, 1),
                "{tf:?} 09:00 must NOT be NSE first session bucket"
            );
        }
    }

    #[test]
    fn test_effective_candle_session_open_secs_for_segment() {
        const DAY: u32 = 20_500 * 86_400;
        assert_eq!(
            effective_candle_session_open_secs_for_segment(DAY + 32_400, EXCHANGE_SEGMENT_MCX_COMM),
            crate::candles::tf_index::MCX_CANDLE_SESSION_OPEN_SECS_OF_DAY_IST,
            "MCX must resolve to 09:00 IST (32_400)"
        );
        assert_eq!(
            effective_candle_session_open_secs_for_segment(DAY + 72_000, EXCHANGE_SEGMENT_MCX_COMM),
            crate::candles::tf_index::MCX_CANDLE_SESSION_OPEN_SECS_OF_DAY_IST,
            "MCX evening must still anchor at 09:00 IST"
        );
        assert_eq!(
            effective_candle_session_open_secs_for_segment(DAY + 37_800, 1),
            effective_candle_session_open_secs_of_day(DAY + 37_800),
            "NSE must delegate identically to effective_candle_session_open_secs_of_day"
        );
    }

    #[test]
    fn test_wave47_mcx_close_field_is_todays_and_0900_open_fold() {
        use tickvault_common::constants::{
            IST_UTC_OFFSET_SECONDS_I64, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
        };
        let summer_day = chrono::NaiveDate::from_ymd_opt(2026, 6, 15)
            .expect("summer date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            .timestamp();
        let winter_day = chrono::NaiveDate::from_ymd_opt(2026, 12, 15)
            .expect("winter date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            .timestamp();
        let mcx_tick_at = |day_base: i64, sod: u32| ParsedTick {
            exchange_segment_code: EXCHANGE_SEGMENT_MCX_COMM,
            last_traded_price: 75_000.0,
            day_close: 75_000.0,
            received_at_nanos: (day_base + i64::from(sod) - IST_UTC_OFFSET_SECONDS_I64)
                * 1_000_000_000,
            ..Default::default()
        };

        // Summer (US DST): MCX closes at 23:30 IST (84_600). NSE 15:40 CAS close must NOT trigger.
        assert!(!close_field_is_todays_with(
            &mcx_tick_at(summer_day, CAS_WINDOW_CLOSE_SECS_OF_DAY_IST),
            false
        ));
        assert!(!close_field_is_todays_with(
            &mcx_tick_at(summer_day, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST - 1),
            false
        ));
        assert!(close_field_is_todays_with(
            &mcx_tick_at(summer_day, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
            false
        ));

        // Winter (non-DST): MCX closes at 23:55 IST (86_100). 23:30 is still live.
        assert!(!close_field_is_todays_with(
            &mcx_tick_at(winter_day, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
            false
        ));
        assert!(!close_field_is_todays_with(
            &mcx_tick_at(winter_day, MCX_CLOSE_WINTER_SECS_OF_DAY_IST - 1),
            false
        ));
        assert!(close_field_is_todays_with(
            &mcx_tick_at(winter_day, MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
            false
        ));

        // Folding an MCX tick at 09:00:05 stamps day_open and signs against prev day_close.
        let mcx_open_ts = u32::try_from(summer_day).expect("u32") + 32_400;
        let mut cell = AggregatorCell::empty();
        let open_tick = ParsedTick {
            exchange_segment_code: EXCHANGE_SEGMENT_MCX_COMM,
            exchange_timestamp: mcx_open_ts + 5,
            last_traded_price: 74_800.0,
            day_open: 75_050.0,
            day_close: 74_900.0,
            received_at_nanos: (summer_day + 32_405 - IST_UTC_OFFSET_SECONDS_I64) * 1_000_000_000,
            ..Default::default()
        };
        let _ = cell.consume_tick(TfIndex::M1, &open_tick, 0, FeedStrategy::DEFAULT, 25);
        let snap = cell.snapshot(TfIndex::M1);
        assert_eq!(snap.bucket_start_ist_secs, mcx_open_ts);
        assert!((snap.open - 75_050.0).abs() < 1e-6);
        assert!((snap.bucket_open_prev_close - 74_900.0).abs() < 1e-6);
        assert_eq!(snap.signed_volume(), -25);
    }

    #[test]
    fn test_wave47_mcx_winter_post_midnight_close_field_is_todays() {
        use tickvault_common::constants::{
            IST_UTC_OFFSET_SECONDS_I64, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
        };
        let winter_day = chrono::NaiveDate::from_ymd_opt(2026, 12, 15)
            .expect("winter date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            .timestamp();
        let summer_day = chrono::NaiveDate::from_ymd_opt(2026, 6, 15)
            .expect("summer date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            .timestamp();
        let make_tick = |ts_day_base: i64, ts_sod: u32, rx_day_base: i64, rx_sod: u32| ParsedTick {
            exchange_segment_code: EXCHANGE_SEGMENT_MCX_COMM,
            exchange_timestamp: u32::try_from(ts_day_base).expect("u32") + ts_sod,
            last_traded_price: 90_250.0,
            day_close: 90_250.0,
            received_at_nanos: (rx_day_base + i64::from(rx_sod) - IST_UTC_OFFSET_SECONDS_I64)
                * 1_000_000_000,
            ..Default::default()
        };

        let winter_next = winter_day + 86_400;
        let summer_next = summer_day + 86_400;

        // Winter MCX near-close tick (23:54:59 / 23:55:00 D) arriving 00:00:05..00:04:59 D+1 -> true.
        assert!(close_field_is_todays_with(
            &make_tick(
                winter_day,
                MCX_CLOSE_WINTER_SECS_OF_DAY_IST - 1,
                winter_next,
                5
            ),
            false
        ));
        assert!(close_field_is_todays_with(
            &make_tick(
                winter_day,
                MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
                winter_next,
                60
            ),
            false
        ));
        assert!(close_field_is_todays_with(
            &make_tick(
                winter_day,
                MCX_CLOSE_WINTER_SECS_OF_DAY_IST - 1,
                winter_next,
                4 * 60 + 59
            ),
            false
        ));

        // At 00:05:00 D+1 or morning 08:55 D+1 -> false (past post-midnight close grace).
        assert!(!close_field_is_todays_with(
            &make_tick(
                winter_day,
                MCX_CLOSE_WINTER_SECS_OF_DAY_IST - 1,
                winter_next,
                5 * 60
            ),
            false
        ));
        assert!(!close_field_is_todays_with(
            &make_tick(
                winter_day,
                MCX_CLOSE_WINTER_SECS_OF_DAY_IST - 1,
                winter_next,
                8 * 3_600 + 55 * 60
            ),
            false
        ));

        // Mid-day winter tick (15:00 D) arriving at 00:00:05 D+1 -> false (not near close).
        assert!(!close_field_is_todays_with(
            &make_tick(winter_day, 15 * 3_600, winter_next, 5),
            false
        ));

        // Summer MCX tick (23:29:59 D) arriving at 00:00:05 D+1 -> false (summer closes at 23:30).
        assert!(!close_field_is_todays_with(
            &make_tick(
                summer_day,
                MCX_CLOSE_SUMMER_SECS_OF_DAY_IST - 1,
                summer_next,
                5
            ),
            false
        ));

        // WidenMemo preserves yesterday's close (89_500.0) when the 00:00:15 D+1 close packet lands.
        let mut memo = WidenMemo::new();
        let live_tick = ParsedTick {
            exchange_segment_code: EXCHANGE_SEGMENT_MCX_COMM,
            exchange_timestamp: u32::try_from(winter_day).expect("u32") + 20 * 3_600,
            last_traded_price: 90_100.0,
            day_close: 89_500.0,
            received_at_nanos: (winter_day + 20 * 3_600 - IST_UTC_OFFSET_SECONDS_I64)
                * 1_000_000_000,
            ..Default::default()
        };
        let p1 = TickPrices::from_tick_memo(
            &live_tick,
            f32_to_f64_clean(live_tick.last_traded_price),
            &mut memo,
        );
        assert!((p1.day_close - 89_500.0).abs() < 1e-6);

        let post_midnight_close = make_tick(
            winter_day,
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST - 1,
            winter_next,
            15,
        );
        let p2 = TickPrices::from_tick_memo(
            &post_midnight_close,
            f32_to_f64_clean(post_midnight_close.last_traded_price),
            &mut memo,
        );
        assert!(
            (p2.day_close - 89_500.0).abs() < 1e-6,
            "post-midnight winter MCX official close must keep yesterday's close in WidenMemo"
        );
    }

    #[test]
    fn test_resolve_session_open_secs_for_segment_boundary_muhurat_and_regular() {
        const DAY: u32 = 20_744 * 86_400;
        let mcx_regular = crate::candles::tf_index::MCX_CANDLE_SESSION_OPEN_SECS_OF_DAY_IST;
        let nse_regular = crate::candles::tf_index::CANDLE_SESSION_OPEN_SECS_OF_DAY_IST;
        let muhurat_1815: u32 = 18 * 3_600 + 15 * 60;
        let default_gate = tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
            .saturating_sub(PRE_OPEN_DIAL_WINDOW_SECS);

        // Audit C1: MCX Muhurat holiday (`own_session_start = Some(18:15)`) MUST return 18:15
        // even for a 17:45 evening boot, not fall back to 09:00.
        assert_eq!(
            resolve_session_open_secs_for_segment(
                DAY + 17 * 3_600 + 45 * 60,
                EXCHANGE_SEGMENT_MCX_COMM,
                Some(muhurat_1815),
                Some(muhurat_1815),
                false,
            ),
            muhurat_1815
        );
        // Zero and u32::MAX boundaries stay valid without overflow.
        assert_eq!(
            resolve_session_open_secs_for_segment(
                0,
                EXCHANGE_SEGMENT_MCX_COMM,
                Some(0),
                None,
                false
            ),
            0
        );
        assert_eq!(
            resolve_session_open_secs_for_segment(
                u32::MAX,
                EXCHANGE_SEGMENT_MCX_COMM,
                None,
                None,
                false
            ),
            mcx_regular
        );
        // RT1 #5 / RT2 #8: Dual-session regular trading weekday (`own_session_start = None`,
        // `installed_muhurat_start = Some(18:15)`): MCX stays continuous from 09:00 ALL day
        // (even at/after 17:55 and even if muhurat_flag is set), while NSE switches to 18:15.
        assert_eq!(
            resolve_session_open_secs_for_segment(
                DAY + default_gate - 1,
                EXCHANGE_SEGMENT_MCX_COMM,
                None,
                Some(muhurat_1815),
                false,
            ),
            mcx_regular
        );
        assert_eq!(
            resolve_session_open_secs_for_segment(
                DAY + default_gate,
                EXCHANGE_SEGMENT_MCX_COMM,
                None,
                Some(muhurat_1815),
                false,
            ),
            mcx_regular
        );
        assert_eq!(
            resolve_session_open_secs_for_segment(
                DAY + muhurat_1815,
                EXCHANGE_SEGMENT_MCX_COMM,
                None,
                Some(muhurat_1815),
                true,
            ),
            mcx_regular
        );
        assert_eq!(
            resolve_session_open_secs_for_segment(
                DAY + default_gate,
                1,
                None,
                Some(muhurat_1815),
                false,
            ),
            muhurat_1815
        );
        // Non-trading Muhurat fallback without published times (`own = None`, `muh = None`,
        // `muhurat_flag = true`, gated by `!trading_day` at the caller) switches at default_gate.
        assert_eq!(
            resolve_session_open_secs_for_segment(
                DAY + default_gate - 1,
                EXCHANGE_SEGMENT_MCX_COMM,
                None,
                None,
                true,
            ),
            mcx_regular
        );
        assert_eq!(
            resolve_session_open_secs_for_segment(
                DAY + default_gate,
                EXCHANGE_SEGMENT_MCX_COMM,
                None,
                None,
                true,
            ),
            tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
        );
        // Regular weekday fallback differs strictly between MCX (09:00) and NSE (09:15).
        assert_eq!(
            resolve_session_open_secs_for_segment(
                DAY + 10 * 3_600,
                EXCHANGE_SEGMENT_MCX_COMM,
                None,
                None,
                false
            ),
            mcx_regular
        );
        assert_eq!(
            resolve_session_open_secs_for_segment(DAY + 10 * 3_600, 1, None, None, false),
            nse_regular
        );
    }

    #[test]
    fn test_effective_candle_session_open_secs_for_segment_boundary_zero_and_max() {
        for seg in [EXCHANGE_SEGMENT_MCX_COMM, 1_u8] {
            for ist_secs in [0_u32, 32_400, 86_399, u32::MAX] {
                let open = effective_candle_session_open_secs_for_segment(ist_secs, seg);
                assert!(open < 86_400, "seg={seg} ist_secs={ist_secs} open={open}");
            }
        }
    }

    #[test]
    fn test_wave48_mcx_first_session_bucket_and_aggregator_cell_mutant_kills() {
        use tickvault_common::constants::{
            ARRIVAL_GRACE_TAIL_SECS, IST_UTC_OFFSET_SECONDS_I64, MCX_ARRIVAL_GRACE_SECS,
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, MCX_CLOSE_WINTER_SECS_OF_DAY_IST, SECONDS_PER_DAY,
        };

        // 1. MCX vs NSE floor and Muhurat open in days_first_session_bucket_start_for_day_and_open.
        const DAY: u32 = 20_744 * 86_400;
        let muhurat_1815: u32 = 18 * 3_600 + 15 * 60;
        for tf in TfIndex::ALL {
            assert_eq!(
                days_first_session_bucket_start_for_day_and_open(
                    tf,
                    DAY,
                    30_600,
                    EXCHANGE_SEGMENT_MCX_COMM
                ),
                DAY + tf.first_session_bucket_offset_for_segment(EXCHANGE_SEGMENT_MCX_COMM),
                "{tf:?} pre-09:00 open must clamp to MCX 09:00 floor"
            );
            assert_eq!(
                days_first_session_bucket_start_for_day_and_open(
                    tf,
                    DAY,
                    muhurat_1815,
                    EXCHANGE_SEGMENT_MCX_COMM
                ),
                tf.bucket_start_for_segment(DAY + muhurat_1815, EXCHANGE_SEGMENT_MCX_COMM),
                "{tf:?} MCX Muhurat 18:15 must resolve on MCX grid"
            );
            assert_eq!(
                days_first_session_bucket_start_for_day_and_open(tf, DAY, 32_400, 1),
                DAY + tf.first_session_bucket_offset(),
                "{tf:?} NSE 09:00 open must clamp to NSE 09:15 floor"
            );
        }

        // 2. Kill Wave 47 mutant L2302 (* -> + in MCX_NEAR_CLOSE_WINDOW_SECS = 15 * 60 = 900)
        // and L2329 / L2340 in close_field_is_todays_with & mcx_close_spills_past_midnight.
        let exact_spill_boundary =
            SECONDS_PER_DAY - MCX_ARRIVAL_GRACE_SECS - ARRIVAL_GRACE_TAIL_SECS;
        assert!(
            !mcx_close_spills_past_midnight(exact_spill_boundary),
            "spillover_end == SECONDS_PER_DAY must return false (kills > -> >=)"
        );
        assert!(
            mcx_close_spills_past_midnight(exact_spill_boundary + 1),
            "spillover_end == SECONDS_PER_DAY + 1 must return true"
        );
        assert!(!mcx_close_spills_past_midnight(
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST
        ));
        assert!(mcx_close_spills_past_midnight(
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        ));

        let winter_day = chrono::NaiveDate::from_ymd_opt(2026, 12, 15)
            .expect("winter date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            .timestamp();
        let winter_next = winter_day + 86_400;
        let make_mcx_tick = |ts: u32, rx_day_base: i64, rx_sod: u32| ParsedTick {
            exchange_segment_code: EXCHANGE_SEGMENT_MCX_COMM,
            exchange_timestamp: ts,
            last_traded_price: 90_250.0,
            day_close: 90_250.0,
            received_at_nanos: (rx_day_base + i64::from(rx_sod) - IST_UTC_OFFSET_SECONDS_I64)
                * 1_000_000_000,
            ..Default::default()
        };
        let winter_day_u32 = u32::try_from(winter_day).expect("u32");
        assert!(
            close_field_is_todays_with(
                &make_mcx_tick(
                    winter_day_u32 + MCX_CLOSE_WINTER_SECS_OF_DAY_IST - 900,
                    winter_next,
                    5
                ),
                false
            ),
            "exact prev_close - 900s (23:40:00) must match 15*60 near-close window (kills * -> +)"
        );
        assert!(
            !close_field_is_todays_with(
                &make_mcx_tick(
                    winter_day_u32 + MCX_CLOSE_WINTER_SECS_OF_DAY_IST - 901,
                    winter_next,
                    5
                ),
                false
            ),
            "prev_close - 901s (23:39:59) must stay outside 15*60 near-close window"
        );
        // Zero exchange_timestamp on day 1 (Jan 2 1970 00:00:05 IST) must never match.
        assert!(
            !close_field_is_todays_with(&make_mcx_tick(0, 86_400, 5), false),
            "zero exchange_timestamp must return false even on rx_day == 1"
        );
        // Wave 49 L2312 Case A (LHS false, RHS true — kills `&& -> ||`):
        // winter ts = 2026-12-14 23:54:59, rx = 2026-12-16 00:00:05 (ts_day + 2 == rx_day, own == None) -> false.
        let winter_prev_u32 = u32::try_from(winter_day - 86_400).expect("u32");
        assert!(
            !close_field_is_todays_with(
                &make_mcx_tick(
                    winter_prev_u32 + MCX_CLOSE_WINTER_SECS_OF_DAY_IST - 1,
                    winter_next,
                    5
                ),
                false
            ),
            "two-day-old winter MCX near-close tick (ts_day + 2 == rx_day) must return false (kills && -> ||)"
        );

        // 3. Kill Wave 47 mutant L2788 (> -> >= in bucket_sign_baseline: prev_day_close > 0.0).
        let mut prev_bar = LiveCandleState::empty();
        prev_bar.bucket_start_ist_secs = DAY + 32_400; // same IST day, e.g. 09:00 pre-open
        prev_bar.close = 2_843.90;
        let nse_first_m1 = DAY + 33_300; // 09:15 IST
        let mcx_first_m1 = DAY + 32_400; // 09:00 IST
        assert!(
            (bucket_sign_baseline(&prev_bar, TfIndex::M1, nse_first_m1, 0.0, 1) - 2_843.90).abs()
                < 1e-9,
            "prev_day_close == 0.0 on first bucket must fall back to prev_bar.close (kills > -> >=)"
        );
        assert!(
            (bucket_sign_baseline(&prev_bar, TfIndex::M1, nse_first_m1, -1.0, 1) - 2_843.90).abs()
                < 1e-9,
            "negative prev_day_close must fall back to prev_bar.close"
        );
        assert!(
            (bucket_sign_baseline(&prev_bar, TfIndex::M1, nse_first_m1, 2_827.0, 1) - 2_827.0)
                .abs()
                < 1e-9,
            "positive prev_day_close must override prev_bar.close on first session bucket"
        );
        assert!(
            (bucket_sign_baseline(
                &prev_bar,
                TfIndex::M1,
                mcx_first_m1,
                0.0,
                EXCHANGE_SEGMENT_MCX_COMM
            ) - 2_843.90)
                .abs()
                < 1e-9,
            "MCX prev_day_close == 0.0 must fall back to same-day prev_bar.close"
        );
    }

    #[test]
    fn test_wave49_store_candle_session_open_cache_generation_and_overflow() {
        let _cache_guard = SESSION_OPEN_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        invalidate_candle_session_open_cache();
        let gen_now = CANDLE_SESSION_OPEN_GENERATION.load(std::sync::atomic::Ordering::Acquire);
        assert_eq!(
            CANDLE_SESSION_OPEN_CACHE.load(std::sync::atomic::Ordering::Acquire),
            0
        );

        // (1) Current generation writes exact packed bits to CANDLE_SESSION_OPEN_CACHE
        //     (kills both `== -> !=` on pre-store generation check and `!= -> ==` on post-store scrub).
        let expected = pack_session_open(
            gen_now,
            SYNTHETIC_CACHE_TEST_IST_DAY,
            Some(33_300),
            Some(64_800),
            true,
        )
        .expect("pack");
        store_candle_session_open_cache(
            gen_now,
            SYNTHETIC_CACHE_TEST_IST_DAY,
            Some(33_300),
            Some(64_800),
            true,
        );
        assert_eq!(
            CANDLE_SESSION_OPEN_CACHE.load(std::sync::atomic::Ordering::Acquire),
            expected,
            "current-generation store must populate CANDLE_SESSION_OPEN_CACHE with exact packed bits"
        );

        // (2) Stale generation leaves cache at 0.
        invalidate_candle_session_open_cache();
        let gen_after = CANDLE_SESSION_OPEN_GENERATION.load(std::sync::atomic::Ordering::Acquire);
        store_candle_session_open_cache(
            gen_after.wrapping_sub(1),
            SYNTHETIC_CACHE_TEST_IST_DAY,
            Some(33_300),
            None,
            true,
        );
        assert_eq!(
            CANDLE_SESSION_OPEN_CACHE.load(std::sync::atomic::Ordering::Acquire),
            0,
            "stale-generation store must leave CANDLE_SESSION_OPEN_CACHE at 0"
        );

        // (3) Overflowing ist_day = 1 << 18 fails pack_session_open and leaves cache at 0.
        store_candle_session_open_cache(gen_after, 1 << 18, Some(33_300), None, true);
        assert_eq!(
            CANDLE_SESSION_OPEN_CACHE.load(std::sync::atomic::Ordering::Acquire),
            0,
            "overflowing ist_day must leave CANDLE_SESSION_OPEN_CACHE at 0"
        );
    }
}

#[cfg(test)]
use tests::days_first_session_bucket_start_for_open;
#[cfg(test)]
pub(crate) use tests::is_days_first_session_bucket;
