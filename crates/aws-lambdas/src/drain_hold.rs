//! Drain hold — one SSM parameter that keeps the box running after the
//! close until the day's data is in the database (operator Quote 31,
//! 2026-10-21).
//!
//! The app writes `/tickvault/<env>/drain-hold` while evening work remains
//! (deferred depth buckets, waiting WAL segments, spill folders, QuestDB
//! apply lag) and refreshes it every few minutes:
//!
//! ```text
//! {"v":1,"state":"holding"|"released","until_unix":<i64>,"written_unix":<i64>,"left":"<text>"}
//! ```
//!
//! **Readers:** the start watchdog's `daily_stop` (16:30 IST), `stop_check`
//! (16:45 IST) and hourly `curfew_check`, and the hard-stop guard's
//! out-of-window stop. **Never** the budget stop: the guard's in-window
//! breach stop and the AWS-Budgets kill-switch do not read this parameter.
//!
//! **Bounds that keep a hold from costing money it should not:**
//! - a hold counts only while `until_unix` is in the future and at most
//!   [`MAX_HOLD_AHEAD_SECS`] ahead, so an app that stops refreshing it (a
//!   crash, a dead SSM write) lets it lapse within the hour;
//! - a hold is ignored from 07:30 IST to 16:25 IST (17:25 until 2026-10-22,
//!   plan item 64), so the 07:35 curfew
//!   check stops a box still held overnight and the 08:30 start boots it
//!   fresh; the hold can never keep the box past 07:30 IST the next morning.
//!
//! **Readers fail toward STOPPING** (an unreadable or malformed hold is no
//! hold): the cost-safe direction. The only cost of a lost hold is the old
//! behaviour, and the next boot replays what was left.

use serde::Deserialize;
use tracing::{info, warn};

/// Default parameter name (prod). Terraform injects `DRAIN_HOLD_PARAM` per
/// environment. It sits under `/tickvault/<env>/` on purpose: the app box
/// is the writer, and the box's role may write there.
pub const DEFAULT_DRAIN_HOLD_PARAM: &str = "/tickvault/prod/drain-hold";

/// The only record version this reader understands.
pub const DRAIN_HOLD_VERSION: i64 = 1;

/// A hold more than this far ahead of now is invalid (the app refreshes it
/// every few minutes, so a far expiry can only be a bug or a forgery).
pub const MAX_HOLD_AHEAD_SECS: i64 = 3600;

/// A record written within this long ago means the box was held tonight:
/// the stop that follows is the expected end of the drain and pages nobody.
/// Restored to 16h (Quote 73, 2026-12-30) so it spans the full `[16:25, 07:30)`
/// IST overnight drain window (15h05m) without expiring early before the
/// morning start window (was 8h under Quote 71's `[00:30, 07:30)` window).
pub const RECENT_HOLD_WINDOW_SECS: i64 = 16 * 3600;

/// Clock skew allowed on `written_unix` (the app's clock against the
/// Lambda's). A record stamped this far in the future still counts as
/// recent; one further ahead does not.
pub const WRITTEN_CLOCK_SKEW_SECS: i64 = 300;

/// IST seconds of day from which a hold is ignored (07:30 IST).
pub const HOLD_IGNORED_FROM_IST_SECS: i64 = 7 * 3600 + 30 * 60;

/// IST seconds of day at which a hold counts again (16:25 IST under Quote 73,
/// five minutes before the 16:30 daily stop; was 00:30 IST under Quote 71).
/// Derived from the start watchdog's stop trigger, never a literal.
pub const HOLD_IGNORED_UNTIL_IST_SECS: i64 = crate::start_watchdog::STOP_TRIGGER_IST_SECS_OF_DAY
    - crate::start_watchdog::DAILY_STOP_JITTER_LEAD_SECS;

