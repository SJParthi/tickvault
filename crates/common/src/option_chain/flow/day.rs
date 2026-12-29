//! Today's minutes of who started the trades, for every option we listen to.
//!
//! [`super::super::publish_option_chain`] hands each new picture to
//! [`keep_minute`]. Only contracts that traded in a minute take room in it, and
//! a minute in which none did (before the open, after the close) is not kept.
//! In memory only: after a restart it starts again, and [`FlowDay::since`]
//! says from when.
//!
//! # Cost
//!
//! Adding a minute, once a minute on the chain's own thread: O(rows of the
//! picture) plus a sort of the contracts that traded, O(k log k). One
//! contract's line for a page: O(minutes × log k), at most 1,440 minutes.
//! SPACE: 24 bytes a contract and minute; [`MAX_KEPT`] bounds the day at
//! 96 MB. Measured on recordings of 23 Dec 2026: about 3,000 contracts trade
//! in a minute near the open and 1,900 at midday, so about 20 MB a day.

use std::num::NonZeroU32;
use std::sync::Arc;

use arc_swap::ArcSwapOption;

use super::super::ChainSnapshot;
use super::{FlowMinute, FlowTotal};

/// Contract-minutes kept for one day. Past it no later minute is added, and
/// [`FlowDay::is_full`] says so.
pub const MAX_KEPT: usize = 4_000_000;
const SECS_PER_DAY: i64 = 86_400;

/// One contract in one minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    key: u64,
    last_paise: Option<NonZeroU32>,
    flow: FlowMinute,
}

const _: () = assert!(std::mem::size_of::<Entry>() == 24);

/// `(security_id, segment)` in one number. `None` for an id over 56 bits;
/// Dhan's have 32.
fn key_of(security_id: u64, segment: u8) -> Option<u64> {
    (security_id >> 56 == 0).then_some((security_id << 8) + u64::from(segment))
}

/// Every contract that traded in one minute, by key.
#[derive(Debug, PartialEq, Eq)]
struct Minute {
    start_ist_secs: i64,
    entries: Box<[Entry]>,
}

/// One contract's minute, as a chart needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowPoint {
    /// Start of the minute, IST epoch seconds.
    pub minute_ist_secs: i64,
    pub last_paise: Option<i64>,
    pub flow: FlowMinute,
    /// Buyer-started less seller-started shares since the count began. `None`
    /// until the first share with a known side.
    pub running: Option<i64>,
}

/// The day so far.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FlowDay {
    minutes: Vec<Arc<Minute>>,
    kept: usize,
    full: bool,
    total: FlowTotal,
}

impl FlowDay {
    /// Start of the first minute in which any option's trades were counted, IST
    /// epoch seconds.
    #[must_use]
    pub fn since(&self) -> Option<i64> {
        self.minutes.first().map(|m| m.start_ist_secs)
    }

    /// The same for the newest one.
    #[must_use]
    pub fn until(&self) -> Option<i64> {
        self.minutes.last().map(|m| m.start_ist_secs)
    }

    /// Whether minutes were left out because [`MAX_KEPT`] was reached.
    #[must_use]
    pub const fn is_full(&self) -> bool {
        self.full
    }

    /// Every option together since the count began.
    #[must_use]
    pub const fn total(&self) -> FlowTotal {
        self.total
    }

    /// The minutes one contract traded in, oldest first. See the module docs
    /// for the cost.
    #[must_use]
    pub fn line_of(&self, security_id: u64, segment: u8) -> Vec<FlowPoint> {
        let Some(key) = key_of(security_id, segment) else {
            return Vec::new();
        };
        let mut running: Option<i64> = None;
        self.minutes
            .iter()
            .filter_map(|m| {
                let at = m.entries.binary_search_by_key(&key, |e| e.key).ok()?;
                let e = m.entries.get(at)?;
                if e.flow.buyer != 0 || e.flow.seller != 0 {
                    running = Some(running.unwrap_or(0).saturating_add(e.flow.difference()));
                }
                Some(FlowPoint {
                    minute_ist_secs: m.start_ist_secs,
                    last_paise: e.last_paise.map(|p| i64::from(p.get())),
                    flow: e.flow,
                    running,
                })
            })
            .collect()
    }

    /// Day total for one contract across all recorded minutes without
    /// allocating a [`Vec<FlowPoint>`]. Matches summing [`Self::line_of`].
    #[must_use]
    pub fn total_of(&self, security_id: u64, segment: u8) -> FlowTotal {
        let mut out = FlowTotal::default();
        let Some(key) = key_of(security_id, segment) else {
            return out;
        };
        for m in &self.minutes {
            if let Ok(at) = m.entries.binary_search_by_key(&key, |e| e.key)
                && let Some(e) = m.entries.get(at)
            {
                out.add(e.flow);
            }
        }
        out
    }

