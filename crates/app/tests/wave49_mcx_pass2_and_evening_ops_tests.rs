//! Wave 49 Lane 5 (`W49-5`) regression and integration tests:
//!
//! - `tf_consistency_boot`: `tf_secs == 0` fail-closed guards in
//!   `bucket_grid_for_bounds` / `is_on_grid_for_bounds`, Pass-2 post-MCX
//!   scheduling (`23:39` summer / `00:04 D+1` winter), cross-midnight winter
//!   restart recovery (`00:04..00:35 D+1`, Fri->Sat, Dec 31->Jan 1),
//!   segment-scoped SQL + loopback HTTP Pass-2 verification (`MCX_COMM` only,
//!   never re-paging NSE mismatches, honest `no_data` vs `blind`).
//! - `tf_consistency_readiness`: MCX sealed target (`86_400`), winter
//!   cross-midnight deadline (`mcx_persist_end + 900`), active-day rollover,
//!   and overnight floor clamping.
//! - `contract_coverage`: date-aware `inside_session_day_at` through Choice B
//!   MCX persist end (`15:53` deploy & `22:00` evening restarts).
//! - `dhan_live_crossverify_boot` + `coverage_report_boot`: Pass-2 MCX-aware
//!   readiness (`post_mcx_readiness_targets_secs`,
//!   `live_side_readiness_with_clock_for_pass`) and `MCX_QUOTES_REACH_CLOSE_HOUR = 23`.
//! - `order_runtime`: evening `mark_channel_close_is_mid_session` (`OMS-GAP-02`
//!   active through Choice B MCX persist end).
//! - `drain_hold`: atomic `(date_ist, secs_ist)` snapshot and midnight TOCTOU
//!   reconciliation across `23:59:59 -> 00:00:00`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_app::contract_coverage::inside_session_day_at;
use tickvault_app::coverage_report_boot::{
    MCX_QUOTES_REACH_CLOSE_HOUR, quotes_reach_close_hour_for_pass,
};
use tickvault_app::dhan_live_crossverify_boot::{
    Completeness, live_side_readiness_with_clock_for_pass, post_mcx_readiness_targets_secs,
};
use tickvault_app::drain_hold::{
    hold_session_day_at, reconcile_midnight_date, stop_follows_tonights_hold_at,
};
use tickvault_app::order_runtime::mark_channel_close_is_mid_session;
use tickvault_app::tf_consistency_boot::{
    McxTfVerifyStep, TF_CONSISTENCY_MCX_MARKER_TASK, TfVerifySegmentScope, bucket_grid,
    bucket_grid_for_bounds, bucket_grid_for_segment, decide_mcx_tf_verify_plan,
    deterministic_mcx_run_ts_nanos, deterministic_run_ts_nanos, is_on_grid, is_on_grid_for_bounds,
    is_on_grid_for_segment, ist_day_start_nanos, judge_candles_with_scope, run_tf_consistency_mcx,
    select_instruments_sql_for_scope, select_source_row_count_sql_for_scope,
    should_notify_mcx_pass2_summary, tf_verify_mcx_trigger_session_secs,
};
use tickvault_app::tf_consistency_readiness::{
    TF_VERIFY_MCX_READY_DEADLINE_OFFSET_SECS, TF_VERIFY_MCX_SEALED_TARGET_SECS_OF_DAY_IST,
    TfNotReady, TfReadiness, classify_seal_barriers_with_target, is_active_mcx_readiness_day,
    mcx_ready_deadline_session_secs, mcx_sealed_target_secs_of_day, mcx_sealed_through_secs_of_day,
};
use tickvault_common::config::{
    MuhuratTradingEntry, NseHolidayEntry, QuestDbConfig, TradingConfig,
};
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::seal_spill::SpillStaged;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const NANOS_PER_SEC: i64 = 1_000_000_000;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).expect("valid date")
}

fn ist_utc_secs(date: NaiveDate, h: u32, m: u32, s: u32) -> i64 {
    date.and_hms_opt(h, m, s)
        .expect("valid time")
        .and_utc()
        .timestamp()
        .saturating_sub(IST_UTC_OFFSET_SECONDS_I64)
}

