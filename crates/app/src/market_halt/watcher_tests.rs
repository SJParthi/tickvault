//! Tests for the halt watcher's own parts; the state rules are tested in
//! `tickvault_common::market_halt`.

use super::*;
use tickvault_common::market_halt::HaltRuleConfig;
use tickvault_common::tick_types::ParsedTick;

const DAY: i64 = 20_500 * 86_400;
const T0: i64 = DAY + 36_000;
const IST: i64 = 19_800;

/// Test-only table: one level that halts for an hour, all day.
fn rules() -> HaltRules {
    HaltRules::from_config(&MarketHaltConfig {
        rules_source: "test".to_owned(),
        rules_checked_on: "2026-12-24".to_owned(),
        rules: vec![HaltRuleConfig {
            move_percent: 10,
            from_ist: "09:15".to_owned(),
            until_ist: "15:30".to_owned(),
            halt_minutes: 45,
            auction_minutes: 15,
            ..HaltRuleConfig::default()
        }],
        ..MarketHaltConfig::default()
    })
    .expect("fixture")
}

fn feed(f: &FeedInputs, now: i64, nifty: f32, close: f32, trades: bool) {
    let tick = |segment: u8, id: u64, price: f32, day_close: f32| ParsedTick {
        security_id: id,
        exchange_segment_code: segment,
        last_traded_price: price,
        day_close,
        exchange_timestamp: u32::try_from(now).expect("fits"),
        ..ParsedTick::default()
    };
    let receipt = (now - IST) * 1_000_000_000;
    f.note_tick(&tick(0, 13, nifty, close), receipt);
    if trades {
        f.note_tick(&tick(1, 2885, 100.0, 99.0), receipt);
        f.note_tick(&tick(2, 40_000, 10.0, 9.0), receipt);
    }
}

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tv-market-halt-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn test_close_latch_believes_a_repeated_value_only() {
    let mut l = CloseLatch::default();
    assert!(!l.see(0));
    for _ in 0..2 {
        assert!(!l.see(100));
        assert_eq!(l.held, 0);
    }
    assert!(!l.see(100), "the first one replaces nothing");
    assert_eq!(l.held, 100);
    // One wrong packet, and a value that does not last, change nothing.
    for _ in 0..CLOSE_REPLACE_RUN - 1 {
        assert!(!l.see(101));
    }
    assert!(!l.see(100));
    assert_eq!(l.held, 100);
    for _ in 0..CLOSE_REPLACE_RUN - 1 {
        assert!(!l.see(102));
    }
    assert!(l.see(102));
    assert_eq!(l.held, 102);
}

#[test]
fn test_second_drives_a_halt_from_feed_ticks_and_keeps_the_rows() {
    let f = FeedInputs::new();
    f.turn_on();
    let mut w = Watcher::new(Some(rules()), 8, Saved::default(), T0);
    for t in T0..T0 + 5 {
        feed(&f, t, 25_000.0, 25_000.0, true);
        let _ = w.second(t, &f, None);
    }
    assert_eq!(w.machine.day().state, HaltState::Open);
    for t in T0 + 5..T0 + 8 {
        feed(&f, t, 22_000.0, 25_000.0, true);
        let _ = w.second(t, &f, None);
    }
    assert_eq!(w.machine.day().state, HaltState::Suspected);
    // The index keeps ticking, stocks and options do not.
    for t in T0 + 8..T0 + 30 {
        feed(&f, t, 22_000.0, 25_000.0, false);
        let _ = w.second(t, &f, None);
    }
    assert_eq!(w.machine.day().state, HaltState::Halted);
    let states: Vec<_> = w.unsent.iter().map(|e| e.state).collect();
    assert_eq!(
        states,
        vec![HaltState::Open, HaltState::Suspected, HaltState::Halted]
    );
    w.mark_sent(2);
    assert_eq!(w.unsent.len(), 1);
    w.mark_sent(9);
    assert!(w.unsent.is_empty());
    // A restart in the halt comes back halted, with its closes.
    let again = Watcher::new(Some(rules()), 8, w.saved(), T0 + 100);
    assert_eq!(again.machine.day().state, HaltState::Halted);
    assert_eq!(again.closes[0].held, 2_500_000);
    // Tomorrow starts clean.
    let next = Watcher::new(Some(rules()), 8, w.saved(), T0 + 86_400);
    assert_eq!(next.closes[0].held, 0);
}

