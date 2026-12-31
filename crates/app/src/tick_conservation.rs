//! Daily tick conservation check and the boot crash-gap row (plan item K4,
//! 2026-10-26).
//!
//! ## 1. Daily check (once per trading day, after the persist window)
//!
//! At [`TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST`] (15:50 IST, five minutes
//! after `TICK_PERSIST_END_SECS_OF_DAY_IST` closes the `ticks` window) it
//! compares the following quantities. Once the archiver verifies an hourly
//! or daily partition of either destination, its receipt covers every feed.
//! The persisted database value is then a hot-table observation. A hot excess
//! is still a mismatch. An equal or smaller count is unverified.
//! Two WAL snapshots bracket the hot counts. If either table is unavailable,
//! suspended, behind or advances across the reads, equal/smaller hot counts
//! remain unverified. If admissions increase during the reads, even a hot
//! excess stays unverified. Each retry samples a new numerator and new counts.
//!
//! - **accepted**: `ticks` rows the Dhan writer appended for today, from the
//!   in-process ledger (`tickvault_storage::tick_conservation_ledger`, one
//!   relaxed add per accepted row);
//! - **database**: `select count() from ticks where ts in '<today>' and
//!   feed = 'dhan'`, plus the same count over `tick_quotes` (plan item M5:
//!   repeat quotes moved there and the ledger counts them too), through the shared QuestDB client builder with a
//!   timeout;
//!   Since 2026-12-24 (Quote 68 step 5) `tick_quotes` rows the writer left in
//!   the raw recording only are taken off this number first, so it is the rows
//!   the database should hold; how many that was is logged as
//!   `kept_in_raw_rows` (0 while the switch is off, as shipped);
//! - **not landed**: rows already counted as spilled, failed or handed to the
//!   WAL replay (the same sites that increment `tv_ticks_dropped_total`).
//!
//! and writes one `tick_conservation_audit` row. Verdicts
//! ([`classify`]):
//!
//! | verdict | when |
//! |---|---|
//! | `unverified` | a count or the archive state is unreadable, a partition was verified for archive, both counts are zero, or counted losses can explain a shortfall |
//! | `partial` | this process started after 09:00 IST today (or on another day): it only knows its own rows, so no mismatch is claimed |
//! | `match` | the full-day accepted and database counts are equal and positive |
//! | `mismatch` | the database holds MORE rows than accepted, or the shortfall exceeds every counted loss |
//!
//! An `unverified` (except `no_rows` or a verified archive) or `mismatch` read is retried, up to
//! [`TICK_CONSERVATION_MAX_READS`] reads in total, [`TICK_CONSERVATION_READ_SPACING_SECS`]
//! apart, because an acknowledged row is only countable once QuestDB has
//! applied its WAL. A final `mismatch` logs one coded `error!`
//! (`TICK-CONSERVE-01`), log only: no CloudWatch filter, no EMF name, no
//! alarm, no Telegram (Dhan noise lock).
//!
//! When those reads end without an answer from the database
//! ([`waits_for_database`]), the row is written as it stands and the same three
//! reads are made again every [`TICK_CONSERVATION_RECHECK_SPACING_SECS`] until
//! they answer or [`TICK_CONSERVATION_RECHECK_UNTIL_SECS_OF_DAY_IST`] passes. The
//! answer is a SECOND row of the day: `ts` is the check's instant and part of
//! the key, so the newest row of a day is the one that counts.
//!
//! When every archived partition of the day is gone from the table and its
//! receipt states its rows, those rows are added to the count and the day is
//! judged (`archived_rows`, 2026-12-24).
//!
//! ## 2. Boot crash-gap row
//!
//! At boot, inside the session (09:15 to 15:45 IST on a trading day, or the
//! published Muhurat window on a Muhurat date, see [`session_window_nanos`]), the
//! downtime since the previous process's last WAL receipt is written as one
//! `feed_gap_audit` row: `reason = process_down`, `ws_type = main_feed`,
//! `connection_index = -1` (the whole process, never a socket slot). The
//! table's DEDUP key is unchanged. Outside the window, with no previous
//! frame, or with a gap at or under five seconds, nothing is written. A
//! previous frame from before the day's session open starts the gap at the
//! open. The row is written again with its real end when the first live
//! message arrives (at the latest the close).
//!
//! A process that starts after the session its predecessor died in has closed
//! writes that session's row instead, and a line that was already down when
//! the predecessor died gets its own row (`restart_rows`, `open_socket_gaps`,
//! 2026-12-24).
//!
//! ## Where it runs
//!
//! Its own tokio task, never the frame drain. Market-hours aware: the daily
//! check sleeps until 15:50 IST on a session day (a trading day or a Muhurat
//! date, `TradingCalendar::is_session_day`). A process that starts at or after
//! it runs the check at once when the day has no row yet; that row is
//! `partial`, because the process did not see the day.
//!
//! ## Honest limits
//!
//! - The not-landed total is per process and can include `feed_aux_packets`
//!   rows that shared a rescued batch. It cannot establish which of this
//!   day's missing rows were rescued. Even an exact count compares totals,
//!   not row identities.
//! - Rows the boot WAL replay of a mid-day restart re-appends would be counted
//!   twice against a database that already holds them; that process is
//!   `partial` by construction, which is why `partial` never claims a
//!   mismatch.
//! - The session close is 15:45 IST since 2026-12-07 (15:40 before), so the
//!   crash-gap window is 09:15 to 15:45, not 15:30.
//! - A Muhurat date's check also runs at 15:50 IST. That fits the 2026
//!   session (14:05 to 15:40); an evening session would be checked before
//!   its end. A Muhurat date with no published times gets the daily row but
//!   no downtime row, and its coverage reads against 09:00 like any day.

mod archived_rows;
mod open_socket_gaps;
mod restart_rows;

pub(crate) use restart_rows::day_row_missing;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::NaiveDate;
use tracing::{error, info, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::{
    IST_UTC_OFFSET_NANOS, MARKET_CLOSE_IST_NANOS, MARKET_OPEN_IST_NANOS,
    TICK_PERSIST_END_SECS_OF_DAY_IST, TICK_PERSIST_START_SECS_OF_DAY_IST,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::feed_gap_audit_persistence::{FEED_GAP_AUDIT_TABLE, FeedGapRow};
use tickvault_storage::ilp_overflow::{count_given_up_rows, register_given_up_rows};
use tickvault_storage::tick_conservation_audit_persistence::{
    AuditReceiptWrite, TICK_CONSERVATION_AUDIT_TABLE, TickConservationRow,
    write_or_queue_tick_conservation_row,
};
use tickvault_storage::tick_conservation_ledger::TickConservationLedger;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const NANOS_PER_DAY: i64 = 86_400 * NANOS_PER_SEC;

/// IST seconds-of-day of the daily check fallback (15:50:00, five minutes after
/// NSE `ticks` persist window closes; used on Muhurat-only/shortened days).
/// Regular trading days fire post-MCX via [`conservation_check_secs_for_day`].
pub const TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST: u32 = TICK_PERSIST_END_SECS_OF_DAY_IST + 300;

/// Seconds after `mcx_persist_end_secs_of_day_ist(day)` when a regular trading
/// day's conservation check fires (5 minutes: `23:39` summer / `00:04 D+1`
/// winter), after live MCX writes have finished.
pub const TICK_CONSERVATION_POST_MCX_LAG_SECS: u32 = 300;

/// Database count attempts per day.
pub const TICK_CONSERVATION_MAX_READS: u32 = 3;

/// Seconds between count attempts (WAL apply lag can hold rows back).
pub const TICK_CONSERVATION_READ_SPACING_SECS: u64 = 120;

/// Seconds between two looks at a day the database could not answer for yet.
pub const TICK_CONSERVATION_RECHECK_SPACING_SECS: u64 = 600;

/// Same-day cutoff retained for backward compatibility; production recheck uses
/// [`TICK_CONSERVATION_RECHECK_UNTIL_SESSION_SECS_IST`] (`00:30 D+1`).
pub const TICK_CONSERVATION_RECHECK_UNTIL_SECS_OF_DAY_IST: u32 = 23 * 3_600;

/// Session-extended IST recheck cutoff: `00:30 D+1` (`88_200` s since trading
/// day midnight), before the `00:35 D+1` scheduled daily stop so both summer
/// (`23:39`) and winter (`00:04 D+1`) post-MCX checks get bounded rechecks.
pub const TICK_CONSERVATION_RECHECK_UNTIL_SESSION_SECS_IST: u32 = 24 * 3_600 + 30 * 60;

/// NSE-only IST recheck cutoff (`16:25` IST = `59_100` s), 5 minutes before
/// the `16:30` IST scheduled daily stop under Quote 73 (matching the 5-minute
/// headroom of [`TICK_CONSERVATION_RECHECK_UNTIL_SESSION_SECS_IST`]).
pub const TICK_CONSERVATION_RECHECK_UNTIL_NSE_SECS_IST: u32 =
    tickvault_common::constants::SCHEDULED_DAILY_STOP_NSE_SECS_IST - 5 * 60;

/// Timeout on one count query.
pub const TICK_COUNT_QUERY_TIMEOUT_SECS: u64 = 30;

/// 16:40 IST: the evening WAL restart waits for a Muhurat/NSE-only count no
/// longer than this.
const COUNT_HOLDS_RESTART_UNTIL_SECS_IST: u64 = 16 * 3_600 + 40 * 60;

/// 23:30 IST: summer post-MCX checks hold the evening restart while running.
const COUNT_HOLDS_LATE_EVENING_START_SECS_IST: u64 =
    tickvault_common::constants::MCX_CLOSE_SUMMER_SECS_OF_DAY_IST as u64;

/// 00:30 IST (`D+1`): winter post-MCX checks hold the evening restart no longer
/// than this (matching [`TICK_CONSERVATION_RECHECK_UNTIL_SESSION_SECS_IST`]).
const COUNT_HOLDS_POST_MIDNIGHT_UNTIL_SECS_IST: u64 = 30 * 60;

// Past the drain hold's one-hour stall rule no restart is made at all, so the
// wait must end before the earliest stall.
#[allow(clippy::cast_sign_loss)] // APPROVED: a positive constant
const _: () = assert!(
    COUNT_HOLDS_RESTART_UNTIL_SECS_IST
        < crate::drain_hold::DRAIN_HOLD_START_SECS_IST
            + crate::drain_hold::DRAIN_HOLD_STALL_SECS as u64
);
const _: () = assert!(
    TICK_CONSERVATION_RECHECK_UNTIL_SESSION_SECS_IST
        < tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST
);
const _: () = assert!(
    TICK_CONSERVATION_RECHECK_UNTIL_NSE_SECS_IST
        < tickvault_common::constants::SCHEDULED_DAILY_STOP_NSE_SECS_IST
);

/// Effective session-extended IST recheck cutoff for `day`:
/// - When MCX is enabled: [`TICK_CONSERVATION_RECHECK_UNTIL_SESSION_SECS_IST`]
///   (`00:30 D+1` = `88_200` s, 5 min before the `00:35 D+1` EC2 stop).
/// - When MCX is paused (Quote 73): [`TICK_CONSERVATION_RECHECK_UNTIL_NSE_SECS_IST`]
///   (`16:25` IST = `59_100` s, 5 min before the `16:30` IST EC2 stop),
///   extended for a Muhurat evening session whose own check starts past
///   `16:25` IST (bounded at `23:00` IST). Pure, O(1).
fn recheck_cutoff_secs_for_day_with(
    calendar: &TradingCalendar,
    day: NaiveDate,
    mcx_enabled: bool,
) -> u32 {
    if mcx_enabled {
        return TICK_CONSERVATION_RECHECK_UNTIL_SESSION_SECS_IST;
    }
    let special_end = calendar
        .own_session_secs(day)
        .or_else(|| calendar.muhurat_session_secs(day))
        .map(|(_, end)| {
            end.saturating_add(TICK_CONSERVATION_POST_MCX_LAG_SECS)
                .saturating_add(35 * 60)
                .min(TICK_CONSERVATION_RECHECK_UNTIL_SECS_OF_DAY_IST)
        })
        .unwrap_or(0);
    TICK_CONSERVATION_RECHECK_UNTIL_NSE_SECS_IST.max(special_end)
}

/// `true` when another recheck sleeping `spacing_secs` from
/// `(now_date, now_secs_of_day_ist)` still lands inside `day`'s recheck window
/// before `cutoff_secs`. Pure, O(1).
fn recheck_still_in_window(
    day: NaiveDate,
    now_date: NaiveDate,
    now_secs_of_day_ist: u32,
    spacing_secs: u32,
    cutoff_secs: u32,
) -> bool {
    let (session_day, session_secs) =
        conservation_session_day_and_secs(now_date, now_secs_of_day_ist);
    session_day == day && session_secs.saturating_add(spacing_secs) < cutoff_secs
}

/// Today's check, its later looks included, is still running in this process.
static COUNT_PENDING: AtomicBool = AtomicBool::new(false);

/// Whether the evening WAL restart may end this process without cutting
/// today's count short: no look is running or still to come, or the current
/// wall second is outside the active conservation windows (post-NSE/Muhurat
/// up to `16:40`, post-MCX summer evening `23:30..24:00`, and winter
/// cross-midnight `00:00..00:30`). Only this process holds the day's exact
/// accepted count. O(1).
pub(crate) fn recheck_settled(secs_ist: u64) -> bool {
    recheck_settled_with(COUNT_PENDING.load(Ordering::Acquire), secs_ist)
}

/// [`recheck_settled`]'s rule. Pure, O(1).
const fn recheck_settled_with(pending: bool, secs_ist: u64) -> bool {
    if !pending {
        return true;
    }
    let in_nse_hold = secs_ist >= crate::drain_hold::DRAIN_HOLD_CEILING_SECS_IST
        && secs_ist < COUNT_HOLDS_RESTART_UNTIL_SECS_IST;
    let in_mcx_evening_hold = secs_ist >= COUNT_HOLDS_LATE_EVENING_START_SECS_IST;
    let in_mcx_post_midnight_hold = secs_ist < COUNT_HOLDS_POST_MIDNIGHT_UNTIL_SECS_IST;
    !(in_nse_hold || in_mcx_evening_hold || in_mcx_post_midnight_hold)
}

/// A gap at or under this is a restart, not downtime worth a row (the WAL
/// replay's own process-boundary threshold).
pub const PROCESS_DOWN_MIN_GAP_NANOS: i64 =
    tickvault_storage::ws_frame_spill::WAL_REPLAY_PROCESS_GAP_NANOS;

/// `feed_gap_audit.reason` for the boot downtime row.
pub const PROCESS_DOWN_REASON: &str = "process_down";

/// `feed_gap_audit.connection_index` for the boot downtime row: the whole
/// process, distinct from every socket slot (0..32).
pub const PROCESS_DOWN_CONNECTION_INDEX: i64 = -1;

// The check must fire after the window closes and before the 16:30 daily stop.
const _: () = assert!(TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST > TICK_PERSIST_END_SECS_OF_DAY_IST);
const _: () = assert!(TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST < 16 * 3600);

/// The outcome of one daily check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConservationVerdict {
    /// The positive accepted and database counts are equal.
    Match,
    /// Rows are unaccounted for, or the database holds extra rows.
    Mismatch,
    /// An unreadable count, empty baseline or possibly accounted-for shortfall.
    Unverified,
    /// This process did not cover the whole day; it never claims a mismatch.
    Partial,
}

impl ConservationVerdict {
    /// The `verdict` SYMBOL value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::Mismatch => "mismatch",
            Self::Unverified => "unverified",
            Self::Partial => "partial",
        }
    }
}

