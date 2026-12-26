//! In-memory strategy candles of any whole-second size, built from live ticks.
//!
//! Owner rule: "Never let a tick stamped at/after the boundary into the closing
//! candle". Exchange times are whole IST seconds since the Unix epoch (the same
//! field as [`TickInput::exchange_time_ist_secs`]), so IST midnight is an exact
//! multiple of 86,400. Every frame is aligned to IST midnight, whatever its
//! size: with `day = floor(secs / 86_400)` and `sod = secs mod 86_400`, a
//! candle of size `s` seconds has index `idx = floor(sod / s)` within its day,
//! opens at `day * 86_400 + idx * s` and ends at
//! `min(open + s, (day + 1) * 86_400)`, so the last candle of a day whose size
//! does not divide 86,400 is cut short at midnight and the next day starts a
//! fresh grid. A 5 s candle opened at 09:15:00 holds ticks stamped 09:15:00 to
//! 09:15:04 and closes at the boundary 09:15:05.000; a 7 s candle on any day
//! holds 09:14:59 to 09:15:05 (sod 33,299 = 4,757 × 7). A size of 86,400 s or
//! more is one candle per day. Buckets are ordered by the key
//! `day * ceil(86_400 / s) + idx`, which rises with time across midnight.
//!
//! That is the grid of [`LiveCandleBook::configure`]. A strategy tested by
//! brutex counts its candles from the 09:15:00 session open instead, so a
//! recipe with a `session` block uses [`LiveCandleBook::configure_in_session`]:
//! `idx = floor((sod - open) / s)`, the last candle cut at the session close, a
//! tick outside the session touches no candle of that size (and is not late).
//! Only the 1 s size, which feeds the paper fills after the close, keeps the
//! whole day; its seconds are the same on both grids.
//!
//! # Who closes a candle
//!
//! Whichever comes first, and the closing event is recorded on the bar:
//! * a tick of a LATER bucket (`close_by = Tick`, `trigger_ns` = that tick's
//!   receipt), which closes the open bar BEFORE it opens the next one; or
//! * the clock ([`LiveCandleBook::on_clock`], `close_by = Clock`,
//!   `trigger_ns` = the clock reading) once the bar's end boundary is at or
//!   before it.
//!
//! A tick whose bucket the clock has already passed, or that is older than
//! the bucket already open (or already closed) for its instrument and frame,
//! is LATE: it changes no bar and is counted per frame. Empty buckets emit
//! nothing; a jump over them is counted (`skipped_empty`).
//!
//! Inside the open bucket, a tick that is OLDER than the bar's last tick (its
//! exchange second is below the bar's last one, or its cumulative volume is
//! below the instrument's high mark) can only widen the high and low and add
//! to the tick count and volume; it never moves the close, the last exchange
//! second or the last receipt (an older packet must not overwrite the close).
//!
//! # Future-stamped ticks
//!
//! A tick whose exchange second is more than [`FUTURE_TICK_SKEW_SECS`] past
//! the reference second, `max(last clock reading's second, its receipt's
//! second)`, is refused ([`TickVerdict::RefusedFuture`], counted
//! `refused_future`): it opens, closes and changes nothing, and does not move
//! the volume baseline. Without this one bad stamp would close the real bar
//! early, open a far-future bucket and make every later real tick of that
//! instrument late until exchange time caught up.
//!
//! # Time scales
//!
//! `receipt_ns` and the clock reading are both IST epoch nanoseconds (UTC
//! epoch ns plus [`IST_OFFSET_NS`]); a caller with a UTC receipt adds the
//! offset. `close_delay_ns = trigger_ns - end boundary` is recorded as is: it
//! is negative only when the clock that stamped the trigger runs behind the
//! exchange.
//!
//! # Volume
//!
//! Per instrument, the bar volume is the rise of the vendor's cumulative day
//! volume since the previous accepted tick. The first tick of an instrument
//! contributes 0 (counted `baseline`). The baseline only moves UP: a
//! cumulative that falls (an out-of-order packet) adds 0 and is counted
//! `volume_down`, so a later in-order tick is not counted twice. Build a fresh
//! book each trading day: a vendor counter that restarts reads as
//! `volume_down` until it passes the old high.
//!
//! The live paper fill chain does not use that rule (LF-9 findings 8, 9 and
//! 10): it hands each tick the candle fold's own volume through
//! [`LiveCandleBook::on_trade`] ([`TradeVolume`]: the fold's per-tick delta on
//! its unwrapped, re-anchored cumulative; on a day's first trade, the delta
//! the fold credits to the first session bucket, the one holding 09:15:00;
//! and after a counter restart, nothing for the opening tick of each frame's
//! next bar, as the fold's next bucket starts on the live cumulative). So a
//! chain bar carries the volume of the stored candle of the same bucket: the
//! opening trade is no longer swallowed as a baseline, and a `u32`
//! cumulative wrap no longer reads as a fall for the rest of the day.
//! **Honest limit:** this holds where the chain's bucket grid is the fold's
//! (every frame whose size divides the 09:15 open's offset from midnight,
//! 1 s to 5 m and 15 m; a 10 m, 30 m or 60 m frame is midnight-aligned here
//! and 09:15-aligned in the fold, unless the book was configured in session),
//! and for ticks the fold folds in order; a
//! late tick the fold carries into a later bucket is not mirrored.
//!
//! # Complexity (honest)
//!
//! * [`LiveCandleBook::configure`]: cold, allocates once, O(keys × frames).
//! * [`LiveCandleBook::on_tick`]: one hash probe on the composite key, then
//!   O(frames) fixed work; no allocation (DHAT
//!   `tests/dhat_live_candles.rs`).
//! * [`LiveCandleBook::on_clock`]: O(frames) while no frame's due bound has
//!   passed. The bound is a per-frame lower bound on the earliest open end; a
//!   tick that closes a bar never RAISES it (only a clock scan does), so once
//!   the clock passes a frame's bound the call does one **O(open bars of that
//!   frame)** scan for that frame, up to the number of instruments, once per
//!   boundary crossed, even when ticks already closed every bar due at it.
//!   The scan resets the bound to the earliest end still open. No allocation
//!   either way (the open lists are pre-sized).

