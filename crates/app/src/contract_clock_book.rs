//! Today's closing time of every option contract, for order-time questions.
//!
//! The dated rule lives in `tickvault_common::contract_clock` (pure). This
//! module applies it once each morning to every option row of the day's
//! contract file and publishes the result, so the readers below ask one
//! process-wide book instead of each keeping a closing time of its own:
//!
//! | Reader | Question | When |
//! |---|---|---|
//! | the paper fill chain (`LiveFillChain::decide`) | does an entry's whole fill window end before the contract stops? | per order, never per tick; only with `[live_fill] contract_close_gate` |
//! | `contract_clock_watch` | is a paper position still open near or after its contract's close? | every 30 s on the order runtime's housekeeping tick |
//!
//! Exits are never asked about: a contract about to stop is exactly when an
//! exit matters most.
//!
//! # Unknown is an answer
//!
//! A contract that is not in the file, a book built for another day, a special
//! session, a contract that is not on NSE: each comes back as a named
//! [`ClockUnknown`], never as a default time.
//!
//! # Complexity
//!
//! Building is O(option rows), about 120,000, once a day at the first contract
//! attach that reads the file, off the runtime worker; a later attach attempt
//! only fingerprints the rows, O(option rows) and no allocation. A question is one
//! `ArcSwap` load and one hash probe, O(1), no lock and no allocation. SPACE:
//! one entry per option row of the file (Assumed under 10 MB, not measured),
//! replaced daily.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arc_swap::ArcSwapOption;
use chrono::NaiveDate;
use tracing::{info, warn};

use tickvault_common::constants::{
    CSV_EXCHANGE_MCX, IST_UTC_OFFSET_SECONDS, is_mcx_major_future_underlying,
    is_mcx_major_option_underlying,
};
use tickvault_common::contract_clock::{
    CloseRefusal, ContractClock, DerivativeKind, SessionKind, TimeLeft, ist_midnight_secs,
};
use tickvault_common::session_window::mcx_close_secs_of_day_ist;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::InstrumentClass;
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;

use crate::contract_underlying_map::ContractKey;
use crate::dhan_contract_universe::ContractRow;
use crate::expiry_scope_check::artifact_derivative_segment;

const SECS_PER_DAY: i64 = 86_400;

/// The start of the refusal reason for an entry whose fill window does not
/// fit before the contract stops trading. The report groups on the text
/// before the first `;`, so the minutes go after it.
pub const REASON_CONTRACT_CLOSING: &str = "contract_closing";
/// The start of the refusal reason for an entry in a contract whose closing
/// time is not known.
pub const REASON_CLOSE_UNKNOWN: &str = "contract_close_unknown";

/// Why the book has no closing time for a contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClockUnknown {
    /// No contract file was read in this process yet.
    NotPublished,
    /// The published book is for another trading day.
    OtherDay,
    /// Today's contract file does not list the contract.
    NotListed,
    /// The contract is listed and the dated rule refused it.
    Refused(CloseRefusal),
    /// Two live contract rows in the same file disagree for the same key.
    Ambiguous,
}

impl ClockUnknown {
    /// A fixed label for rows and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotPublished => "not_published",
            Self::OtherDay => "other_day",
            Self::NotListed => "not_listed",
            Self::Refused(why) => why.as_str(),
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// Why an entry is refused on its contract's closing time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryRefusal {
    /// The contract stops before the entry's fill window ends. The time left
    /// is counted from the decision.
    Closing(TimeLeft),
    /// The closing time is not known.
    Unknown(ClockUnknown),
}

impl EntryRefusal {
    /// The event row's reason text. Allocates; only on a refusal.
    #[must_use]
    pub fn reason(self) -> String {
        match self {
            // 0 once ended: no whole minute is left.
            Self::Closing(left) => format!(
                "{REASON_CONTRACT_CLOSING};minutes_left={}",
                left.whole_minutes().unwrap_or(0)
            ),
            Self::Unknown(why) => format!("{REASON_CLOSE_UNKNOWN}:{}", why.as_str()),
        }
    }
}

