//! Indicator types: per-instrument state, snapshots, and configuration.
//!
//! All types are `Copy` for zero-allocation on the hot path.
//! Every indicator updates in O(1) per tick — no lookback recomputation.

use tickvault_common::constants::{INDICATOR_RING_BUFFER_CAPACITY, MAX_INDICATOR_WARMUP_TICKS};

// ---------------------------------------------------------------------------
// Ring Buffer — compile-time-sized, zero-allocation
// ---------------------------------------------------------------------------

/// Fixed-size ring buffer for windowed indicators (SMA, Stochastic, MFI).
///
/// Power-of-two capacity enables bitwise masking instead of modulo.
/// Embedded directly in `IndicatorState` — no heap allocation.
///
/// # Performance
/// - O(1) push (one write, one mask op)
/// - O(1) oldest retrieval (one read, one mask op)
#[derive(Clone, Copy)]
pub struct RingBuffer {
    /// Pre-allocated data array.
    data: [f64; INDICATOR_RING_BUFFER_CAPACITY],
    /// Next write position (wraps via bitmask).
    head: u16,
    /// Number of elements filled (capped at capacity).
    count: u16,
}

impl Default for RingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl RingBuffer {
    /// Bitmask for O(1) modulo: `capacity - 1`.
    const MASK: usize = INDICATOR_RING_BUFFER_CAPACITY - 1;

    /// Creates a new zeroed ring buffer.
    pub const fn new() -> Self {
        Self {
            data: [0.0; INDICATOR_RING_BUFFER_CAPACITY],
            head: 0,
            count: 0,
        }
    }

    /// Pushes a value, returning the evicted (oldest) value.
    ///
    /// # Performance
    /// O(1) — one array write, one bitmask increment.
    #[inline(always)]
    #[allow(clippy::arithmetic_side_effects)] // APPROVED: bitmask guarantees bounds; count capped at capacity
    pub fn push(&mut self, value: f64) -> f64 {
        let idx = self.head as usize & Self::MASK;
        let old = self.data[idx];
        self.data[idx] = value;
        self.head = ((self.head as usize).wrapping_add(1) & Self::MASK) as u16;
        if (self.count as usize) < INDICATOR_RING_BUFFER_CAPACITY {
            self.count = self.count.wrapping_add(1);
        }
        old
    }

    /// Pushes `value` and returns the element exiting a sliding window of
    /// `window` ticks.
    ///
    /// - When `window == 0`: pure no-op returning `None` (leaves `data`, `head`,
    ///   and `count` untouched so disabled-window calls cannot corrupt a later
    ///   non-zero window).
    /// - When `window >= 1`: clamps to `1..=INDICATOR_RING_BUFFER_CAPACITY` (`64`),
    ///   returning `None` while fewer than `effective_window` elements have been
    ///   pushed. Reads the exiting slot *before* writing `value`, so
    ///   `window == INDICATOR_RING_BUFFER_CAPACITY` (64) evicts the exact slot
    ///   about to be overwritten without off-by-one wrap corruption.
    ///
    /// # Performance
    /// O(1) — at most one conditional array read, one array write, two bitmask ops.
    #[inline(always)]
    #[allow(clippy::arithmetic_side_effects, clippy::cast_possible_truncation)] // APPROVED: bitmask guarantees bounds in 0..64; count capped at 64 <= u16::MAX
    pub fn push_windowed(&mut self, value: f64, window: u16) -> Option<f64> {
        if window == 0 {
            return None;
        }
        let write_idx = self.head as usize & Self::MASK;
        let effective_window = (window as usize).min(INDICATOR_RING_BUFFER_CAPACITY);
        let evicted = if (self.count as usize) >= effective_window {
            let evict_idx = write_idx.wrapping_sub(effective_window) & Self::MASK;
            Some(self.data[evict_idx])
        } else {
            None
        };
        self.data[write_idx] = value;
        self.head = (write_idx.wrapping_add(1) & Self::MASK) as u16;
        if (self.count as usize) < INDICATOR_RING_BUFFER_CAPACITY {
            self.count = self.count.wrapping_add(1);
        }
        evicted
    }

    /// Returns the number of elements currently stored.
    #[inline(always)]
    pub const fn len(&self) -> u16 {
        self.count
    }

    /// Returns true if no elements have been pushed.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Returns the oldest value in the buffer.
    ///
    /// # Safety (logical)
    /// Only valid when `count == INDICATOR_RING_BUFFER_CAPACITY` (buffer is full).
    #[inline(always)]
    #[allow(clippy::arithmetic_side_effects)] // APPROVED: bitmask guarantees bounds
    pub fn oldest(&self) -> f64 {
        let idx = self.head as usize & Self::MASK;
        self.data[idx]
    }
}

// ---------------------------------------------------------------------------
// Indicator Snapshot — output of indicator engine per tick
// ---------------------------------------------------------------------------

