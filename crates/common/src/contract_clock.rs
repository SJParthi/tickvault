//! When a listed F&O contract stops trading, and how long it has left.
//!
//! Most NSE F&O contracts trade to one closing time, but since 2026-12-07 an
//! index contract stops at 15:30 on its OWN expiry day while every other F&O
//! contract runs to 15:45. This module is the one place that answers "when
//! does THIS contract stop on THIS day". It is dated ([`CLOSE_ROWS`]), so a
//! replay of an older day reads that day's close, and it answers with a
//! refusal ([`CloseRefusal`]) instead of a guess whenever it does not know.
//!
//! # Sources
//!
//! Each row of [`CLOSE_ROWS`] names its source. The exchange pages were NOT
//! readable where this was written (2026-12-24), so the rows rest on the
//! citations already recorded in this repository and in brutex, and on press
//! coverage that agrees with them. The evening check
//! (`expiry_scope_audit.clock_verdict`) tests the 15:30 rule against our own
//! ticks on every index expiry day.
//!
//! # Time basis
//!
//! Every instant here is IST epoch seconds: the seconds a naive IST wall clock
//! would show since 1970-01-01 00:00, the same basis as the tick, candle and
//! strategy-bar times. Passing UTC seconds is a 330-minute error.
//!
//! # Compared with brutex
//!
//! brutex `Tenor::between` counts to the same instant (the close on the expiry
//! day) and also refuses an ended contract and truncates to whole minutes. It
//! differs in two ways: its table ends at the 15:40 row of 2026-08-03, and it
//! does not separate an expiring index contract. No brutex code is copied.
//!
//! # Complexity
//!
//! [`contract_close`] scans a fixed three-row table, O(1). [`time_left`] is
//! one subtraction. No allocation anywhere.

use chrono::NaiveDate;

use crate::constants::MARKET_CLOSE_IST_NANOS;

const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_MINUTE: i64 = 60;
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// 15:30:00 IST as seconds of the day.
const CLOSE_15_30_SECS_OF_DAY: u32 = 15 * 3_600 + 30 * 60;
/// 15:40:00 IST as seconds of the day.
const CLOSE_15_40_SECS_OF_DAY: u32 = 15 * 3_600 + 40 * 60;
/// 15:45:00 IST as seconds of the day.
const CLOSE_15_45_SECS_OF_DAY: u32 = 15 * 3_600 + 45 * 60;

/// What an F&O contract is written on. Only the index ones stop early.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DerivativeKind {
    /// An option or future on an index.
    Index,
    /// An option or future on a stock.
    Stock,
}

/// What kind of session a day has, as far as the caller knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// An ordinary trading day: the dated table applies.
    Regular,
    /// A Muhurat or other special session: the table does not cover it.
    Special,
    /// The caller has no calendar, so it cannot say.
    Unknown,
}

impl SessionKind {
    /// From the calendar's Muhurat answer (`None` = no calendar installed).
    /// O(1).
    #[must_use]
    pub const fn from_muhurat_answer(is_muhurat: Option<bool>) -> Self {
        match is_muhurat {
            Some(false) => Self::Regular,
            Some(true) => Self::Special,
            None => Self::Unknown,
        }
    }
}

/// One dated row of the F&O closing-time table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloseRow {
    /// First day the row applies, `YYYYMMDD`.
    pub from_ymd: u32,
    /// Close of every contract the next field does not cover, IST seconds of
    /// day, exclusive.
    pub regular_secs_of_day: u32,
    /// Close of an INDEX contract on its own expiry day, IST seconds of day,
    /// exclusive.
    pub expiring_index_secs_of_day: u32,
    /// Where the row comes from.
    pub source: &'static str,
}