fn calendar_with(holidays: &[NaiveDate], muhurats: &[NaiveDate]) -> TradingCalendar {
    TradingCalendar::from_config(&TradingConfig {
        market_open_time: "09:15:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: holidays
            .iter()
            .map(|dt| NseHolidayEntry {
                date: dt.to_string(),
                name: "Holiday".to_owned(),
            })
            .collect(),
        muhurat_trading_dates: muhurats
            .iter()
            .map(|dt| MuhuratTradingEntry {
                date: dt.to_string(),
                name: "Muhurat".to_owned(),
                ..Default::default()
            })
            .collect(),
        nse_mock_trading_dates: Vec::new(),
    })
    .expect("calendar")
}

// ---------------------------------------------------------------------------
// 1. tf_secs == 0 fail-closed guards (infinite loop & divide-by-zero hazards)
// ---------------------------------------------------------------------------

#[test]
fn test_bucket_grid_for_bounds_and_is_on_grid_for_bounds_fail_closed_on_zero_tf_secs() {
    let winter = d(2026, 12, 16);
    assert!(bucket_grid_for_bounds(0, 32_400, 86_340).is_empty());
    assert!(bucket_grid_for_bounds(0, 0, u32::MAX).is_empty());
    assert!(bucket_grid(0).is_empty());
    assert!(bucket_grid_for_segment(0, "MCX_COMM", winter).is_empty());
    assert!(bucket_grid_for_segment(0, "NSE_EQ", winter).is_empty());

    assert!(!is_on_grid_for_bounds(32_400, 0, 32_400, 86_340));
    assert!(!is_on_grid_for_bounds(33_300, 0, 33_300, 56_700));
    assert!(!is_on_grid(33_300, 0));
    assert!(!is_on_grid_for_segment(32_400, 0, "MCX_COMM", winter));
    assert!(!is_on_grid_for_segment(33_300, 0, "NSE_EQ", winter));
}

// ---------------------------------------------------------------------------
// 2. Pass-2 Post-MCX TF-Consistency scheduling, scope, SQL, & marker
// ---------------------------------------------------------------------------

#[test]
fn test_tf_verify_mcx_trigger_session_secs_deterministic_mcx_run_ts_nanos_and_should_notify_mcx_pass2_summary()
 {
    let summer = d(2026, 7, 15);
    let winter = d(2026, 12, 16);

    assert_eq!(TF_CONSISTENCY_MCX_MARKER_TASK, "tf-consistency-mcx");
    // Summer: 23:34 + 5m = 23:39 IST (85_140). Winter: 23:59 + 5m = 00:04 D+1 (86_640).
    assert_eq!(
        tf_verify_mcx_trigger_session_secs(summer),
        23 * 3600 + 39 * 60
    );
    assert_eq!(tf_verify_mcx_trigger_session_secs(winter), 86_400 + 4 * 60);

    // Deterministic MCX run timestamps sit strictly inside each date's IST
    // partition and never collide with Pass 1's 15:45:00 timestamp.
    for day in [summer, winter] {
        let day_start = ist_day_start_nanos(day);
        let pass1_ts = deterministic_run_ts_nanos(day_start);
        let pass2_ts = deterministic_mcx_run_ts_nanos(day, day_start);
        assert!(pass2_ts > pass1_ts);
        assert!(pass2_ts < day_start + 86_400 * NANOS_PER_SEC);
    }

    // Pass 2 stays silent on clean pass / no_data (zero midnight phone buzz)
    // and notifies loudly on real integrity failures.
    assert!(!should_notify_mcx_pass2_summary("pass"));
    assert!(!should_notify_mcx_pass2_summary("no_data"));
    assert!(should_notify_mcx_pass2_summary("mismatch"));
    assert!(should_notify_mcx_pass2_summary("degraded"));
    assert!(should_notify_mcx_pass2_summary("blind"));
    assert!(should_notify_mcx_pass2_summary("unexpected_label"));
}

