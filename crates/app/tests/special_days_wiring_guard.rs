//! Wiring of the special market days: the order rule is read before the paper
//! chain starts, the after-close look is started once, and every process that
//! judges a day builds its calendar with the `[special_sessions]` rows.
//!
//! These are source scans because the calls sit in boot code no test can run
//! alone. The behaviour is tested beside the code: `special_days_tests.rs`,
//! `live_fill/special_day_gate.rs` and `special_day_report.rs`.

fn src(rel: &str) -> String {
    let path = format!("{}/src/{rel}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).expect("source file is readable")
}

#[test]
fn test_install_rules_runs_at_boot_before_the_chain_starts() {
    let boot = src("live_fill/mod.rs");
    let install = boot
        .find("special_day_gate::install_rules(&config.special_sessions);")
        .expect("boot installs the rules");
    let start = boot.find("start_chain(\n").expect("boot starts the chain");
    assert!(install < start);
}

#[test]
fn test_spawn_special_day_report_is_called_once_at_boot() {
    let calls = src("tf_consistency_boot.rs")
        .matches("crate::special_day_report::spawn_special_day_report(")
        .count();
    assert_eq!(calls, 1);
}

/// The gate at the box's start and the app itself must agree on what a day is.
#[test]
fn test_from_app_config_builds_every_boot_calendar() {
    let main = src("main.rs");
    assert!(!main.contains("TradingCalendar::from_config("));
    assert_eq!(main.matches("TradingCalendar::from_app_config(").count(), 2);
    // Each file's own tests may still build a plain calendar.
    for rel in [
        "live_fill/replay/mod.rs",
        "trade_diary/mod.rs",
        "contract_facts_boot.rs",
        "raw_rebuild/mod.rs",
    ] {
        let code = src(rel);
        assert!(code.contains("TradingCalendar::from_app_config("), "{rel}");
        assert!(!code.contains("TradingCalendar::from_config("), "{rel}");
    }
}
