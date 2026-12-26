//! Circuit breaker for the Dhan REST API using atomic counters.
//!
//! Protects order submission from cascading failures when the Dhan API
//! is unreachable or returning errors.
//!
//! # States
//! - **Closed** (normal): requests flow through
//! - **Open** (failing): requests rejected immediately
//! - **Half-Open** (probing): one request allowed to test recovery
//!
//! # Configuration
//! - Failure threshold: consecutive failures before opening
//! - Reset timeout: time before transitioning from Open to Half-Open

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::sync::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use tracing::{error, info, warn};

use tickvault_common::constants::{
    OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD, OMS_CIRCUIT_BREAKER_RESET_SECS,
};

use super::types::OmsError;

/// Positive monotonic epoch base (1 year in ms) so `0` unambiguously means
/// "closed / not opened" and `1` unambiguously represents an already-expired
/// open window (`now_mono_ms() - 1 >> reset_timeout`) for deterministic tests
/// and loom models without sleeping or consulting wall clock (`SystemTime`).
const MONO_EPOCH_BASE_MS: u64 = 365 * 86_400 * 1_000;

// ---------------------------------------------------------------------------
// Circuit Breaker State
// ---------------------------------------------------------------------------

/// Current state of the circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    /// Normal operation — requests flow through.
    Closed,
    /// API is failing — requests rejected immediately.
    Open,
    /// Probing — one request allowed to test recovery.
    HalfOpen,
}

// ---------------------------------------------------------------------------
// OrderCircuitBreaker
// ---------------------------------------------------------------------------

/// Circuit breaker wrapping Dhan REST API calls.
///
/// Uses atomic counters and a monotonic `Instant` anchor (immune to NTP
/// wall-clock jumps) for lock-free state tracking.
/// Cold path — checked before each order submission.
pub struct OrderCircuitBreaker {
    /// Number of consecutive failures.
    consecutive_failures: AtomicU32,
    /// Failure threshold before opening the circuit.
    failure_threshold: u32,
    /// Monotonic timestamp (ms since `anchor` + [`MONO_EPOCH_BASE_MS`]) when
    /// the circuit was opened. `0` means not opened.
    opened_at_ms: AtomicU64,
    /// Monotonic clock anchor, lazily initialized on first timestamp read.
    anchor: OnceLock<Instant>,
    /// Duration before transitioning from Open to Half-Open.
    reset_timeout: Duration,
    /// Gate for Half-Open: only one probe request allowed.
    half_open_probe_sent: AtomicBool,
    /// `tv_circuit_breaker_state`, resolved once at first use instead of a
    /// registry lookup on every `check()` (about 80 ns with the production
    /// recorder, measured 2026-10-30). Resolved at first USE, not at
    /// construction, so it binds to the recorder installed at boot.
    state_gauge: OnceLock<metrics::Gauge>,
}

impl Default for OrderCircuitBreaker {
    fn default() -> Self {
        Self::new()
    }
}

impl OrderCircuitBreaker {
    /// Creates a new circuit breaker with configured thresholds.
    pub fn new() -> Self {
        Self {
            consecutive_failures: AtomicU32::new(0),
            failure_threshold: OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
            opened_at_ms: AtomicU64::new(0),
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_secs(OMS_CIRCUIT_BREAKER_RESET_SECS),
            half_open_probe_sent: AtomicBool::new(false),
            state_gauge: OnceLock::new(),
        }
    }

    /// A breaker already past its open window, waiting for its first probe.
    ///
    /// For the loom model only (audit H3): loom cannot advance the clock,
    /// so a model reaches HalfOpen by opening the circuit at monotonic ms 1
    /// (`MONO_EPOCH_BASE_MS - 1 >> reset_timeout`). Compiled only with `loom`.
    #[cfg(feature = "loom")]
    #[doc(hidden)]
    // TEST-EXEMPT: model constructor, exercised by every test in tests/loom_circuit_breaker.rs
    pub fn new_half_open_for_model() -> Self {
        Self {
            consecutive_failures: AtomicU32::new(OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD),
            failure_threshold: OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
            opened_at_ms: AtomicU64::new(1),
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_secs(OMS_CIRCUIT_BREAKER_RESET_SECS),
            half_open_probe_sent: AtomicBool::new(false),
            state_gauge: OnceLock::new(),
        }
    }

    /// Current monotonic timestamp in ms (`>= MONO_EPOCH_BASE_MS`), immune to
    /// wall-clock / NTP backward or forward jumps.
    fn now_mono_ms(&self) -> u64 {
        let anchor = *self.anchor.get_or_init(Instant::now);
        let elapsed = u64::try_from(anchor.elapsed().as_millis()).unwrap_or(u64::MAX);
        MONO_EPOCH_BASE_MS.saturating_add(elapsed)
    }

    /// Checks if a request is allowed through the circuit breaker.
    ///
    /// # Returns
    /// `Ok(())` if the request is allowed.
    ///
    /// # Errors
    /// `OmsError::CircuitBreakerOpen` if the circuit is open.
    pub fn check(&self) -> Result<(), OmsError> {
        self.check_inner().map(|_| ())
    }