/// Snapshot of all indicator values for a single instrument at a single tick.
///
/// This is the read-only output passed to the strategy evaluator.
/// `Copy` for zero-allocation fanout.
#[derive(Debug, Clone, Copy, Default)]
pub struct IndicatorSnapshot {
    /// Security identifier (for routing to correct strategy).
    ///
    /// This is the REAL, namespace-banded id (Groww `[2^62,2^63)`, GDF
    /// `[2^60,2^62)`, TrueData `[2^59,2^60)`). It is what audit rows, logs,
    /// persistence and cross-feed joins need, and it is NOT usable as an
    /// array index — see `slot`.
    pub security_id: u64,

    /// Dense slot assigned to this `security_id` by
    /// [`crate::indicator::IndicatorEngine`], for O(1) indexing into
    /// per-instrument state arrays.
    ///
    /// 2026-08-07 (§28.3): consumers used to compute `security_id as usize`
    /// and index with it. That worked while ids were small u32 exchange
    /// tokens, but ids are now namespace-banded and every live id is
    /// astronomically larger than any array — so every such index missed its
    /// bound and the consumer silently returned a default. §28.2 repaired the
    /// engine's own indexing with a dense-slot allocator; this field carries
    /// that already-resolved slot downstream so the strategy evaluator
    /// indexes by the SAME dense value instead of re-deriving a broken one.
    ///
    /// A `Default`-constructed snapshot (which the engine returns when it is
    /// at capacity) has `slot == 0` and `is_warm == false`; consumers MUST
    /// gate on `is_warm` before trusting `slot`.
    pub slot: u32,

    // --- Moving Averages ---
    /// Exponential Moving Average (fast period, typically 12).
    pub ema_fast: f64,
    /// Exponential Moving Average (slow period, typically 26).
    pub ema_slow: f64,
    /// Simple Moving Average (configurable period).
    pub sma: f64,
    /// Volume-Weighted Average Price (resets daily).
    pub vwap: f64,

    // --- Momentum / Oscillators ---
    /// Relative Strength Index (0-100).
    pub rsi: f64,
    /// MACD line (EMA_fast - EMA_slow).
    pub macd_line: f64,
    /// MACD signal line (EMA of MACD line).
    pub macd_signal: f64,
    /// MACD histogram (MACD line - signal).
    pub macd_histogram: f64,

    // --- Volatility / Trend ---
    /// Bollinger Band upper (mean + k * stddev).
    pub bollinger_upper: f64,
    /// Bollinger Band middle (running mean).
    pub bollinger_middle: f64,
    /// Bollinger Band lower (mean - k * stddev).
    pub bollinger_lower: f64,
    /// Average True Range.
    pub atr: f64,
    /// Supertrend value.
    pub supertrend: f64,
    /// Supertrend direction: true = bullish (price above), false = bearish.
    pub supertrend_bullish: bool,
    /// Average Directional Index (0-100).
    pub adx: f64,

    // --- Volume ---
    /// On-Balance Volume.
    pub obv: f64,

    // --- Price context ---
    /// Last traded price (from tick).
    pub last_traded_price: f64,
    /// Previous close price (from tick).
    pub previous_close: f64,
    /// Day high.
    pub day_high: f64,
    /// Day low.
    pub day_low: f64,
    /// Cumulative volume.
    pub volume: f64,

    /// Whether the indicator state has completed warmup.
    pub is_warm: bool,
}

impl IndicatorSnapshot {
    /// Phase 0 Item 21 (2026-05-15): final-stage NaN / Inf sanitizer.
    ///
    /// Returns the count of f64 fields that were NOT finite (NaN, +Inf,
    /// -Inf) and have been clamped to `0.0` in-place. The engine calls
    /// this after every snapshot construction so downstream strategy
    /// evaluators NEVER observe a NaN — strategies that compare against
    /// NaN silently return false on every comparison, which becomes a
    /// "strategy mysteriously stopped firing" debugging trap.
    ///
    /// **What this prevents:**
    ///
    ///   * Welford's algorithm in Bollinger variance accumulates slight
    ///     negative `bb_m2` for nearly-constant prices → `sqrt` returns
    ///     NaN → `bollinger_upper/lower` is NaN → every
    ///     `close < bollinger_lower` strategy check returns false.
    ///   * EMA seeded from an earlier-corrupted state propagates NaN
    ///     through every subsequent tick (`x * a + NaN * (1-a) = NaN`).
    ///   * Division by a denominator that the upstream guard missed
    ///     (e.g. new indicator added without the `if denom > 0.0` gate).
    ///
    /// **What this is NOT:**
    ///
    /// A fix for the root cause. If this method clamps > 0 fields per
    /// tick, that's a signal to investigate the upstream math — the
    /// `tv_indicator_nan_guard_fired_total` counter incremented by the
    /// engine wires it into Telegram + Loki for operator visibility.
    ///
    /// **Why 0.0 instead of leaving as NaN:**
    ///
    /// `f64::NAN` poisons every downstream comparison silently. `0.0`
    /// is the same default value the snapshot uses for cold-start
    /// indicators (line 281 `bb_variance = 0.0`, line 287 `vwap = 0.0`)
    /// — the strategy's `is_warm` gate filters cold-start zeros, so
    /// clamping NaN to 0.0 routes the value through the same already-
    /// tested cold-start path.
    pub fn sanitize_nan_inf(&mut self) -> u32 {
        let mut cleared: u32 = 0;
        // Each scalar f64 field is a candidate. `is_warm` (bool) and
        // `supertrend_bullish` (bool) and `security_id` (u32) cannot be
        // NaN/Inf so they are intentionally skipped.
        for field in [
            &mut self.ema_fast,
            &mut self.ema_slow,
            &mut self.sma,
            &mut self.vwap,
            &mut self.rsi,
            &mut self.macd_line,
            &mut self.macd_signal,
            &mut self.macd_histogram,
            &mut self.bollinger_upper,
            &mut self.bollinger_middle,
            &mut self.bollinger_lower,
            &mut self.atr,
            &mut self.supertrend,
            &mut self.adx,
            &mut self.obv,
            &mut self.last_traded_price,
            &mut self.previous_close,
            &mut self.day_high,
            &mut self.day_low,
            &mut self.volume,
        ] {
            if !field.is_finite() {
                *field = 0.0;
                cleared = cleared.saturating_add(1);
            }
        }
        cleared
    }
}