/// The list was full when a send began and a change came during the send: the
/// oldest row made room, so the send's 64 rows are only 63 of the list, and
/// the new change must stay waiting.
#[test]
fn test_regression_a_change_during_a_full_send_is_not_marked_as_sent() {
    let f = FeedInputs::new();
    f.turn_on();
    let mut w = Watcher::new(Some(rules()), 8, Saved::default(), T0);
    for t in T0..T0 + 5 {
        feed(&f, t, 25_000.0, 25_000.0, true);
        let _ = w.second(t, &f, None);
    }
    let old = *w.unsent.front().expect("the first change");
    w.unsent = std::iter::repeat_n(old, MAX_UNSENT).collect();
    let sent = w.rows_to_send().len();
    assert_eq!(sent, MAX_UNSENT);
    for t in T0 + 5..T0 + 8 {
        feed(&f, t, 22_000.0, 25_000.0, true);
        let _ = w.second(t, &f, None);
    }
    w.mark_sent(sent);
    let left: Vec<_> = w.unsent.iter().map(|e| e.state).collect();
    assert_eq!(left, vec![HaltState::Suspected]);
    // The next send counts from its own copy.
    let sent = w.rows_to_send().len();
    w.mark_sent(sent);
    assert!(w.unsent.is_empty());
}

/// The break of a drill day (10:00 to 11:30) and the hours after its end are
/// quiet by plan; an ordinary day has no such hours.
#[test]
fn test_outside_special_session_covers_the_break_and_the_end() {
    use tickvault_common::special_days::SessionWindows;
    let day = SessionWindows::new((33_300, 45_000), Some((36_000, 41_400)));
    let shut = |sod: u32| outside_special_session(Some(day.in_force(sod)), i64::from(sod));
    assert!(!shut(35_999));
    assert!(shut(36_060), "a minute into the break");
    assert!(shut(42_299), "the second part has only just begun");
    assert!(!shut(42_300));
    assert!(shut(45_060));
    assert!(!outside_special_session(None, 36_060));
    // Sunday 8 Nov 2026: 14:05 opens the pre-open, trading starts at 14:20.
    let muhurat = Some((50_700, 56_400));
    assert!(outside_special_session(muhurat, 51_300));
    assert!(!outside_special_session(muhurat, 51_600));
}

/// The feed dies in the break (10:00:05 to 11:30) and stays dead: nothing is
/// said in the break, and one line once the second part should be trading.
#[test]
fn test_quiet_is_news_says_a_feed_that_died_in_the_break() {
    use tickvault_common::special_days::SessionWindows;
    let day = SessionWindows::new((33_300, 45_000), Some((36_005, 41_400)));
    let f = FeedInputs::new();
    f.turn_on();
    let mut w = Watcher::new(None, 8, Saved::default(), T0);
    let mut said = Vec::new();
    for t in T0..T0 + 9_500 {
        if t < T0 + 5 {
            feed(&f, t, 25_000.0, 25_000.0, true);
        }
        let step = w.second(t, &f, None);
        let sod = t - DAY;
        let window = day.in_force(u32::try_from(sod).expect("a second of the day"));
        if w.quiet_is_news(
            step.quiet_started,
            outside_special_session(Some(window), sod),
        ) {
            said.push(sod);
        }
    }
    assert_eq!(said, vec![42_300]);
}