#[test]
fn test_admits_select_instruments_sql_for_scope_and_select_source_row_count_sql_for_scope() {
    assert!(TfVerifySegmentScope::All.admits("MCX_COMM"));
    assert!(TfVerifySegmentScope::All.admits("NSE_EQ"));
    assert!(!TfVerifySegmentScope::ExcludeMcx.admits("MCX_COMM"));
    assert!(TfVerifySegmentScope::ExcludeMcx.admits("NSE_FNO"));
    assert!(TfVerifySegmentScope::McxOnly.admits("MCX_COMM"));
    assert!(!TfVerifySegmentScope::McxOnly.admits("NSE_EQ"));
    assert!(!TfVerifySegmentScope::McxOnly.admits("IDX_I"));

    let day_start = ist_day_start_nanos(d(2026, 12, 16));
    let mcx_disc =
        select_instruments_sql_for_scope("dhan", day_start, TfVerifySegmentScope::McxOnly);
    assert!(mcx_disc.contains("AND segment = 'MCX_COMM'"), "{mcx_disc}");
    let all_disc = select_instruments_sql_for_scope("dhan", day_start, TfVerifySegmentScope::All);
    assert!(!all_disc.contains("AND segment = 'MCX_COMM'"), "{all_disc}");

    let mcx_count =
        select_source_row_count_sql_for_scope("dhan", day_start, TfVerifySegmentScope::McxOnly);
    assert!(
        mcx_count.contains("AND segment = 'MCX_COMM'"),
        "{mcx_count}"
    );
    let all_count =
        select_source_row_count_sql_for_scope("dhan", day_start, TfVerifySegmentScope::All);
    assert!(
        !all_count.contains("AND segment = 'MCX_COMM'"),
        "{all_count}"
    );
}

#[test]
fn test_decide_mcx_tf_verify_plan_summer_winter_and_cross_midnight_restarts() {
    let summer = d(2026, 7, 15); // Wed
    let winter_wed = d(2026, 12, 16); // Wed
    let winter_thu = d(2026, 12, 17); // Thu
    let winter_fri = d(2026, 12, 18); // Fri
    let winter_sat = d(2026, 12, 19); // Sat
    let holiday = d(2026, 12, 25); // Fri holiday
    let muhurat = d(2026, 11, 12); // Weekday Muhurat
    let cal = calendar_with(&[holiday], &[muhurat]);

    // Summer 08:30 IST -> sleeps to 23:39 IST (54_540 s).
    assert_eq!(
        decide_mcx_tf_verify_plan(summer, 8 * 3600 + 30 * 60, &cal),
        vec![McxTfVerifyStep {
            target_date: summer,
            sleep_secs: 15 * 3600 + 9 * 60,
            is_catch_up: false,
        }]
    );
    // Summer 23:45 IST -> immediate catch-up for today.
    assert_eq!(
        decide_mcx_tf_verify_plan(summer, 23 * 3600 + 45 * 60, &cal),
        vec![McxTfVerifyStep {
            target_date: summer,
            sleep_secs: 0,
            is_catch_up: true,
        }]
    );

    // Winter Wed 15:53 IST (auto-deploy restart) -> sleeps to 00:04 Thu (86_640 - 57_180).
    assert_eq!(
        decide_mcx_tf_verify_plan(winter_wed, 15 * 3600 + 53 * 60, &cal),
        vec![McxTfVerifyStep {
            target_date: winter_wed,
            sleep_secs: 86_640 - (15 * 3600 + 53 * 60),
            is_catch_up: false,
        }]
    );

    // Winter cross-midnight restart at Thu 00:02 IST -> waits 2 min for Wed, then Thu evening.
    let plan_0002 = decide_mcx_tf_verify_plan(winter_thu, 2 * 60, &cal);
    assert_eq!(plan_0002.len(), 2);
    assert_eq!(
        plan_0002[0],
        McxTfVerifyStep {
            target_date: winter_wed,
            sleep_secs: 120,
            is_catch_up: false,
        }
    );
    assert_eq!(plan_0002[1].target_date, winter_thu);

    // Winter cross-midnight restart at Thu 00:10 IST -> immediate catch-up for Wed!
    let plan_0010 = decide_mcx_tf_verify_plan(winter_thu, 10 * 60, &cal);
    assert_eq!(
        plan_0010[0],
        McxTfVerifyStep {
            target_date: winter_wed,
            sleep_secs: 0,
            is_catch_up: true,
        }
    );

    // Saturday 00:10 IST after winter Friday -> STILL catches up Friday (and skips Saturday)!
    assert_eq!(
        decide_mcx_tf_verify_plan(winter_sat, 10 * 60, &cal),
        vec![McxTfVerifyStep {
            target_date: winter_fri,
            sleep_secs: 0,
            is_catch_up: true,
        }]
    );

    // New Year cross-midnight 2027-01-01 00:08 IST after winter Thu 2026-12-31!
    let ny_plan = decide_mcx_tf_verify_plan(d(2027, 1, 1), 8 * 60, &cal);
    assert_eq!(
        ny_plan[0],
        McxTfVerifyStep {
            target_date: d(2026, 12, 31),
            sleep_secs: 0,
            is_catch_up: true,
        }
    );

    // Holiday & Muhurat weekday during daytime are skipped.
    assert!(decide_mcx_tf_verify_plan(holiday, 10 * 3600, &cal).is_empty());
    assert!(decide_mcx_tf_verify_plan(muhurat, 10 * 3600, &cal).is_empty());
}

