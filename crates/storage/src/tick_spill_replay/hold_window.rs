//! Calendar-aware hold-window predicates for depth and tick spill replay.
//!
//! Extracted from `tick_spill_replay.rs` so the replay module stays comfortably
//! below `source_size_ratchet_guard`'s 10,000-line ceiling while keeping every
//! public path re-exported identically from `crate::tick_spill_replay`.

use chrono::Datelike as _;

/// Start of the daily window in which the DEPTH spill is not replayed: 08:00
/// IST, one hour before the open so the 08:30 boot does not spend the volume's
/// EBS burst balance before live depth starts writing (2026-10-05).
pub const DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST: u32 = 8 * 3600;

/// End of that window: the session close (15:45 IST since 2026-12-08). From
/// here the depth spill drains as before, while the sockets are quiet.
pub const DEPTH_REPLAY_HOLD_END_SECS_OF_DAY_IST: u32 =
    tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST;

/// Pre-open lead time (1 hour, derived from 09:00 − 08:00) held ahead of a
/// Muhurat or special session so depth spill replay does not spend EBS burst
/// balance right before live depth opens.
pub const DEPTH_REPLAY_MUHURAT_LEAD_SECS: u32 =
    tickvault_common::constants::TICK_PERSIST_START_SECS_OF_DAY_IST
        - DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST;

/// Start of the daily window in which the TICK spill is not replayed: 09:00
/// IST, when tick capture starts. A boot at 08:30 still drains yesterday's
/// leftover spill before the first live row.
pub const TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST: u32 =
    tickvault_common::constants::TICK_PERSIST_START_SECS_OF_DAY_IST;

/// End of that window: the session close, the same instant the depth hold ends.
pub const TICK_REPLAY_HOLD_END_SECS_OF_DAY_IST: u32 =
    tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST;

/// Free bytes below which the tick spill replays in session anyway.
///
/// Twice [`crate::tick_persistence::SPILL_SOFT_CEILING_FREE_RESERVE_BYTES`]
/// (16 GiB), so a held spill can never be what pushes the volume to the
/// reserve at which a rescue is refused: replaying moves the rows into the
/// database and empties the files, which frees space. A worst-case session
/// spills about 16 GiB (`TICK_SPILL_SESSION_WORST_CASE_BYTES`); on 2026-10-26
/// it spilled 9.2M rows, 3.06 GB, with 175 GB free.
pub const TICK_REPLAY_IN_SESSION_FREE_FLOOR_BYTES: u64 =
    2 * crate::tick_persistence::SPILL_SOFT_CEILING_FREE_RESERVE_BYTES;

/// Trading-day end of the tick and depth spill replay hold windows in IST
/// seconds of day (Wave 47, RT3-M2): `mcx_persist_end_secs_of_day_ist(date)`
/// (`23:34 IST` summer / `23:59 IST` winter), so spill replay never competes
/// with live NSE/BSE daytime or MCX Choice B evening capture. Pure, O(1).
#[must_use]
pub fn trading_day_replay_hold_end_secs_ist(date: chrono::NaiveDate) -> u32 {
    tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(date)
}

#[inline]
fn is_weekend(date: chrono::NaiveDate) -> bool {
    matches!(date.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun)
}

/// Pure calendar-aware depth replay hold window predicate for IST
/// `(date, secs_of_day_ist)`.
///
/// Mirrors [`tick_replay_window_on`] with the depth replay's 1-hour pre-open
/// lead ([`DEPTH_REPLAY_MUHURAT_LEAD_SECS`]):
/// - On a published Muhurat / special session window in force at `secs_of_day_ist`,
///   holds depth replay from `start - 1h` until `end`.
/// - On a day whose special session replaces ordinary hours (`own_session_secs`),
///   does not hold outside that special session's window.
/// - On a regular trading day, holds during
///   `[08:00, mcx_persist_end_secs_of_day_ist(date))` IST on weekdays (`23:34`
///   summer / `23:59` winter) or `[08:00, 15:45)` IST on a weekend `FullDay`
///   (e.g. Union Budget Saturday, when MCX runs no evening session), plus the
///   evening Muhurat window if the calendar lists unpublished Muhurat times.
/// - On a closed NSE holiday or regular weekend, returns `false` so depth
///   spill files can drain freely with zero live traffic competing.
/// - When `calendar` is `None`, falls back to weekdays in
///   `[08:00, mcx_persist_end_secs_of_day_ist(date))` IST (never holding
///   ordinary weekends).
///
/// Pure, O(1).
#[must_use]
// WIRING-EXEMPT: explicit-calendar pure counterpart of depth_replay_held_at_unix; production queries the installed calendar via depth_replay_held_at_unix.
pub fn depth_replay_held_on(
    calendar: Option<&tickvault_common::trading_calendar::TradingCalendar>,
    date: chrono::NaiveDate,
    secs_of_day_ist: u32,
) -> bool {
    let regular_end = if tickvault_common::market_hours::is_weekend_date(date) {
        DEPTH_REPLAY_HOLD_END_SECS_OF_DAY_IST
    } else {
        trading_day_replay_hold_end_secs_ist(date)
    };
    let in_regular =
        (DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST..regular_end).contains(&secs_of_day_ist);
    let in_default_muhurat = (tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
        .saturating_sub(DEPTH_REPLAY_MUHURAT_LEAD_SECS)
        ..tickvault_common::constants::MUHURAT_PERSIST_END_SECS_OF_DAY_IST)
        .contains(&secs_of_day_ist);
    let Some(cal) = calendar else {
        return !is_weekend(date) && in_regular;
    };
    if cal
        .special_window_in_force(date, secs_of_day_ist)
        .is_some_and(|(start, end)| {
            (start.saturating_sub(DEPTH_REPLAY_MUHURAT_LEAD_SECS)..end).contains(&secs_of_day_ist)
        })
    {
        return true;
    }
    if cal.own_session_secs(date).is_some() {
        return false;
    }
    if cal.is_trading_day(date) {
        return in_regular
            || (cal.is_muhurat_trading_day(date)
                && cal.muhurat_session_secs(date).is_none()
                && in_default_muhurat);
    }
    cal.is_muhurat_trading_day(date)
        && cal.muhurat_session_secs(date).is_none()
        && in_default_muhurat
}

