//! Whether a lane exit falls inside a session, Muhurat date included (audit
//! finding 3, 2026-11-14).
//!
//! An exit inside a session withholds the open candle buckets (each is
//! missing the trades after the exit); an exit after the session force-seals
//! them (no trade can still arrive). [`super::is_mid_session_exit`] knew only
//! the regular window (it ended at 15:40 IST then), so an exit during a Muhurat
//! evening session (a deploy or restart at 18:45 IST on the Diwali date)
//! force-sealed every open bucket and wrote truncated bars as complete ones.
//!
//! The window here is the regular one, plus, on an IST date the trading
//! calendar names as Muhurat (`[[trading.muhurat_trading_dates]]`, the same
//! per-date source the B1 change gave the writers and the spill replay,
//! `session_window::row_day_had_muhurat`), that date's configured session
//! `[session_start_ist, session_end_ist)`. A Muhurat date whose times are not
//! published falls back to the writers' fixed evening window, 18:00 to 19:30
//! (`MUHURAT_PERSIST_*`).
//!
//! The window ends where the fold stops admitting trades, aligned 1:1 with
//! `session_window::is_in_session_for_day`. The regular window ends at 15:45
//! (`TICK_PERSIST_END_SECS_OF_DAY_IST` = 56,700), covering continuous trading
//! plus the Closing Auction Session (CAS). On a Muhurat date with published
//! times (`[session_start_ist, session_end_ist)`), the fold and writers admit
//! trades over that exact configured window, so any part extending outside the
//! regular window is returned verbatim (and merged with the regular window by
//! `ClosePlan::build` when overlapping or adjacent). Only a Muhurat date whose
//! times are not published falls back to `[18:00, 19:30)` (`MUHURAT_PERSIST_*`).
//! After the window's end an exit force-seals (B1 review, 2026-11-13: an exit
//! after the close must force-seal the session's last bars, or they are lost
//! for good). A configured session wholly inside the regular window (e.g.
//! `14:05..=15:40`) adds nothing because the regular window already covers it.
//!
//! O(1): two compares inside the regular window (no calendar probe), and
//! outside it one date conversion and at most two hash probes. No allocation.
//! Cold: called once, at a lane exit.

use tickvault_common::constants::{
    IST_UTC_OFFSET_SECONDS_I64, MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
    MUHURAT_PERSIST_START_SECS_OF_DAY_IST, SECONDS_PER_DAY, TICK_PERSIST_END_SECS_OF_DAY_IST,
    TICK_PERSIST_START_SECS_OF_DAY_IST,
};

/// Nanoseconds per second, for the per-date Muhurat lookup that takes nanos.
const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// True when an exit at IST `secs_of_day` is inside the regular window or
/// inside `muhurat_session` (`[start, end)`, IST seconds of day; `None` on a
/// day with no Muhurat session). Pure.
#[must_use]
pub const fn is_mid_session_exit_in(secs_of_day: u64, muhurat_session: Option<(u32, u32)>) -> bool {
    if super::is_mid_session_exit(secs_of_day) {
        return true;
    }
    match muhurat_session {
        Some((start, end)) => secs_of_day >= start as u64 && secs_of_day < end as u64,
        None => false,
    }
}

/// The exit window a configured Muhurat session `[start, end)` adds to the
/// regular one: returns `None` only when `end <= start` or `[start, end)`
/// lies wholly inside `[TICK_PERSIST_START_SECS_OF_DAY_IST,
/// TICK_PERSIST_END_SECS_OF_DAY_IST]` (which [`super::is_mid_session_exit`]
/// and [`super::close_seal::ClosePlan`]'s regular session already cover), and
/// otherwise returns `Some((start, end))` — aligning `mid_session_exit`,
/// `ClosePlan`, `MultiTfAggregator`, and `brutex_export_boot` 1:1 on any
/// configured Muhurat session window (Wave-32 F-3). Pure, O(1).
#[must_use]
pub const fn exit_window_for_session(start: u32, end: u32) -> Option<(u32, u32)> {
    if end <= start {
        return None;
    }
    if start >= TICK_PERSIST_START_SECS_OF_DAY_IST && end <= TICK_PERSIST_END_SECS_OF_DAY_IST {
        None
    } else {
        Some((start, end))
    }
}

