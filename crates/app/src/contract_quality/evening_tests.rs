use super::*;
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};

fn d(month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, month, day).expect("date")
}

/// Weekends, Tue 10 Nov 2026 as a holiday, and Sun 8 Nov 2026 as an evening
/// Muhurat session (synthetic hours).
fn calendar() -> TradingCalendar {
    TradingCalendar::from_config(&TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "15:30:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-11-10".to_owned(),
            name: "Synthetic Holiday".to_owned(),
        }],
        muhurat_trading_dates: vec![MuhuratTradingEntry {
            date: "2026-11-08".to_owned(),
            name: "Synthetic Muhurat".to_owned(),
            session_start_ist: "18:00".to_owned(),
            session_end_ist: "19:15".to_owned(),
        }],
        nse_mock_trading_dates: vec![],
    })
    .expect("test calendar")
}

#[test]
fn test_may_start_run_never_reaches_the_session_or_the_scheduled_stop() {
    for secs in 0..86_400_u32 {
        let end = secs + RUN_BUDGET_SECS;
        if may_start_run(secs, true) {
            assert!(
                end <= MORNING_END_SECS_OF_DAY || secs >= MARK_FROM_SECS_OF_DAY,
                "{secs}"
            );
        }
        for session_day in [true, false] {
            if may_start_run(secs, session_day) {
                assert!(
                    end < SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST
                        || secs >= SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST,
                    "{secs}"
                );
            }
        }
    }
    assert!(may_start_run(MARK_FROM_SECS_OF_DAY, true));
    assert!(may_start_run(8 * 3_600 + 31 * 60, true), "the usual start");
    assert!(!may_start_run(12 * 3_600, true) && may_start_run(12 * 3_600, false));
}

#[test]
fn test_wave56_may_start_run_boundaries_against_quote73_1630_stop() {
    // Quote 73: active scheduled stop is 16:30 IST (59_400), stop window [16:25, 16:45) = [59_100, 60_300).
    const { assert!(SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST == 59_400) };
    const { assert!(SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST == 59_100) };
    const { assert!(SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST == 60_300) };
    const { assert!(MARK_FROM_SECS_OF_DAY == 57_720) };
    const {
        assert!(
            MARK_FROM_SECS_OF_DAY + RUN_BUDGET_SECS < SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST
        );
    };

    let last_pre_stop_start = SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST - RUN_BUDGET_SECS - 1;
    let first_blocked_start = SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST - RUN_BUDGET_SECS;
    assert_eq!(last_pre_stop_start, 58_199); // 16:09:59 IST -> finishes 16:24:59 < 16:25:00
    assert_eq!(first_blocked_start, 58_200); // 16:10:00 IST -> reaches 16:25:00 (blocked)

    // Session-day launch window before the 16:30 stop: [16:02:00..=16:09:59].
    assert!(!may_start_run(MARK_FROM_SECS_OF_DAY - 1, true));
    assert!(may_start_run(MARK_FROM_SECS_OF_DAY, true));
    assert!(may_start_run(last_pre_stop_start, true));
    assert!(may_start_run(last_pre_stop_start, false));

    // Blocked across [16:10:00..=16:44:59] on both session and non-session days.
    for blocked in [
        first_blocked_start,
        SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST - 1,
        SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST,
        SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST,
        SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST - 1,
    ] {
        assert!(
            !may_start_run(blocked, true),
            "session day must not start at {blocked}s near 16:30 stop"
        );
        assert!(
            !may_start_run(blocked, false),
            "non-session day must not start at {blocked}s near 16:30 stop"
        );
    }

    // Re-opens at 16:45:00 IST (post stop window).
    assert!(may_start_run(
        SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST,
        true
    ));
    assert!(may_start_run(
        SCHEDULED_STOP_WINDOW_END_SECS_OF_DAY_IST,
        false
    ));
}

#[test]
fn test_session_of_a_trading_day_a_muhurat_day_and_a_holiday() {
    let c = calendar();
    let regular = session_of(&c, d(11, 9)).expect("a Monday");
    assert_eq!((regular.open(), regular.minutes()), (33_300, 375));
    let evening = session_of(&c, d(11, 8)).expect("Muhurat");
    assert_eq!((evening.open(), evening.minutes()), (64_800, 75));
    assert!(session_of(&c, d(11, 10)).is_none(), "holiday");
    assert!(session_of(&c, d(11, 7)).is_none(), "Saturday");
}

#[test]
fn test_session_day_before_skips_weekends_and_holidays() {
    let c = calendar();
    assert_eq!(session_day_before(&c, d(11, 11)), Some(d(11, 9)));
    assert_eq!(session_day_before(&c, d(11, 9)), Some(d(11, 8)), "Muhurat");
    assert_eq!(session_day_before(&c, d(11, 8)), Some(d(11, 6)));
    assert_eq!(session_day_before(&c, NaiveDate::MIN), None);
}

