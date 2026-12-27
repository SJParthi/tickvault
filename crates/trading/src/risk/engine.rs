//! Risk engine — enforces max daily loss, position limits, and auto-halt.
//!
//! # Performance
//! - O(1) per pre-trade check: HashMap lookup + arithmetic comparison
//! - No allocation on the check path (all state is pre-allocated)
//!
//! # Thread Safety
//! Single-threaded access assumed (owned by the trading pipeline task).
//! For multi-threaded access, wrap in `Arc<Mutex<RiskEngine>>`.

use std::collections::{HashMap, HashSet};

use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tracing::{error, info, instrument, warn};

use super::types::{PositionInfo, RiskBreach, RiskCheck};
use crate::charges::ledger::ChargeLedger;

mod net_pnl;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Initial capacity for the positions HashMap.
const POSITIONS_INITIAL_CAPACITY: usize = 512;

/// Composite position key per I-P1-11 — `security_id` ALONE IS NOT UNIQUE.
///
/// Dhan reuses one numeric `security_id` across segments (the live 2026-04-17
/// FINNIFTY `id=27` IDX_I / NSE_EQ collision), and Groww's CASH and FNO
/// `exchange_token` spaces overlap numerically. Keying position or mark-price
/// state on the bare id lets two DIFFERENT instruments share one row, which
/// nets their lots and cross-prices their P&L.
///
/// See `.claude/rules/project/security-id-uniqueness.md`.
type PositionKey = (u64, ExchangeSegment);

/// Segment assumed by the LEGACY, segment-less method overloads.
///
/// # This constant is a MIGRATION SHIM, not a fix
///
/// Every caller that reaches the engine through a segment-less method lands
/// in this ONE bucket, so those callers get exactly the pre-refactor
/// (colliding) behaviour. The collision is only actually eliminated for
/// callers that pass a real `ExchangeSegment` via the `*_in_segment` methods.
///
/// `IdxI` is chosen because it is the segment of the current live universe
/// (`LOCKED_UNIVERSE` is 4 `IDX_I` SIDs), so the shim is behaviour-preserving
/// for today's runtime rather than silently re-bucketing it.
const LEGACY_DEFAULT_SEGMENT: ExchangeSegment = ExchangeSegment::IdxI;

/// Counter for marks refused as non-finite or non-positive.
///
/// Labelled by `reason` (`nan` / `infinite` / `non_positive`) because the
/// three have different causes: NaN is a decode or vendor fault, infinite is
/// almost always an arithmetic overflow upstream, and non-positive is a
/// sentinel leaking out of a path that should have filtered it. The EMF
/// processor folds labels to `{host}` by summing, so one selector entry
/// alarms on "the risk engine is refusing marks" while the label survives in
/// the log line, which is where triage reads it.
pub const MARK_REJECTED_COUNTER: &str = "tv_risk_mark_rejected_total";

// ---------------------------------------------------------------------------
// RiskEngine
// ---------------------------------------------------------------------------

/// Stateful risk manager tracking daily P&L and positions.
///
/// Enforces:
/// 1. **Max daily loss**: realized + unrealized P&L vs configured threshold
/// 2. **Position size limits**: per-instrument lot count vs configured max
/// 3. **Auto-halt**: once any breach occurs, all subsequent orders are rejected
pub struct RiskEngine {
    /// Maximum daily loss as a fraction (e.g., 0.02 for 2%).
    max_daily_loss_fraction: f64,
    /// Maximum position size in lots for any single instrument.
    max_position_lots: u32,
    /// Trading capital for daily loss calculation (in rupees).
    capital: f64,
    /// Per-instrument positions keyed by the COMPOSITE `(security_id,
    /// exchange_segment)` per I-P1-11 — never by `security_id` alone.
    positions: HashMap<PositionKey, PositionInfo>,
    /// Latest market prices keyed by the same composite key (for unrealized
    /// P&L). Keying marks on the bare id priced one leg with another leg's
    /// market price and fabricated the P&L the daily-loss halt reads.
    market_prices: HashMap<PositionKey, f64>,
    /// The subset of [`Self::positions`] whose `net_lots != 0` — an INDEX,
    /// never a second source of truth.
    ///
    /// `positions` is append-only within a trading day: `record_fill_in_segment`
    /// inserts via `entry().or_default()` and nothing removes until
    /// `reset_daily`. A closed round trip therefore leaves a FLAT row behind
    /// forever, and `total_unrealized_pnl` walked every one of them —
    /// `continue`-ing on the flat ones, but paying the iteration. That walk is
    /// on the ORDER DECISION PATH (`check_order` → `daily_loss_state` →
    /// here, on EVERY order), so its cost grew with instruments TRADED today
    /// rather than instruments OPEN now. The function's own doc called it a
    /// cold path; it is not one.
    ///
    /// Flat rows are deliberately NOT deleted. They carry `realized_pnl`, which
    /// `position_for` exposes, and `position_security_ids` documents itself as
    /// returning them "including flat rows" for the order runtime's reconcile
    /// invariant. Removing them would be a silent behaviour change in two
    /// consumers to buy a bound this index already provides. Space stays
    /// bounded by instruments traded per day, i.e. by the 7,000/day order
    /// GCRA — caller convention, stated plainly rather than claimed as a cap.
    non_flat: HashSet<PositionKey>,
    /// Net lots summed across EVERY segment for a numeric `security_id` —
    /// the bare-id view of `positions`.
    ///
    /// # Why this index exists (I-P1-11, 2026-08-29)
    /// `positions` is keyed on the composite `(security_id, segment)`, which
    /// is correct: two instruments sharing a numeric id in different segments
    /// are different instruments and must not net. But the order runtime's
    /// local reconcile compares the risk engine against two inputs that are
    /// structurally BARE-SID and cannot be made composite:
    ///   * `BookState.mirror`, a per-sid fold of `FillEvent`s, and
    ///   * a per-sid fold of `ManagedOrder.traded_qty` — and `ManagedOrder`
    ///     has NO segment field at all.
    /// Summing here is therefore not a shortcut; it is the only comparison
    /// that is apples-to-apples against those two. Per-leg risk decisions
    /// (position limits, avg entry, realized/unrealized P&L) keep using the
    /// composite row and are unaffected.
    ///
    /// Maintained at the SAME two sites as `non_flat` — the single `net_lots`
    /// mutation in `record_fill_in_segment` and `reset_daily` — so the three
    /// structures cannot drift apart. Keys are created in lockstep with
    /// `positions`, flat rows included (the reconcile's union needs them), so
    /// it is bounded transitively by `MAX_TRACKED_POSITIONS`.
    by_sid: HashMap<u64, i64>,
    /// The unrealized P&L each open, marked position contributes to
    /// [`Self::unrealized_total`] right now (audit PR18, 2026-10-11).
    ///
    /// Holds a key only while its contribution is a finite, non-zero number,
    /// so its key set is a subset of `non_flat` and is bounded by it.
    /// Rewritten by [`Self::refresh_unrealized`] at the only two places an
    /// input to `PositionInfo::unrealized_at` changes: a fill (the row) and a
    /// mark (the price). `reset_daily` clears it.
    unrealized_by_key: HashMap<PositionKey, f64>,
    /// Running sum of `unrealized_by_key`, so the daily-loss check reads the
    /// unrealized P&L in O(1) instead of walking every open position on every
    /// order (audit PR18). See [`Self::total_unrealized_pnl`] for the
    /// rounding bound.
    unrealized_total: f64,
    /// Sum of all realized P&L from closed trades today.
    total_realized_pnl: f64,
    /// Whether trading is halted due to a risk breach.
    /// Marks refused as non-finite or non-positive this session. Drives the
    /// power-of-two log throttle, so a NaN storm reports at 1, 2, 4, 8 ...
    /// rather than once per tick.
    marks_rejected: u64,
    /// Edge latch for the mark-capacity refusal below: the map only grows and
    /// is only emptied by `reset_daily`, so once full it stays full. One line
    /// per day, not one per refused mark (audit Rule 4: edge-triggered).
    mark_capacity_reported: bool,
    halted: bool,
    /// The breach that caused the halt (if any).
    halt_reason: Option<RiskBreach>,
    /// Set while a failed safety-file write holds the halt
    /// ([`Self::halt_safety_state_write_failed`]); it keeps the halt that was
    /// there before, or that came during it, so recovery restores that one.
    write_failure_halt: Option<WriteFailureHalt>,
    /// Why orders that ADD risk are refused right now, set by the order
    /// runtime ([`Self::set_entry_block`]). Never a halt and never saved: an
    /// order that shrinks a position still passes.
    entry_block: Option<RiskBreach>,
    /// Total orders checked since startup.
    total_checks: u64,
    /// Total orders rejected by risk checks.
    total_rejections: u64,
    /// Alert callback for immediate Telegram alerts on risk breaches.
    /// Implemented by the app crate to bridge to `NotificationService`.
    // O(1) EXEMPT: cold path — risk halt fires at most once per day, not per-tick
    alert_sink: Option<Box<dyn RiskAlertSink>>,
    /// Monotonic revision bumped on fills, halts, halt clears, resets, and
    /// restores so callers detect persistence-worthy mutations in O(1) without
    /// touching `check_order` or `update_market_price`.
    state_revision: u64,
    /// Charges of today's paper fills (feature item 31). `None` = charges
    /// off, and every path is then unchanged. See `engine/net_pnl.rs`.
    charges: Option<ChargeLedger>,
}

/// The breach held underneath a halt caused by a failed safety-file write.
#[derive(Debug, Clone, Copy)]
struct WriteFailureHalt {
    prior: Option<RiskBreach>,
}

/// Callback trait for Risk Engine → Telegram alerts.
/// Decouples the trading crate from the core notification crate.
pub trait RiskAlertSink: Send + Sync {
    /// Fires a risk halt alert. Best-effort — never blocks.
    // TEST-EXEMPT: trait method implemented by app crate, tested via integration tests
    fn fire_risk_halt(&self, reason: &'static str);
}

impl RiskEngine {
    /// Hard ceiling on distinct `(security_id, exchange_segment)` positions.
    ///
    /// # Why this exists (added 2026-08-22)
    ///
    /// `positions`, `market_prices` and `non_flat` had no cap. Their only
    /// bound was caller convention -- `reset_daily()` clears them, and the box
    /// stops at 17:30 each weekday. That is a deploy schedule, not a property
    /// of the code, and this engine is LIVE today in paper mode. The workspace
    /// audit named it the last unbounded per-entity growth on a reachable
    /// path.
    ///
    /// # Why the response is a HALT, not a refusal
    ///
    /// The obvious move is the `day_ohlc_tracker` shape: refuse the new entry,
    /// count it, log loudly. **That shape is wrong here, and dangerously so.**
    /// Refusing to record a fill does not stop us from HOLDING the position --
    /// it only stops the risk engine from KNOWING about it. Every downstream
    /// check would then be evaluated against a book that is missing a leg:
    /// the position-size limit would under-count, and the daily-loss halt
    /// would under-measure the loss. A silent gap in the risk engine's own
    /// picture of the book is strictly worse than memory growth.
    ///
    /// So the fill is ALWAYS recorded, and reaching the ceiling triggers the
    /// same auto-halt a daily-loss breach does. That is what actually bounds
    /// the map: a halt blocks every new order, so no further instrument can be
    /// opened. Growth past the ceiling is limited to fills for orders already
    /// in flight when the halt fired -- itself bounded by the 7,000/day order
    /// rate limiter, and in practice single digits.
    ///
    /// The honest statement of the bound is therefore
    /// `MAX_TRACKED_POSITIONS + in-flight orders`, not `MAX_TRACKED_POSITIONS`.
    /// It is a real bound with a named residual, which is what the previous
    /// state -- no bound at all -- did not have.
    ///
    /// Set to the same 25,000 used by the aggregator, the indicator engine and
    /// both gap trackers, so the bounds agree rather than each inventing a
    /// number.
    pub const MAX_TRACKED_POSITIONS: usize = 25_000;

    /// Upper plausibility ceiling for a single instrument's mark-to-market price
    /// (₹10 crore per unit — matching `MAX_PLAUSIBLE_LTP`). Any larger finite
    /// value (e.g. a corrupt `1e25` wire float) is rejected before it can
    /// saturate `unrealized_total` and erase real losses (CRIT-02).
    pub const MAX_PLAUSIBLE_MARK_PRICE: f64 = 100_000_000.0;

    /// Creates a new risk engine with the given configuration.
    ///
    /// # Arguments
    /// * `max_daily_loss_percent` — maximum daily loss as percentage (e.g., 2.0 for 2%)
    /// * `max_position_lots` — maximum lots for any single instrument
    /// * `capital` — trading capital in rupees (for daily loss threshold calculation)
    pub fn new(max_daily_loss_percent: f64, max_position_lots: u32, capital: f64) -> Self {
        let safe_pct = if max_daily_loss_percent.is_finite() && max_daily_loss_percent >= 0.0 {
            max_daily_loss_percent
        } else {
            0.0
        };
        let safe_capital = if capital.is_finite() && capital >= 0.0 {
            capital
        } else {
            0.0
        };
        let max_daily_loss_fraction = safe_pct / 100.0;
        let max_loss = safe_capital * max_daily_loss_fraction;
        let invalid_loss_limit = !max_loss.is_finite();
        if invalid_loss_limit {
            error!(
                code = ErrorCode::RiskGapPreTrade.code_str(),
                capital = safe_capital,
                max_daily_loss_percent = safe_pct,
                "RISK-GAP-01: max daily loss threshold overflowed to non-finite — \
                 starting HALTED (fail-closed)"
            );
        }
        Self {
            max_daily_loss_fraction,
            max_position_lots,
            capital: safe_capital,
            positions: HashMap::with_capacity(POSITIONS_INITIAL_CAPACITY),
            market_prices: HashMap::with_capacity(POSITIONS_INITIAL_CAPACITY),
            non_flat: HashSet::with_capacity(POSITIONS_INITIAL_CAPACITY),
            by_sid: HashMap::with_capacity(POSITIONS_INITIAL_CAPACITY),
            unrealized_by_key: HashMap::with_capacity(POSITIONS_INITIAL_CAPACITY),
            unrealized_total: 0.0,
            marks_rejected: 0,
            mark_capacity_reported: false,
            total_realized_pnl: 0.0,
            halted: invalid_loss_limit,
            halt_reason: if invalid_loss_limit {
                Some(RiskBreach::MaxDailyLossExceeded)
            } else {
                None
            },
            write_failure_halt: None,
            entry_block: None,
            total_checks: 0,
            total_rejections: 0,
            alert_sink: None,
            state_revision: 0,
            charges: None,
        }
    }

    /// Sets the alert sink for immediate Telegram alerts on risk breaches.
    // TEST-EXEMPT: setter wired at boot, tested indirectly by risk engine integration tests | O(1) EXEMPT: cold path — called once at boot, not per-tick
    pub fn set_alert_sink(&mut self, sink: Box<dyn RiskAlertSink>) {
        // O(1) EXEMPT: cold path
        // O(1) EXEMPT: cold path
        self.alert_sink = Some(sink);
    }

    /// Pre-trade risk check. Returns `Approved` or `Rejected` with reason.
    ///
    /// LEGACY segment-less overload — assumes [`LEGACY_DEFAULT_SEGMENT`].
    ///
    /// # I-P1-11 warning
    /// Two instruments sharing a numeric `security_id` in DIFFERENT segments
    /// collapse into one position row on this path, so their lots NET and the
    /// limit check can approve an order that actually breaches
    /// `max_position_lots`. Prefer [`Self::check_order_in_segment`].
    ///
    /// # Performance
    /// O(1) — HashMap lookup + arithmetic comparison.
    pub fn check_order(&mut self, security_id: u64, order_lots: i32) -> RiskCheck {
        self.check_order_in_segment(security_id, LEGACY_DEFAULT_SEGMENT, order_lots)
    }

    /// Pre-trade risk check, disambiguated by `(security_id, segment)`.
    ///
    /// # Arguments
    /// * `security_id` — instrument to trade
    /// * `segment` — the instrument's exchange segment (I-P1-11)
    /// * `order_lots` — number of lots in this order (positive = buy, negative = sell)
    ///
    /// # Performance
    /// O(1) — HashMap lookup + arithmetic comparison.
    #[instrument(skip_all, fields(security_id))]
    pub fn check_order_in_segment(
        &mut self,
        security_id: u64,
        segment: ExchangeSegment,
        order_lots: i32,
    ) -> RiskCheck {
        self.total_checks = self.total_checks.saturating_add(1);

        // Auto-halt: reject all orders once halted
        if self.halted {
            // Keep the P&L gauges moving: what is still held can keep losing.
            let _published = self.daily_loss_state();
            self.total_rejections = self.total_rejections.saturating_add(1);
            return RiskCheck::Rejected {
                breach: self.halt_reason.unwrap_or(RiskBreach::ManualHalt),
                reason: "trading halted due to risk breach".to_string(), // O(1) EXEMPT: halt path, not normal execution
            };
        }

        // Check 1: Daily loss threshold
        let (total_pnl, max_loss) = self.daily_loss_state();

        // FAIL CLOSED ON A POISONED BOOK — the same arm `evaluate_daily_loss_halt`
        // has carried since 2026-07-14, which this path did not.
        //
        // 2026-08-20. Both functions read the identical `(total_pnl, max_loss)`
        // from the identical `daily_loss_state()` helper and then ask the
        // identical question. Only one of them handled NaN. `NaN < 0.0` is
        // false and `NaN >= max_loss` is false, so a poisoned accumulator read
        // as "no loss" and the order was APPROVED — on the one path where the
        // consequence is a live order rather than a missed halt.
        //
        // The two arms were written to never drift, and this is the drift.
        // Defense-in-depth, not an exploitable hole today: `record_fill_in_segment`
        // rejects non-finite fill prices, `unrealized_at` returns 0.0 on a
        // non-finite mark, and `total_unrealized_pnl` only accumulates finite
        // values — so no live path is known to reach here with NaN. That is
        // exactly why it must be kept: a guard whose siblings make it
        // unreachable is free, and the day one of those guards is relaxed is
        // the day this one is the only thing left.
        if !total_pnl.is_finite() || !max_loss.is_finite() {
            error!(
                code = ErrorCode::RiskGapPreTrade.code_str(),
                total_pnl,
                max_loss,
                "RISK-GAP-01: total P&L or max daily loss threshold is NON-FINITE at the \
                 pre-trade gate — REFUSING the order and halting; a poisoned book must never trade"
            );
            self.trigger_halt(RiskBreach::MaxDailyLossExceeded);
            self.total_rejections = self.total_rejections.saturating_add(1);
            return RiskCheck::Rejected {
                breach: RiskBreach::MaxDailyLossExceeded,
                // O(1) EXEMPT: error path, only reached on a poisoned book
                reason: String::from(
                    "daily P&L or loss threshold is not a finite number — refusing to trade",
                ),
            };
        }

        // P&L is negative for losses; compare absolute value against threshold
        if total_pnl < 0.0 && total_pnl.abs() >= max_loss {
            self.trigger_halt(RiskBreach::MaxDailyLossExceeded);
            self.total_rejections = self.total_rejections.saturating_add(1);
            return RiskCheck::Rejected {
                breach: RiskBreach::MaxDailyLossExceeded,
                // O(1) EXEMPT: error path, only reached on daily loss breach
                reason: format!(
                    "daily loss {:.2} exceeds max {:.2} ({:.1}% of {:.0})",
                    total_pnl.abs(),
                    max_loss,
                    self.max_daily_loss_fraction * 100.0,
                    self.capital
                ),
            };
        }

        // Check 2: Position size limit — read the COMPOSITE row so a
        // same-id/different-segment instrument can never net against this one.
        // Widen to i64 before adding so `i32::MAX + 1` or `i32::MIN - 1` cannot
        // saturate back inside `max_position_lots` and silently approve overflow.
        let current_pos = self
            .positions
            .get(&(security_id, segment))
            .copied()
            .unwrap_or_default();
        let new_net = i64::from(current_pos.net_lots).saturating_add(i64::from(order_lots));
        // The runtime does not trust its view of the book right now: let
        // through only what shrinks a position. A reversal through flat opens
        // a new one, however small, so it is refused too.
        let held = i64::from(current_pos.net_lots);
        let shrinks = order_lots != 0
            && (new_net == 0
                || (new_net.signum() == held.signum()
                    && new_net.unsigned_abs() < held.unsigned_abs()));
        if let Some(breach) = self.entry_block
            && !shrinks
        {
            self.total_rejections = self.total_rejections.saturating_add(1);
            return RiskCheck::Rejected {
                breach,
                // O(1) EXEMPT: error path, only while an entry block is set
                reason: format!("new risk refused for now: {breach:?}"),
            };
        }
        // Only with `[charges] net_loss_stop` on; never an order toward flat.
        if self.entry_blocked_by_unknown_charge(current_pos.net_lots, new_net) {
            self.total_rejections = self.total_rejections.saturating_add(1);
            return RiskCheck::Rejected {
                breach: RiskBreach::ChargesUnknown,
                // O(1) EXEMPT: error path, only reached after a refused charge
                reason: String::from(
                    "a charge today could not be worked out, so the loss after charges is \
                     unknown: no new entry, exits still allowed",
                ),
            };
        }
        // Risk-reducing orders (partial or freeze-sliced exits) must NEVER be
        // trapped by max_position_lots when an existing position is oversized.
        if !shrinks && new_net.unsigned_abs() > u64::from(self.max_position_lots) {
            self.total_rejections = self.total_rejections.saturating_add(1);
            return RiskCheck::Rejected {
                breach: RiskBreach::PositionSizeLimitExceeded,
                // O(1) EXEMPT: error path, only reached on position limit breach
                reason: format!(
                    "resulting position {} lots exceeds max {} for security {} in {}",
                    new_net,
                    self.max_position_lots,
                    security_id,
                    segment.as_str()
                ),
            };
        }

        RiskCheck::Approved
    }

