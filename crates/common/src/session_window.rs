//! The persistence session window — one definition, used by every writer.
//!
//! # Why this module exists
//!
//! Operator requirement, 2026-09-05 (verbatim): *"clelary ensure to capture the
//! data starting 9 am till 3.39 pm alone only dude i mean even if we try to do
//! outisde of an yamkret horus chekc or whatver it is our ts and received at
//! shodu lbe always between 9 am and 3.39 pm"*.
//!
//! Two constants already named that window —
//! [`TICK_PERSIST_START_SECS_OF_DAY_IST`] (09:00) and
//! [`TICK_PERSIST_END_SECS_OF_DAY_IST`] (15:45, **exclusive**, so the last
//! accepted instant is 15:44:59.999999999) — and **nothing on any write path
//! read either of them.** `dhan_feed_stack.rs` says so in its own words:
//!
//! > "there is no persistence window GATE on this lane at all —
//! > `tick_persistence.rs` references neither constant (grep: zero hits). A row
//! > outside the window is written because NOTHING STOPS THE WRITER, not
//! > because a wider window permits it."
//!
//! So the window was documentation, not enforcement, and editing the constants
//! would have changed nothing. This module is the enforcement.
//!
//! # Why here and not in the tick writer
//!
//! `ticks` is not the only table with the problem — `market_depth` has no gate
//! either. Putting the decision in ONE pure function keeps the two writers from
//! drifting into different definitions of "the session", which is exactly how
//! the candle window and the persistence window came to be documented as
//! different when they are identical.
//!
//! # Complexity
//!
//! O(1) time, O(1) space: two integer divisions and two comparisons. No
//! allocation, no lookup, no branch on instrument. Safe on the hot path.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::constants::{
    ARRIVAL_GRACE_TAIL_SECS, EXCHANGE_SEGMENT_MCX_COMM, MCX_ARRIVAL_GRACE_SECS,
    MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, MCX_CLOSE_WINTER_SECS_OF_DAY_IST, MCX_OPEN_SECS_OF_DAY_IST,
    MUHURAT_PERSIST_END_SECS_OF_DAY_IST, MUHURAT_PERSIST_START_SECS_OF_DAY_IST, SECONDS_PER_DAY,
    TICK_PERSIST_END_SECS_OF_DAY_IST, TICK_PERSIST_START_SECS_OF_DAY_IST,
};

/// Nanoseconds in one second. Local rather than imported: `constants.rs` has no
/// such name today, and inventing a workspace-wide one for a single division
/// invites the next reader to reach for it where a `Duration` belongs.
const NANOS_PER_SECOND: i64 = 1_000_000_000;
const NANOS_PER_SECOND_U64: u64 = 1_000_000_000;

/// Why a row was refused, or that it was accepted.
///
/// A distinct reason per cause because the operator-facing question is never
/// "how many were refused" but "which kind" — a pre-open refusal is routine,
/// an unknown-receipt refusal means a WAL format we can no longer time-stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowVerdict {
    /// Both stamps are inside [09:00, 15:45) IST. Write it.
    InWindow,
    /// The designated timestamp falls outside the window.
    TsOutOfWindow,
    /// The designated timestamp is fine but the RECEIPT clock is outside it.
    ///
    /// Reachable on a replay: a frame captured at 15:39 that is re-offered by a
    /// boot at 17:00 keeps its in-window `ts` and carries an out-of-window
    /// receipt only if the receipt was re-stamped. With TVW3+ records the
    /// original receipt is preserved, so this arm is the honest detector for a
    /// path that re-stamps when it should not.
    ReceivedAtOutOfWindow,
}

impl WindowVerdict {
    /// The metric label for this verdict. `&'static str` so the counter is
    /// allocation-free on the hot path.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::InWindow => "in_window",
            Self::TsOutOfWindow => "ts_out_of_window",
            Self::ReceivedAtOutOfWindow => "received_at_out_of_window",
        }
    }

    /// True when the row must NOT be written.
    ///
    /// # Only the DESIGNATED timestamp refuses. The receipt never does.
    ///
    /// CORRECTED 2026-09-05 by an adversarial review, and the first version of
    /// this function was WRONG in the most expensive possible direction.
    ///
    /// It returned `true` for [`Self::ReceivedAtOutOfWindow`] too. The two
    /// clocks differ by DELIVERY LAG, and this repository's own measured Dhan
    /// lag (`websocket-connection-scope-lock.md` §E, 2026-07-06) is p50
    /// **1.38 s**, p95 **14.93 s**, p99 **46.37 s**, max **198.69 s**. So a
    /// trade stamped by the exchange at 15:39:30 -- squarely in window, and
    /// part of the closing-auction stretch -- that reached us at 15:40:05 was
    /// REFUSED, silently and permanently: the caller returns `Ok(())` and does
    /// not mark the frame unapplied, so no replay ever re-offers it.
    ///
    /// At the measured p99 that discards the last ~46 seconds of every
    /// session for the slowest 1% of ticks; at the measured max, the last
    /// ~3.3 minutes. The module doc above warns in as many words against
    /// discarding "the closing-auction prints" -- and the receipt leg
    /// discarded them anyway.
    ///
    /// The distinction that fixes it: `ts` says WHAT THE ROW IS -- an event
    /// that happened at that instant -- while `received_at` says how fast our
    /// network was. A real print must never be dropped because the vendor was
    /// slow, which is the operator's first principle ("not even a single tick
    /// should be missed"). So the receipt is COUNTED and LOGGED, never
    /// refused: see [`Self::is_noteworthy`].
    ///
    /// The operator's rule was "ts and received_at always between 9 am and
    /// 3.39 pm". Its purpose is to stop OUT-OF-SESSION data polluting the
    /// tables -- a restart at 18:00, a replay the next morning -- and `ts`
    /// alone achieves that completely, because `ts` is the designated
    /// timestamp every partition, query and retention sweep keys on.
    #[must_use]
    pub const fn is_refusal(self) -> bool {
        matches!(self, Self::TsOutOfWindow)
    }

    /// True when the verdict is worth counting -- a refusal, OR an accepted
    /// row whose receipt fell outside the window.
    ///
    /// Separate from [`Self::is_refusal`] so the late-arrival case stays
    /// VISIBLE without being destructive. A rising
    /// `received_at_out_of_window` count is the honest signal that the vendor
    /// is delivering the close late; it is not a reason to delete the close.
    #[must_use]
    pub const fn is_noteworthy(self) -> bool {
        !matches!(self, Self::InWindow)
    }
}

/// The regular window as text for a log line, for example
/// `09:00:00 to 15:45:00 IST (end excluded)`. Written from the two window
/// constants, so the text always names the window the gate applies (a literal
/// in the refusal warning still said 15:39:59 after the close moved to 15:45).
/// Pure, no allocation.
#[derive(Debug, Clone, Copy)]
pub struct PersistWindowText;

impl std::fmt::Display for PersistWindowText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (start, end) = (
            TICK_PERSIST_START_SECS_OF_DAY_IST,
            TICK_PERSIST_END_SECS_OF_DAY_IST,
        );
        write!(
            f,
            "{:02}:{:02}:{:02} to {:02}:{:02}:{:02} IST (end excluded)",
            start / 3_600,
            start / 60 % 60,
            start % 60,
            end / 3_600,
            end / 60 % 60,
            end % 60
        )
    }
}

/// True when an IST epoch-nanosecond stamp falls inside
/// `[TICK_PERSIST_START_SECS_OF_DAY_IST, TICK_PERSIST_END_SECS_OF_DAY_IST)`
/// (09:00 to 15:45 IST since 2026-12-07).
///
/// The end is EXCLUSIVE: the last accepted instant is one nanosecond before
/// it. Do not pull the end constant back a minute to make it read like the
/// last accepted minute: that would discard that whole minute, including the
/// closing-auction prints.
#[inline]
#[must_use]
pub fn nanos_in_session_window(ist_nanos: i64) -> bool {
    if ist_nanos < 0 {
        // A negative IST stamp is a pre-1970 clock or a corrupt widening.
        // Refuse rather than let a modulo produce a plausible seconds-of-day.
        return false;
    }
    let secs_of_day = (ist_nanos / NANOS_PER_SECOND) % i64::from(SECONDS_PER_DAY);
    secs_of_day >= i64::from(TICK_PERSIST_START_SECS_OF_DAY_IST)
        && secs_of_day < i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST)
}

/// Seconds-of-day for an IST epoch-nanosecond stamp, or `None` if the stamp is
/// negative.
///
/// A negative IST stamp is a pre-1970 clock or a corrupt widening. It is
/// rejected here rather than left to a modulo, which on a negative input would
/// produce a plausible-looking seconds-of-day and let a corrupt row through.
#[inline]
fn secs_of_day(ist_nanos: i64) -> Option<i64> {
    if ist_nanos < 0 {
        return None;
    }
    Some((ist_nanos / NANOS_PER_SECOND) % i64::from(SECONDS_PER_DAY))
}

/// True when an IST epoch-nanosecond stamp falls inside the MUHURAT evening
/// session, [18:00, 19:30) IST.
///
/// NSE trades a ceremonial ~1-hour session on Diwali. The box connects for it —
/// `main.rs` computes `is_muhurat` from the calendar and installs it via
/// [`crate::muhurat::init_muhurat_session`] — so without this the whole session
/// would connect, receive, and persist nothing: a live connection storing zero
/// data, which is the false-OK class the charter forbids.
#[inline]
#[must_use]
pub fn nanos_in_muhurat_window(ist_nanos: i64) -> bool {
    match secs_of_day(ist_nanos) {
        None => false,
        Some(s) => {
            s >= i64::from(MUHURAT_PERSIST_START_SECS_OF_DAY_IST)
                && s < i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST)
        }
    }
}

/// True when the stamp is inside ANY window open on this day — the regular
/// session always, plus the Muhurat evening session when `muhurat_active`.
///
/// PURE by design: the flag is a parameter, never a global read, so every
/// window decision stays unit-testable in isolation and cannot be perturbed by
/// another test in the same process setting the boot `OnceLock`. The global is
/// read exactly once, in [`row_is_in_an_open_window`], which is what the
/// writers call.
#[inline]
#[must_use]
pub fn nanos_in_any_open_window(ist_nanos: i64, muhurat_active: bool) -> bool {
    nanos_in_session_window(ist_nanos) || (muhurat_active && nanos_in_muhurat_window(ist_nanos))
}

/// The window predicate a WRITER should call: the regular session, widened to
/// the Muhurat evening session on a Muhurat day.
///
/// Reads the boot-installed flag ([`crate::muhurat::current`]) so a future
/// fourth writer cannot silently be Muhurat-blind by calling the narrow form.
/// That read is one `OnceLock` load — O(1), no allocation, safe on the hot
/// path; the DHAT gates on the tick seam and the depth append cover it.
///
/// Off a Muhurat day the flag is `false` and this is exactly
/// [`nanos_in_session_window`].
///
/// B1 review (2026-11-13): the Muhurat flag is the one of the ROW's own IST
/// date ([`row_day_had_muhurat`]), not the process's. A Muhurat evening row
/// replayed by a later process (the next boot's WAL refold or catch-up) read
/// the replaying process's flag (false) and was refused although the writer
/// had accepted it on its own day. Live on a Muhurat day both answers agree.
#[inline]
#[must_use]
pub fn row_is_in_an_open_window(ist_nanos: i64) -> bool {
    open_on_row_day_prod::<0>(ist_nanos)
}

/// Whether the candle opening at `bucket_start_ist_nanos` and `bucket_secs`
/// long holds the first second of that date's Muhurat session (2026-12-24).
///
/// The candle grid is anchored at 09:15, so an evening session opens INSIDE a
/// longer candle: 18:00 falls in the 10-minute candle of 17:55, the 30-minute
/// one of 17:45 and the 60-minute one of 17:15. Their starts are in no open
/// window, so [`row_is_in_an_open_window`] alone refuses them although every
/// trade in them is a session trade.
///
/// The session start is the one published for the ROW's own date, or 18:00 on
/// a Muhurat date with no published times. O(1), no allocation; the candle
/// writer asks only for a row the window refused.
#[must_use]
pub fn bucket_holds_muhurat_open(bucket_start_ist_nanos: i64, bucket_secs: u32) -> bool {
    let published = row_date_ist(bucket_start_ist_nanos)
        .and_then(crate::market_hours::installed_muhurat_session_secs)
        .map(|(start, _)| start);
    let session_start = match published {
        Some(start) => start,
        None if row_day_had_muhurat(bucket_start_ist_nanos) => {
            MUHURAT_PERSIST_START_SECS_OF_DAY_IST
        }
        None => return false,
    };
    bucket_holds_second_of_day(bucket_start_ist_nanos, bucket_secs, session_start)
}

/// Whether `[bucket start, bucket start + bucket_secs)` holds the instant
/// `second_of_day` of its own IST day. Pure, O(1).
fn bucket_holds_second_of_day(
    bucket_start_ist_nanos: i64,
    bucket_secs: u32,
    second_of_day: u32,
) -> bool {
    secs_of_day(bucket_start_ist_nanos).is_some_and(|start| {
        let second = i64::from(second_of_day);
        start <= second && second < start + i64::from(bucket_secs)
    })
}