/// Every option contract's clock for one trading day.
#[derive(Debug)]
struct DayClocks {
    day_ymd: u32,
    /// IST day number (IST epoch seconds / 86,400).
    day_number: i64,
    session: SessionKind,
    /// [`rows_print_iter`] of the rows the build read, so an unchanged file is
    /// not built twice and a changed one of the same length is.
    rows_print: (usize, u64),
    clocks: HashMap<ContractKey, Result<ContractClock, ClockUnknown>, ahash::RandomState>,
}

/// Merges two clock outcomes for the same `(security_id, segment)` key.
/// Commutative, associative, and idempotent so row order never changes the
/// book: `Expired` never overwrites a live clock (mirroring
/// `contract_facts::keep`), identical live clocks stay live, and disagreeing
/// live outcomes collapse to [`ClockUnknown::Ambiguous`]. Pure, O(1).
fn merge_clock(
    cur: Result<ContractClock, ClockUnknown>,
    next: Result<ContractClock, ClockUnknown>,
) -> Result<ContractClock, ClockUnknown> {
    if cur == next {
        return cur;
    }
    match (cur, next) {
        (Err(ClockUnknown::Ambiguous), _) | (_, Err(ClockUnknown::Ambiguous)) => {
            Err(ClockUnknown::Ambiguous)
        }
        (Err(ClockUnknown::Refused(CloseRefusal::Expired)), other)
        | (other, Err(ClockUnknown::Refused(CloseRefusal::Expired))) => other,
        _ => Err(ClockUnknown::Ambiguous),
    }
}

/// The kind of a derivative class of the contract file, or `None` for anything
/// else (`OPTIDX`/`FUTIDX` → `Index`, `OPTSTK`/`FUTSTK`/`FUTCOM`/`OPTFUT` →
/// `Stock`). Pure, O(1).
#[must_use]
pub fn kind_of_class(class: &str) -> Option<DerivativeKind> {
    match InstrumentClass::from_master_field(class) {
        InstrumentClass::IndexOption | InstrumentClass::IndexFuture => Some(DerivativeKind::Index),
        InstrumentClass::StockOption
        | InstrumentClass::StockFuture
        | InstrumentClass::CommodityFuture
        | InstrumentClass::CommodityOption => Some(DerivativeKind::Stock),
        InstrumentClass::Index | InstrumentClass::Equity | InstrumentClass::Other => None,
    }
}

fn mcx_clock_of_row(
    row: &ContractRow,
    class: InstrumentClass,
    day_ymd: u32,
    session: SessionKind,
) -> Result<ContractClock, CloseRefusal> {
    let trimmed = row.u.trim();
    let authorized = !row.u.chars().any(char::is_control)
        && match class {
            InstrumentClass::CommodityFuture => is_mcx_major_future_underlying(trimmed),
            InstrumentClass::CommodityOption => is_mcx_major_option_underlying(trimmed),
            InstrumentClass::Index
            | InstrumentClass::Equity
            | InstrumentClass::IndexFuture
            | InstrumentClass::StockFuture
            | InstrumentClass::IndexOption
            | InstrumentClass::StockOption
            | InstrumentClass::Other => false,
        };
    if !authorized {
        return Err(CloseRefusal::VenueNotCovered);
    }
    let expiry_midnight = ist_midnight_secs(row.e)?;
    let today_midnight = ist_midnight_secs(day_ymd)?;
    if day_ymd > row.e {
        return Err(CloseRefusal::Expired);
    }
    match session {
        SessionKind::Regular => {}
        SessionKind::Special => return Err(CloseRefusal::SpecialSession),
        SessionKind::Unknown => return Err(CloseRefusal::CalendarUnknown),
    }
    let today_date = date_of(day_ymd).ok_or(CloseRefusal::BadDate)?;
    let expiry_date = date_of(row.e).ok_or(CloseRefusal::BadDate)?;
    let close_today = mcx_close_secs_of_day_ist(today_date);
    let close_expiry = mcx_close_secs_of_day_ist(expiry_date);
    Ok(ContractClock {
        kind: DerivativeKind::Stock,
        expires_today: day_ymd == row.e,
        close_today_ist_secs: today_midnight.saturating_add(i64::from(close_today)),
        expiry_close_ist_secs: expiry_midnight.saturating_add(i64::from(close_expiry)),
    })
}

