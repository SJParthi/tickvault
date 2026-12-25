//! Tests for the parts of `coverage_report_boot` that need no server. The
//! task itself runs in `tests/cov_coverage_report_spawn.rs`.

use super::*;

fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 24).expect("date")
}

#[test]
fn test_secs_until_report_waits_and_then_runs_at_once() {
    assert_eq!(REPORT_SECS_OF_DAY_IST, 15 * 3_600 + 56 * 60);
    assert_eq!(secs_until_report(REPORT_SECS_OF_DAY_IST - 1), 1);
    assert_eq!(secs_until_report(REPORT_SECS_OF_DAY_IST), 0);
    assert_eq!(secs_until_report(86_399), 0);
}

/// Every wait of a run, added up, fits inside the one limit it is cut at.
#[test]
fn test_the_worst_case_waits_fit_the_run_limit() {
    let reads = (1 + PACKET_TABLES.len() as u64)
        * (u64::from(READ_ATTEMPTS) * QUERY_TIMEOUT_SECS
            + u64::from(READ_ATTEMPTS - 1) * READ_SPACING_SECS);
    let writes = u64::from(WRITE_ATTEMPTS - 1) * WRITE_SPACING_SECS;
    assert!(READINESS_WAIT_SECS + reads + writes + 600 <= RUN_MAX_SECS);
}

#[test]
fn test_parse_keys_reads_good_rows_and_refuses_the_rest_whole() {
    let good = r#"{"dataset":[[1,"NSE_FNO","2026-12-24T10:00:00.000000Z"],
        [1,"NSE_EQ","2026-12-24T09:00:01.000000Z","2026-12-24T15:31:00.000000Z"],
        [2,"IDX_I",null,"2026-12-24T11:00:00.000000Z"],[0,"UNKNOWN",null,null]]}"#;
    let keys = parse_keys(good).expect("good answer");
    assert_eq!(keys.keys, HashSet::from([(1, 2), (1, 1), (2, 0)]));
    assert_eq!((keys.first_hour, keys.last_hour), (Some(9), Some(15)));
    for bad in [
        "",
        "[]",
        r#"{"error":"table does not exist"}"#,
        r#"{"dataset":[[1,"NSE_FNO"],[-1,"NSE_FNO"]]}"#,
        r#"{"dataset":[[1,"NSE_FNO"],["x","NSE_FNO"]]}"#,
        r#"{"dataset":[[1,"NOWHERE"]]}"#,
        r#"{"dataset":[[]]}"#,
    ] {
        assert!(parse_keys(bad).is_err(), "{bad}");
    }
    let many = vec!["[1,\"NSE_FNO\"]"; MAX_KEYS + 1].join(",");
    assert!(parse_keys(&format!("{{\"dataset\":[{many}]}}")).is_err());
}

#[test]
fn test_whole_packets_needs_the_morning_and_quotes_need_the_close() {
    let whole = |first_hour, last_hour, reach_close| {
        let keys = Keys {
            keys: [(1_u64, 2_u8)].into(),
            first_hour,
            last_hour,
        };
        whole_packets(keys, reach_close).is_ok()
    };
    assert!(whole(Some(9), Some(15), true));
    assert!(!whole(Some(10), Some(15), true));
    assert!(!whole(None, None, false));
    // A table QuestDB has not applied to the close proves no silence.
    assert!(!whole(Some(9), Some(14), true));
    assert!(!whole(Some(9), None, true));
    // The aux table skips repeats, so a quiet afternoon there is normal.
    assert!(whole(Some(9), Some(9), false));
}

/// On a day whose quotes are in the raw recording only, a few rows are still
/// stored; read as the whole day they would call live strikes silent.
#[test]
fn test_regression_quotes_kept_in_the_recording_only_never_prove_silence() {
    let day = NaiveDate::from_ymd_opt(1999, 1, 4).expect("date");
    assert!(!rows_left_out(TICK_QUOTES_TABLE, day));
    let dir = std::path::Path::new(tickvault_storage::raw_only::RAW_ONLY_STATE_DIR);
    std::fs::create_dir_all(dir).expect("folder");
    let record = dir.join("tick_quotes-1999-01-04");
    std::fs::write(&record, "1999-01-01").expect("record");
    let left_out = rows_left_out(TICK_QUOTES_TABLE, day);
    let _ = std::fs::remove_file(&record);
    assert!(left_out);
    assert!(!rows_left_out(FEED_AUX_PACKETS_TABLE, day));
}

