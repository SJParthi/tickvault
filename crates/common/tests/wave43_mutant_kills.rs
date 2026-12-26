//! Wave 43 Lane 6 (`W43-6`) mutant-killing tests for `tickvault-common`.
//!
//! Targets live missed mutants from post-Wave-42 mutation run `51837892681`
//! (shards 0–2) across:
//! - `crates/common/src/expiry_days.rs`: `usual_weekday` (`<` vs `<=`),
//!   `sessions_left` (`MAX_SESSIONS_LEFT_SPAN_DAYS` boundary `>` vs `==`/`>=`),
//!   `trading_day_on_or_before` (`coverage_start_date` boundary `>` vs `==`/`>=`).
//! - `crates/common/src/market_halt.rs`: `HaltMachine::watch` post-close clear
//!   window guards (`&&` vs `||`), `try_clear_suspected` (`>` vs `<`),
//!   `HaltSwitch::snapshot` & `HaltSwitch::is_fresh` (`beat > 0` vs `>= 0`).
//! - `crates/common/src/owner_control.rs`: `OwnerControl::load` occupied-slot
//!   boundary (`occupied_slots() > MAX_STRATEGY_SLOTS` vs `==`/`>=`).
//! - `crates/common/src/sanitize.rs`: `redact_json_fields_matching` EOF
//!   boundary (`j < bytes.len()` vs `<=`), `redact_header_secret_fields`
//!   marker advance (`cred_start + marker_len` vs `*`).

use chrono::{Datelike, Days, NaiveDate, Weekday};

use tickvault_common::config::{NseHolidayEntry, TradingConfig};
use tickvault_common::expiry_days::{
    ListedExpiries, MIN_LEGS_FOR_A_REAL_EXPIRY, sessions_left, trading_day_on_or_before,
};
use tickvault_common::market_halt::{
    HaltDay, HaltInputs, HaltMachine, HaltRuleConfig, HaltRules, HaltSource, HaltState, HaltSwitch,
    IndexReading, MarketHaltConfig, SUSPECT_CLEAR_SECS,
};
use tickvault_common::owner_control::{MAX_STRATEGY_SLOTS, OwnerControl};
use tickvault_common::sanitize::redact_url_params;
use tickvault_common::trading_calendar::TradingCalendar;

fn calendar_with_holidays(holidays: Vec<NseHolidayEntry>) -> TradingCalendar {
    let cfg = TradingConfig {
        market_open_time: "09:15:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: holidays,
        muhurat_trading_dates: Vec::new(),
        nse_mock_trading_dates: Vec::new(),
    };
    TradingCalendar::from_config(&cfg).expect("valid synthetic TradingCalendar")
}

fn halt_rules_for_test() -> HaltRules {
    let cfg = MarketHaltConfig {
        enabled: true,
        guard_paper_orders: true,
        pause_silence_checks: true,
        warn_percent: 8,
        rules_source: "NSE-test-circular".to_owned(),
        rules_checked_on: "2026-12-26".to_owned(),
        rules: vec![
            HaltRuleConfig {
                move_percent: 10,
                from_ist: "09:15".to_owned(),
                until_ist: "13:00".to_owned(),
                halt_minutes: 45,
                auction_minutes: 15,
                rest_of_day: false,
                trading_goes_on: false,
            },
            HaltRuleConfig {
                move_percent: 10,
                from_ist: "13:00".to_owned(),
                until_ist: "14:30".to_owned(),
                halt_minutes: 15,
                auction_minutes: 15,
                rest_of_day: false,
                trading_goes_on: false,
            },
            HaltRuleConfig {
                move_percent: 10,
                from_ist: "14:30".to_owned(),
                until_ist: "15:30".to_owned(),
                halt_minutes: 0,
                auction_minutes: 0,
                rest_of_day: false,
                trading_goes_on: true,
            },
            HaltRuleConfig {
                move_percent: 15,
                from_ist: "09:15".to_owned(),
                until_ist: "13:00".to_owned(),
                halt_minutes: 105,
                auction_minutes: 15,
                rest_of_day: false,
                trading_goes_on: false,
            },
            HaltRuleConfig {
                move_percent: 15,
                from_ist: "13:00".to_owned(),
                until_ist: "14:00".to_owned(),
                halt_minutes: 45,
                auction_minutes: 15,
                rest_of_day: false,
                trading_goes_on: false,
            },
            HaltRuleConfig {
                move_percent: 15,
                from_ist: "14:00".to_owned(),
                until_ist: "15:30".to_owned(),
                halt_minutes: 0,
                auction_minutes: 0,
                rest_of_day: true,
                trading_goes_on: false,
            },
        ],
    };
    HaltRules::from_config(&cfg).expect("valid halt rules")
}