// ---------------------------------------------------------------------------
// Indicator State — mutable per-instrument state for O(1) updates
// ---------------------------------------------------------------------------

/// Per-instrument indicator state. Updated incrementally on each tick.
///
/// All fields are stack-allocated. The struct is `Copy` to allow
/// flat `Vec<IndicatorState>` storage indexed by security_id.
///
/// # O(1) Guarantee
/// Every indicator uses a recursive/incremental algorithm:
/// - EMA, RSI, ATR, ADX, Supertrend: Wilder's smoothing
/// - SMA: Ring buffer + running sum
/// - MACD: Cascaded EMAs
/// - Bollinger Bands: Welford's online algorithm
/// - VWAP: Two running sums (cumulative PV / cumulative Vol)
/// - OBV: Running sum with direction
#[derive(Clone, Copy)]
pub struct IndicatorState {
    // --- EMA state ---
    /// EMA fast (e.g., 12-period).
    pub ema_fast: f64,
    /// EMA slow (e.g., 26-period).
    pub ema_slow: f64,

    // --- MACD state (cascaded EMAs) ---
    /// MACD signal line EMA (e.g., 9-period EMA of MACD line).
    pub macd_signal_ema: f64,

    // --- RSI state (Wilder's smoothing) ---
    /// Wilder's average gain.
    pub rsi_avg_gain: f64,
    /// Wilder's average loss.
    pub rsi_avg_loss: f64,

    // --- ATR state (Wilder's smoothing) ---
    /// Average True Range value.
    pub atr: f64,

    // --- Supertrend state ---
    /// Upper band.
    pub supertrend_upper: f64,
    /// Lower band.
    pub supertrend_lower: f64,
    /// Direction: true = bullish.
    pub supertrend_direction: bool,

    // --- ADX state (chain of Wilder's smoothing) ---
    /// Smoothed +DM.
    pub adx_plus_dm_smooth: f64,
    /// Smoothed -DM.
    pub adx_minus_dm_smooth: f64,
    /// Smoothed True Range for ADX.
    pub adx_tr_smooth: f64,
    /// ADX value (smoothed DX).
    pub adx_value: f64,

    // --- OBV state ---
    /// On-Balance Volume running sum.
    pub obv: f64,

    // --- VWAP state (daily reset) ---
    /// Cumulative (price × volume).
    pub vwap_cumulative_pv: f64,
    /// Cumulative volume.
    pub vwap_cumulative_vol: f64,

    // --- Bollinger Bands state (Welford's online algorithm) ---
    /// Running mean.
    pub bb_mean: f64,
    /// Running M2 (sum of squared deviations).
    pub bb_m2: f64,
    /// Count for Welford's.
    pub bb_count: u32,

    // --- SMA state (ring buffer + running sum) ---
    /// Ring buffer for SMA window.
    pub sma_ring: RingBuffer,
    /// Running sum of values in the SMA ring buffer.
    pub sma_running_sum: f64,

    // --- Previous tick values ---
    /// Previous close price (for RSI gain/loss, OBV direction, ATR true range).
    pub prev_close: f64,
    /// Previous high (for ATR true range).
    pub prev_high: f64,
    /// Previous low (for ATR true range).
    pub prev_low: f64,

    // --- Warmup tracking ---
    /// Number of ticks processed so far (capped at MAX_INDICATOR_WARMUP_TICKS).
    pub warmup_count: u16,
}

impl Default for IndicatorState {
    fn default() -> Self {
        Self::new()
    }
}

