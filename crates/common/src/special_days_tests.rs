//! Tests of the special market days. The dates of real sessions come from the
//! brutex tables the requirement names (2 Mar 2024 and 18 May 2024 drills,
//! 1 Feb 2026 Budget Sunday, 8 Nov 2026 Muhurat); the 2026 rows are placed on
//! dates the holiday list of these tests covers.

use super::*;
use crate::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use proptest::prelude::*;

const H: u32 = 3_600;
const M: u32 = 60;

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("valid date")
}

/// Unix seconds (UTC) of an IST wall clock.
fn ist_instant(date: NaiveDate, secs: u32) -> i64 {
    ist_wall(date, 0, 0) + i64::from(secs) - crate::constants::IST_UTC_OFFSET_SECONDS_I64
}

fn session(date: &str, start: &str, end: &str) -> MuhuratTradingEntry {
    MuhuratTradingEntry {
        date: date.to_owned(),
        name: "special".to_owned(),
        session_start_ist: start.to_owned(),
        session_end_ist: end.to_owned(),
    }
}

fn named(date: &str) -> NseHolidayEntry {
    NseHolidayEntry {
        date: date.to_owned(),
        name: "x".to_owned(),
    }
}

fn trading() -> TradingConfig {
    TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![named("2026-01-26"), named("2026-11-10")],
        muhurat_trading_dates: vec![
            // Budget Sunday: a normal full session.
            session("2026-02-01", "09:00", "15:45"),
            // A drill Saturday in two parts (the 2 Mar 2024 shape).
            session("2026-05-16", "09:15", "12:30"),
            session("2026-11-08", "14:05", "15:40"),
        ],
        nse_mock_trading_dates: vec![named("2026-03-07")],
    }
}

fn row(date: &str, kind: SpecialDayKind) -> SpecialDayEntry {
    SpecialDayEntry {
        date: date.to_owned(),
        kind,
        circular: "NSE/TEST/1".to_owned(),
        break_start_ist: String::new(),
        break_end_ist: String::new(),
    }
}

fn drill() -> SpecialDayEntry {
    SpecialDayEntry {
        break_start_ist: "10:00".to_owned(),
        break_end_ist: "11:30".to_owned(),
        ..row("2026-05-16", SpecialDayKind::Drill)
    }
}

fn special() -> SpecialSessionsConfig {
    SpecialSessionsConfig {
        order_rules_enabled: true,
        days: vec![
            row("2026-02-01", SpecialDayKind::FullDay),
            drill(),
            row("2026-02-24", SpecialDayKind::CutShort),
        ],
        strategy_rules: vec![StrategyDayRule {
            strategy: "trader".to_owned(),
            muhurat: DayRule::Trade,
            drill: DayRule::Trade,
        }],
    }
}

fn plain() -> TradingCalendar {
    TradingCalendar::from_config(&trading()).expect("calendar")
}

fn calendar() -> TradingCalendar {
    plain().with_special_days(&special()).expect("special days")
}

fn refused(change: impl FnOnce(&mut SpecialSessionsConfig)) -> String {
    let mut config = special();
    change(&mut config);
    let err = SpecialDays::build(&plain(), &config).expect_err("must be refused");
    format!("{err:#}")
}

#[test]
fn test_day_kind_of_every_kind() {
    let cal = calendar();
    for (date, kind) in [
        (day(2026, 2, 1), DayKind::FullDay),
        (day(2026, 5, 16), DayKind::Drill),
        (day(2026, 2, 24), DayKind::CutShort),
        (day(2026, 11, 8), DayKind::Muhurat),
        (day(2026, 3, 7), DayKind::Mock),
        (day(2026, 11, 9), DayKind::Regular),
        (day(2026, 11, 10), DayKind::Closed),
        (day(2026, 11, 7), DayKind::Closed),
    ] {
        assert_eq!(cal.day_kind(date), kind, "{date}");
    }
}

#[test]
fn test_is_regular_reference_and_is_special_session_split_the_kinds() {
    for (kind, reference, special) in [
        (DayKind::Regular, true, false),
        (DayKind::FullDay, true, true),
        (DayKind::Muhurat, false, true),
        (DayKind::Drill, false, true),
        (DayKind::Mock, false, false),
        (DayKind::CutShort, false, false),
        (DayKind::Closed, false, false),
    ] {
        assert_eq!(kind.is_regular_reference(), reference, "{kind:?}");
        assert_eq!(kind.is_special_session(), special, "{kind:?}");
    }
}

