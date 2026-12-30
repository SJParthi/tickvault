//! How long a socket was quiet before it was declared down.
//!
//! A gap row starts when the socket is hung up. A line that still answers
//! pings but sends no prices is hung up only after a wait (60 s to 15
//! minutes), so the table under-stated the blind spell by that wait. This
//! works out the quiet seconds before the hang-up; they are stored beside
//! `down_secs`, never inside it.
//!
//! Honest limits: the last-message stamp is refreshed at most once a second,
//! so the figure can read one second high; a depth contract nobody trades is
//! quiet too, and that counts here.

use chrono::Datelike;
use tickvault_common::constants::{MARKET_CLOSE_IST_NANOS, MARKET_OPEN_IST_NANOS};

const NANOS_PER_SEC: i64 = 1_000_000_000;
const NANOS_PER_DAY: i64 = 86_400 * NANOS_PER_SEC;

/// Whole seconds inside `session` (IST nanos of day) from `last_sign` to
/// `down_at`, both IST epoch nanos. `last_sign` is the later of the last
/// message and the last connect; with neither the answer is unknown. A day
/// with no session has none of it to lose.
///
/// Cross-midnight Choice B rollover: when `last_sign` sits on an earlier IST
/// day than `down_at` and `down_at` lands before `07:30 IST`
/// (`ARCHIVE_WINDOW_END_SECS_IST`), the silence straddles the tail of
/// `down_at`'s previous trading day (e.g., winter MCX `23:50:00 Fri ->
/// 00:00:05 Sat`, where `session_of(down_at)` is `None` or weekend-capped),
/// so the overlap is evaluated against `session_of(prev_day)` instead of
/// erasing silence to `0`. Pure, O(1).
pub(super) fn quiet_secs(
    last_sign: Option<i64>,
    down_at: i64,
    session: Option<(i64, i64)>,
) -> Option<i64> {
    let last_sign = last_sign?;
    let down_sod = down_at.rem_euclid(NANOS_PER_DAY);
    let down_day_start = down_at.saturating_sub(down_sod);
    let last_day_start = last_sign.saturating_sub(last_sign.rem_euclid(NANOS_PER_DAY));
    let rollover_cutoff_nanos = i64::from(crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST)
        .saturating_mul(NANOS_PER_SEC);
    let (day_start, (open, close)) =
        if last_day_start < down_day_start && down_sod < rollover_cutoff_nanos {
            let prev_day_start = down_day_start.saturating_sub(NANOS_PER_DAY);
            let Some(prev_session) = session_of(prev_day_start) else {
                return Some(0);
            };
            (prev_day_start, prev_session)
        } else {
            let Some(cur_session) = session else {
                return Some(0);
            };
            (down_day_start, cur_session)
        };
    let from = last_sign.max(day_start.saturating_add(open));
    let to = down_at.min(day_start.saturating_add(close));
    Some((to.saturating_sub(from) / NANOS_PER_SEC).max(0))
}

/// Regular trading-day session bounds in IST nanos of day:
/// - Weekdays (Mon–Fri): `[MARKET_OPEN_IST_NANOS,
///   mcx_persist_end_secs_of_day_ist(date) * 1e9)`, covering both NSE daytime
///   and Choice B MCX evening (`23:34 IST` summer / `23:59 IST` winter) so
///   evening MCX outages record real `silent_secs`.
/// - Weekends (Sat–Sun, e.g., Union Budget Saturday `SpecialDayKind::FullDay`
///   when US COMEX/NYMEX is closed): `[MARKET_OPEN_IST_NANOS,
///   MARKET_CLOSE_IST_NANOS)` (`09:15..15:45 IST`).
/// Pure, O(1).
fn regular_session_nanos(date: chrono::NaiveDate) -> (i64, i64) {
    if !tickvault_common::market_hours::mcx_subscription_enabled()
        || matches!(date.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun)
    {
        return (MARKET_OPEN_IST_NANOS, MARKET_CLOSE_IST_NANOS);
    }
    let close = i64::from(tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(date))
        .saturating_mul(NANOS_PER_SEC);
    (MARKET_OPEN_IST_NANOS, close)
}

/// The session of the IST day holding `ist_nanos`, by the installed calendar;
/// the Choice B regular hours (`[09:15, mcx_persist_end(date))` on weekdays,
/// `[09:15, 15:45)` on weekends) when none is installed. O(1).
pub(super) fn session_of(ist_nanos: i64) -> Option<(i64, i64)> {
    use tickvault_common::market_hours::{
        installed_calendar_session_day, installed_muhurat_session_secs,
    };
    let date =
        chrono::DateTime::from_timestamp(ist_nanos.div_euclid(NANOS_PER_SEC), 0)?.date_naive();
    let regular = Some(regular_session_nanos(date));
    match installed_calendar_session_day(date) {
        None => regular,
        Some(day) if day.trading => regular,
        Some(_) => installed_muhurat_session_secs(date).map(|(open, close)| {
            (
                i64::from(open).saturating_mul(NANOS_PER_SEC),
                i64::from(close).saturating_mul(NANOS_PER_SEC),
            )
        }),
    }
}