/// What one check compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConservationInputs {
    /// Rows this process accepted for the day.
    pub accepted_rows: u64,
    /// Rows counted as spilled, failed or deferred to the WAL replay.
    pub not_landed_rows: u64,
    /// Rows QuestDB holds for the day; `None` when the count was not read.
    pub db_rows: Option<u64>,
    /// `true` when this process started before 09:00 IST on the day.
    pub full_coverage: bool,
}

/// Classifies one check. Pure, O(1). See the module table.
#[must_use]
pub const fn classify(i: ConservationInputs) -> (ConservationVerdict, &'static str) {
    let Some(db) = i.db_rows else {
        return (ConservationVerdict::Unverified, "count_unreadable");
    };
    if !i.full_coverage {
        return (ConservationVerdict::Partial, "process_started_mid_day");
    }
    if i.accepted_rows == 0 && db == 0 {
        return (ConservationVerdict::Unverified, "no_rows");
    }
    if db > i.accepted_rows {
        return (ConservationVerdict::Mismatch, "extra_db_rows");
    }
    let shortfall = i.accepted_rows - db;
    if shortfall == 0 {
        (ConservationVerdict::Match, "exact")
    } else if shortfall <= i.not_landed_rows {
        (ConservationVerdict::Unverified, "within_counted_losses")
    } else {
        (ConservationVerdict::Mismatch, "unexplained_shortfall")
    }
}

/// `true` when a process that started at `process_start_ist_nanos` saw the
/// whole persist window of the IST day containing `day_ist_nanos`: it started
/// that same day, before 09:00 IST. Pure.
#[must_use]
pub const fn process_covers_day(process_start_ist_nanos: i64, day_ist_nanos: i64) -> bool {
    let start_day = process_start_ist_nanos.div_euclid(NANOS_PER_DAY);
    let day = day_ist_nanos.div_euclid(NANOS_PER_DAY);
    let start_secs_of_day = process_start_ist_nanos.rem_euclid(NANOS_PER_DAY) / NANOS_PER_SEC;
    start_day == day && start_secs_of_day < TICK_PERSIST_START_SECS_OF_DAY_IST as i64
}

/// Seconds to sleep before today's check, or `None` when the check time has
/// already passed. Pure.
#[must_use]
pub const fn secs_until_check(now_secs_of_day_ist: u32) -> Option<u64> {
    if now_secs_of_day_ist < TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST {
        Some((TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST - now_secs_of_day_ist) as u64)
    } else {
        None
    }
}

/// Resolves `(session_day, session_secs)` for IST `(date_ist, secs_of_day_ist)`.
/// Before `ARCHIVE_WINDOW_END_SECS_IST` (`07:30 IST`), maps to the previous
/// trading day's post-midnight tail with `session_secs = 86_400 + secs_of_day_ist`
/// so winter `00:04..00:30 D+1` checks and rechecks stay pinned to day `D`.
/// Pure, O(1).
#[must_use]
pub fn conservation_session_day_and_secs(
    date_ist: NaiveDate,
    secs_of_day_ist: u32,
) -> (NaiveDate, u32) {
    let session_day =
        tickvault_common::session_window::archive_session_day_0730(date_ist, secs_of_day_ist);
    let session_secs =
        tickvault_common::session_window::session_secs_since_midnight_0730(secs_of_day_ist);
    (session_day, session_secs)
}

/// Session-extended IST second when `day`'s conservation check fires:
/// - Regular weekday trading day (without `own_session_secs`):
///   `mcx_persist_end_secs_of_day_ist(day) + 300` (`23:39` = `85_140` summer,
///   `00:04 D+1` = `86_640` winter) so live MCX writes have finished and
///   admissions are no longer moving.
/// - Weekend `FullDay` (e.g. Union Budget Saturday, no evening MCX session):
///   [`TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST`] (`15:50 IST`).
/// - Shortened/Muhurat-only session day (`own_session_secs` or non-trading
///   Muhurat day): `max(TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST, session_end + 300)`.
/// Pure, O(1).
#[must_use]
pub fn conservation_check_secs_for_day(calendar: &TradingCalendar, day: NaiveDate) -> u32 {
    if let Some((_, end)) = calendar.own_session_secs(day) {
        return TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST
            .max(end.saturating_add(TICK_CONSERVATION_POST_MCX_LAG_SECS));
    }
    if calendar.is_trading_day(day) {
        let mcx_check = if !tickvault_common::market_hours::mcx_subscription_enabled()
            || tickvault_common::market_hours::is_weekend_date(day)
        {
            0
        } else {
            tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(day)
                .saturating_add(TICK_CONSERVATION_POST_MCX_LAG_SECS)
        };
        let muhurat_check = calendar.muhurat_session_secs(day).map_or(0, |(_, end)| {
            end.saturating_add(TICK_CONSERVATION_POST_MCX_LAG_SECS)
        });
        return TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST
            .max(mcx_check)
            .max(muhurat_check);
    }
    calendar.muhurat_session_secs(day).map_or(
        TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST,
        |(_, end)| {
            TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST
                .max(end.saturating_add(TICK_CONSERVATION_POST_MCX_LAG_SECS))
        },
    )
}

/// Seconds to sleep before `session_day`'s conservation check, or `None` once
/// `now_session_secs` has reached or passed [`conservation_check_secs_for_day`].
/// Pure, O(1).
#[must_use]
pub fn secs_until_check_for_day(
    calendar: &TradingCalendar,
    session_day: NaiveDate,
    now_session_secs: u32,
) -> Option<u64> {
    let target = conservation_check_secs_for_day(calendar, session_day);
    if now_session_secs < target {
        Some(u64::from(target - now_session_secs))
    } else {
        None
    }
}

/// The tables the daily count reads. The writer counts a row of either in the
/// ledger (plan item M5, 2026-10-27: repeat quotes moved to `tick_quotes`),
/// so the database side sums both.
pub const TICK_COUNT_TABLES: [&str; 2] = [
    tickvault_storage::tick_persistence::TICKS_TABLE,
    tickvault_storage::tick_quotes_persistence::TICK_QUOTES_TABLE,
];