/// The Muhurat session window of the IST date of `ist_epoch_secs` (IST wall
/// seconds since the epoch), or `None` when that date has no Muhurat session
/// or its configured session lies wholly inside the regular persist window.
/// The date's Muhurat flag comes from the installed calendar (else the
/// process flag), its times from the same calendar (mapped via
/// [`exit_window_for_session`]), else the writers' fixed evening window.
#[must_use]
pub fn muhurat_exit_window(ist_epoch_secs: i64) -> Option<(u32, u32)> {
    let ist_nanos = ist_epoch_secs.saturating_mul(NANOS_PER_SECOND);
    if !tickvault_common::session_window::row_day_had_muhurat(ist_nanos) {
        return None;
    }
    let configured = chrono::DateTime::from_timestamp(ist_epoch_secs, 0)
        .map(|t| t.date_naive())
        .and_then(tickvault_common::market_hours::installed_muhurat_session_secs);
    match configured {
        Some((start, end)) => exit_window_for_session(start, end),
        None => Some((
            MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
            MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
        )),
    }
}

/// [`is_mid_session_exit_in`] for an IST epoch second, with that date's
/// Muhurat session from the calendar. A special day whose session ends before
/// 15:30 IST has that session alone (owner, 2026-12-25): its last bars are
/// complete from its own end, so an exit after it writes them.
#[must_use]
pub fn is_mid_session_exit_at(ist_epoch_secs: i64) -> bool {
    let secs_of_day = ist_epoch_secs
        .rem_euclid(i64::from(SECONDS_PER_DAY))
        .unsigned_abs();
    let own = u32::try_from(ist_epoch_secs.div_euclid(i64::from(SECONDS_PER_DAY)))
        .ok()
        .and_then(tickvault_common::market_hours::own_session_on_ist_day);
    if let Some((start, end)) = own
        && end < TICK_PERSIST_END_SECS_OF_DAY_IST
    {
        return secs_of_day >= u64::from(start) && secs_of_day < u64::from(end);
    }
    super::is_mid_session_exit(secs_of_day)
        || is_mid_session_exit_in(secs_of_day, muhurat_exit_window(ist_epoch_secs))
}

/// Segment-aware mid-session exit predicate (Wave 47 Quote 71, Wave 48 C1):
/// - Non-MCX segments (`segment != EXCHANGE_SEGMENT_MCX_COMM`) delegate
///   verbatim to [`is_mid_session_exit_at`] (NSE/BSE strictly `[09:00, 15:45)`
///   plus Muhurat).
/// - `EXCHANGE_SEGMENT_MCX_COMM` (`5`) checks Muhurat / special-day sessions
///   (`own_session_on_ist_day` and holiday Muhurat windows) FIRST so a
///   scheduled post-Muhurat stop force-seals MCX bars cleanly instead of
///   discarding them; on regular weekdays it returns `true` across Choice B
///   `[09:00, mcx_persist_end_secs_of_day_ist(date))` (`23:34` summer / `23:59`
///   winter IST) so a lane exit at `16:30 IST` or during live evening MCX
///   trading withholds open MCX bars, while an exit after MCX close or at the
///   `00:35 D+1` stop force-seals them.
///
/// Pure, O(1), zero allocation.
#[must_use]
pub fn is_mid_session_exit_for_segment_at(ist_epoch_secs: i64, segment: u8) -> bool {
    if segment != tickvault_common::constants::EXCHANGE_SEGMENT_MCX_COMM {
        return is_mid_session_exit_at(ist_epoch_secs);
    }
    let Some(date) = chrono::DateTime::from_timestamp(ist_epoch_secs, 0).map(|t| t.date_naive())
    else {
        return false;
    };
    let secs_of_day =
        u32::try_from(ist_epoch_secs.rem_euclid(i64::from(SECONDS_PER_DAY))).unwrap_or(0);
    let own = u32::try_from(ist_epoch_secs.div_euclid(i64::from(SECONDS_PER_DAY)))
        .ok()
        .and_then(tickvault_common::market_hours::own_session_on_ist_day);
    if let Some((start, end)) = own {
        return secs_of_day >= start && secs_of_day < end;
    }
    if let Some(info) = tickvault_common::market_hours::installed_calendar_session_day(date) {
        if !info.trading {
            if info.muhurat_end_secs.is_none() {
                return false;
            }
            return is_mid_session_exit_in(
                u64::from(secs_of_day),
                muhurat_exit_window(ist_epoch_secs),
            );
        }
        if tickvault_common::market_hours::is_weekend_date(date) {
            return super::is_mid_session_exit(u64::from(secs_of_day));
        }
    }
    let mcx_end = tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(date);
    secs_of_day >= tickvault_common::constants::MCX_OPEN_SECS_OF_DAY_IST && secs_of_day < mcx_end
}

