//! Puts against calls for one underlying and expiry.
//!
//! brutex has no put/call rule, so the rules here are tickvault's own:
//!
//! - The sums are over every contract of the group we listen to, not only the
//!   strikes near the money, and the counts beside them say how many of the
//!   listed contracts really spoke.
//! - A ratio is shown only when at least [`ENOUGH_PERCENT`] of the watched
//!   calls, and of the watched puts, are known. Right after a restart a
//!   handful of contracts would otherwise make a number that looks real.
//! - Dhan sends open interest 0 both for "blank" and for an empty strike. It
//!   adds nothing to a sum and is counted apart (`calls_blank`,
//!   `puts_blank`); when a whole side is blank the ratio is not known.
//! - A contract that has not traded today is a real 0 of volume.
//! - A contract nothing has come for in [`QUIET_AFTER_SECS`] still counts with
//!   its last number, because many options really are that still, and it is
//!   counted apart (`calls_quiet`, `puts_quiet`). A socket that went away
//!   shows there. A whole group gone quiet has no point on the day's line
//!   ([`Pcr::is_quiet_at`]).
//! - A change of open interest needs today's number and yesterday's. The two
//!   changes can go down as well as up, so their ratio is given only when
//!   calls were added and puts were not taken away; read the two sums
//!   otherwise.
//!
//! Report only: nothing here reaches a paper order.

use super::ChainRow;
use crate::moneyness::OptionLeg;

/// The share of the watched contracts of each side that must be known before
/// a ratio is given.
pub const ENOUGH_PERCENT: u32 = 90;

/// A contract with no packet for this long is quiet. Dhan sends every active
/// option again within 27 to 54 seconds
/// (`docs/dhan-support/2026-12-24-options-45s-refresh-cycle.md`), so an active
/// one has then missed three turns.
pub const QUIET_AFTER_SECS: i64 = 180;
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// Put and call totals, and how many contracts they were taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pcr {
    pub call_open_interest: u64,
    pub put_open_interest: u64,
    pub call_volume: u64,
    pub put_volume: u64,
    /// Open interest now less the previous session's last, over the
    /// `*_change_known` contracts.
    pub call_open_interest_change: i64,
    pub put_open_interest_change: i64,
    /// Every listed call and put of the group, listened to or not.
    pub calls_listed: u32,
    pub puts_listed: u32,
    /// Watched calls, and those whose open interest was heard today.
    pub calls: u32,
    pub calls_heard: u32,
    /// Watched puts, and those whose open interest was heard today.
    pub puts: u32,
    pub puts_heard: u32,
    /// Heard, and Dhan reported no open interest.
    pub calls_blank: u32,
    pub puts_blank: u32,
    /// Contracts whose volume of today is known, 0 included.
    pub calls_volume_known: u32,
    pub puts_volume_known: u32,
    /// Contracts whose change of open interest is known.
    pub calls_change_known: u32,
    pub puts_change_known: u32,
    /// Heard, and more than [`QUIET_AFTER_SECS`] behind the group's newest
    /// packet: their numbers may be old.
    pub calls_quiet: u32,
    pub puts_quiet: u32,
    /// When the newest packet of a watched contract of the group arrived, IST
    /// epoch nanoseconds.
    pub newest_ist_ns: Option<i64>,
}

/// One minute of the day's put/call line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DayPoint {
    pub minute_ist_secs: i64,
    pub by_open_interest: Option<f64>,
    pub by_volume: Option<f64>,
}

/// One side's running totals.
#[derive(Default)]
struct Side {
    listed: u32,
    watched: u32,
    heard: u32,
    blank: u32,
    open_interest: u64,
    volume_known: u32,
    volume: u64,
    change_known: u32,
    change: i64,
    quiet: u32,
}