/// The count query for `table` on `day` (IST date). Pure.
#[must_use]
pub fn tick_count_sql(table: &str, day: NaiveDate) -> String {
    format!(
        "select count() from {table} where ts in '{}' and feed = '{}'",
        day.format("%Y-%m-%d"),
        Feed::Dhan.as_str()
    )
}

/// The live capture session held on `day`, as IST nanos of day `(open, close)`,
/// close exclusive, or `None` when there is none.
///
/// - A regular trading day (without `own_session_secs`) runs from `09:15` IST
///   through MCX close (`23:30` summer / `23:55` winter via
///   `mcx_close_secs_of_day_ist(day)`) so evening MCX process crashes emit
///   `process_down` rows in `feed_gap_audit` (Wave 48 C4).
/// - A shortened weekday session or calendar-listed Muhurat session (operator
///   Quote 49) uses its own published window from `config/base.toml`.
/// - A Muhurat date whose times are not published yet, an ordinary weekend and
///   a holiday are `None`. Pure, O(1).
#[must_use]
pub fn session_window_nanos(calendar: &TradingCalendar, day: NaiveDate) -> Option<(i64, i64)> {
    if let Some((open, close)) = calendar.own_session_secs(day) {
        return Some((
            i64::from(open).saturating_mul(NANOS_PER_SEC),
            i64::from(close).saturating_mul(NANOS_PER_SEC),
        ));
    }
    if calendar.is_trading_day(day) {
        let close_nanos = if !tickvault_common::market_hours::mcx_subscription_enabled()
            || tickvault_common::market_hours::is_weekend_date(day)
        {
            MARKET_CLOSE_IST_NANOS
        } else {
            let mcx_close_nanos = i64::from(
                tickvault_common::session_window::mcx_close_secs_of_day_ist(day),
            )
            .saturating_mul(NANOS_PER_SEC);
            MARKET_CLOSE_IST_NANOS.max(mcx_close_nanos)
        };
        return Some((MARKET_OPEN_IST_NANOS, close_nanos));
    }
    calendar.muhurat_session_secs(day).map(|(open, close)| {
        (
            i64::from(open).saturating_mul(NANOS_PER_SEC),
            i64::from(close).saturating_mul(NANOS_PER_SEC),
        )
    })
}

/// The `feed_gap_audit` row for the downtime before this boot, or `None`
/// (see the module header). Times are UTC epoch nanos; `session` is the
/// day's session from [`session_window_nanos`] (`None` on a day with no
/// session). Pure.
#[must_use]
pub fn process_down_gap_row(
    previous_receipt_utc_nanos: Option<i64>,
    now_utc_nanos: i64,
    session: Option<(i64, i64)>,
) -> Option<FeedGapRow> {
    let (open, close) = session?;
    let previous = previous_receipt_utc_nanos?;
    let now_ist = now_utc_nanos.saturating_add(IST_UTC_OFFSET_NANOS);
    let day_start = now_ist.saturating_sub(now_ist.rem_euclid(NANOS_PER_DAY));
    let now_of_day = now_ist.saturating_sub(day_start);
    if !(open..close).contains(&now_of_day) {
        return None;
    }
    let start = previous
        .saturating_add(IST_UTC_OFFSET_NANOS)
        .max(day_start.saturating_add(open));
    if now_ist.saturating_sub(start) <= PROCESS_DOWN_MIN_GAP_NANOS {
        return None;
    }
    Some(restart_rows::process_down_row(start, now_ist))
}

/// The wall clock, UTC epoch nanos. Named `wall_now_...` on purpose (B3
/// review, 2026-11-13): the clocked task's functions take their clock as a
/// parameter named `now_utc_nanos`. If this function had that name too, a
/// refactor that dropped the parameter would still compile, the call would
/// bind here, and the task would read the wall clock again with every test
/// still green. With distinct names, a dropped parameter fails to compile.
fn wall_now_utc_nanos() -> i64 {
    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
}

fn ist_date_of(ist_nanos: i64) -> Option<NaiveDate> {
    chrono::DateTime::from_timestamp(ist_nanos.div_euclid(NANOS_PER_SEC), 0)
        .map(|dt| dt.date_naive())
}

fn secs_of_day(ist_nanos: i64) -> u32 {
    u32::try_from(ist_nanos.rem_euclid(NANOS_PER_DAY) / NANOS_PER_SEC).unwrap_or(0)
}

/// Spawns the boot crash-gap write and the daily check on their own task,
/// reading the wall clock. Returns the task handle.
// TEST-EXEMPT: tokio::spawn wrapper over the unit-tested pure parts (classify, process_covers_day, secs_until_check, process_down_gap_row, tick_count_sql); spawn site pinned by test_main_wires_spawn_tick_conservation; the task body is driven end to end through spawn_tick_conservation_with_clock in tests/cov_xvs_tick_conservation_spawn.rs.
pub fn spawn_tick_conservation(
    questdb: QuestDbConfig,
    calendar: Arc<TradingCalendar>,
    process_start_ist_nanos: i64,
    previous_receipt_utc_nanos: Option<i64>,
) -> tokio::task::JoinHandle<()> {
    // The day's decode counts of an earlier process come back here.
    tickvault_storage::decode_day_file::start_decode_day_file(
        tickvault_storage::decode_day_file::DECODE_DAY_FILE_PATH.into(),
    );
    spawn_tick_conservation_with_clock(
        questdb,
        calendar,
        process_start_ist_nanos,
        previous_receipt_utc_nanos,
        wall_now_utc_nanos,
    )
}

/// [`spawn_tick_conservation`] with the clock passed in: `now_utc_nanos`
/// returns the current UTC epoch nanos and is read at every point the task
/// reads the time (the downtime decision, each day's check decision, the
/// sleep to the next IST midnight, and the row's `checked_at`). Production
/// passes the wall clock; a test passes a clock that starts at a chosen
/// instant and moves with tokio's paused clock, so every branch (in
/// session, after the check time, a weekend, across IST midnight) runs on
/// every test run instead of only when CI happens to start at that hour.
/// That the midnight sleep reads this clock (not the wall) is pinned by a
/// source scan, `test_run_daily_checks_loop_reads_only_the_injected_clock`,
/// because the spawn harness alone catches a wall read there only at some
/// hours.
/// The sleeps are tokio sleeps either way. O(1) per call.
// TEST-EXEMPT: tokio::spawn wrapper; driven end to end with a fixed clock by tests/cov_xvs_tick_conservation_spawn.rs (in session, after the check, weekend, IST midnight).
pub fn spawn_tick_conservation_with_clock<C>(
    questdb: QuestDbConfig,
    calendar: Arc<TradingCalendar>,
    process_start_ist_nanos: i64,
    previous_receipt_utc_nanos: Option<i64>,
    now_utc_nanos: C,
) -> tokio::task::JoinHandle<()>
where
    C: Fn() -> i64 + Send + Sync + 'static,
{
    for table in [FEED_GAP_AUDIT_TABLE, TICK_CONSERVATION_AUDIT_TABLE] {
        register_given_up_rows(table);
    }
    tokio::spawn(async move {
        let down_row = write_process_down_row(
            &questdb,
            &calendar,
            previous_receipt_utc_nanos,
            &now_utc_nanos,
        )
        .await;
        // The first waits for prices to come back; the daily check does not
        // wait for it.
        tokio::join!(
            restart_rows::rewrite_at_first_price(
                &questdb,
                down_row,
                &calendar,
                restart_rows::first_main_feed_message_ms,
                &now_utc_nanos,
            ),
            async {
                restart_rows::write_missed_session(
                    &questdb,
                    &calendar,
                    previous_receipt_utc_nanos,
                    process_start_ist_nanos,
                    &now_utc_nanos,
                )
                .await;
                open_socket_gaps::write_open_socket_gaps(
                    &questdb,
                    &calendar,
                    previous_receipt_utc_nanos,
                    process_start_ist_nanos,
                )
                .await;
                run_daily_checks(&questdb, &calendar, process_start_ist_nanos, &now_utc_nanos)
                    .await;
            },
        );
    })
}

/// Maximum attempts for persisting the boot crash-gap row to `feed_gap_audit`
/// when QuestDB is still booting or briefly unavailable (Wave-32 F-5).
pub const PROCESS_DOWN_WRITE_MAX_ATTEMPTS: usize = 6;

/// Initial backoff seconds before retrying a failed boot crash-gap write.
const PROCESS_DOWN_WRITE_BASE_DELAY_SECS: u64 = 2;

/// Maximum backoff seconds between boot crash-gap write retries.
const PROCESS_DOWN_WRITE_MAX_DELAY_SECS: u64 = 30;

/// Initial backoff delay before retrying a failed boot crash-gap write.
pub const PROCESS_DOWN_WRITE_BASE_DELAY: Duration =
    Duration::from_secs(PROCESS_DOWN_WRITE_BASE_DELAY_SECS);

/// Maximum backoff delay between boot crash-gap write retries.
pub const PROCESS_DOWN_WRITE_MAX_DELAY: Duration =
    Duration::from_secs(PROCESS_DOWN_WRITE_MAX_DELAY_SECS);

/// Computes bounded exponential backoff delay for retry `retry_index` (0-based):
/// `min(base_delay * 2^retry_index, max_delay)`. Pure, O(1), overflow-safe.
#[must_use]
pub fn process_down_retry_delay(
    retry_index: usize,
    base_delay: Duration,
    max_delay: Duration,
) -> Duration {
    let shift = u32::try_from(retry_index.min(30)).unwrap_or(30);
    let factor = 1_u32.checked_shl(shift).unwrap_or(u32::MAX);
    base_delay.saturating_mul(factor).min(max_delay)
}

