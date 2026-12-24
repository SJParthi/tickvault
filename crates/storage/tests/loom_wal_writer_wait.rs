//! Loom model of the frame-log writer's wait (2026-12-24).
//!
//! The code under test is the REAL [`wait_for_record`], the loop behind
//! `wal_writer_wait::next_record`: look, nap, look again, and past the hot
//! window block for what is left. crossbeam channels do not run under Loom, so
//! the channel here is a stand-in with crossbeam's rules (records first, then
//! the disconnect). The clock moves only when the writer naps or blocks, so
//! every step of the wait meets every step of the sender.
//!
//! What a pass means: whatever the timing, every record sent is handed to the
//! writer once and in order, `Disconnected` comes only after the last record,
//! and `Timeout` leaves nothing behind.
//!
//! Run with:
//!   cargo test -p tickvault-storage --features loom --test loom_wal_writer_wait

#[cfg(feature = "loom")]
mod loom_tests {
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::time::Duration;

    use crossbeam_channel::{RecvTimeoutError, TryRecvError};
    use loom::sync::{Arc, Condvar, Mutex};
    use loom::thread;
    use tickvault_storage::wal_writer_wait::{
        WAL_WRITER_HOT_POLL_INTERVAL, WAL_WRITER_HOT_POLL_WINDOW, wait_for_record,
    };

    /// `(records, every sender gone)`.
    struct Channel(Mutex<(VecDeque<u32>, bool)>, Condvar);

    impl Channel {
        fn new() -> Arc<Self> {
            Arc::new(Self(Mutex::new((VecDeque::new(), false)), Condvar::new()))
        }

        fn send(&self, record: u32) {
            self.0.lock().expect("channel").0.push_back(record);
            self.1.notify_one();
        }

        fn disconnect(&self) {
            self.0.lock().expect("channel").1 = true;
            self.1.notify_one();
        }

        fn try_take(&self) -> Result<u32, TryRecvError> {
            let mut channel = self.0.lock().expect("channel");
            match (channel.0.pop_front(), channel.1) {
                (Some(record), _) => Ok(record),
                (None, true) => Err(TryRecvError::Disconnected),
                (None, false) => Err(TryRecvError::Empty),
            }
        }

        /// `recv_timeout` that is always woken in time.
        fn block(&self) -> Result<u32, RecvTimeoutError> {
            let mut channel = self.0.lock().expect("channel");
            loop {
                if let Some(record) = channel.0.pop_front() {
                    return Ok(record);
                }
                if channel.1 {
                    return Err(RecvTimeoutError::Disconnected);
                }
                channel = self.1.wait(channel).expect("channel");
            }
        }
    }

    /// One wait that starts `into` the hot window. `timeout`: a block runs out
    /// at once instead of being woken.
    fn wait(channel: &Channel, into: Duration, timeout: bool) -> Result<u32, RecvTimeoutError> {
        let clock = Cell::new(into);
        wait_for_record(
            || channel.try_take(),
            || clock.get(),
            |nap| {
                clock.set(clock.get() + nap);
                thread::yield_now();
            },
            |_| {
                if timeout {
                    channel.try_take().map_err(|refused| match refused {
                        TryRecvError::Empty => RecvTimeoutError::Timeout,
                        TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
                    })
                } else {
                    channel.block()
                }
            },
            WAL_WRITER_HOT_POLL_WINDOW * 4,
        )
    }

    /// Two polls before the block, so a send can land around each of them.
    fn near_the_edge() -> Duration {
        WAL_WRITER_HOT_POLL_WINDOW - WAL_WRITER_HOT_POLL_INTERVAL * 2
    }

    fn model(f: impl Fn() + Sync + Send + 'static) {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(f);
    }

    #[test]
    fn every_record_is_taken_in_order_and_the_disconnect_comes_last() {
        model(|| {
            let channel = Channel::new();
            let sender = Arc::clone(&channel);
            let reader = thread::spawn(move || {
                sender.send(1);
                sender.send(2);
                sender.disconnect();
            });
            assert_eq!(wait(&channel, near_the_edge(), false), Ok(1));
            assert_eq!(wait(&channel, near_the_edge(), false), Ok(2));
            assert_eq!(
                wait(&channel, near_the_edge(), false),
                Err(RecvTimeoutError::Disconnected)
            );
            reader.join().expect("reader");
        });
    }

    #[test]
    fn a_wait_that_times_out_leaves_the_record_for_the_next_wait() {
        model(|| {
            let channel = Channel::new();
            let sender = Arc::clone(&channel);
            let reader = thread::spawn(move || {
                sender.send(7);
                sender.disconnect();
            });
            let first = wait(&channel, near_the_edge(), true);
            reader.join().expect("reader");
            let later = wait(&channel, near_the_edge(), true);
            match first {
                Ok(record) => {
                    assert_eq!(record, 7);
                    assert_eq!(later, Err(RecvTimeoutError::Disconnected));
                }
                Err(RecvTimeoutError::Timeout) => assert_eq!(later, Ok(7)),
                Err(RecvTimeoutError::Disconnected) => panic!("ended before the record was taken"),
            }
        });
    }
}
