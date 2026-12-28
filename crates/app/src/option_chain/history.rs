//! The day's put/call line of each group, one point a minute.
//!
//! In memory only, from the moment this process started: after a restart in
//! the middle of the day the line starts there, and the earlier minutes are in
//! the saved table (`option_pcr_1m`, written by [`saved`]).
//!
//! Cost: a hash probe a group a minute, plus one copy of the group's line for
//! the picture, O(points so far): about 390 points of 40 bytes at the close,
//! some 4 MB over 230 groups. On the chain's own thread, never per tick.

pub mod saved;

use std::collections::HashMap;
use std::sync::Arc;

use tickvault_common::option_chain::ChainGroup;
use tickvault_common::option_chain::pcr::DayPoint;

/// Most points one line holds: one for every minute of a day.
const MAX_POINTS: usize = 24 * 60;

#[inline]
fn is_gap(p: &DayPoint) -> bool {
    p.by_open_interest.is_none() && p.by_volume.is_none()
}

#[inline]
fn same_opt_f64(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.to_bits() == y.to_bits(),
        (None, None) => true,
        _ => false,
    }
}

#[inline]
fn same_point(a: &DayPoint, b: &DayPoint) -> bool {
    a.minute_ist_secs == b.minute_ist_secs
        && same_opt_f64(a.by_open_interest, b.by_open_interest)
        && same_opt_f64(a.by_volume, b.by_volume)
}

#[derive(Debug)]
struct GroupLine {
    points: Vec<DayPoint>,
    snapshot: Arc<[DayPoint]>,
    last_minute: Option<i64>,
}

impl Default for GroupLine {
    fn default() -> Self {
        Self {
            points: Vec::new(),
            snapshot: Arc::from([]),
            last_minute: None,
        }
    }
}

/// Per-expiry lines for one underlying, keyed by `(expiry_ymd, option_segment)`.
type ExpiryLines = Vec<((u32, u8), GroupLine)>;

/// Every group's points since the start of the day.
///
/// Keyed by `Arc<str>` -> small per-expiry list using `ahash::RandomState` so
/// steady-state lookups borrow `&str` with zero `Arc<str>` refcount churn,
/// coalesce consecutive quiet `(None, None)` gaps (eliminating the O(minutes²)
/// full-slice cloning across all 230 quiet NSE groups during the 505 evening
/// MCX minutes), and return an O(1) `Arc::clone` of the cached `Arc<[DayPoint]>`
/// snapshot whenever the line is unchanged (Wave 48 H2).
#[derive(Debug, Default)]
pub struct DayHistory {
    lines: HashMap<Arc<str>, ExpiryLines, ahash::RandomState>,
}

