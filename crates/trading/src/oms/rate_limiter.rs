//! SEBI-mandated order rate limiter: a strict sliding 1-second window beside a
//! GCRA (governor crate).
//!
//! Enforces the maximum orders-per-second limit mandated by SEBI regulation.
//!
//! # SEBI Rule
//! Maximum 10 orders per second. Violation = regulatory risk.
//! If rate limit hit: reject immediately, do NOT retry.
//!
//! # Why a window AND a GCRA (2026-11-28, plan Cluster H1)
//!
//! `Quota::per_second(n)` is a GCRA with burst `n` that refills one cell every
//! `1/n` s. After an idle second it admits `n` at once and then one more every
//! `1/n` s, so up to `2n − 1` orders can fall inside one second (19 for 10).
//! The self-trader rule is "at most 10 orders per second", and how NSE counts a
//! second (rolling or calendar) is not documented, so a [`SlidingWindow`] of the
//! last `n` admission instants now refuses an order when all `n` fall within the
//! last second (closed window). No 1-second window, rolling or calendar, can
//! then admit more than `n`. The GCRA stays as the smoother behind it.
//!
//! The window is checked first and recorded only after the GCRA also admits, so
//! a refusal by either spends nothing in the other. O(1) time and space: a fixed
//! array of [`WINDOW_SLOTS`] instants, no allocation. Above `WINDOW_SLOTS`
//! (tests and benches only; config validation caps production at 10) the window
//! is off and the GCRA alone applies.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use governor::{Quota, RateLimiter, clock::DefaultClock, state::InMemoryState, state::NotKeyed};
use tickvault_common::error_code::ErrorCode;
use tracing::warn;

use super::types::OmsError;

// ---------------------------------------------------------------------------
// SlidingWindow — at most N admissions in any closed 1-second window
// ---------------------------------------------------------------------------

/// Largest per-second limit the strict window tracks. Production is capped at
/// `SEBI_MAX_ORDERS_PER_SECOND` (10) by config validation; tests and benches
/// pass larger values (up to `u32::MAX`) to mean "never refuse", and for those
/// the window is off.
pub const WINDOW_SLOTS: usize = 64;

/// Length of the strict window, in seconds: the "per second" of SEBI's
/// orders-per-second limit.
const ORDER_RATE_WINDOW_SECS: u64 = 1;

/// Length of the strict window.
const WINDOW: Duration = Duration::from_secs(ORDER_RATE_WINDOW_SECS);

/// The last `limit` admission instants, in a fixed ring. O(1) per check, no
/// allocation, `WINDOW_SLOTS` instants of space whatever the order count.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SlidingWindow {
    /// Admission instants as nanoseconds since `anchor`; only the first
    /// `limit` slots are used.
    slots: [u64; WINDOW_SLOTS],
    /// How many slots hold an admission (saturates at `limit`).
    filled: usize,
    /// Index of the oldest admission once the ring is full; the next write.
    next: usize,
    /// Per-second limit, `1..=WINDOW_SLOTS`.
    limit: usize,
}

impl SlidingWindow {
    const fn new(limit: usize) -> Self {
        Self {
            slots: [0; WINDOW_SLOTS],
            filled: 0,
            next: 0,
            limit,
        }
    }

    /// Whether one more admission at `now_nanos` keeps every closed 1-second
    /// window at or under `limit`. Refuses when the ring is full and the
    /// oldest of the last `limit` admissions is at most 1 s before `now`
    /// (an equal or earlier `now` counts as inside the window: errs toward
    /// refusal).
    fn would_admit(&self, now_nanos: u64) -> bool {
        if self.filled < self.limit {
            return true;
        }
        let oldest = self.slots[self.next];
        // u128 so a WINDOW of any size cannot overflow the comparison.
        let window_nanos = WINDOW.as_nanos();
        u128::from(now_nanos.saturating_sub(oldest)) > window_nanos
    }

    /// [`Self::would_admit`] for `n` admissions at once (`1..=limit`): the
    /// oldest admissions that would leave the ring must all be past the
    /// window, and they are written in time order, so the newest of them is
    /// the only one to read. O(1).
    fn would_admit_many(&self, now_nanos: u64, n: usize) -> bool {
        let leaving = (self.filled + n).saturating_sub(self.limit);
        if leaving == 0 {
            return true;
        }
        // `next` is the oldest once full; before that slot 0 is.
        let oldest = if self.filled == self.limit {
            self.next
        } else {
            0
        };
        let newest_leaving = self.slots[(oldest + leaving - 1) % self.limit];
        u128::from(now_nanos.saturating_sub(newest_leaving)) > WINDOW.as_nanos()
    }