    /// Records a fill (trade execution) to update position and P&L tracking.
    ///
    /// LEGACY segment-less overload — assumes [`LEGACY_DEFAULT_SEGMENT`].
    /// Prefer [`Self::record_fill_in_segment`]; see the I-P1-11 warning on
    /// [`Self::check_order`].
    pub fn record_fill(
        &mut self,
        security_id: u64,
        filled_lots: i32,
        fill_price: f64,
        lot_size: u32,
    ) {
        self.record_fill_in_segment(
            security_id,
            LEGACY_DEFAULT_SEGMENT,
            filled_lots,
            fill_price,
            lot_size,
        );
    }

    /// Records a fill against the COMPOSITE `(security_id, segment)` row.
    ///
    /// # Arguments
    /// * `security_id` — instrument traded
    /// * `segment` — the instrument's exchange segment (I-P1-11)
    /// * `filled_lots` — lots filled (positive = buy, negative = sell)
    /// * `fill_price` — execution price per lot (in rupees)
    /// * `lot_size` — contract lot size (e.g., 25 for NIFTY options)
    pub fn record_fill_in_segment(
        &mut self,
        security_id: u64,
        segment: ExchangeSegment,
        filled_lots: i32,
        fill_price: f64,
        lot_size: u32,
    ) {
        // S1 (fix-round 2026-07-14) + Wave-31: mirror `update_market_price`'s
        // full plausibility guard — non-finite, non-positive, or implausibly
        // high (> MAX_PLAUSIBLE_MARK_PRICE) fill prices poison realized P&L /
        // avg_entry with NaN/±inf or extreme values, and a NaN `total_pnl`
        // silently BYPASSES the daily-loss halt comparison (`NaN < 0.0` is
        // false). Reject loudly, never fold.
        if !fill_price.is_finite()
            || fill_price <= 0.0
            || fill_price > Self::MAX_PLAUSIBLE_MARK_PRICE
        {
            error!(
                code = ErrorCode::RiskGapPositionPnl.code_str(),
                security_id,
                filled_lots,
                fill_price,
                max_plausible = Self::MAX_PLAUSIBLE_MARK_PRICE,
                "RISK-GAP-02: fill REJECTED — non-finite, non-positive, or implausibly \
                 high fill price (would poison P&L and silently bypass the daily-loss halt)"
            );
            metrics::counter!("tv_risk_fill_rejected_total", "reason" => "invalid_price")
                .increment(1);
            return;
        }
        if filled_lots == 0 {
            // Zero-lot no-op guard: nothing to book (defensive — the engine
            // never emits zero-lot FillEvents).
            return;
        }
        // 2026-08-22 capacity halt: a NEW instrument past the ceiling still
        // gets its fill recorded -- see MAX_TRACKED_POSITIONS for why refusing
        // would corrupt the risk picture -- but it halts trading, which is
        // what stops the map growing any further.
        let key = (security_id, segment);
        if !self.positions.contains_key(&key) && self.positions.len() >= Self::MAX_TRACKED_POSITIONS
        {
            metrics::counter!("tv_risk_position_capacity_halt_total").increment(1);
            self.trigger_halt(RiskBreach::PositionCapacityExhausted);
        }
        let mut realized_pnl_overflowed = false;
        let pos = self.positions.entry(key).or_default();

        // Check if this fill reduces or closes the position (generates realized P&L)
        let is_reducing =
            (pos.net_lots > 0 && filled_lots < 0) || (pos.net_lots < 0 && filled_lots > 0);

        // Preserve the existing contract lot_size on reducing/closing fills so
        // an exit caller passing lot_size=1 cannot silently understate realized
        // P&L by lot_size× (e.g. 75× on NIFTY F&O). Set/refresh lot_size on
        // opening/adding fills or when uninitialized.
        if !is_reducing || pos.lot_size == 0 {
            pos.lot_size = lot_size.max(1);
        }

        if is_reducing && pos.avg_entry_price > 0.0 {
            let closing_lots = filled_lots.unsigned_abs().min(pos.net_lots.unsigned_abs());
            let pnl_per_lot = if pos.net_lots > 0 {
                // Long position being closed by sell
                fill_price - pos.avg_entry_price
            } else {
                // Short position being closed by buy
                pos.avg_entry_price - fill_price
            };
            // C12 (fix-round 2026-07-14): multiply by pos.lot_size (already
            // normalized `max(1)` above) — the raw `lot_size` arg could be 0,
            // silently zeroing realized P&L on a close.
            let realized = pnl_per_lot * f64::from(closing_lots) * f64::from(pos.lot_size);
            // S1 overflow guard: an extreme-but-finite price can overflow either
            // the product OR the running accumulator sum to ±inf; keep the
            // accumulator finite AND fail closed by latching a daily-loss halt
            // so unmeasured extreme P&L can never continue trading.
            let next_pos_realized = pos.realized_pnl + realized;
            let next_total_realized = self.total_realized_pnl + realized;
            if realized.is_finite()
                && next_pos_realized.is_finite()
                && next_total_realized.is_finite()
            {
                pos.realized_pnl = next_pos_realized;
                self.total_realized_pnl = next_total_realized;
            } else {
                error!(
                    code = ErrorCode::RiskGapPositionPnl.code_str(),
                    security_id,
                    fill_price,
                    closing_lots,
                    "RISK-GAP-02: realized P&L product or accumulator overflowed to non-finite — \
                     failing CLOSED (halting trading; accumulator kept finite)"
                );
                metrics::counter!("tv_risk_fill_rejected_total", "reason" => "pnl_overflow")
                    .increment(1);
                realized_pnl_overflowed = true;
            }
            metrics::gauge!("tv_realized_pnl").set(self.total_realized_pnl);
        }

        // Update position
        let old_lots = pos.net_lots;
        pos.net_lots = old_lots.saturating_add(filled_lots);

        // Update average entry price
        if pos.net_lots == 0 {
            pos.avg_entry_price = 0.0;
        } else if (old_lots >= 0 && filled_lots > 0) || (old_lots <= 0 && filled_lots < 0) {
            // Adding to position: weighted average using exact widened lot
            // magnitudes rather than saturated `pos.net_lots`.
            let old_abs = f64::from(old_lots.unsigned_abs());
            let filled_abs = f64::from(filled_lots.unsigned_abs());
            let old_value = pos.avg_entry_price * old_abs;
            let new_value = fill_price * filled_abs;
            let denominator = old_abs + filled_abs;
            // Safety: denominator is always > 0 here because this branch only runs
            // when adding same-direction lots. Guard against division by zero anyway.
            if denominator > 0.0 {
                pos.avg_entry_price = (old_value + new_value) / denominator;
            }
        }
        // If reversing through zero, just set the new entry price
        if (old_lots > 0 && pos.net_lots < 0) || (old_lots < 0 && pos.net_lots > 0) {
            pos.avg_entry_price = fill_price;
        }
        // S1 repair guard: the weighted average can overflow to non-finite
        // under extreme-but-finite inputs — repair to the (guarded-finite)
        // fill price instead of carrying NaN/inf into unrealized P&L.
        if !pos.avg_entry_price.is_finite() {
            error!(
                code = ErrorCode::RiskGapPositionPnl.code_str(),
                security_id,
                fill_price,
                "RISK-GAP-02: avg_entry_price overflowed to non-finite — repaired \
                 to the fill price (P&L accuracy degraded for this position)"
            );
            pos.avg_entry_price = fill_price;
        }
        // Keep the non-flat INDEX in step with the row we just mutated.
        //
        // This is the ONLY place `net_lots` changes, and `reset_daily` is the
        // only other place the map is touched — so two sites maintain the
        // index in full. Deliberately placed at the very end of the function,
        // AFTER every early return above it: each of those returns rejects the
        // fill without touching `net_lots`, so an index update before them
        // could record a transition that never happened.
        let key = (security_id, segment);
        let new_lots = self.positions.get(&key).map_or(0, |p| p.net_lots);
        if new_lots != 0 {
            self.non_flat.insert(key);
        } else {
            self.non_flat.remove(&key);
            // A closed position keeps no mark. Marks for a flat instrument are
            // not sent here, so a later re-entry would be valued at the price
            // from before the close and could trip or hide the daily-loss halt
            // (audit 2026-12-24). Until its next mark it counts as zero, like
            // any first entry.
            self.market_prices.remove(&key);
        }
        // Bare-sid net-lots index, maintained from the SAME delta, at the SAME
        // site, for the SAME reason: it must not record a transition an early
        // return above rejected.
        //
        // The entry is created UNCONDITIONALLY, not only when the delta is
        // non-zero, so `by_sid`'s key set stays in exact lockstep with
        // `positions` — a `saturating_add` at `i32::MAX` yields a zero delta
        // while `positions` has just gained the row, and a conditional insert
        // would leave that sid invisible to the reconcile's union.
        let entry = self.by_sid.entry(security_id).or_insert(0);
        *entry = entry.saturating_add(i64::from(new_lots) - i64::from(old_lots));
        // The fill changed this row's lots, entry price and lot size, so its
        // unrealized contribution is recomputed here, after every early
        // return above (same reason as the two indexes).
        self.refresh_unrealized(key);
        if realized_pnl_overflowed {
            self.trigger_halt(RiskBreach::MaxDailyLossExceeded);
        }
        self.state_revision = self.state_revision.wrapping_add(1);
    }

    /// Recomputes one position's unrealized P&L contribution and moves the
    /// running total by the difference (audit PR18).
    ///
    /// The contribution follows the rules the old full walk applied: zero for
    /// a flat row or a row with no mark yet (conservative, RISK-GAP-02). When
    /// a position's unrealized P&L product overflows to non-finite or the
    /// running-sum recomputation overflows `f64`, the accumulator stays finite
    /// AND the engine fails CLOSED by latching `MaxDailyLossExceeded` instead
    /// of silently collapsing an unmeasurable loss to `0.0`.
    /// When no position contributes any more the total is set to exactly 0.0,
    /// so rounding left by earlier adds and subtracts does not outlive the
    /// last open position.
    ///
    /// # Performance
    /// O(1): two hash probes on `positions` and `market_prices`, one insert or
    /// remove on `unrealized_by_key`. No allocation once the map holds the key
    /// (it is pre-sized at construction).
    fn refresh_unrealized(&mut self, key: PositionKey) {
        let mut unrealized_overflowed = false;
        let contribution = match (self.positions.get(&key), self.market_prices.get(&key)) {
            (Some(pos), Some(&mark)) if pos.net_lots != 0 => {
                let unrealized = pos.unrealized_at(mark);
                if unrealized.is_finite() {
                    unrealized
                } else {
                    error!(
                        code = ErrorCode::RiskGapPositionPnl.code_str(),
                        security_id = key.0,
                        segment = ?key.1,
                        mark,
                        avg_entry_price = pos.avg_entry_price,
                        net_lots = pos.net_lots,
                        lot_size = pos.lot_size,
                        "RISK-GAP-02: unrealized P&L overflowed to non-finite — \
                         failing CLOSED (halting trading; accumulator kept finite)"
                    );
                    unrealized_overflowed = true;
                    0.0
                }
            }
            _ => 0.0,
        };
        let previous = if contribution == 0.0 {
            self.unrealized_by_key.remove(&key)
        } else {
            self.unrealized_by_key.insert(key, contribution)
        }
        .unwrap_or(0.0);
        if self.unrealized_by_key.is_empty() {
            self.unrealized_total = 0.0;
        } else {
            // Subtract `previous` BEFORE adding `contribution`: computing
            // `(contribution - previous)` first overflows to ±Inf when a
            // position flips between extreme finite opposite signs (e.g.
            // -1e308 -> +1e308), permanently poisoning `unrealized_total`.
            let next = (self.unrealized_total - previous) + contribution;
            if next.is_finite() {
                self.unrealized_total = next;
            } else {
                // Cold-path fallback: only reachable on extreme near-f64::MAX
                // synthetic positions where intermediate order overflowed.
                let mut recomputed = 0.0_f64;
                let mut sum_overflowed = false;
                for &val in self.unrealized_by_key.values() {
                    let candidate = recomputed + val;
                    if candidate.is_finite() {
                        recomputed = candidate;
                    } else {
                        sum_overflowed = true;
                    }
                }
                if sum_overflowed {
                    error!(
                        code = ErrorCode::RiskGapPositionPnl.code_str(),
                        security_id = key.0,
                        segment = ?key.1,
                        "RISK-GAP-02: unrealized P&L running-sum recomputation overflowed \
                         to non-finite — failing CLOSED (halting trading; accumulator kept finite)"
                    );
                    unrealized_overflowed = true;
                }
                self.unrealized_total = recomputed;
            }
        }
        if unrealized_overflowed {
            self.trigger_halt(RiskBreach::MaxDailyLossExceeded);
        }
    }

    /// Updates the mark-to-market price for an instrument (for unrealized P&L).
    ///
    /// LEGACY segment-less overload — assumes [`LEGACY_DEFAULT_SEGMENT`].
    /// Prefer [`Self::update_market_price_in_segment`]; on this path a
    /// same-id/different-segment instrument overwrites this one's mark, so
    /// unrealized P&L (and therefore the daily-loss halt) is computed from
    /// another instrument's price.
    ///
    /// # Performance
    /// O(1) — HashMap lookup + field update.
    pub fn update_market_price(&mut self, security_id: u64, current_price: f64) {
        self.update_market_price_in_segment(security_id, LEGACY_DEFAULT_SEGMENT, current_price);
    }

    /// Updates the mark price for the COMPOSITE `(security_id, segment)` row.
    ///
    /// A refused mark is COUNTED and LOGGED rather than silently dropped. The
    /// distinction matters more here than almost anywhere else in the crate:
    /// this value feeds `daily_loss_state`, which feeds the daily-loss
    /// auto-halt — the kill switch. A feed emitting NaN for one leg silently
    /// freezes that leg's mark at its last good value, so the halt keeps
    /// evaluating against a price that stopped tracking the market, and
    /// nothing anywhere says so. Freezing is still the right BEHAVIOUR (a
    /// NaN mark would poison the sum), so what changes is only that it is
    /// now visible.
    ///
    /// Log lines are throttled to powers of two so a poisoned feed cannot
    /// flood the sink — a NaN storm is exactly the case that would.
    ///
    /// # Performance
    /// O(1) — one HashMap insert, or one counter increment on refusal. No
    /// allocation on either path.
    pub fn update_market_price_in_segment(
        &mut self,
        security_id: u64,
        segment: ExchangeSegment,
        current_price: f64,
    ) {
        // RISK-GAP-02: Reject non-positive, non-finite, and implausibly high prices.
        if !current_price.is_finite()
            || current_price <= 0.0
            || current_price > Self::MAX_PLAUSIBLE_MARK_PRICE
        {
            let reason = if current_price.is_nan() {
                "nan"
            } else if current_price.is_infinite() {
                "infinite"
            } else if current_price <= 0.0 {
                "non_positive"
            } else {
                "implausible_high"
            };
            // One literal label per arm: a non-literal label value sends the
            // macro down its allocating arm (a label `Vec` per call), so a NaN
            // storm allocated per mark (2026-10-30). Same name and labels.
            match reason {
                "nan" => metrics::counter!(MARK_REJECTED_COUNTER, "reason" => "nan").increment(1),
                "infinite" => {
                    metrics::counter!(MARK_REJECTED_COUNTER, "reason" => "infinite").increment(1);
                }
                "non_positive" => {
                    metrics::counter!(MARK_REJECTED_COUNTER, "reason" => "non_positive")
                        .increment(1);
                }
                _ => {
                    metrics::counter!(MARK_REJECTED_COUNTER, "reason" => "implausible_high")
                        .increment(1);
                }
            }
            self.marks_rejected = self.marks_rejected.saturating_add(1);
            if self.marks_rejected.is_power_of_two() {
                tracing::error!(
                    code = ErrorCode::RiskGapPositionPnl.code_str(),
                    security_id,
                    segment = segment.as_str(),
                    reason,
                    rejected_total = self.marks_rejected,
                    "risk engine refused a mark price. The position keeps its \
                     LAST GOOD mark, so the daily-loss auto-halt is now \
                     evaluating against a price that has stopped tracking the \
                     market for this leg. Freezing is correct - a non-finite \
                     mark would poison the whole unrealised sum - but a frozen \
                     mark is not a fresh one, and until the feed recovers the \
                     halt is being decided on stale data."
                );
            }
            return;
        }
        // 2026-08-22 capacity guard. Unlike the positions map above, refusing
        // here is SAFE and free -- but only for an instrument we do not hold.
        // `total_unrealized_pnl` iterates POSITIONS and looks each key up in
        // this map, so a mark for an instrument with no position is never
        // read by anything. A mark for a HELD position is always admitted,
        // because dropping it would freeze the daily-loss halt on stale data
        // (the same harm the non-finite arm above documents).
        let key = (security_id, segment);
        if !self.market_prices.contains_key(&key)
            && self.market_prices.len() >= Self::MAX_TRACKED_POSITIONS
            && !self.positions.contains_key(&key)
        {
            metrics::counter!("tv_risk_mark_capacity_refused_total").increment(1);
            if !self.mark_capacity_reported {
                self.mark_capacity_reported = true;
                tracing::warn!(
                    code = ErrorCode::RiskGapPositionPnl.code_str(),
                    security_id,
                    segment = segment.as_str(),
                    tracked = self.market_prices.len(),
                    max = Self::MAX_TRACKED_POSITIONS,
                    "mark map is FULL - refusing marks for instruments with NO \
                     position. Held positions are unaffected and still marked, \
                     so the daily-loss halt keeps reading fresh prices for \
                     everything we own. Edge-latched: one line per daily reset."
                );
            }
            return;
        }
        self.market_prices.insert(key, current_price);
        // A new mark moves this leg's unrealized P&L; a mark for an
        // instrument with no open position contributes nothing and leaves the
        // total alone.
        self.refresh_unrealized(key);
    }

    /// Mark-to-market daily-loss evaluation OUTSIDE the order path
    /// (order-runtime dry-run PR, 2026-07-14): before this, the daily-loss
    /// threshold was only checked inside `check_order`, so a drawdown with
    /// no new signal never halted. The order runtime calls this ≤1/sec after
    /// mark batches. Returns `true` when trading is (now) halted.
    pub fn evaluate_daily_loss_halt(&mut self) -> bool {
        // Computed before the halted return: it publishes the P&L gauges, and
        // positions still held keep moving while trading is stopped.
        let (total_pnl, max_loss) = self.daily_loss_state();
        // A stop that can end the same day (the owner's, or a failed file
        // write) must not hide a crossed limit: it is written down below, so
        // a recovered price cannot open trading again once that stop ends.
        if self.halted && !self.halt_can_end_today() {
            return true;
        }
        // S1 fail-closed arm (fix-round 2026-07-14): a non-finite total P&L
        // means the book is POISONED — `NaN < 0.0` is false, so treating it
        // as "no loss" would silently bypass the halt. Fail CLOSED instead
        // (defense-in-depth; the record_fill/update_market_price guards make
        // this structurally unreachable with guarded inputs).
        if !total_pnl.is_finite() || !max_loss.is_finite() {
            error!(
                code = ErrorCode::RiskGapPreTrade.code_str(),
                total_pnl,
                max_loss,
                "RISK-GAP-01: total P&L or max daily loss threshold is NON-FINITE — \
                 failing CLOSED (halt); a poisoned book must never trade"
            );
            self.trigger_halt(RiskBreach::MaxDailyLossExceeded);
            return true;
        }
        if total_pnl < 0.0 && total_pnl.abs() >= max_loss {
            self.trigger_halt(RiskBreach::MaxDailyLossExceeded);
            return true;
        }
        self.halted
    }

    /// Whether the halt in force can end before the daily reset: the owner's
    /// stop, or a failed safety-file write covering nothing else. O(1).
    fn halt_can_end_today(&self) -> bool {
        match self.write_failure_halt {
            Some(held) => matches!(held.prior, None | Some(RiskBreach::ManualHalt)),
            None => self.halt_reason == Some(RiskBreach::ManualHalt),
        }
    }

    /// Shared daily-loss computation: `(realized + unrealized, threshold)` —
    /// used by both `check_order` and `evaluate_daily_loss_halt` so the two
    /// paths can never drift.
    fn daily_loss_state(&self) -> (f64, f64) {
        let total_pnl = self.loss_basis(self.total_realized_pnl + self.total_unrealized_pnl());
        // 2026-08-10: publish the number the halt actually decides on.
        //
        // `tv_daily_pnl` was allowlisted in cloudwatch-agent.json and alarmed in
        // order-side-alarms.tf, and written by NOTHING. The alarm's own
        // description already said so: "that OK means NO DATA, not healthy" —
        // a permanently-green alarm whose greenness carried no information.
        //
        // The in-process kill switch was never broken; `evaluate_daily_loss_halt`
        // reads these fields directly and halts correctly. What did not exist was
        // the INDEPENDENT route, and that is the whole point of the alarm: it is
        // meant to page when the app-side Telegram leg is itself degraded. A
        // redundancy that is only present when the primary works is not a
        // redundancy.
        //
        // Emitted here rather than at the two call sites so `check_order` and
        // `evaluate_daily_loss_halt` can never publish different values — the
        // same reason this helper exists at all. Matches the existing gauge
        // idiom in this file (`tv_realized_pnl`, `tv_unrealized_pnl`).
        //
        // Non-finite is deliberately NOT published: a NaN would be dropped or
        // rendered as a garbage datapoint, and that case is already handled far
        // more loudly one frame up — it fails closed into a halt and a Critical
        // Telegram, which beats a gauge nobody is watching at that moment.
        if total_pnl.is_finite() {
            metrics::gauge!("tv_daily_pnl").set(total_pnl);
        }
        (total_pnl, self.capital * self.max_daily_loss_fraction)
    }