    /// This day with the picture's minute added: a later day starts empty, and
    /// a minute already there, or older, changes nothing.
    #[must_use]
    pub fn with(&self, picture: &ChainSnapshot, max_kept: usize) -> Self {
        let minute = picture.minute_ist_secs;
        let day = |secs: i64| secs.div_euclid(SECS_PER_DAY);
        let mut out = match self.until() {
            Some(last) if day(last) >= day(minute) => self.clone(),
            Some(_) | None => Self::default(),
        };
        if out.full || out.until().is_some_and(|last| last >= minute) {
            return out;
        }
        let mut entries: Vec<Entry> = picture
            .rows
            .iter()
            .filter_map(|r| {
                let flow = r.flow.ok().filter(|f| f.total() > 0)?;
                Some(Entry {
                    key: key_of(r.security_id, r.segment)?,
                    last_paise: r
                        .last_paise
                        .and_then(|p| u32::try_from(p).ok())
                        .and_then(NonZeroU32::new),
                    flow,
                })
            })
            .collect();
        if entries.is_empty() {
            return out;
        }
        entries.sort_unstable_by_key(|e| e.key);
        entries.dedup_by(|dup, dst| {
            if dup.key != dst.key {
                return false;
            }
            if dup.last_paise.is_some() {
                dst.last_paise = dup.last_paise;
            }
            dst.flow.buyer = dst.flow.buyer.saturating_add(dup.flow.buyer);
            dst.flow.seller = dst.flow.seller.saturating_add(dup.flow.seller);
            dst.flow.not_known = dst.flow.not_known.saturating_add(dup.flow.not_known);
            true
        });
        if out.kept.saturating_add(entries.len()) > max_kept {
            out.full = true;
            return out;
        }
        out.kept += entries.len();
        for e in &entries {
            out.total.add(e.flow);
        }
        out.minutes.push(Arc::new(Minute {
            start_ist_secs: minute,
            entries: entries.into_boxed_slice(),
        }));
        out
    }
}

static TODAY: ArcSwapOption<FlowDay> = ArcSwapOption::const_empty();

/// Adds the picture's minute to the day every page reads. One writer: the
/// chain's own thread.
pub fn keep_minute(picture: &ChainSnapshot) {
    let next = match TODAY.load().as_deref() {
        Some(day) => day.with(picture, MAX_KEPT),
        None => FlowDay::default().with(picture, MAX_KEPT),
    };
    TODAY.store(Some(Arc::new(next)));
}

/// The day so far, `None` until the first picture of this process. After the
/// close it is still the day that ended. One lock-free load, O(1).
#[must_use]
pub fn latest_flow_day() -> Option<Arc<FlowDay>> {
    TODAY.load_full()
}

#[cfg(test)]
mod tests {
    use super::super::super::{ChainRow, Unknown, blank_row};
    use super::*;
    use crate::moneyness::OptionLeg;

    /// 24 Dec 2026, 09:15 IST.
    const OPEN: i64 = 1_798_103_700;

    fn row(id: u64, last_paise: i64, buyer: u32, seller: u32, not_known: u32) -> ChainRow {
        let mut r = blank_row(id, 100, OptionLeg::Ce);
        r.last_paise = Some(last_paise);
        r.flow = Ok(FlowMinute {
            buyer,
            seller,
            not_known,
        });
        r
    }

    fn picture(minute: i64, rows: Vec<ChainRow>) -> ChainSnapshot {
        ChainSnapshot {
            minute_ist_secs: OPEN + minute * 60,
            built_ist_ns: 0,
            since_ist_ns: None,
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: Vec::new(),
            rows,
        }
    }

