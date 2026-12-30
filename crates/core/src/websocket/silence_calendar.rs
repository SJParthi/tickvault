//! The trading-day half of the frame-silence gate (2026-10-20).
//!
//! # What went wrong
//!
//! On 2026-10-20 (Dussehra, an NSE holiday in `config/base.toml`) the box
//! started, the lane dialled every socket, and the frame-silence watchdog
//! redialled them 569 times between 09:15 and 15:30 IST. The market was shut,
//! so no socket carried data, and every silence threshold was crossed again
//! and again. [`super::pool_supervisor::FrameSilenceGate::ContinuousSessionIst`]
//! checked the time of day only, never the calendar.
//!
//! # What this module does
//!
//! [`session_secs_of_day_now`] is the IST seconds-of-day the gate reads. On a
//! day the installed [`TradingCalendar`] says is not a trading day (weekend or
//! NSE holiday) it returns [`NON_TRADING_DAY_SECS_OF_DAY_IST`] (midnight),
//! which is outside every frame-silence window, so the data-silence redials
//! (the 300 s fallback, the 60 s / 90 s sibling-confirmed fast paths and the
//! 900 s depth-200 backstop) and the overflow probe window all stay shut for
//! the whole day. The silence clock is HELD, as it is pre-open. One exception
//! (hostile review, same day): when at least [`TRADING_EVIDENCE_MIN_SOCKETS`]
//! sockets delivered data in the last 10 s, the market is open whatever the
//! calendar says, and the real time of day is returned.
//!
//! NOT touched: the idle (ping) watchdog, the reaction to a close code, and
//! every other redial path; they do not read this gate.
//!
//! # Fail open
//!
//! With no calendar installed (unit tests, or a lane that never installed
//! one) every day counts as a trading day, i.e. the behaviour before this
//! module. Suppressing a silence redial on a real trading day would hide a
//! dead subscription; a redial on a holiday is only noise. The app installs
//! the lane's calendar with [`install_silence_calendar`] before any socket is
//! dialled.
//!
//! # Complexity
//!
//! O(1) per call, no allocation: two wall-clock reads (the unix time for the
//! IST day, and `now_ist_secs_of_day`, which keeps its test override), then
//! one atomic load and compare against the verdict cached for that IST day. Only the first
//! call of a new IST day asks the calendar (one weekday check and one hash
//! probe) and stores the new verdict with one swap. Called on the 1 s idle
//! poll of each connection task, never per frame.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use tracing::info;

use tickvault_common::constants::{IST_UTC_OFFSET_SECONDS_I64, SECONDS_PER_DAY};
use tickvault_common::trading_calendar::TradingCalendar;

/// The seconds-of-day the gate reads on a non-trading day: midnight, outside
/// the continuous session and the confirmed window alike.
pub const NON_TRADING_DAY_SECS_OF_DAY_IST: u32 = 0;

/// The calendar the gate consults, installed once by the app.
static CALENDAR: OnceLock<Arc<TradingCalendar>> = OnceLock::new();

/// The verdict and optional Muhurat window for the most recent IST day asked
/// about, packed into a single `AtomicU64` (O(1) single-atomic load, zero
/// allocation):
///
/// - bit `0`: `trading` (1 = regular NSE trading day, 0 = holiday/weekend)
/// - bits `1..=17`: `muhurat_start` in IST seconds of day (`0..=86_400`)
/// - bits `18..=34`: `muhurat_end` in IST seconds of day (`0..=86_400`, end-exclusive)
/// - bits `35..=63`: `day_key = ist_day + 1` (29 bits; `0` = nothing cached yet)
///
/// Absent Muhurat window encodes `(0, 0)` where `start < end` is `false`.
static DAY_VERDICT: AtomicU64 = AtomicU64::new(0);

const TRADING_BIT_MASK: u64 = 1;
const SECS_BITS: u32 = 17;
const SECS_MASK: u64 = (1_u64 << SECS_BITS) - 1;
const MUHURAT_START_SHIFT: u32 = 1;
const MUHURAT_END_SHIFT: u32 = 1 + SECS_BITS;
const DAY_KEY_SHIFT: u32 = 1 + SECS_BITS * 2;
const MAX_DAY_KEY: u64 = (1_u64 << (64 - DAY_KEY_SHIFT)) - 1;

const _: () = {
    assert!(SECONDS_PER_DAY as u64 <= SECS_MASK);
    assert!(DAY_KEY_SHIFT == 35);
    assert!(MAX_DAY_KEY > 0);
};

/// Cached per-IST-day session schedule unpacked from [`DAY_VERDICT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DaySchedule {
    trading: bool,
    muhurat: Option<(u32, u32)>,
}

impl DaySchedule {
    #[inline]
    const fn in_muhurat(self, secs_of_day: u32) -> bool {
        match self.muhurat {
            Some((start, end)) => start < end && secs_of_day >= start && secs_of_day < end,
            None => false,
        }
    }
}

/// Snapshot returned by [`session_clock_now`] for the frame-silence gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionClock {
    /// Effective IST seconds-of-day (`NON_TRADING_DAY_SECS_OF_DAY_IST` when
    /// shut on a non-trading day outside any Muhurat window and not streaming).
    pub secs_of_day: u32,
    /// Active Muhurat session window `(start, end)` in IST seconds of day
    /// (end-exclusive) when today carries a configured Muhurat session and
    /// the gate is open for it; `None` otherwise.
    pub muhurat_window: Option<(u32, u32)>,
}

impl SessionClock {
    /// Midnight clock with no Muhurat window (used for `AlwaysOn` / `Off` gates).
    pub const ZERO: Self = Self {
        secs_of_day: NON_TRADING_DAY_SECS_OF_DAY_IST,
        muhurat_window: None,
    };
}

/// Pure session-window predicate shared by [`super::pool_supervisor::FrameSilenceGate`]:
/// returns `true` when `secs_of_day_ist` sits inside either `[open_secs, close_secs)`
/// or an active Muhurat evening window `[start, end)`. O(1), const, zero allocation.
#[must_use]
pub const fn in_session_or_muhurat(
    secs_of_day_ist: u32,
    open_secs: u32,
    close_secs: u32,
    muhurat_window: Option<(u32, u32)>,
) -> bool {
    if secs_of_day_ist >= open_secs && secs_of_day_ist < close_secs {
        return true;
    }
    match muhurat_window {
        Some((start, end)) => start < end && secs_of_day_ist >= start && secs_of_day_ist < end,
        None => false,
    }
}

