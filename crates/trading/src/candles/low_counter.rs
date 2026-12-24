//! A day-volume counter that fell and STAYED low (audit 2026-12-24).
//!
//! The fold refuses a packet whose day cumulative is below the last accepted
//! one as stale, and re-anchors at once only on a drop of at least 2^31 (a
//! counter restart). A smaller drop that lasts (a corrupt high reading
//! accepted once, or a vendor reset of an ordinary instrument) left every
//! later packet stale: its bars kept volume 0 and their first close until the
//! real counter passed the old mark, possibly for the rest of the day.
//!
//! What separates it from a late packet is the trade time. A late or re-sent
//! packet repeats a second the slot has already accepted; a counter that
//! really is lower keeps moving to NEW trade seconds. So only those are
//! counted, each second once, and any accepted packet at or past them ends the
//! run.

/// Stale packets on this many different, rising trade seconds, all later than
/// the last accepted trade, re-anchor the counter. The live regressions
/// measured on 2026-09-11 and 2026-12-24 were single packets.
pub(crate) const LOW_COUNTER_RUN_LIMIT: u8 = 32;

/// One instrument's run of low packets. Written only for a stale packet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LowCounterRun {
    /// Fold second of the last packet counted; `0` before any.
    last_secs: u32,
    /// Packets counted in this run.
    count: u8,
}

impl LowCounterRun {
    /// Counts one STALE packet traded at `fold_secs`, given the fold second of
    /// the last accepted trade. `true` when the run reaches
    /// [`LOW_COUNTER_RUN_LIMIT`]: the caller re-anchors, and the run starts
    /// over.
    ///
    /// # Complexity
    /// O(1) — at most four compares and two stores, on a stale packet only.
    #[inline]
    pub(crate) fn note(&mut self, fold_secs: u32, last_accepted_secs: u32) -> bool {
        if fold_secs <= last_accepted_secs {
            return false;
        }
        if self.last_secs <= last_accepted_secs {
            // A packet accepted since the last one counted: a new run.
            self.count = 0;
        } else if fold_secs <= self.last_secs {
            return false;
        }
        self.last_secs = fold_secs;
        self.count = self.count.saturating_add(1);
        if self.count < LOW_COUNTER_RUN_LIMIT {
            return false;
        }
        *self = Self::default();
        true
    }
}

/// One line per re-anchor, which needs [`LOW_COUNTER_RUN_LIMIT`] refused trade
/// seconds of one instrument, so it cannot flood. Counted beside every other
/// re-anchor on `tv_aggregator_cumulative_reanchored_total`.
#[cold]
#[inline(never)]
// TEST-EXEMPT: one log line; its caller is driven by the aggregator tests
pub(crate) fn log_low_counter_reanchored(
    security_id: u64,
    segment_code: u8,
    refused_mark: u64,
    new_mark: u64,
) {
    tracing::warn!(
        security_id,
        segment_code,
        refused_mark,
        new_mark,
        "day volume counter fell and stayed low; the candle fold restarted \
         counting from the lower value. The bars in between hold too little \
         volume, and the bar that took the high reading holds too much"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_note_counts_only_new_later_trade_seconds() {
        let mut run = LowCounterRun::default();
        // At or before the last accepted trade: a late copy, never counted.
        for _ in 0..200 {
            assert!(!run.note(100, 100));
            assert!(!run.note(99, 100));
        }
        assert_eq!(run, LowCounterRun::default());
        // The same later second, re-sent on every book change, counts once.
        for _ in 0..200 {
            assert!(!run.note(101, 100));
        }
        assert_eq!(run.count, 1);
        // An older second inside the run does not count either.
        assert!(!run.note(105, 100));
        assert!(!run.note(103, 100));
        assert_eq!(run.count, 2);
    }

    #[test]
    fn test_note_fires_once_at_the_limit_and_starts_over() {
        let mut run = LowCounterRun::default();
        let limit = u32::from(LOW_COUNTER_RUN_LIMIT);
        for i in 1..limit {
            assert!(!run.note(100 + i, 100), "{i}");
        }
        assert!(run.note(100 + limit, 100));
        assert_eq!(run, LowCounterRun::default());
    }

    #[test]
    fn test_note_an_accepted_packet_ends_the_run() {
        let mut run = LowCounterRun::default();
        for i in 1..u32::from(LOW_COUNTER_RUN_LIMIT) {
            assert!(!run.note(100 + i, 100));
        }
        // A trade at 200 was accepted: the next low packet is the first of a
        // new run.
        assert!(!run.note(201, 200));
        assert_eq!(run.count, 1);
    }
}