/// IST seconds of day at which a hold counts on a configured Muhurat date
/// (`16:25 IST` = `59_100`, five minutes before the `16:30 IST` Muhurat
/// box-stop floor `MUHURAT_BOX_STOP_NOT_BEFORE_IST_MINUTES`; Wave 47 RT4-#3).
#[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)] // APPROVED: constant 990 * 60 - 300 = 59_100
pub const MUHURAT_HOLD_EARLIEST_IST_SECS: u32 =
    (crate::muhurat_window::MUHURAT_BOX_STOP_NOT_BEFORE_IST_MINUTES as u32) * 60 - 300;

const _: () = assert!(MUHURAT_HOLD_EARLIEST_IST_SECS == 16 * 3_600 + 25 * 60);

const SECS_PER_DAY: i64 = 86_400;

/// What a stop path should do about the drain hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainHold {
    /// A fresh, valid hold: do not stop the box.
    Active { until_unix: i64 },
    /// No hold now, but the box was held tonight (released, expired, or
    /// ignored after 07:30 IST). A SUCCESSFUL stop of the box that was held
    /// goes without a page; see [`DrainHold::silences_stop_of`].
    RecentlyHeld { written_unix: i64 },
    /// No usable record: behave exactly as before the drain hold existed.
    None,
}

impl DrainHold {
    /// `true` when a stop of a box launched at `launch_unix` may go without
    /// a page: the hold ended tonight AND the box was already running when
    /// the record was written (`launch < written_unix`). A box started after
    /// the record is a different session, and an unknown launch time proves
    /// nothing, so both keep the existing behaviour. The caller must still
    /// page a stop that FAILED.
    pub fn silences_stop_of(&self, launch_unix: Option<i64>) -> bool {
        match (self, launch_unix) {
            (DrainHold::RecentlyHeld { written_unix }, Some(launch)) => launch < *written_unix,
            _ => false,
        }
    }
}

/// The parameter's JSON. `left` is informational and optional; unknown
/// fields are ignored so the writer can add more without breaking readers.
#[derive(Debug, Deserialize)]
struct DrainHoldRecord {
    v: i64,
    state: String,
    until_unix: i64,
    written_unix: i64,
    #[serde(default)]
    left: String,
}

/// IST (fixed UTC+5:30) seconds of day for a unix instant.
fn ist_seconds_of_day(now_unix: i64) -> i64 {
    (now_unix.rem_euclid(SECS_PER_DAY) + i64::from(crate::time::IST_OFFSET_SECS))
        .rem_euclid(SECS_PER_DAY)
}

/// `true` inside the regular-weekday ignored IST window
/// `[HOLD_IGNORED_FROM_IST_SECS, HOLD_IGNORED_UNTIL_IST_SECS)` — delegates to
/// [`hold_ignored_at_with_earliest`] so both same-day (`[07:30, 16:25)`) and
/// wrap-around (`[07:30, 00:30 D+1)`) windows stay exact.
#[cfg(test)]
fn hold_ignored_at(now_unix: i64) -> bool {
    hold_ignored_at_with_earliest(
        now_unix,
        u32::try_from(HOLD_IGNORED_UNTIL_IST_SECS).unwrap_or(MUHURAT_HOLD_EARLIEST_IST_SECS),
    )
}

/// `true` inside the ignored IST window `[HOLD_IGNORED_FROM_IST_SECS,
/// earliest_ist_secs)` — wrap-aware when the window crosses IST midnight
/// (Wave 47 RT4-#3):
/// - Same-day stop (`earliest_ist_secs = 59_100`, `16:25 IST`, Quote 73 regular
///   weekdays and Muhurat dates): ignores `[07:30, 16:25)` IST and honours
///   `[16:25, 07:30 D+1)` IST.
/// - Midnight-crossing stop (`earliest_ist_secs = 1_800`, `00:30 IST`): ignores
///   `[07:30, 00:30 D+1)` IST and honours `[00:30, 07:30)` IST.
#[must_use]
pub fn hold_ignored_at_with_earliest(now_unix: i64, earliest_ist_secs: u32) -> bool {
    let earliest = i64::from(earliest_ist_secs);
    let tod = ist_seconds_of_day(now_unix);
    if HOLD_IGNORED_FROM_IST_SECS <= earliest {
        (HOLD_IGNORED_FROM_IST_SECS..earliest).contains(&tod)
    } else {
        !(earliest..HOLD_IGNORED_FROM_IST_SECS).contains(&tod)
    }
}