fn depth_replay_held_for_installed_date(
    today_ist: chrono::NaiveDate,
    ist_day: Option<u32>,
    secs_of_day_ist: u32,
    gate_weekend_without_calendar: bool,
) -> bool {
    let regular_end = if tickvault_common::market_hours::is_weekend_date(today_ist) {
        DEPTH_REPLAY_HOLD_END_SECS_OF_DAY_IST
    } else {
        trading_day_replay_hold_end_secs_ist(today_ist)
    };
    let in_regular =
        (DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST..regular_end).contains(&secs_of_day_ist);
    let in_default_muhurat = (tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
        .saturating_sub(DEPTH_REPLAY_MUHURAT_LEAD_SECS)
        ..tickvault_common::constants::MUHURAT_PERSIST_END_SECS_OF_DAY_IST)
        .contains(&secs_of_day_ist);
    if tickvault_common::market_hours::installed_special_window_in_force(today_ist, secs_of_day_ist)
        .is_some_and(|(start, end)| {
            (start.saturating_sub(DEPTH_REPLAY_MUHURAT_LEAD_SECS)..end).contains(&secs_of_day_ist)
        })
    {
        return true;
    }
    if ist_day
        .and_then(tickvault_common::market_hours::own_session_on_ist_day)
        .is_some()
    {
        return false;
    }
    if let Some(day) = tickvault_common::market_hours::covered_calendar_session_day(today_ist) {
        let unpublished_muhurat = day.muhurat_end_secs.is_some()
            && tickvault_common::market_hours::installed_muhurat_session_secs(today_ist).is_none();
        if day.trading {
            return in_regular || (unpublished_muhurat && in_default_muhurat);
        }
        return unpublished_muhurat && in_default_muhurat;
    }
    let calendar_muhurat =
        tickvault_common::market_hours::installed_calendar_says_muhurat(today_ist);
    let unpublished_muhurat = calendar_muhurat == Some(true)
        && tickvault_common::market_hours::installed_muhurat_session_secs(today_ist).is_none();
    let regular_day = if gate_weekend_without_calendar || calendar_muhurat.is_some() {
        !is_weekend(today_ist)
    } else {
        true
    };
    (regular_day && in_regular) || (unpublished_muhurat && in_default_muhurat)
}

/// Single-timestamp calendar-aware depth replay hold predicate at `utc_secs`.
///
/// Derives BOTH the IST calendar date and IST seconds-of-day from `utc_secs`
/// so midnight IST boundaries and deterministic timestamps never split across
/// two clock reads. In uncovered years (or without an installed calendar),
/// regular hours (`[08:00, mcx_persist_end_secs_of_day_ist(date))` IST) apply
/// on weekdays only (never blocking Saturday/Sunday). O(1).
#[must_use]
pub fn depth_replay_held_at_unix(utc_secs: i64) -> bool {
    let Some(ist_secs) =
        utc_secs.checked_add(tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64)
    else {
        return false;
    };
    let day_secs = i64::from(tickvault_common::constants::SECONDS_PER_DAY);
    let secs_of_day_ist = u32::try_from(ist_secs.rem_euclid(day_secs)).unwrap_or(0);
    let Some(today_ist) = chrono::DateTime::from_timestamp(ist_secs, 0).map(|dt| dt.date_naive())
    else {
        let fallback_end = tickvault_common::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST
            + tickvault_common::constants::MCX_ARRIVAL_GRACE_SECS;
        return (DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST..fallback_end).contains(&secs_of_day_ist);
    };
    let ist_day = u32::try_from(ist_secs.div_euclid(day_secs)).ok();
    depth_replay_held_for_installed_date(today_ist, ist_day, secs_of_day_ist, true)
}