use std::collections::HashMap;

use super::InstrumentKey;
use super::engine::{BarInput, TickInput};
use super::session_grid::SessionSpan;
use crate::candles::multi_tf_aggregator::FOLD_FUTURE_TRADE_TIME_SKEW_SECS;

/// IST is UTC + 5:30, in nanoseconds.
pub const IST_OFFSET_NS: i64 = 19_800 * NANOS_PER_SEC;

const NANOS_PER_SEC: i64 = 1_000_000_000;
/// Most frames one book holds: `BarInput::timeframe` is a `u8` index.
pub const MAX_FRAMES: usize = 256;
/// Sentinel: no bucket opened yet for a slot.
const NO_BUCKET: i64 = i64::MIN;
/// Seconds in a day; IST midnight is a multiple of this in IST epoch seconds.
const SECS_PER_DAY: i64 = 86_400;
/// Most seconds a tick's exchange stamp may run ahead of the reference second
/// (`max(last clock second, receipt second)`) before it is refused. It is the
/// live candle fold's own margin, [`FOLD_FUTURE_TRADE_TIME_SKEW_SECS`] (60 s):
/// the fold treats a box clock up to 10 s behind the exchange as honest, so a
/// 5 s margin (the spot store's) would refuse every real tick while the clock
/// lags (review finding, 2026-11-12). Unlike the spot store, which keeps the
/// tick and caps its stamp, this book refuses it and counts it.
pub const FUTURE_TICK_SKEW_SECS: i64 = FOLD_FUTURE_TRADE_TIME_SKEW_SECS;

/// The market open, seconds after IST midnight (09:15:00): the candle fold's
/// session open (`tf_index::CANDLE_SESSION_OPEN_SECS_OF_DAY_IST`, pinned equal
/// by a test). The bucket holding it is a day's FIRST session bucket.
pub const MARKET_OPEN_SECS_OF_DAY: i64 = 33_300;

/// The volume one trade adds, as the live candle fold worked it out (LF-9):
/// see [`LiveCandleBook::on_trade`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TradeVolume {
    /// Added to every bar except a day's first session bucket.
    pub delta: u64,
    /// Added to the bar of a day's first session bucket (the one holding
    /// 09:15:00). Equal to `delta` except on a day's first trade.
    pub first_session_delta: u64,
    /// A stale packet: its cumulative is below the high mark the fold already
    /// holds (the fold's `is_stale_packet`). It widens the high and low but
    /// never moves a close, exactly as the fold's bucket does. An older trade
    /// that is NOT stale (an index tick at the same second with another
    /// price) is not flagged: it moves the close when its second is at or
    /// past the close's, as the fold's close does (LF-9 review).
    pub stale: bool,
    /// The fold re-anchored a vendor counter restart on this tick: in every
    /// frame, the next bar opened (by this tick or a later one) adds nothing
    /// for its opening tick, as the fold's next bucket does.
    pub restart: bool,
}

/// Why [`LiveCandleBook::configure`] refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("no instruments given")]
    EmptyKeys,
    #[error("no candle sizes given")]
    EmptyFrames,
    #[error("a candle size of 0 seconds")]
    ZeroFrame,
    #[error("instrument {0:?} listed twice")]
    DuplicateKey(InstrumentKey),
    #[error("candle size {0} s listed twice")]
    DuplicateFrame(u32),
    #[error("{0} candle sizes, at most {MAX_FRAMES}")]
    TooManyFrames(usize),
    #[error("{0} instruments, more than a u32 index holds")]
    TooManyKeys(usize),
}