    /// Manually halts trading (operator-initiated).
    pub fn manual_halt(&mut self) {
        self.trigger_halt(RiskBreach::ManualHalt);
    }

    /// [`Self::manual_halt`] for an owner's stop whose message already went
    /// out: a stop kept overnight halts again after the daily reset, with a
    /// log line only (noise lock §2.26 row 5). Returns whether it changed
    /// anything; any halt already in force stays as it is.
    pub fn reapply_manual_halt(&mut self) -> bool {
        match self.write_failure_halt.as_mut() {
            Some(held) if held.prior.is_none() => held.prior = Some(RiskBreach::ManualHalt),
            None if !self.halted => {
                self.halted = true;
                self.halt_reason = Some(RiskBreach::ManualHalt);
            }
            _ => return false,
        }
        self.state_revision = self.state_revision.wrapping_add(1);
        info!("risk halt: the owner's earlier stop still holds and is applied again");
        true
    }

    /// Whether the owner's stop is the halt in force, or the one kept under a
    /// failed safety-file write.
    #[must_use]
    pub fn owner_stop_in_force(&self) -> bool {
        let breach = match self.write_failure_halt {
            Some(held) => held.prior,
            None => self.halt_reason,
        };
        breach == Some(RiskBreach::ManualHalt)
    }

    /// Ends a halt that only the owner's stop caused ([`Self::manual_halt`]).
    /// A loss, capacity, corrupt-file or failed-write halt stays, and a
    /// failed-write halt drops an owner stop held under it. Returns whether
    /// an owner stop was ended.
    pub fn release_manual_halt(&mut self) -> bool {
        let released = match self.write_failure_halt.as_mut() {
            Some(held) => {
                let ours = held.prior == Some(RiskBreach::ManualHalt);
                if ours {
                    held.prior = None;
                }
                ours
            }
            None => {
                let ours = self.halt_reason == Some(RiskBreach::ManualHalt);
                if ours {
                    self.halted = false;
                    self.halt_reason = None;
                }
                ours
            }
        };
        if released {
            info!("risk halt: the owner's stop was released");
            self.state_revision = self.state_revision.wrapping_add(1);
        }
        released
    }

    /// Resets the halt state (operator-initiated, for next trading day).
    ///
    /// Does NOT reset P&L or positions — call `reset_daily()` for that.
    pub fn reset_halt(&mut self) {
        if self.halted {
            info!(reason = ?self.halt_reason, "risk halt reset by operator");
            self.halted = false;
            self.halt_reason = None;
            self.write_failure_halt = None;
            self.state_revision = self.state_revision.wrapping_add(1);
        }
    }

    /// Resets all daily state (P&L, positions, halt) for a new trading day.
    ///
    /// Fail-closed exception: `RiskBreach::CorruptSafetyState` is NOT cleared
    /// automatically at 16:00 IST — a corrupt on-disk checkpoint requires
    /// explicit operator inspection. `reset_halt()` has no production caller
    /// (2026-12-24): the way back is to repair or move the file and restart,
    /// see the order-readiness runbook section 2d. A halt from a failed WRITE is
    /// not this one: it ends by itself (`clear_safety_state_write_failed`).
    pub fn reset_daily(&mut self) {
        self.positions.clear();
        self.non_flat.clear();
        self.by_sid.clear();
        self.market_prices.clear();
        self.unrealized_by_key.clear();
        self.unrealized_total = 0.0;
        self.total_realized_pnl = 0.0;
        self.entry_block = None;
        // Yesterday's numbers must not stay on the gauges of a flat book.
        metrics::gauge!("tv_realized_pnl").set(0.0);
        // The fees first: the line after publishes the profit after them.
        self.reset_charges();
        let _published = self.daily_loss_state();
        if self.halt_reason != Some(RiskBreach::CorruptSafetyState) {
            self.halted = false;
            self.halt_reason = None;
        }
        // The file is still not safe, so the halt stays; yesterday's breach
        // under it ends with the day like any other.
        if let Some(held) = self.write_failure_halt.as_mut() {
            held.prior = None;
        }
        self.total_checks = 0;
        // Re-arms the log throttle: a NaN episode on a NEW day must report
        // from 1 again rather than inheriting yesterday's power-of-two stride,
        // which after a bad session would suppress the first several hundred.
        self.marks_rejected = 0;
        self.mark_capacity_reported = false;
        self.total_rejections = 0;
        self.state_revision = self.state_revision.wrapping_add(1);
        info!(
            corrupt_halt_preserved = (self.halt_reason == Some(RiskBreach::CorruptSafetyState)),
            "risk engine daily state reset"
        );
    }

    /// Returns true if trading is currently halted.
    pub fn is_halted(&self) -> bool {
        self.halted
    }

    /// Returns the halt reason (if halted).
    pub fn halt_reason(&self) -> Option<RiskBreach> {
        self.halt_reason
    }

    /// Returns the net lots for a specific security (positive = long, negative = short, 0 = flat).
    ///
    /// LEGACY segment-less overload — assumes [`LEGACY_DEFAULT_SEGMENT`].
    /// Prefer [`Self::net_lots_for_in_segment`].
    pub fn net_lots_for(&self, security_id: u64) -> i32 {
        self.net_lots_for_in_segment(security_id, LEGACY_DEFAULT_SEGMENT)
    }

    /// Returns the net lots for the COMPOSITE `(security_id, segment)` row.
    pub fn net_lots_for_in_segment(&self, security_id: u64, segment: ExchangeSegment) -> i32 {
        self.positions
            .get(&(security_id, segment))
            .map_or(0, |p| p.net_lots)
    }

    /// Returns the net lots for a numeric `security_id` SUMMED across every
    /// exchange segment it is tracked in.
    ///
    /// # When to use this instead of the composite lookups
    /// Use this ONLY to compare against something that is itself bare-sid and
    /// cannot be made composite. Today that is exactly two things, both in the
    /// order runtime's local reconcile: the `FillEvent` mirror, and the fold of
    /// `ManagedOrder.traded_qty` — and `ManagedOrder` carries no segment field
    /// at all, so that fold is bare-sid by construction, not by choice.
    ///
    /// For a RISK DECISION — a position limit, an entry price, a P&L figure —
    /// use [`Self::net_lots_for_in_segment`] or [`Self::position_in_segment`].
    /// Summing a long in one segment against a short in another is exactly the
    /// I-P1-11 netting this engine's composite key exists to prevent.
    ///
    /// # Performance
    /// O(1) — one HashMap lookup against the `by_sid` index. NOT a scan of
    /// `positions`, which is what makes it usable from the reconcile.
    pub fn net_lots_for_any_segment(&self, security_id: u64) -> i64 {
        self.by_sid.get(&security_id).copied().unwrap_or(0)
    }

    /// Iterates each DISTINCT numeric `security_id` the engine tracks a
    /// position row for (flat rows included).
    ///
    /// The de-duplicated companion to [`Self::position_security_ids`], which
    /// yields the same id once per segment. Pairs with
    /// [`Self::net_lots_for_any_segment`] to give the reconcile a bare-sid view
    /// whose key set matches its bare-sid inputs.
    ///
    /// # Performance
    /// O(distinct sids) to iterate; O(1) per item, no allocation.
    pub fn tracked_security_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.by_sid.keys().copied()
    }

    /// Iterates the security ids of every tracked position row (including
    /// flat rows) — the union-side input of the order runtime's local
    /// reconcile invariant (C7 fix-round 2026-07-14: a risk-side position
    /// absent from the FillEvent mirror must be checkable too).
    ///
    /// # I-P1-11 note
    /// Drops the segment, so a numeric id tracked in two segments yields the
    /// SAME id twice. Consumers that need to address a specific row must use
    /// [`Self::position_keys`].
    pub fn position_security_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.positions.keys().map(|&(security_id, _)| security_id)
    }

    /// Iterates the full composite `(security_id, segment)` key of every
    /// tracked position row — the I-P1-11-correct companion to
    /// [`Self::position_security_ids`].
    pub fn position_keys(&self) -> impl Iterator<Item = PositionKey> + '_ {
        self.positions.keys().copied()
    }

    /// Iterates the composite key of every OPEN position (`net_lots != 0`).
    /// O(open) to walk, no allocation.
    pub fn open_position_keys(&self) -> impl Iterator<Item = PositionKey> + '_ {
        self.non_flat.iter().copied()
    }

    /// Refuses (`Some`) or allows (`None`) orders that add risk, on top of
    /// every other check. Never halts, and an order that shrinks a position
    /// always passes it. Not saved; cleared by [`Self::reset_daily`]. O(1).
    pub fn set_entry_block(&mut self, block: Option<RiskBreach>) {
        self.entry_block = block;
    }

    /// Optional D4 stale-price freshness check for new entries: refuses orders
    /// that open, grow, or reverse a position when `price_age_secs` is `None`
    /// ("no price is a stale price") or exceeds `max_age_secs`.
    ///
    /// Risk-reducing orders (partial or full exits toward flat) are NEVER gated
    /// by price staleness. Pure O(1) lookup, zero allocation on approval.
    #[must_use]
    pub fn check_entry_price_freshness(
        &self,
        security_id: u64,
        segment: ExchangeSegment,
        order_lots: i32,
        price_age_secs: Option<u64>,
        max_age_secs: u64,
    ) -> RiskCheck {
        let held = i64::from(
            self.positions
                .get(&(security_id, segment))
                .map_or(0, |p| p.net_lots),
        );
        let new_net = held.saturating_add(i64::from(order_lots));
        let shrinks = new_net.unsigned_abs() < held.unsigned_abs()
            && (new_net == 0 || new_net.signum() == held.signum());
        if shrinks {
            return RiskCheck::Approved;
        }
        match price_age_secs {
            Some(age) if age <= max_age_secs => RiskCheck::Approved,
            Some(age) => RiskCheck::Rejected {
                breach: RiskBreach::HeldPriceStale,
                // O(1) EXEMPT: rejection path, not normal execution
                reason: format!(
                    "entry refused: price age {age}s exceeds max {max_age_secs}s for security \
                     {security_id} in {}",
                    segment.as_str()
                ),
            },
            None => RiskCheck::Rejected {
                breach: RiskBreach::HeldPriceStale,
                // O(1) EXEMPT: rejection path, not normal execution
                reason: format!(
                    "entry refused: no live price available for security {security_id} in {}",
                    segment.as_str()
                ),
            },
        }
    }

    /// Counts open positions (`net_lots != 0`) that currently lack a valid
    /// finite positive plausible mark price in `market_prices` (and therefore
    /// contribute `0.0` to `total_unrealized_pnl`).
    ///
    /// # Complexity
    /// O(open) — walks only `self.non_flat` (O(1) when flat), no allocation.
    #[must_use]
    pub fn unpriced_open_position_count(&self) -> usize {
        self.non_flat
            .iter()
            .filter(|key| {
                self.market_prices.get(*key).is_none_or(|p| {
                    !p.is_finite() || *p <= 0.0 || *p > Self::MAX_PLAUSIBLE_MARK_PRICE
                })
            })
            .count()
    }

    /// Returns the total realized P&L for today.
    pub fn total_realized_pnl(&self) -> f64 {
        self.total_realized_pnl
    }

    /// Returns the total unrealized P&L across all open positions.
    ///
    /// RISK-GAP-02: Conservative — skips securities with no market price.
    ///
    /// # Complexity
    /// O(OPEN) where OPEN = positions with `net_lots != 0`, via the `non_flat`
    /// index. It used to walk every row `positions` had EVER held today,
    /// `continue`-ing on the flat ones but paying the iteration — so a day of
    /// closed round trips made this slower and slower while the number of open
    /// positions stayed flat. It is called from `daily_loss_state`, which
    /// `check_order` runs on EVERY order, so that growth sat on the order
    /// decision path. The doc line here used to say "cold path"; it was not
    /// one, and a comment asserting otherwise is how it stayed unexamined.
    ///
    /// **⚠ CHANGED 2026-10-11 (audit PR18) — O(1).** The sum is now kept
    /// running: each fill and each mark recomputes only its own position's
    /// contribution (`refresh_unrealized`), so this is one load. The walk
    /// survives as `unrealized_by_walk` in the test module, and a
    /// randomized test checks the two agree after every fill and mark.
    ///
    /// **Rounding, stated rather than hidden:** a running sum of floats can
    /// differ from a fresh sum in the last bits. Each add or subtract rounds
    /// by at most half an ulp of the running total (about 1e-10 rupees at a
    /// ₹1 crore book), and the total is reset to exactly 0.0 whenever no
    /// position contributes, so the error cannot carry past a flat book or a
    /// daily reset. That is far below the paise the daily-loss threshold is
    /// compared in.
    ///
    /// # Performance
    /// O(1), no allocation.
    pub fn total_unrealized_pnl(&self) -> f64 {
        metrics::gauge!("tv_unrealized_pnl").set(self.unrealized_total);
        self.unrealized_total
    }

    /// Returns the position info for a specific instrument.
    ///
    /// LEGACY segment-less overload — assumes [`LEGACY_DEFAULT_SEGMENT`].
    /// Prefer [`Self::position_in_segment`].
    pub fn position(&self, security_id: u64) -> Option<&PositionInfo> {
        self.position_in_segment(security_id, LEGACY_DEFAULT_SEGMENT)
    }

    /// Returns the position info for the COMPOSITE `(security_id, segment)` row.
    pub fn position_in_segment(
        &self,
        security_id: u64,
        segment: ExchangeSegment,
    ) -> Option<&PositionInfo> {
        self.positions.get(&(security_id, segment))
    }

    /// The last price marked for the COMPOSITE `(security_id, segment)` row
    /// today, or `None`. O(1).
    pub fn last_mark_in_segment(&self, security_id: u64, segment: ExchangeSegment) -> Option<f64> {
        self.market_prices.get(&(security_id, segment)).copied()
    }

    /// Returns the number of instruments with open positions.
    ///
    /// # Complexity
    /// O(1) — the `non_flat` index IS this count. Was an O(N) scan of every
    /// row touched today.
    pub fn open_position_count(&self) -> usize {
        self.non_flat.len()
    }

    /// Returns total orders checked since startup/reset.
    pub fn total_checks(&self) -> u64 {
        self.total_checks
    }

    /// Returns total orders rejected by risk checks.
    pub fn total_rejections(&self) -> u64 {
        self.total_rejections
    }

    /// Returns the configured max daily loss amount (in rupees).
    ///
    /// Fails closed to `0.0` if `capital * max_daily_loss_fraction` overflows
    /// to a non-finite float.
    pub fn max_daily_loss_amount(&self) -> f64 {
        let amount = self.capital * self.max_daily_loss_fraction;
        if amount.is_finite() { amount } else { 0.0 }
    }

    // -----------------------------------------------------------------------
    // Internal
    // -----------------------------------------------------------------------

    /// The first halt wins, except that a real breach takes the place of the
    /// owner's stop: the owner's resume must not end it. (A corrupt file has
    /// its own escalation, [`Self::force_halt_corrupt_state`].)
    fn trigger_halt(&mut self, breach: RiskBreach) {
        let over_owner_stop = !matches!(
            breach,
            RiskBreach::ManualHalt | RiskBreach::CorruptSafetyState
        );
        let first = match self.write_failure_halt.as_mut() {
            // Already stopped by a failed safety-file write: keep this breach
            // under it, so it still halts once the file is safe again.
            Some(held) => {
                let first = match held.prior {
                    None => true,
                    Some(prior) => over_owner_stop && prior == RiskBreach::ManualHalt,
                };
                if first {
                    held.prior = Some(breach);
                }
                first
            }
            None => {
                !self.halted
                    || (over_owner_stop && self.halt_reason == Some(RiskBreach::ManualHalt))
            }
        };
        if first {
            // ERROR level + typed code (2026-07-14: the previously-uncoded
            // halt error gains `code = RISK-GAP-01` per charter rule 5; the
            // stale legacy log-routing claim is retired — the reachable
            // page is the RiskAlertSink → NotificationService Telegram
            // below, wired by the order runtime).
            error!(
                code = ErrorCode::RiskGapPreTrade.code_str(),
                breach = ?breach,
                realized_pnl = self.total_realized_pnl,
                unrealized_pnl = self.unrealized_total,
                charges = self.charges.as_ref().map_or(0.0, ChargeLedger::deduction_rupees),
                loss_after_charges = self.charges.as_ref().is_some_and(ChargeLedger::net_loss_stop),
                "RISK-GAP-01 CRITICAL: RISK BREACH — trading HALTED. ALL orders \
                 blocked. Investigate immediately."
            );
            self.halted = true;
            if self.write_failure_halt.is_none() {
                self.halt_reason = Some(breach);
            }
            self.state_revision = self.state_revision.wrapping_add(1);
            // Fire immediate Telegram notification (not just ERROR log with 2-min delay).
            // O(1) EXEMPT: cold path — risk halt fires at most once per day
            if let Some(ref sink) = self.alert_sink {
                let reason: &'static str = match breach {
                    RiskBreach::MaxDailyLossExceeded => "MaxDailyLossExceeded",
                    RiskBreach::PositionSizeLimitExceeded => "PositionSizeLimitExceeded",
                    RiskBreach::ManualHalt => "ManualHalt",
                    RiskBreach::PositionCapacityExhausted => "PositionCapacityExhausted",
                    RiskBreach::CorruptSafetyState => "CorruptSafetyState",
                    RiskBreach::HeldPriceStale => "HeldPriceStale",
                    RiskBreach::BooksDisagree => "BooksDisagree",
                    RiskBreach::ChargesUnknown => "ChargesUnknown",
                };
                sink.fire_risk_halt(reason);
            }
        }
    }

    /// Monotonic revision incremented on fills, halts, resets, and restores.
    /// O(1), zero-alloc change detection for crash-safe persistence.
    #[must_use]
    pub const fn state_revision(&self) -> u64 {
        self.state_revision
    }

    /// Captures daily risk state (realized P&L, halt latch, composite positions)
    /// for crash-safe atomic persistence.
    #[must_use]
    pub fn snapshot_safety_state(&self) -> crate::safety_state::RiskSafetySnapshot {
        // O(1) EXEMPT: cold-path crash-safe checkpoint snapshot (only invoked on fill/halt mutations)
        let positions = self
            .positions
            .iter()
            .map(|(&(security_id, exchange_segment), &info)| {
                crate::safety_state::PositionSnapshotEntry {
                    security_id,
                    exchange_segment,
                    info,
                    mark_price: if info.net_lots == 0 {
                        None
                    } else {
                        self.last_mark_in_segment(security_id, exchange_segment)
                    },
                }
            })
            .collect(); // O(1) EXEMPT: cold-path snapshot
        // A failed-write halt is never saved: a file that holds this snapshot
        // was written, so it must not halt the next boot for good.
        let (halted, halt_reason) = match self.write_failure_halt {
            Some(held) => (held.prior.is_some(), held.prior),
            None => (self.halted, self.halt_reason),
        };
        crate::safety_state::RiskSafetySnapshot {
            total_realized_pnl: self.total_realized_pnl,
            halted,
            halt_reason,
            positions,
            charges: self.snapshot_charges(),
        }
    }

    /// Restores daily risk state from a verified on-disk snapshot, rebuilding
    /// `non_flat` and `by_sid` in exact lockstep with `positions`.
    ///
    /// Validates ALL entries before mutating `self` (atomic fail-closed).
    ///
    /// # Errors
    /// Returns an error tag if any float is non-finite/negative, any composite
    /// key is duplicated, any non-flat row has `lot_size == 0`, or the snapshot
    /// exceeds [`Self::MAX_TRACKED_POSITIONS`] (caller must fail closed).
    pub fn restore_safety_state(
        &mut self,
        snap: &crate::safety_state::RiskSafetySnapshot,
    ) -> Result<(), &'static str> {
        // When `on_fill` tripped `PositionCapacityExhausted` on the (MAX+1)th
        // distinct instrument, it kept that real filled position in the book
        // and halted with a non-resumable breach (replacing any prior
        // `ManualHalt`). Grant the 2x cap ONLY for non-resumable halts so
        // resuming `ManualHalt` can never create an unsaveable book.
        let max_allowed = if snap
            .halt_reason
            .is_some_and(|r| r != RiskBreach::ManualHalt)
        {
            Self::MAX_TRACKED_POSITIONS.saturating_mul(2)
        } else {
            Self::MAX_TRACKED_POSITIONS
        };
        if snap.positions.len() > max_allowed {
            return Err("risk_positions_exceed_cap");
        }
        if !snap.total_realized_pnl.is_finite() {
            return Err("risk_non_finite_realized_pnl");
        }
        // O(1) EXEMPT: boot-once duplicate-key integrity check before mutating RiskEngine
        let mut seen_keys = HashSet::with_capacity(snap.positions.len());
        for entry in &snap.positions {
            if !entry.info.avg_entry_price.is_finite()
                || !entry.info.realized_pnl.is_finite()
                || entry.info.avg_entry_price < 0.0
                || entry.info.avg_entry_price > Self::MAX_PLAUSIBLE_MARK_PRICE
            {
                return Err("risk_invalid_position_float");
            }
            if entry.info.net_lots != 0 && entry.info.avg_entry_price <= 0.0 {
                return Err("risk_non_flat_non_positive_avg_entry_price");
            }
            if let Some(mark) = entry.mark_price
                && (!mark.is_finite() || mark <= 0.0 || mark > Self::MAX_PLAUSIBLE_MARK_PRICE)
            {
                return Err("risk_invalid_mark_price");
            }
            if entry.info.net_lots != 0 && entry.info.lot_size == 0 {
                return Err("risk_non_flat_zero_lot_size");
            }
            if !seen_keys.insert((entry.security_id, entry.exchange_segment)) {
                return Err("risk_duplicate_position_key");
            }
        }

        self.positions.clear();
        self.non_flat.clear();
        self.by_sid.clear();
        self.market_prices.clear();
        self.unrealized_by_key.clear();
        self.unrealized_total = 0.0;

        for entry in &snap.positions {
            let key = (entry.security_id, entry.exchange_segment);
            self.positions.insert(key, entry.info);
            if entry.info.net_lots != 0 {
                self.non_flat.insert(key);
            }
            let by_sid = self.by_sid.entry(entry.security_id).or_insert(0);
            *by_sid = by_sid.saturating_add(i64::from(entry.info.net_lots));
        }
        self.total_realized_pnl = snap.total_realized_pnl;
        self.restore_charges(&snap.charges);
        self.write_failure_halt = None;
        self.halted = snap.halted || snap.halt_reason.is_some();
        self.halt_reason = if self.halted {
            Some(snap.halt_reason.unwrap_or(RiskBreach::ManualHalt))
        } else {
            None
        };
        // Last, so a loss past the limit (or an overflow halt) found here is
        // not overwritten by the saved halt above. Corrupt marks (non-finite,
        // non-positive, or > MAX_PLAUSIBLE_MARK_PRICE) already failed closed above.
        for entry in &snap.positions {
            let Some(mark) = entry.mark_price else {
                continue;
            };
            if entry.info.net_lots != 0
                && mark.is_finite()
                && mark > 0.0
                && mark <= Self::MAX_PLAUSIBLE_MARK_PRICE
            {
                let key = (entry.security_id, entry.exchange_segment);
                self.market_prices.insert(key, mark);
                self.refresh_unrealized(key);
            }
        }
        metrics::gauge!("tv_realized_pnl").set(self.total_realized_pnl);
        let _ = self.evaluate_daily_loss_halt();
        self.state_revision = self.state_revision.wrapping_add(1);
        info!(
            positions = self.positions.len(),
            open = self.non_flat.len(),
            realized_pnl = self.total_realized_pnl,
            halted = self.halted,
            halt_reason = ?self.halt_reason,
            "risk engine crash-safe daily state restored"
        );
        Ok(())
    }

    /// Fail-closed halt when the on-disk trading safety checkpoint fails
    /// integrity or schema verification at boot. Never cleared by `reset_daily`.
    pub fn force_halt_corrupt_state(&mut self) {
        self.write_failure_halt = None;
        let was_halted = self.halted;
        let prior_reason = self.halt_reason;
        self.trigger_halt(RiskBreach::CorruptSafetyState);
        // Even if already halted for a daily-clearable breach, upgrade the
        // reason to `CorruptSafetyState` so 16:00 IST `reset_daily` can never
        // clear a corrupt-state latch, and still alert loudly on the upgrade.
        if was_halted && prior_reason != Some(RiskBreach::CorruptSafetyState) {
            error!(
                code = ErrorCode::RiskGapPreTrade.code_str(),
                prior_reason = ?prior_reason,
                realized_pnl = self.total_realized_pnl,
                "RISK-GAP-01 CRITICAL: escalating existing halt to permanent CorruptSafetyState latch"
            );
            if let Some(ref sink) = self.alert_sink {
                sink.fire_risk_halt("CorruptSafetyState");
            }
        }
        self.halted = true;
        self.halt_reason = Some(RiskBreach::CorruptSafetyState);
        self.state_revision = self.state_revision.wrapping_add(1);
    }

    /// Halts while the safety file cannot be written. Unlike
    /// [`Self::force_halt_corrupt_state`] it ends when the file is safe again
    /// ([`Self::clear_safety_state_write_failed`]), and it keeps the halt it
    /// covers. Returns `true` on the rising edge; a repeat changes nothing, so
    /// it never asks for another write. A corrupt-file halt stays as it is.
    /// Logs only: the safety-file writer sends the one Critical message for
    /// the failure (noise lock §2.26 row 5).
    pub fn halt_safety_state_write_failed(&mut self) -> bool {
        if self.write_failure_halt.is_some()
            || self.halt_reason == Some(RiskBreach::CorruptSafetyState)
        {
            return false;
        }
        let prior = self.halt_reason;
        self.write_failure_halt = Some(WriteFailureHalt { prior });
        self.halted = true;
        self.halt_reason = Some(RiskBreach::CorruptSafetyState);
        error!(
            code = ErrorCode::RiskGapPreTrade.code_str(),
            prior_reason = ?prior,
            realized_pnl = self.total_realized_pnl,
            "RISK-GAP-01 CRITICAL: the trading safety file could not be written — trading \
             HALTED until a write succeeds"
        );
        true
    }

    /// Ends a halt set by [`Self::halt_safety_state_write_failed`] once the
    /// file is safe again: the halt it covered (if any) is back in force, and
    /// the daily loss is checked before anything can trade. Returns `true`
    /// when there was one to end.
    pub fn clear_safety_state_write_failed(&mut self) -> bool {
        let Some(held) = self.write_failure_halt.take() else {
            return false;
        };
        self.halted = held.prior.is_some();
        self.halt_reason = held.prior;
        self.evaluate_daily_loss_halt();
        true
    }

    /// Test-only accumulator poison — exercises the fail-closed non-finite
    /// arm of `evaluate_daily_loss_halt`, which is structurally unreachable
    /// through the guarded production write paths. Placed AFTER
    /// `trigger_halt` (2026-07-15 merge reconcile): cluster C's
    /// `order_side_wiring_guard` scans the prefix before the FIRST
    /// `#[cfg(test)]` marker, so this attr must not precede the halt fn.
    #[cfg(test)]
    // FINANCIAL-TEST-EXEMPT: test-only fault-injection helper
    pub(crate) fn poison_realized_pnl_for_test(&mut self, value: f64) {
        self.total_realized_pnl = value;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)] // APPROVED: test-only arithmetic