/// Earliest honoured IST second of day for a drain hold at `now_utc` given
/// `MUHURAT_SESSIONS` (Wave 47 RT4-#3): returns
/// [`MUHURAT_HOLD_EARLIEST_IST_SECS`] (`16:25 IST`) on a configured Muhurat
/// date and through `07:30 IST` the following morning (so an overnight Muhurat
/// drain stays honoured across midnight), and
/// [`HOLD_IGNORED_UNTIL_IST_SECS`] (`16:25 IST` under Quote 73) on all other
/// days. Pure.
#[must_use]
pub fn earliest_ist_secs_for(
    now_utc: chrono::DateTime<chrono::Utc>,
    muhurat_sessions: &str,
) -> u32 {
    let on_muhurat = crate::muhurat_window::is_muhurat_date_raw(now_utc, muhurat_sessions)
        || (ist_seconds_of_day(now_utc.timestamp()) < HOLD_IGNORED_FROM_IST_SECS
            && now_utc
                .checked_sub_signed(chrono::Duration::days(1))
                .is_some_and(|prev| {
                    crate::muhurat_window::is_muhurat_date_raw(prev, muhurat_sessions)
                }));
    if on_muhurat {
        MUHURAT_HOLD_EARLIEST_IST_SECS
    } else {
        u32::try_from(HOLD_IGNORED_UNTIL_IST_SECS).unwrap_or(MUHURAT_HOLD_EARLIEST_IST_SECS)
    }
}

/// The verdict for one read of the parameter using `earliest_ist_secs` as the
/// opening edge of the honoured IST window (`59_100` = `16:25 IST` on regular
/// weekdays under Quote 73 and on configured Muhurat dates). Pure apart from
/// logging.
///
/// Wave 47 RT4-#4: returns [`DrainHold::RecentlyHeld`] ONLY when the hold
/// actually overlapped the honoured window — either `written_unix` itself fell
/// inside the honoured window, or a `"holding"` record's `until_unix` reached
/// past `written_unix` into the honoured window. An early daytime release
/// therefore never silences a broken `daily_stop`.
pub fn drain_hold_verdict_with_earliest(
    raw: Option<&str>,
    now_unix: i64,
    earliest_ist_secs: u32,
) -> DrainHold {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        info!("drain hold absent — no hold");
        return DrainHold::None;
    };
    let record: DrainHoldRecord = match serde_json::from_str(raw) {
        Ok(record) => record,
        Err(e) => {
            warn!(error = %e, "drain hold unparseable — treating as no hold");
            return DrainHold::None;
        }
    };
    if record.v != DRAIN_HOLD_VERSION {
        warn!(
            version = record.v,
            "drain hold has an unknown version — treating as no hold"
        );
        return DrainHold::None;
    }
    let state_known = matches!(record.state.as_str(), "holding" | "released");
    if !state_known {
        warn!(state = %record.state, "drain hold has an unknown state — treating as no hold");
        return DrainHold::None;
    }

    let ahead = record.until_unix.saturating_sub(now_unix);
    if record.state == "holding" && ahead > 0 {
        if ahead > MAX_HOLD_AHEAD_SECS {
            warn!(
                until_unix = record.until_unix,
                ahead_secs = ahead,
                "drain hold expires more than an hour ahead — invalid, not honoured"
            );
        } else if hold_ignored_at_with_earliest(now_unix, earliest_ist_secs) {
            info!(
                until_unix = record.until_unix,
                earliest_ist_secs, "drain hold ignored outside honoured IST window"
            );
        } else {
            info!(
                until_unix = record.until_unix,
                left = %record.left,
                "drain hold active"
            );
            return DrainHold::Active {
                until_unix: record.until_unix,
            };
        }
    }

    let age = now_unix.saturating_sub(record.written_unix);
    let overlapped_honoured_window =
        !hold_ignored_at_with_earliest(record.written_unix, earliest_ist_secs)
            || (record.state == "holding"
                && record.until_unix > record.written_unix
                && !hold_ignored_at_with_earliest(record.until_unix, earliest_ist_secs));
    if (-WRITTEN_CLOCK_SKEW_SECS..=RECENT_HOLD_WINDOW_SECS).contains(&age)
        && overlapped_honoured_window
    {
        info!(
            written_unix = record.written_unix,
            state = %record.state,
            "drain hold ended tonight"
        );
        return DrainHold::RecentlyHeld {
            written_unix: record.written_unix,
        };
    }
    info!(
        written_unix = record.written_unix,
        "drain hold is stale or outside honoured window — no hold"
    );
    DrainHold::None
}