/// Runs `attempt` up to `max_attempts.max(1)` times with bounded exponential
/// backoff (`base_delay` doubling up to `max_delay`) so a transient QuestDB
/// boot outage never drops a crash-downtime `feed_gap_audit` row (Wave-32 F-5).
/// Returns `Ok(attempts_used)` on success or `Err((attempts_used, last_err))`
/// once retries are exhausted.
pub async fn retry_process_down_write<F, Fut>(
    max_attempts: usize,
    base_delay: Duration,
    max_delay: Duration,
    mut attempt: F,
) -> Result<usize, (usize, anyhow::Error)>
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let total = max_attempts.max(1);
    let mut last_err: Option<anyhow::Error> = None;
    for idx in 0..total {
        let attempt_num = idx + 1;
        match attempt(attempt_num).await {
            Ok(()) => return Ok(attempt_num),
            Err(err) => {
                last_err = Some(err);
                if attempt_num < total {
                    let delay = process_down_retry_delay(idx, base_delay, max_delay);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
    }
    Err((
        total,
        last_err.unwrap_or_else(|| anyhow::anyhow!("process_down write failed without error")),
    ))
}

/// Writes one `FeedGapRow` to QuestDB `feed_gap_audit` with bounded retry and
/// fresh table-ensure + writer creation on each attempt (Wave-32 F-5).
pub async fn write_process_down_row_with_retry(
    questdb: &QuestDbConfig,
    row: &FeedGapRow,
    max_attempts: usize,
    base_delay: Duration,
    max_delay: Duration,
) -> Result<usize, (usize, anyhow::Error)> {
    use tickvault_storage::feed_gap_audit_persistence::{
        FeedGapAuditWriter, ensure_feed_gap_audit_table,
    };
    let total = max_attempts.max(1);
    retry_process_down_write(total, base_delay, max_delay, |attempt| async move {
        // A refusal is logged there; the gap consumer owns the re-run.
        let _ = ensure_feed_gap_audit_table(questdb).await;
        let mut writer = FeedGapAuditWriter::new(questdb);
        let res = writer
            .append_row(row)
            .and_then(|()| crate::order_observability::blocking_flush(|| writer.flush()));
        if let Err(ref err) = res
            && attempt < total
        {
            warn!(
                attempt,
                max_attempts = total,
                down_secs = row.down_secs(),
                ?err,
                "feed_gap_audit: transient failure writing boot downtime row; retrying"
            );
        }
        res
    })
    .await
}

async fn write_process_down_row(
    questdb: &QuestDbConfig,
    calendar: &TradingCalendar,
    previous_receipt_utc_nanos: Option<i64>,
    now_utc_nanos: &impl Fn() -> i64,
) -> Option<FeedGapRow> {
    let now = now_utc_nanos();
    let today = ist_date_of(now.saturating_add(IST_UTC_OFFSET_NANOS));
    let session = today.and_then(|d| session_window_nanos(calendar, d));
    let row = process_down_gap_row(previous_receipt_utc_nanos, now, session)?;
    write_down_row(questdb, &row).await;
    Some(row)
}

/// Writes one downtime row with the bounded retry and logs the outcome.
async fn write_down_row(questdb: &QuestDbConfig, row: &FeedGapRow) {
    match write_process_down_row_with_retry(
        questdb,
        row,
        PROCESS_DOWN_WRITE_MAX_ATTEMPTS,
        PROCESS_DOWN_WRITE_BASE_DELAY,
        PROCESS_DOWN_WRITE_MAX_DELAY,
    )
    .await
    {
        Ok(attempts) => info!(
            attempts,
            down_secs = row.down_secs(),
            reason = row.reason,
            connection_index = row.connection_index,
            "feed_gap_audit: downtime around this boot was recorded"
        ),
        Err((attempts, err)) => {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                stage = "process_down_gap_row",
                attempts,
                down_secs = row.down_secs(),
                reason = row.reason,
                connection_index = row.connection_index,
                ?err,
                "feed_gap_audit: a downtime row for this boot was not written after retries"
            );
            count_given_up_rows(FEED_GAP_AUDIT_TABLE, 1);
        }
    }
}

fn day_start_ist_nanos(day: NaiveDate) -> i64 {
    day.and_hms_opt(0, 0, 0)
        .map_or(0, |dt| dt.and_utc().timestamp())
        .saturating_mul(NANOS_PER_SEC)
}

/// Selects `(target_day, target_session_secs)` for one iteration of
/// `run_daily_checks` (Wave 48 RT2 #6): before `07:30 IST`, targets the
/// previous session day `D` whenever `last_checked_day != Some(D)` — even
/// after `00:04 D+1` when `secs_until_check_for_day` is already `None` —
/// so a post-midnight winter restart enters the `day_has_no_row` catch-up
/// branch for `D`, and moves to `today` once `last_checked_day == Some(D)`.
/// Pure, O(1).
#[must_use]
pub fn conservation_loop_target(
    calendar: &TradingCalendar,
    today: NaiveDate,
    now_sod: u32,
    last_checked_day: Option<NaiveDate>,
) -> (NaiveDate, u32) {
    let (session_day, session_secs) = conservation_session_day_and_secs(today, now_sod);
    if session_day != today
        && last_checked_day != Some(session_day)
        && calendar.is_session_day(session_day)
    {
        (session_day, session_secs)
    } else {
        (today, now_sod)
    }
}

async fn run_daily_checks(
    questdb: &QuestDbConfig,
    calendar: &TradingCalendar,
    process_start_ist_nanos: i64,
    now_utc_nanos: &impl Fn() -> i64,
) {
    use tickvault_storage::audit_spill::{AuditSpillTable, spawn_audit_spill_drain_once};
    use tickvault_storage::tick_conservation_audit_persistence::ensure_tick_conservation_audit_table;
    spawn_audit_spill_drain_once(AuditSpillTable::TickConservationAudit, questdb);
    ensure_tick_conservation_audit_table(questdb).await;
    let mut last_checked_day: Option<NaiveDate> = None;
    loop {
        let now_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
        let today = ist_date_of(now_ist);
        let now_sod = secs_of_day(now_ist);
        let target =
            today.map(|t| conservation_loop_target(calendar, t, now_sod, last_checked_day));
        // A session day, Muhurat included (operator Quote 49): before B3
        // this read `is_trading_day`, so a Muhurat session on a weekend or a
        // holiday, whose ticks the ledger counts, got no row at all.
        let target_day = target.map(|(d, _)| d);
        let session_day = target_day.is_some_and(|d| calendar.is_session_day(d));
        let wait_opt = target.and_then(|(d, s)| secs_until_check_for_day(calendar, d, s));
        if let (true, Some(day), Some(wait)) = (session_day, target_day, wait_opt) {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            let day_nanos = day_start_ist_nanos(day);
            COUNT_PENDING.store(true, Ordering::Release);
            let reason = run_one_check(
                questdb,
                day,
                day_nanos,
                process_start_ist_nanos,
                now_utc_nanos,
            )
            .await;
            recheck_until_answered(
                questdb,
                calendar,
                day,
                day_nanos,
                process_start_ist_nanos,
                now_utc_nanos,
                reason,
            )
            .await;
            COUNT_PENDING.store(false, Ordering::Release);
            last_checked_day = Some(day);
        } else if let (true, Some(day)) = (session_day, target_day)
            && last_checked_day != Some(day)
        {
            if restart_rows::day_has_no_row(questdb, day).await {
                // Started after the check time with no row for the day.
                run_one_check(
                    questdb,
                    day,
                    day_start_ist_nanos(day),
                    process_start_ist_nanos,
                    now_utc_nanos,
                )
                .await;
            }
            last_checked_day = Some(day);
        }
        // Retry or post-MCX winter checks can run past midnight. Begin the new
        // day's scheduling immediately when the calendar date moved.
        let now_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
        if ist_date_of(now_ist) != target_day {
            continue;
        }
        let to_midnight = NANOS_PER_DAY - now_ist.rem_euclid(NANOS_PER_DAY);
        let secs = u64::try_from(to_midnight / NANOS_PER_SEC).unwrap_or(0) + 5;
        tokio::time::sleep(Duration::from_secs(secs)).await;
    }
}

/// Archived partition metadata combines all feeds. Retain the observed hot
/// count, but make no full-day comparison when the Dhan share is unknown.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ArchiveCoverage {
    HotOnly,
    VerifiedPartition,
    Unknown,
}

const ARCHIVE_AUDIT_APPLIED_SQL: &str = "select count() from wal_tables() \
    where name = 'partition_archive_audit' and suspended = false and writerTxn = sequencerTxn";

const DESTINATION_WAL_SQL: &str = "select name, suspended, writerTxn, sequencerTxn \
    from wal_tables() where name in ('ticks','tick_quotes')";

/// Each position is meaningful only for its named destination. Missing or
/// duplicate rows, a suspended writer (even with equal transactions), lag or
/// an invalid response cannot establish that an acknowledged row is visible.
fn applied_positions(body: &str) -> Option<[i64; 2]> {
    let json: serde_json::Value = serde_json::from_str(body).ok()?;
    if json.get("error").is_some() || json.get("count").is_some_and(|n| n.as_u64() != Some(2)) {
        return None;
    }
    let (rows, skipped) =
        tickvault_storage::wal_suspension_watcher::parse_wal_tables_response(&json).ok()?;
    if skipped != 0 || rows.len() != TICK_COUNT_TABLES.len() {
        return None;
    }
    let mut positions = [None; 2];
    for row in rows {
        let slot = TICK_COUNT_TABLES
            .iter()
            .position(|&name| name == row.name)?;
        let applied = row.writer_txn?;
        if row.suspended
            || applied < 0
            || Some(applied) != row.sequencer_txn
            || positions[slot].replace(applied).is_some()
        {
            return None;
        }
    }
    Some([positions[0]?, positions[1]?])
}

/// The applied WAL position of both tick tables, or `None` when either one is
/// lagging, suspended, missing or unreadable. The daily scorecard reads it
/// before its counts too.
// TEST-EXEMPT: one QuestDB read; `applied_positions`, which judges the answer, is tested
pub(crate) async fn destination_positions(questdb: &QuestDbConfig) -> Option<[i64; 2]> {
    applied_positions(&read_query(DESTINATION_WAL_SQL, questdb).await?)
}

fn archive_marker_sql(day: NaiveDate) -> String {
    // The partition name identifies its trading date. The audit timestamp is
    // when it was copied, potentially on a later day. A verified receipt
    // precedes DROP even if the subsequent dropped receipt fails to land.
    format!(
        "select count() from (select partition_name from partition_archive_audit \
        where ts >= '{day}T00:00:00.000000Z' and table_name in ('ticks','tick_quotes') \
        and partition_name like '{day}%' and outcome in ('verified','dropped') limit 1)"
    )
}

/// Called AFTER the hot counts. For a partition removed before those reads,
/// the archiver had already flushed its verified receipt before DROP. First
/// establish that such receipts are query-visible, then look them up. A
/// subsequent unrelated drop cannot invalidate a previously read hot count.
async fn archive_coverage(day: NaiveDate, questdb: &QuestDbConfig) -> ArchiveCoverage {
    if read_count(ARCHIVE_AUDIT_APPLIED_SQL, questdb).await != Some(1) {
        return ArchiveCoverage::Unknown;
    }
    match read_count(&archive_marker_sql(day), questdb).await {
        Some(0) => ArchiveCoverage::HotOnly,
        Some(1) => ArchiveCoverage::VerifiedPartition,
        _ => ArchiveCoverage::Unknown,
    }
}

/// Tick rows of `day` that disk pressure copied to the cold bucket and then
/// dropped here, from the archive receipts; 0 when nothing was archived, `None`
/// when the receipts cannot be read or do not add up. The daily scorecard adds
/// them to its count. Read it AFTER the hot counts (see [`archive_coverage`]).
pub(crate) async fn rows_dropped_after_archive(
    day: NaiveDate,
    questdb: &QuestDbConfig,
) -> Option<u64> {
    match archive_coverage(day, questdb).await {
        ArchiveCoverage::HotOnly => Some(0),
        ArchiveCoverage::VerifiedPartition => archived_rows::moved_rows(day, questdb).await,
        ArchiveCoverage::Unknown => None,
    }
}