mod tests {
    use super::*;
    use crate::risk::types::RiskBreach;

    #[test]
    fn a_poisoned_book_is_refused_at_the_pre_trade_gate_not_approved() {
        // The asymmetry this closes: `evaluate_daily_loss_halt` has explicitly
        // handled non-finite P&L since 2026-07-14, with a comment stating the
        // reason — "`NaN < 0.0` is false, so treating it as 'no loss' would
        // silently bypass the halt". `check_order` computed the SAME value
        // from the SAME helper and asked the SAME question with no such arm.
        //
        // So on the one path whose output is a live order, a poisoned
        // accumulator read as "no loss" and the order was APPROVED.
        let mut engine = make_engine();
        engine.total_realized_pnl = f64::NAN;

        let result = engine.check_order(1001, 1);
        assert!(
            matches!(
                result,
                RiskCheck::Rejected {
                    breach: RiskBreach::MaxDailyLossExceeded,
                    ..
                }
            ),
            "a NaN book must REFUSE the order, got {result:?}"
        );
        assert!(engine.is_halted(), "and must halt, not merely refuse once");
        assert_eq!(engine.total_rejections(), 1);
    }

    #[test]
    fn infinite_loss_is_refused_too_not_only_nan() {
        // -inf is the other non-finite shape and reaches the same helper. It
        // happens to pass the `< 0.0 && >= max_loss` test on its own, so it
        // would halt anyway — asserted so a future edit that reorders the arms
        // cannot leave it silently on the approving side.
        let mut engine = make_engine();
        engine.total_realized_pnl = f64::NEG_INFINITY;
        assert!(matches!(
            engine.check_order(1001, 1),
            RiskCheck::Rejected { .. }
        ));

        // +inf is the dangerous one: a fictitious infinite PROFIT. Without the
        // finite arm it is not a loss, not over any threshold, and trades.
        let mut engine = make_engine();
        engine.total_realized_pnl = f64::INFINITY;
        assert!(
            matches!(engine.check_order(1001, 1), RiskCheck::Rejected { .. }),
            "an infinite phantom PROFIT must not be allowed to trade"
        );
    }

    #[test]
    fn both_daily_loss_paths_carry_the_finite_guard() {
        // The two arms were written to never drift and drifted anyway, for a
        // month, silently — because nothing compared them. A behavioural pin
        // rather than a source scan: each path is driven with the same
        // poisoned book and must reach the same verdict.
        //
        // Reverting either arm fails here, whichever one it is.
        let mut a = make_engine();
        a.total_realized_pnl = f64::NAN;
        let order_path_refused = matches!(a.check_order(1001, 1), RiskCheck::Rejected { .. });

        let mut b = make_engine();
        b.total_realized_pnl = f64::NAN;
        let halt_path_halted = b.evaluate_daily_loss_halt();

        assert_eq!(
            order_path_refused, halt_path_halted,
            "the pre-trade gate and the halt evaluator disagree about a poisoned book"
        );
        assert!(order_path_refused, "and both must fail CLOSED, not open");
    }

    fn make_engine() -> RiskEngine {
        // 2% max daily loss, 100 lots max per instrument, 10L capital
        RiskEngine::new(2.0, 100, 1_000_000.0)
    }

    /// The full walk the running total replaced, kept so the tests can check
    /// the two agree. O(open).
    fn unrealized_by_walk(engine: &RiskEngine) -> f64 {
        let mut total = 0.0_f64;
        for key in &engine.non_flat {
            // The index can only contain keys the map has, and only while they
            // are non-flat — both invariants are maintained at the single
            // mutation site. A miss here would mean the index drifted, so it
            // is skipped rather than defaulted: a fabricated zero would feed
            // the daily-loss halt a number no position produced.
            let Some(pos) = engine.positions.get(key) else {
                continue;
            };
            if pos.net_lots == 0 {
                continue;
            }
            // Composite-key lookup (I-P1-11): each leg is priced with ITS OWN
            // segment's mark. Keyed on the bare id, a same-id/different-segment
            // instrument supplied the mark here and fabricated the unrealized
            // P&L that the daily-loss auto-halt reads.
            if let Some(&market_price) = engine.market_prices.get(key) {
                // Delegates to the ONE per-leg formula
                // (`PositionInfo::unrealized_at`, order-leg-pnl Item 1) —
                // preserves the 2026-07-14 lot-size fix (multiply by the
                // contract lot size; lot_size 0 treated as 1 for pre-fix
                // Default rows and equities).
                let unrealized = pos.unrealized_at(market_price);
                // Defensive finiteness guard: with the lot_size multiplier an
                // ABSURD (finite-but-huge, ~1e307) price could overflow the
                // product to ±inf and poison the total. Conservative-skip,
                // same policy as the missing-market-price arm above —
                // unreachable with real NSE prices (stress-test pinned).
                if unrealized.is_finite() {
                    total += unrealized;
                }
            }
            // Conservative: skip securities without a market price
        }
        total
    }

    #[test]
    fn new_engine_starts_clean() {
        let engine = make_engine();
        assert!(!engine.is_halted());
        assert!(engine.halt_reason().is_none());
        assert_eq!(engine.total_realized_pnl(), 0.0);
        assert_eq!(engine.total_checks(), 0);
        assert_eq!(engine.total_rejections(), 0);
        assert_eq!(engine.open_position_count(), 0);
    }

    /// The index and the map must agree after every reachable transition.
    ///
    /// Written as a re-derivation rather than a hand-listed expectation: it
    /// recomputes what `non_flat` SHOULD be straight from `positions` and
    /// compares. A hardcoded expected set would still pass if both the fix and
    /// the test shared a wrong idea of the transitions.
    fn assert_index_matches_map(engine: &RiskEngine, at: &str) {
        let derived: HashSet<PositionKey> = engine
            .positions
            .iter()
            .filter(|(_, p)| p.net_lots != 0)
            .map(|(k, _)| *k)
            .collect();
        assert_eq!(
            engine.non_flat, derived,
            "non_flat index drifted from positions at: {at}"
        );
        // The bare-sid index is re-derived the same way, for the same reason:
        // it is maintained incrementally from a delta, so a wrong delta would
        // agree with a hand-listed expectation but not with the map.
        let mut derived_by_sid: HashMap<u64, i64> = HashMap::new();
        for (&(security_id, _), pos) in &engine.positions {
            *derived_by_sid.entry(security_id).or_insert(0) += i64::from(pos.net_lots);
        }
        assert_eq!(
            engine.by_sid, derived_by_sid,
            "by_sid index drifted from positions at: {at}"
        );
        // Key sets must match exactly, flat rows included — the reconcile's
        // union is built from `tracked_security_ids`, so a missing key there is
        // a position the reconcile silently stops checking.
        let sid_keys: HashSet<u64> = engine.positions.keys().map(|&(s, _)| s).collect();
        let index_keys: HashSet<u64> = engine.by_sid.keys().copied().collect();
        assert_eq!(
            index_keys, sid_keys,
            "by_sid key set drifted from positions at: {at}"
        );
        assert_eq!(
            engine.open_position_count(),
            derived.len(),
            "open_position_count reads the index, so it drifts with it: {at}"
        );
    }

    #[test]
    fn non_flat_index_tracks_open_close_reverse_and_reset() {
        // Every transition `net_lots` can make, in one sequence: open, add,
        // partial close, full close (-> FLAT, the case the whole index exists
        // for), reopen, and reverse THROUGH zero (which must stay indexed, not
        // be mistaken for a close).
        let mut engine = make_engine();
        assert_index_matches_map(&engine, "fresh");

        engine.record_fill(1001, 10, 100.0, 25);
        assert_eq!(engine.open_position_count(), 1);
        assert_index_matches_map(&engine, "opened");

        engine.record_fill(1001, 5, 101.0, 25);
        assert_index_matches_map(&engine, "added");

        engine.record_fill(1001, -5, 102.0, 25);
        assert_index_matches_map(&engine, "partially closed");

        // FLAT. The row REMAINS in `positions` (it carries realized_pnl and
        // `position_security_ids` promises flat rows) but must leave the index
        // — that divergence is the entire point.
        engine.record_fill(1001, -10, 103.0, 25);
        assert_eq!(engine.open_position_count(), 0, "flat is not open");
        assert!(
            engine.position(1001).is_some(),
            "the flat ROW must survive — it carries realized P&L"
        );
        assert_index_matches_map(&engine, "closed flat");

        engine.record_fill(1001, 3, 104.0, 25);
        assert_index_matches_map(&engine, "reopened");

        // Long 3 -> short 4: passes through zero without ever BEING zero.
        engine.record_fill(1001, -7, 105.0, 25);
        assert_eq!(engine.net_lots_for(1001), -4);
        assert_eq!(engine.open_position_count(), 1, "reversed, still open");
        assert_index_matches_map(&engine, "reversed through zero");

        // A rejected fill must not move the index either.
        engine.record_fill(1001, 1, f64::NAN, 25);
        assert_index_matches_map(&engine, "after a rejected fill");
        engine.record_fill(1001, 0, 106.0, 25);
        assert_index_matches_map(&engine, "after a zero-lot no-op");

        engine.reset_daily();
        assert_eq!(engine.open_position_count(), 0);
        assert_index_matches_map(&engine, "after reset_daily");
    }

    /// The COMPLEXITY pin, and the reason it is a source scan.
    ///
    /// My first attempt at this pinned behaviour instead: trade 200 instruments
    /// closed, one open, assert `open_position_count() == 1`. It passed — and
    /// then it ALSO passed when both readers were reverted to walking
    /// `positions`, because the O(n) scan returns the same correct 1. A
    /// complexity fix whose test is satisfied by the slow version is not a
    /// test of the fix; it is a test of arithmetic that was never in doubt.
    ///
    /// Counting iterations from outside is not possible here without adding an
    /// instrument to production code purely to be measured. So this asserts on
    /// the SHAPE, the way this repo's other complexity ratchets do — the two
    /// readers must reach the index, and must not reach the map.
    #[test]
    fn the_two_hot_readers_iterate_the_index_and_not_the_whole_map() {
        let src = include_str!("engine.rs");
        let marker = concat!("#[cfg(", "test)]");
        let production = src.split(marker).next().unwrap_or(src);

        let unrealized = production
            .split(concat!("pub ", "fn total_unrealized_pnl"))
            .nth(1)
            .and_then(|s| s.split("\n    ///").next())
            .expect("total_unrealized_pnl must exist");
        // Audit PR18 (2026-10-11): the reader went from O(open) to O(1). It
        // must return the running total and iterate nothing at all; the
        // walk lives only in the test module (`unrealized_by_walk`).
        assert!(
            unrealized.contains("self.unrealized_total"),
            "total_unrealized_pnl must return the running total kept by \
             refresh_unrealized. It sits on the order decision path via \
             check_order -> daily_loss_state. Found:\n{unrealized}"
        );
        assert!(
            !unrealized.contains("for ")
                && !unrealized.contains(".iter")
                && !unrealized.contains(".values"),
            "total_unrealized_pnl must not walk any map:\n{unrealized}"
        );
        let refresh_calls = production.matches("self.refresh_unrealized(key)").count();
        assert_eq!(
            refresh_calls, 3,
            "the running total is moved at exactly the three places an input to \
             unrealized_at changes: record_fill_in_segment (the row), \
             update_market_price_in_segment (the mark) and the restart restore \
             (the marks put back, once at boot). A fourth mutation site \
             of positions or market_prices must call it too."
        );

        let count = production
            .split(concat!("pub ", "fn open_position_count"))
            .nth(1)
            .and_then(|s| s.split("\n    ///").next())
            .expect("open_position_count must exist");
        assert!(
            count.contains("self.non_flat.len()"),
            "open_position_count IS the index length — an O(n) filter+count \
             returns the same number and hides the regression. Found:\n{count}"
        );
    }

    #[test]
    fn unrealized_pnl_does_not_walk_positions_closed_earlier_today() {
        // The decision-path cost. 200 instruments traded and closed, one still
        // open: `total_unrealized_pnl` must visit ONE row, not 201. The index
        // length is the observable proxy — if the fix regresses to walking
        // `positions`, this count is 201 and the assertion names it.
        let mut engine = make_engine();
        for sid in 0..200_u64 {
            engine.record_fill(sid, 1, 100.0, 1);
            engine.record_fill(sid, -1, 100.0, 1); // closed, now flat
        }
        engine.record_fill(9_999, 4, 50.0, 1); // the only open one
        engine.update_market_price(9_999, 60.0);

        assert_eq!(engine.positions.len(), 201, "every row is still retained");
        assert_eq!(
            engine.open_position_count(),
            1,
            "but only one is OPEN — this is what unrealized P&L iterates"
        );
        // And the number itself is unchanged by the optimisation: 4 lots,
        // lot_size 1, 50 -> 60.
        assert!((engine.total_unrealized_pnl() - 40.0).abs() < 1e-9);
    }

    fn assert_running_total_matches_walk(engine: &RiskEngine, context: &str) {
        let running = engine.total_unrealized_pnl();
        let walked = unrealized_by_walk(engine);
        assert!(
            (running - walked).abs() <= 1e-6 * walked.abs().max(1.0),
            "{context}: running unrealized total {running} drifted from the walk {walked}"
        );
        assert!(
            engine
                .unrealized_by_key
                .keys()
                .all(|key| engine.non_flat.contains(key)),
            "{context}: a contribution is held for a key that is not open"
        );
    }

    #[test]
    fn running_unrealized_total_follows_fills_marks_closes_and_reset() {
        let mut engine = make_engine();
        let nse = ExchangeSegment::NseFno;
        let idx = ExchangeSegment::IdxI;
        // No mark yet: conservative zero.
        engine.record_fill_in_segment(7, nse, 2, 100.0, 25);
        assert_eq!(engine.total_unrealized_pnl(), 0.0);
        // Mark arrives: (110 - 100) * 2 * 25 = 500.
        engine.update_market_price_in_segment(7, nse, 110.0);
        assert!((engine.total_unrealized_pnl() - 500.0).abs() < 1e-9);
        // Same id, other segment, short 1 lot at 50 marked 40: +10.
        engine.record_fill_in_segment(7, idx, -1, 50.0, 1);
        engine.update_market_price_in_segment(7, idx, 40.0);
        assert!((engine.total_unrealized_pnl() - 510.0).abs() < 1e-9);
        // A mark for an instrument we do not hold changes nothing.
        engine.update_market_price_in_segment(8, nse, 999.0);
        assert!((engine.total_unrealized_pnl() - 510.0).abs() < 1e-9);
        // A refused mark keeps the last good one.
        engine.update_market_price_in_segment(7, nse, f64::NAN);
        assert!((engine.total_unrealized_pnl() - 510.0).abs() < 1e-9);
        // Closing the NSE_FNO leg removes its contribution.
        engine.record_fill_in_segment(7, nse, -2, 110.0, 25);
        assert!((engine.total_unrealized_pnl() - 10.0).abs() < 1e-9);
        // Closing the last leg leaves exactly zero, not rounding residue.
        engine.record_fill_in_segment(7, idx, 1, 40.0, 1);
        assert_eq!(engine.total_unrealized_pnl(), 0.0);
        assert!(engine.unrealized_by_key.is_empty());
        // An absurd but finite mark overflows the product: skipped, as the
        // walk skipped it.
        engine.record_fill_in_segment(9, nse, 1, 100.0, 1_000_000);
        engine.update_market_price_in_segment(9, nse, 1e307);
        assert_eq!(engine.total_unrealized_pnl(), 0.0);
        assert_running_total_matches_walk(&engine, "after an overflowing mark");
        // Reset clears the total and the per-key contributions.
        engine.update_market_price_in_segment(9, nse, 101.0);
        assert!(engine.total_unrealized_pnl() > 0.0);
        engine.reset_daily();
        assert_eq!(engine.total_unrealized_pnl(), 0.0);
        assert!(engine.unrealized_by_key.is_empty());
    }