/// Whether the depth spill replay waits at this IST second of the day,
/// consulting the installed trading calendar for Muhurat / special sessions
/// and NSE holidays/weekends (falling back to
/// `[08:00, mcx_persist_end_secs_of_day_ist(today_ist))` IST on weekdays in
/// uncovered years, or when no calendar is installed).
///
/// # Why (2026-10-05, operator: "go woith your recomemndation dude")
///
/// The box's disk is capped at its 156 MB/s baseline once its burst balance
/// runs out, which on 2026-10-05 happened at about 10:00 IST: the balance fell
/// from 90% at 08:30 to 0% at 10:00 with writes peaking near 500 MB/s, and
/// `market_depth` then fell 54,093 WAL transactions behind, with no row of the
/// day visible. Replaying a 7 to 14 GB depth spill from 08:30 spent that burst
/// before the open and kept competing with live depth all session.
///
/// Holding the replay to after the close is a deferral, never a drop: the
/// files stay on disk (the depth spill keeps accepting past its soft cap while
/// the volume has room), and the raw frames are in the WAL. Ticks are not held;
/// only the depth directory is. O(1).
#[must_use]
pub fn depth_replay_held_at(secs_of_day_ist: u32) -> bool {
    let fallback_end = tickvault_common::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        + tickvault_common::constants::MCX_ARRIVAL_GRACE_SECS;
    let in_fallback =
        (DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST..fallback_end).contains(&secs_of_day_ist);
    let Some(ist_secs) = chrono::Utc::now()
        .timestamp()
        .checked_add(tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64)
    else {
        return in_fallback;
    };
    let Some(today_ist) = chrono::DateTime::from_timestamp(ist_secs, 0).map(|dt| dt.date_naive())
    else {
        return in_fallback;
    };
    let ist_day =
        u32::try_from(ist_secs.div_euclid(i64::from(tickvault_common::constants::SECONDS_PER_DAY)))
            .ok();
    depth_replay_held_for_installed_date(today_ist, ist_day, secs_of_day_ist, false)
}

/// Pure calendar-aware tick replay hold window predicate for IST `(date, secs_of_day_ist)`.
///
/// - On a published Muhurat / special session window in force at `secs_of_day_ist`,
///   holds tick replay for the duration of that window.
/// - On a day whose special session replaces ordinary hours (`own_session_secs`),
///   does not hold outside that special session.
/// - On a regular trading day, holds during
///   `[09:00, mcx_persist_end_secs_of_day_ist(date))` IST on weekdays (`23:34`
///   summer / `23:59` winter) or `[09:00, 15:45)` IST on a weekend `FullDay`
///   (e.g. Union Budget Saturday, when MCX runs no evening session), plus the
///   evening Muhurat persist window if the calendar lists unpublished Muhurat
///   times.
/// - On a closed NSE holiday or regular weekend, returns `false` so spill files
///   can drain freely with zero live traffic competing.
/// - When `calendar` is `None`, falls back to weekdays in
///   `[09:00, mcx_persist_end_secs_of_day_ist(date))` IST.
///
/// Pure, O(1).
#[must_use]
// WIRING-EXEMPT: explicit-calendar pure counterpart of tick_replay_window_at; production queries the installed calendar via tick_replay_window_at_unix / tick_replay_window_at.
pub fn tick_replay_window_on(
    calendar: Option<&tickvault_common::trading_calendar::TradingCalendar>,
    date: chrono::NaiveDate,
    secs_of_day_ist: u32,
) -> bool {
    let regular_end = if tickvault_common::market_hours::is_weekend_date(date) {
        TICK_REPLAY_HOLD_END_SECS_OF_DAY_IST
    } else {
        trading_day_replay_hold_end_secs_ist(date)
    };
    let in_regular =
        (TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST..regular_end).contains(&secs_of_day_ist);
    let in_default_muhurat = (tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
        ..tickvault_common::constants::MUHURAT_PERSIST_END_SECS_OF_DAY_IST)
        .contains(&secs_of_day_ist);
    let Some(cal) = calendar else {
        return !is_weekend(date) && in_regular;
    };
    if cal
        .special_window_in_force(date, secs_of_day_ist)
        .is_some_and(|(start, end)| (start..end).contains(&secs_of_day_ist))
    {
        return true;
    }
    if cal.own_session_secs(date).is_some() {
        return false;
    }
    if cal.is_trading_day(date) {
        return in_regular
            || (cal.is_muhurat_trading_day(date)
                && cal.muhurat_session_secs(date).is_none()
                && in_default_muhurat);
    }
    cal.is_muhurat_trading_day(date)
        && cal.muhurat_session_secs(date).is_none()
        && in_default_muhurat
}

