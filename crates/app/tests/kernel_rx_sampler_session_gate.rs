//! The slow-consumer sampler runs whenever the trading calendar says a session
//! is open (2026-12-24 audit). It asked a gate that knew only weekdays and
//! 09:00 to 15:45, so in a Muhurat evening or on a weekend trading day the
//! kernel queue was never read and the backlog line could not be logged.
//!
//! Its own binary because the calendar `OnceLock` is process-wide.

use std::sync::Arc;

use tickvault_app::kernel_rx_queue_sampler::sampling_due_at;
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::trading_calendar::TradingCalendar;

/// Unix seconds of `h:m` IST on `d` December 2026.
fn ist(d: u32, h: u32, m: u32) -> i64 {
    chrono::NaiveDate::from_ymd_opt(2026, 12, d)
        .and_then(|day| day.and_hms_opt(h, m, 0))
        .map(|t| t.and_utc().timestamp() - 19_800)
        .expect("valid time")
}

fn muhurat(date: &str, start: &str, end: &str) -> MuhuratTradingEntry {
    MuhuratTradingEntry {
        date: date.to_string(),
        name: "special session".to_string(),
        session_start_ist: start.to_string(),
        session_end_ist: end.to_string(),
    }
}

/// Synthetic days: Friday 25th a holiday, Sunday 27th a daytime session,
/// Tuesday 29th an ordinary day with an evening session too.
#[test]
fn test_regression_sampling_due_at_follows_the_trading_calendar() {
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-12-25".to_string(),
            name: "Christmas".to_string(),
        }],
        muhurat_trading_dates: vec![
            muhurat("2026-12-27", "14:05", "15:40"),
            muhurat("2026-12-29", "18:00", "19:00"),
        ],
        nse_mock_trading_dates: vec![],
    };
    let calendar = TradingCalendar::from_config(&cfg).expect("calendar");
    assert!(
        tickvault_common::market_hours::set_market_calendar_for_session(Arc::new(calendar)),
        "this binary installs the calendar once"
    );

    assert!(sampling_due_at(ist(29, 18, 30)), "a Muhurat evening");
    assert!(!sampling_due_at(ist(29, 17, 30)), "before that evening");
    assert!(!sampling_due_at(ist(29, 19, 30)), "after that evening");
    assert!(sampling_due_at(ist(27, 14, 30)), "a Sunday session");
    assert!(!sampling_due_at(ist(27, 10, 0)), "that Sunday morning");
    assert!(!sampling_due_at(ist(25, 11, 0)), "a weekday holiday");
    // An ordinary day is unchanged.
    assert!(sampling_due_at(ist(28, 11, 0)));
    assert!(!sampling_due_at(ist(28, 8, 0)));
    assert!(!sampling_due_at(ist(28, 16, 0)));
}

/// The loop itself asks that gate and no other.
#[test]
fn test_the_sampler_loop_asks_sampling_due_at() {
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/kernel_rx_queue_sampler.rs"),
    )
    .expect("the sampler's source is readable");
    let body = src
        .split_once("async fn run_kernel_rx_queue_sampler(")
        .expect("the sampler loop exists")
        .1;
    let body = body.split_once("\n}\n").map_or(body, |(b, _)| b);
    assert!(body.contains("if !sampling_due_at(chrono::Utc::now().timestamp())"));
    assert!(!body.contains("is_within_"), "a second, weekday-only gate");
}
