//! Tick gap detection — monitors feed health per security.
//!
//! Cold-path component: called from the trading pipeline tick processing loop
//! (NOT the hot-path binary parser). Tracks the last exchange timestamp per
//! security_id and emits warnings when gaps exceed configured thresholds.
//!
//! # Design
//! - HashMap-based O(1) per lookup (cold path, not latency-sensitive)
//! - No allocation after initial warmup (HashMap pre-sizes to known universe)
//! - Thresholds from compile-time constants (TICK_GAP_ALERT_THRESHOLD_SECS, etc.)
//! - Integrates with tracing for structured logging (Telegram alert on ERROR)

use std::collections::HashMap;
use std::time::Instant;

use tickvault_common::constants::{
    BACKLOG_TICK_AGE_MAX_SECS, BACKLOG_TICK_AGE_THRESHOLD_SECS, IST_UTC_OFFSET_SECONDS,
    STALE_LTP_THRESHOLD_SECS, TICK_GAP_ALERT_THRESHOLD_SECS, TICK_GAP_ERROR_THRESHOLD_SECS,
    TICK_GAP_MIN_TICKS_BEFORE_ACTIVE,
};
use tracing::{error, warn};

/// Per-security feed health state.
#[derive(Debug, Clone)]
struct SecurityFeedState {
    /// Last exchange timestamp seen by `record_tick` (epoch seconds, monotonic).
    last_exchange_timestamp: u32,
    /// Last exchange timestamp seen by `detect_timestamp_backwards_jump`
    /// (epoch seconds, monotonic). Kept separate from `last_exchange_timestamp`
    /// so backwards-jump detection never advances `record_tick`'s baseline and
    /// blinds forward-gap detection. `None` until backwards-jump detection runs.
    last_backwards_check_ts: Option<u32>,
    /// Total ticks received for this security (used for warmup gate).
    tick_count: u32,
    /// Wall-clock instant of the last tick received (for stale LTP detection).
    last_wall_clock: Instant,
    /// Whether a stale alert has already been emitted for the current gap.
    /// Prevents duplicate alerts until the instrument resumes ticking.
    stale_alerted: bool,
    /// Whether an ERROR-level gap alert has already been emitted for the
    /// current gap episode. Edge-triggered: fires once when a gap first
    /// crosses `TICK_GAP_ERROR_THRESHOLD_SECS`, resets when the instrument
    /// resumes ticking within the normal band (< WARN threshold). Prevents
    /// Telegram spam for illiquid F&O contracts that simply don't trade
    /// for minutes at a time during live hours.
    error_gap_alerted: bool,
}

/// Maximum number of individual per-instrument `error!` log lines emitted
/// inside a single scan (`detect_stale_instruments`) or 30s window
/// (`record_tick`) before coalescing the remainder into ONE summary `error!`.
const MAX_INDIVIDUAL_ERROR_LOGS: u32 = 5;

/// Maximum seconds an exchange timestamp may sit ahead of wall-clock IST
/// before being rejected as a corrupt/far-future frame (prevents a single
/// bad packet or `u32::MAX` from permanently poisoning monotonic baselines).
const MAX_FUTURE_TIMESTAMP_SKEW_SECS: u64 = 300;

/// Returns `true` when `exchange_timestamp` is either past the global year-2050
/// ceiling (`MAX_PLAUSIBLE_EXCHANGE_TS_SECS`) or farther ahead of `now_ist_secs`
/// than [`MAX_FUTURE_TIMESTAMP_SKEW_SECS`]. O(1).
#[inline]
fn is_implausible_future_timestamp(exchange_timestamp: u32, now_ist_secs: u64) -> bool {
    exchange_timestamp > crate::candles::multi_tf_aggregator::MAX_PLAUSIBLE_EXCHANGE_TS_SECS
        || u64::from(exchange_timestamp)
            > now_ist_secs.saturating_add(MAX_FUTURE_TIMESTAMP_SKEW_SECS)
}

#[inline]
fn current_now_ist_secs() -> u64 {
    #[allow(clippy::cast_sign_loss)] // APPROVED: Utc::now().timestamp() > 0 forever after 1970
    let secs = chrono::Utc::now()
        .timestamp()
        .saturating_add(i64::from(IST_UTC_OFFSET_SECONDS))
        .max(0) as u64;
    secs
}

/// Fixed-size, `Copy`, O(1) incremental aggregator tracking count, min/max gap,
/// and the worst 3 `((security_id, exchange_segment_code), gap_secs)` entries
/// with zero heap allocation and zero sorting (I-P1-11 composite key).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Top3GapSummary {
    count: u64,
    min_gap: u32,
    max_gap: u32,
    /// Descending by `gap_secs`; only `..usize::from(top3_len)` are valid.
    top3: [((u64, u8), u32); 3],
    top3_len: u8,
}

impl Top3GapSummary {
    #[inline]
    fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    fn clear(&mut self) {
        *self = Self::default();
    }

    #[inline]
    fn record(&mut self, key: (u64, u8), gap_secs: u32) {
        if self.count == 0 {
            self.min_gap = gap_secs;
            self.max_gap = gap_secs;
        } else {
            self.min_gap = self.min_gap.min(gap_secs);
            self.max_gap = self.max_gap.max(gap_secs);
        }
        self.count = self.count.saturating_add(1);

        let len = usize::from(self.top3_len);
        // Update existing composite (security_id, exchange_segment) in place if already in top3.
        for i in 0..len {
            if self.top3[i].0 == key {
                if gap_secs > self.top3[i].1 {
                    self.top3[i].1 = gap_secs;
                    let mut j = i;
                    while j > 0 && self.top3[j].1 > self.top3[j - 1].1 {
                        self.top3.swap(j, j - 1);
                        j -= 1;
                    }
                }
                return;
            }
        }
        // Insert into sorted descending top3 (at most 3 elements, O(1)).
        let mut insert_pos = len;
        for i in 0..len {
            if gap_secs > self.top3[i].1 {
                insert_pos = i;
                break;
            }
        }
        if insert_pos >= 3 {
            return;
        }
        let new_len = (len + 1).min(3);
        let mut idx = new_len - 1;
        while idx > insert_pos {
            self.top3[idx] = self.top3[idx - 1];
            idx -= 1;
        }
        self.top3[insert_pos] = (key, gap_secs);
        self.top3_len = new_len as u8;
    }

    fn format_worst_3(&self) -> String {
        use std::fmt::Write as _;
        let len = usize::from(self.top3_len);
        let mut out = String::with_capacity(len * 32);
        for i in 0..len {
            if i > 0 {
                out.push_str(", ");
            }
            let ((sid, seg), gap) = self.top3[i];
            if write!(out, "SID {sid}[seg={seg}]={gap}s").is_err() {
                break;
            }
        }
        out
    }
}

/// Tracks tick gaps per security for feed health monitoring.
///
/// Cold-path component — called once per tick from the trading pipeline.
/// Pre-allocate capacity based on expected universe size.
///
/// # Log Noise Reduction
/// WARN-level gaps are aggregated in O(1) space/time (`Top3GapSummary`) into a
/// periodic summary (every 30 seconds). ERROR-level gaps, RISK-GAP-03 backwards
/// errors, and stale LTP alerts emit up to [`MAX_INDIVIDUAL_ERROR_LOGS`]
/// individual lines per window/scan and coalesce any excess into ONE summary
/// `error!` with total count and worst 3 `(security_id, segment)` keys.
pub struct TickGapTracker {
    /// Per-instrument feed state, keyed on the I-P1-11 COMPOSITE
    /// `(security_id, exchange_segment_code)`.
    states: HashMap<(u64, u8), SecurityFeedState>,
    /// Total gap warnings emitted (for metrics/alerting).
    total_warnings: u64,
    /// Total gap errors emitted (for metrics/alerting).
    total_errors: u64,
    /// New instruments REFUSED because `states` is at capacity (2026-08-19).
    /// Non-zero means gap detection is blind for at least that many
    /// instruments — never silent, always counted.
    refused_instruments: u64,
    /// Total stale LTP alerts emitted (for metrics/alerting).
    total_stale_alerts: u64,
    /// Current count of active stale instruments (`stale_alerted == true`),
    /// kept in sync on stale detection, tick recovery, security drop, and reset.
    active_stale_instruments: u32,
    /// O(1) fixed-size incremental aggregator for WARN-level gaps since the
    /// last periodic summary flush (zero heap alloc, zero sort).
    pending_warn_summary: Top3GapSummary,
    /// Wall-clock of last summary log emission.
    last_summary_log: Instant,
    /// Individual `instrument_gap` ERROR lines emitted in the current 30s window.
    error_logs_in_window: u32,
    /// O(1) coalesced summary for excess `instrument_gap` ERRORs in the current window.
    suppressed_error_gaps: Top3GapSummary,
    /// Window start for `instrument_gap` ERROR storm capping.
    error_log_window_start: Instant,
    /// Individual `RISK-GAP-03` backwards ERROR lines emitted in the current 30s window.
    backwards_error_logs_in_window: u32,
    /// O(1) coalesced summary for excess `RISK-GAP-03` backwards ERRORs in the current window.
    suppressed_backwards_errors: Top3GapSummary,
    /// Window start for `RISK-GAP-03` backwards ERROR storm capping.
    backwards_error_window_start: Instant,
}

/// Interval between aggregated warning summary log emissions.
const LOG_SUMMARY_INTERVAL_SECS: u64 = 30;

impl TickGapTracker {
    /// Creates a new tracker with the specified initial capacity.
    ///
    /// # Arguments
    /// * `capacity` — Expected number of unique securities (avoids rehashing).
    /// Hard ceiling on tracked instruments (2026-08-19).
    ///
    /// Matches `day_ohlc_tracker::MAX_TRACKED_INSTRUMENTS` deliberately: both
    /// are per-instrument maps on the same universe, so a single figure means
    /// one number to reason about rather than two that can drift apart. 25,000
    /// is the authorized main-feed subscription capacity.
    pub const MAX_TRACKED_INSTRUMENTS: usize = 25_000;

    /// New instruments refused because the tracker is at capacity. Non-zero
    /// means gap detection is blind for that many instruments.
    #[must_use]
    pub fn refused_instruments(&self) -> u64 {
        self.refused_instruments
    }

    pub fn new(capacity: usize) -> Self {
        let now = Instant::now();
        Self {
            states: HashMap::with_capacity(capacity),
            total_warnings: 0,
            total_errors: 0,
            refused_instruments: 0,
            total_stale_alerts: 0,
            active_stale_instruments: 0,
            pending_warn_summary: Top3GapSummary::default(),
            last_summary_log: now,
            error_logs_in_window: 0,
            suppressed_error_gaps: Top3GapSummary::default(),
            error_log_window_start: now,
            backwards_error_logs_in_window: 0,
            suppressed_backwards_errors: Top3GapSummary::default(),
            backwards_error_window_start: now,
        }
    }

    /// Records a tick and checks for feed gaps.
    ///
    /// # Arguments
    /// * `security_id` — Dhan security identifier.
    /// * `exchange_timestamp` — Exchange timestamp in epoch seconds.
    ///
    /// # Returns
    /// `TickGapResult` indicating whether a gap was detected.
    pub fn record_tick(
        &mut self,
        security_id: u64,
        exchange_segment_code: u8,
        exchange_timestamp: u32,
    ) -> TickGapResult {
        self.record_tick_with_now_ist(
            security_id,
            exchange_segment_code,
            exchange_timestamp,
            current_now_ist_secs(),
        )
    }

    /// Inner form of [`Self::record_tick`] that accepts an injected
    /// `now_ist_secs` wall-clock. Kept `pub(crate)` so the unit tests in
    /// this module (and only those) can control time deterministically.
    pub(crate) fn record_tick_with_now_ist(
        &mut self,
        security_id: u64,
        exchange_segment_code: u8,
        exchange_timestamp: u32,
        now_ist_secs: u64,
    ) -> TickGapResult {
        // I-P1-11: the composite is the only unique instrument key.
        let key = (security_id, exchange_segment_code);
        // Far-future / `u32::MAX` guard — MUST run BEFORE any state mutation so
        // a single corrupt frame can never poison `last_exchange_timestamp`.
        if is_implausible_future_timestamp(exchange_timestamp, now_ist_secs) {
            metrics::counter!("tv_tick_gap_future_timestamp_rejected_total").increment(1);
            return TickGapResult::Ok;
        }
        // Backlog-tick filter — MUST run BEFORE any state mutation.
        #[allow(clippy::cast_possible_truncation)] // APPROVED: u32 suffices for ~136 years
        let tick_age_secs: u32 = {
            let delta = now_ist_secs.saturating_sub(u64::from(exchange_timestamp));
            delta.min(u64::from(u32::MAX)) as u32
        };
        // Bounded filter — only skip for ticks inside a realistic backlog
        // window. Absurdly old timestamps (e.g. unit-test stubs from
        // 2023) fall through to the gap-detection path unchanged.
        let is_backlog_tick = tick_age_secs > BACKLOG_TICK_AGE_THRESHOLD_SECS
            && tick_age_secs <= BACKLOG_TICK_AGE_MAX_SECS;
        if is_backlog_tick {
            return TickGapResult::Ok;
        }

        let now = Instant::now();
        if self.states.len() >= Self::MAX_TRACKED_INSTRUMENTS && !self.states.contains_key(&key) {
            self.refused_instruments = self.refused_instruments.saturating_add(1);
            metrics::counter!("tv_tick_gap_tracker_refused_total").increment(1);
            if self.refused_instruments.is_power_of_two() {
                tracing::error!(
                    code = "RISK-GAP-02",
                    security_id,
                    tracked = self.states.len(),
                    cap = Self::MAX_TRACKED_INSTRUMENTS,
                    refused_total = self.refused_instruments,
                    "tick-gap tracker at capacity — REFUSING to track a new \
                     instrument. Gap detection is now blind for it; the \
                     tracked set is unaffected. Raise the cap or shrink the \
                     universe."
                );
            }
            return TickGapResult::Ok;
        }

        // Roll the error-storm capping windows before mutating per-instrument state.
        if now.duration_since(self.error_log_window_start)
            >= std::time::Duration::from_secs(LOG_SUMMARY_INTERVAL_SECS)
        {
            self.flush_suppressed_error_summary(now);
        }
        if now.duration_since(self.backwards_error_window_start)
            >= std::time::Duration::from_secs(LOG_SUMMARY_INTERVAL_SECS)
        {
            self.flush_suppressed_backwards_summary(now);
        }

        let state = self.states.entry(key).or_insert(SecurityFeedState {
            last_exchange_timestamp: exchange_timestamp,
            last_backwards_check_ts: None,
            tick_count: 0,
            last_wall_clock: now,
            stale_alerted: false,
            error_gap_alerted: false,
        });

        state.tick_count = state.tick_count.saturating_add(1);
        state.last_wall_clock = now;
        if state.stale_alerted {
            state.stale_alerted = false; // Reset stale flag on any new tick.
            self.active_stale_instruments = self.active_stale_instruments.saturating_sub(1);
            metrics::gauge!("tv_stale_ltp_instruments")
                .set(f64::from(self.active_stale_instruments));
        }

        // Don't check gaps during warmup phase.
        if state.tick_count <= TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            state.last_exchange_timestamp = state.last_exchange_timestamp.max(exchange_timestamp);
            return TickGapResult::Ok;
        }