/// One contract-file row's clock on `day_ymd`. Covers:
/// - NSE F&O rows (`OPTIDX`/`OPTSTK`/`FUTIDX`/`FUTSTK`: `15:30` expiring index / `15:45` regular),
/// - BSE SENSEX `FUTIDX` and `OPTIDX` (SEBI-harmonized exchange close: `15:30` expiring index / `15:45` regular),
/// - Authorized MCX Choice B derivatives (`FUTCOM` major 20, `OPTFUT` major 10:
///   `23:30` US-DST summer / `23:55` winter IST via `mcx_close_secs_of_day_ist`).
/// Every other BSE row (`BANKEX`, `SENSEX50`, `OPTSTK`, `FUTSTK`), unauthorized
/// MCX commodity, and unsupported exchange returns `VenueNotCovered`. Pure, O(1).
///
/// # Errors
/// As [`ContractClock::stamp`], plus `VenueNotCovered` and `KindUnknown`.
pub fn clock_of_row(
    row: &ContractRow,
    day_ymd: u32,
    session: SessionKind,
) -> Result<ContractClock, CloseRefusal> {
    let class = InstrumentClass::from_master_field(&row.c);
    if row.x == CSV_EXCHANGE_MCX {
        return mcx_clock_of_row(row, class, day_ymd, session);
    }
    let covered = (row.x == "NSE"
        && !matches!(
            class,
            InstrumentClass::CommodityFuture | InstrumentClass::CommodityOption
        ))
        || (row.x == "BSE"
            && matches!(
                class,
                InstrumentClass::IndexFuture | InstrumentClass::IndexOption
            )
            && !row.u.chars().any(char::is_control)
            && row.u.trim() == "SENSEX");
    if !covered {
        return Err(CloseRefusal::VenueNotCovered);
    }
    let kind = kind_of_class(&row.c).ok_or(CloseRefusal::KindUnknown)?;
    ContractClock::stamp(kind, row.e, day_ymd, session)
}

/// Whether a segment holds contracts that end, so the question applies at
/// all. A stock or an index price has no contract close. O(1).
#[must_use]
pub const fn is_contract_segment(segment: ExchangeSegment) -> bool {
    matches!(
        segment,
        ExchangeSegment::NseFno
            | ExchangeSegment::BseFno
            | ExchangeSegment::NseCurrency
            | ExchangeSegment::BseCurrency
            | ExchangeSegment::McxComm
    )
}

/// An order-free fingerprint of what a build reads from the rows: how many,
/// and the sum of one hash per row over its id, exchange, class, expiry and
/// underlying. O(rows), no allocation.
fn rows_print_iter<'a>(rows: impl ExactSizeIterator<Item = &'a ContractRow>) -> (usize, u64) {
    let len = rows.len();
    let hasher = ahash::RandomState::with_seeds(1, 2, 3, 4);
    let sum = rows.fold(0_u64, |sum, r| {
        sum.wrapping_add(hasher.hash_one((r.i, r.x.as_str(), r.c.as_str(), r.e, r.u.as_str())))
    });
    (len, sum)
}