#[inline]
fn pack_day_schedule(key: u64, schedule: DaySchedule) -> u64 {
    let (m_start, m_end) = match schedule.muhurat {
        Some((s, e)) if s < e && e <= SECONDS_PER_DAY => (u64::from(s), u64::from(e)),
        _ => (0, 0),
    };
    (key << DAY_KEY_SHIFT)
        | (m_end << MUHURAT_END_SHIFT)
        | (m_start << MUHURAT_START_SHIFT)
        | u64::from(schedule.trading)
}

#[inline]
fn unpack_day_schedule(stored: u64, key: u64) -> Option<DaySchedule> {
    if (stored >> DAY_KEY_SHIFT) != key {
        return None;
    }
    let trading = (stored & TRADING_BIT_MASK) == 1;
    let m_start = u32::try_from((stored >> MUHURAT_START_SHIFT) & SECS_MASK).unwrap_or(0);
    let m_end = u32::try_from((stored >> MUHURAT_END_SHIFT) & SECS_MASK).unwrap_or(0);
    let muhurat = (m_start < m_end).then_some((m_start, m_end));
    Some(DaySchedule { trading, muhurat })
}

#[inline]
const fn ist_day_and_secs_from_unix(unix_secs: i64) -> (i64, u32) {
    let ist_secs = unix_secs.saturating_add(IST_UTC_OFFSET_SECONDS_I64);
    let day = ist_secs.div_euclid(SECONDS_PER_DAY as i64);
    let sod = ist_secs.rem_euclid(SECONDS_PER_DAY as i64) as u32;
    (day, sod)
}

