//! What the frame drain read, and could not read, per IST day (2026-12-24).
//!
//! The drain's counters (`tv_dhan_feed_frames_total` and friends) are kept
//! for days only, so nothing durable said whether every message of a past day
//! was readable. This tally holds the same counts for the current IST day;
//! the daily `tick_conservation_audit` row stores them.
//!
//! ## Cost
//!
//! [`DecodeDayTally::note_message`] runs once per live main-feed MESSAGE on
//! the frame drain: one division, one load, two relaxed `fetch_add`s, and one
//! more add per fault kind only when that fault happened. O(1), no
//! allocation, no lock.
//!
//! ## Honest limits
//!
//! - One writer (the frame drain) is assumed, as in
//!   [`crate::tick_conservation_ledger`]; a second one racing on a new day's
//!   first message could lose a count to the reset.
//! - Only the newest day is kept. A clock stepped back to an earlier day is
//!   not counted rather than wiping the current day.
//! - Live messages only: a message re-read from the safe log is not counted
//!   again.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// Nanoseconds in one day.
const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// Sentinel for "no day yet".
const NO_DAY: i64 = i64::MIN;

/// One message's counts, or a day's sums.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DecodeCounts {
    /// Main-feed messages read.
    pub messages: u64,
    /// Whole packets inside them.
    pub packets: u64,
    /// Packets the parser refused, or an unknown code that stopped the message.
    pub unreadable: u64,
    /// Messages that ended inside a packet, or held more than the packet cap.
    pub cut_short: u64,
    /// Unknown packets stepped over on their own length.
    pub skipped: u64,
    /// Bytes thrown away unread.
    pub bytes_lost: u64,
    /// Packets whose stamped length disagreed with their size (still read).
    pub size_mismatch: u64,
}

/// The current IST day's sums. See the module header.
#[derive(Debug)]
pub struct DecodeDayTally {
    day: AtomicI64,
    messages: AtomicU64,
    packets: AtomicU64,
    unreadable: AtomicU64,
    cut_short: AtomicU64,
    skipped: AtomicU64,
    bytes_lost: AtomicU64,
    size_mismatch: AtomicU64,
}

impl Default for DecodeDayTally {
    fn default() -> Self {
        Self::new()
    }
}

impl DecodeDayTally {
    /// An empty tally.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            day: AtomicI64::new(NO_DAY),
            messages: AtomicU64::new(0),
            packets: AtomicU64::new(0),
            unreadable: AtomicU64::new(0),
            cut_short: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            bytes_lost: AtomicU64::new(0),
            size_mismatch: AtomicU64::new(0),
        }
    }

    const fn sums(&self) -> [&AtomicU64; 7] {
        [
            &self.messages,
            &self.packets,
            &self.unreadable,
            &self.cut_short,
            &self.skipped,
            &self.bytes_lost,
            &self.size_mismatch,
        ]
    }

    /// Adds one message received at `receipt_ist_nanos` (IST-epoch nanos).
    /// O(1), no allocation, no lock.
    #[inline]
    pub fn note_message(&self, receipt_ist_nanos: i64, m: &DecodeCounts) {
        let day = receipt_ist_nanos.div_euclid(NANOS_PER_DAY);
        let held = self.day.load(Ordering::Acquire);
        if held != day {
            if day < held {
                return;
            }
            for sum in self.sums() {
                sum.store(0, Ordering::Relaxed);
            }
            self.day.store(day, Ordering::Release);
        }
        for (sum, n) in self.sums().into_iter().zip([
            m.messages,
            m.packets,
            m.unreadable,
            m.cut_short,
            m.skipped,
            m.bytes_lost,
            m.size_mismatch,
        ]) {
            if n > 0 {
                sum.fetch_add(n, Ordering::Relaxed);
            }
        }
    }

    /// The sums of `day` (days since the epoch, IST), or zeros when the tally
    /// holds another day. O(1).
    #[must_use]
    pub fn counts_on(&self, day: i64) -> DecodeCounts {
        if self.day.load(Ordering::Acquire) != day {
            return DecodeCounts::default();
        }
        DecodeCounts {
            messages: self.messages.load(Ordering::Relaxed),
            packets: self.packets.load(Ordering::Relaxed),
            unreadable: self.unreadable.load(Ordering::Relaxed),
            cut_short: self.cut_short.load(Ordering::Relaxed),
            skipped: self.skipped.load(Ordering::Relaxed),
            bytes_lost: self.bytes_lost.load(Ordering::Relaxed),
            size_mismatch: self.size_mismatch.load(Ordering::Relaxed),
        }
    }
}

/// The tally the production frame drain reports to.
static TALLY: DecodeDayTally = DecodeDayTally::new();

/// The process-wide decode tally. O(1).
#[must_use]
pub fn decode_day_tally() -> &'static DecodeDayTally {
    &TALLY
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 20_800;

    fn at(day: i64) -> i64 {
        day * NANOS_PER_DAY + 36_000 * 1_000_000_000
    }

    fn message(n: u64) -> DecodeCounts {
        DecodeCounts {
            messages: 1,
            packets: n,
            unreadable: 1,
            cut_short: 0,
            skipped: 2,
            bytes_lost: 16,
            size_mismatch: 3,
        }
    }

    #[test]
    fn test_note_message_and_counts_on_sum_one_day() {
        let t = DecodeDayTally::new();
        assert_eq!(t.counts_on(DAY), DecodeCounts::default());
        t.note_message(at(DAY), &message(4));
        t.note_message(at(DAY), &message(6));
        assert_eq!(
            t.counts_on(DAY),
            DecodeCounts {
                messages: 2,
                packets: 10,
                unreadable: 2,
                cut_short: 0,
                skipped: 4,
                bytes_lost: 32,
                size_mismatch: 6,
            }
        );
        assert_eq!(t.counts_on(DAY + 1), DecodeCounts::default());
    }

    #[test]
    fn test_a_new_day_starts_at_zero_and_an_older_message_never_wipes_it() {
        let t = DecodeDayTally::new();
        t.note_message(at(DAY), &message(4));
        t.note_message(at(DAY + 1), &message(5));
        assert_eq!(t.counts_on(DAY), DecodeCounts::default());
        assert_eq!(t.counts_on(DAY + 1), message(5));
        t.note_message(at(DAY), &message(9));
        assert_eq!(t.counts_on(DAY + 1), message(5));
    }

    #[test]
    fn test_decode_day_tally_is_one_instance() {
        assert!(std::ptr::eq(decode_day_tally(), decode_day_tally()));
    }
}