fn tick_replay_window_for_installed_date(
    today_ist: chrono::NaiveDate,
    ist_day: Option<u32>,
    secs_of_day_ist: u32,
    gate_weekend_without_calendar: bool,
) -> bool {
    let regular_end = if tickvault_common::market_hours::is_weekend_date(today_ist) {
        TICK_REPLAY_HOLD_END_SECS_OF_DAY_IST
    } else {
        trading_day_replay_hold_end_secs_ist(today_ist)
    };
    let in_regular =
        (TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST..regular_end).contains(&secs_of_day_ist);
    let in_default_muhurat = (tickvault_common::constants::MUHURAT_PERSIST_START_SECS_OF_DAY_IST
        ..tickvault_common::constants::MUHURAT_PERSIST_END_SECS_OF_DAY_IST)
        .contains(&secs_of_day_ist);
    if tickvault_common::market_hours::installed_special_window_in_force(today_ist, secs_of_day_ist)
        .is_some_and(|(start, end)| (start..end).contains(&secs_of_day_ist))
    {
        return true;
    }
    if ist_day
        .and_then(tickvault_common::market_hours::own_session_on_ist_day)
        .is_some()
    {
        return false;
    }
    if let Some(day) = tickvault_common::market_hours::covered_calendar_session_day(today_ist) {
        let unpublished_muhurat = day.muhurat_end_secs.is_some()
            && tickvault_common::market_hours::installed_muhurat_session_secs(today_ist).is_none();
        if day.trading {
            return in_regular || (unpublished_muhurat && in_default_muhurat);
        }
        return unpublished_muhurat && in_default_muhurat;
    }
    let calendar_muhurat =
        tickvault_common::market_hours::installed_calendar_says_muhurat(today_ist);
    let unpublished_muhurat = calendar_muhurat == Some(true)
        && tickvault_common::market_hours::installed_muhurat_session_secs(today_ist).is_none();
    let regular_day = if gate_weekend_without_calendar || calendar_muhurat.is_some() {
        !is_weekend(today_ist)
    } else {
        true
    };
    (regular_day && in_regular) || (unpublished_muhurat && in_default_muhurat)
}

/// Single-timestamp calendar-aware tick replay hold window predicate at `utc_secs`.
/// Derives both the IST date and IST seconds-of-day from one `utc_secs`. O(1).
#[must_use]
pub(super) fn tick_replay_window_at_unix(utc_secs: i64) -> bool {
    let Some(ist_secs) =
        utc_secs.checked_add(tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64)
    else {
        return false;
    };
    let day_secs = i64::from(tickvault_common::constants::SECONDS_PER_DAY);
    let secs_of_day_ist = u32::try_from(ist_secs.rem_euclid(day_secs)).unwrap_or(0);
    let Some(today_ist) = chrono::DateTime::from_timestamp(ist_secs, 0).map(|dt| dt.date_naive())
    else {
        let fallback_end = tickvault_common::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST
            + tickvault_common::constants::MCX_ARRIVAL_GRACE_SECS;
        return (TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST..fallback_end).contains(&secs_of_day_ist);
    };
    let ist_day = u32::try_from(ist_secs.div_euclid(day_secs)).ok();
    tick_replay_window_for_installed_date(today_ist, ist_day, secs_of_day_ist, true)
}

/// Whether `secs_of_day_ist` is inside the tick replay hold window, consulting
/// the installed trading calendar for Muhurat sessions and NSE holidays/weekends
/// (falling back safely to `[09:00, mcx_persist_end_secs_of_day_ist(today_ist))`
/// IST on weekdays in uncovered years, or when no calendar is installed). O(1).
#[must_use]
pub fn tick_replay_window_at(secs_of_day_ist: u32) -> bool {
    let fallback_end = tickvault_common::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        + tickvault_common::constants::MCX_ARRIVAL_GRACE_SECS;
    let in_fallback =
        (TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST..fallback_end).contains(&secs_of_day_ist);
    let Some(ist_secs) = chrono::Utc::now()
        .timestamp()
        .checked_add(tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64)
    else {
        return in_fallback;
    };
    let Some(today_ist) = chrono::DateTime::from_timestamp(ist_secs, 0).map(|dt| dt.date_naive())
    else {
        return in_fallback;
    };
    let ist_day =
        u32::try_from(ist_secs.div_euclid(i64::from(tickvault_common::constants::SECONDS_PER_DAY)))
            .ok();
    tick_replay_window_for_installed_date(today_ist, ist_day, secs_of_day_ist, false)
}