/// Which event closed a bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseBy {
    Clock,
    Tick,
}

/// One closed candle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClosedBar {
    pub key: InstrumentKey,
    /// Index into the `frames_secs` given to `configure`.
    pub frame_index: u8,
    pub frame_secs: u32,
    /// First IST second the bar covers.
    pub bucket_open_secs: i64,
    /// The boundary: first IST second the bar does NOT cover.
    pub bucket_end_secs: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: u64,
    pub tick_count: u32,
    pub last_tick_exchange_secs: i64,
    pub last_tick_receipt_ns: i64,
    pub close_by: CloseBy,
    /// Receipt of the closing tick, or the clock reading (IST epoch ns).
    pub trigger_ns: i64,
    /// `trigger_ns - bucket_end_secs * 1e9`; not clamped.
    pub close_delay_ns: i64,
}

impl ClosedBar {
    /// The strategy engine's input; `timeframe` is the frame index, so pass
    /// `frames_secs` to `configure` in the recipe's `timeframes` order.
    #[must_use]
    pub fn to_bar_input(&self) -> BarInput {
        BarInput {
            key: self.key,
            timeframe: self.frame_index,
            open_ist_secs: self.bucket_open_secs,
            open: self.open,
            high: self.high,
            low: self.low,
            close: self.close,
            volume: self.volume,
        }
    }
}

/// A caller-owned, fixed-capacity buffer of closed bars: no allocation after
/// construction. A push past capacity is refused and counted; the first bars
/// are kept.
#[derive(Debug)]
pub struct ClosedBars {
    buf: Vec<ClosedBar>,
    cap: usize,
    overflowed: u64,
}

impl ClosedBars {
    /// Allocates once (cold).
    #[must_use]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            cap,
            overflowed: 0,
        }
    }
    /// O(1), no allocation. False when full (counted).
    pub fn push(&mut self, bar: ClosedBar) -> bool {
        if self.buf.len() >= self.cap {
            self.overflowed = self.overflowed.saturating_add(1);
            return false;
        }
        self.buf.push(bar);
        true
    }
    #[must_use]
    pub fn bars(&self) -> &[ClosedBar] {
        &self.buf
    }
    #[must_use]
    pub fn overflowed(&self) -> u64 {
        self.overflowed
    }
    /// Keeps capacity; resets the overflow count.
    pub fn clear(&mut self) {
        self.buf.clear();
        self.overflowed = 0;
    }
}

/// What happened to one tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickVerdict {
    /// Passed the checks; `late_frames` frames counted it late.
    Accepted {
        late_frames: u16,
    },
    RefusedUnknownKey,
    RefusedPrice,
    /// Exchange second more than [`FUTURE_TICK_SKEW_SECS`] past the reference
    /// second; changed nothing.
    RefusedFuture,
}

/// Counters the caller can read at any time.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Counters {
    pub accepted: u64,
    /// Late ticks, per frame index.
    pub late: Vec<u64>,
    pub refused_unknown: u64,
    pub refused_price: u64,
    /// Ticks stamped too far in the future (see [`FUTURE_TICK_SKEW_SECS`]).
    pub refused_future: u64,
    pub baseline: u64,
    pub volume_down: u64,
    pub closed_by_clock: u64,
    pub closed_by_tick: u64,
    /// Bars the caller's buffer had no room for.
    pub overflowed: u64,
    /// Empty buckets jumped over by a tick.
    pub skipped_empty: u64,
}

#[derive(Debug, Clone, Copy)]
struct Slot {
    /// Last bucket opened (open or closed since); `NO_BUCKET` before any.
    bucket: i64,
    is_open: bool,
    /// Position in the frame's open list while open.
    open_pos: u32,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: u64,
    tick_count: u32,
    last_exchange_secs: i64,
    last_receipt_ns: i64,
    /// True while `close` came only from stale (lower-cumulative) ticks so the
    /// first non-stale trade in this bucket always supersedes `close` without
    /// seeding `i64::MIN` into `last_exchange_secs`.
    close_is_stale: bool,
    /// A counter restart was seen since this frame last opened a bar: the
    /// next bar it opens starts at the live cumulative, so the tick that
    /// opens it adds nothing (the candle fold's `chain_broken`, LF-9).
    chain_broken: bool,
}