/// [`is_mid_session_exit_at`] for the wall clock. What both lane exits call.
#[must_use]
pub fn is_mid_session_exit_now() -> bool {
    is_mid_session_exit_at(
        chrono::Utc::now()
            .timestamp()
            .saturating_add(IST_UTC_OFFSET_SECONDS_I64),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn hm(h: u64, m: u64) -> u64 {
        h * 3_600 + m * 60
    }

    #[test]
    fn test_is_mid_session_exit_in_adds_the_muhurat_session_only_on_its_day() {
        let evening = Some((18 * 3_600, 19 * 3_600));
        // Audit finding 3: 18:45 on a Muhurat date withholds; the same clock
        // on any other date force-seals.
        assert!(is_mid_session_exit_in(hm(18, 45), evening));
        assert!(!is_mid_session_exit_in(hm(18, 45), None));
        assert!(is_mid_session_exit_in(hm(18, 59) + 59, evening));
        assert!(!is_mid_session_exit_in(hm(19, 0), evening));
        assert!(!is_mid_session_exit_in(hm(17, 59) + 59, evening));
        // The regular window is unchanged on both kinds of day.
        for day in [None, evening] {
            assert!(!is_mid_session_exit_in(hm(8, 59) + 59, day));
            assert!(is_mid_session_exit_in(hm(9, 0), day));
            assert!(is_mid_session_exit_in(hm(15, 44) + 59, day));
            assert!(!is_mid_session_exit_in(hm(15, 45), day));
        }
    }

    #[test]
    fn test_exit_window_for_session_is_exactly_where_the_fold_admits() {
        let w = |s: u64, e: u64| exit_window_for_session(s as u32, e as u32);
        // Wave-32 F-3: every configured Muhurat session extending outside
        // [09:00, 15:45] returns its exact (start, end) window, aligned 1:1
        // with MultiTfAggregator, ClosePlan, and brutex_export_boot.
        assert_eq!(w(hm(18, 0), hm(19, 0)), Some((18 * 3_600, 19 * 3_600)));
        assert_eq!(
            w(hm(18, 15), hm(19, 15)),
            Some((18 * 3_600 + 900, 19 * 3_600 + 900))
        );
        assert_eq!(
            w(hm(18, 15), hm(19, 45)),
            Some((18 * 3_600 + 900, 19 * 3_600 + 2_700))
        );
        assert_eq!(
            w(hm(17, 30), hm(19, 0)),
            Some((17 * 3_600 + 1_800, 19 * 3_600))
        );
        assert_eq!(w(hm(17, 0), hm(18, 0)), Some((17 * 3_600, 18 * 3_600)));
        assert_eq!(
            w(hm(19, 30), hm(20, 30)),
            Some((19 * 3_600 + 1_800, 20 * 3_600 + 1_800))
        );
        assert_eq!(
            w(hm(14, 30), hm(16, 0)),
            Some((14 * 3_600 + 1_800, 16 * 3_600))
        );
        // Wholly inside the regular [09:00, 15:45] persist window or invalid
        // (end <= start) adds nothing.
        assert_eq!(w(hm(14, 5), hm(15, 40)), None);
        assert_eq!(w(hm(9, 0), hm(15, 45)), None);
        assert_eq!(w(hm(18, 0), hm(18, 0)), None);
        assert_eq!(w(hm(19, 0), hm(18, 0)), None);
    }

    /// Wave-32 F-3: for every valid configured Muhurat session on a 15-minute
    /// grid, `is_mid_session_exit_in(secs, exit_window_for_session(start, end))`
    /// matches `regular_window || [start, end)` at every minute of the day.
    #[test]
    fn test_exit_window_never_outlives_or_starts_after_the_fold() {
        for start in (0..86_400u64).step_by(900) {
            for end in ((start + 900)..=86_400u64).step_by(900) {
                let window = exit_window_for_session(start as u32, end as u32);
                for secs in (0..86_400u64).step_by(60) {
                    let fold_admits =
                        super::super::is_mid_session_exit(secs) || (secs >= start && secs < end);
                    assert_eq!(
                        is_mid_session_exit_in(secs, window),
                        fold_admits,
                        "{start}-{end}: mismatch at {secs}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_is_mid_session_exit_now_reads_the_wall_clock_without_panicking() {
        // The wall clock decides the answer; only that it returns is checked
        // here (the calendar-driven cases are in
        // `tests/muhurat_mid_session_exit.rs`, their own binary).
        let _verdict: bool = is_mid_session_exit_now();
        // A negative or huge stamp cannot panic.
        let _ = is_mid_session_exit_at(i64::MIN);
        let _ = is_mid_session_exit_at(i64::MAX);
        // A stamp before 1970 carries no calendar date: only the process flag
        // can answer, and then with the fixed evening window.
        if let Some(window) = muhurat_exit_window(-1) {
            assert_eq!(
                window,
                (
                    MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
                    MUHURAT_PERSIST_END_SECS_OF_DAY_IST
                )
            );
        }
    }

    #[test]
    fn test_is_mid_session_exit_for_segment_at_mcx_choice_b_and_nse_1545() {
        use tickvault_common::constants::{
            EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_FNO,
        };
        let ist_secs = |y: i32, m: u32, d: u32, h: u32, min: u32, s: u32| -> i64 {
            chrono::NaiveDate::from_ymd_opt(y, m, d)
                .and_then(|date| date.and_hms_opt(h, min, s))
                .expect("valid IST")
                .and_utc()
                .timestamp()
        };
        // At 16:30 IST on both summer (2026-07-15) and winter (2026-12-16):
        // NSE/BSE has ended (force-seal), MCX is still LIVE (withhold!).
        for (y, m, d) in [(2026, 7, 15), (2026, 12, 16)] {
            let at_1630 = ist_secs(y, m, d, 16, 30, 0);
            assert!(!is_mid_session_exit_for_segment_at(
                at_1630,
                EXCHANGE_SEGMENT_NSE_FNO
            ));
            assert!(!is_mid_session_exit_for_segment_at(
                at_1630,
                EXCHANGE_SEGMENT_BSE_FNO
            ));
            assert!(is_mid_session_exit_for_segment_at(
                at_1630,
                EXCHANGE_SEGMENT_MCX_COMM
            ));
        }
        // Summer MCX ends at 23:34:00 IST.
        assert!(is_mid_session_exit_for_segment_at(
            ist_secs(2026, 7, 15, 23, 33, 59),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(!is_mid_session_exit_for_segment_at(
            ist_secs(2026, 7, 15, 23, 34, 0),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        // Winter MCX ends at 23:59:00 IST; 00:35 D+1 stop force-seals MCX cleanly.
        assert!(is_mid_session_exit_for_segment_at(
            ist_secs(2026, 12, 16, 23, 58, 59),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(!is_mid_session_exit_for_segment_at(
            ist_secs(2026, 12, 16, 23, 59, 0),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        assert!(!is_mid_session_exit_for_segment_at(
            ist_secs(2026, 12, 17, 0, 35, 0),
            EXCHANGE_SEGMENT_MCX_COMM
        ));
    }
}