/// Whether a tick replay round inside the window waits, given the spill
/// volume's free bytes. Pure. O(1).
///
/// # Why (plan item M1, 2026-10-26, measured on the live box)
///
/// The root disk sat at its 125 MiB/s ceiling from 09:30 to 13:30 IST on
/// 2026-10-22, 10-23 and 10-26 while the app wrote about 1 MB/s of tick rows.
/// `ticks` is partitioned by HOUR on the exchange trade time, so a row older
/// than the newest one already applied is an out-of-order insert that makes
/// QuestDB rewrite the partition from that point. A replayed spill row is
/// minutes to hours old by construction. On 2026-10-26 this loop re-posted
/// 2.8 GB of such rows in session (50 to 420 MiB per half hour, every
/// 5-minute round from 09:46 to 15:41), on its own connection, interleaved
/// with the live writer's commits, while the live writer itself fell behind
/// and spilled 9.2M rows: a loop where the replay adds rewrite work to the
/// disk whose slowness made the spill.
///
/// Holding to the close is a deferral, never a drop, exactly as for depth:
/// the files stay on disk, the spill keeps accepting past its soft cap while
/// the volume has room, the raw frames are in the WAL, and the evening drain
/// hold keeps the box up until the spill is empty. Free space unknown (probe
/// failed) or below the floor replays as before.
#[must_use]
pub fn tick_replay_held_at(free_bytes: Option<u64>) -> bool {
    free_bytes.is_some_and(|free| free >= TICK_REPLAY_IN_SESSION_FREE_FLOOR_BYTES)
}

/// When a spill directory's replay waits instead of posting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayHold {
    /// Never held (an unknown folder).
    ///
    /// ⚠ CHANGED 2026-10-26 (plan item M1): this was the ticks policy too,
    /// "the rescue tier must drain as soon as it can". Ticks now use
    /// [`ReplayHold::InSessionUnlessLowDisk`].
    Never,
    /// Held from 08:00 IST to the session close ([`depth_replay_held_at`]); depth.
    InSession,
    /// Held from 09:00 IST to the session close ([`tick_replay_held_at`]) unless the spill
    /// volume's free space is below [`TICK_REPLAY_IN_SESSION_FREE_FLOOR_BYTES`]
    /// or cannot be read; ticks (plan item M1, 2026-10-26).
    InSessionUnlessLowDisk,
    // `KeyedThenInSession` (the top_volume folder's hold) REMOVED 2026-10-22
    // (plan item 62, operator Quote 34) with the top_volume writer and replay.
}

/// Whether a round of `hold` waits at `secs_of_day_ist`. Pure. O(1).
///
/// ⚠ CHANGED 2026-10-22 (plan item 62): the `top_volume_keyed` argument went
/// with the top_volume replay, the only policy that read it.
///
/// ⚠ CHANGED 2026-10-26 (plan item M1): `free_bytes` is called only for
/// [`ReplayHold::InSessionUnlessLowDisk`] inside its window, so the other
/// policies pay no disk probe.
#[must_use]
pub fn replay_held(
    hold: ReplayHold,
    secs_of_day_ist: u32,
    free_bytes: impl FnOnce() -> Option<u64>,
) -> bool {
    match hold {
        ReplayHold::Never => false,
        ReplayHold::InSession => depth_replay_held_at(secs_of_day_ist),
        ReplayHold::InSessionUnlessLowDisk => {
            tick_replay_window_at(secs_of_day_ist) && tick_replay_held_at(free_bytes())
        }
    }
}