#[test]
fn test_wave43_mutant_kills_common_and_trading() {
    // 1. expiry_days::ListedExpiries::usual_weekday (`legs < MIN_LEGS_FOR_A_REAL_EXPIRY` vs `<=`).
    let mut expiries = ListedExpiries::default();
    // 2026-12-29 is a Tuesday; add exactly MIN_LEGS_FOR_A_REAL_EXPIRY legs.
    for _ in 0..MIN_LEGS_FOR_A_REAL_EXPIRY {
        expiries.add(20_261_229);
    }
    assert_eq!(
        expiries.usual_weekday(),
        Some(Weekday::Tue),
        "exact MIN_LEGS_FOR_A_REAL_EXPIRY legs must count as a real expiry"
    );

    // 2. expiry_days::trading_day_on_or_before (`coverage_start_date()? > day` vs `==`/`>=`).
    let cal_2026 = calendar_with_holidays(vec![NseHolidayEntry {
        date: "2026-01-26".to_owned(),
        name: "Republic Day".to_owned(),
    }]);
    let jan_1_2026 = NaiveDate::from_ymd_opt(2026, 1, 1).expect("2026-01-01");
    assert_eq!(
        trading_day_on_or_before(&cal_2026, jan_1_2026),
        Some(jan_1_2026),
        "exact coverage_start_date (Thursday 2026-01-01) must resolve, killing > -> ==/>="
    );
    let dec_31_2025 = NaiveDate::from_ymd_opt(2025, 12, 31).expect("2025-12-31");
    assert_eq!(
        trading_day_on_or_before(&cal_2026, dec_31_2025),
        None,
        "date before coverage_start_date must return None"
    );
}

#[test]
fn test_wave43_expiry_days_sessions_left_exact_span_cap_boundary() {
    // Kills `expiry_days.rs:202:13`: `if span > MAX_SESSIONS_LEFT_SPAN_DAYS` -> `==` / `>=`.
    // Build a calendar spanning 2000..=2360 where every weekday in odd years is a
    // holiday so total sessions across 131_070 days stay comfortably under u16::MAX (65_535).
    const MAX_SPAN: u64 = 131_070;
    let start_day = NaiveDate::from_ymd_opt(2000, 1, 1).expect("2000-01-01");
    let end_exact = start_day
        .checked_add_days(Days::new(MAX_SPAN))
        .expect("end_exact");
    let end_over = start_day
        .checked_add_days(Days::new(MAX_SPAN + 1))
        .expect("end_over");

    let mut holidays = Vec::with_capacity(50_000);
    for year in 2000..=end_over.year() {
        if year % 2 == 1 {
            // Mark every weekday in odd years as a holiday (~180 * 260 = ~46_800 holidays)
            // so session count across 359 years is ~46_800 < u16::MAX.
            let mut d = NaiveDate::from_ymd_opt(year, 1, 1).expect("jan 1");
            while d.year() == year {
                if !matches!(d.weekday(), Weekday::Sat | Weekday::Sun) {
                    holidays.push(NseHolidayEntry {
                        date: d.format("%Y-%m-%d").to_string(),
                        name: "Synthetic".to_owned(),
                    });
                }
                d = d.succ_opt().expect("next day");
            }
        } else {
            // At least MIN_FULL_YEAR_HOLIDAYS (10) weekday holidays per even year
            // so every year meets full-year calendar coverage (Wave 44).
            let mut d = NaiveDate::from_ymd_opt(year, 1, 26).expect("jan 26");
            let mut added = 0u8;
            while added < 10 {
                if !matches!(d.weekday(), Weekday::Sat | Weekday::Sun) {
                    holidays.push(NseHolidayEntry {
                        date: d.format("%Y-%m-%d").to_string(),
                        name: format!("Holiday {added}"),
                    });
                    added += 1;
                }
                d = d.succ_opt().expect("weekday");
            }
        }
    }
    let cal = calendar_with_holidays(holidays);

    let at_cap = sessions_left(&cal, start_day, end_exact);
    assert!(
        at_cap.is_some_and(|n| n > 0),
        "span == MAX_SESSIONS_LEFT_SPAN_DAYS (131_070) must return Some, killing > -> >="
    );
    assert_eq!(
        sessions_left(&cal, start_day, end_over),
        None,
        "span == MAX_SESSIONS_LEFT_SPAN_DAYS + 1 (131_071) must return None, killing > -> =="
    );
}

