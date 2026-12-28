//! Coverage for `tick_conservation::spawn_tick_conservation_with_clock` end to
//! end, against a QuestDB-shaped server on 127.0.0.1 and a paused tokio clock.
//!
//! B3 (2026-11-13, audit finding: the old version read the wall clock, so its
//! decisive checks ran only when CI happened to start on a weekday between
//! 09:15 and 15:45 IST, and were skipped on a weekend, after 15:45 or across
//! IST midnight). The task now takes its clock as an input. Each scenario
//! below starts the clock at a fixed IST instant and moves it with tokio's
//! paused clock, so every branch is asserted on every run, at any hour.
//! One limit: if the midnight-rollover sleep read the wall clock instead,
//! scenario 4 would fail only when CI ran between about 00:00 and 08:15 IST,
//! so that read is pinned by the source scan
//! `tick_conservation::tests::test_run_daily_checks_loop_reads_only_the_injected_clock`
//! (B3 review round 3).
//!
//!
//! | scenario | start (IST) | downtime row | daily row |
//! |---|---|---|---|
//! | in session | Tue 2026-11-10 11:00:00 | yes, 09:15 to 11:00 (6,300 s), then again to the 15:45 close because no message comes back | Tue, at 15:45 |
//! | after the check | Tue 2026-11-10 16:00:00 | yes, 14:00 to the 15:45 close (6,300 s) | none on Tue (the database says it has one); Wed at 15:45 |
//! | after the check, no row yet | Tue 2026-12-08 16:00:00 | no (no earlier message) | Tue at once, then Wed at 15:45 |
//! | next morning | Tue 2026-11-10 08:30:00, died Mon 14:00 | yes, Mon 14:00 to 15:45 | Mon at once |
//! | next morning, died after the close | Fri 2026-12-11 08:30:00, died Thu 15:47 | no | Thu at once |
//! | database back in the evening | Wed 2026-12-02 15:44:55 | none | unverified after three reads, then a second row once the database answers |
//! | weekend | Sat 2026-11-14 11:00:00 | no (not a trading day) | none Sat/Sun; Mon at 15:45 |
//! | IST midnight | Tue 2026-11-10 23:59:58 | no | none on Tue; Wed at 15:45 |
//! | restart edge | Tue 09:15:05 / 09:15:06 | no at a 5 s gap; yes (6 s) at 6 s | not driven |
//! | Muhurat Sunday | Sun 2026-11-08 15:00:00 | yes, 14:05 to 15:00 (3,300 s) | Sun, at 15:45 |
//! | weekday holiday | Mon 2026-11-09 11:00:00 | no (a holiday) | none on Mon; Tue at 15:45 |
//! | WAL lag | Tue/Wed 15:44:55 | none | two missing rows on the first count; exact after catch-up or unverified after three reads |
//!
//! The Muhurat and holiday scenarios use `session_calendar` (one Muhurat Sunday
//! at the 2026 session times, one weekday holiday); the rest use `weekday_calendar`. B3
//! review (2026-11-13): the task gated on `is_trading_day`, false for a
//! Muhurat session on a weekend, so a Muhurat day got no row; a Muhurat
//! session is a session day (operator Quote 49) and these two pin both sides.
//!
//! The expectations are written out by hand from the module's documented rules
//! (never by calling the functions under test). The hand-written edges are
//! pinned to the exported constants below, so a moved check time or session
//! edge fails here by name instead of drifting silently.
//!
//! Except for the WAL lag scenarios, every daily row reads `verdict=partial`, `reason=process_started_mid_day`
//! (the process start is never before 09:00 on the checked day) and
//! `db_tick_rows=10i` (5 + 5 over the two tables), read once, or twice when
//! the first read timed out under the paused clock (see `assert_daily_row`).
//!
//! One test in this binary: it changes the working directory to a temp folder
//! so nothing the writers might spill lands inside the repository.

mod cov_xvs_support;

use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDate, NaiveDateTime};
use cov_xvs_support::{
    CwdGuard, FakeQuestDb, drive_paused, init_no_proxy, init_tracing, lock_cwd, session_calendar,
    weekday_calendar,
};
use tickvault_app::tick_conservation::{
    PROCESS_DOWN_MIN_GAP_NANOS, PROCESS_DOWN_REASON, TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST,
    spawn_tick_conservation_with_clock,
};
use tickvault_common::constants::{MARKET_CLOSE_IST_NANOS, MARKET_OPEN_IST_NANOS};

// Real QuestDB 9.3.5 projection for an already-keyed, fully applied receipt table.
const RECEIPT_CATALOG: &str =
    include_str!("../../storage/tests/fixtures/tick_conservation_catalog.json");

const NANOS_PER_SEC: i64 = 1_000_000_000;
const IST_OFFSET_SECS: i64 = 19_800;
const TWO_HOURS_NANOS: i64 = 2 * 3_600 * NANOS_PER_SEC;
/// 09:15:00 IST, the session open.
const SESSION_OPEN_SECS: i64 = 33_300;
/// A gap of 5 s or less after the open is a restart, not downtime.
const RESTART_GAP_SECS: i64 = 5;
/// 15:45:00 IST, the session close.
const SESSION_CLOSE_SECS: i64 = 56_700;
/// 15:50:00 IST, the daily check.
const CHECK_SECS: i64 = 57_000;

const DESTINATION_QUERY: &str = "select name, suspended, writerTxn, sequencerTxn";
const APPLIED_DESTINATIONS: &str = r#"{"columns":[{"name":"name","type":"STRING"},{"name":"suspended","type":"BOOLEAN"},{"name":"writerTxn","type":"LONG"},{"name":"sequencerTxn","type":"LONG"}],"dataset":[["ticks",false,10,10],["tick_quotes",false,20,20]],"count":2}"#;