// More cold Dhan rows can only increase the database side. An already
// observed hot excess remains an independently demonstrated mismatch.
fn needs_storage_evidence(i: ConservationInputs) -> bool {
    i.full_coverage && i.db_rows.is_some_and(|hot| hot <= i.accepted_rows)
}

fn classify_coverage(
    i: ConservationInputs,
    archive: ArchiveCoverage,
) -> (ConservationVerdict, &'static str) {
    // Preserve failed count reads and partial-process coverage. Their raw
    // fields already explain why a whole-day comparison was impossible.
    if needs_storage_evidence(i) {
        match archive {
            ArchiveCoverage::VerifiedPartition => {
                return (ConservationVerdict::Unverified, "archived_partition");
            }
            ArchiveCoverage::Unknown => {
                return (ConservationVerdict::Unverified, "archive_coverage_unknown");
            }
            ArchiveCoverage::HotOnly => {}
        }
    }
    classify(i)
}

/// The day's rows across [`TICK_COUNT_TABLES`]. `None` when any one count
/// cannot be read: a sum missing a table would read as a shortfall.
async fn read_tick_count(day: NaiveDate, questdb: &QuestDbConfig) -> Option<u64> {
    let mut total = 0_u64;
    for table in TICK_COUNT_TABLES {
        total = total.checked_add(read_count(&tick_count_sql(table, day), questdb).await?)?;
    }
    Some(total)
}

async fn read_count(sql: &str, questdb: &QuestDbConfig) -> Option<u64> {
    let body = read_query(sql, questdb).await?;
    crate::feed_scoreboard_boot::parse_questdb_count(&body).and_then(|n| u64::try_from(n).ok())
}

async fn read_query(sql: &str, questdb: &QuestDbConfig) -> Option<String> {
    let client =
        tickvault_storage::http_client::build_probe_client(TICK_COUNT_QUERY_TIMEOUT_SECS).ok()?;
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let resp = tokio::time::timeout(
        Duration::from_secs(TICK_COUNT_QUERY_TIMEOUT_SECS),
        client.get(&url).query(&[("query", sql)]).send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.text().await.ok()
}

/// The day's accepted rows less the `tick_quotes` rows the writer left in the
/// raw recording only (Quote 68 step 5). O(1).
fn rows_the_database_should_hold(ledger: &TickConservationLedger, day: i64) -> u64 {
    ledger
        .accepted_rows_on(day)
        .saturating_sub(ledger.kept_in_raw_rows_on(day))
}

/// What the reads of one look ended with.
struct Compared {
    inputs: ConservationInputs,
    verdict: ConservationVerdict,
    reason: &'static str,
    reads: u32,
}

/// Whether `reason` says the database (or its archive record) could not be
/// read as it stands, so a later look can still judge the day. Pure, O(1).
fn waits_for_database(reason: &str) -> bool {
    matches!(
        reason,
        "count_unreadable"
            | "destination_wal_unverified"
            | "admissions_changed"
            | "archive_coverage_unknown"
    )
}

/// One look at `day`, written and logged. Returns why it ended as it did.
async fn run_one_check(
    questdb: &QuestDbConfig,
    day: NaiveDate,
    day_ist_nanos: i64,
    process_start_ist_nanos: i64,
    now_utc_nanos: &impl Fn() -> i64,
) -> &'static str {
    let look = compare(questdb, day, day_ist_nanos, process_start_ist_nanos).await;
    let reason = look.reason;
    record(
        questdb,
        look,
        day_ist_nanos,
        process_start_ist_nanos,
        now_utc_nanos,
    )
    .await;
    reason
}

/// Looks again while the day still waits for the database, and writes the
/// first look that no longer does. This process alone holds the exact accepted
/// count, so a day it gives up on is never compared again. A few queries every
/// [`TICK_CONSERVATION_RECHECK_SPACING_SECS`] on the daily task.
async fn recheck_until_answered(
    questdb: &QuestDbConfig,
    calendar: &TradingCalendar,
    day: NaiveDate,
    day_ist_nanos: i64,
    process_start_ist_nanos: i64,
    now_utc_nanos: &impl Fn() -> i64,
    mut reason: &'static str,
) {
    let cutoff_secs = recheck_cutoff_secs_for_day_with(
        calendar,
        day,
        tickvault_common::market_hours::mcx_subscription_enabled(),
    );
    let spacing_u32 = u32::try_from(TICK_CONSERVATION_RECHECK_SPACING_SECS).unwrap_or(u32::MAX);
    while waits_for_database(reason) {
        let before_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
        let fits_before_cutoff = ist_date_of(before_ist).is_some_and(|now_date| {
            recheck_still_in_window(
                day,
                now_date,
                secs_of_day(before_ist),
                spacing_u32,
                cutoff_secs,
            )
        });
        if !fits_before_cutoff {
            warn!(
                %day,
                reason,
                cutoff_secs,
                "tick conservation: the database could not be counted before the daily cutoff; \
                 the day stays unverified"
            );
            return;
        }
        tokio::time::sleep(Duration::from_secs(TICK_CONSERVATION_RECHECK_SPACING_SECS)).await;
        let now_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
        let still_in_window = ist_date_of(now_ist).is_some_and(|now_date| {
            recheck_still_in_window(day, now_date, secs_of_day(now_ist), 0, cutoff_secs)
        });
        if !still_in_window {
            warn!(
                %day,
                reason,
                cutoff_secs,
                "tick conservation: the database could not be counted through the daily cutoff; \
                 the day stays unverified"
            );
            return;
        }
        let look = compare(questdb, day, day_ist_nanos, process_start_ist_nanos).await;
        reason = look.reason;
        if !waits_for_database(reason) {
            record(
                questdb,
                look,
                day_ist_nanos,
                process_start_ist_nanos,
                now_utc_nanos,
            )
            .await;
        }
    }
}

/// Reads and judges the day, at most [`TICK_CONSERVATION_MAX_READS`] times.
async fn compare(
    questdb: &QuestDbConfig,
    day: NaiveDate,
    day_ist_nanos: i64,
    process_start_ist_nanos: i64,
) -> Compared {
    let ledger = tickvault_storage::tick_conservation_ledger::ledger();
    let ledger_day = TickConservationLedger::ist_day_of(day_ist_nanos);
    let full_coverage = process_covers_day(process_start_ist_nanos, day_ist_nanos);
    let mut reads = 0_u32;
    loop {
        reads += 1;
        let accepted_rows = rows_the_database_should_hold(ledger, ledger_day);
        let not_landed_rows = ledger.rows_not_landed();
        let before = if full_coverage {
            destination_positions(questdb).await
        } else {
            None
        };
        let mut inputs = ConservationInputs {
            accepted_rows,
            not_landed_rows,
            db_rows: read_tick_count(day, questdb).await,
            full_coverage,
        };
        // Keep the original numerator as evidence. If a later admission
        // could already be in either count, even a hot excess is ambiguous.
        let moving_admissions = full_coverage
            && inputs.db_rows.is_some()
            && rows_the_database_should_hold(ledger, ledger_day) != accepted_rows;
        let (verdict, reason) = if moving_admissions {
            (ConservationVerdict::Unverified, "admissions_changed")
        } else if needs_storage_evidence(inputs) {
            // The two counts are separate reads. A later healthy WAL cannot
            // certify an earlier stale read. Require both positions to be
            // applied before, and identical after, these reads.
            if before.is_some() && destination_positions(questdb).await == before {
                let coverage = archive_coverage(day, questdb).await;
                let moved = if coverage == ArchiveCoverage::VerifiedPartition {
                    archived_rows::moved_rows(day, questdb).await
                } else {
                    None
                };
                // A drop between the count and the receipts would count its
                // rows twice, so the tables must still stand where they were.
                let unmoved = moved.is_some() && destination_positions(questdb).await == before;
                match (inputs.db_rows, moved) {
                    (Some(hot), Some(moved)) if unmoved => {
                        inputs.db_rows = hot.checked_add(moved);
                        archived_rows::classify_with_archive(inputs)
                    }
                    _ => classify_coverage(inputs, coverage),
                }
            } else {
                (
                    ConservationVerdict::Unverified,
                    "destination_wal_unverified",
                )
            }
        } else {
            classify(inputs)
        };
        let settled = reason == "archived_partition"
            || matches!(
                verdict,
                ConservationVerdict::Match | ConservationVerdict::Partial
            )
            || reason == "no_rows";
        if settled || reads >= TICK_CONSERVATION_MAX_READS {
            return Compared {
                inputs,
                verdict,
                reason,
                reads,
            };
        }
        tokio::time::sleep(Duration::from_secs(TICK_CONSERVATION_READ_SPACING_SECS)).await;
    }
}

/// Writes one look's row and logs its verdict.
async fn record(
    questdb: &QuestDbConfig,
    look: Compared,
    day_ist_nanos: i64,
    process_start_ist_nanos: i64,
    now_utc_nanos: &impl Fn() -> i64,
) {
    let Compared {
        inputs,
        verdict,
        reason,
        reads,
    } = look;
    let ledger = tickvault_storage::tick_conservation_ledger::ledger();
    let ledger_day = TickConservationLedger::ist_day_of(day_ist_nanos);
    let checked_at = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
    let row = TickConservationRow {
        checked_at_ist_nanos: checked_at,
        day_ist_nanos,
        feed: Feed::Dhan,
        verdict: verdict.as_str(),
        reason,
        accepted_rows: i64::try_from(inputs.accepted_rows).unwrap_or(i64::MAX),
        db_tick_rows: inputs
            .db_rows
            .map_or(-1, |n| i64::try_from(n).unwrap_or(i64::MAX)),
        not_landed_rows: i64::try_from(inputs.not_landed_rows).unwrap_or(i64::MAX),
        count_reads: i64::from(reads),
        process_start_ist_nanos,
        decode: tickvault_storage::decode_day_tally::decode_day_tally().counts_on(ledger_day),
    };
    report(&row, inputs);
    let kept_in_raw_rows = ledger.kept_in_raw_rows_on(ledger_day);
    if kept_in_raw_rows > 0 {
        info!(
            kept_in_raw_rows,
            "tick conservation: these repeat-quote rows are in the raw recording only, so \
             they are not counted against the database"
        );
    }
    let retry_window = receipt_retry_window(day_ist_nanos, checked_at);
    persist(&row, retry_window, |receipt| {
        write_or_queue_tick_conservation_row(questdb, receipt)
    })
    .await;
}

