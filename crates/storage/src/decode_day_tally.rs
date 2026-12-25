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
//! - A restart keeps the day: [`crate::decode_day_file`] saves the sums about
//!   once a minute and hands them back at start ([`DecodeDayTally::restore`]).
//!   A crash loses at most the counts since the last save.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// Nanoseconds in one day.
const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// Sentinel for "no day yet".
const NO_DAY: i64 = i64::MIN;

/// How many numbers one [`DecodeCounts`] holds.
pub const DECODE_COUNT_FIELDS: usize = 10;

/// Ticks that were read whole and left no row, by reason. The message itself
/// is in the safe log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NotStored {
    /// The price was not a usable number.
    pub bad_price: u64,
    /// The trade time was unusable and no receipt time could stand in.
    pub bad_time: u64,
    /// Any other reason: the row could not be staged, its number in the safe
    /// log did not fit, or its day could not be placed.
    pub other: u64,
}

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
    /// Ticks read whole that left no row.
    pub not_stored: NotStored,
}

impl DecodeCounts {
    /// Every number, in a fixed order ([`Self::from_values`] reads it back).
    #[must_use]
    pub const fn values(&self) -> [u64; DECODE_COUNT_FIELDS] {
        [
            self.messages,
            self.packets,
            self.unreadable,
            self.cut_short,
            self.skipped,
            self.bytes_lost,
            self.size_mismatch,
            self.not_stored.bad_price,
            self.not_stored.bad_time,
            self.not_stored.other,
        ]
    }

    /// The counts [`Self::values`] wrote.
    #[must_use]
    pub const fn from_values(values: [u64; DECODE_COUNT_FIELDS]) -> Self {
        let [
            messages,
            packets,
            unreadable,
            cut_short,
            skipped,
            bytes_lost,
            size_mismatch,
            bad_price,
            bad_time,
            other,
        ] = values;
        Self {
            messages,
            packets,
            unreadable,
            cut_short,
            skipped,
            bytes_lost,
            size_mismatch,
            not_stored: NotStored {
                bad_price,
                bad_time,
                other,
            },
        }
    }

    /// Both sums added, each number stopping at its largest value. O(1).
    #[must_use]
    pub fn plus(&self, more: &Self) -> Self {
        let mut values = self.values();
        for (sum, n) in values.iter_mut().zip(more.values()) {
            *sum = sum.saturating_add(n);
        }
        Self::from_values(values)
    }
}

/// The current IST day's sums. See the module header.
#[derive(Debug)]
pub struct DecodeDayTally {
    day: AtomicI64,
    sums: [AtomicU64; DECODE_COUNT_FIELDS],
    /// `(day, sums)` an earlier process of that day saved. Kept apart from
    /// the live sums, so handing it back never races the drain.
    restored: OnceLock<(i64, DecodeCounts)>,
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
            sums: [const { AtomicU64::new(0) }; DECODE_COUNT_FIELDS],
            restored: OnceLock::new(),
        }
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
            for sum in &self.sums {
                sum.store(0, Ordering::Relaxed);
            }
            self.day.store(day, Ordering::Release);
        }
        for (sum, n) in self.sums.iter().zip(m.values()) {
            if n > 0 {
                sum.fetch_add(n, Ordering::Relaxed);
            }
        }
    }

    /// Hands back what an earlier process of `day` had counted. Once per
    /// process: a second call changes nothing and returns `false`. O(1).
    pub fn restore(&self, day: i64, counts: DecodeCounts) -> bool {
        self.restored.set((day, counts)).is_ok()
    }

    /// The day this process is counting, or `None` before its first message.
    /// O(1).
    #[must_use]
    pub fn live_day(&self) -> Option<i64> {
        Some(self.day.load(Ordering::Acquire)).filter(|day| *day != NO_DAY)
    }

    /// The sums of `day` (days since the epoch, IST): what this process
    /// counted plus what an earlier process of that day saved. Zeros when
    /// neither holds the day. O(1).
    #[must_use]
    pub fn counts_on(&self, day: i64) -> DecodeCounts {
        let live = if self.day.load(Ordering::Acquire) == day {
            DecodeCounts::from_values(std::array::from_fn(|i| {
                self.sums[i].load(Ordering::Relaxed)
            }))
        } else {
            DecodeCounts::default()
        };
        match self.restored.get() {
            Some((saved_day, saved)) if *saved_day == day => live.plus(saved),
            _ => live,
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
            not_stored: NotStored {
                bad_price: 1,
                bad_time: 0,
                other: 2,
            },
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
                not_stored: NotStored {
                    bad_price: 2,
                    bad_time: 0,
                    other: 4,
                },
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

    /// Every number keeps its own place, so a swapped pair fails here.
    #[test]
    fn test_values_and_from_values_round_trip_and_plus_adds_each_number() {
        let values: [u64; DECODE_COUNT_FIELDS] = std::array::from_fn(|i| 1_u64 << i);
        let counts = DecodeCounts::from_values(values);
        assert_eq!(counts.values(), values);
        assert_eq!((counts.messages, counts.size_mismatch), (1, 64));
        assert_eq!(
            counts.not_stored,
            NotStored {
                bad_price: 128,
                bad_time: 256,
                other: 512,
            }
        );
        assert_eq!(counts.plus(&counts).values(), values.map(|n| n * 2));
        let full = DecodeCounts::from_values([u64::MAX; DECODE_COUNT_FIELDS]);
        assert_eq!(full.plus(&counts), full, "a full sum never wraps");
    }

    /// A restart in the session: the earlier part comes back once, on its own
    /// day only, and the live counts go on top of it.
    #[test]
    fn test_restore_and_live_day_keep_an_earlier_process_on_its_own_day() {
        let t = DecodeDayTally::new();
        assert_eq!(t.live_day(), None);
        assert!(t.restore(DAY, message(4)));
        assert_eq!(t.counts_on(DAY), message(4), "before any live message");
        t.note_message(at(DAY), &message(6));
        assert_eq!(t.live_day(), Some(DAY));
        assert_eq!(t.counts_on(DAY), message(4).plus(&message(6)));
        assert!(!t.restore(DAY, message(9)), "only once per process");
        assert_eq!(t.counts_on(DAY), message(4).plus(&message(6)));
        t.note_message(at(DAY + 1), &message(5));
        assert_eq!(t.counts_on(DAY + 1), message(5), "never on another day");
        assert_eq!(t.counts_on(DAY), message(4), "the saved day still answers");
    }

    #[test]
    fn test_decode_day_tally_is_one_instance() {
        assert!(std::ptr::eq(decode_day_tally(), decode_day_tally()));
    }
}