#[test]
fn test_with_special_days_makes_a_budget_sunday_an_ordinary_trading_day() {
    let sunday = day(2026, 2, 1);
    let before = plain();
    // Without the row the date is only a Muhurat date, as before.
    assert!(!before.is_trading_day(sunday) && before.is_muhurat_trading_day(sunday));
    let cal = calendar();
    assert!(cal.is_trading_day(sunday) && cal.is_session_day(sunday));
    assert!(!cal.is_muhurat_trading_day(sunday));
    assert_eq!(cal.muhurat_session_secs(sunday), None);
    assert_eq!(cal.next_trading_day(day(2026, 1, 31)), sunday);
    // The other dates are untouched.
    assert!(!cal.is_trading_day(day(2026, 1, 31)));
    assert!(cal.is_muhurat_trading_day(day(2026, 11, 8)));
    assert_eq!(cal.muhurat_count(), 2);
}

#[test]
fn test_full_market_days_and_is_full_market_day_name_only_the_full_day() {
    let cal = calendar();
    let days = cal.special_days();
    assert_eq!(
        days.full_market_days().collect::<Vec<_>>(),
        vec![day(2026, 2, 1)]
    );
    assert!(days.is_full_market_day(day(2026, 2, 1)));
    assert!(!days.is_full_market_day(day(2026, 5, 16)));
}

#[test]
fn test_dated_box_session_secs_covers_every_day_the_dated_rule_starts_the_box() {
    let cal = calendar();
    let full = Some((9 * H, 15 * H + 45 * M));
    assert_eq!(cal.dated_box_session_secs(day(2026, 2, 1)), full);
    assert_eq!(
        cal.dated_box_session_secs(day(2026, 5, 16)),
        Some((9 * H + 15 * M, 12 * H + 30 * M))
    );
    assert_eq!(cal.dated_box_session_secs(day(2026, 11, 9)), None);
}

#[test]
fn test_build_refuses_a_row_it_cannot_trust() {
    let cases = [
        (
            "not a date",
            refused(|c| c.days[0].date = "1 Feb".to_owned()),
        ),
        ("listed twice", refused(|c| c.days.push(drill()))),
        ("circular", refused(|c| c.days[0].circular = " ".to_owned())),
        (
            "nse_mock_trading_dates",
            refused(|c| c.days[0].date = "2026-03-07".to_owned()),
        ),
        // No muhurat_trading_dates row: nothing would start the box.
        (
            "muhurat_trading_dates",
            refused(|c| c.days[0].date = "2026-01-31".to_owned()),
        ),
        (
            "already a trading day",
            refused(|c| c.days[0].date = "2026-02-02".to_owned()),
        ),
        (
            "09:15 to 15:30",
            refused(|c| c.days[0].date = "2026-11-08".to_owned()),
        ),
        (
            "only a drill day",
            refused(|c| {
                c.days[0].break_start_ist = "10:00".to_owned();
                c.days[0].break_end_ist = "11:00".to_owned();
            }),
        ),
        (
            "not two HH:MM",
            refused(|c| c.days[1].break_end_ist = String::new()),
        ),
        (
            "not two HH:MM",
            refused(|c| c.days[1].break_end_ist = "09:59".to_owned()),
        ),
        (
            "inside the session",
            refused(|c| c.days[1].break_end_ist = "12:30".to_owned()),
        ),
        (
            "cut_short",
            refused(|c| c.days[2].date = "2026-02-28".to_owned()),
        ),
        (
            "listed twice",
            refused(|c| c.strategy_rules.push(c.strategy_rules[0].clone())),
        ),
        (
            "no strategy name",
            refused(|c| c.strategy_rules[0].strategy = String::new()),
        ),
    ];
    for (want, got) in cases {
        assert!(got.contains(want), "`{want}` not in `{got}`");
    }
}

#[test]
fn test_from_config_refuses_a_second_muhurat_row_for_one_date() {
    let mut config = trading();
    config
        .muhurat_trading_dates
        .push(session("2026-05-16", "11:30", "12:30"));
    let err = TradingCalendar::from_config(&config).expect_err("two rows for one date");
    assert!(err.to_string().contains("listed twice"), "{err}");
}

