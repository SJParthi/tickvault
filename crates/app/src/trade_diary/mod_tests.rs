#![cfg(test)]
//! Tests of the diary's hooks, its day and its task.

use super::*;
use crate::live_fill::test_support::{event, setup};
use figment::Figment;
use figment::providers::{Format, Toml};
use tickvault_common::config::TradingConfig;
use tickvault_storage::strategy_diary_persistence::TradeState;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::engine::{IntentKind, ReferenceDouble, Side};

/// One section of the shipped `config/base.toml`.
fn shipped<T: serde::de::DeserializeOwned>(section: &str) -> T {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
    Figment::from(Toml::file(path))
        .extract_inner(section)
        .expect("section of base.toml")
}

fn calendar() -> TradingCalendar {
    TradingCalendar::from_config(&shipped::<TradingConfig>("trading")).expect("calendar")
}

/// UTC seconds of an IST date and time.
fn at(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> i64 {
    chrono::NaiveDate::from_ymd_opt(y, m, d)
        .and_then(|d| d.and_hms_opt(hh, mm, 0))
        .expect("date")
        .and_utc()
        .timestamp()
        - 19_800
}

fn day(y: i32, m: u32, d: u32) -> i64 {
    (at(y, m, d, 0, 0) + 19_800) / SECS_PER_DAY
}

fn task(path: &str) -> DiaryTask {
    let folder = std::env::temp_dir().join(format!("tv-diary-task-{path}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let now = Instant::now();
    DiaryTask {
        journal: Journal::new(0),
        calendar: calendar(),
        strategies: vec![StrategyId {
            name: "toy".to_owned(),
            version: 1,
        }],
        setup_day: None,
        counted_day: None,
        questdb: QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        },
        path: folder.join("trade-diary.json"),
        writer: StrategyDiaryWriter::for_test(),
        dropped_seen: 0,
        table_ready: false,
        failures: 0,
        not_before: now,
        save_now: false,
        save_later: false,
        last_save: now,
        save_failed: false,
    }
}

fn message(dropped_before: u64, note: Note) -> Message {
    Message {
        dropped_before,
        note,
    }
}

fn a_fill(signal_id: i64, buy: bool, exit: bool, price: i64) -> Note {
    let mut e = event();
    e.signal_id = signal_id;
    e.side = if buy {
        LiveOrderSide::Buy
    } else {
        LiveOrderSide::Sell
    };
    e.fill_qty = Some(10);
    e.fill_price_paise = Some(price);
    Note::Fill(Box::new(fill_of(&e, exit)))
}

#[test]
fn test_note_decision_note_fill_note_mark_note_bar_do_nothing_before_boot() {
    assert!(DIARY.get().is_none(), "no test starts the diary");
    let key = InstrumentKey {
        security_id: 1,
        exchange_segment: 1,
    };
    let intent = OrderIntent {
        key,
        timeframe: 0,
        kind: IntentKind::Entry,
        side: Side::Buy,
        qty_lots: 1,
        entry_price: 0.0,
        stop_loss: 0.0,
        target: 0.0,
        intent_id: 1,
        at_ist_secs: 0,
    };
    let input = BarInput {
        key,
        timeframe: 0,
        open_ist_secs: 0,
        open: 1.0,
        high: 1.0,
        low: 1.0,
        close: 1.0,
        volume: 1,
    };
    note_decision(&event(), &intent);
    note_fill(&event(), false, 0);
    note_mark(1, ExchangeSegment::NseEquity, 1.0);
    note_bar(
        &ReferenceDouble::new(),
        &input,
        60,
        &IntentSink::with_capacity(1),
    );
}

#[test]
fn test_fill_of_copies_the_row_and_never_guesses_a_missing_amount() {
    let mut e = event();
    e.side = LiveOrderSide::Sell;
    e.fill_qty = Some(75);
    e.fill_price_paise = Some(10_050);
    e.charges_paise = Some(321);
    e.order_id = Some("PAPER-9".to_owned());
    let f = fill_of(&e, true);
    assert!(!f.buy && f.exit);
    assert_eq!(
        (f.qty, f.price_paise, f.charges_paise),
        (75, 10_050, Some(321))
    );
    assert_eq!((f.segment_code, f.order_id.as_str()), (1, "PAPER-9"));
    let missing = fill_of(&event(), false);
    assert_eq!(
        (missing.qty, missing.price_paise, missing.charges_paise),
        (0, 0, None)
    );
}

#[test]
fn test_send_never_waits_and_counts_every_drop() {
    let (tx, mut rx) = mpsc::channel(1);
    let diary = Diary {
        tx,
        dropped: AtomicU64::new(0),
        bars: None,
    };
    for i in 0..3 {
        diary.send(a_fill(i, true, false, 100));
    }
    assert_eq!(diary.dropped.load(Ordering::Acquire), 2);
    assert_eq!(rx.try_recv().expect("first").dropped_before, 0);
    diary.send(a_fill(9, true, false, 100));
    assert_eq!(rx.try_recv().expect("next").dropped_before, 2);
}

#[test]
fn test_open_diary_day_turns_a_minute_after_the_paper_book_is_emptied() {
    let c = calendar();
    // Thu 2026-12-24 (winter trading day: MCX daily reset rolls at 00:00 D+1).
    let winter_today = day(2026, 12, 24);
    assert_eq!(open_diary_day(&c, at(2026, 12, 24, 0, 5)), winter_today);
    assert_eq!(open_diary_day(&c, at(2026, 12, 24, 16, 1)), winter_today);
    assert_eq!(open_diary_day(&c, at(2026, 12, 24, 23, 59)), winter_today);
    assert_eq!(open_diary_day(&c, at(2026, 12, 25, 0, 1)), winter_today + 1);
    // Wed 2026-07-15 (summer trading day: MCX daily reset at 23:35 -> turns at 23:36).
    let summer_today = day(2026, 7, 15);
    assert_eq!(open_diary_day(&c, at(2026, 7, 15, 16, 1)), summer_today);
    assert_eq!(open_diary_day(&c, at(2026, 7, 15, 23, 35)), summer_today);
    assert_eq!(
        open_diary_day(&c, at(2026, 7, 15, 23, 36)),
        summer_today + 1
    );
}

#[test]
fn test_close_days_writes_each_missed_session_day_once() {
    let c = calendar();
    // Stopped Thu 2026-12-17 after its close; next start Tue 2026-12-22.
    let mut j = Journal::new(day(2026, 12, 18));
    assert!(close_days(&mut j, &c, day(2026, 12, 22), true, 0));
    let days: Vec<(TradeState, i64)> = j
        .unsaved_mut()
        .iter()
        .map(|r| (r.state, ist_day_of_nanos(r.ts_ist_nanos)))
        .collect();
    assert_eq!(
        days,
        [
            (TradeState::NotRunning, day(2026, 12, 18)),
            (TradeState::NotRunning, day(2026, 12, 21)),
        ],
        "the weekend has no row"
    );
    assert_eq!(j.day(), day(2026, 12, 22));
    assert!(!close_days(&mut j, &c, day(2026, 12, 22), true, 0));
}

#[test]
fn test_close_days_jumps_a_very_long_gap() {
    let c = calendar();
    let mut j = Journal::new(0);
    assert!(close_days(&mut j, &c, day(2026, 12, 22), true, 0));
    assert_eq!(j.day(), day(2026, 12, 22));
    assert!(j.unsaved_mut().len() <= 1);
}

#[test]
fn test_idle_reason_names_every_outcome() {
    assert_eq!(idle_reason(Some(BootOutcome::Running), true), None);
    assert_eq!(
        idle_reason(Some(BootOutcome::Running), false),
        Some("strategy_setup_is_for_another_day")
    );
    let named: std::collections::BTreeSet<_> = [
        None,
        Some(BootOutcome::Off),
        Some(BootOutcome::RefusedNoOrderRuntime),
        Some(BootOutcome::IdleNoEngine),
    ]
    .into_iter()
    .filter_map(|o| idle_reason(o, true))
    .collect();
    assert_eq!(named.len(), 4);
}

#[test]
fn test_take_a_dropped_message_marks_the_open_trade() {
    let mut t = task("drop");
    t.take(message(0, a_fill(1, true, false, 100)));
    t.take(message(1, a_fill(2, false, true, 110)));
    let rows = t.journal.unsaved_mut();
    assert_eq!(rows[1].state, TradeState::Closed);
    assert_eq!(rows[1].note, "records_lost");
    assert!(t.save_now);
}

#[test]
fn test_take_a_price_alone_waits_for_the_timer() {
    let mut t = task("mark");
    let mark = |price_paise| {
        message(
            0,
            Note::Mark {
                security_id: 1,
                segment_code: 1,
                price_paise,
            },
        )
    };
    t.take(mark(100));
    assert!(!t.save_later, "nothing is open");
    t.take(message(0, a_fill(1, true, false, 100)));
    t.save_now = false;
    t.take(mark(120));
    assert!(t.save_later && !t.save_now);
}

#[tokio::test]
async fn test_save_and_send_keeps_rows_in_the_file_while_the_database_is_away() {
    let mut t = task("away");
    t.start(LoadedFile::Missing);
    t.take(message(0, a_fill(1, true, false, 100)));
    t.save_and_send().await;
    assert!(!t.table_ready);
    assert_eq!(t.failures, 1);
    let LoadedFile::Found(file) = load_diary_file(&t.path) else {
        unreachable!("the file was just saved")
    };
    assert_eq!((file.open.len(), file.unsaved.len()), (1, 1));

    // The app comes back the same day: the trade closes with its result.
    let mut again = task("away2");
    again.start(LoadedFile::Found(file));
    again.take(message(0, a_fill(2, false, true, 130)));
    let rows = again.journal.unsaved_mut();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].gross_paise, Some(300));
    assert_eq!(rows[1].note, "app_restarted_while_open");
}