    /// Records an admission at `now_nanos`, overwriting the oldest once full.
    fn record(&mut self, now_nanos: u64) {
        self.slots[self.next] = now_nanos;
        // A compare instead of `% limit`: no division per admission.
        self.next += 1;
        if self.next == self.limit {
            self.next = 0;
        }
        if self.filled < self.limit {
            self.filled += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// OrderRateLimiter
// ---------------------------------------------------------------------------

/// Order-submission rate limiter: a strict sliding 1-second window (when the
/// limit is at most [`WINDOW_SLOTS`]) checked before a GCRA.
///
/// Cold path — checked before each order submission (~1-100/day).
pub struct OrderRateLimiter {
    /// Orders per second (the burst of both the window and the GCRA).
    per_second: NonZeroU32,
    limiter: RateLimiter<NotKeyed, InMemoryState, DefaultClock>,
    /// The strict window, `None` above `WINDOW_SLOTS` (tests and benches).
    /// A `Mutex` because `check` takes `&self`; uncontended in production
    /// (the OMS is single-owner), so one lock and unlock per order. The
    /// poisoned-lock arm in `admit_with` is reachable only in tests: the
    /// release profile sets `panic = "abort"`.
    window: Option<Mutex<SlidingWindow>>,
    /// Monotonic origin for the window's nanosecond instants.
    anchor: Instant,
    /// `tv_rate_limiter_allowed_total`, resolved once on the first admitted
    /// order instead of a registry lookup per order (about 40 ns each with
    /// the production recorder, measured 2026-10-30). Resolved at first USE,
    /// not at construction, so it binds to the recorder installed at boot
    /// even if this limiter was built before it.
    allowed_total: OnceLock<metrics::Counter>,
    /// `tv_rate_limiter_denied_total`, cached the same way. Until 2026-11-28
    /// it was looked up per refusal, which allocated 32 B per refused order
    /// with the production recorder (found by the DHAT window added with the
    /// strict 1-second window; no gate exercised the refusal path before).
    denied_total: OnceLock<metrics::Counter>,
    /// Last monotonic second (+1, 0 = never warned) when a denial `warn!` was
    /// emitted — throttles denial logs to 1/s while still counting every denial.
    last_denied_warn_sec: AtomicU64,
}

impl OrderRateLimiter {
    /// Creates a new rate limiter.
    ///
    /// # Arguments
    /// * `max_orders_per_second` — Maximum orders per second (from config, SEBI limit = 10).
    ///
    /// # Panics
    /// Panics if `max_orders_per_second` is 0 (compile-time guaranteed by config validation).
    pub fn new(max_orders_per_second: u32) -> Self {
        #[allow(clippy::expect_used)] // APPROVED: config validation ensures > 0
        let max_burst = NonZeroU32::new(max_orders_per_second)
            // APPROVED: constructor validation — config guarantees > 0 at load time
            .expect("max_orders_per_second must be > 0 (validated at config load)");

        let quota = Quota::per_second(max_burst);
        let limit = max_burst.get() as usize;
        let window = (limit <= WINDOW_SLOTS).then(|| Mutex::new(SlidingWindow::new(limit)));

        Self {
            per_second: max_burst,
            limiter: RateLimiter::direct(quota),
            window,
            anchor: Instant::now(),
            allowed_total: OnceLock::new(),
            denied_total: OnceLock::new(),
            last_denied_warn_sec: AtomicU64::new(0),
        }
    }

    /// Checks whether an order can be submitted without exceeding the rate limit.
    ///
    /// # Returns
    /// `Ok(())` if the order is allowed.
    ///
    /// # Errors
    /// `OmsError::RateLimited` if the SEBI rate limit would be exceeded.
    /// Caller must NOT retry — SEBI violation risk.
    pub fn check(&self) -> Result<(), OmsError> {
        let admitted = match &self.window {
            None => self.limiter.check().is_ok(),
            // u64 nanoseconds since construction: about 584 years.
            Some(window) => self.admit_with(window, || {
                u64::try_from(self.anchor.elapsed().as_nanos()).unwrap_or(u64::MAX)
            }),
        };
        self.report(admitted)
    }

    /// [`Self::check`] for one request the exchange counts as `orders` orders
    /// (a big order cut into pieces). All or nothing: a refusal spends nothing.
    /// A request for more than the per-second limit is charged the whole
    /// second's allowance, so it waits for a clear second and is never refused
    /// for good. O(orders), at most the per-second limit.
    ///
    /// # Errors
    /// As [`Self::check`].
    pub fn check_many(&self, orders: u32) -> Result<(), OmsError> {
        let n = match NonZeroU32::new(orders) {
            None => return Ok(()),
            Some(n) if n.get() == 1 => return self.check(),
            Some(n) => n.min(self.per_second),
        };
        let gcra = || matches!(self.limiter.check_n(n), Ok(Ok(())));
        let admitted = match &self.window {
            None => gcra(),
            Some(window) => {
                let mut ring = match window.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let now = u64::try_from(self.anchor.elapsed().as_nanos()).unwrap_or(u64::MAX);
                if ring.would_admit_many(now, n.get() as usize) && gcra() {
                    for _ in 0..n.get() {
                        ring.record(now);
                    }
                    true
                } else {
                    false
                }
            }
        };
        self.report(admitted)
    }

    /// The window-then-GCRA decision. `now_nanos` is read after the lock is
    /// taken, so the instants in the ring rise in lock order. The window is
    /// asked first and written only after the GCRA also admits: a refusal by
    /// either spends nothing in the other. Tests pass a fixed clock.
    fn admit_with(&self, window: &Mutex<SlidingWindow>, now_nanos: impl FnOnce() -> u64) -> bool {
        // A poisoned lock means a panic while holding it; the ring is plain
        // data, so keep using it rather than panic here.
        let mut ring = match window.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let now = now_nanos();
        if ring.would_admit(now) && self.limiter.check().is_ok() {
            ring.record(now);
            true
        } else {
            false
        }
    }

    /// Counts and returns the decision.
    fn report(&self, admitted: bool) -> Result<(), OmsError> {
        if admitted {
            self.allowed_total
                .get_or_init(|| metrics::counter!("tv_rate_limiter_allowed_total"))
                .increment(1);
            Ok(())
        } else {
            self.denied_total
                .get_or_init(|| metrics::counter!("tv_rate_limiter_denied_total"))
                .increment(1);
            let now_sec = self.anchor.elapsed().as_secs().saturating_add(1);
            let prev = self.last_denied_warn_sec.load(Ordering::Relaxed);
            if now_sec > prev
                && self
                    .last_denied_warn_sec
                    .compare_exchange(prev, now_sec, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                warn!("order rate limit hit — SEBI max orders/sec exceeded, rejecting");
            }
            Err(OmsError::RateLimited)
        }
    }
}

// ---------------------------------------------------------------------------
// OrderBudget — the per-minute / per-hour / per-day tiers
// ---------------------------------------------------------------------------

/// Documented order tiers the broker publishes: **10/sec, 250/min, 1000/hr,
/// 7000/day** (`docs/dhan-ref/07-orders.md` §9.2, and the canonical rate table
/// in `01-introduction-and-rate-limits.md`).
///
/// Until 2026-08-22 exactly ONE of those four was enforced. [`OrderRateLimiter`]
/// above covers the per-second burst; nothing covered the other three. Two rule
/// files named a `DailyRequestTracker` as the daily enforcer and it has never
/// existed in this workspace — a documented control that was only ever a
/// sentence.
///
/// # Why the shape is three counters and not a queue
///
/// The obvious implementation keeps timestamps and counts those inside the
/// window. That is O(orders) in space and O(window) to evaluate. This is a
/// fixed-window counter per tier: one `u32` and one `u64` each, rolled forward
/// when the window expires.
///
/// - **Time: O(1)** — three compares and at most three resets per check, no
///   loop over history, no allocation.
/// - **Space: O(1)** — 24 bytes per tier, three tiers, **independent of how
///   many orders are placed**. This is one of the few places in the system
///   where O(1) space is genuinely available, because the question ("how many
///   in this window?") does not require remembering which ones.
///
/// # The honest cost of a fixed window
///
/// A fixed window admits up to `2 × limit` across a window boundary — 250 at
/// 10:00:59 and 250 more at 10:01:00. A sliding window would not, at the price
/// of the per-order history this design exists to avoid. The boundary burst is
/// bounded, always below the NEXT tier up (2 × 250/min is inside 1000/hr), and
/// the per-second GCRA still paces it. Recorded rather than hidden: this is a
/// deliberate trade, not an oversight.
///
/// # The minute and hour windows roll; the day window is the IST date
///
/// A minute or hour window starts at the first request after the previous
/// one expired. The DAY window is the IST calendar date (00:00 to 24:00 IST)
/// since 2026-11-13 (audit B2 follow-up): the broker counts its 7,000 per
/// calendar day, and a rolling 24 h window can admit up to 14,000 inside one
/// broker day (7,000 just before the window rolls at, say, 23:00 and 7,000
/// just after). Earlier text here called the rolling window "never MORE
/// permissive than the broker's calendar day", which was false. Nothing
/// clears the day tier at an arbitrary instant (the 16:00 IST OMS daily reset
/// did, for one build, which let a full day's ceiling be spent twice inside
/// one IST date). The day window only ever moves forward: a wall clock that
/// steps back across midnight keeps the newer date's count.
///
/// # Per IST date ACROSS restarts (corrected 2026-12-24)
///
/// `OrderManagementSystem::new` builds a budget with every tier at 0, and the
/// order runtime then restores the three tiers from its safety-state file at
/// boot (`OrderBudget::restore_from`), so a crash restart, a deploy or the
/// evening-drain planned restart keeps the counts. A damaged file blocks the
/// day's orders instead of starting from 0. **Honest limit:** a missing file
/// starts every tier from 0, as does a process that runs without the file.
#[derive(Debug, Clone, Copy)]
struct TierWindow {
    limit: u32,
    window_secs: u64,
    used: u32,
    window_start_secs: u64,
    /// `true` only for the day tier: the window is the IST calendar date.
    ist_calendar_day: bool,
}

/// Seconds from UTC to IST, as the unsigned offset the day window uses.
const IST_OFFSET_SECS: u64 = tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64.unsigned_abs();

/// The epoch second at which the IST calendar date holding `now_secs`
/// started (00:00 IST). O(1). Saturates at 0 for the first partial IST day
/// after the epoch, which no real clock reads.
const fn ist_day_start_secs(now_secs: u64) -> u64 {
    let ist_day = now_secs.saturating_add(IST_OFFSET_SECS) / 86_400;
    ist_day
        .saturating_mul(86_400)
        .saturating_sub(IST_OFFSET_SECS)
}

impl TierWindow {
    const fn new(limit: u32, window_secs: u64) -> Self {
        Self {
            limit,
            window_secs,
            used: 0,
            window_start_secs: 0,
            ist_calendar_day: false,
        }
    }

    /// The day tier: one window per IST calendar date.
    const fn ist_day(limit: u32) -> Self {
        Self {
            limit,
            window_secs: 86_400,
            used: 0,
            window_start_secs: 0,
            ist_calendar_day: true,
        }
    }

    /// Rolls the window forward if it has expired, then reports whether one
    /// more request fits. Does NOT consume — see [`Self::consume`].
    ///
    /// Rolling windows NEVER pull `window_start_secs` backward on a retrograde
    /// timestamp: doing so would allow a backward-then-forward clock oscillation
    /// to clear `used` early and admit 2× the broker limit inside one real minute.
    /// Production callers drive rolling tiers from a monotonic [`Instant`] anchor
    /// via [`OrderBudget::try_consume_now`] so NTP steps can neither stall nor
    /// reopen the rolling window.
    fn would_admit(&mut self, now_secs: u64, orders: u32) -> bool {
        if self.ist_calendar_day {
            let start = ist_day_start_secs(now_secs);
            if start > self.window_start_secs {
                self.window_start_secs = start;
                self.used = 0;
            }
        } else if now_secs.saturating_sub(self.window_start_secs) >= self.window_secs {
            self.window_start_secs = now_secs;
            self.used = 0;
        }
        // A request for more than the whole tier needs an unused window, so it
        // waits for one instead of being refused for good.
        self.used.saturating_add(orders.min(self.limit)) <= self.limit
    }

    /// Consumes `orders` from the window and returns the exact delta added
    /// (`<= orders`), so a subsequent `give_back` never subtracts more than
    /// was actually added even if `used` saturated at `u32::MAX`.
    fn consume(&mut self, orders: u32) -> u32 {
        let before = self.used;
        self.used = self.used.saturating_add(orders);
        self.used.saturating_sub(before)
    }

    /// Orders left in the window as [`Self::would_admit`] last rolled it.
    const fn left(&self) -> u32 {
        self.limit.saturating_sub(self.used)
    }

    /// Undoes one [`Self::consume`] of `orders`. Never rolls the window, so
    /// called right after the consume it takes back (same `&mut` borrow, no
    /// other request in between) it restores the exact count.
    const fn give_back(&mut self, orders: u32) {
        self.used = self.used.saturating_sub(orders);
    }
}

/// Current Unix wall-clock epoch seconds (used only for the IST calendar-day
/// tier and snapshot wall-clock alignment).
fn current_wall_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The broker's per-minute, per-hour and per-day order tiers.
///
/// Checked BESIDE [`OrderRateLimiter`], never instead of it: the per-second
/// GCRA paces the burst, these bound the totals. All four tiers must admit
/// before an order is placed.
#[derive(Debug, Clone, Copy)]
pub struct OrderBudget {
    minute: TierWindow,
    hour: TierWindow,
    day: TierWindow,
    /// Monotonic origin `(anchor, base_secs)` for production rolling `minute`
    /// and `hour` windows (matching [`OrderRateLimiter::anchor`] /
    /// [`super::circuit_breaker::OrderCircuitBreaker`]). Lazily initialized on
    /// the first monotonic call or restore so [`Self::new`] stays `const fn`
    /// and [`OrderBudget`] stays `Copy`.
    mono_anchor: Option<(Instant, u64)>,
    /// Exact deltas added to `(minute, hour, day)` by the last successful
    /// admission; zeroed on [`Self::give_back`] so repeated calls are idempotent
    /// and `u32::MAX` saturation can never wipe previously consumed units.
    last_added: (u32, u32, u32),
}

impl Default for OrderBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl OrderBudget {
    /// Broker-documented ceilings. Changing one means the vendor changed
    /// theirs -- check `docs/dhan-ref/07-orders.md` before touching these.
    pub const MAX_PER_MINUTE: u32 = 250;
    pub const MAX_PER_HOUR: u32 = 1_000;
    pub const MAX_PER_DAY: u32 = 7_000;

    #[must_use]
    pub const fn new() -> Self {
        Self {
            minute: TierWindow::new(Self::MAX_PER_MINUTE, 60),
            hour: TierWindow::new(Self::MAX_PER_HOUR, 3_600),
            day: TierWindow::ist_day(Self::MAX_PER_DAY),
            mono_anchor: None,
            last_added: (0, 0, 0),
        }
    }

    /// Monotonically non-decreasing seconds anchored on the first production
    /// call or checkpoint restore, completely immune to NTP wall-clock jumps.
    fn mono_now_secs(&mut self, wall_now_secs: u64) -> u64 {
        let (anchor, base_secs) = *self
            .mono_anchor
            .get_or_insert_with(|| (Instant::now(), wall_now_secs.max(1)));
        base_secs.saturating_add(anchor.elapsed().as_secs())
    }

    /// Production admission: drives rolling `minute` and `hour` windows from a
    /// monotonic [`Instant`] anchor (immune to NTP wall-clock steps and clock
    /// oscillation) while aligning the `day` tier to the IST calendar date.
    ///
    /// # Errors
    /// [`OmsError::OrderBudgetExhausted`] naming the tier, its limit, and the
    /// seconds until that window rolls.
    pub fn try_consume_now(&mut self) -> Result<(), OmsError> {
        self.try_consume_many_now(1)
    }

    /// [`Self::try_consume_now`] for one request the exchange counts as
    /// `orders` orders (a big order cut into pieces). All or nothing. O(1).
    ///
    /// # Errors
    /// As [`Self::try_consume_now`].
    pub fn try_consume_many_now(&mut self, orders: u32) -> Result<(), OmsError> {
        let wall_secs = current_wall_epoch_secs();
        let mono_secs = self.mono_now_secs(wall_secs);
        self.consume_at(mono_secs, wall_secs, orders)
    }

    /// Orders left now in the tightest of the minute, hour and day tiers (the
    /// per-second pace is not counted: it clears by itself in a second). O(1).
    pub fn left_now(&mut self) -> u32 {
        let wall_secs = current_wall_epoch_secs();
        let mono_secs = self.mono_now_secs(wall_secs);
        self.left_at(mono_secs, wall_secs)
    }

    /// [`Self::left_now`] at explicit clocks. O(1).
    fn left_at(&mut self, mono_secs: u64, wall_secs: u64) -> u32 {
        let mut left = u32::MAX;
        for (window, now) in [
            (&mut self.minute, mono_secs),
            (&mut self.hour, mono_secs),
            (&mut self.day, wall_secs),
        ] {
            // Asked only for its roll-forward of an expired window.
            let _rolled = window.would_admit(now, 1);
            left = left.min(window.left());
        }
        left
    }

    /// Deterministic admission taking an explicit monotonic timestamp
    /// `mono_secs` (for the rolling `minute` and `hour` tiers) and wall-clock
    /// `wall_secs` (for the IST calendar `day` tier).
    ///
    /// Consumption is ALL-OR-NOTHING: a refusal by any tier consumes from
    /// none of them. Consuming from the tiers that had room would let a
    /// refused order still burn budget, so a client retrying into a full
    /// minute would silently exhaust its hour.
    ///
    /// # Errors
    /// [`OmsError::OrderBudgetExhausted`] naming the tier, its limit, and the
    /// seconds until that window rolls.
    pub fn try_consume_at(&mut self, mono_secs: u64, wall_secs: u64) -> Result<(), OmsError> {
        self.consume_at(mono_secs, wall_secs, 1)
    }

    /// The one admission body: `orders` counted on every tier or on none.
    fn consume_at(&mut self, mono_secs: u64, wall_secs: u64, orders: u32) -> Result<(), OmsError> {
        let orders = orders.max(1);
        for (tier, window, tier_now) in [
            ("minute", &mut self.minute, mono_secs),
            ("hour", &mut self.hour, mono_secs),
            ("day", &mut self.day, wall_secs),
        ] {
            if !window.would_admit(tier_now, orders) {
                let retry_after_secs = window
                    .window_secs
                    .saturating_sub(tier_now.saturating_sub(window.window_start_secs));
                // One literal label per tier: a non-literal label value sends the
                // macro down its allocating arm (a label `Vec` per call), so a
                // refusal storm would allocate per order. `tier` is one of the
                // three literals in the array above; `_` is the "day" entry.
                match tier {
                    "minute" => {
                        metrics::counter!("tv_oms_order_budget_refused_total", "tier" => "minute")
                            .increment(1);
                    }
                    "hour" => {
                        metrics::counter!("tv_oms_order_budget_refused_total", "tier" => "hour")
                            .increment(1);
                    }
                    _ => {
                        metrics::counter!("tv_oms_order_budget_refused_total", "tier" => "day")
                            .increment(1);
                    }
                }
                warn!(
                    code = ErrorCode::OmsGapRateLimit.code_str(),
                    tier,
                    limit = window.limit,
                    retry_after_secs,
                    "OMS-GAP-04: order REFUSED — the broker's per-{tier} order \
                     ceiling is spent. No order was sent. This is a documented \
                     vendor limit, not a local choice; exceeding it is a \
                     regulatory risk, so the refusal is never retried here."
                );
                return Err(OmsError::OrderBudgetExhausted {
                    tier,
                    limit: window.limit,
                    retry_after_secs,
                });
            }
        }
        let m = self.minute.consume(orders);
        let h = self.hour.consume(orders);
        let d = self.day.consume(orders);
        self.last_added = (m, h, d);
        Ok(())
    }

    /// Admits one order against all three tiers using a single deterministic
    /// timestamp `now_secs` (used by unit tests and benches). Production OMS
    /// paths call [`Self::try_consume_now`].
    ///
    /// # Errors
    /// [`OmsError::OrderBudgetExhausted`] naming the tier, its limit, and the
    /// seconds until that window rolls.
    pub fn try_consume(&mut self, now_secs: u64) -> Result<(), OmsError> {
        self.try_consume_at(now_secs, now_secs)
    }

    /// Gives back what the last successful admission counted (one order, or
    /// every piece of a cut order), on every tier, when a later local gate
    /// refused it and nothing reached the broker (B2 review, 2026-11-13).
    /// Without it a refused order still spent budget: retries during a halt
    /// could spend the hour tier, and after the halt was cleared every place,
    /// modify and cancel was refused until the hour rolled.
    ///
    /// Idempotent: zeroes `last_added` after returning so repeated calls are
    /// safe no-ops. O(1), saturating.
    pub const fn give_back(&mut self) {
        let (m, h, d) = self.last_added;
        self.last_added = (0, 0, 0);
        self.minute.give_back(m);
        self.hour.give_back(h);
        self.day.give_back(d);
    }

    /// Orders consumed in the current day window — for the operator surface.
    #[must_use]
    pub const fn used_today(&self) -> u32 {
        self.day.used
    }

    /// Captures all three tier windows for crash-safe persistence. O(1), zero alloc.
    #[must_use]
    pub fn snapshot(&self) -> OrderBudgetSnapshot {
        self.snapshot_at(current_wall_epoch_secs())
    }

    /// Captures all three tier windows anchored to `wall_now_secs`. When
    /// monotonic rolling windows are active, emits `wall_now_secs - elapsed`
    /// for unexpired minute/hour tiers so checkpoints remain accurate across
    /// restarts even after runtime NTP wall-clock steps.
    #[must_use]
    pub fn snapshot_at(&self, wall_now_secs: u64) -> OrderBudgetSnapshot {
        let map_rolling = |w: TierWindow| -> TierWindowSnapshot {
            let Some((anchor, base_secs)) = self.mono_anchor else {
                return TierWindowSnapshot {
                    used: w.used,
                    window_start_secs: w.window_start_secs,
                };
            };
            if w.used == 0 {
                return TierWindowSnapshot {
                    used: 0,
                    window_start_secs: 0,
                };
            }
            let mono_now = base_secs.saturating_add(anchor.elapsed().as_secs());
            let elapsed = mono_now.saturating_sub(w.window_start_secs);
            if elapsed >= w.window_secs {
                TierWindowSnapshot {
                    used: 0,
                    window_start_secs: 0,
                }
            } else {
                TierWindowSnapshot {
                    used: w.used,
                    window_start_secs: wall_now_secs.saturating_sub(elapsed),
                }
            }
        };
        OrderBudgetSnapshot {
            minute: map_rolling(self.minute),
            hour: map_rolling(self.hour),
            day: TierWindowSnapshot {
                used: self.day.used,
                window_start_secs: self.day.window_start_secs,
            },
        }
    }

    /// Restores persisted tier counters at boot.
    ///
    /// - The IST calendar-day tier survives any restart within the same IST day
    ///   (including after the 16:00 IST trading reset) and rolls cleanly at 00:00 IST.
    ///   A backward NTP step of up to 1 day preserves the count while clamping
    ///   `window_start_secs` to `today_start` so future timestamps can never pin
    ///   the day window forever.
    /// - The rolling minute/hour tiers are restored onto a fresh monotonic
    ///   [`Instant`] anchor only while their saved window has not yet expired at
    ///   `now_secs`, preserving elapsed offsets without letting backward clock
    ///   skew extend a lockout past 1 window.
    pub fn restore_from(&mut self, snap: OrderBudgetSnapshot, now_secs: u64) {
        self.last_added = (0, 0, 0);
        let today_start = ist_day_start_secs(now_secs);
        let max_sane_day_start = today_start.saturating_add(self.day.window_secs);
        if snap.day.window_start_secs >= today_start
            && snap.day.window_start_secs <= max_sane_day_start
        {
            self.day.window_start_secs = today_start;
            self.day.used = snap.day.used.min(self.day.limit);
        }
        let hour_restored = snap.hour.window_start_secs > 0
            && now_secs.saturating_sub(snap.hour.window_start_secs) < self.hour.window_secs
            && snap.hour.window_start_secs <= now_secs.saturating_add(self.hour.window_secs);
        let minute_restored = snap.minute.window_start_secs > 0
            && now_secs.saturating_sub(snap.minute.window_start_secs) < self.minute.window_secs
            && snap.minute.window_start_secs <= now_secs.saturating_add(self.minute.window_secs);
        if hour_restored || minute_restored {
            let base_secs = now_secs.max(1);
            self.mono_anchor = Some((Instant::now(), base_secs));
            if hour_restored {
                let elapsed = now_secs.saturating_sub(snap.hour.window_start_secs);
                self.hour.window_start_secs = base_secs.saturating_sub(elapsed);
                self.hour.used = snap.hour.used.min(self.hour.limit);
            }
            if minute_restored {
                let elapsed = now_secs.saturating_sub(snap.minute.window_start_secs);
                self.minute.window_start_secs = base_secs.saturating_sub(elapsed);
                self.minute.used = snap.minute.used.min(self.minute.limit);
            }
        }
    }

    /// Fail-closed lock when the on-disk safety state file is corrupted:
    /// saturates the current IST calendar day's order budget so zero orders
    /// can be admitted even if any other gate were bypassed.
    pub const fn exhaust_day_for_corrupt_state(&mut self, now_secs: u64) {
        self.last_added = (0, 0, 0);
        self.day.window_start_secs = ist_day_start_secs(now_secs);
        self.day.used = self.day.limit;
    }
}

/// Serializable snapshot of one fixed-window [`OrderBudget`] tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TierWindowSnapshot {
    pub used: u32,
    pub window_start_secs: u64,
}

/// Serializable snapshot of all three [`OrderBudget`] tiers (minute/hour/day).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OrderBudgetSnapshot {
    pub minute: TierWindowSnapshot,
    pub hour: TierWindowSnapshot,
    pub day: TierWindowSnapshot,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_allows_within_burst() {
        let limiter = OrderRateLimiter::new(10);
        // First order should always pass
        assert!(limiter.check().is_ok());
    }

    #[test]
    fn rate_limiter_exhausts_burst() {
        let limiter = OrderRateLimiter::new(3);
        // First 3 should pass (burst capacity)
        assert!(limiter.check().is_ok());
        assert!(limiter.check().is_ok());
        assert!(limiter.check().is_ok());
        // 4th should be rate limited
        let result = limiter.check();
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), OmsError::RateLimited));
    }

    #[test]
    fn rate_limiter_with_sebi_limit() {
        let limiter = OrderRateLimiter::new(10);
        // Should allow at least 10 orders in burst
        for _ in 0..10 {
            assert!(limiter.check().is_ok());
        }
        // 11th should be rate limited
        assert!(limiter.check().is_err());
    }

    #[test]
    fn test_check_many_charges_every_piece_up_to_the_limit() {
        let limiter = OrderRateLimiter::new(10);
        limiter.check_many(4).expect("4 of 10");
        limiter.check_many(4).expect("8 of 10");
        assert!(limiter.check_many(4).is_err(), "12 of 10");
        limiter
            .check_many(2)
            .expect("the refusal above spent nothing");
        assert!(limiter.check().is_err(), "the second is spent");
        // More pieces than a second holds take the whole second.
        let limiter = OrderRateLimiter::new(10);
        limiter.check_many(500).expect("a clear second");
        assert!(limiter.check().is_err());
        // 0 and 1 are the plain check; above the window the GCRA decides.
        let limiter = OrderRateLimiter::new(1_000);
        limiter.check_many(0).expect("one");
        limiter.check_many(1).expect("one");
        limiter.check_many(900).expect("902 of 1000");
        assert!(limiter.check_many(900).is_err());
    }

    /// Admitting `n` at once agrees with admitting them one by one at the
    /// same instant, from any ring state.
    #[test]
    fn test_would_admit_many_matches_one_by_one() {
        const SEC: u64 = 1_000_000_000;
        for limit in 1..=6_usize {
            for history in 0..=(2 * limit) {
                let mut ring = SlidingWindow::new(limit);
                for i in 0..history {
                    ring.record(i as u64 * SEC / 3);
                }
                for step in 0..12_u64 {
                    let now = history as u64 * SEC / 3 + step * SEC / 4;
                    for n in 1..=limit {
                        let mut one_by_one = ring.clone();
                        let all = (0..n).all(|_| {
                            let ok = one_by_one.would_admit(now);
                            one_by_one.record(now);
                            ok
                        });
                        assert_eq!(
                            ring.would_admit_many(now, n),
                            all,
                            "limit {limit} history {history} now {now} n {n}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[should_panic(expected = "max_orders_per_second must be > 0")]
    fn rate_limiter_zero_panics() {
        let _ = OrderRateLimiter::new(0);
    }

    #[test]
    fn test_rate_limiter_metrics() {
        let limiter = OrderRateLimiter::new(2);
        assert!(limiter.check().is_ok());
        assert!(limiter.check().is_ok());
        assert!(matches!(limiter.check(), Err(OmsError::RateLimited)));
        assert!(
            limiter.allowed_total.get().is_some(),
            "allowed metric counter must be initialized after admissions"
        );
        assert!(
            limiter.denied_total.get().is_some(),
            "denied metric counter must be initialized after refusal"
        );
        let first_warn_sec = limiter.last_denied_warn_sec.load(Ordering::Relaxed);
        assert!(first_warn_sec >= 1, "first denial must emit throttled warn");
        // Immediate repeated denials within the same second still refuse and
        // keep last_denied_warn_sec throttled.
        for _ in 0..5 {
            assert!(matches!(limiter.check(), Err(OmsError::RateLimited)));
        }
        assert_eq!(
            limiter.last_denied_warn_sec.load(Ordering::Relaxed),
            first_warn_sec
        );
    }

    #[test]
    fn test_order_budget_backward_ntp_step_does_not_stall_minute_or_hour_window() {
        let mut budget = OrderBudget::new();
        let t0 = 10_000_u64;
        for _ in 0..OrderBudget::MAX_PER_MINUTE {
            budget.try_consume_at(t0, t0).expect("fill minute");
        }
        assert!(matches!(
            budget.try_consume_at(t0, t0),
            Err(OmsError::OrderBudgetExhausted { tier: "minute", .. })
        ));

        // Backward NTP wall-clock jump of 1,000s while monotonic clock continues
        // ticking forward: must NOT double-spend, must NOT stall for 1,060s, and
        // must recover cleanly 60 monotonic seconds later.
        let wall_back = t0 - 1_000;
        assert!(
            matches!(
                budget.try_consume_at(t0, wall_back),
                Err(OmsError::OrderBudgetExhausted {
                    tier: "minute",
                    retry_after_secs: 60,
                    ..
                })
            ),
            "backward NTP wall-clock jump must preserve spent minute count"
        );
        assert!(
            budget.try_consume_at(t0 + 59, wall_back + 59).is_err(),
            "still within 60 monotonic seconds of window start"
        );
        budget.try_consume_at(t0 + 60, wall_back + 60).expect(
            "minute window must recover 60 monotonic seconds later despite backward NTP jump",
        );
    }

    #[test]
    fn test_order_budget_clock_oscillation_cannot_admit_more_than_250_per_minute() {
        // Backward-then-forward clock oscillation in deterministic try_consume(now_secs)
        // must NEVER pull window_start_secs backward and reopen the minute ceiling on
        // bounce-back (which would otherwise admit 500/min = 2x SEBI/broker ceiling).
        let mut budget = OrderBudget::new();
        let t0 = 10_000_u64;
        let mut admitted = 0_u32;
        for _ in 0..OrderBudget::MAX_PER_MINUTE {
            budget.try_consume(t0).expect("fill minute");
            admitted += 1;
        }
        assert_eq!(admitted, OrderBudget::MAX_PER_MINUTE);

        // Oscillate backward by 100s, 1_000s, then bounce back to t0 and t0 + 59.
        for probe_t in [t0 - 100, t0, t0 - 1_000, t0 + 1, t0 - 60, t0 + 59] {
            assert!(
                matches!(
                    budget.try_consume(probe_t),
                    Err(OmsError::OrderBudgetExhausted { tier: "minute", .. })
                ),
                "oscillation at t={probe_t} must NEVER admit >250/min"
            );
        }
        assert_eq!(budget.used_today(), OrderBudget::MAX_PER_MINUTE);

        // Only once 60s genuinely elapse past t0 does the next minute open.
        budget
            .try_consume(t0 + 60)
            .expect("minute rolls only at t0 + 60");

        // Same invariant holds for production try_consume_now() + snapshot_at() roundtrip:
        let mut live = OrderBudget::new();
        for _ in 0..OrderBudget::MAX_PER_MINUTE {
            live.try_consume_now().expect("fill live minute");
        }
        assert!(matches!(
            live.try_consume_now(),
            Err(OmsError::OrderBudgetExhausted { tier: "minute", .. })
        ));
        assert!(live.mono_anchor.is_some());
        let snap = live.snapshot_at(1_796_200_000);
        assert_eq!(snap.minute.used, OrderBudget::MAX_PER_MINUTE);
        assert!(snap.minute.window_start_secs <= 1_796_200_000);
        let mut restored = OrderBudget::new();
        restored.restore_from(snap, 1_796_200_010);
        assert!(matches!(
            restored.try_consume_now(),
            Err(OmsError::OrderBudgetExhausted { tier: "minute", .. })
        ));
    }

    // -- 2026-08-22: the three unenforced broker tiers ----------------------

    #[test]
    fn the_tiers_match_the_vendors_published_ceilings() {
        // docs/dhan-ref/07-orders.md §9.2: "10 orders/sec, 250/min, 1000/hr,
        // 7000/day". Until today only the first was enforced.
        assert_eq!(OrderBudget::MAX_PER_MINUTE, 250);
        assert_eq!(OrderBudget::MAX_PER_HOUR, 1_000);
        assert_eq!(OrderBudget::MAX_PER_DAY, 7_000);
    }

    #[test]
    fn the_minute_tier_refuses_at_its_ceiling_and_names_itself() {
        let mut budget = OrderBudget::new();
        for _ in 0..OrderBudget::MAX_PER_MINUTE {
            budget
                .try_consume(1_000)
                .expect("within the minute ceiling");
        }
        match budget.try_consume(1_000) {
            Err(OmsError::OrderBudgetExhausted {
                tier,
                limit,
                retry_after_secs,
            }) => {
                assert_eq!(tier, "minute");
                assert_eq!(limit, OrderBudget::MAX_PER_MINUTE);
                assert_eq!(retry_after_secs, 60, "the whole window is still ahead");
            }
            other => panic!("expected the minute tier to refuse, got {other:?}"),
        }
    }

    #[test]
    fn a_refusal_consumes_from_no_tier() {
        // All-or-nothing. If a refused order still burned the hour and day,
        // a client retrying into a full minute would silently exhaust both.
        let mut budget = OrderBudget::new();
        for _ in 0..OrderBudget::MAX_PER_MINUTE {
            budget.try_consume(1_000).expect("fills the minute");
        }
        let before = budget.used_today();
        for _ in 0..50 {
            assert!(budget.try_consume(1_000).is_err());
        }
        assert_eq!(
            budget.used_today(),
            before,
            "50 refusals must not consume a single unit of the day tier"
        );
    }

    #[test]
    fn the_window_rolls_and_the_next_minute_is_fresh() {
        let mut budget = OrderBudget::new();
        for _ in 0..OrderBudget::MAX_PER_MINUTE {
            budget.try_consume(1_000).expect("fills the minute");
        }
        assert!(
            budget.try_consume(1_059).is_err(),
            "still inside the window"
        );
        budget
            .try_consume(1_060)
            .expect("the minute window has rolled");
    }

    #[test]
    fn the_hour_tier_binds_before_the_day_tier_does() {
        // 1000/hr is reached long before 7000/day, so a caller pacing itself
        // under the minute ceiling still meets the hour ceiling first.
        let mut budget = OrderBudget::new();
        let mut now = 0_u64;
        let mut placed = 0_u32;
        // 200 per minute keeps the minute tier happy; the hour fills at 1000.
        loop {
            let mut this_minute = 0;
            while this_minute < 200 {
                if budget.try_consume(now).is_err() {
                    break;
                }
                placed += 1;
                this_minute += 1;
            }
            if this_minute < 200 {
                break;
            }
            now += 60;
            assert!(placed <= OrderBudget::MAX_PER_HOUR, "hour tier must bind");
        }
        assert_eq!(
            placed,
            OrderBudget::MAX_PER_HOUR,
            "the hour ceiling is what stopped it, not the minute or the day"
        );
    }

    /// 2026-11-13, 15:59:00 IST as epoch seconds (10:29:00 UTC).
    const NOV13_1559_IST: u64 = 1_794_565_740;

    /// Audit B2 follow-up (2026-11-13): the day tier is the IST calendar
    /// date. A day's ceiling spent before 16:00 IST stays spent for the rest
    /// of that IST date, and opens again at 00:00 IST the next date.
    #[test]
    fn the_day_tier_is_the_ist_calendar_date() {
        let mut budget = OrderBudget::new();
        // From 00:30 IST, spread so the minute and hour tiers never bind.
        let mut now = ist_day_start_secs(NOV13_1559_IST) + 1_800;
        for i in 0..OrderBudget::MAX_PER_DAY {
            if i > 0 && i % 200 == 0 {
                now += 60;
            }
            if i > 0 && i % 1_000 == 0 {
                now += 3_600;
            }
            budget.try_consume(now).expect("day room");
        }
        assert!(now < NOV13_1559_IST, "all spent before 15:59 IST");
        // 16:01 IST, same date: refused by the day tier.
        assert!(matches!(
            budget.try_consume(NOV13_1559_IST + 120),
            Err(OmsError::OrderBudgetExhausted { tier: "day", .. })
        ));
        // 23:59:59 IST, same date: still refused.
        let next_midnight = ist_day_start_secs(NOV13_1559_IST) + 86_400;
        assert!(matches!(
            budget.try_consume(next_midnight - 1),
            Err(OmsError::OrderBudgetExhausted { tier: "day", .. })
        ));
        // 00:00 IST the next date: admitted.
        budget
            .try_consume(next_midnight)
            .expect("a new IST date opens a new day window");
        assert_eq!(budget.used_today(), 1);
    }

    /// The IST day starts at 18:30 UTC of the previous UTC date.
    #[test]
    fn ist_day_start_is_ist_midnight() {
        // 2026-11-13 00:00 IST = 2026-11-12 18:30 UTC = 1_794_508_200.
        assert_eq!(ist_day_start_secs(NOV13_1559_IST), 1_794_508_200);
        assert_eq!(ist_day_start_secs(1_794_508_200), 1_794_508_200);
        assert_eq!(ist_day_start_secs(1_794_508_199), 1_794_508_200 - 86_400);
    }

    /// B2 review (2026-11-13): `give_back` undoes exactly one consume on
    /// every tier, so a full minute that gave one back admits one more.
    #[test]
    fn give_back_undoes_one_consume_on_every_tier() {
        let mut budget = OrderBudget::new();
        for _ in 0..OrderBudget::MAX_PER_MINUTE {
            budget.try_consume(1_000).expect("fills the minute");
        }
        assert!(budget.try_consume(1_000).is_err());
        budget.give_back();
        assert_eq!(budget.used_today(), OrderBudget::MAX_PER_MINUTE - 1);
        budget
            .try_consume(1_000)
            .expect("the given-back slot is free");
        assert!(budget.try_consume(1_000).is_err(), "and only that one");
        // Saturating: giving back on an empty budget stays at 0.
        let mut empty = OrderBudget::new();
        empty.give_back();
        assert_eq!(empty.used_today(), 0);
    }

    /// A cut order counts every piece on every tier, all or nothing, and
    /// `give_back` returns all of them.
    #[test]
    fn test_try_consume_many_now_and_left_now_count_to_the_limit() {
        let mut budget = OrderBudget::new();
        assert_eq!(budget.left_now(), OrderBudget::MAX_PER_MINUTE);
        budget.try_consume_many_now(3).expect("room");
        assert_eq!(budget.used_today(), 3);
        assert_eq!(budget.left_now(), OrderBudget::MAX_PER_MINUTE - 3);
        budget.give_back();
        assert_eq!(budget.used_today(), 0, "all three come back");
        budget.try_consume_many_now(0).expect("read as one");
        assert_eq!(budget.used_today(), 1);
        assert!(
            budget
                .try_consume_many_now(OrderBudget::MAX_PER_MINUTE)
                .is_err(),
            "one is used, so a whole minute does not fit"
        );
        assert_eq!(budget.used_today(), 1, "a refusal spends nothing");
    }

    /// More pieces than a tier holds wait for a clear window; they are never
    /// refused for good. `left_at` follows an expired window.
    #[test]
    fn test_left_at_and_a_request_bigger_than_the_minute() {
        let mut budget = OrderBudget::new();
        let big = OrderBudget::MAX_PER_MINUTE + 50;
        budget.consume_at(1_000, 1_000, 1).expect("one");
        assert!(budget.consume_at(1_001, 1_001, big).is_err());
        budget.consume_at(1_060, 1_060, big).expect("clear minute");
        assert_eq!(budget.left_at(1_061, 1_061), 0);
        assert_eq!(
            budget.left_at(1_120, 1_120),
            OrderBudget::MAX_PER_MINUTE,
            "the hour still holds more than one minute's worth"
        );
    }

    /// A wall clock stepping back across IST midnight never reopens the
    /// newer date's spent ceiling.
    #[test]
    fn a_backward_clock_step_never_reopens_the_day() {
        let mut budget = OrderBudget::new();
        let midnight = ist_day_start_secs(NOV13_1559_IST);
        budget.try_consume(midnight + 10).expect("first");
        assert_eq!(budget.used_today(), 1);
        budget.try_consume(midnight - 10).expect("second");
        assert_eq!(budget.used_today(), 2, "the newer date keeps its count");
    }

    /// B2 review round 5 (2026-11-13): a clock that steps forward past IST
    /// midnight and back counts on the newer date, the step back neither
    /// resets it nor adds to the old date. Fails under the old rolling
    /// window (the window started at 23:59:00 IST had not run 24 h, so the
    /// count kept climbing across the true midnight: 2, then 3) and under a
    /// calendar roll on `!=` (the step back reset the newer date to 1).
    #[test]
    fn a_backward_step_after_ist_midnight_counts_on_the_newer_date() {
        let mut budget = OrderBudget::new();
        let next_midnight = ist_day_start_secs(NOV13_1559_IST) + 86_400;
        budget
            .try_consume(next_midnight - 60)
            .expect("23:59:00 IST");
        assert_eq!(budget.used_today(), 1);
        budget
            .try_consume(next_midnight + 30)
            .expect("00:00:30 IST the next date");
        assert_eq!(budget.used_today(), 1, "the new IST date starts at 1");
        budget
            .try_consume(next_midnight - 30)
            .expect("stepped back to 23:59:30 IST");
        assert_eq!(budget.used_today(), 2, "counted on the newer date");
    }

    #[test]
    fn the_budget_is_o1_in_space_regardless_of_orders_placed() {
        // Three fixed-window counters, not a queue of timestamps. The whole
        // point: memory does not move with the number of orders.
        let baseline = std::mem::size_of::<OrderBudget>();
        let mut budget = OrderBudget::new();
        for i in 0..OrderBudget::MAX_PER_DAY {
            let _ = budget.try_consume(u64::from(i) * 60);
        }
        assert_eq!(
            std::mem::size_of_val(&budget),
            baseline,
            "the budget must not grow with usage"
        );
    }

    /// `Default` must be the SAME budget as `new()`, not a second definition.
    ///
    /// `OrderBudget::default()` is the shape a caller reaches for without
    /// thinking, and it currently delegates to `new()`. A future edit that
    /// spells the tiers out here instead would compile, pass every existing
    /// test (they all construct via `new()`), and hand that caller a
    /// different order budget than the one the vendor documents — a silent
    /// regulatory-limit divergence, not a crash.
    #[test]
    fn order_budget_default_is_the_documented_vendor_budget_not_a_second_definition() {
        let mut from_default = OrderBudget::default();
        let mut from_new = OrderBudget::new();

        // Same ceilings, tier by tier, proven by consuming to each boundary
        // rather than by reading private fields.
        for _ in 0..OrderBudget::MAX_PER_MINUTE {
            assert!(from_default.try_consume(0).is_ok());
            assert!(from_new.try_consume(0).is_ok());
        }
        assert!(
            from_default.try_consume(0).is_err(),
            "the default budget must bind at the documented 250/min"
        );
        assert!(
            from_new.try_consume(0).is_err(),
            "and `new()` must bind at exactly the same place"
        );
    }

    // -- 2026-11-28 (Cluster H1): the strict sliding 1-second window ---------

    const MS: u64 = 1_000_000;
    const SEC: u64 = 1_000 * MS;

    /// Runs `attempts` (nanosecond instants, in call order) through a window
    /// of `limit` and returns the admitted instants.
    fn admitted_by_window(limit: usize, attempts: &[u64]) -> Vec<u64> {
        let mut window = SlidingWindow::new(limit);
        let mut admitted = Vec::new();
        for &now in attempts {
            if window.would_admit(now) {
                window.record(now);
                admitted.push(now);
            }
        }
        admitted
    }

    /// Largest number of `times` inside any closed window `[t, t + 1 s]`.
    fn max_in_any_closed_second(times: &[u64]) -> usize {
        let mut sorted = times.to_vec();
        sorted.sort_unstable();
        let mut best = 0;
        for (i, &start) in sorted.iter().enumerate() {
            let end = start.saturating_add(SEC);
            let count = sorted[i..].iter().take_while(|&&t| t <= end).count();
            best = best.max(count);
        }
        best
    }

    #[test]
    fn test_window_never_admits_more_than_n_in_any_closed_second() {
        // The shape the GCRA let through: a full burst after an idle second,
        // then steady attempts. One attempt every 50 ms for 1.5 s.
        let attempts: Vec<u64> = (0..=30).map(|i| i * 50 * MS).collect();
        let admitted = admitted_by_window(10, &attempts);
        // 0..450 ms admitted (10), then nothing until more than 1 s after
        // 0 ms: 1,050 ms is the next, then 1,100 .. 1,500 as each old one ages out.
        let expected: Vec<u64> = (0..10)
            .map(|i| i * 50 * MS)
            .chain((21..=30).map(|i| i * 50 * MS))
            .collect();
        assert_eq!(admitted, expected);
        assert_eq!(max_in_any_closed_second(&admitted), 10);
    }

    #[test]
    fn test_window_exact_one_second_boundary_is_refused_one_nano_later_admitted() {
        let mut window = SlidingWindow::new(2);
        for now in [0, 10 * MS] {
            assert!(window.would_admit(now));
            window.record(now);
        }
        // Exactly 1 s after the oldest: the closed window [0, 1 s] would hold 3.
        assert!(!window.would_admit(SEC));
        assert!(window.would_admit(SEC + 1));
    }

    #[test]
    fn test_window_backward_or_equal_instant_is_conservative() {
        let mut window = SlidingWindow::new(3);
        for now in [5 * SEC, 5 * SEC + MS, 5 * SEC + 2 * MS] {
            window.record(now);
        }
        assert!(
            !window.would_admit(5 * SEC),
            "an equal instant stays inside the window"
        );
        assert!(
            !window.would_admit(SEC),
            "an earlier instant stays inside the window"
        );
        assert!(!window.would_admit(0), "and so does zero");
    }

    #[test]
    fn test_window_limit_one_admits_one_per_closed_second() {
        let attempts: Vec<u64> = (0..=40).map(|i| i * 100 * MS).collect();
        let admitted = admitted_by_window(1, &attempts);
        assert_eq!(admitted, vec![0, 1_100 * MS, 2_200 * MS, 3_300 * MS]);
    }

    #[test]
    fn test_window_off_above_slot_cap() {
        assert!(OrderRateLimiter::new(1).window.is_some());
        assert!(OrderRateLimiter::new(10).window.is_some());
        let at_cap = u32::try_from(WINDOW_SLOTS).unwrap_or(u32::MAX);
        assert!(OrderRateLimiter::new(at_cap).window.is_some());
        assert!(OrderRateLimiter::new(at_cap + 1).window.is_none());
        let unlimited = OrderRateLimiter::new(u32::MAX);
        assert!(unlimited.window.is_none());
        for _ in 0..1_000 {
            assert!(unlimited.check().is_ok(), "u32::MAX means never refuse");
        }
    }

    #[test]
    fn test_production_limit_has_the_window() {
        let limit = tickvault_common::constants::SEBI_MAX_ORDERS_PER_SECOND;
        assert!(
            usize::try_from(limit).unwrap_or(usize::MAX) <= WINDOW_SLOTS,
            "the SEBI cap must sit inside the strict window"
        );
        assert!(OrderRateLimiter::new(limit).window.is_some());
    }

    #[test]
    fn test_check_refuses_the_eleventh_within_one_second_and_counts_it() {
        let limiter = OrderRateLimiter::new(10);
        for _ in 0..10 {
            assert!(limiter.check().is_ok());
        }
        assert!(matches!(limiter.check(), Err(OmsError::RateLimited)));
    }

    /// A copy of the ring, to prove a refusal left it untouched.
    fn ring_of(limiter: &OrderRateLimiter) -> SlidingWindow {
        match limiter.window.as_ref() {
            Some(window) => match window.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            },
            None => SlidingWindow::new(1),
        }
    }

    /// Runs one decision at a fixed window instant, with the real GCRA.
    fn admit_at(limiter: &OrderRateLimiter, now: u64) -> bool {
        match limiter.window.as_ref() {
            Some(window) => limiter.admit_with(window, || now),
            None => false,
        }
    }

    #[test]
    fn test_window_refusal_spends_no_gcra_cell() {
        // Limit 2: GCRA burst 2, refilling one cell every 500 ms of REAL time.
        let limiter = OrderRateLimiter::new(2);
        assert!(admit_at(&limiter, 0));
        assert!(admit_at(&limiter, MS));
        // Let the real-time GCRA refill both cells.
        std::thread::sleep(Duration::from_millis(1_100));
        // The window (fixed clock, still inside the second) refuses ...
        let before = ring_of(&limiter);
        assert!(!admit_at(&limiter, 2 * MS));
        assert_eq!(
            ring_of(&limiter),
            before,
            "a refusal must not touch the ring"
        );
        // ... and the GCRA still holds both cells: two admissions in a row
        // once the window has room. Had the refusal asked the GCRA first, one
        // cell would be gone and the second admission below would fail.
        assert!(admit_at(&limiter, 2 * SEC));
        assert!(admit_at(&limiter, 2 * SEC + MS));
    }

    #[test]
    fn test_gcra_refusal_records_nothing_in_the_window() {
        // Window instants 2 s apart, so the window always has room; the GCRA
        // (burst 3, real time) is what refuses the fourth.
        let limiter = OrderRateLimiter::new(3);
        for i in 0..3 {
            assert!(admit_at(&limiter, i * 2 * SEC));
        }
        let before = ring_of(&limiter);
        assert!(
            !admit_at(&limiter, 6 * SEC),
            "the GCRA refuses inside its burst"
        );
        assert_eq!(
            ring_of(&limiter),
            before,
            "a GCRA refusal must not be recorded"
        );
    }

    #[test]
    fn test_window_survives_a_poisoned_lock() {
        let limiter = std::sync::Arc::new(OrderRateLimiter::new(2));
        let clone = std::sync::Arc::clone(&limiter);
        let joined = std::thread::spawn(move || {
            if let Some(window) = clone.window.as_ref() {
                let _guard = window.lock();
                panic!("poison the window lock");
            }
        })
        .join();
        assert!(joined.is_err(), "the helper thread panicked as intended");
        assert!(limiter.check().is_ok());
        assert!(limiter.check().is_ok());
        assert!(limiter.check().is_err());
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(512))]

        /// Whatever the timing (bursts, gaps, repeated and backward instants),
        /// no closed 1-second window ever holds more than `limit` admissions.
        #[test]
        fn proptest_window_never_exceeds_n_in_any_closed_second(
            limit in 1usize..=WINDOW_SLOTS,
            // Mostly bursts (gaps under 5 ms) so even a 64-order limit fills
            // its ring inside one second, mixed with long gaps.
            steps in proptest::collection::vec(
                (
                    proptest::prop_oneof![3 => 0u64..5 * MS, 1 => 0u64..400 * MS],
                    proptest::bool::weighted(0.05),
                ),
                1..400,
            ),
        ) {
            let mut now: u64 = 10 * SEC;
            let mut attempts = Vec::with_capacity(steps.len());
            for (gap, step_back) in steps {
                now = if step_back { now.saturating_sub(gap) } else { now.saturating_add(gap) };
                attempts.push(now);
            }
            let admitted = admitted_by_window(limit, &attempts);
            proptest::prop_assert!(max_in_any_closed_second(&admitted) <= limit);
        }

        /// The window never refuses while fewer than `limit` admissions sit
        /// inside the last second: it is strict, not starved.
        #[test]
        fn proptest_window_admits_whenever_room_remains(
            limit in 1usize..=16,
            gaps in proptest::collection::vec(
                proptest::prop_oneof![3 => 0u64..5 * MS, 1 => 0u64..300 * MS],
                1..200,
            ),
        ) {
            let mut window = SlidingWindow::new(limit);
            let mut admitted: Vec<u64> = Vec::new();
            let mut now: u64 = 0;
            for gap in gaps {
                now += gap;
                let inside = admitted.iter().filter(|&&t| now - t <= SEC).count();
                let would = window.would_admit(now);
                proptest::prop_assert_eq!(would, inside < limit);
                if would {
                    window.record(now);
                    admitted.push(now);
                }
            }
        }
    }

    #[test]
    fn test_restore_from_preserves_day_and_clamps_future_clock_skew() {
        let now_secs = 1_796_200_000_u64;
        let mut budget = OrderBudget::new();
        for _ in 0..5 {
            budget.try_consume(now_secs).expect("within budget");
        }
        let snap = budget.snapshot();
        assert_eq!(snap.minute.used, 5);
        assert_eq!(snap.hour.used, 5);
        assert_eq!(snap.day.used, 5);

        // Same minute/hour/day restores all three tiers.
        let mut same_window = OrderBudget::new();
        same_window.restore_from(snap, now_secs + 10);
        assert_eq!(same_window.snapshot().minute.used, 5);
        assert_eq!(same_window.snapshot().hour.used, 5);
        assert_eq!(same_window.used_today(), 5);

        // 2 hours later (same IST day) expires minute & hour but preserves day tier.
        let mut later_same_day = OrderBudget::new();
        later_same_day.restore_from(snap, now_secs + 7_200);
        assert_eq!(later_same_day.snapshot().minute.used, 0);
        assert_eq!(later_same_day.snapshot().hour.used, 0);
        assert_eq!(later_same_day.used_today(), 5);

        // Next IST day starts clean at 0.
        let mut next_day = OrderBudget::new();
        next_day.restore_from(snap, now_secs + 90_000);
        assert_eq!(next_day.used_today(), 0);

        // Far-future corrupt window_start_secs = u64::MAX must NOT lock out orders forever.
        let far_future = OrderBudgetSnapshot {
            minute: TierWindowSnapshot {
                used: OrderBudget::MAX_PER_MINUTE,
                window_start_secs: u64::MAX,
            },
            hour: TierWindowSnapshot {
                used: OrderBudget::MAX_PER_HOUR,
                window_start_secs: u64::MAX,
            },
            day: TierWindowSnapshot {
                used: OrderBudget::MAX_PER_DAY,
                window_start_secs: u64::MAX,
            },
        };
        let mut skew_safe = OrderBudget::new();
        skew_safe.restore_from(far_future, now_secs);
        assert!(skew_safe.try_consume(now_secs).is_ok());

        // Corrupt state exhausts the current IST day completely.
        let mut corrupt = OrderBudget::new();
        corrupt.exhaust_day_for_corrupt_state(now_secs);
        assert_eq!(corrupt.used_today(), OrderBudget::MAX_PER_DAY);
        assert!(matches!(
            corrupt.try_consume(now_secs),
            Err(OmsError::OrderBudgetExhausted { tier: "day", .. })
        ));
    }

    #[test]
    fn test_snapshot_at_boundary_zero_expired_and_monotonic_elapsed() {
        // Fresh unanchored budget: zero boundary returns all zeros.
        let empty = OrderBudget::new();
        let s0 = empty.snapshot_at(0);
        assert_eq!(s0.minute.used, 0);
        assert_eq!(s0.hour.used, 0);
        assert_eq!(s0.day.used, 0);

        // Monotonic anchored budget: unexpired minute/hour emit wall_now - elapsed,
        // zero wall_now saturates cleanly, and u64::MAX does not overflow.
        let mut live = OrderBudget::new();
        live.try_consume_now().expect("admit 1");
        let zero_wall = live.snapshot_at(0);
        assert_eq!(zero_wall.minute.used, 1);
        assert_eq!(zero_wall.minute.window_start_secs, 0);
        let max_wall = live.snapshot_at(u64::MAX);
        assert_eq!(max_wall.minute.used, 1);
        assert_eq!(max_wall.hour.used, 1);

        // Expired monotonic window emits (used=0, window_start_secs=0) even if
        // try_consume_now has not yet been called to roll the counter.
        let mut expired = OrderBudget::new();
        let now_anchor = 10_000_u64;
        expired.mono_anchor = Some((Instant::now(), now_anchor));
        expired.minute.used = 50;
        expired.minute.window_start_secs = now_anchor - 60;
        expired.hour.used = 200;
        expired.hour.window_start_secs = now_anchor - 3_600;
        let s_exp = expired.snapshot_at(1_796_200_000);
        assert_eq!(s_exp.minute.used, 0);
        assert_eq!(s_exp.minute.window_start_secs, 0);
        assert_eq!(s_exp.hour.used, 0);
        assert_eq!(s_exp.hour.window_start_secs, 0);
    }

    #[test]
    fn test_try_consume_now_admits_minute_quota_and_refuses_excess() {
        let mut budget = OrderBudget::new();
        for _ in 0..OrderBudget::MAX_PER_MINUTE {
            budget
                .try_consume_now()
                .expect("orders within per-minute ceiling must be admitted");
        }
        assert_eq!(budget.used_today(), OrderBudget::MAX_PER_MINUTE);
        let err = budget
            .try_consume_now()
            .expect_err("order past per-minute ceiling must be refused");
        assert!(
            matches!(
                err,
                OmsError::OrderBudgetExhausted {
                    tier: "minute",
                    limit,
                    ..
                } if limit == OrderBudget::MAX_PER_MINUTE
            ),
            "expected minute tier exhaustion, got {err:?}"
        );
        assert_eq!(
            budget.used_today(),
            OrderBudget::MAX_PER_MINUTE,
            "refused order must not burn day budget"
        );
    }

    #[test]
    fn test_try_consume_at_separates_monotonic_and_wall_clocks_atomically() {
        let mut budget = OrderBudget::new();
        let day_wall = 1_796_200_000_u64;
        // Fill the minute window at mono=1_000, wall=day_wall.
        for _ in 0..OrderBudget::MAX_PER_MINUTE {
            budget
                .try_consume_at(1_000, day_wall)
                .expect("within minute limit");
        }
        // Wall clock jumping forward by 120s must NOT roll the monotonic minute window!
        let err = budget
            .try_consume_at(1_010, day_wall + 120)
            .expect_err("minute tier must follow monotonic clock, not wall clock");
        assert!(matches!(
            err,
            OmsError::OrderBudgetExhausted { tier: "minute", .. }
        ));
        assert_eq!(
            budget.used_today(),
            OrderBudget::MAX_PER_MINUTE,
            "refusal must be atomic and consume zero from hour/day tiers"
        );

        // Advancing monotonic clock past 60s rolls the minute tier even if wall clock steps back.
        budget
            .try_consume_at(1_061, day_wall.saturating_sub(30))
            .expect("monotonic minute roll must admit even when wall clock stepped backward");
        assert_eq!(budget.used_today(), OrderBudget::MAX_PER_MINUTE + 1);
    }

    #[test]
    fn test_wave42_check_many_zero_never_consumes_or_rejects() {
        let limiter = OrderRateLimiter::new(1);
        // Zero-order check before any slots are used must not consume the sole slot.
        limiter
            .check_many(0)
            .expect("check_many(0) must be a no-op Ok(())");
        // The single slot must still be available.
        limiter
            .check_many(1)
            .expect("single slot must remain unused after check_many(0)");
        // Even when completely exhausted, check_many(0) must still succeed.
        assert!(limiter.check_many(1).is_err());
        limiter
            .check_many(0)
            .expect("check_many(0) must still succeed when limiter is saturated");
    }

    #[test]
    fn test_wave43_tier_window_u32_max_saturation_preserves_count_on_give_back() {
        let mut w = TierWindow::new(u32::MAX, 60);
        w.used = u32::MAX - 2;
        // Requesting 10 units at u32::MAX - 2 saturates to u32::MAX and reports exact delta = 2.
        let added = w.consume(10);
        assert_eq!(added, 2);
        assert_eq!(w.used, u32::MAX);
        // Returning the exact added delta leaves u32::MAX - 2 (not u32::MAX - 10!).
        w.give_back(added);
        assert_eq!(w.used, u32::MAX - 2);

        // OrderBudget::give_back is strictly idempotent across fresh, multi-spend, restored, and corrupt states.
        let mut b = OrderBudget::new();
        b.give_back();
        assert_eq!(b.used_today(), 0);
        b.try_consume_many_now(2).expect("consume 2");
        b.try_consume_many_now(1).expect("consume 1");
        assert_eq!(b.used_today(), 3);
        b.give_back();
        assert_eq!(b.used_today(), 2);
        b.give_back();
        assert_eq!(
            b.used_today(),
            2,
            "second give_back must be an idempotent no-op"
        );

        let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0);
        let snap = b.snapshot();
        let mut restored = OrderBudget::new();
        restored.try_consume_many_now(5).expect("pre-restore");
        restored.restore_from(snap, now);
        restored.give_back();
        assert_eq!(
            restored.used_today(),
            2,
            "restore_from must clear last_added so give_back cannot subtract pre-restore spend"
        );

        restored.exhaust_day_for_corrupt_state(now);
        let corrupt_used = restored.used_today();
        restored.give_back();
        assert_eq!(restored.used_today(), corrupt_used);
    }
}