        // Compute gap (handle backwards/stale snapshots monotonically).
        let prev_ts = state.last_exchange_timestamp;
        let gap_secs = exchange_timestamp.saturating_sub(prev_ts);

        let result = if exchange_timestamp <= prev_ts {
            // Backwards or repeat snapshot: keep `last_exchange_timestamp`
            // monotonic and do NOT clear `error_gap_alerted` (a stale frame is
            // not forward recovery).
            TickGapResult::Ok
        } else if gap_secs >= TICK_GAP_ERROR_THRESHOLD_SECS {
            // ERROR: possible disconnection — edge-triggered per instrument and
            // storm-capped per 30s window to avoid alert floods on reconnect.
            self.total_errors = self.total_errors.saturating_add(1);
            if !state.error_gap_alerted {
                state.error_gap_alerted = true;
                if self.error_logs_in_window < MAX_INDIVIDUAL_ERROR_LOGS {
                    self.error_logs_in_window = self.error_logs_in_window.saturating_add(1);
                    error!(
                        code =
                            tickvault_common::error_code::ErrorCode::TickGap01TrackerGap.code_str(),
                        source = "instrument_gap",
                        security_id = security_id,
                        gap_secs = gap_secs,
                        last_ts = prev_ts,
                        current_ts = exchange_timestamp,
                        "tick feed gap — possible disconnection"
                    );
                } else {
                    self.suppressed_error_gaps.record(key, gap_secs);
                }
            }
            TickGapResult::Error { gap_secs }
        } else if gap_secs >= TICK_GAP_ALERT_THRESHOLD_SECS {
            // WARN: normal illiquidity gap — aggregate in O(1) space/time.
            self.pending_warn_summary.record(key, gap_secs);
            self.total_warnings = self.total_warnings.saturating_add(1);
            TickGapResult::Warning { gap_secs }
        } else {
            // Recovered — forward tick arrived within normal band. Clear error
            // edge-trigger so the next ERROR-level gap fires afresh.
            state.error_gap_alerted = false;
            TickGapResult::Ok
        };

        state.last_exchange_timestamp = prev_ts.max(exchange_timestamp);

        // Flush aggregated warning summary every LOG_SUMMARY_INTERVAL_SECS.
        if !self.pending_warn_summary.is_empty()
            && self.last_summary_log.elapsed()
                >= std::time::Duration::from_secs(LOG_SUMMARY_INTERVAL_SECS)
        {
            self.flush_warning_summary();
        }

        result
    }

    /// Emits ONE coalesced `error!` line for any excess `instrument_gap` alerts
    /// suppressed during the last window, then resets the window counter. O(1).
    fn flush_suppressed_error_summary(&mut self, now: Instant) {
        if !self.suppressed_error_gaps.is_empty() {
            let suppressed = self.suppressed_error_gaps.count;
            let total_in_window = suppressed.saturating_add(u64::from(self.error_logs_in_window));
            let min_gap = self.suppressed_error_gaps.min_gap;
            let max_gap = self.suppressed_error_gaps.max_gap;
            let worst = self.suppressed_error_gaps.format_worst_3();
            error!(
                code = tickvault_common::error_code::ErrorCode::TickGap01TrackerGap.code_str(),
                source = "instrument_gap_summary",
                total_gap_errors = total_in_window,
                suppressed_count = suppressed,
                min_gap_secs = min_gap,
                max_gap_secs = max_gap,
                worst = %worst,
                "tick feed gap error storm coalesced: {suppressed} additional instruments had gaps ({min_gap}-{max_gap}s)"
            );
            self.suppressed_error_gaps.clear();
        }
        self.error_logs_in_window = 0;
        self.error_log_window_start = now;
    }

    /// Emits ONE coalesced `error!` line for any excess `RISK-GAP-03` backwards
    /// alerts suppressed during the last window, then resets the window counter. O(1).
    fn flush_suppressed_backwards_summary(&mut self, now: Instant) {
        if !self.suppressed_backwards_errors.is_empty() {
            let suppressed = self.suppressed_backwards_errors.count;
            let total_in_window =
                suppressed.saturating_add(u64::from(self.backwards_error_logs_in_window));
            let min_delta = self.suppressed_backwards_errors.min_gap;
            let max_delta = self.suppressed_backwards_errors.max_gap;
            let worst = self.suppressed_backwards_errors.format_worst_3();
            error!(
                code = "RISK-GAP-03",
                source = "backwards_jump_summary",
                total_backwards_errors = total_in_window,
                suppressed_count = suppressed,
                min_delta_secs = min_delta,
                max_delta_secs = max_delta,
                worst = %worst,
                "backwards-timestamp error storm coalesced: {suppressed} additional jumps ({min_delta}-{max_delta}s)"
            );
            self.suppressed_backwards_errors.clear();
        }
        self.backwards_error_logs_in_window = 0;
        self.backwards_error_window_start = now;
    }

    /// Flushes accumulated warning gaps into a single summary log line.
    /// O(1) time and O(1) space: no heap growth, no sort.
    fn flush_warning_summary(&mut self) {
        if self.pending_warn_summary.is_empty() {
            return;
        }
        let count = self.pending_warn_summary.count;
        let min_gap = self.pending_warn_summary.min_gap;
        let max_gap = self.pending_warn_summary.max_gap;
        let sample_str = self.pending_warn_summary.format_worst_3();

        warn!(
            gap_count = count,
            min_gap_secs = min_gap,
            max_gap_secs = max_gap,
            worst = %sample_str,
            "tick feed gaps (30s summary): {count} instruments had gaps ({min_gap}-{max_gap}s)"
        );

        self.pending_warn_summary.clear();
        self.last_summary_log = Instant::now();
    }

    /// Returns the total number of gap warnings emitted.
    pub fn total_warnings(&self) -> u64 {
        self.total_warnings
    }

    /// Returns the total number of gap errors emitted.
    pub fn total_errors(&self) -> u64 {
        self.total_errors
    }

    /// Returns the number of securities currently tracked.
    pub fn tracked_securities(&self) -> usize {
        self.states.len()
    }

    /// Returns the total number of stale LTP alerts emitted.
    pub fn total_stale_alerts(&self) -> u64 {
        self.total_stale_alerts
    }

    /// Returns the current number of active stale instruments (`stale_alerted == true`).
    #[must_use]
    pub fn active_stale_instruments(&self) -> u32 {
        self.active_stale_instruments
    }

    /// Scans all tracked instruments for stale LTP (frozen >10 min wall-clock).
    ///
    /// Called periodically from the cold path (watchdog/heartbeat, NOT hot loop).
    /// O(n) where n = tracked securities — acceptable on cold path every 30s.
    ///
    /// Each stale instrument is alerted only once per staleness episode.
    /// When a new tick arrives, `stale_alerted` resets (in `record_tick`).
    /// Caps individual `error!` lines at [`MAX_INDIVIDUAL_ERROR_LOGS`] per scan
    /// and emits ONE coalesced summary `error!` carrying total count and worst 3 SIDs.
    ///
    /// Returns the count of newly-stale instruments detected in this scan.
    pub fn detect_stale_instruments(&mut self) -> u32 {
        self.detect_stale_instruments_at(Instant::now())
    }

    /// Deterministic inner form of [`Self::detect_stale_instruments`] accepting
    /// an explicit monotonic `now` instant so tests can advance time forward
    /// without relying on `Instant::checked_sub` (which fails on fresh VMs with
    /// uptime shorter than `STALE_LTP_THRESHOLD_SECS`).
    pub(crate) fn detect_stale_instruments_at(&mut self, now: Instant) -> u32 {
        let threshold = std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS);
        let mut newly_stale: u32 = 0;
        let mut active_stale: u32 = 0;
        let mut stale_summary = Top3GapSummary::default();

        for (&security_id, state) in &mut self.states {
            // Only check instruments that have passed warmup.
            if state.tick_count <= TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
                if state.stale_alerted {
                    active_stale = active_stale.saturating_add(1);
                }
                continue;
            }

            let elapsed = now.saturating_duration_since(state.last_wall_clock);
            if elapsed >= threshold && !state.stale_alerted {
                let frozen_secs = elapsed.as_secs();
                let frozen_u32 = u32::try_from(frozen_secs).unwrap_or(u32::MAX);
                stale_summary.record(security_id, frozen_u32);
                if newly_stale < MAX_INDIVIDUAL_ERROR_LOGS {
                    error!(
                        code =
                            tickvault_common::error_code::ErrorCode::TickGap01TrackerGap.code_str(),
                        source = "stale_ltp",
                        security_id = security_id.0,
                        exchange_segment_code = security_id.1,
                        frozen_secs = frozen_secs,
                        last_exchange_ts = state.last_exchange_timestamp,
                        "stale LTP detected — no tick for >10 minutes"
                    );
                }
                state.stale_alerted = true;
                self.total_stale_alerts = self.total_stale_alerts.saturating_add(1);
                newly_stale = newly_stale.saturating_add(1);
            }
            if state.stale_alerted {
                active_stale = active_stale.saturating_add(1);
            }
        }

        if newly_stale > MAX_INDIVIDUAL_ERROR_LOGS {
            let suppressed = newly_stale.saturating_sub(MAX_INDIVIDUAL_ERROR_LOGS);
            let worst = stale_summary.format_worst_3();
            error!(
                code = tickvault_common::error_code::ErrorCode::TickGap01TrackerGap.code_str(),
                source = "stale_ltp_summary",
                newly_stale = newly_stale,
                suppressed_count = suppressed,
                min_frozen_secs = stale_summary.min_gap,
                max_frozen_secs = stale_summary.max_gap,
                worst = %worst,
                "stale LTP error storm coalesced: {newly_stale} instruments frozen >10m ({suppressed} suppressed)"
            );
        }

        // Publish the true active stale count unconditionally (including 0.0
        // after recovery) rather than only the `newly_stale` delta.
        self.active_stale_instruments = active_stale;
        metrics::gauge!("tv_stale_ltp_instruments").set(f64::from(active_stale));

        newly_stale
    }

    /// Resets all tracking state (call at daily reset).
    pub fn reset(&mut self) {
        // Flush any pending summaries before clearing state.
        let now = Instant::now();
        self.flush_warning_summary();
        self.flush_suppressed_error_summary(now);
        self.flush_suppressed_backwards_summary(now);
        self.states.clear();
        self.total_warnings = 0;
        self.total_errors = 0;
        self.refused_instruments = 0;
        self.total_stale_alerts = 0;
        self.active_stale_instruments = 0;
        metrics::gauge!("tv_stale_ltp_instruments").set(0.0);
        self.pending_warn_summary.clear();
        self.suppressed_error_gaps.clear();
        self.error_logs_in_window = 0;
        self.suppressed_backwards_errors.clear();
        self.backwards_error_logs_in_window = 0;
    }

    /// Drops per-SID state for a set of securities. Intended caller:
    /// any code that just mid-session-subscribed a new set of
    /// instruments (e.g. Phase 2 scheduler). The next tick for each
    /// reset SID will re-seed state cleanly, preventing the
    /// "old-backlog-ts vs new-real-time-ts" false-positive ERROR the
    /// backlog filter fix (2026-04-24, item B) also addresses.
    ///
    /// Defensive companion to the backlog-filter fix — either one alone
    /// prevents the issue; both together are belt-and-suspenders.
    ///
    /// Cold path — runs once per Phase 2 dispatch, not per tick. O(n)
    /// in `ids.len()`.
    /// Removes every tracked entry whose security_id is in `ids`, across ALL
    /// segments. Callers pass bare ids (they are unsubscribing an instrument,
    /// not one segment of it), so this clears each id wherever it appears —
    /// leaving a stale entry behind under another segment would resurrect the
    /// masking this composite key exists to prevent.
    pub fn reset_for_securities(&mut self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let mut removed_stale: u32 = 0;
        // O(1) EXEMPT: cold path, once per dispatch, never per tick
        if ids.len() <= 16 {
            self.states.retain(|(sid, _seg), state| {
                let keep = !ids.contains(sid);
                if !keep && state.stale_alerted {
                    removed_stale = removed_stale.saturating_add(1);
                }
                keep
            });
        } else {
            let mut drop_set = std::collections::HashSet::with_capacity_and_hasher(
                ids.len(),
                ahash::RandomState::new(),
            );
            drop_set.extend(ids.iter().copied());
            self.states.retain(|(sid, _seg), state| {
                let keep = !drop_set.contains(sid);
                if !keep && state.stale_alerted {
                    removed_stale = removed_stale.saturating_add(1);
                }
                keep
            });
        }
        if removed_stale > 0 {
            self.active_stale_instruments =
                self.active_stale_instruments.saturating_sub(removed_stale);
            metrics::gauge!("tv_stale_ltp_instruments")
                .set(f64::from(self.active_stale_instruments));
        }
    }

    /// **P8.1 primitive** — snapshots the set of securities that have
    /// received at least one tick within the last `window_secs` of
    /// wall-clock time, along with each one's last exchange timestamp.
    ///
    /// Intended caller: the WebSocket reconnect handler. On every
    /// reconnect event the handler calls this and, for each returned
    /// `(security_id, last_exchange_ts)` pair, emits a
    /// `GapBackfillRequest` whose `from_ist_secs = last_exchange_ts`
    /// and `to_ist_secs = now_ist_secs`. The backfill worker then
    /// issues a one-shot historical-candle fetch to close the gap.
    ///
    /// Cold path — runs once per reconnect, not per tick. O(n) in
    /// the number of tracked securities (typically ≤ 25,000) — a
    /// full scan is acceptable because reconnects are rare (< 1/hr
    /// in healthy ops).
    ///
    /// # Arguments
    /// * `window_secs` — how far back to look. 300 s (5 min) is the
    ///   plan default: any security that was active in the last 5
    ///   minutes is worth backfilling.
    ///
    /// # Returns
    /// Pairs of `(security_id, last_exchange_timestamp)` suitable for
    /// feeding directly into [`GapBackfillRequest`] construction.
    /// Securities still in warmup are excluded (they have no real
    /// gap history yet).
    /// Returns `(security_id, exchange_segment_code, last_exchange_timestamp)`
    /// — the segment is carried so a caller can tell two same-id instruments
    /// apart, which is the whole point of the composite key.
    pub fn snapshot_active_window(&self, window_secs: u64) -> Vec<(u64, u8, u32)> {
        let now = Instant::now();
        let window = std::time::Duration::from_secs(window_secs);
        let mut out = Vec::with_capacity(self.states.len());
        for (&(sid, seg), state) in &self.states {
            if state.tick_count <= TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
                continue;
            }
            let age = now.duration_since(state.last_wall_clock);
            if age <= window {
                out.push((sid, seg, state.last_exchange_timestamp));
            }
        }
        out
    }

    /// **P8.1 accompaniment** — records that a WebSocket reconnect
    /// event was observed. Emits a structured error log with the
    /// recently-active security count (which auto-fires Telegram via
    /// the Loki hook) and increments a Prometheus counter so Grafana
    /// can correlate reconnect frequency against missed-tick volume.
    ///
    /// Returns the list of recently-active securities for the caller
    /// to feed into the backfill pipeline.
    pub fn record_reconnect_event(
        &self,
        connection_label: &str,
        window_secs: u64,
    ) -> Vec<(u64, u8, u32)> {
        let active = self.snapshot_active_window(window_secs);
        metrics::counter!(
            "tv_ws_reconnect_recently_active_securities_total",
            "label" => connection_label.to_string() // O(1) EXEMPT: cold path — fires once per reconnect
        )
        .increment(active.len() as u64);
        tracing::error!(
            code = tickvault_common::error_code::ErrorCode::TickGap01TrackerGap.code_str(),
            source = "reconnect_backfill_window",
            connection_label = connection_label,
            recently_active_count = active.len(),
            window_secs = window_secs,
            "WS reconnect detected — backfill window opened for recently-active securities"
        );
        active
    }
}