impl IndicatorState {
    /// Creates a new zeroed indicator state.
    pub const fn new() -> Self {
        Self {
            ema_fast: 0.0,
            ema_slow: 0.0,
            macd_signal_ema: 0.0,
            rsi_avg_gain: 0.0,
            rsi_avg_loss: 0.0,
            atr: 0.0,
            supertrend_upper: 0.0,
            supertrend_lower: 0.0,
            supertrend_direction: true,
            adx_plus_dm_smooth: 0.0,
            adx_minus_dm_smooth: 0.0,
            adx_tr_smooth: 0.0,
            adx_value: 0.0,
            obv: 0.0,
            vwap_cumulative_pv: 0.0,
            vwap_cumulative_vol: 0.0,
            bb_mean: 0.0,
            bb_m2: 0.0,
            bb_count: 0,
            sma_ring: RingBuffer::new(),
            sma_running_sum: 0.0,
            prev_close: 0.0,
            prev_high: 0.0,
            prev_low: 0.0,
            warmup_count: 0,
        }
    }

    /// Returns true if this instrument has received enough ticks to produce
    /// reliable indicator values.
    #[inline(always)]
    pub const fn is_warm(&self) -> bool {
        self.warmup_count >= MAX_INDICATOR_WARMUP_TICKS
    }
}

// ---------------------------------------------------------------------------
// Indicator Parameters — configurable per strategy/instrument
// ---------------------------------------------------------------------------

/// Configuration parameters for the indicator engine.
///
/// Loaded from TOML at startup. All periods are expressed as tick counts.
#[derive(Debug, Clone, Copy)]
pub struct IndicatorParams {
    /// EMA fast period (default: 12).
    pub ema_fast_period: u16,
    /// EMA slow period (default: 26).
    pub ema_slow_period: u16,
    /// MACD signal period (default: 9).
    pub macd_signal_period: u16,
    /// RSI period (default: 14).
    pub rsi_period: u16,
    /// SMA period (must be <= INDICATOR_RING_BUFFER_CAPACITY).
    pub sma_period: u16,
    /// ATR period (default: 14).
    pub atr_period: u16,
    /// ADX period (default: 14).
    pub adx_period: u16,
    /// Supertrend multiplier (default: 3.0).
    pub supertrend_multiplier: f64,
    /// Bollinger Band standard deviation multiplier (default: 2.0).
    pub bollinger_multiplier: f64,
}

impl Default for IndicatorParams {
    fn default() -> Self {
        Self {
            ema_fast_period: 12,
            ema_slow_period: 26,
            macd_signal_period: 9,
            rsi_period: 14,
            sma_period: 20,
            atr_period: 14,
            adx_period: 14,
            supertrend_multiplier: 3.0,
            bollinger_multiplier: 2.0,
        }
    }
}

impl IndicatorParams {
    /// Computes EMA smoothing factor: `2 / (period + 1)`.
    ///
    /// Clamps `period == 0` to `1` (`alpha = 1.0`) so a misconfigured zero
    /// period cannot yield `alpha = 2.0` (`1 - alpha = -1.0`), which would
    /// make the recursive EMA oscillate and diverge.
    #[inline(always)]
    #[allow(clippy::arithmetic_side_effects)] // APPROVED: period.max(1) >= 1, denominator >= 2.0
    pub fn ema_alpha(period: u16) -> f64 {
        2.0 / (f64::from(period.max(1)) + 1.0)
    }