#[test]
fn test_special_windows_in_force_and_in_session_break_at_on_a_two_part_day() {
    let cal = calendar();
    let date = day(2026, 5, 16);
    let windows = cal.special_windows(date).expect("windows");
    let first = (9 * H + 15 * M, 10 * H);
    let second = (11 * H + 30 * M, 12 * H + 30 * M);
    for (secs, want, pause) in [
        (0, first, false),
        (first.0, first, false),
        (first.1 - 1, first, false),
        (first.1, second, true),
        (second.0 - 1, second, true),
        (second.0, second, false),
        (86_399, second, false),
    ] {
        assert_eq!(cal.special_window_in_force(date, secs), Some(want));
        assert_eq!(windows.in_break(secs), pause, "{secs}");
        let at = ist_instant(date, secs);
        assert_eq!(cal.in_session_break_at(at), pause, "{secs}");
    }
    // A Muhurat day has one window and no break.
    assert_eq!(
        cal.special_window_in_force(day(2026, 11, 8), 0),
        Some((14 * H + 5 * M, 15 * H + 40 * M))
    );
    assert_eq!(cal.special_windows(day(2026, 11, 9)), None);
    assert!(!cal.in_session_break_at(i64::MAX));
}

#[test]
fn test_secs_until_next_market_open_in_the_break_waits_for_the_second_part() {
    let cal = calendar();
    let at = |h: u32, m: u32| ist_instant(day(2026, 5, 16), h * H + m * M);
    assert_eq!(cal.secs_until_next_market_open(at(9, 0)), Some(15 * 60));
    assert_eq!(cal.secs_until_next_market_open(at(9, 30)), Some(0));
    assert_eq!(cal.secs_until_next_market_open(at(10, 30)), Some(3_600));
    assert_eq!(cal.secs_until_next_market_open(at(11, 30)), Some(0));
    // After the second part: Monday 09:00.
    let monday = ist_instant(day(2026, 5, 18), 9 * H) - at(12, 30);
    assert_eq!(
        cal.secs_until_next_market_open(at(12, 30)),
        u64::try_from(monday).ok()
    );
}

#[test]
fn test_previous_regular_day_skips_short_days_and_never_guesses() {
    let cal = calendar();
    // Monday after the Budget Sunday: the Sunday counts.
    assert_eq!(
        cal.previous_regular_day(day(2026, 2, 2)),
        Some(day(2026, 2, 1))
    );
    // Monday after the Muhurat Sunday: Friday, not the short session.
    assert_eq!(
        cal.previous_regular_day(day(2026, 11, 9)),
        Some(day(2026, 11, 6))
    );
    // Monday after the drill and after the mock Saturday: Friday.
    assert_eq!(
        cal.previous_regular_day(day(2026, 5, 18)),
        Some(day(2026, 5, 15))
    );
    assert_eq!(
        cal.previous_regular_day(day(2026, 3, 9)),
        Some(day(2026, 3, 6))
    );
    // The day after a cut short day: the day before it.
    assert_eq!(
        cal.previous_regular_day(day(2026, 2, 25)),
        Some(day(2026, 2, 23))
    );
    // 2025's holidays are not loaded, so 1 Jan 2026 has no known answer.
    assert_eq!(cal.previous_regular_day(day(2026, 1, 1)), None);
    assert_eq!(cal.previous_regular_day(NaiveDate::MIN), None);
}

#[test]
fn test_next_special_day_looks_ahead_a_bounded_number_of_days() {
    let cal = calendar();
    assert_eq!(
        cal.next_special_day(day(2026, 11, 1), 30),
        Some((day(2026, 11, 8), DayKind::Muhurat))
    );
    assert_eq!(cal.next_special_day(day(2026, 11, 1), 6), None);
    assert_eq!(
        cal.next_special_day(day(2026, 3, 1), 30),
        Some((day(2026, 3, 7), DayKind::Mock))
    );
}