/// Whether `row` is a derivative row (`OPTIDX`/`OPTSTK`/`FUTIDX`/`FUTSTK` on
/// `NSE`/`BSE`, or `FUTCOM`/`OPTFUT` on `MCX`) with a non-zero security id.
/// Pure, O(1).
fn is_clock_derivative_row(row: &ContractRow) -> bool {
    row.i != 0 && artifact_derivative_segment(&row.x, &row.c).is_some()
}

/// Builds the per-`(security_id, segment)` closing-time map for `day_ymd`
/// from raw derivative rows (`OPTIDX`/`OPTSTK`/`FUTIDX`/`FUTSTK` on `NSE`/`BSE`,
/// `FUTCOM`/`OPTFUT` on `MCX`, `i != 0`).
///
/// Expired or zero-expiry rows (`e == 0 || e < day_ymd`) are classified as
/// inactive BEFORE venue coverage is consulted, so an expired unauthorized
/// row (such as an expired BSE `OPTIDX` sharing an id with a live BSE SENSEX
/// `FUTIDX`, or an expired unauthorized MCX row sharing an id with a live
/// authorized MCX contract) is strictly superseded by any live row
/// (`e >= day_ymd`). Disagreeing live rows — different close times, different
/// `(class, expiry, underlying)`, or a live unauthorized row colliding with a
/// live covered row — collapse order-independently to
/// [`ClockUnknown::Ambiguous`]. Pure, O(rows).
#[must_use]
pub(crate) fn build_clock_map<'a>(
    rows: impl Iterator<Item = &'a ContractRow>,
    day_ymd: u32,
    session: SessionKind,
) -> HashMap<ContractKey, Result<ContractClock, ClockUnknown>, ahash::RandomState> {
    #[derive(Clone, Copy)]
    struct Entry<'a> {
        live: bool,
        identity: Option<(InstrumentClass, u32, &'a str)>,
        outcome: Result<ContractClock, ClockUnknown>,
    }

    let (lower, _) = rows.size_hint();
    let mut entries: HashMap<ContractKey, Entry<'a>, ahash::RandomState> =
        HashMap::with_capacity_and_hasher(lower, ahash::RandomState::default());
    for row in rows {
        if row.i == 0 {
            continue;
        }
        let Some(segment) = artifact_derivative_segment(&row.x, &row.c) else {
            continue;
        };
        let class = InstrumentClass::from_master_field(&row.c);
        // Check expired / zero-expiry BEFORE venue coverage so an expired
        // unauthorized row never poisons a live contract sharing the key.
        let live = row.e != 0 && row.e >= day_ymd;
        let outcome = clock_of_row(row, day_ymd, session).map_err(ClockUnknown::Refused);
        let next = Entry {
            live,
            identity: Some((class, row.e, row.u.trim())),
            outcome,
        };
        entries
            .entry((row.i, segment))
            .and_modify(|cur| {
                *cur = match (cur.live, next.live) {
                    (true, false) => *cur,
                    (false, true) => next,
                    (true, true) => {
                        let merged = if cur.outcome == Err(ClockUnknown::Ambiguous)
                            || next.outcome == Err(ClockUnknown::Ambiguous)
                            || cur.identity != next.identity
                        {
                            Err(ClockUnknown::Ambiguous)
                        } else {
                            merge_clock(cur.outcome, next.outcome)
                        };
                        Entry {
                            live: true,
                            identity: if merged == Err(ClockUnknown::Ambiguous) {
                                None
                            } else {
                                cur.identity
                            },
                            outcome: merged,
                        }
                    }
                    (false, false) => Entry {
                        live: false,
                        identity: None,
                        outcome: merge_clock(cur.outcome, next.outcome),
                    },
                };
            })
            .or_insert(next);
    }
    entries.into_iter().map(|(k, e)| (k, e.outcome)).collect()
}

/// The published book. One per process in production ([`global`]); tests
/// build their own.
#[derive(Debug, Default)]
pub struct ContractClockBook {
    day: ArcSwapOption<DayClocks>,
}

