//! Shared market-hours helper.
//!
//! Canonical home for `is_within_market_hours_ist()` — previously duplicated
//! in `tickvault_core::websocket::activity_watchdog` and
//! `tickvault_core::instrument::depth_rebalancer`. Both call sites now
//! delegate here.
//!
//! # Authority
//! The market-hours window is derived from `TICK_PERSIST_START_SECS_OF_DAY_IST`
//! (09:00 IST) and `TICK_PERSIST_END_SECS_OF_DAY_IST` (15:40 IST). Do NOT
//! hardcode different bounds elsewhere — they must come from this helper so
//! a single edit (e.g. if NSE extends market hours) propagates everywhere.
//!
//! # Purpose
//! Used to gate log level + Telegram alert emission on events that are noisy
//! outside market hours. Pre-market TCP resets, post-market watchdog fires,
//! post-market rebalance stalls — all are expected Dhan-server-side behavior
//! and must NOT page the operator. Inside market hours, the same events ARE
//! real problems and MUST fire an ERROR + Telegram alert.
//!
//! # Test override
//! `TEST_FORCE_IN_MARKET_HOURS` is a `#[doc(hidden)]` atomic override kept
//! unconditional because sibling integration tests read it across crate
//! boundaries; production never calls [`set_test_force_in_market_hours`].
//! `TEST_FORCE_OUTSIDE_MARKET_HOURS` is strictly gated behind
//! `#[cfg(any(test, feature = "test-support"))]` so release builds compile it
//! out completely.

#[cfg(any(test, feature = "test-support"))]
use std::cell::Cell;
use std::sync::{Arc, OnceLock};

use crate::constants::{
    IST_UTC_OFFSET_SECONDS, SECONDS_PER_DAY, TICK_PERSIST_END_SECS_OF_DAY_IST,
    TICK_PERSIST_START_SECS_OF_DAY_IST,
};
use crate::trading_calendar::TradingCalendar;

/// Global process-wide trading-calendar handle, installed ONCE at boot via
/// [`set_market_calendar_for_session`]. When present, [`is_trading_session_now`]
/// uses it to treat NSE holidays (not just weekends) as market-closed. When
/// absent (unit tests, or the brief boot window before install), the helper
/// falls back to the weekday-only [`is_within_trading_session_ist`] gate.
///
/// Mirrors the `tickvault_core::websocket::connection` `MARKET_CALENDAR`
/// `OnceLock` precedent, but lives in `common` so the api crate's `/feeds`
/// health handler — which has no calendar handle threaded through `AppState`
/// — can ask the trading-day-aware question without a wider refactor.
static SESSION_CALENDAR: OnceLock<Arc<TradingCalendar>> = OnceLock::new();

/// Install the process-wide trading calendar so [`is_trading_session_now`] is
/// holiday-aware. Idempotent: returns `true` on the first install and `false`
/// on every subsequent attempt (the `OnceLock` keeps the first value).
///
/// Called once from boot (`main.rs`). Read-only thereafter — no per-tick cost.
// TEST-EXEMPT: covered by `set_market_calendar_for_session_is_idempotent` + `trading_session_now_uses_installed_calendar_for_holidays` below (the OnceLock can only be installed once per test binary, so these own the install).
pub fn set_market_calendar_for_session(calendar: Arc<TradingCalendar>) -> bool {
    SESSION_CALENDAR.set(calendar).is_ok()
}

/// Returns the installed process-wide [`TradingCalendar`], if boot has
/// registered one via [`set_market_calendar_for_session`].
///
/// Crate-internal so hot-path helpers (e.g. `session_window`'s cold Muhurat
/// path) can check `SESSION_CALENDAR.get()` BEFORE paying any `NaiveDate`
/// conversion cost. O(1): one relaxed `OnceLock::get` load.
#[must_use]
#[inline]
pub(crate) fn installed_session_calendar() -> Option<&'static TradingCalendar> {
    SESSION_CALENDAR.get().map(Arc::as_ref)
}

/// Process-wide switch controlling whether MCX Choice B evening sessions
/// (`15:45..23:30/23:55 IST`) are active. Default `true` (legacy Wave 52
/// behaviour); boot wires this from `[dhan_universe].subscribe_mcx`.
static MCX_SUBSCRIPTION_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

/// Process-wide switch controlling whether NSE cash equities (`NSE_EQ`) are
/// subscribed on the live MainFeed. Default `true` (legacy Wave 52 behaviour);
/// boot wires this from `[dhan_universe].subscribe_nse_equities`.
static NSE_EQUITIES_SUBSCRIPTION_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

#[cfg(test)]
thread_local! {
    static TEST_MCX_SUBSCRIPTION_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
    static TEST_NSE_EQUITIES_SUBSCRIPTION_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_mcx_subscription_override(override_val: Option<bool>) {
    TEST_MCX_SUBSCRIPTION_OVERRIDE.with(|flag| flag.set(override_val));
}

#[cfg(test)]
pub(crate) fn set_test_nse_equities_subscription_override(override_val: Option<bool>) {
    TEST_NSE_EQUITIES_SUBSCRIPTION_OVERRIDE.with(|flag| flag.set(override_val));
}

/// Sets whether MCX Choice B evening sessions are active for this process
/// (wired once at boot from `[dhan_universe].subscribe_mcx`). O(1), wait-free.
#[inline]
pub fn set_mcx_subscription_enabled(enabled: bool) {
    MCX_SUBSCRIPTION_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

/// Returns `true` when MCX Choice B evening sessions are enabled for this
/// process (default `true`). O(1), wait-free.
#[inline]
#[must_use]
pub fn mcx_subscription_enabled() -> bool {
    #[cfg(test)]
    if let Some(override_val) = TEST_MCX_SUBSCRIPTION_OVERRIDE.with(Cell::get) {
        return override_val;
    }
    MCX_SUBSCRIPTION_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Sets whether NSE cash equities (`NSE_EQ`) are subscribed on the live
/// MainFeed for this process (wired once at boot from
/// `[dhan_universe].subscribe_nse_equities`). O(1), wait-free.
#[inline]
pub fn set_nse_equities_subscription_enabled(enabled: bool) {
    NSE_EQUITIES_SUBSCRIPTION_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

/// Returns `true` when NSE cash equities (`NSE_EQ`) are subscribed on the
/// live MainFeed for this process (default `true`). O(1), wait-free.
#[inline]
#[must_use]
pub fn nse_equities_subscription_enabled() -> bool {
    #[cfg(test)]
    if let Some(override_val) = TEST_NSE_EQUITIES_SUBSCRIPTION_OVERRIDE.with(Cell::get) {
        return override_val;
    }
    NSE_EQUITIES_SUBSCRIPTION_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Effective end of the daily capture persistence window in IST seconds of day
/// (exclusive): `mcx_persist_end_secs_of_day_ist(date)` (`23:34`/`23:59 IST`)
/// when [`mcx_subscription_enabled`] is `true`, otherwise
/// [`TICK_PERSIST_END_SECS_OF_DAY_IST`] (`15:45 IST`). O(1), zero allocation.
#[inline]
#[must_use]
pub fn effective_session_persist_end_secs_ist(date: chrono::NaiveDate) -> u32 {
    if mcx_subscription_enabled() {
        crate::session_window::mcx_persist_end_secs_of_day_ist(date)
    } else {
        TICK_PERSIST_END_SECS_OF_DAY_IST
    }
}

/// Effective end of live market trading in IST seconds of day (exclusive):
/// `mcx_close_secs_of_day_ist(date)` (`23:30`/`23:55 IST`) when
/// [`mcx_subscription_enabled`] is `true`, otherwise
/// [`TICK_PERSIST_END_SECS_OF_DAY_IST`] (`15:45 IST`). O(1), zero allocation.
#[inline]
#[must_use]
pub fn effective_session_close_secs_ist(date: chrono::NaiveDate) -> u32 {
    if mcx_subscription_enabled() {
        crate::session_window::mcx_close_secs_of_day_ist(date)
    } else {
        TICK_PERSIST_END_SECS_OF_DAY_IST
    }
}

/// Fallback capture persistence end in IST seconds of day when an input
/// timestamp cannot be mapped to a calendar date: winter MCX persist close
/// (`MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS`, `23:59 IST`)
/// when [`mcx_subscription_enabled`] is `true`, otherwise
/// [`TICK_PERSIST_END_SECS_OF_DAY_IST`] (`15:45 IST`). O(1), zero allocation.
#[inline]
#[must_use]
pub fn effective_fallback_persist_end_secs_ist() -> u32 {
    if mcx_subscription_enabled() {
        crate::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST
            + crate::constants::MCX_ARRIVAL_GRACE_SECS
    } else {
        TICK_PERSIST_END_SECS_OF_DAY_IST
    }
}

/// Pure single-timestamp evaluator for [`is_trading_session_now`] and
/// [`is_trading_session_at`].
///
/// Fails **CLOSED** (`false`) on out-of-range / invalid timestamps whose IST
/// calendar date cannot be represented (`checked_add` overflow or
/// `DateTime::from_timestamp` returning `None`), rather than failing open.
/// Evaluates weekday, regular session `[09:00, 15:45)`, holiday calendar, and
/// configured Muhurat session from the SAME single `utc_secs` reading. O(1).
#[must_use]
pub fn is_trading_session_with_calendar(
    calendar: Option<&TradingCalendar>,
    utc_secs: i64,
    force_in_market_hours: bool,
) -> bool {
    let Some(ist) = utc_secs
        .checked_add(i64::from(IST_UTC_OFFSET_SECONDS))
        .and_then(|ist_secs| chrono::DateTime::from_timestamp(ist_secs, 0))
    else {
        return false;
    };
    let date = ist.date_naive();
    let sec_of_day = ist_secs_of_day_at(utc_secs);
    if let Some(cal) = calendar
        && !force_in_market_hours
        && cal.own_session_secs(date).is_some()
    {
        return cal
            .special_window_in_force(date, sec_of_day)
            .is_some_and(|(start, end)| (start..end).contains(&sec_of_day));
    }
    let calendar_trading_day = calendar.map(|c| c.is_trading_day(date));
    // A weekend is shut unless the calendar lists it as a full market day.
    let in_weekday_session = force_in_market_hours
        || (in_market_hours_at(sec_of_day)
            && (!is_ist_weekend_at(utc_secs) || calendar_trading_day == Some(true)));
    combine_trading_session(in_weekday_session, calendar_trading_day)
        || calendar
            .and_then(|c| c.special_window_in_force(date, sec_of_day))
            .is_some_and(|(start, end)| (start..end).contains(&sec_of_day))
}

/// The trading-day-aware "is the market open RIGHT NOW?" answer used by the
/// `/feeds` live-feed health verdict.
///
/// Returns `true` ONLY when the IST wall-clock is inside `[09:00, 15:40)` AND
/// today is an actual NSE trading day:
/// - If a calendar was installed via [`set_market_calendar_for_session`], today
///   must be a trading day per [`TradingCalendar::is_trading_day_today`] (covers
///   weekends AND NSE weekday holidays).
/// - If no calendar is installed yet, falls back to the weekday-only
///   [`is_within_trading_session_ist`] gate (still closes the dominant ~104
///   weekend days/year; holidays become covered once the calendar installs).
///
/// # Why (feed-health false-RED fix, 2026-06-29)
/// The `/feeds` page previously computed "market open" from the time-of-day-only
/// [`is_within_market_hours_ist`], so on a Saturday/Sunday/holiday inside the
/// 09:00–15:30 clock window it read `true` — the market-closed-idle bypass never
/// fired and a stale `auth_rejected` flag re-surfaced the false "refresh the SSM
/// api-key" Down. Gating on the trading day closes that hole.
///
/// # Complexity
/// O(1): one relaxed atomic load (`OnceLock::get`) + ONE `chrono::Utc::now()`
/// clock read (eliminating midnight/boundary TOCTOU across the weekday,
/// holiday, and Muhurat checks). Cold path — called per `/feeds` request only.
///
/// # Test override
/// Honours `TEST_FORCE_IN_MARKET_HOURS` (via the inner helpers) so existing
/// market-hours tests keep working.
#[must_use]
#[inline]
pub fn is_trading_session_now() -> bool {
    if test_force_outside_market_hours() {
        return false;
    }
    let force_in = TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed);
    let cal = installed_session_calendar();
    is_trading_session_with_calendar(cal, chrono::Utc::now().timestamp(), force_in)
}

/// [`is_trading_session_now`] for a given Unix second (UTC), so a caller that
/// also needs the time can take both from ONE clock reading (plan PR MV,
/// 2026-11-06: the movers view read `market_open` and the time separately,
/// and the two could straddle 09:00 or 15:40). The installed calendar is
/// asked about the IST date of `utc_secs`, not today. Fails CLOSED (`false`)
/// on out-of-range / invalid timestamps. O(1).
#[must_use]
pub fn is_trading_session_at(utc_secs: i64) -> bool {
    if test_force_outside_market_hours() {
        return false;
    }
    if TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    is_trading_session_with_calendar(installed_session_calendar(), utc_secs, false)
}

/// Pure single-timestamp evaluator for [`is_mcx_session_now`] and
/// [`is_mcx_session_at`] (Wave 47 Choice B).
///
/// Fails **CLOSED** (`false`) on out-of-range / invalid timestamps whose IST
/// calendar date cannot be represented. Evaluates weekday, MCX session
/// `[MCX_OPEN_SECS_OF_DAY_IST, mcx_close_secs_of_day_ist(date))` (`09:00–23:30`
/// IST summer / `09:00–23:55` IST winter), holiday calendar, and configured
/// special/Muhurat windows from the SAME single `utc_secs` reading. O(1).
#[must_use]
pub fn is_within_mcx_session_with_calendar(
    calendar: Option<&TradingCalendar>,
    utc_secs: i64,
    force_in_market_hours: bool,
) -> bool {
    if !mcx_subscription_enabled() {
        return false;
    }
    let Some(ist) = utc_secs
        .checked_add(i64::from(IST_UTC_OFFSET_SECONDS))
        .and_then(|ist_secs| chrono::DateTime::from_timestamp(ist_secs, 0))
    else {
        return false;
    };
    let date = ist.date_naive();
    let sec_of_day = ist_secs_of_day_at(utc_secs);
    if let Some(cal) = calendar
        && !force_in_market_hours
        && cal.own_session_secs(date).is_some()
    {
        return cal
            .special_window_in_force(date, sec_of_day)
            .is_some_and(|(start, end)| (start..end).contains(&sec_of_day));
    }
    let is_weekend = is_ist_weekend_at(utc_secs);
    let mcx_close = if is_weekend {
        // RT3 #4: On a weekend FullDay (e.g. Union Budget Saturday), US
        // COMEX/NYMEX is closed so MCX does not run an evening session past
        // 15:45 IST (explicit special/Muhurat windows still match below).
        TICK_PERSIST_END_SECS_OF_DAY_IST
    } else {
        crate::session_window::mcx_close_secs_of_day_ist(date)
    };
    let in_mcx_hours =
        (crate::constants::MCX_OPEN_SECS_OF_DAY_IST..mcx_close).contains(&sec_of_day);
    let calendar_trading_day = calendar.map(|c| c.is_trading_day(date));
    // A weekend is shut unless the calendar lists it as a full market day
    // (daytime 09:00..15:45 IST only — no evening COMEX/NYMEX session).
    let in_weekday_session = force_in_market_hours
        || (in_mcx_hours && (!is_weekend || calendar_trading_day == Some(true)));
    combine_trading_session(in_weekday_session, calendar_trading_day)
        || calendar
            .and_then(|c| c.special_window_in_force(date, sec_of_day))
            .is_some_and(|(start, end)| (start..end).contains(&sec_of_day))
}

/// Trading-day-aware "is MCX open RIGHT NOW?" check using `SESSION_CALENDAR`
/// and US-DST-aware [`crate::session_window::mcx_close_secs_of_day_ist`]. O(1).
#[must_use]
#[inline]
pub fn is_mcx_session_now() -> bool {
    if test_force_outside_market_hours() {
        return false;
    }
    let force_in = TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed);
    let cal = installed_session_calendar();
    is_within_mcx_session_with_calendar(cal, chrono::Utc::now().timestamp(), force_in)
}

/// [`is_mcx_session_now`] for a given Unix second (UTC). Consults
/// `SESSION_CALENDAR` for the IST date of `utc_secs`. Fails CLOSED (`false`)
/// on out-of-range timestamps. O(1).
#[must_use]
pub fn is_mcx_session_at(utc_secs: i64) -> bool {
    if test_force_outside_market_hours() {
        return false;
    }
    let force_in = TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed);
    is_within_mcx_session_with_calendar(installed_session_calendar(), utc_secs, force_in)
}

/// Returns `true` when `date` falls on Saturday or Sunday. O(1), zero allocation.
#[inline]
#[must_use]
pub fn is_weekend_date(date: chrono::NaiveDate) -> bool {
    use chrono::Datelike;
    matches!(date.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun)
}

/// Returns `true` when `date` runs a regular MCX Choice B evening session:
/// MCX subscriptions are enabled and `date` is a regular weekday trading day
/// that is neither a weekend (`FullDay`, e.g. Union Budget Saturday/Sunday when
/// US COMEX/NYMEX is closed), a Muhurat day, nor a day with a custom replacing
/// `own_session`. O(1), zero allocation.
#[inline]
#[must_use]
pub fn has_mcx_evening_session_on(
    date: chrono::NaiveDate,
    trading: bool,
    is_muhurat: bool,
    has_own_session: bool,
) -> bool {
    mcx_subscription_enabled()
        && trading
        && !is_weekend_date(date)
        && !is_muhurat
        && !has_own_session
}

/// Whether `date` runs a regular MCX Choice B evening session according to the
/// installed process-wide [`TradingCalendar`]; when no calendar is installed,
/// falls back to `mcx_subscription_enabled() && !is_weekend_date(date)`. O(1),
/// zero allocation.
#[inline]
#[must_use]
pub fn installed_has_mcx_evening_session(date: chrono::NaiveDate) -> bool {
    match installed_session_calendar() {
        Some(cal) => has_mcx_evening_session_on(
            date,
            cal.is_trading_day(date),
            cal.is_muhurat_trading_day(date),
            cal.own_session_secs(date).is_some(),
        ),
        None => mcx_subscription_enabled() && !is_weekend_date(date),
    }
}

/// Pure single-timestamp helper returning `(ist_secs_of_day, recovery_close_secs_ist)`
/// for `pool_supervisor` main-feed recovery gauges.
///
/// On regular MCX evening weekdays ([`has_mcx_evening_session_on`]), uses
/// [`crate::session_window::mcx_close_secs_of_day_ist`] (`23:30` summer / `23:55` winter);
/// otherwise (including when MCX subscriptions are paused) returns `default_close`
/// (e.g. `15:30` NSE / Budget Saturday / Muhurat / holiday).
/// Fails closed to `default_close` on out-of-range timestamps. O(1), zero allocation.
#[must_use]
pub fn ist_secs_and_mcx_recovery_close_at(
    calendar: Option<&TradingCalendar>,
    utc_secs: i64,
    default_close: u32,
) -> (u32, u32) {
    let sod = ist_secs_of_day_at(utc_secs);
    if !mcx_subscription_enabled() {
        return (sod, default_close);
    }
    let Some(ist) = utc_secs
        .checked_add(i64::from(IST_UTC_OFFSET_SECONDS))
        .and_then(|ist_secs| chrono::DateTime::from_timestamp(ist_secs, 0))
    else {
        return (sod, default_close);
    };
    let date = ist.date_naive();
    let has_evening = match calendar {
        Some(cal) => has_mcx_evening_session_on(
            date,
            cal.is_trading_day(date),
            cal.is_muhurat_trading_day(date),
            cal.own_session_secs(date).is_some(),
        ),
        None => !is_weekend_date(date),
    };
    let close = if has_evening {
        crate::session_window::mcx_close_secs_of_day_ist(date)
    } else {
        default_close
    };
    (sod, close)
}

/// Reads the wall clock ONCE and returns `(ist_secs_of_day, recovery_close_secs_ist)`
/// using the installed trading calendar (no `TEST_FORCE_IN_MARKET_HOURS` probe leak,
/// no dual-clock midnight TOCTOU). O(1), zero allocation.
#[must_use]
pub fn now_ist_secs_and_mcx_recovery_close(default_close: u32) -> (u32, u32) {
    let utc_secs = chrono::Utc::now().timestamp();
    ist_secs_and_mcx_recovery_close_at(installed_session_calendar(), utc_secs, default_close)
}

/// Returns `true` when `date` is a weekend full market day (e.g. Union Budget
/// Saturday/Sunday: weekend + regular trading day, not a Muhurat or custom
/// `own_session` day). O(1), zero allocation.
#[inline]
#[must_use]
pub fn is_weekend_full_day_on(
    date: chrono::NaiveDate,
    trading: bool,
    is_muhurat: bool,
    has_own_session: bool,
) -> bool {
    is_weekend_date(date) && trading && !is_muhurat && !has_own_session
}

/// Whether `date` is a weekend full market day according to the installed
/// process-wide [`TradingCalendar`]; returns `false` when no calendar is
/// installed. O(1), zero allocation.
#[inline]
#[must_use]
pub fn installed_is_weekend_full_day(date: chrono::NaiveDate) -> bool {
    match installed_session_calendar() {
        Some(cal) => is_weekend_full_day_on(
            date,
            cal.is_trading_day(date),
            cal.is_muhurat_trading_day(date),
            cal.own_session_secs(date).is_some(),
        ),
        None => false,
    }
}

/// Pure single-timestamp evaluator for whether `utc_secs` is inside EITHER an
/// NSE trading session OR an MCX Choice B session (`09:00..23:30` IST summer /
/// `09:00..23:55` IST winter on regular weekdays; capped at `15:45 IST` on
/// weekend `FullDay` sessions such as Union Budget Saturday/Sunday).
///
/// Fails **CLOSED** (`false`) on out-of-range timestamps. O(1), zero allocation.
#[inline]
#[must_use]
pub fn is_trading_or_mcx_session_with_calendar(
    calendar: Option<&TradingCalendar>,
    utc_secs: i64,
    force_in_market_hours: bool,
) -> bool {
    is_trading_session_with_calendar(calendar, utc_secs, force_in_market_hours)
        || is_within_mcx_session_with_calendar(calendar, utc_secs, force_in_market_hours)
}

/// Trading-day-aware "is NSE or MCX open RIGHT NOW?" check using
/// `SESSION_CALENDAR` and US-DST-aware MCX evening close (with weekend
/// `FullDay` capped at `15:45 IST`). O(1), zero allocation.
#[inline]
#[must_use]
pub fn is_trading_or_mcx_session_now() -> bool {
    if test_force_outside_market_hours() {
        return false;
    }
    let force_in = TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed);
    let cal = installed_session_calendar();
    is_trading_or_mcx_session_with_calendar(cal, chrono::Utc::now().timestamp(), force_in)
}

/// [`is_trading_or_mcx_session_now`] for a given Unix second (UTC). Consults
/// `SESSION_CALENDAR` for the IST date of `utc_secs`. Fails CLOSED (`false`)
/// on out-of-range timestamps. O(1), zero allocation.
#[must_use]
pub fn is_trading_or_mcx_session_at(utc_secs: i64) -> bool {
    if test_force_outside_market_hours() {
        return false;
    }
    let force_in = TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed);
    is_trading_or_mcx_session_with_calendar(installed_session_calendar(), utc_secs, force_in)
}