impl Slot {
    const EMPTY: Self = Self {
        bucket: NO_BUCKET,
        is_open: false,
        open_pos: 0,
        open: 0.0,
        high: 0.0,
        low: 0.0,
        close: 0.0,
        volume: 0,
        tick_count: 0,
        last_exchange_secs: 0,
        last_receipt_ns: 0,
        close_is_stale: false,
        chain_broken: false,
    };
}

/// Min-heap entry for a frame's open bars, ordered by earliest `end_ns`.
#[derive(Debug, Clone, Copy)]
struct OpenEntry {
    end_ns: i64,
    ki: u32,
}

#[derive(Debug)]
struct Frame {
    secs: u32,
    /// Size in seconds.
    size: i64,
    /// Buckets per IST day: `ceil((close - open) / size)`.
    per_day: i64,
    /// The seconds of day the grid covers, `[open, close)`: the whole day, or
    /// the session the recipe was tested on.
    span: SessionSpan,
    /// Buckets below this the clock has passed (the bucket key of the clock's
    /// second).
    min_live_bucket: i64,
    /// Exact earliest end (ns) of any open bar (`i64::MAX` when empty).
    next_due_ns: i64,
    /// Indexed binary min-heap of open bars ordered by `end_ns`, pre-sized to
    /// the key count so `on_clock` visits strictly due bars with zero alloc.
    open_heap: Vec<OpenEntry>,
}

impl Frame {
    /// Whether an IST second lies on this frame's grid (always, on the
    /// whole-day grid). O(1).
    #[inline]
    fn covers(&self, secs: i64) -> bool {
        let sod = secs.rem_euclid(SECS_PER_DAY);
        sod >= self.span.open_sod() && sod < self.span.close_sod()
    }

    /// The bucket key of an IST second: `day * per_day + idx`, rising with
    /// time across midnight. Before the grid's open it is the day's first
    /// bucket, from its close on the next day's first. O(1).
    #[inline]
    fn bucket_of(&self, secs: i64) -> i64 {
        let day = secs.div_euclid(SECS_PER_DAY);
        let sod = secs.rem_euclid(SECS_PER_DAY);
        let idx = if sod >= self.span.close_sod() {
            self.per_day
        } else {
            (sod - self.span.open_sod()).max(0) / self.size
        };
        day.saturating_mul(self.per_day).saturating_add(idx)
    }

    /// Whether bucket key `bucket` holds IST second `sec`. O(1).
    #[inline]
    fn holds(&self, bucket: i64, sec: i64) -> bool {
        self.covers(sec) && self.bucket_of(sec) == bucket
    }

    /// `(open, end)` IST seconds of a bucket key; the end is cut at the grid's
    /// close (the next IST midnight on the whole-day grid). O(1).
    #[inline]
    fn bounds(&self, bucket: i64) -> (i64, i64) {
        let day = bucket.div_euclid(self.per_day);
        let idx = bucket.rem_euclid(self.per_day);
        let midnight = day.saturating_mul(SECS_PER_DAY);
        let open = midnight
            .saturating_add(self.span.open_sod())
            .saturating_add(idx.saturating_mul(self.size));
        let end = open
            .saturating_add(self.size)
            .min(midnight.saturating_add(self.span.close_sod()));
        (open, end)
    }

    /// The end boundary of a bucket, in ns.
    #[inline]
    fn end_ns(&self, bucket: i64) -> i64 {
        self.bounds(bucket).1.saturating_mul(NANOS_PER_SEC)
    }
}

/// The candle book: every (instrument, frame) pair has one slot.
#[derive(Debug)]
pub struct LiveCandleBook {
    keys: Vec<InstrumentKey>,
    index: HashMap<InstrumentKey, u32, ahash::RandomState>,
    frames: Vec<Frame>,
    /// Dense, `key_index * frames.len() + frame_index`.
    slots: Vec<Slot>,
    /// Per key: highest cumulative volume seen; `None` before the first tick.
    last_cum: Vec<Option<u64>>,
    last_clock_ns: i64,
    counters: Counters,
    /// Bit `fi` set when the most recent [`Self::on_tick`] counted that tick
    /// late on frame `fi` ([`MAX_FRAMES`] bits). Reset at the start of every
    /// tick: 4 stores, no allocation.
    last_tick_late: [u64; MAX_FRAMES / 64],
    /// Configured session open (seconds of IST day); 0 on `SessionSpan::WHOLE_DAY`.
    session_open_sod: i64,
}

impl LiveCandleBook {
    // O(1) EXEMPT: begin — cold path: `configure` runs once before the session; it is the only place the book allocates.
    /// Sizes everything. Cold; the only allocation the book ever makes.
    ///
    /// # Errors
    /// Empty inputs, a zero size, a duplicate key or size, too many of either.
    pub fn configure(keys: &[InstrumentKey], frames_secs: &[u32]) -> Result<Self, ConfigError> {
        Self::configure_in_session(keys, frames_secs, SessionSpan::WHOLE_DAY)
    }

