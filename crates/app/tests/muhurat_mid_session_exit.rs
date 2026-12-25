//! Audit finding 3 (2026-11-14): an exit during a Muhurat evening session
//! withholds the open candle buckets instead of force-sealing them.
//!
//! `is_mid_session_exit` knew only the regular 09:00 to 15:40 IST window, so
//! a deploy or restart at 18:45 IST on a Muhurat date force-sealed every open
//! bucket and wrote bars missing the rest of the session as complete ones.
//! Both lane exits now ask `mid_session_exit::is_mid_session_exit_now`, which
//! adds the Muhurat session of that IST date from the installed trading
//! calendar (`[[trading.muhurat_trading_dates]]`).
//!
//! Its own binary because the calendar `OnceLock` is process-wide. This
//! process never sets the Muhurat process flag (it reads `false`), so every
//! Muhurat answer below comes from the calendar's per-date entry.
//!
//! The 18:00 to 19:00 session on 2026-11-08 is synthetic (the shipped 2026
//! session is 14:05 to 15:40, inside the regular window).

use std::sync::Arc;

use tickvault_app::dhan_feed_stack::close_seal::ClosePlan;
use tickvault_app::dhan_feed_stack::mid_session_exit::{
    is_mid_session_exit_at, muhurat_exit_window,
};
use tickvault_common::config::{MuhuratTradingEntry, TradingConfig};
use tickvault_common::trading_calendar::TradingCalendar;

fn entry(date: &str, start: &str, end: &str) -> MuhuratTradingEntry {
    MuhuratTradingEntry {
        date: date.to_string(),
        name: "Diwali".to_string(),
        session_start_ist: start.to_string(),
        session_end_ist: end.to_string(),
    }
}

/// Installs a calendar with an 18:00-19:00 Muhurat session on 2026-11-08 and
/// a Muhurat date with no published times on 2025-10-21, and a
/// daytime 14:05-15:40 session (the shipped 2026 shape) on 2026-11-10, an
/// 18:15-19:45 session on 2026-11-15 and a 14:30-16:00 session on 2026-11-22
/// (audit round 4: both outrun the fold, one starts after it), and an
/// 18:00-19:00 session on the trading day 2026-11-11 (plan item PR23), and
/// the shipped 14:05-15:40 shape on Sunday 2026-11-29 (PR23 review).
/// Idempotent.
fn install_calendar() {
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
            entry("2026-11-10", "14:05", "15:40"),
            entry("2026-11-15", "18:15", "19:45"),
            entry("2026-11-22", "14:30", "16:00"),
            entry("2026-11-11", "18:00", "19:00"),
            entry("2026-11-29", "14:05", "15:40"),
            // A short day on a Saturday (scope lock 2026-12-25, row 15).
            entry("2026-12-05", "13:45", "14:45"),
        ],
        nse_mock_trading_dates: vec![],
    };
    let calendar = TradingCalendar::from_config(&cfg).expect("calendar");
    let _first =
        tickvault_common::market_hours::set_market_calendar_for_session(Arc::new(calendar));
}

/// IST epoch seconds of `y-mo-d h:m:s` IST.
fn ist(y: i32, mo: u32, d: u32, h: u32, m: u32, s: u32) -> i64 {
    chrono::NaiveDate::from_ymd_opt(y, mo, d)
        .and_then(|day| day.and_hms_opt(h, m, s))
        .map(|t| t.and_utc().timestamp())
        .expect("valid time")
}

#[test]
fn test_regression_is_mid_session_exit_at_1845_on_a_muhurat_date_withholds() {
    install_calendar();
    assert!(
        is_mid_session_exit_at(ist(2026, 11, 8, 18, 45, 0)),
        "18:45 on the Muhurat date is inside its session: withhold, never force-seal"
    );
    assert!(
        !is_mid_session_exit_at(ist(2026, 11, 9, 18, 45, 0)),
        "18:45 on an ordinary date is after the session: force-seal"
    );
    assert_eq!(
        muhurat_exit_window(ist(2026, 11, 8, 18, 45, 0)),
        Some((18 * 3_600, 19 * 3_600))
    );
    assert_eq!(muhurat_exit_window(ist(2026, 11, 9, 18, 45, 0)), None);
}