    #[test]
    fn test_with_line_of_since_and_until_add_up_one_contract_and_skip_quiet_minutes() {
        // Out of key order on purpose, and the same id on another exchange.
        let mut other = row(7, 50, 1_000, 0, 0);
        other.segment = 8;
        let day = FlowDay::default()
            .with(
                &picture(
                    0,
                    vec![row(9, 5, 1, 0, 0), other, row(7, 10_005, 65, 0, 10)],
                ),
                MAX_KEPT,
            )
            .with(&picture(1, vec![row(7, 10_005, 0, 0, 0)]), MAX_KEPT)
            .with(&picture(2, vec![row(7, 9_990, 0, 195, 0)]), MAX_KEPT);
        let line = day.line_of(7, 2);
        assert_eq!(line.len(), 2, "the minute with no trade is not there");
        assert_eq!((line[0].running, line[1].running), (Some(65), Some(-130)));
        assert_eq!(line[0].last_paise, Some(10_005));
        assert_eq!(line[1].minute_ist_secs, OPEN + 120);
        assert_eq!(day.line_of(7, 8)[0].running, Some(1_000));
        assert!(day.line_of(8, 2).is_empty());
        assert!(day.line_of(u64::MAX, 2).is_empty());
        assert_eq!((day.since(), day.until()), (Some(OPEN), Some(OPEN + 120)));
        let t = day.total();
        assert_eq!((t.buyer, t.seller, t.not_known), (1_066, 195, 10));
    }

    #[test]
    fn test_line_of_has_no_running_difference_before_a_known_side() {
        let day = [(0, 0, 0, 500), (1, 65, 65, 0), (2, 0, 0, 500)]
            .iter()
            .fold(FlowDay::default(), |d, &(m, b, s, n)| {
                d.with(&picture(m, vec![row(1, 5, b, s, n)]), MAX_KEPT)
            });
        let running: Vec<_> = day.line_of(1, 2).iter().map(|p| p.running).collect();
        assert_eq!(running, [None, Some(0), Some(0)]);
    }

    #[test]
    fn test_a_repeated_or_older_minute_changes_nothing_and_a_new_day_starts_empty() {
        let day = FlowDay::default().with(&picture(5, vec![row(1, 5, 9, 0, 0)]), MAX_KEPT);
        for minute in [5, 4, 5 - 1_440] {
            let again = day.with(&picture(minute, vec![row(1, 5, 9, 0, 0)]), MAX_KEPT);
            assert_eq!(again, day, "{minute}");
        }
        let next = day.with(&picture(5 + 1_440, vec![row(2, 5, 3, 0, 0)]), MAX_KEPT);
        assert!(next.line_of(1, 2).is_empty());
        assert_eq!(next.total().buyer, 3);
    }

    #[test]
    fn test_an_unknown_minute_or_a_price_that_does_not_fit_is_never_zero() {
        let mut unheard = row(1, 5, 0, 0, 0);
        unheard.flow = Err(Unknown::NotWorkedOut);
        let no_price = |id, p| {
            let mut r = row(id, 5, 1, 0, 0);
            r.last_paise = p;
            r
        };
        let rows = vec![
            unheard,
            no_price(2, None),
            no_price(3, Some(0)),
            no_price(4, Some(i64::MAX)),
            no_price(5, Some(i64::from(u32::MAX))),
        ];
        let day = FlowDay::default().with(&picture(0, rows), MAX_KEPT);
        assert!(day.line_of(1, 2).is_empty());
        for id in 2..=4 {
            assert_eq!(day.line_of(id, 2)[0].last_paise, None, "{id}");
        }
        assert_eq!(day.line_of(5, 2)[0].last_paise, Some(4_294_967_295));
    }

    #[test]
    fn test_is_full_stops_adding_and_keeps_what_is_there() {
        let two = |m| picture(m, vec![row(1, 5, 1, 0, 0), row(2, 5, 1, 0, 0)]);
        let day = FlowDay::default().with(&two(0), 3);
        assert!(!day.is_full());
        let full = day.with(&two(1), 3);
        assert!(full.is_full());
        assert_eq!((full.line_of(1, 2).len(), full.total().buyer), (1, 2));
        // A gap is never followed by later minutes.
        let after = full.with(&picture(2, vec![row(1, 5, 1, 0, 0)]), 3);
        assert_eq!(after.line_of(1, 2).len(), 1);
    }

    /// The box starts long before the open and stops long after the close.
    #[test]
    fn test_since_and_until_leave_out_the_minutes_in_which_nothing_traded() {
        let quiet = |m| picture(m, vec![row(1, 5, 0, 0, 0)]);
        let traded = |m| picture(m, vec![row(1, 5, 9, 0, 0)]);
        let day = [quiet(-40), traded(0), quiet(1), traded(2), quiet(60)]
            .iter()
            .fold(FlowDay::default(), |d, p| d.with(p, MAX_KEPT));
        assert_eq!((day.since(), day.until()), (Some(OPEN), Some(OPEN + 120)));
        // The next morning yesterday is gone before the first trade.
        let next = day.with(&quiet(1_440 - 40), MAX_KEPT);
        assert_eq!(next, FlowDay::default());
    }