#[test]
fn test_days_to_look_at_today_only_once_its_session_is_over() {
    let c = calendar();
    let before = days_to_look_at(&c, d(11, 11), MARK_FROM_SECS_OF_DAY - 1);
    assert_eq!(before, [d(11, 9)]);
    let after = days_to_look_at(&c, d(11, 11), MARK_FROM_SECS_OF_DAY);
    assert_eq!(after, [d(11, 11), d(11, 9)]);
    // The evening session is not over at the regular time.
    let muhurat = days_to_look_at(&c, d(11, 8), MARK_FROM_SECS_OF_DAY);
    assert_eq!(muhurat, [d(11, 6)]);
    // Nor is another day read (75 large reads) while it runs, 18:00 to 19:15.
    for secs in [64_000, 64_800, 66_000, 69_300, 70_319] {
        assert!(days_to_look_at(&c, d(11, 8), secs).is_empty(), "{secs}");
    }
    let late = days_to_look_at(&c, d(11, 8), 70_320);
    assert_eq!(late, [d(11, 8), d(11, 6)]);
    let holiday = days_to_look_at(&c, d(11, 10), 80_000);
    assert_eq!(holiday, [d(11, 9)]);
}

#[test]
fn test_day_start_ist_nanos_is_the_wall_clock_midnight() {
    assert_eq!(day_start_ist_nanos(NaiveDate::default()), 0);
    let nanos = day_start_ist_nanos(d(12, 24));
    assert_eq!(nanos, 1_798_070_400_000_000_000);
    assert_eq!(
        tickvault_storage::ltt_correction::ist_day_date(ist_day_of_ist_nanos(nanos)),
        Some(d(12, 24))
    );
}

/// The catch-up of an expiry day, the morning after: the vendor already gave
/// the expired contract's id to a new one. The mark must keep the name the id
/// had on the marked day, or the gate trusts it for the new contract.
#[test]
fn test_regression_a_day_caught_up_later_is_named_by_its_own_files() {
    use crate::contract_quality::gate::Marks;
    let key = (45_001_i64, "NSE_FNO");
    let old = "NIFTY-29Dec2026-26000-CE";
    let new = "NIFTY-05Jan2027-26000-CE";
    let table = |name: &str| CandleContractLabels::from_iter([(key, Arc::from(name))]);
    let day = d(12, 29);
    let pick = |today| {
        names_on_day(
            day,
            today,
            || Arc::new(table(new)),
            |asked| {
                assert_eq!(asked, "2026-12-29");
                table(old)
            },
        )
    };
    assert_eq!(
        &*pick(true)[&key],
        new,
        "today's names are the ones in memory"
    );
    let past = pick(false);
    assert_eq!(&*past[&key], old);
    let row = (
        45_001,
        "NSE_FNO".to_owned(),
        Some(past[&key].to_string()),
        "OK".to_owned(),
    );
    let marks: Marks = marks_for_gate(1, &[row]);
    assert_eq!(
        marks.grade_of((45_001, 2), &table(new)),
        crate::contract_quality::grade::Grade::Unknown,
        "another contract's mark"
    );
    // The reader itself goes through it, never straight to today's names.
    let source = include_str!("evening.rs");
    assert_eq!(source.matches("candle_contract_labels()").count(), 1);
}

#[test]
fn test_write_day_without_a_database_or_out_of_time_is_an_error() {
    let labels = tickvault_storage::candle_contract_labels::CandleContractLabels::default();
    let mut candles = CandleDays::default();
    candles.by_key.entry((27, 2)).or_default().add(0, 1, 1);
    let rows = build_day(DayInputs {
        day_start_ist_nanos: day_start_ist_nanos(d(12, 24)),
        session: Session::new(33_300, 55_800).expect("session"),
        candles: &candles,
        gaps: &[],
        sockets: None,
        quiet: &HashMap::new(),
        labels: &labels,
        graded_at_ist_nanos: 1,
    });
    let now = std::time::Instant::now();
    let soon = now + Duration::from_secs(TICK_SECS);
    let mut writer = ContractQualityWriter::for_test();
    let err = write_day(&mut writer, &rows, soon).expect_err("no database");
    assert!(err.to_string().contains("no ILP sender"), "{err:#}");
    let mut writer = ContractQualityWriter::for_test();
    let err = write_day(&mut writer, &rows, now).expect_err("late");
    assert!(err.to_string().contains("out of time"), "{err:#}");
}

#[tokio::test]
async fn test_run_day_without_a_database_writes_nothing_and_says_later() {
    let questdb = QuestDbConfig {
        host: "tv-test-unreachable.invalid".to_owned(),
        http_port: 9_000,
        pg_port: 8_812,
        ilp_port: 9_009,
    };
    let session = Session::new(33_300, 55_800).expect("session");
    let end = run_day(&questdb, d(1, 2), session, false).await;
    assert!(matches!(end, RunEnd::Later(_)), "{end:?}");
}