/// Days from 0001-01-01 (day 1 of the common era) to 1970-01-01.
const UNIX_EPOCH_DAYS_FROM_CE: i32 = 719_163;

/// The IST calendar date of an IST epoch-nanosecond stamp (the stamp counts
/// IST wall time from the epoch, so its whole days ARE the IST date). `None`
/// for a negative stamp. O(1), no allocation.
fn row_date_ist(ist_nanos: i64) -> Option<chrono::NaiveDate> {
    if ist_nanos < 0 {
        return None;
    }
    let days = (ist_nanos / NANOS_PER_SECOND) / i64::from(SECONDS_PER_DAY);
    let days = i32::try_from(days)
        .ok()?
        .checked_add(UNIX_EPOCH_DAYS_FROM_CE)?;
    chrono::NaiveDate::from_num_days_from_ce_opt(days)
}

/// Whether the IST date of the row stamped `ist_nanos` had a Muhurat session:
/// the installed trading calendar's answer for THAT date, else (no calendar
/// installed, or a negative stamp) the process flag ([`crate::muhurat::current`]),
/// the old behaviour (B1 review, 2026-11-13). O(1): a date conversion and one
/// hash probe, no allocation; the window functions below call it only for a
/// row outside the regular session, so a session tick never pays it.
#[must_use]
pub fn row_day_had_muhurat(ist_nanos: i64) -> bool {
    row_date_ist(ist_nanos)
        .and_then(crate::market_hours::installed_calendar_says_muhurat)
        .unwrap_or_else(crate::muhurat::current)
}

/// Hot-path persistence window check for regular hours `[09:00, 15:45 + GRACE_SECS)`
/// with a cold out-of-line Muhurat fallback (Wave-33 perf fix).
///
/// Keeping the regular-hours check as a const-folded unsigned range test
/// `(s as u32).wrapping_sub(START) < span` and outlining the calendar/Muhurat
/// probe into [`open_on_row_day_muhurat_cold`] lets ThinLTO inline [`verdict`]
/// into `tick_persistence.rs` with zero callee-saved spills and full CSE of
/// `ts_ist_nanos / 1_000_000_000`.
#[inline]
fn open_on_row_day_prod<const GRACE_SECS: u32>(ist_nanos: i64) -> bool {
    if ist_nanos < 0 {
        return false;
    }
    const START: u32 = TICK_PERSIST_START_SECS_OF_DAY_IST;
    let span = (TICK_PERSIST_END_SECS_OF_DAY_IST - START) + GRACE_SECS;
    // APPROVED: ist_nanos >= 0 checked above and rem_euclid(SECONDS_PER_DAY) is in 0..86_400, fitting u32
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let s = ((ist_nanos / NANOS_PER_SECOND).rem_euclid(i64::from(SECONDS_PER_DAY))) as u32;
    if s.wrapping_sub(START) < span {
        return true;
    }
    open_on_row_day_muhurat_cold(ist_nanos, GRACE_SECS)
}

/// Cold out-of-line Muhurat window check reached ONLY when a non-negative
/// timestamp falls outside the regular `[09:00, 15:45 + grace_secs)` window.
///
/// Checks `SESSION_CALENDAR.get()` FIRST before computing [`row_date_ist`] so
/// zero date arithmetic runs when no calendar is installed (or on calendars
/// without Muhurat dates). O(1), zero allocation.
#[cold]
#[inline(never)]
fn open_on_row_day_muhurat_cold(ist_nanos: i64, grace_secs: u32) -> bool {
    let cal = crate::market_hours::installed_session_calendar();
    open_on_row_day_muhurat_with_calendar(
        ist_nanos,
        grace_secs,
        cal,
        cal.is_none() && crate::muhurat::current(),
    )
}

/// Pure Muhurat window evaluation for an out-of-regular-hours timestamp against
/// an explicit optional calendar and process-flag fallback:
///
/// 1. When `calendar` is `None`: checks `fallback_muhurat_active` and the
///    legacy `[18:00, 19:30 + grace)` window (zero `NaiveDate` computation).
/// 2. When `calendar` has zero Muhurat dates: returns `false` immediately.
/// 3. Checks the row's own IST date's configured Muhurat window `[start, end + grace)`,
///    or falls back to `[18:00, 19:30 + grace)` ONLY when the date is listed as
///    a Muhurat day without published times.
/// 4. Midnight-wrap arrival-grace spillover (Wave-33): when `grace_secs > 0`
///    and `s < grace`, checks the previous calendar day's configured Muhurat
///    window for a spillover tail `[0, (prev_end + grace) - 86_400)`.
///
/// Pure, O(1), zero allocation.
fn open_on_row_day_muhurat_with_calendar(
    ist_nanos: i64,
    grace_secs: u32,
    calendar: Option<&crate::trading_calendar::TradingCalendar>,
    fallback_muhurat_active: bool,
) -> bool {
    let grace = i64::from(grace_secs);
    let Some(cal) = calendar else {
        if !fallback_muhurat_active {
            return false;
        }
        let Some(s) = secs_of_day(ist_nanos) else {
            return false;
        };
        return s >= i64::from(MUHURAT_PERSIST_START_SECS_OF_DAY_IST)
            && s < i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST) + grace;
    };
    if cal.muhurat_count() == 0 {
        return false;
    }
    let Some(date) = row_date_ist(ist_nanos) else {
        return false;
    };
    let s = (ist_nanos / NANOS_PER_SECOND).rem_euclid(i64::from(SECONDS_PER_DAY));
    if let Some((start, end)) = cal.muhurat_session_secs(date) {
        if s >= i64::from(start) && s < i64::from(end) + grace {
            return true;
        }
    } else if cal.is_muhurat_trading_day(date)
        && s >= i64::from(MUHURAT_PERSIST_START_SECS_OF_DAY_IST)
        && s < i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST) + grace
    {
        return true;
    }
    if grace_secs > 0
        && s < grace
        && let Some((_, prev_end)) = date
            .pred_opt()
            .and_then(|prev| cal.muhurat_session_secs(prev))
    {
        let day_secs = i64::from(SECONDS_PER_DAY);
        let prev_end_with_grace = i64::from(prev_end) + grace;
        return prev_end_with_grace > day_secs && s < prev_end_with_grace - day_secs;
    }
    false
}

/// True when an ARRIVAL-clocked stamp falls inside an open window, allowing a
/// bounded [`ARRIVAL_GRACE_TAIL_SECS`] tail past the window's end.
///
/// # Why a second predicate rather than widening the first
///
/// The two are asking different questions and must keep different answers.
///
/// [`nanos_in_any_open_window`] asks *"did this EVENT happen inside the
/// session?"* — the operator's 2026-09-05 rule, and it is exactly right for a
/// tick carrying a real exchange timestamp. Widening it would admit trades the
/// exchange itself stamped after the close.
///
/// This one asks *"did this row REACH US near enough to the session that the
/// thing it describes was inside it?"* — the only question available for a row
/// whose single clock is the receipt. `market_depth` is that row: its
/// designated `ts` IS the arrival instant, because the depth protocol carries
/// no exchange timestamp field at all.
///
/// Without this, a depth snapshot of the 15:39 book that the vendor delivered
/// at 15:40:05 was refused — silently and permanently, because the depth writer
/// returns `Ok(())` on a window refusal (deliberately, so a refused pre-open
/// frame is not re-offered forever) and therefore never marks the frame
/// unapplied. At this repository's measured p99 delivery lag of 46.37 s that
/// discards the tail of every session for the slowest 1% of depth frames; at
/// the measured max of 198.69 s, the last ~3.3 minutes.
///
/// # What it still refuses, which is the half that matters
///
/// The START is NOT graced. A frame arriving at 08:58 is genuinely pre-open —
/// delivery lag makes a row LATE, never EARLY, so a grace at the front would
/// only admit pre-open noise.
///
/// An evening restart at 18:00 is 2h20m past the graced end and is refused
/// exactly as before. The const-asserts in `constants.rs` pin that the tail can
/// never reach the Muhurat window's 18:00 start.
///
/// # Complexity
///
/// O(1) time, O(1) space — one division, two comparisons per window, no
/// allocation. Same envelope as [`nanos_in_any_open_window`]; safe on the hot
/// path and covered by the depth append DHAT gate.
#[must_use]
pub fn nanos_in_any_open_window_with_arrival_grace(ist_nanos: i64, muhurat_active: bool) -> bool {
    let Some(s) = secs_of_day(ist_nanos) else {
        return false;
    };
    let grace = i64::from(ARRIVAL_GRACE_TAIL_SECS);
    let in_regular = s >= i64::from(TICK_PERSIST_START_SECS_OF_DAY_IST)
        && s < i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST) + grace;
    let in_muhurat = muhurat_active
        && s >= i64::from(MUHURAT_PERSIST_START_SECS_OF_DAY_IST)
        && s < i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST) + grace;
    in_regular || in_muhurat
}

/// The window predicate an ARRIVAL-CLOCKED writer should call — the graced form
/// of [`row_is_in_an_open_window`], consulting the row day's configured
/// Muhurat session window (with [`ARRIVAL_GRACE_TAIL_SECS`] tail) before
/// falling back to the historical `[18:00, 19:30 + grace)` Muhurat window.
///
/// `market_depth` is the caller today. A future writer whose only timestamp is
/// a receipt should call THIS one; a writer with a real exchange stamp must
/// keep calling [`row_is_in_an_open_window`], because grace on an event clock
/// admits genuinely out-of-session events.
#[inline]
#[must_use]
pub fn arrival_row_is_in_an_open_window(ist_nanos: i64) -> bool {
    open_on_row_day_prod::<ARRIVAL_GRACE_TAIL_SECS>(ist_nanos)
}

/// The window verdict for a row carrying a designated timestamp and an
/// OPTIONAL receipt timestamp, both IST epoch nanoseconds.
///
/// # The `None` receipt decision, stated rather than buried
///
/// `received_at` is `None` for rows replayed from pre-TVW3 WAL records, which
/// carry no receipt clock at all. A NULL is not evidence that the row is out of
/// window — it is evidence that we cannot tell.
///
/// This returns [`WindowVerdict::InWindow`] for that case (given an in-window
/// `ts`), i.e. it does NOT refuse. Refusing would discard real ticks from older
/// segments to enforce a rule about a value that does not exist, which trades
/// certain data loss for a hypothetical. The rows are still distinguishable
/// afterwards — `received_at` is NULL in the table — so the operator can tighten
/// this to a refusal later without losing the ability to find them.
///
/// B1 review (2026-11-13) + Wave-32 RT1-03: each stamp is judged with the
/// configured Muhurat session window (or fallback flag) of its own IST date,
/// so a replay on a later day keeps a Muhurat tick in `ticks` instead of
/// moving it to `feed_aux_packets`.
#[inline]
#[must_use]
pub fn verdict(ts_ist_nanos: i64, received_at_ist_nanos: Option<i64>) -> WindowVerdict {
    if !open_on_row_day_prod::<0>(ts_ist_nanos) {
        return WindowVerdict::TsOutOfWindow;
    }
    match received_at_ist_nanos {
        Some(r) if !open_on_row_day_prod::<0>(r) => WindowVerdict::ReceivedAtOutOfWindow,
        _ => WindowVerdict::InWindow,
    }
}

/// The pure form of [`verdict`] — the Muhurat flag as a parameter, no global.
///
/// Every test in this module uses THIS one. The `OnceLock` behind
/// [`crate::muhurat::current`] is set once per process, so a test that read it
/// would be at the mercy of whichever other test in the same binary installed
/// it first — an order-dependent window decision, which is worse than no test.
#[must_use]
pub fn verdict_in(
    ts_ist_nanos: i64,
    received_at_ist_nanos: Option<i64>,
    muhurat_active: bool,
) -> WindowVerdict {
    if !nanos_in_any_open_window(ts_ist_nanos, muhurat_active) {
        return WindowVerdict::TsOutOfWindow;
    }
    match received_at_ist_nanos {
        Some(r) if !nanos_in_any_open_window(r, muhurat_active) => {
            WindowVerdict::ReceivedAtOutOfWindow
        }
        _ => WindowVerdict::InWindow,
    }
}

/// IST seconds-of-day cutoff (`08:00:00 IST`) separating post-midnight tail
/// operations belonging to the previous trading day (`[00:00, 08:00)`) from
/// the new trading day (`[08:00, 24:00)`).
const SESSION_ROLLOVER_CUTOFF_SECS_IST: u32 = 8 * 3_600;

/// Returns `true` when `date` falls inside US Daylight Saving Time — 2nd Sunday
/// of March (inclusive) through 1st Sunday of November (exclusive) — during
/// which MCX closes at `23:30 IST` instead of `23:55 IST`.
///
/// Pure O(1) calendar arithmetic, zero allocation, infallible for all dates.
#[inline]
#[must_use]
pub fn is_mcx_us_dst_summer(date: chrono::NaiveDate) -> bool {
    use chrono::Datelike;
    match date.month() {
        4..=10 => true,
        3 => {
            let day = date.day();
            let weekday_from_sun = date.weekday().num_days_from_sunday();
            let first_of_month_weekday = (weekday_from_sun + 36 - day) % 7;
            let second_sunday = 8 + (7 - first_of_month_weekday) % 7;
            day >= second_sunday
        }
        11 => {
            let day = date.day();
            let weekday_from_sun = date.weekday().num_days_from_sunday();
            let first_of_month_weekday = (weekday_from_sun + 36 - day) % 7;
            let first_sunday = 1 + (7 - first_of_month_weekday) % 7;
            day < first_sunday
        }
        _ => false,
    }
}