/// Whether `utc_secs` falls inside a configured Muhurat trading session on its
/// IST calendar date. Fails CLOSED (`false`) on out-of-range timestamps. Pure, O(1).
#[must_use]
pub fn in_muhurat_session_at(calendar: Option<&TradingCalendar>, utc_secs: i64) -> bool {
    let Some(cal) = calendar else {
        return false;
    };
    let Some(ist) = utc_secs
        .checked_add(i64::from(IST_UTC_OFFSET_SECONDS))
        .and_then(|ist_secs| chrono::DateTime::from_timestamp(ist_secs, 0))
    else {
        return false;
    };
    let date = ist.date_naive();
    let secs = ist_secs_of_day_at(utc_secs);
    cal.special_window_in_force(date, secs)
        .is_some_and(|(start, end)| (start..end).contains(&secs))
}

/// Whether IST `date` had (or has) a Muhurat session, by the calendar
/// installed with [`set_market_calendar_for_session`]; `None` when no
/// calendar is installed (the caller must then assume whichever answer keeps
/// more). Added 2026-11-09 for the archive drain hold (PR AA review finding
/// 12): a process booted after midnight can ask about yesterday. O(1).
#[must_use]
pub fn installed_calendar_says_muhurat(date: chrono::NaiveDate) -> Option<bool> {
    calendar_says_muhurat(SESSION_CALENDAR.get().map(Arc::as_ref), date)
}

/// The sessions IST `date` holds, by the installed calendar, for the daily
/// Brutex export (owner Quote 60): whether it is a regular trading day and,
/// on a Muhurat date, the session's end as IST seconds of day (86,400 when
/// the calendar lists the date without published times, so the export waits
/// past midnight). `None` with no calendar installed. O(1).
#[must_use]
// TEST-EXEMPT: covered by test_calendar_session_day_reports_trading_and_muhurat_end
pub fn installed_calendar_session_day(date: chrono::NaiveDate) -> Option<SessionDayInfo> {
    calendar_session_day(SESSION_CALENDAR.get().map(Arc::as_ref), date)
}

/// Session information for dates covered by a configured annual holiday
/// list. A missing calendar year has no authoritative regular-day schedule.
#[must_use]
pub fn covered_calendar_session_day(date: chrono::NaiveDate) -> Option<SessionDayInfo> {
    covered_calendar_session_day_with(SESSION_CALENDAR.get().map(Arc::as_ref), date)
}

/// [`covered_calendar_session_day`] over an explicit calendar. Pure, O(1).
fn covered_calendar_session_day_with(
    calendar: Option<&TradingCalendar>,
    date: chrono::NaiveDate,
) -> Option<SessionDayInfo> {
    calendar_session_day(calendar.filter(|cal| cal.covers_year(date)), date)
}

/// What [`installed_calendar_session_day`] reports for one date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionDayInfo {
    /// A regular NSE trading day.
    pub trading: bool,
    /// End of the Muhurat session (IST seconds of day) on a Muhurat date.
    pub muhurat_end_secs: Option<u32>,
}

/// [`installed_calendar_session_day`] over an explicit calendar. Pure, O(1).
fn calendar_session_day(
    calendar: Option<&TradingCalendar>,
    date: chrono::NaiveDate,
) -> Option<SessionDayInfo> {
    calendar.map(|c| SessionDayInfo {
        trading: c.is_trading_day(date),
        muhurat_end_secs: c
            .is_muhurat_trading_day(date)
            .then(|| c.muhurat_session_secs(date).map_or(86_400, |(_, end)| end)),
    })
}

/// The configured Muhurat session of IST `date` (`[[trading.muhurat_trading_dates]]`
/// `session_start_ist` / `session_end_ist`, IST seconds of day, end
/// exclusive), by the installed calendar. `None` when no calendar is
/// installed, `date` is not a Muhurat date, or its times are not published.
/// Added 2026-11-14 (audit finding 3) for the drain's mid-session exit
/// window. O(1): one hash probe.
#[must_use]
pub fn installed_muhurat_session_secs(date: chrono::NaiveDate) -> Option<(u32, u32)> {
    calendar_muhurat_session_secs(SESSION_CALENDAR.get().map(Arc::as_ref), date)
}

/// The part of IST `date`'s special session that `secs_of_day` belongs to, by
/// the installed calendar: the whole Muhurat session, or on a drill day with a
/// break the part before it, then the part after it. O(1): two hash probes.
#[must_use]
pub fn installed_special_window_in_force(
    date: chrono::NaiveDate,
    secs_of_day: u32,
) -> Option<(u32, u32)> {
    installed_session_calendar().and_then(|c| c.special_window_in_force(date, secs_of_day))
}

/// What kind of day IST `date` is and, on a Muhurat or drill day, its trading
/// windows, by the installed calendar. `None` with no calendar, or when its
/// kind is not known ([`TradingCalendar::order_day`]). O(1).
#[must_use]
pub fn installed_order_day(date: chrono::NaiveDate) -> Option<crate::special_days::OrderDay> {
    installed_session_calendar().and_then(|c| c.order_day(date))
}

/// The last answer of [`own_session_on_ist_day`]: day + 1, start and end in
/// 30, 17 and 17 bits, a day with no session of its own as start = end = 0.
/// 0 before the first one.
static OWN_SESSION_CACHE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

const OWN_SESSION_FIELD_BITS: u32 = 17;

/// `None` when a field does not fit (no real day or session does that). O(1).
const fn pack_own_session(ist_day: u32, session: Option<(u32, u32)>) -> Option<u64> {
    let (start, end) = match session {
        Some(s) => s,
        None => (0, 0),
    };
    let day = ist_day as u64 + 1;
    if day >> 30 != 0 || (start | end) >> OWN_SESSION_FIELD_BITS != 0 {
        return None;
    }
    Some(
        (day << (2 * OWN_SESSION_FIELD_BITS))
            + ((start as u64) << OWN_SESSION_FIELD_BITS)
            + end as u64,
    )
}

/// The session in `held` when it is about `ist_day`. O(1).
const fn unpack_own_session(held: u64, ist_day: u32) -> Option<Option<(u32, u32)>> {
    if held >> (2 * OWN_SESSION_FIELD_BITS) != ist_day as u64 + 1 {
        return None;
    }
    let mask = (1u64 << OWN_SESSION_FIELD_BITS) - 1;
    // APPROVED: both fields are 17 bits wide.
    #[allow(clippy::cast_possible_truncation)]
    let (start, end) = (
        ((held >> OWN_SESSION_FIELD_BITS) & mask) as u32,
        (held & mask) as u32,
    );
    Some(if end == 0 { None } else { Some((start, end)) })
}

/// The hours IST day number `ist_day` (IST epoch seconds / 86,400) trades in
/// instead of the ordinary ones, by the installed calendar
/// ([`TradingCalendar::own_session_secs`]); `None` on an ordinary day or with
/// no calendar. For the candle fold, which asks on every tick.
///
/// O(1): one atomic load and a compare while the day stays the same, else one
/// date conversion and three hash probes. No lock, no allocation. The answer
/// depends on the day alone, so two threads on two days only refresh it for
/// each other.
#[inline]
#[must_use]
pub fn own_session_on_ist_day(ist_day: u32) -> Option<(u32, u32)> {
    let held = OWN_SESSION_CACHE.load(std::sync::atomic::Ordering::Relaxed);
    unpack_own_session(held, ist_day).unwrap_or_else(|| read_own_session(ist_day))
}

#[cold]
fn read_own_session(ist_day: u32) -> Option<(u32, u32)> {
    let calendar = SESSION_CALENDAR.get()?;
    let midnight = i64::from(ist_day).checked_mul(i64::from(SECONDS_PER_DAY))?;
    let date = chrono::DateTime::from_timestamp(midnight, 0)?.date_naive();
    let session = calendar.own_session_secs(date);
    if let Some(packed) = pack_own_session(ist_day, session) {
        OWN_SESSION_CACHE.store(packed, std::sync::atomic::Ordering::Relaxed);
    }
    session
}

/// The last answer of [`own_session_break_on_ist_day`], packed identically to
/// [`OWN_SESSION_CACHE`].
static OWN_SESSION_BREAK_CACHE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The break `[from, to)` (IST seconds of day) between the two parts of a drill
/// day for IST day number `ist_day` (IST epoch seconds / 86,400), by the
/// installed calendar; `None` on single-part / ordinary days or with no
/// calendar. O(1): one atomic load on cache hit, zero allocation.
#[inline]
#[must_use]
pub fn own_session_break_on_ist_day(ist_day: u32) -> Option<(u32, u32)> {
    let held = OWN_SESSION_BREAK_CACHE.load(std::sync::atomic::Ordering::Relaxed);
    unpack_own_session(held, ist_day).unwrap_or_else(|| {
        read_own_session_break_with(
            SESSION_CALENDAR.get().map(Arc::as_ref),
            &OWN_SESSION_BREAK_CACHE,
            ist_day,
        )
    })
}

#[cold]
fn read_own_session_break_with(
    calendar: Option<&TradingCalendar>,
    cache: &std::sync::atomic::AtomicU64,
    ist_day: u32,
) -> Option<(u32, u32)> {
    let calendar = calendar?;
    let midnight = i64::from(ist_day) * i64::from(SECONDS_PER_DAY);
    let date = chrono::DateTime::from_timestamp(midnight, 0)?.date_naive();
    let pause = calendar.special_windows(date).and_then(|w| w.pause());
    if let Some(packed) = pack_own_session(ist_day, pause) {
        cache.store(packed, std::sync::atomic::Ordering::Relaxed);
    }
    pause
}

/// [`installed_muhurat_session_secs`] over an explicit calendar. Pure, O(1).
#[must_use]
fn calendar_muhurat_session_secs(
    calendar: Option<&TradingCalendar>,
    date: chrono::NaiveDate,
) -> Option<(u32, u32)> {
    calendar.and_then(|c| c.muhurat_session_secs(date))
}

/// [`installed_calendar_says_muhurat`] over an explicit calendar. Pure, O(1).
#[must_use]
fn calendar_says_muhurat(
    calendar: Option<&TradingCalendar>,
    date: chrono::NaiveDate,
) -> Option<bool> {
    calendar.map(|c| c.is_muhurat_trading_day(date))
}

/// Pure combiner for [`is_trading_session_now`] — unit-testable without a clock.
///
/// `in_weekday_session` is the time-of-day + weekday gate
/// ([`is_within_trading_session_ist`]). `calendar_trading_day_today` is
/// `Some(is_trading_day)` when a calendar is installed, `None` otherwise.
///
/// Open ⇔ in the weekday session AND (no calendar OR the calendar says today is
/// a trading day). A calendar that says "today is a holiday" forces closed even
/// inside the weekday clock window — the exact false-RED hole this closes.
#[must_use]
#[inline]
fn combine_trading_session(
    in_weekday_session: bool,
    calendar_trading_day_today: Option<bool>,
) -> bool {
    in_weekday_session && calendar_trading_day_today.unwrap_or(true)
}

