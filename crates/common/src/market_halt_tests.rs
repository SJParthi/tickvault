//! Tests for the market-wide halt. The rule table below is a TEST FIXTURE: it
//! repeats what a web search reported from the NSE circuit-breaker page on
//! 2026-12-24 (the page itself could not be opened from here), so it proves
//! the machine, not the exchange's rules.

use super::*;
use proptest::prelude::*;

/// IST midnight of some day.
const DAY: i64 = 20_000 * 86_400;
const OPEN: i64 = DAY + HALT_WATCH_OPEN_SOD;
const CLOSE_PAISE: i64 = 1_000_000;

fn rule(p: u32, from: &str, until: &str, halt: u32, auction: u32, rest: bool) -> HaltRuleConfig {
    HaltRuleConfig {
        move_percent: p,
        from_ist: from.to_owned(),
        until_ist: until.to_owned(),
        halt_minutes: halt,
        auction_minutes: auction,
        rest_of_day: rest,
        trading_goes_on: halt == 0 && !rest,
    }
}

fn config() -> MarketHaltConfig {
    MarketHaltConfig {
        rules_source: "test fixture".to_owned(),
        rules_checked_on: "2026-12-24".to_owned(),
        rules: vec![
            rule(10, "09:15", "13:00", 45, 15, false),
            rule(10, "13:00", "14:30", 15, 15, false),
            rule(10, "14:30", "15:30", 0, 0, false),
            rule(15, "09:15", "13:00", 105, 15, false),
            rule(15, "13:00", "14:00", 45, 15, false),
            rule(15, "14:00", "15:30", 0, 0, true),
            rule(20, "09:15", "15:30", 0, 0, true),
        ],
        ..MarketHaltConfig::default()
    }
}

fn rules() -> HaltRules {
    HaltRules::from_config(&config()).expect("fixture")
}

fn machine() -> HaltMachine {
    HaltMachine::new(Some(rules()), 8, None)
}

fn at(sod: &str) -> i64 {
    let mut p = sod.split(':').map(|x| x.parse::<i64>().expect("number"));
    DAY + p.next().unwrap_or(0) * 3_600 + p.next().unwrap_or(0) * 60 + p.next().unwrap_or(0)
}

fn nifty(price: i64) -> [Option<IndexReading>; 2] {
    [
        Some(IndexReading {
            price_paise: price,
            close_paise: CLOSE_PAISE,
        }),
        None,
    ]
}

/// Trading normally at `now` with NIFTY at `price`.
fn live(now: i64, price: i64) -> HaltInputs {
    HaltInputs {
        now,
        indices: nifty(price),
        last_stock_trade: now,
        last_option_trade: now,
    }
}

/// Nothing traded since `since`; the index still shows `price`.
fn silent(now: i64, since: i64, price: i64) -> HaltInputs {
    HaltInputs {
        now,
        indices: nifty(price),
        last_stock_trade: since,
        last_option_trade: since,
    }
}

/// Runs seconds `from..to`; returns the events.
fn run(
    m: &mut HaltMachine,
    from: i64,
    to: i64,
    f: impl Fn(i64) -> HaltInputs,
) -> Vec<(i64, HaltState)> {
    (from..to)
        .filter_map(|t| m.step(&f(t), None).event.map(|e| (e.at, e.state)))
        .collect()
}

#[test]
fn test_parse_hhmm_accepts_only_two_digit_times() {
    assert_eq!(parse_hhmm("09:15"), Some(33_300));
    assert_eq!(parse_hhmm("23:59"), Some(86_340));
    for bad in [
        "9:15", "09:5", "24:00", "09:60", "0915", "", "+9:15", "09:15:00",
    ] {
        assert_eq!(parse_hhmm(bad), None, "{bad}");
    }
}