#[test]
fn test_start_with_a_damaged_file_says_records_lost() {
    let mut t = task("damaged");
    t.start(LoadedFile::Damaged("cut short".to_owned()));
    assert!(t.save_now);
    let file = t.journal.to_file();
    assert!(file.records_lost);
}

#[test]
fn test_start_with_a_file_from_a_later_day_goes_on_with_today() {
    let mut t = task("ahead");
    let far = open_diary_day(&t.calendar, chrono::Utc::now().timestamp()) + 400;
    t.start(LoadedFile::Found(Box::new(Journal::new(far).to_file())));
    assert!(t.journal.day() < far - 300);
    assert!(t.journal.to_file().records_lost);
}

#[test]
fn test_up_since_waits_for_the_date_and_nine_o_clock() {
    let today = day(2026, 12, 24);
    assert_eq!(up_since(today, at(2026, 12, 24, 8, 59)), None);
    assert_eq!(up_since(today, at(2026, 12, 24, 9, 0)), Some(32_400));
    assert_eq!(up_since(today + 1, at(2026, 12, 24, 16, 5)), None);
    assert_eq!(up_since(today, at(2026, 12, 25, 9, 30)), None);
}

/// A strategy runs all Friday; the app stops in the evening and is not started
/// on Monday. The weekend has no row, Friday reads as run, Monday as not run.
#[test]
fn test_every_second_never_counts_a_day_the_app_was_not_up() {
    let mut t = task("weekend");
    let friday = day(2026, 12, 18);
    t.setup_day = Some(friday);
    t.journal = Journal::new(friday);
    let running = Some(BootOutcome::Running);
    for (hh, mm) in [(8, 31), (9, 0), (9, 1), (15, 59), (16, 1), (23, 59)] {
        t.every_second(running, at(2026, 12, 18, hh, mm));
    }
    // Winter MCX daily reset lands at 00:00 (SECONDS_PER_DAY); ticking at 00:01 Sat rolls Friday.
    t.every_second(running, at(2026, 12, 19, 0, 1));
    assert_eq!(t.journal.day(), friday + 1);
    let file = t.journal.to_file();
    assert_eq!((file.starts, file.strategies.len()), (0, 0));

    // Next start: Tuesday morning.
    let mut next = Journal::from_file(file);
    let c = calendar();
    assert!(close_days(&mut next, &c, day(2026, 12, 22), true, 0));
    let got: Vec<(TradeState, i64, String)> = next
        .unsaved_mut()
        .iter()
        .map(|r| (r.state, ist_day_of_nanos(r.ts_ist_nanos), r.reason.clone()))
        .collect();
    assert_eq!(
        got,
        [
            (TradeState::DayEnd, friday, "no_decisions".to_owned()),
            (
                TradeState::NotRunning,
                friday + 3,
                "app_not_started".to_owned()
            ),
        ]
    );
}