#[cfg(test)]
thread_local! {
    /// Per-test calendar, so a test can model a holiday without touching
    /// the process-wide cell other tests share.
    static TEST_CALENDAR: std::cell::RefCell<Option<Arc<TradingCalendar>>> =
        const { std::cell::RefCell::new(None) };
    /// Per-test verdict cache, paired with [`TEST_CALENDAR`].
    static TEST_VERDICT: AtomicU64 = const { AtomicU64::new(0) };
    /// Per-test stand-in for [`market_is_streaming`], so a test never reads
    /// the process-wide activity register other tests write.
    static TEST_STREAMING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Per-test wall-clock override in unix seconds for deterministic day/break tests.
    static TEST_UNIX_SECS: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// Installs the trading calendar the frame-silence gate consults. The first
/// install wins; returns `false` when one was already installed.
pub fn install_silence_calendar(calendar: Arc<TradingCalendar>) -> bool {
    install_calendar_in(&CALENDAR, calendar)
}

/// The pure half of [`install_silence_calendar`], so a test never sets the
/// process-wide cell (any installed calendar makes weekends shut, which
/// would change unrelated tests that pin the session clock).
fn install_calendar_in(
    cell: &OnceLock<Arc<TradingCalendar>>,
    calendar: Arc<TradingCalendar>,
) -> bool {
    cell.set(calendar).is_ok()
}

#[inline]
fn now_unix_secs() -> i64 {
    #[cfg(test)]
    if let Some(secs) = TEST_UNIX_SECS.with(std::cell::Cell::get) {
        return secs;
    }
    chrono::Utc::now().timestamp()
}

/// Current IST day number derived from a single wall-clock read.
#[must_use]
pub(crate) fn current_ist_day() -> i64 {
    ist_day_and_secs_from_unix(now_unix_secs()).0
}

/// Resolves the effective session clock for a single `unix_secs` instant.
/// A configured drill break returns [`SessionClock::ZERO`] unconditionally
/// before `override_on_evidence`, so stale/stray ticks during an intentional
/// two-part break can never reopen the silence gate.
fn resolve_session_clock(
    unix_secs: i64,
    secs_of_day: u32,
    calendar: Option<&TradingCalendar>,
    cache: &AtomicU64,
    streaming: impl FnOnce() -> bool,
) -> SessionClock {
    if calendar.is_some_and(|c| c.in_session_break_at(unix_secs)) {
        return SessionClock::ZERO;
    }
    let clock = session_clock_at(unix_secs, secs_of_day, calendar, cache);
    let secs = override_on_evidence(clock.secs_of_day, secs_of_day, streaming);
    SessionClock {
        secs_of_day: secs,
        muhurat_window: clock.muhurat_window,
    }
}

/// Returns the effective IST clock (with optional Muhurat window) AND the
/// IST day number derived from the SAME wall-clock read (O(1), zero alloc).
#[must_use]
pub(crate) fn session_clock_and_day_now() -> (SessionClock, i64) {
    let unix_secs = now_unix_secs();
    let (ist_day, secs_of_day) = ist_day_and_secs_from_unix(unix_secs);
    #[cfg(test)]
    if let Some(clock) = TEST_CALENDAR.with(|cell| {
        cell.borrow().as_ref().map(|calendar| {
            let streaming = TEST_STREAMING.with(std::cell::Cell::get);
            TEST_VERDICT.with(|cache| {
                resolve_session_clock(unix_secs, secs_of_day, Some(calendar), cache, || streaming)
            })
        })
    }) {
        return (clock, ist_day);
    }
    // A market-wide halt we are told to sit out reads like a shut market: a
    // redial for silence alone would only drop a healthy socket. The ping
    // watchdog and every close code are judged elsewhere, unchanged. One
    // atomic load unless `[market_halt] pause_silence_checks` is on.
    if tickvault_common::market_halt::SWITCH
        .pauses_silence_checks(unix_secs.saturating_add(IST_UTC_OFFSET_SECONDS_I64))
    {
        return (SessionClock::ZERO, ist_day);
    }
    let clock = resolve_session_clock(
        unix_secs,
        secs_of_day,
        CALENDAR.get().map(AsRef::as_ref),
        &DAY_VERDICT,
        || {
            let now_wall_ms =
                tickvault_storage::ws_frame_spill::receipt_nanos_from(std::time::Instant::now())
                    / 1_000_000;
            market_is_streaming(
                now_wall_ms,
                &super::pool_supervisor::snapshot_frame_activity(),
            )
        },
    );
    (clock, ist_day)
}

/// Returns the effective IST clock and optional Muhurat window the
/// frame-silence gate reads now (O(1) single-atomic cache lookup, zero alloc).
#[must_use]
pub fn session_clock_now() -> SessionClock {
    session_clock_and_day_now().0
}

/// The IST seconds-of-day the frame-silence gate reads now: the wall clock
/// on a trading day or during an active Muhurat evening window,
/// [`NON_TRADING_DAY_SECS_OF_DAY_IST`] on any other day, unless the market is
/// visibly streaming (see [`market_is_streaming`]).
#[must_use]
pub fn session_secs_of_day_now() -> u32 {
    session_clock_now().secs_of_day
}

/// Distinct sockets that must each have delivered a data frame within the
/// last [`super::pool_supervisor::SIBLING_LIVE_EVIDENCE_SECS`] for a
/// non-trading verdict to be overruled (hostile review 2026-10-20, HIGH).
///
/// The calendar can be wrong while the market is open: a holiday NSE moved
/// or cancelled, a mistyped `nse_holidays` date, a special weekend session,
/// or the operator's run-anyway marker. On such a day a silent socket would
/// never be redialled for data silence, and its ticks would be lost all
/// session. Live sockets are the evidence: on a real holiday no socket
/// streams (2026-10-20: every socket silent from 09:15), so the gate stays
/// shut; on a mis-judged day most sockets stream, so it opens. Three, not
/// one, so a single redial's connect snapshot on a holiday cannot reopen the
/// gate and start a chain of redials.
pub const TRADING_EVIDENCE_MIN_SOCKETS: u8 = 3;

/// Returns the real `secs_of_day` instead of the non-trading midnight when
/// the market is visibly streaming. The evidence is read only on a
/// non-trading day, so a trading day pays nothing for it.
fn override_on_evidence(secs: u32, secs_of_day: u32, streaming: impl FnOnce() -> bool) -> u32 {
    if secs == NON_TRADING_DAY_SECS_OF_DAY_IST
        && secs_of_day != NON_TRADING_DAY_SECS_OF_DAY_IST
        && streaming()
    {
        secs_of_day
    } else {
        secs
    }
}

/// Whether at least [`TRADING_EVIDENCE_MIN_SOCKETS`] slots delivered a data
/// frame within [`super::pool_supervisor::SIBLING_LIVE_EVIDENCE_SECS`] of
/// `now_wall_ms` (a stamp up to one second in the future also counts). Pure
/// over the injected stamps; O(32), no allocation.
#[must_use]
pub fn market_is_streaming(now_wall_ms: i64, stamps: &[i64]) -> bool {
    let window_ms =
        i64::try_from(super::pool_supervisor::SIBLING_LIVE_EVIDENCE_SECS.saturating_mul(1_000))
            .unwrap_or(0);
    let mut live: u8 = 0;
    for stamp in stamps {
        if *stamp <= 0 {
            continue;
        }
        let age = now_wall_ms.saturating_sub(*stamp);
        if age >= -1_000 && age <= window_ms {
            live = live.saturating_add(1);
            if live >= TRADING_EVIDENCE_MIN_SOCKETS {
                return true;
            }
        }
    }
    false
}

/// Pure, clock-injectable half of [`session_clock_now`]. Uses `cache` as an
/// O(1) single-atomic per-IST-day cache of `(trading, muhurat_window)`.
#[doc(hidden)]
#[must_use]
pub fn session_clock_at(
    unix_secs: i64,
    secs_of_day: u32,
    calendar: Option<&TradingCalendar>,
    cache: &AtomicU64,
) -> SessionClock {
    let schedule = day_schedule_cached(unix_secs, calendar, cache);
    // The break of a drill day in two parts is shut like any closed hour. The
    // calendar is asked only inside a special session (O(1), two hash probes).
    if schedule.trading
        || (schedule.in_muhurat(secs_of_day)
            && !calendar.is_some_and(|c| c.in_session_break_at(unix_secs)))
    {
        SessionClock {
            secs_of_day,
            muhurat_window: schedule.muhurat,
        }
    } else {
        SessionClock::ZERO
    }
}

/// The pure half of [`session_secs_of_day_now`].
#[cfg(test)]
fn session_secs_of_day_at(
    unix_secs: i64,
    secs_of_day: u32,
    calendar: Option<&TradingCalendar>,
    cache: &AtomicU64,
) -> u32 {
    session_clock_at(unix_secs, secs_of_day, calendar, cache).secs_of_day
}

/// Whether the IST day holding `unix_secs` is a regular trading day (test helper).
#[cfg(test)]
fn is_trading_day_cached(
    unix_secs: i64,
    calendar: Option<&TradingCalendar>,
    cache: &AtomicU64,
) -> bool {
    day_schedule_cached(unix_secs, calendar, cache).trading
}

/// Returns the cached `(trading, muhurat)` schedule for the IST day holding
/// `unix_secs`, reading `cache` via a single `AtomicU64::load(Ordering::Acquire)`
/// on hits. Fails open (`trading = true, muhurat = None`) with no calendar or
/// an unrepresentable date.
fn day_schedule_cached(
    unix_secs: i64,
    calendar: Option<&TradingCalendar>,
    cache: &AtomicU64,
) -> DaySchedule {
    let Some(calendar) = calendar else {
        return DaySchedule {
            trading: true,
            muhurat: None,
        };
    };
    let ist_day = unix_secs
        .saturating_add(IST_UTC_OFFSET_SECONDS_I64)
        .div_euclid(i64::from(SECONDS_PER_DAY));
    let Ok(day) = u64::try_from(ist_day) else {
        return DaySchedule {
            trading: true,
            muhurat: None,
        };
    };
    let key = day.saturating_add(1);
    if key > MAX_DAY_KEY {
        return DaySchedule {
            trading: true,
            muhurat: None,
        };
    }
    let stored = cache.load(Ordering::Acquire);
    if let Some(schedule) = unpack_day_schedule(stored, key) {
        return schedule;
    }
    // The IST day number counts days from 1970-01-01, so UTC midnight of
    // that day number carries the same calendar date.
    let date =
        chrono::DateTime::from_timestamp(ist_day.saturating_mul(i64::from(SECONDS_PER_DAY)), 0)
            .map(|at| at.date_naive());
    let Some(date) = date else {
        return DaySchedule {
            trading: true,
            muhurat: None,
        };
    };
    let schedule = DaySchedule {
        trading: calendar.is_trading_day(date),
        muhurat: calendar.muhurat_session_secs(date),
    };
    let packed = pack_day_schedule(key, schedule);
    if cache.swap(packed, Ordering::AcqRel) != packed && !schedule.trading {
        if let Some((start, end)) = schedule.muhurat {
            info!(
                date = %date,
                muhurat_start_secs = start,
                muhurat_end_secs = end,
                "today is a Muhurat trading session: frame-silence redials and the overflow \
                 probe window stay shut outside the Muhurat window unless at least 3 sockets \
                 are streaming (active inside the Muhurat window; ping watchdog and close codes \
                 always act)"
            );
        } else {
            info!(
                date = %date,
                "today is not an NSE trading day: frame-silence redials and the overflow probe \
                 window stay shut unless at least 3 sockets are streaming (the ping watchdog \
                 and close codes still act)"
            );
        }
    }
    schedule
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::websocket::pool_budget::{ConnectionSlot, DhanAccount, DhanEndpointType};
    use crate::websocket::pool_supervisor::{
        ConnEvent, ConnectionSupervisor, FrameSilenceGate, SupervisorAction,
    };
    use crate::websocket::types::DisconnectCode;
    use std::time::{Duration, Instant};
    use tickvault_common::config::{NseHolidayEntry, TradingConfig};

    /// 2026-10-20 (Dussehra), a Tuesday.
    const HOLIDAY: &str = "2026-10-20";
    /// 2026-10-20 10:00:00 IST as unix seconds.
    const HOLIDAY_10AM_UNIX: i64 = 1_792_470_600;
    /// 2026-10-21 10:00:00 IST (a Wednesday, a trading day).
    const NEXT_DAY_10AM_UNIX: i64 = HOLIDAY_10AM_UNIX + 86_400;
    /// 2026-10-24 10:00:00 IST (a Saturday).
    const SATURDAY_10AM_UNIX: i64 = HOLIDAY_10AM_UNIX + 4 * 86_400;
    /// 10:00:00 IST as seconds of day.
    const TEN_AM: u32 = 10 * 3600;

    fn calendar_with_holidays(dates: &[&str]) -> TradingCalendar {
        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            // A weekend date is already a non-trading day and the calendar
            // refuses it as a holiday, so tests that mark "today" a holiday
            // would fail whenever the IST date is a Saturday or Sunday.
            nse_holidays: dates
                .iter()
                .filter(|d| {
                    chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").map_or(true, |date| {
                        !matches!(
                            chrono::Datelike::weekday(&date),
                            chrono::Weekday::Sat | chrono::Weekday::Sun
                        )
                    })
                })
                .map(|d| NseHolidayEntry {
                    date: (*d).to_string(),
                    name: "Holiday".to_string(),
                })
                .collect(),
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        };
        TradingCalendar::from_config(&cfg).expect("test calendar builds")
    }

    fn today_and_tomorrow_ist() -> [String; 2] {
        let today = chrono::Utc::now()
            .with_timezone(&tickvault_common::trading_calendar::ist_offset())
            .date_naive();
        let tomorrow = today + chrono::TimeDelta::days(1);
        [
            today.format("%Y-%m-%d").to_string(),
            tomorrow.format("%Y-%m-%d").to_string(),
        ]
    }

    /// Installs a per-thread calendar for the life of the guard.
    struct TestCalendarGuard;
    impl TestCalendarGuard {
        fn install(calendar: TradingCalendar) -> Self {
            TEST_CALENDAR.with(|c| *c.borrow_mut() = Some(Arc::new(calendar)));
            TEST_VERDICT.with(|v| v.store(0, Ordering::Relaxed));
            Self
        }
    }
    impl Drop for TestCalendarGuard {
        fn drop(&mut self) {
            TEST_CALENDAR.with(|c| *c.borrow_mut() = None);
            TEST_VERDICT.with(|v| v.store(0, Ordering::Relaxed));
        }
    }

    fn live_supervisor(
        endpoint: DhanEndpointType,
        global_index: u8,
    ) -> (ConnectionSupervisor, Instant) {
        let now = Instant::now();
        let mut s = ConnectionSupervisor::new(
            ConnectionSlot {
                account: DhanAccount::Primary,
                endpoint,
                pool_index: 0,
                global_index,
            },
            now,
        );
        s.set_frame_silence_gate(FrameSilenceGate::ContinuousSessionIst);
        let _ = s.on_event(ConnEvent::BeginDial, now);
        let _ = s.on_event(ConnEvent::DialSucceeded, now);
        let _ = s.on_event(ConnEvent::SubscribeAcked, now);
        (s, now)
    }

    #[test]
    fn test_holiday_closes_both_silence_windows_at_ten_am() {
        let calendar = calendar_with_holidays(&[HOLIDAY]);
        let cache = AtomicU64::new(0);
        let secs = session_secs_of_day_at(HOLIDAY_10AM_UNIX, TEN_AM, Some(&calendar), &cache);
        assert_eq!(secs, NON_TRADING_DAY_SECS_OF_DAY_IST);
        let gate = FrameSilenceGate::ContinuousSessionIst;
        assert!(!gate.is_open_at(secs), "no silence redial on a holiday");
        assert!(
            !gate.confirmed_window_open_at(secs),
            "no fast path on a holiday"
        );
    }

    #[test]
    fn test_trading_day_keeps_the_wall_clock_and_the_windows_open() {
        let calendar = calendar_with_holidays(&[HOLIDAY]);
        let cache = AtomicU64::new(0);
        let secs = session_secs_of_day_at(NEXT_DAY_10AM_UNIX, TEN_AM, Some(&calendar), &cache);
        assert_eq!(secs, TEN_AM);
        let gate = FrameSilenceGate::ContinuousSessionIst;
        assert!(gate.is_open_at(secs));
        assert!(gate.confirmed_window_open_at(secs));
    }

    #[test]
    fn test_weekend_is_not_a_trading_day() {
        let calendar = calendar_with_holidays(&[]);
        let cache = AtomicU64::new(0);
        assert_eq!(
            session_secs_of_day_at(SATURDAY_10AM_UNIX, TEN_AM, Some(&calendar), &cache),
            NON_TRADING_DAY_SECS_OF_DAY_IST
        );
    }

    /// 2026-12-24: the break of a drill day in two parts is shut; both parts
    /// are open and the hours around them are shut.
    #[test]
    fn test_the_break_of_a_drill_day_is_shut_and_both_parts_are_open() {
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };
        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![tickvault_common::config::MuhuratTradingEntry {
                date: "2026-05-16".to_string(),
                name: "Drill".to_string(),
                session_start_ist: "09:15".to_string(),
                session_end_ist: "12:30".to_string(),
            }],
            nse_mock_trading_dates: vec![],
        };
        let special = SpecialSessionsConfig {
            days: vec![SpecialDayEntry {
                date: "2026-05-16".to_string(),
                kind: SpecialDayKind::Drill,
                circular: "NSE/TEST".to_string(),
                break_start_ist: "10:00".to_string(),
                break_end_ist: "11:30".to_string(),
            }],
            ..SpecialSessionsConfig::default()
        };
        let calendar = TradingCalendar::from_config(&cfg)
            .and_then(|c| c.with_special_days(&special))
            .expect("test calendar builds");
        let midnight_utc = chrono::NaiveDate::from_ymd_opt(2026, 5, 16)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .expect("date")
            .and_utc()
            .timestamp()
            - IST_UTC_OFFSET_SECONDS_I64;
        // One cache for the whole day, as in production.
        let cache = AtomicU64::new(0);
        for (secs, open) in [
            (33_299_u32, false),
            (33_300, true),
            (35_999, true),
            (36_000, false),
            (41_399, false),
            (41_400, true),
            (44_999, true),
            (45_000, false),
        ] {
            let clock = session_clock_at(
                midnight_utc + i64::from(secs),
                secs,
                Some(&calendar),
                &cache,
            );
            assert_eq!(clock != SessionClock::ZERO, open, "{secs}");
        }
    }

    #[test]
    fn test_no_calendar_fails_open() {
        let cache = AtomicU64::new(0);
        assert_eq!(
            session_secs_of_day_at(HOLIDAY_10AM_UNIX, TEN_AM, None, &cache),
            TEN_AM,
            "with no calendar every day is a trading day, as before"
        );
        assert_eq!(
            cache.load(Ordering::Relaxed),
            0,
            "nothing is cached without a calendar"
        );
    }

    #[test]
    fn test_verdict_is_cached_per_ist_day_and_refreshed_on_a_new_day() {
        let holiday = calendar_with_holidays(&[HOLIDAY]);
        let cache = AtomicU64::new(0);
        assert!(!is_trading_day_cached(
            HOLIDAY_10AM_UNIX,
            Some(&holiday),
            &cache
        ));
        let cached = cache.load(Ordering::Relaxed);
        assert_ne!(cached, 0);
        // Same IST day, a calendar that disagrees: the cached verdict wins,
        // which proves the second call never asked the calendar.
        let no_holidays = calendar_with_holidays(&[]);
        assert!(!is_trading_day_cached(
            HOLIDAY_10AM_UNIX + 3600,
            Some(&no_holidays),
            &cache
        ));
        assert_eq!(cache.load(Ordering::Relaxed), cached);
        // A new IST day is asked afresh.
        assert!(is_trading_day_cached(
            NEXT_DAY_10AM_UNIX,
            Some(&holiday),
            &cache
        ));
        assert_ne!(cache.load(Ordering::Relaxed), cached);
    }

    #[test]
    fn test_ist_day_boundary_is_ist_midnight_not_utc() {
        let calendar = calendar_with_holidays(&[HOLIDAY]);
        // 2026-10-19 23:59:59 IST: still the trading day before the holiday.
        let before = HOLIDAY_10AM_UNIX - 10 * 3600 - 1;
        assert!(is_trading_day_cached(
            before,
            Some(&calendar),
            &AtomicU64::new(0)
        ));
        // 2026-10-20 00:00:00 IST: the holiday.
        assert!(!is_trading_day_cached(
            before + 1,
            Some(&calendar),
            &AtomicU64::new(0)
        ));
    }

    #[test]
    fn test_install_silence_calendar_first_install_wins() {
        // Through the pure half on a local cell: the process-wide one is
        // never set by a test.
        let cell = OnceLock::new();
        assert!(install_calendar_in(
            &cell,
            Arc::new(calendar_with_holidays(&[HOLIDAY]))
        ));
        assert!(!install_calendar_in(
            &cell,
            Arc::new(calendar_with_holidays(&[]))
        ));
        let installed = cell.get().map(AsRef::as_ref);
        assert_eq!(
            session_secs_of_day_at(HOLIDAY_10AM_UNIX, TEN_AM, installed, &AtomicU64::new(0)),
            NON_TRADING_DAY_SECS_OF_DAY_IST,
            "the first calendar stays the one consulted"
        );
    }

    #[test]
    fn test_session_secs_of_day_now_reads_the_test_calendar() {
        let [today, tomorrow] = today_and_tomorrow_ist();
        let _guard = TestCalendarGuard::install(calendar_with_holidays(&[
            today.as_str(),
            tomorrow.as_str(),
        ]));
        assert_eq!(session_secs_of_day_now(), NON_TRADING_DAY_SECS_OF_DAY_IST);
    }

    /// The live finding: on a holiday a main-feed socket that keeps receiving
    /// pings but no data must not be redialled for data silence, at any hour.
    /// Today is marked a holiday, so the result does not depend on the time
    /// the test runs.
    #[test]
    fn test_holiday_suppresses_the_silence_redial_but_not_the_ping_watchdog() {
        use crate::websocket::idle_watchdog::IDLE_RECONNECT_TIMEOUT_SECS;
        let [today, tomorrow] = today_and_tomorrow_ist();
        let _guard = TestCalendarGuard::install(calendar_with_holidays(&[
            today.as_str(),
            tomorrow.as_str(),
        ]));
        for (endpoint, global_index) in [
            (DhanEndpointType::MainFeed, 0_u8),
            (DhanEndpointType::Depth200, 10_u8),
        ] {
            let (mut s, now) = live_supervisor(endpoint, global_index);
            // 20 minutes of pings and no data: past the 300 s fallback and
            // the 900 s depth-200 backstop.
            let mut at = now;
            for _ in 0..60 {
                at += Duration::from_secs(20);
                let _ = s.on_event(ConnEvent::KeepAliveReceived, at);
                assert_eq!(
                    s.poll(at + Duration::from_secs(1)),
                    SupervisorAction::Continue,
                    "no data-silence redial on a holiday ({endpoint:?})"
                );
            }
            assert_eq!(s.reconnects(), 0);
            // The ping watchdog still bites when the pings stop.
            assert!(
                matches!(
                    s.poll(at + Duration::from_secs(IDLE_RECONNECT_TIMEOUT_SECS)),
                    SupervisorAction::SleepThenDial { .. }
                ),
                "a transport with no pings is still redialled on a holiday"
            );
        }
    }

    /// Hostile review 2026-10-20 (HIGH): a day the calendar calls a holiday
    /// while the market streams (a moved holiday, a mistyped date, a special
    /// session, the run-anyway marker) must keep the silence redials, or a
    /// silent socket loses ticks all session.
    #[test]
    fn test_market_is_streaming_needs_three_fresh_sockets() {
        let now = 1_792_470_600_000_i64;
        let fresh = now - 2_000;
        let stale = now - 11_000;
        let mut stamps = [0_i64; 32];
        stamps[0] = fresh;
        stamps[5] = fresh;
        assert!(
            !market_is_streaming(now, &stamps),
            "two sockets are not enough"
        );
        stamps[9] = stale;
        assert!(
            !market_is_streaming(now, &stamps),
            "a stale socket does not count"
        );
        stamps[12] = now + 2_000;
        assert!(
            !market_is_streaming(now, &stamps),
            "a stamp two seconds in the future does not count"
        );
        stamps[20] = now + 500;
        assert!(market_is_streaming(now, &stamps), "three fresh sockets are");
        assert!(
            !market_is_streaming(now, &[0_i64; 32]),
            "a silent pool is not"
        );
        let mut edge = [0_i64; 32];
        edge[1] = now - 10_000;
        edge[2] = now - 10_000;
        edge[3] = now - 10_000;
        assert!(market_is_streaming(now, &edge), "the window edge counts");
        edge[3] = now - 10_001;
        assert!(!market_is_streaming(now, &edge), "one past it does not");
    }

    #[test]
    fn test_override_on_evidence_opens_a_holiday_only_when_streaming() {
        assert_eq!(override_on_evidence(0, TEN_AM, || true), TEN_AM);
        assert_eq!(override_on_evidence(0, TEN_AM, || false), 0);
        assert_eq!(
            override_on_evidence(TEN_AM, TEN_AM, || panic!("not read on a trading day")),
            TEN_AM
        );
        assert_eq!(
            override_on_evidence(0, 0, || panic!("midnight is midnight")),
            0
        );
    }

    #[test]
    fn test_session_secs_of_day_now_overrules_a_holiday_while_streaming() {
        struct StreamingGuard;
        impl Drop for StreamingGuard {
            fn drop(&mut self) {
                TEST_STREAMING.with(|s| s.set(false));
            }
        }
        let [today, tomorrow] = today_and_tomorrow_ist();
        let _guard = TestCalendarGuard::install(calendar_with_holidays(&[
            today.as_str(),
            tomorrow.as_str(),
        ]));
        let _streaming = StreamingGuard;
        TEST_STREAMING.with(|s| s.set(true));
        let before = ist_day_and_secs_from_unix(chrono::Utc::now().timestamp()).1;
        let secs = session_secs_of_day_now();
        let after = ist_day_and_secs_from_unix(chrono::Utc::now().timestamp()).1;
        assert!(
            (before..=after).contains(&secs) || after < before,
            "the real time of day ({secs}), not the holiday midnight"
        );
    }

    #[test]
    fn test_holiday_leaves_close_code_handling_unchanged() {
        let [today, tomorrow] = today_and_tomorrow_ist();
        let _guard = TestCalendarGuard::install(calendar_with_holidays(&[
            today.as_str(),
            tomorrow.as_str(),
        ]));
        let (mut s, now) = live_supervisor(DhanEndpointType::MainFeed, 1);
        assert!(
            matches!(
                s.on_event(
                    ConnEvent::Disconnected {
                        code: Some(DisconnectCode::AccessTokenInvalid),
                    },
                    now,
                ),
                SupervisorAction::RefreshTokenThenDial { .. }
            ),
            "a close code is acted on as on any other day"
        );
    }

    #[test]
    fn test_wave42_silence_calendar_drill_break_and_gap_peak_day_reset() {
        use crate::websocket::pool_supervisor::frame_gap_peak_secs;
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };

        struct TestHooksGuard;
        impl Drop for TestHooksGuard {
            fn drop(&mut self) {
                TEST_STREAMING.with(|s| s.set(false));
                TEST_UNIX_SECS.with(|s| s.set(None));
            }
        }
        let _hooks = TestHooksGuard;

        // 1. Single-clock midnight derivation never splits day and secs_of_day across a boundary.
        let before_midnight = HOLIDAY_10AM_UNIX - 10 * 3600 - 1; // 2026-10-19 23:59:59 IST
        let (day_before, sod_before) = ist_day_and_secs_from_unix(before_midnight);
        let (day_at, sod_at) = ist_day_and_secs_from_unix(before_midnight + 1);
        assert_eq!(sod_before, 86_399);
        assert_eq!(sod_at, 0);
        assert_eq!(day_at, day_before + 1);

        // 2. Drill break returns SessionClock::ZERO even when streaming evidence is true.
        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![tickvault_common::config::MuhuratTradingEntry {
                date: "2026-05-16".to_string(),
                name: "Drill".to_string(),
                session_start_ist: "09:15".to_string(),
                session_end_ist: "12:30".to_string(),
            }],
            nse_mock_trading_dates: vec![],
        };
        let special = SpecialSessionsConfig {
            days: vec![SpecialDayEntry {
                date: "2026-05-16".to_string(),
                kind: SpecialDayKind::Drill,
                circular: "NSE/TEST".to_string(),
                break_start_ist: "10:00".to_string(),
                break_end_ist: "11:30".to_string(),
            }],
            ..SpecialSessionsConfig::default()
        };
        let calendar = TradingCalendar::from_config(&cfg)
            .and_then(|c| c.with_special_days(&special))
            .expect("drill calendar builds");
        let _cal_guard = TestCalendarGuard::install(calendar);

        let drill_midnight_utc = chrono::NaiveDate::from_ymd_opt(2026, 5, 16)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .expect("date")
            .and_utc()
            .timestamp()
            - IST_UTC_OFFSET_SECONDS_I64;
        let monday_midnight_utc = drill_midnight_utc + 2 * 86_400; // 2026-05-18 (Monday)

        // During break (10:30 IST = 37_800), streaming = true must STILL yield SessionClock::ZERO.
        TEST_STREAMING.with(|s| s.set(true));
        TEST_UNIX_SECS.with(|s| s.set(Some(drill_midnight_utc + 37_800)));
        assert_eq!(
            session_clock_now(),
            SessionClock::ZERO,
            "drill break must not be overridden by streaming evidence"
        );
        TEST_STREAMING.with(|s| s.set(false));

        // 3. ConnectionSupervisor gap_peak_ms persists across same-IST-day drill break close->reopen
        //    and resets only on a strictly newer IST day rollover.
        let slot_idx = 26_u8;
        let (mut sup, t0) = live_supervisor(DhanEndpointType::MainFeed, slot_idx);

        // Part 1 open (09:30 IST = 34_200): establish a 6s frame gap peak.
        TEST_UNIX_SECS.with(|s| s.set(Some(drill_midnight_utc + 34_200)));
        assert_eq!(sup.poll(t0), SupervisorAction::Continue);
        let _ = sup.on_event(ConnEvent::FrameReceived, t0 + Duration::from_secs(1));
        let _ = sup.on_event(ConnEvent::FrameReceived, t0 + Duration::from_secs(7));
        assert_eq!(
            frame_gap_peak_secs(slot_idx),
            Some(6),
            "part 1 peak recorded"
        );

        // Enter drill break (10:30 IST = 37_800): confirmed window closes.
        TEST_UNIX_SECS.with(|s| s.set(Some(drill_midnight_utc + 37_800)));
        assert_eq!(
            sup.poll(t0 + Duration::from_secs(8)),
            SupervisorAction::Continue
        );
        assert_eq!(
            frame_gap_peak_secs(slot_idx),
            Some(6),
            "peak preserved while break is active"
        );

        // Part 2 reopens on the SAME IST day (11:45 IST = 42_300): peak must NOT reset!
        TEST_UNIX_SECS.with(|s| s.set(Some(drill_midnight_utc + 42_300)));
        assert_eq!(
            sup.poll(t0 + Duration::from_secs(9)),
            SupervisorAction::Continue
        );
        assert_eq!(
            frame_gap_peak_secs(slot_idx),
            Some(6),
            "same-IST-day drill reopen must not wipe gap_peak_ms"
        );

        // Next trading day (Monday 09:30 IST): IST day strictly advances -> peak resets to 0.
        TEST_UNIX_SECS.with(|s| s.set(Some(monday_midnight_utc + 34_200)));
        assert_eq!(
            sup.poll(t0 + Duration::from_secs(10)),
            SupervisorAction::Continue
        );
        assert_eq!(
            frame_gap_peak_secs(slot_idx),
            Some(0),
            "new IST day must reset gap_peak_ms"
        );

        // Establish a 4s peak on Monday, then step clock backward to Sunday (1 day earlier):
        // backward day step must NOT wipe Monday's peak.
        let _ = sup.on_event(ConnEvent::FrameReceived, t0 + Duration::from_secs(11));
        let _ = sup.on_event(ConnEvent::FrameReceived, t0 + Duration::from_secs(15));
        assert_eq!(frame_gap_peak_secs(slot_idx), Some(4));
        TEST_UNIX_SECS.with(|s| s.set(Some(drill_midnight_utc + 42_300)));
        assert_eq!(
            sup.poll(t0 + Duration::from_secs(16)),
            SupervisorAction::Continue
        );
        assert_eq!(
            frame_gap_peak_secs(slot_idx),
            Some(4),
            "backward IST day step must not reset gap_peak_ms"
        );
    }

    /// Kills live mutation run 51614247606 missed mutants on
    /// `DhanFeedSocket::last_close_detail` (`None` -> `Some("")` / `Some("xyzzy")`).
    #[test]
    fn test_wave42_dhan_feed_socket_default_last_close_detail_is_none() {
        use crate::websocket::pool_supervisor::{
            DhanFeedSocket, SocketEvent, SocketFailure, SubscribeInstrument, WriteTicket,
        };
        use bytes::Bytes;

        struct DefaultDetailSocket;

        impl DhanFeedSocket for DefaultDetailSocket {
            async fn connect(&mut self) -> Result<(), SocketFailure> {
                Ok(())
            }
            fn write_generation(&self) -> u64 {
                1
            }
            fn send_subscribe(&mut self, _batch: &[SubscribeInstrument]) -> WriteTicket {
                WriteTicket::resolved(1, Ok(()))
            }
            fn send_ping(&mut self) -> WriteTicket {
                WriteTicket::resolved(1, Ok(()))
            }
            async fn recv(&mut self) -> SocketEvent {
                SocketEvent::KeepAlive
            }
            async fn close<F>(&mut self, _on_frame: F) -> Option<DisconnectCode>
            where
                F: FnMut(Bytes) + Send,
            {
                None
            }
            fn take_owed_close(&mut self) -> Option<DisconnectCode> {
                None
            }
        }

        let socket = DefaultDetailSocket;
        assert_eq!(socket.last_close_detail(), None);
        assert_eq!(socket.last_dial_failure_reason(), "unknown");
    }

    /// Red-Team Chaos #H3: a backward NTP clock step (> SIBLING_FUTURE_SKEW_MS)
    /// must escape both `poll_with` confirmed spacing and
    /// `request_data_silence_redial_in` cooldown instead of locking out redials
    /// for the size of the backward jump.
    #[test]
    fn test_wave42_chaos_h3_backward_ntp_step_escapes_silence_redial_lockout() {
        use crate::websocket::pool_supervisor::{
            CONFIRMED_SPACING_KINDS, DataSilenceRefusal, FrameSilenceFastPath, GHOST_REDIAL_SLOTS,
            MAIN_FEED_CONFIRMED_MIN_HELD, SIBLING_FUTURE_SKEW_MS, SiblingEvidence, SilenceInputs,
            request_data_silence_redial_in,
        };
        use std::sync::atomic::AtomicI64;

        // Part 1: `request_data_silence_redial_in` cooldown escape on backward NTP step.
        let pending: [AtomicU64; GHOST_REDIAL_SLOTS] =
            [const { AtomicU64::new(0) }; GHOST_REDIAL_SLOTS];
        let last: [AtomicI64; GHOST_REDIAL_SLOTS] =
            [const { AtomicI64::new(0) }; GHOST_REDIAL_SLOTS];
        let base_ms: i64 = 1_800_000_000_000;
        assert_eq!(
            request_data_silence_redial_in(&pending, &last, 10, base_ms, false, 1),
            Ok(())
        );
        // Simulate connection task taking the pending request.
        pending[10].store(0, Ordering::Release);
        // Within future skew tolerance (-5_000 ms): still CoolingDown.
        assert_eq!(
            request_data_silence_redial_in(
                &pending,
                &last,
                10,
                base_ms - SIBLING_FUTURE_SKEW_MS,
                false,
                2
            ),
            Err(DataSilenceRefusal::CoolingDown)
        );
        // Backward NTP jump past skew tolerance: escapes CoolingDown and updates `last`.
        let stepped_back_ms = base_ms - SIBLING_FUTURE_SKEW_MS - 1;
        assert_eq!(
            request_data_silence_redial_in(&pending, &last, 10, stepped_back_ms, false, 2),
            Ok(())
        );
        assert_eq!(last[10].load(Ordering::Relaxed), stepped_back_ms);

        // Part 2: `ConnectionSupervisor::poll_with` confirmed spacing escape on backward NTP step.
        let (mut sup, t0) = live_supervisor(DhanEndpointType::MainFeed, 0);
        sup.set_frame_silence_gate(FrameSilenceGate::AlwaysOn);
        sup.set_silence_evidence(SiblingEvidence::Pool);
        sup.set_fast_path(FrameSilenceFastPath::Act);
        sup.set_held_instruments(MAIN_FEED_CONFIRMED_MIN_HELD);
        // First frame marks socket healthy; then stay silent past confirmed threshold (60 s)
        // while keeping transport alive via keepalive pings.
        let _ = sup.on_event(ConnEvent::FrameReceived, t0);
        let mut at = t0;
        for _ in 0..4 {
            at += Duration::from_secs(20);
            let _ = sup.on_event(ConnEvent::KeepAliveReceived, at);
        }
        // `at` is now t0 + 80 s (past 60 s confirmed threshold, below 300 s fallback).
        let spacing: [AtomicI64; CONFIRMED_SPACING_KINDS] =
            [AtomicI64::new(base_ms), AtomicI64::new(0)];
        let make_stamps = |now_ms: i64| {
            let mut stamps = [0_i64; GHOST_REDIAL_SLOTS];
            // Two live MainFeed siblings (global indices 1 and 2).
            stamps[1] = now_ms - 1_000;
            stamps[2] = now_ms - 1_000;
            stamps
        };

        // Within skew (-SIBLING_FUTURE_SKEW_MS): spacing slot still holds -> Continue.
        let skew_ms = base_ms - SIBLING_FUTURE_SKEW_MS;
        let act_skew = sup.poll_with(at, || SilenceInputs {
            wall_ms: skew_ms,
            overflow_or_halted: false,
            stamps: make_stamps(skew_ms),
            spacing: &spacing,
        });
        assert_eq!(
            act_skew,
            SupervisorAction::Continue,
            "within skew tolerance spacing must still hold"
        );

        // Beyond backward NTP step (-SIBLING_FUTURE_SKEW_MS - 1): escapes lockout and redials!
        let act_step = sup.poll_with(at, || SilenceInputs {
            wall_ms: stepped_back_ms,
            overflow_or_halted: false,
            stamps: make_stamps(stepped_back_ms),
            spacing: &spacing,
        });
        assert!(
            matches!(act_step, SupervisorAction::SleepThenDial { .. }),
            "backward NTP step must escape confirmed spacing lockout, got {act_step:?}"
        );
        assert_eq!(spacing[0].load(Ordering::Acquire), stepped_back_ms);
    }

    #[test]
    fn test_current_ist_day_advances_across_ist_midnight() {
        struct UnixSecsGuard;
        impl Drop for UnixSecsGuard {
            fn drop(&mut self) {
                TEST_UNIX_SECS.with(|s| s.set(None));
            }
        }
        let _guard = UnixSecsGuard;

        // 2026-10-19 23:59:59 IST vs 2026-10-20 00:00:00 IST.
        let before_midnight = HOLIDAY_10AM_UNIX - 10 * 3600 - 1;
        TEST_UNIX_SECS.with(|s| s.set(Some(before_midnight)));
        let day_before = current_ist_day();
        assert_eq!(day_before, ist_day_and_secs_from_unix(before_midnight).0);

        TEST_UNIX_SECS.with(|s| s.set(Some(before_midnight + 1)));
        let day_after = current_ist_day();
        assert_eq!(day_after, day_before + 1);
    }

    #[test]
    fn test_session_clock_and_day_now_returns_consistent_clock_and_day() {
        struct ClockHooksGuard;
        impl Drop for ClockHooksGuard {
            fn drop(&mut self) {
                TEST_STREAMING.with(|s| s.set(false));
                TEST_UNIX_SECS.with(|s| s.set(None));
            }
        }
        let _hooks = ClockHooksGuard;
        let _cal = TestCalendarGuard::install(calendar_with_holidays(&["2026-10-20"]));

        // Regular trading day (2026-10-19 10:00 IST): non-zero clock paired with that IST day.
        let trading_10am = HOLIDAY_10AM_UNIX - 86_400;
        let (expected_trading_day, expected_sod) = ist_day_and_secs_from_unix(trading_10am);
        TEST_UNIX_SECS.with(|s| s.set(Some(trading_10am)));
        let (clock_trading, day_trading) = session_clock_and_day_now();
        assert_eq!(day_trading, expected_trading_day);
        assert_eq!(clock_trading.secs_of_day, expected_sod);
        assert_eq!(clock_trading.muhurat_window, None);

        // Listed holiday (2026-10-20 10:00 IST) without streaming evidence: SessionClock::ZERO
        // paired with the strictly next IST day derived from the same clock read.
        TEST_UNIX_SECS.with(|s| s.set(Some(HOLIDAY_10AM_UNIX)));
        let (clock_holiday, day_holiday) = session_clock_and_day_now();
        assert_eq!(day_holiday, expected_trading_day + 1);
        assert_eq!(clock_holiday, SessionClock::ZERO);
    }
}