/// Wave-32 F-3: configured Muhurat session times align 1:1 with
/// `MultiTfAggregator`, `ClosePlan`, and `brutex_export_boot`: an 18:00-19:00
/// session withholds across `[18:00, 19:00)` and force-seals from `19:00:00`.
#[test]
fn test_muhurat_exit_window_ends_where_the_fold_stops_admitting() {
    install_calendar();
    assert!(!is_mid_session_exit_at(ist(2026, 11, 8, 17, 59, 59)));
    assert!(is_mid_session_exit_at(ist(2026, 11, 8, 18, 0, 0)));
    assert!(is_mid_session_exit_at(ist(2026, 11, 8, 18, 59, 59)));
    assert!(
        !is_mid_session_exit_at(ist(2026, 11, 8, 19, 0, 0)),
        "from the configured 19:00 end an exit force-seals"
    );
    assert!(!is_mid_session_exit_at(ist(2026, 11, 8, 19, 2, 0)));
    assert!(!is_mid_session_exit_at(ist(2026, 11, 8, 19, 30, 0)));
}

/// A Muhurat session inside the regular day is not widened to the evening:
/// the regular window already covers its tail.
#[test]
fn test_a_daytime_muhurat_session_is_not_widened_to_the_evening() {
    install_calendar();
    assert!(is_mid_session_exit_at(ist(2026, 11, 10, 15, 44, 59)));
    assert!(!is_mid_session_exit_at(ist(2026, 11, 10, 15, 45, 0)));
    assert!(!is_mid_session_exit_at(ist(2026, 11, 10, 18, 45, 0)));
    assert!(!is_mid_session_exit_at(ist(2026, 11, 10, 19, 15, 0)));
}

#[test]
fn test_a_muhurat_date_without_published_times_uses_the_writers_evening_window() {
    install_calendar();
    assert!(is_mid_session_exit_at(ist(2025, 10, 21, 18, 45, 0)));
    assert!(is_mid_session_exit_at(ist(2025, 10, 21, 19, 29, 59)));
    assert!(!is_mid_session_exit_at(ist(2025, 10, 21, 19, 30, 0)));
    assert!(!is_mid_session_exit_at(ist(2025, 10, 22, 18, 45, 0)));
}

#[test]
fn test_the_regular_window_is_unchanged_on_every_kind_of_date() {
    install_calendar();
    for (y, mo, d) in [(2026, 11, 8), (2026, 11, 9), (2025, 10, 21), (2026, 11, 14)] {
        assert!(!is_mid_session_exit_at(ist(y, mo, d, 8, 59, 59)));
        assert!(is_mid_session_exit_at(ist(y, mo, d, 9, 0, 0)));
        assert!(is_mid_session_exit_at(ist(y, mo, d, 12, 0, 0)));
        assert!(is_mid_session_exit_at(ist(y, mo, d, 15, 44, 59)));
        assert!(
            !is_mid_session_exit_at(ist(y, mo, d, 15, 45, 0)),
            "15:45 is after the regular session"
        );
        assert!(!is_mid_session_exit_at(ist(y, mo, d, 16, 30, 0)));
    }
}