/// Scope lock 2026-12-25, row 15: only a day whose published session ends
/// before 15:30 or starts after it keeps hours of its own.
#[test]
fn test_own_session_secs_only_for_a_session_away_from_the_ordinary_close() {
    let mut config = trading();
    for (date, start, end) in [
        ("2026-06-06", "13:45", "14:45"),
        ("2026-06-07", "18:00", "19:15"),
        ("2026-06-13", "09:15", "15:30"),
        ("2026-06-14", "15:30", "15:45"),
        // A Wednesday with an evening session on top of its ordinary day.
        ("2026-06-17", "18:00", "19:00"),
        // A Thursday with an extra session before its ordinary one.
        ("2026-06-18", "07:30", "08:30"),
        // A Friday the exchange shortened beforehand.
        ("2026-06-19", "09:15", "13:00"),
        ("2026-06-20", "", ""),
    ] {
        config.muhurat_trading_dates.push(session(date, start, end));
    }
    let cal = TradingCalendar::from_config(&config)
        .and_then(|c| c.with_special_days(&special()))
        .expect("calendar");
    let own = |m, d| cal.own_session_secs(day(2026, m, d));
    assert_eq!(own(5, 16), Some((9 * H + 15 * M, 12 * H + 30 * M)), "drill");
    assert_eq!(own(6, 6), Some((13 * H + 45 * M, 14 * H + 45 * M)));
    assert_eq!(own(6, 7), Some((18 * H, 19 * H + 15 * M)));
    assert_eq!(
        own(6, 13),
        Some((9 * H + 15 * M, 15 * H + 30 * M)),
        "closed-day special ending at 15:30"
    );
    assert_eq!(
        own(6, 14),
        Some((15 * H + 30 * M, 15 * H + 45 * M)),
        "closed-day special starting at 15:30"
    );
    assert_eq!(
        own(11, 8),
        Some((14 * H + 5 * M, 15 * H + 40 * M)),
        "closed-day Muhurat straddling 15:30"
    );
    assert_eq!(own(6, 19), Some((9 * H + 15 * M, 13 * H)), "short weekday");
    for (m, d) in [
        (6, 17),
        (6, 18),
        (6, 20),
        (2, 1),
        (2, 24),
        (3, 7),
        (5, 21),
        (6, 21),
    ] {
        assert_eq!(own(m, d), None, "2026-{m}-{d}");
    }
}

#[test]
fn test_after_close_checks_apply_to_daytime_sessions_only() {
    let mut config = trading();
    config
        .muhurat_trading_dates
        .push(session("2026-11-14", "18:00", "19:15"));
    config
        .muhurat_trading_dates
        .push(session("2026-11-15", "", ""));
    let cal = TradingCalendar::from_config(&config)
        .and_then(|c| c.with_special_days(&special()))
        .expect("calendar");
    for (date, applies) in [
        (day(2026, 11, 9), true),
        (day(2026, 2, 1), true),
        (day(2026, 5, 16), true),
        (day(2026, 11, 8), true),
        (day(2026, 11, 14), false),
        (day(2026, 11, 15), false),
        (day(2026, 11, 7), false),
        (day(2026, 3, 7), false),
    ] {
        assert_eq!(cal.after_close_checks_apply(date), applies, "{date}");
    }
}

#[test]
fn test_installed_order_day_and_installed_special_window_in_force_ask_the_installed_calendar() {
    // Another test of this binary may have installed a calendar; both answers
    // must follow whatever is installed, and be `None` without one.
    let date = day(2026, 11, 8);
    let installed = crate::market_hours::installed_session_calendar();
    assert_eq!(
        crate::market_hours::installed_order_day(date),
        installed.and_then(|c| c.order_day(date))
    );
    assert_eq!(
        crate::market_hours::installed_special_window_in_force(date, 50_000),
        installed.and_then(|c| c.special_window_in_force(date, 50_000))
    );
}

fn gate(date: NaiveDate, strategy: &str) -> EntryGate {
    EntryGate::for_day(&special(), strategy, calendar().order_day(date))
}

/// A weekday of a year with no holiday list may be a holiday: unknown, so an
/// entry is refused while the rule is on, and nothing changes while it is off.
#[test]
fn test_order_day_is_unknown_in_a_year_with_no_holiday_list() {
    let cal = calendar();
    let uncovered = day(2027, 1, 4);
    assert_eq!(cal.order_day(uncovered), None);
    assert_eq!(
        gate(uncovered, "trader").refusal(0, 1),
        Some(REASON_CALENDAR_UNKNOWN)
    );
    let off = SpecialSessionsConfig::default();
    assert_eq!(
        EntryGate::for_day(&off, "trader", cal.order_day(uncovered)),
        EntryGate::OFF
    );
    let known = cal.order_day(day(2026, 11, 9)).map(|d| d.kind);
    assert_eq!(known, Some(DayKind::Regular));
    let weekend = cal.order_day(day(2027, 1, 2)).map(|d| d.kind);
    assert_eq!(weekend, Some(DayKind::Closed));
}