#[test]
fn test_wave43_market_halt_post_close_window_and_switch_zero_beat() {
    // 1. HaltSwitch::snapshot & is_fresh (`beat > 0` vs `beat >= 0`).
    let sw = HaltSwitch::new();
    let day0 = HaltDay {
        day: 0,
        state: HaltState::Open,
        source: HaltSource::Rule,
        spent_percent: 0,
        crossing: None,
        windows: Vec::new(),
        resume_at: None,
        trading_from: None,
        trades_back: false,
    };
    sw.publish(&day0, 0);
    assert!(
        !sw.is_fresh(1),
        "beat == 0 must NOT count as fresh (kills beat > 0 -> >= 0 in is_fresh)"
    );
    assert_eq!(
        sw.state_at(1),
        HaltState::Unknown,
        "beat == 0 must read HaltState::Unknown (kills beat > 0 -> >= 0 in snapshot)"
    );
    sw.publish(&day0, 1);
    assert!(sw.is_fresh(1));
    assert_eq!(sw.state_at(1), HaltState::Open);

    // 2. HaltMachine::watch lines 792-793 (`&&` -> `||`):
    //    A Suspected crossing created at 15:29:55 must NOT clear after 15:45:00
    //    (outside `in_suspect_clear_window`) even with calm readings and live trades.
    let day_base: i64 = 20_800 * 86_400; // arbitrary IST day
    let calm = IndexReading {
        price_paise: 100_000,
        close_paise: 100_000,
    };
    let cross_15 = IndexReading {
        price_paise: 84_000, // -16% move => 15% tier (RestOfDay after 14:00)
        close_paise: 100_000,
    };
    let mut outside_win = HaltMachine::new(Some(halt_rules_for_test()), 8, None);
    let t_cross = day_base + 15 * 3600 + 29 * 60 + 55;
    outside_win.step(
        &HaltInputs {
            now: t_cross,
            indices: [Some(cross_15), None],
            last_stock_trade: t_cross,
            last_option_trade: t_cross,
        },
        None,
    );
    assert_eq!(outside_win.day().state, HaltState::Suspected);

    // Jump to 15:46:00 (past 15:45 clear window) and feed calm readings + live trades
    // for > SUSPECT_CLEAR_SECS; state MUST remain Suspected (kills line 793 && -> ||).
    let t_after_window = day_base + 15 * 3600 + 46 * 60;
    for dt in 0..=(SUSPECT_CLEAR_SECS + 5) {
        let now = t_after_window + dt;
        outside_win.step(
            &HaltInputs {
                now,
                indices: [Some(calm), None],
                last_stock_trade: now,
                last_option_trade: now,
            },
            None,
        );
    }
    assert_eq!(
        outside_win.day().state,
        HaltState::Suspected,
        "Suspected state must NOT clear outside 15:30-15:45 post-close clear window (kills line 793 && -> ||)"
    );

    // 2b. HaltMachine::watch line 792:17 (first `&&` -> `||`):
    //     A restored `Suspected` day with `crossing: None` (A=true, B=false) stepped
    //     inside the 15:30-15:45 clear window (C=true) with calm readings + live trades
    //     MUST remain `Suspected`. Under mutated `(A || B) && C`, `try_clear_suspected`
    //     would run and clear the state to `Open`.
    let t_in_window = day_base + 15 * 3600 + 30 * 60 + 1;
    let mut no_crossing_in_win = HaltMachine::new(
        Some(halt_rules_for_test()),
        8,
        Some(HaltDay {
            day: 20_800,
            state: HaltState::Suspected,
            source: HaltSource::Rule,
            spent_percent: 0,
            crossing: None,
            windows: Vec::new(),
            resume_at: None,
            trading_from: None,
            trades_back: false,
        }),
    );
    for dt in 0..=(SUSPECT_CLEAR_SECS + 5) {
        let now = t_in_window + dt;
        no_crossing_in_win.step(
            &HaltInputs {
                now,
                indices: [Some(calm), None],
                last_stock_trade: now,
                last_option_trade: now,
            },
            None,
        );
    }
    assert_eq!(
        no_crossing_in_win.day().state,
        HaltState::Suspected,
        "Suspected state with crossing == None must NOT clear inside 15:30-15:45 window (kills line 792 && -> ||)"
    );

    // 3. HaltMachine::try_clear_suspected line 859 (`r.percent > spent_percent` vs `<`):
    //    During 15:30-15:45 with spent_percent == 0, sustained 15% crossing reading MUST NOT
    //    clear Suspected (kills > -> <, where 15 < 0 would be false and wrongly clear it!).
    let mut inside_win = HaltMachine::new(Some(halt_rules_for_test()), 8, None);
    inside_win.step(
        &HaltInputs {
            now: t_cross,
            indices: [Some(cross_15), None],
            last_stock_trade: t_cross,
            last_option_trade: t_cross,
        },
        None,
    );
    assert_eq!(inside_win.day().state, HaltState::Suspected);
    for dt in 0..=(SUSPECT_CLEAR_SECS + 5) {
        let now = t_in_window + dt;
        inside_win.step(
            &HaltInputs {
                now,
                indices: [Some(cross_15), None],
                last_stock_trade: now,
                last_option_trade: now,
            },
            None,
        );
    }
    assert_eq!(
        inside_win.day().state,
        HaltState::Suspected,
        "sustained crossing during 15:30-15:45 must keep Suspected (kills > -> < in try_clear_suspected)"
    );
}