/// Wave-32 F-3: an 18:15 to 19:45 configured Muhurat session aligns 1:1 with
/// `MultiTfAggregator`: force-seals before 18:15, withholds through 19:44:59
/// (including 19:35, never truncating live candles at 19:30), and force-seals
/// at 19:45:00.
#[test]
fn test_regression_a_muhurat_session_past_the_fold_is_cut_to_the_fold() {
    install_calendar();
    assert_eq!(
        muhurat_exit_window(ist(2026, 11, 15, 18, 45, 0)),
        Some((18 * 3_600 + 15 * 60, 19 * 3_600 + 45 * 60))
    );
    assert!(!is_mid_session_exit_at(ist(2026, 11, 15, 17, 59, 59)));
    assert!(!is_mid_session_exit_at(ist(2026, 11, 15, 18, 10, 0)));
    assert!(is_mid_session_exit_at(ist(2026, 11, 15, 18, 15, 0)));
    assert!(is_mid_session_exit_at(ist(2026, 11, 15, 19, 29, 59)));
    assert!(
        is_mid_session_exit_at(ist(2026, 11, 15, 19, 35, 0)),
        "19:35 inside configured 18:15-19:45 session: withhold"
    );
    assert!(!is_mid_session_exit_at(ist(2026, 11, 15, 19, 45, 0)));
}

/// Wave-32 F-3: a configured 14:30 to 16:00 Muhurat session extends past the
/// 15:45 regular persist close, so `[14:30, 16:00)` is preserved: exits from
/// 15:45 to 15:59:59 withhold, and 16:00:00 force-seals.
#[test]
fn test_regression_a_daytime_muhurat_session_past_1540_force_seals_after_1540() {
    install_calendar();
    assert_eq!(
        muhurat_exit_window(ist(2026, 11, 22, 15, 45, 0)),
        Some((14 * 3_600 + 30 * 60, 16 * 3_600))
    );
    assert!(is_mid_session_exit_at(ist(2026, 11, 22, 15, 44, 59)));
    assert!(is_mid_session_exit_at(ist(2026, 11, 22, 15, 45, 0)));
    assert!(is_mid_session_exit_at(ist(2026, 11, 22, 15, 59, 59)));
    assert!(!is_mid_session_exit_at(ist(2026, 11, 22, 16, 0, 0)));
}

/// IST day number (IST epoch seconds / 86,400) of `y-mo-d`.
fn ist_day(y: i32, mo: u32, d: u32) -> i64 {
    ist(y, mo, d, 0, 0, 0).div_euclid(86_400)
}

/// `ist` as the fold's `u32` seconds.
fn secs(y: i32, mo: u32, d: u32, h: u32, m: u32, s: u32) -> u32 {
    u32::try_from(ist(y, mo, d, h, m, s)).expect("fits u32")
}

/// Scope lock 2026-12-25, row 15: a special day that ends at 14:45 seals its
/// last bars at 14:49:05 and an exit after 14:45 writes them, where both waited
/// for 15:45 before. The Monday after it is an ordinary day.
#[test]
fn test_regression_a_short_special_day_closes_at_its_own_end() {
    install_calendar();
    let (plan, missing) = ClosePlan::for_installed_calendar(ist_day(2026, 12, 5));
    assert!(!missing);
    assert_eq!(
        plan.sessions(),
        &[(secs(2026, 12, 5, 13, 45, 0), secs(2026, 12, 5, 14, 45, 0))]
    );
    let watermark = secs(2026, 12, 5, 14, 44, 50);
    assert_eq!(plan.cutoff(secs(2026, 12, 5, 14, 49, 4), watermark), 0);
    assert_eq!(
        plan.cutoff(secs(2026, 12, 5, 14, 49, 5), watermark),
        secs(2026, 12, 5, 15, 45, 0)
    );
    assert!(is_mid_session_exit_at(ist(2026, 12, 5, 14, 44, 59)));
    assert!(!is_mid_session_exit_at(ist(2026, 12, 5, 14, 45, 0)));
    assert!(!is_mid_session_exit_at(ist(2026, 12, 5, 15, 30, 0)));

    let (monday, _) = ClosePlan::for_installed_calendar(ist_day(2026, 12, 7));
    assert_eq!(
        monday.sessions(),
        &[(secs(2026, 12, 7, 9, 0, 0), secs(2026, 12, 7, 15, 45, 0))]
    );
    assert!(is_mid_session_exit_at(ist(2026, 12, 7, 15, 30, 0)));
}

