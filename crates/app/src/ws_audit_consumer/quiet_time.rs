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

use tickvault_common::constants::{MARKET_CLOSE_IST_NANOS, MARKET_OPEN_IST_NANOS};

const NANOS_PER_SEC: i64 = 1_000_000_000;
const NANOS_PER_DAY: i64 = 86_400 * NANOS_PER_SEC;

/// Whole seconds inside `session` (IST nanos of day) from `last_sign` to
/// `down_at`, both IST epoch nanos. `last_sign` is the later of the last
/// message and the last connect; with neither the answer is unknown. A day
/// with no session has none of it to lose. Pure, O(1).
pub(super) fn quiet_secs(
    last_sign: Option<i64>,
    down_at: i64,
    session: Option<(i64, i64)>,
) -> Option<i64> {
    let last_sign = last_sign?;
    let Some((open, close)) = session else {
        return Some(0);
    };
    let day_start = down_at.saturating_sub(down_at.rem_euclid(NANOS_PER_DAY));
    let from = last_sign.max(day_start.saturating_add(open));
    let to = down_at.min(day_start.saturating_add(close));
    Some((to.saturating_sub(from) / NANOS_PER_SEC).max(0))
}

/// The session of the IST day holding `ist_nanos`, by the installed calendar;
/// the regular hours when none is installed. O(1).
pub(super) fn session_of(ist_nanos: i64) -> Option<(i64, i64)> {
    use tickvault_common::market_hours::{
        installed_calendar_session_day, installed_muhurat_session_secs,
    };
    let regular = Some((MARKET_OPEN_IST_NANOS, MARKET_CLOSE_IST_NANOS));
    let date =
        chrono::DateTime::from_timestamp(ist_nanos.div_euclid(NANOS_PER_SEC), 0)?.date_naive();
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
    fn test_session_of_and_last_message_ist_nanos_answer_without_a_calendar_or_a_socket() {
        // No calendar in this binary, or one another test installed: a
        // session is always a forward window inside the day.
        if let Some((open, close)) = session_of(at(36_000)) {
            assert!(0 <= open && open < close && close <= NANOS_PER_DAY);
        }
        assert_eq!(last_message_ist_nanos(u8::MAX), None, "no such slot");
    }
}