    #[test]
    fn test_wave42_duplicate_keys_are_coalesced_before_capacity_check() {
        let mut no_price_dup = row(7, 10_000, 10, 5, 2);
        no_price_dup.last_paise = None;
        let rows = vec![
            row(7, 10_005, 20, 3, 1),
            row(9, 5_000, 4, 1, 0),
            no_price_dup,
            row(7, 10_020, 30, 7, 4),
        ];
        // Three rows share key (7, 2) and one row has key (9, 2), so coalescing
        // yields 2 unique entries, fitting tightly under max_kept = 2.
        let day = FlowDay::default().with(&picture(0, rows), 2);
        assert!(!day.is_full(), "coalesced count (2) must fit in max_kept=2");
        let line7 = day.line_of(7, 2);
        assert_eq!(line7.len(), 1, "one coalesced point per minute");
        // buyer = 20+10+30 = 60, seller = 3+5+7 = 15, running = 45
        assert_eq!(line7[0].running, Some(45));
        assert!(
            matches!(line7[0].last_paise, Some(10_005 | 10_020)),
            "last_paise retains a non-empty price across duplicate rows: {:?}",
            line7[0].last_paise
        );
        let line9 = day.line_of(9, 2);
        assert_eq!(line9.len(), 1);
        assert_eq!(line9[0].running, Some(3));
        let total = day.total();
        assert_eq!((total.buyer, total.seller, total.not_known), (64, 16, 7));
    }

    #[test]
    fn test_total_of_matches_line_of_without_allocating() {
        let sum_line = |day: &FlowDay, security_id: u64, segment: u8| -> FlowTotal {
            let mut acc = FlowTotal::default();
            for point in day.line_of(security_id, segment) {
                acc.add(point.flow);
            }
            acc
        };

        // Empty day returns default zero total for any key.
        let empty = FlowDay::default();
        assert_eq!(empty.total_of(7, 2), FlowTotal::default());
        assert_eq!(empty.total_of(0, 0), FlowTotal::default());
        assert_eq!(empty.total_of(u64::MAX, 2), FlowTotal::default());

        // Multiple minutes accumulating buyer, seller, and not_known across
        // distinct contracts and segments, including quiet/absent minutes.
        let mut seg8_m0 = row(7, 500, 1_000, 250, 50);
        seg8_m0.segment = 8;
        let mut seg8_m2 = row(7, 520, 0, 75, 25);
        seg8_m2.segment = 8;
        let day = FlowDay::default()
            .with(
                &picture(
                    0,
                    vec![row(9, 100, 11, 22, 33), seg8_m0, row(7, 10_005, 65, 10, 5)],
                ),
                MAX_KEPT,
            )
            .with(&picture(1, vec![row(7, 10_005, 0, 0, 0)]), MAX_KEPT)
            .with(
                &picture(2, vec![row(7, 9_990, 35, 195, 15), seg8_m2]),
                MAX_KEPT,
            )
            .with(&picture(3, vec![row(9, 105, 4, 0, 1)]), MAX_KEPT);

        for (id, seg) in [(7, 2), (7, 8), (9, 2), (999, 2), (7, 255)] {
            assert_eq!(
                day.total_of(id, seg),
                sum_line(&day, id, seg),
                "total_of must match line_of sum for ({id}, {seg})"
            );
        }
        assert_eq!(
            day.total_of(7, 2),
            FlowTotal {
                buyer: 100,
                seller: 205,
                not_known: 20,
            }
        );
        assert_eq!(
            day.total_of(7, 8),
            FlowTotal {
                buyer: 1_000,
                seller: 325,
                not_known: 75,
            }
        );

        // Missing contract, security_id == 0, invalid segment, and >56-bit invalid keys.
        assert_eq!(day.total_of(888, 2), FlowTotal::default());
        assert_eq!(day.total_of(0, 2), FlowTotal::default());
        assert_eq!(day.total_of(0, 255), FlowTotal::default());
        assert_eq!(day.total_of(7, 0), FlowTotal::default());
        assert_eq!(day.total_of(1_u64 << 56, 2), FlowTotal::default());
        assert_eq!(day.total_of(u64::MAX, 2), FlowTotal::default());
    }

    #[test]
    fn test_wave50_key_of_exact_encoding_kills_arithmetic_mutants() {
        assert_eq!(key_of(7, 2), Some((7 << 8) + 2));
        assert_eq!(key_of(0, 2), Some(2));
        assert_eq!(key_of(1, 0), Some(256));
        assert_ne!(key_of(2, 4), key_of(4, 2));
        assert_eq!(key_of(1_u64 << 56, 2), None);
        assert_eq!(key_of(u64::MAX, 255), None);
    }
}