impl ContractClockBook {
    /// An empty book: every question answers `NotPublished`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            day: ArcSwapOption::const_empty(),
        }
    }

    /// Builds and publishes `day_ymd` from the day's derivative rows (options
    /// and futures). Returns `false`, and changes nothing, when the same day,
    /// session and rows are already published or the date is not one.
    /// O(rows), cold.
    pub fn publish(&self, rows: &[ContractRow], day_ymd: u32, session: SessionKind) -> bool {
        self.publish_iter(rows.iter(), day_ymd, session)
    }

    /// Builds and publishes `day_ymd` from a slice of contract row references.
    /// O(rows), cold, zero row clones.
    #[cfg(test)]
    fn publish_refs(&self, rows: &[&ContractRow], day_ymd: u32, session: SessionKind) -> bool {
        self.publish_iter(rows.iter().copied(), day_ymd, session)
    }

    fn publish_iter<'a, I>(&self, rows: I, day_ymd: u32, session: SessionKind) -> bool
    where
        I: Iterator<Item = &'a ContractRow> + ExactSizeIterator + Clone,
    {
        let Ok(midnight) = ist_midnight_secs(day_ymd) else {
            return false;
        };
        let rows_print = rows_print_iter(rows.clone());
        let unchanged = self.day.load().as_ref().is_some_and(|d| {
            d.day_ymd == day_ymd && d.session == session && d.rows_print == rows_print
        });
        if unchanged {
            return false;
        }
        let clocks = build_clock_map(rows, day_ymd, session);
        self.day.store(Some(Arc::new(DayClocks {
            day_ymd,
            day_number: midnight.div_euclid(SECS_PER_DAY),
            session,
            rows_print,
            clocks,
        })));
        true
    }

    /// The clock of one contract on IST day `day_number`. One load and one
    /// probe, O(1), no allocation.
    ///
    /// # Errors
    /// [`ClockUnknown`], with the reason.
    pub fn clock(&self, key: ContractKey, day_number: i64) -> Result<ContractClock, ClockUnknown> {
        let day = self.day.load();
        let Some(day) = day.as_ref() else {
            return Err(ClockUnknown::NotPublished);
        };
        if day.day_number != day_number {
            return Err(ClockUnknown::OtherDay);
        }
        day.clocks
            .get(&key)
            .copied()
            .unwrap_or(Err(ClockUnknown::NotListed))
    }

    /// Whether a NEW entry must be refused: its fill window runs to
    /// `window_end_ist_secs` and must end no later than the moment its
    /// contract stops trading today. `None` lets it through; an instrument
    /// that is not a contract always gets `None`. `decision_ist_secs` is the
    /// decision candle's end (exchange time, never the box clock). O(1), no
    /// allocation.
    #[must_use]
    pub fn entry_refusal(
        &self,
        key: ContractKey,
        day_number: i64,
        decision_ist_secs: i64,
        window_end_ist_secs: i64,
    ) -> Option<EntryRefusal> {
        if !is_contract_segment(key.1) {
            return None;
        }
        match self.clock(key, day_number) {
            Ok(clock) if window_end_ist_secs <= clock.close_today_ist_secs => None,
            Ok(clock) => Some(EntryRefusal::Closing(clock.left_today(decision_ist_secs))),
            Err(why) => Some(EntryRefusal::Unknown(why)),
        }
    }

    /// Of `subscribed`, how many contracts have no closing time on
    /// `day_number`, and the first of them. O(subscribed), cold.
    #[must_use]
    pub fn without_a_close(
        &self,
        subscribed: &[SubscribeInstrument],
        day_number: i64,
    ) -> (usize, Option<(ContractKey, ClockUnknown)>) {
        let mut count = 0_usize;
        let mut first = None;
        for i in subscribed {
            let key = (i.security_id, i.segment);
            if !is_contract_segment(i.segment) {
                continue;
            }
            if let Err(why) = self.clock(key, day_number) {
                count += 1;
                if first.is_none() {
                    first = Some((key, why));
                }
            }
        }
        (count, first)
    }

    /// Of `subscribed`, the contract that ENDS first (its close on its own
    /// expiry day) and the time it has left at `at_ist_secs`. `None` when no
    /// subscribed contract has a known close on `day_number`. O(subscribed),
    /// cold.
    #[must_use]
    pub fn soonest_end(
        &self,
        subscribed: &[SubscribeInstrument],
        day_number: i64,
        at_ist_secs: i64,
    ) -> Option<(ContractKey, TimeLeft)> {
        subscribed
            .iter()
            .filter(|i| is_contract_segment(i.segment))
            .filter_map(|i| {
                let key = (i.security_id, i.segment);
                self.clock(key, day_number).ok().map(|c| (key, c))
            })
            .min_by_key(|(_, c)| c.expiry_close_ist_secs)
            .map(|(key, c)| (key, c.left_to_expiry(at_ist_secs)))
    }
}

