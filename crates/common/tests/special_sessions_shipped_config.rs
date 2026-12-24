//! The shipped `config/base.toml` must build the calendar every process boots
//! with, and the special-day order rule must ship off.

use tickvault_common::config::ApplicationConfig;
use tickvault_common::trading_calendar::TradingCalendar;

fn shipped() -> ApplicationConfig {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
    let text = std::fs::read_to_string(path).expect("base.toml is readable");
    toml::from_str(&text).expect("base.toml parses")
}

#[test]
fn test_from_app_config_builds_from_the_shipped_config() {
    let config = shipped();
    let calendar = TradingCalendar::from_app_config(&config).expect("the calendar builds");
    // Every listed special day keeps its box start: the dated row is there.
    for day in &config.special_sessions.days {
        let date = chrono::NaiveDate::parse_from_str(&day.date, "%Y-%m-%d").expect("date");
        assert!(
            calendar.dated_box_session_secs(date).is_some() || calendar.is_trading_day(date),
            "{date} would find the box off"
        );
    }
}

#[test]
fn the_special_day_order_rule_ships_off() {
    assert!(!shipped().special_sessions.order_rules_enabled);
}

/// A bad row must stop `validate`, not reach a running calendar.
#[test]
fn validate_refuses_a_bad_special_session_row() {
    let mut config = shipped();
    config
        .special_sessions
        .days
        .push(tickvault_common::special_days::SpecialDayEntry {
            date: "2026-01-31".to_owned(),
            kind: tickvault_common::special_days::SpecialDayKind::FullDay,
            circular: "NSE/TEST".to_owned(),
            break_start_ist: String::new(),
            break_end_ist: String::new(),
        });
    let err = config
        .validate()
        .expect_err("a day the box never starts for");
    assert!(
        format!("{err:#}").contains("muhurat_trading_dates"),
        "{err:#}"
    );
}