/// A first boot after 09:20 (an afternoon Muhurat) gives the index prices five
/// minutes to bring yesterday's closes before it says they are missing.
#[test]
fn test_second_waits_for_the_first_prices_before_calling_a_close_missing() {
    let f = FeedInputs::new();
    f.turn_on();
    let mut w = Watcher::new(None, 8, Saved::default(), T0);
    for t in T0..T0 + CLOSE_WAIT_SECS {
        let _ = w.second(t, &f, None);
        assert!(!w.closes_checked, "asked {} s after the start", t - T0);
    }
    let _ = w.second(T0 + CLOSE_WAIT_SECS, &f, None);
    assert!(w.closes_checked);
    // The usual morning start is still asked at 09:20, once a day.
    let mut w = Watcher::new(None, 8, Saved::default(), DAY + 30_600);
    for day in [DAY, DAY + 86_400] {
        let _ = w.second(day + CLOSE_CHECK_SOD - 1, &f, None);
        assert!(!w.closes_checked);
        let _ = w.second(day + CLOSE_CHECK_SOD, &f, None);
        assert!(w.closes_checked);
    }
}

#[test]
fn test_second_takes_the_owners_command() {
    let f = FeedInputs::new();
    f.turn_on();
    let mut w = Watcher::new(None, 8, Saved::default(), T0);
    let s = w.second(T0, &f, Some(HaltCommand::Halt { resume_at: None }));
    assert_eq!(s.event.map(|e| e.source), Some(HaltSource::Operator));
    assert_eq!(w.machine.day().state, HaltState::Halted);
}

/// A halt the full disk refused is written once the disk has room again, not
/// only at the next change of state.
#[test]
fn test_regression_save_due_tries_a_refused_write_again() {
    assert!(save_due(true, true, 61), "a change is written at once");
    assert!(save_due(false, true, 120), "a refused one within a minute");
    assert!(!save_due(false, true, 121));
    assert!(!save_due(false, false, 120), "nothing to write");
}

#[test]
fn test_save_and_load_round_trip_and_a_torn_file_is_an_error() {
    let d = dir("file");
    let path = d.join("state/market-halt.json");
    assert_eq!(load(&path).expect("absent is empty"), Saved::default());
    let f = FeedInputs::new();
    let mut w = Watcher::new(None, 8, Saved::default(), T0);
    let _ = w.second(T0, &f, Some(HaltCommand::CloseForDay));
    save(&path, &w.saved()).expect("save");
    assert_eq!(load(&path).expect("load"), w.saved());
    std::fs::write(&path, b"{\"day\":").expect("tear");
    assert!(load(&path).is_err());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_clock_and_log_event_read_every_state() {
    assert_eq!(clock(None), "-");
    assert_eq!(clock(Some(T0 + 61)), "10:01:01");
    for state in HaltState::ALL {
        log_event(&HaltEvent {
            at: T0,
            state,
            source: HaltSource::Rule,
            index: Some(0),
            move_bps: -1,
            percent: 0,
            halted_from: None,
            resume_at: None,
            trading_from: None,
        });
    }
}

#[test]
fn test_checked_rules_needs_a_filled_table() {
    assert!(checked_rules(&MarketHaltConfig::default()).is_none());
    assert!(
        checked_rules(&MarketHaltConfig {
            guard_paper_orders: true,
            ..MarketHaltConfig::default()
        })
        .is_none()
    );
}

#[tokio::test]
async fn test_send_rows_keeps_everything_when_the_database_is_down() {
    let dead = QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: 1,
        pg_port: 1,
        ilp_port: 1,
    };
    let f = FeedInputs::new();
    let mut w = Watcher::new(None, 8, Saved::default(), T0);
    let _ = w.second(T0, &f, Some(HaltCommand::CloseForDay));
    assert_eq!(send_rows(dead, w.unsent.iter().copied().collect()).await, 0);
    assert_eq!(w.unsent.len(), 1);
}