    /// Cancel-safe version of [`Self::check`]: returns a [`HalfOpenProbeGuard`]
    /// that automatically releases the `HalfOpen` probe on `Drop` if dropped
    /// mid-`.await` without calling [`HalfOpenProbeGuard::record_success`],
    /// [`HalfOpenProbeGuard::record_failure`], [`HalfOpenProbeGuard::release_probe`],
    /// or [`HalfOpenProbeGuard::disarm`].
    ///
    /// When the breaker is `Closed`, the returned guard is disarmed so dropping
    /// it is a no-op and can never clear another caller's `HalfOpen` probe.
    pub fn check_guard(&self) -> Result<HalfOpenProbeGuard<'_>, OmsError> {
        let armed = self.check_inner()?;
        Ok(HalfOpenProbeGuard {
            breaker: self,
            armed,
        })
    }

    /// Owned RAII counterpart to [`Self::check_guard`] for `&mut self` async
    /// OMS methods where borrowing `&self.circuit_breaker` across `.await`
    /// would conflict with `&mut self` calls.
    pub(crate) fn check_owned_guard(
        self: &std::sync::Arc<Self>,
    ) -> Result<OwnedHalfOpenProbeGuard, OmsError> {
        let armed = self.check_inner()?;
        Ok(OwnedHalfOpenProbeGuard {
            breaker: std::sync::Arc::clone(self),
            armed,
        })
    }

    /// Core check returning `Ok(true)` when this call acquired the single
    /// `HalfOpen` probe, `Ok(false)` when admitted in `Closed` state, or
    /// `Err(OmsError::CircuitBreakerOpen)` when rejected.
    fn check_inner(&self) -> Result<bool, OmsError> {
        match self.state() {
            CircuitState::Closed => {
                self.state_gauge().set(0.0_f64);
                Ok(false)
            }
            CircuitState::HalfOpen => {
                self.state_gauge().set(2.0_f64);
                // Only allow one probe request in HalfOpen state.
                if self
                    .half_open_probe_sent
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    // A failed probe re-arms the open window and then frees
                    // this flag (record_failure). If we won the flag from that
                    // release, our HalfOpen reading above may predate the new
                    // window: re-read it and give the flag back while the
                    // circuit is open again, so a failed probe is never
                    // followed at once by another.
                    if self.state() != CircuitState::HalfOpen {
                        self.half_open_probe_sent.store(false, Ordering::Release);
                        warn!("circuit breaker re-opened after a failed probe — rejecting");
                        return Err(OmsError::CircuitBreakerOpen);
                    }
                    info!("circuit breaker HALF-OPEN — allowing one probe request");
                    Ok(true)
                } else {
                    warn!("circuit breaker HALF-OPEN — probe already in flight, rejecting");
                    Err(OmsError::CircuitBreakerOpen)
                }
            }
            CircuitState::Open => {
                self.state_gauge().set(1.0_f64);
                warn!("circuit breaker OPEN — Dhan API temporarily unavailable");
                Err(OmsError::CircuitBreakerOpen)
            }
        }
    }

    /// Records a successful API call — resets the failure counter.
    pub fn record_success(&self) {
        let prev = self.consecutive_failures.swap(0, Ordering::AcqRel);
        self.opened_at_ms.store(0, Ordering::Release);
        if prev >= self.failure_threshold {
            info!("circuit breaker CLOSED — Dhan API recovered");
        }
        self.half_open_probe_sent.store(false, Ordering::Release);
        self.state_gauge().set(0.0_f64);
    }

    /// Records a failed API call — saturating-increments the failure counter
    /// (never wraps `u32::MAX -> 0` to silently close an open circuit).
    ///
    /// If the threshold is reached, opens the circuit.
    pub fn record_failure(&self) {
        let prev = self
            .consecutive_failures
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                Some(c.saturating_add(1))
            })
            .unwrap_or(u32::MAX);
        let new_count = prev.saturating_add(1);

        if new_count >= self.failure_threshold {
            let now_ms = self.now_mono_ms();
            // Atomically set opened_at only if not already set (avoids TOCTOU race).
            if self
                .opened_at_ms
                .compare_exchange(0, now_ms, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.half_open_probe_sent.store(false, Ordering::Release);
                self.state_gauge().set(1.0_f64);
                // OMS-GAP-03: circuit breaker opened; critical severity.
                error!(
                    code = tickvault_common::error_code::ErrorCode::OmsGapCircuitBreaker.code_str(),
                    severity = tickvault_common::error_code::ErrorCode::OmsGapCircuitBreaker
                        .severity()
                        .as_str(),
                    failures = new_count,
                    threshold = self.failure_threshold,
                    "OMS-GAP-03: circuit breaker OPEN — Dhan API failures exceeded threshold. \
                     ALL order submissions blocked until recovery."
                );
            } else if self.half_open_probe_sent.load(Ordering::Acquire) {
                // Audit 2026-10-04 (found writing the H3 loom model): re-arm
                // the open window from now and free the probe so another probe
                // is allowed one reset timeout later.
                self.opened_at_ms.store(now_ms, Ordering::Release);
                self.half_open_probe_sent.store(false, Ordering::Release);
                self.state_gauge().set(1.0_f64);
                warn!(
                    failures = new_count,
                    "circuit breaker half-open probe failed — staying OPEN for another reset timeout"
                );
            }
        }
    }

    /// The cached `tv_circuit_breaker_state` handle (same name, no labels).
    fn state_gauge(&self) -> &metrics::Gauge {
        self.state_gauge
            .get_or_init(|| metrics::gauge!("tv_circuit_breaker_state"))
    }

    /// Returns the current circuit state.
    pub fn state(&self) -> CircuitState {
        let failures = self.consecutive_failures.load(Ordering::Acquire);
        if failures < self.failure_threshold {
            return CircuitState::Closed;
        }

        let opened_at = self.opened_at_ms.load(Ordering::Acquire);
        if opened_at == 0 {
            return CircuitState::Closed;
        }

        let elapsed_ms = self.now_mono_ms().saturating_sub(opened_at);
        let reset_timeout_ms = u64::try_from(self.reset_timeout.as_millis()).unwrap_or(u64::MAX);
        if elapsed_ms >= reset_timeout_ms {
            CircuitState::HalfOpen
        } else {
            CircuitState::Open
        }
    }

    /// Returns the current consecutive failure count.
    // TEST-EXEMPT: trivial atomic load getter, tested indirectly by circuit breaker state tests
    pub fn failure_count(&self) -> u32 {
        self.consecutive_failures.load(Ordering::Acquire)
    }

    /// Returns true if the circuit breaker transitioned from open/half-open
    /// to closed on the most recent `record_success()` call.
    /// Used by OMS engine to fire CircuitBreakerClosed notification.
    // TEST-EXEMPT: trivial threshold comparison, tested indirectly by OMS engine tests
    pub fn was_previously_open(&self, prev_failures: u32) -> bool {
        prev_failures >= self.failure_threshold
    }

    /// Gives back the HalfOpen probe that a `check()` just took, when the
    /// caller then refused the request itself before sending anything or the
    /// broker's answer was a class this breaker does not count (R19).
    ///
    /// Unconditionally clears `half_open_probe_sent` (`SeqCst`) so a probe flag
    /// can NEVER stay permanently latched and deadlock future HalfOpen recovery
    /// even if state changed between `check()` and `release_probe()`. Does not
    /// touch `consecutive_failures` or `opened_at_ms`. O(1), one atomic store.
    pub fn release_probe(&self) {
        self.half_open_probe_sent.store(false, Ordering::SeqCst);
    }

    /// Test seam: a breaker past its open window, waiting for its first
    /// probe (a unit test cannot sleep for the full reset timeout).
    #[cfg(test)]
    pub(crate) fn force_half_open_for_test(&self) {
        self.consecutive_failures
            .store(self.failure_threshold, Ordering::Release);
        self.opened_at_ms.store(1, Ordering::Release);
        self.half_open_probe_sent.store(false, Ordering::Release);
    }

    /// Resets the circuit breaker to closed state (operator override).
    pub fn reset(&self) {
        self.consecutive_failures.store(0, Ordering::Release);
        self.opened_at_ms.store(0, Ordering::Release);
        self.half_open_probe_sent.store(false, Ordering::Release);
        self.state_gauge().set(0.0_f64);
        info!("circuit breaker manually reset to CLOSED");
    }
}