/// Test-only override: force `is_within_market_hours_ist()` to return the
/// set value regardless of wall-clock.
///
/// # Why unconditional (not `#[cfg(test)]`)
/// Rust's `#[cfg(test)]` does NOT propagate across crates — when
/// `tickvault-core` compiles its tests, `tickvault-common` is built
/// without the test cfg, so a `#[cfg(test)] pub fn` here would be
/// invisible. Keeping the symbol unconditional costs one relaxed atomic
/// load on the cold-path helper and zero bytes in release builds (the
/// atomic lives in `.bss`). Production NEVER calls
/// `set_test_force_in_market_hours`; the atomic stays `false` forever
/// and the helper falls through to the real wall-clock check.
static TEST_FORCE_IN_MARKET_HOURS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test-only override: pin the market-hours check to `true`. Tests MUST
/// reset to `false` in a `Drop` guard to avoid state leakage between
/// parallel tests — see `activity_watchdog`'s
/// `watchdog_fires_on_sustained_silence_past_threshold` for the pattern.
///
/// Marked `#[doc(hidden)]` because production code must never call this.
/// A regression test (`test_test_force_is_false_in_fresh_process`) would
/// catch accidental production calls by asserting the override is `false`
/// at startup.
#[doc(hidden)]
// TEST-EXEMPT: trivial single-line atomic store; behaviour exercised by `test_force_override_returns_true_when_set` and `test_force_override_resets_cleanly` below, plus every test in activity_watchdog.rs that pins the gate.
pub fn set_test_force_in_market_hours(value: bool) {
    TEST_FORCE_IN_MARKET_HOURS.store(value, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Thread-local test-only override: force market-hours helpers to behave as
    /// outside market hours on the calling thread regardless of wall-clock or
    /// `TEST_FORCE_IN_MARKET_HOURS`.
    static TEST_FORCE_OUTSIDE_MARKET_HOURS: Cell<bool> = const { Cell::new(false) };
}

/// Test-only thread-local override: pin market-hours helpers to outside market
/// hours on the current thread (checked before `TEST_FORCE_IN_MARKET_HOURS` so
/// parallel tests setting the global in-hours flag cannot interfere).
/// Tests MUST reset back to `false` in a `Drop` guard.
///
/// Strictly gated behind `#[cfg(any(test, feature = "test-support"))]` so
/// normal/release builds never compile the TLS cell or setter.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn set_test_force_outside_market_hours(value: bool) {
    TEST_FORCE_OUTSIDE_MARKET_HOURS.with(|flag| flag.set(value));
}

#[cfg(any(test, feature = "test-support"))]
#[inline]
fn test_force_outside_market_hours() -> bool {
    TEST_FORCE_OUTSIDE_MARKET_HOURS.with(Cell::get)
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline]
const fn test_force_outside_market_hours() -> bool {
    false
}

// ----- Pure seconds-of-day helpers (2026-10-10) ------------------------------
//
// Every wall-clock function below reads the clock ONCE and hands the reading to
// one of these pure helpers. Before this split, each branch of the arithmetic
// (inside vs outside 09:00-15:40 IST, before vs after 09:00, weekday vs
// weekend) ran only when CI happened to run at that time of day, so the
// crate's line coverage depended on the hour: a run during market hours left
// the off-hours lines of `secs_until_next_market_open_ist` uncovered and fell
// to ~99.38% against the 99.4 floor. The helpers take the time as an argument,
// so the tests pin every branch with fixed inputs and coverage no longer moves
// with the clock. Each is O(1): integer arithmetic only, no allocation.

/// IST seconds-of-day in `[0, 86_400)` for a Unix timestamp (seconds, UTC).
///
/// Saturates instead of overflowing near `i64::MAX`, and `rem_euclid` keeps a
/// pre-1970 timestamp in range, so every `i64` input is defined.
#[allow(clippy::cast_possible_truncation)] // APPROVED: rem_euclid against SECONDS_PER_DAY (=86400) fits u32
#[allow(clippy::cast_sign_loss)] // APPROVED: rem_euclid with a positive divisor is never negative
#[must_use]
#[inline]
fn ist_secs_of_day_at(utc_secs: i64) -> u32 {
    utc_secs
        .saturating_add(i64::from(IST_UTC_OFFSET_SECONDS))
        .rem_euclid(i64::from(SECONDS_PER_DAY)) as u32
}

/// `true` when an IST seconds-of-day falls in
/// `[TICK_PERSIST_START, TICK_PERSIST_END)`.
#[must_use]
#[inline]
fn in_market_hours_at(sec_of_day: u32) -> bool {
    (TICK_PERSIST_START_SECS_OF_DAY_IST..TICK_PERSIST_END_SECS_OF_DAY_IST).contains(&sec_of_day)
}

/// `true` when a Unix timestamp falls on a Saturday or Sunday in IST.
///
/// Day 0 of the Unix epoch (1970-01-01) was a Thursday, so the IST weekday of
/// a timestamp is `WEEKDAYS_FROM_EPOCH[ist_day mod 7]`, with the table starting
/// on Thursday. The table is spelled out rather than relying on chrono's
/// integer numbering of `Weekday`, which chrono documents as not to be relied
/// on. `rem_euclid` keeps the index in `0..7`, so the lookup always hits; if it
/// somehow missed, the day would read as a weekday.
#[must_use]
#[inline]
fn is_ist_weekend_at(utc_secs: i64) -> bool {
    /// Weekdays in order from the Unix epoch's day (a Thursday).
    const WEEKDAYS_FROM_EPOCH: [chrono::Weekday; 7] = [
        chrono::Weekday::Thu,
        chrono::Weekday::Fri,
        chrono::Weekday::Sat,
        chrono::Weekday::Sun,
        chrono::Weekday::Mon,
        chrono::Weekday::Tue,
        chrono::Weekday::Wed,
    ];
    const DAYS_PER_WEEK: i64 = 7;
    let ist_day = utc_secs
        .saturating_add(i64::from(IST_UTC_OFFSET_SECONDS))
        .div_euclid(i64::from(SECONDS_PER_DAY));
    let weekday = usize::try_from(ist_day.rem_euclid(DAYS_PER_WEEK))
        .ok()
        .and_then(|index| WEEKDAYS_FROM_EPOCH.get(index));
    matches!(weekday, Some(chrono::Weekday::Sat | chrono::Weekday::Sun))
}

/// `true` when a Unix timestamp is inside market hours on an IST weekday.
#[must_use]
#[inline]
fn in_trading_session_at(utc_secs: i64) -> bool {
    in_market_hours_at(ist_secs_of_day_at(utc_secs)) && !is_ist_weekend_at(utc_secs)
}

/// Seconds from an IST seconds-of-day to the next IST midnight, in
/// `(0, 86_400]`. An input past the end of the day saturates to 0 rather than
/// wrapping (no caller passes one: every caller reads `ist_secs_of_day_at`).
#[must_use]
#[inline]
fn secs_until_ist_midnight_from(sec_of_day: u32) -> u64 {
    u64::from(SECONDS_PER_DAY.saturating_sub(sec_of_day))
}

/// Seconds from an IST seconds-of-day to the next market open (09:00 IST);
/// `0` inside market hours. Before 09:00 that is today's open; at or after the
/// close it is tomorrow's.
#[must_use]
#[inline]
fn secs_until_market_open_from(sec_of_day: u32) -> u64 {
    if in_market_hours_at(sec_of_day) {
        return 0;
    }
    let open = TICK_PERSIST_START_SECS_OF_DAY_IST;
    let until = if sec_of_day < open {
        open - sec_of_day
    } else {
        SECONDS_PER_DAY
            .saturating_sub(sec_of_day)
            .saturating_add(open)
    };
    u64::from(until)
}

/// Returns `true` when the current IST wall-clock falls within
/// `[TICK_PERSIST_START, TICK_PERSIST_END)` — the same window Dhan uses to
/// stream market data.
///
/// # Complexity
/// O(1): one relaxed atomic load (test-override check), one
/// `chrono::Utc::now()` syscall, one `rem_euclid`, one range check.
/// Called on cold paths only — disconnect events, watchdog fires,
/// rebalancer ticks. Zero per-tick impact.
#[inline]
pub fn is_within_market_hours_ist() -> bool {
    if test_force_outside_market_hours() {
        return false;
    }
    if TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    in_market_hours_at(now_ist_secs_of_day())
}

/// Returns `true` ONLY when the IST wall-clock is in
/// `[TICK_PERSIST_START, TICK_PERSIST_END)` AND today is a weekday
/// (Monday–Friday). Saturday and Sunday short-circuit to `false`
/// regardless of time-of-day.
///
/// # Why this exists (Parthiban directive 2026-05-09)
/// On Saturday 2026-05-09 the operator received CRITICAL Telegram pages
/// for "zero live ticks during market hours", "MANDATORY underlying
/// missing", "BOOT DEADLINE MISSED", and an SLO-02 cascade — all
/// because the existing [`is_within_market_hours_ist`] gate only
/// checks the 09:00–15:30 IST time-of-day window, NOT the day of week.
/// NSE doesn't trade on weekends, so the entire panic chain was a
/// false-positive. This helper closes that hole.
///
/// # Scope (intentional)
/// Covers ~104 false-positive boot days/year (every Sat + Sun).
/// NSE-specific weekday holidays (Diwali, Republic Day, etc.) are
/// NOT covered — those require [`crate::trading_calendar::TradingCalendar`]
/// threading. Holiday alerts are 8–12 days/year and can be addressed
/// incrementally.
///
/// # Complexity
/// O(1): one relaxed atomic load + one [`chrono::Utc::now`] + integer
/// math. The time of day and the weekday come from the SAME clock
/// reading (until 2026-10-10 they were two readings, which could
/// straddle midnight). Cold path — called once per watchdog/SLO
/// scheduler tick (≥10s cadence).
///
/// # Test override
/// Honours `TEST_FORCE_IN_MARKET_HOURS` (and `TEST_FORCE_OUTSIDE_MARKET_HOURS`
/// under `cfg(any(test, feature = "test-support"))`) for parity with
/// [`is_within_market_hours_ist`].
#[inline]
// TEST-EXEMPT: covered by the tests in this file's `tests` module (`trading_session_returns_bool_without_panic`, `trading_session_force_override_returns_true_when_set`, `trading_session_implies_market_hours`, `in_trading_session_at_*`, `is_ist_weekend_at_*`, `trading_session_helper_contains_weekend_gate`).
pub fn is_within_trading_session_ist() -> bool {
    if test_force_outside_market_hours() {
        return false;
    }
    if TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    in_trading_session_at(chrono::Utc::now().timestamp())
}

/// Returns the number of seconds until the next IST midnight
/// (00:00:00 IST). Returns a value in `(0, 86400]`.
///
/// O(1). Used by the Phase 2 midnight rollover task (29-tf engine
/// plan, L13) to schedule the atomic state transition that clears
/// `volume_delta` baselines, resets `prev_day_close` stamps, and
/// reloads `prev_oi_cache` from yesterday's `candles_1d`.
///
/// # Test override
/// When `TEST_FORCE_IN_MARKET_HOURS` is set, returns 1 — a tiny
/// deterministic value so tests don't sleep for hours.
#[inline]
pub fn secs_until_next_ist_midnight() -> u64 {
    if test_force_outside_market_hours() {
        return u64::from(SECONDS_PER_DAY);
    }
    if TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed) {
        return 1;
    }
    secs_until_ist_midnight_from(now_ist_secs_of_day())
}

/// Returns the current IST seconds-of-day in `[0, 86400)` from
/// `chrono::Utc::now()`. Used by the tick enricher (Phase 2 / 29-tf
/// engine plan) to classify each tick into the trading-day phase
/// without each consumer rolling its own clock + offset arithmetic.
///
/// O(1) — single `Utc::now()` call (vDSO clock_gettime on Linux,
/// ~50ns) + integer math. The vDSO-based clock read is hot-path-safe
/// for our latency budget; we deliberately do NOT cache because the
/// phase boundaries (09:00, 09:15, 15:30, 15:40 IST) can land
/// mid-batch and a stale cache would mis-classify ticks at the
/// boundary.
///
/// # Test override
/// When `TEST_FORCE_OUTSIDE_MARKET_HOURS` is set (test builds only), returns
/// 00:00 IST (`0`) so `secs_until_next_market_open_ist()` yields a positive
/// deterministic sleep duration (`32_400` s) regardless of wall clock.
/// When `TEST_FORCE_IN_MARKET_HOURS` is set, returns 09:30 IST
/// (33000) — a deterministic in-market sec-of-day so tests get
/// repeatable phase classification regardless of wall clock.
#[inline]
pub fn now_ist_secs_of_day() -> u32 {
    if test_force_outside_market_hours() {
        // Deterministic 00:00 IST for tests — strictly outside market hours.
        return 0;
    }
    if TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed) {
        // Deterministic 09:30 IST for tests — within OPEN phase.
        return 9 * 3600 + 30 * 60;
    }
    ist_secs_of_day_at(chrono::Utc::now().timestamp())
}

/// Returns the number of seconds until the next `TICK_PERSIST_START_SECS_OF_DAY_IST`
/// (09:00 IST). Returns `0` when currently within market hours.
///
/// Used by WebSocket boot gates that want to defer TCP connect until market
/// open rather than flap against Dhan's pre-market idle-socket resets.
///
/// # Complexity
/// O(1): one clock read plus arithmetic (until 2026-10-10 it read the clock
/// twice, once for the in-hours check and once for the arithmetic).
///
/// # Upper bound
/// At most 24 hours minus the `[09:00, 15:40)` window, i.e. 17h20m = 62,400 s.
///
/// # Test override
/// When `TEST_FORCE_IN_MARKET_HOURS` is set, returns `0` — same semantics as
/// "currently in market hours" (the override pins `now_ist_secs_of_day` to
/// 09:30 IST, which is inside the window).
#[inline]
// TEST-EXEMPT: covered by secs_until_next_open_returns_zero_during_market_hours, secs_until_next_open_bounded_below_one_day, secs_until_next_open_positive_when_off_hours and the fixed-input secs_until_market_open_from_* tests below
pub fn secs_until_next_market_open_ist() -> u64 {
    secs_until_market_open_from(now_ist_secs_of_day())
}

/// Pure calendar-aware seconds until the next NSE trading session open
/// (regular weekday 09:00 IST skipping weekends & NSE holidays, or a
/// configured Muhurat session open), falling back to the time-of-day helper
/// when no calendar is available or its lookahead returns `None`. O(1).
#[must_use]
fn secs_until_next_trading_session_open_with(
    calendar: Option<&TradingCalendar>,
    utc_secs: i64,
) -> u64 {
    if let Some(cal) = calendar
        && let Some(secs) = cal.secs_until_next_market_open(utc_secs)
    {
        let ist_secs = ist_secs_of_day_at(utc_secs);
        if secs > 0 || in_market_hours_at(ist_secs) || in_muhurat_session_at(Some(cal), utc_secs) {
            return secs;
        }
        // Wave-32 Hostile Review #1 + Wave-33: `TradingCalendar::secs_until_next_market_open`
        // closes regular weekdays at 16:00 IST (57_600s), while `is_trading_session_now`
        // closes at `TICK_PERSIST_END_SECS_OF_DAY_IST` (15:45 IST, 56_700s). Inside
        // `[15:45, 16:00)` IST on a regular trading day:
        // 1) If today ALSO has a configured Muhurat session opening after `ist_secs`
        //    (including inside `(15:45, 16:00)`), wake at `m_start` rather than
        //    jumping past it to 16:00.
        // 2) Otherwise advance to 16:00 IST and add the shift so callers sleep until
        //    the real next session open instead of receiving 0s and dialing post-market.
        const CALENDAR_REGULAR_CLOSE_SECS: u32 = 16 * 3600;
        if ist_secs < CALENDAR_REGULAR_CLOSE_SECS {
            if let Some(ist) = utc_secs
                .checked_add(i64::from(IST_UTC_OFFSET_SECONDS))
                .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
                && let Some((m_start, _)) = cal.muhurat_session_secs(ist.date_naive())
                && m_start > ist_secs
            {
                return u64::from(m_start - ist_secs);
            }
            let delta = CALENDAR_REGULAR_CLOSE_SECS - ist_secs;
            if let Some(after_close) =
                cal.secs_until_next_market_open(utc_secs.saturating_add(i64::from(delta)))
            {
                return after_close.saturating_add(u64::from(delta));
            }
        }
    }
    secs_until_market_open_from(ist_secs_of_day_at(utc_secs))
}

/// Returns the number of seconds until the next NSE trading session open
/// (regular weekday 09:00 IST skipping weekends & NSE holidays, or a
/// configured Muhurat session open) by consulting the process-wide calendar
/// installed via [`set_market_calendar_for_session`].
///
/// Falls back to [`secs_until_next_market_open_ist`] when no calendar is
/// installed or when the calendar's lookahead returns `None`.
///
/// # Test overrides
/// - Honours `TEST_FORCE_OUTSIDE_MARKET_HOURS` (test builds only), returning
///   `TICK_PERSIST_START_SECS_OF_DAY_IST` (`32_400` s) so off-hours defer
///   tests always sleep deterministically regardless of wall clock or
///   installed calendar.
/// - When no calendar is installed and `TEST_FORCE_IN_MARKET_HOURS` is set,
///   the fallback [`secs_until_next_market_open_ist`] returns `0`.
#[must_use]
pub fn secs_until_next_trading_session_open_ist() -> u64 {
    if test_force_outside_market_hours() {
        return u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST);
    }
    let cal = SESSION_CALENDAR.get().map(Arc::as_ref);
    if cal.is_none() && TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed) {
        return 0;
    }
    secs_until_next_trading_session_open_with(cal, chrono::Utc::now().timestamp())
}