#[test]
fn test_from_config_refuses_a_table_nobody_checked_or_with_holes() {
    assert!(HaltRules::from_config(&config()).is_ok());
    assert!(HaltRules::from_config(&MarketHaltConfig::default()).is_err());
    let change = |f: &dyn Fn(&mut MarketHaltConfig)| {
        let mut c = config();
        f(&mut c);
        HaltRules::from_config(&c)
    };
    assert!(change(&|c| c.rules_source = "  ".to_owned()).is_err());
    assert!(change(&|c| c.rules_checked_on = String::new()).is_err());
    assert!(change(&|c| c.rules_checked_on = "24-12-2026".to_owned()).is_err());
    assert!(change(&|c| c.warn_percent = 10).is_err());
    assert!(change(&|c| c.warn_percent = 0).is_err());
    // A hole, an overlap, a short day, a contradiction, a bad time.
    assert!(change(&|c| c.rules[1].from_ist = "13:01".to_owned()).is_err());
    assert!(change(&|c| c.rules[1].from_ist = "12:59".to_owned()).is_err());
    assert!(change(&|c| c.rules[6].until_ist = "15:00".to_owned()).is_err());
    assert!(change(&|c| c.rules[6].halt_minutes = 5).is_err());
    assert!(change(&|c| c.rules[2].auction_minutes = 5).is_err());
    assert!(change(&|c| c.rules[0].from_ist = "nine".to_owned()).is_err());
    // A misspelt or missing field refuses the table instead of reading as
    // "no halt", and does not fail the config load.
    assert!(change(&|c| c.rules[5].rest_of_day = false).is_err());
    assert!(change(&|c| c.rules[2].rest_of_day = true).is_err());
    let row: HaltRuleConfig =
        serde_json::from_str(r#"{"move_percent":15,"rest_of_dya":true}"#).expect("still loads");
    assert!(!row.rest_of_day);
    assert!(change(&|c| c.rules[5] = row.clone()).is_err());
    // Row order does not matter.
    assert!(change(&|c| c.rules.reverse()).is_ok());
}

#[test]
fn test_outcome_follows_the_time_of_day() {
    let r = rules();
    let sod = |s: &str| at(s) - DAY;
    assert_eq!(
        r.outcome(10, sod("12:59:59")),
        HaltOutcome::Timed {
            halt_secs: 2_700,
            auction_secs: 900
        }
    );
    assert_eq!(
        r.outcome(10, sod("13:00:00")),
        HaltOutcome::Timed {
            halt_secs: 900,
            auction_secs: 900
        }
    );
    assert_eq!(r.outcome(10, sod("14:30:00")), HaltOutcome::NoHalt);
    assert_eq!(r.outcome(15, sod("14:00:00")), HaltOutcome::RestOfDay);
    assert_eq!(r.outcome(20, sod("09:15:00")), HaltOutcome::RestOfDay);
    assert_eq!(r.outcome(12, sod("10:00:00")), HaltOutcome::NoHalt);
}

#[test]
fn test_crosses_highest_crossed_and_move_bps_are_exact_both_ways() {
    let r = rules();
    // 9.99% is not 10%; exactly 10% is; up counts like down.
    assert!(!crosses(900_100, CLOSE_PAISE, 10));
    assert!(crosses(900_000, CLOSE_PAISE, 10));
    assert!(crosses(1_100_000, CLOSE_PAISE, 10));
    assert!(!crosses(1_099_999, CLOSE_PAISE, 10));
    assert_eq!(r.highest_crossed(845_000, CLOSE_PAISE), 15);
    assert_eq!(r.highest_crossed(800_000, CLOSE_PAISE), 20);
    assert_eq!(r.highest_crossed(990_000, CLOSE_PAISE), 0);
    // No close, or a broken price, crosses nothing.
    assert!(!crosses(900_000, 0, 10));
    assert!(!crosses(0, CLOSE_PAISE, 10));
    assert_eq!(move_bps(900_000, CLOSE_PAISE), -1_000);
    assert_eq!(move_bps(1_080_000, CLOSE_PAISE), 800);
    assert_eq!(move_bps(5, 0), 0);
    assert_eq!(move_bps(i64::MAX, 1), i64::MAX);
}

#[test]
fn test_step_a_ten_percent_fall_halts_reopens_and_does_not_halt_twice() {
    let mut m = machine();
    let t0 = at("10:00:00");
    run(&mut m, t0 - 30, t0, |t| live(t, 950_000));
    assert_eq!(m.day().state, HaltState::Open);
    // The crossing alone only suspects.
    let ev = run(&mut m, t0, t0 + 5, |t| live(t, 900_000));
    assert_eq!(ev, vec![(t0, HaltState::Suspected)]);
    // Trades stop: halted 10 s after the last one.
    let last = t0 + 4;
    let ev = run(&mut m, t0 + 5, t0 + 30, |t| silent(t, last, 900_000));
    assert_eq!(ev, vec![(last + 10, HaltState::Halted)]);
    assert_eq!(m.day().windows[0].from, last + 1);
    assert_eq!(m.day().resume_at, Some(t0 + 2_700));
    assert_eq!(m.day().trading_from, Some(t0 + 3_600));
    // The auction prints one trade; that is not a market.
    let ev = run(&mut m, t0 + 30, t0 + 3_600, |t| silent(t, last, 900_000));
    assert_eq!(ev, vec![(t0 + 2_700, HaltState::Reopening)]);
    // Trading is back, still 11% down: open again, no second 10% halt.
    let ev = run(&mut m, t0 + 3_600, t0 + 3_700, |t| live(t, 890_000));
    assert_eq!(ev, vec![(t0 + 3_610, HaltState::NearHalt)]);
    assert_eq!(m.day().windows[0].to, Some(t0 + 3_600));
    // 15% is the next one, and it is before 13:00.
    let ev = run(&mut m, t0 + 3_700, t0 + 3_702, |t| live(t, 850_000));
    assert_eq!(ev, vec![(t0 + 3_700, HaltState::Suspected)]);
    let ev = run(&mut m, t0 + 3_702, t0 + 3_720, |t| {
        silent(t, t0 + 3_701, 850_000)
    });
    assert_eq!(ev.last().map(|e| e.1), Some(HaltState::Halted));
    assert_eq!(m.day().resume_at, Some(t0 + 3_700 + 105 * 60));
    assert_eq!(m.day().windows.len(), 2);
}

/// The index falls through 15% in the first seconds after a 10% halt and the
/// exchange stops again: that is a second halt, not a move already used up.
#[test]
fn test_step_a_second_level_crossed_just_after_the_restart_halts_again() {
    let mut m = machine();
    let t0 = at("10:00:00");
    run(&mut m, t0, t0 + 2, |t| live(t, 900_000));
    let back = t0 + 3_600;
    run(&mut m, t0 + 2, back, |t| silent(t, t0 + 1, 900_000));
    assert_eq!(m.day().state, HaltState::Reopening);
    run(&mut m, back, back + 6, |t| live(t, 890_000));
    run(&mut m, back + 6, back + 8, |t| live(t, 849_000));
    // Stopped again; the last trade still counts as live for five seconds.
    for t in back + 8..back + 60 {
        let _ = m.step(&silent(t, back + 7, 849_000), None);
        assert!(m.day().state.entry_refusal().is_some(), "{}", t - back);
    }
    assert_eq!(m.day().state, HaltState::Halted);
    assert_eq!(m.day().spent_percent, 15);
    assert_eq!(m.day().windows.len(), 2);
    assert!(m.day().trading_from > Some(back + 105 * 60));
}

/// Restarted while only suspecting: no trade seen yet is not "trading
/// stopped". The first trade times then decide.
#[test]
fn test_step_a_crossing_kept_over_a_restart_waits_for_a_trade_time() {
    let t0 = at("10:00:00");
    let mut m = machine();
    run(&mut m, t0, t0 + 5, |t| live(t, 890_000));
    assert_eq!(m.day().state, HaltState::Suspected);
    let again = || HaltMachine::new(Some(rules()), 8, Some(m.day().clone()));
    let blind = |t: i64| HaltInputs {
        now: t,
        ..HaltInputs::default()
    };
    // Trading went on: nothing halted.
    let mut on = again();
    run(&mut on, t0 + 60, t0 + 90, blind);
    run(&mut on, t0 + 90, t0 + 120, |t| live(t, 890_000));
    assert_eq!(on.day().state, HaltState::Suspected);
    assert!(on.day().windows.is_empty());
    // It had stopped: the old trade times say so at once.
    let mut off = again();
    run(&mut off, t0 + 60, t0 + 90, blind);
    run(&mut off, t0 + 90, t0 + 92, |t| silent(t, t0 + 4, 890_000));
    assert_eq!(off.day().state, HaltState::Halted);
    assert_eq!(off.day().windows[0].from, t0 + 5);
}

#[test]
fn test_step_a_twenty_percent_fall_closes_the_day_until_midnight() {
    let mut m = machine();
    let t0 = at("11:00:00");
    run(&mut m, t0, t0 + 2, |t| live(t, 800_000));
    run(&mut m, t0 + 2, t0 + 60, |t| silent(t, t0 + 1, 800_000));
    assert_eq!(m.day().state, HaltState::Closed);
    assert_eq!(m.day().trading_from, None);
    run(&mut m, at("15:00:00"), at("15:40:00"), |t| {
        silent(t, t0 + 1, 800_000)
    });
    assert_eq!(m.day().state, HaltState::Closed);
    let _ = m.step(&silent(DAY + 86_400, t0 + 1, 800_000), None);
    assert_eq!(m.day().state, HaltState::Unknown);
    assert!(m.day().windows.is_empty());
}

#[test]
fn test_step_a_late_ten_percent_fall_does_not_halt() {
    let mut m = machine();
    let t0 = at("14:45:00");
    run(&mut m, t0, t0 + 60, |t| live(t, 890_000));
    assert_eq!(m.day().state, HaltState::NearHalt);
    assert_eq!(m.day().spent_percent, 10);
    // 15% after 14:00 ends the day.
    run(&mut m, t0 + 60, t0 + 62, |t| live(t, 840_000));
    run(&mut m, t0 + 62, t0 + 90, |t| silent(t, t0 + 61, 840_000));
    assert_eq!(m.day().state, HaltState::Closed);
}

#[test]
fn test_step_a_bad_print_is_suspected_for_ten_seconds_only() {
    let mut m = machine();
    let t0 = at("10:00:00");
    run(&mut m, t0 - 20, t0, |t| live(t, 1_000_000));
    let ev = run(&mut m, t0, t0 + 30, |t| {
        live(t, if t == t0 { 880_000 } else { 1_000_000 })
    });
    assert_eq!(
        ev,
        vec![(t0, HaltState::Suspected), (t0 + 11, HaltState::Open)]
    );
    // An impossible price is not read at all.
    let ev = run(&mut m, t0 + 30, t0 + 31, |t| live(t, 100));
    assert_eq!(ev, vec![(t0 + 30, HaltState::Unknown)]);
}

#[test]
fn test_step_silence_alone_never_halts_and_is_reported_once() {
    let mut m = machine();
    let t0 = at("11:40:00");
    run(&mut m, t0 - 20, t0, |t| live(t, 1_000_000));
    let mut reports = 0;
    for t in t0..t0 + 3_600 {
        let s = m.step(&silent(t, t0 - 1, 1_000_000), None);
        reports += u32::from(s.quiet_started);
        assert_eq!(m.day().state, HaltState::Open);
    }
    assert_eq!(reports, 1);
    // The first minute after the open is the pre-open's quiet, not ours.
    let mut m = machine();
    for t in OPEN..OPEN + 60 {
        assert!(
            !m.step(&silent(t, OPEN - 480, 1_000_000), None)
                .quiet_started
        );
    }
}

#[test]
fn test_forget_quiet_reports_the_same_silence_again() {
    let mut m = machine();
    let t0 = at("11:40:00");
    run(&mut m, t0 - 20, t0, |t| live(t, 1_000_000));
    let mut reports = Vec::new();
    for t in t0..t0 + 300 {
        if m.step(&silent(t, t0 - 1, 1_000_000), None).quiet_started {
            reports.push(t - t0);
            if t < t0 + 100 {
                m.forget_quiet();
            }
        }
    }
    assert_eq!(reports, (59..=100).collect::<Vec<_>>());
}

#[test]
fn test_step_a_holiday_showing_yesterdays_trades_is_not_reported_quiet() {
    let mut m = machine();
    for t in at("10:00:00")..at("10:05:00") {
        let s = m.step(&silent(t, DAY - 86_400 + 50_000, 1_000_000), None);
        assert!(!s.quiet_started);
    }
}

#[test]
fn test_step_a_gap_open_past_the_level_waits_for_the_quiet_after_it() {
    // At 09:15:00 the last stock trade is the pre-open's 09:08.
    let mut m = machine();
    let pre_open = OPEN - 420;
    let ev = run(&mut m, OPEN, OPEN + 3, |t| silent(t, pre_open, 890_000));
    assert_eq!(ev, vec![(OPEN, HaltState::Suspected)]);
    // Trading starts a second or two later: no halt.
    run(&mut m, OPEN + 3, OPEN + 60, |t| live(t, 890_000));
    assert_eq!(m.day().state, HaltState::Suspected);
    assert!(m.day().windows.is_empty());
    // It never starts: halted ten seconds after the crossing.
    let mut m = machine();
    run(&mut m, OPEN, OPEN + 11, |t| silent(t, pre_open, 890_000));
    assert_eq!(m.day().state, HaltState::Halted);
}

#[test]
fn test_step_records_the_owners_clear_as_the_owners() {
    let mut m = machine();
    let t0 = at("10:00:00");
    run(&mut m, t0 - 5, t0, |t| live(t, 1_000_000));
    let halt = Some(HaltCommand::Halt { resume_at: None });
    let e = m.step(&live(t0, 1_000_000), halt).event.expect("event");
    assert_eq!(e.source, HaltSource::Operator);
    let e = m
        .step(&live(t0 + 1, 1_000_000), Some(HaltCommand::Clear))
        .event
        .expect("event");
    assert_eq!((e.state, e.source), (HaltState::Open, HaltSource::Operator));
    assert_eq!(m.day().source, HaltSource::Rule, "the rule watches again");
}

#[test]
fn test_step_trades_back_in_an_owners_halt_turns_the_feed_checks_on_again() {
    let mut m = machine();
    let sw = HaltSwitch::new();
    sw.set_effects(true, true);
    let t0 = at("11:00:00");
    run(&mut m, t0 - 600, t0, |t| live(t, 1_000_000));
    let halt = Some(HaltCommand::Halt { resume_at: None });
    // Marked while the last trades are still in: ten minutes of trading
    // BEFORE the stop do not count.
    assert!(!m.step(&live(t0, 1_000_000), halt).trades_back_started);
    run(&mut m, t0 + 1, t0 + 600, |t| silent(t, t0, 1_000_000));
    sw.publish(m.day(), t0 + 599);
    assert!(sw.pauses_silence_checks(t0 + 599));
    let mut started = 0;
    for t in t0 + 600..t0 + 700 {
        let s = m.step(&live(t, 1_000_000), None);
        started += i64::from(s.trades_back_started);
    }
    assert_eq!(started, 1, "said once");
    // The stop stands until the owner clears it, but nothing is hidden, not
    // even when the feed then dies.
    let _ = m.step(&silent(t0 + 800, t0 + 699, 1_000_000), None);
    sw.publish(m.day(), t0 + 800);
    assert_eq!(sw.state_at(t0 + 800), HaltState::Halted);
    assert_eq!(sw.trading_from(t0 + 800), None);
    assert!(!sw.pauses_silence_checks(t0 + 800));
    let _ = m.step(&live(t0 + 801, 1_000_000), Some(HaltCommand::Clear));
    assert!(!m.day().trades_back);
}

#[test]
fn test_step_only_options_frozen_is_not_a_halt() {
    // One of our sockets died in a crash: stocks still trade.
    let mut m = machine();
    let t0 = at("10:00:00");
    for t in t0..t0 + 300 {
        let mut i = live(t, 890_000);
        i.last_option_trade = t0;
        let _ = m.step(&i, None);
        assert_eq!(m.day().state, HaltState::Suspected);
    }
}

#[test]
fn test_step_the_feed_dying_with_the_crossing_still_halts() {
    let mut m = machine();
    let t0 = at("10:00:00");
    let _ = m.step(&live(t0, 890_000), None);
    let ev = run(&mut m, t0 + 1, t0 + 20, |t| HaltInputs {
        indices: [None, None],
        ..silent(t, t0, 1)
    });
    assert_eq!(ev, vec![(t0 + 10, HaltState::Halted)]);
}

#[test]
fn test_step_sensex_alone_can_halt() {
    let mut m = machine();
    let t0 = at("10:00:00");
    let sensex = |t: i64, price: i64, last: i64| HaltInputs {
        now: t,
        indices: [
            Some(IndexReading {
                price_paise: 901_000,
                close_paise: CLOSE_PAISE,
            }),
            Some(IndexReading {
                price_paise: price,
                close_paise: 8_000_000,
            }),
        ],
        last_stock_trade: last,
        last_option_trade: last,
    };
    let e = m
        .step(&sensex(t0, 7_200_000, t0), None)
        .event
        .expect("event");
    assert_eq!(
        (e.state, e.index, e.percent),
        (HaltState::Suspected, Some(1), 10)
    );
    run(&mut m, t0 + 1, t0 + 20, |t| sensex(t, 7_200_000, t0));
    assert_eq!(m.day().state, HaltState::Halted);
}

#[test]
fn test_step_with_no_rules_or_no_close_stays_unknown() {
    let mut m = HaltMachine::new(None, 8, None);
    run(&mut m, OPEN, OPEN + 100, |t| live(t, 700_000));
    assert_eq!(m.day().state, HaltState::Unknown);
    let mut m = machine();
    run(&mut m, OPEN, OPEN + 100, |t| {
        let mut i = live(t, 900_000);
        i.indices[0] = Some(IndexReading {
            price_paise: 900_000,
            close_paise: 0,
        });
        i
    });
    assert_eq!(m.day().state, HaltState::Unknown);
}

/// The 24 Feb 2021 exchange outage: no index fall, so only the owner can say
/// so. Times from brutex `opt_pos/src/secs.rs` (`halt_der`): 11:40:00 to
/// 15:45:00.
#[test]
fn test_drill_2021_02_24_outage_is_the_owners_to_mark() {
    let mut m = machine();
    let (from, back) = (at("11:40:00"), at("15:45:00"));
    run(&mut m, from - 60, from, |t| live(t, 1_000_000));
    let mark = from + 600;
    run(&mut m, from, mark, |t| silent(t, from - 1, 1_000_000));
    assert_eq!(m.day().state, HaltState::Open);
    let s = m.step(
        &silent(mark, from - 1, 1_000_000),
        Some(HaltCommand::Halt { resume_at: None }),
    );
    let e = s.event.expect("event");
    assert_eq!(
        (e.state, e.source),
        (HaltState::Halted, HaltSource::Operator)
    );
    // The window starts where trading really stopped, not where it was typed.
    assert_eq!(e.halted_from, Some(from));
    // The exchange then names a time, and trading is back at it.
    let _ = m.step(
        &silent(back - 600, from - 1, 1_000_000),
        Some(HaltCommand::Halt {
            resume_at: Some(back),
        }),
    );
    assert_eq!(m.day().windows.len(), 1);
    run(&mut m, back - 599, back, |t| silent(t, from - 1, 1_000_000));
    assert_eq!(m.day().state, HaltState::Halted);
    run(&mut m, back, back + 30, |t| live(t, 1_000_000));
    assert_eq!(m.day().state, HaltState::Open);
    assert_eq!(
        m.day().windows,
        vec![HaltWindow {
            from,
            to: Some(back)
        }]
    );
}

/// The two March 2020 halts. The windows are brutex's own (`halt_der`, the
/// first and last seconds of the option tape); its charter calls the exact
/// exchange times UNVERIFIED, so this drills the machine on their shape.
#[test]
fn test_drill_march_2020_halts() {
    for (stop, back) in [("09:21:45", "10:21:00"), ("09:58:01", "10:57:00")] {
        let (stop, back) = (at(stop), at(back));
        let mut m = machine();
        run(&mut m, stop - 60, stop - 5, |t| live(t, 920_000));
        run(&mut m, stop - 5, stop, |t| live(t, 899_000));
        run(&mut m, stop, back, |t| silent(t, stop - 1, 899_000));
        assert!(
            m.day().state.entry_refusal().is_some(),
            "refused until trades are back"
        );
        assert_eq!(m.day().windows.len(), 1);
        run(&mut m, back, back + 120, |t| live(t, 905_000));
        assert!(m.day().state.entry_refusal().is_none());
        let w = m.day().windows[0];
        assert_eq!((w.from, w.to), (stop, Some(back)));
    }
}

#[test]
fn test_step_clear_uses_up_the_level() {
    let mut m = machine();
    let t0 = at("10:00:00");
    // A wrong previous close: suspected all day, the owner clears it.
    run(&mut m, t0, t0 + 100, |t| live(t, 890_000));
    assert_eq!(m.day().state, HaltState::Suspected);
    let _ = m.step(&live(t0 + 100, 890_000), Some(HaltCommand::Clear));
    assert_eq!(m.day().state, HaltState::NearHalt);
    run(&mut m, t0 + 101, t0 + 200, |t| live(t, 890_000));
    assert_eq!(m.day().state, HaltState::NearHalt);
    assert!(m.day().windows.is_empty());
    // The owner's stop is not ended by trades alone.
    let _ = m.step(&live(t0 + 200, 1_000_000), Some(HaltCommand::CloseForDay));
    run(&mut m, t0 + 201, t0 + 400, |t| live(t, 1_000_000));
    assert_eq!(m.day().state, HaltState::Closed);
}

#[test]
fn test_new_restores_a_halt_after_a_restart() {
    let mut m = machine();
    let t0 = at("10:00:00");
    run(&mut m, t0, t0 + 2, |t| live(t, 900_000));
    run(&mut m, t0 + 2, t0 + 30, |t| silent(t, t0 + 1, 900_000));
    let saved = serde_json::to_string(m.day()).expect("json");
    let day: HaltDay = serde_json::from_str(&saved).expect("back");
    assert_eq!(&day, m.day());
    let mut again = HaltMachine::new(Some(rules()), 8, Some(day.clone()));
    // Booted with nothing seen yet.
    let blind = |t: i64| HaltInputs {
        now: t,
        ..HaltInputs::default()
    };
    run(&mut again, t0 + 200, t0 + 260, blind);
    assert_eq!(again.day().state, HaltState::Halted);
    assert_eq!(again.day().resume_at, Some(t0 + 2_700));
    // Yesterday's file is dropped.
    let mut next = HaltMachine::new(Some(rules()), 8, Some(day));
    let _ = next.step(&blind(DAY + 86_400 + 36_000), None);
    assert!(next.day().windows.is_empty());
}

#[test]
fn test_code_label_and_entry_refusal_cover_every_state() {
    for s in HaltState::ALL {
        assert_eq!(HaltState::from_code(s.code()), s);
        assert!(!s.label().is_empty());
        let open = matches!(s, HaltState::Open | HaltState::NearHalt);
        assert_eq!(s.entry_refusal().is_none(), open, "{s:?}");
    }
    assert_eq!(HaltState::from_code(0), HaltState::Unknown);
    assert_eq!(HaltSource::Operator.label(), "operator");
}

fn halted_day() -> HaltDay {
    HaltDay {
        state: HaltState::Halted,
        trading_from: Some(OPEN + 3_600),
        resume_at: Some(OPEN + 2_700),
        windows: vec![
            HaltWindow {
                from: OPEN + 60,
                to: Some(OPEN + 120),
            },
            HaltWindow {
                from: OPEN + 600,
                to: None,
            },
        ],
        ..HaltDay::new(DAY / 86_400)
    }
}

#[test]
fn test_publish_is_fresh_state_at_trading_from_touches_halt_and_halt_windows() {
    let s = HaltSwitch::new();
    let now = OPEN + 700;
    assert_eq!(s.state_at(now), HaltState::Unknown, "never published");
    let day = halted_day();
    s.publish(&day, now);
    assert!(s.is_fresh(now));
    assert_eq!(s.state_at(now), HaltState::Halted);
    assert_eq!(s.trading_from(now), Some(OPEN + 3_600));
    assert_eq!(s.halt_windows(day.day).collect::<Vec<_>>(), day.windows);
    // End not included, on both sides.
    assert!(!s.touches_halt(OPEN, OPEN + 60));
    assert!(s.touches_halt(OPEN, OPEN + 61));
    assert!(!s.touches_halt(OPEN + 120, OPEN + 180));
    assert!(s.touches_halt(OPEN + 9_000, OPEN + 9_060), "still open");
    // A stopped watcher and another day both read unknown.
    assert_eq!(s.state_at(now + WATCHER_STALE_SECS + 1), HaltState::Unknown);
    s.publish(&day, now + 86_400);
    assert_eq!(s.state_at(now + 86_400), HaltState::Unknown);
    assert_eq!(s.halt_windows(day.day + 1).count(), 0);
}

#[test]
fn test_overlaps_does_not_count_either_end() {
    let w = HaltWindow {
        from: 100,
        to: Some(200),
    };
    assert!(!w.overlaps(40, 100) && !w.overlaps(200, 260));
    assert!(w.overlaps(40, 101) && w.overlaps(199, 260) && w.overlaps(120, 130));
    assert!(
        HaltWindow {
            from: 100,
            to: None
        }
        .overlaps(900, 960)
    );
}

#[test]
fn test_set_effects_guards_orders_and_entry_refusal() {
    let s = HaltSwitch::new();
    let now = OPEN + 700;
    s.publish(&halted_day(), now);
    assert!(!s.guards_orders());
    assert_eq!(s.entry_refusal(now, now - 60, now), None, "guard off");
    s.set_effects(true, false);
    assert!(s.guards_orders());
    assert_eq!(s.entry_refusal(now, now - 60, now), Some(REASON_HALTED));
    let open = HaltDay {
        state: HaltState::Open,
        ..halted_day()
    };
    s.publish(&open, now);
    assert_eq!(
        s.entry_refusal(now, OPEN + 60, OPEN + 120),
        Some(REASON_HALT_CANDLE)
    );
    assert_eq!(s.entry_refusal(now, OPEN + 120, OPEN + 180), None);
    assert!(!s.pauses_silence_checks(now));
}

#[test]
fn test_pauses_silence_checks_ends_after_the_expected_restart() {
    let s = HaltSwitch::new();
    let now = OPEN + 700;
    s.publish(&halted_day(), now);
    assert!(!s.pauses_silence_checks(now), "off by default");
    s.set_effects(false, true);
    assert!(s.pauses_silence_checks(now));
    let late = OPEN + 3_600 + CHECK_PAUSE_GRACE_SECS;
    s.publish(&halted_day(), late - 1);
    assert!(s.pauses_silence_checks(late - 1));
    assert!(!s.pauses_silence_checks(late), "ticks never came back");
    // Suspected and unknown may be our own wire.
    for state in [HaltState::Suspected, HaltState::Unknown, HaltState::Open] {
        s.publish(
            &HaltDay {
                state,
                ..halted_day()
            },
            now,
        );
        assert!(!s.pauses_silence_checks(now), "{state:?}");
    }
}

#[test]
fn test_leave_command_needs_a_running_watcher_and_take_command_empties_it() {
    let s = HaltSwitch::new();
    assert!(!s.leave_command(HaltCommand::Clear, OPEN));
    s.publish(&halted_day(), OPEN);
    assert!(s.leave_command(HaltCommand::CloseForDay, OPEN));
    assert_eq!(s.take_command(), Some(HaltCommand::CloseForDay));
    assert_eq!(s.take_command(), None);
}

proptest! {
    /// Whatever the feed says, windows stay ordered and apart, the day keeps
    /// at most the slots the switch has, and a market whose stocks and options
    /// both went quiet after a crossing is never open to entries.
    #[test]
    fn proptest_step_keeps_windows_ordered_and_a_quiet_crash_shut(
        start in 0_i64..86_000,
        seconds in proptest::collection::vec(
            (700_000_i64..1_300_000, any::<bool>(), any::<bool>(), 0_u8..40, 1_i64..30),
            1..200,
        ),
    ) {
        let mut m = machine();
        let mut now = DAY + start;
        let (mut stock, mut option) = (0, 0);
        for (price, s, o, cmd, dt) in seconds {
            now += dt;
            if s { stock = now; }
            if o { option = now; }
            let inp = HaltInputs {
                now,
                indices: nifty(price),
                last_stock_trade: stock,
                last_option_trade: option,
            };
            let command = match cmd {
                0 => Some(HaltCommand::Clear),
                1 => Some(HaltCommand::CloseForDay),
                2 => Some(HaltCommand::Halt { resume_at: Some(now + 100) }),
                3 => Some(HaltCommand::Halt { resume_at: None }),
                _ => None,
            };
            let spent_before = m.day().spent_percent;
            let _ = m.step(&inp, command);
            let d = m.day();
            prop_assert!(d.windows.len() <= MAX_HALT_WINDOWS);
            for w in d.windows.windows(2) {
                prop_assert!(w[0].to.is_some_and(|t| t >= w[0].from && t <= w[1].from));
            }
            if matches!(d.state, HaltState::Halted | HaltState::Closed | HaltState::Reopening) {
                prop_assert!(d.windows.last().is_some_and(|w| w.to.is_none()));
            } else if let Some(w) = d.windows.last() {
                prop_assert!(w.to.is_some());
            }
            // A fresh level crossed inside the session is never "open", unless
            // the table says that level no longer stops trading.
            let level = rules().highest_crossed(price, CLOSE_PAISE);
            if command.is_none() && in_watch(now) && level > spent_before.max(d.spent_percent) {
                prop_assert!(d.state.entry_refusal().is_some());
            }
            // The switch says what the machine says.
            let sw = HaltSwitch::new();
            sw.set_effects(true, true);
            sw.publish(d, now);
            prop_assert_eq!(sw.state_at(now), d.state);
            prop_assert_eq!(sw.halt_windows(d.day).count(), d.windows.len());
        }
    }

    /// Up and down are the same rule.
    #[test]
    fn proptest_crosses_is_symmetric(close in 1_i64..100_000_000, moved in 0_i64..50_000_000, pct in 1_u32..50) {
        prop_assume!(close > moved);
        prop_assert_eq!(crosses(close - moved, close, pct), crosses(close + moved, close, pct));
    }
}

/// A switch nobody has started knows nothing and asks for no pause.
#[test]
fn test_a_default_switch_is_not_watching() {
    let s = HaltSwitch::default();
    assert!(!s.is_fresh(1_798_000_000));
    assert!(!s.pauses_silence_checks(1_798_000_000));
    assert!(!s.guards_orders());
}

#[test]
fn test_wave42_halt_switch_snapshot_consistent_ordering_and_midnight_clamp() {
    // C1: verify source-level Acquire ordering (`beat` loaded before `word`,
    // single `word` load per snapshot) matching `publish`'s Release order.
    let src = include_str!("market_halt.rs");
    let snap_fn = src
        .split_once("fn snapshot(&self, now: i64) -> SwitchSnapshot {")
        .and_then(|(_, rest)| rest.split_once("pub fn is_fresh("))
        .map(|(body, _)| body)
        .expect("HaltSwitch::snapshot must exist");
    let beat_pos = snap_fn
        .find("self.beat.load(Ordering::Acquire)")
        .expect("beat Acquire load");
    let word_pos = snap_fn
        .find("self.word.load(Ordering::Acquire)")
        .expect("word Acquire load");
    assert!(
        beat_pos < word_pos,
        "snapshot must load beat (Acquire) BEFORE word (Acquire)"
    );
    assert_eq!(
        snap_fn.matches("self.word.load(").count(),
        1,
        "snapshot must load word exactly once"
    );

    // H3: midnight and cross-day `trading_from` and `w.to` clamp to `DAY + 86_400`
    // instead of wrapping 24h into the past via `rem_euclid`.
    let sw = HaltSwitch::new();
    sw.set_effects(true, true);
    let late_now = DAY + 86_350;
    let cross_day = HaltDay {
        state: HaltState::Halted,
        trading_from: Some(DAY + 86_400 + 1_800), // next day 00:30 IST
        resume_at: Some(DAY + 86_400 + 900),
        windows: vec![
            HaltWindow {
                from: DAY + 85_000,
                to: Some(DAY + 86_400), // exact midnight end-of-day
            },
            HaltWindow {
                from: DAY + 86_100,
                to: Some(DAY + 86_400 + 1_800), // cross-day close
            },
            HaltWindow {
                from: DAY - 120, // before day start clamps to 0
                to: Some(DAY - 60),
            },
        ],
        ..HaltDay::new(DAY / SECS_PER_DAY)
    };
    sw.publish(&cross_day, late_now);

    assert_eq!(sw.state_at(late_now), HaltState::Halted);
    assert_eq!(
        sw.trading_from(late_now),
        Some(DAY + SECS_PER_DAY),
        "cross-day trading_from must clamp to end-of-day instead of wrapping to 00:30 today"
    );
    assert!(
        sw.pauses_silence_checks(late_now),
        "clamped trading_from must keep silence checks paused near midnight"
    );
    let windows: Vec<HaltWindow> = sw.halt_windows(cross_day.day).collect();
    assert_eq!(
        windows,
        vec![
            HaltWindow {
                from: DAY + 85_000,
                to: Some(DAY + SECS_PER_DAY),
            },
            HaltWindow {
                from: DAY + 86_100,
                to: Some(DAY + SECS_PER_DAY),
            },
            HaltWindow {
                from: DAY,
                to: Some(DAY + 1),
            },
        ]
    );
    // Exact midnight `trading_from` also stays `Some(DAY + 86_400)`, not `None`.
    let exact_midnight = HaltDay {
        trading_from: Some(DAY + SECS_PER_DAY),
        ..cross_day
    };
    sw.publish(&exact_midnight, late_now);
    assert_eq!(sw.trading_from(late_now), Some(DAY + SECS_PER_DAY));
}

#[test]
fn test_wave42_h1_backward_clock_guards_is_fresh_trading_now_and_midnight_rollover() {
    // 1) HaltSwitch::is_fresh and snapshot guard backward clock skew > WATCHER_STALE_SECS.
    let sw = HaltSwitch::new();
    sw.set_effects(true, true);
    let beat = OPEN + 1_000;
    sw.publish(&halted_day(), beat);
    assert!(sw.is_fresh(beat - WATCHER_STALE_SECS));
    assert!(sw.is_fresh(beat + WATCHER_STALE_SECS));
    assert!(!sw.is_fresh(beat - WATCHER_STALE_SECS - 1));
    assert!(!sw.is_fresh(beat + WATCHER_STALE_SECS + 1));
    assert_eq!(
        sw.state_at(beat - WATCHER_STALE_SECS - 1),
        HaltState::Unknown
    );
    assert_eq!(sw.trading_from(beat - WATCHER_STALE_SECS - 1), None);
    assert_eq!(
        sw.entry_refusal(beat - WATCHER_STALE_SECS - 1, OPEN, OPEN + 60),
        Some(REASON_HALT_UNKNOWN)
    );
    assert!(!sw.pauses_silence_checks(beat - WATCHER_STALE_SECS - 1));

    // 2) trading_now rejects backward clock steps exceeding 5s skew.
    let t = OPEN + 500;
    assert!(trading_now(&HaltInputs {
        now: t,
        indices: nifty(1_000_000),
        last_stock_trade: t + 5,
        last_option_trade: t - TRADING_LIVE_SECS,
    }));
    assert!(!trading_now(&HaltInputs {
        now: t,
        indices: nifty(1_000_000),
        last_stock_trade: t + 6,
        last_option_trade: t,
    }));
    assert!(!trading_now(&HaltInputs {
        now: t,
        indices: nifty(1_000_000),
        last_stock_trade: t,
        last_option_trade: t + 3_600,
    }));

    // 3) HaltMachine::step does NOT wipe active halt / spent_percent on a
    // backward midnight step (`day < self.day.day`), but DOES roll on `day > self.day.day`.
    let mut m = machine();
    let t0 = at("10:00:00");
    run(&mut m, t0, t0 + 2, |ts| live(ts, 900_000));
    run(&mut m, t0 + 2, t0 + 20, |ts| silent(ts, t0 + 1, 900_000));
    assert_eq!(m.day().state, HaltState::Halted);
    assert_eq!(m.day().spent_percent, 10);
    assert_eq!(m.day().windows.len(), 1);
    let prev_day_ts = DAY - 1; // 23:59:59 of the previous day
    let _ = m.step(&silent(prev_day_ts, t0 + 1, 900_000), None);
    assert_eq!(
        m.day().state,
        HaltState::Halted,
        "backward midnight step must preserve active halt"
    );
    assert_eq!(m.day().spent_percent, 10);
    assert_eq!(m.day().windows.len(), 1);
    assert_eq!(m.day().day, DAY / SECS_PER_DAY);
    // Moving forward into the next day still rolls over cleanly.
    let _ = m.step(&silent(DAY + SECS_PER_DAY, t0 + 1, 900_000), None);
    assert_eq!(m.day().day, DAY / SECS_PER_DAY + 1);
    assert_eq!(m.day().state, HaltState::Unknown);
    assert_eq!(m.day().spent_percent, 0);
    assert!(m.day().windows.is_empty());
}

#[test]
fn test_wave42_h2_post_close_suspected_clear_and_calendar_special_windows() {
    // 1) A bad print at 15:29:55 (15%-tier crossing, RestOfDay under SEBI rules)
    // that recovers at 15:29:56 continues clearing during 15:30-15:45
    // (`TICK_PERSIST_END_SECS_OF_DAY_IST`) instead of freezing in `Suspected`.
    let mut m = machine();
    let t_before = at("15:29:40");
    run(&mut m, t_before, at("15:29:55"), |t| live(t, 1_000_000));
    assert_eq!(m.day().state, HaltState::Open);
    let _ = m.step(&live(at("15:29:55"), 840_000), None);
    assert_eq!(m.day().state, HaltState::Suspected);
    let ev = run(&mut m, at("15:29:56"), at("15:30:15"), |t| {
        live(t, 1_000_000)
    });
    assert_eq!(
        ev,
        vec![(at("15:30:06"), HaltState::Open)],
        "Suspected must clear during the 15:30-15:45 post-close tail"
    );
    assert_eq!(m.day().state, HaltState::Open);

    // A crossing that stays beyond the level after 15:30 with post-close silence
    // must NOT clear falsely and must NOT fabricate a post-close halt.
    let mut m2 = machine();
    run(&mut m2, t_before, at("15:29:55"), |t| live(t, 1_000_000));
    let _ = m2.step(&live(at("15:29:55"), 840_000), None);
    assert_eq!(m2.day().state, HaltState::Suspected);
    run(&mut m2, at("15:29:56"), at("15:30:20"), |t| {
        silent(t, at("15:29:55"), 840_000)
    });
    assert_eq!(m2.day().state, HaltState::Suspected);
    assert!(m2.day().windows.is_empty());

    // 2) Calendar special/Muhurat and two-part drill windows.
    use crate::config::{MuhuratTradingEntry, TradingConfig};
    use crate::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};
    use crate::trading_calendar::TradingCalendar;
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-05-16".to_owned(),
                name: "Drill".to_owned(),
                session_start_ist: "09:15".to_owned(),
                session_end_ist: "12:30".to_owned(),
            },
            MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Muhurat".to_owned(),
                session_start_ist: "18:00".to_owned(),
                session_end_ist: "19:15".to_owned(),
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let special = SpecialSessionsConfig {
        days: vec![SpecialDayEntry {
            date: "2026-05-16".to_owned(),
            kind: SpecialDayKind::Drill,
            circular: "NSE/TEST/W42".to_owned(),
            break_start_ist: "10:00".to_owned(),
            break_end_ist: "11:30".to_owned(),
        }],
        ..SpecialSessionsConfig::default()
    };
    let cal = TradingCalendar::from_config(&cfg)
        .and_then(|c| c.with_special_days(&special))
        .expect("calendar");
    let ist_secs = |y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32| {
        chrono::NaiveDate::from_ymd_opt(y, mo, d)
            .and_then(|dt| dt.and_hms_opt(h, mi, s))
            .expect("time")
            .and_utc()
            .timestamp()
    };

    // Evening Muhurat (18:00-19:15): watched during 18:00-19:15, not at 10:00.
    let mut m_muh = machine();
    let morning = ist_secs(2026, 11, 8, 10, 0, 0);
    let _ = m_muh.step_with_calendar(&live(morning, 1_000_000), None, &cal);
    assert_eq!(m_muh.day().state, HaltState::Unknown);
    let evening = ist_secs(2026, 11, 8, 18, 15, 0);
    let _ = m_muh.step_with_calendar(&live(evening, 1_000_000), None, &cal);
    assert_eq!(m_muh.day().state, HaltState::Open);

    // Two-part drill (09:15-10:00, break 10:00-11:30, 11:30-12:30):
    // quiet during the break must NOT trigger `quiet_started`.
    let mut m_drill = machine();
    let part1_end = ist_secs(2026, 5, 16, 9, 59, 59);
    let _ = m_drill.step_with_calendar(&live(part1_end, 1_000_000), None, &cal);
    assert_eq!(m_drill.day().state, HaltState::Open);
    for off in 1..=120 {
        let s =
            m_drill.step_with_calendar(&silent(part1_end + off, part1_end, 1_000_000), None, &cal);
        assert!(
            !s.quiet_started,
            "drill break must not report quiet_started at +{off}s"
        );
    }
    assert!(in_watch_with(ist_secs(2026, 5, 16, 11, 30, 0), Some(&cal)));
    assert!(!in_watch_with(ist_secs(2026, 5, 16, 12, 30, 0), Some(&cal)));
}