/// The NSE F&O closing times, oldest first. A day before the first row is
/// refused. A change by the exchange is a new row here with its circular.
pub const CLOSE_ROWS: [CloseRow; 3] = [
    CloseRow {
        from_ymd: 20260101,
        regular_secs_of_day: CLOSE_15_30_SECS_OF_DAY,
        expiring_index_secs_of_day: CLOSE_15_30_SECS_OF_DAY,
        source: "15:30 session close in force before 2026-08-03 \
                 (crates/common/src/constants.rs, MARKET_CLOSE_IST_NANOS history)",
    },
    CloseRow {
        from_ymd: 20260803,
        regular_secs_of_day: CLOSE_15_40_SECS_OF_DAY,
        expiring_index_secs_of_day: CLOSE_15_40_SECS_OF_DAY,
        source: "circular NSE/FAOP/74467: equity derivatives to 15:40, including expiry days",
    },
    CloseRow {
        from_ymd: 20261207,
        regular_secs_of_day: CLOSE_15_45_SECS_OF_DAY,
        expiring_index_secs_of_day: CLOSE_15_30_SECS_OF_DAY,
        source: "NSE CAS 2.0 FAQ of 2026-11-09 (FAQs_for_CM_and_FO_FOR_CAS_2.0), recorded in \
                 websocket-connection-scope-lock.md section 2026-12-08 point 1",
    },
];

// The newest row and the capture close must be the same instant: a close
// moved in one place and not the other fails the build.
const _: () = assert!(
    CLOSE_ROWS[CLOSE_ROWS.len() - 1].regular_secs_of_day as i64 * NANOS_PER_SEC
        == MARKET_CLOSE_IST_NANOS,
    "the newest CLOSE_ROWS row must match MARKET_CLOSE_IST_NANOS"
);

// Rows are in date order, every close is inside the day, and an expiring
// index contract never closes after the others.
const _: () = {
    let mut i = 0;
    while i < CLOSE_ROWS.len() {
        let row = CLOSE_ROWS[i];
        assert!(row.regular_secs_of_day > 0 && row.regular_secs_of_day < 86_400);
        assert!(row.expiring_index_secs_of_day > 0);
        assert!(row.expiring_index_secs_of_day <= row.regular_secs_of_day);
        assert!(i == 0 || CLOSE_ROWS[i - 1].from_ymd < row.from_ymd);
        i += 1;
    }
};

/// Why no closing time can be given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CloseRefusal {
    /// The expiry or the day is not a real calendar date.
    BadDate,
    /// The day is after the contract's expiry.
    Expired,
    /// The day is before the first row of the table.
    BeforeTable,
    /// A Muhurat or other special session: the table does not cover it.
    SpecialSession,
    /// No calendar, so an ordinary day cannot be told from a special one.
    CalendarUnknown,
    /// The contract is not on NSE: no source for its closing time is
    /// recorded here.
    VenueNotCovered,
    /// The contract is neither an index nor a stock derivative.
    KindUnknown,
}

impl CloseRefusal {
    /// A fixed label for rows and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BadDate => "bad_date",
            Self::Expired => "expired",
            Self::BeforeTable => "before_table",
            Self::SpecialSession => "special_session",
            Self::CalendarUnknown => "calendar_unknown",
            Self::VenueNotCovered => "venue_not_covered",
            Self::KindUnknown => "kind_unknown",
        }
    }
}

/// IST midnight of a `YYYYMMDD` date, IST epoch seconds. O(1).
///
/// # Errors
/// [`CloseRefusal::BadDate`] for anything that is not a calendar date.
pub fn ist_midnight_secs(ymd: u32) -> Result<i64, CloseRefusal> {
    let year = i32::try_from(ymd / 10_000).map_err(|_| CloseRefusal::BadDate)?;
    // A zero or two-digit year is a damaged field, not a date in year 26.
    if year < 1_970 {
        return Err(CloseRefusal::BadDate);
    }
    NaiveDate::from_ymd_opt(year, ymd / 100 % 100, ymd % 100)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|midnight| midnight.and_utc().timestamp())
        .ok_or(CloseRefusal::BadDate)
}