#[test]
fn test_for_day_stays_out_unless_the_strategy_has_a_trade_rule() {
    let muhurat = day(2026, 11, 8);
    let open = ist_wall(muhurat, 14, 30);
    assert_eq!(
        gate(muhurat, "other").refusal(open, open + 60),
        Some(REASON_NO_ENTRY_RULE)
    );
    assert_eq!(gate(muhurat, "trader").refusal(open, open + 60), None);
    // No exception for a mock session or a day with no session.
    assert_eq!(
        gate(day(2026, 3, 7), "trader").refusal(0, 1),
        Some(REASON_MOCK_SESSION)
    );
    assert_eq!(
        gate(day(2026, 11, 7), "trader").refusal(0, 1),
        Some(REASON_NO_SESSION)
    );
    // Ordinary, full and cut short days trade normally for everyone.
    for date in [day(2026, 11, 9), day(2026, 2, 1), day(2026, 2, 24)] {
        assert_eq!(gate(date, "other"), EntryGate::OFF, "{date}");
    }
}

#[test]
fn test_for_day_refuses_what_it_does_not_know_and_is_off_by_default() {
    let config = special();
    assert_eq!(
        EntryGate::for_day(&config, "trader", None).refusal(0, 1),
        Some(REASON_CALENDAR_UNKNOWN)
    );
    let no_times = OrderDay {
        kind: DayKind::Muhurat,
        windows: None,
    };
    assert_eq!(
        EntryGate::for_day(&config, "trader", Some(no_times)).refusal(0, 1),
        Some(REASON_TIMES_UNKNOWN)
    );
    let off = SpecialSessionsConfig::default();
    assert!(!off.order_rules_enabled);
    assert_eq!(EntryGate::for_day(&off, "trader", None), EntryGate::OFF);
    assert_eq!(EntryGate::OFF.refusal(0, i64::MAX), None);
}

/// IST wall seconds since 1970, the clock the paper chain's candles carry.
fn ist_wall(date: NaiveDate, h: u32, m: u32) -> i64 {
    date.and_hms_opt(h, m, 0)
        .expect("time")
        .and_utc()
        .timestamp()
}

#[test]
fn test_refusal_and_holds_keep_an_entry_inside_one_window() {
    let date = day(2026, 5, 16);
    let g = gate(date, "trader");
    let at = |h, m| ist_wall(date, h, m);
    // A 1-minute candle and its 60 s fill inside a part: allowed.
    assert_eq!(g.refusal(at(9, 15), at(9, 17)), None);
    assert_eq!(g.refusal(at(9, 58), at(10, 0)), None);
    assert_eq!(g.refusal(at(11, 30), at(11, 32)), None);
    assert_eq!(g.refusal(at(12, 28), at(12, 30)), None);
    // The fill would run into the break or past the end; the candle opened
    // before the window, in the break, or straddles it.
    for (from, to) in [
        (at(9, 59), at(10, 1)),
        (at(12, 29), at(12, 31)),
        (at(9, 14), at(9, 16)),
        (at(10, 30), at(10, 32)),
        (at(9, 45), at(12, 0)),
        (at(11, 0), at(11, 31)),
    ] {
        assert_eq!(g.refusal(from, to), Some(REASON_OUTSIDE_WINDOW));
    }
    assert_eq!(
        g.refusal(i64::MAX, i64::MIN),
        Some(REASON_OUTSIDE_WINDOW),
        "a reversed span is never inside"
    );
}

#[test]
fn test_parse_session_hhmm_takes_exactly_two_digit_hours_and_minutes() {
    assert_eq!(parse_session_hhmm("09:15"), Some(9 * H + 15 * M));
    for bad in ["", "9:15", "09:15:00", "24:00", "09-15", "ab:cd"] {
        assert_eq!(parse_session_hhmm(bad), None, "{bad}");
    }
}