    proptest::proptest! {
        /// The running total equals the full walk after every fill, mark and
        /// reset in a random sequence over a few ids in two segments, so the
        /// O(1) read is the same number the O(open) walk gave the halt.
        #[test]
        fn running_unrealized_total_equals_the_walk_after_every_step(
            ops in proptest::collection::vec(
                (0_u8..10, 0_u64..4, proptest::bool::ANY, -5_i32..=5, 1_u32..500_000, 1_u32..100),
                1..200,
            )
        ) {
            let mut engine = make_engine();
            for (step, (kind, sid, in_index, lots, price_paise, lot_size)) in
                ops.into_iter().enumerate()
            {
                let segment = if in_index { ExchangeSegment::IdxI } else { ExchangeSegment::NseFno };
                let price = f64::from(price_paise) / 100.0;
                match kind {
                    0..=4 => engine.record_fill_in_segment(sid, segment, lots, price, lot_size),
                    5..=8 => engine.update_market_price_in_segment(sid, segment, price),
                    _ => engine.reset_daily(),
                }
                assert_running_total_matches_walk(&engine, &format!("step {step}"));
            }
        }
    }

    #[test]
    fn check_order_approved_within_limits() {
        let mut engine = make_engine();
        let result = engine.check_order(1001, 10);
        assert!(result.is_approved());
        assert_eq!(engine.total_checks(), 1);
    }

    #[test]
    fn check_order_rejected_position_limit() {
        let mut engine = make_engine();
        // Try to buy 101 lots (max is 100)
        let result = engine.check_order(1001, 101);
        assert!(!result.is_approved());
        if let RiskCheck::Rejected { breach, .. } = result {
            assert_eq!(breach, RiskBreach::PositionSizeLimitExceeded);
        }
    }

    #[test]
    fn check_order_with_existing_position() {
        let mut engine = make_engine();
        // Record a fill for 50 lots
        engine.record_fill(1001, 50, 100.0, 25);
        // Try to add 60 more (total would be 110, exceeds 100)
        let result = engine.check_order(1001, 60);
        assert!(!result.is_approved());
    }

    #[test]
    fn check_order_sell_within_limits() {
        let mut engine = make_engine();
        engine.record_fill(1001, 50, 100.0, 25);
        // Selling 30 lots reduces position to 20 — within limits
        let result = engine.check_order(1001, -30);
        assert!(result.is_approved());
    }