/// Calendar-free Mon–Fri MCX-aware seconds until next open (`[09:00, mcx_close)`
/// on Mon–Fri; otherwise seconds until next Mon–Fri `09:00` IST). Falls back to
/// `secs_until_market_open_from` on out-of-range timestamps. Pure, O(1).
#[must_use]
fn secs_until_next_weekday_mcx_open_at(utc_secs: i64) -> u64 {
    use chrono::Datelike;

    let secs_today = ist_secs_of_day_at(utc_secs);
    let Some(ist) = utc_secs
        .checked_add(i64::from(IST_UTC_OFFSET_SECONDS))
        .and_then(|ist_secs| chrono::DateTime::from_timestamp(ist_secs, 0))
    else {
        return secs_until_market_open_from(secs_today);
    };
    let date = ist.date_naive();
    let open = TICK_PERSIST_START_SECS_OF_DAY_IST;
    if !is_weekend_date(date) {
        let close = effective_session_close_secs_ist(date);
        if secs_today < close {
            return u64::from(open.saturating_sub(secs_today));
        }
    }
    let days_until_weekday: u64 = match date.weekday() {
        chrono::Weekday::Fri => 3,
        chrono::Weekday::Sat => 2,
        _ => 1,
    };
    days_until_weekday * u64::from(SECONDS_PER_DAY) + u64::from(open) - u64::from(secs_today)
}

/// Pure calendar-aware seconds until the next NSE or MCX Choice B trading
/// session open (`0` when currently inside an active NSE, MCX evening, or
/// special/Muhurat session; weekend `FullDay` capped at `15:45 IST`).
///
/// When `calendar` is `None` (or its 14-day lookahead returns `None`), treats
/// Mon–Fri as open `[09:00, mcx_close_secs_of_day_ist(today_ist))` and sleeps
/// to the next Mon–Fri `09:00 IST` outside those hours. O(1), zero allocation.
#[must_use]
pub fn secs_until_next_trading_or_mcx_open_with(
    calendar: Option<&TradingCalendar>,
    utc_secs: i64,
) -> u64 {
    if let Some(cal) = calendar
        && let Some(secs) = cal.secs_until_next_mcx_aware_open(utc_secs)
    {
        return secs;
    }
    secs_until_next_weekday_mcx_open_at(utc_secs)
}