/// Logs the verdict: a coded `error!` on `mismatch` (log only), a `warn!` on
/// `unverified`, `info!` otherwise.
fn report(row: &TickConservationRow, inputs: ConservationInputs) {
    match row.verdict {
        "mismatch" => error!(
            code = ErrorCode::TickConserve01DailyMismatch.code_str(),
            reason = row.reason,
            accepted_rows = inputs.accepted_rows,
            db_tick_rows = row.db_tick_rows,
            not_landed_rows = inputs.not_landed_rows,
            shortfall = row.shortfall(),
            count_reads = row.count_reads,
            "TICK-CONSERVE-01: accepted buffer writes and stored trade and quote rows differ. \
             Compare capture keys to distinguish repeated writes from missing rows"
        ),
        "unverified" => warn!(
            reason = row.reason,
            accepted_rows = inputs.accepted_rows,
            db_tick_rows = row.db_tick_rows,
            not_landed_rows = inputs.not_landed_rows,
            count_reads = row.count_reads,
            "tick conservation: today's accepted and stored counts could not be confirmed"
        ),
        _ => info!(
            verdict = row.verdict,
            reason = row.reason,
            accepted_rows = inputs.accepted_rows,
            db_tick_rows = row.db_tick_rows,
            not_landed_rows = inputs.not_landed_rows,
            "tick conservation: daily check done"
        ),
    }
}

// A delayed check still gets an immediate write, even if its audited day has ended.
fn receipt_retry_window(day: i64, checked_at: i64) -> Duration {
    if day.div_euclid(NANOS_PER_DAY) == checked_at.div_euclid(NANOS_PER_DAY) {
        Duration::from_nanos((NANOS_PER_DAY - checked_at.rem_euclid(NANOS_PER_DAY)).unsigned_abs())
    } else {
        Duration::ZERO
    }
}