/// The table row in force on `day_ymd`. O(rows), three today.
///
/// # Errors
/// [`CloseRefusal::BeforeTable`] for a day before the first row.
pub fn close_row_on(day_ymd: u32) -> Result<CloseRow, CloseRefusal> {
    CLOSE_ROWS
        .iter()
        .rev()
        .find(|row| row.from_ymd <= day_ymd)
        .copied()
        .ok_or(CloseRefusal::BeforeTable)
}

/// When a contract stops trading on `day_ymd`: IST seconds of the day,
/// exclusive (a trade at exactly that second is after the close). Pure, O(1).
///
/// The expiry comes from the contract file, so an expiry moved to an earlier
/// day by a holiday is already the moved date here.
///
/// # Errors
/// Every arm of [`CloseRefusal`] except the two only a caller can raise
/// (`VenueNotCovered`, `KindUnknown`). None is a fallback time.
pub fn contract_close(
    kind: DerivativeKind,
    expiry_ymd: u32,
    day_ymd: u32,
    session: SessionKind,
) -> Result<u32, CloseRefusal> {
    ist_midnight_secs(expiry_ymd)?;
    ist_midnight_secs(day_ymd)?;
    if day_ymd > expiry_ymd {
        return Err(CloseRefusal::Expired);
    }
    match session {
        SessionKind::Regular => {}
        SessionKind::Special => return Err(CloseRefusal::SpecialSession),
        SessionKind::Unknown => return Err(CloseRefusal::CalendarUnknown),
    }
    let row = close_row_on(day_ymd)?;
    Ok(match kind {
        DerivativeKind::Index if day_ymd == expiry_ymd => row.expiring_index_secs_of_day,
        DerivativeKind::Index | DerivativeKind::Stock => row.regular_secs_of_day,
    })
}

/// One contract's clock for one trading day: worked out once in the morning,
/// read with plain comparisons afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContractClock {
    /// Index or stock.
    pub kind: DerivativeKind,
    /// The contract stops trading for good today.
    pub expires_today: bool,
    /// When it stops trading TODAY, IST epoch seconds, exclusive.
    pub close_today_ist_secs: i64,
    /// When it stops trading for good: the close on its expiry day, IST epoch
    /// seconds, exclusive. Read from the row in force on the expiry day, as an
    /// ordinary session: a special session on a FUTURE expiry day is not seen.
    pub expiry_close_ist_secs: i64,
}

impl ContractClock {
    /// Works out both instants for `day_ymd`. Pure, O(1).
    ///
    /// # Errors
    /// As [`contract_close`].
    pub fn stamp(
        kind: DerivativeKind,
        expiry_ymd: u32,
        day_ymd: u32,
        session: SessionKind,
    ) -> Result<Self, CloseRefusal> {
        let today = contract_close(kind, expiry_ymd, day_ymd, session)?;
        let last = if day_ymd == expiry_ymd {
            today
        } else {
            contract_close(kind, expiry_ymd, expiry_ymd, SessionKind::Regular)?
        };
        Ok(Self {
            kind,
            expires_today: day_ymd == expiry_ymd,
            close_today_ist_secs: ist_midnight_secs(day_ymd)?.saturating_add(i64::from(today)),
            expiry_close_ist_secs: ist_midnight_secs(expiry_ymd)?.saturating_add(i64::from(last)),
        })
    }

    /// Time left until trading stops TODAY, at `at_ist_secs`. O(1).
    #[must_use]
    pub const fn left_today(&self, at_ist_secs: i64) -> TimeLeft {
        time_left(self.close_today_ist_secs, at_ist_secs)
    }

    /// Time left until the contract ENDS (the countdown number), at
    /// `at_ist_secs`. O(1).
    #[must_use]
    pub const fn left_to_expiry(&self, at_ist_secs: i64) -> TimeLeft {
        time_left(self.expiry_close_ist_secs, at_ist_secs)
    }
}