// ---------------------------------------------------------------------------
// Loopback HTTP helper for Pass-2 MCX TF-consistency verification tests
// ---------------------------------------------------------------------------

async fn spawn_mock_exec(
    handler: Arc<dyn Fn(&str) -> String + Send + Sync>,
) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            let seen_bg = Arc::clone(&seen_bg);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 32_768];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                if path.starts_with("/write") {
                    let resp =
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                let raw_q = path.split("query=").nth(1).unwrap_or("");
                let decoded = urlencoding_decode(raw_q);
                if let Ok(mut g) = seen_bg.lock() {
                    g.push(decoded.clone());
                }
                let body = handler(&decoded);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (port, seen)
}

fn urlencoding_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                    && let Ok(val) = u8::from_str_radix(hex, 16)
                {
                    out.push(val);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn qcfg(port: u16) -> QuestDbConfig {
    QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: port,
        pg_port: 1,
        ilp_port: 1,
    }
}

#[tokio::test]
async fn test_run_tf_consistency_mcx_and_judge_candles_with_scope_verifies_only_mcx_cleanly() {
    let past_day = d(2025, 6, 4); // Past summer date -> readiness returns no_floor immediately.
    let day_start = ist_day_start_nanos(past_day);
    let m0 = day_start + 32_400 * NANOS_PER_SEC; // 09:00 IST (MCX open)
    let m1 = day_start + 32_460 * NANOS_PER_SEC; // 09:01 IST

    let (port, queries) = spawn_mock_exec(Arc::new(move |sql: &str| {
        if sql.starts_with("CREATE TABLE") || sql.starts_with("ALTER TABLE") {
            return r#"{"ddl":"OK"}"#.to_owned();
        }
        if sql.contains("SELECT DISTINCT security_id, segment") {
            // Even if a mock server echoed an NSE row alongside MCX, McxOnly
            // both filters in SQL AND skips non-MCX in Rust defense-in-depth.
            return r#"{"dataset":[[42,"MCX_COMM"],[999,"NSE_EQ"]]}"#.to_owned();
        }
        if sql.contains("FROM candles_1m") && sql.contains("security_id = 42") {
            return format!(
                r#"{{"dataset":[[{m0},100.0,102.0,99.0,101.0,10,2],[{m1},101.0,103.0,100.0,102.0,15,3]]}}"#
            );
        }
        if sql.contains("UNION ALL") && sql.contains("security_id = 42") {
            // Matching 3m, 5m, 10m, 15m, 30m, 60m bars all anchored at 09:00 IST.
            let bars: Vec<String> = ["3m", "5m", "10m", "15m", "30m", "60m"]
                .iter()
                .map(|tf| format!(r#"["{tf}",{m0},100.0,103.0,99.0,102.0,25,5]"#))
                .collect();
            return format!(r#"{{"dataset":[{}]}}"#, bars.join(","));
        }
        // Any query for NSE_EQ id 999 would intentionally return corrupted data.
        r#"{"dataset":[]}"#.to_owned()
    }))
    .await;

    let summary = run_tf_consistency_mcx(&qcfg(port), past_day).await;
    assert_eq!(summary.status_label, "pass", "{summary:?}");
    assert_eq!(summary.instruments, 1, "only MCX_COMM id 42 counted");
    assert_eq!(summary.buckets_compared, 6, "all 6 higher TFs compared");
    assert_eq!(summary.mismatches, 0);
    assert_eq!(summary.missing_tf_rows, 0);

    let seen = queries.lock().expect("lock").clone();
    assert!(
        seen.iter()
            .any(|q| q.contains("SELECT DISTINCT") && q.contains("AND segment = 'MCX_COMM'")),
        "Pass 2 discovery must filter to MCX_COMM: {seen:?}"
    );
    assert!(
        !seen.iter().any(|q| q.contains("security_id = 999")),
        "Pass 2 must never query or re-page NSE_EQ instruments: {seen:?}"
    );

    // Direct judge_candles_with_scope on MCX-empty day with 0 MCX ticks -> honest no_data.
    let (empty_port, _) = spawn_mock_exec(Arc::new(|sql: &str| {
        if sql.contains("SELECT count(*)") {
            r#"{"dataset":[[0]]}"#.to_owned()
        } else {
            r#"{"dataset":[]}"#.to_owned()
        }
    }))
    .await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client");
    let readiness = TfReadiness {
        sealed_through_secs_of_day: Some(86_400),
        verdict: Ok(()),
    };
    let empty_summary = judge_candles_with_scope(
        &qcfg(empty_port),
        &client,
        past_day,
        readiness,
        TfVerifySegmentScope::McxOnly,
    )
    .await;
    assert_eq!(empty_summary.status_label, "no_data");

    // Empty MCX candle discovery WITH live MCX ticks in `ticks` -> loud `blind`!
    let (blind_port, _) = spawn_mock_exec(Arc::new(|sql: &str| {
        if sql.contains("SELECT count(*)") && sql.contains("AND segment = 'MCX_COMM'") {
            r#"{"dataset":[[42]]}"#.to_owned()
        } else {
            r#"{"dataset":[]}"#.to_owned()
        }
    }))
    .await;
    let blind_summary = judge_candles_with_scope(
        &qcfg(blind_port),
        &client,
        past_day,
        readiness,
        TfVerifySegmentScope::McxOnly,
    )
    .await;
    assert_eq!(blind_summary.status_label, "blind");
}

// ---------------------------------------------------------------------------
// 3. MCX-aware TF-consistency readiness
// ---------------------------------------------------------------------------

#[test]
fn test_mcx_readiness_targets_deadlines_and_winter_cross_midnight_barriers() {
    let summer = d(2026, 7, 15);
    let winter = d(2026, 12, 16);
    let winter_next = d(2026, 12, 17);

    assert_eq!(TF_VERIFY_MCX_SEALED_TARGET_SECS_OF_DAY_IST, 86_400);
    assert_eq!(TF_VERIFY_MCX_READY_DEADLINE_OFFSET_SECS, 900);
    assert_eq!(mcx_sealed_target_secs_of_day(summer), 86_400);
    assert_eq!(mcx_sealed_target_secs_of_day(winter), 86_400);
    assert_eq!(mcx_ready_deadline_session_secs(summer), 23 * 3600 + 49 * 60);
    assert_eq!(mcx_ready_deadline_session_secs(winter), 86_400 + 14 * 60);
    assert!(is_active_mcx_readiness_day(winter, winter_next, 4 * 60));
    assert!(is_active_mcx_readiness_day(
        winter,
        winter_next,
        7 * 3600 + 59 * 60
    ));
    assert!(!is_active_mcx_readiness_day(winter, winter_next, 8 * 3600));

    let day_fold = 20_000 * 86_400;
    assert_eq!(
        mcx_sealed_through_secs_of_day((day_fold + 86_410) as u32, day_fold),
        Some(86_400)
    );
    let ok_spill = Ok(SpillStaged {
        staged: 0,
        parked: 0,
    });
    assert_eq!(
        classify_seal_barriers_with_target(56_700, 86_400, 100, Some(200), &ok_spill),
        Err(TfNotReady::NotSealed)
    );
    assert_eq!(
        classify_seal_barriers_with_target(86_400, 86_400, 100, Some(101), &ok_spill),
        Ok(())
    );
}

// ---------------------------------------------------------------------------
// 4. contract_coverage evening tracking (15:53 deploy & 22:00 MCX restart)
// ---------------------------------------------------------------------------

#[test]
fn test_inside_session_day_at_tracks_evening_deploys_through_mcx_persist_end() {
    let summer = d(2026, 7, 15);
    let winter = d(2026, 12, 16);

    // 15:45, 15:53 auto-deploy, and 22:00 evening restart are all inside session.
    for sod in [15 * 3600 + 45 * 60, 15 * 3600 + 53 * 60, 22 * 3600] {
        assert!(inside_session_day_at(summer, sod), "summer {sod}");
        assert!(inside_session_day_at(winter, sod), "winter {sod}");
    }
    // Summer closes at 23:34 (84_840); winter closes at 23:59 (86_340).
    assert!(inside_session_day_at(summer, 23 * 3600 + 33 * 60 + 59));
    assert!(!inside_session_day_at(summer, 23 * 3600 + 34 * 60));
    assert!(inside_session_day_at(winter, 23 * 3600 + 58 * 60 + 59));
    assert!(!inside_session_day_at(winter, 23 * 3600 + 59 * 60));
}

// ---------------------------------------------------------------------------
// 5. Pass-2 MCX readiness (dhan_live_crossverify_boot + coverage_report_boot)
// ---------------------------------------------------------------------------

#[test]
fn test_post_mcx_readiness_targets_secs_and_quotes_reach_close_hour_for_pass() {
    let summer = d(2026, 7, 15);
    let winter = d(2026, 12, 16);

    // Summer: persist end 23:34:00 (84_840), live-final 23:34:05 (84_845).
    assert_eq!(post_mcx_readiness_targets_secs(summer), (84_840, 84_845));
    // Winter: persist end 23:59:00 (86_340), live-final 23:59:05 (86_345).
    assert_eq!(post_mcx_readiness_targets_secs(winter), (86_340, 86_345));

    // Pass 1 requires tick_quotes hour >= 15; Pass 2 requires hour >= 23.
    assert_eq!(quotes_reach_close_hour_for_pass(false), 15);
    assert_eq!(quotes_reach_close_hour_for_pass(true), 23);
    assert_eq!(MCX_QUOTES_REACH_CLOSE_HOUR, 23);
}

#[tokio::test(start_paused = true)]
async fn test_live_side_readiness_with_clock_for_pass_waits_for_mcx_close_not_nse_1545() {
    use tickvault_app::dhan_feed_stack::CATCHUP_PROGRESS;

    let winter = d(2026, 12, 16);
    let day_start_ist_nanos = ist_day_start_nanos(winter);
    let day_start_fold = day_start_ist_nanos / NANOS_PER_SEC;

    // Publish an NSE-only 16:45 floor sealed at 15:49:10 IST: Pass 1 reads Final,
    // while Pass 2 (`is_post_mcx = true`) MUST NOT read Final!
    let nse_floor = u32::try_from(day_start_fold + 16 * 3600 + 45 * 60).expect("fits");
    let nse_done = ist_utc_secs(winter, 15, 49, 10);
    CATCHUP_PROGRESS.publish(nse_floor, nse_done);

    let now_1555_utc = ist_utc_secs(winter, 15, 55, 0);
    let clock_1555 = move || now_1555_utc;
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(60);
    let r_pass2 = live_side_readiness_with_clock_for_pass(
        "http://127.0.0.1:1/exec",
        winter,
        day_start_ist_nanos,
        deadline,
        &clock_1555,
        true,
    )
    .await;
    assert!(
        started.elapsed() >= Duration::from_secs(60),
        "Pass-2 readiness must sleep waiting for MCX close seal (elapsed {:?})",
        started.elapsed()
    );
    assert_ne!(
        r_pass2.completeness,
        Completeness::Final,
        "15:49 NSE floor must never be classified Completeness::Final for Pass 2"
    );

    // Same NSE floor on Pass 1 (`is_post_mcx = false`) IS classified Completeness::Final!
    let r_pass1 = live_side_readiness_with_clock_for_pass(
        "http://127.0.0.1:1/exec",
        winter,
        day_start_ist_nanos,
        tokio::time::Instant::now() + Duration::from_secs(10),
        &clock_1555,
        false,
    )
    .await;
    assert_eq!(r_pass1.completeness, Completeness::Final);

    // At 00:04 D+1 (winter) with an overnight D+1 floor (86_405 = 00:00:05 D+1)
    // completed after 23:59:05 D, Pass 2 classifies Completeness::Final!
    let winter_next = d(2026, 12, 17);
    let mcx_overnight_floor = u32::try_from(day_start_fold + 86_405).expect("fits");
    let mcx_done = ist_utc_secs(winter_next, 0, 0, 10);
    CATCHUP_PROGRESS.publish(mcx_overnight_floor, mcx_done);
    let now_0004_utc = ist_utc_secs(winter_next, 0, 4, 0);
    let clock_0004 = move || now_0004_utc;
    let r_pass2_post = live_side_readiness_with_clock_for_pass(
        "http://127.0.0.1:1/exec",
        winter,
        day_start_ist_nanos,
        tokio::time::Instant::now() + Duration::from_secs(10),
        &clock_0004,
        true,
    )
    .await;
    CATCHUP_PROGRESS.publish(0, 0);
    assert_eq!(
        r_pass2_post.completeness,
        Completeness::Final,
        "winter cross-midnight D+1 floor must classify Completeness::Final for Pass 2"
    );
}

// ---------------------------------------------------------------------------
// 6. order_runtime evening mark-channel OMS-GAP-02 guard
// ---------------------------------------------------------------------------

#[test]
fn test_mark_channel_close_is_mid_session_covers_evening_mcx_hours() {
    let summer = d(2026, 7, 15);
    let winter = d(2026, 12, 16);

    // Mid-day and evening MCX hours emit OMS-GAP-02 (true).
    for (day, h, m, s) in [
        (summer, 15, 45, 0),
        (summer, 15, 53, 0),
        (summer, 22, 0, 0),
        (summer, 23, 33, 59),
        (winter, 15, 45, 0),
        (winter, 23, 35, 0),
        (winter, 23, 58, 59),
    ] {
        assert!(
            mark_channel_close_is_mid_session(ist_utc_secs(day, h, m, s)),
            "{day} {h:02}:{m:02}:{s:02} IST must trigger OMS-GAP-02"
        );
    }

    // At or after Choice B MCX persist end, mark channel close is benign (false).
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        summer, 23, 34, 0
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        winter, 23, 59, 0
    )));

    // With no calendar installed, a weekend (Saturday) is never mid-session (false).
    let saturday = d(2026, 7, 18);
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        saturday, 10, 0, 0
    )));
    assert!(!mark_channel_close_is_mid_session(ist_utc_secs(
        saturday, 15, 0, 0
    )));

    // Out-of-range timestamp (i64::MIN) falls back fail-safe to winter MCX persist end.
    assert!(mark_channel_close_is_mid_session(i64::MIN));
}