/// MCX Choice B session close in IST seconds of day (exclusive):
/// `23:30 IST` (`84_600`) in US DST summer, `23:55 IST` (`86_100`) in winter.
/// O(1), zero allocation.
#[inline]
#[must_use]
pub fn mcx_close_secs_of_day_ist(date: chrono::NaiveDate) -> u32 {
    if is_mcx_us_dst_summer(date) {
        MCX_CLOSE_SUMMER_SECS_OF_DAY_IST
    } else {
        MCX_CLOSE_WINTER_SECS_OF_DAY_IST
    }
}

/// Packed `(ist_day: u32, mcx_close_secs: u32)` cache (`(day << 32) | close`).
/// `0` denotes an empty cache; every valid MCX close (`84_600` or `86_100`) is
/// strictly non-zero, so `ist_day == 0` caches unambiguously without an offset.
static MCX_CLOSE_DAY_CACHE: AtomicU64 = AtomicU64::new(0);

/// Hot-path cached MCX Choice B session close in IST seconds of day (exclusive)
/// for `ist_day` (`ist_epoch_secs / 86_400`): `23:30 IST` (`84_600`) in US DST
/// summer, `23:55 IST` (`86_100`) in winter.
///
/// O(1): one relaxed `AtomicU64` load and compare on cache hit, eliminating
/// per-tick `DateTime::from_timestamp` and Gregorian DST computation.
#[inline]
#[must_use]
pub fn mcx_close_secs_for_ist_day(ist_day: u32) -> u32 {
    let packed = MCX_CLOSE_DAY_CACHE.load(Ordering::Relaxed);
    let close = u32::try_from(packed & u64::from(u32::MAX)).unwrap_or(0);
    if close != 0 && (packed >> 32) == u64::from(ist_day) {
        return close;
    }
    mcx_close_secs_for_ist_day_cold(ist_day)
}

#[cold]
#[inline(never)]
fn mcx_close_secs_for_ist_day_cold(ist_day: u32) -> u32 {
    let close = i32::try_from(ist_day)
        .ok()
        .and_then(|d| d.checked_add(UNIX_EPOCH_DAYS_FROM_CE))
        .and_then(chrono::NaiveDate::from_num_days_from_ce_opt)
        .map_or(MCX_CLOSE_WINTER_SECS_OF_DAY_IST, mcx_close_secs_of_day_ist);
    MCX_CLOSE_DAY_CACHE.store(
        (u64::from(ist_day) << 32) + u64::from(close),
        Ordering::Relaxed,
    );
    close
}

/// MCX Choice B persistence window end in IST seconds of day (exclusive):
/// `mcx_close_secs_of_day_ist(date) + MCX_ARRIVAL_GRACE_SECS`
/// (`23:34 IST` summer / `23:59 IST` winter, strictly `< 86_400`).
/// O(1), zero allocation.
#[inline]
#[must_use]
pub fn mcx_persist_end_secs_of_day_ist(date: chrono::NaiveDate) -> u32 {
    mcx_close_secs_of_day_ist(date) + MCX_ARRIVAL_GRACE_SECS
}

/// Segment-aware persistence window end in IST seconds of day (exclusive):
/// `EXCHANGE_SEGMENT_MCX_COMM` uses [`mcx_persist_end_secs_of_day_ist`]; all
/// NSE/BSE segments keep [`TICK_PERSIST_END_SECS_OF_DAY_IST`] (`15:45 IST`).
/// O(1), zero allocation.
#[inline]
#[must_use]
pub fn segment_persist_end_secs_of_day_ist(segment: u8, date: chrono::NaiveDate) -> u32 {
    if segment == EXCHANGE_SEGMENT_MCX_COMM {
        mcx_persist_end_secs_of_day_ist(date)
    } else {
        TICK_PERSIST_END_SECS_OF_DAY_IST
    }
}

/// Segment-aware session window predicate for IST epoch-nanosecond `ist_nanos`.
///
/// Non-MCX segments delegate verbatim to [`nanos_in_session_window`].
/// `EXCHANGE_SEGMENT_MCX_COMM` checks `[MCX_OPEN_SECS_OF_DAY_IST, mcx_persist_end_secs_of_day_ist(date))`.
/// O(1), zero allocation.
#[inline]
#[must_use]
pub fn nanos_in_session_window_for_segment(ist_nanos: i64, segment: u8) -> bool {
    if segment != EXCHANGE_SEGMENT_MCX_COMM {
        return nanos_in_session_window(ist_nanos);
    }
    let Ok(ist_nanos_u64) = u64::try_from(ist_nanos) else {
        return false;
    };
    let day_secs = u64::from(SECONDS_PER_DAY);
    let total_secs = ist_nanos_u64 / NANOS_PER_SECOND_U64;
    // APPROVED: for any non-negative i64 nanos, (nanos / 1e9) / 86_400 <= 106_751 << u32::MAX.
    #[allow(clippy::cast_possible_truncation)]
    let ist_day = (total_secs / day_secs) as u32;
    let secs_of_day = total_secs % day_secs;
    let persist_end =
        u64::from(mcx_close_secs_for_ist_day(ist_day)) + u64::from(MCX_ARRIVAL_GRACE_SECS);
    // APPROVED: explicit comparison avoids `.contains()` O(1) scanner false positive.
    #[allow(clippy::manual_range_contains)]
    let in_window = secs_of_day >= u64::from(MCX_OPEN_SECS_OF_DAY_IST) && secs_of_day < persist_end;
    in_window
}

/// Segment-aware persistence window verdict for a row with IST epoch-nanosecond
/// `ts_ist_nanos` and `received_at_ist_nanos`.
///
/// - Non-MCX segments delegate to [`verdict`] (`verdict(ts_ist_nanos, Some(received_at_ist_nanos))`).
/// - `EXCHANGE_SEGMENT_MCX_COMM` refuses (`TsOutOfWindow`) ONLY if `ts_ist_nanos`
///   falls outside `[09:00, mcx_persist_end)` on its IST date. An in-window `ts`
///   is never refused due to late receipt; receipts inside
///   `[09:00, mcx_persist_end + ARRIVAL_GRACE_TAIL_SECS)` on the same IST date
///   — or, when winter `rx_end` exceeds `SECONDS_PER_DAY` (`86_580 > 86_400`),
///   inside `[00:00:00, rx_end - SECONDS_PER_DAY)` on `D+1` (matching Muhurat
///   midnight spillover) — return [`WindowVerdict::InWindow`]; all other
///   receipts return [`WindowVerdict::ReceivedAtOutOfWindow`].
///
/// O(1), zero allocation.
#[inline]
#[must_use]
// APPROVED: explicit comparisons avoid `.contains()` O(1) scanner false positive.
#[allow(clippy::manual_range_contains)]
pub fn check_persist_window_for_segment(
    ts_ist_nanos: i64,
    received_at_ist_nanos: i64,
    segment: u8,
) -> WindowVerdict {
    if segment != EXCHANGE_SEGMENT_MCX_COMM {
        return verdict(ts_ist_nanos, Some(received_at_ist_nanos));
    }
    let Ok(ts_nanos_u64) = u64::try_from(ts_ist_nanos) else {
        return WindowVerdict::TsOutOfWindow;
    };
    let day_secs = u64::from(SECONDS_PER_DAY);
    let ts_total_secs = ts_nanos_u64 / NANOS_PER_SECOND_U64;
    // APPROVED: for any non-negative i64 nanos, (nanos / 1e9) / 86_400 <= 106_751 << u32::MAX.
    #[allow(clippy::cast_possible_truncation)]
    let ts_day = (ts_total_secs / day_secs) as u32;
    let ts_secs = ts_total_secs % day_secs;
    let persist_end =
        u64::from(mcx_close_secs_for_ist_day(ts_day)) + u64::from(MCX_ARRIVAL_GRACE_SECS);
    if ts_secs < u64::from(MCX_OPEN_SECS_OF_DAY_IST) || ts_secs >= persist_end {
        return WindowVerdict::TsOutOfWindow;
    }
    let Ok(rx_nanos_u64) = u64::try_from(received_at_ist_nanos) else {
        return WindowVerdict::ReceivedAtOutOfWindow;
    };
    let rx_total_secs = rx_nanos_u64 / NANOS_PER_SECOND_U64;
    // APPROVED: for any non-negative i64 nanos, (nanos / 1e9) / 86_400 <= 106_751 << u32::MAX.
    #[allow(clippy::cast_possible_truncation)]
    let rx_day = (rx_total_secs / day_secs) as u32;
    let rx_secs = rx_total_secs % day_secs;
    let rx_end = persist_end + u64::from(ARRIVAL_GRACE_TAIL_SECS);
    if rx_day == ts_day {
        if rx_secs < u64::from(MCX_OPEN_SECS_OF_DAY_IST) || rx_secs >= rx_end {
            return WindowVerdict::ReceivedAtOutOfWindow;
        }
        return WindowVerdict::InWindow;
    }
    if ts_day.checked_add(1) == Some(rx_day) && rx_secs < rx_end.saturating_sub(day_secs) {
        return WindowVerdict::InWindow;
    }
    WindowVerdict::ReceivedAtOutOfWindow
}

/// Resolves the logical trading/archive session day for `(ist_date, ist_secs_of_day)`.
///
/// Times before `08:00 IST` (`< 28_800`, including the Choice B `00:35 IST`
/// post-MCX archive/stop tail) belong to the previous calendar day (`pred_opt`);
/// times at or after `08:00 IST` belong to `ist_date`. O(1), zero allocation.
#[inline]
#[must_use]
pub fn archive_session_day(ist_date: chrono::NaiveDate, ist_secs_of_day: u32) -> chrono::NaiveDate {
    if ist_secs_of_day < SESSION_ROLLOVER_CUTOFF_SECS_IST {
        ist_date.pred_opt().unwrap_or(ist_date)
    } else {
        ist_date
    }
}

/// Converts an IST seconds-of-day reading into session-extended seconds since
/// the logical trading day's midnight: times before `08:00 IST` add
/// `SECONDS_PER_DAY` (`86_400`), so `00:35 IST` maps to `88_500`
/// (`SCHEDULED_DAILY_STOP_SESSION_SECS_IST`). O(1), zero allocation.
#[inline]
#[must_use]
pub fn session_secs_since_trading_day_midnight(ist_secs_of_day: u32) -> u32 {
    if ist_secs_of_day < SESSION_ROLLOVER_CUTOFF_SECS_IST {
        ist_secs_of_day.saturating_add(SECONDS_PER_DAY)
    } else {
        ist_secs_of_day
    }
}

/// Choice B archive/scheduler rollover cutoff: `07:30:00 IST` (`27_000` s).
pub const ARCHIVE_ROLLOVER_SECS_IST: u32 = 7 * 3_600 + 30 * 60;

/// Resolves the logical session day using the `07:30:00 IST` rollover cutoff.
/// Times in `00:00:00..07:29:59 IST` belong to `ist_date - 1 day`;
/// times `>= 07:30:00 IST` belong to `ist_date`. O(1).
#[inline]
#[must_use]
pub fn archive_session_day_0730(
    ist_date: chrono::NaiveDate,
    ist_secs_of_day: u32,
) -> chrono::NaiveDate {
    if ist_secs_of_day < ARCHIVE_ROLLOVER_SECS_IST {
        ist_date.pred_opt().unwrap_or(ist_date)
    } else {
        ist_date
    }
}