    #[test]
    fn manual_halt_rejects_all_orders() {
        let mut engine = make_engine();
        engine.manual_halt();
        assert!(engine.is_halted());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::ManualHalt));

        let result = engine.check_order(1001, 1);
        assert!(!result.is_approved());
    }

    #[test]
    fn reset_halt_allows_trading_again() {
        let mut engine = make_engine();
        engine.manual_halt();
        assert!(engine.is_halted());

        engine.reset_halt();
        assert!(!engine.is_halted());

        let result = engine.check_order(1001, 1);
        assert!(result.is_approved());
    }

    #[test]
    fn record_fill_updates_position() {
        let mut engine = make_engine();
        engine.record_fill(1001, 10, 100.0, 25);
        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 10);
        assert_eq!(pos.avg_entry_price, 100.0);
    }

    #[test]
    fn record_fill_closing_trade_generates_pnl() {
        let mut engine = make_engine();
        // Buy 10 lots at 100
        engine.record_fill(1001, 10, 100.0, 25);
        // Sell 10 lots at 110 → profit = (110-100) * 10 * 25 = 2500
        engine.record_fill(1001, -10, 110.0, 25);

        assert_eq!(engine.total_realized_pnl(), 2500.0);
        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 0);
    }

    #[test]
    fn record_fill_partial_close() {
        let mut engine = make_engine();
        // Buy 10 lots at 100
        engine.record_fill(1001, 10, 100.0, 25);
        // Sell 5 lots at 110 → profit = (110-100) * 5 * 25 = 1250
        engine.record_fill(1001, -5, 110.0, 25);

        assert_eq!(engine.total_realized_pnl(), 1250.0);
        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 5);
        assert_eq!(pos.avg_entry_price, 100.0); // Avg unchanged for remaining
    }

    #[test]
    fn record_fill_adds_to_position() {
        let mut engine = make_engine();
        // Buy 5 lots at 100
        engine.record_fill(1001, 5, 100.0, 25);
        // Buy 5 more lots at 120 → avg = (500 + 600) / 10 = 110
        engine.record_fill(1001, 5, 120.0, 25);

        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 10);
        assert!((pos.avg_entry_price - 110.0).abs() < 0.01);
    }

    #[test]
    fn daily_loss_breach_halts_trading() {
        // 2% of 1_000_000 = 20_000 max loss
        let mut engine = make_engine();
        // Buy 100 lots at 100, lot size 25
        engine.record_fill(1001, 100, 100.0, 25);
        // Sell 100 lots at 92 → loss = (100-92) * 100 * 25 = 20_000
        engine.record_fill(1001, -100, 92.0, 25);

        assert_eq!(engine.total_realized_pnl(), -20_000.0);

        // Next order should be rejected due to max daily loss
        let result = engine.check_order(1002, 1);
        assert!(!result.is_approved());
        assert!(engine.is_halted());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
    }

    #[test]
    fn daily_loss_within_threshold_allows_trading() {
        let mut engine = make_engine();
        // Small loss: (100-99) * 10 * 25 = 250 (well under 20,000 threshold)
        engine.record_fill(1001, 10, 100.0, 25);
        engine.record_fill(1001, -10, 99.0, 25);

        assert_eq!(engine.total_realized_pnl(), -250.0);

        let result = engine.check_order(1002, 1);
        assert!(result.is_approved());
        assert!(!engine.is_halted());
    }

    #[test]
    fn reset_daily_clears_everything() {
        let mut engine = make_engine();
        engine.record_fill(1001, 10, 100.0, 25);
        engine.manual_halt();

        engine.reset_daily();

        assert!(!engine.is_halted());
        assert_eq!(engine.total_realized_pnl(), 0.0);
        assert_eq!(engine.open_position_count(), 0);
        assert_eq!(engine.total_checks(), 0);
        assert_eq!(engine.total_rejections(), 0);
    }

    #[test]
    fn max_daily_loss_amount_correct() {
        let engine = make_engine();
        assert_eq!(engine.max_daily_loss_amount(), 20_000.0); // 2% of 1M
    }

    #[test]
    fn open_position_count() {
        let mut engine = make_engine();
        engine.record_fill(1001, 10, 100.0, 25);
        engine.record_fill(1002, -5, 200.0, 50);
        assert_eq!(engine.open_position_count(), 2);

        // Close one position
        engine.record_fill(1001, -10, 100.0, 25);
        assert_eq!(engine.open_position_count(), 1);
    }

    #[test]
    fn rejection_counter_increments() {
        let mut engine = make_engine();
        engine.manual_halt();

        let _ = engine.check_order(1001, 1);
        let _ = engine.check_order(1002, 1);
        assert_eq!(engine.total_rejections(), 2);
        assert_eq!(engine.total_checks(), 2);
    }

    #[test]
    fn short_position_pnl() {
        let mut engine = make_engine();
        // Short 10 lots at 100
        engine.record_fill(1001, -10, 100.0, 25);
        // Cover at 90 → profit = (100-90) * 10 * 25 = 2500
        engine.record_fill(1001, 10, 90.0, 25);

        assert_eq!(engine.total_realized_pnl(), 2500.0);
    }

    #[test]
    fn zero_lots_order_approved() {
        let mut engine = make_engine();
        let result = engine.check_order(1001, 0);
        assert!(result.is_approved());
    }

    #[test]
    fn multiple_instruments_tracked_independently() {
        let mut engine = make_engine();
        engine.record_fill(1001, 50, 100.0, 25);
        engine.record_fill(1002, 80, 200.0, 50);

        // 1001 can add 50 more (total 100), but 1002 can only add 20 more
        assert!(engine.check_order(1001, 50).is_approved());
        assert!(!engine.check_order(1002, 21).is_approved());
    }

    #[test]
    fn position_for_unknown_security() {
        let engine = make_engine();
        assert!(engine.position(9999).is_none());
    }

    #[test]
    fn test_net_lots_for_long_position() {
        let mut engine = make_engine();
        engine.record_fill(1001, 10, 100.0, 25);
        assert_eq!(engine.net_lots_for(1001), 10);
    }

    #[test]
    fn test_net_lots_for_short_position() {
        let mut engine = make_engine();
        engine.record_fill(1001, -5, 200.0, 50);
        assert_eq!(engine.net_lots_for(1001), -5);
    }

    #[test]
    fn test_net_lots_for_flat_position() {
        let mut engine = make_engine();
        engine.record_fill(1001, 10, 100.0, 25);
        engine.record_fill(1001, -10, 110.0, 25);
        assert_eq!(engine.net_lots_for(1001), 0);
    }

    #[test]
    fn test_net_lots_for_unknown_security() {
        let engine = make_engine();
        assert_eq!(engine.net_lots_for(9999), 0);
    }

    // -----------------------------------------------------------------------
    // P&L edge-case tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_position_reversal_long_to_short_pnl() {
        let mut engine = make_engine();
        // Buy 10 at 100
        engine.record_fill(1001, 10, 100.0, 25);
        // Sell 15 at 110 → closes 10 long, opens 5 short
        engine.record_fill(1001, -15, 110.0, 25);

        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, -5);
        // Realized P&L from closing 10 long: (110-100)*10*25 = 2500
        assert!((pos.realized_pnl - 2500.0).abs() < 0.01);
        // New short entry price = 110.0
        assert!((pos.avg_entry_price - 110.0).abs() < 0.01);
    }

    #[test]
    fn test_position_reversal_short_to_long_pnl() {
        let mut engine = make_engine();
        // Sell 10 at 200
        engine.record_fill(1001, -10, 200.0, 50);
        // Buy 15 at 180 → closes 10 short, opens 5 long
        engine.record_fill(1001, 15, 180.0, 50);

        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 5);
        // Realized P&L from closing 10 short: (200-180)*10*50 = 10000
        assert!((pos.realized_pnl - 10000.0).abs() < 0.01);
        // New long entry price = 180.0
        assert!((pos.avg_entry_price - 180.0).abs() < 0.01);
    }

    #[test]
    fn test_weighted_avg_entry_many_fills() {
        let mut engine = make_engine();
        // 5 incremental buys at different prices
        engine.record_fill(1001, 2, 100.0, 25);
        engine.record_fill(1001, 3, 110.0, 25);
        engine.record_fill(1001, 5, 120.0, 25);
        engine.record_fill(1001, 4, 130.0, 25);
        engine.record_fill(1001, 6, 140.0, 25);

        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 20);
        // Weighted avg = (2*100 + 3*110 + 5*120 + 4*130 + 6*140) / 20
        //              = (200 + 330 + 600 + 520 + 840) / 20
        //              = 2490 / 20 = 124.5
        let expected = 124.5;
        assert!((pos.avg_entry_price - expected).abs() < 0.01);
    }

    #[test]
    fn test_close_and_reopen_same_instrument() {
        let mut engine = make_engine();
        // Open long
        engine.record_fill(1001, 10, 100.0, 25);
        // Close long → realized = (120-100)*10*25 = 5000
        engine.record_fill(1001, -10, 120.0, 25);

        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 0);
        assert!((pos.realized_pnl - 5000.0).abs() < 0.01);

        // Reopen same instrument at new price
        engine.record_fill(1001, 5, 200.0, 25);

        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 5);
        assert!((pos.avg_entry_price - 200.0).abs() < 0.01);
        // Old realized P&L persists on the position
        assert!((pos.realized_pnl - 5000.0).abs() < 0.01);
    }

    #[test]
    fn test_short_loss_calculation() {
        let mut engine = make_engine();
        // Short 10 at 100
        engine.record_fill(1001, -10, 100.0, 25);
        // Cover at 110 → loss = (100-110)*10*25 = -2500
        engine.record_fill(1001, 10, 110.0, 25);

        assert!((engine.total_realized_pnl() - (-2500.0)).abs() < 0.01);
        let pos = engine.position(1001).unwrap();
        assert!((pos.realized_pnl - (-2500.0)).abs() < 0.01);
    }

    #[test]
    fn test_multiple_instruments_pnl_independent() {
        let mut engine = make_engine();
        // Instrument A: buy 10 at 100, sell 10 at 120 → profit 5000
        engine.record_fill(1001, 10, 100.0, 25);
        engine.record_fill(1001, -10, 120.0, 25);
        // Instrument B: sell 5 at 200, cover at 180 → profit 5000
        engine.record_fill(2002, -5, 200.0, 25);
        engine.record_fill(2002, 5, 180.0, 25);

        let pos_a = engine.position(1001).unwrap();
        let pos_b = engine.position(2002).unwrap();

        // Each instrument tracks its own realized P&L
        assert!((pos_a.realized_pnl - 5000.0).abs() < 0.01);
        assert!((pos_b.realized_pnl - 2500.0).abs() < 0.01);

        // Total is the sum
        assert!((engine.total_realized_pnl() - 7500.0).abs() < 0.01);
    }

    #[test]
    fn test_reset_daily_then_new_fills() {
        let mut engine = make_engine();
        // Fill, halt
        engine.record_fill(1001, 10, 100.0, 25);
        engine.manual_halt();
        assert!(engine.is_halted());
        assert_eq!(engine.open_position_count(), 1);

        // Reset daily
        engine.reset_daily();
        assert!(!engine.is_halted());
        assert_eq!(engine.total_realized_pnl(), 0.0);
        assert_eq!(engine.open_position_count(), 0);
        assert_eq!(engine.total_checks(), 0);
        assert_eq!(engine.total_rejections(), 0);

        // Fill again — everything starts fresh
        engine.record_fill(2002, 5, 200.0, 25);
        let pos = engine.position(2002).unwrap();
        assert_eq!(pos.net_lots, 5);
        assert!((pos.avg_entry_price - 200.0).abs() < 0.01);
        assert!((pos.realized_pnl).abs() < 0.01);
        // Old instrument should be gone
        assert!(engine.position(1001).is_none());
    }

    #[test]
    fn test_exact_max_lots_boundary() {
        let mut engine = make_engine();
        // Buy exactly 100 lots (the max)
        engine.record_fill(1001, 100, 100.0, 25);
        // check_order with 0 more → approved (100 + 0 = 100, not exceeding)
        assert!(engine.check_order(1001, 0).is_approved());
        // Buy 1 more → rejected (100 + 1 = 101 > 100)
        assert!(!engine.check_order(1001, 1).is_approved());
    }

    #[test]
    fn test_negative_lots_short_position_limit() {
        let mut engine = make_engine();
        // Short 100 lots (by selling)
        engine.record_fill(1001, -100, 100.0, 25);
        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, -100);

        // Try to short 1 more → net = -101, abs = 101 > 100 → rejected
        assert!(!engine.check_order(1001, -1).is_approved());
        // Covering (buying) should still be allowed
        assert!(engine.check_order(1001, 1).is_approved());
    }

    #[test]
    fn test_fill_at_zero_price_no_nan() {
        // S1 (fix-round 2026-07-14): a 0.0-price fill is now REJECTED
        // outright (mirror of update_market_price) — previously it was
        // folded with avg_entry 0.0. Either way: no NaN anywhere.
        let mut engine = make_engine();
        engine.record_fill(1001, 5, 0.0, 25);
        assert!(
            engine.position(1001).is_none(),
            "zero-price fill must be rejected, never booked"
        );
        assert!(!engine.total_realized_pnl().is_nan());
    }

    #[test]
    fn test_fill_at_very_large_price() {
        // Wave-31: fills above `MAX_PLAUSIBLE_MARK_PRICE` are rejected outright
        // (mirroring `update_market_price`), while fills at the inclusive
        // plausibility ceiling still book cleanly without overflow.
        let mut engine = make_engine();
        engine.record_fill(1001, 1, f64::MAX / 2.0, 25);
        assert!(
            engine.position(1001).is_none(),
            "implausibly large fill price (f64::MAX / 2.0) must be rejected"
        );
        assert!(engine.total_realized_pnl().is_finite());

        let max_plausible = RiskEngine::MAX_PLAUSIBLE_MARK_PRICE;
        engine.record_fill(1001, 1, max_plausible, 25);

        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 1);
        assert!((pos.avg_entry_price - max_plausible).abs() < 1.0);
        assert!(pos.avg_entry_price.is_finite());
    }

    #[test]
    fn test_partial_close_avg_entry_unchanged() {
        let mut engine = make_engine();
        // Buy 20 at 100
        engine.record_fill(1001, 20, 100.0, 25);
        // Sell 10 at 150 → partial close, remaining 10 still at avg 100.0
        engine.record_fill(1001, -10, 150.0, 25);

        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 10);
        assert!((pos.avg_entry_price - 100.0).abs() < 0.01);
        // Realized = (150-100)*10*25 = 12500
        assert!((pos.realized_pnl - 12500.0).abs() < 0.01);
    }

    #[test]
    fn test_halt_persists_across_checks() {
        let mut engine = make_engine();
        engine.manual_halt();

        // 100 consecutive check_order calls all rejected
        for i in 0..100 {
            let result = engine.check_order(1001 + i, 1);
            assert!(!result.is_approved());
        }
        assert!(engine.is_halted());
        assert_eq!(engine.total_rejections(), 100);
    }

    #[test]
    fn test_pnl_accumulates_across_instruments() {
        let mut engine = make_engine();

        // Instrument 1: buy 10 at 100, sell at 110 → (110-100)*10*25 = 2500
        engine.record_fill(1001, 10, 100.0, 25);
        engine.record_fill(1001, -10, 110.0, 25);

        // Instrument 2: sell 5 at 200, cover at 190 → (200-190)*5*25 = 1250
        engine.record_fill(2002, -5, 200.0, 25);
        engine.record_fill(2002, 5, 190.0, 25);

        // Instrument 3: buy 8 at 50, sell at 45 → (45-50)*8*25 = -1000
        engine.record_fill(3003, 8, 50.0, 25);
        engine.record_fill(3003, -8, 45.0, 25);

        // Total = 2500 + 1250 + (-1000) = 2750
        assert!((engine.total_realized_pnl() - 2750.0).abs() < 0.01);

        // Verify individual positions
        let pos1 = engine.position(1001).unwrap();
        assert!((pos1.realized_pnl - 2500.0).abs() < 0.01);
        let pos2 = engine.position(2002).unwrap();
        assert!((pos2.realized_pnl - 1250.0).abs() < 0.01);
        let pos3 = engine.position(3003).unwrap();
        assert!((pos3.realized_pnl - (-1000.0)).abs() < 0.01);
    }

    // -----------------------------------------------------------------------
    // trigger_halt idempotency
    // -----------------------------------------------------------------------

    #[test]
    fn test_trigger_halt_idempotent() {
        let mut engine = make_engine();

        // First halt
        engine.manual_halt();
        assert!(engine.is_halted());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::ManualHalt));

        // A real breach takes the place of the owner's stop, so a resume
        // cannot end it (2026-12-24: the breach used to be dropped).
        engine.trigger_halt(RiskBreach::MaxDailyLossExceeded);
        assert!(engine.is_halted());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));

        // Nothing changes the reason or state after that (first breach wins).
        let revision = engine.state_revision();
        engine.trigger_halt(RiskBreach::PositionCapacityExhausted);
        engine.manual_halt();
        assert!(engine.is_halted());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
        assert_eq!(engine.state_revision(), revision);
    }

    /// Regression (2026-12-24): the loss limit crossed while another stop was
    /// on, and a price that came back, left nothing behind once that stop
    /// ended, so new trades could start the same day.
    #[test]
    fn test_regression_a_loss_crossed_under_another_stop_still_halts_after_it_ends() {
        // (the owner's stop, a failed file write)
        for (owner, file) in [(true, false), (false, true), (true, true)] {
            let fires = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let last_reason = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let mut engine = make_engine();
            // 1 lot of 75 at 400; the limit is 20,000.
            engine.record_fill(1001, 1, 400.0, 75);
            if owner {
                engine.manual_halt();
            }
            if file {
                assert!(engine.halt_safety_state_write_failed());
            }
            engine.set_alert_sink(Box::new(CountingSink {
                fires: std::sync::Arc::clone(&fires),
                last_reason: std::sync::Arc::clone(&last_reason),
            }));
            assert!(
                engine.evaluate_daily_loss_halt(),
                "halted, inside the limit"
            );
            let revision = engine.state_revision();
            engine.update_market_price(1001, 100.0); // -22,500
            for _ in 0..3 {
                assert!(engine.evaluate_daily_loss_halt());
            }
            assert_eq!(engine.state_revision(), revision + 1, "saved once");
            assert_eq!(
                engine.snapshot_safety_state().halt_reason,
                Some(RiskBreach::MaxDailyLossExceeded),
                "and it survives a restart"
            );
            engine.update_market_price(1001, 399.0); // back inside the limit
            assert!(!engine.daily_loss_limit_broken());
            assert_eq!(engine.clear_safety_state_write_failed(), file);
            assert!(!engine.release_manual_halt(), "a resume ends no loss halt");
            engine.evaluate_daily_loss_halt();
            assert!(engine.is_halted(), "owner={owner} file={file}");
            assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
            assert!(!engine.check_order(1002, 1).is_approved());
            assert_eq!(fires.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(
                *last_reason
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                "MaxDailyLossExceeded"
            );
            engine.reset_daily();
            assert!(!engine.is_halted(), "it ends with the day");
        }
    }

    #[test]
    fn test_daily_loss_halt_then_manual_halt_keeps_first_reason() {
        let mut engine = make_engine();

        // Trigger daily loss breach first
        engine.record_fill(1001, 100, 100.0, 25);
        engine.record_fill(1001, -100, 92.0, 25); // -20,000 loss
        let _ = engine.check_order(1002, 1); // This triggers halt

        assert!(engine.is_halted());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));

        // Manual halt on top — first reason should persist
        engine.manual_halt();
        assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
    }

    // -----------------------------------------------------------------------
    // NaN price rejection
    // -----------------------------------------------------------------------

    #[test]
    fn test_nan_price_rejected() {
        let mut engine = make_engine();
        engine.update_market_price(1001, f64::NAN);
        // NaN should NOT be stored
        assert!(
            !engine
                .market_prices
                .contains_key(&(1001, LEGACY_DEFAULT_SEGMENT))
        );
    }

    #[test]
    fn test_infinity_price_rejected() {
        let mut engine = make_engine();
        engine.update_market_price(1001, f64::INFINITY);
        assert!(
            !engine
                .market_prices
                .contains_key(&(1001, LEGACY_DEFAULT_SEGMENT))
        );
    }

    #[test]
    fn test_negative_infinity_price_rejected() {
        let mut engine = make_engine();
        engine.update_market_price(1001, f64::NEG_INFINITY);
        assert!(
            !engine
                .market_prices
                .contains_key(&(1001, LEGACY_DEFAULT_SEGMENT))
        );
    }

    #[test]
    fn test_zero_price_rejected() {
        let mut engine = make_engine();
        engine.update_market_price(1001, 0.0);
        assert!(
            !engine
                .market_prices
                .contains_key(&(1001, LEGACY_DEFAULT_SEGMENT))
        );
    }

    #[test]
    fn test_negative_price_rejected() {
        let mut engine = make_engine();
        engine.update_market_price(1001, -1.0);
        assert!(
            !engine
                .market_prices
                .contains_key(&(1001, LEGACY_DEFAULT_SEGMENT))
        );
    }

    #[test]
    fn test_valid_price_accepted() {
        let mut engine = make_engine();
        engine.update_market_price(1001, 100.0);
        assert_eq!(
            *engine
                .market_prices
                .get(&(1001, LEGACY_DEFAULT_SEGMENT))
                .unwrap(),
            100.0
        );
    }

    // -----------------------------------------------------------------------
    // Position reversal at exact zero boundary
    // -----------------------------------------------------------------------

    #[test]
    fn test_position_reversal_through_exact_zero() {
        let mut engine = make_engine();

        // Buy 10 lots at 100
        engine.record_fill(1001, 10, 100.0, 25);
        assert_eq!(engine.position(1001).unwrap().net_lots, 10);

        // Sell exactly 10 lots at 110 → position goes to zero
        engine.record_fill(1001, -10, 110.0, 25);
        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 0);
        assert!((pos.avg_entry_price - 0.0).abs() < f64::EPSILON);
        assert!((pos.realized_pnl - 2500.0).abs() < 0.01); // (110-100)*10*25

        // Immediately re-enter in opposite direction
        engine.record_fill(1001, -5, 115.0, 25);
        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, -5);
        assert!((pos.avg_entry_price - 115.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_position_reversal_through_zero_short_to_long() {
        let mut engine = make_engine();

        // Short 10 lots at 200
        engine.record_fill(1001, -10, 200.0, 50);

        // Buy 10 to close → net_lots = 0
        engine.record_fill(1001, 10, 190.0, 50);
        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 0);
        assert!((pos.avg_entry_price - 0.0).abs() < f64::EPSILON);

        // Buy 3 more → new long position
        engine.record_fill(1001, 3, 180.0, 50);
        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 3);
        assert!((pos.avg_entry_price - 180.0).abs() < f64::EPSILON);
    }

    // -----------------------------------------------------------------------
    // Unrealized P&L calculation edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn test_unrealized_pnl_with_no_market_price() {
        let mut engine = make_engine();
        engine.record_fill(1001, 10, 100.0, 25);
        // No market price set → conservative: unrealized = 0
        assert!((engine.total_unrealized_pnl() - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_unrealized_pnl_with_market_price() {
        let mut engine = make_engine();
        engine.record_fill(1001, 10, 100.0, 25);
        engine.update_market_price(1001, 110.0);
        // 2026-07-14 fix (order-runtime dry-run PR): unrealized now multiplies
        // by lot_size, symmetric with realized P&L. Before this fix the pinned
        // value here was 100.0 (per-lot) — a 25x understatement that would
        // have hollowed out the daily-loss halt on options.
        // unrealized = 10 * (110 - 100) * 25 = 2500
        assert!((engine.total_unrealized_pnl() - 2500.0).abs() < f64::EPSILON);
    }

    /// 2026-07-14 asserting test for the lot_size fix: realized and
    /// unrealized P&L must use the SAME contract multiplier.
    #[test]
    fn test_unrealized_pnl_multiplies_lot_size() {
        let mut engine = make_engine();
        // Long 4 lots at 100 with lot_size 75 (BANKNIFTY-class contract).
        engine.record_fill(2001, 4, 100.0, 75);
        engine.update_market_price(2001, 90.0);
        // unrealized = 4 * (90 - 100) * 75 = -3000
        assert!((engine.total_unrealized_pnl() - (-3000.0)).abs() < f64::EPSILON);
        // Close at the same 90 → realized must equal the prior unrealized.
        engine.record_fill(2001, -4, 90.0, 75);
        assert!((engine.total_realized_pnl() - (-3000.0)).abs() < f64::EPSILON);
        assert!((engine.total_unrealized_pnl() - 0.0).abs() < f64::EPSILON);
    }

    /// 2026-07-14: mark-to-market halt evaluation between signals — a
    /// drawdown with NO new order must now halt via
    /// `evaluate_daily_loss_halt` (previously only `check_order` evaluated
    /// the threshold).
    #[test]
    fn test_evaluate_daily_loss_halt_boundary() {
        // 2% of 1_000_000 = 20_000 max loss.
        let mut engine = make_engine();
        // Long 8 lots at 100, lot_size 25.
        engine.record_fill(1001, 8, 100.0, 25);
        // Mark just above the loss boundary: 8 * (0.05 - 100)… use exact
        // arithmetic — loss = 8 * (mark - 100) * 25; boundary at -20_000
        // needs mark = 0. Use a bigger position instead: 100 lots.
        engine.record_fill(1001, 92, 100.0, 25); // now 100 lots @ 100
        // Loss just BELOW threshold: 100 * (92.01 - 100) * 25 = -19_975
        engine.update_market_price(1001, 92.01);
        assert!(
            !engine.evaluate_daily_loss_halt(),
            "below the threshold must not halt"
        );
        assert!(!engine.is_halted());
        // Loss exactly AT threshold: 100 * (92 - 100) * 25 = -20_000
        engine.update_market_price(1001, 92.0);
        assert!(
            engine.evaluate_daily_loss_halt(),
            "at the inclusive boundary the mark-to-market halt must fire"
        );
        assert!(engine.is_halted());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
        // Idempotent: once halted, stays halted (returns true, no re-trigger).
        assert!(engine.evaluate_daily_loss_halt());
    }

    // -----------------------------------------------------------------------
    // reset_halt when not halted is a no-op
    // -----------------------------------------------------------------------

    #[test]
    fn test_reset_halt_when_not_halted_is_noop() {
        let mut engine = make_engine();
        assert!(!engine.is_halted());
        engine.reset_halt();
        assert!(!engine.is_halted());
        assert!(engine.halt_reason().is_none());
    }

    // -----------------------------------------------------------------------
    // Halt idempotency — multiple manual_halt calls
    // -----------------------------------------------------------------------

    /// The owner's resume ends only the owner's stop: a loss halt, a corrupt
    /// file and a failed write stay, also when a stop was pressed over them.
    #[test]
    fn test_release_manual_halt_never_ends_another_cause() {
        let mut e = RiskEngine::new(2.0, 100, 1_000_000.0);
        assert!(!e.release_manual_halt(), "nothing to release");
        e.manual_halt();
        assert!(e.release_manual_halt());
        assert!(!e.is_halted());

        e.trigger_halt(RiskBreach::MaxDailyLossExceeded);
        e.manual_halt();
        assert!(!e.release_manual_halt());
        assert_eq!(e.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));

        let mut e = RiskEngine::new(2.0, 100, 1_000_000.0);
        e.manual_halt();
        e.halt_safety_state_write_failed();
        assert!(e.release_manual_halt(), "the stop held under it is dropped");
        assert!(e.is_halted(), "the failed-write halt stays");
        e.clear_safety_state_write_failed();
        assert!(!e.is_halted(), "and no owner stop comes back");

        let mut e = RiskEngine::new(2.0, 100, 1_000_000.0);
        e.force_halt_corrupt_state();
        e.manual_halt();
        assert!(!e.release_manual_halt());
        assert!(e.is_halted());
    }

    #[test]
    fn test_multiple_manual_halt_calls_idempotent() {
        let mut engine = make_engine();
        engine.manual_halt();
        engine.manual_halt();
        engine.manual_halt();

        assert!(engine.is_halted());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::ManualHalt));
    }

    // -----------------------------------------------------------------------
    // NaN/non-finite price rejection — additional cases
    // -----------------------------------------------------------------------

    #[test]
    fn test_subnormal_price_accepted() {
        let mut engine = make_engine();
        // Very small positive subnormal is finite and positive → accepted
        let subnormal = f64::MIN_POSITIVE;
        engine.update_market_price(1001, subnormal);
        assert_eq!(
            *engine
                .market_prices
                .get(&(1001, LEGACY_DEFAULT_SEGMENT))
                .unwrap(),
            subnormal
        );
    }

    #[test]
    fn test_last_mark_in_segment_is_per_segment_and_none_before_a_mark() {
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        let nse = ExchangeSegment::NseFno;
        assert_eq!(engine.last_mark_in_segment(7, nse), None);
        engine.record_fill_in_segment(7, nse, 1, 100.0, 75);
        engine.update_market_price_in_segment(7, nse, 101.5);
        assert_eq!(engine.last_mark_in_segment(7, nse), Some(101.5));
        assert_eq!(
            engine.last_mark_in_segment(7, ExchangeSegment::BseFno),
            None
        );
        engine.update_market_price_in_segment(7, nse, f64::NAN);
        assert_eq!(engine.last_mark_in_segment(7, nse), Some(101.5));
    }

    #[test]
    fn test_update_market_price_overwrites_previous() {
        let mut engine = make_engine();
        engine.update_market_price(1001, 100.0);
        assert_eq!(
            *engine
                .market_prices
                .get(&(1001, LEGACY_DEFAULT_SEGMENT))
                .unwrap(),
            100.0
        );

        // Update with new valid price
        engine.update_market_price(1001, 200.0);
        assert_eq!(
            *engine
                .market_prices
                .get(&(1001, LEGACY_DEFAULT_SEGMENT))
                .unwrap(),
            200.0
        );

        // Attempt NaN → rejected, old price preserved
        engine.update_market_price(1001, f64::NAN);
        assert_eq!(
            *engine
                .market_prices
                .get(&(1001, LEGACY_DEFAULT_SEGMENT))
                .unwrap(),
            200.0
        );
    }

    // -----------------------------------------------------------------------
    // Position reversal boundary — exact sell-to-zero
    // -----------------------------------------------------------------------

    #[test]
    fn test_position_reversal_exact_zero_boundary_avg_price_resets() {
        let mut engine = make_engine();

        // Buy 10 at 100
        engine.record_fill(1001, 10, 100.0, 25);
        // Sell exactly 10 at 100 → net = 0, avg_entry_price → 0.0
        engine.record_fill(1001, -10, 100.0, 25);

        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, 0);
        assert!((pos.avg_entry_price - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_position_add_to_short_weighted_avg() {
        let mut engine = make_engine();

        // Short 5 at 200
        engine.record_fill(1001, -5, 200.0, 25);
        // Short 5 more at 220 → avg = (5*200 + 5*220) / 10 = 210
        engine.record_fill(1001, -5, 220.0, 25);

        let pos = engine.position(1001).unwrap();
        assert_eq!(pos.net_lots, -10);
        assert!((pos.avg_entry_price - 210.0).abs() < 0.01);
    }

    // -----------------------------------------------------------------------
    // Counter saturation at u64::MAX
    // -----------------------------------------------------------------------

    #[test]
    fn test_total_checks_counter_saturates_at_u64_max() {
        let mut engine = make_engine();
        engine.total_checks = u64::MAX - 1;

        let _ = engine.check_order(1001, 1);
        assert_eq!(engine.total_checks(), u64::MAX);

        // Another check → must saturate, not overflow
        let _ = engine.check_order(1001, 1);
        assert_eq!(engine.total_checks(), u64::MAX);
    }

    #[test]
    fn test_total_rejections_counter_saturates_at_u64_max() {
        let mut engine = make_engine();
        engine.manual_halt();
        engine.total_rejections = u64::MAX - 1;

        let _ = engine.check_order(1001, 1);
        assert_eq!(engine.total_rejections(), u64::MAX);

        // Another rejection → must saturate, not overflow
        let _ = engine.check_order(1001, 1);
        assert_eq!(engine.total_rejections(), u64::MAX);
    }

    // -----------------------------------------------------------------------
    // Unrealized P&L with multiple positions and mixed market prices
    // -----------------------------------------------------------------------

    #[test]
    fn test_unrealized_pnl_skips_closed_positions() {
        let mut engine = make_engine();
        // Open and close position for 1001
        engine.record_fill(1001, 10, 100.0, 25);
        engine.record_fill(1001, -10, 110.0, 25);
        // Set market price for 1001 — but position is closed (net_lots = 0)
        engine.update_market_price(1001, 120.0);

        // Unrealized P&L should be 0 — closed position is skipped
        assert!((engine.total_unrealized_pnl() - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_unrealized_pnl_short_position() {
        let mut engine = make_engine();
        // Short 10 at 200
        engine.record_fill(1001, -10, 200.0, 25);
        engine.update_market_price(1001, 190.0);
        // unrealized = -10 * (190 - 200) * 25 = 2500 (lot_size fix 2026-07-14)
        assert!((engine.total_unrealized_pnl() - 2500.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_total_unrealized_delegation_equivalence() {
        // ONE formula: the engine total must equal Σ per-leg unrealized_at (order-leg-pnl Item 1 pin).
        let mut engine = make_engine();
        engine.record_fill(1001, 2, 100.0, 75);
        engine.record_fill(2002, -3, 200.0, 50);
        engine.update_market_price(1001, 110.0);
        engine.update_market_price(2002, 190.0);

        let manual_sum: f64 = [(1001_u64, 110.0_f64), (2002, 190.0)]
            .iter()
            .map(|&(sid, mark)| {
                engine
                    .position(sid)
                    .map(|p| p.unrealized_at(mark))
                    .unwrap_or(0.0)
            })
            .sum();
        // (110-100)*2*75 = 1500 long + (190-200)*(-3)*50 = 1500 short.
        assert!((manual_sum - 3000.0).abs() < 1e-9);
        assert!((engine.total_unrealized_pnl() - manual_sum).abs() < 1e-9);
    }

    // -----------------------------------------------------------------------
    // Daily loss breach at exact boundary
    // -----------------------------------------------------------------------

    #[test]
    fn test_daily_loss_exact_boundary_halts() {
        // 2% of 1_000_000 = 20_000 max loss
        let mut engine = make_engine();
        // Buy 80 lots at 100, sell at 90 → loss = (100-90)*80*25 = 20_000 (exactly at threshold)
        engine.record_fill(1001, 80, 100.0, 25);
        engine.record_fill(1001, -80, 90.0, 25);

        assert_eq!(engine.total_realized_pnl(), -20_000.0);

        // Next order should be rejected — exactly at threshold means >= max_loss
        let result = engine.check_order(1002, 1);
        assert!(!result.is_approved());
        assert!(engine.is_halted());
    }

    #[test]
    fn test_daily_loss_just_below_boundary_allows() {
        // 2% of 1_000_000 = 20_000 max loss
        let mut engine = make_engine();
        // Loss = (100-90.01)*80*25 = 9.99*80*25 = 19_980 (just below 20_000)
        engine.record_fill(1001, 80, 100.0, 25);
        engine.record_fill(1001, -80, 90.01, 25);

        let pnl = engine.total_realized_pnl();
        assert!(pnl > -20_000.0, "loss must be below threshold");

        let result = engine.check_order(1002, 1);
        assert!(result.is_approved());
        assert!(!engine.is_halted());
    }

    // -----------------------------------------------------------------------
    // Coverage gap-fill: reset_halt when not halted (no-op path)
    // -----------------------------------------------------------------------

    #[test]
    fn test_reset_halt_when_not_halted_is_safe_noop() {
        let mut engine = make_engine();
        assert!(!engine.is_halted());
        // Calling reset_halt when not halted should be a no-op (no panic, no state change)
        engine.reset_halt();
        assert!(!engine.is_halted());
        assert!(engine.halt_reason().is_none());
    }

    #[test]
    fn test_pnl_metrics_exported() {
        let mut engine = make_engine();
        engine.record_fill(1001, 2, 100.0, 25);
        engine.update_market_price(1001, 104.0);
        // Unrealized: 2 lots * 25 qty/lot * (104 - 100) = +200.0
        assert!((engine.total_unrealized_pnl() - 200.0).abs() < 1e-6);
        assert!((engine.total_realized_pnl() - 0.0).abs() < f64::EPSILON);

        // Close half (1 lot) at 106.0 -> realized +150.0, remaining 1 lot unrealized @ 106 -> +150.0.
        engine.record_fill(1001, -1, 106.0, 25);
        engine.update_market_price(1001, 106.0);
        assert!((engine.total_realized_pnl() - 150.0).abs() < 1e-6);
        assert!((engine.total_unrealized_pnl() - 150.0).abs() < 1e-6);
        assert_eq!(engine.net_lots_for(1001), 1);
    }

    // -----------------------------------------------------------------------
    // S1 fix-round (2026-07-14): record_fill finiteness/positivity guards
    // -----------------------------------------------------------------------

    #[test]
    fn test_record_fill_rejects_nonfinite_and_nonpositive_price() {
        let mut engine = make_engine();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -100.0] {
            engine.record_fill(1001, 5, bad, 25);
            assert!(
                engine.position(1001).is_none(),
                "fill at price {bad} must be REJECTED (no position row)"
            );
        }
        // A guarded reject must not disturb an EXISTING position either.
        engine.record_fill(1001, 2, 100.0, 25);
        engine.record_fill(1001, -2, f64::NAN, 25);
        let pos = engine.position(1001).expect("position exists"); // APPROVED: test
        assert_eq!(pos.net_lots, 2, "NaN close must not touch the position");
        assert!(pos.realized_pnl.is_finite());
        assert!(engine.total_realized_pnl().is_finite());
    }

    #[test]
    fn test_record_fill_zero_lots_is_noop() {
        let mut engine = make_engine();
        engine.record_fill(1001, 0, 100.0, 25);
        // A lot_size row may be created-or-not; net effect must be flat + 0 P&L.
        assert_eq!(engine.net_lots_for(1001), 0);
        assert!((engine.total_realized_pnl() - 0.0).abs() < f64::EPSILON);
    }

    /// C12: a raw `lot_size = 0` argument must not zero realized P&L on a
    /// close — the realized product uses the normalized position lot size.
    #[test]
    fn test_record_fill_lot_size_zero_realized_uses_normalized() {
        let mut engine = make_engine();
        engine.record_fill(1001, 4, 100.0, 0);
        engine.record_fill(1001, -4, 110.0, 0);
        // (110-100) × 4 lots × lot_size max(0,1)=1 = 40 — never 0.
        assert!(
            (engine.total_realized_pnl() - 40.0).abs() < f64::EPSILON,
            "realized must use the normalized lot size, got {}",
            engine.total_realized_pnl()
        );
    }

    /// S1 overflow arm: a realized product that overflows to ±inf is skipped
    /// loudly — the accumulator the halt comparison reads stays finite, AND
    /// the engine fails CLOSED with a halt.
    #[test]
    fn test_realized_overflow_skipped_keeps_accumulator_finite() {
        let mut engine = make_engine();
        let key = (1001, LEGACY_DEFAULT_SEGMENT);
        engine.positions.insert(
            key,
            PositionInfo {
                net_lots: 1,
                avg_entry_price: f64::MAX / 2.0,
                realized_pnl: 0.0,
                lot_size: 25,
            },
        );
        engine.non_flat.insert(key);
        engine.by_sid.insert(1001, 1);
        // Closing at a plausible tiny price: pnl_per_lot ≈ -f64::MAX/2; × 25 overflows → -inf
        // → the add is SKIPPED (counted + coded error), accumulator finite, halt latched.
        engine.record_fill(1001, -1, 1.0, 25);
        assert!(
            engine.total_realized_pnl().is_finite(),
            "overflowed realized product must never poison the accumulator"
        );
        assert_eq!(engine.net_lots_for(1001), 0, "position math still applies");
        assert!(engine.is_halted());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
    }

    /// S1 fail-closed arm: a non-finite total P&L HALTS (fail-closed), never
    /// reads as "no loss". Structurally unreachable through guarded writes —
    /// exercised via the test-only poison setter.
    #[test]
    fn test_evaluate_daily_loss_halt_fails_closed_on_nonfinite_pnl() {
        for poison in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut engine = make_engine();
            engine.poison_realized_pnl_for_test(poison);
            assert!(
                engine.evaluate_daily_loss_halt(),
                "non-finite total P&L ({poison}) must fail CLOSED"
            );
            assert!(engine.is_halted());
            assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
        }
    }

    // -----------------------------------------------------------------------
    // M4/F13: the halt fires the alert sink exactly once per episode
    // -----------------------------------------------------------------------

    struct CountingSink {
        fires: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        last_reason: std::sync::Arc<std::sync::Mutex<String>>,
    }

    impl RiskAlertSink for CountingSink {
        fn fire_risk_halt(&self, reason: &'static str) {
            self.fires.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *self
                .last_reason
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = reason.to_string();
        }
    }

    #[test]
    fn test_halt_fires_risk_halt_once_per_episode() {
        let fires = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let last_reason = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let mut engine = make_engine();
        engine.set_alert_sink(Box::new(CountingSink {
            fires: std::sync::Arc::clone(&fires),
            last_reason: std::sync::Arc::clone(&last_reason),
        }));
        // Open 1 lot @400 with lot_size 75, mark to 100 → unrealized
        // -22,500 ≥ the 20,000 threshold (2% of 10L).
        engine.record_fill(1001, 1, 400.0, 75);
        engine.update_market_price(1001, 100.0);
        assert!(engine.evaluate_daily_loss_halt(), "breach must halt");
        assert!(
            engine.evaluate_daily_loss_halt(),
            "second evaluation stays halted"
        );
        assert_eq!(
            fires.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the RiskHalt sink must fire EXACTLY once per halt episode"
        );
        assert_eq!(
            *last_reason
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            "MaxDailyLossExceeded"
        );
    }

    /// C7 companion: the position-sid iterator surfaces every tracked row.
    #[test]
    fn test_position_security_ids_iterates_tracked_rows() {
        let mut engine = make_engine();
        assert_eq!(engine.position_security_ids().count(), 0);
        engine.record_fill(1001, 1, 100.0, 25);
        engine.record_fill(2002, -1, 200.0, 25);
        let mut sids: Vec<u64> = engine.position_security_ids().collect();
        sids.sort_unstable();
        assert_eq!(sids, vec![1001, 2002]);
    }

    // -- 2026-08-22: the per-instrument maps are bounded ---------------------

    /// Fills the positions map to its ceiling using distinct instruments.
    fn fill_to_position_ceiling(engine: &mut RiskEngine) {
        for i in 0..RiskEngine::MAX_TRACKED_POSITIONS as u64 {
            engine.record_fill_in_segment(i, ExchangeSegment::NseFno, 1, 100.0, 1);
        }
    }

    #[test]
    fn position_ceiling_halts_trading_and_still_records_the_fill() {
        // The whole point of choosing a halt over a refusal: the engine must
        // never stop knowing about a position it actually holds. Refusing the
        // fill would leave the book short a leg while orders kept flowing.
        let mut engine = make_engine();
        fill_to_position_ceiling(&mut engine);
        assert!(!engine.is_halted(), "the ceiling itself must not halt");

        let beyond = RiskEngine::MAX_TRACKED_POSITIONS as u64;
        engine.record_fill_in_segment(beyond, ExchangeSegment::NseFno, 3, 250.0, 1);

        assert!(
            engine.is_halted(),
            "a new instrument past the ceiling must halt trading"
        );
        let pos = engine
            .position_in_segment(beyond, ExchangeSegment::NseFno)
            .expect(
                "the fill is recorded even at the ceiling — refusing it would corrupt the book",
            );
        assert_eq!(pos.net_lots, 3);
    }

    #[test]
    fn an_already_tracked_instrument_never_trips_the_position_ceiling() {
        // The check is on the INSERT path only. A full book must keep booking
        // fills for everything it already holds, forever.
        let mut engine = make_engine();
        fill_to_position_ceiling(&mut engine);
        engine.record_fill_in_segment(0, ExchangeSegment::NseFno, 5, 100.0, 1);
        assert!(!engine.is_halted());
        assert_eq!(
            engine
                .position_in_segment(0, ExchangeSegment::NseFno)
                .expect("still tracked")
                .net_lots,
            6
        );
    }

    #[test]
    fn a_mark_for_a_held_position_is_admitted_even_at_the_mark_ceiling() {
        // Refusing this one would freeze the daily-loss halt on a stale price
        // — the exact harm the non-finite arm documents. Held positions always
        // get their mark.
        let mut engine = make_engine();
        for i in 0..RiskEngine::MAX_TRACKED_POSITIONS as u64 {
            engine.update_market_price_in_segment(i, ExchangeSegment::NseFno, 10.0);
        }
        let held = RiskEngine::MAX_TRACKED_POSITIONS as u64 + 1;
        engine.record_fill_in_segment(held, ExchangeSegment::NseFno, 1, 100.0, 1);
        engine.update_market_price_in_segment(held, ExchangeSegment::NseFno, 111.0);

        assert_eq!(
            engine.market_prices.get(&(held, ExchangeSegment::NseFno)),
            Some(&111.0),
            "a mark for an instrument we HOLD must never be refused"
        );
    }

    #[test]
    fn a_mark_for_an_unheld_instrument_is_refused_at_the_ceiling() {
        // Nothing reads it: total_unrealized_pnl iterates positions and looks
        // each key up here, so a mark with no position is dead weight.
        let mut engine = make_engine();
        for i in 0..RiskEngine::MAX_TRACKED_POSITIONS as u64 {
            engine.update_market_price_in_segment(i, ExchangeSegment::NseFno, 10.0);
        }
        let unheld = RiskEngine::MAX_TRACKED_POSITIONS as u64 + 7;
        engine.update_market_price_in_segment(unheld, ExchangeSegment::NseFno, 99.0);

        assert!(
            !engine
                .market_prices
                .contains_key(&(unheld, ExchangeSegment::NseFno)),
            "an unheld instrument's mark is refused once the map is full"
        );
        assert_eq!(
            engine.market_prices.len(),
            RiskEngine::MAX_TRACKED_POSITIONS
        );
    }

    #[test]
    fn the_capacity_bounds_agree_with_every_other_per_instrument_ceiling() {
        // Five ceilings, one number. A per-map figure invented locally is how
        // a fleet of "bounds" ends up disagreeing about what the box holds.
        assert_eq!(RiskEngine::MAX_TRACKED_POSITIONS, 25_000);
    }

    #[test]
    fn the_mark_capacity_warning_is_edge_latched_and_rearms_on_reset() {
        // The map only grows and is only emptied by reset_daily, so once full
        // it stays full — an un-latched warning would fire on every refused
        // mark for the rest of the day.
        let mut engine = make_engine();
        for i in 0..RiskEngine::MAX_TRACKED_POSITIONS as u64 {
            engine.update_market_price_in_segment(i, ExchangeSegment::NseFno, 10.0);
        }
        assert!(!engine.mark_capacity_reported, "not yet refused anything");

        let unheld = RiskEngine::MAX_TRACKED_POSITIONS as u64 + 1;
        engine.update_market_price_in_segment(unheld, ExchangeSegment::NseFno, 5.0);
        assert!(engine.mark_capacity_reported, "the first refusal reports");

        engine.reset_daily();
        assert!(
            !engine.mark_capacity_reported,
            "the daily reset re-arms the latch — a new day gets its own line"
        );
    }

    /// The bare-sid index sums a numeric id across every segment it is held in.
    ///
    /// This is the number the order runtime's reconcile compares against its
    /// two bare-sid inputs. It is deliberately NOT the number any risk decision
    /// reads — a long and a short in different segments sum to zero here while
    /// both positions are genuinely open, which is precisely why the position
    /// limit uses the composite row.
    #[test]
    fn test_net_lots_for_any_segment_sums_across_segments() {
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        engine.record_fill_in_segment(27, ExchangeSegment::IdxI, 3, 100.0, 1);
        engine.record_fill_in_segment(27, ExchangeSegment::NseEquity, -2, 200.0, 1);
        assert_eq!(engine.net_lots_for_in_segment(27, ExchangeSegment::IdxI), 3);
        assert_eq!(
            engine.net_lots_for_in_segment(27, ExchangeSegment::NseEquity),
            -2
        );
        assert_eq!(engine.net_lots_for_any_segment(27), 1, "3 + (-2)");
        assert_eq!(
            engine.net_lots_for_any_segment(999),
            0,
            "an untracked id reads 0, never a panic"
        );
        assert_index_matches_map(&engine, "after a two-segment fill pair");
    }

    /// A close brings the composite row back to flat and the bare-sid sum with
    /// it — the index is a running delta, so a missed decrement would show up
    /// here as a phantom position the reconcile would then report forever.
    #[test]
    fn test_net_lots_for_any_segment_returns_to_zero_on_a_full_close() {
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        engine.record_fill_in_segment(640, ExchangeSegment::NseFno, 5, 100.0, 25);
        assert_eq!(engine.net_lots_for_any_segment(640), 5);
        engine.record_fill_in_segment(640, ExchangeSegment::NseFno, -5, 110.0, 25);
        assert_eq!(engine.net_lots_for_any_segment(640), 0);
        assert_index_matches_map(&engine, "after a full close");
        assert!(
            engine.tracked_security_ids().any(|s| s == 640),
            "a flat row is still TRACKED — the reconcile's union needs it, or a \
             risk-side position that closed to zero stops being compared"
        );
    }

    /// De-duplicated, and it keeps flat rows.
    #[test]
    fn test_tracked_security_ids_dedups_across_segments() {
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        engine.record_fill_in_segment(27, ExchangeSegment::IdxI, 1, 100.0, 1);
        engine.record_fill_in_segment(27, ExchangeSegment::NseEquity, 1, 200.0, 1);
        engine.record_fill_in_segment(51, ExchangeSegment::BseFno, 1, 300.0, 1);
        let ids: HashSet<u64> = engine.tracked_security_ids().collect();
        assert_eq!(ids, HashSet::from([27, 51]));
        assert_eq!(
            engine.tracked_security_ids().count(),
            2,
            "27 appears ONCE despite two segment rows — position_security_ids \
             yields it twice by design; this is the de-duplicated companion"
        );
        assert_eq!(
            engine.position_security_ids().count(),
            3,
            "the composite view still reports one entry per row"
        );
    }

    /// The daily reset clears the bare-sid index with everything else.
    #[test]
    fn test_reset_daily_clears_the_bare_sid_index() {
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        engine.record_fill_in_segment(27, ExchangeSegment::IdxI, 4, 100.0, 1);
        assert_eq!(engine.net_lots_for_any_segment(27), 4);
        engine.reset_daily();
        assert_eq!(engine.net_lots_for_any_segment(27), 0);
        assert_eq!(engine.tracked_security_ids().count(), 0);
        assert_index_matches_map(&engine, "after reset_daily");
    }

    #[test]
    fn test_closing_fill_preserves_held_lot_size_for_realized_pnl() {
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        // Open 2 lots of NIFTY options (lot_size = 75) at 200.0
        engine.record_fill_in_segment(50001, ExchangeSegment::NseFno, 2, 200.0, 75);
        // Close 2 lots at 100.0 even if caller accidentally supplies lot_size=1
        engine.record_fill_in_segment(50001, ExchangeSegment::NseFno, -2, 100.0, 1);
        // Loss must be (100 - 200) * 2 * 75 = -15,000, NOT -200!
        assert!(
            (engine.total_realized_pnl() - (-15_000.0)).abs() < 1e-6,
            "realized P&L must preserve held lot_size=75, got {}",
            engine.total_realized_pnl()
        );
    }

    #[test]
    fn test_extreme_finite_fills_never_poison_realized_or_unrealized_accumulators() {
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        // Seed a near-f64::MAX running total_realized_pnl and a seeded extreme
        // short position so closing at a plausible price realizes a finite
        // +1e308 whose sum overflows total_realized_pnl -> accumulator stays
        // finite AND engine fails closed.
        let key901 = (901, ExchangeSegment::NseFno);
        engine.total_realized_pnl = 1.0e308;
        engine.positions.insert(
            key901,
            PositionInfo {
                net_lots: -1,
                avg_entry_price: 1.0e308,
                realized_pnl: 0.0,
                lot_size: 1,
            },
        );
        engine.non_flat.insert(key901);
        engine.by_sid.insert(901, -1);
        engine.record_fill_in_segment(901, ExchangeSegment::NseFno, 1, 1.0, 1);
        assert!(
            engine.total_realized_pnl().is_finite(),
            "running total_realized_pnl must never overflow to +Inf"
        );
        assert!(
            engine.is_halted(),
            "running total_realized_pnl overflow must fail closed with halt"
        );

        // Flip an open position's unrealized P&L between -1e308 and +1e308 across
        // two open positions so unrealized_by_key stays non-empty and the
        // `(unrealized_total - previous) + contribution` ordering stays finite.
        let mut u_engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        let key902 = (902, ExchangeSegment::NseFno);
        u_engine.positions.insert(
            key902,
            PositionInfo {
                net_lots: 1,
                avg_entry_price: 1.0e308,
                realized_pnl: 0.0,
                lot_size: 1,
            },
        );
        u_engine.non_flat.insert(key902);
        u_engine.by_sid.insert(902, 1);
        u_engine.record_fill_in_segment(903, ExchangeSegment::NseFno, 1, 100.0, 1);
        u_engine.update_market_price_in_segment(903, ExchangeSegment::NseFno, 101.0);
        u_engine.update_market_price_in_segment(902, ExchangeSegment::NseFno, 1.0);
        assert!(u_engine.total_unrealized_pnl().is_finite());
        // Flip 902 from long (+1 @ 1e308, unrealized -1e308) to short (-1 @ 1e308, unrealized +1e308).
        u_engine
            .positions
            .get_mut(&key902)
            .expect("902 exists")
            .net_lots = -1;
        u_engine.update_market_price_in_segment(902, ExchangeSegment::NseFno, 1.0);
        assert!(
            u_engine.total_unrealized_pnl().is_finite(),
            "unrealized_total must stay finite across extreme sign flip, got {}",
            u_engine.total_unrealized_pnl()
        );
        assert!(
            !u_engine.is_halted(),
            "finite sign flip with finite total must not falsely halt"
        );
    }

    #[test]
    fn test_record_fill_in_segment_rejects_implausibly_high_price() {
        let mut engine = make_engine();
        for bad in [
            RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 0.01,
            RiskEngine::MAX_PLAUSIBLE_MARK_PRICE * 10.0,
            1.0e308,
            f64::MAX,
        ] {
            engine.record_fill_in_segment(4001, ExchangeSegment::NseFno, 5, bad, 25);
            assert!(
                engine
                    .position_in_segment(4001, ExchangeSegment::NseFno)
                    .is_none(),
                "implausible fill price {bad} must be rejected without creating a position"
            );
        }
        // Exact inclusive boundary is accepted.
        engine.record_fill_in_segment(
            4002,
            ExchangeSegment::NseFno,
            1,
            RiskEngine::MAX_PLAUSIBLE_MARK_PRICE,
            1,
        );
        let pos = engine
            .position_in_segment(4002, ExchangeSegment::NseFno)
            .expect("exact MAX_PLAUSIBLE_MARK_PRICE fill must be accepted");
        assert_eq!(pos.net_lots, 1);
        assert!((pos.avg_entry_price - RiskEngine::MAX_PLAUSIBLE_MARK_PRICE).abs() < 1e-6);
    }

    #[test]
    fn test_refresh_unrealized_nonfinite_product_fails_closed_with_halt() {
        let mut engine = make_engine();
        let key = (5001, ExchangeSegment::NseFno);
        engine.positions.insert(
            key,
            PositionInfo {
                net_lots: 1,
                avg_entry_price: f64::MAX / 2.0,
                realized_pnl: 0.0,
                lot_size: 25,
            },
        );
        engine.non_flat.insert(key);
        engine.by_sid.insert(5001, 1);
        assert!(!engine.is_halted());

        // Plausible mark 1.0 yields (1.0 - f64::MAX/2) * 1 * 25 = -Inf.
        engine.update_market_price_in_segment(5001, ExchangeSegment::NseFno, 1.0);
        assert!(
            engine.total_unrealized_pnl().is_finite(),
            "non-finite unrealized product must keep accumulator finite"
        );
        assert!(
            engine.is_halted(),
            "non-finite unrealized P&L must fail CLOSED by halting trading"
        );
        assert_eq!(
            engine.halt_reason(),
            Some(RiskBreach::MaxDailyLossExceeded),
            "non-finite unrealized halt must report MaxDailyLossExceeded"
        );
    }

    /// A crash with a losing position open: the restart still knows the loss
    /// and stops trading, instead of counting it as zero.
    #[test]
    fn test_regression_restored_position_keeps_its_price_and_the_loss_limit_still_stops() {
        let seg = ExchangeSegment::NseFno;
        let mut before = make_engine();
        before.record_fill_in_segment(49_081, seg, 10, 200.0, 75);
        before.update_market_price_in_segment(49_081, seg, 150.0);
        let loss = before.total_unrealized_pnl();
        assert!(loss.abs() >= before.max_daily_loss_amount(), "{loss}");
        let snap = before.snapshot_safety_state();
        assert_eq!(snap.positions[0].mark_price, Some(150.0));

        let mut after = make_engine();
        after.restore_safety_state(&snap).expect("restores");
        assert_eq!(after.last_mark_in_segment(49_081, seg), Some(150.0));
        assert!((after.total_unrealized_pnl() - loss).abs() < 1e-6);
        assert!(after.is_halted());
        assert!(after.evaluate_daily_loss_halt());
        assert_eq!(after.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));

        // Non-finite, non-positive, or implausibly high (> MAX_PLAUSIBLE_MARK_PRICE)
        // mark prices fail closed as corrupt safety state.
        for bad in [Some(f64::NAN), Some(0.0), Some(-1.0), Some(1e25)] {
            let mut s = snap.clone();
            s.positions[0].mark_price = bad;
            let mut e = make_engine();
            assert_eq!(
                e.restore_safety_state(&s),
                Err("risk_invalid_mark_price"),
                "{bad:?}"
            );
        }

        // Missing mark leaves the position unpriced.
        {
            let mut s = snap.clone();
            s.positions[0].mark_price = None;
            let mut e = make_engine();
            e.restore_safety_state(&s).expect("still restores");
            assert_eq!(e.last_mark_in_segment(49_081, seg), None);
            assert_eq!(e.net_lots_for_in_segment(49_081, seg), 10);
        }
    }

    /// A safety file from an earlier build has no price field.
    #[test]
    fn test_position_snapshot_without_a_price_still_reads() {
        let e: crate::safety_state::PositionSnapshotEntry = serde_json::from_str(
            r#"{"security_id":1,"exchange_segment":"NseFno","info":{"net_lots":1,"avg_entry_price":10.0,"realized_pnl":0.0,"lot_size":75}}"#,
        )
        .expect("old file reads");
        assert_eq!(e.mark_price, None);
    }

    #[test]
    fn test_last_mark_in_segment_is_per_segment_and_keeps_the_last_good_price() {
        let seg = ExchangeSegment::NseFno;
        let mut e = make_engine();
        e.record_fill_in_segment(7, seg, 1, 100.0, 1);
        e.update_market_price_in_segment(7, seg, 101.0);
        e.update_market_price_in_segment(7, seg, f64::NAN);
        assert_eq!(e.last_mark_in_segment(7, seg), Some(101.0));
        assert_eq!(e.last_mark_in_segment(7, ExchangeSegment::NseEquity), None);
        e.reset_daily();
        assert_eq!(e.last_mark_in_segment(7, seg), None);
    }

    #[test]
    fn test_set_entry_block_refuses_new_risk_only_and_open_position_keys() {
        let seg = ExchangeSegment::NseFno;
        let mut e = make_engine();
        e.record_fill_in_segment(1, seg, 3, 100.0, 1);
        e.record_fill_in_segment(2, seg, 1, 100.0, 1);
        e.record_fill_in_segment(2, seg, -1, 100.0, 1);
        assert_eq!(e.open_position_keys().collect::<Vec<_>>(), vec![(1, seg)]);
        assert_eq!(e.last_mark_in_segment(1, seg), None);

        e.set_entry_block(Some(RiskBreach::HeldPriceStale));
        // The last two turn the long 3 into a short: new risk, not a sale.
        for (sid, lots) in [(1, 1), (2, 1), (2, -1), (1, -4), (1, -6)] {
            assert!(
                matches!(
                    e.check_order_in_segment(sid, seg, lots),
                    RiskCheck::Rejected {
                        breach: RiskBreach::HeldPriceStale,
                        ..
                    }
                ),
                "{sid} {lots}"
            );
        }
        // Selling part or all of what is held passes, and nothing was halted.
        assert!(e.check_order_in_segment(1, seg, -1).is_approved());
        assert!(e.check_order_in_segment(1, seg, -3).is_approved());
        assert!(!e.is_halted());
        e.set_entry_block(None);
        assert!(e.check_order_in_segment(1, seg, 1).is_approved());
        e.set_entry_block(Some(RiskBreach::BooksDisagree));
        e.reset_daily();
        assert!(e.check_order_in_segment(1, seg, 1).is_approved());
    }

    #[test]
    fn test_refresh_unrealized_running_sum_overflow_fails_closed_with_halt() {
        let mut engine = make_engine();
        for sid in [6001_u64, 6002_u64] {
            let key = (sid, ExchangeSegment::NseFno);
            engine.positions.insert(
                key,
                PositionInfo {
                    net_lots: 1,
                    avg_entry_price: 1.0e308,
                    realized_pnl: 0.0,
                    lot_size: 1,
                },
            );
            engine.non_flat.insert(key);
            engine.by_sid.insert(sid, 1);
        }
        // First mark produces a single finite contribution of ~-1e308 (not yet overflowed).
        engine.update_market_price_in_segment(6001, ExchangeSegment::NseFno, 1.0);
        assert!(!engine.is_halted());
        assert!(engine.total_unrealized_pnl().is_finite());

        // Second mark adds another ~-1e308: both fast path and recomputation sum overflow to -Inf.
        engine.update_market_price_in_segment(6002, ExchangeSegment::NseFno, 1.0);
        assert!(
            engine.total_unrealized_pnl().is_finite(),
            "running-sum overflow must keep unrealized_total finite"
        );
        assert!(
            engine.is_halted(),
            "unrealized running-sum overflow must fail CLOSED by halting trading"
        );
        assert_eq!(
            engine.halt_reason(),
            Some(RiskBreach::MaxDailyLossExceeded),
            "running-sum overflow halt must report MaxDailyLossExceeded"
        );
    }

    #[test]
    fn test_is_halted_reflects_manual_daily_loss_corrupt_and_reset_lifecycle() {
        let mut engine = make_engine();
        assert!(!engine.is_halted(), "fresh engine must not be halted");

        engine.manual_halt();
        assert!(engine.is_halted(), "manual_halt must latch is_halted");
        engine.reset_halt();
        assert!(!engine.is_halted(), "reset_halt must clear manual halt");

        // Daily loss breach latches is_halted and reset_daily clears it.
        engine.record_fill_in_segment(7001, ExchangeSegment::NseFno, 10, 500.0, 25);
        engine.record_fill_in_segment(7001, ExchangeSegment::NseFno, -10, 400.0, 25);
        assert!(engine.evaluate_daily_loss_halt());
        assert!(engine.is_halted());
        engine.reset_daily();
        assert!(
            !engine.is_halted(),
            "reset_daily must clear daily-loss halt"
        );

        // CorruptSafetyState survives reset_daily and only clears on explicit reset_halt.
        engine.force_halt_corrupt_state();
        assert!(engine.is_halted());
        engine.reset_daily();
        assert!(engine.is_halted());
        engine.reset_halt();
        assert!(!engine.is_halted());
    }

    #[test]
    fn test_snapshot_safety_state_and_restore_safety_state_invariants() {
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        let rev0 = engine.state_revision();
        engine.record_fill_in_segment(50001, ExchangeSegment::NseFno, 2, 200.0, 75);
        engine.record_fill_in_segment(50001, ExchangeSegment::NseFno, -1, 150.0, 75);
        engine.record_fill_in_segment(50001, ExchangeSegment::NseEquity, 3, 100.0, 1);
        let rev1 = engine.state_revision();
        assert!(rev1 > rev0);

        engine.manual_halt();
        let snap = engine.snapshot_safety_state();

        let mut restored = RiskEngine::new(2.0, 100, 1_000_000.0);
        restored
            .restore_safety_state(&snap)
            .expect("valid snapshot restores");
        assert!(restored.is_halted());
        assert_eq!(restored.halt_reason(), Some(RiskBreach::ManualHalt));
        assert_eq!(
            restored.net_lots_for_in_segment(50001, ExchangeSegment::NseFno),
            1
        );
        assert_eq!(
            restored.net_lots_for_in_segment(50001, ExchangeSegment::NseEquity),
            3
        );
        assert_eq!(restored.net_lots_for_any_segment(50001), 4);
        assert!((restored.total_realized_pnl() - (-3_750.0)).abs() < 1e-6);
        assert_index_matches_map(&restored, "after restore_safety_state");

        // Non-finite realized P&L fails closed.
        let mut bad = snap.clone();
        bad.total_realized_pnl = f64::NAN;
        assert!(restored.restore_safety_state(&bad).is_err());

        // Duplicate composite key fails closed.
        let mut dup = snap.clone();
        dup.positions.push(dup.positions[0].clone());
        assert!(restored.restore_safety_state(&dup).is_err());

        // Zero lot_size on non-flat position fails closed.
        let mut zero_lot = snap;
        zero_lot.positions[0].info.lot_size = 0;
        assert!(restored.restore_safety_state(&zero_lot).is_err());

        // CorruptSafetyState must NOT be cleared by reset_daily(), only by reset_halt().
        let mut corrupt_engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        corrupt_engine.force_halt_corrupt_state();
        assert!(corrupt_engine.is_halted());
        assert_eq!(
            corrupt_engine.halt_reason(),
            Some(RiskBreach::CorruptSafetyState)
        );
        corrupt_engine.reset_daily();
        assert!(
            corrupt_engine.is_halted(),
            "reset_daily must preserve CorruptSafetyState fail-closed halt"
        );
        assert_eq!(
            corrupt_engine.halt_reason(),
            Some(RiskBreach::CorruptSafetyState)
        );
        corrupt_engine.reset_halt();
        assert!(!corrupt_engine.is_halted());

        // Upgrading an existing daily-clearable halt to CorruptSafetyState must
        // survive reset_daily().
        corrupt_engine.trigger_halt(RiskBreach::ManualHalt);
        assert_eq!(corrupt_engine.halt_reason(), Some(RiskBreach::ManualHalt));
        corrupt_engine.force_halt_corrupt_state();
        assert_eq!(
            corrupt_engine.halt_reason(),
            Some(RiskBreach::CorruptSafetyState)
        );
        corrupt_engine.reset_daily();
        assert!(corrupt_engine.is_halted());
        assert_eq!(
            corrupt_engine.halt_reason(),
            Some(RiskBreach::CorruptSafetyState)
        );
    }

    #[test]
    fn test_regression_record_fill_after_a_close_never_uses_the_old_mark() {
        let seg = ExchangeSegment::NseFno;
        // Limit: 2% of 10,00,000 = 20,000.
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        engine.record_fill_in_segment(7, seg, 4, 40.0, 75);
        engine.update_market_price_in_segment(7, seg, 40.0);
        engine.record_fill_in_segment(7, seg, -4, 40.0, 75);
        // Bought again at 110 before its next mark: the old 40 would read as
        // a loss of 21,000 and halt trading.
        engine.record_fill_in_segment(7, seg, 4, 110.0, 75);
        assert_eq!(engine.total_unrealized_pnl(), 0.0);
        assert!(!engine.evaluate_daily_loss_halt());
        assert!(!engine.is_halted());
        // The next mark counts as usual.
        engine.update_market_price_in_segment(7, seg, 109.0);
        assert!((engine.total_unrealized_pnl() + 300.0).abs() < 1e-9);
        // A partial close and a flip through zero keep the current mark.
        engine.record_fill_in_segment(7, seg, -1, 109.0, 75);
        assert!((engine.total_unrealized_pnl() + 225.0).abs() < 1e-9);
        engine.record_fill_in_segment(7, seg, -5, 111.0, 75);
        assert!((engine.total_unrealized_pnl() - 300.0).abs() < 1e-9);
    }

    #[test]
    fn test_reapply_manual_halt_halts_without_a_message_and_owner_stop_in_force_sees_it() {
        let fires = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sent = || fires.load(std::sync::atomic::Ordering::SeqCst);
        for file_failed in [false, true] {
            let mut engine = make_engine();
            engine.set_alert_sink(Box::new(CountingSink {
                fires: std::sync::Arc::clone(&fires),
                last_reason: std::sync::Arc::default(),
            }));
            if file_failed {
                assert!(engine.halt_safety_state_write_failed());
            }
            assert!(!engine.owner_stop_in_force());
            let revision = engine.state_revision();
            assert!(engine.reapply_manual_halt());
            assert!(!engine.reapply_manual_halt(), "a repeat changes nothing");
            assert_eq!(engine.state_revision(), revision + 1, "saved once");
            assert!(engine.owner_stop_in_force());
            assert!(!engine.check_order(1002, 1).is_approved());
            assert_eq!(
                engine.snapshot_safety_state().halt_reason,
                Some(RiskBreach::ManualHalt)
            );
            assert_eq!(engine.clear_safety_state_write_failed(), file_failed);
            assert!(engine.is_halted(), "the stop outlives the file fault");
            assert!(engine.release_manual_halt(), "and a resume ends it");
            assert!(!engine.is_halted());
        }
        assert_eq!(sent(), 0);

        // A loss halt is never replaced by it.
        let mut engine = make_engine();
        engine.trigger_halt(RiskBreach::MaxDailyLossExceeded);
        assert!(!engine.reapply_manual_halt() && !engine.owner_stop_in_force());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
    }

    #[test]
    fn test_halt_safety_state_write_failed_repeats_change_nothing_and_clear_ends_it() {
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        let before = engine.state_revision();
        assert!(engine.halt_safety_state_write_failed());
        for _ in 0..5 {
            assert!(!engine.halt_safety_state_write_failed());
        }
        assert!(engine.is_halted());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::CorruptSafetyState));
        assert_eq!(
            engine.state_revision(),
            before,
            "the halt must not ask for another file write"
        );
        let snap = engine.snapshot_safety_state();
        assert!(!snap.halted, "the file must not halt the next boot");
        assert_eq!(snap.halt_reason, None);

        engine.reset_daily();
        assert!(engine.is_halted(), "the day reset does not make it safe");
        assert!(engine.clear_safety_state_write_failed());
        assert!(!engine.is_halted());
        assert_eq!(engine.halt_reason(), None);
        assert!(!engine.clear_safety_state_write_failed());
    }

    #[test]
    fn test_clear_safety_state_write_failed_restores_the_halt_it_covered() {
        // A halt from before the failed write.
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        engine.trigger_halt(RiskBreach::MaxDailyLossExceeded);
        assert!(engine.halt_safety_state_write_failed());
        let snap = engine.snapshot_safety_state();
        assert_eq!(snap.halt_reason, Some(RiskBreach::MaxDailyLossExceeded));
        assert!(engine.clear_safety_state_write_failed());
        assert!(engine.is_halted());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));

        // A halt that came during it.
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        assert!(engine.halt_safety_state_write_failed());
        engine.trigger_halt(RiskBreach::PositionCapacityExhausted);
        assert!(engine.clear_safety_state_write_failed());
        assert_eq!(
            engine.halt_reason(),
            Some(RiskBreach::PositionCapacityExhausted)
        );

        // A daily loss reached during it, which nothing evaluated.
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        assert!(engine.halt_safety_state_write_failed());
        engine.total_realized_pnl = -50_000.0;
        assert!(engine.clear_safety_state_write_failed());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));

        // A corrupt file is never recovered this way.
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        engine.force_halt_corrupt_state();
        assert!(!engine.halt_safety_state_write_failed());
        assert!(!engine.clear_safety_state_write_failed());
        assert_eq!(engine.halt_reason(), Some(RiskBreach::CorruptSafetyState));
    }

    #[test]
    fn test_wave42_restore_safety_state_evaluates_loss_halt_and_rejects_zero_avg_entry() {
        use crate::safety_state::{
            OmsSafetySnapshot, PositionSnapshotEntry, RiskSafetySnapshot,
            SAFETY_STATE_SCHEMA_VERSION, TradingSafetyState, validate_state_semantics,
        };

        let make_state = |risk: RiskSafetySnapshot| TradingSafetyState {
            schema_version: SAFETY_STATE_SCHEMA_VERSION,
            ist_day_ordinal: 20_800,
            reset_epoch: 20_799,
            saved_at_epoch_secs: 1_796_200_000,
            risk,
            oms: OmsSafetySnapshot {
                order_budget: crate::oms::rate_limiter::OrderBudget::new().snapshot(),
                paper_order_counter: 0,
                halt: None,
                active_orders: vec![],
                order_no_aliases: vec![],
                multi_slice_correlations: vec![],
                booked_baselines: Vec::new(),
            },
        };

        // 1. Restoring a checkpoint where realized + unrealized loss breaches max_daily_loss
        // (even though snap.halted == false, e.g. limit tightened across restart) MUST
        // immediately evaluate_daily_loss_halt() inside restore_safety_state().
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0); // max_daily_loss = 20_000
        let breaching_snap = RiskSafetySnapshot {
            total_realized_pnl: -15_000.0,
            halted: false,
            halt_reason: None,
            positions: vec![PositionSnapshotEntry {
                security_id: 50001,
                exchange_segment: ExchangeSegment::NseFno,
                info: PositionInfo {
                    net_lots: 2,
                    avg_entry_price: 200.0,
                    realized_pnl: -15_000.0,
                    lot_size: 75,
                },
                // Unrealized = (150 - 200) * 2 * 75 = -7_500 => total -22_500 <= -20_000!
                mark_price: Some(150.0),
            }],
            charges: Default::default(),
        };
        assert!(validate_state_semantics(&make_state(breaching_snap.clone())).is_ok());
        engine
            .restore_safety_state(&breaching_snap)
            .expect("valid breaching snapshot must restore");
        assert!(
            engine.is_halted(),
            "restore_safety_state must immediately evaluate daily loss halt"
        );
        assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
        // Opening order must be immediately rejected without needing a follow-up mark/fill.
        assert!(matches!(
            engine.check_order_in_segment(50002, ExchangeSegment::NseFno, 1),
            RiskCheck::Rejected {
                breach: RiskBreach::MaxDailyLossExceeded,
                ..
            }
        ));

        // 2. Non-flat position with avg_entry_price <= 0.0 must be rejected in BOTH
        // restore_safety_state AND validate_state_semantics.
        for (lots, avg) in [(1, 0.0), (-2, 0.0), (1, -5.0), (-1, -0.01)] {
            let bad_avg = RiskSafetySnapshot {
                total_realized_pnl: 0.0,
                halted: false,
                halt_reason: None,
                positions: vec![PositionSnapshotEntry {
                    security_id: 50003,
                    exchange_segment: ExchangeSegment::NseFno,
                    info: PositionInfo {
                        net_lots: lots,
                        avg_entry_price: avg,
                        realized_pnl: 0.0,
                        lot_size: 75,
                    },
                    mark_price: Some(100.0),
                }],
                charges: Default::default(),
            };
            assert!(
                validate_state_semantics(&make_state(bad_avg.clone())).is_err(),
                "validate_state_semantics must reject lots={lots} avg={avg}"
            );
            let mut e = RiskEngine::new(2.0, 100, 1_000_000.0);
            assert!(
                e.restore_safety_state(&bad_avg).is_err(),
                "restore_safety_state must reject lots={lots} avg={avg}"
            );
        }

        // 3. Non-finite or non-positive mark_price must be rejected in BOTH.
        for bad_mark in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let bad_mark_snap = RiskSafetySnapshot {
                total_realized_pnl: 0.0,
                halted: false,
                halt_reason: None,
                positions: vec![PositionSnapshotEntry {
                    security_id: 50004,
                    exchange_segment: ExchangeSegment::NseFno,
                    info: PositionInfo {
                        net_lots: 1,
                        avg_entry_price: 100.0,
                        realized_pnl: 0.0,
                        lot_size: 75,
                    },
                    mark_price: Some(bad_mark),
                }],
                charges: Default::default(),
            };
            assert!(
                validate_state_semantics(&make_state(bad_mark_snap.clone())).is_err(),
                "validate_state_semantics must reject mark_price={bad_mark}"
            );
            let mut e = RiskEngine::new(2.0, 100, 1_000_000.0);
            assert!(
                e.restore_safety_state(&bad_mark_snap).is_err(),
                "restore_safety_state must reject mark_price={bad_mark}"
            );
        }

        // 4. Flat position (net_lots == 0) with avg_entry_price == 0.0 and mark_price == None is legal.
        let flat_snap = RiskSafetySnapshot {
            total_realized_pnl: -1_000.0,
            halted: false,
            halt_reason: None,
            positions: vec![PositionSnapshotEntry {
                security_id: 50005,
                exchange_segment: ExchangeSegment::NseFno,
                info: PositionInfo {
                    net_lots: 0,
                    avg_entry_price: 0.0,
                    realized_pnl: -1_000.0,
                    lot_size: 75,
                },
                mark_price: None,
            }],
            charges: Default::default(),
        };
        assert!(validate_state_semantics(&make_state(flat_snap.clone())).is_ok());
        let mut e_flat = RiskEngine::new(2.0, 100, 1_000_000.0);
        e_flat
            .restore_safety_state(&flat_snap)
            .expect("flat position with zero avg_entry_price must restore");
        assert!(!e_flat.is_halted());
    }

    #[test]
    fn test_wave42_risk_shrinks_rejects_zero_lots_and_net_pnl_consistency() {
        // Wave 42 #18: order_lots == 0 must NOT count as shrinking exposure even when
        // holding a position under an active entry_block.
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        engine.set_charge_ledger(crate::charges::ledger::ChargeLedger::new(vec![], true));
        engine.record_fill_in_segment(50010, ExchangeSegment::NseFno, 2, 100.0, 75);
        engine.update_market_price_in_segment(50010, ExchangeSegment::NseFno, 90.0);
        let expected_unrealized = (90.0 - 100.0) * 2.0 * 75.0; // -1500
        assert!((engine.unrealized_total - expected_unrealized).abs() < 1e-6);
        assert!(
            (engine.net_pnl_if_closed().expect("net_pnl_if_closed") - expected_unrealized).abs()
                < 1e-6
        );
        // Under an active entry_block: risk-reducing (-1) is Approved, adding (+1) and 0 are Rejected.
        engine.set_entry_block(Some(RiskBreach::ChargesUnknown));
        assert_eq!(
            engine.check_order_in_segment(50010, ExchangeSegment::NseFno, -1),
            RiskCheck::Approved
        );
        assert!(matches!(
            engine.check_order_in_segment(50010, ExchangeSegment::NseFno, 1),
            RiskCheck::Rejected {
                breach: RiskBreach::ChargesUnknown,
                ..
            }
        ));
        assert!(matches!(
            engine.check_order_in_segment(50010, ExchangeSegment::NseFno, 0),
            RiskCheck::Rejected { .. }
        ));
    }

    #[test]
    fn test_wave45_risk_mutants_l1218_and_l1256() {
        // --- Kill mutant at risk/engine.rs:1218 (`check_entry_price_freshness`) ---
        // With `price_age_secs = None`, ONLY strictly exposure-shrinking orders (same sign or flat)
        // are approved; flat/zero/grow/reversal-even-with-smaller-abs are rejected.
        let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        let seg = ExchangeSegment::NseFno;
        let sec = 50_045;

        // Flat book: 0, +1, -1 must ALL be rejected when price_age_secs is None.
        for lots in [0, 1, -1] {
            assert!(
                matches!(
                    engine.check_entry_price_freshness(sec, seg, lots, None, 5),
                    RiskCheck::Rejected {
                        breach: RiskBreach::HeldPriceStale,
                        ..
                    }
                ),
                "flat book lots={lots} must reject on missing price"
            );
        }

        // Long 2 lots:
        // -1 (partial exit to +1) & -2 (full exit to 0) Approved;
        // 0 (no-op, kills `<` -> `<=`), +1 (grow to +3), -3 (reversal to -1, |-1| < |2|!) Rejected.
        engine.record_fill_in_segment(sec, seg, 2, 100.0, 75);
        assert_eq!(
            engine.check_entry_price_freshness(sec, seg, -1, None, 5),
            RiskCheck::Approved
        );
        assert_eq!(
            engine.check_entry_price_freshness(sec, seg, -2, None, 5),
            RiskCheck::Approved
        );
        for lots in [0, 1, -3] {
            assert!(
                matches!(
                    engine.check_entry_price_freshness(sec, seg, lots, None, 5),
                    RiskCheck::Rejected {
                        breach: RiskBreach::HeldPriceStale,
                        ..
                    }
                ),
                "long +2 with lots={lots} must reject on missing price"
            );
        }

        // Short -2 lots:
        // +1 (partial exit to -1) & +2 (full exit to 0) Approved;
        // 0 (no-op), -1 (grow to -3), +3 (reversal to +1) Rejected.
        let sec_short = 50_046;
        engine.record_fill_in_segment(sec_short, seg, -2, 100.0, 75);
        assert_eq!(
            engine.check_entry_price_freshness(sec_short, seg, 1, None, 5),
            RiskCheck::Approved
        );
        assert_eq!(
            engine.check_entry_price_freshness(sec_short, seg, 2, None, 5),
            RiskCheck::Approved
        );
        for lots in [0, -1, 3] {
            assert!(
                matches!(
                    engine.check_entry_price_freshness(sec_short, seg, lots, None, 5),
                    RiskCheck::Rejected {
                        breach: RiskBreach::HeldPriceStale,
                        ..
                    }
                ),
                "short -2 with lots={lots} must reject on missing price"
            );
        }

        // --- Kill BOTH `||` -> `&&` mutants at risk/engine.rs:1256 (`unpriced_open_position_count`) ---
        // Inject invalid prices directly into `market_prices` (bypassing `update_market_price`
        // filtering) so each disjunct (`!is_finite()`, `<= 0.0`, `> MAX_PLAUSIBLE_MARK_PRICE`)
        // is independently asserted to count as unpriced (1), while valid boundaries count as 0.
        let mut mp_engine = RiskEngine::new(2.0, 100, 1_000_000.0);
        mp_engine.record_fill_in_segment(sec, seg, 1, 100.0, 75);
        assert_eq!(mp_engine.unpriced_open_position_count(), 1);

        for invalid in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.0,
            -0.0,
            -1.0,
            RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 1.0,
        ] {
            mp_engine.market_prices.insert((sec, seg), invalid);
            assert_eq!(
                mp_engine.unpriced_open_position_count(),
                1,
                "invalid market price {invalid:?} must count as unpriced"
            );
        }

        for valid in [0.05, 100.0, RiskEngine::MAX_PLAUSIBLE_MARK_PRICE] {
            mp_engine.market_prices.insert((sec, seg), valid);
            assert_eq!(
                mp_engine.unpriced_open_position_count(),
                0,
                "valid market price {valid} must count as priced"
            );
        }
    }
}