/// Single-timestamp counterpart of [`replay_held`] deriving both the IST date
/// and IST seconds-of-day from one `utc_secs` reading. O(1).
#[must_use]
pub(super) fn replay_held_at_unix(
    hold: ReplayHold,
    utc_secs: i64,
    free_bytes: impl FnOnce() -> Option<u64>,
) -> bool {
    match hold {
        ReplayHold::Never => false,
        ReplayHold::InSession => depth_replay_held_at_unix(utc_secs),
        ReplayHold::InSessionUnlessLowDisk => {
            tick_replay_window_at_unix(utc_secs) && tick_replay_held_at(free_bytes())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use chrono::NaiveDate;

    use super::*;

    fn utc_secs_for_ist(date: NaiveDate, secs_of_day_ist: u32) -> i64 {
        date.and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            .timestamp()
            .saturating_add(i64::from(secs_of_day_ist))
            .saturating_sub(tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64)
    }

    fn today_ist_hold_end() -> u32 {
        let ist_secs = chrono::Utc::now()
            .timestamp()
            .saturating_add(tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64);
        let today = chrono::DateTime::from_timestamp(ist_secs, 0)
            .expect("today IST")
            .date_naive();
        if tickvault_common::market_hours::is_weekend_date(today) {
            DEPTH_REPLAY_HOLD_END_SECS_OF_DAY_IST
        } else {
            trading_day_replay_hold_end_secs_ist(today)
        }
    }

    #[test]
    fn test_depth_replay_held_at_covers_08_00_to_the_close_only() {
        // 2026-10-05 / Wave 47 RT3-M2 / Wave 51 weekend cap: the depth spill
        // replay waits from 08:00 through the MCX Choice B persist end (`23:34`
        // summer / `23:59` winter IST) on weekdays, or `15:45` IST on weekends.
        let today_end = today_ist_hold_end();
        assert!(!depth_replay_held_at(8 * 3600 - 1), "07:59:59 drains");
        assert!(depth_replay_held_at(8 * 3600), "08:00 holds");
        assert!(depth_replay_held_at(8 * 3600 + 30 * 60), "08:30 boot holds");
        assert!(depth_replay_held_at(12 * 3600), "midday holds");
        assert_eq!(
            depth_replay_held_at(17 * 3600),
            today_end > 17 * 3600,
            "17:00 holds on weekday MCX, drains on weekend"
        );
        assert!(
            depth_replay_held_at(today_end - 1),
            "1s before hold end holds"
        );
        assert!(!depth_replay_held_at(today_end), "hold end drains");
        assert_eq!(
            DEPTH_REPLAY_HOLD_END_SECS_OF_DAY_IST,
            tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST
        );
    }

    #[test]
    fn test_depth_replay_held_at_unix_single_clock_and_weekend_fallback() {
        // Uncovered year / no-calendar fallback: weekday holds
        // `[08:00, mcx_persist_end_secs_of_day_ist(date))` (Jan = winter 23:59,
        // Jul = summer 23:34); Saturday and Sunday NEVER hold in regular hours.
        let monday_winter = NaiveDate::from_ymd_opt(2035, 1, 8).expect("monday winter");
        let monday_summer = NaiveDate::from_ymd_opt(2035, 7, 9).expect("monday summer");
        let saturday_2035 = NaiveDate::from_ymd_opt(2035, 1, 6).expect("saturday");
        let sunday_2035 = NaiveDate::from_ymd_opt(2035, 1, 7).expect("sunday");
        assert!(!depth_replay_held_at_unix(utc_secs_for_ist(
            monday_winter,
            8 * 3600 - 1
        )));
        assert!(depth_replay_held_at_unix(utc_secs_for_ist(
            monday_winter,
            8 * 3600
        )));
        assert!(depth_replay_held_at_unix(utc_secs_for_ist(
            monday_winter,
            23 * 3600 + 58 * 60 + 59
        )));
        assert!(!depth_replay_held_at_unix(utc_secs_for_ist(
            monday_winter,
            23 * 3600 + 59 * 60
        )));
        assert!(depth_replay_held_at_unix(utc_secs_for_ist(
            monday_summer,
            23 * 3600 + 33 * 60 + 59
        )));
        assert!(!depth_replay_held_at_unix(utc_secs_for_ist(
            monday_summer,
            23 * 3600 + 34 * 60
        )));
        assert!(!depth_replay_held_at_unix(utc_secs_for_ist(
            saturday_2035,
            10 * 3600
        )));
        assert!(!depth_replay_held_at_unix(utc_secs_for_ist(
            sunday_2035,
            10 * 3600
        )));
        // Tick window single-timestamp helper agrees on uncovered weekends & MCX evening.
        assert!(tick_replay_window_at_unix(utc_secs_for_ist(
            monday_winter,
            10 * 3600
        )));
        assert!(tick_replay_window_at_unix(utc_secs_for_ist(
            monday_winter,
            22 * 3600
        )));
        assert!(!tick_replay_window_at_unix(utc_secs_for_ist(
            saturday_2035,
            10 * 3600
        )));
        assert!(!tick_replay_window_at_unix(utc_secs_for_ist(
            sunday_2035,
            10 * 3600
        )));
        // ReplayHold::InSession + InSessionUnlessLowDisk through replay_held_at_unix.
        assert!(replay_held_at_unix(
            ReplayHold::InSession,
            utc_secs_for_ist(monday_winter, 22 * 3600),
            || Some(u64::MAX),
        ));
        assert!(!replay_held_at_unix(
            ReplayHold::InSession,
            utc_secs_for_ist(saturday_2035, 10 * 3600),
            || Some(u64::MAX),
        ));
        assert!(!replay_held_at_unix(
            ReplayHold::InSessionUnlessLowDisk,
            utc_secs_for_ist(saturday_2035, 10 * 3600),
            || Some(u64::MAX),
        ));
    }

    #[test]
    fn test_replay_held_truth_table() {
        let noon = 12 * 3600;
        let post_mcx = today_ist_hold_end();
        let before_close = post_mcx - 60;
        let roomy = || Some(u64::MAX);
        assert!(
            !replay_held(ReplayHold::Never, noon, roomy),
            "an unknown folder is never held"
        );
        assert!(!replay_held(ReplayHold::Never, post_mcx, roomy));
        assert!(replay_held(ReplayHold::InSession, noon, roomy));
        assert!(replay_held(ReplayHold::InSession, before_close, roomy));
        assert!(!replay_held(ReplayHold::InSession, post_mcx, roomy));
        assert!(replay_held(ReplayHold::InSessionUnlessLowDisk, noon, roomy));
        assert!(replay_held(
            ReplayHold::InSessionUnlessLowDisk,
            before_close,
            roomy
        ));
        assert!(!replay_held(
            ReplayHold::InSessionUnlessLowDisk,
            post_mcx,
            roomy
        ));
    }

    /// Regression (2026-10-26, plan item M1 + Wave 47 RT3-M2): on 2026-10-26
    /// the tick spill was re-posted every 5 minutes from 09:46 to 15:41 IST
    /// while the disk sat at its 125 MiB/s ceiling. A tick round inside the
    /// session now waits through MCX Choice B close (`23:34`/`23:59` IST) while
    /// the volume has room.
    #[test]
    fn test_regression_tick_spill_replay_waits_for_the_close_in_session() {
        let ticks =
            super::super::replay_policy_for_dir(Path::new(crate::tick_persistence::TICK_SPILL_DIR));
        let noon = 12 * 3600;
        let today_end = today_ist_hold_end();
        let free = || Some(175 * 1024 * 1024 * 1024_u64); // 10-26 free space
        assert!(
            replay_held(ticks.hold, noon, free),
            "a tick replay round at noon must wait for the close"
        );
        // Window edges: 09:00 held, 08:59:59 and hold end replay.
        assert!(replay_held(
            ticks.hold,
            TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST,
            free
        ));
        assert!(!replay_held(
            ticks.hold,
            TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST - 1,
            free
        ));
        assert!(!replay_held(ticks.hold, today_end, free));
        assert!(replay_held(ticks.hold, today_end - 1, free));
    }

    /// The hold never stands between a rescue and a full disk: below the floor
    /// or with the free space unreadable, the tick round replays in session.
    #[test]
    fn test_regression_tick_replay_held_at_replays_when_the_volume_runs_low() {
        let noon = 12 * 3600;
        let post_mcx = today_ist_hold_end();
        let before_close = post_mcx - 60;
        let ticks = ReplayHold::InSessionUnlessLowDisk;
        assert!(tick_replay_held_at(Some(
            TICK_REPLAY_IN_SESSION_FREE_FLOOR_BYTES
        )));
        assert!(!tick_replay_held_at(Some(
            TICK_REPLAY_IN_SESSION_FREE_FLOOR_BYTES - 1
        )));
        assert!(!tick_replay_held_at(None), "a blind probe replays");
        assert!(!replay_held(ticks, noon, || Some(1024)));
        assert!(!replay_held(ticks, noon, || None));
        assert!(!replay_held(ticks, before_close, || Some(1024)));
        assert!(!replay_held(ticks, before_close, || None));
        // The floor sits above the reserve at which a rescue is refused.
        assert!(
            TICK_REPLAY_IN_SESSION_FREE_FLOOR_BYTES
                > crate::tick_persistence::SPILL_SOFT_CEILING_FREE_RESERVE_BYTES
        );
        assert!(tick_replay_window_at(noon));
        assert!(tick_replay_window_at(before_close));
        assert!(!tick_replay_window_at(post_mcx));
    }

    #[test]
    fn test_tick_replay_window_at_edges() {
        let today_end = today_ist_hold_end();
        assert!(tick_replay_window_at(
            TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST
        ));
        assert!(!tick_replay_window_at(
            TICK_REPLAY_HOLD_START_SECS_OF_DAY_IST - 1
        ));
        assert!(tick_replay_window_at(today_end - 1));
        assert!(!tick_replay_window_at(today_end));
    }

    /// Outside the window the free-space probe is not run at all.
    #[test]
    fn test_replay_held_probes_free_space_only_inside_the_tick_window() {
        let probed = std::cell::Cell::new(false);
        let probe = || {
            probed.set(true);
            Some(u64::MAX)
        };
        assert!(!replay_held(
            ReplayHold::InSessionUnlessLowDisk,
            today_ist_hold_end(),
            probe
        ));
        assert!(!probed.get());
        assert!(replay_held(ReplayHold::InSession, 12 * 3600, || {
            probed.set(true);
            None
        }));
        assert!(!probed.get(), "the depth hold never probes the disk");
    }

    #[test]
    fn test_tick_replay_window_on_calendar_parity_and_weekend_fallback() {
        use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
        use tickvault_common::constants::{
            MUHURAT_PERSIST_END_SECS_OF_DAY_IST, MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
        };
        use tickvault_common::trading_calendar::TradingCalendar;

        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: "2026-10-02".to_owned(),
                name: "Gandhi Jayanti".to_owned(),
            }],
            muhurat_trading_dates: vec![
                MuhuratTradingEntry {
                    date: "2026-11-08".to_owned(),
                    name: "Published Muhurat".to_owned(),
                    session_start_ist: "18:00".to_owned(),
                    session_end_ist: "19:15".to_owned(),
                },
                MuhuratTradingEntry {
                    date: "2026-11-15".to_owned(),
                    name: "Unpublished Muhurat Weekend".to_owned(),
                    session_start_ist: String::new(),
                    session_end_ist: String::new(),
                },
                MuhuratTradingEntry {
                    date: "2026-11-10".to_owned(),
                    name: "Unpublished Muhurat Weekday".to_owned(),
                    session_start_ist: String::new(),
                    session_end_ist: String::new(),
                },
            ],
            nse_mock_trading_dates: Vec::new(),
        };
        let cal = TradingCalendar::from_config(&cfg).expect("calendar");

        // 2026-10-06 is US DST summer -> MCX persist end = 23:34 IST.
        let tuesday = NaiveDate::from_ymd_opt(2026, 10, 6).expect("date");
        assert!(tick_replay_window_on(None, tuesday, 10 * 3600));
        assert!(tick_replay_window_on(None, tuesday, 18 * 3600));
        assert!(tick_replay_window_on(
            None,
            tuesday,
            23 * 3600 + 33 * 60 + 59
        ));
        assert!(!tick_replay_window_on(None, tuesday, 23 * 3600 + 34 * 60));
        let saturday = NaiveDate::from_ymd_opt(2026, 10, 3).expect("date");
        assert!(!tick_replay_window_on(None, saturday, 10 * 3600));

        assert!(tick_replay_window_on(Some(&cal), tuesday, 10 * 3600));
        assert!(!tick_replay_window_on(Some(&cal), tuesday, 8 * 3600));
        assert!(tick_replay_window_on(Some(&cal), tuesday, 16 * 3600));
        assert!(tick_replay_window_on(
            Some(&cal),
            tuesday,
            23 * 3600 + 33 * 60 + 59
        ));
        assert!(!tick_replay_window_on(
            Some(&cal),
            tuesday,
            23 * 3600 + 34 * 60
        ));

        let holiday = NaiveDate::from_ymd_opt(2026, 10, 2).expect("date");
        assert!(!tick_replay_window_on(Some(&cal), holiday, 11 * 3600));

        assert!(!tick_replay_window_on(Some(&cal), saturday, 11 * 3600));

        let muhurat_pub = NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        assert!(tick_replay_window_on(
            Some(&cal),
            muhurat_pub,
            18 * 3600 + 30 * 60
        ));
        assert!(!tick_replay_window_on(Some(&cal), muhurat_pub, 11 * 3600));
        assert!(!tick_replay_window_on(Some(&cal), muhurat_pub, 20 * 3600));

        let muhurat_unpub_wknd = NaiveDate::from_ymd_opt(2026, 11, 15).expect("date");
        assert!(!tick_replay_window_on(
            Some(&cal),
            muhurat_unpub_wknd,
            11 * 3600
        ));
        assert!(tick_replay_window_on(
            Some(&cal),
            muhurat_unpub_wknd,
            MUHURAT_PERSIST_START_SECS_OF_DAY_IST + 60,
        ));
        assert!(!tick_replay_window_on(
            Some(&cal),
            muhurat_unpub_wknd,
            MUHURAT_PERSIST_END_SECS_OF_DAY_IST + 60,
        ));

        let muhurat_unpub_wkdy = NaiveDate::from_ymd_opt(2026, 11, 10).expect("date");
        assert!(tick_replay_window_on(
            Some(&cal),
            muhurat_unpub_wkdy,
            10 * 3600
        ));
        assert!(tick_replay_window_on(
            Some(&cal),
            muhurat_unpub_wkdy,
            MUHURAT_PERSIST_START_SECS_OF_DAY_IST + 60,
        ));

        // Exercise live clock wrapper as well.
        let _ = tick_replay_window_at(10 * 3600);
        let _ = tick_replay_window_at(20 * 3600);
    }

    #[test]
    fn test_trading_day_replay_hold_end_secs_ist_summer_winter_and_low_disk_bypass() {
        let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        assert_eq!(
            trading_day_replay_hold_end_secs_ist(summer),
            23 * 3600 + 34 * 60
        );
        assert_eq!(
            trading_day_replay_hold_end_secs_ist(winter),
            23 * 3600 + 59 * 60
        );
        // Live MCX evening holds ticks while disk is roomy, and STILL bypasses
        // immediately when free disk falls below the emergency floor or is unreadable.
        let summer_2200 = utc_secs_for_ist(summer, 22 * 3600);
        let winter_2345 = utc_secs_for_ist(winter, 23 * 3600 + 45 * 60);
        assert!(replay_held_at_unix(
            ReplayHold::InSessionUnlessLowDisk,
            summer_2200,
            || Some(TICK_REPLAY_IN_SESSION_FREE_FLOOR_BYTES),
        ));
        assert!(!replay_held_at_unix(
            ReplayHold::InSessionUnlessLowDisk,
            summer_2200,
            || Some(TICK_REPLAY_IN_SESSION_FREE_FLOOR_BYTES - 1),
        ));
        assert!(!replay_held_at_unix(
            ReplayHold::InSessionUnlessLowDisk,
            summer_2200,
            || None,
        ));
        assert!(replay_held_at_unix(
            ReplayHold::InSessionUnlessLowDisk,
            winter_2345,
            || Some(TICK_REPLAY_IN_SESSION_FREE_FLOOR_BYTES),
        ));
        assert!(!replay_held_at_unix(
            ReplayHold::InSessionUnlessLowDisk,
            winter_2345,
            || Some(TICK_REPLAY_IN_SESSION_FREE_FLOOR_BYTES - 1),
        ));
        // Depth hold also covers winter 23:45 and releases at 23:59.
        assert!(depth_replay_held_on(None, winter, 23 * 3600 + 45 * 60));
        assert!(!depth_replay_held_on(None, winter, 23 * 3600 + 59 * 60));
    }
}
