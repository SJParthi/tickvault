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

use std::sync::atomic::Ordering;

use concurrent_queue::PopError;

use crate::sync::{AtomicBool, AtomicUsize};

/// The busy-poll flag and the count of senders that keep the ring open.
#[derive(Debug)]
pub struct WakeGate {
    /// Set while the consumer polls and never sleeps; producers then skip the
    /// wake. See `FrameRingReceiver::set_busy_polling`.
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
    /// One sender, and a consumer that may sleep.
    #[must_use]
    pub fn new() -> Self {
        Self {
            busy_polling: AtomicBool::new(false),
            senders: AtomicUsize::new(1),
        }
    }

    /// Producer side, called AFTER the push: wakes the consumer unless it
    /// polls. One load; no read-modify-write.
    #[inline]
    pub fn after_push(&self, wake: impl FnOnce()) {
        // SeqCst, not Relaxed: paired with the consumer's SeqCst clear in
        // `set_busy_polling(false)`. A plain load on x86, `ldar` on ARM.
        if !self.busy_polling.load(Ordering::SeqCst) {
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

    /// Drops one strong sender. The last one closes the queue and then wakes
    /// the consumer, so it can see the close.
    pub fn drop_sender(&self, close: impl FnOnce(), wake: impl FnOnce()) {
        if self.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            close();
            wake();
        }
    }

    /// Whether every strong sender has gone.
    #[must_use]
    pub fn senders_gone(&self) -> bool {
        self.senders.load(Ordering::Acquire) == 0
    }

    /// Sets or clears the busy-poll flag. One `SeqCst` store.
    #[inline]
    pub fn set_busy_polling(&self, on: bool) {
        self.busy_polling.store(on, Ordering::SeqCst);
    }

    /// Whether the consumer has declared that it polls. One load.
    #[inline]
    #[must_use]
    pub fn is_busy_polling(&self) -> bool {
        self.busy_polling.load(Ordering::Relaxed)
    }

    /// Consumer side, called when the queue looked empty: everything that has
    /// to happen, in order, before it may sleep. `register` arms the wake;
    /// `pop` takes the next item.
    pub fn before_sleep<T>(
        &self,
        register: impl FnOnce(),
        mut pop: impl FnMut() -> Result<T, PopError>,
    ) -> BeforeSleep<T> {
        // A busy-poll flag left set would let producers skip the wake this
        // sleep depends on. Cleared before the check below, so a push that
        // skipped the wake is seen by it.
        if self.is_busy_polling() {
            self.set_busy_polling(false);
        }
        // Register BEFORE checking, so a push that lands after the check wakes
        // this consumer.
        register();
        match pop() {
            Ok(item) => return BeforeSleep::Return(Some(item)),
            Err(PopError::Closed) => return BeforeSleep::Return(None),
            Err(PopError::Empty) => {}
        }
        if self.senders_gone() {
            // Closed: deliver anything pushed just before the last drop.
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
    fn test_after_push_wakes_only_a_consumer_that_may_sleep() {
        let gate = WakeGate::default();
        let wakes = Cell::new(0);
        gate.after_push(|| wakes.set(wakes.get() + 1));
        assert_eq!(wakes.get(), 1);
        gate.set_busy_polling(true);
        assert!(gate.is_busy_polling());
        gate.after_push(|| wakes.set(wakes.get() + 1));
        assert_eq!(wakes.get(), 1, "a polling consumer is not woken");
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
    fn test_before_sleep_clears_the_flag_registers_then_checks() {
        let gate = WakeGate::new();
        gate.set_busy_polling(true);
        let steps = RefCell::new(Vec::new());
        let step = gate.before_sleep(
            || {
                steps
                    .borrow_mut()
                    .push(("register", gate.is_busy_polling()))
            },
            || {
                steps.borrow_mut().push(("check", gate.is_busy_polling()));
                Err::<u8, _>(PopError::Empty)
            },
        );
        assert_eq!(step, BeforeSleep::Sleep);
        assert_eq!(*steps.borrow(), [("register", false), ("check", false)]);
    }

    #[test]
    fn test_before_sleep_returns_an_item_a_close_or_the_last_item_after_the_senders_left() {
        let gate = WakeGate::new();
        assert_eq!(
            gate.before_sleep(|| {}, || Ok(7)),
            BeforeSleep::Return(Some(7))
        );
        assert_eq!(
            gate.before_sleep(|| {}, || Err::<u8, _>(PopError::Closed)),
            BeforeSleep::Return(None)
        );
        gate.drop_sender(|| {}, || {});
        let mut answers = [Err(PopError::Empty), Ok(9)].into_iter();
        assert_eq!(
            gate.before_sleep(|| {}, || answers.next().expect("two checks")),
            BeforeSleep::Return(Some(9))
        );
    }
}
