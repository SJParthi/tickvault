//! When the frame ring's consumer may sleep, and who wakes it.
//!
//! [`super::frame_ring`] is a queue plus a `tokio::sync::Notify`. The queue
//! (`concurrent-queue`) and the `Notify` are model-checked by their own
//! authors. What is ours is the ORDER of the steps around them, and that is
//! what lives here:
//!
//! - a producer pushes, THEN reads the busy-poll flag, THEN wakes;
//! - the last sender leaves the count, THEN closes the queue, THEN wakes;
//! - the consumer clears the busy-poll flag, THEN registers to be woken, THEN
//!   checks the queue and the sender count, and only then sleeps.
//!
//! Get any of those orders wrong and a frame waits in the ring for a drain
//! that is asleep, until another frame happens to arrive. So the steps are
//! passed in as closures and the atomics come from `crate::sync`: with the
//! `loom` feature, `tests/loom_frame_ring.rs` runs THIS code through every
//! interleaving of a push (or the last sender leaving) with a consumer going
//! to sleep (2026-12-24).
//!
//! Honest limit: Loom treats a `SeqCst` load or store as acquire/release, so
//! the model proves the order of the steps, not that the busy-poll flag needs
//! `SeqCst`. That argument is written at `FrameRingReceiver::set_busy_polling`
//! and exercised by the threaded tests in `frame_ring.rs`.
//!
//! Every method is O(1) with no lock and no allocation of its own
//! ([`WakeGate::upgrade_sender`] is a compare-and-swap loop).

#[cfg(feature = "loom")]
use loom::sync::atomic::fence;
use std::sync::atomic::Ordering;
#[cfg(not(feature = "loom"))]
use std::sync::atomic::fence;

use concurrent_queue::PopError;

use crate::sync::{AtomicBool, AtomicU8, AtomicUsize};

/// Consumer is running (or not yet parked in `before_sleep`): producers skip
/// `Notify::notify_one()` completely.
const CONSUMER_AWAKE: u8 = 0;

/// Consumer has registered on `Notify` and is about to sleep (or sleeping):
/// the first producer to observe this transitions it back to `CONSUMER_AWAKE`
/// and invokes `wake()`.
const CONSUMER_SLEEPING: u8 = 1;

/// Cache-line-isolated producer hot state (`consumer_parked` + immutable
/// `poll_only`) so `after_push` touches ONE isolated 64-byte cache line with
/// zero false sharing against `busy_polling`, `senders`, the queue, or `Notify`.
#[repr(C, align(64))]
#[derive(Debug)]
struct HotWakeState {
    /// Consumer sleep state (`CONSUMER_AWAKE` / `CONSUMER_SLEEPING`).
    /// Read on every wake-capable `after_push`; mutated only when the consumer
    /// parks or wakes.
    consumer_parked: AtomicU8,
    /// Immutable after construction: when `true`, the consumer only polls via
    /// `try_recv` and never sleeps in `before_sleep`, so `after_push` returns
    /// immediately before `fence(Ordering::SeqCst)`.
    poll_only: bool,
}

/// The parked-consumer wake state, busy-poll flag, and count of live strong
/// senders that keep the ring open.
#[repr(C)]
#[derive(Debug)]
pub struct WakeGate {
    /// Cache-line-aligned hot producer state (`consumer_parked` + `poll_only`).
    /// `after_push` touches only this single 64-byte line.
    hot: HotWakeState,
    /// Set while the consumer declares it polls and never sleeps; retained for
    /// spin/busy-poll observers. See `FrameRingReceiver::set_busy_polling`.
    busy_polling: AtomicBool,
    /// Live STRONG senders. Weak senders are not counted.
    senders: AtomicUsize,
}

/// What the consumer does after [`WakeGate::before_sleep`].
#[derive(Debug, PartialEq, Eq)]
pub enum BeforeSleep<T> {
    /// Return this from `recv`: an item, or `None` when the ring is closed
    /// and empty.
    Return(Option<T>),
    /// Nothing is queued and the consumer is registered: sleep.
    Sleep,
}

impl Default for WakeGate {
    fn default() -> Self {
        Self::new()
    }
}

impl WakeGate {
    /// One sender, and a consumer that starts awake (not yet parked).
    #[must_use]
    pub fn new() -> Self {
        Self {
            hot: HotWakeState {
                consumer_parked: AtomicU8::new(CONSUMER_AWAKE),
                poll_only: false,
            },
            busy_polling: AtomicBool::new(false),
            senders: AtomicUsize::new(1),
        }
    }

