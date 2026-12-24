//! How long each instrument has been quiet today, as the live detector sees it.
//!
//! The frame drain's silence sweep already visits every tracked instrument
//! every 30 seconds, off the price path, and until now forgot each answer.
//! This keeps two numbers per detector slot: how long it was quiet at the last
//! visit, and the longest such stretch of the day. The evening job stores the
//! longest one beside the mark, and the paper-entry job names a strategy
//! instrument that has gone quiet, which the 1%-of-all page never would.
//!
//! # Cost
//!
//! One relaxed load and at most two relaxed stores per instrument per sweep,
//! on the sweep's own idle steps. Nothing per tick, no lock, no allocation. The
//! table is 16 bytes a slot, allocated once when the ingest is built.
//!
//! # Honest limits
//!
//! - It is sampled every 30 seconds, so a stretch reads up to 30 seconds short
//!   and one under 30 seconds can be missed.
//! - Repeat quotes count as activity here; the stored candles count trades.
//! - It lives in memory: a restart starts the day's longest stretch again.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tickvault_trading::candles::multi_tf_aggregator::AGGREGATOR_MAX_SLOTS;

use super::ContractKey;

const DAY_BITS: u32 = 20;
const SECS_BITS: u32 = 17;
const SECS_MAX: u64 = (1 << SECS_BITS) - 1;
const DAY_MASK: u64 = (1 << DAY_BITS) - 1;

/// One detector slot: the instrument's id, and one word holding the segment,
/// the day, the longest stretch and the stretch now. One writer (the frame
/// drain). A reader takes the two words one after the other, so in the sweep
/// that gives a slot to another instrument it can pair the old and new ones;
/// slots change hands only at the detector's daily reset.
#[derive(Debug, Default)]
struct QuietCell {
    id: AtomicU64,
    facts: AtomicU64,
}

const fn pack(segment: u8, day: u64, longest: u64, now: u64) -> u64 {
    // The top bit says the cell was ever written.
    (1 << 63)
        | ((segment as u64 & 0xff) << (DAY_BITS + 2 * SECS_BITS))
        | ((day & DAY_MASK) << (2 * SECS_BITS))
        | (longest << SECS_BITS)
        | now
}

/// One instrument's quiet time today.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuietNow {
    /// The instrument.
    pub key: ContractKey,
    /// Longest stretch seen today, seconds.
    pub longest_secs: u32,
    /// Stretch at the last sweep, seconds.
    pub now_secs: u32,
}

/// See the module header.
#[derive(Debug)]
pub struct QuietBook {
    cells: Box<[QuietCell]>,
}

impl Default for QuietBook {
    fn default() -> Self {
        Self::new()
    }
}

impl QuietBook {
    /// One empty cell per detector slot.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cells: (0..AGGREGATOR_MAX_SLOTS)
                .map(|_| QuietCell::default())
                .collect(),
        }
    }

    /// Notes one sweep's answer for the instrument in `slot`. A slot past the
    /// table is ignored. O(1), no allocation, single writer.
    #[inline]
    pub fn note_slot(&self, slot: u32, key: ContractKey, ist_day: i64, silent_millis: u64) {
        let Some(cell) = self.cells.get(slot as usize) else {
            return;
        };
        let now = (silent_millis / 1_000).min(SECS_MAX);
        let day = ist_day.unsigned_abs() & DAY_MASK;
        let held = cell.facts.load(Ordering::Relaxed);
        let empty_today = pack(key.1, day, 0, 0);
        let same = held >> (2 * SECS_BITS) == empty_today >> (2 * SECS_BITS)
            && cell.id.load(Ordering::Relaxed) == key.0;
        let longest = if same {
            ((held >> SECS_BITS) & SECS_MAX).max(now)
        } else {
            cell.id.store(key.0, Ordering::Relaxed);
            now
        };
        let next = pack(key.1, day, longest, now);
        if next != held {
            cell.facts.store(next, Ordering::Relaxed);
        }
    }

    /// Every instrument noted on `ist_day`. O(slots), cold.
    #[must_use]
    pub fn read_day(&self, ist_day: i64) -> Vec<QuietNow> {
        let day = ist_day.unsigned_abs() & DAY_MASK;
        let mut out = Vec::new();
        for cell in &self.cells {
            let facts = cell.facts.load(Ordering::Relaxed);
            if facts >> 63 == 0 || (facts >> (2 * SECS_BITS)) & DAY_MASK != day {
                continue;
            }
            let secs = |v: u64| u32::try_from(v & SECS_MAX).unwrap_or(u32::MAX);
            let segment = (facts >> (DAY_BITS + 2 * SECS_BITS)) & 0xff;
            out.push(QuietNow {
                key: (
                    cell.id.load(Ordering::Relaxed),
                    u8::try_from(segment).unwrap_or(u8::MAX),
                ),
                longest_secs: secs(facts >> SECS_BITS),
                now_secs: secs(facts),
            });
        }
        out
    }
}

/// The live frame drain's table, for the cold readers.
static LIVE: Mutex<Option<Arc<QuietBook>>> = Mutex::new(None);

/// Makes `book` the one the cold readers see. Called by the live drain's sweep,
/// once per drain. O(1).
pub fn publish_quiet_book(book: &Arc<QuietBook>) {
    *LIVE.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(book));
}

/// The live drain's table, or `None` before its first sweep.
#[must_use]
pub fn live_quiet_book() -> Option<Arc<QuietBook>> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const DAY: i64 = 20_811;

    #[test]
    fn test_note_slot_keeps_the_longest_stretch_and_the_one_now() {
        let book = QuietBook::new();
        for ms in [0, 45_999, 1_000] {
            book.note_slot(7, (27, 2), DAY, ms);
        }
        book.note_slot(7_000_000, (1, 2), DAY, 5);
        assert_eq!(
            book.read_day(DAY),
            [QuietNow {
                key: (27, 2),
                longest_secs: 45,
                now_secs: 1
            }]
        );
        assert!(book.read_day(DAY + 1).is_empty(), "another day is not read");
    }

    #[test]
    fn test_note_slot_starts_again_for_a_new_day_or_instrument() {
        let book = QuietBook::new();
        book.note_slot(0, (27, 2), DAY, 900_000);
        book.note_slot(0, (27, 0), DAY, 2_000);
        assert_eq!(
            book.read_day(DAY)[0].longest_secs,
            2,
            "same id, other segment"
        );
        book.note_slot(0, (28, 0), DAY, 1_000);
        assert_eq!(book.read_day(DAY)[0].longest_secs, 1);
        book.note_slot(0, (28, 0), DAY + 1, 0);
        assert_eq!(book.read_day(DAY + 1)[0].longest_secs, 0);
        assert!(book.read_day(DAY).is_empty());
    }

    #[test]
    fn test_publish_quiet_book_hands_the_newest_book_to_live_quiet_book() {
        let book = Arc::new(QuietBook::new());
        publish_quiet_book(&book);
        assert!(live_quiet_book().is_some());
    }

    proptest! {
        /// Packing loses nothing for any id, segment byte, day or stretch.
        #[test]
        fn proptest_note_slot_read_day_round_trips(
            id in any::<u64>(), segment in any::<u8>(),
            day in 0_i64..1_000_000, ms in any::<u64>(),
        ) {
            let book = QuietBook::new();
            book.note_slot(3, (id, segment), day, ms);
            let want = u32::try_from((ms / 1_000).min(SECS_MAX)).unwrap_or(u32::MAX);
            prop_assert_eq!(
                book.read_day(day),
                vec![QuietNow { key: (id, segment), longest_secs: want, now_secs: want }]
            );
        }
    }
}