fn ist(date: (i32, u32, u32), hms: (u32, u32, u32)) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(date.0, date.1, date.2)
        .and_then(|d| d.and_hms_opt(hms.0, hms.1, hms.2))
        .expect("a valid IST instant")
}

/// UTC epoch nanos of an IST wall-clock instant.
fn utc_nanos_of(ist_instant: NaiveDateTime) -> i64 {
    (ist_instant.and_utc().timestamp() - IST_OFFSET_SECS) * NANOS_PER_SEC
}

/// IST-epoch nanos of an IST wall-clock instant (how the audit rows stamp it).
fn ist_nanos_of(ist_instant: NaiveDateTime) -> i64 {
    ist_instant.and_utc().timestamp() * NANOS_PER_SEC
}

/// A clock that reads `start` now and moves with tokio's (paused) clock.
fn clock_from(start: NaiveDateTime) -> impl Fn() -> i64 + Send + Sync + 'static {
    let base = utc_nanos_of(start);
    let anchor = tokio::time::Instant::now();
    move || base + i64::try_from(anchor.elapsed().as_nanos()).unwrap_or(i64::MAX)
}

/// An ILP timestamp field holding `ist_nanos`, in either unit the writer may
/// use (microseconds with `t`, nanoseconds with `n`).
fn has_ts_field(line: &str, field: &str, ist_nanos: i64) -> bool {
    line.contains(&format!("{field}={}t", ist_nanos / 1_000))
        || line.contains(&format!("{field}={ist_nanos}n"))
}

/// The designated timestamp (the row's `checked_at`, IST-epoch nanos) at the
/// end of an ILP line, in either spelling the writer may use (bare or `n`
/// nanos, `t` micros).
fn designated_ts(line: &str) -> Option<i64> {
    let last = line.trim_end().rsplit(' ').next()?;
    if let Some(micros) = last.strip_suffix('t') {
        return micros.parse::<i64>().ok().map(|m| m * 1_000);
    }
    last.strip_suffix('n').unwrap_or(last).parse::<i64>().ok()
}

/// One running task against its own fake server.
struct Scenario {
    srv: FakeQuestDb,
    handle: tokio::task::JoinHandle<()>,
    /// IST-epoch nanos the injected clock read at `t0`.
    start_ist: i64,
    /// The paused instant the injected clock is anchored at.
    t0: tokio::time::Instant,
}

impl Scenario {
    fn start(
        start: NaiveDateTime,
        previous_utc_nanos: Option<i64>,
        process_start: NaiveDateTime,
    ) -> Self {
        Self::start_on(weekday_calendar(), start, previous_utc_nanos, process_start)
    }