    /// [`Self::configure`] with every candle size cut from the session open
    /// and ended at its close, as brutex cuts them; the 1 s size keeps the
    /// whole day (see the module docs). Cold.
    ///
    /// # Errors
    /// As [`Self::configure`].
    pub fn configure_in_session(
        keys: &[InstrumentKey],
        frames_secs: &[u32],
        span: SessionSpan,
    ) -> Result<Self, ConfigError> {
        if keys.is_empty() {
            return Err(ConfigError::EmptyKeys);
        }
        if frames_secs.is_empty() {
            return Err(ConfigError::EmptyFrames);
        }
        if frames_secs.len() > MAX_FRAMES {
            return Err(ConfigError::TooManyFrames(frames_secs.len()));
        }
        let key_count =
            u32::try_from(keys.len()).map_err(|_| ConfigError::TooManyKeys(keys.len()))?;
        let mut frames = Vec::with_capacity(frames_secs.len());
        for (i, &secs) in frames_secs.iter().enumerate() {
            if secs == 0 {
                return Err(ConfigError::ZeroFrame);
            }
            if frames_secs[..i].contains(&secs) {
                return Err(ConfigError::DuplicateFrame(secs));
            }
            let size = i64::from(secs);
            let frame_span = if secs == 1 {
                SessionSpan::WHOLE_DAY
            } else {
                span
            };
            frames.push(Frame {
                secs,
                size,
                // `len + size - 1` over `size`: both above 0.
                per_day: (frame_span.len_secs() + size - 1) / size,
                span: frame_span,
                min_live_bucket: NO_BUCKET,
                next_due_ns: i64::MAX,
                open_heap: Vec::with_capacity(keys.len()),
            });
        }
        let mut index = HashMap::with_capacity_and_hasher(keys.len(), ahash::RandomState::new());
        for (i, &key) in keys.iter().enumerate() {
            // `i < key_count`, which fits a u32.
            let i = u32::try_from(i).unwrap_or(key_count);
            if index.insert(key, i).is_some() {
                return Err(ConfigError::DuplicateKey(key));
            }
        }
        let late = core::iter::repeat_n(0, frames.len()).collect();
        Ok(Self {
            keys: keys.to_vec(),
            index,
            slots: core::iter::repeat_n(Slot::EMPTY, keys.len() * frames.len()).collect(),
            frames,
            last_cum: core::iter::repeat_n(None, keys.len()).collect(),
            last_clock_ns: i64::MIN,
            counters: Counters {
                late,
                ..Counters::default()
            },
            last_tick_late: [0; MAX_FRAMES / 64],
            session_open_sod: span.open_sod(),
        })
    }
    // O(1) EXEMPT: end

    #[must_use]
    pub fn counters(&self) -> &Counters {
        &self.counters
    }

    /// Whether the most recent [`Self::on_tick`] counted its tick late on
    /// frame `fi` (false for a refused tick, and for `fi` out of range). The
    /// caller learns WHICH bars the late price belonged to: the bucket of the
    /// tick's exchange second in each frame where this is true. O(1).
    #[must_use]
    pub fn last_tick_late(&self, fi: usize) -> bool {
        if fi >= MAX_FRAMES {
            return false;
        }
        self.last_tick_late[fi / 64] & (1u64 << (fi % 64)) != 0
    }

    #[must_use]
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Bars currently open across all frames.
    #[must_use]
    pub fn open_bars(&self) -> usize {
        self.frames.iter().map(|f| f.open_heap.len()).sum()
    }

    /// [`Self::on_tick`] for a [`TickInput`].
    pub fn on_tick_input(&mut self, tick: &TickInput, out: &mut ClosedBars) -> TickVerdict {
        self.on_tick(
            tick.key,
            tick.exchange_time_ist_secs,
            tick.receipt_ns,
            tick.ltp,
            tick.cumulative_volume,
            out,
        )
    }

    /// A packet that carried NO new trade (a repeat quote, the first packet
    /// after a subscribe, a packet ending a replay gap): its trade time and
    /// price are old, so it touches no bar, but its cumulative volume is a
    /// valid baseline. Raises the instrument's baseline to `cum_volume` (seeds
    /// it when unset; never lowers it), so the next new trade's delta counts
    /// only volume traded after this packet. `false` for an unknown key.
    /// O(1) hash probe, no allocation.
    pub fn note_baseline_volume(&mut self, key: InstrumentKey, cum_volume: u64) -> bool {
        let Some(&ki) = self.index.get(&key) else {
            return false;
        };
        let slot = &mut self.last_cum[ki as usize];
        match *slot {
            None => {
                self.counters.baseline = self.counters.baseline.saturating_add(1);
                *slot = Some(cum_volume);
            }
            Some(prev) if cum_volume > prev => *slot = Some(cum_volume),
            Some(_) => {}
        }
        true
    }