#[test]
fn test_pause_is_the_stretch_between_the_two_windows() {
    assert_eq!(SessionWindows::new((100, 200), None).pause(), None);
    let two = SessionWindows::new((100, 200), Some((120, 150)));
    assert_eq!(two.pause(), Some((120, 150)));
}

#[test]
fn test_new_session_windows_ignore_a_break_that_does_not_fit() {
    let whole = SessionWindows::new((100, 200), None);
    for bad in [(100, 150), (150, 200), (150, 150), (160, 150), (50, 250)] {
        assert_eq!(SessionWindows::new((100, 200), Some(bad)), whole, "{bad:?}");
    }
    assert_ne!(SessionWindows::new((100, 200), Some((120, 150))), whole);
}

#[test]
fn test_the_section_reads_from_toml_and_refuses_an_unknown_key() {
    let text = "order_rules_enabled = true\n\
                [[days]]\ndate = \"2026-05-16\"\nkind = \"drill\"\ncircular = \"NSE/1\"\n\
                break_start_ist = \"10:00\"\nbreak_end_ist = \"11:30\"\n\
                [[strategy_rules]]\nstrategy = \"s\"\nmuhurat = \"trade\"\n";
    let config: SpecialSessionsConfig = toml::from_str(text).expect("parses");
    assert_eq!(config.days[0].kind, SpecialDayKind::Drill);
    assert_eq!(config.strategy_rules[0].muhurat, DayRule::Trade);
    assert_eq!(config.strategy_rules[0].drill, DayRule::NoEntry);
    assert_eq!(
        toml::from_str::<SpecialSessionsConfig>("").expect("empty"),
        SpecialSessionsConfig::default()
    );
    for bad in [
        "order_rule_enabled = true\n",
        "[[days]]\ndate = \"2026-05-16\"\nkind = \"holiday\"\ncircular = \"x\"\n",
        "[[days]]\ndate = \"2026-05-16\"\nkind = \"drill\"\n",
        "[[strategy_rules]]\nstrategy = \"s\"\nmuhurat = \"hold_through\"\n",
    ] {
        assert!(
            toml::from_str::<SpecialSessionsConfig>(bad).is_err(),
            "{bad}"
        );
    }
}

proptest! {
    /// The gate allows a span exactly when every second of it lies in one
    /// trading window, checked second by second against the raw times.
    #[test]
    fn proptest_refusal_matches_a_second_by_second_walk(
        session_start in 0u32..2_000,
        a in 1u32..400, b in 1u32..400, c in 1u32..400,
        from in 0i64..4_000, len in 0i64..900,
        has_break in any::<bool>(),
    ) {
        let start = session_start;
        let (from_break, to_break) = (start + a, start + a + b);
        let end = to_break + c;
        let windows = SessionWindows::new(
            (start, end),
            has_break.then_some((from_break, to_break)),
        );
        let day_start = i64::from(SECONDS_PER_DAY) * 20_000;
        let got = EntryGate(GateState::Windows(windows))
            .refusal(day_start + from, day_start + from + len)
            .is_none();
        let open = |s: i64| {
            (i64::from(start)..i64::from(end)).contains(&s)
                && !(has_break && (i64::from(from_break)..i64::from(to_break)).contains(&s))
        };
        // `fill_end` is the end of the span, so it is not itself traded; a
        // zero-duration span at an exclusive window end / break boundary is
        // outside the window (`from < end`).
        let want = if len == 0 {
            open(from)
        } else {
            (from..from + len).all(open)
        };
        prop_assert_eq!(got, want);
    }

    /// At every second exactly one of these holds: before or after the
    /// session, in the break, or inside the window in force.
    #[test]
    fn proptest_in_force_and_in_break_agree(
        start in 0u32..40_000, a in 1u32..9_000, b in 1u32..9_000, c in 1u32..9_000,
        secs in 0u32..86_400,
    ) {
        let end = start + a + b + c;
        let w = SessionWindows::new((start, end), Some((start + a, start + a + b)));
        let (lo, hi) = w.in_force(secs);
        let trading = (lo..hi).contains(&secs);
        prop_assert!(!(trading && w.in_break(secs)));
        prop_assert_eq!(trading || w.in_break(secs), (start..end).contains(&secs));
    }

    /// With no special rows the calendar answers exactly as before.
    #[test]
    fn proptest_an_empty_section_changes_nothing(offset in 0i64..730, secs in 0u32..86_400) {
        let old = plain();
        let new = plain().with_special_days(&SpecialSessionsConfig::default()).expect("empty");
        let date = day(2026, 1, 1) + chrono::Duration::days(offset);
        prop_assert_eq!(old.is_trading_day(date), new.is_trading_day(date));
        prop_assert_eq!(old.is_session_day(date), new.is_session_day(date));
        prop_assert_eq!(old.muhurat_session_secs(date), new.muhurat_session_secs(date));
        prop_assert_eq!(new.special_window_in_force(date, secs), old.muhurat_session_secs(date));
    }

    /// The previous regular day is earlier, is a regular day, and no regular
    /// day lies between it and the date asked about.
    #[test]
    fn proptest_previous_regular_day_is_the_newest_one(offset in 40i64..364) {
        let cal = calendar();
        let date = day(2026, 1, 1) + chrono::Duration::days(offset);
        let prev = cal.previous_regular_day(date);
        prop_assert!(prev.is_some());
        let prev = prev.unwrap_or(date);
        prop_assert!(prev < date && cal.day_kind(prev).is_regular_reference());
        let mut d = prev.succ_opt().unwrap_or(date);
        while d < date {
            prop_assert!(!cal.day_kind(d).is_regular_reference());
            d = d.succ_opt().unwrap_or(date);
        }
    }
}