    fn start_on(
        calendar: Arc<tickvault_common::trading_calendar::TradingCalendar>,
        start: NaiveDateTime,
        previous_utc_nanos: Option<i64>,
        process_start: NaiveDateTime,
    ) -> Self {
        let srv = FakeQuestDb::start(Arc::new(|q: &str| {
            if q.contains("table_columns('tick_conservation_audit')") {
                (200, RECEIPT_CATALOG.to_owned())
            } else if q.contains(DESTINATION_QUERY) {
                (200, APPLIED_DESTINATIONS.to_owned())
            } else if q.contains("from wal_tables()") {
                (200, r#"{"dataset":[[1]]}"#.to_owned())
            } else if q.contains("from partition_archive_audit") {
                (200, r#"{"dataset":[[0]]}"#.to_owned())
            } else if q.contains("count(") {
                // Each of the two tables counts 5 rows.
                (
                    200,
                    r#"{"columns":[{"name":"count()","type":"LONG"}],"dataset":[[5]],"count":1}"#
                        .to_owned(),
                )
            } else {
                (200, r#"{"ddl":"OK"}"#.to_owned())
            }
        }));
        Self::start_with_server(calendar, start, previous_utc_nanos, process_start, srv)
    }

    fn start_with_server(
        calendar: Arc<tickvault_common::trading_calendar::TradingCalendar>,
        start: NaiveDateTime,
        previous_utc_nanos: Option<i64>,
        process_start: NaiveDateTime,
        srv: FakeQuestDb,
    ) -> Self {
        // The clock below is anchored at this same paused instant, so
        // `start + (now - t0)` is exactly what it reads later.
        let t0 = tokio::time::Instant::now();
        let handle = spawn_tick_conservation_with_clock(
            srv.questdb_config(),
            calendar,
            ist_nanos_of(process_start),
            previous_utc_nanos,
            clock_from(start),
        );
        Self {
            srv,
            handle,
            start_ist: ist_nanos_of(start),
            t0,
        }
    }

    /// What the injected clock reads now, IST-epoch nanos.
    fn clock_now_ist(&self) -> i64 {
        let elapsed = tokio::time::Instant::now() - self.t0;
        self.start_ist + i64::try_from(elapsed.as_nanos()).expect("nanos")
    }

    fn gap(&self) -> Vec<String> {
        self.srv.ilp_lines("feed_gap_audit")
    }

    fn daily(&self) -> Vec<String> {
        self.srv.ilp_lines("tick_conservation_audit")
    }

    /// Drives the clock for `horizon` with no stop condition.
    async fn advance(&self, horizon: Duration) {
        let _ = drive_paused(&self.srv, horizon, || false).await;
    }

    /// Drives the clock until a daily row exists, at most `horizon`.
    async fn until_daily(&self, horizon: Duration) {
        let srv = &self.srv;
        let _ = drive_paused(srv, horizon, || {
            !srv.ilp_lines("tick_conservation_audit").is_empty()
        })
        .await;
    }

    /// Common end checks, then stops the task.
    async fn finish(self, label: &str) {
        let queries = self.srv.exec_queries();
        let requests = self.srv.request_lines();
        assert!(
            queries
                .iter()
                .any(|q| q.contains("table_columns('tick_conservation_audit')")),
            "{label}: the audit table catalog query reached /exec: {queries:?}"
        );
        assert!(
            !requests.iter().any(|r| r.contains("/v2/charts/intraday")),
            "{label}: the vendor is never called: {requests:?}"
        );
        assert!(
            !self.handle.is_finished(),
            "{label}: the daily loop never ends on its own"
        );
        self.handle.abort();
        let join = self.handle.await.expect_err("aborted task");
        assert!(join.is_cancelled(), "{label}: cancelled, not panicked");
    }
}

/// The one daily row: `partial`, mid-day start, 5 + 5 rows, for `day`.
/// `clock_now_ist` is what the injected clock read when the row was seen.
fn assert_daily_row(label: &str, daily: &[String], day: NaiveDate, clock_now_ist: i64) {
    assert_eq!(daily.len(), 1, "{label}: exactly one daily row: {daily:?}");
    let line = &daily[0];
    assert!(line.contains("feed=dhan"), "{label}: {line}");
    assert!(line.contains("verdict=partial"), "{label}: {line}");
    assert!(
        line.contains("reason=process_started_mid_day"),
        "{label}: {line}"
    );
    assert!(line.contains("db_tick_rows=10i"), "{label}: {line}");
    let midnight = ist_nanos_of(day.and_hms_opt(0, 0, 0).expect("midnight"));
    assert!(
        has_ts_field(line, "trading_date_ist", midnight),
        "{label}: the row is for {day}: {line}"
    );
    // B3 review (2026-11-13): the row's `checked_at` follows the injected
    // clock too: no earlier than 15:45 IST on `day`, and no later than what
    // that clock read when the row was seen. (Not an exact instant: the
    // driver advances the paused clock in steps of up to half an hour, so a
    // sleeping task wakes up to one step after its deadline.) A
    // `run_one_check` that read the wall clock instead would stamp today's
    // real time and fail here.
    let check = midnight + CHECK_SECS * NANOS_PER_SEC;
    let checked_at = designated_ts(line).expect("a designated timestamp");
    assert!(
        (check..=clock_now_ist).contains(&checked_at),
        "{label}: checked_at {checked_at} is between 15:45 IST on {day} \
         ({check}) and the injected clock now ({clock_now_ist}), not the wall \
         clock: {line}"
    );
    // The count settles the verdict on the first read that answers, and the
    // task makes up to three reads 120 s apart. `drive_paused` waits for the
    // woken task before moving the paused clock, so one read is expected; a
    // second is allowed (a step on a loaded runner can still pass the read's
    // 30 s timeout before the fake server answers). A third would mean the
    // driver let the clock move under a live request.
    assert!(
        line.contains("count_reads=1i") || line.contains("count_reads=2i"),
        "{label}: {line}"
    );
}

/// The hand-written edges above equal the exported ones: a moved constant
/// fails here by name rather than turning the scenarios into the wrong test.
fn assert_edges_match_production() {
    assert_eq!(
        CHECK_SECS,
        i64::from(TICK_CONSERVATION_CHECK_SECS_OF_DAY_IST),
        "the daily check moved: re-derive the scenario times"
    );
    assert_eq!(SESSION_OPEN_SECS * NANOS_PER_SEC, MARKET_OPEN_IST_NANOS);
    assert_eq!(SESSION_CLOSE_SECS * NANOS_PER_SEC, MARKET_CLOSE_IST_NANOS);
    assert_eq!(RESTART_GAP_SECS * NANOS_PER_SEC, PROCESS_DOWN_MIN_GAP_NANOS);
}

/// A process that starts after the check, or the morning after the server
/// died in a session, writes the missing row at once, marked `partial`.
async fn assert_late_and_missed_days_get_their_row() {
    for (label, start, previous, checked_day, gap_secs) in [
        (
            // A summer day no other scenario writes: past the 23:39 post-MCX
            // check with no row yet, writes a partial row immediately.
            "after the check, no row yet",
            ist((2026, 6, 18), (23, 45, 0)),
            None,
            (2026, 6, 18),
            None,
        ),
        (
            "next morning",
            ist((2026, 11, 10), (8, 30, 0)),
            Some(utc_nanos_of(ist((2026, 11, 9), (14, 0, 0)))),
            (2026, 11, 9),
            // Mon 2026-11-09 (winter): 14:00..23:55 MCX close = 35,700 s.
            Some(35_700),
        ),
        (
            // Regression (2026-12-24): nothing of the session (through 23:55
            // winter MCX close) was missed, so the day's missing price-count
            // row is still written without a downtime row.
            "next morning, died after the close",
            ist((2026, 12, 11), (8, 30, 0)),
            Some(utc_nanos_of(ist((2026, 12, 10), (23, 57, 0)))),
            (2026, 12, 10),
            None,
        ),
    ] {
        let srv = FakeQuestDb::start(Arc::new(|q: &str| {
            if q.contains("table_columns('tick_conservation_audit')") {
                (200, RECEIPT_CATALOG.to_owned())
            } else if q.contains("from tick_conservation_audit") {
                (200, r#"{"dataset":[[0]],"count":1}"#.to_owned())
            } else if q.contains("count(") {
                (200, r#"{"dataset":[[5]],"count":1}"#.to_owned())
            } else {
                (200, r#"{"ddl":"OK"}"#.to_owned())
            }
        }));
        let s = Scenario::start_with_server(weekday_calendar(), start, previous, start, srv);
        s.until_daily(Duration::from_secs(15 * 60)).await;
        let rows = s.daily();
        let [row] = rows.as_slice() else {
            panic!("{label}: one row at once: {rows:?}")
        };
        assert!(
            row.contains("verdict=partial,reason=process_started_mid_day"),
            "{label}: {row}"
        );
        let midnight = ist_nanos_of(ist(checked_day, (0, 0, 0)));
        assert!(
            has_ts_field(row, "trading_date_ist", midnight),
            "{label}: {row}"
        );
        let gap = s.gap();
        match gap_secs {
            Some(secs) => {
                assert_eq!(gap.len(), 1, "{label}: {gap:?}");
                assert!(gap[0].contains(&format!("down_secs={secs}i")), "{gap:?}");
            }
            None => assert!(gap.is_empty(), "{label}: {gap:?}"),
        }
        s.finish(label).await;
    }
}

/// Regression (2026-12-24 + Wave 48 C4): three reads in four minutes ended the
/// day for good. A database that catches up after the winter 00:04 D+1 check
/// (before the 00:30 D+1 cutoff) is counted then, and a real shortfall becomes
/// a mismatch, in a second, newer row.
async fn assert_a_late_database_is_compared_again() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let day = (2026, 12, 2);
    let start = ist(day, (23, 59, 0));
    let ledger = tickvault_storage::tick_conservation_ledger::ledger();
    for _ in 0..100 {
        ledger.note_row_appended(ist_nanos_of(start));
    }
    let caught_up = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&caught_up);
    let srv = FakeQuestDb::start(Arc::new(move |q| {
        if q.contains("table_columns('tick_conservation_audit')") {
            (200, RECEIPT_CATALOG.to_owned())
        } else if q.contains(DESTINATION_QUERY) {
            if seen.load(Ordering::SeqCst) {
                (200, APPLIED_DESTINATIONS.to_owned())
            } else {
                (200, APPLIED_DESTINATIONS.replace("10,10", "10,11"))
            }
        } else if q.contains("from wal_tables()") {
            (200, r#"{"dataset":[[1]]}"#.to_owned())
        } else if q.contains("from partition_archive_audit") {
            (200, r#"{"dataset":[[0]]}"#.to_owned())
        } else if q.contains("from ticks where") {
            (200, r#"{"dataset":[[40]]}"#.to_owned())
        } else if q.contains("from tick_quotes where") {
            (200, r#"{"dataset":[[0]]}"#.to_owned())
        } else {
            (200, r#"{"ddl":"OK"}"#.to_owned())
        }
    }));
    let s = Scenario::start_with_server(weekday_calendar(), start, None, ist(day, (8, 0, 0)), srv);
    s.until_daily(Duration::from_secs(15 * 60)).await;
    // Still behind for the first 10-minute recheck (~00:14 D+1): no further row.
    s.advance(Duration::from_secs(10 * 60)).await;
    let rows = s.daily();
    let [first] = rows.as_slice() else {
        panic!("one row while the database is behind: {rows:?}")
    };
    assert!(
        first.contains("verdict=unverified,reason=destination_wal_unverified"),
        "{first}"
    );
    caught_up.store(true, Ordering::SeqCst);
    let srv = &s.srv;
    let _ = drive_paused(srv, Duration::from_secs(20 * 60), || {
        srv.ilp_lines("tick_conservation_audit").len() > 1
    })
    .await;
    let rows = s.daily();
    let [first, second] = rows.as_slice() else {
        panic!("a second row once the database answers: {rows:?}")
    };
    assert!(
        second.contains("verdict=mismatch,reason=unexplained_shortfall"),
        "{second}"
    );
    assert!(second.contains("db_tick_rows=40i"), "{second}");
    let midnight = ist_nanos_of(ist(day, (0, 0, 0)));
    assert!(has_ts_field(second, "trading_date_ist", midnight));
    assert!(
        designated_ts(second) > designated_ts(first),
        "the newer row"
    );
    // Answered: nothing more is written before the next day's check.
    s.advance(Duration::from_secs(2 * 3_600)).await;
    assert_eq!(s.daily().len(), 2);
    s.finish("late database").await;
}

/// Hours that disk pressure moved to the cold bucket count again: 55 rows
/// here plus 45 in a dropped `tick_quotes` hour equal the 100 accepted.
async fn assert_moved_hours_are_added_back() {
    let day = (2026, 11, 30);
    let start = ist(day, (23, 59, 0));
    let ledger = tickvault_storage::tick_conservation_ledger::ledger();
    for _ in 0..100 {
        ledger.note_row_appended(ist_nanos_of(start));
    }
    let count = |n: i32| format!(r#"{{"dataset":[[{n}]],"count":1}}"#);
    let srv = FakeQuestDb::start(Arc::new(move |q| {
        if q.contains("table_columns('tick_conservation_audit')") {
            (200, RECEIPT_CATALOG.to_owned())
        } else if q.contains(DESTINATION_QUERY) {
            (200, APPLIED_DESTINATIONS.to_owned())
        } else if q.contains("from wal_tables()") {
            (200, count(1))
        } else if q.contains("rows_archived") {
            (
                200,
                r#"{"dataset":[["tick_quotes","2026-11-30T09","verified",45],["tick_quotes","2026-11-30T09","dropped",45],["tick_quotes","2026-11-30T10","verified",7]],"count":3}"#
                    .to_owned(),
            )
        } else if q.contains("from partition_archive_audit") {
            (200, count(1))
        } else if q.contains("table_partitions('tick_quotes')") {
            (
                200,
                r#"{"dataset":[["2026-11-30T10"]],"count":1}"#.to_owned(),
            )
        } else if q.contains("table_partitions('ticks')") {
            (200, r#"{"dataset":[["2026-11-30"]],"count":1}"#.to_owned())
        } else if q.contains("from ticks where") {
            (200, count(50))
        } else if q.contains("from tick_quotes where") {
            (200, count(5))
        } else {
            (200, r#"{"ddl":"OK"}"#.to_owned())
        }
    }));
    let s = Scenario::start_with_server(weekday_calendar(), start, None, ist(day, (8, 0, 0)), srv);
    s.until_daily(Duration::from_secs(15 * 60)).await;
    let rows = s.daily();
    let [row] = rows.as_slice() else {
        panic!("one receipt: {rows:?}")
    };
    assert!(
        row.contains("verdict=match,reason=exact_with_archive"),
        "{row}"
    );
    assert!(row.contains("db_tick_rows=100i"), "{row}");
    s.finish("moved hours").await;
}

async fn assert_archive_coverage_verdicts() {
    let count = |n: i32| format!(r#"{{"dataset":[[{n}]],"count":1}}"#);
    for (day, applied, archive, reason) in [
        ((2026, 11, 12), 1, "present", "archived_partition"),
        ((2026, 11, 13), 0, "absent", "archive_coverage_unknown"),
        ((2026, 11, 16), 1, "unreadable", "archive_coverage_unknown"),
    ] {
        let start = ist(day, (23, 59, 0));
        let ledger = tickvault_storage::tick_conservation_ledger::ledger();
        for _ in 0..56 {
            ledger.note_row_appended(ist_nanos_of(start));
        }
        let srv = FakeQuestDb::start(Arc::new(move |q| {
            if q.contains("table_columns('tick_conservation_audit')") {
                (200, RECEIPT_CATALOG.to_owned())
            } else if q.contains(DESTINATION_QUERY) {
                (200, APPLIED_DESTINATIONS.to_owned())
            } else if q.contains("from wal_tables()") {
                (200, count(applied))
            } else if q.contains("from partition_archive_audit") {
                match archive {
                    "present" => (200, count(1)),
                    "unreadable" => (503, "unavailable".to_owned()),
                    _ => (200, count(0)),
                }
            } else if q.contains("from ticks where") {
                (200, count(54))
            } else if q.contains("from tick_quotes where") {
                (200, count(1))
            } else {
                (200, r#"{"ddl":"OK"}"#.to_owned())
            }
        }));
        let s =
            Scenario::start_with_server(weekday_calendar(), start, None, ist(day, (8, 0, 0)), srv);
        s.until_daily(Duration::from_secs(15 * 60)).await;
        let rows = s.daily();
        let [row] = rows.as_slice() else {
            panic!("one daily receipt: {rows:?}")
        };
        assert!(
            row.contains(&format!("verdict=unverified,reason={reason}")),
            "{row}"
        );
        assert!(row.contains("db_tick_rows=55i"), "{row}");
        if archive == "present" {
            assert!(row.contains("count_reads=1i"), "{row}");
        }
        let queries = s.srv.exec_queries();
        let ix = |key: &str| queries.iter().position(|q| q.contains(key)).unwrap();
        assert!(ix(DESTINATION_QUERY) < ix("from ticks where"));
        assert!(ix("from ticks where") < ix("from tick_quotes where"));
        let after = queries
            .iter()
            .enumerate()
            .skip(ix("from tick_quotes where") + 1)
            .find(|(_, q)| q.contains(DESTINATION_QUERY))
            .unwrap()
            .0;
        assert!(after < ix("select count() from wal_tables()"));
        if applied == 1 {
            assert!(ix("select count() from wal_tables()") < ix("from partition_archive_audit"));
        } else {
            assert!(
                !queries
                    .iter()
                    .any(|q| q.contains("from partition_archive_audit"))
            );
        }
        s.finish(reason).await;
    }

    let day = (2026, 11, 17);
    let start = ist(day, (23, 59, 0));
    let srv = FakeQuestDb::start(Arc::new(move |q| {
        if q.contains("table_columns('tick_conservation_audit')") {
            (200, RECEIPT_CATALOG.to_owned())
        } else if q.contains("from ticks where") || q.contains("from tick_quotes where") {
            (200, count(1))
        } else if q.contains(DESTINATION_QUERY) {
            (200, APPLIED_DESTINATIONS.to_owned())
        } else if q.contains("from wal_tables()") || q.contains("from partition_archive_audit") {
            // Even a verified archive cannot reduce the observed excess.
            (200, count(1))
        } else {
            (200, r#"{"ddl":"OK"}"#.to_owned())
        }
    }));
    let s = Scenario::start_with_server(weekday_calendar(), start, None, ist(day, (8, 0, 0)), srv);
    s.until_daily(Duration::from_secs(15 * 60)).await;
    let rows = s.daily();
    let [row] = rows.as_slice() else {
        panic!("one excess receipt: {rows:?}")
    };
    assert!(
        row.contains("verdict=mismatch,reason=extra_db_rows"),
        "{row}"
    );
    assert!(row.contains("count_reads=3i"), "{row}");
    assert!(
        !s.srv
            .exec_queries()
            .iter()
            .any(|q| q.contains("from partition_archive_audit"))
    );
    s.finish("hot excess").await;
}

// Exercise both sides of the sequential hot counts. A healthy WAL on the
// second poll cannot retroactively certify the preceding SQL result.
async fn assert_destination_wal_verdicts() {
    for (day, scenario, accepted, hot, verdict, reason) in [
        (
            18,
            "quote_pending",
            56,
            55,
            "unverified",
            "destination_wal_unverified",
        ),
        (
            19,
            "suspended_equal",
            55,
            55,
            "unverified",
            "destination_wal_unverified",
        ),
        (
            20,
            "moves_between_reads",
            56,
            55,
            "unverified",
            "destination_wal_unverified",
        ),
        (23, "recovers", 55, 55, "match", "exact"),
        (24, "suspended_excess", 54, 55, "mismatch", "extra_db_rows"),
        (25, "missing_hot", 56, -1, "unverified", "count_unreadable"),
        (
            26,
            "admissions_move",
            54,
            55,
            "unverified",
            "admissions_changed",
        ),
        (27, "admissions_settle", 54, 55, "match", "exact"),
    ] {
        let date = (2026, 11, day);
        let start = ist(date, (23, 59, 0));
        let ledger = tickvault_storage::tick_conservation_ledger::ledger();
        for _ in 0..accepted {
            ledger.note_row_appended(ist_nanos_of(start));
        }
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let hot_reads = std::sync::atomic::AtomicUsize::new(0);
        let srv = FakeQuestDb::start(Arc::new(move |q| {
            if q.contains("table_columns('tick_conservation_audit')") {
                (200, RECEIPT_CATALOG.to_owned())
            } else if q.contains(DESTINATION_QUERY) {
                let call = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let reply = match scenario {
                    "quote_pending" => APPLIED_DESTINATIONS.replace("20,20", "20,21"),
                    "suspended_equal" | "suspended_excess" => {
                        APPLIED_DESTINATIONS.replace("false,10,10", "true,10,10")
                    }
                    "moves_between_reads" if call % 2 == 1 => {
                        APPLIED_DESTINATIONS.replace("10,10", "11,11")
                    }
                    "recovers" if call == 0 => APPLIED_DESTINATIONS.replace("10,10", "10,11"),
                    _ => APPLIED_DESTINATIONS.to_owned(),
                };
                (200, reply)
            } else if q.contains("from wal_tables()") {
                (200, r#"{"dataset":[[1]]}"#.to_owned())
            } else if q.contains("from partition_archive_audit") {
                (200, r#"{"dataset":[[0]]}"#.to_owned())
            } else if q.contains("from ticks where") {
                let read = hot_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if scenario == "admissions_move" || (scenario == "admissions_settle" && read == 0) {
                    ledger.note_row_appended(ist_nanos_of(start));
                }
                if scenario == "missing_hot" {
                    (503, "unavailable".into())
                } else {
                    (200, r#"{"dataset":[[55]]}"#.to_owned())
                }
            } else if q.contains("from tick_quotes where") {
                (200, r#"{"dataset":[[0]]}"#.to_owned())
            } else {
                (200, r#"{"ddl":"OK"}"#.to_owned())
            }
        }));
        let s =
            Scenario::start_with_server(weekday_calendar(), start, None, ist(date, (8, 0, 0)), srv);
        s.until_daily(Duration::from_secs(15 * 60)).await;
        let rows = s.daily();
        let [row] = rows.as_slice() else {
            panic!("{scenario}: {rows:?}")
        };
        assert!(
            row.contains(&format!("verdict={verdict},reason={reason}")),
            "{scenario}: {row}"
        );
        assert!(
            row.contains(&format!("db_tick_rows={hot}i")),
            "{scenario}: {row}"
        );
        if scenario == "admissions_move" {
            // The final attempt began at 56, then read 55 hot and ended
            // at 57. Preserve that attempt's original 56, even on retry exhaustion.
            assert!(row.contains("accepted_rows=56i"), "{row}");
        }
        let expected_reads = if matches!(scenario, "recovers" | "admissions_settle") {
            2
        } else {
            3
        };
        assert!(
            row.contains(&format!("count_reads={expected_reads}i")),
            "{scenario}: {row}"
        );
        let queries = s.srv.exec_queries();
        let first = |needle: &str| queries.iter().position(|q| q.contains(needle)).unwrap();
        assert!(
            first(DESTINATION_QUERY) < first("from ticks where"),
            "{scenario}"
        );
        s.finish(scenario).await;
    }
}

async fn assert_wal_lag_retries() {
    // A process-wide rescue tally can cover missing rows even when replay
    // never lands them. Both full-day checks start with an empty database.
    let ledger = tickvault_storage::tick_conservation_ledger::ledger();
    ledger.note_rows_not_landed(2);
    for (day, catches_up) in [((2026, 11, 10), true), ((2026, 11, 11), false)] {
        let start = ist(day, (23, 59, 0));
        ledger.note_row_appended(ist_nanos_of(start));
        ledger.note_row_appended(ist_nanos_of(start));
        let ticks_reads = std::sync::atomic::AtomicUsize::new(0);
        let srv = FakeQuestDb::start(Arc::new(move |q| {
            if q.contains("table_columns('tick_conservation_audit')") {
                (200, RECEIPT_CATALOG.to_owned())
            } else if q.contains(DESTINATION_QUERY) {
                (200, APPLIED_DESTINATIONS.to_owned())
            } else if q.contains("from wal_tables()") {
                (200, r#"{"dataset":[[1]]}"#.to_owned())
            } else if q.contains("from partition_archive_audit") {
                (200, r#"{"dataset":[[0]]}"#.to_owned())
            } else if q.contains("from ticks where") {
                let read = ticks_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let visible = if catches_up && read > 0 { 2 } else { 0 };
                (200, format!(r#"{{"dataset":[[{visible}]]}}"#))
            } else if q.contains("from tick_quotes where") {
                (200, r#"{"dataset":[[0]]}"#.to_owned())
            } else {
                (200, r#"{"ddl":"OK"}"#.to_owned())
            }
        }));
        let s =
            Scenario::start_with_server(weekday_calendar(), start, None, ist(day, (8, 0, 0)), srv);
        s.until_daily(Duration::from_secs(15 * 60)).await;
        let rows = s.daily();
        assert_eq!(rows.len(), 1, "one audit row after WAL retries: {rows:?}");
        let row = &rows[0];
        assert!(row.contains("accepted_rows=2i"), "{row}");
        assert!(row.contains("not_landed_rows=2i"), "{row}");
        if catches_up {
            assert!(row.contains("verdict=match,reason=exact"), "{row}");
            assert!(row.contains("db_tick_rows=2i"), "{row}");
            assert!(
                row.contains("count_reads=2i") || row.contains("count_reads=3i"),
                "{row}"
            );
        } else {
            assert!(
                row.contains("verdict=unverified,reason=within_counted_losses"),
                "{row}"
            );
            assert!(row.contains("db_tick_rows=0i"), "{row}");
            assert!(row.contains("count_reads=3i"), "{row}");
        }
        s.finish("WAL lag").await;
    }
}

#[tokio::test(start_paused = true)]
async fn test_tick_conservation_spawn_tick_conservation_writes_rows_the_clock_calls_for() {
    init_no_proxy();
    init_tracing();
    let _cwd_lock = lock_cwd().await;
    let cwd = CwdGuard::enter("tick-conservation-spawn");
    assert_edges_match_production();

    let tue = (2026, 11, 10);
    let tue_date = NaiveDate::from_ymd_opt(2026, 11, 10).expect("tue");
    let wed_summer_date = NaiveDate::from_ymd_opt(2026, 6, 17).expect("wed");
    let mon_date = NaiveDate::from_ymd_opt(2026, 11, 16).expect("mon");
    assert_eq!(tue_date.format("%a").to_string(), "Tue");

    // ---- 1. In session: downtime row now, daily row at 00:04 Wed (winter post-MCX). ----
    {
        let start = ist(tue, (11, 0, 0));
        let previous = utc_nanos_of(start) - TWO_HOURS_NANOS; // 09:00 IST
        let s = Scenario::start(start, Some(previous), ist(tue, (10, 59, 59)));
        s.advance(Duration::from_secs(60)).await;
        let gap = s.gap();
        assert_eq!(gap.len(), 1, "in session: one downtime row: {gap:?}");
        let row = &gap[0];
        assert!(
            row.contains(&format!("reason={PROCESS_DOWN_REASON}")),
            "{row}"
        );
        assert!(row.contains("connection_index=-1i"), "{row}");
        // The gap starts at the open (the previous frame was before it).
        assert!(row.contains("down_secs=6300i"), "{row}");
        assert!(
            s.daily().is_empty(),
            "in session: no daily row before post-MCX check: {:?}",
            s.daily()
        );
        assert!(
            s.srv
                .exec_queries()
                .iter()
                .any(|q| q.starts_with("CREATE TABLE IF NOT EXISTS feed_gap_audit")),
            "in session: the downtime table DDL reached /exec"
        );
        // 11:01 -> 00:04 Wed is 13 h 03 min; allow 20 minutes for the reads.
        s.until_daily(Duration::from_secs(13 * 3_600 + 25 * 60))
            .await;
        assert_daily_row("in session", &s.daily(), tue_date, s.clock_now_ist());
        s.advance(Duration::from_secs(60)).await;
        // No message ever comes back in this test, so the row is written a
        // second time, with the same start, ending at the 23:55 winter MCX
        // close (86,100 - 33,300 = 52,800 s).
        let gap = s.gap();
        assert_eq!(gap.len(), 2, "the row and its real end: {gap:?}");
        assert!(gap[1].contains("down_secs=52800i"), "{}", gap[1]);
        assert_eq!(designated_ts(&gap[0]), designated_ts(&gap[1]));
        s.finish("in session").await;
    }

    // ---- 2. After the check time, today's row already there: Wednesday's tomorrow. ----
    {
        // Summer Tuesday 23:45 (past summer 23:39 post-MCX check); died at 21:45
        // -> lost 21:45..23:30 MCX close (6,300 s).
        let tue_summer = (2026, 6, 16);
        let start = ist(tue_summer, (23, 45, 0));
        let previous = utc_nanos_of(start) - TWO_HOURS_NANOS;
        let s = Scenario::start(start, Some(previous), ist(tue_summer, (23, 44, 59)));
        // To Wed 23:15: the rest of Tuesday plus Wednesday before 23:39.
        s.advance(Duration::from_secs(23 * 3_600 + 30 * 60)).await;
        // Died at 21:45, back after the 23:30 close: the lost evening is a row.
        let gap = s.gap();
        assert_eq!(gap.len(), 1, "after close: {gap:?}");
        assert!(gap[0].contains("down_secs=6300i"), "{}", gap[0]);
        assert!(
            s.daily().is_empty(),
            "after 23:39: no daily row for Tuesday, none for Wednesday yet: {:?}",
            s.daily()
        );
        s.until_daily(Duration::from_secs(3_600)).await;
        assert_daily_row(
            "after the check",
            &s.daily(),
            wed_summer_date,
            s.clock_now_ist(),
        );
        s.finish("after the check").await;
    }

    // ---- 3. Weekend: nothing Saturday or Sunday, Monday's row at 00:04 Tue. ----
    {
        let sat = ist((2026, 11, 14), (11, 0, 0));
        assert_eq!(sat.date().format("%a").to_string(), "Sat");
        let previous = utc_nanos_of(sat) - TWO_HOURS_NANOS;
        let s = Scenario::start(sat, Some(previous), ist((2026, 11, 14), (10, 59, 59)));
        // Sat 11:00 -> Mon 23:00 is 60 h (64m before Mon's 00:04 Tue winter check,
        // safely above drive_paused's 30m MAX_STEP overshoot).
        s.advance(Duration::from_secs(60 * 3_600)).await;
        assert!(
            s.gap().is_empty(),
            "weekend: no downtime row on a non-trading day: {:?}",
            s.gap()
        );
        assert!(
            s.daily().is_empty(),
            "weekend: no daily row on Saturday or Sunday: {:?}",
            s.daily()
        );
        s.until_daily(Duration::from_secs(7_200)).await;
        assert_daily_row("weekend", &s.daily(), mon_date, s.clock_now_ist());
        s.finish("weekend").await;
    }

    // ---- 4. Across IST midnight: the loop rolls to Wednesday. ----
    {
        // Summer Tuesday 23:59:58 (Tuesday's 23:39 check already passed);
        // previous frame at 23:40 is after summer MCX 23:30 close.
        let tue_summer = (2026, 6, 16);
        let start = ist(tue_summer, (23, 59, 58));
        let previous = utc_nanos_of(ist(tue_summer, (23, 40, 0)));
        let s = Scenario::start(start, Some(previous), ist(tue_summer, (23, 59, 57)));
        // Past midnight (the loop sleeps to 00:00:05) and on to Wed 22:30 (69m before 23:39).
        s.advance(Duration::from_secs(22 * 3_600 + 30 * 60)).await;
        assert!(
            s.gap().is_empty(),
            "midnight: no downtime row: {:?}",
            s.gap()
        );
        assert!(
            s.daily().is_empty(),
            "midnight: no row for Tuesday, none for Wednesday before 23:39: {:?}",
            s.daily()
        );
        s.until_daily(Duration::from_secs(7_200)).await;
        assert_daily_row(
            "IST midnight",
            &s.daily(),
            wed_summer_date,
            s.clock_now_ist(),
        );
        s.finish("IST midnight").await;
    }

    // ---- 5. The restart edge: 5 s after the open is a restart, 6 s is downtime. ----
    for (secs_after_open, expect_row) in [(RESTART_GAP_SECS, false), (RESTART_GAP_SECS + 1, true)] {
        let hms = u32::try_from(SESSION_OPEN_SECS + secs_after_open).expect("secs");
        let start = ist(tue, (hms / 3_600, hms % 3_600 / 60, hms % 60));
        // The previous frame was yesterday evening after winter MCX 23:55 close,
        // so the gap starts at today's open.
        let previous = utc_nanos_of(ist((2026, 11, 9), (23, 57, 0)));
        let s = Scenario::start(start, Some(previous), start);
        s.advance(Duration::from_secs(60)).await;
        let gap = s.gap();
        if expect_row {
            assert_eq!(gap.len(), 1, "{secs_after_open} s after the open: {gap:?}");
            assert!(
                gap[0].contains(&format!("down_secs={secs_after_open}i")),
                "{}",
                gap[0]
            );
        } else {
            assert!(
                gap.is_empty(),
                "{secs_after_open} s after the open is a restart: {gap:?}"
            );
        }
        s.finish("restart edge").await;
    }

    // ---- 6. Muhurat Sunday: the Muhurat window, and a daily row that day. ----
    {
        let sun = (2026, 11, 8);
        let sun_date = NaiveDate::from_ymd_opt(2026, 11, 8).expect("sun");
        assert_eq!(sun_date.format("%a").to_string(), "Sun");
        let start = ist(sun, (15, 0, 0));
        let previous = utc_nanos_of(start) - TWO_HOURS_NANOS; // 13:00 IST
        let s = Scenario::start_on(
            session_calendar(),
            start,
            Some(previous),
            ist(sun, (14, 59, 59)),
        );
        s.advance(Duration::from_secs(60)).await;
        let gap = s.gap();
        assert_eq!(gap.len(), 1, "Muhurat: one downtime row: {gap:?}");
        // The gap starts at the 14:05 Muhurat open, never at 09:15.
        assert!(gap[0].contains("down_secs=3300i"), "{}", gap[0]);
        // 15:01 -> 15:50 is 49 min; allow ten minutes for the reads.
        s.until_daily(Duration::from_secs(60 * 60)).await;
        assert_daily_row("Muhurat Sunday", &s.daily(), sun_date, s.clock_now_ist());
        s.finish("Muhurat Sunday").await;
    }

    // ---- 7. Weekday holiday: nothing Monday, Tuesday's row at 00:04 Wed. ----
    {
        let mon = (2026, 11, 9);
        let start = ist(mon, (11, 0, 0));
        let previous = utc_nanos_of(start) - TWO_HOURS_NANOS;
        let s = Scenario::start_on(
            session_calendar(),
            start,
            Some(previous),
            ist(mon, (10, 59, 59)),
        );
        // Mon 11:00 -> Tue 23:00 is 36 h (64m before Tue's 00:04 Wed winter check,
        // safely above drive_paused's 30m MAX_STEP overshoot).
        s.advance(Duration::from_secs(36 * 3_600)).await;
        assert!(
            s.gap().is_empty(),
            "holiday: no downtime row: {:?}",
            s.gap()
        );
        assert!(
            s.daily().is_empty(),
            "holiday: no daily row on Monday: {:?}",
            s.daily()
        );
        s.until_daily(Duration::from_secs(7_200)).await;
        assert_daily_row("weekday holiday", &s.daily(), tue_date, s.clock_now_ist());
        s.finish("weekday holiday").await;
    }

    assert_late_and_missed_days_get_their_row().await;
    assert_wal_lag_retries().await;
    assert_archive_coverage_verdicts().await;
    assert_moved_hours_are_added_back().await;
    assert_destination_wal_verdicts().await;
    // Last: the ledger keeps eight days, so 2 December takes the slot of the
    // 16 and 24 November checks above and would refuse their rows.
    assert_a_late_database_is_compared_again().await;

    drop(cwd);
}