/// Cancel-safe RAII guard for a `HalfOpen` probe acquired via
/// [`OrderCircuitBreaker::check_guard`].
///
/// Automatically calls [`OrderCircuitBreaker::release_probe`] on `Drop` if the
/// guard was armed (acquired in `HalfOpen` state) and not settled via
/// [`Self::record_success`], [`Self::record_failure`], [`Self::release_probe`],
/// or [`Self::disarm`]. Dropping an in-flight async future holding this guard
/// therefore NEVER deadlocks the circuit breaker in `HalfOpen`.
#[must_use = "dropping HalfOpenProbeGuard immediately releases the HalfOpen probe"]
pub struct HalfOpenProbeGuard<'a> {
    breaker: &'a OrderCircuitBreaker,
    armed: bool,
}

impl HalfOpenProbeGuard<'_> {
    /// Returns `true` if this guard currently owns an unsettled `HalfOpen` probe.
    #[must_use]
    pub fn is_armed(&self) -> bool {
        self.armed
    }

    /// Disarms the guard without calling `release_probe()` on drop (used when
    /// the caller settles the breaker directly via `record_success`/`record_failure`).
    pub fn disarm(&mut self) {
        self.armed = false;
    }

    /// Records a successful API call and disarms the guard.
    pub fn record_success(mut self) {
        self.armed = false;
        self.breaker.record_success();
    }

    /// Records a failed API call and disarms the guard.
    pub fn record_failure(mut self) {
        self.armed = false;
        self.breaker.record_failure();
    }

    /// Explicitly releases the `HalfOpen` probe (if armed) and disarms the guard.
    pub fn release_probe(mut self) {
        if self.armed {
            self.armed = false;
            self.breaker.release_probe();
        }
    }
}

impl Drop for HalfOpenProbeGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.breaker.release_probe();
        }
    }
}

/// Owned RAII guard for `&mut self` async OMS methods holding an
/// `Arc<OrderCircuitBreaker>`. Releases the `HalfOpen` probe on `Drop` if
/// dropped mid-`.await` without calling [`Self::disarm`].
#[must_use = "dropping OwnedHalfOpenProbeGuard immediately releases the HalfOpen probe"]
pub(crate) struct OwnedHalfOpenProbeGuard {
    breaker: std::sync::Arc<OrderCircuitBreaker>,
    armed: bool,
}