/// Result of a tick gap check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickGapResult {
    /// No gap detected — tick within normal interval.
    Ok,
    /// Warning-level gap detected (> TICK_GAP_ALERT_THRESHOLD_SECS).
    Warning { gap_secs: u32 },
    /// Error-level gap detected (> TICK_GAP_ERROR_THRESHOLD_SECS).
    Error { gap_secs: u32 },
}

/// Result of a backwards-jump check (out-of-order tick delivery).
///
/// Distinct from `TickGapResult` — gaps describe forward jumps (time skipped
/// forward), backwards jumps describe time going *backward*, which cannot
/// happen in a correctly ordered feed. Out-of-order delivery corrupts
/// candle aggregation and must be flagged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackwardsJumpResult {
    /// Monotonic / equal timestamp — no backward motion.
    Normal,
    /// Timestamp moved backward by `delta_secs` relative to `last_seen`.
    Backwards { delta_secs: u32, last_seen: u32 },
    /// First time this security_id has been seen by the detector.
    FirstSeen,
}

impl TickGapTracker {
    // RISK-GAP-03: out-of-order tick delivery detector.
    /// Flags when a tick arrives with `exchange_timestamp` *earlier* than
    /// the last-seen timestamp for the same `security_id`.
    ///
    /// Complements `record_tick` (which flags forward gaps between
    /// consecutive ticks). Backwards jumps are never legitimate in the
    /// Dhan live feed — they indicate out-of-order delivery that would
    /// otherwise corrupt candle aggregation downstream.
    ///
    /// # Arguments
    /// * `security_id` — Dhan security identifier.
    /// * `exchange_timestamp` — Exchange timestamp in IST epoch seconds.
    ///
    /// # Returns
    /// `BackwardsJumpResult::FirstSeen` if this security_id has no prior
    /// state, `Normal` on monotonic or equal timestamps, or `Backwards`
    /// with the size of the jump and the prior timestamp.
    ///
    /// # Side effects
    /// * Emits `tv_tick_backwards_jump_total` on every `Backwards` result
    ///   with label `security_id_bucket` (id / 1000).
    /// * Emits a storm-capped tracing `error!` with `code = "RISK-GAP-03"`
    ///   when the delta is at or above `TICK_GAP_ERROR_THRESHOLD_SECS`.
    pub fn detect_timestamp_backwards_jump(
        &mut self,
        security_id: u64,
        exchange_segment_code: u8,
        exchange_timestamp: u32,
    ) -> BackwardsJumpResult {
        self.detect_timestamp_backwards_jump_with_now_ist(
            security_id,
            exchange_segment_code,
            exchange_timestamp,
            current_now_ist_secs(),
        )
    }

    /// Deterministic inner form of [`Self::detect_timestamp_backwards_jump`]
    /// accepting an injected `now_ist_secs` wall-clock. O(1), zero heap alloc.
    pub(crate) fn detect_timestamp_backwards_jump_with_now_ist(
        &mut self,
        security_id: u64,
        exchange_segment_code: u8,
        exchange_timestamp: u32,
        now_ist_secs: u64,
    ) -> BackwardsJumpResult {
        use std::collections::hash_map::Entry;

        let key = (security_id, exchange_segment_code);
        // Far-future / `u32::MAX` guard — MUST run BEFORE any state mutation so
        // a single corrupt frame can never poison `last_backwards_check_ts`.
        if is_implausible_future_timestamp(exchange_timestamp, now_ist_secs) {
            metrics::counter!("tv_tick_gap_future_timestamp_rejected_total").increment(1);
            return if self.states.contains_key(&key) {
                BackwardsJumpResult::Normal
            } else {
                BackwardsJumpResult::FirstSeen
            };
        }

        let at_capacity = self.states.len() >= Self::MAX_TRACKED_INSTRUMENTS;
        let outcome = match self.states.entry(key) {
            Entry::Vacant(v) => {
                if at_capacity {
                    self.refused_instruments = self.refused_instruments.saturating_add(1);
                    metrics::counter!("tv_tick_gap_tracker_refused_total").increment(1);
                    if self.refused_instruments.is_power_of_two() {
                        tracing::error!(
                            code = "RISK-GAP-02",
                            security_id,
                            tracked = self.states.len(),
                            cap = Self::MAX_TRACKED_INSTRUMENTS,
                            refused_total = self.refused_instruments,
                            "tick-gap tracker at capacity — REFUSING to track a new \
                             instrument in backwards-jump detection. Out-of-order \
                             detection is now blind for it; the tracked set is unaffected."
                        );
                    }
                    return BackwardsJumpResult::FirstSeen;
                }
                v.insert(SecurityFeedState {
                    last_exchange_timestamp: 0,
                    last_backwards_check_ts: Some(exchange_timestamp),
                    tick_count: 0,
                    last_wall_clock: Instant::now(),
                    stale_alerted: false,
                    error_gap_alerted: false,
                });
                return BackwardsJumpResult::FirstSeen;
            }
            Entry::Occupied(mut o) => {
                let last_seen = o
                    .get()
                    .last_backwards_check_ts
                    .unwrap_or(o.get().last_exchange_timestamp);
                if exchange_timestamp >= last_seen {
                    o.get_mut().last_backwards_check_ts = Some(exchange_timestamp);
                    return BackwardsJumpResult::Normal;
                }
                if o.get().last_backwards_check_ts.is_none() {
                    o.get_mut().last_backwards_check_ts = Some(last_seen);
                }
                let delta_secs = last_seen.saturating_sub(exchange_timestamp);
                (delta_secs, last_seen)
            }
        };

        let (delta_secs, last_seen) = outcome;

        // RISK-GAP-03: 4 static-literal arms keep label cardinality
        // at 4 and hit the zero-allocation &'static [Label]
        // expansion of `metrics::counter!` on the backwards path.
        if security_id < 10_000 {
            metrics::counter!(
                "tv_tick_backwards_jump_total",
                "security_id_bucket" => "0-9999",
            )
            .increment(1);
        } else if security_id < 100_000 {
            metrics::counter!(
                "tv_tick_backwards_jump_total",
                "security_id_bucket" => "10000-99999",
            )
            .increment(1);
        } else if security_id < 1_000_000 {
            metrics::counter!(
                "tv_tick_backwards_jump_total",
                "security_id_bucket" => "100000-999999",
            )
            .increment(1);
        } else {
            metrics::counter!(
                "tv_tick_backwards_jump_total",
                "security_id_bucket" => "1000000+",
            )
            .increment(1);
        }

        if delta_secs >= TICK_GAP_ERROR_THRESHOLD_SECS {
            let now = Instant::now();
            if now.duration_since(self.backwards_error_window_start)
                >= std::time::Duration::from_secs(LOG_SUMMARY_INTERVAL_SECS)
            {
                self.flush_suppressed_backwards_summary(now);
            }
            if self.backwards_error_logs_in_window < MAX_INDIVIDUAL_ERROR_LOGS {
                self.backwards_error_logs_in_window =
                    self.backwards_error_logs_in_window.saturating_add(1);
                // RISK-GAP-03: Telegram-routed ERROR on large backward jump (storm-capped).
                error!(
                    code = "RISK-GAP-03",
                    security_id = security_id,
                    exchange_segment_code = exchange_segment_code,
                    delta_secs = delta_secs,
                    last_seen = last_seen,
                    current_ts = exchange_timestamp,
                    "tick exchange_timestamp moved backward — out-of-order delivery"
                );
            } else {
                self.suppressed_backwards_errors.record(key, delta_secs);
            }
            self.total_errors = self.total_errors.saturating_add(1);
        }

        BackwardsJumpResult::Backwards {
            delta_secs,
            last_seen,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_tracker_empty() {
        let tracker = TickGapTracker::new(100);
        assert_eq!(tracker.tracked_securities(), 0);
        assert_eq!(tracker.total_warnings(), 0);
        assert_eq!(tracker.total_errors(), 0);
    }

    #[test]
    fn warmup_phase_no_alerts() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        // During warmup, even large gaps should not trigger alerts.
        for i in 0..TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            let result = tracker.record_tick(1001, 0, base_ts + i * 100);
            assert_eq!(result, TickGapResult::Ok);
        }
        assert_eq!(tracker.total_warnings(), 0);
        assert_eq!(tracker.total_errors(), 0);
    }

