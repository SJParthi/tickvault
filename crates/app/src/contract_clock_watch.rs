//! Says so when a PAPER position is still open near its contract's close.
//!
//! The account watchdog runs at 15:40 IST and reads the broker account, not
//! the paper book. An index option stops at 15:30 on its expiry day, so by
//! then nothing could close it. This watch reads the paper book every
//! [`WATCH_INTERVAL_SECS`] on the order runtime's housekeeping tick and asks
//! each open contract its OWN closing time (`contract_clock_book`).
//!
//! It only reports: it cancels nothing, closes nothing and blocks nothing.
//! Each finding is one `warn!` line per position per day (no page, no alarm,
//! no metric). After a restart the same finding is said once more.
//!
//! # Complexity
//!
//! Nothing between checks and nothing while no position is open: O(1). A
//! check is O(position rows of the day) probes, once every 30 s, on the order
//! runtime's cold tick, never on the price path.

use std::collections::HashSet;

use tracing::warn;

use crate::contract_clock_book::{ClockUnknown, ContractClockBook, is_contract_segment};
use crate::contract_underlying_map::ContractKey;
use tickvault_common::contract_clock::{ContractClock, TimeLeft};

const SECS_PER_DAY: i64 = 86_400;

/// Seconds between two checks.
pub const WATCH_INTERVAL_SECS: i64 = 30;
/// How long before the close an open position is reported.
pub const PRE_CLOSE_WARN_SECS: i64 = 600;
/// A position whose closing time is unknown is reported only from this IST
/// second of the day (15:00): before the morning attach publishes the book,
/// "unknown" is the normal answer and not worth a line.
pub const UNKNOWN_FROM_SECS_OF_DAY: i64 = 15 * 3_600;

/// What the watch found about one open position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PositionFinding {
    /// The contract stops within [`PRE_CLOSE_WARN_SECS`].
    ClosingSoon,
    /// The contract has stopped trading today and the position is still open.
    ClosedWhileOpen,
    /// The contract's closing time is not known.
    CloseUnknown,
}

/// What one open position's clock says at `now_ist_secs`. Pure, O(1).
#[must_use]
pub fn finding_for(
    clock: Result<ContractClock, ClockUnknown>,
    now_ist_secs: i64,
) -> Option<PositionFinding> {
    match clock.map(|c| c.left_today(now_ist_secs)) {
        Ok(TimeLeft::Ended) => Some(PositionFinding::ClosedWhileOpen),
        Ok(TimeLeft::Left { secs }) if secs <= PRE_CLOSE_WARN_SECS => {
            Some(PositionFinding::ClosingSoon)
        }
        Ok(TimeLeft::Left { .. }) => None,
        Err(_) if now_ist_secs.rem_euclid(SECS_PER_DAY) >= UNKNOWN_FROM_SECS_OF_DAY => {
            Some(PositionFinding::CloseUnknown)
        }
        Err(_) => None,
    }
}

/// The watch's memory: which findings were already said today.
#[derive(Debug)]
pub struct PositionCloseWatch {
    book: &'static ContractClockBook,
    day: i64,
    next_check_secs: i64,
    said: HashSet<(ContractKey, PositionFinding)>,
}

impl PositionCloseWatch {
    /// A watch reading `book`.
    #[must_use]
    pub fn new(book: &'static ContractClockBook) -> Self {
        Self {
            book,
            day: i64::MIN,
            next_check_secs: i64::MIN,
            said: HashSet::new(),
        }
    }

