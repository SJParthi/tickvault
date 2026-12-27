//! Stretches of time the paper fill chain cannot trust (plan item LF-6b).
//!
//! A candle overlapping one of these still goes to the strategy (its state
//! must advance), but any order it asks for is refused with the reason. A
//! range added while an order is already held is checked against that order
//! too (`LiveFillChain` hands every fresh range to the held-order book): its
//! decision candle and its fill seconds must both be trusted.
//!
//! * `tick_dropped`: ticks went missing from the live stream (`drop_seq`
//!   moved between two received ticks: the tap's own ring, a frame shed before
//!   the drain, or an abandoned frame tail). The missing ticks' exchange
//!   seconds are bounded below by the newest receipt seen before the drop
//!   minus [`MAX_DROP_LAG_SECS`] (delivery lag differs per instrument, so the
//!   newest exchange second seen is NOT a bound), and above by the wall clock
//!   of the next pass plus [`FUTURE_TICK_SKEW_SECS`] (a frame shed before the
//!   drain can be newer than the tick that reports it). Every candle
//!   overlapping that stretch, in every frame and for every instrument, reads
//!   tainted.
//! * `feed_gap`: no tick at all for [`FEED_GAP_NS`] of receipt time inside the
//!   session (the silence is measured from 09:15:00 at the earliest, so a
//!   quiet pre-open is not a gap). Detected when the gap ends (the next tick)
//!   AND while it lasts (each pass compares the wall clock with the last
//!   receipt), so a candle inside a gap is tainted before it is decided.
//! * `clock_step`: the wall clock moved more than [`CLOCK_STEP_NS`] against
//!   the monotonic clock between two passes; candles closed across the step
//!   were closed at the wrong instant.
//! * `chain_start`: the chain started after 09:15:00 (a restart): every
//!   candle open at the start holds only the ticks after it, and the volume
//!   baseline swallows the first tick's volume.
//!
//! # Complexity
//!
//! [`TaintRanges::add`]: O(1) (merges into the newest range when they touch).
//! [`TaintRanges::taint_of`]: O([`TAINT_RANGES_CAPACITY`]) = O(256) compares,
//! run only for a candle that produced an order (flagged, not O(1)). When the
//! ring is full the oldest range is folded into a floor: every candle opening
//! at or before the floor reads tainted, so an overflow only ever refuses more
//! orders, never fewer. No allocation after construction.

use tickvault_trading::brutex_host::live_candles::FUTURE_TICK_SKEW_SECS;

use super::timing::{FEED_WATCH_CLOSE_SOD, SESSION_CLOSE_SOD, SESSION_OPEN_SOD};

/// Receipt-time gap between two ticks, inside the session, that taints.
pub const FEED_GAP_NS: i64 = 2_000_000_000;
/// Wall-vs-monotonic disagreement between two passes that counts as a step.
pub const CLOCK_STEP_NS: i64 = 250_000_000;
/// Ranges kept before the oldest is folded into the floor.
pub const TAINT_RANGES_CAPACITY: usize = 256;
/// The largest delivery lag (receipt minus exchange second) a dropped tick is
/// assumed to have. The production maximum measured is 199 s (scope lock);
/// 300 s keeps a margin. A dropped tick lagging more than this is not
/// covered (honest limit).
pub const MAX_DROP_LAG_SECS: i64 = 300;
const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;

/// Why a candle is not trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaintReason {
    TickDropped,
    FeedGap,
    ClockStep,
    ChainStart,
}

impl TaintReason {
    /// The reason text written on the refusal row. O(1).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TickDropped => "tick_dropped",
            Self::FeedGap => "feed_gap",
            Self::ClockStep => "clock_step",
            Self::ChainStart => "chain_start",
        }
    }

    /// How many reasons there are.
    pub const COUNT: usize = 4;

    /// Every reason, in counter order. The metric label is [`Self::as_str`].
    pub const ALL: [Self; Self::COUNT] = [
        Self::TickDropped,
        Self::FeedGap,
        Self::ClockStep,
        Self::ChainStart,
    ];
}

#[derive(Debug, Clone, Copy)]
struct Range {
    lo: i64,
    hi: i64,
    reason: TaintReason,
}

/// A bounded set of tainted second ranges (IST epoch seconds, inclusive).
#[derive(Debug)]
pub struct TaintRanges {
    ring: Vec<Range>,
    /// Index of the oldest range when the ring is full.
    head: usize,
    /// Candles opening at or before this second are tainted (overflow).
    floor: Option<(i64, TaintReason)>,
    added: [u64; TaintReason::COUNT],
    /// The hull of every range added or extended since the last
    /// [`Self::take_fresh`], with the first reason, for the held orders.
    fresh: Option<(i64, i64, TaintReason)>,
    /// A range of [`Self::fresh`] has another reason than a lost tick.
    fresh_beyond_drops: bool,
}

impl Default for TaintRanges {
    fn default() -> Self {
        Self::new()
    }
}

impl TaintRanges {
    /// Cold; the only allocation.
    #[must_use]
    pub fn new() -> Self {
        Self {
            ring: Vec::with_capacity(TAINT_RANGES_CAPACITY),
            head: 0,
            floor: None,
            added: [0; TaintReason::COUNT],
            fresh: None,
            fresh_beyond_drops: false,
        }
    }

    /// Ranges added per reason, in [`TaintReason::ALL`] order.
    #[must_use]
    pub fn added(&self) -> [u64; TaintReason::COUNT] {
        self.added
    }

    /// Clears everything (a new trading day). O(1).
    pub fn clear(&mut self) {
        self.ring.clear();
        self.head = 0;
        self.floor = None;
        self.fresh = None;
        self.fresh_beyond_drops = false;
    }