#[test]
fn test_wave43_owner_control_load_exact_max_strategy_slots_does_not_fail_closed() {
    // Kills `owner_control.rs:403:35`: `self.occupied_slots() > MAX_STRATEGY_SLOTS` -> `==` / `>=`.
    let control = OwnerControl::new();
    for i in 0..MAX_STRATEGY_SLOTS {
        assert_eq!(
            control.strategy_slot(&format!("strategy_{i:02}")),
            Some(i),
            "slot {i} must allocate cleanly up to MAX_STRATEGY_SLOTS"
        );
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let absent = std::env::temp_dir().join(format!(
        "tv-wave43-owner-slots-{}-{nonce}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&absent);
    let now_ns: i64 = 1_798_000_000_000_000_000;
    control.load(&absent, now_ns);
    let snap = control.snapshot();
    assert!(
        snap.doc.stop.is_none(),
        "exactly MAX_STRATEGY_SLOTS occupied must NOT trip too_many_paused_strategies stop: {:?}",
        snap.doc.stop
    );
}

#[test]
fn test_wave43_sanitize_eof_after_colon_and_post_redacted_header_advance() {
    // 1. Kills `sanitize.rs:584:29`: `j < bytes.len()` -> `j <= bytes.len()`
    //    in `redact_json_fields_matching` (mutated `<=` panics with OOB index).
    let truncated_json = "{\"access_token\":   ";
    let out = redact_url_params(truncated_json);
    assert_eq!(out, truncated_json);

    // 2. Kills `sanitize.rs:817:40`: `i = cred_start + marker_len` -> `*`
    //    in `redact_header_secret_fields` (mutated `*` jumps past the second header
    //    and leaks its credential).
    let sample_val = ["second", "sample", "value", "98765"].join("_");
    let chained = format!("Authorization: Bearer [REDACTED] Authorization: Bearer {sample_val}");
    let redacted = redact_url_params(&chained);
    assert!(
        !redacted.contains(&sample_val),
        "second Authorization header after an already-redacted Bearer must still be redacted; got: {redacted}"
    );
    assert_eq!(
        redacted,
        "Authorization: Bearer [REDACTED] Authorization: Bearer [REDACTED]"
    );
}