impl DayHistory {
    /// Adds `group`'s point for `minute_ist_secs` and returns its line so far.
    /// `group.pcr` is filled in; `group.history` is still empty. A minute whose
    /// ratio is not known, or in which the whole group was quiet
    /// (`Pcr::is_quiet_at`), is a point without a number, so the line shows the
    /// gap and never a flat stretch of old numbers. The same minute again
    /// replaces its point; an earlier one (the clock was put back) adds nothing.
    pub fn note_minute(&mut self, minute_ist_secs: i64, group: &ChainGroup) -> Arc<[DayPoint]> {
        let subkey = (group.expiry_ymd, group.option_segment);
        let bucket = match self.lines.get_mut(group.underlying.as_ref()) {
            Some(existing) => existing,
            None => self.lines.entry(Arc::clone(&group.underlying)).or_default(),
        };
        let entry = match bucket.iter_mut().find(|(k, _)| *k == subkey) {
            Some((_, line)) => line,
            None => {
                bucket.push((subkey, GroupLine::default()));
                // The element was just pushed; index from len - 1 without unwrap.
                let idx = bucket.len().saturating_sub(1);
                &mut bucket[idx].1
            }
        };

        let fresh = !group.pcr.is_quiet_at(minute_ist_secs);
        let point = DayPoint {
            minute_ist_secs,
            by_open_interest: group.pcr.by_open_interest().filter(|_| fresh),
            by_volume: group.pcr.by_volume().filter(|_| fresh),
        };

        // Clock went backwards: O(1) cached snapshot, zero allocation.
        if entry.last_minute.is_some_and(|at| minute_ist_secs < at) {
            return Arc::clone(&entry.snapshot);
        }

        let same_minute = entry.last_minute == Some(minute_ist_secs);
        let mut popped = false;
        if same_minute {
            if entry.points.last().is_some_and(|p| same_point(p, &point)) {
                return Arc::clone(&entry.snapshot);
            }
            if entry
                .points
                .last()
                .is_some_and(|p| p.minute_ist_secs == minute_ist_secs)
            {
                entry.points.pop();
                popped = true;
            }
        }
        entry.last_minute = Some(minute_ist_secs);

        // Coalesce consecutive quiet `(None, None)` gap minutes: `day_line`
        // treats any run of `None` entries identically to a single gap, so
        // quiet NSE groups during evening MCX hours reuse their cached
        // `Arc<[DayPoint]>` in O(1) with zero allocation or copying.
        if is_gap(&point) && entry.points.last().is_some_and(is_gap) {
            if popped {
                entry.snapshot = Arc::from(entry.points.as_slice());
            }
            return Arc::clone(&entry.snapshot);
        }

        if entry.points.len() >= MAX_POINTS {
            if popped {
                entry.snapshot = Arc::from(entry.points.as_slice());
            }
            return Arc::clone(&entry.snapshot);
        }

        entry.points.push(point);
        entry.snapshot = Arc::from(entry.points.as_slice());
        Arc::clone(&entry.snapshot)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use tickvault_common::contract_clock::DerivativeKind;
    use tickvault_common::option_chain::Unknown;
    use tickvault_common::option_chain::pcr::Pcr;

    /// One group whose ratios are `puts / 100` by open interest and by volume,
    /// never quiet.
    pub(in crate::option_chain) fn group(name: &str, expiry_ymd: u32, puts: u64) -> ChainGroup {
        ChainGroup {
            underlying: Arc::from(name),
            underlying_key: Some((13, 0)),
            option_segment: 2,
            kind: DerivativeKind::Index,
            expiry_ymd,
            ends_ist_secs: Err(Unknown::NoClosingTime),
            spot_paise: Some(2_400_050),
            spot_trade_ist_secs: None,
            at_the_money_paise: Err(Unknown::NoSpot),
            strikes_listed: 1,
            contracts_listed: 2,
            contracts_watched: 2,
            pcr: Pcr {
                call_open_interest: 100,
                put_open_interest: puts,
                call_volume: 100,
                put_volume: puts,
                calls_listed: 1,
                puts_listed: 1,
                calls: 1,
                calls_heard: 1,
                puts: 1,
                puts_heard: 1,
                calls_volume_known: 1,
                puts_volume_known: 1,
                newest_ist_ns: Some(i64::MAX),
                ..Pcr::default()
            },
            history: Arc::from([]),
            rows: 0..0,
        }
    }

    const EXPIRY: u32 = 20_261_229;

    fn seen(line: &[DayPoint]) -> Vec<(i64, Option<f64>)> {
        line.iter()
            .map(|p| (p.minute_ist_secs, p.by_open_interest))
            .collect()
    }

    #[test]
    fn test_note_minute_of_an_empty_group_shows_no_number() {
        let mut nothing = group("NIFTY", EXPIRY, 1);
        nothing.pcr = Pcr::default();
        let line = DayHistory::default().note_minute(600, &nothing);
        assert_eq!(seen(&line), [(600, None)], "a gap, not a zero");
        assert_eq!(line[0].by_volume, None);
    }

    /// The group's packets stop: three minutes later the line has a gap, not
    /// the old ratio again.
    #[test]
    fn test_note_minute_leaves_a_gap_while_the_whole_group_is_quiet() {
        let mut h = DayHistory::default();
        let mut g = group("NIFTY", EXPIRY, 100);
        g.pcr.newest_ist_ns = Some(660 * 1_000_000_000);
        h.note_minute(600, &g);
        h.note_minute(780, &g);
        let line = h.note_minute(840, &g);
        assert_eq!(
            seen(&line),
            [(600, Some(1.0)), (780, Some(1.0)), (840, None)]
        );
        assert_eq!(line[2].by_volume, None);
    }

    #[test]
    fn test_note_minute_keeps_one_line_a_group_and_one_point_a_minute() {
        let mut h = DayHistory::default();
        h.note_minute(600, &group("NIFTY", EXPIRY, 100));
        // The next expiry and another name have lines of their own.
        h.note_minute(600, &group("NIFTY", 20_270_105, 300));
        h.note_minute(600, &group("TCS", EXPIRY, 400));
        // The minute made again replaces its point; a missing one is a gap.
        h.note_minute(600, &group("NIFTY", EXPIRY, 110));
        let line = h.note_minute(720, &group("NIFTY", EXPIRY, 150));
        assert_eq!(seen(&line), [(600, Some(1.1)), (720, Some(1.5))]);
        assert_eq!(line[1].by_volume, Some(1.5));
        // The clock was put back: nothing is added and nothing is lost.
        let line = h.note_minute(660, &group("NIFTY", EXPIRY, 900));
        assert_eq!(seen(&line), [(600, Some(1.1)), (720, Some(1.5))]);
    }

    /// From packets to the picture: the ratios, the coverage and the line.
    #[test]
    fn test_picture_carries_the_ratios_and_the_days_line() {
        use super::super::fixture::{NIFTY_IDS, NS, chain, facts, packet, ten, watched};
        use super::super::keeper::{ChainKeeper, Moment, Spot};
        use super::super::layout::build_layout;
        use tickvault_common::contract_clock::SessionKind;

        let rows = chain("OPTIDX", "NIFTY", EXPIRY, &[2_400_000], NIFTY_IDS);
        let listed = facts(&rows);
        let both = watched(&[NIFTY_IDS, NIFTY_IDS + 1]);
        let mut k = ChainKeeper::new(0.07, 5);
        k.roll_to(ten().div_euclid(86_400));
        k.set_layout(build_layout(&listed, &both, |_| Some((13, 0))));
        let picture = |k: &mut ChainKeeper, minute: i64| {
            let at = Moment {
                now_ist_ns: (minute + 62) * NS,
                minute_ist_secs: minute,
                session: SessionKind::Regular,
                packets_missed: 0,
            };
            let spot = Spot {
                paise: 2_400_000,
                trade_ist_secs: ten(),
            };
            k.picture(&at, |_| Some(spot), None, || {}).expect("listed")
        };
        k.on_packet(&packet(NIFTY_IDS, ten(), 100.0, 200), None);
        let first = picture(&mut k, ten());
        assert_eq!(first.groups[0].pcr.by_open_interest(), None, "no put yet");
        assert_eq!(first.groups[0].pcr.coverage(), (1, 2));
        let mut put = packet(NIFTY_IDS + 1, ten() + 30, 90.0, 300);
        put.open_interest = 2_600;
        k.on_packet(&put, None);
        let second = picture(&mut k, ten() + 60);
        let g = &second.groups[0];
        assert_eq!(
            (g.pcr.by_open_interest(), g.pcr.by_volume()),
            (Some(2.0), Some(1.5))
        );
        assert_eq!(g.pcr.by_open_interest_change(), None, "no yesterday");
        assert_eq!(seen(&g.history), [(ten(), None), (ten() + 60, Some(2.0))]);
    }

    #[test]
    fn test_note_minute_never_grows_past_a_day() {
        let mut h = DayHistory::default();
        let g = group("NIFTY", EXPIRY, 100);
        let mut last = 0;
        for minute in 0..=1_500 {
            last = h.note_minute(minute * 60, &g).len();
        }
        assert_eq!(last, MAX_POINTS);
    }
}