    /// Marks seconds `lo..=hi` (either order) as untrusted and counts one
    /// range for `reason`. O(1).
    pub fn add(&mut self, a: i64, b: i64, reason: TaintReason) {
        let idx = reason as usize;
        self.added[idx] = self.added[idx].saturating_add(1);
        self.insert(a, b, reason);
    }

    /// [`Self::add`] without counting: widens a stretch already counted (an
    /// ongoing feed gap, a drop's upper bound). O(1).
    pub fn extend(&mut self, a: i64, b: i64, reason: TaintReason) {
        self.insert(a, b, reason);
    }

    /// The hull of the ranges added since the last call, or `None`. O(1).
    pub fn take_fresh(&mut self) -> Option<(i64, i64, TaintReason)> {
        self.fresh_beyond_drops = false;
        self.fresh.take()
    }

    /// Whether every range the next [`Self::take_fresh`] covers is a lost
    /// tick. O(1).
    #[must_use]
    pub fn fresh_only_drops(&self) -> bool {
        !self.fresh_beyond_drops
    }

    fn insert(&mut self, a: i64, b: i64, reason: TaintReason) {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        self.fresh_beyond_drops |= reason != TaintReason::TickDropped;
        self.fresh = Some(match self.fresh {
            Some((flo, fhi, fr)) => (flo.min(lo), fhi.max(hi), fr),
            None => (lo, hi, reason),
        });
        // Merge into the newest range when they touch and agree.
        let newest = if self.ring.len() < TAINT_RANGES_CAPACITY {
            self.ring.len().checked_sub(1)
        } else {
            Some((self.head + TAINT_RANGES_CAPACITY - 1) % TAINT_RANGES_CAPACITY)
        };
        if let Some(n) = newest {
            let r = &mut self.ring[n];
            if r.reason == reason && lo <= r.hi.saturating_add(1) && hi >= r.lo.saturating_sub(1) {
                r.lo = r.lo.min(lo);
                r.hi = r.hi.max(hi);
                return;
            }
        }
        let range = Range { lo, hi, reason };
        if self.ring.len() < TAINT_RANGES_CAPACITY {
            self.ring.push(range);
            return;
        }
        // Full: fold the oldest into the floor, then reuse its slot.
        let old = self.ring[self.head];
        self.floor = Some(match self.floor {
            Some((f, r)) if f >= old.hi => (f, r),
            _ => (old.hi, old.reason),
        });
        self.ring[self.head] = range;
        self.head = (self.head + 1) % TAINT_RANGES_CAPACITY;
    }

    /// The reason a candle covering `[open_secs, end_secs)` is untrusted, or
    /// `None`. See the module docs for the cost.
    #[must_use]
    pub fn taint_of(&self, open_secs: i64, end_secs: i64) -> Option<TaintReason> {
        self.taint_except(open_secs, end_secs, None)
    }

    /// [`Self::taint_of`], leaving out the ranges of reason `skip`: an order
    /// that stands on no candle is not touched by a mid-session start, but a
    /// drop, gap or step over the same seconds still counts. Same cost.
    #[must_use]
    pub fn taint_except(
        &self,
        open_secs: i64,
        end_secs: i64,
        skip: Option<TaintReason>,
    ) -> Option<TaintReason> {
        self.taint_of_except(open_secs, end_secs, skip)
    }

    /// [`Self::taint_of`], passing over ranges of reason `skip` (an exit of a
    /// trade held across a restart passes over the start's own range). The
    /// overflow floor is never passed over: it may hold other reasons too.
    #[must_use]
    pub fn taint_of_except(
        &self,
        open_secs: i64,
        end_secs: i64,
        skip: Option<TaintReason>,
    ) -> Option<TaintReason> {
        let last = end_secs.saturating_sub(1).max(open_secs);
        if let Some((f, r)) = self.floor
            && open_secs <= f
        {
            return Some(r);
        }
        self.ring
            .iter()
            .find(|r| r.lo <= last && r.hi >= open_secs && Some(r.reason) != skip)
            .map(|r| r.reason)
    }
}

/// `open_sod` IST of the day `ist_ns` falls in, IST epoch nanoseconds. O(1).
#[must_use]
// TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_live_fill_special_and_muhurat_session_windows
pub(crate) fn session_open_ns_at(ist_ns: i64, open_sod: i64) -> i64 {
    ist_ns
        .div_euclid(NANOS_PER_SEC)
        .div_euclid(SECS_PER_DAY)
        .saturating_mul(SECS_PER_DAY)
        .saturating_add(open_sod)
        .saturating_mul(NANOS_PER_SEC)
}

/// 09:15:00 IST of the day `ist_ns` falls in, IST epoch nanoseconds. O(1).
#[must_use]
pub fn session_open_ns(ist_ns: i64) -> i64 {
    session_open_ns_at(ist_ns, SESSION_OPEN_SOD)
}

/// Whether `ist_ns` lies in `[open_sod, close_sod)` of its day. O(1).
#[must_use]
// TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_live_fill_special_and_muhurat_session_windows
pub(crate) fn in_window_ns(ist_ns: i64, open_sod: i64, close_sod: i64) -> bool {
    let sod = ist_ns.div_euclid(NANOS_PER_SEC).rem_euclid(SECS_PER_DAY);
    (open_sod..close_sod).contains(&sod)
}

/// Whether `ist_ns` lies in 09:15:00-15:30:00 of its day. O(1).
#[must_use]
pub fn in_session_ns(ist_ns: i64) -> bool {
    in_window_ns(ist_ns, SESSION_OPEN_SOD, SESSION_CLOSE_SOD)
}

/// Whether `ist_ns` lies in 09:15:00 to `FEED_WATCH_CLOSE_SOD` of its day: the stretch the
/// feed-gap watch is armed, up to the end of F&O trading, so a held order
/// filling on seconds after the 15:30 strategy close still sees a stall
/// (LF-6b review round 2, finding 4). O(1).
#[must_use]
pub fn in_feed_watch_ns(ist_ns: i64) -> bool {
    in_window_ns(ist_ns, SESSION_OPEN_SOD, FEED_WATCH_CLOSE_SOD)
}