    /// One live tick. O(1) hash probe plus O(frames); no allocation. The
    /// volume is worked out here from the vendor's raw cumulative (see the
    /// module docs); the live paper fill chain uses [`Self::on_trade`]
    /// instead, with the candle fold's own per-tick volume.
    pub fn on_tick(
        &mut self,
        key: InstrumentKey,
        exchange_secs: u32,
        receipt_ns: i64,
        ltp: f64,
        cum_volume: u64,
        out: &mut ClosedBars,
    ) -> TickVerdict {
        let ki = match self.admit(key, exchange_secs, receipt_ns, ltp) {
            Ok(ki) => ki,
            Err(v) => return v,
        };
        let mut volume_down = false;
        let delta = match self.last_cum[ki] {
            None => {
                self.counters.baseline = self.counters.baseline.saturating_add(1);
                self.last_cum[ki] = Some(cum_volume);
                0
            }
            Some(prev) if cum_volume < prev => {
                self.counters.volume_down = self.counters.volume_down.saturating_add(1);
                volume_down = true;
                0
            }
            Some(prev) => {
                self.last_cum[ki] = Some(cum_volume);
                cum_volume - prev
            }
        };
        self.fold(
            ki,
            i64::from(exchange_secs),
            receipt_ns,
            ltp,
            TradeVolume {
                delta,
                first_session_delta: delta,
                stale: volume_down,
                restart: false,
            },
            out,
        )
    }

    /// One live tick whose volume the CALLER worked out (LF-9 findings 8, 9
    /// and 10): the live candle fold's own per-tick delta, already unwrapped
    /// past a `u32` cumulative wrap, re-anchored after a counter restart and,
    /// on the day's first trade, credited to the first session bucket the way
    /// the stored candle is. The book's own cumulative baseline is neither
    /// read nor moved, so a bar here carries the volume the stored candle of
    /// the same bucket carries. `stale`: a stale packet, which never moves a
    /// close. O(1) hash probe plus O(frames); no allocation.
    pub fn on_trade(
        &mut self,
        key: InstrumentKey,
        exchange_secs: u32,
        receipt_ns: i64,
        ltp: f64,
        volume: TradeVolume,
        out: &mut ClosedBars,
    ) -> TickVerdict {
        let ki = match self.admit(key, exchange_secs, receipt_ns, ltp) {
            Ok(ki) => ki,
            Err(v) => return v,
        };
        self.fold(ki, i64::from(exchange_secs), receipt_ns, ltp, volume, out)
    }

    /// The key, price and future-stamp checks shared by [`Self::on_tick`] and
    /// [`Self::on_trade`]: the key index, or the refusal (counted). O(1).
    fn admit(
        &mut self,
        key: InstrumentKey,
        exchange_secs: u32,
        receipt_ns: i64,
        ltp: f64,
    ) -> Result<usize, TickVerdict> {
        self.last_tick_late = [0; MAX_FRAMES / 64];
        let Some(&ki) = self.index.get(&key) else {
            self.counters.refused_unknown = self.counters.refused_unknown.saturating_add(1);
            return Err(TickVerdict::RefusedUnknownKey);
        };
        if !ltp.is_finite() || ltp <= 0.0 {
            self.counters.refused_price = self.counters.refused_price.saturating_add(1);
            return Err(TickVerdict::RefusedPrice);
        }
        let secs = i64::from(exchange_secs);
        let reference_secs = self
            .last_clock_ns
            .div_euclid(NANOS_PER_SEC)
            .max(receipt_ns.div_euclid(NANOS_PER_SEC));
        // With no clock reading yet and no receipt (0 or less: a replayed frame
        // with no stamp), there is no reference to judge by: accept, as the
        // candle fold and the spot store do.
        let has_reference = self.last_clock_ns != i64::MIN || receipt_ns > 0;
        if has_reference && secs > reference_secs.saturating_add(FUTURE_TICK_SKEW_SECS) {
            // Before any bar or the volume baseline is touched.
            self.counters.refused_future = self.counters.refused_future.saturating_add(1);
            return Err(TickVerdict::RefusedFuture);
        }
        self.counters.accepted = self.counters.accepted.saturating_add(1);
        Ok(ki as usize)
    }