/// When the connection last received a message, IST epoch nanos. One relaxed
/// load.
pub(super) fn last_message_ist_nanos(connection_index: u8) -> Option<i64> {
    tickvault_core::websocket::pool_supervisor::last_frame_wall_ms(connection_index).map(|ms| {
        ms.saturating_mul(1_000_000)
            .saturating_add(tickvault_common::constants::IST_UTC_OFFSET_NANOS)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 20_777 * NANOS_PER_DAY;
    const REGULAR: Option<(i64, i64)> = Some((MARKET_OPEN_IST_NANOS, MARKET_CLOSE_IST_NANOS));

    fn at(secs_of_day: i64) -> i64 {
        DAY + secs_of_day * NANOS_PER_SEC
    }

    fn ist_at(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .and_then(|date| date.and_hms_opt(h, min, s))
            .expect("valid IST datetime")
            .and_utc()
            .timestamp()
            .saturating_mul(NANOS_PER_SEC)
    }

    #[test]
    fn test_quiet_secs_counts_only_seconds_inside_the_session() {
        // Last price 10:00:00, hung up 10:05:00.
        assert_eq!(quiet_secs(Some(at(36_000)), at(36_300), REGULAR), Some(300));
        // Quiet since yesterday, hung up 09:16:00: from the open only.
        assert_eq!(
            quiet_secs(Some(at(0) - NANOS_PER_DAY), at(33_360), REGULAR),
            Some(60)
        );
        // Hung up at 16:00 after a last price at 15:44: to the close only.
        assert_eq!(quiet_secs(Some(at(56_640)), at(57_600), REGULAR), Some(60));
        // Before the open, on a holiday, or with a stamp just after the close.
        assert_eq!(quiet_secs(Some(at(30_000)), at(32_000), REGULAR), Some(0));
        assert_eq!(quiet_secs(Some(at(36_000)), at(36_300), None), Some(0));
        assert_eq!(quiet_secs(Some(at(36_001)), at(36_000), REGULAR), Some(0));
        // Never connected and never delivered: unknown, not 0.
        assert_eq!(quiet_secs(None, at(36_300), REGULAR), None);
    }

    #[test]
    fn test_session_of_widens_evening_mcx_silent_secs_summer_and_winter() {
        // Summer weekday (2026-07-15): MCX persist end is 23:34 IST (84_840 s).
        let summer_last = ist_at(2026, 7, 15, 22, 0, 0);
        let summer_down = ist_at(2026, 7, 15, 22, 5, 0);
        let summer_session = session_of(summer_down);
        assert_eq!(
            summer_session,
            Some((MARKET_OPEN_IST_NANOS, 84_840 * NANOS_PER_SEC))
        );
        assert_eq!(
            quiet_secs(Some(summer_last), summer_down, summer_session),
            Some(300),
            "evening MCX outage must record real silent_secs instead of clamping to 0"
        );
        // Summer outage straddling 23:34 clamps at 23:34 (not 15:45).
        assert_eq!(
            quiet_secs(
                Some(ist_at(2026, 7, 15, 23, 33, 0)),
                ist_at(2026, 7, 15, 23, 40, 0),
                summer_session
            ),
            Some(60)
        );

        // Winter weekday (2026-12-16): MCX persist end is 23:59 IST (86_340 s).
        let winter_last = ist_at(2026, 12, 16, 23, 45, 0);
        let winter_down = ist_at(2026, 12, 16, 23, 50, 0);
        let winter_session = session_of(winter_down);
        assert_eq!(
            winter_session,
            Some((MARKET_OPEN_IST_NANOS, 86_340 * NANOS_PER_SEC))
        );
        assert_eq!(
            quiet_secs(Some(winter_last), winter_down, winter_session),
            Some(300)
        );
    }

    #[test]
    fn test_session_of_and_last_message_ist_nanos_answer_without_a_calendar_or_a_socket() {
        // No calendar in this binary, or one another test installed: a
        // session is always a forward window inside the day.
        if let Some((open, close)) = session_of(at(36_000)) {
            assert!(0 <= open && open < close && close <= NANOS_PER_DAY);
        }
        assert_eq!(last_message_ist_nanos(u8::MAX), None, "no such slot");
    }

    #[test]
    fn test_regular_session_nanos_caps_weekends_at_1545_for_budget_saturday() {
        let budget_sat = chrono::NaiveDate::from_ymd_opt(2026, 1, 31).expect("sat");
        let budget_sun = chrono::NaiveDate::from_ymd_opt(2026, 2, 1).expect("sun");
        let regular_fri = chrono::NaiveDate::from_ymd_opt(2026, 1, 30).expect("fri");

        assert_eq!(
            regular_session_nanos(budget_sat),
            (MARKET_OPEN_IST_NANOS, MARKET_CLOSE_IST_NANOS),
            "Budget Saturday FullDay must close at 15:45 (no MCX evening)"
        );
        assert_eq!(
            regular_session_nanos(budget_sun),
            (MARKET_OPEN_IST_NANOS, MARKET_CLOSE_IST_NANOS),
            "Weekend FullDay Sunday must close at 15:45"
        );
        assert_eq!(
            regular_session_nanos(regular_fri),
            (MARKET_OPEN_IST_NANOS, 86_340 * NANOS_PER_SEC),
            "Regular winter Friday stays open through 23:59 MCX persist end"
        );

        let sat_session = Some(regular_session_nanos(budget_sat));
        // Daytime silence on Budget Saturday counts; evening silence after 15:45 is 0.
        assert_eq!(
            quiet_secs(
                Some(ist_at(2026, 1, 31, 15, 44, 0)),
                ist_at(2026, 1, 31, 15, 50, 0),
                sat_session
            ),
            Some(60)
        );
        assert_eq!(
            quiet_secs(
                Some(ist_at(2026, 1, 31, 18, 0, 0)),
                ist_at(2026, 1, 31, 18, 5, 0),
                sat_session
            ),
            Some(0),
            "evening silence on Budget Saturday must not count as market silence"
        );
    }

    #[test]
    fn test_quiet_secs_preserves_winter_cross_midnight_mcx_silence_including_fri_to_sat() {
        // RT-4 P2-1: Winter Friday 2026-12-18 23:50:00 -> Saturday 2026-12-19 00:00:05.
        // Friday MCX persists until 23:59:00, so 9 minutes (540s) of silence occurred!
        let fri_2350 = ist_at(2026, 12, 18, 23, 50, 0);
        let sat_0000_05 = ist_at(2026, 12, 19, 0, 0, 5);

        // 1. Installed calendar returns `None` for Saturday 00:00:05.
        assert_eq!(
            quiet_secs(Some(fri_2350), sat_0000_05, None),
            Some(540),
            "Fri 23:50 -> Sat 00:00:05 must preserve 9m = 540s even when session_of(Sat) is None"
        );
        // 2. Without a calendar, session_of(Sat 00:00:05) returns weekend-capped (09:15..15:45).
        assert_eq!(
            quiet_secs(Some(fri_2350), sat_0000_05, session_of(sat_0000_05)),
            Some(540),
            "Fri 23:50 -> Sat 00:00:05 must use Friday's 23:59 close, not Saturday's 15:45 cap"
        );

        // Winter Wed -> Thu cross-midnight (`2026-12-16 23:50:00 -> 2026-12-17 00:00:05`).
        let wed_2350 = ist_at(2026, 12, 16, 23, 50, 0);
        let thu_0000_05 = ist_at(2026, 12, 17, 0, 0, 5);
        assert_eq!(
            quiet_secs(Some(wed_2350), thu_0000_05, session_of(thu_0000_05)),
            Some(540)
        );

        // Winter Friday -> Budget Saturday (`2026-01-30 23:50:00 -> 2026-01-31 00:00:05`).
        assert_eq!(
            quiet_secs(
                Some(ist_at(2026, 1, 30, 23, 50, 0)),
                ist_at(2026, 1, 31, 0, 0, 5),
                Some((MARKET_OPEN_IST_NANOS, MARKET_CLOSE_IST_NANOS))
            ),
            Some(540)
        );

        // Silence starting AFTER Friday 23:59 close or strictly after midnight stays 0.
        assert_eq!(
            quiet_secs(Some(ist_at(2026, 12, 18, 23, 59, 10)), sat_0000_05, None),
            Some(0)
        );
        assert_eq!(
            quiet_secs(Some(ist_at(2026, 12, 19, 0, 0, 1)), sat_0000_05, None),
            Some(0)
        );

        // Budget Saturday evening -> Sunday 00:00:05 stays 0 (Saturday closed at 15:45).
        assert_eq!(
            quiet_secs(
                Some(ist_at(2026, 1, 31, 23, 50, 0)),
                ist_at(2026, 2, 1, 0, 0, 5),
                None
            ),
            Some(0)
        );

        // At or after 07:30 IST rollover cutoff on Saturday, rollover no longer applies.
        assert_eq!(
            quiet_secs(Some(fri_2350), ist_at(2026, 12, 19, 7, 30, 0), None),
            Some(0)
        );
    }
}