/// [`chain_start_taint`] parameterized by `[open_sod, close_sod)` for Muhurat
/// and special sessions. O(frames).
#[must_use]
// TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_live_fill_special_and_muhurat_session_windows
pub(crate) fn chain_start_taint_in_window(
    now_ist_ns: i64,
    frames_secs: &[u32],
    grid_open_sod: i64,
    open_sod: i64,
    close_sod: i64,
) -> Option<(i64, i64)> {
    let open_ns = session_open_ns_at(now_ist_ns, open_sod);
    if now_ist_ns <= open_ns || !in_window_ns(now_ist_ns, open_sod, close_sod) {
        return None;
    }
    let now_secs = now_ist_ns.div_euclid(NANOS_PER_SEC);
    let on_grid = now_secs
        .rem_euclid(SECS_PER_DAY)
        .saturating_sub(grid_open_sod);
    let left = frames_secs
        .iter()
        .map(|&f| i64::from(f.max(1)))
        .map(|f| f - on_grid.rem_euclid(f))
        .max()
        .unwrap_or(1);
    Some((
        open_ns.div_euclid(NANOS_PER_SEC),
        now_secs.saturating_add(left).saturating_sub(1),
    ))
}

/// The stretch a chain started at `now_ist_ns` cannot trust: from 09:15:00 of
/// the day to the last second of any candle open at the start, when the start
/// lies inside the session (strictly after 09:15:00); else `None`. Candles of
/// `frames_secs` are cut from `grid_open_sod` (0: midnight; 09:15:00 with
/// session bells). The next candle of each size is whole, so it is left alone.
/// O(frames).
#[must_use]
pub fn chain_start_taint(
    now_ist_ns: i64,
    frames_secs: &[u32],
    grid_open_sod: i64,
) -> Option<(i64, i64)> {
    chain_start_taint_in_window(
        now_ist_ns,
        frames_secs,
        grid_open_sod,
        SESSION_OPEN_SOD,
        SESSION_CLOSE_SOD,
    )
}

/// Whether loss count `seq` is ahead of `last` (wrapping, 32 bits). O(1).
#[inline]
fn seq_ahead(seq: u32, last: u32) -> bool {
    // APPROVED: wrapping distance read as signed; a count never moves 2^31.
    #[allow(clippy::cast_possible_wrap)]
    let d = seq.wrapping_sub(last) as i32;
    d > 0
}

/// Watches the tap's stream for drops and feed gaps, and the clocks for steps.
/// O(1) per tick and per pass, no allocation.
#[derive(Debug)]
pub struct StreamWatch {
    /// The tap's loss count carried by the last received tick; starts at 0,
    /// the count of a fresh tap.
    last_drop_seq: u32,
    /// Newest exchange second seen.
    max_exchange_secs: i64,
    last_receipt_ns: Option<i64>,
    last_pass: Option<(i64, i64)>,
    /// A drop's lower bound waiting for the next pass's wall clock to bound
    /// it above.
    drop_pending_lo: Option<i64>,
    /// The feed gap the passes are reporting while it lasts: its lower bound.
    gap_open_lo: Option<i64>,
}

impl Default for StreamWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamWatch {
    /// Cold.
    #[must_use]
    pub fn new() -> Self {
        Self {
            last_drop_seq: 0,
            max_exchange_secs: 0,
            last_receipt_ns: None,
            last_pass: None,
            drop_pending_lo: None,
            gap_open_lo: None,
        }
    }

    /// The lower bound of a silence ending at or after `prev_eff_ns`: the
    /// newest exchange second seen (lagging trades may still be missing) or
    /// the last receipt second, whichever is earlier, never before `open_ns`
    /// (the active session leg open). O(1).
    fn gap_lo(&self, prev_eff_ns: i64, open_ns: i64) -> i64 {
        let prev_secs = prev_eff_ns.div_euclid(NANOS_PER_SEC);
        let open_secs = open_ns.div_euclid(NANOS_PER_SEC);
        let raw = if self.max_exchange_secs > 0 {
            prev_secs.min(self.max_exchange_secs)
        } else {
            prev_secs
        };
        raw.max(open_secs)
    }

    /// One received tick: taints the stretch a drop or a feed gap could have
    /// touched. `in_session` gates the feed-gap check (09:15 to the F&O close, see
    /// [`in_feed_watch_ns`]). O(1).
    pub fn on_tick(
        &mut self,
        drop_seq: u32,
        exchange_secs: i64,
        receipt_ist_ns: i64,
        in_session: bool,
        taints: &mut TaintRanges,
    ) {
        self.on_tick_at(
            drop_seq,
            exchange_secs,
            receipt_ist_ns,
            in_session,
            SESSION_OPEN_SOD,
            taints,
        );
    }