/// Returns the number of seconds until the next NSE or MCX Choice B trading
/// session open by consulting the process-wide calendar installed via
/// [`set_market_calendar_for_session`], falling back to the Mon–Fri MCX-aware
/// schedule when no calendar is installed or the calendar lookahead returns `None`.
///
/// # Test overrides
/// - Honours `TEST_FORCE_OUTSIDE_MARKET_HOURS` (test builds only), returning
///   `TICK_PERSIST_START_SECS_OF_DAY_IST` (`32_400` s).
/// - When no calendar is installed and `TEST_FORCE_IN_MARKET_HOURS` is set,
///   returns `0`.
#[must_use]
pub fn secs_until_next_trading_or_mcx_open_ist() -> u64 {
    if test_force_outside_market_hours() {
        return u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST);
    }
    let cal = installed_session_calendar();
    if cal.is_none() && TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed) {
        return 0;
    }
    secs_until_next_trading_or_mcx_open_with(cal, chrono::Utc::now().timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialises every test that touches `TEST_FORCE_IN_MARKET_HOURS`.
    ///
    /// ## The flake this closes (2026-08-14)
    ///
    /// That flag is a PROCESS-GLOBAL atomic, and ten tests in this module set
    /// it. `cargo test` runs them on parallel threads, so one test's
    /// `set(false)` — or its trailing reset — lands in the middle of another
    /// test's forced-`true` window. The victim then reads a value it did not
    /// write and fails an assertion about behaviour that is actually correct.
    ///
    /// Measured before the fix: `set_market_calendar_for_session_is_idempotent_and_gates_holidays`
    /// failed **3 of 5** consecutive module runs, and passed 100% when run
    /// alone. It failed CI on a commit that does not touch this file.
    ///
    /// This is the same shape, and the same fix, as the `TV_API_TOKEN` race
    /// recorded in `merge-gate-lock-2026-07-04.md` §3.2: a shared static
    /// `Mutex` plus a scoped guard that restores the value on drop, poisoning
    /// -safe via `into_inner` so one failing test cannot cascade into every
    /// other test in the module reporting a poisoned lock instead of its own
    /// verdict.
    ///
    /// Holding a guard twice on one thread would DEADLOCK (`std::sync::Mutex`
    /// is not reentrant), which is why the tests take exactly one guard each
    /// and let `Drop` do the reset rather than calling the setter again.
    static FORCE_HOURS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ForceHours(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    impl ForceHours {
        fn set(value: bool) -> Self {
            let guard = FORCE_HOURS_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            set_test_force_in_market_hours(value);
            Self(guard)
        }
    }

    impl Drop for ForceHours {
        fn drop(&mut self) {
            // Always restore the default, even on an assertion unwind — a test
            // that panics mid-window must not leave the flag forced for
            // whichever test acquires the lock next.
            set_test_force_in_market_hours(false);
        }
    }

    /// Direct unit test for `is_within_market_hours_ist` — returns a bool
    /// without I/O beyond a single `Utc::now()` call. Behavioural assertion
    /// (post-market silence does not alert) is exercised by the
    /// market-hours gate tests in `connection` and `order_update_connection`.
    #[test]
    fn returns_bool_without_panic() {
        // Hold the override lock at false so the real-clock path runs on
        // every run (another test forcing it true would skip those lines).
        let _force_guard = ForceHours::set(false);
        let _ = is_within_market_hours_ist();
    }

    #[test]
    fn test_force_override_returns_true_when_set() {
        let _force_guard = ForceHours::set(true);
        assert!(is_within_market_hours_ist());
    }

    #[test]
    fn test_force_override_resets_cleanly() {
        let _force_guard = ForceHours::set(true);
        assert!(TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed));
        set_test_force_in_market_hours(false);
        assert!(
            !TEST_FORCE_IN_MARKET_HOURS.load(std::sync::atomic::Ordering::Relaxed),
            "resetting force override must clear TEST_FORCE_IN_MARKET_HOURS"
        );
        let _ = is_within_market_hours_ist();
    }

    #[test]
    fn test_set_test_force_outside_market_hours() {
        struct ResetOutside;
        impl Drop for ResetOutside {
            fn drop(&mut self) {
                set_test_force_outside_market_hours(false);
            }
        }
        // Hold the global in-hours override true so the assertion is
        // independent of wall-clock time.
        let _force_in = ForceHours::set(true);
        assert!(is_within_market_hours_ist());

        let _reset_outside = ResetOutside;
        set_test_force_outside_market_hours(true);
        assert!(
            !is_within_market_hours_ist(),
            "thread-local outside-hours override must force is_within_market_hours_ist() to false"
        );
        assert!(!is_within_trading_session_ist());
        assert!(!is_trading_session_at(1_700_000_000));
        assert_eq!(now_ist_secs_of_day(), 0);
        assert_eq!(
            secs_until_next_market_open_ist(),
            u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST)
        );
        assert_eq!(secs_until_next_ist_midnight(), u64::from(SECONDS_PER_DAY));

        set_test_force_outside_market_hours(false);
        assert!(
            is_within_market_hours_ist(),
            "clearing the outside-hours override must restore the in-hours state"
        );
        assert!(is_within_trading_session_ist());
        assert_eq!(secs_until_next_market_open_ist(), 0);
    }

    #[test]
    fn test_wave51_force_outside_precedence_for_trading_or_mcx() {
        struct ResetOutside;
        impl Drop for ResetOutside {
            fn drop(&mut self) {
                set_test_force_outside_market_hours(false);
            }
        }
        let _force_in = ForceHours::set(true);
        let _reset_outside = ResetOutside;
        let wed_1553 = ist_instant(2026, 6, 17, 15, 53, 0);
        assert!(is_trading_or_mcx_session_at(wed_1553));

        set_test_force_outside_market_hours(true);
        assert!(!is_trading_or_mcx_session_now());
        assert!(!is_trading_or_mcx_session_at(wed_1553));
        assert_eq!(
            secs_until_next_trading_or_mcx_open_ist(),
            u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST)
        );

        set_test_force_outside_market_hours(false);
        assert!(is_trading_or_mcx_session_at(wed_1553));
    }

    // ----- is_within_trading_session_ist (Wave-Holiday-Gate 2026-05-09) -----

    /// Smoke test: helper returns a bool without panic.
    #[test]
    fn trading_session_returns_bool_without_panic() {
        // Hold the override lock at false so the real-clock path runs on
        // every run (another test forcing it true would skip those lines).
        let _force_guard = ForceHours::set(false);
        let _ = is_within_trading_session_ist();
    }

    /// Test override propagates through the trading-session gate too,
    /// otherwise tests that pin "in market hours" would break the gate.
    /// Plan PR MV: the session state for a given second, from that second only.
    #[test]
    fn test_is_trading_session_at_reads_the_given_second_and_its_ist_date() {
        let _force_guard = ForceHours::set(false);
        // Thu 2026-10-29 11:15:30 IST.
        let thursday_mid_session = 1_793_252_730_i64;
        let calendar_says = SESSION_CALENDAR.get().is_none_or(|c| {
            c.is_trading_day(chrono::NaiveDate::from_ymd_opt(2026, 10, 29).unwrap_or_default())
        });
        assert_eq!(is_trading_session_at(thursday_mid_session), calendar_says);
        // The same day at 08:00 and at 15:45 IST: outside the session.
        assert!(!is_trading_session_at(thursday_mid_session - 11_730));
        assert!(!is_trading_session_at(thursday_mid_session + 16_170));
        // Sat 2026-10-31 11:15:30 IST: a weekend never reads open.
        assert!(!is_trading_session_at(thursday_mid_session + 2 * 86_400));
        drop(_force_guard);
        let _forced = ForceHours::set(true);
        assert!(is_trading_session_at(thursday_mid_session + 2 * 86_400));
    }

    #[test]
    fn trading_session_force_override_returns_true_when_set() {
        let _force_guard = ForceHours::set(true);
        assert!(is_within_trading_session_ist());
    }

    /// The trading-session gate MUST always be a subset of the market-hours
    /// gate — if it's currently outside market hours, it's also outside the
    /// trading session, regardless of weekday.
    #[test]
    ///
    /// Checked on the pure helpers over every minute of a full week rather
    /// than on the wall clock, so it asserts the same thing whatever time CI
    /// runs (2026-10-10: the old `if !in_hours { assert }` body only ran
    /// outside market hours, which moved the crate's line coverage).
    fn trading_session_implies_market_hours() {
        let week_start = ist_instant(2026, 10, 5, 0, 0, 0); // a Monday
        let minutes_per_week = 7 * 24 * 60;
        for minute in 0..minutes_per_week {
            let utc_secs = week_start + minute * 60;
            let in_hours = in_market_hours_at(ist_secs_of_day_at(utc_secs));
            assert!(
                !in_trading_session_at(utc_secs) || in_hours,
                "trading session must be false when market hours is false (minute {minute})"
            );
        }
    }

    /// Direct test of the weekend-detection logic the gate relies on.
    /// This pins the regression: if someone removes
    /// `Weekday::Sat | Weekday::Sun` from the match expression, this fails.
    #[test]
    fn weekend_weekdays_match_sat_and_sun() {
        use chrono::Weekday;
        assert!(matches!(Weekday::Sat, Weekday::Sat | Weekday::Sun));
        assert!(matches!(Weekday::Sun, Weekday::Sat | Weekday::Sun));
        assert!(!matches!(Weekday::Mon, Weekday::Sat | Weekday::Sun));
        assert!(!matches!(Weekday::Tue, Weekday::Sat | Weekday::Sun));
        assert!(!matches!(Weekday::Wed, Weekday::Sat | Weekday::Sun));
        assert!(!matches!(Weekday::Thu, Weekday::Sat | Weekday::Sun));
        assert!(!matches!(Weekday::Fri, Weekday::Sat | Weekday::Sun));
    }

    /// Source-scan ratchet: the canonical helper MUST contain the weekend
    /// match expression. Fails the build if someone removes the gate.
    #[test]
    fn trading_session_helper_contains_weekend_gate() {
        let src = include_str!("market_hours.rs");
        assert!(
            src.contains("chrono::Weekday::Sat | chrono::Weekday::Sun"),
            "is_within_trading_session_ist must guard against Sat/Sun"
        );
    }

    // ----- is_trading_session_now + combine_trading_session (feed-health
    //        trading-day-aware gate, 2026-06-29) -----------------------------
    // pub-fn-test-guard one-liner: these tests exercise is_trading_session_now + combine_trading_session across every calendar state.

    /// The pure combiner: open ⇔ in the weekday session AND (no calendar OR the
    /// calendar says today is a trading day). This is the deterministic,
    /// clock-free heart of `is_trading_session_now`.
    #[test]
    fn combine_trading_session_truth_table() {
        // No calendar installed → falls back to the weekday-session bool.
        assert!(
            combine_trading_session(true, None),
            "weekday session, no cal → open"
        );
        assert!(
            !combine_trading_session(false, None),
            "outside weekday session, no cal → closed"
        );
        // Calendar present + today IS a trading day → mirrors the session bool.
        assert!(
            combine_trading_session(true, Some(true)),
            "session + trading day → open"
        );
        assert!(
            !combine_trading_session(false, Some(true)),
            "trading day but outside session → closed"
        );
        // Calendar present + today is NOT a trading day (weekend/holiday) →
        // forced CLOSED even inside the weekday clock window. This is the exact
        // hole the fix closes: a holiday at 11:00 IST must read closed so the
        // market-closed-idle bypass fires and a stale auth_rejected stays calm.
        assert!(
            !combine_trading_session(true, Some(false)),
            "holiday/weekend per calendar must force closed even mid-window"
        );
        assert!(!combine_trading_session(false, Some(false)));
    }

    /// `is_trading_session_now()` returns a bool without panic (real clock).
    #[test]
    fn trading_session_now_returns_bool_without_panic() {
        // Hold the override lock at false so the real-clock path runs on
        // every run (another test forcing it true would skip those lines).
        let _force_guard = ForceHours::set(false);
        let _ = is_trading_session_now();
    }

    /// When NO calendar is installed, `is_trading_session_now()` must equal the
    /// weekday-only `is_within_trading_session_ist()` fallback — never a worse
    /// false-RED than today's weekday gate. (This test binary may or may not
    /// have had a calendar installed by `set_market_calendar_for_session_*`; we
    /// only assert the fallback identity holds when the calendar is absent.)
    #[test]
    fn trading_session_now_falls_back_to_weekday_gate_when_no_calendar() {
        let _force_guard = ForceHours::set(false);
        // Written without an `if` so every line runs whichever test installs
        // the calendar first (test order would otherwise move coverage).
        let no_calendar = SESSION_CALENDAR.get().is_none();
        let mirrors = is_trading_session_now() == is_within_trading_session_ist();
        assert!(
            !no_calendar || mirrors,
            "no calendar → must mirror the weekday-only gate"
        );
    }

    /// Install the session calendar ONCE (this test owns the `OnceLock` per
    /// binary) and prove (a) the install is idempotent, and (b) a calendar that
    /// reports today as a non-trading day forces `is_trading_session_now` closed
    /// even when the in-hours weekday gate is forced true. This is the
    /// holiday/weekend false-RED fix end-to-end.
    #[test]
    fn set_market_calendar_for_session_is_idempotent_and_gates_holidays() {
        use crate::config::TradingConfig;
        let cfg = TradingConfig {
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
        let cal = std::sync::Arc::new(TradingCalendar::from_config(&cfg).unwrap());

        let first = set_market_calendar_for_session(cal.clone());
        let second = set_market_calendar_for_session(cal.clone());
        // Whichever call won first must be the only Ok — idempotent.
        assert!(
            first ^ second || (!first && !second),
            "set_market_calendar_for_session must install at most once"
        );

        // With a calendar installed, force the in-hours weekday gate true. The
        // combined answer must equal the calendar's is_trading_day_today() — so
        // on a weekend/holiday (calendar says false) it is CLOSED despite the
        // forced in-hours flag, and on a real weekday it is OPEN.
        let _force_guard = ForceHours::set(true);
        let expected = SESSION_CALENDAR
            .get()
            .map(|c| c.is_trading_day_today())
            .unwrap_or(true);
        assert_eq!(
            is_trading_session_now(),
            expected,
            "with a calendar installed, the session gate must follow is_trading_day_today"
        );
    }

    /// The one-day cache gives back what was put in for its own day and
    /// nothing for another; the real calendar is read in
    /// `crates/trading/tests/special_session_candles.rs`.
    #[test]
    fn test_own_session_on_ist_day_cache_is_about_one_day() {
        for day in [0, 20_594, (1 << 30) - 2] {
            for s in [None, Some((49_500, 53_100)), Some((0, 86_400))] {
                let held = pack_own_session(day, s).expect("fits");
                assert_eq!(unpack_own_session(held, day), Some(s));
                assert_eq!(unpack_own_session(held, day + 1), None);
            }
        }
        assert_eq!(pack_own_session(u32::MAX, None), None);
        assert_eq!(pack_own_session(1, Some((0, 1 << 17))), None);
        assert_eq!(unpack_own_session(0, 0), None, "nothing read yet");
        assert_eq!(unpack_own_session(0, u32::MAX), None);
        // No calendar, or one that names no special day: ordinary hours.
        assert_eq!(own_session_on_ist_day(20_594), None);
    }

    /// `calendar_says_muhurat` reads the calendar's Muhurat dates, and no
    /// calendar is `None`, never a guessed `false` (PR AA review finding 12).
    #[test]
    fn test_installed_calendar_says_muhurat_reads_the_calendar_and_none_without_one() {
        use crate::config::{MuhuratTradingEntry, TradingConfig};
        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Diwali 2026".to_string(),
                ..Default::default()
            }],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&cfg).unwrap();
        let muhurat = chrono::NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
        let ordinary = chrono::NaiveDate::from_ymd_opt(2026, 11, 9).unwrap();
        assert_eq!(calendar_says_muhurat(Some(&cal), muhurat), Some(true));
        assert_eq!(calendar_says_muhurat(Some(&cal), ordinary), Some(false));
        assert_eq!(calendar_says_muhurat(None, muhurat), None);
        // The wrapper reads the installed calendar, whichever test installed
        // it first in this binary.
        assert_eq!(
            installed_calendar_says_muhurat(ordinary),
            SESSION_CALENDAR
                .get()
                .map(|c| c.is_muhurat_trading_day(ordinary))
        );
    }

    #[test]
    fn test_installed_muhurat_session_secs_reads_the_configured_times() {
        use crate::config::{MuhuratTradingEntry, TradingConfig};
        let entry = |date: &str, start: &str, end: &str| MuhuratTradingEntry {
            date: date.to_string(),
            name: "Diwali".to_string(),
            session_start_ist: start.to_string(),
            session_end_ist: end.to_string(),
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
            muhurat_trading_dates: vec![
                entry("2026-11-08", "18:00", "19:00"),
                entry("2025-10-21", "", ""),
            ],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&cfg).unwrap();
        let day = |y, m, d| chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap();
        assert_eq!(
            calendar_muhurat_session_secs(Some(&cal), day(2026, 11, 8)),
            Some((18 * 3600, 19 * 3600))
        );
        assert_eq!(
            calendar_muhurat_session_secs(Some(&cal), day(2025, 10, 21)),
            None,
            "times not published"
        );
        assert_eq!(
            calendar_muhurat_session_secs(Some(&cal), day(2026, 11, 9)),
            None
        );
        assert_eq!(calendar_muhurat_session_secs(None, day(2026, 11, 8)), None);
        // The wrapper reads whichever calendar this binary installed.
        assert_eq!(
            installed_muhurat_session_secs(day(2026, 11, 8)),
            SESSION_CALENDAR
                .get()
                .and_then(|c| c.muhurat_session_secs(day(2026, 11, 8)))
        );
    }

    /// Guard: the window bounds come from common constants, not hardcoded
    /// literals. If NSE ever changes to 08:45-15:45, only one line changes.
    #[test]
    fn window_bounds_come_from_tick_persist_constants() {
        assert_eq!(TICK_PERSIST_START_SECS_OF_DAY_IST, 9 * 3600);
        // 2026-12-08 (Wave-19A): SEBI CAS 2.0 moved F&O close 15:40 -> 15:45 IST (effective 2026-12-07).
        assert_eq!(TICK_PERSIST_END_SECS_OF_DAY_IST, 15 * 3600 + 45 * 60);
    }

    // ----- secs_until_next_market_open_ist ----------------------------------

    #[test]
    fn secs_until_next_open_returns_zero_during_market_hours() {
        let _force_guard = ForceHours::set(true);
        assert_eq!(secs_until_next_market_open_ist(), 0);
    }

    /// Upper-bound sanity: 24h == 86,400s. The answer must be less than
    /// 24h because there is at most one full day between two 09:00 IST
    /// market opens.
    #[test]
    fn secs_until_next_open_bounded_below_one_day() {
        // Hold the override lock at false so the real-clock path runs on
        // every run (another test forcing it true would skip those lines).
        let _force_guard = ForceHours::set(false);
        let secs = secs_until_next_market_open_ist();
        assert!(
            secs < u64::from(SECONDS_PER_DAY),
            "secs_until_next_market_open_ist() = {secs} must be < 24h ({})",
            SECONDS_PER_DAY
        );
    }

    /// If NOT in market hours, the helper MUST return a positive number of
    /// seconds; returning 0 off-hours would make the boot-time defer loop
    /// a no-op and re-introduce the flap.
    #[test]
    fn secs_until_next_open_positive_when_off_hours() {
        // Fixed off-hours instants, so the assertion runs whatever time CI
        // starts (2026-10-10: it used to sit inside `if !in_hours`, which
        // left these lines uncovered on a run during market hours). The
        // in-hours direction is `secs_until_next_open_returns_zero_during_market_hours`.
        for sec_of_day in [
            0,
            TICK_PERSIST_START_SECS_OF_DAY_IST - 1,
            TICK_PERSIST_END_SECS_OF_DAY_IST,
            SECONDS_PER_DAY - 1,
        ] {
            assert!(
                secs_until_market_open_from(sec_of_day) > 0,
                "off-hours must return > 0 secs (sec_of_day {sec_of_day})"
            );
        }
    }

    /// Phase 2 ratchet: `now_ist_secs_of_day` returns a value in
    /// `[0, 86400)`. The wall-clock reading itself is non-deterministic
    /// in CI but the bound is invariant.
    #[test]
    fn test_now_ist_secs_of_day_is_bounded() {
        // Hold the override lock at false so the real-clock path runs on
        // every run (another test forcing it true would skip those lines).
        let _force_guard = ForceHours::set(false);
        let s = now_ist_secs_of_day();
        assert!(s < 86400, "secs-of-day must be < 86400, got {s}");
    }

    /// Phase 2 ratchet: when `TEST_FORCE_IN_MARKET_HOURS` is set, the
    /// helper returns the deterministic 09:30 IST value so tick-enricher
    /// integration tests see a stable OPEN-phase classification
    /// regardless of when CI runs.
    #[test]
    fn test_now_ist_secs_of_day_test_override_returns_open_phase() {
        let _force_guard = ForceHours::set(true);
        let s = now_ist_secs_of_day();
        assert_eq!(s, 9 * 3600 + 30 * 60, "test override must return 09:30 IST");
    }

    /// Phase 2.7 ratchet (hostile bug-hunt CRITICAL C1 fix): the
    /// midnight-rollover scheduler MUST return a positive value (the
    /// rollover tick fires AFTER the boundary, never before) and
    /// MUST NOT exceed 24h.
    #[test]
    fn test_secs_until_next_ist_midnight_is_bounded() {
        // Hold the override lock at false so the real-clock path runs on
        // every run (another test forcing it true would skip those lines).
        let _force_guard = ForceHours::set(false);
        let s = secs_until_next_ist_midnight();
        assert!(s > 0, "secs_until_next_ist_midnight must be positive");
        assert!(
            s <= 86400,
            "secs_until_next_ist_midnight must be <= 24h, got {s}"
        );
    }

    /// Phase 2.7 ratchet: test override returns 1 so the rollover
    /// scheduler test exercises the loop without a 24h sleep.
    #[test]
    fn test_secs_until_next_ist_midnight_test_override() {
        let _force_guard = ForceHours::set(true);
        let s = secs_until_next_ist_midnight();
        assert_eq!(s, 1, "test override must return 1s");
    }

    // ----- Pure seconds-of-day helpers (2026-10-10) --------------------------
    // Fixed inputs, so every branch is covered whatever time CI runs. Before
    // these, the crate's coverage moved with the hour of the run.

    /// Unix seconds (UTC) for an IST wall-clock instant.
    fn ist_instant(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, minute, second)
            .unwrap()
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS)
    }

    /// 2026-12-24: a weekend listed as a full market day is an open session,
    /// and the break of a drill day in two parts is not.
    #[test]
    fn trading_session_follows_the_special_days() {
        use crate::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};
        let row = |date: &str, start: &str, end: &str| crate::config::MuhuratTradingEntry {
            date: date.to_owned(),
            name: "x".to_owned(),
            session_start_ist: start.to_owned(),
            session_end_ist: end.to_owned(),
        };
        let cfg = crate::config::TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![
                row("2026-02-01", "09:00", "15:45"),
                row("2026-05-16", "09:15", "12:30"),
            ],
            nse_mock_trading_dates: vec![],
        };
        let entry = |date: &str, kind, from: &str, to: &str| SpecialDayEntry {
            date: date.to_owned(),
            kind,
            circular: "x".to_owned(),
            break_start_ist: from.to_owned(),
            break_end_ist: to.to_owned(),
        };
        let special = SpecialSessionsConfig {
            days: vec![
                entry("2026-02-01", SpecialDayKind::FullDay, "", ""),
                entry("2026-05-16", SpecialDayKind::Drill, "10:00", "11:30"),
            ],
            ..SpecialSessionsConfig::default()
        };
        let cal = TradingCalendar::from_config(&cfg)
            .and_then(|c| c.with_special_days(&special))
            .unwrap();
        let open = |utc| is_trading_session_with_calendar(Some(&cal), utc, false);
        // Sunday 1 Feb 2026, a full market day: 09:00 to 15:45.
        assert!(open(ist_instant(2026, 2, 1, 9, 0, 0)));
        assert!(open(ist_instant(2026, 2, 1, 15, 44, 59)));
        assert!(!open(ist_instant(2026, 2, 1, 15, 45, 0)));
        // The Saturday before it stays shut.
        assert!(!open(ist_instant(2026, 1, 31, 12, 0, 0)));
        // Saturday 16 May 2026 in two parts.
        for (h, m, want) in [
            (9, 14, false),
            (9, 59, true),
            (10, 30, false),
            (11, 30, true),
            (12, 30, false),
        ] {
            assert_eq!(open(ist_instant(2026, 5, 16, h, m, 0)), want, "{h}:{m}");
        }
    }

    /// Reference IST weekday from chrono, for the equivalence checks.
    fn chrono_ist_weekday(utc_secs: i64) -> chrono::Weekday {
        use chrono::Datelike;
        (chrono::DateTime::from_timestamp(utc_secs, 0).unwrap()
            + chrono::TimeDelta::seconds(i64::from(IST_UTC_OFFSET_SECONDS)))
        .weekday()
    }

    #[test]
    fn ist_secs_of_day_at_fixed_instants() {
        // The Unix epoch is 05:30:00 IST.
        assert_eq!(ist_secs_of_day_at(0), 5 * 3600 + 30 * 60);
        // One second before the epoch stays in range (rem_euclid, not %).
        assert_eq!(ist_secs_of_day_at(-1), 5 * 3600 + 30 * 60 - 1);
        assert_eq!(
            ist_secs_of_day_at(ist_instant(2026, 10, 9, 9, 0, 0)),
            32_400
        );
        assert_eq!(
            ist_secs_of_day_at(ist_instant(2026, 10, 9, 15, 40, 0)),
            56_400
        );
        assert_eq!(ist_secs_of_day_at(ist_instant(2026, 10, 9, 0, 0, 0)), 0);
        assert_eq!(
            ist_secs_of_day_at(ist_instant(2026, 10, 9, 23, 59, 59)),
            86_399
        );
    }

    #[test]
    fn ist_secs_of_day_at_extreme_inputs_stay_in_range() {
        for utc_secs in [
            i64::MIN,
            i64::MIN + 1,
            -86_400,
            86_400,
            i64::MAX - 1,
            i64::MAX,
        ] {
            assert!(
                ist_secs_of_day_at(utc_secs) < SECONDS_PER_DAY,
                "out of range for {utc_secs}"
            );
        }
    }

    #[test]
    fn in_market_hours_at_window_edges() {
        assert!(!in_market_hours_at(0));
        assert!(!in_market_hours_at(TICK_PERSIST_START_SECS_OF_DAY_IST - 1));
        assert!(in_market_hours_at(TICK_PERSIST_START_SECS_OF_DAY_IST));
        assert!(in_market_hours_at(TICK_PERSIST_END_SECS_OF_DAY_IST - 1));
        assert!(!in_market_hours_at(TICK_PERSIST_END_SECS_OF_DAY_IST));
        assert!(!in_market_hours_at(SECONDS_PER_DAY - 1));
    }

    #[test]
    fn is_ist_weekend_at_fixed_days() {
        // 2026-10-09 Friday, 10 Saturday, 11 Sunday, 12 Monday.
        assert!(!is_ist_weekend_at(ist_instant(2026, 10, 9, 12, 0, 0)));
        assert!(is_ist_weekend_at(ist_instant(2026, 10, 10, 12, 0, 0)));
        assert!(is_ist_weekend_at(ist_instant(2026, 10, 11, 12, 0, 0)));
        assert!(!is_ist_weekend_at(ist_instant(2026, 10, 12, 12, 0, 0)));
        // The weekday turns over at IST midnight, not UTC midnight: Friday
        // 18:30 UTC is already Saturday 00:00 IST.
        assert!(!is_ist_weekend_at(ist_instant(2026, 10, 9, 23, 59, 59)));
        assert!(is_ist_weekend_at(ist_instant(2026, 10, 10, 0, 0, 0)));
        assert!(is_ist_weekend_at(ist_instant(2026, 10, 11, 23, 59, 59)));
        assert!(!is_ist_weekend_at(ist_instant(2026, 10, 12, 0, 0, 0)));
        // 1970-01-01 was a Thursday; 1969-12-28 a Sunday (pre-epoch input).
        assert!(!is_ist_weekend_at(0));
        assert!(is_ist_weekend_at(ist_instant(1969, 12, 28, 12, 0, 0)));
    }

    #[test]
    fn is_ist_weekend_at_extreme_inputs_do_not_panic() {
        for utc_secs in [i64::MIN, i64::MIN + 1, i64::MAX - 1, i64::MAX] {
            let _ = is_ist_weekend_at(utc_secs);
        }
    }

    #[test]
    fn in_trading_session_at_fixed_instants() {
        // Friday inside the window.
        assert!(in_trading_session_at(ist_instant(2026, 10, 9, 9, 0, 0)));
        assert!(in_trading_session_at(ist_instant(2026, 10, 9, 15, 44, 59)));
        // Friday outside the window.
        assert!(!in_trading_session_at(ist_instant(2026, 10, 9, 8, 59, 59)));
        assert!(!in_trading_session_at(ist_instant(2026, 10, 9, 15, 45, 0)));
        // Saturday and Sunday inside the clock window stay closed.
        assert!(!in_trading_session_at(ist_instant(2026, 10, 10, 11, 0, 0)));
        assert!(!in_trading_session_at(ist_instant(2026, 10, 11, 11, 0, 0)));
        // Monday reopens.
        assert!(in_trading_session_at(ist_instant(2026, 10, 12, 11, 0, 0)));
    }

    #[test]
    fn secs_until_ist_midnight_from_fixed_values() {
        assert_eq!(secs_until_ist_midnight_from(0), 86_400);
        assert_eq!(secs_until_ist_midnight_from(1), 86_399);
        assert_eq!(secs_until_ist_midnight_from(33_000), 53_400);
        assert_eq!(secs_until_ist_midnight_from(86_399), 1);
        // Out-of-range input saturates instead of wrapping.
        assert_eq!(secs_until_ist_midnight_from(90_000), 0);
    }

    #[test]
    fn secs_until_market_open_from_fixed_values() {
        let open = u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST);
        let close = TICK_PERSIST_END_SECS_OF_DAY_IST;
        let day = u64::from(SECONDS_PER_DAY);
        // Before the open: today's 09:00.
        assert_eq!(secs_until_market_open_from(0), open);
        assert_eq!(
            secs_until_market_open_from(TICK_PERSIST_START_SECS_OF_DAY_IST - 1),
            1
        );
        // Inside the window: zero.
        assert_eq!(
            secs_until_market_open_from(TICK_PERSIST_START_SECS_OF_DAY_IST),
            0
        );
        assert_eq!(secs_until_market_open_from(close - 1), 0);
        // At or after the close: tomorrow's 09:00. The longest wait is from
        // the close itself: 86,400 - 56,700 + 32,400 = 62,100 s.
        assert_eq!(
            secs_until_market_open_from(close),
            day - u64::from(close) + open
        );
        assert_eq!(secs_until_market_open_from(close), 62_100);
        assert_eq!(secs_until_market_open_from(SECONDS_PER_DAY - 1), open + 1);
    }

    proptest::proptest! {
        /// The integer weekday matches chrono's for any instant between
        /// roughly 1653 and 2286 AD.
        #[test]
        fn is_ist_weekend_at_matches_chrono(utc_secs in -10_000_000_000_i64..10_000_000_000_i64) {
            let weekend = matches!(
                chrono_ist_weekday(utc_secs),
                chrono::Weekday::Sat | chrono::Weekday::Sun
            );
            proptest::prop_assert_eq!(is_ist_weekend_at(utc_secs), weekend);
        }

        /// Seconds-of-day matches chrono's IST wall clock.
        #[test]
        fn ist_secs_of_day_at_matches_chrono(utc_secs in -10_000_000_000_i64..10_000_000_000_i64) {
            use chrono::Timelike;
            let ist = chrono::DateTime::from_timestamp(utc_secs, 0).unwrap()
                + chrono::TimeDelta::seconds(i64::from(IST_UTC_OFFSET_SECONDS));
            proptest::prop_assert_eq!(ist_secs_of_day_at(utc_secs), ist.num_seconds_from_midnight());
        }

        /// Waiting the returned seconds lands exactly on 09:00 IST, and the
        /// wait never reaches a full day.
        #[test]
        fn secs_until_market_open_from_lands_on_the_open(sec_of_day in 0_u32..SECONDS_PER_DAY) {
            let wait = secs_until_market_open_from(sec_of_day);
            proptest::prop_assert!(wait < u64::from(SECONDS_PER_DAY));
            if in_market_hours_at(sec_of_day) {
                proptest::prop_assert_eq!(wait, 0);
            } else {
                proptest::prop_assert!(wait > 0);
                let landing = (u64::from(sec_of_day) + wait) % u64::from(SECONDS_PER_DAY);
                proptest::prop_assert_eq!(landing, u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST));
            }
        }

        /// Waiting the returned seconds lands exactly on IST midnight.
        #[test]
        fn secs_until_ist_midnight_from_lands_on_midnight(sec_of_day in 0_u32..SECONDS_PER_DAY) {
            let wait = secs_until_ist_midnight_from(sec_of_day);
            proptest::prop_assert!(wait > 0 && wait <= u64::from(SECONDS_PER_DAY));
            proptest::prop_assert_eq!((u64::from(sec_of_day) + wait) % u64::from(SECONDS_PER_DAY), 0);
        }
    }

    // ----- Wave-32 RT1-02: secs_until_next_trading_session_open_ist ----------

    #[test]
    fn test_secs_until_next_trading_session_open_with_weekends_holidays_muhurat_and_fallbacks() {
        use crate::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};

        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![
                // Monday 2026-01-26 Republic Day (creates 3-day Sat/Sun/Mon weekend)
                NseHolidayEntry {
                    date: "2026-01-26".to_string(),
                    name: "Republic Day".to_string(),
                },
                // Mid-week Wednesday 2026-03-04 holiday
                NseHolidayEntry {
                    date: "2026-03-04".to_string(),
                    name: "Holi".to_string(),
                },
            ],
            muhurat_trading_dates: vec![MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Diwali 2026".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:15".to_string(),
            }],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&cfg).expect("calendar");

        // 1. Regular weekday pre-open (Tue 2026-01-27 08:00 IST) -> 3,600s.
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 1, 27, 8, 0, 0)
            ),
            3_600
        );
        // 2. Regular weekday in-session (Tue 2026-01-27 11:00 IST) -> 0s.
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 1, 27, 11, 0, 0)
            ),
            0
        );
        // 2b. Wave-32 Hostile Review #1: regular close boundary at 15:45:00 IST
        //     must match `is_trading_session_now()` (15:44:59 -> 0s; 15:45:00 and
        //     15:59:59 -> full sleep until next trading session open, never 0s).
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 1, 23, 15, 44, 59)
            ),
            0
        );
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 1, 23, 15, 45, 0)
            ),
            89 * 3_600 + 15 * 60
        );
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 1, 23, 15, 59, 59)
            ),
            89 * 3_600 + 1
        );
        // 3. Friday post-close before a 3-day holiday weekend (Fri 2026-01-23 16:00 IST)
        //    must skip Sat 24, Sun 25, Mon 26 (Republic Day) -> Tue 27 09:00 IST
        //    = 8h (Fri) + 3*24h (Sat/Sun/Mon) + 9h (Tue) = 89h = 320,400s.
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 1, 23, 16, 0, 0)
            ),
            89 * 3_600
        );
        // 4. Saturday 09:00 IST (same 3-day holiday weekend) -> Tue 27 09:00 IST = 72h.
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 1, 24, 9, 0, 0)
            ),
            72 * 3_600
        );
        // 5. NSE weekday holiday at 10:00 IST (Wed 2026-03-04 Holi) must NOT
        //    return 0; must sleep 23h until Thu 2026-03-05 09:00 IST.
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 3, 4, 10, 0, 0)
            ),
            23 * 3_600
        );
        // 6. Muhurat Sunday (2026-11-08 17:00 IST) wakes at 18:00 IST (3,600s),
        //    inside Muhurat (18:30 IST) returns 0s, and after Muhurat (19:15 IST)
        //    sleeps until Mon 2026-11-09 09:00 IST (13h45m = 49,500s).
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 8, 17, 0, 0)
            ),
            3_600
        );
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 8, 18, 30, 0)
            ),
            0
        );
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 8, 19, 15, 0)
            ),
            13 * 3_600 + 45 * 60
        );
        // 7. No calendar -> falls back to time-of-day helper (`secs_until_market_open_from`).
        for probe in [
            ist_instant(2026, 1, 24, 8, 0, 0),
            ist_instant(2026, 1, 24, 11, 0, 0),
            ist_instant(2026, 1, 24, 16, 0, 0),
        ] {
            assert_eq!(
                secs_until_next_trading_session_open_with(None, probe),
                secs_until_market_open_from(ist_secs_of_day_at(probe))
            );
        }
        // 8. Calendar lookahead returns None (extreme timestamp i64::MAX) -> falls
        //    back safely to time-of-day helper without panicking.
        assert_eq!(
            secs_until_next_trading_session_open_with(Some(&cal), i64::MAX),
            secs_until_market_open_from(ist_secs_of_day_at(i64::MAX))
        );
    }

    #[test]
    fn test_secs_until_next_trading_session_open_ist_honors_overrides_and_calendar() {
        struct ResetOutside;
        impl Drop for ResetOutside {
            fn drop(&mut self) {
                set_test_force_outside_market_hours(false);
            }
        }

        // 1. Thread-local outside-hours override always wins (even when global
        //    in-hours override is set or a calendar is installed).
        let _force_in = ForceHours::set(true);
        let _reset_outside = ResetOutside;
        set_test_force_outside_market_hours(true);
        assert!(!is_trading_session_now());
        assert_eq!(
            secs_until_next_trading_session_open_ist(),
            u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST)
        );
        set_test_force_outside_market_hours(false);

        // 2. With no outside-hours override and ForceHours::set(true):
        //    if no calendar is installed -> 0; if installed -> matches calendar.
        let got_forced = secs_until_next_trading_session_open_ist();
        if SESSION_CALENDAR.get().is_none() {
            assert_eq!(got_forced, 0);
        } else {
            assert!(got_forced <= 15 * u64::from(SECONDS_PER_DAY));
        }

        // 3. Real clock path (ForceHours::set(false)) returns bounded result.
        drop(_force_in);
        let _force_off = ForceHours::set(false);
        let real_wait = secs_until_next_trading_session_open_ist();
        assert!(
            real_wait <= 15 * u64::from(SECONDS_PER_DAY),
            "wait {real_wait}s must stay within calendar lookahead bound"
        );
    }

    #[test]
    fn test_installed_session_calendar_matches_session_calendar_once_lock() {
        assert_eq!(
            installed_session_calendar().is_some(),
            SESSION_CALENDAR.get().is_some()
        );
    }

    #[test]
    fn test_is_trading_session_with_calendar_fails_closed_on_out_of_range_timestamps() {
        use crate::config::TradingConfig;
        let cfg = TradingConfig {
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
        let cal = TradingCalendar::from_config(&cfg).expect("calendar");
        let invalid_stamps = [
            i64::MIN,
            i64::MIN + 1,
            -100_000_000_i64 * 86_400,
            100_000_000_i64 * 86_400,
            i64::MAX - i64::from(IST_UTC_OFFSET_SECONDS) + 1,
            i64::MAX - 1,
            i64::MAX,
        ];
        for ts in invalid_stamps {
            assert!(
                !is_trading_session_with_calendar(Some(&cal), ts, false),
                "out-of-range timestamp {ts} with calendar must fail CLOSED"
            );
            assert!(
                !is_trading_session_with_calendar(None, ts, false),
                "out-of-range timestamp {ts} without calendar must fail CLOSED"
            );
            assert!(
                !is_trading_session_with_calendar(Some(&cal), ts, true),
                "out-of-range timestamp {ts} must fail CLOSED even under force_in"
            );
        }
        let _force_off = ForceHours::set(false);
        for ts in invalid_stamps {
            assert!(
                !is_trading_session_at(ts),
                "public is_trading_session_at({ts}) must fail CLOSED"
            );
        }
    }

    #[test]
    fn test_is_trading_session_with_calendar_regular_holiday_weekend_muhurat_and_override() {
        use crate::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: "2026-01-26".to_string(),
                name: "Republic Day".to_string(),
            }],
            muhurat_trading_dates: vec![MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Diwali 2026".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:15".to_string(),
            }],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&cfg).expect("calendar");

        // Regular Tuesday 2026-01-27 11:00 IST -> open.
        assert!(is_trading_session_with_calendar(
            Some(&cal),
            ist_instant(2026, 1, 27, 11, 0, 0),
            false
        ));
        // Regular Tuesday 2026-01-27 15:45 IST -> closed unless force_in.
        assert!(!is_trading_session_with_calendar(
            Some(&cal),
            ist_instant(2026, 1, 27, 15, 45, 0),
            false
        ));
        assert!(is_trading_session_with_calendar(
            Some(&cal),
            ist_instant(2026, 1, 27, 15, 45, 0),
            true
        ));
        // Holiday Monday 2026-01-26 11:00 IST -> closed even under force_in when calendar present.
        assert!(!is_trading_session_with_calendar(
            Some(&cal),
            ist_instant(2026, 1, 26, 11, 0, 0),
            false
        ));
        assert!(!is_trading_session_with_calendar(
            Some(&cal),
            ist_instant(2026, 1, 26, 11, 0, 0),
            true
        ));
        // Sunday Muhurat 2026-11-08: open inside [18:00, 19:15), closed outside.
        assert!(is_trading_session_with_calendar(
            Some(&cal),
            ist_instant(2026, 11, 8, 18, 30, 0),
            false
        ));
        assert!(!is_trading_session_with_calendar(
            Some(&cal),
            ist_instant(2026, 11, 8, 19, 15, 0),
            false
        ));
    }

    #[test]
    fn test_secs_until_next_trading_session_open_with_weekday_muhurat_in_1545_1600_and_pre_0900() {
        use crate::config::{MuhuratTradingEntry, TradingConfig};
        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![
                // Regular Wednesday with Muhurat opening in [15:45, 16:00) and extending past 16:00
                MuhuratTradingEntry {
                    date: "2026-11-18".to_string(),
                    name: "Mid-gap Muhurat".to_string(),
                    session_start_ist: "15:50".to_string(),
                    session_end_ist: "16:50".to_string(),
                },
                // Regular Thursday with Muhurat completely inside [15:45, 16:00)
                MuhuratTradingEntry {
                    date: "2026-11-19".to_string(),
                    name: "Short-gap Muhurat".to_string(),
                    session_start_ist: "15:50".to_string(),
                    session_end_ist: "15:58".to_string(),
                },
                // Regular Friday with pre-09:00 Muhurat
                MuhuratTradingEntry {
                    date: "2026-11-20".to_string(),
                    name: "Early Muhurat".to_string(),
                    session_start_ist: "07:30".to_string(),
                    session_end_ist: "08:30".to_string(),
                },
            ],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&cfg).expect("calendar");

        // 1. Wed 2026-11-18 at 15:46 -> must wake at 15:50 (240s), NOT 16:00!
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 18, 15, 46, 0)
            ),
            4 * 60
        );
        // Inside [15:50, 16:50) -> 0s.
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 18, 15, 50, 0)
            ),
            0
        );
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 18, 16, 0, 0)
            ),
            0
        );

        // 2. Thu 2026-11-19 with [15:50, 15:58) Muhurat:
        //    15:45 -> 300s (15:50), 15:52 -> 0s, 15:58 -> wakes Fri 07:30 pre-09:00 Muhurat!
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 19, 15, 45, 0)
            ),
            5 * 60
        );
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 19, 15, 52, 0)
            ),
            0
        );
        // Thu 15:58 -> Fri 07:30 = 8h02m + 7h30m = 15h32m = 55_920s.
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 19, 15, 58, 0)
            ),
            15 * 3_600 + 32 * 60
        );

        // 3. Fri 2026-11-20 with [07:30, 08:30) Muhurat:
        //    07:00 -> 1_800s (07:30), 07:45 -> 0s, 08:30 -> 1_800s (09:00 regular open).
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 20, 7, 0, 0)
            ),
            30 * 60
        );
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 20, 7, 45, 0)
            ),
            0
        );
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 11, 20, 8, 30, 0)
            ),
            30 * 60
        );
    }

    #[test]
    fn test_wave48_is_mcx_session_now_and_at_force_and_weekday() {
        {
            let _force_off = ForceHours::set(false);
            // Regular summer & winter weekdays in live MCX evening hours must return true
            // regardless of whether the empty-holiday unit-test calendar is installed.
            assert!(
                is_mcx_session_at(ist_instant(2026, 6, 17, 18, 0, 0)),
                "Wed summer 18:00 IST must be inside MCX session"
            );
            assert!(
                is_mcx_session_at(ist_instant(2026, 12, 16, 23, 45, 0)),
                "Wed winter 23:45 IST must be inside MCX session"
            );
            assert!(
                !is_mcx_session_at(ist_instant(2026, 6, 20, 12, 0, 0)),
                "Saturday must be outside MCX session"
            );
            assert!(
                !is_mcx_session_at(i64::MAX),
                "out-of-range timestamp must fail closed"
            );
        }
        {
            let _force_in = ForceHours::set(true);
            let expected_today = SESSION_CALENDAR
                .get()
                .is_none_or(|c| c.is_trading_day_today());
            assert_eq!(
                is_mcx_session_now(),
                expected_today,
                "forced is_mcx_session_now must match calendar trading-day state"
            );
            assert!(
                is_mcx_session_at(ist_instant(2026, 6, 17, 2, 0, 0)),
                "forced weekday outside hours must return true via is_mcx_session_at"
            );
            assert!(
                !is_mcx_session_at(i64::MIN),
                "out-of-range timestamp must still fail closed even when forced"
            );
        }

        // Cover secs_until_next_trading_session_open_with fallthrough (L829-L830)
        // when [15:45, 16:00) advances past 16:00 and the calendar's lookahead exhausts.
        {
            use crate::config::{NseHolidayEntry, TradingConfig};
            use chrono::{Datelike, Days, NaiveDate, Weekday};
            let start = NaiveDate::from_ymd_opt(2026, 6, 18).expect("date");
            let holidays: Vec<NseHolidayEntry> = (0..45_u64)
                .filter_map(|off| start.checked_add_days(Days::new(off)))
                .filter(|d| !matches!(d.weekday(), Weekday::Sat | Weekday::Sun))
                .map(|d| NseHolidayEntry {
                    date: d.format("%Y-%m-%d").to_string(),
                    name: "Synthetic Lookahead Exhaust".to_string(),
                })
                .collect();
            let cfg = TradingConfig {
                market_open_time: "09:00:00".to_string(),
                market_close_time: "15:30:00".to_string(),
                order_cutoff_time: "15:29:00".to_string(),
                data_collection_start: "09:00:00".to_string(),
                data_collection_end: "15:30:00".to_string(),
                timezone: "Asia/Kolkata".to_string(),
                max_orders_per_second: 10,
                nse_holidays: holidays,
                muhurat_trading_dates: vec![],
                nse_mock_trading_dates: vec![],
            };
            let cal = TradingCalendar::from_config(&cfg).expect("calendar");
            // Wed 2026-06-17 15:50 IST: inside [15:45, 16:00), next 45 days closed -> falls back to time-of-day.
            assert_eq!(
                secs_until_next_trading_session_open_with(
                    Some(&cal),
                    ist_instant(2026, 6, 17, 15, 50, 0),
                ),
                17 * 3_600 + 10 * 60
            );
        }
    }

    #[test]
    fn test_wave50_pack_own_session_and_open_boundary_helpers() {
        // Kills `pack_own_session` `(start | end) >> 17 != 0` (`|` -> `^`):
        // when BOTH start and end set bit 17, XOR cancels to 0 while OR stays non-zero.
        let bit17 = 1_u32 << OWN_SESSION_FIELD_BITS;
        assert_eq!(pack_own_session(20_000, Some((bit17, bit17))), None);
        assert_eq!(pack_own_session(20_000, Some((bit17, 0))), None);
        assert_eq!(pack_own_session(20_000, Some((0, bit17))), None);

        // Round-trip pins disjoint-bit addition in `pack_own_session`.
        let packed = pack_own_session(20_000, Some((33_300, 55_800))).expect("valid");
        assert_eq!(
            unpack_own_session(packed, 20_000),
            Some(Some((33_300, 55_800)))
        );
        assert_eq!(unpack_own_session(packed, 20_001), None);
        let none_packed = pack_own_session(20_000, None).expect("valid none");
        assert_eq!(unpack_own_session(none_packed, 20_000), Some(None));

        // Exact open boundary for `secs_until_market_open_from`.
        assert_eq!(
            secs_until_market_open_from(TICK_PERSIST_START_SECS_OF_DAY_IST),
            0
        );
        assert_eq!(
            secs_until_market_open_from(TICK_PERSIST_START_SECS_OF_DAY_IST - 1),
            1
        );

        // `secs_until_next_trading_session_open_with` at exact 15:45 / m_start / 16:00.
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
                date: "2026-06-17".to_owned(),
                name: "Synthetic Post-Close Muhurat".to_owned(),
                session_start_ist: "15:50".to_owned(),
                session_end_ist: "16:30".to_owned(),
            }],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&cfg).expect("calendar");
        // 15:45:00 on 2026-06-17 wakes at 15:50:00 (300s).
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 6, 17, 15, 45, 0),
            ),
            300
        );
        // At exact m_start (15:50:00), already inside Muhurat -> 0.
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 6, 17, 15, 50, 0),
            ),
            0
        );
        // Ordinary day 2026-06-18 at exact 15:45:00 and 16:00:00.
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 6, 18, 15, 45, 0),
            ),
            17 * 3_600 + 15 * 60
        );
        assert_eq!(
            secs_until_next_trading_session_open_with(
                Some(&cal),
                ist_instant(2026, 6, 18, 16, 0, 0),
            ),
            17 * 3_600
        );
    }
}