/// Plan item PR23 with the B1 review note: an exit between 15:45 and 15:49
/// on a trading day force-seals (it is after the session), and the close
/// seal has not started yet (it starts at 15:49:05), so the exit seal still
/// writes the day's last bars.
#[test]
fn exit_at_1542_still_force_seals() {
    install_calendar();
    assert!(
        !is_mid_session_exit_at(ist(2026, 11, 11, 15, 47, 0)),
        "15:47 is after the regular session: force-seal, never withhold"
    );
    let (plan, missing) = ClosePlan::for_installed_calendar(ist_day(2026, 11, 11));
    assert!(!missing, "the calendar is installed");
    let watermark = secs(2026, 11, 11, 15, 39, 50);
    assert_eq!(
        plan.cutoff(secs(2026, 11, 11, 15, 47, 0), watermark),
        0,
        "the close seal waits for 15:49:05"
    );
    assert_eq!(
        plan.cutoff(secs(2026, 11, 11, 15, 49, 5), watermark),
        secs(2026, 11, 11, 16, 45, 0)
    );
}

/// Plan item PR23 + Wave-32 F-3: on a trading day with a configured 18:00-19:00
/// Muhurat evening, the 15:49 close seal never reaches an evening bucket; the
/// evening's own term starts at the configured 19:00 end plus the 245s delay
/// (19:04:05 -> cutoff 20:00:00). A weekend Muhurat date keeps the regular
/// term too (the fold admits 09:00-15:45 by time of day).
#[test]
fn muhurat_evening_bucket_not_sealed_at_1544() {
    install_calendar();
    let (plan, missing) = ClosePlan::for_installed_calendar(ist_day(2026, 11, 11));
    assert!(!missing);
    assert_eq!(plan.sessions().len(), 2, "regular and evening sessions");
    let cutoff = plan.cutoff(
        secs(2026, 11, 11, 15, 49, 5),
        secs(2026, 11, 11, 15, 39, 50),
    );
    let evening_open = secs(2026, 11, 11, 18, 0, 0);
    assert!(
        cutoff <= evening_open,
        "cutoff {cutoff} reaches the evening"
    );
    for tf in tickvault_trading::candles::TfIndex::ALL {
        let end = tf.bucket_end(tf.bucket_start(evening_open));
        assert!(end > cutoff, "{tf:?} evening bucket must stay open");
    }
    // During the evening, before configured end (19:00) + 245s delay: still regular term.
    assert_eq!(
        plan.cutoff(secs(2026, 11, 11, 19, 4, 4), secs(2026, 11, 11, 18, 59, 0)),
        cutoff
    );
    assert_eq!(
        plan.cutoff(secs(2026, 11, 11, 19, 4, 5), secs(2026, 11, 11, 18, 59, 0)),
        secs(2026, 11, 11, 20, 0, 0)
    );
    // A weekend Muhurat date with an evening session (Sunday 2026-11-08,
    // synthetic 18:00-19:00): the fold still admits 09:00-15:45 by time of
    // day, so the regular term is there too (PR23 review), and it never
    // reaches the evening.
    let (sunday, _) = ClosePlan::for_installed_calendar(ist_day(2026, 11, 8));
    assert_eq!(sunday.sessions().len(), 2);
    assert_eq!(
        sunday.cutoff(secs(2026, 11, 8, 15, 49, 5), secs(2026, 11, 8, 15, 39, 0)),
        secs(2026, 11, 8, 16, 45, 0)
    );
    assert_eq!(
        sunday.cutoff(secs(2026, 11, 8, 19, 4, 5), secs(2026, 11, 8, 18, 30, 0)),
        secs(2026, 11, 8, 20, 0, 0)
    );
}

