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

#[cfg(not(test))]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use tickvault_common::error_code::ErrorCode;
use tracing::error;

const COUNT_BITS: u32 = 32;
const COUNT_MASK: u64 = u32::MAX as u64;

/// Increments [`super::EVENTS_DROPPED_COUNTER`] through a `OnceLock`-cached
/// handle in production (`#[cfg(not(test))]`) and dynamically in tests.
#[inline]
pub(super) fn inc_events_dropped(init: impl FnOnce() -> metrics::Counter) {
    #[cfg(not(test))]
    let counter = {
        static HANDLE: OnceLock<metrics::Counter> = OnceLock::new();
        HANDLE.get_or_init(init)
    };
    #[cfg(test)]
    let counter = init();
    counter.increment(1);
}

/// Increments [`super::ORDERS_SENT_COUNTER`] through a `OnceLock`-cached
/// handle in production (`#[cfg(not(test))]`) and dynamically in tests.
#[inline]
pub(super) fn inc_orders_sent(init: impl FnOnce() -> metrics::Counter) {
    #[cfg(not(test))]
    let counter = {
        static HANDLE: OnceLock<metrics::Counter> = OnceLock::new();
        HANDLE.get_or_init(init)
    };
    #[cfg(test)]
    let counter = init();
    counter.increment(1);
}

/// Increments [`super::CMD_DROPPED_COUNTER`] through a `OnceLock`-cached
/// handle in production (`#[cfg(not(test))]`) and dynamically in tests.
#[inline]
pub(super) fn inc_cmd_dropped(init: impl FnOnce() -> metrics::Counter) {
    #[cfg(not(test))]
    let counter = {
        static HANDLE: OnceLock<metrics::Counter> = OnceLock::new();
        HANDLE.get_or_init(init)
    };
    #[cfg(test)]
    let counter = init();
    counter.increment(1);
}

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

/// One event row found its channel full or closed: counts it on `/metrics` and
/// for the day's report, and logs it (at powers of two, so a stall cannot flood
/// the log). `stage` names the sender. O(1).
pub fn note_event_row_dropped(stage: &'static str) {
    inc_events_dropped(|| metrics::counter!(super::EVENTS_DROPPED_COUNTER));
    let lost_today = note_event_rows_lost(1);
    if lost_today.is_power_of_two() {
        error!(
            code = ErrorCode::Audit06OrderWriteFailed.code_str(),
            stage,
            lost_today,
            "AUDIT-06: live_order_events row dropped — the event channel was full or \
             closed (paper chain only; no order is affected); today's report reads Amber"
        );
    }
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

    /// Every sender that counts a dropped row also counts it for the report:
    /// three of them did not, so a day whose only lost row was the backstop's
    /// own read complete.
    #[test]
    fn test_regression_note_event_row_dropped_every_drop_reaches_the_report() {
        let day = crate::trade_safety::ist_day_now();
        let before = event_rows_lost_on(day);
        note_event_row_dropped("test");
        assert!(event_rows_lost_on(day) > before || crate::trade_safety::ist_day_now() != day);

        let counter_const = concat!("EVENTS_DROPPED", "_COUNTER");
        let mut dirs = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        let mut seen = 0;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).expect("src").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let prod = tickvault_common::source_scan::production_code_only(&text);
                let lines: Vec<&str> = prod.lines().collect();
                for (i, line) in lines.iter().enumerate() {
                    let trimmed = line.trim_start();
                    if trimmed.starts_with("//")
                        || !trimmed.contains(counter_const)
                        || trimmed.contains(": &str")
                        || trimmed.contains(".increment(0)")
                    {
                        continue;
                    }
                    seen += 1;
                    let end = (i + 4).min(lines.len());
                    assert!(
                        lines[i..end]
                            .iter()
                            .any(|n| n.contains("note_event_rows_lost(")),
                        "{}:{}: a dropped row the report never hears of",
                        path.display(),
                        i + 1
                    );
                }
            }
        }
        assert!(seen >= 3, "the scan found only {seen} senders");
    }

    /// The process-wide count (other tests of this binary may add to it).
    #[test]
    fn test_note_event_rows_lost_shows_in_event_rows_lost_on() {
        let day = crate::trade_safety::ist_day_now();
        assert!(note_event_rows_lost(3) >= 3);
        assert!(event_rows_lost_on(day) >= 3 || crate::trade_safety::ist_day_now() != day);
    }
}