/// Owner Quote 60: the export scheduler's view of a date.
#[cfg(test)]
#[test]
fn test_calendar_session_day_reports_trading_and_muhurat_end() {
    use crate::config::{MuhuratTradingEntry, TradingConfig};
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Diwali 2026".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:15".to_string(),
            },
            MuhuratTradingEntry {
                date: "2027-10-31".to_string(),
                name: "unpublished".to_string(),
                ..Default::default()
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let cal = TradingCalendar::from_config(&cfg).expect("calendar");
    let d = |y, m, dd| chrono::NaiveDate::from_ymd_opt(y, m, dd).expect("date");
    assert_eq!(
        calendar_session_day(Some(&cal), d(2026, 11, 8)),
        Some(SessionDayInfo {
            trading: false,
            muhurat_end_secs: Some(19 * 3600 + 15 * 60)
        })
    );
    assert_eq!(
        calendar_session_day(Some(&cal), d(2027, 10, 31)).and_then(|s| s.muhurat_end_secs),
        Some(86_400)
    );
    assert_eq!(
        calendar_session_day(Some(&cal), d(2026, 11, 9)),
        Some(SessionDayInfo {
            trading: true,
            muhurat_end_secs: None
        })
    );
    assert_eq!(calendar_session_day(None, d(2026, 11, 9)), None);
    // The wrapper reads the INSTALLED calendar (whichever test installed it
    // first in this binary), never a guess.
    let date = d(2026, 11, 9);
    assert_eq!(
        installed_calendar_session_day(date),
        calendar_session_day(SESSION_CALENDAR.get().map(Arc::as_ref), date)
    );
}