impl Side {
    /// `quiet_before`: a newest packet older than this is quiet.
    fn add(&mut self, row: &ChainRow, quiet_before: i64) {
        self.listed += 1;
        if !row.watched {
            return;
        }
        self.watched += 1;
        if row.updated_ist_ns.is_some_and(|at| at < quiet_before) {
            self.quiet += 1;
        }
        if row.open_interest.heard() {
            self.heard += 1;
            match row.open_interest.held() {
                Some(shares) => {
                    self.open_interest = self.open_interest.saturating_add(u64::from(shares));
                }
                None => self.blank += 1,
            }
        }
        // Heard and never traded today is 0. Traded, with no volume in the
        // packet (Ticker), is not known.
        let volume = match row.day_volume {
            Some(shares) => Some(shares),
            None if row.updated_ist_ns.is_some() && row.last_paise.is_none() => Some(0),
            None => None,
        };
        if let Some(shares) = volume {
            self.volume_known += 1;
            self.volume = self.volume.saturating_add(u64::from(shares));
        }
        if let Ok(change) = row.open_interest_change {
            self.change_known += 1;
            self.change = self.change.saturating_add(change);
        }
    }
}

/// The totals over one group's contracts. O(contracts of the group).
#[must_use]
pub fn pcr_of(rows: &[ChainRow]) -> Pcr {
    let (mut calls, mut puts) = (Side::default(), Side::default());
    let newest = rows
        .iter()
        .filter(|r| r.watched)
        .filter_map(|r| r.updated_ist_ns)
        .max();
    let quiet_before = newest.map_or(i64::MIN, |at| {
        at.saturating_sub(QUIET_AFTER_SECS * NANOS_PER_SEC)
    });
    for row in rows {
        match row.leg {
            OptionLeg::Ce => calls.add(row, quiet_before),
            OptionLeg::Pe => puts.add(row, quiet_before),
        }
    }
    Pcr {
        call_open_interest: calls.open_interest,
        put_open_interest: puts.open_interest,
        call_volume: calls.volume,
        put_volume: puts.volume,
        call_open_interest_change: calls.change,
        put_open_interest_change: puts.change,
        calls_listed: calls.listed,
        puts_listed: puts.listed,
        calls: calls.watched,
        calls_heard: calls.heard,
        puts: puts.watched,
        puts_heard: puts.heard,
        calls_blank: calls.blank,
        puts_blank: puts.blank,
        calls_volume_known: calls.volume_known,
        puts_volume_known: puts.volume_known,
        calls_change_known: calls.change_known,
        puts_change_known: puts.change_known,
        calls_quiet: calls.quiet,
        puts_quiet: puts.quiet,
        newest_ist_ns: newest,
    }
}

/// Whether `known` is [`ENOUGH_PERCENT`] of `of`. Nothing of nothing is not.
fn enough(known: u32, of: u32) -> bool {
    of > 0 && u64::from(known) * 100 >= u64::from(of) * u64::from(ENOUGH_PERCENT)
}

fn ratio(put: u64, call: u64) -> Option<f64> {
    // APPROVED: a shown ratio; share counts are far below 2^53.
    (call > 0).then(|| put as f64 / call as f64)
}

impl Pcr {
    /// Put open interest over call open interest; `None` when it is not known.
    #[must_use]
    pub fn by_open_interest(&self) -> Option<f64> {
        if !enough(self.calls_heard, self.calls)
            || !enough(self.puts_heard, self.puts)
            || self.put_open_interest == 0
        {
            return None;
        }
        ratio(self.put_open_interest, self.call_open_interest)
    }

    /// Put volume over call volume; `None` when it is not known, or while no
    /// call has traded.
    #[must_use]
    pub fn by_volume(&self) -> Option<f64> {
        if !enough(self.calls_volume_known, self.calls)
            || !enough(self.puts_volume_known, self.puts)
        {
            return None;
        }
        ratio(self.put_volume, self.call_volume)
    }

    /// Puts added over calls added since the previous session; `None` when
    /// yesterday's numbers are missing, and when either side fell or no call
    /// was added (a ratio of two falls would read like two rises).
    #[must_use]
    pub fn by_open_interest_change(&self) -> Option<f64> {
        // A blank contract has no change to know, today or ever.
        if !enough(self.calls_heard, self.calls)
            || !enough(self.puts_heard, self.puts)
            || !enough(
                self.calls_change_known,
                self.calls_heard.saturating_sub(self.calls_blank),
            )
            || !enough(
                self.puts_change_known,
                self.puts_heard.saturating_sub(self.puts_blank),
            )
        {
            return None;
        }
        let put = u64::try_from(self.put_open_interest_change).ok()?;
        ratio(put, u64::try_from(self.call_open_interest_change).ok()?)
    }