#[test]
fn test_wave42_own_session_secs_boundary_1530_and_drill_break() {
    // C2: closed-day special sessions starting at 15:30, ending at 15:30, or
    // straddling 15:30 all return `Some((start, end))`, while FullDay weekend
    // sessions return `None`.
    let mut cfg = trading();
    cfg.muhurat_trading_dates
        .push(session("2026-06-13", "09:15", "15:30"));
    cfg.muhurat_trading_dates
        .push(session("2026-06-14", "15:30", "16:30"));
    cfg.muhurat_trading_dates
        .push(session("2026-06-20", "15:00", "16:00"));
    let cal = TradingCalendar::from_config(&cfg)
        .and_then(|c| c.with_special_days(&special()))
        .expect("calendar");
    assert_eq!(
        cal.own_session_secs(day(2026, 6, 13)),
        Some((9 * H + 15 * M, 15 * H + 30 * M))
    );
    assert_eq!(
        cal.own_session_secs(day(2026, 6, 14)),
        Some((15 * H + 30 * M, 16 * H + 30 * M))
    );
    assert_eq!(
        cal.own_session_secs(day(2026, 6, 20)),
        Some((15 * H, 16 * H))
    );
    assert_eq!(
        cal.own_session_secs(day(2026, 11, 8)),
        Some((14 * H + 5 * M, 15 * H + 40 * M))
    );
    assert_eq!(cal.own_session_secs(day(2026, 2, 1)), None, "FullDay");

    // M3: zero-duration `holds(end, end)` at exclusive break/session end is false.
    let drill_date = day(2026, 5, 16);
    let windows = cal.special_windows(drill_date).expect("drill windows");
    let first_end = i64::from(10 * H);
    let second_end = i64::from(12 * H + 30 * M);
    assert!(!windows.holds(first_end, first_end));
    assert!(!windows.holds(second_end, second_end));
    assert!(windows.holds(i64::from(9 * H + 15 * M), i64::from(9 * H + 15 * M)));
    assert!(windows.holds(first_end - 1, first_end));
    assert!(windows.holds(i64::from(11 * H + 30 * M), i64::from(11 * H + 30 * M)));

    // H4: `market_hours::in_muhurat_session_at` returns false during two-part drill breaks.
    let in_muh = |secs: u32| {
        crate::market_hours::in_muhurat_session_at(Some(&cal), ist_instant(drill_date, secs))
    };
    assert!(in_muh(9 * H + 15 * M));
    assert!(in_muh(10 * H - 1));
    assert!(!in_muh(10 * H), "break start must be false");
    assert!(!in_muh(10 * H + 45 * M), "mid-break must be false");
    assert!(!in_muh(11 * H + 30 * M - 1), "break end - 1s must be false");
    assert!(in_muh(11 * H + 30 * M), "part 2 open must be true");
    assert!(in_muh(12 * H + 30 * M - 1));
    assert!(!in_muh(12 * H + 30 * M));
}