/// A down-time QuestDB refused waits on disk with no transaction, so the
/// tables looked ready and the day was graded without it.
#[tokio::test]
async fn test_regression_wait_saved_downtimes_landed_holds_the_day_while_a_row_is_on_disk() {
    let dir = std::env::temp_dir().join(format!("tv-evening-downtimes-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    let now = tokio::time::Instant::now();
    let landed = |deadline| wait_saved_downtimes_landed(dir.clone(), deadline);
    assert_eq!(landed(now).await, Ok(()), "no folder, nothing waits");
    std::fs::create_dir_all(&dir).expect("folder");
    let file = dir.join("feed_gap_audit-1-1.ilp");
    std::fs::write(&file, "feed_gap_audit x=1i 1\n").expect("saved");
    let held = landed(tokio::time::Instant::now()).await;
    assert_eq!(held, Err("a down-time is still waiting on disk".to_owned()));
    std::fs::remove_file(file).expect("the drain is done with it");
    assert_eq!(landed(now).await, Ok(()));
    std::fs::remove_dir_all(&dir).expect("clean up");
}

/// Last evening's write stopped half way; in the morning the gate reads that
/// half before the catch-up writes the whole day. It must read again, once.
#[test]
fn test_regression_marks_written_after_the_gate_read_them_are_read_again() {
    assert!(marks_to_read(false, 0, 0), "none yet");
    assert!(!marks_to_read(true, 0, 0), "read once is enough");
    assert!(marks_to_read(true, 0, 20_000), "the whole day came later");
    assert!(!marks_to_read(true, 20_000, 20_000));
    assert!(marks_to_read(false, 20_000, 0), "a new day");
}

/// The same steps on a gate: half of the marks, then all of them, taken only
/// once every written row can be read.
#[tokio::test]
async fn test_load_marks_replaces_a_half_written_day_and_waits_for_all_of_it() {
    use std::io::{Read as _, Write as _};
    let half = r#"[1,"NSE_FNO","A","OK"]"#;
    let all = r#"[1,"NSE_FNO","A","OK"],[2,"NSE_FNO","B","BAD"]"#;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let questdb = QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: listener.local_addr().expect("addr").port(),
        pg_port: 1,
        ilp_port: 1,
    };
    let server = std::thread::spawn(move || {
        for rows in [half, half, all] {
            let (mut stream, _) = listener.accept().expect("a read");
            let _request = stream.read(&mut [0_u8; 8_192]).expect("request");
            let body = format!("{{\"dataset\":[{rows}]}}");
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(answer.as_bytes()).expect("answer");
        }
    });
    let gate = crate::contract_quality::gate::QualityGate::new();
    let (today, marked) = (d(12, 24), d(12, 23));
    let day = ist_day_of_ist_nanos(day_start_ist_nanos(today));
    let load = |here| load_marks(&questdb, &gate, today, marked, here);
    // The morning's first look, before the catch-up.
    assert_eq!(load(0).await, Ok(true));
    assert!(marks_to_read(gate.has_marks_for(day), 0, 2));
    // The catch-up wrote both, but only one is readable yet: not taken.
    assert_eq!(load(2).await, Ok(false));
    assert_eq!(load(2).await, Ok(true));
    assert!(!marks_to_read(gate.has_marks_for(day), 2, 2));
    server.join().expect("server");
}

#[test]
fn test_finish_run_a_failed_day_leaves_its_attempts_to_the_loop() {
    let mut attempts = HashMap::new();
    finish_run(
        d(1, 2),
        &RunEnd::Later("x".to_owned()),
        false,
        &mut attempts,
    );
    finish_run(d(1, 2), &RunEnd::Later("x".to_owned()), true, &mut attempts);
    assert!(attempts.is_empty());
}

/// 2026-12-24: the last failed write counts the rows it lost; an earlier try
/// and a day that was never read count none.
#[test]
fn test_register_unsaved_rows_then_only_the_last_failed_write_counts_its_rows() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let lost = || {
        let page = handle.render();
        page.lines()
            .find_map(|line| {
                line.strip_prefix("tv_daily_rows_given_up_total{table=\"contract_quality_daily\"} ")
            })
            .and_then(|n| n.parse::<u64>().ok())
    };
    let unsaved = RunEnd::Unsaved {
        why: "write: refused".to_owned(),
        rows: 20_007,
    };
    let mut attempts = HashMap::new();
    metrics::with_local_recorder(&recorder, || {
        register_unsaved_rows();
        assert_eq!(lost(), Some(0), "on the wire from boot");
        finish_run(d(1, 2), &unsaved, false, &mut attempts);
        assert_eq!(lost(), Some(0), "it is tried again");
        finish_run(d(1, 2), &RunEnd::Later("x".to_owned()), true, &mut attempts);
        assert_eq!(lost(), Some(0), "no row was built");
        finish_run(d(1, 2), &unsaved, true, &mut attempts);
        assert_eq!(lost(), Some(20_007));
    });
}