// ---------------------------------------------------------------------------
// 7. drain_hold atomic (date_ist, secs_ist) clock snapshot across midnight
// ---------------------------------------------------------------------------

#[test]
fn test_hold_session_day_at_reconcile_midnight_date_and_stop_follows_tonights_hold_at() {
    let day = d(2026, 12, 31);
    let next_day = d(2027, 1, 1);

    // Atomic session-day attribution across 23:59:59 -> 00:00:00 (and year roll).
    assert_eq!(hold_session_day_at(day, 86_399), day);
    assert_eq!(hold_session_day_at(next_day, 0), day);
    assert_eq!(hold_session_day_at(next_day, 7 * 3600 + 39 * 60 + 59), day);
    assert_eq!(hold_session_day_at(next_day, 7 * 3600 + 40 * 60), next_day);

    // Midnight TOCTOU reconciliation:
    // Forward roll: caller read 23:59:59 on D, wall clock moved to 00:00:00 on D+1.
    assert_eq!(reconcile_midnight_date(next_day, 0, 86_399), day);
    assert_eq!(reconcile_midnight_date(next_day, 5, 86_350), day);
    // Backward NTP step: caller read 00:00:00 on D+1, wall clock stepped to 23:59:59 on D.
    assert_eq!(reconcile_midnight_date(day, 86_399, 0), next_day);
    // Normal same-side readings keep now_date untouched.
    assert_eq!(reconcile_midnight_date(day, 16 * 3600, 16 * 3600), day);
    assert_eq!(
        reconcile_midnight_date(next_day, 30 * 60, 30 * 60),
        next_day
    );

    // Without a hold written in this process, stop_follows_tonights_hold_at stays fail-loud.
    assert!(!stop_follows_tonights_hold_at(day, 86_399));
    assert!(!stop_follows_tonights_hold_at(next_day, 0));
    assert!(!stop_follows_tonights_hold_at(next_day, 35 * 60));
}