static GLOBAL: ContractClockBook = ContractClockBook::new();

/// The process-wide book. O(1).
#[must_use]
pub fn global() -> &'static ContractClockBook {
    &GLOBAL
}

/// The kind of session `day` has, by the installed trading calendar. O(1).
#[must_use]
pub fn session_kind_of(day: Option<NaiveDate>) -> SessionKind {
    SessionKind::from_muhurat_answer(
        day.and_then(tickvault_common::market_hours::installed_calendar_says_muhurat),
    )
}

/// `YYYYMMDD` to a date. O(1).
fn date_of(ymd: u32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(
        i32::try_from(ymd / 10_000).ok()?,
        ymd / 100 % 100,
        ymd % 100,
    )
}

/// The last count of subscribed contracts with no closing time, so attach
/// retries do not repeat the same line. `usize::MAX` before the first.
static LAST_MISSING: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Publishes today's clocks into the process-wide book from the contract
/// attach, and says once per change how many SUBSCRIBED contracts have no
/// closing time. Log only: no page. Cold, on the attach task; the build runs
/// off the runtime worker.
pub fn publish_for_attach(
    rows: &[ContractRow],
    subscribed: &[SubscribeInstrument],
    today_ymd: u32,
) {
    let session = session_kind_of(date_of(today_ymd));
    let (built, derivative_rows) = tickvault_storage::off_worker::off_worker(|| {
        let count = rows
            .iter()
            .filter(|row| is_clock_derivative_row(row))
            .count();
        (GLOBAL.publish(rows, today_ymd, session), count)
    });
    let Ok(midnight) = ist_midnight_secs(today_ymd) else {
        return;
    };
    let (missing, first) = GLOBAL.without_a_close(subscribed, midnight.div_euclid(SECS_PER_DAY));
    if built {
        let now_ist_secs = chrono::Utc::now().timestamp() + i64::from(IST_UTC_OFFSET_SECONDS);
        let soonest = GLOBAL
            .soonest_end(subscribed, midnight.div_euclid(SECS_PER_DAY), now_ist_secs)
            .map(|(_, left)| left);
        info!(
            day = today_ymd,
            derivative_rows,
            subscribed = subscribed.len(),
            without_a_close = missing,
            soonest_end_days_left = soonest.and_then(TimeLeft::whole_days),
            soonest_end_minutes_left = soonest.and_then(TimeLeft::whole_minutes),
            "contract clock: today's closing time worked out for every derivative contract"
        );
    }
    if LAST_MISSING.swap(missing, Ordering::Relaxed) != missing
        && let Some(((security_id, segment), why)) = first
    {
        warn!(
            source = "contract_clock_missing",
            day = today_ymd,
            without_a_close = missing,
            sample_security_id = security_id,
            sample_segment = segment.as_str(),
            why = why.as_str(),
            "contract clock: some subscribed contracts have no known closing time today; with \
             the close gate on, new paper entries in them are refused (exits still go out)"
        );
    }
}

