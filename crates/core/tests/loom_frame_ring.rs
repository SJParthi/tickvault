//! Loom model of the frame ring's sleep and wake (2026-12-24).
//!
//! The code under test is the REAL [`WakeGate`]: the steps a producer takes
//! after a push, the steps the last sender takes when it leaves, and the steps
//! the drain takes before it sleeps. Under the crate's `loom` feature its
//! atomics are Loom's, so every interleaving of those steps is run.
//!
//! The queue and the `Notify` around it are stand-ins with the two rules the
//! gate relies on (`concurrent-queue` and `tokio` test their own): a closed
//! queue still hands out what is in it, and a wake sent while nobody is
//! registered is kept as one permit.
//!
//! What a pass means: a frame pushed while the drain goes to sleep is always
//! delivered, and so is the end of the ring. A lost wake leaves the drain
//! asleep with nobody to wake it, which Loom reports as a deadlock. The last test
//! also runs the steps in two wrong orders, to show that the model would see it.
//!
//! Run with:
//!   cargo test -p tickvault-core --features loom --test loom_frame_ring

#[cfg(feature = "loom")]
mod loom_tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};

    use concurrent_queue::PopError;
    use loom::sync::{Arc, Condvar, Mutex};
    use loom::thread;
    use tickvault_core::websocket::frame_ring_wake::{BeforeSleep, WakeGate};

    /// The queue: items first, then the close.
    struct Queue(Mutex<(VecDeque<u32>, bool)>);

    impl Queue {
        fn push(&self, item: u32) {
            let mut queue = self.0.lock().expect("queue");
            assert!(!queue.1, "a frame pushed into a closed ring");
            queue.0.push_back(item);
        }

        fn close(&self) {
            self.0.lock().expect("queue").1 = true;
        }

        fn pop(&self) -> Result<u32, PopError> {
            let mut queue = self.0.lock().expect("queue");
            match (queue.0.pop_front(), queue.1) {
                (Some(item), _) => Ok(item),
                (None, true) => Err(PopError::Closed),
                (None, false) => Err(PopError::Empty),
            }
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Waiter {
        Away,
        Registered,
        /// Woken, by a stored permit (`false`) or a direct wake (`true`).
        Woken(bool),
    }

    /// `tokio::sync::Notify` for one waiter.
    struct Notify {
        state: Mutex<(bool, Waiter)>,
        wake: Condvar,
    }

    impl Notify {
        fn notify_one(&self) {
            let mut state = self.state.lock().expect("notify");
            if state.1 == Waiter::Registered {
                state.1 = Waiter::Woken(true);
                self.wake.notify_one();
            } else {
                state.0 = true;
            }
        }

        /// `Notified::enable`: takes a stored permit, or registers.
        fn enable(&self) {
            let mut state = self.state.lock().expect("notify");
            state.1 = if std::mem::take(&mut state.0) {
                Waiter::Woken(false)
            } else {
                Waiter::Registered
            };
        }

        /// Awaiting the enabled `Notified`.
        fn wait(&self) {
            let mut state = self.state.lock().expect("notify");
            while !matches!(state.1, Waiter::Woken(_)) {
                state = self.wake.wait(state).expect("notify");
            }
            state.1 = Waiter::Away;
        }

        /// Dropping the enabled `Notified` unawaited: a direct wake that was
        /// not used is kept as a permit.
        fn leave(&self) {
            let mut state = self.state.lock().expect("notify");
            state.0 |= state.1 == Waiter::Woken(true);
            state.1 = Waiter::Away;
        }
    }

    struct Ring {
        gate: WakeGate,
        queue: Queue,
        notify: Notify,
    }

    impl Ring {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                gate: WakeGate::new(),
                queue: Queue(Mutex::new((VecDeque::new(), false))),
                notify: Notify {
                    state: Mutex::new((false, Waiter::Away)),
                    wake: Condvar::new(),
                },
            })
        }

        fn new_poll_only() -> Arc<Self> {
            Arc::new(Self {
                gate: WakeGate::new_poll_only(),
                queue: Queue(Mutex::new((VecDeque::new(), false))),
                notify: Notify {
                    state: Mutex::new((false, Waiter::Away)),
                    wake: Condvar::new(),
                },
            })
        }

        fn send(&self, item: u32) {
            self.queue.push(item);
            self.gate.after_push(|| self.notify.notify_one());
        }

        fn drop_sender(&self) {
            self.gate
                .drop_sender(|| self.queue.close(), || self.notify.notify_one());
        }

        /// `FrameRingReceiver::recv`, with a thread for the task.
        fn recv(&self) -> Option<u32> {
            loop {
                match self.queue.pop() {
                    Ok(item) => return Some(item),
                    Err(PopError::Closed) => return None,
                    Err(PopError::Empty) => {}
                }
                let step = self
                    .gate
                    .before_sleep(|| self.notify.enable(), || self.queue.pop());
                match step {
                    BeforeSleep::Return(item) => {
                        self.notify.leave();
                        return item;
                    }
                    BeforeSleep::Sleep => {
                        self.notify.wait();
                        self.gate.after_wake();
                    }
                }
            }
        }
    }

    fn model(f: impl Fn() + Sync + Send + 'static) {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(f);
    }

    #[test]
    fn a_push_and_the_close_racing_a_sleep_are_never_missed() {
        for busy_poll_left_set in [false, true] {
            model(move || {
                let ring = Ring::new();
                ring.gate.set_busy_polling(busy_poll_left_set);
                let sender = Arc::clone(&ring);
                let producer = thread::spawn(move || {
                    sender.send(1);
                    sender.send(2);
                    sender.drop_sender();
                });
                assert_eq!(ring.recv(), Some(1));
                assert_eq!(ring.recv(), Some(2));
                assert_eq!(ring.recv(), None);
                producer.join().expect("producer");
            });
        }
    }

    #[test]
    fn two_producers_racing_a_sleep_deliver_both_frames_then_the_end() {
        model(|| {
            let ring = Ring::new();
            ring.gate.add_sender();
            let producers = [10, 20].map(|item| {
                let sender = Arc::clone(&ring);
                thread::spawn(move || {
                    sender.send(item);
                    sender.drop_sender();
                })
            });
            let got = [ring.recv(), ring.recv()];
            assert!(
                got == [Some(10), Some(20)] || got == [Some(20), Some(10)],
                "{got:?}"
            );
            assert_eq!(ring.recv(), None);
            for producer in producers {
                producer.join().expect("producer");
            }
        });
    }

    /// DT1 parked-consumer Loom proof: 2 producers + 1 consumer + spurious
    /// wake (stale permit) + close. Every interleaving delivers both items and
    /// observes close without stranding a frame or deadlocking.
    #[test]
    fn two_producers_one_consumer_with_spurious_wake_and_close_never_deadlocks() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(2);
        builder.check(|| {
            let ring = Ring::new();
            ring.gate.add_sender();
            // Plant a stale permit so the consumer's first park can wake
            // spuriously with an empty queue and re-park via `after_wake()`.
            ring.notify.notify_one();
            let producers = [100, 200].map(|item| {
                let sender = Arc::clone(&ring);
                thread::spawn(move || {
                    sender.send(item);
                    sender.drop_sender();
                })
            });
            let got = [ring.recv(), ring.recv()];
            assert!(
                got == [Some(100), Some(200)] || got == [Some(200), Some(100)],
                "{got:?}"
            );
            assert_eq!(ring.recv(), None);
            for producer in producers {
                producer.join().expect("producer");
            }
        });
    }

    /// DT1 cancellation proof (`tokio::select!` cancelling a parked `recv`):
    /// consumer enters `before_sleep`, abandons the wait (`leave` + `after_wake`),
    /// then resumes `recv()` while a producer pushes and closes. No frame is
    /// ever stranded across the cancel/re-park boundary.
    #[test]
    fn cancelled_park_restores_awake_and_next_sleep_never_strands() {
        model(|| {
            let ring = Ring::new();
            let sender = Arc::clone(&ring);
            let producer = thread::spawn(move || {
                sender.send(42);
                sender.drop_sender();
            });
            let step = ring
                .gate
                .before_sleep(|| ring.notify.enable(), || ring.queue.pop());
            let first = match step {
                BeforeSleep::Return(item) => {
                    ring.notify.leave();
                    item
                }
                BeforeSleep::Sleep => {
                    // Simulate `tokio::select!` dropping the parked `recv` future:
                    // `ParkGuard::drop` (`after_wake`) runs BEFORE `Notified::drop` (`leave`).
                    ring.gate.after_wake();
                    ring.notify.leave();
                    ring.recv()
                }
            };
            assert_eq!(first, Some(42));
            assert_eq!(ring.recv(), None);
            producer.join().expect("producer");
        });
    }

    /// DT1 hot-path invariant: while the consumer is awake (never called
    /// `before_sleep`, even with `busy_polling == false`), `after_push` invokes
    /// `wake()` ZERO times.
    #[test]
    fn awake_consumer_skips_notify_even_with_busy_polling_false() {
        model(|| {
            let ring = Ring::new();
            assert!(!ring.gate.is_busy_polling());
            assert!(!ring.gate.is_parked());
            let wakes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let w = std::sync::Arc::clone(&wakes);
            ring.queue.push(7);
            ring.gate.after_push(|| {
                w.fetch_add(1, Ordering::Relaxed);
                ring.notify.notify_one();
            });
            assert_eq!(wakes.load(Ordering::Relaxed), 0);
            assert_eq!(ring.recv(), Some(7));
        });
    }

    #[test]
    fn a_weak_sender_never_reopens_a_ring_whose_last_sender_left() {
        model(|| {
            let ring = Ring::new();
            let last = Arc::clone(&ring);
            let leaver = thread::spawn(move || last.drop_sender());
            if ring.gate.upgrade_sender() {
                ring.send(5);
                assert_eq!(ring.recv(), Some(5));
                ring.drop_sender();
            }
            assert_eq!(ring.recv(), None);
            leaver.join().expect("leaver");
            assert!(ring.gate.senders_gone());
        });
    }

    /// Runs one push against `fall_asleep` and reports whether any
    /// interleaving left a frame in the ring with the drain asleep and no wake
    /// on its way.
    fn strands_a_frame(
        push: impl Fn(&Ring) + Copy + Send + Sync + 'static,
        fall_asleep: impl Fn(&Ring) + Copy + Send + Sync + 'static,
    ) -> bool {
        let stranded = std::sync::Arc::new(AtomicBool::new(false));
        let seen = std::sync::Arc::clone(&stranded);
        model(move || {
            let ring = Ring::new();
            ring.gate.set_busy_polling(true);
            let sender = Arc::clone(&ring);
            let producer = thread::spawn(move || push(&sender));
            fall_asleep(&ring);
            producer.join().expect("producer");
            let asleep = ring.notify.state.lock().expect("notify").1 == Waiter::Registered;
            if asleep && ring.queue.pop().is_ok() {
                seen.store(true, Ordering::Relaxed);
            }
        });
        stranded.load(Ordering::Relaxed)
    }

    /// The real order never strands a frame, and the model can tell: each wrong
    /// order of the same steps does.
    #[test]
    fn only_the_real_order_of_the_steps_never_strands_a_frame() {
        let real_push = |ring: &Ring| ring.send(1);
        let real_sleep = |ring: &Ring| {
            let step = ring
                .gate
                .before_sleep(|| ring.notify.enable(), || ring.queue.pop());
            if step != BeforeSleep::Sleep {
                ring.notify.leave();
            }
        };
        assert!(!strands_a_frame(real_push, real_sleep));

        // Sleeping without publishing `consumer_parked` before the queue check:
        // a push in between sees AWAKE and skips the wake, stranding the frame.
        assert!(strands_a_frame(real_push, |ring| {
            ring.notify.enable();
            if ring.queue.pop().is_ok() {
                ring.notify.leave();
            }
            ring.gate.set_busy_polling(false);
        }));

        // The wake sent before the push: the drain wakes to an empty ring and
        // goes back to sleep (or the wake is skipped), and then the item lands.
        assert!(strands_a_frame(
            |ring| {
                ring.gate.after_push(|| ring.notify.notify_one());
                ring.queue.push(1);
            },
            real_sleep
        ));
    }

    /// Wave 44 F5 proof: a poll-only [`WakeGate`] (`new_poll_only`) skips
    /// `fence(SeqCst)` and invokes `wake()` ZERO times across pushes and close,
    /// while a polling consumer still receives every item and observes close.
    #[test]
    fn poll_only_gate_delivers_all_items_and_close_with_zero_wakes() {
        model(|| {
            let ring = Ring::new_poll_only();
            assert!(ring.gate.is_poll_only());
            ring.gate.add_sender();
            let wakes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let producers = [11_u32, 22_u32].map(|item| {
                let sender = Arc::clone(&ring);
                let w = std::sync::Arc::clone(&wakes);
                thread::spawn(move || {
                    sender.queue.push(item);
                    sender.gate.after_push(|| {
                        w.fetch_add(1, Ordering::Relaxed);
                        sender.notify.notify_one();
                    });
                    sender.gate.drop_sender(
                        || sender.queue.close(),
                        || {
                            w.fetch_add(1, Ordering::Relaxed);
                            sender.notify.notify_one();
                        },
                    );
                })
            });
            let mut got = Vec::new();
            loop {
                match ring.queue.pop() {
                    Ok(item) => got.push(item),
                    Err(PopError::Closed) => break,
                    Err(PopError::Empty) => thread::yield_now(),
                }
            }
            for producer in producers {
                producer.join().expect("producer");
            }
            got.sort_unstable();
            assert_eq!(got, vec![11, 22]);
            assert!(ring.gate.senders_gone());
            assert_eq!(
                wakes.load(Ordering::Relaxed),
                0,
                "poll-only gate must never invoke wake on push or drop"
            );
        });
    }

    /// Wave 44 F5 proof: downgrading observer-only `busy_polling` stores to
    /// `Ordering::Relaxed` preserves wake-capable Dekker safety across every
    /// interleaving of `set_busy_polling`, `before_sleep`, `after_push`, and close.
    #[test]
    fn relaxed_busy_polling_toggle_racing_sleep_and_push_never_strands() {
        model(|| {
            let ring = Ring::new();
            assert!(!ring.gate.is_poll_only());
            let sender = Arc::clone(&ring);
            let producer = thread::spawn(move || {
                sender.send(77);
                sender.drop_sender();
            });
            ring.gate.set_busy_polling(true);
            ring.gate.set_busy_polling(false);
            ring.gate.set_busy_polling(true);
            assert_eq!(ring.recv(), Some(77));
            assert_eq!(ring.recv(), None);
            producer.join().expect("producer");
        });
    }
}