/// How long is left before an instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeLeft {
    /// This many seconds, always at least 1.
    Left {
        /// Whole seconds left.
        secs: i64,
    },
    /// The instant has come or gone: never zero or a negative number, so no
    /// caller can divide by it.
    Ended,
}

impl TimeLeft {
    /// Whole minutes left, truncated: 59 seconds is 0 minutes. `None` once
    /// ended. O(1).
    #[must_use]
    pub const fn whole_minutes(self) -> Option<i64> {
        match self {
            Self::Left { secs } => Some(secs / SECS_PER_MINUTE),
            Self::Ended => None,
        }
    }

    /// Whole calendar days left, truncated. `None` once ended. O(1).
    #[must_use]
    pub const fn whole_days(self) -> Option<i64> {
        match self {
            Self::Left { secs } => Some(secs / SECS_PER_DAY),
            Self::Ended => None,
        }
    }
}

/// Time left from `at_ist_secs` to `close_ist_secs`, both IST epoch seconds.
/// Pass the EXCHANGE time of the price or bar, never the box clock, so a
/// replay gives the same answer. One subtraction, O(1).
#[must_use]
pub const fn time_left(close_ist_secs: i64, at_ist_secs: i64) -> TimeLeft {
    let secs = close_ist_secs.saturating_sub(at_ist_secs);
    if secs > 0 {
        TimeLeft::Left { secs }
    } else {
        TimeLeft::Ended
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const H15_30: u32 = 55_800;
    const H15_40: u32 = 56_400;
    const H15_45: u32 = 56_700;
    const KINDS: [DerivativeKind; 2] = [DerivativeKind::Index, DerivativeKind::Stock];

    fn close(kind: DerivativeKind, expiry: u32, day: u32) -> Result<u32, CloseRefusal> {
        contract_close(kind, expiry, day, SessionKind::Regular)
    }

    #[test]
    fn test_contract_close_expiring_index_stops_at_15_30_and_the_rest_at_15_45() {
        use DerivativeKind::{Index, Stock};
        // Tuesday 2026-12-29 is an index and stock expiry shape.
        assert_eq!(close(Index, 20261229, 20261229), Ok(H15_30));
        assert_eq!(close(Stock, 20261229, 20261229), Ok(H15_45));
        assert_eq!(close(Index, 20261229, 20261228), Ok(H15_45));
        assert_eq!(close(Index, 20270105, 20261229), Ok(H15_45));
    }

    #[test]
    fn test_contract_close_reads_the_row_of_that_day_on_both_sides_of_each_change() {
        for kind in KINDS {
            for (day, expected) in [
                (20260731, H15_30),
                (20260802, H15_30),
                (20260803, H15_40),
                (20261204, H15_40),
                (20261206, H15_40),
                (20261207, H15_45),
            ] {
                assert_eq!(close(kind, 20270126, day), Ok(expected), "{kind:?} {day}");
            }
        }
        // Under the August circular an expiring index contract ran to 15:40.
        assert_eq!(close(DerivativeKind::Index, 20261027, 20261027), Ok(H15_40));
    }

    #[test]
    fn test_contract_close_refuses_what_it_does_not_know() {
        use DerivativeKind::Index;
        assert_eq!(close(Index, 20261229, 20261230), Err(CloseRefusal::Expired));
        assert_eq!(
            close(Index, 20251230, 20251230),
            Err(CloseRefusal::BeforeTable)
        );
        for bad in [0, 261229, 20260230, 20261301, 20261200, u32::MAX] {
            assert_eq!(close(Index, bad, 20261229), Err(CloseRefusal::BadDate));
            assert_eq!(close(Index, 20261229, bad), Err(CloseRefusal::BadDate));
        }
        assert_eq!(
            contract_close(Index, 20261229, 20261229, SessionKind::Special),
            Err(CloseRefusal::SpecialSession)
        );
        assert_eq!(
            contract_close(Index, 20261229, 20261229, SessionKind::Unknown),
            Err(CloseRefusal::CalendarUnknown)
        );
    }

    #[test]
    fn test_from_muhurat_answer_never_reads_a_missing_calendar_as_ordinary() {
        assert_eq!(
            SessionKind::from_muhurat_answer(Some(false)),
            SessionKind::Regular
        );
        assert_eq!(
            SessionKind::from_muhurat_answer(Some(true)),
            SessionKind::Special
        );
        assert_eq!(SessionKind::from_muhurat_answer(None), SessionKind::Unknown);
    }

    #[test]
    fn test_close_row_on_names_a_source_for_every_row() {
        assert_eq!(close_row_on(20251231), Err(CloseRefusal::BeforeTable));
        for row in CLOSE_ROWS {
            assert_eq!(close_row_on(row.from_ymd), Ok(row));
            assert!(row.source.len() > 20, "{row:?}");
            assert!(ist_midnight_secs(row.from_ymd).is_ok());
        }
    }

    #[test]
    fn test_ist_midnight_secs_is_a_whole_day() {
        assert_eq!(ist_midnight_secs(19700101), Ok(0));
        assert_eq!(ist_midnight_secs(19700102), Ok(86_400));
        // 2026-10-28 00:00, the value the audit-row tests use.
        assert_eq!(ist_midnight_secs(20261028), Ok(1_793_145_600));
    }

    #[test]
    fn test_stamp_gives_todays_close_and_the_expiry_close() {
        let midnight = ist_midnight_secs(20261224).expect("date");
        let c = ContractClock::stamp(
            DerivativeKind::Index,
            20261229,
            20261224,
            SessionKind::Regular,
        )
        .expect("clock");
        assert!(!c.expires_today);
        assert_eq!(c.close_today_ist_secs, midnight + i64::from(H15_45));
        assert_eq!(
            c.expiry_close_ist_secs,
            midnight + 5 * SECS_PER_DAY + i64::from(H15_30)
        );
        // A day before the December change, on a contract that expires after
        // it: today reads the old row, the expiry reads the new one.
        let c = ContractClock::stamp(
            DerivativeKind::Stock,
            20261229,
            20261204,
            SessionKind::Regular,
        )
        .expect("clock");
        let day = ist_midnight_secs(20261204).expect("date");
        assert_eq!(c.close_today_ist_secs, day + i64::from(H15_40));
        assert_eq!(
            c.expiry_close_ist_secs,
            day + 25 * SECS_PER_DAY + i64::from(H15_45)
        );
    }

    #[test]
    fn test_time_left_whole_minutes_and_whole_days_around_the_close() {
        assert_eq!(time_left(100, 99), TimeLeft::Left { secs: 1 });
        assert_eq!(time_left(100, 99).whole_minutes(), Some(0));
        assert_eq!(time_left(100, 100), TimeLeft::Ended);
        assert_eq!(time_left(100, 101).whole_minutes(), None);
        assert_eq!(time_left(100, 101).whole_days(), None);
        assert_eq!(time_left(i64::MIN, i64::MAX), TimeLeft::Ended);
        assert_eq!(
            time_left(i64::MAX, i64::MIN),
            TimeLeft::Left { secs: i64::MAX }
        );
    }

    #[test]
    fn test_left_today_and_left_to_expiry_at_15_00_on_expiry_day() {
        let c = ContractClock::stamp(
            DerivativeKind::Index,
            20261229,
            20261229,
            SessionKind::Regular,
        )
        .expect("clock");
        let at = ist_midnight_secs(20261229).expect("date") + 15 * 3_600;
        // 30 minutes, not the 45 a flat 15:45 close would give.
        assert_eq!(c.left_today(at).whole_minutes(), Some(30));
        assert_eq!(c.left_to_expiry(at).whole_minutes(), Some(30));
        assert_eq!(c.left_today(at + 1_800), TimeLeft::Ended);
        // Six days earlier it is six whole days and 30 minutes.
        assert_eq!(
            c.left_to_expiry(at - 6 * SECS_PER_DAY).whole_days(),
            Some(6)
        );
    }

    #[test]
    fn test_close_refusal_as_str_labels_are_distinct() {
        let all = [
            CloseRefusal::BadDate,
            CloseRefusal::Expired,
            CloseRefusal::BeforeTable,
            CloseRefusal::SpecialSession,
            CloseRefusal::CalendarUnknown,
            CloseRefusal::VenueNotCovered,
            CloseRefusal::KindUnknown,
        ];
        let labels: std::collections::BTreeSet<&str> = all.iter().map(|r| r.as_str()).collect();
        assert_eq!(labels.len(), all.len());
    }

    fn ymd(days_from_2026: i64) -> u32 {
        use chrono::Datelike;
        let d = NaiveDate::from_ymd_opt(2026, 1, 1).expect("date")
            + chrono::Duration::days(days_from_2026);
        u32::try_from(d.year()).expect("year") * 10_000 + d.month() * 100 + d.day()
    }

    proptest! {
        /// Every (kind, day, expiry) gets one of the three known closes or a
        /// refusal, an index contract never outlives a stock one, and only an
        /// expiring index contract can close earlier than the rest.
        #[test]
        fn proptest_contract_close_is_total_and_ordered(
            day in 0_i64..1_200,
            ahead in -40_i64..400,
        ) {
            let (d, e) = (ymd(day), ymd((day + ahead).max(0)));
            let index = close(DerivativeKind::Index, e, d);
            let stock = close(DerivativeKind::Stock, e, d);
            if d > e {
                prop_assert_eq!(index, Err(CloseRefusal::Expired));
                prop_assert_eq!(stock, Err(CloseRefusal::Expired));
            } else {
                let (i, s) = (index.expect("index"), stock.expect("stock"));
                prop_assert!([H15_30, H15_40, H15_45].contains(&i));
                prop_assert!(i <= s);
                if d != e {
                    prop_assert_eq!(i, s);
                }
            }
        }

        /// The countdown only ever falls, by exactly the seconds that passed,
        /// and is never zero or negative.
        #[test]
        fn proptest_time_left_falls_with_time_and_never_reaches_zero(
            close in -4_000_000_000_i64..4_000_000_000,
            at in -4_000_000_000_i64..4_000_000_000,
            step in 0_i64..100_000,
        ) {
            match (time_left(close, at), time_left(close, at + step)) {
                (TimeLeft::Left { secs: a }, TimeLeft::Left { secs: b }) => {
                    prop_assert!(b > 0);
                    prop_assert_eq!(a - b, step);
                }
                (TimeLeft::Left { secs }, TimeLeft::Ended) => prop_assert!(secs <= step),
                (TimeLeft::Ended, later) => prop_assert_eq!(later, TimeLeft::Ended),
            }
        }

        /// The close on the expiry day is never before the close today, and
        /// both stay inside their own day.
        #[test]
        fn proptest_stamp_instants_stay_inside_their_days(
            day in 0_i64..1_200,
            ahead in 0_i64..400,
            index in any::<bool>(),
        ) {
            let kind = if index { DerivativeKind::Index } else { DerivativeKind::Stock };
            let (d, e) = (ymd(day), ymd(day + ahead));
            let c = ContractClock::stamp(kind, e, d, SessionKind::Regular).expect("clock");
            let (dm, em) = (ist_midnight_secs(d).expect("day"), ist_midnight_secs(e).expect("exp"));
            prop_assert!((dm..dm + SECS_PER_DAY).contains(&c.close_today_ist_secs));
            prop_assert!((em..em + SECS_PER_DAY).contains(&c.expiry_close_ist_secs));
            prop_assert!(c.close_today_ist_secs <= c.expiry_close_ist_secs);
            prop_assert_eq!(c.expires_today, ahead == 0);
        }
    }
}