#[test]
fn test_wave42_m1_ninth_halt_window_does_not_trigger_instant_trades_back() {
    let mut m = machine();
    let mut t = at("09:20:00");
    // Fill all MAX_HALT_WINDOWS (8) halt/clear cycles.
    for _ in 0..MAX_HALT_WINDOWS {
        let _ = m.step(
            &live(t, 1_000_000),
            Some(HaltCommand::Halt { resume_at: None }),
        );
        t += 10;
        let _ = m.step(&live(t, 1_000_000), Some(HaltCommand::Clear));
        t += 10;
    }
    assert_eq!(m.day().windows.len(), MAX_HALT_WINDOWS);
    assert!(m.day().windows.last().is_some_and(|w| w.to.is_some()));

    // Trade continuously for 10 minutes so `trading_since` is far in the past.
    let start_live = t;
    for ts in start_live..start_live + 600 {
        let _ = m.step(&live(ts, 1_000_000), None);
    }
    let ninth_at = start_live + 600;

    // 9th halt while trading is active: `trades_back` must NOT trigger instantly.
    let step0 = m.step(
        &live(ninth_at, 1_000_000),
        Some(HaltCommand::Halt { resume_at: None }),
    );
    assert_eq!(m.day().windows.len(), MAX_HALT_WINDOWS);
    assert!(
        !m.day().trades_back,
        "9th halt must not read stale last.from"
    );
    assert!(!step0.trades_back_started);

    // Stay false for 59 seconds, then turn true at exactly EARLY_RESUME_TRADING_SECS.
    for offset in 1..EARLY_RESUME_TRADING_SECS {
        let s = m.step(&live(ninth_at + offset, 1_000_000), None);
        assert!(
            !m.day().trades_back && !s.trades_back_started,
            "too early at +{offset}s"
        );
    }
    let s_done = m.step(&live(ninth_at + EARLY_RESUME_TRADING_SECS, 1_000_000), None);
    assert!(m.day().trades_back && s_done.trades_back_started);
}