impl OwnedHalfOpenProbeGuard {
    /// Disarms the guard once the caller has settled the probe outcome
    /// (`record_success`, `record_failure`, or `release_probe`).
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Explicitly releases the `HalfOpen` probe (if armed) and disarms the
    /// guard so it never double-releases on drop or clears another caller's probe.
    // TEST-EXEMPT: trivial wrapper delegating to OrderCircuitBreaker::release_probe, exercised by OMS error policy tests
    pub(crate) fn release_probe(&mut self) {
        if self.armed {
            self.armed = false;
            self.breaker.release_probe();
        }
    }
}

impl Drop for OwnedHalfOpenProbeGuard {
    fn drop(&mut self) {
        if self.armed {
            self.breaker.release_probe();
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
    fn new_circuit_breaker_is_closed() {
        let cb = OrderCircuitBreaker::new();
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.check().is_ok());
    }

    #[test]
    fn opens_after_threshold_failures() {
        let cb = OrderCircuitBreaker::new();

        for _ in 0..OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
            cb.record_failure();
        }

        assert_eq!(cb.state(), CircuitState::Open);
        assert!(cb.check().is_err());
    }

    #[test]
    fn success_resets_failure_count() {
        let cb = OrderCircuitBreaker::new();

        // Record some failures (below threshold)
        cb.record_failure();
        cb.record_failure();
        assert_eq!(cb.state(), CircuitState::Closed);

        // Success resets
        cb.record_success();
        assert_eq!(cb.state(), CircuitState::Closed);

        // Can accumulate failures again from zero
        cb.record_failure();
        assert_eq!(cb.consecutive_failures.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn manual_reset_closes_circuit() {
        let cb = OrderCircuitBreaker::new();

        for _ in 0..OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
            cb.record_failure();
        }
        assert_eq!(cb.state(), CircuitState::Open);

        cb.reset();
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.check().is_ok());
    }