    /// The new findings at `now_ist_secs` (IST epoch seconds, the box clock:
    /// a position has no exchange time of its own). `open` is the number of
    /// open positions, so an empty book costs nothing; `positions` yields the
    /// open ones. Empty between checks. See the module docs for the cost.
    pub fn findings(
        &mut self,
        now_ist_secs: i64,
        open: usize,
        positions: impl Iterator<Item = ContractKey>,
    ) -> Vec<(ContractKey, PositionFinding)> {
        let day = now_ist_secs.div_euclid(SECS_PER_DAY);
        if day != self.day {
            // A new day, or a clock that stepped back a day: start over.
            self.day = day;
            self.next_check_secs = i64::MIN;
            self.said.clear();
        }
        // A clock stepped back inside the day never mutes the watch for
        // longer than one interval.
        let due = now_ist_secs >= self.next_check_secs
            || self.next_check_secs.saturating_sub(now_ist_secs) > WATCH_INTERVAL_SECS;
        if open == 0 || !due {
            return Vec::new();
        }
        self.next_check_secs = now_ist_secs.saturating_add(WATCH_INTERVAL_SECS);
        let mut new = Vec::new();
        for key in positions {
            if !is_contract_segment(key.1) {
                continue;
            }
            if let Some(finding) = finding_for(self.book.clock(key, day), now_ist_secs)
                && self.said.insert((key, finding))
            {
                new.push((key, finding));
            }
        }
        new
    }