    /// [`Self::on_tick`] anchored to the active day's `open_sod` (supports
    /// Muhurat and special sessions). O(1).
    // TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_live_fill_special_and_muhurat_session_windows
    pub(crate) fn on_tick_at(
        &mut self,
        drop_seq: u32,
        exchange_secs: i64,
        receipt_ist_ns: i64,
        in_session: bool,
        open_sod: i64,
        taints: &mut TaintRanges,
    ) {
        let receipt_secs = receipt_ist_ns.div_euclid(NANOS_PER_SEC);
        if seq_ahead(drop_seq, self.last_drop_seq) {
            self.note_drop(exchange_secs.max(receipt_secs), taints);
            self.last_drop_seq = drop_seq;
        }
        if let Some(prev) = self.last_receipt_ns
            && in_session
        {
            let open_ns = session_open_ns_at(receipt_ist_ns, open_sod);
            let prev_eff = prev.max(open_ns);
            if receipt_ist_ns.saturating_sub(prev_eff) >= FEED_GAP_NS {
                // Exchange seconds the gap may have hidden trades in: from the
                // newest second seen before it to this tick's second.
                let lo = self.gap_lo(prev_eff, open_ns);
                let hi = receipt_secs.max(exchange_secs);
                if self.gap_open_lo.is_some() {
                    // The passes already counted this gap while it lasted.
                    taints.extend(lo, hi, TaintReason::FeedGap);
                } else {
                    taints.add(lo, hi, TaintReason::FeedGap);
                }
            }
        }
        self.gap_open_lo = None;
        if self.last_receipt_ns.is_none_or(|p| receipt_ist_ns > p) {
            self.last_receipt_ns = Some(receipt_ist_ns);
        }
        if exchange_secs > self.max_exchange_secs {
            self.max_exchange_secs = exchange_secs;
        }
    }

    /// A loss the tap counted: taints from the newest receipt seen minus
    /// [`MAX_DROP_LAG_SECS`] (or from 0 with nothing received yet) to
    /// `newest_secs` plus [`FUTURE_TICK_SKEW_SECS`], and leaves the lower
    /// bound for the next pass to extend to its wall clock. O(1).
    fn note_drop(&mut self, newest_secs: i64, taints: &mut TaintRanges) {
        let lo = match self.last_receipt_ns {
            Some(prev) => {
                let by_lag = prev
                    .div_euclid(NANOS_PER_SEC)
                    .saturating_sub(MAX_DROP_LAG_SECS);
                if self.max_exchange_secs > 0 {
                    by_lag.min(self.max_exchange_secs)
                } else {
                    by_lag
                }
            }
            None => 0,
        };
        let hi = newest_secs.saturating_add(FUTURE_TICK_SKEW_SECS).max(lo);
        taints.add(lo, hi, TaintReason::TickDropped);
        // A frame shed before the drain may be newer than the tick that
        // reports it: the next pass bounds the stretch by its wall clock.
        self.drop_pending_lo = Some(self.drop_pending_lo.map_or(lo, |p| p.min(lo)));
    }

    /// The tap's loss total read OUT OF BAND (its low 32 bits, the same count
    /// the next queued tick's `drop_seq` will carry), before ticks still
    /// queued behind the loss are read: a loss ahead of the last one seen
    /// taints now, so no release can run on the seconds it touched. The
    /// queued ticks that later carry the same count, or an older one, taint
    /// nothing more. O(1).
    pub fn on_loss_total(&mut self, seq: u32, taints: &mut TaintRanges) {
        if seq_ahead(seq, self.last_drop_seq) {
            let newest = self
                .last_receipt_ns
                .map_or(0, |r| r.div_euclid(NANOS_PER_SEC))
                .max(self.max_exchange_secs);
            self.note_drop(newest, taints);
            self.last_drop_seq = seq;
        }
    }

    /// The newest receipt (IST ns) of a tick received today, if any. O(1).
    #[must_use]
    pub fn newest_receipt_ns(&self) -> Option<i64> {
        self.last_receipt_ns
    }

    /// One pass: bounds a pending drop by the wall clock, taints an ongoing
    /// feed gap, and compares the wall step with the monotonic step since the
    /// last pass, tainting the wall-clock stretch when they disagree by more
    /// than [`CLOCK_STEP_NS`]. Returns whether a step was seen. O(1).
    pub fn on_pass(&mut self, wall_ist_ns: i64, mono_ns: i64, taints: &mut TaintRanges) -> bool {
        self.on_pass_in_window(
            wall_ist_ns,
            mono_ns,
            SESSION_OPEN_SOD,
            FEED_WATCH_CLOSE_SOD,
            taints,
        )
    }

    /// [`Self::on_pass`] using the active day's `[open_sod, feed_watch_close_sod)`
    /// feed-gap watch window (supports Muhurat and special sessions). O(1).
    // TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_live_fill_special_and_muhurat_session_windows
    pub(crate) fn on_pass_in_window(
        &mut self,
        wall_ist_ns: i64,
        mono_ns: i64,
        open_sod: i64,
        feed_watch_close_sod: i64,
        taints: &mut TaintRanges,
    ) -> bool {
        let wall_secs = wall_ist_ns.div_euclid(NANOS_PER_SEC);
        if let Some(lo) = self.drop_pending_lo.take() {
            taints.extend(
                lo,
                wall_secs.saturating_add(FUTURE_TICK_SKEW_SECS).max(lo),
                TaintReason::TickDropped,
            );
        }
        if let Some(prev) = self.last_receipt_ns
            && in_window_ns(wall_ist_ns, open_sod, feed_watch_close_sod)
        {
            let open_ns = session_open_ns_at(wall_ist_ns, open_sod);
            let prev_eff = prev.max(open_ns);
            if wall_ist_ns.saturating_sub(prev_eff) >= FEED_GAP_NS {
                let lo = self.gap_lo(prev_eff, open_ns);
                if self.gap_open_lo.is_some() {
                    taints.extend(lo, wall_secs.max(lo), TaintReason::FeedGap);
                } else {
                    taints.add(lo, wall_secs.max(lo), TaintReason::FeedGap);
                    self.gap_open_lo = Some(lo);
                }
            }
        } else {
            self.gap_open_lo = None;
        }
        let mut stepped = false;
        let mut stepped_back = false;
        if let Some((pw, pm)) = self.last_pass {
            let dw = wall_ist_ns.saturating_sub(pw);
            let dm = mono_ns.saturating_sub(pm);
            if dw.saturating_sub(dm).abs() > CLOCK_STEP_NS {
                let a = pw.div_euclid(NANOS_PER_SEC);
                let b = wall_secs;
                // One second either side: a bar closed at the wrong instant
                // may end up to a second before the step.
                taints.add(
                    a.min(b).saturating_sub(1),
                    a.max(b).saturating_add(1),
                    TaintReason::ClockStep,
                );
                stepped = true;
                stepped_back = wall_ist_ns < pw;
            }
        }
        if stepped_back {
            if self.last_receipt_ns.is_some_and(|p| p > wall_ist_ns) {
                self.last_receipt_ns = Some(wall_ist_ns);
            }
            self.gap_open_lo = None;
        }
        self.last_pass = Some((wall_ist_ns, mono_ns));
        stepped
    }