    #[test]
    fn below_threshold_stays_closed() {
        let cb = OrderCircuitBreaker::new();

        for _ in 0..(OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD - 1) {
            cb.record_failure();
        }

        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.check().is_ok());
    }

    #[test]
    fn circuit_states_are_distinct() {
        assert_ne!(CircuitState::Closed, CircuitState::Open);
        assert_ne!(CircuitState::Open, CircuitState::HalfOpen);
        assert_ne!(CircuitState::Closed, CircuitState::HalfOpen);
    }

    // --- Debug format tests ---

    #[test]
    fn circuit_state_debug_all_variants() {
        let closed = format!("{:?}", CircuitState::Closed);
        let open = format!("{:?}", CircuitState::Open);
        let half_open = format!("{:?}", CircuitState::HalfOpen);

        assert!(closed.contains("Closed"), "Debug for Closed: {closed}");
        assert!(open.contains("Open"), "Debug for Open: {open}");
        assert!(
            half_open.contains("HalfOpen"),
            "Debug for HalfOpen: {half_open}"
        );

        // All must be distinct strings
        assert_ne!(closed, open);
        assert_ne!(open, half_open);
        assert_ne!(closed, half_open);
    }

    #[test]
    fn circuit_state_debug_is_not_empty() {
        let states = [
            CircuitState::Closed,
            CircuitState::Open,
            CircuitState::HalfOpen,
        ];
        for state in &states {
            let debug = format!("{state:?}");
            assert!(!debug.is_empty(), "Debug for {state:?} must not be empty");
        }
    }

    #[test]
    fn circuit_state_clone_preserves_value() {
        let original = CircuitState::HalfOpen;
        let cloned = original;
        assert_eq!(original, cloned);
    }

    #[test]
    fn circuit_state_copy_semantics() {
        let a = CircuitState::Open;
        let b = a; // Copy
        assert_eq!(a, b); // Original still usable
    }

    // -----------------------------------------------------------------------
    // Recovery log emission: record_success after threshold failures
    // -----------------------------------------------------------------------

    #[test]
    fn record_success_after_threshold_failures_resets_to_closed() {
        let cb = OrderCircuitBreaker::new();

        // Trip the circuit breaker open
        for _ in 0..OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
            cb.record_failure();
        }
        assert_eq!(cb.state(), CircuitState::Open);

        // record_success resets the failure count and clears opened_at
        cb.record_success();
        assert_eq!(cb.state(), CircuitState::Closed);
        assert_eq!(cb.consecutive_failures.load(Ordering::Relaxed), 0);
        assert_eq!(cb.opened_at_ms.load(Ordering::Relaxed), 0);
        assert!(!cb.half_open_probe_sent.load(Ordering::Relaxed));
    }

    #[test]
    fn record_success_below_threshold_is_noop_on_state() {
        let cb = OrderCircuitBreaker::new();

        // A couple of failures, still closed
        cb.record_failure();
        cb.record_failure();
        assert_eq!(cb.state(), CircuitState::Closed);

        // record_success should reset counter to 0
        cb.record_success();
        assert_eq!(cb.consecutive_failures.load(Ordering::Relaxed), 0);
        assert_eq!(cb.state(), CircuitState::Closed);
    }

    // -----------------------------------------------------------------------
    // Half-open probe gate: CAS semantics
    // -----------------------------------------------------------------------

    #[test]
    fn half_open_allows_exactly_one_probe() {
        let cb = OrderCircuitBreaker {
            consecutive_failures: AtomicU32::new(OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD),
            failure_threshold: OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
            // Set opened_at far enough in the past to transition to HalfOpen
            opened_at_ms: AtomicU64::new(1),
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_secs(0), // Immediate transition
            half_open_probe_sent: AtomicBool::new(false),
            state_gauge: OnceLock::new(),
        };

        assert_eq!(cb.state(), CircuitState::HalfOpen);

        // First check in HalfOpen: probe allowed
        let first = cb.check();
        assert!(first.is_ok(), "first probe must be allowed");

        // Second check in HalfOpen: probe already in flight
        let second = cb.check();
        assert!(
            second.is_err(),
            "second probe must be rejected while first is in flight"
        );
        assert!(matches!(second.unwrap_err(), OmsError::CircuitBreakerOpen));
    }

    #[test]
    fn half_open_probe_reset_after_success() {
        let cb = OrderCircuitBreaker {
            consecutive_failures: AtomicU32::new(OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD),
            failure_threshold: OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
            opened_at_ms: AtomicU64::new(1),
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_secs(0),
            half_open_probe_sent: AtomicBool::new(false),
            state_gauge: OnceLock::new(),
        };

        assert_eq!(cb.state(), CircuitState::HalfOpen);

        // Send probe
        assert!(cb.check().is_ok());
        assert!(cb.half_open_probe_sent.load(Ordering::Relaxed));

        // Probe succeeds — record_success resets everything
        cb.record_success();
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(!cb.half_open_probe_sent.load(Ordering::Relaxed));

        // Now can send requests normally
        assert!(cb.check().is_ok());
    }

    /// Audit 2026-10-04: a failed half-open probe left the old open window
    /// and a spent probe flag in place, so the breaker read HalfOpen for ever
    /// and refused every request, the next probe included, until a manual
    /// reset. It must re-open for another reset timeout and then allow a new
    /// probe.
    #[test]
    fn test_regression_failed_half_open_probe_rearms_the_open_window() {
        let cb = OrderCircuitBreaker {
            consecutive_failures: AtomicU32::new(OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD),
            failure_threshold: OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
            opened_at_ms: AtomicU64::new(1),
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_secs(OMS_CIRCUIT_BREAKER_RESET_SECS),
            half_open_probe_sent: AtomicBool::new(false),
            state_gauge: OnceLock::new(),
        };
        assert_eq!(cb.state(), CircuitState::HalfOpen);
        assert!(cb.check().is_ok(), "the first probe is allowed");

        // The probe fails.
        cb.record_failure();

        assert_eq!(
            cb.state(),
            CircuitState::Open,
            "a failed probe re-opens the circuit for another reset timeout"
        );
        assert!(cb.opened_at_ms.load(Ordering::Relaxed) >= MONO_EPOCH_BASE_MS);
        assert!(!cb.half_open_probe_sent.load(Ordering::Relaxed));
        assert!(cb.check().is_err(), "no probe inside the new window");

        // Once the new window has passed, exactly one probe is allowed again.
        cb.opened_at_ms.store(1, Ordering::Relaxed);
        assert!(cb.check().is_ok(), "the next window allows a probe");
        assert!(cb.check().is_err(), "and only one");
    }

    /// A failure while open with no probe spent (a late failure from before
    /// the circuit opened) does not move the open window.
    #[test]
    fn test_late_failure_while_open_keeps_the_open_window() {
        let cb = OrderCircuitBreaker::new();
        for _ in 0..OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
            cb.record_failure();
        }
        let opened_at = cb.opened_at_ms.load(Ordering::Relaxed);
        assert_ne!(opened_at, 0);
        cb.record_failure();
        assert_eq!(cb.opened_at_ms.load(Ordering::Relaxed), opened_at);
        assert_eq!(cb.state(), CircuitState::Open);
    }

    // -----------------------------------------------------------------------
    // State timing: Open → HalfOpen transition
    // -----------------------------------------------------------------------

    #[test]
    fn open_transitions_to_half_open_after_timeout() {
        let cb = OrderCircuitBreaker::new();
        let now_ms = cb.now_mono_ms();
        cb.consecutive_failures
            .store(OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD, Ordering::Relaxed);
        cb.opened_at_ms.store(now_ms, Ordering::Relaxed);

        // Should be Open (not enough time elapsed)
        assert_eq!(cb.state(), CircuitState::Open);
    }

    #[test]
    fn open_with_expired_timeout_is_half_open() {
        let cb = OrderCircuitBreaker::new();
        let past = cb
            .now_mono_ms()
            .saturating_sub((OMS_CIRCUIT_BREAKER_RESET_SECS + 1) * 1_000);
        cb.consecutive_failures
            .store(OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD, Ordering::Relaxed);
        cb.opened_at_ms.store(past, Ordering::Relaxed);

        assert_eq!(cb.state(), CircuitState::HalfOpen);
    }

    #[test]
    fn state_closed_when_failures_at_threshold_but_opened_at_zero() {
        // Covers the defensive branch: opened_at == 0 with failures >= threshold.
        let cb = OrderCircuitBreaker {
            consecutive_failures: AtomicU32::new(OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD),
            failure_threshold: OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
            opened_at_ms: AtomicU64::new(0), // zero despite high failures
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_secs(OMS_CIRCUIT_BREAKER_RESET_SECS),
            half_open_probe_sent: AtomicBool::new(false),
            state_gauge: OnceLock::new(),
        };

        // Should return Closed because opened_at is 0 (defensive fallback)
        assert_eq!(cb.state(), CircuitState::Closed);
    }

    #[test]
    fn half_open_failure_reopens_circuit() {
        let cb = OrderCircuitBreaker {
            consecutive_failures: AtomicU32::new(OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD),
            failure_threshold: OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
            opened_at_ms: AtomicU64::new(1),
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_secs(0),
            half_open_probe_sent: AtomicBool::new(false),
            state_gauge: OnceLock::new(),
        };

        assert_eq!(cb.state(), CircuitState::HalfOpen);

        // Probe allowed
        assert!(cb.check().is_ok());

        // Probe fails — record_failure increments counter, keeps circuit open
        cb.record_failure();

        let state = cb.state();
        assert!(
            state == CircuitState::Open || state == CircuitState::HalfOpen,
            "after half-open failure, circuit must be Open or HalfOpen (not Closed)"
        );
    }

    // -----------------------------------------------------------------------
    // Recovery logging path: record_success when prev >= threshold
    // -----------------------------------------------------------------------

    #[test]
    fn record_success_recovery_resets_all_atomics() {
        let cb = OrderCircuitBreaker {
            consecutive_failures: AtomicU32::new(
                OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD.saturating_add(5),
            ),
            failure_threshold: OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
            opened_at_ms: AtomicU64::new(MONO_EPOCH_BASE_MS.saturating_sub(100_000)),
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_secs(0),
            half_open_probe_sent: AtomicBool::new(true),
            state_gauge: OnceLock::new(),
        };

        // Prev count was well above threshold — this triggers the recovery info! log
        cb.record_success();

        assert_eq!(cb.consecutive_failures.load(Ordering::Relaxed), 0);
        assert_eq!(cb.opened_at_ms.load(Ordering::Relaxed), 0);
        assert!(!cb.half_open_probe_sent.load(Ordering::Relaxed));
        assert_eq!(cb.state(), CircuitState::Closed);
    }

    #[test]
    fn record_success_below_threshold_no_recovery_log() {
        // When prev < threshold, the "recovery" log branch is NOT taken
        // but the state is still reset correctly.
        let cb = OrderCircuitBreaker {
            consecutive_failures: AtomicU32::new(1),
            failure_threshold: OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
            opened_at_ms: AtomicU64::new(0),
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_secs(OMS_CIRCUIT_BREAKER_RESET_SECS),
            half_open_probe_sent: AtomicBool::new(false),
            state_gauge: OnceLock::new(),
        };

        cb.record_success();
        assert_eq!(cb.consecutive_failures.load(Ordering::Relaxed), 0);
        assert_eq!(cb.state(), CircuitState::Closed);
    }

    // -----------------------------------------------------------------------
    // CAS race condition: half-open probe gate
    // -----------------------------------------------------------------------

    #[test]
    fn half_open_cas_gate_sequential_check() {
        // Simulate two sequential checks: first wins, second loses
        let cb = OrderCircuitBreaker {
            consecutive_failures: AtomicU32::new(OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD),
            failure_threshold: OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
            opened_at_ms: AtomicU64::new(1),
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_secs(0),
            half_open_probe_sent: AtomicBool::new(false),
            state_gauge: OnceLock::new(),
        };

        // First check: CAS succeeds (false → true)
        let r1 = cb.check();
        assert!(r1.is_ok());
        assert!(cb.half_open_probe_sent.load(Ordering::Relaxed));

        // Second check: CAS fails (already true)
        let r2 = cb.check();
        assert!(r2.is_err());
        assert!(matches!(r2.unwrap_err(), OmsError::CircuitBreakerOpen));

        // Third check also fails
        let r3 = cb.check();
        assert!(r3.is_err());
    }

    /// Audit B2 (2026-11-13): a probe taken by `check()` and then refused by
    /// the caller is given back, so the next request may probe.
    #[test]
    fn test_release_probe_after_force_half_open_for_test_frees_the_probe() {
        let cb = OrderCircuitBreaker::new();
        cb.force_half_open_for_test();
        assert!(cb.check().is_ok(), "first check takes the probe");
        assert!(cb.check().is_err(), "probe in flight");
        cb.release_probe();
        assert!(cb.check().is_ok(), "released probe can be taken again");
    }

    /// Wave-30 HIGH fix: `release_probe` unconditionally clears a stale
    /// `half_open_probe_sent` flag (preventing permanent probe deadlock even
    /// if the state changed between `check()` and `release_probe()`) while
    /// leaving `state()` (Closed / Open) and failure counts untouched.
    #[test]
    fn test_release_probe_clears_probe_flag_without_altering_state() {
        let cb = OrderCircuitBreaker::new();
        cb.release_probe();
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(!cb.half_open_probe_sent.load(Ordering::SeqCst));

        for _ in 0..OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
            cb.record_failure();
        }
        assert_eq!(cb.state(), CircuitState::Open);
        cb.half_open_probe_sent.store(true, Ordering::SeqCst);
        cb.release_probe();
        assert!(
            !cb.half_open_probe_sent.load(Ordering::SeqCst),
            "release_probe must unconditionally clear half_open_probe_sent to prevent deadlock"
        );
        assert_eq!(cb.state(), CircuitState::Open);
        assert_eq!(cb.failure_count(), OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD);

        // Once timeout elapses, a probe can immediately proceed (not deadlocked).
        cb.opened_at_ms.store(1, Ordering::SeqCst);
        assert_eq!(cb.state(), CircuitState::HalfOpen);
        assert!(cb.check().is_ok());
    }

    // -----------------------------------------------------------------------
    // Concurrent failures: multiple record_failure calls
    // -----------------------------------------------------------------------

    #[test]
    fn concurrent_failures_all_increment() {
        let cb = std::sync::Arc::new(OrderCircuitBreaker::new());

        // Spawn multiple threads that each call record_failure once
        let mut handles = vec![];
        for _ in 0..OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
            let cb_clone = std::sync::Arc::clone(&cb);
            handles.push(std::thread::spawn(move || {
                cb_clone.record_failure();
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }

        // All failures should have been counted
        assert!(
            cb.consecutive_failures.load(Ordering::Relaxed)
                >= OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD
        );
        // The circuit should be open
        assert_ne!(cb.state(), CircuitState::Closed);
    }

    #[test]
    fn concurrent_success_and_failure_no_panic() {
        // Stress test: interleave success and failure calls
        let cb = std::sync::Arc::new(OrderCircuitBreaker::new());

        let mut handles = vec![];
        for i in 0..20_u32 {
            let cb_clone = std::sync::Arc::clone(&cb);
            handles.push(std::thread::spawn(move || {
                if i % 2 == 0 {
                    cb_clone.record_failure();
                } else {
                    cb_clone.record_success();
                }
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }

        // No panic — final state is either Closed or Open depending on race
        let state = cb.state();
        assert!(
            state == CircuitState::Closed
                || state == CircuitState::Open
                || state == CircuitState::HalfOpen,
        );
    }

    // -----------------------------------------------------------------------
    // Half-Open timing: just at the boundary
    // -----------------------------------------------------------------------

    #[test]
    fn open_exactly_at_reset_timeout_is_half_open() {
        let reset_secs = 60_u64;
        let cb = OrderCircuitBreaker {
            consecutive_failures: AtomicU32::new(OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD),
            failure_threshold: OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD,
            opened_at_ms: AtomicU64::new(0),
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_secs(reset_secs),
            half_open_probe_sent: AtomicBool::new(false),
            state_gauge: OnceLock::new(),
        };
        let opened_at = cb.now_mono_ms().saturating_sub(reset_secs * 1_000);
        cb.opened_at_ms.store(opened_at, Ordering::Relaxed);

        // elapsed_ms >= reset_timeout_ms → HalfOpen
        assert_eq!(cb.state(), CircuitState::HalfOpen);
    }

    #[test]
    fn test_monotonic_clock_is_nondecreasing_and_immune_to_wall_clock() {
        let cb = OrderCircuitBreaker::new();
        let t1 = cb.now_mono_ms();
        let t2 = cb.now_mono_ms();
        assert!(t1 >= MONO_EPOCH_BASE_MS);
        assert!(t2 >= t1, "monotonic clock must never move backward");

        // Sub-second reset timeout transitions accurately via monotonic Instant.
        let fast = OrderCircuitBreaker {
            consecutive_failures: AtomicU32::new(0),
            failure_threshold: 1,
            opened_at_ms: AtomicU64::new(0),
            anchor: OnceLock::new(),
            reset_timeout: Duration::from_millis(200),
            half_open_probe_sent: AtomicBool::new(false),
            state_gauge: OnceLock::new(),
        };
        fast.record_failure();
        assert_eq!(fast.state(), CircuitState::Open);
        std::thread::sleep(Duration::from_millis(220));
        assert_eq!(fast.state(), CircuitState::HalfOpen);
        assert!(fast.check().is_ok());
    }

    // -----------------------------------------------------------------------
    // record_failure CAS: only first opener sets opened_at
    // -----------------------------------------------------------------------

    #[test]
    fn record_failure_cas_only_first_sets_opened_at() {
        let cb = OrderCircuitBreaker::new();

        // Fill up to threshold
        for _ in 0..OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
            cb.record_failure();
        }

        let first_opened = cb.opened_at_ms.load(Ordering::Relaxed);
        assert!(
            first_opened >= MONO_EPOCH_BASE_MS,
            "opened_at_ms must be set after threshold"
        );

        // Additional failure should NOT change opened_at (CAS fails because != 0)
        cb.record_failure();
        let second_opened = cb.opened_at_ms.load(Ordering::Relaxed);
        assert_eq!(
            first_opened, second_opened,
            "opened_at must not change on subsequent failures"
        );
    }

    // -----------------------------------------------------------------------
    // Default impl
    // -----------------------------------------------------------------------

    #[test]
    fn default_creates_closed_circuit_breaker() {
        let cb = OrderCircuitBreaker::default();
        assert_eq!(cb.state(), CircuitState::Closed);
        assert_eq!(cb.failure_threshold, OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD);
    }

    #[test]
    fn test_circuit_breaker_metric() {
        let cb = OrderCircuitBreaker::new();
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.check().is_ok());

        for _ in 0..OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
            cb.record_failure();
        }
        assert_eq!(cb.state(), CircuitState::Open);
        assert!(matches!(cb.check(), Err(OmsError::CircuitBreakerOpen)));

        cb.force_half_open_for_test();
        assert_eq!(cb.state(), CircuitState::HalfOpen);
        assert!(cb.check().is_ok());

        cb.record_success();
        assert_eq!(cb.state(), CircuitState::Closed);
        assert_eq!(cb.failure_count(), 0);
        // Cached gauge handle stays bound across every state transition.
        assert!(cb.state_gauge.get().is_some());
    }

    #[test]
    fn test_check_guard_is_armed_and_drop_releases_probe() {
        let cb = OrderCircuitBreaker::new();

        // 1. Closed state: check_guard returns disarmed guard; dropping is a no-op.
        let closed_guard = cb.check_guard().expect("closed admits");
        assert!(!closed_guard.is_armed());
        drop(closed_guard);
        assert_eq!(cb.state(), CircuitState::Closed);

        // 2. HalfOpen state: check_guard acquires single probe; second check fails while held;
        //    dropping the guard without settling automatically releases the probe!
        cb.force_half_open_for_test();
        {
            let guard = cb.check_guard().expect("first HalfOpen probe admitted");
            assert!(guard.is_armed());
            assert!(
                matches!(cb.check_guard(), Err(OmsError::CircuitBreakerOpen)),
                "second probe must be rejected while first guard is held"
            );
            // Drop `guard` without calling record_success/record_failure/release_probe/disarm
        }
        // Probe must now be released, allowing a fresh probe!
        let guard2 = cb
            .check_guard()
            .expect("probe must be released after prior guard dropped");
        assert!(guard2.is_armed());
        guard2.release_probe();
        assert_eq!(cb.state(), CircuitState::HalfOpen);

        // 3. Explicit record_failure re-arms open window and frees probe flag.
        let guard3 = cb.check_guard().expect("probe after explicit release");
        guard3.record_failure();
        assert_eq!(cb.state(), CircuitState::Open);

        // 4. Explicit disarm prevents Drop from clearing another probe.
        cb.force_half_open_for_test();
        let mut guard4 = cb.check_guard().expect("probe for disarm test");
        assert!(guard4.is_armed());
        guard4.disarm();
        assert!(!guard4.is_armed());
        drop(guard4);
        assert!(
            matches!(cb.check_guard(), Err(OmsError::CircuitBreakerOpen)),
            "disarmed guard drop must NOT release the probe flag"
        );
        cb.release_probe();

        // 5. Explicit record_success closes the breaker cleanly.
        let guard5 = cb.check_guard().expect("probe for recovery");
        guard5.record_success();
        assert_eq!(cb.state(), CircuitState::Closed);
        assert_eq!(cb.failure_count(), 0);
    }

    #[test]
    fn test_check_owned_guard_drop_and_disarm() {
        let cb = std::sync::Arc::new(OrderCircuitBreaker::new());
        cb.force_half_open_for_test();

        // Dropping an armed OwnedHalfOpenProbeGuard releases the probe.
        {
            let _guard = cb.check_owned_guard().expect("owned HalfOpen probe");
            assert!(matches!(
                cb.check_owned_guard(),
                Err(OmsError::CircuitBreakerOpen)
            ));
        }
        // Subsequent probe succeeds immediately.
        let mut guard = cb
            .check_owned_guard()
            .expect("probe released on owned guard drop");
        guard.disarm();
        drop(guard);
        // Disarmed drop did not clear the flag; explicit record_success recovers.
        assert!(matches!(cb.check(), Err(OmsError::CircuitBreakerOpen)));
        cb.record_success();
        assert_eq!(cb.state(), CircuitState::Closed);
    }

    #[test]
    fn test_wave43_failure_count_saturates_at_u32_max_and_guard_release_probe() {
        let cb = std::sync::Arc::new(OrderCircuitBreaker::new());
        for _ in 0..OMS_CIRCUIT_BREAKER_FAILURE_THRESHOLD {
            cb.record_failure();
        }
        assert_eq!(cb.state(), CircuitState::Open);
        cb.consecutive_failures.store(u32::MAX, Ordering::Release);
        // Recording another failure at u32::MAX must saturate at u32::MAX (never wrap to 0/Closed!).
        cb.record_failure();
        assert_eq!(cb.failure_count(), u32::MAX);
        assert_eq!(cb.state(), CircuitState::Open);

        // OwnedHalfOpenProbeGuard::release_probe releases once and disarms so drop is a no-op.
        cb.force_half_open_for_test();
        let mut g1 = cb.check_owned_guard().expect("probe 1");
        assert!(matches!(
            cb.check_owned_guard(),
            Err(OmsError::CircuitBreakerOpen)
        ));
        g1.release_probe();
        // Second caller can now acquire the probe; dropping g1 must NOT stomp g2's probe!
        let g2 = cb.check_owned_guard().expect("probe 2");
        drop(g1);
        assert!(
            matches!(cb.check_owned_guard(), Err(OmsError::CircuitBreakerOpen)),
            "dropping an already-released guard must not release another caller's probe"
        );
        drop(g2);
    }
}