/// Keep the original receipt for another attempt when both durable paths refuse it.
/// Waiting happens on the daily audit task, outside the feed and dashboard paths.
async fn persist<'a, F>(
    row: &'a TickConservationRow,
    retry_window: Duration,
    mut write: impl FnMut(&'a TickConservationRow) -> F,
) where
    F: std::future::Future<Output = anyhow::Result<AuditReceiptWrite>>,
{
    let deadline = tokio::time::Instant::now() + retry_window;
    let result = match write(row).await {
        Ok(result) => result,
        Err(err) => {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                stage = "tick_conservation_audit_write",
                ?row,
                ?err,
                "daily receipt has no confirmed durable copy; keeping it in memory for retry until IST midnight"
            );
            let interval = Duration::from_secs(
                tickvault_storage::audit_spill::AUDIT_SPILL_DRAIN_INTERVAL_SECS,
            );
            let result = loop {
                let next_attempt = tokio::time::Instant::now() + interval;
                tokio::time::sleep_until(next_attempt.min(deadline)).await;
                if tokio::time::Instant::now() >= deadline {
                    error!(
                        code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                        stage = "tick_conservation_audit_retry_expired",
                        ?row,
                        "daily receipt retry window ended with no confirmed database or journal copy"
                    );
                    count_given_up_rows(TICK_CONSERVATION_AUDIT_TABLE, 1);
                    return;
                }
                // A write already in flight can have published its journal. Let it
                // report the outcome even if the audited day ends during the request.
                match write(row).await {
                    Ok(result) => break result,
                    Err(err) => {
                        tracing::debug!(?err, "daily receipt retry still has no confirmed copy")
                    }
                }
            };
            info!(
                ?result,
                ?row,
                "daily receipt recovered after a failed write"
            );
            result
        }
    };
    if result == AuditReceiptWrite::QueuedForReplay {
        warn!(
            code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
            stage = "tick_conservation_audit_queued",
            ?row,
            "tick conservation receipt queued on disk; database delivery unconfirmed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::ws_event_types::WsType;

    #[tokio::test(start_paused = true)]
    async fn test_persist_reoffers_original_receipt_only_while_both_durable_paths_fail() {
        let row = TickConservationRow {
            checked_at_ist_nanos: DAY + 100,
            day_ist_nanos: DAY,
            feed: Feed::Dhan,
            verdict: "mismatch",
            reason: "unexplained_shortfall",
            accepted_rows: 4,
            db_tick_rows: 2,
            not_landed_rows: 0,
            count_reads: 3,
            process_start_ist_nanos: DAY,
            decode: Default::default(),
        };
        let interval = tickvault_storage::audit_spill::AUDIT_SPILL_DRAIN_INTERVAL_SECS;
        for target in [
            AuditReceiptWrite::Acknowledged,
            AuditReceiptWrite::QueuedForReplay,
        ] {
            for failures in [0, 2] {
                let mut calls = 0;
                let started = tokio::time::Instant::now();
                persist(&row, Duration::from_secs(3 * interval), |receipt| {
                    assert!(std::ptr::eq(receipt, &row));
                    calls += 1;
                    std::future::ready(if calls <= failures {
                        Err(anyhow::anyhow!("database and journal unavailable"))
                    } else {
                        Ok(target)
                    })
                })
                .await;
                assert_eq!(calls, failures + 1);
                assert_eq!(started.elapsed(), Duration::from_secs(failures * interval));
            }
        }
        assert_eq!(
            receipt_retry_window(DAY, DAY + NANOS_PER_DAY + 1),
            Duration::ZERO
        );
        assert_eq!(
            receipt_retry_window(DAY, DAY + NANOS_PER_DAY - 23),
            Duration::from_nanos(23)
        );
        let calls = std::cell::Cell::new(0);
        let finished = std::cell::Cell::new(false);
        persist(&row, Duration::from_secs(interval + 1), |_| async {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                return Err(anyhow::anyhow!("both refused"));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            finished.set(true);
            Ok(AuditReceiptWrite::QueuedForReplay)
        })
        .await;
        assert!(
            finished.get(),
            "an attempt started before midnight finished"
        );
        assert_eq!(calls.get(), 2);
        let mut late_calls = 0;
        persist(&row, Duration::ZERO, |_| {
            late_calls += 1;
            std::future::ready(Err(anyhow::anyhow!("prior-day check")))
        })
        .await;
        assert_eq!(late_calls, 1);
        let mut calls = 0;
        let window = Duration::from_secs(2 * interval + 1);
        let started = tokio::time::Instant::now();
        persist(&row, window, |receipt| {
            assert!(std::ptr::eq(receipt, &row));
            calls += 1;
            std::future::ready(Err(anyhow::anyhow!("persistent dual failure")))
        })
        .await;
        assert_eq!(calls, 3);
        assert_eq!(started.elapsed(), window);
    }

    /// 2026-10-26 00:00 IST, in IST-epoch nanos.
    const DAY: i64 = 1_792_972_800_000_000_000;

    fn at(secs_of_day: i64) -> i64 {
        DAY + secs_of_day * NANOS_PER_SEC
    }

    /// The regular session, 09:15 to 15:45 IST.
    const REGULAR: Option<(i64, i64)> = Some((MARKET_OPEN_IST_NANOS, MARKET_CLOSE_IST_NANOS));

    /// A calendar with one Muhurat Sunday (2026-11-08, 14:05 to 15:40, the
    /// session `config/base.toml` carries), one Muhurat date with no
    /// published times (2026-11-15) and one weekday holiday (2026-11-09).
    fn muhurat_calendar() -> TradingCalendar {
        use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
        let cfg = TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: "2026-11-09".to_owned(),
                name: "a weekday holiday".to_owned(),
            }],
            muhurat_trading_dates: vec![
                MuhuratTradingEntry {
                    date: "2026-11-08".to_owned(),
                    name: "Muhurat".to_owned(),
                    session_start_ist: "14:05".to_owned(),
                    session_end_ist: "15:40".to_owned(),
                },
                MuhuratTradingEntry {
                    date: "2026-11-15".to_owned(),
                    name: "Muhurat, times not published".to_owned(),
                    session_start_ist: String::new(),
                    session_end_ist: String::new(),
                },
            ],
            nse_mock_trading_dates: Vec::new(),
        };
        TradingCalendar::from_config(&cfg).expect("calendar builds")
    }

    /// Regression: 2026-11-13 (B3 review). The downtime row was gated on
    /// `is_trading_day`, which is false for a Muhurat session on a weekend,
    /// and used the fixed 09:15 to 15:40 window. A Muhurat date now reads
    /// its own published window; a holiday and an unpublished Muhurat read
    /// no session.
    #[test]
    fn test_session_window_nanos_reads_the_muhurat_window() {
        let cal = muhurat_calendar();
        let d = |y, m, dd| NaiveDate::from_ymd_opt(y, m, dd).expect("date");
        assert_eq!(
            session_window_nanos(&cal, d(2026, 11, 10)),
            Some((MARKET_OPEN_IST_NANOS, (23 * 3600 + 55 * 60) * NANOS_PER_SEC)),
            "winter regular trading day extends through 23:55 IST MCX close"
        );
        assert_eq!(
            session_window_nanos(&cal, d(2026, 6, 15)),
            Some((MARKET_OPEN_IST_NANOS, (23 * 3600 + 30 * 60) * NANOS_PER_SEC)),
            "summer regular trading day extends through 23:30 IST MCX close"
        );
        assert_eq!(
            session_window_nanos(&cal, d(2026, 11, 8)),
            Some((
                (14 * 3600 + 5 * 60) * NANOS_PER_SEC,
                (15 * 3600 + 40 * 60) * NANOS_PER_SEC
            )),
            "the Muhurat Sunday reads its published window"
        );
        assert_eq!(session_window_nanos(&cal, d(2026, 11, 9)), None, "holiday");
        assert_eq!(
            session_window_nanos(&cal, d(2026, 11, 14)),
            None,
            "Saturday"
        );
        assert_eq!(
            session_window_nanos(&cal, d(2026, 11, 15)),
            None,
            "a Muhurat date with no published times has no window"
        );
    }

    /// The Muhurat window decides the downtime row: a restart at 15:00 after
    /// a frame at 13:00 starts the gap at the 14:05 open (3,300 s), never at
    /// 09:15, and a restart before 14:05 writes nothing.
    #[test]
    fn test_process_down_gap_row_uses_the_muhurat_window() {
        let muhurat = Some((
            (14 * 3600 + 5 * 60) * NANOS_PER_SEC,
            (15 * 3600 + 40 * 60) * NANOS_PER_SEC,
        ));
        let prev = Some(utc(at(13 * 3600)));
        let row = process_down_gap_row(prev, utc(at(15 * 3600)), muhurat).expect("row");
        assert_eq!(row.gap_start_ist_nanos, at(14 * 3600 + 5 * 60));
        assert_eq!(row.down_secs(), 3_300);
        assert!(process_down_gap_row(prev, utc(at(11 * 3600)), muhurat).is_none());
    }

    fn inputs(accepted: u64, not_landed: u64, db: Option<u64>) -> ConservationInputs {
        ConservationInputs {
            accepted_rows: accepted,
            not_landed_rows: not_landed,
            db_rows: db,
            full_coverage: true,
        }
    }

    /// Quote 68 step 5: rows left in the raw recording on purpose are not a
    /// shortfall, and a real one still is.
    #[test]
    fn test_rows_kept_in_the_raw_recording_are_not_expected_in_the_database() {
        let ledger = TickConservationLedger::new();
        let ts = 20_815_i64 * NANOS_PER_DAY;
        let day = TickConservationLedger::ist_day_of(ts);
        for _ in 0..10 {
            ledger.note_row_appended(ts);
        }
        assert_eq!(rows_the_database_should_hold(&ledger, day), 10);
        for _ in 0..4 {
            ledger.note_row_kept_in_raw(ts);
        }
        let expected = rows_the_database_should_hold(&ledger, day);
        assert_eq!(expected, 6);
        assert_eq!(
            classify(inputs(expected, 0, Some(6))),
            (ConservationVerdict::Match, "exact")
        );
        assert_eq!(
            classify(inputs(expected, 0, Some(5))).0,
            ConservationVerdict::Mismatch
        );
    }

    #[test]
    fn test_classify_exact_match() {
        assert_eq!(
            classify(inputs(1_000, 0, Some(1_000))),
            (ConservationVerdict::Match, "exact")
        );
    }

    #[test]
    fn applied_positions_requires_two_distinct_healthy_destinations() {
        use serde_json::json;
        let response = |rows: serde_json::Value| {
            json!({
            "columns": [{"name":"name"}, {"name":"suspended"}, {"name":"writerTxn"}, {"name":"sequencerTxn"}],
            "dataset": rows
        }).to_string()
        };
        let tick = json!(["ticks", false, 3, 3]);
        let quote = json!(["tick_quotes", false, 5, 5]);
        assert_eq!(
            applied_positions(&response(json!([quote, tick]))),
            Some([3, 5])
        );
        for rows in [
            json!([]),
            json!([tick]),
            json!([tick, tick]),
            json!([quote, quote]),
            json!([tick, quote, quote]),
            json!([tick, ["other", false, 3, 3]]),
            json!([tick, ["tick_quotes", true, 5, 5]]),
            json!([tick, ["tick_quotes", false, 5, 6]]),
            json!([tick, ["tick_quotes", false, -1, -1]]),
            json!([quote, ["ticks", false, null, 3]]),
            json!([null, tick]),
        ] {
            assert_eq!(applied_positions(&response(rows)), None);
        }
        for raw in [
            "{}",
            "not json",
            r#"{"count":1,"dataset":[]}"#,
            r#"{"error":"suspended"}"#,
        ] {
            assert_eq!(applied_positions(raw), None);
        }
    }

    #[test]
    fn archive_marker_uses_partition_date_and_covers_verified_before_drop() {
        let day = NaiveDate::from_ymd_opt(2026, 11, 26).unwrap();
        let sql = archive_marker_sql(day);
        assert!(sql.contains("table_name in ('ticks','tick_quotes')"));
        assert!(sql.contains("partition_name like '2026-11-26%'"));
        assert!(sql.contains("outcome in ('verified','dropped') limit 1"));
        // The audit time can be later than the partition day. A cap at
        // midnight or ts in '<day>' would hide next-day archive receipts.
        assert!(sql.contains("ts >= '2026-11-26T00:00:00.000000Z'"));
        assert!(!sql.contains("ts <") && !sql.contains("ts in"));
    }

    #[test]
    fn archive_state_changes_the_verdict_without_changing_the_hot_count() {
        for hot in [0, 98, 100] {
            let sample = inputs(100, 0, Some(hot));
            for (evidence, reason) in [
                (ArchiveCoverage::VerifiedPartition, "archived_partition"),
                (ArchiveCoverage::Unknown, "archive_coverage_unknown"),
            ] {
                assert_eq!(
                    classify_coverage(sample, evidence),
                    (ConservationVerdict::Unverified, reason)
                );
                assert_eq!(sample.db_rows, Some(hot));
            }
            assert_eq!(
                classify_coverage(sample, ArchiveCoverage::HotOnly),
                classify(sample)
            );
        }
        let excess = inputs(100, 0, Some(101));
        assert!(!needs_storage_evidence(excess));
        for archive in [
            ArchiveCoverage::VerifiedPartition,
            ArchiveCoverage::Unknown,
            ArchiveCoverage::HotOnly,
        ] {
            assert_eq!(
                classify_coverage(excess, archive),
                (ConservationVerdict::Mismatch, "extra_db_rows")
            );
        }
        let partial = ConservationInputs {
            full_coverage: false,
            ..inputs(100, 0, Some(12))
        };
        for evidence in [
            ArchiveCoverage::VerifiedPartition,
            ArchiveCoverage::Unknown,
            ArchiveCoverage::HotOnly,
        ] {
            assert_eq!(classify_coverage(partial, evidence), classify(partial));
            assert_eq!(
                classify_coverage(inputs(100, 0, None), evidence),
                (ConservationVerdict::Unverified, "count_unreadable")
            );
        }
    }

    #[test]
    fn test_classify_shortfall_within_counted_losses_is_unverified() {
        for (accepted, not_landed, db) in [(1_000, 40, 960), (1_000, 40, 999), (100, 100, 0)] {
            assert_eq!(
                classify(inputs(accepted, not_landed, Some(db))),
                (ConservationVerdict::Unverified, "within_counted_losses")
            );
        }
        assert_eq!(
            classify(inputs(1_000, 40, Some(1_000))),
            (ConservationVerdict::Match, "exact")
        );
    }

    #[test]
    fn test_classify_unexplained_shortfall_is_mismatch() {
        assert_eq!(
            classify(inputs(1_000, 39, Some(960))),
            (ConservationVerdict::Mismatch, "unexplained_shortfall")
        );
    }

    #[test]
    fn test_classify_extra_db_rows_is_mismatch() {
        assert_eq!(
            classify(inputs(1_000, 500, Some(1_001))),
            (ConservationVerdict::Mismatch, "extra_db_rows")
        );
    }

    #[test]
    fn test_classify_unreadable_count_is_unverified_never_mismatch() {
        for accepted in [0, 1, u64::MAX] {
            let (v, r) = classify(inputs(accepted, 0, None));
            assert_eq!(v, ConservationVerdict::Unverified);
            assert_eq!(r, "count_unreadable");
            let partial = ConservationInputs {
                full_coverage: false,
                ..inputs(accepted, 0, None)
            };
            assert_eq!(classify(partial).0, ConservationVerdict::Unverified);
        }
    }

    /// Only an answer the database could not give is looked for again; a
    /// judged day, an empty one and counted losses are not.
    #[test]
    fn test_waits_for_database_is_only_the_unanswered_reasons() {
        for (i, waits) in [
            (inputs(10, 0, None), true),
            (inputs(10, 0, Some(10)), false),
            (inputs(10, 0, Some(9)), false),
            (inputs(10, 1, Some(9)), false),
            (inputs(0, 0, Some(0)), false),
        ] {
            assert_eq!(waits_for_database(classify(i).1), waits, "{i:?}");
        }
        assert!(waits_for_database("destination_wal_unverified"));
        assert!(waits_for_database("admissions_changed"));
        assert!(!waits_for_database("archived_partition"));
        // The last look, its three reads included, ends before midnight.
        let longest = TICK_CONSERVATION_RECHECK_SPACING_SECS
            + u64::from(TICK_CONSERVATION_MAX_READS)
                * (TICK_CONSERVATION_READ_SPACING_SECS + 8 * TICK_COUNT_QUERY_TIMEOUT_SECS);
        assert!(u64::from(TICK_CONSERVATION_RECHECK_UNTIL_SECS_OF_DAY_IST) + longest < 86_400);
    }

    /// The evening WAL restart waits for today's count during post-NSE/Muhurat
    /// (< 16:40), post-MCX summer evening (>= 23:30), and winter cross-midnight
    /// (< 00:30), and releases past those cutoffs.
    #[test]
    fn test_recheck_settled_holds_the_restart_only_while_pending_and_before_1640() {
        let end = 16 * 3_600 + 40 * 60;
        assert!(!recheck_settled_with(true, 15 * 3_600 + 50 * 60));
        assert!(!recheck_settled_with(true, end - 1));
        assert!(recheck_settled_with(true, end));
        // Summer post-MCX evening holds while pending.
        assert!(!recheck_settled_with(true, 23 * 3_600 + 39 * 60));
        // Winter post-MCX cross-midnight holds until 00:30, releases at 00:30 and 02:00.
        assert!(!recheck_settled_with(true, 4 * 60));
        assert!(!recheck_settled_with(true, 29 * 60 + 59));
        assert!(recheck_settled_with(true, 30 * 60));
        assert!(recheck_settled_with(true, 2 * 3_600), "after midnight");
        assert!(recheck_settled_with(false, 16 * 3_600));
        assert!(recheck_settled_with(false, 4 * 60));
    }

    #[test]
    fn test_wave58_recheck_cutoff_and_window_scale_with_mcx_flag() {
        use tickvault_common::config::{MuhuratTradingEntry, TradingConfig};
        let cfg = TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: Vec::new(),
            muhurat_trading_dates: vec![MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Muhurat".to_owned(),
                session_start_ist: "18:15".to_owned(),
                session_end_ist: "19:15".to_owned(),
            }],
            nse_mock_trading_dates: Vec::new(),
        };
        let cal = TradingCalendar::from_config(&cfg).expect("calendar builds");
        let weekday = NaiveDate::from_ymd_opt(2026, 12, 30).expect("weekday");
        let muhurat = NaiveDate::from_ymd_opt(2026, 11, 8).expect("muhurat sunday");

        assert_eq!(
            TICK_CONSERVATION_RECHECK_UNTIL_NSE_SECS_IST,
            16 * 3_600 + 25 * 60
        );

        // Regular weekday with MCX paused (Quote 73 -> 16:30 IST EC2 stop):
        let nse_cutoff = recheck_cutoff_secs_for_day_with(&cal, weekday, false);
        assert_eq!(nse_cutoff, TICK_CONSERVATION_RECHECK_UNTIL_NSE_SECS_IST);
        let spacing = u32::try_from(TICK_CONSERVATION_RECHECK_SPACING_SECS).expect("spacing");
        // At 16:14 IST, next 10m recheck lands at 16:24 < 16:25 -> allowed.
        assert!(recheck_still_in_window(
            weekday,
            weekday,
            16 * 3_600 + 14 * 60,
            spacing,
            nse_cutoff
        ));
        // At 16:18 IST, next 10m recheck would land at 16:28 >= 16:25 -> stops & warns BEFORE 16:30 EC2 stop!
        assert!(!recheck_still_in_window(
            weekday,
            weekday,
            16 * 3_600 + 18 * 60,
            spacing,
            nse_cutoff
        ));

        // Muhurat evening under Quote 73 (18:15..19:15 -> check at 19:20) keeps bounded rechecks.
        let muhurat_cutoff = recheck_cutoff_secs_for_day_with(&cal, muhurat, false);
        assert_eq!(muhurat_cutoff, 19 * 3_600 + 55 * 60);
        assert!(recheck_still_in_window(
            muhurat,
            muhurat,
            19 * 3_600 + 24 * 60,
            spacing,
            muhurat_cutoff
        ));

        // MCX enabled -> 00:30 D+1 cutoff (88_200 s), covering cross-midnight winter checks.
        let mcx_cutoff = recheck_cutoff_secs_for_day_with(&cal, weekday, true);
        assert_eq!(mcx_cutoff, TICK_CONSERVATION_RECHECK_UNTIL_SESSION_SECS_IST);
        let next_day = weekday.succ_opt().expect("next");
        assert!(recheck_still_in_window(
            weekday,
            next_day,
            15 * 60,
            spacing,
            mcx_cutoff
        ));
        assert!(!recheck_still_in_window(
            weekday,
            next_day,
            21 * 60,
            spacing,
            mcx_cutoff
        ));
    }

    #[test]
    fn test_classify_zero_baseline_is_unverified_not_match() {
        assert_eq!(
            classify(inputs(0, 0, Some(0))),
            (ConservationVerdict::Unverified, "no_rows")
        );
    }

    #[test]
    fn test_classify_mid_day_process_is_partial_never_mismatch() {
        for db in [0, 10, 1_000_000] {
            let i = ConservationInputs {
                full_coverage: false,
                ..inputs(10, 0, Some(db))
            };
            assert_eq!(
                classify(i),
                (ConservationVerdict::Partial, "process_started_mid_day")
            );
        }
    }

    #[test]
    fn test_classify_extremes_do_not_overflow() {
        assert_eq!(
            classify(inputs(u64::MAX, u64::MAX, Some(0))).0,
            ConservationVerdict::Unverified
        );
        assert_eq!(
            classify(inputs(u64::MAX, 0, Some(0))).0,
            ConservationVerdict::Mismatch
        );
        assert_eq!(
            classify(inputs(0, 0, Some(u64::MAX))).0,
            ConservationVerdict::Mismatch
        );
    }

    #[test]
    fn test_verdict_labels_are_stable() {
        assert_eq!(ConservationVerdict::Match.as_str(), "match");
        assert_eq!(ConservationVerdict::Mismatch.as_str(), "mismatch");
        assert_eq!(ConservationVerdict::Unverified.as_str(), "unverified");
        assert_eq!(ConservationVerdict::Partial.as_str(), "partial");
    }

    #[test]
    fn test_process_covers_day_only_when_started_before_0900_same_day() {
        assert!(process_covers_day(at(8 * 3600 + 30 * 60), at(57_000)));
        assert!(!process_covers_day(at(9 * 3600), at(57_000)));
        assert!(!process_covers_day(at(11 * 3600), at(57_000)));
        // Started the day before: does not cover today.
        assert!(!process_covers_day(
            at(8 * 3600) - NANOS_PER_DAY,
            at(57_000)
        ));
    }

    #[test]
    fn test_secs_until_check() {
        assert_eq!(TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST, 57_000);
        assert_eq!(secs_until_check(0), Some(57_000));
        assert_eq!(secs_until_check(56_999), Some(1));
        assert_eq!(secs_until_check(57_000), None);
        assert_eq!(secs_until_check(86_399), None);
    }

    #[test]
    fn test_tick_count_sql_filters_day_and_feed() {
        let day = NaiveDate::from_ymd_opt(2026, 10, 26).expect("date");
        assert_eq!(
            tick_count_sql("ticks", day),
            "select count() from ticks where ts in '2026-10-26' and feed = 'dhan'"
        );
    }

    /// Regression (2026-10-27, plan item M5): the writer's ledger counts
    /// `tick_quotes` rows too, so the database side must count both tables or
    /// every quote row reads as a shortfall.
    #[test]
    fn test_regression_tick_count_reads_ticks_and_tick_quotes() {
        assert_eq!(TICK_COUNT_TABLES, ["ticks", "tick_quotes"]);
        let day = NaiveDate::from_ymd_opt(2026, 10, 27).expect("date");
        assert_eq!(
            tick_count_sql("tick_quotes", day),
            "select count() from tick_quotes where ts in '2026-10-27' and feed = 'dhan'"
        );
    }

    fn utc(ist_nanos: i64) -> i64 {
        ist_nanos - IST_UTC_OFFSET_NANOS
    }

    #[test]
    fn test_process_down_gap_row_inside_the_session() {
        let prev = utc(at(10 * 3600));
        let now = utc(at(10 * 3600 + 120));
        let row = process_down_gap_row(Some(prev), now, REGULAR).expect("row");
        assert_eq!(row.gap_start_ist_nanos, at(10 * 3600));
        assert_eq!(row.gap_end_ist_nanos, at(10 * 3600 + 120));
        assert_eq!(row.down_secs(), 120);
        assert_eq!(row.reason, "process_down");
        assert_eq!(row.connection_index, -1);
        assert_eq!(row.ws_type, WsType::MainFeed);
        assert_eq!(row.feed, Feed::Dhan);
        assert!(!row.open_at_shutdown);
    }

    #[test]
    fn test_process_down_gap_row_starts_at_the_open_for_an_older_frame() {
        let prev = utc(at(15 * 3600 + 45 * 60) - NANOS_PER_DAY); // yesterday's close
        let now = utc(at(9 * 3600 + 20 * 60));
        let row = process_down_gap_row(Some(prev), now, REGULAR).expect("row");
        assert_eq!(row.gap_start_ist_nanos, at(9 * 3600 + 15 * 60));
        assert_eq!(row.down_secs(), 300);
    }

    #[test]
    fn test_process_down_gap_row_none_outside_the_window_or_without_a_frame() {
        let prev = Some(utc(at(10 * 3600)));
        // Before 09:15, at 15:45 (exclusive close), and after.
        assert!(process_down_gap_row(prev, utc(at(9 * 3600 + 14 * 60)), REGULAR).is_none());
        assert!(process_down_gap_row(prev, utc(at(56_700)), REGULAR).is_none());
        assert!(process_down_gap_row(prev, utc(at(20 * 3600)), REGULAR).is_none());
        // No previous frame.
        assert!(process_down_gap_row(None, utc(at(11 * 3600)), REGULAR).is_none());
        // Holiday.
        assert!(process_down_gap_row(prev, utc(at(11 * 3600)), None).is_none());
    }

    #[test]
    fn test_process_down_gap_row_none_for_a_short_or_negative_gap() {
        let now = utc(at(11 * 3600));
        assert!(process_down_gap_row(Some(now - 5 * NANOS_PER_SEC), now, REGULAR).is_none());
        assert!(process_down_gap_row(Some(now + NANOS_PER_SEC), now, REGULAR).is_none());
        assert!(process_down_gap_row(Some(now - 6 * NANOS_PER_SEC), now, REGULAR).is_some());
    }

    #[test]
    fn test_main_wires_spawn_tick_conservation() {
        let main = include_str!("main.rs");
        let prod = main.split("\n#[cfg(test)]").next().unwrap_or(main);
        assert!(prod.contains("tick_conservation::spawn_tick_conservation("));
        assert!(prod.contains("wal_last_receipt::newest_receipt_nanos_on_disk(&ws_wal_path)"));
        // The receipt is read after the WAL directory is claimed and before
        // this process's own writer can append.
        let lock = prod.find("lock_wal_dir(&ws_wal_path)").expect("lock");
        let probe = prod
            .find("newest_receipt_nanos_on_disk(&ws_wal_path)")
            .expect("probe");
        let writer = prod.find("WsFrameSpill::new_with_guard(").expect("writer");
        assert!(lock < probe && probe < writer);
    }

    /// B3 review (2026-11-13): production must keep reading the WALL clock.
    /// `spawn_tick_conservation_with_clock` exists so tests can pass a fixed
    /// one; the production spawn passes `wall_now_utc_nanos` (chrono's UTC now)
    /// and nothing else.
    #[test]
    fn test_spawn_tick_conservation_with_clock_gets_the_wall_clock_in_production() {
        let me = include_str!("tick_conservation.rs");
        let prod = me.split("\n#[cfg(test)]").next().unwrap_or(me);
        let outer = prod
            .find("pub fn spawn_tick_conservation(")
            .expect("production spawn");
        let inner = prod
            .find("pub fn spawn_tick_conservation_with_clock<")
            .expect("clock spawn");
        let body = &prod[outer..inner];
        assert!(body.contains("spawn_tick_conservation_with_clock("));
        assert!(body.contains("wall_now_utc_nanos,"));
        // Production keeps the day's decode counts across a restart.
        assert!(body.contains("start_decode_day_file("));
        assert!(body.contains("DECODE_DAY_FILE_PATH.into(),"));
        assert!(prod.contains("chrono::Utc::now().timestamp_nanos_opt()"));
        assert!(wall_now_utc_nanos() > 1_700_000_000_000_000_000);
        // The wall-clock fn must not share the clock parameter's name, or a
        // dropped parameter would still compile and read the wall clock.
        assert!(
            !prod.contains("fn now_utc_nanos("),
            "the wall-clock fn is named wall_now_utc_nanos, never now_utc_nanos"
        );
    }

    /// B3 review round 3 (2026-11-13): the midnight-rollover sleep in
    /// `run_daily_checks` is the one clock read the spawn harness checks
    /// only through which day's row appears, and that depends on the hour CI
    /// runs (a wall read there passes whenever the wall time is past about
    /// 08:15 IST). So the loop body is pinned line by line here, and no
    /// clocked function may read the wall clock directly.
    #[test]
    fn test_run_daily_checks_loop_reads_only_the_injected_clock() {
        let me = include_str!("tick_conservation.rs");
        let prod = me.split("\n#[cfg(test)]").next().unwrap_or(me);
        let body_of = |start: &str, end: &str| -> &str {
            let from = prod.find(start).expect("fn start");
            let to = from + prod[from..].find(end).expect("next fn");
            &prod[from..to]
        };
        let daily = body_of("async fn run_daily_checks(", "async fn read_tick_count(");
        let steps = [
            "loop {",
            "let now_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);",
            "let today = ist_date_of(now_ist);",
            "tokio::time::sleep(Duration::from_secs(wait)).await;",
            "run_one_check(",
            "let now_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);",
            "let to_midnight = NANOS_PER_DAY - now_ist.rem_euclid(NANOS_PER_DAY);",
            "tokio::time::sleep(Duration::from_secs(secs)).await;",
        ];
        let mut at = 0;
        for step in steps {
            let found = daily[at..].find(step);
            assert!(found.is_some(), "loop step missing or out of order: {step}");
            at += found.unwrap_or_default() + step.len();
        }
        assert_eq!(daily.matches("now_utc_nanos()").count(), 2);
        for (name, body) in [
            ("run_daily_checks", daily),
            (
                "write_process_down_row",
                body_of(
                    "async fn write_process_down_row(",
                    "async fn run_daily_checks(",
                ),
            ),
            (
                "run_one_check",
                body_of("async fn run_one_check(", "fn report("),
            ),
        ] {
            for wall in ["Utc::now", "wall_now_utc_nanos", "SystemTime", "Local::now"] {
                assert!(
                    !body.contains(wall),
                    "{name} must read only the injected clock, found `{wall}`"
                );
            }
        }
    }
}