#[test]
fn test_wave42_adversarial_regular_day_evening_muhurat_clears_suspected_at_1916() {
    use crate::config::{MuhuratTradingEntry, TradingConfig};
    use crate::trading_calendar::TradingCalendar;

    // Wed 2026-11-11: regular trading day (NOT in nse_holidays) that ALSO hosts
    // an evening Muhurat session (18:00-19:15 IST), so `own_session_secs` is None.
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![MuhuratTradingEntry {
            date: "2026-11-11".to_owned(),
            name: "Weekday Evening Muhurat".to_owned(),
            session_start_ist: "18:00".to_owned(),
            session_end_ist: "19:15".to_owned(),
        }],
        nse_mock_trading_dates: vec![],
    };
    let cal = TradingCalendar::from_config(&cfg).expect("calendar");
    let date = chrono::NaiveDate::from_ymd_opt(2026, 11, 11).expect("date");
    assert!(cal.is_trading_day(date));
    assert_eq!(cal.own_session_secs(date), None);
    assert_eq!(
        cal.muhurat_session_secs(date),
        Some((18 * 3_600, 19 * 3_600 + 15 * 60))
    );

    let ist_secs = |h: u32, mi: u32, s: u32| {
        date.and_hms_opt(h, mi, s)
            .expect("time")
            .and_utc()
            .timestamp()
    };

    // Both the regular post-close tail (15:30-15:45) and the evening Muhurat
    // post-close tail (19:15-19:30) are valid suspect-clear windows.
    assert!(in_suspect_clear_window(ist_secs(15, 30, 0), Some(&cal)));
    assert!(!in_suspect_clear_window(ist_secs(15, 45, 0), Some(&cal)));
    assert!(!in_suspect_clear_window(ist_secs(19, 14, 59), Some(&cal)));
    assert!(in_suspect_clear_window(ist_secs(19, 15, 0), Some(&cal)));
    assert!(in_suspect_clear_window(ist_secs(19, 16, 0), Some(&cal)));
    assert!(in_suspect_clear_window(ist_secs(19, 29, 59), Some(&cal)));
    assert!(!in_suspect_clear_window(ist_secs(19, 30, 0), Some(&cal)));

    // End-to-end HaltMachine: a Suspected crossing carried into the evening
    // Muhurat close clears cleanly at 19:16:00 once trading recovers for 10s.
    let mut m = machine();
    for t in ist_secs(15, 29, 40)..ist_secs(15, 29, 55) {
        let _ = m.step_with_calendar(&live(t, 1_000_000), None, &cal);
    }
    assert_eq!(m.day().state, HaltState::Open);

    let crossing_t = ist_secs(15, 29, 55);
    let _ = m.step_with_calendar(&live(crossing_t, 840_000), None, &cal);
    assert_eq!(m.day().state, HaltState::Suspected);

    // Stay crossed across post-close silence and into the end of evening Muhurat.
    for t in ist_secs(15, 29, 56)..=ist_secs(15, 30, 20) {
        let _ = m.step_with_calendar(&silent(t, crossing_t, 840_000), None, &cal);
    }
    assert_eq!(m.day().state, HaltState::Suspected);

    for t in ist_secs(19, 14, 55)..=ist_secs(19, 14, 59) {
        assert!(in_watch_with(t, Some(&cal)));
        let _ = m.step_with_calendar(&live(t, 840_000), None, &cal);
    }
    assert_eq!(m.day().state, HaltState::Suspected);

    // After 19:15:00 watch closes, recovery over 19:15:50..=19:16:00 clears Suspected at 19:16:00.
    let mut cleared_at = None;
    for t in ist_secs(19, 15, 50)..=ist_secs(19, 16, 0) {
        assert!(!in_watch_with(t, Some(&cal)));
        let step = m.step_with_calendar(&live(t, 1_000_000), None, &cal);
        if let Some(ev) = step.event {
            cleared_at = Some((ev.at, ev.state));
        }
    }
    assert_eq!(
        cleared_at,
        Some((ist_secs(19, 16, 0), HaltState::Open)),
        "Suspected must clear at 19:16:00 during the evening Muhurat tail"
    );
    assert_eq!(m.day().state, HaltState::Open);
}

