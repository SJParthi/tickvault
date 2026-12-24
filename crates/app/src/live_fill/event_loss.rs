//! How many `live_order_events` rows this process lost before they reached
//! the database, per IST day (2026-12-24).
//!
//! A full event channel or a refused disk tier drops a row. Each drop was
//! counted on `/metrics` and logged, but the daily report read only the rows
//! that landed, so a day whose orders were all lost read "strategy ran, no
//! signals", green. The report now asks [`event_rows_lost_on`] and reads
//! Amber (`event_rows_lost`) for a day above 0.
//!
//! One `AtomicU64`: the IST day number in the high half, the count in the low
//! half. A row lost on a newer day starts that day's count; a row lost on an
//! older one (a clock step back) is counted on the day held, never dropped.
//! Touched only when a row is lost, O(1), no allocation. RAM only: a restart
//! inside the session already reads Amber (`process_started_after_0900`).

use std::sync::atomic::{AtomicU64, Ordering};

const COUNT_BITS: u32 = 32;
const COUNT_MASK: u64 = u32::MAX as u64;

/// Rows lost on the newest IST day that lost any.
#[derive(Debug, Default)]
pub struct EventRowLoss(AtomicU64);

impl EventRowLoss {
    /// Nothing lost.
    #[must_use]
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// Adds `rows` to `day` (an IST day number) and returns the count held
    /// after it. O(1).
    pub fn note(&self, day: i64, rows: u64) -> u64 {
        let day = u32::try_from(day).unwrap_or(0);
        let next = |held: u64| {
            let held_day = u32::try_from(held >> COUNT_BITS).unwrap_or(0);
            let count = if day > held_day { 0 } else { held & COUNT_MASK };
            let count = count.saturating_add(rows).min(COUNT_MASK);
            (u64::from(day.max(held_day)) << COUNT_BITS) | count
        };
        let before = self
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                Some(next(held))
            })
            .unwrap_or_else(|held| held);
        next(before) & COUNT_MASK
    }

    /// Rows lost on `day`, 0 when the newest day held is another one. O(1).
    #[must_use]
    pub fn on(&self, day: i64) -> u64 {
        let held = self.0.load(Ordering::Relaxed);
        if i64::try_from(held >> COUNT_BITS) == Ok(day) {
            held & COUNT_MASK
        } else {
            0
        }
    }
}

static EVENT_ROWS_LOST: EventRowLoss = EventRowLoss::new();

/// Counts `rows` event rows lost now, and returns today's total. O(1).
pub fn note_event_rows_lost(rows: u64) -> u64 {
    EVENT_ROWS_LOST.note(crate::trade_safety::ist_day_now(), rows)
}

/// Event rows this process lost on `day` (an IST day number). O(1).
#[must_use]
pub fn event_rows_lost_on(day: i64) -> u64 {
    EVENT_ROWS_LOST.on(day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_row_loss_new_note_on_counts_per_day() {
        let l = EventRowLoss::new();
        assert_eq!(l.on(20_000), 0);
        assert_eq!(l.note(20_000, 1), 1);
        assert_eq!(l.note(20_000, 4), 5);
        assert_eq!(l.on(20_000), 5);
        assert_eq!(l.on(19_999), 0);
        // A new day starts its own count.
        assert_eq!(l.note(20_001, 2), 2);
        assert_eq!((l.on(20_001), l.on(20_000)), (2, 0));
        // The clock stepped back: the loss is kept on the day held.
        assert_eq!(l.note(20_000, 3), 5);
        assert_eq!(l.on(20_001), 5);
        // Saturates instead of spilling into the day bits.
        assert_eq!(l.note(20_001, u64::MAX), COUNT_MASK);
        assert_eq!(l.on(20_001), COUNT_MASK);
        assert_eq!(l.on(-1), 0);
    }

    /// The process-wide count (other tests of this binary may add to it).
    #[test]
    fn test_note_event_rows_lost_shows_in_event_rows_lost_on() {
        let day = crate::trade_safety::ist_day_now();
        assert!(note_event_rows_lost(3) >= 3);
        assert!(event_rows_lost_on(day) >= 3 || crate::trade_safety::ist_day_now() != day);
    }
}