/// PR23 review (2026-11-22) + Wave-32 F-3 + Wave-42 C2: a closed-day daytime
/// Muhurat ending before 15:45 (Sunday 2026-11-29, 14:05-15:40) is its own
/// session and seals 245 s after its own close at 15:44:05 (-> 16:40:00); a
/// daytime Muhurat extending past 15:45 (2026-11-22, 14:30-16:00) keeps its
/// configured window and seals at 16:04:05 without prematurely sealing
/// `[14:30, 16:00)` buckets.
#[test]
fn test_regression_weekend_daytime_muhurat_gets_the_close_seal() {
    install_calendar();
    let (plan, missing) = ClosePlan::for_installed_calendar(ist_day(2026, 11, 29));
    assert!(!missing);
    assert_eq!(
        plan.sessions(),
        &[(secs(2026, 11, 29, 14, 5, 0), secs(2026, 11, 29, 15, 40, 0))],
        "2026-11-29: closed-day 14:05-15:40 owns its own session"
    );
    let watermark = secs(2026, 11, 29, 15, 39, 50);
    assert_eq!(plan.cutoff(secs(2026, 11, 29, 15, 44, 4), watermark), 0);
    assert_eq!(
        plan.cutoff(secs(2026, 11, 29, 15, 44, 5), watermark),
        secs(2026, 11, 29, 16, 40, 0),
        "2026-11-29: the close seal runs 245 s after its own 15:40 close"
    );
    assert_eq!(
        plan.cutoff(secs(2026, 11, 29, 15, 50, 0), secs(2026, 11, 29, 14, 20, 0)),
        secs(2026, 11, 29, 16, 40, 0)
    );

    // Extended daytime Muhurat (14:30-16:00) overlaps [09:00, 15:45): merged
    // in place into one continuous [09:00, 16:00) session (no premature seal at
    // 15:49:05; closes cleanly at 16:04:05 -> 17:00:00).
    let (ext, missing) = ClosePlan::for_installed_calendar(ist_day(2026, 11, 22));
    assert!(!missing);
    assert_eq!(ext.sessions().len(), 1);
    assert_eq!(
        ext.sessions()[0],
        (secs(2026, 11, 22, 9, 0, 0), secs(2026, 11, 22, 16, 0, 0)),
        "overlapping [09:00, 15:45) + [14:30, 16:00) merge into [09:00, 16:00)"
    );
    assert_eq!(
        ext.cutoff(
            secs(2026, 11, 22, 15, 49, 5),
            secs(2026, 11, 22, 15, 39, 50)
        ),
        0,
        "merged [09:00, 16:00) session must not prematurely seal at 15:49:05"
    );
    assert_eq!(
        ext.cutoff(secs(2026, 11, 22, 16, 4, 4), secs(2026, 11, 22, 15, 55, 0)),
        0,
        "one second before 16:04:05 close-seal delay must stay open"
    );
    assert_eq!(
        ext.cutoff(secs(2026, 11, 22, 16, 4, 5), secs(2026, 11, 22, 15, 55, 0)),
        secs(2026, 11, 22, 17, 0, 0),
        "merged [09:00, 16:00) session close-seals cleanly at 16:04:05"
    );

    // A plain Saturday (a mock trading day folds trades the same way): the
    // term runs only once a trade of the day was folded.
    let (saturday, _) = ClosePlan::for_installed_calendar(ist_day(2026, 11, 14));
    assert_eq!(saturday.sessions().len(), 1);
    assert_eq!(
        saturday.cutoff(secs(2026, 11, 14, 15, 50, 0), secs(2026, 11, 13, 15, 39, 0)),
        0,
        "no trade today: nothing to seal"
    );
    assert_eq!(
        saturday.cutoff(secs(2026, 11, 14, 15, 50, 0), secs(2026, 11, 14, 10, 0, 0)),
        secs(2026, 11, 14, 16, 45, 0)
    );
}