    /// One housekeeping tick: logs each new finding once. As
    /// [`Self::findings`].
    pub fn tick(
        &mut self,
        now_ist_secs: i64,
        open: usize,
        positions: impl Iterator<Item = ContractKey>,
    ) {
        for (key, finding) in self.findings(now_ist_secs, open, positions) {
            let (security_id, segment) = (key.0, key.1.as_str());
            match finding {
                PositionFinding::ClosingSoon => warn!(
                    source = "paper_position_closing_soon",
                    security_id,
                    segment,
                    minutes_left = self
                        .book
                        .clock(key, self.day)
                        .ok()
                        .and_then(|c| c.left_today(now_ist_secs).whole_minutes()),
                    "paper position still open and its contract is about to stop trading today \
                     (paper only; nothing is closed automatically)"
                ),
                PositionFinding::ClosedWhileOpen => warn!(
                    source = "paper_position_open_after_close",
                    security_id,
                    segment,
                    "paper position still open after its contract stopped trading today: no \
                     price can close it now (paper only)"
                ),
                PositionFinding::CloseUnknown => warn!(
                    source = "paper_position_close_unknown",
                    security_id,
                    segment,
                    why = self
                        .book
                        .clock(key, self.day)
                        .err()
                        .map_or("", ClockUnknown::as_str),
                    "paper position open in a contract whose closing time is not known"
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dhan_contract_universe::ContractRow;
    use proptest::prelude::*;
    use tickvault_common::contract_clock::{SessionKind, ist_midnight_secs};
    use tickvault_common::types::ExchangeSegment;

    const EXPIRY: u32 = 20261229;
    const INDEX: ContractKey = (1, ExchangeSegment::NseFno);
    const STOCK: ContractKey = (2, ExchangeSegment::NseFno);
    const UNLISTED: ContractKey = (3, ExchangeSegment::NseFno);
    const SHARE: ContractKey = (1, ExchangeSegment::NseEquity);
    const H15_30: i64 = 55_800;
    const H15_45: i64 = 56_700;

    fn midnight() -> i64 {
        ist_midnight_secs(EXPIRY).expect("date")
    }

    fn watch() -> PositionCloseWatch {
        let row = |i, c: &str| ContractRow {
            i,
            x: "NSE".to_owned(),
            c: c.to_owned(),
            e: EXPIRY,
            s: 100,
            l: "PE".to_owned(),
            u: "X".to_owned(),
            z: 1,
        };
        let book: &'static ContractClockBook = Box::leak(Box::new(ContractClockBook::new()));
        assert!(book.publish(
            &[row(1, "OPTIDX"), row(2, "OPTSTK")],
            EXPIRY,
            SessionKind::Regular
        ));
        PositionCloseWatch::new(book)
    }

    /// Runs the watch every second of `[from, to)` and returns when each
    /// finding first appeared, as seconds of the day.
    fn first_seen(
        w: &mut PositionCloseWatch,
        (from, to): (i64, i64),
        open: &[ContractKey],
    ) -> Vec<(i64, ContractKey, PositionFinding)> {
        let mut seen = Vec::new();
        for s in from..to {
            for (key, finding) in w.findings(midnight() + s, open.len(), open.iter().copied()) {
                seen.push((s, key, finding));
            }
        }
        seen
    }

    #[test]
    fn test_findings_follow_each_contracts_own_close() {
        let mut w = watch();
        let open = [INDEX, STOCK, UNLISTED, SHARE];
        let seen = first_seen(&mut w, (H15_30 - 1_800, H15_45 + 120), &open);
        assert_eq!(
            seen,
            vec![
                (H15_30 - 1_800, UNLISTED, PositionFinding::CloseUnknown),
                (H15_30 - 600, INDEX, PositionFinding::ClosingSoon),
                (H15_30, INDEX, PositionFinding::ClosedWhileOpen),
                (H15_45 - 600, STOCK, PositionFinding::ClosingSoon),
                (H15_45, STOCK, PositionFinding::ClosedWhileOpen),
            ]
        );
    }

    #[test]
    fn test_findings_say_nothing_with_no_open_position() {
        let mut w = watch();
        assert!(first_seen(&mut w, (H15_30 - 60, H15_30 + 60), &[]).is_empty());
    }

    #[test]
    fn test_finding_for_an_unknown_close_waits_until_15_00() {
        let unknown = Err(ClockUnknown::NotPublished);
        let at = |s: i64| finding_for(unknown, midnight() + s);
        assert_eq!(at(UNKNOWN_FROM_SECS_OF_DAY - 1), None);
        assert_eq!(
            at(UNKNOWN_FROM_SECS_OF_DAY),
            Some(PositionFinding::CloseUnknown)
        );
    }

    #[test]
    fn test_tick_repeats_the_finding_after_a_restart_and_on_a_new_day() {
        let mut w = watch();
        // A process started at 15:25 on expiry day says it at once.
        let restart = midnight() + H15_30 - 300;
        w.tick(restart, 1, std::iter::once(INDEX));
        assert_eq!(w.said.len(), 1);
        assert!(
            w.findings(restart + 60, 1, std::iter::once(INDEX))
                .is_empty()
        );
        // The next day the book is yesterday's, so the answer is "unknown".
        let next = w.findings(restart + SECS_PER_DAY, 1, std::iter::once(INDEX));
        assert_eq!(next, vec![(INDEX, PositionFinding::CloseUnknown)]);
    }

    #[test]
    fn test_findings_survive_a_clock_stepped_back() {
        let mut w = watch();
        let late = midnight() + H15_30 - 60;
        assert_eq!(w.findings(late, 1, std::iter::once(INDEX)).len(), 1);
        // Five minutes back: the next check is not five minutes away.
        w.said.clear();
        assert_eq!(w.findings(late - 300, 1, std::iter::once(INDEX)).len(), 1);
    }

    /// The order runtime's tick feeds the watch the paper book.
    #[test]
    fn test_the_order_runtime_ticks_the_watch() {
        let runtime = include_str!("order_runtime.rs");
        assert!(runtime.contains("close_watch.tick("));
        assert!(runtime.contains("contract_clock_watch::PositionCloseWatch::new("));
    }

    proptest! {
        /// Whatever the second, a finding agrees with the contract's own
        /// close and is said at most once per position and kind.
        #[test]
        fn proptest_finding_for_agrees_with_the_close(at in 0_i64..86_400) {
            let w = watch();
            let day = midnight() / SECS_PER_DAY;
            for (key, close) in [(INDEX, H15_30), (STOCK, H15_45)] {
                let expected = if at >= close {
                    Some(PositionFinding::ClosedWhileOpen)
                } else if close - at <= PRE_CLOSE_WARN_SECS {
                    Some(PositionFinding::ClosingSoon)
                } else {
                    None
                };
                prop_assert_eq!(
                    finding_for(w.book.clock(key, day), midnight() + at),
                    expected
                );
            }
        }
    }
}