    /// `(calls, puts)` open interest; a side with no number at all is `None`,
    /// never 0.
    #[must_use]
    pub fn open_interest(&self) -> (Option<u64>, Option<u64>) {
        (
            (self.calls_heard > self.calls_blank).then_some(self.call_open_interest),
            (self.puts_heard > self.puts_blank).then_some(self.put_open_interest),
        )
    }

    /// `(calls, puts)` shares traded today; a side nobody heard is `None`.
    #[must_use]
    pub fn volume(&self) -> (Option<u64>, Option<u64>) {
        (
            (self.calls_volume_known > 0).then_some(self.call_volume),
            (self.puts_volume_known > 0).then_some(self.put_volume),
        )
    }

    /// `(calls, puts)` change of open interest since the previous session; a
    /// side with nothing to compare is `None`.
    #[must_use]
    pub fn open_interest_change(&self) -> (Option<i64>, Option<i64>) {
        (
            (self.calls_change_known > 0).then_some(self.call_open_interest_change),
            (self.puts_change_known > 0).then_some(self.put_open_interest_change),
        )
    }

    /// Whether nothing has come for the whole group in the
    /// [`QUIET_AFTER_SECS`] before the minute starting at `minute_ist_secs`
    /// ended: its numbers are then not that minute's.
    #[must_use]
    pub const fn is_quiet_at(&self, minute_ist_secs: i64) -> bool {
        let from = minute_ist_secs
            .saturating_add(60 - QUIET_AFTER_SECS)
            .saturating_mul(NANOS_PER_SEC);
        match self.newest_ist_ns {
            Some(at) => at < from,
            None => true,
        }
    }

