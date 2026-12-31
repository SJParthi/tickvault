//! Synthetic tick-loss detector for the Dhan live feed.
//!
//! # Why this module exists, and what it is NOT
//!
//! The Dhan India market-data feed carries **no sequence number**. An
//! exhaustive search of the 29-file operator-supplied documentation pack
//! found no sequence field, no ordering guarantee, no conflation statement
//! and no replay mechanism. The only sequence-like field, on depth-20, is
//! documented verbatim as *"Message Sequence (to be ignored)"*, and the
//! equivalent bytes on depth-200 carry a row count rather than a counter.
//!
//! Consequently **a missed packet is undetectable at the protocol level.**
//! There is no counter to compare against. This module therefore does not
//! *detect* loss — it **infers** it, from four weak signals carried by the
//! payload itself:
//!
//! | Signal | What it can show | Strength |
//! |---|---|---|
//! | Last-traded-time monotonicity | LTT moving backwards proves reordering or a stale packet | **Strong** — a backward step cannot happen on a correctly-ordered stream |
//! | Cumulative-volume deltas | An implausibly large jump is *consistent with* missed ticks | **Weak** — see the conflation caveat below |
//! | Open-interest deltas | Activity/liveness only | **None for loss** — see below |
//! | Per-instrument silence | A stream that stopped relative to its own history | **Medium** — needs a per-instrument baseline, not a global threshold |
//!
//! ## What this CANNOT prove
//!
//! * It cannot prove zero loss. Absence of an anomaly is not evidence that
//!   nothing was dropped — a conflated feed can silently swallow updates and
//!   leave every one of these signals looking perfectly healthy.
//! * It cannot count how many packets were lost. `SuspectedVolumeGap` reports
//!   a delta, not a packet count.
//! * It cannot distinguish vendor-side conflation (upstream, before the bytes
//!   reach us) from transport loss (our socket). Both look identical here.
//! * It cannot distinguish a cumulative-volume counter reset (session
//!   rollover) from a `u32` wraparound or from corruption. All three surface
//!   as [`VolumeVerdict::Regressed`], and the caller is handed both values.
//!
//! The only ground truth available for the Dhan lane remains the daily REST
//! cross-verification. This module is an early-warning sensor, not a proof.
//!
//! ## The conflation caveat — why volume jumps are NOT loss
//!
//! The feed is conflated at roughly one full-image update per second per
//! symbol. A single update therefore *legitimately* carries the aggregate of
//! every trade in that second. **A large volume delta is the normal case, not
//! evidence of loss.** This is why the volume signal fires only above a
//! deliberately high multiple of the instrument's own learned delta, is
//! flagged as weak, and must never be treated as equivalent to a backward-LTT
//! finding.
//!
//! ## Why open interest carries no loss information
//!
//! Open interest legitimately moves in **both** directions — it falls whenever
//! positions are closed. Applying "monotonic delta" reasoning to OI, as one
//! would to volume, would manufacture false positives on every position
//! unwind. This module therefore tracks OI purely as an **activity/liveness**
//! signal and explicitly declines to derive loss from its direction. Recorded
//! plainly rather than implemented incorrectly.
//!
//! ## Not crying wolf
//!
//! A detector that pages on legitimate quiet is worse than no detector,
//! because it trains the operator to ignore it. Three mechanisms guard
//! against that:
//!
//! 1. **Per-instrument baselines, never a global threshold.** Each instrument
//!    learns its own mean inter-arrival interval, so an index ticking every
//!    200 ms and a far-month option ticking every 4 minutes are each judged
//!    against themselves.
//! 2. **Sparse-instrument classification.** An instrument whose learned
//!    baseline exceeds [`DEFAULT_SPARSE_BASELINE_MILLIS`] is marked
//!    [`SilenceReport::sparse`]. Callers exclude sparse instruments from
//!    alarm counting while retaining per-instrument visibility — the same
//!    treatment the house already applies to non-nearest-month futures and
//!    INDIA VIX (`daily-universe-scope-expansion-2026-05-27.md` §36.4, which
//!    excludes those from the SLO silent count and the silent-instruments
//!    gauge while keeping them seeded for per-instrument visibility).
//! 3. **Warmup.** No silence verdict is emitted until an instrument has
//!    contributed [`DetectorConfig::baseline_warmup_samples`] intervals, so a
//!    freshly-subscribed instrument cannot page during its first quiet spell.
//!
//! Whole-second LTT stamps mean **repeated timestamps are the common case**,
//! not an edge case: [`LttVerdict::Repeated`] is explicitly a healthy verdict.
//!
//! ## Complexity and allocation
//!
//! * [`TickGapDetector::observe`] — **O(1)** average, **allocation-free**.
//!   One hash lookup into a pre-sized index, then an in-place mutation of a
//!   pre-allocated slot. Both the slot array and the index are sized once at
//!   construction; when they are full the detector **fails closed** (refuses
//!   and counts) rather than growing, so allocation on this path is
//!   impossible by construction rather than merely unlikely.
//! * [`TickGapDetector::observe_tracked`] — the same update for an
//!   instrument that already holds a slot; it never assigns one. **O(1)**
//!   average, allocation-free. A WAL replay uses it so frames from earlier
//!   sessions cannot fill the table ahead of the live subscribe set.
//! * [`TickGapDetector::scan_silence`] — **O(n) in tracked instruments, NOT
//!   O(1)**. Stated plainly rather than relabelled. The constraint is that a
//!   silence sweep is inherently a question about every instrument at once,
//!   so no per-instrument-keyed structure answers it in constant time. The
//!   chosen alternative is to keep it strictly off the per-tick path: it is a
//!   cold-path call intended for a background task on a multi-second cadence,
//!   it walks a contiguous slice (cache-friendly), and it allocates nothing —
//!   results are pushed to a caller-supplied sink.
//! * Every other accessor is O(1).
//!
//! ## Time source
//!
//! Callers supply `now_millis` from a **monotonic** clock. A wall clock must
//! not be used: a time-synchronisation step backwards would make every
//! instrument appear to have ticked in the future, and a step forwards would
//! make the entire universe appear silent at once. All arithmetic here is
//! saturating, so a violated contract degrades to a clamped value rather than
//! a panic — but it will still produce nonsense, so the contract stands.
//!
//! Composite `(security_id, exchange_segment)` keying per I-P1-11 —
//! `security_id` alone is not unique across segments.

use std::collections::HashMap;

use tickvault_common::error_code::ErrorCode;
use tickvault_common::tick_types::ParsedTick;
use tickvault_common::types::ExchangeSegment;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Composite instrument key per I-P1-11. `security_id` alone is BANNED as a
/// key — Dhan reuses numeric ids across segments.
pub type InstrumentKey = (u64, ExchangeSegment);

/// Error code a caller should tag when reporting a confirmed gap.
///
/// Reuses the existing `RISK-GAP-03` variant (documented in
/// `.claude/rules/project/gap-enforcement.md` "RISK-GAP-03: Tick Gap
/// Detection"). This module deliberately performs no logging of its own — it
/// returns verdicts and lets the wiring layer decide severity and delivery.
pub const TICK_GAP_ERROR_CODE: ErrorCode = ErrorCode::RiskGapTickGap;

/// EWMA smoothing shift: the new sample carries `1/2^SHIFT` of the weight.
const EWMA_SHIFT: u32 = 3;
/// EWMA divisor derived from [`EWMA_SHIFT`].
const EWMA_DIVISOR: u64 = 1 << EWMA_SHIFT;

/// Floor below which silence is never reported, however chatty an instrument
/// normally is. Prevents a 200 ms-cadence index from paging after 2 seconds.
pub const DEFAULT_SILENCE_FLOOR_MILLIS: u64 = 30_000;

/// Silence is reported once an instrument has been quiet for this multiple of
/// its own learned inter-arrival baseline.
pub const DEFAULT_SILENCE_MULTIPLIER: u64 = 10;

/// Intervals an instrument must contribute before any silence verdict is
/// emitted for it.
pub const DEFAULT_BASELINE_WARMUP_SAMPLES: u32 = 8;

/// A learned baseline at or above this is a legitimately-sparse instrument
/// (far-month options, INDIA VIX). Such instruments are flagged
/// [`SilenceReport::sparse`] so callers can exclude them from alarm counting
/// while keeping per-instrument visibility (§36.4 precedent).
pub const DEFAULT_SPARSE_BASELINE_MILLIS: u64 = 30_000;

/// A cumulative-volume delta above this multiple of the instrument's learned
/// delta is flagged as a *suspected* gap. Deliberately high: the feed is
/// conflated, so large deltas are normal.
pub const DEFAULT_VOLUME_JUMP_MULTIPLIER: u64 = 20;

/// Live lane (plan PR AL-5, 2026-11-06; extended to `BSE_FNO` in Wave 46,
/// 2026-12-27): an `NSE_FNO` or `BSE_FNO` contract seeded or first seen
/// (whichever came first) in the last this-many milliseconds does not count
/// toward `RISK-GAP-03` ([`SilenceReport::warming_up`]); its verdict is still
/// reported raw. Indices (`IDX_I`, including BSE SENSEX `51`) and cash stocks
/// (`NSE_EQ`) never warm up, so the dead-class rollup is not delayed after a
/// mid-session restart. Measured 5 and 6 Nov: the ~09:08 IST late attach of
/// ~22,000 stock options paged `RISK-GAP-03` at ~09:17 for 97 sparse contracts
/// whose cadence had been learned from the first few post-subscribe packets.
pub const LIVE_ATTACH_WARMUP_MILLIS: u64 = 600_000;

/// Live lane (plan PR AL-5; extended to `BSE_FNO` in Wave 46, 2026-12-27):
/// the learned cadence of an `NSE_FNO` or `BSE_FNO` contract is floored at
/// this many milliseconds when its silence is judged, so its silence ceiling
/// is at least 10 × 60 s = 600 s, and a contract that has ticked is judged
/// sparse on the floored cadence ([`SilenceReport::alarm_sparse`]).
///
/// MEASURED live 2026-11-06 (10:00 to 11:00 IST, about 10,329 stock option
/// contracts, ticks plus repeat quotes): median 207 packets an hour (about
/// 17 s apart), p10 107 an hour (about 34 s), and the quietest contracts sent
/// 2 packets in the whole hour. A silence ceiling cannot be set below those
/// gaps, and the learned cadence only learns a long gap when the packet
/// ending it arrives. So in the live lane a derivative contract (`NSE_FNO` or
/// `BSE_FNO`) that has ticked NEVER counts toward `RISK-GAP-03` through
/// silence; only a seeded contract that sends nothing at all (not even its
/// subscribe snapshot) past the warmup still counts. The raw `sparse` flag
/// keeps the learned cadence for the class rollup.
pub const LIVE_FNO_CADENCE_FLOOR_MILLIS: u64 = 60_000;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Tunables for the detector. `Copy` so it costs nothing to pass around.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetectorConfig {
    /// Silence is never reported below this many milliseconds.
    pub silence_floor_millis: u64,
    /// Multiple of the learned baseline at which silence is reported.
    pub silence_multiplier: u64,
    /// Intervals required before silence verdicts are emitted.
    pub baseline_warmup_samples: u32,
    /// Learned baseline at or above which an instrument counts as sparse.
    pub sparse_baseline_millis: u64,
    /// Multiple of the learned volume delta that raises a suspected gap.
    pub volume_jump_multiplier: u64,
    /// An `NSE_FNO` or `BSE_FNO` contract seeded within this many milliseconds
    /// of a scan is reported `Warming`, whatever its other state. `0` = off.
    pub attach_warmup_millis: u64,
    /// Floor applied to an `NSE_FNO` or `BSE_FNO` contract's learned cadence
    /// when its silence ceiling is computed. `0` = off.
    pub fno_cadence_floor_millis: u64,
}

impl Default for DetectorConfig {
    fn default() -> Self {
        Self {
            silence_floor_millis: DEFAULT_SILENCE_FLOOR_MILLIS,
            silence_multiplier: DEFAULT_SILENCE_MULTIPLIER,
            baseline_warmup_samples: DEFAULT_BASELINE_WARMUP_SAMPLES,
            sparse_baseline_millis: DEFAULT_SPARSE_BASELINE_MILLIS,
            volume_jump_multiplier: DEFAULT_VOLUME_JUMP_MULTIPLIER,
            attach_warmup_millis: 0,
            fno_cadence_floor_millis: 0,
        }
    }
}

impl DetectorConfig {
    /// The live Dhan lane's tunables (plan PR AL-5, 2026-11-06; Wave 46,
    /// 2026-12-27): the defaults plus a [`LIVE_ATTACH_WARMUP_MILLIS`] warmup
    /// after each seed and a [`LIVE_FNO_CADENCE_FLOOR_MILLIS`] cadence floor,
    /// both for `NSE_FNO` and `BSE_FNO` derivative contracts only. Index
    /// (`IDX_I`, including BSE SENSEX `51`) and cash (`NSE_EQ`) instruments
    /// are judged exactly as by [`Default`], from their first scan.
    #[must_use]
    pub fn live_lane() -> Self {
        Self {
            attach_warmup_millis: LIVE_ATTACH_WARMUP_MILLIS,
            fno_cadence_floor_millis: LIVE_FNO_CADENCE_FLOOR_MILLIS,
            ..Self::default()
        }
    }

    /// The learned cadence used to judge `segment`'s silence: the raw
    /// cadence, floored at [`Self::fno_cadence_floor_millis`] for `NSE_FNO`,
    /// `BSE_FNO`, and `MCX_COMM` derivative contracts. Index (`IDX_I`) and cash
    /// (`NSE_EQ`) instruments remain un-floored. O(1), pure.
    #[must_use]
    pub fn judged_cadence_millis(&self, segment: ExchangeSegment, learned_millis: u64) -> u64 {
        if matches!(
            segment,
            ExchangeSegment::NseFno | ExchangeSegment::BseFno | ExchangeSegment::McxComm
        ) {
            learned_millis.max(self.fno_cadence_floor_millis)
        } else {
            learned_millis
        }
    }

    /// `true` while an `NSE_FNO`, `BSE_FNO`, or `MCX_COMM` contract seeded at
    /// `attached_millis` is still inside its warmup at `now_millis`. Only
    /// `NSE_FNO`, `BSE_FNO`, and `MCX_COMM` warm up: the 2026-11-06 pages were
    /// late-attached stock options (and Wave 46 `BSE_FNO` SENSEX futures plus
    /// Wave 47 `MCX_COMM` commodity derivatives follow the same late-attach /
    /// far-month sparsity contract), while an index (`IDX_I`, including BSE
    /// SENSEX `51`) or a cash stock (`NSE_EQ`) left unjudged for 10 minutes
    /// would delay the dead-class rollup after a mid-session restart. O(1), pure.
    #[must_use]
    pub fn in_attach_warmup(
        &self,
        segment: ExchangeSegment,
        attached_millis: Option<u64>,
        now_millis: u64,
    ) -> bool {
        matches!(
            segment,
            ExchangeSegment::NseFno | ExchangeSegment::BseFno | ExchangeSegment::McxComm
        ) && attached_millis
            .is_some_and(|at| now_millis.saturating_sub(at) < self.attach_warmup_millis)
    }
}

/// Segment-aware session end (IST seconds of day, exclusive) for silence
/// evaluation on IST `date` (Wave 47 Choice B; Wave 51 weekend FullDay cap).
///
/// `ExchangeSegment::McxComm` stays open until
/// [`tickvault_common::session_window::mcx_close_secs_of_day_ist`] (`23:30 IST`
/// summer / `23:55 IST` winter) on weekdays, and closes at
/// [`tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST`] (`15:45 IST`)
/// on weekends (e.g. Union Budget Saturday/Sunday when US COMEX/NYMEX is closed);
/// all NSE/BSE segments end at `TICK_PERSIST_END_SECS_OF_DAY_IST` (`15:45 IST`).
/// O(1), pure, zero allocation.
#[inline]
#[must_use]
pub fn segment_session_end_secs_ist(segment: ExchangeSegment, date: chrono::NaiveDate) -> u32 {
    if matches!(segment, ExchangeSegment::McxComm)
        && !tickvault_common::market_hours::is_weekend_date(date)
    {
        tickvault_common::session_window::mcx_close_secs_of_day_ist(date)
    } else {
        tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST
    }
}

// ---------------------------------------------------------------------------
// Verdicts — pure, exhaustively testable
// ---------------------------------------------------------------------------

/// Outcome of comparing a tick's last-traded-time against the previous one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LttVerdict {
    /// No prior observation for this instrument.
    FirstSight,
    /// Timestamp went backwards — reordering, or a stale/replayed packet.
    /// This is the strongest loss-adjacent signal available on this feed.
    Backward {
        /// How far back, in seconds.
        by_secs: u32,
    },
    /// Same whole second as the previous tick. **Healthy and common** — the
    /// feed stamps at one-second granularity.
    Repeated,
    /// Timestamp advanced normally.
    Advanced {
        /// How far forward, in seconds.
        by_secs: u32,
    },
}

impl LttVerdict {
    /// True only for a backward step. `Repeated` is explicitly healthy.
    #[must_use]
    pub fn is_anomalous(self) -> bool {
        matches!(self, Self::Backward { .. })
    }
}