/// Session-extended seconds since trading-day midnight using the `07:30:00 IST` cutoff.
/// Times in `00:00:00..07:29:59 IST` add `SECONDS_PER_DAY` (`86_400`);
/// times `>= 07:30:00 IST` return `ist_secs_of_day` unchanged. O(1).
#[inline]
#[must_use]
pub fn session_secs_since_midnight_0730(ist_secs_of_day: u32) -> u32 {
    if ist_secs_of_day < ARCHIVE_ROLLOVER_SECS_IST {
        ist_secs_of_day.saturating_add(SECONDS_PER_DAY)
    } else {
        ist_secs_of_day
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression (2026-12-24): the refusal warning named a 15:39:59 end for
    /// weeks after the window moved to 15:45. The text comes from the window.
    #[test]
    fn test_persist_window_text_names_the_window_the_gate_applies() {
        let text = PersistWindowText.to_string();
        assert_eq!(text, "09:00:00 to 15:45:00 IST (end excluded)");
        let end = i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST) * NANOS_PER_SECOND;
        assert!(nanos_in_session_window(end - 1));
        assert!(!nanos_in_session_window(end));
    }

    /// Pure callback-injected window evaluator used by unit tests to isolate
    /// per-date Muhurat semantics without touching process-wide `OnceLock` state.
    fn open_on_row_day_with_grace(
        ist_nanos: i64,
        grace_secs: u32,
        muhurat_window_on: impl Fn(i64) -> Option<(u32, u32)>,
        muhurat_flag_on: impl Fn(i64) -> bool,
    ) -> bool {
        let Some(s) = secs_of_day(ist_nanos) else {
            return false;
        };
        let grace = i64::from(grace_secs);
        if s >= i64::from(TICK_PERSIST_START_SECS_OF_DAY_IST)
            && s < i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST) + grace
        {
            return true;
        }
        if let Some((start, end)) = muhurat_window_on(ist_nanos) {
            if s >= i64::from(start) && s < i64::from(end) + grace {
                return true;
            }
        } else if s >= i64::from(MUHURAT_PERSIST_START_SECS_OF_DAY_IST)
            && s < i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST) + grace
            && muhurat_flag_on(ist_nanos)
        {
            return true;
        }
        if grace_secs > 0 && s < grace {
            let day_secs = i64::from(SECONDS_PER_DAY);
            let day_nanos = day_secs * NANOS_PER_SECOND;
            if let Some(prev_nanos) = ist_nanos.checked_sub(day_nanos)
                && prev_nanos >= 0
                && let Some((_, prev_end)) = muhurat_window_on(prev_nanos)
            {
                let prev_end_with_grace = i64::from(prev_end) + grace;
                return prev_end_with_grace > day_secs && s < prev_end_with_grace - day_secs;
            }
        }
        false
    }

    /// [`verdict`] with per-date Muhurat callbacks injected for unit tests.
    fn verdict_by_row_day_with_window(
        ts_ist_nanos: i64,
        received_at_ist_nanos: Option<i64>,
        muhurat_window_on: impl Fn(i64) -> Option<(u32, u32)>,
        muhurat_flag_on: impl Fn(i64) -> bool,
    ) -> WindowVerdict {
        if !open_on_row_day_with_grace(ts_ist_nanos, 0, &muhurat_window_on, &muhurat_flag_on) {
            return WindowVerdict::TsOutOfWindow;
        }
        match received_at_ist_nanos {
            Some(r) if !open_on_row_day_with_grace(r, 0, &muhurat_window_on, &muhurat_flag_on) => {
                WindowVerdict::ReceivedAtOutOfWindow
            }
            _ => WindowVerdict::InWindow,
        }
    }

    /// Every test below asks the window question on a NON-Muhurat day, which
    /// is 364 days of the year and the only shape whose expectations are
    /// stable. Routed through the pure form on purpose: reading the boot
    /// `OnceLock` here would make each assertion depend on whether some other
    /// test in this binary installed the flag first, and an order-dependent
    /// window decision is worse than no test at all.
    fn verdict(ts_ist_nanos: i64, received_at_ist_nanos: Option<i64>) -> WindowVerdict {
        verdict_in(ts_ist_nanos, received_at_ist_nanos, false)
    }

    /// IST epoch nanos for a given seconds-of-day, on an arbitrary day.
    fn at(secs_of_day: i64) -> i64 {
        let day: i64 = 20_000;
        (day * i64::from(SECONDS_PER_DAY) + secs_of_day) * NANOS_PER_SECOND
    }

    #[test]
    fn nanos_in_session_window_opens_at_0900_exactly() {
        assert!(
            !nanos_in_session_window(at(9 * 3600 - 1)),
            "08:59:59 is out"
        );
        assert!(nanos_in_session_window(at(9 * 3600)), "09:00:00 is in");
    }

    #[test]
    fn nanos_in_session_window_last_accepted_instant_is_1544_59() {
        // Wave-19A (SEBI CAS 2.0, effective 2026-12-07): close moved 15:40 -> 15:45.
        assert!(
            nanos_in_session_window(at(15 * 3600 + 44 * 60)),
            "15:44:00 must be IN"
        );
        assert!(
            nanos_in_session_window(at(15 * 3600 + 44 * 60 + 59)),
            "15:44:59 must be IN -- the end is EXCLUSIVE at 15:45"
        );
        assert!(
            !nanos_in_session_window(at(15 * 3600 + 45 * 60)),
            "15:45:00 must be OUT"
        );
    }

    #[test]
    fn nanos_in_session_window_refuses_a_negative_stamp_rather_than_moduloing_it() {
        // -1 ns would modulo to a seconds-of-day of 0 or 86_399 depending on
        // sign rules; neither is a truth about the row. Refuse.
        assert!(!nanos_in_session_window(-1));
        assert!(!nanos_in_session_window(i64::MIN));
    }

    #[test]
    fn verdict_classifies_each_clock_independently() {
        let good = at(10 * 3600);
        let bad = at(16 * 3600);
        assert_eq!(verdict(good, Some(good)), WindowVerdict::InWindow);
        assert_eq!(verdict(bad, Some(good)), WindowVerdict::TsOutOfWindow);
        assert_eq!(
            verdict(good, Some(bad)),
            WindowVerdict::ReceivedAtOutOfWindow,
            "a late receipt is REPORTED distinctly -- it is counted, not refused"
        );
    }

    #[test]
    fn verdict_treats_a_null_receipt_as_unknown_not_as_a_refusal() {
        // The documented decision: NULL means "cannot tell", not "out".
        assert_eq!(verdict(at(10 * 3600), None), WindowVerdict::InWindow);
        // ...but a bad ts is still refused with no receipt to lean on.
        assert_eq!(verdict(at(2 * 3600), None), WindowVerdict::TsOutOfWindow);
    }

    /// The label strings are an OPERATOR-FACING contract: they are the
    /// `reason` dimension on `tv_ticks_out_of_window_refused_total`, so a
    /// rename silently splits one series into two and the old one goes flat
    /// rather than to zero -- which reads as "the problem stopped".
    #[test]
    fn reason_strings_are_stable_and_distinct() {
        assert_eq!(WindowVerdict::InWindow.reason(), "in_window");
        assert_eq!(WindowVerdict::TsOutOfWindow.reason(), "ts_out_of_window");
        assert_eq!(
            WindowVerdict::ReceivedAtOutOfWindow.reason(),
            "received_at_out_of_window"
        );
        let all = [
            WindowVerdict::InWindow.reason(),
            WindowVerdict::TsOutOfWindow.reason(),
            WindowVerdict::ReceivedAtOutOfWindow.reason(),
        ];
        for (i, a) in all.iter().enumerate() {
            for b in all.iter().skip(i + 1) {
                assert_ne!(a, b, "two verdicts must never share a metric label");
            }
        }
    }

    /// The never-running test that encoded the DEFECT.
    ///
    /// Until 2026-09-05 this function had NO `#[test]` attribute -- a stray
    /// duplicate `#[test]` sat above the previous test instead, so that one
    /// ran twice and this one never ran at all. It asserted
    /// `ReceivedAtOutOfWindow.is_refusal()`, which is exactly the behaviour an
    /// adversarial review then proved was destroying the close of every
    /// session. A test that does not run cannot be wrong out loud; it is just
    /// wrong quietly, and it took an outside reader to notice.
    #[test]
    fn only_the_designated_timestamp_refuses_a_row() {
        assert!(!WindowVerdict::InWindow.is_refusal());
        assert!(WindowVerdict::TsOutOfWindow.is_refusal());
        assert!(
            !WindowVerdict::ReceivedAtOutOfWindow.is_refusal(),
            "a late RECEIPT must never delete a real print -- the two clocks \
             differ by delivery lag, measured p99 46.37s on this very feed"
        );
        // ...but it must still be COUNTED, or the lateness is invisible.
        assert!(!WindowVerdict::InWindow.is_noteworthy());
        assert!(WindowVerdict::TsOutOfWindow.is_noteworthy());
        assert!(WindowVerdict::ReceivedAtOutOfWindow.is_noteworthy());
    }

    /// The closing-auction scenario, in the numbers this repository measured.
    ///
    /// Dhan lag on 2026-07-06: p50 1.38s, p95 14.93s, p99 46.37s, max
    /// 198.69s (`websocket-connection-scope-lock.md` §E). A 15:39:30 print
    /// delivered 35 seconds late lands at 15:40:05 -- past the window's
    /// exclusive end. It MUST still be written.
    ///
    /// ## ✅ The divergence this note recorded is now STRUCTURALLY IMPOSSIBLE (2026-09-18)
    ///
    /// From 2026-09-05 to 2026-09-18 this doc recorded a real, measured split:
    /// this gate judged on the EXCHANGE stamp while the fold judged on a
    /// clock that PREFERRED the receipt inside ±300 s, so exactly this tick
    /// landed in `ticks` and was absent from the 15:39 bar of every
    /// timeframe. The note closed by saying the fix was "choosing one clock
    /// for both", and that it was deliberately not taken here.
    ///
    /// The operator took it. Verbatim, 2026-09-18: *"now we need to use ts
    /// dude isntead of received at dude okay?"* and *"go ahead and implement
    /// the ts bucketing now dude."* — recorded in
    /// `websocket-connection-scope-lock.md` section "2026-09-18 (SECOND)".
    /// `tf_index::fold_clock_ist_secs` is now the IDENTITY on the exchange
    /// stamp and takes no receipt argument at all, so both sides of the table
    /// below read the same field:
    ///
    /// | | window | clock |
    /// |---|---|---|
    /// | this gate | `[09:00, 15:40)` | the EXCHANGE stamp, `row.ts_ist_nanos` |
    /// | the fold (`MultiTfAggregator::consume`) | `[09:00, 15:40)` — identical | `tf_index::fold_clock_ist_secs`, the exchange stamp verbatim |
    ///
    /// **So a 15:39:30 print delivered at 15:40:05 is now kept by this gate
    /// AND folded into the 15:39 bar.** The `[15:35:00, 15:40:00)` band this
    /// note used to measure no longer exists, in either direction: a receipt
    /// running ahead of a just-out-of-window stamp cannot fold either.
    ///
    /// ## What is UNCHANGED, and must not be read as fixed by the above
    ///
    /// The `out_of_session` refusal still exists and is still CANDLE-ONLY —
    /// it now fires on the exchange stamp rather than on a receipt-preferring
    /// clock. `hard_refusal` in `dhan_feed_stack` is `refused_price ||
    /// refused_timestamp` and nothing else, so such a tick still falls
    /// through to `append_tick_with_seq`, the ROW IS STILL WRITTEN, and it is
    /// still counted as
    /// `tv_aggregator_tick_refused_total{reason="out_of_session"}` and
    /// reported by the 30-second `AGGREGATOR-DROP-01` line. What changed is
    /// only WHICH ticks reach that arm: a genuinely out-of-window trade,
    /// never a punctually-stamped trade that arrived late.
    ///
    /// The two CROSS-DAY gates (`stale_trading_day` / `future_trading_day`)
    /// still read `received_at_nanos` and still must: their question is
    /// whether the vendor stamped a print for a different trading day than
    /// the one we are living in, which needs both clocks by construction.
    /// See `fold_clock_coupling_guard.rs`.
    #[test]
    fn a_late_delivered_closing_print_is_kept_not_discarded() {
        let event = at(15 * 3600 + 44 * 60 + 30); // 15:44:30, in window
        let arrival = at(15 * 3600 + 45 * 60 + 5); // 15:45:05, out of window
        let v = verdict(event, Some(arrival));
        assert_eq!(v, WindowVerdict::ReceivedAtOutOfWindow);
        assert!(
            !v.is_refusal(),
            "refusing this discards the closing auction whenever the vendor \
             is >30s late, which the measured p99 says happens every session"
        );
        assert!(
            v.is_noteworthy(),
            "and it must be counted so lateness shows"
        );
    }

    /// The pollution case the operator's rule actually exists to stop.
    #[test]
    fn an_out_of_session_event_is_still_refused_however_it_arrived() {
        // A restart at 18:00 replaying an 18:00 event: ts decides, and refuses.
        assert!(verdict(at(18 * 3600), Some(at(18 * 3600))).is_refusal());
        // Even if it somehow arrived inside the window, the EVENT is out.
        assert!(verdict(at(18 * 3600), Some(at(10 * 3600))).is_refusal());
    }

    #[test]
    fn nanos_in_session_window_uses_the_constants_that_name_the_window() {
        // Anti-drift: if someone edits either constant, this test says so
        // rather than the window silently moving under every writer.
        assert_eq!(TICK_PERSIST_START_SECS_OF_DAY_IST, 32_400, "09:00");
        assert_eq!(TICK_PERSIST_END_SECS_OF_DAY_IST, 56_700, "15:45 exclusive");
    }

    #[test]
    fn nanos_in_muhurat_window_is_1800_to_1930_exclusive() {
        assert!(
            !nanos_in_muhurat_window(at(18 * 3600 - 1)),
            "17:59:59 is out"
        );
        assert!(nanos_in_muhurat_window(at(18 * 3600)), "18:00:00 is in");
        assert!(
            nanos_in_muhurat_window(at(19 * 3600 + 30 * 60 - 1)),
            "19:29:59 is in"
        );
        assert!(
            !nanos_in_muhurat_window(at(19 * 3600 + 30 * 60)),
            "19:30:00 is OUT — the end is exclusive, exactly like the regular window"
        );
        assert!(
            !nanos_in_muhurat_window(-1),
            "a negative stamp is refused before any modulo can make it look plausible"
        );
    }

    #[test]
    fn nanos_in_any_open_window_never_sees_the_two_windows_overlap() {
        // The regular session ends 15:40 and Muhurat opens 18:00. If these ever
        // touched, a row inside both would be accepted for the wrong reason and
        // an operator reading `reason` would be told the wrong session.
        for s in [
            15 * 3600 + 39 * 60 + 59,
            15 * 3600 + 40 * 60,
            17 * 3600,
            18 * 3600,
        ] {
            let regular = nanos_in_session_window(at(s));
            let muhurat = nanos_in_muhurat_window(at(s));
            assert!(
                !(regular && muhurat),
                "seconds-of-day {s} sits in BOTH windows"
            );
        }
    }

    #[test]
    fn row_is_in_an_open_window_refuses_a_muhurat_evening_row_on_an_ordinary_day() {
        // THE regression this closes. Diwali evening, 18:30 IST: the box
        // connects (main.rs widens `should_connect_ws` for Muhurat), frames
        // arrive, and every one of them would be refused by a window that only
        // knows 09:00-15:39 -- a live connection persisting nothing, which is
        // the false-OK the charter forbids.
        let evening = at(18 * 3600 + 30 * 60);

        assert!(
            !nanos_in_any_open_window(evening, false),
            "on an ordinary day 18:30 is out of window and must stay out"
        );
        assert!(
            nanos_in_any_open_window(evening, true),
            "on a Muhurat day 18:30 must be ACCEPTED"
        );

        assert_eq!(
            verdict_in(evening, Some(evening), false),
            WindowVerdict::TsOutOfWindow
        );
        assert_eq!(
            verdict_in(evening, Some(evening), true),
            WindowVerdict::InWindow
        );
    }

    #[test]
    fn verdict_in_widens_with_the_muhurat_flag_and_never_narrows() {
        // A Muhurat day must not cost the regular session. The flag is a
        // widening only -- `nanos_in_any_open_window` is an OR whose first
        // term is the regular window, so this holds by construction; the test
        // exists so a future rewrite into a match on the flag cannot silently
        // trade one session for the other.
        for s in [
            9 * 3600,
            12 * 3600,
            15 * 3600 + 39 * 60 + 59,
            18 * 3600,
            19 * 3600,
        ] {
            let narrow = nanos_in_any_open_window(at(s), false);
            let wide = nanos_in_any_open_window(at(s), true);
            assert!(
                !narrow || wide,
                "seconds-of-day {s} was accepted on an ordinary day and REFUSED on a Muhurat day"
            );
        }
    }

    // -----------------------------------------------------------------------
    // ARRIVAL GRACE TAIL
    // -----------------------------------------------------------------------

    /// Shorthand: the graced predicate on an ordinary (non-Muhurat) day.
    fn arrival(secs_of_day: i64) -> bool {
        nanos_in_any_open_window_with_arrival_grace(at(secs_of_day), false)
    }

    #[test]
    fn arrival_grace_accepts_the_tail_and_stops_at_its_end() {
        let end = i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST);
        let grace = i64::from(ARRIVAL_GRACE_TAIL_SECS);

        // The instant the ungraced window closes -- the one this whole change
        // exists for. A depth snapshot of the 15:39 book delivered at 15:40:00.
        assert!(
            arrival(end),
            "15:40:00 exactly must be admitted for an arrival-clocked row: it \
             is the first instant the old gate refused, and the vendor's \
             measured p99 lag alone puts real 15:39 book state here"
        );
        // Past the measured worst-case Dhan lag of 198.69 s, still inside.
        assert!(
            arrival(end + 199),
            "the measured 198.69 s worst-case delivery lag must be inside the \
             grace, or the grace does not cover the case it was sized for"
        );
        // The last graced instant.
        assert!(
            arrival(end + grace - 1),
            "the final graced second must be in"
        );
        // And the first instant past it, which must close.
        assert!(
            !arrival(end + grace),
            "the grace END is EXCLUSIVE. An open-ended tail is not a grace, it \
             is the absence of a window"
        );
    }

    #[test]
    fn arrival_grace_never_admits_an_evening_restart() {
        // The junk class the window exists to exclude, and the reason the tail
        // is 240s rather than a comfortable round hour.
        for s in [
            16 * 3600,           // 16:00, an after-close deploy
            17 * 3600 + 30 * 60, // 17:30, the scheduled box stop
            18 * 3600,           // 18:00, a restart -- and the Muhurat start
            23 * 3600,           // 23:00, an overnight batch
        ] {
            assert!(
                !arrival(s),
                "seconds-of-day {s} is hours outside the session and must be \
                 refused even with the arrival grace"
            );
        }
    }

    #[test]
    fn arrival_grace_is_never_applied_to_the_window_start() {
        // Delivery lag makes a row LATE, never EARLY. A grace at the front
        // would admit pre-open noise while fixing nothing.
        let start = i64::from(TICK_PERSIST_START_SECS_OF_DAY_IST);
        assert!(
            !arrival(start - 1),
            "08:59:59 is pre-open and must stay out"
        );
        assert!(
            !arrival(start - i64::from(ARRIVAL_GRACE_TAIL_SECS)),
            "the grace must not be mirrored onto the window start"
        );
        assert!(
            arrival(start),
            "09:00:00 itself is in window, graced or not"
        );
    }

    #[test]
    fn arrival_grace_does_not_widen_the_event_clock_path() {
        // The load-bearing separation. `nanos_in_any_open_window` answers the
        // operator's 2026-09-05 rule about the EVENT clock and must be
        // completely unaffected: a trade the exchange stamped at 15:41 is still
        // out of session, however fast it reached us.
        let end = i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST);
        for offset in [0, 60, 199, i64::from(ARRIVAL_GRACE_TAIL_SECS) - 1] {
            assert!(
                !nanos_in_any_open_window(at(end + offset), false),
                "the ungraced predicate accepted {offset}s past the close -- \
                 the grace has leaked onto the event clock, which admits \
                 genuinely out-of-session trades"
            );
        }
    }

    #[test]
    fn arrival_grace_widens_the_muhurat_window_too_and_only_when_active() {
        let m_end = i64::from(MUHURAT_PERSIST_END_SECS_OF_DAY_IST);
        assert!(
            nanos_in_any_open_window_with_arrival_grace(at(m_end), true),
            "a Muhurat depth frame is arrival-clocked exactly like a regular \
             one, so the ceremonial session's close needs the same grace"
        );
        assert!(
            !nanos_in_any_open_window_with_arrival_grace(at(m_end), false),
            "the Muhurat tail must not open on an ordinary day"
        );
    }

    #[test]
    fn arrival_grace_still_refuses_a_negative_stamp() {
        // A pre-1970 clock or a corrupt widening. `secs_of_day` rejects it
        // before any arithmetic, and the grace must not reopen that door.
        assert!(!nanos_in_any_open_window_with_arrival_grace(-1, false));
        assert!(!nanos_in_any_open_window_with_arrival_grace(i64::MIN, true));
    }

    #[test]
    fn arrival_grace_is_a_strict_superset_of_the_ungraced_window() {
        // Every instant the event-clock predicate accepts, the arrival one must
        // accept too. A future rewrite that made the graced form a different
        // range rather than a widened one would silently start refusing
        // mid-session depth, which no counter would distinguish from a quiet
        // market.
        for s in (0..i64::from(SECONDS_PER_DAY)).step_by(37) {
            for muhurat in [false, true] {
                if nanos_in_any_open_window(at(s), muhurat) {
                    assert!(
                        nanos_in_any_open_window_with_arrival_grace(at(s), muhurat),
                        "seconds-of-day {s} (muhurat={muhurat}) is accepted by \
                         the event-clock window and refused by the arrival one"
                    );
                }
            }
        }
    }

    #[test]
    fn nanos_in_any_open_window_with_arrival_grace_admits_only_the_tail_it_names() {
        // Named for the function so the pub-fn guard can see its test, and
        // written as the one-line contract: the graced window is the ungraced
        // one plus exactly ARRIVAL_GRACE_TAIL_SECS at the END, and nothing else
        // moves.
        let end = i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST);
        let grace = i64::from(ARRIVAL_GRACE_TAIL_SECS);
        for (sod, want) in [
            (i64::from(TICK_PERSIST_START_SECS_OF_DAY_IST) - 1, false),
            (i64::from(TICK_PERSIST_START_SECS_OF_DAY_IST), true),
            (end - 1, true),
            (end, true),
            (end + grace - 1, true),
            (end + grace, false),
        ] {
            assert_eq!(
                nanos_in_any_open_window_with_arrival_grace(at(sod), false),
                want,
                "seconds-of-day {sod}: the graced window is [09:00, 15:40+{grace})"
            );
        }
    }

    #[test]
    fn arrival_row_is_in_an_open_window_agrees_with_the_pure_form() {
        // The wrapper's only job is to supply the boot Muhurat flag. Asserting
        // a fixed expectation here would make this test depend on whichever
        // other test in this binary installed the `OnceLock` first, so instead
        // it asserts the property that actually matters and is order-blind:
        // the wrapper must not narrow, widen or otherwise differ from the pure
        // form evaluated with the SAME flag. B1 review 2: that flag is now the
        // row day's (`row_day_had_muhurat`), not the process's.
        for sod in [
            0_i64, 32_399, 32_400, 56_699, 56_700, 56_939, 56_940, 64_800, 86_399,
        ] {
            assert_eq!(
                arrival_row_is_in_an_open_window(at(sod)),
                nanos_in_any_open_window_with_arrival_grace(at(sod), row_day_had_muhurat(at(sod))),
                "seconds-of-day {sod}: the wrapper disagreed with the pure form \
                 it delegates to, so a writer calling it gets a different window \
                 than the one this module's tests pin"
            );
        }
    }

    /// B1 review (2026-11-13): each stamp is judged with its OWN date's
    /// Muhurat flag. Day 20,000 is a Muhurat day here, day 20,001 is not;
    /// an 18:30 row of each is judged by its own day whatever the other.
    #[test]
    fn test_verdict_by_row_day_reads_each_stamps_own_date() {
        let day_secs = i64::from(SECONDS_PER_DAY) * NANOS_PER_SECOND;
        let no_window = |_: i64| -> Option<(u32, u32)> { None };
        let muhurat_on = |n: i64| n / day_secs == 20_000;
        let evening = 18 * 3600 + 30 * 60;
        let muhurat_row = at(evening);
        let ordinary_row = at(evening) + day_secs;
        assert_eq!(
            verdict_by_row_day_with_window(muhurat_row, Some(muhurat_row), no_window, muhurat_on),
            WindowVerdict::InWindow
        );
        assert_eq!(
            verdict_by_row_day_with_window(ordinary_row, Some(ordinary_row), no_window, muhurat_on),
            WindowVerdict::TsOutOfWindow
        );
        // A Muhurat-day ts received the next evening: the receipt is judged
        // on its own (ordinary) date.
        assert_eq!(
            verdict_by_row_day_with_window(muhurat_row, Some(ordinary_row), no_window, muhurat_on),
            WindowVerdict::ReceivedAtOutOfWindow
        );
        // A session row never asks the calendar.
        let never_window = |_: i64| -> Option<(u32, u32)> { panic!("a session row must not ask") };
        let never_flag = |_: i64| -> bool { panic!("a session row must not ask") };
        assert_eq!(
            verdict_by_row_day_with_window(at(10 * 3600), None, never_window, never_flag),
            WindowVerdict::InWindow
        );
        assert!(open_on_row_day_with_grace(
            at(10 * 3600),
            0,
            never_window,
            never_flag
        ));
        // The arrival-graced form widens the same way.
        assert!(open_on_row_day_with_grace(
            muhurat_row,
            ARRIVAL_GRACE_TAIL_SECS,
            no_window,
            muhurat_on
        ));
        assert!(!open_on_row_day_with_grace(
            ordinary_row,
            ARRIVAL_GRACE_TAIL_SECS,
            no_window,
            muhurat_on
        ));
    }

    /// Wave-32 RT1-03: published per-date Muhurat session windows govern over
    /// the legacy `[18:00, 19:30)` fallback on event-clock, arrival-grace, and
    /// verdict paths; fallback fires ONLY when no published window exists and
    /// `row_day_had_muhurat` is `true`.
    #[test]
    fn test_configured_muhurat_window_overrides_fixed_evening_fallback() {
        let day_secs = i64::from(SECONDS_PER_DAY) * NANOS_PER_SECOND;
        let grace = i64::from(ARRIVAL_GRACE_TAIL_SECS);
        // Day 20,000 has published Muhurat [17:00, 18:15);
        // Day 20,001 has published late Muhurat [19:30, 20:30);
        // Day 20,002 is a Muhurat date with unpublished times (None -> fallback);
        // Day 20,003 is an ordinary non-Muhurat date.
        let window_on = |n: i64| -> Option<(u32, u32)> {
            match n / day_secs {
                20_000 => Some((17 * 3600, 18 * 3600 + 15 * 60)),
                20_001 => Some((19 * 3600 + 30 * 60, 20 * 3600 + 30 * 60)),
                _ => None,
            }
        };
        let flag_on = |n: i64| matches!(n / day_secs, 20_000..=20_002);
        let on_day = |offset_days: i64, sod: i64| at(sod) + offset_days * day_secs;

        // 1. Day 20,000 published [17:00, 18:15) — event clock (grace = 0):
        assert!(!open_on_row_day_with_grace(
            on_day(0, 17 * 3600 - 1),
            0,
            window_on,
            flag_on
        ));
        assert!(open_on_row_day_with_grace(
            on_day(0, 17 * 3600),
            0,
            window_on,
            flag_on
        ));
        assert!(open_on_row_day_with_grace(
            on_day(0, 18 * 3600 + 15 * 60 - 1),
            0,
            window_on,
            flag_on
        ));
        assert!(!open_on_row_day_with_grace(
            on_day(0, 18 * 3600 + 15 * 60),
            0,
            window_on,
            flag_on
        ));
        // 18:30 is inside legacy [18:00, 19:30), but MUST be refused when
        // published times are [17:00, 18:15).
        assert!(!open_on_row_day_with_grace(
            on_day(0, 18 * 3600 + 30 * 60),
            0,
            window_on,
            flag_on
        ));

        // 2. Day 20,000 published [17:00, 18:15) — arrival grace:
        //    Start is NOT graced; end IS graced by ARRIVAL_GRACE_TAIL_SECS.
        let end_0 = 18 * 3600 + 15 * 60;
        assert!(!open_on_row_day_with_grace(
            on_day(0, 17 * 3600 - 1),
            ARRIVAL_GRACE_TAIL_SECS,
            window_on,
            flag_on
        ));
        assert!(open_on_row_day_with_grace(
            on_day(0, end_0),
            ARRIVAL_GRACE_TAIL_SECS,
            window_on,
            flag_on
        ));
        assert!(open_on_row_day_with_grace(
            on_day(0, end_0 + grace - 1),
            ARRIVAL_GRACE_TAIL_SECS,
            window_on,
            flag_on
        ));
        assert!(!open_on_row_day_with_grace(
            on_day(0, end_0 + grace),
            ARRIVAL_GRACE_TAIL_SECS,
            window_on,
            flag_on
        ));
        assert!(!open_on_row_day_with_grace(
            on_day(0, 18 * 3600 + 30 * 60),
            ARRIVAL_GRACE_TAIL_SECS,
            window_on,
            flag_on
        ));

        // 3. Verdict on published [17:00, 18:15):
        assert_eq!(
            verdict_by_row_day_with_window(
                on_day(0, 17 * 3600 + 30 * 60),
                Some(on_day(0, 17 * 3600 + 31 * 60)),
                window_on,
                flag_on
            ),
            WindowVerdict::InWindow
        );
        assert_eq!(
            verdict_by_row_day_with_window(
                on_day(0, 17 * 3600 + 30 * 60),
                Some(on_day(0, 18 * 3600 + 16 * 60)),
                window_on,
                flag_on
            ),
            WindowVerdict::ReceivedAtOutOfWindow
        );
        assert_eq!(
            verdict_by_row_day_with_window(
                on_day(0, 18 * 3600 + 30 * 60),
                Some(on_day(0, 18 * 3600 + 30 * 60)),
                window_on,
                flag_on
            ),
            WindowVerdict::TsOutOfWindow
        );

        // 4. Day 20,001 published late [19:30, 20:30) — accepted even though
        //    outside legacy [18:00, 19:30), while 18:30 is refused.
        assert!(open_on_row_day_with_grace(
            on_day(1, 20 * 3600),
            0,
            window_on,
            flag_on
        ));
        assert!(open_on_row_day_with_grace(
            on_day(1, 20 * 3600 + 30 * 60 + grace - 1),
            ARRIVAL_GRACE_TAIL_SECS,
            window_on,
            flag_on
        ));
        assert!(!open_on_row_day_with_grace(
            on_day(1, 18 * 3600 + 30 * 60),
            0,
            window_on,
            flag_on
        ));

        // 5. Day 20,002 unpublished times (window_on == None, flag_on == true)
        //    -> falls back to legacy [18:00, 19:30) (+ grace on arrival path).
        assert!(open_on_row_day_with_grace(
            on_day(2, 18 * 3600 + 30 * 60),
            0,
            window_on,
            flag_on
        ));
        assert!(!open_on_row_day_with_grace(
            on_day(2, 19 * 3600 + 30 * 60),
            0,
            window_on,
            flag_on
        ));
        assert!(open_on_row_day_with_grace(
            on_day(2, 19 * 3600 + 30 * 60 + grace - 1),
            ARRIVAL_GRACE_TAIL_SECS,
            window_on,
            flag_on
        ));
        assert!(!open_on_row_day_with_grace(
            on_day(2, 19 * 3600 + 30 * 60 + grace),
            ARRIVAL_GRACE_TAIL_SECS,
            window_on,
            flag_on
        ));

        // 6. Day 20,003 ordinary day (None, false) -> 18:30 refused, regular
        //    hours accepted without querying callbacks.
        assert!(!open_on_row_day_with_grace(
            on_day(3, 18 * 3600 + 30 * 60),
            0,
            window_on,
            flag_on
        ));
        // Negative stamps always refused before querying callbacks.
        let never_w = |_: i64| -> Option<(u32, u32)> { panic!("negative must not query") };
        let never_f = |_: i64| -> bool { panic!("negative must not query") };
        assert!(!open_on_row_day_with_grace(-1, 0, never_w, never_f));
        assert!(!open_on_row_day_with_grace(
            i64::MIN,
            ARRIVAL_GRACE_TAIL_SECS,
            never_w,
            never_f
        ));
    }

    #[test]
    fn test_bucket_holds_second_of_day_at_both_edges() {
        let at = |h: i64, m: i64| (h * 3_600 + m * 60) * NANOS_PER_SECOND;
        let six_pm = MUHURAT_PERSIST_START_SECS_OF_DAY_IST;
        for (start, secs) in [
            (at(17, 55), 600),
            (at(17, 45), 1_800),
            (at(17, 15), 3_600),
            (at(18, 0), 60),
        ] {
            assert!(bucket_holds_second_of_day(start, secs, six_pm), "{start}");
        }
        assert!(
            !bucket_holds_second_of_day(at(17, 50), 600, six_pm),
            "a bucket ending at 18:00 does not hold 18:00"
        );
        assert!(!bucket_holds_second_of_day(at(18, 1), 60, six_pm));
        assert!(!bucket_holds_second_of_day(-1, 3_600, six_pm));
    }

    /// No calendar and no Muhurat flag: never. The calendar cases live in
    /// `crates/storage/tests/muhurat_candle_writer_window.rs`, whose process
    /// installs one.
    #[test]
    fn test_bucket_holds_muhurat_open_is_false_on_an_ordinary_day() {
        let start = (17 * 3_600 + 55 * 60) * NANOS_PER_SECOND;
        assert!(!bucket_holds_muhurat_open(start, 600));
        assert!(!bucket_holds_muhurat_open(-1, 600));
    }

    /// The row date is the IST date of the stamp's whole days.
    #[test]
    fn test_row_date_ist_is_the_stamps_ist_day() {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        let nanos = d
            .and_hms_opt(18, 30, 0)
            .map(|t| t.and_utc().timestamp())
            .expect("time")
            * NANOS_PER_SECOND;
        assert_eq!(row_date_ist(nanos), Some(d));
        assert_eq!(row_date_ist(0), chrono::NaiveDate::from_ymd_opt(1970, 1, 1));
        assert_eq!(row_date_ist(-1), None);
    }

    #[test]
    fn test_open_on_row_day_muhurat_with_calendar_all_branches_and_midnight_wrap() {
        use crate::config::{MuhuratTradingEntry, TradingConfig};
        use crate::trading_calendar::TradingCalendar;

        let ist_ns = |y, mo, d, h, m, s| {
            chrono::NaiveDate::from_ymd_opt(y, mo, d)
                .and_then(|day| day.and_hms_opt(h, m, s))
                .map(|t| t.and_utc().timestamp())
                .expect("valid IST time")
                * NANOS_PER_SECOND
        };

        // 1. Calendar = None: respects fallback_muhurat_active without date work,
        //    and refuses negative timestamps even when fallback is true.
        assert!(!open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 8, 18, 30, 0),
            0,
            None,
            false
        ));
        assert!(!open_on_row_day_muhurat_with_calendar(-1, 0, None, true));
        assert!(open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 8, 18, 30, 0),
            0,
            None,
            true
        ));
        assert!(open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 8, 19, 33, 59),
            ARRIVAL_GRACE_TAIL_SECS,
            None,
            true
        ));
        assert!(!open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 8, 19, 34, 0),
            ARRIVAL_GRACE_TAIL_SECS,
            None,
            true
        ));

        // 2. Installed calendar with zero Muhurat dates short-circuits before date math.
        let empty_cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        };
        let empty_cal = TradingCalendar::from_config(&empty_cfg).expect("empty cal");
        assert!(!open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 8, 18, 30, 0),
            ARRIVAL_GRACE_TAIL_SECS,
            Some(&empty_cal),
            true
        ));

        // 3. Calendar with midnight-wrapping Muhurat, exact-midnight-boundary Muhurat,
        //    early evening Muhurat, and unpublished Muhurat.
        let mut cfg = empty_cfg;
        cfg.muhurat_trading_dates = vec![
            // 23:58 + 240s = 24:02 -> 120s spillover [00:00:00, 00:02:00) on 2026-11-09.
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Late Midnight-Wrap Muhurat".to_string(),
                session_start_ist: "23:00".to_string(),
                session_end_ist: "23:58".to_string(),
            },
            // 23:56 + 240s = 24:00 -> exact midnight, zero spillover on 2026-11-16.
            MuhuratTradingEntry {
                date: "2026-11-15".to_string(),
                name: "Exact Midnight-Boundary Muhurat".to_string(),
                session_start_ist: "22:00".to_string(),
                session_end_ist: "23:56".to_string(),
            },
            // Unpublished times -> legacy [18:00, 19:30 + grace).
            MuhuratTradingEntry {
                date: "2026-11-22".to_string(),
                name: "Unpublished Muhurat".to_string(),
                ..Default::default()
            },
        ];
        let cal = TradingCalendar::from_config(&cfg).expect("cal");

        // Negative stamp with populated calendar -> false.
        assert!(!open_on_row_day_muhurat_with_calendar(
            -1,
            ARRIVAL_GRACE_TAIL_SECS,
            Some(&cal),
            false
        ));

        // 2026-11-08 [23:00, 23:58) on same day:
        assert!(open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 8, 23, 30, 0),
            0,
            Some(&cal),
            false
        ));
        assert!(!open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 8, 23, 58, 0),
            0,
            Some(&cal),
            false
        ));
        assert!(open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 8, 23, 59, 59),
            ARRIVAL_GRACE_TAIL_SECS,
            Some(&cal),
            false
        ));
        // 2026-11-09 midnight spillover [00:00:00, 00:02:00) on arrival-grace ONLY:
        assert!(!open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 9, 0, 0, 0),
            0,
            Some(&cal),
            false
        ));
        assert!(open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 9, 0, 0, 0),
            ARRIVAL_GRACE_TAIL_SECS,
            Some(&cal),
            false
        ));
        assert!(open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 9, 0, 1, 59),
            ARRIVAL_GRACE_TAIL_SECS,
            Some(&cal),
            false
        ));
        assert!(!open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 9, 0, 2, 0),
            ARRIVAL_GRACE_TAIL_SECS,
            Some(&cal),
            false
        ));
        // Exact midnight boundary (2026-11-15 ends 23:56; +240s == 86_400): zero spillover on 2026-11-16.
        assert!(!open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 16, 0, 0, 0),
            ARRIVAL_GRACE_TAIL_SECS,
            Some(&cal),
            false
        ));
        // Unpublished Muhurat 2026-11-22 -> legacy [18:00, 19:30 + grace).
        assert!(open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 22, 18, 30, 0),
            0,
            Some(&cal),
            false
        ));
        assert!(!open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 22, 20, 0, 0),
            0,
            Some(&cal),
            false
        ));
        // Ordinary day 2026-11-10 at 00:00:30 (prev day 2026-11-09 had no Muhurat) -> false.
        assert!(!open_on_row_day_muhurat_with_calendar(
            ist_ns(2026, 11, 10, 0, 0, 30),
            ARRIVAL_GRACE_TAIL_SECS,
            Some(&cal),
            false
        ));

        // 4. Prod hot path rejects negative timestamps and preserves exact regular edges.
        assert!(!open_on_row_day_prod::<0>(-1));
        assert!(!open_on_row_day_prod::<0>(i64::MIN));
        assert!(!open_on_row_day_prod::<ARRIVAL_GRACE_TAIL_SECS>(-1));
        assert!(open_on_row_day_prod::<0>(at(9 * 3600)));
        assert!(open_on_row_day_prod::<0>(at(15 * 3600 + 44 * 60 + 59)));
        assert!(open_on_row_day_prod::<ARRIVAL_GRACE_TAIL_SECS>(at(15
            * 3600
            + 48 * 60
            + 59)));
        assert_eq!(
            super::verdict(at(10 * 3600), Some(at(10 * 3600))),
            WindowVerdict::InWindow
        );
        assert_eq!(super::verdict(at(10 * 3600), None), WindowVerdict::InWindow);
        assert_eq!(
            super::verdict(-1, Some(at(10 * 3600))),
            WindowVerdict::TsOutOfWindow
        );
        assert_eq!(
            super::verdict(at(10 * 3600), Some(-1)),
            WindowVerdict::ReceivedAtOutOfWindow
        );
    }

    #[test]
    fn test_wave33_open_on_row_day_with_grace_midnight_rollover_and_verdict() {
        let day_secs = i64::from(SECONDS_PER_DAY);
        let day_ns = day_secs * NANOS_PER_SECOND;
        let on_day = |day: i64, secs: i64| (day * day_secs + secs) * NANOS_PER_SECOND;
        // Day 20_005 has a late Muhurat session closing at 23:59:30 IST (86_370 s),
        // so its arrival grace spills past midnight into Day 20_006 [00:00, rolled_end).
        let muhurat_day: i64 = 20_005;
        let rolled_end = 86_370 + i64::from(ARRIVAL_GRACE_TAIL_SECS) - day_secs;
        let window_on = move |ist_nanos: i64| -> Option<(u32, u32)> {
            if ist_nanos / day_ns == muhurat_day {
                Some((23 * 3600 + 30 * 60, 86_370))
            } else {
                None
            }
        };
        let no_flag = |_: i64| false;

        // Inside rolled midnight grace on Day 20_006 (rolled_end - 1) -> true.
        assert!(open_on_row_day_with_grace(
            on_day(muhurat_day + 1, rolled_end - 1),
            ARRIVAL_GRACE_TAIL_SECS,
            window_on,
            no_flag
        ));
        // Exactly at rolled grace end -> false.
        assert!(!open_on_row_day_with_grace(
            on_day(muhurat_day + 1, rolled_end),
            ARRIVAL_GRACE_TAIL_SECS,
            window_on,
            no_flag
        ));
        // Without grace (ts window), 00:00:30 on Day 20_006 is outside -> false.
        assert!(!open_on_row_day_with_grace(
            on_day(muhurat_day + 1, 30),
            0,
            window_on,
            no_flag
        ));
        // Day 0 at 00:00:30 (prev_nanos < 0) safely returns false.
        assert!(!open_on_row_day_with_grace(
            30 * NANOS_PER_SECOND,
            ARRIVAL_GRACE_TAIL_SECS,
            window_on,
            no_flag
        ));
        // Ungraced verdict accepts ts + received_at inside Day 20_005's Muhurat window...
        assert_eq!(
            verdict_by_row_day_with_window(
                on_day(muhurat_day, 86_360),
                Some(on_day(muhurat_day, 86_369)),
                window_on,
                no_flag
            ),
            WindowVerdict::InWindow
        );
        // ...and rejects a post-midnight receipt when grace=0.
        assert_eq!(
            verdict_by_row_day_with_window(
                on_day(muhurat_day, 86_360),
                Some(on_day(muhurat_day + 1, 30)),
                window_on,
                no_flag
            ),
            WindowVerdict::ReceivedAtOutOfWindow
        );
    }

    fn ist_nanos_ymd_hms(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
        let secs = chrono::NaiveDate::from_ymd_opt(y, m, d)
            .expect("valid date")
            .and_hms_opt(hh, mm, ss)
            .expect("valid hms")
            .and_utc()
            .timestamp();
        secs * NANOS_PER_SECOND
    }

    #[test]
    fn test_is_mcx_us_dst_summer() {
        let ymd = |y, m, d| chrono::NaiveDate::from_ymd_opt(y, m, d).expect("valid date");
        // 2026: 2nd Sunday of March = Mar 8; 1st Sunday of November = Nov 1.
        assert!(!is_mcx_us_dst_summer(ymd(2026, 1, 15)));
        assert!(!is_mcx_us_dst_summer(ymd(2026, 2, 28)));
        assert!(!is_mcx_us_dst_summer(ymd(2026, 3, 1)));
        assert!(!is_mcx_us_dst_summer(ymd(2026, 3, 7)));
        assert!(is_mcx_us_dst_summer(ymd(2026, 3, 8)));
        assert!(is_mcx_us_dst_summer(ymd(2026, 6, 15)));
        assert!(is_mcx_us_dst_summer(ymd(2026, 10, 31)));
        assert!(!is_mcx_us_dst_summer(ymd(2026, 11, 1)));
        assert!(!is_mcx_us_dst_summer(ymd(2026, 12, 27)));

        // 2025: 2nd Sun Mar = Mar 9; 1st Sun Nov = Nov 2.
        assert!(!is_mcx_us_dst_summer(ymd(2025, 3, 8)));
        assert!(is_mcx_us_dst_summer(ymd(2025, 3, 9)));
        assert!(is_mcx_us_dst_summer(ymd(2025, 11, 1)));
        assert!(!is_mcx_us_dst_summer(ymd(2025, 11, 2)));

        // 2027: 2nd Sun Mar = Mar 14; 1st Sun Nov = Nov 7.
        assert!(!is_mcx_us_dst_summer(ymd(2027, 3, 13)));
        assert!(is_mcx_us_dst_summer(ymd(2027, 3, 14)));
        assert!(is_mcx_us_dst_summer(ymd(2027, 11, 6)));
        assert!(!is_mcx_us_dst_summer(ymd(2027, 11, 7)));

        // 2024 (leap year): 2nd Sun Mar = Mar 10; 1st Sun Nov = Nov 3.
        assert!(!is_mcx_us_dst_summer(ymd(2024, 3, 9)));
        assert!(is_mcx_us_dst_summer(ymd(2024, 3, 10)));
        assert!(is_mcx_us_dst_summer(ymd(2024, 11, 2)));
        assert!(!is_mcx_us_dst_summer(ymd(2024, 11, 3)));
    }

    #[test]
    fn test_mcx_close_secs_of_day_ist() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("date");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 15).expect("date");
        assert_eq!(mcx_close_secs_of_day_ist(summer), 84_600);
        assert_eq!(mcx_close_secs_of_day_ist(winter), 86_100);
    }

    static MCX_CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_mcx_close_secs_for_ist_day() {
        let _cache_guard = MCX_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let day_num = |y, m, d| -> u32 {
            let ts = chrono::NaiveDate::from_ymd_opt(y, m, d)
                .expect("date")
                .and_hms_opt(0, 0, 0)
                .expect("midnight")
                .and_utc()
                .timestamp();
            u32::try_from(ts / i64::from(SECONDS_PER_DAY)).expect("ist day")
        };
        // Epoch day 0 (1970-01-01, winter) must cache unambiguously even though day == 0.
        assert_eq!(
            mcx_close_secs_for_ist_day(0),
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        );
        assert_eq!(
            mcx_close_secs_for_ist_day(0),
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        );

        // 2026 US DST boundaries: Mar 7 winter -> Mar 8 summer -> Oct 31 summer -> Nov 1 winter.
        for (y, m, d, expected) in [
            (2026, 3, 7, MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
            (2026, 3, 8, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
            (2026, 6, 15, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
            (2026, 10, 31, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
            (2026, 11, 1, MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
            (2026, 12, 15, MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
        ] {
            let ist_day = day_num(y, m, d);
            // First call populates cache; second call serves the hit.
            assert_eq!(mcx_close_secs_for_ist_day(ist_day), expected);
            assert_eq!(mcx_close_secs_for_ist_day(ist_day), expected);
        }

        // Unrepresentable day falls back safely to winter close without panicking.
        assert_eq!(
            mcx_close_secs_for_ist_day(u32::MAX),
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        );
    }

    #[test]
    fn test_mcx_persist_end_secs_of_day_ist() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("date");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 15).expect("date");
        assert_eq!(mcx_persist_end_secs_of_day_ist(summer), 84_840);
        assert_eq!(mcx_persist_end_secs_of_day_ist(winter), 86_340);
        assert!(mcx_persist_end_secs_of_day_ist(winter) < SECONDS_PER_DAY);
    }

    #[test]
    fn test_segment_persist_end_secs_of_day_ist() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("date");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 15).expect("date");
        assert_eq!(
            segment_persist_end_secs_of_day_ist(EXCHANGE_SEGMENT_MCX_COMM, summer),
            84_840
        );
        assert_eq!(
            segment_persist_end_secs_of_day_ist(EXCHANGE_SEGMENT_MCX_COMM, winter),
            86_340
        );
        for non_mcx in [0_u8, 1, 2, 3, 4, 7, 8] {
            assert_eq!(
                segment_persist_end_secs_of_day_ist(non_mcx, summer),
                TICK_PERSIST_END_SECS_OF_DAY_IST
            );
            assert_eq!(
                segment_persist_end_secs_of_day_ist(non_mcx, winter),
                TICK_PERSIST_END_SECS_OF_DAY_IST
            );
        }
    }

    #[test]
    fn test_nanos_in_session_window_for_segment() {
        let _cache_guard = MCX_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Non-MCX delegates identically to nanos_in_session_window ([09:00, 15:45)).
        let nse_eq = crate::constants::EXCHANGE_SEGMENT_NSE_EQ;
        assert!(nanos_in_session_window_for_segment(
            ist_nanos_ymd_hms(2026, 6, 15, 15, 44, 59),
            nse_eq
        ));
        assert!(!nanos_in_session_window_for_segment(
            ist_nanos_ymd_hms(2026, 6, 15, 15, 45, 0),
            nse_eq
        ));
        assert!(!nanos_in_session_window_for_segment(-1, nse_eq));

        // MCX summer (2026-06-15): [09:00, 23:34) IST.
        assert!(!nanos_in_session_window_for_segment(
            ist_nanos_ymd_hms(2026, 6, 15, 8, 59, 59),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(nanos_in_session_window_for_segment(
            ist_nanos_ymd_hms(2026, 6, 15, 9, 0, 0),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(nanos_in_session_window_for_segment(
            ist_nanos_ymd_hms(2026, 6, 15, 20, 0, 0),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(nanos_in_session_window_for_segment(
            ist_nanos_ymd_hms(2026, 6, 15, 23, 33, 59),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(!nanos_in_session_window_for_segment(
            ist_nanos_ymd_hms(2026, 6, 15, 23, 34, 0),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        // Additional summer dates where `(total_secs * 86_400) as u32` falls out
        // of NaiveDate range (killing `/` -> `*` mutants that fall back to winter 23:55).
        for (month, day) in [(6, 16), (7, 15)] {
            assert!(nanos_in_session_window_for_segment(
                ist_nanos_ymd_hms(2026, month, day, 23, 33, 59),
                EXCHANGE_SEGMENT_MCX_COMM
            ));
            assert!(!nanos_in_session_window_for_segment(
                ist_nanos_ymd_hms(2026, month, day, 23, 34, 0),
                EXCHANGE_SEGMENT_MCX_COMM
            ));
        }

        // MCX winter (2026-12-15): [09:00, 23:59) IST.
        assert!(nanos_in_session_window_for_segment(
            ist_nanos_ymd_hms(2026, 12, 15, 23, 34, 0),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(nanos_in_session_window_for_segment(
            ist_nanos_ymd_hms(2026, 12, 15, 23, 58, 59),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(!nanos_in_session_window_for_segment(
            ist_nanos_ymd_hms(2026, 12, 15, 23, 59, 0),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(!nanos_in_session_window_for_segment(
            -1,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
    }

    #[test]
    fn test_check_persist_window_for_segment() {
        let _cache_guard = MCX_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let nse_fno = crate::constants::EXCHANGE_SEGMENT_NSE_FNO;
        // Non-MCX delegates to verdict(ts, Some(rx)).
        let t_ok = ist_nanos_ymd_hms(2026, 6, 15, 10, 0, 0);
        let t_late = ist_nanos_ymd_hms(2026, 6, 15, 16, 0, 0);
        assert_eq!(
            check_persist_window_for_segment(t_ok, t_ok, nse_fno),
            WindowVerdict::InWindow
        );
        assert_eq!(
            check_persist_window_for_segment(t_late, t_ok, nse_fno),
            WindowVerdict::TsOutOfWindow
        );
        assert_eq!(
            check_persist_window_for_segment(t_ok, t_late, nse_fno),
            WindowVerdict::ReceivedAtOutOfWindow
        );

        // MCX summer (2026-06-15): ts window [09:00, 23:34), rx window [09:00, 23:38) same day.
        let mcx_pre = ist_nanos_ymd_hms(2026, 6, 15, 8, 59, 59);
        let mcx_ts_in = ist_nanos_ymd_hms(2026, 6, 15, 23, 33, 59);
        let mcx_ts_out = ist_nanos_ymd_hms(2026, 6, 15, 23, 34, 0);
        let mcx_rx_in = ist_nanos_ymd_hms(2026, 6, 15, 23, 37, 59);
        let mcx_rx_out = ist_nanos_ymd_hms(2026, 6, 15, 23, 38, 0);
        let mcx_next_day = ist_nanos_ymd_hms(2026, 6, 16, 0, 0, 1);

        assert_eq!(
            check_persist_window_for_segment(mcx_pre, mcx_ts_in, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::TsOutOfWindow
        );
        assert_eq!(
            check_persist_window_for_segment(mcx_ts_out, mcx_ts_in, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::TsOutOfWindow
        );
        assert_eq!(
            check_persist_window_for_segment(mcx_ts_in, mcx_rx_in, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::InWindow
        );
        let late_same_day =
            check_persist_window_for_segment(mcx_ts_in, mcx_rx_out, EXCHANGE_SEGMENT_MCX_COMM);
        assert_eq!(late_same_day, WindowVerdict::ReceivedAtOutOfWindow);
        assert!(
            !late_same_day.is_refusal(),
            "late receipt must never refuse"
        );
        let late_next_day =
            check_persist_window_for_segment(mcx_ts_in, mcx_next_day, EXCHANGE_SEGMENT_MCX_COMM);
        assert_eq!(late_next_day, WindowVerdict::ReceivedAtOutOfWindow);
        assert!(
            !late_next_day.is_refusal(),
            "next-day receipt must never refuse"
        );

        // MCX winter (2026-12-15): ts window [09:00, 23:59), rx_end = 86_580 (24:03:00),
        // so receipts in [00:00:00, 00:03:00) on D+1 are InWindow (RT1-#4a midnight spillover),
        // while receipts >= 00:03:00 on D+1 (e.g. 00:05:00) or on D+2/D-1 are ReceivedAtOutOfWindow.
        let w_ts_in = ist_nanos_ymd_hms(2026, 12, 15, 23, 58, 59);
        let w_ts_out = ist_nanos_ymd_hms(2026, 12, 15, 23, 59, 0);
        let w_rx_same = ist_nanos_ymd_hms(2026, 12, 15, 23, 59, 59);
        let w_rx_d1_0000 = ist_nanos_ymd_hms(2026, 12, 16, 0, 0, 0);
        let w_rx_d1_0001 = ist_nanos_ymd_hms(2026, 12, 16, 0, 1, 0);
        let w_rx_d1_000259 = ist_nanos_ymd_hms(2026, 12, 16, 0, 2, 59);
        let w_rx_d1_0003 = ist_nanos_ymd_hms(2026, 12, 16, 0, 3, 0);
        let w_rx_d1_0005 = ist_nanos_ymd_hms(2026, 12, 16, 0, 5, 0);
        let w_rx_d2 = ist_nanos_ymd_hms(2026, 12, 17, 0, 1, 0);
        let w_rx_prev = ist_nanos_ymd_hms(2026, 12, 14, 23, 58, 59);
        assert_eq!(
            check_persist_window_for_segment(w_ts_in, w_rx_same, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::InWindow
        );
        for rx_spill in [w_rx_d1_0000, w_rx_d1_0001, w_rx_d1_000259] {
            assert_eq!(
                check_persist_window_for_segment(w_ts_in, rx_spill, EXCHANGE_SEGMENT_MCX_COMM),
                WindowVerdict::InWindow
            );
        }
        for rx_past in [w_rx_d1_0003, w_rx_d1_0005, w_rx_d2, w_rx_prev] {
            let v = check_persist_window_for_segment(w_ts_in, rx_past, EXCHANGE_SEGMENT_MCX_COMM);
            assert_eq!(v, WindowVerdict::ReceivedAtOutOfWindow);
            assert!(!v.is_refusal(), "late winter receipt must never refuse");
        }
        assert_eq!(
            check_persist_window_for_segment(w_ts_out, w_rx_same, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::TsOutOfWindow
        );
        assert_eq!(
            check_persist_window_for_segment(-1, w_rx_same, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::TsOutOfWindow
        );
        assert_eq!(
            check_persist_window_for_segment(w_ts_in, -1, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::ReceivedAtOutOfWindow
        );
    }

    #[test]
    fn test_wave48_mcx_cache_packing_and_segment_boundaries() {
        struct ResetMcxCache;
        impl Drop for ResetMcxCache {
            fn drop(&mut self) {
                MCX_CLOSE_DAY_CACHE.store(0, Ordering::Relaxed);
            }
        }
        let _cache_guard = MCX_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _reset = ResetMcxCache;

        // 1. Directly inspect MCX_CLOSE_DAY_CACHE bit-packing after cold population
        //    (kills `<< -> >>` and `+ -> - / *` in mcx_close_secs_for_ist_day_cold).
        let day_num = |y, m, d| -> u32 {
            let ts = chrono::NaiveDate::from_ymd_opt(y, m, d)
                .expect("date")
                .and_hms_opt(0, 0, 0)
                .expect("midnight")
                .and_utc()
                .timestamp();
            u32::try_from(ts / i64::from(SECONDS_PER_DAY)).expect("ist day")
        };
        let summer_day = day_num(2026, 6, 15);
        let winter_day = day_num(2026, 12, 15);
        MCX_CLOSE_DAY_CACHE.store(0, Ordering::Relaxed);
        assert_eq!(
            mcx_close_secs_for_ist_day(summer_day),
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST
        );
        assert_eq!(
            MCX_CLOSE_DAY_CACHE.load(Ordering::Relaxed),
            (u64::from(summer_day) << 32) | u64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST)
        );
        assert_eq!(
            mcx_close_secs_for_ist_day(winter_day),
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        );
        assert_eq!(
            MCX_CLOSE_DAY_CACHE.load(Ordering::Relaxed),
            (u64::from(winter_day) << 32) | u64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST)
        );

        // 2. Pre-seed a sentinel value for a synthetic day; cache hit must return sentinel
        //    (kills `>> -> <<` and `& -> |/^` in mcx_close_secs_for_ist_day).
        const SENTINEL_DAY: u32 = 999_999;
        const SENTINEL_CLOSE: u32 = 77_777;
        MCX_CLOSE_DAY_CACHE.store(
            (u64::from(SENTINEL_DAY) << 32) | u64::from(SENTINEL_CLOSE),
            Ordering::Relaxed,
        );
        assert_eq!(mcx_close_secs_for_ist_day(SENTINEL_DAY), SENTINEL_CLOSE);

        // Empty cache (0) must NOT return 0 on epoch day 0.
        MCX_CLOSE_DAY_CACHE.store(0, Ordering::Relaxed);
        assert_eq!(
            mcx_close_secs_for_ist_day(0),
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        );

        // 3. Exact boundary assertions for nanos_in_session_window_for_segment
        //    and check_persist_window_for_segment (kills `< -> <= / ==` on MCX open
        //    for both ts_secs and rx_secs, zero/negative stamps, and summer D+1 midnight).
        assert!(!nanos_in_session_window_for_segment(
            0,
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(!nanos_in_session_window_for_segment(
            i64::MIN,
            EXCHANGE_SEGMENT_MCX_COMM
        ));

        let mcx_open = ist_nanos_ymd_hms(2026, 6, 15, 9, 0, 0);
        let mcx_before_open = ist_nanos_ymd_hms(2026, 6, 15, 8, 59, 59);
        let mcx_summer_d1_midnight = ist_nanos_ymd_hms(2026, 6, 16, 0, 0, 0);
        let mcx_summer_late_ts = ist_nanos_ymd_hms(2026, 6, 15, 23, 33, 59);

        // Exact 09:00:00 ts AND exact 09:00:00 rx -> InWindow (kills ts_secs `< -> <=` and rx_secs `< -> <=`).
        assert!(row_is_in_an_open_window(mcx_open));
        assert_eq!(
            check_persist_window_for_segment(mcx_open, mcx_open, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::InWindow
        );
        // Valid 09:00:00 ts with pre-open 08:59:59 rx -> ReceivedAtOutOfWindow (kills rx_secs `< -> ==`).
        assert_eq!(
            check_persist_window_for_segment(mcx_open, mcx_before_open, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::ReceivedAtOutOfWindow
        );
        // Zero and i64::MIN timestamps fail closed for both ts and rx.
        assert_eq!(
            check_persist_window_for_segment(0, mcx_open, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::TsOutOfWindow
        );
        assert_eq!(
            check_persist_window_for_segment(i64::MIN, mcx_open, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::TsOutOfWindow
        );
        assert_eq!(
            check_persist_window_for_segment(mcx_open, 0, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::ReceivedAtOutOfWindow
        );
        assert_eq!(
            check_persist_window_for_segment(mcx_open, i64::MIN, EXCHANGE_SEGMENT_MCX_COMM),
            WindowVerdict::ReceivedAtOutOfWindow
        );
        // Summer D+1 exact 00:00:00 has zero spillover -> ReceivedAtOutOfWindow.
        assert_eq!(
            check_persist_window_for_segment(
                mcx_summer_late_ts,
                mcx_summer_d1_midnight,
                EXCHANGE_SEGMENT_MCX_COMM
            ),
            WindowVerdict::ReceivedAtOutOfWindow
        );
    }

    #[test]
    fn test_archive_session_day() {
        let dec27 = chrono::NaiveDate::from_ymd_opt(2026, 12, 27).expect("date");
        let dec28 = chrono::NaiveDate::from_ymd_opt(2026, 12, 28).expect("date");
        assert_eq!(archive_session_day(dec28, 0), dec27);
        assert_eq!(archive_session_day(dec28, 35 * 60), dec27);
        assert_eq!(archive_session_day(dec28, 8 * 3_600 - 1), dec27);
        assert_eq!(archive_session_day(dec28, 8 * 3_600), dec28);
        assert_eq!(archive_session_day(dec28, 23 * 3_600 + 55 * 60), dec28);
    }

    #[test]
    fn test_session_secs_since_trading_day_midnight() {
        assert_eq!(session_secs_since_trading_day_midnight(0), 86_400);
        assert_eq!(
            session_secs_since_trading_day_midnight(35 * 60),
            crate::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST
        );
        assert_eq!(
            session_secs_since_trading_day_midnight(8 * 3_600 - 1),
            86_400 + 8 * 3_600 - 1
        );
        assert_eq!(session_secs_since_trading_day_midnight(8 * 3_600), 28_800);
        assert_eq!(session_secs_since_trading_day_midnight(9 * 3_600), 32_400);
        assert_eq!(
            session_secs_since_trading_day_midnight(23 * 3_600 + 55 * 60),
            86_100
        );
    }

    #[test]
    fn test_wave50_secs_of_day_zero_and_muhurat_grace_spillover_boundaries() {
        // Kills `secs_of_day` `< 0` -> `<= 0`: exact epoch 0 yields Some(0), negative yields None.
        assert_eq!(secs_of_day(0), Some(0));
        assert_eq!(secs_of_day(NANOS_PER_SECOND - 1), Some(0));
        assert_eq!(secs_of_day(-1), None);

        // Muhurat ending at 23:58 (86_280s) so `prev_end + 120 == 86_400` and `prev_end + 121 == 86_401`.
        let cfg = crate::config::TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "15:45:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![crate::config::MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Late Muhurat".to_owned(),
                session_start_ist: "23:00".to_owned(),
                session_end_ist: "23:58".to_owned(),
            }],
            nse_mock_trading_dates: vec![],
        };
        let cal = crate::trading_calendar::TradingCalendar::from_config(&cfg).expect("calendar");
        let ist_ns = |y: i32, mo: u32, d: u32, hh: u32, mm: u32, ss: u32| -> i64 {
            chrono::NaiveDate::from_ymd_opt(y, mo, d)
                .expect("date")
                .and_hms_opt(hh, mm, ss)
                .expect("hms")
                .and_utc()
                .timestamp()
                * NANOS_PER_SECOND
        };
        let next_midnight = ist_ns(2026, 11, 9, 0, 0, 0);
        let next_00_00_01 = ist_ns(2026, 11, 9, 0, 0, 1);
        let next_00_00_59 = ist_ns(2026, 11, 9, 0, 0, 59);
        let next_00_01_00 = ist_ns(2026, 11, 9, 0, 1, 0);
        let next_00_03_00 = ist_ns(2026, 11, 9, 0, 3, 0);

        // grace_secs == 0: no midnight spillover.
        assert!(!open_on_row_day_muhurat_with_calendar(
            next_midnight,
            0,
            Some(&cal),
            false,
        ));
        // prev_end + grace == 86_400 exactly: zero spillover into next day.
        assert!(!open_on_row_day_muhurat_with_calendar(
            next_midnight,
            120,
            Some(&cal),
            false,
        ));
        // prev_end + grace == 86_401: exact 1-second spillover [00:00:00, 00:00:01).
        assert!(open_on_row_day_muhurat_with_calendar(
            next_midnight,
            121,
            Some(&cal),
            false,
        ));
        assert!(!open_on_row_day_muhurat_with_calendar(
            next_00_00_01,
            121,
            Some(&cal),
            false,
        ));
        // prev_end + 180 == 86_460: spillover [00:00:00, 00:01:00), and s == grace (00:03:00) is out.
        assert!(open_on_row_day_muhurat_with_calendar(
            next_00_00_59,
            180,
            Some(&cal),
            false,
        ));
        assert!(!open_on_row_day_muhurat_with_calendar(
            next_00_01_00,
            180,
            Some(&cal),
            false,
        ));
        assert!(!open_on_row_day_muhurat_with_calendar(
            next_00_03_00,
            180,
            Some(&cal),
            false,
        ));
    }
}