    /// One sender, and a consumer that polls strictly via `try_recv` and never
    /// sleeps in [`Self::before_sleep`]. `after_push` skips the `SeqCst` fence
    /// and wake check completely.
    #[must_use]
    pub fn new_poll_only() -> Self {
        Self {
            hot: HotWakeState {
                consumer_parked: AtomicU8::new(CONSUMER_AWAKE),
                poll_only: true,
            },
            busy_polling: AtomicBool::new(true),
            senders: AtomicUsize::new(1),
        }
    }

    /// Whether this gate was constructed as poll-only (never sleeps).
    #[inline]
    #[must_use]
    pub fn is_poll_only(&self) -> bool {
        self.hot.poll_only
    }

    /// Producer side, called AFTER the push: wakes the consumer ONLY if it has
    /// published `CONSUMER_SLEEPING` in [`Self::before_sleep`].
    ///
    /// Poll-only rings return immediately before the `SeqCst` fence (zero
    /// memory barrier and zero `Notify` traffic per push).
    ///
    /// Dekker ordering (wake-capable rings): paired with
    /// `consumer_parked.store(SLEEPING, SeqCst)` + `fence(SeqCst)` in
    /// [`Self::before_sleep`]. While the consumer is awake (steady-state hot
    /// path, including `DrainThreadPlan::Own` with `spin_before_park = 0`),
    /// this performs ZERO read-modify-writes and never touches `Notify`. When
    /// parked, a single `SLEEPING -> AWAKE` CAS coalesces bursts from
    /// concurrent readers into one wake.
    #[inline]
    pub fn after_push(&self, wake: impl FnOnce()) {
        if self.hot.poll_only {
            return;
        }
        fence(Ordering::SeqCst);
        if self.hot.consumer_parked.load(Ordering::Relaxed) == CONSUMER_SLEEPING
            && self
                .hot
                .consumer_parked
                .compare_exchange(
                    CONSUMER_SLEEPING,
                    CONSUMER_AWAKE,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
        {
            wake();
        }
    }

    /// Counts one more strong sender, cloned from a live one.
    pub fn add_sender(&self) {
        self.senders.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one more strong sender unless the last one has already gone.
    #[must_use]
    pub fn upgrade_sender(&self) -> bool {
        let mut current = self.senders.load(Ordering::Acquire);
        loop {
            if current == 0 {
                return false;
            }
            match self.senders.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    /// Drops one strong sender. The last one closes the queue and, on a
    /// wake-capable gate, wakes the consumer unconditionally so it can see
    /// the close.
    pub fn drop_sender(&self, close: impl FnOnce(), wake: impl FnOnce()) {
        if self.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            close();
            if !self.hot.poll_only {
                wake();
            }
        }
    }

    /// Whether every strong sender has gone.
    #[must_use]
    pub fn senders_gone(&self) -> bool {
        self.senders.load(Ordering::Acquire) == 0
    }

    /// Sets or clears the observer-only busy-poll flag. Setting `true` also
    /// marks the consumer awake so producers skip wakes.
    #[inline]
    pub fn set_busy_polling(&self, on: bool) {
        if on {
            self.after_wake();
        }
        self.busy_polling.store(on, Ordering::Relaxed);
    }

    /// Whether the consumer has declared that it polls. One load.
    #[inline]
    #[must_use]
    pub fn is_busy_polling(&self) -> bool {
        self.busy_polling.load(Ordering::Relaxed)
    }

    /// Whether the consumer has published that it is parked waiting for a wake.
    /// O(1), one relaxed load.
    #[inline]
    #[must_use]
    pub fn is_parked(&self) -> bool {
        self.hot.consumer_parked.load(Ordering::Relaxed) == CONSUMER_SLEEPING
    }

    /// Consumer side, called after waking from sleep or cancelling a pending
    /// `recv` future. Clears the parked flag if a producer has not already
    /// transitioned it to `CONSUMER_AWAKE`. O(1).
    #[inline]
    pub fn after_wake(&self) {
        if self.is_parked() {
            self.hot
                .consumer_parked
                .store(CONSUMER_AWAKE, Ordering::Release);
        }
    }

    /// Consumer side, called when the queue looked empty: everything that has
    /// to happen, in order, before it may sleep. `register` arms the wake;
    /// `pop` takes the next item.
    pub fn before_sleep<T>(
        &self,
        register: impl FnOnce(),
        mut pop: impl FnMut() -> Result<T, PopError>,
    ) -> BeforeSleep<T> {
        assert!(
            !self.hot.poll_only,
            "before_sleep called on a poll-only WakeGate"
        );
        if self.is_busy_polling() {
            self.set_busy_polling(false);
        }
        // Register BEFORE publishing `CONSUMER_SLEEPING`, so a producer that
        // observes `CONSUMER_SLEEPING` wakes this registered waiter directly.
        register();
        // Dekker step 1 (consumer): publish `CONSUMER_SLEEPING` with `SeqCst`
        // and a `SeqCst` fence BEFORE checking the queue and sender count,
        // paired with `after_push`'s `SeqCst` fence + load after `push`.
        self.hot
            .consumer_parked
            .store(CONSUMER_SLEEPING, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        match pop() {
            Ok(item) => {
                self.after_wake();
                return BeforeSleep::Return(Some(item));
            }
            Err(PopError::Closed) => {
                self.after_wake();
                return BeforeSleep::Return(None);
            }
            Err(PopError::Empty) => {}
        }
        if self.senders_gone() {
            // Closed: deliver anything pushed just before the last drop.
            self.after_wake();
            return BeforeSleep::Return(pop().ok());
        }
        BeforeSleep::Sleep
    }
}

// Plain `cfg(test)`, as in `silent_swap.rs`: the source guards know a test
// module by it. The Loom jobs run `--test loom_*` only, never these.
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn test_after_push_wakes_only_a_consumer_that_is_parked() {
        let gate = WakeGate::default();
        let wakes = Cell::new(0);
        // Awake consumer (default, even with busy_polling == false): zero wakes.
        assert!(!gate.is_parked());
        assert!(!gate.is_busy_polling());
        gate.after_push(|| wakes.set(wakes.get() + 1));
        assert_eq!(wakes.get(), 0, "an awake consumer is never woken");

        // Consumer parks via before_sleep -> first push wakes once and clears
        // the parked state; second push in the same burst coalesces to zero.
        let step = gate.before_sleep(|| {}, || Err::<u8, _>(PopError::Empty));
        assert_eq!(step, BeforeSleep::Sleep);
        assert!(gate.is_parked());
        gate.after_push(|| wakes.set(wakes.get() + 1));
        assert_eq!(wakes.get(), 1, "a parked consumer is woken once");
        assert!(!gate.is_parked(), "producer wake clears parked state");
        gate.after_push(|| wakes.set(wakes.get() + 1));
        assert_eq!(wakes.get(), 1, "subsequent burst pushes skip Notify");

        // Setting busy_polling clears a parked flag too.
        assert_eq!(
            gate.before_sleep(|| {}, || Err::<u8, _>(PopError::Empty)),
            BeforeSleep::Sleep
        );
        assert!(gate.is_parked());
        gate.set_busy_polling(true);
        assert!(gate.is_busy_polling());
        assert!(!gate.is_parked());
        gate.after_push(|| wakes.set(wakes.get() + 1));
        assert_eq!(wakes.get(), 1, "a polling consumer is not woken");
    }

    #[test]
    fn test_after_wake_clears_parked_state_and_is_idempotent() {
        let gate = WakeGate::new();
        assert!(!gate.is_parked());
        gate.after_wake();
        assert!(!gate.is_parked());

        assert_eq!(
            gate.before_sleep(|| {}, || Err::<u8, _>(PopError::Empty)),
            BeforeSleep::Sleep
        );
        assert!(gate.is_parked());
        gate.after_wake();
        assert!(!gate.is_parked());
        let woken = Cell::new(false);
        gate.after_push(|| woken.set(true));
        assert!(!woken.get(), "after_wake prevents spurious wake");
    }

    #[test]
    fn test_drop_sender_closes_then_wakes_once_and_upgrade_sender_then_refuses() {
        let gate = WakeGate::new();
        let steps = RefCell::new(Vec::new());
        let leave = || {
            gate.drop_sender(
                || steps.borrow_mut().push("close"),
                || steps.borrow_mut().push("wake"),
            );
        };
        gate.add_sender();
        assert!(gate.upgrade_sender());
        leave();
        leave();
        assert!(steps.borrow().is_empty() && !gate.senders_gone());
        leave();
        assert_eq!(*steps.borrow(), ["close", "wake"]);
        assert!(gate.senders_gone());
        assert!(!gate.upgrade_sender(), "a closed ring is not reopened");
    }

    #[test]
    fn test_senders_gone_only_after_every_add_sender_is_dropped() {
        let gate = WakeGate::new();
        gate.add_sender();
        gate.drop_sender(|| panic!("one sender is left"), || {});
        assert!(!gate.senders_gone());
        gate.drop_sender(|| {}, || {});
        assert!(gate.senders_gone());
    }

    #[test]
    fn test_before_sleep_clears_the_flag_registers_sets_parked_then_checks() {
        let gate = WakeGate::new();
        gate.set_busy_polling(true);
        let steps = RefCell::new(Vec::new());
        let step = gate.before_sleep(
            || {
                steps
                    .borrow_mut()
                    .push(("register", gate.is_busy_polling(), gate.is_parked()))
            },
            || {
                steps
                    .borrow_mut()
                    .push(("check", gate.is_busy_polling(), gate.is_parked()));
                Err::<u8, _>(PopError::Empty)
            },
        );
        assert_eq!(step, BeforeSleep::Sleep);
        assert_eq!(
            *steps.borrow(),
            [("register", false, false), ("check", false, true)]
        );
        assert!(gate.is_parked());
    }

    #[test]
    fn test_before_sleep_returns_an_item_a_close_or_the_last_item_after_the_senders_left() {
        let gate = WakeGate::new();
        assert_eq!(
            gate.before_sleep(|| {}, || Ok(7)),
            BeforeSleep::Return(Some(7))
        );
        assert!(!gate.is_parked(), "returning an item restores awake state");
        assert_eq!(
            gate.before_sleep(|| {}, || Err::<u8, _>(PopError::Closed)),
            BeforeSleep::Return(None)
        );
        assert!(!gate.is_parked(), "returning close restores awake state");
        gate.drop_sender(|| {}, || {});
        let mut answers = [Err(PopError::Empty), Ok(9)].into_iter();
        assert_eq!(
            gate.before_sleep(|| {}, || answers.next().expect("two checks")),
            BeforeSleep::Return(Some(9))
        );
        assert!(
            !gate.is_parked(),
            "returning final item restores awake state"
        );
    }

    #[test]
    fn test_consumer_parked_is_cache_line_aligned() {
        assert!(
            std::mem::align_of::<WakeGate>() >= 64,
            "WakeGate must be 64-byte aligned to isolate HotWakeState"
        );
        assert!(
            std::mem::size_of::<HotWakeState>() >= 64,
            "HotWakeState occupies its own 64-byte cache line"
        );
        assert_eq!(
            std::mem::offset_of!(WakeGate, hot),
            0,
            "HotWakeState must start at offset 0 of WakeGate"
        );
        assert!(
            std::mem::offset_of!(HotWakeState, poll_only) < 64,
            "poll_only must share HotWakeState's first 64-byte cache line with consumer_parked"
        );
        assert!(
            std::mem::offset_of!(WakeGate, busy_polling) >= 64,
            "busy_polling must be isolated onto a separate cache line from HotWakeState"
        );
        assert!(
            std::mem::offset_of!(WakeGate, senders) >= 64,
            "senders must be isolated onto a separate cache line from HotWakeState"
        );
    }

    #[test]
    fn test_new_poll_only_and_is_poll_only_skip_wakes_on_push_and_drop() {
        let wake_gate = WakeGate::new();
        assert!(!wake_gate.is_poll_only());

        let poll_gate = WakeGate::new_poll_only();
        assert!(poll_gate.is_poll_only());
        assert!(poll_gate.is_busy_polling());
        assert!(!poll_gate.is_parked());

        let wakes = Cell::new(0);
        poll_gate.after_push(|| wakes.set(wakes.get() + 1));
        assert_eq!(wakes.get(), 0, "poll-only after_push never wakes");

        let closed = Cell::new(false);
        poll_gate.drop_sender(|| closed.set(true), || wakes.set(wakes.get() + 1));
        assert!(closed.get(), "last sender drop still closes the queue");
        assert_eq!(wakes.get(), 0, "poll-only drop_sender skips Notify wake");
        assert!(poll_gate.senders_gone());
    }

    #[test]
    #[should_panic(expected = "before_sleep called on a poll-only WakeGate")]
    fn test_poll_only_before_sleep_panics_unconditionally() {
        let poll_gate = WakeGate::new_poll_only();
        let _ = poll_gate.before_sleep(|| {}, || Err::<u8, _>(PopError::Empty));
    }
}