    /// `(heard, listed)`: how many contracts of the whole listed chain have
    /// told us their open interest today.
    #[must_use]
    pub const fn coverage(&self) -> (u32, u32) {
        (
            self.calls_heard.saturating_add(self.puts_heard),
            self.calls_listed.saturating_add(self.puts_listed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::{OpenInterest, Unknown, blank_row};
    use super::*;
    use proptest::prelude::*;

    /// A heard contract holding `oi`, that traded `volume` today.
    fn row(leg: OptionLeg, oi: u32, volume: Option<u32>, change: Option<i64>) -> ChainRow {
        let mut r = blank_row(1, 100, leg);
        r.updated_ist_ns = Some(1_000);
        r.open_interest = OpenInterest::from_wire(oi);
        r.day_volume = volume;
        r.last_paise = volume.map(|_| 5);
        r.open_interest_change = change.ok_or(Unknown::NoYesterday);
        r
    }

    use OptionLeg::{Ce, Pe};

    #[test]
    fn test_pcr_of_nothing_is_not_known_by_open_interest_or_by_volume() {
        let p = pcr_of(&[]);
        assert_eq!(p, Pcr::default());
        assert_eq!((p.by_open_interest(), p.by_volume()), (None, None));
        assert_eq!(p.by_open_interest_change(), None);
        assert_eq!(p.open_interest(), (None, None));
        assert_eq!(p.volume(), (None, None));
        assert_eq!(p.open_interest_change(), (None, None));
        assert_eq!(p.coverage(), (0, 0));
    }

    #[test]
    fn test_pcr_of_the_whole_chain_and_its_three_ratios() {
        let mut far = blank_row(9, 900, Pe);
        far.watched = false;
        let mut newest = row(Pe, 900, Some(30), Some(60));
        newest.updated_ist_ns = Some(2_000);
        let p = pcr_of(&[
            row(Ce, 1_000, Some(100), Some(40)),
            row(Ce, 200, Some(20), Some(10)),
            row(Pe, 600, Some(60), Some(-35)),
            newest,
            far,
        ]);
        assert_eq!(p.open_interest(), (Some(1_200), Some(1_500)));
        assert_eq!(p.by_open_interest(), Some(1.25));
        assert_eq!(p.volume(), (Some(120), Some(90)));
        assert_eq!(p.by_volume(), Some(0.75));
        assert_eq!(p.open_interest_change(), (Some(50), Some(25)));
        assert_eq!(p.by_open_interest_change(), Some(0.5));
        assert_eq!(p.coverage(), (4, 5), "one listed put has no socket");
        assert_eq!((p.calls, p.puts, p.puts_listed), (2, 2, 3));
        assert_eq!(p.newest_ist_ns, Some(2_000));
    }

    /// After a restart: no ratio from the first few that spoke, the sums and
    /// the counts say what is there, and exactly 90% is enough.
    #[test]
    fn test_a_ratio_waits_for_ninety_percent_of_each_side() {
        let side = |leg, heard: usize| {
            (0..10).map(move |i| {
                if i < heard {
                    row(leg, 10, Some(1), None)
                } else {
                    blank_row(1, 100, leg)
                }
            })
        };
        let chain =
            |calls, puts| pcr_of(&side(Ce, calls).chain(side(Pe, puts)).collect::<Vec<_>>());
        let few = chain(8, 10);
        assert_eq!((few.by_open_interest(), few.by_volume()), (None, None));
        assert_eq!(few.open_interest(), (Some(80), Some(100)));
        assert_eq!(few.coverage(), (18, 20));
        assert_eq!(chain(10, 8).by_open_interest(), None);
        assert_eq!(chain(9, 9).by_open_interest(), Some(1.0));
        assert_eq!(chain(9, 9).by_volume(), Some(1.0));
    }

    #[test]
    fn test_blank_open_interest_is_never_a_zero_ratio() {
        let p = pcr_of(&[row(Ce, 500, Some(1), None), row(Pe, 0, Some(1), None)]);
        assert_eq!(p.by_open_interest(), None, "a blank side is not known");
        assert_eq!(p.open_interest(), (Some(500), None));
        assert_eq!((p.puts_heard, p.puts_blank), (1, 1));
        let p = pcr_of(&[row(Ce, 0, Some(1), None), row(Pe, 500, Some(1), None)]);
        assert_eq!(p.by_open_interest(), None, "nothing to divide by");
    }

    #[test]
    fn test_by_volume_knows_not_traded_from_not_known() {
        // Heard, not traded today: a real 0.
        let p = pcr_of(&[row(Ce, 5, Some(10), None), row(Pe, 5, None, None)]);
        assert_eq!(p.volume(), (Some(10), Some(0)));
        assert_eq!(p.by_volume(), Some(0.0));
        // No call has traded: there is nothing to divide by.
        let p = pcr_of(&[row(Ce, 5, None, None), row(Pe, 5, Some(10), None)]);
        assert_eq!(p.by_volume(), None);
        // Traded, but the packet carries no volume.
        let mut ticker = row(Pe, 5, None, None);
        ticker.last_paise = Some(5);
        let p = pcr_of(&[row(Ce, 5, Some(10), None), ticker]);
        assert_eq!((p.puts_volume_known, p.by_volume()), (0, None));
    }

    #[test]
    fn test_by_open_interest_change_refuses_a_fall_and_a_missing_yesterday() {
        let ratio = |call, put| {
            pcr_of(&[row(Ce, 10, Some(1), call), row(Pe, 10, Some(1), put)])
                .by_open_interest_change()
        };
        assert_eq!(ratio(Some(10), Some(5)), Some(0.5));
        assert_eq!(ratio(Some(10), Some(0)), Some(0.0), "no put was added");
        assert_eq!(ratio(Some(-10), Some(-5)), None, "two falls");
        assert_eq!(ratio(Some(10), Some(-1)), None);
        assert_eq!(ratio(Some(0), Some(5)), None);
        assert_eq!(ratio(Some(10), None), None);
        // A blank strike has no change and does not hold the ratio back.
        let p = pcr_of(&[
            row(Ce, 10, Some(1), Some(4)),
            row(Ce, 0, None, None),
            row(Pe, 10, Some(1), Some(2)),
        ]);
        assert_eq!(p.by_open_interest_change(), Some(0.5));
    }

    /// A socket went away: its contracts keep their last numbers and are
    /// counted, at one nanosecond past the limit and not before.
    #[test]
    fn test_quiet_contracts_are_counted_behind_the_groups_newest_packet() {
        const NOW: i64 = 36_000 * NANOS_PER_SEC;
        let at = |leg, updated: i64| {
            let mut r = row(leg, 10, Some(1), None);
            r.updated_ist_ns = Some(updated);
            r
        };
        let limit = NOW - QUIET_AFTER_SECS * NANOS_PER_SEC;
        let mut dropped = at(Pe, NOW + NANOS_PER_SEC);
        dropped.watched = false;
        let p = pcr_of(&[
            at(Ce, NOW),
            at(Ce, limit),
            at(Ce, limit - 1),
            at(Pe, limit - 1),
            blank_row(1, 100, Pe),
            dropped,
        ]);
        assert_eq!((p.calls_quiet, p.puts_quiet), (1, 1));
        assert_eq!(p.calls_heard, 3, "still counted, with their last number");
        assert_eq!(p.newest_ist_ns, Some(NOW), "of the watched ones");
    }

    #[test]
    fn test_is_quiet_at_the_end_of_the_minute() {
        let heard = |at| Pcr {
            newest_ist_ns: Some(at),
            ..Pcr::default()
        };
        // The minute from 1,000 ends at 1,060; quiet from before 880.
        assert!(!heard(880 * NANOS_PER_SEC).is_quiet_at(1_000));
        assert!(heard(880 * NANOS_PER_SEC - 1).is_quiet_at(1_000));
        assert!(!heard(i64::MAX).is_quiet_at(i64::MAX));
        assert!(!heard(i64::MIN).is_quiet_at(i64::MIN));
        assert!(Pcr::default().is_quiet_at(0), "nothing was ever heard");
    }

    proptest! {
        /// Any mix of rows: no panic, counts that nest, the sums of a plain
        /// recount, and never a ratio that is not a finite positive number.
        #[test]
        fn proptest_pcr_of_any_rows_keeps_its_counts_in_order(
            cells in proptest::collection::vec(
                (any::<bool>(), any::<bool>(), any::<bool>(), any::<u32>(),
                 proptest::option::of(any::<u32>()), proptest::option::of(any::<i64>())),
                0..60,
            )
        ) {
            let rows: Vec<ChainRow> = cells
                .iter()
                .map(|&(call, watched, heard, oi, volume, change)| {
                    let leg = if call { Ce } else { Pe };
                    let mut r = if heard && watched {
                        row(leg, oi, volume, change)
                    } else {
                        blank_row(1, 100, leg)
                    };
                    r.watched = watched;
                    r
                })
                .collect();
            let p = pcr_of(&rows);
            prop_assert!(p.calls_blank <= p.calls_heard && p.calls_heard <= p.calls);
            prop_assert!(p.puts_blank <= p.puts_heard && p.puts_heard <= p.puts);
            prop_assert!(p.calls <= p.calls_listed && p.puts <= p.puts_listed);
            prop_assert!(p.calls_quiet <= p.calls && p.puts_quiet <= p.puts);
            prop_assert_eq!(p.coverage().1 as usize, rows.len());
            let held = |leg| {
                rows.iter()
                    .filter(|r| r.leg == leg)
                    .filter_map(|r| r.open_interest.held())
                    .map(u64::from)
                    .sum::<u64>()
            };
            prop_assert_eq!((p.call_open_interest, p.put_open_interest), (held(Ce), held(Pe)));
            for ratio in [p.by_open_interest(), p.by_volume(), p.by_open_interest_change()] {
                prop_assert!(ratio.is_none_or(|r| r.is_finite() && r >= 0.0));
            }
        }
    }

    #[test]
    fn test_wave50_enough_zero_of_zero_is_false() {
        // Kills `enough`: `of > 0` -> `of >= 0` (`0 * 100 >= 0 * ENOUGH_PERCENT` would be true).
        assert!(!enough(0, 0));
        assert!(!enough(1, 0));
        assert!(enough(9, 10));
        assert!(!enough(8, 10));
    }
}
