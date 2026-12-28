//! Review fix 2026-11-21 (noise lock §2.24-a): the trade-time reversion guard
//! watches the PUBLISHED Muhurat session, not a fixed 18:00–19:30 window.
//!
//! Before the fix, a Muhurat session outside 09:00–15:40 and 18:00–19:30 (for
//! example 17:00–18:15) got no reversion page, so `reversion_pages` never rose
//! and the app never auto-held the day (daily-universe Quote 63) while wrongly
//! shifted rows were stored. This binary installs a calendar with such a
//! session and drives the production `LttController`.
//!
//! Its own binary because the calendar `OnceLock` is process-wide.

use std::sync::{Arc, Once};

use tickvault_common::config::{LttUtcAutocorrect, MuhuratTradingEntry, TradingConfig};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::hot_path_telemetry::is_in_session_at_installed;
use tickvault_storage::ltt_correction::{
    LttController, SEGMENT_IDX_I, SEGMENT_MCX_COMM, SEGMENT_NSE_EQ, in_guard_window_for_segment,
};

const IST_OFFSET_SECS: i64 = 19_800;
const NS_PER_SEC: i64 = 1_000_000_000;

static INSTALL_CAL: Once = Once::new();

/// The shipped `[trading]` section.
fn shipped_trading_config() -> TradingConfig {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
    let raw = std::fs::read_to_string(path).expect("config/base.toml");
    let table: toml::Table = raw.parse().expect("base.toml parses");
    table
        .get("trading")
        .expect("[trading]")
        .clone()
        .try_into()
        .expect("[trading] deserializes")
}

/// Installs the process-wide test calendar once for all tests in this binary.
fn install_test_calendar() {
    INSTALL_CAL.call_once(|| {
        let mut trading = shipped_trading_config();
        trading.muhurat_trading_dates.push(MuhuratTradingEntry {
            date: "2026-11-22".to_string(),
            name: "synthetic late session".to_string(),
            session_start_ist: "17:00".to_string(),
            session_end_ist: "18:15".to_string(),
        });
        let calendar = TradingCalendar::from_config(&trading).expect("calendar");
        let date = chrono::NaiveDate::from_ymd_opt(2026, 11, 22).expect("d");
        assert_eq!(
            calendar.muhurat_session_secs(date),
            Some((17 * 3_600, 18 * 3_600 + 15 * 60))
        );
        assert!(
            tickvault_common::market_hours::set_market_calendar_for_session(Arc::new(calendar))
        );
    });
}

/// UTC seconds of `y-m-d hh:mm:ss` IST.
fn utc_secs_ymd(y: i32, mo: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
    chrono::NaiveDate::from_ymd_opt(y, mo, d)
        .and_then(|date| date.and_hms_opt(hh, mm, ss))
        .map(|t| t.and_utc().timestamp())
        .expect("valid time")
        - IST_OFFSET_SECS
}

/// UTC seconds of `hh:mm` IST on 2026-11-22.
fn utc_secs_at(hh: u32, mm: u32) -> i64 {
    utc_secs_ymd(2026, 11, 22, hh, mm, 0)
}

/// `windows` vote windows of 20 frames, each with 5 distinct prints carrying
/// the OLD (IST-epoch) trade time, so every window reads `Normal`.
fn reverted_frames(ctl: &mut LttController, start_utc_secs: i64, windows: i64, seg: u8) {
    for s in 0..windows * 20 {
        let t = start_utc_secs + s;
        let receipt = t * 1_000_000_000;
        ctl.on_frame(receipt);
        let raw = u32::try_from(t + IST_OFFSET_SECS).expect("in u32");
        for i in 0..5u64 {
            ctl.observe(seg, i, raw, receipt);
        }
    }
}

/// Regression, 2026-11-21 review: a reversion at 17:10 IST inside a published
/// 17:00–18:15 Muhurat session pages and counts for the hold; 16:30 (before
/// the 15-minute lead) and 18:30 (past the 10-minute tail, though inside the
/// old fixed 18:00–19:30 window) do not.
///
/// Bite: restore the fixed `MUHURAT_PERSIST_*` range in `in_guard_window` and
/// the 17:10 assert fails (`reversion_pages` stays 0).
#[test]
fn test_regression_reversion_page_follows_the_published_muhurat_session() {
    install_test_calendar();

    let mut ctl = LttController::new(LttUtcAutocorrect::Act);
    reverted_frames(&mut ctl, utc_secs_at(16, 30), 3, SEGMENT_IDX_I);
    assert!(
        ctl.counts().normal_verdicts > 0,
        "the votes reached a verdict"
    );
    assert_eq!(ctl.counts().reversion_pages, 0, "16:30 is before 16:45");

    reverted_frames(&mut ctl, utc_secs_at(17, 10), 3, SEGMENT_IDX_I);
    assert_eq!(
        ctl.counts().reversion_pages,
        1,
        "17:10 is inside the session"
    );
    assert_eq!(ctl.counts().reversion_reports, 1);

    // The stock segment has its own once-a-day latch, so only the window
    // keeps 18:30 quiet.
    reverted_frames(&mut ctl, utc_secs_at(18, 30), 3, SEGMENT_NSE_EQ);
    assert_eq!(
        ctl.counts().reversion_pages,
        1,
        "18:30 is past 18:25 although inside the old fixed window"
    );
}