#[test]
fn test_wave42_own_session_suspect_clear_window_bounds_and_recovery() {
    use crate::config::{MuhuratTradingEntry, TradingConfig};
    use crate::trading_calendar::TradingCalendar;

    // Weekend Muhurat / drill dates have `own_session_secs == Some((start, end))`,
    // exercising the `own_session_for` branch of `in_suspect_clear_window`.
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![],
        muhurat_trading_dates: vec![
            MuhuratTradingEntry {
                date: "2026-05-16".to_owned(), // Saturday drill
                name: "Saturday Drill".to_owned(),
                session_start_ist: "09:15".to_owned(),
                session_end_ist: "12:30".to_owned(),
            },
            MuhuratTradingEntry {
                date: "2026-11-08".to_owned(), // Diwali Sunday Muhurat
                name: "Diwali Sunday Muhurat".to_owned(),
                session_start_ist: "18:00".to_owned(),
                session_end_ist: "19:15".to_owned(),
            },
            MuhuratTradingEntry {
                date: "2026-11-15".to_owned(), // Late Sunday session testing midnight clamp
                name: "Late Sunday Session".to_owned(),
                session_start_ist: "22:00".to_owned(),
                session_end_ist: "23:55".to_owned(),
            },
        ],
        nse_mock_trading_dates: vec![],
    };
    let cal = TradingCalendar::from_config(&cfg).expect("calendar");
    let ist_secs = |y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32| {
        chrono::NaiveDate::from_ymd_opt(y, mo, d)
            .and_then(|dt| dt.and_hms_opt(h, mi, s))
            .expect("time")
            .and_utc()
            .timestamp()
    };

    // Sunday Muhurat (18:00-19:15): only 19:15..19:30 is the suspect-clear tail,
    // NOT ordinary 15:30..15:45.
    assert!(!in_suspect_clear_window(
        ist_secs(2026, 11, 8, 15, 35, 0),
        Some(&cal)
    ));
    assert!(!in_suspect_clear_window(
        ist_secs(2026, 11, 8, 19, 14, 59),
        Some(&cal)
    ));
    assert!(in_suspect_clear_window(
        ist_secs(2026, 11, 8, 19, 15, 0),
        Some(&cal)
    ));
    assert!(in_suspect_clear_window(
        ist_secs(2026, 11, 8, 19, 29, 59),
        Some(&cal)
    ));
    assert!(!in_suspect_clear_window(
        ist_secs(2026, 11, 8, 19, 30, 0),
        Some(&cal)
    ));

    // Saturday drill (09:15-12:30): clear tail is 12:30..12:45.
    assert!(!in_suspect_clear_window(
        ist_secs(2026, 5, 16, 12, 29, 59),
        Some(&cal)
    ));
    assert!(in_suspect_clear_window(
        ist_secs(2026, 5, 16, 12, 30, 0),
        Some(&cal)
    ));
    assert!(in_suspect_clear_window(
        ist_secs(2026, 5, 16, 12, 44, 59),
        Some(&cal)
    ));
    assert!(!in_suspect_clear_window(
        ist_secs(2026, 5, 16, 12, 45, 0),
        Some(&cal)
    ));

    // Late Sunday session (22:00-23:55): tail clamps cleanly at SECS_PER_DAY.
    assert!(!in_suspect_clear_window(
        ist_secs(2026, 11, 15, 23, 54, 59),
        Some(&cal)
    ));
    assert!(in_suspect_clear_window(
        ist_secs(2026, 11, 15, 23, 55, 0),
        Some(&cal)
    ));
    assert!(in_suspect_clear_window(
        ist_secs(2026, 11, 15, 23, 59, 59),
        Some(&cal)
    ));

    // End-to-end HaltMachine on Saturday drill (09:15-12:30, inside SEBI rule hours):
    // bad print at 12:29:55 recovers and clears Suspected -> Open inside the 12:30..12:45
    // own-session post-close tail.
    let mut m = machine();
    for t in ist_secs(2026, 5, 16, 12, 29, 40)..ist_secs(2026, 5, 16, 12, 29, 55) {
        let _ = m.step_with_calendar(&live(t, 1_000_000), None, &cal);
    }
    assert_eq!(m.day().state, HaltState::Open);
    let _ = m.step_with_calendar(
        &live(ist_secs(2026, 5, 16, 12, 29, 55), 840_000),
        None,
        &cal,
    );
    assert_eq!(m.day().state, HaltState::Suspected);

    let mut cleared = None;
    for t in ist_secs(2026, 5, 16, 12, 29, 56)..=ist_secs(2026, 5, 16, 12, 30, 15) {
        let step = m.step_with_calendar(&live(t, 1_000_000), None, &cal);
        if let Some(ev) = step.event {
            cleared = Some((ev.at, ev.state));
        }
    }
    assert_eq!(
        cleared,
        Some((ist_secs(2026, 5, 16, 12, 30, 6), HaltState::Open)),
        "Suspected must clear during own-session post-close tail"
    );
    assert_eq!(m.day().state, HaltState::Open);
}