#[cfg(test)]
#[path = "contract_clock_book_tests.rs"]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::*;

    fn row(i: u64, x: &str, c: &str, e: u32) -> ContractRow {
        ContractRow {
            i,
            x: x.to_owned(),
            c: c.to_owned(),
            e,
            s: 0,
            l: String::new(),
            u: "NIFTY".to_owned(),
            z: 0,
        }
    }

    #[test]
    fn test_wave42_contract_clock_reused_id_never_overwrites_live() {
        let day_ymd = 20260618;
        let day_num = ist_midnight_secs(day_ymd)
            .expect("valid date")
            .div_euclid(SECS_PER_DAY);
        let expired = row(42_001, "NSE", "OPTIDX", 20260611);
        let live_idx = row(42_001, "NSE", "OPTIDX", 20260625);
        let live_other_exp = row(42_001, "NSE", "OPTIDX", 20260702);
        let live_stk = row(42_001, "NSE", "OPTSTK", 20260625);
        let bse_same_id = row(42_001, "BSE", "OPTIDX", 20260625);
        let expected_live = clock_of_row(&live_idx, day_ymd, SessionKind::Regular).expect("live");
        let nse_key = (42_001, ExchangeSegment::NseFno);
        let bse_key = (42_001, ExchangeSegment::BseFno);

        // Both orders of [expired, live] and [live, expired] yield the live clock.
        for rows in [
            vec![expired.clone(), live_idx.clone()],
            vec![live_idx.clone(), expired.clone()],
            vec![expired.clone(), live_idx.clone(), expired.clone()],
            vec![live_idx.clone(), live_idx.clone(), expired.clone()],
        ] {
            let book = ContractClockBook::new();
            assert!(book.publish(&rows, day_ymd, SessionKind::Regular));
            assert_eq!(book.clock(nse_key, day_num), Ok(expected_live));
        }

        // Only expired rows stays Refused(Expired).
        let book_exp = ContractClockBook::new();
        assert!(book_exp.publish(
            &[expired.clone(), expired.clone()],
            day_ymd,
            SessionKind::Regular
        ));
        assert_eq!(
            book_exp.clock(nse_key, day_num),
            Err(ClockUnknown::Refused(CloseRefusal::Expired))
        );

        // Two disagreeing live rows (different expiry or different kind) collapse to Ambiguous
        // regardless of row order and even if an expired row also appears.
        for rows in [
            vec![live_idx.clone(), live_other_exp.clone()],
            vec![live_other_exp.clone(), live_idx.clone()],
            vec![expired.clone(), live_idx.clone(), live_other_exp.clone()],
            vec![live_idx.clone(), live_other_exp.clone(), expired.clone()],
            vec![live_idx.clone(), live_stk.clone()],
            vec![live_stk.clone(), live_idx.clone()],
        ] {
            let book = ContractClockBook::new();
            assert!(book.publish(&rows, day_ymd, SessionKind::Regular));
            assert_eq!(book.clock(nse_key, day_num), Err(ClockUnknown::Ambiguous));
            assert_eq!(ClockUnknown::Ambiguous.as_str(), "ambiguous");
            assert_eq!(
                EntryRefusal::Unknown(ClockUnknown::Ambiguous).reason(),
                "contract_close_unknown:ambiguous"
            );
        }

        // Same security id on BSE never collides with NSE.
        let book_seg = ContractClockBook::new();
        assert!(book_seg.publish(
            &[live_idx, bse_same_id, expired],
            day_ymd,
            SessionKind::Regular
        ));
        assert_eq!(book_seg.clock(nse_key, day_num), Ok(expected_live));
        assert_eq!(
            book_seg.clock(bse_key, day_num),
            Err(ClockUnknown::Refused(CloseRefusal::VenueNotCovered))
        );
    }
}