    /// Folds one admitted tick into every frame. O(frames), no allocation.
    fn fold(
        &mut self,
        ki: usize,
        secs: i64,
        receipt_ns: i64,
        ltp: f64,
        volume: TradeVolume,
        out: &mut ClosedBars,
    ) -> TickVerdict {
        let nf = self.frames.len();
        let mut late_frames: u16 = 0;
        let day_midnight = secs.div_euclid(SECS_PER_DAY).saturating_mul(SECS_PER_DAY);
        let default_open_sod = if self.session_open_sod > 0 {
            self.session_open_sod
        } else {
            MARKET_OPEN_SECS_OF_DAY
        };
        let first_differs = volume.first_session_delta != volume.delta;
        if volume.restart {
            for fi in 0..nf {
                self.slots[ki * nf + fi].chain_broken = true;
            }
        }
        for fi in 0..nf {
            let frame = &self.frames[fi];
            if !frame.covers(secs) {
                // Outside the session: no candle of this size holds it.
                continue;
            }
            let bucket = frame.bucket_of(secs);
            let open_sod = if frame.span.open_sod() > 0 {
                frame.span.open_sod()
            } else {
                default_open_sod
            };
            let market_open = day_midnight.saturating_add(open_sod);
            let delta = if first_differs && frame.holds(bucket, market_open) {
                volume.first_session_delta
            } else {
                volume.delta
            };
            let si = ki * nf + fi;
            let slot = self.slots[si];
            if bucket < frame.min_live_bucket
                || bucket < slot.bucket
                || (bucket == slot.bucket && !slot.is_open)
            {
                self.counters.late[fi] = self.counters.late[fi].saturating_add(1);
                late_frames = late_frames.saturating_add(1);
                self.last_tick_late[fi / 64] |= 1u64 << (fi % 64);
                continue;
            }
            if bucket == slot.bucket {
                let s = &mut self.slots[si];
                if ltp > s.high {
                    s.high = ltp;
                }
                if ltp < s.low {
                    s.low = ltp;
                }
                s.volume = s.volume.saturating_add(delta);
                s.tick_count = s.tick_count.saturating_add(1);
                // An older packet (older exchange second, or a cumulative
                // below the high mark) never overwrites a non-stale close; a
                // bar opened only on stale packets lets the first non-stale
                // trade supersede `close` regardless of exchange second.
                if !volume.stale && (s.close_is_stale || secs >= s.last_exchange_secs) {
                    s.close = ltp;
                    s.last_exchange_secs = secs;
                    s.last_receipt_ns = receipt_ns;
                    s.close_is_stale = false;
                } else if s.close_is_stale && secs >= s.last_exchange_secs {
                    s.close = ltp;
                    s.last_exchange_secs = secs;
                    s.last_receipt_ns = receipt_ns;
                }
                continue;
            }
            // A later bucket: close the open bar FIRST, then open this one.
            if slot.bucket != NO_BUCKET {
                let gap = bucket - slot.bucket - 1;
                self.counters.skipped_empty = self
                    .counters
                    .skipped_empty
                    .saturating_add(u64::try_from(gap).unwrap_or(0));
            }
            if slot.is_open {
                self.close_slot(ki, fi, CloseBy::Tick, receipt_ns, out);
                self.unlink_open(fi, si);
            }
            let end_ns = self.frames[fi].end_ns(bucket);
            self.slots[si] = Slot {
                bucket,
                is_open: true,
                open_pos: u32::MAX,
                open: ltp,
                high: ltp,
                low: ltp,
                close: ltp,
                // After a counter restart the fold opens this frame's next
                // bucket on the live cumulative: its opening tick adds 0.
                volume: if slot.chain_broken { 0 } else { delta },
                tick_count: 1,
                last_exchange_secs: secs,
                last_receipt_ns: receipt_ns,
                close_is_stale: volume.stale,
                chain_broken: false,
            };
            self.push_open(fi, si, ki as u32, end_ns);
        }
        TickVerdict::Accepted { late_frames }
    }

    /// The synced wall clock, IST epoch ns. Closes every open bar whose end
    /// boundary is at or before `now_ns`. A reading at or before an earlier
    /// one does nothing. C6 fix: O(frames) when nothing is due (`next_due_ns`
    /// is exact, updated on every tick-close via the indexed binary min-heap),
    /// and O(K_due log K_open) when due (never scans un-due open bars). No
    /// allocation.
    pub fn on_clock(&mut self, now_ns: i64, out: &mut ClosedBars) {
        if now_ns <= self.last_clock_ns {
            return;
        }
        self.last_clock_ns = now_ns;
        let now_secs = now_ns.div_euclid(NANOS_PER_SEC);
        let nf = self.frames.len();
        for fi in 0..nf {
            let live = self.frames[fi].bucket_of(now_secs);
            self.frames[fi].min_live_bucket = live;
            if self.frames[fi].next_due_ns > now_ns {
                continue;
            }
            while let Some(&top) = self.frames[fi].open_heap.first() {
                if top.end_ns > now_ns {
                    break;
                }
                let ki = top.ki as usize;
                let si = ki * nf + fi;
                self.close_slot(ki, fi, CloseBy::Clock, now_ns, out);
                self.unlink_open(fi, si);
            }
        }
    }