/// Outcome of comparing cumulative day volume against the previous tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeVerdict {
    /// No prior observation for this instrument.
    FirstSight,
    /// Cumulative volume unchanged — no trade since the last update.
    Unchanged,
    /// Volume advanced by a plausible amount.
    Advanced {
        /// Delta since the previous tick.
        delta: u32,
    },
    /// Cumulative volume DECREASED. Consistent with a session reset, a `u32`
    /// wraparound, or corruption — this module cannot tell which, and says so
    /// by handing back both values.
    Regressed {
        /// Previously observed cumulative volume.
        previous: u32,
        /// Newly observed cumulative volume.
        current: u32,
    },
    /// Volume advanced far above this instrument's learned delta. **Weak**
    /// evidence: the feed is conflated, so large jumps are normal.
    SuspectedGap {
        /// Delta since the previous tick.
        delta: u32,
        /// Learned per-tick delta this was judged against.
        baseline: u64,
    },
}

impl VolumeVerdict {
    /// True for a regression or a suspected gap. Callers must weight
    /// `SuspectedGap` as weak evidence — see the module docs.
    #[must_use]
    pub fn is_anomalous(self) -> bool {
        matches!(self, Self::Regressed { .. } | Self::SuspectedGap { .. })
    }
}

/// Outcome of comparing open interest against the previous tick.
///
/// Deliberately carries **no** loss semantics: OI legitimately falls when
/// positions close, so its direction proves nothing about missed packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OiVerdict {
    /// No prior observation for this instrument.
    FirstSight,
    /// Open interest unchanged.
    Unchanged,
    /// Open interest moved. Direction is informational only.
    Changed {
        /// Previous open interest.
        previous: u32,
        /// Current open interest.
        current: u32,
    },
}

/// Per-instrument silence classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilenceVerdict {
    /// Instrument was seeded (subscribed) but has never produced a tick. This
    /// is the only way an entirely-lost stream becomes visible, since a
    /// never-arriving stream leaves no payload to reason about.
    NeverTicked,
    /// Too few intervals observed to judge. No alarm.
    Warming,
    /// Within its own expected cadence.
    Live,
    /// Quiet for longer than its own baseline predicts.
    Exceeded,
}

// ---------------------------------------------------------------------------
// Pure decision functions
// ---------------------------------------------------------------------------

/// Integer EWMA update — deterministic, allocation-free, no floating point.
///
/// Returns `sample` when `previous` is zero (bootstrap). Otherwise moves
/// `previous` one step of `1/D` toward `sample`, with `D = 2^EWMA_SHIFT`,
/// rounding to nearest.
///
/// The delta is divided BEFORE it is applied, rather than computing the
/// algebraically-equivalent `(previous * (D-1) + sample) / D`. That form
/// overflows for large inputs, and saturating it collapses the result to
/// `u64::MAX / D` — a silently wrong answer rather than a clamped one. This
/// form cannot overflow at any input, so the result is always inside
/// `[min(previous, sample), max(previous, sample)]`.
///
/// Honest limitation: with integer truncation the average cannot converge
/// closer than roughly `D` units to the true mean, so at values below ~8 it
/// can sit one unit off. Irrelevant for millisecond intervals (typically in
/// the hundreds or thousands) and recorded rather than hidden.
#[must_use]
pub fn ewma_update(previous: u64, sample: u64) -> u64 {
    if previous == 0 {
        return sample;
    }
    if sample >= previous {
        previous.saturating_add(scaled_step(sample - previous))
    } else {
        previous.saturating_sub(scaled_step(previous - sample))
    }
}

/// `round(delta / D)` without ever overflowing.
///
/// The obvious `(delta + D/2) / D` overflows for `delta` near `u64::MAX` —
/// which is exactly how the previous revision of this function panicked under
/// the workspace's `overflow-checks`. Shifting first and adding the rounding
/// bit afterwards is total over the whole domain.
#[inline]
fn scaled_step(delta: u64) -> u64 {
    let quotient = delta >> EWMA_SHIFT;
    let remainder = delta & (EWMA_DIVISOR - 1);
    quotient + u64::from(remainder >= EWMA_DIVISOR / 2)
}

/// Classifies a last-traded-time transition. O(1), pure.
#[must_use]
pub fn classify_ltt(previous: Option<u32>, current: u32) -> LttVerdict {
    match previous {
        None => LttVerdict::FirstSight,
        Some(prev) if current < prev => LttVerdict::Backward {
            by_secs: prev.saturating_sub(current),
        },
        Some(prev) if current == prev => LttVerdict::Repeated,
        Some(prev) => LttVerdict::Advanced {
            by_secs: current.saturating_sub(prev),
        },
    }
}

/// Classifies a cumulative-volume transition. O(1), pure.
///
/// `baseline` is the instrument's learned per-tick delta; `warm` says whether
/// enough samples exist to trust it. A suspected gap is raised only when the
/// baseline is warm and non-zero, so a cold or idle instrument can never
/// produce one.
#[must_use]
pub fn classify_volume(
    previous: Option<u32>,
    current: u32,
    baseline: u64,
    multiplier: u64,
    warm: bool,
) -> VolumeVerdict {
    let Some(prev) = previous else {
        return VolumeVerdict::FirstSight;
    };
    if current < prev {
        return VolumeVerdict::Regressed {
            previous: prev,
            current,
        };
    }
    if current == prev {
        return VolumeVerdict::Unchanged;
    }
    let delta = current.saturating_sub(prev);
    if warm && baseline > 0 {
        let ceiling = baseline.saturating_mul(multiplier);
        if u64::from(delta) > ceiling {
            return VolumeVerdict::SuspectedGap { delta, baseline };
        }
    }
    VolumeVerdict::Advanced { delta }
}

/// Classifies an open-interest transition. O(1), pure.
///
/// Direction is informational only — see the module docs on why OI carries no
/// loss information.
#[must_use]
pub fn classify_oi(previous: Option<u32>, current: u32) -> OiVerdict {
    match previous {
        None => OiVerdict::FirstSight,
        Some(prev) if prev == current => OiVerdict::Unchanged,
        Some(prev) => OiVerdict::Changed {
            previous: prev,
            current,
        },
    }
}

/// Classifies silence against an instrument's own baseline. O(1), pure.
///
/// Returns the verdict and the expected-quiet ceiling it was judged against,
/// so callers can render "silent 412s, expected under 90s" without recomputing.
///
/// `ever_ticked` and `samples` are deliberately separate inputs.
/// [`SilenceVerdict::NeverTicked`] means literally zero ticks — the seeded
/// instrument whose stream never arrived at all. `samples` counts *intervals*,
/// so an instrument that ticked exactly once has ticked but has contributed no
/// interval and therefore has no baseline to be judged against.
///
/// Honest blind spot: that single-tick-then-silent instrument is classified
/// [`SilenceVerdict::Warming`] and never alarms. Judging it against the bare
/// floor instead was considered and rejected — a legitimately sparse contract
/// whose second tick is minutes away would page every session open, which is
/// exactly the crying-wolf failure this module exists to avoid. The stronger
/// dead-stream signal (seeded, zero ticks) remains fully covered.
#[must_use]
pub fn classify_silence(
    baseline_millis: u64,
    samples: u32,
    silent_millis: u64,
    ever_ticked: bool,
    config: &DetectorConfig,
) -> (SilenceVerdict, u64) {
    let expected = baseline_millis
        .saturating_mul(config.silence_multiplier)
        .max(config.silence_floor_millis);
    if !ever_ticked {
        return (SilenceVerdict::NeverTicked, expected);
    }
    if samples < config.baseline_warmup_samples {
        return (SilenceVerdict::Warming, expected);
    }
    if silent_millis > expected {
        (SilenceVerdict::Exceeded, expected)
    } else {
        (SilenceVerdict::Live, expected)
    }
}

// ---------------------------------------------------------------------------
// Observation + assessment
// ---------------------------------------------------------------------------

/// One tick's worth of input to the detector. `Copy`, fixed size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickObservation {
    /// Composite instrument key per I-P1-11.
    pub key: InstrumentKey,
    /// Exchange last-traded-time, epoch seconds (whole-second granularity).
    pub ltt_epoch_secs: u32,
    /// Cumulative day volume.
    pub volume: u32,
    /// Open interest.
    pub open_interest: u32,
    /// Receive time from a **monotonic** clock, in milliseconds.
    pub recv_monotonic_millis: u64,
}

impl TickObservation {
    /// Builds an observation from a parsed tick.
    ///
    /// Returns `None` for a wire segment code the shared enum does not map
    /// (code 6 is the documented gap; anything above 8 is undefined). The
    /// caller counts and discards rather than guessing a segment, because a
    /// guessed segment would corrupt the composite key.
    #[must_use]
    pub fn from_parsed_tick(tick: &ParsedTick, recv_monotonic_millis: u64) -> Option<Self> {
        let segment = ExchangeSegment::from_byte(tick.exchange_segment_code)?;
        Some(Self {
            key: (tick.security_id, segment),
            ltt_epoch_secs: tick.exchange_timestamp,
            volume: tick.volume,
            open_interest: tick.open_interest,
            recv_monotonic_millis,
        })
    }
}

/// Per-tick assessment returned by [`TickGapDetector::observe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickAssessment {
    /// Last-traded-time verdict.
    pub ltt: LttVerdict,
    /// Cumulative-volume verdict.
    pub volume: VolumeVerdict,
    /// Open-interest verdict (informational).
    pub oi: OiVerdict,
    /// True when the detector had no capacity left and dropped this
    /// observation. Fail-closed and countable — never silent.
    pub refused: bool,
}

impl TickAssessment {
    /// True when any signal suggests missed packets.
    ///
    /// Weighting is the caller's job: a [`LttVerdict::Backward`] is strong
    /// evidence, a [`VolumeVerdict::SuspectedGap`] is weak.
    #[must_use]
    pub fn suspects_loss(self) -> bool {
        self.ltt.is_anomalous() || self.volume.is_anomalous()
    }

    /// True when the detector could not record this observation at all.
    #[must_use]
    pub fn was_refused(self) -> bool {
        self.refused
    }
}

/// One instrument's silence assessment, pushed to the caller's sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SilenceReport {
    /// Composite instrument key per I-P1-11.
    pub key: InstrumentKey,
    /// How long since this instrument last produced a tick, in milliseconds.
    /// For a never-ticked instrument, time since it was seeded.
    pub silent_millis: u64,
    /// Quiet ceiling this was judged against.
    pub expected_millis: u64,
    /// Learned mean inter-arrival interval, in milliseconds.
    pub baseline_millis: u64,
    /// Intervals contributed so far.
    pub samples: u32,
    /// The verdict.
    pub verdict: SilenceVerdict,
    /// Legitimately-sparse instrument (far-month option, INDIA VIX class).
    /// Excluded from alarm counting; visibility retained (§36.4 precedent).
    /// Read from the RAW learned cadence.
    pub sparse: bool,
    /// Inside the live lane's attach warmup (an `NSE_FNO` or `BSE_FNO`
    /// contract seeded or first seen in the last [`LIVE_ATTACH_WARMUP_MILLIS`];
    /// plan PR AL-5, Wave 46). Gates only [`Self::counts_toward_alarm`];
    /// `verdict` is not rewritten.
    pub warming_up: bool,
    /// [`Self::sparse`] judged on the cadence the silence ceiling uses (the
    /// `NSE_FNO` / `BSE_FNO` floor in the live lane) for an instrument that
    /// has ticked. Gates only [`Self::counts_toward_alarm`]. Equal to `sparse`
    /// under the default config.
    pub alarm_sparse: bool,
}

impl SilenceReport {
    /// True when this report should increment an operator-facing alarm count
    /// (RISK-GAP-03).
    ///
    /// Sparse instruments are visible but never counted — that exclusion is
    /// what keeps the detector from crying wolf on legitimately quiet
    /// contracts. A contract inside its attach warmup is not counted either.
    /// Both are read from the alarm-only fields; `verdict` and `sparse` stay
    /// raw for the other readers (subscribe reconcile, the class rollup).
    #[must_use]
    pub fn counts_toward_alarm(self) -> bool {
        !self.alarm_sparse
            && !self.warming_up
            && matches!(
                self.verdict,
                SilenceVerdict::Exceeded | SilenceVerdict::NeverTicked
            )
    }
}

// ---------------------------------------------------------------------------
// Per-instrument state
// ---------------------------------------------------------------------------

/// Fixed-size per-instrument state. `Copy`, no heap, no growth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InstrumentState {
    key: InstrumentKey,
    used: bool,
    /// Wave 53 (Quote 73): `true` for seeded far-expiry LEAP option contracts
    /// (e.g. 2027–2031 NIFTY expiries) that may legitimately sit untraded for
    /// whole sessions. Keeps raw `verdict == NeverTicked` for class rollup
    /// while setting `alarm_sparse = true` so single-contract `RISK-GAP-03`
    /// Telegram pages never fire on untraded LEAPs.
    far_expiry_option: bool,
    /// `None` until the first real tick.
    last_ltt: Option<u32>,
    last_volume: Option<u32>,
    last_oi: Option<u32>,
    /// Monotonic millis of the last tick, or of seeding when `samples == 0`.
    last_seen_millis: u64,
    /// Learned mean inter-arrival interval, milliseconds.
    interval_ewma_millis: u64,
    /// Learned mean per-tick cumulative-volume delta.
    volume_delta_ewma: u64,
    /// Intervals contributed (not ticks — the first tick yields no interval).
    samples: u32,
    /// `recv_monotonic_millis` of the last tick whose cumulative volume
    /// ROSE (a trade), 0 = none seen. Read by the depth-200 cross-feed
    /// silence check (scope lock 2026-10-10).
    last_trade_millis: u64,
    /// Monotonic millis of whichever came first: the seed that registered
    /// this instrument, or its first packet. Never moved after it is set.
    /// Drives [`DetectorConfig::attach_warmup_millis`] (plan PR AL-5).
    attached_millis: Option<u64>,
}

impl InstrumentState {
    const EMPTY: Self = Self {
        attached_millis: None,
        key: (0, ExchangeSegment::IdxI),
        used: false,
        far_expiry_option: false,
        last_ltt: None,
        last_volume: None,
        last_oi: None,
        last_seen_millis: 0,
        interval_ewma_millis: 0,
        volume_delta_ewma: 0,
        samples: 0,
        last_trade_millis: 0,
    };
}

// ---------------------------------------------------------------------------
// The detector
// ---------------------------------------------------------------------------

/// Synthetic tick-loss detector.
///
/// Owned by a single consumer task downstream of the capture ring — never by
/// the socket reader itself, which does nothing but append to the write-ahead
/// log and push to the ring. `&mut self` on the update path is deliberate: it
/// buys in-place mutation with no atomics and no locks, and makes every worst
/// case exhaustively testable without concurrency.
#[derive(Debug)]
pub struct TickGapDetector {
    /// Pre-allocated slots. Never grows; never reallocates.
    slots: Box<[InstrumentState]>,
    /// Key to slot index. Pre-sized to `capacity`; never grows.
    index: HashMap<InstrumentKey, u32, ahash::RandomState>,
    /// High-water mark of assigned slots.
    next_slot: u32,
    /// Observations refused because capacity was exhausted. Fail-closed and
    /// loud: a caller that never reads this is the false-OK bug class.
    refused_count: u64,
    config: DetectorConfig,
}