#[test]
fn test_wave48_in_guard_window_for_segment_installed_calendar_paths() {
    install_test_calendar();

    // Regular trading days (summer 2026-07-15, winter 2026-12-16) hit
    // `covered_calendar_session_day(date).map_or_else(..., |info| info.trading)`.
    assert!(in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_secs_ymd(2026, 7, 15, 20, 0, 0) * NS_PER_SEC
    ));
    assert!(in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_secs_ymd(2026, 7, 15, 23, 33, 59) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_secs_ymd(2026, 7, 15, 23, 34, 0) * NS_PER_SEC
    ));
    assert!(in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_secs_ymd(2026, 12, 16, 23, 58, 59) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_secs_ymd(2026, 12, 16, 23, 59, 0) * NS_PER_SEC
    ));

    // Saturday (2026-11-21) & NSE holiday (2026-11-24) at 18:30 IST exercise
    // `|info| info.trading == false` AND `|| installed_calendar_says_muhurat(date)`.
    assert!(!in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_secs_ymd(2026, 11, 21, 18, 30, 0) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_secs_ymd(2026, 11, 24, 18, 30, 0) * NS_PER_SEC
    ));

    // 00:05 IST on 2026-11-23 (day after 2026-11-22 Muhurat) exercises
    // `|| date.pred_opt().and_then(installed_muhurat_session_secs)`.
    assert!(!in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_secs_ymd(2026, 11, 23, 0, 5, 0) * NS_PER_SEC
    ));
    // 23:50 IST on 2026-11-21 (day before 2026-11-22 Muhurat) exercises
    // `|| date.succ_opt().and_then(installed_muhurat_session_secs)`.
    assert!(!in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_secs_ymd(2026, 11, 21, 23, 50, 0) * NS_PER_SEC
    ));

    // Own-session date (2026-11-22 17:00..18:15): inside -> true, evening outside -> false.
    assert!(in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_secs_ymd(2026, 11, 22, 17, 10, 0) * NS_PER_SEC
    ));
    assert!(!in_guard_window_for_segment(
        SEGMENT_MCX_COMM,
        utc_secs_ymd(2026, 11, 22, 20, 0, 0) * NS_PER_SEC
    ));
}

#[test]
fn test_wave48_is_in_session_at_installed_calendar_and_grace_paths() {
    install_test_calendar();

    // Own-session date (2026-11-22 Sunday 17:00..18:15): inside -> true,
    // outside at 20:00 IST hits `own_session_on_ist_day.is_some()` -> false.
    assert!(is_in_session_at_installed(utc_secs_ymd(
        2026, 11, 22, 17, 30, 0
    )));
    assert!(!is_in_session_at_installed(utc_secs_ymd(
        2026, 11, 22, 20, 0, 0
    )));

    // 4-minute MCX arrival grace tail after 23:30 (summer) / 23:55 (winter) hits
    // `covered_calendar_session_day(date).map_or_else(..., |day| day.trading)`.
    assert!(is_in_session_at_installed(utc_secs_ymd(
        2026, 7, 15, 23, 32, 0
    )));
    assert!(!is_in_session_at_installed(utc_secs_ymd(
        2026, 7, 15, 23, 34, 0
    )));
    assert!(is_in_session_at_installed(utc_secs_ymd(
        2026, 12, 16, 23, 57, 0
    )));
    assert!(!is_in_session_at_installed(utc_secs_ymd(
        2026, 12, 16, 23, 59, 0
    )));

    // NSE holiday (2026-11-24) and weekend (2026-11-21) return false via `day.trading == false`.
    assert!(!is_in_session_at_installed(utc_secs_ymd(
        2026, 11, 24, 12, 0, 0
    )));
    assert!(!is_in_session_at_installed(utc_secs_ymd(
        2026, 11, 21, 12, 0, 0
    )));
}