/// A strike that has never traded has no price and no trade time: the drain
/// writes it to `tick_quotes`, not to `feed_aux_packets`. Reading only the
/// second called every such strike silent.
#[test]
fn test_regression_packets_are_read_from_both_tables_that_hold_them() {
    let tables: Vec<&str> = PACKET_TABLES.iter().map(|(table, _)| *table).collect();
    assert_eq!(tables, vec!["feed_aux_packets", "tick_quotes"]);
    let receipt_utc_nanos = 1_798_100_000_000_000_000;
    assert!(crate::tick_quote_route::routes_to_tick_quotes(
        0,
        receipt_utc_nanos,
        true
    ));
}

#[test]
fn test_the_reads_are_bounded_to_one_day_and_one_feed() {
    let aux = packets_sql(FEED_AUX_PACKETS_TABLE, day());
    let quotes = packets_sql(TICK_QUOTES_TABLE, day());
    // None of these says that an instrument's prices came.
    for kind in ["market_status", "disconnect", "prev_close"] {
        assert!(aux.contains(&format!("kind != '{kind}'")), "{aux}");
    }
    assert!(
        !quotes.contains("kind"),
        "tick_quotes has no kind: {quotes}"
    );
    for sql in [candles_sql(day()), aux, quotes] {
        assert!(sql.contains("ts in '2026-12-24'"), "{sql}");
        assert!(sql.contains("feed = 'dhan'"), "{sql}");
        assert!(sql.ends_with(&format!("limit {}", MAX_KEYS + 1)), "{sql}");
    }
    assert!(candles_sql(day()).contains("from candles_1m "));
}

#[test]
fn test_spot_list_paths_follow_the_live_set_choice() {
    let mut cfg = DhanUniverseConfig {
        live_subscription_from_master: false,
        ..DhanUniverseConfig::default()
    };
    assert!(spot_list_paths(&cfg, "2026-12-24").is_empty());
    cfg.live_subscription_from_master = true;
    cfg.spot_universe_ntm_only = true;
    cfg.spot_universe_fno_underlyings_only = true;
    let names: Vec<String> = spot_list_paths(&cfg, "2026-12-24")
        .iter()
        .filter_map(|p| p.file_name()?.to_str().map(str::to_owned))
        .collect();
    assert_eq!(names.len(), 3);
    assert_eq!(names[0], "dhan-ntm-spot-2026-12-24.json");
    assert_eq!(names[1], "dhan-fno-underlyings-2026-12-24.json");
}

#[test]
fn test_read_spot_list_takes_the_first_list_that_has_something() {
    let dir = std::env::temp_dir().join(format!("tv-coverage-spot-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let (gone, empty, good) = (dir.join("gone"), dir.join("empty"), dir.join("good"));
    std::fs::write(&empty, r#"{"mappings":[]}"#).expect("write");
    std::fs::write(
        &good,
        r#"{"mappings":[{"security_id":2885,"exchange_segment":1,"symbol":"RELIANCE"}]}"#,
    )
    .expect("write");
    assert!(read_spot_list(&[gone.clone(), empty.clone()]).is_none());
    let list = read_spot_list(&[gone, empty, good]).expect("the third reads");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].key, (2_885, 1));
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn test_pre_register_coverage_report_metrics_shows_every_verdict_at_zero() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, pre_register_coverage_report_metrics);
    let page = handle.render();
    for verdict in ["clean", "short", "partial"] {
        let line = format!("{RUNS_COUNTER}{{verdict=\"{verdict}\"}} 0");
        assert!(page.contains(&line), "{line} missing in:\n{page}");
    }
    let lost = "tv_daily_rows_given_up_total{table=\"instrument_coverage_daily\"} 0";
    assert!(page.contains(lost), "{lost} missing in:\n{page}");
}