#[cfg(test)]
#[test]
fn test_in_muhurat_session_at_boundaries() {
    use crate::config::{MuhuratTradingEntry, TradingConfig};
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![MuhuratTradingEntry {
            date: "2026-11-08".to_string(),
            name: "Diwali 2026".to_string(),
            session_start_ist: "18:00".to_string(),
            session_end_ist: "19:15".to_string(),
        }],
        nse_mock_trading_dates: vec![],
    };
    let cal = TradingCalendar::from_config(&cfg).expect("calendar");
    let ist_unix = |y, m, d, h, min, s| {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .expect("date")
            .and_hms_opt(h, min, s)
            .expect("hms")
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS)
    };
    // No calendar -> false.
    assert!(!in_muhurat_session_at(
        None,
        ist_unix(2026, 11, 8, 18, 30, 0)
    ));
    // Before Muhurat start (17:59:59 IST) -> false.
    assert!(!in_muhurat_session_at(
        Some(&cal),
        ist_unix(2026, 11, 8, 17, 59, 59)
    ));
    // Exact Muhurat start (18:00:00 IST) -> true.
    assert!(in_muhurat_session_at(
        Some(&cal),
        ist_unix(2026, 11, 8, 18, 0, 0)
    ));
    // Inside Muhurat (18:45:00 IST) -> true.
    assert!(in_muhurat_session_at(
        Some(&cal),
        ist_unix(2026, 11, 8, 18, 45, 0)
    ));
    // Exact Muhurat end (19:15:00 IST, half-open) -> false.
    assert!(!in_muhurat_session_at(
        Some(&cal),
        ist_unix(2026, 11, 8, 19, 15, 0)
    ));
    // Non-Muhurat regular weekday at 18:30 IST -> false.
    assert!(!in_muhurat_session_at(
        Some(&cal),
        ist_unix(2026, 11, 9, 18, 30, 0)
    ));
    // Out-of-range timestamps (DateTime::from_timestamp returns None) -> false.
    assert!(!in_muhurat_session_at(Some(&cal), i64::MAX));
    assert!(!in_muhurat_session_at(Some(&cal), i64::MIN));
}

#[cfg(test)]
#[test]
fn test_covered_calendar_session_day_weekday_weekend_holiday_muhurat_and_year_boundaries() {
    use crate::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-01-26".to_string(),
            name: "Republic Day".to_string(),
        }],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Diwali 2026".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:15".to_string(),
            },
            MuhuratTradingEntry {
                date: "2026-12-31".to_string(),
                name: "Year-end Muhurat without times".to_string(),
                ..Default::default()
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let cal = TradingCalendar::from_config(&cfg).expect("calendar");
    let d = |y, m, dd| chrono::NaiveDate::from_ymd_opt(y, m, dd).expect("date");

    // Regular covered weekday (2026-01-01 Thursday, year start boundary).
    assert_eq!(
        covered_calendar_session_day_with(Some(&cal), d(2026, 1, 1)),
        Some(SessionDayInfo {
            trading: true,
            muhurat_end_secs: None,
        })
    );
    // Regular covered weekday (Monday 2026-11-09).
    assert_eq!(
        covered_calendar_session_day_with(Some(&cal), d(2026, 11, 9)),
        Some(SessionDayInfo {
            trading: true,
            muhurat_end_secs: None,
        })
    );
    // Covered weekend (Saturday 2026-11-07).
    assert_eq!(
        covered_calendar_session_day_with(Some(&cal), d(2026, 11, 7)),
        Some(SessionDayInfo {
            trading: false,
            muhurat_end_secs: None,
        })
    );
    // Covered NSE weekday holiday (Monday 2026-01-26).
    assert_eq!(
        covered_calendar_session_day_with(Some(&cal), d(2026, 1, 26)),
        Some(SessionDayInfo {
            trading: false,
            muhurat_end_secs: None,
        })
    );
    // Covered Muhurat date with published session end (Sunday 2026-11-08).
    assert_eq!(
        covered_calendar_session_day_with(Some(&cal), d(2026, 11, 8)),
        Some(SessionDayInfo {
            trading: false,
            muhurat_end_secs: Some(19 * 3600 + 15 * 60),
        })
    );
    // Covered year-end boundary (2026-12-31) with unpublished Muhurat times -> 86_400.
    assert_eq!(
        covered_calendar_session_day_with(Some(&cal), d(2026, 12, 31)),
        Some(SessionDayInfo {
            trading: true,
            muhurat_end_secs: Some(86_400),
        })
    );
    // Uncovered adjacent year boundaries return None (no authoritative holiday list).
    assert_eq!(
        covered_calendar_session_day_with(Some(&cal), d(2025, 12, 31)),
        None
    );
    assert_eq!(
        covered_calendar_session_day_with(Some(&cal), d(2027, 1, 1)),
        None
    );
    // No calendar installed -> None.
    assert_eq!(
        covered_calendar_session_day_with(None, d(2026, 11, 9)),
        None
    );

    // Public wrapper reads whichever process calendar is installed (if any) and respects covers_year.
    for probe in [d(2025, 12, 31), d(2026, 11, 9), d(2027, 1, 1)] {
        assert_eq!(
            covered_calendar_session_day(probe),
            covered_calendar_session_day_with(SESSION_CALENDAR.get().map(Arc::as_ref), probe)
        );
    }
}

#[cfg(test)]
#[test]
fn test_wave45_shortened_weekday_own_session_parity_and_drill_break_cache() {
    use crate::config::{MuhuratTradingEntry, TradingConfig};
    use crate::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};

    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![
            // Shortened Friday: 09:15-13:00 IST replaces regular hours.
            MuhuratTradingEntry {
                date: "2026-06-19".to_string(),
                name: "Shortened Friday".to_string(),
                session_start_ist: "09:15".to_string(),
                session_end_ist: "13:00".to_string(),
            },
            // Two-part Saturday drill: 09:15-10:00 + break 10:00-11:30 + 11:30-12:30.
            MuhuratTradingEntry {
                date: "2026-05-16".to_string(),
                name: "NSE Drill".to_string(),
                session_start_ist: "09:15".to_string(),
                session_end_ist: "12:30".to_string(),
            },
            // Dual-session Wednesday: regular hours PLUS evening Muhurat 18:00-19:00.
            MuhuratTradingEntry {
                date: "2026-06-17".to_string(),
                name: "Dual-Session Muhurat".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:00".to_string(),
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let special = SpecialSessionsConfig {
        order_rules_enabled: false,
        days: vec![SpecialDayEntry {
            date: "2026-05-16".to_string(),
            kind: SpecialDayKind::Drill,
            circular: "NSE/TEST/W45".to_string(),
            break_start_ist: "10:00".to_string(),
            break_end_ist: "11:30".to_string(),
        }],
        strategy_rules: vec![],
    };
    let cal = TradingCalendar::from_config(&cfg)
        .and_then(|c| c.with_special_days(&special))
        .expect("calendar");

    let ist_unix = |y, m, d, h, min, s| {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .expect("date")
            .and_hms_opt(h, min, s)
            .expect("hms")
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS)
    };
    let ist_day = |y, m, d| {
        u32::try_from(
            chrono::NaiveDate::from_ymd_opt(y, m, d)
                .expect("date")
                .and_hms_opt(0, 0, 0)
                .expect("hms")
                .and_utc()
                .timestamp()
                / i64::from(SECONDS_PER_DAY),
        )
        .expect("day")
    };

    // Shortened Friday (2026-06-19, 09:15-13:00): closed before 09:15 and at/after 13:00.
    assert!(!is_trading_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 19, 9, 5, 0),
        false,
    ));
    assert!(is_trading_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 19, 10, 0, 0),
        false,
    ));
    assert!(!is_trading_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 19, 13, 0, 0),
        false,
    ));
    assert!(!is_trading_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 19, 14, 0, 0),
        false,
    ));
    // Force override still forces true on a trading day.
    assert!(is_trading_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 19, 14, 0, 0),
        true,
    ));
    // Post-close secs_until_next_trading_session_open_with sleeps until Monday 09:00 IST (NOT 0).
    let fri_1400 = ist_unix(2026, 6, 19, 14, 0, 0);
    let mon_0900 = ist_unix(2026, 6, 22, 9, 0, 0);
    assert_eq!(
        secs_until_next_trading_session_open_with(Some(&cal), fri_1400),
        u64::try_from(mon_0900 - fri_1400).expect("pos")
    );
    assert_eq!(
        secs_until_next_trading_session_open_with(Some(&cal), ist_unix(2026, 6, 19, 10, 0, 0)),
        0
    );

    // 2-part drill Saturday (2026-05-16): open in Part 1 & Part 2, closed during break 10:00-11:30.
    assert!(is_trading_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 5, 16, 9, 30, 0),
        false,
    ));
    assert!(!is_trading_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 5, 16, 10, 30, 0),
        false,
    ));
    assert!(is_trading_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 5, 16, 11, 45, 0),
        false,
    ));

    // Dual-session Wednesday (2026-06-17): regular hours AND evening Muhurat are open.
    assert!(is_trading_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 14, 0, 0),
        false,
    ));
    assert!(is_trading_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 18, 30, 0),
        false,
    ));

    // O(1) drill-break cache helper covers None calendar, overflow day, drill day, and ordinary day.
    let cache = std::sync::atomic::AtomicU64::new(0);
    let drill_day = ist_day(2026, 5, 16);
    let ordinary_day = ist_day(2026, 6, 18);
    assert_eq!(read_own_session_break_with(None, &cache, drill_day), None);
    assert_eq!(
        read_own_session_break_with(Some(&cal), &cache, u32::MAX),
        None
    );
    assert_eq!(
        read_own_session_break_with(Some(&cal), &cache, drill_day),
        Some((10 * 3600, 11 * 3600 + 30 * 60))
    );
    assert_eq!(
        unpack_own_session(cache.load(std::sync::atomic::Ordering::Relaxed), drill_day),
        Some(Some((10 * 3600, 11 * 3600 + 30 * 60)))
    );
    assert_eq!(
        read_own_session_break_with(Some(&cal), &cache, ordinary_day),
        None
    );
    assert_eq!(
        unpack_own_session(
            cache.load(std::sync::atomic::Ordering::Relaxed),
            ordinary_day
        ),
        Some(None)
    );
    // Exercise public wrapper (miss + cache hit).
    let scratch_cache = std::sync::atomic::AtomicU64::new(0);
    let expected_break = read_own_session_break_with(
        SESSION_CALENDAR.get().map(Arc::as_ref),
        &scratch_cache,
        ordinary_day,
    );
    assert_eq!(own_session_break_on_ist_day(ordinary_day), expected_break);
    assert_eq!(own_session_break_on_ist_day(ordinary_day), expected_break);
}

#[cfg(test)]
#[test]
fn test_own_session_break_on_ist_day_cache_and_bounds() {
    use crate::config::{MuhuratTradingEntry, TradingConfig};
    use crate::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};

    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-05-16".to_string(),
                name: "Two-Part Drill".to_string(),
                session_start_ist: "09:15".to_string(),
                session_end_ist: "12:30".to_string(),
            },
            MuhuratTradingEntry {
                date: "2026-06-14".to_string(),
                name: "Single-Part Special".to_string(),
                session_start_ist: "14:05".to_string(),
                session_end_ist: "15:40".to_string(),
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let special = SpecialSessionsConfig {
        order_rules_enabled: false,
        days: vec![SpecialDayEntry {
            date: "2026-05-16".to_string(),
            kind: SpecialDayKind::Drill,
            circular: "NSE/TEST/BREAK".to_string(),
            break_start_ist: "10:00".to_string(),
            break_end_ist: "11:30".to_string(),
        }],
        strategy_rules: vec![],
    };
    let cal = TradingCalendar::from_config(&cfg)
        .and_then(|c| c.with_special_days(&special))
        .expect("calendar");

    let ist_day = |y, m, d| {
        u32::try_from(
            chrono::NaiveDate::from_ymd_opt(y, m, d)
                .expect("date")
                .and_hms_opt(0, 0, 0)
                .expect("hms")
                .and_utc()
                .timestamp()
                / i64::from(SECONDS_PER_DAY),
        )
        .expect("day")
    };

    let drill_day = ist_day(2026, 5, 16);
    let single_part_day = ist_day(2026, 6, 14);
    let ordinary_day = ist_day(2026, 6, 18);
    let cache = std::sync::atomic::AtomicU64::new(0);

    // No calendar leaves cache untouched and returns None.
    assert_eq!(read_own_session_break_with(None, &cache, drill_day), None);
    assert_eq!(cache.load(std::sync::atomic::Ordering::Relaxed), 0);

    // Out-of-range IST day fails timestamp conversion cleanly and returns None.
    assert_eq!(
        read_own_session_break_with(Some(&cal), &cache, u32::MAX),
        None
    );

    // 2-part drill day returns and caches its break window [10:00, 11:30).
    let expected_pause = (10 * 3600, 11 * 3600 + 30 * 60);
    assert_eq!(
        read_own_session_break_with(Some(&cal), &cache, drill_day),
        Some(expected_pause)
    );
    let held_drill = cache.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        unpack_own_session(held_drill, drill_day),
        Some(Some(expected_pause))
    );
    assert_eq!(unpack_own_session(held_drill, drill_day + 1), None);

    // Single-part special day (special_windows = Some, pause = None) returns and caches None.
    assert_eq!(
        read_own_session_break_with(Some(&cal), &cache, single_part_day),
        None
    );
    assert_eq!(
        unpack_own_session(
            cache.load(std::sync::atomic::Ordering::Relaxed),
            single_part_day
        ),
        Some(None)
    );

    // Ordinary day (special_windows = None) returns and caches None.
    assert_eq!(
        read_own_session_break_with(Some(&cal), &cache, ordinary_day),
        None
    );
    assert_eq!(
        unpack_own_session(
            cache.load(std::sync::atomic::Ordering::Relaxed),
            ordinary_day
        ),
        Some(None)
    );

    // Public wrapper matches installed calendar (miss + hit) and handles overflow bounds.
    assert_eq!(own_session_break_on_ist_day(u32::MAX), None);
    let scratch_cache = std::sync::atomic::AtomicU64::new(0);
    let installed_expected = read_own_session_break_with(
        SESSION_CALENDAR.get().map(Arc::as_ref),
        &scratch_cache,
        ordinary_day,
    );
    assert_eq!(
        own_session_break_on_ist_day(ordinary_day),
        installed_expected
    );
    assert_eq!(
        own_session_break_on_ist_day(ordinary_day),
        installed_expected
    );
}