    /// Pushes the open bar of `(ki, fi)` to `out` and marks it closed.
    fn close_slot(
        &mut self,
        ki: usize,
        fi: usize,
        close_by: CloseBy,
        trigger_ns: i64,
        out: &mut ClosedBars,
    ) {
        let frame = &self.frames[fi];
        let si = ki * self.frames.len() + fi;
        let s = &mut self.slots[si];
        s.is_open = false;
        let (open_secs, end_secs) = frame.bounds(s.bucket);
        let bar = ClosedBar {
            key: self.keys[ki],
            frame_index: u8::try_from(fi).unwrap_or(u8::MAX),
            frame_secs: frame.secs,
            bucket_open_secs: open_secs,
            bucket_end_secs: end_secs,
            open: s.open,
            high: s.high,
            low: s.low,
            close: s.close,
            volume: s.volume,
            tick_count: s.tick_count,
            last_tick_exchange_secs: s.last_exchange_secs,
            last_tick_receipt_ns: s.last_receipt_ns,
            close_by,
            trigger_ns,
            close_delay_ns: trigger_ns.saturating_sub(end_secs.saturating_mul(NANOS_PER_SEC)),
        };
        match close_by {
            CloseBy::Clock => {
                self.counters.closed_by_clock = self.counters.closed_by_clock.saturating_add(1);
            }
            CloseBy::Tick => {
                self.counters.closed_by_tick = self.counters.closed_by_tick.saturating_add(1);
            }
        }
        if !out.push(bar) {
            self.counters.overflowed = self.counters.overflowed.saturating_add(1);
        }
    }

    #[inline]
    fn heap_swap(&mut self, fi: usize, a: usize, b: usize) {
        let nf = self.frames.len();
        let heap = &mut self.frames[fi].open_heap;
        heap.swap(a, b);
        let ka = heap[a].ki as usize;
        let kb = heap[b].ki as usize;
        self.slots[ka * nf + fi].open_pos = a as u32;
        self.slots[kb * nf + fi].open_pos = b as u32;
    }

    #[inline]
    fn heap_sift_up(&mut self, fi: usize, mut idx: usize) {
        while idx > 0 {
            let parent = (idx - 1) / 2;
            if self.frames[fi].open_heap[idx].end_ns < self.frames[fi].open_heap[parent].end_ns {
                self.heap_swap(fi, idx, parent);
                idx = parent;
            } else {
                break;
            }
        }
    }

    #[inline]
    fn heap_sift_down(&mut self, fi: usize, mut idx: usize) {
        let len = self.frames[fi].open_heap.len();
        loop {
            let left = idx * 2 + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let heap = &self.frames[fi].open_heap;
            let smallest = if right < len && heap[right].end_ns < heap[left].end_ns {
                right
            } else {
                left
            };
            if heap[smallest].end_ns < heap[idx].end_ns {
                self.heap_swap(fi, idx, smallest);
                idx = smallest;
            } else {
                break;
            }
        }
    }

    /// Inserts slot `si` into frame `fi`'s indexed min-heap. O(log K_open)
    /// worst-case, O(1) for monotonic ticks, zero allocation.
    fn push_open(&mut self, fi: usize, si: usize, ki: u32, end_ns: i64) {
        let pos = self.frames[fi].open_heap.len();
        self.frames[fi].open_heap.push(OpenEntry { end_ns, ki });
        self.slots[si].open_pos = pos as u32;
        self.heap_sift_up(fi, pos);
        self.frames[fi].next_due_ns = self.frames[fi].open_heap[0].end_ns;
    }

    /// Removes slot `si` from frame `fi`'s indexed min-heap. O(log K_open),
    /// keeps `next_due_ns` exact, zero allocation.
    fn unlink_open(&mut self, fi: usize, si: usize) {
        let pos = self.slots[si].open_pos as usize;
        if pos >= self.frames[fi].open_heap.len() {
            return;
        }
        self.frames[fi].open_heap.swap_remove(pos);
        self.slots[si].open_pos = u32::MAX;
        if pos < self.frames[fi].open_heap.len() {
            let moved_ki = self.frames[fi].open_heap[pos].ki as usize;
            let nf = self.frames.len();
            self.slots[moved_ki * nf + fi].open_pos = pos as u32;
            self.heap_sift_up(fi, pos);
            self.heap_sift_down(fi, pos);
        }
        self.frames[fi].next_due_ns = self.frames[fi]
            .open_heap
            .first()
            .map_or(i64::MAX, |e| e.end_ns);
    }
}

#[cfg(test)]
#[path = "live_candles_tests.rs"]
mod tests;