    #[test]
    fn normal_ticks_no_gap() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        // Fill warmup
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        // Normal 1-second intervals
        let post_warmup = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + 1;
        let result = tracker.record_tick(1001, 0, post_warmup);
        assert_eq!(result, TickGapResult::Ok);
        assert_eq!(tracker.total_warnings(), 0);
    }

    #[test]
    fn warning_level_gap() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        // Fill warmup with 1-sec intervals
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        // Now send a tick with a gap at warning threshold
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ALERT_THRESHOLD_SECS;
        let result = tracker.record_tick(1001, 0, gap_ts);
        assert!(matches!(result, TickGapResult::Warning { .. }));
        assert_eq!(tracker.total_warnings(), 1);
        assert_eq!(tracker.total_errors(), 0);
    }

    #[test]
    fn error_level_gap() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        // Fill warmup
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        // Send a tick with error-level gap
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS;
        let result = tracker.record_tick(1001, 0, gap_ts);
        assert!(matches!(result, TickGapResult::Error { .. }));
        assert_eq!(tracker.total_errors(), 1);
    }

    #[test]
    fn multiple_securities_independent() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        // Warm up both securities
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
            tracker.record_tick(1002, 0, base_ts + i);
        }
        // Gap on security 1001 only
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ALERT_THRESHOLD_SECS;
        let r1 = tracker.record_tick(1001, 0, gap_ts);
        assert!(matches!(r1, TickGapResult::Warning { .. }));

        // Normal tick on security 1002
        let normal_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + 1;
        let r2 = tracker.record_tick(1002, 0, normal_ts);
        assert_eq!(r2, TickGapResult::Ok);

        assert_eq!(tracker.tracked_securities(), 2);
    }

    #[test]
    fn reset_clears_all() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        assert_eq!(tracker.tracked_securities(), 1);

        tracker.reset();
        assert_eq!(tracker.tracked_securities(), 0);
        assert_eq!(tracker.total_warnings(), 0);
        assert_eq!(tracker.total_errors(), 0);
    }

    // -----------------------------------------------------------------------
    // 2026-04-24 backlog-tick state-corruption bug (Item B)
    //
    // Direct reproduction of the production scenario: on Phase 2 dispatch
    // at 12:08:08 IST, Dhan replayed SID 76918 at ts=1777031498 (12:02:38
    // IST), age ~6 min. Pre-fix, the backlog filter correctly skipped the
    // gap-check branch BUT updated `last_exchange_timestamp` to the old
    // value. The next real-time tick at ts=1777032558 (12:09:18 IST)
    // computed gap = 1060s and fired ERROR. Post-fix, no state mutation
    // occurs on backlog ticks, so the next real-time tick simply seeds
    // fresh state (or computes tiny gap against the prior real-time tick).
    // -----------------------------------------------------------------------

    #[test]
    fn test_backlog_tick_then_realtime_tick_does_not_fire_gap_error() {
        let mut tracker = TickGapTracker::new(10);
        // Exact production timestamps from the 2026-04-24 12:09:21 IST log.
        let backlog_ts: u32 = 1_777_031_498; // 12:02:38 IST (trade 6+ min ago)
        let realtime_ts: u32 = 1_777_032_558; // 12:09:18 IST (new live tick)
        let now_ist_1: u64 = 1_777_032_558; // wall clock at backlog arrival
        let now_ist_2: u64 = 1_777_032_560; // wall clock ~2s later

        // Scenario: first-ever tick for this SID is a Dhan-replay backlog.
        let r1 = tracker.record_tick_with_now_ist(76918, 0, backlog_ts, now_ist_1);
        assert_eq!(r1, TickGapResult::Ok);
        // POST-FIX: no state created for backlog-only first tick.
        assert_eq!(
            tracker.tracked_securities(),
            0,
            "backlog-only first tick must NOT create tracking state"
        );

        // Now a real-time tick arrives for the same SID.
        let r2 = tracker.record_tick_with_now_ist(76918, 0, realtime_ts, now_ist_2);
        assert_eq!(
            r2,
            TickGapResult::Ok,
            "real-time tick following a backlog must NOT fire gap ERROR; \
             pre-fix this computed 1060s gap and fired ERROR"
        );
        assert_eq!(tracker.total_errors(), 0);
        assert_eq!(tracker.total_warnings(), 0);
        assert_eq!(tracker.tracked_securities(), 1);
    }

    #[test]
    fn test_backlog_only_first_tick_does_not_create_state() {
        let mut tracker = TickGapTracker::new(10);
        let backlog_ts: u32 = 1_777_031_000;
        let now_ist: u64 = 1_777_032_558; // 1558s age — well inside [60, 86400]
        let result = tracker.record_tick_with_now_ist(12345, 0, backlog_ts, now_ist);
        assert_eq!(result, TickGapResult::Ok);
        assert_eq!(
            tracker.tracked_securities(),
            0,
            "a backlog-only tick must leave the tracker empty"
        );
        assert_eq!(tracker.total_warnings(), 0);
        assert_eq!(tracker.total_errors(), 0);
    }

    #[test]
    fn test_backlog_tick_preserves_existing_state() {
        // Verify: if state exists from a prior real-time tick, a backlog
        // tick must NOT mutate last_exchange_timestamp or tick_count.
        let mut tracker = TickGapTracker::new(10);
        // Warm up with real-time ticks.
        let base_ts: u32 = 1_777_032_550;
        let now_ist: u64 = u64::from(base_ts + 5);
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick_with_now_ist(7777, 0, base_ts + i, now_ist);
        }
        let before_count = tracker.tracked_securities();
        // Now inject a backlog tick from 10 minutes ago.
        let backlog_ts: u32 = base_ts - 600;
        let now_after_backlog: u64 = u64::from(base_ts + 10);
        let result = tracker.record_tick_with_now_ist(7777, 0, backlog_ts, now_after_backlog);
        assert_eq!(result, TickGapResult::Ok);
        assert_eq!(tracker.tracked_securities(), before_count);

        // A subsequent real-time tick computes gap against the PRE-backlog
        // last_ts (not the backlog ts), so the gap is small.
        let realtime_ts: u32 = base_ts + 10;
        let r = tracker.record_tick_with_now_ist(7777, 0, realtime_ts, u64::from(realtime_ts));
        assert_eq!(
            r,
            TickGapResult::Ok,
            "real-time tick after backlog must see small gap, not huge"
        );
        assert_eq!(tracker.total_errors(), 0);
    }

    #[test]
    fn test_reset_for_securities_drops_per_sid_state() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts: u32 = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
            tracker.record_tick(1002, 0, base_ts + i);
            tracker.record_tick(1003, 0, base_ts + i);
        }
        assert_eq!(tracker.tracked_securities(), 3);

        tracker.reset_for_securities(&[1001, 1002]);
        assert_eq!(tracker.tracked_securities(), 1);
    }

    #[test]
    fn test_reset_for_securities_empty_list_noop() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts: u32 = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        assert_eq!(tracker.tracked_securities(), 1);
        tracker.reset_for_securities(&[]);
        assert_eq!(tracker.tracked_securities(), 1);
    }

    #[test]
    fn test_reset_for_securities_unknown_id_noop() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts: u32 = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        assert_eq!(tracker.tracked_securities(), 1);
        // Removing an unknown SID is a no-op, not a panic.
        tracker.reset_for_securities(&[9999, 8888]);
        assert_eq!(tracker.tracked_securities(), 1);
    }

    #[test]
    fn test_error_threshold_is_300_seconds_per_2026_04_24_raise() {
        // Ratchet: 2026-04-24 raised threshold from 120s to 300s to
        // eliminate false-positive spam from illiquid F&O. A tick gap
        // of 250s must be WARN (not ERROR) post-raise.
        assert_eq!(TICK_GAP_ERROR_THRESHOLD_SECS, 300);
        assert!(
            TICK_GAP_ERROR_THRESHOLD_SECS > TICK_GAP_ALERT_THRESHOLD_SECS * 5,
            "ERROR threshold must be well above WARN threshold to avoid \
             collapsing into a single severity tier"
        );
    }

    // -----------------------------------------------------------------------
    // Edge cases: out-of-order timestamps, gap_secs values, counters
    // -----------------------------------------------------------------------

    #[test]
    fn out_of_order_timestamp_returns_ok() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        // Fill warmup
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        // Send an older timestamp (out-of-order) — saturating_sub → gap = 0 → Ok
        let result = tracker.record_tick(1001, 0, base_ts);
        assert_eq!(result, TickGapResult::Ok);
        assert_eq!(tracker.total_warnings(), 0);
        assert_eq!(tracker.total_errors(), 0);
    }

    #[test]
    fn warning_result_carries_gap_seconds() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ALERT_THRESHOLD_SECS;
        let result = tracker.record_tick(1001, 0, gap_ts);
        match result {
            TickGapResult::Warning { gap_secs } => {
                assert_eq!(gap_secs, TICK_GAP_ALERT_THRESHOLD_SECS);
            }
            other => panic!("expected Warning, got {:?}", other),
        }
    }

    #[test]
    fn error_result_carries_gap_seconds() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS;
        let result = tracker.record_tick(1001, 0, gap_ts);
        match result {
            TickGapResult::Error { gap_secs } => {
                assert_eq!(gap_secs, TICK_GAP_ERROR_THRESHOLD_SECS);
            }
            other => panic!("expected Error, got {:?}", other),
        }
    }

    #[test]
    fn reset_mid_warmup_restarts_from_scratch() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        // Partial warmup
        for i in 0..TICK_GAP_MIN_TICKS_BEFORE_ACTIVE / 2 {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        tracker.reset();

        // After reset, warmup starts fresh — large gaps should still be suppressed
        let result = tracker.record_tick(1001, 0, base_ts + 1_000_000);
        assert_eq!(result, TickGapResult::Ok);
        assert_eq!(tracker.total_warnings(), 0);
    }

    #[test]
    fn gap_just_below_warning_threshold_is_ok() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        // Gap one second below warning threshold
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ALERT_THRESHOLD_SECS - 1;
        let result = tracker.record_tick(1001, 0, gap_ts);
        assert_eq!(result, TickGapResult::Ok);
    }

    #[test]
    fn cumulative_counters_increment() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        let last = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE;
        // Two consecutive warning-level gaps
        tracker.record_tick(1001, 0, last + TICK_GAP_ALERT_THRESHOLD_SECS);
        tracker.record_tick(
            1001,
            0,
            last + TICK_GAP_ALERT_THRESHOLD_SECS + TICK_GAP_ALERT_THRESHOLD_SECS,
        );
        assert_eq!(tracker.total_warnings(), 2);
    }

    #[test]
    fn zero_capacity_tracker_works() {
        let mut tracker = TickGapTracker::new(0);
        let result = tracker.record_tick(1001, 0, 1_700_000_000);
        assert_eq!(result, TickGapResult::Ok);
        assert_eq!(tracker.tracked_securities(), 1);
    }

    // -----------------------------------------------------------------------
    // Warmup boundary: exact threshold tick
    // -----------------------------------------------------------------------

    #[test]
    fn warmup_boundary_exact_threshold_tick_still_suppressed() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        // Feed exactly TICK_GAP_MIN_TICKS_BEFORE_ACTIVE ticks with large gaps.
        // The tick_count goes from 1..=threshold; tick at threshold should still be suppressed.
        for i in 0..TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            let result = tracker.record_tick(1001, 0, base_ts + i * 1000); // 1000s gaps
            assert_eq!(
                result,
                TickGapResult::Ok,
                "warmup tick {} must be Ok",
                i + 1
            );
        }
        assert_eq!(tracker.total_warnings(), 0);
        assert_eq!(tracker.total_errors(), 0);
    }

    #[test]
    fn warmup_boundary_first_post_warmup_tick_can_detect_gap() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        // Fill warmup with 1-sec intervals
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }

        // The next tick (TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + 1) is the first
        // post-warmup tick that CAN detect a gap.
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ALERT_THRESHOLD_SECS;
        let result = tracker.record_tick(1001, 0, gap_ts);
        assert!(
            matches!(result, TickGapResult::Warning { .. }),
            "first post-warmup tick must detect warning gap"
        );
    }

    // -----------------------------------------------------------------------
    // Counter saturation at u64::MAX
    // -----------------------------------------------------------------------

    #[test]
    fn warning_counter_saturates_at_u64_max() {
        let mut tracker = TickGapTracker::new(10);
        // Pre-set counter to near max
        tracker.total_warnings = u64::MAX - 1;

        let base_ts = 1_700_000_000;
        // Fill warmup
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }

        // Trigger warning
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ALERT_THRESHOLD_SECS;
        tracker.record_tick(1001, 0, gap_ts);
        assert_eq!(tracker.total_warnings(), u64::MAX);

        // Another warning should saturate at MAX, not overflow
        let gap_ts2 = gap_ts + TICK_GAP_ALERT_THRESHOLD_SECS;
        tracker.record_tick(1001, 0, gap_ts2);
        assert_eq!(tracker.total_warnings(), u64::MAX);
    }

    #[test]
    fn error_counter_saturates_at_u64_max() {
        let mut tracker = TickGapTracker::new(10);
        tracker.total_errors = u64::MAX - 1;

        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }

        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS;
        tracker.record_tick(1001, 0, gap_ts);
        assert_eq!(tracker.total_errors(), u64::MAX);

        let gap_ts2 = gap_ts + TICK_GAP_ERROR_THRESHOLD_SECS;
        tracker.record_tick(1001, 0, gap_ts2);
        assert_eq!(tracker.total_errors(), u64::MAX);
    }

    // -----------------------------------------------------------------------
    // Tick count saturation at u32::MAX
    // -----------------------------------------------------------------------

    #[test]
    fn tick_count_saturates_at_u32_max() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        // Insert first tick to create the entry
        tracker.record_tick(1001, 0, base_ts);

        // Set tick_count to near max
        tracker.states.get_mut(&(1001, 0)).unwrap().tick_count = u32::MAX - 1;

        // Two more ticks should saturate at MAX, not overflow
        tracker.record_tick(1001, 0, base_ts + 1);
        assert_eq!(tracker.states.get(&(1001, 0)).unwrap().tick_count, u32::MAX);

        tracker.record_tick(1001, 0, base_ts + 2);
        assert_eq!(tracker.states.get(&(1001, 0)).unwrap().tick_count, u32::MAX);
    }

    // -----------------------------------------------------------------------
    // Coverage gap-fill: TickGapResult variants, gap between warning and error
    // thresholds, many securities tracking, reset after gaps
    // -----------------------------------------------------------------------

    #[test]
    fn gap_between_warning_and_error_threshold_is_warning() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        // Gap exactly at (alert + error) / 2 — should be Warning not Error
        let mid_gap = (TICK_GAP_ALERT_THRESHOLD_SECS + TICK_GAP_ERROR_THRESHOLD_SECS) / 2;
        if (TICK_GAP_ALERT_THRESHOLD_SECS..TICK_GAP_ERROR_THRESHOLD_SECS).contains(&mid_gap) {
            let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + mid_gap;
            let result = tracker.record_tick(1001, 0, gap_ts);
            assert!(
                matches!(result, TickGapResult::Warning { .. }),
                "gap between alert and error threshold must be Warning"
            );
        }
    }

    #[test]
    fn gap_one_below_error_threshold_is_warning() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS - 1;
        let result = tracker.record_tick(1001, 0, gap_ts);
        // If error - 1 >= alert, it should be Warning
        if TICK_GAP_ERROR_THRESHOLD_SECS > TICK_GAP_ALERT_THRESHOLD_SECS {
            assert!(matches!(result, TickGapResult::Warning { .. }));
        }
    }

    #[test]
    fn many_securities_all_tracked() {
        let mut tracker = TickGapTracker::new(100);
        let base_ts = 1_700_000_000;
        for sid in 1..=50 {
            tracker.record_tick(sid, 0, base_ts);
        }
        assert_eq!(tracker.tracked_securities(), 50);
    }

    #[test]
    fn reset_after_warnings_clears_counters() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        // Generate a warning
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ALERT_THRESHOLD_SECS;
        tracker.record_tick(1001, 0, gap_ts);
        assert_eq!(tracker.total_warnings(), 1);

        tracker.reset();
        assert_eq!(tracker.total_warnings(), 0);
        assert_eq!(tracker.total_errors(), 0);
        assert_eq!(tracker.tracked_securities(), 0);
    }

    #[test]
    fn tick_gap_result_equality() {
        assert_eq!(TickGapResult::Ok, TickGapResult::Ok);
        assert_eq!(
            TickGapResult::Warning { gap_secs: 10 },
            TickGapResult::Warning { gap_secs: 10 }
        );
        assert_eq!(
            TickGapResult::Error { gap_secs: 60 },
            TickGapResult::Error { gap_secs: 60 }
        );
        assert_ne!(TickGapResult::Ok, TickGapResult::Warning { gap_secs: 10 });
        assert_ne!(
            TickGapResult::Warning { gap_secs: 10 },
            TickGapResult::Error { gap_secs: 10 }
        );
    }

    #[test]
    fn tick_gap_result_debug() {
        let ok = format!("{:?}", TickGapResult::Ok);
        assert_eq!(ok, "Ok");
        let warn = format!("{:?}", TickGapResult::Warning { gap_secs: 15 });
        assert!(warn.contains("Warning"));
        assert!(warn.contains("15"));
    }

    // -----------------------------------------------------------------------
    // Additional coverage: warmup boundary exact count, counter saturation,
    // multiple gaps in sequence, reset mid-tracking
    // -----------------------------------------------------------------------

    #[test]
    fn warmup_exact_threshold_tick_transitions_to_active() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        // Feed exactly TICK_GAP_MIN_TICKS_BEFORE_ACTIVE ticks (tick_count goes 1..=threshold)
        for i in 0..TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }

        // The NEXT tick (threshold+1) is the first active tick
        // Feed it with a huge gap → should detect warning
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE - 1 + TICK_GAP_ALERT_THRESHOLD_SECS;
        let result = tracker.record_tick(1001, 0, gap_ts);
        assert!(
            matches!(result, TickGapResult::Warning { .. }),
            "first tick after warmup must detect gap"
        );
    }

    // -----------------------------------------------------------------------
    // Edge-triggered ERROR gap dedup (Telegram spam suppression for illiquid
    // F&O contracts that don't tick for minutes during live hours).
    // -----------------------------------------------------------------------

    #[test]
    fn error_gap_alerted_fires_once_then_suppresses_until_recovery() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        // Warmup
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }

        // First ERROR-level gap — flag was false, must fire.
        let t1 = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS;
        let r1 = tracker.record_tick(1001, 0, t1);
        assert!(matches!(r1, TickGapResult::Error { .. }));
        assert!(
            tracker.states.get(&(1001, 0)).unwrap().error_gap_alerted,
            "first ERROR tick must set the edge-trigger flag"
        );
        assert_eq!(tracker.total_errors(), 1);

        // Second ERROR-level gap on same instrument while still in gap —
        // counter still increments but NO new Telegram-routed error! call.
        // (We can't observe the log macro directly, but the flag gate proves
        // the error! path was skipped.)
        let t2 = t1 + TICK_GAP_ERROR_THRESHOLD_SECS;
        let r2 = tracker.record_tick(1001, 0, t2);
        assert!(matches!(r2, TickGapResult::Error { .. }));
        assert!(
            tracker.states.get(&(1001, 0)).unwrap().error_gap_alerted,
            "flag must stay set while instrument is still in the gap episode"
        );
        assert_eq!(
            tracker.total_errors(),
            2,
            "counter increments regardless of dedup (metric accuracy)"
        );
    }

    #[test]
    fn error_gap_flag_clears_on_recovery_tick() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        // Warmup + first ERROR gap
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        let t1 = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS;
        tracker.record_tick(1001, 0, t1);
        assert!(tracker.states.get(&(1001, 0)).unwrap().error_gap_alerted);

        // Recovery: a normal 1-second tick must CLEAR the flag so the
        // next ERROR episode fires fresh.
        let recovery = t1 + 1;
        let rr = tracker.record_tick(1001, 0, recovery);
        assert_eq!(rr, TickGapResult::Ok);
        assert!(
            !tracker.states.get(&(1001, 0)).unwrap().error_gap_alerted,
            "normal tick must clear the error-gap edge-trigger flag"
        );
    }

    #[test]
    fn error_gap_alerted_fires_again_after_recovery() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        // Warmup + first ERROR episode
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        let t1 = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS;
        tracker.record_tick(1001, 0, t1);
        // Recovery
        tracker.record_tick(1001, 0, t1 + 1);
        assert!(!tracker.states.get(&(1001, 0)).unwrap().error_gap_alerted);

        // Second ERROR episode (after recovery) — flag should re-arm.
        let t2 = t1 + 1 + TICK_GAP_ERROR_THRESHOLD_SECS;
        tracker.record_tick(1001, 0, t2);
        assert!(
            tracker.states.get(&(1001, 0)).unwrap().error_gap_alerted,
            "second gap episode must re-set the edge-trigger flag"
        );
    }

    #[test]
    fn error_gap_dedup_is_per_security() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        // Warmup two securities
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
            tracker.record_tick(1002, 0, base_ts + i);
        }

        // Both hit an ERROR-level gap independently — both must fire once.
        let t_err = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS;
        tracker.record_tick(1001, 0, t_err);
        tracker.record_tick(1002, 0, t_err);
        assert!(tracker.states.get(&(1001, 0)).unwrap().error_gap_alerted);
        assert!(tracker.states.get(&(1002, 0)).unwrap().error_gap_alerted);
        assert_eq!(tracker.total_errors(), 2);
    }

    #[test]
    fn consecutive_errors_increment_counter() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        // Warmup
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }

        let mut ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE;
        // Three consecutive error-level gaps
        for _ in 0..3 {
            ts += TICK_GAP_ERROR_THRESHOLD_SECS;
            tracker.record_tick(1001, 0, ts);
        }
        assert_eq!(tracker.total_errors(), 3);
    }

    #[test]
    fn reset_mid_active_tracking_restarts_warmup() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        // Full warmup + active tracking
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + 5 {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        assert_eq!(tracker.tracked_securities(), 1);

        // Reset
        tracker.reset();
        assert_eq!(tracker.tracked_securities(), 0);

        // After reset, warmup suppresses gaps again
        for i in 0..TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            let result = tracker.record_tick(1001, 0, base_ts + 100_000 + i * 1000);
            assert_eq!(
                result,
                TickGapResult::Ok,
                "post-reset warmup must suppress gaps"
            );
        }
    }

    #[test]
    fn same_timestamp_after_warmup_is_ok() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        // Same timestamp as last → gap_secs = 0 → Ok
        let result = tracker.record_tick(1001, 0, base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE);
        assert_eq!(result, TickGapResult::Ok);
    }

    // -----------------------------------------------------------------------
    // Stale LTP detection (M3)
    // -----------------------------------------------------------------------

    #[test]
    fn test_stale_ltp_detection() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        // Fill warmup so instruments become active
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
            tracker.record_tick(1002, 0, base_ts + i);
        }

        // Immediately after ticks, nothing should be stale
        let stale = tracker.detect_stale_instruments();
        assert_eq!(stale, 0, "no instruments should be stale right after ticks");
        assert_eq!(tracker.total_stale_alerts(), 0);
    }

    #[test]
    fn stale_ltp_warmup_instruments_skipped() {
        let mut tracker = TickGapTracker::new(10);
        // Only 1 tick — still in warmup phase
        tracker.record_tick(1001, 0, 1_700_000_000);

        // Even if wall-clock time passes, warmup instruments are not checked
        let stale = tracker.detect_stale_instruments();
        assert_eq!(stale, 0, "warmup instruments must be skipped");
    }

    #[test]
    fn stale_ltp_alert_only_once_per_episode() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }

        // Manually set wall clock to simulate staleness
        tracker.states.get_mut(&(1001, 0)).unwrap().last_wall_clock =
            Instant::now() - std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS + 1);

        let stale1 = tracker.detect_stale_instruments();
        assert_eq!(stale1, 1, "first scan should detect 1 stale instrument");
        assert_eq!(tracker.total_stale_alerts(), 1);

        // Second scan — already alerted, should NOT re-alert
        let stale2 = tracker.detect_stale_instruments();
        assert_eq!(stale2, 0, "second scan should not re-alert");
        assert_eq!(tracker.total_stale_alerts(), 1);
    }

    #[test]
    fn stale_ltp_resets_on_new_tick() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }

        // Simulate staleness
        tracker.states.get_mut(&(1001, 0)).unwrap().last_wall_clock =
            Instant::now() - std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS + 1);

        let stale = tracker.detect_stale_instruments();
        assert_eq!(stale, 1);
        assert!(tracker.states.get(&(1001, 0)).unwrap().stale_alerted);

        // New tick arrives — resets stale flag
        tracker.record_tick(1001, 0, base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + 100);
        assert!(
            !tracker.states.get(&(1001, 0)).unwrap().stale_alerted,
            "stale flag must reset on new tick"
        );

        // Subsequent scan should not find stale (wall clock just refreshed)
        let stale2 = tracker.detect_stale_instruments();
        assert_eq!(stale2, 0);
    }

    #[test]
    fn stale_ltp_multiple_instruments_independent() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
            tracker.record_tick(1002, 0, base_ts + i);
        }

        // Only 1001 goes stale
        tracker.states.get_mut(&(1001, 0)).unwrap().last_wall_clock =
            Instant::now() - std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS + 1);

        let stale = tracker.detect_stale_instruments();
        assert_eq!(stale, 1, "only 1001 should be stale");
        assert!(tracker.states.get(&(1001, 0)).unwrap().stale_alerted);
        assert!(!tracker.states.get(&(1002, 0)).unwrap().stale_alerted);
    }

    #[test]
    fn stale_ltp_reset_clears_stale_counter() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;

        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }

        tracker.states.get_mut(&(1001, 0)).unwrap().last_wall_clock =
            Instant::now() - std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS + 1);
        tracker.detect_stale_instruments();
        assert_eq!(tracker.total_stale_alerts(), 1);

        tracker.reset();
        assert_eq!(tracker.total_stale_alerts(), 0);
    }

    #[test]
    fn stale_ltp_threshold_constant_is_600_seconds() {
        assert_eq!(
            STALE_LTP_THRESHOLD_SECS, 600,
            "stale threshold must be 10 minutes"
        );
    }

    #[test]
    fn stale_ltp_counter_saturates_at_u64_max() {
        let mut tracker = TickGapTracker::new(10);
        tracker.total_stale_alerts = u64::MAX;
        let base_ts = 1_700_000_000;

        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, base_ts + i);
        }
        tracker.states.get_mut(&(1001, 0)).unwrap().last_wall_clock =
            Instant::now() - std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS + 1);

        tracker.detect_stale_instruments();
        assert_eq!(tracker.total_stale_alerts(), u64::MAX);
    }

    // ------------------------------------------------------------------
    // P8.1 — snapshot_active_window + record_reconnect_event
    // ------------------------------------------------------------------

    #[test]
    fn test_tick_gap_tracker_snapshot_active_window_empty_tracker_returns_empty() {
        let tracker = TickGapTracker::new(10);
        let snapshot = tracker.snapshot_active_window(300);
        assert!(
            snapshot.is_empty(),
            "empty tracker must produce empty active-window snapshot"
        );
    }

    #[test]
    fn test_tick_gap_tracker_snapshot_active_window_excludes_warmup_securities() {
        let mut tracker = TickGapTracker::new(10);
        // One security, still in warmup (tick_count ≤ TICK_GAP_MIN_TICKS_BEFORE_ACTIVE).
        for i in 0..TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(1001, 0, 1_700_000_000 + i);
        }
        let snapshot = tracker.snapshot_active_window(300);
        assert!(
            snapshot.is_empty(),
            "warmup-only security must not appear in active window"
        );
    }

    #[test]
    fn test_tick_gap_tracker_snapshot_active_window_includes_active_security() {
        let mut tracker = TickGapTracker::new(10);
        // Push past warmup.
        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(2002, 0, base_ts + i);
        }
        let snapshot = tracker.snapshot_active_window(300);
        assert_eq!(
            snapshot.len(),
            1,
            "active security must appear exactly once in snapshot"
        );
        assert_eq!(snapshot[0].0, 2002);
        assert_eq!(
            snapshot[0].2,
            base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE,
            "last_exchange_timestamp must match the most recent tick"
        );
    }

    #[test]
    fn test_tick_gap_tracker_snapshot_active_window_excludes_stale_security() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick(3003, 0, base_ts + i);
        }
        // Artificially age the last_wall_clock so it falls outside the window.
        tracker.states.get_mut(&(3003, 0)).unwrap().last_wall_clock =
            Instant::now() - std::time::Duration::from_secs(600);
        let snapshot = tracker.snapshot_active_window(300);
        assert!(
            snapshot.is_empty(),
            "security last seen >5 min ago must not be in 300s window"
        );
    }

    #[test]
    fn test_tick_gap_tracker_record_reconnect_event_returns_active_securities() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        // Two distinct active securities.
        for sid in [4004, 5005] {
            for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
                tracker.record_tick(sid, 0, base_ts + i);
            }
        }
        let active = tracker.record_reconnect_event("live-feed-0", 300);
        assert_eq!(
            active.len(),
            2,
            "both active securities must be returned on reconnect event"
        );
        let ids: Vec<u64> = active.iter().map(|(s, _seg, _ts)| *s).collect();
        assert!(ids.contains(&4004));
        assert!(ids.contains(&5005));
    }

    // -----------------------------------------------------------------------
    // RISK-GAP-03: detect_timestamp_backwards_jump tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_backwards_jump_first_seen_returns_firstseen() {
        let mut tracker = TickGapTracker::new(10);
        let result = tracker.detect_timestamp_backwards_jump(9001, 0, 1_700_000_000);
        assert_eq!(result, BackwardsJumpResult::FirstSeen);
    }

    #[test]
    fn test_backwards_jump_monotonic_returns_normal() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        let _ = tracker.detect_timestamp_backwards_jump(9002, 0, base_ts);
        let r1 = tracker.detect_timestamp_backwards_jump(9002, 0, base_ts + 1);
        assert_eq!(r1, BackwardsJumpResult::Normal);
        // Equal timestamp is still considered Normal (not backward).
        let r2 = tracker.detect_timestamp_backwards_jump(9002, 0, base_ts + 1);
        assert_eq!(r2, BackwardsJumpResult::Normal);
    }

    #[test]
    fn test_backwards_jump_backwards_returns_backwards_with_correct_delta() {
        let mut tracker = TickGapTracker::new(10);
        let base_ts = 1_700_000_000;
        let _ = tracker.detect_timestamp_backwards_jump(9003, 0, base_ts + 100);
        let result = tracker.detect_timestamp_backwards_jump(9003, 0, base_ts + 10);
        assert_eq!(
            result,
            BackwardsJumpResult::Backwards {
                delta_secs: 90,
                last_seen: base_ts + 100,
            }
        );
    }

    #[test]
    fn test_backwards_jump_saturating_sub_never_panics_on_zero_timestamp() {
        let mut tracker = TickGapTracker::new(10);
        // Seed with a large plausible timestamp, then send 0 — delta must saturate
        // (last - 0 = last) without panic, while far-future u32::MAX must be ignored.
        let plausible = 1_750_000_000_u32;
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(9004, 0, u32::MAX),
            BackwardsJumpResult::FirstSeen
        );
        assert_eq!(tracker.tracked_securities(), 0);
        let _ = tracker.detect_timestamp_backwards_jump(9004, 0, plausible);
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(9004, 0, u32::MAX),
            BackwardsJumpResult::Normal
        );
        let result = tracker.detect_timestamp_backwards_jump(9004, 0, 0);
        match result {
            BackwardsJumpResult::Backwards {
                delta_secs,
                last_seen,
            } => {
                assert_eq!(delta_secs, plausible);
                assert_eq!(last_seen, plausible);
            }
            other => panic!("expected Backwards, got {other:?}"),
        }
    }

    #[test]
    fn test_backwards_jump_error_level_fires_above_threshold() {
        let mut tracker = TickGapTracker::new(10);
        let errors_before = tracker.total_errors();
        let base_ts = 1_700_000_000;
        // Seed.
        let _ = tracker.detect_timestamp_backwards_jump(9005, 0, base_ts);
        // Jump backwards by the error threshold — must increment total_errors.
        let jumped_ts = base_ts.saturating_sub(TICK_GAP_ERROR_THRESHOLD_SECS);
        let result = tracker.detect_timestamp_backwards_jump(9005, 0, jumped_ts);
        match result {
            BackwardsJumpResult::Backwards { delta_secs, .. } => {
                assert!(delta_secs >= TICK_GAP_ERROR_THRESHOLD_SECS);
            }
            other => panic!("expected Backwards, got {other:?}"),
        }
        assert_eq!(
            tracker.total_errors(),
            errors_before + 1,
            "delta >= ERROR threshold must increment total_errors"
        );

        // A small backward nudge below threshold must NOT increment errors.
        let errors_after_first = tracker.total_errors();
        // Reset the security to a known ts, then jump a tiny bit backward.
        let _ = tracker.detect_timestamp_backwards_jump(9006, 0, base_ts);
        let _ = tracker.detect_timestamp_backwards_jump(9006, 0, base_ts - 1);
        assert_eq!(
            tracker.total_errors(),
            errors_after_first,
            "delta below ERROR threshold must NOT increment total_errors"
        );
    }

    proptest::proptest! {
        #[test]
        fn test_backwards_jump_delta_is_saturating_sub(a in 0u32..=1_750_000_000, b in 0u32..=1_750_000_000) {
            let mut tracker = TickGapTracker::new(2);
            // Seed with the larger value so the second call is either Normal
            // (a >= b case becomes Normal for a-then-b when b >= a) or Backwards.
            let (hi, lo) = if a >= b { (a, b) } else { (b, a) };
            let sid = 9_999_u64;
            let _ = tracker.detect_timestamp_backwards_jump(sid, 0, hi);
            let result = tracker.detect_timestamp_backwards_jump(sid, 0, lo);
            if hi == lo {
                proptest::prop_assert_eq!(result, BackwardsJumpResult::Normal);
            } else {
                let expected_delta = hi.saturating_sub(lo);
                match result {
                    BackwardsJumpResult::Backwards { delta_secs, last_seen } => {
                        proptest::prop_assert_eq!(delta_secs, expected_delta);
                        proptest::prop_assert_eq!(last_seen, hi);
                    }
                    other => proptest::prop_assert!(false, "expected Backwards, got {:?}", other),
                }
            }
        }
    }

    // ----------------------------------------------------------------
    // I4 (2026-04-21) — backlog-tick filter regression tests
    //
    // Production evidence: after a 234-min process restart, Dhan
    // replayed backlog ticks with real historical `exchange_timestamp`
    // values and multi-minute gaps between them. `record_tick` used to
    // fire ERROR on every such gap → 4,778 ERROR lines in 15 minutes
    // for 365 unique instruments. The filter in `record_tick_with_now_ist`
    // now short-circuits any tick whose wall-clock age is in the
    // `(BACKLOG_TICK_AGE_THRESHOLD_SECS, BACKLOG_TICK_AGE_MAX_SECS]`
    // band — i.e. "old enough to be a replay, young enough to be
    // real". Ticks OUTSIDE that band (live ticks < 60 s old, or
    // absurdly old test stubs > 1 day) go through the normal path.
    // ----------------------------------------------------------------

    /// A realistic "live" tick — age < BACKLOG_TICK_AGE_THRESHOLD_SECS.
    /// Must pass through to the gap detector unchanged.
    #[test]
    fn fresh_tick_is_not_filtered_as_backlog() {
        let mut tracker = TickGapTracker::new(10);
        let now: u64 = 1_776_000_000; // arbitrary "live" instant
        let base_ts = now as u32;
        // Fill warmup with fresh ticks (same-ish timestamps, live).
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick_with_now_ist(1001, 0, base_ts + i, now);
        }
        // After warmup, simulate a 2-minute (ERROR-threshold) gap with
        // BOTH old and new tick being live (tick age 0 s, gap 120 s).
        let gap_ts = base_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS;
        let result = tracker.record_tick_with_now_ist(1001, 0, gap_ts, u64::from(gap_ts));
        assert!(
            matches!(result, TickGapResult::Error { .. }),
            "fresh tick with >=120s gap must still fire ERROR (got {result:?})"
        );
        assert_eq!(tracker.total_errors(), 1);
    }

    /// Backlog replay: tick_age is in the filter band. Must return Ok
    /// and must NOT increment total_errors.
    #[test]
    fn backlog_tick_is_filtered_and_does_not_fire_error() {
        let mut tracker = TickGapTracker::new(10);
        let now: u64 = 1_776_000_000;
        let base_ts = now as u32;
        // Fill warmup using fresh ticks so gap detection is armed.
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick_with_now_ist(1001, 0, base_ts + i, now);
        }
        // Post-warmup, inject a BACKLOG tick: exchange_timestamp is
        // 600 s (10 min) old relative to now. Should be filtered.
        let backlog_age: u64 = 600;
        let backlog_ts: u32 = (now - backlog_age) as u32;
        let result = tracker.record_tick_with_now_ist(1001, 0, backlog_ts, now);
        assert_eq!(
            result,
            TickGapResult::Ok,
            "backlog tick (age={backlog_age}s) must skip gap detection entirely"
        );
        assert_eq!(
            tracker.total_errors(),
            0,
            "no ERROR alert should fire for a replayed backlog tick"
        );
    }

    /// Edge case: tick age exactly at the THRESHOLD boundary is NOT
    /// filtered (strictly greater-than comparison).
    #[test]
    fn tick_at_exactly_threshold_age_still_checks_gap() {
        let mut tracker = TickGapTracker::new(10);
        let now: u64 = 1_776_000_000;
        let boundary_age: u64 = u64::from(BACKLOG_TICK_AGE_THRESHOLD_SECS);
        let boundary_ts: u32 = (now - boundary_age) as u32;
        // Warm up BEFORE `boundary_ts` (with fresh `now_ist` during warmup)
        // so `boundary_ts` arrives as a forward gap of `ERROR + 10` seconds
        // with age == BACKLOG_TICK_AGE_THRESHOLD_SECS (NOT filtered because
        // the backlog filter uses strict `>`).
        let warmup_end = boundary_ts - TICK_GAP_ERROR_THRESHOLD_SECS - 10;
        let warmup_start = warmup_end - TICK_GAP_MIN_TICKS_BEFORE_ACTIVE;
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            let ts = warmup_start + i;
            tracker.record_tick_with_now_ist(1001, 0, ts, u64::from(ts));
        }
        // Age == THRESHOLD + 1 IS filtered (returns Ok and does not mutate state).
        let filtered_result = tracker.record_tick_with_now_ist(1001, 0, boundary_ts - 1, now);
        assert_eq!(filtered_result, TickGapResult::Ok);
        assert_eq!(tracker.total_errors(), 0);

        // Age == THRESHOLD is NOT filtered: fires the real forward ERROR gap.
        let boundary_result = tracker.record_tick_with_now_ist(1001, 0, boundary_ts, now);
        assert!(
            matches!(boundary_result, TickGapResult::Error { .. }),
            "gap from non-filtered boundary tick must fire ERROR (got {boundary_result:?})"
        );
    }

    /// Absurdly old test-stub timestamp (age > BACKLOG_TICK_AGE_MAX_SECS)
    /// falls through to normal gap detection so legacy tests keep
    /// working unchanged.
    #[test]
    fn absurdly_old_tick_falls_through_to_gap_detection() {
        let mut tracker = TickGapTracker::new(10);
        // 2023 timestamp; place `now` two full MAX windows past the
        // base so every tick in this test registers age >
        // BACKLOG_TICK_AGE_MAX_SECS (and thus bypasses the filter).
        let ancient_base: u32 = 1_700_000_000;
        let now_realistic: u64 = u64::from(ancient_base)
            .saturating_add(u64::from(BACKLOG_TICK_AGE_MAX_SECS).saturating_mul(2));
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            tracker.record_tick_with_now_ist(1001, 0, ancient_base + i, now_realistic);
        }
        let gap_ts =
            ancient_base + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS;
        let result = tracker.record_tick_with_now_ist(1001, 0, gap_ts, now_realistic);
        assert!(
            matches!(result, TickGapResult::Error { .. }),
            "absurdly-old stub timestamps must bypass the backlog filter (got {result:?})"
        );
    }

    /// Sanity: the constants wire up as documented.
    #[test]
    fn backlog_constants_are_sane() {
        const _: () = assert!(BACKLOG_TICK_AGE_THRESHOLD_SECS >= 30);
        const _: () = assert!(BACKLOG_TICK_AGE_THRESHOLD_SECS <= 300);
        const _: () = assert!(BACKLOG_TICK_AGE_MAX_SECS > BACKLOG_TICK_AGE_THRESHOLD_SECS);
        const _: () = assert!(BACKLOG_TICK_AGE_MAX_SECS <= 7 * 24 * 3600);
    }
    #[test]
    fn refused_instruments_counts_at_capacity_and_tracked_ones_are_never_evicted() {
        // The map had no cap and no eviction. This drives it past the bound and
        // asserts BOTH halves of fail-closed: new instruments are refused AND
        // already-tracked ones keep their state.
        //
        // The second half is the one that matters. Eviction would silently
        // reset a tracked instrument's gap state, so its next tick would look
        // like a first tick and its gap would go unreported — a detector that
        // quietly forgets what it was watching.
        let mut t = TickGapTracker::new(4);
        let base: u32 = 34_200; // 09:30 in seconds-of-day, the wire form
        // Fill exactly to the cap using a small stand-in bound so the test is
        // fast; the production cap is asserted separately below.
        let cap = TickGapTracker::MAX_TRACKED_INSTRUMENTS;
        for sid in 0..8_u64 {
            let _ = t.record_tick(sid, 0, base);
        }
        let tracked_before = t.states.len();
        assert_eq!(tracked_before, 8, "all 8 fit well under the cap");
        assert_eq!(t.refused_instruments(), 0, "nothing refused under the cap");
        assert!(cap >= 25_000, "cap must stay at the authorized capacity");

        // Now force the at-capacity path directly rather than inserting 25,000
        // entries: fill the map to the cap with cheap synthetic state.
        while t.states.len() < cap {
            let next = t.states.len() as u64 + 1_000_000;
            t.states.insert(
                (next, 0),
                SecurityFeedState {
                    last_exchange_timestamp: base,
                    last_backwards_check_ts: None,
                    tick_count: 1,
                    last_wall_clock: Instant::now(),
                    stale_alerted: false,
                    error_gap_alerted: false,
                },
            );
        }
        let at_cap = t.states.len();
        // A brand-new instrument must be REFUSED.
        let _ = t.record_tick(9_999_999, 0, base);
        assert_eq!(t.states.len(), at_cap, "must not grow past the cap");
        assert_eq!(t.refused_instruments(), 1, "the refusal must be counted");

        // An ALREADY-TRACKED instrument must still work — the cap refuses new
        // instruments, it does not stop tracking the ones already known.
        let before = t.states.get(&(0, 0)).map(|s| s.tick_count).unwrap_or(0);
        let _ = t.record_tick(0, 0, base + 1);
        let after = t.states.get(&(0, 0)).map(|s| s.tick_count).unwrap_or(0);
        assert!(
            after > before,
            "a tracked instrument must keep being tracked"
        );
        assert_eq!(
            t.refused_instruments(),
            1,
            "a tracked tick is not a refusal"
        );
    }
    #[test]
    fn same_id_different_segments_do_not_mask_each_others_gaps() {
        // I-P1-11, the real-world case: Dhan reused id 27 as BOTH a FINNIFTY
        // index value (IDX_I) and an NSE_EQ instrument on 2026-04-17.
        //
        // Keyed on the id alone, these two share ONE gap state. The busy one's
        // ticks keep resetting the timer, so a genuine silence on the quiet one
        // is masked and never reported — the detector silently under-reports
        // exactly what it exists to find. Keyed on the composite, they are
        // independent.
        let mut t = TickGapTracker::new(8);
        const IDX_I: u8 = 0;
        const NSE_EQ: u8 = 1;
        let base: u32 = 34_200;

        // Both instruments tick once.
        let _ = t.record_tick(27, IDX_I, base);
        let _ = t.record_tick(27, NSE_EQ, base);
        assert_eq!(
            t.states.len(),
            2,
            "same id in two segments must be TWO tracked instruments, not one"
        );

        // The equity keeps ticking; the index goes quiet.
        for i in 1..10_u32 {
            let _ = t.record_tick(27, NSE_EQ, base + i);
        }

        let idx = t.states.get(&(27, IDX_I)).expect("index still tracked");
        let eq = t.states.get(&(27, NSE_EQ)).expect("equity still tracked");
        assert_eq!(idx.tick_count, 1, "the quiet index must NOT inherit ticks");
        assert!(
            eq.tick_count > idx.tick_count,
            "the busy equity's activity must not be credited to the index"
        );
        assert_eq!(
            idx.last_exchange_timestamp, base,
            "the index's last-seen stamp must be its OWN, not the equity's — \
             this is precisely the masking a shared key produced"
        );
    }

    /// The I-P1-11 composite is the key: the same numeric id on a DIFFERENT
    /// segment is a DIFFERENT instrument, and at capacity it is refused as a
    /// newcomer rather than silently answered from the other segment's state.
    #[test]
    fn the_capacity_check_keys_on_the_composite_not_the_bare_security_id() {
        let mut tracker = TickGapTracker::new(4);
        tracker.record_tick(13, 0, 1_700_000_000);
        tracker.record_tick(13, 1, 1_700_000_000);
        assert_eq!(
            tracker.tracked_securities(),
            2,
            "(13, IDX_I) and (13, NSE_EQ) are two instruments -- keying on the              bare id would let one mask the other's silence"
        );
    }

    #[test]
    fn test_top3_gap_summary_o1_incremental_min_max_and_dedup() {
        let mut s = Top3GapSummary::default();
        assert!(s.is_empty());
        assert_eq!(s.format_worst_3(), "");

        s.record((101, 1), 40);
        s.record((102, 1), 85);
        s.record((103, 1), 55);
        s.record((104, 1), 70);
        s.record((105, 1), 30);
        // Same (SID 103, seg 1) with a worse gap updates in place without duplicate top3 entries.
        s.record((103, 1), 95);
        // Same SID 103 on a DIFFERENT segment (seg 2) is distinct under I-P1-11!
        s.record((103, 2), 90);

        assert_eq!(s.count, 7);
        assert_eq!(s.min_gap, 30);
        assert_eq!(s.max_gap, 95);
        assert_eq!(s.top3_len, 3);
        assert_eq!(s.top3, [((103, 1), 95), ((103, 2), 90), ((102, 1), 85)]);
        assert_eq!(
            s.format_worst_3(),
            "SID 103[seg=1]=95s, SID 103[seg=2]=90s, SID 102[seg=1]=85s"
        );

        s.clear();
        assert!(s.is_empty());
        assert_eq!(s.top3_len, 0);
    }

    #[test]
    fn test_error_storm_cap_coalesces_excess_stale_and_gap_errors() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};

        struct ErrorCounter(Arc<AtomicU32>);
        impl tracing::Subscriber for ErrorCounter {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, ev: &tracing::Event<'_>) {
                if *ev.metadata().level() == tracing::Level::ERROR {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }

        // 1) Stale storm: 12 newly-stale instruments => 5 individual + 1 summary = 6 error! events.
        let count = Arc::new(AtomicU32::new(0));
        tracing::subscriber::with_default(ErrorCounter(Arc::clone(&count)), || {
            let mut tracker = TickGapTracker::new(16);
            let now = Instant::now();
            for sid in 1..=12_u64 {
                tracker.states.insert(
                    (sid, 1),
                    SecurityFeedState {
                        last_exchange_timestamp: 1_700_000_000,
                        last_backwards_check_ts: None,
                        tick_count: TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + 1,
                        last_wall_clock: now,
                        stale_alerted: false,
                        error_gap_alerted: false,
                    },
                );
            }
            let future = now + std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS + 60);
            let newly_stale = tracker.detect_stale_instruments_at(future);
            assert_eq!(newly_stale, 12);
            assert_eq!(tracker.total_stale_alerts(), 12);
        });
        assert_eq!(
            count.load(Ordering::Relaxed),
            MAX_INDIVIDUAL_ERROR_LOGS + 1,
            "12 stale instruments must emit exactly 5 individual + 1 coalesced summary error!"
        );

        // 2) Gap storm: 10 instruments crossing error threshold inside one window
        // => 5 individual error! events + suppressed_error_gaps holds 5 until flush.
        let gap_count = Arc::new(AtomicU32::new(0));
        tracing::subscriber::with_default(ErrorCounter(Arc::clone(&gap_count)), || {
            let mut tracker = TickGapTracker::new(16);
            let base = 1_700_000_000_u32;
            for sid in 1..=10_u64 {
                for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
                    let _ = tracker.record_tick(sid, 1, base + i);
                }
            }
            let jump = base + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS + 10;
            for sid in 1..=10_u64 {
                let res = tracker.record_tick(sid, 1, jump + sid as u32);
                assert!(matches!(res, TickGapResult::Error { .. }));
            }
            assert_eq!(tracker.total_errors(), 10);
            assert_eq!(tracker.suppressed_error_gaps.count, 5);
            assert_eq!(gap_count.load(Ordering::Relaxed), MAX_INDIVIDUAL_ERROR_LOGS);

            // Flushing emits exactly 1 coalesced summary error!
            tracker.flush_suppressed_error_summary(Instant::now());
            assert!(tracker.suppressed_error_gaps.is_empty());
        });
        assert_eq!(
            gap_count.load(Ordering::Relaxed),
            MAX_INDIVIDUAL_ERROR_LOGS + 1
        );
    }

    #[test]
    fn test_detect_timestamp_backwards_jump_capacity_bound_and_ordering() {
        let mut tracker = TickGapTracker::new(8);
        let base: u32 = 1_700_000_000;

        // First seen, monotonic normal, and small vs error-threshold backwards jumps.
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(10, 1, base + 100),
            BackwardsJumpResult::FirstSeen
        );
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(10, 1, base + 100),
            BackwardsJumpResult::Normal
        );
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(10, 1, base + 120),
            BackwardsJumpResult::Normal
        );
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(10, 1, base + 115),
            BackwardsJumpResult::Backwards {
                delta_secs: 5,
                last_seen: base + 120,
            }
        );
        assert_eq!(tracker.total_errors(), 0);
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(
                10,
                1,
                base + 120 - TICK_GAP_ERROR_THRESHOLD_SECS
            ),
            BackwardsJumpResult::Backwards {
                delta_secs: TICK_GAP_ERROR_THRESHOLD_SECS,
                last_seen: base + 120,
            }
        );
        assert_eq!(tracker.total_errors(), 1);

        // Fill map to exact MAX_TRACKED_INSTRUMENTS capacity.
        let cap = TickGapTracker::MAX_TRACKED_INSTRUMENTS;
        let now = Instant::now();
        while tracker.states.len() < cap {
            let sid = tracker.states.len() as u64 + 1_000_000;
            tracker.states.insert(
                (sid, 1),
                SecurityFeedState {
                    last_exchange_timestamp: base,
                    last_backwards_check_ts: None,
                    tick_count: 1,
                    last_wall_clock: now,
                    stale_alerted: false,
                    error_gap_alerted: false,
                },
            );
        }
        assert_eq!(tracker.tracked_securities(), cap);
        assert_eq!(tracker.refused_instruments(), 0);

        // Unseen instrument at capacity must be refused cleanly without growing map.
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(9_999_999, 1, base + 50),
            BackwardsJumpResult::FirstSeen
        );
        assert_eq!(
            tracker.tracked_securities(),
            cap,
            "detect_timestamp_backwards_jump must not grow map past MAX_TRACKED_INSTRUMENTS"
        );
        assert_eq!(
            tracker.refused_instruments(),
            1,
            "capacity refusal in detect_timestamp_backwards_jump must be counted"
        );

        // Already-tracked instrument still detects backwards jumps at capacity.
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(10, 1, base + 110),
            BackwardsJumpResult::Backwards {
                delta_secs: 10,
                last_seen: base + 120,
            }
        );
        assert_eq!(tracker.refused_instruments(), 1);
    }

    #[test]
    fn test_record_tick_with_now_ist_filters_backlog_and_detects_live_gaps() {
        let mut tracker = TickGapTracker::new(8);
        let now_ist: u64 = 1_750_000_000;
        let live_ts: u32 = now_ist as u32;

        // Backlog tick (age inside (BACKLOG_TICK_AGE_THRESHOLD_SECS, BACKLOG_TICK_AGE_MAX_SECS])
        // is ignored before creating state.
        let backlog_ts = live_ts - BACKLOG_TICK_AGE_THRESHOLD_SECS - 30;
        assert_eq!(
            tracker.record_tick_with_now_ist(501, 1, backlog_ts, now_ist),
            TickGapResult::Ok
        );
        assert_eq!(tracker.tracked_securities(), 0);

        // Warm up with fresh live ticks, then trigger warning and error gaps.
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            assert_eq!(
                tracker.record_tick_with_now_ist(501, 1, live_ts + i, now_ist + u64::from(i)),
                TickGapResult::Ok
            );
        }
        let after_warmup = live_ts + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE;
        let warn_ts = after_warmup + TICK_GAP_ALERT_THRESHOLD_SECS;
        assert_eq!(
            tracker.record_tick_with_now_ist(501, 1, warn_ts, u64::from(warn_ts)),
            TickGapResult::Warning {
                gap_secs: TICK_GAP_ALERT_THRESHOLD_SECS
            }
        );
        let err_ts = warn_ts + TICK_GAP_ERROR_THRESHOLD_SECS;
        assert_eq!(
            tracker.record_tick_with_now_ist(501, 1, err_ts, u64::from(err_ts)),
            TickGapResult::Error {
                gap_secs: TICK_GAP_ERROR_THRESHOLD_SECS
            }
        );
    }

    #[test]
    fn test_total_warnings_counts_warning_gaps_only() {
        let mut tracker = TickGapTracker::new(8);
        let base: u32 = 1_700_000_000;
        assert_eq!(tracker.total_warnings(), 0);
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            let _ = tracker.record_tick(201, 1, base + i);
        }
        let mut ts = base + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE;
        ts += TICK_GAP_ALERT_THRESHOLD_SECS;
        assert!(matches!(
            tracker.record_tick(201, 1, ts),
            TickGapResult::Warning { .. }
        ));
        assert_eq!(tracker.total_warnings(), 1);
        // Error-level gap must not increment total_warnings.
        ts += TICK_GAP_ERROR_THRESHOLD_SECS;
        assert!(matches!(
            tracker.record_tick(201, 1, ts),
            TickGapResult::Error { .. }
        ));
        assert_eq!(tracker.total_warnings(), 1);
    }

    #[test]
    fn test_total_errors_counts_error_gaps_and_large_backwards_jumps() {
        let mut tracker = TickGapTracker::new(8);
        let base: u32 = 1_700_000_000;
        assert_eq!(tracker.total_errors(), 0);
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            let _ = tracker.record_tick(202, 1, base + i);
        }
        let ts = base + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS;
        assert!(matches!(
            tracker.record_tick(202, 1, ts),
            TickGapResult::Error { .. }
        ));
        assert_eq!(tracker.total_errors(), 1);

        // Large backwards jump also increments total_errors.
        let res =
            tracker.detect_timestamp_backwards_jump(202, 1, ts - TICK_GAP_ERROR_THRESHOLD_SECS);
        assert!(matches!(res, BackwardsJumpResult::Backwards { .. }));
        assert_eq!(tracker.total_errors(), 2);
    }

    #[test]
    fn test_tracked_securities_counts_distinct_composite_keys() {
        let mut tracker = TickGapTracker::new(8);
        assert_eq!(tracker.tracked_securities(), 0);
        let base: u32 = 1_700_000_000;
        let _ = tracker.record_tick(27, 0, base);
        assert_eq!(tracker.tracked_securities(), 1);
        // Same security_id on a different segment is a distinct tracked instrument.
        let _ = tracker.record_tick(27, 1, base);
        assert_eq!(tracker.tracked_securities(), 2);
        // Repeat tick on existing composite key does not double-count.
        let _ = tracker.record_tick(27, 1, base + 1);
        assert_eq!(tracker.tracked_securities(), 2);
    }

    #[test]
    fn test_total_stale_alerts_and_detect_stale_instruments_at_episode_lifecycle() {
        let mut tracker = TickGapTracker::new(8);
        assert_eq!(tracker.total_stale_alerts(), 0);
        let now = Instant::now();
        // Warmup-only instrument (tick_count <= MIN) must never alert as stale.
        tracker.states.insert(
            (301, 1),
            SecurityFeedState {
                last_exchange_timestamp: 1_700_000_000,
                last_backwards_check_ts: None,
                tick_count: TICK_GAP_MIN_TICKS_BEFORE_ACTIVE,
                last_wall_clock: now,
                stale_alerted: false,
                error_gap_alerted: false,
            },
        );
        // Active instrument past warmup.
        tracker.states.insert(
            (302, 1),
            SecurityFeedState {
                last_exchange_timestamp: 1_700_000_000,
                last_backwards_check_ts: None,
                tick_count: TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + 1,
                last_wall_clock: now,
                stale_alerted: false,
                error_gap_alerted: false,
            },
        );
        // Below threshold: zero alerts.
        let before_threshold = now + std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS - 1);
        assert_eq!(tracker.detect_stale_instruments_at(before_threshold), 0);
        assert_eq!(tracker.total_stale_alerts(), 0);

        // At threshold: exactly 1 newly stale (302 only), and a repeat scan does not double-alert.
        let at_threshold = now + std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS);
        assert_eq!(tracker.detect_stale_instruments_at(at_threshold), 1);
        assert_eq!(tracker.total_stale_alerts(), 1);
        assert_eq!(tracker.detect_stale_instruments_at(at_threshold), 0);
        assert_eq!(tracker.total_stale_alerts(), 1);

        // Fresh tick resets stale_alerted so a later staleness episode fires again.
        let _ = tracker.record_tick(302, 1, 1_700_000_010);
        let next_stale =
            Instant::now() + std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS + 5);
        assert_eq!(tracker.detect_stale_instruments_at(next_stale), 1);
        assert_eq!(tracker.total_stale_alerts(), 2);
    }

    #[test]
    fn test_detect_stale_instruments_at_returns_zero_on_empty_tracker() {
        let mut tracker = TickGapTracker::new(4);
        assert_eq!(tracker.detect_stale_instruments_at(Instant::now()), 0);
        assert_eq!(tracker.total_stale_alerts(), 0);
    }

    #[test]
    fn test_wave32_backwards_and_stale_ticks_stay_monotonic_preserve_alert_and_reset_refused() {
        let mut tracker = TickGapTracker::new(8);
        let base: u32 = 1_750_000_000;
        let now_ist: u64 = u64::from(base) + 1_000;

        // Warmup with interleaved detect_timestamp_backwards_jump -> record_tick.
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            let ts = base + i;
            let _ = tracker.detect_timestamp_backwards_jump(777, 1, ts);
            assert_eq!(
                tracker.record_tick_with_now_ist(777, 1, ts, u64::from(ts)),
                TickGapResult::Ok
            );
        }

        // Real forward ERROR gap: calling detect_timestamp_backwards_jump FIRST
        // must NOT advance last_exchange_timestamp or blind record_tick!
        let gap_ts = base + TICK_GAP_MIN_TICKS_BEFORE_ACTIVE + TICK_GAP_ERROR_THRESHOLD_SECS + 5;
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(777, 1, gap_ts),
            BackwardsJumpResult::Normal
        );
        assert_eq!(
            tracker.record_tick_with_now_ist(777, 1, gap_ts, u64::from(gap_ts)),
            TickGapResult::Error {
                gap_secs: TICK_GAP_ERROR_THRESHOLD_SECS + 5
            }
        );
        assert!(tracker.states.get(&(777, 1)).unwrap().error_gap_alerted);

        // Backwards snapshot (< prev_ts) and repeat snapshot (== prev_ts):
        // must keep last_exchange_timestamp monotonic and NOT clear error_gap_alerted.
        assert_eq!(
            tracker.record_tick_with_now_ist(777, 1, gap_ts - 50, u64::from(gap_ts)),
            TickGapResult::Ok
        );
        assert_eq!(
            tracker
                .states
                .get(&(777, 1))
                .unwrap()
                .last_exchange_timestamp,
            gap_ts
        );
        assert!(tracker.states.get(&(777, 1)).unwrap().error_gap_alerted);

        assert_eq!(
            tracker.record_tick_with_now_ist(777, 1, gap_ts, u64::from(gap_ts)),
            TickGapResult::Ok
        );
        assert!(tracker.states.get(&(777, 1)).unwrap().error_gap_alerted);

        // Next forward tick (+1s) must NOT synthesize a false 51s gap, and DOES clear alert.
        assert_eq!(
            tracker.record_tick_with_now_ist(777, 1, gap_ts + 1, u64::from(gap_ts + 1)),
            TickGapResult::Ok
        );
        assert!(!tracker.states.get(&(777, 1)).unwrap().error_gap_alerted);
        assert_eq!(
            tracker
                .states
                .get(&(777, 1))
                .unwrap()
                .last_exchange_timestamp,
            gap_ts + 1
        );

        // reset() must also zero refused_instruments and active_stale_instruments.
        tracker.refused_instruments = 42;
        assert_eq!(tracker.refused_instruments(), 42);
        let _ = now_ist;
        tracker.reset();
        assert_eq!(tracker.refused_instruments(), 0);
        assert_eq!(tracker.active_stale_instruments(), 0);
        assert_eq!(tracker.tracked_securities(), 0);
    }

    #[test]
    fn test_active_stale_instruments_boundary_recovery_drop_and_reset() {
        let mut tracker = TickGapTracker::new(16);
        assert_eq!(tracker.active_stale_instruments(), 0);

        let base_ts = 1_750_000_000_u32;
        // Warm up 3 instruments past TICK_GAP_MIN_TICKS_BEFORE_ACTIVE.
        for sid in [101_u64, 102, 103] {
            for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
                let ts = base_ts + i;
                let _ = tracker.record_tick_with_now_ist(sid, 0, ts, u64::from(ts));
            }
        }
        let stale_t1 =
            Instant::now() + std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS + 10);
        // Batch 1: 3 instruments go stale -> active_stale = 3.
        assert_eq!(tracker.detect_stale_instruments_at(stale_t1), 3);
        assert_eq!(tracker.active_stale_instruments(), 3);

        // Warm up a 4th instrument AFTER stale_t1-based wait; simulate it also going stale later.
        for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
            let ts = base_ts + 100 + i;
            let _ = tracker.record_tick_with_now_ist(104, 0, ts, u64::from(ts));
        }
        let stale_t2 =
            Instant::now() + std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS + 30);
        // Batch 2: only 1 newly stale (104), while 101/102/103 remain stale -> active_stale = 4!
        assert_eq!(tracker.detect_stale_instruments_at(stale_t2), 1);
        assert_eq!(
            tracker.active_stale_instruments(),
            4,
            "active stale count must reflect total stale instruments (4), not newly_stale delta (1)"
        );

        // Recovery on 101 and 102 drops active_stale from 4 -> 3 -> 2 immediately.
        let rec_ts = base_ts + 200;
        let _ = tracker.record_tick_with_now_ist(101, 0, rec_ts, u64::from(rec_ts));
        assert_eq!(tracker.active_stale_instruments(), 3);
        let _ = tracker.record_tick_with_now_ist(102, 0, rec_ts, u64::from(rec_ts));
        assert_eq!(tracker.active_stale_instruments(), 2);

        // Dropping stale SID 103 via reset_for_securities decrements active_stale to 1.
        tracker.reset_for_securities(&[103]);
        assert_eq!(tracker.active_stale_instruments(), 1);

        // Recovery on final stale SID 104 drops active_stale all the way to 0.
        let _ = tracker.record_tick_with_now_ist(104, 0, rec_ts, u64::from(rec_ts));
        assert_eq!(tracker.active_stale_instruments(), 0);
        assert_eq!(tracker.detect_stale_instruments_at(Instant::now()), 0);
        assert_eq!(tracker.active_stale_instruments(), 0);

        // Re-stale then reset() must zero active_stale_instruments.
        let stale_t3 =
            Instant::now() + std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS + 60);
        assert_eq!(tracker.detect_stale_instruments_at(stale_t3), 3);
        assert_eq!(tracker.active_stale_instruments(), 3);
        tracker.reset();
        assert_eq!(tracker.active_stale_instruments(), 0);
    }

    #[test]
    fn test_detect_timestamp_backwards_jump_with_now_ist_rejects_future_and_caps_storm() {
        let mut tracker = TickGapTracker::new(8);
        let now_ist: u64 = 1_750_000_000;
        let base: u32 = now_ist as u32;

        // Untracked instrument with far-future timestamp (> now + 300s) is rejected without tracking.
        assert_eq!(
            tracker.detect_timestamp_backwards_jump_with_now_ist(888, 2, base + 600, now_ist),
            BackwardsJumpResult::FirstSeen
        );
        assert_eq!(tracker.tracked_securities(), 0);

        // Seed at plausible `base`, then send far-future frame: must not poison last_backwards_check_ts.
        assert_eq!(
            tracker.detect_timestamp_backwards_jump_with_now_ist(888, 2, base, now_ist),
            BackwardsJumpResult::FirstSeen
        );
        assert_eq!(
            tracker.detect_timestamp_backwards_jump_with_now_ist(888, 2, base + 3_600, now_ist),
            BackwardsJumpResult::Normal
        );
        assert_eq!(
            tracker.detect_timestamp_backwards_jump_with_now_ist(888, 2, base + 5, now_ist + 5),
            BackwardsJumpResult::Normal
        );
        assert_eq!(
            tracker.detect_timestamp_backwards_jump_with_now_ist(888, 2, base - 200, now_ist + 6),
            BackwardsJumpResult::Backwards {
                delta_secs: 205,
                last_seen: base + 5,
            }
        );
    }

    #[test]
    fn test_record_tick_flushes_suppressed_backwards_summary_after_window_rollover() {
        let mut tracker = TickGapTracker::new(16);
        let now_ist: u64 = 1_750_000_000;
        let base: u32 = now_ist as u32;

        // Seed and exceed MAX_INDIVIDUAL_ERROR_LOGS backwards jumps so suppressed summary populates.
        let _ = tracker.detect_timestamp_backwards_jump_with_now_ist(901, 2, base, now_ist);
        for i in 0..(MAX_INDIVIDUAL_ERROR_LOGS + 3) {
            let _ = tracker.detect_timestamp_backwards_jump_with_now_ist(
                901,
                2,
                base - TICK_GAP_ERROR_THRESHOLD_SECS - 10 - i,
                now_ist + u64::from(i),
            );
        }
        assert!(!tracker.suppressed_backwards_errors.is_empty());
        assert_eq!(
            tracker.backwards_error_logs_in_window,
            MAX_INDIVIDUAL_ERROR_LOGS
        );

        // Age the backwards error window past LOG_SUMMARY_INTERVAL_SECS and deliver a normal forward tick.
        tracker.backwards_error_window_start =
            Instant::now() - std::time::Duration::from_secs(LOG_SUMMARY_INTERVAL_SECS + 1);
        let _ = tracker.record_tick_with_now_ist(901, 2, base + 1, now_ist + 1);

        assert!(
            tracker.suppressed_backwards_errors.is_empty(),
            "normal forward tick after window expiry must flush suppressed backwards summary"
        );
        assert_eq!(tracker.backwards_error_logs_in_window, 0);
    }

    #[test]
    fn test_wave49_reset_for_securities_large_drop_set_hashset_eviction_and_stale_count() {
        let mut tracker = TickGapTracker::new(64);
        let base_ts = 1_750_000_000_u32;

        // Warm up 24 instruments past TICK_GAP_MIN_TICKS_BEFORE_ACTIVE; give SID 1..=2
        // entries in TWO segments (0 and 2) to verify cross-segment removal and stale accounting.
        for sid in 1_u64..=24 {
            for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
                let ts = base_ts + i;
                let _ = tracker.record_tick_with_now_ist(sid, 0, ts, u64::from(ts));
            }
            if sid <= 2 {
                for i in 0..=TICK_GAP_MIN_TICKS_BEFORE_ACTIVE {
                    let ts = base_ts + i;
                    let _ = tracker.record_tick_with_now_ist(sid, 2, ts, u64::from(ts));
                }
            }
        }
        assert_eq!(tracker.tracked_securities(), 26);

        // Mark all 26 entries stale.
        let stale_at =
            Instant::now() + std::time::Duration::from_secs(STALE_LTP_THRESHOLD_SECS + 10);
        assert_eq!(tracker.detect_stale_instruments_at(stale_at), 26);
        assert_eq!(tracker.active_stale_instruments(), 26);

        // Also add 2 fresh (non-stale) entries: SID 25 (dropped) and SID 26 (kept).
        let _ = tracker.record_tick_with_now_ist(25, 0, base_ts + 50, u64::from(base_ts + 50));
        let _ = tracker.record_tick_with_now_ist(26, 0, base_ts + 50, u64::from(base_ts + 50));
        assert_eq!(tracker.tracked_securities(), 28);

        // Empty slice is a no-op.
        tracker.reset_for_securities(&[]);
        assert_eq!(tracker.tracked_securities(), 28);
        assert_eq!(tracker.active_stale_instruments(), 26);

        // Drop 20 SIDs (1..=19 plus non-stale 25) -> len == 20 > 16 enters HashSet branch (L661-672).
        // Evicts 19 stale seg-0 entries + 2 stale seg-2 entries (SID 1,2) = 21 stale + 1 fresh = 22 entries.
        let mut drop_ids: Vec<u64> = (1_u64..=19).collect();
        drop_ids.push(25);
        assert!(drop_ids.len() > 16);
        tracker.reset_for_securities(&drop_ids);

        // Surviving entries: stale SIDs 20..=24 (5 entries) + fresh SID 26 (1 entry) = 6 entries.
        assert_eq!(tracker.tracked_securities(), 6);
        assert_eq!(
            tracker.active_stale_instruments(),
            5,
            "large HashSet eviction must decrement active_stale_instruments by all 21 evicted stale entries"
        );
        for sid in 1_u64..=19 {
            assert!(!tracker.states.contains_key(&(sid, 0)));
            assert!(!tracker.states.contains_key(&(sid, 2)));
        }
        assert!(!tracker.states.contains_key(&(25, 0)));
        for sid in 20_u64..=24 {
            assert!(tracker.states.contains_key(&(sid, 0)));
        }
        assert!(tracker.states.contains_key(&(26, 0)));
    }
}
