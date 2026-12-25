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
                    BeforeSleep::Sleep => self.notify.wait(),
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

        // The busy-poll flag cleared after the check: a push in between is
        // neither seen nor announced.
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
}