    /// Computes Wilder's smoothing factor: `1 / period`.
    ///
    /// Clamps `period == 0` to `1` (`factor = 1.0`) so a misconfigured zero
    /// period cannot divide by zero (`+Inf`) and poison RSI/ATR/ADX with `NaN`.
    #[inline(always)]
    #[allow(clippy::arithmetic_side_effects)] // APPROVED: period.max(1) >= 1, denominator >= 1.0
    pub fn wilder_factor(period: u16) -> f64 {
        1.0 / f64::from(period.max(1))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // --- RingBuffer ---

    #[test]
    fn test_ring_buffer_new_is_empty() {
        let rb = RingBuffer::new();
        assert!(rb.is_empty());
        assert_eq!(rb.len(), 0);
    }

    #[test]
    fn test_ring_buffer_push_increments_count() {
        let mut rb = RingBuffer::new();
        rb.push(1.0);
        assert_eq!(rb.len(), 1);
        assert!(!rb.is_empty());
    }

    #[test]
    fn test_ring_buffer_push_returns_evicted_zero_when_not_full() {
        let mut rb = RingBuffer::new();
        let evicted = rb.push(42.0);
        assert_eq!(evicted, 0.0);
    }

    #[test]
    fn test_ring_buffer_wraps_at_capacity() {
        let mut rb = RingBuffer::new();
        // Fill to capacity
        for i in 0..INDICATOR_RING_BUFFER_CAPACITY {
            rb.push(i as f64);
        }
        assert_eq!(rb.len() as usize, INDICATOR_RING_BUFFER_CAPACITY);

        // Push one more — should evict the oldest (0.0)
        let evicted = rb.push(999.0);
        assert_eq!(evicted, 0.0);
        assert_eq!(rb.len() as usize, INDICATOR_RING_BUFFER_CAPACITY);
    }

    #[test]
    fn test_ring_buffer_oldest_when_full() {
        let mut rb = RingBuffer::new();
        for i in 0..INDICATOR_RING_BUFFER_CAPACITY {
            rb.push(i as f64 + 1.0);
        }
        // Oldest should be the first pushed value (1.0)
        assert_eq!(rb.oldest(), 1.0);
    }

    #[test]
    fn test_ring_buffer_eviction_order() {
        let mut rb = RingBuffer::new();
        // Fill entirely
        for i in 0..INDICATOR_RING_BUFFER_CAPACITY {
            rb.push(i as f64);
        }
        // Evictions should come out in FIFO order
        for i in 0..INDICATOR_RING_BUFFER_CAPACITY {
            let evicted = rb.push(1000.0 + i as f64);
            assert_eq!(evicted, i as f64, "eviction {} mismatch", i);
        }
    }

    #[test]
    fn test_ring_buffer_default_same_as_new() {
        let d = RingBuffer::default();
        let n = RingBuffer::new();
        assert_eq!(d.len(), n.len());
        assert_eq!(d.is_empty(), n.is_empty());
    }

    // --- IndicatorState ---

    #[test]
    fn test_indicator_state_new_all_zeros() {
        let state = IndicatorState::new();
        assert_eq!(state.ema_fast, 0.0);
        assert_eq!(state.ema_slow, 0.0);
        assert_eq!(state.rsi_avg_gain, 0.0);
        assert_eq!(state.rsi_avg_loss, 0.0);
        assert_eq!(state.atr, 0.0);
        assert_eq!(state.obv, 0.0);
        assert_eq!(state.warmup_count, 0);
        assert!(state.supertrend_direction); // starts bullish
    }

    #[test]
    fn test_indicator_state_not_warm_initially() {
        let state = IndicatorState::new();
        assert!(!state.is_warm());
    }

    #[test]
    fn test_indicator_state_warm_at_threshold() {
        let mut state = IndicatorState::new();
        state.warmup_count = MAX_INDICATOR_WARMUP_TICKS;
        assert!(state.is_warm());
    }

    #[test]
    fn test_indicator_state_not_warm_below_threshold() {
        let mut state = IndicatorState::new();
        state.warmup_count = MAX_INDICATOR_WARMUP_TICKS - 1;
        assert!(!state.is_warm());
    }

    #[test]
    fn test_indicator_state_default_same_as_new() {
        let d = IndicatorState::default();
        let n = IndicatorState::new();
        assert_eq!(d.warmup_count, n.warmup_count);
        assert_eq!(d.ema_fast, n.ema_fast);
    }

    // --- IndicatorParams ---

    #[test]
    fn test_indicator_params_default_values() {
        let params = IndicatorParams::default();
        assert_eq!(params.ema_fast_period, 12);
        assert_eq!(params.ema_slow_period, 26);
        assert_eq!(params.macd_signal_period, 9);
        assert_eq!(params.rsi_period, 14);
        assert_eq!(params.sma_period, 20);
        assert_eq!(params.atr_period, 14);
        assert_eq!(params.adx_period, 14);
        assert!((params.supertrend_multiplier - 3.0).abs() < f64::EPSILON);
        assert!((params.bollinger_multiplier - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_ema_alpha_period_1() {
        // alpha = 2 / (1 + 1) = 1.0
        let alpha = IndicatorParams::ema_alpha(1);
        assert!((alpha - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_ema_alpha_period_12() {
        // alpha = 2 / (12 + 1) ≈ 0.153846
        let alpha = IndicatorParams::ema_alpha(12);
        assert!((alpha - 2.0 / 13.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_wilder_factor_period_14() {
        // factor = 1 / 14 ≈ 0.071428
        let factor = IndicatorParams::wilder_factor(14);
        assert!((factor - 1.0 / 14.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_wilder_factor_period_1() {
        let factor = IndicatorParams::wilder_factor(1);
        assert!((factor - 1.0).abs() < f64::EPSILON);
    }

    // --- IndicatorSnapshot ---

    #[test]
    fn test_indicator_snapshot_default_all_zeros() {
        let snap = IndicatorSnapshot::default();
        assert_eq!(snap.security_id, 0);
        assert_eq!(snap.ema_fast, 0.0);
        assert_eq!(snap.rsi, 0.0);
        assert_eq!(snap.vwap, 0.0);
        assert!(!snap.is_warm);
        assert!(!snap.supertrend_bullish);
    }

    #[test]
    fn test_indicator_snapshot_is_copy() {
        let snap = IndicatorSnapshot {
            security_id: 42,
            ema_fast: 100.0,
            ..Default::default()
        };
        let copy = snap;
        assert_eq!(copy.security_id, snap.security_id);
        assert_eq!(copy.ema_fast, snap.ema_fast);
    }

    #[test]
    fn test_indicator_state_is_copy() {
        let state = IndicatorState::new();
        let copy = state;
        assert_eq!(copy.warmup_count, state.warmup_count);
    }

    // --- RingBuffer: additional coverage ---

    #[test]
    fn test_ring_buffer_capacity_is_power_of_two() {
        assert!(INDICATOR_RING_BUFFER_CAPACITY.is_power_of_two());
    }

    #[test]
    fn test_ring_buffer_is_full_after_capacity_pushes() {
        let mut rb = RingBuffer::new();
        for i in 0..INDICATOR_RING_BUFFER_CAPACITY {
            assert_ne!(
                rb.len() as usize,
                INDICATOR_RING_BUFFER_CAPACITY,
                "should not be full at push {}",
                i
            );
            rb.push(i as f64);
        }
        assert_eq!(rb.len() as usize, INDICATOR_RING_BUFFER_CAPACITY);
    }

    #[test]
    fn test_ring_buffer_count_never_exceeds_capacity() {
        let mut rb = RingBuffer::new();
        // Push 3x the capacity
        for i in 0..(INDICATOR_RING_BUFFER_CAPACITY * 3) {
            rb.push(i as f64);
            assert!(
                rb.len() as usize <= INDICATOR_RING_BUFFER_CAPACITY,
                "count must never exceed capacity"
            );
        }
    }

    #[test]
    fn test_ring_buffer_oldest_when_not_full_returns_zero() {
        let mut rb = RingBuffer::new();
        // Buffer is not full, oldest() returns whatever is at head position
        // which is 0.0 (initial data array is zeroed)
        rb.push(42.0);
        // oldest() reads data[head], which is data[1] = 0.0
        let oldest = rb.oldest();
        assert_eq!(oldest, 0.0);
    }

    #[test]
    fn test_ring_buffer_double_wrap() {
        let mut rb = RingBuffer::new();
        let cap = INDICATOR_RING_BUFFER_CAPACITY;
        // Fill buffer twice over
        for i in 0..(cap * 2) {
            rb.push(i as f64);
        }
        assert_eq!(rb.len() as usize, cap);
        // Oldest should be the value pushed at index `cap` (start of second fill)
        assert_eq!(rb.oldest(), cap as f64);
    }

    #[test]
    fn test_ring_buffer_push_single_eviction_value() {
        let mut rb = RingBuffer::new();
        let cap = INDICATOR_RING_BUFFER_CAPACITY;
        // Fill with known values
        for i in 0..cap {
            rb.push((i + 10) as f64);
        }
        // Next push should evict the first value (10.0)
        let evicted = rb.push(999.0);
        assert_eq!(evicted, 10.0);
        // Next push should evict 11.0
        let evicted = rb.push(998.0);
        assert_eq!(evicted, 11.0);
    }

    // --- IndicatorState: additional coverage ---

    #[test]
    fn test_indicator_state_warm_above_threshold() {
        let mut state = IndicatorState::new();
        state.warmup_count = MAX_INDICATOR_WARMUP_TICKS + 10;
        assert!(state.is_warm());
    }

    #[test]
    fn test_indicator_state_all_fields_zeroed() {
        let state = IndicatorState::new();
        assert_eq!(state.macd_signal_ema, 0.0);
        assert_eq!(state.adx_plus_dm_smooth, 0.0);
        assert_eq!(state.adx_minus_dm_smooth, 0.0);
        assert_eq!(state.adx_tr_smooth, 0.0);
        assert_eq!(state.adx_value, 0.0);
        assert_eq!(state.vwap_cumulative_pv, 0.0);
        assert_eq!(state.vwap_cumulative_vol, 0.0);
        assert_eq!(state.bb_mean, 0.0);
        assert_eq!(state.bb_m2, 0.0);
        assert_eq!(state.bb_count, 0);
        assert_eq!(state.sma_running_sum, 0.0);
        assert_eq!(state.prev_close, 0.0);
        assert_eq!(state.prev_high, 0.0);
        assert_eq!(state.prev_low, 0.0);
        assert_eq!(state.supertrend_upper, 0.0);
        assert_eq!(state.supertrend_lower, 0.0);
    }

    #[test]
    fn test_indicator_state_sma_ring_starts_empty() {
        let state = IndicatorState::new();
        assert!(state.sma_ring.is_empty());
        assert_eq!(state.sma_ring.len(), 0);
    }

    // --- IndicatorParams: additional coverage ---

    #[test]
    fn test_ema_alpha_period_26() {
        // alpha = 2 / (26 + 1) = 2/27
        let alpha = IndicatorParams::ema_alpha(26);
        assert!((alpha - 2.0 / 27.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_wilder_factor_period_26() {
        let factor = IndicatorParams::wilder_factor(26);
        assert!((factor - 1.0 / 26.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_ema_alpha_decreases_with_period() {
        let alpha_fast = IndicatorParams::ema_alpha(12);
        let alpha_slow = IndicatorParams::ema_alpha(26);
        assert!(
            alpha_fast > alpha_slow,
            "shorter period must produce larger alpha"
        );
    }

    #[test]
    fn test_wilder_factor_decreases_with_period() {
        let factor_short = IndicatorParams::wilder_factor(7);
        let factor_long = IndicatorParams::wilder_factor(14);
        assert!(
            factor_short > factor_long,
            "shorter period must produce larger factor"
        );
    }

    #[test]
    fn test_indicator_params_sma_period_within_ring_capacity() {
        let params = IndicatorParams::default();
        assert!(
            (params.sma_period as usize) <= INDICATOR_RING_BUFFER_CAPACITY,
            "SMA period must fit within ring buffer capacity"
        );
    }

    // --- IndicatorSnapshot: additional coverage ---

    #[test]
    fn test_indicator_snapshot_all_defaults_zero() {
        let snap = IndicatorSnapshot::default();
        assert_eq!(snap.ema_slow, 0.0);
        assert_eq!(snap.sma, 0.0);
        assert_eq!(snap.macd_line, 0.0);
        assert_eq!(snap.macd_signal, 0.0);
        assert_eq!(snap.macd_histogram, 0.0);
        assert_eq!(snap.bollinger_upper, 0.0);
        assert_eq!(snap.bollinger_middle, 0.0);
        assert_eq!(snap.bollinger_lower, 0.0);
        assert_eq!(snap.atr, 0.0);
        assert_eq!(snap.supertrend, 0.0);
        assert_eq!(snap.adx, 0.0);
        assert_eq!(snap.obv, 0.0);
        assert_eq!(snap.last_traded_price, 0.0);
        assert_eq!(snap.previous_close, 0.0);
        assert_eq!(snap.day_high, 0.0);
        assert_eq!(snap.day_low, 0.0);
        assert_eq!(snap.volume, 0.0);
    }

    #[test]
    fn test_indicator_snapshot_partial_init() {
        let snap = IndicatorSnapshot {
            security_id: 11536,
            ema_fast: 150.25,
            rsi: 65.0,
            is_warm: true,
            ..Default::default()
        };
        assert_eq!(snap.security_id, 11536);
        assert!((snap.ema_fast - 150.25).abs() < f64::EPSILON);
        assert!((snap.rsi - 65.0).abs() < f64::EPSILON);
        assert!(snap.is_warm);
        // Fields not set should remain zero
        assert_eq!(snap.ema_slow, 0.0);
        assert_eq!(snap.obv, 0.0);
    }

    // -----------------------------------------------------------------------
    // Phase 0 Item 21 — sanitize_nan_inf (NaN / Inf guard)
    // -----------------------------------------------------------------------

    #[test]
    fn test_sanitize_nan_inf_smoke_pin() {
        // Pub-fn-test guard pins the symbol by name. The functional
        // assertions below cover the actual behaviour; this is just
        // the regex-matched smoke test.
        let _ = IndicatorSnapshot::sanitize_nan_inf;
    }

    #[test]
    fn test_sanitize_clears_nan_in_every_f64_field() {
        // Every f64 field on the snapshot must be sanitized. If a new
        // field is added without a corresponding clamp, the count will
        // not match and this test fails — forcing the next contributor
        // to either include the field in `sanitize_nan_inf` or remove
        // it from this test.
        let mut snap = IndicatorSnapshot {
            security_id: 13,
            slot: 0,
            ema_fast: f64::NAN,
            ema_slow: f64::NAN,
            sma: f64::NAN,
            vwap: f64::NAN,
            rsi: f64::NAN,
            macd_line: f64::NAN,
            macd_signal: f64::NAN,
            macd_histogram: f64::NAN,
            bollinger_upper: f64::NAN,
            bollinger_middle: f64::NAN,
            bollinger_lower: f64::NAN,
            atr: f64::NAN,
            supertrend: f64::NAN,
            supertrend_bullish: true, // bool — not sanitized
            adx: f64::NAN,
            obv: f64::NAN,
            last_traded_price: f64::NAN,
            previous_close: f64::NAN,
            day_high: f64::NAN,
            day_low: f64::NAN,
            volume: f64::NAN,
            is_warm: true, // bool — not sanitized
        };
        let cleared = snap.sanitize_nan_inf();
        // 20 f64 fields × 1 = 20 clears expected.
        assert_eq!(cleared, 20, "every f64 field must be cleared from NaN");
        // Every f64 field is now 0.0; bools untouched.
        assert_eq!(snap.ema_fast, 0.0);
        assert_eq!(snap.volume, 0.0);
        assert!(snap.is_warm);
        assert!(snap.supertrend_bullish);
        // security_id is u32 — not sanitized either.
        assert_eq!(snap.security_id, 13);
    }

    #[test]
    fn test_sanitize_clears_positive_infinity() {
        let mut snap = IndicatorSnapshot {
            ema_fast: f64::INFINITY,
            sma: 100.0,
            ..Default::default()
        };
        let cleared = snap.sanitize_nan_inf();
        assert_eq!(cleared, 1);
        assert_eq!(snap.ema_fast, 0.0);
        // Healthy field untouched.
        assert_eq!(snap.sma, 100.0);
    }

    #[test]
    fn test_sanitize_clears_negative_infinity() {
        let mut snap = IndicatorSnapshot {
            bollinger_lower: f64::NEG_INFINITY,
            bollinger_upper: 200.0,
            ..Default::default()
        };
        let cleared = snap.sanitize_nan_inf();
        assert_eq!(cleared, 1);
        assert_eq!(snap.bollinger_lower, 0.0);
        // Healthy field untouched.
        assert_eq!(snap.bollinger_upper, 200.0);
    }

    #[test]
    fn test_sanitize_zero_clears_on_healthy_snapshot() {
        // The hot path runs sanitize on every tick; for a healthy
        // snapshot it MUST return 0 (and the counter increment in the
        // engine MUST therefore be skipped).
        let mut snap = IndicatorSnapshot {
            ema_fast: 100.0,
            sma: 99.5,
            rsi: 50.0,
            is_warm: true,
            ..Default::default()
        };
        let cleared = snap.sanitize_nan_inf();
        assert_eq!(cleared, 0);
        // No values were touched.
        assert_eq!(snap.ema_fast, 100.0);
        assert_eq!(snap.sma, 99.5);
        assert_eq!(snap.rsi, 50.0);
    }

    #[test]
    fn test_sanitize_preserves_negative_zero_and_normal_values() {
        // Negative zero is finite (IEEE 754) — must be preserved.
        // Very small + very large finite values must also be preserved
        // (e.g., subnormals near f64::MIN_POSITIVE).
        let mut snap = IndicatorSnapshot {
            ema_fast: -0.0,
            macd_histogram: f64::MIN_POSITIVE,
            volume: f64::MAX,
            ..Default::default()
        };
        let cleared = snap.sanitize_nan_inf();
        assert_eq!(cleared, 0);
        assert_eq!(snap.ema_fast, -0.0);
        assert_eq!(snap.macd_histogram, f64::MIN_POSITIVE);
        assert_eq!(snap.volume, f64::MAX);
    }

    #[test]
    fn test_sanitize_mixed_nan_inf_finite_counts_correctly() {
        // 3 of the 20 f64 fields are non-finite — count must be 3.
        let mut snap = IndicatorSnapshot {
            ema_fast: f64::NAN,
            ema_slow: 100.0,
            sma: f64::INFINITY,
            vwap: 99.5,
            rsi: f64::NEG_INFINITY,
            ..Default::default()
        };
        let cleared = snap.sanitize_nan_inf();
        assert_eq!(cleared, 3);
        assert_eq!(snap.ema_fast, 0.0);
        assert_eq!(snap.ema_slow, 100.0);
        assert_eq!(snap.sma, 0.0);
        assert_eq!(snap.vwap, 99.5);
        assert_eq!(snap.rsi, 0.0);
    }

    // -----------------------------------------------------------------------
    // §28.8 BUG-1 — RingBuffer::push_windowed & zero-period math safety
    // -----------------------------------------------------------------------

    #[test]
    fn test_push_windowed_evicts_exact_window_across_wraps() {
        let mut rb = RingBuffer::new();
        for i in 1..=200_u32 {
            let v = f64::from(i);
            let evicted = rb.push_windowed(v, 5);
            if i <= 5 {
                assert_eq!(evicted, None, "window=5 must not evict at tick {i}");
            } else {
                assert_eq!(
                    evicted,
                    Some(f64::from(i - 5)),
                    "window=5 must evict tick {} at tick {i}",
                    i - 5
                );
            }
        }
    }

    #[test]
    fn test_push_windowed_full_capacity_64_and_over_cap_clamped() {
        let cap = INDICATOR_RING_BUFFER_CAPACITY as u32;
        for window in [cap as u16, (cap as u16).saturating_add(50)] {
            let mut rb = RingBuffer::new();
            for i in 1..=(cap * 3) {
                let evicted = rb.push_windowed(f64::from(i), window);
                if i <= cap {
                    assert_eq!(evicted, None, "window={window} must not evict at tick {i}");
                } else {
                    assert_eq!(
                        evicted,
                        Some(f64::from(i - cap)),
                        "window={window} must evict tick {} at tick {i}",
                        i - cap
                    );
                }
            }
        }
    }

    #[test]
    fn test_push_windowed_period_one_and_zero() {
        let mut rb1 = RingBuffer::new();
        assert_eq!(rb1.push_windowed(10.0, 1), None);
        assert_eq!(rb1.push_windowed(20.0, 1), Some(10.0));
        for i in 3..=130_u32 {
            assert_eq!(
                rb1.push_windowed(f64::from(i * 10), 1),
                Some(f64::from((i - 1) * 10))
            );
        }

        let mut rb0 = RingBuffer::new();
        for i in 1..=100_u32 {
            assert_eq!(rb0.push_windowed(f64::from(i), 0), None);
        }
        assert!(rb0.is_empty(), "window=0 must be a pure no-op");
        // Switching 0 -> 1 -> 0 -> 1 must never evict a value from a disabled window=0 call.
        assert_eq!(rb0.push_windowed(10.0, 1), None);
        assert_eq!(rb0.len(), 1);
        assert_eq!(rb0.push_windowed(999.0, 0), None);
        assert_eq!(rb0.len(), 1);
        assert_eq!(rb0.push_windowed(20.0, 1), Some(10.0));
        assert_eq!(rb0.len(), 2);
    }

    #[test]
    fn test_zero_period_ema_alpha_and_wilder_factor_clamped_to_one() {
        assert_eq!(IndicatorParams::ema_alpha(0), 1.0);
        assert_eq!(IndicatorParams::wilder_factor(0), 1.0);
        assert!(IndicatorParams::ema_alpha(0).is_finite());
        assert!(IndicatorParams::wilder_factor(0).is_finite());
    }
}