impl TickGapDetector {
    /// Builds a detector sized for `capacity` instruments.
    ///
    /// Both the slot array and the index are allocated once, here. Beyond
    /// `capacity` the detector refuses observations rather than growing, so
    /// no allocation can occur on the update path.
    #[must_use]
    pub fn with_capacity(capacity: usize, config: DetectorConfig) -> Self {
        let mut slots = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            slots.push(InstrumentState::EMPTY);
        }
        Self {
            slots: slots.into_boxed_slice(),
            index: HashMap::with_capacity_and_hasher(capacity, ahash::RandomState::default()),
            next_slot: 0,
            refused_count: 0,
            config,
        }
    }

    /// Registers an instrument before any tick arrives.
    ///
    /// This is what makes an entirely-lost stream visible: an instrument that
    /// never ticks leaves no payload to reason about, so it must be known in
    /// advance to be reported as [`SilenceVerdict::NeverTicked`]. Idempotent.
    /// Returns `false` when capacity is exhausted (fail-closed, counted).
    pub fn seed(&mut self, key: InstrumentKey, now_millis: u64) -> bool {
        match self.slot_for(key) {
            Some(slot) => {
                let state = &mut self.slots[slot as usize];
                if state.samples == 0 && state.last_ltt.is_none() && state.attached_millis.is_none()
                {
                    // The FIRST seed stamps both silence clock and attach warmup;
                    // a re-seed of a still-silent instrument never restarts either.
                    state.last_seen_millis = now_millis;
                    state.attached_millis = Some(now_millis);
                }
                true
            }
            None => false,
        }
    }

    /// Marks an already-seeded instrument as a far-expiry LEAP option
    /// (`far_expiry_option = true`), so it stays raw `NeverTicked` for class
    /// rollup while suppressing false single-contract `RISK-GAP-03` pages.
    ///
    /// O(1) average, allocation-free; no-op when `key` is not seeded.
    pub fn mark_far_expiry(&mut self, key: InstrumentKey) {
        if let Some(&slot) = self.index.get(&key) {
            self.slots[slot as usize].far_expiry_option = true;
        }
    }

    /// Records one tick and returns its assessment.
    ///
    /// **O(1) average, allocation-free.** One hash lookup plus an in-place
    /// slot mutation.
    #[inline]
    pub fn observe(&mut self, obs: TickObservation) -> TickAssessment {
        // The tracked case first, exactly as `observe_tracked` takes it; slot
        // assignment and refusal are out of line (plan ITEM DT, 2026-10-30:
        // the bench measured `observe` on a tracked instrument at about
        // twice `observe_tracked` for the same work).
        if let Some(&slot) = self.index.get(&obs.key) {
            return self.observe_slot(slot, obs);
        }
        self.observe_untracked(obs)
    }

    /// [`Self::observe`] for an instrument with no slot yet: assigns one, or
    /// refuses (counted) when the table is full. O(1) average.
    #[cold]
    #[inline(never)]
    fn observe_untracked(&mut self, obs: TickObservation) -> TickAssessment {
        // `observe` has just missed the index, so no second probe.
        let Some(slot) = self.assign_slot(obs.key) else {
            return TickAssessment {
                ltt: LttVerdict::FirstSight,
                volume: VolumeVerdict::FirstSight,
                oi: OiVerdict::FirstSight,
                refused: true,
            };
        };
        self.observe_slot(slot, obs)
    }

    /// Records one tick ONLY if its instrument already holds a slot; never
    /// assigns a new one. Returns `None` for an untracked instrument, and
    /// that is NOT counted as a refusal: nothing the caller subscribed was
    /// turned away.
    ///
    /// For a write-ahead-log replay (added 2026-10-28). A replay folds frames
    /// from earlier sessions, so with [`Self::observe`] every contract of
    /// every replayed day took a slot it never gave back, and the live
    /// contracts seeded after the replay found the table full. The
    /// subscribe set is what the detector watches; a replayed tick may
    /// refresh an instrument already in it, never add one.
    ///
    /// **O(1) average, allocation-free.** One hash lookup, then the same
    /// in-place update as [`Self::observe`].
    pub fn observe_tracked(&mut self, obs: TickObservation) -> Option<TickAssessment> {
        let slot = *self.index.get(&obs.key)?;
        Some(self.observe_slot(slot, obs))
    }

    /// The in-place update shared by [`Self::observe`] and
    /// [`Self::observe_tracked`]. O(1), allocation-free.
    fn observe_slot(&mut self, slot: u32, obs: TickObservation) -> TickAssessment {
        let warmup = self.config.baseline_warmup_samples;
        let multiplier = self.config.volume_jump_multiplier;
        let state = &mut self.slots[slot as usize];

        let ltt = classify_ltt(state.last_ltt, obs.ltt_epoch_secs);
        let warm = state.samples >= warmup;
        let volume = classify_volume(
            state.last_volume,
            obs.volume,
            state.volume_delta_ewma,
            multiplier,
            warm,
        );
        let oi = classify_oi(state.last_oi, obs.open_interest);

        // Plan PR AL-5 review (2026-11-06): the attach warmup starts at the
        // FIRST of the contract's seed or its first packet. A contract that
        // ticks before its seed step (the 09:08 late attach delivers packets
        // before the idle arm reaches its batch) used to get no warmup at all,
        // because `seed` only stamps a still-silent slot. One compare, O(1).
        if state.attached_millis.is_none() && state.last_ltt.is_none() {
            state.attached_millis = Some(obs.recv_monotonic_millis);
        }

        // Interval baseline. The first tick after seeding yields no interval,
        // so `samples` counts intervals rather than ticks.
        if state.last_ltt.is_some() {
            let interval = obs
                .recv_monotonic_millis
                .saturating_sub(state.last_seen_millis);
            state.interval_ewma_millis = ewma_update(state.interval_ewma_millis, interval);
            state.samples = state.samples.saturating_add(1);
        }

        // Volume-delta baseline. Only a forward move teaches it — a
        // regression would poison the mean with a wraparound-sized value.
        if let VolumeVerdict::Advanced { delta } = volume {
            state.volume_delta_ewma = ewma_update(state.volume_delta_ewma, u64::from(delta));
        }

        // A trade: the cumulative volume rose since the last tick. The first
        // tick (no previous volume) is a snapshot, never evidence of a trade.
        if matches!(state.last_volume, Some(previous) if obs.volume > previous) {
            state.last_trade_millis = state.last_trade_millis.max(obs.recv_monotonic_millis);
        }
        state.last_ltt = Some(obs.ltt_epoch_secs);
        state.last_volume = Some(obs.volume);
        state.last_oi = Some(obs.open_interest);
        // Monotonic contract: never let a backwards-stepping clock rewind the
        // last-seen stamp, which would otherwise inflate every later silence.
        state.last_seen_millis = state.last_seen_millis.max(obs.recv_monotonic_millis);

        TickAssessment {
            ltt,
            volume,
            oi,
            refused: false,
        }
    }

    /// Sweeps every tracked instrument and pushes a report per instrument.
    ///
    /// **O(n) in tracked instruments — NOT O(1).** Cold path only; see the
    /// module docs for the constraint and the chosen mitigation. Allocates
    /// nothing: reports go to the caller's sink. Generic over the sink rather
    /// than boxed, so there is no virtual dispatch.
    pub fn scan_silence<F>(&self, now_millis: u64, mut sink: F)
    where
        F: FnMut(SilenceReport),
    {
        self.scan_silence_slots(now_millis, |_slot, report| sink(report));
    }

    /// [`Self::scan_silence`], also handing the sink each report's slot index
    /// in this detector's dense slot table (2026-11-17).
    ///
    /// The slot lets a caller keep its own per-instrument state in a dense
    /// array indexed by slot instead of a hash probe per report: the drain's
    /// subscribe reconcile does this (`ReconcileSweep::note_at_slot`). A slot
    /// is stable while the instrument stays tracked and is reassigned only by
    /// [`Self::reset_session`], so a caller MUST check the report's key
    /// against what it cached at that slot before trusting the cache.
    ///
    /// Same loop, same reports, same order as `scan_silence` (which wraps
    /// this): **O(n) in tracked instruments**, zero allocation, one extra
    /// `u32` per report. It is [`Self::scan_silence_slot_range`] over every
    /// tracked slot, so there is one copy of the loop body.
    pub fn scan_silence_slots<F>(&self, now_millis: u64, sink: F)
    where
        F: FnMut(u32, SilenceReport),
    {
        let _ = self.scan_silence_slot_range(now_millis, 0, self.next_slot, self.next_slot, sink);
    }

    /// One slice of [`Self::scan_silence_slots`] (plan item US1-D,
    /// 2026-11-24). Visits the slots in `[from, stop)` in ascending order,
    /// where `stop = min(end, tracked slots, from + count)`, and hands the
    /// sink the same `(slot, report)` pairs the full scan hands out for those
    /// slots. Returns where it stopped: `stop`, or `from` when the range is
    /// empty. The caller is done once the return value is at least
    /// `min(end, tracked slots)`.
    ///
    /// Called over consecutive ranges with the same `now_millis` and no
    /// change to the detector in between, the joined output equals one full
    /// scan (proptest
    /// `proptest_scan_silence_slot_range_chunks_equal_the_full_scan`).
    ///
    /// **O(stop - from)** per call, zero allocation, no virtual dispatch.
    pub fn scan_silence_slot_range<F>(
        &self,
        now_millis: u64,
        from: u32,
        end: u32,
        count: u32,
        mut sink: F,
    ) -> u32
    where
        F: FnMut(u32, SilenceReport),
    {
        let stop = end.min(self.next_slot).min(from.saturating_add(count));
        if from >= stop {
            return from;
        }
        // `stop <= next_slot <= slots.len()`, so the range is always in
        // bounds; the empty fallback can never be reached.
        let range = self.slots.get(from as usize..stop as usize).unwrap_or(&[]);
        for (offset, state) in range.iter().enumerate() {
            if !state.used {
                continue;
            }
            // `offset < stop - from`, which fits a `u32`, so the conversion
            // always fits; the saturating fallback can never be reached.
            let slot = from.saturating_add(u32::try_from(offset).unwrap_or(u32::MAX));
            let silent_millis = now_millis.saturating_sub(state.last_seen_millis);
            // Plan PR AL-5 / Wave 46: an NSE_FNO or BSE_FNO cadence is floored
            // before it is judged, and a freshly seeded derivative is not
            // counted toward RISK-GAP-03 during attach warmup. Two compares, no
            // allocation; the scan stays O(n).
            let judged_cadence = self
                .config
                .judged_cadence_millis(state.key.1, state.interval_ewma_millis);
            let (classified, expected_millis) = classify_silence(
                judged_cadence,
                state.samples,
                silent_millis,
                state.last_ltt.is_some(),
                &self.config,
            );
            // The verdict stays RAW: subscribe reconcile and the dead-class
            // rollup read it, and a never-ticked contract rewritten to
            // `Warming` read there as healthy (review, 2026-11-06). The warmup
            // and the floored sparse flag only gate the page
            // (`counts_toward_alarm`).
            let warming_up =
                self.config
                    .in_attach_warmup(state.key.1, state.attached_millis, now_millis);
            let sparse = state.interval_ewma_millis >= self.config.sparse_baseline_millis;
            // A contract that has ticked is judged sparse on its FLOORED
            // cadence: the EWMA learns a long gap only when the packet ending
            // it arrives, so a contract that bursts and then sends 1 to 3
            // packets an hour (measured live 2026-11-06) would otherwise read
            // as a 3 s instrument that went silent. A never-ticked contract
            // keeps the raw flag, so a dead stream still counts.
            // Wave 58 (Quote 73): GIFTNIFTY (`5024`, `IDX_I`) never emits live
            // ticks on Dhan (already exempted in `coverage_report.rs` and
            // `dhan_live_crossverify_boot.rs`). Setting `alarm_sparse = true`
            // keeps `counts_toward_alarm() == false` so `RISK-GAP-03` never
            // false-pages `tv-prod-errcode-data-loss` at 09:16 IST, while
            // preserving raw `NeverTicked` and composite-key isolation for any
            // non-`IDX_I` instrument that shares id `5024`.
            let non_ticking_index = state.key
                == (
                    tickvault_common::constants::GIFTNIFTY_INDEX_SECURITY_ID,
                    ExchangeSegment::IdxI,
                );
            let alarm_sparse = sparse
                || state.far_expiry_option
                || non_ticking_index
                || (state.last_ltt.is_some()
                    && judged_cadence >= self.config.sparse_baseline_millis);
            sink(
                slot,
                SilenceReport {
                    key: state.key,
                    silent_millis,
                    expected_millis,
                    baseline_millis: state.interval_ewma_millis,
                    samples: state.samples,
                    verdict: classified,
                    sparse,
                    warming_up,
                    alarm_sparse,
                },
            );
        }
        stop
    }

    /// Clears all learned state for a new session, retaining capacity.
    ///
    /// Session boundaries reset cumulative volume at the exchange, so carrying
    /// yesterday's counters across would manufacture a regression on the first
    /// tick of every instrument. Retains both allocations.
    pub fn reset_session(&mut self) {
        self.index.clear();
        for slot in self.slots.iter_mut().take(self.next_slot as usize) {
            *slot = InstrumentState::EMPTY;
        }
        self.next_slot = 0;
        self.refused_count = 0;
    }

    /// Resets per-session learned counters (LTT, cumulative volume, OI, EWMA
    /// baselines) for every currently tracked instrument while KEEPING its
    /// slot and index entry seeded at `now_millis`.
    ///
    /// Used on live IST midnight rollover (`roll_trading_day`): subscribed
    /// sockets stay open across midnight, so clearing `index` completely would
    /// lose `NeverTicked` visibility on Day D+1 for instruments that go silent
    /// before their first tick of the new day.
    pub fn reset_session_keep_seeded(&mut self, now_millis: u64) {
        for slot in self.slots.iter_mut().take(self.next_slot as usize) {
            if !slot.used {
                continue;
            }
            let key = slot.key;
            let far_expiry_option = slot.far_expiry_option;
            *slot = InstrumentState::EMPTY;
            slot.key = key;
            slot.used = true;
            slot.far_expiry_option = far_expiry_option;
            slot.last_seen_millis = now_millis;
            slot.attached_millis = Some(now_millis);
        }
        self.refused_count = 0;
    }

    /// Ends a write-ahead-log replay: forgets every tick the replay fed in, so
    /// a seeded instrument reads [`SilenceVerdict::NeverTicked`] until its
    /// first LIVE tick, judged from `now_millis`.
    ///
    /// [`Self::observe_tracked`] marks a tracked instrument as ticked, also for
    /// a frame an earlier process received. Without this, a subscribe the
    /// vendor silently ignored read as "ticked earlier, quiet now" all day.
    ///
    /// Unlike [`Self::reset_session_keep_seeded`] (a new trading day), the
    /// refusal count is KEPT: the instruments refused a slot at the boot seed
    /// are still untracked. Slots and keys are kept by both.
    ///
    /// O(tracked instruments), once per lane start, no allocation.
    pub fn forget_replayed_ticks(&mut self, now_millis: u64) {
        let refused = self.refused_count;
        self.reset_session_keep_seeded(now_millis);
        self.refused_count = refused;
    }

    /// When `key` last traded (its cumulative volume rose), in the
    /// observation's `recv_monotonic_millis` clock. `None` for an untracked
    /// instrument or one not seen trading this session. One hash probe, never
    /// assigns a slot. O(1) average.
    #[must_use]
    pub fn last_trade_millis(&self, key: InstrumentKey) -> Option<u64> {
        let slot = *self.index.get(&key)?;
        self.slots
            .get(slot as usize)
            .map(|state| state.last_trade_millis)
            .filter(|millis| *millis > 0)
    }

    /// Number of instruments currently tracked. O(1).
    #[must_use]
    pub fn tracked_instruments(&self) -> usize {
        self.next_slot as usize
    }

    /// Maximum instruments this detector can track. O(1).
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Observations refused because capacity was exhausted. O(1).
    ///
    /// A non-zero value means the detector is blind to part of the universe —
    /// callers must surface it rather than assume silence means health.
    #[must_use]
    pub fn refused_count(&self) -> u64 {
        self.refused_count
    }

    /// Resolves (or assigns) the slot for a key. O(1) average.
    ///
    /// Returns `None` — fail-closed — when capacity is exhausted, counting the
    /// refusal. Never grows either structure, which is what makes the update
    /// path allocation-free by construction.
    fn slot_for(&mut self, key: InstrumentKey) -> Option<u32> {
        if let Some(slot) = self.index.get(&key) {
            return Some(*slot);
        }
        self.assign_slot(key)
    }

    /// Assigns the next free slot to `key`, which the caller has just found
    /// absent from the index; `None` (counted) when the table is full. One
    /// insert, O(1) average, never grows either structure.
    fn assign_slot(&mut self, key: InstrumentKey) -> Option<u32> {
        if (self.next_slot as usize) >= self.slots.len() {
            self.refused_count = self.refused_count.saturating_add(1);
            return None;
        }
        let slot = self.next_slot;
        self.next_slot = self.next_slot.saturating_add(1);
        let state = &mut self.slots[slot as usize];
        *state = InstrumentState::EMPTY;
        state.key = key;
        state.used = true;
        self.index.insert(key, slot);
        Some(slot)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const NIFTY: InstrumentKey = (13, ExchangeSegment::IdxI);
    const BANKNIFTY: InstrumentKey = (25, ExchangeSegment::IdxI);

    fn detector() -> TickGapDetector {
        TickGapDetector::with_capacity(64, DetectorConfig::default())
    }

    fn obs(key: InstrumentKey, ltt: u32, volume: u32, oi: u32, millis: u64) -> TickObservation {
        TickObservation {
            key,
            ltt_epoch_secs: ltt,
            volume,
            open_interest: oi,
            recv_monotonic_millis: millis,
        }
    }

    /// Drives an instrument past warmup with a steady cadence so silence and
    /// volume baselines are trustworthy.
    fn warm_up(d: &mut TickGapDetector, key: InstrumentKey, cadence_millis: u64, ticks: u32) {
        for i in 1..=ticks {
            let t = u64::from(i) * cadence_millis;
            d.observe(obs(key, 1_000 + i, i * 100, 500, t));
        }
    }

    // ---- plan PR AL-5 (2026-11-06): attach warmup and NSE_FNO cadence floor ----

    const STOCK_OPTION: InstrumentKey = (52_175, ExchangeSegment::NseFno);
    const CASH_STOCK: InstrumentKey = (2_885, ExchangeSegment::NseEquity);

    fn verdict_of(d: &TickGapDetector, key: InstrumentKey, now: u64) -> Option<SilenceReport> {
        let mut found = None;
        d.scan_silence(now, |r| {
            if r.key == key {
                found = Some(r);
            }
        });
        found
    }

    #[test]
    fn test_live_lane_config_keeps_the_defaults_and_adds_the_two_al5_tunables() {
        let live = DetectorConfig::live_lane();
        let base = DetectorConfig::default();
        assert_eq!(live.attach_warmup_millis, LIVE_ATTACH_WARMUP_MILLIS);
        assert_eq!(live.fno_cadence_floor_millis, LIVE_FNO_CADENCE_FLOOR_MILLIS);
        assert_eq!(
            DetectorConfig {
                attach_warmup_millis: 0,
                fno_cadence_floor_millis: 0,
                ..live
            },
            base,
            "every other tunable is the default"
        );
        assert_eq!(
            base.attach_warmup_millis, 0,
            "the default config is unchanged"
        );
        assert_eq!(base.fno_cadence_floor_millis, 0);
    }

    #[test]
    fn test_judged_cadence_millis_floors_only_nse_fno() {
        let live = DetectorConfig::live_lane();
        assert_eq!(
            live.judged_cadence_millis(ExchangeSegment::NseFno, 25_000),
            60_000
        );
        assert_eq!(
            live.judged_cadence_millis(ExchangeSegment::NseFno, 90_000),
            90_000
        );
        assert_eq!(live.judged_cadence_millis(ExchangeSegment::IdxI, 200), 200);
        assert_eq!(
            live.judged_cadence_millis(ExchangeSegment::NseEquity, 1_500),
            1_500
        );
    }

    #[test]
    fn test_in_attach_warmup_ends_after_ten_minutes() {
        let live = DetectorConfig::live_lane();
        let fno = ExchangeSegment::NseFno;
        assert!(live.in_attach_warmup(fno, Some(1_000), 1_000));
        assert!(live.in_attach_warmup(fno, Some(1_000), 1_000 + LIVE_ATTACH_WARMUP_MILLIS - 1));
        assert!(!live.in_attach_warmup(fno, Some(1_000), 1_000 + LIVE_ATTACH_WARMUP_MILLIS));
        assert!(
            !live.in_attach_warmup(fno, None, 5),
            "no recorded start means no warmup"
        );
        assert!(
            !DetectorConfig::default().in_attach_warmup(fno, Some(1_000), 1_000),
            "warmup off by default"
        );
    }

    #[test]
    fn test_in_attach_warmup_never_applies_to_an_index_or_a_cash_stock() {
        let live = DetectorConfig::live_lane();
        for segment in [ExchangeSegment::IdxI, ExchangeSegment::NseEquity] {
            assert!(
                !live.in_attach_warmup(segment, Some(1_000), 1_000),
                "{segment:?} must be judged from its first scan (dead-class rollup)"
            );
        }
    }

    #[test]
    fn test_regression_a_late_attached_sparse_option_is_not_judged_for_ten_minutes() {
        // Regression: 2026-11-06 — the 09:08 late attach paged RISK-GAP-03 at
        // ~09:17 for sparse stock options with a cadence learned from the
        // first post-subscribe packets.
        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        let attach = 1_000_000;
        assert!(d.seed(STOCK_OPTION, attach));
        // A burst: nine packets 3 s apart, then silence.
        for i in 1..=9_u32 {
            let t = attach + u64::from(i) * 3_000;
            d.observe(obs(STOCK_OPTION, 1_000 + i, i * 100, 500, t));
        }
        let last = attach + 27_000;
        // 9 minutes after the attach and 8.5 minutes quiet: warming, so not
        // counted; the verdict itself is reported raw.
        let r = verdict_of(&d, STOCK_OPTION, attach + 540_000).expect("tracked");
        assert!(r.warming_up);
        assert!(!r.counts_toward_alarm());
        // Past the warmup: judged against the 60 s floor, so 10 × 60 s = 600 s.
        let r = verdict_of(&d, STOCK_OPTION, attach + 610_000).expect("tracked");
        assert!(!r.warming_up);
        assert_eq!(
            r.expected_millis, 600_000,
            "the floor, not the 3 s burst, sets the ceiling"
        );
        assert_eq!(
            r.verdict,
            SilenceVerdict::Live,
            "583 s quiet is within 600 s"
        );
        let r = verdict_of(&d, STOCK_OPTION, last + 600_001).expect("tracked");
        assert_eq!(
            r.verdict,
            SilenceVerdict::Exceeded,
            "the raw verdict still reports the stall (reconcile reads it)"
        );
        assert!(
            !r.sparse,
            "the raw sparse flag reads the learned 3 s cadence"
        );
        assert!(
            r.alarm_sparse,
            "judged on the 60 s floor, a stock option that ticked is sparse"
        );
        assert!(
            !r.counts_toward_alarm(),
            "a burst-then-quiet stock option never pages RISK-GAP-03"
        );
    }

    #[test]
    fn test_regression_a_contract_that_ticks_before_its_seed_still_gets_the_warmup() {
        // Regression: 2026-11-06 review — a contract whose first packet came
        // before its seed step never had its warmup start, because `seed`
        // only stamps a still-silent slot.
        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        let first = 2_000_000;
        d.observe(obs(STOCK_OPTION, 5_000, 100, 10, first));
        assert!(d.seed(STOCK_OPTION, first + 30_000), "seed after the tick");
        let r = verdict_of(&d, STOCK_OPTION, first + 60_000).expect("tracked");
        assert!(r.warming_up, "the warmup starts at the first packet");
        // It ends 10 minutes after the FIRST of the two, not after the seed.
        let r = verdict_of(&d, STOCK_OPTION, first + LIVE_ATTACH_WARMUP_MILLIS).expect("tracked");
        assert!(!r.warming_up);
        // An index first seen by a packet still never warms up.
        d.observe(obs(NIFTY, 5_000, 0, 0, first));
        let r = verdict_of(&d, NIFTY, first + 1).expect("tracked");
        assert!(!r.warming_up);
    }

    #[test]
    fn test_warmup_never_rewrites_the_raw_verdict_for_reconcile_and_the_class_rollup() {
        // Review, 2026-11-06: rewriting NeverTicked to Warming made subscribe
        // reconcile and the dead-class rollup read a dead subscribe as healthy.
        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        assert!(d.seed(STOCK_OPTION, 0));
        let r = verdict_of(&d, STOCK_OPTION, 60_000).expect("tracked");
        assert_eq!(r.verdict, SilenceVerdict::NeverTicked, "raw verdict kept");
        assert!(!r.sparse);
        assert!(r.warming_up);
        assert!(!r.counts_toward_alarm(), "only the page is held back");
    }

    #[test]
    fn test_a_one_packet_per_40_minutes_contract_never_counts_toward_risk_gap_03() {
        // MEASURED live 2026-11-06 10:00-11:00 IST: the quietest stock options
        // sent 1 to 3 packets in the whole hour.
        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        const FORTY_MIN: u64 = 40 * 60_000;
        assert!(d.seed(STOCK_OPTION, 0));
        let mut t = 0;
        for i in 0..12_u32 {
            t = u64::from(i) * FORTY_MIN;
            d.observe(obs(STOCK_OPTION, 30_000 + i * 2_400, 100 + i, 10, t));
            // Every scan between packets, at every point in the gap.
            for probe in [t + 1, t + 600_001, t + FORTY_MIN - 1] {
                let r = verdict_of(&d, STOCK_OPTION, probe).expect("tracked");
                assert!(!r.counts_toward_alarm(), "packet {i}, probe {probe}: {r:?}");
            }
        }
        // Its own cadence is learned as sparse.
        let r = verdict_of(&d, STOCK_OPTION, t + 1).expect("tracked");
        assert!(r.samples >= DEFAULT_BASELINE_WARMUP_SAMPLES);
        assert!(r.sparse, "the learned 40-minute cadence is sparse");
        // Even hours of silence after that do not count.
        let r = verdict_of(&d, STOCK_OPTION, t + 6 * FORTY_MIN).expect("tracked");
        assert!(!r.counts_toward_alarm());
    }

    #[test]
    fn test_a_contract_that_only_sent_its_subscribe_snapshot_never_counts() {
        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        assert!(d.seed(STOCK_OPTION, 0));
        d.observe(obs(STOCK_OPTION, 30_000, 0, 10, 5_000));
        for probe in [
            60_000,
            LIVE_ATTACH_WARMUP_MILLIS + 1,
            3_600_000,
            6 * 3_600_000,
        ] {
            let r = verdict_of(&d, STOCK_OPTION, probe).expect("tracked");
            assert_ne!(r.verdict, SilenceVerdict::NeverTicked, "it did tick");
            assert!(!r.counts_toward_alarm(), "probe {probe}: {r:?}");
        }
    }

    #[test]
    fn test_index_and_cash_stocks_are_judged_as_before_from_the_first_scan() {
        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        let mut base = TickGapDetector::with_capacity(4, DetectorConfig::default());
        for det in [&mut d, &mut base] {
            assert!(det.seed(NIFTY, 0));
            assert!(det.seed(CASH_STOCK, 0));
            warm_up(det, NIFTY, 1_000, 20);
            warm_up(det, CASH_STOCK, 2_000, 20);
        }
        // Inside what would be an option's warmup, and well after it: an index
        // and a cash stock read exactly as under the default config.
        for now in [100_000, LIVE_ATTACH_WARMUP_MILLIS + 100_000] {
            for key in [NIFTY, CASH_STOCK] {
                let live = verdict_of(&d, key, now).expect("tracked");
                let default = verdict_of(&base, key, now).expect("tracked");
                assert_eq!(live, default, "{key:?} unchanged by the live-lane tunables");
            }
        }
        // A seeded index that never ticks reports at once, as before (the
        // dead-class rollup reads this).
        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        assert!(d.seed(NIFTY, 0));
        let r = verdict_of(&d, NIFTY, 60_000).expect("tracked");
        assert_eq!(r.verdict, SilenceVerdict::NeverTicked);
    }

    #[test]
    fn test_a_never_ticked_option_still_reports_after_the_warmup() {
        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        assert!(d.seed(STOCK_OPTION, 0));
        let r = verdict_of(&d, STOCK_OPTION, 60_000).expect("tracked");
        assert!(r.warming_up);
        assert!(!r.counts_toward_alarm());
        let r = verdict_of(&d, STOCK_OPTION, LIVE_ATTACH_WARMUP_MILLIS + 1).expect("tracked");
        assert_eq!(r.verdict, SilenceVerdict::NeverTicked);
        assert!(!r.alarm_sparse, "a dead stream keeps the raw (false) flag");
        assert!(
            r.counts_toward_alarm(),
            "a subscribe that never took still counts"
        );
    }

    #[test]
    fn last_trade_millis_moves_only_on_a_volume_increase() {
        let mut d = detector();
        assert_eq!(d.last_trade_millis(NIFTY), None, "untracked reads None");
        // First observation seeds the volume baseline: not a trade.
        d.observe(obs(NIFTY, 1_000, 100, 500, 1_000));
        assert_eq!(d.last_trade_millis(NIFTY), None, "the seed is not a trade");
        // Volume rises: a trade at 2_000.
        d.observe(obs(NIFTY, 1_001, 150, 500, 2_000));
        assert_eq!(d.last_trade_millis(NIFTY), Some(2_000));
        // Same volume (a book or quote-only update): unchanged.
        d.observe(obs(NIFTY, 1_002, 150, 600, 3_000));
        assert_eq!(d.last_trade_millis(NIFTY), Some(2_000));
        // A lower volume (counter restart or stale copy): unchanged.
        d.observe(obs(NIFTY, 1_003, 10, 600, 4_000));
        assert_eq!(d.last_trade_millis(NIFTY), Some(2_000));
        // A later increase moves it forward.
        d.observe(obs(NIFTY, 1_004, 200, 600, 5_000));
        assert_eq!(d.last_trade_millis(NIFTY), Some(5_000));
        // An older receipt instant never moves it backward.
        d.observe(obs(NIFTY, 1_005, 300, 600, 4_500));
        assert_eq!(d.last_trade_millis(NIFTY), Some(5_000));
        // Another instrument is independent.
        assert_eq!(d.last_trade_millis(BANKNIFTY), None);
    }

    /// MEASUREMENT (not a CI gate -- `#[ignore]`d, run on demand):
    /// what does the 30-second `scan_silence` sweep actually cost at the
    /// authorized 25,000-instrument ceiling?
    ///
    /// CLAUDE.md's O(1) table records this path as O(n) in tracked instruments
    /// and closes with "Still UNMEASURED at the 25,000 target". It is the last
    /// row in that table making an unmeasured cost claim, and an unmeasured
    /// cost claim is indistinguishable from an unbounded one to the next
    /// reader. This turns it into a number.
    ///
    /// RESULT, 2026-08-22, `--release`, x86 dev container:
    ///
    /// ```text
    /// scan_silence: 25000 instruments, 69.78us (2.8 ns/instrument),
    ///               0.0002% of the 30s cadence
    /// ```
    ///
    /// So the O(n) is real and the constant is negligible: at the authorized
    /// ceiling the sweep costs ~70 microseconds against a 30-second interval.
    /// The row stays BOUNDED rather than becoming GUARANTEED because the shape
    /// is still linear -- doubling the universe doubles the cost, and only the
    /// measurement says how much headroom that leaves.
    ///
    /// Ignored rather than asserted for the same reason as the aggregator's
    /// sweep harness: a wall-clock bound on a shared CI runner is a flake, and
    /// a flaky gate is worse than none. Not measured on the prod r8g.xlarge
    /// (Graviton4); this is an order-of-magnitude answer.
    ///
    ///     cargo test -p tickvault-core --release --lib \
    ///       scan_silence_sweep_cost -- --ignored --nocapture
    #[test]
    #[ignore = "measurement harness, not a gate — see doc comment"]
    #[allow(clippy::print_stdout)] // APPROVED: plan item 12b preserves calibration output; this ignored harness's printed timing is its result.
    fn scan_silence_sweep_cost_at_the_authorized_ceiling() {
        const N: usize = 25_000;
        let mut d = TickGapDetector::with_capacity(N, DetectorConfig::default());
        // Seed every slot AND drive each past warmup, so the sweep classifies
        // real baselines rather than short-circuiting on unwarmed state --
        // the shape the live lane actually presents after the open.
        for sid in 0..N as u64 {
            let key = (sid, ExchangeSegment::NseEquity);
            assert!(d.seed(key, 0), "seed {sid} must fit the 25,000 ceiling");
            for i in 1..=4u32 {
                d.observe(obs(key, 1_000 + i, i * 100, 500, u64::from(i) * 1_000));
            }
        }
        assert_eq!(d.tracked_instruments(), N, "every slot must be occupied");

        let mut seen = 0usize;
        let t0 = std::time::Instant::now();
        d.scan_silence(60_000, |_| seen += 1);
        let elapsed = t0.elapsed();

        assert_eq!(seen, N, "the sweep must report on every tracked instrument");
        println!(
            "scan_silence: {N} instruments, {elapsed:?} ({:.1} ns/instrument), \
             {:.4}% of the 30s cadence",
            elapsed.as_nanos() as f64 / N as f64,
            elapsed.as_secs_f64() / 30.0 * 100.0
        );
    }
    // -- classify_ltt --------------------------------------------------------

    #[test]
    fn test_classify_ltt_first_sight() {
        assert_eq!(classify_ltt(None, 100), LttVerdict::FirstSight);
        assert!(!classify_ltt(None, 100).is_anomalous());
    }

    #[test]
    fn test_classify_ltt_backward_is_the_strong_signal() {
        let v = classify_ltt(Some(1_000), 995);
        assert_eq!(v, LttVerdict::Backward { by_secs: 5 });
        assert!(v.is_anomalous(), "backward LTT must be anomalous");
    }

    #[test]
    fn test_classify_ltt_repeated_is_healthy_not_an_anomaly() {
        // Whole-second stamps make this the COMMON case, not an edge case.
        let v = classify_ltt(Some(1_000), 1_000);
        assert_eq!(v, LttVerdict::Repeated);
        assert!(
            !v.is_anomalous(),
            "repeated whole-second LTT must NOT alarm"
        );
    }

    #[test]
    fn test_classify_ltt_advanced() {
        assert_eq!(
            classify_ltt(Some(1_000), 1_007),
            LttVerdict::Advanced { by_secs: 7 }
        );
    }

    #[test]
    fn test_classify_ltt_u32_boundaries() {
        // Max value forward from zero, and the largest possible backward step.
        assert_eq!(
            classify_ltt(Some(0), u32::MAX),
            LttVerdict::Advanced { by_secs: u32::MAX }
        );
        assert_eq!(
            classify_ltt(Some(u32::MAX), 0),
            LttVerdict::Backward { by_secs: u32::MAX }
        );
        assert_eq!(classify_ltt(Some(u32::MAX), u32::MAX), LttVerdict::Repeated);
    }

    // -- classify_volume -----------------------------------------------------

    #[test]
    fn test_classify_volume_first_sight_and_unchanged() {
        assert_eq!(
            classify_volume(None, 500, 10, 20, true),
            VolumeVerdict::FirstSight
        );
        assert_eq!(
            classify_volume(Some(500), 500, 10, 20, true),
            VolumeVerdict::Unchanged
        );
    }

    #[test]
    fn test_classify_volume_decrease_is_regressed_and_ambiguous() {
        // Session reset, u32 wraparound and corruption are indistinguishable —
        // both values are handed back rather than a guessed cause.
        let v = classify_volume(Some(9_000), 12, 100, 20, true);
        assert_eq!(
            v,
            VolumeVerdict::Regressed {
                previous: 9_000,
                current: 12
            }
        );
        assert!(v.is_anomalous());
    }

    #[test]
    fn test_classify_volume_u32_wraparound_reports_regressed() {
        let v = classify_volume(Some(u32::MAX - 5), 3, 100, 20, true);
        assert!(matches!(v, VolumeVerdict::Regressed { .. }));
    }

    #[test]
    fn test_classify_volume_huge_jump_is_suspected_gap_when_warm() {
        // baseline 100 * multiplier 20 = 2_000 ceiling; 5_000 exceeds it.
        let v = classify_volume(Some(0), 5_000, 100, 20, true);
        assert_eq!(
            v,
            VolumeVerdict::SuspectedGap {
                delta: 5_000,
                baseline: 100
            }
        );
        assert!(v.is_anomalous());
    }

    #[test]
    fn test_classify_volume_jump_at_exact_ceiling_is_not_a_gap() {
        // Strict `>` — the boundary itself stays healthy.
        assert_eq!(
            classify_volume(Some(0), 2_000, 100, 20, true),
            VolumeVerdict::Advanced { delta: 2_000 }
        );
    }

    #[test]
    fn test_classify_volume_cold_baseline_never_raises_a_gap() {
        // Not warm: a huge jump must stay Advanced, or every instrument would
        // page during its first seconds on the feed.
        assert_eq!(
            classify_volume(Some(0), u32::MAX, 100, 20, false),
            VolumeVerdict::Advanced { delta: u32::MAX }
        );
        // Warm but zero baseline (never traded) — still no gap.
        assert_eq!(
            classify_volume(Some(0), u32::MAX, 0, 20, true),
            VolumeVerdict::Advanced { delta: u32::MAX }
        );
    }

    #[test]
    fn test_classify_volume_ceiling_cannot_overflow() {
        // baseline * multiplier would overflow u64; saturation keeps it sane.
        let v = classify_volume(Some(0), u32::MAX, u64::MAX, u64::MAX, true);
        assert_eq!(v, VolumeVerdict::Advanced { delta: u32::MAX });
    }

    // -- classify_oi ---------------------------------------------------------

    #[test]
    fn test_classify_oi_has_no_loss_semantics_in_either_direction() {
        assert_eq!(classify_oi(None, 10), OiVerdict::FirstSight);
        assert_eq!(classify_oi(Some(10), 10), OiVerdict::Unchanged);
        // Falling OI is a legitimate position unwind, not evidence of loss.
        assert_eq!(
            classify_oi(Some(100), 40),
            OiVerdict::Changed {
                previous: 100,
                current: 40
            }
        );
        assert_eq!(
            classify_oi(Some(40), 100),
            OiVerdict::Changed {
                previous: 40,
                current: 100
            }
        );
        // OI never contributes to the loss verdict.
        let a = TickAssessment {
            ltt: LttVerdict::Repeated,
            volume: VolumeVerdict::Unchanged,
            oi: classify_oi(Some(100), 40),
            refused: false,
        };
        assert!(!a.suspects_loss());
    }

    // -- ewma ----------------------------------------------------------------

    #[test]
    fn test_ewma_bootstraps_from_zero_and_converges() {
        assert_eq!(
            ewma_update(0, 750),
            750,
            "zero must bootstrap to the sample"
        );
        assert_eq!(
            ewma_update(1_000, 1_000),
            1_000,
            "steady state must be stable"
        );
        assert!(
            ewma_update(1_000, 2_000) > 1_000,
            "must move toward a higher sample"
        );
        assert!(
            ewma_update(1_000, 0) < 1_000,
            "must move toward a lower sample"
        );
        // Regression: the earlier `(prev * (D-1) + sample) / D` form saturated
        // BEFORE dividing and collapsed these to u64::MAX / 8.
        assert_eq!(
            ewma_update(u64::MAX, u64::MAX),
            u64::MAX,
            "extreme equal inputs must hold, not collapse"
        );
        let down = ewma_update(u64::MAX, 0);
        assert!(down < u64::MAX, "must move toward the sample");
        assert!(
            down > u64::MAX - (u64::MAX / 4),
            "must step down by ~1/8, not collapse to MAX/8"
        );
    }

    #[test]
    fn test_ewma_converges_toward_a_step_change() {
        let mut e = 1_000;
        for _ in 0..64 {
            e = ewma_update(e, 4_000);
        }
        assert!(
            (3_950..=4_050).contains(&e),
            "converged to {e}, expected ~4000"
        );
    }

    // -- classify_silence ----------------------------------------------------

    #[test]
    fn test_classify_silence_never_ticked_beats_everything() {
        let (v, _) = classify_silence(0, 0, 1, false, &DetectorConfig::default());
        assert_eq!(v, SilenceVerdict::NeverTicked);
    }

    #[test]
    fn test_classify_silence_warming_suppresses_alarms() {
        let cfg = DetectorConfig::default();
        let (v, _) = classify_silence(100, cfg.baseline_warmup_samples - 1, 10_000_000, true, &cfg);
        assert_eq!(v, SilenceVerdict::Warming, "warmup must suppress");
    }

    #[test]
    fn test_classify_silence_floor_protects_chatty_instruments() {
        let cfg = DetectorConfig::default();
        // 200 ms cadence * 10 = 2s, but the 30s floor wins.
        let (v, expected) = classify_silence(200, 32, 5_000, true, &cfg);
        assert_eq!(expected, DEFAULT_SILENCE_FLOOR_MILLIS);
        assert_eq!(
            v,
            SilenceVerdict::Live,
            "5s quiet must not page a 200ms index"
        );
        let (v, _) = classify_silence(200, 32, 31_000, true, &cfg);
        assert_eq!(v, SilenceVerdict::Exceeded);
    }

    #[test]
    fn test_classify_silence_sparse_instrument_gets_a_wide_ceiling() {
        let cfg = DetectorConfig::default();
        // A far-month option ticking every 4 minutes tolerates 40 minutes.
        let (v, expected) = classify_silence(240_000, 32, 600_000, true, &cfg);
        assert_eq!(expected, 2_400_000);
        assert_eq!(
            v,
            SilenceVerdict::Live,
            "10min quiet is normal for a 4min baseline"
        );
    }

    // -- detector: composite key + isolation ---------------------------------

    #[test]
    fn test_same_security_id_different_segment_are_isolated() {
        // I-P1-11: security_id alone is NOT unique.
        let mut d = detector();
        let idx = (13u64, ExchangeSegment::IdxI);
        let eq = (13u64, ExchangeSegment::NseEquity);
        d.observe(obs(idx, 1_000, 500, 0, 0));
        let a = d.observe(obs(eq, 900, 10, 0, 1));
        assert_eq!(
            a.ltt,
            LttVerdict::FirstSight,
            "must not inherit the IDX_I state"
        );
        assert_eq!(d.tracked_instruments(), 2);
    }

    #[test]
    fn test_gap_in_one_instrument_does_not_affect_another() {
        let mut d = detector();
        d.observe(obs(NIFTY, 1_000, 100, 0, 0));
        d.observe(obs(BANKNIFTY, 1_000, 100, 0, 0));
        let a = d.observe(obs(NIFTY, 900, 100, 0, 100));
        assert!(a.ltt.is_anomalous());
        let b = d.observe(obs(BANKNIFTY, 1_001, 100, 0, 100));
        assert!(!b.suspects_loss(), "neighbour must stay clean");
    }

    // -- detector: never ticks / ticks once then stops ------------------------

    #[test]
    fn test_instrument_that_never_ticks_is_reported_never_ticked() {
        let mut d = detector();
        assert!(d.seed(NIFTY, 0));
        let mut reports = Vec::new();
        d.scan_silence(600_000, |r| reports.push(r));
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].verdict, SilenceVerdict::NeverTicked);
        assert_eq!(reports[0].silent_millis, 600_000);
        assert!(reports[0].counts_toward_alarm(), "a dead stream must alarm");
    }

    #[test]
    fn test_instrument_that_ticks_once_then_stops_stays_in_warmup() {
        // Honest blind spot, asserted rather than hidden: one tick yields no
        // interval, so there is no baseline and the detector declines to
        // guess. It must NOT be reported as NeverTicked — it did tick, and
        // mislabelling it would both misinform the operator and page as a
        // dead stream. See classify_silence for why the bare floor was
        // rejected as the fallback.
        let mut d = detector();
        d.observe(obs(NIFTY, 1_000, 10, 0, 0));
        let mut reports = Vec::new();
        d.scan_silence(3_600_000, |r| reports.push(r));
        assert_eq!(reports[0].samples, 0, "one tick yields zero intervals");
        assert_ne!(
            reports[0].verdict,
            SilenceVerdict::NeverTicked,
            "it DID tick — NeverTicked must mean literally zero ticks"
        );
        assert_eq!(reports[0].verdict, SilenceVerdict::Warming);
        assert!(!reports[0].counts_toward_alarm());
    }

    #[test]
    fn test_warmed_instrument_going_quiet_is_reported_and_counted() {
        let mut d = detector();
        warm_up(&mut d, NIFTY, 1_000, 16);
        let last = 16_000;
        let mut reports = Vec::new();
        d.scan_silence(last + 300_000, |r| reports.push(r));
        assert_eq!(reports[0].verdict, SilenceVerdict::Exceeded);
        assert!(!reports[0].sparse, "1s cadence is not sparse");
        assert!(reports[0].counts_toward_alarm());
    }

    // -- detector: the not-crying-wolf guarantees -----------------------------

    #[test]
    fn test_sparse_instrument_is_visible_but_never_counted() {
        // Far-month option / INDIA VIX class: 5-minute cadence. Even when it
        // breaches its own wide ceiling it must not increment the alarm count
        // (§36.4 precedent), while remaining visible in the sweep.
        let mut d = detector();
        warm_up(&mut d, NIFTY, 300_000, 16);
        let last = 16 * 300_000;
        let mut reports = Vec::new();
        d.scan_silence(last + 60_000_000, |r| reports.push(r));
        assert!(reports[0].sparse, "300s baseline must classify as sparse");
        assert_eq!(reports[0].verdict, SilenceVerdict::Exceeded);
        assert!(
            !reports[0].counts_toward_alarm(),
            "sparse instruments must never page"
        );
        assert!(
            reports[0].baseline_millis > 0,
            "visibility must be retained"
        );
    }

    #[test]
    fn test_quiet_spell_within_baseline_is_silent_no_alarm() {
        let mut d = detector();
        warm_up(&mut d, NIFTY, 2_000, 16);
        let last = 32_000;
        let mut counted = 0usize;
        d.scan_silence(last + 15_000, |r| {
            if r.counts_toward_alarm() {
                counted += 1;
            }
        });
        assert_eq!(counted, 0, "15s quiet on a 2s baseline must not page");
    }

    // -- detector: bursts, resets, boundaries ---------------------------------

    #[test]
    fn test_burst_of_ten_thousand_ticks_in_one_second() {
        let mut d = detector();
        let mut anomalies = 0usize;
        for i in 0..10_000u32 {
            // Same whole second, same millisecond: the realistic burst shape.
            let a = d.observe(obs(NIFTY, 1_000, i, 0, 500));
            if a.suspects_loss() {
                anomalies += 1;
            }
        }
        assert_eq!(anomalies, 0, "a dense burst must not manufacture anomalies");
        assert_eq!(d.tracked_instruments(), 1);
        assert_eq!(d.refused_count(), 0);
        let mut reports = Vec::new();
        d.scan_silence(500, |r| reports.push(r));
        assert_eq!(
            reports[0].baseline_millis, 0,
            "zero-interval burst -> zero baseline"
        );
        assert_eq!(
            reports[0].expected_millis, DEFAULT_SILENCE_FLOOR_MILLIS,
            "floor must protect a zero baseline from instant alarms"
        );
    }

    #[test]
    fn test_session_reset_clears_state_and_retains_capacity() {
        let mut d = detector();
        let cap = d.capacity();
        warm_up(&mut d, NIFTY, 1_000, 16);
        assert_eq!(d.tracked_instruments(), 1);
        d.reset_session();
        assert_eq!(d.tracked_instruments(), 0);
        assert_eq!(d.capacity(), cap, "capacity must survive the reset");
        assert_eq!(d.refused_count(), 0);
        let mut reports = Vec::new();
        d.scan_silence(999_999, |r| reports.push(r));
        assert!(reports.is_empty(), "reset must clear the sweep");
        // The first post-reset tick must not read as a volume regression even
        // though the exchange counter restarted lower.
        let a = d.observe(obs(NIFTY, 10, 5, 0, 0));
        assert_eq!(a.volume, VolumeVerdict::FirstSight);
        assert!(!a.suspects_loss());
    }

    #[test]
    fn test_capacity_exhaustion_fails_closed_and_counts() {
        let mut d = TickGapDetector::with_capacity(2, DetectorConfig::default());
        d.observe(obs((1, ExchangeSegment::NseFno), 1, 1, 0, 0));
        d.observe(obs((2, ExchangeSegment::NseFno), 1, 1, 0, 0));
        let a = d.observe(obs((3, ExchangeSegment::NseFno), 1, 1, 0, 0));
        assert!(a.was_refused(), "must refuse rather than grow");
        assert_eq!(
            d.refused_count(),
            1,
            "refusal must be countable, never silent"
        );
        assert_eq!(d.tracked_instruments(), 2);
        assert!(!d.seed((4, ExchangeSegment::NseFno), 0));
        assert_eq!(d.refused_count(), 2);
        // Already-tracked instruments keep working while over capacity.
        let b = d.observe(obs((1, ExchangeSegment::NseFno), 2, 5, 0, 10));
        assert!(!b.was_refused());
    }

    #[test]
    fn test_zero_capacity_detector_refuses_everything_without_panicking() {
        let mut d = TickGapDetector::with_capacity(0, DetectorConfig::default());
        assert!(d.observe(obs(NIFTY, 1, 1, 0, 0)).was_refused());
        assert_eq!(d.tracked_instruments(), 0);
        let mut n = 0usize;
        d.scan_silence(1_000, |_| n += 1);
        assert_eq!(n, 0);
    }

    #[test]
    fn test_backward_clock_step_does_not_rewind_last_seen() {
        // A monotonic source is the caller's contract; if it is violated the
        // detector must degrade, not inflate every later silence measurement.
        let mut d = detector();
        d.observe(obs(NIFTY, 1_000, 10, 0, 100_000));
        d.observe(obs(NIFTY, 1_001, 20, 0, 1_000));
        let mut reports = Vec::new();
        d.scan_silence(100_000, |r| reports.push(r));
        assert_eq!(
            reports[0].silent_millis, 0,
            "must not read as 99s of silence"
        );
    }

    #[test]
    fn test_seed_then_tick_transitions_out_of_never_ticked() {
        let mut d = detector();
        assert!(d.seed(NIFTY, 0));
        assert!(d.seed(NIFTY, 5_000), "seed must be idempotent");
        assert_eq!(d.tracked_instruments(), 1);
        warm_up(&mut d, NIFTY, 1_000, 16);
        let mut reports = Vec::new();
        d.scan_silence(16_000, |r| reports.push(r));
        assert_eq!(reports[0].verdict, SilenceVerdict::Live);
    }

    // -- observation plumbing -------------------------------------------------

    #[test]
    fn test_from_parsed_tick_maps_segment_and_rejects_the_enum_gap() {
        let mut tick = ParsedTick {
            security_id: 13,
            exchange_segment_code: 0,
            exchange_timestamp: 1_700_000_000,
            volume: 4_242,
            open_interest: 99,
            ..Default::default()
        };
        let o = TickObservation::from_parsed_tick(&tick, 777).expect("IDX_I must map");
        assert_eq!(o.key, (13, ExchangeSegment::IdxI));
        assert_eq!(o.ltt_epoch_secs, 1_700_000_000);
        assert_eq!(o.volume, 4_242);
        assert_eq!(o.open_interest, 99);
        assert_eq!(o.recv_monotonic_millis, 777);

        tick.exchange_segment_code = 6; // documented gap
        assert!(
            TickObservation::from_parsed_tick(&tick, 0).is_none(),
            "unmapped segment must be refused, never guessed"
        );
        tick.exchange_segment_code = 200;
        assert!(TickObservation::from_parsed_tick(&tick, 0).is_none());
    }

    #[test]
    fn test_error_code_is_the_existing_risk_gap_03_variant() {
        assert_eq!(TICK_GAP_ERROR_CODE.code_str(), "RISK-GAP-03");
    }

    #[test]
    fn test_scan_silence_visits_every_tracked_instrument_once() {
        let mut d = detector();
        for i in 0..32u64 {
            d.observe(obs((i, ExchangeSegment::NseFno), 1_000, 1, 0, 0));
        }
        // ExchangeSegment is not Ord, so uniqueness is checked on the wire code.
        let mut seen = Vec::new();
        d.scan_silence(1_000, |r| seen.push((r.key.0, r.key.1.binary_code())));
        assert_eq!(seen.len(), 32);
        let unique: std::collections::HashSet<(u64, u8)> = seen.iter().copied().collect();
        assert_eq!(unique.len(), 32, "no duplicates, no omissions");
    }

    // -- property tests -------------------------------------------------------

    proptest! {
        /// The monotonicity contract: Backward is returned if and only if the
        /// timestamp actually went backwards, and every reported delta is
        /// exact. Verified across the whole u32 domain.
        #[test]
        fn prop_classify_ltt_is_exactly_monotonicity(prev: u32, cur: u32) {
            let v = classify_ltt(Some(prev), cur);
            match v {
                LttVerdict::Backward { by_secs } => {
                    prop_assert!(cur < prev);
                    prop_assert_eq!(by_secs, prev - cur);
                }
                LttVerdict::Repeated => prop_assert_eq!(cur, prev),
                LttVerdict::Advanced { by_secs } => {
                    prop_assert!(cur > prev);
                    prop_assert_eq!(by_secs, cur - prev);
                }
                LttVerdict::FirstSight => prop_assert!(false, "prev was Some"),
            }
            prop_assert_eq!(v.is_anomalous(), cur < prev);
        }

        /// A first sight is never anomalous, whatever the value.
        #[test]
        fn prop_classify_ltt_first_sight_never_alarms(cur: u32) {
            prop_assert!(!classify_ltt(None, cur).is_anomalous());
        }

        /// EWMA stays inside the interval spanned by its inputs — it can never
        /// overshoot, so a baseline cannot run away from observed reality.
        #[test]
        fn prop_ewma_stays_within_input_bounds(prev in 1u64.., sample: u64) {
            let out = ewma_update(prev, sample);
            prop_assert!(out >= prev.min(sample));
            prop_assert!(out <= prev.max(sample));
        }

        /// A cold baseline can NEVER raise a suspected gap, at any magnitude.
        /// This is the property that stops freshly-subscribed instruments from
        /// paging during warmup.
        #[test]
        fn prop_cold_baseline_never_suspects_a_gap(
            prev: u32,
            cur: u32,
            baseline in 0u64..1_000_000,
            mult in 1u64..1_000,
        ) {
            let v = classify_volume(Some(prev), cur, baseline, mult, false);
            let is_gap = matches!(v, VolumeVerdict::SuspectedGap { .. });
            prop_assert!(!is_gap, "cold baseline raised a gap: {:?}", v);
        }

        /// Volume classification is total and direction-exact over the whole
        /// u32 domain: a decrease always regresses, equality never alarms.
        #[test]
        fn prop_classify_volume_direction_is_exact(
            prev: u32,
            cur: u32,
            baseline in 0u64..1_000_000,
            mult in 1u64..1_000,
        ) {
            let v = classify_volume(Some(prev), cur, baseline, mult, true);
            if cur < prev {
                let regressed = matches!(v, VolumeVerdict::Regressed { .. });
                prop_assert!(regressed, "expected Regressed, got {:?}", v);
            } else if cur == prev {
                prop_assert_eq!(v, VolumeVerdict::Unchanged);
            } else {
                let forward = matches!(
                    v,
                    VolumeVerdict::Advanced { .. } | VolumeVerdict::SuspectedGap { .. }
                );
                prop_assert!(forward, "expected a forward verdict, got {:?}", v);
            }
        }

        /// Silence classification never alarms below the configured floor,
        /// whatever the baseline — the anti-false-positive backstop.
        #[test]
        fn prop_silence_never_alarms_below_the_floor(
            baseline in 0u64..1_000_000,
            samples in 0u32..1_000,
            silent in 0u64..DEFAULT_SILENCE_FLOOR_MILLIS,
            ever_ticked: bool,
        ) {
            let cfg = DetectorConfig::default();
            let (v, _) = classify_silence(baseline, samples, silent, ever_ticked, &cfg);
            prop_assert!(!matches!(v, SilenceVerdict::Exceeded));
            // Only a stream that never ticked at all may alarm inside the floor.
            if ever_ticked {
                prop_assert!(matches!(v, SilenceVerdict::Live | SilenceVerdict::Warming));
            } else {
                prop_assert_eq!(v, SilenceVerdict::NeverTicked);
            }
        }

        /// The detector is total: no sequence of arbitrary observations can
        /// panic it, and it never exceeds its capacity.
        #[test]
        fn prop_detector_is_total_over_arbitrary_input(
            ticks in prop::collection::vec(
                (0u64..8, 0u32..5, any::<u32>(), any::<u32>(), any::<u64>()),
                0..200,
            ),
        ) {
            let mut d = TickGapDetector::with_capacity(4, DetectorConfig::default());
            for (sid, seg_code, ltt, vol, millis) in ticks {
                let Some(seg) = ExchangeSegment::from_byte(seg_code as u8) else {
                    continue;
                };
                let a = d.observe(obs((sid, seg), ltt, vol, vol, millis));
                prop_assert!(a.refused || d.tracked_instruments() <= d.capacity());
            }
            prop_assert!(d.tracked_instruments() <= 4);
            let mut n = 0usize;
            d.scan_silence(u64::MAX, |_| n += 1);
            prop_assert_eq!(n, d.tracked_instruments());
        }

        /// `scan_silence_slots` (2026-11-17) hands out exactly the reports
        /// `scan_silence` does, in the same order, and each with the slot the
        /// detector's own index holds for that key. Exercised across a session
        /// reset (which reassigns slots), seeds, refusals past capacity and the
        /// same id in two segments.
        #[test]
        fn proptest_scan_silence_slots_equals_scan_silence(
            ops in prop::collection::vec(
                (0u8..4, 0u64..12, 0u8..3, any::<u32>(), 0u32..10_000, 0u64..5_000_000),
                0..300,
            ),
            now in 0u64..6_000_000,
        ) {
            let mut d = TickGapDetector::with_capacity(8, DetectorConfig::live_lane());
            let segments = [ExchangeSegment::IdxI, ExchangeSegment::NseEquity, ExchangeSegment::NseFno];
            let check = |d: &TickGapDetector, now: u64| -> Result<(), TestCaseError> {
                let mut plain = Vec::new();
                d.scan_silence(now, |r| plain.push(r));
                let mut slotted = Vec::new();
                d.scan_silence_slots(now, |slot, r| slotted.push((slot, r)));
                prop_assert_eq!(plain.len(), slotted.len());
                let mut previous: Option<u32> = None;
                for (p, (slot, s)) in plain.iter().zip(slotted.iter()) {
                    prop_assert_eq!(p, s);
                    prop_assert_eq!(d.index.get(&s.key).copied(), Some(*slot));
                    prop_assert!(previous.is_none_or(|prev| prev < *slot));
                    prop_assert!((*slot as usize) < d.capacity());
                    previous = Some(*slot);
                }
                Ok(())
            };
            for (op, sid, seg, ltt, vol, millis) in ops {
                let key = (sid, segments[usize::from(seg)]);
                match op {
                    0 => {
                        let _ = d.seed(key, millis);
                    }
                    1 | 2 => {
                        let _ = d.observe(obs(key, ltt, vol, vol, millis));
                    }
                    _ => {
                        check(&d, now)?;
                        if sid % 4 == 0 {
                            d.reset_session();
                        }
                    }
                }
            }
            check(&d, now)?;
        }

        /// `scan_silence_slot_range` (plan item US1-D, 2026-11-24): scanning
        /// in chunks of any size from 1 to past the slot count, each chunk
        /// starting where the last one stopped, gives exactly the
        /// `(slot, report)` sequence one `scan_silence_slots` call gives.
        /// The detector holds seeded never-ticked slots, slots still warming,
        /// live ones and (at a late `now`) exceeded ones, and runs across a
        /// session reset. An `end` past the slot count is clamped.
        #[test]
        fn proptest_scan_silence_slot_range_chunks_equal_the_full_scan(
            ops in prop::collection::vec(
                (0u8..5, 0u64..10, 0u8..3, any::<u32>(), 0u32..10_000, 0u64..5_000_000),
                0..400,
            ),
            now in 0u64..50_000_000,
            chunk in 1u32..=18,
            end_past in any::<bool>(),
        ) {
            const CAPACITY: usize = 16;
            let mut d = TickGapDetector::with_capacity(CAPACITY, DetectorConfig::live_lane());
            let segments = [ExchangeSegment::IdxI, ExchangeSegment::NseEquity, ExchangeSegment::NseFno];
            for (op, sid, seg, ltt, vol, millis) in ops {
                let key = (sid, segments[usize::from(seg)]);
                match op {
                    0 => {
                        let _ = d.seed(key, millis);
                    }
                    1..=3 => {
                        let _ = d.observe(obs(key, ltt, vol, vol, millis));
                    }
                    _ => {
                        if sid == 0 {
                            d.reset_session();
                        }
                    }
                }
            }
            let mut full = Vec::new();
            d.scan_silence_slots(now, |slot, r| full.push((slot, r)));

            let tracked = u32::try_from(d.tracked_instruments()).unwrap_or(u32::MAX);
            let end = if end_past { u32::MAX } else { tracked };
            let mut chunked = Vec::new();
            let mut from = 0u32;
            let mut calls = 0u32;
            loop {
                let next = d.scan_silence_slot_range(now, from, end, chunk, |slot, r| {
                    chunked.push((slot, r));
                });
                calls += 1;
                if next >= tracked {
                    prop_assert_eq!(next, tracked);
                    break;
                }
                // A non-zero chunk always makes progress, by exactly the chunk.
                prop_assert_eq!(next, from + chunk);
                from = next;
                prop_assert!(calls as usize <= CAPACITY + 1);
            }
            prop_assert_eq!(full, chunked);
        }
    }

    #[test]
    fn test_scan_silence_slot_range_clamps_end_to_next_slot() {
        let mut d = TickGapDetector::with_capacity(8, DetectorConfig::live_lane());
        for sid in 0..3 {
            assert!(d.seed((sid, ExchangeSegment::NseFno), 1_000));
        }
        let mut seen = Vec::new();
        // An end and a count far past the three tracked slots stop at 3.
        let next = d.scan_silence_slot_range(60_000, 0, u32::MAX, u32::MAX, |slot, r| {
            seen.push((slot, r.key.0));
        });
        assert_eq!(next, 3);
        assert_eq!(seen, vec![(0, 0), (1, 1), (2, 2)]);
        // An end below the slot count stops at the end.
        seen.clear();
        let next = d.scan_silence_slot_range(60_000, 0, 2, 100, |slot, r| {
            seen.push((slot, r.key.0));
        });
        assert_eq!(next, 2);
        assert_eq!(seen, vec![(0, 0), (1, 1)]);
        // A start at or past the clamped end visits nothing and returns it.
        let mut n = 0;
        assert_eq!(
            d.scan_silence_slot_range(60_000, 3, u32::MAX, 10, |_, _| n += 1),
            3
        );
        assert_eq!(
            d.scan_silence_slot_range(60_000, 7, u32::MAX, 10, |_, _| n += 1),
            7
        );
        assert_eq!(n, 0);
    }

    /// The random proptest above is not certain to build every verdict in
    /// one case, so this pins one detector that holds all four (never
    /// ticked, warming, live, exceeded) and checks every chunk size.
    #[test]
    fn test_scan_silence_slot_range_chunks_cover_every_verdict() {
        let seg = ExchangeSegment::NseEquity;
        let mut d = TickGapDetector::with_capacity(8, DetectorConfig::live_lane());
        assert!(d.seed((1, seg), 0));
        let _ = d.observe(obs((2, seg), 1, 1, 1, 0));
        for i in 0..20u32 {
            let millis = u64::from(i) * 1_000;
            let _ = d.observe(obs((3, seg), i + 1, i + 1, i + 1, millis));
            let _ = d.observe(obs((4, seg), i + 1, i + 1, i + 1, millis));
        }
        for i in 0..20u32 {
            let millis = 500_000 + u64::from(i) * 1_000;
            let _ = d.observe(obs((3, seg), 100 + i, 100 + i, 100 + i, millis));
        }
        let now = 520_000;
        let mut full = Vec::new();
        d.scan_silence_slots(now, |slot, r| full.push((slot, r)));
        let verdicts: Vec<_> = full.iter().map(|(_, r)| (r.key.0, r.verdict)).collect();
        assert_eq!(
            verdicts,
            vec![
                (1, SilenceVerdict::NeverTicked),
                (2, SilenceVerdict::Warming),
                (3, SilenceVerdict::Live),
                (4, SilenceVerdict::Exceeded),
            ]
        );
        for chunk in 1..=6u32 {
            let mut chunked = Vec::new();
            let mut from = 0;
            while from < 4 {
                from = d.scan_silence_slot_range(now, from, u32::MAX, chunk, |slot, r| {
                    chunked.push((slot, r));
                });
            }
            assert_eq!(full, chunked, "chunk {chunk}");
        }
    }

    #[test]
    fn test_scan_silence_slot_range_zero_count_returns_from() {
        let mut d = TickGapDetector::with_capacity(8, DetectorConfig::live_lane());
        for sid in 0..4 {
            assert!(d.seed((sid, ExchangeSegment::NseEquity), 1_000));
        }
        let mut n = 0;
        for from in 0..6 {
            assert_eq!(
                d.scan_silence_slot_range(60_000, from, u32::MAX, 0, |_, _| n += 1),
                from
            );
        }
        assert_eq!(n, 0);
        // An empty detector returns the start too, whatever the count.
        let empty = TickGapDetector::with_capacity(8, DetectorConfig::live_lane());
        assert_eq!(
            empty.scan_silence_slot_range(60_000, 0, u32::MAX, 5, |_, _| n += 1),
            0
        );
        assert_eq!(n, 0);
    }

    // ======================================================================
    // Direct coverage of each public predicate and accessor.
    //
    // These exist so every `pub fn` is exercised by a test that NAMES it —
    // the pre-push pub-fn guard matches on test names, and more importantly a
    // predicate whose polarity silently inverts is exactly the kind of defect
    // that makes an alarm stop firing without anyone noticing.
    // ======================================================================

    #[test]
    fn test_ltt_verdict_is_anomalous_only_for_backward_steps() {
        assert!(LttVerdict::Backward { by_secs: 1 }.is_anomalous());
        // Repeated is the COMMON case: the feed stamps whole seconds, so many
        // ticks legitimately share one LTT. Treating it as anomalous would
        // make the detector fire constantly.
        assert!(!LttVerdict::Repeated.is_anomalous());
        assert!(!LttVerdict::FirstSight.is_anomalous());
        assert!(!LttVerdict::Advanced { by_secs: 1 }.is_anomalous());
    }

    #[test]
    fn test_volume_verdict_is_anomalous_for_regression_and_suspected_gap() {
        assert!(
            VolumeVerdict::Regressed {
                previous: 10,
                current: 5
            }
            .is_anomalous()
        );
        assert!(
            VolumeVerdict::SuspectedGap {
                delta: 10_000,
                baseline: 10
            }
            .is_anomalous()
        );
        assert!(!VolumeVerdict::FirstSight.is_anomalous());
        assert!(!VolumeVerdict::Unchanged.is_anomalous());
        // A normal advance must NOT be anomalous — the feed is conflated, so
        // every tick carries a volume delta.
        assert!(!VolumeVerdict::Advanced { delta: 500 }.is_anomalous());
    }

    #[test]
    fn test_ewma_update_tracks_toward_the_sample_and_is_total() {
        // Converges toward the sample rather than jumping to it.
        let a = ewma_update(1_000, 2_000);
        assert!(a > 1_000 && a < 2_000, "moved partway, got {a}");
        // Idempotent at the fixed point.
        assert_eq!(ewma_update(1_000, 1_000), 1_000);
        // Total at the domain edges. The workspace builds with
        // overflow-checks, so an intermediate overflow here would panic
        // rather than return a wrong number — this is the regression pin for
        // the two overflow bugs found while writing this function.
        for (prev, sample) in [
            (0, 0),
            (0, u64::MAX),
            (u64::MAX, 0),
            (u64::MAX, u64::MAX),
            (1, u64::MAX),
            (u64::MAX, 1),
        ] {
            let got = ewma_update(prev, sample);
            let (lo, hi) = (prev.min(sample), prev.max(sample));
            assert!(
                got >= lo && got <= hi,
                "ewma_update({prev}, {sample}) = {got} escaped [{lo}, {hi}]"
            );
        }
    }

    #[test]
    fn test_tick_assessment_suspects_loss_and_was_refused_are_independent() {
        let mut d = detector();
        let clean = d.observe(obs(NIFTY, 1_000, 10, 0, 0));
        assert!(!clean.suspects_loss(), "first sight is not suspicious");
        assert!(!clean.was_refused());

        // A backward LTT is strong evidence and must surface.
        let backward = d.observe(obs(NIFTY, 999, 20, 0, 100));
        assert!(backward.suspects_loss());
        assert!(!backward.was_refused(), "it was recorded, just suspicious");
    }

    #[test]
    fn test_was_refused_is_true_only_when_capacity_is_exhausted() {
        let mut d = TickGapDetector::with_capacity(1, DetectorConfig::default());
        assert!(!d.observe(obs(NIFTY, 1_000, 1, 0, 0)).was_refused());
        let refused = d.observe(obs(BANKNIFTY, 1_000, 1, 0, 0));
        assert!(
            refused.was_refused(),
            "beyond capacity the detector must refuse, not grow"
        );
        assert_eq!(d.refused_count(), 1);
        assert_eq!(d.tracked_instruments(), 1, "the table must NOT have grown");
    }

    #[test]
    fn test_counts_toward_alarm_excludes_sparse_instruments() {
        let report = |verdict, sparse| SilenceReport {
            key: NIFTY,
            silent_millis: 10_000,
            expected_millis: 1_000,
            baseline_millis: 100,
            samples: 32,
            verdict,
            sparse,
            warming_up: false,
            alarm_sparse: sparse,
        };
        assert!(report(SilenceVerdict::Exceeded, false).counts_toward_alarm());
        // Plan PR AL-5: the alarm-only fields gate the page by themselves.
        let warming = SilenceReport {
            warming_up: true,
            ..report(SilenceVerdict::NeverTicked, false)
        };
        assert!(!warming.counts_toward_alarm());
        let floored = SilenceReport {
            alarm_sparse: true,
            ..report(SilenceVerdict::Exceeded, false)
        };
        assert!(!floored.counts_toward_alarm());
        assert!(report(SilenceVerdict::NeverTicked, false).counts_toward_alarm());
        // The far-month / INDIA VIX case: visible in the sweep, never paging.
        assert!(!report(SilenceVerdict::Exceeded, true).counts_toward_alarm());
        assert!(!report(SilenceVerdict::NeverTicked, true).counts_toward_alarm());
        // Healthy verdicts never count regardless of sparseness.
        assert!(!report(SilenceVerdict::Live, false).counts_toward_alarm());
        assert!(!report(SilenceVerdict::Warming, false).counts_toward_alarm());
    }

    #[test]
    fn test_observe_tracked_never_assigns_a_slot_and_never_counts_a_refusal() {
        let mut d = TickGapDetector::with_capacity(2, DetectorConfig::default());
        assert!(
            d.observe_tracked(obs(NIFTY, 1_000, 1, 0, 0)).is_none(),
            "an untracked instrument is skipped"
        );
        assert_eq!(d.tracked_instruments(), 0, "no slot was assigned");
        assert_eq!(d.refused_count(), 0, "a skip is not blindness");

        assert!(d.seed(NIFTY, 500));
        let first = d.observe_tracked(obs(NIFTY, 1_000, 1, 0, 1_000));
        assert!(matches!(first, Some(a) if !a.was_refused()));
        let second = d.observe_tracked(obs(NIFTY, 1_001, 5, 0, 2_000));
        assert!(
            matches!(second, Some(a) if matches!(a.volume, VolumeVerdict::Advanced { delta: 4 })),
            "a tracked instrument gets the same update as observe"
        );
        assert_eq!(d.last_trade_millis(NIFTY), Some(2_000));
        assert_eq!(d.tracked_instruments(), 1);
    }

    /// REGRESSION (live 2026-10-28): the WAL replay folded frames from earlier
    /// sessions through `observe`, every replayed contract took a slot for the
    /// rest of the process, and the live contracts seeded after it were
    /// refused. A replay of the authorized ceiling's worth of foreign keys
    /// must leave room for the whole live universe (20,519 on 28 Oct).
    #[test]
    fn test_observe_tracked_replay_cannot_starve_the_live_universe_of_20519() {
        const CEILING: usize = tickvault_common::constants::MAX_DAILY_UNIVERSE_SIZE;
        const LIVE_UNIVERSE: u64 = 20_519;
        let mut d = TickGapDetector::with_capacity(CEILING, DetectorConfig::default());
        // A replay of prior-day keys, none of them in today's subscribe set.
        for sid in 1_000_000..1_000_000 + CEILING as u64 {
            let key = (sid, ExchangeSegment::NseFno);
            assert!(d.observe_tracked(obs(key, 1_000, 1, 0, 0)).is_none());
        }
        assert_eq!(d.tracked_instruments(), 0);
        for sid in 0..LIVE_UNIVERSE {
            assert!(
                d.seed((sid, ExchangeSegment::NseFno), 1_000),
                "live instrument {sid} refused a slot"
            );
        }
        assert_eq!(d.refused_count(), 0);
        assert_eq!(d.tracked_instruments(), LIVE_UNIVERSE as usize);
    }

    #[test]
    fn test_with_capacity_bounds_the_table_and_reports_it() {
        let d = TickGapDetector::with_capacity(8, DetectorConfig::default());
        assert_eq!(d.tracked_instruments(), 0);
        assert_eq!(d.refused_count(), 0);
    }

    #[test]
    fn test_reset_session_clears_state_but_keeps_capacity() {
        let mut d = detector();
        d.observe(obs(NIFTY, 1_000, 10, 0, 0));
        d.observe(obs(BANKNIFTY, 1_000, 10, 0, 0));
        assert_eq!(d.tracked_instruments(), 2);

        d.reset_session();
        assert_eq!(d.tracked_instruments(), 0, "session state must be cleared");

        // Still usable afterwards, and a post-reset tick is FirstSight again
        // rather than inheriting yesterday's cumulative volume — which would
        // otherwise read as a huge regression at every session start.
        let after = d.observe(obs(NIFTY, 2_000, 1, 0, 0));
        assert!(!after.suspects_loss());
        assert_eq!(d.tracked_instruments(), 1);
    }

    #[test]
    fn test_tracked_instruments_and_refused_count_reflect_real_activity() {
        let mut d = TickGapDetector::with_capacity(2, DetectorConfig::default());
        assert_eq!((d.tracked_instruments(), d.refused_count()), (0, 0));
        d.observe(obs(NIFTY, 1_000, 1, 0, 0));
        assert_eq!((d.tracked_instruments(), d.refused_count()), (1, 0));
        // A repeat of a known instrument must not consume another slot.
        d.observe(obs(NIFTY, 1_001, 2, 0, 10));
        assert_eq!((d.tracked_instruments(), d.refused_count()), (1, 0));
        d.observe(obs(BANKNIFTY, 1_000, 1, 0, 0));
        assert_eq!((d.tracked_instruments(), d.refused_count()), (2, 0));
        d.observe(obs((99, ExchangeSegment::IdxI), 1_000, 1, 0, 0));
        assert_eq!((d.tracked_instruments(), d.refused_count()), (2, 1));
    }

    // -----------------------------------------------------------------------
    // Old-vs-new equality (plan ITEM DT, 2026-10-30). `observe` now probes the
    // index itself and assigns or refuses out of line; `reference_observe` is
    // the body it replaced, driven side by side over random operation
    // sequences. The reference reaches assignment and refusal through
    // `slot_for`, which shares `assign_slot` with the new path, so this pins
    // `observe`'s own routing (hit, assign, refuse); what `assign_slot` does is
    // pinned by the refusal-count and capacity tests above.
    // -----------------------------------------------------------------------

    fn reference_observe(d: &mut TickGapDetector, obs: TickObservation) -> TickAssessment {
        let Some(slot) = d.slot_for(obs.key) else {
            return TickAssessment {
                ltt: LttVerdict::FirstSight,
                volume: VolumeVerdict::FirstSight,
                oi: OiVerdict::FirstSight,
                refused: true,
            };
        };
        d.observe_slot(slot, obs)
    }

    fn assert_same_state(a: &TickGapDetector, b: &TickGapDetector) {
        assert_eq!(a.slots, b.slots);
        assert_eq!(a.index.len(), b.index.len());
        for (key, slot) in &a.index {
            assert_eq!(b.index.get(key), Some(slot));
        }
        assert_eq!(a.next_slot, b.next_slot);
        assert_eq!(a.refused_count, b.refused_count);
    }

    #[derive(Debug, Clone)]
    enum Op {
        Observe(u8, u32, u32, u32, u64),
        ObserveTracked(u8, u32, u32, u32, u64),
        Seed(u8, u64),
        Reset,
    }

    fn op() -> impl Strategy<Value = Op> {
        // Small key space and a capacity of 4 so the table fills and refuses.
        let key = 0u8..8;
        prop_oneof![
            8 => (key.clone(), 0u32..20, 0u32..50, 0u32..5, 0u64..10_000)
                .prop_map(|(k, l, v, o, m)| Op::Observe(k, l, v, o, m)),
            2 => (key.clone(), 0u32..20, 0u32..50, 0u32..5, 0u64..10_000)
                .prop_map(|(k, l, v, o, m)| Op::ObserveTracked(k, l, v, o, m)),
            2 => (key, 0u64..10_000).prop_map(|(k, m)| Op::Seed(k, m)),
            1 => Just(Op::Reset),
        ]
    }

    fn op_key(k: u8) -> InstrumentKey {
        // Two segments share each id, so the composite key is exercised.
        let segment = if k.is_multiple_of(2) {
            ExchangeSegment::NseFno
        } else {
            ExchangeSegment::NseEquity
        };
        (u64::from(k / 2), segment)
    }

    proptest! {
        #[test]
        fn proptest_observe_matches_the_previous_body(ops in proptest::collection::vec(op(), 1..200)) {
            let mut new = TickGapDetector::with_capacity(4, DetectorConfig::default());
            let mut old = TickGapDetector::with_capacity(4, DetectorConfig::default());
            for op in ops {
                match op {
                    Op::Observe(k, l, v, o, m) => {
                        let obs = obs(op_key(k), l, v, o, m);
                        prop_assert_eq!(new.observe(obs), reference_observe(&mut old, obs));
                    }
                    Op::ObserveTracked(k, l, v, o, m) => {
                        let obs = obs(op_key(k), l, v, o, m);
                        prop_assert_eq!(new.observe_tracked(obs), old.observe_tracked(obs));
                    }
                    Op::Seed(k, m) => {
                        prop_assert_eq!(new.seed(op_key(k), m), old.seed(op_key(k), m));
                    }
                    Op::Reset => {
                        new.reset_session();
                        old.reset_session();
                    }
                }
                assert_same_state(&new, &old);
            }
        }
    }

    #[test]
    fn test_observe_refusal_at_capacity_matches_the_previous_body() {
        let mut new = TickGapDetector::with_capacity(1, DetectorConfig::default());
        let mut old = TickGapDetector::with_capacity(1, DetectorConfig::default());
        for (key, ltt) in [(NIFTY, 1), (BANKNIFTY, 2), (BANKNIFTY, 3), (NIFTY, 4)] {
            let o = obs(key, ltt, ltt, 0, u64::from(ltt));
            assert_eq!(new.observe(o), reference_observe(&mut old, o));
            assert_same_state(&new, &old);
        }
        assert_eq!(new.refused_count(), 2);
        assert_eq!(new.tracked_instruments(), 1);
    }

    #[test]
    fn test_seed_idempotence_and_reset_session_keep_seeded() {
        let mut d = detector();
        assert!(d.seed(NIFTY, 1_000));
        // Re-seeding a silent instrument later must NOT advance last_seen_millis.
        assert!(d.seed(NIFTY, 50_000));
        let mut reports = Vec::new();
        d.scan_silence(70_000, |r| reports.push(r));
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].verdict, SilenceVerdict::NeverTicked);
        assert_eq!(reports[0].silent_millis, 69_000);

        // After ticks arrive on Day D, reset_session_keep_seeded preserves the
        // seeded slot while clearing cumulative volume so Day D+1 is FirstSight.
        let _ = d.observe(obs(NIFTY, 1_779_355_000, 5_000_000, 100, 71_000));
        d.reset_session_keep_seeded(100_000);
        assert_eq!(d.tracked_instruments(), 1);
        let day2 = d.observe(obs(NIFTY, 1_779_400_000, 500, 100, 101_000));
        assert_eq!(day2.volume, VolumeVerdict::FirstSight);
    }

    #[test]
    fn test_reset_session_keep_seeded_preserves_slot_used_for_silence_scans() {
        let mut d = detector();
        assert!(d.seed(NIFTY, 1_000));
        assert!(d.seed(BANKNIFTY, 1_000));
        let _ = d.observe(obs(NIFTY, 1_779_355_000, 100, 10, 2_000));
        let _ = d.observe(obs(BANKNIFTY, 1_779_355_000, 100, 10, 2_000));

        // Midnight rollover keeps slots seeded at t = 100_000.
        d.reset_session_keep_seeded(100_000);
        assert_eq!(d.tracked_instruments(), 2);

        // Before any Day D+1 tick arrives, scan_silence MUST report NeverTicked
        // for both instruments (previously silently returned 0 because slot.used was cleared).
        let mut reports = Vec::new();
        d.scan_silence(170_000, |r| reports.push(r));
        assert_eq!(reports.len(), 2);
        assert!(
            reports
                .iter()
                .all(|r| r.verdict == SilenceVerdict::NeverTicked)
        );

        // Warm up NIFTY on Day D+1 then let it go silent; BANKNIFTY stays NeverTicked.
        for i in 1..=25u32 {
            let t = 171_000 + u64::from(i) * 1_000;
            let _ = d.observe(obs(NIFTY, 1_779_400_000 + i, i * 100, 50, t));
        }
        reports.clear();
        d.scan_silence(300_000, |r| reports.push(r));
        assert!(
            reports
                .iter()
                .any(|r| r.key == NIFTY && r.verdict == SilenceVerdict::Exceeded),
            "warmed Day D+1 instrument must trigger Exceeded after silence: {reports:?}"
        );
        assert!(
            reports
                .iter()
                .any(|r| r.key == BANKNIFTY && r.verdict == SilenceVerdict::NeverTicked),
            "unticked Day D+1 instrument must still trigger NeverTicked: {reports:?}"
        );
    }

    /// The replay-to-live hand-over: replayed ticks no longer count as
    /// delivery, while slots, seeds and the refusal count survive.
    #[test]
    fn test_forget_replayed_ticks_keeps_slots_and_the_refusal_count() {
        let mut d = TickGapDetector::with_capacity(2, DetectorConfig::default());
        assert!(d.seed(NIFTY, 1_000));
        assert!(d.seed(BANKNIFTY, 1_000));
        assert!(!d.seed((99, ExchangeSegment::IdxI), 1_000), "table full");
        for i in 1..=25u32 {
            let t = 1_000 + u64::from(i) * 1_000;
            let _ = d.observe_tracked(obs(NIFTY, 1_779_355_000 + i, i * 100, 0, t));
        }
        let slots = |d: &TickGapDetector, now: u64| {
            let mut out = Vec::new();
            d.scan_silence_slots(now, |slot, r| out.push((slot, r.key, r.verdict)));
            out
        };
        assert_eq!(
            slots(&d, 900_000),
            vec![
                (0, NIFTY, SilenceVerdict::Exceeded),
                (1, BANKNIFTY, SilenceVerdict::NeverTicked),
            ],
            "control: the replay marked NIFTY as ticked"
        );
        assert!(d.last_trade_millis(NIFTY).is_some(), "control");

        d.forget_replayed_ticks(100_000);

        assert_eq!(
            slots(&d, 900_000),
            vec![
                (0, NIFTY, SilenceVerdict::NeverTicked),
                (1, BANKNIFTY, SilenceVerdict::NeverTicked),
            ]
        );
        assert_eq!(d.last_trade_millis(NIFTY), None, "no replayed trade");
        assert_eq!(d.refused_count(), 1, "the boot refusal is not forgotten");
        assert_eq!(d.tracked_instruments(), 2);
        // The first live tick is a first sight, never a jump from the replay.
        let live = d.observe(obs(NIFTY, 1_779_400_000, 5_000_000, 0, 101_000));
        assert_eq!(live.volume, VolumeVerdict::FirstSight);
        assert_eq!(live.ltt, LttVerdict::FirstSight);
    }

    #[test]
    fn test_last_trade_millis_boundary_extreme_values() {
        let mut d = detector();
        // Untracked key -> None.
        assert_eq!(d.last_trade_millis(NIFTY), None);

        // Seeded-only key has never traded -> None.
        assert!(d.seed(NIFTY, 1_000));
        assert_eq!(d.last_trade_millis(NIFTY), None);

        // First observation establishes snapshot volume (not a trade).
        let _ = d.observe(obs(NIFTY, 1_000, 100, 0, 2_000));
        assert_eq!(d.last_trade_millis(NIFTY), None);

        // Flat volume does not advance last_trade_millis.
        let _ = d.observe(obs(NIFTY, 1_001, 100, 0, 3_000));
        assert_eq!(d.last_trade_millis(NIFTY), None);

        // Volume rise records trade timestamp.
        let _ = d.observe(obs(NIFTY, 1_002, 101, 0, 4_000));
        assert_eq!(d.last_trade_millis(NIFTY), Some(4_000));

        // Backward volume (regression) must not update last_trade_millis.
        let _ = d.observe(obs(NIFTY, 1_003, 50, 0, 5_000));
        assert_eq!(d.last_trade_millis(NIFTY), Some(4_000));

        // Monotonic ceiling u64::MAX on a volume rise is preserved without overflow.
        let _ = d.observe(obs(NIFTY, 1_004, u32::MAX, 0, u64::MAX));
        assert_eq!(d.last_trade_millis(NIFTY), Some(u64::MAX));

        // Post-reset_session_keep_seeded and post-reset_session both return None.
        d.reset_session_keep_seeded(10_000);
        assert_eq!(d.last_trade_millis(NIFTY), None);
        d.reset_session();
        assert_eq!(d.last_trade_millis(NIFTY), None);
    }

    #[test]
    fn test_suspects_loss_boundary_thresholds() {
        let assessment = |ltt: LttVerdict, volume: VolumeVerdict, refused: bool| TickAssessment {
            ltt,
            volume,
            oi: OiVerdict::Unchanged,
            refused,
        };

        // Healthy and boundary non-anomalous variants must return false.
        assert!(
            !assessment(LttVerdict::FirstSight, VolumeVerdict::FirstSight, false).suspects_loss()
        );
        assert!(!assessment(LttVerdict::Repeated, VolumeVerdict::Unchanged, false).suspects_loss());
        assert!(
            !assessment(
                LttVerdict::Advanced { by_secs: u32::MAX },
                VolumeVerdict::Advanced { delta: u32::MAX },
                false,
            )
            .suspects_loss()
        );
        // Capacity refusal alone does not imply packet loss.
        assert!(
            !assessment(LttVerdict::FirstSight, VolumeVerdict::FirstSight, true).suspects_loss()
        );

        // Minimum-magnitude backward LTT triggers suspects_loss.
        assert!(
            assessment(
                LttVerdict::Backward { by_secs: 1 },
                VolumeVerdict::Unchanged,
                false,
            )
            .suspects_loss()
        );
        // Minimum-magnitude volume regression triggers suspects_loss.
        assert!(
            assessment(
                LttVerdict::Repeated,
                VolumeVerdict::Regressed {
                    previous: 1,
                    current: 0,
                },
                false,
            )
            .suspects_loss()
        );
        // Suspected volume gap triggers suspects_loss.
        assert!(
            assessment(
                LttVerdict::Advanced { by_secs: 1 },
                VolumeVerdict::SuspectedGap {
                    delta: 1,
                    baseline: 0,
                },
                false,
            )
            .suspects_loss()
        );
        // Both anomalous simultaneously still returns true.
        assert!(
            assessment(
                LttVerdict::Backward { by_secs: u32::MAX },
                VolumeVerdict::Regressed {
                    previous: u32::MAX,
                    current: 0,
                },
                false,
            )
            .suspects_loss()
        );
    }

    #[test]
    fn test_scan_silence_slots_boundary_limits() {
        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::default());

        // Empty detector emits zero reports at both time extremes.
        let mut seen = Vec::new();
        d.scan_silence_slots(0, |slot, report| seen.push((slot, report)));
        d.scan_silence_slots(u64::MAX, |slot, report| seen.push((slot, report)));
        assert!(seen.is_empty());

        // Seed two instruments and verify dense 0..n slot assignment plus saturating time bounds.
        assert!(d.seed(NIFTY, 10_000));
        assert!(d.seed(BANKNIFTY, 20_000));

        // now_millis < seeded timestamp saturates silent_millis to 0 without underflow.
        d.scan_silence_slots(5_000, |slot, report| seen.push((slot, report)));
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0, 0);
        assert_eq!(seen[0].1.key, NIFTY);
        assert_eq!(seen[0].1.silent_millis, 0);
        assert_eq!(seen[1].0, 1);
        assert_eq!(seen[1].1.key, BANKNIFTY);
        assert_eq!(seen[1].1.silent_millis, 0);

        // Extreme now_millis == u64::MAX computes saturating silent_millis without panic.
        seen.clear();
        d.scan_silence_slots(u64::MAX, |slot, report| seen.push((slot, report)));
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].1.silent_millis, u64::MAX - 10_000);
        assert_eq!(seen[0].1.verdict, SilenceVerdict::NeverTicked);
        assert_eq!(seen[1].1.silent_millis, u64::MAX - 20_000);
        assert_eq!(seen[1].1.verdict, SilenceVerdict::NeverTicked);

        // Post-reset emits zero reports.
        d.reset_session();
        seen.clear();
        d.scan_silence_slots(u64::MAX, |slot, report| seen.push((slot, report)));
        assert!(seen.is_empty());
    }

    #[test]
    fn test_wave46_bse_fno_cadence_floor_and_attach_warmup_while_idx_and_eq_stay_immediate() {
        let live = DetectorConfig::live_lane();
        let default = DetectorConfig::default();

        // NSE_FNO, BSE_FNO, and MCX_COMM receive the live cadence floor and attach warmup.
        for fno_seg in [
            ExchangeSegment::NseFno,
            ExchangeSegment::BseFno,
            ExchangeSegment::McxComm,
        ] {
            assert_eq!(
                live.judged_cadence_millis(fno_seg, 25_000),
                LIVE_FNO_CADENCE_FLOOR_MILLIS,
                "{fno_seg:?} below-floor cadence must be floored at LIVE_FNO_CADENCE_FLOOR_MILLIS"
            );
            assert_eq!(
                live.judged_cadence_millis(fno_seg, 90_000),
                90_000,
                "{fno_seg:?} above-floor cadence must keep its learned value"
            );
            assert_eq!(
                default.judged_cadence_millis(fno_seg, 25_000),
                25_000,
                "{fno_seg:?} must stay un-floored under DetectorConfig::default()"
            );

            assert!(
                live.in_attach_warmup(fno_seg, Some(1_000), 1_000),
                "{fno_seg:?} must be warming at attach instant"
            );
            assert!(
                live.in_attach_warmup(fno_seg, Some(1_000), 1_000 + LIVE_ATTACH_WARMUP_MILLIS - 1),
                "{fno_seg:?} must stay warming until LIVE_ATTACH_WARMUP_MILLIS elapses"
            );
            assert!(
                !live.in_attach_warmup(fno_seg, Some(1_000), 1_000 + LIVE_ATTACH_WARMUP_MILLIS),
                "{fno_seg:?} warmup must end at exact boundary LIVE_ATTACH_WARMUP_MILLIS"
            );
            assert!(
                !live.in_attach_warmup(fno_seg, None, 1_000),
                "{fno_seg:?} without an attach stamp must not warm up"
            );
            assert!(
                !default.in_attach_warmup(fno_seg, Some(1_000), 1_000),
                "{fno_seg:?} warmup must be off under DetectorConfig::default()"
            );
        }

        // Index (IDX_I, including BSE SENSEX 51), NSE cash equity, and all other
        // non-derivative segments remain immediate (no cadence floor, no attach warmup).
        for non_fno in [
            ExchangeSegment::IdxI,
            ExchangeSegment::NseEquity,
            ExchangeSegment::BseEquity,
            ExchangeSegment::NseCurrency,
            ExchangeSegment::BseCurrency,
        ] {
            assert_eq!(
                live.judged_cadence_millis(non_fno, 200),
                200,
                "{non_fno:?} must never receive fno_cadence_floor_millis"
            );
            assert!(
                !live.in_attach_warmup(non_fno, Some(1_000), 1_000),
                "{non_fno:?} must never receive attach_warmup_millis"
            );
        }
    }

    #[test]
    fn test_segment_session_end_secs_ist() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 6, 15).expect("summer");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 15).expect("winter");
        assert_eq!(
            segment_session_end_secs_ist(ExchangeSegment::McxComm, summer),
            tickvault_common::constants::MCX_CLOSE_SUMMER_SECS_OF_DAY_IST
        );
        assert_eq!(
            segment_session_end_secs_ist(ExchangeSegment::McxComm, winter),
            tickvault_common::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        );
        for seg in [
            ExchangeSegment::IdxI,
            ExchangeSegment::NseEquity,
            ExchangeSegment::NseFno,
            ExchangeSegment::BseEquity,
            ExchangeSegment::BseFno,
            ExchangeSegment::NseCurrency,
            ExchangeSegment::BseCurrency,
        ] {
            assert_eq!(
                segment_session_end_secs_ist(seg, summer),
                tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST
            );
            assert_eq!(
                segment_session_end_secs_ist(seg, winter),
                tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST
            );
        }
    }

    #[test]
    fn test_wave47_mcx_comm_end_to_end_warmup_and_cadence_floor() {
        const MCX_GOLD_FUT: InstrumentKey = (450_001, ExchangeSegment::McxComm);
        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        let attach = 1_000_000;
        assert!(d.seed(MCX_GOLD_FUT, attach));

        // During warmup: NeverTicked does not page yet.
        let r_warm = verdict_of(&d, MCX_GOLD_FUT, attach + 60_000).expect("mcx tracked");
        assert_eq!(r_warm.verdict, SilenceVerdict::NeverTicked);
        assert!(r_warm.warming_up);
        assert!(!r_warm.counts_toward_alarm());

        // Past warmup: a completely dead MCX subscription DOES count toward alarm.
        let r_dead =
            verdict_of(&d, MCX_GOLD_FUT, attach + LIVE_ATTACH_WARMUP_MILLIS + 1).expect("mcx");
        assert_eq!(r_dead.verdict, SilenceVerdict::NeverTicked);
        assert!(!r_dead.warming_up);
        assert!(r_dead.counts_toward_alarm());

        // After ticking, MCX_COMM gets the 60s cadence floor (600s ceiling) & alarm_sparse.
        for i in 1..=9_u32 {
            let t = attach + u64::from(i) * 3_000;
            d.observe(obs(MCX_GOLD_FUT, 1_000 + i, i * 5, 100, t));
        }
        let r_quiet = verdict_of(&d, MCX_GOLD_FUT, attach + 610_000).expect("mcx");
        assert!(!r_quiet.warming_up);
        assert_eq!(r_quiet.expected_millis, 600_000);
        assert_eq!(r_quiet.verdict, SilenceVerdict::Live);
        assert!(r_quiet.alarm_sparse);
        assert!(!r_quiet.counts_toward_alarm());
    }

    #[test]
    fn test_wave46_bse_fno_sensex_future_end_to_end_warmup_and_floor_vs_sensex_spot_immediate() {
        const SENSEX_SPOT: InstrumentKey = (51, ExchangeSegment::IdxI);
        const SENSEX_FUTURE: InstrumentKey = (850_001, ExchangeSegment::BseFno);

        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        let attach = 1_000_000;
        assert!(d.seed(SENSEX_SPOT, attach));
        assert!(d.seed(SENSEX_FUTURE, attach));
        assert!(d.seed(CASH_STOCK, attach));

        // 60 s after seed, before any tick: SENSEX spot (51, IDX_I) and NSE cash stock
        // count immediately (dead-class rollup), while BSE_FNO SENSEX future is warming.
        let spot_never = verdict_of(&d, SENSEX_SPOT, attach + 60_000).expect("sensex spot tracked");
        assert_eq!(spot_never.verdict, SilenceVerdict::NeverTicked);
        assert!(!spot_never.warming_up);
        assert!(spot_never.counts_toward_alarm());

        let eq_never = verdict_of(&d, CASH_STOCK, attach + 60_000).expect("cash stock tracked");
        assert_eq!(eq_never.verdict, SilenceVerdict::NeverTicked);
        assert!(!eq_never.warming_up);
        assert!(eq_never.counts_toward_alarm());

        let fut_never =
            verdict_of(&d, SENSEX_FUTURE, attach + 60_000).expect("sensex future tracked");
        assert_eq!(fut_never.verdict, SilenceVerdict::NeverTicked);
        assert!(fut_never.warming_up);
        assert!(!fut_never.counts_toward_alarm());

        // Past the 10 min warmup, a still-never-ticked BSE_FNO future DOES count
        // toward RISK-GAP-03 so a dead subscription is never masked forever.
        let fut_dead = verdict_of(&d, SENSEX_FUTURE, attach + LIVE_ATTACH_WARMUP_MILLIS + 1)
            .expect("sensex future tracked");
        assert_eq!(fut_dead.verdict, SilenceVerdict::NeverTicked);
        assert!(!fut_dead.warming_up);
        assert!(!fut_dead.alarm_sparse);
        assert!(fut_dead.counts_toward_alarm());

        // Now exercise a burst-then-quiet stream on all three keys.
        let mut live = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        assert!(live.seed(SENSEX_SPOT, attach));
        assert!(live.seed(SENSEX_FUTURE, attach));
        assert!(live.seed(CASH_STOCK, attach));
        for i in 1..=9_u32 {
            let t = attach + u64::from(i) * 3_000;
            live.observe(obs(SENSEX_SPOT, 1_000 + i, 0, 0, t));
            live.observe(obs(SENSEX_FUTURE, 1_000 + i, i * 10, 500, t));
            live.observe(obs(CASH_STOCK, 1_000 + i, i * 100, 0, t));
        }
        let last = attach + 27_000;

        // Past warmup (attach + 610 s, 583 s quiet): SENSEX future uses the 60 s
        // floor (10 * 60 s = 600 s ceiling) so it is Live & alarm_sparse, never paging;
        // SENSEX spot (51) and cash stock keep the un-floored 30 s ceiling and page.
        let fut_quiet =
            verdict_of(&live, SENSEX_FUTURE, attach + 610_000).expect("sensex future tracked");
        assert!(!fut_quiet.warming_up);
        assert_eq!(fut_quiet.expected_millis, 600_000);
        assert_eq!(fut_quiet.verdict, SilenceVerdict::Live);
        assert!(fut_quiet.alarm_sparse);
        assert!(!fut_quiet.counts_toward_alarm());

        let fut_stale =
            verdict_of(&live, SENSEX_FUTURE, last + 600_001).expect("sensex future tracked");
        assert_eq!(fut_stale.verdict, SilenceVerdict::Exceeded);
        assert!(!fut_stale.sparse);
        assert!(fut_stale.alarm_sparse);
        assert!(!fut_stale.counts_toward_alarm());

        for immediate_key in [SENSEX_SPOT, CASH_STOCK] {
            let r = verdict_of(&live, immediate_key, attach + 610_000).expect("immediate tracked");
            assert!(!r.warming_up);
            assert_eq!(r.expected_millis, DEFAULT_SILENCE_FLOOR_MILLIS);
            assert_eq!(r.verdict, SilenceVerdict::Exceeded);
            assert!(!r.alarm_sparse);
            assert!(r.counts_toward_alarm());
        }
    }

    #[test]
    fn test_wave53_mark_far_expiry_suppresses_alarm_while_keeping_never_ticked_verdict() {
        const LEAP_OPTION: InstrumentKey = (700_001, ExchangeSegment::NseFno);
        const NEAR_OPTION: InstrumentKey = (700_002, ExchangeSegment::NseFno);
        const UNSEEDED: InstrumentKey = (700_999, ExchangeSegment::NseFno);

        let mut d = TickGapDetector::with_capacity(4, DetectorConfig::live_lane());
        let attach = 1_000_000;
        assert!(d.seed(LEAP_OPTION, attach));
        assert!(d.seed(NEAR_OPTION, attach));

        // Marking an unseeded instrument is a safe O(1) no-op.
        d.mark_far_expiry(UNSEEDED);
        assert_eq!(d.tracked_instruments(), 2);
        assert_eq!(d.refused_count(), 0);

        // Mark only the far-expiry LEAP option.
        d.mark_far_expiry(LEAP_OPTION);

        // Past the 10-minute attach warmup, the untraded LEAP retains its raw
        // `NeverTicked` verdict for class rollup, while `alarm_sparse = true`
        // prevents single-contract RISK-GAP-03 Telegram pages.
        let past_warmup = attach + LIVE_ATTACH_WARMUP_MILLIS + 1;
        let leap = verdict_of(&d, LEAP_OPTION, past_warmup).expect("leap tracked");
        assert_eq!(leap.verdict, SilenceVerdict::NeverTicked);
        assert!(!leap.warming_up);
        assert!(!leap.sparse);
        assert!(leap.alarm_sparse);
        assert!(!leap.counts_toward_alarm());

        // The unmarked near-expiry option still counts toward RISK-GAP-03.
        let near = verdict_of(&d, NEAR_OPTION, past_warmup).expect("near tracked");
        assert_eq!(near.verdict, SilenceVerdict::NeverTicked);
        assert!(!near.warming_up);
        assert!(!near.alarm_sparse);
        assert!(near.counts_toward_alarm());

        // `reset_session_keep_seeded` / `forget_replayed_ticks` preserves the flag.
        let rollover = past_warmup + 10_000;
        d.forget_replayed_ticks(rollover);
        let leap_after_rollover =
            verdict_of(&d, LEAP_OPTION, rollover + LIVE_ATTACH_WARMUP_MILLIS + 1)
                .expect("leap still tracked");
        assert_eq!(leap_after_rollover.verdict, SilenceVerdict::NeverTicked);
        assert!(leap_after_rollover.alarm_sparse);
        assert!(!leap_after_rollover.counts_toward_alarm());

        // Full `reset_session` clears slots and `far_expiry_option`.
        d.reset_session();
        assert!(d.seed(LEAP_OPTION, rollover));
        let leap_fresh = verdict_of(&d, LEAP_OPTION, rollover + LIVE_ATTACH_WARMUP_MILLIS + 1)
            .expect("re-seeded leap");
        assert!(!leap_fresh.alarm_sparse);
        assert!(leap_fresh.counts_toward_alarm());
    }

    #[test]
    fn test_wave58_giftnifty_idx_i_exempt_from_never_ticked_alarm() {
        const GIFT_IDX: InstrumentKey = (
            tickvault_common::constants::GIFTNIFTY_INDEX_SECURITY_ID,
            ExchangeSegment::IdxI,
        );
        const SAME_ID_EQ: InstrumentKey = (
            tickvault_common::constants::GIFTNIFTY_INDEX_SECURITY_ID,
            ExchangeSegment::NseEquity,
        );
        const NIFTY_IDX: InstrumentKey = (13, ExchangeSegment::IdxI);

        let mut d = TickGapDetector::with_capacity(8, DetectorConfig::live_lane());
        let seed_at = 1_000_000;
        assert!(d.seed(GIFT_IDX, seed_at));
        assert!(d.seed(SAME_ID_EQ, seed_at));
        assert!(d.seed(NIFTY_IDX, seed_at));

        let scan_at = seed_at + LIVE_ATTACH_WARMUP_MILLIS + 120_000;

        // GIFTNIFTY (5024, IDX_I) never emits live ticks on Dhan: retains raw
        // `NeverTicked` while suppressing `RISK-GAP-03` (`counts_toward_alarm == false`).
        let gift = verdict_of(&d, GIFT_IDX, scan_at).expect("GIFTNIFTY tracked");
        assert_eq!(gift.verdict, SilenceVerdict::NeverTicked);
        assert!(!gift.sparse);
        assert!(gift.alarm_sparse);
        assert!(!gift.counts_toward_alarm());

        // Composite key I-P1-11: same numeric id on NSE_EQ and other IDX_I spots still alarm.
        let eq = verdict_of(&d, SAME_ID_EQ, scan_at).expect("NSE_EQ 5024 tracked");
        assert_eq!(eq.verdict, SilenceVerdict::NeverTicked);
        assert!(!eq.alarm_sparse);
        assert!(eq.counts_toward_alarm());

        let nifty = verdict_of(&d, NIFTY_IDX, scan_at).expect("NIFTY tracked");
        assert_eq!(nifty.verdict, SilenceVerdict::NeverTicked);
        assert!(!nifty.alarm_sparse);
        assert!(nifty.counts_toward_alarm());
    }
}