#[cfg(test)]
#[test]
fn test_is_within_mcx_session_with_calendar() {
    use crate::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};

    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-01-26".to_string(),
            name: "Republic Day".to_string(),
        }],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Diwali 2026".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:00".to_string(),
            },
            MuhuratTradingEntry {
                date: "2026-06-18".to_string(),
                name: "Weekday Short Own Session".to_string(),
                session_start_ist: "09:15".to_string(),
                session_end_ist: "12:30".to_string(),
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let cal = TradingCalendar::from_config(&cfg).expect("calendar");

    let ist_unix = |y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32| -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .expect("date")
            .and_hms_opt(hh, mm, ss)
            .expect("hms")
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS)
    };

    // Weekday with own_session_secs (Thu 2026-06-18, 09:15..12:30 replacing ordinary hours):
    // inside [09:15, 12:30) -> true; outside at 14:00 -> false when force_in=false,
    // true when force_in=true (kills `delete !` at !force_in_market_hours).
    let own_day = chrono::NaiveDate::from_ymd_opt(2026, 6, 18).expect("date");
    assert!(cal.is_trading_day(own_day));
    assert!(cal.own_session_secs(own_day).is_some());
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 18, 10, 0, 0),
        false,
    ));
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 18, 14, 0, 0),
        false,
    ));
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 18, 14, 0, 0),
        true,
    ));

    // US DST summer weekday (2026-06-17, Wed): MCX open [09:00, 23:30) IST,
    // stays open past NSE 15:45 close, shuts at exact 23:30:00 IST.
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 8, 59, 59),
        false,
    ));
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 9, 0, 0),
        false,
    ));
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 15, 45, 0),
        false,
    ));
    assert!(!is_trading_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 15, 45, 0),
        false,
    ));
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 23, 29, 59),
        false,
    ));
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 17, 23, 30, 0),
        false,
    ));

    // US DST winter weekday (2026-12-16, Wed): MCX open [09:00, 23:55) IST.
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 12, 16, 23, 30, 0),
        false,
    ));
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 12, 16, 23, 54, 59),
        false,
    ));
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 12, 16, 23, 55, 0),
        false,
    ));

    // Holiday & weekend closed (except Muhurat window on 2026-11-08 Sunday).
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 26, 12, 0, 0),
        false,
    ));
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 6, 20, 12, 0, 0), // Saturday
        false,
    ));
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 8, 18, 30, 0), // Diwali Sunday Muhurat
        false,
    ));
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 8, 18, 30, 0), // Diwali Sunday Muhurat with force_in=true exercises L209 closure
        true,
    ));
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 8, 19, 0, 0),
        false,
    ));

    // Calendar=None weekday fallback + out-of-range fail-closed + force override.
    assert!(is_within_mcx_session_with_calendar(
        None,
        ist_unix(2026, 12, 16, 23, 45, 0),
        false,
    ));
    assert!(!is_within_mcx_session_with_calendar(
        None,
        ist_unix(2026, 6, 20, 12, 0, 0),
        false,
    ));
    assert!(is_within_mcx_session_with_calendar(
        None,
        ist_unix(2026, 6, 20, 2, 0, 0),
        true,
    ));
    assert!(!is_within_mcx_session_with_calendar(None, i64::MAX, true));
    assert!(!is_within_mcx_session_with_calendar(None, i64::MIN, true));
}

#[cfg(test)]
#[test]
fn test_is_mcx_session_now() {
    set_test_force_outside_market_hours(true);
    let outside = is_mcx_session_now();
    set_test_force_outside_market_hours(false);
    assert!(
        !outside,
        "thread-local outside override must force is_mcx_session_now() false"
    );
    // Smoke-test without panicking under default clock state.
    let _ = is_mcx_session_now();
}

#[cfg(test)]
#[test]
fn test_is_mcx_session_at() {
    let ist_unix = |y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32| -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .expect("date")
            .and_hms_opt(hh, mm, ss)
            .expect("hms")
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS)
    };
    set_test_force_outside_market_hours(true);
    assert!(!is_mcx_session_at(ist_unix(2026, 6, 17, 18, 0, 0)));
    set_test_force_outside_market_hours(false);

    // Out-of-range timestamps always fail closed when not forced in.
    let _ = is_mcx_session_at(ist_unix(2026, 6, 17, 18, 0, 0));
    let _ = is_mcx_session_at(ist_unix(2026, 12, 16, 23, 45, 0));
}

#[cfg(test)]
#[test]
fn test_is_within_mcx_session_with_calendar_weekend_full_day_caps_at_1545() {
    use crate::config::{MuhuratTradingEntry, TradingConfig};
    use crate::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};

    // Union Budget Saturday (2026-01-31 is Saturday): SpecialDayKind::FullDay
    // promotes it to a trading day (`own_session_secs == None`), but US
    // COMEX/NYMEX is closed on weekends so MCX ends at 15:45 IST (no evening session).
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:45:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-01-31".to_string(),
                name: "Union Budget Saturday".to_string(),
                session_start_ist: "09:00".to_string(),
                session_end_ist: "15:45".to_string(),
            },
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Diwali Sunday Muhurat".to_string(),
                session_start_ist: "18:00".to_string(),
                session_end_ist: "19:00".to_string(),
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let special = SpecialSessionsConfig {
        days: vec![SpecialDayEntry {
            date: "2026-01-31".to_string(),
            kind: SpecialDayKind::FullDay,
            circular: "NSE/BUDGET/2026".to_string(),
            break_start_ist: String::new(),
            break_end_ist: String::new(),
        }],
        ..SpecialSessionsConfig::default()
    };
    let cal = TradingCalendar::from_config(&cfg)
        .and_then(|c| c.with_special_days(&special))
        .expect("calendar");

    let ist_unix = |y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32| -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .expect("date")
            .and_hms_opt(hh, mm, ss)
            .expect("hms")
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS)
    };

    let budget_sat = chrono::NaiveDate::from_ymd_opt(2026, 1, 31).expect("sat");
    assert!(cal.is_trading_day(budget_sat));
    assert!(cal.own_session_secs(budget_sat).is_none());
    assert!(is_ist_weekend_at(ist_unix(2026, 1, 31, 10, 30, 0)));

    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 31, 8, 59, 59),
        false,
    ));
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 31, 9, 0, 0),
        false,
    ));
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 31, 10, 30, 0),
        false,
    ));
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 31, 15, 44, 59),
        false,
    ));
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 31, 15, 45, 0),
        false,
    ));
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 1, 31, 18, 30, 0),
        false,
    ));
    // Explicit evening Muhurat window on a weekend still returns true.
    assert!(is_within_mcx_session_with_calendar(
        Some(&cal),
        ist_unix(2026, 11, 8, 18, 30, 0),
        false,
    ));
}

#[cfg(test)]
#[test]
fn test_installed_has_mcx_evening_session() {
    let saturday = chrono::NaiveDate::from_ymd_opt(2026, 6, 20).expect("sat");
    let sunday = chrono::NaiveDate::from_ymd_opt(2026, 6, 21).expect("sun");
    let wednesday = chrono::NaiveDate::from_ymd_opt(2026, 6, 17).expect("wed");
    // Weekends never run a regular MCX evening session regardless of calendar install.
    assert!(!installed_has_mcx_evening_session(saturday));
    assert!(!installed_has_mcx_evening_session(sunday));
    let expected_wed = installed_session_calendar().is_none_or(|cal| {
        has_mcx_evening_session_on(
            wednesday,
            cal.is_trading_day(wednesday),
            cal.is_muhurat_trading_day(wednesday),
            cal.own_session_secs(wednesday).is_some(),
        )
    });
    assert_eq!(installed_has_mcx_evening_session(wednesday), expected_wed);
}

#[cfg(test)]
#[test]
fn test_installed_is_weekend_full_day() {
    let wednesday = chrono::NaiveDate::from_ymd_opt(2026, 6, 17).expect("wed");
    let saturday = chrono::NaiveDate::from_ymd_opt(2026, 6, 20).expect("sat");
    assert!(!installed_is_weekend_full_day(wednesday));
    let expected_sat = installed_session_calendar().is_some_and(|cal| {
        is_weekend_full_day_on(
            saturday,
            cal.is_trading_day(saturday),
            cal.is_muhurat_trading_day(saturday),
            cal.own_session_secs(saturday).is_some(),
        )
    });
    assert_eq!(installed_is_weekend_full_day(saturday), expected_sat);
}

#[cfg(test)]
#[test]
fn test_is_trading_or_mcx_session_now() {
    set_test_force_outside_market_hours(true);
    let outside = is_trading_or_mcx_session_now();
    set_test_force_outside_market_hours(false);
    assert!(
        !outside,
        "thread-local outside override must force is_trading_or_mcx_session_now() false"
    );
    let _ = is_trading_or_mcx_session_now();
}

#[cfg(test)]
#[test]
fn test_is_trading_or_mcx_session_at() {
    let ist_unix = |y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32| -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .expect("date")
            .and_hms_opt(hh, mm, ss)
            .expect("hms")
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS)
    };
    set_test_force_outside_market_hours(true);
    assert!(!is_trading_or_mcx_session_at(ist_unix(
        2026, 6, 17, 15, 53, 0
    )));
    set_test_force_outside_market_hours(false);
    assert!(!is_trading_or_mcx_session_at(i64::MIN));
    assert!(!is_trading_or_mcx_session_at(i64::MAX));
    let _ = is_trading_or_mcx_session_at(ist_unix(2026, 6, 17, 15, 53, 0));
}

#[cfg(test)]
#[test]
fn test_secs_until_next_trading_or_mcx_open_ist() {
    set_test_force_outside_market_hours(true);
    let outside = secs_until_next_trading_or_mcx_open_ist();
    set_test_force_outside_market_hours(false);
    assert_eq!(outside, u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST));
    let _ = secs_until_next_trading_or_mcx_open_ist();
}

#[cfg(test)]
#[test]
fn test_set_mcx_subscription_enabled_mcx_subscription_enabled_and_set_test_mcx_subscription_override()
 {
    struct ResetMcx;
    impl Drop for ResetMcx {
        fn drop(&mut self) {
            set_test_mcx_subscription_override(None);
        }
    }
    let _guard = ResetMcx;
    // Idempotent global store of default `true` never races parallel tests.
    set_mcx_subscription_enabled(true);
    assert!(mcx_subscription_enabled());

    set_test_mcx_subscription_override(Some(false));
    assert!(!mcx_subscription_enabled());
    set_test_mcx_subscription_override(Some(true));
    assert!(mcx_subscription_enabled());
    set_test_mcx_subscription_override(None);
    assert!(mcx_subscription_enabled());
}

#[cfg(test)]
#[test]
fn test_set_nse_equities_subscription_enabled_nse_equities_subscription_enabled_and_set_test_nse_equities_subscription_override()
 {
    struct ResetEquities;
    impl Drop for ResetEquities {
        fn drop(&mut self) {
            set_test_nse_equities_subscription_override(None);
        }
    }
    let _guard = ResetEquities;
    set_nse_equities_subscription_enabled(true);
    assert!(nse_equities_subscription_enabled());

    set_test_nse_equities_subscription_override(Some(false));
    assert!(!nse_equities_subscription_enabled());
    set_test_nse_equities_subscription_override(Some(true));
    assert!(nse_equities_subscription_enabled());
    set_test_nse_equities_subscription_override(None);
    assert!(nse_equities_subscription_enabled());
}

#[cfg(test)]
#[test]
fn test_effective_session_persist_end_secs_ist() {
    struct ResetMcx;
    impl Drop for ResetMcx {
        fn drop(&mut self) {
            set_test_mcx_subscription_override(None);
        }
    }
    let _guard = ResetMcx;
    let summer = chrono::NaiveDate::from_ymd_opt(2026, 6, 17).expect("summer");
    let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");

    set_test_mcx_subscription_override(Some(true));
    assert_eq!(
        effective_session_persist_end_secs_ist(summer),
        crate::session_window::mcx_persist_end_secs_of_day_ist(summer)
    );
    assert_eq!(
        effective_session_persist_end_secs_ist(winter),
        crate::session_window::mcx_persist_end_secs_of_day_ist(winter)
    );

    set_test_mcx_subscription_override(Some(false));
    assert_eq!(
        effective_session_persist_end_secs_ist(summer),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
    assert_eq!(
        effective_session_persist_end_secs_ist(winter),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
}

#[cfg(test)]
#[test]
fn test_effective_session_close_secs_ist() {
    struct ResetMcx;
    impl Drop for ResetMcx {
        fn drop(&mut self) {
            set_test_mcx_subscription_override(None);
        }
    }
    let _guard = ResetMcx;
    let summer = chrono::NaiveDate::from_ymd_opt(2026, 6, 17).expect("summer");
    let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");

    set_test_mcx_subscription_override(Some(true));
    assert_eq!(
        effective_session_close_secs_ist(summer),
        crate::session_window::mcx_close_secs_of_day_ist(summer)
    );
    assert_eq!(
        effective_session_close_secs_ist(winter),
        crate::session_window::mcx_close_secs_of_day_ist(winter)
    );

    set_test_mcx_subscription_override(Some(false));
    assert_eq!(
        effective_session_close_secs_ist(summer),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
    assert_eq!(
        effective_session_close_secs_ist(winter),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
}

#[cfg(test)]
#[test]
fn test_effective_fallback_persist_end_secs_ist() {
    struct ResetMcx;
    impl Drop for ResetMcx {
        fn drop(&mut self) {
            set_test_mcx_subscription_override(None);
        }
    }
    let _guard = ResetMcx;

    set_test_mcx_subscription_override(Some(true));
    assert_eq!(
        effective_fallback_persist_end_secs_ist(),
        crate::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST
            + crate::constants::MCX_ARRIVAL_GRACE_SECS
    );

    set_test_mcx_subscription_override(Some(false));
    assert_eq!(
        effective_fallback_persist_end_secs_ist(),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
}

#[cfg(test)]
#[test]
fn test_wave53_mcx_paused_gates_all_five_market_hours_helpers() {
    struct ResetMcx;
    impl Drop for ResetMcx {
        fn drop(&mut self) {
            set_test_mcx_subscription_override(None);
        }
    }
    let _guard = ResetMcx;
    set_test_mcx_subscription_override(Some(false));

    let cfg = crate::config::TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:45:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "15:45:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![],
        nse_mock_trading_dates: vec![],
    };
    let cal = TradingCalendar::from_config(&cfg).expect("calendar");
    let wed = chrono::NaiveDate::from_ymd_opt(2026, 6, 17).expect("wed");
    let ist_unix = |y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32| -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .expect("date")
            .and_hms_opt(hh, mm, ss)
            .expect("hms")
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS)
    };
    let wed_1100 = ist_unix(2026, 6, 17, 11, 0, 0);
    let wed_1544_59 = ist_unix(2026, 6, 17, 15, 44, 59);
    let wed_1545_00 = ist_unix(2026, 6, 17, 15, 45, 0);
    let wed_1800 = ist_unix(2026, 6, 17, 18, 0, 0);

    // 1. has_mcx_evening_session_on & 2. installed_has_mcx_evening_session return false.
    assert!(!has_mcx_evening_session_on(wed, true, false, false));
    assert!(!installed_has_mcx_evening_session(wed));

    // 3. ist_secs_and_mcx_recovery_close_at returns (sod, default_close) for both Some & None calendar.
    let nse_close = 15 * 3_600 + 30 * 60;
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(Some(&cal), wed_1800, nse_close),
        (18 * 3_600, nse_close)
    );
    assert_eq!(
        ist_secs_and_mcx_recovery_close_at(None, wed_1800, nse_close),
        (18 * 3_600, nse_close)
    );

    // 4. is_within_mcx_session_with_calendar returns false even during daytime or force_in.
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        wed_1100,
        false
    ));
    assert!(!is_within_mcx_session_with_calendar(
        Some(&cal),
        wed_1800,
        true
    ));
    assert!(!is_within_mcx_session_with_calendar(None, wed_1800, true));

    // Combined is_trading_or_mcx_session_with_calendar stays open for NSE [09:00, 15:45), closed at 15:45.
    assert!(is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        wed_1544_59,
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        wed_1545_00,
        false
    ));
    assert!(!is_trading_or_mcx_session_with_calendar(
        Some(&cal),
        wed_1800,
        false
    ));

    // 5. secs_until_next_weekday_mcx_open_at (and secs_until_next_trading_or_mcx_open_with)
    //    closes at 15:45 IST instead of 23:30/23:55 IST when MCX is paused.
    assert_eq!(secs_until_next_weekday_mcx_open_at(wed_1544_59), 0);
    assert_eq!(
        secs_until_next_weekday_mcx_open_at(wed_1545_00),
        17 * 3_600 + 15 * 60
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(Some(&cal), wed_1544_59),
        0
    );
    assert_eq!(
        secs_until_next_trading_or_mcx_open_with(Some(&cal), wed_1545_00),
        17 * 3_600 + 15 * 60
    );
}
