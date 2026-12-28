//! The daily coverage report end to end: the task on a fixed clock, a
//! QuestDB-shaped server on 127.0.0.1, and a temp working folder.
//!
//! One test in this binary, because it changes the working directory.

mod cov_xvs_support;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDate, NaiveDateTime};
use cov_xvs_support::{
    CwdGuard, FakeQuestDb, drive_paused, init_no_proxy, lock_cwd, session_calendar,
};
use tickvault_app::contract_coverage::{
    SentState, note_attempt, note_finished, read_contract_day_record,
};
use tickvault_app::coverage_report_boot::spawn_coverage_report_with_clock;
use tickvault_app::dhan_contract_universe::ContractSelection;
use tickvault_app::xverify_day_record::{ist_date_now, ist_secs_of_day_now};
use tickvault_common::config::DhanUniverseConfig;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;
use tickvault_storage::instrument_coverage_persistence::{
    COVERAGE_REPORT_LATEST_PATH, INSTRUMENT_COVERAGE_TABLE,
};

const NANOS_PER_SEC: i64 = 1_000_000_000;
const IST_OFFSET_SECS: i64 = 19_800;

fn at(day: NaiveDate, h: u32, m: u32) -> NaiveDateTime {
    day.and_hms_opt(h, m, 0).expect("a valid time")
}

/// A clock that reads `start` (IST wall time) now and moves with tokio's
/// paused clock.
fn clock_from(start: NaiveDateTime) -> impl Fn() -> i64 + Send + Sync + 'static {
    let base = (start.and_utc().timestamp() - IST_OFFSET_SECS) * NANOS_PER_SEC;
    let anchor = tokio::time::Instant::now();
    move || base + i64::try_from(anchor.elapsed().as_nanos()).unwrap_or(i64::MAX)
}

/// Runs the task from `start` for `horizon` of virtual time, or until it
/// has written and marked the day. Returns the rows and the queries.
async fn run_from(start: NaiveDateTime, horizon: Duration) -> (Vec<String>, Vec<String>) {
    let srv = FakeQuestDb::start(Arc::new(|q: &str| {
        let body = if q.contains("feed_aux_packets") || q.contains("tick_quotes") {
            r#"{"dataset":[[1002,"NSE_FNO","2026-11-11T09:00:01.000000Z",
                "2026-11-11T15:31:00.000000Z"]]}"#
        } else if q.contains("dataset") || q.starts_with("select") || q.contains("wal_tables") {
            r#"{"columns":[],"dataset":[]}"#
        } else {
            r#"{"ddl":"OK"}"#
        };
        (200, body.to_owned())
    }));
    let handle = spawn_coverage_report_with_clock(
        srv.questdb_config(),
        DhanUniverseConfig::default(),
        session_calendar(),
        clock_from(start),
    );
    let rows = || srv.ilp_lines(INSTRUMENT_COVERAGE_TABLE);
    let saved = format!("data/state/daily/coverage-rows-{}.marker", start.date());
    drive_paused(&srv, horizon, || {
        !rows().is_empty() && std::path::Path::new(&saved).exists()
    })
    .await;
    assert!(
        !handle.is_finished(),
        "the daily loop never ends on its own"
    );
    handle.abort();
    let join = handle.await.expect_err("aborted task");
    assert!(join.is_cancelled(), "cancelled, not panicked");
    (rows(), srv.exec_queries())
}