    /// The newest loss count seen (the tap's running total, wrapping). O(1).
    #[must_use]
    pub fn drop_seq(&self) -> u32 {
        self.last_drop_seq
    }

    /// Forgets the previous day's seconds and passes. The drop count is kept:
    /// it is the tap's running total, not a per-day value. O(1).
    pub fn reset(&mut self) {
        let keep = self.last_drop_seq;
        *self = Self::new();
        self.last_drop_seq = keep;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// IST midnight of a trading day (a multiple of 86,400).
    const DAY: i64 = 1_779_321_600;
    const NS: i64 = 1_000_000_000;
    /// 10:00:00 IST, in session.
    const T10: i64 = DAY + 36_000;
    const SKEW: i64 = FUTURE_TICK_SKEW_SECS;

    /// Passing over the start's own range never passes over another one, nor
    /// over the overflow floor.
    #[test]
    fn test_taint_of_except_skips_one_reason_only() {
        let mut t = TaintRanges::new();
        t.add(1_000, 1_100, TaintReason::ChainStart);
        t.add(1_050, 1_060, TaintReason::FeedGap);
        let skip = Some(TaintReason::ChainStart);
        assert_eq!(t.taint_of(1_010, 1_020), skip);
        assert_eq!(t.taint_of_except(1_010, 1_020, skip), None);
        assert_eq!(
            t.taint_of_except(1_040, 1_055, skip),
            Some(TaintReason::FeedGap)
        );
        assert_eq!(t.taint_of_except(1_010, 1_020, None), skip);
        for i in 0..TAINT_RANGES_CAPACITY as i64 {
            t.add(2_000 + i * 10, 2_001 + i * 10, TaintReason::FeedGap);
        }
        assert!(t.taint_of_except(1_010, 1_020, skip).is_some());
        // The feed gap folded in under the start's own label still counts.
        assert!(t.taint_of_except(1_050, 1_055, skip).is_some());
    }

    #[test]
    fn test_taint_ranges_add_merge_and_taint_of() {
        let mut t = TaintRanges::new();
        assert_eq!(t.taint_of(100, 105), None);
        t.add(110, 104, TaintReason::TickDropped);
        assert_eq!(t.taint_of(100, 105), Some(TaintReason::TickDropped));
        assert_eq!(t.taint_of(100, 104), None, "end is exclusive");
        assert_eq!(t.taint_of(110, 115), Some(TaintReason::TickDropped));
        assert_eq!(t.taint_of(111, 120), None);
        // Touching ranges of one reason merge.
        t.add(111, 112, TaintReason::TickDropped);
        assert_eq!(t.ring.len(), 1);
        assert_eq!(t.taint_of(112, 113), Some(TaintReason::TickDropped));
        // A different reason does not merge.
        t.add(113, 113, TaintReason::FeedGap);
        assert_eq!(t.ring.len(), 2);
        assert_eq!(t.taint_of(113, 114), Some(TaintReason::FeedGap));
        assert_eq!(t.added(), [2, 1, 0, 0]);
        // `extend` widens without counting.
        t.extend(113, 130, TaintReason::FeedGap);
        assert_eq!(t.added(), [2, 1, 0, 0]);
        assert_eq!(t.taint_of(129, 130), Some(TaintReason::FeedGap));
        t.clear();
        assert_eq!(t.taint_of(100, 200), None);
        assert_eq!(t.take_fresh(), None, "clear forgets the fresh hull");
    }

    #[test]
    fn test_taint_except_leaves_out_one_reason_and_still_finds_the_others() {
        let mut t = TaintRanges::new();
        t.add(100, 500, TaintReason::ChainStart);
        assert_eq!(t.taint_of(200, 210), Some(TaintReason::ChainStart));
        let skip = Some(TaintReason::ChainStart);
        assert_eq!(t.taint_except(200, 210, skip), None);
        t.add(205, 206, TaintReason::FeedGap);
        assert_eq!(t.taint_of(200, 210), Some(TaintReason::ChainStart));
        assert_eq!(
            t.taint_except(200, 210, skip),
            Some(TaintReason::FeedGap),
            "not hidden behind the older range"
        );
        assert_eq!(t.taint_except(207, 210, skip), None);
    }

    #[test]
    fn test_take_fresh_returns_the_hull_since_the_last_call() {
        let mut t = TaintRanges::new();
        assert_eq!(t.take_fresh(), None);
        t.add(50, 60, TaintReason::FeedGap);
        t.add(10, 20, TaintReason::TickDropped);
        assert_eq!(t.take_fresh(), Some((10, 60, TaintReason::FeedGap)));
        assert_eq!(t.take_fresh(), None);
        t.extend(70, 70, TaintReason::ClockStep);
        assert_eq!(t.take_fresh(), Some((70, 70, TaintReason::ClockStep)));
    }

    /// A hull keeps its first reason, so a clock step merged behind a lost
    /// tick is told apart here.
    #[test]
    fn test_fresh_only_drops_sees_another_reason_merged_behind_a_lost_tick() {
        let mut t = TaintRanges::new();
        t.add(10, 20, TaintReason::TickDropped);
        assert!(t.fresh_only_drops());
        t.add(15, 16, TaintReason::ClockStep);
        assert!(!t.fresh_only_drops());
        assert_eq!(t.take_fresh(), Some((10, 20, TaintReason::TickDropped)));
        t.extend(30, 40, TaintReason::TickDropped);
        assert!(t.fresh_only_drops(), "judged per hull");
        t.add(30, 40, TaintReason::FeedGap);
        t.clear();
        assert!(t.fresh_only_drops());
    }

    #[test]
    fn test_taint_ranges_overflow_folds_into_a_floor_that_only_refuses_more() {
        let mut t = TaintRanges::new();
        for i in 0..(TAINT_RANGES_CAPACITY as i64 + 3) {
            t.add(i * 10, i * 10, TaintReason::ClockStep);
        }
        // The first three ranges were folded into the floor at second 20.
        assert_eq!(
            t.taint_of(5, 6),
            Some(TaintReason::ClockStep),
            "below the floor"
        );
        assert_eq!(t.taint_of(20, 21), Some(TaintReason::ClockStep));
        assert_eq!(
            t.taint_of(21, 22),
            None,
            "above the floor and between ranges"
        );
        assert_eq!(t.taint_of(30, 31), Some(TaintReason::ClockStep));
        let top = (TAINT_RANGES_CAPACITY as i64 + 2) * 10;
        assert_eq!(t.taint_of(top, top + 1), Some(TaintReason::ClockStep));
    }

    /// LF-6b review round 2, finding 4: the feed-gap watch is armed from
    /// 09:15:00 to `FEED_WATCH_CLOSE_SOD` (the end of F&O trading), past the 15:30 strategy
    /// close, and a stall at 15:30:20 is tainted by a pass.
    #[test]
    fn test_in_feed_watch_ns_runs_to_the_end_of_fo_trading() {
        assert!(!in_feed_watch_ns((DAY + 33_299) * NS));
        assert!(in_feed_watch_ns((DAY + 33_300) * NS));
        assert!(in_feed_watch_ns((DAY + 55_820) * NS));
        assert!(in_feed_watch_ns((DAY + 56_699) * NS));
        assert!(!in_feed_watch_ns((DAY + 56_700) * NS));
        let mut w = StreamWatch::new();
        let mut t = TaintRanges::new();
        w.on_tick(0, DAY + 55_810, (DAY + 55_810) * NS, true, &mut t);
        let wall = (DAY + 55_820) * NS;
        w.on_pass(wall, wall, &mut t);
        assert_eq!(
            t.taint_of(DAY + 55_815, DAY + 55_816),
            Some(TaintReason::FeedGap)
        );
    }

    #[test]
    fn test_session_open_ns_in_session_ns_and_chain_start_taint() {
        assert_eq!(session_open_ns(T10 * NS), (DAY + 33_300) * NS);
        assert!(in_session_ns(T10 * NS));
        assert!(!in_session_ns((DAY + 33_299) * NS));
        assert!(!in_session_ns((DAY + 55_800) * NS));
        // Before or at the open, or after the close: nothing to taint.
        assert_eq!(chain_start_taint((DAY + 30_000) * NS, &[60], 0), None);
        assert_eq!(chain_start_taint((DAY + 33_300) * NS, &[60], 0), None);
        assert_eq!(chain_start_taint((DAY + 56_000) * NS, &[60], 0), None);
        // A restart at 10:00:00.5: 09:15:00 to the last second of the longest
        // candle open then; the 10:05:00 candle is whole.
        assert_eq!(
            chain_start_taint(T10 * NS + 500_000_000, &[1, 300], 0),
            Some((DAY + 33_300, T10 + 299))
        );
    }

    /// Regression: the stretch ran one whole candle past the start, so the
    /// first candle built only from live ticks was refused too.
    #[test]
    fn test_regression_chain_start_taint_ends_with_the_candle_open_at_the_start() {
        let end = |sod: i64, frames: &[u32], grid: i64| {
            chain_start_taint((DAY + sod) * NS, frames, grid).map(|(_, hi)| hi - DAY)
        };
        // 10:16:00 on 15 minutes: to 10:29:59.
        assert_eq!(end(36_960, &[1, 60, 900], 0), Some(37_799));
        // The last second of a candle: that second only.
        assert_eq!(end(37_799, &[900], 0), Some(37_799));
        // Hours from midnight (to 10:59:59) and from 09:15:00 (to 11:14:59).
        assert_eq!(end(36_960, &[3_600], 0), Some(39_599));
        assert_eq!(end(36_960, &[3_600], SESSION_OPEN_SOD), Some(40_499));
        assert_eq!(end(36_960, &[], 0), Some(36_960));
    }

    /// LF-6b review finding 3: a loss read out of band taints once, from the
    /// newest receipt seen minus the lag bound, before the queued ticks that
    /// carry it (or an older count) arrive; those taint nothing more.
    #[test]
    fn test_stream_watch_on_loss_total_taints_once_and_newest_receipt_ns() {
        let mut w = StreamWatch::new();
        let mut t = TaintRanges::new();
        assert_eq!(w.newest_receipt_ns(), None);
        w.on_tick(0, T10, T10 * NS, false, &mut t);
        assert_eq!(w.newest_receipt_ns(), Some(T10 * NS));
        w.on_loss_total(0, &mut t);
        assert_eq!(
            t.added()[TaintReason::TickDropped as usize],
            0,
            "no new loss"
        );
        w.on_loss_total(2, &mut t);
        assert_eq!(t.added()[TaintReason::TickDropped as usize], 1);
        assert_eq!(w.drop_seq(), 2, "the newest loss count");
        assert_eq!(
            t.taint_of(T10 - MAX_DROP_LAG_SECS, T10 - MAX_DROP_LAG_SECS + 1),
            Some(TaintReason::TickDropped)
        );
        assert_eq!(t.taint_of(T10 + 5, T10 + 6), Some(TaintReason::TickDropped));
        // Queued ticks carrying an older or the same count change nothing.
        w.on_tick(1, T10 + 1, (T10 + 1) * NS, false, &mut t);
        w.on_tick(2, T10 + 1, (T10 + 1) * NS, false, &mut t);
        assert_eq!(t.added()[TaintReason::TickDropped as usize], 1);
        // The pass extends the stretch to its wall clock.
        w.on_pass((T10 + 200) * NS, 0, &mut t);
        assert_eq!(
            t.taint_of(T10 + 200, T10 + 201),
            Some(TaintReason::TickDropped)
        );
        // A later count still taints.
        w.on_tick(3, T10 + 2, (T10 + 2) * NS, false, &mut t);
        assert_eq!(t.added()[TaintReason::TickDropped as usize], 2);
    }

    #[test]
    fn test_stream_watch_drop_taint_reaches_back_by_the_lag_bound_and_on_to_the_wall() {
        let mut w = StreamWatch::new();
        let mut t = TaintRanges::new();
        w.on_tick(0, T10, T10 * NS, false, &mut t);
        w.on_tick(0, T10 + 5, (T10 + 5) * NS, false, &mut t);
        assert_eq!(t.taint_of(T10 - 400, T10 + 400), None);
        // Ticks lost between receipt T10+5 and the next received tick.
        w.on_tick(3, T10 + 7, (T10 + 5) * NS + 500_000_000, false, &mut t);
        let lo = T10 + 5 - MAX_DROP_LAG_SECS;
        assert_eq!(t.taint_of(lo, lo + 1), Some(TaintReason::TickDropped));
        assert_eq!(t.taint_of(lo - 1, lo), None);
        assert_eq!(
            t.taint_of(T10 + 7 + SKEW, T10 + 8 + SKEW),
            Some(TaintReason::TickDropped)
        );
        assert_eq!(t.taint_of(T10 + 8 + SKEW, T10 + 9 + SKEW), None);
        // The next pass bounds it by its wall clock (a shed frame can be newer
        // than the tick that reported it), without counting a second range.
        w.on_pass((T10 + 100) * NS, 0, &mut t);
        assert_eq!(
            t.taint_of(T10 + 100 + SKEW, T10 + 101 + SKEW),
            Some(TaintReason::TickDropped)
        );
        assert_eq!(t.added()[0], 1);
        // With nothing received yet, a drop reaches back to second 0.
        let mut w2 = StreamWatch::new();
        let mut t2 = TaintRanges::new();
        w2.on_tick(1, T10, T10 * NS, false, &mut t2);
        assert_eq!(t2.taint_of(0, 1), Some(TaintReason::TickDropped));
    }

    #[test]
    fn test_stream_watch_feed_gap_only_in_session_and_never_from_a_quiet_pre_open() {
        let mut w = StreamWatch::new();
        let mut t = TaintRanges::new();
        w.on_tick(0, T10, T10 * NS, true, &mut t);
        w.on_tick(0, T10 + 3, (T10 + 3) * NS, true, &mut t);
        assert_eq!(t.taint_of(T10 + 1, T10 + 2), Some(TaintReason::FeedGap));
        let mut w2 = StreamWatch::new();
        let mut t2 = TaintRanges::new();
        w2.on_tick(0, T10, T10 * NS, false, &mut t2);
        w2.on_tick(0, T10 + 3, (T10 + 3) * NS, false, &mut t2);
        assert_eq!(t2.taint_of(T10 - 10, T10 + 10), None);
        // A 1.9 s gap does not taint.
        let mut w3 = StreamWatch::new();
        let mut t3 = TaintRanges::new();
        w3.on_tick(0, T10, T10 * NS, true, &mut t3);
        w3.on_tick(0, T10 + 1, T10 * NS + 1_900_000_000, true, &mut t3);
        assert_eq!(t3.taint_of(T10 - 10, T10 + 10), None);
        // Pre-open ticks at 09:08, then the first session tick at 09:15:00.3:
        // the silence counts from 09:15:00, so the opening second is clean.
        let open = DAY + 33_300;
        let mut w4 = StreamWatch::new();
        let mut t4 = TaintRanges::new();
        w4.on_tick(0, DAY + 32_880, (DAY + 32_880) * NS, false, &mut t4);
        w4.on_tick(0, open, open * NS + 300_000_000, true, &mut t4);
        assert_eq!(t4.taint_of(open, open + 60), None);
    }

    #[test]
    fn test_stream_watch_on_pass_taints_a_gap_while_it_lasts_and_counts_it_once() {
        let mut w = StreamWatch::new();
        let mut t = TaintRanges::new();
        w.on_tick(0, T10, T10 * NS, true, &mut t);
        assert!(!w.on_pass(T10 * NS + 500_000_000, 0, &mut t));
        assert_eq!(t.taint_of(T10, T10 + 1), None);
        // 2.5 s with no tick: the pass taints up to the wall clock.
        w.on_pass(T10 * NS + 2_500_000_000, 2_000_000_000, &mut t);
        assert_eq!(t.taint_of(T10 + 2, T10 + 3), Some(TaintReason::FeedGap));
        w.on_pass((T10 + 4) * NS, 3_500_000_000, &mut t);
        assert_eq!(t.taint_of(T10 + 4, T10 + 5), Some(TaintReason::FeedGap));
        // The tick that ends it widens the same counted range.
        w.on_tick(0, T10 + 5, (T10 + 5) * NS, true, &mut t);
        assert_eq!(t.added()[1], 1, "one gap, counted once");
        assert_eq!(t.taint_of(T10 + 5, T10 + 6), Some(TaintReason::FeedGap));
        // Outside the session the passes never report a gap.
        let mut w2 = StreamWatch::new();
        let mut t2 = TaintRanges::new();
        let eve = DAY + 60_000;
        w2.on_tick(0, eve, eve * NS, false, &mut t2);
        w2.on_pass((eve + 10) * NS, 10 * NS, &mut t2);
        assert_eq!(t2.added(), [0, 0, 0, 0]);
    }

    #[test]
    fn test_stream_watch_on_pass_detects_steps_both_ways() {
        let mut w = StreamWatch::new();
        let mut t = TaintRanges::new();
        assert!(!w.on_pass(1_000_000_000_000, 0, &mut t));
        assert!(!w.on_pass(1_001_000_000_000, 1_000_000_000, &mut t));
        assert!(
            !w.on_pass(1_002_200_000_000, 2_000_000_000, &mut t),
            "200 ms drift"
        );
        // Wall jumps 5 s ahead of the monotonic clock.
        assert!(w.on_pass(1_008_200_000_000, 3_000_000_000, &mut t));
        assert_eq!(t.taint_of(1_004, 1_005), Some(TaintReason::ClockStep));
        // Wall steps back 3 s.
        assert!(w.on_pass(1_006_200_000_000, 4_000_000_000, &mut t));
        w.on_loss_total(3, &mut t);
        w.reset();
        assert_eq!(w.drop_seq(), 3, "the loss count is kept across a day");
        assert!(!w.on_pass(5, 9, &mut t));
    }

    proptest::proptest! {
        /// Against an oracle that knows every dropped tick: no candle that a
        /// dropped tick belonged to reads clean. Receipts rise; each tick's
        /// exchange second lags its receipt by its own 0..200 s, so exchange
        /// seconds are NOT monotone across instruments (finding 5).
        #[test]
        fn proptest_drop_taint_covers_every_dropped_ticks_candle(
            ticks in proptest::collection::vec(
                (0i64..3, 0i64..200, proptest::bool::ANY), 1..300),
            frame in proptest::sample::select(vec![1i64, 5, 60, 300]),
        ) {
            let mut w = StreamWatch::new();
            let mut t = TaintRanges::new();
            let mut receipt = T10;
            let mut dropped = 0u32;
            // (exchange second, was it dropped)
            let mut stream = Vec::new();
            for (step, lag, drop) in ticks {
                receipt += step;
                let secs = receipt - lag;
                stream.push((secs, drop));
                if drop {
                    dropped = dropped.wrapping_add(1);
                    continue;
                }
                w.on_tick(dropped, secs, receipt * NS, false, &mut t);
            }
            // A dropped tick after the last received tick has no successor yet,
            // so nothing has named it: excluded from the check.
            let last_received = stream.iter().rposition(|(_, d)| !d);
            for (i, (s, drop)) in stream.iter().enumerate() {
                if !*drop || last_received.is_none_or(|lr| i > lr) {
                    continue;
                }
                let open = s - s.rem_euclid(frame);
                proptest::prop_assert!(
                    t.taint_of(open, open + frame).is_some(),
                    "dropped tick at {} left its {}s candle clean", s, frame
                );
            }
        }
    }

    #[test]
    fn test_stream_watch_two_part_drill_part2_gap_clamps_lower_bound_to_part2_open() {
        let part1_open = 9 * 3600 + 15 * 60; // 09:15:00
        let part2_open = 11 * 3600 + 30 * 60; // 11:30:00
        let part2_feed_close = 12 * 3600 + 45 * 60; // 12:45:00
        let last_part1 = DAY + 9 * 3600 + 59 * 60 + 59; // 09:59:59
        let part2_start = DAY + part2_open; // 11:30:00
        let part2_gap_end = part2_start + 2; // 11:30:02

        // Path 1: pass detects Part-2 opening silence [11:30:00, 11:30:02] without bleeding to 09:59:59.
        let mut w_pass = StreamWatch::new();
        let mut t_pass = TaintRanges::new();
        w_pass.on_tick_at(
            0,
            last_part1,
            last_part1 * NS,
            true,
            part1_open,
            &mut t_pass,
        );
        w_pass.on_pass_in_window(
            part2_gap_end * NS,
            0,
            part2_open,
            part2_feed_close,
            &mut t_pass,
        );
        assert_eq!(t_pass.taint_of(last_part1, last_part1 + 1), None);
        assert_eq!(
            t_pass.taint_of(DAY + 10 * 3600 + 30 * 60, DAY + 10 * 3600 + 31 * 60),
            None
        );
        assert_eq!(t_pass.taint_of(part2_start - 1, part2_start), None);
        assert_eq!(
            t_pass.taint_of(part2_start, part2_start + 1),
            Some(TaintReason::FeedGap)
        );
        assert_eq!(
            t_pass.taint_of(part2_gap_end, part2_gap_end + 1),
            Some(TaintReason::FeedGap)
        );
        assert_eq!(t_pass.taint_of(part2_gap_end + 1, part2_gap_end + 2), None);

        // Path 2: direct Part-2 opening tick after 2s silence also taints [11:30:00, 11:30:02] only.
        let mut w_tick = StreamWatch::new();
        let mut t_tick = TaintRanges::new();
        w_tick.on_tick_at(
            0,
            last_part1,
            last_part1 * NS,
            true,
            part1_open,
            &mut t_tick,
        );
        w_tick.on_tick_at(
            0,
            part2_gap_end,
            part2_gap_end * NS,
            true,
            part2_open,
            &mut t_tick,
        );
        assert_eq!(t_tick.taint_of(last_part1, last_part1 + 1), None);
        assert_eq!(t_tick.taint_of(part2_start - 1, part2_start), None);
        assert_eq!(
            t_tick.taint_of(part2_start, part2_start + 1),
            Some(TaintReason::FeedGap)
        );
        assert_eq!(
            t_tick.taint_of(part2_gap_end, part2_gap_end + 1),
            Some(TaintReason::FeedGap)
        );
        assert_eq!(t_tick.taint_of(part2_gap_end + 1, part2_gap_end + 2), None);
    }
}
