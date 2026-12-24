//! How many candles the saver put in the database in the last minute.
//!
//! The running total says nothing about now: it only grows. This keeps the
//! last 60 seconds in a fixed ring, one slot a second, so the health page can
//! show that the saver is working. Fixed size, no allocation: O(60) per writer
//! cycle (ten a second, on the writer's own task, never per price).

/// Gauge: live candles saved in the last 60 seconds. Candles put back from
/// disk are not in it. Local `/metrics` only.
pub const SEALS_SAVED_LAST_MINUTE_GAUGE: &str = "tv_seal_saved_last_minute";

/// Seconds the figure covers.
const SAVED_WINDOW_SECS: usize = 60;

/// `(unix second, candles saved in it)`, indexed by the second.
#[derive(Debug)]
pub(super) struct SavedMinute {
    slots: [(i64, u64); SAVED_WINDOW_SECS],
}

impl Default for SavedMinute {
    fn default() -> Self {
        Self {
            slots: [(i64::MIN, 0); SAVED_WINDOW_SECS],
        }
    }
}

impl SavedMinute {
    /// Adds the candles this cycle saved and returns the last minute's total.
    pub(super) fn note(&mut self, now_secs: i64, saved: u64) -> u64 {
        let window = SAVED_WINDOW_SECS as i64;
        if let Some(slot) = usize::try_from(now_secs.rem_euclid(window))
            .ok()
            .and_then(|i| self.slots.get_mut(i))
        {
            if slot.0 != now_secs {
                *slot = (now_secs, 0);
            }
            slot.1 = slot.1.saturating_add(saved);
        }
        self.slots
            .iter()
            .filter(|(at, _)| *at <= now_secs && *at > now_secs.saturating_sub(window))
            .fold(0_u64, |sum, (_, n)| sum.saturating_add(*n))
    }
}

/// Candles one writer cycle put in the database: none when its flush failed.
pub(super) fn saved_in_cycle(outcome: &crate::seal_writer_runner::CycleOutcome) -> u64 {
    if outcome.drain.flushed_ok {
        outcome.drain.ring_seals_popped as u64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_note_sums_the_last_sixty_seconds_only() {
        let mut minute = SavedMinute::default();
        assert_eq!(minute.note(1_000, 10), 10);
        assert_eq!(minute.note(1_000, 5), 15, "two cycles in one second add up");
        assert_eq!(minute.note(1_059, 1), 16, "still inside the minute");
        assert_eq!(minute.note(1_060, 0), 1, "the first second has left");
        assert_eq!(minute.note(1_500, 0), 0, "an idle saver reads 0");
        // A clock stepped back never counts a second from the future.
        assert_eq!(minute.note(1_490, 7), 7);
    }

    #[test]
    fn test_saved_in_cycle_counts_nothing_when_the_flush_failed() {
        let mut outcome = crate::seal_writer_runner::CycleOutcome::default();
        outcome.drain.ring_seals_popped = 42;
        outcome.drain.flushed_ok = false;
        assert_eq!(saved_in_cycle(&outcome), 0);
        outcome.drain.flushed_ok = true;
        assert_eq!(saved_in_cycle(&outcome), 42);
    }

    /// The loop publishes the figure on every cycle, idle ones included, so
    /// it falls back to 0 when the saver stops saving.
    #[test]
    fn test_the_writer_loop_publishes_the_figure_every_cycle() {
        let src = include_str!("../seal_writer_loop.rs");
        let publish = src
            .find("let saved = saved_minute.note(now, saved_minute::saved_in_cycle(&outcome));")
            .expect("published in the loop");
        let idle_check = src[publish..].find("if !outcome.is_idle() {");
        assert!(idle_check.is_some(), "before the idle check");
    }
}