#[tokio::test(start_paused = true)]
async fn test_spawn_coverage_report_writes_a_trading_day_and_skips_the_others() {
    init_no_proxy();
    let _cwd_lock = lock_cwd().await;
    let cwd = CwdGuard::enter("coverage-spawn");
    let dir = cwd.path().join("data/instrument-cache");
    std::fs::create_dir_all(&dir).expect("cache dir");
    let day = NaiveDate::from_ymd_opt(2026, 11, 11).expect("Wednesday");
    std::fs::write(
        dir.join("dhan-contracts-2026-11-11.json"),
        r#"[{"i":1001,"x":"NSE","c":"OPTSTK","e":20261124,"s":100000,"l":"CE","u":"ABC","z":1},
            {"i":1002,"x":"NSE","c":"OPTSTK","e":20261124,"s":100000,"l":"PE","u":"ABC","z":1}]"#,
    )
    .expect("contract file");
    std::fs::write(
        dir.join("contract-coverage-2026-11-11.json"),
        r#"{"date_ist":"2026-11-11","finished":true,"selection_known":true,"complete":true,
            "contracts":[
              {"security_id":1001,"segment":2,"state":"not_sent","first_secs_of_day":null},
              {"security_id":1002,"segment":2,"state":"sent","first_secs_of_day":33000}]}"#,
    )
    .expect("subscribe record");

    // A Wednesday: the task waits for 15:56 and writes one run. It starts a
    // minute before, because the test clock's steps double while nothing
    // happens: after a long wait one step is longer than a whole run may take.
    let (rows, queries) = run_from(at(day, 15, 55), Duration::from_secs(3 * 3_600)).await;
    let total = rows
        .iter()
        .find(|r| r.contains("scope=total") && r.contains("kind=option"))
        .unwrap_or_else(|| panic!("a total row: {rows:?}"));
    assert!(total.contains("state=short"), "{total}");
    assert!(total.contains("chosen=2i"), "{total}");
    assert!(total.contains("not_subscribed=1i"), "{total}");
    assert!(
        rows.iter().any(|r| r.contains("scope=instrument")
            && r.contains("security_id=1001i")
            && r.contains("ABC-24Nov2026-1000-CE")),
        "the missing contract is named: {rows:?}"
    );
    assert!(
        queries
            .iter()
            .any(|q| q.starts_with("CREATE TABLE IF NOT EXISTS instrument_coverage_daily")),
        "the table is made before the first row: {queries:?}"
    );
    let page = std::fs::read_to_string(cwd.path().join(COVERAGE_REPORT_LATEST_PATH))
        .expect("the page was written");
    assert!(
        page.contains("ABC-24Nov2026-1000-CE (not_subscribed)"),
        "{page}"
    );
    for table in ["feed_aux_packets", "tick_quotes"] {
        assert!(
            queries
                .iter()
                .any(|q| q.contains(&format!("from {table} "))),
            "{table} was read: {queries:?}"
        );
    }
    assert!(!page.contains("packets_not_whole"), "{page}");
    // This binary never drains a seal writer, so the candles are never final:
    // the report says so, and the day is not marked as whole.
    assert!(page.contains("candles_not_final"), "{page}");
    let markers = cwd.path().join("data/state/daily");
    assert!(!markers.join("coverage-report-2026-11-11.marker").exists());
    assert!(markers.join("coverage-rows-2026-11-11.marker").exists());

    // The app starts again that evening and still cannot read the candles: the
    // day keeps its one report, and the large packet reads are not made.
    let (rows, queries) = run_from(at(day, 19, 0), Duration::from_secs(3_600)).await;
    assert!(rows.is_empty(), "a second, poorer report: {rows:?}");
    assert!(
        !queries.iter().any(|q| q.contains("tick_quotes")),
        "{queries:?}"
    );

    // A Muhurat Sunday, and the holiday Monday after it: nothing.
    let sunday = NaiveDate::from_ymd_opt(2026, 11, 8).expect("Muhurat Sunday");
    let (rows, queries) = run_from(at(sunday, 10, 0), Duration::from_secs(37 * 3_600)).await;
    assert!(rows.is_empty(), "{rows:?}");
    assert!(
        !queries.iter().any(|q| q.contains("candles_1m")),
        "{queries:?}"
    );

    // The attach's two entry points, on the wall clock: recorded during the
    // day, ignored by a process that starts after the session.
    let one = SubscribeInstrument {
        security_id: 5,
        segment: ExchangeSegment::NseFno,
    };
    let sent: HashSet<(u64, u8)> = [(5, ExchangeSegment::NseFno.binary_code())].into();
    let (today, now) = (ist_date_now(), ist_secs_of_day_now());
    let chosen = ContractSelection {
        instruments: vec![one],
        ..ContractSelection::default()
    };
    note_attempt(&chosen, &sent);
    note_finished(&chosen, &sent, &HashSet::new());
    let record = read_contract_day_record(today).expect("readable");
    let session_end = tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(today);
    if now + 60 < session_end {
        let record = record.expect("recorded during the Choice B session day");
        assert!(record.finished);
        assert_eq!(
            record
                .get((5, ExchangeSegment::NseFno.binary_code()))
                .map(|e| e.state),
            Some(SentState::Sent)
        );
    } else if now >= session_end && ist_date_now() == today {
        assert!(record.is_none());
    }
    drop(cwd);
}