/// The verdict for one read of the parameter on a regular weekday (`16:25` to
/// `07:30` IST under Quote 73). `raw` is the parameter value, `None` when it is
/// missing or could not be read. Pure apart from logging.
pub fn drain_hold_verdict(raw: Option<&str>, now_unix: i64) -> DrainHold {
    let earliest =
        u32::try_from(HOLD_IGNORED_UNTIL_IST_SECS).unwrap_or(MUHURAT_HOLD_EARLIEST_IST_SECS);
    drain_hold_verdict_with_earliest(raw, now_unix, earliest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, TimeZone};

    /// Unix seconds for an IST wall-clock time.
    fn ist_unix(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        FixedOffset::east_opt(crate::time::IST_OFFSET_SECS)
            .expect("ist offset")
            .with_ymd_and_hms(y, mo, d, h, mi, s)
            .single()
            .expect("valid IST time")
            .timestamp()
    }

    fn record(state: &str, until: i64, written: i64) -> String {
        format!(
            r#"{{"v":1,"state":"{state}","until_unix":{until},"written_unix":{written},"left":"3 buckets"}}"#
        )
    }

    fn is_recent(verdict: DrainHold) -> bool {
        matches!(verdict, DrainHold::RecentlyHeld { .. })
    }

    #[test]
    fn test_drain_hold_verdict_recently_held_carries_the_write_instant() {
        let now = evening();
        let raw = record("released", now - 60, now - 90);
        assert_eq!(
            drain_hold_verdict(Some(&raw), now),
            DrainHold::RecentlyHeld {
                written_unix: now - 90
            }
        );
    }

    #[test]
    fn test_silences_stop_of_only_a_box_running_before_the_write() {
        let held = DrainHold::RecentlyHeld {
            written_unix: 1_000,
        };
        assert!(held.silences_stop_of(Some(999)));
        assert!(!held.silences_stop_of(Some(1_000)), "launched at the write");
        assert!(!held.silences_stop_of(Some(1_001)), "a later session");
        assert!(
            !held.silences_stop_of(None),
            "unknown launch proves nothing"
        );
        assert!(!DrainHold::None.silences_stop_of(Some(0)));
        assert!(!DrainHold::Active { until_unix: 2_000 }.silences_stop_of(Some(0)));
    }

    /// Wednesday 2026-10-21 17:00 IST: inside the honoured drain window [16:25, 07:30 D+1).
    fn evening() -> i64 {
        ist_unix(2026, 10, 21, 17, 0, 0)
    }

    #[test]
    fn test_drain_hold_verdict_fresh_holding_record_in_the_evening_is_active() {
        let now = evening();
        let raw = record("holding", now + 600, now - 30);
        assert_eq!(
            drain_hold_verdict(Some(&raw), now),
            DrainHold::Active {
                until_unix: now + 600
            }
        );
    }

    #[test]
    fn until_equal_to_now_is_not_active_but_recently_held() {
        let now = evening();
        let raw = record("holding", now, now - 300);
        assert!(is_recent(drain_hold_verdict(Some(&raw), now)));
    }

    #[test]
    fn until_exactly_one_hour_ahead_is_active_one_second_more_is_not() {
        let now = evening();
        let raw = record("holding", now + 3600, now);
        assert_eq!(
            drain_hold_verdict(Some(&raw), now),
            DrainHold::Active {
                until_unix: now + 3600
            }
        );
        let raw = record("holding", now + 3601, now);
        assert!(is_recent(drain_hold_verdict(Some(&raw), now)));
    }

    #[test]
    fn the_ignored_window_boundaries_are_0730_and_1625_ist() {
        // 2026-12-30 (Quote 73, NSE-only sub-₹2,500/mo): the hold counts from
        // 16:25 IST, five minutes before the 16:30 daily stop, until 07:30 IST
        // D+1; ignored across [07:30, 16:25) IST.
        // Wave 47 RT4-#4: non-active holds return RecentlyHeld ONLY if the
        // hold overlapped `[16:25, 07:30 D+1)` IST, never otherwise.
        assert_eq!(HOLD_IGNORED_UNTIL_IST_SECS, 16 * 3600 + 25 * 60);
        let at = |h, m, s| ist_unix(2026, 10, 21, h, m, s);
        for (now, active, expect_recent, label) in [
            (at(0, 0, 0), true, false, "00:00 IST (overnight)"),
            (at(1, 30, 0), true, false, "01:30:00 IST"),
            (at(7, 29, 0), true, false, "07:29:00 IST"),
            (at(7, 29, 59), true, false, "07:29:59 IST"),
            (
                at(7, 30, 0),
                false,
                true,
                "07:30:00 IST (ceiling; written 07:29 overlapped)",
            ),
            (at(7, 31, 0), false, false, "07:31:00 IST (past ceiling)"),
            (at(8, 30, 0), false, false, "08:30:00 IST (morning start)"),
            (at(12, 0, 0), false, false, "12:00:00 IST"),
            (
                at(16, 14, 59),
                false,
                false,
                "16:14:59 IST (until 16:24:59)",
            ),
            (
                at(16, 24, 59),
                false,
                true,
                "16:24:59 IST (until 16:34:59 overlaps honoured window)",
            ),
            (
                at(16, 25, 0),
                true,
                false,
                "16:25:00 IST (jitter lead opens)",
            ),
            (at(16, 30, 0), true, false, "16:30:00 IST (daily_stop)"),
            (at(23, 55, 0), true, false, "23:55 IST (overnight drain)"),
        ] {
            let raw = record("holding", now + 600, now - 60);
            let verdict = drain_hold_verdict(Some(&raw), now);
            if active {
                assert_eq!(
                    verdict,
                    DrainHold::Active {
                        until_unix: now + 600
                    },
                    "{label}"
                );
            } else if expect_recent {
                assert!(is_recent(verdict), "{label}: got {verdict:?}");
            } else {
                assert_eq!(verdict, DrainHold::None, "{label}: got {verdict:?}");
            }
        }
    }

    #[test]
    fn a_released_record_is_recently_held_never_active() {
        let now = evening();
        let raw = record("released", now + 600, now - 60);
        assert!(is_recent(drain_hold_verdict(Some(&raw), now)));
    }

    #[test]
    fn recently_held_ends_sixteen_hours_after_the_write() {
        assert_eq!(RECENT_HOLD_WINDOW_SECS, 16 * 3600);
        // 08:45 IST -> 16h earlier is 16:45 IST yesterday (inside [16:25, 07:30 D+1)).
        let now = ist_unix(2026, 10, 21, 8, 45, 0);
        let raw = record("released", 0, now - RECENT_HOLD_WINDOW_SECS);
        assert!(is_recent(drain_hold_verdict(Some(&raw), now)));
        let raw = record("released", 0, now - RECENT_HOLD_WINDOW_SECS - 1);
        assert_eq!(drain_hold_verdict(Some(&raw), now), DrainHold::None);
    }

    #[test]
    fn a_write_stamped_in_the_future_counts_only_within_the_skew() {
        let now = evening();
        let raw = record("released", now - 100, now + WRITTEN_CLOCK_SKEW_SECS);
        assert!(is_recent(drain_hold_verdict(Some(&raw), now)));
        let raw = record("released", now - 100, now + WRITTEN_CLOCK_SKEW_SECS + 1);
        assert_eq!(drain_hold_verdict(Some(&raw), now), DrainHold::None);
    }

    #[test]
    fn an_unknown_version_is_no_hold() {
        let now = evening();
        let raw = format!(
            r#"{{"v":2,"state":"holding","until_unix":{},"written_unix":{now},"left":""}}"#,
            now + 600
        );
        assert_eq!(drain_hold_verdict(Some(&raw), now), DrainHold::None);
    }

    #[test]
    fn an_unknown_state_is_no_hold() {
        let now = evening();
        let raw = record("paused", now + 600, now);
        assert_eq!(drain_hold_verdict(Some(&raw), now), DrainHold::None);
    }

    #[test]
    fn missing_empty_and_malformed_values_are_no_hold() {
        let now = evening();
        for raw in [
            None,
            Some(""),
            Some("   "),
            Some("not json"),
            Some("{}"),
            Some(r#"{"v":1,"state":"holding"}"#),
            Some(r#"{"v":"1","state":"holding","until_unix":1,"written_unix":1}"#),
            Some("[1,2,3]"),
        ] {
            assert_eq!(drain_hold_verdict(raw, now), DrainHold::None, "{raw:?}");
        }
    }

    #[test]
    fn left_is_optional_and_unknown_fields_are_ignored() {
        let now = evening();
        let raw = format!(
            r#"{{"v":1,"state":"holding","until_unix":{},"written_unix":{now},"extra":true}}"#,
            now + 60
        );
        assert_eq!(
            drain_hold_verdict(Some(&raw), now),
            DrainHold::Active {
                until_unix: now + 60
            }
        );
    }

    #[test]
    fn extreme_instants_never_panic() {
        for now in [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX - 1, i64::MAX] {
            for (until, written) in [(i64::MIN, i64::MIN), (i64::MAX, i64::MAX), (0, 0)] {
                let raw = record("holding", until, written);
                let _ = drain_hold_verdict(Some(&raw), now);
            }
        }
    }

    /// Exhaustive sweep over every minute of one IST day, with holds of
    /// several lengths: the verdict is Active exactly when the hold is in
    /// (0, 3600] seconds ahead and the minute is outside the ignored window
    /// [07:30, 16:25) IST, and RecentlyHeld otherwise iff the hold overlapped
    /// `[16:25, 07:30 D+1)` IST.
    #[test]
    fn every_minute_of_a_day_obeys_the_bounds() {
        let midnight = ist_unix(2026, 10, 21, 0, 0, 0);
        for minute in 0..(24 * 60) {
            let now = midnight + minute * 60;
            let ignored = (7 * 60 + 30..16 * 60 + 25).contains(&minute);
            let honoured = !ignored;
            for ahead in [-60, 0, 1, 600, 3600, 3601, 7200] {
                let written = now - 120;
                let until = now + ahead;
                let raw = record("holding", until, written);
                let verdict = drain_hold_verdict(Some(&raw), now);
                let expect_active = honoured && (1..=MAX_HOLD_AHEAD_SECS).contains(&ahead);
                let expect_recent =
                    !hold_ignored_at(written) || (until > written && !hold_ignored_at(until));
                if expect_active {
                    assert_eq!(
                        verdict,
                        DrainHold::Active { until_unix: until },
                        "minute {minute} ahead {ahead}"
                    );
                } else if expect_recent {
                    assert_eq!(
                        verdict,
                        DrainHold::RecentlyHeld {
                            written_unix: written
                        },
                        "minute {minute} ahead {ahead}"
                    );
                } else {
                    assert_eq!(verdict, DrainHold::None, "minute {minute} ahead {ahead}");
                }
            }
        }
    }

    /// Wave 47 RT4-#3 + Quote 73: `hold_ignored_at_with_earliest` honours
    /// `[16:25, 07:30 D+1)` IST on both Quote 73 regular weekdays and Muhurat
    /// dates, while retaining wrap-around support for midnight-crossing
    /// earliest floors (e.g. `00:30 IST` = `1_800`).
    #[test]
    fn test_hold_ignored_at_with_earliest_honours_muhurat_and_regular_windows() {
        let at = |h, m, s| ist_unix(2026, 11, 8, h, m, s);
        let regular = u32::try_from(HOLD_IGNORED_UNTIL_IST_SECS).expect("fits u32");
        assert_eq!(regular, 59_100);
        assert_eq!(MUHURAT_HOLD_EARLIEST_IST_SECS, 59_100);

        // Same-day earliest (16:25 IST): ignored in [07:30, 16:25), honoured in [16:25, 07:30).
        for earliest in [MUHURAT_HOLD_EARLIEST_IST_SECS, regular] {
            assert!(hold_ignored_at_with_earliest(at(7, 30, 0), earliest));
            assert!(hold_ignored_at_with_earliest(at(14, 30, 0), earliest));
            assert!(hold_ignored_at_with_earliest(at(16, 24, 59), earliest));
            assert!(!hold_ignored_at_with_earliest(at(16, 25, 0), earliest));
            assert!(!hold_ignored_at_with_earliest(at(16, 45, 0), earliest));
            assert!(!hold_ignored_at_with_earliest(at(0, 15, 0), earliest));
            assert!(!hold_ignored_at_with_earliest(at(7, 29, 59), earliest));
        }

        // Midnight-wrapping earliest (00:30 IST = 1_800): ignored in [07:30, 00:30), honoured in [00:30, 07:30).
        let overnight_earliest = 1_800;
        assert!(hold_ignored_at_with_earliest(
            at(16, 45, 0),
            overnight_earliest
        ));
        assert!(hold_ignored_at_with_earliest(
            at(0, 29, 59),
            overnight_earliest
        ));
        assert!(!hold_ignored_at_with_earliest(
            at(0, 30, 0),
            overnight_earliest
        ));
        assert!(!hold_ignored_at_with_earliest(
            at(7, 29, 59),
            overnight_earliest
        ));
        assert!(hold_ignored_at_with_earliest(
            at(7, 30, 0),
            overnight_earliest
        ));
    }

    /// Wave 47 RT4-#3 & RT4-#4 + Quote 73: Muhurat evening holds at `16:45 IST`
    /// are Active under `MUHURAT_HOLD_EARLIEST_IST_SECS`, while an early
    /// `14:00 IST` released hold on a regular weekday returns `DrainHold::None`
    /// at `16:45 IST` so it NEVER silences a broken `16:30` `daily_stop`.
    #[test]
    fn test_drain_hold_verdict_with_earliest_supports_muhurat_and_blocks_early_release_silencing() {
        // 1. Muhurat day 2026-11-08 at 16:45 IST (5 min past 16:40 box_stop):
        let muhurat_now = ist_unix(2026, 11, 8, 16, 45, 0);
        let muhurat_hold = record("holding", muhurat_now + 600, muhurat_now - 60);
        assert_eq!(
            drain_hold_verdict_with_earliest(
                Some(&muhurat_hold),
                muhurat_now,
                MUHURAT_HOLD_EARLIEST_IST_SECS,
            ),
            DrainHold::Active {
                until_unix: muhurat_now + 600
            }
        );

        // 2. Regular weekday: early 14:00 IST release MUST NOT return RecentlyHeld
        //    at 16:45 IST (even though 2h45m < 16h RECENT_HOLD_WINDOW_SECS)!
        let release_1400 = ist_unix(2026, 10, 21, 14, 0, 0);
        let stop_check_1645 = ist_unix(2026, 10, 21, 16, 45, 0);
        let early_release = record("released", 0, release_1400);
        let regular = u32::try_from(HOLD_IGNORED_UNTIL_IST_SECS).expect("fits u32");
        assert_eq!(
            drain_hold_verdict_with_earliest(Some(&early_release), stop_check_1645, regular),
            DrainHold::None,
            "a 14:00 IST release never overlapped [16:25, 07:30) and must not silence 16:45 stop_check"
        );

        // 3. A hold written at 16:20 IST expiring at 16:40 IST DID overlap [16:25, 07:30),
        //    so at 16:45 IST (after expiry) it legitimately returns RecentlyHeld.
        let written_1620 = ist_unix(2026, 10, 21, 16, 20, 0);
        let until_1640 = ist_unix(2026, 10, 21, 16, 40, 0);
        let overlapping_hold = record("holding", until_1640, written_1620);
        assert_eq!(
            drain_hold_verdict_with_earliest(Some(&overlapping_hold), stop_check_1645, regular),
            DrainHold::RecentlyHeld {
                written_unix: written_1620
            }
        );

        // 4. A hold written at 16:00 IST expiring at 16:20 IST never reached 16:25 -> None.
        let written_1600 = ist_unix(2026, 10, 21, 16, 0, 0);
        let until_1620 = ist_unix(2026, 10, 21, 16, 20, 0);
        let non_overlapping_hold = record("holding", until_1620, written_1600);
        assert_eq!(
            drain_hold_verdict_with_earliest(Some(&non_overlapping_hold), stop_check_1645, regular),
            DrainHold::None
        );

        // 5. Midnight-wrapping earliest (00:30 IST = 1_800) still blocks an 18:30 IST
        //    release from silencing a 00:50 IST check.
        let release_1830 = ist_unix(2026, 10, 21, 18, 30, 0);
        let check_0050 = ist_unix(2026, 10, 22, 0, 50, 0);
        let early_1830 = record("released", 0, release_1830);
        assert_eq!(
            drain_hold_verdict_with_earliest(Some(&early_1830), check_0050, 1_800),
            DrainHold::None
        );
    }

    #[test]
    fn test_earliest_ist_secs_for_selects_muhurat_or_regular_window() {
        let muhurat_raw = "2026-11-08@14:05-15:40";
        let utc_at = |y, mo, d, h, mi| {
            chrono::Utc
                .with_ymd_and_hms(y, mo, d, h, mi, 0)
                .single()
                .expect("valid utc")
        };
        let regular = u32::try_from(HOLD_IGNORED_UNTIL_IST_SECS).expect("fits u32");

        // Sunday 2026-11-08 16:45 IST (11:15 UTC): Muhurat date -> 16:25 IST.
        assert_eq!(
            earliest_ist_secs_for(utc_at(2026, 11, 8, 11, 15), muhurat_raw),
            MUHURAT_HOLD_EARLIEST_IST_SECS
        );
        // Monday 2026-11-09 00:10 IST (2026-11-08 18:40 UTC): overnight Muhurat drain -> 16:25 IST.
        assert_eq!(
            earliest_ist_secs_for(utc_at(2026, 11, 8, 18, 40), muhurat_raw),
            MUHURAT_HOLD_EARLIEST_IST_SECS
        );
        // Monday 2026-11-09 07:30 IST (02:00 UTC): past ceiling -> regular 16:25 IST.
        assert_eq!(
            earliest_ist_secs_for(utc_at(2026, 11, 9, 2, 0), muhurat_raw),
            regular
        );
        // Monday 2026-11-09 16:45 IST (11:15 UTC): regular weekday -> 16:25 IST.
        assert_eq!(
            earliest_ist_secs_for(utc_at(2026, 11, 9, 11, 15), muhurat_raw),
            regular
        );
        // Empty schedule -> regular 16:25 IST.
        assert_eq!(
            earliest_ist_secs_for(utc_at(2026, 11, 8, 11, 15), ""),
            regular
        );
    }
}