/// The app stays up past midnight: its strategy setup is yesterday's, the
/// chain decides nothing, and the day must not read as a quiet one.
#[test]
fn test_every_second_past_midnight_the_old_setup_is_not_running() {
    let mut t = task("overnight");
    let thursday = day(2026, 12, 17);
    t.setup_day = Some(thursday);
    t.journal = Journal::new(thursday);
    let running = Some(BootOutcome::Running);
    t.every_second(running, at(2026, 12, 17, 10, 0));
    t.every_second(running, at(2026, 12, 18, 0, 1));
    t.every_second(running, at(2026, 12, 18, 10, 0));
    t.every_second(running, at(2026, 12, 19, 0, 1));
    let last = t.journal.unsaved_mut().back().expect("row");
    assert_eq!(last.state, TradeState::NotRunning);
    assert_eq!(last.reason, "strategy_setup_is_for_another_day");
}

#[test]
fn test_boot_off_installs_nothing_and_the_shipped_config_is_on() {
    let on: tickvault_common::trade_diary_config::TradeDiaryConfig = shipped("trade_diary");
    assert!(on.enabled && on.save_bar_values);
    assert!(on.validate().is_ok());
    assert!(DIARY.get().is_none());
}

#[test]
fn test_recipe_version_and_labels_come_from_the_setup() {
    let s = setup();
    assert_eq!(recipe_version(&s.recipe), 1);
    assert_eq!(BarLabels::from_recipe(&s.recipe).recipe, "toy");
}

#[tokio::test]
async fn test_shutdown_trade_diary_noop() {
    assert!(shutdown_trade_diary(TRADE_DIARY_SHUTDOWN_BUDGET).await);
    assert!(shutdown_trade_diary(Duration::ZERO).await);
}