// ---------------------------------------------------------------------------
// 8. RT-4 P1-3: Weekend SpecialDayKind::FullDay (Union Budget Saturday)
// ---------------------------------------------------------------------------

#[test]
fn test_rt4_weekend_full_day_skips_pass2_post_mcx_across_tf_expiry_and_coverage() {
    use tickvault_app::coverage_report_boot::{
        should_run_coverage_report_on_day, should_run_post_mcx_coverage_report,
    };
    use tickvault_app::expiry_scope_check::should_run_post_mcx_expiry_scope_check;
    use tickvault_common::special_days::{SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig};

    let regular_fri = d(2026, 1, 30);
    let budget_sat = d(2026, 1, 31);
    let regular_sun = d(2026, 2, 1);

    let trading = TradingConfig {
        market_open_time: "09:15:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: Vec::new(),
        muhurat_trading_dates: vec![MuhuratTradingEntry {
            date: budget_sat.to_string(),
            name: "Union Budget Saturday".to_owned(),
            session_start_ist: "09:15".to_owned(),
            session_end_ist: "15:30".to_owned(),
        }],
        nse_mock_trading_dates: Vec::new(),
    };
    let special = SpecialSessionsConfig {
        days: vec![SpecialDayEntry {
            date: budget_sat.to_string(),
            kind: SpecialDayKind::FullDay,
            circular: "NSE/BUDGET".to_owned(),
            break_start_ist: String::new(),
            break_end_ist: String::new(),
        }],
        ..SpecialSessionsConfig::default()
    };
    let cal = TradingCalendar::from_config(&trading)
        .expect("calendar")
        .with_special_days(&special)
        .expect("special sessions");

    // Preconditions: Budget Saturday is a FullDay trading day (not Muhurat).
    assert!(cal.is_trading_day(budget_sat));
    assert!(!cal.is_muhurat_trading_day(budget_sat));

    // 1. tf_consistency_boot: skips Pass 2 on Budget Saturday daytime & Sunday catch-up,
    //    while 00:10 IST Saturday still catches up Friday's winter Pass 2.
    assert!(decide_mcx_tf_verify_plan(budget_sat, 10 * 3600, &cal).is_empty());
    assert!(decide_mcx_tf_verify_plan(regular_sun, 10 * 60, &cal).is_empty());
    assert_eq!(
        decide_mcx_tf_verify_plan(budget_sat, 10 * 60, &cal),
        vec![McxTfVerifyStep {
            target_date: regular_fri,
            sleep_secs: 0,
            is_catch_up: true,
        }]
    );

    // 2. expiry_scope_check: Pass 2 runs on regular Friday, skipped on Budget Saturday & Sunday.
    assert!(should_run_post_mcx_expiry_scope_check(&cal, regular_fri));
    assert!(!should_run_post_mcx_expiry_scope_check(&cal, budget_sat));
    assert!(!should_run_post_mcx_expiry_scope_check(&cal, regular_sun));

    // 3. coverage_report_boot: Pass 1 runs on Budget Saturday, Pass 2 skipped on Budget Saturday.
    assert!(should_run_coverage_report_on_day(&cal, regular_fri));
    assert!(should_run_coverage_report_on_day(&cal, budget_sat));
    assert!(should_run_post_mcx_coverage_report(&cal, regular_fri));
    assert!(!should_run_post_mcx_coverage_report(&cal, budget_sat));
    assert!(!should_run_post_mcx_coverage_report(&cal, regular_sun));
}
